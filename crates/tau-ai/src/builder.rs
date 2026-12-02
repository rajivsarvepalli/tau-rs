//! Builds a canonical assistant stream from what a provider reports.
//!
//! Adapters translate their wire format into calls such as "a text fragment arrived", "tool call
//! `k` got more argument JSON" or "the response finished". The builder owns the block
//! bookkeeping, so every adapter emits the same correctly indexed sequence of events and none of
//! them tracks `content_index` by hand.
//!
//! Every method appends the events it produces to `out`; the adapter yields them in order.

use std::collections::HashMap;
use std::sync::Arc;

use crate::event::{AssistantMessageEvent as Event, DoneReason, ErrorReason};
use crate::json::{parse_arguments, parse_partial_object};
use crate::message::{AssistantContent, AssistantMessage, AssistantMessageDiagnostic, JsonObject, StopReason, TextContent, ThinkingContent, ToolCall, Usage};

/// Error text of an aborted response.
pub const ABORTED_MESSAGE: &str = "Operation aborted";

/// Arguments shorter than this are re-parsed for the live snapshot on every delta.
const EAGER_PARTIAL_PARSE_BYTES: usize = 4096;
/// Longer arguments are re-parsed after this many new bytes, to keep long writes linear.
const PARTIAL_PARSE_STEP_BYTES: usize = 2048;

/// How text and thinking blocks relate when a provider switches between them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockMode {
    /// A switch from text to thinking (or back) ends the open block and starts a new one.
    Sequential,
    /// Text and thinking are independent channels: each keeps one block open until a tool call
    /// or the end of the response. Chat Completions providers interleave the two fields.
    Channels,
}

#[derive(Debug)]
struct ToolState {
    content_index: usize,
    arguments: String,
    parsed_len: usize,
    ended: bool,
}

/// Assembles one assistant response and the events that describe it.
#[derive(Debug)]
pub struct StreamBuilder {
    message: Arc<AssistantMessage>,
    mode: BlockMode,
    started: bool,
    open_text: Option<usize>,
    open_thinking: Option<usize>,
    tools: Vec<ToolState>,
    tool_keys: HashMap<String, usize>,
    has_output: bool,
}

/// A fresh, unique tool-call id for providers that do not supply one.
pub fn generated_tool_call_id() -> String {
    let id = uuid::Uuid::new_v4().simple().to_string();
    format!("call_{}", &id[..24])
}

impl StreamBuilder {
    pub fn new(api: &str, provider: &str, model: &str, mode: BlockMode) -> Self {
        Self {
            message: Arc::new(AssistantMessage::new(api, provider, model)),
            mode,
            started: false,
            open_text: None,
            open_thinking: None,
            tools: Vec::new(),
            tool_keys: HashMap::new(),
            has_output: false,
        }
    }

    /// True once any text, thinking or tool call has streamed. A failed attempt with output is
    /// never retried, so visible output and tool calls are not duplicated.
    pub fn has_output(&self) -> bool {
        self.has_output
    }

    /// The message assembled so far.
    pub fn message(&self) -> &AssistantMessage {
        &self.message
    }

    fn edit(&mut self) -> &mut AssistantMessage {
        Arc::make_mut(&mut self.message)
    }

    fn snapshot(&self) -> Arc<AssistantMessage> {
        Arc::clone(&self.message)
    }

    fn push_block(&mut self, block: AssistantContent) -> usize {
        let message = self.edit();
        message.content.push(block);
        message.content.len() - 1
    }

    /// Emit `start` once.
    pub fn start(&mut self, out: &mut Vec<Event>) {
        if !self.started {
            self.started = true;
            out.push(Event::Start { partial: self.snapshot() });
        }
    }

