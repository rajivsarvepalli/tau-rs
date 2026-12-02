//! Updating choices is separate from choosing a model. The open conversation keeps its
//! provider and its settings even when a refresh removes that model from the picker.

use std::borrow::Cow;
use std::time::Duration;

use tau_ai::{CancellationToken, InputModality, RuntimeModelCatalog, RuntimeModelLimits};

use super::{CodingSession, Core};
use crate::catalog::{Catalog, ProviderEntry};
use crate::catalog_refresh::{self, Cache, RefreshError};
use crate::provider_runtime::{codex_account, discover_codex_inventory, eligible_codex};
use crate::thinking::ThinkingLevel;

pub(super) const CODEX: &str = "openai-codex";

pub(crate) struct AccountModels {
    account_id: String,
    rows: RuntimeModelCatalog,
}

impl CodingSession {
    /// Whether the model picker may ask for fresh model lists. Scripted and offline sessions
    /// use their existing catalog and never start a refresh.
    pub fn can_refresh_model_choices(&self) -> bool {
        !self.is_closed()
            && !self.config().model_discovery_offline()
            && self.shared.options.provider_override.is_none()
            && (self.shared.options.use_public_model_cache || self.codex_inventory_entry(&self.core()).is_some())
    }

    fn codex_inventory_entry<'a>(&self, core: &'a Core) -> Option<&'a ProviderEntry> {
        let entry = core.catalog.provider(CODEX)?;
        (eligible_codex(entry) && !core.registrations.provider_factories.contains_key(CODEX)).then_some(entry)
    }

    /// Refresh the choices while a frontend is showing them. Network and disk work happen
    /// outside the session lock. The two public sources are one transaction; Codex is separate.
    /// The return value is a short notice for each failed source.
    pub async fn refresh_model_choices(&self, signal: &CancellationToken) -> Vec<String> {
        if signal.is_cancelled() || !self.can_refresh_model_choices() {
            return Vec::new();
        }
        // Link closing the session to the request, including the cache's final pre-write check.
        let stop = signal.child_token();
        let mut notices = Vec::new();
        let codex = self.codex_inventory_entry(&self.core()).cloned();
        let public_work = async {
            if !self.shared.options.use_public_model_cache {
                return Ok(None);
            }
            let paths = self.paths().clone();
            catalog_refresh::refresh_public_models(&paths, false, false, &stop).await?;
            let read =
                tokio::task::spawn_blocking(move || Cache::read(&paths.models_cache_file())).await.map_err(|error| RefreshError::Cache(error.to_string()))?;
            Ok::<_, RefreshError>(Some(read))
        };
        let account_work = async {
            let Some(entry) = &codex else { return Ok(None) };
            tokio::time::timeout(Duration::from_secs(15), discover_codex_inventory(entry, &self.shared.credentials))
                .await
                .map_err(|_| "The Codex model list did not answer in time.".to_owned())?
                .map(|snapshot| snapshot.map(|(account_id, rows)| AccountModels { account_id, rows }))
                .map_err(|error| error.to_string())
        };
        let (public, account) = tokio::select! {
            biased;
            () = signal.cancelled() => return notices,
            () = self.shared.close_requested.cancelled() => { stop.cancel(); return notices; }
            results = async { tokio::join!(public_work, account_work) } => results,
        };
        if signal.is_cancelled() || self.is_closed() {
            return notices;
        }
        let mut core = self.core();
        match public {
            Ok(Some(cache)) => {
                let catalog = self.shared.options.catalog.clone().with_user_tables(core.registrations.providers.clone());
                match catalog {
                    Ok(mut catalog) => {
                        if let Some(cache) = &cache {
                            catalog_refresh::apply(&mut catalog, cache);
                        }
                        retain_local(&core.catalog, &mut catalog);
                        core.catalog = catalog;
                        core.public_models = cache;
                    }
                    Err(error) => notices.push(format!("Could not apply refreshed models: {error}")),
                }
            }
            Err(error) => notices.push(error.to_string()),
            Ok(None) => {}
        }
        match account {
            Ok(models) => self.install_account_models(&mut core, models),
            Err(error) => {
                core.codex_models = None;
                notices.push(error);
            }
        }
        notices
    }

    fn account_rows<'a>(&self, core: &'a Core) -> Option<&'a RuntimeModelCatalog> {
        let snapshot = core.codex_models.as_ref()?;
        let entry = self.codex_inventory_entry(core)?;
        let account_id = codex_account(entry, &self.shared.credentials)?;
        (account_id == snapshot.account_id).then_some(&snapshot.rows)
    }

    fn install_account_models(&self, core: &mut Core, models: Option<AccountModels>) {
        core.codex_models = models.filter(|models| {
            self.codex_inventory_entry(core).is_some_and(|entry| {
                codex_account(entry, &self.shared.credentials).as_deref() == Some(models.account_id.as_str())
                    && models.rows.models.iter().any(|row| !entry.withdrawn_model(&row.id))
            })
        });
    }

    /// The catalog used for a choice in this session. Account capabilities are never put into
    /// the base catalog, settings, or the public cache.
    pub(super) fn choice_catalog<'a>(&self, core: &'a Core) -> Cow<'a, Catalog> {
        let Some(rows) = self.account_rows(core) else { return Cow::Borrowed(&core.catalog) };
        let mut catalog = core.catalog.clone();
        if let Some(entry) = catalog.providers.iter_mut().find(|entry| entry.name == CODEX) {
            overlay_account(entry, rows);
        }
        Cow::Owned(catalog)
    }

    pub(crate) fn account_limits(&self, core: &Core, provider: &str, model: &str) -> Option<RuntimeModelLimits> {
        if provider != CODEX {
            return None;
        }
        self.account_rows(core)?.model(model)?.limits
    }

    /// For a new conversation in the same run, take only the model picked by the user. Keep
    /// the account's other choices scoped to the old session.
    pub(crate) fn carry_selected_model(&self, base: &mut Catalog, core: &Core) {
        let selected = &core.selection;
        if let Some(entry) = base.providers.iter_mut().find(|entry| entry.name == selected.entry.name)
            && !entry.has_model(&selected.model)
            && !entry.withdrawn_model(&selected.model)
        {
            entry.models.push(selected.model.clone());
            if eligible_codex(entry) {
                // The id is the user's choice. Account metadata does not cross sessions.
                return;
            }
            if let Some(metadata) = selected.entry.metadata(&selected.model) {
                entry.model_metadata.insert(selected.model.clone(), metadata.clone());
            }
            if let Some(window) = selected.entry.context_windows.get(&selected.model) {
                entry.context_windows.insert(selected.model.clone(), *window);
            }
            if selected.entry.thinking_models.contains(&selected.model) && !entry.thinking_models.contains(&selected.model) {
                entry.thinking_models.push(selected.model.clone());
            }
        }
    }
}

