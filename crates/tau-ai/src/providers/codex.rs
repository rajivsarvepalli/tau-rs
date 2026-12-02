//! The ChatGPT subscription backend that OpenAI's Codex CLI uses (Responses over SSE).
//!
//! Auth is an OAuth access token plus the ChatGPT account id, resolved before every request so
//! tokens refresh transparently. The backend filters models by client version, so the version
//! sent is configurable and can be resolved at runtime.

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::Mutex;

use crate::builder::BlockMode;
use crate::http::{self, insert_default_header};
use crate::model::{InputModality, RuntimeModel, RuntimeModelCatalog, RuntimeModelLimits};
use crate::provider::{BoxFuture, CancellationToken, EventStream, ModelProvider, ProviderError, StreamRequest};
use crate::providers::HttpSettings;
use crate::providers::driver::{self, Call, RequestFactory, Wire};
use crate::providers::openai::prompt_cache_key;
use crate::providers::responses::{self, ResponsesFlavor, ResponsesParser};

pub const DEFAULT_CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api";
pub const CODEX_API: &str = "openai-codex-responses";
/// Bundled fallback for the client version the backend expects.
pub const DEFAULT_CODEX_CLIENT_VERSION: &str = "0.153.4";
/// Header carrying the ChatGPT account id; the credential resolver supplies it.
pub const ACCOUNT_ID_HEADER: &str = "chatgpt-account-id";
const CATALOG_TIMEOUT: Duration = Duration::from_secs(5);
const CATALOG_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Resolves the Codex client version to report (for example the latest npm release).
pub type ClientVersionResolver = Arc<dyn Fn() -> BoxFuture<'static, String> + Send + Sync>;

#[derive(Clone)]
pub struct CodexConfig {
    /// `credential_resolver` must return the access token as `api_key` and the account id as
    /// the `chatgpt-account-id` header.
    pub http: HttpSettings,
    pub originator: String,
    pub client_version: String,
    pub client_version_resolver: Option<ClientVersionResolver>,
}

impl std::fmt::Debug for CodexConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CodexConfig")
            .field("http", &self.http)
            .field("originator", &self.originator)
            .field("client_version", &self.client_version)
            .finish_non_exhaustive()
    }
}

impl CodexConfig {
    pub fn new(http: HttpSettings) -> Self {
        Self { http, originator: "tau".to_owned(), client_version: DEFAULT_CODEX_CLIENT_VERSION.to_owned(), client_version_resolver: None }
    }
}

#[derive(Debug, Default)]
struct Discovered {
    catalog: Option<RuntimeModelCatalog>,
    account_id: Option<String>,
}

#[derive(Debug)]
struct Inner {
    settings: Arc<HttpSettings>,
    config: CodexConfig,
    client: reqwest::Client,
    discovered: Mutex<Discovered>,
}

/// The Codex subscription adapter.
#[derive(Debug, Clone)]
pub struct CodexProvider {
    inner: Arc<Inner>,
}

fn user_agent() -> String {
    format!("tau/{} ({}; {})", env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH)
}

/// `…/codex/responses` from a base URL that may already name the endpoint.
pub fn responses_url(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.ends_with("/codex/responses") {
        base.to_owned()
    } else if base.ends_with("/codex") {
        format!("{base}/responses")
    } else {
        format!("{base}/codex/responses")
    }
}

/// `…/codex/models` from the same base URL forms.
pub fn models_url(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if let Some(prefix) = base.strip_suffix("/responses").filter(|prefix| prefix.ends_with("/codex")) {
        format!("{prefix}/models")
    } else if base.ends_with("/codex") {
        format!("{base}/models")
    } else {
        format!("{base}/codex/models")
    }
}

impl CodexProvider {
    pub fn new(config: CodexConfig) -> Result<Self, ProviderError> {
        let client = http::client(config.http.read_timeout)?;
        Ok(Self::with_client(config, client))
    }

    pub fn with_client(config: CodexConfig, client: reqwest::Client) -> Self {
        let settings = Arc::new(config.http.clone());
        let inner = Inner { settings, config, client, discovered: Mutex::new(Discovered::default()) };
        Self { inner: Arc::new(inner) }
    }

    /// The account the latest model catalog belongs to.
    pub async fn account_id(&self) -> Option<String> {
        self.inner.discovered.lock().await.account_id.clone()
    }

    async fn headers(inner: &Inner, session_id: Option<&str>) -> Result<(reqwest::header::HeaderMap, String), ProviderError> {
        let auth = inner.settings.resolve_auth().await?;
        let mut headers = http::header_map(&inner.settings.headers)?;
        headers.extend(http::header_map(&auth.headers)?);
        if !headers.contains_key(ACCOUNT_ID_HEADER) {
            return Err(ProviderError::Auth("OpenAI Codex credentials carry no ChatGPT account id".into()));
        }
        insert_default_header(&mut headers, "authorization", &format!("Bearer {}", auth.api_key));
        insert_default_header(&mut headers, "originator", &inner.config.originator);
        insert_default_header(&mut headers, "user-agent", &user_agent());
        insert_default_header(&mut headers, "openai-beta", "responses=experimental");
        if let Some(session_id) = session_id {
            insert_default_header(&mut headers, "session-id", session_id);
        }
        Ok((headers, inner.settings.base_url_for(&auth).to_owned()))
    }

