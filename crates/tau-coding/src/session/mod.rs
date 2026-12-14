//! The coding session: an agent harness inside its coding environment.
//!
//! `AgentHarness` (in `tau-agent`) owns the agent's memory and runs it. `CodingSession` owns
//! everything around that: the session file, the model and its settings, the tools, project
//! instructions, skills, extensions, compaction, and the events frontends listen to.
//!
//! A `CodingSession` is a cheap handle; clones share one session. Every method takes `&self`,
//! so a frontend can cancel, queue messages or read state while a run is in flight.

mod commands;
mod extension_session;
pub(crate) mod later;
mod lifecycle;
mod local;
mod model;
mod model_inventory;
mod persistence;
mod resources;
pub(crate) mod run;
mod telling;
mod tree;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, Weak};
use std::time::Duration;

use tau_agent::session::{
    EntryKind, InMemorySessionStorage, JsonlSessionStorage, Leaf, SessionEntry, SessionHeader, SessionState, SessionStorage, detach_missing_parents,
};
use tau_agent::{AgentHarness, AgentHarnessConfig, AgentMessage, AgentTool, QueuedMessages};
use tau_ai::providers::huggingface::HuggingFaceRoute;
use tau_ai::{CancellationToken, ModelProvider, RuntimeModelLimits};
use tokio::sync::mpsc;

use crate::catalog::{Catalog, ProviderEntry};
use crate::config::Config;
use crate::context_window::{CompactionBudget, ContextUsage, DEFAULT_CONTEXT_WINDOW_TOKENS, estimate_context_usage};
use crate::credentials::CredentialStore;
use crate::events::{NoticeLevel, SessionEvent, SessionStartReason};
use crate::extensions::{Extension, ExtensionCommand, ExtensionContext, NamedExtension, NoUi, Registrations, UiBridge, name_extensions, register_extensions};
use crate::fsutil::FileLock;
use crate::paths::TauPaths;
use crate::prompt_templates::PromptTemplate;
use crate::resources::{ResourceDiagnostic, ResourceError, Severity};
use crate::session_manager::{FindError, SessionManager, new_session_id, normalize_session_name, validate_chosen_session_id};
use crate::skills::Skill;
use crate::state::{ModelRef, State};
use crate::system_prompt::{DocsPaths, SystemPrompt};
use crate::thinking::ThinkingLevel;
use crate::tools::{ImageSupport, ToolEnv};
use crate::trust::{ProtectedResources, TrustOptions, TrustPrompt, TrustResolution, TrustSource, TrustStore, format_trust_diagnostic, resolve_trust};

pub use extension_session::{ExtensionEvents, ExtensionSession, SessionHandle};
use lifecycle::{CallbackKind, Callbacks};
pub use lifecycle::{CloseError, CloseReport};
pub use model::ModelChoice;
pub use resources::{ReloadSummary, SessionResources};
pub use run::{PromptOptions, PromptOutcome, StreamingBehavior, Submission, TerminalCommandResult};
use telling::Telling;
pub use tree::{BranchResult, TreeRow};
pub(crate) use tree::{layout as tree_layout, title as tree_entry_title};

/// Why a session operation failed.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    /// The session cannot be set up as asked: provider, model, credentials, configuration.
    #[error("{0}")]
    Setup(String),
    /// The agent is running and the operation needs it idle.
    #[error("{0}")]
    Busy(String),
    #[error("{0}")]
    Invalid(String),
    #[error("This session has closed.")]
    Closed,
    #[error(transparent)]
    Storage(#[from] tau_agent::session::SessionError),
    #[error(transparent)]
    Resource(#[from] ResourceError),
    #[error(transparent)]
    Find(#[from] FindError),
}

/// Which session to open.
#[derive(Debug, Clone, Default)]
pub enum SessionTarget {
    /// A new session. Its file appears with its first message.
    #[default]
    New,
    /// The project's most recent session, or a new one when it has none.
    Continue,
    /// A session by id or unique id prefix, from this project or any other.
    Resume(String),
    /// A session file at any path.
    File(PathBuf),
    /// A session that is never written to disk.
    Ephemeral,
}

/// Everything a session is opened with.
#[derive(Clone)]
pub struct SessionOptions {
    pub paths: TauPaths,
    pub cwd: PathBuf,
    pub config: Config,
    pub catalog: Catalog,
    /// Read this home's public model cache and let a frontend refresh it. `load` opts in;
    /// applications that construct their own catalog are left in control of it.
    pub use_public_model_cache: bool,
    pub target: SessionTarget,
    /// The id for a new session, for a caller that needs to know it beforehand. Opening fails
    /// if a session with this id exists; the session's file is created at once to hold the id.
    pub session_id: Option<String>,
    /// The provider to use, overriding what the session or the user's state remembers.
    pub provider: Option<String>,
    /// The model to use: `model` or `provider/model`.
    pub model: Option<String>,
    /// The thinking level to start with. It must be one the model has.
    pub thinking: Option<ThinkingLevel>,
    /// Replaces Tau's system prompt and any `SYSTEM.md`.
    pub system_prompt: Option<String>,
    /// Added after the system prompt and any `APPEND_SYSTEM.md`.
    pub append_system_prompt: Option<String>,
    /// Mount this harness directory: its prompt, guardrails, memory, tool guidance, skills,
    /// scripts and plugin declarations become what the session runs with. See
    /// [`harness`](crate::harness).
    pub harness: Option<PathBuf>,
    /// Replaces the built-in tools. Extension tools are still added.
    pub tools: Option<Vec<AgentTool>>,
    /// When set, only tools with these names are kept, wherever they come from.
    pub allowed_tools: Option<Vec<String>>,
    pub skills_enabled: bool,
    /// Whether `AGENTS.md` instruction files are read.
    pub context_files_enabled: bool,
    /// Trust the project's own files for this run (`Some(true)`), or not (`Some(false)`).
    /// It is a decision about the project the session opens in. A session of another
    /// project that the run goes on to is decided on its own.
    /// Names of extensions not to use for this session, added to what the configuration says.
    pub extensions_off: Vec<String>,
    /// Names to use and no others, from `--only-extension`. The settings files have their own
    /// copies of this in `[extensions]`; both narrow, and neither can add.
    pub extensions_only: Vec<String>,
    pub trust_override: Option<bool>,
    /// Asks the user about an unknown project. Without it, an unknown project is not trusted.
    pub trust_prompt: Option<Arc<dyn TrustPrompt>>,
    pub extensions: Vec<Arc<dyn Extension>>,
    /// Use this provider instead of building one from the catalog entry: for tests and for
    /// applications that manage their own transport.
    pub provider_override: Option<Arc<dyn ModelProvider>>,
    /// Use this storage instead of a file under `~/.tau/sessions`.
    pub storage: Option<Arc<dyn SessionStorage>>,
    pub ui: Arc<dyn UiBridge>,
    /// Where Tau's own documentation is, so the agent can answer questions about Tau.
    pub docs: Option<DocsPaths>,
    pub max_turns: Option<u32>,
    /// Problems found while loading the configuration, shown with the other diagnostics.
    pub diagnostics: Vec<ResourceDiagnostic>,
}

impl std::fmt::Debug for SessionOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionOptions")
            .field("cwd", &self.cwd)
            .field("target", &self.target)
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("extension_count", &self.extensions.len())
            .finish_non_exhaustive()
    }
}

