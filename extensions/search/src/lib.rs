//! Search the project: its text by regular expression, its file names by pattern.
//!
//! Tau's four built-in tools can read a file, write one, edit one and run a command. None of
//! them answers "where is this name?", which is the first thing one wants in a codebase one has
//! not seen. `bash` with `grep` is an answer, but it depends on what the machine happens to
//! have installed (`rg` often is not), it has no notion of the project's own ignore rules, and
//! an unbounded search over a whole repository buries the context in lines nobody asked for.
//!
//! This extension adds two tools and one command:
//!
//! - `search`: a regular expression over the text under the working directory. One line per
//!   match, with the path and the line number, as `grep` writes it. It walks what the project
//!   does not ignore, does not open a file above 8 MB, says so when a file is binary instead of
//!   printing it, and stops at a bound so a common pattern cannot fill the context.
//! - `find_files`: the same walk, matched by name instead of by content.
//! - `/search`: the same answer, for the person at the keyboard, without spending a model
//!   request on it.
//!
//! The walk is sorted before any file is opened, so the same question about the same tree gives
//! the same answer twice. That matters more here than speed: a model that sees two different
//! first matches for one pattern learns nothing from either. The work runs on a thread of its
//! own, as the parts of `read` that cost something do, so a large project cannot stall the
//! session.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use globset::{Glob, GlobSet, GlobSetBuilder};
use ignore::WalkBuilder;
use ignore::overrides::OverrideBuilder;
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use tau_ai::CancellationToken;
use tau_coding::extensions::prelude::*;
use tau_coding::tools::ToolEnv;

/// Matches to return unless the caller asks for another number.
const DEFAULT_LIMIT: usize = 200;
/// The most matches the tool accepts as an argument, and the most it can ever return.
const MAX_LIMIT: usize = 5_000;
/// Context lines before and after a match, at most.
const MAX_CONTEXT_LINES: usize = 10;
/// A file larger than this is not opened. The answer says how many were passed over.
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// Bytes of a file looked at to decide whether it is text at all.
const SNIFF_BYTES: usize = 8 * 1024;
/// A matched line longer than this is cut, and the cut is named.
const MAX_LINE_CHARS: usize = 300;
/// Bytes of output before the answer is cut short, whatever the match limit said.
const MAX_OUTPUT_BYTES: usize = 50 * 1024;
/// Paths to find before concluding the tree is bigger than one answer should be.
const MAX_PATHS: usize = 100_000;

/// What a search returns.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// One line per match, with the path and the line number.
    #[default]
    Content,
    /// One line per file that has a match.
    Files,
    /// One line per file, with how many matches it has.
    Count,
}

/// The arguments of `search`, as Tau hands them over after checking the schema.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchArgs {
    pattern: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    glob: Option<String>,
    #[serde(default)]
    ignore_case: bool,
    #[serde(default)]
    fixed_strings: bool,
    #[serde(default)]
    context_lines: usize,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    mode: Mode,
    #[serde(default)]
    include_hidden: bool,
}

/// The arguments of `find_files`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FindArgs {
    #[serde(default)]
    pattern: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    include_directories: bool,
    #[serde(default)]
    include_hidden: bool,
}

/// One thing found: a line of a file, or a file on its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Found {
    /// As the project sees it: relative to the working directory when it is under it.
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Whether this line matched, or is shown beside one that did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matches: Option<usize>,
}

/// A path the walk yielded: what to open, and what to call it in the answer.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Discovered {
    shown: String,
    path: PathBuf,
}

/// What one search did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outcome {
    pub found: Vec<Found>,
    /// Lines that matched. The context beside them does not count.
    pub match_count: usize,
    /// Files, or names, that matched.
    pub file_count: usize,
    /// Files opened and looked through.
    pub searched: usize,
    /// Whether the limit of matches or of bytes was reached.
    pub truncated: bool,
    /// The run was cancelled while files were being searched.
    pub cancelled: bool,
    /// The walk stopped before the whole tree: too many paths, or a cancel.
    pub incomplete_walk: bool,
    pub skipped_binary: usize,
    pub skipped_large: usize,
    pub unreadable: usize,
}

impl Outcome {
    /// The answer the model reads.
    pub fn text(&self, mode: Mode) -> String {
        let mut lines: Vec<String> = self
            .found
            .iter()
            .map(|item| match mode {
                Mode::Content => match (item.line, item.text.as_deref()) {
                    // A context line is joined with `-` rather than `:`, as grep joins them.
                    (Some(line), Some(text)) if item.context == Some(true) => format!("{}-{}-{text}", item.path, line),
                    (Some(line), Some(text)) => format!("{}:{}: {text}", item.path, line),
                    _ => item.path.clone(),
                },
                Mode::Files => item.path.clone(),
                Mode::Count => format!("{}:{}", item.path, item.matches.unwrap_or_default()),
            })
            .collect();

        let body = match mode {
            Mode::Content => {
                format!("{} in {} (of {} searched).", counted(self.match_count, "match", "matches"), counted(self.file_count, "file", "files"), self.searched)
            }
            Mode::Files | Mode::Count => {
                format!("{} matched (of {} searched).", counted(self.file_count, "file", "files"), self.searched)
            }
        };
        if self.truncated {
            lines.push(String::new());
            lines.push(
                "That is the limit of what is shown, so there may be more. Narrow the pattern, give a path or a glob, or ask for a larger limit.".to_owned(),
            );
        }
        let mut notes = vec![body];
        if self.cancelled {
            notes.push("The search was interrupted; this is what had been found.".to_owned());
        }
        if self.incomplete_walk {
            notes.push(format!("Only the first {MAX_PATHS} paths of this tree were looked at."));
        }
        if self.skipped_binary > 0 {
            notes.push(format!("Not searched: {}.", counted(self.skipped_binary, "binary file", "binary files")));
        }
        if self.skipped_large > 0 {
            notes.push(format!("Not searched: {} over 8 MB.", counted(self.skipped_large, "file", "files")));
        }
        if self.unreadable > 0 {
            notes.push(format!("Could not be read: {}.", counted(self.unreadable, "file", "files")));
        }
        lines.extend(notes);
        lines.join("\n")
    }

