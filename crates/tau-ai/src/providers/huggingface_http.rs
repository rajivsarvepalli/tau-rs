//! Loopback coverage through the real OpenAI adapter and request driver.

#![allow(clippy::unwrap_used)]

#[path = "../../tests/common/mod.rs"]
mod common;

use std::time::Duration;

use common::{MockResponse, MockServer, serve};
use futures_util::StreamExt;

use super::{OpenAiApi, OpenAiCompat, OpenAiConfig, OpenAiProvider};
use crate::providers::HttpSettings;
use crate::providers::huggingface::{HuggingFaceRoute, route_checkpoint};
use crate::{AssistantMessage, AssistantMessageEvent as Event, CancellationToken, ModelProvider, RetryPolicy, StreamRequest, UserMessage};

const MODEL: &str = "org/model";
const SESSION: &str = "local-session";

fn provider(server: &MockServer, retries: u32, restored: Option<&str>) -> OpenAiProvider {
    let mut http = HttpSettings::new("huggingface", "Hugging Face", &server.url, "test-key");
    http.retry = RetryPolicy { max_retries: retries, max_delay: Duration::ZERO };
    http.response_provider_header = Some("x-inference-provider".to_owned());
    let config = OpenAiConfig { http, api: OpenAiApi::ChatCompletions, compat: OpenAiCompat::default() };
    let route = HuggingFaceRoute::new(MODEL, SESSION, restored);
    assert!(OpenAiProvider::new_huggingface(config.clone(), route.clone()).is_err(), "the production constructor rejects loopback");
    crate::http::install_crypto_provider();
    let client = reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_secs(5)).build().unwrap();
    let mut provider = OpenAiProvider::with_client(config, client);
    provider.huggingface = Some(route);
    provider
}

fn request() -> StreamRequest {
    StreamRequest { model: MODEL.into(), session_id: Some(SESSION.into()), messages: vec![UserMessage::new("hi").into()], ..Default::default() }
}

