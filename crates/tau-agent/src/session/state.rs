//! Replaying entries into the state of one conversation.

use std::collections::HashMap;
use std::sync::Arc;

use crate::message::{AgentMessage, BranchSummaryMessage, CompactionSummaryMessage, CustomMessage};
use crate::session::entry::{EntryKind, SessionEntry};
use crate::session::tree::{SessionTreeError, path_to_entry};

/// Which conversation of the tree to replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Leaf<'a> {
    /// The last entry written: the active conversation of a file.
    #[default]
    Last,
    /// The path that ends at this entry.
    Entry(&'a str),
    /// The empty path before the first entry.
    Root,
}

/// A bookmark on an entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryLabel {
    pub label: String,
    /// When the label was last changed.
    pub timestamp: i64,
}

/// The state of one conversation, derived from the append-only entries.
#[derive(Debug, Clone, Default)]
pub struct SessionState {
    /// The model context: what a run on this conversation starts from.
    pub messages: Vec<Arc<AgentMessage>>,
    /// The entry each context message comes from, index for index.
    pub context_entry_ids: Vec<String>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub thinking_level: Option<String>,
    /// The tip of the replayed path.
    pub leaf_id: Option<String>,
    /// The session's display name. Session-wide, like labels.
    pub name: Option<String>,
    /// Bookmarks by target entry id, from every branch of the tree.
    pub labels: HashMap<String, EntryLabel>,
    /// The replayed path, root first.
    pub path: Vec<SessionEntry>,
}

type Row = (String, Arc<AgentMessage>);

impl SessionState {
    /// Replay the path selected by `leaf`.
    pub fn from_entries(entries: &[SessionEntry], leaf: Leaf<'_>) -> Result<Self, SessionTreeError> {
        let leaf_id = match leaf {
            Leaf::Root => None,
            Leaf::Entry(id) => Some(id.to_owned()),
            Leaf::Last => entries.iter().rev().find(|entry| !matches!(entry.kind, EntryKind::Leaf { .. })).map(|entry| entry.id.clone()),
        };
        let path = match &leaf_id {
            Some(id) => path_to_entry(entries, id)?,
            None => Vec::new(),
        };

        let mut state = SessionState { leaf_id, ..SessionState::default() };
        let mut rows: Vec<Row> = Vec::new();
        for (index, entry) in path.iter().enumerate() {
            match &entry.kind {
                EntryKind::Message { message } => rows.push((entry.id.clone(), Arc::clone(message))),
                EntryKind::CustomMessage { custom_type, content, display, details } => {
                    let message = CustomMessage {
                        custom_type: custom_type.clone(),
                        content: content.clone(),
                        display: *display,
                        details: details.clone(),
                        timestamp: entry.timestamp,
                    };
                    rows.push((entry.id.clone(), Arc::new(AgentMessage::Custom(message))));
                }
                EntryKind::ModelChange { provider, model } => {
                    state.model = Some(model.clone());
                    if provider.is_some() {
                        state.provider.clone_from(provider);
                    }
                }
                EntryKind::ThinkingLevelChange { thinking_level } => state.thinking_level.clone_from(thinking_level),
                EntryKind::Compaction { .. } => rows = apply_compaction(rows, entry, &path[..index]),
                EntryKind::BranchSummary { summary, from_id, .. } => {
                    let message = BranchSummaryMessage { summary: summary.clone(), from_id: from_id.clone().unwrap_or_default(), timestamp: entry.timestamp };
                    rows.push((entry.id.clone(), Arc::new(AgentMessage::BranchSummary(message))));
                }
                // Labels and names are resolved over the whole file below; custom data and
                // legacy leaf pointers are not context.
                EntryKind::Label { .. } | EntryKind::SessionInfo { .. } | EntryKind::Custom { .. } | EntryKind::Leaf { .. } => {}
            }
        }

        // Bookmarks and the name belong to the session, not to one branch.
        for entry in entries {
            match &entry.kind {
                EntryKind::Label { target_id, label } => match label.as_deref().map(str::trim).filter(|label| !label.is_empty()) {
                    Some(label) => {
                        let label = EntryLabel { label: label.to_owned(), timestamp: entry.timestamp };
                        state.labels.insert(target_id.clone(), label);
                    }
                    None => {
                        state.labels.remove(target_id);
                    }
                },
                EntryKind::SessionInfo { name, .. } => {
                    if let Some(name) = name.as_deref().map(str::trim) {
                        state.name = Some(name.to_owned()).filter(|name| !name.is_empty());
                    }
                }
                _ => {}
            }
        }

        let (ids, messages) = rows.into_iter().unzip();
        state.context_entry_ids = ids;
        state.messages = messages;
        state.path = path.into_iter().cloned().collect();
        Ok(state)
    }

