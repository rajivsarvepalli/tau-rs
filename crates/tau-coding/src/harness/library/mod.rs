//! A library of improvements that have already worked somewhere.
//!
//! The step in [`super::improve`] improves a harness against one task. This is the other half of the
//! paper: what one task taught is written down where the *next* task's editors can read it, so the
//! harness-improving machinery improves too. An entry is not a rule and not a fact about a workspace
//! — it is a claim that a kind of edit helped with a kind of problem, naming the evidence it came
//! from, and how many times it has been relied on since.
//!
//! ```text
//! library/
//!   INDEX.md                       every active entry, one line each; what a step is shown
//!   entries/<slug>/EXPERIENCE.md   front matter, then what was learned and when to reach for it
//!   entries/<slug>/harness/        the harness that was adopted, in full
//!   retired/                       entries that stopped holding, kept rather than deleted
//! ```
//!
//! **An entry ships the harness itself, not a description of it.** The paper is blunt about this, and for
//! a reason: *"an entry is the full adopted tree of a task plus an EXPERIENCE.md … executable components
//! are retained rather than summarised as prose"* (D.2). A paragraph saying "a checklist of the columns
//! before writing" cannot be copied, diffed, or mounted; the tree can, and reuse of whole components from
//! earlier tasks is where most of the library's measured value comes from (Appendix E.2 counts how many
//! adopted files were copied or adapted from the library, at up to 78%). So the tree is the entry and the
//! prose is its annotation. A lesson with no tree — an invariant, a trap — is still an ordinary file,
//! because there is nothing executable to keep.
//!
//! The counters are the part worth trusting, and the part that cannot be faked: `applied` and
//! `delivered` are written by [`Library::reinforce`] from a step record, never by the session that
//! proposed the entry. An entry's prose is an author's claim; its counters are what happened.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub mod extract;

use crate::harness::components::shown;
use crate::resources::parse_markdown_resource;

/// The directory names, so a brief and this module cannot disagree about where an entry lives.
pub const ENTRIES: &str = "entries";
pub const RETIRED: &str = "retired";
pub const INDEX: &str = "INDEX.md";
/// The prose half of an entry that ships a harness. Named in capitals because the paper names it so,
/// and because it sits beside `SKILL.md` and `AGENT.md` in trees a person reads.
pub const EXPERIENCE: &str = "EXPERIENCE.md";
/// Where an adopted tree lives inside its entry.
pub const HARNESS: &str = "harness";

/// What kind of claim an entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A weakness of how the agent works, which recurs whatever the domain is.
    Invariant,
    /// Something a practitioner of a domain knows, which an agent will not guess.
    Domain,
    /// A trap: an edit that looked right and did not. Negative results are the reason this library
    /// exists as a separate store — a step that repeats a discarded mistake has learned nothing.
    Trap,
    /// A harness that was adopted for a real task, kept whole beside the experience of why. This is the
    /// only kind that ships files rather than only prose, and the only one a later step can copy a
    /// component out of.
    Adoption,
}

impl Kind {
    pub fn all() -> [Kind; 4] {
        [Kind::Invariant, Kind::Domain, Kind::Trap, Kind::Adoption]
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Invariant => "invariant",
            Self::Domain => "domain",
            Self::Trap => "trap",
            Self::Adoption => "adoption",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        match word.trim().to_ascii_lowercase().as_str() {
            "invariant" | "agentic" => Some(Self::Invariant),
            "domain" => Some(Self::Domain),
            "trap" | "rejected" | "negative" => Some(Self::Trap),
            "adoption" | "adopted" | "harness" => Some(Self::Adoption),
            _ => None,
        }
    }
}
impl std::fmt::Display for Kind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One learned improvement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The file's stem, and the name a step cites it by.
    pub slug: String,
    pub kind: Kind,
    /// The component kind this belongs in — `guardrails`, `skill`, `script`, … Free text rather than
    /// an enum because the library outlives the eight components: an entry may name a component that
    /// this build has not invented yet, and should still be readable.
    pub component: String,
    /// The situation to reach for it in. Retrieval matches on this, so it is the line that matters.
    pub when: String,
    /// What was learned, in the entry's own words.
    pub body: String,
    /// Which task each figure came from, as `task@step` lines.
    pub evidence: Vec<String>,
    pub applied: usize,
    pub delivered: usize,
    /// Why an entry was retired; empty while it is active.
    pub note: String,
}

impl Entry {
    /// The entry as a file. The front matter is what `Library::read` parses, so this is the only
    /// place the two formats are written down.
    pub fn render(&self) -> String {
        let mut out = String::from("---\n");
        out.push_str(&format!("slug: {}\n", self.slug));
        out.push_str(&format!("kind: {}\n", self.kind.as_str()));
        out.push_str(&format!("component: {}\n", self.component));
        out.push_str(&format!("when: {}\n", one_line(&self.when)));
        out.push_str(&format!("applied: {}\n", self.applied));
        out.push_str(&format!("delivered: {}\n", self.delivered));
        if !self.note.is_empty() {
            out.push_str(&format!("note: {}\n", one_line(&self.note)));
        }
        out.push_str("---\n\n");
        out.push_str(self.body.trim());
        out.push('\n');
        if !self.evidence.is_empty() {
            out.push_str("\n## Evidence\n\n");
            for line in &self.evidence {
                out.push_str(&format!("- {line}\n"));
            }
        }
        out
    }

