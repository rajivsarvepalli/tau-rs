//! A log of failed model requests, for finding out afterwards what a provider said.
//!
//! One JSON line per failure in `<Tau home>/logs/provider-errors.jsonl`. It records the
//! error and the provider's own details, never the conversation.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::json;
use tau_ai::{AssistantMessage, now_ms};

use crate::paths::TauPaths;

const LOG_FILE: &str = "provider-errors.jsonl";
/// The log is rotated once it is this large; one older file is kept.
const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;

pub fn log_path(paths: &TauPaths) -> PathBuf {
    paths.logs_dir().join(LOG_FILE)
}

fn append(path: &Path, line: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if std::fs::metadata(path).is_ok_and(|metadata| metadata.len() > MAX_LOG_BYTES) {
        let _ = std::fs::rename(path, path.with_extension("jsonl.1"));
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(line.as_bytes())
}

/// Record a failed response. Returns the log's path when the record was written; a log
/// that cannot be written is not worth failing anything over.
pub fn log_failed_response(paths: &TauPaths, session_id: &str, cwd: &Path, phase: &str, message: &AssistantMessage) -> Option<PathBuf> {
    let record = json!({
        "timestamp": now_ms(),
        "sessionId": session_id,
        "cwd": cwd,
        "phase": phase,
        "provider": message.provider,
        "api": message.api,
        "model": message.model,
        "responseModel": message.response_model,
        "responseId": message.response_id,
        "stopReason": message.stop_reason,
        "errorMessage": message.error_message,
        "diagnostics": message.diagnostics,
    });
    let path = log_path(paths);
    append(&path, &format!("{record}\n")).ok().map(|()| path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tau_ai::{AssistantMessageDiagnostic, StopReason};

    #[test]
    fn a_failure_is_one_line_with_the_providers_details_and_no_conversation() {
        let directory = tempfile::tempdir().unwrap();
        let paths = TauPaths::new(directory.path().join(".tau"), directory.path().join(".agents"));
        let mut message = AssistantMessage::failure("claude", StopReason::Error, "overloaded_error: try again");
        message.provider = "anthropic".to_owned();
        let details = json!({"status_code": 529, "request_id": "req_1"}).as_object().cloned();
        message.diagnostics = Some(vec![AssistantMessageDiagnostic::new("provider_error", details)]);
        let path = log_failed_response(&paths, "s1", Path::new("/work"), "agent_loop", &message).unwrap();
        log_failed_response(&paths, "s1", Path::new("/work"), "agent_loop", &message).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<serde_json::Value> = text.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["provider"], "anthropic");
        assert_eq!(lines[0]["errorMessage"], "overloaded_error: try again");
        assert_eq!(lines[0]["diagnostics"][0]["details"]["status_code"], 529);
        assert!(lines[0].get("messages").is_none() && lines[0].get("content").is_none());
    }
}
