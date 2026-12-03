//! The session as a tree: showing it, going back to an earlier point, bookmarks, forks.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use tau_agent::AgentMessage;
use tau_agent::session::{EntryKind, EntryLabel, InMemorySessionStorage, JsonlSessionStorage, SessionEntry, SessionHeader, SessionStorage, path_to_entry};

use super::{CodingSession, SessionError, SessionTarget};
use crate::compaction::fallback_summary;
use crate::events::SessionEvent;
use crate::session_manager::new_session_id;

const TITLE_MAX_CHARS: usize = 72;

/// One line of the session tree.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TreeRow {
    pub entry_id: String,
    pub title: String,
    /// How far the row is indented: 0 for the longest line of the conversation, more for
    /// the branches that leave it.
    pub indent: usize,
    /// The point the conversation is at now.
    pub active: bool,
    /// Part of the conversation as it is now.
    pub on_active_path: bool,
    pub is_tool_call: bool,
    /// The bookmark on this entry.
    pub label: Option<String>,
    pub label_timestamp: Option<i64>,
    pub timestamp: i64,
}

/// What going back to an entry did.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchResult {
    pub message: String,
    /// Text to put back into the editor: the user message the conversation went back before.
    pub input_prefill: Option<String>,
}

fn short(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return "(empty)".to_owned();
    }
    if collapsed.chars().count() <= TITLE_MAX_CHARS {
        return collapsed;
    }
    format!("{}…", collapsed.chars().take(TITLE_MAX_CHARS - 1).collect::<String>())
}

/// Whether the conversation can go back to this entry. Tool results are part of the turn
/// that called them, so they are not shown.
fn is_branch_point(entry: &SessionEntry) -> bool {
    match &entry.kind {
        EntryKind::Message { message } => !matches!(message.as_ref(), AgentMessage::ToolResult(_)),
        EntryKind::CustomMessage { .. } | EntryKind::Compaction { .. } | EntryKind::BranchSummary { .. } => true,
        _ => false,
    }
}

pub(crate) fn title(entry: &SessionEntry) -> String {
    match &entry.kind {
        EntryKind::Message { message } => match message.as_ref() {
            AgentMessage::Assistant(assistant) if assistant.has_tool_calls() && assistant.text().trim().is_empty() => {
                let names: Vec<&str> = assistant.tool_calls().map(|call| call.name.as_str()).collect();
                format!("tool call: {}", names.join(", "))
            }
            AgentMessage::BashExecution(bash) => format!("shell: {}", short(&bash.command)),
            message => format!("{}: {}", message.role(), short(&message.text())),
        },
        EntryKind::CustomMessage { custom_type, content, .. } => format!("{custom_type}: {}", short(&content.text())),
        EntryKind::Compaction { summary, .. } => format!("compaction summary: {}", short(summary)),
        EntryKind::BranchSummary { summary, .. } => format!("branch summary: {}", short(summary)),
        _ => entry.type_name().to_owned(),
    }
}

/// The entries in display order with their indentation.
///
/// Among the children of an entry, the one that leads to the longest conversation continues
/// the unindented line. The others are shown first, right under their parent, one level in.
pub(crate) fn layout(entries: &[SessionEntry]) -> Vec<(usize, usize)> {
    let index_of: HashMap<&str, usize> = entries.iter().enumerate().map(|(index, entry)| (entry.id.as_str(), index)).collect();
    let parent_of = |index: usize| entries[index].parent_id.as_deref().and_then(|parent| index_of.get(parent).copied());
    // Entries are appended after their parents, so one backward pass finds every depth.
    let mut depth = vec![1usize; entries.len()];
    let mut children: HashMap<Option<usize>, Vec<usize>> = HashMap::new();
    for index in (0..entries.len()).rev() {
        if let Some(parent) = parent_of(index).filter(|parent| *parent < index) {
            depth[parent] = depth[parent].max(depth[index] + 1);
        }
    }
    for (index, entry) in entries.iter().enumerate() {
        if !matches!(entry.kind, EntryKind::Leaf { .. }) {
            children.entry(parent_of(index).filter(|parent| *parent < index)).or_default().push(index);
        }
    }
    let ordered = |parent: Option<usize>, indent: usize| -> Vec<(usize, usize)> {
        let mut list = children.get(&parent).cloned().unwrap_or_default();
        list.sort_by(|a, b| depth[*b].cmp(&depth[*a]));
        // The stack pops from the end: side branches in the order they were written, then
        // the main line.
        let main = list.first().map(|child| (*child, indent));
        main.into_iter().chain(list.iter().skip(1).rev().map(|child| (*child, indent + 1))).collect()
    };
    let mut rows = Vec::with_capacity(entries.len());
    let mut seen = HashSet::new();
    let mut stack = ordered(None, 0);
    while let Some((index, indent)) = stack.pop() {
        if !seen.insert(index) {
            continue;
        }
        rows.push((index, indent));
        stack.extend(ordered(Some(index), indent));
    }
    rows
}

