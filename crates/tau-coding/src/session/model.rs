//! Choosing the model and its thinking level: when a session opens and while it runs.

use std::sync::Arc;
use std::time::Duration;

use tau_agent::RequestOptions;
use tau_agent::session::{EntryKind, SessionState};
use tau_ai::ModelProvider;
use tau_ai::providers::huggingface::{HuggingFaceRoute, route_checkpoint};

use super::model_inventory::CODEX;
use super::{CodingSession, Selection, SessionError, SessionOptions};
use crate::catalog::{Api, Catalog, ProviderEntry};
use crate::credentials::CredentialStore;
use crate::events::{NoticeLevel, SessionEvent};
use crate::extensions::Registrations;
use crate::provider_runtime::{
    AuthStatus, auth_status, build_provider_with_route, eligible_codex, is_huggingface_router, request_options, startup_thinking_level,
};
use crate::resources::{ResourceDiagnostic, Severity};
use crate::state::{ModelRef, State};
use crate::thinking::ThinkingLevel;
use crate::tools::ImageSupport;

const LIMITS_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);
const SESSION_MODEL: &str = "the session's model";

/// A model a user can pick.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelChoice {
    pub provider: String,
    pub provider_name: String,
    pub model: String,
    /// The model's display name.
    pub name: String,
    /// Whether the provider has credentials right now.
    pub usable: bool,
    pub favorite: bool,
    pub current: bool,
    /// Kept in the list because it is active, although the current inventory no longer lists it.
    pub unlisted: bool,
}

impl ModelChoice {
    pub fn model_ref(&self) -> ModelRef {
        ModelRef::new(&self.provider, &self.model)
    }
}

fn default_model(entry: &ProviderEntry) -> Result<String, String> {
    entry.default_model.clone().or_else(|| entry.models.first().cloned()).ok_or_else(|| format!("Provider {} has no models configured.", entry.name))
}

/// The names from `names` that whoever typed `wanted` may have meant, closest first.
///
/// A typo is answered today by every name there is, which for a provider with forty models turns one
/// wrong character into a wall of text with the useful line somewhere inside it. This picks out the
/// three that are close, by two tests: edit distance within a bound that grows with the length of
/// what was typed, and containment either way, because `sonnet` is a prefix of three names the
/// catalog has and `gpt-4o-mini` is what someone typing `gpt-4o` usually means.
///
/// A bound rather than a score: below one edit for a short name nothing is worth saying, and above
/// a third of the length the "suggestion" is a guess wearing a question mark.
fn nearest<'a>(wanted: &str, names: &'a [String], limit: usize) -> Vec<&'a str> {
    let wanted = wanted.to_lowercase();
    if wanted.is_empty() {
        return Vec::new();
    }
    let bound = wanted.chars().count() / 3 + 1;
    let mut scored: Vec<(usize, &'a str)> = names
        .iter()
        .filter_map(|name| {
            let lower = name.to_lowercase();
            let distance = edits(&wanted, &lower);
            let close = distance <= bound || lower.contains(&wanted) || wanted.contains(&lower);
            close.then_some((distance, name.as_str()))
        })
        .collect();
    scored.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(right.1)));
    scored.truncate(limit);
    scored.into_iter().map(|(_, name)| name).collect()
}

