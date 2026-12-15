//! Running a task under a harness, and keeping what happened.
//!
//! This is the unit the improvement pipeline is built on: one task, one harness, one agent run,
//! and a record of both what it did and what it left behind. Two records from the same task under
//! two harnesses are a *behavioural contrast* — the only evidence available where there is no
//! ground truth to check an answer against.
//!
//! The run is an ordinary `CodingSession` with a harness mounted, built from [`SessionOptions`]
//! the caller prepared. That is deliberate: the pipeline is not a second way to configure a run,
//! so whatever a person can set up for `tau -p` they can set up for a probe, and the two cannot
//! drift apart. What differs between two compared runs is the harness and nothing else, and
//! [`matched`] checks that claim instead of trusting it.
//!
//! Nothing here scores an answer. A record says what happened, how far the run got, and which
//! files it left; the reading of that is done by whatever reads the record.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tau_agent::session::JsonlSessionStorage;
use tau_ai::StopReason;

use crate::events::SessionEvent;
use crate::harness::components::{Harness, HarnessError, shown};
use crate::harness::task::Task;
use crate::session::{CodingSession, PromptOptions, PromptOutcome, SessionEvents, SessionOptions, SessionTarget};

/// How the run ended. Read off the events, not inferred from the answer: a run that produced a
/// beautiful file and stopped because it ran out of turns is a different fact from one that
/// finished, and a probe's evidence is only worth what the run that made it got to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The agent stopped on its own, with no error on the last message.
    Completed,
    /// The turn budget ran out. The run did not finish what it was doing.
    MaxTurns,
    /// The wall-clock limit ran out and the run was interrupted.
    TimedOut,
    /// The last message is a failure: a provider error, or a request the model could not answer.
    Failed,
    /// Something outside the run stopped it.
    Cancelled,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::MaxTurns => "out of turns",
            Self::TimedOut => "out of time",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// Whether the run got to the end of its own work.
    pub fn finished(self) -> bool {
        matches!(self, Self::Completed)
    }
}

/// One file the run left in its workspace that was not there when it started — the material a task
/// comes with is not something the run produced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Deliverable {
    /// Relative to the workspace's working directory, with `/` separators.
    pub path: String,
    pub bytes: u64,
}

/// What a run was asked for besides the task and the harness.
#[derive(Debug, Clone)]
pub struct RunConfig {
    /// What this run is called: `base`, `invariant-1`, `composed`. It names the workspace
    /// directory, and it is how a step record refers back to the run.
    pub label: String,
    /// A wall-clock limit on the prompt. The run is cancelled the way Esc cancels an interactive
    /// one, so the session file stays a valid transcript.
    pub timeout: Option<Duration>,
    /// The same bound `--max-turns` puts on a run.
    pub max_turns: Option<u32>,
    /// Whether the project's own instruction files load. A scratch workspace has none, but the run
    /// has to *say* which way it went: two runs that differ in this did not run under matched
    /// conditions.
    pub context_files_enabled: bool,
    pub skills_enabled: bool,
}

impl Default for RunConfig {
    fn default() -> Self {
        Self { label: "base".to_owned(), timeout: None, max_turns: None, context_files_enabled: false, skills_enabled: true }
    }
}

/// What one run of one task under one harness produced. Written as `execution.json` in the run's
/// directory, beside the session file it came from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionRecord {
    /// The harness's own label, from its directory name.
    pub harness: String,
    /// What the run was called: `base`, `invariant-1`.
    pub label: String,
    pub task: String,
    /// The request, verbatim, so a record can be read without opening the task again.
    pub prompt: String,
    pub provider: String,
    pub model: String,
    pub outcome: Outcome,
    /// What ended the run, when that is not nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Model requests: the cost of the run in the one unit comparable across harnesses.
    pub steps: u64,
    pub tool_calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// US dollars, or `None` when a model has no known price — never a total that left those
    /// answers out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_cost: Option<f64>,
    /// The last thing the agent said.
    pub answer: String,
    pub deliverables: Vec<Deliverable>,
    /// The workspace the run worked in, and the session file that holds the whole trajectory.
    pub workspace: String,
    pub transcript: String,
    pub started_at: u64,
    pub finished_at: u64,
    /// What the harness costs every request, so a piece of evidence and its price are read
    /// together.
    pub always_on_bytes: u64,
    /// The conditions the run went out under, so two records can be compared for more than their
    /// harnesses.
    pub conditions: RunConditions,
}

