//! Provider adapters. Each one translates a vendor API into Tau's canonical event stream and
//! nothing else: no UI, no config files, no session knowledge.

pub mod anthropic;
pub mod aws;
pub mod bedrock;
pub mod codex;
pub mod driver;
pub mod fake;
pub mod google;
pub mod huggingface;
pub mod mistral;
pub mod openai;
pub mod responses;

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use reqwest::header::HeaderMap;

use crate::http::DEFAULT_READ_TIMEOUT;
use crate::provider::{BoxFuture, ProviderError};
use crate::retry::RetryPolicy;

/// Request auth resolved right before each attempt, so OAuth tokens can refresh mid-session.
#[derive(Clone, Default)]
pub struct RuntimeAuth {
    pub api_key: String,
    /// Replaces the configured base URL for this request when set.
    pub base_url: Option<String>,
    pub headers: Vec<(String, String)>,
}

impl fmt::Debug for RuntimeAuth {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RuntimeAuth")
            .field("api_key", &"<redacted>")
            .field("base_url", &self.base_url)
            .field("headers", &self.headers.iter().map(|(name, _)| name).collect::<Vec<_>>())
            .finish()
    }
}

/// Resolves [`RuntimeAuth`] for one request.
pub type CredentialResolver = Arc<dyn Fn() -> BoxFuture<'static, Result<RuntimeAuth, ProviderError>> + Send + Sync>;

/// Observes the headers of each successful response (for example a gateway's routing header).
pub type HeadersObserver = Arc<dyn Fn(&HeaderMap) + Send + Sync>;

/// Settings every HTTP adapter shares.
#[derive(Clone)]
pub struct HttpSettings {
    /// Tau's configured provider name, recorded on every message as `provider`.
    pub provider: String,
    /// Name used in error messages, for example "OpenAI".
    pub display_name: String,
    pub base_url: String,
    pub api_key: String,
    pub headers: Vec<(String, String)>,
    /// Longest silence tolerated between streamed bytes.
    pub read_timeout: Duration,
    pub retry: RetryPolicy,
    pub credential_resolver: Option<CredentialResolver>,
    /// Response header naming the backend that served a request (`response_provider`).
    pub response_provider_header: Option<String>,
    pub headers_observer: Option<HeadersObserver>,
}

impl HttpSettings {
    pub fn new(provider: impl Into<String>, display_name: impl Into<String>, base_url: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            display_name: display_name.into(),
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            api_key: api_key.into(),
            headers: Vec::new(),
            read_timeout: DEFAULT_READ_TIMEOUT,
            retry: RetryPolicy::default(),
            credential_resolver: None,
            response_provider_header: None,
            headers_observer: None,
        }
    }

    /// The auth for one request: the resolver's answer, or the configured key.
    pub async fn resolve_auth(&self) -> Result<RuntimeAuth, ProviderError> {
        match &self.credential_resolver {
            Some(resolver) => resolver().await,
            None => Ok(RuntimeAuth { api_key: self.api_key.clone(), ..RuntimeAuth::default() }),
        }
    }

    /// The base URL of one request, honouring a resolver override.
    pub fn base_url_for<'a>(&'a self, auth: &'a RuntimeAuth) -> &'a str {
        auth.base_url.as_deref().map(|url| url.trim_end_matches('/')).unwrap_or(&self.base_url)
    }

    /// The configured response-provider header's value, trimmed, when present.
    pub fn response_provider(&self, headers: &HeaderMap) -> Option<String> {
        let name = self.response_provider_header.as_deref()?;
        let value = headers.get(name)?.to_str().ok()?.trim();
        (!value.is_empty()).then(|| value.to_owned())
    }

    /// Report a successful response's headers to the observer, if any.
    pub fn observe_headers(&self, headers: &HeaderMap) {
        if let Some(observer) = &self.headers_observer {
            observer(headers);
        }
    }
}

impl fmt::Debug for HttpSettings {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HttpSettings")
            .field("provider", &self.provider)
            .field("base_url", &self.base_url)
            .field("api_key", &if self.api_key.is_empty() { "" } else { "<redacted>" })
            .field("headers", &self.headers.iter().map(|(name, _)| name).collect::<Vec<_>>())
            .field("read_timeout", &self.read_timeout)
            .field("retry", &self.retry)
            .finish_non_exhaustive()
    }
}
