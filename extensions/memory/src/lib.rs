//! Persistent notes the agent keeps between sessions.
//!
//! Tau has project instructions (`AGENTS.md`, written by you) and settings (`state.json`,
//! written by Tau), but nothing the *agent* writes down on its own and reads back next time.
//! This extension adds that: a short list of notes saved in `~/.tau/memory.md`. Notes already
//! saved are folded into the system prompt when a session opens, and the model adds or removes
//! them with the `remember` and `forget` tools.
//!
//! Try it:
//!
//! ```text
//! tau install extensions/memory
//! tau "remember that this project builds with cargo nextest"
//! ```

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tau_coding::extensions::prelude::*;
use tau_coding::fsutil::{FileLock, write_private_atomic};
use tau_coding::paths::TauPaths;

/// The notes file, written by Tau beside its other remembered state.
pub const MEMORY_FILE: &str = "memory.md";
/// A note is one line; the whole file is kept small so it stays worth putting in the prompt.
const MAX_NOTES: usize = 200;
const MAX_NOTE_CHARS: usize = 400;
const MAX_FILE_BYTES: u64 = 256 * 1024;

/// The remembered notes, in the order they were saved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Memory {
    pub notes: Vec<String>,
}

fn memory_path(paths: &TauPaths) -> PathBuf {
    paths.home.join(MEMORY_FILE)
}

/// Read one note per non-empty line, trimmed and with a leading list marker removed, so a file
/// a person edits by hand reads the same as one the agent wrote.
fn parse(text: &str) -> Vec<String> {
    let mut notes = Vec::new();
    for line in text.lines() {
        let note = line.trim().trim_start_matches("- ").trim_start_matches("* ").trim();
        if note.is_empty() || note.starts_with('#') {
            continue;
        }
        let note = collapse(note);
        if !notes.contains(&note) {
            notes.push(note);
        }
    }
    notes.truncate(MAX_NOTES);
    notes
}

/// Turn any whitespace run (including newlines a caller slipped in) into single spaces, so one
/// note stays one line and cannot forge the next one.
fn collapse(note: &str) -> String {
    let mut out = String::with_capacity(note.len());
    let mut space = false;
    for ch in note.chars() {
        if ch.is_whitespace() {
            space = !out.is_empty();
        } else {
            if space {
                out.push(' ');
            }
            space = false;
            out.push(ch);
        }
    }
    out.chars().take(MAX_NOTE_CHARS).collect()
}

impl Memory {
    /// Read the notes file. A missing or oversized file is empty memory; it is never fatal, so
    /// opening a session cannot fail because of this extension.
    pub fn load(paths: &TauPaths) -> Memory {
        Memory { notes: Self::load_at(&memory_path(paths)) }
    }

    fn load_at(path: &Path) -> Vec<String> {
        match std::fs::metadata(path) {
            Ok(meta) if meta.len() > MAX_FILE_BYTES => return Vec::new(),
            Err(_) => return Vec::new(),
            Ok(_) => {}
        }
        std::fs::read_to_string(path).map(|text| parse(&text)).unwrap_or_default()
    }

    /// Apply one change under the file's lock and write it back atomically, returning the notes
    /// that remain. Read-modify-write together so two sessions do not overwrite each other.
    fn update(paths: &TauPaths, change: impl FnOnce(&mut Vec<String>)) -> Result<Vec<String>, String> {
        let path = memory_path(paths);
        let _lock = FileLock::acquire(&path).map_err(|error| format!("could not lock the memory file: {error}"))?;
        let mut notes = Self::load_at(&path);
        change(&mut notes);
        notes.truncate(MAX_NOTES);
        let text = if notes.is_empty() { String::new() } else { notes.iter().map(|note| format!("{note}\n")).collect() };
        write_private_atomic(&path, text.as_bytes()).map_err(|error| format!("could not save the memory file: {error}"))?;
        Ok(notes)
    }

