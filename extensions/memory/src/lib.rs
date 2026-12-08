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
/// How many notes the file holds. Past the cap the oldest go, and the tool says which.
const MAX_NOTES: usize = 200;
/// How long one note may be. `remember` refuses past it rather than cutting the note off
/// mid-sentence, so the caller decides what to leave out instead of finding out next session.
const MAX_NOTE_CHARS: usize = 400;
/// The most the notes may add to a prompt. The two caps above bound the file; this bounds what
/// every session pays for it, because a file at its caps is 80 KB of text on every request.
const MAX_PROMPT_CHARS: usize = 8_000;
/// How many notes a tool result echoes back. The rest is `list_memories` away, and the details
/// panel already has all of them without costing the model any context.
const MAX_ECHOED_NOTES: usize = 20;
const MAX_FILE_BYTES: u64 = 256 * 1024;

/// The remembered notes, in the order they were saved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Memory {
    pub notes: Vec<String>,
}

/// What reading the notes file found, in the three ways that differ.
enum Reading {
    /// No file yet, which is an empty memory and safe to write over.
    Absent,
    /// Notes, as read.
    Notes(Vec<String>),
    /// A file is there and Tau cannot make sense of it: too big, not text, not readable. Writing
    /// then would replace someone's notes with this session's, so it is refused.
    Unreadable(String),
}

/// What `forget` made of the words it was given. Decided inside the change, under the file's
/// lock, so the answer cannot be about a different file from the removal.
#[derive(Default)]
enum Forget {
    /// Nothing matched.
    #[default]
    Nothing,
    /// The note that went, written as it was written.
    Removed(String),
    /// More than one note could be the one meant. Nothing went, and the candidates are what to say.
    Unclear(Vec<String>),
}

impl Forget {
    /// Exact text first, then the start of a note when only one note starts that way. A note that
    /// merely *contains* the words is never removed on its own: quoting part of a sentence is how
    /// someone asks for one note and how they would lose another.
    fn apply(&mut self, notes: &mut Vec<String>, wanted: &str) {
        if let Some(position) = notes.iter().position(|note| note == wanted) {
            *self = Forget::Removed(notes.remove(position));
            return;
        }
        let starts: Vec<usize> = notes.iter().enumerate().filter(|(_, note)| note.starts_with(wanted)).map(|(position, _)| position).collect();
        if !starts.is_empty() {
            *self = match starts.as_slice() {
                [only] => Self::Removed(notes.remove(*only)),
                several => Self::Unclear(several.iter().take(4).map(|position| notes[*position].clone()).collect()),
            };
            return;
        }
        // Same letters, different case or punctuation. A person reading `- User prefers tabs` types
        // `user prefers tabs`, and making them look the wording up first is busywork with no answer
        // at the end of it. Two notes cannot hold this key twice, because `remember` refuses the
        // second spelling; the branch is written the same way as the ones above so that it stays
        // true if the file is edited by hand into two of them.
        let wanted_key = key(wanted);
        let alike: Vec<usize> = if wanted_key.is_empty() {
            Vec::new()
        } else {
            notes.iter().enumerate().filter(|(_, note)| key(note) == wanted_key).map(|(position, _)| position).collect()
        };
        *self = match alike.as_slice() {
            [] => {
                let containing: Vec<String> = notes.iter().filter(|note| note.contains(wanted)).take(4).cloned().collect();
                if containing.is_empty() { Self::Nothing } else { Self::Unclear(containing) }
            }
            [only] => Self::Removed(notes.remove(*only)),
            several => Self::Unclear(several.iter().take(4).map(|position| notes[*position].clone()).collect()),
        };
    }
}

/// What one change left behind: the notes that remain, and any the cap gave up. Kept apart from
/// the notes themselves so a caller cannot report a save it actually evicted.
#[derive(Debug, Default)]
struct Saved {
    notes: Vec<String>,
    evicted: Vec<String>,
}

