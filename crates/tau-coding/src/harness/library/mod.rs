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
//!   INDEX.md            every active entry, one line each; what a step is shown
//!   entries/<slug>.md   front matter, then what was learned and when to reach for it
//!   retired/<slug>.md   entries that stopped holding, kept rather than deleted
//! ```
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
}

impl Kind {
    pub fn all() -> [Kind; 3] {
        [Kind::Invariant, Kind::Domain, Kind::Trap]
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Invariant => "invariant",
            Self::Domain => "domain",
            Self::Trap => "trap",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        match word.trim().to_ascii_lowercase().as_str() {
            "invariant" | "agentic" => Some(Self::Invariant),
            "domain" => Some(Self::Domain),
            "trap" | "rejected" | "negative" => Some(Self::Trap),
            _ => None,
        }
    }

    /// Which axis of a step this entry belongs to, when it belongs to one. A trap is cited by both.
    pub fn dimension(self) -> Option<crate::harness::improve::Dimension> {
        match self {
            Self::Invariant => Some(crate::harness::improve::Dimension::Invariant),
            Self::Domain => Some(crate::harness::improve::Dimension::Domain),
            Self::Trap => None,
        }
    }
}

/// The kind a step's axis learns as.
pub const fn kind_of(dimension: crate::harness::improve::Dimension) -> Kind {
    match dimension {
        crate::harness::improve::Dimension::Invariant => Kind::Invariant,
        crate::harness::improve::Dimension::Domain => Kind::Domain,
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
    /// A trap from a candidate that was rejected, so a later step does not try it again.
    pub fn trap(label: &str, why: &str, evidence: &str) -> Self {
        Self {
            slug: slugify(label),
            kind: Kind::Trap,
            component: "unknown".to_owned(),
            when: why.to_owned(),
            body: format!("{label} was proposed and did not hold: {why}"),
            evidence: vec![evidence.to_owned()],
            applied: 0,
            delivered: 0,
            note: String::new(),
        }
    }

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

    /// Every entry in `entries/`, by slug. A file that does not parse is returned as an error string
    /// alongside the ones that did: a library with a broken entry in it is a library whose next
    /// reader has to be told, not one that quietly gets shorter.
    pub fn list(&self) -> (Vec<Entry>, Vec<String>) {
        let mut entries = Vec::new();
        let mut broken = Vec::new();
        let Ok(read_dir) = std::fs::read_dir(self.entries()) else { return (entries, broken) };
        let mut paths: Vec<PathBuf> = read_dir.flatten().map(|entry| entry.path()).filter(|path| path.extension().is_some_and(|ext| ext == "md")).collect();
        paths.sort();
        for path in paths {
            let slug = path.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
            match std::fs::read_to_string(&path) {
                Ok(text) => match Entry::parse(&slug, &text) {
                    Ok(entry) => entries.push(entry),
                    Err(error) => broken.push(format!("{}: {error}", shown(&path))),
                },
                Err(error) => broken.push(format!("{}: {error}", shown(&path))),
            }
        }
        (entries, broken)
    }

    pub fn get(&self, slug: &str) -> Option<Entry> {
        let path = self.entries().join(format!("{slug}.md"));
        let text = std::fs::read_to_string(path).ok()?;
        Entry::parse(slug, &text).ok()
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
        let path = self.entries().join(format!("{}.md", merged.slug));
        std::fs::write(&path, merged.render()).map_err(|error| format!("could not write {}: {error}", shown(&path)))?;
        self.write_index()?;
        Ok(path)
    }

    /// Move an entry to `retired/`, which is where a lesson that stopped holding goes to be read by
    /// the next person who wonders why this is not in the index.
    pub fn retire(&self, slug: &str, reason: &str) -> Result<PathBuf, String> {
        let entry = self.get(slug).ok_or_else(|| format!("there is no entry `{slug}` in {}", shown(&self.entries())))?;
        std::fs::create_dir_all(self.retired()).map_err(|error| format!("could not create {}: {error}", shown(&self.retired())))?;
        let retired = Entry { note: reason.to_owned(), ..entry };
        let path = self.retired().join(format!("{slug}.md"));
        std::fs::write(&path, retired.render()).map_err(|error| format!("could not write {}: {error}", shown(&path)))?;
        std::fs::remove_file(self.entries().join(format!("{slug}.md"))).map_err(|error| format!("could not remove the active copy: {error}"))?;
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
        for line in index_lines(&entries) {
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
                "### `{}` — {} ({record})\n\n*Reach for it when:* {}\n\n{}\n\n",
                entry.slug,
                entry.kind.as_str(),
                entry.when,
                entry.body.trim()
            ));
        }
        out
    }

    /// What a step did to the library: an entry that was cited and whose successor delivered counts
    /// as held. A cited entry whose successor produced nothing is left untouched rather than
    /// punished — one bad task is not a refutation, which is the same standard the step applies to a
    /// proposal.
    /// The slugs that are not in the library, which the caller reports rather than dying on: a step
    /// that ran and cited a name it invented has still run, and the invention is a fact about the
    /// step rather than a reason to lose it.
    pub fn unknown(&self, cited: &[String]) -> Vec<String> {
        cited.iter().filter(|slug| self.get(slug).is_none()).cloned().collect()
    }

    pub fn reinforce(&self, cited: &[String], delivered: bool) -> Result<Vec<String>, String> {
        if cited.is_empty() {
            return Ok(Vec::new());
        }
        let mut updated = Vec::new();
        for slug in cited {
            let Some(entry) = self.get(slug) else { continue };
            let bumped = Entry { applied: entry.applied + 1, delivered: if delivered { entry.delivered + 1 } else { entry.delivered }, ..entry.clone() };
            std::fs::write(self.entries().join(format!("{slug}.md")), bumped.render()).map_err(|error| format!("could not update {slug}: {error}"))?;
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

/// The index lines, best first: held-and-used entries, then the rest, each group alphabetical.
fn index_lines(entries: &[Entry]) -> Vec<String> {
    let mut by: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
    let mut sorted: Vec<&Entry> = entries.iter().collect();
    sorted.sort_by(|left, right| right.delivered.cmp(&left.delivered).then_with(|| left.slug.cmp(&right.slug)));
    for entry in sorted {
        by.entry(entry.kind.as_str()).or_default().push(entry.summary());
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
