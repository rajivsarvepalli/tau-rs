//! An explicit connection to a user-run llama.cpp server. Tau discovers available models
//! but never starts a server, downloads to its own disk, or automatically changes a router.

mod command;
mod router;
mod search;

pub use command::{LocalCommand, LocalResult, USAGE, apply, inspect};

use std::collections::BTreeSet;
use std::io::Read;
use std::time::{SystemTime, UNIX_EPOCH};

use reqwest::{Url, header::HeaderValue};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tau_ai::CancellationToken;

use crate::catalog::{Catalog, ModelMetadata, ProviderKind, ProviderTable};
use crate::config::Config;
use crate::credentials::CredentialStore;
use crate::fsutil::{FileLock, write_private_atomic};
use crate::paths::TauPaths;

pub const PROVIDER: &str = "llama.cpp";
const DEFAULT_ENDPOINT: &str = "http://127.0.0.1:8080";
const VERSION: u32 = 1;
const CACHE_LIMIT: u64 = 4 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct LocalError(String);

impl LocalError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

/// The root of one configured server, with no credentials, query, or fragment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct Endpoint(String);

impl TryFrom<String> for Endpoint {
    type Error = LocalError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl Endpoint {
    pub fn parse(value: &str) -> Result<Self, LocalError> {
        let invalid = || LocalError::new("Enter a valid llama.cpp server URL.");
        if !clean_text(value, 2048) {
            return Err(invalid());
        }
        let url = Url::parse(value.trim()).map_err(|_| invalid())?;
        let loopback = url
            .host_str()
            .is_some_and(|host| host == "localhost" || host.trim_matches(['[', ']']).parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback()));
        if url.host().is_none() || !url.username().is_empty() || url.password().is_some() || url.query().is_some() || url.fragment().is_some() {
            return Err(LocalError::new("The local server URL cannot contain credentials, a query, or a fragment."));
        }
        if url.scheme() != "https" && !(url.scheme() == "http" && loopback) {
            return Err(LocalError::new("Use HTTPS for a remote llama.cpp server. Only loopback endpoints can use HTTP."));
        }
        let root = url.as_str().trim_end_matches('/');
        let root = if url.path().trim_end_matches('/').ends_with("/v1") { root.strip_suffix("/v1").unwrap_or(root) } else { root };
        Ok(Self(root.trim_end_matches('/').to_owned()))
    }

    pub fn from_config(config: &Config) -> Result<Self, LocalError> {
        let from_env = std::env::var("LLAMA_BASE_URL").ok().filter(|value| !value.trim().is_empty());
        Self::parse(config.llama_base_url.as_deref().or(from_env.as_deref()).unwrap_or(DEFAULT_ENDPOINT))
    }

    pub fn root(&self) -> &str {
        &self.0
    }

    pub fn inference_base(&self) -> String {
        format!("{}/v1", self.0)
    }

    pub(crate) fn credential_name(&self) -> String {
        format!("llama.cpp@{}", tau_ai::convert::hex(&Sha256::digest(self.0.as_bytes())))
    }

    pub(crate) fn env_key(&self) -> Option<String> {
        let target = std::env::var("LLAMA_BASE_URL").ok().filter(|value| !value.trim().is_empty());
        if Self::parse(target.as_deref().unwrap_or(DEFAULT_ENDPOINT)).as_ref().ok() != Some(self) {
            return None;
        }
        std::env::var("LLAMA_API_KEY").ok().map(|key| key.trim().to_owned()).filter(|key| !key.is_empty())
    }

    pub(crate) fn key(&self, credentials: &CredentialStore) -> Option<String> {
        credentials.api_key(&self.credential_name()).or_else(|| self.env_key())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ModelStatus {
    Ready,
    Loaded,
    Sleeping,
    Unloaded,
    Loading,
    Downloading,
    Failed,
    Unknown,
}

/// Format a router transfer as a percentage and sizes a person can read.
/// The server can report done larger than total while a transfer is changing;
/// never show more than 100 percent.
pub fn format_transfer([done, total]: [u64; 2]) -> String {
    let done = done.min(total);
    if total == 0 {
        return format!("{} / {}", format_bytes(done), format_bytes(total));
    }
    let percent = ((done as u128 * 100) / total as u128) as u64;
    format!("{percent}% · {} / {}", format_bytes(done), format_bytes(total))
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 { format!("{bytes} B") } else { format!("{value:.1} {}", UNITS[unit]) }
}

impl ModelStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Loaded => "loaded",
            Self::Sleeping => "sleeping",
            Self::Unloaded => "unloaded",
            Self::Loading => "loading",
            Self::Downloading => "downloading",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }

