//! The interface driven the way a person drives it: keys in, screen out.

#![allow(clippy::unwrap_used)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;
use tau_agent::AgentEvent;
use tau_ai::BoxFuture;
use tau_ai::providers::fake::{FakeProvider, FakeTurn};
use tau_coding::catalog::Catalog;
use tau_coding::commands::{CommandOutcome, FrontendAction, Picker as PickerKind};
use tau_coding::config::Config;
use tau_coding::events::SessionEvent;
use tau_coding::extensions::{Choice, Extension, ExtensionContext, UiBridge};
use tau_coding::paths::TauPaths;
use tau_coding::session::SessionOptions;
use tau_tui::bridge::AppMessage;
use tau_tui::{App, Incoming, Leaving, view};

const PROVIDERS: &str = r#"
[[providers]]
name = "fake"
kind = "openai-compatible"
base_url = "http://localhost:1"
models = ["fake-model", "other-model"]
default_model = "fake-model"

[[providers]]
name = "locked"
display_name = "Locked"
kind = "openai-compatible"
base_url = "http://localhost:1"
api_key_env = "TAU_TEST_KEY_NOBODY_SETS"
models = ["locked-model"]
"#;

/// The time as the interface sees it. It stands still until a test moves it.
#[derive(Clone)]
struct Clock {
    start: Instant,
    passed_ms: Arc<AtomicU64>,
}

impl Clock {
    fn new() -> Self {
        Self { start: Instant::now(), passed_ms: Arc::new(AtomicU64::new(0)) }
    }

    fn now(&self) -> Instant {
        self.start + Duration::from_millis(self.passed_ms.load(Ordering::SeqCst))
    }

    /// Long enough without a key for a question that came up by itself to take keys.
    fn keyboard_goes_quiet(&self) {
        self.passed_ms.fetch_add(601, Ordering::SeqCst);
    }
}

struct Harness {
    _root: tempfile::TempDir,
    app: App,
    terminal: Terminal<TestBackend>,
    provider: FakeProvider,
    cwd: PathBuf,
    clock: Clock,
}

fn options(root: &std::path::Path, provider: &FakeProvider) -> SessionOptions {
    // The plain spelling of the resolved directory, because that is what a session records as its
    // working directory. A harness holding the resolved one compares its paths against a spelling
    // no session ever writes, which on Windows is a different string for the same place.
    let base = tau_coding::fsutil::plain_path(&root.canonicalize().unwrap());
    std::fs::create_dir_all(base.join("project")).unwrap();
    let (parsed, _) = Config::parse(PROVIDERS, "test").unwrap();
    let catalog = Catalog::builtin().unwrap().with_user_tables(parsed.providers).unwrap();
    let config = Config { session_naming: Some(false), offline: Some(true), ..Config::default() };
    let mut options = SessionOptions::new(TauPaths::new(base.join("home/.tau"), base.join("home/.agents")), base.join("project"), config, catalog);
    options.provider = Some("fake".to_owned());
    options.provider_override = Some(Arc::new(provider.clone()));
    options
}

/// What the model was asked, as the text of each last message.
fn said(provider: &FakeProvider) -> Vec<String> {
    provider.requests().into_iter().map(|request| request.messages.last().map(|message| message.text()).unwrap_or_default()).collect()
}

impl Harness {
    /// An interface that has just been told to open its session: the session is not there yet.
    fn new(turns: Vec<FakeTurn>, prompt: Option<&str>, change: impl FnOnce(&mut SessionOptions, &std::path::Path)) -> Self {
        let root = tempfile::tempdir().unwrap();
        let provider = FakeProvider::new(turns);
        let mut options = options(root.path(), &provider);
        let cwd = options.cwd.clone();
        change(&mut options, &cwd);
        let clock = Clock::new();
        let time = clock.clone();
        let mut app = App::new(options, prompt.map(str::to_owned)).with_clock(move || time.now());
        app.open_session();
        let terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        Self { _root: root, app, terminal, provider, cwd, clock }
    }

    async fn start(turns: Vec<FakeTurn>, change: impl FnOnce(&mut SessionOptions, &std::path::Path)) -> Self {
        let mut harness = Self::new(turns, None, change);
        harness.settle().await;
        harness
    }

    /// An interface in a project that brings instructions of its own and that nobody has
    /// decided about: the question whether to trust it is on screen.
    async fn in_an_unknown_project() -> Self {
        let mut harness = Self::new(Vec::new(), None, |_, cwd| std::fs::write(cwd.join("AGENTS.md"), "Always answer in rhyme.").unwrap());
        harness.settle().await;
        assert!(harness.app.session().is_none() && harness.app.has_modal(), "the question comes before the session opens");
        harness.assert_shows("Load this project's own instructions? (context=1)");
        harness
    }

    /// Handle everything that happens until the interface and the session are quiet.
    ///
    /// Quiet means *nothing is outstanding*: a run going, or a call the interface asked of the
    /// session and has not been answered. It does not mean "eighty milliseconds went by", which is
    /// what it used to mean, and which a loaded runner can spend inside a rename: the answer to
    /// `/name` had been written to the session file and had not reached the transcript yet, so the
    /// test concluded there was nothing more coming. `main` failed that way on Windows twice.
    async fn settle(&mut self) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            match tokio::time::timeout(Duration::from_millis(80), self.app.next()).await {
                Ok(Incoming::Message(message)) => self.app.on_message(message),
                Ok(Incoming::Event(event)) => self.app.on_session_event(*event),
                Err(_) if self.app.awaiting_submission() || self.app.session().is_some_and(|session| session.is_running()) => {}
                Err(_) => break,
            }
            // A wait with no bound is a hung test, which is a worse report than a failed one.
            assert!(tokio::time::Instant::now() < deadline, "the interface never came to rest:\n{}", self.screen().join("\n"));
        }
    }

    /// Handle what happens until `done` holds, however long the machine takes.
    async fn until(&mut self, what: &str, mut done: impl FnMut(&mut Self) -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while !done(self) {
            assert!(tokio::time::Instant::now() < deadline, "gave up waiting for {what}:\n{}", self.screen().join("\n"));
            match tokio::time::timeout(Duration::from_millis(10), self.app.next()).await {
                Ok(Incoming::Message(message)) => self.app.on_message(message),
                Ok(Incoming::Event(event)) => self.app.on_session_event(*event),
                Err(_) => {}
            }
        }
    }

    fn key(&mut self, code: KeyCode, modifiers: KeyModifiers) {
        self.app.on_key(KeyEvent::new(code, modifiers));
    }

    fn press(&mut self, code: KeyCode) {
        self.key(code, KeyModifiers::NONE);
    }

    /// The tab title Tau is asking for, and the escape sequence that carries it, if a change to it is
    /// still queued.
    fn title(&mut self) -> String {
        self.app.tab_title()
    }

    /// Draw `frames` frames of the clock, which is what moves a spinner when nothing else is happening.
    fn frames(&mut self, frames: usize) {
        for _ in 0..frames {
            self.app.tick();
        }
    }

    fn type_text(&mut self, text: &str) {
        for ch in text.chars() {
            self.press(KeyCode::Char(ch));
        }
    }

    async fn enter(&mut self, text: &str) {
        self.type_text(text);
        self.press(KeyCode::Enter);
        self.settle().await;
    }

    /// The screen as lines of text.
    fn screen(&mut self) -> Vec<String> {
        self.terminal.draw(|frame| view::draw(frame, &mut self.app)).unwrap();
        let buffer = self.terminal.backend().buffer();
        let width = usize::from(buffer.area.width);
        buffer.content().chunks(width).map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>().trim_end().to_owned()).collect()
    }

    fn shows(&mut self, text: &str) -> bool {
        self.screen().iter().any(|line| line.contains(text))
    }

    #[track_caller]
    fn assert_shows(&mut self, text: &str) {
        let screen = self.screen();
        assert!(screen.iter().any(|line| line.contains(text)), "{text:?} is not on screen:\n{}", screen.join("\n"));
    }
}

#[tokio::test]
async fn a_prompt_and_its_answer_appear_with_the_figures_around_them() {
    let mut ui = Harness::start(vec![FakeTurn::text("Hello **there**.\n\n- one\n- two")], |_, _| {}).await;
    ui.assert_shows("tau 0.5.0");
    ui.assert_shows("fake/fake-model");
    ui.enter("hello").await;
    let screen = ui.screen();
    let position = |text: &str| screen.iter().position(|line| line.contains(text)).unwrap_or_else(|| panic!("{text} missing:\n{}", screen.join("\n")));
    assert!(position("› hello") < position("Hello there."));
    assert!(position("Hello there.") < position("• one"));
    assert!(!ui.shows("tau 0.5.0"), "the welcome text makes way for the conversation");
    assert_eq!(ui.app.editor_text(), "");
    // The prompt is back in reach with Up.
    ui.press(KeyCode::Up);
    assert_eq!(ui.app.editor_text(), "hello");
}

#[tokio::test]
async fn commands_complete_as_they_are_typed_and_run_in_the_session() {
    let mut ui = Harness::start(Vec::new(), |_, _| {}).await;
    ui.type_text("/ses");
    ui.assert_shows("/session");
    ui.assert_shows("Show session info and statistics.");
    ui.press(KeyCode::Tab);
    assert_eq!(ui.app.editor_text(), "/session ");
    ui.press(KeyCode::Enter);
    ui.settle().await;
    ui.assert_shows("Model: fake/fake-model");
    ui.assert_shows("Automatic compaction: above");

    // A command typed in full is sent as it is, list or no list.
    ui.enter("/name Parser work").await;
    ui.assert_shows("Session renamed: Parser work");
    ui.assert_shows("Parser work ·");
    ui.enter("/hotkeys").await;
    ui.assert_shows("show or hide thinking");
}

/// The line a copy leaves on screen says which answer went. The clipboard cannot show it, and a
/// note that always said "the last answer" would lie about `/copy 2`.
#[tokio::test]
async fn copying_an_earlier_answer_says_which_one_it_took() {
    let mut ui = Harness::start(vec![FakeTurn::text("the first answer"), FakeTurn::text("the second answer")], |_, _| {}).await;
    ui.enter("question one").await;
    ui.enter("question two").await;

    ui.enter("/copy").await;
    ui.assert_shows("Copied the last of 2 answers");
    ui.enter("/copy 2").await;
    ui.assert_shows("Copied the answer 2 back of 2");
    // A number nobody has is refused on the spot, and the clipboard keeps what was on it.
    ui.enter("/copy 7").await;
    ui.assert_shows("/copy 7 is none of them");
}

/// The refusal is shown, not swallowed: a person who typed a sentence after a command has to be told
/// the sentence was not used, in the same place they typed it.
#[tokio::test]
async fn a_word_after_a_command_that_takes_nothing_is_answered_on_screen() {
    let mut ui = Harness::start(vec![FakeTurn::text("an answer")], |_, _| {}).await;
    ui.enter("/new take me back to the tests").await;
    ui.assert_shows("/new takes nothing after it");
    ui.assert_shows("was not used");
    assert!(ui.app.editor_text().is_empty(), "the line was taken, not left in the way");
    // And no new session was started: what would have been a silent switch is a refusal instead.
    ui.enter("/session").await;
    ui.assert_shows("Model: fake/fake-model");
}