    fn details(&self, mode: Mode, pattern: &str) -> Value {
        json!({
            "pattern": pattern,
            "mode": mode,
            "matchCount": self.match_count,
            "fileCount": self.file_count,
            "searched": self.searched,
            "truncated": self.truncated,
            "cancelled": self.cancelled,
            "skipped": {"binary": self.skipped_binary, "large": self.skipped_large, "unreadable": self.unreadable},
            "found": self.found,
        })
    }
}

/// A number and the word for it, whose plural is not always the word with an `s`.
fn counted(count: usize, singular: &str, plural: &str) -> String {
    format!("{count} {}", if count == 1 { singular } else { plural })
}

/// Whether this path is, or is inside, a `.git` directory: a repository's own objects are never
/// what a search for text is looking for, and there are thousands of them.
fn in_git_directory(path: &Path) -> bool {
    path.ancestors().any(|ancestor| ancestor.file_name().is_some_and(|name| name == ".git"))
}

/// How to write a path to the model: inside the project as the project sees it, outside it in
/// full.
///
/// A path *inside* the project is spelled with `/` on every platform. That is not decoration. It
/// is the same text the project's own ignore rules and globs use, it is what `git status` prints,
/// and it is what the model will hand back as `glob` or paste into a path argument -- so the
/// answer it reads has to be an answer that works. On Windows the native spelling of the same file
/// is `src\lib.rs`, and a model that copies that into `glob: "src/*.rs"` gets nothing, which is a
/// wrong result that looks like an empty project.
///
/// A path *outside* the project keeps the operating system's spelling, because it is meant to be
/// opened, and that is the form every other tool here prints and the form the file system takes.
fn shown_path(path: &Path, cwd: &Path) -> String {
    match path.strip_prefix(cwd) {
        Ok(relative) if !relative.as_os_str().is_empty() => relative.components().map(|part| part.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/"),
        _ => path.display().to_string(),
    }
}

/// What a walk found, and whether it saw the whole tree.
struct Walked {
    paths: Vec<Discovered>,
    /// The walk stopped at the limit of paths it will collect.
    incomplete: bool,
    /// The walk stopped because the run was cancelled.
    cancelled: bool,
}

/// The files under `root` that the project does not ignore, sorted by the name they are shown
/// as. A directory is yielded only when `include_directories` asks for it.
fn discover(
    root: &Path,
    cwd: &Path,
    glob: Option<&str>,
    include_directories: bool,
    include_hidden: bool,
    cancel: &CancellationToken,
) -> Result<Walked, ToolError> {
    let mut builder = WalkBuilder::new(root);
    // `hidden` asks the walk to ignore dot-files, so it is the opposite of what the caller said.
    builder.hidden(!include_hidden).parents(true).follow_links(false);
    // A `.gitignore` says what a directory does not want looked at whether or not the directory
    // is a git repository, so the rule `ignore` applies by default -- only inside a repository --
    // is turned off here. A scratch directory with a `.gitignore` in it is the common case for a
    // search, and `rg --no-require-git` behaves this way too.
    builder.require_git(false);
    if root.join(".git").is_dir() {
        builder.add_ignore(root.join(".git"));
    }
    if let Some(glob) = glob.filter(|glob| !glob.trim().is_empty()) {
        // A pattern with no `/` names a file, so `*.rs` means every `.rs` file at any depth, as
        // it does on the command line. A glob cannot say that on its own.
        let pattern: Cow<str> = if glob.contains('/') { Cow::Borrowed(glob) } else { Cow::Owned(format!("**/{glob}")) };
        let mut overrides = OverrideBuilder::new(root);
        overrides.add(&pattern).map_err(|error| ToolError::new(format!("Could not understand the glob `{glob}`: {error}")))?;
        let set = overrides.build().map_err(|error| ToolError::new(format!("Could not understand the glob `{glob}`: {error}")))?;
        builder.overrides(set);
    }

    let mut found: Vec<Discovered> = Vec::new();
    let mut walked = Walked { paths: Vec::new(), incomplete: false, cancelled: false };
    for event in builder.build() {
        if cancel.is_cancelled() {
            walked.cancelled = true;
            break;
        }
        if found.len() >= MAX_PATHS {
            walked.incomplete = true;
            break;
        }
        let Ok(entry) = event else { continue };
        let path = entry.path();
        if path == root || in_git_directory(path) {
            continue;
        }
        let file_type = entry.file_type();
        let is_directory = file_type.is_some_and(|kind| kind.is_dir());
        if is_directory && !include_directories {
            continue;
        }
        if !is_directory && !file_type.is_some_and(|kind| kind.is_file()) {
            // A symlink, a socket, a pipe: nothing here to search.
            continue;
        }
        let shown = shown_path(path, cwd);
        found.push(Discovered { shown: if is_directory { format!("{shown}/") } else { shown }, path: path.to_path_buf() });
    }
    found.sort_by(|left, right| left.shown.cmp(&right.shown));
    walked.paths = found;
    Ok(walked)
}

/// The lines of a file without their endings. A trailing newline is not one more line, and a
/// file that is not valid UTF-8 is read as far as it can be, so a match on a line that is there
/// is still found.
fn text_lines(content: &[u8]) -> Vec<Cow<'_, str>> {
    let mut lines: Vec<Cow<str>> = content.split(|byte| *byte == b'\n').map(|line| String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(line))).collect();
    if lines.last().is_some_and(|last| last.is_empty()) {
        lines.pop();
    }
    lines
}

/// A line as it is shown: tabs are spaces, a long line is cut and the cut is named.
fn shown_line(line: &str) -> String {
    let mut out = String::new();
    let mut cut = false;
    for ch in line.chars() {
        if out.chars().count() >= MAX_LINE_CHARS {
            cut = true;
            break;
        }
        out.push(if ch == '\t' { ' ' } else { ch });
    }
    if cut {
        out.push('…');
    }
    out
}

/// Why a file was not searched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Passed {
    TooLarge,
    Binary,
    Unreadable,
}

/// One file's worth of a search: how many lines matched, and which to show.
struct FileHits {
    matches: usize,
    lines: Vec<Found>,
}

