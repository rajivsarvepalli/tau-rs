//! The extension end to end: a session opened in a repository is told about it, and a session
//! opened anywhere else is not.
//
// These tests set up real repositories, which is a great deal of `unwrap` before the thing being
// asserted on. The house style for a file under `tests/` is to allow it there: clippy's
// allow-unwrap-in-tests covers `#[cfg(test)]` code, not a separate test target.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use tau_coding::commands::CommandOutcome;
use tau_coding::testing::ScriptedSession;
use tau_coding::testing::fake::FakeTurn;
use tau_ext_git_context::GitContext;

/// The text a command answered with, or none.
async fn command(session: &tau_coding::CodingSession, text: &str) -> String {
    match session.run_command(text).await.unwrap() {
        CommandOutcome::Done(Some(answer)) => answer,
        CommandOutcome::Done(None) => panic!("{text} answered nothing"),
        other => panic!("{text} did something this test does not know: {other:?}"),
    }
}

#[tokio::test]
async fn a_session_in_a_repository_is_told_which_branch_it_is_on() {
    let session = ScriptedSession::open(vec![FakeTurn::text("done")], vec![Arc::new(GitContext)]).await.unwrap();
    git(&session.cwd, &["init", "-q", "-b", "retry-helper"]);
    git(&session.cwd, &["config", "user.email", "tau@example.invalid"]);
    git(&session.cwd, &["config", "user.name", "Tau"]);
    std::fs::write(session.cwd.join("README.md"), "# a project\n").unwrap();
    git(&session.cwd, &["add", "-A"]);
    git(&session.cwd, &["commit", "-qm", "The first commit"]);
    std::fs::write(session.cwd.join("README.md"), "# a changed project\n").unwrap();

    // The section is gathered while the session opens, so a session already running does not know
    // about a repository made after it: `/reload` is how it asks again. That is the same rule as
    // the project's own instructions, and the test follows it rather than pretending otherwise.
    session.session.reload().await.unwrap();
    let prompt = session.session.system_prompt();
    assert!(prompt.text.contains("branch retry-helper"), "{}", prompt.text);
    assert!(prompt.text.contains("changed, not staged 1 file: README.md"), "{}", prompt.text);
    // `/system` says where a section came from, so a person can find out who told the model this.
    // `/system` shows where each part of the prompt came from, so a person can find out who told
    // the model this.
    assert!(prompt.sources.iter().any(|source| source.source.contains("git-context")), "{:?}", prompt.sources);

    // And the model is asked to keep its hands off the branch.
    let answer = session.ask("what do you know about this repository?").await.unwrap();
    assert!(!answer.is_empty(), "the run ended before it settled");
}

#[tokio::test]
async fn a_session_outside_a_repository_is_told_nothing_about_one() {
    let session = ScriptedSession::open(vec![FakeTurn::text("done")], vec![Arc::new(GitContext)]).await.unwrap();
    // The harness's directory is a temporary one, and no Git repository is above it. If that ever
    // changes, this test would say so by failing here rather than by passing for the wrong reason.
    session.session.reload().await.unwrap();
    let prompt = session.session.system_prompt();
    assert!(!prompt.text.contains("This project is a Git repository"), "{}", prompt.text);

    // `/git` still answers, and answers plainly: the question was asked, and "no" is the answer.
    let answer = command(&session.session, "/git").await;
    assert!(answer.contains("not inside a Git repository"), "{answer}");
}

#[tokio::test]
async fn the_command_says_the_same_thing_the_model_was_told() {
    let session = ScriptedSession::open(vec![FakeTurn::text("done")], vec![Arc::new(GitContext)]).await.unwrap();
    git(&session.cwd, &["init", "-q", "-b", "main"]);
    git(&session.cwd, &["config", "user.email", "tau@example.invalid"]);
    git(&session.cwd, &["config", "user.name", "Tau"]);
    std::fs::write(session.cwd.join("notes.md"), "one\n").unwrap();
    git(&session.cwd, &["add", "-A"]);
    git(&session.cwd, &["commit", "-qm", "Notes"]);

    session.session.reload().await.unwrap();
    let told = session.session.system_prompt().text;
    let shown = command(&session.session, "/git").await;
    // The lines the model saw are the lines the person reads, so an answer about "the repository"
    // cannot quietly differ depending on who asked.
    for line in ["branch main", "staged 0", "notes.md"].iter().filter(|needle| told.contains(**needle)) {
        assert!(shown.contains(line), "the model was told {line:?} and the person was not:\n{told}\n----\n{shown}");
    }
    assert!(shown.contains("branch main"), "{shown}");
}

#[tokio::test]
async fn a_diff_shown_to_the_person_is_not_shown_to_the_model() {
    let session = ScriptedSession::open(vec![FakeTurn::text("done")], vec![Arc::new(GitContext)]).await.unwrap();
    git(&session.cwd, &["init", "-q", "-b", "main"]);
    git(&session.cwd, &["config", "user.email", "tau@example.invalid"]);
    git(&session.cwd, &["config", "user.name", "Tau"]);
    std::fs::write(session.cwd.join("notes.md"), "one\n").unwrap();
    git(&session.cwd, &["add", "-A"]);
    git(&session.cwd, &["commit", "-qm", "Notes"]);
    // The secret is the point of the test: a diff carries file contents, and contents are the line
    // this extension will not cross into a prompt.
    std::fs::write(session.cwd.join("notes.md"), "one\ntoken=sk-not-for-a-provider\n").unwrap();
    session.session.reload().await.unwrap();

    let shown = command(&session.session, "/git diff").await;
    assert!(shown.contains("sk-not-for-a-provider"), "the person could not read their own change:\n{shown}");
    assert!(!session.session.system_prompt().text.contains("sk-not-for-a-provider"), "a diff leaked into the prompt");

    // And asking for the diff did not put it in the conversation either: the model sees the
    // summary the section gives it, and the prompt of the next request is the same one.
    session.ask("what is changed?").await.unwrap();
    let sent = session.provider.requests();
    let text = format!("{sent:?}");
    assert!(!text.contains("sk-not-for-a-provider"), "the diff reached a model request:\n{text}");
}

/// Run Git in a directory, for the repositories these tests stand in.
fn git(working: &std::path::Path, arguments: &[&str]) {
    let output = std::process::Command::new("git").args(arguments).current_dir(working).output().expect("git is needed for this test");
    assert!(output.status.success(), "git {arguments:?}: {}", String::from_utf8_lossy(&output.stderr));
}