    async fn catalog(&self) -> Result<RuntimeModelCatalog, ProviderError> {
        let mut discovered = self.inner.discovered.lock().await;
        if let Some(catalog) = &discovered.catalog {
            return Ok(catalog.clone());
        }
        let inner = &self.inner;
        let (mut headers, base_url) = Self::headers(inner, None).await?;
        headers.insert(reqwest::header::ACCEPT, reqwest::header::HeaderValue::from_static("application/json"));
        let account_id = headers.get(ACCOUNT_ID_HEADER).and_then(|value| value.to_str().ok()).map(str::to_owned);
        let version = match &inner.config.client_version_resolver {
            Some(resolver) => resolver().await,
            None => inner.config.client_version.clone(),
        };
        let mut response = inner
            .client
            .get(models_url(&base_url))
            .query(&[("client_version", version.as_str())])
            .headers(headers)
            .timeout(CATALOG_TIMEOUT)
            .send()
            .await
            .map_err(|error| ProviderError::Transport(http::transport_message(error)))?;
        let status = response.status().as_u16();
        if status != 200 {
            return Err(ProviderError::Http { provider: inner.settings.display_name.clone(), status, detail: "model catalog request failed".to_owned() });
        }
        let too_large = || ProviderError::InvalidResponse("Codex model catalog exceeds 16 MiB".into());
        if response.content_length().is_some_and(|length| length > CATALOG_MAX_BYTES as u64) {
            return Err(too_large());
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|error| ProviderError::Transport(http::transport_message(error)))? {
            if chunk.len() > CATALOG_MAX_BYTES - body.len() {
                return Err(too_large());
            }
            body.extend_from_slice(&chunk);
        }
        let payload: Value = serde_json::from_slice(&body).map_err(|_| ProviderError::InvalidResponse("Codex model catalog is not JSON".into()))?;
        let catalog = parse_model_catalog(&payload);
        if catalog.models.is_empty() {
            return Err(ProviderError::InvalidResponse("Codex model catalog contains no selectable text models".into()));
        }
        discovered.catalog = Some(catalog.clone());
        discovered.account_id = account_id;
        Ok(catalog)
    }
}

impl ModelProvider for CodexProvider {
    fn stream(&self, request: StreamRequest, signal: CancellationToken) -> EventStream {
        let inner = Arc::clone(&self.inner);
        let cache_key = prompt_cache_key(request.session_id.as_deref());
        let payload = responses::payload(&request, ResponsesFlavor::Codex, cache_key.as_deref());
        let factory_inner = Arc::clone(&inner);
        let factory: RequestFactory = Arc::new(move || {
            let inner = Arc::clone(&factory_inner);
            let payload = payload.clone();
            let cache_key = cache_key.clone();
            Box::pin(async move {
                let (mut headers, base_url) = Self::headers(&inner, cache_key.as_deref()).await?;
                headers.insert(reqwest::header::ACCEPT, reqwest::header::HeaderValue::from_static("text/event-stream"));
                Ok(inner.client.post(responses_url(&base_url)).headers(headers).json(&payload))
            })
        });
        let call = Call {
            settings: Arc::clone(&inner.settings),
            api: CODEX_API,
            model: request.model.clone(),
            mode: BlockMode::Sequential,
            wire: Wire::Sse,
            request: factory,
            parser: Box::new(|| ResponsesParser::new(ResponsesFlavor::Codex)),
        };
        driver::run(call, signal)
    }

    fn discover_models(&self) -> BoxFuture<'_, Result<Option<RuntimeModelCatalog>, ProviderError>> {
        Box::pin(async move { self.catalog().await.map(Some) })
    }

    fn discover_model_limits<'a>(&'a self, model: &'a str) -> BoxFuture<'a, Result<Option<RuntimeModelLimits>, ProviderError>> {
        Box::pin(async move { Ok(self.catalog().await?.model(model).and_then(|model| model.limits)) })
    }
}

fn positive(item: &Value, key: &str) -> Option<u64> {
    item.get(key).and_then(Value::as_u64).filter(|value| (1..=100_000_000).contains(value))
}

fn thinking_level(value: Option<&str>) -> Option<String> {
    match value? {
        "none" => Some("off".to_owned()),
        level @ ("minimal" | "low" | "medium" | "high" | "xhigh" | "max") => Some(level.to_owned()),
        _ => None,
    }
}

/// Whether an id has the shape of a Codex model slug, including future model names.
pub fn valid_model_slug(slug: &str) -> bool {
    !matches!(slug, "" | "." | "..") && slug.len() <= 256 && slug.bytes().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_' | b'.'))
}

