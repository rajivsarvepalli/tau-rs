//! Completions for the prompt: `/commands` and `@files`.
//!
//! File completion respects `.gitignore` and never blocks typing: the project is indexed on a
//! background thread, and a query searches whatever has been indexed so far.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tau_coding::CodingSession;
use tau_coding::commands::BUILTIN_COMMANDS;

/// Files and directories indexed at most, so a home directory does not eat the memory.
const MAX_INDEXED: usize = 200_000;
const MAX_RESULTS: usize = 50;

/// One suggestion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub label: String,
    pub detail: String,
    /// What is put into the editor when the suggestion is taken.
    pub replacement: String,
}

/// The suggestions for what is being typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completion {
    /// The line the cursor was on, and the text before it, when these were worked out.
    pub row: usize,
    pub before: String,
    /// The column on that line where the completed text starts.
    pub start_col: usize,
    pub candidates: Vec<Candidate>,
    pub selected: usize,
}

impl Completion {
    /// Whether these were worked out for this line and this text before the cursor. If not,
    /// they are out of date: the column they start at may not even be on the line.
    pub fn is_for(&self, row: usize, before: &str) -> bool {
        self.row == row && self.before == before
    }

    pub fn move_by(&mut self, delta: isize) {
        let count = self.candidates.len();
        if count > 0 {
            self.selected = (self.selected as isize + delta).rem_euclid(count as isize) as usize;
        }
    }

    pub fn selected(&self) -> Option<&Candidate> {
        self.candidates.get(self.selected)
    }
}

/// Every slash command the session answers to: built-in commands, extension commands, prompt
/// templates and skills.
pub fn command_candidates(session: &CodingSession) -> Vec<(Candidate, Vec<String>)> {
    let mut candidates = Vec::new();
    for command in BUILTIN_COMMANDS {
        // `/skill` is written `/skill:<name>`; the skills are listed one by one below.
        if command.name == "skill" {
            continue;
        }
        let terms = command.aliases.iter().chain(command.search_terms).map(|term| (*term).to_owned()).collect();
        let candidate = Candidate { label: format!("/{}", command.name), detail: command.description.to_owned(), replacement: format!("/{} ", command.name) };
        candidates.push((candidate, terms));
    }
    for command in session.extension_commands() {
        let candidate = Candidate { label: format!("/{}", command.name), detail: command.description, replacement: format!("/{} ", command.name) };
        candidates.push((candidate, std::iter::once(command.source).chain(command.aliases).collect()));
    }
    for template in session.prompt_templates() {
        let detail = template.description.unwrap_or_else(|| "prompt template".to_owned());
        candidates.push((Candidate { label: format!("/{}", template.name), detail, replacement: format!("/{} ", template.name) }, vec!["prompt".to_owned()]));
    }
    for skill in session.skills() {
        let detail = skill.description.unwrap_or_else(|| "skill".to_owned());
        let candidate = Candidate { label: format!("/skill:{}", skill.name), detail, replacement: format!("/skill:{} ", skill.name) };
        candidates.push((candidate, vec!["skill".to_owned()]));
    }
    candidates
}

/// The commands that match what was typed after the slash: the one named exactly that first,
/// then names that start with it, then names and search words that contain it.
pub fn filter_commands(all: &[(Candidate, Vec<String>)], typed: &str) -> Vec<Candidate> {
    let typed = typed.to_lowercase();
    let name = |candidate: &Candidate| candidate.label[1..].to_lowercase();
    let mut matches: Vec<&Candidate> = all.iter().map(|(candidate, _)| candidate).filter(|candidate| name(candidate).starts_with(&typed)).collect();
    // So that a command typed in full is the highlighted one, and Enter sends it as it is.
    matches.sort_by_key(|candidate| name(candidate) != typed);
    if !typed.is_empty() {
        let related = all.iter().filter(|(candidate, terms)| {
            !name(candidate).starts_with(&typed) && (name(candidate).contains(&typed) || terms.iter().any(|term| term.to_lowercase().starts_with(&typed)))
        });
        matches.extend(related.map(|(candidate, _)| candidate));
    }
    matches.into_iter().cloned().collect()
}

/// The `@` reference being typed at the end of `before_cursor`: its start column and the text
/// after the `@`.
pub fn file_reference(before_cursor: &str) -> Option<(usize, &str)> {
    let at = before_cursor.rfind('@')?;
    let query = &before_cursor[at + 1..];
    let starts_a_word = before_cursor[..at].chars().next_back().is_none_or(char::is_whitespace);
    (starts_a_word && !query.contains(char::is_whitespace)).then(|| (before_cursor[..at].chars().count(), query))
}

/// The files and directories of a project, relative to its root. Directories end with `/`.
#[derive(Debug, Clone)]
pub struct FileIndex {
    entries: Arc<Mutex<Vec<String>>>,
    done: Arc<AtomicBool>,
}

