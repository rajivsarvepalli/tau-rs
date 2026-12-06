//! Sessions on disk: where they live, how they are listed and found.
//!
//! Each project has a directory under `~/.tau/sessions`, and each session is one append-only
//! JSONL file in it, named after the session id. There is no separate index to drift or
//! repair: the files are the truth. Listing reads each file once and remembers what it found
//! in a cache file that is safe to delete.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use tau_agent::session::{EntryKind, JsonlSessionStorage, SessionEntry, SessionHeader, SessionStorage};

use crate::fsutil::write_private_atomic;
use crate::paths::TauPaths;

const CACHE_FILE: &str = ".cache.json";
const CACHE_VERSION: u32 = 2;
const ARCHIVE_DIR: &str = "archive";
/// What the Python version keeps beside its session files: an index of each project's
/// sessions with their names, and one list of the sessions it archived. They are read here,
/// for the names and to know what is archived, and never written.
const PYTHON_INDEX: &str = "index.jsonl";
const PYTHON_ARCHIVE: &str = "archive.jsonl";
const PREVIEW_CHARS: usize = 120;
/// Names no session has. The Python version keeps an `index.jsonl` next to its session files
/// and reserves `default`; neither must ever be taken for a session.
const RESERVED_IDS: [&str; 2] = ["default", "index"];
/// File names Windows does not allow, with or without an extension.
const WINDOWS_RESERVED_STEMS: [&str; 22] = [
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8", "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7",
    "lpt8", "lpt9",
];

fn is_reserved_id(id: &str) -> bool {
    RESERVED_IDS.contains(&id.to_ascii_lowercase().as_str())
}

/// The file the Python version keeps the session in that it calls a project's default. Its
/// id is not the file's name: it is `default-` and the name of the project's directory.
const PYTHON_DEFAULT_FILE: &str = "default.jsonl";

/// The id of the session in a file that has no header line to say it: the file's name, or
/// for the Python version's default session, the id that version gives it.
pub(crate) fn id_of_file(path: &Path) -> String {
    let stem = path.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
    let project = path.parent().and_then(Path::file_name).map(|name| name.to_string_lossy().into_owned());
    match project {
        Some(project) if path.file_name().is_some_and(|name| name == PYTHON_DEFAULT_FILE) => format!("default-{project}"),
        _ => stem,
    }
}
const MAX_NAME_CHARS: usize = 80;

/// A Unix-millisecond time in the local time zone, as `2026-11-30 14:05`.
pub fn format_time(timestamp_ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(timestamp_ms)
        .map(|time| time.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

/// The sessions whose file last changed more than `days` whole days before `now_ms`.
///
/// Age is when the file last changed and not when the conversation started: a session opened once
/// and left is what a retention rule is meant for, and one worked in yesterday is not. `now_ms`
/// is given rather than read so the rule can be tested at a boundary, which is the only place a
/// rule about time has anything to say. A `days` below 1 asks for nothing at all, because this
/// feeds a delete and the safe answer to a nonsense question is the small one.
pub fn older_than(sessions: &[SessionInfo], days: i64, now_ms: i64) -> Vec<&SessionInfo> {
    const DAY_MS: i64 = 86_400_000;
    if days < 1 {
        return Vec::new();
    }
    let cutoff = now_ms - days.saturating_mul(DAY_MS);
    sessions.iter().filter(|session| session.updated_at < cutoff).collect()
}

/// What a read of the session files on disk found.
///
/// [`SessionManager::list`] answers "what sessions does this folder have", and a file with nothing
/// readable in it is not a session by that question's rules: it is skipped. So a conversation that
/// has *vanished* — a write that died halfway, a file emptied by hand — is in no list, in no picker
/// and answered for by no command. `tau doctor` is where the folder is asked instead of the list,
/// and this is what it finds.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionHealth {
    /// Files that look like sessions, because of where and what they are named.
    pub files: usize,
    /// Files that would not open at all: a directory in the way, permissions, something vanished
    /// between the listing and the read.
    pub unread: usize,
    /// Files that opened and hold no entry a session can be made of. These are the vanished ones:
    /// the listing does not show them, so nothing else says they exist.
    pub empty: usize,
    /// Lines that are not JSON, or not an entry this Tau reads. Some are expected: the Python
    /// version writes entries this version ignores, and a damaged line is skipped rather than
    /// closing the file (see [`tau_agent::session::parse_session`]).
    pub lines_skipped: u64,
    /// How many files had at least one such line.
    pub files_with_skipped: usize,
    /// The files behind `unread` and `empty`, worst first, up to a few. A count without an example
    /// is a search the person has to do themselves. Lines that were only skipped are not named:
    /// they are counted, and pointing at them would send someone to fix what the reader handles.
    pub named: Vec<String>,
}

impl SessionHealth {
    /// Whether anything here deserves the phrase "needs attention". A few unreadable lines do not:
    /// they are what the reader is built to skip, and calling them a problem would train people to
    /// ignore the report.
    pub fn has_problems(&self) -> bool {
        self.unread > 0 || self.empty > 0
    }
}

/// Read these files and say what they turned out to hold.
///
/// The prompts a session still has queued with `/later`, read from its file.
///
/// `tau delete` discards them with everything else, and "is this old session worth keeping?" is a
/// different question once you know a prompt is still waiting inside it. The figure is what *this*
/// session owes: a queue copied in from the session a fork was made from belongs over there, and is
/// not counted twice.
pub fn queued_prompts(path: &Path, session_id: &str) -> usize {
    let Ok(text) = std::fs::read_to_string(path) else {
        // A file that cannot be read is not a file with prompts in it. The delete reports what it
        // can; this line is about not losing something silently, and nothing is claimed here.
        return 0;
    };
    crate::pending_prompts(&tau_agent::session::parse_session(&text).entries, session_id)
}

/// This costs a read of every file, which is what `tau sessions --query` already pays and `tau
/// doctor` can too: the alternative is a check that reports the folder is fine because it never
/// looked inside anything.
pub fn check_sessions(files: &[PathBuf]) -> SessionHealth {
    // (name, damage) per file, worst first: a session that will not open outranks one that merely
    // holds nothing, because the first may have had something in it.
    let mut damaged: Vec<(String, u64)> = Vec::new();
    let mut health = SessionHealth { files: files.len(), ..SessionHealth::default() };
    for path in files {
        let name = path.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
        let Ok(text) = std::fs::read_to_string(path) else {
            health.unread += 1;
            damaged.push((name, u64::MAX));
            continue;
        };
        let read = tau_agent::session::parse_session(&text);
        let skipped = read.skipped.len() as u64;
        health.lines_skipped += skipped;
        if skipped > 0 {
            health.files_with_skipped += 1;
        }
        if read.entries.is_empty() {
            health.empty += 1;
            damaged.push((name, u64::MAX - 1));
        }
    }
    damaged.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    health.named = damaged.into_iter().take(NAMED_PROBLEMS).map(|(name, _)| name).collect();
    health
}

/// How many damaged sessions `tau doctor` names. Enough to start looking from, not a page.
const NAMED_PROBLEMS: usize = 3;
/// A new session id.
pub fn new_session_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Session ids become file names, so they are limited to characters that are safe in one.
pub fn validate_session_id(id: &str) -> Result<(), String> {
    let allowed = |ch: char| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.');
    if id.is_empty() || id.len() > 128 || id.starts_with('.') || !id.chars().all(allowed) {
        return Err(format!("Invalid session id: {id:?}. Use letters, digits, '-', '_' and '.'."));
    }
    Ok(())
}

/// An id someone chose for a new session. It must also begin and end with a letter or a
/// digit, so that it reads as a name wherever it is shown.
pub fn validate_chosen_session_id(id: &str) -> Result<(), String> {
    validate_session_id(id)?;
    let edge = |ch: Option<char>| ch.is_some_and(|ch| ch.is_ascii_alphanumeric());
    if !edge(id.chars().next()) || !edge(id.chars().last()) {
        return Err(format!("Invalid session id: {id:?}. It must begin and end with a letter or a digit."));
    }
    let lowered = id.to_ascii_lowercase();
    let stem = lowered.split('.').next().unwrap_or_default();
    if is_reserved_id(id) || WINDOWS_RESERVED_STEMS.contains(&stem) {
        return Err(format!("Invalid session id: {id:?}. That name is reserved."));
    }
    Ok(())
}

/// A session name as it is stored: one line, trimmed, of bounded length.
pub fn normalize_session_name(value: &str) -> String {
    let collapsed = value.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(MAX_NAME_CHARS).collect::<String>().trim().to_owned()
}

/// What a session list shows for one session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    pub id: String,
    pub path: PathBuf,
    /// The working directory the session was started in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The start of the first user message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_message: Option<String>,
    pub message_count: usize,
    /// Unix milliseconds.
    pub created_at: i64,
    /// Unix milliseconds: when the file last changed.
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The session this one was forked from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session: Option<String>,
    #[serde(default)]
    pub archived: bool,
    /// Written by the Python version of Tau: a file with entries and no header line. This
    /// version reads such a file and never changes or moves it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub python_format: bool,
}

