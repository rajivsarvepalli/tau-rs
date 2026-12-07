//! Holds back a `write` that would cover a file nobody has seen.
//!
//! Tau's `edit` tool cannot touch a file the conversation has not read: it needs the exact text to
//! replace, so reading first is built into what it can do. `write` has no such need — it takes whole
//! new content and puts it down over whatever is there — and it carries no such guard. A model that
//! believes it knows a file can overwrite it without ever looking, and the line it gets back
//! ("Successfully wrote to …") is not a warning, because it is the same line it gets when the guess
//! was right.
//!
//! This extension puts the missing check where a model will meet it. It looks at what the
//! conversation has already been *shown*, and refuses to overwrite a file whose contents nobody has
//! seen:
//!
//! ```text
//! write: README.md already exists with 412 bytes that have not been shown in this conversation.
//! Read it first, then write. If only part of it changes, `edit` is the tool that says what it
//! changed.
//! ```
//!
//! What counts as having been shown is the whole design, and it is deliberately about the contents
//! rather than about a tool call:
//!
//! - a `read` whose result covered the file; if the read stopped at a limit, the model was shown the
//!   beginning, which is enough to edit and not enough to replace;
//! - a `write` or `edit` made in this conversation, since the text there came from the model;
//! - a command the person ran — `!cat README.md`, `!git show HEAD~1:notes.md` — whose output the
//!   model was handed. A rule that accepted only the `read` tool would be a rule about tool names
//!   rather than about knowing anything, and it would miss the case where a person shows a file to a
//!   model by hand and then asks for it to be rewritten.
//!
//! The answer is read out of the conversation every time, and nothing is kept in memory. That is
//! what makes the three cases below fall out for free instead of needing storage of their own: a
//! resumed session knows what it was shown before it was saved, a branch the person came back from
//! stops counting, and two spells of the same file are the same file.
//!
//! It is a gate, so it can only refuse: it cannot repair the call or run something else in its
//! place. And it is only there if you install it, because making `write` stricter than Tau's own
//! tool is a decision about somebody else's workflow — `/seen [path]` says what it would hold back.
//!
//! ```text
//! tau install extensions/seen-before-write
//! tau "rewrite the readme to mention the new flag"
//! ```

use std::path::{Path, PathBuf};

use serde_json::Value;
use tau_coding::extensions::prelude::*;

/// The tools that put a whole file down over what was there.
const OVERWRITING: [&str; 1] = ["write"];
/// The tools whose results hand the model the contents of a file.
const SHOWING: [&str; 3] = ["read", "write", "edit"];
/// What `/seen` calls a file that nothing has been shown of.
const NEVER: &str = "not shown";

/// How much of a file the conversation has been given, as of right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shown {
    /// All of it, and the bytes are still the ones that were shown.
    Whole,
    /// The beginning of it: a read that stopped at a limit, or an output that was cut.
    Beginning,
    /// Some of it was shown, and the file has been changed since.
    Stale,
    /// Nothing has been shown.
    Never,
}

impl SeenBeforeWrite {
    /// What a `write` of these bytes would be allowed to do, given what the conversation has been
    /// shown. Split out from the hook so that the hook is only about reading the answer.
    fn verdict(shown: Shown, context: &ExtensionContext, path: &Path, bytes: usize) -> ToolGate {
        let name = display(context, path);
        match shown {
            // Shown, and unchanged: the model has the bytes it is about to replace.
            Shown::Whole => ToolGate::Allow,
            // It has the beginning of them, which is not what a `write` puts down.
            Shown::Beginning => ToolGate::Block(format!(
                "write: {name} has been shown only in part. This puts down all {bytes} bytes of it, including the part nobody has seen. Read the rest, or use `edit` for the piece you know."
            )),
            // It has seen the file, and the file has moved since.
            Shown::Stale => ToolGate::Block(format!(
                "write: {name} changed since it was last shown in this conversation ({bytes} bytes there now). Read it again; what you have is a picture of a file that is no longer there."
            )),
            Shown::Never => ToolGate::Block(format!(
                "write: {name} already exists with {bytes} bytes that have not been shown in this conversation. Read it first, then write. If only part of it changes, `edit` is the tool that says what it changed."
            )),
        }
    }
}

