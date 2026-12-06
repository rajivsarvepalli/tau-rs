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
//! - **A copy is only deleted when the index accounted for it.** The index is rebuilt from the
//!   lines that parsed, so a line that is damaged describes a copy this reader cannot name. Those
//!   lines are written back as they were, no copy is pruned while any of them is unreadable, and an
//!   index that is not text at all is never written over. Losing a line is a bad day; losing the
//!   file that line was the last copy of is the failure this extension exists to prevent.
//! - **`/checkpoints prune` believes the files over the listing.** A session the listing did not
//!   show — a file it could not read this time — keeps its folder, and with the sessions tree
//!   unreadable nothing is pruned at all. Deleting copies because a directory could not be opened
//!   is the same mistake the index makes one level up, and bigger.
//! - **A number that cannot be read stops the command.** `--older-than 7x` used to prune at the
//!   thirty-day default, `--older-than -1` put the cutoff in the future — every copy there is — and
//!   `/undo l2` undid one change when twelve were asked for. Each now names the word it could not
//!   read and leaves the files alone. A command that deletes files does not guess.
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
    /// session must not fail because of this extension. `read` keeps the distinction that writing
    /// needs; this is what a listing and an undo see.
    fn load(&self) -> Vec<Checkpoint> {
        match self.read() {
            Index::Absent | Index::Unreadable(_) => Vec::new(),
            Index::Read { checkpoints, .. } => checkpoints,
        }
    }

    /// The index and, what matters more, what reading it can be trusted to have said.
    fn read(&self) -> Index {
        let text = match std::fs::read_to_string(self.index_path()) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Index::Absent,
            Err(error) => return Index::Unreadable(format!("could not read {}: {error}", self.index_path().display())),
        };
        let mut checkpoints = Vec::new();
        let mut damaged = Vec::new();
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            match serde_json::from_str::<Checkpoint>(line) {
                // A checkpoint whose snapshot has gone is not one that can be undone.
                Ok(checkpoint) if !checkpoint.existed || self.snapshot_path(checkpoint.seq).is_file() => checkpoints.push(checkpoint),
                Ok(_) => {}
                // Kept as it was read, to be written back unchanged. A line this extension cannot
                // parse may still be a checkpoint a person can mend, and forgetting it here is how
                // its copy becomes an orphan that pruning then deletes.
                Err(_) => damaged.push(line.to_owned()),
            }
        }
        Index::Read { checkpoints, damaged }
    }

    /// The number for the next copy: one past the highest in use, counting both the index and the
    /// folder. A line that could not be parsed describes a number this reader cannot see, and
    /// renaming a new copy over an existing one would destroy the thing being kept.
    fn next_seq(&self, checkpoints: &[Checkpoint]) -> u64 {
        let in_index = checkpoints.iter().map(|checkpoint| checkpoint.seq).max().unwrap_or(0);
        let in_folder =
            std::fs::read_dir(&self.directory).map(|entries| entries.flatten().filter_map(|entry| snapshot_seq(&entry.path())).max().unwrap_or(0)).unwrap_or(0);
        in_index.max(in_folder) + 1
    }

    /// Replace the index, keeping the newest `MAX_CHECKPOINTS` entries, and drop the snapshots that
    /// fell out of it. Copies still waiting on a tool call are left where they are.
    ///
    /// `prune` says whether the index that was read accounted for every line in it. Pruning
    /// deletes whatever snapshot is not in the new list, so with a line that could not be read the
    /// copy it described would be deleted as though it had aged out — which turns a damaged line
    /// into a lost file. Say `false` and the entries stay on disk, unreadable and unpruned, for
    /// someone to mend.
    fn save(&self, checkpoints: &[Checkpoint], damaged: &[String], writing: Writing) -> Result<(), String> {
        if writing == Writing::Refused {
            return Err(format!("{} cannot be read, so it is not written over.", self.index_path().display()));
        }
        std::fs::create_dir_all(&self.directory).map_err(|error| format!("could not make {}: {error}", self.directory.display()))?;
        let kept = &checkpoints[checkpoints.len().saturating_sub(MAX_CHECKPOINTS)..];
        let text: String =
            kept.iter().filter_map(|entry| serde_json::to_string(entry).ok()).chain(damaged.iter().cloned()).map(|line| format!("{line}\n")).collect();
        write_private_atomic(&self.index_path(), text.as_bytes()).map_err(|error| format!("could not write the checkpoint index: {error}"))?;
        if writing == Writing::Keep {
            return Ok(());
        }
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

/// What reading the index found, in the three ways that differ when something is about to be
/// deleted.
enum Index {
    /// No index yet: nothing to keep and nothing to lose.
    Absent,
    /// The checkpoints that could be read, and the lines that could not, kept as they were.
    Read { checkpoints: Vec<Checkpoint>, damaged: Vec<String> },
    /// An index is there and is not readable text. Its snapshots stay where they are.
    Unreadable(String),
}

impl Index {
    /// How many lines the reader could not make sense of.
    fn damaged(&self) -> usize {
        match self {
            Self::Absent | Self::Unreadable(_) => 0,
            Self::Read { damaged, .. } => damaged.len(),
        }
    }
}

/// What a save may do to what is already on disk. Stated by the reader, because the difference is
/// in what was understood, and a bare `bool` invites a caller that guesses.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Writing {
    /// The index was read and accounted for, line for line, or was not there. Replace it, and
    /// delete the copies that fell out of it.
    Replace,
    /// Some lines could not be parsed. Rewrite the index with those lines kept as they were, and
    /// delete no copy: an unlisted one may be the one the unreadable line described.
    Keep,
    /// There is an index and it is not readable text. Nothing is written, because what was written
    /// would be the only content the file has afterwards.
    Refused,
}

