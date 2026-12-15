//! One contrastive improvement step: Propose, Probe, Compose.
//!
//! The setting is the open world: there is no rubric, no answer key and no grader. So the step does
//! not ask whether the answer is right. It asks what the harness *did* — runs the task under the
//! current harness, edits it in two different directions, runs each candidate under the same model
//! and the same budget, and composes a successor out of the differences between the three
//! trajectories.
//!
//! ```text
//! Propose   sessions edit copies of the harness, `proposals_per_dimension` per axis, at once
//! Probe     each edited harness runs the same task in its own workspace, at once
//! Compose   one session reads every diff and every record, and emits the successor
//! ```
//!
//! [`improve_series`] runs these back to back: the successor of one step is the base of the next,
//! which is where a harness starts to accumulate the edits that survived being run.
//!
//! The directory a step happens in is the evidence. Everything the successor was built from is a
//! file inside it, and a person can open the run long after and check whether the reasoning held:
//!
//! ```text
//! context/task.md              the request, verbatim
//! context/source/              the material the work is done from
//! context/base_harness/        what the step started from; never edited
//! context/harness/             what the session in front of you is editing
//! context/library.md           what previous tasks learned, when a library was consulted
//! context/reference/           the reference run: work/, session.jsonl, execution.json
//! context/proposals/<label>/   one session's copy of the base, which is the only thing it edits
//! context/candidates/<label>/  that proposal's run: harness/, diff.md, work/, execution.json
//! context/harness/             the composer's working copy, which becomes the successor
//! stages/<label>.jsonl         the editor sessions' own trajectories
//! step.json / step.md          the step record: every run, every decision, every note
//! ```
//!
//! The two dimensions are the paper's split: *invariant* weaknesses are agentic and recur across
//! domains — planning, tool use, context management, delegation — while *domain* weaknesses are the
//! knowledge, procedures and constraints of this kind of work. Splitting them is what makes one
//! proposal cheap enough to test: a single session asked for both tends to produce a wall of
//! always-on prose, which is the most expensive shape a harness edit can take.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::harness::components::{Harness, HarnessError, shown};
use crate::harness::run::{ExecutionRecord, Outcome, RunConfig, Workspace, execute};
use crate::harness::task::Task;
use crate::session::SessionOptions;

mod select;
mod series;
mod stage;
#[cfg(test)]
pub(crate) mod tests;

pub use select::{SELECT, Selection, State, select};
pub use series::{RoundRecord, SeriesConfig, SeriesRecord, improve_series};
use stage::write_notes;
pub use stage::{EditorConfig, StageOutcome, run_stage, run_stage_with_tools};

pub use stage::EDITOR_TOOLS;

/// The shared brief every editor session gets: the layout, the components and what they cost, the
/// three rules that discard a proposal, and the `<notes>` shape.
pub const PREAMBLE: &str = include_str!("prompts/editor.md");
/// The composer's brief, on top of the preamble.
pub const COMPOSE: &str = include_str!("prompts/compose.md");
/// The differences a round composer is told, from Prompt 4.
pub const SEQUENTIAL: &str = include_str!("prompts/sequential.md");

/// What a proposal is about. Two, deliberately: one session asked to improve everything writes prose
/// at the problem; two sessions each forced to pick one axis produce things that can be merged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Dimension {
    /// How the agent works: planning, tool use, context management, delegation, completion.
    Invariant,
    /// What a practitioner of this domain knows: the artifact, the decision, the checks.
    Domain,
}

impl Dimension {
    pub fn all() -> [Dimension; 2] {
        [Dimension::Invariant, Dimension::Domain]
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Invariant => "invariant",
            Self::Domain => "domain",
        }
    }

    /// The brief that goes on top of the shared editor preamble.
    pub fn prompt(self) -> &'static str {
        match self {
            Self::Invariant => include_str!("prompts/invariant.md"),
            Self::Domain => include_str!("prompts/domain.md"),
        }
    }

    /// What the candidate and its workspace are called.
    pub fn label(self, index: usize) -> String {
        format!("{}-{}", self.as_str(), index)
    }
}

/// One thing the composer did with a proposal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionAction {
    /// The edit went into the successor as it stood.
    Kept,
    /// Something like it went in, changed.
    Revised,
    /// It did not go in.
    Dropped,
}

impl DecisionAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Kept => "kept",
            Self::Revised => "revised",
            Self::Dropped => "dropped",
        }
    }
}

/// A composition decision, as its author was asked to state it: which edit, and the moment in a run
/// that decided it. A decision with no evidence attached is kept as an unparsed note rather than
/// being quietly turned into one — the next reader has to be able to see the gap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub action: DecisionAction,
    pub edit: String,
    pub evidence: String,
}

impl Decision {
    /// `kept -> which edit -> the moment that decided it`.
    pub fn parse(line: &str) -> Option<Decision> {
        let mut parts = line.splitn(3, "->").map(str::trim);
        let action = match parts.next()?.to_ascii_lowercase().as_str() {
            "kept" => DecisionAction::Kept,
            "revised" => DecisionAction::Revised,
            "dropped" => DecisionAction::Dropped,
            _ => return None,
        };
        let edit = parts.next()?.to_owned();
        let evidence = parts.next()?.to_owned();
        if edit.is_empty() || evidence.is_empty() {
            return None;
        }
        Some(Decision { action, edit, evidence })
    }
}

/// One candidate: the edited harness, what it cost, and the run it earned.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidateRecord {
    pub dimension: Dimension,
    pub label: String,
    /// The candidate harness, relative to the run directory.
    pub harness: String,
    /// The diff against the base harness, one line per changed file.
    pub diff: Vec<String>,
    /// Which of the eight components it touched.
    pub touched: Vec<String>,
    /// The proposal's own `<notes>`.
    pub notes: Vec<String>,
    /// What `Harness::validate` says about this candidate. The step runs the gate itself rather than
    /// trusting a session to shell out to a CLI that may not be on the sandbox's PATH: a skill nothing
    /// will ever open is worth knowing before the composer merges the edit that carries it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<String>,
    /// The session that tried to fix an unmountable tree, when one ran. D.2: an invalid tree is retried
    /// once with the validator's message before anything else is decided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair: Option<StageOutcome>,
    /// Both attempts failed and the candidate inherited the base. It is in the record as a finding, not as
    /// a proposal that was run: probing a tree that cannot mount measures the failure to mount it.
    #[serde(default)]
    pub fell_back: bool,
    /// True when the session changed nothing: `KEEP_BASE` is an answer, and it is recorded as one
    /// rather than probed a second time to prove the point.
    pub declined: bool,
    /// The run this harness made. Absent for a declined candidate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<ExecutionRecord>,
}

impl CandidateRecord {
    /// Whether this candidate's own run finished the work. A composition that merges an edit out of
    /// a run that produced nothing is doing something the evidence does not support, so the record
    /// says so before anyone reads the prose.
    pub fn delivered(&self) -> bool {
        self.execution.as_ref().is_some_and(|record| record.outcome.finished() && record.produced())
    }

    /// What a composer has to be told about this candidate before it merges anything from it.
    pub fn warning(&self) -> Option<String> {
        if !self.problems.is_empty() {
            return Some(format!("{} does not validate: {}", self.label, self.problems.join("; ")));
        }
        match &self.execution {
            Some(record) if !record.outcome.finished() => Some(format!("{}: its run {}", self.label, record.outcome.as_str())),
            Some(record) if record.deliverables.is_empty() => Some(format!("{}: its run produced nothing", self.label)),
            None if self.declined => None,
            None => Some(format!("{}: it was never run", self.label)),
            Some(_) => None,
        }
    }
}