impl SessionOptions {
    /// Options from explicit parts, with everything else at its default.
    pub fn new(paths: TauPaths, cwd: impl Into<PathBuf>, config: Config, catalog: Catalog) -> Self {
        Self {
            paths,
            cwd: cwd.into(),
            config,
            catalog,
            use_public_model_cache: false,
            target: SessionTarget::New,
            session_id: None,
            provider: None,
            model: None,
            thinking: None,
            system_prompt: None,
            append_system_prompt: None,
            harness: None,
            tools: None,
            allowed_tools: None,
            skills_enabled: true,
            context_files_enabled: true,
            extensions_off: Vec::new(),
            extensions_only: Vec::new(),
            trust_override: None,
            trust_prompt: None,
            extensions: Vec::new(),
            provider_override: None,
            storage: None,
            ui: Arc::new(NoUi),
            docs: None,
            max_turns: None,
            diagnostics: Vec::new(),
        }
    }

    /// Options for `cwd` from the user's `config.toml` and the built-in catalog.
    pub fn load(paths: TauPaths, cwd: impl Into<PathBuf>) -> Result<Self, SessionError> {
        let (config, diagnostics) = Config::load(&paths.config_file()).map_err(|error| SessionError::Setup(error.0))?;
        let catalog =
            Catalog::builtin().and_then(|catalog| catalog.with_user_tables(config.providers.clone())).map_err(|error| SessionError::Setup(error.0))?;
        let catalog = crate::managed_providers::with_managed_providers(catalog, &paths);
        Ok(Self { diagnostics, use_public_model_cache: true, ..Self::new(paths, cwd, config, catalog) })
    }
}

/// The model a session talks to and how.
#[derive(Debug, Clone)]
pub(crate) struct Selection {
    pub entry: ProviderEntry,
    pub model: String,
    /// `None` when the model has no thinking levels.
    pub thinking: Option<ThinkingLevel>,
}

impl Selection {
    pub fn model_ref(&self) -> ModelRef {
        ModelRef::new(&self.entry.name, &self.model)
    }
}

/// The mutable heart of a session. Guarded by a plain mutex that is never held across an await.
pub(crate) struct Core {
    pub storage: Arc<dyn SessionStorage>,
    pub imported_from: Option<PathBuf>,
    pub header: SessionHeader,
    /// Every entry of the session, in file order.
    pub entries: Vec<SessionEntry>,
    /// The replay of the active branch.
    pub state: SessionState,
    /// The tip new entries are added under.
    pub leaf_id: Option<String>,
    /// Entries not yet in storage, oldest first.
    pub unwritten: Vec<SessionEntry>,
    /// Whether storage holds anything of this session yet.
    pub materialized: bool,
    /// A write was started, but storage has not yet confirmed the pending entries.
    pub owes_entries: bool,
    pub storage_warned: bool,
    pub catalog: Catalog,
    pub public_models: Option<crate::catalog_refresh::Cache>,
    pub codex_models: Option<model_inventory::AccountModels>,
    pub registrations: Registrations,
    pub selection: Selection,
    pub huggingface_route: Option<HuggingFaceRoute>,
    pub resources: SessionResources,
    pub system: SystemPrompt,
    pub tools: Vec<AgentTool>,
    /// The extension each extension tool came from, by tool name.
    pub tool_sources: BTreeMap<String, String>,
    pub trust: (ProtectedResources, TrustResolution),
    /// What was decided about the project for this run only: a flag, or an answer that was
    /// not saved. It stands until the user decides with `/trust`.
    pub run_trust: Option<bool>,
    /// Limits the provider reported for a model.
    pub limits: Option<(ModelRef, RuntimeModelLimits)>,
    pub limits_error: Option<String>,
    pub auto_compact: bool,
    pub usage_cache: Option<ContextUsage>,
    /// Diagnostics that do not come from loading resources: configuration, trust, extensions.
    pub diagnostics: Vec<ResourceDiagnostic>,
}

impl Core {
    /// Replay the active branch again after the entries changed.
    pub fn refresh_state(&mut self) -> Result<(), String> {
        let leaf = self.leaf_id.as_deref().map_or(Leaf::Root, Leaf::Entry);
        self.state = SessionState::from_entries(&self.entries, leaf).map_err(|error| error.to_string())?;
        self.usage_cache = None;
        Ok(())
    }
}

/// What the session tracks about the run in flight.
#[derive(Default)]
pub(crate) struct RunState {
    pub active: bool,
    pub signal: CancellationToken,
    /// The error of a response that failed because the context was too large.
    pub overflow: Option<String>,
    /// The failure of the newest response of the run, if it failed.
    pub failure: Option<String>,
    /// The recovery run after an oversized context has been used up.
    pub retried: bool,
    /// `auto_retry_start` was said, and `auto_retry_end` not yet.
    pub retrying: bool,
    /// An automatic compaction failed; do not try again during this run.
    pub compaction_failed: bool,
    /// The request that is finding a name for the session.
    naming: Option<run::Naming>,
    /// The cancel signals of the shell commands the user is running, each with the number
    /// it was started under.
    pub terminal: Vec<(u64, CancellationToken)>,
    /// The number of the shell command that was started last.
    pub terminal_count: u64,
    /// The user has been told where failed requests are logged.
    pub log_mentioned: bool,
}

impl RunState {
    /// Begin the state of a new run. A shell command the user is running is no part of a
    /// run: its cancel signal stays.
    pub(crate) fn begin(&mut self) {
        let (terminal, terminal_count) = (std::mem::take(&mut self.terminal), self.terminal_count);
        *self = Self { active: true, terminal, terminal_count, ..Self::default() };
    }
}

/// How long an extension has for `agent_settled` before the session goes on without it.
pub const SETTLED_GRACE: Duration = Duration::from_secs(3);
/// How long the model has for a session name once the run has ended, before the session is
/// named by its first words.
pub const NAMING_GRACE: Duration = Duration::from_secs(20);

/// How long the session waits for others before it goes on.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Graces {
    /// For each extension that is being told that a run settled.
    pub settled: Duration,
    /// For the model that is asked for a session name, once the run has ended.
    pub naming: Duration,
}

impl Default for Graces {
    fn default() -> Self {
        Self { settled: SETTLED_GRACE, naming: NAMING_GRACE }
    }
}

pub(crate) struct Shared {
    pub options: SessionOptions,
    pub extensions: Vec<NamedExtension>,
    pub cwd: PathBuf,
    /// What this run had decided about projects, for the run only, when this session
    /// opened: by a flag, or by an answer that was not saved. What stands for this session's
    /// own project now is `Core::run_trust`, which `/trust` ends.
    pub run_decisions: BTreeMap<PathBuf, bool>,
    pub harness: AgentHarness,
    pub tool_env: ToolEnv,
    pub manager: SessionManager,
    pub credentials: CredentialStore,
    pub trust_store: TrustStore,
    pub core: Mutex<Core>,
    pub run: Mutex<RunState>,
    /// Serializes storage writes so the file keeps the order of the entries in memory.
    pub write_lock: tokio::sync::Mutex<()>,
    /// Who listens. `None` once the session has said `session_shutdown`: nothing follows it.
    subscribers: Mutex<Option<Vec<mpsc::UnboundedSender<SessionEvent>>>>,
    /// How often each extension has panicked in a hook, by name.
    pub extension_failures: Mutex<BTreeMap<String, u32>>,
    pub ui: RwLock<Arc<dyn UiBridge>>,
    pub idle: tokio::sync::Notify,
    pub closed: AtomicBool,
    close_requested: CancellationToken,
    local_operation: tokio::sync::Mutex<()>,
    close_result: Mutex<Option<Result<CloseReport, CloseError>>>,
    callbacks: Mutex<Callbacks>,
    /// The tellings of `agent_settled` that are under way and that the session waits for.
    tellings: Mutex<Vec<Arc<Telling>>>,
    pub graces: Mutex<Graces>,
    /// The queued messages frontends were told about last: steering, then follow-ups.
    pub queue_told: Mutex<(Vec<String>, Vec<String>)>,
    /// Held by whoever is saying what is queued, so that two tellings cannot cross.
    pub queue_telling: tokio::sync::Mutex<()>,
    /// The queue may have changed since it was last looked at for a telling.
    pub queue_changed: AtomicBool,
    /// Prompts handed in with `/later`, oldest first. The queue that runs when the session is
    /// quiet, and that outlives a close because every change to it is written to the session file.
    pub later: Mutex<VecDeque<later::LaterPrompt>>,
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The events of a session, in order. Dropping it unsubscribes.
#[derive(Debug)]
pub struct SessionEvents {
    receiver: mpsc::UnboundedReceiver<SessionEvent>,
}

impl SessionEvents {
    /// The next event. `None` once the session is gone.
    pub async fn recv(&mut self) -> Option<SessionEvent> {
        self.receiver.recv().await
    }

