//! Tests for a run and the record it leaves: what the model was given, what it produced, how it
//! ended, and whether two of them can be compared at all.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tau_ai::providers::fake::{FakeProvider, FakeTurn};

use super::*;
use crate::harness::components::tests::full;
use crate::harness::task::{TASK_FILE, Task};
use crate::testing::scripted_options;

/// A task with one material file, in its own directory.
fn make_task(root: &Path, prompt: &str) -> Task {
    fs::create_dir_all(root.join("source")).unwrap();
    fs::write(root.join(TASK_FILE), prompt).unwrap();
    fs::write(root.join("source/ledger.csv"), "a,1\nb,2\n").unwrap();
    Task::open(root).unwrap()
}

/// The options a run starts from: a scripted model, and a Tau home nobody else writes to.
fn base(root: &Path, provider: &FakeProvider) -> SessionOptions {
    scripted_options(root, provider).unwrap()
}

/// Run a task under the harness at `harness`, with these scripted answers.
async fn run(turns: Vec<FakeTurn>, harness: &Path, task: &Task, runs: &Path, label: &str, config: RunConfig) -> (ExecutionRecord, FakeProvider) {
    let provider = FakeProvider::new(turns);
    let project = tempfile::tempdir().unwrap();
    let workspace = Workspace::create(task, runs, label).unwrap();
    let record = execute(task, harness, &workspace, &base(project.path(), &provider), &config).await.unwrap();
    (record, provider)
}

fn write_turn(path: &str, body: &str) -> FakeTurn {
    FakeTurn::tool_call("write", json!({"path": path, "content": body}))
}

fn workspace_of(runs: &Path, label: &str) -> PathBuf {
    runs.join(label)
}

#[tokio::test]
async fn a_task_runs_under_a_harness_and_leaves_a_record() {
    let root = tempfile::tempdir().unwrap();
    let harness = root.path().join("harness");
    full(&harness);
    let task = make_task(&root.path().join("task"), "Add the missing totals to report.csv.\n");
    let runs = root.path().join("runs");
    let (record, provider) = run(
        vec![write_turn("report.csv", "total,3\n"), FakeTurn::text("Wrote report.csv with the total.")],
        &harness,
        &task,
        &runs,
        "base",
        RunConfig::default(),
    )
    .await;

    assert_eq!((record.label.as_str(), record.harness.as_str(), record.task.as_str()), ("base", "harness", "task"));
    assert_eq!(record.outcome, Outcome::Completed, "{}", record.error.unwrap_or_default());
    assert_eq!(record.answer, "Wrote report.csv with the total.");
    assert_eq!(record.steps, 2, "two model requests made this run");
    assert_eq!(record.tool_calls, 1);
    // The material the task came with is not something the run produced; the file it wrote is.
    assert_eq!(record.deliverables.iter().map(|file| file.path.as_str()).collect::<Vec<_>>(), ["report.csv"]);
    assert!(record.produced());
    assert_eq!(record.always_on_bytes, Harness::open(&harness).unwrap().cost().always_on_bytes);
    assert_eq!(record.conditions.model, "scripted-model");
    assert_eq!(record.conditions.extensions, Vec::<String>::new());

    // Everything a later stage needs is on disk, and the trajectory is a session file like any
    // other: readable, resumable, and not written by this module.
    let written = workspace_of(&runs, "base");
    assert!(written.join("execution.json").is_file());
    assert!(written.join("session.jsonl").is_file(), "the record points at a transcript that is not there: {}", record.transcript);
    assert_eq!(fs::read_to_string(written.join("work/report.csv")).unwrap(), "total,3\n");
    assert_eq!(provider.requests().len(), 2);
}

#[tokio::test]
async fn a_run_that_changes_the_material_is_recorded_as_changing_it() {
    let root = tempfile::tempdir().unwrap();
    let harness = root.path().join("harness");
    full(&harness);
    let task = make_task(&root.path().join("task"), "Fix the totals in ledger.csv.\n");
    let (record, _) =
        run(vec![write_turn("ledger.csv", "a,1\nb,9\n"), FakeTurn::text("Fixed.")], &harness, &task, &root.path().join("runs"), "base", RunConfig::default())
            .await;
    assert_eq!(record.deliverables.iter().map(|file| file.path.as_str()).collect::<Vec<_>>(), ["ledger.csv"]);
    assert_eq!(record.deliverables[0].bytes, 8, "the same path with different bytes is a deliverable");
}

#[tokio::test]
async fn a_run_that_produces_nothing_says_so() {
    let root = tempfile::tempdir().unwrap();
    let harness = root.path().join("harness");
    full(&harness);
    let task = make_task(&root.path().join("task"), "Explain the ledger.\n");
    let (record, _) = run(vec![FakeTurn::text("Two rows, no totals.")], &harness, &task, &root.path().join("runs"), "base", RunConfig::default()).await;
    assert_eq!(record.outcome, Outcome::Completed);
    assert!(!record.produced(), "a fluent answer that wrote nothing is the failure this record exists to catch");
    assert!(record.format().contains("produced nothing"), "{}", record.format());
}

