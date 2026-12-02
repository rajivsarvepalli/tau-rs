//! Session files end to end: write, reload, branch, and read a file of the Python version.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use tau_agent::AgentMessage;
use tau_agent::session::{EntryKind, JsonlSessionStorage, Leaf, SessionEntry, SessionHeader, SessionState, SessionStorage, parse_session};

fn message(parent: Option<&SessionEntry>, text: &str) -> SessionEntry {
    SessionEntry::new(parent.map(|entry| entry.id.clone()), EntryKind::Message { message: Arc::new(AgentMessage::user(text)) })
}

#[tokio::test]
async fn a_session_file_reloads_into_the_same_conversation_and_supports_branches() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("s.jsonl");
    let storage = JsonlSessionStorage::new(&path, Some(SessionHeader::new("session-1", Some("/work".into()))));
    let first = message(None, "first");
    let second = message(Some(&first), "second");
    let branch = message(Some(&first), "another direction");
    storage.append(&[first.clone(), second.clone()]).await.unwrap();
    storage.append(std::slice::from_ref(&branch)).await.unwrap();

    let read = JsonlSessionStorage::new(&path, None).read().await.unwrap();
    assert_eq!(read.header.as_ref().map(|header| header.id.as_str()), Some("session-1"));
    assert_eq!(read.entries, vec![first.clone(), second.clone(), branch.clone()]);
    let active = SessionState::from_entries(&read.entries, Leaf::Last).unwrap();
    let texts: Vec<String> = active.messages.iter().map(|message| message.text()).collect();
    assert_eq!(texts, ["first", "another direction"], "the last entry written is the active tip");
    let earlier = SessionState::from_entries(&read.entries, Leaf::Entry(&second.id)).unwrap();
    assert_eq!(earlier.messages.len(), 2);
    assert_eq!(earlier.leaf_id.as_deref(), Some(second.id.as_str()));
}

#[test]
fn a_session_file_of_the_python_version_replays_the_same_context() {
    let text = include_str!("fixtures/python_tau_compaction.jsonl");
    let read = parse_session(text);
    assert!(read.skipped.is_empty(), "{:?}", read.skipped);
    assert!(read.header.is_none(), "Python-version files have no header line");
    assert_eq!(read.entries.len(), 5);
    assert_eq!(read.entries[1].timestamp, 2000, "float seconds become milliseconds");
    let state = SessionState::from_entries(&read.entries, Leaf::Last).unwrap();
    let context: Vec<String> = state.messages.iter().map(|message| format!("{}:{}", message.role(), message.text())).collect();
    assert_eq!(
        context,
        ["compactionSummary:legacy summary", "assistant:keep middle", "assistant:after compaction"],
        "the legacy replacement list wins over the boundary, as it did in the Python version"
    );
}

#[test]
fn the_oldest_files_of_the_python_version_are_repaired_the_way_it_repairs_them() {
    let text = concat!(
        r#"{"type":"session_info","id":"info","parent_id":null,"timestamp":1,"created_at":1,"cwd":"/w"}"#,
        "\n",
        r#"{"type":"label","id":"mark","parent_id":"info","timestamp":2,"label":"start"}"#,
        "\n",
        r#"{"type":"message","id":"u","parent_id":"mark","timestamp":3,"message":{"role":"user","content":"go"}}"#,
        "\n",
        r#"{"type":"message","id":"a","parent_id":"u","timestamp":4,"message":{"role":"assistant","content":"calling","tool_calls":[{"type":"toolCall","id":"c1","name":"read","arguments":{}}]}}"#,
        "\n",
        r#"{"type":"message","id":"t","parent_id":"a","timestamp":5,"message":{"role":"tool","name":"read","tool_call_id":"c1","ok":true,"content":"data"}}"#,
        "\n",
    );
    let read = parse_session(text);
    assert!(read.skipped.is_empty(), "{:?}", read.skipped);
    let state = SessionState::from_entries(&read.entries, Leaf::Last).unwrap();
    let context: Vec<String> = state.messages.iter().map(|message| format!("{}:{}", message.role(), message.text())).collect();
    assert_eq!(context, ["user:go", "assistant:calling", "toolResult:data"]);
    assert!(state.messages[1].as_assistant().unwrap().has_tool_calls(), "tool calls that were a list beside the text are part of the message");
    assert_eq!(state.labels.get("u").map(|label| label.label.as_str()), Some("start"), "a bookmark without a target goes to the first message");
    assert!(matches!(&read.entries[0].kind, EntryKind::SessionInfo { cwd: Some(cwd), created_at: Some(1000), .. } if cwd == "/w"));
}