/// The step record: the reference executions, the candidates and their probes, the composition
/// decisions, and the successor's execution. This is what makes a successor auditable after the
/// fact, and what the harnessing-level recursion reads to extract experience from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepRecord {
    pub task: String,
    pub prompt: String,
    pub base_harness: String,
    /// The run this step happened in, relative to nothing: an absolute path, so a record copied out
    /// of a tree still says where its evidence lives.
    pub run_dir: String,
    pub started_at: u64,
    pub finished_at: u64,
    /// How the reference was obtained. One for a single step; more once the recursion widens it.
    pub references: Vec<ExecutionRecord>,
    pub candidates: Vec<CandidateRecord>,
    /// The composer's own trajectory summary, so a decision can be traced into the session that
    /// made it.
    pub composer: StageOutcome,
    /// The decisions the composer stated, in the shape it was asked for.
    pub decisions: Vec<Decision>,
    /// Its notes that did not parse as decisions, kept verbatim.
    pub other_notes: Vec<String>,
    /// What the successor changed against the base, and the run it made.
    pub successor_diff: Vec<String>,
    pub successor_touched: Vec<String>,
    pub successor_always_on_delta: i64,
    /// What `validate` says about the successor. Errors here are kept and reported rather than
    /// reverted: a step record that quietly went back to the base would hide the fact that the
    /// pipeline produced something broken, which is the thing worth knowing.
    pub successor_problems: Vec<String>,
    /// What the extraction session added to the library, and what it wrote that did not parse. Empty
    /// unless the step was told to extract, which is why they serialise as absent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries_written: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entry_problems: Vec<String>,
    /// Names the step's notes cited as `applied -> …` that are not in the library. Empty is the
    /// normal case; anything else means a session said it stood on something that is not there.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unknown_citations: Vec<String>,
    /// Which library entries had a harness staged into this run, under `context/library/<slug>/harness`.
    /// Recorded because "what the step was told going in" includes the files it was handed, not only the
    /// digest that named them: a later reader wanting to know whether an adoption was reused can see
    /// that it was made available, and which one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub staged_library: Vec<String>,
    /// Where this task's adopted harness was filed in the library, when the step filed one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adopted_into: Option<String>,
    /// Every composition the step ran, in the order it asked for them. At width 1 there is one and it is
    /// the successor; at width k there are k, and `successor` is the one the rule chose.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub composed: Vec<ComposedRecord>,
    /// Why that one. A reader comparing two steps needs to know whether the choice was made on evidence
    /// or because nothing else finished.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub chosen_because: String,
    pub successor: ExecutionRecord,
}

impl StepRecord {
    /// The successor is the working copy the composer left behind. The record names the run and the
    /// run names the directory: `ExecutionRecord::harness` is a label, not a path, so this is the one
    /// place that says where the thing a step produced actually is.
    pub fn successor_harness(&self) -> PathBuf {
        Path::new(&self.run_dir).join("context/harness")
    }

    /// Every `<notes>` line the step produced: the composer's, then each proposal's. The library
    /// reads this to find out which of its entries the step says it used.
    pub fn all_notes(&self) -> Vec<String> {
        let mut notes = self.composer.notes.clone();
        for candidate in &self.candidates {
            notes.extend(candidate.notes.iter().cloned());
        }
        notes
    }

    /// `step.json` and `step.md` in the run directory.
    pub fn write(&self, run_dir: &Path) -> Result<(), HarnessError> {
        let json = std::fs::File::create(run_dir.join("step.json")).map_err(|error| HarnessError::io(&run_dir.join("step.json"), &error))?;
        serde_json::to_writer_pretty(&json, self).map_err(|error| HarnessError(format!("could not write the step record: {error}")))?;
        std::fs::write(run_dir.join("step.md"), self.markdown()).map_err(|error| HarnessError::io(&run_dir.join("step.md"), &error))?;
        Ok(())
    }

    pub fn read(run_dir: &Path) -> Result<Self, HarnessError> {
        let path = run_dir.join("step.json");
        let raw = std::fs::read_to_string(&path).map_err(|error| HarnessError::io(&path, &error))?;
        serde_json::from_str(&raw).map_err(|error| HarnessError(format!("{} is not a step record: {error}", shown(&path))))
    }

    /// The step as a person reads it: the reference, each candidate and what it did, the decisions,
    /// and the successor.
    pub fn markdown(&self) -> String {
        let mut out = vec![
            format!("# Improvement step: {}", self.task),
            String::new(),
            format!("- base harness: `{}`", self.base_harness),
            format!("- run: {}", self.run_dir),
            format!("- request: {}", self.prompt.lines().next().unwrap_or("").trim()),
            String::new(),
        ];
        for reference in &self.references {
            out.push(reference.markdown());
            out.push(String::new());
        }
        out.push("## Candidates".to_owned());
        out.push(String::new());
        for candidate in &self.candidates {
            out.push(format!("### {} ({}) — {}", candidate.label, candidate.dimension.as_str(), if candidate.declined { "kept the base" } else { "probed" }));
            out.push(String::new());
            for line in &candidate.diff {
                out.push(format!("- {line}"));
            }
            if let Some(execution) = &candidate.execution {
                out.push(String::new());
                for line in execution.format().lines().skip(1) {
                    out.push(format!("  {line}"));
                }
            }
            if !candidate.notes.is_empty() {
                out.push(String::new());
                for note in &candidate.notes {
                    out.push(format!("> {note}"));
                }
            }
            out.push(String::new());
        }
        if self.composed.len() > 1 {
            // Parallel recursion produced several successors. The reader has to be able to see all of them
            // and why one was chosen, or the record looks like the other compositions never happened.
            out.push(format!("## Compositions ({})", self.composed.len()));
            out.push(String::new());
            for one in &self.composed {
                let mark = if one.outcome.label == self.composer.label { " ← chosen" } else { "" };
                out.push(format!(
                    "- `{}` — {} file(s), {:+} B always-on, {} — {}{}",
                    one.label,
                    one.diff.len(),
                    one.always_on_delta,
                    one.execution.outcome.as_str(),
                    if one.execution.produced() { "delivered" } else { "produced nothing" },
                    mark
                ));
                for problem in &one.problems {
                    out.push(format!("    - **does not validate**: {problem}"));
                }
            }
            out.push(String::new());
            if !self.chosen_because.is_empty() {
                out.push(self.chosen_because.clone());
                out.push(String::new());
            }
        }
        out.push("## The successor".to_owned());
        out.push(String::new());
        for line in &self.successor_diff {
            out.push(format!("- {line}"));
        }
        out.push(format!("- always-on cost: {:+} B", self.successor_always_on_delta));
        for problem in &self.successor_problems {
            out.push(format!("- **does not validate**: {problem}"));
        }
        out.push(String::new());
        if self.decisions.is_empty() {
            out.push("No composition decisions were stated in the shape asked for.".to_owned());
        }
        for decision in &self.decisions {
            out.push(format!("- **{}** {} — {}", decision.action.as_str(), decision.edit, decision.evidence));
        }
        for note in &self.other_notes {
            out.push(format!("- ({note})"));
        }
        out.push(String::new());
        out.push(self.successor.markdown());
        out.join("\n") + "\n"
    }
}