/// The words that tell the caller what a full file gave up, oldest first.
fn evicted_text(evicted: &[String]) -> String {
    let named = evicted.iter().take(3).cloned().collect::<Vec<_>>().join("; ");
    let rest = evicted.len().saturating_sub(3);
    let list = if rest == 0 { named } else { format!("{named}, and {rest} more") };
    let which = if evicted.len() == 1 { "the oldest note was" } else { "the oldest notes were" };
    format!(" The file holds at most {MAX_NOTES} notes, so {which} dropped: {list}.")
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
    notes
}

/// Turn any whitespace run (including newlines a caller slipped in) into single spaces, so one
/// note stays one line and cannot forge the next one. Length is the caller's business: a note read
/// from the file is kept as written, and `remember` refuses one that is too long.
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
    out
}

/// The letters and digits of a note, lower-cased, with every other character left out: the form two
/// notes are compared in to ask whether they are the same fact written twice.
///
/// Case and punctuation are not part of what a note means. `Deploy with make release` and
/// `deploy  with MAKE release.` are one instruction, and the file holds at most [`MAX_NOTES`] of
/// them, so a second spelling is not a harmless duplicate — it is one real fact closer to eviction.
/// Words are still words: this does not fold `cargo test` into `cargo nextest`, because those are
/// different claims and only one of them can be true.
fn key(note: &str) -> String {
    let mut out = String::with_capacity(note.len());
    for ch in note.chars() {
        if ch.is_alphanumeric() {
            out.extend(ch.to_lowercase());
        } else if ch.is_whitespace() && !out.is_empty() && !out.ends_with(' ') {
            out.push(' ');
        }
    }
    out.trim_end().to_owned()
}

impl Memory {
    /// Read the notes file. A missing or oversized file is empty memory; it is never fatal, so
    /// opening a session cannot fail because of this extension.
    pub fn load(paths: &TauPaths) -> Memory {
        Memory { notes: Self::load_at(&memory_path(paths)) }
    }

    fn load_at(path: &Path) -> Vec<String> {
        match Self::read_at(path) {
            Reading::Notes(notes) => notes,
            // Reading is never fatal: opening a session must not fail because of this file.
            Reading::Absent | Reading::Unreadable(_) => Vec::new(),
        }
    }

