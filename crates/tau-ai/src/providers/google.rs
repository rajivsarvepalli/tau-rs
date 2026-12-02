//! Google's Gemini API (`streamGenerateContent` over SSE).
//!
//! The API key travels in the `x-goog-api-key` header, never in the URL, so it cannot leak into
//! error messages or logs. Parallel tool results go back in one user turn, as Gemini requires.

use std::sync::Arc;

use serde_json::{Map, Value, json};

use crate::builder::{BlockMode, StreamBuilder};
use crate::convert::{NON_VISION_TOOL_IMAGE_PLACEHOLDER, portable_tool_call_id, text_and_images, user_text_and_images};
use crate::event::{AssistantMessageEvent as Event, DoneReason};
use crate::http::{self, error_detail, insert_default_header};
use crate::message::{AssistantContent, AssistantMessage, ImageContent, Message, Usage};
use crate::provider::{CancellationToken, EventStream, ModelProvider, ProviderError, Reasoning, StreamRequest, ToolSpec};
use crate::providers::HttpSettings;
use crate::providers::driver::{self, Call, Outcome, RequestFactory, StreamParser, Wire, WireEvent};

pub const DEFAULT_GOOGLE_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
pub const GOOGLE_API: &str = "google-generative-ai";

#[derive(Debug)]
struct Inner {
    settings: Arc<HttpSettings>,
    client: reqwest::Client,
}

/// The Gemini adapter.
#[derive(Debug, Clone)]
pub struct GoogleProvider {
    inner: Arc<Inner>,
}

impl GoogleProvider {
    pub fn new(http: HttpSettings) -> Result<Self, ProviderError> {
        let client = http::client(http.read_timeout)?;
        Ok(Self::with_client(http, client))
    }

    pub fn with_client(http: HttpSettings, client: reqwest::Client) -> Self {
        Self { inner: Arc::new(Inner { settings: Arc::new(http), client }) }
    }
}

impl ModelProvider for GoogleProvider {
    fn stream(&self, request: StreamRequest, signal: CancellationToken) -> EventStream {
        let inner = Arc::clone(&self.inner);
        let payload = google_payload(&request);
        let model = request.wire_model().to_owned();
        let factory_inner = Arc::clone(&inner);
        let factory: RequestFactory = Arc::new(move || {
            let inner = Arc::clone(&factory_inner);
            let payload = payload.clone();
            let model = model.clone();
            Box::pin(async move {
                let auth = inner.settings.resolve_auth().await?;
                let mut headers = http::header_map(&inner.settings.headers)?;
                headers.extend(http::header_map(&auth.headers)?);
                insert_default_header(&mut headers, "x-goog-api-key", &auth.api_key);
                let url = format!("{}/models/{model}:streamGenerateContent?alt=sse", inner.settings.base_url_for(&auth));
                Ok(inner.client.post(url).headers(headers).json(&payload))
            })
        });
        let call = Call {
            settings: Arc::clone(&inner.settings),
            api: GOOGLE_API,
            model: request.model.clone(),
            mode: BlockMode::Sequential,
            wire: Wire::Sse,
            request: factory,
            parser: Box::new(GoogleParser::default),
        };
        driver::run(call, signal)
    }
}

// ---------------------------------------------------------------------------
// Payload
// ---------------------------------------------------------------------------

fn lower(model: &str) -> String {
    model.to_ascii_lowercase()
}

fn is_gemini3_pro(model: &str) -> bool {
    let model = lower(model);
    model.contains("gemini-3") && model.contains("pro")
}

fn is_gemini3_flash(model: &str) -> bool {
    let model = lower(model);
    model.contains("gemini-3") && model.contains("flash")
}

fn is_gemma4(model: &str) -> bool {
    let model = lower(model);
    model.contains("gemma-4") || model.contains("gemma4")
}

/// Gemini 3 accepts images inside function responses; earlier models need a separate turn.
fn multimodal_function_response(model: &str) -> bool {
    let model = lower(model);
    !model.starts_with("gemini-") || model.starts_with("gemini-3")
}

fn thinking_budget(model: &str, effort: &str) -> Option<i64> {
    let effort = if effort == "xhigh" || effort == "max" { "high" } else { effort };
    let table: [i64; 4] = if model.contains("2.5-pro") {
        [128, 2048, 8192, 32768]
    } else if model.contains("2.5-flash-lite") {
        [512, 2048, 8192, 24576]
    } else if model.contains("2.5-flash") {
        [128, 2048, 8192, 24576]
    } else if is_gemini3_pro(model) || is_gemini3_flash(model) || is_gemma4(model) {
        return None;
    } else {
        return Some(-1);
    };
    let index = ["minimal", "low", "medium", "high"].iter().position(|level| *level == effort)?;
    Some(table[index])
}