/// An extension that refuses to overwrite what the conversation has not been shown.
#[derive(Debug, Default)]
pub struct SeenBeforeWrite;

impl Extension for SeenBeforeWrite {
    fn name(&self) -> &str {
        "seen-before-write"
    }

    fn register(&self, api: &mut ExtensionApi<'_>) {
        api.register_command_with_details(
            "seen",
            "Say which files this conversation has been shown, and what a write over each would do.",
            "/seen [path…]",
            &[],
            |args: String, context: ExtensionContext| {
                let paths = asked_for(&context, &args);
                async move { Ok(Some(describe(&context, &paths).await)) }
            },
        );
    }

    fn before_tool_call<'a>(&'a self, call: &'a ToolCall, context: &'a ExtensionContext) -> BoxFuture<'a, ToolGate> {
        Box::pin(async move {
            if !OVERWRITING.contains(&call.name.as_str()) {
                return ToolGate::Allow;
            }
            // Nothing to compare against, so nothing to hold back: the tool itself will report a
            // call with no path, and better than this extension could.
            let Some(path) = named_path(&call.arguments) else { return ToolGate::Allow };
            let path = resolve(context, &path);
            let contents = match tokio::fs::read(&path).await {
                Ok(contents) => contents,
                // A file that is not there is what `write` is for. One that is there and cannot be
                // read is a question about permissions, not about what the model has seen, and the
                // tool will answer it.
                Err(_) => return ToolGate::Allow,
            };
            if contents.is_empty() {
                // Nothing to lose by replacing it.
                return ToolGate::Allow;
            }
            SeenBeforeWrite::verdict(seen(context, &path), context, &path, contents.len())
        })
    }
}

/// What the conversation has been shown about `path`, newest first, stopping at the first answer
/// that lets a write through.
fn seen(context: &ExtensionContext, path: &Path) -> Shown {
    let written = written_at(path);
    let mut answer = Shown::Never;
    for message in context.session.messages().iter().rev() {
        let step = match &**message {
            AgentMessage::ToolResult(result) => {
                if result.is_error || !SHOWING.contains(&result.tool_name.as_str()) || !same_file(context, &result.details, path) {
                    continue;
                }
                covered(&result.details, result.timestamp, written)
            }
            // A command the person ran, whose output the model was given. `!!` keeps a command out
            // of the context, so what the model never got cannot have been shown to it.
            AgentMessage::BashExecution(bash) => {
                if bash.exclude_from_context || bash.cancelled || !names(&bash.command, &absolute(context, path)) {
                    continue;
                }
                // A command's output has no line range to reason about, so a whole file is what is
                // taken on faith here: `cat notes.md` showed the file, and its time says whether it
                // is still that file.
                let whole = !bash.truncated;
                // A shell command that printed a file is a reading of it, not an authorship of it.
                step(whole, bash.timestamp, written, false)
            }
            _ => continue,
        };
        match step {
            Shown::Whole => return Shown::Whole,
            Shown::Beginning | Shown::Stale if answer == Shown::Never => answer = step,
            _ => {}
        }
    }
    answer
}

/// Whether one reading result covered the whole file, and whether the file has been written since
/// it was returned.
fn covered(details: &Value, shown: i64, written: Option<i64>) -> Shown {
    // A `read` says which lines it returned out of how many were there.
    let whole = match (details.get("totalLines").and_then(Value::as_u64), details.get("lastLine").and_then(Value::as_u64)) {
        (Some(total), Some(last)) => last >= total,
        // A `write` or an `edit` put the bytes there at that moment, and the model supplied them, so
        // the file is as known as it can be.
        _ => details.get("created").is_some() || details.get("diff").is_some(),
    };
    // A result with none of those fields has shown nothing this guard can stand by. Answering
    // "not shown" holds a write back with the reason the model can act on; answering "the beginning
    // of it" would hold one back with a reason that is not true.
    if !whole && details.get("totalLines").is_none() && details.get("created").is_none() && details.get("diff").is_none() {
        return Shown::Never;
    }
    // A `write` or an `edit` means the model put those bytes there itself; a `read`, a `cat`, a
    // search are readings, which somebody else may have raced.
    let wrote_it = details.get("created").is_some() || details.get("diff").is_some();
    step(whole, shown, written, wrote_it)
}

