//! Refresh the public model facts without downloading provider settings. Reading a cache
//! never does I/O on the network. The CLI and the model picker decide when to refresh it.

mod feed;

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tau_ai::CancellationToken;

use crate::catalog::{Catalog, ModelMetadata};
use crate::fsutil::{FileLock, write_private_atomic};
use crate::paths::TauPaths;
use feed::{Facts, ModelFacts};

const MODELS_DEV: &str = "https://models.dev/api.json";
const NVIDIA: &str = "https://integrate.api.nvidia.com/v1/models";
const VERSION: u32 = 1;
const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_AGE: u64 = 4 * 60 * 60;
const TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, thiserror::Error)]
pub enum RefreshError {
    #[error("Model catalog refresh is disabled in offline mode.")]
    Offline,
    #[error("Model catalog refresh was cancelled.")]
    Cancelled,
    #[error("Could not refresh {0}: {1}")]
    Source(&'static str, String),
    #[error("Could not save the model catalog cache: {0}")]
    Cache(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changes {
    pub added: usize,
    pub changed: usize,
    pub removed: usize,
    pub not_modified: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshReport {
    Fresh,
    Replaced { models_dev: Changes, nvidia: Changes },
    ConcurrentUpdate,
}

// Both sources are written together. A new model list must not become visible with the
// wrong NVIDIA allowlist, or replace a good cache if only half a refresh succeeded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Cache {
    version: u32,
    models_dev: Snapshot<ModelFacts>,
    nvidia: Snapshot<BTreeSet<String>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Snapshot<T> {
    etag: Option<String>,
    checked_at: u64,
    data: T,
}

impl Cache {
    pub(crate) fn read(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        if !meta.is_file() || meta.len() > MAX_BYTES as u64 {
            return None;
        }
        let mut bytes = Vec::new();
        std::fs::File::open(path).ok()?.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() > MAX_BYTES {
            return None;
        }
        let cache: Self = serde_json::from_slice(&bytes).ok()?;
        (cache.version == VERSION && feed::valid(&cache.models_dev.data, &cache.nvidia.data)).then_some(cache)
    }

    fn is_fresh(&self, now: u64) -> bool {
        [self.models_dev.checked_at, self.nvidia.checked_at].into_iter().all(|time| now.checked_sub(time).is_some_and(|age| age < MAX_AGE))
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// Add public facts from disk. Settings and compiled-in model corrections win. Only providers
/// with a known, unchanged transport can use the public model feed. A bad cache changes nothing.
pub fn with_cached_models(mut base: Catalog, paths: &TauPaths) -> Catalog {
    if let Some(cache) = Cache::read(&paths.models_cache_file()) {
        apply(&mut base, &cache);
    }
    base
}

pub(crate) fn apply(base: &mut Catalog, cache: &Cache) {
    for provider in &mut base.providers {
        if !provider.accepts_public_models() {
            continue;
        }
        let Some(rows) = cache.models_dev.data.get(&provider.name) else { continue };
        let mut listed: BTreeSet<_> = provider.models.iter().cloned().collect();
        for (id, facts) in rows {
            if provider.withdrawn_model(id)
                || (provider.name == "google" && id.contains(['/', ':']))
                || (provider.name == "nvidia" && !feed::nvidia_allows(id, &cache.nvidia.data))
            {
                continue;
            }
            // Providers with model-specific wire protocols need a shipped or user row to
            // choose the protocol. Facts from the public feed cannot make that decision.
            if !listed.contains(id) && !matches!(provider.name.as_str(), "github-copilot" | "opencode") {
                listed.insert(id.clone());
                provider.models.push(id.clone());
            }
            if listed.contains(id) {
                let metadata = provider.model_metadata.entry(id.clone()).or_default();
                fill_missing(metadata, facts, provider.context_windows.contains_key(id));
            }
        }
    }
}

fn fill_missing(metadata: &mut ModelMetadata, facts: &Facts, has_window: bool) {
    if metadata.name.is_none() {
        metadata.name.clone_from(&facts.name);
    }
    if metadata.context_window.is_none() && !has_window {
        metadata.context_window = facts.context_window;
    }
    metadata.max_tokens = metadata.max_tokens.or(facts.max_output);
    metadata.reasoning = metadata.reasoning.or(facts.reasoning);
    if metadata.input.is_empty() {
        metadata.input.push("text".to_owned());
        if facts.images {
            metadata.input.push("image".to_owned());
        }
    }
    if metadata.cost_tiers.is_empty() {
        metadata.cost = metadata.cost.or(facts.cost);
    }
}

fn check_cancel(signal: &CancellationToken) -> Result<(), RefreshError> {
    if signal.is_cancelled() { Err(RefreshError::Cancelled) } else { Ok(()) }
}

/// Conditionally refresh both public sources. `force` ignores cache age, not ETags. Never sends
/// credentials or contacts a model. All failures leave the last complete cache in place.
pub async fn refresh_public_models(paths: &TauPaths, offline: bool, force: bool, signal: &CancellationToken) -> Result<RefreshReport, RefreshError> {
    if offline {
        return Err(RefreshError::Offline);
    }
    check_cancel(signal)?;
    tau_ai::http::install_crypto_provider();
    let client = reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(TIMEOUT)
        .user_agent(concat!("tau/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| RefreshError::Source("public model lists", error.to_string()))?;
    refresh(paths, force, signal, &client, [MODELS_DEV, NVIDIA]).await
}

async fn refresh(paths: &TauPaths, force: bool, signal: &CancellationToken, client: &reqwest::Client, urls: [&str; 2]) -> Result<RefreshReport, RefreshError> {
    let path = paths.models_cache_file();
    let read_path = path.clone();
    let old = tokio::task::spawn_blocking(move || Cache::read(&read_path)).await.map_err(|error| RefreshError::Cache(error.to_string()))?;
    check_cancel(signal)?;
    let checked_at = now();
    if !force && old.as_ref().is_some_and(|cache| cache.is_fresh(checked_at)) {
        return Ok(RefreshReport::Fresh);
    }
    let old_models = old.as_ref().map(|cache| &cache.models_dev);
    let old_nvidia = old.as_ref().map(|cache| &cache.nvidia);
    let (models, nvidia) = tokio::try_join!(
        fetch(client, urls[0], "models.dev", old_models, signal, feed::models_dev),
        fetch(client, urls[1], "NVIDIA", old_nvidia, signal, feed::nvidia),
    )?;
    let no_rows = |name: &str| RefreshError::Source("models.dev", format!("the new snapshot has no eligible rows for {name}"));
    if let Some(before) = &old {
        for name in before.models_dev.data.keys() {
            if !models.data.contains_key(name) {
                return Err(no_rows(name));
            }
        }
        let visible_nvidia =
            |rows: &ModelFacts, allowlist: &BTreeSet<String>| rows.get("nvidia").is_some_and(|rows| rows.keys().any(|id| feed::nvidia_allows(id, allowlist)));
        if visible_nvidia(&before.models_dev.data, &before.nvidia.data) && !visible_nvidia(&models.data, &nvidia.data) {
            return Err(no_rows("nvidia"));
        }
    }
    let report = RefreshReport::Replaced {
        models_dev: diff_models(old_models.map(|old| &old.data), &models),
        nvidia: diff_ids(old_nvidia.map(|old| &old.data), &nvidia),
    };
    let cache = Cache {
        version: VERSION,
        models_dev: Snapshot { etag: models.etag, data: models.data, checked_at },
        nvidia: Snapshot { etag: nvidia.etag, data: nvidia.data, checked_at },
    };
    let signal = signal.clone();
    tokio::task::spawn_blocking(move || {
        check_cancel(&signal)?;
        let bytes = serde_json::to_vec(&cache).map_err(|error| RefreshError::Cache(error.to_string()))?;
        if bytes.len() > MAX_BYTES {
            return Err(RefreshError::Cache("the filtered cache is too large".to_owned()));
        }
        let _held = FileLock::try_acquire(&path).map_err(|error| RefreshError::Cache(error.to_string()))?;
        // A slower fetch must not replace a snapshot already written by another process.
        if Cache::read(&path) != old {
            return Ok(RefreshReport::ConcurrentUpdate);
        }
        check_cancel(&signal)?;
        write_private_atomic(&path, &bytes).map_err(|error| RefreshError::Cache(error.to_string()))?;
        Ok(report)
    })
    .await
    .map_err(|error| RefreshError::Cache(error.to_string()))?
}

struct Response<T> {
    etag: Option<String>,
    data: T,
    not_modified: bool,
}

async fn fetch<T: Clone>(
    client: &reqwest::Client,
    url: &str,
    source: &'static str,
    old: Option<&Snapshot<T>>,
    signal: &CancellationToken,
    parse: impl FnOnce(&[u8]) -> Result<T, &'static str>,
) -> Result<Response<T>, RefreshError> {
    let fail = |message: &str| RefreshError::Source(source, message.to_owned());
    let network = |error: reqwest::Error| fail(&tau_ai::http::transport_message(error));
    let mut request = client.get(url).header(reqwest::header::ACCEPT, "application/json");
    let etag = old.and_then(|old| old.etag.as_deref()).and_then(header_tag);
    if let Some(tag) = etag.clone() {
        request = request.header(reqwest::header::IF_NONE_MATCH, tag);
    }
    tokio::select! {
        biased;
        () = signal.cancelled() => Err(RefreshError::Cancelled),
        result = async {
            let mut response = request.send().await.map_err(network)?;
            if response.status() == reqwest::StatusCode::NOT_MODIFIED {
                let old = old.filter(|_| etag.is_some()).ok_or_else(|| fail("sent 304 without a cached ETag"))?;
                return Ok(Response { etag: old.etag.clone(), data: old.data.clone(), not_modified: true });
            }
            if response.status() != reqwest::StatusCode::OK {
                return Err(fail(&format!("HTTP {}", response.status().as_u16())));
            }
            let etag = response.headers().get(reqwest::header::ETAG).and_then(|tag| tag.to_str().ok())
                .filter(|tag| header_tag(tag).is_some()).map(str::to_owned);
            if response.content_length().is_some_and(|length| length > MAX_BYTES as u64) {
                return Err(fail("response exceeds 16 MiB"));
            }
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(network)? {
                if chunk.len() > MAX_BYTES - body.len() {
                    return Err(fail("response exceeds 16 MiB"));
                }
                body.extend_from_slice(&chunk);
            }
            let data = parse(&body).map_err(fail)?;
            Ok(Response { etag, data, not_modified: false })
        } => result,
    }
}

fn header_tag(value: &str) -> Option<reqwest::header::HeaderValue> {
    let tag = value.strip_prefix("W/").unwrap_or(value);
    let inner = tag.strip_prefix('"')?.strip_suffix('"')?;
    (value.len() <= 512 && !inner.contains('"')).then(|| reqwest::header::HeaderValue::from_str(value).ok()).flatten()
}

fn diff_models(old: Option<&ModelFacts>, new: &Response<ModelFacts>) -> Changes {
    let empty = BTreeMap::new();
    let old = old.unwrap_or(&empty);
    let mut diff = Changes { not_modified: new.not_modified, ..Changes::default() };
    for (provider, rows) in &new.data {
        for (id, model) in rows {
            match old.get(provider).and_then(|rows| rows.get(id)) {
                None => diff.added += 1,
                Some(before) if before != model => diff.changed += 1,
                Some(_) => {}
            }
        }
    }
    for (provider, rows) in old {
        diff.removed += rows.keys().filter(|id| !new.data.get(provider).is_some_and(|rows| rows.contains_key(*id))).count();
    }
    diff
}

fn diff_ids(old: Option<&BTreeSet<String>>, new: &Response<BTreeSet<String>>) -> Changes {
    let empty = BTreeSet::new();
    let old = old.unwrap_or(&empty);
    Changes { added: new.data.difference(old).count(), removed: old.difference(&new.data).count(), not_modified: new.not_modified, ..Changes::default() }
}

#[cfg(test)]
mod tests;