    pub fn set_response_provider(&mut self, value: Option<String>) {
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            self.edit().response_provider = Some(value);
        }
    }

    pub fn set_response_id(&mut self, value: Option<String>) {
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            self.edit().response_id = Some(value);
        }
    }

    pub fn set_response_model(&mut self, value: Option<String>) {
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            self.edit().response_model = Some(value);
        }
    }

    pub fn add_diagnostic(&mut self, diagnostic: AssistantMessageDiagnostic) {
        self.edit().diagnostics.get_or_insert_with(Vec::new).push(diagnostic);
    }

    // -- text and thinking ------------------------------------------------------------------

    pub fn text_delta(&mut self, delta: &str, out: &mut Vec<Event>) {
        if delta.is_empty() {
            return;
        }
        self.start(out);
        let index = match self.open_text {
            Some(index) => index,
            None => {
                if self.mode == BlockMode::Sequential {
                    self.end_thinking(out);
                }
                let index = self.push_block(TextContent::default().into());
                self.open_text = Some(index);
                out.push(Event::TextStart { content_index: index, partial: self.snapshot() });
                index
            }
        };
        if let Some(AssistantContent::Text(block)) = self.edit().content.get_mut(index) {
            block.text.push_str(delta);
        }
        self.has_output = true;
        out.push(Event::TextDelta { content_index: index, delta: delta.to_owned(), partial: self.snapshot() });
    }

    pub fn thinking_delta(&mut self, delta: &str, out: &mut Vec<Event>) {
        if delta.is_empty() {
            return;
        }
        self.start(out);
        let index = match self.open_thinking {
            Some(index) => index,
            None => {
                if self.mode == BlockMode::Sequential {
                    self.end_text(out);
                }
                let index = self.push_block(ThinkingContent::default().into());
                self.open_thinking = Some(index);
                out.push(Event::ThinkingStart { content_index: index, partial: self.snapshot() });
                index
            }
        };
        if let Some(AssistantContent::Thinking(block)) = self.edit().content.get_mut(index) {
            block.thinking.push_str(delta);
        }
        self.has_output = true;
        out.push(Event::ThinkingDelta { content_index: index, delta: delta.to_owned(), partial: self.snapshot() });
    }

    /// Append a complete thinking block in one step: reasoning that arrives whole, encrypted
    /// reasoning with no visible text, or redacted thinking.
    pub fn thinking_block(&mut self, block: ThinkingContent, out: &mut Vec<Event>) {
        self.start(out);
        self.end_open_blocks(out);
        let content = block.thinking.clone();
        let index = self.push_block(block.into());
        self.has_output = true;
        out.push(Event::ThinkingStart { content_index: index, partial: self.snapshot() });
        out.push(Event::ThinkingEnd { content_index: index, content, partial: self.snapshot() });
    }

    fn last_index(&self, matches: impl Fn(&AssistantContent) -> bool) -> Option<usize> {
        self.message.content.iter().rposition(matches)
    }

    /// Replace the replay signature of the open thinking block, or else of the last one.
    pub fn set_thinking_signature(&mut self, signature: impl Into<String>) {
        let index = self.open_thinking.or_else(|| self.last_index(|block| matches!(block, AssistantContent::Thinking(_))));
        if let Some(index) = index
            && let Some(AssistantContent::Thinking(block)) = self.edit().content.get_mut(index)
        {
            block.thinking_signature = Some(signature.into());
        }
    }

    /// Append to the replay signature of the open thinking block (Anthropic streams it).
    pub fn append_thinking_signature(&mut self, fragment: &str) {
        let index = self.open_thinking.or_else(|| self.last_index(|block| matches!(block, AssistantContent::Thinking(_))));
        if let Some(index) = index
            && let Some(AssistantContent::Thinking(block)) = self.edit().content.get_mut(index)
        {
            block.thinking_signature.get_or_insert_with(String::new).push_str(fragment);
        }
    }

    /// Set the replay signature of the open text block, or else of the last one.
    pub fn set_text_signature(&mut self, signature: impl Into<String>) {
        let index = self.open_text.or_else(|| self.last_index(|block| matches!(block, AssistantContent::Text(_))));
        if let Some(index) = index
            && let Some(AssistantContent::Text(block)) = self.edit().content.get_mut(index)
        {
            block.text_signature = Some(signature.into());
        }
    }

    fn end_text(&mut self, out: &mut Vec<Event>) {
        if let Some(index) = self.open_text.take() {
            let content = match self.message.content.get(index) {
                Some(AssistantContent::Text(block)) => block.text.clone(),
                _ => String::new(),
            };
            out.push(Event::TextEnd { content_index: index, content, partial: self.snapshot() });
        }
    }

    fn end_thinking(&mut self, out: &mut Vec<Event>) {
        if let Some(index) = self.open_thinking.take() {
            let content = match self.message.content.get(index) {
                Some(AssistantContent::Thinking(block)) => block.thinking.clone(),
                _ => String::new(),
            };
            out.push(Event::ThinkingEnd { content_index: index, content, partial: self.snapshot() });
        }
    }

    /// End the open text and thinking blocks, lowest index first. The next fragment of either
    /// kind starts a new block. Adapters call this when the provider marks a block boundary.
    pub fn end_open_blocks(&mut self, out: &mut Vec<Event>) {
        match (self.open_text, self.open_thinking) {
            (Some(text), Some(thinking)) if thinking < text => {
                self.end_thinking(out);
                self.end_text(out);
            }
            _ => {
                self.end_text(out);
                self.end_thinking(out);
            }
        }
    }

    // -- tool calls -------------------------------------------------------------------------

    /// Start tool call `key` (the provider's index or item id), or update its id and name.
    ///
    /// Empty `id` or `name` never overwrite known values: some servers send them only in the
    /// first fragment and empty strings afterwards.
    pub fn tool_call_start(&mut self, key: &str, id: &str, name: &str, out: &mut Vec<Event>) {
        if let Some(&slot) = self.tool_keys.get(key) {
            self.update_tool_identity(slot, id, name);
            return;
        }
        self.start(out);
        self.end_open_blocks(out);
        let call = ToolCall::new(id, name, JsonObject::new());
        let content_index = self.push_block(call.into());
        self.tools.push(ToolState { content_index, arguments: String::new(), parsed_len: 0, ended: false });
        self.tool_keys.insert(key.to_owned(), self.tools.len() - 1);
        self.has_output = true;
        out.push(Event::ToolCallStart { content_index, tool_call_id: id.to_owned(), tool_name: name.to_owned(), partial: self.snapshot() });
    }

    /// Update the id and name of a started tool call; empty values are ignored.
    pub fn tool_call_identity(&mut self, key: &str, id: &str, name: &str) {
        if let Some(&slot) = self.tool_keys.get(key) {
            self.update_tool_identity(slot, id, name);
        }
    }

    fn update_tool_identity(&mut self, slot: usize, id: &str, name: &str) {
        if id.is_empty() && name.is_empty() {
            return;
        }
        let content_index = self.tools[slot].content_index;
        if let Some(AssistantContent::ToolCall(call)) = self.edit().content.get_mut(content_index) {
            if !id.is_empty() {
                call.id = id.to_owned();
            }
            if !name.is_empty() {
                call.name = name.to_owned();
            }
        }
    }

    /// Set the Gemini thought signature of a started tool call.
    pub fn tool_call_thought_signature(&mut self, key: &str, signature: String) {
        if let Some(&slot) = self.tool_keys.get(key) {
            let content_index = self.tools[slot].content_index;
            if let Some(AssistantContent::ToolCall(call)) = self.edit().content.get_mut(content_index) {
                call.thought_signature = Some(signature);
            }
        }
    }

    /// True when tool call `key` has started.
    pub fn has_tool_call(&self, key: &str) -> bool {
        self.tool_keys.contains_key(key)
    }

    /// Append a fragment of tool call `key`'s JSON arguments, starting the call if needed.
    pub fn tool_call_delta(&mut self, key: &str, fragment: &str, out: &mut Vec<Event>) {
        if !self.tool_keys.contains_key(key) {
            self.tool_call_start(key, "", "", out);
        }
        let Some(&slot) = self.tool_keys.get(key) else { return };
        if fragment.is_empty() {
            return;
        }
        let (content_index, parsed) = {
            let state = &mut self.tools[slot];
            if state.ended {
                return;
            }
            state.arguments.push_str(fragment);
            let length = state.arguments.len();
            let reparse = length <= EAGER_PARTIAL_PARSE_BYTES || length - state.parsed_len >= PARTIAL_PARSE_STEP_BYTES;
            let parsed = if reparse {
                state.parsed_len = length;
                parse_partial_object(&state.arguments)
            } else {
                None
            };
            (state.content_index, parsed)
        };
        if let Some(arguments) = parsed
            && let Some(AssistantContent::ToolCall(call)) = self.edit().content.get_mut(content_index)
        {
            call.arguments = arguments;
        }
        out.push(Event::ToolCallDelta { content_index, delta: fragment.to_owned(), partial: self.snapshot() });
    }

    /// Finish tool call `key`. Non-empty `final_arguments` replace the streamed text; an empty
    /// final value keeps what streamed.
    pub fn tool_call_end(&mut self, key: &str, final_arguments: Option<&str>, out: &mut Vec<Event>) {
        if !self.tool_keys.contains_key(key) {
            self.tool_call_start(key, "", "", out);
        }
        if let Some(&slot) = self.tool_keys.get(key) {
            self.finish_tool(slot, final_arguments, out);
        }
    }

    /// A tool call that arrives whole, with parsed arguments.
    pub fn tool_call_complete(&mut self, key: &str, id: &str, name: &str, arguments: JsonObject, out: &mut Vec<Event>) {
        self.tool_call_start(key, id, name, out);
        let Some(&slot) = self.tool_keys.get(key) else { return };
        let text = serde_json::to_string(&arguments).unwrap_or_default();
        self.finish_tool(slot, Some(&text), out);
    }

    fn finish_tool(&mut self, slot: usize, final_arguments: Option<&str>, out: &mut Vec<Event>) {
        let (content_index, arguments) = {
            let state = &mut self.tools[slot];
            if state.ended {
                return;
            }
            state.ended = true;
            if let Some(text) = final_arguments.filter(|text| !text.trim().is_empty()) {
                state.arguments = text.to_owned();
            }
            (state.content_index, parse_arguments(&state.arguments))
        };
        let message = self.edit();
        let Some(AssistantContent::ToolCall(call)) = message.content.get_mut(content_index) else {
            return;
        };
        call.arguments = arguments;
        if call.id.is_empty() {
            call.id = generated_tool_call_id();
        }
        let tool_call = call.clone();
        out.push(Event::ToolCallEnd { content_index, tool_call, partial: self.snapshot() });
    }

    // -- terminal events --------------------------------------------------------------------

    /// Complete the response: close open blocks and tool calls, then emit `done`.
    ///
    /// A response that contains tool calls always finishes as `toolUse`.
    pub fn finish(mut self, reason: DoneReason, usage: Usage, out: &mut Vec<Event>) {
        self.start(out);
        self.end_open_blocks(out);
        for slot in 0..self.tools.len() {
            self.finish_tool(slot, None, out);
        }
        let reason = if self.message.has_tool_calls() { DoneReason::ToolUse } else { reason };
        let mut message = Arc::unwrap_or_clone(self.message);
        message.usage = usage;
        message.stop_reason = reason.into();
        out.push(Event::Done { reason, message });
    }

    /// Fail the response, keeping whatever content streamed.
    pub fn fail(mut self, error_message: impl Into<String>, details: Option<JsonObject>, out: &mut Vec<Event>) {
        self.start(out);
        let mut message = Arc::unwrap_or_clone(self.message);
        message.stop_reason = StopReason::Error;
        message.error_message = Some(error_message.into());
        message.diagnostics.get_or_insert_with(Vec::new).push(AssistantMessageDiagnostic::new("provider_error", details));
        out.push(Event::Error { reason: ErrorReason::Error, error: message });
    }

    /// Abort the response after cancellation, keeping whatever content streamed.
    pub fn abort(mut self, out: &mut Vec<Event>) {
        self.start(out);
        let mut message = Arc::unwrap_or_clone(self.message);
        message.stop_reason = StopReason::Aborted;
        message.error_message = Some(ABORTED_MESSAGE.to_owned());
        out.push(Event::Error { reason: ErrorReason::Aborted, error: message });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn kinds(events: &[Event]) -> Vec<String> {
        events
            .iter()
            .map(|event| {
                let value = serde_json::to_value(event).unwrap();
                let kind = value["type"].as_str().unwrap().to_owned();
                match value.get("contentIndex") {
                    Some(index) => format!("{kind}:{index}"),
                    None => kind,
                }
            })
            .collect()
    }

    #[test]
    fn sequential_mode_splits_blocks_on_channel_switch() {
        let mut builder = StreamBuilder::new("api", "p", "m", BlockMode::Sequential);
        let mut out = Vec::new();
        builder.thinking_delta("think", &mut out);
        builder.text_delta("he", &mut out);
        builder.text_delta("llo", &mut out);
        builder.thinking_delta("again", &mut out);
        builder.finish(DoneReason::Stop, Usage::default(), &mut out);
        assert_eq!(
            kinds(&out),
            [
                "start",
                "thinking_start:0",
                "thinking_delta:0",
                "thinking_end:0",
                "text_start:1",
                "text_delta:1",
                "text_delta:1",
                "text_end:1",
                "thinking_start:2",
                "thinking_delta:2",
                "thinking_end:2",
                "done"
            ]
        );
        let Event::Done { message, .. } = out.last().unwrap() else { panic!() };
        assert_eq!(message.text(), "hello");
        assert_eq!(message.thinking_text(), "thinkagain");
    }

    #[test]
    fn channel_mode_keeps_interleaved_fields_in_one_block_each() {
        let mut builder = StreamBuilder::new("api", "p", "m", BlockMode::Channels);
        let mut out = Vec::new();
        builder.thinking_delta("a", &mut out);
        builder.text_delta("x", &mut out);
        builder.thinking_delta("b", &mut out);
        builder.text_delta("y", &mut out);
        builder.finish(DoneReason::Stop, Usage::default(), &mut out);
        let Event::Done { message, .. } = out.last().unwrap() else { panic!() };
        assert_eq!(message.content.len(), 2);
        assert_eq!(message.thinking_text(), "ab");
        assert_eq!(message.text(), "xy");
        let ends: Vec<_> = kinds(&out).into_iter().filter(|kind| kind.contains("_end")).collect();
        assert_eq!(ends, ["thinking_end:0", "text_end:1"]);
    }

    #[test]
    fn tool_calls_stream_partial_arguments_and_finish_as_tool_use() {
        let mut builder = StreamBuilder::new("api", "p", "m", BlockMode::Sequential);
        let mut out = Vec::new();
        builder.text_delta("Reading.", &mut out);
        builder.tool_call_start("0", "call_1", "read", &mut out);
        builder.tool_call_delta("0", r#"{"path": "src/li"#, &mut out);
        let Some(Event::ToolCallDelta { partial, .. }) = out.last() else { panic!() };
        let partial_args = partial.tool_calls().next().unwrap().arguments.clone();
        assert_eq!(serde_json::Value::Object(partial_args), json!({"path": "src/li"}));
        builder.tool_call_delta("0", r#"b.rs"}"#, &mut out);
        builder.tool_call_start("0", "", "", &mut out);
        builder.finish(DoneReason::Stop, Usage::default(), &mut out);
        let Event::Done { reason, message } = out.last().unwrap() else { panic!() };
        assert_eq!(*reason, DoneReason::ToolUse);
        let call = message.tool_calls().next().unwrap();
        assert_eq!((call.id.as_str(), call.name.as_str()), ("call_1", "read"));
        assert_eq!(call.arguments["path"], "src/lib.rs");
        assert!(kinds(&out).contains(&"toolcall_end:1".to_owned()));
    }

    #[test]
    fn empty_final_arguments_keep_streamed_text_and_missing_ids_are_generated() {
        let mut builder = StreamBuilder::new("api", "p", "m", BlockMode::Sequential);
        let mut out = Vec::new();
        builder.tool_call_delta("item", r#"{"a":1}"#, &mut out);
        builder.tool_call_end("item", Some(""), &mut out);
        builder.finish(DoneReason::Stop, Usage::default(), &mut out);
        let Event::Done { message, .. } = out.last().unwrap() else { panic!() };
        let call = message.tool_calls().next().unwrap();
        assert_eq!(call.arguments["a"], 1);
        assert!(call.id.starts_with("call_"));
    }

    #[test]
    fn failures_keep_partial_content_and_record_a_diagnostic() {
        let mut builder = StreamBuilder::new("api", "p", "m", BlockMode::Sequential);
        let mut out = Vec::new();
        builder.text_delta("partial", &mut out);
        assert!(builder.has_output());
        builder.fail("boom", None, &mut out);
        let Event::Error { reason, error } = out.last().unwrap() else { panic!() };
        assert_eq!(*reason, ErrorReason::Error);
        assert_eq!(error.text(), "partial");
        assert_eq!(error.stop_reason, StopReason::Error);
        assert_eq!(error.diagnostics.as_ref().unwrap()[0].kind, "provider_error");

        let mut out = Vec::new();
        StreamBuilder::new("api", "p", "m", BlockMode::Sequential).abort(&mut out);
        assert_eq!(kinds(&out), ["start", "error"]);
    }

    #[test]
    fn whole_thinking_blocks_and_signatures() {
        let mut builder = StreamBuilder::new("api", "p", "m", BlockMode::Sequential);
        let mut out = Vec::new();
        builder.thinking_delta("one", &mut out);
        builder.append_thinking_signature("sig");
        builder.append_thinking_signature("1");
        builder.end_open_blocks(&mut out);
        builder.thinking_block(ThinkingContent { thinking: String::new(), thinking_signature: Some("opaque".into()), redacted: true }, &mut out);
        builder.finish(DoneReason::Stop, Usage::default(), &mut out);
        let Event::Done { message, .. } = out.last().unwrap() else { panic!() };
        let signatures: Vec<_> = message
            .content
            .iter()
            .filter_map(|block| match block {
                AssistantContent::Thinking(thinking) => thinking.thinking_signature.clone(),
                _ => None,
            })
            .collect();
        assert_eq!(signatures, ["sig1", "opaque"]);
    }
}
