//! The OpenAI Responses API, shared by the OpenAI adapter and the ChatGPT Codex adapter.
//!
//! Responses streams typed items (reasoning, messages, function calls) instead of chat deltas.
//! Each reasoning item becomes its own thinking block whose signature is the item's JSON, so
//! encrypted reasoning can be replayed on the next request even though nothing is stored.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use crate::builder::StreamBuilder;
use crate::convert::{NON_VISION_TOOL_IMAGE_PLACEHOLDER, image_data_url, portable_tool_call_id, text_and_images, user_text_and_images};
use crate::event::{AssistantMessageEvent as Event, DoneReason};
use crate::message::{AssistantContent, ImageContent, JsonObject, Message, ThinkingContent, Usage};
use crate::provider::{Reasoning, StreamRequest, ToolSpec};
use crate::providers::driver::{Outcome, StreamParser, WireEvent, is_transient_stream_error};

/// The two Responses dialects Tau speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponsesFlavor {
    /// The public API (OpenAI and compatible gateways).
    OpenAi,
    /// The ChatGPT subscription backend used by Codex.
    Codex,
}

/// Instructions sent when a Codex request has no system prompt (the field is required).
const CODEX_DEFAULT_INSTRUCTIONS: &str = "You are a helpful assistant.";

fn input_image(image: &ImageContent) -> Value {
    json!({"type": "input_image", "detail": "auto", "image_url": image_data_url(image)})
}

/// Split a Codex tool-call id `call_id|item_id`.
pub fn split_codex_tool_call_id(id: &str) -> (&str, Option<&str>) {
    match id.split_once('|') {
        Some((call, item)) if !item.is_empty() => (call, Some(item)),
        Some((call, _)) => (call, None),
        None => (id, None),
    }
}

fn effort_value(reasoning: &Reasoning) -> Option<String> {
    match reasoning {
        Reasoning::Effort(effort) | Reasoning::Adaptive(effort) => Some(effort.trim().to_ascii_lowercase()),
        Reasoning::Budget(_) => Some("high".to_owned()),
        Reasoning::Off => Some("none".to_owned()),
        Reasoning::Default => None,
    }
}

/// The request body.
pub fn payload(request: &StreamRequest, flavor: ResponsesFlavor, cache_key: Option<&str>) -> Value {
    let mut payload = Map::new();
    payload.insert("model".into(), Value::from(request.wire_model()));
    payload.insert("stream".into(), Value::Bool(true));
    // Stateless: the whole transcript is sent each turn. `store: false` also keeps the path
    // usable for zero-data-retention organizations, which reject stored responses.
    payload.insert("store".into(), Value::Bool(false));
    let instructions = match flavor {
        ResponsesFlavor::Codex if request.system.is_empty() => CODEX_DEFAULT_INSTRUCTIONS,
        _ => request.system.as_str(),
    };
    payload.insert("instructions".into(), Value::from(instructions));
    payload.insert("input".into(), Value::Array(input_items(&request.messages, request.supports_images, flavor)));
    if let Some(key) = cache_key {
        payload.insert("prompt_cache_key".into(), Value::from(key));
    }
    if flavor == ResponsesFlavor::OpenAi
        && let Some(max_tokens) = request.max_tokens
    {
        payload.insert("max_output_tokens".into(), Value::from(max_tokens));
    }
    let effort = effort_value(&request.reasoning);
    let reasoning_on = effort.as_deref().is_some_and(|effort| effort != "none");
    if let Some(effort) = effort {
        // `summary: auto` streams reasoning summaries, so thinking is visible as it happens.
        payload.insert("reasoning".into(), json!({"effort": effort, "summary": "auto"}));
    }
    if flavor == ResponsesFlavor::Codex || reasoning_on {
        // Encrypted reasoning comes back in each reasoning item and is replayed next turn.
        payload.insert("include".into(), json!(["reasoning.encrypted_content"]));
    }
    if flavor == ResponsesFlavor::Codex {
        payload.insert("text".into(), json!({"verbosity": "low"}));
        payload.insert("tool_choice".into(), Value::from("auto"));
        payload.insert("parallel_tool_calls".into(), Value::Bool(true));
    }
    if !request.tools.is_empty() {
        let tools = request.tools.iter().map(|tool| tool_spec(tool, flavor)).collect();
        payload.insert("tools".into(), Value::Array(tools));
    }
    Value::Object(payload)
}