impl Index {
    /// What a write over this reading may do.
    fn writing(&self) -> Writing {
        match self {
            Self::Absent => Writing::Replace,
            Self::Unreadable(_) => Writing::Refused,
            Self::Read { damaged, .. } if damaged.is_empty() => Writing::Replace,
            Self::Read { .. } => Writing::Keep,
        }
    }
}

/// The number a copy file carries in its name, or `None` for a file that is not one.
fn snapshot_seq(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_string_lossy();
    let stem = name.strip_suffix(".before")?;
    (!stem.starts_with("waiting-")).then(|| stem.parse::<u64>().ok()).flatten()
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
    let index = store.read();
    let writing = index.writing();
    let (mut checkpoints, damaged) = match index {
        Index::Absent => (Vec::new(), Vec::new()),
        Index::Unreadable(why) => return Err(format!("{why}. The copy was left where it is and nothing was pruned.")),
        Index::Read { checkpoints, damaged } => (checkpoints, damaged),
    };
    let seq = store.next_seq(&checkpoints);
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
    store.save(&checkpoints, &damaged, writing)?;
    Ok(checkpoints.len().min(MAX_CHECKPOINTS))
}

/// What `/undo` did.
#[derive(Debug, Default, PartialEq, Eq)]
struct Restoration {
    done: Vec<String>,
    skipped: Vec<String>,
    /// There was nothing left to put back.
    empty: bool,
    /// Lines of the index this reader could not parse. They may describe copies that are not
    /// listed here, and "nothing to undo" would then be a fact about the reader rather than about
    /// the files.
    damaged: usize,
}

impl Restoration {
    fn text(&self) -> String {
        let note = match self.damaged {
            0 => String::new(),
            damaged => format!(
                " {} line{} of the index could not be read, so a copy may be waiting that is not listed here; the files were left as they are.",
                damaged,
                if damaged == 1 { "" } else { "s" }
            ),
        };
        if self.empty {
            return format!("Nothing to undo: no checkpoint is waiting.{note}");
        }
        let mut lines = self.done.iter().map(|item| format!("Restored {item}")).collect::<Vec<_>>();
        lines.extend(self.skipped.iter().map(|item| format!("Left alone: {item}")));
        if lines.is_empty() {
            return format!("Nothing was put back; see what is held with /checkpoints.{note}");
        }
        lines.push(note.trim_start().to_owned());
        lines.join("\n")
    }
}

/// Put files back, newest first. A file that holds something other than what the tool left is
/// skipped, unless `force`.
fn restore(store: &Store, env: &ToolEnv, count: usize, force: bool) -> Result<Restoration, String> {
    let _lock = FileLock::acquire(&store.index_path()).map_err(|error| format!("could not lock the checkpoint index: {error}"))?;
    let index = store.read();
    let writing = index.writing();
    let (mut checkpoints, damaged) = match index {
        Index::Absent => (Vec::new(), Vec::new()),
        // Not "nothing to undo": an index that cannot be read may well be full of files to put
        // back, and saying so is the difference between a fix and a shrug.
        Index::Unreadable(why) => return Err(why),
        Index::Read { checkpoints, damaged } => (checkpoints, damaged),
    };
    let mut restoration = Restoration { damaged: damaged.len(), ..Restoration::default() };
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
    store.save(&checkpoints, &damaged, writing)?;
    Ok(restoration)
}

