//! OpenAI and OpenAI-compatible APIs (OpenRouter, Hugging Face, Groq, local servers...).
//!
//! Chat Completions is the common dialect. Some newer OpenAI models only accept tools together
//! with reasoning on the Responses API, so the adapter speaks both; see [`OpenAiApi::infer`].

use std::sync::Arc;

use futures_util::StreamExt;
use serde_json::{Map, Value, json};

use crate::builder::{BlockMode, StreamBuilder};
use crate::convert::{NON_VISION_TOOL_IMAGE_PLACEHOLDER, image_data_url, portable_tool_call_id, text_and_images, user_text_and_images};
use crate::event::{AssistantMessageEvent as Event, DoneReason};
use crate::http::{self, error_detail, insert_default_header};
use crate::message::{AssistantContent, AssistantMessage, ImageContent, JsonObject, Message, Usage, messages_have_images};
use crate::provider::{CancellationToken, EventStream, ModelProvider, ProviderError, Reasoning, StreamRequest, ToolSpec};
use crate::providers::HttpSettings;
use crate::providers::driver::{self, Call, HuggingFaceCall, Outcome, RequestFactory, StreamParser, Wire, WireEvent, is_transient_stream_error};
use crate::providers::huggingface::{HuggingFaceRoute, ROUTER_BASE_URL};
use crate::providers::responses::{self, ResponsesFlavor, ResponsesParser};

pub const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
const OPENAI_API_HOST: &str = "api.openai.com";
/// OpenAI's limit for `prompt_cache_key`.
const PROMPT_CACHE_KEY_MAX_CHARS: usize = 64;

/// Which OpenAI wire API to speak.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OpenAiApi {
    #[default]
    ChatCompletions,
    Responses,
}

impl OpenAiApi {
    /// The API a model needs when the catalog does not say: Codex models and GPT-5.4/5.5 reject
    /// function tools combined with reasoning on Chat Completions.
    pub fn infer(model: &str) -> Self {
        let model = model.trim().to_ascii_lowercase();
        if model.contains("codex") || ["gpt-5.5", "gpt-5.4"].iter().any(|prefix| model.starts_with(prefix)) { Self::Responses } else { Self::ChatCompletions }
    }

    /// Parse a catalog `api` value.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "openai-completions" | "openai-chat" | "chat-completions" => Some(Self::ChatCompletions),
            "openai-responses" | "responses" => Some(Self::Responses),
            _ => None,
        }
    }

    pub fn wire_name(self) -> &'static str {
        match self {
            Self::ChatCompletions => "openai-completions",
            Self::Responses => "openai-responses",
        }
    }
}

/// How a Chat Completions server expects reasoning to be requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThinkingFormat {
    /// `reasoning_effort`.
    #[default]
    OpenAi,
    /// `reasoning: {effort}`.
    OpenRouter,
    /// Z.AI: `thinking: {type}` plus `reasoning_effort` where supported.
    Zai,
    /// `enable_thinking`.
    Qwen,
    /// `chat_template_kwargs: {enable_thinking, preserve_thinking}`.
    QwenChatTemplate,
    /// `thinking: {type}` plus `reasoning_effort`.
    DeepSeek,
    /// `reasoning: {enabled}` plus `reasoning_effort`.
    Together,
}

impl ThinkingFormat {
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "openai" => Self::OpenAi,
            "openrouter" => Self::OpenRouter,
            "zai" => Self::Zai,
            "qwen" => Self::Qwen,
            "qwen-chat-template" => Self::QwenChatTemplate,
            "deepseek" => Self::DeepSeek,
            "together" => Self::Together,
            _ => return None,
        })
    }
}

/// Which request field carries the output-token limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MaxTokensField {
    #[default]
    MaxCompletionTokens,
    MaxTokens,
}

/// How to tell a gateway which session a request belongs to, for cache-friendly routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SessionAffinity {
    #[default]
    None,
    /// `session_id` header.
    OpenAi,
    /// `x-session-id` header.
    OpenRouter,
    /// `x-opencode-session` header (OpenCode Go requires it).
    OpenCode,
}

impl SessionAffinity {
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "openai" => Self::OpenAi,
            "openrouter" => Self::OpenRouter,
            "opencode" => Self::OpenCode,
            "none" => Self::None,
            _ => return None,
        })
    }

    fn header(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::OpenAi => Some("session_id"),
            Self::OpenRouter => Some("x-session-id"),
            Self::OpenCode => Some("x-opencode-session"),
        }
    }
}

