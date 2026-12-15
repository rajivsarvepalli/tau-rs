//! Turning a finished step into entries: the outer loop's *Propose*, run on the improver.
//!
//! A step already knows more than its successor. It knows two proposals that were rejected and why,
//! a reference run that went astray in a particular way, and a composition that chose one mechanism
//! over another. None of that survives into the harness, which is a directory of instructions — so it
//! goes here instead, where the next task's editors can read it.
//!
//! The session is an ordinary editor session pointed at the run directory, writing entry files into
//! `context/entries/`. Nothing about it is trusted: [`Library::add`] merges by slug and keeps the
//! counters it already had, and the counters themselves are written only by
//! [`Library::reinforce`](super::Library::reinforce) from a step record — never by the prose.

use std::path::{Path, PathBuf};

use crate::harness::components::shown;
use crate::harness::improve::{EditorConfig, run_stage};
use crate::harness::library::{Entry, Library, slugify};
use crate::session::SessionOptions;

/// The brief the extraction session reads.
pub const EXTRACT: &str = include_str!("prompts/extract.md");

/// The one draft the reflector writes about the task as a whole. Its prose annotates the harness the
/// step files beside it; it is not filed as a lesson of its own.
pub const ADOPTION_DRAFT: &str = "00-adopted";

/// Where the reflector's attribution table lands among the drafts, so `ingest` can file it beside the tree
/// rather than as a lesson entry of its own.
pub const EDITS_DRAFT: &str = "00-edits";

/// Where the `<experience>` block is written down, so the adoption is annotated with the reflector's own
/// cue rather than the task's request.
pub const EXPERIENCE_DRAFT: &str = "00-experience";

/// The annotation for this task's adopted tree: the `<experience>` block if the reflector wrote one, the
/// draft file it was asked to save if not, and nothing if neither exists — which files the tree with an
/// honest "no experience was written" line rather than a made-up one.
pub fn experience_text(run_dir: &Path) -> String {
    let drafts = draft_dir(run_dir);
    if let Ok(text) = std::fs::read_to_string(drafts.join(format!("{EXPERIENCE_DRAFT}.md"))) {
        return text;
    }
    std::fs::read_to_string(drafts.join(format!("{ADOPTION_DRAFT}.md"))).unwrap_or_default()
}

/// Where a session's draft entries go, and where [`ingest`] reads them from.
pub fn draft_dir(run_dir: &Path) -> PathBuf {
    run_dir.join("context/entries")
}

/// Run the extraction session over a finished step.
pub async fn extract(run_dir: &Path, base: &SessionOptions, config: &EditorConfig) -> Result<usize, String> {
    let drafts = draft_dir(run_dir);
    std::fs::create_dir_all(&drafts).map_err(|error| format!("could not create {}: {error}", shown(&drafts)))?;
    let prompt = format!(
        "{EXTRACT}\n\n---\n\nThe step is in your working directory: `{}`. Read `step.json` and `step.md` first, then the notes and diffs they name. \
         Write each thing worth keeping as one file in `context/entries/<slug>.md`. Write none if there is nothing worth keeping — that is a real answer.\n",
        shown(run_dir)
    );
    let outcome = run_stage(run_dir, run_dir, "extract", &prompt, base, config).await?;
    // The attribution table is read out of the session's answer, not out of files it chose to write: the
    // rows are the record of what the step showed, and a session that forgot to save them still produced
    // them. `ingest` files them next to the task's adopted tree.
    let answer = format!("{}\n{}", outcome.answer, outcome.notes.join("\n"));
    let (rows, problems) = crate::harness::library::parse_edits(&answer);
    // The durable lesson, lifted out of the answer into a file the step can read when it files the tree.
    // Written by *code* from what the session said rather than trusted to the session to have saved it:
    // the `<experience>` block is the annotation of a harness the step is keeping whether or not anyone
    // remembered to write it to disk.
    if let Some((cue, lesson, evidence, confidence)) = crate::harness::library::parse_experience(&answer) {
        let text = format!("cue: {cue}\nlesson: {lesson}\nevidence: {evidence}\nconfidence: {confidence}\n");
        std::fs::write(draft_dir(run_dir).join(format!("{EXPERIENCE_DRAFT}.md")), text).map_err(|error| format!("could not write the experience: {error}"))?;
    }
    if !rows.is_empty() {
        let path = draft_dir(run_dir).join(format!("{}.md", EDITS_DRAFT));
        let mut text = String::from("<edits>\n");
        for row in &rows {
            text.push_str(&format!(
                "component: {}\ncandidates: {}\nchange: {}\nobserved: {}\nverdict: {}\n",
                row.component,
                row.candidates.join(", "),
                row.change,
                row.observed,
                row.verdict.as_str()
            ));
        }
        text.push_str("</edits>\n");
        std::fs::write(&path, text).map_err(|error| format!("could not write {}: {error}", shown(&path)))?;
    }
    for problem in problems {
        eprintln!("tau: {problem}");
    }
    let found =
        std::fs::read_dir(&drafts).map(|read| read.flatten().filter(|entry| entry.path().extension().is_some_and(|ext| ext == "md")).count()).unwrap_or(0);
    if found == 0 && outcome.error.is_none() && !outcome.notes.is_empty() {
        // A session that had things to say and wrote no files is the same finding it would be in a
        // proposal, and gets the same treatment: recorded, not repaired.
        let _ = std::fs::write(drafts.join("NONE.md"), format!("(no entries written; the session said:)\n\n{}\n", outcome.answer));
    }
    Ok(found)
}