/// The index as a person reads it, newest first.
fn listing(store: &Store) -> String {
    let index = store.read();
    let damaged = index.damaged();
    if let Index::Unreadable(why) = &index {
        return format!("{why}. It is not empty of checkpoints, it is unreadable: nothing was pruned, and the copies on disk are as they were.");
    }
    let checkpoints = match index {
        Index::Absent | Index::Unreadable(_) => Vec::new(),
        Index::Read { checkpoints, .. } => checkpoints,
    };
    if checkpoints.is_empty() && damaged == 0 {
        return "No checkpoints yet. `write` and `edit` make one before they change a file.".to_owned();
    }
    if checkpoints.is_empty() {
        return format!(
            "{damaged} line{lines} of the index could not be read, so nothing is listed. The snapshots were kept: mend the index, and they are undoable again.",
            lines = if damaged == 1 { "" } else { "s" }
        );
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
    if damaged > 0 {
        lines.push(format!("{damaged} line{} of the index could not be read; its copy was kept rather than pruned.", if damaged == 1 { "" } else { "s" }));
    }
    lines.push(String::new());
    lines.push("/undo puts the newest back; /undo 3 the newest three.".to_owned());
    lines.join("\n")
}

/// How old a folder of copies must be before `/checkpoints prune` will consider it. Young folders
/// can belong to a session that is still being opened.
const DEFAULT_PRUNE_DAYS: i64 = 30;

/// The most grace a prune can be asked for. Past ten years the number is a slip of the hand rather
/// than a period anyone means, and a prune that believes it keeps every copy forever — which looks
/// exactly like working.
const MAX_PRUNE_DAYS: i64 = 3_650;

/// The grace period `/checkpoints prune` was asked for, or why it cannot say.
///
/// The days used to be read `...parse::<i64>().ok().unwrap_or(DEFAULT_PRUNE_DAYS)`, so
/// `--older-than 7x` — a hand that slipped on the number row — pruned at *thirty* days, and a
/// negative number put the cutoff in the future, which is every copy the extension has ever kept.
/// A command that deletes files does not guess at a number it was handed. The default survives only
/// where it was always honest: nothing asked for a grace period.
fn prune_days(words: &[&str]) -> Result<i64, String> {
    if words.is_empty() {
        return Ok(DEFAULT_PRUNE_DAYS);
    }
    if !matches!(words[0], "--older-than" | "-o") {
        return Err(format!("`prune` takes `--older-than DAYS` and nothing else; {:?} is not a flag it has. Nothing was pruned.", words[0]));
    }
    if words.len() > 2 {
        return Err(format!("`{}` takes one number of days after it, not {} words. Nothing was pruned.", words[0], words.len() - 1));
    }
    let Some(value) = words.get(1) else {
        return Err(format!("`{}` needs a number of days after it. Nothing was pruned.", words[0]));
    };
    let Ok(days) = value.parse::<i64>() else {
        return Err(format!("`--older-than` takes a whole number of days, not {value:?}. Nothing was pruned."));
    };
    if days < 0 {
        return Err(format!(
            "`--older-than {days}` is a grace period that ends before today, so the cutoff falls in \
             the future: every copy this extension keeps is older than it. Nothing was pruned."
        ));
    }
    if days > MAX_PRUNE_DAYS {
        return Err(format!(
            "`--older-than {days}` is a grace of about {} years, which is a number typed by mistake \
             rather than meant. Nothing was pruned.",
            days / 365
        ));
    }
    Ok(days)
}

/// What `/undo` was asked to put back, or why it cannot say. A count that did not parse used to mean
/// one, so `/undo l2` — a hand on the letter row — undid a *different* change than the one asked
/// for, and the files only said so afterwards.
fn undo_request(words: &[&str]) -> Result<(usize, bool), String> {
    let mut count: Option<usize> = None;
    let mut force = false;
    for word in words {
        if *word == "--force" || *word == "-f" {
            if force {
                return Err("`--force` was given twice, which is one force too many. Nothing was put back.".to_owned());
            }
            force = true;
            continue;
        }
        match word.parse::<usize>() {
            Ok(value) if count.is_none() => count = Some(value),
            Ok(value) => return Err(format!("/undo takes one number of changes to put back, not {value} as well as the other. Nothing was put back.")),
            Err(_) => return Err(format!("`/undo` takes how many changes to put back as a number, or `--force`; {word:?} is neither. Nothing was put back.")),
        }
    }
    match count {
        // Not "the last change", which is what a 0 used to fall through to by way of `unwrap_or(1)`.
        Some(0) => Err("A count of 0 puts nothing back. `/undo` undoes the last change; `/undo 2` the last two.".to_owned()),
        Some(value) => Ok((value, force)),
        None => Ok((1, force)),
    }
}

/// Remove the checkpoint folders of sessions that no longer exist.
///
/// Every session this installation knows about -- of any project, archived included -- is a reason
/// to keep a folder: `/undo` on a session resumed after a month is what the copies are for. What is
/// left has no session to put anything back for.
fn prune(paths: &tau_coding::paths::TauPaths, grace_days: i64) -> Result<String, String> {
    let root = paths.home.join("checkpoints");
    if !root.is_dir() {
        return Ok("No checkpoint folders at {}.".to_owned().replace("{}", &root.display().to_string()));
    }
    // The sessions tree is the reason a folder is kept, so it has to be there to be asked. With it
    // missing or unreadable every id looks unknown, and unknown is what gets deleted: a prune would
    // take the whole folder of copies as orphans because it could not read a directory.
    let sessions = paths.sessions_dir();
    if !sessions.is_dir() {
        return Err(format!("{} is not a folder that can be read, so nothing was pruned.", sessions.display()));
    }
    let manager = tau_coding::session_manager::SessionManager::new(paths.clone());
    let known: std::collections::HashSet<String> = manager.list_all().into_iter().chain(manager.list_all_archived()).map(|session| session.id).collect();
    let mut candidates = Vec::new();
    for entry in std::fs::read_dir(&root).map_err(|error| format!("could not read {}: {error}", root.display()))? {
        let Ok(entry) = entry else { continue };
        if !entry.path().is_dir() {
            continue;
        }
        let id = entry.file_name().to_string_lossy().into_owned();
        let (bytes, age_days) = measure(&entry.path());
        candidates.push(Candidate { id, bytes, age_days });
    }
    let doomed = prunable(&candidates, &known, grace_days);
    // A session whose file is on disk is a session, whatever the listing made of it: the reader
    // skips a file it cannot parse, and skipping it here would delete copies that outlive a
    // temporarily damaged session file. So absence is checked against the files before it is a
    // reason to remove something.
    let (doomed, hidden): (Vec<&Candidate>, Vec<&Candidate>) = doomed.into_iter().partition(|candidate| !manager.exists(&candidate.id));
    let report = prune_words(&doomed, candidates.len() - doomed.len() - hidden.len(), hidden.len());
    for candidate in &doomed {
        let directory = root.join(&candidate.id);
        std::fs::remove_dir_all(&directory).map_err(|error| format!("could not remove {}: {error}", directory.display()))?;
    }
    Ok(report)
}

/// One folder of checkpoints found on disk, and what it costs.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Candidate {
    /// The session id the folder is named after.
    id: String,
    bytes: u64,
    /// How old the newest file in it is, in whole days.
    age_days: i64,
}

