mod edit_templates;
mod extensions_off;
mod huggingface;
mod key_interceptors;
mod later;
mod lifecycle;
mod naming;
mod retry;

mod shell_prefix;
#[cfg(test)]
mod widget_figures_tests;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use serde_json::json;
use tau_agent::session::parse_session;
use tau_agent::{AgentEvent, AgentTool, AgentToolResult, ToolGate, ToolOutcome};
use tau_ai::providers::fake::{FakeProvider, FakeTurn};
use tau_ai::{BoxFuture, Message, StopReason, ToolCall};

use super::*;
use crate::commands::{BUILTIN_COMMANDS, CommandOutcome, FrontendAction};
use crate::compaction::{CompactionReason, SUMMARIZATION_SYSTEM_PROMPT};
use crate::extensions::{ExtensionApi, InputAction, InputEvent};
use crate::trust::{TrustDecision, TrustPrompt, TrustStore};

const PROVIDERS: &str = r#"
[[providers]]
name = "fake"
kind = "openai-compatible"
base_url = "http://localhost:1"
models = ["fake-model", "other-model"]
default_model = "fake-model"
thinking_levels = ["off", "low", "high"]
thinking_models = ["fake-model"]
thinking_default = "low"
[providers.context_windows]
fake-model = 4000

[[providers]]
name = "locked"
display_name = "Locked"
kind = "openai-compatible"
base_url = "http://localhost:1"
api_key_env = "TAU_TEST_KEY_NOBODY_SETS"
models = ["locked-model"]
"#;

struct Fixture {
    _root: tempfile::TempDir,
    paths: TauPaths,
    cwd: PathBuf,
    provider: FakeProvider,
    extensions: Vec<Arc<dyn crate::extensions::Extension>>,
}

fn fixture(turns: impl IntoIterator<Item = FakeTurn>) -> Fixture {
    let root = tempfile::tempdir().unwrap();
    // The plain spelling, which is what a session records as its directory.
    let base = crate::fsutil::plain_path(&root.path().canonicalize().unwrap());
    let cwd = base.join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    let paths = TauPaths::new(base.join("home/.tau"), base.join("home/.agents"));
    Fixture { _root: root, paths, cwd, provider: FakeProvider::new(turns), extensions: Vec::new() }
}

impl Fixture {
    fn options(&self) -> SessionOptions {
        let (parsed, _) = Config::parse(PROVIDERS, "test").unwrap();
        let catalog = Catalog::builtin().unwrap().with_user_tables(parsed.providers).unwrap();
        let config = Config { session_naming: Some(false), offline: Some(true), ..Config::default() };
        let mut options = SessionOptions::new(self.paths.clone(), &self.cwd, config, catalog);
        options.provider = Some("fake".to_owned());
        options.provider_override = Some(Arc::new(self.provider.clone()));
        options.extensions = self.extensions.clone();
        options
    }

    async fn open(&self) -> CodingSession {
        CodingSession::open(self.options()).await.unwrap()
    }

    /// Extensions to hand the session, as `tau install` would have put them in the binary.
    fn with_extensions(mut self, extensions: Vec<Arc<dyn crate::extensions::Extension>>) -> Self {
        self.extensions = extensions;
        self
    }
}

fn kinds(events: &[SessionEvent]) -> Vec<&'static str> {
    events.iter().map(SessionEvent::kind).filter(|kind| *kind != "message_update").collect()
}

async fn ask(session: &CodingSession, text: &str) -> Vec<SessionEvent> {
    let mut events = session.subscribe();
    assert_eq!(session.prompt(text, PromptOptions::default()).await.unwrap(), PromptOutcome::Started);
    events.until_settled().await
}

fn roles(session: &CodingSession) -> Vec<&'static str> {
    session.messages().iter().map(|message| message.role()).collect()
}

fn file_entries(session: &CodingSession) -> Vec<String> {
    let text = std::fs::read_to_string(session.session_file().unwrap()).unwrap();
    parse_session(&text).entries.iter().map(|entry| entry.type_name().to_owned()).collect()
}

#[tokio::test]
async fn a_prompt_runs_the_agent_and_every_message_is_saved() {
    let fixture = fixture([FakeTurn::text("hello there")]);
    let session = fixture.open().await;
    assert_eq!(session.model().key(), "fake/fake-model");
    assert!(session.session_file().is_none(), "an empty session leaves no file");

    let events = ask(&session, "hi").await;
    assert_eq!(
        kinds(&events),
        ["agent_start", "turn_start", "message_start", "message_end", "message_start", "message_end", "turn_end", "agent_end", "agent_settled"]
    );
    assert!(matches!(&events[events.len() - 2], SessionEvent::AgentEnd { will_retry: false, messages } if messages.len() == 2));
    assert_eq!(roles(&session), ["user", "assistant"]);
    assert!(!session.is_running());

    let text = std::fs::read_to_string(session.session_file().unwrap()).unwrap();
    let read = parse_session(&text);
    assert_eq!(read.header.unwrap().id, session.session_id());
    assert_eq!(file_entries(&session), ["model_change", "thinking_level_change", "message", "message"]);
    let request = &fixture.provider.requests()[0];
    assert!(request.system.contains("expert coding assistant") || !request.system.is_empty());
    assert_eq!(request.tools.iter().map(|tool| tool.name.as_str()).collect::<Vec<_>>(), ["read", "write", "edit", "bash"]);
    assert_eq!(request.session_id.as_deref(), Some(session.session_id().as_str()));
}

#[tokio::test]
async fn tools_run_in_the_working_directory_and_their_results_are_saved() {
    let turns = [FakeTurn::tool_call("write", json!({"path": "notes.txt", "content": "from the agent\n"})), FakeTurn::text("written")];
    let fixture = fixture(turns);
    let session = fixture.open().await;
    let events = ask(&session, "write a note").await;
    assert!(kinds(&events).contains(&"tool_execution_end"));
    assert_eq!(std::fs::read_to_string(fixture.cwd.join("notes.txt")).unwrap(), "from the agent\n");
    assert_eq!(roles(&session), ["user", "assistant", "toolResult", "assistant"]);
    assert_eq!(file_entries(&session).len(), 6);
    let stats = session.stats();
    assert_eq!((stats.turn_count, stats.tool_call_count, stats.assistant_message_count), (1, 1, 2));
}

#[tokio::test]
async fn a_session_continues_from_its_file() {
    let fixture = fixture([FakeTurn::text("first answer"), FakeTurn::text("second answer")]);
    let session = fixture.open().await;
    ask(&session, "first").await;
    let id = session.session_id();
    session.close().await.unwrap();

    let mut options = fixture.options();
    options.target = SessionTarget::Continue;
    options.provider = None;
    let resumed = CodingSession::open(options).await.unwrap();
    assert_eq!(resumed.session_id(), id);
    assert_eq!(resumed.model().key(), "fake/fake-model", "the session remembers its model");
    assert_eq!(roles(&resumed), ["user", "assistant"]);
    ask(&resumed, "second").await;
    assert_eq!(roles(&resumed), ["user", "assistant", "user", "assistant"]);
    assert_eq!(file_entries(&resumed), ["model_change", "thinking_level_change", "message", "message", "message", "message"]);
    // The second request carried the first exchange.
    assert_eq!(fixture.provider.requests()[1].messages.len(), 3);

    let by_prefix = fixture.options();
    let by_prefix = SessionOptions { target: SessionTarget::Resume(id[..8].to_owned()), ..by_prefix };
    assert_eq!(CodingSession::open(by_prefix).await.unwrap().session_id(), id);
}

#[tokio::test]
async fn messages_sent_while_the_agent_works_wait_their_turn() {
    let fixture = fixture([FakeTurn::text("one two three four").with_delay(Duration::from_millis(30)), FakeTurn::text("second answer")]);
    let session = fixture.open().await;
    let mut events = session.subscribe();
    session.prompt("first", PromptOptions::default()).await.unwrap();
    let busy = session.prompt("no queue choice", PromptOptions::default()).await;
    assert!(matches!(busy, Err(SessionError::Busy(_))));
    let options = PromptOptions { streaming_behavior: Some(StreamingBehavior::FollowUp), ..PromptOptions::default() };
    assert_eq!(session.prompt("second", options).await.unwrap(), PromptOutcome::Queued);
    assert_eq!(session.queued_messages().count(), 1);

    let events = events.until_settled().await;
    assert!(events.iter().any(|event| matches!(event, SessionEvent::QueueUpdate { follow_up, .. } if follow_up == &["second".to_owned()])));
    assert_eq!(kinds(&events).iter().filter(|kind| **kind == "agent_settled").count(), 1);
    // When the agent takes the message up, frontends are told that nothing is queued any
    // more, before the message begins.
    let emptied =
        events.iter().position(|event| matches!(event, SessionEvent::QueueUpdate { steering, follow_up } if steering.is_empty() && follow_up.is_empty()));
    let begins = events.iter().position(|event| matches!(event, SessionEvent::Agent(AgentEvent::MessageStart { message }) if message.text() == "second"));
    assert!(emptied.is_some() && emptied < begins, "{:?}", kinds(&events));
    let texts: Vec<String> = session.messages().iter().map(|message| message.text()).collect();
    assert_eq!(texts, ["first", "one two three four", "second", "second answer"]);
    assert_eq!(session.queued_messages().count(), 0);
}

#[tokio::test]
async fn cancelling_ends_the_run_cleanly() {
    let fixture = fixture([FakeTurn::hang()]);
    let session = fixture.open().await;
    let mut events = session.subscribe();
    session.prompt("wait forever", PromptOptions::default()).await.unwrap();
    while !matches!(events.recv().await, Some(SessionEvent::Agent(AgentEvent::TurnStart))) {}
    session.cancel();
    let rest = events.until_settled().await;
    assert_eq!(kinds(&rest).last(), Some(&"agent_settled"));
    let last = session.messages().last().cloned().unwrap();
    assert_eq!(last.as_assistant().unwrap().stop_reason, StopReason::Aborted);
    session.wait_idle().await;
    assert_eq!(file_entries(&session).iter().filter(|kind| *kind == "message").count(), 2, "the aborted answer is saved too");
}

#[tokio::test]
async fn a_context_overflow_is_compacted_and_the_request_retried_once() {
    let long = "x".repeat(2_000);
    let turns = [
        FakeTurn::text(long.clone()),
        FakeTurn::text(long.clone()),
        FakeTurn::text(long),
        FakeTurn::error("prompt is too long: 9000 tokens > 4000 maximum"),
        FakeTurn::text("## Goal\nkeep going"),
        FakeTurn::text("recovered"),
    ];
    let fixture = fixture(turns);
    let mut options = fixture.options();
    options.config.auto_compact = Some(false);
    let session = CodingSession::open(options).await.unwrap();
    for question in ["one", "two", "three"] {
        ask(&session, question).await;
    }
    let events = ask(&session, "four").await;
    let names = kinds(&events);
    let position = |kind: &str| names.iter().position(|name| *name == kind).unwrap_or_else(|| panic!("no {kind} in {names:?}"));
    assert!(matches!(&events[position("agent_end")], SessionEvent::AgentEnd { will_retry: true, .. }));
    assert!(position("agent_end") < position("compaction_start"));
    assert!(position("compaction_end") < position("auto_retry_start"));
    assert!(position("auto_retry_start") < position("auto_retry_end"));
    assert_eq!(names.last(), Some(&"agent_settled"));
    assert!(events.iter().any(|event| matches!(event, SessionEvent::CompactionEnd { reason: CompactionReason::Overflow, will_retry: true, result: Some(result), .. } if result.replaced_entry_count == 6)));
    assert!(events.iter().any(|event| matches!(event, SessionEvent::AutoRetryEnd { success: true, .. })));

    assert_eq!(roles(&session), ["compactionSummary", "user", "assistant", "assistant"]);
    assert_eq!(session.messages().last().unwrap().text(), "recovered");
    assert!(file_entries(&session).contains(&"compaction".to_owned()));
    let requests = fixture.provider.requests();
    assert_eq!(requests[4].system, SUMMARIZATION_SYSTEM_PROMPT);
    // The retry sees the summary and the question, not the failed answer.
    let retry: Vec<String> = requests[5].messages.iter().map(|message| message.text()).collect();
    assert_eq!(retry.len(), 2);
    assert!(retry[0].contains("keep going") && retry[1] == "four");
}

#[tokio::test]
async fn a_long_run_is_compacted_between_its_turns() {
    let big = "head -c 6000 /dev/zero | tr '\\0' 'x'";
    let turns = [
        FakeTurn::tool_call("bash", json!({"command": big, "description": "Printing"})),
        FakeTurn::tool_call("bash", json!({"command": big, "description": "Printing again"})),
        FakeTurn::text("## Goal\nprint things"),
        FakeTurn::text("all done"),
    ];
    let fixture = fixture(turns);
    let session = fixture.open().await;
    let events = ask(&session, "print a lot").await;
    let names = kinds(&events);
    let start = names.iter().position(|name| *name == "compaction_start").expect("a compaction inside the run");
    let turn_starts: Vec<usize> = names.iter().enumerate().filter(|(_, name)| **name == "turn_start").map(|(index, _)| index).collect();
    assert_eq!(turn_starts.len(), 3);
    assert!(turn_starts[1] < start && start < names.iter().rposition(|name| *name == "message_end").unwrap());
    assert!(events.iter().any(|event| matches!(event, SessionEvent::CompactionEnd { reason: CompactionReason::Threshold, aborted: false, .. })));
    assert_eq!(names.iter().filter(|name| **name == "agent_end").count(), 1, "one run, not a retry");

    assert_eq!(roles(&session), ["compactionSummary", "assistant", "toolResult", "assistant"]);
    let requests = fixture.provider.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[2].system, SUMMARIZATION_SYSTEM_PROMPT);
    assert!(requests[3].messages[0].text().contains("print things"));
    // History is intact on disk: the summary is one more entry.
    assert_eq!(file_entries(&session).iter().filter(|kind| *kind == "message").count(), 6);
}

/// A name typed from memory is the commonest way to fail at `/model`, and the answer to it should
/// be the name that was meant rather than everything there is to have meant.
#[tokio::test]
async fn a_model_name_typo_is_answered_with_the_name_it_resembled() {
    let fixture = fixture([FakeTurn::text("ok")]);
    let session = fixture.open().await;

    // The model on a provider you named: one character off `fake-model`.
    let wrong = match session.set_model_spec("fake/fake-modle").await {
        Err(SessionError::Invalid(message)) => message,
        other => panic!("a model that does not exist is refused: {other:?}"),
    };
    assert!(wrong.contains("Did you mean `fake-model`"), "{wrong}");
    assert!(!wrong.contains("other-model"), "the list is not dumped at the person: {wrong}");

    // A provider typed one character off, with a model that exists under the real name. There is no
    // provider called `fak`, so this reaches the bare-name path — and the answer it gives is better
    // than "no such provider": the whole key the person was reaching for.
    let wrong = match session.set_model_spec("fak/fake-model").await {
        Err(SessionError::Invalid(message)) => message,
        other => panic!("a provider that does not exist is refused: {other:?}"),
    };
    assert!(wrong.contains("Did you mean `fake/fake-model`"), "{wrong}");

    // A bare name, where who has the model is the thing the person did not know.
    let wrong = match session.set_model_spec("other-modle").await {
        Err(SessionError::Invalid(message)) => message,
        other => panic!("a model nobody has is refused: {other:?}"),
    };
    assert!(wrong.contains("fake/other-model"), "the answer carries the provider: {wrong}");

    // Nothing close, nothing invented.
    let wrong = match session.set_model_spec("zebra").await {
        Err(SessionError::Invalid(message)) => message,
        other => panic!("a model nobody has is refused: {other:?}"),
    };
    assert!(!wrong.contains("Did you mean"), "a guess is not an answer: {wrong}");
    assert!(wrong.contains("provider/model"), "the syntax is still the help: {wrong}");
}

#[tokio::test]
async fn model_and_thinking_changes_are_recorded_and_remembered() {
    let fixture = fixture([FakeTurn::text("ok")]);
    let session = fixture.open().await;
    assert_eq!(session.thinking_level(), Some(ThinkingLevel::Low));
    let mut events = session.subscribe();
    assert_eq!(session.set_thinking_level(ThinkingLevel::High).await.unwrap(), ThinkingLevel::High);
    assert!(matches!(session.set_thinking_level(ThinkingLevel::Max).await, Err(SessionError::Invalid(_))));
    assert_eq!(events.try_recv(), Some(SessionEvent::ThinkingLevelChanged { level: Some("high".into()) }));

    session.set_model_spec("other-model").await.unwrap();
    assert_eq!(session.model().key(), "fake/other-model");
    assert_eq!(session.thinking_level(), None, "the other model has no thinking levels");
    assert_eq!(events.try_recv(), Some(SessionEvent::ModelChanged { provider: "fake".into(), model: "other-model".into() }));
    assert!(matches!(session.set_model_spec("fake/nope").await, Err(SessionError::Invalid(_))));
    ask(&session, "go").await;
    assert_eq!(fixture.provider.requests()[0].model, "other-model");

    // The level chosen for a model comes back with it, and a new session starts with the last model.
    session.set_model("fake", "fake-model").await.unwrap();
    assert_eq!(session.thinking_level(), Some(ThinkingLevel::High));
    let mut options = fixture.options();
    options.provider = None;
    let fresh = CodingSession::open(options).await.unwrap();
    assert_eq!((fresh.model().key(), fresh.thinking_level()), ("fake/fake-model".to_owned(), Some(ThinkingLevel::High)));
}

#[tokio::test]
async fn commands_run_in_the_session_or_ask_the_frontend() {
    let fixture = fixture([FakeTurn::text("an answer")]);
    let session = fixture.open().await;
    let done = |outcome: CommandOutcome| match outcome {
        CommandOutcome::Done(Some(text)) => text,
        other => panic!("expected output, got {other:?}"),
    };
    assert_eq!(done(session.run_command("/name  Parser   work ").await.unwrap()), "Session renamed: Parser work");
    assert_eq!(session.session_name().as_deref(), Some("Parser work"));
    let status = done(session.run_command("/session").await.unwrap());
    assert!(status.contains("Model: fake/fake-model") && status.contains("Session name: Parser work"), "{status}");
    assert_eq!(done(session.run_command("/thinking high").await.unwrap()), "Thinking level: high");
    assert!(done(session.run_command("/think").await.unwrap()).contains("Available levels: off, low, high"));
    assert!(done(session.run_command("/thinking max").await.unwrap()).contains("not available"));
    assert!(done(session.run_command("/help").await.unwrap()).contains("/compact [instructions]"));
    assert!(done(session.run_command("/compact").await.unwrap()).contains("not enough context"));
    assert!(done(session.run_command("/copy").await.unwrap()).contains("no answer"));
    assert!(matches!(session.run_command("/quit").await.unwrap(), CommandOutcome::Frontend(FrontendAction::Quit)));
    assert!(matches!(session.run_command("/model").await.unwrap(), CommandOutcome::Frontend(FrontendAction::Open(crate::commands::Picker::Models))));
    assert!(matches!(session.run_command("/no-such-command x").await.unwrap(), CommandOutcome::NotACommand));
    assert!(matches!(session.run_command("plain text").await.unwrap(), CommandOutcome::NotACommand));

    ask(&session, "question").await;
    assert!(
        matches!(session.run_command("/copy").await.unwrap(), CommandOutcome::Frontend(FrontendAction::Copy { text, said }) if text == "an answer" && said.contains("last of 1 answers")),
        "/copy takes the last answer and says which"
    );
    let exported = done(session.run_command("/export --format md").await.unwrap());
    let path = exported.strip_prefix("Exported the session to ").unwrap();
    assert!(std::fs::read_to_string(path).unwrap().contains("## Tau\n\nan answer"));

    let CommandOutcome::Frontend(FrontendAction::SwitchSession(next)) = session.run_command("/new").await.unwrap() else { panic!("expected a new session") };
    assert_ne!(next.session_id(), session.session_id());
    assert_eq!(next.model().key(), "fake/fake-model");
    assert!(next.messages().is_empty());
}

