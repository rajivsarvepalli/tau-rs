//! Choosing between finished answers, without knowing which harness made them.
//!
//! The step and the series produce several *executed states*: the reference run under the unmodified
//! harness, and one run per successor. Someone has to decide which answer goes to the person who asked —
//! and with no grader in the open world, the only thing that can decide is a session reading the artifacts
//! against the request. That session is this module.
//!
//! Two properties carry the whole design, both from the paper's Prompt 5:
//!
//! - **The candidates are anonymous.** An id must not say `base` or `round-3`, because a selector that knew
//!   which run came from the unmodified harness would favour the one that sounds newest, and the point of
//!   the exercise is that the *artifact* is judged. Being told explicitly that picking the unmodified one
//!   is a valid outcome is part of the mechanism, not a courtesy.
//! - **It chooses, it does not write.** The selector returns an existing output and synthesises nothing, and
//!   it sees no harness at all. The moment it can improve an artifact it stops being a comparison and
//!   becomes a third round nobody budgeted for.
//!
//! Selection adds no harness revision, and at one candidate there is nothing to select: the caller skips
//! this entirely.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::harness::components::shown;
use crate::harness::improve::{EditorConfig, StageOutcome, run_stage_with_tools};
use crate::harness::run::ExecutionRecord;
use crate::session::SessionOptions;

/// The brief the selector reads.
pub const SELECT: &str = include_str!("prompts/select.md");

/// The tools a selector gets. One. It reads; it does not write, edit or run, and it certainly does not
/// improve the artifacts it is comparing.
pub const SELECTOR_TOOLS: [&str; 1] = ["read"];

/// How much of one deliverable reaches the comparison, in bytes. Enough for a document, not enough for a
/// data dump; the marker says what was left out, and the prompt says a marker is not a defect.
const FILE_CAP: u64 = 6_000;

/// One executed state waiting to be compared: where its record came from, and the record itself.
#[derive(Debug, Clone)]
pub struct State {
    /// What produced it — `base`, `round-2`, `successor`. Kept out of the id on purpose.
    pub source: String,
    pub record: ExecutionRecord,
}

/// Whether a set of executed states is worth a session at all.
///
/// One state is not a comparison, and the paper bypasses selection below two candidates. Exposed because
/// the caller has to know this *before* it makes a directory and spends a session agreeing with itself.
pub fn worth_selecting(states: &[State]) -> bool {
    states.len() > 1
}

/// The pool as the selector saw it, and what it made of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Selection {
    /// The anonymous id the selector named, verbatim.
    pub chosen_id: String,
    /// Which state that was. This is the only place the mapping is written down, and it is written after
    /// the choice rather than before it.
    pub chosen_source: String,
    /// The selector's `<why>` block.
    pub why: String,
    /// Every id shown to the selector and what it stood for, in the order the selector saw them.
    pub pool: Vec<PoolEntry>,
    /// Why this is not what the selector said, when it is not: an unknown id, or no answer at all.
    pub fallback: Option<String>,
    /// The chosen state's own record, so the reader can check it delivered.
    pub deliverables: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolEntry {
    pub id: String,
    pub source: String,
    pub produced: usize,
}

/// Opaque, stable, and carrying no hint of origin. A hash of the seed and the source: the same series
/// replays the same ids, which is what makes a selection auditable after the fact — and why the seed is
/// the caller's to pass, so a run can be re-read, or a scripted one written at all.
pub fn anonymous_id(seed: u64, source: &str) -> String {
    let mut hasher = DefaultHasher::new();
    seed.hash(&mut hasher);
    source.hash(&mut hasher);
    format!("answer-{:04x}", (hasher.finish() % 0x10_0000) as u32)
}

/// The pool as the selector will see it: the ids in a shuffled order, so position does not leak which was
/// the base and which was the last round. The shuffle is derived from the seed, not from the clock — an
/// auditable record has to be reproducible.
fn order(states: &[State], seed: u64) -> Vec<usize> {
    let mut indexed: Vec<(u64, usize)> = states
        .iter()
        .enumerate()
        .map(|(position, state)| {
            let mut hasher = DefaultHasher::new();
            seed.hash(&mut hasher);
            state.source.hash(&mut hasher);
            (hasher.finish(), position)
        })
        .collect();
    indexed.sort_by_key(|(key, position)| (*key, *position));
    indexed.into_iter().map(|(_, position)| position).collect()
}