/// Search one file. `Ok(None)` means the pattern is not in it.
fn search_file(path: &Path, matcher: &Regex, context: usize, shown: &str) -> Result<Option<FileHits>, Passed> {
    let metadata = std::fs::metadata(path).map_err(|_| Passed::Unreadable)?;
    if !metadata.is_file() {
        return Ok(None);
    }
    if metadata.len() > MAX_FILE_BYTES {
        return Err(Passed::TooLarge);
    }
    let content = std::fs::read(path).map_err(|_| Passed::Unreadable)?;
    if content.iter().take(SNIFF_BYTES).any(|byte| *byte == 0) {
        return Err(Passed::Binary);
    }
    let lines = text_lines(&content);
    let matched: Vec<usize> = lines.iter().enumerate().filter(|(_, line)| matcher.is_match(line)).map(|(index, _)| index).collect();
    if matched.is_empty() {
        return Ok(None);
    }
    // The lines to show: every match, with what is around it, in order and without repeats.
    let mut indexes: Vec<usize> = Vec::new();
    for index in &matched {
        indexes.extend(index.saturating_sub(context)..=(*index));
        indexes.extend((index + 1)..(index + 1 + context).min(lines.len()));
    }
    indexes.sort_unstable();
    indexes.dedup();
    let found = indexes
        .into_iter()
        .map(|index| Found {
            path: shown.to_owned(),
            line: Some(index + 1),
            text: Some(shown_line(&lines[index])),
            // `matched` is in order, so a search says whether this line is one of them.
            context: Some(matched.binary_search(&index).is_err()),
            matches: None,
        })
        .collect();
    Ok(Some(FileHits { matches: matched.len(), lines: found }))
}

/// The whole search: walk, then open what the walk found until a limit says stop.
fn search(env: &ToolEnv, args: &SearchArgs, cancel: &CancellationToken) -> Result<Outcome, ToolError> {
    if args.pattern.is_empty() {
        return Err(ToolError::new("Give a pattern to search for."));
    }
    let matcher = build_matcher(&args.pattern, args.ignore_case, args.fixed_strings)?;
    let limit = args.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let context = args.context_lines.min(MAX_CONTEXT_LINES);
    let root = match &args.path {
        Some(path) => env.resolve(path),
        None => env.cwd.clone(),
    };
    let metadata = std::fs::metadata(&root).map_err(|_| ToolError::new(format!("Nothing to search at {}", shown_path(&root, &env.cwd))))?;
    let cwd = env.cwd.clone();
    let mode = args.mode;

    // One file named directly is searched on its own; a directory is walked.
    let walked = if metadata.is_file() {
        Walked { paths: vec![Discovered { shown: shown_path(&root, &cwd), path: root.clone() }], incomplete: false, cancelled: false }
    } else {
        discover(&root, &cwd, args.glob.as_deref(), false, args.include_hidden, cancel)?
    };

    let mut outcome = Outcome { incomplete_walk: walked.incomplete, cancelled: walked.cancelled, ..Outcome::default() };
    let mut bytes = 0usize;
    for candidate in walked.paths {
        if cancel.is_cancelled() {
            outcome.cancelled = true;
            break;
        }
        let hits = match search_file(&candidate.path, &matcher, context, &candidate.shown) {
            Ok(None) => continue,
            Err(Passed::TooLarge) => {
                outcome.skipped_large += 1;
                continue;
            }
            Err(Passed::Binary) => {
                outcome.skipped_binary += 1;
                continue;
            }
            Err(Passed::Unreadable) => {
                outcome.unreadable += 1;
                continue;
            }
            Ok(Some(hits)) => hits,
        };
        outcome.searched += 1;
        outcome.file_count += 1;
        match mode {
            Mode::Files => {
                outcome.match_count += hits.matches;
                outcome.found.push(Found { path: candidate.shown, ..no_line() });
            }
            Mode::Count => {
                outcome.match_count += hits.matches;
                outcome.found.push(Found { path: candidate.shown, matches: Some(hits.matches), ..no_line() });
            }
            Mode::Content => {
                // The limit is of matches, so it is counted here and not per file: a file with
                // a thousand of them cannot spend the whole answer on itself.
                for line in hits.lines {
                    let matched = line.context == Some(false);
                    if matched && outcome.match_count >= limit {
                        outcome.truncated = true;
                        break;
                    }
                    if matched {
                        outcome.match_count += 1;
                    }
                    bytes += line.text.as_deref().map_or(0, str::len);
                    outcome.found.push(line);
                }
            }
        }
        let past_a_limit = match mode {
            Mode::Content => bytes > MAX_OUTPUT_BYTES,
            Mode::Files | Mode::Count => outcome.file_count >= limit,
        };
        if past_a_limit {
            outcome.truncated = true;
            break;
        }
    }
    Ok(outcome)
}

fn no_line() -> Found {
    Found { path: String::new(), line: None, text: None, context: None, matches: None }
}

/// Compile the pattern. One that does not compile is said back as the regex crate explains it,
/// because that is the message that lets the model fix it.
fn build_matcher(pattern: &str, ignore_case: bool, fixed_strings: bool) -> Result<Regex, ToolError> {
    let text = if fixed_strings { regex::escape(pattern) } else { pattern.to_owned() };
    RegexBuilder::new(&text).case_insensitive(ignore_case).build().map_err(|error| {
        ToolError::new(format!(
            "The pattern is not a regular expression: {error}{}. Set fixedStrings to search for the text itself.",
            if fixed_strings { "" } else { " (the syntax is Rust's, as in ripgrep)" }
        ))
    })
}

/// How `find_files` reads what was typed: a glob when it has glob characters, a part of a name
/// when it has none.
struct NameMatcher {
    set: Option<GlobSet>,
    lowercase: String,
}

impl NameMatcher {
    fn build(pattern: &str) -> Result<NameMatcher, ToolError> {
        if !pattern.contains(['*', '?', '[']) {
            return Ok(NameMatcher { set: None, lowercase: pattern.to_lowercase() });
        }
        // `main.rs` and `src/**/main.rs` are both things a person types; the first is a name at
        // any depth, the second a path, as the `glob` argument of `search` treats them.
        let mut builder = GlobSetBuilder::new();
        let patterns: Vec<String> = if pattern.contains('/') { vec![pattern.to_owned()] } else { vec![pattern.to_owned(), format!("**/{pattern}")] };
        for candidate in patterns {
            let glob = Glob::new(&candidate).map_err(|error| ToolError::new(format!("Could not understand the name pattern `{pattern}`: {error}")))?;
            builder.add(glob);
        }
        let set = builder.build().map_err(|error| ToolError::new(format!("Could not understand the name pattern `{pattern}`: {error}")))?;
        Ok(NameMatcher { set: Some(set), lowercase: String::new() })
    }

