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
    let found =
        std::fs::read_dir(&drafts).map(|read| read.flatten().filter(|entry| entry.path().extension().is_some_and(|ext| ext == "md")).count()).unwrap_or(0);
    if found == 0 && outcome.error.is_none() && !outcome.notes.is_empty() {
        // A session that had things to say and wrote no files is the same finding it would be in a
        // proposal, and gets the same treatment: recorded, not repaired.
        let _ = std::fs::write(drafts.join("NONE.md"), format!("(no entries written; the session said:)\n\n{}\n", outcome.answer));
    }
    Ok(found)
}

/// Move the drafts into the library, and return what landed.
///
/// A draft that does not parse is reported rather than skipped: an entry with no `when` line can
/// never be retrieved, which is the same failure as a skill nothing will open.
pub fn ingest(library: &Library, run_dir: &Path, provenance: &str) -> Result<(Vec<String>, Vec<String>), String> {
    let drafts = draft_dir(run_dir);
    let mut added = Vec::new();
    let mut problems = Vec::new();
    let Ok(read_dir) = std::fs::read_dir(&drafts) else { return Ok((added, problems)) };
    let mut paths: Vec<PathBuf> = read_dir.flatten().map(|entry| entry.path()).filter(|path| path.extension().is_some_and(|ext| ext == "md")).collect();
    paths.sort();
    for path in paths {
        let stem = path.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
        if stem.eq_ignore_ascii_case("NONE") {
            continue;
        }
        if stem == ADOPTION_DRAFT {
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
