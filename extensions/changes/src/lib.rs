//! Which files this session changed, and which of those attempts failed.
//!
//! Half an hour into a session, the two questions a person asks are "what did we touch" and "did
//! that edit actually go in". The first is answerable only from the conversation, and the answer is
//! already in it: every `write` and `edit` says which file it meant, and every result says whether
//! it happened. This reads those and lines them up.
//!
//! ```text
//! /changes
//!   crates/tau-coding/src/session_search.rs    written (new), edited ×2
//!   docs/reference/cli.md                      edited ×1
//!   README.md                                  edited ×1, last attempt failed
//! 3 files, in the order they were first touched. What a shell command changed is not here.
//! ```
//!
//! What it is not: a substitute for `git diff`. It lists files, not content; it counts operations,
//! not lines; and it sees only what the two file tools were asked to do. A command that rewrote
//! twenty files, an extension with its own editing tool, or a file changed outside Tau is not in
//! this, and the answer says so rather than letting the list look complete.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use tau_coding::extensions::prelude::*;

/// The tools whose whole purpose is changing one named file.
const FILE_TOOLS: [&str; 2] = ["write", "edit"];

/// What has been done to one file, in the order it was done.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Touches {
    /// The path as the tool was asked for it, which is how a person should read it back.
    path: String,
    written: usize,
    /// A write that created the file rather than replacing it. Worth saying: it is the difference
    /// between "we edited this" and "this did not exist before".
    created: bool,
    edited: usize,
    /// Whether the last attempt on this file failed. One word, because a session that fixed the
    /// failure would have made another attempt, and the last one is what is true now.
    last_failed: bool,
}

impl Touches {
    /// What happened to the file, shortest first.
    fn said(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.written > 0 {
            parts.push(match (self.created, self.written) {
                (true, 1) => "written (new)".to_owned(),
                (true, _) => format!("created, written ×{}", self.written),
                (false, 1) => "written".to_owned(),
                (false, _) => format!("written ×{}", self.written),
            });
        }
        match self.edited {
            0 => {}
            1 => parts.push("edited".to_owned()),
            times => parts.push(format!("edited ×{times}")),
        }
        if self.last_failed {
            parts.push("last attempt failed".to_owned());
        }
        parts.join(", ")
    }
}

/// What came back from one call.
struct Outcome {
    failed: bool,
    /// A `write` that created the file rather than replacing it, from the tool's own report.
    created: bool,
}

/// What each call answered, by the id of the call it answers. Results arrive after the calls that
/// asked for them, and an answer is only meaningful for the question it belongs to.
fn outcomes(messages: &[Arc<AgentMessage>]) -> HashMap<String, Outcome> {
    let mut found = HashMap::new();
    for message in messages {
        if let AgentMessage::ToolResult(result) = message.as_ref() {
            found.insert(
                result.tool_call_id.clone(),
                Outcome { failed: result.is_error, created: result.details.get("created").and_then(Value::as_bool).unwrap_or(false) },
            );
        }
    }
    found
}

/// How a path is shown, and what two calls are compared on.
///
/// A model says `src/a.rs` in one call and `/home/you/project/src/a.rs` in the next, and means one
/// file. Grouping by the words would list it twice, and the person reading the list has no way to
/// find out why. So a path is taken from the session's directory when it is not absolute, the
/// parts that say "here" are dropped, and anything inside the project is shown relative to it —
/// which is also how a person wants to read it.
///
/// Nothing is resolved through the file system. A write that failed created nothing to resolve,
/// and this list is about attempts as much as successes.
fn shown_as(cwd: &Path, written: &str) -> String {
    let path = Path::new(written);
    let absolute = if path.is_absolute() { path.to_path_buf() } else { cwd.join(path) };
    let parts: PathBuf = absolute.components().filter(|part| !matches!(part, Component::CurDir)).collect();
    match parts.strip_prefix(cwd) {
        Ok(relative) if !relative.as_os_str().is_empty() => relative.to_string_lossy().replace(['\\'], "/"),
        // Outside the project, or the project itself: said as it was written, because inventing a
        // `../` for it would be a claim about where the person meant.
        _ => written.to_owned(),
    }
}

