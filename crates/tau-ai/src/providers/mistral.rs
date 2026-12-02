//! Mistral's chat API: Chat Completions with Mistral's own content chunks for reasoning.

use std::sync::Arc;

use serde_json::{Map, Value, json};

use crate::builder::{BlockMode, StreamBuilder};
use crate::convert::{NON_VISION_TOOL_IMAGE_PLACEHOLDER, image_data_url, portable_tool_call_id, text_and_images, user_text_and_images};
use crate::event::{AssistantMessageEvent as Event, DoneReason};
use crate::http::{self, error_detail, insert_default_header};
use crate::message::{ImageContent, Message, Usage};
use crate::provider::{CancellationToken, EventStream, ModelProvider, ProviderError, StreamRequest};
use crate::providers::HttpSettings;
use crate::providers::driver::{self, Call, Outcome, RequestFactory, StreamParser, Wire, WireEvent, is_transient_stream_error};
use crate::providers::openai::chat_usage;

pub const DEFAULT_MISTRAL_BASE_URL: &str = "https://api.mistral.ai";
pub const MISTRAL_API: &str = "mistral-conversations";

/// Models that take `reasoning_effort`; other reasoning models use `prompt_mode`.
const REASONING_EFFORT_MODELS: [&str; 3] = ["mistral-small-2603", "mistral-small-latest", "mistral-medium-3.5"];

#[derive(Debug)]
struct Inner {
    settings: Arc<HttpSettings>,
    client: reqwest::Client,
}

/// The Mistral adapter.
#[derive(Debug, Clone)]
pub struct MistralProvider {
    inner: Arc<Inner>,
}

impl MistralProvider {
    pub fn new(http: HttpSettings) -> Result<Self, ProviderError> {
        let client = http::client(http.read_timeout)?;
        Ok(Self::with_client(http, client))
    }

    pub fn with_client(http: HttpSettings, client: reqwest::Client) -> Self {
        Self { inner: Arc::new(Inner { settings: Arc::new(http), client }) }
    }
}

fn completions_url(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.ends_with("/v1") { format!("{base}/chat/completions") } else { format!("{base}/v1/chat/completions") }
}

impl ModelProvider for MistralProvider {
    fn stream(&self, request: StreamRequest, signal: CancellationToken) -> EventStream {
        let inner = Arc::clone(&self.inner);
        let payload = mistral_payload(&request);
        let factory_inner = Arc::clone(&inner);
        let factory: RequestFactory = Arc::new(move || {
            let inner = Arc::clone(&factory_inner);
            let payload = payload.clone();
            Box::pin(async move {
                let auth = inner.settings.resolve_auth().await?;
                let mut headers = http::header_map(&inner.settings.headers)?;
                headers.extend(http::header_map(&auth.headers)?);
                insert_default_header(&mut headers, "authorization", &format!("Bearer {}", auth.api_key));
                Ok(inner.client.post(completions_url(inner.settings.base_url_for(&auth))).headers(headers).json(&payload))
            })
        });
        let call = Call {
            settings: Arc::clone(&inner.settings),
            api: MISTRAL_API,
            model: request.model.clone(),
            mode: BlockMode::Sequential,
            wire: Wire::Sse,
            request: factory,
            parser: Box::new(MistralParser::default),
        };
        driver::run(call, signal)
    }
}

fn image_part(image: &ImageContent) -> Value {
    json!({"type": "image_url", "image_url": image_data_url(image)})
}

