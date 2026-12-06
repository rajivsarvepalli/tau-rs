//! The interface's state and behaviour: everything but the drawing.
//!
//! `App` holds no session logic. It turns keys into calls on the session, and session events
//! into what is on screen. Calls that take time run on their own tasks and report back through
//! [`AppMessage`], so the interface never stops answering the keyboard.

mod local;
pub(crate) mod resources;
mod sessions;

use std::collections::{BTreeMap, VecDeque};
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind};
use futures_util::FutureExt;
use tau_agent::AgentEvent;
use tau_ai::{CancellationToken, ImageContent};
use tau_coding::CodingSession;
use tau_coding::catalog::Catalog;
use tau_coding::commands::{CommandOutcome, FrontendAction, Picker as PickerKind, find_builtin, parse_command};
use tau_coding::config::{SidebarPosition, TurnNotification};
use tau_coding::context_window::ContextUsage;
use tau_coding::credentials::CredentialStore;
use tau_coding::events::{NoticeLevel, SessionEvent};
use tau_coding::extensions::{Choice, InputSource};
use tau_coding::local::{Endpoint, LocalCommand, Mutation, Operation, Snapshot};
use tau_coding::login::{LoginMethod, login_methods, login_with_oauth, save_api_key};
use tau_coding::provider_runtime::auth_status;
use tau_coding::resources::Severity;
use tau_coding::session::{PromptOptions, PromptOutcome, SessionEvents, SessionOptions, SessionTarget, StreamingBehavior, Submission};
use tau_coding::session_manager::format_time;
use tau_coding::state::{ModelRef, State};
use tau_coding::stats::SessionStats;
use tau_coding::trust::TrustChoice;
use tokio::sync::{mpsc, oneshot};

use crate::bridge::{AppMessage, Bridge, Question};
use crate::completion::{Candidate, Completion, FileIndex, command_candidates, file_reference, filter_commands, leaves_project, outside, shell_path};
use crate::drop::{dropped_paths, shell_words};
use crate::editor::Editor;
use crate::keys::{Action, Keymap};
use crate::picker::{Picker, PickerItem, TYPED};
use crate::theme::{Theme, load_themes, theme_directories};
use crate::transcript::{Renderers, Transcript};
use resources::Preview;
use sessions::SessionBrowser;

/// How long after one Ctrl+C a second one quits.
const QUIT_WINDOW: Duration = Duration::from_secs(2);
const WHEEL_LINES: usize = 3;
const MAX_IMAGE_BYTES: u64 = 5 * 1024 * 1024;
/// How long the keyboard must have been still before a question that came up by itself takes
/// a key. Whatever was being typed when it appeared answers nothing.
const QUESTION_GUARD: Duration = Duration::from_millis(600);
/// How long leaving waits for the session to close.
pub(crate) const CLOSE_LIMIT: Duration = Duration::from_secs(5);
/// How many `/find` matches are offered. Past this the list is a wall, and the answer is to type
/// another word: the filter narrows what was already found rather than searching again.
const MAX_FOUND: usize = 300;
/// How many failures inside Tau are shown. An extension that fails on every event would
/// otherwise bury the conversation.
const FAILURES_SHOWN: usize = 3;
/// The row of the trust question that changes nothing: not trusted now, asked again next time.
const TRUST_NOT_NOW: usize = 4;

/// Why a picker is open: what choosing a row does.
#[derive(Debug)]
pub enum Purpose {
    Sessions(SessionBrowser),
    ConfirmSessionMove {
        selected: Box<tau_coding::session_manager::SessionInfo>,
        previous: Box<Modal>,
    },
    Tree {
        bookmarks_only: bool,
        show_tools: bool,
        show_times: bool,
    },
    /// Whether to keep a summary of the branch left behind when going back to this entry.
    Summarize(String),
    Models {
        favorites_only: bool,
    },
    Favorites {
        favorites_only: bool,
    },
    Local {
        endpoint: Endpoint,
        snapshot: Option<Snapshot>,
    },
    LocalModel {
        endpoint: Endpoint,
        model: String,
    },
    Resources(PickerKind),
    /// A `/find` match: choosing it scrolls the transcript to the item that says it.
    Find,
    Themes,
    Login,
    LoginMethod(String),
    Logout,
    Answer(oneshot::Sender<Option<usize>>),
    /// A question that offered choices and takes the person's own words as well.
    AnswerFree(oneshot::Sender<Option<Choice>>),
    Trust(oneshot::Sender<Option<TrustChoice>>),
}

#[derive(Debug)]
pub enum InputPurpose {
    ApiKey(String),
    LocalQuery(bool),
    Answer(oneshot::Sender<Option<String>>),
    /// What the summary of the branch left behind should pay attention to, when going back to
    /// this entry.
    SummaryFocus(String),
    /// The bookmark for this entry.
    Label(String),
}

/// Something drawn over the conversation that takes the keyboard.
#[derive(Debug)]
pub enum Modal {
    Preview(Preview),
    Picker { picker: Picker, purpose: Purpose },
    Input { title: String, value: String, masked: bool, purpose: InputPurpose },
}

impl Modal {
    /// Whether whoever asked this has stopped waiting for the answer, for example an
    /// extension that gave its question a time limit.
    fn is_abandoned(&self) -> bool {
        match self {
            Self::Picker { purpose: Purpose::Answer(reply), .. } => reply.is_closed(),
            Self::Picker { purpose: Purpose::AnswerFree(reply), .. } => reply.is_closed(),
            Self::Picker { purpose: Purpose::Trust(reply), .. } => reply.is_closed(),
            Self::Input { purpose: InputPurpose::Answer(reply), .. } => reply.is_closed(),
            _ => false,
        }
    }

    /// Whether Tau or an extension asked this, rather than the user opening it.
    fn is_question(&self) -> bool {
        match self {
            Self::Picker { purpose, .. } => matches!(purpose, Purpose::Answer(_) | Purpose::AnswerFree(_) | Purpose::Trust(_)),
            Self::Input { purpose, .. } => matches!(purpose, InputPurpose::Answer(_)),
            Self::Preview(_) => false,
        }
    }
}

#[derive(Debug)]
struct PendingWork {
    generation: u64,
    signal: CancellationToken,
}

impl Drop for PendingWork {
    fn drop(&mut self) {
        self.signal.cancel();
    }
}

/// How leaving went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leaving {
    /// The id of the session that was left, if it was saved and its file is still there to
    /// be resumed.
    pub saved: Option<String>,
    /// Whether the session finished closing in the time it was given.
    pub closed: bool,
    /// How many entries could not be written, and are lost with the session.
    pub unsaved: usize,
}

/// Figures shown around the conversation, refreshed when a message ends.
#[derive(Debug, Clone, Default)]
pub struct Meters {
    pub model: String,
    pub thinking: Option<String>,
    pub usage: ContextUsage,
    pub window: u64,
    pub stats: SessionStats,
    pub name: Option<String>,
    pub queued: Vec<String>,
    /// The Git branch of the working directory, if it is in a repository.
    pub branch: Option<String>,
}

pub struct App {
    options: SessionOptions,
    pub(crate) session: Option<CodingSession>,
    events: Option<SessionEvents>,
    pub(crate) transcript: Transcript,
    pub(crate) editor: Editor,
    themes: Vec<Theme>,
    pub(crate) theme: Theme,
    /// The theme asked for by the configuration or chosen last.
    wanted_theme: String,
    theme_warned: bool,
    /// Problems with the configuration found before a session was open, not yet shown.
    startup_problems: Vec<String>,
    /// Theme problems that have been reported, so they are not repeated on every session.
    reported_problems: Vec<String>,
    keymap: Keymap,
    pub(crate) show_thinking: bool,
    pub(crate) expanded: bool,
    pub(crate) sidebar: bool,
    pub(crate) sidebar_left: bool,
    /// Lines scrolled up from the end of the conversation; 0 follows it.
    pub(crate) scroll: usize,
    pub(crate) last_total: usize,
    /// Rows the conversation had at the last draw, for paging.
    pub(crate) viewport: usize,
    pub(crate) completion: Option<Completion>,
    commands: Vec<(Candidate, Vec<String>)>,
    files: Option<FileIndex>,
    pub(crate) modal: Option<Modal>,
    /// Status lines set by extensions, by extension and key.
    pub(crate) statuses: BTreeMap<(String, String), String>,
    pub(crate) meters: Meters,
    pub(crate) running: bool,
    /// Calls the interface has asked of the session and not yet been answered. A command runs on
    /// its own task, so while one is out the interface is not idle: the tab says busy, the spinner
    /// turns, and an offer to quit is held until the answer has been drawn.
    submitting: usize,
    pub(crate) run_started: Option<Instant>,
    pub(crate) spinner: usize,
    /// The session's name, or the folder it is in, as the tab title shows it.
    pub(crate) tab_label: String,
    /// The title last asked of the terminal, so that a frame that changes nothing writes nothing.
    title_asked: Option<String>,
    pub(crate) opening: bool,
    /// What was entered before a session was open, in order. Sent once there is one.
    pending: Vec<String>,
    /// Questions that came up while something else had the keyboard, oldest first.
    waiting: VecDeque<Modal>,
    /// Until when the question on screen takes no keys.
    keys_held_until: Option<Instant>,
    /// Whether a queued message is on its way back to the prompt.
    taking_back: bool,
    /// How many logins have been started, OAuth or API key. Each `begin_login` that starts
    /// an OAuth task takes the next number, so a `LoggedIn` that arrives after another login
    /// has already taken the slot can tell that it is not the one there now.
    login_generation: u64,
    /// The prompt's text while the list of suggestions is kept shut after Up or Down moved
    /// through history or the lines of the prompt: there was nothing to suggest about a
    /// prompt the user is not typing. A key that is not Up or Down and changes nothing of
    /// this text leaves it shut; one that changes the text opens it again as usual.
    suppressed_completion_for: Option<String>,
    /// How many failures inside Tau have been reported.
    failures: usize,
    /// Where the time for questions comes from. Tests move it by hand.
    clock: Arc<dyn Fn() -> Instant + Send + Sync>,
    pub(crate) quit_armed: Option<Instant>,
    pub(crate) quit: bool,
    /// The login in flight, with the number `begin_login` gave it.
    login: Option<(u64, CancellationToken)>,
    model_refresh: Option<PendingWork>,
    model_refresh_generation: u64,
    local_work: Option<PendingWork>,
    local_work_generation: u64,
    session_list_generation: u64,
    session_move_pending: bool,
    session_switch_pending: bool,
    pub(crate) resource_counts: [usize; 4],
    pub(crate) resource_links: [Option<ratatui::layout::Rect>; 4],
    bridge: Bridge,
    messages: mpsc::UnboundedReceiver<AppMessage>,
    /// Escape sequences to write to the terminal after the next draw: title, clipboard, bell.
    pub(crate) terminal_output: Vec<String>,
    pub(crate) clear_screen: bool,
    pub(crate) dirty: bool,
}

impl std::fmt::Debug for App {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("App").field("running", &self.running).field("modal", &self.modal.is_some()).finish_non_exhaustive()
    }
}

fn item(label: impl Into<String>, detail: impl Into<String>, value: impl Into<String>) -> PickerItem {
    PickerItem::new(label, detail, value)
}