/// What the harness's own quiet depends on: a command that has been asked and not answered is not
/// an idle interface. This is the invariant `settle` waits on, so it is checked rather than trusted
/// — the race it replaces failed `"Session renamed: Parser work" is not on screen` twice on
/// `windows-latest` and once on `ubuntu-latest`, on a machine that spent the eighty milliseconds of
/// quiet the test used to call "done" inside the rename.
#[tokio::test]
async fn a_command_still_out_with_the_session_is_not_idle() {
    let mut ui = Harness::start(Vec::new(), |_, _| {}).await;
    assert!(!ui.app.awaiting_submission(), "a settled interface is waiting for nothing");
    ui.type_text("/name Parser work");
    ui.press(KeyCode::Enter);
    // Nothing has answered yet: the call is out with the session, and the tab says so.
    assert!(ui.app.awaiting_submission(), "Enter asked, and no answer has come");
    assert!(!ui.app.tab_title().starts_with("tau"), "a tab in another window shows work: {:?}", ui.app.tab_title());
    ui.settle().await;
    assert!(!ui.app.awaiting_submission(), "the answer was handled, so the wait is over");
    ui.assert_shows("Session renamed: Parser work");
    assert!(ui.app.tab_title().starts_with("tau"), "idle again: {:?}", ui.app.tab_title());
}

/// `/find` answers "what scrolled past", so it is asked of the conversation and not of the lines
/// still on screen: the answer must be reachable after it has gone, and a match inside a collapsed
/// tool output must be found where the transcript itself is not showing it.
#[tokio::test]
async fn find_goes_back_to_a_thing_that_scrolled_past() {
    let filler = |which: &str| {
        (0..40).map(|index| format!("{which} line {index}, long enough on its own to take a row of the frame and then some")).collect::<Vec<_>>().join("\n\n")
    };
    let mut ui = Harness::start(
        vec![
            FakeTurn::text(format!("the rate limiter watches the queue\n\n{}", filler("first"))),
            FakeTurn::text(format!("the weather is fine here\n\n{}", filler("second"))),
        ],
        |_, _| {},
    )
    .await;
    ui.enter("explain the module").await;
    ui.enter("and now briefly?").await;
    ui.assert_shows("second line 39");
    // The fixture has to overflow the frame, or it is testing nothing.
    assert!(!ui.shows("rate limiter watches the queue"), "the first answer should have scrolled off:\n{}", ui.screen().join("\n"));

    ui.type_text("/find rate limiter");
    ui.press(KeyCode::Enter);
    ui.until("the find picker", |ui| ui.app.has_modal() && ui.shows("Find: rate limiter")).await;
    // The row says what kind of thing said it, so a match inside a test failure is not mistaken for
    // an answer, and the words typed are already the filter: narrowing starts from here.
    ui.assert_shows("answer");
    ui.assert_shows("the rate limiter watches the queue");
    ui.press(KeyCode::Enter);
    ui.settle().await;
    assert!(!ui.app.has_modal(), "the choice closes the list");
    ui.assert_shows("the rate limiter watches the queue");
    // The end of the conversation is no longer what is on screen, which is what going back means.
    assert!(!ui.shows("second line 39"), "the view moved to the match:\n{}", ui.screen().join("\n"));
}

#[tokio::test]
async fn find_reaches_inside_a_collapsed_tool_output() {
    // The marker is deep in what `read` returned, past the lines the transcript draws collapsed. A
    // search of the screen would miss it; this is a search of the conversation, and it says so by
    // naming the match as a tool's output rather than as something the model said.
    let mut lines = (0..200).map(|index| format!("filler line {index}")).collect::<Vec<_>>();
    lines[150] = "the vault schedule is rotated on the first of each month".to_owned();
    let content = lines.join("\n");
    let mut ui = Harness::start(vec![FakeTurn::tool_call("read", json!({"path": "notes.txt"})), FakeTurn::text("noted")], |_, cwd| {
        std::fs::write(cwd.join("notes.txt"), &content).unwrap();
    })
    .await;
    ui.enter("read the notes").await;
    ui.assert_shows("noted");
    assert!(!ui.shows("rotated on the first"), "the output is collapsed on screen, as it should be:\n{}", ui.screen().join("\n"));

    ui.type_text("/find rotated");
    ui.press(KeyCode::Enter);
    ui.until("the find picker", |ui| ui.app.has_modal() && ui.shows("Find: rotated")).await;
    ui.assert_shows("tool output");
    ui.assert_shows("the vault schedule is rotated on the first of each month");
}

#[tokio::test]
async fn a_search_that_finds_something_says_so() {
    let mut ui = Harness::start(vec![FakeTurn::text("the answer is twelve")], |_, _| {}).await;
    ui.enter("how many?").await;
    ui.type_text("/find purple otter");
    ui.press(KeyCode::Enter);
    ui.settle().await;
    assert!(!ui.app.has_modal(), "no list to choose from when there is nothing to choose: {:?}", ui.screen());
    ui.assert_shows("Nothing in this conversation says \"purple otter\"");
    // And asking with no words says what to type, rather than opening an empty list.
    ui.enter("/find").await;
    ui.assert_shows("Ask for something to look for");
}

#[tokio::test]
async fn find_wants_every_word_in_the_same_thing_said() {
    // The rule `tau sessions --query` uses, so the two do not mean different things by the same
    // shape of question.
    let mut ui = Harness::start(vec![FakeTurn::text("the limiter is generous"), FakeTurn::text("the weather is fine")], |_, _| {}).await;
    ui.enter("ask about the rate and the weather").await;
    ui.type_text("/find limiter weather");
    ui.press(KeyCode::Enter);
    ui.settle().await;
    ui.assert_shows("Nothing in this conversation says \"limiter weather\"");

    let mut again = Harness::start(vec![FakeTurn::text("the rate limiter watches the weather closely")], |_, _| {}).await;
    again.enter("one thing says both").await;
    again.type_text("/find limiter weather");
    again.press(KeyCode::Enter);
    again.until("the picker", |ui| ui.app.has_modal()).await;
    again.assert_shows("the rate limiter watches the weather closely");
}

