//! Anthropic's Messages API (API keys and Claude subscription OAuth).
//!
//! Thinking blocks keep their own signatures, redacted thinking is replayed, and prompt caching
//! uses the four breakpoints Anthropic allows: tools, system, this request's tail, and the
//! previous request's tail.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{Map, Value, json};

use crate::builder::{BlockMode, StreamBuilder};
use crate::convert::{NON_VISION_TOOL_IMAGE_PLACEHOLDER, portable_tool_call_id, text_and_images, user_text_and_images};
use crate::event::{AssistantMessageEvent as Event, DoneReason};
use crate::http::{self, insert_default_header};
use crate::message::{AssistantContent, AssistantMessage, ImageContent, Message, ThinkingContent, Usage};
use crate::provider::{CancellationToken, EventStream, ModelProvider, ProviderError, Reasoning, StreamRequest};
use crate::providers::HttpSettings;
use crate::providers::driver::{self, Call, Outcome, RequestFactory, StreamParser, Wire, WireEvent};

pub const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";
pub const ANTHROPIC_API: &str = "anthropic-messages";
const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Used when the request names no output limit.
pub const DEFAULT_MAX_TOKENS: u64 = 8192;
/// Room for the answer on top of a thinking budget.
const THINKING_ANSWER_TOKENS: u64 = 1024;
const CACHEABLE_BLOCKS: [&str; 3] = ["text", "image", "tool_result"];

/// How long Anthropic should keep cached prompt prefixes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CacheRetention {
    /// No cache breakpoints: the request is exactly an uncached one.
    None,
    /// The provider default (five minutes).
    #[default]
    Short,
    /// One hour.
    Long,
}

#[derive(Debug, Clone)]
pub struct AnthropicConfig {
    pub http: HttpSettings,
    /// Send `Authorization: Bearer` (OAuth) instead of `x-api-key`.
    pub bearer_auth: bool,
    /// A system block sent before Tau's own (Claude subscription identity).
    pub oauth_system_prompt: Option<String>,
    pub cache_retention: CacheRetention,
    /// Some Anthropic-protocol gateways reject `cache_control` inside tool objects.
    pub cache_control_on_tools: bool,
}

impl AnthropicConfig {
    pub fn new(http: HttpSettings) -> Self {
        Self { http, bearer_auth: false, oauth_system_prompt: None, cache_retention: CacheRetention::Short, cache_control_on_tools: true }
    }
}

#[derive(Debug)]
struct Inner {
    settings: Arc<HttpSettings>,
    config: AnthropicConfig,
    client: reqwest::Client,
}

/// The Anthropic Messages adapter.
#[derive(Debug, Clone)]
pub struct AnthropicProvider {
    inner: Arc<Inner>,
}

impl AnthropicProvider {
    pub fn new(config: AnthropicConfig) -> Result<Self, ProviderError> {
        let client = http::client(config.http.read_timeout)?;
        Ok(Self::with_client(config, client))
    }

    pub fn with_client(config: AnthropicConfig, client: reqwest::Client) -> Self {
        let settings = Arc::new(config.http.clone());
        Self { inner: Arc::new(Inner { settings, config, client }) }
    }
}

/// `…/v1/messages` for a base URL with or without the version segment.
fn messages_url(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.ends_with("/v1") { format!("{base}/messages") } else { format!("{base}/v1/messages") }
}

impl ModelProvider for AnthropicProvider {
    fn stream(&self, request: StreamRequest, signal: CancellationToken) -> EventStream {
        let inner = Arc::clone(&self.inner);
        let payload = messages_payload(&request, &inner.config);
        let factory_inner = Arc::clone(&inner);
        let factory: RequestFactory = Arc::new(move || {
            let inner = Arc::clone(&factory_inner);
            let payload = payload.clone();
            Box::pin(async move {
                let auth = inner.settings.resolve_auth().await?;
                let mut headers = http::header_map(&inner.settings.headers)?;
                headers.extend(http::header_map(&auth.headers)?);
                insert_default_header(&mut headers, "anthropic-version", ANTHROPIC_VERSION);
                if inner.config.bearer_auth {
                    insert_default_header(&mut headers, "authorization", &format!("Bearer {}", auth.api_key));
                } else {
                    insert_default_header(&mut headers, "x-api-key", &auth.api_key);
                }
                let url = messages_url(inner.settings.base_url_for(&auth));
                Ok(inner.client.post(url).headers(headers).json(&payload))
            })
        });
        let call = Call {
            settings: Arc::clone(&inner.settings),
            api: ANTHROPIC_API,
            model: request.model.clone(),
            mode: BlockMode::Sequential,
            wire: Wire::Sse,
            request: factory,
            parser: Box::new(AnthropicParser::default),
        };
        driver::run(call, signal)
    }
}