/// Server quirks, normally filled from the catalog's `compat` table.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenAiCompat {
    pub supports_store: bool,
    pub supports_usage_in_streaming: bool,
    pub supports_reasoning_effort: bool,
    pub max_tokens_field: MaxTokensField,
    pub thinking_format: ThinkingFormat,
    /// Request reasoning as `reasoning: {effort}` rather than `reasoning_effort`.
    pub reasoning_object: bool,
    /// Always send `reasoning_content` on assistant messages (DeepSeek rejects turns without it).
    pub requires_reasoning_content: bool,
    pub zai_tool_stream: bool,
    /// OpenRouter provider-routing object, sent as `provider`.
    pub openrouter_provider: Option<Value>,
    /// Send the session id as `prompt_cache_key`.
    pub prompt_cache_key: bool,
    pub session_affinity: SessionAffinity,
    /// Add GitHub Copilot's vision header when a request carries images.
    pub copilot_vision_header: bool,
    /// Do not add `Authorization: Bearer` (keyless local servers, custom auth headers).
    pub omit_authorization: bool,
}

impl Default for OpenAiCompat {
    fn default() -> Self {
        Self {
            supports_store: true,
            supports_usage_in_streaming: true,
            supports_reasoning_effort: true,
            max_tokens_field: MaxTokensField::default(),
            thinking_format: ThinkingFormat::default(),
            reasoning_object: false,
            requires_reasoning_content: false,
            zai_tool_stream: false,
            openrouter_provider: None,
            prompt_cache_key: false,
            session_affinity: SessionAffinity::None,
            copilot_vision_header: false,
            omit_authorization: false,
        }
    }
}

/// True when `base_url` targets OpenAI's first-party API.
pub fn is_direct_openai_url(base_url: &str) -> bool {
    reqwest::Url::parse(base_url).ok().and_then(|url| url.host_str().map(str::to_owned)).as_deref() == Some(OPENAI_API_HOST)
}

/// A session id cut to OpenAI's prompt-cache key limit.
pub fn prompt_cache_key(session_id: Option<&str>) -> Option<String> {
    let session_id = session_id.filter(|id| !id.is_empty())?;
    Some(session_id.chars().take(PROMPT_CACHE_KEY_MAX_CHARS).collect())
}

#[derive(Debug, Clone)]
pub struct OpenAiConfig {
    pub http: HttpSettings,
    pub api: OpenAiApi,
    pub compat: OpenAiCompat,
}

#[derive(Debug)]
struct Inner {
    settings: Arc<HttpSettings>,
    api: OpenAiApi,
    compat: OpenAiCompat,
    client: reqwest::Client,
}

/// The OpenAI / OpenAI-compatible adapter.
#[derive(Debug, Clone)]
pub struct OpenAiProvider {
    inner: Arc<Inner>,
    huggingface: Option<HuggingFaceRoute>,
}

impl OpenAiProvider {
    pub fn new(config: OpenAiConfig) -> Result<Self, ProviderError> {
        let client = http::client(config.http.read_timeout)?;
        Ok(Self::with_client(config, client))
    }

    /// Enable automatic affinity only for the first-party HF Chat Completions endpoint.
    pub fn new_huggingface(config: OpenAiConfig, route: HuggingFaceRoute) -> Result<Self, ProviderError> {
        if config.http.provider != "huggingface"
            || config.api != OpenAiApi::ChatCompletions
            || config.http.base_url != ROUTER_BASE_URL
            || config.http.credential_resolver.is_some()
        {
            return Err(ProviderError::Config("automatic Hugging Face routing requires the built-in inference router".to_owned()));
        }
        // Neither the learned suffix nor the observed response header should cross an origin boundary.
        let client = http::client_with_redirects(config.http.read_timeout, reqwest::redirect::Policy::none())?;
        let mut provider = Self::with_client(config, client);
        provider.huggingface = Some(route);
        Ok(provider)
    }

    /// Use an existing HTTP client (shared connection pools, tests).
    pub fn with_client(config: OpenAiConfig, client: reqwest::Client) -> Self {
        let inner = Inner { settings: Arc::new(config.http), api: config.api, compat: config.compat, client };
        Self { inner: Arc::new(inner), huggingface: None }
    }
}

