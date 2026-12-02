//! Checkpoints: a snapshot of every file `write` and `edit` changes, and a way back.
//!
//! An agent that edits files gets it wrong sometimes, and the cost of getting it wrong is the
//! thing it overwrote. Tau keeps the whole conversation, so a change can be *read* out of the
//! session file and put back by hand; what it could not do was put it back. This extension does
//! that, for the two tools whose arguments name one file:
//!
//! - before `write` or `edit` runs, the file as it stands is copied into
//!   `~/.tau/checkpoints/<session id>/`; when the tool has finished, the file is hashed again,
//!   and the pair is kept as one checkpoint only if the two differ;
//! - `/undo [count]` puts files back the way they were, newest change first, and says which ones
//!   it touched and which it left alone;
//! - `/checkpoints` lists what is held, with the tool, the file and the time.
//!
//! Three rules shape the rest:
//!
//! - **A checkpoint never holds a work up.** A snapshot that cannot be taken is reported and the
//!   tool runs anyway; a safety net that stops work is something else.
//! - **`/undo` does not overwrite what it did not write.** A file whose content is not what the
//!   tool left behind is a file a person has changed since, so it is skipped and named. `--force`
//!   says otherwise.
//! - **The conversation learns about the undo.** The files are back; the model still believes it
//!   wrote what it wrote. So `/undo` adds a message that is not displayed but is sent: a model
//!   that reads a file it thinks it last wrote, and finds something else, learns nothing good
//!   from the surprise.
//! - **`bash` is not checkpointed.** A command can change anything, and there is no promise to
//!   keep. `/undo` is a command rather than a tool because it is the person's safety valve: a
//!   model that made a bad change should say so and fix it on the record, not take it back
//!   quietly.
//!
//! The index is one JSON object per line, so a checkpoint folder can be read and mended by hand,
//! as a session file can.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tau_coding::extensions::prelude::*;
use tau_coding::fsutil::{FileLock, write_private_atomic};
use tau_coding::paths::TauPaths;
use tau_coding::session_manager::{format_time, validate_session_id};
use tau_coding::tools::ToolEnv;

/// Checkpoints to keep for a session. Older ones are dropped, with their snapshots.
const MAX_CHECKPOINTS: usize = 50;
/// A file larger than this is not snapshotted: copying 8 MB before every edit costs more than
/// the chance of wanting it back.
const MAX_SNAPSHOT_BYTES: u64 = 8 * 1024 * 1024;
/// The most changes one `/undo` will make, and the most `/checkpoints` will show.
const MAX_SHOWN: usize = 25;
/// What a file that was not there is said to hold.
const ABSENT: &str = "absent";

/// What one call to `write` or `edit` did to one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Checkpoint {
    /// Counts up within the session, and names the snapshot file.
    pub seq: u64,
    pub tool: String,
    /// The file as the session sees it: relative to the working directory when it is under it.
    pub path: String,
    /// Whether the file existed before the tool ran. A checkpoint of a file that did not is
    /// undone by removing it.
    pub existed: bool,
    /// What the file held, and what the tool left. The second is what `/undo` looks for before
    /// it writes over a file.
    pub before: String,
    pub after: String,
    /// How big the file was before, so a list can say what a checkpoint is worth.
    pub bytes: u64,
    pub created_at: i64,
    /// Whether `/undo` has already put this one back.
    #[serde(default)]
    pub undone: bool,
}

/// What `before_tool_call` saved for `after_tool_call` to finish.
#[derive(Debug)]
struct Pending {
    /// The copy of what the file held, waiting to become a snapshot or to be thrown away.
    temporary: PathBuf,
    absolute: PathBuf,
    shown: String,
    existed: bool,
    before: String,
    bytes: u64,
}

/// Where one session's checkpoints live.
#[derive(Debug, Clone)]
struct Store {
    directory: PathBuf,
}

impl Store {
    /// The folder for one session. The id becomes a path component, so it goes through the same
    /// check a session file name does.
    fn for_session(paths: &TauPaths, session_id: &str) -> Result<Store, String> {
        validate_session_id(session_id).map_err(|error| error.to_owned())?;
        Ok(Store { directory: paths.home.join("checkpoints").join(session_id) })
    }

    fn index_path(&self) -> PathBuf {
        self.directory.join("index.jsonl")
    }

