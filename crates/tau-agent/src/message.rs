//! Transcript messages: the three roles a model understands plus four the agent adds.
//!
//! A transcript holds [`AgentMessage`] values. Before a model request the agent-only roles are
//! turned into user messages by [`convert_to_llm`], so providers only ever see
//! [`tau_ai::Message`]. Finished messages are immutable and shared as `Arc<AgentMessage>`
//! between the transcript, events and session entries.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tau_ai::{AssistantMessage, ContentBlock, Message, ToolResultMessage, UserContent, UserMessage, now_ms, serialize_as_member};

/// A shell command the user ran from the frontend (`!command`), with its output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "role", rename = "bashExecution", rename_all = "camelCase")]
pub struct BashExecutionMessage {
    pub command: String,
    pub output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub cancelled: bool,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_output_path: Option<String>,
    #[serde(default = "now_ms")]
    pub timestamp: i64,
    /// Keep the command out of model context (`!!command`).
    #[serde(default)]
    pub exclude_from_context: bool,
}

fn yes() -> bool {
    true
}

/// A message injected by the host or an extension. It reaches the model as user content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename = "custom", rename_all = "camelCase")]
pub struct CustomMessage {
    /// Who produced it, for example an extension name.
    pub custom_type: String,
    pub content: UserContent,
    /// Whether frontends show it. Hidden messages still reach the model.
    #[serde(default = "yes")]
    pub display: bool,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub details: Value,
    #[serde(default = "now_ms")]
    pub timestamp: i64,
}

/// The summary of a branch the conversation came back from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "role", rename = "branchSummary", rename_all = "camelCase")]
pub struct BranchSummaryMessage {
    pub summary: String,
    /// The entry the abandoned branch started from.
    #[serde(default)]
    pub from_id: String,
    #[serde(default = "now_ms")]
    pub timestamp: i64,
}

/// The summary that stands in for compacted history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "role", rename = "compactionSummary", rename_all = "camelCase")]
pub struct CompactionSummaryMessage {
    pub summary: String,
    #[serde(default)]
    pub tokens_before: u64,
    #[serde(default = "now_ms")]
    pub timestamp: i64,
}

/// One transcript message.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "role")]
pub enum AgentMessage {
    #[serde(rename = "user")]
    User(UserMessage),
    #[serde(rename = "assistant")]
    Assistant(AssistantMessage),
    #[serde(rename = "toolResult")]
    ToolResult(ToolResultMessage),
    #[serde(rename = "bashExecution")]
    BashExecution(BashExecutionMessage),
    #[serde(rename = "custom")]
    Custom(CustomMessage),
    #[serde(rename = "branchSummary")]
    BranchSummary(BranchSummaryMessage),
    #[serde(rename = "compactionSummary")]
    CompactionSummary(CompactionSummaryMessage),
}
serialize_as_member!(AgentMessage { User, Assistant, ToolResult, BashExecution, Custom, BranchSummary, CompactionSummary });

impl AgentMessage {
    /// A plain-text user message.
    pub fn user(text: impl Into<String>) -> Self {
        Self::User(UserMessage::new(text.into()))
    }