/// The session's file changes, in the order they were first asked for.
fn changes(messages: &[Arc<AgentMessage>], cwd: &Path) -> Vec<Touches> {
    let outcomes = outcomes(messages);
    let mut order: Vec<String> = Vec::new();
    let mut by_path: HashMap<String, Touches> = HashMap::new();
    for message in messages {
        let AgentMessage::Assistant(assistant) = message.as_ref() else { continue };
        for call in assistant.tool_calls() {
            if !FILE_TOOLS.contains(&call.name.as_str()) {
                continue;
            }
            let Some(written) = call.arguments.get("path").and_then(Value::as_str) else { continue };
            let path = shown_as(cwd, written);
            let entry = by_path.entry(path.clone()).or_insert_with(|| Touches { path: path.clone(), ..Default::default() });
            if !order.contains(&entry.path) {
                order.push(entry.path.clone());
            }
            // A call with no result — the one in flight, or one the session never finished —
            // counts as not having failed. The alternative is to mark the file the model is
            // working on as broken because nobody has answered yet.
            let outcome = outcomes.get(call.id.as_str());
            let failed = outcome.is_some_and(|outcome| outcome.failed);
            entry.last_failed = failed;
            match call.name.as_str() {
                "write" => {
                    entry.written += 1;
                    entry.created |= outcome.is_some_and(|outcome| outcome.created);
                }
                _ => entry.edited += 1,
            }
        }
    }
    order.into_iter().filter_map(|path| by_path.remove(&path)).collect()
}

struct ChangesExtension;

impl Extension for ChangesExtension {
    fn name(&self) -> &str {
        "changes"
    }

    fn register(&self, api: &mut ExtensionApi<'_>) {
        api.register_command_with_details(
            "changes",
            "Which files this session changed: /changes [text in the path].",
            "/changes [text]",
            &["touched", "files"],
            move |arguments: String, context: ExtensionContext| async move {
                let wanted = arguments.trim().to_owned();
                let all = changes(&context.session.messages(), context.session.cwd());
                let shown: Vec<&Touches> =
                    all.iter().filter(|change| wanted.is_empty() || change.path.to_lowercase().contains(&wanted.to_lowercase())).collect();
                if all.is_empty() {
                    return Ok(Some(
                        "No file has been written or edited in this session yet. What a shell command changes is not something Tau reports as a change."
                            .to_owned(),
                    ));
                }
                if shown.is_empty() {
                    return Ok(Some(format!("Nothing among the {} files this session changed has `{wanted}` in its path.", all.len())));
                }
                let width = shown.iter().map(|change| change.path.chars().count()).max().unwrap_or(0);
                let mut lines = vec!["Files this session changed, in the order they were first touched:".to_owned()];
                for change in &shown {
                    lines.push(format!("  {:<width$}    {}", change.path, change.said(), width = width));
                }
                // A narrowed answer says how narrow it is, so one file on the screen is not read as
                // the whole of what happened.
                let counted = format!("{} {}", shown.len(), if shown.len() == 1 { "file" } else { "files" });
                lines.push(format!(
                    "{counted}{} this session changed, in the order they were first touched. What a shell command changed is not here.",
                    if shown.len() == all.len() { String::new() } else { format!(" of {}", all.len()) }
                ));
                Ok(Some(lines.join("\n")))
            },
        );
    }
}

