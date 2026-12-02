//! Session entries: the append-only records a session file is made of.
//!
//! A session is a tree. Every entry names its parent; the path from the root to one entry is a
//! conversation. Nothing is ever rewritten: branching, compaction, renaming and bookmarks are
//! all new entries.
//!
//! On disk each entry is one JSON line with camelCase fields and integer millisecond
//! timestamps. Files written by the Python version of Tau (snake_case fields, float second
//! timestamps) are read through the aliases declared here.

use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use tau_ai::{Usage, UserContent, now_ms};

use crate::message::AgentMessage;

/// The session file format this version writes.
pub const SESSION_FORMAT_VERSION: u32 = 2;

/// A new entry id: 16 hex digits, unique for all practical purposes.
pub fn new_entry_id() -> String {
    let id = uuid::Uuid::new_v4().simple().to_string();
    id[..16].to_owned()
}

/// Accept integer milliseconds, or the float seconds older files used.
fn timestamp_ms<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
    let value = f64::deserialize(deserializer)?;
    // Seconds stay below 1e11 until the year 5138; milliseconds passed it in 1973.
    Ok(if value.abs() < 1.0e11 { (value * 1000.0).round() as i64 } else { value.round() as i64 })
}

fn optional_timestamp_ms<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<i64>, D::Error> {
    let value = Option::<f64>::deserialize(deserializer)?;
    Ok(value.map(|value| if value.abs() < 1.0e11 { (value * 1000.0).round() as i64 } else { value.round() as i64 }))
}

fn yes() -> bool {
    true
}

/// The first line of a session file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename = "session", rename_all = "camelCase")]
pub struct SessionHeader {
    pub version: u32,
    pub id: String,
    /// Unix time in milliseconds.
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// The session this one was forked from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session: Option<String>,
}

impl SessionHeader {
    pub fn new(id: impl Into<String>, cwd: Option<String>) -> Self {
        Self { version: SESSION_FORMAT_VERSION, id: id.into(), created_at: now_ms(), cwd, parent_session: None }
    }
}

/// What an entry records.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum EntryKind {
    /// A transcript message.
    Message { message: Arc<AgentMessage> },
    /// A message injected by the host or an extension; it is part of model context.
    CustomMessage {
        #[serde(alias = "custom_type")]
        custom_type: String,
        content: UserContent,
        #[serde(default = "yes")]
        display: bool,
        #[serde(default, skip_serializing_if = "Value::is_null")]
        details: Value,
    },
    ModelChange {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        model: String,
    },
    ThinkingLevelChange {
        #[serde(default, alias = "thinking_level")]
        thinking_level: Option<String>,
    },
    /// A summary that replaces older context from here on. History itself is untouched.
    Compaction {
        summary: String,
        /// The first entry of the path that stays in context, with everything after it.
        #[serde(default, alias = "first_kept_entry_id", skip_serializing_if = "Option::is_none")]
        first_kept_entry_id: Option<String>,
        #[serde(default, alias = "tokens_before", skip_serializing_if = "Option::is_none")]
        tokens_before: Option<u64>,
        /// Usage of the request that wrote the summary.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, alias = "response_provider", skip_serializing_if = "Option::is_none")]
        response_provider: Option<String>,
        /// Read from files of older versions only: the exact entries the summary replaces.
        #[serde(default, alias = "replaces_entry_ids", skip_serializing_if = "Option::is_none")]
        replaces_entry_ids: Option<Vec<String>>,
    },
    /// The summary of a branch the conversation left.
    BranchSummary {
        summary: String,
        #[serde(default, alias = "branch_root_id", skip_serializing_if = "Option::is_none")]
        from_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, alias = "response_provider", skip_serializing_if = "Option::is_none")]
        response_provider: Option<String>,
    },
    /// A bookmark on one entry. `None` or an empty label removes it.
    Label {
        #[serde(alias = "target_id")]
        target_id: String,
        #[serde(default)]
        label: Option<String>,
    },
    /// The session's display name. The latest one wins.
    ///
    /// A file of the Python version begins with one of these that also says where and when
    /// the session was started. Both are read, and kept when such a session is copied; this
    /// version writes them in its header line instead.
    SessionInfo {
        #[serde(default, alias = "title", skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        /// Unix time in milliseconds.
        #[serde(default, alias = "created_at", deserialize_with = "optional_timestamp_ms", skip_serializing_if = "Option::is_none")]
        created_at: Option<i64>,
    },
    /// Data owned by the application or an extension. Never part of model context.
    Custom {
        #[serde(alias = "namespace")]
        custom_type: String,
        #[serde(default)]
        data: Value,
    },
    /// Read from files of older versions only, and ignored.
    Leaf {
        #[serde(default, alias = "entry_id")]
        entry_id: Option<String>,
    },
}

/// One record of a session file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionEntry {
    pub id: String,
    #[serde(default, alias = "parent_id")]
    pub parent_id: Option<String>,
    #[serde(deserialize_with = "timestamp_ms")]
    pub timestamp: i64,
    #[serde(flatten)]
    pub kind: EntryKind,
}

impl SessionEntry {
    /// A new entry under `parent_id`, stamped now.
    pub fn new(parent_id: Option<String>, kind: EntryKind) -> Self {
        Self { id: new_entry_id(), parent_id, timestamp: now_ms(), kind }
    }

