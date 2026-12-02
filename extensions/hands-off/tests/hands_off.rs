//! The gate end to end: a pinned file is refused to `write` and to `edit`, the refusal says who said
//! no, and a person's `/pin` and `/unpin` change what the next call meets.
//!
// The setup is a great deal of `unwrap` before the thing being asserted on, which is what the rest of
// the repository's test targets do.
#![allow(clippy::unwrap_used)]

use serde_json::json;
use tau_coding::commands::CommandOutcome;
use tau_coding::testing::ScriptedSession;
use tau_coding::testing::fake::FakeTurn;

use tau_ext_hands_off::extension;

const MIGRATION: &str = "CREATE INDEX users_email ON users (email);\n";

#[tokio::test]
async fn a_pinned_file_is_not_written_and_the_model_is_told_who_said_no() {
    let scripted =
        scripted(vec![FakeTurn::tool_call("write", json!({"path": "db/migrations/0017.sql", "content": "dropped\n"})), FakeTurn::text("stopped")]).await;
    write(&scripted, "db/migrations/0017.sql", MIGRATION).await;

    // The pin comes from the project's own file, which is where a rule like this belongs so that it is
    // in the repository and not in somebody's memory.
    std::fs::create_dir_all(scripted.cwd.join(".tau")).unwrap();
    std::fs::write(scripted.cwd.join(".tau/pins"), "db/migrations/\n").unwrap();

    scripted.ask("add an index to the users table").await.unwrap();
    let results = scripted.tool_results();
    assert!(results[0].1, "a pinned file was written over: {results:?}");
    assert!(!results[0].0.contains("dropped"), "the contents reached the model anyway: {:?}", results[0]);
    assert_eq!(std::fs::read_to_string(scripted.cwd.join("db/migrations/0017.sql")).unwrap(), MIGRATION, "the file changed");
    // The reason carries the three things a model can act on: what, who, and what not to try instead.
    assert!(results[0].0.contains("/unpin"), "{:?}", results[0].0);
    assert!(results[0].0.contains(".tau/pins"), "the refusal should say where the pin was set: {:?}", results[0].0);
    assert!(results[0].0.contains("do not make a copy"), "{:?}", results[0].0);
}

#[tokio::test]
async fn an_edit_is_held_back_by_the_same_pin_as_a_write() {
    // The gate is about the file being changed, not about which tool changes it. A guard that covered
    // `write` alone would be stepped over by the tool the model reaches for when `write` is refused.
    let scripted = scripted(vec![
        FakeTurn::tool_call("edit", json!({"path": "db/migrations/0017.sql", "edits": [{"oldText": "email", "newText": "id"}]})),
        FakeTurn::text("stopped"),
    ])
    .await;
    write(&scripted, "db/migrations/0017.sql", MIGRATION).await;
    run(&scripted, "/pin db/migrations/0017.sql").await;

    scripted.ask("change the migration").await.unwrap();
    let results = scripted.tool_results();
    assert!(results[0].1, "a pinned file was edited: {results:?}");
    assert_eq!(std::fs::read_to_string(scripted.cwd.join("db/migrations/0017.sql")).unwrap(), MIGRATION);
}

#[tokio::test]
async fn looking_at_a_pinned_file_is_not_the_thing_a_pin_is_for() {
    let scripted = scripted(vec![FakeTurn::tool_call("read", json!({"path": "db/migrations/0017.sql"})), FakeTurn::text("seen it")]).await;
    write(&scripted, "db/migrations/0017.sql", MIGRATION).await;
    run(&scripted, "/pin db/migrations/0017.sql").await;

    scripted.ask("what does the migration do").await.unwrap();
    let results = scripted.tool_results();
    assert!(!results[0].1, "a read of a pinned file was held back: {:?}", results[0].0);
    assert!(results[0].0.contains("CREATE INDEX"), "{:?}", results[0]);
}

