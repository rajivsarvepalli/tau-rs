//! HTTP plumbing shared by the provider adapters: one client setup, cancellable sends and body
//! reads, and secret-free error text.

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Once;
use std::time::Duration;

use bytes::Bytes;
use futures_core::Stream;
use futures_util::StreamExt;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, LOCATION, RETRY_AFTER};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::provider::ProviderError;
use crate::retry::parse_retry_after;
use crate::sse::{SseDecoder, SseEvent};

/// Longest silence tolerated while a response streams. A whole response may take far longer.
pub const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(120);
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ERROR_DETAIL_CHARS: usize = 1000;

static CRYPTO_PROVIDER: Once = Once::new();

/// Install the process-wide TLS crypto provider once (ring).
pub fn install_crypto_provider() {
    CRYPTO_PROVIDER.call_once(|| {
        // An embedding application may already have installed one; that is fine.
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Build an HTTP client: system or environment proxies, a connect timeout, and a read timeout
/// that limits silence between bytes rather than the length of a streamed response.
pub fn client(read_timeout: Duration) -> Result<reqwest::Client, ProviderError> {
    client_with_redirects(read_timeout, reqwest::redirect::Policy::default())
}

pub(crate) fn client_with_redirects(read_timeout: Duration, redirects: reqwest::redirect::Policy) -> Result<reqwest::Client, ProviderError> {
    install_crypto_provider();
    let mut builder = reqwest::Client::builder()
        .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
        .read_timeout(read_timeout)
        .user_agent(concat!("tau/", env!("CARGO_PKG_VERSION")))
        .redirect(redirects);
    for proxy in socks_proxies_from_env() {
        builder = builder.proxy(proxy);
    }
    builder.build().map_err(|error| ProviderError::Config(format!("could not build HTTP client: {error}")))
}

/// Rewrite the generic `socks://` scheme, which some systems set, to `socks5://`.
pub fn normalize_proxy_url(url: &str) -> String {
    match url.get(..8) {
        Some(prefix) if prefix.eq_ignore_ascii_case("socks://") => format!("socks5://{}", &url[8..]),
        _ => url.to_owned(),
    }
}

/// Explicit proxies for environment variables that use `socks://`. Other values are left to the
/// HTTP client's own environment and system proxy handling.
fn socks_proxies_from_env() -> Vec<reqwest::Proxy> {
    enum Scope {
        All,
        Https,
        Http,
    }
    let scopes = [(["ALL_PROXY", "all_proxy"], Scope::All), (["HTTPS_PROXY", "https_proxy"], Scope::Https), (["HTTP_PROXY", "http_proxy"], Scope::Http)];
    let mut proxies = Vec::new();
    for (names, scope) in scopes {
        let Some(value) = names.iter().find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty())) else {
            continue;
        };
        let normalized = normalize_proxy_url(&value);
        if normalized == value {
            continue;
        }
        let proxy = match scope {
            Scope::All => reqwest::Proxy::all(&normalized),
            Scope::Https => reqwest::Proxy::https(&normalized),
            Scope::Http => reqwest::Proxy::http(&normalized),
        };
        if let Ok(proxy) = proxy {
            proxies.push(proxy.no_proxy(reqwest::NoProxy::from_env()));
        }
    }
    proxies
}

/// Build a header map from configured pairs, rejecting invalid names or values.
pub fn header_map(pairs: &[(String, String)]) -> Result<HeaderMap, ProviderError> {
    let mut headers = HeaderMap::new();
    for (name, value) in pairs {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| ProviderError::Config(format!("invalid HTTP header name: {name}")))?;
        let value = HeaderValue::from_str(value).map_err(|_| ProviderError::Config(format!("invalid value for HTTP header {name}")))?;
        headers.insert(name, value);
    }
    Ok(headers)
}