// ---------------------------------------------------------------------------
// Payload
// ---------------------------------------------------------------------------

fn cache_control(retention: CacheRetention) -> Option<Value> {
    match retention {
        CacheRetention::None => None,
        CacheRetention::Short => Some(json!({"type": "ephemeral"})),
        CacheRetention::Long => Some(json!({"type": "ephemeral", "ttl": "1h"})),
    }
}

/// The Messages request body.
pub fn messages_payload(request: &StreamRequest, config: &AnthropicConfig) -> Value {
    let cache = cache_control(config.cache_retention);
    let mut messages: Vec<Value> = request
        .messages
        .iter()
        .map(|message| anthropic_message(message, request.supports_images))
        // Dropping foreign reasoning can empty a turn; Anthropic rejects empty assistant turns.
        .filter(|message| message["role"] != "assistant" || message["content"].as_array().is_some_and(|c| !c.is_empty()))
        .collect();
    if let Some(cache) = &cache {
        apply_message_breakpoints(&mut messages, cache);
    }
    let mut max_tokens = request.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS);
    let mut payload = Map::new();
    payload.insert("model".into(), Value::from(request.wire_model()));
    payload.insert("stream".into(), Value::Bool(true));
    payload.insert("system".into(), system_field(&request.system, config.oauth_system_prompt.as_deref(), cache.as_ref()));
    payload.insert("messages".into(), Value::Array(messages));
    match &request.reasoning {
        Reasoning::Default => {}
        Reasoning::Off => {
            payload.insert("thinking".into(), json!({"type": "disabled"}));
        }
        Reasoning::Budget(budget) => {
            payload.insert("thinking".into(), json!({"type": "enabled", "budget_tokens": budget}));
            max_tokens = max_tokens.max(budget + THINKING_ANSWER_TOKENS);
        }
        Reasoning::Adaptive(effort) | Reasoning::Effort(effort) => {
            payload.insert("thinking".into(), json!({"type": "adaptive", "display": "summarized"}));
            payload.insert("output_config".into(), json!({"effort": effort.to_ascii_lowercase()}));
        }
    }
    payload.insert("max_tokens".into(), Value::from(max_tokens));
    if !request.tools.is_empty() {
        let last = request.tools.len() - 1;
        let tools = request
            .tools
            .iter()
            .enumerate()
            .map(|(index, tool)| {
                let mut spec = json!({"name": tool.name, "description": tool.description, "input_schema": tool.parameters});
                if index == last
                    && config.cache_control_on_tools
                    && let Some(cache) = &cache
                {
                    spec["cache_control"] = cache.clone();
                }
                spec
            })
            .collect();
        payload.insert("tools".into(), Value::Array(tools));
    }
    Value::Object(payload)
}

/// The system field. With caching on, only the final block carries the breakpoint: marking the
/// identity block too would spend a breakpoint on a prefix the next block already covers.
fn system_field(system: &str, oauth_prompt: Option<&str>, cache: Option<&Value>) -> Value {
    let mut blocks = Vec::new();
    if let Some(prompt) = oauth_prompt.filter(|prompt| !prompt.is_empty()) {
        blocks.push(json!({"type": "text", "text": prompt}));
    }
    if !system.is_empty() {
        blocks.push(json!({"type": "text", "text": system}));
    }
    match (cache, blocks.len()) {
        (_, 0) => Value::from(system),
        (None, 1) if oauth_prompt.is_none() => Value::from(system),
        (Some(cache), _) => {
            if let Some(last) = blocks.last_mut() {
                last["cache_control"] = cache.clone();
            }
            Value::Array(blocks)
        }
        (None, _) => Value::Array(blocks),
    }
}