/// The slug the step used for this task's adopted tree, if it filed one. Read back out of `step.json`
/// rather than recomputed from the directory name, so the two cannot disagree about where a task's entry is.
fn adoption_slug(run_dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(run_dir.join("step.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    if let Some(slug) = value.get("adopted_into").and_then(|field| field.as_str()) {
        return Some(slug.to_owned());
    }
    // A round inside a series does not adopt — the series does, once, over the state the task ended in —
    // so `adopted_into` is empty and the rows would be orphaned. Deriving the slug from the task's name
    // puts them in the entry the series will file, which is where a reader looks for them.
    value.get("task").and_then(|field| field.as_str()).map(crate::harness::library::slugify)
}

/// Move the drafts into the library, and return what landed.
///
/// A draft that does not parse is reported rather than skipped: an entry with no `when` line can
/// never be retrieved, which is the same failure as a skill nothing will open.
pub fn ingest(library: &Library, run_dir: &Path, provenance: &str) -> Result<(Vec<String>, Vec<String>), String> {
    let drafts = draft_dir(run_dir);
    let mut added = Vec::new();
    let mut problems = Vec::new();

    // The attribution table belongs to the task's entry — the one whose slug the step chose — because the
    // rows are read off *this* step's trajectories. Filing them as a lesson would let them be retrieved for
    // an unrelated task and quoted as a claim.
    if let Some(task_slug) = adoption_slug(run_dir)
        && let Ok(text) = std::fs::read_to_string(drafts.join(format!("{EDITS_DRAFT}.md")))
    {
        let (rows, bad) = crate::harness::library::parse_edits(&text);
        problems.extend(bad);
        // `Ok(None)` is the ordinary case: a step whose candidates changed nothing has no rows to file.
        if let Err(error) = library.record_edits(&task_slug, provenance, &rows) {
            problems.push(error);
        }
    }
    let Ok(read_dir) = std::fs::read_dir(&drafts) else { return Ok((added, problems)) };
    let mut paths: Vec<PathBuf> = read_dir.flatten().map(|entry| entry.path()).filter(|path| path.extension().is_some_and(|ext| ext == "md")).collect();
    paths.sort();
    for path in paths {
        let stem = path.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
        if stem.eq_ignore_ascii_case("NONE") {
            continue;
        }
        if stem == ADOPTION_DRAFT || stem == EDITS_DRAFT || stem == EXPERIENCE_DRAFT {
            // The task's own entry: filed by the step, which has the successor harness in hand and can
            // copy the tree. Filing it here as well would put two entries under two slugs for one task,
            // and the second would have no tree to go with it.
            continue;
        }
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) => {
                problems.push(format!("{}: {error}", shown(&path)));
                continue;
            }
        };
        match Entry::parse(&slugify(&stem), &text) {
            Ok(parsed) => {
                // A draft's counters are zeroed whatever its front matter said. `applied` and
                // `delivered` are moved only by `Library::reinforce`, from a step record — a session
                // that wrote itself a perfect score would otherwise arrive holding one.
                let entry = Entry { evidence: vec![provenance.to_owned()], applied: 0, delivered: 0, note: String::new(), ..parsed };
                library.add(&entry).map_err(|error| format!("{}: {error}", shown(&path)))?;
                added.push(entry.slug);
            }
            Err(error) => problems.push(format!("{}: {error}", shown(&path))),
        }
    }
    Ok((added, problems))
}