    fn matches(&self, shown: &str) -> bool {
        match &self.set {
            Some(set) => set.is_match(shown),
            None if self.lowercase.is_empty() => true,
            None => shown.to_lowercase().contains(&self.lowercase),
        }
    }
}

/// The files (and, if asked for, the directories) whose names match.
fn find_files(env: &ToolEnv, args: &FindArgs, cancel: &CancellationToken) -> Result<Outcome, ToolError> {
    let root = match &args.path {
        Some(path) => env.resolve(path),
        None => env.cwd.clone(),
    };
    std::fs::metadata(&root).map_err(|_| ToolError::new(format!("Nothing to search at {}", shown_path(&root, &env.cwd))))?;
    let cwd = env.cwd.clone();
    let walked = discover(&root, &cwd, None, args.include_directories, args.include_hidden, cancel)?;
    let limit = args.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let matcher = NameMatcher::build(args.pattern.as_deref().unwrap_or_default())?;

    let mut outcome = Outcome { incomplete_walk: walked.incomplete, cancelled: walked.cancelled, ..Outcome::default() };
    let seen = walked.paths.len();
    for candidate in walked.paths {
        if cancel.is_cancelled() {
            outcome.cancelled = true;
            break;
        }
        if matcher.matches(&candidate.shown) {
            outcome.found.push(Found { path: candidate.shown, ..no_line() });
            outcome.match_count += 1;
            if outcome.match_count >= limit {
                outcome.truncated = true;
                break;
            }
        }
    }
    outcome.searched = seen;
    outcome.file_count = outcome.match_count;
    Ok(outcome)
}

/// How `search` and `find_files` are drawn in the transcript.
///
/// `content` is unused today and kept because the two tools differ only in what they return; when
/// they diverge, this is the flag that says which is which.
struct SearchRenderer {
    #[allow(dead_code)]
    content: bool,
}

impl ToolRenderer for SearchRenderer {
    /// The call line, with the pattern quoted and the limits that will actually bite. Tau's own line
    /// shows the pattern; this adds what the pattern was restricted to, because "found 40" reads
    /// differently once you know it only looked at `*.rs`.
    fn render_call(&self, call: &ToolCallView) -> Option<String> {
        let text = |key: &str| call.arguments.get(key).and_then(Value::as_str);
        let pattern = text("pattern")?;
        let mut line = format!("{} {pattern:?}", call.name);
        if let Some(scope) = text("path").filter(|scope| *scope != ".") {
            line.push_str(&format!(" in {scope}"));
        }
        if let Some(glob) = text("glob") {
            line.push_str(&format!(" · {glob}"));
        }
        if call.arguments.get("ignoreCase").and_then(Value::as_bool).unwrap_or(false) {
            line.push_str(" · case-insensitive");
        }
        if let Some(limit) = call.arguments.get("limit").and_then(Value::as_u64) {
            line.push_str(&format!(" · up to {limit}"));
        }
        Some(line)
    }

    /// The result, as one line of what came back. The whole of it is still what the model was sent;
    /// this is the person's copy, and opening the fold gives them the raw lines back.
    fn render_result(&self, result: &ToolResultView) -> Option<String> {
        if result.expanded {
            return None;
        }
        if result.is_error {
            // A failure is short and every word of it matters. Folding it into a summary would hide
            // the reason.
            return Some(result.text.trim().to_owned());
        }
        // The count sentence, which this same file writes a few lines below: it is the one line of
        // the answer that ends "searched)." Everything after it is a note about what was not
        // searched, and everything before is a match. Taking the tool's own words means the line
        // cannot disagree with the result, which a summary counted here could.
        let counted = result.text.lines().find(|line| line.trim_end().ends_with("searched)."))?.trim();
        Some(format!("{counted} (Ctrl+O shows the matches)"))
    }
}

/// The extension.
struct SearchExtension;

impl Extension for SearchExtension {
    fn name(&self) -> &str {
        "search"
    }

