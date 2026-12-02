//! OAuth logins for subscription-backed providers: OpenAI Codex (ChatGPT), Anthropic (Claude)
//! and GitHub Copilot.
//!
//! This module knows the three flows and nothing about terminals: a frontend supplies a
//! [`LoginUi`] to show a URL or a device code and to ask for pasted input.

use std::time::Duration;

/// A number of seconds a server sent, as a wait: never a panic (`Duration::from_secs_f64`
/// panics on a negative, non-finite or too-large value), never shorter than `min`, and never
/// longer than a day, so that `Instant::now() + this` cannot overflow either.
fn bounded_secs(seconds: f64, min: Duration) -> Duration {
    Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX).clamp(min, Duration::from_secs(86_400))
}

use base64::Engine;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tau_ai::providers::RuntimeAuth;
use tau_ai::providers::codex::ACCOUNT_ID_HEADER;
use tau_ai::{BoxFuture, CancellationToken, JsonObject, now_ms};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::credentials::OAuthCredential;

const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const CODEX_AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
const CODEX_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const CODEX_REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
const CODEX_SCOPE: &str = "openid profile email offline_access";
const CODEX_ACCOUNT_CLAIM: &str = "https://api.openai.com/auth";
const CODEX_CALLBACK: (u16, &str) = (1455, "/auth/callback");

const ANTHROPIC_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const ANTHROPIC_AUTHORIZE_URL: &str = "https://claude.ai/oauth/authorize";
const ANTHROPIC_TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
const ANTHROPIC_REDIRECT_URI: &str = "http://localhost:53692/callback";
const ANTHROPIC_SCOPE: &str = "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";
const ANTHROPIC_CALLBACK: (u16, &str) = (53692, "/callback");
/// Anthropic and Copilot tokens are treated as expired this long before they are.
const EARLY_EXPIRY_MS: i64 = 5 * 60 * 1000;

const COPILOT_CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";
const COPILOT_HEADERS: [(&str, &str); 4] = [
    ("User-Agent", "GitHubCopilotChat/0.35.0"),
    ("Editor-Version", "vscode/1.107.0"),
    ("Editor-Plugin-Version", "copilot-chat/0.35.0"),
    ("Copilot-Integration-Id", "vscode-chat"),
];
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct OAuthError(pub String);

fn fail<T>(message: impl Into<String>) -> Result<T, OAuthError> {
    Err(OAuthError(message.into()))
}

/// What a login needs from a frontend.
pub trait LoginUi: Send + Sync {
    /// Show the URL the user must open. Tau also tries to open it in a browser.
    fn show_url(&self, url: &str, instructions: &str);
    /// Show a device code and where to enter it.
    fn show_device_code(&self, user_code: &str, verification_uri: &str);
    fn progress(&self, message: &str);
    /// Ask the user for a line of input.
    fn prompt<'a>(&'a self, message: &'a str, allow_empty: bool) -> BoxFuture<'a, Result<String, OAuthError>>;
}

/// The providers that can be logged into with OAuth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OAuthProvider {
    OpenAiCodex,
    Anthropic,
    GitHubCopilot,
}

impl OAuthProvider {
    /// The OAuth flow for a catalog provider name, if it has one.
    pub fn for_provider(name: &str) -> Option<Self> {
        match name {
            "openai-codex" => Some(Self::OpenAiCodex),
            "anthropic" => Some(Self::Anthropic),
            "github-copilot" => Some(Self::GitHubCopilot),
            _ => None,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::OpenAiCodex => "OpenAI Codex (ChatGPT subscription)",
            Self::Anthropic => "Anthropic (Claude subscription)",
            Self::GitHubCopilot => "GitHub Copilot",
        }
    }

    /// Run the login flow to its end and return the tokens.
    pub async fn login(self, ui: &dyn LoginUi, signal: &CancellationToken) -> Result<OAuthCredential, OAuthError> {
        let client = http_client()?;
        match self {
            Self::OpenAiCodex => login_codex(&client, ui, signal).await,
            Self::Anthropic => login_anthropic(&client, ui, signal).await,
            Self::GitHubCopilot => login_copilot(&client, ui, signal).await,
        }
    }

