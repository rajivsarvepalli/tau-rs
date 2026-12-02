//! The canonical assistant stream: what every provider adapter emits for one model response.
//!
//! A response is `start`, then indexed text / thinking / tool-call blocks (each `*_start`,
//! zero or more `*_delta`, `*_end`), then exactly one terminal event: `done` or `error`.
//! `content_index` is the block's position in the assistant message's `content` array.
//!
//! Every block event carries `partial`, a snapshot of the message so far. Snapshots are
//! reference-counted and copy-on-write, so a consumer that drops each event before pulling the
//! next one costs no copying at all.
//!
//! Snapshots are for consumers in the same process. They are left out of the JSON form of an
//! event: written with every delta, they would make the output of one response grow with the
//! square of its length. A JSON consumer gets the deltas and, at the end, the whole message.
//!
//! `retry` is the one event outside that lifecycle: the provider is about to repeat a failed
//! attempt. It never carries content and may come before `start`.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::message::{AssistantMessage, StopReason, ToolCall};

/// Why a response completed normally.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DoneReason {
    #[serde(rename = "stop")]
    Stop,
    #[serde(rename = "length")]
    Length,
    #[serde(rename = "toolUse")]
    ToolUse,
}

impl DoneReason {
    /// Map a provider's finish reason onto Tau's three normal outcomes.
    ///
    /// Unknown values mean "stop". A response that contains tool calls is always `ToolUse`;
    /// the stream builder applies that rule when it finishes a message.
    pub fn from_provider(value: Option<&str>) -> Self {
        match value {
            Some("tool_calls" | "tool_use" | "toolUse" | "function_call") => Self::ToolUse,
            Some("length" | "max_tokens" | "MAX_TOKENS" | "incomplete" | "model_length") => Self::Length,
            _ => Self::Stop,
        }
    }
}

impl From<DoneReason> for StopReason {
    fn from(reason: DoneReason) -> Self {
        match reason {
            DoneReason::Stop => StopReason::Stop,
            DoneReason::Length => StopReason::Length,
            DoneReason::ToolUse => StopReason::ToolUse,
        }
    }
}

/// Why a response ended without completing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ErrorReason {
    Aborted,
    Error,
}

impl From<ErrorReason> for StopReason {
    fn from(reason: ErrorReason) -> Self {
        match reason {
            ErrorReason::Aborted => StopReason::Aborted,
            ErrorReason::Error => StopReason::Error,
        }
    }
}

/// One event of a streamed assistant response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum AssistantMessageEvent {
    Start {
        #[serde(default, skip_serializing)]
        partial: Arc<AssistantMessage>,
    },
    TextStart {
        content_index: usize,
        #[serde(default, skip_serializing)]
        partial: Arc<AssistantMessage>,
    },
    TextDelta {
        content_index: usize,
        delta: String,
        #[serde(default, skip_serializing)]
        partial: Arc<AssistantMessage>,
    },
    TextEnd {
        content_index: usize,
        content: String,
        #[serde(default, skip_serializing)]
        partial: Arc<AssistantMessage>,
    },
    ThinkingStart {
        content_index: usize,
        #[serde(default, skip_serializing)]
        partial: Arc<AssistantMessage>,
    },
    ThinkingDelta {
        content_index: usize,
        delta: String,
        #[serde(default, skip_serializing)]
        partial: Arc<AssistantMessage>,
    },
    ThinkingEnd {
        content_index: usize,
        content: String,
        #[serde(default, skip_serializing)]
        partial: Arc<AssistantMessage>,
    },
    /// A tool call began. The id and name are what the provider has sent so far; the call
    /// in `toolcall_end` is authoritative.
    #[serde(rename = "toolcall_start")]
    ToolCallStart {
        content_index: usize,
        #[serde(default)]
        tool_call_id: String,
        #[serde(default)]
        tool_name: String,
        #[serde(default, skip_serializing)]
        partial: Arc<AssistantMessage>,
    },
    /// `delta` is a fragment of the call's JSON arguments. `partial` holds the best parse so far.
    #[serde(rename = "toolcall_delta")]
    ToolCallDelta {
        content_index: usize,
        delta: String,
        #[serde(default, skip_serializing)]
        partial: Arc<AssistantMessage>,
    },
    #[serde(rename = "toolcall_end")]
    ToolCallEnd {
        content_index: usize,
        tool_call: ToolCall,
        #[serde(default, skip_serializing)]
        partial: Arc<AssistantMessage>,
    },
    /// The response completed. `message` is authoritative.
    Done { reason: DoneReason, message: AssistantMessage },
    /// The response failed or was aborted. `error` keeps whatever content had streamed.
    Error { reason: ErrorReason, error: AssistantMessage },
    /// A failed attempt will be repeated after `delay_ms`. `attempt` is the attempt about to
    /// start, counting from 1; `message` is a short human-readable reason.
    Retry { attempt: u32, max_attempts: u32, delay_ms: u64, message: String },
}