impl ModelProvider for OpenAiProvider {
    fn stream(&self, request: StreamRequest, signal: CancellationToken) -> EventStream {
        let inner = Arc::clone(&self.inner);
        let cache_key = if inner.compat.prompt_cache_key { prompt_cache_key(request.session_id.as_deref()) } else { None };
        let (path, payload, mode, api) = match inner.api {
            OpenAiApi::ChatCompletions => {
                ("/chat/completions", chat_payload(&request, &inner.compat, cache_key.as_deref()), BlockMode::Channels, OpenAiApi::ChatCompletions.wire_name())
            }
            OpenAiApi::Responses => (
                "/responses",
                responses::payload(&request, ResponsesFlavor::OpenAi, cache_key.as_deref()),
                BlockMode::Sequential,
                OpenAiApi::Responses.wire_name(),
            ),
        };
        let has_images = request.supports_images && messages_have_images(&request.messages);
        let affinity_id = request.session_id.as_deref().and_then(|id| prompt_cache_key(Some(id)));
        let make_request = |payload: Value| -> RequestFactory {
            let factory_inner = Arc::clone(&inner);
            let affinity_id = affinity_id.clone();
            Arc::new(move || {
                let inner = Arc::clone(&factory_inner);
                let payload = payload.clone();
                let affinity_id = affinity_id.clone();
                Box::pin(async move {
                    let auth = inner.settings.resolve_auth().await?;
                    let mut headers = http::header_map(&inner.settings.headers)?;
                    headers.extend(http::header_map(&auth.headers)?);
                    if !inner.compat.omit_authorization {
                        insert_default_header(&mut headers, "authorization", &format!("Bearer {}", auth.api_key));
                    }
                    if inner.compat.copilot_vision_header && has_images {
                        insert_default_header(&mut headers, "copilot-vision-request", "true");
                    }
                    if let (Some(name), Some(id)) = (inner.compat.session_affinity.header(), affinity_id) {
                        insert_default_header(&mut headers, name, &id);
                    }
                    let url = format!("{}{path}", inner.settings.base_url_for(&auth));
                    Ok(inner.client.post(url).headers(headers).json(&payload))
                })
            })
        };
        let route = self.huggingface.as_ref().and_then(|routes| routes.begin(&request));
        let pinned_request = route.as_ref().and_then(|route| route.pinned.as_ref()).map(|pin| {
            let mut pinned_payload = payload.clone();
            pinned_payload["model"] = Value::from(format!("{}:{pin}", request.model));
            make_request(pinned_payload)
        });
        let request_factory = make_request(payload);
        let call = Call {
            settings: Arc::clone(&inner.settings),
            api,
            model: request.model.clone(),
            mode,
            wire: Wire::Sse,
            request: request_factory,
            parser: Box::new(move || match inner.api {
                OpenAiApi::ChatCompletions => Parser::Chat(ChatParser::default()),
                OpenAiApi::Responses => Parser::Responses(ResponsesParser::new(ResponsesFlavor::OpenAi)),
            }),
        };
        if self.huggingface.is_none() {
            return driver::run(call, signal);
        }
        let checkpoint = route.as_ref().map(|route| route.routes.clone());
        let mut stream = driver::run_huggingface(call, signal, HuggingFaceCall { route, pinned_request });
        let Some(checkpoint) = checkpoint else { return stream };
        Box::pin(async_stream::stream! {
            while let Some(mut event) = stream.next().await {
                match &mut event {
                    Event::Done { message, .. } | Event::Error { error: message, .. } => checkpoint.checkpoint(message),
                    _ => {}
                }
                yield event;
            }
        })
    }
}

/// Either wire dialect behind one parser type.
#[derive(Debug)]
enum Parser {
    Chat(ChatParser),
    Responses(ResponsesParser),
}

impl StreamParser for Parser {
    fn event(&mut self, event: WireEvent, builder: &mut StreamBuilder, out: &mut Vec<Event>) -> Outcome {
        match self {
            Self::Chat(parser) => parser.event(event, builder, out),
            Self::Responses(parser) => parser.event(event, builder, out),
        }
    }

    fn end(&mut self, builder: &mut StreamBuilder, out: &mut Vec<Event>) -> Outcome {
        match self {
            Self::Chat(parser) => parser.end(builder, out),
            Self::Responses(parser) => parser.end(builder, out),
        }
    }
}

// ---------------------------------------------------------------------------
// Chat Completions payload
// ---------------------------------------------------------------------------

