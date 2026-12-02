//! Where session entries live: an append-only JSONL file, or memory.
//!
//! The file format is one JSON object per line: a header line, then entries. The storage only
//! ever appends. A crash can therefore damage at most the last line, and a damaged line is
//! skipped and reported on the next read instead of making the session unreadable.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::Value;
use tau_ai::BoxFuture;

use crate::message::AgentMessage;
use crate::session::entry::{EntryKind, SessionEntry, SessionHeader};
use crate::session::legacy;

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("session storage {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("session entry could not be written as JSON: {0}")]
    Encode(String),
    #[error("{0}")]
    Other(String),
}

/// A line of a session file that could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedLine {
    /// Line number, counting from 1.
    pub line: usize,
    pub reason: String,
}

/// Everything read from a session.
#[derive(Debug, Clone, Default)]
pub struct SessionRead {
    pub header: Option<SessionHeader>,
    pub entries: Vec<SessionEntry>,
    /// Lines that were damaged or unknown. The session is usable without them.
    pub skipped: Vec<SkippedLine>,
}

/// Append-only storage for one session.
///
/// A session is written by adding entries and read by reading them all. There is no call
/// that changes or removes one. An implementation of your own, a database table for example,
/// has to keep four rules, and [`check_storage`] tests them:
///
/// - `read` returns every entry that was appended, in the order it was appended, exactly as
///   it was given;
/// - the entries of one `append` are stored together and in their order, or the call fails
///   and says so. A caller that gets an error gives the same entries again later. A storage
///   that had kept some of them then holds those twice, which is allowed: the session keeps
///   the first of each, so nothing has to be taken back;
/// - a later `append` never changes or removes what is stored, and an `append` of no
///   entries stores nothing, whether it succeeds or not;
/// - the header, when the storage has one, is the same at every read.
///
/// `append` and `read` must not call back into the session they store for (naming it,
/// sending it a message, or appending to it again): the session holds a lock across the
/// call, which such a call would wait for too, and wait for ever.
pub trait SessionStorage: Send + Sync {
    /// Append entries, in order, as one write.
    fn append<'a>(&'a self, entries: &'a [SessionEntry]) -> BoxFuture<'a, Result<(), SessionError>>;

    /// Read the header and every entry in storage order.
    fn read(&self) -> BoxFuture<'_, Result<SessionRead, SessionError>>;

    /// The file behind this storage, if there is one.
    fn path(&self) -> Option<&Path> {
        None
    }
}

