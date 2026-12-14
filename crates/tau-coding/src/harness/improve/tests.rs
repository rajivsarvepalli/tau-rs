//! One contrastive step, end to end, on a scripted model: five sessions in a known order, and the
//! record that has to show what each of them did.
//!
//! The turns below are the whole step. Reading them in order reads the step: the reference run, one
//! proposal per dimension, each candidate run against the same task, the composition, and the
//! successor's own run.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::json;
use tau_ai::providers::fake::{FakeProvider, FakeTurn};

use super::*;
use crate::harness::run::matched;
use crate::testing::scripted_options;

const SYSTEM_PROMPT: &str = "You are an agent that finishes the file the task names.\n";
const GUARDRAILS: &str = "Never force-push.\n";

/// A finished step, with the tree it wrote kept alive for as long as the test reads it.
struct Step {
    record: StepRecord,
    run: PathBuf,
    _root: tempfile::TempDir,
}

impl Step {
    fn read(&self, relative: &str) -> String {
        fs::read_to_string(self.run.join(relative)).unwrap_or_else(|error| panic!("{}: {error}", self.run.join(relative).display()))
    }

    fn exists(&self, relative: &str) -> bool {
        self.run.join(relative).exists()
    }
}

/// The base harness: enough to mount, and enough for a proposal to change.
fn write_harness(root: &Path) -> PathBuf {
    let harness = root.join("harness");
    fs::create_dir_all(&harness).unwrap();
    fs::write(harness.join("system-prompt.md"), SYSTEM_PROMPT).unwrap();
    fs::write(harness.join("guardrails.md"), GUARDRAILS).unwrap();
    harness
}

fn write_task(root: &Path) -> Task {
    let task = root.join("task");
    fs::create_dir_all(task.join("source")).unwrap();
    fs::write(task.join("task.md"), "Add the totals to totals.md, from ledger.csv.\n").unwrap();
    fs::write(task.join("source/ledger.csv"), "a,1\nb,2\n").unwrap();
    Task::open(&task).unwrap()
}

/// A run of the task: write the deliverable, then say so.
fn task_run() -> Vec<FakeTurn> {
    vec![FakeTurn::tool_call("write", json!({"path": "totals.md", "content": "total,3\n"})), FakeTurn::text("Wrote totals.md.")]
}

/// A run that answers and writes nothing: the failure shape the record exists to catch.
fn task_run_nothing() -> Vec<FakeTurn> {
    vec![FakeTurn::text("The ledger sums to three.")]
}

/// An editor session: one file written into the working harness, then its notes.
fn proposal(path: &str, body: &str, notes: &str) -> Vec<FakeTurn> {
    vec![FakeTurn::tool_call("write", json!({"path": path, "content": body})), FakeTurn::text(format!("Changed {path}.\n\n<notes>\n{notes}\n</notes>"))]
}

/// An editor session that changes nothing and says so.
fn keep_base() -> Vec<FakeTurn> {
    vec![FakeTurn::text("<notes>\nKEEP_BASE — the runs got right everything this harness asks for\n</notes>")]
}

fn invariant_notes() -> String {
    "- kept -> guardrails.md: check the artifact before finishing -> the reference run answered without writing totals.md".to_owned()
}

fn domain_notes() -> String {
    "- kept -> memory.md: the ledger's second column is the amount -> the run guessed at which column was money".to_owned()
}

fn compose_notes() -> String {
    [
        "kept -> guardrails.md check-before-finishing -> it is the mechanism that made the invariant candidate's run write the file",
        "revised -> memory.md column note -> merged with the tool guidance already there",
        "dropped -> domain candidate's extra skill -> no trajectory showed a missing procedure",
    ]
    .join("\n")
}

async fn step(turns: Vec<FakeTurn>) -> Step {
    let root = tempfile::tempdir().unwrap();
    let harness = write_harness(root.path());
    let task = write_task(root.path());
    let provider = FakeProvider::new(turns);
    let base = scripted_options(root.path(), &provider).unwrap();
    let run = root.path().join("run");
    let record = contrastive_step(&task, &harness, &run, &base, &ImproveConfig::default()).await.unwrap();
    Step { record, run, _root: root }
}

