//! Amazon Bedrock through the Converse Stream API: one wire format for Claude, Nova, Llama,
//! Mistral, DeepSeek and the other models Bedrock serves.
//!
//! Requests are signed with SigV4 from the standard AWS credential sources, or sent with a
//! Bedrock API key (`AWS_BEARER_TOKEN_BEDROCK`). Responses arrive as AWS event-stream frames.

use std::sync::Arc;
use std::time::SystemTime;

use serde_json::{Map, Value, json};

use crate::builder::{BlockMode, StreamBuilder};
use crate::convert::{NON_VISION_TOOL_IMAGE_PLACEHOLDER, portable_tool_call_id, text_and_images, user_text_and_images};
use crate::event::{AssistantMessageEvent as Event, DoneReason};
use crate::http;
use crate::message::{AssistantContent, AssistantMessage, ImageContent, Message, ThinkingContent, Usage};
use crate::provider::{CancellationToken, EventStream, ModelProvider, ProviderError, Reasoning, StreamRequest, ToolSpec};
use crate::providers::HttpSettings;
use crate::providers::aws::{AwsCredentialsProvider, SigningScope, sign, uri_encode};
use crate::providers::driver::{self, Call, Outcome, RequestFactory, StreamParser, Wire, WireEvent};

pub const BEDROCK_API: &str = "bedrock-converse";
const SIGNING_SERVICE: &str = "bedrock";
const THINKING_ANSWER_TOKENS: u64 = 1024;
const DEFAULT_MAX_TOKENS: u64 = 8192;

/// The default runtime endpoint of a region.
pub fn default_endpoint(region: &str) -> String {
    format!("https://bedrock-runtime.{region}.amazonaws.com")
}

/// How requests are authorized.
#[derive(Debug, Clone)]
pub enum BedrockAuth {
    SigV4(Arc<AwsCredentialsProvider>),
    /// A Bedrock API key, sent as a bearer token.
    ApiKey(String),
}

#[derive(Debug, Clone)]
pub struct BedrockConfig {
    /// `base_url` is the runtime endpoint, normally [`default_endpoint`].
    pub http: HttpSettings,
    pub region: String,
    pub auth: BedrockAuth,
    /// Add prompt-cache points (supported by Claude and Nova models).
    pub cache_points: bool,
}

#[derive(Debug)]
struct Inner {
    settings: Arc<HttpSettings>,
    config: BedrockConfig,
    client: reqwest::Client,
}

/// The Bedrock Converse adapter.
#[derive(Debug, Clone)]
pub struct BedrockProvider {
    inner: Arc<Inner>,
}

impl BedrockProvider {
    pub fn new(config: BedrockConfig) -> Result<Self, ProviderError> {
        let client = http::client(config.http.read_timeout)?;
        Ok(Self::with_client(config, client))
    }

    pub fn with_client(config: BedrockConfig, client: reqwest::Client) -> Self {
        let settings = Arc::new(config.http.clone());
        Self { inner: Arc::new(Inner { settings, config, client }) }
    }
}

impl ModelProvider for BedrockProvider {
    fn stream(&self, request: StreamRequest, signal: CancellationToken) -> EventStream {
        let inner = Arc::clone(&self.inner);
        let body = serde_json::to_vec(&converse_payload(&request, inner.config.cache_points)).unwrap_or_default();
        let url = format!("{}/model/{}/converse-stream", inner.settings.base_url, uri_encode(request.wire_model()));
        let factory_inner = Arc::clone(&inner);
        let factory: RequestFactory = Arc::new(move || {
            let inner = Arc::clone(&factory_inner);
            let body = body.clone();
            let url = url.clone();
            Box::pin(async move {
                let parsed = reqwest::Url::parse(&url).map_err(|error| ProviderError::Config(format!("invalid Bedrock endpoint {url}: {error}")))?;
                let mut headers = http::header_map(&inner.settings.headers)?;
                let content_headers = [("content-type", "application/json"), ("accept", "application/vnd.amazon.eventstream")];
                for (name, value) in content_headers {
                    http::insert_default_header(&mut headers, name, value);
                }
                match &inner.config.auth {
                    BedrockAuth::ApiKey(key) => {
                        http::insert_default_header(&mut headers, "authorization", &format!("Bearer {key}"));
                    }
                    BedrockAuth::SigV4(provider) => {
                        let credentials = provider.credentials().await?;
                        let scope = SigningScope { service: SIGNING_SERVICE, region: &inner.config.region, time: SystemTime::now() };
                        for (name, value) in sign("POST", &parsed, &content_headers, &body, &credentials, scope) {
                            headers.insert(
                                reqwest::header::HeaderName::from_bytes(name.as_bytes())
                                    .map_err(|_| ProviderError::Config(format!("invalid signed header {name}")))?,
                                reqwest::header::HeaderValue::from_str(&value)
                                    .map_err(|_| ProviderError::Config(format!("invalid value for signed header {name}")))?,
                            );
                        }
                    }
                }
                Ok(inner.client.post(parsed).headers(headers).body(body))
            })
        });
        let call = Call {
            settings: Arc::clone(&inner.settings),
            api: BEDROCK_API,
            model: request.model.clone(),
            mode: BlockMode::Sequential,
            wire: Wire::EventStream,
            request: factory,
            parser: Box::new(BedrockParser::default),
        };
        driver::run(call, signal)
    }
}

