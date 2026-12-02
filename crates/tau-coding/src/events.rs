//! Session events: what a coding session tells the outside world.
//!
//! Frontends (print mode, the TUI, RPC clients, extensions) know a session only through this
//! stream. It is the agent's own events plus the things a session adds around a run: queued
//! messages, compaction, retries, renames, model changes and notices.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tau_agent::session::SessionEntry;
use tau_agent::{AgentEvent, AgentMessage};

use crate::compaction::CompactionReason;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

/// Why a session became the active one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStartReason {
    Startup,
    New,
    Resume,
    Reload,
}

/// What a finished compaction did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionResult {
    pub summary: String,
    /// The first entry kept as it was; `None` when only the summary stayed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_kept_entry_id: Option<String>,
    pub tokens_before: u64,
    pub estimated_tokens_after: u64,
    pub replaced_entry_count: usize,
}

/// One event of a coding session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum SessionEvent {
    /// A session was opened, started, resumed or reloaded.
    SessionStart {
        reason: SessionStartReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
    /// The session is closing.
    SessionShutdown,
    /// A run ended. With `will_retry` the session is about to recover and run again.
    AgentEnd {
        #[serde(default)]
        messages: Vec<Arc<AgentMessage>>,
        #[serde(default)]
        will_retry: bool,
    },
    /// Nothing is in flight any more: the run, its retries and its bookkeeping are done.
    /// This is the one signal for "the agent is idle".
    AgentSettled,
    /// The messages waiting for the running agent changed.
    QueueUpdate {
        #[serde(default)]
        steering: Vec<String>,
        #[serde(default)]
        follow_up: Vec<String>,
    },
    CompactionStart {
        reason: CompactionReason,
    },
    CompactionEnd {
        reason: CompactionReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<CompactionResult>,
        #[serde(default)]
        aborted: bool,
        #[serde(default)]
        will_retry: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_message: Option<String>,
    },
    /// The run failed in a way the session can recover from, and it is trying again.
    AutoRetryStart {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        error_message: String,
    },
    AutoRetryEnd {
        success: bool,
        attempt: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        final_error: Option<String>,
    },
    /// An entry that is not a transcript message was added: a label, custom data, a summary.
    EntryAppended {
        entry: SessionEntry,
    },
    SessionInfoChanged {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    ModelChanged {
        provider: String,
        model: String,
    },
    ThinkingLevelChanged {
        /// `None` when the model has no thinking levels.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        level: Option<String>,
    },
    /// Something the user should see that is not part of the conversation.
    Notice {
        level: NoticeLevel,
        message: String,
        /// The extension that sent it, if one did.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    /// An extension set (or, with no text, removed) a line of status for the frontend to show.
    Status {
        source: String,
        key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    /// An event of the agent run itself, passed through unchanged.
    #[serde(untagged)]
    Agent(AgentEvent),
}

impl SessionEvent {
    /// The wire name of the event.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::SessionStart { .. } => "session_start",
            Self::SessionShutdown => "session_shutdown",
            Self::AgentEnd { .. } => "agent_end",
            Self::AgentSettled => "agent_settled",
            Self::QueueUpdate { .. } => "queue_update",
            Self::CompactionStart { .. } => "compaction_start",
            Self::CompactionEnd { .. } => "compaction_end",
            Self::AutoRetryStart { .. } => "auto_retry_start",
            Self::AutoRetryEnd { .. } => "auto_retry_end",
            Self::EntryAppended { .. } => "entry_appended",
            Self::SessionInfoChanged { .. } => "session_info_changed",
            Self::ModelChanged { .. } => "model_changed",
            Self::ThinkingLevelChanged { .. } => "thinking_level_changed",
            Self::Notice { .. } => "notice",
            Self::Status { .. } => "status",
            Self::Agent(event) => event.kind(),
        }
    }

    pub fn notice(level: NoticeLevel, message: impl Into<String>) -> Self {
        Self::Notice { level, message: message.into(), source: None }
    }
}

impl From<AgentEvent> for SessionEvent {
    fn from(event: AgentEvent) -> Self {
        Self::Agent(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn session_events_and_agent_events_share_one_flat_wire_format() {
        let settled = serde_json::to_value(SessionEvent::AgentSettled).unwrap();
        assert_eq!(settled, json!({"type": "agent_settled"}));
        let turn = serde_json::to_value(SessionEvent::Agent(AgentEvent::TurnStart)).unwrap();
        assert_eq!(turn, json!({"type": "turn_start"}));

        let compaction = SessionEvent::CompactionEnd {
            reason: CompactionReason::Threshold,
            result: Some(CompactionResult {
                summary: "s".into(),
                first_kept_entry_id: Some("e9".into()),
                tokens_before: 100,
                estimated_tokens_after: 10,
                replaced_entry_count: 4,
            }),
            aborted: false,
            will_retry: false,
            error_message: None,
        };
        let value = serde_json::to_value(&compaction).unwrap();
        assert_eq!(value["type"], "compaction_end");
        assert_eq!(value["reason"], "threshold");
        assert_eq!(value["result"]["firstKeptEntryId"], "e9");
        assert_eq!(value["willRetry"], false);
        assert_eq!(serde_json::from_value::<SessionEvent>(value).unwrap(), compaction);
    }

    #[test]
    fn events_read_back_as_the_right_kind() {
        let agent: SessionEvent = serde_json::from_value(json!({"type": "tool_execution_start", "toolCallId": "1", "toolName": "bash", "args": {}})).unwrap();
        assert!(matches!(agent, SessionEvent::Agent(AgentEvent::ToolExecutionStart { .. })));
        assert_eq!(agent.kind(), "tool_execution_start");
        // The session's `agent_end` carries `willRetry` and wins over the agent's own.
        let end: SessionEvent = serde_json::from_value(json!({"type": "agent_end", "messages": [], "willRetry": true})).unwrap();
        assert_eq!(end, SessionEvent::AgentEnd { messages: Vec::new(), will_retry: true });
        let queue: SessionEvent = serde_json::from_value(json!({"type": "queue_update", "followUp": ["later"]})).unwrap();
        assert_eq!(queue, SessionEvent::QueueUpdate { steering: Vec::new(), follow_up: vec!["later".into()] });
        assert!(serde_json::from_value::<SessionEvent>(json!({"type": "no_such_event"})).is_err());
    }
}