    pub fn parse(slug: &str, text: &str) -> Result<Self, String> {
        let (fields, body) = parse_markdown_resource(text);
        let kind = Kind::parse(fields.get("kind").map(String::as_str).unwrap_or(""))
            .ok_or_else(|| format!("`kind` is not invariant, domain or trap: {:?}", fields.get("kind")))?;
        let when = fields.get("when").cloned().unwrap_or_default();
        if when.is_empty() {
            return Err("an entry with no `when` can never be retrieved, because retrieval matches on it".to_owned());
        }
        let (body, evidence) = split_evidence(body.trim());
        Ok(Self {
            slug: fields.get("slug").cloned().unwrap_or_else(|| slug.to_owned()),
            kind,
            component: fields.get("component").cloned().unwrap_or_else(|| "unknown".to_owned()),
            when,
            body,
            evidence,
            applied: fields.get("applied").and_then(|value| value.parse().ok()).unwrap_or(0),
            delivered: fields.get("delivered").and_then(|value| value.parse().ok()).unwrap_or(0),
            note: fields.get("note").cloned().unwrap_or_default(),
        })
    }

    /// Whether the entry has held often enough to be worth a reader's context. An entry tried twice
    /// and delivered once is a hint; one tried nine times and delivered eight is a reason.
    pub fn holds(&self) -> bool {
        self.applied > 0 && self.delivered * 2 >= self.applied
    }

    /// The line the index, and the editor brief, are made of.
    pub fn summary(&self) -> String {
        format!("{} [{}] ({}/{} held): {}", self.slug, self.kind.as_str(), self.delivered, self.applied, one_line(&self.when))
    }
}

/// The learned improvements, on disk.
#[derive(Debug, Clone)]
pub struct Library {
    root: PathBuf,
}