impl SessionInfo {
    /// Compare the file itself when both paths exist, rather than their spellings.
    pub fn refers_to_file(&self, path: &Path) -> bool {
        self.path == path || same_file::is_same_file(&self.path, path).unwrap_or(false)
    }

    /// The name, or the first message, or a placeholder.
    pub fn title(&self) -> &str {
        self.name.as_deref().or(self.first_message.as_deref()).unwrap_or("(empty session)")
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedFile {
    size: u64,
    modified_ms: i64,
    /// `None` for a file that is not a session.
    info: Option<SessionInfo>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct CacheFile {
    version: u32,
    #[serde(default)]
    files: BTreeMap<String, CachedFile>,
}

/// Why a session could not be found.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FindError {
    #[error("Unknown session: {0}. Tau knows one by its id, the beginning of an id, the path of its file, or the name it was given.")]
    NotFound(String),
    #[error("Session id {prefix} is ambiguous: {}", matches.join(", "))]
    Ambiguous { prefix: String, matches: Vec<String> },
    #[error("More than one session is named {name}: {}. Name one by its id.", matches.join(", "))]
    AmbiguousName { name: String, matches: Vec<String> },
    #[error("Session {0} is archived. Bring it back with `tau unarchive {0}`.")]
    Archived(String),
    #[error("{0}")]
    Invalid(String),
}

/// The wire name of a line's entry type, without parsing the line.
fn entry_type(line: &str) -> Option<&str> {
    let rest = &line[line.find("\"type\":")? + 7..];
    let rest = rest.trim_start().strip_prefix('"')?;
    rest.split('"').next()
}

fn preview(text: &str) -> Option<String> {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let mut short: String = collapsed.chars().take(PREVIEW_CHARS).collect();
    if short.len() < collapsed.len() {
        short.push('…');
    }
    Some(short)
}

/// The entry types a session file can hold.
const ENTRY_TYPES: [&str; 10] =
    ["message", "custom_message", "model_change", "thinking_level_change", "compaction", "branch_summary", "label", "session_info", "custom", "leaf"];

/// Read what a list needs from the text of a session file. `None` for a file that is not a
/// session: one with neither a header line nor an entry, such as a file the Python version
/// has reserved and not written to yet.
fn scan(path: &Path, text: &str, modified_ms: i64) -> Option<SessionInfo> {
    let archived = path.parent().and_then(Path::file_name).is_some_and(|name| name == ARCHIVE_DIR);
    let mut info = SessionInfo {
        id: id_of_file(path),
        path: path.to_path_buf(),
        cwd: None,
        name: None,
        first_message: None,
        message_count: 0,
        created_at: modified_ms,
        updated_at: modified_ms,
        provider: None,
        model: None,
        parent_session: None,
        archived,
        python_format: false,
    };
    let mut first_timestamp = None;
    let mut recorded_start = None;
    let mut has_header = false;
    let mut entries = 0;
    for (index, line) in text.lines().map(str::trim).filter(|line| !line.is_empty()).enumerate() {
        let kind = entry_type(line);
        entries += usize::from(kind.is_some_and(|kind| ENTRY_TYPES.contains(&kind)));
        match kind {
            Some("session") if index == 0 => {
                if let Ok(header) = serde_json::from_str::<SessionHeader>(line) {
                    info.id = header.id;
                    info.cwd = header.cwd;
                    info.created_at = header.created_at;
                    info.parent_session = header.parent_session;
                    has_header = true;
                }
            }
            Some("message") => {
                info.message_count += 1;
                let is_user = line.contains("\"role\":\"user\"") || line.contains("\"role\": \"user\"");
                let wanted = (info.first_message.is_none() && is_user) || first_timestamp.is_none();
                if wanted && let Ok(entry) = serde_json::from_str::<SessionEntry>(line) {
                    first_timestamp.get_or_insert(entry.timestamp);
                    if let (true, Some(message)) = (info.first_message.is_none() && is_user, entry.message()) {
                        info.first_message = preview(&message.text());
                    }
                }
            }
            Some("session_info") => {
                if let Ok(SessionEntry { kind: EntryKind::SessionInfo { name, cwd, created_at }, .. }) = serde_json::from_str(line) {
                    if let Some(name) = name {
                        info.name = Some(normalize_session_name(&name)).filter(|name| !name.is_empty());
                    }
                    // A file of the Python version says here where and when it was started.
                    if !has_header {
                        info.cwd = info.cwd.or(cwd);
                        recorded_start = recorded_start.or(created_at);
                    }
                }
            }
            Some("model_change") => {
                if let Ok(SessionEntry { kind: EntryKind::ModelChange { provider, model }, .. }) = serde_json::from_str(line) {
                    info.model = Some(model);
                    if provider.is_some() {
                        info.provider = provider;
                    }
                }
            }
            _ => {}
        }
    }
    // `default.jsonl` is a session only as the Python version's: this version writes no
    // file of that name.
    if has_header && path.file_name().is_some_and(|name| name == PYTHON_DEFAULT_FILE) {
        return None;
    }
    if !has_header {
        if entries == 0 {
            return None;
        }
        info.python_format = true;
        if let Some(timestamp) = recorded_start.or(first_timestamp) {
            info.created_at = timestamp;
        }
    }
    Some(info)
}

fn modified_ms(metadata: &std::fs::Metadata) -> i64 {
    metadata.modified().ok().and_then(|time| time.duration_since(UNIX_EPOCH).ok()).and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok()).unwrap_or(0)
}

/// List the sessions in one directory, newest first, using and refreshing its cache.
fn list_directory(directory: &Path) -> Vec<SessionInfo> {
    let Ok(entries) = std::fs::read_dir(directory) else { return Vec::new() };
    let cache_path = directory.join(CACHE_FILE);
    let mut cache: CacheFile = std::fs::read_to_string(&cache_path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .filter(|cache: &CacheFile| cache.version == CACHE_VERSION)
        .unwrap_or_default();
    let mut fresh = BTreeMap::new();
    let mut changed = false;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "jsonl") {
            continue;
        }
        // The Python version's index of a directory is a `.jsonl` file too, and not a session.
        if path.file_name().is_some_and(|name| name == PYTHON_INDEX) {
            continue;
        }
        let Ok(metadata) = entry.metadata() else { continue };
        if !metadata.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let (size, modified) = (metadata.len(), modified_ms(&metadata));
        let unchanged =
            |cached: &CachedFile| cached.size == size && cached.modified_ms == modified && cached.info.as_ref().is_none_or(|info| info.path == path);
        let cached = match cache.files.remove(&name).filter(unchanged) {
            Some(cached) => cached,
            None => {
                let Ok(text) = std::fs::read_to_string(&path) else { continue };
                changed = true;
                CachedFile { size, modified_ms: modified, info: scan(&path, &text, modified) }
            }
        };
        fresh.insert(name, cached);
    }
    // Entries left in the old cache belong to files that are gone.
    if changed || !cache.files.is_empty() {
        let cache = CacheFile { version: CACHE_VERSION, files: fresh };
        if let Ok(text) = serde_json::to_string(&cache) {
            // The cache only saves time; failing to write it is not an error.
            let _ = write_private_atomic(&cache_path, text.as_bytes());
        }
        fresh = cache.files;
    }
    let mut sessions: Vec<SessionInfo> = fresh.into_values().filter_map(|cached| cached.info).collect();
    sort_newest_first(&mut sessions);
    sessions
}

fn sort_newest_first(sessions: &mut [SessionInfo]) {
    sessions.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then_with(|| a.id.cmp(&b.id)));
}