    /// A credential that is good to use now: the same one, or a refreshed one.
    pub async fn refresh(self, credential: &OAuthCredential) -> Result<OAuthCredential, OAuthError> {
        if !credential.is_expired() {
            return Ok(credential.clone());
        }
        let client = http_client()?;
        match self {
            Self::OpenAiCodex => refresh_codex(&client, credential).await,
            Self::Anthropic => refresh_anthropic(&client, credential).await,
            Self::GitHubCopilot => refresh_copilot(&client, credential).await,
        }
    }

    /// The request auth a credential turns into.
    pub fn runtime_auth(self, credential: &OAuthCredential) -> RuntimeAuth {
        let pairs = |pairs: &[(&str, &str)]| pairs.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())).collect();
        match self {
            Self::OpenAiCodex => RuntimeAuth {
                api_key: credential.access.clone(),
                base_url: None,
                headers: credential.account_id.iter().map(|id| (ACCOUNT_ID_HEADER.to_owned(), id.clone())).collect(),
            },
            Self::Anthropic => RuntimeAuth {
                api_key: credential.access.clone(),
                base_url: None,
                headers: pairs(&[("anthropic-beta", "claude-code-20250219,oauth-2025-04-20"), ("user-agent", "claude-cli/tau"), ("x-app", "cli")]),
            },
            Self::GitHubCopilot => {
                let enterprise = credential.metadata.get("enterprise_domain").and_then(Value::as_str);
                RuntimeAuth {
                    api_key: credential.access.clone(),
                    base_url: Some(copilot_base_url(&credential.access, enterprise)),
                    headers: pairs(&COPILOT_HEADERS),
                }
            }
        }
    }
}

fn http_client() -> Result<reqwest::Client, OAuthError> {
    tau_ai::http::install_crypto_provider();
    reqwest::Client::builder().timeout(REQUEST_TIMEOUT).build().map_err(|error| OAuthError(error.to_string()))
}

fn base64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn random_token(bytes: usize) -> String {
    let mut data = Vec::with_capacity(bytes + 16);
    while data.len() < bytes {
        data.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    }
    base64url(&data[..bytes])
}