/// Names that are never offered: the data of version control, and what tools generate.
/// Most projects ignore the generated ones anyway; this is for those that do not.
const SKIPPED: [&str; 12] =
    [".git", ".hg", ".svn", ".jj", ".venv", "node_modules", "__pycache__", ".mypy_cache", ".pytest_cache", ".ruff_cache", ".tox", ".DS_Store"];

fn walk(root: &Path, entries: &Mutex<Vec<String>>) {
    // What .gitignore, .ignore and the global excludes name stays out. Hidden files are in:
    // `.env.example` and `.github/` are as much a part of a project as the rest.
    let skipped = |entry: &ignore::DirEntry| !entry.file_name().to_str().is_some_and(|name| SKIPPED.contains(&name));
    // A .gitignore counts wherever it is, also in a directory that is not a Git repository.
    let walker = ignore::WalkBuilder::new(root).follow_links(false).hidden(false).require_git(false).filter_entry(skipped).build();
    let mut batch = Vec::with_capacity(512);
    let mut total = 0;
    for entry in walker.flatten() {
        let Ok(relative) = entry.path().strip_prefix(root) else { continue };
        if relative.as_os_str().is_empty() {
            continue;
        }
        let mut shown = relative.to_string_lossy().replace('\\', "/");
        if entry.file_type().is_some_and(|kind| kind.is_dir()) {
            shown.push('/');
        }
        batch.push(shown);
        total += 1;
        if batch.len() == 512 {
            entries.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).append(&mut batch);
        }
        if total >= MAX_INDEXED {
            break;
        }
    }
    entries.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).append(&mut batch);
}

impl FileIndex {
    /// Start indexing `root` in the background.
    pub fn start(root: PathBuf) -> Self {
        let index = Self { entries: Arc::new(Mutex::new(Vec::new())), done: Arc::new(AtomicBool::new(false)) };
        let (entries, done) = (Arc::clone(&index.entries), Arc::clone(&index.done));
        std::thread::spawn(move || {
            walk(&root, &entries);
            done.store(true, Ordering::SeqCst);
        });
        index
    }

    /// An index of exactly these paths, for tests.
    pub fn of(paths: &[&str]) -> Self {
        Self { entries: Arc::new(Mutex::new(paths.iter().map(|path| (*path).to_owned()).collect())), done: Arc::new(AtomicBool::new(true)) }
    }

    pub fn is_complete(&self) -> bool {
        self.done.load(Ordering::SeqCst)
    }

    /// The paths that match a query, best first. A path matches when the characters of the
    /// query appear in it in order; matches in the file name beat matches in the directories.
    pub fn search(&self, query: &str) -> Vec<Candidate> {
        let query = query.to_lowercase();
        let entries = self.entries.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut scored: Vec<(u8, usize, &String)> = entries.iter().filter_map(|path| score(path, &query).map(|rank| (rank, path.len(), path))).collect();
        scored.sort();
        scored
            .into_iter()
            .take(MAX_RESULTS)
            .map(|(_, _, path)| {
                let quoted = if path.contains(' ') { format!("\"{path}\" ") } else { format!("{path} ") };
                let detail = if path.ends_with('/') { "directory" } else { "" };
                Candidate { label: path.clone(), detail: detail.to_owned(), replacement: quoted }
            })
            .collect()
    }
}

