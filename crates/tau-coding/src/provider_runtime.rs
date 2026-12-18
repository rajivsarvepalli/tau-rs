//! From a catalog entry to something that can answer: a model provider for a model, and the
//! per-request options a thinking level turns into.
//!
//! This is the only place that knows both the catalog and the adapters of `tau-ai`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::Value;
use tau_agent::RequestOptions;
use tau_ai::http::DEFAULT_READ_TIMEOUT;
use tau_ai::providers::anthropic::{AnthropicConfig, AnthropicProvider, CacheRetention};
use tau_ai::providers::aws::{AwsCredentialsProvider, CredentialSource, configured_profile, resolve_region};
use tau_ai::providers::bedrock::{BedrockAuth, BedrockConfig, BedrockProvider, default_endpoint};
use tau_ai::providers::codex::{ACCOUNT_ID_HEADER, CodexConfig, CodexProvider, DEFAULT_CODEX_BASE_URL};
use tau_ai::providers::google::GoogleProvider;
use tau_ai::providers::huggingface::{HuggingFaceRoute, ROUTER_BASE_URL, validate_inference_provider};
use tau_ai::providers::mistral::MistralProvider;
use tau_ai::providers::openai::{MaxTokensField, OpenAiApi, OpenAiCompat, OpenAiConfig, OpenAiProvider, SessionAffinity, ThinkingFormat};
use tau_ai::providers::{CredentialResolver, HeadersObserver, HttpSettings, RuntimeAuth};
use tau_ai::{BoxFuture, JsonObject, ModelProvider, ProviderError, Reasoning, RetryPolicy, RuntimeModelCatalog};

use crate::catalog::{Api, ProviderEntry, ProviderKind};
use crate::credentials::{Credential, CredentialStore, OAuthCredential};
use crate::fsutil::FileLock;
use crate::oauth::{OAuthProvider, codex_account_id};
use crate::thinking::ThinkingLevel;

/// A provider could not be set up, or a selection is not valid for it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ProviderSetupError(pub String);

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.trim().is_empty())
}

fn flag(compat: &JsonObject, key: &str, default: bool) -> bool {
    compat.get(key).and_then(Value::as_bool).unwrap_or(default)
}

/// How a provider is authorized right now, for people.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthStatus {
    /// A saved OAuth login.
    OAuth,
    /// A saved API key.
    SavedKey,
    /// The named environment variable is set.
    Environment(String),
    /// AWS credentials from the environment or a profile.
    Aws(String),
    /// The provider needs no key (a local server).
    NotRequired,
    Missing,
}

impl AuthStatus {
    pub fn is_usable(&self) -> bool {
        !matches!(self, Self::Missing)
    }

    pub fn describe(&self) -> String {
        match self {
            Self::OAuth => "logged in (OAuth)".to_owned(),
            Self::SavedKey => "saved API key".to_owned(),
            Self::Environment(name) => format!("environment variable {name}"),
            Self::Aws(source) => format!("AWS credentials ({source})"),
            Self::NotRequired => "no key required".to_owned(),
            Self::Missing => "not configured".to_owned(),
        }
    }
}

/// Whether and how a provider can be used with what is saved and in the environment.
pub fn auth_status(entry: &ProviderEntry, credentials: &CredentialStore) -> AuthStatus {
    match credentials.get(entry.credential_key()) {
        Some(Credential::OAuth(_)) if OAuthProvider::for_provider(&entry.name).is_some() => return AuthStatus::OAuth,
        Some(Credential::ApiKey { key }) if !key.is_empty() => return AuthStatus::SavedKey,
        _ => {}
    }
    if let Some(name) = entry.api_key_env.as_ref().filter(|name| env(name).is_some()) {
        return AuthStatus::Environment(name.clone());
    }
    if entry.managed_local {
        if crate::local::Endpoint::parse(&entry.base_url).ok().and_then(|endpoint| endpoint.env_key()).is_some() {
            return AuthStatus::Environment("LLAMA_API_KEY".to_owned());
        }
        return AuthStatus::NotRequired;
    }
    if entry.kind == ProviderKind::Bedrock {
        // The same order the request-time chain uses: keys in the environment (unless the
        // provider names a profile), then the profile's static keys or credential_process.
        if entry.aws_profile.is_none() && env("AWS_ACCESS_KEY_ID").is_some() && env("AWS_SECRET_ACCESS_KEY").is_some() {
            return AuthStatus::Aws("environment".to_owned());
        }
        return match configured_profile(entry.aws_profile.as_deref()) {
            Some(profile) => AuthStatus::Aws(format!("profile {profile}")),
            None => AuthStatus::Missing,
        };
    }
    // A provider that names no key variable and no credential is one that needs none, such
    // as a server on this machine.
    if entry.api_key_env.is_none() && entry.credential_name.is_none() {
        return AuthStatus::NotRequired;
    }
    AuthStatus::Missing
}

fn missing_credentials(entry: &ProviderEntry) -> ProviderSetupError {
    let mut hint = format!("No credentials for {}. Run `tau login {name}` (/login {name} inside Tau)", entry.display_name, name = entry.name);
    if let Some(name) = &entry.api_key_env {
        hint.push_str(&format!(" or set {name}"));
    }
    ProviderSetupError(format!("{hint}."))
}

type RefreshLocks = Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>;

/// One lock per saved credential. Providers rotate refresh tokens on use, so two requests
/// must never refresh the same credential at the same time.
fn refresh_lock(name: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<RefreshLocks> = OnceLock::new();
    let locks = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut locks = locks.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    Arc::clone(locks.entry(name.to_owned()).or_default())
}

/// Resolve OAuth tokens right before each request, refreshing and saving them when needed.
fn oauth_resolver(flow: OAuthProvider, credential_name: String, provider: String, store: CredentialStore) -> CredentialResolver {
    let renew: Renew = Arc::new(move |saved| Box::pin(async move { flow.refresh(&saved).await }));
    renewing_resolver(credential_name, provider, store, renew, Arc::new(move |login| flow.runtime_auth(login)))
}

/// Makes a login that has run out good again.
type Renew = Arc<dyn Fn(OAuthCredential) -> BoxFuture<'static, Result<OAuthCredential, crate::oauth::OAuthError>> + Send + Sync>;

type Unsaved = Mutex<HashMap<(std::path::PathBuf, String), OAuthCredential>>;