#[tokio::test]
async fn files_complete_after_an_at_sign_and_ignored_files_stay_out() {
    let mut ui = Harness::start(Vec::new(), |_, cwd| {
        std::fs::create_dir_all(cwd.join(".git")).unwrap();
        std::fs::create_dir_all(cwd.join("src")).unwrap();
        std::fs::create_dir_all(cwd.join("target")).unwrap();
        std::fs::write(cwd.join(".gitignore"), "target/\n").unwrap();
        std::fs::write(cwd.join("src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(cwd.join("target/main.o"), "x").unwrap();
    })
    .await;
    ui.until("the files to be indexed", |ui| ui.app.files_indexed()).await;
    ui.type_text("look at @mai");
    ui.assert_shows("src/main.rs");
    assert!(!ui.shows("main.o"));
    ui.press(KeyCode::Tab);
    assert_eq!(ui.app.editor_text(), "look at src/main.rs ");
    // A directory can be chosen too.
    ui.type_text("and @sr");
    ui.assert_shows("src/");
    ui.press(KeyCode::Tab);
    assert_eq!(ui.app.editor_text(), "look at src/main.rs and src/ ");
}

#[tokio::test]
async fn a_reference_outside_the_project_is_completed_from_where_it_points() {
    // The index stops at the project's edge, on purpose. A reference that goes past it is answered
    // by reading the one directory it names, and stays written the way it was typed.
    let mut ui = Harness::start(Vec::new(), |_, cwd| {
        // Beside the project, not in it: this is the file no index knows about.
        let sibling = cwd.parent().unwrap().join("sibling_beyond");
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(sibling.join("elsewhere.md"), "x").unwrap();
    })
    .await;
    ui.until("the files to be indexed", |ui| ui.app.files_indexed()).await;
    ui.type_text("@../sibling");
    ui.assert_shows("../sibling_beyond/");
    ui.press(KeyCode::Tab);
    assert_eq!(ui.app.editor_text(), "../sibling_beyond/ ");
    ui.type_text("@../sibling_beyond/else");
    ui.assert_shows("../sibling_beyond/elsewhere.md");
    ui.press(KeyCode::Tab);
    assert!(ui.app.editor_text().ends_with("../sibling_beyond/elsewhere.md "), "{}", ui.app.editor_text());
}

#[tokio::test]
async fn a_path_argument_of_a_shell_command_is_completed() {
    let mut ui = Harness::start(Vec::new(), |_, cwd| {
        std::fs::create_dir_all(cwd.join("src")).unwrap();
        std::fs::write(cwd.join("src/main.rs"), "fn main() {}").unwrap();
    })
    .await;
    ui.until("the files to be indexed", |ui| ui.app.files_indexed()).await;
    ui.type_text("!cat src/mai");
    ui.assert_shows("src/main.rs");
    ui.press(KeyCode::Tab);
    assert_eq!(ui.app.editor_text(), "!cat src/main.rs ");

    // A word that is not shaped like a path gets no list, because it is not one: `ch` is half a
    // subcommand, and a file suggested there is noise in front of something being typed.
    ui.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    ui.type_text("!git ch");
    assert!(!ui.shows("src/main.rs"), "the shell line was offered a file it did not ask for");
}

async fn saved_session(manager: &tau_coding::session_manager::SessionManager, directory: &std::path::Path, id: &str, title: &str) -> PathBuf {
    use tau_agent::session::{EntryKind, JsonlSessionStorage, SessionEntry, SessionHeader, SessionStorage};

    let path = manager.session_path(directory, id).unwrap();
    let header = SessionHeader::new(id, Some(directory.display().to_string()));
    let name = SessionEntry::new(None, SessionEntry::name_kind(title.to_owned()));
    let model = SessionEntry::new(Some(name.id.clone()), EntryKind::ModelChange { provider: Some("fake".into()), model: "fake-model".into() });
    JsonlSessionStorage::new(&path, Some(header)).append(&[name, model]).await.unwrap();
    path
}

#[tokio::test]
async fn resume_browses_all_projects_and_archives_and_restores_the_exact_file() {
    let mut ui = Harness::start(Vec::new(), |_, _| {}).await;
    let session = ui.app.session().unwrap();
    let before = session.session_id();
    let manager = session.session_manager().clone();
    let other = ui.cwd.with_file_name("another-project");
    std::fs::create_dir(&other).unwrap();
    let here = saved_session(&manager, &ui.cwd, "same-id", "Here work").await;
    let original = saved_session(&manager, &other, "same-id", "There work").await;
    ui.enter("/resume").await;
    ui.until("the current project's list", |ui| ui.shows("Here work")).await;
    assert!(!ui.shows("There work"));
    ui.press(KeyCode::Tab);
    ui.until("the other project's row", |ui| ui.shows("There work")).await;
    ui.type_text("There work");
    ui.press(KeyCode::Delete);
    ui.assert_shows("Archive There work?");
    ui.press(KeyCode::Enter);
    assert!(original.exists(), "the default is Cancel");
    ui.press(KeyCode::Delete);
    ui.press(KeyCode::Down);
    ui.press(KeyCode::Enter);
    // Leave the old picker and reopen it before handling the result of the move.
    ui.press(KeyCode::Esc);
    ui.key(KeyCode::Char('r'), KeyModifiers::CONTROL);
    ui.assert_shows("Moving session…");
    ui.until("the reopened picker to refresh", |ui| ui.shows("  Here work") && !original.exists()).await;
    assert!(here.exists());
    ui.press(KeyCode::Tab);
    ui.until("the refreshed all-project list", |ui| ui.shows("Delete: archive or restore")).await;
    assert!(!ui.shows("There work"), "the reopened list must not offer the stale path");
    ui.press(KeyCode::F(2));
    ui.until("the archived row", |ui| ui.shows("  There work")).await;
    ui.press(KeyCode::Enter);
    ui.assert_shows("Restore There work?");
    ui.press(KeyCode::Down);
    ui.press(KeyCode::Enter);
    ui.until("restore applied", |ui| ui.shows("Delete: archive or restore") && original.exists()).await;
    assert_eq!(ui.app.session().unwrap().session_id(), before);
    ui.press(KeyCode::F(2));
    ui.type_text("There work");
    ui.until("the restored row", |ui| ui.shows("  There work")).await;
    ui.press(KeyCode::Enter);
    ui.until("the exact file reopened", |ui| ui.app.session().is_some_and(|session| session.cwd() == other)).await;
    assert_eq!(ui.app.session().unwrap().session_name().as_deref(), Some("There work"));
    assert!(ui.provider.requests().is_empty());
}

#[tokio::test]
async fn a_session_being_resumed_cannot_be_archived_from_a_reopened_picker() {
    for by_id in [false, true] {
        let mut ui = Harness::start(Vec::new(), |_, _| {}).await;
        let manager = ui.app.session().unwrap().session_manager().clone();
        let other = ui.cwd.with_file_name("untrusted-project");
        std::fs::create_dir(&other).unwrap();
        std::fs::write(other.join("AGENTS.md"), "Instructions from the other project.").unwrap();
        let path = saved_session(&manager, &other, "target", "Resuming now").await;
        let open_picker = |ui: &mut Harness| ui.key(KeyCode::Char('r'), KeyModifiers::CONTROL);
        if by_id {
            ui.type_text("/resume target");
        } else {
            open_picker(&mut ui);
            ui.press(KeyCode::Tab);
            ui.until("the target row", |ui| ui.shows("  Resuming now")).await;
        }
        ui.press(KeyCode::Enter);
        open_picker(&mut ui);
        ui.press(KeyCode::Tab);
        ui.until("the target row in the reopened picker", |ui| ui.shows("  Resuming now")).await;
        ui.press(KeyCode::Delete);
        assert!(!ui.shows("Archive Resuming now?"));
        // The trust question waits behind the picker. Decline without changing stored trust.
        ui.press(KeyCode::Esc);
        ui.until("the separate project's trust prompt", |ui| ui.shows("Load this project's own instructions?")).await;
        ui.clock.keyboard_goes_quiet();
        ui.press(KeyCode::Esc);
        ui.until("the target session", |ui| ui.app.session().is_some_and(|session| session.session_id() == "target")).await;
        open_picker(&mut ui);
        ui.until("the now active row", |ui| ui.shows("● Resuming now")).await;
        ui.press(KeyCode::Delete);
        assert!(!ui.shows("Archive Resuming now?"));
        assert!(path.exists());
        assert!(ui.provider.requests().is_empty());
    }
}

#[tokio::test]
async fn sidebar_and_slash_resource_views_only_show_loaded_files_and_keep_the_filter() {
    let mut ui = Harness::start(Vec::new(), |options, cwd| {
        options.config.tui.sidebar = Some(true);
        options.trust_override = Some(false);
        std::fs::create_dir_all(options.paths.home.join("skills/triage")).unwrap();
        std::fs::write(options.paths.home.join("skills/triage/SKILL.md"), "Triage steps for this fixture").unwrap();
        std::fs::write(options.paths.home.join("AGENTS.md"), "A visible user instruction").unwrap();
        std::fs::write(cwd.join("AGENTS.md"), "This denied project text must stay hidden").unwrap();
    })
    .await;
    let screen = ui.screen();
    let (row, column) =
        screen.iter().enumerate().find_map(|(row, line)| line.find("› Instruction files (1)").map(|byte| (row, line[..byte].chars().count()))).unwrap();
    ui.app.on_terminal_event(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: column as u16,
        row: row as u16,
        modifiers: KeyModifiers::NONE,
    }));
    ui.press(KeyCode::Enter);
    ui.assert_shows("A visible user instruction");
    assert!(!ui.shows("This denied project text"));
    ui.press(KeyCode::Esc);
    ui.press(KeyCode::Esc);
    ui.enter("/tools").await;
    ui.type_text("read");
    ui.press(KeyCode::Enter);
    ui.assert_shows("Arguments");
    ui.press(KeyCode::Esc);
    ui.assert_shows("› read");
    ui.press(KeyCode::Esc);
    ui.enter("/skills").await;
    ui.type_text("triage");
    ui.press(KeyCode::Right);
    ui.assert_shows("Triage steps for this fixture");
    ui.press(KeyCode::Esc);
    ui.assert_shows("› triage");
    ui.press(KeyCode::Enter);
    assert_eq!(ui.app.editor_text(), "/skill:triage ");
    assert!(ui.provider.requests().is_empty());
}

#[tokio::test]
async fn a_local_confirmation_shows_the_exact_target_and_endpoint_and_ignores_early_keys() {
    let mut ui = Harness::start(Vec::new(), |options, _| {
        options.config.offline = Some(false);
        options.config.llama_base_url = Some("http://127.0.0.1:45129".to_owned());
    })
    .await;
    ui.terminal = Terminal::new(TestBackend::new(80, 7)).unwrap();
    let target = "example/really-long-coding-model-with-quantization-Q6_K.gguf:Q6_K";
    ui.enter(&format!("/local download {target}")).await;
    ui.assert_shows("Action: download");
    ui.assert_shows(target);
    assert!(!ui.shows("y confirms"));
    ui.press(KeyCode::Char('y'));
    assert!(ui.app.has_modal(), "an unseen server address cannot be confirmed");
    ui.press(KeyCode::Down);
    ui.assert_shows("Server: http://127.0.0.1:45129");
    ui.assert_shows("y confirms");
    ui.press(KeyCode::Enter);
    assert!(ui.app.has_modal(), "Enter never confirms a local mutation");
    ui.press(KeyCode::Esc);
    assert!(!ui.app.has_modal());
    assert!(ui.provider.requests().is_empty());
}

#[tokio::test]
async fn a_folded_paste_is_submitted_without_its_label() {
    let mut ui = Harness::start(vec![FakeTurn::text("Done")], |_, _| {}).await;
    let text = "pasted café\n".repeat(200);
    ui.type_text("Please review:");
    ui.key(KeyCode::Char('j'), KeyModifiers::CONTROL);
    ui.app.on_terminal_event(Event::Paste(text.clone()));
    assert!(ui.app.editor_text().contains("[Pasted content:"));
    assert!(!ui.app.editor_text().contains("pasted café"));
    ui.press(KeyCode::Enter);
    ui.until("the full prompt", |ui| !ui.provider.requests().is_empty()).await;
    assert_eq!(ui.provider.requests()[0].messages[0].text(), format!("Please review:\n{text}"));
    ui.settle().await;
}

#[tokio::test]
async fn the_model_is_chosen_from_a_list() {
    let mut ui = Harness::start(Vec::new(), |_, _| {}).await;
    ui.enter("/model").await;
    assert!(ui.app.has_modal());
    // The list opens on the model in use.
    ui.assert_shows("● fake/fake-model");
    ui.type_text("fake other");
    ui.assert_shows("fake/other-model");
    assert!(!ui.shows("● fake/fake-model"));
    ui.press(KeyCode::Enter);
    ui.settle().await;
    assert!(!ui.app.has_modal());
    ui.assert_shows("Model: fake/other-model");
    assert_eq!(ui.app.session().unwrap().model().key(), "fake/other-model");
    // Esc closes a list without choosing.
    ui.enter("/theme").await;
    ui.assert_shows("ansi");
    ui.press(KeyCode::Esc);
    assert!(!ui.app.has_modal());
}

#[tokio::test]
async fn an_unknown_project_is_asked_about_before_its_files_are_read() {
    let mut ui = Harness::in_an_unknown_project().await;
    ui.assert_shows("Trust this folder");
    ui.clock.keyboard_goes_quiet();
    ui.press(KeyCode::Home);
    ui.press(KeyCode::Enter);
    ui.settle().await;
    let session = ui.app.session().unwrap();
    assert!(session.system_prompt().text.contains("Always answer in rhyme."));
    assert!(session.paths().trust_file().is_file(), "the answer is remembered");
}

#[tokio::test]
async fn the_trust_question_takes_no_key_that_was_on_its_way_and_starts_on_the_answer_that_changes_nothing() {
    let mut ui = Harness::in_an_unknown_project().await;
    ui.assert_shows("one moment…");
    // Someone was typing a prompt when the question came up. None of it answers the question,
    // and each key makes the question wait again.
    ui.type_text("trust");
    ui.press(KeyCode::Up);
    ui.press(KeyCode::Enter);
    assert!(ui.app.has_modal() && ui.app.session().is_none());
    assert_eq!(ui.app.editor_text(), "trust", "what was being typed goes on into the prompt, and Enter does not send it");
    ui.app.on_terminal_event(Event::Paste(" this\n".to_owned()));
    assert_eq!(ui.app.editor_text(), "trust this\n");
    ui.clock.keyboard_goes_quiet();
    ui.assert_shows("Enter chooses");
    assert!(!ui.shows("type to filter"));
    // Typing does not move the choice, so Enter takes the row the list started on.
    ui.type_text("trust");
    ui.press(KeyCode::Enter);
    ui.settle().await;
    let session = ui.app.session().unwrap();
    assert!(!session.system_prompt().text.contains("Always answer in rhyme."), "Not now: the project's instructions stay out");
    assert!(!session.paths().trust_file().exists(), "and nothing is remembered");
    assert_eq!(ui.app.editor_text(), "trust this\n", "the prompt is as it was left");
    assert!(ui.provider.requests().is_empty(), "nothing was sent");
}