    /// The system-prompt body for the saved notes: `None` when there are none, so the prompt is
    /// not padded with an empty section.
    fn prompt_body(notes: &[String]) -> Option<String> {
        if notes.is_empty() {
            return None;
        }
        let lines: Vec<String> = notes.iter().map(|note| format!("- {note}")).collect();
        Some(format!(
            "Things you asked to remember from earlier sessions:\n{}\n\n\
             Use these silently; do not repeat them back unless asked. When the user says to \
             remember something durable, call the remember tool with one short line. When they \
             say to forget it, call forget.",
            lines.join("\n")
        ))
    }
}

struct MemoryExtension;

impl Extension for MemoryExtension {
    fn name(&self) -> &str {
        "memory"
    }

    fn register(&self, api: &mut ExtensionApi<'_>) {
        let paths = api.paths().clone();
        let notes = Memory::load(&paths).notes;
        if let Some(body) = Memory::prompt_body(&notes) {
            api.add_prompt_section(Some("Remembered notes"), &body);
        }
        api.add_prompt_guideline("Only call remember for facts worth keeping across sessions; never store secrets or keys.");

        let remember_paths = paths.clone();
        api.register_tool(
            AgentTool::new(
                "remember",
                "Save one short line to remember across sessions.",
                json!({"type": "object", "properties": {"note": {"type": "string", "description": "One durable fact, as a single line."}}, "required": ["note"]}),
                move |arguments: JsonObject, _context: ToolContext| {
                    let paths = remember_paths.clone();
                    async move {
                        let note = arguments.get("note").and_then(Value::as_str).map(collapse).unwrap_or_default();
                        if note.is_empty() {
                            return Err(ToolError::new("The note is empty."));
                        }
                        let saved = Memory::update(&paths, |notes| {
                            if !notes.contains(&note) {
                                notes.push(note.clone());
                            }
                        })
                        .map_err(ToolError::new)?;
                        Ok(Memory::memory_result(&saved, format!("Remembered: {note}")))
                    }
                },
            )
            .with_prompt_snippet("Save one short line to remember across sessions."),
        );

        let forget_paths = paths.clone();
        api.register_tool(
            AgentTool::new(
                "forget",
                "Remove a remembered line by its text, or list them when the text matches none.",
                json!({"type": "object", "properties": {"note": {"type": "string", "description": "The exact remembered line to remove."}}, "required": ["note"]}),
                move |arguments: JsonObject, _context: ToolContext| {
                    let paths = forget_paths.clone();
                    async move {
                        let wanted = arguments.get("note").and_then(Value::as_str).map(collapse).unwrap_or_default();
                        if wanted.is_empty() {
                            return Err(ToolError::new("Name the note to forget."));
                        }
                        let mut removed = false;
                        let saved = Memory::update(&paths, |notes| {
                            let before = notes.len();
                            notes.retain(|note| note != &wanted);
                            removed = notes.len() != before;
                        })
                        .map_err(ToolError::new)?;
                        let message = match removed {
                            true => format!("Forgot: {wanted}"),
                            false => "No remembered line matched. Use list_memories to see them.".to_owned(),
                        };
                        Ok(Memory::memory_result(&saved, message))
                    }
                },
            )
            .with_prompt_snippet("Remove a remembered line."),
        );

        api.register_tool(
            AgentTool::new(
                "list_memories",
                "List every line remembered across sessions.",
                json!({"type": "object", "properties": {}}),
                move |_arguments: JsonObject, _context: ToolContext| {
                    let paths = paths.clone();
                    async move {
                        let notes = tokio::task::spawn_blocking(move || Memory::load(&paths).notes).await.map_err(|error| ToolError::new(error.to_string()))?;
                        Ok(Memory::memory_result(
                            &notes,
                            if notes.is_empty() { "Nothing remembered yet.".to_owned() } else { format!("{} remembered lines.", notes.len()) },
                        ))
                    }
                },
            )
            .with_prompt_snippet("List what is remembered across sessions."),
        );
    }
}