/// Insert a header unless one with the same name (any case) is already present.
pub fn insert_default_header(headers: &mut HeaderMap, name: &'static str, value: &str) {
    if headers.contains_key(name) {
        return;
    }
    if let Ok(value) = HeaderValue::from_str(value) {
        headers.insert(name, value);
    }
}

/// An HTTP response with an error status.
#[derive(Debug, Clone)]
pub struct HttpFailure {
    pub status: u16,
    pub body: String,
    pub retry_after: Option<Duration>,
    pub headers: HeaderMap,
}

/// The outcome of sending one request.
#[derive(Debug)]
pub enum Sent {
    Ok(reqwest::Response),
    Status(HttpFailure),
    Transport(String),
    Cancelled,
}

/// The most of a failed response is kept. An error page from whatever is between here and the
/// provider can be any size the person who configured it chose, and the whole of it is read before
/// the first thousand characters of it are shown.
const MAX_FAILURE_BODY_BYTES: usize = 1024 * 1024;

/// Send a request, stopping early when `signal` is cancelled.
pub async fn send(request: reqwest::RequestBuilder, signal: &CancellationToken) -> Sent {
    let response = tokio::select! {
        biased;
        () = signal.cancelled() => return Sent::Cancelled,
        response = request.send() => response,
    };
    let response = match response {
        Ok(response) => response,
        Err(error) => return Sent::Transport(transport_message(error)),
    };
    let status = response.status();
    // Not "anything under 400". A redirect this client was told not to follow, and a 204 that
    // carries nothing, are both responses with no answer in them, and reading one as the start of
    // an event stream ends with "the stream ended before the response completed" -- after the same
    // request was sent again, because a cut-short stream is worth retrying and a redirect is not.
    if status.is_success() {
        return Sent::Ok(response);
    }
    let status = status.as_u16();
    let headers = response.headers().clone();
    let retry_after = headers.get(RETRY_AFTER).and_then(|value| value.to_str().ok()).and_then(parse_retry_after);
    let body = match redirect_note(status, &headers) {
        Some(note) => note,
        None => read_failure_body(response, signal).await,
    };
    Sent::Status(HttpFailure { status, body, retry_after, headers })
}

/// Where a redirect wanted to go, which is the whole of what is worth saying about one. The page
/// that comes with it says nothing nobody can act on, and it is not an event stream, which is what
/// the reader would otherwise go on to try to decode. `None` when this is not a redirect, or is one
/// with no destination to name.
fn redirect_note(status: u16, headers: &HeaderMap) -> Option<String> {
    if !(300..400).contains(&status) {
        return None;
    }
    Some(match headers.get(LOCATION).and_then(|value| value.to_str().ok()) {
        Some(location) => format!("redirected to {location}"),
        None => "redirected with no destination to name".to_owned(),
    })
}

/// The body of a failed response, to a bound, in the words that say whether it arrived.
///
/// A body that could not be read is not an empty one: an empty `429` has nothing to say and looks
/// the same here as one whose `quota exceeded` was lost on the way, and the second one is a
/// permanent error the first reading will retry.
async fn read_failure_body(response: reqwest::Response, signal: &CancellationToken) -> String {
    let mut body = Body::new(response);
    let mut kept: Vec<u8> = Vec::new();
    let mut lost = None;
    loop {
        if kept.len() >= MAX_FAILURE_BODY_BYTES {
            break;
        }
        match body.next(signal).await {
            Chunk::Data(bytes) => kept.extend_from_slice(&bytes),
            Chunk::End => break,
            Chunk::Failed(message) => {
                lost = Some(message);
                break;
            }
            Chunk::Cancelled => break,
        }
    }
    let mut text = String::from_utf8_lossy(&kept).into_owned();
    if let Some(message) = lost {
        // Kept apart from a body that simply was not there, so the reader can tell the two apart.
        text.push_str(&format!("{}(the response body did not arrive: {message})", if text.is_empty() { "" } else { "\n" }));
    }
    text
}

