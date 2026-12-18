//! The Anthropic, Google, Mistral and Codex adapters over real HTTP against a local mock
//! server: where each sends its request, how it says who it is, and what comes back.

#![allow(clippy::unwrap_used)]

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{MockResponse, MockServer, serve};
use futures_util::StreamExt;
use tau_ai::providers::anthropic::{AnthropicConfig, AnthropicProvider};
use tau_ai::providers::codex::{ACCOUNT_ID_HEADER, CodexConfig, CodexProvider, DEFAULT_CODEX_CLIENT_VERSION};
use tau_ai::providers::google::GoogleProvider;
use tau_ai::providers::mistral::MistralProvider;
use tau_ai::providers::{HttpSettings, RuntimeAuth};
use tau_ai::{AssistantMessage, AssistantMessageEvent, CancellationToken, DoneReason, ModelProvider, RetryPolicy, StreamRequest, UserMessage};

fn settings(name: &str, display_name: &str, url: &str, key: &str) -> HttpSettings {
    let mut http = HttpSettings::new(name, display_name, url, key);
    http.retry = RetryPolicy { max_retries: 1, max_delay: Duration::from_millis(10) };
    http
}

fn request(model: &str) -> StreamRequest {
    StreamRequest { model: model.into(), system: "be brief".into(), messages: vec![UserMessage::new("hi").into()], ..Default::default() }
}

async fn run(provider: &dyn ModelProvider, request: StreamRequest) -> Vec<AssistantMessageEvent> {
    provider.stream(request, CancellationToken::new()).collect().await
}

/// The message of a stream that ended well, and why it ended.
fn done(events: &[AssistantMessageEvent]) -> (&AssistantMessage, DoneReason) {
    let Some(AssistantMessageEvent::Done { reason, message }) = events.last() else { panic!("{:?}", events.last()) };
    (message, *reason)
}

/// What a stream that failed said.
fn failure(events: &[AssistantMessageEvent]) -> &str {
    let Some(AssistantMessageEvent::Error { error, .. }) = events.last() else { panic!("{:?}", events.last()) };
    error.error_message.as_deref().unwrap()
}

/// The call to `read` with the path `a` that every answer below ends with.
fn assert_reads_a(message: &AssistantMessage) {
    let call = message.tool_calls().next().unwrap();
    assert_eq!((call.name.as_str(), call.arguments["path"].as_str()), ("read", Some("a")));
}

// ----- Anthropic -----

fn anthropic(server: &MockServer, bearer: bool) -> AnthropicProvider {
    let mut config = AnthropicConfig::new(settings("anthropic", "Anthropic", &server.url, "key-for-anthropic-test"));
    config.bearer_auth = bearer;
    AnthropicProvider::new(config).unwrap()
}

fn anthropic_answer() -> MockResponse {
    MockResponse::sse(&[
        r#"{"type":"message_start","message":{"id":"msg_1","model":"claude-test","usage":{"input_tokens":7,"output_tokens":1}}}"#,
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hel"}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"lo"}}"#,
        r#"{"type":"content_block_stop","index":0}"#,
        r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"read"}}"#,
        r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"a\"}"}}"#,
        r#"{"type":"content_block_stop","index":1}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}"#,
        r#"{"type":"message_stop"}"#,
    ])
}

#[tokio::test]
async fn anthropic_sends_its_key_and_version_and_reads_the_blocks_back() {
    let server = serve(vec![anthropic_answer()]).await;
    let events = run(&anthropic(&server, false), request("claude-test")).await;
    let (message, reason) = done(&events);
    assert_eq!(reason, DoneReason::ToolUse);
    assert_eq!(message.text(), "Hello");
    assert_reads_a(message);
    assert_eq!(message.tool_calls().next().unwrap().id, "toolu_1");
    assert_eq!((message.usage.input, message.usage.output), (7, 5));
    assert_eq!(message.response_id.as_deref(), Some("msg_1"));

    let sent = &server.requests()[0];
    assert_eq!((sent.method.as_str(), sent.path.as_str()), ("POST", "/v1/messages"));
    assert_eq!(sent.header("x-api-key"), Some("key-for-anthropic-test"));
    assert_eq!(sent.header("anthropic-version"), Some("2023-06-01"));
    assert!(sent.header("authorization").is_none());
    let body = sent.json();
    assert_eq!((body["model"].as_str(), body["stream"].as_bool()), (Some("claude-test"), Some(true)));
    assert!(body["system"].to_string().contains("be brief"), "{}", body["system"]);
    assert_eq!(body["messages"][0]["role"], "user");
}

