use std::sync::Arc;

use serde_json::json;
use tau_agent::AgentMessage;
use tau_agent::session::{EntryKind, Leaf, SessionEntry, SessionState};
use tau_ai::{AssistantMessage, AssistantMessageDiagnostic, StopReason};

use super::super::model::restored_huggingface_route;

const MODEL: &str = "org/model";
const SESSION: &str = "session1";

fn selection(parent: Option<String>, model: &str) -> SessionEntry {
    SessionEntry::new(parent, EntryKind::ModelChange { provider: Some("huggingface".into()), model: model.into() })
}

fn checkpoint(parent: &SessionEntry, model: &str, session_id: &str, route: Option<&str>) -> SessionEntry {
    let mut message = AssistantMessage::from_text("test");
    message.provider = "huggingface".into();
    message.model = model.into();
    message.response_provider = Some("this-is-not-an-automatic-pin".into());
    if route.is_none() {
        message.stop_reason = StopReason::Error;
    }
    message.diagnostics =
        Some(vec![AssistantMessageDiagnostic::new("huggingface_route", json!({"sessionId": session_id, "route": route}).as_object().cloned())]);
    SessionEntry::new(Some(parent.id.clone()), EntryKind::Message { message: Arc::new(AgentMessage::Assistant(message)) })
}

#[test]
fn huggingface_route_replays_only_same_active_branch_model_and_session() {
    let root = selection(None, MODEL);
    let learned = checkpoint(&root, MODEL, SESSION, Some("deepinfra"));
    let sibling = checkpoint(&root, MODEL, SESSION, Some("together"));
    let cleared = checkpoint(&learned, MODEL, SESSION, None);
    let invalid = checkpoint(&learned, MODEL, SESSION, Some("preferred"));
    let wrong_model = checkpoint(&root, "org/other", SESSION, Some("unrelated"));
    let switched = selection(Some(learned.id.clone()), "org/other");
    let switched_back = selection(Some(switched.id.clone()), MODEL);
    let entries = vec![root, learned.clone(), sibling.clone(), cleared.clone(), invalid.clone(), wrong_model.clone(), switched, switched_back];
    for (entry, session, expected) in [
        (&learned, SESSION, Some("deepinfra")),
        (&sibling, SESSION, Some("together")),
        (&cleared, SESSION, None),
        (&invalid, SESSION, Some("deepinfra")),
        (&wrong_model, SESSION, None),
        (&learned, "fork", None),
        (entries.last().unwrap(), SESSION, None),
    ] {
        let state = SessionState::from_entries(&entries, Leaf::Entry(&entry.id)).unwrap();
        assert_eq!(restored_huggingface_route(&state, MODEL, session), expected);
    }
}