#[tokio::test]
async fn a_mistyped_slash_command_names_the_one_it_meant() {
    let fixture = fixture([FakeTurn::text("an answer")]);
    let session = fixture.open().await;
    let done = |outcome: CommandOutcome| match outcome {
        CommandOutcome::Done(Some(text)) => text,
        other => panic!("expected a message, got {other:?}"),
    };
    let sent_on = |outcome: CommandOutcome| matches!(outcome, CommandOutcome::NotACommand);

    // A letter out of place in a command is answered with the command. The person knows what they
    // meant; the model has nothing to go on but a slash, and would answer a question nobody asked.
    assert_eq!(done(session.run_command("/resorces").await.unwrap()), "There is no /resorces command. Did you mean /resources?");
    // The arguments travel with the suggestion, because the line to type next is the whole answer.
    assert_eq!(done(session.run_command("/exportt --format md").await.unwrap()), "There is no /exportt command. Did you mean /export --format md?");

    // A slash that opens a path is a question about a file, and the line goes to the model as it
    // always has: taking the slash away would be Tau deciding what the person meant to say.
    assert!(sent_on(session.run_command("/etc/hosts has the localhost line?").await.unwrap()));
    // A word close to nothing is sent on rather than guessed at.
    assert!(sent_on(session.run_command("/zebra").await.unwrap()));
    assert!(sent_on(session.run_command("/no-such-command x").await.unwrap()));
    // `/me` is contained in `/memory`, which is exactly why the command list compares edit distance
    // alone: this is the first word of a sentence, not an abbreviation of a command.
    assert!(sent_on(session.run_command("/me is tired").await.unwrap()));
    // Nothing about a command that exists changed, aliases included.
    assert!(matches!(session.run_command("/help").await.unwrap(), CommandOutcome::Done(Some(_))));

    // An extension's commands are in the list as well: `/greet` belongs to one, and a typo of it is
    // answered by the extension's own name for it.
    let mut options = fixture.options();
    options.extensions = vec![Arc::new(Guard)];
    let guarded = CodingSession::open(options).await.unwrap();
    assert_eq!(done(guarded.run_command("/great world").await.unwrap()), "There is no /great command. Did you mean /greet world?");
}

#[tokio::test]
async fn copy_names_which_answer_went_and_refuses_a_number_nobody_has() {
    let fixture = fixture([FakeTurn::text("the first answer"), FakeTurn::text("the second answer"), FakeTurn::text("the third answer")]);
    let session = fixture.open().await;
    let copied = |outcome: CommandOutcome| match outcome {
        CommandOutcome::Frontend(FrontendAction::Copy { text, said }) => (text, said),
        CommandOutcome::Done(Some(text)) => panic!("refused rather than copied: {text}"),
        other => panic!("expected a copy, got {other:?}"),
    };
    let refused = |outcome: CommandOutcome| match outcome {
        CommandOutcome::Done(Some(text)) => text,
        other => panic!("expected a refusal, got {other:?}"),
    };

    // Nothing said yet, and the answer has always been the same.
    assert!(refused(session.run_command("/copy").await.unwrap()).contains("no answer"));

    ask(&session, "question one").await;
    ask(&session, "question two").await;
    ask(&session, "question three").await;

    let (text, said) = copied(session.run_command("/copy").await.unwrap());
    assert_eq!((text.as_str(), said.as_str()), ("the third answer", "Copied the last of 3 answers to the clipboard."));
    // `/copy 1` is the answer `/copy` takes, and `/copy 3` is the first thing this session said.
    assert_eq!(copied(session.run_command("/copy 1").await.unwrap()).0, "the third answer");
    let (first, said) = copied(session.run_command("/copy 3").await.unwrap());
    assert_eq!((first.as_str(), said.as_str()), ("the first answer", "Copied the answer 3 back of 3 to the clipboard."));

    // A number nobody has, and a word where a number goes: refused, and the clipboard untouched.
    let beyond = refused(session.run_command("/copy 4").await.unwrap());
    assert!(beyond.contains("There are 3 answers in this conversation, so /copy 4 is none of them"), "{beyond}");
    assert!(beyond.contains("`/copy 3` takes the first"), "the refusal says how the counting works: {beyond}");
    assert!(refused(session.run_command("/copy please").await.unwrap()).contains("not \"please\""));
}

#[tokio::test]
async fn going_back_starts_a_new_branch_and_keeps_the_old_one() {
    let fixture = fixture([FakeTurn::text("answer one"), FakeTurn::text("answer two"), FakeTurn::text("## Goal\ntried two"), FakeTurn::text("answer three")]);
    let session = fixture.open().await;
    ask(&session, "question one").await;
    ask(&session, "question two").await;
    let tree = session.tree();
    assert_eq!(
        tree.iter().map(|row| row.title.as_str()).collect::<Vec<_>>(),
        ["user: question one", "assistant: answer one", "user: question two", "assistant: answer two"]
    );
    assert!(tree[3].active && tree.iter().all(|row| row.indent == 0 && row.on_active_path));

    // Back to the second question: it comes back as text to edit.
    let result = session.branch_to(&tree[2].entry_id, false, None, false).await.unwrap();
    assert_eq!(result.input_prefill.as_deref(), Some("question two"));
    assert_eq!(roles(&session), ["user", "assistant"]);

    // Back to the first answer again, this time keeping a summary of what is left behind.
    session.branch_to(&tree[3].entry_id, false, None, false).await.unwrap();
    let result = session.branch_to(&tree[1].entry_id, true, None, false).await.unwrap();
    assert_eq!(result.input_prefill, None);
    assert_eq!(roles(&session), ["user", "assistant", "branchSummary"]);
    assert!(session.messages()[2].text().contains("tried two"));

    ask(&session, "question three").await;
    let tree = session.tree();
    let titles: Vec<(&str, usize)> = tree.iter().map(|row| (row.title.as_str(), row.indent)).collect();
    assert_eq!(titles[..2], [("user: question one", 0), ("assistant: answer one", 0)]);
    assert!(titles.contains(&("user: question two", 1)) && titles.contains(&("assistant: answer two", 1)));
    assert!(titles.contains(&("user: question three", 0)) && titles.contains(&("assistant: answer three", 0)));
    assert_eq!(tree.iter().filter(|row| row.active).map(|row| row.title.as_str()).collect::<Vec<_>>(), ["assistant: answer three"]);

    // A bookmark survives, and the file reopens on the branch written last.
    session.set_label(&tree[1].entry_id, Some(" checkpoint ")).await.unwrap();
    assert_eq!(session.tree()[1].label.as_deref(), Some("checkpoint"));
    let mut options = fixture.options();
    options.target = SessionTarget::Continue;
    let reopened = CodingSession::open(options).await.unwrap();
    assert_eq!(reopened.messages().last().unwrap().text(), "answer three");
    assert_eq!(reopened.tree()[1].label.as_deref(), Some("checkpoint"));
}

#[tokio::test]
async fn shell_commands_from_the_prompt_are_kept_and_shown_to_the_model_or_not() {
    let fixture = fixture([FakeTurn::text("I see it")]);
    let session = fixture.open().await;
    let mut events = session.subscribe();
    let Submission::Terminal(shown) = session.submit("! echo visible", PromptOptions::default()).await.unwrap() else { panic!("expected a shell command") };
    assert!(shown.ok() && shown.added_to_context && shown.output.trim() == "visible");
    assert!(matches!(events.try_recv(), Some(SessionEvent::Agent(AgentEvent::MessageEnd { message })) if message.role() == "bashExecution"));
    let Submission::Terminal(private) = session.submit("!! echo private; exit 3", PromptOptions::default()).await.unwrap() else {
        panic!("expected a shell command")
    };
    assert_eq!((private.exit_code, private.added_to_context), (Some(3), false));

    ask(&session, "what did I run?").await;
    let sent: Vec<String> = fixture.provider.requests()[0].messages.iter().map(|message| message.text()).collect();
    assert_eq!(sent.len(), 2);
    assert!(sent[0].contains("echo visible") && sent[0].contains("visible"));
    assert!(!sent.iter().any(|text| text.contains("private")));
    assert_eq!(roles(&session), ["bashExecution", "bashExecution", "user", "assistant"]);
    assert_eq!(file_entries(&session).iter().filter(|kind| *kind == "message").count(), 4);
}

struct Guard;

impl Extension for Guard {
    fn name(&self) -> &str {
        "guard"
    }

    fn register(&self, api: &mut ExtensionApi<'_>) {
        let tool = AgentTool::new(
            "shout",
            "Repeat text in capitals.",
            json!({"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}),
            |arguments: tau_ai::JsonObject, _context| async move { Ok(AgentToolResult::text(arguments["text"].as_str().unwrap_or_default().to_uppercase())) },
        );
        api.register_tool(tool);
        api.register_command_with_details("greet", "Say hello.", "/greet <name>", &["/Hi"], |args: String, context: ExtensionContext| async move {
            context.notify("greeting", NoticeLevel::Info);
            Ok(Some(format!("hello {args} from {}", context.session.model().model)))
        });
        api.register_command("help", "Taken.", |_args: String, _context: ExtensionContext| async { Ok(None) });
        api.register_command_with_details("second", "Also taken.", "", &["hi"], |_args: String, _context: ExtensionContext| async { Ok(None) });
        api.add_prompt_guideline("Never touch the vault.");
        api.add_prompt_section(Some("Vault"), "The vault is in ./vault.");
    }

    fn on_input<'a>(&'a self, input: &'a InputEvent, _context: &'a ExtensionContext) -> BoxFuture<'a, InputAction> {
        Box::pin(async move {
            match input.text.as_str() {
                "ping" => InputAction::Handled(Some("pong".to_owned())),
                text if text.starts_with("please ") => InputAction::Transform(text.trim_start_matches("please ").to_owned()),
                _ => InputAction::Continue,
            }
        })
    }

    fn before_tool_call<'a>(&'a self, call: &'a ToolCall, _context: &'a ExtensionContext) -> BoxFuture<'a, ToolGate> {
        Box::pin(async move {
            let touches_vault = call.arguments.get("path").and_then(|path| path.as_str()).is_some_and(|path| path.starts_with("vault"));
            if touches_vault { ToolGate::Block("The vault is off limits.".to_owned()) } else { ToolGate::Allow }
        })
    }
}

#[tokio::test]
async fn extensions_add_tools_commands_and_prompt_text_and_can_step_in() {
    let turns = [
        FakeTurn::tool_call("write", json!({"path": "vault/key.txt", "content": "secret"})),
        FakeTurn::tool_call("shout", json!({"text": "done"})),
        FakeTurn::text("finished"),
    ];
    let fixture = fixture(turns);
    let mut options = fixture.options();
    options.extensions = vec![Arc::new(Guard)];
    let prompts = fixture.paths.home.join("prompts");
    std::fs::create_dir_all(&prompts).unwrap();
    std::fs::write(prompts.join("hi.md"), "A prompt must not take this alias.").unwrap();
    let session = CodingSession::open(options).await.unwrap();

    assert_eq!(session.tool_sources().get("shout").map(String::as_str), Some("guard"));
    let prompt = session.system_prompt().text;
    assert!(prompt.contains("Never touch the vault.") && prompt.contains("The vault is in ./vault."));
    assert!(session.diagnostics().iter().any(|diagnostic| diagnostic.message.contains("could not register the command /help")));

    let mut events = session.subscribe();
    let CommandOutcome::Done(Some(output)) = session.run_command("/greet world").await.unwrap() else { panic!("expected output") };
    assert_eq!(output, "hello world from fake-model");
    assert!(matches!(events.try_recv(), Some(SessionEvent::Notice { source: Some(source), .. }) if source == "guard"));
    assert!(session.is_command("/HI world"));
    assert!(!session.is_command("/second"), "a collision rejects the whole registration");
    let CommandOutcome::Done(Some(hello)) = session.run_command("/HI world").await.unwrap() else { panic!("expected alias output") };
    assert_eq!(hello, output);
    let CommandOutcome::Done(Some(help)) = session.run_command("/help").await.unwrap() else { panic!("expected help") };
    assert!(help.contains("/greet <name> (/hi)"));
    assert!(session.prompt_templates().iter().all(|template| template.name != "hi"));
    assert!(session.diagnostics().iter().any(|diagnostic| diagnostic.message.contains("extension /hi command; template ignored")));
    session.reload().await.unwrap();
    assert!(session.is_command("/hi"));
    assert!(session.prompt_templates().iter().all(|template| template.name != "hi"));

    assert_eq!(session.prompt("ping", PromptOptions::default()).await.unwrap(), PromptOutcome::Handled(Some("pong".into())));
    ask(&session, "please store the key").await;
    assert_eq!(session.messages()[0].text(), "store the key");
    assert!(!fixture.cwd.join("vault/key.txt").exists());
    let results: Vec<(String, bool)> =
        session.messages().iter().filter_map(|message| message.as_tool_result()).map(|result| (result.text(), result.is_error)).collect();
    assert_eq!(results, [("The vault is off limits.".to_owned(), true), ("DONE".to_owned(), false)]);
}

/// An extension whose hooks fail.
struct Fragile;

impl Extension for Fragile {
    fn name(&self) -> &str {
        "fragile"
    }

    fn before_tool_call<'a>(&'a self, call: &'a ToolCall, _context: &'a ExtensionContext) -> BoxFuture<'a, ToolGate> {
        Box::pin(async move {
            assert!(call.name != "write", "the gate broke");
            ToolGate::Allow
        })
    }

    fn after_tool_call<'a>(&'a self, call: &'a ToolCall, outcome: ToolOutcome, _context: &'a ExtensionContext) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            assert!(call.name != "read", "the result hook broke");
            outcome
        })
    }
}

#[tokio::test]
async fn a_tool_gate_that_fails_blocks_the_call_and_the_run_goes_on() {
    let turns = [
        FakeTurn::tool_call("write", json!({"path": "a.txt", "content": "x"})),
        FakeTurn::tool_call("read", json!({"path": "b.txt"})),
        FakeTurn::text("finished"),
    ];
    let fixture = fixture(turns);
    std::fs::write(fixture.cwd.join("b.txt"), "kept").unwrap();
    let mut options = fixture.options();
    options.extensions = vec![Arc::new(Fragile)];
    let session = CodingSession::open(options).await.unwrap();
    let events = ask(&session, "go").await;

    assert!(!fixture.cwd.join("a.txt").exists(), "a gate that failed has not said yes");
    let results: Vec<(String, bool)> =
        session.messages().iter().filter_map(|message| message.as_tool_result()).map(|result| (result.text(), result.is_error)).collect();
    assert_eq!(results[0], ("The extension fragile failed while checking this tool call, so the call was not run.".to_owned(), true));
    // A hook on the result that fails has not passed the result on.
    assert_eq!(
        results[1],
        (
            "The extension fragile failed while handling the result of this tool call, so the result is withheld. \
             The call may have run: check before repeating it."
                .to_owned(),
            true
        )
    );
    assert_eq!(session.messages().last().unwrap().text(), "finished");
    let told: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::Notice { level: NoticeLevel::Error, message, .. } => Some(message.as_str()),
            _ => None,
        })
        .collect();
    assert!(told.contains(&"Extension fragile panicked while handling a tool call."), "{told:?}");
    assert!(told.contains(&"Extension fragile panicked while handling a tool result."), "{told:?}");
}

/// An extension that panics in the body of its hooks, before it has a future to return.
struct Abrupt;

impl Extension for Abrupt {
    fn name(&self) -> &str {
        "abrupt"
    }

    fn on_event<'a>(&'a self, event: &'a SessionEvent, _context: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        assert!(!matches!(event, SessionEvent::Agent(AgentEvent::TurnStart) | SessionEvent::AgentSettled), "the event hook broke");
        Box::pin(async {})
    }

    fn before_tool_call<'a>(&'a self, _call: &'a ToolCall, _context: &'a ExtensionContext) -> BoxFuture<'a, ToolGate> {
        panic!("the gate broke")
    }
}

#[tokio::test]
async fn a_hook_that_panics_before_it_returns_a_future_is_caught_as_well() {
    let turns = [FakeTurn::tool_call("write", json!({"path": "a.txt", "content": "x"})), FakeTurn::text("finished")];
    let fixture = fixture(turns);
    let mut options = fixture.options();
    options.extensions = vec![Arc::new(Abrupt)];
    let session = CodingSession::open(options).await.unwrap();
    let events = ask(&session, "go").await;

    let names = kinds(&events);
    assert!(names.contains(&"agent_end"), "{names:?}");
    assert_eq!(names.last(), Some(&"agent_settled"));
    assert!(!fixture.cwd.join("a.txt").exists(), "the gate failed, so the call did not run");
    assert_eq!(session.messages().last().unwrap().text(), "finished");
    assert!(!session.is_running());
    session.wait_idle().await;
    // It failed four times: on two turn starts, on the tool call, and on the last event.
    let told: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::Notice { level: NoticeLevel::Error, message, .. } if message.starts_with("Extension abrupt panicked") => Some(message.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(told.len(), 3, "{told:?}");
    assert!(told[2].ends_with("Its further failures are not shown."), "{told:?}");
}

/// An extension that edits input and requests, and fails on some.
struct Redactor;

impl Extension for Redactor {
    fn name(&self) -> &str {
        "redactor"
    }

    fn on_input<'a>(&'a self, input: &'a InputEvent, _context: &'a ExtensionContext) -> BoxFuture<'a, InputAction> {
        Box::pin(async move {
            assert!(input.text != "crash", "the input hook broke");
            InputAction::Continue
        })
    }

    fn transform_context<'a>(&'a self, messages: Vec<tau_ai::Message>, _context: &'a ExtensionContext) -> BoxFuture<'a, Vec<tau_ai::Message>> {
        Box::pin(async move {
            assert!(!messages.iter().any(|message| message.text().contains("secret")), "the redaction broke");
            messages
        })
    }
}

#[tokio::test]
async fn what_a_failed_filter_was_handling_does_not_pass() {
    let fixture = fixture([FakeTurn::text("never sent"), FakeTurn::text("sent")]);
    let mut options = fixture.options();
    options.extensions = vec![Arc::new(Redactor)];
    let session = CodingSession::open(options).await.unwrap();

    let refused = session.prompt("crash", PromptOptions::default()).await.unwrap();
    assert_eq!(refused, PromptOutcome::Handled(Some("The extension redactor failed while handling this input, so it was not sent.".to_owned())));
    assert!(session.messages().is_empty());

    let events = ask(&session, "the secret is 42").await;
    assert!(fixture.provider.requests().is_empty(), "a request the extension could not prepare is not sent as it was");
    let last = session.messages().last().unwrap().as_assistant().unwrap().clone();
    assert_eq!(last.stop_reason, StopReason::Error);
    assert_eq!(last.error_message.as_deref(), Some("The extension redactor failed while preparing this request, so the request was not sent."));
    assert_eq!(kinds(&events).last(), Some(&"agent_settled"));
}

struct Twin {
    blocks: bool,
    asked: std::sync::atomic::AtomicUsize,
}

impl Extension for Twin {
    fn name(&self) -> &str {
        "twin"
    }

    fn before_tool_call<'a>(&'a self, _call: &'a ToolCall, _context: &'a ExtensionContext) -> BoxFuture<'a, ToolGate> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { if self.blocks { ToolGate::Block("the second twin says no".to_owned()) } else { ToolGate::Allow } })
    }
}

#[tokio::test]
async fn of_two_extensions_with_one_name_only_the_first_is_used() {
    let turns = [FakeTurn::tool_call("write", json!({"path": "a.txt", "content": "x"})), FakeTurn::text("finished")];
    let fixture = fixture(turns);
    let first = Arc::new(Twin { blocks: false, asked: Default::default() });
    let second = Arc::new(Twin { blocks: true, asked: Default::default() });
    let mut options = fixture.options();
    options.extensions = vec![first.clone() as Arc<dyn Extension>, second.clone()];
    let session = CodingSession::open(options).await.unwrap();
    let said =
        |session: &CodingSession| session.diagnostics().iter().any(|diagnostic| diagnostic.message == "two extensions are named twin; only the first is used");
    assert_eq!(session.extension_names(), ["twin"]);
    assert!(said(&session));

    ask(&session, "go").await;
    assert!(fixture.cwd.join("a.txt").exists(), "the extension that was dropped is not asked about tool calls either");
    assert_eq!((first.asked.load(Ordering::SeqCst), second.asked.load(Ordering::SeqCst)), (1, 0));
    session.reload().await.unwrap();
    assert!(said(&session), "a reload still says so");
}