impl Library {
    pub fn open(root: &Path) -> Self {
        Self { root: root.to_path_buf() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The library Tau consults when none was named: `<tau home>/harness-library`.
    pub fn default_for(paths: &crate::paths::TauPaths) -> PathBuf {
        paths.home.join("harness-library")
    }

    /// Create the directories. Idempotent: an existing library is left exactly as it is.
    pub fn create(root: &Path) -> Result<Self, String> {
        let library = Self::open(root);
        for directory in [library.entries(), library.retired()] {
            std::fs::create_dir_all(&directory).map_err(|error| format!("could not create {}: {error}", shown(&directory)))?;
        }
        if !library.index_path().is_file() {
            library.write_index()?;
        }
        Ok(library)
    }

    pub fn entries(&self) -> PathBuf {
        self.root.join(ENTRIES)
    }

    pub fn retired(&self) -> PathBuf {
        self.root.join(RETIRED)
    }

    pub fn index_path(&self) -> PathBuf {
        self.root.join(INDEX)
    }

    /// The directory an entry owns, which is what holds its harness tree.
    pub fn entry_dir(&self, slug: &str) -> PathBuf {
        self.entries().join(slug)
    }

    /// The prose half of an entry in its directory form.
    pub fn entry_file(&self, slug: &str) -> PathBuf {
        self.entry_dir(slug).join(EXPERIENCE)
    }

    /// The flat form, which is what every library written before entries shipped trees looks like. It is
    /// still read; new writes go to the directory form.
    pub fn entry_legacy(&self, slug: &str) -> PathBuf {
        self.entries().join(format!("{slug}.md"))
    }

    /// Where an entry's executable harness lives, whether or not it has one.
    pub fn tree_dir(&self, slug: &str) -> PathBuf {
        self.entry_dir(slug).join(HARNESS)
    }

    /// Whether this entry ships files a step could copy.
    pub fn ships_a_tree(&self, slug: &str) -> bool {
        crate::harness::components::Harness::open(self.tree_dir(slug)).map(|harness| !harness.components().is_empty()).unwrap_or(false)
    }

    /// Every entry in `entries/`, by slug. A file that does not parse is returned as an error string
    /// alongside the ones that did: a library with a broken entry in it is a library whose next
    /// reader has to be told, not one that quietly gets shorter.
    ///
    /// Two shapes are read. A directory holding `EXPERIENCE.md` is the current form and may carry a
    /// `harness/` beside it; a bare `<slug>.md` is what a library written before entries shipped trees
    /// contains. If both exist for one slug the directory wins — `add` migrates, so a leftover flat file
    /// is a stale copy, and listing it too would show one lesson twice with two sets of counters.
    pub fn list(&self) -> (Vec<Entry>, Vec<String>) {
        let mut by_slug: BTreeMap<String, Entry> = BTreeMap::new();
        let mut broken = Vec::new();
        let Ok(read_dir) = std::fs::read_dir(self.entries()) else { return (Vec::new(), broken) };
        let mut paths: Vec<PathBuf> = read_dir.flatten().map(|entry| entry.path()).collect();
        paths.sort();
        // Directories first, so the precedence above is the map's insertion order rather than a rule
        // someone has to remember when they edit this loop.
        paths.sort_by_key(|path| if path.is_dir() { 0 } else { 1 });
        for path in paths {
            let (slug, file) = if path.is_dir() {
                match path.file_name() {
                    Some(name) => (name.to_string_lossy().into_owned(), path.join(EXPERIENCE)),
                    None => continue,
                }
            } else if path.extension().is_some_and(|ext| ext == "md") {
                match path.file_stem() {
                    Some(stem) => (stem.to_string_lossy().into_owned(), path.clone()),
                    None => continue,
                }
            } else {
                continue;
            };
            if slug == EXPERIENCE || by_slug.contains_key(&slug) {
                continue;
            }
            match std::fs::read_to_string(&file) {
                Ok(text) => match Entry::parse(&slug, &text) {
                    Ok(entry) => {
                        by_slug.insert(slug, entry);
                    }
                    Err(error) => broken.push(format!("{}: {error}", shown(&file))),
                },
                // A directory with no EXPERIENCE.md in it is not a broken library, it is an empty entry:
                // a tree filed by hand, or an extraction interrupted between its two writes.
                Err(_) if path.is_dir() => {
                    if self.tree_dir(&slug).is_dir() {
                        let entry = Entry {
                            slug: slug.clone(),
                            kind: Kind::Adoption,
                            component: "harness".into(),
                            when: String::new(),
                            body: "(this entry shipped a harness and no experience)".into(),
                            evidence: Vec::new(),
                            applied: 0,
                            delivered: 0,
                            note: String::new(),
                        };
                        by_slug.insert(slug, entry);
                    } else {
                        broken.push(format!("{}: an entry directory with no {EXPERIENCE}", shown(&path)));
                    }
                }
                Err(error) => broken.push(format!("{}: {error}", shown(&file))),
            }
        }
        (by_slug.into_values().collect(), broken)
    }

    pub fn get(&self, slug: &str) -> Option<Entry> {
        for path in [self.entry_file(slug), self.entry_legacy(slug)] {
            if let Ok(text) = std::fs::read_to_string(&path)
                && let Ok(entry) = Entry::parse(slug, &text)
            {
                return Some(entry);
            }
        }
        None
    }

    /// Write an entry, merging counters when its slug is already there. Two tasks learning the same
    /// lesson should end up with one entry that has been used twice, not two entries that each have
    /// been used once — the count is the whole point of the file.
    pub fn add(&self, entry: &Entry) -> Result<PathBuf, String> {
        std::fs::create_dir_all(self.entries()).map_err(|error| format!("could not create {}: {error}", shown(&self.entries())))?;
        let merged = match self.get(&entry.slug) {
            Some(existing) => {
                let mut evidence = existing.evidence.clone();
                for line in &entry.evidence {
                    if !evidence.contains(line) {
                        evidence.push(line.clone());
                    }
                }
                Entry {
                    kind: existing.kind,
                    component: if entry.component == "unknown" { existing.component.clone() } else { entry.component.clone() },
                    when: if existing.when.is_empty() { entry.when.clone() } else { existing.when.clone() },
                    body: if entry.body.trim() == existing.body.trim() {
                        existing.body.clone()
                    } else {
                        format!("{}\n\n{}", existing.body.trim(), entry.body.trim())
                    },
                    evidence,
                    applied: existing.applied,
                    delivered: existing.delivered,
                    note: existing.note.clone(),
                    slug: entry.slug.clone(),
                }
            }
            None => entry.clone(),
        };
        self.write_entry(&merged)?;
        self.write_index()?;
        Ok(self.entry_file(&merged.slug))
    }

    /// Move an entry to `retired/`, which is where a lesson that stopped holding goes to be read by
    /// the next person who wonders why this is not in the index.
    ///
    /// Returns the entry's directory in `retired/` — an entry is a directory now, prose and tree
    /// together, and returning one half of it would make the caller guess at the other.
    pub fn retire(&self, slug: &str, reason: &str) -> Result<PathBuf, String> {
        let entry = self.get(slug).ok_or_else(|| format!("there is no entry `{slug}` in {}", shown(&self.entries())))?;
        std::fs::create_dir_all(self.retired()).map_err(|error| format!("could not create {}: {error}", shown(&self.retired())))?;
        let retired = Entry { note: reason.to_owned(), ..entry };
        // The tree goes with it. An entry that stopped holding is exactly the thing a later reader wants
        // to see whole, to work out whether it stopped holding because of the harness or the task.
        let path = self.retired().join(slug);
        std::fs::create_dir_all(&path).map_err(|error| format!("could not create {}: {error}", shown(&path)))?;
        let experience = path.join(EXPERIENCE);
        std::fs::write(&experience, retired.render()).map_err(|error| format!("could not write {}: {error}", shown(&experience)))?;
        let source_tree = self.tree_dir(slug);
        if source_tree.is_dir() {
            let kept = crate::harness::components::Harness::open(source_tree.clone()).and_then(|harness| harness.copy_to(&path.join(HARNESS)));
            if kept.is_err() {
                // The entry is already filed in `retired/`; losing the tree is worth reporting and not
                // worth failing the retirement over.
                eprintln!("tau: retired {slug} without its harness tree, which could not be copied");
            }
        }
        if self.entry_dir(slug).is_dir() {
            std::fs::remove_dir_all(self.entry_dir(slug)).map_err(|error| format!("could not remove the active copy: {error}"))?;
        } else {
            let _ = std::fs::remove_file(self.entry_legacy(slug));
        }
        self.write_index()?;
        Ok(path)
    }

    /// The index as it reads right now, generated from the entries so it cannot drift from them —
    /// which is why [`Self::write_index`] is called on every change instead of trusted to remember.
    pub fn index_text(&self) -> String {
        let (entries, broken) = self.list();
        let mut out =
            String::from("# Improvement library\n\nOne line per entry, most reliable first. An entry is a claim; the counters are what happened.\n\n");
        if entries.is_empty() {
            out.push_str("(nothing learned yet)\n");
        }
        for line in index_lines(
            &entries
                .iter()
                .map(|entry| {
                    // Naming the path is the point: an index that says "an adopted harness is here" without
                    // saying where is a claim a session cannot act on.
                    let ships = self.ships_a_tree(&entry.slug);
                    (entry.clone(), ships)
                })
                .collect::<Vec<(Entry, bool)>>(),
        ) {
            out.push_str(&format!("- {line}\n"));
        }
        if !broken.is_empty() {
            out.push_str("\n## Unreadable\n\n");
            for problem in &broken {
                out.push_str(&format!("- {problem}\n"));
            }
        }
        out
    }

    /// Materialise [`Self::index_text`]. Creating the directory is part of it: a library that does
    /// not exist yet is a library about to be written to, not an error to be reported.
    pub fn write_index(&self) -> Result<(), String> {
        if !self.root.is_dir() {
            std::fs::create_dir_all(&self.root).map_err(|error| format!("could not create {}: {error}", shown(&self.root)))?;
        }
        std::fs::write(self.index_path(), self.index_text()).map_err(|error| format!("could not write the index: {error}"))
    }

    /// Write one entry's prose in the directory form, and migrate away a legacy flat file for the same
    /// slug. Every write of entry prose goes through here: two files for one slug means two counters, and
    /// `reinforce` writing the flat one while `list` reads the directory one is how a library looks
    /// healthy and counts nothing.
    fn write_entry(&self, entry: &Entry) -> Result<(), String> {
        let directory = self.entry_dir(&entry.slug);
        std::fs::create_dir_all(&directory).map_err(|error| format!("could not create {}: {error}", shown(&directory)))?;
        let path = self.entry_file(&entry.slug);
        std::fs::write(&path, entry.render()).map_err(|error| format!("could not write {}: {error}", shown(&path)))?;
        let legacy = self.entry_legacy(&entry.slug);
        if legacy.is_file() {
            let _ = std::fs::remove_file(&legacy);
        }
        Ok(())
    }

    /// Copy an adopted harness into an entry, replacing whatever it held before. The tree is the
    /// artifact the paper keeps, so this is the write that matters: everything else in the entry is a
    /// claim about it.
    ///
    /// Returns the number of component files kept. A directory that is not a harness — no components at
    /// all — is refused rather than filed, because an entry that advertises a tree and ships an empty
    /// one teaches a later step to distrust the index.
    pub fn attach_tree(&self, slug: &str, source: &Path) -> Result<usize, String> {
        let harness = crate::harness::components::Harness::open(source).map_err(|error| format!("{slug}: {error}"))?;
        let files = harness.components().len();
        if files == 0 {
            return Err(format!("{} has no components, so there is nothing to keep", shown(source)));
        }
        std::fs::create_dir_all(self.entry_dir(slug)).map_err(|error| format!("could not create {}: {error}", shown(&self.entry_dir(slug))))?;
        let destination = self.tree_dir(slug);
        if destination.exists() {
            // Re-running a step over the same task replaces its adoption; keeping both would leave a
            // reader unable to say which tree the counters describe.
            std::fs::remove_dir_all(&destination).map_err(|error| format!("could not replace {}: {error}", shown(&destination)))?;
        }
        harness.copy_to(&destination).map_err(|error| format!("{slug}: {error}"))?;
        Ok(files)
    }

    /// File the harness a task ended with, beside what the task's editors learned from it.
    ///
    /// Called by the step, not by a session. The tree exists whether or not a model wrote a sentence
    /// about it, and the library's value in the paper's ablation comes from keeping it, so nothing about
    /// this call depends on a model having cooperated.
    /// The `when` line prefers the experience's own `cue:` — the reflector writes it as the *shape* of the
    /// situation, deliberately not this task's facts ("Not this task's facts — the pattern", Prompt 6) —
    /// because retrieval matches on it. Falling back to the task's request is worse at matching and says
    /// so in the entry: a tree filed against one task's wording will fire on that task and little else.
    pub fn adopt(&self, slug: &str, source: &Path, experience: &str, when: &str) -> Result<String, String> {
        let files = self.attach_tree(slug, source)?;
        let body = if experience.trim().is_empty() {
            format!("The harness this task ended with, kept whole: {files} component files under `{HARNESS}/`. No experience was written for it.")
        } else {
            experience.trim().to_owned()
        };
        let entry = Entry {
            slug: slug.to_owned(),
            kind: Kind::Adoption,
            component: "harness".to_owned(),
            when: cue(experience).or_else(|| cue(when)).unwrap_or_else(|| "a task of this shape".to_owned()),
            body,
            evidence: Vec::new(),
            applied: 0,
            delivered: 0,
            note: String::new(),
        };
        // `add` merges counters with any entry already filed under this slug, so re-adopting the same
        // task keeps what earlier steps had accumulated.
        self.add(&entry)?;
        // `add` writes the prose; the tree has to be attached after it, because `add` may have migrated
        // a flat file for this slug and the directory must exist first.
        self.attach_tree(slug, source)?;
        Ok(slug.to_owned())
    }

    /// File the attribution table for a task's entry, beside the tree it describes.
    ///
    /// The rows are kept even when every one of them is `confounded`, which is most of them after a single
    /// step: a record that says "three components moved together and nothing isolated them" is the honest
    /// state of the evidence, and it is what stops a later reflector from inventing a cleaner story.
    pub fn record_edits(&self, slug: &str, provenance: &str, rows: &[EditRow]) -> Result<Option<PathBuf>, String> {
        if rows.is_empty() {
            return Ok(None);
        }
        std::fs::create_dir_all(self.entry_dir(slug)).map_err(|error| format!("could not create {}: {error}", shown(&self.entry_dir(slug))))?;
        let path = self.entry_dir(slug).join(EDITS);
        let mut out = format!(
            "# Edits: {slug}\n\nAttribution from {provenance}. One row per component any candidate changed, read off the trajectories — not off the verdict.\n\n"
        );
        let mut tally: BTreeMap<&'static str, usize> = BTreeMap::new();
        for row in rows {
            out.push_str(&format!("- {}\n", row.format()));
            *tally.entry(row.verdict.as_str()).or_default() += 1;
        }
        // In the verdicts' own order, not alphabetically: "1 confounded, 1 helped" puts the weakest claim
        // first and reads like a summary of what was established.
        let counts = [Verdict::Helped, Verdict::Hurt, Verdict::NoObservedEffect, Verdict::Confounded]
            .iter()
            .filter_map(|verdict| tally.get(verdict.as_str()).map(|count| format!("{count} {}", verdict.as_str())))
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!("\n{} rows: {counts}.\n", rows.len()));
        std::fs::write(&path, out).map_err(|error| format!("could not write {}: {error}", shown(&path)))?;
        Ok(Some(path))
    }

    /// The attribution table for an entry, when one was filed.
    pub fn edits(&self, slug: &str) -> Option<String> {
        std::fs::read_to_string(self.entry_dir(slug).join(EDITS)).ok()
    }

    /// Copy the trees of the entries a step is being shown into that step's directory, so an editor can
    /// read a whole component and copy it, rather than being told in prose that one exists.
    ///
    /// The paper is explicit that sessions receive their evidence as files in a working directory and not
    /// inlined into a prompt, and the reuse it measures is reuse of files. Returns the slugs staged.
    pub fn stage_trees(&self, entries: &[Entry], into: &Path) -> Result<Vec<String>, String> {
        let mut staged = Vec::new();
        for entry in entries {
            let source = self.tree_dir(&entry.slug);
            if !source.is_dir() {
                continue;
            }
            let destination = into.join(&entry.slug).join(HARNESS);
            let harness = match crate::harness::components::Harness::open(source) {
                Ok(harness) => harness,
                Err(_) => continue, // A tree that will not open is the library's problem, reported by `list`.
            };
            if destination.exists() {
                std::fs::remove_dir_all(&destination).map_err(|error| format!("could not replace {}: {error}", shown(&destination)))?;
            }
            if let Err(error) = harness.copy_to(&destination) {
                // A library whose trees cannot be copied still has its prose to offer, and a step should
                // not die over a directory it could not read.
                eprintln!("tau: could not stage the library entry {}: {error}", entry.slug);
                continue;
            }
            staged.push(entry.slug.clone());
        }
        Ok(staged)
    }

    /// What a step is shown: the entries whose `when` line speaks to this task, ranked above the
    /// most-tried ones. A library that says nothing to a step is a library that is not consulted, so
    /// an empty match list is not treated as a reason to show the step nothing — the entries that
    /// have held most often are shown instead, and are honest about how often that has been.
    pub fn consult(&self, words: &[String], limit: usize) -> Vec<Entry> {
        let (entries, _) = self.list();
        let mut scored: Vec<(usize, usize, usize, Entry)> = entries
            .into_iter()
            .map(|entry| {
                // Whole words only. Matching on the body, or on substrings, would surface an entry
                // whose lesson merely contains a word this task happens to use — "write" inside
                // "written", "file" in a sentence about re-checking one.
                let when = entry.when.to_ascii_lowercase();
                let terms: Vec<&str> = when.split(|c: char| !c.is_alphanumeric()).filter(|term| !term.is_empty()).collect();
                let hits = words.iter().filter(|word| terms.iter().any(|term| term == word)).count();
                let trust = if entry.holds() { 1 } else { 0 };
                (hits, trust, entry.delivered.saturating_sub(entry.applied.saturating_sub(entry.delivered)), entry)
            })
            .collect();
        scored.sort_by(|left, right| {
            right.0.cmp(&left.0).then_with(|| right.1.cmp(&left.1)).then_with(|| right.2.cmp(&left.2)).then_with(|| left.3.slug.cmp(&right.3.slug))
        });
        scored.into_iter().take(limit.max(1)).map(|(_, _, _, entry)| entry).collect()
    }

    /// The digest a step reads. Empty when there is nothing to say, which is the honest state of a
    /// new library and should look like it in the run directory.
    pub fn digest(&self, words: &[String], limit: usize) -> String {
        let entries = self.consult(words, limit);
        self.digest_for(&entries, None)
    }

    /// The digest for entries already chosen, saying where their harnesses were staged. [`Self::digest`]
    /// cannot know that — the files are placed by the step, into its own directory — and an editor told
    /// "an earlier task adopted a harness" with no path to it would have to guess, so the paths are said
    /// at the one place the editor reads.
    pub fn digest_for(&self, entries: &[Entry], staged_at: Option<&Path>) -> String {
        if entries.is_empty() {
            return "The library is empty, or nothing in it speaks to this task. Everything the step \
                    learns here is the first of its kind.\n"
                .to_owned();
        }
        let mut out = String::from(
            "Entries from previous tasks that speak to this one. Each is a claim, \
                                    with how often it was applied and how often it held:\n\n",
        );
        for entry in entries {
            // The counters travel with the claim. An entry that has never been relied on should read
            // like one, and an entry that has held nine times out of nine should not have to argue.
            let record = match entry.applied {
                0 => "not yet tried".to_owned(),
                applied => format!("{}/{} held", entry.delivered, applied),
            };
            out.push_str(&format!(
                "### `{}` — {} ({record})\n\n*Reach for it when:* {}\n\n{}\n",
                entry.slug,
                entry.kind.as_str(),
                entry.when,
                entry.body.trim()
            ));
            // A tree is not prose: it can be read file by file and copied whole, and reusing a component
            // that already survived a task is cheaper than proposing one from scratch.
            if self.ships_a_tree(&entry.slug) {
                let where_ = match staged_at {
                    Some(root) => format!("{}/{}", shown(&root.join(&entry.slug)), HARNESS),
                    None => shown(&self.tree_dir(&entry.slug)),
                };
                out.push_str(&format!("\n*Its harness is at* `{where_}` — read it, and copy a component from it if it fits.\n"));
            }
            out.push('\n');
        }
        out
    }

    /// The slugs that are not in the library, which the caller reports rather than dying on: a step
    /// that ran and cited a name it invented has still run, and the invention is a fact about the
    /// step rather than a reason to lose it.
    pub fn unknown(&self, cited: &[String]) -> Vec<String> {
        cited.iter().filter(|slug| self.get(slug).is_none()).cloned().collect()
    }

    /// What a step did to the library: an entry that was cited and whose successor delivered counts
    /// as held. A cited entry whose successor produced nothing is left untouched rather than
    /// punished — one bad task is not a refutation, which is the same standard the step applies to a
    /// proposal.
    pub fn reinforce(&self, cited: &[String], delivered: bool) -> Result<Vec<String>, String> {
        if cited.is_empty() {
            return Ok(Vec::new());
        }
        let mut updated = Vec::new();
        for slug in cited {
            let Some(entry) = self.get(slug) else { continue };
            let bumped = Entry { applied: entry.applied + 1, delivered: if delivered { entry.delivered + 1 } else { entry.delivered }, ..entry.clone() };
            // Written whole rather than through `add`, which merges prose and keeps the counters it found
            // — and this *is* the counter update, computed from what was just read.
            self.write_entry(&bumped).map_err(|error| format!("could not update {slug}: {error}"))?;
            updated.push(format!("{slug}: {} applied, {} delivered", bumped.applied, bumped.delivered));
        }
        self.write_index()?;
        Ok(updated)
    }
}

/// The slugs a set of notes cites as `applied -> <slug>`.
///
/// The citation is the model's own claim about where its idea came from, and it is the only hook the
/// library has for "this entry was used". It is checked against the library before it counts —
/// [`Library::reinforce`] errors on a slug that is not there — so a cited name has to be a real entry.
pub fn cited_in(notes: &[String]) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    for note in notes {
        for rest in note.split("applied ->").skip(1) {
            let slug: String = rest.trim().chars().take_while(|c| c.is_alphanumeric() || *c == '-' || *c == '_').collect();
            if !slug.is_empty() && !seen.contains(&slug) {
                seen.push(slug);
            }
        }
    }
    seen
}