/// The turns of a whole step where both candidates propose and both deliver.
fn whole_step() -> Vec<FakeTurn> {
    let mut turns = task_run();
    turns.extend(proposal("context/harness/guardrails.md", &format!("{GUARDRAILS}Reopen the file you wrote before finishing.\n"), &invariant_notes()));
    turns.extend(task_run());
    turns.extend(proposal("context/harness/memory.md", "- The ledger's second column is the amount.\n", &domain_notes()));
    turns.extend(task_run());
    turns.extend(proposal("context/harness/tool-guidance.md", "# Tool guidance\n\nRead the material before writing.\n", &compose_notes()));
    turns.extend(task_run());
    turns
}

#[tokio::test]
async fn a_step_runs_the_task_proposes_tests_each_proposal_and_composes() {
    let step = step(whole_step()).await;
    let record = &step.record;

    // The reference is the first thing the step obtained, and it is an execution like any other.
    assert_eq!(record.references.len(), 1);
    assert_eq!(record.references[0].outcome, Outcome::Completed);
    assert!(record.references[0].produced(), "the reference run wrote its deliverable: {:?}", record.references[0].deliverables);

    // One candidate per dimension, each edited, each probed, each with its own diff and notes.
    assert_eq!(record.candidates.len(), 2);
    let dimensions: Vec<Dimension> = record.candidates.iter().map(|candidate| candidate.dimension).collect();
    assert_eq!(dimensions, [Dimension::Invariant, Dimension::Domain]);
    for candidate in &record.candidates {
        assert!(!candidate.declined);
        assert!(!candidate.diff.is_empty(), "{} proposed no diff: {:?}", candidate.label, candidate);
        assert!(candidate.execution.is_some());
        assert!(!candidate.notes.is_empty());
        assert!(candidate.delivered(), "{}'s own run did not deliver: {:?}", candidate.label, candidate.execution);
    }

    // The successor is what the composer left in `context/harness`, and it is a different harness.
    assert_eq!(step.read("context/base_harness/guardrails.md"), GUARDRAILS, "the base was never edited");
    assert!(step.read("context/harness/tool-guidance.md").contains("Read the material"));
    assert!(record.successor_diff.iter().any(|line| line.contains("tool-guidance.md")), "{:?}", record.successor_diff);
    assert_eq!(record.successor_touched, ["tool guidance"]);
    assert_eq!(record.successor.outcome, Outcome::Completed);
    assert!(record.successor.produced());
    assert!(record.successor_problems.is_empty(), "{:?}", record.successor_problems);
    assert_eq!(StepOutcome::of(record), StepOutcome::Changed);

    // Every comparison the step relies on is a comparison of matched runs.
    assert!(matched(&record.references[0], &record.successor).is_empty(), "{:?}", matched(&record.references[0], &record.successor));

    // And the whole thing is on disk: the record, the runs, the sessions that made the decisions.
    assert!(step.exists("step.json") && step.exists("step.md"));
    assert!(step.exists("context/reference/execution.json"));
    assert!(step.exists("context/candidates/invariant-1/harness/guardrails.md"));
    assert!(step.exists("context/candidates/invariant-1/diff.md"));
    assert!(step.exists("context/candidates/invariant-1/work/totals.md"));
    assert!(step.exists("context/candidates/domain-1/harness/memory.md"));
    assert!(step.exists("stages/propose-invariant-1.jsonl"));
    assert!(step.exists("stages/propose-invariant-1.notes.md"));
    assert!(step.exists("stages/compose.jsonl"));
    assert!(step.exists("successor/work/totals.md"));
    assert!(step.read("stages/propose-invariant-1.notes.md").contains("check the artifact"));

    let round_trip = StepRecord::read(&step.run).unwrap();
    assert_eq!(&round_trip, record);
}

#[tokio::test]
async fn the_decisions_the_composer_stated_are_kept_in_the_shape_they_were_stated() {
    let step = step(whole_step()).await;
    let actions: Vec<DecisionAction> = step.record.decisions.iter().map(|decision| decision.action).collect();
    assert_eq!(actions, [DecisionAction::Kept, DecisionAction::Revised, DecisionAction::Dropped]);
    assert_eq!(step.record.decisions[2].edit, "domain candidate's extra skill");
    assert!(step.record.decisions[2].evidence.contains("no trajectory"), "{:?}", step.record.decisions[2]);
    assert!(step.record.markdown().contains("**dropped** domain candidate's extra skill"));
}