/// Test a storage against the rules of [`SessionStorage`]. Give it a storage that holds no
/// entries yet; it writes a few. The error says which rule was broken.
///
/// ```
/// # use tau_agent::session::{InMemorySessionStorage, check_storage};
/// # tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(async {
/// check_storage(&InMemorySessionStorage::default()).await.unwrap();
/// # });
/// ```
pub async fn check_storage(storage: &dyn SessionStorage) -> Result<(), String> {
    let read = |what: &'static str| async move { storage.read().await.map_err(|error| format!("read failed {what}: {error}")) };
    let start = read("on a storage with nothing in it").await?;
    if !start.entries.is_empty() {
        return Err(format!("the storage must hold no entries to begin with; it has {}", start.entries.len()));
    }
    // One entry of each shape that matters to a store: text, nested data, nothing optional
    // set, and something a store might be tempted to trim or reorder.
    let entry = |id: &str, parent: Option<&str>, timestamp: i64, kind: EntryKind| SessionEntry {
        id: id.to_owned(),
        parent_id: parent.map(str::to_owned),
        timestamp,
        kind,
    };
    let written = [
        entry("check-1", None, 1_700_000_000_001, EntryKind::Message { message: Arc::new(AgentMessage::user("  first line\nsecond line \u{1f642} ")) }),
        entry("check-2", Some("check-1"), 1_700_000_000_002, EntryKind::ModelChange { provider: Some("p".to_owned()), model: "m".to_owned() }),
        entry(
            "check-3",
            Some("check-2"),
            1_700_000_000_003,
            EntryKind::Custom { custom_type: "t".to_owned(), data: serde_json::json!({"z": [1, 2.5, null], "a": {"deep": true}}) },
        ),
        entry("check-4", Some("check-1"), 1_700_000_000_000, EntryKind::Label { target_id: "check-1".to_owned(), label: None }),
    ];
    let expect = |what: &'static str, read: &SessionRead, count: usize| -> Result<(), String> {
        if read.entries == written[..count] {
            return Ok(());
        }
        let ids: Vec<&str> = read.entries.iter().map(|entry| entry.id.as_str()).collect();
        Err(format!("{what}: {count} entries were appended; read gave back {} ({ids:?}), or gave one back changed", read.entries.len()))
    };
    let append = |entries: &'static str, range: std::ops::Range<usize>| {
        let batch = &written[range];
        async move { storage.append(batch).await.map_err(|error| format!("append of {entries} failed: {error}")) }
    };

    // An append of no entries may be refused. What it must not do is store something.
    let _ = storage.append(&written[..0]).await;
    expect("after an append of no entries", &read("after an append of no entries").await?, 0)?;
    append("one entry", 0..1).await?;
    expect("after the first append", &read("after the first append").await?, 1)?;
    append("three entries at once", 1..4).await?;
    let after = read("after the second append").await?;
    expect("after an append of three entries (they are stored together, in order, behind what was there)", &after, 4)?;
    let _ = storage.append(&written[..0]).await;
    let again = read("a second time").await?;
    expect("at a second read (what is stored does not change)", &again, 4)?;
    if start.header != after.header || after.header != again.header {
        return Err("the header was not the same at every read".to_owned());
    }
    Ok(())
}

/// One entry as a JSON line, newline included.
pub fn entry_to_line(entry: &SessionEntry) -> Result<String, SessionError> {
    let mut line = serde_json::to_string(entry).map_err(|error| SessionError::Encode(error.to_string()))?;
    line.push('\n');
    Ok(line)
}

/// Parse the text of a session file. Blank lines are ignored; lines that cannot be used are
/// reported: damaged ones, unknown ones, and an entry that is in the file a second time.
///
/// Entries of the oldest files of the Python version are brought to their current shape on the
/// way, the way that version does it itself.
pub fn parse_session(text: &str) -> SessionRead {
    let mut read = SessionRead::default();
    let mut decoded: Vec<(usize, Value)> = Vec::new();
    for (index, line) in text.split('\n').enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(value) => decoded.push((index + 1, value)),
            Err(error) => read.skipped.push(SkippedLine { line: index + 1, reason: format!("not valid JSON: {error}") }),
        }
    }
    let is_header = |value: &Value| value.get("type").and_then(Value::as_str) == Some("session");
    let label_target = match decoded.iter().any(|(_, value)| legacy::is_targetless_label(value)) {
        true => legacy::label_target(decoded.iter().map(|(_, value)| value).filter(|value| !is_header(value))),
        false => None,
    };
    let mut ids = HashSet::new();
    for (number, mut value) in decoded {
        if is_header(&value) {
            match serde_json::from_value::<SessionHeader>(value) {
                Ok(header) if read.header.is_none() => read.header = Some(header),
                Ok(_) => read.skipped.push(SkippedLine { line: number, reason: "second session header".into() }),
                Err(error) => read.skipped.push(SkippedLine { line: number, reason: format!("invalid session header: {error}") }),
            }
            continue;
        }
        legacy::migrate_entry(&mut value, label_target.as_deref());
        match serde_json::from_value::<SessionEntry>(value) {
            // A write that failed half way and was made again can leave an entry in the file
            // twice. The first one stands; a tree cannot have two entries with one id.
            Ok(entry) if ids.insert(entry.id.clone()) => read.entries.push(entry),
            Ok(_) => read.skipped.push(SkippedLine { line: number, reason: "repeats an earlier entry".into() }),
            Err(error) => read.skipped.push(SkippedLine { line: number, reason: format!("invalid session entry: {error}") }),
        }
    }
    read.skipped.sort_by_key(|skipped| skipped.line);
    read
}