/// Mark this request's tail and the previous request's tail.
///
/// Anthropic looks back at most 20 blocks from a breakpoint for a reusable prefix, and one turn
/// with N parallel tool calls adds 2N+2 blocks. A second breakpoint where the previous request
/// ended opens another lookback window, so wide tool turns still hit the cache.
fn apply_message_breakpoints(messages: &mut [Value], cache: &Value) {
    if messages.is_empty() {
        return;
    }
    let mut targets = vec![messages.len() - 1];
    if let Some(last_assistant) = messages.iter().rposition(|message| message["role"] == "assistant")
        && let Some(boundary) = messages[..last_assistant].iter().rposition(|message| message["role"] == "user")
        && boundary != messages.len() - 1
    {
        targets.push(boundary);
    }
    for index in targets {
        mark_breakpoint(&mut messages[index], cache);
    }
}

fn mark_breakpoint(message: &mut Value, cache: &Value) {
    if message["role"] != "user" {
        return;
    }
    if let Some(text) = message["content"].as_str() {
        if text.is_empty() {
            return;
        }
        message["content"] = json!([{"type": "text", "text": text, "cache_control": cache}]);
        return;
    }
    let Some(last) = message["content"].as_array_mut().and_then(|blocks| blocks.last_mut()) else { return };
    let kind = last["type"].as_str().unwrap_or_default();
    if !CACHEABLE_BLOCKS.contains(&kind) {
        return;
    }
    // A breakpoint on an empty tool result risks the same rejection as an empty text block.
    if kind == "tool_result" && last["content"].as_array().is_some_and(Vec::is_empty) {
        return;
    }
    last["cache_control"] = cache.clone();
}

fn image_block(image: &ImageContent) -> Value {
    json!({"type": "image", "source": {"type": "base64", "media_type": image.mime_type, "data": image.data}})
}

/// Text that is empty or only whitespace is left out of block lists: the API rejects it.
fn anthropic_message(message: &Message, supports_images: bool) -> Value {
    match message {
        Message::User(user) => {
            let (text, images) = user_text_and_images(&user.content, supports_images);
            if images.is_empty() {
                return json!({"role": "user", "content": text});
            }
            let mut content = Vec::new();
            if !text.trim().is_empty() {
                content.push(json!({"type": "text", "text": text}));
            }
            content.extend(images.into_iter().map(image_block));
            json!({"role": "user", "content": content})
        }
        Message::Assistant(assistant) => json!({"role": "assistant", "content": assistant_blocks(assistant)}),
        Message::ToolResult(result) => {
            let (text, images) = text_and_images(&result.content, supports_images, NON_VISION_TOOL_IMAGE_PLACEHOLDER);
            let mut content = Vec::new();
            if !text.trim().is_empty() {
                content.push(json!({"type": "text", "text": text}));
            }
            content.extend(images.into_iter().map(image_block));
            json!({"role": "user", "content": [{
                "type": "tool_result",
                "tool_use_id": portable_tool_call_id(&result.tool_call_id),
                "content": content,
                "is_error": result.is_error,
            }]})
        }
    }
}

fn assistant_blocks(message: &AssistantMessage) -> Vec<Value> {
    // Thinking signatures are provider-owned: another provider's signature would fail validation.
    let native = message.api == ANTHROPIC_API;
    let mut blocks = Vec::new();
    for block in &message.content {
        match block {
            AssistantContent::Text(text) if !text.text.trim().is_empty() => {
                blocks.push(json!({"type": "text", "text": text.text}));
            }
            AssistantContent::Text(_) => {}
            AssistantContent::Thinking(thinking) if native => {
                if thinking.redacted {
                    if let Some(data) = &thinking.thinking_signature {
                        blocks.push(json!({"type": "redacted_thinking", "data": data}));
                    }
                } else {
                    let mut item = json!({"type": "thinking", "thinking": thinking.thinking});
                    if let Some(signature) = &thinking.thinking_signature {
                        item["signature"] = Value::from(signature.as_str());
                    }
                    blocks.push(item);
                }
            }
            AssistantContent::Thinking(_) => {}
            AssistantContent::ToolCall(call) => blocks.push(json!({
                "type": "tool_use",
                "id": portable_tool_call_id(&call.id),
                "name": call.name,
                "input": call.arguments,
            })),
        }
    }
    blocks
}