#[tokio::test]
async fn a_proposal_that_changed_nothing_is_recorded_and_not_probed() {
    let mut turns = task_run();
    turns.extend(keep_base()); // the invariant session declines
    turns.extend(proposal("context/harness/memory.md", "- The second column is the amount.\n", &domain_notes()));
    turns.extend(task_run()); // only the domain candidate is run
    turns.extend(proposal("context/harness/tool-guidance.md", "# Tool guidance\n\nRead first.\n", &compose_notes()));
    turns.extend(task_run());
    let step = step(turns).await;

    let declined = step.record.candidates.iter().find(|candidate| candidate.declined).expect("the invariant candidate declined");
    assert_eq!(declined.dimension, Dimension::Invariant);
    assert!(declined.execution.is_none(), "a candidate that changed nothing was run anyway");
    assert!(declined.notes[0].starts_with("KEEP_BASE"), "{:?}", declined.notes);
    assert!(!declined.delivered());
    assert_eq!(declined.warning(), None, "declining is an answer, not a warning");
    assert!(step.read("stages/propose-invariant-1.notes.md").contains("KEEP_BASE"));
    // The other candidate still went through, and the step still composed.
    assert!(step.record.candidates.iter().any(|candidate| !candidate.declined));
    assert!(step.exists("context/candidates/domain-1/work/totals.md"));
    assert!(!step.exists("context/candidates/invariant-1/work"), "nothing was probed for a harness that did not change");
}

#[tokio::test]
async fn a_candidate_whose_run_produced_nothing_is_flagged_before_it_can_be_merged() {
    let mut turns = task_run_nothing(); // the reference produces nothing either
    turns.extend(proposal("context/harness/guardrails.md", &format!("{GUARDRAILS}Write the file.\n"), &invariant_notes()));
    turns.extend(task_run_nothing()); // and so does this candidate
    turns.extend(proposal("context/harness/memory.md", "- The second column is the amount.\n", &domain_notes()));
    turns.extend(task_run());
    turns.extend(proposal("context/harness/tool-guidance.md", "# Tool guidance\n\nRead first.\n", &compose_notes()));
    turns.extend(task_run());
    let step = step(turns).await;

    let empty = step.record.candidates.iter().find(|candidate| candidate.dimension == Dimension::Invariant).unwrap();
    assert!(!empty.delivered());
    assert_eq!(empty.warning().as_deref(), Some("invariant-1: its run produced nothing"), "{:?}", empty.warning());
    // The warning reaches the composer's prompt, which is where it can change a decision.
    let composed = step.read("stages/compose.jsonl");
    assert!(composed.contains("produced nothing"), "the composer was never told");
    assert_eq!(StepOutcome::of(&step.record), StepOutcome::Changed, "the successor still changed the harness");
}

#[tokio::test]
async fn a_successor_that_does_not_validate_is_kept_and_said() {
    // The composer adds a skill that opts out of the index without naming a trigger: nothing will
    // ever open it, which is exactly what validation is for.
    let orphan = "---\ndescription: Reconcile the ledger\ndisable-model-invocation: true\n---\n1. Read the ledger.\n";
    let mut turns = task_run();
    turns.extend(proposal("context/harness/guardrails.md", &format!("{GUARDRAILS}Write the file.\n"), &invariant_notes()));
    turns.extend(task_run());
    turns.extend(proposal("context/harness/memory.md", "- The second column is the amount.\n", &domain_notes()));
    turns.extend(task_run());
    turns.extend(proposal("context/harness/skills/reconcile/SKILL.md", orphan, &compose_notes()));
    turns.extend(task_run());
    let step = step(turns).await;

    assert_eq!(step.record.successor_problems.len(), 1, "{:?}", step.record.successor_problems);
    assert!(step.record.successor_problems[0].contains("nothing will ever open it"), "{:?}", step.record.successor_problems);
    // Kept, not quietly reverted: the record shows what the pipeline actually produced.
    assert!(step.exists("context/harness/skills/reconcile/SKILL.md"));
    assert!(step.record.markdown().contains("**does not validate**"));
}