fn io_error(path: &Path, source: std::io::Error) -> SessionError {
    SessionError::Io { path: path.display().to_string(), source }
}

fn open_private(options: &mut OpenOptions, path: &Path) -> std::io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// A session in a JSONL file, safe to use from several processes.
///
/// Writers take an exclusive lock on a sibling lock file and readers a shared one. Each append
/// is a single write followed by a sync. Files are created readable by their owner only.
#[derive(Debug, Clone)]
pub struct JsonlSessionStorage {
    path: PathBuf,
    lock_path: PathBuf,
    /// Written as the first line when the file is created.
    header: Option<SessionHeader>,
    /// Whether this storage has found the file there, or put it there. From then on, a file
    /// that is gone was moved or deleted by someone else. It is not made again (what is
    /// written next would be a second file with the end of the session and not its start),
    /// nor is its folder or the lock file beside it, and it is not read as a session with
    /// nothing in it.
    seen: Arc<AtomicBool>,
}

/// What is said of a session file that was there and is not.
fn gone() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::NotFound, "the session file is no longer there: it was moved or deleted while the session was open")
}

impl JsonlSessionStorage {
    /// Storage at `path`. The file is created on the first append; `header`, if given, becomes
    /// its first line.
    pub fn new(path: impl Into<PathBuf>, header: Option<SessionHeader>) -> Self {
        let path: PathBuf = path.into();
        let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        let lock_path = path.with_file_name(format!(".{name}.lock"));
        Self { path, lock_path, header, seen: Arc::new(AtomicBool::new(false)) }
    }

    /// The lock file beside the session file. The folder is made only when `make_folder` says
    /// so: a storage that has seen its file does not make it again after it was moved away
    /// with its folder, for that would leave a folder and a lock file with no session in them.
    ///
    /// The handle is opened for reading and writing, not for appending, whatever it is used for.
    /// On Windows the access a lock needs is the access the handle was opened with: an exclusive
    /// lock wants write, a shared lock wants read, and a handle with neither cannot be locked at
    /// all (`LockFileEx` answers `ERROR_ACCESS_DENIED`). Nothing is ever written to a lock file.
    fn lock_file(&self, make_folder: bool) -> std::io::Result<File> {
        if make_folder && let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        open_private(OpenOptions::new().create(true).read(true).write(true), &self.lock_path)
    }

    /// Take the write lock of this session's file, for as long as the returned file is kept.
    /// Whoever puts a session file into its place holds it meanwhile, so that the write of a
    /// session that is open does not land in a file that is about to be replaced.
    pub fn hold(&self) -> std::io::Result<File> {
        let lock = self.lock_file(true)?;
        lock.lock()?;
        Ok(lock)
    }

    fn append_blocking(&self, lines: &str) -> std::io::Result<()> {
        let seen = self.seen.load(Ordering::SeqCst);
        // A file that was there and is not: nothing is made, not even the lock file.
        if seen && !self.path.try_exists()? {
            return Err(gone());
        }
        let lock = match self.lock_file(!seen) {
            Err(error) if seen && error.kind() == std::io::ErrorKind::NotFound => return Err(gone()),
            lock => lock?,
        };
        lock.lock()?;
        // Where the file was seen, opening it is the one step that finds it there or not, and
        // it makes nothing: a file that is moved after the check above is not made again by
        // this write.
        // `write` is asked for beside `append` because the rollback below truncates the file
        // back to where it was, and on Windows that needs a handle with write access. Writes
        // still go to the end: that is what `append` is.
        let mut file = match open_private(OpenOptions::new().create(!seen).append(true).read(true).write(true), &self.path) {
            Err(error) if seen && error.kind() == std::io::ErrorKind::NotFound => return Err(gone()),
            file => file?,
        };
        let length = file.metadata()?.len();
        let mut buffer = String::new();
        if length == 0 {
            if let Some(header) = &self.header {
                buffer.push_str(&serde_json::to_string(header).map_err(std::io::Error::other)?);
                buffer.push('\n');
            }
        } else {
            // A crash can leave a last line without its newline. Close that line first so the
            // new entries keep their own lines.
            let mut last = [0u8; 1];
            file.seek(SeekFrom::End(-1))?;
            file.read_exact(&mut last)?;
            if last[0] != b'\n' {
                buffer.push('\n');
            }
        }
        buffer.push_str(lines);
        let written = file.write_all(buffer.as_bytes()).and_then(|()| file.sync_data());
        match written {
            Ok(()) => self.seen.store(true, Ordering::SeqCst),
            // The caller keeps these entries and writes them again later. Take back what did
            // reach the file, so that they are not in it twice then.
            Err(_) => {
                let _ = file.set_len(length);
            }
        }
        // The lock goes with the file handle; failing to release it early loses nothing.
        let _ = lock.unlock();
        written
    }