#[cfg(test)]
pub(crate) fn blank_record(label: &str) -> ExecutionRecord {
    // A record with no run behind it. Only tests build one: the fields that matter for a real
    // comparison — outcome, conditions, deliverables — are all empty here, which is exactly what makes
    // it useless outside a test that only needs an identity and a workspace path.
    ExecutionRecord {
        harness: label.to_owned(),
        label: label.to_owned(),
        task: "task".to_owned(),
        prompt: String::new(),
        provider: "fake".to_owned(),
        model: "fake".to_owned(),
        outcome: Outcome::Completed,
        error: None,
        steps: 1,
        tool_calls: 0,
        input_tokens: 0,
        output_tokens: 0,
        estimated_cost: None,
        answer: String::new(),
        deliverables: Vec::new(),
        workspace: String::new(),
        transcript: String::new(),
        started_at: 0,
        finished_at: 1,
        always_on_bytes: 0,
        conditions: RunConditions {
            provider: "fake".to_owned(),
            model: "fake".to_owned(),
            max_turns: None,
            timeout_seconds: None,
            context_files: false,
            skills: false,
            allowed_tools: None,
            extensions: Vec::new(),
        },
    }
}

/// The parts of a run's configuration that make two runs comparable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunConditions {
    pub provider: String,
    pub model: String,
    pub max_turns: Option<u32>,
    pub timeout_seconds: Option<u64>,
    pub context_files: bool,
    pub skills: bool,
    /// The tools the run was limited to, if it was.
    pub allowed_tools: Option<Vec<String>>,
    /// The extensions compiled into the run. A harness whose plugin names an extension that is
    /// not here did not mount what it declared.
    pub extensions: Vec<String>,
}

impl ExecutionRecord {
    /// `execution.json` in `directory`, which a later stage reads back rather than re-derives.
    pub fn write_json(&self, directory: &Path) -> Result<PathBuf, HarnessError> {
        std::fs::create_dir_all(directory).map_err(|error| HarnessError::io(directory, &error))?;
        let path = directory.join("execution.json");
        let text = serde_json::to_string_pretty(self).map_err(|error| HarnessError(format!("could not write the record: {error}")))?;
        std::fs::write(&path, format!("{text}\n")).map_err(|error| HarnessError::io(&path, &error))?;
        Ok(path)
    }

    pub fn read_json(path: &Path) -> Result<Self, HarnessError> {
        let raw = std::fs::read_to_string(path).map_err(|error| HarnessError::io(path, &error))?;
        serde_json::from_str(&raw).map_err(|error| HarnessError(format!("{} is not an execution record: {error}", shown(path))))
    }

    /// Whether the run left anything at all. The costliest failure on this work is a run that
    /// produces nothing, and a fluent answer is exactly what hides it.
    pub fn produced(&self) -> bool {
        !self.deliverables.is_empty()
    }

    /// One line per fact, for a terminal and for a step record.
    pub fn format(&self) -> String {
        let cost = match self.estimated_cost {
            Some(cost) => format!("${cost:.4}"),
            None => "price unknown".to_owned(),
        };
        let deliverables = match self.deliverables.len() {
            0 => "nothing".to_owned(),
            1 => format!("`{}`", self.deliverables[0].path),
            count => format!("{count} files: {}", self.deliverables.iter().map(|file| format!("`{}`", file.path)).collect::<Vec<_>>().join(", ")),
        };
        let mut lines = vec![
            format!("{} [{}] {} — {}", self.label, self.harness, self.outcome.as_str(), self.task),
            format!("  steps {} · tool calls {} · tokens {}/out {} · {cost}", self.steps, self.tool_calls, self.input_tokens, self.output_tokens),
            format!("  produced {deliverables}"),
        ];
        if let Some(error) = &self.error {
            lines.push(format!("  stopped: {error}"));
        }
        let answer = self.answer.trim();
        if !answer.is_empty() {
            let shown = if answer.chars().count() > 400 { format!("{}…", answer.chars().take(400).collect::<String>()) } else { answer.to_owned() };
            lines.push(format!("  said: {}", shown.replace('\n', "\n        ")));
        }
        lines.join("\n")
    }