const MODEL_HINT: &str = "Tab: all or favorites · Space (or Ctrl+Space while searching): mark favorite";
fn picker_shortcut(session: &CodingSession, picker: &mut Picker, purpose: &mut Purpose, key: KeyEvent) -> bool {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    match purpose {
        Purpose::Tree { bookmarks_only, show_tools, show_times } if control => {
            match key.code {
                KeyCode::Char('f') => *bookmarks_only = !*bookmarks_only,
                KeyCode::Char('t') => *show_tools = !*show_tools,
                KeyCode::Char('l') => *show_times = !*show_times,
                _ => return false,
            }
            picker.title = if *bookmarks_only { "Bookmarked points" } else { "Go back to an earlier point" }.to_owned();
            if !*show_tools {
                picker.title.push_str(" (without tool calls)");
            }
            picker.replace_items(tree_items(session, *bookmarks_only, *show_tools, *show_times));
        }
        Purpose::Models { .. } | Purpose::Favorites { .. } => {
            let editing = matches!(purpose, Purpose::Favorites { .. });
            let (Purpose::Models { favorites_only } | Purpose::Favorites { favorites_only }) = purpose else { return false };
            match key.code {
                KeyCode::Char('i') if control => *favorites_only = !*favorites_only,
                KeyCode::Tab => *favorites_only = !*favorites_only,
                KeyCode::Enter if editing => toggle_picked_model(session, picker),
                KeyCode::Char(' ') if control || (key.modifiers.is_empty() && picker.filter().is_empty()) => toggle_picked_model(session, picker),
                _ => return false,
            }
            picker.title = match (editing, *favorites_only) {
                (true, true) => "Manage favorites: marked only",
                (true, false) => "Manage favorite models",
                (false, true) => "Model: favorites only",
                (false, false) => "Model",
            }
            .to_owned();
            picker.replace_items(model_items(session, editing, *favorites_only));
        }
        _ => return false,
    }
    true
}

fn toggle_picked_model(session: &CodingSession, picker: &Picker) {
    if let Some((provider, model)) = picker.selected().and_then(|item| item.value.split_once('\n')) {
        session.toggle_favorite(ModelRef::new(provider, model));
    }
}

const TREE_HINT: &str = "Ctrl+F: bookmarks · Ctrl+T: tool calls · Ctrl+L: bookmark times";

fn model_items(session: &CodingSession, editing: bool, favorites_only: bool) -> Vec<PickerItem> {
    session
        .model_choices()
        .into_iter()
        .filter(|choice| (choice.usable || choice.current) && (!favorites_only || choice.favorite))
        .map(|choice| {
            let star = if choice.favorite && !editing { " ★" } else { "" };
            let status = if choice.unlisted { " · active, no longer listed" } else { "" };
            item(format!("{}/{}", choice.provider, choice.model), format!("{}{star}{status}", choice.name), format!("{}\n{}", choice.provider, choice.model))
                .marked(if editing { choice.favorite } else { choice.current })
        })
        .collect()
}

fn tree_items(session: &CodingSession, bookmarks_only: bool, show_tools: bool, show_times: bool) -> Vec<PickerItem> {
    session
        .tree()
        .into_iter()
        .filter(|row| (show_tools || !row.is_tool_call) && (!bookmarks_only || row.label.is_some()))
        .map(|row| {
            let title = format!("{}{}", "  ".repeat(row.indent), row.title);
            let mut label = row.label.unwrap_or_default();
            if let Some(time) = row.label_timestamp.filter(|_| show_times) {
                use std::fmt::Write;
                let _ = write!(label, " · {}", format_time(time));
            }
            item(title, label, row.entry_id).marked(row.active)
        })
        .collect()
}

/// The images named in a prompt: paths of image files that exist, as the model will get them.
fn images_in(text: &str, cwd: &Path) -> Vec<ImageContent> {
    // A path with a space in it is written in quotes, so the words are read both ways:
    // cut at spaces, and cut as a shell would.
    let mut words: Vec<String> = text.split_whitespace().map(|word| word.trim_matches(|ch| ch == '"' || ch == '\'').to_owned()).collect();
    words.extend(shell_words(text).unwrap_or_default());
    let mut found: Vec<std::path::PathBuf> = Vec::new();
    let mut images = Vec::new();
    for word in &words {
        let mime = match Path::new(word).extension().and_then(|extension| extension.to_str()).map(str::to_lowercase).as_deref() {
            Some("png") => "image/png",
            Some("jpg" | "jpeg") => "image/jpeg",
            Some("gif") => "image/gif",
            Some("webp") => "image/webp",
            _ => continue,
        };
        let path = if Path::new(word).is_absolute() { Path::new(word).to_path_buf() } else { cwd.join(word) };
        if found.contains(&path) {
            continue;
        }
        let small_enough = std::fs::metadata(&path).is_ok_and(|metadata| metadata.is_file() && metadata.len() <= MAX_IMAGE_BYTES);
        if let (true, Ok(bytes)) = (small_enough, std::fs::read(&path)) {
            images.push(ImageContent { data: base64::engine::general_purpose::STANDARD.encode(bytes), mime_type: mime.to_owned() });
            found.push(path);
        }
    }
    images
}

/// How a prompt typed into the interface is sent: with the images it names, and with what
/// to do if the agent is working by the time it arrives.
fn prompt_options(session: &CodingSession, text: &str, behavior: StreamingBehavior) -> PromptOptions {
    let images = if session.provider_entry().supports_images(&session.model().model) { images_in(text, session.cwd()) } else { Vec::new() };
    PromptOptions { streaming_behavior: Some(behavior), source: InputSource::Interactive, images, raw: false }
}

impl App {
    pub fn new(mut options: SessionOptions, initial_prompt: Option<String>) -> Self {
        let (sender, messages) = mpsc::unbounded_channel();
        let bridge = Bridge::new(sender);
        options.ui = Arc::new(bridge.clone());
        options.trust_prompt = Some(Arc::new(bridge.clone()));
        let tui = options.config.tui.clone();
        let (keymap, problems) = Keymap::new(&tui.keybindings);
        let (themes, theme_problems) = load_themes(&theme_directories(&options.paths.home, None));
        let remembered = State::load(&options.paths.state_file()).ok().and_then(|state| state.tui_theme);
        let wanted_theme = tui.theme.clone().or(remembered).unwrap_or_else(|| "ansi".to_owned());
        // A theme that is not found yet may be the project's own: those load once it is trusted.
        let theme = themes.iter().find(|theme| theme.name == wanted_theme).cloned().unwrap_or_else(Theme::ansi);
        Self {
            session: None,
            events: None,
            transcript: Transcript::new(&options.cwd),
            reported_problems: theme_problems.clone(),
            startup_problems: problems.into_iter().chain(theme_problems).collect(),
            wanted_theme,
            theme_warned: false,
            editor: Editor::new(),
            themes,
            theme,
            keymap,
            show_thinking: tui.show_thinking.unwrap_or(false),
            expanded: false,
            sidebar: tui.sidebar_position != Some(SidebarPosition::Off) && tui.sidebar.unwrap_or(tui.sidebar_position.is_some()),
            sidebar_left: tui.sidebar_position == Some(SidebarPosition::Left),
            scroll: 0,
            last_total: 0,
            viewport: 0,
            completion: None,
            commands: Vec::new(),
            files: None,
            modal: None,
            statuses: BTreeMap::new(),
            meters: Meters::default(),
            running: false,
            submitting: 0,
            run_started: None,
            spinner: 0,
            // The folder the session is being opened in, until there is a name to show instead. The
            // title is written before the session exists, so this is what a tab says while Tau starts.
            tab_label: options.cwd.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default(),
            title_asked: None,
            opening: false,
            pending: initial_prompt.filter(|prompt| !prompt.trim().is_empty()).into_iter().collect(),
            waiting: VecDeque::new(),
            keys_held_until: None,
            taking_back: false,
            login_generation: 0,
            suppressed_completion_for: None,
            failures: 0,
            clock: Arc::new(Instant::now),
            quit_armed: None,
            quit: false,
            login: None,
            model_refresh: None,
            model_refresh_generation: 0,
            local_work: None,
            local_work_generation: 0,
            session_list_generation: 0,
            session_move_pending: false,
            session_switch_pending: false,
            resource_counts: [0; 4],
            resource_links: [None; 4],
            bridge,
            messages,
            terminal_output: Vec::new(),
            clear_screen: false,
            dirty: true,
            options,
        }
    }

    /// The session on screen, once it is open.
    pub fn session(&self) -> Option<&CodingSession> {
        self.session.as_ref()
    }

    /// Whether a list or an input box has the keyboard.
    /// Whether tool output is opened out, which is what the fold key toggles.
    pub fn expanded(&self) -> bool {
        self.expanded
    }

    pub fn has_modal(&self) -> bool {
        self.modal.is_some()
    }

    pub fn editor_text(&self) -> String {
        self.editor.text()
    }

    /// The name of the theme in use.
    pub fn theme_name(&self) -> &str {
        &self.theme.name
    }

    pub fn wants_to_quit(&self) -> bool {
        self.quit
    }

    /// Whether the project's files have all been found for `@` completion. Completion works
    /// before that, on the files found so far.
    pub fn files_indexed(&self) -> bool {
        self.files.as_ref().is_some_and(FileIndex::is_complete)
    }