    fn reserve_blocking(&self) -> std::io::Result<()> {
        let lock = self.lock_file(true)?;
        lock.lock()?;
        let mut file = open_private(OpenOptions::new().create_new(true).append(true), &self.path)?;
        let written = (|| {
            if let Some(header) = &self.header {
                let mut line = serde_json::to_string(header).map_err(std::io::Error::other)?;
                line.push('\n');
                file.write_all(line.as_bytes())?;
            }
            file.sync_data()
        })();
        match written {
            Ok(()) => self.seen.store(true, Ordering::SeqCst),
            // A reservation that failed must not use up the id: the file was made here, a
            // moment ago, and nothing else is in it.
            Err(_) => {
                drop(file);
                let _ = std::fs::remove_file(&self.path);
            }
        }
        let _ = lock.unlock();
        written
    }

    /// Create the file now, with its header as its only line. Fails if the file exists.
    ///
    /// A session file normally appears with its first entry. A caller that chose the
    /// session's id reserves it this way instead, so that two processes that chose the same
    /// id cannot both get it.
    pub async fn reserve(&self) -> Result<(), SessionError> {
        let storage = self.clone();
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || storage.reserve_blocking())
            .await
            .map_err(|error| SessionError::Other(format!("session write task failed: {error}")))?
            .map_err(|error| io_error(&path, error))
    }

    fn read_blocking(&self) -> std::io::Result<SessionRead> {
        if !self.path.exists() {
            // A file that was there and is not was moved or deleted. What reads it must not be
            // told that the session has nothing in it.
            if self.seen.load(Ordering::SeqCst) {
                return Err(gone());
            }
            return Ok(SessionRead { header: self.header.clone(), ..SessionRead::default() });
        }
        let lock = self.lock_file(false)?;
        lock.lock_shared()?;
        let mut bytes = Vec::new();
        File::open(&self.path)?.read_to_end(&mut bytes)?;
        lock.unlock()?;
        self.seen.store(true, Ordering::SeqCst);
        let mut read = parse_session(&String::from_utf8_lossy(&bytes));
        // A file of no bytes gets the header with its first entry, as a file that is not there
        // yet does. So that is its header already: it is the same at every read. A file with a
        // line break in it is not empty to an append, which writes no header into it: it has
        // none, at every read.
        if bytes.is_empty() {
            read.header = self.header.clone();
        }
        Ok(read)
    }
}

impl SessionStorage for JsonlSessionStorage {
    fn append<'a>(&'a self, entries: &'a [SessionEntry]) -> BoxFuture<'a, Result<(), SessionError>> {
        Box::pin(async move {
            if entries.is_empty() {
                return Ok(());
            }
            let mut lines = String::new();
            for entry in entries {
                lines.push_str(&entry_to_line(entry)?);
            }
            let storage = self.clone();
            let path = self.path.clone();
            // File locks and syncs block; keep them off the async workers.
            tokio::task::spawn_blocking(move || storage.append_blocking(&lines))
                .await
                .map_err(|error| SessionError::Other(format!("session write task failed: {error}")))?
                .map_err(|error| io_error(&path, error))
        })
    }