    fn snapshot_path(&self, seq: u64) -> PathBuf {
        self.directory.join(format!("{seq:06}.before"))
    }

    /// A name for the copy held between the two hooks of one call. A tool-call id arrives with
    /// the model's answer, so it is hashed rather than used as a file name.
    fn waiting_path(&self, call_id: &str) -> PathBuf {
        self.directory.join(format!("waiting-{}.before", token(call_id.as_bytes())))
    }

    /// The checkpoints, oldest first. An index that cannot be read is no checkpoints: opening a
    /// session must not fail because of this extension.
    fn load(&self) -> Vec<Checkpoint> {
        let text = std::fs::read_to_string(self.index_path()).unwrap_or_default();
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .filter_map(|line| serde_json::from_str::<Checkpoint>(line).ok())
            // A checkpoint whose snapshot has gone is not one that can be undone.
            .filter(|checkpoint| !checkpoint.existed || self.snapshot_path(checkpoint.seq).is_file())
            .collect()
    }

    /// Replace the index, keeping the newest `MAX_CHECKPOINTS` entries, and drop the snapshots
    /// that fell out of it. Copies still waiting on a tool call are left where they are.
    fn save(&self, checkpoints: &[Checkpoint]) -> Result<(), String> {
        std::fs::create_dir_all(&self.directory).map_err(|error| format!("could not make {}: {error}", self.directory.display()))?;
        let kept = &checkpoints[checkpoints.len().saturating_sub(MAX_CHECKPOINTS)..];
        let text: String = kept.iter().filter_map(|entry| serde_json::to_string(entry).ok()).map(|line| format!("{line}\n")).collect();
        write_private_atomic(&self.index_path(), text.as_bytes()).map_err(|error| format!("could not write the checkpoint index: {error}"))?;
        let snapshots: Vec<PathBuf> = kept.iter().filter(|checkpoint| checkpoint.existed).map(|checkpoint| self.snapshot_path(checkpoint.seq)).collect();
        if let Ok(entries) = std::fs::read_dir(&self.directory) {
            for entry in entries.flatten() {
                let path = entry.path();
                let named = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
                // Only this extension's own snapshots, and only the ones no longer listed.
                if named.ends_with(".before") && !named.starts_with("waiting-") && !snapshots.contains(&path) {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
        Ok(())
    }
}

/// A mark for the content of a file: twelve hex characters of its SHA-256, enough to tell two
/// versions of one file apart and short enough to print.
fn hash(bytes: &[u8]) -> String {
    format!("sha256:{}", token(bytes))
}

fn token(bytes: &[u8]) -> String {
    let mut digest = Sha256::new();
    digest.update(bytes);
    digest.finalize().iter().take(6).map(|byte| format!("{byte:02x}")).collect()
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|since| since.as_millis() as i64).unwrap_or_default()
}

/// The file one of the two tools is about to change, if it is one of the two.
fn target(call: &ToolCall) -> Option<String> {
    if !matches!(call.name.as_str(), "write" | "edit") {
        return None;
    }
    call.arguments.get("path").and_then(Value::as_str).map(str::to_owned)
}

/// How to write a path to a person: inside the project as the project sees it, outside it in
/// full.
fn shown_path(path: &Path, cwd: &Path) -> String {
    match path.strip_prefix(cwd) {
        Ok(relative) if !relative.as_os_str().is_empty() => relative.display().to_string(),
        _ => path.display().to_string(),
    }
}

/// Copy the file out of the way, before the tool reaches it.
fn snapshot(store: &Store, env: &ToolEnv, path: &str, call_id: &str) -> Result<Pending, String> {
    let absolute = env.resolve(path);
    let shown = shown_path(&absolute, &env.cwd);
    let bytes = match std::fs::read(&absolute) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("could not read {shown}: {error}")),
    };
    let size = bytes.as_ref().map_or(0, Vec::len) as u64;
    if size > MAX_SNAPSHOT_BYTES {
        return Err(format!("{shown} is over 8 MB, so it was not checkpointed"));
    }
    std::fs::create_dir_all(&store.directory).map_err(|error| format!("could not make {}: {error}", store.directory.display()))?;
    let temporary = store.waiting_path(call_id);
    if let Some(bytes) = &bytes {
        std::fs::write(&temporary, bytes).map_err(|error| format!("could not keep a copy of {shown}: {error}"))?;
    }
    Ok(Pending { temporary, absolute, shown, existed: bytes.is_some(), before: bytes.as_deref().map(hash).unwrap_or_else(|| ABSENT.to_owned()), bytes: size })
}