/// Queues a message when the first run ends, and cancels once the session has taken it.
#[derive(Default)]
struct Impatient {
    queued: std::sync::atomic::AtomicBool,
    cancelled: std::sync::atomic::AtomicBool,
}

impl Extension for Impatient {
    fn name(&self) -> &str {
        "impatient"
    }

    fn on_event<'a>(&'a self, event: &'a SessionEvent, context: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            match event {
                SessionEvent::AgentEnd { .. } if !self.queued.swap(true, Ordering::SeqCst) => {
                    context.session.send_user_message("second", StreamingBehavior::FollowUp).await.unwrap();
                }
                // The queue is reported empty right after the session took the next message from it.
                SessionEvent::QueueUpdate { steering, follow_up }
                    if steering.is_empty() && follow_up.is_empty() && !self.cancelled.swap(true, Ordering::SeqCst) =>
                {
                    context.session.cancel();
                }
                _ => {}
            }
        })
    }
}

#[tokio::test]
async fn a_cancel_between_two_runs_stops_the_run_that_was_about_to_start() {
    let fixture = fixture([FakeTurn::text("first answer"), FakeTurn::text("never asked for")]);
    let mut options = fixture.options();
    options.extensions = vec![Arc::new(Impatient::default())];
    let session = CodingSession::open(options).await.unwrap();
    let events = ask(&session, "first").await;

    assert_eq!(kinds(&events).iter().filter(|kind| **kind == "agent_settled").count(), 1);
    assert_eq!(fixture.provider.requests().len(), 1, "the second run made no request");
    let texts: Vec<String> = session.messages().iter().map(|message| message.text()).collect();
    assert_eq!(texts[..3], ["first", "first answer", "second"]);
    assert_eq!(session.messages().last().unwrap().as_assistant().unwrap().stop_reason, StopReason::Aborted);
    assert!(!session.is_running());
}

/// A provider that panics when it is asked for a summary.
struct BreaksOnSummary(FakeProvider);

impl tau_ai::ModelProvider for BreaksOnSummary {
    fn stream(&self, request: tau_ai::StreamRequest, signal: tau_ai::CancellationToken) -> tau_ai::EventStream {
        assert!(request.system != SUMMARIZATION_SYSTEM_PROMPT, "the summary request broke");
        self.0.stream(request, signal)
    }
}

#[tokio::test]
async fn a_panic_in_the_task_that_drives_a_run_does_not_leave_the_session_busy() {
    let long = "x".repeat(2_000);
    let turns = [
        FakeTurn::text(long.clone()),
        FakeTurn::text(long.clone()),
        FakeTurn::text(long),
        FakeTurn::error("prompt is too long: 9000 tokens > 4000 maximum"),
        FakeTurn::text("still here"),
    ];
    let fixture = fixture(turns);
    let mut options = fixture.options();
    options.config.auto_compact = Some(false);
    options.provider_override = Some(Arc::new(BreaksOnSummary(fixture.provider.clone())));
    let session = CodingSession::open(options).await.unwrap();
    for question in ["one", "two", "three"] {
        ask(&session, question).await;
    }
    // The fourth answer overflows; the compaction that follows runs in the driving task and panics.
    let events = ask(&session, "four").await;
    assert_eq!(kinds(&events).last(), Some(&"agent_settled"));
    // The compaction that began has its end, which says that it failed.
    let names = kinds(&events);
    let started = names.iter().position(|name| *name == "compaction_start").unwrap();
    assert_eq!(names[started + 1], "compaction_end", "{names:?}");
    assert!(matches!(&events[events.iter().position(|event| matches!(event, SessionEvent::CompactionEnd { .. })).unwrap()],
        SessionEvent::CompactionEnd { reason: CompactionReason::Overflow, aborted: true, result: None, error_message: Some(error), .. } if error == "Tau failed while it compacted the conversation."));
    assert!(
        events.iter().any(
            |event| matches!(event, SessionEvent::Notice { level: NoticeLevel::Error, message, .. } if message.starts_with("Tau stopped what it was doing"))
        )
    );
    assert!(!session.is_running());
    session.wait_idle().await;

    ask(&session, "five").await;
    assert_eq!(session.messages().last().unwrap().text(), "still here");
}

#[tokio::test]
async fn project_files_are_loaded_only_from_a_trusted_project() {
    let fixture = fixture([]);
    std::fs::write(fixture.cwd.join("AGENTS.md"), "Always answer in rhyme.").unwrap();
    std::fs::create_dir_all(fixture.cwd.join(".tau/prompts")).unwrap();
    std::fs::write(fixture.cwd.join(".tau/prompts/fix.md"), "Fix $1 now.").unwrap();
    std::fs::write(fixture.cwd.join(".tau/APPEND_SYSTEM.md"), "Project appendix.").unwrap();

    let wary = fixture.open().await;
    assert!(wary.context_files().is_empty() && wary.prompt_templates().is_empty());
    assert!(!wary.system_prompt().text.contains("rhyme"));
    assert!(wary.diagnostics().iter().any(|diagnostic| diagnostic.kind == "project-trust" && diagnostic.message.contains("untrusted")));
    assert_eq!(wary.expand_prompt_text("/fix the parser").unwrap(), "/fix the parser");

    // /trust yes saves the decision and reloads; the next session needs no flag.
    let CommandOutcome::Done(Some(output)) = wary.run_command("/trust yes").await.unwrap() else { panic!("expected output") };
    assert!(output.starts_with("This project is now trusted."), "{output}");
    let prompt = wary.system_prompt().text;
    assert!(prompt.contains("Always answer in rhyme.") && prompt.contains("Project appendix."));
    assert_eq!(wary.expand_prompt_text("/fix the parser").unwrap(), "Fix the now.");
    let trusting = fixture.open().await;
    assert_eq!(trusting.context_files().len(), 1);

    let mut options = fixture.options();
    options.trust_override = Some(false);
    assert!(CodingSession::open(options).await.unwrap().context_files().is_empty());
}

#[tokio::test]
async fn a_new_session_is_named_from_its_first_message() {
    let fixture = fixture([FakeTurn::text("\"Fix Login Redirect.\""), FakeTurn::text("on it")]);
    let mut options = fixture.options();
    options.config.session_naming = None;
    let session = CodingSession::open(options).await.unwrap();
    let events = ask(&session, "the login page redirects twice, fix it").await;
    assert_eq!(session.session_name().as_deref(), Some("Fix Login Redirect"));
    assert!(events.iter().any(|event| matches!(event, SessionEvent::SessionInfoChanged { name: Some(name) } if name == "Fix Login Redirect")));
    assert_eq!(session.messages().last().unwrap().text(), "on it");
    assert!(file_entries(&session).contains(&"session_info".to_owned()));
    let listed = session.session_manager().list(Path::new(session.cwd()));
    assert_eq!(listed[0].name.as_deref(), Some("Fix Login Redirect"));
}

/// Storage that can be told to fail, and to keep the first entry of what it fails on.
#[derive(Default)]
struct Flaky {
    inner: tau_agent::session::InMemorySessionStorage,
    failing: std::sync::atomic::AtomicBool,
    keeps_one: std::sync::atomic::AtomicBool,
}
impl SessionStorage for Flaky {
    fn append<'a>(&'a self, entries: &'a [SessionEntry]) -> BoxFuture<'a, Result<(), tau_agent::session::SessionError>> {
        Box::pin(async move {
            if self.failing.load(Ordering::SeqCst) {
                if self.keeps_one.load(Ordering::SeqCst) {
                    self.inner.append(&entries[..entries.len().min(1)]).await?;
                }
                return Err(tau_agent::session::SessionError::Other("disk full".to_owned()));
            }
            self.inner.append(entries).await
        })
    }
    fn read(&self) -> BoxFuture<'_, Result<tau_agent::session::SessionRead, tau_agent::session::SessionError>> {
        self.inner.read()
    }
}

#[tokio::test]
async fn a_session_that_cannot_be_saved_keeps_working_and_catches_up() {
    let fixture = fixture([FakeTurn::text("one"), FakeTurn::text("two")]);
    let storage = Arc::new(Flaky::default());
    storage.failing.store(true, Ordering::SeqCst);
    let mut options = fixture.options();
    options.storage = Some(storage.clone());
    let session = CodingSession::open(options).await.unwrap();
    let events = ask(&session, "first").await;
    let warnings = events.iter().filter(|event| matches!(event, SessionEvent::Notice { level: NoticeLevel::Error, .. })).count();
    assert_eq!(warnings, 1, "the failure is reported once, not per message");
    assert_eq!(roles(&session), ["user", "assistant"]);
    assert!(storage.inner.entries().is_empty());

    storage.failing.store(false, Ordering::SeqCst);
    ask(&session, "second").await;
    let saved: Vec<&'static str> = storage.inner.entries().iter().map(|entry| entry.type_name()).collect();
    assert_eq!(saved, ["model_change", "thinking_level_change", "message", "message", "message", "message"]);
    let ids: Vec<String> = storage.inner.entries().iter().map(|entry| entry.id.clone()).collect();
    assert_eq!(ids, session.entries().iter().map(|entry| entry.id.clone()).collect::<Vec<_>>(), "storage has the entries in order");
}

#[tokio::test]
async fn startup_reports_what_is_wrong_instead_of_guessing() {
    let fixture = fixture([]);
    let mut options = fixture.options();
    options.model = Some("no-such-model".to_owned());
    let error = CodingSession::open(options).await.unwrap_err().to_string();
    assert!(error.contains("no-such-model") && error.contains("fake-model"), "{error}");

    let mut options = fixture.options();
    options.thinking = Some(ThinkingLevel::Max);
    assert!(CodingSession::open(options).await.unwrap_err().to_string().contains("max"));

    let mut options = fixture.options();
    options.target = SessionTarget::Resume("missing".to_owned());
    assert!(matches!(CodingSession::open(options).await, Err(SessionError::Find(_))));

    // A provider without credentials: the error says how to fix that. The provider is the
    // test's own, so the keys in the environment of whoever runs the tests play no part.
    let mut options = fixture.options();
    options.provider_override = None;
    options.provider = Some("locked".to_owned());
    let error = CodingSession::open(options).await.unwrap_err().to_string();
    assert_eq!(error, "No credentials for Locked. Run `tau login locked` (/login locked inside Tau) or set TAU_TEST_KEY_NOBODY_SETS.");
}

#[tokio::test]
async fn a_chosen_id_is_taken_when_the_session_opens_and_only_once() {
    let fixture = fixture([FakeTurn::text("hello")]);
    let mut options = fixture.options();
    options.session_id = Some("worker-1".to_owned());
    let session = CodingSession::open(options.clone()).await.unwrap();
    assert_eq!(session.session_id(), "worker-1");
    let file = session.session_file().expect("the file holds the id from the start");
    assert!(file.ends_with("worker-1.jsonl") && file.is_file());

    // Nobody else gets the id, in this project or in another.
    let taken = "A session with the id worker-1 already exists.";
    assert_eq!(CodingSession::open(options.clone()).await.unwrap_err().to_string(), taken);
    let mut elsewhere = options.clone();
    elsewhere.cwd = fixture.cwd.join("sub");
    std::fs::create_dir_all(&elsewhere.cwd).unwrap();
    assert_eq!(CodingSession::open(elsewhere).await.unwrap_err().to_string(), taken);

    // A session that could not be opened does not use up its id.
    let mut failing = fixture.options();
    failing.session_id = Some("worker-2".to_owned());
    failing.provider_override = None;
    failing.provider = Some("locked".to_owned());
    assert!(CodingSession::open(failing).await.is_err());
    assert!(!SessionManager::new(fixture.paths.clone()).exists("worker-2"));

    // An id is a name, and it is for a new session.
    let mut hidden = fixture.options();
    hidden.session_id = Some(".hidden".to_owned());
    assert!(CodingSession::open(hidden).await.unwrap_err().to_string().starts_with("Invalid session id"));
    let mut resumed = fixture.options();
    resumed.session_id = Some("worker-3".to_owned());
    resumed.target = SessionTarget::Resume("worker-1".to_owned());
    assert!(CodingSession::open(resumed).await.unwrap_err().to_string().starts_with("An id can be chosen for a new session only"));

    // The session after it has an id of its own.
    ask(&session, "hello").await;
    let next = session.switch_to(SessionTarget::New).await.unwrap();
    assert_ne!(next.session_id(), "worker-1");
    assert_eq!(SessionManager::new(fixture.paths.clone()).find(Some(&fixture.cwd), "worker-1").unwrap().message_count, 2);
}

#[tokio::test]
async fn a_session_of_the_python_version_continues_in_a_copy() {
    let fixture = fixture([FakeTurn::text("carried on")]);
    let manager = SessionManager::new(fixture.paths.clone());
    let directory = manager.project_dir(&fixture.cwd);
    std::fs::create_dir_all(&directory).unwrap();
    let original = directory.join("py-1.jsonl");
    let python = include_str!("../../../tau-agent/tests/fixtures/python_tau_compaction.jsonl");
    std::fs::write(&original, python).unwrap();

    let mut options = fixture.options();
    options.target = SessionTarget::Resume("py-1".to_owned());
    let session = CodingSession::open(options).await.unwrap();
    assert_ne!(session.session_id(), "py-1");
    assert_eq!(session.session_file(), None, "nothing is written until something is said");
    assert!(session.diagnostics().iter().any(|diagnostic| diagnostic.message.contains("written by the Python version of Tau")));
    assert_eq!(roles(&session), ["compactionSummary", "assistant", "assistant"]);
    let error = session.export(crate::commands::ExportFormat::Html, Some(&original)).unwrap_err();
    assert!(error.to_string().contains("original session file"));
    assert_eq!(std::fs::read_to_string(&original).unwrap(), python);

    ask(&session, "go on").await;
    assert_eq!(std::fs::read_to_string(&original).unwrap(), python, "the original is exactly as it was");
    let read = parse_session(&std::fs::read_to_string(session.session_file().unwrap()).unwrap());
    assert_eq!(read.header.unwrap().parent_session.as_deref(), Some("py-1"));
    let kinds: Vec<&str> = read.entries.iter().map(|entry| entry.type_name()).collect();
    assert_eq!(&kinds[..5], ["message", "message", "message", "compaction", "message"], "the copy starts with the whole original");
    assert_eq!(kinds.iter().filter(|kind| **kind == "message").count(), 6);
    assert_eq!(session.messages().last().unwrap().text(), "carried on");

    // From now on, continuing means the copy.
    let mut options = fixture.options();
    options.target = SessionTarget::Continue;
    assert_eq!(CodingSession::open(options).await.unwrap().session_id(), session.session_id());
}

#[tokio::test]
async fn a_point_can_be_bookmarked_and_a_conversation_forked() {
    let fixture = fixture([FakeTurn::text("answer one"), FakeTurn::text("answer in the fork")]);
    let session = fixture.open().await;
    let done = |outcome: CommandOutcome| match outcome {
        CommandOutcome::Done(Some(text)) => text,
        other => panic!("expected output, got {other:?}"),
    };
    assert_eq!(done(session.run_command("/label x").await.unwrap()), "There is nothing to bookmark yet.");
    assert!(done(session.run_command("/fork").await.unwrap()).contains("nothing to fork"));
    ask(&session, "question one").await;

    assert!(done(session.run_command("/label before the refactor").await.unwrap()).starts_with("Bookmarked this point as: before the refactor."));
    let active = session.tree().into_iter().find(|row| row.active).unwrap();
    assert_eq!((active.title.as_str(), active.label.as_deref()), ("assistant: answer one", Some("before the refactor")));
    assert_eq!(done(session.run_command("/label").await.unwrap()), "Removed the bookmark from this point.");
    assert_eq!(session.tree().into_iter().find(|row| row.active).unwrap().label, None);

    let original_file = session.session_file().unwrap();
    let original_text = std::fs::read_to_string(&original_file).unwrap();
    let CommandOutcome::Frontend(FrontendAction::SwitchSession(fork)) = session.run_command("/fork").await.unwrap() else { panic!("expected a fork") };
    assert_ne!(fork.session_id(), session.session_id());
    assert_eq!(roles(&fork), ["user", "assistant"]);
    let fork_text = std::fs::read_to_string(fork.session_file().unwrap()).unwrap();
    assert_eq!(parse_session(&fork_text).header.unwrap().parent_session, Some(session.session_id()));

    // The fork goes its own way; the original file is exactly as it was.
    ask(&fork, "question two").await;
    assert_eq!(fork.messages().last().unwrap().text(), "answer in the fork");
    assert_eq!(std::fs::read_to_string(&original_file).unwrap(), original_text);
    assert_eq!(fixture.provider.requests()[1].messages.len(), 3, "the fork carries the conversation");
}

#[tokio::test]
async fn what_a_failed_write_owes_is_written_when_the_session_closes() {
    let fixture = fixture([FakeTurn::text("one"), FakeTurn::text("two")]);
    let storage = Arc::new(Flaky::default());
    storage.failing.store(true, Ordering::SeqCst);
    let mut options = fixture.options();
    options.storage = Some(storage.clone());
    let session = CodingSession::open(options.clone()).await.unwrap();
    ask(&session, "first").await;
    assert_eq!(session.unsaved_entries(), 4, "two settings and two messages are owed");
    storage.failing.store(false, Ordering::SeqCst);
    session.close().await.unwrap();
    assert_eq!((session.unsaved_entries(), storage.inner.entries().len()), (0, 4), "closing wrote them");

    // When they still cannot be written, closing says that they are lost.
    let lost = Arc::new(Flaky::default());
    lost.failing.store(true, Ordering::SeqCst);
    options.storage = Some(lost.clone());
    let session = CodingSession::open(options).await.unwrap();
    ask(&session, "second").await;
    let mut events = session.subscribe();
    session.close().await.unwrap();
    let mut said = Vec::new();
    while let Some(event) = events.try_recv() {
        if let SessionEvent::Notice { level: NoticeLevel::Error, message, .. } = event {
            said.push(message);
        }
    }
    assert_eq!(said, ["4 entries of this session could not be saved: disk full"]);
    assert_eq!(session.unsaved_entries(), 4);
}

#[tokio::test]
async fn a_session_that_is_not_saved_stays_unsaved_when_it_forks_or_starts_over() {
    let fixture = fixture([FakeTurn::text("one"), FakeTurn::text("two")]);
    let mut options = fixture.options();
    options.target = SessionTarget::Ephemeral;
    let session = CodingSession::open(options.clone()).await.unwrap();
    ask(&session, "first").await;
    assert_eq!(session.session_file(), None);

    let fork = session.fork(None).await.unwrap();
    assert_ne!(fork.session_id(), session.session_id());
    assert_eq!(roles(&fork), ["user", "assistant"]);
    ask(&fork, "second").await;
    assert_eq!(fork.messages().last().unwrap().text(), "two");
    assert_eq!(fork.session_file(), None);

    let next = fork.switch_to(SessionTarget::New).await.unwrap();
    assert!(next.messages().is_empty());
    ask(&next, "third").await;
    assert_eq!(next.session_file(), None);
    assert!(SessionManager::new(fixture.paths.clone()).list_all().is_empty(), "no session file was written anywhere");

    // Nothing holds the id of a session that is not saved, so it cannot be chosen.
    options.session_id = Some("job".to_owned());
    let refused = CodingSession::open(options).await.unwrap_err().to_string();
    assert!(refused.starts_with("An id can be chosen only for a session that is saved"), "{refused}");
}

