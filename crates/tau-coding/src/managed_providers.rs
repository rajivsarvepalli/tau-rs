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

use crate::catalog::{Catalog, ProviderKind, ProviderTable};
use crate::fsutil::{FileLock, write_private_atomic};
use crate::paths::TauPaths;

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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub context_windows: BTreeMap<String, u64>,
}

impl ManagedProvider {
    /// The inference URL Tau sends OpenAI Chat Completions requests to.
    fn inference_base(root: &str) -> String {
        format!("{root}/v1")
    }

    pub fn to_table(&self) -> ProviderTable {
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
            thinking_levels: (!self.thinking_levels.is_empty()).then(|| self.thinking_levels.clone()),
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
                display_name: None,
                base_url: "http://localhost:11434".into(),
                credential_name: None,
                api_key_env: None,
                models: vec!["qwen3-coder".into()],
                default_model: None,
                thinking_levels: Vec::new(),
                thinking_format: None,
                context_windows: BTreeMap::new(),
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
            ManagedProvider {
                name: "local".into(),
                base_url: "http://saved:1".into(),
                models: vec!["m".into()],
                display_name: None,
                credential_name: None,
                api_key_env: None,
                default_model: None,
                thinking_levels: Vec::new(),
                thinking_format: None,
                context_windows: BTreeMap::new(),
            },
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
        ManagedProviders::upsert(
            &paths,
            ManagedProvider {
                name: "gone".into(),
                base_url: "http://localhost:1".into(),
                models: vec![],
                display_name: None,
                credential_name: None,
                api_key_env: None,
                default_model: None,
                thinking_levels: Vec::new(),
                thinking_format: None,
                context_windows: BTreeMap::new(),
            },
        )
        .unwrap();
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
                display_name: None,
                credential_name: None,
                api_key_env: None,
                context_windows: BTreeMap::new(),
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
}
