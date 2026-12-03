//! The hook end to end: a model writes a file, a formatter changes it, and the result the model is
//! given says so. What is being asserted is the text the model reads back, because the whole point is
//! that the model no longer has to find out some other way.

//! The house style for a test target: the setup is a great deal of `unwrap` before the thing being
//! asserted on, and the failures this file produces say what they were writing when they say it.
#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::json;
use tau_ai::BoxFuture;
use tau_coding::commands::CommandOutcome;
use tau_coding::testing::ScriptedSession;
use tau_coding::testing::fake::FakeTurn;

use tau_ext_format_on_write::{Rule, Run, extension};

/// A session with this extension and a formatter of the test's own, so that no program on the machine
/// decides what the test means.
async fn scripted(turns: Vec<FakeTurn>, run: impl Fn(Rule, PathBuf) -> BoxFuture<'static, Run> + Send + Sync + 'static) -> ScriptedSession {
    let extension = tau_ext_format_on_write::FormatOnWrite::with_runner(run);
    ScriptedSession::open(turns, vec![Arc::new(extension)]).await.unwrap_or_else(|error| panic!("{error}"))
}

const RAW: &str = "fn main() { let x = 1; }()\n";
const SHAPED: &str = "fn main() {\n    let x = 1;\n}()\n";

#[tokio::test]
async fn a_model_whose_file_was_rewritten_is_told_so() {
    // The formatter does what a real one does: it puts the bytes it was given into its own shape.
    let scripted = scripted(vec![FakeTurn::tool_call("write", json!({"path": "src/main.rs", "content": RAW})), FakeTurn::text("done")], |_, path| {
        Box::pin(async move { rewrite(&path) })
    })
    .await;

    scripted.ask("add a main").await.unwrap();
    let results = scripted.tool_results();
    assert!(!results[0].1, "the write itself failed: {:?}", results[0].0);
    assert!(results[0].0.contains("Successfully wrote"), "{:?}", results[0]);
    assert!(results[0].0.contains("not byte-for-byte what you wrote"), "the model was left believing its own bytes: {:?}", results[0].0);
    assert!(results[0].0.contains("Read it before an edit"), "{:?}", results[0].0);
    // And the file really is the formatted one, which is what the note is about.
    assert_eq!(std::fs::read_to_string(scripted.cwd.join("src/main.rs")).unwrap_or_else(|error| panic!("{error}")), SHAPED);
}

#[tokio::test]
async fn a_file_that_needed_nothing_hears_nothing_about_it() {
    let scripted = scripted(vec![FakeTurn::tool_call("write", json!({"path": "src/main.rs", "content": SHAPED})), FakeTurn::text("done")], |_, _| {
        Box::pin(async { Run::Finished { status: 0, message: String::new() } })
    })
    .await;

    scripted.ask("add a main").await.unwrap();
    let results = scripted.tool_results();
    // The formatter ran and changed nothing, which is the common case and should stay invisible: a
    // note here would teach the model to distrust the note.
    assert!(results[0].0.starts_with("Successfully wrote to "), "{:?}", results[0]);
    assert!(!results[0].0.contains("formatted"), "an unchanged file earned the model a note: {:?}", results[0]);
}

#[tokio::test]
async fn a_formatter_that_fails_is_reported_and_the_write_is_left_as_it_was() {
    let scripted = scripted(vec![FakeTurn::tool_call("write", json!({"path": "src/main.rs", "content": RAW})), FakeTurn::text("done")], |_, _| {
        Box::pin(async { Run::Finished { status: 1, message: "error: invalid static".to_owned() } })
    })
    .await;

    scripted.ask("add a main").await.unwrap();
    let results = scripted.tool_results();
    assert!(results[0].0.contains("failed with status 1"), "{:?}", results[0].0);
    assert!(results[0].0.contains("error: invalid static"), "the program's own complaint should reach the model: {:?}", results[0].0);
    // The write succeeded and says so; only the formatting did not.
    assert!(results[0].0.contains("Successfully wrote"), "{:?}", results[0].0);
    assert_eq!(std::fs::read_to_string(scripted.cwd.join("src/main.rs")).unwrap_or_else(|error| panic!("{error}")), RAW);
}

#[tokio::test]
async fn a_file_outside_the_project_is_left_to_its_own_tools() {
    // The rule is the project's. Running the project's formatter over files elsewhere on the machine,
    // because a model happened to name one, is a different claim than the one this extension makes.
    let directory = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let outside = directory.path().join("elsewhere.rs");
    std::fs::write(&outside, RAW).unwrap_or_else(|error| panic!("{error}"));
    let outside_text = outside.display().to_string();

    let scripted = scripted(vec![FakeTurn::tool_call("write", json!({"path": outside_text.clone(), "content": RAW})), FakeTurn::text("done")], |_, path| {
        Box::pin(async move { rewrite(&path) })
    })
    .await;
    scripted.ask("write there").await.unwrap();

    let results = scripted.tool_results();
    assert!(!results[0].0.contains("formatted"), "a file outside the project was formatted: {:?}", results[0].0);
    assert_eq!(std::fs::read_to_string(&outside).unwrap_or_else(|error| panic!("{error}")), RAW);
}