    /// Read the time from `clock` instead of from the system. Tests use it to say when the
    /// keyboard has been quiet for long enough.
    pub fn with_clock(mut self, clock: impl Fn() -> Instant + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    fn now(&self) -> Instant {
        (self.clock)()
    }

    /// The sending side of the interface: a question or a notice sent through it appears here.
    pub fn bridge(&self) -> Bridge {
        self.bridge.clone()
    }

    /// How many prompts wait for a session to be open.
    pub(crate) fn waiting_prompts(&self) -> usize {
        self.pending.len()
    }

    /// Whether the question on screen is still too new to take keys.
    pub(crate) fn holds_keys(&self) -> bool {
        self.keys_held_until.is_some_and(|until| self.now() < until)
    }

    // ----- the session -----

    /// Open the session in the background. The interface is already up, so the trust question
    /// and any error have somewhere to appear.
    pub fn open_session(&mut self) {
        if self.opening {
            return;
        }
        if self.session_move_pending {
            return self.note(NoticeLevel::Info, "Wait for the session file to finish moving.");
        }
        self.opening = true;
        let options = self.options.clone();
        let bridge = self.bridge.clone();
        tokio::spawn(async move {
            // A panic while the session opens still reports, so that the interface stops
            // waiting for it. The panic itself is shown as a notice of its own.
            let opened = match AssertUnwindSafe(CodingSession::open(options)).catch_unwind().await {
                Ok(opened) => opened.map_err(|error| error.to_string()),
                Err(panic) => {
                    tau_agent::discard_panic(panic);
                    Err("Tau failed while it opened the session.".to_owned())
                }
            };
            bridge.send(AppMessage::Opened(Box::new(opened)));
        });
    }

    /// Make a session the one on screen.
    pub fn attach(&mut self, session: CodingSession) {
        self.model_refresh = None;
        if matches!(
            self.modal,
            Some(Modal::Picker {
                purpose: Purpose::Models { .. }
                    | Purpose::Favorites { .. }
                    | Purpose::Local { .. }
                    | Purpose::LocalModel { .. }
                    | Purpose::Sessions(_)
                    | Purpose::ConfirmSessionMove { .. }
                    | Purpose::Resources(_),
                ..
            }) | Some(Modal::Input { purpose: InputPurpose::LocalQuery(_), .. })
                | Some(Modal::Preview(_))
        ) {
            self.modal = None;
            self.next_question();
        }
        session.set_ui(Arc::new(self.bridge.clone()));
        self.events = Some(session.subscribe());
        let mut transcript = Transcript::new(session.cwd());
        let expanded = self.expanded;
        let renderers = Renderers::for_session(&session, expanded);
        transcript.load(&session.messages(), &renderers);
        for diagnostic in session.diagnostics().iter().filter(|diagnostic| diagnostic.severity != Severity::Info) {
            transcript.note(NoticeLevel::Warning, diagnostic.format());
        }
        self.transcript = transcript;
        let prompts = session.messages().iter().filter_map(|message| message.as_user().map(|user| user.text())).collect();
        self.editor.set_history(prompts);
        self.commands = command_candidates(&session);
        self.files = Some(FileIndex::start(session.cwd().to_path_buf()));
        // A trusted project may bring its own themes.
        let project = session.project_trust().1.trusted.then(|| session.cwd().to_path_buf());
        let (themes, problems) = load_themes(&theme_directories(&self.options.paths.home, project.as_deref()));
        self.themes = themes;
        for problem in problems {
            // Your own theme files were checked at startup; only what is new is said again.
            if !self.reported_problems.contains(&problem) {
                self.reported_problems.push(problem.clone());
                self.startup_problems.push(problem);
            }
        }
        if self.theme.name != self.wanted_theme {
            match self.themes.iter().find(|theme| theme.name == self.wanted_theme) {
                Some(theme) => self.theme = theme.clone(),
                None if !self.theme_warned => {
                    self.theme_warned = true;
                    self.startup_problems.push(format!("There is no theme named {}; using {}.", self.wanted_theme, self.theme.name));
                }
                None => {}
            }
        }
        self.show_startup_problems();
        self.running = session.is_running();
        self.scroll = 0;
        self.statuses.clear();
        self.completion = None;
        self.session = Some(session);
        self.update_resource_counts();
        self.refresh_meters();
        self.dirty = true;
    }

    /// Show what was wrong with the configuration, once.
    fn show_startup_problems(&mut self) {
        for problem in std::mem::take(&mut self.startup_problems) {
            self.transcript.note(NoticeLevel::Warning, problem);
        }
    }

    /// Read the figures shown around the conversation again.
    pub(crate) fn refresh_meters(&mut self) {
        let Some(session) = &self.session else { return };
        let queued = session.queued_messages();
        let name = session.session_name();
        let title = name.clone().unwrap_or_else(|| session.cwd().file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default());
        self.meters = Meters {
            model: session.model().key(),
            thinking: session.thinking_level().map(|level| level.to_string()),
            usage: session.context_usage(),
            window: session.context_window().0,
            stats: session.stats(),
            name,
            queued: queued.steering.iter().chain(&queued.follow_up).map(|message| message.text()).collect(),
            branch: crate::git::branch(session.cwd()),
        };
        self.tab_label = title;
        self.queue_title();
    }

    /// What the tab should say right now: Tau, the session's name, and while a run or an opening is
    /// in flight a mark that moves. The mark comes first because a narrow tab bar cuts the name off
    /// the right, and the one thing worth seeing there is whether this session is working.
    ///
    /// It is the state and not the escape sequence, so that a test can ask what the tab says without
    /// wanting a terminal, and so that `queue_title` is the only place the spelling of an OSC is
    /// written.
    pub fn tab_title(&self) -> String {
        title_for(self.busy(), self.spinner, &self.tab_label)
    }

    /// Whether the interface is the kind of busy that a person in another tab would want told: a run
    /// going, a call still out with the session, or a session still opening.
    ///
    /// A question on screen is not this by itself: it asks to be answered, and says so in the tab by
    /// holding still. What is this is the call waiting to be answered, which the interface cannot
    /// tell from its own drawing — the answer arrives as a message, and `submitting` counts them.
    fn busy(&self) -> bool {
        self.running || self.opening || self.submitting > 0
    }

    /// Whether a call this interface asked of the session is still out with it. A frontend loop
    /// cannot tell "nothing is happening" from "the answer has not arrived yet" by looking at what
    /// is drawn, so it asks this instead of guessing; the test harness uses it for the same reason.
    /// A session that is opening is not included: that is a state with a question in it, and a
    /// question is waited on by answering it, not by doing nothing.
    pub fn awaiting_submission(&self) -> bool {
        self.submitting > 0
    }

    /// Ask the terminal for the title this state calls for, when it is not already what the last one
    /// asked for. Every frame would otherwise write it again, and a tab title that is rewritten
    /// thirty times a second is noise on the wire to the terminal.
    fn queue_title(&mut self) {
        let title = self.tab_title();
        if self.title_asked.as_deref() == Some(title.as_str()) {
            return;
        }
        self.title_asked = Some(title.clone());
        self.terminal_output.push(format!("\x1b]0;{title}\x07"));
    }

    fn note(&mut self, level: NoticeLevel, text: impl Into<String>) {
        self.transcript.note(level, text);
        self.scroll = 0;
        self.dirty = true;
    }

    /// Run a session call on its own task and report what came of it.
    fn spawn<F>(&self, work: F)
    where
        F: Future<Output = AppMessage> + Send + 'static,
    {
        let bridge = self.bridge.clone();
        tokio::spawn(async move { bridge.send(work.await) });
    }

    /// The same, for a call the interface waits for: if the call panics, `otherwise` is
    /// reported in its place.
    fn spawn_or<F>(&self, otherwise: AppMessage, work: F)
    where
        F: Future<Output = AppMessage> + Send + 'static,
    {
        let bridge = self.bridge.clone();
        tokio::spawn(async move {
            let result = AssertUnwindSafe(work).catch_unwind().await.unwrap_or_else(|panic| {
                tau_agent::discard_panic(panic);
                otherwise
            });
            bridge.send(result);
        });
    }

    // ----- what happens in the background -----

    /// The next thing to react to that is not a key: a session event or a message from a task.
    /// Once the interface has shut down there is none, and this waits for ever.
    pub async fn next(&mut self) -> Incoming {
        let events = &mut self.events;
        tokio::select! {
            Some(message) = self.messages.recv() => Incoming::Message(message),
            Some(event) = async { match events { Some(events) => events.recv().await, None => std::future::pending().await } } => Incoming::Event(Box::new(event)),
            else => std::future::pending().await,
        }
    }

    pub fn on_session_event(&mut self, event: SessionEvent) {
        if let Some(session) = &self.session {
            let expanded = self.expanded;
            let renderers = Renderers::for_session(session, expanded);
            self.transcript.apply(&event, &renderers);
        }
        match &event {
            SessionEvent::SessionStart { reason: tau_coding::events::SessionStartReason::Reload, .. } => {
                self.update_resource_counts();
                if let Some(session) = &self.session {
                    self.commands = command_candidates(session);
                }
                if matches!(self.modal, Some(Modal::Preview(ref view)) if !view.is_confirmation())
                    || matches!(self.modal, Some(Modal::Picker { purpose: Purpose::Resources(_), .. }))
                {
                    self.modal = None;
                    self.next_question();
                }
            }
            SessionEvent::Agent(AgentEvent::AgentStart) => {
                self.running = true;
                self.run_started.get_or_insert_with(Instant::now);
            }
            SessionEvent::AgentSettled => {
                self.running = false;
                let long = self.run_started.take().is_some_and(|started| started.elapsed() > Duration::from_secs(10));
                match (long, self.options.config.tui.turn_notification.unwrap_or_default()) {
                    (true, TurnNotification::Bell) => self.terminal_output.push("\x07".to_owned()),
                    (true, TurnNotification::Desktop) => self.terminal_output.push("\x1b]9;Tau is done\x07".to_owned()),
                    _ => {}
                }
                self.refresh_meters();
            }
            SessionEvent::Status { source, key, text } => {
                let slot = (source.clone(), key.clone());
                match text {
                    Some(text) => self.statuses.insert(slot, text.clone()),
                    None => self.statuses.remove(&slot),
                };
            }
            SessionEvent::Agent(AgentEvent::MessageEnd { .. })
            | SessionEvent::QueueUpdate { .. }
            | SessionEvent::CompactionEnd { .. }
            | SessionEvent::SessionInfoChanged { .. }
            | SessionEvent::ModelChanged { .. }
            | SessionEvent::ThinkingLevelChanged { .. } => self.refresh_meters(),
            _ => {}
        }
        self.dirty = true;
    }

    pub fn on_message(&mut self, message: AppMessage) {
        self.dirty = true;
        // The wait ends when the answer arrives, whatever the answer is: the arms below draw it,
        // refuse it, or hand it to the frontend, and all three mean it is no longer outstanding.
        if matches!(message, AppMessage::Submitted(_)) {
            self.submitting = self.submitting.saturating_sub(1);
        }
        match message {
            AppMessage::Ask(question) => self.ask(question),
            AppMessage::Note(level, text) => self.note(level, text),
            AppMessage::Opened(opened) => {
                self.opening = false;
                match *opened {
                    Ok(session) => {
                        self.attach(session);
                        self.send_pending();
                    }
                    Err(error) => {
                        self.show_startup_problems();
                        self.note(NoticeLevel::Error, error);
                        self.note(NoticeLevel::Info, "Connect a provider below, or press Esc to exit the list. Use /local for llama.cpp.");
                        self.open_picker(PickerKind::Login);
                        // Nobody asked for this list. Like a question, it takes no key that
                        // was on its way to the prompt.
                        if self.modal.is_some() {
                            self.keys_held_until = Some(self.now() + QUESTION_GUARD);
                        }
                    }
                }
            }
            AppMessage::Submitted(Ok(Submission::Command(outcome))) | AppMessage::Command(Ok(outcome)) => self.outcome(outcome),
            AppMessage::Submitted(Ok(Submission::Prompt(PromptOutcome::Handled(Some(text))))) => self.note(NoticeLevel::Info, text),
            AppMessage::Submitted(Ok(_)) => self.refresh_meters(),
            AppMessage::Submitted(Err(error)) | AppMessage::Command(Err(error)) => self.note(NoticeLevel::Error, error),
            AppMessage::ModelsRefreshed(generation, notices) => {
                if self.model_refresh.as_ref().is_some_and(|refresh| refresh.generation == generation) {
                    self.model_refresh = None;
                    if let (Some(session), Some(Modal::Picker { picker, purpose: Purpose::Models { favorites_only } })) = (&self.session, &mut self.modal) {
                        picker.replace_items(model_items(session, false, *favorites_only));
                        picker.hint = MODEL_HINT.to_owned();
                        for notice in notices {
                            self.note(NoticeLevel::Warning, notice);
                        }
                    }
                }
            }
            AppMessage::SessionSwitched(result) => {
                self.session_switch_pending = false;
                match result {
                    Ok(outcome) => self.outcome(outcome),
                    Err(error) => self.note(NoticeLevel::Error, error),
                }
            }
            AppMessage::SessionList { generation, rows, notice, moved } => {
                self.sessions_loaded(generation, rows, notice, moved);
            }
            AppMessage::LocalFinished(generation, result) => {
                if self.local_work.as_ref().is_some_and(|work| work.generation == generation) {
                    self.local_work = None;
                    match result {
                        Ok(text) => self.note(NoticeLevel::Info, text),
                        Err(error) => self.note(NoticeLevel::Error, error),
                    }
                    self.refresh_meters();
                }
            }
            AppMessage::LoggedIn(generation, result) => {
                // Only the login this still names is cleared: one that was superseded, by a
                // newer login or by saving an API key, has already lost its slot, and a
                // provider connected by typing an API key never had one.
                if generation.is_some_and(|generation| self.login.as_ref().is_some_and(|login| login.0 == generation)) {
                    self.login = None;
                }
                match result {
                    Ok(provider) => {
                        self.note(NoticeLevel::Info, format!("Connected {provider}."));
                        match &self.session {
                            Some(session) => {
                                if let Err(error) = session.refresh_provider() {
                                    self.note(NoticeLevel::Warning, error.to_string());
                                }
                            }
                            None => self.open_session(),
                        }
                    }
                    Err(error) => self.note(NoticeLevel::Error, format!("Login failed: {error}")),
                }
            }
            AppMessage::Moved(Ok(result)) => {
                if let Some(session) = &self.session {
                    {
                        let expanded = self.expanded;
                        let renderers = Renderers::for_session(session, expanded);
                        self.transcript.load(&session.messages(), &renderers);
                    }
                }
                self.note(NoticeLevel::Info, result.message);
                if let Some(text) = result.input_prefill {
                    self.editor.set_text(&text);
                }
                self.refresh_meters();
            }
            AppMessage::Moved(Err(error)) => self.note(NoticeLevel::Error, error),
            AppMessage::Restore(text) => {
                self.taking_back = false;
                // What is taken back is never dropped: it goes in front of what is being written.
                if !text.is_empty() {
                    let written = self.editor.text();
                    if written.trim().is_empty() {
                        self.editor.set_text(&text);
                    } else {
                        self.editor.prepend(&format!("{text}\n\n"));
                    }
                    self.refresh_completion();
                }
            }
        }
        self.keep_completion_current();
        self.next_question();
    }

    /// Put a question in line. It is shown when nothing else has the keyboard.
    fn ask(&mut self, question: Question) {
        let modal = match question {
            Question::Select { title, options, reply } => {
                let items = options.into_iter().enumerate().map(|(index, option)| item(option, "", index.to_string())).collect();
                Modal::Picker { picker: Picker::new(title, items), purpose: Purpose::Answer(reply) }
            }
            Question::SelectFree { title, options, reply } => {
                let items = options.into_iter().enumerate().map(|(index, option)| item(option, "", index.to_string())).collect();
                // The typed row only appears once there is text to put in it, so the hint is what
                // tells a person the option exists at all.
                let picker = Picker::new(title, items)
                    .with_other("answer in your own words")
                    .with_hint("Typing filters the choices. The last row answers with what you typed.");
                Modal::Picker { picker, purpose: Purpose::AnswerFree(reply) }
            }
            Question::Input { title, placeholder, masked, reply } => {
                let title = match placeholder {
                    Some(placeholder) => format!("{title} ({placeholder})"),
                    None => title,
                };
                Modal::Input { title, value: String::new(), masked, purpose: InputPurpose::Answer(reply) }
            }
            Question::Trust { request, reply } => {
                let parent = request.cwd.parent().map_or_else(String::new, |parent| parent.display().to_string());
                let items = vec![
                    item("Trust this folder", "", "exact"),
                    item("Trust the folder above it", parent, "parent"),
                    item("Trust it for this session only", "", "run"),
                    item("Do not trust this folder", "", "decline"),
                    item("Not now", "ask again next time", "skip"),
                ];
                let title = format!("Load this project's own instructions? ({})", request.resources.describe());
                let hint = format!("{} has files that tell the agent what to do. Only load them from a project you trust.", request.cwd.display());
                // The list opens on the row that changes nothing, and typing does not move it.
                let picker = Picker::new(title, items).with_hint(hint).starting_at(TRUST_NOT_NOW).without_filter();
                Modal::Picker { picker, purpose: Purpose::Trust(reply) }
            }
        };
        self.waiting.push_back(modal);
        self.next_question();
    }

    /// Show the question that has waited longest, if nothing has the keyboard. It takes no
    /// keys at first: it came up by itself, and keys already on their way were not meant for it.
    fn next_question(&mut self) {
        if self.modal.is_some() {
            return;
        }
        if let Some(modal) = self.waiting.pop_front() {
            self.modal = Some(modal);
            self.keys_held_until = Some(self.now() + QUESTION_GUARD);
            self.dirty = true;
        }
    }

    /// Open a list or an input box the user asked for. A question that was on screen is not
    /// dropped: it is next in line again.
    fn show(&mut self, modal: Modal) {
        self.model_refresh = None;
        if let Some(open) = self.modal.take()
            && open.is_question()
        {
            self.waiting.push_front(open);
        }
        self.modal = Some(modal);
        self.keys_held_until = None;
    }

    /// Whether this key goes nowhere because the question on screen is too new. Such a key
    /// starts the wait again: the question waits for a keyboard that has gone quiet.
    fn hold_key(&mut self) -> bool {
        let Some(until) = self.keys_held_until else { return false };
        let now = self.now();
        if now >= until {
            self.keys_held_until = None;
            return false;
        }
        self.keys_held_until = Some(now + QUESTION_GUARD);
        true
    }

    /// Say that a part of Tau panicked and was contained. Returns whether it was shown: only
    /// the first few are, and the caller keeps the others to print when the interface ends.
    pub fn failed_inside(&mut self, panic: &str) -> bool {
        self.failures += 1;
        let text = format!("A part of Tau failed. What it was doing may be unfinished; everything else goes on.\n{panic}");
        match self.failures.cmp(&FAILURES_SHOWN) {
            std::cmp::Ordering::Less => self.note(NoticeLevel::Error, text),
            std::cmp::Ordering::Equal => self.note(NoticeLevel::Error, format!("{text}\nFurther failures are not shown here. Tau prints them when you leave.")),
            std::cmp::Ordering::Greater => return false,
        }
        true
    }

    // ----- commands and their outcomes -----

    fn outcome(&mut self, outcome: CommandOutcome) {
        match outcome {
            CommandOutcome::NotACommand | CommandOutcome::Done(None) => {}
            CommandOutcome::Done(Some(text)) => self.note(NoticeLevel::Info, text),
            CommandOutcome::Frontend(action) => match action {
                FrontendAction::Quit => self.quit = true,
                FrontendAction::Open(kind) => self.open_picker(kind),
                FrontendAction::Local(command) => self.begin_local(command),
                FrontendAction::Login { provider, method } => self.begin_login(&provider, method.as_deref()),
                FrontendAction::SetTheme(name) => self.set_theme(&name),
                FrontendAction::ToggleSidebar => self.sidebar = !self.sidebar,
                FrontendAction::ShowHotkeys => {
                    let keys = self.keymap.describe();
                    self.note(NoticeLevel::Info, keys);
                }
                FrontendAction::Find(words) => self.open_find(&words),
                FrontendAction::Resync(note) => {
                    // The conversation is on another branch now; rebuild from the session, keeping
                    // the fold state, and leave the notices alone -- they are the interface's own.
                    let Some(session) = &self.session else { return };
                    let expanded = self.expanded;
                    let renderers = Renderers::for_session(session, expanded);
                    self.transcript.load(&session.messages(), &renderers);
                    self.refresh_meters();
                    if let Some(text) = note {
                        self.note(NoticeLevel::Info, text);
                    }
                }
                FrontendAction::Compose(text) => {
                    // The text goes where the person was typing, and stays there. The point of the
                    // command is that the template is a beginning, not a message: what they meant
                    // comes after the edit.
                    self.editor.set_text(&text);
                    self.note(NoticeLevel::Info, "Ready to edit. Enter sends it.");
                }
                FrontendAction::Copy { text, said } => {
                    let encoded = base64::engine::general_purpose::STANDARD.encode(&text);
                    self.terminal_output.push(format!("\x1b]52;c;{encoded}\x07"));
                    // The line comes with the text. `/copy 2` did not copy the last answer, and a
                    // note saying it had would be the frontend guessing about the session.
                    self.note(NoticeLevel::Info, said);
                }
                FrontendAction::SwitchSession(session) => self.attach(session),
            },
        }
        self.refresh_meters();
    }

    fn set_theme(&mut self, name: &str) {
        match self.themes.iter().find(|theme| theme.name == name) {
            Some(theme) => {
                self.theme = theme.clone();
                self.wanted_theme = name.to_owned();
                let name = name.to_owned();
                let _ = State::update(&self.options.paths.state_file(), |state| state.tui_theme = Some(name));
            }
            None => {
                let names: Vec<&str> = self.themes.iter().map(|theme| theme.name.as_str()).collect();
                self.note(NoticeLevel::Warning, format!("There is no theme named {name}. Themes: {}", names.join(", ")));
            }
        }
    }

    fn catalog(&self) -> Catalog {
        self.session.as_ref().map_or_else(
            || {
                let catalog = self.options.catalog.clone();
                if self.options.use_public_model_cache {
                    tau_coding::local::with_cached_provider(catalog, &self.options.config, &self.options.paths)
                } else {
                    catalog
                }
            },
            CodingSession::catalog,
        )
    }

    fn credentials(&self) -> CredentialStore {
        CredentialStore::new(self.options.paths.credentials_file())
    }

    /// `/find`: everything in this conversation that says the words, with a way to go to one.
    ///
    /// The list is built from the transcript's items rather than the lines on screen, so a match
    /// inside a collapsed tool output or a piece of thinking is found, and named as what it was.
    /// Choosing a row moves the view and nothing else: the conversation is not re-folded, re-sorted
    /// or marked up, because what scrolled past is the record of what happened.
    fn open_find(&mut self, words: &str) {
        let query: Vec<String> = words.to_lowercase().split_whitespace().map(str::to_owned).collect();
        // A search that finds nothing follows the conversation again, because the person is done
        // looking at the top of the transcript and wants the end of it back.
        self.scroll = 0;
        if query.is_empty() {
            return self.note(NoticeLevel::Info, "Ask for something to look for: `/find rate limiter`. Words are matched one at a time, and a row is a match when every one of them is in the same thing said.");
        }
        let found = self.transcript.says(&query, MAX_FOUND);
        if found.is_empty() {
            return self.note(NoticeLevel::Info, format!("Nothing in this conversation says \"{}\".", words.trim()));
        }
        let items: Vec<PickerItem> = found.iter().map(|hit| item(&hit.excerpt, &hit.kind, hit.item.to_string())).collect();
        let mut picker =
            Picker::new(format!("Find: {}", words.trim()), items).with_hint("Type to narrow · Enter puts it at the top of the transcript · Esc comes back");
        // The words already typed are the filter, so narrowing starts from here rather than being
        // asked for twice.
        for ch in words.trim().chars() {
            picker.type_char(ch);
        }
        self.show(Modal::Picker { picker, purpose: Purpose::Find });
    }

    /// Scroll so the item chosen from a `/find` list sits at the top of the view.
    ///
    /// This repeats the frame's own arithmetic (`start = max_scroll - scroll`, view.rs), because the
    /// answer to "where is that line" is only meaningful in the frame that is drawn now: resizing the
    /// window re-wraps everything, and the list a person is choosing from was built before that
    /// happened. The item index is what travels between the two, so the line is looked up here.
    fn goto_found(&mut self, value: &str) {
        let Ok(index) = value.parse::<usize>() else { return };
        let start = self.transcript.offset_of(index);
        let max_scroll = self.last_total.saturating_sub(self.viewport.max(1));
        self.scroll = max_scroll.saturating_sub(start);
        self.dirty = true;
    }

    pub(crate) fn open_picker(&mut self, kind: PickerKind) {
        let catalog = self.catalog();
        let credentials = self.credentials();
        let (title, items, purpose, hint) = match (kind, &self.session) {
            (PickerKind::Local, _) => return self.open_local(),
            (PickerKind::Login, _) => {
                let items = catalog
                    .providers
                    .iter()
                    .filter(|entry| !login_methods(entry).is_empty())
                    .map(|entry| item(&entry.display_name, &entry.name, &entry.name).marked(auth_status(entry, &credentials).is_usable()))
                    .collect();
                ("Connect a provider", items, Purpose::Login, "A mark means the provider is ready to use.")
            }
            (PickerKind::Logout, _) => {
                let saved = credentials.names();
                let items = catalog
                    .providers
                    .iter()
                    .filter(|entry| saved.iter().any(|name| name == entry.credential_key()))
                    .map(|entry| item(&entry.display_name, &entry.name, &entry.name))
                    .collect();
                ("Remove saved credentials", items, Purpose::Logout, "")
            }
            (PickerKind::Themes, _) => {
                let items = self.themes.iter().map(|theme| item(&theme.name, "", &theme.name).marked(theme.name == self.theme.name)).collect();
                ("Theme", items, Purpose::Themes, "")
            }
            (PickerKind::Sessions, _) => return self.open_sessions(),
            (kind @ (PickerKind::Tools | PickerKind::Skills | PickerKind::Prompts | PickerKind::Instructions), _) => return self.open_resources(kind),
            (_, None) => return,
            (PickerKind::Tree, Some(session)) => (
                "Go back to an earlier point",
                tree_items(session, false, true, false),
                Purpose::Tree { bookmarks_only: false, show_tools: true, show_times: false },
                TREE_HINT,
            ),
            (PickerKind::Models, Some(session)) => ("Model", model_items(session, false, false), Purpose::Models { favorites_only: false }, MODEL_HINT),
            (PickerKind::Favorites, Some(session)) => (
                "Manage favorite models",
                model_items(session, true, false),
                Purpose::Favorites { favorites_only: false },
                "Enter: mark favorite · Tab: all or favorites · Ctrl+P: cycle favorites",
            ),
        };
        let refresh = matches!(purpose, Purpose::Models { .. }).then(|| self.session.clone()).flatten().filter(CodingSession::can_refresh_model_choices);
        let picker = Picker::new(title, items).with_hint(if refresh.is_some() { "Refreshing model lists…" } else { hint });
        if picker.is_empty() && refresh.is_none() {
            let nothing = match purpose {
                Purpose::Logout => "There are no saved credentials.",
                Purpose::Models { .. } | Purpose::Favorites { .. } => "No provider is connected. Use /login.",
                _ => "There is nothing to choose from.",
            };
            return self.note(NoticeLevel::Info, nothing);
        }
        self.show(Modal::Picker { picker, purpose });
        if let Some(session) = refresh {
            let signal = CancellationToken::new();
            self.model_refresh_generation = self.model_refresh_generation.wrapping_add(1);
            let generation = self.model_refresh_generation;
            self.model_refresh = Some(PendingWork { generation, signal: signal.clone() });
            self.spawn_or(AppMessage::ModelsRefreshed(generation, vec!["Could not refresh the model lists.".to_owned()]), async move {
                AppMessage::ModelsRefreshed(generation, session.refresh_model_choices(&signal).await)
            });
        }
    }

    fn begin_login(&mut self, provider: &str, method: Option<&str>) {
        let Some(entry) = self.catalog().provider(provider).cloned() else {
            return self.note(NoticeLevel::Error, format!("Unknown provider: {provider}"));
        };
        let methods = login_methods(&entry);
        let method = match method {
            Some("oauth") => methods.iter().find(|method| **method == LoginMethod::OAuth).copied(),
            Some(_) => methods.iter().find(|method| **method == LoginMethod::ApiKey).copied(),
            None if methods.len() == 1 => methods.first().copied(),
            None if methods.is_empty() => None,
            None => {
                let items = methods.iter().map(|method| item(method.label(), "", if *method == LoginMethod::OAuth { "oauth" } else { "api_key" })).collect();
                self.show(Modal::Picker { picker: Picker::new(format!("Connect {}", entry.display_name), items), purpose: Purpose::LoginMethod(entry.name) });
                return;
            }
        };
        match method {
            Some(LoginMethod::OAuth) => {
                // A login already in flight is superseded, not left to run unreachable by
                // Esc or Ctrl+C: cancel it before its slot is taken by this one.
                if let Some((_, previous)) = self.login.take() {
                    previous.cancel();
                }
                self.login_generation += 1;
                let generation = self.login_generation;
                let signal = CancellationToken::new();
                self.login = Some((generation, signal.clone()));
                let (credentials, bridge) = (self.credentials(), self.bridge.clone());
                self.note(NoticeLevel::Info, format!("Logging in to {}. Esc cancels.", entry.display_name));
                // If the login fails inside Tau it is over all the same, and Esc is free again.
                let failed = AppMessage::LoggedIn(Some(generation), Err("Tau failed while logging in.".to_owned()));
                self.spawn_or(failed, async move {
                    let result = login_with_oauth(&credentials, &entry, &bridge, &signal).await;
                    AppMessage::LoggedIn(Some(generation), result.map(|()| entry.display_name.clone()))
                });
            }
            Some(LoginMethod::ApiKey) => {
                let title = format!("API key for {}", entry.display_name);
                self.show(Modal::Input { title, value: String::new(), masked: true, purpose: InputPurpose::ApiKey(entry.name) });
            }
            None => {
                let how = match &entry.api_key_env {
                    Some(name) => format!("Set the environment variable {name} and start Tau again."),
                    None => "It is configured outside Tau.".to_owned(),
                };
                self.note(NoticeLevel::Info, format!("{} has nothing to log in to. {how}", entry.display_name));
            }
        }
    }

    // ----- sending -----

    fn send(&mut self, text: String, follow_up: bool) {
        self.scroll = 0;
        // A template whose file says `edit: true` is a starting point, not a thing to send: its
        // expansion replaces what was typed and waits. `/edit` does the same for a template that
        // does not say it, which is the pair -- one by file, one by case.
        if let Some(session) = &self.session
            && let Some(expanded) = session.template_to_edit(&text)
        {
            self.editor.set_text(&expanded);
            return self.note(NoticeLevel::Info, "Edited from the template. Enter sends it.");
        }
        let command = parse_command(&text);
        if command.as_ref().is_some_and(|parsed| parsed.name == "resume" && parsed.args.is_empty()) {
            return self.open_sessions();
        }
        let Some(session) = self.session.clone() else {
            if let Some(parsed) = command.filter(|parsed| parsed.name == "local") {
                if parsed.args.is_empty() {
                    self.open_local();
                } else {
                    match LocalCommand::parse(&parsed.args) {
                        Ok(command) => self.begin_local(command),
                        Err(error) => self.note(NoticeLevel::Error, error.to_string()),
                    }
                }
                return;
            }
            // Nothing entered before the session is open is lost: it is sent when there is one.
            self.pending.push(text);
            return self.open_session();
        };
        if command.is_some_and(|parsed| matches!(parsed.name.as_str(), "new" | "resume" | "fork")) {
            return self.switch_session(async move { session.run_command(&text).await.map_err(|error| error.to_string()) });
        }
        // Always say how to queue. A run may start between this key and the call, and then
        // the message waits its turn instead of being refused.
        let behavior = if follow_up { StreamingBehavior::FollowUp } else { StreamingBehavior::Steer };
        let options = prompt_options(&session, &text, behavior);
        // Counted before the task exists: the wait starts when the person pressed Enter, not when a
        // runtime gets round to the work. `spawn_or` rather than `spawn`, because a call that broke
        // has to answer all the same — the interface is holding its breath for this message, and a
        // command that panics and sends nothing would hold it for good.
        self.submitting += 1;
        self.spawn_or(AppMessage::Submitted(Err("Tau failed while running that.".to_owned())), async move {
            AppMessage::Submitted(session.submit(&text, options).await.map_err(|error| error.to_string()))
        });
    }

    /// Send what was entered before the session was open, in the order it was entered: the
    /// first starts a run and the rest wait behind it.
    fn send_pending(&mut self) {
        let Some(session) = self.session.clone() else { return };
        let texts = std::mem::take(&mut self.pending);
        if texts.is_empty() {
            return;
        }
        self.scroll = 0;
        // A queued startup command can change the session too. Hold off moves until the
        // batch has reported its results in order.
        let bridge = self.bridge.clone();
        self.switch_session(async move {
            for text in texts {
                let options = prompt_options(&session, &text, StreamingBehavior::FollowUp);
                bridge.send(AppMessage::Submitted(session.submit(&text, options).await.map_err(|error| error.to_string())));
            }
            Ok(CommandOutcome::Done(None))
        });
    }

    /// The lines extensions asked to have drawn, in registration order, each cut to the width the
    /// strip will get.
    ///
    /// Fetched at draw time and never stored, for the same reason a tool's redrawn result is: a
    /// widget that says "3 files changed" has to be the truth on the frame it appears on, and a
    /// cached line is a claim about when the last redraw happened.
    pub(crate) fn widget_lines(&self, width: usize) -> Vec<String> {
        let Some(session) = &self.session else { return Vec::new() };
        let view = session.widget_view();
        session.draw_opinions().widget_lines(&view).into_iter().map(|line| line.chars().take(width.saturating_sub(1)).collect::<String>()).collect()
    }

    fn submit(&mut self, follow_up: bool) {
        if self.local_work.is_some() {
            return self.note(NoticeLevel::Info, "A local command is already in progress. Esc stops waiting.");
        }
        self.completion = None;
        if self.editor.reveal_pastes_for_command() {
            return self.note(NoticeLevel::Info, "Paste expanded. Review the command, then press Enter to run it.");
        }
        let text = self.editor.take();
        if text.trim().is_empty() {
            if self.session.is_none() {
                self.open_session();
            }
            return;
        }
        self.send(text, follow_up);
    }

    fn interrupt(&mut self) {
        if let Some(work) = &self.local_work {
            return work.signal.cancel();
        }
        if let Some((_, login)) = self.login.take() {
            return login.cancel();
        }
        let Some(session) = self.session.clone().filter(|_| self.running) else { return };
        session.cancel();
        // What was queued for the run comes back to the prompt instead of being lost or sent later.
        self.spawn(async move {
            let queued = session.clear_queued_messages().await;
            let texts: Vec<String> = queued.steering.iter().chain(&queued.follow_up).map(|message| message.text()).collect();
            AppMessage::Restore(texts.join("\n\n"))
        });
    }

    // ----- keys -----

    pub fn on_terminal_event(&mut self, event: Event) {
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => self.on_key(key),
            Event::Paste(text) => {
                self.quit_armed = None;
                // A paste that arrives while a question is too new was on its way to the prompt.
                let held = self.modal.is_some() && self.hold_key();
                match &mut self.modal {
                    Some(Modal::Input { value, .. }) if !held => value.push_str(text.trim_end_matches(['\r', '\n'])),
                    Some(Modal::Picker { .. }) if !held => {}
                    _ => {
                        match dropped_paths(&text) {
                            // Files dragged into the terminal: their paths, set apart from
                            // what is around them.
                            Some(paths) => {
                                let before = self.editor.before_cursor();
                                let gap = if before.is_empty() || before.ends_with(char::is_whitespace) { "" } else { " " };
                                self.editor.insert_str(&format!("{gap}{paths} "));
                            }
                            None => self.editor.paste(&text),
                        }
                        self.refresh_completion();
                    }
                }
                self.dirty = true;
            }
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                    let down = mouse.kind == MouseEventKind::ScrollDown;
                    let by = if down { WHEEL_LINES as isize } else { -(WHEEL_LINES as isize) };
                    if let Some(Modal::Preview(view)) = &mut self.modal {
                        view.scroll(by);
                        self.dirty = true;
                    } else {
                        self.scroll_by(-by);
                    }
                }
                MouseEventKind::Down(MouseButton::Left) if self.modal.is_none() && self.sidebar && mouse.modifiers.is_empty() => {
                    let hit = self
                        .resource_links
                        .iter()
                        .position(|rect| rect.is_some_and(|rect| rect.contains(ratatui::layout::Position::new(mouse.column, mouse.row))));
                    if let Some(index) = hit {
                        self.open_resources(resources::KINDS[index]);
                        self.dirty = true;
                    }
                }
                _ => {}
            },
            Event::Resize(..) => {
                self.resource_links = [None; 4];
                if let Some(Modal::Preview(view)) = &mut self.modal {
                    view.confirmable = false;
                }
                self.dirty = true;
            }
            _ => {}
        }
    }

    fn scroll_by(&mut self, lines: isize) {
        self.scroll = self.scroll.saturating_add_signed(lines);
        self.dirty = true;
    }

    pub fn on_key(&mut self, key: KeyEvent) {
        self.dirty = true;
        // "Press Ctrl+C again" is about the next key and about now: any other key takes the
        // offer back, and so do two seconds.
        let again = self.modal.is_none() && self.keymap.action(&key) == Some(Action::Clear);
        if !again || self.quit_offer_is_over() {
            self.quit_armed = None;
        }
        // The suggestions are for the text before the cursor: when the key arrives, and after
        // whatever the key did to that text.
        self.keep_completion_current();
        self.key(key);
        self.keep_completion_current();
    }

    fn quit_offer_is_over(&self) -> bool {
        self.quit_armed.is_some_and(|armed| self.now().saturating_duration_since(armed) > QUIT_WINDOW)
    }

    /// What the status line says while the offer to quit is up: the key that will quit, read
    /// from the keymap in effect, so a rebound `clear` is named correctly.
    pub(crate) fn quit_hint(&self) -> String {
        format!("Press {} again to quit.", self.keymap.key_for(Action::Clear))
    }

    /// Work the suggestions out again when they were worked out for other text than what is
    /// before the cursor now. A list that was closed stays closed.
    fn keep_completion_current(&mut self) {
        let (row, _) = self.editor.cursor();
        if self.completion.as_ref().is_some_and(|completion| !completion.is_for(row, self.editor.before_cursor())) {
            self.refresh_completion();
        }
    }

    /// Offer a key to the extensions, after every binding has declined it. `true` means one took it.
    ///
    /// The position is the whole design: bound keys -- interrupt, quit, the fold, the pickers --
    /// are answered above this line and never offered, so no extension can make Tau harder to
    /// leave, and a question on the screen keeps its answer keys. What is left is what would
    /// otherwise have gone to the editor as text, which is a thing an extension can reasonably
    /// want, and taking it does not trap anyone.
    fn took_a_key(&mut self, key: &KeyEvent) -> bool {
        let Some(session) = &self.session else { return false };
        session.key_to_extensions(&crate::keys::view_of(key)) == tau_coding::extensions::KeyAction::Consume
    }

    fn key(&mut self, key: KeyEvent) {
        if self.modal.is_some() {
            if !self.hold_key() {
                self.modal_key(key);
                if !matches!(self.modal, Some(Modal::Picker { purpose: Purpose::Models { .. }, .. })) {
                    self.model_refresh = None;
                }
            } else if let KeyCode::Char(ch) = key.code
                && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            {
                // What is typed while a question is too new was on its way to the prompt, and
                // goes there. Every other key does nothing: it must not answer the question,
                // and it must not send or interrupt anything behind it either.
                self.editor.insert_char(ch);
            }
            return self.next_question();
        }
        if self.completion_key(&key) {
            return;
        }
        match self.keymap.action(&key) {
            Some(action) => self.act(action),
            None if self.took_a_key(&key) => {}
            None => {
                // A prompt that comes back from the history is not being typed. It gets no
                // suggestions: their list would take the arrow keys from the history.
                // Up/Down move through lines or history; with Shift they extend a selection.
                // Either way the suggestions for the old position no longer apply.
                let moved_through_lines = matches!(key.code, KeyCode::Up | KeyCode::Down);
                self.edit_key(key);
                let text = self.editor.text();
                if moved_through_lines {
                    self.completion = None;
                    self.suppressed_completion_for = Some(text);
                } else if self.completion.is_none() && self.suppressed_completion_for.as_deref() == Some(text.as_str()) {
                    // A key that only moves the cursor, or does nothing: the text a history
                    // recall shut the list for is still exactly what it was.
                } else {
                    self.suppressed_completion_for = None;
                    self.refresh_completion();
                }
            }
        }
    }

    /// Keys that belong to the suggestion list while it is open. Returns whether the key was used.
    fn completion_key(&mut self, key: &KeyEvent) -> bool {
        let action = self.keymap.suggestion_action(key);
        let Some(completion) = &mut self.completion else { return false };
        match (action, key.code) {
            (Some(Action::CompletionPrevious), _) => completion.move_by(-1),
            (Some(Action::CompletionNext), _) => completion.move_by(1),
            (Some(Action::AcceptCompletion), _) => self.accept_completion(),
            (_, KeyCode::Esc) => self.completion = None,
            (_, KeyCode::Enter) if key.modifiers.is_empty() => {
                // A command typed in full is sent as it is; anything else is completed first.
                // Typed in full is the highlighted suggestion, or, while the highlight is
                // where the list opened, any name the session runs as a command: another
                // name of the same command (`/exit`), or the name in capitals.
                let typed = self.editor.text();
                let typed = typed.trim_end();
                let highlighted = completion.selected().is_some_and(|candidate| candidate.replacement.trim_end() == typed);
                let a_name = completion.selected == 0
                    && !typed.contains(char::is_whitespace)
                    && match &self.session {
                        Some(session) => session.is_command(typed),
                        None => typed.starts_with('/') && find_builtin(typed).is_some(),
                    };
                if highlighted || a_name {
                    return false;
                }
                self.accept_completion();
            }
            _ => return false,
        }
        true
    }

    fn accept_completion(&mut self) {
        if let Some(completion) = self.completion.take()
            && let Some(candidate) = completion.selected()
        {
            self.editor.replace_before_cursor(completion.start_col, &candidate.replacement);
        }
    }

    /// Work out what could complete the text before the cursor.
    /// The suggestions for a path being typed: the project's index for a path inside it, and the
    /// directory named for one that leaves it.
    ///
    /// The index is what makes typing instant, and it stops at the project's edge on purpose — a
    /// folder of a hundred thousand files is not walked because someone opened Tau in its middle.
    /// So `@../sibling/` and `~/notes/` are not missing from the index; they were never in it, and
    /// they are answered by reading the one directory the path names. Which is a filesystem call in
    /// the keystroke path, kept to exactly one directory, and only for a path that could not be
    /// answered another way.
    fn files_for(&self, query: &str, files: &FileIndex) -> Vec<Candidate> {
        if leaves_project(query) {
            let root = self.session.as_ref().map(CodingSession::cwd).unwrap_or(&self.options.cwd);
            return outside(root, query, tau_coding::paths::user_home().as_deref());
        }
        files.search(query)
    }

    pub(crate) fn refresh_completion(&mut self) {
        if self.editor.has_selection() {
            self.completion = None;
            return;
        }
        let before = self.editor.before_cursor().to_owned();
        let (row, _) = self.editor.cursor();
        let first_line = row == 0;
        let candidates = if first_line && before.starts_with('/') && !before.contains(char::is_whitespace) {
            Some((0, filter_commands(&self.commands, &before[1..])))
        } else {
            match (file_reference(&before), &self.files) {
                (Some((start, query)), Some(files)) => Some((start, self.files_for(query, files))),
                _ => match (first_line.then(|| shell_path(&before)).flatten(), &self.files) {
                    (Some((start, word)), Some(files)) => Some((start, self.files_for(word, files))),
                    _ => None,
                },
            }
        };
        // Other text, other suggestions: the highlight starts on the best one again. For the
        // same text it stays where the user put it.
        let selected = self.completion.as_ref().filter(|completion| completion.is_for(row, &before)).map_or(0, |completion| completion.selected);
        self.completion = candidates.filter(|(_, candidates)| !candidates.is_empty()).map(|(start_col, candidates)| {
            let selected = selected.min(candidates.len() - 1);
            Completion { row, before: before.clone(), start_col, candidates, selected }
        });
    }

    fn act(&mut self, action: Action) {
        match action {
            Action::Submit => self.submit(false),
            Action::Newline => self.editor.newline(),
            Action::FollowUp if self.running => self.submit(true),
            Action::FollowUp => self.editor.newline(),
            Action::Interrupt => self.interrupt(),
            Action::Clear => {
                if !self.editor.is_empty() {
                    self.editor.clear();
                    self.completion = None;
                } else if self.running || self.login.is_some() || self.local_work.is_some() {
                    self.interrupt();
                } else if self.quit_armed.is_some() {
                    self.quit = true;
                } else {
                    self.quit_armed = Some(self.now());
                }
            }
            Action::Quit if self.editor.is_empty() => self.quit = true,
            Action::Quit => self.editor.delete(),
            Action::ToggleThinking => self.show_thinking = !self.show_thinking,
            Action::ToggleToolOutput => self.expanded = !self.expanded,
            Action::NextModel | Action::PreviousModel => {
                let Some(session) = self.session.clone() else { return };
                let reverse = action == Action::PreviousModel;
                self.spawn(async move {
                    let text = match session.cycle_favorite_model(reverse).await {
                        Ok(Some(model)) => format!("Model: {}", model.key()),
                        Ok(None) => "There are no other favorite models. Mark some with /favorites.".to_owned(),
                        Err(error) => error.to_string(),
                    };
                    AppMessage::Command(Ok(CommandOutcome::Done(Some(text))))
                });
            }
            Action::NextThinkingLevel => {
                let Some(session) = self.session.clone() else { return };
                self.spawn(async move {
                    let text = match session.cycle_thinking_level().await {
                        Ok(Some(level)) => format!("Thinking level: {level}"),
                        Ok(None) => "This model has no thinking levels.".to_owned(),
                        Err(error) => error.to_string(),
                    };
                    AppMessage::Command(Ok(CommandOutcome::Done(Some(text))))
                });
            }
            Action::ResumeSession => self.open_picker(PickerKind::Sessions),
            Action::CommandMenu => {
                if self.editor.is_empty() {
                    self.editor.insert_char('/');
                }
                self.refresh_completion();
            }
            Action::ScrollUp => self.scroll_by(self.viewport.saturating_sub(2).max(1) as isize),
            Action::ScrollDown => self.scroll_by(-(self.viewport.saturating_sub(2).max(1) as isize)),
            Action::ScrollTop => self.scroll = usize::MAX,
            Action::ScrollBottom => self.scroll = 0,
            Action::Redraw => self.clear_screen = true,
            // These are looked up by themselves, and only while the list of suggestions is open.
            Action::AcceptCompletion | Action::CompletionNext | Action::CompletionPrevious => {}
        }
    }

    fn edit_key(&mut self, key: KeyEvent) {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if key.modifiers.contains(KeyModifiers::SHIFT)
            && matches!(key.code, KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down | KeyCode::Home | KeyCode::End)
        {
            self.editor.select_by(|editor| match key.code {
                KeyCode::Left if alt || control => editor.word_left(),
                KeyCode::Right if alt || control => editor.word_right(),
                KeyCode::Left => editor.left(),
                KeyCode::Right => editor.right(),
                KeyCode::Up => {
                    editor.up();
                }
                KeyCode::Down => {
                    editor.down();
                }
                KeyCode::Home => editor.home(),
                KeyCode::End => editor.end(),
                _ => {}
            });
            return;
        }
        // On an empty prompt, Up takes back the message queued last, to change it or drop it.
        if key.code == KeyCode::Up && self.editor.is_empty() && !self.meters.queued.is_empty() {
            // One at a time: a second Up before the first message is back takes nothing more.
            if let Some(session) = self.session.clone().filter(|_| !self.taking_back) {
                self.taking_back = true;
                self.spawn_or(AppMessage::Restore(String::new()), async move { AppMessage::Restore(session.pop_queued_message().await.unwrap_or_default()) });
            }
            return;
        }
        let editor = &mut self.editor;
        match key.code {
            KeyCode::Char('a') if control => editor.home(),
            KeyCode::Char('e') if control => editor.end(),
            KeyCode::Char('k') if control => editor.kill_to_end(),
            KeyCode::Char('u') if control => editor.kill_to_start(),
            KeyCode::Char('w') if control => editor.delete_word_back(),
            KeyCode::Char('b') if alt => editor.word_left(),
            KeyCode::Char('f') if alt => editor.word_right(),
            KeyCode::Char(ch) if !control && !alt => editor.insert_char(ch),
            KeyCode::Backspace if alt || control => editor.delete_word_back(),
            KeyCode::Backspace => editor.backspace(),
            KeyCode::Delete => editor.delete(),
            KeyCode::Left if alt || control => editor.word_left(),
            KeyCode::Right if alt || control => editor.word_right(),
            KeyCode::Left => editor.left(),
            KeyCode::Right => editor.right(),
            KeyCode::Home => editor.home(),
            KeyCode::End => editor.end(),
            // At the first and last line the arrows reach into the history.
            KeyCode::Up => {
                let _ = editor.up() || editor.history_previous();
            }
            KeyCode::Down => {
                let _ = editor.down() || editor.history_next();
            }
            _ => {}
        }
    }

    fn modal_key(&mut self, key: KeyEvent) {
        if self.sessions_shortcut(key) {
            return;
        }
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let resource_key = if control && key.code == KeyCode::Char('c') {
            KeyCode::Esc
        } else if key.code == KeyCode::Char('y') && (!key.modifiers.is_empty() || key.kind != KeyEventKind::Press) {
            KeyCode::Null
        } else {
            key.code
        };
        if self.resource_shortcut(resource_key) {
            return;
        }
        if (key.code == KeyCode::Esc || (control && key.code == KeyCode::Char('c')))
            && matches!(self.modal, Some(Modal::Picker { purpose: Purpose::ConfirmSessionMove { .. }, .. }))
            && let Some(Modal::Picker { purpose: Purpose::ConfirmSessionMove { previous, .. }, .. }) = self.modal.take()
        {
            return self.show(*previous);
        }
        let Some(modal) = &mut self.modal else { return };
        if let Modal::Picker { picker, purpose } = modal
            && let Some(session) = &self.session
            && picker_shortcut(session, picker, purpose, key)
        {
            return;
        }
        match modal {
            Modal::Preview(_) => {}
            Modal::Input { value, .. } => match key.code {
                KeyCode::Esc => self.modal = None,
                KeyCode::Char('c') if control => self.modal = None,
                KeyCode::Enter => {
                    if let Some(Modal::Input { value, purpose, .. }) = self.modal.take() {
                        self.input_entered(purpose, value);
                    }
                }
                KeyCode::Backspace => {
                    value.pop();
                }
                KeyCode::Char('u') if control => value.clear(),
                KeyCode::Char(ch) if !control => value.push(ch),
                _ => {}
            },
            Modal::Picker { picker, .. } => match key.code {
                KeyCode::Esc => self.modal = None,
                KeyCode::Char('c') if control => self.modal = None,
                KeyCode::Up => picker.move_by(-1),
                KeyCode::Down => picker.move_by(1),
                KeyCode::PageUp => picker.move_by(-10),
                KeyCode::PageDown => picker.move_by(10),
                KeyCode::Home => picker.move_by(isize::MIN / 2),
                KeyCode::End => picker.move_by(isize::MAX / 2),
                KeyCode::Backspace => picker.backspace(),
                KeyCode::Enter => {
                    // With no row to choose, Enter does nothing: the list stays, and a
                    // question is not taken for answered.
                    let typed = picker.filter().trim().to_owned();
                    if let Some(chosen) = picker.selected().cloned()
                        && let Some(Modal::Picker { purpose, .. }) = self.modal.take()
                    {
                        self.chosen(purpose, chosen, &typed);
                    }
                }
                KeyCode::Char(ch) if !control => picker.type_char(ch),
                _ => {}
            },
        }
    }

    fn input_entered(&mut self, purpose: InputPurpose, value: String) {
        match purpose {
            InputPurpose::Answer(reply) => {
                let _ = reply.send(Some(value));
            }
            InputPurpose::LocalQuery(search) => {
                let value = value.trim().to_owned();
                if search {
                    self.begin_local(LocalCommand::Search(value));
                } else {
                    self.begin_local(LocalCommand::Mutate(Operation::Download, value));
                }
            }
            InputPurpose::ApiKey(provider) => {
                let saved = match self.catalog().provider(&provider) {
                    Some(entry) => save_api_key(&self.credentials(), entry, &value).map(|()| entry.display_name.clone()),
                    None => Err(format!("Unknown provider: {provider}")),
                };
                self.on_message(AppMessage::LoggedIn(None, saved));
            }
            InputPurpose::SummaryFocus(entry) => {
                let Some(session) = self.session.clone() else { return };
                self.note(NoticeLevel::Info, "Summarizing the branch you are leaving…");
                self.spawn(async move {
                    let focus = Some(value.trim()).filter(|focus| !focus.is_empty());
                    AppMessage::Moved(session.branch_to(&entry, true, focus, false).await.map_err(|error| error.to_string()))
                });
            }
            InputPurpose::Label(entry) => {
                let Some(session) = self.session.clone() else { return };
                self.spawn(async move {
                    let label = Some(value.trim()).filter(|label| !label.is_empty());
                    let told = match label {
                        Some(label) => format!("Bookmarked that point as: {label}. /tree shows it."),
                        None => "Removed the bookmark from that point.".to_owned(),
                    };
                    AppMessage::Command(session.set_label(&entry, label).await.map(|_| CommandOutcome::Done(Some(told))).map_err(|error| error.to_string()))
                });
            }
        }
    }

    fn chosen(&mut self, purpose: Purpose, chosen: PickerItem, typed: &str) {
        let session = self.session.clone();
        match (purpose, session) {
            (Purpose::Answer(reply), _) => {
                let _ = reply.send(chosen.value.parse().ok());
            }
            (Purpose::AnswerFree(reply), _) => {
                // The typed row carries the filter text, and it is only on screen while that text
                // is not empty, so choosing it always answers something.
                let answer = match chosen.value.as_str() {
                    TYPED => (!typed.is_empty()).then(|| Choice::Typed(typed.to_owned())),
                    index => index.parse::<usize>().ok().map(Choice::Selected),
                };
                let _ = reply.send(answer);
            }
            (Purpose::Trust(reply), _) => {
                let choice = match chosen.value.as_str() {
                    "exact" => Some(TrustChoice::TrustExact),
                    "parent" => Some(TrustChoice::TrustParent),
                    "run" => Some(TrustChoice::TrustRun),
                    "decline" => Some(TrustChoice::DeclineExact),
                    _ => Some(TrustChoice::DeclineRun),
                };
                let _ = reply.send(choice);
            }
            (Purpose::Themes, _) => self.set_theme(&chosen.value),
            (Purpose::Find, _) => self.goto_found(&chosen.value),
            (Purpose::Login, _) => self.begin_login(&chosen.value, None),
            (Purpose::LoginMethod(provider), _) => self.begin_login(&provider, Some(&chosen.value)),
            (Purpose::Local { endpoint, snapshot }, _) => self.choose_local(endpoint, snapshot, &chosen.value),
            (Purpose::LocalModel { endpoint, model }, _) => self.choose_local_model(endpoint, model, &chosen.value),
            (Purpose::Sessions(browser), _) => {
                if let Some(info) = browser.selected(&chosen.value) {
                    self.resume_file(info);
                }
            }
            (Purpose::ConfirmSessionMove { selected, previous }, _) => self.finish_session_move(*selected, *previous, chosen.value == "yes"),
            (Purpose::Resources(_) | Purpose::Favorites { .. }, _) | (_, None) => {}
            (Purpose::Logout, Some(session)) => match session.logout(&chosen.value) {
                Ok(text) => self.note(NoticeLevel::Info, text),
                Err(error) => self.note(NoticeLevel::Error, error.to_string()),
            },
            (Purpose::Models { .. }, Some(session)) => {
                if let Some((provider, model)) = chosen.value.split_once('\n') {
                    let (provider, model) = (provider.to_owned(), model.to_owned());
                    self.spawn(async move {
                        let changed = session.set_model(&provider, &model).await;
                        AppMessage::Command(
                            changed.map(|model| CommandOutcome::Done(Some(format!("Model: {}", model.key())))).map_err(|error| error.to_string()),
                        )
                    });
                }
            }
            (Purpose::Tree { .. }, Some(_)) => {
                let items = vec![
                    item("Go back", "leave the rest as a branch", "no"),
                    item("Go back and keep a summary", "the model writes what the branch did", "yes"),
                    item("Go back and keep a summary of…", "say what the summary should pay attention to", "focus"),
                    item("Bookmark this point", "a label to find it again", "label"),
                ];
                self.show(Modal::Picker { picker: Picker::new("This point of the conversation", items), purpose: Purpose::Summarize(chosen.value) });
            }
            (Purpose::Summarize(entry), Some(session)) => match chosen.value.as_str() {
                "focus" => {
                    let title = "What should the summary pay attention to?".to_owned();
                    self.show(Modal::Input { title, value: String::new(), masked: false, purpose: InputPurpose::SummaryFocus(entry) });
                }
                "label" => {
                    let current = session.tree().into_iter().find(|row| row.entry_id == entry).and_then(|row| row.label).unwrap_or_default();
                    let title = "Bookmark (leave empty to remove it)".to_owned();
                    self.show(Modal::Input { title, value: current, masked: false, purpose: InputPurpose::Label(entry) });
                }
                choice => {
                    let summarize = choice == "yes";
                    if summarize {
                        self.note(NoticeLevel::Info, "Summarizing the branch you are leaving…");
                    }
                    self.spawn(async move { AppMessage::Moved(session.branch_to(&entry, summarize, None, false).await.map_err(|error| error.to_string())) });
                }
            },
        }
    }

    /// Advance what moves by itself. Returns whether the screen changed.
    pub fn tick(&mut self) -> bool {
        // The question on screen starts taking keys: it is drawn differently from now on.
        let now = self.now();
        let mut released = self.keys_held_until.is_some_and(|until| now >= until);
        if released {
            self.keys_held_until = None;
        }
        // A question nobody waits for any more goes away.
        self.waiting.retain(|modal| !modal.is_abandoned());
        if self.modal.as_ref().is_some_and(Modal::is_abandoned) {
            self.modal = None;
            self.keys_held_until = None;
            self.next_question();
            released = true;
        }
        // The offer to quit lasts two seconds, whatever else is going on.
        if self.quit_offer_is_over() {
            self.quit_armed = None;
            released = true;
        }
        if self.busy() {
            self.spinner = self.spinner.wrapping_add(1);
            self.queue_title();
            return true;
        }
        released
    }

    /// Close the session before leaving. Says which session was left, if it was saved, so
    /// that the caller can say how to come back to it.
    pub async fn shutdown(&mut self) -> Leaving {
        self.shutdown_within(CLOSE_LIMIT).await
    }

    /// Close the session, and wait for that no longer than `limit`: a run or an extension
    /// that does not stop must not keep the user from leaving.
    pub async fn shutdown_within(&mut self, limit: Duration) -> Leaving {
        // Nobody is at the keyboard any more. Whoever asked something, or asks while the
        // session closes, gets no answer instead of waiting for one.
        self.modal = None;
        self.keys_held_until = None;
        self.waiting.clear();
        self.model_refresh = None;
        self.local_work = None;
        self.messages.close();
        while self.messages.try_recv().is_ok() {}
        let Some(session) = self.session.take() else { return Leaving { saved: None, closed: true, unsaved: 0 } };
        let closed = match tokio::time::timeout(limit, session.close()).await {
            Ok(result) => {
                let warning = result.map_or_else(|error| Some(error.to_string()), |report| report.warning());
                if let Some(warning) = warning {
                    use std::io::Write;
                    let _ = writeln!(std::io::stderr(), "tau: {warning}");
                }
                true
            }
            Err(_) => false,
        };
        // A file that was moved away while the session was open is not one to come back to.
        let there = session.session_file().is_some_and(|path| path.try_exists().unwrap_or(true));
        Leaving { saved: there.then(|| session.session_id()), closed, unsaved: session.unsaved_entries() }
    }
}