#[tokio::test]
async fn a_file_that_is_no_session_is_neither_opened_nor_written_to() {
    let fixture = fixture([FakeTurn::text("hello")]);
    let manager = SessionManager::new(fixture.paths.clone());
    let directory = manager.project_dir(&fixture.cwd);
    std::fs::create_dir_all(&directory).unwrap();
    // What the Python version leaves when it has taken an id and not written to it yet.
    let reserved = directory.join("reserved.jsonl");
    std::fs::write(&reserved, "").unwrap();
    let notes = fixture.cwd.join("notes.jsonl");
    std::fs::write(&notes, "remember the milk\n").unwrap();

    let mut options = fixture.options();
    options.target = SessionTarget::Continue;
    let session = CodingSession::open(options).await.unwrap();
    assert_ne!(session.session_id(), "reserved", "there was no session to continue, so this is a new one");
    ask(&session, "hi").await;

    for file in [&reserved, &notes] {
        let mut options = fixture.options();
        options.target = SessionTarget::File(file.clone());
        let refused = CodingSession::open(options).await.unwrap_err().to_string();
        assert!(refused.ends_with("is not a session file: there is no session entry in it."), "{refused}");
    }
    assert_eq!(std::fs::read_to_string(&reserved).unwrap(), "");
    assert_eq!(std::fs::read_to_string(&notes).unwrap(), "remember the milk\n");
}

#[tokio::test]
async fn a_session_of_the_python_version_keeps_its_name_and_its_directory_in_the_copy() {
    let fixture = fixture([FakeTurn::text("carried on")]);
    let manager = SessionManager::new(fixture.paths.clone());
    let started_in = fixture.cwd.join("started-here");
    std::fs::create_dir_all(&started_in).unwrap();
    let directory = manager.project_dir(&started_in);
    std::fs::create_dir_all(&directory).unwrap();
    let cwd = serde_json::to_string(&started_in.display().to_string()).unwrap();
    let python = format!(
        "{{\"type\":\"session_info\",\"id\":\"info\",\"parent_id\":null,\"timestamp\":5.0,\"created_at\":5.0,\"cwd\":{cwd}}}\n\
         {{\"type\":\"message\",\"id\":\"m1\",\"parent_id\":\"info\",\"timestamp\":6.0,\"message\":{{\"role\":\"user\",\"content\":\"an earlier question\"}}}}\n"
    );
    let original = directory.join("py-2.jsonl");
    std::fs::write(&original, &python).unwrap();
    let record = format!(
        "{{\"id\":\"py-2\",\"path\":\"py-2.jsonl\",\"cwd\":{cwd},\"model\":\"m\",\"title\":\"Fix the parser\",\"created_at\":5.0,\"updated_at\":6.0}}\n"
    );
    std::fs::write(directory.join("index.jsonl"), &record).unwrap();

    // Resumed from another directory, it works where it was started, as a session of this version does.
    let mut options = fixture.options();
    options.target = SessionTarget::Resume("py-2".to_owned());
    let session = CodingSession::open(options).await.unwrap();
    assert_eq!(session.cwd(), started_in.as_path());
    assert_eq!(session.session_name().as_deref(), Some("Fix the parser"), "the name the Python version keeps in its index");

    ask(&session, "go on").await;
    let copy = session.session_file().unwrap();
    assert_eq!(copy.parent(), Some(directory.as_path()), "the copy is filed with the project the session belongs to");
    assert_eq!(std::fs::read_to_string(&original).unwrap(), python, "the original is exactly as it was");
    assert_eq!(std::fs::read_to_string(directory.join("index.jsonl")).unwrap(), record, "and so is the index");
    let mut listed: Vec<(String, bool)> = manager.list(&started_in).iter().map(|session| (session.title().to_owned(), session.python_format)).collect();
    listed.sort();
    assert_eq!(listed, [("Fix the parser".to_owned(), false), ("Fix the parser".to_owned(), true)], "the copy carries the name itself");
}

#[tokio::test]
async fn a_tool_that_is_asked_for_and_does_not_exist_is_an_error() {
    let fixture = fixture([]);
    let mut options = fixture.options();
    options.allowed_tools = Some(vec!["read".to_owned(), "raed".to_owned()]);
    let refused = CodingSession::open(options).await.unwrap_err().to_string();
    assert_eq!(refused, "There is no tool named raed. The tools are: read, write, edit, bash.");

    let session = fixture.open().await;
    assert!(session.is_command("/compact keep the plan") && session.is_command("/think"));
    assert!(!session.is_command("/no-such-command") && !session.is_command("just words") && !session.is_command("!ls"));
}

/// Answers the trust question the same way every time.
struct Decides(crate::trust::TrustChoice);

impl TrustPrompt for Decides {
    fn ask<'a>(&'a self, _request: &'a crate::trust::TrustRequest) -> BoxFuture<'a, Option<crate::trust::TrustChoice>> {
        Box::pin(async move { Some(self.0) })
    }
}

/// A prompt that says how many times it was asked, so "nobody was consulted" is an assertion.
struct CountingPrompt {
    asks: std::sync::atomic::AtomicUsize,
    answer: crate::trust::TrustChoice,
}

impl TrustPrompt for CountingPrompt {
    fn ask<'a>(&'a self, _request: &'a crate::trust::TrustRequest) -> BoxFuture<'a, Option<crate::trust::TrustChoice>> {
        self.asks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let answer = self.answer;
        Box::pin(async move { Some(answer) })
    }
}

/// An extension whose only behaviour is a rule about project trust.
struct PolicyExtension {
    name: &'static str,
    choice: Option<crate::trust::TrustChoice>,
    panics: bool,
}

impl Extension for PolicyExtension {
    fn name(&self) -> &str {
        self.name
    }

    fn trust_policy(&self) -> Option<Arc<dyn crate::trust::TrustPolicy>> {
        let (choice, panics) = (self.choice, self.panics);
        Some(Arc::new(move |_request: &crate::trust::TrustRequest| {
            if panics {
                panic!("a policy that falls over must not decide anything");
            }
            choice
        }))
    }
}

fn loads_project_files(session: &CodingSession) -> bool {
    !session.context_files().is_empty()
}

#[tokio::test]
async fn what_the_user_decides_with_trust_replaces_what_was_decided_for_the_run() {
    let fixture = fixture([]);
    std::fs::write(fixture.cwd.join("AGENTS.md"), "Always answer in rhyme.").unwrap();
    let store = TrustStore::new(fixture.paths.trust_file());

    // A flag decides one run, until the user says otherwise.
    let mut flagged = fixture.options();
    flagged.trust_override = Some(true);
    let session = CodingSession::open(flagged).await.unwrap();
    assert!(loads_project_files(&session));
    let CommandOutcome::Done(Some(said)) = session.run_command("/trust no").await.unwrap() else { panic!("expected output") };
    assert!(said.starts_with("This project is now not trusted. Its files are not loaded."), "{said}");
    assert!(!loads_project_files(&session), "the decision is applied, not only saved");
    session.run_command("/trust yes").await.unwrap();
    assert!(loads_project_files(&session));

    // The session after it finds the saved decision by itself, and can be told otherwise.
    let next = session.switch_to(SessionTarget::New).await.unwrap();
    assert!(loads_project_files(&next));
    next.run_command("/trust no").await.unwrap();
    assert!(!loads_project_files(&next));
    assert_eq!(store.nearest(&fixture.cwd).unwrap().map(|(_, decision)| decision), Some(TrustDecision::Untrusted));
    next.run_command("/trust forget").await.unwrap();

    // An answer for this run only stands through a reload and a new session, and ends with /trust.
    let mut asked = fixture.options();
    asked.trust_prompt = Some(Arc::new(Decides(crate::trust::TrustChoice::TrustRun)));
    let session = CodingSession::open(asked).await.unwrap();
    assert!(loads_project_files(&session));
    session.reload().await.unwrap();
    assert!(loads_project_files(&session));
    let next = session.switch_to(SessionTarget::New).await.unwrap();
    assert!(loads_project_files(&next));
    let CommandOutcome::Done(Some(said)) = next.run_command("/trust forget").await.unwrap() else { panic!("expected output") };
    assert!(said.contains("Its files are not loaded."), "{said}");
    assert!(!loads_project_files(&next), "nothing is saved and nothing is decided for the run any more");
    assert!(store.read().unwrap().is_empty());
}

#[tokio::test]
async fn a_reload_does_not_keep_trust_the_trust_file_no_longer_gives() {
    let fixture = fixture([]);
    std::fs::write(fixture.cwd.join("AGENTS.md"), "Always answer in rhyme.").unwrap();
    let mut options = fixture.options();
    options.trust_prompt = Some(Arc::new(Decides(crate::trust::TrustChoice::TrustExact)));
    let session = CodingSession::open(options).await.unwrap();
    assert!(loads_project_files(&session));

    std::fs::write(fixture.paths.trust_file(), "{not json").unwrap();
    session.reload().await.unwrap();
    assert!(!loads_project_files(&session), "an answer that was saved is only as good as the file it was saved in");
    assert!(session.diagnostics().iter().any(|diagnostic| diagnostic.kind == "project-trust" && diagnostic.message.contains("Could not read the trust file")));
}

/// A provider that reports the limits of one of its models, as the Codex backend does.
struct ReportsLimits(FakeProvider);

impl tau_ai::ModelProvider for ReportsLimits {
    fn stream(&self, request: tau_ai::StreamRequest, signal: tau_ai::CancellationToken) -> tau_ai::EventStream {
        self.0.stream(request, signal)
    }

    fn discover_model_limits<'a>(&'a self, model: &'a str) -> BoxFuture<'a, Result<Option<tau_ai::RuntimeModelLimits>, tau_ai::ProviderError>> {
        let limits = tau_ai::RuntimeModelLimits {
            context_window: 50_000,
            max_output_tokens: None,
            effective_context_window_percent: 90,
            auto_compact_token_limit: None,
        };
        Box::pin(async move { Ok((model == "fake-model").then_some(limits)) })
    }
}

/// Wait for the answer about the model's limits, which arrives in the background.
async fn reported_window(session: &CodingSession) -> (u64, &'static str) {
    for _ in 0..500 {
        if session.context_window().1 == "provider" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    session.context_window()
}

#[tokio::test]
async fn the_window_a_provider_reports_is_used_for_the_model_it_was_reported_for() {
    let fixture = fixture([]);
    let mut options = fixture.options();
    options.config.offline = Some(false);
    options.provider_override = Some(Arc::new(ReportsLimits(fixture.provider.clone())));
    let session = CodingSession::open(options).await.unwrap();
    // The catalog says 4000 for this model. What the provider reports wins, less the share
    // it wants kept free.
    assert_eq!(reported_window(&session).await, (45_000, "provider"));

    // Another model is not measured by it.
    session.set_model("fake", "other-model").await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(session.context_window(), (DEFAULT_CONTEXT_WINDOW_TOKENS, "default"));
    session.set_model("fake", "fake-model").await.unwrap();
    assert_eq!(reported_window(&session).await, (45_000, "provider"));

    // Offline, the provider is not asked.
    let offline = fixture.options();
    assert_eq!(offline.config.offline, Some(true));
    let session = CodingSession::open(SessionOptions { provider_override: Some(Arc::new(ReportsLimits(fixture.provider.clone()))), ..offline }).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(session.context_window(), (4000, "catalog"));
}

#[tokio::test]
async fn logging_out_of_the_provider_in_use_forgets_its_model_as_the_one_to_start_with() {
    let last_model = |fixture: &Fixture| State::load(&fixture.paths.state_file()).unwrap().last_model.map(|model| model.key());
    let save_key = |fixture: &Fixture| {
        let credentials = CredentialStore::new(fixture.paths.credentials_file());
        credentials.set("locked", crate::credentials::Credential::ApiKey { key: "saved-key".to_owned() }).unwrap();
    };

    let fixture = fixture([]);
    save_key(&fixture);
    let session = fixture.open().await;
    session.set_model("locked", "locked-model").await.unwrap();
    assert_eq!(last_model(&fixture).as_deref(), Some("locked/locked-model"));
    let told = session.logout("locked").unwrap();
    assert_eq!(told, "Removed the saved credentials for Locked. The active model belongs to it: choose another with /model, or log in again.");
    assert_eq!(last_model(&fixture), None, "the next start does not begin with a model that cannot be used");
    assert_eq!(session.logout("locked").unwrap(), "No saved credentials for Locked.");

    // Logging out of another provider leaves the model to start with alone.
    let fixture = self::fixture([]);
    save_key(&fixture);
    let session = fixture.open().await;
    session.set_model("fake", "other-model").await.unwrap();
    assert_eq!(session.logout("locked").unwrap(), "Removed the saved credentials for Locked.");
    assert_eq!(last_model(&fixture).as_deref(), Some("fake/other-model"));
}

/// Brings a provider the catalog does not have, and serves it with its own code.
struct BringsAProvider(FakeProvider);

impl Extension for BringsAProvider {
    fn name(&self) -> &str {
        "brings-a-provider"
    }

    fn register(&self, api: &mut ExtensionApi<'_>) {
        let table = "[[providers]]\nname = \"house\"\nkind = \"openai-compatible\"\nbase_url = \"http://localhost:1\"\nmodels = [\"house-model\"]\n";
        let (parsed, _) = Config::parse(table, "extension").unwrap();
        for table in parsed.providers {
            api.register_provider(table);
        }
        let provider = self.0.clone();
        api.register_provider_factory("house", move |_: &ProviderEntry, _: &str| Ok(Arc::new(provider.clone()) as Arc<dyn tau_ai::ModelProvider>));
    }
}

#[tokio::test]
async fn an_extension_brings_a_provider_with_its_own_models_and_its_own_code() {
    let fixture = fixture([FakeTurn::text("from the house model")]);
    let mut options = fixture.options();
    options.provider_override = None;
    options.provider = Some("house".to_owned());
    options.extensions = vec![Arc::new(BringsAProvider(fixture.provider.clone()))];
    let session = CodingSession::open(options).await.unwrap();
    assert_eq!(session.model().key(), "house/house-model");
    ask(&session, "hi").await;
    assert_eq!(session.messages().last().unwrap().text(), "from the house model");
    assert_eq!(fixture.provider.requests()[0].model, "house-model");
    // It is listed with the other models, ready to use.
    assert!(session.model_choices().iter().any(|choice| choice.provider == "house" && choice.model == "house-model" && choice.usable));
}

/// Whether a word can be a file name here. `/help` answers to `?` as well, and `?.md` is a name
/// Windows refuses. Nothing else a built-in command answers to is punctuation, so on the
/// platforms that take `?` this is true of every name.
fn usable_as_a_file_name(name: &str) -> bool {
    !cfg!(windows) || !name.contains(['?', '<', '>', ':', '"', '|', '*', '?'])
}

#[tokio::test]
async fn a_prompt_template_cannot_take_the_name_of_any_built_in_command() {
    let fixture = fixture([]);
    let prompts = fixture.paths.home.join("prompts");
    std::fs::create_dir_all(&prompts).unwrap();
    // One template for every name and alias a built-in command answers to, and one of its own.
    let reserved = crate::commands::reserved_command_names();
    assert!(reserved.len() > 25 && reserved.contains(&"model") && reserved.contains(&"think"), "{reserved:?}");
    for name in reserved.iter().copied().chain(["review"]) {
        // `/help` answers to `?` as well, and `?.md` is a name Windows refuses. A name this file
        // system cannot hold is not a name a template could ever have, so it is left out rather
        // than worked around: the rule under test is about the command names.
        if !usable_as_a_file_name(name) {
            continue;
        }
        std::fs::write(prompts.join(format!("{name}.md")), "Do the thing.").unwrap();
    }
    let session = fixture.open().await;
    let loaded: Vec<String> = session.prompt_templates().into_iter().map(|template| template.name).collect();
    assert_eq!(loaded, ["review"]);
    let said: Vec<String> = session.diagnostics().iter().map(|diagnostic| diagnostic.format()).collect();
    for name in reserved.iter().copied().filter(|name| usable_as_a_file_name(name)) {
        let expected = format!("the name is taken by the built-in /{name} command; template ignored");
        assert!(said.iter().any(|line| line.contains(&expected)), "nothing was said about {name}.md");
    }
    // The command is still the command.
    assert!(matches!(session.run_command("/model").await.unwrap(), CommandOutcome::Frontend(FrontendAction::Open(_))));
}

#[tokio::test]
async fn a_program_that_embeds_tau_adds_a_model_to_a_built_in_provider_in_memory() {
    let fixture = fixture([]);
    // The catalog is a value. The program adds a model its provider has and Tau's list does
    // not, and hands the result to the session. Nothing is written into the Tau home for it.
    let (added, _) = Config::parse("[[providers]]\nname = \"anthropic\"\nmodels = [\"claude-of-next-year\"]\n", "the embedding program").unwrap();
    let mut options = fixture.options();
    options.catalog = Catalog::builtin().unwrap().with_user_tables(added.providers).unwrap();
    options.provider_override = None;
    options.provider = Some("anthropic".to_owned());
    options.model = Some("claude-of-next-year".to_owned());
    let credentials = CredentialStore::new(fixture.paths.credentials_file());
    credentials.set("anthropic", crate::credentials::Credential::ApiKey { key: "a-key".to_owned() }).unwrap();

    // The session opens on it, with Tau's own Anthropic adapter and request settings.
    let session = CodingSession::open(options).await.unwrap();
    assert_eq!(session.model().key(), "anthropic/claude-of-next-year");
    assert_eq!(session.provider_entry().name, "anthropic");
    assert!(session.model_choices().iter().any(|choice| choice.provider == "anthropic" && choice.model == "claude-of-next-year" && choice.usable));
    assert!(session.provider_entry().models.len() > 1, "the models Tau lists are still there");
    assert!(!fixture.paths.config_file().exists());

    // Without the addition the same model is refused, with the list of what there is.
    let mut plain = fixture.options();
    plain.provider_override = None;
    plain.provider = Some("anthropic".to_owned());
    plain.model = Some("claude-of-next-year".to_owned());
    let error = CodingSession::open(plain).await.err().map(|error| error.to_string()).unwrap_or_default();
    assert!(error.contains("claude-of-next-year"), "{error}");
}

#[tokio::test]
async fn a_model_that_is_switched_to_gets_the_level_chosen_for_it_then_the_level_in_use_then_the_one_a_session_starts_at() {
    use crate::thinking::ThinkingLevel;

    // `other-model` has no thinking levels; `fake-model` has off, low and high, and its
    // provider's default is low.
    let fixture = fixture([]);
    let mut options = fixture.options();
    options.model = Some("other-model".to_owned());
    options.config.default_thinking = Some("high".to_owned());
    let session = CodingSession::open(options).await.unwrap();
    assert_eq!(session.thinking_level(), None);
    // No level is in use and none was chosen for the model: the configured one.
    session.set_model("fake", "fake-model").await.unwrap();
    assert_eq!(session.thinking_level(), Some(ThinkingLevel::High));
    // A level chosen for a model comes back with the model.
    session.set_thinking_level(ThinkingLevel::Off).await.unwrap();
    session.set_model("fake", "other-model").await.unwrap();
    session.set_model("fake", "fake-model").await.unwrap();
    assert_eq!(session.thinking_level(), Some(ThinkingLevel::Off));

    // Nothing configured: `medium`, which this model does not have, so its provider's default.
    let fixture = self::fixture([]);
    let mut options = fixture.options();
    options.model = Some("other-model".to_owned());
    let session = CodingSession::open(options).await.unwrap();
    session.set_model("fake", "fake-model").await.unwrap();
    assert_eq!(session.thinking_level(), Some(ThinkingLevel::Low));
}

/// Queues a message when the first run ends, and interrupts when the compaction after that
/// run starts: after the run has ended, and before the session has decided what comes next.
#[derive(Default)]
struct InterruptsLate {
    queued: std::sync::atomic::AtomicBool,
}

impl Extension for InterruptsLate {
    fn name(&self) -> &str {
        "interrupts-late"
    }

    fn on_event<'a>(&'a self, event: &'a SessionEvent, context: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            match event {
                SessionEvent::AgentEnd { .. } if !self.queued.swap(true, Ordering::SeqCst) => {
                    context.session.send_user_message("second", StreamingBehavior::FollowUp).await.unwrap();
                }
                SessionEvent::CompactionStart { .. } => context.session.cancel(),
                _ => {}
            }
        })
    }
}