/// What a step runs with.
#[derive(Debug, Clone)]
pub struct ImproveConfig {
    /// How the task runs go: budget, tools, labels.
    pub run: RunConfig,
    /// How the editor sessions go.
    pub editor: EditorConfig,
    /// How many sessions per axis propose a harness. One is the paper's smallest contrastive step;
    /// more is the sampling the paper leans on, where the composer picks among several tries at the
    /// same axis instead of inheriting one.
    pub proposals_per_dimension: usize,
    /// The options the editor sessions run under, when they differ from the task's — a step where a
    /// stronger model proposes and a cheaper one runs is the paper's default shape, and the one
    /// people actually want. `None` means the editors use the options the step was given.
    pub editor_options: Option<SessionOptions>,
    /// The improvement library to consult before proposing, and to write back afterwards. `None`
    /// keeps a step entirely inside its own task, which is the default: a library is a claim carried
    /// across tasks, and it should be somebody's decision.
    pub library: Option<PathBuf>,
    /// After the successor has run, hold one more session over the step and ask what it taught. This
    /// is the outer loop: the step improved the harness, this improves what the next step will know.
    /// Costs one more editor session.
    pub extract: bool,
    /// How many library entries a step is shown. Each one is context the editor pays for.
    pub library_entries: usize,
    /// Where this step sits in a series, when it is one of several. `None` is a single step, which is not
    /// the same question as round 3 of 4 and is asked in a different brief.
    pub series: Option<SeriesPosition>,
    /// Keep the successor in the library as the task's adopted harness. On by default, because the
    /// paper's library is a library of *harnesses* and an unfiled one cannot be reused. A series turns
    /// it off and adopts once at the end, so that the tree in the library is the state the task ended
    /// in rather than whatever round three happened to produce.
    pub adopt: bool,
}

impl Default for ImproveConfig {
    fn default() -> Self {
        Self {
            run: RunConfig::default(),
            editor: EditorConfig::default(),
            proposals_per_dimension: 1,
            adopt: true,
            series: None,
            editor_options: None,
            library: None,
            extract: false,
            library_entries: 6,
        }
    }
}

/// The directories of one step, created once and referred to by name everywhere else.
#[derive(Debug, Clone)]
pub struct RunDir {
    root: PathBuf,
}