/// How many single-character edits apart two lowercase names are, capped at `stop`: nothing above
/// the bound anyone is comparing to is worth counting exactly, and a model list is long enough to
/// do the arithmetic on without a full matrix per pair.
fn edits(a: &str, b: &str) -> usize {
    let (left, right): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if left.is_empty() {
        return right.len();
    }
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    let mut current = vec![0usize; right.len() + 1];
    for (i, x) in left.iter().enumerate() {
        current[0] = i + 1;
        for (j, y) in right.iter().enumerate() {
            let cost = usize::from(x != y);
            current[j + 1] = (previous[j] + cost).min(previous[j + 1] + 1).min(current[j] + 1);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[right.len()]
}

/// `provider/model` for the catalog models that `wanted` may have been, closest first.
///
/// Compared against the model name and not the whole key: `other-modle` is one character from
/// `other-model` and six from `fake/other-model`, and it is the provider that has to be *told* to
/// the person rather than guessed at by them. The answer carries the key, because that is what
/// typing it does next.
fn nearest_model(catalog: &Catalog, wanted: &str, limit: usize) -> Vec<String> {
    let lower = wanted.to_lowercase();
    if lower.is_empty() {
        return Vec::new();
    }
    let bound = lower.chars().count() / 3 + 1;
    let mut scored: Vec<(usize, String)> = catalog
        .providers
        .iter()
        .flat_map(|entry| entry.models.iter().map(|model| (entry.name.clone(), model.clone())))
        .filter_map(|(provider, model)| {
            // The whole key is measured as well as the model: `antropic/claude-sonnet-4-5` is one
            // character from a key that exists, and comparing only to model names ranked a
            // gateway's dot-spelled cousin above it. Whichever reading is closer is the one that
            // was meant.
            let key = format!("{provider}/{model}");
            let (lower_key, lower_model) = (key.to_lowercase(), model.to_lowercase());
            let distance = edits(&lower, &lower_model).min(edits(&lower, &lower_key));
            let close =
                distance <= bound || lower_model.contains(&lower) || lower.contains(&lower_model) || lower_key.contains(&lower) || lower.contains(&lower_key);
            close.then_some((distance, key))
        })
        .collect();
    scored.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    scored.truncate(limit);
    scored.into_iter().map(|(_, key)| key).collect()
}

fn listed(names: &[&str]) -> String {
    names.iter().map(|name| format!("`{name}`")).collect::<Vec<_>>().join(" or ")
}

fn unknown_provider(catalog: &Catalog, name: &str) -> String {
    let names: Vec<String> = catalog.providers.iter().map(|provider| provider.name.clone()).collect();
    match nearest(name, &names, 3) {
        found if !found.is_empty() => format!("Unknown provider: {name}. Did you mean {}? `tau providers` lists them.", listed(&found)),
        _ => format!("Unknown provider: {name}. Available providers: {}", names.join(", ")),
    }
}

fn unknown_model(entry: &ProviderEntry, model: &str) -> String {
    let mut models = entry.models.clone();
    models.sort();
    match nearest(model, &models, 3) {
        found if !found.is_empty() => {
            format!(
                "Model {model} is not configured for provider {}. Did you mean {}? `tau models --provider {}` lists them.",
                entry.name,
                listed(&found),
                entry.name
            )
        }
        // The whole list is the answer while it is short. Past that it is a page to read at the
        // person who made a typo, and the command that lists it properly fits on one line.
        _ if models.len() <= 6 => format!("Model {model} is not configured for provider {}. Available models: {}", entry.name, models.join(", ")),
        _ => {
            format!(
                "Model {model} is not configured for provider {}, which has {} models. `tau models --provider {}` lists them.",
                entry.name,
                models.len(),
                entry.name
            )
        }
    }
}

/// Turn what the user typed into a provider and one of its models.
///
/// `model` may be `provider/model`. A bare model name is looked up in every provider; one
/// that has credentials wins.
pub(crate) fn resolve_model(
    catalog: &Catalog,
    provider: Option<&str>,
    model: Option<&str>,
    usable: &dyn Fn(&ProviderEntry) -> bool,
) -> Result<(ProviderEntry, String), String> {
    let (provider, model) = (provider.map(str::trim).filter(|name| !name.is_empty()), model.map(str::trim).filter(|name| !name.is_empty()));
    match (provider, model) {
        (Some(provider), model) => {
            let entry = catalog.provider(provider).ok_or_else(|| unknown_provider(catalog, provider))?;
            let model = match model {
                None if entry.managed_local && entry.models.len() > 1 => {
                    return Err("Several llama.cpp models are available. Specify the exact model ID.".to_owned());
                }
                None => default_model(entry)?,
                Some(model) if entry.has_model(model) => model.to_owned(),
                Some(model) => match model.strip_prefix(provider).and_then(|rest| rest.strip_prefix('/')) {
                    Some(rest) if entry.has_model(rest) => rest.to_owned(),
                    _ => return Err(unknown_model(entry, model)),
                },
            };
            Ok((entry.clone(), model))
        }
        (None, Some(model)) => {
            if let Some((prefix, rest)) = model.split_once('/')
                && let Some(entry) = catalog.provider(prefix)
            {
                return if entry.has_model(rest) { Ok((entry.clone(), rest.to_owned())) } else { Err(unknown_model(entry, rest)) };
            }
            let listing: Vec<&ProviderEntry> = catalog.providers.iter().filter(|entry| entry.has_model(model)).collect();
            let entry = listing.iter().find(|entry| usable(entry)).or(listing.first());
            match entry {
                Some(entry) => Ok(((*entry).clone(), model.to_owned())),
                // A name typed on its own is looked for across every provider, so the usual
                // mistake here is the right model on the wrong one -- `openai/…` typed where
                // Anthropic has it -- and saying so is more use than repeating the syntax.
                None => match nearest_model(catalog, model, 3) {
                    found if !found.is_empty() => Err(format!(
                        "Unknown model: {model}. Did you mean {}? `tau models` lists what is available.",
                        listed(&found.iter().map(String::as_str).collect::<Vec<_>>())
                    )),
                    _ => Err(format!("Unknown model: {model}. Write it as provider/model; `tau models` lists what is available.")),
                },
            }
        }
        (None, None) => Err("No model was given.".to_owned()),
    }
}

fn parse_level(value: Option<&String>) -> Option<ThinkingLevel> {
    value.and_then(|value| value.parse().ok())
}

/// Choose the model a session starts with.
///
/// An explicit choice must work. Otherwise, in order: the session's own model, the configured
/// default, the model used last, and the first provider that has credentials.
pub(crate) fn initial_selection(
    options: &SessionOptions,
    catalog: &Catalog,
    credentials: &CredentialStore,
    state: &SessionState,
    remembered: &State,
    diagnostics: &mut Vec<ResourceDiagnostic>,
) -> Result<Selection, SessionError> {
    let usable = |entry: &ProviderEntry| options.provider_override.is_some() || auth_status(entry, credentials).is_usable();
    let config = &options.config;
    let explicit = options.provider.is_some() || options.model.is_some();
    let (entry, model) = if explicit {
        resolve_model(catalog, options.provider.as_deref(), options.model.as_deref(), &usable).map_err(SessionError::Setup)?
    } else {
        let wishes = [
            (SESSION_MODEL, state.provider.clone(), state.model.clone()),
            ("the configured default", config.default_provider.clone(), config.default_model.clone()),
            (
                "the model used last",
                remembered.last_model.as_ref().map(|last| last.provider.clone()),
                remembered.last_model.as_ref().map(|last| last.model.clone()),
            ),
        ];
        let mut chosen = None;
        for (what, provider, model) in wishes {
            if provider.is_none() && model.is_none() {
                continue;
            }
            let resolved = resolve_model(catalog, provider.as_deref(), model.as_deref(), &usable);
            // A saved choice from the account picker outlives the in-memory listing. Resume
            // just that id offline, using the fixed endpoint. Only a request can say whether
            // the account still has it; do not fetch a listing or choose another id here.
            let restored = resolved.is_err() && matches!(what, SESSION_MODEL | "the model used last");
            let resolved = if restored {
                if let (Some(CODEX), Some(model), Some(entry)) = (provider.as_deref(), model.as_deref(), catalog.provider(CODEX))
                    && eligible_codex(entry)
                    && !entry.withdrawn_model(model)
                    && tau_ai::providers::codex::valid_model_slug(model)
                {
                    let mut entry = entry.clone();
                    entry.models.push(model.to_owned());
                    Ok((entry, model.to_owned()))
                } else {
                    resolved
                }
            } else {
                resolved
            };
            match resolved {
                Ok((entry, model)) if usable(&entry) => {
                    chosen = Some((entry, model));
                    break;
                }
                Ok((entry, model)) => {
                    // A resumed session that silently answers with another model would surprise.
                    let severity = if what == SESSION_MODEL { Severity::Warning } else { Severity::Info };
                    let message = format!("Skipped {what} ({}/{model}): {} has no credentials.", entry.name, entry.display_name);
                    diagnostics.push(ResourceDiagnostic::new("model", severity, message));
                }
                Err(error) => diagnostics.push(ResourceDiagnostic::new("model", Severity::Warning, format!("Skipped {what}: {error}"))),
            }
        }
        match chosen {
            Some(chosen) => chosen,
            None => {
                let entry = catalog.providers.iter().find(|entry| !entry.managed_local && usable(entry) && default_model(entry).is_ok()).ok_or_else(|| {
                    SessionError::Setup(
                        "No provider is ready to use. Run `tau login`, or set an API key such as ANTHROPIC_API_KEY or OPENAI_API_KEY. \
                         `tau providers` shows what Tau supports. For llama.cpp, run `tau local refresh` then choose a model explicitly."
                            .to_owned(),
                    )
                })?;
                (entry.clone(), default_model(entry).map_err(SessionError::Setup)?)
            }
        }
    };

    // The level the session itself recorded counts only for the model it recorded it for.
    let same_model = state.provider.as_deref() == Some(entry.name.as_str()) && state.model.as_deref() == Some(model.as_str());
    let key = ModelRef::new(&entry.name, &model).key();
    let remembered_level = parse_level(state.thinking_level.as_ref()).filter(|_| same_model).or_else(|| parse_level(remembered.thinking_levels.get(&key)));
    let thinking = startup_thinking_level(&entry, &model, options.thinking, remembered_level, config.default_thinking_level())
        .map_err(|error| SessionError::Setup(error.0))?;
    Ok(Selection { entry, model, thinking })
}

pub(super) fn restored_huggingface_route<'a>(state: &'a SessionState, model_id: &str, session_id: &str) -> Option<&'a str> {
    if state.provider.as_deref() != Some("huggingface") || state.model.as_deref() != Some(model_id) {
        return None;
    }
    for entry in state.path.iter().rev() {
        match &entry.kind {
            EntryKind::Message { message } => {
                if let Some(assistant) = message.as_assistant()
                    && assistant.provider == "huggingface"
                    && assistant.model == model_id
                    && let Some(route) = route_checkpoint(assistant, session_id)
                {
                    return route;
                }
            }
            EntryKind::ModelChange { .. } => break,
            _ => {}
        }
    }
    None
}