fn thinking_level(model: &str, effort: &str) -> &'static str {
    let effort = if effort == "xhigh" || effort == "max" { "high" } else { effort };
    let low = matches!(effort, "minimal" | "low");
    if is_gemini3_pro(model) {
        return if low { "LOW" } else { "HIGH" };
    }
    if is_gemma4(model) {
        return if low { "MINIMAL" } else { "HIGH" };
    }
    match effort {
        "minimal" => "MINIMAL",
        "low" => "LOW",
        "medium" => "MEDIUM",
        _ => "HIGH",
    }
}

/// The `thinkingConfig` for a request, if any.
pub fn thinking_config(model: &str, reasoning: &Reasoning) -> Option<Value> {
    match reasoning {
        Reasoning::Default => None,
        Reasoning::Off => Some(if is_gemini3_pro(model) {
            json!({"thinkingLevel": "LOW"})
        } else if is_gemini3_flash(model) || is_gemma4(model) {
            json!({"thinkingLevel": "MINIMAL"})
        } else {
            json!({"thinkingBudget": 0})
        }),
        Reasoning::Budget(budget) => Some(json!({"includeThoughts": true, "thinkingBudget": budget})),
        Reasoning::Effort(effort) | Reasoning::Adaptive(effort) => {
            if matches!(effort.as_str(), "MINIMAL" | "LOW" | "MEDIUM" | "HIGH") {
                return Some(json!({"includeThoughts": true, "thinkingLevel": effort}));
            }
            let effort = effort.to_ascii_lowercase();
            Some(match thinking_budget(model, &effort) {
                Some(budget) => json!({"includeThoughts": true, "thinkingBudget": budget}),
                None => json!({"includeThoughts": true, "thinkingLevel": thinking_level(model, &effort)}),
            })
        }
    }
}