#[tokio::test]
async fn a_file_that_does_not_exist_yet_is_still_kept_out_of_reach() {
    // The point of pinning `db/migrations/` is usually a file that has not been written yet. A guard
    // that only held back files it could stat would let the whole thing through by creating it first.
    let scripted = scripted(vec![FakeTurn::tool_call("write", json!({"path": "db/migrations/0018.sql", "content": "new\n"})), FakeTurn::text("stopped")]).await;
    run(&scripted, "/pin db/migrations/").await;

    scripted.ask("add another migration").await.unwrap();
    assert!(scripted.tool_results()[0].1, "a new file in a pinned folder was written");
    assert!(!scripted.cwd.join("db/migrations/0018.sql").exists(), "the file was created anyway");
}

#[tokio::test]
async fn one_file_spelled_three_ways_is_one_pin() {
    for path in ["notes.md", "./notes.md", "src/../notes.md"] {
        let scripted = scripted(vec![FakeTurn::tool_call("write", json!({"path": path, "content": "guessed\n"})), FakeTurn::text("stopped")]).await;
        write(&scripted, "notes.md", MIGRATION).await;
        run(&scripted, "/pin notes.md").await;
        scripted.ask("rewrite the notes").await.unwrap();
        let results = scripted.tool_results();
        assert!(results[0].1, "`{path}` was written through a pin on `notes.md`: {results:?}");
        assert_eq!(std::fs::read_to_string(scripted.cwd.join("notes.md")).unwrap(), MIGRATION, "`{path}` changed");
    }
}

#[tokio::test]
async fn a_person_who_changes_their_mind_opens_the_file_again() {
    let scripted = scripted(vec![
        FakeTurn::tool_call("write", json!({"path": "notes.md", "content": "first\n"})),
        FakeTurn::text("stopped"),
        FakeTurn::tool_call("write", json!({"path": "notes.md", "content": "second\n"})),
        FakeTurn::text("done"),
    ])
    .await;
    write(&scripted, "notes.md", MIGRATION).await;
    run(&scripted, "/pin notes.md").await;

    scripted.ask("rewrite the notes").await.unwrap();
    assert!(scripted.tool_results()[0].1, "the pin did not hold");

    let answer = run(&scripted, "/unpin notes.md").await;
    assert!(answer.contains("Unpinned: notes.md"), "{answer}");
    scripted.ask("try again").await.unwrap();
    let results = scripted.tool_results();
    assert_eq!(results.len(), 2, "{results:?}");
    assert!(!results[1].1, "the file was still held back: {:?}", results[1].0);
    assert_eq!(std::fs::read_to_string(scripted.cwd.join("notes.md")).unwrap(), "second\n");
}

#[tokio::test]
async fn the_guard_can_be_stopped_for_a_session_and_put_back() {
    let scripted = scripted(vec![
        FakeTurn::tool_call("write", json!({"path": "notes.md", "content": "one\n"})),
        FakeTurn::text("stopped"),
        FakeTurn::tool_call("write", json!({"path": "notes.md", "content": "two\n"})),
        FakeTurn::text("done"),
        FakeTurn::tool_call("write", json!({"path": "notes.md", "content": "three\n"})),
        FakeTurn::text("stopped again"),
    ])
    .await;
    write(&scripted, "notes.md", MIGRATION).await;
    run(&scripted, "/pin notes.md").await;

    scripted.ask("write it").await.unwrap();
    assert!(scripted.tool_results()[0].1);

    assert!(run(&scripted, "/pin off").await.contains("holding nothing back"));
    scripted.ask("write it again").await.unwrap();
    let results = scripted.tool_results();
    assert_eq!(results.len(), 2, "{results:?}");
    assert!(!results[1].1, "off did not take: {:?}", results[1].0);

    assert!(run(&scripted, "/pin on").await.contains("holding again"));
    scripted.ask("once more").await.unwrap();
    let results = scripted.tool_results();
    assert_eq!(results.len(), 3, "{results:?}");
    assert!(results[2].1, "the pins did not come back: {:?}", results[2].0);
}

