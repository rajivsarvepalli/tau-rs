//! The gate holds back a `write` over a file nobody has seen, and lets through every one where the
//! conversation already has the bytes — including the cases that only a reading of the conversation
//! itself can get right: a session saved and re-opened, a branch nobody is on, a command the person
//! ran.
//
// The pattern these tests assert on is what a model is left holding after a refusal, which is easier
// to read with `unwrap` in the setup than with a `?` on every line. Every other integration test in
// this repository makes the same trade.
#![allow(clippy::unwrap_used)]

use serde_json::json;
use tau_agent::session::EntryKind;
use tau_coding::commands::CommandOutcome;
use tau_coding::extensions::prelude::AgentMessage;
use tau_coding::session::SessionTarget;
use tau_coding::testing::ScriptedSession;
use tau_coding::testing::fake::FakeTurn;

use tau_ext_seen_before_write::extension;

const REAL: &str = "what was really there\n";

/// Move a file's modification time a second into the future, so that a comparison of milliseconds is
/// decided by the test rather than by the clock.
///
/// The guard compares the file's mtime, truncated to milliseconds, with the timestamp of the reading
/// that covered it. On a filesystem whose modification time is coarser than a millisecond, a write that
/// happened *after* the reading can carry a stamped time *earlier* than the reading's, and then
/// "unchanged" is all the guard can see. That is how
/// `a_file_that_changed_after_it_was_read_is_not_the_file_that_was_read` failed on a Linux runner while
/// passing on every machine that ran it first: the test was asking the clock which of two things came
/// first, and the clock had not been told.
fn written_after_reading(path: &std::path::Path) {
    let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(1)).unwrap();
}

#[tokio::test]
async fn a_file_nobody_has_seen_cannot_be_written_over() {
    let scripted = session([FakeTurn::tool_call("write", json!({"path": "notes.md", "content": "guessed\n"})), FakeTurn::text("done")]).await;
    std::fs::write(scripted.cwd.join("notes.md"), REAL).unwrap();

    scripted.ask("rewrite the notes").await.unwrap();
    assert_eq!(std::fs::read_to_string(scripted.cwd.join("notes.md")).unwrap(), REAL, "the guess was written over the file");
    let (refusal, is_error) = &scripted.tool_results()[0];
    assert!(is_error, "a held-back write must not look like it ran: {refusal}");
    assert!(refusal.contains("have not been shown in this conversation"), "{refusal}");
    // The reason says what to do, because a model that is only refused will guess again.
    assert!(refusal.contains("Read it first") && refusal.contains("`edit`"), "{refusal}");
}

#[tokio::test]
async fn a_file_the_conversation_read_can_be_written_over() {
    let scripted = session([
        FakeTurn::tool_call("read", json!({"path": "notes.md"})),
        FakeTurn::tool_call("write", json!({"path": "notes.md", "content": "rewritten\n"})),
        FakeTurn::text("done"),
    ])
    .await;
    std::fs::write(scripted.cwd.join("notes.md"), REAL).unwrap();

    scripted.ask("rewrite the notes").await.unwrap();
    let results = scripted.tool_results();
    assert!(!results[1].1, "a read file was held back: {results:?}");
    assert_eq!(std::fs::read_to_string(scripted.cwd.join("notes.md")).unwrap(), "rewritten\n");
}

#[tokio::test]
async fn the_same_file_spelled_another_way_is_still_the_same_file() {
    // The reading says `notes.md` and the write says `./notes.md`. Compared as strings these are two
    // files, and a guard that holds back writes the model had every right to make is a guard that
    // gets uninstalled.
    let scripted = session([
        FakeTurn::tool_call("read", json!({"path": "notes.md"})),
        FakeTurn::tool_call("write", json!({"path": "./notes.md", "content": "rewritten\n"})),
        FakeTurn::text("done"),
    ])
    .await;
    std::fs::write(scripted.cwd.join("notes.md"), REAL).unwrap();

    scripted.ask("rewrite the notes").await.unwrap();
    let results = scripted.tool_results();
    assert!(!results[1].1, "one file, spelled two ways, was two files: {results:?}");
}

#[tokio::test]
async fn a_read_that_stopped_short_is_not_a_read_of_the_file() {
    let scripted = session([
        FakeTurn::tool_call("read", json!({"path": "long.md", "limit": 2})),
        FakeTurn::tool_call("write", json!({"path": "long.md", "content": "guessed\n"})),
        FakeTurn::text("done"),
    ])
    .await;
    std::fs::write(scripted.cwd.join("long.md"), "one\ntwo\nthree\nfour\nfive\n").unwrap();

    scripted.ask("rewrite the whole file").await.unwrap();
    assert_eq!(std::fs::read_to_string(scripted.cwd.join("long.md")).unwrap(), "one\ntwo\nthree\nfour\nfive\n", "the unseen tail was overwritten");
    assert!(scripted.tool_results()[1].0.contains("only in part"), "{:?}", scripted.tool_results()[1]);
}

