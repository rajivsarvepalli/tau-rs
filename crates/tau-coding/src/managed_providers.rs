//! `providers.json`: providers added through `tau login`, most often a model served by a
//! local OpenAI-compatible endpoint.
//!
//! Unlike `config.toml`, which belongs to the user and Tau never rewrites, this file is owned
//! by Tau. It holds only connection facts (a name, a base URL, the model ids); a key is never
//! written here. The key lives in `credentials.json` under the provider's credential name, so
//! the same request-time path that reads a saved key for a built-in provider reads it here too.

use std::collections::BTreeMap;
use std::path::Path;

use reqwest::Url;
use serde::{Deserialize, Serialize};

use crate::catalog::{Catalog, ModelMetadata, ProviderKind, ProviderTable};
use crate::fsutil::{FileLock, write_private_atomic};
use crate::paths::TauPaths;
use crate::provider_probe::ModelFacts;
use crate::thinking::ThinkingLevel;

/// The `compat.thinkingFormat` names an OpenAI-compatible server understands.
pub const THINKING_FORMATS: [&str; 7] = ["openai", "openrouter", "zai", "qwen", "qwen-chat-template", "deepseek", "together"];

/// Normalize a thinking format word, or `None` when it is blank or unknown.
pub fn normalize_thinking_format(value: &str) -> Option<String> {
    let value = value.trim().to_ascii_lowercase();
    if value.is_empty() {
        return None;
    }
    THINKING_FORMATS.iter().find(|name| *name == &value).map(|name| (*name).to_owned())
}

pub const VERSION: u32 = 1;
const FILE_LIMIT: u64 = 1024 * 1024;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ManagedError(String);

impl ManagedError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

/// One provider as saved by `tau login`. The protocol is always OpenAI-compatible here; other
/// protocols stay in `config.toml`, where every field of a table can be written out.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ManagedProvider {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// The base URL, already normalized to a root with no trailing slash or `/v1`.
    pub base_url: String,
    /// The name the saved key is stored under. Defaults to the provider name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    /// The thinking levels the server accepts, by Tau's name (off, minimal, low, medium,
    /// high, xhigh, max). Empty means Tau offers none and sends no reasoning effort. When set,
    /// an OpenAI-compatible server receives the choice as `reasoning_effort`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub thinking_levels: Vec<String>,
    /// The request field a thinking level is sent as, for an OpenAI-compatible server that
    /// differs from `reasoning_effort`: one of openai, openrouter, zai, qwen, qwen-chat-template,
    /// deepseek, together. Empty means the OpenAI default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_format: Option<String>,
    /// The level the server uses for a request that names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_default: Option<String>,
    /// What the server said about each of its models, for a server that serves models with
    /// different reasoning. A model missing here takes the provider's own `thinkingLevels`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_thinking: BTreeMap<String, ModelThinking>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub context_windows: BTreeMap<String, u64>,
}

/// The reasoning a single model of a saved provider reports.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelThinking {
    /// The levels this model takes, by Tau's name. Empty means it does not reason.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub levels: Vec<String>,
    /// The word this model takes for a level, where it differs from Tau's name for it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub level_words: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_level: Option<String>,
}

impl ManagedProvider {
    /// The inference URL Tau sends OpenAI Chat Completions requests to.
    fn inference_base(root: &str) -> String {
        format!("{root}/v1")
    }

    /// The levels every model of this provider accepts between them, in Tau's order.
    fn thinking_union(&self) -> Vec<ThinkingLevel> {
        let mut levels: Vec<ThinkingLevel> = self
            .thinking_levels
            .iter()
            .chain(self.model_thinking.values().flat_map(|thinking| thinking.levels.iter()))
            .filter_map(|name| name.parse().ok())
            .collect();
        levels.sort_by_key(|level| ThinkingLevel::ALL.iter().position(|candidate| candidate == level).unwrap_or(usize::MAX));
        levels.dedup();
        levels
    }