/// The answer for one reading: the whole file, the beginning of it, nothing since, or nothing at all.
fn step(whole: bool, shown: i64, written: Option<i64>, wrote_it: bool) -> Shown {
    // `None` is a file with no last-write time to be had, which is treated as unchanged: the guard
    // is about overwriting what nobody has seen, and a file whose time cannot be read is not the
    // case to start refusing on.
    //
    // A file whose last write is in the *same millisecond* as the reading, however, says nothing
    // about which came first -- and the question this answers is whether the model's picture is
    // still current. So equality counts as moved, failing closed: being wrong in that direction costs
    // one extra `read`, while being wrong the other way overwrites a change somebody made, which is
    // the whole reason the extension exists. That is what a strict `>` got wrong on a busy runner,
    // where the write landed in the millisecond the read finished and nothing looked moved.
    //
    // A last-write time *earlier* than the reading is taken as unchanged. That is right for the
    // ordinary case -- a file written at 10:00 and read at 10:05 has not moved -- and wrong on a
    // filesystem whose modification time is coarser than a millisecond, where a write that came after
    // the reading can be stamped before it. The limit is known rather than assumed away, and the
    // tests set the file's time instead of asking the clock: see `written_after_reading` in
    // `tests/seen.rs`.
    //
    // Equality is *expected*, though, when the covering answer was itself a write -- the file's
    // last-write time is that write's own timestamp, by construction. Counting it as moved made the
    // model's second edit of a file it had just written refuse itself, which is what the first
    // version of this fix did on Windows, where two calls share a millisecond routinely rather than
    // rarely. So the tie is spent by what the last answer was: a reading may have been raced, a
    // write was not.
    let moved = written.is_some_and(|written| written > shown || (!wrote_it && written == shown));
    match (whole, moved) {
        (true, false) => Shown::Whole,
        (true, true) => Shown::Stale,
        (false, false) => Shown::Beginning,
        // Part of it was shown, and the rest may have changed too: the beginning is all the model
        // has, which is not what a write replaces.
        (false, true) => Shown::Stale,
    }
}

/// When a file was last written, in the same milliseconds as a tool result's timestamp. `None` when
/// the file or its time cannot be had.
fn written_at(path: &Path) -> Option<i64> {
    let time = std::fs::metadata(path).ok().and_then(|metadata| metadata.modified().ok())?;
    let since = time.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(since.as_millis() as i64)
}

/// The path one of the arguments names, if it names one.
fn named_path(arguments: &JsonObject) -> Option<PathBuf> {
    let path = arguments.get("path")?.as_str()?;
    (!path.trim().is_empty()).then(|| PathBuf::from(path.trim()))
}

/// A path as the tools would take it: absolute as written, `~` written out, otherwise under the
/// project the session is in.
fn resolve(context: &ExtensionContext, path: &Path) -> PathBuf {
    let expanded = tau_coding::paths::expand_user(&path.display().to_string());
    if expanded.is_absolute() { expanded } else { context.session.cwd().join(expanded) }
}

/// Whether a tool result is about this same file, however the tool spelled it. `./notes.md`,
/// `notes.md` and the absolute path are one file, and a gate that compared strings would hold back
/// writes the model had every right to make — which is the failure that makes a guard get
/// uninstalled.
fn same_file(context: &ExtensionContext, details: &Value, path: &Path) -> bool {
    let Some(shown) = details.get("path").and_then(Value::as_str) else { return false };
    // Both sides are resolved the way the tools resolve them, because the spelling in a result is
    // the one the model typed (`notes.md`) and the one in a later call may be another (`./notes.md`,
    // or an absolute path from a dropped file). Canonicalising a relative path would resolve it
    // against the process, which is not the project.
    let other = resolve(context, Path::new(shown));
    match (path.canonicalize(), other.canonicalize()) {
        (Ok(one), Ok(two)) => one == two,
        // A file that has since been replaced has no canonical name, and the spelling in the result
        // is the only thing left to go by. The last two parts are compared rather than the whole
        // tail, because a tool result shows a path relative to the project and this one is absolute.
        _ => tail(path) == tail(&other),
    }
}