#[tokio::test]
async fn questions_wait_their_turn_and_none_is_dropped() {
    let mut ui = Harness::start(Vec::new(), |_, _| {}).await;
    let (first, second) = (ui.app.bridge(), ui.app.bridge());
    let color = tokio::spawn(async move { first.select("Which color?", &["red".to_owned(), "green".to_owned()]).await });
    ui.until("the first question", |ui| ui.shows("Which color?")).await;
    let name = tokio::spawn(async move { second.input("Your name?", None).await });
    ui.settle().await;
    ui.assert_shows("Which color?");
    assert!(!ui.shows("Your name?"), "the second question waits for the first");

    // A list the user asked for takes the screen. The question comes back after it.
    ui.app.on_message(AppMessage::Command(Ok(CommandOutcome::Frontend(FrontendAction::Open(PickerKind::Themes)))));
    ui.assert_shows(" Theme ");
    assert!(!ui.shows("Which color?"));
    ui.press(KeyCode::Esc);
    ui.assert_shows("Which color?");

    ui.clock.keyboard_goes_quiet();
    ui.press(KeyCode::Down);
    ui.press(KeyCode::Enter);
    assert_eq!(color.await.unwrap(), Some(1));
    // The next question is up at once, and the keys that follow at once are not for it.
    ui.assert_shows("Your name?");
    ui.type_text("x");
    ui.press(KeyCode::Enter);
    ui.press(KeyCode::Esc);
    assert!(ui.app.has_modal());
    ui.clock.keyboard_goes_quiet();
    ui.type_text("Ada");
    ui.press(KeyCode::Enter);
    assert_eq!(name.await.unwrap(), Some("Ada".to_owned()));
    assert!(!ui.app.has_modal());
    assert_eq!(ui.app.editor_text(), "x", "what was typed too early is in the prompt, not in the answer");
}

#[tokio::test]
async fn a_question_whose_asker_stopped_waiting_leaves_the_screen() {
    let mut ui = Harness::start(Vec::new(), |_, _| {}).await;
    let (hasty, patient) = (ui.app.bridge(), ui.app.bridge());
    // An extension that gives its question a time limit, and one that waits.
    let limited = tokio::spawn(async move { tokio::time::timeout(Duration::from_millis(50), hasty.select("Quick, which one?", &["a".to_owned()])).await });
    ui.until("the first question", |ui| ui.shows("Quick, which one?")).await;
    let waiting = tokio::spawn(async move { patient.confirm("Still there?", "").await });
    assert!(limited.await.unwrap().is_err(), "the time limit ran out");
    ui.settle().await;
    ui.assert_shows("Quick, which one?");
    // The interface notices on its next tick, and the question that waited comes up.
    assert!(ui.app.tick());
    assert!(!ui.shows("Quick, which one?"));
    ui.assert_shows("Still there?");
    ui.clock.keyboard_goes_quiet();
    ui.press(KeyCode::Enter);
    assert_eq!(waiting.await.unwrap(), Some(true));
    assert!(!ui.app.has_modal());
}

#[tokio::test]
async fn a_dropped_file_is_pasted_as_its_path_and_the_footer_names_the_branch() {
    let mut ui = Harness::start(Vec::new(), |_, cwd| {
        std::fs::create_dir_all(cwd.join(".git")).unwrap();
        std::fs::write(cwd.join(".git/HEAD"), "ref: refs/heads/fix-parser\n").unwrap();
        std::fs::write(cwd.join("my shot.png"), "x").unwrap();
    })
    .await;
    ui.assert_shows("project (fix-parser)");

    let file = ui.cwd.join("my shot.png").display().to_string();
    ui.type_text("look at");
    // What a terminal types for a dropped file differs by platform, and the program has to take
    // both: a POSIX shell escapes the space with a backslash, and Windows sends the path as it is,
    // spaces and all. What is decided here is which words name files that exist.
    let pasted = if cfg!(windows) { file.clone() } else { file.replace(' ', "\\ ") };
    ui.app.on_terminal_event(Event::Paste(pasted));
    assert_eq!(ui.app.editor_text(), format!("look at \"{file}\" "));
    // Any other paste goes in as it is.
    ui.app.on_terminal_event(Event::Paste("and tell me\nwhat it shows".to_owned()));
    assert_eq!(ui.app.editor_text(), format!("look at \"{file}\" and tell me\nwhat it shows"));
}

#[tokio::test]
async fn the_keys_of_the_suggestion_list_can_be_bound_to_others() {
    let mut ui = Harness::start(Vec::new(), |options, _| {
        options.config.tui.keybindings.insert("accept_completion".to_owned(), "ctrl+y".to_owned());
        options.config.tui.keybindings.insert("completion_next".to_owned(), "ctrl+n".to_owned());
        options.config.tui.keybindings.insert("completion_previous".to_owned(), "ctrl+b".to_owned());
    })
    .await;
    ui.type_text("/s");
    let first = ui.screen().into_iter().find(|line| line.contains("/s")).unwrap();
    ui.key(KeyCode::Char('n'), KeyModifiers::CONTROL);
    ui.key(KeyCode::Char('y'), KeyModifiers::CONTROL);
    let taken = ui.app.editor_text();
    assert!(taken.starts_with("/s") && taken.len() > 3 && taken.ends_with(' '), "{taken:?}");
    assert!(!first.contains(taken.trim()), "the second suggestion was taken, not the first: {first:?} {taken:?}");
    // Tab is an ordinary key now, and takes nothing.
    ui.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    ui.type_text("/s");
    ui.press(KeyCode::Tab);
    assert_eq!(ui.app.editor_text(), "/s");
    // Two forward and one back is the second suggestion again.
    ui.key(KeyCode::Char('n'), KeyModifiers::CONTROL);
    ui.key(KeyCode::Char('n'), KeyModifiers::CONTROL);
    ui.key(KeyCode::Char('b'), KeyModifiers::CONTROL);
    ui.key(KeyCode::Char('y'), KeyModifiers::CONTROL);
    assert_eq!(ui.app.editor_text(), taken);
}

#[tokio::test]
async fn what_is_entered_before_the_session_is_open_is_all_sent_in_order() {
    let turns = vec![FakeTurn::text("one"), FakeTurn::text("two"), FakeTurn::text("three")];
    let mut ui = Harness::new(turns, Some("from the command line"), |_, _| {});
    ui.type_text("typed first");
    ui.press(KeyCode::Enter);
    ui.type_text("typed second");
    ui.press(KeyCode::Enter);
    assert!(ui.app.session().is_none(), "the session is still being opened");
    ui.assert_shows("3 messages wait for the session");
    ui.settle().await;
    let said: Vec<String> = ui.app.session().unwrap().messages().iter().filter_map(|message| message.as_user().map(|user| user.text())).collect();
    assert_eq!(said, ["from the command line", "typed first", "typed second"]);
    assert_eq!(ui.provider.requests().len(), 3);
    assert!(!ui.shows("wait for the session"));
}

#[tokio::test]
async fn tool_output_is_short_until_asked_for() {
    let turns = vec![FakeTurn::tool_call("bash", json!({"command": "seq 1 12", "description": "Counting"})), FakeTurn::text("Counted.")];
    let mut ui = Harness::start(turns, |_, _| {}).await;
    ui.enter("count").await;
    ui.assert_shows("✓ $ seq 1 12");
    ui.assert_shows("… 6 more lines (Ctrl+O shows all)");
    assert!(!ui.shows("│ 12"));
    ui.key(KeyCode::Char('o'), KeyModifiers::CONTROL);
    ui.assert_shows("│ 12");
    ui.assert_shows("Counted.");
    assert_eq!(ui.provider.requests().len(), 2);
}

#[tokio::test]
async fn interrupting_stops_the_agent_and_gives_back_what_was_queued() {
    let mut ui = Harness::start(vec![FakeTurn::hang()], |_, _| {}).await;
    ui.type_text("first");
    ui.press(KeyCode::Enter);
    // The run never ends by itself. Wait until the model has the request: a message sent
    // before that would simply go along with the first one.
    ui.until("the request to be on its way", |ui| ui.provider.requests().len() == 1 && ui.shows("Working…")).await;
    ui.type_text("second");
    ui.press(KeyCode::Enter);
    ui.until("the second prompt to be queued", |ui| ui.shows("1 queued")).await;
    // Up on the empty prompt takes the queued message back, to change it.
    ui.press(KeyCode::Up);
    ui.until("the queued prompt to come back", |ui| ui.app.editor_text() == "second" && !ui.shows("1 queued")).await;
    ui.type_text(" thought");
    ui.press(KeyCode::Enter);
    ui.until("the changed prompt to be queued", |ui| ui.shows("1 queued")).await;
    ui.press(KeyCode::Esc);
    // Both halves of the end of a run: the row that says it stopped, and the working indicator
    // that goes with the run being over.
    ui.until("the run to be marked as stopped", |ui| ui.shows("■ Stopped") && !ui.shows("Working…")).await;
    assert_eq!(ui.app.editor_text(), "second thought");
}

#[tokio::test]
async fn a_message_that_is_taken_back_joins_what_is_being_written() {
    let mut ui = Harness::start(vec![FakeTurn::hang()], |_, _| {}).await;
    ui.type_text("first");
    ui.press(KeyCode::Enter);
    ui.until("the request to be on its way", |ui| ui.provider.requests().len() == 1 && ui.shows("Working…")).await;
    ui.type_text("second");
    ui.press(KeyCode::Enter);
    ui.until("the second prompt to be queued", |ui| ui.shows("1 queued")).await;
    ui.type_text("third");
    ui.press(KeyCode::Enter);
    ui.until("the third prompt to be queued", |ui| ui.shows("2 queued")).await;
    // Up twice before anything is back takes one message, not two. What is typed meanwhile
    // stays: the message lands in front of it.
    ui.press(KeyCode::Up);
    ui.press(KeyCode::Up);
    ui.type_text("more");
    ui.until("the message queued last to come back", |ui| ui.app.editor_text() == "third\n\nmore" && ui.shows("1 queued")).await;
    // Interrupting gives back the rest, also with a prompt that is not empty.
    ui.press(KeyCode::Esc);
    ui.until("the stop and the returned messages", |ui| ui.shows("■ Stopped") && ui.app.editor_text() == "second\n\nthird\n\nmore").await;
    assert!(ui.app.session().unwrap().queued_messages().steering.is_empty());
}

#[tokio::test]
async fn a_long_conversation_scrolls_and_says_where_it_is() {
    let long = (1..=80).map(|line| format!("line {line}")).collect::<Vec<_>>().join("\n\n");
    let mut ui = Harness::start(vec![FakeTurn::text(long)], |_, _| {}).await;
    ui.enter("go").await;
    ui.assert_shows("line 80");
    assert!(!ui.shows("line 1 "));
    ui.press(KeyCode::PageUp);
    ui.assert_shows("lines above the end");
    assert!(!ui.shows("line 80"));
    ui.key(KeyCode::Home, KeyModifiers::CONTROL);
    ui.assert_shows("› go");
    ui.key(KeyCode::End, KeyModifiers::CONTROL);
    ui.assert_shows("line 80");

    // The bar at the right edge shows where the view is: at the bottom now, at the top after
    // going to the start.
    let bar = |ui: &mut Harness| ui.screen().iter().enumerate().filter(|(_, line)| line.ends_with('█')).map(|(row, _)| row).collect::<Vec<_>>();
    let at_the_end = bar(&mut ui);
    ui.key(KeyCode::Home, KeyModifiers::CONTROL);
    let at_the_start = bar(&mut ui);
    assert!(!at_the_end.is_empty() && at_the_start.first() == Some(&0), "{at_the_start:?} {at_the_end:?}");
    assert!(at_the_end[0] > *at_the_start.last().unwrap(), "{at_the_start:?} {at_the_end:?}");

    // A conversation that fits has no bar.
    let mut ui = Harness::start(vec![FakeTurn::text("short")], |_, _| {}).await;
    ui.enter("go").await;
    assert!(bar(&mut ui).is_empty());
}