    /// An event that is already waiting.
    pub fn try_recv(&mut self) -> Option<SessionEvent> {
        self.receiver.try_recv().ok()
    }

    /// Read events up to and including the next `agent_settled`.
    pub async fn until_settled(&mut self) -> Vec<SessionEvent> {
        let mut events = Vec::new();
        while let Some(event) = self.recv().await {
            let settled = matches!(event, SessionEvent::AgentSettled);
            events.push(event);
            if settled {
                break;
            }
        }
        events
    }
}

impl futures_core::Stream for SessionEvents {
    type Item = SessionEvent;

    fn poll_next(mut self: std::pin::Pin<&mut Self>, context: &mut std::task::Context<'_>) -> std::task::Poll<Option<SessionEvent>> {
        self.receiver.poll_recv(context)
    }
}

/// A coding session. See the module documentation.
#[derive(Clone)]
pub struct CodingSession {
    pub(crate) shared: Arc<Shared>,
}

impl std::fmt::Debug for CodingSession {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let core = self.core();
        formatter
            .debug_struct("CodingSession")
            .field("session_id", &core.header.id)
            .field("cwd", &self.shared.cwd)
            .field("model", &core.selection.model_ref().key())
            .field("entries", &core.entries.len())
            .finish_non_exhaustive()
    }
}

/// Where a session's entries come from.
struct Opened {
    storage: Arc<dyn SessionStorage>,
    imported_from: Option<PathBuf>,
    header: SessionHeader,
    entries: Vec<SessionEntry>,
    materialized: bool,
    cwd: PathBuf,
    notes: Vec<ResourceDiagnostic>,
    /// The file to create once the session is sure to open: for an id the caller chose.
    reservation: Option<JsonlSessionStorage>,
    /// Entries that are part of the session and not yet in its file.
    pending: Vec<SessionEntry>,
}

fn canonical_directory(path: &Path) -> Result<PathBuf, SessionError> {
    let resolved = path.canonicalize().map_err(|error| SessionError::Setup(format!("Could not open {}: {error}", path.display())))?;
    if !resolved.is_dir() {
        return Err(SessionError::Setup(format!("Not a directory: {}", resolved.display())));
    }
    // The plain spelling of a resolved path, because what this returns is recorded in the
    // session's header: the working directory is shown in listings and exports, and it names
    // which project a session belongs to. On Windows the resolved spelling carries a `\\?\\` the
    // Python version never writes, and a session recorded that way is a session whose own
    // directory reads as another project's.
    Ok(crate::fsutil::plain_path(&resolved))
}

fn id_taken(session_id: &str) -> SessionError {
    SessionError::Invalid(format!("A session with the id {session_id} already exists."))
}

/// A new session whose id the caller chose. Its file is created at the end of opening, when
/// nothing else can fail, so that a session that could not be opened does not use up the id.
/// With the caller's own storage the id is used as it is: what else is in that storage is
/// the caller's to know.
fn chosen_id(options: &SessionOptions, manager: &SessionManager, cwd: PathBuf, session_id: &str) -> Result<Opened, SessionError> {
    validate_chosen_session_id(session_id).map_err(SessionError::Invalid)?;
    // The Python version keeps this name for the session it calls a project's default.
    let project = manager.project_dir(&cwd).file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    if session_id.eq_ignore_ascii_case(&format!("default-{project}")) {
        return Err(SessionError::Invalid(format!("Invalid session id: {session_id:?}. That name is reserved.")));
    }
    let header = SessionHeader::new(session_id, Some(cwd.display().to_string()));
    let (storage, reservation): (Arc<dyn SessionStorage>, Option<JsonlSessionStorage>) = match &options.storage {
        Some(storage) => (Arc::clone(storage), None),
        None => {
            if manager.exists(session_id) {
                return Err(id_taken(session_id));
            }
            let file = JsonlSessionStorage::new(manager.session_path(&cwd, session_id)?, Some(header.clone()));
            (Arc::new(file.clone()), Some(file))
        }
    };
    Ok(Opened { storage, imported_from: None, header, entries: Vec::new(), materialized: false, cwd, notes: Vec::new(), reservation, pending: Vec::new() })
}

