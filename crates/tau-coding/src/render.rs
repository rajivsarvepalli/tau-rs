//! Turning session events into terminal output for the non-interactive modes.
//!
//! - `text`: only the final answer, on standard output. Made for pipes.
//! - `json`: every event as one JSON line.
//! - `transcript`: the answer as it streams, with tool calls and progress on standard error.

use std::io::Write;
use std::path::Path;

use tau_agent::{AgentEvent, AgentMessage};
use tau_ai::{AssistantMessageEvent, JsonObject, StopReason};

use crate::compaction::CompactionReason;
use crate::events::{NoticeLevel, SessionEvent};

/// How a non-interactive run writes its output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutputMode {
    #[default]
    Text,
    Json,
    Transcript,
}

const DIM: &str = "\x1b[2m";
const RED: &str = "\x1b[31m";
const GREEN: &str = "\x1b[32m";
const CYAN: &str = "\x1b[36m";
const RESET: &str = "\x1b[0m";
/// Lines of tool output a transcript shows before cutting.
const TRANSCRIPT_RESULT_LINES: usize = 12;

fn shown_path(path: &str, cwd: Option<&Path>) -> String {
    let relative = cwd.and_then(|cwd| Path::new(path).strip_prefix(cwd).ok());
    relative.map_or_else(|| path.to_owned(), |relative| relative.display().to_string())
}

/// A one-line description of a tool call, for transcripts and tool lists.
pub fn tool_call_title(name: &str, arguments: &JsonObject, cwd: Option<&Path>) -> String {
    let text = |key: &str| arguments.get(key).and_then(|value| value.as_str());
    let number = |key: &str| arguments.get(key).and_then(|value| value.as_u64());
    match name {
        "bash" => {
            let command = text("command").unwrap_or_default();
            let first = command.lines().next().unwrap_or_default();
            let more = if command.lines().count() > 1 { " …" } else { "" };
            format!("$ {first}{more}")
        }
        "read" => {
            let path = shown_path(text("path").unwrap_or("?"), cwd);
            match (number("offset"), number("limit")) {
                (Some(offset), Some(limit)) => format!("read {path}:{offset}-{}", offset + limit.saturating_sub(1)),
                (Some(offset), None) => format!("read {path}:{offset}-"),
                (None, Some(limit)) => format!("read {path}:1-{limit}"),
                (None, None) => format!("read {path}"),
            }
        }
        "write" => {
            let lines = text("content").map_or(0, |content| content.lines().count());
            format!("write {} ({lines} lines)", shown_path(text("path").unwrap_or("?"), cwd))
        }
        "edit" => {
            let edits = arguments.get("edits").and_then(|edits| edits.as_array()).map_or(1, Vec::len);
            let count = if edits == 1 { "1 edit".to_owned() } else { format!("{edits} edits") };
            format!("edit {} ({count})", shown_path(text("path").unwrap_or("?"), cwd))
        }
        _ => {
            let hint = ["path", "query", "pattern", "url", "name", "command"].iter().find_map(|key| text(key));
            match hint {
                Some(hint) => format!("{name} {}", hint.lines().next().unwrap_or_default()),
                None => name.to_owned(),
            }
        }
    }
}

/// Renders the events of one run.
pub struct PrintRenderer<'a> {
    mode: OutputMode,
    out: &'a mut dyn Write,
    err: &'a mut dyn Write,
    color: bool,
    cwd: Option<&'a Path>,
    last_text: String,
    failed: bool,
    errors: Vec<String>,
    /// Text has been streamed to `out` and its line is not finished.
    line_open: bool,
}

impl std::fmt::Debug for PrintRenderer<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("PrintRenderer").field("mode", &self.mode).field("failed", &self.failed).finish_non_exhaustive()
    }
}

impl<'a> PrintRenderer<'a> {
    /// `color` styles what goes to `err`; `cwd` shortens paths in tool calls.
    pub fn new(mode: OutputMode, out: &'a mut dyn Write, err: &'a mut dyn Write, color: bool, cwd: Option<&'a Path>) -> Self {
        Self { mode, out, err, color, cwd, last_text: String::new(), failed: false, errors: Vec::new(), line_open: false }
    }

    fn note(&mut self, style: &str, text: &str) {
        self.close_line();
        let _ = if self.color { writeln!(self.err, "{style}{text}{RESET}") } else { writeln!(self.err, "{text}") };
    }

    fn close_line(&mut self) {
        if self.line_open {
            let _ = writeln!(self.out);
            let _ = self.out.flush();
            self.line_open = false;
        }
    }