pub(crate) fn tree_rows(entries: &[SessionEntry], leaf_id: Option<&str>, labels: &HashMap<String, EntryLabel>) -> Vec<TreeRow> {
    let active_path: Vec<&str> =
        leaf_id.and_then(|leaf| path_to_entry(entries, leaf).ok()).map(|path| path.into_iter().map(|entry| entry.id.as_str()).collect()).unwrap_or_default();
    let active = active_path.iter().rev().find(|id| entries.iter().any(|entry| entry.id == **id && is_branch_point(entry))).copied();
    layout(entries)
        .into_iter()
        .map(|(index, indent)| (&entries[index], indent))
        .filter(|(entry, _)| is_branch_point(entry))
        .map(|(entry, indent)| {
            let label = labels.get(&entry.id);
            TreeRow {
                entry_id: entry.id.clone(),
                title: title(entry),
                indent,
                active: active == Some(entry.id.as_str()),
                on_active_path: active_path.contains(&entry.id.as_str()),
                is_tool_call: entry.message().and_then(|message| message.as_assistant()).is_some_and(|assistant| assistant.has_tool_calls()),
                label: label.map(|label| label.label.clone()),
                label_timestamp: label.map(|label| label.timestamp),
                timestamp: entry.timestamp,
            }
        })
        .collect()
}

impl CodingSession {
    /// The session tree, for a picker.
    pub fn tree(&self) -> Vec<TreeRow> {
        let core = self.core();
        tree_rows(&core.entries, core.leaf_id.as_deref(), &core.state.labels)
    }

    /// Set the bookmark on an entry, or remove it with `None`.
    pub async fn set_label(&self, entry_id: &str, label: Option<&str>) -> Result<SessionEntry, SessionError> {
        if !self.core().entries.iter().any(|entry| entry.id == entry_id) {
            return Err(SessionError::Invalid(format!("Unknown session entry: {entry_id}")));
        }
        let label = label.map(str::trim).filter(|label| !label.is_empty()).map(str::to_owned);
        let mut added = self.append(vec![EntryKind::Label { target_id: entry_id.to_owned(), label }], true).await;
        let entry = added.remove(0);
        self.emit(SessionEvent::EntryAppended { entry: entry.clone() }).await;
        Ok(entry)
    }