/// Logins that were renewed and could not be saved, by credentials file and name. They are
/// used for as long as this process runs: the tokens they took the place of may no longer
/// work, so a request must not fail, or renew once more, because a file could not be written.
fn unsaved() -> std::sync::MutexGuard<'static, HashMap<(std::path::PathBuf, String), OAuthCredential>> {
    static UNSAVED: OnceLock<Unsaved> = OnceLock::new();
    UNSAVED.get_or_init(Unsaved::default).lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The login to use: the saved one, or one that was renewed after it and could not be saved.
/// Without a saved login there is none: the user logged out.
fn newest_login(store: &CredentialStore, name: &str) -> Option<OAuthCredential> {
    let key = (store.path().to_path_buf(), name.to_owned());
    let Some(saved) = store.oauth(name) else {
        unsaved().remove(&key);
        return None;
    };
    let mut unsaved = unsaved();
    match unsaved.get(&key) {
        Some(kept) if kept.expires > saved.expires => Some(kept.clone()),
        _ => {
            unsaved.remove(&key);
            Some(saved)
        }
    }
}

/// [`oauth_resolver`] with the renewal and the request auth given by the caller.
fn renewing_resolver(
    credential_name: String,
    provider: String,
    store: CredentialStore,
    renew: Renew,
    auth: Arc<dyn Fn(&OAuthCredential) -> RuntimeAuth + Send + Sync>,
) -> CredentialResolver {
    Arc::new(move || {
        let (credential_name, provider, store, renew, auth) = (credential_name.clone(), provider.clone(), store.clone(), Arc::clone(&renew), Arc::clone(&auth));
        Box::pin(async move {
            let missing = || ProviderError::Auth(format!("Missing OAuth credentials for {provider}. Run /login {provider}."));
            // A login that is still good is used as it is: nothing is locked, and no request
            // waits for another one's renewal.
            let saved = newest_login(&store, &credential_name).ok_or_else(missing)?;
            if !saved.is_expired() {
                return Ok(auth(&saved));
            }
            // Providers rotate refresh tokens on use, so renewals take turns: in this process,
            // and with a lock file among all Tau processes that use the same login. If the
            // file cannot be locked, the renewal is made anyway.
            let lock = refresh_lock(&credential_name);
            let _guard = lock.lock().await;
            let safe_name: String = credential_name.chars().map(|ch| if ch.is_ascii_alphanumeric() || ch == '-' { ch } else { '_' }).collect();
            let lock_target = store.path().with_file_name(format!("oauth-{safe_name}"));
            let _file_lock = tokio::task::spawn_blocking(move || FileLock::acquire(&lock_target)).await.ok().and_then(Result::ok);
            // Read again inside the locks: a request that waited here sees the rotated tokens,
            // and has nothing left to renew.
            let saved = newest_login(&store, &credential_name).ok_or_else(missing)?;
            if !saved.is_expired() {
                return Ok(auth(&saved));
            }
            let fresh = renew(saved.clone()).await.map_err(|error| ProviderError::Auth(error.0))?;
            // A login that cannot be saved is still good, and the one it took the place of
            // may not be any more: it is kept in memory and used from there.
            if fresh != saved && store.set(&credential_name, Credential::OAuth(fresh.clone())).is_err() {
                unsaved().insert((store.path().to_path_buf(), credential_name.clone()), fresh.clone());
            }
            Ok(auth(&fresh))
        })
    })
}

struct ResolvedAuth {
    api_key: String,
    resolver: Option<CredentialResolver>,
    oauth: bool,
    keyless: bool,
}

fn resolve_auth(entry: &ProviderEntry, credentials: &CredentialStore) -> Result<ResolvedAuth, ProviderSetupError> {
    let mut auth = ResolvedAuth { api_key: String::new(), resolver: None, oauth: false, keyless: false };
    match auth_status(entry, credentials) {
        AuthStatus::OAuth => {
            let name = entry.credential_key().to_owned();
            let flow = OAuthProvider::for_provider(&entry.name).ok_or_else(|| missing_credentials(entry))?;
            auth.resolver = Some(oauth_resolver(flow, name, entry.name.clone(), credentials.clone()));
            auth.oauth = true;
        }
        AuthStatus::SavedKey => {
            auth.api_key = credentials.api_key(entry.credential_key()).unwrap_or_default();
        }
        AuthStatus::Environment(name) => {
            auth.api_key = if entry.managed_local {
                crate::local::Endpoint::parse(&entry.base_url).ok().and_then(|endpoint| endpoint.env_key()).unwrap_or_default()
            } else {
                env(&name).unwrap_or_default()
            };
            auth.keyless = auth.api_key.is_empty() && entry.managed_local;
        }
        AuthStatus::NotRequired => auth.keyless = true,
        AuthStatus::Aws(_) | AuthStatus::Missing => return Err(missing_credentials(entry)),
    }
    Ok(auth)
}

fn http_settings(entry: &ProviderEntry, model: &str, auth: &ResolvedAuth, observer: Option<HeadersObserver>) -> HttpSettings {
    let mut base_url = entry.base_url_for(model).to_owned();
    if entry.name == "openai"
        && entry.api_key_env.as_deref() == Some("OPENAI_API_KEY")
        && let Some(url) = env("OPENAI_BASE_URL")
    {
        base_url = url;
    }
    let mut settings = HttpSettings::new(&entry.name, &entry.display_name, base_url, &auth.api_key);
    settings.headers = entry.headers_for(model);
    // `timeout_seconds` and `max_retry_delay_seconds` come from the user's config.toml, where a
    // number is only what whoever typed it meant; see [`read_timeout`].
    settings.read_timeout = read_timeout(entry.timeout_seconds);
    let defaults = RetryPolicy::default();
    settings.retry = RetryPolicy {
        max_retries: entry.max_retries.unwrap_or(defaults.max_retries),
        max_delay: entry.max_retry_delay_seconds.map_or(defaults.max_delay, |seconds| Duration::try_from_secs_f64(seconds).unwrap_or(defaults.max_delay)),
    };
    settings.credential_resolver = auth.resolver.clone();
    if entry.name == "huggingface" {
        settings.response_provider_header = Some("x-inference-provider".to_owned());
    }
    settings.headers_observer = observer;
    settings
}