async fn open_target(options: &SessionOptions, manager: &SessionManager, cwd: PathBuf) -> Result<Opened, SessionError> {
    let fresh = |cwd: PathBuf, storage: Option<Arc<dyn SessionStorage>>| -> Result<Opened, SessionError> {
        let session_id = new_session_id();
        let header = SessionHeader::new(&session_id, Some(cwd.display().to_string()));
        let storage = match storage {
            Some(storage) => storage,
            None => Arc::new(JsonlSessionStorage::new(manager.session_path(&cwd, &session_id)?, Some(header.clone()))),
        };
        Ok(Opened {
            storage,
            imported_from: None,
            header,
            entries: Vec::new(),
            materialized: false,
            cwd,
            notes: Vec::new(),
            reservation: None,
            pending: Vec::new(),
        })
    };
    let existing = |path: PathBuf, cwd: PathBuf| async move {
        let storage: Arc<dyn SessionStorage> = Arc::new(JsonlSessionStorage::new(&path, None));
        let read = storage.read().await?;
        // A file with neither a header nor an entry is not a session: it may be any file, or
        // one the Python version has reserved and will write to. It is not opened, because a
        // session that is opened is written to.
        if read.header.is_none() && read.entries.is_empty() {
            return Err(SessionError::Setup(format!("{} is not a session file: there is no session entry in it.", path.display())));
        }
        let mut notes = Vec::new();
        if let Some(first) = read.skipped.first() {
            let message = format!("{} line(s) of the session file were left out, the first at line {}: {}", read.skipped.len(), first.line, first.reason);
            notes.push(ResourceDiagnostic::new("session", Severity::Warning, message).at(&path));
        }
        let session_id = read.header.as_ref().map_or_else(|| crate::session_manager::id_of_file(&path), |header| header.id.clone());
        // This version writes a header line first. A file with entries and no header is one of
        // the Python version, which says where it was started in its first entry and keeps
        // its name in an index beside the file.
        let foreign = read.header.is_none();
        let record = if foreign { manager.python_record(&path) } else { None };
        let started_in = match &read.header {
            Some(header) => header.cwd.clone(),
            None => {
                let from_file = read.entries.iter().find_map(|entry| match &entry.kind {
                    EntryKind::SessionInfo { cwd, .. } => cwd.clone(),
                    _ => None,
                });
                from_file.or_else(|| record.as_ref().and_then(|record| record.cwd.clone()))
            }
        };
        // A session works in the directory it was started in, when that still exists. Resolved,
        // and then in the plain spelling, because this becomes the session's working directory:
        // recorded in its header, shown as where it happened, and matched against the trust
        // decision for the project. Left in the resolved spelling on Windows it is the same
        // directory under a name nothing else uses, and a session resumed from a file silently
        // belongs to no project -- no saved decision matches it, and its AGENTS.md is not loaded.
        let recorded = started_in.map(PathBuf::from).and_then(|path| path.canonicalize().ok()).map(|path| crate::fsutil::plain_path(&path));
        let cwd = match recorded.filter(|recorded| recorded.is_dir() && *recorded != cwd) {
            Some(recorded) => {
                // Worth saying out loud: the tools will run somewhere other than where Tau was started.
                let message = format!("This session belongs to {}; working there.", recorded.display());
                notes.push(ResourceDiagnostic::new("session", Severity::Warning, message));
                recorded
            }
            None => cwd,
        };
        let mut entries = read.entries;
        detach_missing_parents(&mut entries);
        if foreign {
            // The Python version cannot read what this version appends. Its file is left as it
            // is, and the session continues in a copy that is written with the first new entry.
            let copy_id = new_session_id();
            let mut header = SessionHeader::new(&copy_id, Some(cwd.display().to_string()));
            header.parent_session = Some(session_id.clone());
            let copy: Arc<dyn SessionStorage> = Arc::new(JsonlSessionStorage::new(manager.session_path(&cwd, &copy_id)?, Some(header.clone())));
            let message = format!(
                "Session {session_id} was written by the Python version of Tau. It continues here as a copy, {copy_id}; the original is left as it is."
            );
            notes.push(ResourceDiagnostic::new("session", Severity::Warning, message));
            // The copy has no index beside it, so the name goes into the copy itself.
            let named = entries.iter().any(|entry| matches!(&entry.kind, EntryKind::SessionInfo { name: Some(_), .. }));
            let title = record.and_then(|record| record.title).map(|title| normalize_session_name(&title)).filter(|title| !title.is_empty());
            if let (false, Some(title)) = (named, title) {
                let tip = entries.iter().rev().find(|entry| !matches!(entry.kind, EntryKind::Leaf { .. })).map(|entry| entry.id.clone());
                entries.push(SessionEntry::new(tip, SessionEntry::name_kind(title)));
            }
            return Ok(Opened {
                storage: copy,
                imported_from: Some(path),
                header,
                entries: entries.clone(),
                materialized: false,
                cwd,
                notes,
                reservation: None,
                pending: entries,
            });
        }
        let header = read.header.ok_or_else(|| SessionError::Setup("The session header is missing.".to_owned()))?;
        Ok::<Opened, SessionError>(Opened {
            storage,
            imported_from: None,
            header,
            entries,
            materialized: true,
            cwd,
            notes,
            reservation: None,
            pending: Vec::new(),
        })
    };

    if let Some(storage) = &options.storage {
        let read = storage.read().await?;
        if read.entries.is_empty() {
            return match (&options.session_id, read.header) {
                (Some(id), _) => chosen_id(options, manager, cwd, id),
                (None, Some(header)) => {
                    let mut opened = fresh(cwd, Some(Arc::clone(storage)))?;
                    opened.header = header;
                    Ok(opened)
                }
                (None, None) => fresh(cwd, Some(Arc::clone(storage))),
            };
        }
        if options.session_id.is_some() {
            return Err(SessionError::Invalid("An id can be chosen for a new session only, and this storage already holds a session.".to_owned()));
        }
        let header = read.header.unwrap_or_else(|| {
            let mut header = SessionHeader::new(new_session_id(), Some(cwd.display().to_string()));
            if let Some(first) = read.entries.first() {
                header.created_at = first.timestamp;
            }
            header
        });
        let mut entries = read.entries;
        // A storage that kept part of a batch whose append failed holds that part twice once
        // the batch has been written again. The first of each stands.
        let mut ids = std::collections::HashSet::new();
        entries.retain(|entry| ids.insert(entry.id.clone()));
        detach_missing_parents(&mut entries);
        return Ok(Opened {
            storage: Arc::clone(storage),
            imported_from: None,
            header,
            entries,
            materialized: true,
            cwd,
            notes: Vec::new(),
            reservation: None,
            pending: Vec::new(),
        });
    }
    match (&options.target, &options.session_id) {
        (SessionTarget::New, Some(id)) => chosen_id(options, manager, cwd, id),
        // Nothing holds the id of a session that is kept in memory, so nothing could refuse
        // a second one with the same id.
        (SessionTarget::Ephemeral, Some(_)) => {
            Err(SessionError::Invalid("An id can be chosen only for a session that is saved, and this one is kept in memory.".to_owned()))
        }
        (_, Some(_)) => Err(SessionError::Invalid("An id can be chosen for a new session only, not for one that is resumed or continued.".to_owned())),
        (SessionTarget::New, None) => fresh(cwd, None),
        (SessionTarget::Ephemeral, None) => {
            let storage: Arc<dyn SessionStorage> = Arc::new(InMemorySessionStorage::default());
            fresh(cwd, Some(storage))
        }
        (SessionTarget::Continue, None) => match manager.latest(&cwd) {
            Some(latest) => existing(latest.path, cwd).await,
            None => fresh(cwd, None),
        },
        (SessionTarget::Resume(id), None) => existing(manager.find(Some(&cwd), id)?.path, cwd).await,
        (SessionTarget::File(path), None) => {
            if !path.is_file() {
                return Err(SessionError::Setup(format!("No session file at {}", path.display())));
            }
            existing(path.clone(), cwd).await
        }
    }
}

impl CodingSession {
    /// Open a session: resolve project trust, load resources and extensions, choose the model,
    /// and replay the session file if there is one.
    pub async fn open(options: SessionOptions) -> Result<Self, SessionError> {
        Self::open_with(options, SessionStartReason::Startup, BTreeMap::new()).await
    }