pub(super) fn huggingface_route_for(
    options: &SessionOptions,
    registrations: &Registrations,
    selection: &Selection,
    session_id: &str,
    route: Option<&str>,
) -> Option<HuggingFaceRoute> {
    (options.provider_override.is_none()
        && !registrations.provider_factories.contains_key(&selection.entry.name)
        && is_huggingface_router(&selection.entry, &selection.model))
    .then(|| HuggingFaceRoute::new(&selection.model, session_id, route))
}

/// The provider that serves a selection.
pub(crate) fn provider_for(
    options: &SessionOptions,
    registrations: &Registrations,
    credentials: &CredentialStore,
    selection: &Selection,
    route: Option<HuggingFaceRoute>,
) -> Result<Arc<dyn ModelProvider>, SessionError> {
    if let Some(provider) = &options.provider_override {
        return Ok(Arc::clone(provider));
    }
    if let Some(factory) = registrations.provider_factories.get(&selection.entry.name) {
        let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| factory.build(&selection.entry, &selection.model)));
        let panicked = || format!("The extension that serves provider {} panicked while setting it up.", selection.entry.name);
        return built
            .unwrap_or_else(|panic| {
                tau_agent::discard_panic(panic);
                Err(panicked())
            })
            .map_err(SessionError::Setup);
    }
    build_provider_with_route(&selection.entry, &selection.model, credentials, None, route).map_err(|error| SessionError::Setup(error.0))
}