// ---------------------------------------------------------------------------
// Payload
// ---------------------------------------------------------------------------

fn image_format(mime_type: &str) -> &str {
    match mime_type {
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "jpeg",
    }
}

fn image_block(image: &ImageContent) -> Value {
    json!({"image": {"format": image_format(&image.mime_type), "source": {"bytes": image.data}}})
}

fn is_claude(model: &str) -> bool {
    model.contains("anthropic.claude") || model.contains("claude-")
}

/// The Converse request body.
pub fn converse_payload(request: &StreamRequest, cache_points: bool) -> Value {
    let cache_point = json!({"cachePoint": {"type": "default"}});
    let mut messages = converse_messages(&request.messages, request.supports_images);
    if cache_points {
        add_message_cache_points(&mut messages, &cache_point);
    }
    let mut payload = Map::new();
    payload.insert("messages".into(), Value::Array(messages));
    if !request.system.is_empty() {
        let mut system = vec![json!({"text": request.system})];
        if cache_points {
            system.push(cache_point.clone());
        }
        payload.insert("system".into(), Value::Array(system));
    }
    let model = request.wire_model();
    let mut max_tokens = request.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS);
    let mut additional = Map::new();
    match &request.reasoning {
        Reasoning::Budget(budget) if is_claude(model) => {
            additional.insert("thinking".into(), json!({"type": "enabled", "budget_tokens": budget}));
            max_tokens = max_tokens.max(budget + THINKING_ANSWER_TOKENS);
        }
        Reasoning::Adaptive(effort) | Reasoning::Effort(effort) if is_claude(model) => {
            additional.insert("thinking".into(), json!({"type": "adaptive"}));
            additional.insert("output_config".into(), json!({"effort": effort.to_ascii_lowercase()}));
        }
        Reasoning::Effort(effort) | Reasoning::Adaptive(effort) if model.contains("amazon.nova") => {
            additional.insert("reasoningConfig".into(), json!({"type": "enabled", "maxReasoningEffort": effort.to_ascii_lowercase()}));
        }
        _ => {}
    }
    payload.insert("inferenceConfig".into(), json!({"maxTokens": max_tokens}));
    if !additional.is_empty() {
        payload.insert("additionalModelRequestFields".into(), Value::Object(additional));
    }
    if !request.tools.is_empty() {
        let mut tools: Vec<Value> = request.tools.iter().map(tool_spec).collect();
        if cache_points {
            tools.push(cache_point);
        }
        payload.insert("toolConfig".into(), json!({"tools": tools}));
    }
    Value::Object(payload)
}

fn tool_spec(tool: &ToolSpec) -> Value {
    let mut spec = Map::new();
    spec.insert("name".into(), Value::from(tool.name.as_str()));
    // The service rejects an empty description and accepts a missing one.
    if !tool.description.trim().is_empty() {
        spec.insert("description".into(), Value::from(tool.description.as_str()));
    }
    spec.insert("inputSchema".into(), json!({"json": tool.parameters}));
    json!({"toolSpec": spec})
}

