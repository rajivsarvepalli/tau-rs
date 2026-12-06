//! `/later`: a prompt handed in now, run when the session is quiet, and still there afterwards.

use super::*;
use crate::commands::{CommandOutcome, help_text};
use crate::session::PromptOptions;

/// The text of every user message, oldest first — what was actually asked of the model.
fn asked(session: &CodingSession) -> Vec<String> {
    session.messages().iter().filter_map(|message| message.as_user()).map(|message| message.text()).collect()
}

/// Run a command that answers with text, and hand back the text.
fn said(outcome: CommandOutcome) -> String {
    match outcome {
        CommandOutcome::Done(Some(text)) => text,
        other => panic!("expected output, got {other:?}"),
    }
}

#[tokio::test]
async fn a_queued_prompt_runs_when_the_session_settles() {
    let fixture = fixture([FakeTurn::text("the first answer"), FakeTurn::text("the queued answer")]);
    let session = fixture.open().await;
    let mut events = session.subscribe();

    // Handing a prompt in starts nothing: the answer says where it went and how many wait.
    let queued = said(session.run_command("/later check the flaky test").await.unwrap());
    assert!(queued.contains("Queued to run when this session is quiet"), "{queued}");
    assert!(queued.contains("check the flaky test"), "{queued}");
    assert_eq!(session.later().len(), 1);
    assert_eq!(roles(&session), Vec::<&str>::new(), "nothing was asked of the model");

    // An ordinary run: it settles, and the queued prompt runs after it rather than with it.
    assert_eq!(session.prompt("question one", PromptOptions::default()).await.unwrap(), PromptOutcome::Started);
    events.until_settled().await;
    events.until_settled().await;

    assert_eq!(asked(&session), ["question one", "check the flaky test"], "the queue drained into its own run");
    assert!(!session.has_later(), "and it is off the queue once it has run");
    assert!(
        session.messages().iter().filter_map(|message| message.as_assistant()).any(|answer| answer.text() == "the queued answer"),
        "the queued prompt got its own answer"
    );
}

#[tokio::test]
async fn the_queue_drains_in_order_and_each_prompt_is_its_own_run() {
    let fixture = fixture([
        FakeTurn::text("the first answer"),
        FakeTurn::text("an answer to the first queued prompt"),
        FakeTurn::text("an answer to the second queued prompt"),
    ]);
    let session = fixture.open().await;
    let mut events = session.subscribe();
    session.run_command("/later sweep the tests").await.unwrap();
    session.run_command("/later tidy the docs").await.unwrap();
    assert_eq!(session.later().len(), 2);

    assert_eq!(session.prompt("question one", PromptOptions::default()).await.unwrap(), PromptOutcome::Started);
    // The run the person asked for, then one run per queued prompt: a settle spends one prompt and
    // the run it starts settles in turn, so the queue drains in order rather than as one batch.
    events.until_settled().await;
    events.until_settled().await;
    events.until_settled().await;

    assert_eq!(asked(&session), ["question one", "sweep the tests", "tidy the docs"], "oldest first");
    assert_eq!(
        roles(&session),
        ["user", "assistant", "user", "assistant", "user", "assistant"],
        "three runs, three questions, three answers — not one message with all of them in it"
    );
    assert!(!session.has_later());
}

#[tokio::test]
async fn an_interrupted_run_leaves_the_queue_alone() {
    let fixture = fixture([FakeTurn::text("never reached"), FakeTurn::text("would be the queued answer")]);
    let session = fixture.open().await;
    let mut events = session.subscribe();
    session.run_command("/later check the flaky test").await.unwrap();

    assert_eq!(session.prompt("question one", PromptOptions::default()).await.unwrap(), PromptOutcome::Started);
    // Stop is stop: what is queued is the person's to keep until a settle that was not forced.
    session.cancel();
    events.until_settled().await;

    assert_eq!(session.later().len(), 1, "the queue was not spent by an interrupt");
    assert_eq!(asked(&session), ["question one"], "and nothing else was asked");
}

