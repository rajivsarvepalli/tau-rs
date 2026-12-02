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

/// Whether a reference could be answered from the project's index at all.
///
/// The index holds the project's files. It is built once, in the background, and it stops at the
/// project's edge on purpose — a folder of a hundred thousand files must not be walked because
/// someone opened Tau in its middle. A reference that walks out (`../sibling/src/`), or that names
/// an absolute path or the home directory, is therefore not missing from the index: it was never
/// in it. Those are answered by reading the one directory the reference names.
pub fn leaves_project(query: &str) -> bool {
    query.starts_with("..") || query.starts_with('/') || query.starts_with('~')
}

/// What is in the directory a leaving reference names, as suggestions.
///
/// `root` is the project and `home` the person's home directory, for a reference that starts `~`.
/// One `read_dir` is done, of the directory the reference is part-way through — this is in the
/// keystroke path, and it stays about as cheap as typing one more character. Nothing is walked
/// deeper and no link is followed, so a reference cannot turn into a search of someone's home.
///
/// Suggestions are written back the way the reference was being written: `@../sib` completes to
/// `../sibling/`, not to an absolute path. A person who typed it relatively wants to keep reading it
/// relatively, and the prompt stays short.
///
/// Everything in the directory is offered, including the names the index holds back (`.git`,
/// `node_modules`). Those are hidden from an index because a fuzzy search of a whole project is
/// buried in them; here the question is "what is in this directory", and answering it with a
/// secret about the directory is how you end up unable to complete the one thing you wanted.
pub fn outside(root: &Path, query: &str, home: Option<&Path>) -> Vec<Candidate> {
    if !leaves_project(query) {
        return Vec::new();
    }
    // The reference splits where the person has typed to: everything up to and including the last
    // slash is the directory to read, the rest is what the names in it have to start with. `..` and
    // `~` with nothing after them mean the directory they name, not a name being typed in the
    // project, so they are read as if a slash had been typed.
    let query = match query {
        ".." | "~" => format!("{query}/"),
        _ => query.to_owned(),
    };
    let split = query.rfind('/').map_or(0, |at| at + 1);
    let (directory, typed) = query.split_at(split);
    let Some(base) = written_path(root, directory, home) else { return Vec::new() };
    let Ok(entries) = std::fs::read_dir(base) else { return Vec::new() };
    let wanted = typed.to_lowercase();
    let mut names: Vec<(bool, String)> = Vec::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else { continue };
        if !name.to_lowercase().starts_with(&wanted) {
            continue;
        }
        let is_dir = entry.path().is_dir();
        names.push((!is_dir, format!("{directory}{name}{}", if is_dir { "/" } else { "" })));
    }
    // Directories first, then files, each alphabetically: what a person is reaching for is usually
    // a directory to go into, and the order must not depend on the disk's.
    names.sort();
    names
        .into_iter()
        .take(MAX_RESULTS)
        // Taken the way the index takes a suggestion: a space to go on with, and quotes around a
        // name that has one. The two ways of completing a path must not behave differently, or
        // `@src/` and `@../src/` end a line in different places.
        .map(|(_, written)| {
            let replacement = if written.contains(' ') { format!("\"{written}\" ") } else { format!("{written} ") };
            Candidate { label: written, detail: String::new(), replacement }
        })
        .collect()
}

/// Where a written directory is, with `~` meaning the home directory and anything relative taken
/// from the project. The text always ends in a slash, or is empty for the project itself.
fn written_path(root: &Path, written: &str, home: Option<&Path>) -> Option<PathBuf> {
    if written.is_empty() {
        return Some(root.to_path_buf());
    }
    if let Some(rest) = written.strip_prefix("~/") {
        return Some(home?.join(rest));
    }
    // An absolute reference is itself; anything else (`../`, and the `../../` that follows it) is
    // taken from the project. Read the two apart and `@../si` would list the Tau source tree's
    // parent instead of the project's, which is what the test below caught.
    if written.starts_with('/') {
        return Some(PathBuf::from(written));
    }
    Some(root.join(written))
}

/// The `@` reference being typed at the end of `before_cursor`: its start column and the text
/// after the `@`.
pub fn file_reference(before_cursor: &str) -> Option<(usize, &str)> {
    let at = before_cursor.rfind('@')?;
    let query = &before_cursor[at + 1..];
    let starts_a_word = before_cursor[..at].chars().next_back().is_none_or(char::is_whitespace);
    (starts_a_word && !query.contains(char::is_whitespace)).then(|| (before_cursor[..at].chars().count(), query))
}

