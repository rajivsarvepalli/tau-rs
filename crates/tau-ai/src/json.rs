//! JSON helpers for tool-call arguments: final parsing and best-effort parsing of fragments.

use serde_json::Value;

use crate::message::JsonObject;

/// Key under which unparseable tool arguments are kept, so the agent loop can report the
/// exact text back to the model instead of silently running the tool with no arguments.
pub const RAW_ARGUMENTS_KEY: &str = "_raw_arguments";

/// Parse a complete tool-argument string.
///
/// An empty string means "no arguments". Text that is not a JSON object is preserved under
/// [`RAW_ARGUMENTS_KEY`].
pub fn parse_arguments(text: &str) -> JsonObject {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return JsonObject::new();
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(object)) => object,
        _ => {
            let mut object = JsonObject::new();
            object.insert(RAW_ARGUMENTS_KEY.to_owned(), Value::String(text.to_owned()));
            object
        }
    }
}

/// Best-effort parse of an incomplete JSON object, for live display while arguments stream.
///
/// Closes an open string, drops a dangling escape or an incomplete literal, and closes open
/// containers. When the last member is still incomplete (for example a key without a value),
/// that member is dropped. Returns `None` when nothing sensible can be recovered.
pub fn parse_partial_object(text: &str) -> Option<JsonObject> {
    if let Ok(Value::Object(object)) = serde_json::from_str::<Value>(text) {
        return Some(object);
    }
    let mut candidate = text.trim_end().to_owned();
    for _ in 0..4 {
        let scan = scan(&candidate)?;
        if let Some(repaired) = close(&candidate, &scan)
            && let Ok(Value::Object(object)) = serde_json::from_str::<Value>(&repaired)
        {
            return Some(object);
        }
        // Drop the last (incomplete) member and try again.
        let cut = scan.last_comma?;
        candidate.truncate(cut);
    }
    None
}

struct Scan {
    closers: Vec<char>,
    in_string: bool,
    escaped: bool,
    /// Byte offset of the last comma outside any string.
    last_comma: Option<usize>,
}

fn scan(text: &str) -> Option<Scan> {
    let mut scan = Scan { closers: Vec::new(), in_string: false, escaped: false, last_comma: None };
    for (index, ch) in text.char_indices() {
        if scan.in_string {
            if scan.escaped {
                scan.escaped = false;
            } else if ch == '\\' {
                scan.escaped = true;
            } else if ch == '"' {
                scan.in_string = false;
            }
            continue;
        }
        match ch {
            '"' => scan.in_string = true,
            '{' => scan.closers.push('}'),
            '[' => scan.closers.push(']'),
            '}' | ']' => {
                if scan.closers.pop() != Some(ch) {
                    return None;
                }
            }
            ',' => scan.last_comma = Some(index),
            _ => {}
        }
    }
    if !text.trim_start().starts_with('{') {
        return None;
    }
    Some(scan)
}

fn close(text: &str, scan: &Scan) -> Option<String> {
    let mut out = text.to_owned();
    if scan.in_string {
        if scan.escaped {
            out.pop();
        }
        trim_incomplete_unicode_escape(&mut out);
        out.push('"');
    } else {
        trim_incomplete_literal(&mut out);
    }
    let trimmed_len = out.trim_end().len();
    out.truncate(trimmed_len);
    match out.chars().last() {
        Some(',') => {
            out.pop();
        }
        Some(':') => out.push_str("null"),
        _ => {}
    }
    for closer in scan.closers.iter().rev() {
        out.push(*closer);
    }
    Some(out)
}

/// Remove a trailing `\u` escape that has fewer than four hex digits.
fn trim_incomplete_unicode_escape(text: &mut String) {
    let Some(position) = text.rfind("\\u") else { return };
    let preceding_backslashes = text[..position].chars().rev().take_while(|&ch| ch == '\\').count();
    if preceding_backslashes % 2 == 1 {
        return; // The backslash itself is escaped: "\\u" is literal text.
    }
    let digits = &text[position + 2..];
    if digits.len() < 4 && digits.chars().all(|ch| ch.is_ascii_hexdigit()) {
        text.truncate(position);
    }
}

/// Remove a trailing bare token (number or literal) that is not yet a complete JSON value.
fn trim_incomplete_literal(text: &mut String) {
    let token_start =
        text.char_indices().rev().take_while(|(_, ch)| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '+' | '.')).last().map(|(index, _)| index);
    let Some(start) = token_start else { return };
    let token = &text[start..];
    let complete = matches!(token, "true" | "false" | "null") || serde_json::from_str::<serde_json::Number>(token).is_ok();
    if !complete {
        text.truncate(start);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn partial(text: &str) -> Value {
        Value::Object(parse_partial_object(text).unwrap_or_default())
    }

    #[test]
    fn complete_and_empty_arguments() {
        assert_eq!(Value::Object(parse_arguments(r#"{"a":1}"#)), json!({"a": 1}));
        assert!(parse_arguments("  ").is_empty());
        let raw = parse_arguments("not json");
        assert_eq!(raw[RAW_ARGUMENTS_KEY], "not json");
        let array = parse_arguments("[1]");
        assert_eq!(array[RAW_ARGUMENTS_KEY], "[1]");
    }

    #[test]
    fn partial_objects_close_strings_and_containers() {
        assert_eq!(partial(r#"{"path": "src/ma"#), json!({"path": "src/ma"}));
        assert_eq!(partial(r#"{"a": [1, 2"#), json!({"a": [1, 2]}));
        assert_eq!(partial(r#"{"a": {"b": "c\"#), json!({"a": {"b": "c"}}));
        assert_eq!(partial(r#"{"a": "x\u00"#), json!({"a": "x"}));
        assert_eq!(partial(r#"{"a": 1, "b": tr"#), json!({"a": 1, "b": null}));
        assert_eq!(partial(r#"{"a": 1.5"#), json!({"a": 1.5}));
        assert_eq!(partial(r#"{"a": "x", "b"#), json!({"a": "x"}));
        assert_eq!(partial(r#"{"a": "x", "#), json!({"a": "x"}));
        assert_eq!(partial(r#"{"a":"#), json!({"a": null}));
        assert_eq!(partial("{"), json!({}));
    }

    #[test]
    fn partial_rejects_non_objects_and_mismatched_brackets() {
        assert!(parse_partial_object("[1, 2").is_none());
        assert!(parse_partial_object(r#"{"a": ]"#).is_none());
        assert!(parse_partial_object("").is_none());
    }
}