    /// The levels one model takes: what it reported, or what the provider says for all of them.
    fn levels_for(&self, model: &str) -> Vec<ThinkingLevel> {
        match self.model_thinking.get(model) {
            Some(thinking) => thinking.levels.iter().filter_map(|name| name.parse().ok()).collect(),
            None => self.thinking_union().into_iter().filter(|level| self.thinking_levels.iter().any(|name| name == level.as_str())).collect(),
        }
    }

    /// Per-model facts, so that a server whose models differ does not offer a level one of them
    /// rejects. Only models that reported something get a table of their own.
    fn model_metadata(&self) -> BTreeMap<String, ModelMetadata> {
        let union = self.thinking_union();
        self.models
            .iter()
            .filter(|model| self.model_thinking.contains_key(*model) || self.context_windows.contains_key(*model))
            .map(|model| {
                let levels = self.levels_for(model);
                let missing: Vec<String> = union.iter().filter(|level| !levels.contains(level)).map(|level| level.as_str().to_owned()).collect();
                let thinking = self.model_thinking.get(model);
                let metadata = ModelMetadata {
                    reasoning: Some(!levels.is_empty()),
                    context_window: self.context_windows.get(model).copied(),
                    thinking_level_map: thinking.map(|thinking| thinking.level_words.clone()).unwrap_or_default(),
                    unsupported_thinking_levels: missing,
                    ..ModelMetadata::default()
                };
                (model.clone(), metadata)
            })
            .collect()
    }

    /// The default level, when the provider names one and its models can take it.
    fn default_level(&self) -> Option<String> {
        let default = self.thinking_default.as_deref()?.to_owned();
        self.thinking_union().iter().any(|level| level.as_str() == default).then_some(default)
    }

    /// Save what a server reported about the models it serves. Levels, the words it takes, its own
    /// default and the context each model was loaded with all come from the model list. A model the
    /// server did not mention is left as the provider describes it, and a level the user named by
    /// hand is kept: what is recorded is the union, never the shorter of the two.
    pub fn record_facts(&mut self, facts: &[ModelFacts]) {
        let mut defaults: Vec<String> = Vec::new();
        for model in facts.iter().filter(|model| self.models.iter().any(|listed| listed == &model.id)) {
            self.model_thinking.insert(
                model.id.clone(),
                ModelThinking {
                    levels: model.level_names(),
                    level_words: model.level_words.clone(),
                    default_level: model.default_level.map(|level| level.as_str().to_owned()),
                },
            );
            if let Some(window) = model.context_window {
                self.context_windows.insert(model.id.clone(), window);
            }
            defaults.extend(model.default_level.map(|level| level.as_str().to_owned()));
        }
        let union: Vec<String> = self.thinking_union().iter().map(|level| level.as_str().to_owned()).collect();
        if !union.is_empty() {
            self.thinking_levels = union;
        }
        if self.thinking_default.is_none() {
            self.thinking_default = defaults.into_iter().next();
        }
    }

    pub fn to_table(&self) -> ProviderTable {
        let union = self.thinking_union();
        let levels: Vec<String> = union.iter().map(|level| level.as_str().to_owned()).collect();
        let metadata = self.model_metadata();
        ProviderTable {
            name: self.name.clone(),
            display_name: self.display_name.clone(),
            kind: Some(ProviderKind::OpenAiCompatible),
            base_url: Some(Self::inference_base(&self.base_url)),
            credential_name: self.credential_name.clone(),
            auth_methods: Some(vec!["api_key".to_owned()]),
            api_key_env: self.api_key_env.clone(),
            models: (!self.models.is_empty()).then(|| self.models.clone()),
            default_model: self.default_model.clone(),
            thinking_levels: (!levels.is_empty()).then_some(levels),
            thinking_default: self.default_level(),
            model_metadata: (!metadata.is_empty()).then_some(metadata),
            compat: self.thinking_format.clone().map(|format| serde_json::Map::from_iter([("thinkingFormat".to_owned(), serde_json::Value::String(format))])),
            context_windows: (!self.context_windows.is_empty()).then(|| self.context_windows.clone()),
            ..ProviderTable::default()
        }
    }
}