    fn read(&self) -> BoxFuture<'_, Result<SessionRead, SessionError>> {
        Box::pin(async move {
            let storage = self.clone();
            let path = self.path.clone();
            tokio::task::spawn_blocking(move || storage.read_blocking())
                .await
                .map_err(|error| SessionError::Other(format!("session read task failed: {error}")))?
                .map_err(|error| io_error(&path, error))
        })
    }

    fn path(&self) -> Option<&Path> {
        Some(&self.path)
    }
}

/// A session kept in memory, for tests and embedded use.
#[derive(Debug, Clone, Default)]
pub struct InMemorySessionStorage {
    header: Option<SessionHeader>,
    entries: Arc<Mutex<Vec<SessionEntry>>>,
}

impl InMemorySessionStorage {
    pub fn new(header: Option<SessionHeader>, entries: Vec<SessionEntry>) -> Self {
        Self { header, entries: Arc::new(Mutex::new(entries)) }
    }

    fn lock(&self) -> MutexGuard<'_, Vec<SessionEntry>> {
        self.entries.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The stored entries.
    pub fn entries(&self) -> Vec<SessionEntry> {
        self.lock().clone()
    }
}

impl SessionStorage for InMemorySessionStorage {
    fn append<'a>(&'a self, entries: &'a [SessionEntry]) -> BoxFuture<'a, Result<(), SessionError>> {
        Box::pin(async move {
            self.lock().extend(entries.iter().cloned());
            Ok(())
        })
    }