/// What the Python version records about one of its sessions, beside the session's file.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct PythonRecord {
    pub id: String,
    /// The session's name.
    #[serde(default)]
    pub title: Option<String>,
    /// The directory the session was started in.
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    updated_at: f64,
}

/// The records of one of the Python version's lists, by session id. Where an id is there more
/// than once, the record updated last stands, as it does for the Python version.
fn python_records(path: &Path, into: &mut HashMap<String, PythonRecord>) {
    let Ok(text) = std::fs::read_to_string(path) else { return };
    for record in text.split('\n').filter_map(|line| serde_json::from_str::<PythonRecord>(line.trim()).ok()) {
        if into.get(&record.id).is_none_or(|known| record.updated_at >= known.updated_at) {
            into.insert(record.id.clone(), record);
        }
    }
}

/// Finds, lists and files sessions.
#[derive(Debug, Clone)]
pub struct SessionManager {
    paths: TauPaths,
}

/// As much of each id as a listing should show, given the sessions in it.
///
/// A cut id is still a name a person can type: `tau -r` takes any unique prefix, which is what this
/// finds — the shortest prefix that tells the listed sessions apart, and never fewer than eight
/// characters. Eight is right for a uuid and pointless for a short id someone chose: a fork called
/// `worker-1.retry` shown as `worker-1` reads as a different thing, and cutting it saves nothing
/// worth saving. So an id of sixteen characters or fewer is shown whole.
pub fn id_width(sessions: &[SessionInfo]) -> usize {
    let longest = sessions.iter().map(|session| session.id.chars().count()).max().unwrap_or(0);
    if longest <= 16 {
        return longest;
    }
    let prefix = |session: &SessionInfo, length: usize| session.id.chars().take(length).collect::<String>();
    let distinct = |length: usize| sessions.iter().map(|session| prefix(session, length)).collect::<HashSet<_>>().len() == sessions.len();
    (8..longest).find(|length| distinct(*length)).unwrap_or(longest)
}

impl SessionManager {
    pub fn new(paths: TauPaths) -> Self {
        Self { paths }
    }

    /// The directory holding the sessions of the project at `cwd`.
    pub fn project_dir(&self, cwd: &Path) -> PathBuf {
        self.paths.project_sessions_dir(cwd)
    }

    /// The file of session `id` for the project at `cwd`.
    pub fn session_path(&self, cwd: &Path, id: &str) -> Result<PathBuf, FindError> {
        validate_session_id(id).map_err(FindError::Invalid)?;
        Ok(self.project_dir(cwd).join(format!("{id}.jsonl")))
    }

    /// Whether this id is taken: a session file with exactly this id exists in any project,
    /// archived or not, or the Python version has a session of this id, which it may have put
    /// on its lists and not written yet.
    /// What the listing would say about one session file, read the same way the listing reads it.
    /// `None` for a file that holds no session.
    ///
    /// A person names a session by its path as easily as by its id — `ls`, a tab completion, a
    /// paste from a file manager — and a command that acts on the file has to know the same things
    /// the listing knows: whose it is, whether it is archived, whether the Python version wrote it.
    /// Reading those here keeps a third answer out of the program.
    pub fn info_of(&self, path: &Path) -> Option<SessionInfo> {
        let text = std::fs::read_to_string(path).ok()?;
        let modified = std::fs::metadata(path)
            .and_then(|metadata| metadata.modified())
            .ok()
            .map_or(0, |time| time.duration_since(UNIX_EPOCH).map(|since| since.as_millis() as i64).unwrap_or(0));
        scan(path, &text, modified)
    }

    pub fn exists(&self, id: &str) -> bool {
        if is_reserved_id(id) {
            return false;
        }
        let name = format!("{id}.jsonl");
        let projects = self.project_dirs();
        if projects.iter().any(|project| project.join(&name).is_file() || project.join(ARCHIVE_DIR).join(&name).is_file()) {
            return true;
        }
        // The Python version's default session of a project is in a file of another name.
        let default_of = id.strip_prefix("default-").filter(|project| !project.starts_with('.'));
        if default_of.is_some_and(|project| self.paths.sessions_dir().join(project).join(PYTHON_DEFAULT_FILE).is_file()) {
            return true;
        }
        let sessions_dir = self.paths.sessions_dir();
        let mut listed = HashMap::new();
        for list in [sessions_dir.join(PYTHON_ARCHIVE), sessions_dir.join(PYTHON_INDEX)]
            .iter()
            .chain(&projects.iter().map(|project| project.join(PYTHON_INDEX)).collect::<Vec<_>>())
        {
            python_records(list, &mut listed);
        }
        listed.contains_key(id)
    }

    /// What the Python version recorded for the sessions of one project directory, and the
    /// ids of the sessions it archived.
    fn python_lists(&self, directory: &Path) -> (HashMap<String, PythonRecord>, HashSet<String>) {
        let sessions_dir = self.paths.sessions_dir();
        let mut archived = HashMap::new();
        python_records(&sessions_dir.join(PYTHON_ARCHIVE), &mut archived);
        let mut records = archived.clone();
        python_records(&sessions_dir.join(PYTHON_INDEX), &mut records);
        python_records(&directory.join(PYTHON_INDEX), &mut records);
        (records, archived.into_keys().collect())
    }

    /// What the Python version recorded for the session in `file`, if it is one of its own.
    pub fn python_record(&self, file: &Path) -> Option<PythonRecord> {
        self.python_lists(file.parent()?).0.remove(&id_of_file(file))
    }