    pub fn selectable(self) -> bool {
        matches!(self, Self::Ready | Self::Loaded | Self::Sleeping)
    }

    fn reported(status: &serde_json::Value) -> Self {
        if status.get("failed").and_then(serde_json::Value::as_bool) == Some(true) {
            return Self::Failed;
        }
        match status.get("value").and_then(serde_json::Value::as_str) {
            Some("loaded") => Self::Loaded,
            Some("sleeping") => Self::Sleeping,
            Some("unloaded") => Self::Unloaded,
            Some("loading") => Self::Loading,
            Some("downloading") => Self::Downloading,
            Some("failed") => Self::Failed,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LocalModel {
    pub id: String,
    pub name: Option<String>,
    pub context_window: Option<u64>,
    pub images: bool,
    pub status: ModelStatus,
    pub transfer: Option<[u64; 2]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Snapshot {
    version: u32,
    endpoint: Endpoint,
    pub is_router: bool,
    pub router_build: Option<u32>,
    pub managed: bool,
    pub models: Vec<LocalModel>,
    checked_at: u64,
}

impl Snapshot {
    fn new(endpoint: Endpoint, is_router: bool, router_build: Option<u32>, managed: bool, models: Vec<LocalModel>, checked_at: u64) -> Self {
        Self { version: VERSION, endpoint, is_router, router_build, managed, models, checked_at }
    }

    pub fn cached(paths: &TauPaths, endpoint: &Endpoint) -> Option<Self> {
        Self::cached_at(&paths.local_models_file(), endpoint)
    }

    fn cached_at(path: &std::path::Path, endpoint: &Endpoint) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        if !meta.is_file() || meta.len() > CACHE_LIMIT {
            return None;
        }
        let mut bytes = Vec::new();
        std::fs::File::open(path).ok()?.take(CACHE_LIMIT + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() as u64 > CACHE_LIMIT {
            return None;
        }
        let snapshot: Self = serde_json::from_slice(&bytes).ok()?;
        (snapshot.version == VERSION && &snapshot.endpoint == endpoint && snapshot.valid_models()).then_some(snapshot)
    }

    fn valid_models(&self) -> bool {
        let mut seen = BTreeSet::new();
        self.models.len() <= 2000
            && self.models.iter().all(|row| {
                clean_text(&row.id, 512)
                    && row.id.trim() == row.id
                    && seen.insert(&row.id)
                    && row.name.as_deref().is_none_or(|name| clean_text(name, 320))
                    && row.context_window.is_none_or(|size| (1..=100_000_000).contains(&size))
            })
    }

    /// Apply model facts using only the explicitly resolved server, never a URL from a model row.
    pub(crate) fn apply_to_catalog(&self, base: &mut Catalog) -> Result<(), LocalError> {
        if !self.valid_models() {
            return Err(LocalError::new("The local model snapshot contains invalid rows."));
        }
        if let Some(previous) = base.provider(PROVIDER)
            && !previous.managed_local
        {
            return Err(LocalError::new("A provider already uses the name llama.cpp. Rename its table or extension to use the local integration."));
        }
        let usable = self.models.iter().filter(|row| row.status.selectable());
        let metadata = usable
            .clone()
            .map(|row| {
                let input = if row.images { vec!["text".to_owned(), "image".to_owned()] } else { vec!["text".to_owned()] };
                (row.id.clone(), ModelMetadata { name: row.name.clone(), context_window: row.context_window, input, ..ModelMetadata::default() })
            })
            .collect();
        let compat = serde_json::Map::from_iter([
            ("supportsStore".to_owned(), false.into()),
            ("supportsReasoningEffort".to_owned(), false.into()),
            ("maxTokensField".to_owned(), "max_tokens".into()),
        ]);
        let table = ProviderTable {
            name: PROVIDER.to_owned(),
            display_name: Some("llama.cpp".to_owned()),
            kind: Some(ProviderKind::OpenAiCompatible),
            base_url: Some(self.endpoint.inference_base()),
            credential_name: Some(self.endpoint.credential_name()),
            auth_methods: Some(vec!["api_key".to_owned()]),
            models: Some(usable.map(|row| row.id.clone()).collect()),
            model_metadata: Some(metadata),
            compat: Some(compat),
            ..ProviderTable::default()
        };
        let mut local = crate::catalog::ProviderEntry::from_table(table, false).map_err(|error| LocalError::new(error.0))?;
        local.managed_local = true;
        match base.providers.iter_mut().find(|entry| entry.name == PROVIDER) {
            Some(entry) => *entry = local,
            None => base.providers.push(local),
        }
        Ok(())
    }

    pub fn describe(&self, cached: bool) -> String {
        use std::fmt::Write;
        let mut text = format!("llama.cpp at {}", self.endpoint.root());
        if cached {
            text.push_str(" (last known status)");
        }
        if self.managed {
            if let Some(build) = self.router_build {
                let _ = write!(text, " · router b{build}");
            }
        } else if self.is_router {
            text.push_str(" · router management unavailable for this build or response");
        } else {
            text.push_str(" · inference only");
        }
        if self.models.is_empty() {
            text.push_str("\nNo models listed.");
        }
        for row in &self.models {
            let _ = write!(text, "\n{}  {}", row.id, row.status.as_str());
            if let Some(transfer) = row.transfer {
                let _ = write!(text, " ({})", format_transfer(transfer));
            }
        }
        text
    }

    async fn save(self, paths: &TauPaths, signal: &CancellationToken) -> Result<Self, LocalError> {
        let path = paths.local_models_file();
        let signal = signal.clone();
        tokio::task::spawn_blocking(move || {
            if signal.is_cancelled() {
                return Err(LocalError::new("The local model refresh was cancelled."));
            }
            let bytes = serde_json::to_vec(&self).map_err(|_| LocalError::new("Could not describe the local model snapshot."))?;
            if bytes.len() as u64 > CACHE_LIMIT {
                return Err(LocalError::new("The local model snapshot is too large."));
            }
            let _lock = FileLock::try_acquire(&path).map_err(|error| LocalError::new(format!("Could not lock the local model snapshot: {error}")))?;
            if let Some(newer) = Self::cached_at(&path, &self.endpoint).filter(|cached| cached.checked_at > self.checked_at) {
                return Ok(newer);
            }
            if signal.is_cancelled() {
                return Err(LocalError::new("The local model refresh was cancelled."));
            }
            write_private_atomic(&path, &bytes).map_err(|error| LocalError::new(format!("Could not save the local model snapshot: {error}")))?;
            Ok(self)
        })
        .await
        .map_err(|error| LocalError::new(format!("Could not save the local model snapshot: {error}")))?
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Load,
    Unload,
    Download,
    CancelDownload,
}

impl Operation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Load => "load",
            Self::Unload => "unload",
            Self::Download => "download",
            Self::CancelDownload => "cancel-download",
        }
    }
}

/// One exact request as shown at confirmation. It contains no key and has no network effect.
#[derive(Debug, Clone)]
pub struct Mutation {
    endpoint: Endpoint,
    operation: Operation,
    target: String,
}

impl Mutation {
    pub fn new(endpoint: Endpoint, operation: Operation, target: &str) -> Result<Self, LocalError> {
        if !clean_text(target, 512) || target.trim() != target {
            return Err(LocalError::new("Enter an exact model ID."));
        }
        if operation == Operation::Download {
            repository_ref(target)?;
        }
        Ok(Self { endpoint, operation, target: target.to_owned() })
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub fn operation(&self) -> Operation {
        self.operation
    }

    pub fn target(&self) -> &str {
        &self.target
    }

    pub fn summary(&self) -> String {
        format!("{} {} on {}", self.operation.as_str(), self.target, self.endpoint.root())
    }
}

/// Discover one server. A failed request never replaces the snapshot.
pub async fn refresh(paths: &TauPaths, endpoint: Endpoint, signal: &CancellationToken) -> Result<Snapshot, LocalError> {
    let key = endpoint.key(&CredentialStore::new(paths.credentials_file()));
    let server = router::Server::new(endpoint.clone(), key.as_deref())?;
    let snapshot = server.snapshot(signal).await.map_err(|error| {
        if signal.is_cancelled() {
            error
        } else {
            LocalError::new(format!(
                "Could not refresh llama.cpp at {}: {error} Check that llama-server is running, the endpoint is correct, and the API key is valid.",
                endpoint.root()
            ))
        }
    })?;
    snapshot.save(paths, signal).await
}

/// Carry out the exact operation a frontend confirmed, then read the real state once.
/// An acknowledged POST is not proof of a completed operation.
pub async fn perform(paths: &TauPaths, confirmed: Mutation, signal: &CancellationToken) -> Result<(String, Option<Snapshot>), LocalError> {
    let key = confirmed.endpoint.key(&CredentialStore::new(paths.credentials_file()));
    let server = router::Server::new(confirmed.endpoint, key.as_deref())?;
    server.mutate(confirmed.operation, &confirmed.target, signal).await?;
    let accepted = format!("llama.cpp accepted {} for {}.", confirmed.operation.as_str(), confirmed.target);
    match server.snapshot(signal).await {
        Ok(snapshot) => {
            let status = snapshot.models.iter().find(|row| row.id == confirmed.target).map_or("not listed", |row| row.status.as_str());
            let text = format!("{accepted} Server now reports: {status}.");
            match snapshot.save(paths, signal).await {
                Ok(snapshot) => Ok((text, Some(snapshot))),
                Err(error) => Ok((format!("{text} {error}"), None)),
            }
        }
        Err(error) => Ok((format!("{accepted} Current state unknown: {error} Run local refresh before repeating it."), None)),
    }
}

pub use search::{Repository, search_gguf};

fn timestamp() -> u64 {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

/// Add the last saved inventory, without contacting the server. A placeholder entry with
/// no models lets the user save its key before the first discovery. Explicit provider tables win.
pub fn with_cached_provider(mut base: Catalog, config: &Config, paths: &TauPaths) -> Catalog {
    if base.provider(PROVIDER).is_some() {
        return base;
    }
    let Ok(endpoint) = Endpoint::from_config(config) else { return base };
    let snapshot = Snapshot::cached(paths, &endpoint).unwrap_or_else(|| Snapshot::new(endpoint, false, None, false, Vec::new(), 0));
    let _ = snapshot.apply_to_catalog(&mut base);
    base
}

pub(crate) fn inference_client(read_timeout: std::time::Duration) -> Result<reqwest::Client, LocalError> {
    router::client_builder().read_timeout(read_timeout).build().map_err(|_| LocalError::new("Could not connect to the configured llama.cpp server."))
}

fn clean_text(value: &str, max: usize) -> bool {
    !value.trim().is_empty()
        && value.len() <= max
        && !value.chars().any(|ch| ch.is_control() || matches!(ch, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
}

fn repository_ref(value: &str) -> Result<(&str, Option<&str>), LocalError> {
    let (repo, quant) = value.split_once(':').map_or((value, None), |(repo, quant)| (repo, Some(quant)));
    let valid = |part: &str| {
        matches!(part.as_bytes().first(), Some(ch) if ch.is_ascii_alphanumeric())
            && part.len() <= 96
            && !part.ends_with(['.', '-'])
            && part.bytes().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_' | b'.'))
    };
    if !repo.split_once('/').is_some_and(|(owner, name)| valid(owner) && valid(name)) || quant.is_some_and(|quant| !valid(quant)) {
        return Err(LocalError::new("Enter a Hugging Face owner/repository[:quantization] reference."));
    }
    Ok((repo, quant))
}

/// Prepare a sensitive header once, without logging its value.
pub(crate) fn bearer(key: &str) -> Result<HeaderValue, LocalError> {
    let mut value = HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| LocalError::new("The local API key cannot be used as a header."))?;
    value.set_sensitive(true);
    Ok(value)
}

#[cfg(test)]
mod tests;
