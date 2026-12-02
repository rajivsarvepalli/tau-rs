//! Provider-neutral content blocks, messages and usage accounting.
//!
//! These are Tau's Pi-compatible wire shapes. JSON uses camelCase field names, and every block
//! and message carries its own discriminator (`type` for content, `role` for messages), so a
//! value serializes the same way whether it stands alone or sits inside a union.

use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

/// A JSON object with insertion order preserved.
pub type JsonObject = Map<String, Value>;

/// Current Unix time in milliseconds.
pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)).unwrap_or(0)
}

/// Implements `Serialize` for a union whose members already carry their own discriminator.
///
/// Each variant wraps one struct that serializes its own `type` or `role` tag, so the union
/// writes exactly what the member writes. Deserialization uses serde's internal tagging.
#[macro_export]
macro_rules! serialize_as_member {
    ($union:ident { $($variant:ident),+ $(,)? }) => {
        impl ::serde::Serialize for $union {
            fn serialize<S: ::serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                match self {
                    $(Self::$variant(member) => ::serde::Serialize::serialize(member, serializer),)+
                }
            }
        }
    };
}

// ---------------------------------------------------------------------------
// Usage
// ---------------------------------------------------------------------------

/// Billed response cost in USD.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct UsageCost {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub total: f64,
}

/// Provider-reported token usage for one assistant response.
///
/// `input` is fresh (uncached) input. `cache_write_1h` and `reasoning` are `None` when the
/// provider did not report them, which is different from reporting zero.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    #[serde(rename = "cacheWrite1H", skip_serializing_if = "Option::is_none")]
    pub cache_write_1h: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<u64>,
    pub total_tokens: u64,
    pub cost: UsageCost,
}

impl Usage {
    /// Tokens the provider processed as prompt: fresh input plus cache reads and writes.
    pub fn prompt_tokens(&self) -> u64 {
        self.input + self.cache_read + self.cache_write
    }

    /// Recompute `total_tokens` from the four billed token classes.
    pub fn recompute_total(&mut self) {
        self.total_tokens = self.input + self.output + self.cache_read + self.cache_write;
    }

    /// True when the provider reported no tokens at all.
    pub fn is_empty(&self) -> bool {
        self.input == 0 && self.output == 0 && self.cache_read == 0 && self.cache_write == 0
    }

    /// Field-wise total of several requests. Optional fields stay `None` unless reported once.
    pub fn sum<'a>(usages: impl IntoIterator<Item = &'a Usage>) -> Usage {
        let mut total = Usage::default();
        for usage in usages {
            total.add(usage);
        }
        total
    }

    /// Add another request's usage to this one.
    pub fn add(&mut self, other: &Usage) {
        fn add_optional(target: &mut Option<u64>, value: Option<u64>) {
            if let Some(value) = value {
                *target = Some(target.unwrap_or(0) + value);
            }
        }
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
        add_optional(&mut self.cache_write_1h, other.cache_write_1h);
        add_optional(&mut self.reasoning, other.reasoning);
        self.total_tokens += other.total_tokens;
        self.cost.input += other.cost.input;
        self.cost.output += other.cost.output;
        self.cost.cache_read += other.cost.cache_read;
        self.cost.cache_write += other.cost.cache_write;
        self.cost.total += other.cost.total;
    }
}

/// Monotonic request durations for one assistant response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResponseTiming {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_to_first_output_ms: Option<u64>,
    #[serde(default)]
    pub total_duration_ms: u64,
}

// ---------------------------------------------------------------------------
// Content blocks
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "type", rename = "text", rename_all = "camelCase")]
pub struct TextContent {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_signature: Option<String>,
}

impl TextContent {
    pub fn new(text: impl Into<String>) -> Self {
        Self { text: text.into(), text_signature: None }
    }
}

/// Model reasoning. `thinking_signature` is opaque provider-owned replay state.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "type", rename = "thinking", rename_all = "camelCase")]
pub struct ThinkingContent {
    pub thinking: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_signature: Option<String>,
    /// The provider returned this block encrypted; `thinking` is empty.
    #[serde(default, skip_serializing_if = "is_false")]
    pub redacted: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl ThinkingContent {
    pub fn new(thinking: impl Into<String>) -> Self {
        Self { thinking: thinking.into(), thinking_signature: None, redacted: false }
    }
}

/// A base64-encoded image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename = "image", rename_all = "camelCase")]
pub struct ImageContent {
    pub data: String,
    pub mime_type: String,
}

/// A tool call requested by the assistant.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(tag = "type", rename = "toolCall", rename_all = "camelCase")]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub arguments: JsonObject,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_signature: Option<String>,
}