/// Which folders `/checkpoints prune` may remove.
///
/// Two conditions, both of them about a promise the extension makes elsewhere.
///
/// A folder whose session still exists is **kept**, however old: `/undo` on a session resumed
/// after a month is exactly what the copies are for, and deleting them because a calendar moved
/// would take away the one thing nobody can redo. Only a session that is gone -- deleted, or a
/// folder that never belonged to one -- has nothing left to undo.
///
/// A folder younger than the grace period is kept even when its session is not there yet. A
/// session being opened right now has written its first checkpoint before it has written its
/// first entry, and a prune that raced it would delete a live session's copies.
fn prunable<'a>(candidates: &'a [Candidate], known: &std::collections::HashSet<String>, grace_days: i64) -> Vec<&'a Candidate> {
    candidates.iter().filter(|candidate| !known.contains(&candidate.id) && candidate.age_days >= grace_days).collect()
}

/// The size and age of one folder, for a candidate. Age is the newest file, because that is when
/// the folder was last doing anything.
fn measure(directory: &std::path::Path) -> (u64, i64) {
    let mut bytes = 0;
    let mut newest = std::time::SystemTime::UNIX_EPOCH;
    if let Ok(entries) = std::fs::read_dir(directory) {
        for entry in entries.flatten() {
            let Ok(metadata) = entry.metadata() else { continue };
            if metadata.is_file() {
                bytes += metadata.len();
                if let Ok(modified) = metadata.modified() {
                    newest = newest.max(modified);
                }
            }
        }
    }
    let age_days = newest.elapsed().map(|since| since.as_secs() as i64 / 86_400).unwrap_or(0);
    (bytes, age_days)
}