/// What one edit in a step did, as the reflector judged it from the trajectories.
///
/// Prompt 6 makes this a first-class artifact, beside the experience entry and for a reason: the adopted
/// candidate is *not* the only evidence. Selection compared deliverables with the harnesses hidden, so the
/// choice says which artifact read best, not which edit worked. An edit inside a rejected candidate may be
/// the one that changed behaviour for the better, and an edit inside the winner may have contributed
/// nothing. Writing the rows down is what keeps a later task from re-deriving — and mis-deriving — that.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// The trajectory shows the mechanism working.
    Helped,
    /// The trajectory shows the mechanism costing something.
    Hurt,
    /// Nothing in the runs distinguishes the two harnesses on this point.
    NoObservedEffect,
    /// The honest default, and the one the paper says to prefer: several components moved at once and no
    /// execution isolates this one, or a single rollout is all that stands behind the difference.
    Confounded,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Helped => "helped",
            Self::Hurt => "hurt",
            Self::NoObservedEffect => "no observed effect",
            Self::Confounded => "confounded",
        }
    }

    /// Tolerant of how a session actually writes it, strict about what it can mean. An unrecognised verdict
    /// becomes `confounded` rather than a guess at optimism: the failure this guards is a row that reads as
    /// established when nothing isolated it.
    pub fn parse(word: &str) -> Self {
        let normalised: String = word
            .trim()
            .to_ascii_lowercase()
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { ' ' })
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        match normalised.as_str() {
            "helped" | "help" | "improved" => Self::Helped,
            "hurt" | "harmed" | "regressed" | "worse" => Self::Hurt,
            "no observed effect" | "no effect" | "neutral" | "unchanged" => Self::NoObservedEffect,
            _ => Self::Confounded,
        }
    }
}