impl RunDir {
    /// Create the layout and put the task and the harness in it. The task's request is copied in so
    /// the run is self-contained: a later reader has the question, the evidence and the answer in
    /// one place, and the editor sessions are all pointed at the same path.
    pub fn create(task: &Task, harness: &Path, root: &Path) -> Result<Self, HarnessError> {
        // The task was checked when it opened; the harness needs the same look, because an editor session
        // is handed `context/base_harness/` too and a rubric can arrive that way just as easily.
        crate::harness::guard::refuse_grading_material("the harness", harness).map_err(HarnessError)?;
        let run = RunDir { root: root.to_path_buf() };
        std::fs::create_dir_all(run.context()).map_err(|error| HarnessError(format!("could not create {}: {error}", run.context().display())))?;
        std::fs::create_dir_all(run.candidates()).map_err(|error| HarnessError(format!("could not create {}: {error}", run.candidates().display())))?;
        std::fs::create_dir_all(run.stages()).map_err(|error| HarnessError(format!("could not create {}: {error}", run.stages().display())))?;
        std::fs::write(run.root.join("context/task.md"), task.prompt())
            .map_err(|error| HarnessError(format!("could not write the task into the run: {error}")))?;
        if let Some(source) = task.source() {
            crate::harness::components::copy_tree(source, &run.root.join("context/source"))
                .map_err(|error| HarnessError(format!("could not copy the task's material into the run: {error}")))?;
        }
        let base = run.base_harness();
        if base.exists() {
            return Err(HarnessError(format!("{} already exists; a step starts in a fresh directory", shown(&base))));
        }
        Harness::open(harness)?.copy_to(&base)?;
        run.reset_harness()?;
        Ok(run)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn context(&self) -> PathBuf {
        self.root.join("context")
    }

    pub fn base_harness(&self) -> PathBuf {
        self.context().join("base_harness")
    }

    /// What the session in front of you edits.
    pub fn working_harness(&self) -> PathBuf {
        self.context().join("harness")
    }

    pub fn candidates(&self) -> PathBuf {
        self.context().join("candidates")
    }

    pub fn stages(&self) -> PathBuf {
        self.root.join("stages")
    }

    /// Where one proposal lives: its own copy of the base, which only it edits. Two sessions cannot
    /// share a directory, because each would then be reading the other's work and calling it its own.
    pub fn proposal_dir(&self, label: &str) -> PathBuf {
        self.context().join("proposals").join(label)
    }

    /// Where one composition lives: its own copy of the base to edit, and its successor's run beside
    /// it. Parallel recursion runs several of these at once, so each needs a home — and a record that
    /// says `context/composers/compose-2/` should point at exactly one successor.
    pub fn composer_dir(&self, label: &str) -> PathBuf {
        self.context().join("composers").join(label)
    }

    /// Put the working copy back to the base, for the next session to start from.
    pub fn reset_harness(&self) -> Result<(), HarnessError> {
        let working = self.working_harness();
        if working.exists() {
            std::fs::remove_dir_all(&working).map_err(|error| HarnessError(format!("could not clear {}: {error}", shown(&working))))?;
        }
        Harness::open(self.base_harness())?.copy_to(&working).map(|_| ())
    }
}

/// One contrastive step: reference, two proposals, two probes, one composition, one successor.
///
/// `base` is the `SessionOptions` the task runs and the editor sessions both go out under, minus
/// what each of them overrides — so a step's five runs differ from one another in the harness and
/// the stage prompt, and in nothing else.
pub async fn contrastive_step(task: &Task, harness: &Path, run_dir: &Path, base: &SessionOptions, config: &ImproveConfig) -> Result<StepRecord, String> {
    let run = RunDir::create(task, harness, run_dir).map_err(|error| error.to_string())?;
    let editor = config.editor_options.as_ref().unwrap_or(base);

    // Consult the library first, if there is one: what previous tasks learned about this kind of
    // problem, in a file the editors are pointed at. Written into the run so the step record's
    // evidence includes what the step was told going in.
    let library = config.library.as_deref().map(crate::harness::library::Library::open);
    let library_for_adopt = library.clone();
    let consulted = library.is_some();
    let mut staged_trees: Vec<String> = Vec::new();
    if let Some(library) = &library {
        let words = crate::harness::library::query_words(task.prompt());
        let chosen = library.consult(&words, config.library_entries.max(1));
        // An earlier task's adopted harness is copied into this run, not described to it. A session can
        // read a component and copy the file; a paragraph about a component it cannot see is a lead it
        // cannot follow, and the reuse the paper measures is reuse of files.
        let staged = library.stage_trees(&chosen, &run.root().join("context/library"))?;
        let digest = library.digest_for(&chosen, Some(&run.root().join("context/library")));
        std::fs::write(run.root().join("context/library.md"), digest).map_err(|error| format!("could not write the library digest: {error}"))?;
        staged_trees = staged;
    }
    // A round composer is handed the earlier checkpoints as files, not as a description: "REPRODUCE an
    // earlier checkpoint verbatim" is only actionable if the checkpoint can be opened. The transcripts of
    // earlier rounds are not copied — they are named by path, and a session that wants them reads them in
    // place — because a series that copies every trajectory into every round grows quadratically.
    if let Some(position) = &config.series
        && position.sequential()
        && !position.prior.is_empty()
    {
        let mut index = String::from("# Earlier rounds\n\nEach checkpoint is a harness you can copy a component from, or reproduce whole.\n\n");
        for prior in &position.prior {
            let destination = run.root().join(format!("context/history/round-{}", prior.round));
            std::fs::create_dir_all(&destination).map_err(|error| format!("could not create {}: {error}", shown(&destination)))?;
            let kept = destination.join("harness");
            if !kept.exists() {
                Harness::open(&prior.harness).and_then(|earlier| earlier.copy_to(&kept)).map_err(|error| format!("round {}: {error}", prior.round))?;
            }
            index.push_str(&format!(
                "## Round {} — {} ({})\n\n- checkpoint: `{}`\n- its step: `{}`\n- {}\n\n",
                prior.round,
                prior.outcome,
                if prior.carried { "carried forward" } else { "not carried" },
                shown(&kept),
                shown(&prior.step_dir),
                prior.summary
            ));
        }
        std::fs::write(run.root().join("context/history.md"), index).map_err(|error| format!("could not write the history: {error}"))?;
    }
    let opened = Harness::open(harness).map_err(|error| error.to_string())?;
    let started_at = crate::harness::run::now();

    // Propose starts by obtaining reference executions: how the harness behaves, which is not the same
    // as whether its answer is correct. One at a time is the smallest contrastive step; parallel
    // recursion asks for k, because the composer's strongest signal is a failure that *repeats* across
    // the base set, and one run cannot show repetition (§2.2.2).
    let width = config.proposals_per_dimension.max(1);
    let mut references: Vec<ExecutionRecord> = Vec::with_capacity(width);
    if width == 1 {
        references.push(probe(task, &run.base_harness(), &run.context(), "reference", base, &config.run).await?);
    } else {
        // The paths and labels are owned before the futures are built: a future that borrows a temporary
        // created inside its own closure has nowhere to put it, and `join_all` needs the futures to outlive
        // the closure that made them.
        let base_path = run.base_harness();
        let context_path = run.context();
        let labels: Vec<String> = (1..=width).map(|index| format!("reference-{index}")).collect();
        let draws = futures_util::future::join_all(labels.iter().map(|label| probe(task, &base_path, &context_path, label, base, &config.run))).await;
        for (index, draw) in draws.into_iter().enumerate() {
            references.push(draw.map_err(|error| format!("reference-{index}: {error}"))?);
        }
    }

    // Propose, then probe, one axis at a time. The sessions on an axis run side by side — that is
    // the sampling the paper leans on, several tries at the same question rather than one — while the
    // axes stay in order, because a step whose two axes interleave cannot say which proposal came
    // from which reading of the reference run. With one proposal per axis, the whole step is one
    // session after another, and the record reads in the order it happened.
    let proposals = config.proposals_per_dimension.max(1);
    let mut candidates = Vec::new();
    for dimension in Dimension::all() {
        let mut jobs = Vec::new();
        for index in 1..=proposals {
            let label = dimension.label(index);
            let dir = run.proposal_dir(&label);
            std::fs::create_dir_all(&dir).map_err(|error| format!("could not create {}: {error}", shown(&dir)))?;
            // Each session gets a copy of the base of its own. Two sessions editing one directory
            // would each be reading the other's work and calling it their own.
            Harness::open(run.base_harness()).and_then(|base| base.copy_to(&dir.join("harness"))).map_err(|error| error.to_string())?;
            jobs.push((label, dir));
        }
        let step_dir = run.root().to_path_buf();
        let stages = futures_util::future::join_all(jobs.iter().map(|(label, dir)| {
            let prompt = brief(dimension, &dir.join("harness"), consulted, !staged_trees.is_empty());
            let stage = format!("propose-{label}");
            let dir = dir.clone();
            let step_dir = step_dir.clone();
            async move { run_stage(&step_dir, &dir, &stage, &prompt, editor, &config.editor).await }
        }))
        .await;

        // Everything this axis proposed, probed on the same task in a workspace of its own. The
        // candidates are held in the order they were asked for, and each probe is written back into
        // its own slot: sessions finish in an order nobody can predict, and a record whose candidates
        // came out in completion order would make two identical steps look different.
        let mut slots: Vec<CandidateRecord> = Vec::with_capacity(stages.len());
        let mut probes = Vec::new();
        for ((label, dir), stage) in jobs.into_iter().zip(stages) {
            let stage = stage.map_err(|error| format!("{label}: {error}"))?;
            write_notes(&run.stages().join(format!("propose-{label}.notes.md")), &stage).map_err(|error| error.to_string())?;
            // D.2's guard: a proposal that does not mount is retried once with the validator's own
            // message, and a proposal that still does not mount inherits the base. Probing a tree that
            // cannot mount measures the failure to mount it, not the idea behind it, and the probe is the
            // expensive half of the step.
            let first_problems: Vec<String> = Harness::open(dir.join("harness"))
                .map_err(|error| format!("{label}: {error}"))?
                .validate()
                .into_iter()
                .filter(|note| note.severity == crate::resources::Severity::Error)
                .map(|note| note.format())
                .collect();
            let owned = dir.join("harness");
            let base_path = run.base_harness();
            let tree = tree_after_repair(&label, &owned, &base_path, first_problems, &run, editor, config).await?;
            if let Some(repair) = tree.repair.as_ref() {
                // The repair session's own notes go beside the proposal's: two sessions produced this tree,
                // and a reader comparing them needs both accounts.
                write_notes(&run.stages().join(format!("repair-{label}.notes.md")), repair).map_err(|error| error.to_string())?;
            }
            let proposed = Harness::open(&owned).map_err(|error| format!("{label}: {error}"))?;
            let diff = Harness::open(run.base_harness()).map_err(|error| error.to_string())?.diff(&proposed);
            if diff.is_empty() {
                // A session that says it changed something and changed no file is a finding the
                // reader needs, so it is written into the notes rather than counted as a refusal.
                let mut notes = stage.notes;
                if let Some(finding) = tree.note(&label) {
                    notes.push(finding);
                } else if !notes.iter().any(|note| note.contains("KEEP_BASE")) {
                    notes.push("(said it changed something; its copy is byte-identical to the base)".to_owned());
                }
                slots.push(CandidateRecord {
                    dimension,
                    label,
                    harness: shown(&dir.join("harness")),
                    diff: Vec::new(),
                    touched: Vec::new(),
                    notes,
                    problems: tree.problems.clone(),
                    repair: tree.repair.clone(),
                    fell_back: tree.fell_back,
                    declined: true,
                    execution: None,
                });
                continue;
            }
            // One directory per candidate, holding its harness, its diff, its run and its trajectory:
            // a path like `context/candidates/invariant-1/` is the whole proposal.
            let workspace = Workspace::create(task, &run.candidates(), &label).map_err(|error| error.to_string())?;
            let candidate_harness = workspace.root().join("harness");
            proposed.copy_to(&candidate_harness).map_err(|error| error.to_string())?;
            let mut diff_text = diff.format();
            if !tree.problems.is_empty() {
                diff_text.push_str("\n\ndoes not validate:\n");
                for problem in &tree.problems {
                    diff_text.push_str(&format!("  {problem}\n"));
                }
            }
            std::fs::write(workspace.root().join("diff.md"), diff_text).map_err(|error| format!("could not write the diff: {error}"))?;
            let mut notes = stage.notes;
            if let Some(finding) = tree.note(&label) {
                notes.push(finding);
            }
            slots.push(CandidateRecord {
                dimension,
                label,
                harness: shown(&candidate_harness),
                diff: diff.lines(),
                touched: diff.touched().iter().map(|kind| kind.as_str().to_owned()).collect(),
                notes,
                problems: tree.problems.clone(),
                repair: tree.repair.clone(),
                fell_back: tree.fell_back,
                declined: false,
                execution: None,
            });
            probes.push(Probing { slot: slots.len() - 1, harness: candidate_harness, workspace });
        }
        let runs = futures_util::future::join_all(probes.iter().map(|probe| run_in(task, &probe.harness, &probe.workspace, base, &config.run))).await;
        for (probe, execution) in probes.into_iter().zip(runs) {
            slots[probe.slot].execution = Some(execution.map_err(|error| format!("{}: {error}", slots[probe.slot].label))?);
        }
        candidates.extend(slots);
    }

    // Compose. At width 1 this is one session editing the run's working copy, which is the shape every
    // reader of a step directory expects. At width k it is k sessions in parallel, **each handed the
    // whole pool** — every base rollout and every candidate with its run — and each writing a successor of
    // its own into `context/composers/compose-j/harness`. That is Eq. 2: H'_j = Compose_j(q, H, B, P), and
    // the paper is pointed about why there are k of them: *"you will not see the others. Do not aim for
    // the consensus answer — commit to the harness you can defend."* One composer collapses that variety
    // back to a single guess.
    run.reset_harness().map_err(|error| error.to_string())?;
    let mut composed: Vec<ComposedRecord> = Vec::with_capacity(width);
    if width == 1 {
        let working = run.working_harness();
        let root = run.root.clone();
        let one = compose_one(task, &run, "compose", &working, &references, &candidates, editor, base, config, consulted, &staged_trees, (&root, "successor"))
            .await?;
        composed.push(one);
    } else {
        // Each composer starts from the base, not from each other's work: they are independent readings of
        // the same evidence, and a shared directory would quietly make the second an edit of the first.
        // The directories are made up front, so a failure to create one is reported before any session
        // spends its turns rather than halfway through the pool.
        let mut owned = Vec::with_capacity(width);
        for index in 1..=width {
            let label = format!("compose-{index}");
            let directory = run.composer_dir(&label);
            std::fs::create_dir_all(&directory).map_err(|error| format!("could not create {}: {error}", shown(&directory)))?;
            owned.push((label, directory.join("harness")));
        }
        // Borrowed once, outside the futures: `async move` takes what it names, and the step's own
        // directories and evidence must not be moved into the first composition of several.
        let run_ref = &run;
        let references_ref = &references;
        let candidates_ref = &candidates;
        let staged_ref = &staged_trees;
        let jobs = futures_util::future::join_all(owned.iter().map(move |(label, path)| {
            let (label, path) = (label.clone(), path.clone());
            async move {
                if !path.exists() {
                    // `copy_to` refuses an existing directory on purpose; a re-run over a step directory
                    // keeps whatever is already there rather than silently overwriting a composition.
                    Harness::open(run_ref.base_harness()).and_then(|starting| starting.copy_to(&path)).map_err(|error| format!("{label}: {error}"))?;
                }
                let parent = run_ref.composer_dir(&label);
                compose_one(task, run_ref, &label, &path, references_ref, candidates_ref, editor, base, config, consulted, staged_ref, (&parent, "run")).await
            }
        }))
        .await;
        for (index, job) in jobs.into_iter().enumerate() {
            composed.push(job.map_err(|error| format!("compose-{}: {error}", index + 1))?);
        }
    }

    // One of them is the step's successor, because everything downstream — the series, `adopt`, the
    // library, the record's `context/harness` — reads one answer. The rule is the same one the carry
    // forward uses, applied across the compositions: finished, delivered, validates, and cheapest to keep
    // in context. With `--select` a blind comparison of the artifacts decides instead, at the series.
    let chosen_index = composed
        .iter()
        .enumerate()
        .filter(|(_, one)| one.problems.is_empty() && one.execution.outcome.finished() && one.execution.produced())
        .min_by_key(|(_, one)| (one.execution.always_on_bytes, one.label.clone()))
        .map(|(index, _)| index)
        .or_else(|| composed.iter().position(|one| one.execution.outcome.finished()))
        .unwrap_or(0);
    let chosen = composed[chosen_index].clone();
    let chosen_because = match chosen.problems.is_empty() && chosen.execution.outcome.finished() && chosen.execution.produced() {
        true => format!(
            "{} of {width} compositions finished, delivered and validated; `{}` was the cheapest to keep in context",
            composed.iter().filter(|one| one.usable()).count(),
            chosen.label
        ),
        false => format!("no composition both finished and delivered; `{}` is kept as the step's successor and the round will not be carried", chosen.label),
    };
    // The chosen successor is *the* successor: copied to the canonical place every consumer reads.
    if chosen.harness != run.working_harness() {
        let working = run.working_harness();
        if working.exists() {
            std::fs::remove_dir_all(&working).map_err(|error| format!("could not clear {}: {error}", shown(&working)))?;
        }
        Harness::open(&chosen.harness)
            .and_then(|harness| harness.copy_to(&working))
            .map_err(|error| format!("could not keep the chosen successor: {error}"))?;
    }

    let composer = chosen.outcome.clone();
    let (decisions, other_notes) = partition_notes(&composer.notes);
    let successor_harness = Harness::open(run.working_harness()).map_err(|error| error.to_string())?;
    let base_harness = Harness::open(run.base_harness()).map_err(|error| error.to_string())?;
    let diff = base_harness.diff(&successor_harness);
    let successor_problems = chosen.problems.clone();
    let successor = chosen.execution.clone();

    let mut record = StepRecord {
        task: task.label(),
        prompt: task.prompt().to_owned(),
        base_harness: opened.label(),
        run_dir: shown(&run.root),
        started_at,
        finished_at: crate::harness::run::now(),
        references,
        candidates,
        composer,
        decisions,
        other_notes,
        successor_diff: diff.lines(),
        successor_touched: diff.touched().iter().map(|kind| kind.as_str().to_owned()).collect(),
        successor_always_on_delta: diff.always_on_delta,
        successor_problems,
        entries_written: Vec::new(),
        entry_problems: Vec::new(),
        unknown_citations: Vec::new(),
        staged_library: staged_trees,
        adopted_into: None,
        composed,
        chosen_because,
        successor,
    };
    record.write(&run.root).map_err(|error| error.to_string())?;

    // Write back to the library: what the step says it used, and whether the successor delivered.
    // Then, if asked, the outer loop — a session reads this step and writes what it taught, which is
    // the only way the next task's step starts out knowing more than this one did.
    if let Some(library) = &library {
        let cited = crate::harness::library::cited_in(&record.all_notes());
        // A name the step invented is reported, not fatal: the step ran, and the invention is a fact
        // about it that the next reader should see. The counters of the entries it *did* cite still
        // move.
        record.unknown_citations = library.unknown(&cited);
        let delivered = record.successor.produced() && record.successor.outcome.finished();
        library.reinforce(&cited, delivered).map_err(|error| format!("the library was not updated: {error}"))?;
    }
    let provenance = format!(
        "{}@{}",
        task.label(),
        Path::new(&record.run_dir).file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_else(|| "step".to_owned())
    );

    // The reflector runs first, before anything is filed, so the adoption can be annotated by what it
    // says about this task's harness instead of arriving unlabelled.
    if config.extract {
        crate::harness::library::extract::extract(&run.root, editor, &config.editor).await.map_err(|error| format!("extraction: {error}"))?;
    }

    // Then the tree. The paper's library is a library of *harnesses*: "the pipeline retains the adopted
    // harness H★t and supported lessons", and an entry is "the full adopted tree of a task plus an
    // EXPERIENCE.md" (D.2). So the successor is filed here, by the step, whether or not a session wrote
    // a word about it — the ablation that measures the library's value measures reuse of these files.
    // A series runs the steps and adopts once at the end, so that the tree in the library is the state
    // the task ended in rather than whatever round three produced.
    if config.adopt {
        let experience = crate::harness::library::extract::experience_text(&run.root);
        match library_for_adopt
            .as_ref()
            .map(|library| library.adopt(&crate::harness::library::slugify(&task.label()), &record.successor_harness(), &experience, task.prompt()))
        {
            Some(Ok(slug)) => record.adopted_into = Some(slug),
            // A successor that is not a harness — an empty directory, a composer that deleted
            // everything — is not filed, and the step record says why rather than swallowing it.
            Some(Err(error)) => record.entry_problems.push(format!("adopt: {error}")),
            None => {}
        }
    }

    // Then the prose and the attribution table. The order matters and is not cosmetic: `ingest` reads
    // `adopted_into` back out of the record to find which entry the rows belong to, and `record.write`
    // below is what puts that field on disk — so the record written here is the one `ingest` will read.
    if config.adopt || config.extract {
        record.write(&run.root).map_err(|error| error.to_string())?;
    }
    if config.extract {
        let (added, problems) = crate::harness::library::extract::ingest(
            library.as_ref().ok_or_else(|| "extract needs a library: pass ImproveConfig::library".to_owned())?,
            &run.root,
            &provenance,
        )?;
        record.entries_written = added;
        record.entry_problems.extend(problems);
    }
    record.write(&run.root).map_err(|error| error.to_string())?;
    Ok(record)
}

/// Where a step sits inside a sequential series, and what earlier rounds left behind.
///
/// `None` is the single-step case, and it is not a missing value: Prompt 3 and Prompt 4 are different
/// briefs because a composer with no history is asked a different question. A round composer told only
/// about its own candidates re-derives what round 1 already disproved, and cannot do the one thing the
/// sequential form is for — notice that an earlier checkpoint was better and copy it back.
#[derive(Debug, Clone)]
pub struct SeriesPosition {
    /// 1-based.
    pub round: usize,
    /// How many rounds were asked for.
    pub total: usize,
    /// Earlier rounds, oldest first.
    pub prior: Vec<PriorRound>,
}

/// One earlier round, as far as a later composer needs it.
#[derive(Debug, Clone)]
pub struct PriorRound {
    pub round: usize,
    /// The round's whole step directory: records, notes, diffs, trajectories.
    pub step_dir: PathBuf,
    /// The checkpoint that round produced, which is copied into the later run so it can be read and — if
    /// it was simply the best state — reproduced.
    pub harness: PathBuf,
    /// What the round ended as, and whether it was carried forward.
    pub outcome: String,
    pub carried: bool,
    /// One line: the files it changed and what its successor delivered.
    pub summary: String,
}

impl SeriesPosition {
    /// Whether this step is anywhere in a sequence at all.
    fn sequential(&self) -> bool {
        self.total > 1
    }