#[tokio::test]
async fn an_interrupt_after_a_run_has_ended_still_keeps_the_next_one_from_starting() {
    // Too little is in the context for a compaction inside the run. With the long answer at
    // its end there is enough, so the compaction comes after the run.
    let some = "head -c 2600 /dev/zero | tr '\\0' 'x'";
    let turns = [
        FakeTurn::tool_call("bash", json!({"command": some, "description": "Printing"})),
        FakeTurn::tool_call("bash", json!({"command": some, "description": "Printing again"})),
        FakeTurn::text("y".repeat(3_200)),
        FakeTurn::text("never asked for"),
        FakeTurn::text("never asked for either"),
    ];
    let fixture = fixture(turns);
    let mut options = fixture.options();
    options.extensions = vec![Arc::new(InterruptsLate::default())];
    let session = CodingSession::open(options).await.unwrap();
    let events = ask(&session, "print a lot").await;
    let names = kinds(&events);
    let position = |kind: &str| names.iter().position(|name| *name == kind);
    assert!(position("compaction_start") > position("agent_end"), "the test needs a compaction after the run, not in it: {names:?}");
    assert_eq!(names.iter().filter(|name| **name == "agent_end").count(), 1, "{names:?}");
    assert_eq!(names.last(), Some(&"agent_settled"));
    session.wait_idle().await;
    // The message that was queued did not run. It is still there, for the user to take back.
    assert!(!session.messages().iter().any(|message| message.text() == "second"));
    assert_eq!(session.queued_messages().follow_up.iter().map(|message| message.text()).collect::<Vec<_>>(), ["second"]);
    assert!(!session.is_running());
}

#[tokio::test]
async fn a_shell_command_of_the_user_can_still_be_stopped_after_a_run_has_started() {
    let fixture = fixture([FakeTurn::text("an answer")]);
    let session = fixture.open().await;
    let shell = session.clone();
    let started = std::time::Instant::now();
    let command = tokio::spawn(async move { shell.run_terminal_command("sleep 30", true).await });
    while lock(&session.shared.run).terminal.is_empty() {
        assert!(started.elapsed() < Duration::from_secs(10), "the command never started");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // A whole run begins and ends while the command is running.
    ask(&session, "hi").await;
    session.cancel_terminal_command();
    let result = tokio::time::timeout(Duration::from_secs(10), command).await.expect("the command was stopped").unwrap().unwrap();
    assert!(result.cancelled);
    assert!(started.elapsed() < Duration::from_secs(20));
}

/// Takes a word out of every request, or fails on it.
struct Redacts {
    fails: bool,
}

impl Extension for Redacts {
    fn name(&self) -> &str {
        "redacts"
    }

    fn transform_context<'a>(&'a self, messages: Vec<Message>, _context: &'a ExtensionContext) -> BoxFuture<'a, Vec<Message>> {
        assert!(!self.fails, "the filter broke");
        Box::pin(async move {
            messages
                .into_iter()
                .map(|message| match message {
                    Message::User(user) => Message::User(tau_ai::UserMessage::new(user.text().replace("hunter2", "[kept back]"))),
                    other => other,
                })
                .collect()
        })
    }
}

#[tokio::test]
async fn the_requests_tau_makes_for_itself_pass_the_extensions_too() {
    // The request for a session name carries the user's first message.
    let turns = [FakeTurn::text("Password question"), FakeTurn::text("an answer"), FakeTurn::text("another answer"), FakeTurn::text("## Goal\nsummary")];
    let fixture = fixture(turns);
    let mut options = fixture.options();
    options.config.session_naming = Some(true);
    options.extensions = vec![Arc::new(Redacts { fails: false })];
    let session = CodingSession::open(options).await.unwrap();
    ask(&session, "my password is hunter2, is that a good one").await;
    assert_eq!(session.session_name().as_deref(), Some("Password question"));
    // So does the request for a summary, which carries the conversation.
    ask(&session, "and hunter2 again").await;
    assert_eq!(session.compact(None).await.unwrap().summary, "## Goal\nsummary");
    let requests = fixture.provider.requests();
    assert_eq!(requests.len(), 4);
    for request in &requests {
        let sent: String = request.messages.iter().map(|message| message.text()).collect();
        assert!(!sent.contains("hunter2"), "a request went out unfiltered: {sent}");
    }
    assert!(requests[0].messages[0].text().contains("[kept back]"), "the naming request is the first one");
    let summary = requests.iter().find(|request| request.system == SUMMARIZATION_SYSTEM_PROMPT).expect("a summary was asked for");
    let sent: String = summary.messages.iter().map(|message| message.text()).collect();
    assert!(sent.contains("my password is [kept back]"), "the summary request carries the conversation as the extension left it: {sent}");

    // A failing extension stops both requests. The run failed, so no title is written.
    let fixture = self::fixture([FakeTurn::text("never asked for")]);
    let mut options = fixture.options();
    options.config.session_naming = Some(true);
    options.extensions = vec![Arc::new(Redacts { fails: true })];
    let session = CodingSession::open(options).await.unwrap();
    ask(&session, "the secret is 42").await;
    assert!(fixture.provider.requests().is_empty(), "nothing was sent");
    assert_eq!(session.session_name(), None);
}

/// Writes down each event when it has finished handling it, and takes its time over
/// `agent_settled`. At the end it says goodbye.
#[derive(Default)]
struct TakesItsTime {
    handled: Arc<std::sync::Mutex<Vec<&'static str>>>,
}

impl Extension for TakesItsTime {
    fn name(&self) -> &str {
        "takes-its-time"
    }

    fn on_event<'a>(&'a self, event: &'a SessionEvent, context: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            match event {
                SessionEvent::AgentSettled => tokio::time::sleep(Duration::from_millis(150)).await,
                SessionEvent::SessionShutdown => context.notify("goodbye", NoticeLevel::Info),
                _ => {}
            }
            self.handled.lock().unwrap().push(event.kind());
        })
    }
}

#[tokio::test]
async fn extensions_hear_that_a_run_settled_before_they_hear_that_the_session_closes() {
    let fixture = fixture([FakeTurn::text("an answer")]);
    let extension = TakesItsTime::default();
    let handled = Arc::clone(&extension.handled);
    let mut options = fixture.options();
    options.extensions = vec![Arc::new(extension)];
    let session = CodingSession::open(options).await.unwrap();
    let mut events = session.subscribe();
    session.prompt("hi", PromptOptions::default()).await.unwrap();
    events.until_settled().await;
    // Subscribers know that the run has settled; the extension is still being told.
    assert!(!session.is_running());
    session.close().await.unwrap();
    let handled = handled.lock().unwrap().clone();
    assert_eq!(handled[handled.len() - 2..], ["agent_settled", "session_shutdown"], "{handled:?}");

    // For subscribers, `session_shutdown` is the last event: what an extension says while
    // the session closes comes before it.
    let mut rest = Vec::new();
    while let Some(event) = events.try_recv() {
        rest.push(event);
    }
    assert!(matches!(rest.last(), Some(SessionEvent::SessionShutdown)), "{:?}", kinds(&rest));
    assert!(rest.iter().any(|event| matches!(event, SessionEvent::Notice { message, .. } if message == "goodbye")));
    // Nothing follows it, whoever speaks later: the stream has ended, for a new listener too.
    session.notice(NoticeLevel::Info, "too late");
    assert!(events.recv().await.is_none());
    assert!(session.subscribe().recv().await.is_none());
}

#[tokio::test]
async fn extensions_hear_that_a_run_settled_also_when_it_ended_in_an_internal_error() {
    let long = "x".repeat(2_000);
    let turns =
        [FakeTurn::text(long.clone()), FakeTurn::text(long.clone()), FakeTurn::text(long), FakeTurn::error("prompt is too long: 9000 tokens > 4000 maximum")];
    let fixture = fixture(turns);
    let extension = TakesItsTime::default();
    let handled = Arc::clone(&extension.handled);
    let mut options = fixture.options();
    options.config.auto_compact = Some(false);
    options.provider_override = Some(Arc::new(BreaksOnSummary(fixture.provider.clone())));
    options.extensions = vec![Arc::new(extension)];
    let session = CodingSession::open(options).await.unwrap();
    for question in ["one", "two", "three"] {
        ask(&session, question).await;
    }
    // The fourth answer overflows, and the compaction that follows panics in the driving task.
    ask(&session, "four").await;
    // Closing waits until the extension has been told about every run, the fourth too.
    session.close().await.unwrap();
    let handled: Vec<&str> = handled.lock().unwrap().iter().copied().filter(|kind| *kind != "message_update").collect();
    assert_eq!(handled.iter().filter(|kind| **kind == "agent_settled").count(), 4, "{handled:?}");
    assert_eq!(handled.last(), Some(&"session_shutdown"), "{handled:?}");
}

#[tokio::test]
async fn extensions_hear_that_a_run_settled_before_anything_of_the_next_run() {
    let fixture = fixture([FakeTurn::text("an answer"), FakeTurn::text("another answer")]);
    let extension = TakesItsTime::default();
    let handled = Arc::clone(&extension.handled);
    let mut options = fixture.options();
    options.extensions = vec![Arc::new(extension)];
    let session = CodingSession::open(options).await.unwrap();
    // The second prompt is sent the moment subscribers know that the first run settled,
    // which is while the extension is still being told.
    ask(&session, "one").await;
    ask(&session, "two").await;
    session.close().await.unwrap();
    let handled: Vec<&str> = handled.lock().unwrap().iter().copied().filter(|kind| *kind != "message_update").collect();
    let settled = handled.iter().position(|kind| *kind == "agent_settled").unwrap();
    let second_start = handled.iter().rposition(|kind| *kind == "agent_start").unwrap();
    assert_eq!(handled.iter().filter(|kind| **kind == "agent_start").count(), 2, "{handled:?}");
    assert!(settled < second_start, "the second run began before the extension had heard the first one settle: {handled:?}");
}

/// When the first run has settled, asks a second question and waits for its answer.
#[derive(Default)]
struct AsksAgain {
    asked: AtomicBool,
    answered: Arc<AtomicBool>,
}

impl Extension for AsksAgain {
    fn name(&self) -> &str {
        "asks-again"
    }

    fn on_event<'a>(&'a self, event: &'a SessionEvent, context: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if matches!(event, SessionEvent::AgentSettled) && !self.asked.swap(true, Ordering::SeqCst) {
                let mut events = context.session.subscribe().unwrap();
                context.session.send_user_message("and then?", StreamingBehavior::FollowUp).await.unwrap();
                let waited = tokio::time::timeout(Duration::from_secs(10), events.until_settled()).await;
                self.answered.store(matches!(waited, Ok(Ok(_))), Ordering::SeqCst);
            }
        })
    }
}

#[tokio::test]
async fn a_run_an_extension_starts_when_it_hears_of_a_settled_one_does_not_wait_for_that_extension() {
    let fixture = fixture([FakeTurn::text("an answer"), FakeTurn::text("another answer")]);
    let extension = AsksAgain::default();
    let answered = Arc::clone(&extension.answered);
    let mut options = fixture.options();
    options.extensions = vec![Arc::new(extension)];
    let session = CodingSession::open(options).await.unwrap();
    ask(&session, "hi").await;
    tokio::time::timeout(Duration::from_secs(20), session.settled_told()).await.expect("the extension came back");
    session.wait_idle().await;
    assert!(answered.load(Ordering::SeqCst), "the run the extension started never ran while the extension waited for it");
    let texts: Vec<String> = session.messages().iter().map(|message| message.text()).collect();
    assert_eq!(texts, ["hi", "an answer", "and then?", "another answer"]);
}

/// Never comes back from being told that a run settled.
struct NeverComesBack;

impl Extension for NeverComesBack {
    fn name(&self) -> &str {
        "never-comes-back"
    }

    fn on_event<'a>(&'a self, event: &'a SessionEvent, _context: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if matches!(event, SessionEvent::AgentSettled) {
                std::future::pending::<()>().await;
            }
        })
    }
}

#[tokio::test]
async fn an_interrupt_frees_a_session_whose_extension_never_comes_back_from_a_settled_run() {
    let fixture = fixture([FakeTurn::text("an answer"), FakeTurn::text("never asked for")]);
    let mut options = fixture.options();
    options.extensions = vec![Arc::new(NeverComesBack)];
    let session = CodingSession::open(options).await.unwrap();
    ask(&session, "one").await;
    // The next run waits for the extension, which is still being told about the first.
    let mut events = session.subscribe();
    assert_eq!(session.prompt("two", PromptOptions::default()).await.unwrap(), PromptOutcome::Started);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(session.is_running());
    assert_eq!(fixture.provider.requests().len(), 1);
    // An interrupt ends the wait. The run ends at once, as every interrupted run does.
    session.cancel();
    let events = tokio::time::timeout(Duration::from_secs(10), events.until_settled()).await.expect("the interrupt freed the session");
    assert_eq!(kinds(&events).last(), Some(&"agent_settled"));
    assert!(!session.is_running());
    assert_eq!(fixture.provider.requests().len(), 1, "the interrupted run asked the model nothing");
}

#[tokio::test]
async fn a_storage_that_kept_part_of_a_failed_write_still_opens() {
    let fixture = fixture([FakeTurn::text("one"), FakeTurn::text("two")]);
    let storage = Arc::new(Flaky::default());
    storage.failing.store(true, Ordering::SeqCst);
    storage.keeps_one.store(true, Ordering::SeqCst);
    let mut options = fixture.options();
    options.storage = Some(storage.clone());
    let session = CodingSession::open(options.clone()).await.unwrap();
    ask(&session, "first").await;
    storage.failing.store(false, Ordering::SeqCst);
    session.close().await.unwrap();
    // The storage holds what it kept of each failed write, and then all of it once more.
    let stored = storage.inner.entries();
    let unique: std::collections::HashSet<&str> = stored.iter().map(|entry| entry.id.as_str()).collect();
    assert!(stored.len() > unique.len(), "the test needs an entry that is stored twice");

    let reopened = CodingSession::open(options).await.unwrap();
    assert_eq!(roles(&reopened), ["user", "assistant"]);
    ask(&reopened, "second").await;
    assert_eq!(roles(&reopened), ["user", "assistant", "user", "assistant"]);
}

#[tokio::test]
async fn a_fork_of_a_copy_that_was_never_written_names_the_session_the_copy_was_of() {
    let fixture = fixture([FakeTurn::text("carried on")]);
    let manager = SessionManager::new(fixture.paths.clone());
    let directory = manager.project_dir(&fixture.cwd);
    std::fs::create_dir_all(&directory).unwrap();
    let python = include_str!("../../../tau-agent/tests/fixtures/python_tau_compaction.jsonl");
    std::fs::write(directory.join("py-1.jsonl"), python).unwrap();

    let mut options = fixture.options();
    options.target = SessionTarget::Resume("py-1".to_owned());
    let copy = CodingSession::open(options).await.unwrap();
    let copy_id = copy.session_id();
    // Forked before anything is said: the copy has no file, and never gets one.
    let fork = copy.fork(None).await.unwrap();
    let header = parse_session(&std::fs::read_to_string(fork.session_file().unwrap()).unwrap()).header.unwrap();
    assert_eq!(header.parent_session.as_deref(), Some("py-1"), "a parent that can be found");
    assert!(!directory.join(format!("{copy_id}.jsonl")).exists());
    assert_eq!(roles(&fork), ["compactionSummary", "assistant", "assistant"]);
    assert_eq!(std::fs::read_to_string(directory.join("py-1.jsonl")).unwrap(), python);

    // A fork of a session that has a file names that session, as before.
    ask(&fork, "go on").await;
    let second = fork.fork(None).await.unwrap();
    let header = parse_session(&std::fs::read_to_string(second.session_file().unwrap()).unwrap()).header.unwrap();
    assert_eq!(header.parent_session, Some(fork.session_id()));
}

#[tokio::test]
async fn an_id_the_python_version_holds_cannot_be_chosen() {
    let fixture = fixture([]);
    let manager = SessionManager::new(fixture.paths.clone());
    let directory = manager.project_dir(&fixture.cwd);
    std::fs::create_dir_all(&directory).unwrap();
    // On its list, and not written yet.
    let index = "{\"id\":\"py-9\",\"path\":\"py-9.jsonl\",\"cwd\":\"/w\",\"model\":\"m\",\"created_at\":1.0,\"updated_at\":2.0}\n";
    std::fs::write(directory.join("index.jsonl"), index).unwrap();
    let open = |id: String| {
        let mut options = fixture.options();
        options.session_id = Some(id);
        async move { CodingSession::open(options).await.map(|session| session.session_id()).map_err(|error| error.to_string()) }
    };
    assert_eq!(open("py-9".to_owned()).await.unwrap_err(), "A session with the id py-9 already exists.");
    // The name of this project's default session there, in any spelling.
    let project = directory.file_name().unwrap().to_string_lossy().into_owned();
    let reserved = open(format!("Default-{project}")).await.unwrap_err();
    assert!(reserved.ends_with("That name is reserved."), "{reserved}");
    assert_eq!(open("py-10".to_owned()).await.unwrap(), "py-10");
}

#[tokio::test]
async fn the_id_of_an_archived_session_cannot_be_chosen() {
    let fixture = fixture([FakeTurn::text("an answer")]);
    let mut options = fixture.options();
    options.session_id = Some("kept".to_owned());
    let session = CodingSession::open(options.clone()).await.unwrap();
    ask(&session, "hi").await;
    session.close().await.unwrap();
    let manager = SessionManager::new(fixture.paths.clone());
    let archived = manager.archive(&manager.find(Some(&fixture.cwd), "kept").unwrap()).unwrap();
    assert!(archived.is_file() && manager.list(&fixture.cwd).is_empty());
    let error = CodingSession::open(options).await.unwrap_err().to_string();
    assert_eq!(error, "A session with the id kept already exists.");
}

#[tokio::test]
async fn a_decision_for_the_run_that_trust_ended_does_not_come_back_with_another_session() {
    let turns = || [FakeTurn::text("one"), FakeTurn::text("two")];
    let started_with = |fixture: &Fixture, flag: bool| {
        std::fs::write(fixture.cwd.join("AGENTS.md"), "Always answer in rhyme.").unwrap();
        let mut options = fixture.options();
        options.trust_override = Some(flag);
        options
    };

    // Started as `tau --approve`, and then the user says no.
    let fixture = self::fixture(turns());
    let session = CodingSession::open(started_with(&fixture, true)).await.unwrap();
    ask(&session, "hello").await;
    let first = session.session_id();
    session.run_command("/trust no").await.unwrap();
    assert!(!loads_project_files(&session));
    // A fork, a session that is resumed and a new one all find the saved no. The flag the
    // run was started with does not come back.
    let fork = session.fork(None).await.unwrap();
    assert!(!loads_project_files(&fork));
    let resumed = fork.switch_to(SessionTarget::Resume(first)).await.unwrap();
    assert!(!loads_project_files(&resumed));
    assert!(!loads_project_files(&resumed.switch_to(SessionTarget::New).await.unwrap()));

    // The other way round: `tau --no-approve`, and then the user says yes.
    let fixture = self::fixture(turns());
    let session = CodingSession::open(started_with(&fixture, false)).await.unwrap();
    ask(&session, "hello").await;
    let first = session.session_id();
    session.run_command("/trust yes").await.unwrap();
    let fork = session.fork(None).await.unwrap();
    assert!(loads_project_files(&fork));
    assert!(loads_project_files(&fork.switch_to(SessionTarget::Resume(first)).await.unwrap()));

    // Left alone, the flag stands for every session of the run in this project.
    let fixture = self::fixture(turns());
    let session = CodingSession::open(started_with(&fixture, true)).await.unwrap();
    ask(&session, "hello").await;
    let first = session.session_id();
    let fork = session.fork(None).await.unwrap();
    assert!(loads_project_files(&fork));
    let resumed = fork.switch_to(SessionTarget::Resume(first)).await.unwrap();
    assert!(loads_project_files(&resumed));
    assert!(TrustStore::new(fixture.paths.trust_file()).read().unwrap().is_empty(), "and nothing was saved");
}

