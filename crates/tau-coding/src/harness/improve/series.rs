//! Steps back to back, each one starting where the last one left off.
//!
//! A single contrastive step is a weak instrument: one task, one run per candidate. What makes it
//! useful is repetition — the successor of step 1 is the base of step 2, so a harness accumulates the
//! edits that survived being run. That is also where the danger is. Each round is chosen against the
//! same task, so a series converges on *that task*: the paper's own §Limitations says as much, and it
//! is why `tau harness adopt` exists as a separate command rather than this loop writing over your
//! harness by itself.
//!
//! The series keeps every step it ran. A round that ended worse than its base is not deleted: it is
//! the evidence for the next reader's judgement about how far to trust the rest.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::harness::components::shown;
use crate::harness::improve::{ImproveConfig, StepOutcome, contrastive_step};
use crate::harness::task::Task;
use crate::session::SessionOptions;

/// How far to recurse, and what to run at each step.
#[derive(Debug, Clone)]
pub struct SeriesConfig {
    /// How many steps to run. Round 1 starts at `harness`; each later round starts at the successor
    /// of the round before it, when that successor was worth carrying forward.
    pub rounds: usize,
    /// What one step runs with.
    pub improve: ImproveConfig,
    /// Stop when a step changes nothing. A step that found nothing to change is the loop telling you
    /// it is out of ideas about this task, and every further round costs four runs of it to say the
    /// same thing again.
    pub stop_when_stuck: bool,
    /// Choose the delivered answer with a session that cannot see which harness made it. Off by default:
    /// it costs a session, and the carry-forward rule already has a deterministic answer for which round
    /// to keep. Turn it on when the rounds' *deliverables* differ in ways that rule cannot see — right
    /// numbers, wrong shape — since that is exactly what a blind comparison is for.
    pub select: bool,
    /// The seed for the selector's anonymisation. `None` uses the series' own start time, which is
    /// reproducible for a finished series; setting it makes a selection repeatable across runs, which is
    /// what you want when the same comparison is being argued about afterwards.
    pub select_seed: Option<u64>,
}

impl Default for SeriesConfig {
    fn default() -> Self {
        Self { rounds: 1, improve: ImproveConfig::default(), stop_when_stuck: true, select: false, select_seed: None }
    }
}

/// One round of the series: what it started from, what it decided, what it ended with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoundRecord {
    pub round: usize,
    /// The step directory, so the round can be opened and read in full.
    pub step: String,
    /// The harness this round improved, and what it cost to hold in context.
    pub base_harness: String,
    pub base_always_on_bytes: u64,
    /// `changed`, `unchanged`, `worse`, or `failed`.
    pub outcome: String,
    /// Why the round's successor was or was not carried into the next one.
    pub carried: bool,
    pub carried_because: String,
    pub changed_files: Vec<String>,
    pub always_on_delta: i64,
    pub successor_harness: String,
    pub successor_always_on_bytes: u64,
    /// What the successor's own run produced, and what it said.
    pub deliverables: Vec<String>,
    pub problems: Vec<String>,
    pub decisions: usize,
    pub steps: u64,
    pub cost_usd: Option<f64>,
}

/// The whole recursion: the rounds, and where to work from next.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SeriesRecord {
    pub task: String,
    /// The harness the series was handed, as a path: a reader of `series.json` needs to know what
    /// the rounds were improving, not just what it was called.
    pub started_from: String,
    pub out_dir: String,
    pub started_at: u64,
    pub finished_at: u64,
    pub rounds: Vec<RoundRecord>,
    /// The harness to use now: the last successor worth carrying forward, or the one that was handed
    /// in if none were.
    pub best_harness: String,
    pub best_round: Option<usize>,
    pub best_always_on_bytes: u64,
    /// How many task runs the series spent.
    pub task_runs: usize,
    /// The blind choice, when one was made. Absent is the normal case: selection is asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<crate::harness::improve::Selection>,
}

impl SeriesRecord {
    pub fn outcome(&self) -> StepOutcome {
        match self.rounds.last() {
            Some(round) => StepOutcome::parse(&round.outcome),
            None => StepOutcome::Unchanged,
        }
    }