pub(crate) fn request_options_for(selection: &Selection, session_id: &str) -> Result<RequestOptions, SessionError> {
    request_options(&selection.entry, &selection.model, selection.thinking, Some(session_id), None).map_err(|error| SessionError::Setup(error.0))
}

impl CodingSession {
    /// The active provider and model.
    pub fn model(&self) -> ModelRef {
        self.core().selection.model_ref()
    }

    /// The catalog entry of the active provider.
    pub fn provider_entry(&self) -> ProviderEntry {
        self.core().selection.entry.clone()
    }

    /// The active thinking level; `None` when the model has none to choose from.
    pub fn thinking_level(&self) -> Option<ThinkingLevel> {
        self.core().selection.thinking
    }

    pub fn available_thinking_levels(&self) -> Vec<ThinkingLevel> {
        let core = self.core();
        core.selection.entry.thinking_levels(&core.selection.model)
    }

    /// How a provider is authorized right now.
    pub fn auth_status(&self, provider: &str) -> Option<AuthStatus> {
        let core = self.core();
        core.catalog.provider(provider).map(|entry| auth_status(entry, &self.shared.credentials))
    }

    fn remembered(&self) -> State {
        State::load(&self.paths().state_file()).unwrap_or_default()
    }

    fn remember(&self, change: impl FnOnce(&mut State)) {
        if let Err(error) = State::update(&self.paths().state_file(), change) {
            self.notice(NoticeLevel::Warning, format!("Could not save your choice: {error}"));
        }
    }