/// The last two components of a path, which is what identifies a file inside a project when the two
/// spellings start at different places.
fn tail(path: &Path) -> Vec<String> {
    let parts: Vec<String> = path.components().map(|part| part.as_os_str().to_string_lossy().into_owned()).collect();
    parts[parts.len().saturating_sub(2)..].to_vec()
}

/// Whether a command line looks like it printed this file. Deliberately loose: `cat a.md b.md`
/// shows both, and a rule that refused that would be about parsing shells rather than about what
/// the model was given.
/// Whether a command the person ran was about this file. The command has to carry the file's own
/// path, absolute or spelled from the project: `cat main.rs` is about `./main.rs`, and crediting it
/// to `src/main.rs` because they share a last component would open a file nobody read.
fn names(command: &str, spellings: &[String]) -> bool {
    spellings.iter().any(|spelling| command.contains(spelling.as_str()))
}

/// Every way this file can be named from where a command runs.
fn absolute(context: &ExtensionContext, path: &Path) -> Vec<String> {
    let mut spellings = vec![path.display().to_string()];
    if let Ok(relative) = path.strip_prefix(context.session.cwd()) {
        spellings.push(relative.display().to_string());
        // `./notes.md` is the same instruction as `notes.md` and is typed more often than the test
        // above suggested.
        spellings.insert(0, format!("./{relative}", relative = relative.display()));
    }
    spellings
}

/// The paths `/seen` was given, resolved as the tools resolve them. With none, the files it has
/// been asked about are the ones the conversation has shown, which is the useful answer and the
/// only one that can be given without a file name.
fn asked_for(context: &ExtensionContext, args: &str) -> Vec<PathBuf> {
    let named: Vec<PathBuf> = args.split_whitespace().map(Path::new).map(|path| resolve(context, path)).collect();
    if !named.is_empty() {
        return named;
    }
    context
        .session
        .messages()
        .iter()
        .filter_map(|message| message.as_tool_result())
        .filter(|result| SHOWING.contains(&result.tool_name.as_str()) && !result.is_error)
        .filter_map(|result| result.details.get("path").and_then(Value::as_str).map(PathBuf::from))
        .map(|path| resolve(context, &path))
        .collect()
}

/// What `/seen` answers: each file, and what a `write` over it would do right now.
async fn describe(context: &ExtensionContext, paths: &[PathBuf]) -> String {
    if paths.is_empty() {
        return "Nothing has been shown to this conversation yet, so a `write` over any file that exists would be held back. `/seen <path>` asks about one file.".to_owned();
    }
    let mut lines = Vec::new();
    for path in paths {
        let state = match tokio::fs::read(path).await {
            Ok(contents) if contents.is_empty() => "empty, so nothing to lose".to_owned(),
            Ok(contents) => {
                let shown = seen(context, path);
                match shown {
                    Shown::Whole => format!("shown in full, unchanged ({} bytes)", contents.len()),
                    Shown::Beginning => format!("shown only in part ({} bytes there now)", contents.len()),
                    Shown::Stale => format!("shown, then changed on disk ({} bytes there now)", contents.len()),
                    Shown::Never => format!("{NEVER} ({} bytes there)", contents.len()),
                }
            }
            Err(_) if contents_missing(path) => "not there, so a write creates it".to_owned(),
            Err(_) => "there but not readable".to_owned(),
        };
        lines.push(format!("- {}: {}", display(context, path), state));
    }
    format!("What a `write` would be allowed to do, file by file:\n{}", lines.join("\n"))
}

/// A path for a message a person or a model reads: inside the project, spelled from it, because an
/// absolute path in a refusal is ninety characters of temporary directory in front of the eight that
/// say which file.
fn display(context: &ExtensionContext, path: &Path) -> String {
    match path.strip_prefix(context.session.cwd()) {
        Ok(relative) if !relative.as_os_str().is_empty() => relative.display().to_string(),
        _ => path.display().to_string(),
    }
}