/// The request body.
pub fn mistral_payload(request: &StreamRequest) -> Value {
    let mut payload = Map::new();
    let model = request.wire_model();
    payload.insert("model".into(), Value::from(model));
    payload.insert("stream".into(), Value::Bool(true));
    let mut messages = Vec::new();
    if !request.system.is_empty() {
        messages.push(json!({"role": "system", "content": request.system}));
    }
    let mut pending_images: Vec<&ImageContent> = Vec::new();
    for message in &request.messages {
        if !pending_images.is_empty() && !matches!(message, Message::ToolResult(_)) {
            let mut parts = vec![json!({"type": "text", "text": "Attached image(s) from tool result:"})];
            parts.extend(pending_images.drain(..).map(image_part));
            messages.push(json!({"role": "user", "content": parts}));
        }
        match message {
            Message::User(user) => {
                let (text, images) = user_text_and_images(&user.content, request.supports_images);
                if images.is_empty() {
                    messages.push(json!({"role": "user", "content": text}));
                } else {
                    let mut parts = Vec::new();
                    if !text.is_empty() {
                        parts.push(json!({"type": "text", "text": text}));
                    }
                    parts.extend(images.into_iter().map(image_part));
                    messages.push(json!({"role": "user", "content": parts}));
                }
            }
            Message::Assistant(assistant) => {
                let mut item = json!({"role": "assistant", "content": assistant.text()});
                let thinking = assistant.thinking_text();
                if !thinking.is_empty() {
                    item["reasoning_content"] = Value::from(thinking);
                }
                let calls: Vec<Value> = assistant
                    .tool_calls()
                    .map(|call| {
                        json!({
                            "id": portable_tool_call_id(&call.id),
                            "type": "function",
                            "function": {"name": call.name, "arguments": serde_json::to_string(&call.arguments).unwrap_or_else(|_| "{}".into())},
                        })
                    })
                    .collect();
                if !calls.is_empty() {
                    item["tool_calls"] = Value::Array(calls);
                }
                messages.push(item);
            }
            Message::ToolResult(result) => {
                let (text, images) = text_and_images(&result.content, request.supports_images, NON_VISION_TOOL_IMAGE_PLACEHOLDER);
                let content = if !text.is_empty() {
                    text
                } else if images.is_empty() {
                    "(no tool output)".to_owned()
                } else {
                    "(see attached image)".to_owned()
                };
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": portable_tool_call_id(&result.tool_call_id),
                    "name": result.tool_name,
                    "content": content,
                }));
                pending_images.extend(images);
            }
        }
    }
    if !pending_images.is_empty() {
        let mut parts = vec![json!({"type": "text", "text": "Attached image(s) from tool result:"})];
        parts.extend(pending_images.into_iter().map(image_part));
        messages.push(json!({"role": "user", "content": parts}));
    }
    payload.insert("messages".into(), Value::Array(messages));
    if let Some(max_tokens) = request.max_tokens {
        payload.insert("max_tokens".into(), Value::from(max_tokens));
    }
    if !request.tools.is_empty() {
        let tools = request
            .tools
            .iter()
            .map(|tool| json!({"type": "function", "function": {"name": tool.name, "description": tool.description, "parameters": tool.parameters, "strict": false}}))
            .collect();
        payload.insert("tools".into(), Value::Array(tools));
    }
    if request.reasoning.is_enabled() {
        if REASONING_EFFORT_MODELS.contains(&model) {
            payload.insert("reasoning_effort".into(), Value::from("high"));
        } else {
            payload.insert("prompt_mode".into(), Value::from("reasoning"));
        }
    }
    Value::Object(payload)
}

/// Parser for Mistral SSE chunks.
#[derive(Debug, Default)]
pub struct MistralParser {
    finish_reason: Option<String>,
    usage: Option<Usage>,
}

impl MistralParser {
    fn complete(&self) -> Outcome {
        Outcome::Complete { reason: DoneReason::from_provider(self.finish_reason.as_deref()), usage: self.usage.unwrap_or_default() }
    }
}