    /// [`open`](Self::open), for a session that follows another one of the same run.
    /// `run_decisions` is what that run has decided about projects, for the run only.
    pub(crate) async fn open_with(
        mut options: SessionOptions,
        reason: SessionStartReason,
        run_decisions: BTreeMap<PathBuf, bool>,
    ) -> Result<Self, SessionError> {
        // Two extensions with one name cannot be told apart in what they register and report.
        let (extensions, problems) = name_extensions(&options.extensions);
        options.extensions = extensions.iter().map(|extension| Arc::clone(&extension.extension)).collect();
        options.diagnostics.extend(problems.into_iter().map(|problem| ResourceDiagnostic::new("extension", Severity::Warning, problem)));
        let manager = SessionManager::new(options.paths.clone());
        let credentials = CredentialStore::new(options.paths.credentials_file());
        let trust_store = TrustStore::new(options.paths.trust_file());
        let opened = open_target(&options, &manager, canonical_directory(&options.cwd)?).await?;
        let cwd = opened.cwd.clone();

        // What a run decided about a project holds for every session of that project, and
        // for a session of no other. The session a run starts with has what the caller decided.
        let decided = run_decisions.get(&cwd).copied().or(options.trust_override);
        let policies = crate::extensions::trust_policies(&options.extensions);
        let trust_options = TrustOptions {
            override_decision: decided,
            default: options.config.default_project_trust,
            prompt: options.trust_prompt.as_deref(),
            policies: Some(&policies),
        };
        let trust = resolve_trust(&options.paths, &trust_store, &cwd, trust_options).await;
        let mut diagnostics = options.diagnostics.clone();
        diagnostics.extend(opened.notes);
        diagnostics.extend(trust.1.diagnostics.iter().map(|message| ResourceDiagnostic::new("project-trust", Severity::Warning, message.clone())));
        if !trust.0.is_empty() {
            let severity = if trust.1.trusted { Severity::Info } else { Severity::Warning };
            diagnostics.push(ResourceDiagnostic::new("project-trust", severity, format_trust_diagnostic(&trust.0, &trust.1)));
        }

        // Extensions are filtered after trust, because a project's own file is one of the places
        // that can turn one off and an untrusted project gets no say.
        let available: Vec<&str> = extensions.iter().map(|named| named.name.as_str()).collect();
        let (exclusions, notes) = crate::extensions::extension_exclusions(
            &options.paths,
            &options.config,
            &cwd,
            trust.1.trusted,
            &options.extensions_off,
            &options.extensions_only,
            &available,
        );
        diagnostics.extend(notes);
        let (extensions, unmatched) = crate::extensions::apply_extensions_off(&extensions, &exclusions);
        diagnostics.extend(unmatched.into_iter().map(|message| ResourceDiagnostic::new("extensions", Severity::Warning, message)));
        let registrations = register_extensions(&extensions, &cwd, &options.paths);
        diagnostics.extend(registrations.problems.iter().map(|problem| ResourceDiagnostic::new("extension", Severity::Warning, problem.clone())));
        let mut catalog = options.catalog.clone().with_user_tables(registrations.providers.clone()).map_err(|error| SessionError::Setup(error.0))?;
        let public_models = if options.use_public_model_cache {
            let cache = options.paths.models_cache_file();
            tokio::task::spawn_blocking(move || crate::catalog_refresh::Cache::read(&cache)).await.ok().flatten()
        } else {
            None
        };
        if let Some(cache) = &public_models {
            crate::catalog_refresh::apply(&mut catalog, cache);
        }

        if options.use_public_model_cache {
            catalog = crate::local::with_cached_provider(catalog, &options.config, &options.paths);
        }
        let state = SessionState::from_entries(&opened.entries, Leaf::Last).map_err(|error| SessionError::Invalid(error.to_string()))?;
        let remembered = State::load(&options.paths.state_file()).unwrap_or_else(|error| {
            diagnostics.push(ResourceDiagnostic::new("state", Severity::Warning, error.to_string()));
            State::default()
        });
        let selection = model::initial_selection(&options, &catalog, &credentials, &state, &remembered, &mut diagnostics)?;

        let tool_env = ToolEnv::new(&cwd).with_shell_command_prefix(options.config.shell_prefix());
        let (tools, tool_sources) = resources::compose_tools(&options, &tool_env, &registrations).map_err(SessionError::Setup)?;
        let session_resources = resources::load_resources(&options, &cwd, trust.1.trusted, &registrations, &tools)?;
        let system = resources::build_prompt(&options, &cwd, &tools, &session_resources, &registrations);
        let restored_route = model::restored_huggingface_route(&state, &selection.model, &opened.header.id);
        let huggingface_route = model::huggingface_route_for(&options, &registrations, &selection, &opened.header.id, restored_route);
        let provider = model::provider_for(&options, &registrations, &credentials, &selection, huggingface_route.clone())?;
        let request = model::request_options_for(&selection, &opened.header.id)?;
        tool_env.set_image_support(if request.supports_images { ImageSupport::Supported } else { ImageSupport::Unsupported });

        // Everything that can fail has succeeded. Now take the id the caller chose: its file
        // is created here, and a second caller with the same id is refused.
        let mut materialized = opened.materialized;
        if let Some(file) = &opened.reservation {
            // Sessions are filed by project, and an id must be free in all of them. One
            // process at a time looks and takes, so that two that chose the same id cannot
            // both get it, whatever directories they were started in.
            let turn = options.paths.sessions_dir().join("chosen-ids");
            let _turn = tokio::task::spawn_blocking(move || FileLock::acquire(&turn))
                .await
                .map_err(|error| SessionError::Setup(format!("could not take the session id: {error}")))?
                .map_err(|error| SessionError::Setup(format!("could not take the session id: {error}")))?;
            if manager.exists(&opened.header.id) {
                return Err(id_taken(&opened.header.id));
            }
            match file.reserve().await {
                Ok(()) => materialized = true,
                Err(tau_agent::session::SessionError::Io { source, .. }) if source.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Err(id_taken(&opened.header.id));
                }
                Err(error) => return Err(error.into()),
            }
        }

        let leaf_id = state.leaf_id.clone();
        let is_new = opened.entries.is_empty();
        let recorded = (state.provider.clone(), state.model.clone(), state.thinking_level.clone());
        let messages = state.messages.clone();
        let auto_compact = options.config.auto_compact.unwrap_or(true);
        let core = Core {
            storage: opened.storage,
            imported_from: opened.imported_from,
            header: opened.header,
            entries: opened.entries,
            state,
            leaf_id,
            unwritten: opened.pending,
            materialized,
            owes_entries: false,
            storage_warned: false,
            catalog,
            public_models,
            codex_models: None,
            registrations,
            selection,
            huggingface_route,
            resources: session_resources,
            system,
            tools,
            tool_sources,
            run_trust: match trust.1.source {
                TrustSource::Override => decided,
                // An answer that was not saved. A question that was closed without one is
                // the same as "Not now": not trusted, for this run.
                TrustSource::Prompt if trust.1.saved_path.is_none() => Some(trust.1.trusted),
                _ => None,
            },
            trust,
            limits: None,
            limits_error: None,
            auto_compact,
            usage_cache: None,
            diagnostics,
        };

        let shared = Arc::new_cyclic(|weak: &Weak<Shared>| {
            let mut config = AgentHarnessConfig::new(provider, core.selection.model.clone(), core.system.text.clone())
                .with_tools(core.tools.clone())
                .with_hooks(Arc::new(run::SessionHooks { shared: weak.clone() }));
            config.options = request;
            config.max_turns = options.max_turns;
            Shared {
                cwd,
                run_decisions,
                harness: AgentHarness::with_messages(config, messages),
                tool_env,
                manager,
                credentials,
                trust_store,
                core: Mutex::new(core),
                run: Mutex::new(RunState::default()),
                write_lock: tokio::sync::Mutex::new(()),
                subscribers: Mutex::new(Some(Vec::new())),
                extension_failures: Mutex::new(BTreeMap::new()),
                ui: RwLock::new(Arc::clone(&options.ui)),
                idle: tokio::sync::Notify::new(),
                closed: AtomicBool::new(false),
                close_requested: CancellationToken::new(),
                local_operation: tokio::sync::Mutex::new(()),
                close_result: Mutex::new(None),
                callbacks: Mutex::new(Callbacks::default()),
                tellings: Mutex::new(Vec::new()),
                graces: Mutex::new(Graces::default()),
                queue_told: Mutex::new((Vec::new(), Vec::new())),
                queue_telling: tokio::sync::Mutex::new(()),
                queue_changed: AtomicBool::new(false),
                later: Mutex::new(VecDeque::new()),
                options,
                extensions,
            }
        });
        shared.harness.subscribe(Arc::new(run::SessionListener { shared: Arc::downgrade(&shared) })).forever();
        let session = Self { shared };
        session.core().registrations.session.bind(&session);

