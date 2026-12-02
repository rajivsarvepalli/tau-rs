//! The command end to end: what it writes, what it refuses to overwrite, and what it says when the
//! session has nothing to hand on.
//!
#![allow(clippy::unwrap_used)]

use tau_coding::commands::CommandOutcome;
use tau_coding::testing::ScriptedSession;
use tau_coding::testing::fake::FakeTurn;

use tau_ext_handoff::extension;

#[tokio::test]
async fn a_session_writes_out_what_it_was_asked_and_what_it_changed() {
    let scripted = scripted(vec![
        FakeTurn::tool_call("edit", serde_json::json!({"path": "src/gateway/retry.py", "edits": [{"oldText": "a", "newText": "b"}]})),
        FakeTurn::tool_call("write", serde_json::json!({"path": "tests/test_retry.py", "content": "def test_twice():\n    assert True\n"})),
        FakeTurn::text("The double charge is the `finally` block re-sending a capture that already succeeded."),
    ])
    .await;
    std::fs::create_dir_all(scripted.cwd.join("src/gateway")).unwrap();
    std::fs::write(scripted.cwd.join("src/gateway/retry.py"), "b").unwrap();
    scripted.ask("the retry loop charges twice after a 502; find it").await.unwrap();

    let answer = run(&scripted, "/handoff").await;
    assert!(answer.contains("HANDOFF.md"), "{answer}");
    let handoff = std::fs::read_to_string(scripted.cwd.join("HANDOFF.md")).unwrap();

    // Each part of it is something the record says, not something invented for the file.
    assert!(handoff.starts_with("# Handoff from a Tau session"), "{handoff}");
    assert!(handoff.contains("> the retry loop charges twice after a 502; find it"), "{handoff}");
    assert!(handoff.contains("- edit `src/gateway/retry.py`"), "{handoff}");
    assert!(handoff.contains("- write `tests/test_retry.py`"), "{handoff}");
    assert!(handoff.contains("`finally` block re-sending"), "{handoff}");
    // The order is the order they were touched, which is a fact the record has.
    assert!(handoff.find("retry.py").unwrap() < handoff.find("test_retry.py").unwrap(), "{handoff}");
    assert!(handoff.contains("read HANDOFF.md in this project and carry on"), "{handoff}");
}

#[tokio::test]
async fn a_file_somebody_else_wrote_is_not_touched() {
    // A handoff file is exactly the kind of file that may already have real notes in it, and the
    // second-most-annoying thing a tool can do is overwrite a person's file on the way to helping.
    let scripted = scripted(vec![FakeTurn::text("done")]).await;
    std::fs::write(scripted.cwd.join("HANDOFF.md"), "# My own notes\n\nDo not lose these.\n").unwrap();

    let answer = run(&scripted, "/handoff").await;
    assert!(answer.contains("already exists") && answer.contains("nothing was changed"), "{answer}");
    assert_eq!(std::fs::read_to_string(scripted.cwd.join("HANDOFF.md")).unwrap(), "# My own notes\n\nDo not lose these.\n");
    // And it says how to go elsewhere rather than leaving the person to guess.
    assert!(answer.contains("/handoff <other-name>"), "{answer}");
}

#[tokio::test]
async fn writing_it_twice_replaces_the_first_one() {
    let scripted = scripted(vec![FakeTurn::text("first"), FakeTurn::text("second")]).await;
    scripted.ask("one").await.unwrap();
    run(&scripted, "/handoff").await;
    let first = std::fs::read_to_string(scripted.cwd.join("HANDOFF.md")).unwrap();

    scripted.ask("two").await.unwrap();
    let answer = run(&scripted, "/handoff").await;
    assert!(answer.contains("Wrote"), "the second write should have gone ahead: {answer}");
    let second = std::fs::read_to_string(scripted.cwd.join("HANDOFF.md")).unwrap();
    // The closing is the newest thing the model said; the ask stays the one the session was opened
    // with, because a hand-off that forgot the original question would be answering a different task.
    assert!(second.contains("second") && !second.contains("first"), "the file still says the first thing: {second}");
    assert!(first.contains("first") && !first.contains("second"), "{first}");
    assert!(second.contains("> one") && first.contains("> one"), "both should still name the original ask");
}

#[tokio::test]
async fn a_name_other_way_and_a_folder_are_both_taken_seriously() {
    let scripted = scripted(vec![FakeTurn::text("carried on")]).await;
    scripted.ask("anything").await.unwrap();

    let answer = run(&scripted, "/handoff notes/handoff-2026-12-02.md").await;
    assert!(answer.contains("notes/handoff-2026-12-02.md"), "{answer}");
    let written = std::fs::read_to_string(scripted.cwd.join("notes/handoff-2026-12-02.md")).unwrap();
    assert!(written.contains("# Handoff from a Tau session"), "{written}");

    // A name with spaces in it is one argument in a command line and two words in the shell's grammar;
    // this joins them with a dash rather than inventing a quoting rule for a file name.
    let answer = run(&scripted, "/handoff my hand off.md").await;
    assert!(answer.contains("my-hand-off.md"), "{answer}");
    assert!(scripted.cwd.join("my-hand-off.md").exists(), "{answer}");
}

#[tokio::test]
async fn a_session_that_has_done_nothing_says_that_in_the_file() {
    // The sections are the point of a hand-off. A file that quietly omits them reads as "nothing
    // changed", which is a claim the session is not entitled to make about a person's project.
    let scripted = scripted(vec![FakeTurn::text("ok")]).await;
    run(&scripted, "/handoff").await;
    let handoff = std::fs::read_to_string(scripted.cwd.join("HANDOFF.md")).unwrap();
    assert!(handoff.contains("(no files were changed)"), "{handoff}");
    assert!(handoff.contains("(the session said nothing yet)"), "{handoff}");
}

/// A session with this extension installed.
async fn scripted(turns: Vec<FakeTurn>) -> ScriptedSession {
    ScriptedSession::open(turns, vec![extension()]).await.unwrap()
}

/// The text a command answered with.
async fn run(scripted: &ScriptedSession, command: &str) -> String {
    match scripted.session.run_command(command).await.unwrap() {
        CommandOutcome::Done(Some(answer)) => answer,
        other => panic!("{command} answered {other:?}"),
    }
}