/// A root URL with no scheme surprises: HTTPS, or HTTP only for a loopback host. Rejects
/// embedded credentials, a query, a fragment, and a trailing `/v1` (which Tau adds itself).
pub fn normalize_base_url(value: &str) -> Result<String, ManagedError> {
    let invalid = || ManagedError::new("Enter a valid server URL, for example http://localhost:11434/v1.");
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed.len() > 2048
        || trimmed.chars().any(|ch| ch.is_control() || matches!(ch, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
    {
        return Err(invalid());
    }
    let url = Url::parse(trimmed).map_err(|_| invalid())?;
    let loopback =
        url.host_str().is_some_and(|host| host == "localhost" || host.trim_matches(['[', ']']).parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback()));
    if url.host().is_none() || !url.username().is_empty() || url.password().is_some() || url.query().is_some() || url.fragment().is_some() {
        return Err(ManagedError::new("The server URL cannot contain credentials, a query, or a fragment."));
    }
    if url.scheme() != "https" && !(url.scheme() == "http" && loopback) {
        return Err(ManagedError::new("Use HTTPS for a remote server. Only a loopback address can use plain HTTP."));
    }
    // Rebuild the root from the scheme and the authority `Url` already normalized, then the
    // path with any trailing slash and a trailing `/v1` removed. Tau adds `/v1` back at send time.
    let path = url.path().trim_end_matches('/');
    let path = path.strip_suffix("/v1").unwrap_or(path).trim_end_matches('/');
    Ok(format!("{}://{}{}", url.scheme(), url.authority(), path))
}

/// The whole file Tau owns. An unknown or damaged file is treated as empty by readers through
/// `load`, but a version from the future is refused so it is never silently overwritten.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ManagedProviders {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub providers: Vec<ManagedProvider>,
}

impl ManagedProviders {
    fn read(path: &Path) -> Result<Self, ManagedError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(ManagedError::new(format!("could not read {}: {error}", path.display()))),
        };
        if std::fs::metadata(path).is_ok_and(|meta| meta.len() > FILE_LIMIT) {
            return Err(ManagedError::new("the providers file is too large"));
        }
        let parsed: Self = serde_json::from_str(&text).map_err(|error| ManagedError::new(format!("{} is not valid Tau providers: {error}", path.display())))?;
        if parsed.version > VERSION {
            return Err(ManagedError::new(format!("{} was written by a newer Tau", path.display())));
        }
        Ok(Self { version: VERSION, ..parsed })
    }

    /// Why the providers file cannot be used, if it cannot. `load` answers "no providers" for a
    /// damaged file, which is right for starting a session and wrong for a report: a person who
    /// asks what is wrong deserves the difference between none saved and one that cannot be read.
    pub fn problem(paths: &TauPaths) -> Option<String> {
        Self::read(&paths.providers_file()).err().map(|error| error.to_string())
    }

    /// Providers added by `tau login`. A damaged or future file yields none rather than failing
    /// startup; the guided add path reports the error to the user directly.
    pub fn load(paths: &TauPaths) -> Vec<ManagedProvider> {
        Self::read(&paths.providers_file()).map(|file| file.providers).unwrap_or_default()
    }

    /// Insert or replace the provider with the same name, then write the file atomically.
    pub fn upsert(paths: &TauPaths, provider: ManagedProvider) -> Result<Self, ManagedError> {
        let path = paths.providers_file();
        let _lock = FileLock::acquire(&path).map_err(|error| ManagedError::new(format!("could not lock {}: {error}", path.display())))?;
        let mut file = Self::read(&path)?;
        match file.providers.iter_mut().find(|existing| existing.name == provider.name) {
            Some(existing) => *existing = provider,
            None => file.providers.push(provider),
        }
        file.version = VERSION;
        let mut text = serde_json::to_string_pretty(&file).map_err(|error| ManagedError::new(error.to_string()))?;
        text.push('\n');
        write_private_atomic(&path, text.as_bytes()).map_err(|error| ManagedError::new(format!("could not write {}: {error}", path.display())))?;
        Ok(file)
    }

    pub fn remove(paths: &TauPaths, name: &str) -> Result<Option<ManagedProvider>, ManagedError> {
        let path = paths.providers_file();
        let _lock = FileLock::acquire(&path).map_err(|error| ManagedError::new(format!("could not lock {}: {error}", path.display())))?;
        let mut file = Self::read(&path)?;
        let index = file.providers.iter().position(|provider| provider.name == name);
        let removed = index.map(|index| file.providers.remove(index));
        if removed.is_some() {
            file.version = VERSION;
            let mut text = serde_json::to_string_pretty(&file).map_err(|error| ManagedError::new(error.to_string()))?;
            text.push('\n');
            write_private_atomic(&path, text.as_bytes()).map_err(|error| ManagedError::new(format!("could not write {}: {error}", path.display())))?;
        }
        Ok(removed)
    }
}