/// Close one call out: keep the pair as a checkpoint when the file is different now, throw the
/// copy away when it is not. Returns how many checkpoints the session now holds.
fn finish(store: &Store, pending: Pending, tool: &str) -> Result<usize, String> {
    let current = match std::fs::read(&pending.absolute) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            let _ = std::fs::remove_file(&pending.temporary);
            return Err(format!("could not read {}: {error}", pending.shown));
        }
    };
    let after = current.as_deref().map(hash).unwrap_or_else(|| ABSENT.to_owned());
    if after == pending.before {
        // Nothing to undo: a write of the same bytes, or an edit that failed before it wrote.
        let _ = std::fs::remove_file(&pending.temporary);
        return Ok(store.load().len());
    }
    let _lock = FileLock::acquire(&store.index_path()).map_err(|error| format!("could not lock the checkpoint index: {error}"))?;
    let mut checkpoints = store.load();
    let seq = checkpoints.iter().map(|checkpoint| checkpoint.seq).max().unwrap_or(0) + 1;
    if pending.existed {
        std::fs::rename(&pending.temporary, store.snapshot_path(seq)).map_err(|error| format!("could not keep the snapshot of {}: {error}", pending.shown))?;
    } else {
        let _ = std::fs::remove_file(&pending.temporary);
    }
    checkpoints.push(Checkpoint {
        seq,
        tool: tool.to_owned(),
        path: pending.shown,
        existed: pending.existed,
        before: pending.before,
        after,
        bytes: pending.bytes,
        created_at: now_ms(),
        undone: false,
    });
    store.save(&checkpoints)?;
    Ok(checkpoints.len().min(MAX_CHECKPOINTS))
}

/// What `/undo` did.
#[derive(Debug, Default, PartialEq, Eq)]
struct Restoration {
    done: Vec<String>,
    skipped: Vec<String>,
    /// There was nothing left to put back.
    empty: bool,
}

impl Restoration {
    fn text(&self) -> String {
        if self.empty {
            return "Nothing to undo: no checkpoint is waiting.".to_owned();
        }
        let mut lines = self.done.iter().map(|item| format!("Restored {item}")).collect::<Vec<_>>();
        lines.extend(self.skipped.iter().map(|item| format!("Left alone: {item}")));
        if lines.is_empty() {
            return "Nothing was put back; see what is held with /checkpoints.".to_owned();
        }
        lines.join("\n")
    }
}

/// Put files back, newest first. A file that holds something other than what the tool left is
/// skipped, unless `force`.
fn restore(store: &Store, env: &ToolEnv, count: usize, force: bool) -> Result<Restoration, String> {
    let _lock = FileLock::acquire(&store.index_path()).map_err(|error| format!("could not lock the checkpoint index: {error}"))?;
    let mut checkpoints = store.load();
    let mut restoration = Restoration::default();
    let wanted: Vec<usize> =
        checkpoints.iter().enumerate().filter(|(_, checkpoint)| !checkpoint.undone).map(|(index, _)| index).rev().take(count.clamp(1, MAX_SHOWN)).collect();
    if wanted.is_empty() {
        restoration.empty = true;
        return Ok(restoration);
    }
    // Newest first, so that a chain of changes to one file unwinds in order.
    for index in wanted {
        // A copy, because the loop both reads the entry and marks it undone.
        let checkpoint = checkpoints[index].clone();
        let absolute = env.resolve(&checkpoint.path);
        let current = match std::fs::read(&absolute) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                restoration.skipped.push(format!("{} ({error})", checkpoint.path));
                continue;
            }
        };
        let here = current.as_deref().map(hash).unwrap_or_else(|| ABSENT.to_owned());
        if !force && here != checkpoint.after {
            restoration.skipped.push(format!("{} (it holds something else than the tool left; /undo --force puts it back anyway)", checkpoint.path));
            continue;
        }
        let back = if checkpoint.existed {
            match std::fs::read(store.snapshot_path(checkpoint.seq)) {
                Ok(bytes) => bytes,
                Err(error) => {
                    restoration.skipped.push(format!("{} (its snapshot could not be read: {error})", checkpoint.path));
                    continue;
                }
            }
        } else {
            Vec::new()
        };
        // A file the tool made is undone by removing it; one it changed by writing the copy back.
        let put = match (checkpoint.existed, &current) {
            (true, _) => std::fs::write(&absolute, &back).map_err(|error| format!("{}: {error}", checkpoint.path)),
            (false, None) => Ok(()),
            (false, Some(_)) => std::fs::remove_file(&absolute).map_err(|error| format!("{}: {error}", checkpoint.path)),
        };
        if let Err(error) = put {
            restoration.skipped.push(error);
            continue;
        }
        checkpoints[index].undone = true;
        let when = format_time(checkpoint.created_at);
        let forced = if force { " The file held something else; you asked for it anyway." } else { "" };
        restoration.done.push(if checkpoint.existed {
            format!("{} to what it held before {} at {} ({}).{forced}", checkpoint.path, checkpoint.tool, when, format_size(checkpoint.bytes as usize))
        } else {
            format!("{} removed: {} made it at {}, and it was not there before.{forced}", checkpoint.path, checkpoint.tool, when)
        });
    }
    store.save(&checkpoints)?;
    Ok(restoration)
}