/// The path being typed as an argument of a shell command — `!cat src/ma` — with the column its
/// word starts at and the word itself.
///
/// Only a word that could not be anything else is completed. After `!` a word is an argument to
/// some program, and most arguments are not paths: `!git ch` is a subcommand, `!ls -l` is a flag,
/// and a list of files offered at that moment is noise in front of someone typing something else.
/// A word with a slash in it, or one that starts at `.`, `~` or `/`, is a path in every shell, so
/// those are the words that get a list.
///
/// A quoted word is left alone. `"my report` may be half of a file name or the start of a sentence
/// passed to another program, and there is no way to tell from the text — which is the test for
/// offering anything at all.
pub fn shell_path(before_cursor: &str) -> Option<(usize, &str)> {
    // A shell command is one line. With a newline in the way, what is being typed is prose with a
    // `!` somewhere above it.
    if before_cursor.contains('\n') || !before_cursor.starts_with('!') {
        return None;
    }
    let (start, word) = before_cursor
        .char_indices()
        .rev()
        // Walk back to the space that starts this word.
        .find(|(_, ch)| ch.is_whitespace())
        .map(|(at, _)| (at + 1, &before_cursor[at + 1..]))
        .unwrap_or((0, before_cursor));
    let looks_like_a_path = word.contains('/') || word.starts_with('.') || word.starts_with('~') || word.starts_with('/');
    (!word.is_empty() && looks_like_a_path && !word.contains(['\'', '"'])).then_some((start, word))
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
    /// A project with a sibling beside it, which is what a `../` reference is for.
    fn pair() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        let sibling = root.path().join("sibling");
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::create_dir_all(sibling.join("nested")).unwrap();
        std::fs::write(sibling.join("shared.rs"), "").unwrap();
        std::fs::write(project.join("main.rs"), "").unwrap();
        (root, project, sibling)
    }

    #[test]
    fn a_reference_outside_the_project_lists_the_directory_it_names() {
        let (_root, project, sibling) = pair();
        let names = |query: &str| outside(&project, query, None).into_iter().map(|candidate| candidate.label).collect::<Vec<_>>();

        assert_eq!(names("../si"), ["../sibling/"], "a directory the index cannot know, offered as it was typed");
        assert_eq!(names(".."), ["../project/", "../sibling/"], "`..` alone means the parent's contents");
        assert_eq!(names("../sibling/"), ["../sibling/nested/", "../sibling/shared.rs"], "directories first, then files");
        assert_eq!(names("../sibling/sh"), ["../sibling/shared.rs"]);
        assert!(names("../nowhere").is_empty(), "a directory that is not there offers nothing");
        assert!(names("src").is_empty(), "a path inside the project is the index's job, not this one");

        // What goes into the prompt, as it does for the index: a space to go on with, quotes when
        // the name needs them.
        let taken = |query: &str| outside(&project, query, None).into_iter().map(|candidate| candidate.replacement).collect::<Vec<_>>();
        assert_eq!(taken("../sibling/sh"), ["../sibling/shared.rs "]);
        std::fs::write(sibling.join("a report.md"), "").unwrap();
        assert_eq!(taken("../sibling/a "), ["\"../sibling/a report.md\" "], "a name with a space is quoted, as a dropped file's is");
    }

    #[test]
    fn a_home_reference_is_answered_only_when_there_is_a_home() {
        let (_root, project, _sibling) = pair();
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        std::fs::write(home.join("notes.md"), "").unwrap();
        assert_eq!(outside(&project, "~/no", Some(home)).into_iter().map(|c| c.label).collect::<Vec<_>>(), ["~/notes.md"]);
        assert!(outside(&project, "~/no", None).is_empty(), "no home directory means nothing to read");
    }

    #[test]
    fn only_a_word_that_could_be_a_path_is_completed_in_a_shell_command() {
        assert_eq!(shell_path("!cat src/ma"), Some((5, "src/ma")), "the column is where the word starts, past the space");
        assert_eq!(shell_path("!ls -l ./todo"), Some((7, "./todo")));
        assert_eq!(shell_path("!git ch"), None, "a subcommand is not a file");
        assert_eq!(shell_path("!ls -l"), None, "a flag is not a file");
        assert_eq!(shell_path("!cat \'my rep"), None, "a quoted word may be anything");
        assert_eq!(shell_path("look at src/ma"), None, "not a shell line");
        assert_eq!(shell_path("!cat src/ma\nand then sr"), None, "a second line is prose");
        assert_eq!(shell_path("!"), None, "nothing typed yet");
    }

    #[test]
    fn leaving_the_project_is_something_a_query_can_say() {
        assert!(leaves_project("../a"));
        assert!(leaves_project("/etc/hosts"));
        assert!(leaves_project("~/notes"));
        assert!(!leaves_project("src/ma"));
        assert!(!leaves_project("."), "a single dot is the project itself, which the index knows");
    }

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