    /// Go back to an earlier entry. Nothing is deleted: the next message starts a new branch
    /// there. Going back to a user message goes back to just before it and returns its text,
    /// so it can be edited and sent again. With `summarize`, a summary of what is being left
    /// is kept in the new branch's context.
    pub async fn branch_to(
        &self,
        entry_id: &str,
        summarize: bool,
        instructions: Option<&str>,
        replace_instructions: bool,
    ) -> Result<BranchResult, SessionError> {
        self.require_idle("using /tree")?;
        let (selected, abandoned) = {
            let core = self.core();
            let selected = core.entries.iter().find(|entry| entry.id == entry_id).cloned();
            let selected = selected.ok_or_else(|| SessionError::Invalid(format!("Unknown session entry: {entry_id}")))?;
            if !is_branch_point(&selected) {
                return Err(SessionError::Invalid(format!("The conversation cannot go back to entry {entry_id}.")));
            }
            // What the active branch has after the selected entry: only when it is on it.
            let after: Vec<Arc<AgentMessage>> = match core.state.path.iter().position(|entry| entry.id == entry_id) {
                Some(position) => core.state.path[position + 1..]
                    .iter()
                    .filter_map(|entry| match &entry.kind {
                        EntryKind::Message { message } => Some(Arc::clone(message)),
                        EntryKind::CustomMessage { custom_type, content, display, details } => {
                            let custom = tau_agent::CustomMessage {
                                custom_type: custom_type.clone(),
                                content: content.clone(),
                                display: *display,
                                details: details.clone(),
                                timestamp: entry.timestamp,
                            };
                            Some(Arc::new(AgentMessage::Custom(custom)))
                        }
                        _ => None,
                    })
                    .collect(),
                None => Vec::new(),
            };
            (selected, after)
        };

        let mut prefill = None;
        let mut summarized = false;
        let mut target = Some(selected.id.clone());
        let user_text = selected.message().and_then(|message| message.as_user()).map(|user| user.text());
        if summarize && !abandoned.is_empty() {
            let signal = tau_ai::CancellationToken::new();
            let generated = self.summarizer().branch_summary(&abandoned, instructions, replace_instructions, &signal).await;
            let model = self.model();
            let kind = match generated {
                Some(generated) => EntryKind::BranchSummary {
                    summary: generated.text,
                    from_id: Some(selected.id.clone()),
                    usage: generated.usage,
                    provider: Some(model.provider),
                    model: Some(model.model),
                    response_provider: generated.response_provider,
                },
                // Without a model the branch still leaves a trace of what it did.
                None => EntryKind::BranchSummary {
                    summary: fallback_summary(&abandoned),
                    from_id: Some(selected.id.clone()),
                    usage: None,
                    provider: None,
                    model: None,
                    response_provider: None,
                },
            };
            self.core().leaf_id = target.clone();
            let added = self.append(vec![kind], true).await;
            target = added.first().map(|entry| entry.id.clone());
            summarized = true;
        } else if let Some(text) = user_text {
            target = selected.parent_id.clone();
            prefill = Some(text);
        }

        let (messages, recorded) = {
            let mut core = self.core();
            core.leaf_id = target.clone();
            core.refresh_state().map_err(SessionError::Invalid)?;
            if let Some(route) = &core.huggingface_route {
                route.restore(super::model::restored_huggingface_route(&core.state, &core.selection.model, &core.header.id));
            }
            let recorded = (core.state.provider.clone(), core.state.model.clone(), core.state.thinking_level.clone());
            (core.state.messages.clone(), recorded)
        };
        self.shared.harness.replace_messages(messages);

        // The branch may have been written with another model. Keep the one in use, and say
        // so in the file, so the branch records what its next messages were made with.
        let selection = self.core().selection.clone();
        let mut settings = Vec::new();
        if recorded.0.as_deref() != Some(selection.entry.name.as_str()) || recorded.1.as_deref() != Some(selection.model.as_str()) {
            settings.push(EntryKind::ModelChange { provider: Some(selection.entry.name.clone()), model: selection.model.clone() });
        }
        let thinking = selection.thinking.map(|level| level.as_str().to_owned());
        if recorded.2 != thinking {
            settings.push(EntryKind::ThinkingLevelChange { thinking_level: thinking });
        }
        self.append(settings, false).await;
        let messages = self.core().state.messages.clone();
        self.shared.harness.replace_messages(messages);

        let suffix = if summarized { " with a summary of the branch left behind" } else { "" };
        let message = match &prefill {
            Some(_) => format!("Went back to before the selected message{suffix}. Edit it and send it again."),
            None => format!("Went back to the selected entry{suffix}."),
        };
        Ok(BranchResult { message, input_prefill: prefill })
    }