    /// The kind of entry that names a session.
    pub fn name_kind(name: impl Into<String>) -> EntryKind {
        EntryKind::SessionInfo { name: Some(name.into()), cwd: None, created_at: None }
    }

    /// The wire name of the entry's type.
    pub fn type_name(&self) -> &'static str {
        match &self.kind {
            EntryKind::Message { .. } => "message",
            EntryKind::CustomMessage { .. } => "custom_message",
            EntryKind::ModelChange { .. } => "model_change",
            EntryKind::ThinkingLevelChange { .. } => "thinking_level_change",
            EntryKind::Compaction { .. } => "compaction",
            EntryKind::BranchSummary { .. } => "branch_summary",
            EntryKind::Label { .. } => "label",
            EntryKind::SessionInfo { .. } => "session_info",
            EntryKind::Custom { .. } => "custom",
            EntryKind::Leaf { .. } => "leaf",
        }
    }

    /// Whether a conversation can continue from this entry.
    pub fn is_branch_point(&self) -> bool {
        matches!(self.kind, EntryKind::Message { .. } | EntryKind::CustomMessage { .. } | EntryKind::Compaction { .. } | EntryKind::BranchSummary { .. })
    }

    /// A message the model sees, but which is not displayed as a transcript row.
    pub fn is_context_only(&self) -> bool {
        matches!(self.kind, EntryKind::CustomMessage { display: false, .. }) || self.message().is_some_and(|message| message.is_context_only())
    }

    /// The message of a `message` entry.
    pub fn message(&self) -> Option<&Arc<AgentMessage>> {
        match &self.kind {
            EntryKind::Message { message } => Some(message),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn entries_are_flat_camel_case_lines() {
        let entry = SessionEntry {
            id: "a1".into(),
            parent_id: Some("a0".into()),
            timestamp: 1_700_000_000_123,
            kind: EntryKind::Message { message: Arc::new(AgentMessage::user("hi")) },
        };
        let value = serde_json::to_value(&entry).unwrap();
        assert_eq!(value["type"], "message");
        assert_eq!(value["parentId"], "a0");
        assert_eq!(value["timestamp"], 1_700_000_000_123_i64);
        assert_eq!(value["message"]["role"], "user");
        assert_eq!(serde_json::from_value::<SessionEntry>(value).unwrap(), entry);

        let compaction = SessionEntry::new(
            None,
            EntryKind::Compaction {
                summary: "s".into(),
                first_kept_entry_id: Some("k".into()),
                tokens_before: Some(9),
                usage: None,
                provider: None,
                model: None,
                response_provider: None,
                replaces_entry_ids: None,
            },
        );
        let value = serde_json::to_value(&compaction).unwrap();
        assert_eq!(value["firstKeptEntryId"], "k");
        assert!(value.get("replacesEntryIds").is_none());
        assert!(value.get("parentId").is_some_and(Value::is_null));
        assert_eq!(compaction.id.len(), 16);
    }

    #[test]
    fn files_of_the_python_version_are_readable() {
        let entry: SessionEntry = serde_json::from_value(json!({
            "id": "x", "parent_id": "p", "timestamp": 1700000000.5, "type": "compaction",
            "summary": "old", "replaces_entry_ids": ["a", "b"], "first_kept_entry_id": null, "tokens_before": 12
        }))
        .unwrap();
        assert_eq!(entry.parent_id.as_deref(), Some("p"));
        assert_eq!(entry.timestamp, 1_700_000_000_500);
        let EntryKind::Compaction { replaces_entry_ids, tokens_before, .. } = &entry.kind else { panic!() };
        assert_eq!(replaces_entry_ids.as_deref(), Some(&["a".to_owned(), "b".to_owned()][..]));
        assert_eq!(*tokens_before, Some(12));

        let info: SessionEntry = serde_json::from_value(json!({
            "id": "i", "parent_id": null, "timestamp": 1.0, "type": "session_info", "created_at": 1.0, "cwd": "/w", "title": "T"
        }))
        .unwrap();
        assert_eq!(info.kind, EntryKind::SessionInfo { name: Some("T".into()), cwd: Some("/w".into()), created_at: Some(1000) });
        assert_eq!(serde_json::to_value(SessionEntry::name_kind("N")).unwrap(), json!({"type": "session_info", "name": "N"}));
        let label: SessionEntry = serde_json::from_value(json!({"id": "l", "timestamp": 2.0, "type": "label", "target_id": "x", "label": "mark"})).unwrap();
        assert_eq!(label.kind, EntryKind::Label { target_id: "x".into(), label: Some("mark".into()) });
        let leaf: SessionEntry = serde_json::from_value(json!({"id": "f", "timestamp": 2.0, "type": "leaf", "entry_id": "x"})).unwrap();
        assert_eq!(leaf.type_name(), "leaf");
    }

    #[test]
    fn header_is_the_session_line() {
        let header = SessionHeader { version: 2, id: "s1".into(), created_at: 5, cwd: Some("/w".into()), parent_session: None };
        assert_eq!(serde_json::to_value(&header).unwrap(), json!({"type": "session", "version": 2, "id": "s1", "createdAt": 5, "cwd": "/w"}));
    }
}