/// Describe a transport failure without the request URL, which can carry secrets in its query.
pub fn transport_message(error: reqwest::Error) -> String {
    let error = error.without_url();
    let mut message = error.to_string();
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        let text = cause.to_string();
        if !message.contains(&text) {
            message.push_str(": ");
            message.push_str(&text);
        }
        source = cause.source();
    }
    message
}

/// One read from a response body.
#[derive(Debug)]
pub enum Chunk {
    Data(Bytes),
    End,
    Failed(String),
    Cancelled,
}

type ByteStream = Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send>>;

/// A streaming response body with cancellable reads.
pub struct Body {
    stream: ByteStream,
}

impl std::fmt::Debug for Body {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Body")
    }
}

impl Body {
    pub fn new(response: reqwest::Response) -> Self {
        Self { stream: Box::pin(response.bytes_stream()) }
    }

    /// A body from in-memory chunks, for tests.
    pub fn from_chunks(chunks: Vec<Bytes>) -> Self {
        Self { stream: Box::pin(futures_util::stream::iter(chunks.into_iter().map(Ok))) }
    }

    pub async fn next(&mut self, signal: &CancellationToken) -> Chunk {
        tokio::select! {
            biased;
            () = signal.cancelled() => Chunk::Cancelled,
            item = self.stream.next() => match item {
                Some(Ok(bytes)) => Chunk::Data(bytes),
                Some(Err(error)) => Chunk::Failed(transport_message(error)),
                None => Chunk::End,
            },
        }
    }
}

/// One step of reading server-sent events.
#[derive(Debug)]
pub enum SseNext {
    Event(SseEvent),
    End,
    Failed(String),
    Cancelled,
}

/// A response body decoded as server-sent events.
#[derive(Debug)]
pub struct SseBody {
    body: Body,
    decoder: SseDecoder,
    pending: VecDeque<SseEvent>,
    finished: bool,
}

impl SseBody {
    pub fn new(body: Body) -> Self {
        Self { body, decoder: SseDecoder::new(), pending: VecDeque::new(), finished: false }
    }

    pub async fn next(&mut self, signal: &CancellationToken) -> SseNext {
        loop {
            if let Some(event) = self.pending.pop_front() {
                return SseNext::Event(event);
            }
            if self.finished {
                return SseNext::End;
            }
            match self.body.next(signal).await {
                Chunk::Data(bytes) => self.pending.extend(self.decoder.feed(&bytes)),
                Chunk::End => {
                    self.finished = true;
                    self.pending.extend(self.decoder.finish());
                }
                Chunk::Failed(message) => return SseNext::Failed(message),
                Chunk::Cancelled => return SseNext::Cancelled,
            }
        }
    }
}

/// "`provider` request failed with status N for model M: detail".
pub fn http_error_message(provider: &str, status: u16, body: &str, model: Option<&str>) -> String {
    let mut message = format!("{provider} request failed with status {status}");
    if let Some(model) = model.filter(|model| !model.is_empty()) {
        message.push_str(" for model ");
        message.push_str(model);
    }
    let detail = http_error_detail(body);
    if !detail.is_empty() {
        message.push_str(": ");
        message.push_str(&detail);
    }
    message
}

/// The most useful short detail of an error body: a JSON error message or code, an HTML
/// page's title, or the start of the text.
pub fn http_error_detail(body: &str) -> String {
    let trimmed = body.trim();
    if let Ok(value) = serde_json::from_str::<Value>(trimmed)
        && let Some(detail) = error_detail(&value)
    {
        return truncate_chars(&detail, MAX_ERROR_DETAIL_CHARS);
    }
    if trimmed.starts_with('<')
        && let Some(title) = html_title(trimmed)
    {
        return truncate_chars(&title, MAX_ERROR_DETAIL_CHARS);
    }
    truncate_chars(trimmed, MAX_ERROR_DETAIL_CHARS)
}