    /// Every model of every provider, in each provider's configured order.
    pub fn model_choices(&self) -> Vec<ModelChoice> {
        let favorites = self.remembered().favorites;
        let core = self.core();
        let current = core.selection.model_ref();
        let overridden = self.shared.options.provider_override.is_some();
        let mut choices = Vec::new();
        for entry in &self.choice_catalog(&core).providers {
            let usable = overridden || auth_status(entry, &self.shared.credentials).is_usable();
            for model in &entry.models {
                let reference = ModelRef::new(&entry.name, model);
                choices.push(ModelChoice {
                    provider: entry.name.clone(),
                    provider_name: entry.display_name.clone(),
                    model: model.clone(),
                    name: entry.model_name(model),
                    usable,
                    favorite: favorites.contains(&reference),
                    current: reference == current,
                    unlisted: false,
                });
            }
        }
        if !choices.iter().any(|choice| choice.current) {
            let entry = &core.selection.entry;
            choices.push(ModelChoice {
                name: entry.model_name(&current.model),
                usable: overridden || auth_status(entry, &self.shared.credentials).is_usable(),
                provider_name: entry.display_name.clone(),
                favorite: favorites.contains(&current),
                current: true,
                unlisted: true,
                model: current.model,
                provider: current.provider,
            });
        }
        choices
    }

    /// The models `cycle_favorite_model` steps through.
    pub fn favorite_models(&self) -> Vec<ModelRef> {
        self.remembered().favorites
    }

    /// Add or remove a favorite. Returns whether the model is a favorite afterwards.
    pub fn toggle_favorite(&self, model: ModelRef) -> bool {
        let mut favorite = false;
        self.remember(|state| favorite = state.toggle_favorite(model));
        favorite
    }

    /// Switch to the model after (or before) the active one among the favorites that can be
    /// used. `None` when there is nothing to switch to.
    pub async fn cycle_favorite_model(&self, reverse: bool) -> Result<Option<ModelRef>, SessionError> {
        let choices = self.model_choices();
        let favorites: Vec<&ModelChoice> = choices.iter().filter(|choice| choice.favorite && choice.usable).collect();
        if favorites.is_empty() || (favorites.len() == 1 && favorites[0].current) {
            return Ok(None);
        }
        let position = favorites.iter().position(|choice| choice.current);
        let next = match (position, reverse) {
            (Some(index), false) => (index + 1) % favorites.len(),
            (Some(index), true) => (index + favorites.len() - 1) % favorites.len(),
            (None, false) => 0,
            (None, true) => favorites.len() - 1,
        };
        let choice = favorites[next];
        self.set_model(&choice.provider, &choice.model).await.map(Some)
    }

    /// Switch to a model written as `provider/model` or as a bare model name.
    pub async fn set_model_spec(&self, spec: &str) -> Result<ModelRef, SessionError> {
        let (entry, model) = {
            let core = self.core();
            let overridden = self.shared.options.provider_override.is_some();
            let usable = |entry: &ProviderEntry| overridden || auth_status(entry, &self.shared.credentials).is_usable();
            // A bare name that the active provider has stays with the active provider.
            let spec = spec.trim();
            let current = core.selection.model_ref();
            if spec == current.model || spec == current.key() {
                return Ok(current);
            }
            let catalog = self.choice_catalog(&core);
            let active = catalog.provider(&current.provider).filter(|entry| entry.has_model(spec));
            if let Some(active) = active {
                (active.clone(), spec.to_owned())
            } else {
                resolve_model(&catalog, None, Some(spec), &usable).map_err(SessionError::Invalid)?
            }
        };
        self.set_model(&entry.name, &model).await
    }