// ---------------------------------------------------------------------------
// Stream
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    Text,
    Thinking,
    ToolUse,
    Other,
}

/// Parser for Messages API SSE events.
#[derive(Debug, Default)]
pub struct AnthropicParser {
    blocks: HashMap<u64, BlockKind>,
    stop_reason: Option<String>,
    usage: Usage,
}

fn number(object: &Value, key: &str) -> Option<u64> {
    object.get(key).and_then(Value::as_u64)
}

impl AnthropicParser {
    fn apply_usage(&mut self, raw: &Value, initial: bool) {
        if !raw.is_object() {
            return;
        }
        let usage = &mut self.usage;
        if initial {
            usage.cache_write_1h = raw.get("cache_creation").and_then(|c| number(c, "ephemeral_1h_input_tokens"));
        }
        // Anthropic's input_tokens already excludes cache reads and writes.
        if let Some(value) = number(raw, "input_tokens") {
            usage.input = value;
        }
        if let Some(value) = number(raw, "output_tokens") {
            usage.output = value;
        }
        if let Some(value) = number(raw, "cache_read_input_tokens") {
            usage.cache_read = value;
        }
        if let Some(value) = number(raw, "cache_creation_input_tokens") {
            usage.cache_write = value;
        }
        if let Some(value) = raw.get("output_tokens_details").and_then(|d| number(d, "thinking_tokens")) {
            usage.reasoning = Some(value);
        }
        usage.recompute_total();
    }
}

/// Anthropic stream error types worth retrying before any output.
fn retryable_error_type(kind: &str) -> bool {
    matches!(kind, "api_error" | "overloaded_error" | "rate_limit_error")
}