/// The entry point `tau install` looks for.
pub fn extension() -> Arc<dyn Extension> {
    Arc::new(ChangesExtension)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tau_coding::commands::CommandOutcome;
    use tau_coding::testing::ScriptedSession;
    use tau_coding::testing::fake::FakeTurn;

    async fn command(session: &CodingSession, line: &str) -> String {
        match session.run_command(line).await {
            Ok(CommandOutcome::Done(text)) => text.unwrap_or_default(),
            Ok(other) => panic!("{line} is not a command that answers: {other:?}"),
            Err(error) => panic!("{line} was refused: {error}"),
        }
    }

    /// A failed call on a path, with the reason the tool gave.
    fn failed_edit(path: &str) -> FakeTurn {
        FakeTurn::tool_call("edit", json!({"path": path, "edits": [{"oldText": "not there", "newText": "no"}]}))
    }

    #[tokio::test]
    async fn a_file_is_listed_once_with_everything_done_to_it() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![FakeTurn::tool_call("write", json!({"path": "notes.md", "content": "first"})), FakeTurn::text("written")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        scripted.ask("start a file").await?;
        // The write tool reports whether it created the file, and that is what is said back.
        let shown = command(&scripted.session, "/changes").await;
        assert!(shown.contains("notes.md"), "{shown}");
        assert!(shown.contains("written (new)"), "the file did not exist before: {shown}");
        assert!(shown.contains("1 file this session changed"), "{shown}");
        Ok(())
    }

    #[tokio::test]
    async fn files_come_back_in_the_order_they_were_first_touched() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![
            FakeTurn::tool_call("write", json!({"path": "b.md", "content": "1"})),
            FakeTurn::tool_call("write", json!({"path": "a.md", "content": "2"})),
            FakeTurn::tool_call("edit", json!({"path": "b.md", "edits": [{"oldText": "1", "newText": "3"}]})),
            FakeTurn::text("both"),
        ];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        scripted.ask("two files").await?;
        let shown = command(&scripted.session, "/changes").await;
        let b = shown.find("b.md").expect("b.md is listed");
        let a = shown.find("a.md").expect("a.md is listed");
        assert!(b < a, "the newest touch moved the file up: {shown}");
        assert!(shown.contains("written (new), edited"), "b.md was written then edited: {shown}");
        assert_eq!(shown.matches("written").count(), 2, "each file once, however often it was touched: {shown}");
        Ok(())
    }

    #[tokio::test]
    async fn an_attempt_that_failed_is_said_as_an_attempt_that_failed() -> Result<(), Box<dyn std::error::Error>> {
        // The same path, first well then badly: what is true of the file is the first, and what is
        // worth saying is that the last thing tried did not happen.
        let turns = vec![
            FakeTurn::tool_call("edit", json!({"path": "docs/x.md", "edits": [{"oldText": "one", "newText": "two"}]})),
            failed_edit("docs/x.md"),
            FakeTurn::text("moved on"),
        ];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        std::fs::create_dir_all(scripted.cwd.join("docs"))?;
        std::fs::write(scripted.cwd.join("docs/x.md"), "two\n")?;
        scripted.ask("edit it twice").await?;

        let shown = command(&scripted.session, "/changes").await;
        assert!(shown.contains("edited ×2, last attempt failed"), "both attempts counted, the last one's outcome said: {shown}");
        Ok(())
    }

    #[tokio::test]
    async fn a_path_can_be_asked_for() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![
            FakeTurn::tool_call("write", json!({"path": "crates/core/src/lib.rs", "content": "x"})),
            FakeTurn::tool_call("write", json!({"path": "docs/core.md", "content": "y"})),
            FakeTurn::text("both"),
        ];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        scripted.ask("two places").await?;

        let shown = command(&scripted.session, "/changes docs").await;
        assert!(shown.contains("docs/core.md") && !shown.contains("crates/core"), "{shown}");
        // A narrow answer says how narrow it is, so it is not mistaken for the whole list.
        assert!(shown.contains("1 file of 2 this session changed"), "{shown}");
        let problem = command(&scripted.session, "/changes nothinglikeit").await;
        assert!(problem.contains("Nothing among the 2 files"), "{problem}");
        Ok(())
    }

    #[tokio::test]
    async fn a_session_that_changed_nothing_says_so_and_says_what_it_cannot_see() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![FakeTurn::tool_call("bash", json!({"command": "echo hi > made.txt", "description": "by shell"})), FakeTurn::text("made it")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        scripted.ask("make a file with a command").await?;
        assert!(scripted.cwd.join("made.txt").exists(), "the command did not even run");

        let shown = command(&scripted.session, "/changes").await;
        assert!(shown.contains("No file has been written or edited"), "{shown}");
        assert!(shown.contains("shell command"), "the limit of this answer has to be in the answer: {shown}");
        Ok(())
    }

    #[tokio::test]
    async fn a_file_touched_on_a_branch_that_was_left_is_not_a_change_this_session_made() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![
            FakeTurn::tool_call("write", json!({"path": "kept.md", "content": "1"})),
            FakeTurn::text("first line"),
            FakeTurn::tool_call("write", json!({"path": "abandoned.md", "content": "2"})),
            FakeTurn::text("second line"),
        ];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        scripted.ask("go").await?;
        scripted.ask("go on").await?;
        assert!(command(&scripted.session, "/changes").await.contains("abandoned.md"));

        // Go back before the second branch and ask again: the conversation is the one where that
        // file was never written, and the answer follows the conversation, not the file.
        // The last prompt of the conversation as it now stands, taken from the replayed path.
        let before_second = scripted
            .session
            .state()
            .path
            .iter()
            .rev()
            .find(|entry| entry.message().is_some_and(|message| message.role() == "user"))
            .expect("the second prompt")
            .id
            .clone();
        scripted.session.branch_to(&before_second, false, None, false).await?;
        let shown = command(&scripted.session, "/changes").await;
        assert!(shown.contains("kept.md"), "{shown}");
        assert!(!shown.contains("abandoned.md"), "the left branch was still counted: {shown}");
        assert!(shown.contains("1 file"), "{shown}");
        Ok(())
    }

    #[tokio::test]
    async fn the_same_file_named_two_ways_is_one_file_in_the_list() -> Result<(), Box<dyn std::error::Error>> {
        // One file, three spellings of it. Grouped by the words the model happened to use, this
        // would be two rows and the person reading it would have no way to find out why.
        let turns = vec![
            FakeTurn::tool_call("write", json!({"path": "src/a.rs", "content": "one"})),
            FakeTurn::tool_call("edit", json!({"path": "./src/a.rs", "edits": [{"oldText": "one", "newText": "two"}]})),
            FakeTurn::text("twice, once each way"),
        ];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        std::fs::create_dir_all(scripted.cwd.join("src"))?;
        scripted.ask("write it two ways").await?;

        let shown = command(&scripted.session, "/changes").await;
        assert_eq!(shown.matches("src/a.rs").count(), 1, "one row, said once: {shown}");
        assert!(shown.contains("1 file this session changed"), "{shown}");
        assert!(shown.contains("written (new), edited"), "both touches on one row: {shown}");
        Ok(())
    }

    #[test]
    fn a_path_is_shown_as_the_project_sees_it() {
        let cwd = Path::new("/home/you/project");
        assert_eq!(shown_as(cwd, "src/a.rs"), "src/a.rs");
        assert_eq!(shown_as(cwd, "./src/a.rs"), "src/a.rs", "a dot that says here adds nothing");
        assert_eq!(shown_as(cwd, "/home/you/project/src/a.rs"), "src/a.rs", "the same file, named absolutely");
        assert_eq!(shown_as(cwd, "/tmp/elsewhere.txt"), "/tmp/elsewhere.txt", "outside the project, said as written");
        assert_eq!(shown_as(cwd, "docs/../src/a.rs"), "docs/../src/a.rs", "a way round is not resolved: nothing is asked of the disk");
    }

    #[test]
    fn the_sentences_the_command_is_made_of() {
        let one = Touches { path: "a".to_owned(), written: 1, created: true, ..Default::default() };
        assert_eq!(one.said(), "written (new)");
        let twice = Touches { path: "a".to_owned(), written: 1, created: false, edited: 3, last_failed: true };
        assert_eq!(twice.said(), "written, edited ×3, last attempt failed");
        let nothing = Touches { path: "a".to_owned(), ..Default::default() };
        assert_eq!(nothing.said(), "");
    }
}