    /// The record as a person reads it: the trace of the recursion, then each round.
    pub fn markdown(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("# Improvement series: {}\n\n", self.task));
        out.push_str(&format!("- started from `{}`\n", self.started_from));
        out.push_str(&format!("- rounds: {}\n", self.rounds.len()));
        out.push_str(&format!("- task runs: {}\n\n", self.task_runs));
        out.push_str("| round | outcome | files changed | always-on | carried | deliverables |\n|---|---|---|---|---|---|\n");
        for round in &self.rounds {
            out.push_str(&format!(
                "| {} | {} | {} | {} B → {} B ({:+}) | {} | {} |\n",
                round.round,
                round.outcome,
                round.changed_files.len(),
                round.base_always_on_bytes,
                round.successor_always_on_bytes,
                round.always_on_delta,
                if round.carried { "yes" } else { "no" },
                if round.deliverables.is_empty() { "none".to_owned() } else { round.deliverables.join(", ") }
            ));
        }
        out.push_str(&format!(
            "\nBest: `{}`{}\n",
            self.best_harness,
            match self.best_round {
                Some(round) => format!(", from round {round}"),
                None => " — the series changed nothing".to_owned(),
            }
        ));
        if let Some(selection) = &self.selected {
            out.push_str(&format!("\nSelected (blind): {}\n", selection.format()));
            if !selection.why.is_empty() {
                out.push_str(&format!("\n> {}\n", selection.why.replace('\n', "\n> ")));
            }
        }
        for round in &self.rounds {
            out.push_str(&format!("\n## Round {} — {}\n\n", round.round, round.outcome));
            out.push_str(&format!("{}\n", round.carried_because));
            for line in &round.changed_files {
                out.push_str(&format!("- {line}\n"));
            }
            if round.changed_files.is_empty() {
                out.push_str("- (no files changed)\n");
            }
            for problem in &round.problems {
                out.push_str(&format!("\n**does not validate**: {problem}\n"));
            }
            out.push_str(&format!("\nStep: `{}` · {} decisions · {} task steps\n", round.step, round.decisions, round.steps));
        }
        out
    }

    pub fn write(&self, out_dir: &Path) -> Result<(), crate::harness::components::HarnessError> {
        let json =
            serde_json::to_string_pretty(self).map_err(|error| crate::harness::components::HarnessError(format!("the series cannot be written: {error}")))?;
        std::fs::write(out_dir.join("series.json"), format!("{json}\n"))
            .map_err(|error| crate::harness::components::HarnessError(format!("could not write series.json: {error}")))?;
        std::fs::write(out_dir.join("series.md"), self.markdown())
            .map_err(|error| crate::harness::components::HarnessError(format!("could not write series.md: {error}")))
    }

    pub fn read(out_dir: &Path) -> Result<Self, crate::harness::components::HarnessError> {
        let path = out_dir.join("series.json");
        let text = std::fs::read_to_string(&path).map_err(|_| crate::harness::components::HarnessError(format!("{} holds no series", shown(&path))))?;
        serde_json::from_str(&text).map_err(|error| crate::harness::components::HarnessError(format!("{}: {error}", shown(&path))))
    }
}