/// The Chat Completions request body.
pub fn chat_payload(request: &StreamRequest, compat: &OpenAiCompat, cache_key: Option<&str>) -> Value {
    let mut payload = Map::new();
    payload.insert("model".into(), Value::from(request.wire_model()));
    payload.insert("stream".into(), Value::Bool(true));
    let mut messages = Vec::new();
    if !request.system.is_empty() {
        messages.push(json!({"role": "system", "content": request.system}));
    }
    messages.extend(chat_messages(&request.messages, request.supports_images, compat));
    payload.insert("messages".into(), Value::Array(messages));
    if let Some(key) = cache_key {
        payload.insert("prompt_cache_key".into(), Value::from(key));
    }
    if compat.supports_usage_in_streaming {
        payload.insert("stream_options".into(), json!({"include_usage": true}));
    }
    if compat.supports_store {
        payload.insert("store".into(), Value::Bool(false));
    }
    if let Some(max_tokens) = request.max_tokens {
        let field = match compat.max_tokens_field {
            MaxTokensField::MaxTokens => "max_tokens",
            MaxTokensField::MaxCompletionTokens => "max_completion_tokens",
        };
        payload.insert(field.into(), Value::from(max_tokens));
    }
    if let Some(provider) = &compat.openrouter_provider {
        payload.insert("provider".into(), provider.clone());
    }
    apply_chat_reasoning(&mut payload, &request.reasoning, compat);
    if !request.tools.is_empty() {
        payload.insert("tools".into(), Value::Array(request.tools.iter().map(chat_tool).collect()));
        if compat.zai_tool_stream {
            payload.insert("tool_stream".into(), Value::Bool(true));
        }
    }
    Value::Object(payload)
}

/// The effort string of a request, if reasoning is on.
pub(crate) fn effort(reasoning: &Reasoning) -> Option<String> {
    match reasoning {
        Reasoning::Effort(effort) | Reasoning::Adaptive(effort) => Some(effort.to_ascii_lowercase()),
        Reasoning::Budget(_) => Some("high".to_owned()),
        Reasoning::Default | Reasoning::Off => None,
    }
}

fn apply_chat_reasoning(payload: &mut Map<String, Value>, reasoning: &Reasoning, compat: &OpenAiCompat) {
    if *reasoning == Reasoning::Default {
        return;
    }
    let effort = effort(reasoning);
    let enabled = effort.is_some();
    let thinking_type = if enabled { "enabled" } else { "disabled" };
    match compat.thinking_format {
        ThinkingFormat::Zai => {
            payload.insert("thinking".into(), json!({"type": thinking_type}));
            if let (true, Some(effort)) = (compat.supports_reasoning_effort, effort) {
                payload.insert("reasoning_effort".into(), Value::from(effort));
            }
        }
        ThinkingFormat::Qwen => {
            payload.insert("enable_thinking".into(), Value::Bool(enabled));
        }
        ThinkingFormat::QwenChatTemplate => {
            payload.insert("chat_template_kwargs".into(), json!({"enable_thinking": enabled, "preserve_thinking": true}));
        }
        ThinkingFormat::DeepSeek => {
            payload.insert("thinking".into(), json!({"type": thinking_type}));
            if let Some(effort) = effort {
                payload.insert("reasoning_effort".into(), Value::from(effort));
            }
        }
        ThinkingFormat::Together => {
            payload.insert("reasoning".into(), json!({"enabled": enabled}));
            if let Some(effort) = effort {
                payload.insert("reasoning_effort".into(), Value::from(effort));
            }
        }
        ThinkingFormat::OpenRouter => {
            let effort = effort.unwrap_or_else(|| "none".to_owned());
            payload.insert("reasoning".into(), json!({"effort": effort}));
        }
        ThinkingFormat::OpenAi => {
            if !compat.supports_reasoning_effort {
                return;
            }
            let value = effort.unwrap_or_else(|| "none".to_owned());
            if compat.reasoning_object {
                payload.insert("reasoning".into(), json!({"effort": value}));
            } else {
                payload.insert("reasoning_effort".into(), Value::from(value));
            }
        }
    }
}

fn chat_tool(tool: &ToolSpec) -> Value {
    json!({
        "type": "function",
        "function": {"name": tool.name, "description": tool.description, "parameters": tool.parameters},
    })
}

fn image_part(image: &ImageContent) -> Value {
    json!({"type": "image_url", "image_url": {"url": image_data_url(image)}})
}