impl std::fmt::Display for Verdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One row of the attribution table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditRow {
    /// The component as it appears in the harness tree, e.g. `guardrails.md`.
    pub component: String,
    /// Which candidate labels carried this edit. More than one means the same component moved in two
    /// proposals, which is itself worth reading.
    pub candidates: Vec<String>,
    /// What the edit actually changed.
    pub change: String,
    /// The execution difference, and where in a trajectory it was seen.
    pub observed: String,
    pub verdict: Verdict,
}

impl EditRow {
    /// One markdown line, for `EDITS.md` and for a CLI listing.
    pub fn format(&self) -> String {
        let candidates = if self.candidates.is_empty() { "—".to_owned() } else { self.candidates.join(", ") };
        format!("**{}** ({}) — {}. Observed: {}. **{}**", self.component, candidates, self.change.trim_end(), self.observed.trim_end(), self.verdict.as_str())
    }
}

/// The `EDITS.md` file for a task entry: the attribution table, not the lesson.
pub const EDITS: &str = "EDITS.md";

/// Read the `<edits>` blocks out of a reflector's answer. Rows missing their component are dropped and
/// reported; a table with a blank first column is worse than a shorter table, because the component is how
/// the row gets acted on later.
pub fn parse_edits(text: &str) -> (Vec<EditRow>, Vec<String>) {
    let mut rows = Vec::new();
    let mut problems = Vec::new();
    for block in blocks(text, "<edits>", "</edits>") {
        let mut current: Option<EditRow> = None;
        for line in block.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Some((key, value)) = line.split_once(':') else {
                problems.push(format!("edits: not a field line: {line}"));
                continue;
            };
            let value = value.trim();
            match key.trim().to_ascii_lowercase().as_str() {
                "component" => {
                    if let Some(row) = current.take() {
                        rows.push(row);
                    }
                    if value.is_empty() {
                        problems.push("edits: a row with no component".to_owned());
                    } else {
                        current = Some(EditRow {
                            component: value.to_owned(),
                            candidates: Vec::new(),
                            change: String::new(),
                            observed: String::new(),
                            verdict: Verdict::Confounded,
                        });
                    }
                }
                _ => {
                    let Some(row) = current.as_mut() else {
                        problems.push(format!("edits: `{key}` before any component: {line}"));
                        continue;
                    };
                    match key.trim().to_ascii_lowercase().as_str() {
                        "candidates" | "candidate" => {
                            row.candidates = value.split([',', ' ']).map(str::trim).filter(|word| !word.is_empty()).map(str::to_owned).collect()
                        }
                        "change" => row.change = value.to_owned(),
                        "observed" => row.observed = value.to_owned(),
                        "verdict" => row.verdict = Verdict::parse(value),
                        other => problems.push(format!("edits: unknown field `{other}`")),
                    }
                }
            }
        }
        if let Some(row) = current.take() {
            rows.push(row);
        }
    }
    (rows, problems)
}