/// The models the backend lists for this account, highest priority first.
pub fn parse_model_catalog(payload: &Value) -> RuntimeModelCatalog {
    let Some(items) = payload.get("models").and_then(Value::as_array) else {
        return RuntimeModelCatalog::default();
    };
    let mut seen = std::collections::HashSet::new();
    let mut candidates: Vec<(i64, usize, RuntimeModel)> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let slug = item.get("slug").and_then(Value::as_str).filter(|slug| valid_model_slug(slug));
        let Some(slug) = slug else { continue };
        if item.get("visibility").and_then(Value::as_str) != Some("list") || seen.contains(slug) {
            continue;
        }
        let limits = positive(item, "context_window").or_else(|| positive(item, "max_context_window")).and_then(|window| {
            let percent = positive(item, "effective_context_window_percent").unwrap_or(100);
            (percent <= 100).then(|| RuntimeModelLimits {
                context_window: window,
                max_output_tokens: positive(item, "max_output_tokens"),
                effective_context_window_percent: percent as u8,
                auto_compact_token_limit: positive(item, "auto_compact_token_limit"),
            })
        });
        // Official clients read a missing modality list as legacy text-and-image support.
        let input_modalities = match item.get("input_modalities") {
            None | Some(Value::Null) => vec![InputModality::Text, InputModality::Image],
            Some(Value::Array(values)) if values.iter().any(|value| value == "text") => {
                let mut modalities = vec![InputModality::Text];
                if values.iter().any(|value| value == "image") {
                    modalities.push(InputModality::Image);
                }
                modalities
            }
            Some(_) => continue,
        };
        seen.insert(slug.to_owned());
        let mut thinking_levels = Vec::new();
        for level in item.get("supported_reasoning_levels").and_then(Value::as_array).into_iter().flatten() {
            if let Some(level) = thinking_level(level.get("effort").and_then(Value::as_str))
                && !thinking_levels.contains(&level)
            {
                thinking_levels.push(level);
            }
        }
        let default_thinking_level =
            thinking_level(item.get("default_reasoning_level").and_then(Value::as_str)).filter(|level| thinking_levels.contains(level));
        let model = RuntimeModel {
            id: slug.to_owned(),
            name: item
                .get("display_name")
                .and_then(Value::as_str)
                .filter(|name| {
                    !name.trim().is_empty()
                        && name.len() <= 320
                        && !name.chars().any(|ch| ch.is_control() || matches!(ch, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
                })
                .map(str::to_owned),
            limits,
            input_modalities,
            thinking_levels,
            default_thinking_level,
        };
        let priority = item.get("priority").and_then(Value::as_i64).unwrap_or(0);
        candidates.push((priority, index, model));
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    RuntimeModelCatalog { models: candidates.into_iter().map(|(_, _, model)| model).collect() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn urls_accept_each_base_form() {
        assert_eq!(responses_url("https://chatgpt.com/backend-api"), "https://chatgpt.com/backend-api/codex/responses");
        assert_eq!(responses_url("https://x/codex/"), "https://x/codex/responses");
        assert_eq!(responses_url("https://x/codex/responses"), "https://x/codex/responses");
        assert_eq!(models_url("https://x/codex/responses"), "https://x/codex/models");
        assert_eq!(models_url("https://chatgpt.com/backend-api"), "https://chatgpt.com/backend-api/codex/models");
    }

    #[test]
    fn catalog_lists_visible_models_by_priority_with_limits() {
        let catalog = parse_model_catalog(&json!({"models": [
            {"slug": "gpt-a", "visibility": "list", "priority": 1, "context_window": 272000, "effective_context_window_percent": 95,
             "supported_reasoning_levels": [{"effort": "none"}, {"effort": "low"}, {"effort": "high"}], "default_reasoning_level": "low",
             "input_modalities": ["text"]},
            {"slug": "image-only", "visibility": "list", "input_modalities": ["image"]},
            {"slug": "bad/id", "visibility": "list"},
            {"slug": "gpt-hidden", "visibility": "hide"},
            {"slug": "gpt-b", "visibility": "list", "priority": 5, "display_name": "GPT B", "default_reasoning_level": "medium"},
            {"slug": "gpt-a", "visibility": "list"},
        ]}));
        let ids: Vec<_> = catalog.models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, ["gpt-b", "gpt-a"]);
        let a = catalog.model("gpt-a").unwrap();
        assert_eq!(a.thinking_levels, ["off", "low", "high"]);
        assert_eq!(a.default_thinking_level.as_deref(), Some("low"));
        assert!(!a.supports_images());
        assert_eq!(a.limits.unwrap().effective_context_window(), 258_400);
        let b = catalog.model("gpt-b").unwrap();
        assert!(b.supports_images());
        assert_eq!(b.default_thinking_level, None, "a default outside the advertised levels is dropped");
        assert!(b.limits.is_none());
    }
}