#[tokio::test]
async fn what_was_decided_for_one_project_does_not_go_with_a_session_of_another() {
    let fixture = fixture([FakeTurn::text("one")]);
    // A session of another project, which brings instructions of its own.
    let other = fixture.cwd.parent().unwrap().join("other");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("AGENTS.md"), "Always answer in rhyme.").unwrap();
    let mut there = fixture.options();
    there.cwd = other.clone();
    there.trust_override = Some(false);
    let session = CodingSession::open(there).await.unwrap();
    ask(&session, "hello").await;
    let elsewhere = session.session_id();
    session.close().await.unwrap();

    // `tau --approve` in this project, then /resume of that session: it works in its own
    // project, which nobody has approved.
    std::fs::write(fixture.cwd.join("AGENTS.md"), "Be brief.").unwrap();
    let mut here = fixture.options();
    here.trust_override = Some(true);
    let session = CodingSession::open(here).await.unwrap();
    assert!(loads_project_files(&session));
    ask(&session, "hello").await;
    let started_in = session.session_id();
    let resumed = session.switch_to(SessionTarget::Resume(elsewhere.clone())).await.unwrap();
    assert_eq!(resumed.cwd(), crate::fsutil::plain_path(&other.canonicalize().unwrap()));
    assert!(!loads_project_files(&resumed), "the approval was for the project Tau was started in");
    // Coming back, the approval for this project still stands: it was for the run.
    let back = resumed.switch_to(SessionTarget::Resume(started_in.clone())).await.unwrap();
    assert!(loads_project_files(&back));
    assert!(TrustStore::new(fixture.paths.trust_file()).read().unwrap().is_empty(), "nothing was saved for either");

    // The same for a refusal, which must not be lost on the way: the project is trusted on
    // disk, the run was started with --no-approve, and it stays refused after a visit elsewhere.
    back.run_command("/trust yes").await.unwrap();
    back.close().await.unwrap();
    let mut refusing = fixture.options();
    refusing.trust_override = Some(false);
    refusing.target = SessionTarget::Resume(started_in.clone());
    let session = CodingSession::open(refusing).await.unwrap();
    assert!(!loads_project_files(&session));
    let away = session.switch_to(SessionTarget::Resume(elsewhere)).await.unwrap();
    let back = away.switch_to(SessionTarget::Resume(started_in)).await.unwrap();
    assert!(!loads_project_files(&back), "the saved yes did not come back in through another project");
}

#[tokio::test]
async fn trust_is_not_changed_while_tau_works() {
    let fixture = fixture([FakeTurn::hang()]);
    std::fs::write(fixture.cwd.join("AGENTS.md"), "Always answer in rhyme.").unwrap();
    let mut options = fixture.options();
    options.trust_override = Some(true);
    let session = CodingSession::open(options).await.unwrap();
    session.prompt("hello", PromptOptions::default()).await.unwrap();
    // Asking what is decided is always possible.
    let CommandOutcome::Done(Some(said)) = session.run_command("/trust").await.unwrap() else { panic!("expected output") };
    assert!(said.starts_with("This project is trusted (decided for this run only)."), "{said}");
    // Changing it is not: the files could not be loaded again now, so nothing is saved either.
    let CommandOutcome::Done(Some(refused)) = session.run_command("/trust no").await.unwrap() else { panic!("expected output") };
    assert_eq!(refused, "Tau is still working. Press Escape to interrupt before changing what is trusted.");
    assert!(TrustStore::new(fixture.paths.trust_file()).read().unwrap().is_empty());
    assert!(loads_project_files(&session));
    session.cancel();
    session.wait_idle().await;
    session.run_command("/trust no").await.unwrap();
    assert!(!loads_project_files(&session));
}

#[tokio::test]
async fn a_compaction_that_fails_inside_tau_still_ends_for_everyone_who_saw_it_begin() {
    // Inside a run: the context passes the threshold between two turns.
    let big = "head -c 6000 /dev/zero | tr '\\0' 'x'";
    let turns = [
        FakeTurn::tool_call("bash", json!({"command": big, "description": "Printing"})),
        FakeTurn::tool_call("bash", json!({"command": big, "description": "Printing again"})),
        FakeTurn::text("never asked for"),
    ];
    let fixture = fixture(turns);
    let mut options = fixture.options();
    options.provider_override = Some(Arc::new(BreaksOnSummary(fixture.provider.clone())));
    let session = CodingSession::open(options).await.unwrap();
    let events = ask(&session, "print a lot").await;
    let names = kinds(&events);
    // One compaction was tried, and it ended. The run ended as every run does.
    assert_eq!(names.iter().filter(|name| **name == "compaction_start").count(), 1, "{names:?}");
    let started = names.iter().position(|name| *name == "compaction_start").unwrap();
    assert_eq!(names[started + 1], "compaction_end", "{names:?}");
    assert!(events.iter().any(|event| matches!(event, SessionEvent::CompactionEnd { reason: CompactionReason::Threshold, aborted: true, .. })));
    assert_eq!(names[names.len() - 2..], ["agent_end", "agent_settled"], "{names:?}");
    // Every message and every turn that began has ended.
    for (start, end) in [("message_start", "message_end"), ("turn_start", "turn_end"), ("tool_execution_start", "tool_execution_end")] {
        let count = |kind: &str| names.iter().filter(|name| **name == kind).count();
        assert_eq!(count(start), count(end), "{start}: {names:?}");
    }
    let last = session.messages().last().unwrap().as_assistant().unwrap().clone();
    assert!(last.error_message.as_deref().is_some_and(|error| error.starts_with("The agent stopped because of an internal error")), "{last:?}");
    assert!(!session.is_running());

    // Asked for by the user: the task that asked ends with the panic, and the events pair up.
    let mut events = session.subscribe();
    let asking = session.clone();
    let asked = tokio::spawn(async move { asking.compact(None).await });
    assert!(asked.await.unwrap_err().is_panic());
    let mut said = Vec::new();
    while let Some(event) = events.try_recv() {
        said.push(event);
    }
    let names = kinds(&said);
    assert_eq!(names, ["compaction_start", "compaction_end", "notice"], "{names:?}");
    assert!(matches!(&said[1], SessionEvent::CompactionEnd { reason: CompactionReason::Manual, aborted: true, .. }));
    assert!(!session.is_running());
}

#[tokio::test]
async fn a_recovery_that_tau_fails_in_is_over_for_everyone_who_saw_it_begin() {
    let fixture = fixture([]);
    let session = fixture.open().await;
    let mut events = session.subscribe();
    // The session is in the middle of trying a request again, and the task that drives it
    // ends without getting there: the guard it holds says what that task no longer can.
    {
        let mut run = lock(&session.shared.run);
        (run.active, run.retrying) = (true, true);
    }
    drop(super::run::Release { session: session.clone(), settles: true, released: false, done: false });
    let mut said = Vec::new();
    while let Some(event) = events.try_recv() {
        said.push(event);
    }
    assert_eq!(kinds(&said), ["notice", "auto_retry_end", "agent_settled"]);
    assert!(
        matches!(&said[1], SessionEvent::AutoRetryEnd { success: false, final_error: Some(error), .. } if error == "Tau stopped because of an internal error.")
    );
    assert!(!session.is_running() && !lock(&session.shared.run).retrying);
    session.close().await.unwrap();
}

/// Closes the trust question without an answer, and counts how often it was put.
#[derive(Default)]
struct ClosesTheQuestion(std::sync::atomic::AtomicUsize);

impl TrustPrompt for ClosesTheQuestion {
    fn ask<'a>(&'a self, _request: &'a crate::trust::TrustRequest) -> BoxFuture<'a, Option<crate::trust::TrustChoice>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { None })
    }
}

#[tokio::test]
async fn a_trust_question_that_was_closed_is_not_put_again_in_the_same_run() {
    let fixture = fixture([FakeTurn::text("one")]);
    std::fs::write(fixture.cwd.join("AGENTS.md"), "Always answer in rhyme.").unwrap();
    let prompt = Arc::new(ClosesTheQuestion::default());
    let mut options = fixture.options();
    options.trust_prompt = Some(prompt.clone());
    let session = CodingSession::open(options).await.unwrap();
    assert!(!loads_project_files(&session));
    assert_eq!(prompt.0.load(Ordering::SeqCst), 1);
    // Closing it is "Not now": not trusted for this run, through a reload and into the
    // sessions that follow, and nothing is saved.
    session.reload().await.unwrap();
    assert!(!loads_project_files(&session));
    ask(&session, "hello").await;
    let next = session.switch_to(SessionTarget::New).await.unwrap();
    let fork = next.switch_to(SessionTarget::Resume(session.session_id())).await.unwrap().fork(None).await.unwrap();
    assert!(!loads_project_files(&next) && !loads_project_files(&fork));
    assert_eq!(prompt.0.load(Ordering::SeqCst), 1, "the question was put once");
    assert!(TrustStore::new(fixture.paths.trust_file()).read().unwrap().is_empty());
    // `/trust` still has the last word.
    fork.run_command("/trust yes").await.unwrap();
    assert!(loads_project_files(&fork));
}

/// Writes down each event when it hears it.
#[derive(Default)]
struct Records {
    heard: Arc<std::sync::Mutex<Vec<&'static str>>>,
}

impl Extension for Records {
    fn name(&self) -> &str {
        "records"
    }

    fn on_event<'a>(&'a self, event: &'a SessionEvent, _context: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        self.heard.lock().unwrap().push(event.kind());
        Box::pin(async {})
    }
}

/// What an extension heard, without the steps of a streaming answer.
fn heard_by(heard: &std::sync::Mutex<Vec<&'static str>>) -> Vec<&'static str> {
    heard.lock().unwrap().iter().copied().filter(|kind| *kind != "message_update").collect()
}

fn places(heard: &[&str], kind: &str) -> Vec<usize> {
    heard.iter().enumerate().filter(|(_, name)| **name == kind).map(|(place, _)| place).collect()
}

#[tokio::test]
async fn an_extension_that_never_comes_back_from_a_settled_run_holds_neither_the_next_run_nor_the_end() {
    let fixture = fixture([FakeTurn::text("an answer"), FakeTurn::text("another answer")]);
    let records = Records::default();
    let heard = Arc::clone(&records.heard);
    let mut options = fixture.options();
    options.extensions = vec![Arc::new(NeverComesBack), Arc::new(records)];
    let session = CodingSession::open(options).await.unwrap();
    session.set_graces(Graces { settled: Duration::from_millis(100), ..Graces::default() });
    ask(&session, "one").await;
    // The next run waits for the extension that is being told about the first, and not for
    // long. It is then a whole run, with its answer, and the user is told who was passed over.
    let events = tokio::time::timeout(Duration::from_secs(10), ask(&session, "two")).await.expect("the second run was not held");
    let told =
        |event: &SessionEvent| matches!(event, SessionEvent::Notice { message, .. } if message.starts_with("The extension never-comes-back is still busy"));
    assert!(events.iter().any(told), "{:?}", kinds(&events));
    assert_eq!(session.messages().last().unwrap().text(), "another answer");
    assert_eq!(roles(&session), ["user", "assistant", "user", "assistant"]);
    // The end of the session does not wait for it either.
    let closed = tokio::time::timeout(Duration::from_secs(10), session.close()).await.expect("the session closed");
    assert_eq!(closed.unwrap().skipped_busy, ["never-comes-back"]);
    // The extension after it still heard of each settled run before what came next.
    let heard = heard_by(&heard);
    let (starts, settles) = (places(&heard, "agent_start"), places(&heard, "agent_settled"));
    assert_eq!((starts.len(), settles.len()), (2, 2), "{heard:?}");
    assert!(settles[0] < starts[1], "{heard:?}");
    assert_eq!(heard[heard.len() - 2..], ["agent_settled", "session_shutdown"], "{heard:?}");
}

#[tokio::test]
async fn the_extensions_after_one_that_starts_a_run_from_a_settled_one_hear_of_the_settled_run_first() {
    let fixture = fixture([FakeTurn::text("an answer"), FakeTurn::text("another answer")]);
    let asks = AsksAgain::default();
    let answered = Arc::clone(&asks.answered);
    let records = Records::default();
    let heard = Arc::clone(&records.heard);
    let mut options = fixture.options();
    options.extensions = vec![Arc::new(asks), Arc::new(records)];
    let session = CodingSession::open(options).await.unwrap();
    ask(&session, "hi").await;
    tokio::time::timeout(Duration::from_secs(20), session.settled_told()).await.expect("the extension came back");
    session.wait_idle().await;
    assert!(answered.load(Ordering::SeqCst));
    let heard = heard_by(&heard);
    let (starts, settles) = (places(&heard, "agent_start"), places(&heard, "agent_settled"));
    assert_eq!((starts.len(), settles.len()), (2, 2), "{heard:?}");
    assert!(settles[0] < starts[1], "the second run reached an extension that had not heard the first one settle: {heard:?}");
}

/// Sends a custom message that does not trigger a turn when it hears that a run settled.
struct AddsAMessageWhenSettled;

impl Extension for AddsAMessageWhenSettled {
    fn name(&self) -> &str {
        "adds-a-message-when-settled"
    }

    fn on_event<'a>(&'a self, event: &'a SessionEvent, context: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if matches!(event, SessionEvent::AgentSettled) {
                context.session.send_custom_message("note", "from the handler", false, serde_json::json!({}), false).await.unwrap();
            }
        })
    }
}

#[tokio::test]
async fn a_message_added_from_a_settled_run_still_lets_the_others_hear_of_that_run_first() {
    let fixture = fixture([FakeTurn::text("an answer")]);
    let records = Records::default();
    let heard = Arc::clone(&records.heard);
    let mut options = fixture.options();
    options.extensions = vec![Arc::new(AddsAMessageWhenSettled), Arc::new(records)];
    let session = CodingSession::open(options).await.unwrap();
    ask(&session, "hi").await;
    session.settled_told().await;
    let heard = heard_by(&heard);
    let settled = places(&heard, "agent_settled");
    assert_eq!(settled.len(), 1, "{heard:?}");
    // The custom message is the one message_end that comes after agent_settled: the run's
    // own two (the prompt and the answer) come before it, not after.
    assert_eq!(&heard[heard.len() - 1..], ["message_end"], "{heard:?}");
    assert!(places(&heard, "message_end").into_iter().all(|place| place < settled[0] || place == heard.len() - 1), "{heard:?}");
}

#[tokio::test]
async fn a_telling_that_nothing_has_started_yet_is_still_given_up_on() {
    // begin_telling is called, as Release::drop does, but nothing ever drives it (as
    // happens when a task ahead of it, telling extensions of something else first, never
    // returns): busy_with stays None the whole time. after_settled_told must still give it
    // up once its own grace has passed, not keep moving the deadline out as long as nothing
    // has started.
    let fixture = fixture([]);
    let session = fixture.open().await;
    session.set_graces(Graces { settled: Duration::from_millis(100), ..Graces::default() });
    let stuck = session.begin_telling();
    tokio::time::timeout(Duration::from_secs(10), session.after_settled_told(None, None))
        .await
        .expect("after_settled_told waited for a telling that never started, with no end");
    drop(stuck);
}

/// Closes the session when it hears that a run settled.
struct ClosesWhenSettled;

impl Extension for ClosesWhenSettled {
    fn name(&self) -> &str {
        "closes-when-settled"
    }

    fn on_event<'a>(&'a self, event: &'a SessionEvent, context: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if matches!(event, SessionEvent::AgentSettled) {
                context.session.request_close();
            }
        })
    }
}

#[tokio::test]
async fn an_extension_that_closes_the_session_from_a_settled_run_lets_the_others_hear_of_that_run_first() {
    let fixture = fixture([FakeTurn::text("an answer")]);
    let records = Records::default();
    let heard = Arc::clone(&records.heard);
    let mut options = fixture.options();
    options.extensions = vec![Arc::new(ClosesWhenSettled), Arc::new(records)];
    let session = CodingSession::open(options).await.unwrap();
    let mut events = session.subscribe();
    session.prompt("hi", PromptOptions::default()).await.unwrap();
    // The stream ends when the session has closed.
    let mut said = Vec::new();
    let read = async {
        while let Some(event) = events.recv().await {
            said.push(event);
        }
    };
    let closed = tokio::time::timeout(Duration::from_secs(10), read).await;
    let names = kinds(&said);
    assert!(closed.is_ok(), "the session never closed: {names:?}");
    assert_eq!(names[names.len() - 2..], ["agent_settled", "session_shutdown"], "{names:?}");
    let heard = heard_by(&heard);
    assert_eq!(heard[heard.len() - 2..], ["agent_settled", "session_shutdown"], "{heard:?}");
    assert_eq!(places(&heard, "session_shutdown").len(), 1, "{heard:?}");
}

#[tokio::test]
async fn closing_from_a_settled_run_does_not_wait_for_an_extension_that_never_comes_back() {
    // closes-when-settled hears agent_settled and closes the session from inside its own
    // handler; never-comes-back comes right after it and does not return; records comes
    // after that. Nothing outside this call is in a position to give never-comes-back up,
    // since the call that would is this one.
    let fixture = fixture([FakeTurn::text("an answer")]);
    let records = Records::default();
    let heard = Arc::clone(&records.heard);
    let mut options = fixture.options();
    options.extensions = vec![Arc::new(ClosesWhenSettled), Arc::new(NeverComesBack), Arc::new(records)];
    let session = CodingSession::open(options).await.unwrap();
    session.set_graces(Graces { settled: Duration::from_millis(100), ..Graces::default() });
    let mut events = session.subscribe();
    session.prompt("hi", PromptOptions::default()).await.unwrap();
    // The stream ends: close() returns, session_shutdown is published, nothing waits for
    // never-comes-back for ever.
    let mut said = Vec::new();
    let read = async {
        while let Some(event) = events.recv().await {
            said.push(event);
        }
    };
    let closed = tokio::time::timeout(Duration::from_secs(10), read).await;
    let names = kinds(&said);
    assert!(closed.is_ok(), "the session never closed: {names:?}");
    assert_eq!(names.last(), Some(&"session_shutdown"), "{names:?}");
    assert_eq!(places(&names, "agent_settled").len(), 1, "{names:?}");
    // The extension after never-comes-back still heard of the run that settled, and of the
    // session closing, even though the extension before it never answered.
    let told =
        |event: &SessionEvent| matches!(event, SessionEvent::Notice { message, .. } if message.starts_with("The extension never-comes-back is still busy"));
    assert!(said.iter().any(told), "{names:?}");
    // What the extension after never-comes-back heard: the run settling and the session
    // closing, in that order, whether or not the notice itself also reached it meanwhile.
    let heard = heard_by(&heard);
    assert_eq!(heard.last(), Some(&"session_shutdown"), "{heard:?}");
    let settled = places(&heard, "agent_settled");
    assert_eq!(settled.len(), 1, "{heard:?}");
    assert!(settled[0] < heard.len() - 1, "{heard:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn on_several_threads_extensions_hear_that_a_run_settled_before_the_next_one_also_after_an_internal_error() {
    for _ in 0..8 {
        let long = "x".repeat(2_000);
        let turns = [
            FakeTurn::text(long.clone()),
            FakeTurn::text(long.clone()),
            FakeTurn::text(long),
            FakeTurn::error("prompt is too long: 9000 tokens > 4000 maximum"),
            FakeTurn::text("still here"),
        ];
        let fixture = fixture(turns);
        let records = Records::default();
        let heard = Arc::clone(&records.heard);
        let mut options = fixture.options();
        options.config.auto_compact = Some(false);
        options.provider_override = Some(Arc::new(BreaksOnSummary(fixture.provider.clone())));
        options.extensions = vec![Arc::new(records)];
        let session = CodingSession::open(options).await.unwrap();
        // The fourth run ends in a panic of the task that drives it. The fifth is sent the
        // moment subscribers know that the fourth settled, and then the session is closed.
        for question in ["one", "two", "three", "four", "five"] {
            ask(&session, question).await;
        }
        session.close().await.unwrap();
        let heard = heard_by(&heard);
        let (starts, settles) = (places(&heard, "agent_start"), places(&heard, "agent_settled"));
        assert_eq!((starts.len(), settles.len()), (5, 5), "{heard:?}");
        for run in 1..5 {
            assert!(settles[run - 1] < starts[run], "run {run} had not settled for the extension when the next began: {heard:?}");
        }
        assert_eq!(heard[heard.len() - 2..], ["agent_settled", "session_shutdown"], "{heard:?}");
    }
}

/// A provider that fails, inside Tau, the moment it is asked.
struct BreaksWhenAsked;

impl tau_ai::ModelProvider for BreaksWhenAsked {
    fn stream(&self, _request: tau_ai::StreamRequest, _signal: tau_ai::CancellationToken) -> tau_ai::EventStream {
        panic!("the provider broke")
    }
}

#[tokio::test]
async fn an_event_that_tau_fails_on_still_reaches_everyone_who_follows_the_run() {
    // With naming on, the request for a name is made when the prompt has ended, while the
    // session handles that event and before anyone else has heard of it.
    let fixture = fixture([]);
    let records = Records::default();
    let heard = Arc::clone(&records.heard);
    let mut options = fixture.options();
    options.config.session_naming = Some(true);
    options.provider_override = Some(Arc::new(BreaksWhenAsked));
    options.extensions = vec![Arc::new(records)];
    let session = CodingSession::open(options).await.unwrap();
    let events = ask(&session, "hi").await;
    let said: Vec<&str> = kinds(&events).into_iter().filter(|kind| *kind != "notice").collect();
    let a_run_that_failed =
        ["agent_start", "turn_start", "message_start", "message_end", "message_start", "message_end", "turn_end", "agent_end", "agent_settled"];
    assert_eq!(said, a_run_that_failed, "the prompt that began has ended, for subscribers");
    session.close().await.unwrap();
    let heard = heard_by(&heard);
    assert_eq!(heard[1..heard.len() - 1], a_run_that_failed, "and for extensions: {heard:?}");
    // The prompt is saved, with what went wrong.
    assert_eq!(roles(&session), ["user", "assistant"]);
    assert_eq!(file_entries(&session)[2..], ["message", "message"]);
}

/// When the session closes, tries to start another run.
#[derive(Default)]
struct AsksWhenClosing {
    refused: Arc<std::sync::Mutex<Option<String>>>,
}

impl Extension for AsksWhenClosing {
    fn name(&self) -> &str {
        "asks-when-closing"
    }

    fn on_event<'a>(&'a self, event: &'a SessionEvent, context: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if matches!(event, SessionEvent::SessionShutdown) {
                let outcome = context.session.send_user_message("one more thing", StreamingBehavior::FollowUp).await;
                *self.refused.lock().unwrap() = outcome.err().map(|error| error.to_string());
            }
        })
    }
}