    /// Track whether the run, as it stands, has failed. A successful retry clears a failure.
    fn track(&mut self, event: &SessionEvent) {
        match event {
            SessionEvent::AutoRetryEnd { success: true, .. } => {
                self.failed = false;
                self.errors.clear();
            }
            SessionEvent::Agent(AgentEvent::MessageEnd { message }) => {
                if let AgentMessage::Assistant(assistant) = message.as_ref() {
                    self.last_text = assistant.text();
                    self.failed = assistant.stop_reason == StopReason::Error;
                    if assistant.stop_reason.is_failure() {
                        self.errors.extend(assistant.error_message.clone());
                    }
                }
            }
            _ => {}
        }
    }

    fn transcript(&mut self, event: &SessionEvent) {
        match event {
            SessionEvent::Agent(AgentEvent::MessageUpdate { assistant_message_event: AssistantMessageEvent::TextDelta { delta, .. }, .. }) => {
                let _ = write!(self.out, "{delta}");
                let _ = self.out.flush();
                self.line_open = !delta.ends_with('\n');
            }
            SessionEvent::Agent(AgentEvent::ToolExecutionStart { tool_name, args, .. }) => {
                let title = tool_call_title(tool_name, args, self.cwd);
                self.note(CYAN, &title);
            }
            SessionEvent::Agent(AgentEvent::ToolExecutionEnd { tool_name, result, is_error, .. }) => {
                let (mark, style) = if *is_error { ("✗", RED) } else { ("✓", GREEN) };
                self.note(style, &format!("{mark} {tool_name}"));
                let text = result.text_content();
                let lines: Vec<&str> = text.lines().collect();
                for line in lines.iter().take(TRANSCRIPT_RESULT_LINES) {
                    self.note(DIM, &format!("  {line}"));
                }
                if lines.len() > TRANSCRIPT_RESULT_LINES {
                    self.note(DIM, &format!("  … {} more lines", lines.len() - TRANSCRIPT_RESULT_LINES));
                }
            }
            // The message says which attempt, after what, and in how long.
            SessionEvent::Agent(AgentEvent::ProviderRetry { message, .. }) => self.note(DIM, &format!("… {message}")),
            SessionEvent::Agent(AgentEvent::MessageEnd { message }) => {
                if let AgentMessage::Assistant(assistant) = message.as_ref() {
                    if let (true, Some(error)) = (assistant.stop_reason.is_failure(), &assistant.error_message) {
                        self.note(RED, &format!("Error: {error}"));
                    }
                    self.close_line();
                }
            }
            SessionEvent::CompactionStart { reason } => {
                let why = match reason {
                    CompactionReason::Manual => "on request",
                    CompactionReason::Threshold => "the context is nearly full",
                    CompactionReason::Overflow => "the request did not fit the model's context",
                };
                self.note(DIM, &format!("… compacting the conversation ({why})"));
            }
            SessionEvent::CompactionEnd { error_message: Some(error), .. } => self.note(RED, &format!("Compaction failed: {error}")),
            SessionEvent::AutoRetryStart { .. } => self.note(DIM, "… trying again"),
            SessionEvent::Notice { level, message, .. } => {
                let style = if *level == NoticeLevel::Info { DIM } else { RED };
                self.note(style, message);
            }
            _ => {}
        }
    }

    pub fn render(&mut self, event: &SessionEvent) {
        self.track(event);
        match self.mode {
            OutputMode::Text => {
                // Problems still belong on standard error, where they do not pollute a pipe.
                if let SessionEvent::Notice { level: NoticeLevel::Warning | NoticeLevel::Error, message, .. } = event {
                    let _ = writeln!(self.err, "{message}");
                }
            }
            OutputMode::Json => {
                if let Ok(line) = serde_json::to_string(event) {
                    let _ = writeln!(self.out, "{line}");
                    let _ = self.out.flush();
                }
            }
            OutputMode::Transcript => self.transcript(event),
        }
    }

    /// Write what is left to write. Returns whether the run succeeded.
    pub fn finish(mut self) -> bool {
        self.close_line();
        if self.mode == OutputMode::Text {
            if self.failed {
                for error in &self.errors {
                    let _ = writeln!(self.err, "Error: {error}");
                }
            } else if !self.last_text.is_empty() {
                let _ = writeln!(self.out, "{}", self.last_text.trim_end_matches('\n'));
            }
        }
        let _ = self.out.flush();
        let _ = self.err.flush();
        !self.failed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tau_agent::AgentToolResult;
    use tau_ai::AssistantMessage;

    fn message_end(message: AssistantMessage) -> SessionEvent {
        SessionEvent::Agent(AgentEvent::MessageEnd { message: Arc::new(AgentMessage::Assistant(message)) })
    }

    fn run(mode: OutputMode, events: &[SessionEvent]) -> (String, String, bool) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut renderer = PrintRenderer::new(mode, &mut out, &mut err, false, Some(Path::new("/work")));
        for event in events {
            renderer.render(event);
        }
        let ok = renderer.finish();
        (String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap(), ok)
    }