    /// The sessions in one directory. Those of the Python version get the names it gave
    /// them, and count as archived when it archived them.
    /// Every session-shaped file under the sessions directory, whether or not any listing shows
    /// it: `<project>/<id>.jsonl`, the same under each project's `archive`, and nothing else. The
    /// Python version's `index.jsonl` files are not sessions — they are its list of them — and
    /// neither are the dot-prefixed lock files a session leaves beside itself.
    ///
    /// `list` cannot answer this question, because it is the listing that decides a file with
    /// nothing readable in it is not a session. Checking the folder is how a conversation that has
    /// vanished from every list is found at all.
    pub fn session_files(&self) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut directories = vec![self.paths.sessions_dir()];
        while let Some(directory) = directories.pop() {
            let Ok(entries) = std::fs::read_dir(&directory) else { continue };
            for entry in entries.flatten() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                if path.is_dir() {
                    directories.push(path);
                    continue;
                }
                if name.starts_with('.') || !name.ends_with(".jsonl") || name == PYTHON_INDEX || name == PYTHON_ARCHIVE {
                    continue;
                }
                found.push(path);
            }
        }
        found.sort();
        found
    }

    fn listed(&self, directory: &Path) -> Vec<SessionInfo> {
        let mut sessions = list_directory(directory);
        if sessions.iter().any(|session| session.python_format) {
            let (records, archived) = self.python_lists(directory);
            for session in sessions.iter_mut().filter(|session| session.python_format) {
                if let Some(record) = records.get(&session.id) {
                    let title = record.title.as_deref().map(normalize_session_name).filter(|title| !title.is_empty());
                    session.name = session.name.take().or(title);
                    session.cwd = session.cwd.take().or_else(|| record.cwd.clone());
                }
                session.archived = archived.contains(&session.id);
            }
        }
        sessions
    }

    /// The sessions of one project, newest first. Archived sessions are not included.
    pub fn list(&self, cwd: &Path) -> Vec<SessionInfo> {
        self.listed(&self.project_dir(cwd)).into_iter().filter(|session| !session.archived).collect()
    }

    /// The archived sessions of one project: those this version moved to the project's
    /// archive, and those the Python version put on its list of archived sessions.
    pub fn list_archived(&self, cwd: &Path) -> Vec<SessionInfo> {
        self.archived_in(&self.project_dir(cwd))
    }

    fn archived_in(&self, directory: &Path) -> Vec<SessionInfo> {
        let mut sessions = list_directory(&directory.join(ARCHIVE_DIR));
        sessions.extend(self.listed(directory).into_iter().filter(|session| session.archived));
        sort_newest_first(&mut sessions);
        sessions
    }

    fn project_dirs(&self) -> Vec<PathBuf> {
        let Ok(projects) = std::fs::read_dir(self.paths.sessions_dir()) else { return Vec::new() };
        projects.flatten().map(|entry| entry.path()).filter(|path| path.is_dir()).collect()
    }

    /// The sessions of every project, newest first. Archived sessions are not included.
    pub fn list_all(&self) -> Vec<SessionInfo> {
        let mut sessions: Vec<SessionInfo> =
            self.project_dirs().iter().flat_map(|directory| self.listed(directory)).filter(|session| !session.archived).collect();
        sort_newest_first(&mut sessions);
        sessions
    }

    /// Archived sessions of all projects, newest first.
    pub fn list_all_archived(&self) -> Vec<SessionInfo> {
        let mut sessions: Vec<_> = self.project_dirs().iter().flat_map(|directory| self.archived_in(directory)).collect();
        sort_newest_first(&mut sessions);
        sessions
    }

    fn is_archived_anywhere(&self, id: &str) -> bool {
        self.project_dirs().iter().any(|directory| {
            list_directory(&directory.join(ARCHIVE_DIR)).iter().any(|session| session.id == id)
                || self.listed(directory).iter().any(|session| session.archived && session.id == id)
        })
    }

    /// The session of this project that was used last.
    pub fn latest(&self, cwd: &Path) -> Option<SessionInfo> {
        self.list(cwd).into_iter().next()
    }

    /// The one session of `sessions` that `wanted` names: the session with exactly this id,
    /// or else the only one whose id begins with it.
    pub fn pick(sessions: &[SessionInfo], wanted: &str) -> Result<Option<SessionInfo>, FindError> {
        if let Some(exact) = sessions.iter().find(|session| session.id == wanted) {
            return Ok(Some(exact.clone()));
        }
        let mut matches: Vec<&SessionInfo> = sessions.iter().filter(|session| session.id.starts_with(wanted)).collect();
        match matches.len() {
            0 => Ok(None),
            1 => Ok(matches.pop().cloned()),
            _ => Err(FindError::Ambiguous { prefix: wanted.to_owned(), matches: matches.into_iter().map(|session| session.id.clone()).collect() }),
        }
    }

    /// Find a session by id, unique id prefix, or name: in the project at `cwd` first, then
    /// anywhere.
    ///
    /// A whole id is looked for everywhere before anything is taken for a prefix, and any id is
    /// looked for before any name. So the name of a session that exists, here, in another project
    /// or in an archive, never opens a different session whose id merely begins the same way, and a
    /// session called `notes` never hides a session whose id is `notes`.
    pub fn find(&self, cwd: Option<&Path>, id_or_prefix_or_name: &str) -> Result<SessionInfo, FindError> {
        let wanted = id_or_prefix_or_name.trim();
        let here = cwd.map(|cwd| self.list(cwd)).unwrap_or_default();
        let everywhere = self.list_all();
        // The id rules are asked only of a string that could be an id at all. A name with a space in
        // it cannot be one, and "invalid session id" is not the answer to "which session is called
        // Payments retry" -- it is a refusal to be asked in the way the person remembers it.
        if validate_session_id(wanted).is_ok() {
            if let Some(exact) = here.iter().chain(&everywhere).find(|session| session.id == wanted) {
                return Ok(exact.clone());
            }
            if self.is_archived_anywhere(wanted) {
                return Err(FindError::Archived(wanted.to_owned()));
            }
            if let Some(found) = Self::pick(&here, wanted)? {
                return Ok(found);
            }
            if let Some(found) = Self::pick(&everywhere, wanted)? {
                return Ok(found);
            }
        }
        Self::by_name(&here, &everywhere, wanted)?.ok_or_else(|| FindError::NotFound(wanted.to_owned()))
    }

    /// The session in `sessions` whose name is `wanted`, case and spacing forgiven: the same rule
    /// [`find`](Self::find) reaches names by, offered over a pool the caller chose.
    ///
    /// `tau archive` and `tau delete` need this rather than `find` because they hold two pools,
    /// saved and archived, and `tau unarchive "old notes"` has to look in the archive and nowhere
    /// else. Ambiguity is refused as it is by `find`: more than one session with that name, and the
    /// ids to choose between.
    pub fn named(sessions: &[SessionInfo], wanted: &str) -> Result<Option<SessionInfo>, FindError> {
        Self::by_name(sessions, &[], wanted)
    }

    /// The session whose name is `wanted`, this project's first and then any other's.
    ///
    /// A name is matched as it is stored -- whitespace collapsed, case ignored -- because whoever
    /// types it is remembering a phrase rather than a key. Two sessions with the same name are
    /// never decided between by taking the newest: the ids are printed and the person chooses,
    /// which is the same rule an ambiguous id prefix follows.
    fn by_name(here: &[SessionInfo], everywhere: &[SessionInfo], wanted: &str) -> Result<Option<SessionInfo>, FindError> {
        let wanted = normalize_session_name(wanted).to_lowercase();
        if wanted.is_empty() {
            return Ok(None);
        }
        for scope in [here, everywhere] {
            let named: Vec<&SessionInfo> =
                scope.iter().filter(|session| session.name.as_deref().map(str::to_lowercase).as_deref() == Some(wanted.as_str())).collect();
            match named.len() {
                0 => continue,
                1 => return Ok(named.first().map(|session| (*session).clone())),
                _ => {
                    return Err(FindError::AmbiguousName { name: wanted, matches: named.into_iter().map(|session| session.id.clone()).collect() });
                }
            }
        }
        Ok(None)
    }

    fn move_session(&self, session: &SessionInfo, archive: bool) -> Result<PathBuf, String> {
        if session.python_format {
            // The Python version finds its sessions by the paths in its index. A file that is
            // moved is one it lists and can no longer read.
            let verb = if archive { "archive it" } else { "bring it back" };
            return Err(format!(
                "Session {} was written by the Python version of Tau. This version leaves its files where they are; {verb} with the Python version.",
                session.id
            ));
        }
        let Some(directory) = session.path.parent() else { return Ok(session.path.clone()) };
        let target_dir = if archive { directory.join(ARCHIVE_DIR) } else { directory.parent().unwrap_or(directory).to_path_buf() };
        let failed = |error: std::io::Error| format!("could not move {}: {error}", session.path.display());
        std::fs::create_dir_all(&target_dir).map_err(failed)?;
        let name = session.path.file_name().ok_or_else(|| "The session has no file name.".to_owned())?;
        let destination = target_dir.join(name);
        let source = directory.canonicalize().map_err(failed)?.join(name);
        let target = target_dir.canonicalize().map_err(failed)?.join(name);
        if source == target {
            return Err("The archive resolves to the original session directory.".to_owned());
        }
        // Take both file locks in path order. A writer can neither race the move nor
        // append to the empty destination while its name is reserved.
        let mut ordered = [source.as_path(), target.as_path()];
        ordered.sort_unstable();
        let _first = JsonlSessionStorage::new(ordered[0], None).hold().map_err(failed)?;
        let _second = JsonlSessionStorage::new(ordered[1], None).hold().map_err(failed)?;
        if !std::fs::symlink_metadata(&source).map_err(failed)?.is_file() {
            return Err("The session is no longer a regular file.".to_owned());
        }
        // Take the name first. A rename alone would replace a file that is already there.
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&target) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(format!("could not move {}: there is already a file at {}", session.path.display(), target.display()));
            }
            Err(error) => return Err(failed(error)),
        }
        if let Err(error) = std::fs::rename(&source, &target) {
            let _ = std::fs::remove_file(&target);
            return Err(failed(error));
        }
        // Canonical names order the locks; callers retain their path spelling.
        Ok(destination)
    }

    /// Hide a session from lists without deleting it. Returns its new path.
    pub fn archive(&self, session: &SessionInfo) -> Result<PathBuf, String> {
        if session.archived { Ok(session.path.clone()) } else { self.move_session(session, true) }
    }

    /// Bring an archived session back into the lists. Returns its new path.
    pub fn unarchive(&self, session: &SessionInfo) -> Result<PathBuf, String> {
        if session.archived { self.move_session(session, false) } else { Ok(session.path.clone()) }
    }

    /// Delete a session's file for good, and the lock file beside it. Returns how many bytes of
    /// conversation went with it, which is what a person clearing out a hundred sessions wants to
    /// hear about.
    ///
    /// One refusal, and it is the interesting one: **a session of the Python version.** That
    /// version keeps an index of this folder listing its sessions by path, so a file deleted here
    /// is a broken entry in someone else's data — and this version reads those sessions and leaves
    /// them where they are, which is the rule archive follows too.
    ///
    /// The lock is held across the removal, as it is across a move. It does not prove nobody is
    /// using the session — a session locks only while it writes — but it does mean no append can
    /// land on a name that has just been taken away.
    pub fn delete(&self, session: &SessionInfo) -> Result<u64, String> {
        if session.python_format {
            return Err(format!(
                "Session {} was written by the Python version of Tau, which keeps its own index of this folder and would go on listing a file that is not there. Remove it with the Python version.",
                session.id
            ));
        }
        let failed = |error: std::io::Error| format!("could not delete {}: {error}", session.path.display());
        let held =
            JsonlSessionStorage::new(&session.path, None).hold().map_err(|error| format!("could not open {} for deletion: {error}", session.path.display()))?;
        let bytes = std::fs::metadata(&session.path).map(|metadata| metadata.len()).unwrap_or(0);
        std::fs::remove_file(&session.path).map_err(failed)?;
        drop(held);
        // The lock file is the session's too. Left behind it is an orphan no listing shows and no
        // program will ever remove.
        let name = session.path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        if let Some(parent) = session.path.parent() {
            let _ = std::fs::remove_file(parent.join(format!(".{name}.lock")));
        }
        Ok(bytes)
    }

    /// Give a saved session a name, from outside it, and answer with the name that was written.
    ///
    /// A name is an entry like any other, so this appends one rather than editing the header: the file
    /// stays append-only, a rename cannot lose the conversation by failing halfway through a rewrite,
    /// and the same lock a live session takes is held while it is written. Reading it back through
    /// `Session::load` is what makes that safe — the last name wins, the same way the interface's
    /// `/name` wins over a name the model suggested.
    pub async fn rename(&self, session: &SessionInfo, name: &str) -> Result<String, String> {
        let name = normalize_session_name(name);
        if name.is_empty() {
            return Err("A session needs a name to be given one.".to_owned());
        }
        // A session of the Python version has no header of ours to append beneath, and the Python
        // version cannot read what this appends. It is left exactly as it is, which is what both
        // `archive` and `export` already do for the same reason.
        if session.python_format {
            return Err(format!(
                "Session {} was written by the Python version of Tau, which cannot read what this version appends. Open it there to rename it.",
                session.id
            ));
        }
        let storage = JsonlSessionStorage::new(session.path.clone(), None);
        let mut record = storage.read().await.map_err(|error| error.to_string())?;
        if record.header.is_none() {
            return Err(format!("Session {} is not one this version can write to ({} has no header of its own).", session.id, session.path.display()));
        }
        record.entries.push(SessionEntry::new(
            record.entries.last().map(|entry| entry.id.clone()),
            EntryKind::SessionInfo { name: Some(name.clone()), cwd: None, created_at: None },
        ));
        storage.append(&record.entries[record.entries.len() - 1..]).await.map_err(|error| error.to_string())?;
        Ok(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tau_agent::AgentMessage;
    use tau_agent::session::SessionStorage;

    fn session_info() -> SessionInfo {
        SessionInfo {
            id: String::new(),
            path: PathBuf::new(),
            cwd: None,
            name: None,
            first_message: None,
            message_count: 0,
            created_at: 0,
            updated_at: 0,
            provider: None,
            model: None,
            parent_session: None,
            archived: false,
            python_format: false,
        }
    }

    fn manager(root: &Path) -> SessionManager {
        SessionManager::new(TauPaths::new(root.join(".tau"), root.join(".agents")))
    }

    async fn write_session(manager: &SessionManager, cwd: &Path, id: &str, entries: Vec<EntryKind>) -> PathBuf {
        let path = manager.session_path(cwd, id).unwrap();
        let storage = JsonlSessionStorage::new(&path, Some(SessionHeader::new(id, Some(cwd.display().to_string()))));
        let mut parent = None;
        let mut written = Vec::new();
        for kind in entries {
            let entry = SessionEntry::new(parent.clone(), kind);
            parent = Some(entry.id.clone());
            written.push(entry);
        }
        storage.append(&written).await.unwrap();
        path
    }

    fn user(text: &str) -> EntryKind {
        EntryKind::Message { message: Arc::new(AgentMessage::user(text)) }
    }

    #[tokio::test]
    async fn deleting_a_session_takes_its_file_and_its_lock_and_says_the_size() {
        let root = tempfile::tempdir().unwrap();
        let manager = manager(root.path());
        let cwd = root.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let kept = write_session(&manager, &cwd, "kept", vec![user("still here")]).await;
        let gone = write_session(&manager, &cwd, "gone", vec![user("two messages here")]).await;
        // A lock file is what a session leaves beside itself; deleting must not orphan it.
        std::fs::write(gone.with_file_name(format!(".{}.lock", gone.file_name().unwrap().to_string_lossy())), "").unwrap();

        let bytes = manager.delete(&manager.list(&cwd).into_iter().find(|session| session.id == "gone").unwrap()).unwrap();
        assert!(bytes > 0, "the answer should say how much went");
        assert!(!gone.exists() && kept.exists(), "the wrong file, or an extra one, was removed");
        assert_eq!(manager.list(&cwd).iter().map(|session| session.id.as_str()).collect::<Vec<_>>(), ["kept"]);
        let orphans = std::fs::read_dir(manager.project_dir(&cwd))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains("gone"))
            .collect::<Vec<_>>();
        assert!(orphans.is_empty(), "deleting left {orphans:?} behind");
    }

    #[tokio::test]
    async fn a_session_of_the_python_version_is_refused_before_anything_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let manager = manager(root.path());
        let cwd = root.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let directory = manager.project_dir(&cwd);
        std::fs::create_dir_all(&directory).unwrap();
        let written = directory.join("py-1.jsonl");
        std::fs::write(&written, include_str!("../../tau-agent/tests/fixtures/python_tau_compaction.jsonl")).unwrap();
        std::fs::write(
            directory.join("index.jsonl"),
            "{\"id\":\"py-1\",\"path\":\"py-1.jsonl\",\"cwd\":\"/w\",\"model\":\"m\",\"created_at\":1.0,\"updated_at\":2.0}\n",
        )
        .unwrap();

        let session = manager.list(&cwd).into_iter().find(|session| session.id == "py-1").unwrap();
        assert!(session.python_format);
        let problem = manager.delete(&session).unwrap_err();
        assert!(problem.contains("Python version") && problem.contains("index"), "{problem}");
        assert!(written.exists(), "the refusal still deleted the file");
    }

    #[tokio::test]
    async fn an_archived_session_is_a_session_like_any_other_to_the_reader() {
        let root = tempfile::tempdir().unwrap();
        let manager = manager(root.path());
        let cwd = root.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        write_session(&manager, &cwd, "filed", vec![user("a finished conversation")]).await;
        let session = manager.list(&cwd).into_iter().find(|session| session.id == "filed").unwrap();
        let moved = manager.archive(&session).unwrap();
        assert!(manager.list_archived(&cwd).iter().any(|session| session.archived), "the archive did not take");

        let info = manager.info_of(&moved).expect("the archived file reads as a session");
        assert_eq!((info.id.as_str(), info.archived), ("filed", true));
        let bytes = manager.delete(&info).unwrap();
        assert!(bytes > 0 && !moved.exists());
    }

    #[test]
    fn a_file_that_is_not_a_session_is_none_rather_than_a_guess() {
        let root = tempfile::tempdir().unwrap();
        let manager = manager(root.path());
        let other = root.path().join("notes.md");
        std::fs::write(&other, "# notes\n").unwrap();
        assert!(manager.info_of(&other).is_none());
        assert!(manager.info_of(&root.path().join("missing.jsonl")).is_none(), "a file that is not there is not a session either");
    }

    #[test]
    fn an_id_is_cut_only_as_far_as_it_can_be_and_still_be_typed_back() {
        let session = |id: &str| SessionInfo { id: id.to_owned(), ..session_info() };
        // Short ids are somebody's words, and cutting a word to eight characters makes a different
        // word. A prefix is typeable either way (`tau -r` takes one); this is about what reads.
        assert_eq!(id_width(&[session("worker-1.retry")]), "worker-1.retry".len());
        assert_eq!(id_width(&[session("default")]), "default".len(), "the shortest case there is");
        // A uuid is not a word, and nobody reads the end of it. Eight is enough to tell one from
        // another, and less is not.
        let one = session("0b6d4c1e-7c0e-4b63-9f0c-1f2d3a4b5c6d");
        let two = session("0b6d4c1e-7c0e-4b63-9f0c-abcdef012345");
        assert_eq!(id_width(std::slice::from_ref(&one)), 8, "one uuid still gets the usual prefix");
        assert_eq!(id_width(&[one.clone(), two.clone()]), 25, "they share 24 characters, so 25 is the shortest thing that tells them apart");
        assert_eq!(id_width(&[]), 0, "nothing listed needs no width");
    }

    #[test]
    fn a_directory_of_the_python_version_lists_its_sessions_and_not_its_index() {
        let root = tempfile::tempdir().unwrap();
        let manager = manager(root.path());
        let cwd = root.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let directory = manager.project_dir(&cwd);
        std::fs::create_dir_all(&directory).unwrap();
        let index = "{\"id\":\"py-1\",\"path\":\"py-1.jsonl\",\"cwd\":\"/w\",\"model\":\"m\",\"created_at\":1.0,\"updated_at\":2.0}\n";
        std::fs::write(directory.join("index.jsonl"), index).unwrap();
        std::fs::write(directory.join("py-1.jsonl"), include_str!("../../tau-agent/tests/fixtures/python_tau_compaction.jsonl")).unwrap();

        let sessions = manager.list(&cwd);
        assert_eq!(sessions.iter().map(|session| session.id.as_str()).collect::<Vec<_>>(), ["py-1"]);
        assert!(sessions[0].python_format);
        assert_eq!(sessions[0].message_count, 4);
        assert_eq!(sessions[0].first_message.as_deref(), Some("replace root"));
        assert_eq!(manager.latest(&cwd).unwrap().id, "py-1", "the index is never the session to continue");
        assert!(!manager.exists("index"));

        // An id that the Python version has on its list is taken, also before it has
        // written the session's file.
        assert!(manager.exists("py-1"));
        assert!(!manager.exists("py-2"));
        let listed = format!("{index}{}", index.replace("py-1", "py-2"));
        std::fs::write(directory.join("index.jsonl"), listed).unwrap();
        assert!(manager.exists("py-2"));
        assert_eq!(manager.list(&cwd).len(), 1, "a session with no file is in no list");

        // The session the Python version calls the project's default is in a file of another
        // name. It is listed under the id that version gives it, and that id is taken.
        let project = directory.file_name().unwrap().to_string_lossy().into_owned();
        let default_id = format!("default-{project}");
        assert!(!manager.exists(&default_id));
        std::fs::write(directory.join("default.jsonl"), include_str!("../../tau-agent/tests/fixtures/python_tau_compaction.jsonl")).unwrap();
        assert!(manager.exists(&default_id));
        let mut ids: Vec<String> = manager.list(&cwd).into_iter().map(|session| session.id).collect();
        ids.sort();
        assert_eq!(ids, [default_id.clone(), "py-1".to_owned()]);
        let found = manager.find(Some(&cwd), &default_id).unwrap();
        assert!(found.python_format && found.path.ends_with("default.jsonl"));
        assert!(!manager.exists("default"), "the bare name stays no session");
        for reserved in ["index", "Default", "nul", "com1.backup"] {
            assert!(validate_chosen_session_id(reserved).is_err(), "{reserved}");
        }
        assert!(validate_chosen_session_id("worker-1.retry").is_ok());
    }

    #[tokio::test]
    async fn sessions_are_listed_from_their_files() {
        let root = tempfile::tempdir().unwrap();
        let manager = manager(root.path());
        let cwd = root.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let kinds = vec![
            EntryKind::ModelChange { provider: Some("anthropic".into()), model: "claude".into() },
            user("  fix the\n\"role\":\"user\" parser  "),
            user("second"),
            SessionEntry::name_kind("Parser   fix"),
        ];
        write_session(&manager, &cwd, "aaaa-1", kinds).await;
        write_session(&manager, &cwd, "bbbb-2", vec![EntryKind::ThinkingLevelChange { thinking_level: Some("high".into()) }]).await;

        let sessions = manager.list(&cwd);
        assert_eq!(sessions.len(), 2);
        let named = sessions.iter().find(|session| session.id == "aaaa-1").unwrap();
        assert_eq!(named.name.as_deref(), Some("Parser fix"));
        assert_eq!(named.first_message.as_deref(), Some("fix the \"role\":\"user\" parser"));
        assert_eq!(named.message_count, 2);
        assert_eq!((named.provider.as_deref(), named.model.as_deref()), (Some("anthropic"), Some("claude")));
        assert_eq!(named.cwd.as_deref(), Some(cwd.display().to_string().as_str()));
        let empty = sessions.iter().find(|session| session.id == "bbbb-2").unwrap();
        assert_eq!(empty.title(), "(empty session)");

        // The second listing is answered from the cache and says the same.
        assert!(manager.project_dir(&cwd).join(CACHE_FILE).is_file());
        assert_eq!(manager.list(&cwd), sessions);
        assert_eq!(manager.list_all(), sessions);
    }

    #[tokio::test]
    async fn a_changed_or_deleted_file_refreshes_the_cache() {
        let root = tempfile::tempdir().unwrap();
        let manager = manager(root.path());
        let cwd = root.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let path = write_session(&manager, &cwd, "one", vec![user("first")]).await;
        assert_eq!(manager.list(&cwd)[0].message_count, 1);
        let storage = JsonlSessionStorage::new(&path, None);
        storage.append(&[SessionEntry::new(None, user("more, so the size changes"))]).await.unwrap();
        assert_eq!(manager.list(&cwd)[0].message_count, 2);
        std::fs::remove_file(&path).unwrap();
        assert!(manager.list(&cwd).is_empty());
        let cache = std::fs::read_to_string(manager.project_dir(&cwd).join(CACHE_FILE)).unwrap();
        assert!(!cache.contains("one.jsonl"));
    }

    #[tokio::test]
    async fn sessions_are_found_by_id_or_unique_prefix() {
        let root = tempfile::tempdir().unwrap();
        let manager = manager(root.path());
        let (here, there) = (root.path().join("here"), root.path().join("there"));
        std::fs::create_dir_all(&here).unwrap();
        std::fs::create_dir_all(&there).unwrap();
        write_session(&manager, &here, "abc-111", vec![user("a")]).await;
        write_session(&manager, &here, "abc-222", vec![user("b")]).await;
        write_session(&manager, &there, "xyz-999", vec![user("c")]).await;

        assert_eq!(manager.find(Some(&here), "abc-111").unwrap().id, "abc-111");
        assert_eq!(manager.find(Some(&here), "abc-2").unwrap().id, "abc-222");
        assert_eq!(manager.find(Some(&here), "xyz").unwrap().id, "xyz-999", "other projects are searched last");
        // A whole id is never taken for the beginning of another.
        write_session(&manager, &there, "abc", vec![user("d")]).await;
        assert_eq!(manager.find(Some(&here), "abc").unwrap().id, "abc", "an exact id in another project wins over prefixes here");
        let exact = manager.find(Some(&there), "abc").unwrap();
        manager.archive(&exact).unwrap();
        assert_eq!(manager.find(Some(&here), "abc-1").unwrap().id, "abc-111");
        assert_eq!(manager.find(Some(&here), "abc"), Err(FindError::Archived("abc".into())), "an archived id does not open a session that begins like it");
        std::fs::remove_file(manager.project_dir(&there).join("archive/abc.jsonl")).unwrap();
        assert!(matches!(manager.find(Some(&here), "abc"), Err(FindError::Ambiguous { .. })));
        assert_eq!(manager.find(None, "nope"), Err(FindError::NotFound("nope".into())));
        // A string that is no id and no name is refused, and the answer names what it could have
        // been. It used to be "invalid session id", which was true of the question and no help at
        // all to someone who had named a session `Payments retry`.
        assert_eq!(manager.find(None, "../etc"), Err(FindError::NotFound("../etc".into())));
        assert!(manager.session_path(&here, "a/b").is_err());
    }

    #[tokio::test]
    async fn archived_sessions_leave_the_list_and_come_back() {
        let root = tempfile::tempdir().unwrap();
        let manager = manager(root.path());
        let cwd = root.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        write_session(&manager, &cwd, "keep", vec![user("a")]).await;
        write_session(&manager, &cwd, "hide", vec![user("b")]).await;
        let hide = manager.find(Some(&cwd), "hide").unwrap();
        manager.archive(&hide).unwrap();
        assert_eq!(manager.list(&cwd).iter().map(|session| session.id.as_str()).collect::<Vec<_>>(), ["keep"]);
        let archived = manager.list_archived(&cwd);
        assert_eq!(manager.list_all_archived(), archived);
        assert_eq!(archived.len(), 1);
        assert!(archived[0].archived);
        // Nothing is replaced by a move: a file of the same name in the way stops it.
        let in_the_way = write_session(&manager, &cwd, "hide", vec![user("a newer one")]).await;
        let refused = manager.unarchive(&archived[0]).unwrap_err();
        assert!(refused.contains("there is already a file at"), "{refused}");
        assert_eq!(manager.list_archived(&cwd).len(), 1, "the archived session is where it was");
        assert!(std::fs::read_to_string(&in_the_way).unwrap().contains("a newer one"));
        std::fs::remove_file(&in_the_way).unwrap();
        manager.unarchive(&archived[0]).unwrap();
        assert_eq!(manager.list(&cwd).len(), 2);
        assert!(manager.list_archived(&cwd).is_empty());
    }

    #[tokio::test]
    async fn bringing_a_session_back_waits_for_a_write_that_is_under_way() {
        let root = tempfile::tempdir().unwrap();
        let manager = manager(root.path());
        let cwd = root.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let path = write_session(&manager, &cwd, "away", vec![user("a")]).await;
        manager.archive(&manager.find(Some(&cwd), "away").unwrap()).unwrap();
        let archived = manager.list_archived(&cwd).remove(0);
        // A session that is open somewhere writes under this lock.
        let held = JsonlSessionStorage::new(&path, None).hold().unwrap();
        let (done, outcome) = std::sync::mpsc::channel();
        let mover = std::thread::spawn({
            let manager = manager.clone();
            move || done.send(manager.unarchive(&archived)).unwrap()
        });
        assert!(outcome.recv_timeout(std::time::Duration::from_millis(300)).is_err(), "it waits while a write holds the lock");
        assert!(!path.exists(), "and has put nothing in the place of the session meanwhile");
        drop(held);
        let moved = outcome.recv_timeout(std::time::Duration::from_secs(20)).expect("it goes on once the write is done").unwrap();
        assert_eq!(moved, path);
        mover.join().unwrap();
    }

    #[test]
    fn sessions_of_the_python_version_keep_their_names_and_their_place() {
        let root = tempfile::tempdir().unwrap();
        let manager = manager(root.path());
        let cwd = root.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let directory = manager.project_dir(&cwd);
        std::fs::create_dir_all(&directory).unwrap();
        let session = |text: &str| {
            format!(
                "{{\"type\":\"session_info\",\"id\":\"i\",\"parent_id\":null,\"timestamp\":5.0,\"created_at\":5.0,\"cwd\":\"/started/here\"}}\n\
             {{\"type\":\"message\",\"id\":\"m\",\"parent_id\":\"i\",\"timestamp\":6.0,\"message\":{{\"role\":\"user\",\"content\":\"{text}\"}}}}\n"
            )
        };
        std::fs::write(directory.join("named.jsonl"), session("first words")).unwrap();
        std::fs::write(directory.join("put-away.jsonl"), session("old words")).unwrap();
        std::fs::write(directory.join("reserved.jsonl"), "").unwrap();
        let record = |id: &str, title: &str, updated: f64| {
            format!(
                "{{\"id\":\"{id}\",\"path\":\"{id}.jsonl\",\"cwd\":\"/w\",\"model\":\"m\",\"title\":\"{title}\",\"created_at\":1.0,\"updated_at\":{updated}}}\n"
            )
        };
        std::fs::write(directory.join("index.jsonl"), record("named", "An older name", 2.0) + &record("named", "Fix the parser", 3.0)).unwrap();
        std::fs::write(manager.paths.sessions_dir().join("archive.jsonl"), record("put-away", "Put away", 4.0)).unwrap();

        let listed = manager.list(&cwd);
        assert_eq!(
            listed.iter().map(|session| session.id.as_str()).collect::<Vec<_>>(),
            ["named"],
            "an empty file is not a session, an archived one is not listed"
        );
        let named = &listed[0];
        assert!(named.python_format);
        assert_eq!(named.title(), "Fix the parser", "the name the Python version keeps in its index");
        assert_eq!((named.cwd.as_deref(), named.created_at), (Some("/started/here"), 5000));
        assert_eq!(manager.python_record(&named.path).unwrap().title.as_deref(), Some("Fix the parser"));

        let archived = manager.list_archived(&cwd);
        assert_eq!(archived.iter().map(|session| (session.id.as_str(), session.title())).collect::<Vec<_>>(), [("put-away", "Put away")]);
        assert_eq!(manager.find(Some(&cwd), "put-away"), Err(FindError::Archived("put-away".into())));

        // Its files stay where its index says they are.
        let refused = manager.archive(named).unwrap_err();
        assert!(refused.contains("written by the Python version"), "{refused}");
        assert!(manager.unarchive(&archived[0]).unwrap_err().contains("bring it back with the Python version"));
        assert!(directory.join("named.jsonl").is_file() && directory.join("put-away.jsonl").is_file());
        assert!(manager.exists("reserved"), "a reserved id is taken all the same");
    }

    #[tokio::test]
    async fn a_renamed_session_is_listed_by_its_new_name_and_still_holds_its_conversation() {
        let root = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
        let cwd = root.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap_or_else(|error| panic!("{error}"));
        let manager = manager(root.path());
        manager.session_path(&cwd, "renamed").unwrap_or_else(|error| panic!("{error}"));
        write_session(&manager, &cwd, "renamed", vec![user("the work"), SessionEntry::name_kind("an old name")]).await;

        let info = manager.find(Some(&cwd), "renamed").unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(info.name.as_deref(), Some("an old name"), "the fixture did not start named");

        let said = manager.rename(&info, "Payments   retry").await.unwrap_or_else(|error| panic!("{error}"));
        // The name is normalized the way `/name` normalizes it, and answered back normalized, so the
        // command can say what was stored rather than what was typed.
        assert_eq!(said, "Payments retry");
        let again = manager.find(Some(&cwd), "renamed").unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(again.name.as_deref(), Some("Payments retry"), "{again:?}");
        // A rename adds one line and loses none: the same conversation, the same id, one message.
        assert_eq!(again.message_count, info.message_count, "{again:?} vs {info:?}");
        assert_eq!(again.id, "renamed");
        assert!(!again.python_format, "a session this version wrote is still one of them");

        // An empty name is refused rather than written, because it would clear the name and say nothing.
        assert!(manager.rename(&again, "   ").await.is_err());
    }

    #[tokio::test]
    async fn a_session_is_found_by_the_name_it_was_given() {
        let root = tempfile::tempdir().unwrap();
        let manager = manager(root.path());
        let here = root.path().join("here");
        let there = root.path().join("there");
        for directory in [&here, &there] {
            std::fs::create_dir_all(directory).unwrap();
        }
        write_session(&manager, &here, "abc-111", vec![SessionEntry::name_kind("Payments retry")]).await;
        write_session(&manager, &here, "abc-222", vec![SessionEntry::name_kind("Nightly sweep")]).await;
        write_session(&manager, &there, "xyz-999", vec![SessionEntry::name_kind("Rate limiter")]).await;

        // A name holds a space, which no id can: it is the thing a person remembers.
        assert_eq!(manager.find(Some(&here), "Payments retry").unwrap().id, "abc-111");
        // What is typed is read as the name was stored: collapsed whitespace, case ignored.
        assert_eq!(manager.find(Some(&here), "  payments   RETRY ").unwrap().id, "abc-111");
        // Another project's name opens, once this project's ids and names are done with.
        assert_eq!(manager.find(Some(&here), "Rate limiter").unwrap().id, "xyz-999");
        // A name never displaces an id. `abc-222` is both, and is answered as an id.
        assert_eq!(manager.find(Some(&here), "abc-222").unwrap().id, "abc-222");
        // Nothing matches: the refusal says what it tried.
        assert_eq!(manager.find(Some(&here), "nothing called this"), Err(FindError::NotFound("nothing called this".into())));
    }

    /// Set when a session file was last changed. The listing's "newest" is the file's modification
    /// time, so a test about order says what the order is instead of hoping two writes were slow
    /// enough to be told apart.
    fn set_mtime(path: &Path, when: std::time::SystemTime) {
        let file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        file.set_modified(when).unwrap();
    }

    /// A moment a session file can be aged to.
    fn minutes_ago(minutes: u64) -> std::time::SystemTime {
        std::time::SystemTime::now() - std::time::Duration::from_secs(minutes * 60)
    }

    #[tokio::test]
    async fn two_sessions_with_one_name_are_decided_by_the_person_and_not_by_the_clock() {
        let root = tempfile::tempdir().unwrap();
        let manager = manager(root.path());
        let here = root.path().join("here");
        std::fs::create_dir_all(&here).unwrap();
        let first = write_session(&manager, &here, "aaa-1", vec![SessionEntry::name_kind("Tidy up")]).await;
        let second = write_session(&manager, &here, "bbb-2", vec![SessionEntry::name_kind("tidy   up")]).await;
        // Written back to back, both files can carry the same modification time — the listing
        // resolves that by id, which is how `ubuntu-latest` came to answer this the other way
        // round. So the ages are said here, and the tie is tested on its own below.
        set_mtime(&first, minutes_ago(2));
        set_mtime(&second, minutes_ago(1));

        // The newest would be the easy guess and the wrong one: a name that fits two sessions is
        // answered with both ids, newest first as the listing has them, which is how an ambiguous id prefix is answered.
        assert_eq!(
            manager.find(Some(&here), "Tidy up"),
            Err(FindError::AmbiguousName { name: "tidy up".into(), matches: vec!["bbb-2".into(), "aaa-1".into()] })
        );

        // One millisecond apart is not enough to tell a person which conversation they meant, and
        // the code does not pretend to: with the ages equal the ids decide, in the same order every
        // time, so an ambiguous name never shuffles between two runs.
        let equal = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        set_mtime(&first, equal);
        set_mtime(&second, equal);
        assert_eq!(
            manager.find(Some(&here), "Tidy up"),
            Err(FindError::AmbiguousName { name: "tidy up".into(), matches: vec!["aaa-1".into(), "bbb-2".into()] })
        );
    }

    #[tokio::test]
    async fn a_file_that_holds_nothing_is_found_by_the_check_and_not_by_the_list() {
        let root = tempfile::tempdir().unwrap();
        let manager = manager(root.path());
        let cwd = root.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let directory = manager.project_dir(&cwd);
        write_session(&manager, &cwd, "good", vec![SessionEntry::name_kind("kept")]).await;
        // A write that died before anything landed, or a file emptied by hand: the listing's answer
        // is that there is no session here, which is true of the list and false of the folder.
        std::fs::write(directory.join("blank.jsonl"), "").unwrap();

        let files = manager.session_files();
        assert_eq!(files.len(), 2, "the folder holds two session-shaped files: {files:?}");
        assert_eq!(manager.list(&cwd).iter().map(|session| session.id.as_str()).collect::<Vec<_>>(), ["good"], "and the listing shows one");

        let health = check_sessions(&files);
        assert_eq!((health.files, health.unread, health.empty), (2, 0, 1), "{health:?}");
        assert!(health.has_problems());
        assert_eq!(health.named, ["blank"]);
    }

    #[tokio::test]
    async fn a_file_that_will_not_open_is_counted_as_one_that_will_not_open() {
        let root = tempfile::tempdir().unwrap();
        let manager = manager(root.path());
        let directory = manager.project_dir(&root.path().join("project"));
        std::fs::create_dir_all(&directory).unwrap();
        // The listing is taken from a read of the folder, so the file it names can be gone by the
        // time the check gets to it. That is reported rather than dropping the count.
        let health = check_sessions(&[directory.join("gone.jsonl")]);
        assert_eq!((health.files, health.unread, health.empty), (1, 1, 0), "{health:?}");
        assert!(health.has_problems());
        assert_eq!(health.named, ["gone"]);
    }

    #[tokio::test]
    async fn lines_that_are_not_entries_are_counted_but_are_not_a_problem() {
        let root = tempfile::tempdir().unwrap();
        let manager = manager(root.path());
        let cwd = root.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        write_session(&manager, &cwd, "torn", vec![SessionEntry::name_kind("kept")]).await;
        let path = manager.session_path(&cwd, "torn").unwrap();
        // One line of an interrupted write after the real entries. The reader skips it and keeps the
        // session, so this is said and not counted as damage.
        use std::io::Write;
        writeln!(std::fs::OpenOptions::new().append(true).open(&path).unwrap(), "{{\"id\":\"half\",\"type\":\"messag").unwrap();

        let health = check_sessions(&manager.session_files());
        assert_eq!((health.files, health.empty, health.unread), (1, 0, 0), "{health:?}");
        assert_eq!((health.lines_skipped, health.files_with_skipped), (1, 1), "{health:?}");
        assert!(!health.has_problems(), "a skipped line is what the reader is built to skip");
        assert!(health.named.is_empty(), "nothing here deserves a name: {:?}", health.named);
    }

    #[tokio::test]
    async fn only_the_worst_few_sessions_are_named() {
        let root = tempfile::tempdir().unwrap();
        let manager = manager(root.path());
        let cwd = root.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let directory = manager.project_dir(&cwd);
        std::fs::create_dir_all(&directory).unwrap();
        for index in 0..6 {
            std::fs::write(directory.join(format!("blank{index}.jsonl")), "").unwrap();
        }
        let health = check_sessions(&manager.session_files());
        assert_eq!(health.files, 6);
        assert_eq!(health.empty, 6);
        assert_eq!(health.named, ["blank0", "blank1", "blank2"], "a count with three names to start from, not a page");
    }

    #[tokio::test]
    async fn an_index_of_sessions_is_not_a_session_and_a_lock_is_not_either() {
        let root = tempfile::tempdir().unwrap();
        let manager = manager(root.path());
        let cwd = root.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let directory = manager.project_dir(&cwd);
        write_session(&manager, &cwd, "good", vec![SessionEntry::name_kind("kept")]).await;
        // The Python version's list of its sessions, and a lock file left beside a session, are both
        // `.jsonl`-shaped or dot-prefixed things in the folder. Counting them would be doctor
        // reporting damage that is just the shape of the directory.
        std::fs::write(directory.join("index.jsonl"), "{\"id\":\"py-1\",\"path\":\"py-1.jsonl\"}\n").unwrap();
        std::fs::write(directory.join(".good.jsonl.lock"), "").unwrap();

        let files = manager.session_files();
        assert_eq!(files.len(), 1, "only the session itself: {files:?}");
        assert!(!check_sessions(&files).has_problems());
    }

    #[test]
    fn names_and_ids_are_normalized_and_checked() {
        assert_eq!(normalize_session_name("  a\n b\t c  "), "a b c");
        assert_eq!(normalize_session_name(&"x".repeat(200)).len(), MAX_NAME_CHARS);
        assert!(validate_session_id(&new_session_id()).is_ok());
        for bad in ["", ".hidden", "a b", "a/b", "é"] {
            assert!(validate_session_id(bad).is_err(), "{bad}");
        }
        assert_eq!(entry_type(r#"{"id":"1","type":"message","message":{"content":[{"type":"text"}]}}"#), Some("message"));
        assert_eq!(entry_type(r#"{"type": "session_info", "id": "1"}"#), Some("session_info"));
    }

    #[test]
    fn age_is_the_last_change_and_the_boundary_belongs_to_the_young_side() {
        const DAY: i64 = 86_400_000;
        let now = 1_700_000_000_000;
        let aged = |id: &str, updated_at| SessionInfo { id: id.to_owned(), updated_at, ..session_info() };
        let sessions = [aged("fresh", now), aged("exactly", now - 3 * DAY), aged("older", now - 3 * DAY - 1), aged("ancient", now - 40 * DAY)];
        let old = |days| older_than(&sessions, days, now).into_iter().map(|session| session.id.clone()).collect::<Vec<_>>();
        assert_eq!(old(3), ["older", "ancient"], "three whole days is not yet older than three days");
        assert_eq!(old(39), ["ancient"], "the boundary belongs to the young side whatever it is");
        assert!(old(40).is_empty(), "a session exactly 40 days old is not older than 40 days");
        // A count that is not a count of days asks for nothing, rather than for everything: this
        // feeds a delete, and the safe answer to a nonsense question is the small one.
        assert!(old(0).is_empty() && old(-1).is_empty());
        // A number no machine can hold stays on the safe side instead of wrapping.
        assert!(old(i64::MAX).is_empty());
    }
}