#[tokio::test]
async fn ctrl_c_clears_then_asks_before_quitting() {
    let mut ui = Harness::start(Vec::new(), |_, _| {}).await;
    ui.type_text("draft");
    ui.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(ui.app.editor_text(), "");
    assert!(!ui.app.wants_to_quit());
    ui.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    ui.assert_shows("Press Ctrl+C again to quit.");
    ui.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(ui.app.wants_to_quit());
}

#[tokio::test]
async fn the_tree_bookmarks_a_point_and_goes_back_to_it_with_a_summary_about_one_thing() {
    let turns = vec![FakeTurn::text("first answer"), FakeTurn::text("second answer"), FakeTurn::text("## Goal\nWhat the branch found.")];
    let mut ui = Harness::start(turns, |_, _| {}).await;
    ui.enter("question one").await;
    ui.enter("question two").await;

    // Bookmark the first answer.
    ui.enter("/tree").await;
    ui.type_text("first answer");
    ui.press(KeyCode::Enter);
    ui.assert_shows("This point of the conversation");
    ui.type_text("bookmark");
    ui.press(KeyCode::Enter);
    ui.assert_shows("Bookmark (leave empty to remove it)");
    ui.type_text("before the detour");
    ui.press(KeyCode::Enter);
    // The confirmation is published by the session, not by a run. `settle` stops as soon as
    // nothing is in flight, which on a busy machine can be before this has been drawn, so the
    // test waits for the notice itself.
    ui.until("the bookmark to be confirmed", |ui| ui.shows("Bookmarked that point as: before the detour.")).await;

    // The bookmark finds the entry again. Go back to it, with a summary about one thing.
    ui.enter("/tree").await;
    ui.type_text("detour");
    ui.press(KeyCode::Enter);
    ui.type_text("summary of");
    ui.press(KeyCode::Enter);
    ui.assert_shows("What should the summary pay attention to?");
    ui.type_text("the open questions");
    ui.press(KeyCode::Enter);
    // A branch summary is its own request, and the session is not "running" while it is made, so
    // this waits for the request and then for what comes of it.
    ui.until("the summarizer to be asked", |ui| ui.provider.requests().len() == 3).await;
    let requests = ui.provider.requests();
    assert!(format!("{:?}", requests[2]).contains("the open questions"), "the instructions reach the summarizer");
    ui.until("the summary of the branch left", |ui| ui.shows("Summary of a branch you came back from")).await;
    ui.assert_shows("first answer");
    assert!(!ui.shows("second answer"), "the branch that was left is not part of the conversation any more");
}

#[tokio::test]
async fn a_shell_command_is_marked_before_it_is_sent() {
    let mut ui = Harness::start(Vec::new(), |_, _| {}).await;
    ui.type_text("ls");
    ui.assert_shows("› ls");
    ui.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    ui.type_text("!ls");
    ui.assert_shows("$ !ls");
    assert!(!ui.shows("› !ls"));
}

#[tokio::test]
async fn leaving_names_the_session_to_come_back_to_only_when_it_was_saved() {
    let mut ui = Harness::start(Vec::new(), |_, _| {}).await;
    assert_eq!(ui.app.shutdown().await, Leaving { saved: None, closed: true, unsaved: 0 }, "nothing was said, so nothing was saved");

    let mut ui = Harness::start(vec![FakeTurn::text("Hello.")], |_, _| {}).await;
    ui.enter("hello").await;
    let id = ui.app.session().unwrap().session_id();
    assert_eq!(ui.app.shutdown().await, Leaving { saved: Some(id), closed: true, unsaved: 0 });
}

/// An extension that never finishes hearing that the session ends.
struct NeverDone;

impl Extension for NeverDone {
    fn name(&self) -> &str {
        "never-done"
    }

    fn on_event<'a>(&'a self, event: &'a SessionEvent, _context: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if matches!(event, SessionEvent::SessionShutdown) {
                std::future::pending::<()>().await;
            }
        })
    }
}

/// An extension that asks the user something when the session ends, and keeps the answer.
struct AsksAtTheEnd {
    answer: Arc<Mutex<Option<Option<bool>>>>,
}

impl Extension for AsksAtTheEnd {
    fn name(&self) -> &str {
        "asks-at-the-end"
    }

    fn on_event<'a>(&'a self, event: &'a SessionEvent, context: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if matches!(event, SessionEvent::SessionShutdown) {
                let answer = context.ui().confirm("Keep the notes?", "").await;
                *self.answer.lock().unwrap() = Some(answer);
            }
        })
    }
}

#[tokio::test]
async fn leaving_does_not_wait_for_a_session_that_will_not_close() {
    let mut ui = Harness::start(vec![FakeTurn::text("Hello.")], |options, _| options.extensions = vec![Arc::new(NeverDone)]).await;
    ui.enter("hello").await;
    let id = ui.app.session().unwrap().session_id();
    let started = Instant::now();
    let leaving = ui.app.shutdown_within(Duration::from_millis(200)).await;
    assert_eq!(leaving, Leaving { saved: Some(id), closed: false, unsaved: 0 });
    assert!(started.elapsed() < Duration::from_secs(10));

    // A question asked while the session closes gets no answer, at once: nobody is there
    // for it any more. So the session does close.
    let answer = Arc::new(Mutex::new(None));
    let asks = AsksAtTheEnd { answer: Arc::clone(&answer) };
    let mut ui = Harness::start(Vec::new(), move |options, _| options.extensions = vec![Arc::new(asks)]).await;
    assert!(ui.app.shutdown_within(Duration::from_secs(30)).await.closed);
    assert_eq!(*answer.lock().unwrap(), Some(None));
}

#[tokio::test]
async fn a_failure_inside_tau_is_said_in_the_conversation_and_only_a_few_times() {
    let mut ui = Harness::start(Vec::new(), |_, _| {}).await;
    let shown: Vec<bool> = (1..=5).map(|index| ui.app.failed_inside(&format!("thread 'worker' panicked at src/x.rs:{index}:1:\nboom {index}"))).collect();
    ui.assert_shows("A part of Tau failed.");
    ui.assert_shows("boom 1");
    ui.assert_shows("boom 3");
    ui.assert_shows("Further failures are not shown here. Tau prints them when you leave.");
    assert!(!ui.shows("boom 4") && !ui.shows("boom 5"));
    // The caller is told which ones were not shown, and keeps those for the end.
    assert_eq!(shown, [true, true, true, false, false]);
}

#[tokio::test]
async fn a_session_that_cannot_open_says_why_and_offers_to_connect_a_provider() {
    // The provider is the test's own, so the keys in the environment play no part.
    let mut ui = Harness::start(Vec::new(), |options, _| {
        options.provider_override = None;
        options.provider = Some("locked".to_owned());
    })
    .await;
    assert!(ui.app.session().is_none());
    ui.assert_shows("Connect a provider");
    // Nobody asked for this list, so it takes no key that was on its way to the prompt: what
    // is typed goes on into the prompt, and Enter chooses nothing.
    ui.assert_shows("one moment…");
    ui.type_text("lo");
    ui.press(KeyCode::Enter);
    assert!(ui.app.has_modal());
    ui.assert_shows("Connect a provider");
    assert_eq!(ui.app.editor_text(), "lo");
    ui.clock.keyboard_goes_quiet();
    ui.press(KeyCode::Esc);
    assert!(!ui.app.has_modal());
    ui.assert_shows("No credentials for Locked");
    let _ = &ui.cwd;
}

#[tokio::test]
async fn the_suggestions_never_outlive_the_text_they_were_worked_out_for() {
    let mut ui = Harness::start(Vec::new(), |_, cwd| std::fs::write(cwd.join("later.md"), "x").unwrap()).await;
    ui.until("the file list", |ui| {
        ui.type_text("@");
        let listed = ui.shows("later.md");
        ui.press(KeyCode::Backspace);
        listed
    })
    .await;
    // The list is open for a reference in the middle of a line. A new line leaves the
    // reference behind, and the list with it.
    ui.type_text("see  later");
    for _ in 0..6 {
        ui.press(KeyCode::Left);
    }
    ui.type_text("@");
    ui.assert_shows("later.md");
    ui.key(KeyCode::Char('j'), KeyModifiers::CONTROL);
    assert_eq!(ui.app.editor_text(), "see @\n later");
    assert!(!ui.shows("later.md"), "the list closed with the new line");
    // Tab and Enter take nothing, where they used to end the interface.
    ui.press(KeyCode::Tab);
    assert_eq!(ui.app.editor_text(), "see @\n later");

    // The same when the text is replaced from outside while the list is open.
    ui.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    ui.type_text("look at @la");
    ui.assert_shows("later.md");
    ui.app.on_message(AppMessage::Restore("x".to_owned()));
    assert_eq!(ui.app.editor_text(), "x\n\nlook at @la");
    ui.press(KeyCode::Tab);
    assert_eq!(ui.app.editor_text(), "x\n\nlook at later.md ", "the path goes where the reference was");
}

#[tokio::test]
async fn enter_on_a_list_with_nothing_to_choose_does_not_answer_a_question() {
    let mut ui = Harness::start(Vec::new(), |_, _| {}).await;
    let bridge = ui.app.bridge();
    let mut color = tokio::spawn(async move { bridge.select("Which color?", &["red".to_owned(), "green".to_owned()]).await });
    ui.until("the question", |ui| ui.shows("Which color?")).await;
    ui.clock.keyboard_goes_quiet();
    ui.type_text("zzz");
    ui.assert_shows("nothing matches");
    ui.press(KeyCode::Enter);
    assert!(ui.app.has_modal(), "the question is still there");
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut color).await.is_err(), "and nobody was told that it got no answer");
    for _ in 0..3 {
        ui.press(KeyCode::Backspace);
    }
    ui.press(KeyCode::Enter);
    assert_eq!(color.await.unwrap(), Some(0));
}

#[tokio::test]
async fn the_tools_browser_says_what_each_tool_costs() {
    // "Should this extension be installed" is a question about what the model is sent on every
    // request, and until the browser said that, it was a question nobody could answer from inside
    // tau. The heading carries the total; a row carries its own figure.
    let mut ui = Harness::start(Vec::new(), |_, _| {}).await;
    ui.enter("/tools").await;
    ui.until("the tools tab", |ui| ui.shows("Tools (")).await;
    let screen = ui.screen().join("\n");
    assert!(screen.contains("total)"), "the heading names the total cost:\n{screen}");
    assert!(screen.contains("~"), "a row names its own cost:\n{screen}");
    // Opening one repeats the figure and says who added it, which is the pair of facts a person
    // needs before deciding to turn anything off.
    ui.type_text("read");
    ui.press(KeyCode::Enter);
    ui.assert_shows("Sent to the model on every request, in its own words: built-in");
    ui.press(KeyCode::Esc);
}