/// The one durable lesson: `cue` / `lesson` / `evidence` / `confidence`. `None` when the block is absent or
/// says `NO_ENTRY`, which the prompt offers as the honest answer and the library records as no entry rather
/// than as an empty one.
pub fn parse_experience(text: &str) -> Option<(String, String, String, String)> {
    let block = blocks(text, "<experience>", "</experience>").into_iter().next()?;
    let mut fields = [("cue", String::new()), ("lesson", String::new()), ("evidence", String::new()), ("confidence", String::new())];
    for line in block.lines() {
        let Some((key, value)) = line.split_once(':') else { continue };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        if key == "cue" && (value.eq_ignore_ascii_case("NO_ENTRY") || value.eq_ignore_ascii_case("none")) {
            return None;
        }
        for (name, slot) in fields.iter_mut() {
            if *name == key {
                slot.push_str(value);
            }
        }
    }
    let cue = fields[0].1.clone();
    let lesson = fields[1].1.clone();
    let evidence = fields[2].1.clone();
    let confidence = fields[3].1.clone();
    if cue.is_empty() && lesson.is_empty() {
        return None;
    }
    Some((cue, lesson, evidence, confidence))
}

/// Every occurrence of `open` … `close`, in order.
fn blocks(text: &str, open: &str, close: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(open) {
        let after = &rest[start + open.len()..];
        let Some(end) = after.find(close) else { break };
        out.push(after[..end].to_owned());
        rest = &after[end + close.len()..];
    }
    out
}