fn tool_spec(tool: &ToolSpec, flavor: ResponsesFlavor) -> Value {
    let mut spec = json!({
        "type": "function",
        "name": tool.name,
        "description": tool.description,
        "parameters": tool.parameters,
    });
    if flavor == ResponsesFlavor::Codex {
        spec["strict"] = Value::Null;
    }
    spec
}

/// Tau messages as Responses input items.
pub fn input_items(messages: &[Message], supports_images: bool, flavor: ResponsesFlavor) -> Vec<Value> {
    let mut items = Vec::new();
    let mut message_index = 0usize;
    for message in messages {
        match message {
            Message::User(user) => {
                let (text, images) = user_text_and_images(&user.content, supports_images);
                if images.is_empty() && flavor == ResponsesFlavor::OpenAi {
                    items.push(json!({"role": "user", "content": text}));
                } else {
                    let mut content = Vec::new();
                    if !text.is_empty() {
                        content.push(json!({"type": "input_text", "text": text}));
                    }
                    content.extend(images.into_iter().map(input_image));
                    items.push(json!({"role": "user", "content": content}));
                }
            }
            Message::Assistant(assistant) => {
                for block in &assistant.content {
                    match block {
                        AssistantContent::Thinking(thinking) => {
                            if let Some(item) = reasoning_item(thinking) {
                                items.push(item);
                            }
                        }
                        AssistantContent::Text(text) if !text.text.is_empty() => match flavor {
                            ResponsesFlavor::OpenAi => {
                                items.push(json!({"role": "assistant", "content": text.text}));
                            }
                            ResponsesFlavor::Codex => {
                                let id = text.text_signature.clone().unwrap_or_else(|| format!("msg_{message_index}"));
                                message_index += 1;
                                items.push(json!({
                                    "type": "message",
                                    "role": "assistant",
                                    "content": [{"type": "output_text", "text": text.text, "annotations": []}],
                                    "status": "completed",
                                    "id": id,
                                }));
                            }
                        },
                        AssistantContent::Text(_) => {}
                        AssistantContent::ToolCall(call) => {
                            let arguments = serde_json::to_string(&call.arguments).unwrap_or_else(|_| "{}".into());
                            let mut item = json!({"type": "function_call", "name": call.name, "arguments": arguments});
                            match flavor {
                                ResponsesFlavor::OpenAi => {
                                    item["call_id"] = Value::from(portable_tool_call_id(&call.id).into_owned());
                                }
                                ResponsesFlavor::Codex => {
                                    let (call_id, item_id) = split_codex_tool_call_id(&call.id);
                                    item["call_id"] = Value::from(call_id);
                                    if let Some(item_id) = item_id {
                                        item["id"] = Value::from(item_id);
                                    }
                                }
                            }
                            items.push(item);
                        }
                    }
                }
            }
            Message::ToolResult(result) => {
                let (text, images) = text_and_images(&result.content, supports_images, NON_VISION_TOOL_IMAGE_PLACEHOLDER);
                let output = if images.is_empty() {
                    Value::from(if text.is_empty() { "(no tool output)".to_owned() } else { text })
                } else {
                    let mut parts = Vec::new();
                    if !text.is_empty() {
                        parts.push(json!({"type": "input_text", "text": text}));
                    }
                    parts.extend(images.into_iter().map(input_image));
                    Value::Array(parts)
                };
                let call_id = match flavor {
                    ResponsesFlavor::OpenAi => portable_tool_call_id(&result.tool_call_id).into_owned(),
                    ResponsesFlavor::Codex => split_codex_tool_call_id(&result.tool_call_id).0.to_owned(),
                };
                items.push(json!({"type": "function_call_output", "call_id": call_id, "output": output}));
            }
        }
    }
    items
}