#[tokio::test]
async fn a_question_with_choices_also_takes_the_answer_typed_in_stead() {
    let mut ui = Harness::start(Vec::new(), |_, _| {}).await;
    let bridge = ui.app.bridge();
    let color = tokio::spawn(async move { bridge.select_or_type("Which color?", &["red".to_owned(), "green".to_owned()]).await });
    ui.until("the question", |ui| ui.shows("Which color?")).await;
    ui.clock.keyboard_goes_quiet();
    // Two options and nothing typed: the count says 2. It said "2 of 3" while the typed row was
    // counted in the total before there was any text to put in it.
    assert!(!ui.shows("of 3"), "the help line does not offer a row that is not there:\n{}", ui.screen().join("\n"));
    // Typing still filters, and the words themselves are offered underneath what they match.
    ui.type_text("purple");
    ui.assert_shows("purple");
    ui.assert_shows("answer in your own words");
    ui.press(KeyCode::End);
    ui.press(KeyCode::Enter);
    assert_eq!(color.await.unwrap(), Some(Choice::Typed("purple".to_owned())), "the typed text is the answer");
}

#[tokio::test]
async fn in_a_question_that_takes_text_a_matching_option_is_still_what_enter_picks() {
    let mut ui = Harness::start(Vec::new(), |_, _| {}).await;
    let bridge = ui.app.bridge();
    let color = tokio::spawn(async move { bridge.select_or_type("Which color?", &["red".to_owned(), "green".to_owned()]).await });
    ui.until("the question", |ui| ui.shows("Which color?")).await;
    ui.clock.keyboard_goes_quiet();
    ui.type_text("red");
    ui.press(KeyCode::Enter);
    assert_eq!(color.await.unwrap(), Some(Choice::Selected(0)), "typing that leaves a matching row chooses it, not the typed row underneath");
    // With the filter cleared there is no text to answer with, so the typed row is not on screen.
    for _ in 0..3 {
        ui.press(KeyCode::Backspace);
    }
    assert!(!ui.shows("answer in your own words"), "the typed row is not offered with nothing typed");
}

#[tokio::test]
async fn how_to_leave_is_said_also_while_the_session_is_still_opening() {
    let mut ui = Harness::in_an_unknown_project().await;
    ui.clock.keyboard_goes_quiet();
    // Ctrl+C closes the question; the session goes on opening. A second one asks to leave.
    ui.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    ui.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    ui.assert_shows("Press Ctrl+C again to quit.");
    ui.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(ui.app.wants_to_quit());
}

#[tokio::test]
async fn configuration_problems_are_shown_and_a_project_theme_loads_once_trusted() {
    let mut ui = Harness::start(Vec::new(), |options, _| {
        options.config.tui.theme = Some("nope".to_owned());
        options.config.tui.keybindings.insert("quit".to_owned(), "hyper+q".to_owned());
    })
    .await;
    ui.assert_shows("There is no theme named nope; using ansi.");
    ui.assert_shows("tui.keybindings.quit");
    assert_eq!(ui.app.theme_name(), "ansi");

    let mut ui = Harness::start(Vec::new(), |options, cwd| {
        std::fs::create_dir_all(cwd.join(".tau/themes")).unwrap();
        std::fs::write(cwd.join(".tau/themes/ocean.toml"), "base = \"dark\"\n[colors]\naccent = \"#00aaff\"\n").unwrap();
        options.config.tui.theme = Some("ocean".to_owned());
        options.trust_override = Some(true);
    })
    .await;
    assert_eq!(ui.app.theme_name(), "ocean");
    assert!(!ui.shows("There is no theme named"));
    // Choosing a theme by hand sticks for the rest of the session, also across /new.
    ui.enter("/theme light").await;
    ui.enter("/new").await;
    assert_eq!(ui.app.theme_name(), "light");
}

/// Fail during session opening, outside the extension boundary.
struct BrokenStorage;

impl tau_agent::session::SessionStorage for BrokenStorage {
    fn append<'a>(&'a self, _: &'a [tau_agent::session::SessionEntry]) -> BoxFuture<'a, Result<(), tau_agent::session::SessionError>> {
        Box::pin(async { Ok(()) })
    }

    fn read(&self) -> BoxFuture<'_, Result<tau_agent::session::SessionRead, tau_agent::session::SessionError>> {
        Box::pin(async { panic!("reading the session broke") })
    }
}

#[tokio::test]
async fn a_failure_while_the_session_opens_does_not_leave_the_interface_starting_for_ever() {
    let mut ui = Harness::start(Vec::new(), |options, _| options.storage = Some(Arc::new(BrokenStorage))).await;
    assert!(ui.app.session().is_none());
    ui.assert_shows("Tau failed while it opened the session.");
    assert!(!ui.shows("Starting…"), "the interface knows that the attempt is over");
    // So Enter can try again, which it could not while the first attempt counted as running.
    ui.clock.keyboard_goes_quiet();
    ui.press(KeyCode::Esc);
    ui.press(KeyCode::Enter);
    ui.assert_shows("Starting…");
}

/// A provider whose first request fails in a way that passes: it says that it tries again,
/// as the provider layer does, and then answers.
struct TriesAgain(Arc<dyn tau_ai::ModelProvider>);

impl tau_ai::ModelProvider for TriesAgain {
    fn stream(&self, request: tau_ai::StreamRequest, signal: tau_ai::CancellationToken) -> tau_ai::EventStream {
        use futures_util::StreamExt;
        let retry = tau_ai::RetryPolicy::default().event(0, Duration::from_millis(250), "HTTP 503");
        Box::pin(futures_util::stream::once(async move { retry }).chain(self.0.stream(request, signal)))
    }
}

#[tokio::test]
async fn a_compaction_and_a_request_that_is_tried_again_are_shown_in_the_conversation() {
    let turns = vec![FakeTurn::text("first answer"), FakeTurn::text("second answer"), FakeTurn::text("## Goal\nship it")];
    let mut ui = Harness::start(turns, |options, _| {
        let provider = options.provider_override.take().unwrap();
        options.provider_override = Some(Arc::new(TriesAgain(provider)));
    })
    .await;
    ui.enter("one").await;
    // The request was tried again, and the conversation says so once, in the provider's words.
    ui.assert_shows("· Retrying provider request 2/3 after HTTP 503 in 0.25s.");
    assert!(!ui.shows("0.25s.."), "said once, not twice");
    ui.assert_shows("first answer");
    ui.enter("two").await;

    ui.enter("/compact").await;
    ui.assert_shows("· Compacting the conversation…");
    ui.assert_shows("≡ Compacted");
    // The summary can be opened like tool output.
    ui.key(KeyCode::Char('o'), KeyModifiers::CONTROL);
    ui.assert_shows("ship it");
    ui.assert_shows("second answer");
}

#[tokio::test]
async fn an_answer_is_on_the_screen_once_while_it_streams_and_when_it_is_done() {
    // A conversation longer than the screen, then an answer with thinking and text.
    let mut turns: Vec<FakeTurn> = (1..=12).map(|number| FakeTurn::text(format!("answer number {number}"))).collect();
    turns.push(FakeTurn::text("the final answer").with_thinking("weighing it up").with_delay(Duration::from_millis(30)));
    let mut ui = Harness::start(turns, |_, _| {}).await;
    for number in 1..=12 {
        ui.enter(&format!("question {number}")).await;
    }
    ui.type_text("the last question");
    ui.press(KeyCode::Enter);
    // Every state of the screen on the way, and the last one.
    let count = |ui: &mut Harness, text: &str| ui.screen().iter().filter(|line| line.contains(text)).count();
    let mut most = 0;
    ui.until("the final answer", |ui| {
        most = most.max(count(ui, "the final answer"));
        ui.app.session().is_some_and(|session| !session.is_running()) && ui.shows("the final answer")
    })
    .await;
    ui.settle().await;
    assert_eq!((most, count(&mut ui, "the final answer")), (1, 1));
    // In the whole conversation too, not only in the part that is on the screen.
    ui.key(KeyCode::Char('t'), KeyModifiers::CONTROL);
    let session = ui.app.session().unwrap();
    assert_eq!(session.messages().iter().filter(|message| message.text() == "the final answer").count(), 1);
    assert_eq!(count(&mut ui, "weighing it up"), 1, "its thinking, once shown, is there once");
}

#[tokio::test]
async fn a_key_that_changes_nothing_leaves_the_highlighted_suggestion_where_it_is() {
    // What Tab takes after these keys, with the list open on what was typed.
    async fn taken(typed: &str, keys: &[KeyCode]) -> String {
        let mut ui = Harness::start(Vec::new(), |_, _| {}).await;
        ui.type_text(typed);
        for key in keys {
            ui.press(*key);
        }
        ui.press(KeyCode::Tab);
        ui.app.editor_text()
    }
    let first = taken("/s", &[]).await;
    let second = taken("/s", &[KeyCode::Down]).await;
    assert!(first.starts_with("/s") && second.starts_with("/s") && first != second, "{first:?} {second:?}");
    // A key that does nothing to the prompt does nothing to the list either.
    assert_eq!(taken("/s", &[KeyCode::Down, KeyCode::F(9)]).await, second);
    assert_eq!(taken("/s", &[KeyCode::Down, KeyCode::Insert]).await, second);
    // Text that changes starts the list over, on its best match.
    assert_eq!(taken("/s", &[KeyCode::Down, KeyCode::Char('e'), KeyCode::Backspace]).await, first);
}

#[tokio::test]
async fn the_offer_to_quit_ends_with_any_other_key_and_after_two_seconds_also_while_tau_works() {
    let mut ui = Harness::start(Vec::new(), |_, _| {}).await;
    ui.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    ui.assert_shows("Press Ctrl+C again to quit.");
    // Another key takes the offer back. The next Ctrl+C clears what was typed, the one
    // after it offers again, and nothing has quit.
    ui.type_text("x");
    assert!(!ui.shows("Press Ctrl+C again to quit."));
    ui.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(ui.app.editor_text(), "");
    ui.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    ui.assert_shows("Press Ctrl+C again to quit.");
    assert!(!ui.app.wants_to_quit());

    // Offered while the session is still opening, with a prompt from the command line on
    // its way. Two seconds later the offer is over, though Tau has been busy all the time,
    // and the line says what Tau is doing.
    let mut ui = Harness::new(vec![FakeTurn::hang()], Some("hello"), |_, _| {});
    ui.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    ui.assert_shows("Press Ctrl+C again to quit.");
    ui.clock.passed_ms.fetch_add(2_001, Ordering::SeqCst);
    ui.until("the line to say that Tau works", |ui| {
        ui.app.tick();
        ui.shows("Working…")
    })
    .await;
    assert!(!ui.shows("Press Ctrl+C again to quit."));
    // Ctrl+C now stops the run. It does not quit.
    ui.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    ui.until("the run to stop", |ui| ui.shows("■ Stopped")).await;
    assert!(!ui.app.wants_to_quit());
}

