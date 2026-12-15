//! Running one editor session: a Tau session whose job is to change files in the run directory.
//!
//! The proposer and the composer are ordinary sessions with ordinary tools, pointed at a run
//! directory and told what they own. They run **without** the harness under test mounted — the
//! improvement is done by Tau's own agent, and the harness being improved is one of the files in
//! front of it. That asymmetry is what keeps the loop from grading itself: the thing being changed
//! never gets to steer the change.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tau_agent::session::JsonlSessionStorage;

use crate::session::{CodingSession, PromptOptions, SessionOptions, SessionTarget};

/// The tools an editor session gets. It reads evidence and edits files; it does not need a browser,
/// a subagent or a long-running command.
pub const EDITOR_TOOLS: [&str; 4] = ["read", "write", "edit", "bash"];

/// What an editor session costs before it is run.
#[derive(Debug, Clone)]
pub struct EditorConfig {
    pub max_turns: Option<u32>,
    pub timeout: Option<Duration>,
}

impl Default for EditorConfig {
    fn default() -> Self {
        // An editor that cannot find what to change in twenty requests will not find it in two
        // hundred; the bound is also the budget, and a step spends five of these.
        Self { max_turns: Some(24), timeout: Some(Duration::from_secs(900)) }
    }
}

/// What one editor session did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageOutcome {
    /// `propose-invariant-1`, `compose-2`, `reflect`.
    pub label: String,
    /// The `<notes>` block it ended with, one entry per line. Empty when it emitted none, which is
    /// itself worth seeing: a proposal with no stated reason is a proposal nobody can audit.
    pub notes: Vec<String>,
    /// Whatever it said, including when there was no notes block.
    pub answer: String,
    pub steps: u64,
    pub tool_calls: u64,
    /// Wall-clock seconds the session ran for. A step spends five of these sessions, and which one
    /// took four minutes is the first thing worth knowing about a slow or stalled improvement.
    pub seconds: u64,
    /// Why the session stopped, when it did not stop itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub transcript: String,
}
/// Run one editor session whose working directory is `working_dir`, and return what it said.
///
/// The two directories are separate on purpose: sessions that run side by side each own a directory,
/// while their transcripts all land in `step_dir/stages/` so one reader can find every session of a
/// step in one place.
///
/// A transcript is written whether the session finished, errored or ran out of turns: a session that
/// failed to propose is a finding, not a missing file.
pub async fn run_stage(
    step_dir: &Path,
    working_dir: &Path,
    label: &str,
    prompt: &str,
    base: &SessionOptions,
    config: &EditorConfig,
) -> Result<StageOutcome, String> {
    run_stage_with_tools(step_dir, working_dir, label, prompt, base, config, &EDITOR_TOOLS).await
}