    /// Switch model. A running agent uses the new model from its next request.
    pub async fn set_model(&self, provider: &str, model: &str) -> Result<ModelRef, SessionError> {
        let (selection, previous, registrations, session_id) = {
            let core = self.core();
            let current = core.selection.model_ref();
            if current.provider == provider && current.model == model {
                return Ok(current);
            }
            let overridden = self.shared.options.provider_override.is_some();
            let usable = |entry: &ProviderEntry| overridden || auth_status(entry, &self.shared.credentials).is_usable();
            let (entry, model) = resolve_model(&self.choice_catalog(&core), Some(provider), Some(model), &usable).map_err(SessionError::Invalid)?;
            // The level the user last chose for this model, else the level in use if the new
            // model has it, else what a new session would start at.
            let key = ModelRef::new(&entry.name, &model).key();
            let remembered = parse_level(self.remembered().thinking_levels.get(&key));
            let preferred = core.selection.thinking.or_else(|| self.shared.options.config.default_thinking_level());
            let thinking = startup_thinking_level(&entry, &model, None, remembered, preferred).map_err(|error| SessionError::Invalid(error.0))?;
            (Selection { entry, model, thinking }, core.selection.clone(), core.registrations.clone(), core.header.id.clone())
        };
        if selection.model_ref() == previous.model_ref() {
            return Ok(selection.model_ref());
        }
        let route = huggingface_route_for(&self.shared.options, &registrations, &selection, &session_id, None);
        let provider = provider_for(&self.shared.options, &registrations, &self.shared.credentials, &selection, route.clone())?;
        let request = request_options_for(&selection, &session_id)?;
        let supports_images = request.supports_images;
        self.shared.harness.update_config(|config| {
            config.provider = provider;
            config.model = selection.model.clone();
            config.options = request;
        });
        self.shared.tool_env.set_image_support(if supports_images { ImageSupport::Supported } else { ImageSupport::Unsupported });
        let reference = selection.model_ref();
        let thinking = selection.thinking;
        {
            let mut core = self.core();
            core.selection = selection;
            core.huggingface_route = route;
            core.usage_cache = None;
            core.limits = None;
            core.limits_error = None;
        }
        self.remember(|state| state.last_model = Some(reference.clone()));

        let mut entries = vec![EntryKind::ModelChange { provider: Some(reference.provider.clone()), model: reference.model.clone() }];
        if thinking != previous.thinking {
            entries.push(EntryKind::ThinkingLevelChange { thinking_level: thinking.map(|level| level.as_str().to_owned()) });
        }
        self.append(entries, false).await;
        self.emit(SessionEvent::ModelChanged { provider: reference.provider.clone(), model: reference.model.clone() }).await;
        if thinking != previous.thinking {
            self.emit(SessionEvent::ThinkingLevelChanged { level: thinking.map(|level| level.as_str().to_owned()) }).await;
        }
        self.discover_model_limits();
        Ok(reference)
    }

    /// Set the thinking level. It must be one the active model has.
    pub async fn set_thinking_level(&self, level: ThinkingLevel) -> Result<ThinkingLevel, SessionError> {
        let (selection, session_id) = {
            let core = self.core();
            let selection = &core.selection;
            let levels = selection.entry.thinking_levels(&selection.model);
            if levels.is_empty() {
                return Err(SessionError::Invalid(format!("Thinking levels are not available for {}.", selection.model_ref().key())));
            }
            if !levels.contains(&level) {
                let names: Vec<&str> = levels.iter().map(|level| level.as_str()).collect();
                let message = format!("Thinking level {level} is not available for {}. Available levels: {}", selection.model_ref().key(), names.join(", "));
                return Err(SessionError::Invalid(message));
            }
            (Selection { thinking: Some(level), ..selection.clone() }, core.header.id.clone())
        };
        if self.thinking_level() == Some(level) {
            return Ok(level);
        }
        let request = request_options_for(&selection, &session_id)?;
        self.shared.harness.update_config(|config| config.options = request);
        let key = selection.model_ref().key();
        self.core().selection = selection;
        self.remember(|state| {
            state.thinking_levels.insert(key, level.as_str().to_owned());
        });
        self.append(vec![EntryKind::ThinkingLevelChange { thinking_level: Some(level.as_str().to_owned()) }], false).await;
        self.emit(SessionEvent::ThinkingLevelChanged { level: Some(level.as_str().to_owned()) }).await;
        Ok(level)
    }