pub(super) fn retain_local(old: &Catalog, next: &mut Catalog) {
    if next.provider(crate::local::PROVIDER).is_none()
        && let Some(entry) = old.provider(crate::local::PROVIDER).filter(|entry| entry.managed_local)
    {
        next.providers.push(entry.clone());
    }
}

fn overlay_account(entry: &mut ProviderEntry, reported: &RuntimeModelCatalog) {
    let models: Vec<_> = reported.models.iter().filter(|row| !entry.withdrawn_model(&row.id)).collect();
    entry.models = models.iter().map(|row| row.id.clone()).collect();
    if entry.default_model.as_ref().is_some_and(|model| !entry.has_model(model)) {
        entry.default_model = entry.models.first().cloned();
    }
    let only_named_thinking = !entry.thinking_models.is_empty();
    for row in models {
        let saved = entry.model_metadata.entry(row.id.clone()).or_default();
        if row.name.is_some() {
            saved.name.clone_from(&row.name);
        }
        saved.input = row
            .input_modalities
            .iter()
            .map(|kind| {
                match kind {
                    InputModality::Text => "text",
                    InputModality::Image => "image",
                }
                .to_owned()
            })
            .collect();
        if !row.thinking_levels.is_empty() {
            if only_named_thinking && !entry.thinking_models.contains(&row.id) {
                entry.thinking_models.push(row.id.clone());
            }
            saved.reasoning = Some(true);
            saved.unsupported_thinking_levels.clear();
            for level in ThinkingLevel::ALL {
                let name = level.as_str();
                if row.thinking_levels.iter().any(|advertised| advertised == name) {
                    let wire_value = if level == ThinkingLevel::Off { "none" } else { name };
                    saved.thinking_level_map.insert(name.to_owned(), wire_value.to_owned());
                } else {
                    saved.thinking_level_map.remove(name);
                    saved.unsupported_thinking_levels.push(name.to_owned());
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "model_inventory_tests.rs"]
mod tests;
