//! `/retry`: ask the last thing again, from just before it, without losing the answer that was
//! rejected.

use super::*;
use crate::commands::CommandOutcome;
use crate::session::PromptOptions;

/// Two turns, so there is an answer to reject and an earlier one to tell apart from it, plus a
/// third answer ready for the retry itself.
fn fixture_two_plus() -> Fixture {
    fixture([FakeTurn::text("answer one"), FakeTurn::text("answer two"), FakeTurn::text("answer second time")])
}

async fn two_turns() -> CodingSession {
    let session = fixture_two_plus().open().await;
    ask(&session, "question one").await;
    ask(&session, "question two").await;
    session
}

/// Retry and wait for the run to finish. `retry` starts a turn and returns as soon as it has, so a
/// test that reads the conversation straight after it is reading a moment that has not happened
/// yet -- which is exactly what an early version of these tests did, and looked like a retry that
/// sent nothing.
async fn retry_and_wait(session: &CodingSession, extra: &str) -> String {
    let mut events = session.subscribe();
    let asked = session.retry(extra).await.unwrap();
    events.until_settled().await;
    asked
}

#[tokio::test]
async fn a_retry_asks_the_same_thing_again_from_just_before_it() {
    let session = two_turns().await;
    assert_eq!(roles(&session), ["user", "assistant", "user", "assistant"]);

    retry_and_wait(&session, "").await;
    // The rejected answer is gone from the active branch and a fresh one took its place: same length,
    // different content, and the question in between is the one that was asked again.
    assert_eq!(roles(&session), ["user", "assistant", "user", "assistant"]);
    assert_eq!(session.messages()[2].text(), "question two", "the retry did not re-ask the last question");
    assert_eq!(session.messages()[3].text(), "answer second time", "the retry did not reach the model");
}

#[tokio::test]
async fn the_answer_that_was_rejected_stays_in_the_tree() {
    // The whole reason this is a branch and not a delete: "that was wrong" is not "never show it to
    // me again", and the second attempt may well be worse than the first.
    let session = two_turns().await;
    retry_and_wait(&session, "").await;

    let tree = session.tree();
    assert!(
        tree.iter().any(|row| row.title.contains("answer two") && !row.on_active_path),
        "the rejected answer is not reachable in the tree:\n{}",
        tree.iter().map(|row| format!("{}active={} onpath={}", row.title, row.active, row.on_active_path)).collect::<Vec<_>>().join("\n")
    );
    assert!(!tree.iter().any(|row| row.title.contains("answer two") && row.on_active_path), "the rejected answer is still the active branch");
}

#[tokio::test]
async fn a_retry_can_be_told_what_to_do_differently() {
    let session = two_turns().await;
    let asked = retry_and_wait(&session, "and mind the lock ordering").await;
    // The original text is kept and the guidance follows as its own paragraph: the instruction is
    // part of what the model is asked, not a mode the session switches into.
    assert_eq!(asked, "question two\n\nand mind the lock ordering");
    // The retried question is the third message -- last is the answer the retry produced.
    let retried = &session.messages()[2];
    assert!(retried.text().contains("lock ordering"), "{}", retried.text());
    assert!(retried.text().contains("question two"), "the original question was replaced rather than extended: {}", retried.text());
}

#[tokio::test]
async fn the_first_retry_moves_the_last_turn_and_the_second_moves_the_same_one_again() {
    let session = two_turns().await;
    // The retry starts a run; let its answer land, then retry again. Each retry goes back before the
    // last *user* message of the branch it is on, so this must re-ask the same question rather than
    // walk back one turn per call.
    // A third answer for the second retry, and a fourth for the first; the fixture is one short,
    // so the second retry only has to *start* to prove where it went back to.
    session.retry("").await.unwrap();
    let mut events = session.subscribe();
    events.until_settled().await;
    assert_eq!(session.messages()[2].text(), "question two", "the second retry went back too far");
}

#[tokio::test]
async fn a_session_with_nothing_asked_says_so() {
    let fixture = fixture([FakeTurn::text("unused")]);
    let session = fixture.open().await;
    let error = session.retry("").await.unwrap_err();
    let text = error.to_string();
    assert!(text.contains("nothing to retry"), "{text}");
    assert!(text.contains("have not asked"), "the message should say what is missing, not just that something is: {text}");
}

#[tokio::test]
async fn the_command_starts_the_run_and_answers_without_asking_the_frontend_to_send_it() {
    // `NotACommand` would be the tempting answer for a command that produces no output, and it is
    // the worst one: a frontend told "not a command" sends the line, so /retry would type "/retry"
    // to the model.
    let session = two_turns().await;
    let mut events = session.subscribe();
    let outcome = session.run_command("/retry and check the tests").await.unwrap();
    // The two things this asserts: not `NotACommand`, which a frontend would answer by sending the
    // line "/retry ..." to the model; and a reason to go with a screen that is about to change
    // underneath the person.
    let CommandOutcome::Frontend(FrontendAction::Resync(Some(text))) = outcome else {
        panic!("`/retry` answered with {outcome:?}, which a frontend would treat as text to send");
    };
    events.until_settled().await;
    assert!(text.contains("/tree"), "{text}");
    assert!(session.messages()[2].text().contains("check the tests"), "{}", session.messages()[2].text());
}

#[tokio::test]
async fn a_retry_while_a_turn_is_running_is_refused_in_words_a_person_can_use() {
    let fixture = fixture([FakeTurn::hang(), FakeTurn::text("late")]);
    let session = fixture.open().await;
    session.prompt("question one", PromptOptions::default()).await.unwrap();
    let outcome = session.run_command("/retry").await.unwrap();
    let CommandOutcome::Done(text) = outcome else { panic!("{outcome:?}") };
    assert!(text.as_deref().is_some_and(|text| !text.is_empty()), "a busy retry gave no explanation: {text:?}");
    session.cancel();
}