    /// Step to the next thinking level of the active model. `None` when it has none.
    pub async fn cycle_thinking_level(&self) -> Result<Option<ThinkingLevel>, SessionError> {
        let levels = self.available_thinking_levels();
        let Some(current) = self.thinking_level().or(levels.first().copied()) else { return Ok(None) };
        if levels.is_empty() {
            return Ok(None);
        }
        self.set_thinking_level(current.next_in(&levels)).await.map(Some)
    }

    /// Build the provider again, after credentials changed (a login or a new API key).
    pub fn refresh_provider(&self) -> Result<(), SessionError> {
        let (selection, registrations, route) = {
            let core = self.core();
            (core.selection.clone(), core.registrations.clone(), core.huggingface_route.clone())
        };
        let provider = provider_for(&self.shared.options, &registrations, &self.shared.credentials, &selection, route)?;
        self.shared.harness.update_config(|config| config.provider = provider);
        self.discover_model_limits();
        Ok(())
    }

    /// Remove the saved credentials of a provider. Says what is left to authorize it, if
    /// anything: an environment variable keeps working.
    pub fn logout(&self, provider: &str) -> Result<String, SessionError> {
        let entry = {
            let core = self.core();
            core.catalog.provider(provider).cloned().ok_or_else(|| SessionError::Invalid(unknown_provider(&core.catalog, provider)))?
        };
        let removed = self.shared.credentials.remove(entry.credential_key()).map_err(|error| SessionError::Setup(error.to_string()))?;
        if !removed {
            return Ok(format!("No saved credentials for {}.", entry.display_name));
        }
        let mut message = format!("Removed the saved credentials for {}.", entry.display_name);
        let status = auth_status(&entry, &self.shared.credentials);
        if status.is_usable() {
            message.push_str(&format!(" It can still be used: {}.", status.describe()));
        } else if self.model().provider == entry.name {
            // Forget the model as the one to start with, so the next start does not fail on it.
            self.remember(|state| {
                if state.last_model.as_ref().is_some_and(|last| last.provider == entry.name) {
                    state.last_model = None;
                }
            });
            message.push_str(" The active model belongs to it: choose another with /model, or log in again.");
        }
        Ok(message)
    }