    /// Read the file and say *how* it went. `load_at` folds that into notes, which is right for a
    /// prompt and wrong for a write: a file Tau could not understand is not an empty one, and
    /// replacing it with the few notes of this session is how 262 KB of remembered notes came to
    /// leave the disk as eleven bytes. `state.rs` and `credentials.rs` keep the same distinction
    /// for their own files.
    fn read_at(path: &Path) -> Reading {
        let size = std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
        if size > MAX_FILE_BYTES {
            return Reading::Unreadable(format!(
                "{} is {size} bytes, past the {} Tau reads from it. Nothing was saved, so the file is as it was: open it and cut it down, or move it aside.",
                path.display(),
                MAX_FILE_BYTES
            ));
        }
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Reading::Absent,
            Err(error) => return Reading::Unreadable(format!("could not read {}: {error}. Nothing was saved.", path.display())),
        };
        match String::from_utf8(bytes) {
            Ok(text) => Reading::Notes(parse(&text)),
            Err(_) => Reading::Unreadable(format!("{} is not text. Nothing was saved: open it in an editor and fix it, or move it aside.", path.display())),
        }
    }

    /// Apply one change under the file's lock and write it back atomically, returning the notes
    /// that remain and any the cap gave up. Read-modify-write together so two sessions do not
    /// overwrite each other.
    fn update(paths: &TauPaths, change: impl FnOnce(&mut Vec<String>)) -> Result<Saved, String> {
        let path = memory_path(paths);
        let _lock = FileLock::acquire(&path).map_err(|error| format!("could not lock the memory file: {error}"))?;
        let mut notes = match Self::read_at(&path) {
            Reading::Notes(notes) => notes,
            Reading::Absent => Vec::new(),
            Reading::Unreadable(why) => return Err(why),
        };
        change(&mut notes);
        // Past the cap the oldest notes go, and the caller is told which. Dropping the newcomer
        // instead — which is what `truncate` did — is how `remember` came to answer "Remembered:"
        // about a note it had thrown away two lines later.
        let mut evicted = Vec::new();
        while notes.len() > MAX_NOTES {
            evicted.push(notes.remove(0));
        }
        let text = if notes.is_empty() { String::new() } else { notes.iter().map(|note| format!("{note}\n")).collect() };
        write_private_atomic(&path, text.as_bytes()).map_err(|error| format!("could not save the memory file: {error}"))?;
        Ok(Saved { notes, evicted })
    }

    /// The system-prompt body for the saved notes: `None` when there are none, so the prompt is
    /// not padded with an empty section. Past `MAX_PROMPT_CHARS` the oldest notes are left out and
    /// the model is pointed at `list_memories`, which reads the file rather than the prompt.
    fn prompt_body(notes: &[String]) -> Option<String> {
        if notes.is_empty() {
            return None;
        }
        // The newest notes get the room: they are what the last sessions found worth writing down,
        // and they are what a note remembered today will be. They are listed oldest first, as the
        // file reads.
        let mut kept: Vec<&str> = Vec::new();
        let mut used = 0;
        for note in notes.iter().rev() {
            let cost = note.chars().count() + 2; // the "- " and the newline each line costs
            if used + cost > MAX_PROMPT_CHARS {
                break;
            }
            used += cost;
            kept.push(note);
        }
        kept.reverse();
        let omitted = notes.len() - kept.len();
        let listed = if kept.is_empty() {
            format!(
                "The newest note alone is longer than the {MAX_PROMPT_CHARS} characters this \
                 section gets; run list_memories to read the notes."
            )
        } else {
            let lines: Vec<String> = kept.iter().map(|note| format!("- {note}")).collect();
            let mut text = format!("Things you asked to remember from earlier sessions:\n{}", lines.join("\n"));
            if omitted > 0 {
                let phrase = if omitted == 1 { "1 older note is".to_owned() } else { format!("{omitted} older notes are") };
                text.push_str(&format!("\n\n{phrase} not shown here; run list_memories to read every note."));
            }
            text
        };
        Some(format!(
            "{listed}\n\n\
             Use these silently; do not repeat them back unless asked. When the user says to \
             remember something durable, call the remember tool with one short line. When they \
             say to forget it, call forget."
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
                        let length = note.chars().count();
                        if length > MAX_NOTE_CHARS {
                            return Err(ToolError::new(format!(
                                "That note is {length} characters, and a note is at most \
                                 {MAX_NOTE_CHARS}. Shorten it to the one fact worth keeping; the \
                                 rest is a notepad entry, not a memory."
                            )));
                        }
                        // Remembering a note again moves it to the end, so "oldest" here means
                        // longest unconfirmed rather than first written down. A note that differs
                        // only in case or punctuation is that same event: the wording already saved
                        // is kept and the new one is refused out loud, because keeping both spends a
                        // slot of a capped file on one fact.
                        let wanted_key = key(&note);
                        let mut fresh = true;
                        let mut kept = String::new();
                        let saved = Memory::update(&paths, |notes| {
                            if let Some(position) = notes.iter().position(|existing| existing == &note || key(existing) == wanted_key) {
                                fresh = false;
                                kept = notes[position].clone();
                                let moved = notes.remove(position);
                                notes.push(moved);
                            } else {
                                notes.push(note.clone());
                            }
                        })
                        .map_err(ToolError::new)?;
                        let mut message = if fresh {
                            format!("Remembered: {note}")
                        } else if kept == note {
                            format!("Already remembered: {kept}, and moved to the newest, so it is the last of them to be dropped.")
                        } else {
                            format!("Already remembered as \"{kept}\". \"{note}\" was not saved, and the note moved to the newest, so it is the last of them to be dropped.")
                        };
                        message.push_str(&evicted_text(&saved.evicted));
                        Ok(Memory::memory_result(&saved.notes, message))
                    }
                },
            )
            .with_prompt_snippet("Save one short line to remember across sessions."),
        );

        let forget_paths = paths.clone();
        api.register_tool(
            AgentTool::new(
                "forget",
                "Remove a remembered line by its text, or by its start when only one line begins that way; case and punctuation are not part of the match. Names the candidates and removes nothing when it cannot tell.",
                json!({"type": "object", "properties": {"note": {"type": "string", "description": "The remembered line, or enough of its start to name one line."}}, "required": ["note"]}),
                move |arguments: JsonObject, _context: ToolContext| {
                    let paths = forget_paths.clone();
                    async move {
                        let wanted = arguments.get("note").and_then(Value::as_str).map(collapse).unwrap_or_default();
                        if wanted.is_empty() {
                            return Err(ToolError::new("Name the note to forget."));
                        }
                        let mut outcome = Forget::default();
                        let saved = Memory::update(&paths, |notes| outcome.apply(notes, &wanted)).map_err(ToolError::new)?;
                        let message = match outcome {
                            Forget::Removed(note) => format!("Forgot: {note}"),
                            Forget::Unclear(candidates) => {
                                let named = candidates.iter().map(|note| format!("`{note}`")).collect::<Vec<_>>().join(", ");
                                format!(
                                    "That could be {} of the remembered notes, so nothing was removed: {named}. Name more of the one you mean.",
                                    candidates.len()
                                )
                            }
                            Forget::Nothing => "No remembered line matched. Use list_memories to see them.".to_owned(),
                        };
                        Ok(Memory::memory_result(&saved.notes, message))
                    }
                },
            )
            .with_prompt_snippet("Remove a remembered line, by its exact text or a start that names one."),
        );

        api.register_tool(
            AgentTool::new(
                "list_memories",
                "List every line remembered across sessions.",
                json!({"type": "object", "properties": {}}),
                move |_arguments: JsonObject, _context: ToolContext| {
                    let paths = paths.clone();
                    async move {
                        let found = tokio::task::spawn_blocking(move || Memory::read_at(&memory_path(&paths)))
                            .await
                            .map_err(|error| ToolError::new(error.to_string()))?;
                        let (notes, message) = match found {
                            Reading::Notes(notes) => {
                                let message =
                                    if notes.is_empty() { "Nothing remembered yet.".to_owned() } else { format!("{} remembered lines.", notes.len()) };
                                (notes, message)
                            }
                            Reading::Absent => (Vec::new(), "Nothing remembered yet.".to_owned()),
                            Reading::Unreadable(why) => (Vec::new(), why),
                        };
                        Ok(Memory::memory_result(&notes, message))
                    }
                },
            )
            .with_prompt_snippet("List what is remembered across sessions."),
        );
    }
}