/// A PKCE verifier and its S256 challenge.
pub fn pkce_pair() -> (String, String) {
    let verifier = random_token(64);
    let challenge = base64url(&Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

fn query(parameters: &[(&str, &str)]) -> String {
    let mut url = reqwest::Url::parse("http://x/").unwrap_or_else(|_| unreachable!("a constant URL parses"));
    url.query_pairs_mut().extend_pairs(parameters);
    url.query().unwrap_or_default().to_owned()
}

/// What a user pasted, or what the browser was redirected with.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AuthorizationInput {
    pub code: Option<String>,
    pub state: Option<String>,
}

/// Parse a pasted redirect URL, a query string, a `code#state` pair or a bare code.
pub fn parse_authorization_input(value: &str) -> AuthorizationInput {
    let value = value.trim();
    if value.is_empty() {
        return AuthorizationInput::default();
    }
    let from_pairs = |pairs: Vec<(String, String)>| {
        let find = |key: &str| pairs.iter().find(|(name, value)| name == key && !value.is_empty()).map(|(_, value)| value.clone());
        AuthorizationInput { code: find("code"), state: find("state") }
    };
    if let Ok(url) = reqwest::Url::parse(value)
        && url.has_host()
    {
        return from_pairs(url.query_pairs().into_owned().collect());
    }
    if let Some((code, state)) = value.split_once('#') {
        let part = |text: &str| Some(text.to_owned()).filter(|text| !text.is_empty());
        return AuthorizationInput { code: part(code), state: part(state) };
    }
    if value.contains("code=") {
        let url = reqwest::Url::parse(&format!("http://x/?{}", value.trim_start_matches('?')));
        if let Ok(url) = url {
            return from_pairs(url.query_pairs().into_owned().collect());
        }
    }
    AuthorizationInput { code: Some(value.to_owned()), state: None }
}

fn open_in_browser(url: &str) {
    let (program, arguments): (&str, Vec<&str>) = if cfg!(target_os = "macos") {
        ("open", vec![url])
    } else if cfg!(windows) {
        ("cmd", vec!["/C", "start", "", url])
    } else {
        ("xdg-open", vec![url])
    };
    let _ = std::process::Command::new(program)
        .args(arguments)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

fn html(message: &str) -> String {
    let escaped = message.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    format!("<!doctype html><meta charset=\"utf-8\"><title>Tau OAuth</title><p>{escaped}</p>")
}

/// Wait on a local port for the browser's redirect and return its `code`.
async fn serve_callback(listener: tokio::net::TcpListener, path: &str, state: &str, done: &str) -> Option<String> {
    loop {
        let (mut stream, _) = listener.accept().await.ok()?;
        let mut buffer = vec![0u8; 8192];
        let read = stream.read(&mut buffer).await.unwrap_or(0);
        let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
        let target = request.lines().next().and_then(|line| line.split_whitespace().nth(1)).unwrap_or_default();
        let url = reqwest::Url::parse(&format!("http://localhost{target}")).ok();
        let (status, body, code) = match url {
            Some(url) if url.path() == path => {
                let input = parse_authorization_input(url.as_str());
                if input.state.as_deref() != Some(state) {
                    ("400 Bad Request", html("OAuth state mismatch."), None)
                } else if let Some(code) = input.code {
                    ("200 OK", html(done), Some(code))
                } else {
                    ("400 Bad Request", html("Missing authorization code."), None)
                }
            }
            _ => ("404 Not Found", html("Callback route not found."), None),
        };
        let response =
            format!("HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.shutdown().await;
        if code.is_some() {
            return code;
        }
    }
}

/// Show the login URL and get the authorization code, from the browser's redirect to a local
/// port or from what the user pastes, whichever comes first.
async fn authorize(ui: &dyn LoginUi, signal: &CancellationToken, url: &str, state: &str, callback: (u16, &str), done: &str) -> Result<String, OAuthError> {
    let host = std::env::var("TAU_OAUTH_CALLBACK_HOST").unwrap_or_else(|_| "127.0.0.1".to_owned());
    let listener = tokio::net::TcpListener::bind((host.as_str(), callback.0)).await.ok();
    ui.show_url(url, "A browser window should open. Complete the login there, or paste the redirect URL here.");
    open_in_browser(url);
    let redirect = async {
        match listener {
            Some(listener) => serve_callback(listener, callback.1, state, done).await,
            None => std::future::pending().await,
        }
    };
    let pasted = tokio::select! {
        () = signal.cancelled() => return fail("Login cancelled"),
        code = redirect => match code {
            Some(code) => return Ok(code),
            None => return fail("The login callback server stopped unexpectedly"),
        },
        input = ui.prompt("Paste the authorization code or the full redirect URL:", false) => input?,
    };
    let input = parse_authorization_input(&pasted);
    if input.state.as_deref().is_some_and(|given| given != state) {
        return fail("OAuth state mismatch");
    }
    input.code.ok_or_else(|| OAuthError("Missing authorization code".to_owned()))
}

async fn token_response(response: reqwest::Result<reqwest::Response>, label: &str, secrets: &[&str]) -> Result<JsonObject, OAuthError> {
    let response = response.map_err(|error| OAuthError(format!("{label} failed: {}", error.without_url())))?;
    let status = response.status().as_u16();
    let body = response.text().await.unwrap_or_default();
    if status >= 400 {
        // Never echo a token or code that the server may have echoed back.
        let mut detail = tau_ai::http::http_error_detail(&body);
        for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
            detail = detail.replace(secret, "<redacted>");
        }
        return fail(format!("{label} failed ({status}): {detail}"));
    }
    match serde_json::from_str::<Value>(&body) {
        Ok(Value::Object(object)) => Ok(object),
        _ => fail(format!("{label} response was not a JSON object")),
    }
}

fn required(raw: &JsonObject, field: &str, label: &str) -> Result<String, OAuthError> {
    raw.get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| OAuthError(format!("{label} response is missing {field}")))
}

fn jwt_payload(token: &str) -> Option<JsonObject> {
    let mut parts = token.split('.');
    let (_, payload, _) = (parts.next()?, parts.next()?, parts.next()?);
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    serde_json::from_slice::<Value>(&bytes).ok()?.as_object().cloned()
}

/// The ChatGPT account id inside a Codex access token.
pub fn codex_account_id(access_token: &str) -> Option<String> {
    let payload = jwt_payload(access_token)?;
    let id = payload.get(CODEX_ACCOUNT_CLAIM)?.get("chatgpt_account_id")?.as_str()?.trim();
    (!id.is_empty()).then(|| id.to_owned())
}

fn codex_credential(raw: &JsonObject, previous_refresh: Option<&str>, label: &str) -> Result<OAuthCredential, OAuthError> {
    let access = required(raw, "access_token", label)?;
    let refresh = match raw.get("refresh_token").and_then(Value::as_str).filter(|value| !value.is_empty()) {
        Some(refresh) => refresh.to_owned(),
        None => previous_refresh.map(str::to_owned).ok_or_else(|| OAuthError(format!("{label} response is missing refresh_token")))?,
    };
    let expires = match raw.get("expires_in").and_then(Value::as_f64) {
        Some(seconds) => now_ms() + (seconds * 1000.0) as i64,
        None => jwt_payload(&access)
            .and_then(|payload| payload.get("exp").and_then(Value::as_f64))
            .map(|seconds| (seconds * 1000.0) as i64)
            .ok_or_else(|| OAuthError(format!("{label} response has no expiry")))?,
    };
    if expires <= 0 {
        return Err(OAuthError(format!("{label} response has no usable expiry")));
    }
    let account_id = codex_account_id(&access).ok_or_else(|| OAuthError("Could not find the ChatGPT account id in the access token".to_owned()))?;
    Ok(OAuthCredential { access, refresh, expires, account_id: Some(account_id), metadata: JsonObject::new() })
}

async fn login_codex(client: &reqwest::Client, ui: &dyn LoginUi, signal: &CancellationToken) -> Result<OAuthCredential, OAuthError> {
    let (verifier, challenge) = pkce_pair();
    let state = random_token(16);
    let url = format!(
        "{CODEX_AUTHORIZE_URL}?{}",
        query(&[
            ("response_type", "code"),
            ("client_id", CODEX_CLIENT_ID),
            ("redirect_uri", CODEX_REDIRECT_URI),
            ("scope", CODEX_SCOPE),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("state", &state),
            ("id_token_add_organizations", "true"),
            ("codex_cli_simplified_flow", "true"),
            ("originator", "tau"),
        ])
    );
    let code = authorize(ui, signal, &url, &state, CODEX_CALLBACK, "OpenAI authentication completed. You can close this window.").await?;
    ui.progress("Exchanging authorization code...");
    let form = [
        ("grant_type", "authorization_code"),
        ("client_id", CODEX_CLIENT_ID),
        ("code", code.as_str()),
        ("code_verifier", verifier.as_str()),
        ("redirect_uri", CODEX_REDIRECT_URI),
    ];
    let label = "OpenAI Codex token exchange";
    let raw = token_response(client.post(CODEX_TOKEN_URL).form(&form).send().await, label, &[&code, &verifier]).await?;
    codex_credential(&raw, None, label)
}

async fn refresh_codex(client: &reqwest::Client, credential: &OAuthCredential) -> Result<OAuthCredential, OAuthError> {
    let form = [("grant_type", "refresh_token"), ("client_id", CODEX_CLIENT_ID), ("refresh_token", credential.refresh.as_str())];
    let label = "OpenAI Codex token refresh";
    let raw = token_response(client.post(CODEX_TOKEN_URL).form(&form).send().await, label, &[&credential.refresh]).await?;
    codex_credential(&raw, Some(&credential.refresh), label)
}

fn anthropic_credential(raw: &JsonObject, previous_refresh: Option<&str>, label: &str) -> Result<OAuthCredential, OAuthError> {
    let access = required(raw, "access_token", label)?;
    let refresh = match raw.get("refresh_token").and_then(Value::as_str).filter(|value| !value.is_empty()) {
        Some(refresh) => refresh.to_owned(),
        None => previous_refresh.map(str::to_owned).ok_or_else(|| OAuthError(format!("{label} response is missing refresh_token")))?,
    };
    let seconds = raw
        .get("expires_in")
        .and_then(Value::as_f64)
        .filter(|seconds| *seconds > 0.0)
        .ok_or_else(|| OAuthError(format!("{label} response is missing expires_in")))?;
    let expires = now_ms() + (seconds * 1000.0) as i64 - EARLY_EXPIRY_MS;
    Ok(OAuthCredential { access, refresh, expires, account_id: None, metadata: JsonObject::new() })
}

async fn login_anthropic(client: &reqwest::Client, ui: &dyn LoginUi, signal: &CancellationToken) -> Result<OAuthCredential, OAuthError> {
    let (verifier, challenge) = pkce_pair();
    let url = format!(
        "{ANTHROPIC_AUTHORIZE_URL}?{}",
        query(&[
            ("code", "true"),
            ("client_id", ANTHROPIC_CLIENT_ID),
            ("response_type", "code"),
            ("redirect_uri", ANTHROPIC_REDIRECT_URI),
            ("scope", ANTHROPIC_SCOPE),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("state", &verifier),
        ])
    );
    let code = authorize(ui, signal, &url, &verifier, ANTHROPIC_CALLBACK, "Anthropic authentication completed. You can close this window.").await?;
    // A pasted value may carry the state after a `#`.
    let input = parse_authorization_input(&code);
    let code = input.code.unwrap_or(code);
    ui.progress("Exchanging authorization code for tokens...");
    let body = serde_json::json!({
        "grant_type": "authorization_code",
        "client_id": ANTHROPIC_CLIENT_ID,
        "code": code,
        "state": input.state.unwrap_or_else(|| verifier.clone()),
        "redirect_uri": ANTHROPIC_REDIRECT_URI,
        "code_verifier": verifier,
    });
    let label = "Anthropic token exchange";
    let request = client.post(ANTHROPIC_TOKEN_URL).header("accept", "application/json").json(&body);
    let raw = token_response(request.send().await, label, &[&code, &verifier]).await?;
    anthropic_credential(&raw, None, label)
}

async fn refresh_anthropic(client: &reqwest::Client, credential: &OAuthCredential) -> Result<OAuthCredential, OAuthError> {
    let body = serde_json::json!({
        "grant_type": "refresh_token",
        "client_id": ANTHROPIC_CLIENT_ID,
        "refresh_token": credential.refresh,
    });
    let label = "Anthropic token refresh";
    let request = client.post(ANTHROPIC_TOKEN_URL).header("accept", "application/json").json(&body);
    let raw = token_response(request.send().await, label, &[&credential.refresh]).await?;
    anthropic_credential(&raw, Some(&credential.refresh), label)
}

/// The host of a GitHub Enterprise URL or domain.
pub fn normalize_github_domain(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let with_scheme = if value.contains("://") { value.to_owned() } else { format!("https://{value}") };
    let url = reqwest::Url::parse(&with_scheme).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| url.host_str().map(str::to_owned)).flatten()
}