/// Whether a path is simply not there, rather than there and unreadable.
fn contents_missing(path: &Path) -> bool {
    matches!(path.try_exists(), Ok(false))
}

/// The entry point `tau install` looks for.
pub fn extension() -> Arc<dyn Extension> {
    Arc::new(SeenBeforeWrite)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(total: u64, last: u64) -> Value {
        json!({"path": "src/main.rs", "totalLines": total, "lastLine": last})
    }

    #[test]
    fn a_reading_to_the_last_line_is_a_reading_of_the_file() {
        assert!(matches!(covered(&reading(9, 9), 100, Some(90)), Shown::Whole));
        // One line short of the end is not the file, and the difference is invisible from the name.
        assert!(matches!(covered(&reading(9, 8), 100, Some(90)), Shown::Beginning));
    }

    #[test]
    fn a_reading_cut_at_a_limit_is_a_reading_of_the_beginning_only() {
        let cut = json!({"path": "big.rs", "totalLines": 4000, "lastLine": 50, "truncation": {"truncated": true}});
        assert!(matches!(covered(&cut, 100, Some(90)), Shown::Beginning));
    }

    #[test]
    fn what_the_model_wrote_itself_counts_as_a_reading() {
        // `write` and `edit` report no line range at all, only that they put bytes there.
        let written = json!({"path": "new.rs", "bytes": 12, "lines": 2, "created": true});
        let edited = json!({"path": "src/main.rs", "edits": 1, "diff": "--- a\n+++ b\n"});
        assert!(matches!(covered(&written, 100, Some(90)), Shown::Whole));
        assert!(matches!(covered(&edited, 100, Some(90)), Shown::Whole));
        // A tool this program does not know has shown nothing, which holds a write back rather than
        // waving it through.
        assert!(matches!(covered(&json!({"path": "src/main.rs"}), 100, Some(90)), Shown::Never));
    }

    #[test]
    fn a_file_written_after_the_reading_is_a_different_file() {
        assert!(matches!(step(true, 100, Some(90), false), Shown::Whole), "unchanged since");
        assert!(matches!(step(true, 100, Some(110), false), Shown::Stale), "written after");
        // The same millisecond is not evidence of an ordering. This is the case a busy runner
        // lands on: the reading and the person's save finish within one tick, `>` finds nothing
        // moved, and a write over a file nobody has seen runs.
        assert!(matches!(step(true, 100, Some(100), false), Shown::Stale), "a write in the same millisecond as the read was treated as unchanged");
        assert!(matches!(step(false, 100, Some(100), false), Shown::Stale), "part shown, same millisecond");
        // The half the first version of this fix got wrong: equality after the model's OWN write is
        // the ordinary case -- that is what writing a file does to its timestamp -- and holding it
        // made a model's second edit of a file it had just written refuse itself. On Windows, where
        // two calls share a millisecond routinely, `>=` alone broke
        // `a_file_the_conversation_wrote_is_a_file_it_knows` on the first run after it landed.
        assert!(matches!(step(true, 100, Some(100), true), Shown::Whole), "the model was told its own write had changed the file");
        assert!(matches!(step(false, 100, Some(110), false), Shown::Stale), "part shown and written after");
        // A file with no last-write time to be had is treated as unchanged: the guard is about
        // overwriting what nobody has seen, not about file systems that cannot answer questions.
        assert!(matches!(step(true, 100, None, false), Shown::Whole));
    }

    #[test]
    fn a_command_names_the_file_it_was_told_about() {
        // The spellings a file in `/p/src` can be named by, as `absolute` builds them.
        let nested = ["/p/src/main.rs".to_owned(), "./src/main.rs".to_owned(), "src/main.rs".to_owned()];
        let root = ["/p/notes.md".to_owned(), "./notes.md".to_owned(), "notes.md".to_owned()];
        assert!(names("cat notes.md", &root));
        assert!(names("sed -n 1,20p ./src/main.rs", &nested));
        // A shared last component is not the same file: crediting `cat main.rs` to `src/main.rs`
        // would open a file nobody read.
        assert!(!names("cat main.rs", &nested));
        assert!(!names("ls src", &nested));
    }
}