fn openai_compat(entry: &ProviderEntry, model: &str, keyless: bool) -> OpenAiCompat {
    let compat = entry.compat_for(model);
    let text = |key: &str| compat.get(key).and_then(Value::as_str).unwrap_or_default();
    let session_affinity = if flag(&compat, "sendSessionAffinityHeaders", false) {
        SessionAffinity::from_name(text("sessionAffinityFormat")).unwrap_or(SessionAffinity::OpenAi)
    } else {
        SessionAffinity::None
    };
    OpenAiCompat {
        supports_store: flag(&compat, "supportsStore", true),
        supports_usage_in_streaming: flag(&compat, "supportsUsageInStreaming", true),
        supports_reasoning_effort: flag(&compat, "supportsReasoningEffort", true),
        max_tokens_field: if text("maxTokensField") == "max_tokens" { MaxTokensField::MaxTokens } else { MaxTokensField::MaxCompletionTokens },
        thinking_format: ThinkingFormat::from_name(text("thinkingFormat")).unwrap_or_default(),
        reasoning_object: entry.thinking_parameter.as_deref() == Some("reasoning.effort"),
        requires_reasoning_content: flag(&compat, "requiresReasoningContentOnAssistantMessages", false),
        zai_tool_stream: flag(&compat, "zaiToolStream", false),
        openrouter_provider: compat.get("openrouterProvider").filter(|value| value.is_object()).cloned(),
        prompt_cache_key: flag(&compat, "supportsPromptCacheKey", false),
        session_affinity,
        copilot_vision_header: entry.name == "github-copilot",
        omit_authorization: keyless,
    }
}

fn setup_error(error: ProviderError) -> ProviderSetupError {
    ProviderSetupError(error.to_string())
}

fn codex_resolver(entry: &ProviderEntry, credentials: &CredentialStore) -> Result<CredentialResolver, ProviderSetupError> {
    if let AuthStatus::OAuth = auth_status(entry, credentials) {
        let name = entry.credential_key().to_owned();
        return Ok(oauth_resolver(OAuthProvider::OpenAiCodex, name, entry.name.clone(), credentials.clone()));
    }
    // Without a saved login, an access token from the environment works until it expires.
    let variable = entry.api_key_env.clone().unwrap_or_else(|| "OPENAI_CODEX_ACCESS_TOKEN".to_owned());
    let token = env(&variable).ok_or_else(|| missing_credentials(entry))?;
    let account_id = codex_account_id(&token).ok_or_else(|| ProviderSetupError(format!("{variable} must contain an OpenAI Codex access token (a JWT)")))?;
    Ok(Arc::new(move || {
        let auth = RuntimeAuth { api_key: token.clone(), base_url: None, headers: vec![(ACCOUNT_ID_HEADER.to_owned(), account_id.clone())] };
        Box::pin(async move { Ok(auth) })
    }))
}

/// Account inventory is optional and is only asked for on the built-in serving surface.
pub(crate) fn eligible_codex(entry: &ProviderEntry) -> bool {
    entry.builtin
        && entry.name == "openai-codex"
        && entry.kind == ProviderKind::OpenAiCodex
        && entry.api == Api::OpenAiCodexResponses
        && entry.base_url == DEFAULT_CODEX_BASE_URL
}

pub(crate) fn codex_account(entry: &ProviderEntry, credentials: &CredentialStore) -> Option<String> {
    if let Some(login) = newest_login(credentials, entry.credential_key()) {
        return login.account_id;
    }
    env(entry.api_key_env.as_deref().unwrap_or("OPENAI_CODEX_ACCESS_TOKEN")).as_deref().and_then(codex_account_id)
}

pub(crate) async fn discover_codex_inventory(
    entry: &ProviderEntry,
    credentials: &CredentialStore,
) -> Result<Option<(String, RuntimeModelCatalog)>, ProviderSetupError> {
    if !eligible_codex(entry) {
        return Err(ProviderSetupError("Account discovery requires the built-in Codex endpoint.".to_owned()));
    }
    // Reading the picker must not renew or rewrite a login. Actual prompts still use the
    // normal credential resolver, which refreshes an expired token when it needs to.
    let auth = if let Some(login) = newest_login(credentials, entry.credential_key()) {
        if login.is_expired() {
            return Err(ProviderSetupError("Codex model list skipped: the login will renew on your next Codex request.".to_owned()));
        }
        OAuthProvider::OpenAiCodex.runtime_auth(&login)
    } else {
        let variable = entry.api_key_env.as_deref().unwrap_or("OPENAI_CODEX_ACCESS_TOKEN");
        let Some(token) = env(variable) else { return Ok(None) };
        let account_id = codex_account_id(&token).ok_or_else(|| ProviderSetupError(format!("The Codex token in {variable} has no account id.")))?;
        RuntimeAuth { api_key: token, base_url: None, headers: vec![(ACCOUNT_ID_HEADER.to_owned(), account_id)] }
    };
    let mut http = HttpSettings::new(&entry.name, &entry.display_name, DEFAULT_CODEX_BASE_URL, "");
    http.credential_resolver = Some(Arc::new(move || {
        let auth = auth.clone();
        Box::pin(async move { Ok(auth) })
    }));
    tau_ai::http::install_crypto_provider();
    let client = reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| ProviderSetupError("Could not start the Codex model list request.".to_owned()))?;
    let provider = CodexProvider::with_client(CodexConfig::new(http), client);
    let rows = provider
        .discover_models()
        .await
        .map_err(|error| {
            // A service's error body does not belong in an account-discovery notice.
            let message = match error {
                ProviderError::Http { status, .. } => format!("Codex model list: HTTP {status}."),
                ProviderError::Auth(_) => "Could not authorize the Codex model list request. Check /login.".to_owned(),
                _ => format!("Could not refresh the Codex model list: {error}"),
            };
            ProviderSetupError(message)
        })?
        .filter(|rows| !rows.models.is_empty())
        .ok_or_else(|| ProviderSetupError("The Codex model list had no selectable models.".to_owned()))?;
    let account_id = provider.account_id().await.ok_or_else(|| ProviderSetupError("The Codex model list has no matching account.".to_owned()))?;
    Ok(Some((account_id, rows)))
}