/// The Copilot API endpoint for a token: the proxy endpoint the token names, else the
/// enterprise endpoint, else the individual one.
pub fn copilot_base_url(token: &str, enterprise_domain: Option<&str>) -> String {
    let proxy = token.split(';').find_map(|field| field.strip_prefix("proxy-ep=")).filter(|value| !value.is_empty());
    if let Some(proxy) = proxy {
        return format!("https://api.{}", proxy.strip_prefix("proxy.").unwrap_or(proxy));
    }
    match enterprise_domain {
        Some(domain) => format!("https://copilot-api.{domain}"),
        None => "https://api.individual.githubcopilot.com".to_owned(),
    }
}

async fn refresh_copilot(client: &reqwest::Client, credential: &OAuthCredential) -> Result<OAuthCredential, OAuthError> {
    let domain = credential.metadata.get("enterprise_domain").and_then(Value::as_str).unwrap_or("github.com");
    let mut request =
        client.get(format!("https://api.{domain}/copilot_internal/v2/token")).header("accept", "application/json").bearer_auth(&credential.refresh);
    for (name, value) in COPILOT_HEADERS {
        request = request.header(name, value);
    }
    let label = "Copilot token request";
    let raw = token_response(request.send().await, label, &[&credential.refresh]).await?;
    let access = required(&raw, "token", label)?;
    let expires_at = raw.get("expires_at").and_then(Value::as_f64).ok_or_else(|| OAuthError("Copilot token response is missing expires_at".to_owned()))?;
    Ok(OAuthCredential {
        access,
        refresh: credential.refresh.clone(),
        expires: (expires_at * 1000.0) as i64 - EARLY_EXPIRY_MS,
        account_id: credential.account_id.clone(),
        metadata: credential.metadata.clone(),
    })
}