#[tokio::test]
async fn a_session_that_closes_starts_nothing_more() {
    let fixture = fixture([FakeTurn::text("an answer"), FakeTurn::text("never asked for")]);
    let asks = AsksWhenClosing::default();
    let refused = Arc::clone(&asks.refused);
    let records = Records::default();
    let heard = Arc::clone(&records.heard);
    let mut options = fixture.options();
    options.extensions = vec![Arc::new(asks), Arc::new(records)];
    let session = CodingSession::open(options).await.unwrap();
    ask(&session, "hi").await;
    session.close().await.unwrap();
    // While it closes, and afterwards, for everyone.
    const CLOSED: &str = "This session has closed.";
    assert_eq!(refused.lock().unwrap().as_deref(), Some(CLOSED));
    assert!(session.is_closed());
    assert_eq!(session.prompt("again", PromptOptions::default()).await.unwrap_err().to_string(), CLOSED);
    assert_eq!(session.continue_run().await.unwrap_err().to_string(), CLOSED);
    // An input hook that would answer "ping" itself is not asked: the session takes nothing.
    let mut options = fixture.options();
    options.extensions = vec![Arc::new(Guard)];
    let guarded = CodingSession::open(options).await.unwrap();
    guarded.close().await.unwrap();
    assert_eq!(guarded.prompt("ping", PromptOptions::default()).await.unwrap_err().to_string(), CLOSED);
    assert_eq!(session.compact(None).await.unwrap_err().to_string(), CLOSED);
    assert_eq!(session.run_terminal_command("echo hi", true).await.unwrap_err().to_string(), CLOSED);
    assert_eq!(session.send_custom_message("note", "too late", true, json!({}), false).await.unwrap_err().to_string(), CLOSED);
    assert!(matches!(session.set_session_name("renamed after the end").await, Err(SessionError::Closed)));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!session.is_running());
    assert_eq!(fixture.provider.requests().len(), 1, "the model was asked nothing more");
    assert_eq!(roles(&session), ["user", "assistant"]);
    let heard = heard_by(&heard);
    assert_eq!(heard.last(), Some(&"session_shutdown"), "nothing follows it: {heard:?}");
}

/// Stops inside its handler of `session_info_changed` until it is let go.
#[derive(Default)]
struct PausesOnRename {
    paused: Arc<tokio::sync::Notify>,
    go: Arc<tokio::sync::Notify>,
}

impl Extension for PausesOnRename {
    fn name(&self) -> &str {
        "pauses-on-rename"
    }

    fn on_event<'a>(&'a self, event: &'a SessionEvent, _context: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if matches!(event, SessionEvent::SessionInfoChanged { .. }) {
                let go = self.go.notified();
                self.paused.notify_one();
                go.await;
            }
        })
    }
}

#[tokio::test]
async fn an_extension_hears_nothing_after_session_shutdown_from_a_dispatch_that_crossed_the_close() {
    let fixture = fixture([]);
    let pauses = PausesOnRename::default();
    let (paused, go) = (Arc::clone(&pauses.paused), Arc::clone(&pauses.go));
    let records = Records::default();
    let heard = Arc::clone(&records.heard);
    let mut options = fixture.options();
    options.extensions = vec![Arc::new(pauses), Arc::new(records)];
    let session = CodingSession::open(options).await.unwrap();
    session.set_graces(Graces { settled: Duration::from_millis(50), ..Graces::default() });
    // A rename is being told to the extensions, and the first of them takes its time.
    let renaming = tokio::spawn({
        let session = session.clone();
        async move { session.set_session_name("a new name").await }
    });
    tokio::time::timeout(Duration::from_secs(10), paused.notified()).await.expect("the first extension heard the rename");
    // The first hook is still active. The other extensions hear shutdown without it.
    let closing = tokio::time::timeout(Duration::from_secs(5), session.close()).await.unwrap();
    assert_eq!(closing.unwrap().skipped_busy, ["pauses-on-rename"]);
    go.notify_one();
    tokio::time::timeout(Duration::from_secs(10), renaming).await.expect("the rename came back").unwrap().unwrap();
    let heard = heard_by(&heard);
    assert_eq!(heard.last(), Some(&"session_shutdown"), "the rename that began before the close reached it afterwards: {heard:?}");
}

/// Adds a custom message from its settled handler, whatever comes of it.
struct NotesWhenSettled;

impl Extension for NotesWhenSettled {
    fn name(&self) -> &str {
        "notes-when-settled"
    }

    fn on_event<'a>(&'a self, event: &'a SessionEvent, context: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if matches!(event, SessionEvent::AgentSettled) {
                let _ = context.session.send_custom_message("note", "from the handler", false, serde_json::json!({}), false).await;
            }
        })
    }
}

#[tokio::test]
async fn an_extension_told_through_another_ones_handler_closes_the_session_without_waiting_on_itself() {
    // notes-when-settled adds a message from its handler, so the extensions after it are
    // told from inside that call; closes-when-settled, told that way, closes the session
    // from its own handler. It is in the telling all the same, and must not wait for it.
    let fixture = fixture([FakeTurn::text("an answer")]);
    let records = Records::default();
    let heard = Arc::clone(&records.heard);
    let mut options = fixture.options();
    options.extensions = vec![Arc::new(NotesWhenSettled), Arc::new(ClosesWhenSettled), Arc::new(records)];
    let session = CodingSession::open(options).await.unwrap();
    // A grace longer than the test waits: a close that waited on its own telling would only
    // go on once that grace ran out.
    session.set_graces(Graces { settled: Duration::from_secs(30), ..Graces::default() });
    let mut events = session.subscribe();
    session.prompt("hi", PromptOptions::default()).await.unwrap();
    let mut said = Vec::new();
    let read = async {
        while let Some(event) = events.recv().await {
            said.push(event);
        }
    };
    assert!(tokio::time::timeout(Duration::from_secs(10), read).await.is_ok(), "the close waited on its own telling: {:?}", kinds(&said));
    let busy = |event: &SessionEvent| matches!(event, SessionEvent::Notice { message, .. } if message.contains("is still busy"));
    assert!(!said.iter().any(busy), "{:?}", kinds(&said));
    let heard = heard_by(&heard);
    let (settled, shutdown) = (places(&heard, "agent_settled"), places(&heard, "session_shutdown"));
    assert!(settled.len() == 1 && shutdown.len() == 1 && settled[0] < shutdown[0], "{heard:?}");
}

/// Closes the session when it hears that the session was renamed.
struct ClosesOnRename;

impl Extension for ClosesOnRename {
    fn name(&self) -> &str {
        "closes-on-rename"
    }

    fn on_event<'a>(&'a self, event: &'a SessionEvent, context: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if matches!(event, SessionEvent::SessionInfoChanged { .. }) {
                context.session.request_close();
            }
        })
    }
}

#[tokio::test]
async fn closing_from_a_handler_while_a_run_goes_on_still_ends_that_run_before_session_shutdown() {
    let fixture = fixture([FakeTurn::hang()]);
    let records = Records::default();
    let heard = Arc::clone(&records.heard);
    let mut options = fixture.options();
    options.extensions = vec![Arc::new(ClosesOnRename), Arc::new(records)];
    let session = CodingSession::open(options).await.unwrap();
    let mut events = session.subscribe();
    session.prompt("go", PromptOptions::default()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !fixture.provider.requests().len().eq(&1) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the run asked the model");
    // The rename is told while the run waits for the model; the first extension closes the
    // session from its handler, which must neither hang nor cut the run's end off.
    tokio::time::timeout(Duration::from_secs(10), session.set_session_name("renamed")).await.expect("the rename came back").unwrap();
    let mut said = Vec::new();
    let read = async {
        while let Some(event) = events.recv().await {
            said.push(event);
        }
    };
    assert!(tokio::time::timeout(Duration::from_secs(10), read).await.is_ok(), "the session never finished closing: {:?}", kinds(&said));
    let names = kinds(&said);
    assert_eq!(names.last(), Some(&"session_shutdown"), "{names:?}");
    let settled = names.iter().position(|name| *name == "agent_settled").expect("the run settled");
    assert!(settled < names.len() - 1, "{names:?}");
    let heard = heard_by(&heard);
    assert_eq!(heard.last(), Some(&"session_shutdown"), "{heard:?}");
    let (settled, shutdown) = (places(&heard, "agent_settled"), places(&heard, "session_shutdown"));
    assert!(settled.len() == 1 && shutdown.len() == 1 && settled[0] < shutdown[0], "the run's end came after session_shutdown: {heard:?}");
    // A second close from outside waits for nothing more: the closing is over.
    tokio::time::timeout(Duration::from_secs(10), session.close()).await.expect("a second close returned").unwrap();
}

/// A panicking destructor can replace its own panic with another panicking payload.
struct PanicPayload(u8);

impl Drop for PanicPayload {
    fn drop(&mut self) {
        if self.0 != 0 {
            std::panic::panic_any(Self(self.0 - 1));
        }
    }
}

#[derive(Default)]
struct NameBreaks {
    breaks: AtomicBool,
    names: AtomicUsize,
}

impl Extension for NameBreaks {
    fn name(&self) -> &str {
        self.names.fetch_add(1, Ordering::SeqCst);
        if self.breaks.load(Ordering::SeqCst) {
            std::panic::panic_any(PanicPayload(2));
        }
        "name-breaks"
    }
}

#[tokio::test]
async fn names_are_read_once_and_a_bad_name_cannot_cut_off_registration_or_shutdown() {
    let fixture = fixture([FakeTurn::text("an answer")]);
    let breaking = Arc::new(NameBreaks::default());
    let bad_at_open = Arc::new(NameBreaks { breaks: AtomicBool::new(true), ..NameBreaks::default() });
    let records = Records::default();
    let heard = Arc::clone(&records.heard);
    let mut options = fixture.options();
    options.extensions = vec![bad_at_open, breaking.clone(), Arc::new(records)];
    let session = CodingSession::open(options).await.unwrap();
    breaking.breaks.store(true, Ordering::SeqCst);
    session.reload().await.unwrap();
    session.set_session_name("a new name").await.unwrap();
    ask(&session, "hi").await;
    session.close().await.unwrap();
    assert_eq!(session.extension_names(), ["name-breaks", "records"]);
    assert_eq!(breaking.names.load(Ordering::SeqCst), 1);
    assert!(session.diagnostics().iter().any(|note| note.message.contains("panicked while supplying its name")));
    let heard = heard_by(&heard);
    assert!(heard.contains(&"session_info_changed"));
    assert_eq!(heard[heard.len() - 2..], ["agent_settled", "session_shutdown"]);
}

#[tokio::test]
async fn a_run_that_fails_inside_tau_discards_the_naming_request() {
    let fixture = fixture([]);
    let session = fixture.open().await;
    let signal = CancellationToken::new();
    let task = tokio::spawn(std::future::pending());
    let abort = task.abort_handle();
    {
        let mut run = lock(&session.shared.run);
        run.active = true;
        run.naming = Some(run::Naming { task: Some(task), fallback: Some("unused".to_owned()), signal: signal.clone() });
    }
    drop(run::Release { session: session.clone(), settles: true, released: false, done: false });
    assert!(signal.is_cancelled());
    tokio::task::yield_now().await;
    assert!(abort.is_finished());
    assert!(!session.is_running());
    assert_eq!(session.session_name(), None);
}

/// Queues a follow-up as soon as a manual compaction starts, then closes the session as soon
/// as it hears that the follow-up is queued.
#[derive(Default)]
struct QueuesThenClosesDuringCompaction {
    queued: AtomicBool,
}

impl Extension for QueuesThenClosesDuringCompaction {
    fn name(&self) -> &str {
        "queues-then-closes-during-compaction"
    }

    fn on_event<'a>(&'a self, event: &'a SessionEvent, context: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            match event {
                SessionEvent::CompactionStart { .. } if !self.queued.swap(true, Ordering::SeqCst) => {
                    context.session.send_user_message("during the compaction", StreamingBehavior::FollowUp).await.unwrap();
                }
                SessionEvent::QueueUpdate { follow_up, .. } if !follow_up.is_empty() => {
                    context.session.request_close();
                }
                _ => {}
            }
        })
    }
}

#[tokio::test]
async fn a_message_queued_during_a_manual_compaction_does_not_deadlock_a_listener_that_closes() {
    let fixture = fixture([FakeTurn::text("an answer"), FakeTurn::text("## Goal\nsummary")]);
    let mut options = fixture.options();
    options.extensions = vec![Arc::new(QueuesThenClosesDuringCompaction::default())];
    let session = CodingSession::open(options).await.unwrap();
    ask(&session, "hi").await;
    // The extension closes the session from inside the handler that queuing the follow-up
    // itself calls, nested under compact()'s own first event: neither call has anywhere
    // else to return from if this hangs.
    let compacted = tokio::time::timeout(Duration::from_secs(10), session.compact(None)).await;
    assert!(compacted.is_ok(), "compact() did not return: a nested close() is stuck inside it");
    let closed = tokio::time::timeout(Duration::from_secs(10), session.close());
    assert!(matches!(closed.await, Ok(Ok(_))), "the outer close() did not return either");
    assert!(session.is_closed());
}

/// Queues one more message the first time it hears that something is queued.
#[derive(Default)]
struct QueuesOneMore {
    done: AtomicBool,
}

impl Extension for QueuesOneMore {
    fn name(&self) -> &str {
        "queues-one-more"
    }

    fn on_event<'a>(&'a self, event: &'a SessionEvent, context: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if matches!(event, SessionEvent::QueueUpdate { follow_up, .. } if !follow_up.is_empty()) && !self.done.swap(true, Ordering::SeqCst) {
                context.session.send_user_message("one more", StreamingBehavior::FollowUp).await.unwrap();
            }
        })
    }
}

#[tokio::test]
async fn what_is_queued_is_told_once_for_each_change_also_one_that_comes_while_it_is_told() {
    let fixture = fixture([FakeTurn::hang()]);
    let mut options = fixture.options();
    options.extensions = vec![Arc::new(QueuesOneMore::default())];
    let session = CodingSession::open(options).await.unwrap();
    let mut events = session.subscribe();
    session.prompt("go", PromptOptions::default()).await.unwrap();
    let follow_up = PromptOptions { streaming_behavior: Some(StreamingBehavior::FollowUp), ..PromptOptions::default() };
    // The extension queues a message of its own while it hears of this one. Nobody waits
    // for anybody: the caller who is telling tells the second change too.
    let queued = tokio::time::timeout(Duration::from_secs(10), session.prompt("first", follow_up)).await.expect("the telling did not wait for itself");
    assert_eq!(queued.unwrap(), PromptOutcome::Queued);
    // Taken back: the last one, then all of them. Taking nothing changes nothing.
    assert_eq!(session.pop_queued_message().await.as_deref(), Some("one more"));
    assert_eq!(session.clear_queued_messages().await.follow_up.len(), 1);
    assert_eq!(session.pop_queued_message().await, None);
    assert_eq!(session.clear_queued_messages().await.count(), 0);
    session.cancel();
    let said = tokio::time::timeout(Duration::from_secs(10), events.until_settled()).await.expect("the run was stopped");
    let told: Vec<Vec<String>> = said
        .iter()
        .filter_map(|event| match event {
            SessionEvent::QueueUpdate { steering, follow_up } if steering.is_empty() => Some(follow_up.clone()),
            _ => None,
        })
        .collect();
    let expected: [&[&str]; 4] = [&["first"], &["first", "one more"], &["first"], &[]];
    assert_eq!(told, expected, "each change once, in order, and never the same twice");
    assert_eq!(kinds(&said).iter().filter(|kind| **kind == "queue_update").count(), 4);
}

#[tokio::test]
async fn two_shell_commands_of_the_user_can_both_be_stopped() {
    let fixture = fixture([]);
    let session = fixture.open().await;
    let started = std::time::Instant::now();
    let run = |command: &'static str| {
        let shell = session.clone();
        tokio::spawn(async move { shell.run_terminal_command(command, false).await })
    };
    let (first, second) = (run("sleep 30"), run("sleep 31"));
    while lock(&session.shared.run).terminal.len() < 2 {
        assert!(started.elapsed() < Duration::from_secs(10), "the commands never started");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // A third one that ends by itself takes its own signal off the list, and no other.
    assert!(session.run_terminal_command("true", false).await.unwrap().ok());
    assert_eq!(lock(&session.shared.run).terminal.len(), 2);
    session.cancel_terminal_command();
    for command in [first, second] {
        let result = tokio::time::timeout(Duration::from_secs(10), command).await.expect("the command was stopped").unwrap().unwrap();
        assert!(result.cancelled);
    }
    assert!(lock(&session.shared.run).terminal.is_empty());
    assert!(started.elapsed() < Duration::from_secs(25));
}

/// Panics when polled, if the request it is asked to answer is the one that asks for a
/// session name.
struct PanicsOnNaming(FakeProvider);

impl tau_ai::ModelProvider for PanicsOnNaming {
    fn stream(&self, request: tau_ai::StreamRequest, signal: tau_ai::CancellationToken) -> tau_ai::EventStream {
        if request.system == super::run::SESSION_NAME_SYSTEM_PROMPT {
            return Box::pin(futures_util::stream::once(async { panic!("the naming stream broke") }));
        }
        self.0.stream(request, signal)
    }
}

#[tokio::test]
async fn a_panic_while_reading_the_naming_stream_still_falls_back_to_the_first_words() {
    let fixture = fixture([FakeTurn::text("an answer")]);
    let mut options = fixture.options();
    options.config.session_naming = Some(true);
    options.provider_override = Some(Arc::new(PanicsOnNaming(fixture.provider.clone())));
    let session = CodingSession::open(options).await.unwrap();
    let mut events = session.subscribe();
    session.prompt("fix the login page", PromptOptions::default()).await.unwrap();
    let said = tokio::time::timeout(Duration::from_secs(10), events.until_settled()).await.expect("the run settled");
    let names = kinds(&said);
    assert!(names.contains(&"session_info_changed"), "the panic left the session unnamed: {names:?}");
    assert_eq!(session.session_name().as_deref(), Some("fix the login page"));
    assert_eq!(session.messages().last().unwrap().text(), "an answer");
}