    fn read(&self) -> BoxFuture<'_, Result<SessionRead, SessionError>> {
        Box::pin(async move { Ok(SessionRead { header: self.header.clone(), entries: self.entries(), skipped: Vec::new() }) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::AgentMessage;
    use crate::session::entry::EntryKind;

    fn message(id: &str, parent: Option<&str>, text: &str) -> SessionEntry {
        SessionEntry {
            id: id.into(),
            parent_id: parent.map(str::to_owned),
            timestamp: 1,
            kind: EntryKind::Message { message: Arc::new(AgentMessage::user(text)) },
        }
    }

    #[tokio::test]
    async fn both_storages_keep_the_rules_and_a_storage_that_breaks_one_is_told_which() {
        let directory = tempfile::tempdir().unwrap();
        let header = SessionHeader { version: 2, id: "s1".into(), created_at: 9, cwd: None, parent_session: None };
        check_storage(&JsonlSessionStorage::new(directory.path().join("with-header.jsonl"), Some(header.clone()))).await.unwrap();
        check_storage(&JsonlSessionStorage::new(directory.path().join("without.jsonl"), None)).await.unwrap();
        check_storage(&InMemorySessionStorage::default()).await.unwrap();
        check_storage(&InMemorySessionStorage::new(Some(header), Vec::new())).await.unwrap();

        // Storages that each break one rule.
        struct Broken(InMemorySessionStorage, &'static str);
        impl SessionStorage for Broken {
            fn append<'a>(&'a self, entries: &'a [SessionEntry]) -> BoxFuture<'a, Result<(), SessionError>> {
                Box::pin(async move {
                    match self.1 {
                        "keeps one entry of each append" => self.0.append(&entries[..entries.len().min(1)]).await,
                        "stores newest first" => {
                            self.0.lock().splice(0..0, entries.iter().cloned());
                            Ok(())
                        }
                        _ => self.0.append(entries).await,
                    }
                })
            }

            fn read(&self) -> BoxFuture<'_, Result<SessionRead, SessionError>> {
                Box::pin(async move {
                    let mut read = self.0.read().await?;
                    if self.1 == "trims text" {
                        for entry in &mut read.entries {
                            if let EntryKind::Message { message } = &entry.kind {
                                entry.kind = EntryKind::Message { message: Arc::new(AgentMessage::user(message.text().trim())) };
                            }
                        }
                    }
                    Ok(read)
                })
            }
        }
        for (fault, said) in [
            ("keeps one entry of each append", "after an append of three entries"),
            ("stores newest first", "after an append of three entries"),
            ("trims text", "after the first append"),
        ] {
            let error = check_storage(&Broken(InMemorySessionStorage::default(), fault)).await.unwrap_err();
            assert!(error.starts_with(said), "{fault}: {error}");
        }
        let used = InMemorySessionStorage::new(None, vec![message("a", None, "one")]);
        assert!(check_storage(&used).await.unwrap_err().starts_with("the storage must hold no entries to begin with"));

        // What no rule asks for is not asked for: a storage may refuse an append of nothing.
        struct RefusesNothing(InMemorySessionStorage);
        impl SessionStorage for RefusesNothing {
            fn append<'a>(&'a self, entries: &'a [SessionEntry]) -> BoxFuture<'a, Result<(), SessionError>> {
                Box::pin(async move {
                    match entries.is_empty() {
                        true => Err(SessionError::Other("nothing to store".to_owned())),
                        false => self.0.append(entries).await,
                    }
                })
            }

            fn read(&self) -> BoxFuture<'_, Result<SessionRead, SessionError>> {
                self.0.read()
            }
        }
        check_storage(&RefusesNothing(InMemorySessionStorage::default())).await.unwrap();
    }

    /// A lock does not live in the lock file's bytes; it lives in the access the handle carries.
    /// On Windows that access is what `LockFileEx` checks, so a handle opened only to append
    /// cannot be locked at all -- which is every lock Tau takes, and every session write.
    #[tokio::test]
    async fn a_lock_file_takes_both_an_exclusive_and_a_shared_lock() {
        let directory = tempfile::tempdir().unwrap();
        let storage = JsonlSessionStorage::new(directory.path().join("s.jsonl"), None);

        let first = storage.lock_file(true).unwrap();
        let second = storage.lock_file(false).unwrap();
        first.lock_shared().unwrap();
        second.lock_shared().unwrap();
        // Two shared locks are held, so an exclusive one is not available.
        let third = storage.lock_file(false).unwrap();
        assert!(third.try_lock().is_err(), "a shared lock must hold an exclusive one back");
        second.unlock().unwrap();
        first.unlock().unwrap();

        third.lock().unwrap();
        let fourth = storage.lock_file(false).unwrap();
        assert!(fourth.try_lock_shared().is_err(), "an exclusive lock must hold a shared one back");
        third.unlock().unwrap();
        // With the locks let go, a write goes through. They are held to the end of the handle,
        // so a write that starts while one is still taken waits for it -- which is the point.
        fourth.lock_shared().unwrap();
        fourth.unlock().unwrap();
        drop(third);
        drop(fourth);
        storage.append(&[message("a", None, "one")]).await.unwrap();
        assert_eq!(storage.read().await.unwrap().entries.len(), 1);
    }

    #[tokio::test]
    async fn a_file_with_nothing_in_it_has_the_header_it_is_going_to_get() {
        let directory = tempfile::tempdir().unwrap();
        let header = SessionHeader { version: 2, id: "s1".into(), created_at: 9, cwd: None, parent_session: None };
        // What a first write that failed leaves behind: the file, with nothing in it.
        let path = directory.path().join("empty.jsonl");
        std::fs::write(&path, "").unwrap();
        let storage = JsonlSessionStorage::new(&path, Some(header.clone()));
        assert_eq!(storage.read().await.unwrap().header, Some(header.clone()));
        storage.append(&[message("a", None, "one")]).await.unwrap();
        assert_eq!(storage.read().await.unwrap().header, Some(header.clone()));
        std::fs::write(&path, "").unwrap();
        check_storage(&JsonlSessionStorage::new(&path, Some(header.clone()))).await.unwrap();
        // A storage that was given no header finds none in such a file.
        std::fs::write(&path, "\n").unwrap();
        assert_eq!(JsonlSessionStorage::new(&path, None).read().await.unwrap().header, None);
        // A file with only a line break in it is not empty to an append, which writes no header
        // into it. A storage that has one finds none there either, at every read.
        check_storage(&JsonlSessionStorage::new(&path, Some(header))).await.unwrap();
    }

    #[tokio::test]
    async fn a_file_that_is_moved_away_under_a_session_is_not_made_again() {
        let directory = tempfile::tempdir().unwrap();
        let header = SessionHeader { version: 2, id: "s1".into(), created_at: 9, cwd: None, parent_session: None };
        let path = directory.path().join("s1.jsonl");
        JsonlSessionStorage::new(&path, Some(header)).append(&[message("a", None, "one")]).await.unwrap();
        // A session that is resumed: its storage has no header to write, and has read the file.
        let open = JsonlSessionStorage::new(&path, None);
        assert_eq!(open.read().await.unwrap().entries.len(), 1);
        // Someone archives the session meanwhile.
        let archived = directory.path().join("archive-s1.jsonl");
        std::fs::rename(&path, &archived).unwrap();
        let lock = directory.path().join(".s1.jsonl.lock");
        std::fs::remove_file(&lock).unwrap();
        let error = open.append(&[message("b", Some("a"), "two")]).await.unwrap_err();
        assert!(error.to_string().contains("was moved or deleted while the session was open"), "{error}");
        assert!(!path.exists(), "no second file with the end of the session and not its start");
        assert!(!lock.exists(), "a write that finds the file gone makes no lock file either");
        let error = open.read().await.unwrap_err();
        assert!(error.to_string().contains("was moved or deleted while the session was open"), "not a session with nothing in it: {error}");
        // The file comes back, and what could not be written is written behind what was there.
        std::fs::rename(&archived, &path).unwrap();
        open.append(&[message("b", Some("a"), "two")]).await.unwrap();
        let read = open.read().await.unwrap();
        assert_eq!(read.entries.iter().map(|entry| entry.id.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        assert!(read.header.is_some());
        // A storage that has not seen its file yet makes it, as ever.
        let fresh = directory.path().join("fresh.jsonl");
        JsonlSessionStorage::new(&fresh, None).append(&[message("a", None, "one")]).await.unwrap();
        assert!(fresh.is_file());
    }

    #[tokio::test]
    async fn a_folder_that_is_moved_away_under_a_session_is_not_made_again() {
        let directory = tempfile::tempdir().unwrap();
        let folder = directory.path().join("project");
        let path = folder.join("s1.jsonl");
        let open = JsonlSessionStorage::new(&path, None);
        open.append(&[message("a", None, "one")]).await.unwrap();
        // The whole folder goes: archived, moved, or deleted.
        let away = directory.path().join("away");
        std::fs::rename(&folder, &away).unwrap();
        for _ in 0..2 {
            let error = open.append(&[message("b", Some("a"), "two")]).await.unwrap_err();
            assert!(error.to_string().contains("was moved or deleted while the session was open"), "{error}");
            assert!(!folder.exists(), "neither the folder nor a lock file in it is made again");
        }
        // It comes back, and the session writes on.
        std::fs::rename(&away, &folder).unwrap();
        open.append(&[message("b", Some("a"), "two")]).await.unwrap();
        let ids: Vec<String> = open.read().await.unwrap().entries.into_iter().map(|entry| entry.id).collect();
        assert_eq!(ids, ["a", "b"]);
    }

    #[tokio::test]
    async fn appends_write_a_header_once_and_read_back_in_order() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("nested/session.jsonl");
        let header = SessionHeader { version: 2, id: "s1".into(), created_at: 9, cwd: Some("/w".into()), parent_session: None };
        let storage = JsonlSessionStorage::new(&path, Some(header.clone()));
        assert!(storage.read().await.unwrap().entries.is_empty(), "a missing file is an empty session");
        assert!(!path.exists(), "reading does not create the session file");

        storage.append(&[message("a", None, "one")]).await.unwrap();
        storage.append(&[message("b", Some("a"), "two"), message("c", Some("b"), "three")]).await.unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 4);
        assert!(text.lines().next().unwrap().starts_with("{\"type\":\"session\""));

        let read = JsonlSessionStorage::new(&path, None).read().await.unwrap();
        assert_eq!(read.header, Some(header));
        let ids: Vec<&str> = read.entries.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c"]);
        assert!(read.skipped.is_empty());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[tokio::test]
    async fn a_reserved_file_has_its_header_and_cannot_be_reserved_twice() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("chosen.jsonl");
        let header = SessionHeader { version: 2, id: "chosen".into(), created_at: 9, cwd: None, parent_session: None };
        let storage = JsonlSessionStorage::new(&path, Some(header.clone()));
        storage.reserve().await.unwrap();
        let again = JsonlSessionStorage::new(&path, Some(header.clone())).reserve().await.unwrap_err();
        assert!(matches!(again, SessionError::Io { source, .. } if source.kind() == std::io::ErrorKind::AlreadyExists));

        storage.append(&[message("a", None, "one")]).await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 2, "the header is written once");
        let read = storage.read().await.unwrap();
        assert_eq!((read.header, read.entries.len()), (Some(header), 1));
    }