impl StreamParser for MistralParser {
    fn event(&mut self, event: WireEvent, builder: &mut StreamBuilder, out: &mut Vec<Event>) -> Outcome {
        let WireEvent::Sse(event) = event else { return Outcome::Continue };
        let data = event.data.trim();
        if data == "[DONE]" {
            return self.complete();
        }
        let Ok(chunk) = serde_json::from_str::<Value>(data) else { return Outcome::Continue };
        if chunk.get("error").is_some_and(|error| !error.is_null()) || chunk["object"] == "error" {
            let message = error_detail(&chunk).unwrap_or_else(|| "Mistral returned an error".to_owned());
            return Outcome::Failed { retryable: is_transient_stream_error(None, Some(&message)), message, details: chunk.as_object().cloned() };
        }
        if let Some(usage) = chunk.get("usage").and_then(Value::as_object) {
            self.usage = Some(chat_usage(usage));
        }
        let choice = &chunk["choices"][0];
        if let Some(reason) = choice["finish_reason"].as_str().or_else(|| choice["finishReason"].as_str()).filter(|r| !r.is_empty()) {
            self.finish_reason = Some(reason.to_owned());
        }
        let delta = &choice["delta"];
        match &delta["content"] {
            Value::String(text) => builder.text_delta(text, out),
            Value::Array(chunks) => {
                for item in chunks {
                    match (item.as_str(), item["type"].as_str()) {
                        (Some(text), _) => builder.text_delta(text, out),
                        (None, Some("text")) => builder.text_delta(item["text"].as_str().unwrap_or_default(), out),
                        (None, Some("thinking")) => match &item["thinking"] {
                            Value::String(text) => builder.thinking_delta(text, out),
                            Value::Array(parts) => {
                                for part in parts {
                                    builder.thinking_delta(part["text"].as_str().unwrap_or_default(), out);
                                }
                            }
                            _ => {}
                        },
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        let calls = delta.get("tool_calls").or_else(|| delta.get("toolCalls"));
        for call in calls.and_then(Value::as_array).into_iter().flatten() {
            let key = call["index"].as_u64().unwrap_or(0).to_string();
            let id = call["id"].as_str().filter(|id| *id != "null").unwrap_or_default();
            builder.tool_call_start(&key, id, call["function"]["name"].as_str().unwrap_or_default(), out);
            match &call["function"]["arguments"] {
                Value::String(arguments) => builder.tool_call_delta(&key, arguments, out),
                arguments @ Value::Object(_) => builder.tool_call_delta(&key, &arguments.to_string(), out),
                _ => {}
            }
        }
        Outcome::Continue
    }

    fn end(&mut self, _builder: &mut StreamBuilder, _out: &mut Vec<Event>) -> Outcome {
        if self.finish_reason.is_some() { self.complete() } else { Outcome::ended_early() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{AssistantMessage, ContentBlock, JsonObject, ThinkingContent, ToolCall, ToolResultMessage, UserMessage};
    use crate::provider::Reasoning;
    use crate::sse::SseEvent;

    #[test]
    fn content_chunks_carry_thinking_and_tool_calls() {
        let mut parser = MistralParser::default();
        let mut builder = StreamBuilder::new(MISTRAL_API, "mistral", "m", BlockMode::Sequential);
        let mut out = Vec::new();
        let chunks = [
            json!({"choices": [{"delta": {"content": [{"type": "thinking", "thinking": [{"type": "text", "text": "Hm."}]}]}}]}),
            json!({"choices": [{"delta": {"content": "Answer"}}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "null", "function": {"name": "read", "arguments": {"path": "a"}}}]}, "finish_reason": "tool_calls"}], "usage": {"prompt_tokens": 5, "completion_tokens": 2}}),
        ];
        for chunk in chunks {
            parser.event(WireEvent::Sse(SseEvent { event: None, data: chunk.to_string() }), &mut builder, &mut out);
        }
        let Outcome::Complete { reason, usage } = parser.end(&mut builder, &mut out) else { panic!() };
        assert_eq!((usage.input, usage.output), (5, 2));
        builder.finish(reason, usage, &mut out);
        let Some(Event::Done { message, .. }) = out.last() else { panic!() };
        assert_eq!((message.thinking_text().as_str(), message.text().as_str()), ("Hm.", "Answer"));
        let call = message.tool_calls().next().unwrap();
        assert!(call.id.starts_with("call_"), "the literal id \"null\" is not kept");
        assert_eq!(call.arguments["path"], "a");
    }

    #[test]
    fn payload_shapes_and_reasoning_modes() {
        let mut assistant = AssistantMessage::new(MISTRAL_API, "mistral", "m");
        assistant.content.push(ThinkingContent::new("why").into());
        assistant.content.push(ToolCall::new("c|1", "read", JsonObject::new()).into());
        let request = StreamRequest {
            model: "magistral-medium-latest".into(),
            supports_images: true,
            messages: vec![
                UserMessage::new("go").into(),
                assistant.into(),
                ToolResultMessage::new("c|1", "read", vec![ContentBlock::image("AA", "image/png")], false).into(),
            ],
            reasoning: Reasoning::Effort("high".into()),
            ..Default::default()
        };
        let payload = mistral_payload(&request);
        assert_eq!(payload["prompt_mode"], "reasoning");
        let messages = payload["messages"].as_array().unwrap();
        assert_eq!(messages[1]["reasoning_content"], "why");
        assert_eq!(messages[2]["content"], "(see attached image)");
        assert_eq!(messages[3]["content"][1]["image_url"], "data:image/png;base64,AA");
        let small = StreamRequest { model: "mistral-small-latest".into(), ..request };
        assert_eq!(mistral_payload(&small)["reasoning_effort"], "high");
        assert_eq!(completions_url("https://api.mistral.ai"), "https://api.mistral.ai/v1/chat/completions");
    }
}