impl StreamParser for AnthropicParser {
    fn event(&mut self, event: WireEvent, builder: &mut StreamBuilder, out: &mut Vec<Event>) -> Outcome {
        let WireEvent::Sse(event) = event else { return Outcome::Continue };
        let data = event.data.trim();
        if data == "[DONE]" {
            return Outcome::Continue;
        }
        let Ok(chunk) = serde_json::from_str::<Value>(data) else {
            return Outcome::failed("Provider returned an invalid JSON chunk");
        };
        let index = number(&chunk, "index").unwrap_or(0);
        let key = index.to_string();
        match chunk["type"].as_str().unwrap_or_default() {
            "message_start" => {
                let message = &chunk["message"];
                builder.set_response_id(message["id"].as_str().map(str::to_owned));
                builder.set_response_model(message["model"].as_str().map(str::to_owned));
                self.apply_usage(&message["usage"], true);
            }
            "content_block_start" => {
                let block = &chunk["content_block"];
                let kind = match block["type"].as_str().unwrap_or_default() {
                    "text" => {
                        if let Some(text) = block["text"].as_str() {
                            builder.text_delta(text, out);
                        }
                        BlockKind::Text
                    }
                    "thinking" => {
                        if let Some(thinking) = block["thinking"].as_str() {
                            builder.thinking_delta(thinking, out);
                        }
                        BlockKind::Thinking
                    }
                    "redacted_thinking" => {
                        let data = block["data"].as_str().unwrap_or_default().to_owned();
                        builder.thinking_block(ThinkingContent { thinking: String::new(), thinking_signature: Some(data), redacted: true }, out);
                        BlockKind::Other
                    }
                    "tool_use" => {
                        builder.tool_call_start(&key, block["id"].as_str().unwrap_or_default(), block["name"].as_str().unwrap_or_default(), out);
                        BlockKind::ToolUse
                    }
                    _ => BlockKind::Other,
                };
                self.blocks.insert(index, kind);
            }
            "content_block_delta" => {
                let delta = &chunk["delta"];
                match delta["type"].as_str().unwrap_or_default() {
                    "text_delta" => builder.text_delta(delta["text"].as_str().unwrap_or_default(), out),
                    "thinking_delta" => builder.thinking_delta(delta["thinking"].as_str().unwrap_or_default(), out),
                    "signature_delta" => builder.append_thinking_signature(delta["signature"].as_str().unwrap_or_default()),
                    "input_json_delta" => builder.tool_call_delta(&key, delta["partial_json"].as_str().unwrap_or_default(), out),
                    _ => {}
                }
            }
            "content_block_stop" => match self.blocks.get(&index) {
                Some(BlockKind::ToolUse) => builder.tool_call_end(&key, None, out),
                Some(BlockKind::Text | BlockKind::Thinking) => builder.end_open_blocks(out),
                _ => {}
            },
            "message_delta" => {
                if let Some(reason) = chunk["delta"]["stop_reason"].as_str().filter(|r| !r.is_empty()) {
                    self.stop_reason = Some(reason.to_owned());
                }
                self.apply_usage(&chunk["usage"], false);
            }
            "message_stop" => {
                let reason = match self.stop_reason.as_deref() {
                    Some("max_tokens" | "model_context_window_exceeded") => DoneReason::Length,
                    Some("tool_use") => DoneReason::ToolUse,
                    // Reporting a normal stop would hide that the model declined.
                    Some("refusal") => return Outcome::failed("The model declined to continue this response (refusal)"),
                    _ => DoneReason::Stop,
                };
                return Outcome::Complete { reason, usage: self.usage };
            }
            "error" => {
                let kind = chunk["error"]["type"].as_str().unwrap_or_default().to_owned();
                let message = chunk["error"]["message"].as_str().filter(|m| !m.is_empty()).unwrap_or("Provider returned an error").to_owned();
                return Outcome::Failed {
                    retryable: retryable_error_type(&kind.to_ascii_lowercase()),
                    message,
                    details: chunk.as_object().cloned().map(|mut details| {
                        details.insert("errorType".into(), Value::from(kind));
                        details
                    }),
                };
            }
            _ => {}
        }
        Outcome::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{ContentBlock, JsonObject, TextContent, ToolCall, ToolResultMessage, UserMessage};
    use crate::provider::ToolSpec;
    use crate::sse::SseEvent;

    fn config() -> AnthropicConfig {
        AnthropicConfig::new(HttpSettings::new("anthropic", "Anthropic", DEFAULT_ANTHROPIC_BASE_URL, "k"))
    }

    fn parse(chunks: &[Value]) -> (StreamBuilder, Outcome) {
        let mut parser = AnthropicParser::default();
        let mut builder = StreamBuilder::new(ANTHROPIC_API, "anthropic", "claude", BlockMode::Sequential);
        let mut out = Vec::new();
        let mut last = Outcome::Continue;
        for chunk in chunks {
            last = parser.event(WireEvent::Sse(SseEvent { event: None, data: chunk.to_string() }), &mut builder, &mut out);
        }
        (builder, last)
    }

    #[test]
    fn stream_keeps_per_block_signatures_redacted_thinking_and_usage() {
        let (builder, outcome) = parse(&[
            json!({"type": "message_start", "message": {"id": "msg_1", "model": "claude-x", "usage": {"input_tokens": 10, "cache_read_input_tokens": 90, "cache_creation_input_tokens": 5, "cache_creation": {"ephemeral_1h_input_tokens": 5}, "output_tokens": 1}}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "First."}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "SIG-A"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "redacted_thinking", "data": "OPAQUE"}}),
            json!({"type": "content_block_stop", "index": 1}),
            json!({"type": "content_block_start", "index": 2, "content_block": {"type": "thinking", "thinking": ""}}),
            json!({"type": "content_block_delta", "index": 2, "delta": {"type": "thinking_delta", "thinking": "Second."}}),
            json!({"type": "content_block_delta", "index": 2, "delta": {"type": "signature_delta", "signature": "SIG-B"}}),
            json!({"type": "content_block_stop", "index": 2}),
            json!({"type": "content_block_start", "index": 3, "content_block": {"type": "tool_use", "id": "toolu_1", "name": "read"}}),
            json!({"type": "content_block_delta", "index": 3, "delta": {"type": "input_json_delta", "partial_json": "{\"path\":"}}),
            json!({"type": "content_block_delta", "index": 3, "delta": {"type": "input_json_delta", "partial_json": "\"a\"}"}}),
            json!({"type": "content_block_stop", "index": 3}),
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 42}}),
            json!({"type": "message_stop"}),
        ]);
        let Outcome::Complete { reason, usage } = outcome else { panic!("{outcome:?}") };
        assert_eq!(reason, DoneReason::ToolUse);
        assert_eq!((usage.input, usage.output, usage.cache_read, usage.cache_write, usage.cache_write_1h), (10, 42, 90, 5, Some(5)));
        assert_eq!(usage.total_tokens, 147);
        let mut out = Vec::new();
        builder.finish(reason, usage, &mut out);
        let Some(Event::Done { message, .. }) = out.last() else { panic!() };
        let thinking: Vec<_> = message
            .content
            .iter()
            .filter_map(|block| match block {
                AssistantContent::Thinking(t) => Some((t.thinking.as_str(), t.thinking_signature.as_deref(), t.redacted)),
                _ => None,
            })
            .collect();
        assert_eq!(thinking, [("First.", Some("SIG-A"), false), ("", Some("OPAQUE"), true), ("Second.", Some("SIG-B"), false)]);
        assert_eq!(message.tool_calls().next().unwrap().arguments["path"], "a");
        assert_eq!(message.response_id.as_deref(), Some("msg_1"));
    }

    #[test]
    fn stream_errors_and_early_end() {
        let (_, outcome) = parse(&[json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}})]);
        assert!(matches!(outcome, Outcome::Failed { retryable: true, ref message, .. } if message == "Overloaded"));
        let (_, outcome) = parse(&[json!({"type": "error", "error": {"type": "authentication_error", "message": "bad key"}})]);
        assert!(matches!(outcome, Outcome::Failed { retryable: false, .. }));
        let mut parser = AnthropicParser::default();
        let mut builder = StreamBuilder::new(ANTHROPIC_API, "a", "m", BlockMode::Sequential);
        assert!(matches!(parser.end(&mut builder, &mut Vec::new()), Outcome::Failed { retryable: true, .. }));
        let (_, outcome) = parse(&[json!({"type": "message_delta", "delta": {"stop_reason": "refusal"}}), json!({"type": "message_stop"})]);
        assert!(matches!(outcome, Outcome::Failed { retryable: false, ref message, .. } if message.contains("refusal")), "{outcome:?}");
        let (_, outcome) = parse(&[json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}}), json!({"type": "message_stop"})]);
        assert!(matches!(outcome, Outcome::Complete { reason: DoneReason::Stop, .. }), "{outcome:?}");
    }

    #[test]
    fn blank_text_blocks_are_left_out() {
        let mut assistant = AssistantMessage::new(ANTHROPIC_API, "anthropic", "claude");
        assistant.content.push(TextContent::new("\n\n").into());
        assistant.content.push(ToolCall::new("toolu_1", "bash", JsonObject::new()).into());
        let result = ToolResultMessage::new("toolu_1", "bash", vec![ContentBlock::text(" \n")], false);
        let payload = messages_payload(&request(vec![UserMessage::new("go").into(), assistant.into(), result.into()]), &config());
        let assistant = payload["messages"][1]["content"].as_array().unwrap();
        assert_eq!(assistant.len(), 1, "{assistant:#?}");
        assert_eq!(assistant[0]["type"], "tool_use");
        assert_eq!(payload["messages"][2]["content"][0]["content"], json!([]));
    }

    fn request(messages: Vec<Message>) -> StreamRequest {
        StreamRequest {
            model: "claude-x".into(),
            system: "sys".into(),
            messages,
            tools: vec![
                ToolSpec { name: "read".into(), description: "r".into(), parameters: JsonObject::new() },
                ToolSpec { name: "bash".into(), description: "b".into(), parameters: JsonObject::new() },
            ],
            ..Default::default()
        }
    }

    #[test]
    fn payload_places_cache_breakpoints_and_filters_foreign_thinking() {
        let mut foreign = AssistantMessage::new("openai-responses", "openai", "gpt");
        foreign.content.push(ThinkingContent::new("foreign").into());
        let mut native = AssistantMessage::new(ANTHROPIC_API, "anthropic", "claude");
        native.content.push(ThinkingContent { thinking: "mine".into(), thinking_signature: Some("S".into()), redacted: false }.into());
        native.content.push(ThinkingContent { thinking: String::new(), thinking_signature: Some("R".into()), redacted: true }.into());
        native.content.push(TextContent::new("calling").into());
        native.content.push(ToolCall::new("call|1", "read", JsonObject::new()).into());
        let result = ToolResultMessage::new("call|1", "read", vec![ContentBlock::text("data")], false);
        let payload = messages_payload(
            &request(vec![UserMessage::new("first").into(), foreign.into(), UserMessage::new("second").into(), native.into(), result.into()]),
            &config(),
        );
        let messages = payload["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 4, "foreign reasoning-only turn is dropped");
        assert_eq!(messages[1]["content"][0]["cache_control"]["type"], "ephemeral", "previous request tail");
        let native = &messages[2]["content"];
        assert_eq!(native[0], json!({"type": "thinking", "thinking": "mine", "signature": "S"}));
        assert_eq!(native[1], json!({"type": "redacted_thinking", "data": "R"}));
        let tool_use_id = native[3]["id"].as_str().unwrap();
        let tool_result = &messages[3]["content"][0];
        assert_eq!(tool_result["tool_use_id"], tool_use_id);
        assert_eq!(tool_result["cache_control"]["type"], "ephemeral", "this request tail");
        assert_eq!(payload["system"][0]["cache_control"]["type"], "ephemeral");
        assert!(payload["tools"][0].get("cache_control").is_none());
        assert_eq!(payload["tools"][1]["cache_control"]["type"], "ephemeral");
        assert_eq!(payload["max_tokens"], DEFAULT_MAX_TOKENS);
    }

    #[test]
    fn thinking_modes_and_cache_retention() {
        let budget = StreamRequest { reasoning: Reasoning::Budget(16_000), max_tokens: Some(4000), ..request(vec![UserMessage::new("q").into()]) };
        let payload = messages_payload(&budget, &config());
        assert_eq!(payload["thinking"], json!({"type": "enabled", "budget_tokens": 16000}));
        assert_eq!(payload["max_tokens"], 17024);
        let adaptive = StreamRequest { reasoning: Reasoning::Adaptive("max".into()), ..budget.clone() };
        let payload = messages_payload(&adaptive, &config());
        assert_eq!(payload["thinking"]["type"], "adaptive");
        assert_eq!(payload["output_config"]["effort"], "max");
        let off = StreamRequest { reasoning: Reasoning::Off, ..budget };
        assert_eq!(messages_payload(&off, &config())["thinking"]["type"], "disabled");

        let uncached = AnthropicConfig { cache_retention: CacheRetention::None, ..config() };
        let payload = messages_payload(&request(vec![UserMessage::new("q").into()]), &uncached);
        assert_eq!(payload["system"], "sys");
        assert!(payload.to_string().find("cache_control").is_none());
        let long = AnthropicConfig { cache_retention: CacheRetention::Long, oauth_system_prompt: Some("You are Claude Code.".into()), ..config() };
        let payload = messages_payload(&request(vec![UserMessage::new("q").into()]), &long);
        assert!(payload["system"][0].get("cache_control").is_none());
        assert_eq!(payload["system"][1]["cache_control"]["ttl"], "1h");
    }

    #[test]
    fn urls_with_and_without_version_segment() {
        assert_eq!(messages_url("https://api.anthropic.com"), "https://api.anthropic.com/v1/messages");
        assert_eq!(messages_url("https://gw.example/v1/"), "https://gw.example/v1/messages");
    }
}