/// A thinking block's signature, when it is a Responses reasoning item.
fn reasoning_item(thinking: &ThinkingContent) -> Option<Value> {
    let signature = thinking.thinking_signature.as_deref()?;
    match serde_json::from_str::<Value>(signature) {
        Ok(Value::Object(item)) if item.get("type").and_then(Value::as_str) == Some("reasoning") => Some(Value::Object(item)),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Stream parser
// ---------------------------------------------------------------------------

/// Parser for Responses SSE events.
#[derive(Debug)]
pub struct ResponsesParser {
    flavor: ResponsesFlavor,
    /// Reasoning items that streamed visible text.
    reasoning_with_text: HashSet<String>,
    /// Last summary part index per reasoning item, to separate parts with a blank line.
    summary_parts: HashMap<String, u64>,
    /// Item id of the function call each `output_index` refers to.
    tool_items_by_index: HashMap<u64, String>,
    /// Function-call item ids not yet finished.
    open_tools: Vec<String>,
    text_seen: bool,
    status: Option<String>,
    usage: Option<Usage>,
}

impl ResponsesParser {
    pub fn new(flavor: ResponsesFlavor) -> Self {
        Self {
            flavor,
            reasoning_with_text: HashSet::new(),
            summary_parts: HashMap::new(),
            tool_items_by_index: HashMap::new(),
            open_tools: Vec::new(),
            text_seen: false,
            status: None,
            usage: None,
        }
    }

    fn tool_id(&self, item: &JsonObject) -> String {
        let call_id = str_field(item, "call_id").unwrap_or_default();
        match self.flavor {
            ResponsesFlavor::OpenAi => call_id.to_owned(),
            ResponsesFlavor::Codex => {
                let call_id = if call_id.is_empty() { "call_0" } else { call_id };
                let item_id = str_field(item, "id").map(str::to_owned).unwrap_or_else(|| format!("fc_{call_id}"));
                format!("{call_id}|{item_id}")
            }
        }
    }

    /// The function-call item an event refers to: by item id, by output index, or the only one
    /// still open.
    fn tool_key(&self, event: &JsonObject) -> Option<String> {
        if let Some(item_id) = str_field(event, "item_id") {
            return Some(item_id.to_owned());
        }
        if let Some(index) = event.get("output_index").and_then(Value::as_u64)
            && let Some(item_id) = self.tool_items_by_index.get(&index)
        {
            return Some(item_id.clone());
        }
        (self.open_tools.len() == 1).then(|| self.open_tools[0].clone())
    }

    fn complete(&self) -> Outcome {
        let reason = match self.status.as_deref() {
            Some("incomplete") => DoneReason::Length,
            _ => DoneReason::Stop,
        };
        Outcome::Complete { reason, usage: self.usage.unwrap_or_default() }
    }

    fn reasoning_delta(&mut self, event: &JsonObject, builder: &mut StreamBuilder, out: &mut Vec<Event>) {
        let Some(delta) = str_field(event, "delta").filter(|delta| !delta.is_empty()) else { return };
        let item_id = str_field(event, "item_id").unwrap_or_default().to_owned();
        if let Some(index) = event.get("summary_index").and_then(Value::as_u64) {
            match self.summary_parts.insert(item_id.clone(), index) {
                Some(previous) if previous != index => builder.thinking_delta("\n\n", out),
                _ => {}
            }
        }
        self.reasoning_with_text.insert(item_id);
        builder.thinking_delta(delta, out);
    }

    fn item_added(&mut self, event: &JsonObject, builder: &mut StreamBuilder, out: &mut Vec<Event>) {
        let Some(item) = event.get("item").and_then(Value::as_object) else { return };
        if str_field(item, "type") != Some("function_call") {
            return;
        }
        let Some(item_id) = str_field(item, "id").map(str::to_owned).or_else(|| str_field(item, "call_id").map(str::to_owned)) else {
            return;
        };
        let id = self.tool_id(item);
        let name = str_field(item, "name").unwrap_or_default();
        builder.tool_call_start(&item_id, &id, name, out);
        if let Some(index) = event.get("output_index").and_then(Value::as_u64) {
            self.tool_items_by_index.insert(index, item_id.clone());
        }
        if !self.open_tools.contains(&item_id) {
            self.open_tools.push(item_id);
        }
    }

    fn item_done(&mut self, event: &JsonObject, builder: &mut StreamBuilder, out: &mut Vec<Event>) {
        let Some(item) = event.get("item").and_then(Value::as_object) else { return };
        match str_field(item, "type") {
            Some("reasoning") => {
                let signature = serde_json::to_string(item).unwrap_or_default();
                let item_id = str_field(item, "id").unwrap_or_default();
                if self.reasoning_with_text.contains(item_id) {
                    builder.set_thinking_signature(signature);
                    builder.end_open_blocks(out);
                } else {
                    // Encrypted-only reasoning still has to be replayed: keep it as an empty block.
                    let text = summary_text(item);
                    let block = ThinkingContent { thinking: text, thinking_signature: Some(signature), redacted: false };
                    builder.thinking_block(block, out);
                }
            }
            Some("function_call") => {
                let item_id =
                    str_field(item, "id").map(str::to_owned).or_else(|| self.tool_key(event)).or_else(|| str_field(item, "call_id").map(str::to_owned));
                let Some(item_id) = item_id else { return };
                if !builder.has_tool_call(&item_id) {
                    let id = self.tool_id(item);
                    builder.tool_call_start(&item_id, &id, str_field(item, "name").unwrap_or_default(), out);
                } else {
                    let id = self.tool_id(item);
                    builder.tool_call_identity(&item_id, &id, str_field(item, "name").unwrap_or_default());
                }
                builder.tool_call_end(&item_id, str_field(item, "arguments"), out);
                self.open_tools.retain(|open| open != &item_id);
            }
            Some("message") => {
                if !self.text_seen {
                    let text = message_text(item);
                    if !text.is_empty() {
                        self.text_seen = true;
                        builder.text_delta(&text, out);
                    }
                }
                if let Some(id) = str_field(item, "id") {
                    builder.set_text_signature(id);
                }
            }
            _ => {}
        }
    }
}

impl StreamParser for ResponsesParser {
    fn event(&mut self, event: WireEvent, builder: &mut StreamBuilder, out: &mut Vec<Event>) -> Outcome {
        let WireEvent::Sse(event) = event else { return Outcome::Continue };
        let data = event.data.trim();
        if data == "[DONE]" {
            // Responses has no [DONE] sentinel of its own; a terminal event must come first.
            return if self.status.is_some() { self.complete() } else { Outcome::Continue };
        }
        let Ok(Value::Object(chunk)) = serde_json::from_str::<Value>(data) else {
            return Outcome::Continue;
        };
        let kind = str_field(&chunk, "type").unwrap_or_default();
        match kind {
            "response.created" | "response.in_progress" => {
                if let Some(response) = chunk.get("response").and_then(Value::as_object) {
                    builder.set_response_id(str_field(response, "id").map(str::to_owned));
                    builder.set_response_model(str_field(response, "model").map(str::to_owned));
                }
            }
            "response.output_text.delta" | "response.refusal.delta" => {
                if let Some(delta) = str_field(&chunk, "delta") {
                    self.text_seen |= !delta.is_empty();
                    builder.text_delta(delta, out);
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" | "response.reasoning.delta" => {
                self.reasoning_delta(&chunk, builder, out);
            }
            "response.output_item.added" => self.item_added(&chunk, builder, out),
            "response.function_call_arguments.delta" => {
                if let (Some(key), Some(delta)) = (self.tool_key(&chunk), str_field(&chunk, "delta")) {
                    builder.tool_call_delta(&key, delta, out);
                }
            }
            "response.function_call_arguments.done" => {
                if let Some(key) = self.tool_key(&chunk) {
                    builder.tool_call_end(&key, str_field(&chunk, "arguments"), out);
                    self.open_tools.retain(|open| open != &key);
                }
            }
            "response.output_item.done" | "response.output_item.completed" => self.item_done(&chunk, builder, out),
            "response.completed" | "response.incomplete" | "response.done" => {
                let response = chunk.get("response").and_then(Value::as_object);
                self.status = response
                    .and_then(|response| str_field(response, "status"))
                    .map(str::to_owned)
                    .or_else(|| (kind == "response.incomplete").then(|| "incomplete".to_owned()))
                    .or_else(|| Some("completed".to_owned()));
                if let Some(usage) = response.and_then(|response| response.get("usage")).and_then(Value::as_object) {
                    self.usage = Some(responses_usage(usage));
                }
                return self.complete();
            }
            "response.failed" | "error" => {
                let (code, message) = stream_error_details(&chunk);
                let message = message
                    .or_else(|| code.clone().map(|code| format!("Provider response failed: {code}")))
                    .unwrap_or_else(|| "Provider response failed".to_owned());
                return Outcome::Failed { retryable: is_transient_stream_error(code.as_deref(), Some(&message)), message, details: Some(chunk) };
            }
            _ => {}
        }
        Outcome::Continue
    }
}

fn str_field<'a>(object: &'a JsonObject, key: &str) -> Option<&'a str> {
    object.get(key).and_then(Value::as_str)
}

fn summary_text(item: &JsonObject) -> String {
    item.get("summary")
        .and_then(Value::as_array)
        .map(|parts| parts.iter().filter_map(|part| part.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n\n"))
        .unwrap_or_default()
}

fn message_text(item: &JsonObject) -> String {
    item.get("content")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter_map(|part| match part.get("type").and_then(Value::as_str) {
                    Some("output_text") => part.get("text").and_then(Value::as_str),
                    Some("refusal") => part.get("refusal").and_then(Value::as_str),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The machine code and human message of a stream error, wherever the API nested them.
pub fn stream_error_details(event: &JsonObject) -> (Option<String>, Option<String>) {
    let mut sources: Vec<&JsonObject> = vec![event];
    if let Some(error) = event.get("error").and_then(Value::as_object) {
        sources.push(error);
    }
    if let Some(error) = event.get("response").and_then(|r| r.get("error")).and_then(Value::as_object) {
        sources.push(error);
    }
    let pick = |key: &str| sources.iter().find_map(|source| str_field(source, key).filter(|value| !value.is_empty())).map(str::to_owned);
    let message = pick("message");
    let code = pick("code").or_else(|| event.get("error").and_then(|e| e.get("type")).and_then(Value::as_str).map(str::to_owned));
    (code, message)
}

/// Responses usage. Cache reads and writes are subtracted from `input_tokens`.
pub fn responses_usage(raw: &JsonObject) -> Usage {
    let int = |object: Option<&JsonObject>, key: &str| object.and_then(|o| o.get(key)).and_then(Value::as_u64);
    let input_details = raw.get("input_tokens_details").and_then(Value::as_object);
    let cache_read = int(input_details, "cached_tokens").unwrap_or(0);
    let cache_write = int(input_details, "cache_write_tokens").unwrap_or(0);
    let output_details = raw.get("output_tokens_details").and_then(Value::as_object);
    let mut usage = Usage {
        input: int(Some(raw), "input_tokens").unwrap_or(0).saturating_sub(cache_read + cache_write),
        output: int(Some(raw), "output_tokens").unwrap_or(0),
        cache_read,
        cache_write,
        reasoning: output_details.map(|details| int(Some(details), "reasoning_tokens").unwrap_or(0)),
        total_tokens: int(Some(raw), "total_tokens").unwrap_or(0),
        ..Usage::default()
    };
    if usage.total_tokens == 0 {
        usage.recompute_total();
    }
    usage
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::BlockMode;
    use crate::message::{AssistantMessage, ContentBlock, TextContent, ToolCall, ToolResultMessage, UserMessage};
    use crate::sse::SseEvent;

    fn run(parser: &mut ResponsesParser, chunks: &[Value]) -> (StreamBuilder, Vec<Event>, Outcome) {
        let mut builder = StreamBuilder::new("openai-responses", "p", "m", BlockMode::Sequential);
        let mut out = Vec::new();
        let mut last = Outcome::Continue;
        for chunk in chunks {
            last = parser.event(WireEvent::Sse(SseEvent { event: None, data: chunk.to_string() }), &mut builder, &mut out);
        }
        (builder, out, last)
    }

    #[test]
    fn reasoning_items_become_signed_blocks_and_function_calls_complete() {
        let mut parser = ResponsesParser::new(ResponsesFlavor::Codex);
        let reasoning = json!({"type": "reasoning", "id": "rs_1", "encrypted_content": "ENC", "summary": []});
        let (builder, _, outcome) = run(
            &mut parser,
            &[
                json!({"type": "response.created", "response": {"id": "resp_1", "model": "gpt-x"}}),
                json!({"type": "response.output_item.added", "item": {"type": "reasoning", "id": "rs_1"}}),
                json!({"type": "response.reasoning_summary_text.delta", "item_id": "rs_1", "summary_index": 0, "delta": "Plan A."}),
                json!({"type": "response.reasoning_summary_text.delta", "item_id": "rs_1", "summary_index": 1, "delta": "Plan B."}),
                json!({"type": "response.output_item.done", "item": reasoning}),
                json!({"type": "response.output_item.done", "item": {"type": "reasoning", "id": "rs_2", "encrypted_content": "E2"}}),
                json!({"type": "response.output_text.delta", "item_id": "msg_9", "delta": "Running."}),
                json!({"type": "response.output_item.done", "item": {"type": "message", "id": "msg_9", "content": []}}),
                json!({"type": "response.output_item.added", "output_index": 3, "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "bash", "arguments": ""}}),
                json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1", "delta": "{\"command\":\"ls\"}"}),
                json!({"type": "response.function_call_arguments.done", "output_index": 3, "arguments": ""}),
                json!({"type": "response.completed", "response": {"status": "completed", "usage": {"input_tokens": 50, "output_tokens": 9, "total_tokens": 59, "input_tokens_details": {"cached_tokens": 10}, "output_tokens_details": {"reasoning_tokens": 4}}}}),
            ],
        );
        let Outcome::Complete { reason, usage } = outcome else { panic!("{outcome:?}") };
        assert_eq!((usage.input, usage.cache_read, usage.reasoning, usage.total_tokens), (40, 10, Some(4), 59));
        let mut out = Vec::new();
        builder.finish(reason, usage, &mut out);
        let Some(Event::Done { reason, message }) = out.last() else { panic!() };
        assert_eq!(*reason, DoneReason::ToolUse);
        assert_eq!(message.response_id.as_deref(), Some("resp_1"));
        let thinking: Vec<_> = message
            .content
            .iter()
            .filter_map(|block| match block {
                AssistantContent::Thinking(t) => Some((t.thinking.clone(), t.thinking_signature.clone().unwrap())),
                _ => None,
            })
            .collect();
        assert_eq!(thinking.len(), 2);
        assert_eq!(thinking[0].0, "Plan A.\n\nPlan B.");
        assert!(thinking[0].1.contains("ENC"));
        assert!(thinking[1].1.contains("E2"));
        let AssistantContent::Text(text) = &message.content[2] else { panic!() };
        assert_eq!(text.text_signature.as_deref(), Some("msg_9"));
        let call = message.tool_calls().next().unwrap();
        assert_eq!(call.id, "call_1|fc_1");
        assert_eq!(call.arguments["command"], "ls");
    }

    #[test]
    fn failures_and_missing_terminal_events() {
        let mut parser = ResponsesParser::new(ResponsesFlavor::OpenAi);
        let (_, _, outcome) = run(&mut parser, &[json!({"type": "error", "error": {"code": "server_is_overloaded", "message": "Try again"}})]);
        let Outcome::Failed { message, retryable, .. } = outcome else { panic!() };
        assert_eq!(message, "Try again");
        assert!(retryable);
        let (_, _, outcome) = run(&mut parser, &[json!({"type": "response.failed", "response": {"error": {"code": "invalid_prompt", "message": "Bad"}}})]);
        assert!(matches!(outcome, Outcome::Failed { retryable: false, .. }));
        let mut parser = ResponsesParser::new(ResponsesFlavor::OpenAi);
        let (mut builder, _, _) = run(&mut parser, &[json!({"type": "response.output_text.delta", "delta": "x"})]);
        assert!(matches!(parser.end(&mut builder, &mut Vec::new()), Outcome::Failed { retryable: true, .. }));
    }

    #[test]
    fn payloads_replay_reasoning_and_tool_history_per_flavor() {
        let mut assistant = AssistantMessage::new("openai-codex-responses", "p", "m");
        assistant.content.push(
            ThinkingContent {
                thinking: "t".into(),
                thinking_signature: Some(json!({"type": "reasoning", "id": "rs_1", "encrypted_content": "E"}).to_string()),
                redacted: false,
            }
            .into(),
        );
        assistant.content.push(ThinkingContent { thinking: "foreign".into(), thinking_signature: Some("anthropic-sig".into()), redacted: false }.into());
        assistant.content.push(TextContent { text: "Hi".into(), text_signature: Some("msg_7".into()) }.into());
        assistant.content.push(ToolCall::new("call_1|fc_1", "bash", JsonObject::new()).into());
        let result = ToolResultMessage::new("call_1|fc_1", "bash", vec![ContentBlock::text("out")], false);
        let request = StreamRequest {
            model: "gpt-5.5".into(),
            messages: vec![UserMessage::new("go").into(), assistant.into(), result.into()],
            reasoning: Reasoning::Effort("high".into()),
            max_tokens: Some(64),
            ..Default::default()
        };
        let codex = payload(&request, ResponsesFlavor::Codex, Some("s1"));
        assert_eq!(codex["instructions"], CODEX_DEFAULT_INSTRUCTIONS);
        assert!(codex.get("max_output_tokens").is_none());
        assert_eq!(codex["parallel_tool_calls"], true);
        let input = codex["input"].as_array().unwrap();
        assert_eq!(input.len(), 5);
        assert_eq!(input[0]["content"][0]["type"], "input_text");
        assert_eq!(input[1]["encrypted_content"], "E");
        assert_eq!(input[2]["id"], "msg_7");
        assert_eq!((input[3]["call_id"].as_str(), input[3]["id"].as_str()), (Some("call_1"), Some("fc_1")));
        assert_eq!(input[4]["call_id"], "call_1");

        let openai = payload(&request, ResponsesFlavor::OpenAi, None);
        assert_eq!(openai["max_output_tokens"], 64);
        assert_eq!(openai["reasoning"], json!({"effort": "high", "summary": "auto"}));
        assert_eq!(openai["include"], json!(["reasoning.encrypted_content"]));
        let input = openai["input"].as_array().unwrap();
        assert_eq!(input[0], json!({"role": "user", "content": "go"}));
        assert_eq!(input[2], json!({"role": "assistant", "content": "Hi"}));
        assert!(input[3]["call_id"].as_str().unwrap().starts_with("tc_"));
        assert_eq!(input[3]["call_id"], input[4]["call_id"]);

        let off = StreamRequest { reasoning: Reasoning::Off, ..request.clone() };
        assert_eq!(payload(&off, ResponsesFlavor::OpenAi, None)["reasoning"]["effort"], "none");
        assert!(payload(&off, ResponsesFlavor::OpenAi, None).get("include").is_none());
        let unset = StreamRequest { reasoning: Reasoning::Default, ..request.clone() };
        assert!(payload(&unset, ResponsesFlavor::OpenAi, None).get("reasoning").is_none());
        assert!(payload(&unset, ResponsesFlavor::Codex, None).get("reasoning").is_none());
    }
}