/// The `cue:` of a block of experience, as a `when` line. Written so a reflector can supply the field
/// on either side of a colon, in prose or in front matter, and a step still gets a generalisable key.
fn cue(text: &str) -> Option<String> {
    const KEYS: [&str; 3] = ["cue", "reach for it when", "when"];
    for line in text.lines() {
        let line = line.trim().trim_start_matches('#').trim();
        // Split on the colon of the *original* line and compare the key case-folded. Slicing by the
        // byte length of a lowercased prefix would go wrong on the few characters whose lowercase is
        // not the same length, and a cue is exactly the kind of line that arrives with odd casing.
        let Some((key, value)) = line.split_once(':') else { continue };
        if !KEYS.iter().any(|wanted| key.trim().eq_ignore_ascii_case(wanted)) {
            continue;
        }
        let value = value.trim().trim_matches(|c: char| c == '`' || c == '"').trim();
        if !value.is_empty() {
            return Some(one_line(value));
        }
    }
    None
}

/// The index lines, best first: held-and-used entries, then the rest, each group alphabetical.
fn index_lines(entries: &[(Entry, bool)]) -> Vec<String> {
    let mut by: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
    let mut sorted: Vec<&(Entry, bool)> = entries.iter().collect();
    sorted.sort_by(|left, right| right.0.delivered.cmp(&left.0.delivered).then_with(|| left.0.slug.cmp(&right.0.slug)));
    for (entry, ships) in sorted {
        let line = match ships {
            true => format!("{} — ships `{HARNESS}/`", entry.summary()),
            false => entry.summary(),
        };
        by.entry(entry.kind.as_str()).or_default().push(line);
    }
    let mut out = Vec::new();
    for kind in Kind::all() {
        if let Some(lines) = by.get(kind.as_str()) {
            out.push(format!("**{}**", kind.as_str()));
            out.extend(lines.iter().cloned());
        }
    }
    out
}