#[tokio::test]
async fn a_queued_prompt_survives_the_session_closing() {
    let fixture = fixture([FakeTurn::text("an answer")]);
    let session = fixture.open().await;
    session.run_command("/later check the flaky test").await.unwrap();
    assert!(session.custom_data("later").last().is_some(), "the queue is written to the session file");
    let id = session.session_id();
    session.close().await.unwrap();

    // Reopening the same file finds the queue where it was left, and says so rather than running it:
    // a session opened to look at something else must not start a run nobody asked for.
    let mut options = fixture.options();
    options.target = SessionTarget::Resume(id);
    let back = CodingSession::open(options).await.unwrap();
    assert_eq!(back.later().iter().map(|prompt| prompt.text.as_str()).collect::<Vec<_>>(), ["check the flaky test"]);
    assert!(!back.is_running(), "nothing was started by the resume");
    let list = said(back.run_command("/later").await.unwrap());
    assert!(list.contains("Waiting to run when this session is quiet (1)"), "{list}");
    assert!(list.contains("check the flaky test"), "{list}");

    // `/later run` is how the person says *now*.
    let mut events = back.subscribe();
    let started = said(back.run_command("/later run").await.unwrap());
    assert!(started.starts_with("Starting what you queued"), "{started}");
    events.until_settled().await;
    assert_eq!(asked(&back), ["check the flaky test"], "the resumed session ran what its file held");
    assert!(!back.has_later());
}

#[tokio::test]
async fn clearing_and_the_numbers_are_answered_plainly() {
    let fixture = fixture([FakeTurn::text("an answer")]);
    let session = fixture.open().await;

    assert!(said(session.run_command("/later").await.unwrap()).starts_with("Nothing is queued"), "an empty queue says so");
    assert!(said(session.run_command("/later clear").await.unwrap()) == "Nothing was queued.");

    session.run_command("/later first thing").await.unwrap();
    session.run_command("/later second thing").await.unwrap();
    let list = said(session.run_command("/later").await.unwrap());
    assert!(list.contains("1. \"first thing\"") && list.contains("2. \"second thing\""), "numbered, oldest first:\n{list}");

    // A number nobody has is refused, and the queue is untouched by being asked.
    let beyond = said(session.run_command("/later run 5").await.unwrap());
    assert!(beyond.contains("There are 2 prompts queued, so /later run 5 is none of them"), "{beyond}");
    assert_eq!(session.later().len(), 2);

    assert_eq!(said(session.run_command("/later clear").await.unwrap()), "Dropped 2 queued prompts.");
    assert!(!session.has_later());
}

#[tokio::test]
async fn a_prompt_that_begins_with_the_word_run_is_still_a_prompt() {
    let fixture = fixture([FakeTurn::text("an answer")]);
    let session = fixture.open().await;

    // `run` and `clear` are only read as commands when they stand alone or carry a number, because
    // the commonest thing people queue is an instruction that starts with a verb.
    let queued = said(session.run_command("/later run the tests before merging").await.unwrap());
    assert!(queued.contains("run the tests before merging"), "{queued}");
    assert_eq!(session.later().iter().map(|prompt| prompt.text.as_str()).collect::<Vec<_>>(), ["run the tests before merging"]);
    assert!(!session.is_running(), "and nothing was started by it");

    session.run_command("/later clear the cache is not a command either").await.unwrap();
    assert_eq!(session.later().len(), 2);
}

#[tokio::test]
async fn the_queue_shows_in_session_and_help() {
    let fixture = fixture([FakeTurn::text("an answer")]);
    let session = fixture.open().await;
    assert!(!session.status_text().contains("Queued to run"), "a session with nothing waiting does not mention it");

    session.run_command("/later check the flaky test").await.unwrap();
    let status = session.status_text();
    assert!(status.contains("Queued to run when this session is quiet: 1 prompt"), "{status}");
    session.run_command("/later and the docs").await.unwrap();
    assert!(session.status_text().contains("quiet: 2 prompts"), "the count follows the queue");

    assert!(help_text(&[]).contains("/later [prompt|run [n]|clear]"), "it is listed with the other commands");
    // A command that exists is never answered with a suggestion for another one.
    assert!(matches!(session.run_command("/later").await.unwrap(), CommandOutcome::Done(Some(_))));
    assert!(session.is_command("/later"));
}