#[tokio::test]
async fn anthropic_sends_a_login_token_as_a_bearer_token() {
    let server = serve(vec![anthropic_answer()]).await;
    let events = run(&anthropic(&server, true), request("claude-test")).await;
    assert_eq!(done(&events).0.text(), "Hello");
    let sent = &server.requests()[0];
    assert_eq!(sent.header("authorization"), Some("Bearer key-for-anthropic-test"));
    assert!(sent.header("x-api-key").is_none());
}

#[tokio::test]
async fn anthropic_tries_again_when_the_service_is_overloaded_and_reports_a_refused_key() {
    let overloaded = MockResponse::sse(&[r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#]);
    let server = serve(vec![overloaded, anthropic_answer()]).await;
    let events = run(&anthropic(&server, false), request("claude-test")).await;
    assert!(events.iter().any(|event| matches!(event, AssistantMessageEvent::Retry { message, .. } if message.contains("Overloaded"))), "{events:?}");
    assert_eq!(done(&events).0.text(), "Hello");
    assert_eq!(server.requests().len(), 2);

    let refused = r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#;
    let server = serve(vec![MockResponse::new(401, "application/json", refused)]).await;
    let events = run(&anthropic(&server, false), request("claude-test")).await;
    assert_eq!(failure(&events), "Anthropic request failed with status 401 for model claude-test: invalid x-api-key");
    assert_eq!(server.requests().len(), 1, "a refused key is not tried again");
}

// ----- Google -----

fn google(url: &str) -> GoogleProvider {
    GoogleProvider::new(settings("google", "Google", url, "g-key-test")).unwrap()
}

#[tokio::test]
async fn google_sends_its_key_in_a_header_and_never_in_the_address() {
    let answer = MockResponse::sse(&[
        r#"{"candidates":[{"content":{"parts":[{"text":"Hel"}]}}]}"#,
        r#"{"candidates":[{"content":{"parts":[{"text":"lo"},{"functionCall":{"name":"read","args":{"path":"a"}}}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":7,"candidatesTokenCount":5,"totalTokenCount":12}}"#,
    ]);
    let server = serve(vec![answer]).await;
    let events = run(&google(&server.url), request("gemini-test")).await;
    let (message, reason) = done(&events);
    assert_eq!(reason, DoneReason::ToolUse);
    assert_eq!(message.text(), "Hello");
    assert_reads_a(message);
    assert_eq!((message.usage.input, message.usage.output, message.usage.total_tokens), (7, 5, 12));

    let sent = &server.requests()[0];
    assert_eq!((sent.method.as_str(), sent.path.as_str()), ("POST", "/models/gemini-test:streamGenerateContent?alt=sse"));
    assert_eq!(sent.header("x-goog-api-key"), Some("g-key-test"));
    assert!(sent.header("authorization").is_none());
    let body = sent.json();
    assert_eq!(body["contents"][0]["parts"][0]["text"], "hi");
    assert_eq!(body["systemInstruction"]["parts"][0]["text"], "be brief");
}

#[tokio::test]
async fn google_failures_say_what_went_wrong_without_the_key() {
    let refused = r#"{"error":{"code":400,"message":"API key not valid. Please pass a valid API key.","status":"INVALID_ARGUMENT"}}"#;
    let server = serve(vec![MockResponse::new(400, "application/json", refused)]).await;
    let events = run(&google(&server.url), request("gemini-test")).await;
    assert_eq!(failure(&events), "Google request failed with status 400 for model gemini-test: API key not valid. Please pass a valid API key.");

    // A server that cannot be reached: whatever the message says, the key is not in it.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let events = run(&google(&closed), request("gemini-test")).await;
    let message = failure(&events);
    assert!(!message.is_empty() && !message.contains("g-key-test"), "{message}");
}

// ----- Mistral -----

fn mistral(server: &MockServer) -> MistralProvider {
    MistralProvider::new(settings("mistral", "Mistral", &server.url, "m-key-test")).unwrap()
}

#[tokio::test]
async fn mistral_reads_thinking_text_and_a_tool_call_from_its_content_chunks() {
    let answer = MockResponse::sse(&[
        r#"{"choices":[{"delta":{"content":[{"type":"thinking","thinking":[{"type":"text","text":"Hm."}]}]}}]}"#,
        r#"{"choices":[{"delta":{"content":"Answer"}}]}"#,
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"read","arguments":"{\"path\":\"a\"}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":5,"completion_tokens":2}}"#,
        "[DONE]",
    ]);
    let server = serve(vec![answer]).await;
    let events = run(&mistral(&server), request("mistral-test")).await;
    let (message, reason) = done(&events);
    assert_eq!(reason, DoneReason::ToolUse);
    assert_eq!((message.thinking_text().as_str(), message.text().as_str()), ("Hm.", "Answer"));
    assert_reads_a(message);
    assert_eq!((message.usage.input, message.usage.output), (5, 2));

    let sent = &server.requests()[0];
    assert_eq!((sent.method.as_str(), sent.path.as_str()), ("POST", "/v1/chat/completions"));
    assert_eq!(sent.header("authorization"), Some("Bearer m-key-test"));
    let body = sent.json();
    assert_eq!((body["model"].as_str(), body["stream"].as_bool()), (Some("mistral-test"), Some(true)));
    assert_eq!(body["messages"][0], serde_json::json!({"role": "system", "content": "be brief"}));
    assert_eq!(body["messages"][1]["content"], "hi");
}