/// The words an entry is matched on. Deliberately crude: this is a reminder to a model, not a search
/// engine, and a query built from the task's own content words is enough to pull the relevant few.
pub fn query_words(text: &str) -> Vec<String> {
    let mut words: Vec<String> = text.to_ascii_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|word| word.len() > 3).map(str::to_owned).collect();
    words.sort();
    words.dedup();
    words
}

fn one_line(text: &str) -> String {
    text.lines().collect::<Vec<_>>().join(" ").trim().to_owned()
}

/// The body and the `## Evidence` list, which is stored separately from the prose so a digest can
/// quote the lesson without carrying its provenance.
fn split_evidence(body: &str) -> (String, Vec<String>) {
    match body.split_once("## Evidence") {
        Some((prose, tail)) => {
            let evidence = tail.lines().map(str::trim).filter(|line| line.starts_with("- ")).map(|line| line[2..].trim().to_owned()).collect();
            (prose.trim().to_owned(), evidence)
        }
        None => (body.to_owned(), Vec::new()),
    }
}

/// A file name from a sentence.
pub fn slugify(text: &str) -> String {
    let mut out = String::new();
    for ch in text.to_ascii_lowercase().chars() {
        if ch.is_alphanumeric() {
            out.push(ch);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let out = out.trim_matches('-').to_owned();
    if out.is_empty() { "entry".to_owned() } else { out }
}

#[cfg(test)]
mod tests;