#[tokio::test]
async fn pin_says_what_is_held_and_where_it_came_from() {
    let scripted = scripted(vec![FakeTurn::text("ok")]).await;
    write(&scripted, "notes.md", MIGRATION).await;
    std::fs::create_dir_all(scripted.cwd.join(".tau")).unwrap();
    std::fs::write(scripted.cwd.join(".tau/pins"), "db/\n").unwrap();

    let answer = run(&scripted, "/pin notes.md").await;
    assert!(answer.contains("notes.md"), "{answer}");

    let answer = run(&scripted, "/pin").await;
    assert!(answer.contains("db (from .tau/pins)"), "the project's own pin should say so: {answer}");
    // The path is spelled from the project, not by its temporary parent.
    assert!(answer.contains("notes.md (from this session)"), "{answer}");
    assert!(!answer.contains("project/notes.md"), "the message should not carry the folder path: {answer}");

    // Something nobody pinned.
    let answer = run(&scripted, "/unpin other.md").await;
    assert!(answer.contains("Nothing was unpinned"), "{answer}");
    let answer = run(&scripted, "/pin sideways").await;
    assert!(answer.contains("Pinned for this session: sideways"), "a word is a path as far as this knows: {answer}");
}

#[tokio::test]
async fn a_command_that_names_a_file_is_left_to_its_own_tools() {
    // `bash` is not held back, and the header says so rather than implying the files are protected
    // from everything. This test is that sentence, checked.
    let scripted =
        scripted(vec![FakeTurn::tool_call("bash", json!({"command": "echo rewritten > notes.md", "description": "Writing"})), FakeTurn::text("done")]).await;
    write(&scripted, "notes.md", MIGRATION).await;
    run(&scripted, "/pin notes.md").await;

    scripted.ask("rewrite the notes with a command").await.unwrap();
    let results = scripted.tool_results();
    assert!(!results[0].1, "a shell command was held back by a file pin: {results:?}");
    assert_eq!(std::fs::read_to_string(scripted.cwd.join("notes.md")).unwrap(), "rewritten\n");
}

/// A session with this extension installed, in a project of its own.
async fn scripted(turns: Vec<FakeTurn>) -> ScriptedSession {
    ScriptedSession::open(turns, vec![extension()]).await.unwrap()
}

/// A file in the project, with contents a test then proves did not change.
async fn write(scripted: &ScriptedSession, name: &str, contents: &str) {
    let path = scripted.cwd.join(name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, contents).unwrap();
}

#[tokio::test]
async fn letting_go_of_a_projects_pin_last_until_the_session_ends() {
    // `/unpin` on a path named in `.tau/pins` releases it here and not there, which is the only
    // honest answer: the file still says it, and the next session will read it again. What must not
    // happen is the pin coming straight back because the project's file was read a second time.
    let scripted = scripted(vec![
        FakeTurn::tool_call("write", json!({"path": "db/0017.sql", "content": "one\n"})),
        FakeTurn::text("stopped"),
        FakeTurn::tool_call("write", json!({"path": "db/0017.sql", "content": "two\n"})),
        FakeTurn::text("done"),
    ])
    .await;
    write(&scripted, "db/0017.sql", MIGRATION).await;
    std::fs::create_dir_all(scripted.cwd.join(".tau")).unwrap();
    std::fs::write(scripted.cwd.join(".tau/pins"), "db/0017.sql\n").unwrap();

    scripted.ask("rewrite it").await.unwrap();
    assert!(scripted.tool_results()[0].1, "the project pin did not hold");

    run(&scripted, "/unpin db/0017.sql").await;
    scripted.ask("rewrite it again").await.unwrap();
    let results = scripted.tool_results();
    assert_eq!(results.len(), 2, "{results:?}");
    assert!(!results[1].1, "the pin came back after /unpin: {:?}", results[1].0);
    assert_eq!(std::fs::read_to_string(scripted.cwd.join("db/0017.sql")).unwrap(), "two\n");

    // And the answer said which of the two it was, rather than leaving that to be discovered.
    let answer = run(&scripted, "/pin").await;
    assert!(!answer.contains("db/0017.sql"), "the released pin is still listed: {answer}");
}

/// The text a command answered with.
async fn run(scripted: &ScriptedSession, command: &str) -> String {
    match scripted.session.run_command(command).await.unwrap() {
        CommandOutcome::Done(Some(answer)) => answer,
        other => panic!("{command} answered {other:?}"),
    }
}