#[tokio::test]
async fn notes_that_are_not_decisions_survive_verbatim() {
    let mut turns = task_run();
    turns.extend(proposal("context/harness/guardrails.md", &format!("{GUARDRAILS}Write the file.\n"), &invariant_notes()));
    turns.extend(task_run());
    turns.extend(proposal("context/harness/memory.md", "- The second column is the amount.\n", &domain_notes()));
    turns.extend(task_run());
    // The composer answers in prose, with one decision-shaped line and two that are not.
    turns.extend(vec![
        FakeTurn::tool_call("write", json!({"path": "context/harness/tool-guidance.md", "content": "# Tool guidance\n\nRead first.\n"})),
        FakeTurn::text(
            "<notes>\nI merged the two ideas and left the skill out\nkept -> tool guidance -> the reference run read nothing\nit also felt right\n</notes>",
        ),
    ]);
    turns.extend(task_run());
    let step = step(turns).await;

    assert_eq!(step.record.decisions.len(), 1);
    assert_eq!(step.record.decisions[0].action, DecisionAction::Kept);
    assert_eq!(
        step.record.other_notes,
        ["I merged the two ideas and left the skill out", "it also felt right"],
        "a note nobody asked for is still a note the next reader needs"
    );
}

#[tokio::test]
async fn a_step_needs_a_directory_of_its_own() {
    let root = tempfile::tempdir().unwrap();
    let harness = write_harness(root.path());
    let task = write_task(root.path());
    let run = root.path().join("run");
    let provider = FakeProvider::new(whole_step());
    let base = scripted_options(root.path(), &provider).unwrap();
    contrastive_step(&task, &harness, &run, &base, &ImproveConfig::default()).await.unwrap();
    let again = contrastive_step(&task, &harness, &run, &base, &ImproveConfig::default()).await;
    assert!(again.unwrap_err().contains("already exists"), "a second step would overwrite the evidence of the first");
}

#[test]
fn a_decision_is_read_from_the_shape_it_was_asked_for() {
    let parsed = Decision::parse("dropped -> scripts/check.sh -> failed in 3/5 base rollouts").unwrap();
    assert_eq!(parsed.action, DecisionAction::Dropped);
    assert_eq!(parsed.edit, "scripts/check.sh");
    assert_eq!(parsed.evidence, "failed in 3/5 base rollouts");
    assert_eq!(Decision::parse("this is prose, not a decision"), None);
    assert_eq!(Decision::parse("kept -> only two parts"), None, "a decision with no evidence is not one");
    assert_eq!(Decision::parse("kept -> a -> b -> c").unwrap().evidence, "b -> c", "the evidence keeps its own arrows");
}

#[test]
fn the_two_dimensions_are_named_the_way_the_record_and_the_directories_are() {
    assert_eq!(Dimension::all(), [Dimension::Invariant, Dimension::Domain]);
    assert_eq!(Dimension::Invariant.label(2), "invariant-2");
    assert_eq!(Dimension::Domain.label(1), "domain-1");
    for dimension in Dimension::all() {
        assert!(!dimension.prompt().is_empty());
        assert!(dimension.prompt().contains(dimension.as_str().to_uppercase().as_str()) || dimension.prompt().contains(dimension.as_str()));
    }
}

#[test]
fn the_prompts_name_the_directories_the_step_actually_creates() {
    // A prompt that points a session at a path the step does not write is a session that wastes its
    // whole budget looking. The layout and the briefs are one document, kept in step by this test.
    for path in ["context/task.md", "context/source/", "context/base_harness/", "context/harness/", "context/reference/", "context/candidates/", "stages/"] {
        assert!(PREAMBLE.contains(path), "the editor preamble does not mention {path}");
    }
    assert!(COMPOSE.contains("<notes>"), "the composer is never told the shape it has to answer in");
    assert!(PREAMBLE.contains("tau harness validate"), "the session is not pointed at the gate it must pass");
    assert!(PREAMBLE.contains("KEEP_BASE"), "keeping the base is a valid answer and must be said so");
}

#[tokio::test]
async fn a_step_refuses_a_harness_that_is_not_there() {
    let root = tempfile::tempdir().unwrap();
    let task = write_task(root.path());
    let provider = FakeProvider::new(vec![]);
    let base = scripted_options(root.path(), &provider).unwrap();
    let error = contrastive_step(&task, &root.path().join("nope"), &root.path().join("run"), &base, &ImproveConfig::default()).await.unwrap_err();
    assert!(error.contains("no harness at"), "{error}");
    assert_eq!(provider.requests().len(), 0, "nothing was asked of the model before the refusal");
}