    /// The composer's brief for a round, built from the shared compose prompt and this position. A single
    /// step gets the compose prompt exactly as it is, because that is the document its expectations were
    /// written for.
    fn compose_brief(&self) -> String {
        if !self.sequential() {
            return COMPOSE.to_owned();
        }
        let first = if self.round == 1 { "This is the FIRST round, so the only evidence is the base rollouts and this round's candidates." } else { "" };
        let final_ = if self.round == self.total {
            "This is the FINAL round: compose THE FINAL harness, from the WHOLE history rather than just this round."
        } else {
            ""
        };
        let mut note = SEQUENTIAL
            .replace("{ROUND}", &self.round.to_string())
            .replace("{TOTAL}", &self.total.to_string())
            .replace("{FIRST}", first)
            .replace("{FINAL}", final_);
        if !self.prior.is_empty() {
            note.push_str("\n## What happened before\n\n");
            for prior in &self.prior {
                note.push_str(&format!(
                    "- round {}: {} — {}\n",
                    prior.round,
                    prior.outcome,
                    if prior.carried { "carried forward" } else { "not carried: it did not earn it" }
                ));
                note.push_str(&format!(
                    "  {}
",
                    prior.summary
                ));
            }
            note.push_str("\nEarlier candidates are evidence too: an edit rejected in round 1 may be the one a later rollout argues for.\n");
        }
        note
    }
}

/// One composition: what a composer session wrote, and the run that harness made.
///
/// Kept apart from the record's `successor` because at width k the step's answer is one of several, and the
/// others are evidence: the successor that came second by a hair is exactly what a reader wants to compare
/// the chosen one against.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComposedRecord {
    /// `compose`, `compose-2`, … The transcript and notes carry this name.
    pub label: String,
    /// The directory holding the harness this composition wrote.
    pub harness: String,
    /// The session itself, so its steps, cost and error stay readable.
    pub outcome: StageOutcome,
    /// What it said it did, in the shape the notes are asked for.
    pub decisions: Vec<Decision>,
    /// Files changed against the base, and what that costs in always-on context.
    pub diff: Vec<String>,
    pub always_on_delta: i64,
    /// `validate` errors on the tree as it stands, after the repair if one ran.
    pub problems: Vec<String>,
    /// The session that tried to fix an unmountable successor, when one ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair: Option<StageOutcome>,
    /// Both attempts failed, so this composition inherited the base: the step's successor is the harness
    /// the step started with, and `fell_back` says so instead of the diff being quietly empty.
    #[serde(default)]
    pub fell_back: bool,
    /// The task run under this successor. Run even when `problems` is not empty, exactly as a candidate is
    /// probed with its problems attached: a harness with a dangling script name still mounts and still runs,
    /// and "it would not have worked" is a worse record than "here is what it did".
    pub execution: ExecutionRecord,
}

