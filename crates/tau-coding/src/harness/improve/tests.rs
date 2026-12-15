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

use super::series::improve_series;
use super::*;
use crate::harness::run::{Deliverable, matched};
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
    step_composing("context/harness/tool-guidance.md", "# Tool guidance\n\nRead the material before writing.\n")
}

/// A whole step whose composer writes one named file, so a second round can be given something the
/// first round did not already produce.
fn step_composing(path: &str, body: &str) -> Vec<FakeTurn> {
    let mut turns = task_run();
    turns.extend(proposal("harness/guardrails.md", &format!("{GUARDRAILS}Reopen the file you wrote before finishing.\n"), &invariant_notes()));
    turns.extend(task_run());
    turns.extend(proposal("harness/memory.md", "- The ledger's second column is the amount.\n", &domain_notes()));
    turns.extend(task_run());
    turns.extend(proposal(path, body, &compose_notes()));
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
    turns.extend(proposal("harness/memory.md", "- The second column is the amount.\n", &domain_notes()));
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
    turns.extend(proposal("harness/guardrails.md", &format!("{GUARDRAILS}Write the file.\n"), &invariant_notes()));
    turns.extend(task_run_nothing()); // and so does this candidate
    turns.extend(proposal("harness/memory.md", "- The second column is the amount.\n", &domain_notes()));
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
async fn a_successor_that_still_does_not_validate_falls_back_to_the_base_and_says_so() {
    // The composer adds a skill that opts out of the index without naming a trigger: nothing will
    // ever open it, which is exactly what validation is for.
    let orphan = "---\ndescription: Reconcile the ledger\ndisable-model-invocation: true\n---\n1. Read the ledger.\n";
    let mut turns = task_run();
    turns.extend(proposal("harness/guardrails.md", &format!("{GUARDRAILS}Write the file.\n"), &invariant_notes()));
    turns.extend(task_run());
    turns.extend(proposal("harness/memory.md", "- The second column is the amount.\n", &domain_notes()));
    turns.extend(task_run());
    turns.extend(proposal("context/harness/skills/reconcile/SKILL.md", orphan, &compose_notes()));
    turns.extend(task_run());
    let step = step(turns).await;

    // The composer's tree did not mount, the repair session was handed the validator's words and could
    // not fix it either (the script has nothing more to give it), so the step inherits the tree the
    // composition started from. That is D.2's rule, and it replaced an earlier "keep it and report it" —
    // shipping a harness that cannot mount means the *next* round builds on a hole.
    assert_eq!(step.record.successor_problems.len(), 1, "{:?}", step.record.successor_problems);
    assert!(step.record.successor_problems[0].contains("nothing will ever open it"), "{:?}", step.record.successor_problems);
    assert!(step.record.composed[0].fell_back, "the fallback is on the record");
    assert!(!step.exists("context/harness/skills/reconcile/SKILL.md"), "the unusable successor was not kept as the step's answer");
    assert!(
        step.read("stages/compose.notes.md").contains("did not validate after a repair attempt"),
        "the notes say so: {}",
        step.read("stages/compose.notes.md")
    );
    assert!(step.read("stages/repair-compose.jsonl").contains("nothing will ever open it"), "the repair session was told");
    assert_eq!(StepOutcome::of(&step.record), StepOutcome::Unchanged, "with the tree reverted, the step changed nothing");
}

#[tokio::test]
async fn notes_that_are_not_decisions_survive_verbatim() {
    let mut turns = task_run();
    turns.extend(proposal("harness/guardrails.md", &format!("{GUARDRAILS}Write the file.\n"), &invariant_notes()));
    turns.extend(task_run());
    turns.extend(proposal("harness/memory.md", "- The second column is the amount.\n", &domain_notes()));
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
async fn several_proposals_per_axis_are_made_and_probed_side_by_side() {
    // Three tries at each axis. The script cycles rather than running out, because sessions that are
    // up at the same time answer in an order nobody can predict — which is precisely what this test
    // is for: the record has to come out the same shape whatever order the sessions finished in.
    let root = tempfile::tempdir().unwrap();
    let task = write_task(root.path());
    let harness = write_harness(root.path());
    let provider = FakeProvider::cycling([
        FakeTurn::tool_call("write", json!({"path": "harness/memory.md", "content": "- Reconcile the columns before summing.\n"})),
        FakeTurn::text("<notes>\nkept -> memory.md: the columns -> the run guessed\n</notes>"),
    ]);
    let base = scripted_options(root.path(), &provider).unwrap();
    let run = root.path().join("run");
    let config = ImproveConfig { proposals_per_dimension: 3, ..ImproveConfig::default() };
    let record = contrastive_step(&task, &harness, &run, &base, &config).await.unwrap();

    let labels: Vec<&str> = record.candidates.iter().map(|candidate| candidate.label.as_str()).collect();
    assert_eq!(
        labels,
        ["invariant-1", "invariant-2", "invariant-3", "domain-1", "domain-2", "domain-3"],
        "the record lists them by axis, in the order they were asked for"
    );
    for candidate in &record.candidates {
        let refused = candidate.notes.iter().any(|note| note.contains("KEEP_BASE"));
        assert!(!refused || candidate.declined, "{} wrote KEEP_BASE and was probed anyway", candidate.label);
    }
    for candidate in &record.candidates {
        // Every proposal got a copy of the base of its own, and a trajectory.
        assert!(run.join(format!("context/proposals/{}/harness/guardrails.md", candidate.label)).is_file(), "{} had no copy of the base", candidate.label);
        assert!(run.join(format!("stages/propose-{}.jsonl", candidate.label)).is_file(), "{} left no trajectory", candidate.label);
        // And every one that changed something was run against the task, in a workspace of its own.
        if candidate.declined {
            assert!(candidate.execution.is_none(), "{} changed nothing and was run anyway", candidate.label);
        } else {
            assert!(candidate.execution.is_some(), "{} was never probed", candidate.label);
            assert!(run.join(format!("context/candidates/{}/execution.json", candidate.label)).is_file(), "{} left no record", candidate.label);
        }
    }
    assert!(
        record.candidates.iter().filter(|candidate| !candidate.declined).count() >= 2,
        "with six sessions, at least two should have written a component: {:?}",
        record.candidates
    );
    // The axes stayed in order: every invariant candidate is listed before any domain one, and the
    // composer saw all six.
    assert!(record.markdown().contains("invariant-3") && record.markdown().contains("domain-3"));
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

/// A step whose successor's run delivers nothing, so the round is `worse`.
fn worse_step() -> Vec<FakeTurn> {
    let mut turns = task_run();
    turns.extend(proposal("harness/guardrails.md", &format!("{GUARDRAILS}Write the file.\n"), &invariant_notes()));
    turns.extend(task_run());
    turns.extend(proposal("harness/memory.md", "- The second column is the amount.\n", &domain_notes()));
    turns.extend(task_run());
    turns.extend(proposal("context/harness/tool-guidance.md", "# Tool guidance\n\nRead first.\n", &compose_notes()));
    turns.extend(task_run_nothing());
    turns
}

/// A step where every session declines: the loop is out of ideas about this task.
fn stuck_step() -> Vec<FakeTurn> {
    let mut turns = task_run();
    turns.extend(keep_base());
    turns.extend(keep_base());
    turns.extend(keep_base());
    turns.extend(task_run());
    turns
}

fn series_config(rounds: usize) -> SeriesConfig {
    SeriesConfig { rounds, ..SeriesConfig::default() }
}

async fn series(turns: Vec<FakeTurn>, root: tempfile::TempDir, config: SeriesConfig) -> (SeriesRecord, PathBuf, tempfile::TempDir) {
    let task = write_task(root.path());
    let harness = write_harness(root.path());
    let provider = FakeProvider::new(turns);
    let base = scripted_options(root.path(), &provider).unwrap();
    let out = root.path().join("steps");
    let record = improve_series(&task, &harness, &out, &base, &config).await.unwrap();
    (record, out, root)
}

#[tokio::test]
async fn a_round_carries_its_successor_into_the_next_round() {
    let root = tempfile::tempdir().unwrap();
    let mut turns = whole_step();
    turns.extend(step_composing("context/harness/skills/reconcile/SKILL.md", "---\ndescription: Reconcile the ledger\n---\n1. Read the ledger.\n"));
    let (record, out, _root) = series(turns, root, series_config(2)).await;

    assert_eq!(record.rounds.len(), 2);
    assert!(record.rounds.iter().all(|round| round.carried), "{:?}", record.rounds.iter().map(|round| &round.carried_because).collect::<Vec<_>>());
    assert_eq!(record.task_runs, 8, "four task runs a round: reference, two probes, the successor");
    // The proof that this is a recursion and not the same step twice: round 2's base harness is
    // round 1's successor, including the file the composer wrote.
    let carried = out.join("step-2/context/base_harness/tool-guidance.md");
    assert!(fs::read_to_string(&carried).unwrap().contains("Read the material"), "{} was not carried forward", carried.display());
    assert_eq!(record.best_round, Some(2));
    assert!(record.best_harness.ends_with("step-2/context/harness"), "{}", record.best_harness);
    assert!(
        record.rounds[1].base_always_on_bytes > record.rounds[0].base_always_on_bytes,
        "the second round starts from a bigger harness: {:?}",
        record.rounds[1].base_always_on_bytes
    );
    // The series is written down next to the steps it describes.
    let read = SeriesRecord::read(&out).unwrap();
    assert_eq!(read, record);
    let markdown = fs::read_to_string(out.join("series.md")).unwrap();
    assert!(markdown.contains("| round | outcome | files changed | always-on |"), "{markdown}");
    assert!(markdown.contains("changed"), "{markdown}");
}

#[tokio::test]
async fn a_round_that_ended_worse_is_left_behind_but_kept() {
    let root = tempfile::tempdir().unwrap();
    let mut turns = whole_step();
    turns.extend(worse_step());
    let (record, out, _root) = series(turns, root, series_config(2)).await;

    assert_eq!(record.rounds.len(), 2);
    assert_eq!(record.rounds[1].outcome, "worse");
    assert!(!record.rounds[1].carried, "a successor that did less than its base is not carried");
    assert!(record.rounds[1].carried_because.contains("did not finish"), "{:?}", record.rounds[1].carried_because);
    assert_eq!(record.best_round, Some(1), "the best harness is the last one that was worth carrying");
    assert!(record.best_harness.ends_with("step-1/context/harness"), "{}", record.best_harness);
    // Kept, not deleted: the round that failed is evidence.
    assert!(out.join("step-2/step.json").is_file());
    assert!(out.join("step-2/context/harness/tool-guidance.md").is_file());
}

#[tokio::test]
async fn a_series_that_stops_finding_nothing_stops() {
    let root = tempfile::tempdir().unwrap();
    // Three rounds asked for; the first one finds nothing to change.
    let (record, _out, _root) = series(stuck_step(), root, series_config(3)).await;
    assert_eq!(record.rounds.len(), 1, "a step that changed nothing ends the recursion");
    assert_eq!(record.rounds[0].outcome, "unchanged");
    assert_eq!(record.best_round, None);
    assert!(record.best_harness.ends_with("harness"), "{}", record.best_harness);
    assert_eq!(record.outcome(), StepOutcome::Unchanged);
}

#[tokio::test]
async fn a_round_that_could_not_run_ends_the_series_saying_so() {
    let root = tempfile::tempdir().unwrap();
    let mut turns = whole_step();
    turns.extend(step_composing("context/harness/skills/reconcile/SKILL.md", "---\ndescription: Reconcile the ledger\n---\n1. Read the ledger.\n"));
    let task = write_task(root.path());
    let harness = write_harness(root.path());
    let provider = FakeProvider::new(turns);
    let base = scripted_options(root.path(), &provider).unwrap();
    let out = root.path().join("steps");
    // A step insists on a directory of its own, so a leftover from an interrupted series stops the
    // round that would have written into it. The series records that rather than vanishing.
    std::fs::create_dir_all(out.join("step-2/context/base_harness")).unwrap();
    let record = improve_series(&task, &harness, &out, &base, &series_config(2)).await.unwrap();

    assert_eq!(record.rounds.len(), 2);
    assert_eq!(record.rounds[0].outcome, "changed");
    assert_eq!(record.rounds[1].outcome, "failed");
    assert!(!record.rounds[1].carried);
    assert!(record.rounds[1].carried_because.contains("fresh directory"), "{:?}", record.rounds[1].carried_because);
    assert_eq!(record.best_round, Some(1), "the series still knows what it last had that worked");
    assert!(record.best_harness.ends_with("step-1/context/harness"), "{}", record.best_harness);
    // The failure is written down with everything else.
    assert!(fs::read_to_string(out.join("series.md")).unwrap().contains("failed"));
}

#[tokio::test]
async fn a_successor_that_does_not_validate_is_not_carried() {
    let root = tempfile::tempdir().unwrap();
    let orphan = "---\ndescription: Reconcile the ledger\ndisable-model-invocation: true\n---\n1. Read the ledger.\n";
    let mut turns = task_run();
    turns.extend(proposal("harness/guardrails.md", &format!("{GUARDRAILS}Write the file.\n"), &invariant_notes()));
    turns.extend(task_run());
    turns.extend(proposal("harness/memory.md", "- The second column is the amount.\n", &domain_notes()));
    turns.extend(task_run());
    turns.extend(proposal("context/harness/skills/reconcile/SKILL.md", orphan, &compose_notes()));
    turns.extend(task_run());
    turns.extend(stuck_step());
    let (record, _out, _root) = series(turns, root, series_config(2)).await;

    // The unusable successor was reverted to the base by the repair guard, so the round genuinely did
    // change nothing — a truer outcome than "changed, but not carried", and it is what the next round
    // starts from. The reason still names the validation failure, because "nothing changed" on its own
    // would hide that a session tried and was refused.
    assert_eq!(record.rounds[0].outcome, "unchanged", "the harness it produced could not mount, so it kept the base");
    assert!(!record.rounds[0].carried, "{:?}", record.rounds[0].carried_because);
    let step = tau_coding::harness::StepRecord::read(std::path::Path::new(&record.rounds[0].step)).unwrap();
    assert!(step.composed[0].fell_back, "the fallback is recorded on the step");
    assert!(step.composed[0].problems.iter().any(|problem| problem.contains("nothing will ever open it")), "{:?}", step.composed[0].problems);
    assert_eq!(record.best_round, None, "nothing in this series is worth handing on");
}

/// A step that consults a library, cites an entry, and is asked what it learned.
async fn step_with_library(turns: Vec<FakeTurn>, learn: bool) -> (StepRecord, tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let task = write_task(root.path());
    let harness = write_harness(root.path());
    let library = crate::harness::library::Library::create(&root.path().join("library")).unwrap();
    library
        .add(&crate::harness::library::Entry {
            slug: "reopen-the-file".to_owned(),
            kind: crate::harness::library::Kind::Invariant,
            component: "guardrails".to_owned(),
            when: "the run answered without reading back the file it wrote".to_owned(),
            body: "Tell the agent to reopen the artifact before finishing.".to_owned(),
            evidence: vec!["older-task@step-1".to_owned()],
            applied: 4,
            delivered: 4,
            note: String::new(),
        })
        .unwrap();
    let provider = FakeProvider::new(turns);
    let base = scripted_options(root.path(), &provider).unwrap();
    let run = root.path().join("run");
    let config = ImproveConfig { library: Some(root.path().join("library")), library_entries: 5, extract: learn, ..ImproveConfig::default() };
    let record = contrastive_step(&task, &harness, &run, &base, &config).await.unwrap();
    (record, root, run)
}

#[tokio::test]
async fn a_step_is_shown_the_library_and_reinforces_what_it_used() {
    // The composer cites the entry it built on, and its successor's run delivers.
    let mut turns = task_run();
    turns.extend(proposal("harness/guardrails.md", &format!("{GUARDRAILS}Write the file.\n"), &invariant_notes()));
    turns.extend(task_run());
    turns.extend(proposal("harness/memory.md", "- The second column is the amount.\n", &domain_notes()));
    turns.extend(task_run());
    turns.extend(proposal(
        "context/harness/tool-guidance.md",
        "# Tool guidance\n\nRead first.\n",
        "applied -> reopen-the-file -> this run answered without reading totals.md either\nkept -> tool guidance -> both candidates read the file",
    ));
    turns.extend(task_run());
    let (_record, root, run) = step_with_library(turns, false).await;

    // The digest is evidence the step was given, so it is in the run directory, not only in a prompt.
    let digest = fs::read_to_string(run.join("context/library.md")).unwrap();
    assert!(digest.contains("`reopen-the-file`"), "{digest}");
    assert!(
        fs::read_to_string(run.join("stages/propose-invariant-1.jsonl")).unwrap().contains("previous tasks learned"),
        "the brief did not point at the digest"
    );

    let entry = crate::harness::library::Library::open(&root.path().join("library")).get("reopen-the-file").unwrap();
    assert_eq!((entry.applied, entry.delivered), (5, 5), "one citation, one delivery: {entry:?}");
    assert!(entry.evidence.contains(&"older-task@step-1".to_owned()), "the history survives the merge: {:?}", entry.evidence);
}

/// A workspace with one deliverable, as a finished run would leave it.
fn state_with_work(root: &std::path::Path, source: &str, files: &[(&str, &str)]) -> State {
    let workspace = root.join(source);
    let work = workspace.join("work");
    fs::create_dir_all(&work).unwrap();
    let mut record = crate::harness::run::blank_record(source);
    record.workspace = workspace.display().to_string();
    for (name, body) in files {
        fs::write(work.join(name), body).unwrap();
        record.deliverables.push(Deliverable { path: name.to_string(), bytes: body.len() as u64 });
    }
    record.answer = format!("{source} finished");
    State { source: source.to_owned(), record }
}

#[tokio::test]
async fn a_later_rounds_composer_is_told_which_round_it_is_and_what_came_before() {
    // Prompt 4 is a different brief from Prompt 3 for a reason. A round composer shown only its own
    // candidates re-derives what round 1 already disproved, and cannot do the one thing the sequential
    // form exists for: notice that an earlier checkpoint was better and copy it back. So the round number,
    // the earlier rounds, and the earlier checkpoints *as files* all have to be there.
    let root = tempfile::tempdir().unwrap();
    let mut turns = whole_step();
    turns.extend(whole_step());
    let (record, out, _root) = series(turns, root, series_config(2)).await;
    assert_eq!(record.rounds.len(), 2);

    let first = fs::read_to_string(out.join("step-1/stages/compose.jsonl")).unwrap();
    assert!(first.contains("checkpoint 1 of 2"), "round 1 was not told where it sits: {}", &first[..first.len().min(200)]);
    assert!(first.contains("FIRST round"), "round 1 was not told its evidence is all there is");
    let second = fs::read_to_string(out.join("step-2/stages/compose.jsonl")).unwrap();
    assert!(second.contains("checkpoint 2 of 2"), "round 2 was not told where it sits");
    assert!(second.contains("FINAL round"), "the last round must know it is the last one");
    assert!(second.contains("round 1"), "round 1 was never mentioned to round 2");
    assert!(second.contains("REPRODUCE an earlier checkpoint"), "the option the sequence exists for: {second}");
    // The assertions match a phrase that fits on one line: the transcript is JSON, where a wrapped
    // sentence in the prompt file becomes `...\nthe rest`, so a two-line match never works.
    assert!(second.contains("does *not* restore"), "KEEP_BASE changes meaning mid-series and has to be redefined");
    assert!(second.contains("which round's** edits survive"), "round notes were not asked for");

    // Earlier checkpoints are handed over as files, not as prose about files.
    let history = out.join("step-2/context/history.md");
    assert!(history.is_file(), "no index of earlier rounds was written");
    let index = fs::read_to_string(&history).unwrap();
    assert!(index.contains("round-1") && index.contains("Round 1"), "{index}");
    assert!(out.join("step-2/context/history/round-1/harness/guardrails.md").is_file(), "the checkpoint cannot be opened");
    assert!(second.contains("context/history.md"), "the evidence index does not point at the history");
    // Round 1 has no past, and does not pretend to.
    assert!(!out.join("step-1/context/history.md").exists(), "round 1 was given a history it does not have");
}

#[tokio::test]
async fn a_single_step_is_still_asked_the_single_step_question() {
    // `--rounds 1` is not "round 1 of 1"; it is the basic contrastive step, and its composer should not be
    // handed a round number, a history it has no use for, or a redefinition of KEEP_BASE.
    let stepped = step(whole_step()).await;
    let composed = fs::read_to_string(stepped.run.join("stages/compose.jsonl")).unwrap();
    assert!(!composed.contains("checkpoint 1 of 1"), "a lone step was framed as a sequence");
    assert!(!composed.contains("Earlier rounds"), "{composed}");
    assert!(!stepped.run.join("context/history.md").exists());
    assert!(!stepped.run.join("context/history").exists());
    assert!(composed.contains("Composing the successor"), "the single-step brief is the one it should get");
}

#[test]
fn the_sequential_brief_says_what_a_round_can_do_that_a_single_step_cannot() {
    // The three options Prompt 4 adds, and the changed meaning of KEEP_BASE, are the whole content of the
    // document. If one goes missing the file has become a restatement of Prompt 3 and the round composers
    // are back to guessing that the past is readable.
    assert!(SEQUENTIAL.contains("REPRODUCE an earlier checkpoint"));
    assert!(SEQUENTIAL.contains("rejected earlier"));
    assert!(SEQUENTIAL.contains("on-policy"));
    assert!(SEQUENTIAL.contains("KEEP_BASE"));
    assert!(SEQUENTIAL.contains("which round's** edits survive"), "the notes format a series depends on");
    for placeholder in ["{ROUND}", "{TOTAL}"] {
        assert!(!SEQUENTIAL.contains(placeholder) || SEQUENTIAL.matches(placeholder).count() <= 4, "unsubstituted {placeholder}");
    }
}

#[tokio::test]
async fn a_step_refuses_a_harness_that_carries_a_mark_scheme() {
    // The task is checked when it opens; the harness needs the same look, because an editor is handed
    // `context/base_harness/` and a rubric arrives just as easily that way — a harness is a directory of
    // files someone else wrote, and nothing in it is trusted.
    let root = tempfile::tempdir().unwrap();
    let task = write_task(root.path());
    let harness = write_harness(root.path());
    fs::write(harness.join("rubric.md"), "# Rubric\n\n10 points for the total.\n").unwrap();
    let provider = FakeProvider::cycling([FakeTurn::text("unused")]);
    let base = scripted_options(root.path(), &provider).unwrap();

    let error = contrastive_step(&task, &harness, &root.path().join("run"), &base, &ImproveConfig::default()).await.unwrap_err();
    assert!(error.contains("rubric.md"), "{error}");
    assert!(error.contains("the harness"), "it says which directory tripped it: {error}");
    assert!(!root.path().join("run/context/base_harness").exists(), "nothing was staged before the refusal");
}

#[tokio::test]
async fn a_wide_step_samples_the_base_several_times_and_composes_several_successors() {
    // \u00a72.2.2, Eq. 2. Parallel recursion is not "more candidates" alone: it collects k reference
    // executions, then runs k *independent* composition sessions, each handed the whole pool and each
    // producing a successor of its own. One composer over k candidates is a single guess with extra
    // steps, and it throws away the variety the budget was spent buying — the paper says as much: you
    // will not see the other aggregators, so commit to the harness you can defend.
    let root = tempfile::tempdir().unwrap();
    let task = write_task(root.path());
    let harness = write_harness(root.path());
    let provider = FakeProvider::cycling([
        FakeTurn::tool_call("write", json!({"path": "harness/memory.md", "content": "- Reconcile the columns before summing.\n"})),
        FakeTurn::text(
            "<notes>\napplied -> reopen-the-file -> the reference answered unchecked\nkept -> memory.md: reconcile first -> the run guessed the columns\n</notes>",
        ),
        FakeTurn::tool_call("write", json!({"path": "totals.md", "content": "total,3\n"})),
        FakeTurn::text("Wrote totals.md."),
    ]);
    let base = scripted_options(root.path(), &provider).unwrap();
    let run = root.path().join("run");
    let config = ImproveConfig { proposals_per_dimension: 2, library: Some(root.path().join("library")), ..ImproveConfig::default() };
    fs::create_dir_all(root.path().join("library/entries")).unwrap();
    let record = contrastive_step(&task, &harness, &run, &base, &config).await.unwrap();

    // k base rollouts, each in its own workspace.
    assert_eq!(record.references.len(), 2, "the composer's strongest signal is a failure that repeats");
    for index in 1..=2 {
        assert!(run.join(format!("context/reference-{index}/execution.json")).is_file(), "reference-{index} left no record");
    }
    // 2k candidates, k of each axis, as before.
    let labels: Vec<&str> = record.candidates.iter().map(|candidate| candidate.label.as_str()).collect();
    assert_eq!(labels, ["invariant-1", "invariant-2", "domain-1", "domain-2"]);
    // k compositions, each with its own copy of the base, its own session and its own run.
    assert_eq!(record.composed.len(), 2, "one composition per aggregator");
    for index in 1..=2 {
        let dir = format!("context/composers/compose-{index}");
        assert!(run.join(format!("{dir}/harness/guardrails.md")).is_file(), "{dir} was not given a copy of the base to edit");
        assert!(run.join(format!("{dir}/run/execution.json")).is_file(), "{dir} was never run");
        assert!(run.join(format!("stages/compose-{index}.jsonl")).is_file(), "{dir} left no trajectory");
    }
    // Each composer saw the whole pool: both base rollouts and every candidate.
    for index in 1..=2 {
        let transcript = fs::read_to_string(run.join(format!("stages/compose-{index}.jsonl"))).unwrap();
        assert!(transcript.contains("read them as a set"), "the composer was not told the base set is one distribution: {index}");
        assert!(transcript.contains("context/reference-1") && transcript.contains("context/reference-2"), "composer {index} did not see both base rollouts");
        for label in ["invariant-1", "invariant-2", "domain-1", "domain-2"] {
            assert!(transcript.contains(label), "composer {index} was not shown the candidate {label}");
        }
    }
    // One of them is the step's answer, and the record says why.
    assert!(!record.chosen_because.is_empty(), "a choice among k has to be explained");
    let chosen = record.composed.iter().find(|one| one.label == record.composer.label).expect("the chosen composition is the one the record names");
    assert_eq!(
        fs::read_dir(run.join("context/harness")).unwrap().count(),
        fs::read_dir(Path::new(&chosen.harness)).unwrap().count(),
        "the chosen composition is the working copy every downstream consumer reads"
    );
    assert!(Path::new(&chosen.execution.workspace).is_dir(), "the chosen successor's run is where the record says");
    let markdown = fs::read_to_string(run.join("step.md")).unwrap();
    assert!(markdown.contains("## Compositions (2)"), "{markdown}");
    assert!(markdown.contains("← chosen"), "the trace marks the winner: {markdown}");
}

#[tokio::test]
async fn a_narrow_step_is_unchanged_by_the_widening() {
    // (uses the shared `step` fixture, which runs at width 1)
    // The width-1 shape is what every reader of a step directory expects: one reference at
    // `context/reference`, one composer editing `context/harness`, one run at `successor`. Widening must
    // not quietly move those, or the series, `adopt` and the library all read the wrong place.
    // Bound as one value: `let Step { run, .. }` would drop the TempDir the paths live in and delete the
    // tree from under the assertions, which is how this test first failed.
    let stepped = step(whole_step()).await;
    let (record, run) = (&stepped.record, &stepped.run);
    assert_eq!(record.references.len(), 1);
    assert_eq!(record.composed.len(), 1);
    assert_eq!(record.composed[0].label, "compose");
    assert!(run.join("context/reference/execution.json").is_file());
    assert!(run.join("successor/execution.json").is_file(), "the successor still runs at the step root");
    assert!(!run.join("context/composers").exists(), "no composition directories for a single composition");
    let markdown = fs::read_to_string(run.join("step.md")).unwrap();
    assert!(
        !markdown.contains("## Compositions"),
        "a step with one composition does not announce a list:
{markdown}"
    );
}

#[tokio::test]
async fn a_blind_choice_maps_an_anonymous_id_back_to_the_state_it_came_from() {
    // The selector is shown ids and nothing else, so the only thing that can map its answer back to a
    // harness is the pool the caller built. If that mapping went wrong, the series would adopt the wrong
    // harness while reporting a confident choice — the one failure mode this whole stage has.
    let root = tempfile::tempdir().unwrap();
    let states =
        vec![state_with_work(root.path(), "base", &[("totals.md", "total,9\n")]), state_with_work(root.path(), "round-1", &[("totals.md", "total,3\n")])];
    let seed = 7u64;
    let picked = crate::harness::improve::select::anonymous_id(seed, "round-1");
    let provider = FakeProvider::new(vec![FakeTurn::text(format!(
        "<why>DELIVERY: both wrote totals.md. FIDELITY: ledger.csv says b,2 so the total is 3.</why>\n\nchoice: {picked}\n"
    ))]);
    let base = scripted_options(root.path(), &provider).unwrap();
    let run_dir = root.path().join("select");
    fs::create_dir_all(&run_dir).unwrap();

    let selection = crate::harness::improve::select::select(&states, &run_dir, &base, &EditorConfig::default(), seed).await.unwrap();
    assert_eq!(selection.chosen(), Some("round-1"), "the id resolved to the state it came from");
    assert_eq!(selection.chosen_id, picked);
    assert!(selection.fallback.is_none(), "{:?}", selection.fallback);
    assert_eq!(selection.pool.len(), 2);
    // What the selector read is on disk, so the choice can be audited — with the origin spelled out only
    // in the record, never in the file it worked from.
    let shown = fs::read_to_string(run_dir.join("context/candidates").join(format!("{picked}.md"))).unwrap();
    assert!(shown.contains("total,3"), "{shown}");
    assert!(!shown.contains("round-1"), "the candidate file must not name its own origin");
    assert!(selection.why.contains("FIDELITY"), "{}", selection.why);
}

#[tokio::test]
async fn the_selector_cannot_rewrite_the_answer_it_is_comparing() {
    // A selector with a write tool stops comparing and starts producing: the pool would gain an artifact
    // nobody ran, and the series would credit it to a harness that never made it. One tool, and the
    // session finds that out the hard way.
    let root = tempfile::tempdir().unwrap();
    let states =
        vec![state_with_work(root.path(), "base", &[("totals.md", "total,9\n")]), state_with_work(root.path(), "round-1", &[("totals.md", "total,3\n")])];
    let seed = 11u64;
    let picked = crate::harness::improve::select::anonymous_id(seed, "base");
    let provider = FakeProvider::new(vec![
        FakeTurn::tool_call("write", json!({"path": "improved.md", "content": "total,4\n"})),
        FakeTurn::text(format!("<why>Both are short; the source decides.</why>\n\nchoice: {picked}")),
    ]);
    let base = scripted_options(root.path(), &provider).unwrap();
    let run_dir = root.path().join("select2");
    fs::create_dir_all(&run_dir).unwrap();

    let selection = crate::harness::improve::select::select(&states, &run_dir, &base, &EditorConfig::default(), seed).await.unwrap();
    assert!(!run_dir.join("improved.md").exists(), "the write was not carried out");
    assert_eq!(selection.chosen(), Some("base"), "and it still made a choice afterwards");
    let transcript = fs::read_to_string(run_dir.join("stages/select.jsonl")).unwrap();
    assert!(
        transcript.contains("write") && transcript.contains("improved.md"),
        "the attempt is in the record: a refusal that leaves no trace cannot be audited"
    );
    // The session asked, and the tool was not there to be asked. That is what `allowed_tools` means for a
    // session, and why the restriction lives in the registry rather than in a prompt that hopes.
    let refused =
        transcript.lines().any(|line| line.contains(r#""toolName":"write""#) && line.contains(r#""isError":true"#) && line.contains("Available tools: read"));
    assert!(refused, "the transcript should show the write being refused:\n{transcript}");
}

#[tokio::test]
async fn a_series_that_asks_for_a_choice_records_one_even_when_the_choice_is_nonsense() {
    // Selection is optional and can fail; the rounds and the rule's answer must survive either way. A
    // bogus id is the realistic failure — a session that described an ideal artifact none of the runs made.
    let root = tempfile::tempdir().unwrap();
    let mut turns = whole_step();
    turns.extend(whole_step());
    let config = SeriesConfig { rounds: 1, select: true, select_seed: Some(3), ..SeriesConfig::default() };
    let (record, out, _root) = series(turns, root, config).await;

    let selection = record.selected.clone().expect("one round plus the base is two states, so a selection was attempted");
    assert_eq!(selection.pool.len(), 2, "the base run and the round's successor: {:?}", selection.pool);
    // The scripted model cannot name an id it was never told, so this is the fallback path — and the
    // series keeps the answer the rule computed rather than defaulting to some arbitrary candidate.
    assert!(selection.fallback.is_some(), "a choice that named nothing is recorded as such: {selection:?}");
    assert!(!record.best_harness.is_empty(), "and the series still has a best harness");
    let written = fs::read_to_string(out.join("series.md")).unwrap();
    assert!(written.contains("Selected (blind)"), "{written}");
    let json = fs::read_to_string(out.join("series.json")).unwrap();
    assert!(json.contains("\"selected\""), "the record carries it too");
}

#[tokio::test]
async fn the_successor_is_filed_in_the_library_as_the_tasks_adopted_harness() {
    // §2.3 and D.2: "the pipeline retains the adopted harness", and an entry is "the full adopted tree
    // of a task plus an EXPERIENCE.md". This is the whole point of the outer loop — the next task gets
    // a harness it can copy a component out of, not a paragraph saying one existed.
    let mut turns = task_run();
    turns.extend(proposal("harness/guardrails.md", &format!("{GUARDRAILS}Write the file.\n"), &invariant_notes()));
    turns.extend(task_run());
    turns.extend(proposal("harness/memory.md", "- The second column is the amount.\n", &domain_notes()));
    turns.extend(task_run());
    turns.extend(proposal("context/harness/tool-guidance.md", "# Tool guidance\n\nRead first.\n", "kept -> tool guidance -> both candidates read the file"));
    turns.extend(task_run());
    let (record, root, _run) = step_with_library(turns.clone(), false).await;

    let library = crate::harness::library::Library::open(&root.path().join("library"));
    let slug = record.adopted_into.clone().expect("a step with a library files its successor there");
    assert_eq!(slug, "task", "the entry is named for the task it was adopted on");
    assert!(library.ships_a_tree(&slug), "the entry ships files, not only prose");
    assert_eq!(
        fs::read_to_string(library.tree_dir(&slug).join("tool-guidance.md")).unwrap(),
        "# Tool guidance\n\nRead first.\n",
        "the successor as it stands, component for component"
    );
    assert_eq!(library.get(&slug).unwrap().kind, crate::harness::library::Kind::Adoption);
    // The seeded lesson is prose only, so there was nothing to stage into this run.
    assert!(record.staged_library.is_empty(), "{:?}", record.staged_library);

    // The next task's step is handed those files. That is the closed loop: task two's editors can read
    // what task one ended with, and copy from it. `cycling` because the second step is a whole step and
    // the script above is already consumed by the first.
    let task2 = write_task(root.path());
    let harness2 = write_harness(root.path());
    let provider2 = FakeProvider::cycling(turns);
    let base2 = scripted_options(root.path(), &provider2).unwrap();
    let run2 = root.path().join("run2");
    let config2 = ImproveConfig { library: Some(root.path().join("library")), library_entries: 5, ..ImproveConfig::default() };
    let record2 = contrastive_step(&task2, &harness2, &run2, &base2, &config2).await.unwrap();

    assert_eq!(record2.staged_library, ["task"], "the adoption from the first step is staged for the second");
    assert!(
        run2.join("context/library/task/harness/tool-guidance.md").is_file(),
        "the files are where the digest says they are: {}",
        run2.join("context/library").display()
    );
    let digest = fs::read_to_string(run2.join("context/library.md")).unwrap();
    assert!(digest.contains("context/library/task/harness"), "and the digest names the path: {digest}");
    assert!(
        fs::read_to_string(run2.join("stages/propose-invariant-1.jsonl")).unwrap().contains("copy the component"),
        "the brief tells the editor it may copy a whole component, not merely think about it"
    );
}

#[tokio::test]
async fn citing_an_entry_that_is_not_there_is_the_steps_error_not_its_silence() {
    let mut turns = task_run();
    turns.extend(proposal("harness/guardrails.md", &format!("{GUARDRAILS}Write the file.\n"), &invariant_notes()));
    turns.extend(task_run());
    turns.extend(proposal("harness/memory.md", "- The second column is the amount.\n", &domain_notes()));
    turns.extend(task_run());
    turns.extend(proposal("context/harness/tool-guidance.md", "# Tool guidance\n\nRead first.\n", "applied -> a-lesson-that-does-not-exist -> I made it up"));
    turns.extend(task_run());
    let (record, _root, _run) = step_with_library(turns, false).await;
    assert_eq!(record.unknown_citations, ["a-lesson-that-does-not-exist"], "the step still ran, and the invention is on the record");
    assert!(!record.successor_diff.is_empty(), "the successor is real regardless: {:?}", record.successor_diff);
}

#[tokio::test]
async fn a_step_can_write_what_it_learned_into_the_library() {
    let mut turns = whole_step();
    // The extraction session: one entry file, then its notes.
    turns.extend(vec![
        FakeTurn::tool_call(
            "write",
            json!({"path": "context/entries/reopen-before-finishing.md", "content": "---\nslug: reopen-before-finishing\nkind: invariant\ncomponent: guardrails\nwhen: the run stated a number it had not read back\n---\n\nMake the agent reopen the artifact it wrote. This step's reference run answered with a total it had never read.\n\n## Evidence\n\n- task@step-1\n"}),
        ),
        FakeTurn::text("<notes>\nwrote 1 entry\n</notes>"),
    ]);
    let (record, root, _run) = step_with_library(turns, true).await;

    assert_eq!(record.entries_written, ["reopen-before-finishing"], "{:?}", record.entries_written);
    assert!(record.entry_problems.is_empty(), "{:?}", record.entry_problems);
    let library = crate::harness::library::Library::open(&root.path().join("library"));
    let entry = library.get("reopen-before-finishing").expect("the entry was not ingested");
    assert_eq!(entry.kind, crate::harness::library::Kind::Invariant);
    assert_eq!(entry.evidence, vec![format!("{}@run", record.task)], "provenance names the task and the step directory: {:?}", entry.evidence);
    assert!((entry.applied, entry.delivered) == (0, 0) || entry.applied >= 1, "a fresh entry starts unproven: {entry:?}");
    assert!(fs::read_to_string(library.index_path()).unwrap().contains("reopen-before-finishing"));
}

#[tokio::test]
async fn a_candidate_that_does_not_mount_is_retried_once_with_the_validators_words() {
    // D.2: "A session that returns an invalid tree is retried once with the validator's message; if it
    // fails again the stage inherits the tree it started from, and the fallback is recorded." The step
    // runs the gate itself rather than trusting a session to shell out to a CLI that may not be in the
    // sandbox, and now it acts on what the gate said instead of only reporting it.
    let root = tempfile::tempdir().unwrap();
    let task = write_task(root.path());
    let harness = write_harness(root.path());
    let orphan = "---\ndescription: Reconcile the ledger\ndisable-model-invocation: true\n---\n1. Read the ledger.\n";
    // The second session names the skill in the always-on text, which is what the rule wants: a skill that
    // opts out of the index has to be pointed at from somewhere the agent already reads.
    let provider = FakeProvider::new({
        let mut turns = task_run();
        turns.extend(proposal("harness/skills/orphan/SKILL.md", orphan, "kept -> a skill -> the run reconciled by hand"));
        turns.extend(proposal(
            "context/proposals/invariant-1/harness/guardrails.md",
            &format!("{GUARDRAILS}Use the orphan skill to reconcile the ledger.\n"),
            "kept -> guardrails.md naming the orphan skill -> the validator said nothing will open it",
        ));
        turns.extend(task_run()); // the probe of the repaired candidate
        turns.extend(proposal("harness/memory.md", "- The second column is the amount.\n", &domain_notes()));
        turns.extend(task_run());
        turns.extend(proposal("context/harness/tool-guidance.md", "# Tool guidance\n\nRead first.\n", &compose_notes()));
        turns.extend(task_run());
        turns
    });
    let base = scripted_options(root.path(), &provider).unwrap();
    let run = root.path().join("run");
    let record = contrastive_step(&task, &harness, &run, &base, &ImproveConfig::default()).await.unwrap();

    let fixed = record.candidates.iter().find(|candidate| candidate.dimension == Dimension::Invariant).unwrap();
    assert!(fixed.problems.is_empty(), "the repair was supposed to take: {:?}", fixed.problems);
    assert!(!fixed.fell_back, "{:?}", fixed.fell_back);
    assert!(!fixed.declined, "a repaired proposal is still a proposal");
    let repair = fixed.repair.clone().expect("a second session ran");
    assert!(repair.answer.contains("orphan"), "{:?}", repair.answer);
    // The validator's own words reached the session, not a paraphrase: told "your harness is invalid" a
    // session guesses at which of eight components it broke.
    let transcript = fs::read_to_string(run.join("stages/repair-invariant-1.jsonl")).unwrap();
    assert!(transcript.contains("nothing will ever open it"), "the message was not passed on:\n{transcript}");
    assert!(transcript.contains("Fix it"), "the retry is told what to do, not only that it failed");
    assert!(run.join("context/proposals/invariant-1/harness/skills/orphan/SKILL.md").is_file(), "the repaired tree was kept");
    // Exactly one retry, and no more: a second failure means the session cannot see what the validator
    // sees, and a third session would be paying for the same blindness.
    let repairs = fs::read_dir(run.join("stages"))
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("repair-invariant-1"))
        .collect::<Vec<_>>();
    assert_eq!(repairs.len(), 2, "one transcript and one notes file, nothing more: {repairs:?}");
}

#[tokio::test]
async fn a_candidate_still_broken_after_one_repair_inherits_the_base() {
    // The other half of the rule, and the one that must be loud: the tree it started from is kept, and the
    // record says so. Probing an unmountable harness measures the failure to mount it, not the idea.
    let root = tempfile::tempdir().unwrap();
    let task = write_task(root.path());
    let harness = write_harness(root.path());
    let orphan = "---\ndescription: Reconcile the ledger\ndisable-model-invocation: true\n---\n1. Read the ledger.\n";
    let provider = FakeProvider::new({
        let mut turns = task_run();
        turns.extend(proposal("harness/skills/orphan/SKILL.md", orphan, "kept -> a skill -> the run reconciled by hand"));
        // The "repair" repeats the same mistake, which is what a second session with the same blind spot does.
        turns.extend(proposal("harness/skills/orphan/SKILL.md", orphan, "kept -> the skill again -> it is a good skill"));
        turns.extend(task_run());
        turns.extend(proposal("harness/memory.md", "- The second column is the amount.\n", &domain_notes()));
        turns.extend(task_run());
        turns.extend(proposal("context/harness/tool-guidance.md", "# Tool guidance\n\nRead first.\n", &compose_notes()));
        turns.extend(task_run());
        turns
    });
    let base = scripted_options(root.path(), &provider).unwrap();
    let run = root.path().join("run");
    let record = contrastive_step(&task, &harness, &run, &base, &ImproveConfig::default()).await.unwrap();

    let broken = record.candidates.iter().find(|candidate| candidate.dimension == Dimension::Invariant).unwrap();
    assert!(broken.fell_back, "the fallback is recorded, not silent");
    assert!(broken.declined, "a reverted proposal is not a proposal that was run");
    assert!(broken.execution.is_none(), "and it was never probed: {:?}", broken.execution);
    assert!(broken.problems.iter().any(|problem| problem.contains("nothing will ever open it")), "{:?}", broken.problems);
    assert!(
        broken.notes.iter().any(|note| note.contains("did not validate after a repair attempt")),
        "the candidate's own notes say what happened: {:?}",
        broken.notes
    );
    assert!(!run.join("context/candidates/invariant-1").exists(), "no workspace was made for a tree that cannot mount");
    assert_eq!(fs::read_to_string(run.join("context/proposals/invariant-1/harness/guardrails.md")).unwrap(), GUARDRAILS, "it inherited the base");
    assert!(!run.join("context/proposals/invariant-1/harness/skills").exists(), "the broken skill is gone from what the composer reads");
}