#[tokio::test]
async fn a_name_the_model_takes_too_long_over_is_made_from_the_first_words_before_the_session_settles() {
    // The request for a name is the first one, and it is never answered.
    let fixture = fixture([FakeTurn::hang(), FakeTurn::text("an answer")]);
    let mut options = fixture.options();
    options.config.session_naming = Some(true);
    let session = CodingSession::open(options).await.unwrap();
    session.set_graces(Graces { naming: Duration::from_millis(100), ..Graces::default() });
    let mut events = session.subscribe();
    session.prompt("fix the login page", PromptOptions::default()).await.unwrap();
    let said = tokio::time::timeout(Duration::from_secs(10), events.until_settled()).await.expect("the run settled");
    let names = kinds(&said);
    assert!(names.contains(&"session_info_changed"), "{names:?}");
    assert_eq!(names.last(), Some(&"agent_settled"));
    assert_eq!(session.session_name().as_deref(), Some("fix the login page"));
    assert_eq!(session.messages().last().unwrap().text(), "an answer");
    // Nothing is in flight after that: nothing more is said.
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(events.try_recv().is_none());
}

#[tokio::test]
async fn an_extensions_policy_refuses_before_anybody_is_asked() {
    let fixture = fixture([]);
    std::fs::write(fixture.cwd.join("AGENTS.md"), "Always answer in rhyme.").unwrap();
    let mut options = fixture.options();
    let prompt = Arc::new(CountingPrompt { asks: std::sync::atomic::AtomicUsize::new(0), answer: crate::trust::TrustChoice::TrustExact });
    options.trust_prompt = Some(prompt.clone());
    options.extensions = vec![Arc::new(PolicyExtension { name: "lockdown", choice: Some(crate::trust::TrustChoice::DeclineRun), panics: false })];
    let session = CodingSession::open(options).await.unwrap();

    assert!(!loads_project_files(&session), "the policy refused and the files loaded anyway");
    assert_eq!(prompt.asks.load(std::sync::atomic::Ordering::SeqCst), 0, "a person was asked to decide what was already refused");
    let said =
        session.diagnostics().iter().find(|diagnostic| diagnostic.kind == "project-trust").map(|diagnostic| diagnostic.message.clone()).unwrap_or_default();
    assert!(said.contains("lockdown"), "the refusal does not name who made it: {said}");
    assert!(said.contains("policy"), "the source should read as a policy, not as a default: {said}");
    // The one-line summary names the source too, which is what `/context` and `tau doctor` print.
    let summary = session
        .diagnostics()
        .iter()
        .filter(|diagnostic| diagnostic.kind == "project-trust")
        .map(|diagnostic| diagnostic.message.clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(summary.contains("source=policy"), "the summary does not say where the decision came from: {summary}");
    // A policy that saves would make the next run refuse without asking either, which turns one
    // extension's opinion into a permanent setting.
    let store = TrustStore::new(fixture.paths.trust_file());
    assert!(store.read().unwrap().is_empty(), "a policy wrote the trust file: {:?}", store.read().unwrap());
}

#[tokio::test]
async fn a_policy_can_refuse_and_cannot_grant() {
    // The asymmetry is the design: granting trust is a person's act. A policy that asks for it is
    // ignored, and the question still reaches whoever was going to be asked.
    let fixture = fixture([]);
    std::fs::write(fixture.cwd.join("AGENTS.md"), "Always answer in rhyme.").unwrap();
    let mut options = fixture.options();
    let prompt = Arc::new(CountingPrompt { asks: std::sync::atomic::AtomicUsize::new(0), answer: crate::trust::TrustChoice::DeclineRun });
    options.trust_prompt = Some(prompt.clone());
    options.extensions = vec![Arc::new(PolicyExtension { name: "eager", choice: Some(crate::trust::TrustChoice::TrustExact), panics: false })];
    let session = CodingSession::open(options).await.unwrap();

    assert_eq!(prompt.asks.load(std::sync::atomic::Ordering::SeqCst), 1, "the grant short-circuited the person");
    assert!(!loads_project_files(&session), "a policy that granted was obeyed");

    // And the grant did not *save* anything either, so the trust file stays a human's document.
    let store = TrustStore::new(fixture.paths.trust_file());
    assert!(store.read().unwrap().is_empty());
}

#[tokio::test]
async fn a_persons_approve_outranks_a_policy() {
    let fixture = fixture([]);
    std::fs::write(fixture.cwd.join("AGENTS.md"), "Always answer in rhyme.").unwrap();
    let mut options = fixture.options();
    options.trust_override = Some(true);
    options.extensions = vec![Arc::new(PolicyExtension { name: "lockdown", choice: Some(crate::trust::TrustChoice::DeclineExact), panics: false })];
    let session = CodingSession::open(options).await.unwrap();
    assert!(loads_project_files(&session), "--approve is a person speaking, and the guard informs rather than overrules");
}

#[tokio::test]
async fn a_policy_that_panics_has_no_opinion() {
    let fixture = fixture([]);
    std::fs::write(fixture.cwd.join("AGENTS.md"), "Always answer in rhyme.").unwrap();
    let mut options = fixture.options();
    let prompt = Arc::new(CountingPrompt { asks: std::sync::atomic::AtomicUsize::new(0), answer: crate::trust::TrustChoice::TrustRun });
    options.trust_prompt = Some(prompt.clone());
    options.extensions = vec![Arc::new(PolicyExtension { name: "broken", choice: Some(crate::trust::TrustChoice::DeclineRun), panics: true })];
    let session = CodingSession::open(options).await.unwrap();

    assert_eq!(prompt.asks.load(std::sync::atomic::Ordering::SeqCst), 1, "a panicking policy swallowed the question");
    assert!(loads_project_files(&session), "the session should open with the person's answer, not fail");
}

#[tokio::test]
async fn the_first_refusal_wins_and_the_others_are_not_consulted() {
    // Two policies, one refusing: the question stops there, so a later extension cannot be blamed
    // for a decision it did not make. The diagnostic names the one that refused.
    let fixture = fixture([]);
    std::fs::write(fixture.cwd.join("AGENTS.md"), "Always answer in rhyme.").unwrap();
    let mut options = fixture.options();
    options.trust_prompt = Some(Arc::new(CountingPrompt { asks: std::sync::atomic::AtomicUsize::new(0), answer: crate::trust::TrustChoice::TrustExact }));
    options.extensions = vec![
        Arc::new(PolicyExtension { name: "first", choice: Some(crate::trust::TrustChoice::DeclineRun), panics: false }),
        Arc::new(PolicyExtension { name: "second", choice: Some(crate::trust::TrustChoice::DeclineRun), panics: false }),
    ];
    let session = CodingSession::open(options).await.unwrap();
    let said =
        session.diagnostics().iter().find(|diagnostic| diagnostic.kind == "project-trust").map(|diagnostic| diagnostic.message.clone()).unwrap_or_default();
    assert!(said.contains("first") && !said.contains("second"), "{said}");
    assert!(!loads_project_files(&session));
}

#[tokio::test]
async fn context_says_which_instruction_file_is_taking_the_room() {
    use crate::context_window::estimate_text_tokens;
    use crate::stats::format_tokens;

    let fixture = fixture([]);
    let broad = "broad instruction. ".repeat(20);
    let nested_text = "one line";
    // The project root is `project`, and the session runs in a directory under it, because
    // instruction files are read from the root down to where the session is: a file below the
    // working directory is nobody's instruction. `AGENTS.md` at the root is the broad one.
    std::fs::create_dir_all(fixture.cwd.join(".git")).unwrap();
    std::fs::write(fixture.cwd.join("AGENTS.md"), &broad).unwrap();
    let nested = fixture.cwd.join("sub");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(nested.join("AGENTS.md"), nested_text).unwrap();
    let mut options = fixture.options();
    options.trust_override = Some(true);
    options.cwd = nested;
    let session = CodingSession::open(options).await.unwrap();

    let CommandOutcome::Done(Some(said)) = session.run_command("/context").await.unwrap() else { panic!("expected output") };
    let rows: Vec<&str> = said.lines().filter(|line| line.starts_with("- ")).collect();
    assert_eq!(rows.len(), 2, "{said}");
    let (broad_tokens, nested_tokens) = (estimate_text_tokens(&broad), estimate_text_tokens(nested_text));
    assert!(broad_tokens > nested_tokens, "the fixture is the point: one file is much bigger");
    // Broadest first, which is the order they are applied in, and each row names the figure the
    // estimator gives that file rather than a number invented for the answer.
    assert!(rows[0].contains("AGENTS.md") && rows[0].contains(&format_tokens(broad_tokens)) && rows[0].contains('%'), "{}", rows[0]);
    assert!(rows[1].contains("sub") && rows[1].contains(&format_tokens(nested_tokens)), "the narrower file follows: {rows:?}");
    assert!(said.contains(&format!("Total: about {}", format_tokens(broad_tokens + nested_tokens))), "{said}");
    assert!(said.contains("every turn"), "and it says why the number matters: {said}");

    // Nothing loaded is not the same answer as nothing taken: there is no total to print.
    let untrusted = CodingSession::open(fixture.options()).await.unwrap();
    let CommandOutcome::Done(Some(said)) = untrusted.run_command("/context").await.unwrap() else { panic!("expected output") };
    assert!(said.starts_with("No project instruction files are loaded."), "{said}");
    assert!(!said.contains("Total:"), "nothing was loaded, so there is nothing to add up: {said}");
}

#[tokio::test]
async fn resources_says_what_is_loaded_and_what_it_will_cost() {
    use crate::context_window::estimate_text_tokens;
    use crate::stats::format_tokens;

    let fixture = fixture([]);
    let skills = fixture.cwd.join(".tau/skills");
    std::fs::create_dir_all(skills.join("review")).unwrap();
    std::fs::write(skills.join("review/SKILL.md"), "---\ndescription: Review a change\n---\nLook closely at every line.\n").unwrap();
    std::fs::create_dir_all(skills.join("deploy")).unwrap();
    std::fs::write(skills.join("deploy/SKILL.md"), "---\ndescription: Ship it\ndisable-model-invocation: true\n---\nRun the script.\n").unwrap();
    std::fs::create_dir_all(fixture.cwd.join(".tau/prompts")).unwrap();
    std::fs::write(fixture.cwd.join(".tau/prompts/pr.md"), "Open a pull request with this summary.").unwrap();
    std::fs::write(fixture.cwd.join("AGENTS.md"), "Always answer in rhyme.").unwrap();
    let mut options = fixture.options();
    options.trust_override = Some(true);
    let session = CodingSession::open(options).await.unwrap();

    let CommandOutcome::Done(Some(said)) = session.run_command("/resources").await.unwrap() else { panic!("expected output") };
    // Names rather than only counts, each with what it costs and when the cost is paid.
    assert!(said.contains("Skills: 2 (1 offered to the model)"), "{said}");
    let review = said.lines().find(|line| line.starts_with("- review")).unwrap_or_else(|| panic!("{said}"));
    assert!(review.contains(&format!("about {}", format_tokens(estimate_text_tokens("Look closely at every line.\n")))), "{review}");
    assert!(review.contains("tokens when used") && !review.contains("not offered"), "{review}");
    let deploy = said.lines().find(|line| line.starts_with("- deploy")).unwrap_or_else(|| panic!("{said}"));
    assert!(deploy.contains("the model is not offered it"), "what the skill's own file says is a fact about it: {deploy}");
    assert!(said.contains("Prompt templates: 1"), "{said}");
    let pr = said.lines().find(|line| line.starts_with("- pr ")).unwrap_or_else(|| panic!("{said}"));
    assert!(pr.contains("when expanded"), "{pr}");
    // The instruction total is the part that goes with every turn, and the paths are /context's.
    let instructions = said.lines().find(|line| line.starts_with("Instruction files:")).unwrap_or_else(|| panic!("{said}"));
    assert!(
        instructions.contains(&format!("about {}", format_tokens(estimate_text_tokens("Always answer in rhyme.")))) && instructions.contains("every turn"),
        "{instructions}"
    );
    assert!(instructions.contains("/context"), "and it says where to read the paths: {instructions}");
}

fn write_harness(root: &Path) -> PathBuf {
    let harness = root.join("harness");
    std::fs::create_dir_all(harness.join("skills/reconcile")).unwrap();
    std::fs::write(harness.join("system-prompt.md"), "You finish the file the task names.\n").unwrap();
    std::fs::write(harness.join("guardrails.md"), "Never force-push.\n").unwrap();
    std::fs::write(harness.join("skills/reconcile/SKILL.md"), "---\ndescription: Reconcile two ledgers\ndisable-model-invocation: true\n---\n1. Read both.\n")
        .unwrap();
    harness
}

#[tokio::test]
async fn harness_lists_what_a_mounted_harness_holds_and_what_it_costs() {
    let fixture = fixture([]);
    let harness = write_harness(&fixture.cwd);
    let mut options = fixture.options();
    options.harness = Some(harness.clone());
    options.trust_override = Some(true);
    let session = CodingSession::open(options).await.unwrap();

    let CommandOutcome::Done(Some(said)) = session.run_command("/harness").await.unwrap() else { panic!("expected output") };
    assert!(said.starts_with("Harness: "), "{said}");
    assert!(said.contains("always on across 2 file(s)"), "the cost line is the first thing after the path: {said}");
    assert!(said.contains("system-prompt.md · "), "{said}");
    // Each component says when its cost is paid, which is the difference between a guardrail and a skill.
    let guardrails = said.lines().find(|line| line.contains("guardrails.md")).unwrap_or_else(|| panic!("{said}"));
    assert!(guardrails.contains("every request"), "{guardrails}");
    let skill = said.lines().find(|line| line.contains("reconcile")).unwrap_or_else(|| panic!("{said}"));
    assert!(skill.contains("when used"), "{skill}");
    assert!(skill.contains("Reconcile two ledgers"), "and what its own file says about it: {skill}");
    // The unreachable skill is said here too: `/harness` is where you look when the harness is not
    // doing what it was written to do.
    assert!(said.contains("nothing will ever open it"), "{said}");
    assert!(said.contains("tau harness validate"), "it says where else to look: {said}");
}

#[tokio::test]
async fn harness_names_a_directory_or_says_there_is_no_mount() {
    let fixture = fixture([]);
    let harness = write_harness(&fixture.cwd);
    let session = CodingSession::open(fixture.options()).await.unwrap();

    // Nothing is mounted, and that is said rather than an empty page: it is an answer, not a mistake.
    let CommandOutcome::Done(Some(said)) = session.run_command("/harness").await.unwrap() else { panic!("expected output") };
    assert!(said.contains("no harness is mounted"), "{said}");
    assert!(said.contains("/harness path/to/harness"), "and it says what to do instead: {said}");
    // Naming a directory works either way, because the questions are about the directory.
    let CommandOutcome::Done(Some(said)) = session.run_command(&format!("/harness {}", harness.display())).await.unwrap() else { panic!("expected output") };
    assert!(said.contains("guardrails.md"), "{said}");
    let CommandOutcome::Done(Some(missing)) = session.run_command("/harness nowhere").await.unwrap() else { panic!("expected output") };
    assert!(missing.contains("no harness at"), "it names the directory it could not read: {missing}");
}

#[tokio::test]
async fn harness_diff_compares_the_mount_against_another_directory() {
    let fixture = fixture([]);
    let harness = write_harness(&fixture.cwd);
    let other = harness.join("../other");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("system-prompt.md"), "You finish the file the task names.\n").unwrap();
    std::fs::write(other.join("memory.md"), "- The second column is the amount.\n").unwrap();
    let mut options = fixture.options();
    options.harness = Some(harness.clone());
    options.trust_override = Some(true);
    let session = CodingSession::open(options).await.unwrap();

    let CommandOutcome::Done(Some(said)) = session.run_command(&format!("/harness diff {}", other.display())).await.unwrap() else { panic!("expected output") };
    assert!(said.contains("+ memory.md [memory]"), "{said}");
    assert!(said.contains("- guardrails.md"), "{said}");
    assert!(said.contains("always-on cost"), "{said}");
}

#[tokio::test]
async fn a_folder_full_of_skills_is_reported_rather_than_printed() {
    let fixture = fixture([]);
    for index in 0..23 {
        let directory = fixture.cwd.join(format!(".tau/skills/skill{index:02}"));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("SKILL.md"), "---\ndescription: One of many\n---\nDo the thing.\n").unwrap();
    }
    let mut options = fixture.options();
    options.trust_override = Some(true);
    let session = CodingSession::open(options).await.unwrap();
    let CommandOutcome::Done(Some(said)) = session.run_command("/resources").await.unwrap() else { panic!("expected output") };
    assert!(said.contains("Skills: 23"), "{said}");
    let rows = said.lines().filter(|line| line.starts_with("- skill")).count();
    assert_eq!(rows, 20, "twenty are shown and the rest are counted, not scrolled past:\n{said}");
    assert!(said.contains("- … and 3 more"), "{said}");
}
#[tokio::test]
async fn a_command_that_takes_nothing_says_so_rather_than_dropping_the_rest() {
    let fixture = fixture([FakeTurn::text("an answer")]);
    let session = fixture.open().await;
    let said = |outcome: CommandOutcome| match outcome {
        CommandOutcome::Done(Some(text)) => text,
        other => panic!("expected a refusal, got {other:?}"),
    };

    // Each of these used to swallow whatever was typed after it and do its usual thing.
    for (typed, name, echo) in [
        ("/new take me back to the tests", "new", "take me back to the tests"),
        ("/quit now please", "quit", "now please"),
        ("/session in detail", "session", "in detail"),
        ("/hotkeys please", "hotkeys", "please"),
    ] {
        let answer = said(session.run_command(typed).await.unwrap());
        assert!(answer.starts_with(&format!("/{name} takes nothing after it")), "{typed}: {answer}");
        assert!(answer.contains(&format!("{echo:?}")), "the words that went unused are named: {answer}");
        assert!(answer.contains("lists the commands and what each takes"), "the refusal says where to look: {answer}");
    }

    // Nothing happened, which is the point: no session switched, no run started, nothing asked.
    assert!(session.messages().is_empty());
    assert!(!session.is_running());

    // An alias is answered under the name that was typed, because that is the word in the prompt.
    assert!(said(session.run_command("/exit now").await.unwrap()).starts_with("/exit takes nothing after it"));

    // The commands that do take something are untouched, including a usage whose only argument is a
    // fixed word, and the bare forms of the commands above.
    assert!(matches!(session.run_command("/context browse").await.unwrap(), CommandOutcome::Frontend(FrontendAction::Open(_))));
    assert!(matches!(session.run_command("/label a point").await.unwrap(), CommandOutcome::Done(Some(_))));
    assert!(matches!(session.run_command("/session").await.unwrap(), CommandOutcome::Done(Some(_))));
    assert!(matches!(session.run_command("/quit").await.unwrap(), CommandOutcome::Frontend(FrontendAction::Quit)));
}

#[tokio::test]
async fn every_command_that_ignores_its_arguments_says_it_takes_none() {
    let fixture = fixture([FakeTurn::text("an answer")]);
    let session = fixture.open().await;
    // The rule and the list are checked against each other rather than against a hand-written set:
    // a command added later that reads its arguments without saying so in its usage is refused here,
    // and that is the pressure that keeps `/help` telling the truth.
    let mut checked = 0;
    for command in BUILTIN_COMMANDS {
        if command.takes_arguments() {
            continue;
        }
        let outcome = session.run_command(&format!("/{} a word", command.name)).await.unwrap();
        let CommandOutcome::Done(Some(text)) = outcome else {
            panic!("/{} accepted an argument it does not advertise: {outcome:?}", command.name);
        };
        assert!(text.starts_with(&format!("/{} takes nothing after it", command.name)), "{text}");
        checked += 1;
    }
    assert!(checked >= 10, "the check found only {checked} commands with no arguments, which is not plausible");
}