impl ComposedRecord {
    /// Finished, delivered, and mounts clean. What the step is allowed to carry forward.
    pub fn usable(&self) -> bool {
        self.problems.is_empty() && self.execution.outcome.finished() && self.execution.produced()
    }
}

/// One composer session and the run its harness made.
///
/// The session is handed the whole pool — every base rollout and every candidate — and pointed at a copy
/// of the base that is its own to change. Its transcript lands in the step's `stages/` beside every other
/// session's, so one directory still tells the whole story of the step.
#[allow(clippy::too_many_arguments)]
async fn compose_one(
    task: &Task,
    run: &RunDir,
    label: &str,
    owned: &Path,
    references: &[ExecutionRecord],
    candidates: &[CandidateRecord],
    editor: &SessionOptions,
    base: &SessionOptions,
    config: &ImproveConfig,
    consulted: bool,
    staged_trees: &[String],
    (probe_parent, probe_label): (&Path, &str),
) -> Result<ComposedRecord, String> {
    let history = run.root().join("context/history.md");
    let evidence = evidence_index(references, candidates, owned, history.is_file().then_some("context/history.md"));
    let brief_compose = config.series.as_ref().map(|position| position.compose_brief()).unwrap_or_else(|| COMPOSE.to_owned());
    let prompt = format!("{}\n\n---\n\n{brief_compose}\n\n---\n\n{evidence}", brief_with_owned(PREAMBLE, owned, consulted, !staged_trees.is_empty()));
    let outcome = run_stage(&run.root, &run.root, label, &prompt, editor, &config.editor).await?;
    write_notes(&run.stages().join(format!("{label}.notes.md")), &outcome).map_err(|error| error.to_string())?;
    let (decisions, _) = partition_notes(&outcome.notes);

    // The successor is the thing that actually runs the task, so an unmountable one is repaired rather
    // than shipped: same guard as a proposal, and the same reason — the probe is the expensive half, and a
    // run under a harness that cannot mount says nothing about the harness.
    let base_path = run.base_harness();
    let first_problems: Vec<String> = Harness::open(owned)
        .map_err(|error| format!("{label}: {error}"))?
        .validate()
        .into_iter()
        .filter(|note| note.severity == crate::resources::Severity::Error)
        .map(|note| note.format())
        .collect();
    let tree = tree_after_repair(label, owned, &base_path, first_problems, run, editor, config).await?;
    if let Some(finding) = tree.note(label) {
        // The finding is written where the composer's own notes already are, so one file tells both what
        // the session said it did and what the step had to do about it.
        let mut annotated = outcome.clone();
        annotated.notes.push(finding);
        write_notes(&run.stages().join(format!("{label}.notes.md")), &annotated).map_err(|error| error.to_string())?;
    }
    let written = Harness::open(owned).map_err(|error| format!("{label}: {error}"))?;
    let base_harness = Harness::open(run.base_harness()).map_err(|error| error.to_string())?;
    let diff = base_harness.diff(&written);
    let execution = probe(task, owned, probe_parent, probe_label, base, &config.run).await?;
    Ok(ComposedRecord {
        label: label.to_owned(),
        harness: shown(owned),
        outcome,
        decisions,
        diff: diff.lines(),
        always_on_delta: diff.always_on_delta,
        problems: tree.problems.clone(),
        repair: tree.repair.clone(),
        fell_back: tree.fell_back,
        execution,
    })
}