    fn arguments(value: serde_json::Value) -> JsonObject {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn text_mode_prints_only_the_final_answer() {
        let events = [message_end(AssistantMessage::from_text("thinking out loud")), message_end(AssistantMessage::from_text("the answer\n"))];
        assert_eq!(run(OutputMode::Text, &events), ("the answer\n".to_owned(), String::new(), true));
    }

    #[test]
    fn a_failure_goes_to_standard_error_and_a_successful_retry_clears_it() {
        let failed = message_end(AssistantMessage::failure("m", StopReason::Error, "overloaded"));
        assert_eq!(run(OutputMode::Text, std::slice::from_ref(&failed)), (String::new(), "Error: overloaded\n".to_owned(), false));
        let events = [failed, SessionEvent::AutoRetryEnd { success: true, attempt: 1, final_error: None }, message_end(AssistantMessage::from_text("fine"))];
        assert_eq!(run(OutputMode::Text, &events), ("fine\n".to_owned(), String::new(), true));
        // Stopping on purpose is not a failure.
        let aborted = message_end(AssistantMessage::failure("m", StopReason::Aborted, "Operation aborted"));
        assert!(run(OutputMode::Text, &[aborted]).2);
    }

    #[test]
    fn a_request_that_is_tried_again_is_said_once_in_the_providers_words() {
        let said = "Retrying after HTTP 503 in 0.25s (2/3)";
        let retry = SessionEvent::Agent(AgentEvent::ProviderRetry { attempt: 2, max_attempts: 3, delay_ms: 250, message: said.to_owned() });
        let events = [retry, message_end(AssistantMessage::from_text("fine"))];
        // A transcript says it on standard error, once. The answer alone has no place for
        // it. The JSON has the event.
        let (_, err, ok) = run(OutputMode::Transcript, &events);
        assert_eq!((err.as_str(), ok), (format!("… {said}\n").as_str(), true));
        assert_eq!(run(OutputMode::Text, &events), ("fine\n".to_owned(), String::new(), true));
        let (out, err, _) = run(OutputMode::Json, &events);
        assert_eq!((out.matches("\"type\":\"provider_retry\"").count(), out.matches(said).count(), err.as_str()), (1, 1, ""));
    }

    #[test]
    fn json_mode_writes_one_event_per_line() {
        let (out, _, ok) = run(OutputMode::Json, &[SessionEvent::Agent(AgentEvent::AgentStart), SessionEvent::AgentSettled]);
        assert_eq!(out, "{\"type\":\"agent_start\"}\n{\"type\":\"agent_settled\"}\n");
        assert!(ok);
    }

    #[test]
    fn a_transcript_streams_text_and_reports_tools_on_standard_error() {
        let partial = Arc::new(AssistantMessage::from_text("Looking"));
        let delta = |text: &str| {
            SessionEvent::Agent(AgentEvent::MessageUpdate {
                message: Arc::clone(&partial),
                assistant_message_event: AssistantMessageEvent::TextDelta { content_index: 0, delta: text.to_owned(), partial: Arc::clone(&partial) },
            })
        };
        let events = [
            delta("Looking "),
            delta("now."),
            SessionEvent::Agent(AgentEvent::ToolExecutionStart {
                tool_call_id: "1".into(),
                tool_name: "bash".into(),
                args: arguments(serde_json::json!({"command": "ls\npwd"})),
            }),
            SessionEvent::Agent(AgentEvent::ToolExecutionEnd {
                tool_call_id: "1".into(),
                tool_name: "bash".into(),
                result: AgentToolResult::text("a\nb"),
                is_error: false,
            }),
            delta("Done."),
        ];
        let (out, err, ok) = run(OutputMode::Transcript, &events);
        assert_eq!(out, "Looking now.\nDone.\n");
        assert_eq!(err, "$ ls …\n✓ bash\n  a\n  b\n");
        assert!(ok);
    }

    #[test]
    fn tool_calls_have_short_titles() {
        let cwd = Some(Path::new("/work"));
        assert_eq!(tool_call_title("read", &arguments(serde_json::json!({"path": "/work/src/a.rs", "offset": 10, "limit": 5})), cwd), "read src/a.rs:10-14");
        assert_eq!(tool_call_title("write", &arguments(serde_json::json!({"path": "b.txt", "content": "1\n2\n"})), cwd), "write b.txt (2 lines)");
        assert_eq!(tool_call_title("edit", &arguments(serde_json::json!({"path": "b.txt", "edits": [{}, {}]})), cwd), "edit b.txt (2 edits)");
        assert_eq!(tool_call_title("search", &arguments(serde_json::json!({"query": "tau"})), cwd), "search tau");
        assert_eq!(tool_call_title("ping", &JsonObject::new(), cwd), "ping");
    }
}