/// Run the steps, carrying a successor forward only when the round earned it.
///
/// The rule for carrying is not "the successor looked better". It is that the successor's own run
/// finished the task and did not break validation, because that is the only comparison this loop can
/// actually make. A round that ends `worse` leaves its successor on disk, unread by the next round.
pub async fn improve_series(task: &Task, harness: &Path, out_dir: &Path, base: &SessionOptions, config: &SeriesConfig) -> Result<SeriesRecord, String> {
    let started_at = crate::harness::run::now();
    std::fs::create_dir_all(out_dir).map_err(|error| format!("could not create {}: {error}", shown(out_dir)))?;
    let mut current = harness.to_path_buf();
    let mut rounds: Vec<RoundRecord> = Vec::new();
    let mut task_runs = 0usize;
    // A round does not adopt. The library keeps the harness the task *ended* with, and a round that
    // was not carried forward is not that; adoption happens once, after the loop, over `current`.
    let mut round_config = config.improve.clone();
    round_config.adopt = false;

    // Each round is told where it sits and what came before, so its composer is asked the sequential
    // question ("merge across rounds, reproduce an earlier checkpoint") rather than the single-step one.
    let mut prior: Vec<crate::harness::improve::PriorRound> = Vec::new();
    let total = config.rounds.max(1);
    for round in 1..=total {
        let step_dir = out_dir.join(format!("step-{round}"));
        let current_harness = crate::harness::components::Harness::open(&current).map_err(|error| error.to_string())?;
        round_config.series = Some(crate::harness::improve::SeriesPosition { round, total, prior: prior.clone() });
        let result = contrastive_step(task, &current, &step_dir, base, &round_config).await;
        let record = match result {
            Ok(record) => record,
            Err(error) => {
                // A round that could not run at all is still a round: the series says so and stops,
                // rather than carrying on from an unknown state as if nothing happened.
                rounds.push(RoundRecord {
                    round,
                    step: shown(&step_dir),
                    base_harness: shown(&current),
                    base_always_on_bytes: current_harness.cost().always_on_bytes,
                    outcome: "failed".to_owned(),
                    carried: false,
                    carried_because: format!("the step did not finish: {error}"),
                    changed_files: Vec::new(),
                    always_on_delta: 0,
                    successor_harness: String::new(),
                    successor_always_on_bytes: current_harness.cost().always_on_bytes,
                    deliverables: Vec::new(),
                    problems: vec![error],
                    decisions: 0,
                    steps: 0,
                    cost_usd: None,
                });
                break;
            }
        };
        // One reference, one run per candidate that changed something, one for the successor.
        task_runs += 2 + record.candidates.iter().filter(|candidate| candidate.execution.is_some()).count();
        let outcome = StepOutcome::of(&record);
        let successor_path = record.successor_harness();
        let successor = crate::harness::components::Harness::open(&successor_path).map(|successor| successor.cost().always_on_bytes).unwrap_or(0);
        let carried = outcome == StepOutcome::Changed && record.successor_problems.is_empty();
        let carried_because = match outcome {
            StepOutcome::Unchanged => "nothing changed, so there is nothing to carry".to_owned(),
            StepOutcome::Worse => "the successor's own run did not finish what its base's run finished".to_owned(),
            StepOutcome::Changed if !record.successor_problems.is_empty() => {
                format!("it changed the harness and ran the task, but does not validate: {}", record.successor_problems.join("; "))
            }
            StepOutcome::Changed => "the successor changed the harness and its run finished the task".to_owned(),
        };
        rounds.push(RoundRecord {
            round,
            step: shown(&step_dir),
            base_harness: shown(&current),
            base_always_on_bytes: current_harness.cost().always_on_bytes,
            outcome: outcome.code().to_owned(),
            carried,
            carried_because,
            changed_files: record.successor_diff.clone(),
            always_on_delta: record.successor_always_on_delta,
            successor_harness: shown(&successor_path),
            successor_always_on_bytes: successor,
            deliverables: record.successor.deliverables.iter().map(|deliverable| deliverable.path.clone()).collect(),
            problems: record.successor_problems.clone(),
            decisions: record.decisions.len(),
            steps: record.successor.steps,
            cost_usd: record.successor.estimated_cost,
        });
        prior.push(crate::harness::improve::PriorRound {
            round,
            step_dir: step_dir.clone(),
            // The checkpoint a later round can read or reproduce is the one that was carried; a round that
            // was not carried still has its step directory listed, so the composer can go and look at what
            // it produced — but it is not offered as a starting state.
            harness: if carried { successor_path.clone() } else { current.clone() },
            outcome: outcome.code().to_owned(),
            carried,
            summary: format!(
                "changed {} file(s); {} delivered; always-on {:+} B",
                record.successor_diff.len(),
                if record.successor.produced() { "it" } else { "nothing" },
                record.successor_always_on_delta
            ),
        });
        if carried {
            current = successor_path;
        }
        if outcome == StepOutcome::Unchanged && config.stop_when_stuck {
            break;
        }
        if outcome == StepOutcome::Changed && !record.successor_problems.is_empty() && config.stop_when_stuck {
            break;
        }
    }

    let final_harness = crate::harness::components::Harness::open(&current).map_err(|error| error.to_string())?;
    let rule_round = rounds.iter().rev().find(|round| round.carried).map(|round| round.round);
    let mut best_override: Option<String> = None;
    let mut best_round_override: Option<usize> = None;
    // Adopt the state the series ended in. The experience text is the last round's, if it wrote one: the
    // later a round ran, the more nearly it describes this harness.
    if config.improve.adopt
        && let Some(library) = config.improve.library.as_deref().map(crate::harness::library::Library::open)
    {
        let experience = rounds
            .last()
            .and_then(|round| {
                std::fs::read_to_string(Path::new(&round.step).join(format!("context/entries/{}.md", crate::harness::library::extract::ADOPTION_DRAFT))).ok()
            })
            .unwrap_or_default();
        if let Err(error) = library.adopt(&crate::harness::library::slugify(&task.label()), &current, &experience, task.prompt()) {
            // Not fatal: the series record is the more important artifact, and it is about to be
            // written. A library that could not take this tree is reported and the run goes on.
            eprintln!("tau: the adopted harness was not filed in the library: {error}");
        }
    }
    // The blind choice, if it was asked for. The pool is the executed states that exist: the reference
    // run under the harness the series *started* with, and one successor per round that was carried. That
    // mix is the point — the paper's selector is told in advance that some answers came from the
    // unmodified harness and that picking one is a valid outcome, which is the only way a comparison
    // avoids favouring the thing that looks newest.
    let mut selected = None;
    if config.select {
        let mut states: Vec<crate::harness::improve::State> = Vec::new();
        let mut harnesses: Vec<(String, PathBuf)> = vec![("base".to_owned(), harness.to_path_buf())];
        for round in &rounds {
            let Ok(step) = crate::harness::improve::StepRecord::read(Path::new(&round.step)) else { continue };
            if round.round == 1
                && let Some(reference) = step.references.first()
            {
                states.push(crate::harness::improve::State { source: "base".to_owned(), record: reference.clone() });
            }
            if round.carried {
                // Every composition this round ran, not just the one the rule chose. With `--parallel k`
                // the step produced k successors and the rule picked on facts it can see; the comparison
                // exists to judge the thing the rule cannot — which artifact is actually better — so it
                // has to be shown all of them. An older record without `composed` still offers its one.
                let wide = step.composed.len() > 1;
                if step.composed.is_empty() {
                    let source = format!("round-{}", round.round);
                    states.push(crate::harness::improve::State { source: source.clone(), record: step.successor.clone() });
                    harnesses.push((source, PathBuf::from(&round.successor_harness)));
                }
                for one in &step.composed {
                    let source = if wide { format!("round-{}-{}", round.round, one.label.replace("compose-", "")) } else { format!("round-{}", round.round) };
                    states.push(crate::harness::improve::State { source: source.clone(), record: one.execution.clone() });
                    harnesses.push((source, PathBuf::from(&one.harness)));
                }
            }
        }
        if states.len() > 1 {
            let select_dir = out_dir.join("select");
            std::fs::create_dir_all(&select_dir).map_err(|error| format!("could not create {}: {error}", shown(&select_dir)))?;
            // The seed is the series' own start, so re-reading a finished series sees the same ids.
            let seed = config.select_seed.unwrap_or(started_at);
            match crate::harness::improve::select::select(&states, &select_dir, base, &config.improve.editor, seed).await {
                Ok(choice) => {
                    // A choice moves the series' answer: `best_harness` is the harness whose artifact was
                    // picked, not the last one the rule happened to carry.
                    let mut choice = choice;
                    if let Some(source) = choice.chosen() {
                        if let Some((_, path)) = harnesses.iter().find(|(name, _)| name == source) {
                            best_override = Some(shown(path));
                            best_round_override = source.strip_prefix("round-").and_then(|word| word.parse().ok());
                        }
                        if let Some(state) = states.iter().find(|state| state.source == source) {
                            choice = choice.with_deliverables(state.record.deliverables.iter().map(|item| item.path.clone()).collect());
                        }
                    }
                    selected = Some(choice);
                }
                // A selection that could not run is reported in the record and does not undo the series:
                // the rounds, their records and the rule's answer are all still there.
                Err(error) => {
                    selected = Some(crate::harness::improve::Selection {
                        fallback: Some(error.clone()),
                        chosen_source: String::new(),
                        chosen_id: String::new(),
                        why: String::new(),
                        pool: Vec::new(),
                        deliverables: Vec::new(),
                    });
                }
            }
        }
    }

    let best_harness = best_override.unwrap_or_else(|| shown(&current));
    let best_round = best_round_override.or(rule_round);
    let best_always_on = crate::harness::components::Harness::open(&best_harness)
        .map(|opened| opened.cost().always_on_bytes)
        .unwrap_or_else(|_| final_harness.cost().always_on_bytes);
    let record = SeriesRecord {
        task: task.label(),
        started_from: shown(harness),
        out_dir: shown(out_dir),
        started_at,
        finished_at: crate::harness::run::now(),
        best_harness,
        best_round,
        best_always_on_bytes: best_always_on,
        task_runs,
        rounds,
        selected,
    };
    record.write(out_dir).map_err(|error| error.to_string())?;
    Ok(record)
}