#[tokio::test]
async fn a_file_that_changed_after_it_was_read_is_not_the_file_that_was_read() {
    let scripted = session([
        FakeTurn::tool_call("read", json!({"path": "notes.md"})),
        FakeTurn::text("read it"),
        FakeTurn::tool_call("write", json!({"path": "notes.md", "content": "from the old picture\n"})),
        FakeTurn::text("done"),
    ])
    .await;
    std::fs::write(scripted.cwd.join("notes.md"), REAL).unwrap();
    scripted.ask("read the notes").await.unwrap();

    // The person's editor saves over the reading between the two turns. What the model has is a
    // picture of a file that no longer exists, which is the case a file name in the conversation
    // cannot tell anything about.
    std::fs::write(scripted.cwd.join("notes.md"), "someone else changed it\n").unwrap();
    written_after_reading(&scripted.cwd.join("notes.md"));
    scripted.ask("now write it").await.unwrap();

    let results = scripted.tool_results();
    assert_eq!(results.len(), 2, "{results:?}");
    assert!(results[1].1, "a write over a stale reading ran: {:?}", results[1].0);
    assert!(results[1].0.contains("changed since"), "{:?}", results[1].0);
    assert_eq!(std::fs::read_to_string(scripted.cwd.join("notes.md")).unwrap(), "someone else changed it\n");
}

#[tokio::test]
async fn a_new_file_is_what_write_is_for() {
    let scripted = session([FakeTurn::tool_call("write", json!({"path": "brand-new.md", "content": "hello\n"})), FakeTurn::text("done")]).await;

    scripted.ask("make a new file").await.unwrap();
    assert_eq!(std::fs::read_to_string(scripted.cwd.join("brand-new.md")).unwrap(), "hello\n", "{:?}", scripted.tool_results());
    assert!(!scripted.tool_results()[0].1);
}

#[tokio::test]
async fn an_empty_file_holds_nothing_a_write_could_lose() {
    let scripted = session([FakeTurn::tool_call("write", json!({"path": "empty.md", "content": "filled\n"})), FakeTurn::text("done")]).await;
    std::fs::write(scripted.cwd.join("empty.md"), "").unwrap();

    scripted.ask("fill it in").await.unwrap();
    assert_eq!(std::fs::read_to_string(scripted.cwd.join("empty.md")).unwrap(), "filled\n", "{:?}", scripted.tool_results());
}

#[tokio::test]
async fn a_file_shown_by_a_command_the_person_ran_counts_as_shown() {
    // The rule is about what the model was given, not about which tool gave it. A `!cat` puts the
    // bytes in front of the model exactly as a `read` does.
    let scripted = session([FakeTurn::tool_call("write", json!({"path": "notes.md", "content": "rewritten\n"})), FakeTurn::text("done")]).await;
    std::fs::write(scripted.cwd.join("notes.md"), REAL).unwrap();
    let run = scripted.session.run_terminal_command("cat notes.md", true).await.unwrap();
    assert!(run.output.contains(REAL.trim()), "{run:?}");

    scripted.ask("rewrite the notes").await.unwrap();
    let results = scripted.tool_results();
    assert!(!results[0].1, "a file the person showed by hand was held back: {results:?}");
    assert_eq!(std::fs::read_to_string(scripted.cwd.join("notes.md")).unwrap(), "rewritten\n");
}

#[tokio::test]
async fn a_command_kept_out_of_the_conversation_shows_nothing() {
    // `!!` is the spelling for "do not tell the model". What the model never got cannot have been
    // shown to it, however much the person saw.
    let scripted = session([FakeTurn::tool_call("write", json!({"path": "notes.md", "content": "guessed\n"})), FakeTurn::text("done")]).await;
    std::fs::write(scripted.cwd.join("notes.md"), REAL).unwrap();
    scripted.session.run_terminal_command("cat notes.md", false).await.unwrap();

    scripted.ask("rewrite the notes").await.unwrap();
    assert!(scripted.tool_results()[0].1, "a hidden command let a blind write through");
    assert_eq!(std::fs::read_to_string(scripted.cwd.join("notes.md")).unwrap(), REAL);
}

#[tokio::test]
async fn a_file_the_conversation_wrote_is_a_file_it_knows() {
    // The model supplied the text, so the file is as known as it can be, and a second write of it in
    // the same conversation is not a guess.
    let scripted = session([
        FakeTurn::tool_call("write", json!({"path": "draft.md", "content": "first\n"})),
        FakeTurn::tool_call("write", json!({"path": "draft.md", "content": "second\n"})),
        FakeTurn::text("done"),
    ])
    .await;
    scripted.ask("start a draft, then improve it").await.unwrap();

    let results = scripted.tool_results();
    assert_eq!(results.len(), 2, "{results:?}");
    assert!(!results[0].1 && !results[1].1, "a write of the model's own text was held back: {results:?}");
    assert_eq!(std::fs::read_to_string(scripted.cwd.join("draft.md")).unwrap(), "second\n");
}