    pub fn role(&self) -> &'static str {
        match self {
            Self::User(_) => "user",
            Self::Assistant(_) => "assistant",
            Self::ToolResult(_) => "toolResult",
            Self::BashExecution(_) => "bashExecution",
            Self::Custom(_) => "custom",
            Self::BranchSummary(_) => "branchSummary",
            Self::CompactionSummary(_) => "compactionSummary",
        }
    }

    pub fn timestamp(&self) -> i64 {
        match self {
            Self::User(message) => message.timestamp,
            Self::Assistant(message) => message.timestamp,
            Self::ToolResult(message) => message.timestamp,
            Self::BashExecution(message) => message.timestamp,
            Self::Custom(message) => message.timestamp,
            Self::BranchSummary(message) => message.timestamp,
            Self::CompactionSummary(message) => message.timestamp,
        }
    }

    /// The text a person would read for this message.
    pub fn text(&self) -> String {
        match self {
            Self::User(message) => message.text(),
            Self::Assistant(message) => message.text(),
            Self::ToolResult(message) => message.text(),
            Self::BashExecution(message) => message.output.clone(),
            Self::Custom(message) => message.content.text(),
            Self::BranchSummary(message) => message.summary.clone(),
            Self::CompactionSummary(message) => message.summary.clone(),
        }
    }

    /// Context for the model, intentionally omitted from the transcript.
    pub fn is_context_only(&self) -> bool {
        matches!(self, Self::Custom(message) if !message.display)
    }

    pub fn as_user(&self) -> Option<&UserMessage> {
        match self {
            Self::User(message) => Some(message),
            _ => None,
        }
    }

    pub fn as_assistant(&self) -> Option<&AssistantMessage> {
        match self {
            Self::Assistant(message) => Some(message),
            _ => None,
        }
    }

    pub fn as_tool_result(&self) -> Option<&ToolResultMessage> {
        match self {
            Self::ToolResult(message) => Some(message),
            _ => None,
        }
    }
}

macro_rules! from_member {
    ($($variant:ident($member:ty)),+ $(,)?) => {
        $(impl From<$member> for AgentMessage {
            fn from(message: $member) -> Self {
                Self::$variant(message)
            }
        })+
    };
}
from_member!(
    User(UserMessage),
    Assistant(AssistantMessage),
    ToolResult(ToolResultMessage),
    BashExecution(BashExecutionMessage),
    Custom(CustomMessage),
    BranchSummary(BranchSummaryMessage),
    CompactionSummary(CompactionSummaryMessage),
);

impl From<Message> for AgentMessage {
    fn from(message: Message) -> Self {
        match message {
            Message::User(message) => Self::User(message),
            Message::Assistant(message) => Self::Assistant(message),
            Message::ToolResult(message) => Self::ToolResult(message),
        }
    }
}

/// How a compaction summary and a branch summary read to the model.
pub const COMPACTION_SUMMARY_PREFIX: &str = "Previous conversation summary:\n";
pub const BRANCH_SUMMARY_PREFIX: &str = "The following is a summary of a branch that this conversation came back from:\n<summary>\n";
pub const BRANCH_SUMMARY_SUFFIX: &str = "\n</summary>";

/// How a user-run shell command reads to the model.
pub fn bash_execution_text(message: &BashExecutionMessage) -> String {
    let mut text = format!("Ran `{}`\n", message.command);
    if message.output.is_empty() {
        text.push_str("(no output)");
    } else {
        text.push_str("```\n");
        text.push_str(message.output.trim_end_matches('\n'));
        text.push_str("\n```");
    }
    if message.cancelled {
        text.push_str("\n\n(command cancelled)");
    } else if let Some(code) = message.exit_code.filter(|code| *code != 0) {
        text.push_str(&format!("\n\nCommand exited with code {code}"));
    }
    if let (true, Some(path)) = (message.truncated, &message.full_output_path) {
        text.push_str(&format!("\n\n[Output truncated. Full output: {path}]"));
    }
    text
}

fn user_text(text: String, timestamp: i64) -> Message {
    Message::User(UserMessage { content: UserContent::Text(text), timestamp })
}

/// Turn transcript messages into the messages a provider understands.
///
/// The three model roles pass through. Agent-only roles become user messages; a shell command
/// marked `exclude_from_context` is left out.
pub fn convert_to_llm(messages: &[Arc<AgentMessage>]) -> Vec<Message> {
    let mut converted = Vec::with_capacity(messages.len());
    for message in messages {
        match message.as_ref() {
            AgentMessage::User(message) => converted.push(Message::User(message.clone())),
            AgentMessage::Assistant(message) => converted.push(Message::Assistant(message.clone())),
            AgentMessage::ToolResult(message) => converted.push(Message::ToolResult(message.clone())),
            AgentMessage::BashExecution(message) => {
                if !message.exclude_from_context {
                    converted.push(user_text(bash_execution_text(message), message.timestamp));
                }
            }
            AgentMessage::Custom(message) => converted.push(Message::User(UserMessage { content: message.content.clone(), timestamp: message.timestamp })),
            AgentMessage::BranchSummary(message) => {
                converted.push(user_text(format!("{BRANCH_SUMMARY_PREFIX}{}{BRANCH_SUMMARY_SUFFIX}", message.summary), message.timestamp))
            }
            AgentMessage::CompactionSummary(message) => converted.push(user_text(format!("{COMPACTION_SUMMARY_PREFIX}{}", message.summary), message.timestamp)),
        }
    }
    converted
}