#[tokio::test]
async fn a_file_the_project_has_no_rule_for_is_untouched() {
    // `py` is not in the box. A person who wants it puts it in `~/.tau/format.toml`; until then the
    // model's bytes are the file's bytes, which is what it expects from every other tool.
    let scripted = scripted(vec![FakeTurn::tool_call("write", json!({"path": "notes/x.py", "content": "x=1\n"})), FakeTurn::text("done")], |_, path| {
        Box::pin(async move { rewrite(&path) })
    })
    .await;
    scripted.ask("write a script").await.unwrap();

    let results = scripted.tool_results();
    assert!(!results[0].0.contains("formatted"), "{:?}", results[0].0);
    assert_eq!(std::fs::read_to_string(scripted.cwd.join("notes/x.py")).unwrap_or_else(|error| panic!("{error}")), "x=1\n");
}

#[tokio::test]
async fn a_switched_off_extension_leaves_files_as_they_are_written() {
    let scripted = scripted(
        vec![
            FakeTurn::tool_call("write", json!({"path": "src/main.rs", "content": RAW})),
            FakeTurn::text("done"),
            FakeTurn::tool_call("write", json!({"path": "src/other.rs", "content": RAW})),
            FakeTurn::text("done"),
            FakeTurn::tool_call("write", json!({"path": "src/third.rs", "content": RAW})),
            FakeTurn::text("done"),
        ],
        |_, path| Box::pin(async move { rewrite(&path) }),
    )
    .await;

    scripted.ask("write one").await.unwrap();
    assert!(scripted.tool_results()[0].0.contains("formatted"), "the first write should have been formatted");

    run(&scripted, "/format off").await;
    scripted.ask("write another").await.unwrap();
    let results = scripted.tool_results();
    assert!(!results[1].0.contains("formatted"), "off did not take: {:?}", results[1].0);
    assert_eq!(std::fs::read_to_string(scripted.cwd.join("src/other.rs")).unwrap_or_else(|error| panic!("{error}")), RAW);

    // And back on. The turns were laid out for three writes when the session was made.
    let answer = run(&scripted, "/format on").await;
    assert!(answer.contains("formatting again"), "{answer}");
    scripted.ask("and a third").await.unwrap();
    let results = scripted.tool_results();
    assert_eq!(results.len(), 3, "{results:?}");
    assert!(results[2].0.contains("formatted"), "on did not take: {:?}", results[2].0);
    assert_eq!(std::fs::read_to_string(scripted.cwd.join("src/third.rs")).unwrap_or_else(|error| panic!("{error}")), SHAPED);
}

#[tokio::test]
async fn format_lists_its_rules_and_says_which_way_the_switch_is() {
    let scripted = scripted(vec![FakeTurn::text("ok")], |_, _| Box::pin(async { Run::Finished { status: 0, message: String::new() } })).await;

    let answer = run(&scripted, "/format").await;
    assert!(answer.contains("*.rs") && answer.contains("rustfmt"), "{answer}");
    assert!(answer.contains("format.toml"), "the answer should say where the other rules come from: {answer}");

    run(&scripted, "/format off").await;
    let answer = run(&scripted, "/format").await;
    assert!(answer.contains("Switched off"), "{answer}");

    let answer = run(&scripted, "/format sideways").await;
    assert!(answer.contains("`/format` takes no argument"), "{answer}");
}

/// What the built entry point does: the real program, on the real rules.
#[tokio::test]
async fn the_shipped_extension_formats_a_rust_file_it_was_asked_to_write() {
    // This one runs `rustfmt`, which is the rule in the box and the one program this repository can
    // assume is present: `cargo fmt` is one of its documented checks.
    let turns = vec![FakeTurn::tool_call("write", json!({"path": "src/tidy.rs", "content": "pub fn one()->i32{1}\n"})), FakeTurn::text("done")];
    let scripted = ScriptedSession::open(turns, vec![extension()]).await.unwrap_or_else(|error| panic!("{error}"));
    scripted.ask("write a function").await.unwrap_or_else(|error| panic!("{error}"));

    let results = scripted.tool_results();
    assert!(!results[0].1, "{:?}", results[0]);
    let on_disk = std::fs::read_to_string(scripted.cwd.join("src/tidy.rs")).unwrap_or_else(|error| panic!("{error}"));
    if on_disk == "pub fn one()->i32{1}\n" {
        // Nothing changed the file. Two facts about the machine do that: `rustfmt` is not on the
        // path, or the runner was busy enough to spend the extension's whole timeout on a
        // twenty-byte file — which is what `windows-latest` did, and the old assertion called it a
        // failure of the extension. Neither is one. What must hold either way is that the note the
        // model got names the formatter and says the file was left alone, rather than letting an
        // unformatted file look formatted.
        let note = &results[0].0;
        assert!(note.contains("rustfmt"), "the note should name the formatter it could not use: {note}");
        assert!(note.contains("unformatted") || note.contains("left as you wrote it"), "the note should say nothing changed the file: {note}");
    } else {
        assert_eq!(on_disk, "pub fn one() -> i32 {\n    1\n}\n", "rustfmt made something else of it");
        assert!(results[0].0.contains("formatted with rustfmt"), "the model was not told: {:?}", results[0].0);
    }
}

/// The text a command answered with.
async fn run(scripted: &ScriptedSession, command: &str) -> String {
    match scripted.session.run_command(command).await.unwrap_or_else(|error| panic!("{command}: {error}")) {
        CommandOutcome::Done(Some(answer)) => answer,
        other => panic!("{command} answered {other:?}"),
    }
}

/// A formatter that does what one does: it rewrites the file, and reports nothing.
fn rewrite(path: &Path) -> Run {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let shaped = text.replace("fn main() { let x = 1; }()", "fn main() {\n    let x = 1;\n}()");
    std::fs::write(path, shaped).unwrap_or_else(|error| panic!("{path:?}: {error}"));
    Run::Finished { status: 0, message: String::new() }
}