    /// The entry a context message comes from.
    pub fn entry_id_of(&self, message_index: usize) -> Option<&str> {
        self.context_entry_ids.get(message_index).map(String::as_str)
    }
}

/// Context after a compaction: the summary, then what the compaction kept.
fn apply_compaction(rows: Vec<Row>, entry: &SessionEntry, path_before: &[&SessionEntry]) -> Vec<Row> {
    let EntryKind::Compaction { summary, first_kept_entry_id, tokens_before, replaces_entry_ids, .. } = &entry.kind else {
        return rows;
    };
    let summary = CompactionSummaryMessage { summary: summary.clone(), tokens_before: tokens_before.unwrap_or(0), timestamp: entry.timestamp };
    let summary_row: Row = (entry.id.clone(), Arc::new(AgentMessage::CompactionSummary(summary)));

    // Files of older versions list the exact entries a summary replaces. That list wins, even
    // when empty, so those sessions replay exactly as they did.
    if let Some(replaced) = replaces_entry_ids {
        let mut retained = Vec::with_capacity(rows.len() + 1);
        let mut summary_row = Some(summary_row);
        for row in rows {
            if !replaced.contains(&row.0) {
                retained.push(row);
            } else if let Some(summary_row) = summary_row.take() {
                retained.push(summary_row);
            }
        }
        retained.extend(summary_row);
        return retained;
    }

    // The boundary is looked up on the whole path, not only among context rows: it may be an
    // entry that produces no message, and an earlier compaction can sit after it.
    let Some(first_kept) = first_kept_entry_id.as_deref().and_then(|id| path_before.iter().position(|path_entry| path_entry.id == id)) else {
        return vec![summary_row];
    };
    let mut by_id: HashMap<String, Arc<AgentMessage>> = rows.into_iter().collect();
    let mut retained = vec![summary_row];
    for path_entry in &path_before[first_kept..] {
        if let Some(message) = by_id.remove(&path_entry.id) {
            retained.push((path_entry.id.clone(), message));
        }
    }
    retained
}

#[cfg(test)]
mod tests {
    use super::*;
    use tau_ai::UserContent;

    fn entry(id: &str, parent: Option<&str>, kind: EntryKind) -> SessionEntry {
        SessionEntry { id: id.into(), parent_id: parent.map(str::to_owned), timestamp: 100, kind }
    }

    fn message(id: &str, parent: Option<&str>, text: &str) -> SessionEntry {
        entry(id, parent, EntryKind::Message { message: Arc::new(AgentMessage::user(text)) })
    }

    fn compaction(id: &str, parent: &str, first_kept: Option<&str>, replaces: Option<Vec<&str>>) -> SessionEntry {
        entry(
            id,
            Some(parent),
            EntryKind::Compaction {
                summary: format!("summary {id}"),
                first_kept_entry_id: first_kept.map(str::to_owned),
                tokens_before: Some(50),
                usage: None,
                provider: None,
                model: None,
                response_provider: None,
                replaces_entry_ids: replaces.map(|ids| ids.into_iter().map(str::to_owned).collect()),
            },
        )
    }

    fn texts(state: &SessionState) -> Vec<String> {
        state.messages.iter().map(|message| format!("{}:{}", message.role(), message.text())).collect()
    }