fn success(route: &str) -> MockResponse {
    MockResponse::sse(&[r#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]}"#, "[DONE]"]).header("X-Inference-Provider", route)
}

fn busy() -> MockResponse {
    MockResponse::new(503, "application/json", r#"{"error":{"message":"temporarily unavailable"}}"#)
}

async fn response(provider: &OpenAiProvider, request: StreamRequest) -> Vec<Event> {
    provider.stream(request, CancellationToken::new()).collect().await
}

fn done(events: &[Event]) -> &AssistantMessage {
    let Some(Event::Done { message, .. }) = events.last() else { panic!("{events:?}") };
    assert_eq!(message.model, MODEL);
    assert_eq!(events.iter().filter(|event| event.is_terminal()).count(), 1);
    message
}

fn wire_models(server: &MockServer) -> Vec<String> {
    server.requests().iter().map(|request| request.json()["model"].as_str().unwrap().to_owned()).collect()
}

#[tokio::test]
async fn huggingface_route_learns_only_for_the_matching_session_and_model() {
    let server = serve(vec![success(" deepinfra "), success("other"), success("other"), success("other"), success("third")]).await;
    let provider = provider(&server, 1, None);
    let events = response(&provider, request()).await;
    let message = done(&events);
    assert_eq!(message.response_provider.as_deref(), Some("deepinfra"));
    assert_eq!(route_checkpoint(message, SESSION), Some(Some("deepinfra")));
    let events = response(&provider, StreamRequest { session_id: None, ..request() }).await;
    assert_eq!(route_checkpoint(done(&events), SESSION), None);
    let events = response(&provider, StreamRequest { session_id: Some("a-different-session".to_owned()), ..request() }).await;
    assert_eq!(route_checkpoint(done(&events), SESSION), None);
    let events = response(&provider, StreamRequest { model: "org/different".to_owned(), ..request() }).await;
    assert!(matches!(events.last(), Some(Event::Done { message, .. }) if message.model == "org/different"));
    let events = response(&provider, request()).await;
    assert_eq!(route_checkpoint(done(&events), SESSION), Some(Some("deepinfra")), "a pinned reply cannot overwrite the learned route");
    assert_eq!(wire_models(&server), [MODEL, MODEL, MODEL, "org/different", "org/model:deepinfra"]);
}

#[tokio::test]
async fn huggingface_route_fails_over_inside_the_request_and_relearns() {
    let server = serve(vec![success("deepinfra"), busy().header("Retry-After", "0.05"), success("together"), success("together")]).await;
    let provider = provider(&server, 1, None);
    done(&response(&provider, request()).await);
    let start = std::time::Instant::now();
    let events = response(&provider, request()).await;
    assert!(matches!(events.first(), Some(Event::Retry { attempt: 2, max_attempts: 2, delay_ms: 50, message }) if message.contains("rerouting automatically")));
    assert!(start.elapsed() >= Duration::from_millis(50));
    assert_eq!(events.iter().filter(|event| matches!(event, Event::Retry { .. })).count(), 1);
    assert_eq!(events.iter().filter(|event| matches!(event, Event::Start { .. })).count(), 1);
    assert_eq!(route_checkpoint(done(&events), SESSION), Some(Some("together")));
    done(&response(&provider, request()).await);
    assert_eq!(wire_models(&server), [MODEL, "org/model:deepinfra", MODEL, "org/model:together"]);
    let requests = server.requests();
    let mut pinned = requests[1].json();
    pinned["model"] = serde_json::Value::from(MODEL);
    assert_eq!(pinned, requests[2].json(), "the retry only changes the wire model");
}

#[tokio::test]
async fn huggingface_route_explicit_wire_models_win_and_do_not_learn_or_fail_over() {
    let server = serve(vec![busy(), success("ignored"), success("other")]).await;
    let provider = provider(&server, 1, Some("learned"));
    let explicit = StreamRequest { wire_model: Some("org/model:fixed".into()), ..request() };
    let events = response(&provider, explicit).await;
    assert!(matches!(events.first(), Some(Event::Retry { message, .. }) if !message.contains("rerouting")));
    assert_eq!(route_checkpoint(done(&events), SESSION), None);
    assert_eq!(route_checkpoint(done(&response(&provider, request()).await), SESSION), Some(Some("learned")));
    assert_eq!(wire_models(&server), ["org/model:fixed", "org/model:fixed", "org/model:learned"]);
}

#[tokio::test]
async fn huggingface_route_midstream_errors_do_not_retry_or_learn() {
    let partial = || {
        MockResponse::sse(&[r#"{"choices":[{"delta":{"content":"half"}}]}"#, r#"{"error":{"code":"overloaded"}}"#]).header("x-inference-provider", "unexpected")
    };
    let server = serve(vec![partial(), success("learned"), partial(), success("ignored")]).await;
    let provider = provider(&server, 2, None);
    for expected in [None, Some("learned")] {
        let events = response(&provider, request()).await;
        let Some(Event::Error { error, .. }) = events.last() else { panic!("{events:?}") };
        assert_eq!(error.text(), "half");
        assert_eq!(route_checkpoint(error, SESSION), Some(expected));
        assert!(!events.iter().any(|event| matches!(event, Event::Retry { .. })));
        done(&response(&provider, request()).await);
    }
    assert_eq!(wire_models(&server), [MODEL, MODEL, "org/model:learned", "org/model:learned"]);
}

#[tokio::test]
async fn huggingface_route_invalid_headers_remain_only_diagnostics() {
    let server = serve(vec![
        success("fastest"),
        success("bad:route"),
        success("good").header("x-inference-provider", "duplicate"),
        success("valid-A_1.2"),
        success("valid-A_1.2"),
    ])
    .await;
    let provider = provider(&server, 1, None);
    for raw in [Some("fastest"), Some("bad:route"), None] {
        let events = response(&provider, request()).await;
        let message = done(&events);
        if raw.is_some() {
            assert_eq!(message.response_provider.as_deref(), raw);
        }
        assert_eq!(route_checkpoint(message, SESSION), Some(None));
    }
    done(&response(&provider, request()).await);
    done(&response(&provider, request()).await);
    assert_eq!(wire_models(&server), [MODEL, MODEL, MODEL, MODEL, "org/model:valid-A_1.2"]);
}

#[tokio::test]
async fn huggingface_route_permanent_errors_budget_and_long_retry_after_prevent_failover() {
    for (retries, failure) in [
        (2, MockResponse::new(401, "application/json", r#"{"error":{"message":"invalid credentials"}}"#)),
        (2, MockResponse::new(400, "application/json", r#"{"error":{"message":"bad tool schema"}}"#)),
        (2, MockResponse::new(429, "application/json", r#"{"error":{"code":"insufficient_quota"}}"#)),
        (2, MockResponse::new(503, "application/json", r#"{"error":{"code":"invalid_api_key","message":"invalid credentials"}}"#)),
        (2, busy().header("retry-after", "3600")),
        (0, busy()),
    ] {
        let server = serve(vec![failure.header("x-inference-provider", "error-header")]).await;
        let provider = provider(&server, retries, Some("learned"));
        let events = response(&provider, request()).await;
        let Some(Event::Error { error, .. }) = events.last() else { panic!("{events:?}") };
        assert_eq!(error.model, MODEL);
        assert_eq!(route_checkpoint(error, SESSION), Some(Some("learned")));
        assert!(!events.iter().any(|event| matches!(event, Event::Retry { .. })));
        assert_eq!(wire_models(&server), ["org/model:learned"]);
    }
}

#[tokio::test]
async fn huggingface_route_cancelled_during_retry_after_keeps_the_pin() {
    let server = serve(vec![busy().header("Retry-After", "30"), success("other")]).await;
    let provider = provider(&server, 1, Some("learned"));
    let signal = CancellationToken::new();
    let mut events = provider.stream(request(), signal.clone());
    assert!(matches!(events.next().await, Some(Event::Retry { delay_ms: 30_000, .. })));
    signal.cancel();
    let rest = tokio::time::timeout(Duration::from_secs(2), events.collect::<Vec<_>>()).await.unwrap();
    let Some(Event::Error { reason: crate::ErrorReason::Aborted, error }) = rest.last() else { panic!("{rest:?}") };
    assert_eq!(route_checkpoint(error, SESSION), Some(Some("learned")));
    assert_eq!(wire_models(&server), ["org/model:learned"]);
    done(&response(&provider, request()).await);
    assert_eq!(wire_models(&server), ["org/model:learned", "org/model:learned"]);
}

#[tokio::test]
async fn huggingface_route_failed_fallback_stays_automatic() {
    let server = serve(vec![busy(), busy().header("x-inference-provider", "ignore"), busy(), success("fresh")]).await;
    let provider = provider(&server, 2, Some("old"));
    let events = response(&provider, request()).await;
    let Some(Event::Error { error, .. }) = events.last() else { panic!("{events:?}") };
    assert_eq!(route_checkpoint(error, SESSION), Some(None), "persist that the failed pin was cleared");
    let reasons: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            Event::Retry { message, .. } => Some(message.contains("rerouting")),
            _ => None,
        })
        .collect();
    assert_eq!(reasons, [true, false]);
    done(&response(&provider, request()).await);
    assert_eq!(wire_models(&server), ["org/model:old", MODEL, MODEL, MODEL]);
}