/// Add saved providers to a catalog. A provider explicitly defined in `config.toml` or shipped
/// in the catalog wins: the managed one is skipped so an edit there is never shadowed.
pub fn with_managed_providers(mut catalog: Catalog, paths: &TauPaths) -> Catalog {
    for provider in ManagedProviders::load(paths) {
        if catalog.provider(&provider.name).is_some() {
            continue;
        }
        let table = provider.to_table();
        match catalog.clone().with_user_tables(vec![table]) {
            Ok(merged) => catalog = merged,
            Err(_) => continue,
        }
    }
    catalog
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(dir: &tempfile::TempDir) -> TauPaths {
        TauPaths::new(dir.path().join("tau"), dir.path().join("agents"))
    }

    #[test]
    fn base_urls_normalize_to_a_root() {
        assert_eq!(normalize_base_url("http://localhost:11434/v1").unwrap(), "http://localhost:11434");
        assert_eq!(normalize_base_url("http://127.0.0.1:8080/").unwrap(), "http://127.0.0.1:8080");
        assert_eq!(normalize_base_url("https://llm.example.com/v1").unwrap(), "https://llm.example.com");
        assert!(normalize_base_url("http://example.com").is_err(), "remote http is refused");
        assert!(normalize_base_url("not a url").is_err());
        assert!(normalize_base_url("http://user:pass@localhost").is_err());
    }

    #[test]
    fn upsert_replaces_by_name_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        ManagedProviders::upsert(
            &paths,
            ManagedProvider {
                name: "local".into(),
                base_url: "http://localhost:11434".into(),
                models: vec!["qwen3-coder".into()],
                ..ManagedProvider::default()
            },
        )
        .unwrap();
        ManagedProviders::upsert(
            &paths,
            ManagedProvider {
                name: "local".into(),
                models: vec!["qwen3-coder".into(), "llama3".into()],
                ..ManagedProviders::load(&paths).into_iter().next().unwrap()
            },
        )
        .unwrap();
        let loaded = ManagedProviders::load(&paths);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].models, ["qwen3-coder", "llama3"]);

        let catalog = with_managed_providers(Catalog::default(), &paths);
        let entry = catalog.provider("local").unwrap();
        assert_eq!(entry.base_url, "http://localhost:11434/v1");
        assert_eq!(entry.credential_key(), "local");
        assert!(entry.has_model("llama3"));
    }

    #[test]
    fn a_configured_provider_is_not_shadowed() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        ManagedProviders::upsert(
            &paths,
            ManagedProvider { name: "local".into(), base_url: "http://saved:1".into(), models: vec!["m".into()], ..ManagedProvider::default() },
        )
        .unwrap();
        let (config, _) = crate::config::Config::parse(
            "[[providers]]\nname = \"local\"\nkind = \"openai-compatible\"\nbase_url = \"http://explicit:2/v1\"\nmodels = [\"m\"]\n",
            "test",
        )
        .unwrap();
        let catalog = Catalog::default().with_user_tables(config.providers).unwrap();
        let catalog = with_managed_providers(catalog, &paths);
        assert_eq!(catalog.provider("local").unwrap().base_url, "http://explicit:2/v1");
    }

    #[test]
    fn remove_reports_what_it_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        ManagedProviders::upsert(&paths, ManagedProvider { name: "gone".into(), base_url: "http://localhost:1".into(), ..ManagedProvider::default() }).unwrap();
        assert!(ManagedProviders::remove(&paths, "gone").unwrap().is_some());
        assert!(ManagedProviders::remove(&paths, "gone").unwrap().is_none());
        assert!(ManagedProviders::load(&paths).is_empty());
    }

    #[test]
    fn thinking_levels_and_format_reach_the_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        ManagedProviders::upsert(
            &paths,
            ManagedProvider {
                name: "sushi".into(),
                base_url: "http://localhost:8000".into(),
                models: vec!["qwen-thinking".into()],
                default_model: Some("qwen-thinking".into()),
                thinking_levels: vec!["low".into(), "medium".into(), "high".into()],
                thinking_format: normalize_thinking_format("qwen"),
                ..ManagedProvider::default()
            },
        )
        .unwrap();
        let catalog = with_managed_providers(Catalog::default(), &paths);
        let entry = catalog.provider("sushi").unwrap();
        assert_eq!(entry.thinking_levels("qwen-thinking").iter().map(|level| level.as_str()).collect::<Vec<_>>(), ["low", "medium", "high"]);
        assert_eq!(entry.compat_for("qwen-thinking")["thinkingFormat"], serde_json::json!("qwen"));
        assert_eq!(normalize_thinking_format("bogus"), None);
        assert_eq!(normalize_thinking_format(""), None);
    }

    #[test]
    fn what_a_server_reports_reaches_each_model_separately() {
        // One server, two models, and they do not reason the same way.
        let facts = crate::provider_probe::parse_models(&serde_json::json!({"data": [
            {"id": "big", "context_length": 974848, "reasoning_efforts": ["off", "low", "medium", "xhigh"],
             "reasoning_effort_values": {"low": "low", "medium": "medium", "xhigh": "xhigh"}, "default_reasoning_effort": "medium"},
            {"id": "small", "reasoning": false},
            {"id": "not-listed"},
        ]}))
        .into_iter()
        .collect::<Vec<_>>();
        let mut provider = ManagedProvider {
            name: "lm".into(),
            base_url: "http://localhost:12345".into(),
            models: vec!["big".into(), "small".into()],
            default_model: Some("big".into()),
            ..ManagedProvider::default()
        };
        provider.record_facts(&facts);
        let paths = paths(&tempfile::tempdir().unwrap());
        let table = provider.to_table();
        let entry = crate::catalog::ProviderEntry::from_table(table, false).unwrap();
        assert_eq!(entry.thinking_levels("big").iter().map(|level| level.as_str()).collect::<Vec<_>>(), ["off", "low", "medium", "xhigh"]);
        assert_eq!(entry.default_thinking_level("big"), Some(ThinkingLevel::Medium));
        assert_eq!(entry.mapped_thinking_value("big", ThinkingLevel::Off), Some("none"));
        assert_eq!(entry.context_window("big"), Some(974848));
        assert!(entry.thinking_levels("small").is_empty(), "a model that does not reason is not offered levels");
        assert_eq!(ManagedProviders::upsert(&paths, provider).unwrap().providers.len(), 1);
        let reread = ManagedProviders::load(&paths).remove(0);
        assert_eq!(reread.thinking_levels, ["off", "low", "medium", "xhigh"]);
        assert_eq!(reread.thinking_default.as_deref(), Some("medium"));
        assert_eq!(reread.model_thinking["big"].level_words["off"], "none");
        assert_eq!(reread.context_windows["big"], 974848);
        assert!(reread.model_thinking.contains_key("small"));
        assert!(!reread.model_thinking.contains_key("not-listed"), "a model the provider does not list is not recorded");
    }
}