#[tokio::test]
async fn the_harness_reaches_the_model_that_answers() {
    let root = tempfile::tempdir().unwrap();
    let harness = root.path().join("harness");
    full(&harness);
    let task = make_task(&root.path().join("task"), "Explain the ledger.\n");
    let (_, provider) = run(vec![FakeTurn::text("Two rows.")], &harness, &task, &root.path().join("runs"), "base", RunConfig::default()).await;
    let requests = provider.requests();
    let request = requests.first().expect("the task was sent");
    let system = request.system.clone();
    assert!(system.contains("You are an agent."), "the harness's prompt did not reach the model: {system}");
    assert!(system.contains("Never delete a file you have not read."), "the guardrails did not: {system}");
    assert!(system.contains("Run these with `bash`"), "the harness's scripts were not offered: {system}");
    assert!(request.messages.iter().any(|message| message.text().contains("Explain the ledger")), "the task's own request is what the run asked");
}

#[tokio::test]
async fn a_run_that_runs_out_of_turns_is_not_reported_as_finished() {
    let root = tempfile::tempdir().unwrap();
    let harness = root.path().join("harness");
    full(&harness);
    let task = make_task(&root.path().join("task"), "Count the rows.\n");
    let config = RunConfig { max_turns: Some(1), ..RunConfig::default() };
    // Two tool calls, one turn allowed: the loop stops before it can answer.
    let (record, _) = run(
        vec![write_turn("one.txt", "1\n"), write_turn("two.txt", "2\n"), FakeTurn::text("Done.")],
        &harness,
        &task,
        &root.path().join("runs"),
        "base",
        config,
    )
    .await;
    assert_eq!(record.outcome, Outcome::MaxTurns, "a run cut off mid-work, read as finished: {}", record.format());
    assert!(record.error.as_deref().unwrap_or_default().contains("max_turns"), "{:?}", record.error);
    assert!(!record.outcome.finished());
}

#[tokio::test]
async fn a_run_out_of_time_is_a_run_out_of_time() {
    let root = tempfile::tempdir().unwrap();
    let harness = root.path().join("harness");
    full(&harness);
    let task = make_task(&root.path().join("task"), "Count the rows.\n");
    let config = RunConfig { timeout: Some(Duration::from_millis(300)), ..RunConfig::default() };
    let (record, _) = run(vec![FakeTurn::hang()], &harness, &task, &root.path().join("runs"), "base", config).await;
    assert_eq!(record.outcome, Outcome::TimedOut, "{}", record.format());
    assert_eq!(record.conditions.timeout_seconds, Some(0), "the limit that stopped it is part of the record");
    // The transcript is still a valid one: the run was interrupted, not abandoned.
    assert!(workspace_of(&root.path().join("runs"), "base").join("session.jsonl").is_file(), "a timed-out run still leaves what it got to");
}

#[tokio::test]
async fn a_model_that_fails_is_recorded_as_failing() {
    let root = tempfile::tempdir().unwrap();
    let harness = root.path().join("harness");
    full(&harness);
    let task = make_task(&root.path().join("task"), "Count the rows.\n");
    let (record, _) = run(vec![FakeTurn::error("the provider said no")], &harness, &task, &root.path().join("runs"), "base", RunConfig::default()).await;
    assert_eq!(record.outcome, Outcome::Failed);
    assert!(record.error.as_deref().unwrap_or_default().contains("the provider said no"), "{:?}", record.error);
}

#[tokio::test]
async fn a_record_reads_back_as_it_was_written() {
    let root = tempfile::tempdir().unwrap();
    let harness = root.path().join("harness");
    full(&harness);
    let task = make_task(&root.path().join("task"), "Explain the ledger.\n");
    let (record, _) =
        run(vec![write_turn("notes.md", "x\n"), FakeTurn::text("Done.")], &harness, &task, &root.path().join("runs"), "base", RunConfig::default()).await;
    let path = workspace_of(&root.path().join("runs"), "base").join("execution.json");
    let read = ExecutionRecord::read_json(&path).unwrap();
    assert_eq!(read, record);
    assert!(read.format().contains("notes.md"));
    assert!(read.markdown().contains("## base (harness `harness`)"));
}