/// Tau messages as Chat Completions messages.
///
/// Tool-result images cannot ride on a `tool` message, so they follow the tool results as one
/// user message.
pub fn chat_messages(messages: &[Message], supports_images: bool, compat: &OpenAiCompat) -> Vec<Value> {
    let mut converted = Vec::new();
    let mut pending_images: Vec<&ImageContent> = Vec::new();
    for message in messages {
        if !pending_images.is_empty() && !matches!(message, Message::ToolResult(_)) {
            converted.push(tool_image_message(&pending_images));
            pending_images.clear();
        }
        match message {
            Message::User(user) => {
                let (text, images) = user_text_and_images(&user.content, supports_images);
                if images.is_empty() {
                    converted.push(json!({"role": "user", "content": text}));
                } else {
                    let mut parts = Vec::new();
                    if !text.is_empty() {
                        parts.push(json!({"type": "text", "text": text}));
                    }
                    parts.extend(images.into_iter().map(image_part));
                    converted.push(json!({"role": "user", "content": parts}));
                }
            }
            Message::Assistant(assistant) => converted.push(chat_assistant(assistant, compat)),
            Message::ToolResult(result) => {
                let (text, images) = text_and_images(&result.content, supports_images, NON_VISION_TOOL_IMAGE_PLACEHOLDER);
                let content = if !text.is_empty() {
                    text
                } else if !images.is_empty() {
                    "(see attached image)".to_owned()
                } else {
                    "(no tool output)".to_owned()
                };
                converted.push(json!({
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
        converted.push(tool_image_message(&pending_images));
    }
    converted
}

fn tool_image_message(images: &[&ImageContent]) -> Value {
    let mut parts = vec![json!({"type": "text", "text": "Attached image(s) from tool result:"})];
    parts.extend(images.iter().map(|image| image_part(image)));
    json!({"role": "user", "content": parts})
}

fn chat_assistant(message: &AssistantMessage, compat: &OpenAiCompat) -> Value {
    let mut item = Map::new();
    item.insert("role".into(), Value::from("assistant"));
    let text = message.text();
    let tool_calls: Vec<Value> = message
        .tool_calls()
        .map(|call| {
            json!({
                "id": portable_tool_call_id(&call.id),
                "type": "function",
                "function": {
                    "name": call.name,
                    "arguments": serde_json::to_string(&call.arguments).unwrap_or_else(|_| "{}".into()),
                },
            })
        })
        .collect();
    if !text.is_empty() || tool_calls.is_empty() {
        item.insert("content".into(), Value::from(text));
    }
    let thinking: Vec<&crate::message::ThinkingContent> = message
        .content
        .iter()
        .filter_map(|block| match block {
            AssistantContent::Thinking(thinking) => Some(thinking),
            _ => None,
        })
        .collect();
    let field =
        thinking.first().and_then(|block| block.thinking_signature.as_deref()).filter(|field| matches!(*field, "reasoning_content" | "reasoning" | "thinking"));
    let thinking_text: String = thinking.iter().map(|block| block.thinking.as_str()).collect();
    match field {
        Some(field) => {
            item.insert(field.into(), Value::from(thinking_text));
        }
        None if compat.requires_reasoning_content => {
            item.insert("reasoning_content".into(), Value::from(thinking_text));
        }
        None => {}
    }
    if !tool_calls.is_empty() {
        item.insert("tool_calls".into(), Value::Array(tool_calls));
    }
    Value::Object(item)
}

// ---------------------------------------------------------------------------
// Chat Completions stream
// ---------------------------------------------------------------------------

/// Parser for Chat Completions SSE chunks.
#[derive(Debug, Default)]
pub struct ChatParser {
    finish_reason: Option<String>,
    usage: Option<Usage>,
    thinking_field_set: bool,
}

const THINKING_FIELDS: [&str; 3] = ["reasoning_content", "reasoning", "thinking"];

impl ChatParser {
    fn complete(&self) -> Outcome {
        Outcome::Complete { reason: DoneReason::from_provider(self.finish_reason.as_deref()), usage: self.usage.unwrap_or_default() }
    }
}

impl StreamParser for ChatParser {
    fn event(&mut self, event: WireEvent, builder: &mut StreamBuilder, out: &mut Vec<Event>) -> Outcome {
        let WireEvent::Sse(event) = event else { return Outcome::Continue };
        let data = event.data.trim();
        if data == "[DONE]" {
            return self.complete();
        }
        let chunk = match serde_json::from_str::<Value>(data) {
            Ok(Value::Object(chunk)) => chunk,
            _ => return Outcome::failed("Provider returned an invalid JSON chunk"),
        };
        if chunk.get("error").is_some_and(|error| !error.is_null()) {
            let message = error_detail(&Value::Object(chunk.clone())).unwrap_or_else(|| "Provider returned an error".to_owned());
            let code = chunk.get("error").and_then(|error| error.get("code")).and_then(Value::as_str);
            return Outcome::Failed { retryable: is_transient_stream_error(code, Some(&message)), message, details: Some(chunk) };
        }
        let chunk_usage = chunk.get("usage").and_then(Value::as_object);
        if let Some(usage) = chunk_usage {
            self.usage = Some(chat_usage(usage));
        }
        if let Some(model) = chunk.get("model").and_then(Value::as_str) {
            builder.set_response_model(Some(model.to_owned()));
        }
        if let Some(id) = chunk.get("id").and_then(Value::as_str) {
            builder.set_response_id(Some(id.to_owned()));
        }
        let Some(choice) = chunk.get("choices").and_then(Value::as_array).and_then(|choices| choices.first()).and_then(Value::as_object) else {
            return Outcome::Continue;
        };
        // Some servers (for example Moonshot) report usage on the choice instead.
        if chunk_usage.is_none()
            && let Some(usage) = choice.get("usage").and_then(Value::as_object)
        {
            self.usage = Some(chat_usage(usage));
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str).filter(|r| !r.is_empty()) {
            self.finish_reason = Some(reason.to_owned());
        }
        let Some(delta) = choice.get("delta").and_then(Value::as_object) else {
            return Outcome::Continue;
        };
        // A chunk can carry both fields; reasoning precedes the answer it leads to.
        for field in THINKING_FIELDS {
            if let Some(thinking) = delta.get(field).and_then(Value::as_str).filter(|t| !t.is_empty()) {
                builder.thinking_delta(thinking, out);
                if !self.thinking_field_set {
                    self.thinking_field_set = true;
                    builder.set_thinking_signature(field);
                }
                break;
            }
        }
        if let Some(text) = delta.get("content").and_then(Value::as_str) {
            builder.text_delta(text, out);
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for call in calls.iter().filter_map(Value::as_object) {
                let key = call.get("index").and_then(Value::as_u64).unwrap_or(0).to_string();
                let id = call.get("id").and_then(Value::as_str).unwrap_or_default();
                let function = call.get("function").and_then(Value::as_object);
                let name = function.and_then(|f| f.get("name")).and_then(Value::as_str).unwrap_or_default();
                builder.tool_call_start(&key, id, name, out);
                match function.and_then(|f| f.get("arguments")) {
                    Some(Value::String(arguments)) => builder.tool_call_delta(&key, arguments, out),
                    Some(arguments @ Value::Object(_)) => {
                        builder.tool_call_delta(&key, &arguments.to_string(), out);
                    }
                    _ => {}
                }
            }
        }
        Outcome::Continue
    }

    fn end(&mut self, _builder: &mut StreamBuilder, _out: &mut Vec<Event>) -> Outcome {
        // `[DONE]` is optional for some servers once a finish reason has arrived.
        if self.finish_reason.is_some() { self.complete() } else { Outcome::ended_early() }
    }
}

fn u64_field(object: &JsonObject, key: &str) -> Option<u64> {
    object.get(key).and_then(Value::as_u64)
}

/// Chat Completions usage. `cached_tokens` are cache reads; fresh input excludes cache traffic.
pub fn chat_usage(raw: &JsonObject) -> Usage {
    let prompt = u64_field(raw, "prompt_tokens").unwrap_or(0);
    let details = raw.get("prompt_tokens_details").and_then(Value::as_object);
    let cache_read = details.and_then(|details| u64_field(details, "cached_tokens")).or_else(|| u64_field(raw, "prompt_cache_hit_tokens")).unwrap_or(0);
    let cache_write = details.and_then(|details| u64_field(details, "cache_write_tokens")).unwrap_or(0);
    let reasoning = raw.get("completion_tokens_details").and_then(Value::as_object).map(|details| u64_field(details, "reasoning_tokens").unwrap_or(0));
    let mut usage = Usage {
        input: prompt.saturating_sub(cache_read + cache_write),
        output: u64_field(raw, "completion_tokens").unwrap_or(0),
        cache_read,
        cache_write,
        reasoning,
        ..Usage::default()
    };
    usage.recompute_total();
    usage
}

#[cfg(test)]
#[path = "huggingface_http.rs"]
mod huggingface_http;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{ContentBlock, TextContent, ThinkingContent, ToolCall, ToolResultMessage, UserMessage};
    use crate::sse::SseEvent;

    fn feed(parser: &mut ChatParser, builder: &mut StreamBuilder, chunks: &[&str]) -> (Vec<Event>, Outcome) {
        let mut out = Vec::new();
        let mut last = Outcome::Continue;
        for chunk in chunks {
            last = parser.event(WireEvent::Sse(SseEvent { event: None, data: (*chunk).to_owned() }), builder, &mut out);
        }
        (out, last)
    }

    #[test]
    fn interleaved_channels_and_tool_calls_with_late_empty_identity() {
        let mut parser = ChatParser::default();
        let mut builder = StreamBuilder::new("openai-completions", "p", "m", BlockMode::Channels);
        let (_, outcome) = feed(
            &mut parser,
            &mut builder,
            &[
                r#"{"choices":[{"delta":{"reasoning_content":"Let me ","content":"Sure"}}]}"#,
                r#"{"choices":[{"delta":{"reasoning_content":"think."}}]}"#,
                r#"{"choices":[{"delta":{"content":", reading."}}]}"#,
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read","arguments":"{\"pa"}}]}}]}"#,
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"","function":{"name":"","arguments":"th\":\"a\"}"}}]}}]}"#,
                r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
                r#"{"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":20,"prompt_tokens_details":{"cached_tokens":60},"completion_tokens_details":{"reasoning_tokens":5}}}"#,
                "[DONE]",
            ],
        );
        let Outcome::Complete { reason, usage } = outcome else { panic!("{outcome:?}") };
        assert_eq!(reason, DoneReason::ToolUse);
        assert_eq!((usage.input, usage.cache_read, usage.output, usage.reasoning), (40, 60, 20, Some(5)));
        let mut out = Vec::new();
        builder.finish(reason, usage, &mut out);
        let Some(Event::Done { message, .. }) = out.last() else { panic!() };
        assert_eq!(message.thinking_text(), "Let me think.");
        assert_eq!(message.text(), "Sure, reading.");
        let call = message.tool_calls().next().unwrap();
        assert_eq!((call.id.as_str(), call.name.as_str()), ("call_1", "read"));
        assert_eq!(call.arguments["path"], "a");
        let AssistantContent::Thinking(thinking) = &message.content[0] else { panic!() };
        assert_eq!(thinking.thinking_signature.as_deref(), Some("reasoning_content"));
    }

    #[test]
    fn end_without_done_or_finish_reason_is_an_incomplete_stream() {
        let mut parser = ChatParser::default();
        let mut builder = StreamBuilder::new("a", "p", "m", BlockMode::Channels);
        feed(&mut parser, &mut builder, &[r#"{"choices":[{"delta":{"content":"cut"}}]}"#]);
        let outcome = parser.end(&mut builder, &mut Vec::new());
        assert!(matches!(outcome, Outcome::Failed { retryable: true, .. }), "{outcome:?}");

        let mut parser = ChatParser::default();
        feed(&mut parser, &mut builder, &[r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#]);
        assert!(matches!(parser.end(&mut builder, &mut Vec::new()), Outcome::Complete { .. }));
    }

    #[test]
    fn error_chunks_fail_and_transient_ones_may_retry() {
        let mut parser = ChatParser::default();
        let mut builder = StreamBuilder::new("a", "p", "m", BlockMode::Channels);
        let (_, outcome) = feed(&mut parser, &mut builder, &[r#"{"error":{"message":"Server overloaded","code":"overloaded"}}"#]);
        let Outcome::Failed { message, retryable, .. } = outcome else { panic!() };
        assert_eq!(message, "Server overloaded");
        assert!(retryable);
        let (_, outcome) = feed(&mut parser, &mut builder, &["not json"]);
        assert!(matches!(outcome, Outcome::Failed { retryable: false, .. }));
    }

    fn request_with(messages: Vec<Message>) -> StreamRequest {
        StreamRequest {
            model: "gpt-x".into(),
            system: "sys".into(),
            messages,
            tools: vec![ToolSpec { name: "read".into(), description: "Read".into(), parameters: JsonObject::new() }],
            max_tokens: Some(1000),
            ..Default::default()
        }
    }

    #[test]
    fn payload_carries_messages_tools_and_limits() {
        let mut assistant = AssistantMessage::new("openai-completions", "p", "m");
        assistant.content.push(ThinkingContent { thinking: "hm".into(), thinking_signature: Some("reasoning".into()), redacted: false }.into());
        assistant.content.push(ToolCall::new("call|item", "read", JsonObject::new()).into());
        let mut result = ToolResultMessage::new("call|item", "read", vec![ContentBlock::text("ok"), ContentBlock::image("AA", "image/png")], false);
        result.timestamp = 1;
        let request = StreamRequest {
            supports_images: true,
            ..request_with(vec![UserMessage::new("hi").into(), assistant.into(), result.into(), UserMessage::new("next").into()])
        };
        let payload = chat_payload(&request, &OpenAiCompat::default(), Some("sess"));
        assert_eq!(payload["max_completion_tokens"], 1000);
        assert_eq!(payload["store"], false);
        assert_eq!(payload["prompt_cache_key"], "sess");
        assert_eq!(payload["stream_options"]["include_usage"], true);
        let messages = payload["messages"].as_array().unwrap();
        assert_eq!(messages[0], json!({"role": "system", "content": "sys"}));
        let assistant = &messages[2];
        assert!(assistant.get("content").is_none());
        assert_eq!(assistant["reasoning"], "hm");
        let call_id = assistant["tool_calls"][0]["id"].as_str().unwrap();
        assert!(call_id.starts_with("tc_"));
        assert_eq!(messages[3]["tool_call_id"], call_id);
        assert_eq!(messages[3]["content"], "ok");
        assert_eq!(messages[4]["content"][1]["image_url"]["url"], "data:image/png;base64,AA");
        assert_eq!(messages[5]["content"], "next");
        assert_eq!(payload["tools"][0]["function"]["name"], "read");
    }

    #[test]
    fn text_only_models_get_image_placeholders() {
        let user = UserMessage::new(vec![ContentBlock::text("see"), ContentBlock::image("AA", "image/png")]);
        let payload = chat_payload(&request_with(vec![user.into()]), &OpenAiCompat::default(), None);
        let content = payload["messages"][1]["content"].as_str().unwrap();
        assert!(content.starts_with("see\n(image omitted"));
    }

    #[test]
    fn reasoning_formats() {
        let request = |reasoning| StreamRequest { reasoning, ..request_with(Vec::new()) };
        let effort = Reasoning::Effort("High".into());
        let compat = OpenAiCompat::default();
        assert_eq!(chat_payload(&request(effort.clone()), &compat, None)["reasoning_effort"], "high");
        assert_eq!(chat_payload(&request(Reasoning::Off), &compat, None)["reasoning_effort"], "none");
        assert!(chat_payload(&request(Reasoning::Default), &compat, None).get("reasoning_effort").is_none());
        let zai = OpenAiCompat { thinking_format: ThinkingFormat::Zai, supports_reasoning_effort: false, ..OpenAiCompat::default() };
        let payload = chat_payload(&request(effort.clone()), &zai, None);
        assert_eq!(payload["thinking"]["type"], "enabled");
        assert!(payload.get("reasoning_effort").is_none());
        let qwen = OpenAiCompat { thinking_format: ThinkingFormat::QwenChatTemplate, ..OpenAiCompat::default() };
        assert_eq!(chat_payload(&request(Reasoning::Off), &qwen, None)["chat_template_kwargs"]["enable_thinking"], false);
        let router = OpenAiCompat { thinking_format: ThinkingFormat::OpenRouter, ..OpenAiCompat::default() };
        assert_eq!(chat_payload(&request(effort), &router, None)["reasoning"]["effort"], "high");
        assert!(chat_payload(&request(Reasoning::Default), &zai, None).get("thinking").is_none());
    }

    #[test]
    fn deepseek_gets_reasoning_content_on_every_assistant_turn() {
        let mut assistant = AssistantMessage::new("a", "p", "m");
        assistant.content.push(TextContent::new("answer").into());
        let compat = OpenAiCompat { requires_reasoning_content: true, ..OpenAiCompat::default() };
        let payload = chat_payload(&request_with(vec![assistant.into()]), &compat, None);
        assert_eq!(payload["messages"][1]["reasoning_content"], "");
    }

    #[test]
    fn api_inference_and_urls() {
        assert_eq!(OpenAiApi::infer("gpt-5.5"), OpenAiApi::Responses);
        assert_eq!(OpenAiApi::infer("GPT-5.1-codex-mini"), OpenAiApi::Responses);
        assert_eq!(OpenAiApi::infer("gpt-4.1"), OpenAiApi::ChatCompletions);
        assert!(is_direct_openai_url("https://api.openai.com/v1"));
        assert!(!is_direct_openai_url("https://openrouter.ai/api/v1"));
        assert_eq!(prompt_cache_key(Some(&"x".repeat(80))).unwrap().len(), 64);
        assert_eq!(prompt_cache_key(Some("")), None);
    }
}