#[tokio::test]
async fn the_offer_to_quit_names_the_key_that_is_bound_to_clear() {
    let mut ui = Harness::start(Vec::new(), |options, _| {
        options.config.tui.keybindings.insert("clear".to_owned(), "ctrl+x".to_owned());
    })
    .await;
    ui.key(KeyCode::Char('x'), KeyModifiers::CONTROL);
    ui.assert_shows("Press Ctrl+X again to quit.");
    assert!(!ui.shows("Press Ctrl+C again to quit."));
    // Ctrl+C is some other key here, so it ends the offer, as any key not bound to clear does.
    ui.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(!ui.shows("Press Ctrl+X again to quit."));
    ui.key(KeyCode::Char('x'), KeyModifiers::CONTROL);
    ui.assert_shows("Press Ctrl+X again to quit.");
    ui.key(KeyCode::Char('x'), KeyModifiers::CONTROL);
    assert!(ui.app.wants_to_quit(), "the second press of the bound key quits");
}

#[tokio::test]
async fn a_paste_ends_the_offer_to_quit() {
    let mut ui = Harness::start(Vec::new(), |_, _| {}).await;
    ui.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    ui.assert_shows("Press Ctrl+C again to quit.");
    ui.app.on_terminal_event(Event::Paste("hello".to_owned()));
    assert!(!ui.shows("Press Ctrl+C again to quit."));
    assert_eq!(ui.app.editor_text(), "hello");
}

#[tokio::test]
async fn an_arrow_key_with_a_modifier_also_moves_through_history_and_closes_the_list() {
    let mut ui = Harness::start(Vec::new(), |_, _| {}).await;
    ui.enter("/hotkeys").await;
    ui.type_text("/s");
    ui.assert_shows("/session");
    // Shift+Up extends a selection. Other unbound modifiers, here Alt, still navigate history.
    ui.key(KeyCode::Up, KeyModifiers::SHIFT);
    assert_eq!(ui.app.editor_text(), "/s", "selection must not recall a different prompt");
    ui.key(KeyCode::Up, KeyModifiers::ALT);
    assert_eq!(ui.app.editor_text(), "/hotkeys");
    assert!(!ui.shows("/session"), "the list closed with the text it was for");
}

#[tokio::test]
async fn a_command_typed_under_another_of_its_names_or_in_capitals_is_sent_as_it_is() {
    let mut ui = Harness::start(Vec::new(), |_, _| {}).await;
    ui.enter("/Hotkeys").await;
    ui.assert_shows("show or hide thinking");
    assert_eq!(ui.app.editor_text(), "");
    // `/exit` is another name of `/quit`, which is what the list shows for it.
    ui.type_text("/exit");
    ui.assert_shows("/quit");
    ui.press(KeyCode::Enter);
    ui.settle().await;
    assert!(ui.app.wants_to_quit(), "sent, not completed: {:?}", ui.app.editor_text());
}

#[tokio::test]
async fn a_name_typed_in_full_is_sent_also_when_other_names_begin_with_it() {
    // A prompt template named `re`. Three commands begin with that, and come before it in
    // the list of everything that can be typed after a slash.
    let mut ui = Harness::start(vec![FakeTurn::text("reviewed")], |_, cwd| {
        let prompts = cwd.parent().unwrap().join("home/.tau/prompts");
        std::fs::create_dir_all(&prompts).unwrap();
        std::fs::write(prompts.join("re.md"), "Answer with the word reviewed.").unwrap();
    })
    .await;
    ui.type_text("/re");
    ui.assert_shows("/resume");
    ui.press(KeyCode::Enter);
    ui.settle().await;
    assert_eq!(ui.app.editor_text(), "", "sent, not completed to a command that begins with it");
    let requests = ui.provider.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].messages[0].text().contains("Answer with the word reviewed."));
}

#[tokio::test]
async fn a_prompt_that_comes_back_from_the_history_opens_no_list_of_suggestions() {
    let mut ui = Harness::start(Vec::new(), |_, _| {}).await;
    ui.enter("/hotkeys").await;
    ui.enter("/session").await;
    // Up goes through the earlier prompts, one for each key, though each is a command.
    ui.press(KeyCode::Up);
    assert_eq!(ui.app.editor_text(), "/session");
    ui.press(KeyCode::Up);
    assert_eq!(ui.app.editor_text(), "/hotkeys");
    ui.press(KeyCode::Down);
    assert_eq!(ui.app.editor_text(), "/session");
    // Changing it brings the suggestions back.
    assert!(!ui.shows("Show session info and statistics."));
    ui.press(KeyCode::Backspace);
    ui.assert_shows("Show session info and statistics.");
}

#[tokio::test]
async fn a_prompt_that_comes_back_from_the_history_stays_free_of_suggestions_while_a_key_moves_the_cursor_but_not_the_text() {
    let mut ui = Harness::start(Vec::new(), |_, _| {}).await;
    ui.enter("/session").await;
    ui.press(KeyCode::Up);
    assert_eq!(ui.app.editor_text(), "/session");
    assert!(!ui.shows("Show session info and statistics."));
    // None of these change the text, so none of them reopens the list either.
    for key in [KeyCode::End, KeyCode::Home, KeyCode::Left, KeyCode::F(9)] {
        ui.press(key);
        assert!(!ui.shows("Show session info and statistics."), "{key:?} reopened the list");
        assert_eq!(ui.app.editor_text(), "/session");
    }
    // Changing the text brings the suggestions back, as the test above already shows for
    // Backspace; nothing more to prove about that case here. The loop above left the cursor
    // at the start (Home, then Left and F9 did nothing more to it); Backspace there would
    // delete nothing, so put it at the end first, itself one more no-op cursor move.
    ui.press(KeyCode::End);
    assert!(!ui.shows("Show session info and statistics."), "End reopened the list");
    ui.press(KeyCode::Backspace);
    assert_eq!(ui.app.editor_text(), "/sessio");
    ui.assert_shows("Show session info and statistics.");
}

#[tokio::test]
async fn the_sidebar_can_open_on_either_side_and_be_toggled() {
    use tau_coding::config::SidebarPosition;
    fn sidebar_column(ui: &mut Harness) -> Option<usize> {
        let screen = ui.screen();
        screen.iter().find_map(|row| row.find("Session").map(|offset| row[..offset].chars().count()))
    }
    for (position, column) in [(SidebarPosition::Left, 1), (SidebarPosition::Right, 68)] {
        let mut ui = Harness::start(Vec::new(), |options, _| options.config.tui.sidebar_position = Some(position)).await;
        assert_eq!(sidebar_column(&mut ui), Some(column));
        ui.enter("/sidebar").await;
        assert!(!ui.shows("(unnamed)"));
        ui.enter("/sidebar").await;
        assert_eq!(sidebar_column(&mut ui), Some(column));
    }
    let mut ui = Harness::start(Vec::new(), |options, _| options.config.tui.sidebar_position = Some(SidebarPosition::Off)).await;
    assert!(!ui.shows("(unnamed)"));
    ui.enter("/sidebar").await;
    assert_eq!(sidebar_column(&mut ui), Some(68));
}

#[tokio::test]
async fn the_model_picker_marks_favorites_and_filters_without_losing_a_search() {
    let mut ui = Harness::start(Vec::new(), |_, _| {}).await;
    ui.enter("/model").await;
    ui.press(KeyCode::Char(' '));
    assert_eq!(ui.app.session().unwrap().favorite_models().iter().map(|model| model.key()).collect::<Vec<_>>(), ["fake/fake-model"]);
    ui.type_text("fake other");
    ui.press(KeyCode::Tab);
    ui.assert_shows("Model: favorites only");
    ui.assert_shows("nothing matches");
    ui.assert_shows("› fake other");
    ui.press(KeyCode::Tab);
    ui.assert_shows("fake/other-model");
    ui.key(KeyCode::Char(' '), KeyModifiers::CONTROL);
    ui.press(KeyCode::Tab);
    ui.assert_shows("fake/other-model");
    ui.press(KeyCode::Enter);
    ui.settle().await;
    assert_eq!(ui.app.session().unwrap().model().key(), "fake/other-model");
}

#[tokio::test]
async fn the_tree_can_filter_by_bookmarks_or_tools_and_show_bookmark_times() {
    let turns = vec![FakeTurn::tool_call("read", json!({"path": "sample.txt"})), FakeTurn::text("read complete")];
    let mut ui = Harness::start(turns, |_, cwd| std::fs::write(cwd.join("sample.txt"), "data").unwrap()).await;
    ui.enter("read that file").await;
    let session = ui.app.session().unwrap().clone();
    let row = session.tree().into_iter().find(|row| row.title.contains("read complete")).unwrap();
    let bookmark = session.set_label(&row.entry_id, Some("recorded")).await.unwrap();
    let time = tau_coding::session_manager::format_time(bookmark.timestamp);
    ui.enter("/tree").await;
    ui.assert_shows("tool call: read");
    ui.key(KeyCode::Char('t'), KeyModifiers::CONTROL);
    ui.assert_shows("without tool calls");
    assert!(!ui.shows("tool call: read"));
    ui.key(KeyCode::Char('t'), KeyModifiers::CONTROL);
    ui.assert_shows("tool call: read");
    ui.key(KeyCode::Char('f'), KeyModifiers::CONTROL);
    ui.assert_shows("Bookmarked points");
    assert!(!ui.shows("tool call: read"));
    ui.assert_shows("recorded");
    ui.key(KeyCode::Char('l'), KeyModifiers::CONTROL);
    ui.assert_shows(&format!("recorded · {time}"));
}

#[tokio::test]
async fn the_tab_title_carries_a_moving_mark_while_a_run_is_in_flight_and_stops_carrying_it_after() {
    // The tab is what a person sees from the other side of the room, or from another tab: the one
    // question worth answering there is whether this session is working.
    let mut ui = Harness::start(vec![FakeTurn::text("an answer")], |_, _| {}).await;
    assert_eq!(ui.title(), "tau · project", "an idle session names itself and nothing else: {}", ui.title());

    ui.app.on_session_event(*Box::new(SessionEvent::Agent(AgentEvent::AgentStart)));
    let working = ui.title();
    assert!(working.ends_with("tau · project"), "{working}");
    assert!(working.chars().next().is_some_and(|first| !first.is_ascii()), "a run started with no mark in the tab title: {working}");

    // The mark moves on the title's own clock, which is slower than the transcript's spinner.
    ui.frames(3);
    assert_ne!(ui.title(), working, "three frames went by and the tab title did not move");
    let moved = ui.title();
    ui.frames(2);
    assert_eq!(ui.title(), moved, "the title stepped twice in the time the transcript's spinner steps once");

    ui.app.on_session_event(*Box::new(SessionEvent::AgentSettled));
    assert_eq!(ui.title(), "tau · project", "the mark outlived the run");
    ui.frames(30);
    assert_eq!(ui.title(), "tau · project", "an idle interface is not animating: {}", ui.title());
}