#[tokio::test]
async fn mistral_reports_what_the_service_said_about_a_refused_request() {
    let refused = r#"{"object":"error","message":"Invalid model: mistral-test","type":"invalid_model","code":"1500"}"#;
    let server = serve(vec![MockResponse::new(422, "application/json", refused)]).await;
    let events = run(&mistral(&server), request("mistral-test")).await;
    assert_eq!(failure(&events), "Mistral request failed with status 422 for model mistral-test: Invalid model: mistral-test");
    assert_eq!(server.requests().len(), 1);
}

// ----- Codex -----

/// A Codex provider whose login gives a token and, when there is one, the account's id.
fn codex(server: &MockServer, account: Option<&'static str>) -> CodexProvider {
    let mut http = settings("openai-codex", "OpenAI Codex", &server.url, "");
    http.credential_resolver = Some(Arc::new(move || {
        let headers = account.iter().map(|id| (ACCOUNT_ID_HEADER.to_owned(), (*id).to_owned())).collect();
        Box::pin(async move { Ok(RuntimeAuth { api_key: "access-token".to_owned(), base_url: None, headers }) })
    }));
    CodexProvider::new(CodexConfig::new(http)).unwrap()
}

#[tokio::test]
async fn codex_says_which_account_and_which_session_a_request_belongs_to() {
    let answer =
        MockResponse::sse(&[r#"{"type":"response.output_text.delta","delta":"ok"}"#, r#"{"type":"response.completed","response":{"status":"completed"}}"#]);
    let server = serve(vec![answer]).await;
    let request = StreamRequest { session_id: Some("session-1".into()), ..request("gpt-test") };
    let events = run(&codex(&server, Some("acct_1")), request).await;
    assert_eq!(done(&events).0.text(), "ok");

    let sent = &server.requests()[0];
    assert_eq!((sent.method.as_str(), sent.path.as_str()), ("POST", "/codex/responses"));
    assert_eq!(sent.header("authorization"), Some("Bearer access-token"));
    assert_eq!(sent.header(ACCOUNT_ID_HEADER), Some("acct_1"));
    assert_eq!(sent.header("originator"), Some("tau"));
    assert_eq!(sent.header("openai-beta"), Some("responses=experimental"));
    assert_eq!(sent.header("accept"), Some("text/event-stream"));
    assert_eq!(sent.header("session-id"), Some("session-1"));
    assert!(sent.header("user-agent").unwrap().starts_with("tau/"));
    let body = sent.json();
    assert_eq!((body["model"].as_str(), body["store"].as_bool()), (Some("gpt-test"), Some(false)));
    assert_eq!((body["instructions"].as_str(), body["prompt_cache_key"].as_str()), (Some("be brief"), Some("session-1")));
}

#[tokio::test]
async fn codex_sends_nothing_without_an_account() {
    let server = serve(Vec::new()).await;
    let events = run(&codex(&server, None), request("gpt-test")).await;
    assert!(failure(&events).contains("no ChatGPT account id"), "{}", failure(&events));
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn codex_reports_a_refused_request_and_a_failure_inside_the_stream_and_tries_again_after_a_passing_one() {
    // Refused before anything is streamed: what the service said, and no second try.
    let refused = r#"{"error":{"message":"The model `gpt-test` does not exist or you do not have access to it.","type":"invalid_request_error","code":"model_not_found"}}"#;
    let server = serve(vec![MockResponse::new(400, "application/json", refused)]).await;
    let events = run(&codex(&server, Some("acct_1")), request("gpt-test")).await;
    assert_eq!(
        failure(&events),
        "OpenAI Codex request failed with status 400 for model gpt-test: The model `gpt-test` does not exist or you do not have access to it."
    );
    assert_eq!(server.requests().len(), 1);

    // Accepted, and failed while it streamed.
    let failed = MockResponse::sse(&[
        r#"{"type":"response.output_text.delta","delta":"Let me"}"#,
        r#"{"type":"response.failed","response":{"error":{"code":"invalid_prompt","message":"The prompt was flagged."}}}"#,
    ]);
    let server = serve(vec![failed]).await;
    let events = run(&codex(&server, Some("acct_1")), request("gpt-test")).await;
    assert!(failure(&events).contains("The prompt was flagged."), "{}", failure(&events));
    assert_eq!(server.requests().len(), 1, "what failed after it had begun is not sent again");

    // A failure that passes is tried again, with the same login.
    let answer =
        MockResponse::sse(&[r#"{"type":"response.output_text.delta","delta":"ok"}"#, r#"{"type":"response.completed","response":{"status":"completed"}}"#]);
    let server = serve(vec![MockResponse::new(503, "text/plain", "upstream connect error"), answer]).await;
    let events = run(&codex(&server, Some("acct_1")), request("gpt-test")).await;
    assert_eq!(done(&events).0.text(), "ok");
    assert!(events.iter().any(|event| matches!(event, AssistantMessageEvent::Retry { .. })), "the retry is an event");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].header(ACCOUNT_ID_HEADER), Some("acct_1"));
}

/// A body that never ends a line is the server's choice, and the decoder used to hold it for as
/// long as the server kept sending. Past the bound the stream is refused -- and refused without
/// being asked for again, because the same request gets the same bytes.
#[tokio::test]
async fn a_stream_that_never_ends_a_line_is_refused_and_not_asked_for_again() {
    let body = vec![b'x'; tau_ai::sse::MAX_LINE_BYTES + 1];
    let server = serve(vec![MockResponse::new(200, "text/event-stream", body)]).await;
    let events = run(&anthropic(&server, false), request("claude")).await;
    assert!(failure(&events).contains("without an end"), "{}", failure(&events));
    assert_eq!(server.requests().len(), 1, "a malformed stream is not a reason to ask again");
}

#[tokio::test]
async fn codex_asks_the_service_once_which_models_the_account_has_and_how_large_they_are() {
    let models = r#"{"models":[
        {"slug":"gpt-a","visibility":"list","context_window":272000,"effective_context_window_percent":95},
        {"slug":"gpt-hidden","visibility":"hide"}
    ]}"#;
    let server = serve(vec![MockResponse::new(200, "application/json", models)]).await;
    let provider = codex(&server, Some("acct_1"));
    let limits = provider.discover_model_limits("gpt-a").await.unwrap().unwrap();
    assert_eq!((limits.context_window, limits.effective_context_window()), (272_000, 258_400));
    assert!(provider.discover_model_limits("gpt-other").await.unwrap().is_none());
    let catalog = provider.discover_models().await.unwrap().unwrap();
    assert_eq!(catalog.models.iter().map(|model| model.id.as_str()).collect::<Vec<_>>(), ["gpt-a"]);
    assert_eq!(provider.account_id().await.as_deref(), Some("acct_1"));

    let requests = server.requests();
    assert_eq!(requests.len(), 1, "the answer is kept");
    let sent = &requests[0];
    assert_eq!((sent.method.as_str(), sent.path.as_str()), ("GET", format!("/codex/models?client_version={DEFAULT_CODEX_CLIENT_VERSION}").as_str()));
    assert_eq!(sent.header("authorization"), Some("Bearer access-token"));
    assert_eq!(sent.header(ACCOUNT_ID_HEADER), Some("acct_1"));
    assert_eq!(sent.header("accept"), Some("application/json"));
}