/// [`run_stage`] with the tool set named by the caller.
///
/// A proposer needs `write`, `edit` and `bash` because its job is to change files. A selector needs
/// exactly one tool, because its job is to compare what is already there: given a write tool it would
/// "fix" the artifact it was asked to judge, and the comparison would silently become an untracked third
/// round. Same session machinery, same transcript handling, different authority — which is the whole
/// reason this is a parameter and not a second function.
pub async fn run_stage_with_tools(
    step_dir: &Path,
    working_dir: &Path,
    label: &str,
    prompt: &str,
    base: &SessionOptions,
    config: &EditorConfig,
    tools: &[&'static str],
) -> Result<StageOutcome, String> {
    let stages = step_dir.join("stages");
    std::fs::create_dir_all(&stages).map_err(|error| format!("could not create {}: {error}", stages.display()))?;
    let transcript = stages.join(format!("{label}.jsonl"));

    let mut options = base.clone();
    options.cwd = working_dir.to_path_buf();
    options.target = SessionTarget::New;
    options.storage = Some(Arc::new(JsonlSessionStorage::new(transcript.clone(), None)));
    options.harness = None;
    options.context_files_enabled = false;
    // The editor's own skills are not part of the evidence, and a skill that loaded on one
    // proposer and not another would make the two proposals incomparable.
    options.skills_enabled = false;
    options.allowed_tools = Some(tools.iter().map(|name| (*name).to_owned()).collect());
    options.max_turns = config.max_turns;
    options.trust_override = Some(true);
    options.session_id = None;

    let session = CodingSession::open(options).await.map_err(|error| format!("could not open the editor session: {error}"))?;
    let started = crate::harness::run::now();
    if let Err(error) = session.prompt(prompt, PromptOptions::default()).await {
        let outcome = outcome_of(label, &session, &transcript, started).await;
        return Ok(StageOutcome { error: Some(error.to_string()), ..outcome });
    }
    crate::harness::run::drain(session.subscribe()).await;
    Ok(outcome_of(label, &session, &transcript, started).await)
}

/// Close the session and turn what it did into a record.
async fn outcome_of(label: &str, session: &CodingSession, transcript: &Path, started: u64) -> StageOutcome {
    let messages = session.messages();
    let answer = messages.iter().rev().find_map(|message| message.as_assistant().map(|message| message.text())).unwrap_or_default().trim().to_owned();
    let stats = session.stats();
    let error = match crate::harness::run::ending(session) {
        crate::harness::run::Outcome::Completed => None,
        _ => crate::harness::run::last_failure(session),
    };
    let notes = parse_notes(&answer);
    let _ = tokio::time::timeout(Duration::from_secs(30), session.close()).await;
    StageOutcome {
        label: label.to_owned(),
        notes,
        answer,
        steps: stats.assistant_message_count,
        tool_calls: stats.tool_call_count,
        seconds: crate::harness::run::now().saturating_sub(started),
        error,
        transcript: crate::harness::components::shown(transcript),
    }
}

/// The lines of the session's `<notes>` block.
///
/// The prompt asks for one block and nothing else; a session that wraps it in prose, or emits two,
/// still gets its notes read. What is *not* invented is a note: no block is reported as none,
/// because a proposal with no stated reason is the thing the next stage has to see.
pub fn parse_notes(answer: &str) -> Vec<String> {
    let mut notes = Vec::new();
    let mut rest = answer;
    while let Some(start) = rest.find("<notes>") {
        let after = &rest[start + "<notes>".len()..];
        let (body, tail) = match after.find("</notes>") {
            Some(end) => (&after[..end], &after[end + "</notes>".len()..]),
            None => (after, ""),
        };
        for line in body.lines() {
            let line = line.trim().trim_start_matches(['-', '*']).trim();
            if !line.is_empty() && !line.starts_with("```") {
                notes.push(line.to_owned());
            }
        }
        rest = tail;
    }
    notes
}

/// A file the stage wrote, so a step record can point at the session that produced it.
pub fn write_notes(path: &Path, outcome: &StageOutcome) -> Result<PathBuf, String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    let mut text = String::new();
    if outcome.notes.is_empty() {
        text.push_str("(no `<notes>` block)\n\n");
    } else {
        for note in &outcome.notes {
            text.push_str("- ");
            text.push_str(note);
            text.push('\n');
        }
    }
    if let Some(error) = &outcome.error {
        text.push_str(&format!("\nstopped: {error}\n"));
    }
    if !outcome.answer.trim().is_empty() && outcome.notes.is_empty() {
        text.push_str(&format!("\n{}\n", outcome.answer.trim()));
    }
    std::fs::write(path, text).map_err(|error| format!("could not write {}: {error}", path.display()))?;
    Ok(path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_notes_block_is_read_whatever_it_is_wrapped_in() {
        let answer = "I made two changes.\n\n<notes>\n- guardrails.md -> the run skipped the check\n- added scripts/count.sh\n</notes>\nDone.";
        assert_eq!(parse_notes(answer), ["guardrails.md -> the run skipped the check", "added scripts/count.sh"]);
    }

    #[test]
    fn two_blocks_are_both_read_and_a_missing_one_is_none() {
        let answer = "<notes>- one</notes> and <notes>- two\nthree</notes>";
        assert_eq!(parse_notes(answer), ["one", "two", "three"]);
        assert!(parse_notes("I changed nothing worth naming.").is_empty());
        // An unclosed block is still what the session meant.
        assert_eq!(parse_notes("<notes>\n- forgot to close it\n"), ["forgot to close it"]);
    }

    #[test]
    fn an_editor_gets_the_tools_a_file_editing_session_needs() {
        assert_eq!(EDITOR_TOOLS, ["read", "write", "edit", "bash"]);
    }
}