/// Remove JSON Schema keywords Gemini's OpenAPI-subset parser rejects.
pub fn sanitize_schema(value: &Value) -> Value {
    match value {
        Value::Object(object) => Value::Object(
            object
                .iter()
                .filter(|(key, _)| !matches!(key.as_str(), "additionalProperties" | "$schema"))
                .map(|(key, value)| (key.clone(), sanitize_schema(value)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(sanitize_schema).collect()),
        other => other.clone(),
    }
}

fn tool(tool: &ToolSpec) -> Value {
    json!({"name": tool.name, "description": tool.description, "parameters": sanitize_schema(&Value::Object(tool.parameters.clone()))})
}

fn inline_image(image: &ImageContent) -> Value {
    json!({"inlineData": {"mimeType": image.mime_type, "data": image.data}})
}

/// The request body.
pub fn google_payload(request: &StreamRequest) -> Value {
    let model = request.wire_model();
    let mut payload = Map::new();
    payload.insert("contents".into(), Value::Array(contents(&request.messages, model, request.supports_images)));
    if !request.system.is_empty() {
        payload.insert("systemInstruction".into(), json!({"parts": [{"text": request.system}]}));
    }
    let mut config = Map::new();
    if let Some(max_tokens) = request.max_tokens {
        config.insert("maxOutputTokens".into(), Value::from(max_tokens));
    }
    if let Some(thinking) = thinking_config(model, &request.reasoning) {
        config.insert("thinkingConfig".into(), thinking);
    }
    if !config.is_empty() {
        payload.insert("generationConfig".into(), Value::Object(config));
    }
    if !request.tools.is_empty() {
        payload.insert("tools".into(), json!([{"functionDeclarations": request.tools.iter().map(tool).collect::<Vec<_>>()}]));
    }
    Value::Object(payload)
}

/// Tau messages as Gemini contents. Consecutive tool results share one user turn.
pub fn contents(messages: &[Message], model: &str, supports_images: bool) -> Vec<Value> {
    let multimodal = multimodal_function_response(model);
    let mut contents = Vec::new();
    let mut responses: Vec<Value> = Vec::new();
    let mut separate_images: Vec<Value> = Vec::new();
    let flush = |contents: &mut Vec<Value>, responses: &mut Vec<Value>, images: &mut Vec<Value>| {
        if !responses.is_empty() {
            contents.push(json!({"role": "user", "parts": std::mem::take(responses)}));
        }
        if !images.is_empty() {
            let mut parts = vec![json!({"text": "Tool result image:"})];
            parts.append(images);
            contents.push(json!({"role": "user", "parts": parts}));
        }
    };
    for message in messages {
        match message {
            Message::ToolResult(result) => {
                let (text, images) = text_and_images(&result.content, supports_images, NON_VISION_TOOL_IMAGE_PLACEHOLDER);
                let key = if result.is_error { "error" } else { "output" };
                let mut response = json!({"name": result.tool_name, "response": {key: text}});
                if !result.tool_call_id.is_empty() {
                    response["id"] = Value::from(portable_tool_call_id(&result.tool_call_id).into_owned());
                }
                let images: Vec<Value> = images.into_iter().map(inline_image).collect();
                if multimodal && !images.is_empty() {
                    response["parts"] = Value::Array(images);
                } else {
                    separate_images.extend(images);
                }
                responses.push(json!({"functionResponse": response}));
            }
            Message::User(user) => {
                flush(&mut contents, &mut responses, &mut separate_images);
                let (text, images) = user_text_and_images(&user.content, supports_images);
                let mut parts = Vec::new();
                if !text.is_empty() {
                    parts.push(json!({"text": text}));
                }
                parts.extend(images.into_iter().map(inline_image));
                if !parts.is_empty() {
                    contents.push(json!({"role": "user", "parts": parts}));
                }
            }
            Message::Assistant(assistant) => {
                flush(&mut contents, &mut responses, &mut separate_images);
                contents.push(json!({"role": "model", "parts": model_parts(assistant)}));
            }
        }
    }
    flush(&mut contents, &mut responses, &mut separate_images);
    contents
}

fn model_parts(message: &AssistantMessage) -> Vec<Value> {
    // Thought signatures are only meaningful to Gemini itself.
    let native = message.api == GOOGLE_API;
    let mut parts = Vec::new();
    for block in &message.content {
        match block {
            AssistantContent::Text(text) if !text.text.is_empty() => {
                let mut part = json!({"text": text.text});
                if let (true, Some(signature)) = (native, &text.text_signature) {
                    part["thoughtSignature"] = Value::from(signature.as_str());
                }
                parts.push(part);
            }
            AssistantContent::Thinking(thinking) if native && !thinking.thinking.is_empty() => {
                let mut part = json!({"text": thinking.thinking, "thought": true});
                if let Some(signature) = &thinking.thinking_signature {
                    part["thoughtSignature"] = Value::from(signature.as_str());
                }
                parts.push(part);
            }
            AssistantContent::ToolCall(call) => {
                let mut part = json!({"functionCall": {"id": portable_tool_call_id(&call.id), "name": call.name, "args": call.arguments}});
                if let (true, Some(signature)) = (native, &call.thought_signature) {
                    part["thoughtSignature"] = Value::from(signature.as_str());
                }
                parts.push(part);
            }
            _ => {}
        }
    }
    if parts.is_empty() {
        parts.push(json!({"text": ""}));
    }
    parts
}

// ---------------------------------------------------------------------------
// Stream
// ---------------------------------------------------------------------------

/// Parser for Gemini SSE chunks.
#[derive(Debug, Default)]
pub struct GoogleParser {
    finish_reason: Option<String>,
    usage: Option<Usage>,
    tool_calls: usize,
}

impl GoogleParser {
    fn outcome(&self) -> Outcome {
        match self.finish_reason.as_deref() {
            None => Outcome::ended_early(),
            Some("MALFORMED_FUNCTION_CALL") => Outcome::failed("Gemini produced a malformed function call"),
            Some(reason @ ("SAFETY" | "PROHIBITED_CONTENT" | "BLOCKLIST" | "SPII")) => Outcome::failed(format!("Gemini stopped the response ({reason})")),
            Some(reason) => Outcome::Complete {
                reason: match reason {
                    "MAX_TOKENS" | "MODEL_ARMOR" | "RECITATION" => DoneReason::Length,
                    _ => DoneReason::Stop,
                },
                usage: self.usage.unwrap_or_default(),
            },
        }
    }
}

impl StreamParser for GoogleParser {
    fn event(&mut self, event: WireEvent, builder: &mut StreamBuilder, out: &mut Vec<Event>) -> Outcome {
        let WireEvent::Sse(event) = event else { return Outcome::Continue };
        let Ok(chunk) = serde_json::from_str::<Value>(event.data.trim()) else {
            return Outcome::failed("Gemini returned an invalid JSON stream chunk");
        };
        if chunk.get("error").is_some() {
            let message = error_detail(&chunk).unwrap_or_else(|| "Gemini returned an error".to_owned());
            let retryable = matches!(chunk["error"]["status"].as_str(), Some("UNAVAILABLE" | "RESOURCE_EXHAUSTED" | "INTERNAL"));
            return Outcome::Failed { message, details: chunk.as_object().cloned(), retryable };
        }
        if let Some(reason) = chunk["promptFeedback"]["blockReason"].as_str() {
            return Outcome::failed(format!("Gemini blocked the prompt ({reason})"));
        }
        if let Some(metadata) = chunk.get("usageMetadata") {
            let number = |key: &str| metadata.get(key).and_then(Value::as_u64).unwrap_or(0);
            let thoughts = metadata.get("thoughtsTokenCount").and_then(Value::as_u64);
            let cached = number("cachedContentTokenCount");
            let mut usage = Usage {
                input: number("promptTokenCount").saturating_sub(cached),
                output: number("candidatesTokenCount") + thoughts.unwrap_or(0),
                cache_read: cached,
                reasoning: thoughts,
                total_tokens: number("totalTokenCount"),
                ..Usage::default()
            };
            if usage.total_tokens == 0 {
                usage.recompute_total();
            }
            self.usage = Some(usage);
        }
        if let Some(model) = chunk["modelVersion"].as_str() {
            builder.set_response_model(Some(model.to_owned()));
        }
        if let Some(id) = chunk["responseId"].as_str() {
            builder.set_response_id(Some(id.to_owned()));
        }
        let candidate = &chunk["candidates"][0];
        if let Some(reason) = candidate["finishReason"].as_str() {
            self.finish_reason = Some(reason.to_owned());
        }
        for part in candidate["content"]["parts"].as_array().into_iter().flatten() {
            let signature = part["thoughtSignature"].as_str().map(str::to_owned);
            if let Some(text) = part["text"].as_str() {
                if part["thought"] == Value::Bool(true) {
                    builder.thinking_delta(text, out);
                    if let Some(signature) = signature {
                        builder.set_thinking_signature(signature);
                    }
                } else {
                    builder.text_delta(text, out);
                    if let Some(signature) = signature {
                        builder.set_text_signature(signature);
                    }
                }
            } else if let Some(call) = part.get("functionCall") {
                let key = format!("fc{}", self.tool_calls);
                self.tool_calls += 1;
                let arguments = call["args"].as_object().cloned().unwrap_or_default();
                builder.tool_call_start(&key, call["id"].as_str().unwrap_or_default(), call["name"].as_str().unwrap_or_default(), out);
                if let Some(signature) = signature {
                    builder.tool_call_thought_signature(&key, signature);
                }
                let text = serde_json::to_string(&arguments).unwrap_or_default();
                builder.tool_call_end(&key, Some(&text), out);
            }
        }
        Outcome::Continue
    }

    fn end(&mut self, _builder: &mut StreamBuilder, _out: &mut Vec<Event>) -> Outcome {
        self.outcome()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{ContentBlock, JsonObject, ThinkingContent, ToolCall, ToolResultMessage, UserMessage};
    use crate::sse::SseEvent;

    fn parse(chunks: &[Value]) -> (StreamBuilder, GoogleParser) {
        let mut parser = GoogleParser::default();
        let mut builder = StreamBuilder::new(GOOGLE_API, "google", "gemini", BlockMode::Sequential);
        let mut out = Vec::new();
        for chunk in chunks {
            let outcome = parser.event(WireEvent::Sse(SseEvent { event: None, data: chunk.to_string() }), &mut builder, &mut out);
            assert!(matches!(outcome, Outcome::Continue), "{outcome:?}");
        }
        (builder, parser)
    }

    #[test]
    fn stream_reads_thoughts_calls_signatures_and_usage() {
        let (builder, mut parser) = parse(&[
            json!({"candidates": [{"content": {"parts": [{"text": "Plan.", "thought": true, "thoughtSignature": "TS"}]}}]}),
            json!({"candidates": [{"content": {"parts": [{"text": "Calling."}, {"functionCall": {"name": "read", "args": {"path": "a"}}, "thoughtSignature": "FS"}]}, "finishReason": "STOP"}],
                   "usageMetadata": {"promptTokenCount": 100, "cachedContentTokenCount": 40, "candidatesTokenCount": 10, "thoughtsTokenCount": 5, "totalTokenCount": 115}}),
        ]);
        let mut builder = builder;
        let Outcome::Complete { reason, usage } = parser.end(&mut builder, &mut Vec::new()) else { panic!() };
        assert_eq!((usage.input, usage.cache_read, usage.output, usage.reasoning, usage.total_tokens), (60, 40, 15, Some(5), 115));
        let mut out = Vec::new();
        builder.finish(reason, usage, &mut out);
        let Some(Event::Done { reason, message }) = out.last() else { panic!() };
        assert_eq!(*reason, DoneReason::ToolUse);
        let AssistantContent::Thinking(thinking) = &message.content[0] else { panic!() };
        assert_eq!(thinking.thinking_signature.as_deref(), Some("TS"));
        let call = message.tool_calls().next().unwrap();
        assert_eq!((call.name.as_str(), call.thought_signature.as_deref()), ("read", Some("FS")));
        assert!(call.id.starts_with("call_"));
        assert_eq!(call.arguments["path"], "a");
    }

    #[test]
    fn missing_finish_reason_and_blocked_responses() {
        let (mut builder, mut parser) = parse(&[json!({"candidates": [{"content": {"parts": [{"text": "x"}]}}]})]);
        assert!(matches!(parser.end(&mut builder, &mut Vec::new()), Outcome::Failed { retryable: true, .. }));
        let (mut builder, mut parser) = parse(&[json!({"candidates": [{"finishReason": "MALFORMED_FUNCTION_CALL"}]})]);
        assert!(matches!(parser.end(&mut builder, &mut Vec::new()), Outcome::Failed { retryable: false, .. }));
    }

    #[test]
    fn parallel_tool_results_share_one_turn_and_schemas_are_sanitized() {
        let mut assistant = AssistantMessage::new(GOOGLE_API, "google", "gemini-2.5-flash");
        assistant.content.push(ThinkingContent { thinking: "t".into(), thinking_signature: Some("TS".into()), redacted: false }.into());
        assistant.content.push(ToolCall::new("a", "read", JsonObject::new()).into());
        assistant.content.push(ToolCall::new("b", "read", JsonObject::new()).into());
        let request = StreamRequest {
            model: "gemini-2.5-flash".into(),
            supports_images: true,
            messages: vec![
                UserMessage::new("go").into(),
                assistant.into(),
                ToolResultMessage::new("a", "read", vec![ContentBlock::text("one")], false).into(),
                ToolResultMessage::new("b", "read", vec![ContentBlock::text("two"), ContentBlock::image("AA", "image/png")], true).into(),
                UserMessage::new("next").into(),
            ],
            tools: vec![ToolSpec {
                name: "read".into(),
                description: "r".into(),
                parameters: serde_json::from_value(
                    json!({"type": "object", "additionalProperties": false, "properties": {"p": {"type": "string", "$schema": "x"}}}),
                )
                .unwrap(),
            }],
            reasoning: Reasoning::Effort("high".into()),
            ..Default::default()
        };
        let payload = google_payload(&request);
        let contents = payload["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 5, "{contents:#?}");
        assert_eq!(contents[1]["parts"][0]["thoughtSignature"], "TS");
        let responses = contents[2]["parts"].as_array().unwrap();
        assert_eq!(responses.len(), 2);
        assert_eq!(responses[1]["functionResponse"]["response"]["error"], "two");
        assert_eq!(contents[3]["parts"][1]["inlineData"]["data"], "AA");
        assert_eq!(contents[4]["parts"][0]["text"], "next");
        let parameters = &payload["tools"][0]["functionDeclarations"][0]["parameters"];
        assert!(parameters.get("additionalProperties").is_none());
        assert!(parameters["properties"]["p"].get("$schema").is_none());
        assert_eq!(payload["generationConfig"]["thinkingConfig"]["thinkingBudget"], 24576);
    }

    #[test]
    fn thinking_configs_by_model_family() {
        assert_eq!(thinking_config("gemini-3-pro", &Reasoning::Off), Some(json!({"thinkingLevel": "LOW"})));
        assert_eq!(thinking_config("gemini-2.5-pro", &Reasoning::Off), Some(json!({"thinkingBudget": 0})));
        assert_eq!(thinking_config("gemini-3-flash", &Reasoning::Effort("medium".into())).unwrap()["thinkingLevel"], "MEDIUM");
        assert_eq!(thinking_config("gemini-2.5-pro", &Reasoning::Effort("low".into())).unwrap()["thinkingBudget"], 2048);
        assert_eq!(thinking_config("other", &Reasoning::Effort("high".into())).unwrap()["thinkingBudget"], -1);
        assert_eq!(thinking_config("x", &Reasoning::Default), None);
    }
}