/// A `timeout_seconds` written in `config.toml`, as a wait.
///
/// `Duration::from_secs_f64` panics on a negative, a non-finite or a too-large value (Rust std),
/// and these numbers are typed into a file by hand. A provider whose settings happen to hold one
/// must not take Tau down with it, so an unusable number falls back to the default instead.
///
/// Every provider is built through this, because a second place that converts the same setting is
/// a place that can disagree with the first.
fn read_timeout(seconds: Option<f64>) -> Duration {
    seconds.filter(|seconds| *seconds > 0.0).and_then(|seconds| Duration::try_from_secs_f64(seconds).ok()).unwrap_or(DEFAULT_READ_TIMEOUT)
}

fn bedrock_provider(entry: &ProviderEntry, credentials: &CredentialStore) -> Result<Arc<dyn ModelProvider>, ProviderSetupError> {
    let region = resolve_region(entry.region.as_deref(), entry.aws_profile.as_deref());
    let endpoint = if entry.base_url.is_empty() { default_endpoint(&region) } else { entry.base_url.clone() };
    // A saved key first, then the environment: the same order every other provider uses.
    let api_key = credentials.api_key(entry.credential_key()).or_else(|| entry.api_key_env.as_deref().and_then(env));
    let auth = match api_key {
        Some(key) => BedrockAuth::ApiKey(key),
        None => BedrockAuth::SigV4(Arc::new(AwsCredentialsProvider::new(CredentialSource::Chain { profile: entry.aws_profile.clone() }))),
    };
    let mut http = HttpSettings::new(&entry.name, &entry.display_name, endpoint, "");
    http.headers = entry.headers.clone().into_iter().collect();
    http.read_timeout = read_timeout(entry.timeout_seconds);
    let cache_points = flag(&entry.compat, "supportsCacheControl", true);
    let provider = BedrockProvider::new(BedrockConfig { http, region, auth, cache_points }).map_err(setup_error)?;
    Ok(Arc::new(provider))
}

/// Whether a Bedrock model takes prompt-cache points.
fn bedrock_caches(model: &str) -> bool {
    model.contains("anthropic.claude") || model.contains("amazon.nova")
}

pub(crate) fn is_huggingface_router(entry: &ProviderEntry, model: &str) -> bool {
    entry.builtin
        && entry.name == "huggingface"
        && entry.kind == ProviderKind::OpenAiCompatible
        && entry.api_for(model) == Api::OpenAiCompletions
        && entry.base_url_for(model).trim_end_matches('/') == ROUTER_BASE_URL
}

/// Build the provider that serves `model` of `entry`.
///
/// One provider serves one model: the wire protocol, endpoint, headers and server quirks can
/// all differ between the models of a provider.
pub fn build_provider(
    entry: &ProviderEntry,
    model: &str,
    credentials: &CredentialStore,
    observer: Option<HeadersObserver>,
) -> Result<Arc<dyn ModelProvider>, ProviderSetupError> {
    build_provider_with_route(entry, model, credentials, observer, None)
}

pub(crate) fn build_provider_with_route(
    entry: &ProviderEntry,
    model: &str,
    credentials: &CredentialStore,
    observer: Option<HeadersObserver>,
    route: Option<HuggingFaceRoute>,
) -> Result<Arc<dyn ModelProvider>, ProviderSetupError> {
    if !entry.has_model(model) {
        let mut available = entry.models.clone();
        available.sort();
        return Err(ProviderSetupError(format!(
            "Model is not configured for provider {}: {model}. Available models: {}",
            entry.name,
            if available.is_empty() { "none".to_owned() } else { available.join(", ") }
        )));
    }
    let api = entry.api_for(model);
    match api {
        Api::BedrockConverse => {
            let mut entry = entry.clone();
            if !bedrock_caches(model) {
                entry.compat.insert("supportsCacheControl".to_owned(), Value::Bool(false));
            }
            return bedrock_provider(&entry, credentials);
        }
        Api::OpenAiCodexResponses => {
            let auth = ResolvedAuth { api_key: String::new(), resolver: Some(codex_resolver(entry, credentials)?), oauth: true, keyless: false };
            let http = http_settings(entry, model, &auth, observer);
            return Ok(Arc::new(CodexProvider::new(CodexConfig::new(http)).map_err(setup_error)?));
        }
        _ => {}
    }
    let auth = resolve_auth(entry, credentials)?;
    let http = http_settings(entry, model, &auth, observer);
    let provider: Arc<dyn ModelProvider> = match api {
        Api::OpenAiCompletions | Api::OpenAiResponses => {
            let api = if api == Api::OpenAiResponses { OpenAiApi::Responses } else { OpenAiApi::ChatCompletions };
            let compat = openai_compat(entry, model, auth.keyless);
            if let Some(route) = route.filter(|_| is_huggingface_router(entry, model)) {
                Arc::new(OpenAiProvider::new_huggingface(OpenAiConfig { http, api, compat }, route).map_err(setup_error)?)
            } else if entry.managed_local {
                let client = crate::local::inference_client(http.read_timeout).map_err(|error| ProviderSetupError(error.to_string()))?;
                Arc::new(OpenAiProvider::with_client(OpenAiConfig { http, api, compat }, client))
            } else {
                Arc::new(OpenAiProvider::new(OpenAiConfig { http, api, compat }).map_err(setup_error)?)
            }
        }
        Api::AnthropicMessages => {
            let compat = entry.compat_for(model);
            let subscription = auth.oauth && entry.name == "anthropic";
            let mut config = AnthropicConfig::new(http);
            // First-party keys go in x-api-key; logins and gateways use a bearer token.
            config.bearer_auth = auth.oauth || entry.kind != ProviderKind::Anthropic;
            if subscription {
                config.oauth_system_prompt = Some("You are Claude Code, Anthropic's official CLI for Claude.".to_owned());
            }
            config.cache_retention = if !flag(&compat, "supportsCacheControl", true) {
                CacheRetention::None
            } else if auth.oauth && flag(&compat, "supportsLongCacheRetention", true) {
                // A subscription is not billed per token, so it asks for the long cache.
                CacheRetention::Long
            } else {
                CacheRetention::Short
            };
            config.cache_control_on_tools = flag(&compat, "supportsCacheControlOnTools", true);
            Arc::new(AnthropicProvider::new(config).map_err(setup_error)?)
        }
        Api::GoogleGenerativeAi => Arc::new(GoogleProvider::new(http).map_err(setup_error)?),
        Api::MistralConversations => Arc::new(MistralProvider::new(http).map_err(setup_error)?),
        Api::OpenAiCodexResponses | Api::BedrockConverse => unreachable!("handled above"),
    };
    Ok(provider)
}