/// The index as a person reads it, newest first.
fn listing(store: &Store) -> String {
    let checkpoints = store.load();
    if checkpoints.is_empty() {
        return "No checkpoints yet. `write` and `edit` make one before they change a file.".to_owned();
    }
    let waiting = checkpoints.iter().filter(|checkpoint| !checkpoint.undone).count();
    let mut lines = vec![format!("{waiting} of {} can be put back:", checkpoints.len())];
    for checkpoint in checkpoints.iter().rev().take(MAX_SHOWN) {
        lines.push(format!(
            "{:>4}  {}  {:<5} {path}  {before} → {after}{undone}",
            checkpoint.seq,
            format_time(checkpoint.created_at),
            checkpoint.tool,
            path = checkpoint.path,
            before = short(&checkpoint.before),
            after = short(&checkpoint.after),
            undone = if checkpoint.undone { "  (undone)" } else { "" },
        ));
    }
    if checkpoints.len() > MAX_SHOWN {
        lines.push(format!("… and {} older.", checkpoints.len() - MAX_SHOWN));
    }
    lines.push(String::new());
    lines.push("/undo puts the newest back; /undo 3 the newest three.".to_owned());
    lines.join("\n")
}

/// A mark shortened for a line of output.
fn short(hash: &str) -> String {
    hash.strip_prefix("sha256:").unwrap_or(hash).to_owned()
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

fn format_size(bytes: usize) -> String {
    if bytes < 1024 { format!("{bytes} bytes") } else { format!("{} KB", bytes.div_ceil(1024)) }
}

/// The extension. The map between the two hooks of one call is the only state kept in memory;
/// the index on disk is the state between sessions of one checkout.
struct CheckpointsExtension {
    pending: Mutex<HashMap<String, Pending>>,
}

impl CheckpointsExtension {
    fn new() -> Self {
        Self { pending: Mutex::new(HashMap::new()) }
    }

    /// The map, taken however it was left: a poisoned one only loses pending snapshots.
    fn pending(&self) -> MutexGuard<'_, HashMap<String, Pending>> {
        self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Where this session keeps its checkpoints.
fn store_of(context: &ExtensionContext) -> Result<Store, String> {
    Store::for_session(context.session.paths(), &context.session.session_id())
}

impl Extension for CheckpointsExtension {
    fn name(&self) -> &str {
        "checkpoints"
    }

    fn register(&self, api: &mut ExtensionApi<'_>) {
        api.register_command_with_details(
            "checkpoints",
            "List the files this session changed and can put back.",
            "/checkpoints",
            &[],
            |args: String, context: ExtensionContext| async move {
                let _ = args;
                let store = store_of(&context)?;
                Ok(Some(listing(&store)))
            },
        );

        api.register_command_with_details(
            "undo",
            "Put files back the way they were before the last change.",
            "/undo [--force] [count]",
            &[],
            |args: String, context: ExtensionContext| async move {
                let store = store_of(&context)?;
                let words: Vec<&str> = args.split_whitespace().collect();
                let force = words.iter().any(|word| *word == "--force" || *word == "-f");
                let count = words.iter().find_map(|word| word.parse::<usize>().ok()).unwrap_or(1);
                let env = ToolEnv::new(context.session.cwd());
                let restoration = tokio::task::spawn_blocking(move || restore(&store, &env, count, force)).await.map_err(|error| error.to_string())??;
                // What was put back belongs in the conversation. The session says the model wrote
                // the file; without this it goes on believing that, and reads a file it thinks it
                // knows. `display: false`: the person has just been told, in the command's answer.
                if !restoration.done.is_empty() {
                    let text = format!(
                        "The user put {} file{} back with /undo, so what you wrote there is gone: {}. Read {} again before editing {}.",
                        restoration.done.len(),
                        plural(restoration.done.len()),
                        restoration.done.join("; "),
                        if restoration.done.len() == 1 { "it" } else { "them" },
                        if restoration.done.len() == 1 { "it" } else { "them" },
                    );
                    let details = json!({ "undone": restoration.done, "forced": force });
                    if let Err(error) = context.session.send_custom_message("checkpoint_undo", text, false, details, false).await {
                        context.notify(format!("The files are back; the conversation could not be told: {error}"), NoticeLevel::Warning);
                    }
                }
                Ok(Some(restoration.text()))
            },
        );
    }

    fn before_tool_call<'a>(&'a self, call: &'a ToolCall, context: &'a ExtensionContext) -> BoxFuture<'a, ToolGate> {
        // Only the two tools whose arguments name the one file they change.
        let Some(path) = target(call).filter(|path| !path.is_empty()) else { return Box::pin(async { ToolGate::Allow }) };
        let store = store_of(context).ok();
        let call_id = call.id.clone();
        let waiting = call_id.clone();
        let shown = path.clone();
        let env = ToolEnv::new(context.session.cwd());
        Box::pin(async move {
            let Some(store) = store else { return ToolGate::Allow };
            let taken = tokio::task::spawn_blocking(move || snapshot(&store, &env, &path, &waiting)).await;
            match taken {
                Ok(Ok(pending)) => {
                    self.pending().insert(call_id, pending);
                    ToolGate::Allow
                }
                // The net is missing. Say so, and let the write through: a checkpoint is not a
                // gate, and holding a tool up because its bookkeeping failed is the wrong way
                // round.
                Ok(Err(reason)) => {
                    context.notify(format!("No checkpoint of {shown}: {reason}"), NoticeLevel::Warning);
                    ToolGate::Allow
                }
                Err(_) => {
                    context.notify(format!("No checkpoint of {shown}: the copy did not finish."), NoticeLevel::Warning);
                    ToolGate::Allow
                }
            }
        })
    }

    fn after_tool_call<'a>(&'a self, call: &'a ToolCall, outcome: ToolOutcome, context: &'a ExtensionContext) -> BoxFuture<'a, ToolOutcome> {
        let pending = self.pending().remove(&call.id);
        let store = store_of(context).ok();
        let tool = call.name.clone();
        Box::pin(async move {
            // A call whose copy was never taken has nothing to close; a copy with nowhere to go
            // is one to throw away.
            let Some(pending) = pending else { return outcome };
            let Some(store) = store else {
                let _ = std::fs::remove_file(&pending.temporary);
                return outcome;
            };
            // A call that failed may still have written something before it failed, so the file
            // is hashed either way; what decides is whether the two marks differ.
            let held = tokio::task::spawn_blocking(move || finish(&store, pending, &tool)).await;
            match held {
                Ok(Ok(held)) => {
                    context.set_status("checkpoints", Some(&format!("{held} checkpoint{}", if held == 1 { "" } else { "s" })));
                }
                Ok(Err(reason)) => context.notify(reason, NoticeLevel::Warning),
                Err(_) => context.notify("A checkpoint did not finish.".to_owned(), NoticeLevel::Warning),
            }
            outcome
        })
    }
}

