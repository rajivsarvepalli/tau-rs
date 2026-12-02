//! The Bedrock adapter over real HTTP against a local mock server: what is sent (the path, the
//! signed headers) and how event-stream frames, in-stream exceptions and error statuses come
//! back.

#![allow(clippy::unwrap_used)]

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{MockResponse, serve};
use futures_util::StreamExt;
use serde_json::{Value, json};
use tau_ai::eventstream::encode_frame;
use tau_ai::providers::HttpSettings;
use tau_ai::providers::aws::{AwsCredentials, AwsCredentialsProvider, CredentialSource};
use tau_ai::providers::bedrock::{BedrockAuth, BedrockConfig, BedrockProvider};
use tau_ai::{AssistantMessageEvent, CancellationToken, DoneReason, ModelProvider, RetryPolicy, StreamRequest, UserMessage};

const MODEL: &str = "us.anthropic.claude-test-v1:0";

fn provider(url: &str, auth: BedrockAuth) -> BedrockProvider {
    let mut http = HttpSettings::new("bedrock", "Amazon Bedrock", url, "");
    http.retry = RetryPolicy { max_retries: 1, max_delay: Duration::from_millis(10) };
    BedrockProvider::new(BedrockConfig { http, region: "us-east-1".into(), auth, cache_points: false }).unwrap()
}

fn signed() -> BedrockAuth {
    let credentials = AwsCredentials {
        access_key_id: "AKIDEXAMPLE".into(),
        secret_access_key: "not-a-real-secret".into(),
        session_token: Some("TOKEN".into()),
        expires_at: None,
    };
    BedrockAuth::SigV4(Arc::new(AwsCredentialsProvider::new(CredentialSource::Fixed(credentials))))
}

fn request() -> StreamRequest {
    StreamRequest { model: MODEL.into(), system: "be brief".into(), messages: vec![UserMessage::new("hi").into()], ..Default::default() }
}

fn event(kind: &str, payload: Value) -> Vec<u8> {
    encode_frame(&[(":event-type", kind), (":content-type", "application/json"), (":message-type", "event")], payload.to_string().as_bytes())
}

/// A 200 response whose body is the frames, cut into pieces that ignore frame boundaries.
fn frames(frames: &[Vec<u8>]) -> MockResponse {
    let mut response = MockResponse::new(200, "application/vnd.amazon.eventstream", Vec::new());
    response.chunks = frames.concat().chunks(23).map(|piece| (Duration::ZERO, piece.to_vec())).collect();
    response
}

/// Text, then a tool call, as the service streams them.
fn answer() -> MockResponse {
    frames(&[
        event("messageStart", json!({"role": "assistant"})),
        event("contentBlockDelta", json!({"contentBlockIndex": 0, "delta": {"text": "Hel"}})),
        event("contentBlockDelta", json!({"contentBlockIndex": 0, "delta": {"text": "lo"}})),
        event("contentBlockStop", json!({"contentBlockIndex": 0})),
        event("contentBlockStart", json!({"contentBlockIndex": 1, "start": {"toolUse": {"toolUseId": "tooluse_1", "name": "read"}}})),
        event("contentBlockDelta", json!({"contentBlockIndex": 1, "delta": {"toolUse": {"input": ""}}})),
        event("contentBlockDelta", json!({"contentBlockIndex": 1, "delta": {"toolUse": {"input": "{\"path\":\"a\"}"}}})),
        event("contentBlockStop", json!({"contentBlockIndex": 1})),
        event("messageStop", json!({"stopReason": "tool_use"})),
        event("metadata", json!({"usage": {"inputTokens": 7, "outputTokens": 5, "totalTokens": 12}, "metrics": {"latencyMs": 3}})),
    ])
}

#[tokio::test]
async fn a_signed_request_gets_frames_back_as_events() {
    let server = serve(vec![answer()]).await;
    let events: Vec<_> = provider(&server.url, signed()).stream(request(), CancellationToken::new()).collect().await;
    let Some(AssistantMessageEvent::Done { reason, message }) = events.last() else { panic!("{:?}", events.last()) };
    assert_eq!(*reason, DoneReason::ToolUse);
    assert_eq!(message.text(), "Hello");
    let call = message.tool_calls().next().unwrap();
    assert_eq!((call.id.as_str(), call.name.as_str(), call.arguments["path"].as_str()), ("tooluse_1", "read", Some("a")));
    assert_eq!((message.usage.input, message.usage.output, message.usage.total_tokens), (7, 5, 12));

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let sent = &requests[0];
    assert_eq!((sent.method.as_str(), sent.path.as_str()), ("POST", "/model/us.anthropic.claude-test-v1%3A0/converse-stream"));
    assert_eq!(sent.header("content-type"), Some("application/json"));
    assert_eq!(sent.header("accept"), Some("application/vnd.amazon.eventstream"));
    assert_eq!(sent.header("x-amz-security-token"), Some("TOKEN"));
    let date = sent.header("x-amz-date").unwrap();
    assert_eq!((date.len(), &date[8..9], &date[15..]), (16, "T", "Z"), "{date}");
    let authorization = sent.header("authorization").unwrap();
    let scope = format!("AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/{}/us-east-1/bedrock/aws4_request, ", &date[..8]);
    assert!(authorization.starts_with(&scope), "{authorization}");
    assert!(authorization.contains("SignedHeaders=accept;content-type;host;x-amz-date;x-amz-security-token, Signature="), "{authorization}");
    assert_eq!(sent.json()["messages"][0]["content"][0]["text"], "hi");
    assert_eq!(sent.json()["system"][0]["text"], "be brief");
}

#[tokio::test]
async fn a_throttling_exception_before_any_output_is_retried() {
    let exception = [(":exception-type", "throttlingException"), (":content-type", "application/json"), (":message-type", "exception")];
    let throttled = frames(&[encode_frame(&exception, br#"{"message":"Too many requests"}"#)]);
    let server = serve(vec![throttled, answer()]).await;
    let events: Vec<_> = provider(&server.url, signed()).stream(request(), CancellationToken::new()).collect().await;
    assert!(events.iter().any(|event| matches!(event, AssistantMessageEvent::Retry { message, .. } if message.contains("throttlingException"))), "{events:?}");
    let Some(AssistantMessageEvent::Done { message, .. }) = events.last() else { panic!("{:?}", events.last()) };
    assert_eq!(message.text(), "Hello");
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn an_error_status_reports_what_the_service_said() {
    let server = serve(vec![MockResponse::new(403, "application/json", r#"{"message":"The security token included in the request is expired"}"#)]).await;
    let events: Vec<_> = provider(&server.url, signed()).stream(request(), CancellationToken::new()).collect().await;
    let Some(AssistantMessageEvent::Error { error, .. }) = events.last() else { panic!("{:?}", events.last()) };
    assert_eq!(
        error.error_message.as_deref(),
        Some("Amazon Bedrock request failed with status 403 for model us.anthropic.claude-test-v1:0: The security token included in the request is expired")
    );
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn an_api_key_is_sent_as_a_bearer_token_and_nothing_is_signed() {
    let server = serve(vec![answer()]).await;
    let events: Vec<_> = provider(&server.url, BedrockAuth::ApiKey("bedrock-key".into())).stream(request(), CancellationToken::new()).collect().await;
    assert!(matches!(events.last(), Some(AssistantMessageEvent::Done { .. })), "{:?}", events.last());
    let sent = &server.requests()[0];
    assert_eq!(sent.header("authorization"), Some("Bearer bedrock-key"));
    assert!(sent.header("x-amz-date").is_none() && sent.header("x-amz-security-token").is_none());
}