impl Memory {
    /// A tool result that shows the caller the notes it most likely wants — the newest, with the
    /// count of what is not listed. The whole file goes in `details` for the interface, where it
    /// costs the model nothing.
    fn memory_result(notes: &[String], message: String) -> AgentToolResult {
        let body = if notes.is_empty() {
            message
        } else {
            let omitted = notes.len().saturating_sub(MAX_ECHOED_NOTES);
            let lines: Vec<String> = notes[omitted..].iter().map(|note| format!("- {note}")).collect();
            let mut text = format!("{message}\nNow remembered:\n{}", lines.join("\n"));
            if omitted > 0 {
                let phrase = if omitted == 1 { "1 older note is".to_owned() } else { format!("{omitted} older notes are") };
                text.push_str(&format!("\n({phrase} not listed; the {MAX_ECHOED_NOTES} newest of {} are.)", notes.len()));
            }
            text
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

    /// A file Tau will not read: past the size it tolerates, with a note that must survive.
    fn unreadable_memory(path: &Path, content: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut text = String::from(content);
        text.push_str(&"p".repeat(MAX_FILE_BYTES as usize));
        std::fs::write(path, text).unwrap();
    }

    #[tokio::test]
    async fn a_file_too_big_to_read_is_left_alone_rather_than_replaced() -> Result<(), Box<dyn std::error::Error>> {
        // The bug: the reader refused a file over MAX_FILE_BYTES and answered "no notes", and the
        // writer went and saved that answer to disk — 262 KB of remembered notes became the one
        // line this session happened to add.
        let turns = vec![FakeTurn::tool_call("remember", json!({"note": "the replacement"})), FakeTurn::text("ok")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        let path = scripted.session.paths().home.join(MEMORY_FILE);
        unreadable_memory(&path, "- the fact that matters\n");
        let before = std::fs::read(&path).unwrap();

        scripted.ask("remember one more").await?;
        let result = &scripted.tool_results()[0];
        assert!(result.1, "saving into a file Tau cannot read is a failed call, not a success");
        assert!(result.0.contains("past the"), "{}", result.0);
        assert!(result.0.contains("Nothing was saved"), "{}", result.0);
        assert_eq!(std::fs::read(&path).unwrap(), before, "the file is byte for byte what it was");
        assert!(Memory::load(scripted.session.paths()).notes.is_empty(), "and it is still not read into the prompt");
        Ok(())
    }

    #[tokio::test]
    async fn a_file_that_is_not_text_is_left_alone_too() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![FakeTurn::tool_call("remember", json!({"note": "the replacement"})), FakeTurn::text("ok")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        let path = scripted.session.paths().home.join(MEMORY_FILE);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, [0xff_u8, 0xfe, 0x00, 0x01]).unwrap();
        let before = std::fs::read(&path).unwrap();
        scripted.ask("remember one more").await?;
        assert!(scripted.tool_results()[0].0.contains("is not text"), "{}", scripted.tool_results()[0].0);
        assert_eq!(std::fs::read(&path).unwrap(), before, "the bytes a person had there are still there");
        Ok(())
    }

    #[tokio::test]
    async fn forgetting_into_an_unreadable_file_refuses_as_well() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![FakeTurn::tool_call("forget", json!({"note": "anything"})), FakeTurn::text("ok")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        let path = scripted.session.paths().home.join(MEMORY_FILE);
        unreadable_memory(&path, "- the fact that matters\n");
        let before = std::fs::read(&path).unwrap();
        scripted.ask("forget something").await?;
        assert!(scripted.tool_results()[0].1, "a failed call says why rather than claiming it worked");
        assert_eq!(std::fs::read(&path).unwrap(), before);
        Ok(())
    }

    #[tokio::test]
    async fn listing_says_what_is_wrong_rather_than_that_nothing_is_remembered() -> Result<(), Box<dyn std::error::Error>> {
        // "Nothing remembered yet." over a file full of notes is the worst thing this tool can say:
        // it reads as if the notes were never worth keeping.
        let turns = vec![FakeTurn::tool_call("list_memories", json!({})), FakeTurn::text("ok")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        unreadable_memory(&scripted.session.paths().home.join(MEMORY_FILE), "- the fact that matters\n");
        scripted.ask("what do you remember").await?;
        let result = &scripted.tool_results()[0];
        assert!(result.0.contains("past the"), "{}", result.0);
        assert!(!result.0.contains("Nothing remembered yet"), "{}", result.0);
        Ok(())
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

    /// The file as a person's would be: these notes, in this order.
    fn seed(paths: &TauPaths, notes: &[&str]) {
        std::fs::create_dir_all(&paths.home).unwrap();
        let text = notes.iter().map(|note| format!("{note}\n")).collect::<String>();
        std::fs::write(memory_path(paths), text).unwrap();
    }

    /// Ask for one note to be forgotten and report what the file says afterwards, what the tool
    /// said, and whether it said it as a failure.
    async fn forgetting(seeds: &[&str], wanted: &str) -> (Vec<String>, String, bool) {
        let turns = vec![FakeTurn::tool_call("forget", json!({"note": wanted})), FakeTurn::text("ok")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await.expect("session");
        seed(scripted.session.paths(), seeds);
        scripted.ask("forget one of these").await.expect("ask");
        let (message, failed) = scripted.tool_results().into_iter().next().expect("one result");
        (Memory::load(scripted.session.paths()).notes, message, failed)
    }

    #[tokio::test]
    async fn forgetting_the_exact_text_removes_that_one_note() {
        let (notes, message, failed) = forgetting(&["keep answers short", "use nextest"], "use nextest").await;
        assert!(!failed, "{message}");
        assert_eq!(notes, ["keep answers short"]);
        assert!(message.contains("Forgot: use nextest"), "{message}");
    }

    #[tokio::test]
    async fn the_start_of_one_note_is_enough_when_no_other_note_starts_that_way() {
        // The reason this exists: a note is up to 400 characters, and a caller who means one wants
        // to say which by pointing at the front of it, not by reproducing all of it.
        let seeds = ["tau-rs: always gate merges on cargo test --workspace, whole and parallel", "tau-coding: the harness is the reusable part"];
        let (notes, message, failed) = forgetting(&seeds, "tau-rs: always gate").await;
        assert!(!failed, "{message}");
        assert_eq!(notes, [seeds[1]], "the one note that began that way went");
        assert!(message.contains(&format!("Forgot: {}", seeds[0])), "the message names the whole note, not the fragment: {message}");
    }

    #[tokio::test]
    async fn a_start_that_fits_two_notes_removes_neither_and_says_which_it_could_be() {
        let (notes, message, failed) = forgetting(&["alpha one", "alpha two", "beta"], "alpha").await;
        assert!(!failed, "an unclear name is an answer, not a failure: {message}");
        assert_eq!(notes, ["alpha one", "alpha two", "beta"], "nothing was removed");
        assert!(message.contains("could be 2 of the remembered notes"), "{message}");
        assert!(message.contains("`alpha one`") && message.contains("`alpha two`"), "{message}");
        assert!(message.contains("Name more"), "{message}");
    }

    #[tokio::test]
    async fn a_note_that_merely_contains_the_words_is_shown_and_kept() {
        // Quoting the middle of a note is how you ask for it and how you would lose it, so the
        // containing note is offered as a candidate rather than taken as a match.
        let (notes, message, failed) = forgetting(&["the note about nextest is here"], "nextest").await;
        assert!(!failed, "{message}");
        assert_eq!(notes, ["the note about nextest is here"]);
        assert!(message.contains("could be 1 of the remembered notes"), "{message}");
        assert!(message.contains("`the note about nextest is here`"), "{message}");
    }

    #[tokio::test]
    async fn words_that_match_nothing_say_so_without_inventing_a_candidate() {
        let (notes, message, failed) = forgetting(&["keep answers short"], "postgres").await;
        assert!(!failed, "{message}");
        assert_eq!(notes, ["keep answers short"]);
        assert!(message.starts_with("No remembered line matched"), "{message}");
    }

    /// A file already at its cap, so the next note has to make room somewhere.
    fn full_memory(paths: &TauPaths) {
        std::fs::create_dir_all(&paths.home).unwrap();
        let seed: Vec<String> = (0..MAX_NOTES).map(|index| format!("- older note {index}")).collect();
        std::fs::write(memory_path(paths), format!("{}\n", seed.join("\n"))).unwrap();
    }

    #[tokio::test]
    async fn remembering_at_the_cap_evicts_the_oldest_and_names_it() -> Result<(), Box<dyn std::error::Error>> {
        // The bug this guards: `truncate` dropped the note that had just been pushed, so the tool
        // answered "Remembered:" about a note it had thrown away.
        let turns = vec![FakeTurn::tool_call("remember", json!({"note": "the newest fact"})), FakeTurn::text("ok")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        full_memory(scripted.session.paths());
        scripted.ask("remember one more").await?;
        let result = &scripted.tool_results()[0];
        assert!(!result.1, "a full file is not a failed call");
        assert!(result.0.contains("Remembered: the newest fact"), "{}", result.0);
        assert!(result.0.contains("the oldest note was dropped: older note 0"), "{}", result.0);

        let notes = Memory::load(scripted.session.paths()).notes;
        assert_eq!(notes.len(), MAX_NOTES, "the file stays at its cap");
        assert!(notes.contains(&"the newest fact".to_owned()), "the newcomer was the one thrown away");
        assert!(!notes.contains(&"older note 0".to_owned()), "the oldest should have gone in its place");
        assert!(notes.contains(&"older note 199".to_owned()));
        Ok(())
    }

    #[tokio::test]
    async fn a_note_past_the_length_cap_is_refused_rather_than_cut() -> Result<(), Box<dyn std::error::Error>> {
        // A silent cut is what left a real note ending mid-sentence, with nobody the wiser until a
        // later session could not read the fact it was meant to hold.
        let long = "x".repeat(MAX_NOTE_CHARS + 60);
        let turns = vec![FakeTurn::tool_call("remember", json!({"note": long.clone()})), FakeTurn::text("ok")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        scripted.ask("remember a paragraph").await?;
        let result = &scripted.tool_results()[0];
        assert!(result.1, "too long is an error, not a shortened note");
        assert!(result.0.contains(&format!("at most {MAX_NOTE_CHARS}")) && result.0.contains("characters"), "{}", result.0);
        assert!(Memory::load(scripted.session.paths()).notes.is_empty(), "nothing half-saved");
        Ok(())
    }

    #[tokio::test]
    async fn remembering_a_note_again_moves_it_past_the_evictions() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![FakeTurn::tool_call("remember", json!({"note": "older note 0"})), FakeTurn::text("ok")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        full_memory(scripted.session.paths());
        scripted.ask("remember that one again").await?;
        let notes = Memory::load(scripted.session.paths()).notes;
        assert_eq!(notes.len(), MAX_NOTES, "confirming a note saves no second copy");
        assert_eq!(notes.last().unwrap(), "older note 0", "the note just confirmed is the last to go, not the first");
        assert!(scripted.tool_results()[0].0.starts_with("Already remembered: older note 0"), "{}", scripted.tool_results()[0].0);
        Ok(())
    }

    #[tokio::test]
    async fn a_note_rewritten_in_other_letters_is_the_note_it_already_has() -> Result<(), Box<dyn std::error::Error>> {
        // The second spelling is the same fact, and the file holds at most MAX_NOTES of them: a
        // duplicate is not neutral, it is one real note closer to the eviction end of the list.
        let turns = vec![
            FakeTurn::tool_call("remember", json!({"note": "Deploy with make release"})),
            FakeTurn::tool_call("remember", json!({"note": "deploy  with MAKE release."})),
            FakeTurn::text("ok"),
        ];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        scripted.ask("remember the deploy step, then remember it again").await?;

        let results = scripted.tool_results();
        assert_eq!(results.len(), 2, "{results:?}");
        assert!(results[0].0.starts_with("Remembered: Deploy with make release"), "{results:?}");
        assert!(results[1].0.contains("Already remembered as \"Deploy with make release\""), "the saved wording is named: {results:?}");
        assert!(results[1].0.contains("was not saved"), "and the second wording says it did not go in: {results:?}");

        let notes = Memory::load(scripted.session.paths()).notes;
        assert_eq!(notes, ["Deploy with make release"], "one note in the file, not two");
        Ok(())
    }

    #[tokio::test]
    async fn a_note_about_something_else_is_still_a_new_note() -> Result<(), Box<dyn std::error::Error>> {
        // The other half of the rule: this is case and punctuation being ignored, not similarity.
        // Two claims about how to run the tests can disagree, and folding them would delete one.
        let turns = vec![
            FakeTurn::tool_call("remember", json!({"note": "tests run with cargo test"})),
            FakeTurn::tool_call("remember", json!({"note": "Tests run with cargo nextest."})),
            FakeTurn::text("ok"),
        ];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        scripted.ask("remember both").await?;

        let notes = Memory::load(scripted.session.paths()).notes;
        assert_eq!(notes, ["tests run with cargo test", "Tests run with cargo nextest."], "different words are different facts");
        assert!(scripted.tool_results()[1].0.starts_with("Remembered:"), "the second was taken as new: {:?}", scripted.tool_results());
        Ok(())
    }

    #[tokio::test]
    async fn forgetting_a_note_does_not_need_its_capitalisation_or_its_punctuation() {
        let (notes, message, failed) = forgetting(&["User prefers tabs", "keep answers short"], "user prefers tabs").await;
        assert!(!failed, "{message}");
        assert_eq!(notes, ["keep answers short"], "the note with the chosen wording went");
        assert!(message.contains("Forgot: User prefers tabs"), "the message names it as the file holds it: {message}");
    }

    #[test]
    fn the_key_of_a_note_its_letters_and_digits_and_nothing_else() {
        assert_eq!(key("Deploy with make release."), key("deploy  with MAKE release"));
        assert_eq!(key("-- ship it! --"), "ship it");
        // Words survive the key, which is the whole reason two different claims cannot collide.
        assert_ne!(key("cargo test"), key("cargo nextest"));
        assert_eq!(key("..."), "", "a note of nothing but punctuation has no key, and is never matched by one");
    }

    #[test]
    fn the_prompt_section_stays_inside_its_budget_and_says_what_is_left_out() {
        let notes: Vec<String> = (0..100).map(|index| format!("note {index} ") + &"y".repeat(200)).collect();
        let body = Memory::prompt_body(&notes).unwrap();
        assert!(body.chars().count() < MAX_PROMPT_CHARS + 500, "{} characters in the section", body.chars().count());
        assert!(body.contains("note 99 "), "the newest note is the one that stays in the prompt");
        assert!(!body.contains("note 0 "), "the oldest is the one left out");
        assert!(body.contains("older notes are not shown here") && body.contains("list_memories"), "{body}");
    }

    #[test]
    fn a_note_too_long_for_the_section_still_leaves_it_readable() {
        let body = Memory::prompt_body(&["z".repeat(MAX_PROMPT_CHARS * 2)]).unwrap();
        assert!(body.chars().count() < MAX_PROMPT_CHARS, "{} characters", body.chars().count());
        assert!(body.contains("list_memories"), "{body}");
    }

    #[test]
    fn a_tool_result_echoes_the_newest_notes_not_the_whole_file() {
        let notes: Vec<String> = (0..MAX_NOTES).map(|index| format!("note {index}")).collect();
        let result = Memory::memory_result(&notes, "Remembered: note 199".to_owned());
        let text = result.text_content();
        assert!(text.contains("- note 199") && text.contains("- note 180"), "{text}");
        assert!(!text.contains("- note 179"), "older notes are counted, not listed");
        assert!(text.contains(&format!("{} older notes are not listed", MAX_NOTES - MAX_ECHOED_NOTES)), "{text}");
        assert_eq!(result.details["notes"].as_array().map(Vec::len), Some(MAX_NOTES), "the interface still gets every note");
    }
}