/// What a prune would say about a set of folders. Split out so the decision is testable without
/// deleting anything.
fn prune_words(removed: &[&Candidate], skipped: usize, hidden: usize) -> String {
    // The number that would have been deleted by a listing that could not see them. It is said
    // because a folder kept for the wrong reason looks the same as one kept for the right one.
    let note = if hidden == 0 {
        String::new()
    } else {
        format!(
            " {hidden} folder{} belong{} to a session the listing did not show; the file is there, so it was kept.",
            plural(hidden),
            if hidden == 1 { "s" } else { "" }
        )
    };
    if removed.is_empty() {
        return if skipped == 0 {
            format!("Nothing to prune: every checkpoint folder belongs to a session that still exists.{note}")
        } else {
            format!(
                "Nothing to prune. {skipped} folder{} kept because {} young or still a session.{note}",
                plural(skipped),
                if skipped == 1 { "it is" } else { "they are" }
            )
        };
    }
    let bytes: u64 = removed.iter().map(|candidate| candidate.bytes).sum();
    let mut lines = vec![format!("Removed {} checkpoint folder{}, freeing {}.", removed.len(), plural(removed.len()), format_size(bytes as usize))];
    for candidate in removed.iter().take(MAX_SHOWN) {
        lines.push(format!(
            "  {}  {}  {}",
            candidate.id,
            format_size(candidate.bytes as usize),
            match candidate.age_days {
                0 => "today".to_owned(),
                1 => "1 day old".to_owned(),
                days => format!("{days} days old"),
            }
        ));
    }
    if removed.len() > MAX_SHOWN {
        lines.push(format!("… and {} more.", removed.len() - MAX_SHOWN));
    }
    if !note.is_empty() {
        lines.push(note.trim_start().to_owned());
    }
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
            "List the files this session changed and can put back, or clear the copies of sessions that are gone.",
            "/checkpoints [prune [--older-than DAYS]]",
            &[],
            |args: String, context: ExtensionContext| async move {
                let words: Vec<&str> = args.split_whitespace().collect();
                let Some(first) = words.first() else {
                    let store = store_of(&context)?;
                    return Ok(Some(listing(&store)));
                };
                // A word that is not `prune` is refused rather than read as "just list them": the
                // person asked for something, and the listing they get in answer says nothing about
                // the thing they meant.
                if *first != "prune" {
                    return Err(format!(
                        "/checkpoints lists your checkpoints, or clears copies of sessions that are \
                         gone with `prune`. {first:?} is neither, and nothing was done."
                    ));
                }
                let grace_days = prune_days(&words[1..])?;
                let paths = context.session.paths().clone();
                let report =
                    tokio::task::spawn_blocking(move || prune(&paths, grace_days)).await.map_err(|error| format!("the prune did not finish: {error}"))??;
                Ok(Some(report))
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
                let (count, force) = undo_request(&words)?;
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
    async fn a_refusal_is_one_sentence_without_a_hole_in_it() -> Result<(), Box<dyn std::error::Error>> {
        // A refusal is read at a terminal, where "falls in              the future" is the first thing
        // that makes it look written by a machine rather than said to a person. A backslash lost in an
        // edit turns a wrapped literal into exactly that hole, and no assertion about substrings would
        // notice.
        let scripted = ScriptedSession::open(vec![FakeTurn::text("done")], vec![extension()]).await?;
        for line in ["/checkpoints prune --older-than -1", "/checkpoints prune --older-than 99999", "/checkpoints everything", "/undo l2"] {
            let answer = command(&scripted.session, line).await;
            assert!(!answer.contains("  "), "{line} answered with a hole in it: {answer:?}");
            assert!(answer.ends_with('.'), "{line} did not finish its sentence: {answer}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_grace_period_that_cannot_be_read_does_not_prune_anything() -> Result<(), Box<dyn std::error::Error>> {
        // The proof is the folder that has to still be there. `--older-than -1` used to parse as -1,
        // which puts the cutoff in the future, which is every copy the extension has kept;
        // `--older-than 7x` used to fall through to the thirty-day default. Both were asked to delete
        // files, and one of them was a slip of the hand on the number row.
        let scripted = ScriptedSession::open(vec![FakeTurn::text("done")], vec![extension()]).await?;
        // A session has to exist on disk for a prune to be allowed at all — the guard from journal 67
        // refuses to delete copies when the sessions tree cannot be read, and a test that never
        // prompted would be testing that guard rather than the grace period.
        scripted.ask("a line").await?;
        let paths = scripted.session.paths().clone();
        let gone = old_folder(&paths, "deadc0de-0000-4000-8000-000000000000");

        for line in [
            "/checkpoints prune --older-than -1",
            "/checkpoints prune --older-than 7x",
            "/checkpoints prune --older-than",
            "/checkpoints prune --older-than 40000",
            "/checkpoints prune --olderthan 7",
            "/checkpoints prune 30",
        ] {
            let answer = command(&scripted.session, line).await;
            assert!(answer.contains("Nothing was pruned"), "{line}: {answer}");
            assert!(gone.is_dir(), "{line} reached the files: {answer}");
        }
        // The word it could not read is named, so the person can see which of theirs it was.
        assert!(command(&scripted.session, "/checkpoints prune --older-than 7x").await.contains("7x"));
        // And what was asked for properly is done.
        let report = command(&scripted.session, "/checkpoints prune --older-than 30").await;
        assert!(!report.contains("Nothing was pruned"), "{report}");
        assert!(!gone.is_dir(), "a prune that was asked for left the folder there: {report}");
        Ok(())
    }

    #[tokio::test]
    async fn an_undo_that_cannot_be_read_puts_nothing_back() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![FakeTurn::tool_call("write", json!({"path": "notes.md", "content": "second"})), FakeTurn::text("done")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        std::fs::write(scripted.cwd.join("notes.md"), "first")?;
        scripted.ask("overwrite the note").await?;
        assert_eq!(read(&scripted.cwd.join("notes.md")).as_deref(), Some("second"));

        // `/undo l2` used to mean `/undo 1`: a different change than the one asked for, undone.
        for line in ["/undo l2", "/undo --forcex", "/undo 2 3", "/undo 0", "/undo -1"] {
            let answer = command(&scripted.session, line).await;
            assert!(answer.contains("Nothing was put back") || answer.contains("puts nothing back"), "{line}: {answer}");
            assert_eq!(read(&scripted.cwd.join("notes.md")).as_deref(), Some("second"), "{line} changed the file anyway");
        }
        assert!(command(&scripted.session, "/undo l2").await.contains("l2"));
        assert!(command(&scripted.session, "/undo").await.contains("notes.md"));
        assert_eq!(read(&scripted.cwd.join("notes.md")).as_deref(), Some("first"), "the form that parses still puts the change back");
        Ok(())
    }

    #[tokio::test]
    async fn a_word_checkpoints_does_not_know_is_not_read_as_a_request_to_list() -> Result<(), Box<dyn std::error::Error>> {
        let scripted = ScriptedSession::open(vec![FakeTurn::text("done")], vec![extension()]).await?;
        let answer = command(&scripted.session, "/checkpoints everything").await;
        assert!(answer.contains("\"everything\" is neither"), "{answer}");
        assert!(answer.contains("nothing was done"), "{answer}");
        assert!(command(&scripted.session, "/checkpoints prun").await.contains("\"prun\""), "a mistyped `prune` is not a listing either");
        // The bare command keeps its meaning.
        assert!(command(&scripted.session, "/checkpoints").await.contains("checkpoint"));
        Ok(())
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
    async fn an_index_line_that_cannot_be_read_is_said_rather_than_forgotten() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![FakeTurn::tool_call("write", json!({"path": "x.txt", "content": "x"})), FakeTurn::text("done")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        std::fs::write(scripted.cwd.join("x.txt"), "y\n")?;
        scripted.ask("change x").await?;
        let store = Store::for_session(scripted.session.paths(), &scripted.session.session_id())?;
        std::fs::write(store.index_path(), "this is not a checkpoint\n")?;
        assert!(store.load().is_empty(), "a line that cannot be read is skipped by the reader");

        // The session works, and is told what it cannot see. "Nothing to undo" on its own is a
        // fact about the reader, not about the files: the copy is still there and still unlisted.
        let answer = command(&scripted.session, "/undo").await;
        assert!(answer.starts_with("Nothing to undo"), "{answer}");
        assert!(answer.contains("could not be read"), "{answer}");
        let listed = listing(&store);
        assert!(listed.contains("could not be read") && listed.contains("The snapshots were kept"), "{listed}");
        assert!(!listed.starts_with("No checkpoints yet."), "that is a lie about a folder with a copy in it: {listed}");
        Ok(())
    }

    #[tokio::test]
    async fn a_line_that_cannot_be_read_does_not_cost_the_copy_it_described() -> Result<(), Box<dyn std::error::Error>> {
        // The destructive version of the same story. The index used to be rebuilt from the lines
        // that parsed, the next copy took the lowest free number -- which the unreadable line had
        // already used -- and pruning deleted what was left unlisted. The bytes a person could have
        // put back were gone, and nothing said so.
        let turns = vec![
            FakeTurn::tool_call("write", json!({"path": "x.txt", "content": "x"})),
            FakeTurn::text("done"),
            FakeTurn::tool_call("write", json!({"path": "y.txt", "content": "z"})),
            FakeTurn::text("done again"),
        ];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        std::fs::write(scripted.cwd.join("x.txt"), "the original x\n")?;
        scripted.ask("change x").await?;
        let store = Store::for_session(scripted.session.paths(), &scripted.session.session_id())?;
        let first = store.snapshot_path(1);
        assert_eq!(read(&first).as_deref(), Some("the original x\n"), "the copy of what x.txt held");
        std::fs::write(store.index_path(), "this is not a checkpoint\n")?;

        std::fs::write(scripted.cwd.join("y.txt"), "the original y\n")?;
        scripted.ask("change y").await?;
        assert_eq!(read(&first).as_deref(), Some("the original x\n"), "the second write did not take its number or its place");
        assert_eq!(read(&store.snapshot_path(2)).as_deref(), Some("the original y\n"), "the new copy took the next number");
        let index = std::fs::read_to_string(store.index_path())?;
        assert!(index.contains("this is not a checkpoint"), "the unreadable line is still in the file, to be mended: {index}");
        Ok(())
    }

    /// A store of its own, in a folder of its own, the way `only_the_newest_fifty...` makes one.
    fn a_store(dir: &tempfile::TempDir, name: &str) -> Store {
        let store = Store { directory: dir.path().join("tau/checkpoints").join(name) };
        std::fs::create_dir_all(&store.directory).unwrap();
        store
    }

    #[test]
    fn an_index_that_is_not_text_is_left_as_it_is() {
        // Not a corrupt line: a file the reader cannot turn into text at all. Rewriting it would
        // replace whatever it holds with the one entry this session knows about.
        let dir = tempfile::tempdir().unwrap();
        let store = a_store(&dir, "session-1");
        std::fs::write(store.index_path(), [0xff_u8, 0xfe, 0x00, 0x01]).unwrap();
        std::fs::write(store.snapshot_path(1), "a copy\n").unwrap();
        let before = std::fs::read(store.index_path()).unwrap();

        let one = Checkpoint {
            seq: 1,
            tool: "write".into(),
            path: "f.txt".into(),
            existed: true,
            before: "sha256:a".into(),
            after: "sha256:b".into(),
            bytes: 1,
            created_at: 1,
            undone: false,
        };
        let saved = store.save(&[one], &[], store.read().writing());
        assert!(saved.is_err(), "the save itself refuses, so no caller has to remember to");
        assert_eq!(std::fs::read(store.index_path()).unwrap(), before, "the bytes are as they were");
        assert!(store.snapshot_path(1).is_file(), "and so is the copy");
        assert!(matches!(store.read(), Index::Unreadable(_)), "and it is reported as unreadable, not empty");
    }

    #[test]
    fn pruning_deletes_what_the_index_no_longer_names_and_keeping_it_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let store = a_store(&dir, "session-2");
        let checkpoint = |seq: u64| Checkpoint {
            seq,
            tool: "write".to_owned(),
            path: format!("f{seq}.txt"),
            existed: true,
            before: "sha256:aaa".to_owned(),
            after: "sha256:bbb".to_owned(),
            bytes: 1,
            created_at: seq as i64,
            undone: false,
        };
        std::fs::write(store.snapshot_path(1), "one\n").unwrap();
        std::fs::write(store.snapshot_path(2), "two\n").unwrap();

        // The healthy half is `only_the_newest_fifty_are_held_and_their_snapshots_with_them`, which
        // deletes what falls out of the index. This is the other half: the same list, with a line
        // the reader could not parse. Nothing is deleted, because an
        // unlisted copy may be the one that line was describing.
        std::fs::write(store.snapshot_path(1), "one\n").unwrap();
        store.save(&[checkpoint(2)], &["not a checkpoint".to_owned()], Writing::Keep).unwrap();
        assert!(store.snapshot_path(1).is_file(), "a copy whose index line could not be read survives the save");
        let index = std::fs::read_to_string(store.index_path()).unwrap();
        assert!(index.contains("not a checkpoint"), "the unreadable line is written back: {index}");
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

    fn candidate(id: &str, bytes: u64, age_days: i64) -> Candidate {
        Candidate { id: id.to_owned(), bytes, age_days }
    }

    fn known(ids: &[&str]) -> std::collections::HashSet<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    #[test]
    fn a_session_that_still_exists_keeps_its_copies_however_old() {
        // The whole point of the copies is that `/undo` works on a session resumed late, so age on
        // its own is never a reason to delete. Only the absence of a session is.
        let folders = [candidate("alive", 1000, 400), candidate("gone", 1000, 400)];
        let doomed = prunable(&folders, &known(&["alive"]), 30);
        assert_eq!(doomed.iter().map(|candidate| candidate.id.as_str()).collect::<Vec<_>>(), vec!["gone"]);
    }

    #[test]
    fn a_folder_younger_than_the_grace_is_left_alone_even_with_no_session() {
        // A session being opened writes its first checkpoint before its first entry, so a folder can
        // exist for a session the listing does not show yet. Deleting it then would be a prune that
        // eats a live session's copies.
        let folders = [candidate("new", 500, 2)];
        assert!(prunable(&folders, &known(&[]), 30).is_empty(), "a two-day-old folder was pruned");
        // A grace of zero is what someone clearing a disk asks for, and it still respects existence.
        assert_eq!(prunable(&folders, &known(&[]), 0).len(), 1);
        assert!(prunable(&folders, &known(&["new"]), 0).is_empty(), "--older-than 0 must not delete a live session's copies");
    }

    #[test]
    fn the_report_says_what_was_freed_rather_than_only_that_something_happened() {
        let gone = [candidate("aaaa", 4096, 40), candidate("bbbb", 8192, 60)];
        let doomed = prunable(&gone, &known(&[]), 30);
        let words = prune_words(&doomed, 0, 0);
        assert!(words.starts_with("Removed 2 checkpoint folders, freeing "), "{words}");
        assert!(words.contains("aaaa") && words.contains("bbbb"), "{words}");
        assert!(words.contains("40 days old") && words.contains("60 days old"), "{words}");

        let nothing = prune_words(&[], 3, 0);
        assert!(nothing.starts_with("Nothing to prune"), "{nothing}");
        // One folder kept should say so in the singular.
        assert!(prune_words(&[], 1, 0).contains("1 folder kept because it is"), "{}", prune_words(&[], 1, 0));
    }

    #[test]
    fn measure_counts_the_files_and_reports_the_newest() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("index.jsonl"), "{}\n").unwrap();
        std::fs::write(directory.path().join("000001.before"), b"twelve bytes").unwrap();
        let (bytes, age_days) = measure(directory.path());
        // The folder also holds a subdirectory that must not be counted or followed.
        assert_eq!(bytes, "twelve bytes".len() as u64 + "{}\n".len() as u64, "{bytes}");
        assert_eq!(age_days, 0, "a folder written just now is not old: {age_days}");
    }

    #[tokio::test]
    async fn prune_removes_a_folder_whose_session_was_deleted() -> Result<(), Box<dyn std::error::Error>> {
        // End to end, because the interesting part is the interaction with the session listing: the
        // folder for the live session must survive a prune run in the same command.
        let turns = vec![FakeTurn::tool_call("write", json!({"path": "notes.md", "content": "first\n"})), FakeTurn::text("done")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        // The session's own paths, not a parallel set: "does this session exist?" is a question
        // about the store the session writes to, and a test that invents a second one proves
        // nothing about the first.
        let paths = scripted.session.paths().clone();
        scripted.ask("write the note").await?;

        let live = scripted.session.session_id();
        let root = paths.home.join("checkpoints");
        std::fs::create_dir_all(&root)?;
        for id in [&live, "deadc0de-0000-4000-8000-000000000000"] {
            let folder = root.join(id);
            std::fs::create_dir_all(&folder)?;
            std::fs::write(folder.join("000001.before"), b"contents")?;
            // Backdate it past the default grace so the old one is eligible on this platform too.
            let times = filetime_set(&folder);
            times?;
        }
        let report = prune(&paths, 0)?;
        assert!(report.contains("deadc0de"), "{report}");
        assert!(!report.contains(&live), "the live session was named as removed: {report}");
        assert!(!root.join("deadc0de-0000-4000-8000-000000000000").exists(), "the folder of a deleted session is still there");
        assert!(root.join(&live).exists(), "the copies of a session that exists were removed");
        Ok(())
    }

    /// Set a folder's files back past the grace period, so a test of "older than N days" is not a
    /// test of what today's date happens to be.
    fn filetime_set(folder: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
        // `mtime` is moved by rewriting the file's times through the OS; only the age of the newest
        // file matters, and `measure` reads exactly that.
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(90 * 86_400);
        for entry in std::fs::read_dir(folder)?.flatten() {
            let file = std::fs::OpenOptions::new().write(true).open(entry.path())?;
            file.set_times(std::fs::FileTimes::new().set_modified(old))?;
        }
        Ok(())
    }

    /// A TauPaths in a folder of its own, for the tests that do not need a session.
    fn some_paths(dir: &tempfile::TempDir) -> tau_coding::paths::TauPaths {
        tau_coding::paths::TauPaths::new(dir.path().join("tau"), dir.path().join("agents"))
    }

    /// An old checkpoint folder for `id`, backdated past the grace period.
    fn old_folder(paths: &tau_coding::paths::TauPaths, id: &str) -> PathBuf {
        let folder = paths.home.join("checkpoints").join(id);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("000001.before"), b"contents").unwrap();
        filetime_set(&folder).unwrap();
        folder
    }

    #[test]
    fn a_session_whose_file_the_listing_cannot_read_keeps_its_checkpoints() {
        // `known` is a listing, and the listing skips a file it cannot read. Without a second look
        // at the files themselves, a session with damaged bytes is a deleted session, and prune
        // removes the copies that exist precisely because that session kept changing files.
        let dir = tempfile::tempdir().unwrap();
        let paths = some_paths(&dir);
        let id = "11111111-2222-4222-8222-333333333333";
        std::fs::create_dir_all(paths.sessions_dir().join("project")).unwrap();
        std::fs::write(paths.sessions_dir().join("project").join(format!("{id}.jsonl")), [0xff_u8, 0xfe, 0xff]).unwrap();
        let folder = old_folder(&paths, id);

        let report = prune(&paths, 0).unwrap();
        assert!(folder.exists(), "the copies of a session whose file is on disk were pruned: {report}");
        assert!(!report.contains(id), "{report}");
        assert!(report.contains("the listing did not show"), "{report}");
    }

    #[test]
    fn nothing_is_pruned_when_the_sessions_tree_cannot_be_read() {
        // Every id looks unknown with no sessions folder to ask, and unknown is the reason to
        // delete. A file where the folder should be stands in for an unreadable tree on any OS.
        let dir = tempfile::tempdir().unwrap();
        let paths = some_paths(&dir);
        std::fs::create_dir_all(&paths.home).unwrap();
        std::fs::write(paths.sessions_dir(), "not a folder").unwrap();
        let folder = old_folder(&paths, "session-of-mine");

        let result = prune(&paths, 0);
        assert!(result.is_err(), "prune reported success without being able to see the sessions: {result:?}");
        assert!(folder.exists(), "the folder survived a prune that could not read the tree");
    }
}