/// Render one produced file for comparison. Text arrives as it is, capped; anything else is described,
/// because a selector cannot compare a spreadsheet's bytes and should not pretend it can.
fn render_file(path: &Path, work: &Path) -> String {
    let shown_path = path.strip_prefix(work).unwrap_or(path).to_string_lossy().replace('\\', "/");
    let Ok(metadata) = std::fs::metadata(path) else { return format!("### `{shown_path}`\n\n(cannot be opened)\n\n") };
    if !path.is_file() {
        return format!("### `{shown_path}`\n\n(a directory, {} bytes of entries)\n\n", metadata.len());
    }
    let Ok(bytes) = std::fs::read(path) else { return format!("### `{shown_path}`\n\n(cannot be read)\n\n") };
    if bytes.len() as u64 > FILE_CAP {
        let kept = std::fs::File::open(path).and_then(|mut file| {
            let mut buffer = Vec::new();
            let read = std::io::Read::read_to_end(&mut file, &mut buffer);
            read.map(|_| buffer)
        });
        let kept = kept.unwrap_or_default();
        let head = String::from_utf8_lossy(&kept[..FILE_CAP as usize]).into_owned();
        return format!(
            "### `{shown_path}`\n\n```text\n{head}\n```\n\n[truncated at {FILE_CAP} of {} bytes for this comparison; that is the renderer, not the artifact]\n\n",
            bytes.len()
        );
    }
    match String::from_utf8(bytes.clone()) {
        Ok(text) => format!("### `{shown_path}`\n\n```text\n{text}\n```\n\n"),
        Err(_) => format!("### `{shown_path}`\n\n(not text: {} bytes)\n\n", bytes.len()),
    }
}

/// What one run produced, as a file the selector can read. A run that produced nothing says so in those
/// words, because "no deliverable" is the one fact the comparison turns on and it must not be inferable
/// only from an empty file.
fn render_state(state: &State, id: &str, work_root: &Path) -> String {
    let work = work_root.join("work");
    let mut out = format!(
        "# `{id}`\n\nDeliverables: {}\n\n",
        if state.record.deliverables.is_empty() { "none".to_owned() } else { state.record.deliverables.len().to_string() }
    );
    if state.record.deliverables.is_empty() {
        out.push_str("**This run produced no file at all.** Its last message was:\n\n```text\n");
        out.push_str(&state.record.answer);
        out.push_str("\n```\n");
        return out;
    }
    for deliverable in &state.record.deliverables {
        out.push_str(&render_file(&work.join(&deliverable.path), &work));
    }
    out
}