/// The message or code of a provider error object, searching the common shapes.
pub fn error_detail(value: &Value) -> Option<String> {
    if let Value::Array(items) = value {
        return items.iter().find_map(error_detail);
    }
    let object = value.as_object()?;
    if let Some(Value::Object(error)) = object.get("error") {
        for key in ["message", "code", "type"] {
            if let Some(Value::String(text)) = error.get(key)
                && !text.is_empty()
            {
                return Some(text.clone());
            }
        }
    }
    for key in ["message", "detail", "error", "Message"] {
        match object.get(key) {
            Some(Value::String(text)) if !text.is_empty() => return Some(text.clone()),
            Some(nested @ (Value::Object(_) | Value::Array(_))) => {
                if let Some(detail) = error_detail(nested) {
                    return Some(detail);
                }
            }
            _ => {}
        }
    }
    None
}

fn html_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<title>")? + "<title>".len();
    let end = lower[start..].find("</title>")? + start;
    let title = html[start..end].trim();
    (!title.is_empty()).then(|| format!("HTML error page: {title}"))
}

/// Truncate to at most `limit` characters, marking the cut.
pub fn truncate_chars(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_messages_prefer_structured_details() {
        let body = r#"{"error": {"message": "model not found", "code": "404"}}"#;
        assert_eq!(http_error_message("OpenAI", 404, body, Some("gpt-x")), "OpenAI request failed with status 404 for model gpt-x: model not found");
        assert_eq!(http_error_detail(r#"[{"error": {"code": "RESOURCE_EXHAUSTED"}}]"#), "RESOURCE_EXHAUSTED");
        assert_eq!(http_error_detail(r#"{"detail": "bad"}"#), "bad");
        assert_eq!(http_error_detail(r#"{"Message": "Bedrock says no"}"#), "Bedrock says no");
        assert_eq!(http_error_detail("<html><head><title>502 Bad Gateway</title></head></html>"), "HTML error page: 502 Bad Gateway");
        assert_eq!(http_error_message("X", 500, "  ", None), "X request failed with status 500");
        assert_eq!(truncate_chars("abcdef", 3), "abc…");
    }

    #[test]
    fn socks_scheme_is_normalized() {
        assert_eq!(normalize_proxy_url("socks://127.0.0.1:1080"), "socks5://127.0.0.1:1080");
        assert_eq!(normalize_proxy_url("SOCKS://h:1"), "socks5://h:1");
        assert_eq!(normalize_proxy_url("socks5h://h:1"), "socks5h://h:1");
    }

    #[test]
    fn a_redirect_is_named_by_where_it_pointed() {
        let mut headers = HeaderMap::new();
        assert_eq!(redirect_note(200, &headers), None, "an answer is not a redirect");
        assert_eq!(redirect_note(500, &headers), None, "and neither is a failure with a body to read");
        assert_eq!(redirect_note(307, &headers).as_deref(), Some("redirected with no destination to name"));
        headers.insert(LOCATION, HeaderValue::from_static("https://moved.example/v1"));
        assert_eq!(redirect_note(301, &headers).as_deref(), Some("redirected to https://moved.example/v1"));
        // A destination that is not UTF-8 is not worth putting in a message; the status is.
        let mut odd = HeaderMap::new();
        odd.insert(LOCATION, HeaderValue::from_bytes(&[0xF0, 0x28, 0x8C, 0x28]).unwrap());
        assert_eq!(redirect_note(302, &odd).as_deref(), Some("redirected with no destination to name"));
    }

    #[tokio::test]
    async fn sse_body_reads_events_from_chunks() {
        let body = Body::from_chunks(vec![Bytes::from("data: a\n"), Bytes::from("\ndata: b")]);
        let mut sse = SseBody::new(body);
        let signal = CancellationToken::new();
        let mut data = Vec::new();
        loop {
            match sse.next(&signal).await {
                SseNext::Event(event) => data.push(event.data),
                SseNext::End => break,
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(data, ["a", "b"]);
    }
}