impl ToolCall {
    pub fn new(id: impl Into<String>, name: impl Into<String>, arguments: JsonObject) -> Self {
        Self { id: id.into(), name: name.into(), arguments, thought_signature: None }
    }
}

/// Content that flows into a model: user input, tool results, custom messages.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "type")]
pub enum ContentBlock {
    #[serde(rename = "text")]
    Text(TextContent),
    #[serde(rename = "image")]
    Image(ImageContent),
}
serialize_as_member!(ContentBlock { Text, Image });

impl ContentBlock {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text(TextContent::new(text))
    }

    pub fn image(data: impl Into<String>, mime_type: impl Into<String>) -> Self {
        Self::Image(ImageContent { data: data.into(), mime_type: mime_type.into() })
    }
}

impl From<TextContent> for ContentBlock {
    fn from(block: TextContent) -> Self {
        Self::Text(block)
    }
}

/// One ordered block of an assistant response.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type")]
pub enum AssistantContent {
    #[serde(rename = "text")]
    Text(TextContent),
    #[serde(rename = "thinking")]
    Thinking(ThinkingContent),
    #[serde(rename = "toolCall")]
    ToolCall(ToolCall),
}
serialize_as_member!(AssistantContent { Text, Thinking, ToolCall });

impl From<TextContent> for AssistantContent {
    fn from(block: TextContent) -> Self {
        Self::Text(block)
    }
}

impl From<ThinkingContent> for AssistantContent {
    fn from(block: ThinkingContent) -> Self {
        Self::Thinking(block)
    }
}

impl From<ToolCall> for AssistantContent {
    fn from(call: ToolCall) -> Self {
        Self::ToolCall(call)
    }
}

/// Visible text of a block list: the text blocks joined, images skipped.
pub fn blocks_text(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            ContentBlock::Image(_) => None,
        })
        .collect()
}

/// The images of a block list, in order.
pub fn blocks_images(blocks: &[ContentBlock]) -> Vec<&ImageContent> {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Image(image) => Some(image),
            ContentBlock::Text(_) => None,
        })
        .collect()
}

/// User-authored content: plain text, or text and image blocks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum UserContent {
    Text(String),
    Blocks(Vec<ContentBlock>),
}

impl UserContent {
    pub fn text(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::Blocks(blocks) => blocks_text(blocks),
        }
    }

    pub fn images(&self) -> Vec<&ImageContent> {
        match self {
            Self::Text(_) => Vec::new(),
            Self::Blocks(blocks) => blocks_images(blocks),
        }
    }

    pub fn has_images(&self) -> bool {
        matches!(self, Self::Blocks(blocks) if blocks.iter().any(|b| matches!(b, ContentBlock::Image(_))))
    }
}

impl Default for UserContent {
    fn default() -> Self {
        Self::Text(String::new())
    }
}

impl From<&str> for UserContent {
    fn from(text: &str) -> Self {
        Self::Text(text.to_owned())
    }
}

impl From<String> for UserContent {
    fn from(text: String) -> Self {
        Self::Text(text)
    }
}

impl From<Vec<ContentBlock>> for UserContent {
    fn from(blocks: Vec<ContentBlock>) -> Self {
        Self::Blocks(blocks)
    }
}

/// Accept either a block array or a bare string (the legacy and convenience shape).
fn blocks_or_string<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + From<TextContent>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Shape<T> {
        Text(String),
        Blocks(Vec<T>),
        Missing(()),
    }
    Ok(match Shape::<T>::deserialize(deserializer)? {
        Shape::Text(text) if text.is_empty() => Vec::new(),
        Shape::Text(text) => vec![T::from(TextContent::new(text))],
        Shape::Blocks(blocks) => blocks,
        Shape::Missing(()) => Vec::new(),
    })
}

// ---------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "role", rename = "user", rename_all = "camelCase")]
pub struct UserMessage {
    pub content: UserContent,
    #[serde(default = "now_ms")]
    pub timestamp: i64,
}

impl UserMessage {
    pub fn new(content: impl Into<UserContent>) -> Self {
        Self { content: content.into(), timestamp: now_ms() }
    }