/// Tau messages as Converse messages. Converse requires roles to alternate, so consecutive
/// messages of one role (tool results followed by a prompt) merge into one message. Text that is
/// empty or only whitespace is left out: Claude rejects such a block.
pub fn converse_messages(messages: &[Message], supports_images: bool) -> Vec<Value> {
    let mut merged: Vec<(&'static str, Vec<Value>)> = Vec::new();
    for message in messages {
        let (role, blocks) = match message {
            Message::User(user) => {
                let (text, images) = user_text_and_images(&user.content, supports_images);
                let mut blocks = Vec::new();
                if !text.trim().is_empty() {
                    blocks.push(json!({"text": text}));
                }
                blocks.extend(images.into_iter().map(image_block));
                ("user", blocks)
            }
            Message::Assistant(assistant) => ("assistant", assistant_blocks(assistant)),
            Message::ToolResult(result) => {
                let (text, images) = text_and_images(&result.content, supports_images, NON_VISION_TOOL_IMAGE_PLACEHOLDER);
                let mut content = Vec::new();
                let blank = text.trim().is_empty();
                if !blank || images.is_empty() {
                    content.push(json!({"text": if blank { "(no tool output)".to_owned() } else { text }}));
                }
                content.extend(images.into_iter().map(image_block));
                let mut block = json!({"toolUseId": portable_tool_call_id(&result.tool_call_id), "content": content});
                if result.is_error {
                    block["status"] = Value::from("error");
                }
                ("user", vec![json!({"toolResult": block})])
            }
        };
        if blocks.is_empty() {
            continue;
        }
        match merged.last_mut() {
            Some((last_role, last_blocks)) if *last_role == role => last_blocks.extend(blocks),
            _ => merged.push((role, blocks)),
        }
    }
    merged.into_iter().map(|(role, content)| json!({"role": role, "content": content})).collect()
}

fn assistant_blocks(message: &AssistantMessage) -> Vec<Value> {
    // Reasoning signatures only validate on the provider that produced them.
    let native = message.api == BEDROCK_API;
    let mut blocks = Vec::new();
    for block in &message.content {
        match block {
            AssistantContent::Text(text) if !text.text.trim().is_empty() => blocks.push(json!({"text": text.text})),
            AssistantContent::Thinking(thinking) if native => {
                if thinking.redacted {
                    if let Some(data) = &thinking.thinking_signature {
                        blocks.push(json!({"reasoningContent": {"redactedContent": data}}));
                    }
                } else if let Some(signature) = &thinking.thinking_signature {
                    blocks.push(json!({"reasoningContent": {"reasoningText": {"text": thinking.thinking, "signature": signature}}}));
                }
            }
            AssistantContent::ToolCall(call) => blocks.push(json!({"toolUse": {
                "toolUseId": portable_tool_call_id(&call.id),
                "name": call.name,
                "input": call.arguments,
            }})),
            _ => {}
        }
    }
    blocks
}

/// Cache points after this request's last user message and where the previous request ended.
fn add_message_cache_points(messages: &mut [Value], cache_point: &Value) {
    let Some(last_user) = messages.iter().rposition(|message| message["role"] == "user") else { return };
    let mut targets = vec![last_user];
    if let Some(last_assistant) = messages[..last_user].iter().rposition(|message| message["role"] == "assistant")
        && let Some(previous) = messages[..last_assistant].iter().rposition(|message| message["role"] == "user")
    {
        targets.push(previous);
    }
    for index in targets {
        if let Some(content) = messages[index]["content"].as_array_mut() {
            content.push(cache_point.clone());
        }
    }
}

// ---------------------------------------------------------------------------
// Stream
// ---------------------------------------------------------------------------

/// Parser for Converse Stream event-stream frames.
#[derive(Debug, Default)]
pub struct BedrockParser {
    tool_blocks: std::collections::HashSet<u64>,
    stop_reason: Option<String>,
    usage: Usage,
}

impl BedrockParser {
    fn complete(&self) -> Outcome {
        let reason = match self.stop_reason.as_deref() {
            Some("max_tokens" | "model_context_window_exceeded") => DoneReason::Length,
            Some("tool_use") => DoneReason::ToolUse,
            // The service gave up on the answer. Reporting a normal stop would hide that.
            Some(reason @ ("guardrail_intervened" | "content_filtered" | "malformed_model_output" | "malformed_tool_use")) => {
                return Outcome::Failed {
                    message: format!("Bedrock ended the response early: {}", reason.replace('_', " ")),
                    details: None,
                    retryable: reason.starts_with("malformed"),
                };
            }
            _ => DoneReason::Stop,
        };
        Outcome::Complete { reason, usage: self.usage }
    }
}

/// Bedrock exceptions worth retrying before any output.
fn retryable_exception(kind: &str) -> bool {
    matches!(kind, "throttlingException" | "internalServerException" | "serviceUnavailableException" | "modelStreamErrorException" | "modelNotReadyException")
}

impl StreamParser for BedrockParser {
    fn event(&mut self, event: WireEvent, builder: &mut StreamBuilder, out: &mut Vec<Event>) -> Outcome {
        let WireEvent::Frame(frame) = event else { return Outcome::Continue };
        let payload: Value = serde_json::from_slice(&frame.payload).unwrap_or(Value::Null);
        if matches!(frame.header(":message-type"), Some("exception" | "error")) {
            let kind = frame.header(":exception-type").or_else(|| frame.header(":error-code")).unwrap_or("error").to_owned();
            let message = payload.get("message").or_else(|| payload.get("Message")).and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| kind.clone());
            let mut details = Map::new();
            details.insert("exceptionType".into(), Value::from(kind.as_str()));
            return Outcome::Failed { retryable: retryable_exception(&kind), message: format!("{kind}: {message}"), details: Some(details) };
        }
        let index = payload.get("contentBlockIndex").and_then(Value::as_u64).unwrap_or(0);
        let key = index.to_string();
        match frame.header(":event-type").unwrap_or_default() {
            "contentBlockStart" => {
                if let Some(tool) = payload["start"].get("toolUse") {
                    builder.tool_call_start(&key, tool["toolUseId"].as_str().unwrap_or_default(), tool["name"].as_str().unwrap_or_default(), out);
                    self.tool_blocks.insert(index);
                }
            }
            "contentBlockDelta" => {
                let delta = &payload["delta"];
                if let Some(text) = delta.get("text").and_then(Value::as_str) {
                    builder.text_delta(text, out);
                } else if let Some(tool) = delta.get("toolUse") {
                    builder.tool_call_delta(&key, tool["input"].as_str().unwrap_or_default(), out);
                } else if let Some(reasoning) = delta.get("reasoningContent") {
                    if let Some(text) = reasoning.get("text").and_then(Value::as_str) {
                        builder.thinking_delta(text, out);
                    }
                    if let Some(signature) = reasoning.get("signature").and_then(Value::as_str) {
                        builder.append_thinking_signature(signature);
                    }
                    if let Some(data) = reasoning.get("redactedContent").and_then(Value::as_str) {
                        builder.thinking_block(ThinkingContent { thinking: String::new(), thinking_signature: Some(data.to_owned()), redacted: true }, out);
                    }
                }
            }
            "contentBlockStop" => {
                if self.tool_blocks.contains(&index) {
                    builder.tool_call_end(&key, None, out);
                } else {
                    builder.end_open_blocks(out);
                }
            }
            "messageStop" => {
                self.stop_reason = payload["stopReason"].as_str().map(str::to_owned);
            }
            "metadata" => {
                let usage = &payload["usage"];
                let number = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
                self.usage = Usage {
                    input: number("inputTokens"),
                    output: number("outputTokens"),
                    cache_read: number("cacheReadInputTokens"),
                    cache_write: number("cacheWriteInputTokens"),
                    total_tokens: number("totalTokens"),
                    ..Usage::default()
                };
                if self.usage.total_tokens == 0 {
                    self.usage.recompute_total();
                }
                if self.stop_reason.is_some() {
                    return self.complete();
                }
            }
            _ => {}
        }
        Outcome::Continue
    }

    fn end(&mut self, _builder: &mut StreamBuilder, _out: &mut Vec<Event>) -> Outcome {
        if self.stop_reason.is_some() { self.complete() } else { Outcome::ended_early() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eventstream::{FrameDecoder, encode_frame};
    use crate::message::{ContentBlock, JsonObject, TextContent, ToolCall, ToolResultMessage, UserMessage};

    fn frame(event_type: &str, payload: Value) -> WireEvent {
        let bytes =
            encode_frame(&[(":event-type", event_type), (":message-type", "event"), (":content-type", "application/json")], payload.to_string().as_bytes());
        WireEvent::Frame(FrameDecoder::new().feed(&bytes).unwrap().remove(0))
    }

    #[test]
    fn stream_frames_build_reasoning_text_and_tool_calls() {
        let mut parser = BedrockParser::default();
        let mut builder = StreamBuilder::new(BEDROCK_API, "bedrock", "claude", BlockMode::Sequential);
        let mut out = Vec::new();
        let events = [
            frame("messageStart", json!({"role": "assistant"})),
            frame("contentBlockDelta", json!({"contentBlockIndex": 0, "delta": {"reasoningContent": {"text": "Think."}}})),
            frame("contentBlockDelta", json!({"contentBlockIndex": 0, "delta": {"reasoningContent": {"signature": "SIG"}}})),
            frame("contentBlockStop", json!({"contentBlockIndex": 0})),
            frame("contentBlockDelta", json!({"contentBlockIndex": 1, "delta": {"text": "Listing."}})),
            frame("contentBlockStop", json!({"contentBlockIndex": 1})),
            frame("contentBlockStart", json!({"contentBlockIndex": 2, "start": {"toolUse": {"toolUseId": "tooluse_1", "name": "bash"}}})),
            frame("contentBlockDelta", json!({"contentBlockIndex": 2, "delta": {"toolUse": {"input": "{\"command\":"}}})),
            frame("contentBlockDelta", json!({"contentBlockIndex": 2, "delta": {"toolUse": {"input": "\"ls\"}"}}})),
            frame("contentBlockStop", json!({"contentBlockIndex": 2})),
            frame("messageStop", json!({"stopReason": "tool_use"})),
            frame(
                "metadata",
                json!({"usage": {"inputTokens": 12, "outputTokens": 30, "totalTokens": 142, "cacheReadInputTokens": 100}, "metrics": {"latencyMs": 900}}),
            ),
        ];
        let mut outcome = Outcome::Continue;
        for event in events {
            outcome = parser.event(event, &mut builder, &mut out);
        }
        let Outcome::Complete { reason, usage } = outcome else { panic!("{outcome:?}") };
        assert_eq!((usage.input, usage.output, usage.cache_read, usage.total_tokens), (12, 30, 100, 142));
        builder.finish(reason, usage, &mut out);
        let Some(Event::Done { reason, message }) = out.last() else { panic!() };
        assert_eq!(*reason, DoneReason::ToolUse);
        let AssistantContent::Thinking(thinking) = &message.content[0] else { panic!() };
        assert_eq!((thinking.thinking.as_str(), thinking.thinking_signature.as_deref()), ("Think.", Some("SIG")));
        assert_eq!(message.text(), "Listing.");
        let call = message.tool_calls().next().unwrap();
        assert_eq!((call.id.as_str(), call.arguments["command"].as_str()), ("tooluse_1", Some("ls")));
    }

    #[test]
    fn exceptions_fail_and_throttling_is_retryable() {
        let bytes = encode_frame(&[(":message-type", "exception"), (":exception-type", "throttlingException")], br#"{"message":"Too many requests"}"#);
        let event = WireEvent::Frame(FrameDecoder::new().feed(&bytes).unwrap().remove(0));
        let mut builder = StreamBuilder::new(BEDROCK_API, "b", "m", BlockMode::Sequential);
        let outcome = BedrockParser::default().event(event, &mut builder, &mut Vec::new());
        let Outcome::Failed { message, retryable, .. } = outcome else { panic!() };
        assert_eq!(message, "throttlingException: Too many requests");
        assert!(retryable);
        assert!(matches!(BedrockParser::default().end(&mut builder, &mut Vec::new()), Outcome::Failed { retryable: true, .. }));
    }

    #[test]
    fn payload_merges_roles_replays_native_reasoning_and_adds_cache_points() {
        let mut assistant = AssistantMessage::new(BEDROCK_API, "bedrock", "claude");
        assistant.content.push(ThinkingContent { thinking: "t".into(), thinking_signature: Some("S".into()), redacted: false }.into());
        assistant.content.push(TextContent::new("calling").into());
        assistant.content.push(ToolCall::new("call|1", "read", JsonObject::new()).into());
        let mut foreign = AssistantMessage::new("openai-responses", "openai", "gpt");
        foreign.content.push(ThinkingContent::new("x").into());
        let request = StreamRequest {
            model: "us.anthropic.claude-sonnet-4-5-v1:0".into(),
            system: "sys".into(),
            messages: vec![
                UserMessage::new("go").into(),
                foreign.into(),
                assistant.into(),
                ToolResultMessage::new("call|1", "read", vec![ContentBlock::text("data")], true).into(),
                UserMessage::new("then?").into(),
            ],
            tools: vec![ToolSpec { name: "read".into(), description: "r".into(), parameters: JsonObject::new() }],
            reasoning: Reasoning::Budget(4096),
            max_tokens: Some(2000),
            ..Default::default()
        };
        let payload = converse_payload(&request, true);
        let messages = payload["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3, "{messages:#?}");
        assert_eq!(messages[1]["content"][0]["reasoningContent"]["reasoningText"]["signature"], "S");
        let call_id = messages[1]["content"][2]["toolUse"]["toolUseId"].as_str().unwrap();
        let user = messages[2]["content"].as_array().unwrap();
        assert_eq!(user[0]["toolResult"]["toolUseId"], call_id);
        assert_eq!(user[0]["toolResult"]["status"], "error");
        assert_eq!(user[1]["text"], "then?");
        assert!(user[2].get("cachePoint").is_some());
        assert!(messages[0]["content"][1].get("cachePoint").is_some());
        assert!(payload["system"][1].get("cachePoint").is_some());
        assert_eq!(payload["additionalModelRequestFields"]["thinking"]["budget_tokens"], 4096);
        assert_eq!(payload["inferenceConfig"]["maxTokens"], 5120);
        assert!(payload["toolConfig"]["tools"][1].get("cachePoint").is_some());
        assert!(!converse_payload(&request, false).to_string().contains("cachePoint"));
    }

    #[test]
    fn blank_text_and_empty_descriptions_are_left_out() {
        let mut assistant = AssistantMessage::new(BEDROCK_API, "bedrock", "claude");
        assistant.content.push(TextContent::new("\n\n").into());
        assistant.content.push(ToolCall::new("call_1", "bash", JsonObject::new()).into());
        let request = StreamRequest {
            model: "us.anthropic.claude-sonnet-4-5-v1:0".into(),
            messages: vec![
                UserMessage::new("go").into(),
                assistant.into(),
                ToolResultMessage::new("call_1", "bash", vec![ContentBlock::text(" \n")], false).into(),
            ],
            tools: vec![ToolSpec { name: "bash".into(), description: String::new(), parameters: JsonObject::new() }],
            ..Default::default()
        };
        let payload = converse_payload(&request, false);
        let assistant = payload["messages"][1]["content"].as_array().unwrap();
        assert_eq!(assistant.len(), 1, "{assistant:#?}");
        assert!(assistant[0].get("toolUse").is_some());
        assert_eq!(payload["messages"][2]["content"][0]["toolResult"]["content"][0]["text"], "(no tool output)");
        let spec = payload["toolConfig"]["tools"][0]["toolSpec"].as_object().unwrap();
        assert!(!spec.contains_key("description"), "{spec:?}");
        assert_eq!(spec["name"], "bash");
    }

    #[test]
    fn a_response_the_service_cut_short_is_an_error() {
        let mut builder = StreamBuilder::new(BEDROCK_API, "bedrock", "claude", BlockMode::Sequential);
        for (reason, retryable) in [("content_filtered", false), ("guardrail_intervened", false), ("malformed_tool_use", true)] {
            let mut parser = BedrockParser::default();
            let stop = parser.event(frame("messageStop", json!({"stopReason": reason})), &mut builder, &mut Vec::new());
            assert!(matches!(stop, Outcome::Continue));
            let outcome =
                parser.event(frame("metadata", json!({"usage": {"inputTokens": 1, "outputTokens": 1, "totalTokens": 2}})), &mut builder, &mut Vec::new());
            let Outcome::Failed { message, retryable: retry, .. } = outcome else { panic!("{reason}: {outcome:?}") };
            assert_eq!(message, format!("Bedrock ended the response early: {}", reason.replace('_', " ")));
            assert_eq!(retry, retryable, "{reason}");
        }
        let mut parser = BedrockParser::default();
        parser.event(frame("messageStop", json!({"stopReason": "end_turn"})), &mut builder, &mut Vec::new());
        assert!(matches!(parser.end(&mut builder, &mut Vec::new()), Outcome::Complete { reason: DoneReason::Stop, .. }));
    }

    #[test]
    fn model_ids_are_encoded_in_the_path() {
        assert_eq!(uri_encode("us.anthropic.claude-x-v1:0"), "us.anthropic.claude-x-v1%3A0");
        assert_eq!(default_endpoint("eu-west-1"), "https://bedrock-runtime.eu-west-1.amazonaws.com");
    }
}