/// The reasoning setting a thinking level means for one model.
pub fn reasoning_for(entry: &ProviderEntry, model: &str, level: Option<ThinkingLevel>) -> Result<Reasoning, ProviderSetupError> {
    let levels = entry.thinking_levels(model);
    let Some(level) = level else { return Ok(Reasoning::Default) };
    if levels.is_empty() {
        return Ok(Reasoning::Default);
    }
    if !levels.contains(&level) {
        let available: Vec<&str> = levels.iter().map(|level| level.as_str()).collect();
        // The list says what the model has; the nearest says what to type. Someone who asked a
        // model that stops at `high` for `xhigh` is not choosing between levels, they are looking
        // for the word that works. `nearest_in` prefers the lower of two equally close.
        let nearest = level.nearest_in(&levels).map(|nearest| format!(" The nearest it has is `{nearest}`.")).unwrap_or_default();
        return Err(ProviderSetupError(format!(
            "Thinking mode {level} is not available for {}:{model}. Available modes: {}.{nearest}",
            entry.name,
            available.join(", ")
        )));
    }
    let api = entry.api_for(model);
    let compat = entry.compat_for(model);
    let mapped = entry.mapped_thinking_value(model, level).map(str::to_owned);
    let adaptive = flag(&compat, "forceAdaptiveThinking", false);
    let claude = api == Api::AnthropicMessages || (api == Api::BedrockConverse && model.contains("claude"));

    if level == ThinkingLevel::Off {
        // An explicit "off" is sent only where the API has one.
        let explicit = match api {
            Api::AnthropicMessages | Api::BedrockConverse => adaptive && api == Api::AnthropicMessages,
            Api::GoogleGenerativeAi => true,
            Api::MistralConversations => false,
            Api::OpenAiCompletions => {
                mapped.as_deref() == Some("none") || !matches!(compat.get("thinkingFormat").and_then(Value::as_str), None | Some("openai" | "openrouter"))
            }
            Api::OpenAiResponses | Api::OpenAiCodexResponses => mapped.as_deref() == Some("none"),
        };
        return Ok(if explicit { Reasoning::Off } else { Reasoning::Default });
    }
    if claude {
        return Ok(if adaptive {
            Reasoning::Adaptive(mapped.unwrap_or_else(|| level.as_str().to_owned()))
        } else {
            Reasoning::Budget(level.token_budget().unwrap_or(4096))
        });
    }
    let effort = mapped.unwrap_or_else(|| {
        // Two routers reject the "minimal" label but accept "low".
        if level == ThinkingLevel::Minimal && (entry.name == "huggingface" || api == Api::OpenAiCodexResponses) {
            "low".to_owned()
        } else {
            level.effort().to_owned()
        }
    });
    Ok(Reasoning::Effort(effort))
}

/// The per-request options for a model at a thinking level.
pub fn request_options(
    entry: &ProviderEntry,
    model: &str,
    level: Option<ThinkingLevel>,
    session_id: Option<&str>,
    route: Option<&str>,
) -> Result<RequestOptions, ProviderSetupError> {
    let api = entry.api_for(model);
    // Only the Anthropic-style APIs need an output limit; elsewhere the server default is used.
    let max_tokens = matches!(api, Api::AnthropicMessages | Api::BedrockConverse).then(|| entry.max_tokens(model)).flatten();
    let route = route.or_else(|| entry.inference_providers.get(model).map(String::as_str));
    let route = route
        .map(|route| {
            if entry.name != "huggingface" || entry.kind != ProviderKind::OpenAiCompatible {
                return Err(ProviderSetupError("Inference-provider routing requires the Hugging Face provider".to_owned()));
            }
            validate_inference_provider(route).map_err(|error| ProviderSetupError(error.to_owned()))
        })
        .transpose()?;
    Ok(RequestOptions {
        reasoning: reasoning_for(entry, model, level)?,
        max_tokens,
        supports_images: entry.supports_images(model),
        wire_model: route.map(|route| format!("{model}:{route}")),
        session_id: session_id.map(str::to_owned),
    })
}