    #[tokio::test]
    async fn a_torn_last_line_is_skipped_and_later_appends_stay_intact() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let storage = JsonlSessionStorage::new(&path, None);
        storage.append(&[message("a", None, "one")]).await.unwrap();
        // Simulate a crash in the middle of a write: a partial record with no newline.
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{\"id\":\"b\",\"parentId\":\"a\",\"timesta").unwrap();
        drop(file);

        let read = storage.read().await.unwrap();
        assert_eq!(read.entries.len(), 1);
        assert_eq!(read.skipped.len(), 1);
        assert_eq!(read.skipped[0].line, 2);

        storage.append(&[message("c", Some("a"), "three")]).await.unwrap();
        let read = storage.read().await.unwrap();
        let ids: Vec<&str> = read.entries.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(ids, ["a", "c"], "the new entry is on its own line");
        assert_eq!(read.skipped.len(), 1);
    }

    #[tokio::test]
    async fn concurrent_appends_never_interleave() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let mut tasks = Vec::new();
        for writer in 0..8 {
            let storage = JsonlSessionStorage::new(&path, None);
            tasks.push(tokio::spawn(async move {
                for index in 0..10 {
                    let text = "x".repeat(2000);
                    storage.append(&[message(&format!("w{writer}-{index}"), None, &text)]).await.unwrap();
                }
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        let read = JsonlSessionStorage::new(&path, None).read().await.unwrap();
        assert_eq!(read.entries.len(), 80);
        assert!(read.skipped.is_empty());
    }

    #[tokio::test]
    async fn memory_storage_keeps_entries() {
        let storage = InMemorySessionStorage::default();
        storage.append(&[message("a", None, "one")]).await.unwrap();
        assert_eq!(storage.read().await.unwrap().entries.len(), 1);
        assert!(storage.path().is_none());
    }

    #[test]
    fn an_entry_that_is_in_the_file_twice_counts_once() {
        let line = entry_to_line(&message("a", None, "one")).unwrap();
        let other = entry_to_line(&message("b", Some("a"), "two")).unwrap();
        let read = parse_session(&format!("{line}{other}{line}"));
        let ids: Vec<&str> = read.entries.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(ids, ["a", "b"]);
        assert_eq!(read.skipped, [SkippedLine { line: 3, reason: "repeats an earlier entry".into() }]);
    }

    #[test]
    fn unknown_and_blank_lines_are_reported_not_fatal() {
        let read = parse_session(
            "\n{\"type\":\"session\",\"version\":2,\"id\":\"s\",\"createdAt\":1}\n{\"id\":\"q\",\"timestamp\":1,\"type\":\"from_the_future\"}\nnot json\n",
        );
        assert!(read.header.is_some());
        assert!(read.entries.is_empty());
        let lines: Vec<usize> = read.skipped.iter().map(|skipped| skipped.line).collect();
        assert_eq!(lines, [3, 4]);
    }
}