        // Record the model and thinking level when they are new or differ from what the
        // session file says. For a new session they wait in memory for the first message.
        let selection = session.core().selection.clone();
        let mut settings = Vec::new();
        if is_new || recorded.0.as_deref() != Some(selection.entry.name.as_str()) || recorded.1.as_deref() != Some(selection.model.as_str()) {
            settings.push(EntryKind::ModelChange { provider: Some(selection.entry.name.clone()), model: selection.model.clone() });
        }
        let thinking = selection.thinking.map(|level| level.as_str().to_owned());
        if is_new || recorded.2 != thinking {
            settings.push(EntryKind::ThinkingLevelChange { thinking_level: thinking });
        }
        session.append(settings, false).await;
        session.discover_model_limits();
        // A prompt queued in an earlier life of this session still has its turn coming.
        let (waiting, left_behind) = session.load_later();
        let count = waiting.len();
        *lock(&session.shared.later) = waiting;
        session.emit(SessionEvent::SessionStart { reason, session_id: Some(session.session_id()) }).await;
        // Said after the session has been announced, and said rather than run: opening a session to
        // look at something else must not start a run nobody asked for. The next settle takes it
        // from here, and `/later run` starts one for whoever would rather not wait.
        if count > 0 {
            session.notice(NoticeLevel::Info, later::waiting_note(count));
        }
        // A fork's file holds the queue of the session it was copied from. It runs none of it - the
        // session that asked is the one that owes the answer - and saying so here is what keeps
        // "my prompt vanished" from being the thing you learn next.
        if left_behind > 0 {
            session.notice(NoticeLevel::Info, later::forked_queue_note(left_behind));
        }
        Ok(session)
    }

    /// Give the tools of newly collected registrations their way back to this session.
    pub(crate) fn bind_registrations(&self, registrations: &Registrations) {
        registrations.session.bind(self);
    }

    pub(crate) fn from_weak(weak: &Weak<Shared>) -> Option<Self> {
        weak.upgrade().map(|shared| Self { shared })
    }

    pub(crate) fn core(&self) -> MutexGuard<'_, Core> {
        lock(&self.shared.core)
    }

    // ----- events -----

    /// Listen to the session's events from now on. A session that has closed has none.
    pub fn subscribe(&self) -> SessionEvents {
        let (sender, receiver) = mpsc::unbounded_channel();
        if let Some(subscribers) = lock(&self.shared.subscribers).as_mut() {
            subscribers.push(sender);
        }
        SessionEvents { receiver }
    }

    /// Send an event to the subscribers, without involving extensions.
    pub(crate) fn publish(&self, event: SessionEvent) {
        if let Some(subscribers) = lock(&self.shared.subscribers).as_mut() {
            subscribers.retain(|subscriber| subscriber.send(event.clone()).is_ok());
        }
    }

    /// Send an event to the subscribers and then to every extension, in order.
    pub(crate) async fn emit(&self, event: SessionEvent) {
        self.publish(event.clone());
        self.tell_extensions(&event).await;
    }

    /// Call each extension in order, unless shutdown has sealed callback admission.
    pub(crate) async fn tell_extensions(&self, event: &SessionEvent) {
        for extension in &self.shared.extensions {
            self.tell_extension(extension, event, CallbackKind::Ordinary).await;
        }
    }

    async fn tell_extension(&self, extension: &NamedExtension, event: &SessionEvent, kind: CallbackKind) {
        let context = ExtensionContext::new(self.clone(), &extension.name);
        self.call_extension(&extension.name, "an event", kind, || extension.extension.on_event(event, &context)).await;
    }

    /// Say what is queued, when that is not what was said last. The queue changes in several
    /// places (a message is queued, taken back, or taken up by the agent), and each of them
    /// calls this.
    ///
    /// One caller at a time does the telling, so that two tellings cannot cross and leave
    /// an older state as the last word. A change that comes while someone is telling is
    /// told by that caller, right after: nobody waits, and an extension may change the
    /// queue while it hears of it.
    pub(crate) async fn tell_queue(&self) {
        self.shared.queue_changed.store(true, Ordering::SeqCst);
        loop {
            let Ok(telling) = self.shared.queue_telling.try_lock() else { return };
            while self.shared.queue_changed.swap(false, Ordering::SeqCst) {
                let event = self.queue_update_event();
                let SessionEvent::QueueUpdate { steering, follow_up } = &event else { break };
                {
                    let mut told = lock(&self.shared.queue_told);
                    if told.0 == *steering && told.1 == *follow_up {
                        continue;
                    }
                    *told = (steering.clone(), follow_up.clone());
                }
                self.emit(event).await;
            }
            drop(telling);
            // A change that came after the last look, from a caller that found the telling
            // taken, is this caller's to tell.
            if !self.shared.queue_changed.load(Ordering::SeqCst) {
                return;
            }
        }
    }

    /// Pass the messages of a model request through every extension's `transform_context`.
    /// Every request the session makes goes through here: the agent's, and the ones Tau
    /// makes on its own behalf for a session name or a summary. An extension that fails
    /// stops the request: it may be there to hold something back.
    pub(crate) async fn filter_request(&self, mut messages: Vec<tau_ai::Message>) -> Result<Vec<tau_ai::Message>, String> {
        for NamedExtension { name, extension } in &self.shared.extensions {
            if self.is_closed() {
                return Err(SessionError::Closed.to_string());
            }
            let context = ExtensionContext::new(self.clone(), name);
            messages = match self.guarded(name, "a request", || extension.transform_context(messages, &context)).await {
                Some(messages) => messages,
                None => return Err(format!("The extension {name} failed while preparing this request, so the request was not sent.")),
            };
        }
        if self.is_closed() { Err(SessionError::Closed.to_string()) } else { Ok(messages) }
    }

    /// Say that an extension panicked. An extension that fails on every event would bury the
    /// conversation in notices, so only its first failures are shown.
    pub(crate) fn extension_panicked(&self, name: &str, during: &str) {
        const SHOWN: u32 = 3;
        let count = {
            let mut failures = lock(&self.shared.extension_failures);
            let count = failures.entry(name.to_owned()).or_insert(0);
            *count += 1;
            *count
        };
        let text = format!("Extension {name} panicked while handling {during}.");
        match count.cmp(&SHOWN) {
            std::cmp::Ordering::Less => self.notice(NoticeLevel::Error, text),
            std::cmp::Ordering::Equal => self.notice(NoticeLevel::Error, format!("{text} Its further failures are not shown.")),
            std::cmp::Ordering::Greater => {}
        }
    }

    /// Tell the user something that is not part of the conversation.
    pub fn notice(&self, level: NoticeLevel, message: impl Into<String>) {
        self.publish(SessionEvent::notice(level, message));
    }

    // ----- what the session is -----

    pub fn cwd(&self) -> &Path {
        &self.shared.cwd
    }

    pub fn paths(&self) -> &TauPaths {
        &self.shared.options.paths
    }

    pub fn config(&self) -> &Config {
        &self.shared.options.config
    }

    pub fn session_id(&self) -> String {
        self.core().header.id.clone()
    }

    /// The session's file, once it has one.
    pub fn session_file(&self) -> Option<PathBuf> {
        let core = self.core();
        core.storage.path().filter(|_| core.materialized).map(Path::to_path_buf)
    }

    pub fn session_name(&self) -> Option<String> {
        self.core().state.name.clone()
    }

    /// The transcript of the active branch as the agent holds it.
    pub fn messages(&self) -> Vec<Arc<AgentMessage>> {
        self.shared.harness.messages()
    }

    /// Every entry of the session, in file order, with all branches.
    pub fn entries(&self) -> Vec<SessionEntry> {
        self.core().entries.clone()
    }

    /// The entries of the conversation as it now stands, oldest first: the path from the first
    /// entry to the one the next message will follow. [`entries`](Self::entries) is everything the
    /// file holds, including the branches that were left behind.
    ///
    /// Anything that asks "what is the current state" wants this. Reading the file instead finds,
    /// along with what is true now, what was true in a conversation the person walked away from —
    /// and the two are not told apart by the order they were written in.
    /// The entry the next message will be a child of, when there is one. A frontend compares this
    /// before and after a command to find out whether the conversation moved somewhere else, which
    /// is the difference between redrawing a screen that is already right and rebuilding one that
    /// is not.
    pub fn leaf_id(&self) -> Option<String> {
        self.core().leaf_id.clone()
    }

    pub fn line(&self) -> Vec<SessionEntry> {
        let core = self.core();
        match core.leaf_id.as_deref().and_then(|leaf| tau_agent::session::path_to_entry(&core.entries, leaf).ok()) {
            Some(path) => path.into_iter().cloned().collect(),
            // A session with no leaf has one line: all of it. A leaf that is not in the file is a
            // damaged file, and the whole of it is the honest answer rather than nothing.
            None => core.entries.clone(),
        }
    }

    /// The data stored on the current line by [`append_custom_entry`](Self::append_custom_entry),
    /// under one type, oldest first.
    ///
    /// This walks the line without copying the entries it passes: a caller that asks before every
    /// model request is asking often, and a session can hold ten thousand entries. What it
    /// returns are the values it matched.
    pub fn custom_data(&self, custom_type: &str) -> Vec<serde_json::Value> {
        let core = self.core();
        let by_id: HashMap<&str, &SessionEntry> = core.entries.iter().map(|entry| (entry.id.as_str(), entry)).collect();
        let mut found = Vec::new();
        let mut id = core.leaf_id.as_deref();
        let mut seen = HashSet::new();
        while let Some(current) = id.filter(|id| seen.insert(*id)) {
            let Some(entry) = by_id.get(current) else { break };
            if let EntryKind::Custom { custom_type: written, data } = &entry.kind
                && written == custom_type
            {
                found.push(data.clone());
            }
            id = entry.parent_id.as_deref();
        }
        found.reverse();
        found
    }

    /// The replay of the active branch.
    pub fn state(&self) -> SessionState {
        self.core().state.clone()
    }

    pub fn tools(&self) -> Vec<AgentTool> {
        self.core().tools.clone()
    }

    /// The extension each extension-provided tool came from, by tool name.
    pub fn tool_sources(&self) -> BTreeMap<String, String> {
        self.core().tool_sources.clone()
    }

    pub fn skills(&self) -> Vec<Skill> {
        self.core().resources.skills.clone()
    }

    pub fn prompt_templates(&self) -> Vec<PromptTemplate> {
        self.core().resources.prompt_templates.clone()
    }

    pub fn resources(&self) -> SessionResources {
        self.core().resources.clone()
    }

    /// The system prompt of the next request, with the source of each part.
    pub fn system_prompt(&self) -> SystemPrompt {
        self.core().system.clone()
    }

    /// Everything worth telling the user about how the session was set up.
    pub fn diagnostics(&self) -> Vec<ResourceDiagnostic> {
        let core = self.core();
        core.diagnostics.iter().chain(&core.resources.diagnostics).cloned().collect()
    }

    pub fn catalog(&self) -> Catalog {
        self.core().catalog.clone()
    }

    pub fn credentials(&self) -> &CredentialStore {
        &self.shared.credentials
    }

    pub fn session_manager(&self) -> &SessionManager {
        &self.shared.manager
    }

    /// What needs trust in this project, and what was decided.
    pub fn project_trust(&self) -> (ProtectedResources, TrustResolution) {
        self.core().trust.clone()
    }

    pub fn extension_names(&self) -> Vec<String> {
        self.shared.extensions.iter().map(|extension| extension.name.clone()).collect()
    }

    /// The slash commands extensions added.
    pub fn extension_commands(&self) -> Vec<ExtensionCommand> {
        self.core().registrations.commands.clone()
    }

    /// How a custom message of this type wants to be shown, if an extension said.
    /// What the session's extensions asked to draw, ready to hand to a frame.
    ///
    /// Cheap to make — three `Arc` clones — because a front end asks for it whenever it redraws,
    /// and taking the session's lock per line drawn would be the same answer fetched hundreds of
    /// times per frame.
    pub fn draw_opinions(&self) -> crate::extensions::DrawOpinions {
        let core = self.core();
        crate::extensions::DrawOpinions::new(
            core.registrations.tool_renderers.clone(),
            core.registrations.renderers.clone(),
            std::sync::Arc::new(core.registrations.widgets.clone()),
        )
    }

    /// What a widget is allowed to see, gathered once per frame.
    ///
    /// A snapshot rather than a live handle, deliberately: a widget handed the session could take
    /// the lock the draw path is holding, and a deadlock in a decoration would be a hard thing to
    /// explain to the person whose input just stopped redrawing.
    pub fn widget_view(&self) -> crate::extensions::WidgetView {
        // Recomputed per frame, like `/session` computes it on demand. It walks the conversation's
        // usage, which is a loop over the messages of one branch -- the same cost the sidebar pays,
        // and the reason this is a snapshot taken once per frame rather than a field per widget.
        let stats = self.stats();
        crate::extensions::WidgetView {
            cwd: self.cwd().to_path_buf(),
            model: self.model().key(),
            running: self.is_running(),
            message_count: self.messages().len(),
            session_name: self.session_name(),
            input_tokens: stats.input_tokens,
            output_tokens: stats.output_tokens,
            estimated_cost: stats.estimated_cost,
            turn_count: stats.turn_count,
        }
    }

    /// Offer a key that no binding claimed to the extensions, in installation order. The first
    /// `Consume` wins, as with a gate.
    ///
    /// Called from the terminal's key path, so it is synchronous and each extension is caught:
    /// an extension that panics does not own the key, and the one behind it is still asked. The
    /// alternative is a keystroke that vanishes because of a bug in something the person installed.
    pub fn key_to_extensions(&self, key: &crate::extensions::KeyEventView) -> crate::extensions::KeyAction {
        use crate::extensions::KeyAction;
        let extensions = Arc::clone(&self.shared).extensions.clone();
        for NamedExtension { name, extension } in &extensions {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| extension.on_key(key))) {
                Ok(KeyAction::Consume) => return KeyAction::Consume,
                Ok(KeyAction::Pass) => continue,
                Err(panic) => {
                    tau_agent::discard_panic(panic);
                    // The same bounded reporter every other hook uses: a key held down against an
                    // extension that falls over would otherwise print a notice per keystroke.
                    self.extension_panicked(name, "a key");
                }
            }
        }
        KeyAction::Pass
    }

    pub fn render_custom_message(&self, message: &tau_agent::CustomMessage, expanded: bool) -> Option<String> {
        // One guard, in one place: the same answer a frame gets from `draw_opinions`.
        self.draw_opinions().message(message, expanded)
    }

    pub fn ui(&self) -> Arc<dyn UiBridge> {
        Arc::clone(&self.shared.ui.read().unwrap_or_else(|poisoned| poisoned.into_inner()))
    }

    /// Let extensions ask the user questions through this frontend.
    pub fn set_ui(&self, ui: Arc<dyn UiBridge>) {
        *self.shared.ui.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = ui;
    }

    /// The provider this session was given instead of one built from the catalog, if it was given
    /// one. See [`ExtensionSession::provider_override`] for why an extension needs it.
    pub fn provider_override(&self) -> Option<Arc<dyn ModelProvider>> {
        self.shared.options.provider_override.clone()
    }

    // ----- the run -----

    /// Whether the agent, or the bookkeeping around a run, is still busy.
    pub fn is_running(&self) -> bool {
        lock(&self.shared.run).active
    }

    /// Stop the run in flight. It still ends cleanly, with `agent_settled`.
    pub fn cancel(&self) {
        {
            let run = lock(&self.shared.run);
            run.signal.cancel();
            for (_, terminal) in &run.terminal {
                terminal.cancel();
            }
        }
        self.shared.harness.cancel();
    }

    /// Wait until nothing is running.
    ///
    /// An extension's own `on_event` handler can reach this, directly or through several
    /// other calls, while the session is still inside telling it (or another extension's
    /// handler) about the very thing that would make the session idle. From in there this
    /// returns at once instead of waiting: the busy state this task would be waiting to see
    /// cleared cannot clear until a call on this same task, further up its own stack,
    /// returns.
    pub async fn wait_idle(&self) {
        if self.inside_own_callback() {
            return;
        }
        loop {
            let notified = self.shared.idle.notified();
            if !self.is_running() {
                return;
            }
            notified.await;
        }
    }

    /// The messages waiting for the running agent.
    pub fn queued_messages(&self) -> QueuedMessages {
        self.shared.harness.queued_messages()
    }

    pub(crate) fn queue_update_event(&self) -> SessionEvent {
        let queued = self.queued_messages();
        let texts = |messages: &[Arc<AgentMessage>]| messages.iter().map(|message| message.text()).collect();
        SessionEvent::QueueUpdate { steering: texts(&queued.steering), follow_up: texts(&queued.follow_up) }
    }

    /// Take back everything queued, for example to put it in the editor again.
    pub async fn clear_queued_messages(&self) -> QueuedMessages {
        // Under the run lock: a run that is just ending either hands these messages to the
        // next run, or leaves them all here. It never sees half of them.
        let cleared = {
            let _run = lock(&self.shared.run);
            self.shared.harness.clear_queues()
        };
        self.tell_queue().await;
        cleared
    }

    /// Take back the message queued last: a follow-up if there is one, else a steering message.
    pub async fn pop_queued_message(&self) -> Option<String> {
        let popped = {
            let _run = lock(&self.shared.run);
            let harness = &self.shared.harness;
            harness.pop_latest_follow_up().or_else(|| harness.pop_latest_steering())
        }?;
        self.tell_queue().await;
        Some(popped.text())
    }

    pub(crate) fn require_idle(&self, what: &str) -> Result<(), SessionError> {
        if self.is_closed() {
            return Err(SessionError::Closed);
        }
        if self.is_running() {
            return Err(SessionError::Busy(format!("Tau is still working. Press Escape to interrupt before {what}.")));
        }
        Ok(())
    }

    // ----- context -----

    /// The context window of the active model and where the figure comes from.
    pub fn context_window(&self) -> (u64, &'static str) {
        let core = self.core();
        let selection = &core.selection;
        if let Some(limits) = self.runtime_limits(&core) {
            return (limits.effective_context_window(), "provider");
        }
        match selection.entry.context_window(&selection.model) {
            Some(window) => (window, "catalog"),
            None => (DEFAULT_CONTEXT_WINDOW_TOKENS, "default"),
        }
    }

    fn runtime_limits(&self, core: &Core) -> Option<RuntimeModelLimits> {
        let reference = core.selection.model_ref();
        self.account_limits(core, &reference.provider, &reference.model)
            .or_else(|| core.limits.as_ref().filter(|(model, _)| *model == reference).map(|(_, limits)| *limits))
    }

    /// Why the provider's live limits are not in use, when asking for them failed.
    pub fn model_limits_error(&self) -> Option<String> {
        self.core().limits_error.clone()
    }

    /// When the context is compacted and how much is kept.
    pub fn compaction_budget(&self) -> CompactionBudget {
        let (window, _) = self.context_window();
        if let Some(threshold) = self.shared.options.config.auto_compact_threshold.filter(|threshold| *threshold > 0) {
            return CompactionBudget::with_threshold(window, threshold.min(window));
        }
        let reported = {
            let core = self.core();
            self.runtime_limits(&core).filter(|limits| limits.auto_compact_token_limit.is_some()).map(|limits| limits.effective_auto_compact_token_limit())
        };
        match reported {
            Some(threshold) => CompactionBudget::with_threshold(window, threshold),
            None => CompactionBudget::for_window(window).unwrap_or(CompactionBudget::with_threshold(window, window)),
        }
    }

    /// How full the context of the next request is.
    pub fn context_usage(&self) -> ContextUsage {
        let mut core = self.core();
        if let Some(usage) = core.usage_cache {
            return usage;
        }
        let usage = estimate_context_usage(&core.system.text, &core.state.messages, &core.tools);
        core.usage_cache = Some(usage);
        usage
    }

    pub fn auto_compaction_enabled(&self) -> bool {
        self.core().auto_compact
    }

    pub fn set_auto_compaction_enabled(&self, enabled: bool) {
        self.core().auto_compact = enabled;
    }

    // ----- lifecycle -----

    fn address(&self) -> usize {
        Arc::as_ptr(&self.shared) as usize
    }

    /// Whether the session has closed, or is closing. It starts nothing more.
    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::SeqCst)
    }

    /// Open another session with the same options, and close this one. The model in use
    /// carries over to a new session; a resumed session uses its own. A session that is not
    /// saved starts over as one that is not saved.
    pub async fn switch_to(&self, target: SessionTarget) -> Result<Self, SessionError> {
        let target = match target {
            SessionTarget::New if self.is_unsaved() => SessionTarget::Ephemeral,
            target => target,
        };
        self.switch(target, None).await
    }

    /// Whether the user chose not to save this session.
    pub(crate) fn is_unsaved(&self) -> bool {
        matches!(self.shared.options.target, SessionTarget::Ephemeral)
    }

    /// [`switch_to`](Self::switch_to), or with `storage`: continue the session that is in it.
    pub(crate) async fn switch(&self, target: SessionTarget, storage: Option<Arc<dyn SessionStorage>>) -> Result<Self, SessionError> {
        self.require_idle("switching sessions")?;
        let mut options = self.shared.options.clone();
        let (reason, carry_model) = match target {
            SessionTarget::New | SessionTarget::Ephemeral if storage.is_none() => (SessionStartReason::New, true),
            _ => (SessionStartReason::Resume, false),
        };
        options.target = target;
        // A chosen id was for the session this process started with.
        options.session_id = None;
        options.cwd = self.shared.cwd.clone();
        options.storage = storage;
        let selection = {
            let core = self.core();
            if carry_model {
                self.carry_selected_model(&mut options.catalog, &core);
            }
            core.selection.clone()
        };
        options.provider = carry_model.then(|| selection.entry.name.clone());
        options.model = carry_model.then(|| selection.model.clone());
        options.thinking = selection.thinking.filter(|_| {
            carry_model
                && options
                    .catalog
                    .provider(&selection.entry.name)
                    .is_none_or(|base| base.has_model(&selection.model) && !base.thinking_levels(&selection.model).is_empty())
        });
        // What was decided for this run stands for the sessions after it, so nobody is asked
        // twice; a saved decision is found again by itself. For this project it is what
        // stands now that is handed on, not what the run was started with: `/trust` has the
        // last word.
        // Each decision is for its own project. A resumed session may belong to another
        // one, which is decided on its own, and coming back finds this one's again.
        options.trust_override = None;
        let mut run_decisions = self.shared.run_decisions.clone();
        {
            let core = self.core();
            match core.run_trust {
                Some(trusted) => run_decisions.insert(self.shared.cwd.clone(), trusted),
                None => run_decisions.remove(&self.shared.cwd),
            };
        }
        options.ui = self.ui();
        let next = Self::open_with(options, reason, run_decisions).await?;
        let _ = self.close().await;
        Ok(next)
    }
}