impl AssistantMessageEvent {
    /// True for `done` and `error`.
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Done { .. } | Self::Error { .. })
    }

    /// True for events that carry model output: the first one marks time-to-first-output.
    pub fn is_output(&self) -> bool {
        matches!(self, Self::TextDelta { .. } | Self::ThinkingDelta { .. } | Self::ToolCallStart { .. } | Self::ToolCallDelta { .. } | Self::ToolCallEnd { .. })
    }

    /// The message snapshot of a non-terminal event.
    pub fn partial(&self) -> Option<&Arc<AssistantMessage>> {
        match self {
            Self::Start { partial }
            | Self::TextStart { partial, .. }
            | Self::TextDelta { partial, .. }
            | Self::TextEnd { partial, .. }
            | Self::ThinkingStart { partial, .. }
            | Self::ThinkingDelta { partial, .. }
            | Self::ThinkingEnd { partial, .. }
            | Self::ToolCallStart { partial, .. }
            | Self::ToolCallDelta { partial, .. }
            | Self::ToolCallEnd { partial, .. } => Some(partial),
            Self::Done { .. } | Self::Error { .. } | Self::Retry { .. } => None,
        }
    }

    /// The final message of a terminal event.
    pub fn final_message(&self) -> Option<&AssistantMessage> {
        match self {
            Self::Done { message, .. } => Some(message),
            Self::Error { error, .. } => Some(error),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn events_use_pi_wire_names() {
        let partial = Arc::new(AssistantMessage { timestamp: 1, ..AssistantMessage::default() });
        let event = AssistantMessageEvent::ToolCallEnd { content_index: 2, tool_call: ToolCall::new("c1", "read", Default::default()), partial };
        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(value["type"], "toolcall_end");
        assert_eq!(value["contentIndex"], 2);
        assert_eq!(value["toolCall"]["type"], "toolCall");
        let back: AssistantMessageEvent = serde_json::from_value(value).unwrap();
        assert!(matches!(back, AssistantMessageEvent::ToolCallEnd { content_index: 2, ref tool_call, .. } if tool_call.name == "read"));
    }

    #[test]
    fn snapshots_stay_in_the_process() {
        let partial = Arc::new(AssistantMessage::from_text("a long answer so far"));
        let delta = AssistantMessageEvent::TextDelta { content_index: 0, delta: " more".to_owned(), partial: Arc::clone(&partial) };
        assert_eq!(delta.partial().map(|partial| partial.text()), Some("a long answer so far".to_owned()));
        assert_eq!(serde_json::to_value(&delta).unwrap(), json!({"type": "text_delta", "contentIndex": 0, "delta": " more"}));
        let start = AssistantMessageEvent::ToolCallStart { content_index: 1, tool_call_id: "c1".to_owned(), tool_name: "bash".to_owned(), partial };
        assert_eq!(serde_json::to_value(&start).unwrap(), json!({"type": "toolcall_start", "contentIndex": 1, "toolCallId": "c1", "toolName": "bash"}));
        // An event that does carry a snapshot, as other implementations send it, still reads.
        let read: AssistantMessageEvent =
            serde_json::from_value(json!({"type": "text_start", "contentIndex": 0, "partial": {"role": "assistant", "content": []}})).unwrap();
        assert!(matches!(read, AssistantMessageEvent::TextStart { content_index: 0, .. }));
    }

    #[test]
    fn terminal_events_round_trip() {
        let done = AssistantMessageEvent::Done { reason: DoneReason::ToolUse, message: AssistantMessage { timestamp: 1, ..AssistantMessage::default() } };
        let value = serde_json::to_value(&done).unwrap();
        assert_eq!(value["type"], "done");
        assert_eq!(value["reason"], "toolUse");
        assert!(done.is_terminal());
        let error: AssistantMessageEvent = serde_json::from_value(json!({
            "type": "error", "reason": "aborted", "error": {"role": "assistant", "content": []}
        }))
        .unwrap();
        assert!(matches!(error, AssistantMessageEvent::Error { reason: ErrorReason::Aborted, .. }));
    }

    #[test]
    fn retry_events_carry_no_partial() {
        let retry = AssistantMessageEvent::Retry { attempt: 2, max_attempts: 3, delay_ms: 250, message: "HTTP 529".to_owned() };
        let value = serde_json::to_value(&retry).unwrap();
        assert_eq!(value, json!({"type": "retry", "attempt": 2, "maxAttempts": 3, "delayMs": 250, "message": "HTTP 529"}));
        assert!(retry.partial().is_none());
        assert!(!retry.is_terminal());
    }

    #[test]
    fn provider_finish_reasons_map_to_three_outcomes() {
        assert_eq!(DoneReason::from_provider(Some("tool_calls")), DoneReason::ToolUse);
        assert_eq!(DoneReason::from_provider(Some("max_tokens")), DoneReason::Length);
        assert_eq!(DoneReason::from_provider(Some("end_turn")), DoneReason::Stop);
        assert_eq!(DoneReason::from_provider(None), DoneReason::Stop);
    }
}