impl Memory {
    /// A tool result that shows the caller the whole current list, so it never has to re-read.
    fn memory_result(notes: &[String], message: String) -> AgentToolResult {
        let body = if notes.is_empty() {
            message
        } else {
            format!("{message}\nNow remembered:\n{}", notes.iter().map(|note| format!("- {note}")).collect::<Vec<_>>().join("\n"))
        };
        AgentToolResult::text(body).with_details(json!({"notes": notes}))
    }
}

/// The entry point `tau install` looks for.
pub fn extension() -> Arc<dyn Extension> {
    Arc::new(MemoryExtension)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tau_coding::testing::ScriptedSession;
    use tau_coding::testing::fake::FakeTurn;

    fn paths(dir: &tempfile::TempDir) -> TauPaths {
        TauPaths::new(dir.path().join("tau"), dir.path().join("agents"))
    }

    #[test]
    fn parse_collapses_dedupes_and_skips_blank_lines() {
        let notes = parse("# Memory\n\n- one   two\none two\n* three\n\n");
        assert_eq!(notes, ["one two", "three"], "a duplicate written two ways counts once, list markers are ignored");
    }

    #[test]
    fn a_note_cannot_forge_a_second_line() {
        assert_eq!(collapse("first\nsecond\tthird"), "first second third");
    }

    #[test]
    fn notes_round_trip_and_prompt_body_only_appears_when_present() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        std::fs::create_dir_all(&paths.home).unwrap();
        assert!(Memory::load(&paths).notes.is_empty());
        assert!(Memory::prompt_body(&[]).is_none());

        Memory::update(&paths, |notes| notes.push("uses cargo nextest".to_owned())).unwrap();
        Memory::update(&paths, |notes| notes.push("prefers terse answers".to_owned())).unwrap();
        let loaded = Memory::load(&paths);
        assert_eq!(loaded.notes, ["uses cargo nextest", "prefers terse answers"]);
        let body = Memory::prompt_body(&loaded.notes).unwrap();
        assert!(body.contains("- uses cargo nextest") && body.contains("- prefers terse answers"), "{body}");
    }

    #[test]
    fn a_damaged_file_is_empty_memory_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        std::fs::create_dir_all(&paths.home).unwrap();
        // Too large to trust.
        std::fs::write(memory_path(&paths), vec![b'x'; (MAX_FILE_BYTES + 1) as usize]).unwrap();
        assert!(Memory::load(&paths).notes.is_empty());
    }

    #[tokio::test]
    async fn remembering_a_note_saves_it_and_shows_the_list() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![FakeTurn::tool_call("remember", json!({"note": "deploy with make release"})), FakeTurn::text("Done.")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        // The instruction file lives in the session's Tau home; the tool writes it there.
        scripted.ask("remember the deploy step").await?;
        let results = scripted.tool_results();
        assert!(results[0].0.contains("Remembered: deploy with make release"), "{results:?}");
        assert!(!results[0].1);
        Ok(())
    }

    #[tokio::test]
    async fn a_note_from_an_earlier_session_is_in_the_prompt_after_reload() -> Result<(), Box<dyn std::error::Error>> {
        // The whole point: what one session remembers, the next one starts knowing.
        let turns = vec![FakeTurn::tool_call("remember", json!({"note": "the release tag is v2"})), FakeTurn::text("ok")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        assert!(!scripted.session.system_prompt().text.contains("the release tag is v2"), "nothing remembered to begin with");

        scripted.ask("remember the tag").await?;
        // The file now exists in the session's Tau home, and a reload folds it into the prompt.
        assert!(scripted.session.paths().home.join(MEMORY_FILE).is_file(), "the note was not saved");
        scripted.session.reload().await?;
        assert!(scripted.session.system_prompt().text.contains("- the release tag is v2"), "the note is not in the prompt after reload");
        Ok(())
    }

    #[tokio::test]
    async fn empty_notes_are_rejected() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![FakeTurn::tool_call("remember", json!({"note": "   "})), FakeTurn::text("ok")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        scripted.ask("remember nothing").await?;
        assert!(scripted.tool_results()[0].1, "a blank note is an error");
        Ok(())
    }
}