#[tokio::test]
async fn a_template_marked_for_editing_lands_in_the_input_instead_of_going_to_the_model() {
    // The screen half of `edit: true`: the session says what the expansion is, and the interface
    // has to leave it where the person can change it -- not send it, and not show it as an answer.
    let mut harness = Harness::start(vec![FakeTurn::text("the model never saw it")], |options, _cwd| {
        let directory = options.paths.home.join("prompts");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("commit.md"), "---\nedit: true\n---\nSummarize what changed in $1.\n").unwrap();
    })
    .await;

    harness.enter("/commit src/x.rs").await;

    // The composer carries the rendered text, waiting.
    harness.assert_shows("Summarize what changed in src/x.rs");
    // Nothing was sent: no user message in the transcript, and no turn taken from the model.
    assert!(harness.provider.requests().is_empty(), "the template was sent to the model as well as composed");
    assert!(!harness.shows("the model never saw it"));
    // And the note says what to do next, because the text is sitting in a box that normally sends.
    harness.assert_shows("Edited from the template");

    // Editing it and pressing Enter sends the edited text.
    harness.enter(" and the tests").await;
    harness.settle().await;
    let sent = said(&harness.provider);
    assert!(sent.iter().any(|prompt| prompt.contains("Summarize what changed in src/x.rs") && prompt.contains("and the tests")), "{sent:?}");
}

#[tokio::test]
async fn the_edit_command_composes_a_template_that_does_not_ask_for_it() {
    let mut harness = Harness::start(vec![FakeTurn::text("unused")], |options, _cwd| {
        let directory = options.paths.home.join("prompts");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("review.md"), "---\ndescription: Review a change\n---\nReview $1 for correctness.\n").unwrap();
    })
    .await;

    harness.enter("/edit review src/parser.rs").await;
    harness.assert_shows("Review src/parser.rs for correctness");
    assert!(harness.provider.requests().is_empty());

    // The same template typed bare, with no flag in its file, still goes straight to the model.
    harness.enter("/review src/parser.rs").await;
    harness.settle().await;
    let sent = said(&harness.provider);
    assert!(sent.iter().any(|prompt| prompt.contains("Review src/parser.rs for correctness")), "{sent:?}");
}

/// An extension with one widget, so the strip can be tested without dragging `plan-mode` in.
struct WidgetExtension {
    lines: Vec<&'static str>,
}

impl Extension for WidgetExtension {
    fn name(&self) -> &str {
        "widget"
    }

    fn register(&self, api: &mut tau_coding::extensions::ExtensionApi<'_>) {
        for line in &self.lines {
            struct One(&'static str);
            impl tau_coding::extensions::Widget for One {
                fn render(&self, _view: &tau_coding::extensions::WidgetView) -> Option<String> {
                    Some(self.0.to_owned())
                }
            }
            api.register_widget(One(line));
        }
    }
}

#[tokio::test]
async fn an_extensions_widget_is_drawn_above_the_input() {
    let mut harness = Harness::start(vec![FakeTurn::text("answer")], |options, _cwd| {
        options.extensions = vec![Arc::new(WidgetExtension { lines: vec!["3 files changed"] })];
    })
    .await;

    harness.assert_shows("3 files changed");
    // The input is still there and still works: the whole argument about a strip is that it must
    // not take the rows the person needs.
    harness.type_text("still typing");
    harness.assert_shows("still typing");
}

#[tokio::test]
async fn two_widgets_get_their_own_rows_in_the_order_they_registered() {
    let mut harness = Harness::start(vec![FakeTurn::text("answer")], |options, _cwd| {
        options.extensions = vec![Arc::new(WidgetExtension { lines: vec!["first line", "second line"] })];
    })
    .await;

    let screen = harness.screen();
    let at = |text: &str| screen.iter().position(|line| line.contains(text)).unwrap_or_else(|| panic!("{text:?} not on screen:\n{}", screen.join("\n")));
    assert!(at("first line") < at("second line"), "registration order is the only arbitration of the strip:\n{}", screen.join("\n"));
}

#[tokio::test]
async fn a_short_terminal_keeps_the_input_and_gives_up_the_widgets() {
    // The priority has to be tested rather than asserted: with the strip allowed to grow, a small
    // terminal would lose the thing being typed to a line of decoration.
    let mut harness = Harness::new(vec![FakeTurn::text("answer")], None, |options, _cwd| {
        options.extensions = vec![Arc::new(WidgetExtension { lines: vec!["one", "two", "three", "four", "five"] })];
    });
    harness.terminal = Terminal::new(TestBackend::new(60, 6)).unwrap();
    harness.settle().await;

    let screen = harness.screen().join("\n");
    // Five widgets asked for a row each in a six-row terminal. The input keeps its row and the
    // strip gives rows up -- which is the priority the layout is built to have, and the reason the
    // band is a `Length` of its own rather than text folded into the status line.
    assert!(screen.contains('\u{203a}'), "the input prompt vanished from a 6-row terminal:\n{screen}");
    let drawn = ["one", "two", "three", "four", "five"].iter().filter(|line| screen.contains(**line)).count();
    assert!(drawn < 5, "all {drawn} widget rows were kept, so something else was pushed off:\n{screen}");

    // And on a screen with room, the cap still holds: four rows, however many were registered.
    harness.terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let roomy = harness.screen().join("\n");
    let drawn = ["one", "two", "three", "four", "five"].iter().filter(|line| roomy.contains(**line)).count();
    assert_eq!(drawn, 4, "the strip is capped at four rows:\n{roomy}");
}

/// An extension that takes one named key, and records every key it was offered.
struct KeyEater {
    key: &'static str,
    offered: Arc<Mutex<Vec<String>>>,
}

impl Extension for KeyEater {
    fn name(&self) -> &str {
        "key-eater"
    }

    fn on_key(&self, key: &tau_coding::extensions::KeyEventView) -> tau_coding::extensions::KeyAction {
        self.offered.lock().unwrap().push(key.key.clone());
        if key.key == self.key {
            return tau_coding::extensions::KeyAction::Consume;
        }
        tau_coding::extensions::KeyAction::Pass
    }
}

#[tokio::test]
async fn an_extension_that_takes_a_key_stops_it_reaching_the_input() {
    let offered = Arc::new(Mutex::new(Vec::new()));
    let asked = Arc::clone(&offered);
    let mut harness = Harness::start(vec![FakeTurn::text("answer")], move |options, _cwd| {
        options.extensions = vec![Arc::new(KeyEater { key: "x", offered })];
    })
    .await;

    harness.enter("a-x-b").await;

    // What the model was asked is the input as it survived the intercept: the taken key left no
    // mark, and the keys around it behaved exactly as they always did. Asserting the send rather
    // than the caret position says the key was gone where it matters, not just on the frame.
    let sent = said(&harness.provider);
    // `a-x-b` with the `x` gone is `a--b`: the two hyphens stay, because taking a key removes that
    // keystroke and nothing else -- it is not a delete-backwards, and an intercept that also
    // swallowed a neighbour would be a much worse bug to find from the screen alone.
    assert_eq!(sent, ["a--b"], "the intercepted key reached the model, or took something with it: {sent:?}");
    // The extension was asked about every key no binding claimed, in the order typed, and the taken
    // one is spelled the way a person would write it under `[tui.keybindings]`.
    assert_eq!(asked.lock().unwrap().clone(), ["a", "-", "x", "-", "b"], "the keys offered were not the ones typed");
}

#[tokio::test]
async fn a_bound_key_is_never_offered_to_an_extension() {
    // Interrupting, quitting and the fold are answered before the intercept, so no extension can
    // make Tau harder to leave. `ctrl+o` is bound; this extension names it and is never asked.
    let offered = Arc::new(Mutex::new(Vec::new()));
    let asked = Arc::clone(&offered);
    let mut harness = Harness::start(vec![FakeTurn::text("answer")], move |options, _cwd| {
        options.extensions = vec![Arc::new(KeyEater { key: "ctrl+o", offered })];
    })
    .await;

    harness.key(KeyCode::Char('o'), KeyModifiers::CONTROL);
    let asked = asked.lock().unwrap().clone();
    assert!(!asked.iter().any(|key| key == "ctrl+o"), "a bound key was offered anyway: {asked:?}");
    // The binding still did its own job: `ctrl+o` opens the fold, which is a state the app keeps.
    assert!(harness.app.expanded(), "the bound key was swallowed by the intercept");
}

#[tokio::test]
async fn a_key_typed_while_a_list_is_up_goes_to_the_list() {
    // A modal owns the keys while it is on screen. An extension that took one there could eat the
    // answer to a question or the letter that filters a list, which is the one class of key a person
    // cannot recover by typing it again -- so the intercept sits below the modal, not beside it.
    let offered = Arc::new(Mutex::new(Vec::new()));
    let asked = Arc::clone(&offered);
    let mut harness = Harness::start(vec![FakeTurn::text("answer")], move |options, _cwd| {
        options.extensions = vec![Arc::new(KeyEater { key: "x", offered })];
    })
    .await;

    // Open the session list, which is a modal, then type the key this extension claims.
    harness.enter("/resume").await;
    assert!(harness.app.has_modal(), "the list did not open: \n{}", harness.screen().join("\n"));
    harness.press(KeyCode::Char('x'));

    let asked = asked.lock().unwrap().clone();
    assert!(!asked.contains(&"x".to_owned()), "the extension was offered a key while a list had it: {asked:?}");
    // And the key did what the list does with a letter: it filtered.
    harness.assert_shows("x");
}

#[tokio::test]
async fn retry_re_asks_the_last_prompt_and_leaves_the_rejected_answer_behind() {
    let mut harness = Harness::start(vec![FakeTurn::text("the first answer"), FakeTurn::text("the second answer")], |_options, _cwd| {}).await;

    harness.enter("fix the flaky test").await;
    harness.settle().await;
    harness.assert_shows("the first answer");

    harness.enter("/retry").await;
    // The retry starts a run from inside the command, so the settle after `enter` has nothing to
    // wait for -- the turn begins after the note is drawn. Wait for the answer itself.
    harness.until("the retry's answer on screen", |harness| harness.shows("the second answer")).await;
    // The model was asked the same thing twice, and the second time it answered differently --
    // which is what a retry is for.
    let sent = said(&harness.provider);
    assert_eq!(sent.len(), 2, "the retry did not reach the model: {sent:?}");
    assert!(sent[0].contains("fix the flaky test"), "{sent:?}");
    assert!(sent[1].contains("fix the flaky test"), "the retry changed the question: {sent:?}");
    // What is on screen is the new branch. The rejected answer is not deleted; it is off the active
    // path, where /tree can still find it.
    harness.assert_shows("the second answer");
    // The transcript follows the active branch, so the answer that was rejected is off the screen
    // and the one the retry produced is on it. `sent` proves the model was asked twice; this proves
    // the person is looking at the second answer. What the record keeps is the session test's job.
    assert!(!harness.shows("the first answer"), "the rejected answer is still drawn:\n{}", harness.screen().join("\n"));
}