    /// Ask the provider for the live limits of the active model, in the background. The
    /// answer replaces the catalog's context window when it arrives.
    pub(crate) fn discover_model_limits(&self) {
        if self.shared.options.config.model_discovery_offline() {
            return;
        }
        let weak = Arc::downgrade(&self.shared);
        let reference = {
            let core = self.core();
            let reference = core.selection.model_ref();
            // Built-in Codex inventory happens only from the picker. A provider supplied
            // by an embedding application or an extension may implement its own discovery.
            if core.selection.entry.api_for(&reference.model) == Api::OpenAiCodexResponses
                && self.shared.options.provider_override.is_none()
                && !core.registrations.provider_factories.contains_key(&reference.provider)
            {
                return;
            }
            reference
        };
        let provider = self.shared.harness.config().provider;
        tokio::spawn(async move {
            let result = tokio::time::timeout(LIMITS_DISCOVERY_TIMEOUT, provider.discover_model_limits(&reference.model)).await;
            let Some(session) = CodingSession::from_weak(&weak) else { return };
            let mut core = session.core();
            if session.is_closed() || core.selection.model_ref() != reference || !Arc::ptr_eq(&provider, &session.shared.harness.config().provider) {
                return;
            }
            match result {
                Ok(Ok(Some(limits))) => {
                    core.limits = Some((reference, limits));
                    core.limits_error = None;
                }
                Ok(Ok(None)) => {}
                Ok(Err(error)) => core.limits_error = Some(error.to_string()),
                Err(_) => core.limits_error = Some("the provider did not answer in time".to_owned()),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(items: &[&str]) -> Vec<String> {
        items.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn one_wrong_character_is_answered_with_the_name_it_resembled() {
        let models = names(&["claude-opus-4-1", "claude-sonnet-4-5", "gpt-4o"]);
        assert_eq!(nearest("claude-sonnet-4.5", &models, 3), ["claude-sonnet-4-5"], "the dot is the typo");
        // Case is not a difference worth making the person notice.
        assert_eq!(nearest("CLAUDE-SONNET-4.5", &models, 3), ["claude-sonnet-4-5"]);
        // Nothing close is said nothing about: a suggestion that is a guess is worse than the list.
        assert!(nearest("zebra", &models, 3).is_empty());
    }

    #[test]
    fn a_stem_matches_everything_it_starts() {
        let models = names(&["claude-sonnet-4-5", "claude-sonnet-4-6", "gpt-4o"]);
        assert_eq!(nearest("sonnet", &models, 3), ["claude-sonnet-4-5", "claude-sonnet-4-6"], "both, shortest first");
        // Typing less than the name is the other half of the same mistake.
        assert_eq!(nearest("claude-sonnet-4-5-2025-05-14", &names(&["claude-sonnet-4-5"]), 3), ["claude-sonnet-4-5"]);
    }

    #[test]
    fn at_most_three_are_offered_and_the_nearest_leads() {
        let models = names(&["model-a", "model-ab", "model-abc", "model-abcd", "model-abce"]);
        let found = nearest("model-a", &models, 3);
        assert_eq!(found.len(), 3, "{found:?}");
        assert_eq!(found[0], "model-a", "an exact-enough name comes first");
    }

    #[test]
    fn distance_counts_single_characters_and_not_bytes() {
        assert_eq!(edits("kitten", "sitting"), 3);
        assert_eq!(edits("", "abc"), 3);
        assert_eq!(edits("same", "same"), 0);
        // Counted as characters, not bytes: `é` against `e` plus a combining acute is two edits,
        // where the five bytes involved would have said three, and the bound would mean nothing.
        assert_eq!(edits("é", "e\u{301}"), 2);
    }

    #[test]
    fn a_bare_typo_is_answered_with_the_provider_who_has_it() {
        let catalog = Catalog::builtin().unwrap();
        // Matched on the model name, so a provider's prefix does not swamp the distance, and
        // answered as a key: who has the model is the thing the person did not know.
        // A dropped letter, and not a name the catalog happens to sell under a different spelling.
        let found = nearest_model(&catalog, "claud-sonnet-4-5", 3);
        assert!(!found.is_empty(), "the built-in catalog has a claude sonnet to suggest: {found:?}");
        assert!(found.iter().all(|key| key.contains("claude-sonnet")), "{found:?}");
        assert!(found.iter().any(|key| key.ends_with("claude-sonnet-4-5")), "the one-letter-away name leads: {found:?}");
        assert!(found[0].contains('/'), "the answer says who has it: {found:?}");
        // A stem finds every model that starts that way, across providers.
        let sonnets = nearest_model(&catalog, "sonnet", 20);
        assert!(sonnets.len() > 1, "{sonnets:?}");
        assert!(sonnets.iter().all(|key| key.contains("sonnet")), "{sonnets:?}");
        assert!(nearest_model(&catalog, "zebra", 3).is_empty(), "nothing is invented");
    }

    #[test]
    fn a_mistyped_provider_does_not_hide_the_model_that_exists() {
        let catalog = Catalog::builtin().unwrap();
        // Comparing only model names put a gateway's dot-spelled `anthropic/claude-sonnet-4.5`
        // above `anthropic/claude-sonnet-4-5`, which is one character from what was typed. The key
        // is measured too, so the model the person can actually ask for leads.
        let found = nearest_model(&catalog, "antropic/claude-sonnet-4-5", 3);
        assert_eq!(found.first().map(String::as_str), Some("anthropic/claude-sonnet-4-5"), "{found:?}");
    }

    #[test]
    fn the_two_messages_a_typo_meets() {
        let catalog = Catalog::builtin().unwrap();
        assert!(unknown_provider(&catalog, "antropic").contains("Did you mean `anthropic`"), "{}", unknown_provider(&catalog, "antropic"));
        // A provider with many models is not a wall of text.
        let entry = catalog.provider("anthropic").unwrap();
        let near = unknown_model(entry, "claude-sonnet-4.6");
        assert!(near.contains("Did you mean"), "{near}");
        let far = unknown_model(entry, "gpt-4o");
        assert!(!far.contains("Available models: gpt"), "{far}");
        assert!(far.contains("lists them") || far.contains("Did you mean"), "either a suggestion or a pointer, not a page: {far}");
    }
}