/// Something that happened in the background.
#[derive(Debug)]
pub enum Incoming {
    Message(AppMessage),
    Event(Box<SessionEvent>),
}

/// The tab title for a state, where the whole of it is decided: Tau, the name it was given, and while
/// a run or an opening is in flight a mark that moves. Before a session is open there is no name, and
/// the folder is what the label holds.
///
/// This is a function of three values rather than a read of the app so that the two rules that matter
/// — the mark is only there while the interface is busy, and it moves every three frames rather than
/// every one — can be looked at without a session, a terminal or a clock.
fn title_for(busy: bool, frame: usize, label: &str) -> String {
    let named = match label.is_empty() {
        true => "tau".to_owned(),
        false => format!("tau · {label}"),
    };
    match busy {
        // Three frames of the clock to a step of the title: at thirty frames a second the
        // transcript's own spinner moves too fast for a tab bar to be worth reading, and a title that
        // changes thirty times a second is traffic the terminal has no use for.
        true => format!("{} {named}", crate::view::SPINNER[frame / 3 % crate::view::SPINNER.len()]),
        false => named,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_title_names_tau_and_the_session() {
        assert_eq!(title_for(false, 0, "payments"), "tau · payments");
        // With nothing named yet — before the session is open — the word alone is what a tab can say.
        assert_eq!(title_for(false, 0, ""), "tau");
    }

    #[test]
    fn the_mark_is_only_there_while_there_is_work() {
        let idle = title_for(false, 7, "payments");
        let working = title_for(true, 7, "payments");
        assert!(working.ends_with("tau · payments"), "{working}");
        assert!(!idle.starts_with(crate::view::SPINNER[0]), "the idle title carries a mark: {idle}");
        assert!(crate::view::SPINNER.iter().any(|mark| working.starts_with(*mark)), "{working} should begin with a spinner frame");
        // The mark is at the front, because a narrow tab bar cuts the name off and not the mark.
        assert!(working.chars().next().is_some_and(|first| !first.is_ascii()), "{working}");
    }

    #[test]
    fn the_mark_moves_every_three_frames_and_not_every_one() {
        // The clock counts frames of the redraw loop; the title steps more slowly than the
        // transcript's own spinner, which is read at a different distance.
        assert_eq!(title_for(true, 0, "x"), title_for(true, 1, "x"));
        assert_eq!(title_for(true, 1, "x"), title_for(true, 2, "x"));
        assert_ne!(title_for(true, 2, "x"), title_for(true, 3, "x"));
        // And it comes round again rather than growing without limit.
        let cycle = crate::view::SPINNER.len() * 3;
        assert_eq!(title_for(true, 4, "x"), title_for(true, 4 + cycle, "x"));
        assert_eq!(title_for(true, 4 + cycle * 7, "x"), title_for(true, 4, "x"));
    }

    #[test]
    fn the_terminal_is_asked_for_a_title_once_per_change_and_not_while_nothing_moves() {
        // A title rewritten every frame is traffic to the terminal for a thing nobody watches that
        // closely, and on a slow connection it is the kind of write that shows up as the interface
        // falling behind.
        let directory = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
        let paths = tau_coding::paths::TauPaths::new(directory.path().join(".tau"), directory.path().join(".agents"));
        let catalog = Catalog::builtin().unwrap_or_else(|error| panic!("{error}"));
        let mut app = App::new(SessionOptions::new(paths, directory.path(), tau_coding::config::Config::default(), catalog), None);

        app.queue_title();
        let asked = app.terminal_output.len();
        assert_eq!(asked, 1, "the first title is worth asking for");
        for _ in 0..20 {
            app.queue_title();
        }
        assert_eq!(app.terminal_output.len(), asked, "the same title was asked twenty-one times");

        // What the interface is doing is a change; so is the name it is called by. Nothing else is.
        app.running = true;
        app.queue_title();
        assert_eq!(app.terminal_output.len(), asked + 1, "a run starting did not change what the tab says");
        let asked = app.terminal_output.len();
        app.spinner += 3;
        app.queue_title();
        assert_eq!(app.terminal_output.len(), asked + 1, "the mark did not move the title");
        app.tab_label = "payments".to_owned();
        app.queue_title();
        assert_eq!(app.terminal_output.len(), asked + 2, "a renamed session is a new title");
    }

    #[tokio::test]
    async fn what_the_interface_waits_for_is_over_also_when_it_fails_inside_tau() {
        let directory = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
        let paths = tau_coding::paths::TauPaths::new(directory.path().join(".tau"), directory.path().join(".agents"));
        let catalog = Catalog::builtin().unwrap_or_else(|error| panic!("{error}"));
        let mut app = App::new(SessionOptions::new(paths, directory.path(), tau_coding::config::Config::default(), catalog), None);
        // A queued message that is being taken back, and a login: the interface waits for
        // both, and both tasks fail inside Tau.
        app.taking_back = true;
        app.spawn_or(AppMessage::Restore(String::new()), async { panic!("the call broke") });
        app.login = Some((1, CancellationToken::new()));
        app.spawn_or(AppMessage::LoggedIn(Some(1), Err("Tau failed while logging in.".to_owned())), async { panic!("the login broke") });
        for _ in 0..2 {
            let reported = tokio::time::timeout(Duration::from_secs(10), app.next()).await;
            let Ok(Incoming::Message(message)) = reported else { panic!("nothing came back") };
            app.on_message(message);
        }
        assert!(!app.taking_back, "Up takes a queued message back again");
        assert!(app.login.is_none(), "Esc is not used up on a login that is over");
    }

    #[tokio::test]
    async fn a_login_that_a_newer_one_or_an_api_key_superseded_does_not_clear_its_slot() {
        let directory = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
        let paths = tau_coding::paths::TauPaths::new(directory.path().join(".tau"), directory.path().join(".agents"));
        let catalog = Catalog::builtin().unwrap_or_else(|error| panic!("{error}"));
        let mut app = App::new(SessionOptions::new(paths, directory.path(), tau_coding::config::Config::default(), catalog), None);
        // Login 1 is in flight. Login 2 supersedes it, as a second `begin_login` would.
        let (first, second) = (CancellationToken::new(), CancellationToken::new());
        app.login = Some((1, first.clone()));
        app.login_generation = 1;
        app.login = Some((2, second.clone()));
        app.login_generation = 2;
        // Login 1's belated result must not clear login 2's slot, nor cancel it.
        app.on_message(AppMessage::LoggedIn(Some(1), Err("too late".to_owned())));
        assert_eq!(app.login.as_ref().map(|(generation, _)| *generation), Some(2), "login 2's slot is still there");
        assert!(!second.is_cancelled());
        // Saving an API key for another provider is not a login this slot tracks either.
        app.on_message(AppMessage::LoggedIn(None, Ok("Another Provider".to_owned())));
        assert_eq!(app.login.as_ref().map(|(generation, _)| *generation), Some(2));
        // Login 2's own result clears its slot.
        app.on_message(AppMessage::LoggedIn(Some(2), Ok("Second Provider".to_owned())));
        assert!(app.login.is_none());
    }

    #[tokio::test]
    async fn leaving_the_model_picker_cancels_its_refresh_and_ignores_a_late_result() {
        let directory = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
        let paths = tau_coding::paths::TauPaths::new(directory.path().join(".tau"), directory.path().join(".agents"));
        let catalog = Catalog::builtin().unwrap_or_else(|error| panic!("{error}"));
        let mut app = App::new(SessionOptions::new(paths, directory.path(), tau_coding::config::Config::default(), catalog), None);
        app.show(Modal::Picker { picker: Picker::new("Model", vec![item("one", "", "one")]), purpose: Purpose::Models { favorites_only: false } });
        let signal = CancellationToken::new();
        app.model_refresh = Some(PendingWork { generation: 1, signal: signal.clone() });
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(signal.is_cancelled());
        assert!(app.modal.is_none());
        let replacement = CancellationToken::new();
        app.model_refresh = Some(PendingWork { generation: 2, signal: replacement.clone() });
        app.on_message(AppMessage::ModelsRefreshed(1, vec!["stale refresh".to_owned()]));
        assert!(!replacement.is_cancelled());
        assert_eq!(app.model_refresh.as_ref().map(|slot| slot.generation), Some(2));
    }

    #[test]
    fn images_are_found_by_path_also_when_the_path_has_a_space_in_it() {
        let directory = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
        let cwd = directory.path();
        for name in ["plain.png", "my shot.jpg", "notes.txt"] {
            std::fs::write(cwd.join(name), name).unwrap_or_else(|error| panic!("{error}"));
        }
        let count = |text: &str| images_in(text, cwd).len();
        assert_eq!(count("look at plain.png"), 1);
        assert_eq!(count("look at 'plain.png' and plain.png again"), 1, "the same file is attached once");
        assert_eq!(count("compare plain.png with \"my shot.jpg\""), 2);
        assert_eq!(count(&format!("\"{}\"", cwd.join("my shot.jpg").display())), 1, "an absolute path, as a dropped file is written");
        assert_eq!(count("don't forget plain.png"), 1, "an apostrophe is not a quote that hides the rest");
        assert_eq!(count("read notes.txt and missing.png"), 0);
        let image = &images_in("plain.png", cwd)[0];
        assert_eq!((image.mime_type.as_str(), image.data.as_str()), ("image/png", "cGxhaW4ucG5n"));
    }
}
