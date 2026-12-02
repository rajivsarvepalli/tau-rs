//! Repairs made to the entries of old session files while they are read.
//!
//! The Python version of Tau reads its own oldest files through these same repairs
//! (`tau_agent/session/jsonl.py`), so a file it can open, this version can open too. They are
//! applied to the decoded JSON of a line, before it becomes an entry, and nowhere else.

use serde_json::{Map, Value};

fn kind(value: &Value) -> &str {
    value.get("type").and_then(Value::as_str).unwrap_or_default()
}

fn text(entry: &Map<String, Value>, names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| entry.get(*name).and_then(Value::as_str)).map(str::to_owned)
}

/// A bookmark from before bookmarks named the entry they are on.
pub(crate) fn is_targetless_label(value: &Value) -> bool {
    kind(value) == "label" && value.get("target_id").is_none() && value.get("targetId").is_none()
}

/// Where the bookmarks of such a file go: the first entry a conversation can continue from,
/// or failing that the first ordinary entry.
pub(crate) fn label_target<'a>(entries: impl Iterator<Item = &'a Value> + Clone) -> Option<String> {
    let id = |value: &Value| value.get("id").and_then(Value::as_str).map(str::to_owned);
    let branchable = entries.clone().filter(|value| matches!(kind(value), "message" | "compaction" | "branch_summary")).find_map(id);
    branchable.or_else(|| entries.filter(|value| value.is_object() && !matches!(kind(value), "label" | "leaf")).find_map(id))
}

/// Bring one decoded entry to the shape entries have now.
pub(crate) fn migrate_entry(value: &mut Value, label_target: Option<&str>) {
    if is_targetless_label(value) {
        let Some(entry) = value.as_object_mut() else { return };
        let target = label_target.map(str::to_owned).or_else(|| text(entry, &["parent_id", "parentId"])).or_else(|| text(entry, &["id"]));
        if let Some(target) = target {
            entry.insert("targetId".to_owned(), Value::String(target));
        }
        return;
    }
    if kind(value) != "message" {
        return;
    }
    let Some(entry) = value.as_object_mut() else { return };
    let Some(Value::Object(message)) = entry.get_mut("message") else { return };
    migrate_message(message);
    if message.get("role").and_then(Value::as_str) != Some("custom") {
        return;
    }
    // A custom message used to be stored as a message; it is an entry of its own kind.
    let Some(Value::Object(mut message)) = entry.remove("message") else { return };
    // A message's time is in milliseconds and an entry's, in these files, in seconds.
    if let Some(milliseconds) = message.get("timestamp").and_then(Value::as_f64) {
        entry.insert("timestamp".to_owned(), Value::from(milliseconds / 1000.0));
    }
    entry.insert("type".to_owned(), Value::from("custom_message"));
    let custom_type = message.remove("customType").or_else(|| message.remove("custom_type")).unwrap_or(Value::Null);
    entry.insert("customType".to_owned(), custom_type);
    entry.insert("content".to_owned(), message.remove("content").unwrap_or(Value::Null));
    entry.insert("display".to_owned(), message.remove("display").unwrap_or(Value::Bool(true)));
    entry.insert("details".to_owned(), message.remove("details").unwrap_or(Value::Null));
}

fn text_blocks(content: &str) -> Vec<Value> {
    if content.is_empty() { Vec::new() } else { vec![serde_json::json!({"type": "text", "text": content})] }
}

fn migrate_message(message: &mut Map<String, Value>) {
    match message.get("role").and_then(Value::as_str) {
        Some("user") if message.contains_key("custom_type") || message.contains_key("customType") => {
            let custom_type = message.remove("custom_type").or_else(|| message.get("customType").cloned()).unwrap_or(Value::Null);
            message.insert("role".to_owned(), Value::from("custom"));
            message.insert("customType".to_owned(), custom_type);
            message.entry("display").or_insert(Value::Bool(true));
        }
        Some("assistant") => {
            if let Some(Value::Object(usage)) = message.get_mut("usage")
                && usage.get("cost").is_some_and(Value::is_null)
            {
                usage.remove("cost");
            }
            // Tool calls used to be a list beside the text; they are blocks of the content.
            let calls = message.remove("tool_calls").or_else(|| message.remove("toolCalls"));
            let blocks = match message.get("content") {
                Some(Value::String(content)) => Some(text_blocks(content)),
                None => Some(Vec::new()),
                Some(Value::Array(blocks)) if calls.is_some() => Some(blocks.clone()),
                Some(Value::Null) if calls.is_some() => Some(Vec::new()),
                _ => None,
            };
            if let Some(mut blocks) = blocks {
                if let Some(Value::Array(calls)) = calls {
                    blocks.extend(calls);
                }
                message.insert("content".to_owned(), Value::Array(blocks));
            }
        }
        Some("tool") => {
            message.insert("role".to_owned(), Value::from("toolResult"));
            let name = message.remove("name").or_else(|| message.get("toolName").cloned()).unwrap_or_else(|| Value::from("unknown"));
            message.insert("toolName".to_owned(), name);
            let call_id = message.remove("tool_call_id").or_else(|| message.get("toolCallId").cloned()).unwrap_or_else(|| Value::from(""));
            message.insert("toolCallId".to_owned(), call_id);
            let ok = message.remove("ok").is_none_or(|ok| truthy(&ok));
            message.insert("isError".to_owned(), Value::Bool(!ok));
            if let Some(Value::String(content)) = message.get("content") {
                let blocks = text_blocks(content);
                message.insert("content".to_owned(), Value::Array(blocks));
            } else if !message.contains_key("content") {
                message.insert("content".to_owned(), Value::Array(Vec::new()));
            }
            match (message.remove("data"), message.get_mut("details")) {
                (Some(Value::Object(data)), Some(Value::Object(details))) => {
                    for (key, value) in data {
                        details.entry(key).or_insert(value);
                    }
                }
                (Some(data), None | Some(Value::Null)) if !data.is_null() => {
                    message.insert("details".to_owned(), data);
                }
                _ => {}
            }
            let error = message.remove("error").filter(truthy);
            // No content, content that is null, and empty content are all "nothing to show".
            let empty = !message.get("content").is_some_and(truthy);
            if let (Some(error), true) = (error, empty) {
                message.insert("content".to_owned(), Value::Array(text_blocks(&python_text(&error))));
            }
        }
        _ => {}
    }
}