/// The thinking level a new session starts with: the user's explicit choice (which must be
/// valid), else the level remembered for the model, else the preferred one (`medium` when
/// none is named), else the provider's default for the model, else the model's first level.
/// `None` when the model has no levels to choose from.
pub fn startup_thinking_level(
    entry: &ProviderEntry,
    model: &str,
    explicit: Option<ThinkingLevel>,
    remembered: Option<ThinkingLevel>,
    preferred: Option<ThinkingLevel>,
) -> Result<Option<ThinkingLevel>, ProviderSetupError> {
    let levels = entry.thinking_levels(model);
    if let Some(level) = explicit {
        if levels.is_empty() {
            return Err(ProviderSetupError(format!("Thinking modes are unavailable for {}:{model}", entry.name)));
        }
        reasoning_for(entry, model, Some(level))?;
        return Ok(Some(level));
    }
    if levels.is_empty() {
        return Ok(None);
    }
    Ok(remembered
        .filter(|level| levels.contains(level))
        .or_else(|| Some(preferred.unwrap_or(ThinkingLevel::DEFAULT)).filter(|level| levels.contains(level)))
        .or_else(|| entry.default_thinking_level(model)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Catalog;

    #[test]
    fn a_bad_number_in_config_toml_does_not_panic_the_settings_it_is_in() {
        let catalog = Catalog::builtin().unwrap();
        let mut entry = catalog.provider("openai").unwrap().clone();
        let auth = ResolvedAuth { api_key: "key".to_owned(), resolver: None, oauth: false, keyless: false };
        for (timeout, delay) in [(Some(1e20), Some(-1.0)), (Some(-5.0), Some(1e20)), (Some(f64::NAN), Some(f64::NAN))] {
            entry.timeout_seconds = timeout;
            entry.max_retry_delay_seconds = delay;
            let settings = http_settings(&entry, "gpt-4o", &auth, None);
            assert!(settings.read_timeout > Duration::ZERO && settings.read_timeout < Duration::MAX, "{timeout:?}: {:?}", settings.read_timeout);
            assert!(settings.retry.max_delay < Duration::MAX, "{delay:?}: {:?}", settings.retry.max_delay);
        }
        // An ordinary value is still kept exactly.
        entry.timeout_seconds = Some(45.0);
        entry.max_retry_delay_seconds = Some(30.0);
        let settings = http_settings(&entry, "gpt-4o", &auth, None);
        assert_eq!((settings.read_timeout, settings.retry.max_delay), (Duration::from_secs(45), Duration::from_secs(30)));
    }

    #[test]
    fn a_bedrock_timeout_too_large_for_a_duration_is_the_default_too() {
        // The general provider path has been guarded against this number for as long as it has had
        // a `timeout_seconds` at all. Bedrock's provider is built elsewhere and was not, so the
        // same line in `config.toml` was a panic for one provider and a default for the rest.
        let catalog = Catalog::builtin().unwrap();
        let mut entry = catalog.provider("bedrock").unwrap().clone();
        // A region of our own, so the test does not read whoever runs it has in `AWS_REGION`.
        entry.region = Some("us-east-1".to_owned());
        let (_directory, credentials) = store();
        for seconds in [1e20, f64::INFINITY, -5.0, f64::NAN, 0.0] {
            entry.timeout_seconds = Some(seconds);
            assert!(bedrock_provider(&entry, &credentials).is_ok(), "{seconds:?}: a timeout that cannot be a wait is not a reason to fail");
        }
        entry.timeout_seconds = Some(45.0);
        assert_eq!(read_timeout(entry.timeout_seconds), Duration::from_secs(45), "an ordinary value is still kept exactly");
        assert_eq!(read_timeout(None), DEFAULT_READ_TIMEOUT);
    }

    fn store() -> (tempfile::TempDir, CredentialStore) {
        let directory = tempfile::tempdir().unwrap();
        let store = CredentialStore::new(directory.path().join("credentials.json"));
        (directory, store)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn renewals_of_one_login_take_turns_and_a_login_that_is_good_waits_for_nothing() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (_directory, store) = store();
        let login = |access: &str, expires: i64| OAuthCredential {
            access: access.to_owned(),
            refresh: "refresh".to_owned(),
            expires,
            account_id: None,
            metadata: JsonObject::new(),
        };
        let later = tau_ai::now_ms() + 3_600_000;
        store.set("login", Credential::OAuth(login("run-out", 1))).unwrap();

        // A renewal that takes a while, counts itself, and notices company.
        let (renewals, at_once, most_at_once) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let counters = (Arc::clone(&renewals), Arc::clone(&at_once), Arc::clone(&most_at_once));
        let renew: Renew = Arc::new(move |saved| {
            let (renewals, at_once, most_at_once) = counters.clone();
            Box::pin(async move {
                most_at_once.fetch_max(at_once.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(40)).await;
                at_once.fetch_sub(1, Ordering::SeqCst);
                let number = renewals.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(OAuthCredential { access: format!("renewed-{number}"), expires: later, ..saved })
            })
        });
        let auth = Arc::new(|login: &OAuthCredential| RuntimeAuth { api_key: login.access.clone(), ..RuntimeAuth::default() });
        let resolver = renewing_resolver("login".to_owned(), "provider".to_owned(), store.clone(), renew, auth);

        // Six requests at once with a login that has run out: one renews, the others wait
        // for it and use what it got.
        let requests: Vec<_> = (0..6).map(|_| tokio::spawn(resolver())).collect();
        for request in requests {
            let auth = tokio::time::timeout(Duration::from_secs(20), request).await.expect("every request got its login in time");
            assert_eq!(auth.unwrap().unwrap().api_key, "renewed-1");
        }
        assert_eq!((renewals.load(Ordering::SeqCst), most_at_once.load(Ordering::SeqCst)), (1, 1));
        assert_eq!(store.oauth("login").unwrap().access, "renewed-1", "what was renewed is saved");

        // A login that is good is used as it is, also while a renewal elsewhere holds the
        // lock: no request waits for it.
        let held = refresh_lock("login");
        let _elsewhere = held.lock().await;
        let auth = tokio::time::timeout(Duration::from_secs(5), resolver()).await.expect("a good login waits for nothing").unwrap();
        assert_eq!(auth.api_key, "renewed-1");
        assert_eq!(renewals.load(Ordering::SeqCst), 1);

        // A renewed login that cannot be saved is used all the same, and is not renewed a
        // second time: the tokens it took the place of may no longer work. (Another name
        // than above: the lock of that one is still held here.)
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let (directory, store) = self::store();
            store.set("other", Credential::OAuth(login("run-out", 1))).unwrap();
            let renewals = Arc::new(AtomicUsize::new(0));
            let counter = Arc::clone(&renewals);
            let renew: Renew = Arc::new(move |saved| {
                let number = counter.fetch_add(1, Ordering::SeqCst) + 1;
                Box::pin(async move { Ok(OAuthCredential { access: format!("unsaved-{number}"), expires: later, ..saved }) })
            });
            let auth = Arc::new(|login: &OAuthCredential| RuntimeAuth { api_key: login.access.clone(), ..RuntimeAuth::default() });
            let resolver = renewing_resolver("other".to_owned(), "provider".to_owned(), store.clone(), renew, auth);
            let resolved = || async { tokio::time::timeout(Duration::from_secs(20), resolver()).await.expect("the login was resolved in time") };
            let writable = |mode: u32| std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(mode)).unwrap();
            writable(0o500);
            // Whoever runs this as root can write anywhere: then there is nothing to see.
            if store.set("probe", Credential::ApiKey { key: "k".into() }).is_err() {
                assert_eq!(resolved().await.unwrap().api_key, "unsaved-1");
                assert_eq!(resolved().await.unwrap().api_key, "unsaved-1");
                assert_eq!(renewals.load(Ordering::SeqCst), 1);
                assert_eq!(store.oauth("other").unwrap().access, "run-out", "the file is as it was");
                // Once a login is saved again (the user logs in), that one is used.
                writable(0o700);
                store.set("other", Credential::OAuth(login("logged-in-again", later + 1))).unwrap();
                assert_eq!(resolved().await.unwrap().api_key, "logged-in-again");
                // And after a logout there is no login, kept or not.
                store.remove("other").unwrap();
                assert!(resolved().await.is_err());
            }
            writable(0o700);
        }

        // No login at all is said, with what to do.
        let missing = renewing_resolver(
            "nobody".to_owned(),
            "provider".to_owned(),
            store,
            Arc::new(|saved| Box::pin(async move { Ok(saved) })),
            Arc::new(|_| RuntimeAuth::default()),
        );
        let error = missing().await.unwrap_err().to_string();
        assert!(error.contains("Missing OAuth credentials for provider. Run /login provider."), "{error}");
    }

    #[test]
    fn thinking_levels_become_the_right_request_setting_per_api() {
        let catalog = Catalog::builtin().unwrap();
        let anthropic = catalog.provider("anthropic").unwrap();
        assert_eq!(reasoning_for(anthropic, "claude-haiku-4-5", Some(ThinkingLevel::High)).unwrap(), Reasoning::Budget(8192));
        assert_eq!(reasoning_for(anthropic, "claude-haiku-4-5", Some(ThinkingLevel::Off)).unwrap(), Reasoning::Default);
        assert_eq!(reasoning_for(anthropic, "claude-opus-5", Some(ThinkingLevel::Xhigh)).unwrap(), Reasoning::Adaptive("max".into()));
        assert_eq!(reasoning_for(anthropic, "claude-opus-5", Some(ThinkingLevel::Off)).unwrap(), Reasoning::Off);
        let error = reasoning_for(anthropic, "claude-opus-5", Some(ThinkingLevel::Minimal)).unwrap_err();
        assert!(error.0.starts_with("Thinking mode minimal is not available for anthropic:claude-opus-5. Available modes: off, low"), "{}", error.0);
        assert!(error.0.ends_with("Available modes: off, low, medium, high, xhigh. The nearest it has is `off`."), "{}", error.0);
        // A level above everything the model has has one nearest answer, and the message gives it.
        let above = reasoning_for(anthropic, "claude-opus-5", Some(ThinkingLevel::Max)).unwrap_err();
        assert_eq!(
            above.0,
            "Thinking mode max is not available for anthropic:claude-opus-5. Available modes: off, low, medium, high, xhigh. The nearest it has is `xhigh`."
        );

        let openai = catalog.provider("openai").unwrap();
        assert_eq!(reasoning_for(openai, "gpt-5.4", Some(ThinkingLevel::Low)).unwrap(), Reasoning::Effort("low".into()));
        assert_eq!(reasoning_for(openai, "gpt-4.1", Some(ThinkingLevel::High)).unwrap(), Reasoning::Default, "not a reasoning model");
        assert_eq!(reasoning_for(openai, "gpt-5.4", None).unwrap(), Reasoning::Default);
        let codex = catalog.provider("openai-codex").unwrap();
        assert_eq!(reasoning_for(codex, "gpt-5.6-sol", Some(ThinkingLevel::Off)).unwrap(), Reasoning::Off, "the catalog maps off to none");
        assert_eq!(reasoning_for(codex, "gpt-5.5", Some(ThinkingLevel::Off)).unwrap(), Reasoning::Default);
        assert_eq!(reasoning_for(codex, "gpt-5.5", Some(ThinkingLevel::Minimal)).unwrap(), Reasoning::Effort("low".into()));
        let bedrock = catalog.provider("bedrock").unwrap();
        assert_eq!(reasoning_for(bedrock, "global.anthropic.claude-sonnet-5-5", Some(ThinkingLevel::Medium)).unwrap(), Reasoning::Adaptive("medium".into()));
        assert_eq!(reasoning_for(bedrock, "global.anthropic.claude-haiku-4-5-20251001-v1:0", Some(ThinkingLevel::Low)).unwrap(), Reasoning::Budget(2048));
    }

    #[test]
    fn request_options_carry_limits_images_routes_and_the_session() {
        let catalog = Catalog::builtin().unwrap();
        let anthropic = catalog.provider("anthropic").unwrap();
        let options = request_options(anthropic, "claude-opus-5", Some(ThinkingLevel::High), Some("s1"), None).unwrap();
        assert_eq!((options.max_tokens, options.supports_images, options.session_id.as_deref()), (Some(128_000), true, Some("s1")));
        let openai = catalog.provider("openai").unwrap();
        assert_eq!(request_options(openai, "gpt-5.4", None, None, None).unwrap().max_tokens, None);
        let huggingface = catalog.provider("huggingface").unwrap();
        let model = huggingface.default_model.clone().unwrap();
        let options = request_options(huggingface, &model, None, None, Some("deepinfra")).unwrap();
        assert_eq!(options.wire_model, Some(format!("{model}:deepinfra")));
    }

    #[test]
    fn huggingface_route_activation_requires_the_builtin_router_and_chat_api() {
        let catalog = Catalog::builtin().unwrap();
        let mut entry = catalog.provider("huggingface").unwrap().clone();
        let model = entry.default_model.clone().unwrap();
        assert!(is_huggingface_router(&entry, &model));
        entry.builtin = false;
        assert!(!is_huggingface_router(&entry, &model));
        entry.builtin = true;
        for url in ["http://router.huggingface.co/v1", "https://router.huggingface.co.example/v1", "http://127.0.0.1:8080/v1"] {
            entry.model_metadata.entry(model.clone()).or_default().base_url = Some(url.to_owned());
            assert!(!is_huggingface_router(&entry, &model));
        }
        let metadata = entry.model_metadata.entry(model.clone()).or_default();
        metadata.base_url = None;
        metadata.api = Some(Api::OpenAiResponses);
        assert!(!is_huggingface_router(&entry, &model));
        assert!(!is_huggingface_router(catalog.provider("openai").unwrap(), "gpt-4.1"));
    }

    #[test]
    fn huggingface_route_configuration_validates_and_trims_explicit_routes() {
        use crate::catalog::ProviderTable;

        let catalog = Catalog::builtin().unwrap();
        let model = catalog.provider("huggingface").unwrap().default_model.clone().unwrap();
        let table = |provider: &str, model: &str, route: &str| ProviderTable {
            name: provider.to_owned(),
            inference_providers: Some([(model.to_owned(), route.to_owned())].into_iter().collect()),
            ..Default::default()
        };
        let merged = catalog.clone().with_user_tables(vec![table("huggingface", &model, "  Deep-1.a_b  ")]).unwrap();
        let entry = merged.provider("huggingface").unwrap();
        assert_eq!(request_options(entry, &model, None, None, None).unwrap().wire_model, Some(format!("{model}:Deep-1.a_b")));
        assert_eq!(request_options(entry, &model, None, None, Some("together")).unwrap().wire_model, Some(format!("{model}:together")));
        for route in ["", ".start", "not a route", "é", "x:y", "fastest", "cheapest", "preferred"] {
            assert!(catalog.clone().with_user_tables(vec![table("huggingface", &model, route)]).is_err(), "invalid route: {route:?}");
            assert!(request_options(entry, &model, None, None, Some(route)).is_err(), "invalid route: {route:?}");
        }
        assert!(catalog.clone().with_user_tables(vec![table("huggingface", "not/a-model", "deepinfra")]).is_err());
        assert!(catalog.with_user_tables(vec![table("openai", "gpt-4.1", "deepinfra")]).is_err());
    }

    #[test]
    fn startup_levels_prefer_explicit_then_remembered_then_preferred_then_default() {
        let catalog = Catalog::builtin().unwrap();
        let anthropic = catalog.provider("anthropic").unwrap();
        let level = |explicit, remembered, preferred| startup_thinking_level(anthropic, "claude-opus-5", explicit, remembered, preferred);
        assert_eq!(level(Some(ThinkingLevel::High), Some(ThinkingLevel::Low), None).unwrap(), Some(ThinkingLevel::High));
        assert_eq!(level(None, Some(ThinkingLevel::Low), Some(ThinkingLevel::High)).unwrap(), Some(ThinkingLevel::Low));
        assert_eq!(level(None, Some(ThinkingLevel::Minimal), Some(ThinkingLevel::High)).unwrap(), Some(ThinkingLevel::High));
        assert_eq!(level(None, None, None).unwrap(), Some(ThinkingLevel::Medium));
        // A provider's own default is for the models that lack the level asked for. Here it
        // is the most expensive one, and a model that has `medium` does not start there.
        let table = "[[providers]]\nname = \"steep\"\nkind = \"openai-compatible\"\nbase_url = \"http://localhost:1\"\nmodels = [\"wide\", \"narrow\"]\n\
                     thinking_levels = [\"low\", \"medium\", \"high\"]\nthinking_default = \"high\"\n\
                     [providers.model_metadata.narrow]\nunsupported_thinking_levels = [\"medium\"]\n";
        let (parsed, _) = crate::config::Config::parse(table, "test").unwrap();
        let catalog = catalog.clone().with_user_tables(parsed.providers).unwrap();
        let steep = catalog.provider("steep").unwrap();
        assert_eq!(steep.thinking_levels("narrow"), [ThinkingLevel::Low, ThinkingLevel::High]);
        assert_eq!(startup_thinking_level(steep, "wide", None, None, None).unwrap(), Some(ThinkingLevel::Medium));
        assert_eq!(startup_thinking_level(steep, "wide", None, None, Some(ThinkingLevel::Low)).unwrap(), Some(ThinkingLevel::Low));
        assert_eq!(startup_thinking_level(steep, "narrow", None, None, None).unwrap(), Some(ThinkingLevel::High));
        assert!(level(Some(ThinkingLevel::Minimal), None, None).is_err(), "an explicit level must be valid");
        let openai = catalog.provider("openai").unwrap();
        assert_eq!(startup_thinking_level(openai, "gpt-4.1", None, None, Some(ThinkingLevel::High)).unwrap(), None);
        assert!(startup_thinking_level(openai, "gpt-4.1", Some(ThinkingLevel::High), None, None).is_err());
    }

    #[test]
    fn providers_build_from_saved_keys_and_report_what_is_missing() {
        let catalog = Catalog::builtin().unwrap();
        let (_directory, credentials) = store();
        // A provider whose environment variable is certainly unset in the test process.
        let mut entry = catalog.provider("anthropic").unwrap().clone();
        entry.api_key_env = Some("TAU_TEST_UNSET_ANTHROPIC_KEY".to_owned());
        assert_eq!(auth_status(&entry, &credentials), AuthStatus::Missing);
        let error = build_provider(&entry, "claude-opus-5", &credentials, None).err().unwrap();
        assert_eq!(error.0, "No credentials for Anthropic. Run `tau login anthropic` (/login anthropic inside Tau) or set TAU_TEST_UNSET_ANTHROPIC_KEY.");

        credentials.set("anthropic", Credential::ApiKey { key: "sk-test".into() }).unwrap();
        assert_eq!(auth_status(&entry, &credentials), AuthStatus::SavedKey);
        assert!(build_provider(&entry, "claude-opus-5", &credentials, None).is_ok());
        let error = build_provider(&entry, "claude-nope", &credentials, None).err().unwrap();
        assert!(error.0.starts_with("Model is not configured for provider anthropic: claude-nope. Available models: "), "{}", error.0);

        let local = Catalog::default()
            .with_user_tables(
                crate::catalog::parse_catalog_tables(
                    "schema_version = 1\n[[providers]]\nname = \"local\"\nkind = \"openai-compatible\"\nbase_url = \"http://localhost:8080/v1\"\nmodels = [\"m\"]\n",
                    "test",
                )
                .unwrap(),
            )
            .unwrap();
        let local = local.provider("local").unwrap();
        assert_eq!(auth_status(local, &credentials), AuthStatus::NotRequired);
        assert!(openai_compat(local, "m", true).omit_authorization);
        assert!(build_provider(local, "m", &credentials, None).is_ok());
    }

    #[test]
    fn server_quirks_come_from_the_catalog() {
        let catalog = Catalog::builtin().unwrap();
        let deepseek = catalog.provider("deepseek").unwrap();
        let model = deepseek.default_model.clone().unwrap();
        let compat = openai_compat(deepseek, &model, false);
        assert_eq!(compat.thinking_format, ThinkingFormat::DeepSeek);
        assert!(compat.requires_reasoning_content && !compat.supports_store);
        let openai = catalog.provider("openai").unwrap();
        let compat = openai_compat(openai, "gpt-5.4", false);
        assert!(compat.prompt_cache_key);
        assert_eq!(compat.session_affinity, SessionAffinity::OpenAi);
        let opencode = catalog.provider("opencode-go").unwrap();
        let model = opencode.models.iter().find(|model| opencode.api_for(model) == Api::OpenAiCompletions).unwrap();
        assert_eq!(openai_compat(opencode, model, false).session_affinity, SessionAffinity::OpenCode);
    }
}