#[tokio::test]
async fn an_older_session_resumes_knowing_what_it_was_shown() {
    // The answer is read out of the conversation, so a session saved and re-opened still knows what
    // it was shown. Nothing is kept in memory that a restart could forget and a gate then believe.
    let scripted = session([FakeTurn::tool_call("read", json!({"path": "notes.md"})), FakeTurn::text("read it")]).await;
    std::fs::write(scripted.cwd.join("notes.md"), REAL).unwrap();
    scripted.ask("read the notes").await.unwrap();
    let file = scripted.session.session_file().expect("the session is saved").clone();

    let later = ScriptedSession::open_with(
        vec![FakeTurn::tool_call("write", json!({"path": "notes.md", "content": "rewritten\n"})), FakeTurn::text("done")],
        |options| {
            options.target = SessionTarget::File(file.clone());
            options.extensions = vec![extension()];
        },
    )
    .await
    .unwrap();
    later.ask("now rewrite it").await.unwrap();
    let results = later.tool_results();
    assert!(!results[0].1, "the resumed session had to re-read a file it had read: {:?}", results[0].0);
    assert_eq!(std::fs::read_to_string(scripted.cwd.join("notes.md")).unwrap(), "rewritten\n");
}

#[tokio::test]
async fn a_reading_the_person_came_back_from_does_not_open_the_file() {
    // A branch that was abandoned is not part of the conversation any more, so what was shown on it
    // is not knowledge the model has. This is the case that a remembered list of paths would get
    // wrong in the other direction, and get it wrong quietly.
    let scripted = session([
        FakeTurn::tool_call("read", json!({"path": "notes.md"})),
        FakeTurn::text("read it"),
        FakeTurn::tool_call("write", json!({"path": "notes.md", "content": "guessed\n"})),
        FakeTurn::text("done"),
    ])
    .await;
    std::fs::write(scripted.cwd.join("notes.md"), REAL).unwrap();
    scripted.ask("read the notes").await.unwrap();

    // Go back to the prompt that asked for the reading, so the reading and its answer are left on a
    // branch nothing is on. Only a message the model was asked about is a place the conversation can
    // come back to, which is what `/tree` offers and this test has to pick as carefully.
    let prompt = scripted
        .session
        .state()
        .path
        .iter()
        .find(|entry| matches!(&entry.kind, EntryKind::Message { message } if matches!(&**message, AgentMessage::User(_))))
        .cloned()
        .expect("the session has a prompt to go back to");
    scripted.session.branch_to(&prompt.id, false, None, false).await.unwrap();

    scripted.ask("now write it").await.unwrap();
    // The refusal is the *unseen* one, not the *changed* one. From the conversation's point of view
    // the reading never happened at all, which is the whole reason the answer is read out of it.
    let results = scripted.tool_results();
    assert_eq!(results.len(), 1, "the abandoned reading is still being counted: {results:?}");
    assert!(results[0].1, "a write ran on the knowledge of an abandoned branch: {results:?}");
    assert!(results[0].0.contains("have not been shown"), "{:?}", results[0].0);
    assert_eq!(std::fs::read_to_string(scripted.cwd.join("notes.md")).unwrap(), REAL);
}

#[tokio::test]
async fn seen_lists_what_the_conversation_has_been_shown() {
    let scripted = session([FakeTurn::tool_call("read", json!({"path": "notes.md"})), FakeTurn::text("read it")]).await;
    std::fs::write(scripted.cwd.join("notes.md"), REAL).unwrap();
    std::fs::write(scripted.cwd.join("other.md"), "never shown\n").unwrap();
    scripted.ask("read the notes").await.unwrap();

    let answer = run(&scripted, "/seen notes.md other.md gone.md").await;
    assert!(answer.contains("notes.md: shown in full, unchanged"), "{answer}");
    assert!(answer.contains("other.md: not shown"), "{answer}");
    assert!(answer.contains("gone.md: not there"), "{answer}");

    // With no argument it answers about the files in the conversation, which is the question a
    // person has just after a write was held back.
    let answer = run(&scripted, "/seen").await;
    assert!(answer.contains("notes.md"), "{answer}");
    assert!(!answer.contains("other.md"), "a file nobody read should not be in the list: {answer}");
}

/// A session in a temporary project, with this extension installed.
async fn session(turns: impl IntoIterator<Item = FakeTurn>) -> ScriptedSession {
    ScriptedSession::open(turns.into_iter().collect(), vec![extension()]).await.unwrap()
}

/// The text a command answered with.
async fn run(scripted: &ScriptedSession, command: &str) -> String {
    match scripted.session.run_command(command).await.unwrap() {
        CommandOutcome::Done(Some(answer)) => answer,
        other => panic!("{command} answered {other:?}"),
    }
}