    /// The same facts as a Markdown section, for a step record a person reads.
    pub fn markdown(&self) -> String {
        let deliverables =
            if self.produced() { self.deliverables.iter().map(|file| format!("`{}`", file.path)).collect::<Vec<_>>().join(", ") } else { "none".to_owned() };
        let mut lines = vec![
            format!("## {} (harness `{}`)", self.label, self.harness),
            String::new(),
            format!("- outcome: {}", self.outcome.as_str()),
            format!("- steps: {} · tool calls: {}", self.steps, self.tool_calls),
            format!("- deliverables: {deliverables}"),
            format!("- workspace: {}", self.workspace),
        ];
        if let Some(error) = &self.error {
            lines.push(format!("- stopped: {error}"));
        }
        lines.push(String::new());
        lines.push(self.answer.trim().to_owned());
        lines.join("\n")
    }
}

/// Whether two records came from runs that can be compared at all. The answer is a list of what
/// differs, because "these two runs are not comparable" without the reason is not actionable.
pub fn matched(base: &ExecutionRecord, other: &ExecutionRecord) -> Vec<String> {
    let mut differences = Vec::new();
    if base.task != other.task {
        differences.push(format!("the task: {} against {}", base.task, other.task));
    }
    if base.prompt != other.prompt {
        differences.push("the request text".to_owned());
    }
    if base.conditions.model != other.conditions.model || base.conditions.provider != other.conditions.provider {
        differences.push(format!(
            "the model: {}/{} against {}/{}",
            base.conditions.provider, base.conditions.model, other.conditions.provider, other.conditions.model
        ));
    }
    if base.conditions.max_turns != other.conditions.max_turns {
        differences.push(format!("the turn budget: {:?} against {:?}", base.conditions.max_turns, other.conditions.max_turns));
    }
    if base.conditions.timeout_seconds != other.conditions.timeout_seconds {
        differences.push("the time limit".to_owned());
    }
    if base.conditions.allowed_tools != other.conditions.allowed_tools {
        differences.push("the tools the run could use".to_owned());
    }
    if base.conditions.skills != other.conditions.skills {
        differences.push("whether skills load".to_owned());
    }
    if base.conditions.context_files != other.conditions.context_files {
        differences.push("whether project instructions load".to_owned());
    }
    if base.conditions.extensions != other.conditions.extensions {
        differences.push("the extensions in the build".to_owned());
    }
    differences
}

/// Where one run happened: the task's material copied in, and the record beside it.
#[derive(Debug, Clone)]
pub struct Workspace {
    root: PathBuf,
    work: PathBuf,
}

impl Workspace {
    /// Create `<directory>/<label>`, with the task's material copied into `work/`.
    ///
    /// Each run gets its own: two harnesses sharing a directory would see each other's
    /// deliverables, and the difference between them would be the order they ran in.
    pub fn create(task: &Task, directory: &Path, label: &str) -> Result<Self, HarnessError> {
        let root = directory.join(label);
        if root.exists() {
            return Err(HarnessError(format!("{} already exists; a workspace is made fresh for each run", shown(&root))));
        }
        let work = root.join("work");
        std::fs::create_dir_all(&root).map_err(|error| HarnessError::io(&root, &error))?;
        task.stage(&work)?;
        Ok(Workspace { root, work })
    }