async fn login_copilot(client: &reqwest::Client, ui: &dyn LoginUi, signal: &CancellationToken) -> Result<OAuthCredential, OAuthError> {
    let entered = ui.prompt("GitHub Enterprise URL or domain (blank for github.com):", true).await?;
    let enterprise = normalize_github_domain(&entered);
    if !entered.trim().is_empty() && enterprise.is_none() {
        return fail("Invalid GitHub Enterprise URL or domain");
    }
    let domain = enterprise.clone().unwrap_or_else(|| "github.com".to_owned());
    let user_agent = COPILOT_HEADERS[0].1;
    let label = "GitHub device code request";
    let request = client
        .post(format!("https://{domain}/login/device/code"))
        .header("accept", "application/json")
        .header("user-agent", user_agent)
        .form(&[("client_id", COPILOT_CLIENT_ID), ("scope", "read:user")]);
    let device = token_response(request.send().await, label, &[]).await?;
    let device_code = required(&device, "device_code", label)?;
    let user_code = required(&device, "user_code", label)?;
    let verification_uri = required(&device, "verification_uri", label)?;
    if !reqwest::Url::parse(&verification_uri).is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.has_host()) {
        return fail("The device code response named an untrusted verification address");
    }
    let mut interval = device.get("interval").and_then(Value::as_f64).map_or(Duration::from_secs(5), |seconds| bounded_secs(seconds, Duration::from_secs(1)));
    let lifetime =
        device.get("expires_in").and_then(Value::as_f64).ok_or_else(|| OAuthError("GitHub device code response is missing expires_in".to_owned()))?;
    ui.show_device_code(&user_code, &verification_uri);
    open_in_browser(&verification_uri);

    let deadline = tokio::time::Instant::now() + bounded_secs(lifetime, Duration::from_secs(1));
    let github_token = loop {
        tokio::select! {
            () = signal.cancelled() => return fail("Login cancelled"),
            () = tokio::time::sleep(interval) => {}
        }
        if tokio::time::Instant::now() >= deadline {
            return fail("The device code expired before the login was completed");
        }
        let request = client
            .post(format!("https://{domain}/login/oauth/access_token"))
            .header("accept", "application/json")
            .header("user-agent", user_agent)
            .form(&[("client_id", COPILOT_CLIENT_ID), ("device_code", device_code.as_str()), ("grant_type", "urn:ietf:params:oauth:grant-type:device_code")]);
        let Ok(response) = request.send().await else { continue };
        let Ok(Value::Object(raw)) = response.json::<Value>().await else { continue };
        if let Some(token) = raw.get("access_token").and_then(Value::as_str).filter(|token| !token.is_empty()) {
            break token.to_owned();
        }
        match raw.get("error").and_then(Value::as_str) {
            Some("authorization_pending") => {}
            Some("slow_down") => {
                let fallback = (interval + Duration::from_secs(5)).min(Duration::from_secs(86_400));
                interval = raw.get("interval").and_then(Value::as_f64).map_or(fallback, |seconds| bounded_secs(seconds, Duration::from_secs(1)));
            }
            other => {
                let description = raw.get("error_description").and_then(Value::as_str).unwrap_or_default();
                return fail(format!("Device flow failed: {} {description}", other.unwrap_or("unknown error")).trim().to_owned());
            }
        }
    };
    ui.progress("Exchanging GitHub token for Copilot access...");
    let mut metadata = JsonObject::new();
    if let Some(domain) = enterprise {
        metadata.insert("enterprise_domain".to_owned(), Value::from(domain));
    }
    let seed = OAuthCredential { access: github_token.clone(), refresh: github_token, expires: 1, account_id: None, metadata };
    refresh_copilot(client, &seed).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasted_authorization_input_is_understood_in_every_form() {
        let url = parse_authorization_input(" http://localhost:1455/auth/callback?code=abc&state=xyz ");
        assert_eq!((url.code.as_deref(), url.state.as_deref()), (Some("abc"), Some("xyz")));
        let pair = parse_authorization_input("abc#xyz");
        assert_eq!((pair.code.as_deref(), pair.state.as_deref()), (Some("abc"), Some("xyz")));
        let query = parse_authorization_input("code=abc&state=xyz");
        assert_eq!((query.code.as_deref(), query.state.as_deref()), (Some("abc"), Some("xyz")));
        assert_eq!(parse_authorization_input("rawcode").code.as_deref(), Some("rawcode"));
        assert_eq!(parse_authorization_input("  "), AuthorizationInput::default());
    }

    #[test]
    fn pkce_challenges_are_the_sha256_of_their_verifier() {
        let (verifier, challenge) = pkce_pair();
        assert!(verifier.len() >= 43 && verifier.len() <= 128, "RFC 7636 length");
        assert_eq!(challenge, base64url(&Sha256::digest(verifier.as_bytes())));
        assert_ne!(pkce_pair().0, verifier);
    }

    #[test]
    fn codex_account_ids_come_from_the_access_token() {
        let payload = base64url(br#"{"exp": 2000000000, "https://api.openai.com/auth": {"chatgpt_account_id": " acct_1 "}}"#);
        let token = format!("header.{payload}.signature");
        assert_eq!(codex_account_id(&token).as_deref(), Some("acct_1"));
        assert_eq!(codex_account_id("not-a-jwt"), None);
        let raw = serde_json::json!({"access_token": token, "refresh_token": "r1", "expires_in": 3600});
        let credential = codex_credential(raw.as_object().unwrap(), None, "test").unwrap();
        assert_eq!(credential.account_id.as_deref(), Some("acct_1"));
        assert!(!credential.is_expired());
        let auth = OAuthProvider::OpenAiCodex.runtime_auth(&credential);
        assert_eq!(auth.headers, [(ACCOUNT_ID_HEADER.to_owned(), "acct_1".to_owned())]);
        let rotated = serde_json::json!({"access_token": token});
        let kept = codex_credential(rotated.as_object().unwrap(), Some("old-refresh"), "test").unwrap();
        assert_eq!((kept.refresh.as_str(), kept.expires), ("old-refresh", 2_000_000_000_000));
    }

    #[test]
    fn a_wait_a_server_sent_never_panics_and_stays_in_bounds() {
        // The four inputs Finding 2 of the round-4 review named: a negative interval, a zero
        // one, one too large for Duration::from_secs_f64 to take, and one so large it is
        // infinity before it gets there (Rust `f64::from_str`, as retry.rs reads for
        // Retry-After). None of these may panic; all clamp into a day at most.
        for seconds in [-1.0, 0.0, 1e19, f64::INFINITY, f64::NAN, f64::NEG_INFINITY] {
            let wait = bounded_secs(seconds, Duration::from_secs(1));
            assert!(wait >= Duration::from_secs(1) && wait <= Duration::from_secs(86_400), "{seconds}: {wait:?}");
        }
        assert_eq!(bounded_secs(30.0, Duration::from_secs(1)), Duration::from_secs(30), "an ordinary value is kept");
        // `Instant::now() + this` must not overflow either, for every one of them.
        for seconds in [-1.0, 1e19, f64::INFINITY, f64::NAN] {
            let _ = tokio::time::Instant::now() + bounded_secs(seconds, Duration::from_secs(1));
        }
    }

    #[test]
    fn copilot_endpoints_and_domains() {
        assert_eq!(copilot_base_url("tid=1;proxy-ep=proxy.business.githubcopilot.com;x=y", None), "https://api.business.githubcopilot.com");
        assert_eq!(copilot_base_url("token", Some("ghe.example.com")), "https://copilot-api.ghe.example.com");
        assert_eq!(copilot_base_url("token", None), "https://api.individual.githubcopilot.com");
        assert_eq!(normalize_github_domain("https://ghe.example.com/login").as_deref(), Some("ghe.example.com"));
        assert_eq!(normalize_github_domain("company.ghe.com").as_deref(), Some("company.ghe.com"));
        assert_eq!(normalize_github_domain(" "), None);
        assert_eq!(OAuthProvider::for_provider("github-copilot"), Some(OAuthProvider::GitHubCopilot));
        assert_eq!(OAuthProvider::for_provider("openrouter"), None);
    }

    #[tokio::test]
    async fn the_callback_server_accepts_only_the_right_path_and_state() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { serve_callback(listener, "/auth/callback", "good-state", "Done.").await });
        let get = |target: &'static str| async move {
            let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
            stream.write_all(format!("GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes()).await.unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).await.unwrap();
            response
        };
        assert!(get("/other").await.starts_with("HTTP/1.1 404"));
        assert!(get("/auth/callback?code=c&state=bad").await.starts_with("HTTP/1.1 400"));
        let ok = get("/auth/callback?code=the-code&state=good-state").await;
        assert!(ok.starts_with("HTTP/1.1 200") && ok.ends_with("<p>Done.</p>"), "{ok}");
        assert_eq!(server.await.unwrap().as_deref(), Some("the-code"));
    }
}