    fn register(&self, api: &mut ExtensionApi<'_>) {
        // This extension draws its own two tools. It is the one that knows what a search answer
        // looks like, and a transcript that shows `path:line: text` for two hundred matches says
        // the same thing twice: once to the model, who needs it, and once to the person, who wants
        // to know what was asked and how much came back.
        api.register_tool_renderer("search", SearchRenderer { content: false });
        api.register_tool_renderer("find_files", SearchRenderer { content: false });

        // Tools are registered before the session runs, and each one keeps what it needs. The
        // working directory of a session does not change, so one ToolEnv serves all three.
        let env = ToolEnv::new(api.cwd());
        let search_env = env.clone();
        let find_env = env.clone();

        api.register_tool(
            AgentTool::typed(
                "search",
                "Search the contents of files for a pattern and get back `path:line: text` for each \
                 match. It walks the working directory, or one path given, and skips what the project \
                 ignores. Prefer it to `bash` with grep: it respects .gitignore, it is bounded, and it \
                 says which files it passed over. mode `files` gives only the names of matching files, \
                 `count` a number per file.",
                json!({
                    "type": "object",
                    "properties": {
                        "pattern": {"type": "string", "description": "What to look for: a regular expression (Rust's syntax, as in ripgrep) unless fixedStrings is set"},
                        "path": {"type": "string", "description": "File or directory to search. Default: the working directory."},
                        "glob": {"type": "string", "description": "Only search files whose path matches this glob, such as `*.rs` or `docs/**`."},
                        "ignoreCase": {"type": "boolean", "description": "Match without regard to case. Default false."},
                        "fixedStrings": {"type": "boolean", "description": "Treat pattern as plain text, not a regular expression. Default false."},
                        "contextLines": {"type": "integer", "minimum": 0, "maximum": 10, "description": "Lines to show around each match. Default 0, content mode only."},
                        "limit": {"type": "integer", "minimum": 1, "maximum": 5000, "description": "Most matches to return. Default 200."},
                        "mode": {"type": "string", "enum": ["content", "files", "count"], "description": "Matched lines (the default), matching file names, or a count per file."},
                        "includeHidden": {"type": "boolean", "description": "Look in dot-files too. Default false."},
                    },
                    "required": ["pattern"],
                }),
                move |arguments: SearchArgs, context: ToolContext| {
                    let env = search_env.clone();
                    let signal = context.signal.clone();
                    async move {
                        let pattern = arguments.pattern.clone();
                        let mode = arguments.mode;
                        let outcome = tokio::task::spawn_blocking(move || search(&env, &arguments, &signal))
                            .await
                            .map_err(|error| ToolError::new(format!("The search did not finish: {error}")))??;
                        Ok(AgentToolResult::text(outcome.text(mode)).with_details(outcome.details(mode, &pattern)))
                    }
                },
            )
            .with_prompt_snippet("Search file contents by regular expression: path, line number and text, bounded.")
            .with_prompt_guidelines(["Use search to find where something is named before reading the files that might hold it."]),
        );

        api.register_tool(
            AgentTool::typed(
                "find_files",
                "List the files of the project whose name matches a pattern, to find a file before \
                 reading it. A pattern with `*`, `?` or `[` is a glob; any other pattern is taken as \
                 part of a name, without regard to case. With no pattern, it lists what is there.",
                json!({
                    "type": "object",
                    "properties": {
                        "pattern": {"type": "string", "description": "A glob such as `*.rs` or `src/**/main.rs`, or part of a name. Optional."},
                        "path": {"type": "string", "description": "Directory to look in. Default: the working directory."},
                        "limit": {"type": "integer", "minimum": 1, "maximum": 5000, "description": "Most names to return. Default 200."},
                        "includeDirectories": {"type": "boolean", "description": "List directories as well, with a trailing slash. Default false."},
                        "includeHidden": {"type": "boolean", "description": "List dot-files too. Default false."},
                    },
                }),
                move |arguments: FindArgs, context: ToolContext| {
                    let env = find_env.clone();
                    let signal = context.signal.clone();
                    async move {
                        let pattern = arguments.pattern.clone().unwrap_or_default();
                        let outcome = tokio::task::spawn_blocking(move || find_files(&env, &arguments, &signal))
                            .await
                            .map_err(|error| ToolError::new(format!("The search did not finish: {error}")))??;
                        let mut text = outcome.found.iter().map(|item| item.path.clone()).collect::<Vec<_>>().join("\n");
                        if text.is_empty() {
                            text = "No file name matched.".to_owned();
                        }
                        text.push_str(&format!("\n\n{}.", counted(outcome.match_count, "name", "names")));
                        if outcome.truncated {
                            text.push_str(" That is the limit; narrow the pattern or ask for a larger limit.");
                        }
                        if outcome.incomplete_walk {
                            text.push_str(&format!(" Only the first {MAX_PATHS} paths were looked at."));
                        }
                        if outcome.cancelled {
                            text.push_str(" The search was interrupted.");
                        }
                        Ok(AgentToolResult::text(text).with_details(outcome.details(Mode::Files, &pattern)))
                    }
                },
            )
            .with_prompt_snippet("List files by name or glob, respecting the project's ignore rules."),
        );

        let command_env = env;
        api.register_command_with_details(
            "search",
            "Search the project's text for plain text, without asking the model.",
            "/search <pattern> [path]",
            &[],
            move |arguments: String, _context: ExtensionContext| {
                let env = command_env.clone();
                async move {
                    let (pattern, path) = match arguments.split_once(char::is_whitespace) {
                        Some((pattern, rest)) => (pattern.trim().to_owned(), Some(rest.trim().to_owned())),
                        None => (arguments.trim().to_owned(), None),
                    };
                    if pattern.is_empty() {
                        return Err("Give a pattern: /search <pattern> [path]".to_owned());
                    }
                    let args = SearchArgs {
                        pattern,
                        path,
                        glob: None,
                        ignore_case: false,
                        fixed_strings: true,
                        context_lines: 0,
                        limit: Some(50),
                        mode: Mode::Content,
                        include_hidden: false,
                    };
                    // A walk of a whole project is not quick: it goes on a thread of its own,
                    // as the tools' file work does.
                    let outcome = tokio::task::spawn_blocking(move || search(&env, &args, &CancellationToken::new()))
                        .await
                        .map_err(|error| format!("The search did not finish: {error}"))?
                        .map_err(|error| error.message)?;
                    Ok(Some(outcome.text(Mode::Content)))
                }
            },
        );
    }
}