/// What a stage's tree ended as, after the repair the paper asks for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TreeOutcome {
    /// `validate` errors on what is there now. Empty means the tree is usable, whether it needed help.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<String>,
    /// The session that tried to repair the tree, when one was needed. Kept because a reader cannot
    /// otherwise tell "nothing was wrong" from "something was, and the second session fixed it".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair: Option<StageOutcome>,
    /// The stage inherited the tree it started from: both attempts produced something that will not
    /// mount.
    #[serde(default)]
    pub fell_back: bool,
}

impl TreeOutcome {
    /// What the step record should say about this stage's tree.
    fn note(&self, label: &str) -> Option<String> {
        match (self.fell_back, self.repair.is_some()) {
            (true, _) => Some(format!(
                "{label}: its harness did not validate after a repair attempt, so the tree it started from was kept. {}",
                self.problems.join("; ")
            )),
            (false, true) => Some(format!("{label}: its harness did not validate; a second session fixed it")),
            (false, false) => None,
        }
    }
}

/// Validate what a stage produced; if it is broken, try once more with the validator's message, and if
/// that fails too, inherit the tree the stage started from.
///
/// This is D.2's rule almost verbatim: *"A session that returns an invalid tree (a skill with no trigger
/// sentence, a script that does not compile, a helper a skill invokes but does not ship) is retried once
/// with the validator's message; if it fails again the stage inherits the tree it started from, and the
/// fallback is recorded."*
///
/// **One retry, not a loop.** A second failure means the session could not see what the validator sees, and
/// a third session pays for the same blindness. The fallback keeps the step running — a proposal that
/// reverted to the base is a smaller contrast, not a broken pipeline — but it is recorded, because "the
/// editor gave up" and "the editor was stopped by a rule" are different facts about a harness, and the
/// second one is information about the *harness*, which is what this machinery is measuring.
///
/// The message is the validator's own text, not a paraphrase. A session told "your harness is invalid"
/// guesses at which of eight components it broke; told `plugin/x.md names no extension, so mounting it does
/// nothing`, it has the file and the missing key.
async fn tree_after_repair(
    label: &str,
    owned: &Path,
    starting: &Path,
    problems: Vec<String>,
    run: &RunDir,
    editor: &SessionOptions,
    config: &ImproveConfig,
) -> Result<TreeOutcome, String> {
    if problems.is_empty() {
        return Ok(TreeOutcome::default());
    }
    let brief = format!(
        "The harness you just wrote at `{}` does not mount. `{label}` was asked to leave a harness that \
         validates, and `tau harness validate` says:\n\n{}\n\n\
         Fix it. Edit the files under `{}` and nothing else; the evidence beside it is correct and\n         the problem is in what you wrote. If the component cannot be fixed, delete it — a harness\n         without a broken component is smaller, and a harness with one does not mount at all.\n",
        shown(owned),
        problems.iter().map(|problem| format!("  - {problem}")).collect::<Vec<_>>().join("\n"),
        shown(owned),
    );
    let repair = run_stage(&run.root, &run.root, &format!("repair-{label}"), &brief, editor, &config.editor).await?;
    let reopened = Harness::open(owned).map_err(|error| format!("{label}: {error}"))?;
    let after: Vec<String> =
        reopened.validate().into_iter().filter(|note| note.severity == crate::resources::Severity::Error).map(|note| note.format()).collect();
    if after.is_empty() {
        return Ok(TreeOutcome { problems: Vec::new(), repair: Some(repair), fell_back: false });
    }
    // Inherit the tree it started from. The broken one is not kept anywhere a later stage reads, but the
    // problems are recorded, so the difference between "the session wrote nothing" and "the session wrote
    // something unusable" survives in the record.
    std::fs::remove_dir_all(owned).map_err(|error| format!("could not clear {}: {error}", shown(owned)))?;
    Harness::open(starting).and_then(|base| base.copy_to(owned)).map_err(|error| format!("{label}: {error}"))?;
    Ok(TreeOutcome { problems: after, repair: Some(repair), fell_back: true })
}

/// What a proposer is told: the shared preamble, its axis, and the directory it owns.
fn brief(dimension: Dimension, owned: &Path, library: bool, trees: bool) -> String {
    brief_with_owned(&format!("{PREAMBLE}\n\n---\n\n{}\n", dimension.prompt()), owned, library, trees)
}

/// The line that turns a generic brief into a specific one. Every session of a step reads the same
/// two documents; this is what tells it which copy of the harness is its own to change.
fn brief_with_owned(prompt: &str, owned: &Path, library: bool, trees: bool) -> String {
    let mut out = format!(
        "{prompt}\n---\n\nThe harness you are editing is `{}`. Everything outside that directory is evidence: read it, do not change it.\n",
        shown(owned)
    );
    if library {
        out.push_str(LIBRARY_LINE);
    }
    if trees {
        out.push_str(LIBRARY_TREES_LINE);
    }
    out
}

/// The one paragraph that reaches across tasks. Short, because every editor reads it, and because a
/// library entry is a hint from somewhere else rather than a rule for here.
const LIBRARY_LINE: &str = concat!(
    "\n`context/library.md` holds what previous tasks learned about this kind of problem, with how often ",
    "each entry has held. Read it. An entry is a hint from another task, not a rule for this one: use it ",
    "only if something in *this* step's evidence points the same way, and cite it as `applied -> <slug>` ",
    "in your notes when you do.\n"
);

