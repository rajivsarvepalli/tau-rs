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

fn unknown_provider(catalog: &Catalog, name: &str) -> String {
    let names: Vec<&str> = catalog.providers.iter().map(|provider| provider.name.as_str()).collect();
    format!("Unknown provider: {name}. Available providers: {}", names.join(", "))
}

fn unknown_model(entry: &ProviderEntry, model: &str) -> String {
    let mut models = entry.models.clone();
    models.sort();
    format!("Model {model} is not configured for provider {}. Available models: {}", entry.name, models.join(", "))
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
                None => Err(format!("Unknown model: {model}. Write it as provider/model; `tau models` lists what is available.")),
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