    /// The directory the agent works in, and the one a deliverable is looked for in.
    pub fn work(&self) -> &Path {
        &self.work
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

/// Run `task` under the harness at `harness`, in `workspace`, from `base` options.
///
/// `base` is whatever a real run would have been given — provider, model, catalog, credentials,
/// extensions. This copies it, points it at the workspace, mounts the harness, and runs the task's
/// request once. The session file and `execution.json` are written into the workspace.
pub async fn execute(task: &Task, harness: &Path, workspace: &Workspace, base: &SessionOptions, config: &RunConfig) -> Result<ExecutionRecord, String> {
    let opened = Harness::open(harness).map_err(|error| error.to_string())?;
    let started_at = now();
    let transcript = workspace.root().join("session.jsonl");
    let mut options = base.clone();
    options.cwd = workspace.work().to_path_buf();
    // A run's trajectory is an ordinary session file, written beside the record that describes it,
    // so the evidence a composition leaned on can be opened and read a week later. `New`, because
    // the file does not exist yet: it is this run's, and nothing is resumed into it.
    options.target = SessionTarget::New;
    options.storage = Some(Arc::new(JsonlSessionStorage::new(transcript.clone(), None)));
    options.harness = Some(harness.to_path_buf());
    options.max_turns = config.max_turns;
    options.context_files_enabled = config.context_files_enabled;
    options.skills_enabled = config.skills_enabled;
    // A run nobody is watching must not stop to ask. An extension that puts a question to a person
    // who is not there hangs until the timeout, and a timeout is a worse answer than a refusal.
    options.trust_override = Some(true);
    options.session_id = None;

    let session = CodingSession::open(options).await.map_err(|error| format!("could not open the run: {error}"))?;
    let conditions = conditions(&session, config);
    let before = inventory(workspace.work());

    let prompt = match session.prompt(task.prompt(), PromptOptions::default()).await {
        Ok(outcome) => outcome,
        Err(error) => {
            return Ok(collect(task, &opened, workspace, &session, config, conditions, Outcome::Failed, Some(error.to_string()), started_at, before).await);
        }
    };
    // A prompt that was queued rather than run has not asked anything yet, and a record of a run
    // that never happened would be worse than no record.
    if prompt != PromptOutcome::Started {
        return Ok(collect(
            task,
            &opened,
            workspace,
            &session,
            config,
            conditions,
            Outcome::Failed,
            Some(format!("the request was not sent ({prompt:?})")),
            started_at,
            before,
        )
        .await);
    }

    let outcome = match config.timeout {
        Some(limit) => {
            if tokio::time::timeout(limit, drain(session.subscribe())).await.is_err() {
                session.cancel();
                // Let the cancelled run come to rest, so its tool calls get results and the
                // transcript stays a valid one.
                let _ = tokio::time::timeout(Duration::from_secs(10), drain(session.subscribe())).await;
                Outcome::TimedOut
            } else {
                ending(&session)
            }
        }
        None => {
            drain(session.subscribe()).await;
            ending(&session)
        }
    };
    let error = match &outcome {
        Outcome::Completed => None,
        _ => last_failure(&session),
    };
    Ok(collect(task, &opened, workspace, &session, config, conditions, outcome, error, started_at, before).await)
}

/// Read events until the run is idle. What the run was worth is read off the transcript after it,
/// not off the events: the events say what happened while it ran, the last message says how it
/// ended, and only one of those two is saved for someone to check later.
pub(crate) async fn drain(mut events: SessionEvents) {
    while let Some(event) = events.recv().await {
        if matches!(event, SessionEvent::AgentSettled) {
            break;
        }
    }
}

/// How the run ended, from its last message. `max_turns` is its own answer rather than a failure:
/// a run that was cut off mid-work says something different about a harness than one that could
/// not get an answer at all.
pub(crate) fn ending(session: &CodingSession) -> Outcome {
    let messages = session.messages();
    match messages.iter().rev().find_map(|message| message.as_assistant()) {
        Some(last) if last.stop_reason == StopReason::Error => {
            if failure_text(last).contains("max_turns") {
                Outcome::MaxTurns
            } else {
                Outcome::Failed
            }
        }
        Some(last) if last.stop_reason == StopReason::Aborted => Outcome::Cancelled,
        _ => Outcome::Completed,
    }
}

/// The text of the failure the run ended on, if it ended on one.
pub(crate) fn last_failure(session: &CodingSession) -> Option<String> {
    let messages = session.messages();
    let last = messages.iter().rev().find_map(|message| message.as_assistant())?;
    if last.stop_reason != StopReason::Error && last.stop_reason != StopReason::Aborted {
        return None;
    }
    let text = failure_text(last);
    let text = text.trim();
    Some(if text.is_empty() { format!("the run ended with {:?}", last.stop_reason) } else { text.to_owned() })
}

/// Why an assistant message counts as a failure. A provider error and a turn limit both land in
/// `error_message`, and a run that ended with one of them said nothing in its content.
fn failure_text(message: &tau_ai::AssistantMessage) -> String {
    match &message.error_message {
        Some(error) if !error.trim().is_empty() => error.clone(),
        _ => message.text(),
    }
}

/// What the session ended up running with, taken from the session rather than from what was
/// asked for: a model restored from the session file or chosen from state is still the model that
/// answered, and it is the answer that is being compared.
fn conditions(session: &CodingSession, config: &RunConfig) -> RunConditions {
    let model = session.model();
    RunConditions {
        provider: model.provider,
        model: model.model,
        max_turns: config.max_turns,
        timeout_seconds: config.timeout.map(|limit| limit.as_secs()),
        context_files: config.context_files_enabled,
        skills: config.skills_enabled,
        allowed_tools: session.allowed_tools(),
        extensions: session.extension_names(),
    }
}

#[allow(clippy::too_many_arguments)]
async fn collect(
    task: &Task,
    harness: &Harness,
    workspace: &Workspace,
    session: &CodingSession,
    config: &RunConfig,
    conditions: RunConditions,
    outcome: Outcome,
    error: Option<String>,
    started_at: u64,
    before: BTreeMap<String, (u64, String)>,
) -> ExecutionRecord {
    let stats = session.stats();
    let answer = session.messages().iter().rev().find_map(|message| message.as_assistant().map(|message| message.text())).unwrap_or_default().trim().to_owned();
    let deliverables: Vec<Deliverable> = inventory(workspace.work())
        .into_iter()
        .filter(|(path, seen)| before.get(path) != Some(seen))
        .map(|(path, (bytes, _))| Deliverable { path, bytes })
        .collect();
    let record = ExecutionRecord {
        harness: harness.label(),
        label: config.label.clone(),
        task: task.label(),
        prompt: task.prompt().to_owned(),
        provider: conditions.provider.clone(),
        model: conditions.model.clone(),
        outcome,
        error,
        steps: stats.assistant_message_count,
        tool_calls: stats.tool_call_count,
        input_tokens: stats.input_tokens,
        output_tokens: stats.output_tokens,
        estimated_cost: stats.estimated_cost,
        answer,
        deliverables,
        workspace: shown(workspace.root()),
        transcript: shown(&workspace.root().join("session.jsonl")),
        started_at,
        finished_at: now(),
        always_on_bytes: harness.cost().always_on_bytes,
        conditions,
    };
    if let Err(error) = record.write_json(workspace.root()) {
        // The record is the point of the run: a probe whose evidence cannot be written is a failed
        // probe, and saying so here beats a step that reads a directory with nothing in it.
        return ExecutionRecord { error: Some(format!("{error}; and the record could not be written: {error}")), ..record };
    }
    // The run's bookkeeping gets the same patience a closing session gets, and no more.
    let _ = tokio::time::timeout(Duration::from_secs(30), session.close()).await;
    record
}

/// Every file under `directory`, by relative path, keyed by what it holds rather than by how big
/// it is. A run that edited the material without changing its length still changed it, and two
/// inventories compared by size would call that "no deliverables".
fn inventory(directory: &Path) -> BTreeMap<String, (u64, String)> {
    fn walk(root: &Path, directory: &Path, found: &mut BTreeMap<String, (u64, String)>) {
        for entry in crate::resources::sorted_entries(directory) {
            if entry.is_dir() {
                walk(root, &entry, found);
                continue;
            }
            let relative = entry.strip_prefix(root).unwrap_or(&entry).display().to_string().replace('\\', "/");
            found.insert(relative, fingerprint(&entry));
        }
    }
    let mut found = BTreeMap::new();
    walk(directory, directory, &mut found);
    found
}

/// The bytes of a file and their digest, so a comparison says "different content" rather than
/// "different size". A file that cannot be read is recorded by name and treated as changed.
fn fingerprint(path: &Path) -> (u64, String) {
    match std::fs::read(path) {
        Ok(bytes) => {
            use sha2::Digest;
            let mut hasher = sha2::Sha256::new();
            hasher.update(&bytes);
            let digest = hasher.finalize();
            let hex = digest.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
            (bytes.len() as u64, hex)
        }
        Err(_) => (0, String::new()),
    }
}

pub(crate) fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|since| since.as_secs()).unwrap_or_default()
}

#[cfg(test)]
mod tests;