/// A value as the text Python makes of it (`str()`), for the values an error can be: text
/// as it is, a truth value as `True` or `False`, a whole number in digits. A number with a
/// fraction, a list or a table is written as JSON here, which is close to what Python writes
/// and not always the same.
fn python_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Null => "None".to_owned(),
        other => other.to_string(),
    }
}

/// What Python calls true.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn migrated(mut value: Value, target: Option<&str>) -> Value {
        migrate_entry(&mut value, target);
        value
    }

    #[test]
    fn old_bookmarks_get_a_target() {
        let entries = [
            json!({"type": "session_info", "id": "info"}),
            json!({"type": "label", "id": "mark", "parent_id": "info", "label": "start"}),
            json!({"type": "message", "id": "first"}),
        ];
        assert!(is_targetless_label(&entries[1]));
        assert_eq!(label_target(entries.iter()).as_deref(), Some("first"), "the first entry a conversation can continue from");
        assert_eq!(label_target(entries[..2].iter()).as_deref(), Some("info"), "else the first ordinary entry");
        assert_eq!(migrated(entries[1].clone(), Some("first"))["targetId"], "first");
        assert_eq!(migrated(entries[1].clone(), None)["targetId"], "info", "else its parent");
        let modern = json!({"type": "label", "id": "m", "target_id": "x"});
        assert_eq!(migrated(modern.clone(), Some("first")), modern, "a bookmark that names its entry is left alone");
    }

    #[test]
    fn old_messages_take_their_current_shape() {
        let assistant = json!({"type": "message", "id": "a", "message": {
            "role": "assistant", "content": "calling", "usage": {"input": 1, "cost": null},
            "tool_calls": [{"type": "toolCall", "id": "c1", "name": "read", "arguments": {}}],
        }});
        let message = &migrated(assistant, None)["message"];
        assert_eq!(message["content"], json!([{"type": "text", "text": "calling"}, {"type": "toolCall", "id": "c1", "name": "read", "arguments": {}}]));
        assert!(message.get("tool_calls").is_none() && message["usage"].get("cost").is_none());

        let tool = json!({"type": "message", "id": "t", "message": {
            "role": "tool", "name": "read", "tool_call_id": "c1", "ok": false, "content": "", "error": "no such file", "data": {"path": "a"},
        }});
        let message = &migrated(tool, None)["message"];
        assert_eq!(
            *message,
            json!({"role": "toolResult", "toolName": "read", "toolCallId": "c1", "isError": true,
                   "content": [{"type": "text", "text": "no such file"}], "details": {"path": "a"}})
        );

        let custom = json!({"type": "message", "id": "c", "timestamp": 5.0, "message": {
            "role": "user", "custom_type": "note", "content": "remember", "timestamp": 1700000000123_i64,
        }});
        let moved = migrated(custom, None);
        assert_eq!(
            moved,
            json!({"type": "custom_message", "id": "c", "timestamp": 1700000000.123, "customType": "note", "content": "remember", "display": true, "details": null})
        );
        // The entry's time is the message's, whichever unit the reader takes it for.
        let entry: crate::session::SessionEntry = serde_json::from_value(moved).unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(entry.timestamp, 1_700_000_000_123);

        // Content that is null counts as none, and an error that is not text is written as
        // Python writes it.
        let failed = |content: Value, error: Value| {
            let tool = json!({"type": "message", "id": "t", "message": {"role": "tool", "name": "read", "tool_call_id": "c1", "ok": false, "content": content, "error": error}});
            migrated(tool, None)["message"]["content"].clone()
        };
        assert_eq!(failed(Value::Null, json!("boom")), json!([{"type": "text", "text": "boom"}]));
        assert_eq!(failed(json!([]), json!(true)), json!([{"type": "text", "text": "True"}]));
        assert_eq!(failed(json!(""), json!(404)), json!([{"type": "text", "text": "404"}]));
        assert_eq!(failed(json!("said so"), json!("boom")), json!([{"type": "text", "text": "said so"}]), "content that is there stays");
        assert_eq!(failed(Value::Null, Value::Null), Value::Null, "no error, nothing to put there");

        let current = json!({"type": "message", "id": "u", "message": {"role": "user", "content": "hi"}});
        assert_eq!(migrated(current.clone(), None), current);
    }
}