    #[test]
    fn the_last_entry_selects_the_active_branch() {
        let entries = vec![
            message("a", None, "one"),
            entry("m", Some("a"), EntryKind::ModelChange { provider: Some("openai".into()), model: "gpt".into() }),
            message("b", Some("m"), "two"),
            message("c", Some("a"), "branch"),
            entry("t", Some("c"), EntryKind::ThinkingLevelChange { thinking_level: Some("high".into()) }),
            entry("l", Some("t"), EntryKind::Label { target_id: "b".into(), label: Some(" keep ".into()) }),
            entry("n", Some("l"), SessionEntry::name_kind("My session")),
        ];
        let state = SessionState::from_entries(&entries, Leaf::Last).unwrap();
        assert_eq!(texts(&state), ["user:one", "user:branch"]);
        assert_eq!(state.context_entry_ids, ["a", "c"]);
        assert_eq!(state.model, None, "the model change is on the other branch");
        assert_eq!(state.thinking_level.as_deref(), Some("high"));
        assert_eq!(state.labels["b"].label, "keep");
        assert_eq!(state.name.as_deref(), Some("My session"));
        assert_eq!(state.leaf_id.as_deref(), Some("n"));

        let other = SessionState::from_entries(&entries, Leaf::Entry("b")).unwrap();
        assert_eq!(texts(&other), ["user:one", "user:two"]);
        assert_eq!((other.provider.as_deref(), other.model.as_deref()), (Some("openai"), Some("gpt")));
        let root = SessionState::from_entries(&entries, Leaf::Root).unwrap();
        assert!(root.messages.is_empty() && root.leaf_id.is_none());
        assert_eq!(root.labels.len(), 1);
    }

    #[test]
    fn compaction_keeps_from_the_boundary_on() {
        let entries = vec![
            message("a", None, "one"),
            message("b", Some("a"), "two"),
            entry("x", Some("b"), EntryKind::ThinkingLevelChange { thinking_level: None }),
            message("c", Some("x"), "three"),
            compaction("k", "c", Some("x"), None),
            message("d", Some("k"), "four"),
        ];
        let state = SessionState::from_entries(&entries, Leaf::Last).unwrap();
        assert_eq!(texts(&state), ["compactionSummary:summary k", "user:three", "user:four"]);
        assert_eq!(state.context_entry_ids, ["k", "c", "d"]);
        let AgentMessage::CompactionSummary(summary) = state.messages[0].as_ref() else { panic!() };
        assert_eq!((summary.tokens_before, summary.timestamp), (50, 100));

        let mut unresolved = entries.clone();
        unresolved[4] = compaction("k", "c", Some("missing"), None);
        let state = SessionState::from_entries(&unresolved, Leaf::Last).unwrap();
        assert_eq!(texts(&state), ["compactionSummary:summary k", "user:four"]);
    }

    #[test]
    fn a_second_compaction_reorders_by_path() {
        let entries = vec![
            message("a", None, "one"),
            message("b", Some("a"), "two"),
            compaction("k1", "b", Some("b"), None),
            message("c", Some("k1"), "three"),
            compaction("k2", "c", Some("b"), None),
        ];
        let state = SessionState::from_entries(&entries, Leaf::Last).unwrap();
        assert_eq!(texts(&state), ["compactionSummary:summary k2", "user:two", "compactionSummary:summary k1", "user:three"]);
    }

    #[test]
    fn legacy_replacement_lists_take_precedence() {
        let entries =
            vec![message("a", None, "one"), message("b", Some("a"), "two"), message("c", Some("b"), "three"), compaction("k", "c", Some("c"), Some(vec!["b"]))];
        let state = SessionState::from_entries(&entries, Leaf::Last).unwrap();
        assert_eq!(texts(&state), ["user:one", "compactionSummary:summary k", "user:three"]);
        let mut empty = entries.clone();
        empty[3] = compaction("k", "c", None, Some(vec![]));
        let state = SessionState::from_entries(&empty, Leaf::Last).unwrap();
        assert_eq!(texts(&state), ["user:one", "user:two", "user:three", "compactionSummary:summary k"]);
    }

    #[test]
    fn custom_messages_and_branch_summaries_are_context() {
        let entries = vec![
            entry(
                "a",
                None,
                EntryKind::CustomMessage {
                    custom_type: "ext".into(),
                    content: UserContent::Text("note".into()),
                    display: false,
                    details: serde_json::Value::Null,
                },
            ),
            entry(
                "s",
                Some("a"),
                EntryKind::BranchSummary {
                    summary: "went elsewhere".into(),
                    from_id: Some("a".into()),
                    usage: None,
                    provider: None,
                    model: None,
                    response_provider: None,
                },
            ),
            entry("d", Some("s"), EntryKind::Custom { custom_type: "ext.state".into(), data: serde_json::json!({"n": 1}) }),
        ];
        let state = SessionState::from_entries(&entries, Leaf::Last).unwrap();
        assert_eq!(texts(&state), ["custom:note", "branchSummary:went elsewhere"]);
        assert_eq!(state.path.len(), 3);
    }
}