/// A tool result that stands in for a call that never finished.
pub const INTERRUPTED_TOOL_RESULT: &str = "Tool call interrupted by user";

pub(crate) fn interrupted_result(tool_call_id: &str, tool_name: &str) -> ToolResultMessage {
    ToolResultMessage::new(tool_call_id, tool_name, vec![ContentBlock::text(INTERRUPTED_TOOL_RESULT)], true)
}

pub(crate) fn is_interruption(result: &ToolResultMessage) -> bool {
    result.is_error && result.text() == INTERRUPTED_TOOL_RESULT
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn agent_roles_round_trip_with_their_own_role_tag() {
        let message = AgentMessage::Custom(CustomMessage {
            custom_type: "notes".into(),
            content: "remember".into(),
            display: false,
            details: json!({"k": 1}),
            timestamp: 7,
        });
        let value = serde_json::to_value(&message).unwrap();
        assert_eq!(value, json!({"role": "custom", "customType": "notes", "content": "remember", "display": false, "details": {"k": 1}, "timestamp": 7}));
        assert_eq!(serde_json::from_value::<AgentMessage>(value).unwrap(), message);
        let bash: AgentMessage = serde_json::from_value(json!({"role": "bashExecution", "command": "ls", "output": "a\n", "exitCode": 2})).unwrap();
        assert_eq!(bash.role(), "bashExecution");
        let assistant: AgentMessage = serde_json::from_value(json!({"role": "assistant", "content": "hi"})).unwrap();
        assert_eq!(assistant.text(), "hi");
    }

    #[test]
    fn agent_roles_reach_the_model_as_user_messages() {
        let messages: Vec<Arc<AgentMessage>> = vec![
            Arc::new(AgentMessage::CompactionSummary(CompactionSummaryMessage { summary: "S".into(), tokens_before: 9, timestamp: 1 })),
            Arc::new(AgentMessage::BashExecution(BashExecutionMessage {
                command: "make".into(),
                output: "boom\n".into(),
                exit_code: Some(2),
                cancelled: false,
                truncated: true,
                full_output_path: Some("/tmp/x.log".into()),
                timestamp: 2,
                exclude_from_context: false,
            })),
            Arc::new(AgentMessage::BashExecution(BashExecutionMessage {
                command: "secret".into(),
                output: "x".into(),
                exit_code: Some(0),
                cancelled: false,
                truncated: false,
                full_output_path: None,
                timestamp: 3,
                exclude_from_context: true,
            })),
            Arc::new(AgentMessage::BranchSummary(BranchSummaryMessage { summary: "B".into(), from_id: "e1".into(), timestamp: 4 })),
            Arc::new(AgentMessage::user("hello")),
        ];
        let converted = convert_to_llm(&messages);
        assert_eq!(converted.len(), 4);
        assert_eq!(converted[0].text(), "Previous conversation summary:\nS");
        assert_eq!(converted[1].text(), "Ran `make`\n```\nboom\n```\n\nCommand exited with code 2\n\n[Output truncated. Full output: /tmp/x.log]");
        assert_eq!(converted[2].text(), "The following is a summary of a branch that this conversation came back from:\n<summary>\nB\n</summary>");
        assert_eq!(converted[3].text(), "hello");
        assert_eq!(converted[0].timestamp(), 1);
    }
}
