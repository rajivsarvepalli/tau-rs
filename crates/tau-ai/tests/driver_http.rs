//! End-to-end adapter behaviour over real HTTP against a local mock server.

#![allow(clippy::unwrap_used)]

mod common;

use std::time::Duration;

use common::{MockResponse, serve};
use futures_util::StreamExt;
use tau_ai::providers::HttpSettings;
use tau_ai::providers::openai::{OpenAiApi, OpenAiCompat, OpenAiConfig, OpenAiProvider, SessionAffinity};
use tau_ai::{AssistantMessageEvent, CancellationToken, DoneReason, ErrorReason, ModelProvider, RetryPolicy, StreamRequest, UserMessage};

fn provider(url: &str, api: OpenAiApi, retries: u32) -> OpenAiProvider {
    provider_with(url, api, retries, OpenAiCompat::default())
}

fn provider_with(url: &str, api: OpenAiApi, retries: u32, compat: OpenAiCompat) -> OpenAiProvider {
    let mut http = HttpSettings::new("mock", "Mock", url, "sk-test");
    http.retry = RetryPolicy { max_retries: retries, max_delay: Duration::from_millis(10) };
    OpenAiProvider::new(OpenAiConfig { http, api, compat }).unwrap()
}

fn hello() -> MockResponse {
    MockResponse::sse(&[r#"{"choices":[{"delta":{"content":"Hello"},"finish_reason":"stop"}]}"#, "[DONE]"])
}

fn request() -> StreamRequest {
    StreamRequest { model: "m1".into(), system: "be brief".into(), messages: vec![UserMessage::new("hi").into()], ..Default::default() }
}

/// A redirect is not an answer. Reading one as the start of an event stream said so as "the stream
/// ended before the response completed" -- and then asked for the same bytes again, because a
/// cut-short stream is worth retrying and a redirect is not. The status and the place it pointed at
/// are the whole of what is worth saying, and neither reached the reader.
#[tokio::test]
async fn a_redirect_says_it_was_a_redirect_and_is_not_asked_for_again() {
    // With a `location` this client would follow the redirect itself, as it is configured to; one
    // with no destination is a response that has to be answered here.
    let server = serve(vec![MockResponse::new(307, "text/html", "<html>moved</html>")]).await;
    let provider = provider(&server.url, OpenAiApi::ChatCompletions, 2);
    let events: Vec<_> = provider.stream(request(), CancellationToken::new()).collect().await;
    let Some(AssistantMessageEvent::Error { error, .. }) = events.last() else { panic!("{events:?}") };
    let message = error.error_message.as_deref().unwrap_or_default();
    assert!(message.contains("status 307"), "{message}");
    assert!(message.contains("redirected"), "it says what it was: {message}");
    assert!(!message.contains("ended before"), "and does not blame the stream: {message}");
    assert_eq!(server.requests().len(), 1, "a redirect is not a reason to ask again");
}

/// A body that stops arriving is not a body that was empty. An empty `429` has nothing to say and a
/// `429` whose `quota exceeded` was lost on the way look the same to whoever reads the message --
/// and the second is permanent, so retrying it is a waste of the run.
#[tokio::test]
async fn an_error_body_that_stops_arriving_says_that_it_did() {
    let server = serve(vec![MockResponse::new(429, "application/json", r#"{"error":{"message":"slow down"#).cut_short()]).await;
    let provider = provider(&server.url, OpenAiApi::ChatCompletions, 0);
    let events: Vec<_> = provider.stream(request(), CancellationToken::new()).collect().await;
    let Some(AssistantMessageEvent::Error { error, .. }) = events.last() else { panic!("{events:?}") };
    let message = error.error_message.as_deref().unwrap_or_default();
    assert!(message.contains("did not arrive"), "the reader is told the body was lost: {message}");
}

#[tokio::test]
async fn retries_a_transient_status_then_streams() {
    let server = serve(vec![
        MockResponse::new(503, "application/json", r#"{"error":{"message":"busy"}}"#).header("retry-after", "0"),
        MockResponse::sse(&[r#"{"choices":[{"delta":{"content":"Hel"}}]}"#, r#"{"choices":[{"delta":{"content":"lo"},"finish_reason":"stop"}]}"#, "[DONE]"]),
    ])
    .await;
    let provider = provider(&server.url, OpenAiApi::ChatCompletions, 2);
    let events: Vec<_> = provider.stream(request(), CancellationToken::new()).collect().await;
    let kinds: Vec<&str> = events
        .iter()
        .map(|event| match event {
            AssistantMessageEvent::Retry { .. } => "retry",
            AssistantMessageEvent::Start { .. } => "start",
            AssistantMessageEvent::Done { .. } => "done",
            AssistantMessageEvent::Error { .. } => "error",
            _ => "block",
        })
        .collect();
    assert_eq!(kinds.first(), Some(&"retry"));
    assert_eq!(kinds.last(), Some(&"done"));
    assert_eq!(kinds.iter().filter(|kind| **kind == "start").count(), 1);
    let Some(AssistantMessageEvent::Done { reason, message }) = events.last() else { panic!() };
    assert_eq!(*reason, DoneReason::Stop);
    assert_eq!(message.text(), "Hello");
    assert_eq!(message.provider, "mock");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].path, "/chat/completions");
    assert_eq!(requests[1].header("authorization"), Some("Bearer sk-test"));
    assert_eq!(requests[1].json()["model"], "m1");
}

#[tokio::test]
async fn non_transient_status_fails_with_the_provider_detail() {
    let server = serve(vec![MockResponse::new(400, "application/json", r#"{"error":{"message":"bad tool schema"}}"#)]).await;
    let provider = provider(&server.url, OpenAiApi::ChatCompletions, 2);
    let events: Vec<_> = provider.stream(request(), CancellationToken::new()).collect().await;
    let Some(AssistantMessageEvent::Error { reason, error }) = events.last() else { panic!() };
    assert_eq!(*reason, ErrorReason::Error);
    assert_eq!(error.error_message.as_deref(), Some("Mock request failed with status 400 for model m1: bad tool schema"));
    let details = error.diagnostics.as_ref().unwrap()[0].details.as_ref().unwrap();
    assert_eq!(details["statusCode"], 400);
    assert_eq!(details["attempts"], 1);
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn a_json_body_on_success_is_reported_not_parsed_as_a_stream() {
    let server = serve(vec![MockResponse::new(200, "application/json", r#"{"message":"use the v2 endpoint"}"#)]).await;
    let provider = provider(&server.url, OpenAiApi::ChatCompletions, 0);
    let events: Vec<_> = provider.stream(request(), CancellationToken::new()).collect().await;
    let Some(AssistantMessageEvent::Error { error, .. }) = events.last() else { panic!() };
    assert!(error.error_message.as_deref().unwrap().contains("use the v2 endpoint"));
}

#[tokio::test]
async fn an_incomplete_stream_before_output_is_retried() {
    let server = serve(vec![
        MockResponse::sse(&[r#"{"type":"response.created","response":{"id":"r1"}}"#]),
        MockResponse::sse(&[r#"{"type":"response.output_text.delta","delta":"ok"}"#, r#"{"type":"response.completed","response":{"status":"completed"}}"#]),
    ])
    .await;
    let provider = provider(&server.url, OpenAiApi::Responses, 1);
    let events: Vec<_> = provider.stream(request(), CancellationToken::new()).collect().await;
    assert!(events.iter().any(|event| matches!(event, AssistantMessageEvent::Retry { .. })));
    let Some(AssistantMessageEvent::Done { message, .. }) = events.last() else { panic!("{:?}", events.last()) };
    assert_eq!(message.text(), "ok");
    assert_eq!(server.requests()[0].path, "/responses");
}

#[tokio::test]
async fn an_incomplete_stream_after_output_fails_without_retry() {
    let server = serve(vec![MockResponse::sse(&[r#"{"choices":[{"delta":{"content":"half"}}]}"#])]).await;
    let provider = provider(&server.url, OpenAiApi::ChatCompletions, 2);
    let events: Vec<_> = provider.stream(request(), CancellationToken::new()).collect().await;
    let Some(AssistantMessageEvent::Error { error, .. }) = events.last() else { panic!() };
    assert_eq!(error.text(), "half");
    assert!(error.error_message.as_deref().unwrap().contains("ended before the response completed"));
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn cancelling_mid_stream_aborts_promptly() {
    let server = serve(vec![MockResponse::sse(&[r#"{"choices":[{"delta":{"content":"partial"}}]}"#]).hanging()]).await;
    let provider = provider(&server.url, OpenAiApi::ChatCompletions, 0);
    let signal = CancellationToken::new();
    let mut stream = provider.stream(request(), signal.clone());
    let started = std::time::Instant::now();
    let mut last = None;
    while let Some(event) = stream.next().await {
        if matches!(event, AssistantMessageEvent::TextDelta { .. }) {
            signal.cancel();
        }
        last = Some(event);
    }
    assert!(started.elapsed() < Duration::from_secs(5));
    let Some(AssistantMessageEvent::Error { reason, error }) = last else { panic!() };
    assert_eq!(reason, ErrorReason::Aborted);
    assert_eq!(error.text(), "partial");
}

#[tokio::test]
async fn the_wait_a_server_asks_for_is_the_wait_before_the_next_attempt() {
    let busy = || MockResponse::new(429, "application/json", r#"{"error":{"message":"slow down"}}"#);
    let server = serve(vec![busy().header("retry-after", "0.3"), hello()]).await;
    let provider = provider(&server.url, OpenAiApi::ChatCompletions, 1);
    let started = std::time::Instant::now();
    let events: Vec<_> = provider.stream(request(), CancellationToken::new()).collect().await;
    // Without the header the wait would be the policy's own, ten milliseconds at most.
    let waits: Vec<u64> =
        events.iter().filter_map(|event| if let AssistantMessageEvent::Retry { delay_ms, .. } = event { Some(*delay_ms) } else { None }).collect();
    assert_eq!(waits, [300]);
    assert!(started.elapsed() >= Duration::from_millis(300), "{:?}", started.elapsed());
    assert!(matches!(events.last(), Some(AssistantMessageEvent::Done { .. })), "{:?}", events.last());
    assert_eq!(server.requests().len(), 2);

    // A wait of more than a minute is not sat through: the request fails with what the server said.
    let server = serve(vec![busy().header("retry-after", "3600"), hello()]).await;
    let patient = provider_with(&server.url, OpenAiApi::ChatCompletions, 1, OpenAiCompat::default());
    let events: Vec<_> = patient.stream(request(), CancellationToken::new()).collect().await;
    let Some(AssistantMessageEvent::Error { error, .. }) = events.last() else { panic!("{:?}", events.last()) };
    assert_eq!(error.error_message.as_deref(), Some("Mock request failed with status 429 for model m1: slow down"));
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn the_session_is_named_in_the_header_the_server_asks_for() {
    let cases = [
        (SessionAffinity::OpenCode, Some("x-opencode-session")),
        (SessionAffinity::OpenRouter, Some("x-session-id")),
        (SessionAffinity::OpenAi, Some("session_id")),
        (SessionAffinity::None, None),
    ];
    let names = ["x-opencode-session", "x-session-id", "session_id"];
    for (session_affinity, header) in cases {
        let server = serve(vec![hello(), hello()]).await;
        let provider = provider_with(&server.url, OpenAiApi::ChatCompletions, 0, OpenAiCompat { session_affinity, ..OpenAiCompat::default() });
        let with_session = StreamRequest { session_id: Some("session-1".into()), ..request() };
        for request in [with_session, request()] {
            let events: Vec<_> = provider.stream(request, CancellationToken::new()).collect().await;
            assert!(matches!(events.last(), Some(AssistantMessageEvent::Done { .. })), "{:?}", events.last());
        }
        let requests = server.requests();
        let sent: Vec<(&str, &str)> = names.iter().filter_map(|name| requests[0].header(name).map(|value| (*name, value))).collect();
        assert_eq!(sent, header.map(|name| (name, "session-1")).into_iter().collect::<Vec<_>>(), "{session_affinity:?}");
        assert!(names.iter().all(|name| requests[1].header(name).is_none()), "a request without a session names none");
    }
}
