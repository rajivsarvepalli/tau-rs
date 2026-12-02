//! Agent events: the contract between the agent core and everything that watches it.
//!
//! A run is `agent_start`, one or more turns, `agent_end`. A turn is `turn_start`, the
//! messages and tool executions of one model response, `turn_end`. Frontends, persistence and
//! extensions all read this one stream; none of them reaches into the loop.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tau_ai::{AssistantMessage, AssistantMessageEvent, JsonObject};

use crate::message::AgentMessage;
use crate::tool::AgentToolResult;

/// One event of an agent run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum AgentEvent {
    AgentStart,
    /// The run is over. `messages` are the messages this run added to the transcript.
    AgentEnd {
        #[serde(default)]
        messages: Vec<Arc<AgentMessage>>,
    },
    TurnStart,
    /// `message` is the turn's assistant message; `tool_results` are its tool results.
    TurnEnd {
        message: Arc<AgentMessage>,
        #[serde(default)]
        tool_results: Vec<Arc<AgentMessage>>,
    },
    MessageStart {
        message: Arc<AgentMessage>,
    },
    /// A streaming step of an assistant message. `message` is the message so far, for
    /// consumers in the same process; like the snapshot inside the step, it is not part of
    /// the JSON form, where `message_end` carries the whole message once.
    MessageUpdate {
        #[serde(default, skip_serializing)]
        message: Arc<AssistantMessage>,
        assistant_message_event: AssistantMessageEvent,
    },
    /// The message is final and part of the transcript. This is the persistence boundary.
    MessageEnd {
        message: Arc<AgentMessage>,
    },
    ToolExecutionStart {
        tool_call_id: String,
        tool_name: String,
        #[serde(default)]
        args: JsonObject,
    },
    ToolExecutionUpdate {
        tool_call_id: String,
        tool_name: String,
        #[serde(default)]
        args: JsonObject,
        partial_result: AgentToolResult,
    },
    ToolExecutionEnd {
        tool_call_id: String,
        tool_name: String,
        result: AgentToolResult,
        is_error: bool,
    },
    /// The provider is about to repeat a failed request.
    ProviderRetry {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        message: String,
    },
}

impl AgentEvent {
    /// The wire name of the event.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::AgentStart => "agent_start",
            Self::AgentEnd { .. } => "agent_end",
            Self::TurnStart => "turn_start",
            Self::TurnEnd { .. } => "turn_end",
            Self::MessageStart { .. } => "message_start",
            Self::MessageUpdate { .. } => "message_update",
            Self::MessageEnd { .. } => "message_end",
            Self::ToolExecutionStart { .. } => "tool_execution_start",
            Self::ToolExecutionUpdate { .. } => "tool_execution_update",
            Self::ToolExecutionEnd { .. } => "tool_execution_end",
            Self::ProviderRetry { .. } => "provider_retry",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tau_ai::ToolCall;

    #[test]
    fn events_use_pi_wire_names_and_round_trip() {
        let partial = Arc::new(AssistantMessage { timestamp: 1, ..AssistantMessage::default() });
        let update = AgentEvent::MessageUpdate {
            message: Arc::clone(&partial),
            assistant_message_event: AssistantMessageEvent::ToolCallEnd {
                content_index: 0,
                tool_call: ToolCall::new("c1", "read", JsonObject::new()),
                partial,
            },
        };
        let value = serde_json::to_value(&update).unwrap();
        assert_eq!(
            value,
            json!({"type": "message_update", "assistantMessageEvent": {
                "type": "toolcall_end", "contentIndex": 0, "toolCall": {"type": "toolCall", "id": "c1", "name": "read", "arguments": {}}}})
        );
        let read: AgentEvent = serde_json::from_value(value).unwrap();
        assert!(matches!(read, AgentEvent::MessageUpdate { assistant_message_event: AssistantMessageEvent::ToolCallEnd { .. }, .. }));

        let end = AgentEvent::ToolExecutionEnd { tool_call_id: "c1".into(), tool_name: "read".into(), result: AgentToolResult::text("ok"), is_error: false };
        assert_eq!(
            serde_json::to_value(&end).unwrap(),
            json!({"type": "tool_execution_end", "toolCallId": "c1", "toolName": "read",
                   "result": {"content": [{"type": "text", "text": "ok"}]}, "isError": false})
        );
        assert_eq!(serde_json::to_value(AgentEvent::AgentStart).unwrap(), json!({"type": "agent_start"}));
        assert_eq!(AgentEvent::TurnStart.kind(), "turn_start");
    }
}