    /// Copy the conversation up to an entry (or as it is now) into a new session, and switch
    /// to it. The original session is left untouched.
    /// Send the last thing the person asked again, from the point just before it.
    ///
    /// Nothing is deleted: the answer that was rejected stays in the tree, reachable with `/tree`,
    /// because "that was wrong" is not the same as "never show it to me again" -- and the second
    /// attempt may be worse. This is the mirror image of going back to before a file changed: the
    /// conversation moves, the record does not.
    ///
    /// `extra` is appended to the original text as its own paragraph, which makes a retry with
    /// guidance (`/retry focus on the lock ordering`) the same operation as a bare retry rather than
    /// a different one: the instruction is part of what the model is asked, not a mode the session
    /// switches into.
    pub async fn retry(&self, extra: &str) -> Result<String, SessionError> {
        self.require_idle("retrying")?;
        // The active branch, last user entry first. `line()` rather than `messages()`, because an
        // entry is what a branch point is named by, and a message has no id to go back to.
        let last_user = self
            .line()
            .into_iter()
            .rev()
            .find(|entry| entry.message().and_then(|message| message.as_user()).is_some())
            .ok_or_else(|| SessionError::Invalid("There is nothing to retry: you have not asked for anything yet.".to_owned()))?;

        // Where the abandoned branch ended, before the conversation moves. A person who opens
        // `/tree` after a few retries should be able to tell why a line stops: several dead ends
        // with no reason are harder to read than one.
        let abandoned = self.leaf_id();
        let branch = self.branch_to(&last_user.id, false, None, false).await?;
        let original = branch.input_prefill.ok_or_else(|| {
            // `branch_to` hands back the text only when it went back before a user message, which is
            // exactly what was asked for above. Reaching here means the two disagree.
            SessionError::Invalid("The last thing you asked could not be read back. /tree shows the branch.".to_owned())
        })?;
        // Only a branch that carries no bookmark of its own gets one. A label is something a person
        // wrote on purpose -- `/label before the refactor` -- and a retry overwriting it would be a
        // tool quietly destroying the one annotation the person made themselves.
        if let Some(entry_id) = abandoned
            && !self.tree().into_iter().any(|row| row.entry_id == entry_id && row.label.is_some())
        {
            // The label is written on the abandoned branch, which is no longer the active one; that
            // is exactly where it belongs, and `set_label` records it without moving the conversation
            // back to it.
            let _ = self.set_label(&entry_id, Some("retried")).await;
        }
        let extra = extra.trim();
        let text = if extra.is_empty() { original } else { format!("{original}\n\n{extra}") };
        self.prompt(&text, crate::session::PromptOptions::default()).await?;
        Ok(text)
    }

    pub async fn fork(&self, entry_id: Option<&str>) -> Result<Self, SessionError> {
        self.require_idle("forking")?;
        let (path, beneath) = {
            let core = self.core();
            let leaf = entry_id.map(str::to_owned).or_else(|| core.leaf_id.clone());
            let Some(leaf) = leaf else { return Err(SessionError::Invalid("There is nothing to fork yet.".to_owned())) };
            let path = path_to_entry(&core.entries, &leaf).map_err(|error| SessionError::Invalid(error.to_string()))?;
            let beneath = if core.materialized || self.is_unsaved() { Some(core.header.id.clone()) } else { core.header.parent_session.clone() };
            (path.into_iter().cloned().collect::<Vec<_>>(), beneath)
        };
        // A session that only has its settings so far has no conversation to copy.
        if !path.iter().any(is_branch_point) {
            return Err(SessionError::Invalid("There is nothing to fork yet.".to_owned()));
        }
        // The parent is a session that can be found again. One that is saved and has not
        // been written yet (the copy of a session of the Python version, before anything is
        // said in it) will never have a file if it is left now: its own parent is named.
        let session_id = new_session_id();
        let mut header = SessionHeader::new(&session_id, Some(self.shared.cwd.display().to_string()));
        header.parent_session = beneath;
        if self.is_unsaved() {
            // A session that is not saved forks into one that is not saved.
            let memory = InMemorySessionStorage::new(Some(header), path);
            return self.switch(SessionTarget::Ephemeral, Some(Arc::new(memory))).await;
        }
        let file = self.shared.manager.session_path(&self.shared.cwd, &session_id)?;
        JsonlSessionStorage::new(&file, Some(header)).append(&path).await?;
        let switched = self.switch_to(SessionTarget::File(file.clone())).await;
        if switched.is_err() {
            // The copy was made for a session that did not open. It must not stay in the lists.
            let _ = std::fs::remove_file(&file);
        }
        switched
    }
}