/// Stage the comparison and run the session over it.
///
/// `run_dir` is the directory the selector works in; the pool is written under its `context/`, which is
/// also where the selector's own transcript lands, so one directory holds the choice and its reasoning.
pub async fn select(states: &[State], run_dir: &Path, base: &SessionOptions, config: &EditorConfig, seed: u64) -> Result<Selection, String> {
    if states.is_empty() {
        return Err("there is nothing to choose between".to_owned());
    }
    if !worth_selecting(states) {
        // One candidate is not a comparison. The caller does not ask, and this says so rather than
        // spending a session agreeing with itself.
        return Err("one executed state: selection is bypassed below two".to_owned());
    }
    let order = order(states, seed);
    let context = run_dir.join("context");
    std::fs::create_dir_all(context.join("candidates")).map_err(|error| format!("could not create {}: {error}", shown(&context)))?;

    let mut pool = Vec::new();
    for &position in &order {
        let state = &states[position];
        let id = anonymous_id(seed, &state.source);
        // A collision would be a silent mixing of two answers; the id is 16 bits and the pool is small,
        // but the failure is the kind worth refusing outright.
        if pool.iter().any(|entry: &PoolEntry| entry.id == id) {
            return Err(format!("two candidates were given the same anonymous id {id}"));
        }
        let rendered = render_state(state, &id, Path::new(&state.record.workspace));
        std::fs::write(context.join("candidates").join(format!("{id}.md")), &rendered)
            .map_err(|error| format!("could not write the candidate {id}: {error}"))?;
        pool.push(PoolEntry { id, source: state.source.clone(), produced: state.record.deliverables.len() });
    }

    // The request and its material, because a choice with nothing to check against is a preference. A
    // step's own run directory already carries both, so this only fills in what is missing.
    if !context.join("task.md").is_file()
        && let Some(prompt) = std::fs::read_to_string(run_dir.join("task.md")).ok()
    {
        let _ = std::fs::write(context.join("task.md"), prompt);
    }
    let prompt = format!(
        "{SELECT}\n\n---\n\nYour working directory is `{}`. There are {} candidates: {}. Read each one, read \
         `context/task.md` and `context/source/`, and answer with `<why>` and then `choice: <id>`.\n",
        shown(run_dir),
        pool.len(),
        pool.iter().map(|entry| format!("`{}`", entry.id)).collect::<Vec<_>>().join(", ")
    );
    let outcome: StageOutcome = run_stage_with_tools(run_dir, run_dir, "select", &prompt, base, config, &SELECTOR_TOOLS).await?;

    Ok(interpret(&outcome, &pool))
}

/// Read the choice out of a session's answer. Deliberately forgiving about *form* — a code fence, a bare
/// id, prose around it — and strict about substance: an id that was not shown is not a choice, and the
/// fallback is recorded rather than quietly becoming the first candidate.
fn interpret(outcome: &StageOutcome, pool: &[PoolEntry]) -> Selection {
    let text = format!("{}\n{}", outcome.answer, outcome.notes.join("\n"));
    let why = between(&text, "<why>", "</why>").unwrap_or_else(|| first_lines(&text, 6));
    let named = find_choice(&text);
    match named.as_deref().and_then(|word| pool.iter().find(|entry| entry.id.eq_ignore_ascii_case(word))) {
        Some(entry) => {
            Selection { chosen_id: entry.id.clone(), chosen_source: entry.source.clone(), why, pool: pool.to_vec(), fallback: None, deliverables: Vec::new() }
        }
        None => {
            // Refused rather than guessed. The selector naming `answer-99ff` means it invented an
            // artifact, and the caller has to see that instead of receiving a plausible pick.
            let fallback = match &outcome.error {
                Some(error) => format!("the session ended with an error: {error}"),
                None => format!("it named {} and that was not one of the candidates shown", named.unwrap_or_else(|| "(nothing)".to_owned())),
            };
            Selection { chosen_id: String::new(), chosen_source: String::new(), why, pool: pool.to_vec(), fallback: Some(fallback), deliverables: Vec::new() }
        }
    }
}

/// The word after `choice:` or inside a ```choice fence, if there is one. Last one wins: the format says
/// the choice comes last, and a session that reconsidered has said what it means at the end.
fn find_choice(text: &str) -> Option<String> {
    const MARKERS: [&str; 4] = ["choice:", "the choice is ", "the answer is ", "answer:"];
    let mut found: Option<String> = None;
    // Forward, keeping the last: a session that says `choice: A` and then writes "on reflection,
    // choice: B" has chosen B, and the format tells it to put the choice last. Reading the first match
    // instead would deliver the answer it changed its mind about.
    for line in text.lines() {
        let lowered = line.trim().to_ascii_lowercase();
        for marker in MARKERS {
            if let Some(position) = lowered.rfind(marker) {
                let rest = &line.trim()[position + marker.len()..];
                let word: String = rest.trim_start().chars().take_while(|c| c.is_alphanumeric() || *c == '-' || *c == '_').collect();
                if !word.is_empty() {
                    found = Some(word);
                }
            }
        }
    }
    found.or_else(|| {
        // A bare id on its own line is still a choice; a session that ignored the format should not be
        // punished for it as long as what it meant is unambiguous.
        text.lines().rev().map(str::trim).find(|line| pool_like(line)).map(str::to_owned)
    })
}