/// How well a path matches a lowercase query: lower is better, `None` is no match.
fn score(path: &str, query: &str) -> Option<u8> {
    if query.is_empty() {
        // With nothing typed, offer what is at the top of the project.
        return (path.trim_end_matches('/').matches('/').count() == 0).then_some(0);
    }
    let lower = path.to_lowercase();
    let name = lower.trim_end_matches('/').rsplit('/').next().unwrap_or(&lower);
    if name.starts_with(query) {
        Some(0)
    } else if name.contains(query) {
        Some(1)
    } else if lower.starts_with(query) {
        Some(2)
    } else if lower.contains(query) {
        Some(3)
    } else {
        let mut wanted = query.chars().peekable();
        for ch in lower.chars() {
            if wanted.peek() == Some(&ch) {
                wanted.next();
            }
        }
        wanted.peek().is_none().then_some(4)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(candidates: &[Candidate]) -> Vec<&str> {
        candidates.iter().map(|candidate| candidate.label.as_str()).collect()
    }

    #[test]
    fn commands_match_by_name_then_by_related_words() {
        let command = |name: &str, terms: &[&str]| {
            let candidate = Candidate { label: format!("/{name}"), detail: String::new(), replacement: format!("/{name} ") };
            (candidate, terms.iter().map(|term| (*term).to_owned()).collect::<Vec<_>>())
        };
        let all = vec![command("new", &["clear", "reset"]), command("name", &["rename"]), command("resume", &["history"]), command("rename-all", &[])];
        assert_eq!(labels(&filter_commands(&all, "")), ["/new", "/name", "/resume", "/rename-all"]);
        assert_eq!(labels(&filter_commands(&all, "n")), ["/new", "/name", "/rename-all"]);
        assert_eq!(labels(&filter_commands(&all, "re")), ["/resume", "/rename-all", "/new", "/name"]);
        assert_eq!(labels(&filter_commands(&all, "HIST")), ["/resume"]);
        assert!(filter_commands(&all, "zzz").is_empty());
        // A name typed in full comes first, before the names that begin with it and stand
        // earlier in the list, in whatever capitals it was typed.
        let all = vec![command("resume", &[]), command("reload", &[]), command("re", &[])];
        assert_eq!(labels(&filter_commands(&all, "re")), ["/re", "/resume", "/reload"]);
        assert_eq!(labels(&filter_commands(&all, "RE")), ["/re", "/resume", "/reload"]);
        assert_eq!(labels(&filter_commands(&all, "rel")), ["/reload"]);
    }

    #[test]
    fn a_file_reference_is_the_word_starting_with_an_at_sign() {
        assert_eq!(file_reference("look at @src/ma"), Some((8, "src/ma")));
        assert_eq!(file_reference("@"), Some((0, "")));
        assert_eq!(file_reference("mail me@example.com"), None);
        assert_eq!(file_reference("see @a.rs and"), None);
        assert_eq!(file_reference("日本 @x"), Some((3, "x")));
        assert_eq!(file_reference("no reference"), None);
    }

    #[test]
    fn files_are_found_by_name_first() {
        let index = FileIndex::of(&["src/", "src/main.rs", "src/domain/mod.rs", "README.md", "docs/main-concepts.md", "my notes.txt"]);
        assert_eq!(labels(&index.search("")), ["src/", "README.md", "my notes.txt"]);
        assert_eq!(labels(&index.search("main")), ["src/main.rs", "docs/main-concepts.md", "src/domain/mod.rs"]);
        assert_eq!(labels(&index.search("SRC")), ["src/", "src/main.rs", "src/domain/mod.rs"]);
        assert_eq!(labels(&index.search("smr")), ["src/main.rs", "src/domain/mod.rs"]);
        assert_eq!(index.search("notes")[0].replacement, "\"my notes.txt\" ");
        assert_eq!(index.search("src")[0].detail, "directory");
    }

    #[test]
    fn indexing_follows_gitignore_and_includes_directories() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path();
        std::fs::create_dir_all(path.join(".git")).unwrap();
        std::fs::create_dir_all(path.join("src/deep")).unwrap();
        std::fs::create_dir_all(path.join("target/debug")).unwrap();
        std::fs::write(path.join(".gitignore"), "target/\n*.log\n").unwrap();
        std::fs::create_dir_all(path.join(".github/workflows")).unwrap();
        std::fs::create_dir_all(path.join("node_modules/left-pad")).unwrap();
        let files = ["src/lib.rs", "src/deep/mod.rs", "target/debug/app", "build.log", "Cargo.toml", ".env.example", ".github/workflows/ci.yml"];
        for file in files.into_iter().chain([".git/HEAD", "node_modules/left-pad/index.js", ".DS_Store"]) {
            std::fs::write(path.join(file), "x").unwrap();
        }
        let index = FileIndex::start(path.to_path_buf());
        while !index.is_complete() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let mut found: Vec<String> = index.entries.lock().unwrap().clone();
        found.sort();
        // Hidden files are offered; what is ignored, version control's own data and what
        // tools generate are not.
        let expected = [
            ".env.example",
            ".github/",
            ".github/workflows/",
            ".github/workflows/ci.yml",
            ".gitignore",
            "Cargo.toml",
            "src/",
            "src/deep/",
            "src/deep/mod.rs",
            "src/lib.rs",
        ];
        assert_eq!(found, expected);
    }

    #[test]
    fn a_search_answers_from_what_is_indexed_so_far() {
        // An index that is still being built: typing gets what has been found, and does not wait.
        let index = FileIndex { entries: Arc::new(Mutex::new(vec!["src/".to_owned(), "src/main.rs".to_owned()])), done: Arc::new(AtomicBool::new(false)) };
        assert!(!index.is_complete());
        assert_eq!(index.search("main").iter().map(|candidate| candidate.label.as_str()).collect::<Vec<_>>(), ["src/main.rs"]);
        index.entries.lock().unwrap().push("docs/main-concepts.md".to_owned());
        assert_eq!(index.search("main").len(), 2);
    }

    #[test]
    fn the_selection_wraps_around() {
        let candidate = |label: &str| Candidate { label: label.to_owned(), detail: String::new(), replacement: String::new() };
        let mut completion =
            Completion { row: 0, before: String::new(), start_col: 0, candidates: vec![candidate("a"), candidate("b"), candidate("c")], selected: 0 };
        completion.move_by(-1);
        assert_eq!(completion.selected().unwrap().label, "c");
        completion.move_by(2);
        assert_eq!(completion.selected().unwrap().label, "b");
    }
}