/// Said only when there really are files to read, which is the difference between a hint and an
/// instruction the session wastes its turns trying to follow. Reusing a whole component that already
/// survived a task is cheaper and better-evidenced than proposing one from nothing, and the paper's
/// own reuse numbers (Appendix E.2: up to 78% of adopted files in some domains came from the library)
/// are measured against trees, not prose — but a session will only copy a file it can see.
const LIBRARY_TREES_LINE: &str = concat!(
    "\nSome entries in `context/library.md` ship the harness they were learned in, under ",
    "`context/library/<slug>/harness/`. Those are files like the ones you are editing: read them, and ",
    "where one fits this task, **copy the component** rather than rewriting its idea from memory. Say ",
    "in your notes which entry you copied from, as `applied -> <slug>`, and adapt what you copied to ",
    "this task rather than pasting a task's facts into another one's harness.\n"
);

/// A proposal waiting to be run: where its harness is, the workspace it runs in, and which line of
/// the step record its execution belongs to.
struct Probing {
    slot: usize,
    harness: PathBuf,
    workspace: Workspace,
}

/// Run a task under one harness in a fresh workspace under `parent`, named `label`.
async fn probe(task: &Task, harness: &Path, parent: &Path, label: &str, base: &SessionOptions, config: &RunConfig) -> Result<ExecutionRecord, String> {
    let workspace = Workspace::create(task, parent, label).map_err(|error| error.to_string())?;
    run_in(task, harness, &workspace, base, config).await
}

/// Run a task in a workspace that already exists, because a candidate's own harness and diff live
/// beside it: one directory holds one proposal completely.
async fn run_in(task: &Task, harness: &Path, workspace: &Workspace, base: &SessionOptions, config: &RunConfig) -> Result<ExecutionRecord, String> {
    let label = workspace.root().file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    execute(task, harness, workspace, base, &RunConfig { label, ..config.clone() }).await
}

/// How many files each side changed, and which of them produced anything — the two things a
/// composer is worst at judging from prose alone.
fn evidence_index(references: &[ExecutionRecord], candidates: &[CandidateRecord], editing: &Path, history: Option<&str>) -> String {
    let mut lines = vec!["## The evidence".to_owned()];
    // k base rollouts are draws from one distribution, and the composer is told to read them that way:
    // a failure that repeats across them is a property of the harness, and one in a single run is a
    // sample. Naming each one is what makes "repeats" checkable rather than a rhetorical move.
    let how = match references.len() {
        0 => "Reference runs: none — this step could not run its own harness.".to_owned(),
        1 => format!("Reference run: `context/reference/` — {}", one_line(&references[0])),
        count => {
            let mut list = vec![format!("Reference runs ({} of them, one distribution — read them as a set, not as {count} separate stories):", count)];
            for reference in references {
                list.push(format!("  - `{}` — {}", run_label(&reference.label), one_line(reference)));
            }
            list.join("\n")
        }
    };
    lines.push(String::new());
    lines.push(how);
    for candidate in candidates {
        let directory = format!("context/candidates/{}", candidate.label);
        if candidate.declined {
            lines.push(format!(
                "Candidate `{}` ({}): changed nothing. Its notes: {}",
                candidate.label,
                candidate.dimension.as_str(),
                if candidate.notes.is_empty() { "none" } else { "see below" }
            ));
            continue;
        }
        let record = candidate.execution.as_ref();
        lines.push(format!(
            "Candidate `{}` ({}): `{}/harness`, diff in `{}/diff.md`, run in `{}` — {}",
            candidate.label,
            candidate.dimension.as_str(),
            directory,
            directory,
            directory,
            record.map(one_line).unwrap_or_else(|| "never run".to_owned())
        ));
    }
    if let Some(history) = history {
        // A round is not the first round, and the composer has to be told there is a past to read:
        // "REPRODUCE an earlier checkpoint" is only a real option if the checkpoints are pointed at.
        lines.push(String::new());
        lines.push(format!("**Earlier rounds.** `{history}` indexes them, and their checkpoints are under `context/history/round-<n>/harness/`. Read it before you decide this round has nothing to keep."));
    }
    if let Some(warning) = candidates.iter().find_map(CandidateRecord::warning) {
        lines.push(String::new());
        lines.push(format!("**Unsafe to merge without saying why:** {warning}"));
    }
    lines.push(String::new());
    lines.push(format!("The harness you edit is `{}`.", shown(editing)));
    lines.push(
        "Read the trajectories before you decide: the session files are `session.jsonl` in each of those directories, and yours is being written to `stages/`."
            .to_owned(),
    );
    lines.push("Every candidate's own notes are in its `execution.json` beside it, and in the record below.".to_owned());
    lines.push(String::new());
    for candidate in candidates {
        if !candidate.notes.is_empty() {
            lines.push(format!("### {} notes", candidate.label));
            for note in &candidate.notes {
                lines.push(format!("- {note}"));
            }
            lines.push(String::new());
        }
    }
    lines.join("\n")
}

/// The workspace a reference run lives in, as the composer should open it.
fn run_label(label: &str) -> String {
    format!("context/{label}")
}

fn one_line(record: &ExecutionRecord) -> String {
    format!(
        "{}, {} steps, {} tool calls, produced {}",
        record.outcome.as_str(),
        record.steps,
        record.tool_calls,
        match record.deliverables.len() {
            0 => "nothing".to_owned(),
            count => format!("{count} file(s)"),
        }
    )
}

/// The composer's notes, split into the decisions it was asked for and whatever else it said.
pub fn partition_notes(notes: &[String]) -> (Vec<Decision>, Vec<String>) {
    let mut decisions = Vec::new();
    let mut other = Vec::new();
    for note in notes {
        match Decision::parse(note) {
            Some(decision) => decisions.push(decision),
            None => other.push(note.clone()),
        }
    }
    (decisions, other)
}
/// What a step ended with, for a caller that only wants the outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepOutcome {
    /// The successor differs from the base and its run finished the work.
    Changed,
    /// The successor is the base again.
    Unchanged,
    /// The successor differs, but its run did not finish what the base's run finished.
    Worse,
}

impl StepOutcome {
    /// The word a record stores. `as_str` is for a person to read; this is for a file to be read
    /// back by the next round, or by a script.
    pub fn code(self) -> &'static str {
        match self {
            Self::Changed => "changed",
            Self::Unchanged => "unchanged",
            Self::Worse => "worse",
        }
    }

    /// The way an outcome reads in a record written earlier, or by a person.
    pub fn parse(word: &str) -> Self {
        match word {
            "changed" => Self::Changed,
            "worse" => Self::Worse,
            _ => Self::Unchanged,
        }
    }

    pub fn of(record: &StepRecord) -> Self {
        let changed = !record.successor_diff.is_empty();
        if !changed {
            return Self::Unchanged;
        }
        let base_finished = record.references.first().map(|reference| reference.outcome == Outcome::Completed).unwrap_or(false);
        if !record.successor.outcome.finished()
            || (base_finished && !record.successor.produced() && record.references.first().is_some_and(|reference| reference.produced()))
        {
            return Self::Worse;
        }
        Self::Changed
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Changed => "changed",
            Self::Unchanged => "kept the base harness",
            Self::Worse => "changed, and the successor's run did worse",
        }
    }
}