fn pool_like(line: &str) -> bool {
    let word = line.trim_matches(|c: char| c == '`' || c == '.' || c == ':');
    word.starts_with("answer-") && word.len() <= 16 && word.chars().all(|c| c.is_alphanumeric() || c == '-')
}

fn between(text: &str, open: &str, close: &str) -> Option<String> {
    let start = text.rfind(open)? + open.len();
    let rest = &text[start..];
    let end = rest.find(close)?;
    let value = rest[..end].trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn first_lines(text: &str, count: usize) -> String {
    text.lines().take(count).collect::<Vec<_>>().join("\n").trim().to_owned()
}

impl Selection {
    /// Which state won, if any.
    pub fn chosen(&self) -> Option<&str> {
        (!self.chosen_id.is_empty()).then_some(self.chosen_source.as_str())
    }

    /// The deliverables the winner produced, for the caller to fill in after the fact.
    pub fn with_deliverables(mut self, deliverables: Vec<String>) -> Self {
        self.deliverables = deliverables;
        self
    }

    /// How it reads in `series.md` and `step.md`.
    pub fn format(&self) -> String {
        match self.chosen() {
            Some(source) => format!(
                "`{}` — from {} (of {} shown; base and adapted alike). {}",
                self.chosen_id,
                source,
                self.pool.len(),
                self.why.lines().next().unwrap_or("").trim()
            ),
            None => format!("nothing selected: {}", self.fallback.clone().unwrap_or_else(|| "no reason given".to_owned())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::run::{Deliverable, blank_record};

    fn outcome(answer: &str) -> StageOutcome {
        StageOutcome {
            label: "select".into(),
            notes: Vec::new(),
            answer: answer.into(),
            steps: 3,
            tool_calls: 1,
            seconds: 2,
            error: None,
            transcript: String::new(),
        }
    }

    fn pool() -> Vec<PoolEntry> {
        vec![
            PoolEntry { id: "answer-1111".into(), source: "base".into(), produced: 1 },
            PoolEntry { id: "answer-2222".into(), source: "round-1".into(), produced: 2 },
        ]
    }

    #[test]
    fn an_id_says_nothing_about_the_harness_that_made_it() {
        // The whole method depends on this: a selector that could tell the unmodified run from an
        // adapted one would favour whichever sounds newer, which is the bias the anonymity exists to
        // remove. An id is a hash, and the mapping is written down only afterwards.
        for source in ["base", "round-1", "round-2", "successor", "reference"] {
            let id = anonymous_id(1234, source);
            assert!(id.starts_with("answer-"), "{id}");
            // The words are the leak. Digits cannot be checked this way — an id is hex, and hex contains
            // every digit — so what matters is that no word naming an origin survives into it.
            for word in ["base", "round", "successor", "reference"] {
                assert!(!id.to_lowercase().contains(word), "{id} leaks {source}");
            }
        }
        // Same seed, same ids: a series read back months later has to mean the same thing.
        assert_eq!(anonymous_id(7, "base"), anonymous_id(7, "base"));
        assert_ne!(anonymous_id(7, "base"), anonymous_id(8, "base"));
    }

    #[test]
    fn the_pool_is_shuffled_but_never_changed() {
        let states: Vec<State> = (0..6).map(|i| State { source: format!("round-{i}"), record: blank_record(&format!("round-{i}")) }).collect();
        let first = order(&states, 99);
        let mut sorted = first.clone();
        sorted.sort();
        assert_eq!(sorted, vec![0, 1, 2, 3, 4, 5], "every state is shown exactly once");
        assert_eq!(first, order(&states, 99), "and the order is reproducible");
    }

    #[test]
    fn a_choice_names_the_candidate_it_picked() {
        let chosen = interpret(&outcome("<why>DELIVERY: two files, one total.</why>\n\nchoice: answer-2222\n"), &pool());
        assert_eq!(chosen.chosen(), Some("round-1"));
        assert_eq!(chosen.chosen_id, "answer-2222");
        assert_eq!(chosen.why, "DELIVERY: two files, one total.");
        assert!(chosen.fallback.is_none());
    }

    #[test]
    fn a_choice_for_an_id_that_was_never_shown_is_refused_and_said() {
        // Inventing an artifact is a fact about the session, and the caller must see it rather than
        // receive the first candidate as a plausible-looking default.
        let chosen = interpret(&outcome("<why>fine</why>\n\nchoice: answer-9999\n"), &pool());
        assert_eq!(chosen.chosen(), None);
        assert!(chosen.fallback.as_deref().unwrap_or_default().contains("answer-9999"), "{:?}", chosen.fallback);
        assert_eq!(chosen.pool.len(), 2, "the pool it was given is still recorded");

        let silent = interpret(&outcome("I think they are all acceptable."), &pool());
        assert_eq!(silent.chosen(), None, "no id at all is not a choice");
        assert!(silent.fallback.is_some());

        let errored = StageOutcome { error: Some("out of turns".into()), ..outcome("") };
        assert!(interpret(&errored, &pool()).fallback.unwrap().contains("out of turns"));
    }

    #[test]
    fn the_format_of_a_choice_is_forgiving_and_its_substance_is_not() {
        // Fenced, bare, or restated at the end: a session that ignored the template should still be
        // understood, as long as what it meant is unambiguous. The last mention wins, because the format
        // says the choice comes last and a session that changed its mind said so at the end.
        let fenced = interpret(&outcome("```\nchoice: answer-1111\n```"), &pool());
        assert_eq!(fenced.chosen(), Some("base"));
        let bare = interpret(&outcome("Both are fine.\n\nanswer-2222\n"), &pool());
        assert_eq!(bare.chosen(), Some("round-1"));
        let changed_its_mind = interpret(&outcome("choice: answer-1111\n\nOn reflection, choice: answer-2222"), &pool());
        assert_eq!(changed_its_mind.chosen(), Some("round-1"));
    }

    fn state_with(files: &[(&str, &str)]) -> (State, tempfile::TempDir) {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let mut record = blank_record("round-1");
        record.workspace = root.path().display().to_string();
        for (name, body) in files {
            std::fs::write(work.join(name), body).unwrap();
            record.deliverables.push(Deliverable { path: name.to_string(), bytes: body.len() as u64 });
        }
        record.answer = "Done.".into();
        (State { source: "round-1".into(), record }, root)
    }

    #[test]
    fn a_run_that_produced_nothing_is_said_in_those_words() {
        // The costliest failure on this work is a run that writes no file and answers fluently. A
        // comparison that has to infer "nothing" from an empty page will infer it wrongly.
        let (state, _root) = state_with(&[]);
        let rendered = render_state(&state, "answer-1", Path::new(&state.record.workspace));
        assert!(rendered.contains("no file at all"), "{rendered}");
        assert!(rendered.contains("Done."), "its last message is shown instead: {rendered}");
    }

    #[test]
    fn a_deliverable_arrives_as_its_own_text_and_a_long_one_says_what_was_cut() {
        let (state, _root) = state_with(&[("totals.md", "total,3\n")]);
        let rendered = render_state(&state, "answer-1", Path::new(&state.record.workspace));
        assert!(rendered.contains("### `totals.md`"), "{rendered}");
        assert!(rendered.contains("total,3"), "{rendered}");

        let big = "x".repeat((FILE_CAP as usize) + 500);
        let (state, _root) = state_with(&[("long.md", &big)]);
        let rendered = render_state(&state, "answer-1", Path::new(&state.record.workspace));
        assert!(rendered.contains("truncated at"), "the marker says it was the renderer: {rendered}");
        assert!(rendered.contains("not the artifact"), "{rendered}");
    }

    #[test]
    fn one_candidate_is_not_a_comparison() {
        // The paper bypasses selection at k = 1, and a session spent agreeing with itself is a cost with
        // no evidence behind it. The caller has to know this before it creates a directory.
        let one = State { source: "base".into(), record: blank_record("base") };
        let other = State { source: "round-1".into(), record: blank_record("round-1") };
        assert!(!worth_selecting(&[]), "nothing to compare");
        assert!(!worth_selecting(std::slice::from_ref(&one)), "one state is not a pool");
        assert!(worth_selecting(&[one, other]), "two is");
    }
}