#[tokio::test]
async fn two_harnesses_on_one_task_differ_only_in_their_harness() {
    let root = tempfile::tempdir().unwrap();
    let base_harness = root.path().join("base");
    full(&base_harness);
    let candidate = root.path().join("candidate");
    Harness::open(&base_harness).unwrap().copy_to(&candidate).unwrap();
    fs::write(candidate.join("guardrails.md"), "Count the rows before answering.\n").unwrap();
    let task = make_task(&root.path().join("task"), "Count the rows.\n");
    let runs = root.path().join("runs");

    let (first, _) = run(vec![FakeTurn::text("Two.")], &base_harness, &task, &runs, "one", RunConfig::default()).await;
    let (second, _) = run(vec![FakeTurn::text("Two.")], &candidate, &task, &runs, "two", RunConfig::default()).await;
    assert!(matched(&first, &second).is_empty(), "two runs of one task should be comparable: {:?}", matched(&first, &second));
    assert_ne!(first.harness, second.harness);

    // A different turn budget, model or tool set is a different experiment, and saying "these runs
    // differ in their harness" about them would be a lie.
    let mut other = second.clone();
    other.conditions.max_turns = Some(4);
    other.conditions.model = "another-model".to_owned();
    other.conditions.allowed_tools = Some(vec!["read".to_owned()]);
    let differences = matched(&first, &other);
    assert_eq!(differences.len(), 3, "{differences:?}");
    assert!(differences.iter().any(|difference| difference.contains("turn budget")), "{differences:?}");
    assert!(differences.iter().any(|difference| difference.contains("model")), "{differences:?}");
    assert!(differences.iter().any(|difference| difference.contains("tools")), "{differences:?}");

    let other_task = make_task(&root.path().join("other-task"), "Explain the ledger.\n");
    let (third, _) = run(vec![FakeTurn::text("Ledger.")], &base_harness, &other_task, &root.path().join("runs-three"), "three", RunConfig::default()).await;
    assert!(!matched(&first, &third).is_empty(), "a different task is not a comparison");
}

#[tokio::test]
async fn every_run_gets_its_own_copy_of_the_material() {
    let root = tempfile::tempdir().unwrap();
    let harness = root.path().join("harness");
    full(&harness);
    let task = make_task(&root.path().join("task"), "Write a note.\n");
    let runs = root.path().join("runs");
    let (first, _) =
        run(vec![write_turn("note.md", "from the first run\n"), FakeTurn::text("Done.")], &harness, &task, &runs, "first", RunConfig::default()).await;
    let (second, _) = run(vec![FakeTurn::text("Nothing here.")], &harness, &task, &runs, "second", RunConfig::default()).await;

    assert!(workspace_of(&runs, "first").join("work/note.md").is_file());
    assert!(!workspace_of(&runs, "second").join("work/note.md").is_file(), "the second run saw the first one's deliverable");
    assert!(second.deliverables.is_empty(), "{:?}", second.deliverables);
    assert_eq!(first.deliverables.len(), 1);
    // Both started from the same material.
    assert_eq!(fs::read_to_string(workspace_of(&runs, "second").join("work/ledger.csv")).unwrap(), "a,1\nb,2\n");
}

#[tokio::test]
async fn a_harness_that_is_not_there_is_refused_before_anything_runs() {
    let root = tempfile::tempdir().unwrap();
    let task = make_task(&root.path().join("task"), "Count the rows.\n");
    let provider = FakeProvider::new(vec![FakeTurn::text("Two.")]);
    let project = tempfile::tempdir().unwrap();
    let workspace = Workspace::create(&task, &root.path().join("runs"), "base").unwrap();
    let error = execute(&task, &root.path().join("nowhere"), &workspace, &base(project.path(), &provider), &RunConfig::default()).await.unwrap_err();
    assert!(error.contains("no harness at"), "{error}");
    assert_eq!(provider.requests().len(), 0, "nothing was asked of the model");
}

#[tokio::test]
async fn a_workspace_is_made_fresh_and_never_reused() {
    let root = tempfile::tempdir().unwrap();
    let task = make_task(&root.path().join("task"), "Count the rows.\n");
    let runs = root.path().join("runs");
    Workspace::create(&task, &runs, "base").unwrap();
    let again = Workspace::create(&task, &runs, "base");
    assert!(again.unwrap_err().0.contains("already exists"), "a reused workspace compares two runs against each other's output");
    let other = Workspace::create(&task, &runs, "candidate").unwrap();
    assert!(other.work().is_dir());
}

/// An extension is compiled in or it is not, so a run records which build it went out under.
#[tokio::test]
async fn the_extensions_in_the_build_are_part_of_the_conditions() {
    struct Named(&'static str);

    impl crate::extensions::Extension for Named {
        fn name(&self) -> &str {
            self.0
        }
    }

    let root = tempfile::tempdir().unwrap();
    let harness = root.path().join("harness");
    full(&harness);
    let task = make_task(&root.path().join("task"), "Count the rows.\n");
    let provider = FakeProvider::new(vec![FakeTurn::text("Two.")]);
    let project = tempfile::tempdir().unwrap();
    let workspace = Workspace::create(&task, &root.path().join("runs"), "base").unwrap();
    let mut options = base(project.path(), &provider);
    options.extensions = vec![Arc::new(Named("keep-secrets")), Arc::new(Named("subagents"))];
    let record = execute(&task, &harness, &workspace, &options, &RunConfig::default()).await.unwrap();
    assert_eq!(record.conditions.extensions, ["keep-secrets", "subagents"]);
}