    pub fn text(&self) -> String {
        self.content.text()
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantDiagnosticError {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack: Option<String>,
    /// A string or integer code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<Value>,
}

/// Structured, secret-free detail attached to an assistant message (usually a failure).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantMessageDiagnostic {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default = "now_ms")]
    pub timestamp: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<AssistantDiagnosticError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<JsonObject>,
}

impl AssistantMessageDiagnostic {
    pub fn new(kind: impl Into<String>, details: Option<JsonObject>) -> Self {
        Self { kind: kind.into(), timestamp: now_ms(), error: None, details }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum StopReason {
    #[default]
    #[serde(rename = "stop")]
    Stop,
    #[serde(rename = "length")]
    Length,
    #[serde(rename = "toolUse")]
    ToolUse,
    #[serde(rename = "error")]
    Error,
    #[serde(rename = "aborted")]
    Aborted,
}

impl StopReason {
    /// True for the two reasons that end a run without a usable response.
    pub fn is_failure(self) -> bool {
        matches!(self, Self::Error | Self::Aborted)
    }
}

fn unknown() -> String {
    "unknown".to_owned()
}

/// An assistant response: ordered text, thinking and tool-call blocks plus response metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename = "assistant", rename_all = "camelCase")]
pub struct AssistantMessage {
    #[serde(default, deserialize_with = "blocks_or_string")]
    pub content: Vec<AssistantContent>,
    #[serde(default = "unknown")]
    pub api: String,
    /// Tau's configured provider name.
    #[serde(default = "unknown")]
    pub provider: String,
    #[serde(default = "unknown")]
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_model: Option<String>,
    /// The backend that actually served the request, when a gateway reports one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<Vec<AssistantMessageDiagnostic>>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub usage: Usage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing: Option<ResponseTiming>,
    #[serde(default)]
    pub stop_reason: StopReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    #[serde(default = "now_ms")]
    pub timestamp: i64,
}

fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

impl Default for AssistantMessage {
    fn default() -> Self {
        Self {
            content: Vec::new(),
            api: unknown(),
            provider: unknown(),
            model: unknown(),
            response_model: None,
            response_provider: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            timing: None,
            stop_reason: StopReason::Stop,
            error_message: None,
            timestamp: now_ms(),
        }
    }
}

impl AssistantMessage {
    /// An empty response attributed to one API, provider and model.
    pub fn new(api: impl Into<String>, provider: impl Into<String>, model: impl Into<String>) -> Self {
        Self { api: api.into(), provider: provider.into(), model: model.into(), ..Self::default() }
    }

    /// A text-only response, mostly useful in tests and fakes.
    pub fn from_text(text: impl Into<String>) -> Self {
        let text = text.into();
        let content = if text.is_empty() { Vec::new() } else { vec![TextContent::new(text).into()] };
        Self { content, ..Self::default() }
    }

    /// A failed response with no content.
    pub fn failure(model: impl Into<String>, reason: StopReason, message: impl Into<String>) -> Self {
        Self { model: model.into(), stop_reason: reason, error_message: Some(message.into()), ..Self::default() }
    }

    /// All text blocks joined in order.
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|block| match block {
                AssistantContent::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect()
    }

    /// All thinking blocks joined in order.
    pub fn thinking_text(&self) -> String {
        self.content
            .iter()
            .filter_map(|block| match block {
                AssistantContent::Thinking(thinking) => Some(thinking.thinking.as_str()),
                _ => None,
            })
            .collect()
    }

    /// The tool calls of this response, in order.
    pub fn tool_calls(&self) -> impl Iterator<Item = &ToolCall> {
        self.content.iter().filter_map(|block| match block {
            AssistantContent::ToolCall(call) => Some(call),
            _ => None,
        })
    }

    pub fn has_tool_calls(&self) -> bool {
        self.tool_calls().next().is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename = "toolResult", rename_all = "camelCase")]
pub struct ToolResultMessage {
    pub tool_call_id: String,
    pub tool_name: String,
    #[serde(default, deserialize_with = "blocks_or_string")]
    pub content: Vec<ContentBlock>,
    /// Structured data for frontends (for example an edit's patch). Never sent to the model.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub details: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added_tool_names: Option<Vec<String>>,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default = "now_ms")]
    pub timestamp: i64,
}

impl ToolResultMessage {
    pub fn new(tool_call_id: impl Into<String>, tool_name: impl Into<String>, content: Vec<ContentBlock>, is_error: bool) -> Self {
        Self {
            tool_call_id: tool_call_id.into(),
            tool_name: tool_name.into(),
            content,
            details: Value::Null,
            added_tool_names: None,
            is_error,
            timestamp: now_ms(),
        }
    }

    /// An error result carrying one line of text.
    pub fn error(tool_call_id: impl Into<String>, tool_name: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(tool_call_id, tool_name, vec![ContentBlock::text(message)], true)
    }

    pub fn text(&self) -> String {
        blocks_text(&self.content)
    }
}

/// A message a model provider understands.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "role")]
pub enum Message {
    #[serde(rename = "user")]
    User(UserMessage),
    #[serde(rename = "assistant")]
    Assistant(AssistantMessage),
    #[serde(rename = "toolResult")]
    ToolResult(ToolResultMessage),
}
serialize_as_member!(Message { User, Assistant, ToolResult });

impl Message {
    pub fn timestamp(&self) -> i64 {
        match self {
            Self::User(message) => message.timestamp,
            Self::Assistant(message) => message.timestamp,
            Self::ToolResult(message) => message.timestamp,
        }
    }

    /// The user-visible text of the message.
    pub fn text(&self) -> String {
        match self {
            Self::User(message) => message.text(),
            Self::Assistant(message) => message.text(),
            Self::ToolResult(message) => message.text(),
        }
    }
}

impl From<UserMessage> for Message {
    fn from(message: UserMessage) -> Self {
        Self::User(message)
    }
}

impl From<AssistantMessage> for Message {
    fn from(message: AssistantMessage) -> Self {
        Self::Assistant(message)
    }
}

impl From<ToolResultMessage> for Message {
    fn from(message: ToolResultMessage) -> Self {
        Self::ToolResult(message)
    }
}

/// True when any user message or tool result in `messages` carries an image.
pub fn messages_have_images(messages: &[Message]) -> bool {
    messages.iter().any(|message| match message {
        Message::User(user) => user.content.has_images(),
        Message::ToolResult(result) => result.content.iter().any(|block| matches!(block, ContentBlock::Image(_))),
        Message::Assistant(_) => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn blocks_carry_their_type_alone_and_in_unions() {
        let block = TextContent::new("hi");
        assert_eq!(serde_json::to_value(&block).unwrap(), json!({"type": "text", "text": "hi"}));
        let union: AssistantContent = block.into();
        assert_eq!(serde_json::to_value(&union).unwrap(), json!({"type": "text", "text": "hi"}));
        let parsed: AssistantContent = serde_json::from_value(json!({
            "type": "toolCall", "id": "c1", "name": "read", "arguments": {"path": "a"}
        }))
        .unwrap();
        assert!(matches!(parsed, AssistantContent::ToolCall(call) if call.name == "read"));
    }

    #[test]
    fn assistant_message_round_trips_in_wire_shape() {
        let mut message = AssistantMessage::new("anthropic-messages", "anthropic", "claude");
        message.timestamp = 5;
        message.content.push(ThinkingContent::new("hm").into());
        message.content.push(TextContent::new("done").into());
        message.usage.cache_write_1h = Some(3);
        let value = serde_json::to_value(&message).unwrap();
        assert_eq!(value["role"], "assistant");
        assert_eq!(value["stopReason"], "stop");
        assert_eq!(value["usage"]["cacheWrite1H"], 3);
        assert_eq!(value["usage"]["totalTokens"], 0);
        assert!(value.get("errorMessage").is_none());
        let back: AssistantMessage = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(back, message);
        let union: Message = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(&union).unwrap(), value);
    }

    #[test]
    fn string_content_is_accepted_for_assistant_and_tool_result() {
        let assistant: AssistantMessage = serde_json::from_value(json!({"role": "assistant", "content": "hello", "usage": null})).unwrap();
        assert_eq!(assistant.text(), "hello");
        let result: ToolResultMessage = serde_json::from_value(json!({
            "role": "toolResult", "toolCallId": "c1", "toolName": "bash", "content": ""
        }))
        .unwrap();
        assert!(result.content.is_empty());
        assert!(!result.is_error);
    }

    #[test]
    fn user_content_is_text_or_blocks() {
        let text: UserMessage = serde_json::from_value(json!({"role": "user", "content": "hi", "timestamp": 1})).unwrap();
        assert_eq!(text.text(), "hi");
        let blocks: UserMessage = serde_json::from_value(json!({
            "role": "user", "timestamp": 1,
            "content": [{"type": "text", "text": "see"}, {"type": "image", "data": "AA", "mimeType": "image/png"}]
        }))
        .unwrap();
        assert_eq!(blocks.text(), "see");
        assert!(blocks.content.has_images());
        assert!(messages_have_images(&[Message::User(blocks)]));
    }

    #[test]
    fn usage_sum_keeps_unreported_fields_absent() {
        let a = Usage { input: 1, output: 2, total_tokens: 3, ..Usage::default() };
        let b = Usage { input: 10, reasoning: Some(4), total_tokens: 10, ..Usage::default() };
        let total = Usage::sum([&a, &b]);
        assert_eq!(total.input, 11);
        assert_eq!(total.reasoning, Some(4));
        assert_eq!(total.cache_write_1h, None);
        assert_eq!(total.total_tokens, 13);
    }

    #[test]
    fn unknown_role_is_a_clear_error() {
        let error = serde_json::from_value::<Message>(json!({"role": "system", "content": "x"})).unwrap_err().to_string();
        assert!(error.contains("system"), "{error}");
    }
}