/// The entry point `tau install` looks for.
pub fn extension() -> Arc<dyn Extension> {
    Arc::new(CheckpointsExtension::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tau_coding::commands::CommandOutcome;
    use tau_coding::testing::ScriptedSession;
    use tau_coding::testing::fake::FakeTurn;

    /// The output of a command, which the tests all read the same way.
    async fn command(session: &tau_coding::CodingSession, line: &str) -> String {
        match session.run_command(line).await.unwrap() {
            CommandOutcome::Done(Some(text)) => text,
            other => panic!("{line} gave {other:?}"),
        }
    }

    fn arguments(value: Value) -> JsonObject {
        value.as_object().cloned().unwrap()
    }

    fn read(path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    #[tokio::test]
    async fn a_write_over_a_file_can_be_put_back() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![FakeTurn::tool_call("write", json!({"path": "notes.md", "content": "second"})), FakeTurn::text("done")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        std::fs::write(scripted.cwd.join("notes.md"), "first")?;

        scripted.ask("overwrite the note").await?;
        assert_eq!(read(&scripted.cwd.join("notes.md")).as_deref(), Some("second"));

        let answer = command(&scripted.session, "/undo").await;
        assert!(answer.contains("notes.md") && answer.contains("before write at"), "{answer}");
        assert_eq!(read(&scripted.cwd.join("notes.md")).as_deref(), Some("first"), "the file as it stood before the tool ran");
        assert!(command(&scripted.session, "/undo").await.starts_with("Nothing to undo"), "one undo is one change");
        Ok(())
    }

    #[tokio::test]
    async fn a_file_the_tool_made_is_removed_and_one_it_left_alone_is_not_touched() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![FakeTurn::tool_call("write", json!({"path": "new.txt", "content": "made"})), FakeTurn::text("done")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        scripted.ask("make a file").await?;
        assert!(scripted.cwd.join("new.txt").is_file());

        let answer = command(&scripted.session, "/undo").await;
        assert!(answer.contains("removed") && answer.contains("it was not there before"), "{answer}");
        assert!(!scripted.cwd.join("new.txt").exists(), "undoing a creation is a removal");
        Ok(())
    }

    #[tokio::test]
    async fn a_change_a_person_made_since_is_not_overwritten() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![FakeTurn::tool_call("edit", json!({"path": "a.rs", "edits": [{"oldText": "one", "newText": "two"}]})), FakeTurn::text("done")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        std::fs::write(scripted.cwd.join("a.rs"), "one\n")?;
        scripted.ask("change it").await?;
        assert_eq!(read(&scripted.cwd.join("a.rs")).as_deref(), Some("two\n"));
        // The person edits the file themselves.
        std::fs::write(scripted.cwd.join("a.rs"), "two, and then I changed it\n")?;

        let answer = command(&scripted.session, "/undo").await;
        assert!(answer.contains("Left alone") && answer.contains("something else than the tool left"), "{answer}");
        assert_eq!(read(&scripted.cwd.join("a.rs")).as_deref(), Some("two, and then I changed it\n"), "their work is not thrown away");

        let answer = command(&scripted.session, "/undo --force").await;
        assert!(answer.contains("you asked for it anyway"), "{answer}");
        assert_eq!(read(&scripted.cwd.join("a.rs")).as_deref(), Some("one\n"), "asked for, it goes back");
        Ok(())
    }

    #[tokio::test]
    async fn a_chain_of_changes_unwinds_in_order() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![
            FakeTurn::tool_call("write", json!({"path": "f.txt", "content": "one"})),
            FakeTurn::text("first"),
            FakeTurn::tool_call("write", json!({"path": "f.txt", "content": "two"})),
            FakeTurn::text("second"),
        ];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        scripted.ask("write one").await?;
        scripted.ask("write two").await?;
        assert_eq!(read(&scripted.cwd.join("f.txt")).as_deref(), Some("two"));
        assert!(command(&scripted.session, "/checkpoints").await.contains("2 of 2 can be put back"));

        let answer = command(&scripted.session, "/undo 2").await;
        assert_eq!(answer.matches("Restored").count(), 2, "{answer}");
        assert!(!scripted.cwd.join("f.txt").exists(), "back past its own creation, the file is gone");
        Ok(())
    }

    #[tokio::test]
    async fn nothing_is_kept_for_a_call_that_changed_nothing() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![
            // A write of the bytes that are already there, and an edit that finds nothing.
            FakeTurn::tool_call("write", json!({"path": "same.txt", "content": "unchanged"})),
            FakeTurn::tool_call("edit", json!({"path": "same.txt", "edits": [{"oldText": "not there", "newText": "no"}]})),
            FakeTurn::text("done"),
        ];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        std::fs::write(scripted.cwd.join("same.txt"), "unchanged")?;
        scripted.ask("leave it alone").await?;
        assert!(command(&scripted.session, "/checkpoints").await.starts_with("No checkpoints yet."), "nothing is kept for a call that changed nothing");
        assert_eq!(read(&scripted.cwd.join("same.txt")).as_deref(), Some("unchanged"));
        Ok(())
    }

    #[tokio::test]
    async fn the_other_tools_make_no_checkpoint() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![
            FakeTurn::tool_call("read", json!({"path": "notes.md"})),
            FakeTurn::tool_call("bash", json!({"command": "echo hi", "description": "print"})),
            FakeTurn::text("done"),
        ];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        std::fs::write(scripted.cwd.join("notes.md"), "content\n")?;
        scripted.ask("look, do not write").await?;
        assert!(command(&scripted.session, "/checkpoints").await.starts_with("No checkpoints yet."));
        Ok(())
    }

    #[tokio::test]
    async fn a_snapshot_is_kept_under_the_sessions_own_folder_and_the_status_says_so() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![FakeTurn::tool_call("write", json!({"path": "x.txt", "content": "x"})), FakeTurn::text("done")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        std::fs::write(scripted.cwd.join("x.txt"), "y\n")?;
        let events = scripted.ask("change x").await?;
        let statuses: Vec<String> = events
            .iter()
            .filter_map(|event| match event {
                SessionEvent::Status { text: Some(text), key, .. } if key == "checkpoints" => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(statuses, ["1 checkpoint"], "{statuses:?}");

        let folder = scripted.session.paths().home.join("checkpoints").join(scripted.session.session_id());
        let index = folder.join("index.jsonl");
        assert!(index.is_file(), "{} was not written", index.display());
        assert!(folder.join("000001.before").is_file(), "the copy of what was there");
        assert!(!folder.join("waiting-000001.before").exists(), "the waiting copy became the snapshot");
        let listed = serde_json::from_str::<Checkpoint>(&std::fs::read_to_string(&index)?)?;
        assert_eq!((listed.path.as_str(), listed.tool.as_str(), listed.existed, listed.undone), ("x.txt", "write", true, false));
        assert_eq!(read(&folder.join("000001.before")).as_deref(), Some("y\n"));
        Ok(())
    }

    #[tokio::test]
    async fn an_index_that_cannot_be_read_is_no_checkpoints_and_stops_nothing() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![FakeTurn::tool_call("write", json!({"path": "x.txt", "content": "x"})), FakeTurn::text("done")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        std::fs::write(scripted.cwd.join("x.txt"), "y\n")?;
        scripted.ask("change x").await?;
        let store = Store::for_session(scripted.session.paths(), &scripted.session.session_id())?;
        std::fs::write(store.index_path(), "this is not a checkpoint\n")?;
        assert!(store.load().is_empty(), "a line that cannot be read is skipped");

        // The session works: the next write starts the index again, and the undo finds one entry.
        let answer = command(&scripted.session, "/undo").await;
        assert!(answer.starts_with("Nothing to undo"), "{answer}");
        assert!(listing(&store).starts_with("No checkpoints yet."), "{}", listing(&store));
        Ok(())
    }

    #[tokio::test]
    async fn an_undo_is_in_the_conversation_so_the_model_knows_the_file_changed() -> Result<(), Box<dyn std::error::Error>> {
        // A session read the next week has to show both: that the model wrote the file, and that
        // the person took it back. The model has to know too, or it goes on acting on a file it
        // believes it last wrote.
        let turns = vec![FakeTurn::tool_call("write", json!({"path": "f.txt", "content": "two"})), FakeTurn::text("done"), FakeTurn::text("noted")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        std::fs::write(scripted.cwd.join("f.txt"), "one\n")?;
        scripted.ask("change it").await?;
        command(&scripted.session, "/undo").await;

        // It is in the session file, as a message that is not shown.
        let stored = scripted.session.entries();
        let undone: Vec<&tau_agent::session::SessionEntry> = stored
            .iter()
            .filter(|entry| matches!(&entry.kind, tau_agent::session::EntryKind::CustomMessage { custom_type, .. } if custom_type == "checkpoint_undo"))
            .collect();
        assert_eq!(undone.len(), 1, "{undone:?}");
        let tau_agent::session::EntryKind::CustomMessage { content, display, details, .. } = &undone[0].kind else { unreachable!() };
        assert!(!display, "the person was told by the command's own answer");
        assert_eq!(details["forced"], json!(false));
        assert!(details["undone"][0].as_str().unwrap().contains("f.txt"), "{details}");
        assert!(content.text().contains("put 1 file back with /undo"), "{:?}", content.text());

        // And it reaches the next request, so the model reads it.
        scripted.ask("is the file as you left it?").await?;
        let sent = format!("{:?}", scripted.provider.requests());
        assert!(sent.contains("put 1 file back with /undo"), "{sent}");
        assert!(sent.contains("Read it again before editing it"), "{sent}");
        Ok(())
    }

    #[test]
    fn only_the_newest_fifty_are_held_and_their_snapshots_with_them() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(cwd.join("f.txt"), "0\n").unwrap();
        let store = Store { directory: directory.path().join("tau/checkpoints/s1") };
        let env = ToolEnv::new(&cwd);
        let call = |id: &str| ToolCall::new(id, "write", arguments(json!({"path": "f.txt"})));

        for round in 1..=60 {
            let pending = snapshot(&store, &env, "f.txt", &call(&format!("c{round}")).id).unwrap();
            std::fs::write(cwd.join("f.txt"), format!("{round}\n")).unwrap();
            let held = finish(&store, pending, "write").unwrap();
            assert_eq!(held, round.min(MAX_CHECKPOINTS), "the count grows to the cap and stays there");
        }
        let checkpoints = store.load();
        assert_eq!(checkpoints.len(), MAX_CHECKPOINTS);
        assert_eq!(checkpoints.first().unwrap().seq, 11, "the ten oldest are gone");
        assert_eq!(checkpoints.last().unwrap().seq, 60);
        assert!(!store.snapshot_path(10).exists(), "and their snapshots with them");
        assert!(store.snapshot_path(11).is_file());
    }

    #[test]
    fn a_waiting_copy_is_not_cleaned_up_by_a_save() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(cwd.join("f.txt"), "one\n").unwrap();
        let store = Store { directory: directory.path().join("tau/checkpoints/s1") };
        let env = ToolEnv::new(&cwd);

        let waiting = snapshot(&store, &env, "f.txt", "call-1").unwrap();
        std::fs::write(cwd.join("f.txt"), "two\n").unwrap();
        let kept = snapshot(&store, &env, "f.txt", "call-2").unwrap();
        finish(&store, kept, "write").unwrap();
        assert!(waiting.temporary.is_file(), "the copy of a call still in flight is its own");
        assert!(!waiting.temporary.exists() || waiting.temporary.parent() == Some(store.directory.as_path()));
    }

    #[test]
    fn a_store_is_named_for_its_session_and_refuses_a_name_that_is_not_one() {
        let directory = tempfile::tempdir().unwrap();
        let paths = TauPaths::new(directory.path().join(".tau"), directory.path().join(".agents"));
        assert!(Store::for_session(&paths, "0b6d5c4a-1f2e-4a3b-9c8d-7e6f5a4b3c2d").is_ok());
        // Chosen ids go through the same rule the session file does, so no path can hide in one.
        assert!(Store::for_session(&paths, "../../elsewhere").is_err());
        assert!(Store::for_session(&paths, "").is_err());
    }

    #[test]
    fn sizes_and_marks_are_written_to_be_read_by_a_person() {
        assert_eq!(format_size(512), "512 bytes");
        assert_eq!(format_size(2048), "2 KB");
        assert_eq!(short(&hash(b"one")), token(b"one"));
        assert_eq!(hash(b"one"), hash(b"one"));
        assert_ne!(hash(b"one"), hash(b"two"));
        assert_eq!(target(&ToolCall::new("c", "read", arguments(json!({"path": "x"})))), None::<String>);
        assert_eq!(target(&ToolCall::new("c", "edit", arguments(json!({"path": "x"})))).as_deref(), Some("x"));
    }
}