/// The entry point `tau install` looks for.
pub fn extension() -> Arc<dyn Extension> {
    Arc::new(SearchExtension)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tau_coding::testing::ScriptedSession;
    use tau_coding::testing::fake::FakeTurn;

    /// A project to search: `write` takes paths relative to its top.
    fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        write_into(dir.path(), files);
        dir
    }

    fn write_into(root: &Path, files: &[(&str, &str)]) {
        for (path, content) in files {
            let full = root.join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(&full, content).unwrap();
        }
    }

    fn env(root: &Path) -> ToolEnv {
        ToolEnv::new(root)
    }

    fn cancel() -> CancellationToken {
        CancellationToken::new()
    }

    fn args(pattern: &str) -> SearchArgs {
        SearchArgs {
            pattern: pattern.to_owned(),
            path: None,
            glob: None,
            ignore_case: false,
            fixed_strings: false,
            context_lines: 0,
            limit: None,
            mode: Mode::Content,
            include_hidden: false,
        }
    }

    fn find_args(pattern: &str) -> FindArgs {
        FindArgs { pattern: Some(pattern.to_owned()), path: None, limit: None, include_directories: false, include_hidden: false }
    }

    /// The whole answer, so a test can say what is in it and what is not.
    fn run(dir: &Path, arguments: &SearchArgs) -> Outcome {
        search(&env(dir), arguments, &cancel()).unwrap()
    }

    #[test]
    fn a_match_is_shown_with_its_path_and_line_number() {
        let dir = project(&[("src/lib.rs", "pub fn answer() -> u32 {\n    42\n}\n"), ("README.md", "# answer\n")]);
        let outcome = run(dir.path(), &args("answer"));
        let found: Vec<String> = outcome.found.iter().map(|item| format!("{}:{}: {}", item.path, item.line.unwrap(), item.text.clone().unwrap())).collect();
        assert_eq!(found, ["README.md:1: # answer", "src/lib.rs:1: pub fn answer() -> u32 {"], "sorted by path, as the project sees it");
        assert_eq!((outcome.match_count, outcome.file_count, outcome.searched), (2, 2, 2));
    }

    #[test]
    fn what_the_project_ignores_is_not_searched() {
        let dir = project(&[(".gitignore", "target/\n"), ("src/lib.rs", "needle here\n"), ("target/out.rs", "needle here\n")]);
        let outcome = run(dir.path(), &args("needle"));
        assert_eq!(outcome.found.iter().map(|item| item.path.as_str()).collect::<Vec<_>>(), ["src/lib.rs"]);
        // With no .gitignore at all, everything that is not hidden is searched.
        write_into(dir.path(), &[("other/keep.rs", "needle here\n")]);
        let outcome = run(dir.path(), &args("needle"));
        assert_eq!(outcome.found.len(), 2);
    }

    #[test]
    fn a_dot_file_is_skipped_until_it_is_asked_for() {
        let dir = project(&[("visible.txt", "workflow\n"), (".config.toml", "workflow\n")]);
        assert_eq!(run(dir.path(), &args("workflow")).found.len(), 1);
        let mut arguments = args("workflow");
        arguments.include_hidden = true;
        let outcome = run(dir.path(), &arguments);
        assert_eq!(outcome.found.iter().map(|item| item.path.as_str()).collect::<Vec<_>>(), [".config.toml", "visible.txt"]);
    }

    #[test]
    fn a_binary_file_is_counted_and_never_printed() {
        let dir = project(&[("note.txt", "needle\n"), ("blob.bin", "\0needle\0")]);
        let outcome = run(dir.path(), &args("needle"));
        assert_eq!((outcome.found.len(), outcome.skipped_binary), (1, 1));
        assert!(outcome.text(Mode::Content).contains("Not searched: 1 binary file."), "{}", outcome.text(Mode::Content));
    }

    #[test]
    fn a_path_inside_the_project_is_shown_with_forward_slashes_everywhere() {
        // Built with `join`, so the input is the platform's own: on Windows this is
        // `...\tests\fixtures\sample.txt` and the answer must still be `fixtures/sample.txt`.
        //
        // Honest about its own reach: on Unix the input has no backslashes, so this assertion
        // cannot fail here whatever the code does. What is checked here is that the *relative*
        // part is what comes back, and that the absolute case is untouched. The separator rule
        // itself is proven by the seven tests in this file that compare answers to literals with
        // `/` in them -- which is exactly what `Tests (windows-latest)` was failing, and the only
        // machine that can actually exercise it. `Path::new("a\\b")` is one component on Unix and
        // two on Windows, so there is no way to build the Windows input from here.
        let cwd = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
        let inside = cwd.join("fixtures").join("sample.txt");
        assert_eq!(shown_path(&inside, &cwd), "fixtures/sample.txt");

        // And outside the project, the form the file system takes.
        let elsewhere = std::path::Path::new("/somewhere/else/file.txt");
        assert_eq!(shown_path(elsewhere, &cwd), elsewhere.display().to_string());
    }

    #[test]
    fn a_glob_narrows_what_is_opened() {
        let dir = project(&[("a.rs", "needle\n"), ("b.md", "needle\n"), ("deep/c.rs", "needle\n")]);
        let mut arguments = args("needle");
        arguments.glob = Some("*.rs".to_owned());
        let outcome = run(dir.path(), &arguments);
        assert_eq!(outcome.found.iter().map(|item| item.path.as_str()).collect::<Vec<_>>(), ["a.rs", "deep/c.rs"], "a name glob matches at any depth");
    }

    #[test]
    fn context_lines_arrive_around_a_match() {
        let dir = project(&[("f.txt", "one\ntwo\nthree\nfour\nfive\n")]);
        let mut arguments = args("three");
        arguments.context_lines = 1;
        let outcome = run(dir.path(), &arguments);
        let text = outcome.text(Mode::Content);
        assert_eq!(text.lines().take(3).collect::<Vec<_>>(), ["f.txt-2-two", "f.txt:3: three", "f.txt-4-four"]);
        assert!(text.ends_with("1 match in 1 file (of 1 searched)."), "{text}");
    }

    #[test]
    fn the_limit_says_there_may_be_more() {
        let dir = project(&[("many.txt", "x\nx\nx\nx\nx\n")]);
        let mut arguments = args("x");
        arguments.limit = Some(2);
        let outcome = run(dir.path(), &arguments);
        assert_eq!(outcome.found.len(), 2);
        assert!(outcome.truncated);
        assert!(outcome.text(Mode::Content).contains("so there may be more"), "{}", outcome.text(Mode::Content));
    }

    #[test]
    fn a_pattern_that_is_not_a_regular_expression_is_explained() {
        let dir = project(&[("f.txt", "(paren\n")]);
        let error = search(&env(dir.path()), &args("(paren"), &cancel()).unwrap_err().message;
        assert!(error.contains("not a regular expression") && error.contains("fixedStrings"), "{error}");
        // The same text, asked for as text, is found.
        let mut arguments = args("(paren");
        arguments.fixed_strings = true;
        assert_eq!(run(dir.path(), &arguments).found.len(), 1);
    }

    #[test]
    fn case_can_be_left_alone() {
        let dir = project(&[("f.txt", "Needle\nneedle\n")]);
        assert_eq!(run(dir.path(), &args("needle")).found.len(), 1);
        let mut arguments = args("needle");
        arguments.ignore_case = true;
        assert_eq!(run(dir.path(), &arguments).found.len(), 2);
    }

    #[test]
    fn files_and_count_modes_answer_without_the_lines() {
        let dir = project(&[("a.txt", "x\nx\n"), ("b.txt", "x\n")]);
        let mut files = args("x");
        files.mode = Mode::Files;
        assert_eq!(run(dir.path(), &files).text(Mode::Files).lines().next().unwrap(), "a.txt");
        let mut count = args("x");
        count.mode = Mode::Count;
        let text = run(dir.path(), &count).text(Mode::Count);
        assert_eq!(text.lines().take(2).collect::<Vec<_>>(), ["a.txt:2", "b.txt:1"]);
    }

    #[test]
    fn one_file_named_on_its_own_is_searched_without_a_walk() {
        let dir = project(&[("a.txt", "needle\n"), ("b.txt", "needle\n")]);
        let mut arguments = args("needle");
        arguments.path = Some("a.txt".to_owned());
        let outcome = run(dir.path(), &arguments);
        assert_eq!(outcome.found.iter().map(|item| item.path.as_str()).collect::<Vec<_>>(), ["a.txt"]);
    }

    #[test]
    fn a_line_that_goes_on_forever_is_cut() {
        let dir = project(&[("long.txt", &format!("needle {}\n", "y".repeat(MAX_LINE_CHARS + 50)))]);
        let text = run(dir.path(), &args("needle")).text(Mode::Content);
        let line = text.lines().next().unwrap();
        assert!(line.ends_with('…'), "{line}");
        assert!(line.chars().count() <= MAX_LINE_CHARS + 20, "{} characters", line.chars().count());
    }

    #[test]
    fn a_trailing_newline_is_not_one_more_line() {
        let dir = project(&[("f.txt", "only\n")]);
        let outcome = run(dir.path(), &args("only"));
        assert_eq!(outcome.found[0].line, Some(1));
        assert_eq!(run(dir.path(), &args(r"^\s*$")).found.len(), 0, "an empty last line is not shown as line 2");
    }

    #[test]
    fn a_cancelled_search_returns_what_it_had() {
        let dir = project(&[("a.txt", "needle\n"), ("b.txt", "needle\n")]);
        let signal = cancel();
        signal.cancel();
        let outcome = search(&env(dir.path()), &args("needle"), &signal).unwrap();
        assert!(outcome.cancelled && outcome.found.is_empty(), "{outcome:?}");
        assert!(outcome.text(Mode::Content).contains("interrupted"));
    }

    #[test]
    fn a_directory_named_is_searched_underneath_it() {
        let dir = project(&[("deep/inner/f.txt", "needle\n"), ("other/f.txt", "needle\n")]);
        let mut arguments = args("needle");
        arguments.path = Some("deep".to_owned());
        let outcome = run(dir.path(), &arguments);
        assert_eq!(outcome.found.iter().map(|item| item.path.as_str()).collect::<Vec<_>>(), ["deep/inner/f.txt"]);
    }

    #[test]
    fn find_files_matches_names_and_parts_of_names() {
        let dir = project(&[("src/lib.rs", ""), ("src/main.rs", ""), ("README.md", ""), (".cache/x.rs", "")]);
        let outcome = find_files(&env(dir.path()), &find_args("*.rs"), &cancel()).unwrap();
        assert_eq!(outcome.found.iter().map(|item| item.path.as_str()).collect::<Vec<_>>(), ["src/lib.rs", "src/main.rs"]);

        let outcome = find_files(&env(dir.path()), &find_args("main"), &cancel()).unwrap();
        assert_eq!(outcome.found.iter().map(|item| item.path.as_str()).collect::<Vec<_>>(), ["src/main.rs"], "no glob characters means part of a path");

        let outcome = find_files(&env(dir.path()), &find_args(""), &cancel()).unwrap();
        assert_eq!(outcome.match_count, 3, "with nothing typed, everything the project does not hide or ignore");
    }

    #[test]
    fn find_files_can_show_directories_and_never_shows_the_repository_itself() {
        let dir = project(&[(".git/objects/ab/cdef", "needle"), ("src/lib.rs", "")]);
        // The repository's own objects are hidden anyway; asked for by name, they are still not
        // listed, because `.git` is never part of a project's text.
        let mut arguments = find_args("objects");
        arguments.include_hidden = true;
        assert_eq!(find_files(&env(dir.path()), &arguments, &cancel()).unwrap().match_count, 0);

        let mut arguments = find_args("");
        arguments.include_directories = true;
        arguments.include_hidden = true;
        let outcome = find_files(&env(dir.path()), &arguments, &cancel()).unwrap();
        let paths: Vec<&str> = outcome.found.iter().map(|item| item.path.as_str()).collect();
        assert_eq!(paths, ["src/", "src/lib.rs"], "a directory is named with a trailing slash");
    }

    #[test]
    fn a_path_outside_the_project_is_shown_in_full() {
        let dir = project(&[("f.txt", "needle\n")]);
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("g.txt"), "needle\n").unwrap();
        let mut arguments = args("needle");
        arguments.path = Some(outside.path().join("g.txt").to_string_lossy().into_owned());
        let outcome = run(dir.path(), &arguments);
        assert_eq!(outcome.found[0].path, outside.path().join("g.txt").display().to_string());
    }

    /// The real project, rather than a directory a test made. `../..` from this crate is the
    /// Tau source tree, which has a `.git`, a `.gitignore`, a `target` full of build output, and
    /// thousands of lines of Rust.
    #[test]
    fn a_search_of_a_real_repository_finds_the_symbol_and_stays_out_of_the_repository_itself() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap();
        let mut arguments = args("fn kind\\(&self\\)");
        arguments.glob = Some("*.rs".to_owned());
        let outcome = search(&env(&root), &arguments, &cancel()).unwrap();
        let paths: Vec<&str> = outcome.found.iter().map(|item| item.path.as_str()).collect();
        assert!(paths.contains(&"crates/tau-coding/src/events.rs"), "{paths:?}");
        assert!(paths.contains(&"crates/tau-agent/src/event.rs"), "{paths:?}");
        assert!(paths.iter().all(|path| !path.starts_with(".git/") && !path.contains("/.git/")), "the repository's own objects were searched");
        assert!(paths.iter().all(|path| !path.starts_with("target/")), "the build output was searched, though .gitignore names it");
        assert!(outcome.unreadable == 0 && outcome.skipped_binary <= 2, "{outcome:?}");

        // The names of the crates, without a pattern at all.
        let outcome = find_files(&env(&root), &find_args("*.toml"), &cancel()).unwrap();
        let manifests: Vec<&str> = outcome.found.iter().map(|item| item.path.as_str()).collect();
        assert!(manifests.contains(&"Cargo.toml") && manifests.contains(&"crates/tau-ai/Cargo.toml"), "{manifests:?}");
    }

    #[tokio::test]
    async fn the_model_is_told_about_both_tools_and_can_use_one() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![
            FakeTurn::tool_call("search", json!({"pattern": "needle", "glob": "*.txt"})),
            FakeTurn::tool_call("find_files", json!({"pattern": "*.md"})),
            FakeTurn::text("Found it."),
        ];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        std::fs::write(scripted.cwd.join("a.txt"), "a needle here\n")?;
        std::fs::write(scripted.cwd.join("b.md"), "title\n")?;
        let prompt = &scripted.session.system_prompt().text;
        assert!(prompt.contains("search: "), "{prompt}");
        assert!(prompt.contains("find_files: "), "{prompt}");

        scripted.ask("find the needle").await?;
        let results = scripted.tool_results();
        assert_eq!(results.len(), 2);
        assert!(results[0].0.contains("a.txt:1: a needle here"), "{}", results[0].0);
        assert!(!results[0].1);
        assert!(results[1].0.contains("b.md"), "{}", results[1].0);
        Ok(())
    }

    #[tokio::test]
    async fn a_bad_call_is_answered_without_the_tool_running() -> Result<(), Box<dyn std::error::Error>> {
        // The schema bounds are checked by Tau before the tool is called.
        let turns = vec![FakeTurn::tool_call("search", json!({"pattern": "x", "limit": 90_000})), FakeTurn::text("ok")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        scripted.ask("search").await?;
        assert!(scripted.tool_results()[0].0.contains("must be at most 5000"), "{}", scripted.tool_results()[0].0);
        Ok(())
    }

    #[tokio::test]
    async fn the_command_searches_without_a_model_request() -> Result<(), Box<dyn std::error::Error>> {
        use tau_coding::commands::CommandOutcome;
        let scripted = ScriptedSession::open(Vec::new(), vec![extension()]).await?;
        std::fs::write(scripted.cwd.join("note.txt"), "the answer is 42\n")?;
        let CommandOutcome::Done(Some(text)) = scripted.session.run_command("/search answer").await? else { panic!("/search is not a command") };
        assert!(text.contains("note.txt:1: the answer is 42"), "{text}");
        // No answer was taken from the script: the model was never asked.
        assert_eq!(scripted.provider.requests().len(), 0);
        Ok(())
    }

    fn view<'a>(name: &'a str, text: &'a str, is_error: bool, expanded: bool) -> ToolResultView<'a> {
        ToolResultView { name, text, details: &serde_json::Value::Null, submitted: false, is_error, expanded }
    }

    fn call_view<'a>(arguments: &'a Value, cwd: &'a std::path::Path) -> ToolCallView<'a> {
        ToolCallView { name: "search", arguments: arguments.as_object().unwrap(), title: "search needle", cwd }
    }

    #[test]
    fn the_call_line_carries_what_the_pattern_was_restricted_to() {
        let cwd = std::path::Path::new("/work");
        let arguments = serde_json::json!({"pattern": "needle", "glob": "*.rs", "ignoreCase": true, "limit": 20});
        let drawn = SearchRenderer { content: false }.render_call(&call_view(&arguments, cwd)).unwrap();
        assert_eq!(drawn, r#"search "needle" · *.rs · case-insensitive · up to 20"#, "{drawn}");

        // A search of one named directory says which; `.` is the whole project and says nothing.
        let scoped = serde_json::json!({"pattern": "needle", "path": "docs"});
        assert_eq!(SearchRenderer { content: false }.render_call(&call_view(&scoped, cwd)).unwrap(), r#"search "needle" in docs"#);
        let whole = serde_json::json!({"pattern": "needle", "path": "."});
        assert_eq!(SearchRenderer { content: false }.render_call(&call_view(&whole, cwd)).unwrap(), r#"search "needle""#);
    }

    #[test]
    fn a_collapsed_search_result_says_how_much_came_back() {
        // The count sentence of a real answer, with the notes that follow it in the tool's own text.
        let text = "src/a.rs:10: needle here\nsrc/b.rs:3: a needle\n\n2 matches in 2 files (of 4 searched).\nNot searched: 1 binary file.";
        let drawn = SearchRenderer { content: false }.render_result(&view("search", text, false, false)).unwrap();
        assert_eq!(drawn, "2 matches in 2 files (of 4 searched). (Ctrl+O shows the matches)", "{drawn}");
        // Taking the *last* line would have shown the note about binaries instead, which is a
        // different question.
        assert!(!drawn.contains("binary"), "the summary took a note for the count: {drawn}");
    }

    #[test]
    fn an_opened_fold_shows_the_matches_the_tool_returned() {
        // Returning None is how an extension says "draw it the plain way", and Ctrl+O is where the
        // person asks for exactly that. A renderer that answered here would make the fold show the
        // summary twice.
        let text = "src/a.rs:10: needle here\n\n1 match in 1 file (of 4 searched).";
        assert!(SearchRenderer { content: false }.render_result(&view("search", text, false, true)).is_none());
    }

    #[test]
    fn a_failure_is_shown_as_it_was_said() {
        let text = "the pattern is not a valid regular expression";
        let drawn = SearchRenderer { content: false }.render_result(&view("search", text, true, false)).unwrap();
        assert_eq!(drawn, text, "a folded error would hide the reason");
    }

    #[tokio::test]
    async fn the_renderer_is_registered_for_both_search_tools() -> Result<(), Box<dyn std::error::Error>> {
        // A renderer nobody registered draws nothing, and `find_files` is the same problem with
        // different text: both names have to be listed. Asserted through a session that loaded the
        // extension, because registration is the session's job, not this crate's.
        let scripted = ScriptedSession::open(vec![FakeTurn::text("ok")], vec![extension()]).await?;
        let drawn = format!("{:?}", scripted.session.draw_opinions());
        assert!(drawn.contains("search"), "the session knows no renderer for search: {drawn}");
        assert!(drawn.contains("find_files"), "the session knows no renderer for find_files: {drawn}");
        Ok(())
    }
}
