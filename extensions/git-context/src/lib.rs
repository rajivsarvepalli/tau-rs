//! An extension that answers one question the model would otherwise spend a turn asking: which
//! repository is this?
//!
//! The four built-in tools read, write, edit and run. None of them is told about Git, so a model
//! starting a session in a repository knows only the working directory: not the branch it is
//! standing on, not whether the tree is clean, not what the last commit looked like. It finds out by
//! running `git status` — one tool call, one model turn, and a `git log` after it if the history
//! matters. That is worth saving, and it is worth more than saving: a model that never looks does
//! not know it is on `main`, and does not know the tree it is editing already has somebody else's
//! unfinished work in it.
//!
//! So this extension asks Git once, when the session opens, and says what it heard in a section of
//! the system prompt. `/git` answers the same thing for the person, in the same words, so what the
//! model was told is never a mystery.
//!
//! Three things follow from that shape, and all three are deliberate.
//!
//! **The state is the state at open, and it says so.** Prompt sections are gathered while a session
//! opens and again on `/reload`; they are not read again before every request. A commit or a
//! checkout during the run therefore moves the tree away from what is written there. The section is
//! worded to say which of the two to believe — your own command output now, the section for where
//! you started — rather than to imply a freshness it does not have.
//!
//! **Only names are shown, and only a few of them.** `git status` prints one line per changed file,
//! and a repository with five thousand of them is a normal thing to find. Every list is counted in
//! full and cut to a handful of names. Nothing in the file *contents* is read: the diff of a working
//! tree can hold a secret, a password someone was testing, or a megabyte of generated JSON, and none
//! of that belongs in a system prompt sent to a provider.
//!
//! **A question that could not be asked is not an answer.** No Git, a Git that will not touch the
//! directory, or one that did not answer in time: those say so to the person through `/git`, and say
//! nothing to the model. A prompt section claiming the tree is clean because nothing could be read
//! would be the worst possible way to be uncertain.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tau_coding::extensions::{Extension, ExtensionApi};

/// How long one Git call may take before it is stopped and the state is called unknown.
///
/// A session opens with this on the path, so it is bounded rather than waited for: `git status`
/// refreshes the index and can wait on a lock another Git process holds, and a person who started
/// Tau should not be looking at nothing while that happens.
const GIT_LIMIT: Duration = Duration::from_millis(600);
/// How many names of one kind are listed. The count next to it is always the whole one.
const LISTED: usize = 6;
/// How many commit subjects are quoted.
const COMMITS: usize = 5;
/// How many lines of a diff are shown before the rest is left to `git diff`.
const DIFF_LINES: usize = 400;
/// What is read from one output stream at most. A summary of a repository is not worth a megabyte,
/// and past this the answer would be misleading rather than merely long.
const CAP: u64 = 1 << 20;
/// The status codes that mean a file holds both versions of a change, from `git-status(1)`: the
/// seven ways two sides can disagree, none of which is a change anybody staged.
const UNMERGED: [&str; 7] = ["DD", "AU", "UD", "UA", "DU", "AA", "UU"];

/// An extension that registers a command and, in a repository, one prompt section.
#[derive(Debug)]
pub struct GitContext;

impl Extension for GitContext {
    fn name(&self) -> &str {
        "git-context"
    }

    fn register(&self, api: &mut ExtensionApi<'_>) {
        let cwd = api.cwd().to_path_buf();
        api.register_command_with_details(
            "git",
            "Say which repository this is: the branch, what is changed, what was committed last. A path, or `diff`, shows the changes themselves.",
            "/git [diff] [path\u{2026}]",
            &[],
            move |args: String, context: tau_coding::extensions::ExtensionContext| {
                let cwd = context.session.cwd().to_path_buf();
                let (asked, paths) = arguments(&args);
                async move {
                    // Off the async task: this waits on a child process, and a session can have
                    // other work running while a person types `/git`.
                    let answer = tokio::task::spawn_blocking(move || match asked {
                        Question::Status => describe(&cwd),
                        Question::Diff => diff(&cwd, &paths),
                    })
                    .await
                    .map_err(|_| "the question about Git did not come back".to_owned())?;
                    Ok(Some(answer))
                }
            },
        );

        // The prompt section only exists where there is a repository to describe. Outside one, and
        // where Git could not be asked, the model is told nothing rather than told about nothing.
        if let Ok(Some(state)) = Git::default().repository(&cwd) {
            api.add_prompt_section(Some("The repository"), &section(&state));
        }
    }
}

/// The entry point `tau install` looks for.
///
/// It was missing, which meant this extension could never be installed: every other crate in
/// `extensions/` exports it, and the generated host calls it by that name. Nothing in the workspace
/// build noticed, because the workspace only ever builds the crate as a library and its tests --
/// `tau install` is what compiles the host, and nothing in CI ran it for this extension until the
/// slow job, which is normally skipped.
pub fn extension() -> Arc<dyn Extension> {
    Arc::new(GitContext)
}

/// What Git said about a working tree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Repository {
    /// Where the top of the repository is, as Git names it.
    root: String,
    /// The branch, or `(HEAD detached)` when nothing is checked out.
    branch: String,
    /// What the branch tracks, when it tracks anything.
    upstream: Option<String>,
    /// Where it stands against that, in words.
    position: String,
    /// Files whose change is recorded in the index: what a commit would take.
    staged: Vec<String>,
    /// Files changed in the working tree but not recorded.
    unstaged: Vec<String>,
    /// Files with both sides of a merge in them.
    conflicts: Vec<String>,
    /// Files Git is not tracking at all.
    untracked: Vec<String>,
    /// `abbreviation subject`, newest first.
    commits: Vec<String>,
    /// Whether the repository has no commit yet.
    empty: bool,
}

impl Repository {
    /// The facts, as lines. Shared by the prompt section and by `/git` so that the person reads the
    /// same words the model was given.
    fn lines(&self) -> Vec<String> {
        let mut lines = vec![
            if self.branch == "(HEAD detached)" {
                // Nobody is on a branch, and a commit made here belongs to no branch at all. This is
                // the one state worth more than a name.
                "- nobody is on a branch: this is a detached head, and a commit here is easy to lose".to_owned()
            } else {
                format!("- branch {} ({})", self.branch, self.position)
            },
            format!("- root `{}`", self.root),
        ];
        let list = |names: &[String], word: &str| {
            let shown = if names.len() > LISTED { format!("{} and {} more", names[..LISTED].join(", "), names.len() - LISTED) } else { names.join(", ") };
            format!("- {word} {} {}: {shown}", names.len(), if names.len() == 1 { "file" } else { "files" })
        };
        if !self.conflicts.is_empty() {
            lines.push(list(&self.conflicts, "in conflict"));
        }
        if !self.staged.is_empty() {
            lines.push(list(&self.staged, "staged"));
        }
        if !self.unstaged.is_empty() {
            lines.push(list(&self.unstaged, "changed, not staged"));
        }
        if !self.untracked.is_empty() {
            lines.push(list(&self.untracked, "untracked"));
        }
        if self.conflicts.is_empty() && self.staged.is_empty() && self.unstaged.is_empty() && self.untracked.is_empty() {
            lines.push("- nothing changed since the last commit".to_owned());
        }
        if self.empty {
            lines.push("- there are no commits yet".to_owned());
        } else {
            lines.push(format!("- last commits: {}", self.commits.join("; ")));
        }
        lines
    }
}

/// What the model is told. The last sentence is the part that keeps the section honest: it is a
/// photograph taken when the session opened, and the tree it describes may have moved since.
fn section(state: &Repository) -> String {
    format!(
        "This project is a Git repository, as the session opened:\n{}\n\
         This is where things were when the session started, not a live reading: after a commit or a \
         checkout your own `git` output is the truth. Do not commit, branch, or push unless the \
         person asks you to.",
        state.lines().join("\n")
    )
}

/// What `/git` prints: the same lines with a heading, and whatever went wrong in place of an answer
/// rather than as a shorter answer.
fn describe(cwd: &Path) -> String {
    describe_with(&Git::default(), cwd)
}

/// The same, asked of a particular Git. A test uses this to answer a question it cannot really ask.
fn describe_with(git: &Git, cwd: &Path) -> String {
    match git.repository(cwd) {
        Ok(Some(state)) => format!("Git, as the session opened:\n{}", state.lines().join("\n")),
        Ok(None) => format!("{} is not inside a Git repository, as far as Git can tell.", cwd.display()),
        Err(problem) => problem,
    }
}

/// Which of the two things `/git` was asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Question {
    /// The summary: branch, position, names of changed files.
    Status,
    /// The changes themselves, as `git diff` writes them.
    Diff,
}

/// Read the word after `/git`, and what follows it.
///
/// The first word is the question unless it is a name, in which case it is the first path and the
/// question is the diff: a person typing `/git README.md` means *what changed in that file*, and a
/// command that answers "unknown word" to someone who typed what they meant is a command they will
/// stop typing.
fn arguments(text: &str) -> (Question, Vec<String>) {
    let mut words = text.split_whitespace();
    match words.next() {
        Some("status") | None => (Question::Status, Vec::new()),
        Some("diff") => (Question::Diff, words.map(str::to_owned).collect()),
        Some(first) => (Question::Diff, std::iter::once(first.to_owned()).chain(words.map(str::to_owned)).collect()),
    }
}

/// What `/git diff` prints: the change in the working tree, with the staged half first, because
/// that is the half a commit would take.
///
/// This is the one answer of this extension that contains file *contents*, and it goes to the
/// person's screen and nowhere near a model: the contents of an unfinished change can hold a key, a
/// password someone was testing, or a file the person has not decided to show anybody. The cap is
/// not politeness either. A diff of a lock file is megabytes, and a wall of it tells nobody
/// anything, while its first hundred lines usually say which file went wrong. Git is asked for the
/// whole thing, then the answer is cut, and what is missing is said.
fn diff(cwd: &Path, paths: &[String]) -> String {
    let git = Git::default();
    // One `--` for the paths, and none when there are none: `git diff --` with nothing after it is
    // the whole tree, which is what was asked for.
    let mut unstaged = vec!["-c", "core.quotePath=false", "diff", "--no-color", "--find-renames"];
    let mut staged = vec!["-c", "core.quotePath=false", "diff", "--no-color", "--find-renames", "--cached"];
    if !paths.is_empty() {
        for list in [&mut unstaged, &mut staged] {
            list.push("--");
            list.extend(paths.iter().map(String::as_str));
        }
    }
    let shown = |label: &str, arguments: Vec<&str>| match git.run(&arguments, cwd) {
        Ok((Some(0), text, _)) if !text.trim().is_empty() => format!("{label}\n{}", cut(&text)),
        Ok((Some(0), _, _)) => String::new(),
        Ok((code, _, error)) => format!("{label}\nGit answered {code:?}: {}", error.trim()),
        Err(problem) => problem,
    };
    let staged_text = shown("Staged:", staged);
    let unstaged_text = shown("Not staged:", unstaged);
    let answer = [staged_text, unstaged_text].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n\n");
    if answer.trim().is_empty() {
        return match paths {
            [] => "Nothing in this working tree differs from the last commit.".to_owned(),
            _ => format!("Nothing here differs from the last commit: {}.", paths.join(", ")),
        };
    }
    answer
}

/// The first lines of a long answer, with the rest named rather than printed.
fn cut(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= DIFF_LINES {
        return text.to_owned();
    }
    format!("{}\n\n[{} lines of this diff are not shown; `git diff` prints all of it]", lines[..DIFF_LINES].join("\n"), lines.len() - DIFF_LINES)
}

/// How to ask Git: the program to run, and how long to give it.
///
/// Both are fields rather than constants because the answer is about somebody else's machine: a
/// repository on a slow disk, or a Git that is not on PATH at all. The default is `git` within
/// `GIT_LIMIT`; a test points it at a script of its own and uses a shorter bound than a person would
/// want.
#[derive(Debug, Clone)]
pub struct Git {
    program: PathBuf,
    limit: Duration,
}

impl Default for Git {
    fn default() -> Self {
        Self { program: PathBuf::from("git"), limit: GIT_LIMIT }
    }
}

impl Git {
    /// Ask a particular program, for at most `within`.
    pub fn asking(program: impl Into<PathBuf>, within: Duration) -> Self {
        Self { program: program.into(), limit: within }
    }

    /// Ask Git what it knows. `Ok(None)` for a directory that is not a repository, and `Err` for a
    /// question that could not be asked — no Git, no answer in time, or a repository Git will not
    /// touch. The difference matters to the person: one is a fact about the directory, the other is
    /// something they can fix.
    pub fn repository(&self, cwd: &Path) -> Result<Option<Repository>, String> {
        // `--no-optional-locks` belongs to `git` and not to `status`: it asks Git not to refresh the
        // index by writing to it, which is what a read for a summary should do. A session opening in
        // a repository where a build or an editor is halfway through a Git command must not be the
        // thing that has to wait.
        let arguments = ["--no-optional-locks", "-c", "core.quotePath=false", "status", "--porcelain", "--branch"];
        let (status, out, error) = self.run(&arguments, cwd)?;
        if status == Some(128) {
            // Git 128 means several different things and the message is the only way to tell them
            // apart. The dubious-ownership one is worth repeating with its fix, because it stops a
            // working machine and only the person can allow it.
            if error.contains("dubious ownership") {
                return Err(format!(
                    "Git refused to answer about this repository because it is owned by another user. If this is a directory you trust, allow it:\n  git config --global --add safe.directory {}",
                    cwd.display()
                ));
            }
            // `not a git repository` looks like this too: either way there is nothing to say about
            // a branch that is not there.
            return Ok(None);
        }
        if status != Some(0) {
            return Err(format!("`git status` came back with {status:?}: {}", error.trim()));
        }
        let mut state = parse(&out).ok_or("`git status` answered something this program does not recognise")?;
        // The root of the repository, so a session started in `packages/one` says where `one` is.
        //
        // Git spells it its own way: `C:/work/one` on Windows, with forward slashes, because Git
        // pretends to be POSIX there. Tau prints paths the way the operating system does, and every
        // other path the model is told about in the same sentence comes from `Path` -- so this is
        // resolved to a real path rather than taken as text. A model given two spellings of one
        // directory learns that paths in this tool cannot be compared, which is worse than being
        // told the wrong thing once.
        if let Ok((Some(0), root, _)) = self.run(&["rev-parse", "--show-toplevel"], cwd) {
            let root = Path::new(root.trim());
            state.root = match root.canonicalize() {
                Ok(canonical) => tau_coding::fsutil::plain_path(&canonical).display().to_string(),
                // A root Git names that the file system will not resolve is still worth saying.
                // Dropping it would make the repository look like the directory it was found in.
                Err(_) => root.display().to_string(),
            };
        }
        // The history is the other half of "which repository is this": a project that has one commit
        // and one that has two thousand are different places to work.
        let number = format!("-{COMMITS}");
        let (status, log, error) = self.run(&["log", &number, "--oneline", "--no-decorate"], cwd)?;
        if status == Some(0) {
            state.commits = log.lines().map(str::to_owned).collect();
        } else if ["does not have any commits yet", "bad default revision", "unknown revision"].iter().any(|phrase| error.contains(phrase)) {
            state.empty = true;
        }
        Ok(Some(state))
    }

    /// Run Git and wait for it, bounded.
    ///
    /// Both streams are read on threads of their own while the process runs, because a child that
    /// fills a pipe stops writing and a parent that waits before reading would wait forever. The
    /// bound is on the process rather than on the reading: past the limit the child is killed, which
    /// is what lets the readers finish.
    fn run(&self, arguments: &[&str], cwd: &Path) -> Result<(Option<i32>, String, String), String> {
        let mut child = Command::new(&self.program)
            .args(arguments)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("`{}` could not be started: {error}. Is Git installed and on PATH?", self.program.display()))?;
        let mut stdout = child.stdout.take();
        let mut stderr = child.stderr.take();
        let out = std::thread::spawn(move || read_capped(&mut stdout));
        let err = std::thread::spawn(move || read_capped(&mut stderr));
        let deadline = Instant::now() + self.limit;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status.code().unwrap_or(0),
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(2)),
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "`{} {}` did not answer in {} ms and was stopped.",
                        self.program.display(),
                        arguments.join(" "),
                        self.limit.as_millis()
                    ));
                }
                Err(error) => return Err(format!("Git could not be waited for: {error}")),
            }
        };
        let text = |reader: std::thread::JoinHandle<Vec<u8>>| {
            reader.join().map(|bytes| String::from_utf8_lossy(&bytes).trim_end().to_owned()).map_err(|_| "the reader died before the answer came".to_owned())
        };
        Ok((Some(status), text(out)?, text(err)?))
    }
}

/// A stream, at most `CAP` bytes of it.
fn read_capped<R: Read>(stream: &mut Option<R>) -> Vec<u8> {
    let Some(stream) = stream else { return Vec::new() };
    let mut buffer = Vec::new();
    let _ = stream.by_ref().take(CAP).read_to_end(&mut buffer);
    buffer
}

/// Read a `git status --porcelain --branch` answer: one line for where the branch is, then one line
/// per changed file. `None` when the branch line is missing, which is a Git too old for the format
/// rather than a repository with nothing in it.
///
/// This is the *first* porcelain format, not the second. The v2 record puts a changing number of
/// fields before the path — its manual says one thing and the Git shipped with macOS says another —
/// and a summary that guessed at a file's name would be worse than no summary at all. v1 is two
/// fixed characters, a space, and the path, and it has been written that way since it appeared.
fn parse(text: &str) -> Option<Repository> {
    let mut state = Repository::default();
    let mut lines = text.lines();
    // The branch line comes first, and there is none in an answer that is not this format.
    let branch = lines.next()?.strip_prefix("## ")?;
    let (name, tracked) = match branch.split_once("...") {
        Some((here, there)) => (here.trim_end().to_owned(), Some(there.split_once(' ').map(|(name, _)| name.to_owned()).unwrap_or_else(|| there.to_owned()))),
        None => (branch.split_once(' ').map(|(here, _)| here.to_owned()).unwrap_or_else(|| branch.to_owned()), None),
    };
    state.upstream = tracked;
    state.branch = if name.starts_with("HEAD") { "(HEAD detached)".to_owned() } else { name };
    state.position = position(&state.upstream, branch, branch.contains("(no branch)"));

    for line in lines {
        let Some((code, rest)) = parse_entry(line) else { continue };
        // A rename names the file it came from and then the one it is now; the second is the one
        // that exists, so it is the one worth telling anybody about.
        let path = unquote(rest.rsplit(" -> ").next().unwrap_or(rest));
        if UNMERGED.contains(&code) {
            state.conflicts.push(path);
            continue;
        }
        if code == "??" {
            state.untracked.push(path);
            continue;
        }
        let (staged, unstaged) = sides(code);
        if staged {
            state.staged.push(path.clone());
        }
        if unstaged {
            state.unstaged.push(path);
        }
    }
    Some(state)
}

/// One entry: the two status characters and the path.
///
/// The padding between them belongs to the code and not to the name, and its length is not one
/// thing: an ordinary change writes `M  two spaces`, while a rename writes `R  old -> new` with the
/// arrow held by single spaces that are part of its own spelling. So everything up to the first
/// non-space is padding. A path with a space in it survives because Git quotes a name that needs it
/// — see [`unquote`].
fn parse_entry(line: &str) -> Option<(&str, &str)> {
    let (code, rest) = line.split_at_checked(2)?;
    Some((code, rest.trim_start_matches(' ')))
}

/// What an `XY` pair says about the index and the working tree. The two letters are independent and
/// mean the same kind of thing in their own column: `M ` is a change recorded only in the index,
/// ` M` only in the tree, and `MM` both.
///
/// A space means no change on that side, on either side — which is easy to miss, because a space is
/// also what separates the code from the name.
fn sides(pair: &str) -> (bool, bool) {
    let mut characters = pair.chars();
    (characters.next().is_some_and(changed), characters.next().is_some_and(changed))
}

/// Whether one letter of a status pair says its side holds a change. The manual's table writes an
/// unmodified file as `H`, and the answer Git prints uses a space; `?` is the letter of a file with
/// no index at all.
fn changed(side: char) -> bool {
    !matches!(side, ' ' | '.' | '?' | 'H')
}

/// A path from one of these lines. Git puts it in quotes with escapes when it would otherwise be
/// unreadable — a space, a quote character, a newline — and leaves an ordinary path alone.
fn unquote(path: &str) -> String {
    match path.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')) {
        Some(quoted) => unescape(quoted),
        None => path.to_owned(),
    }
}

/// The escapes Git uses inside a quoted path.
fn unescape(quoted: &str) -> String {
    let mut path = String::with_capacity(quoted.len());
    let mut characters = quoted.chars();
    while let Some(character) = characters.next() {
        if character != '\\' {
            path.push(character);
            continue;
        }
        match characters.next() {
            Some('"') => path.push('"'),
            Some('\\') => path.push('\\'),
            Some('n') => path.push('\n'),
            Some('t') => path.push('\t'),
            Some('r') => path.push('\r'),
            // An escape this program does not know is kept as it was written rather than dropped: a
            // name that looks odd is still the name of a file, and a missing character is not.
            Some(other) => {
                path.push('\\');
                path.push(other);
            }
            None => path.push('\\'),
        }
    }
    path
}

/// Where the branch stands against what it tracks, read out of the bracket Git writes. A branch with
/// nothing tracked is said to have nothing tracked, because that is the fact that matters before a
/// push; a detached head has no branch to speak of at all.
fn position(tracked: &Option<String>, branch: &str, detached: bool) -> String {
    if detached {
        return "no branch is checked out".to_owned();
    }
    let Some(tracked) = tracked.as_deref() else { return "nothing tracked".to_owned() };
    let bracket = branch.rfind('[').map(|from| &branch[from + 1..branch.rfind(']').unwrap_or(branch.len())]);
    let count = |word: &str| {
        let inside = bracket?;
        let at = inside.find(word)?;
        inside[at + word.len()..].trim_start().split([' ', ',']).next()?.parse::<u64>().ok()
    };
    let (ahead, behind) = (count("ahead").unwrap_or(0), count("behind").unwrap_or(0));
    match (ahead, behind) {
        (0, 0) => format!("in step with {tracked}"),
        (0, behind) => format!("{behind} behind {tracked}"),
        (ahead, 0) => format!("{ahead} ahead of {tracked}"),
        (ahead, behind) => format!("{ahead} ahead and {behind} behind {tracked}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One `git status --porcelain --branch` answer: the branch line, then two status characters and
    /// a path. The lines are joined rather than quoted as one block, because a status code can begin
    /// with a space and Rust throws away the space at the start of a continuation line — which would
    /// make the fixture say a working-tree change is a staged one, and pass.
    const STATUS: &str = concat!(
        "## main...origin/main [ahead 2, behind 1]\n",
        "M  staged only.md\n",
        " M working tree.md\n",
        "MM both sides.md\n",
        "R  old name.md -> renamed.md\n",
        "UU still merging.md\n",
        "?? \"sub/new file.md\"\n",
    );

    #[test]
    fn a_status_answer_is_read_into_what_to_say_about_it() {
        let state = parse(STATUS).expect("the answer should be recognised");
        assert_eq!(state.branch, "main");
        assert_eq!(state.upstream.as_deref(), Some("origin/main"));
        assert_eq!(state.position, "2 ahead and 1 behind origin/main");
        // Which side of the index a change is on comes out of the two letters, and a file changed
        // both ways belongs in both lists: they answer different questions.
        assert_eq!(state.staged, ["staged only.md", "both sides.md", "renamed.md"]);
        assert_eq!(state.unstaged, ["working tree.md", "both sides.md"]);
        // An unmerged file is a conflict and not also a change, and a rename is listed by the name it
        // has now.
        assert_eq!(state.conflicts, ["still merging.md"]);
        // A name Git found awkward arrives quoted, and the quoting is not part of the file.
        assert_eq!(state.untracked, ["sub/new file.md"]);
    }

    #[test]
    fn a_clean_repository_says_so_rather_than_listing_nothing_three_times() {
        let state = parse("## main\n").expect("a clean tree is still an answer");
        assert_eq!(state.position, "nothing tracked");
        let lines = state.lines().join("\n");
        assert!(lines.contains("nothing changed since the last commit"), "{lines}");
        assert!(!lines.contains(" 0 files"), "an empty list should not be described:\n{lines}");
    }

    #[test]
    fn an_answer_in_another_format_is_not_guessed_at() {
        // A Git too old for `--branch` prints entries with no branch line, and reading the first
        // entry as a branch name would tell the model the branch is called ` M`.
        assert!(parse(" M README.md\n").is_none());
        assert!(parse("").is_none(), "no answer at all is not a clean tree");
    }

    #[test]
    fn a_name_that_git_quoted_is_read_back_as_the_file_it_names() {
        let state = parse("## main\n?? \"bad\\nname.md\"\nA  \"quoted \\\"word\\\".md\"\n").expect("the answer should be recognised");
        assert_eq!(state.untracked, ["bad\nname.md"]);
        assert_eq!(state.staged, ["quoted \"word\".md"]);
        // A name that needed no quoting is not touched.
        let state = parse("## main\nA  plain.md\n").expect("a plain name is the common case");
        assert_eq!(state.staged, ["plain.md"]);
    }

    #[test]
    fn a_long_list_is_counted_in_full_and_cut_in_sight() {
        let state = Repository {
            branch: "main".to_owned(),
            position: "in step with origin/main".to_owned(),
            root: "/work/project".to_owned(),
            unstaged: (1..=9).map(|number| format!("src/{number}.rs")).collect(),
            commits: vec!["abc1234 the first".to_owned()],
            ..Default::default()
        };
        let lines = state.lines().join("\n");
        assert!(lines.contains("changed, not staged 9 files: src/1.rs, src/2.rs, src/3.rs, src/4.rs, src/5.rs, src/6.rs and 3 more"), "{lines}");
    }

    #[test]
    fn a_detached_head_is_said_plainly_because_a_commit_there_is_easily_lost() {
        let state = parse("## HEAD (no branch)\n").expect("a detached head is still a repository");
        assert_eq!((state.branch.as_str(), state.position.as_str()), ("(HEAD detached)", "no branch is checked out"));
        assert!(state.lines()[0].contains("detached head"), "{:?}", state.lines());
    }

    #[test]
    fn what_the_model_is_told_names_the_branch_and_says_when_it_was_taken() {
        let state = Repository {
            branch: "retry-helper".to_owned(),
            position: "1 ahead of origin/retry-helper".to_owned(),
            root: "/work/project".to_owned(),
            unstaged: vec!["README.md".to_owned()],
            commits: vec!["abc1234 Add the retry helper".to_owned()],
            ..Default::default()
        };
        let text = section(&state);
        assert!(text.contains("branch retry-helper (1 ahead of origin/retry-helper)"), "{text}");
        assert!(text.contains("changed, not staged 1 file: README.md"), "{text}");
        // The two sentences that keep the section honest: it is a reading from the start of the
        // session, and it is not an invitation to commit.
        assert!(text.contains("as the session opened") && text.contains("your own `git` output is the truth"), "{text}");
        assert!(text.contains("unless the person asks"), "{text}");
    }

    #[test]
    fn a_real_repository_is_described_from_its_own_files() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        git(&project, &["init", "-q", "-b", "main"]);
        git(&project, &["config", "user.email", "tau@example.invalid"]);
        git(&project, &["config", "user.name", "Tau"]);
        std::fs::write(project.join("README.md"), "# a project\n").unwrap();
        git(&project, &["add", "-A"]);
        git(&project, &["commit", "-qm", "The first commit"]);
        std::fs::write(project.join("draft.txt"), "unfinished\n").unwrap();
        std::fs::write(project.join("README.md"), "# a changed project\n").unwrap();

        let state = Git::default().repository(&project).unwrap().expect("this is a repository");
        assert_eq!(state.branch, "main");
        // The same answer the rest of Tau would print for this directory, on every platform:
        // Windows resolves to a verbatim path and `plain_path` takes the prefix back off.
        let canonical = tau_coding::fsutil::plain_path(&std::fs::canonicalize(&project).unwrap());
        assert_eq!(Path::new(&state.root), canonical.as_path(), "the root is the directory, spelled the way Tau spells it");
        assert_eq!(state.unstaged, ["README.md"]);
        assert_eq!(state.untracked, ["draft.txt"]);
        assert!(state.staged.is_empty(), "{state:?}");
        assert_eq!(state.commits.len(), 1);
        assert!(state.commits[0].ends_with(" The first commit"), "{:?}", state.commits);
        assert!(!state.empty);

        // `/git` says the same thing in the same words, so what the model was given is readable.
        let shown = describe(&project);
        assert!(shown.contains("branch main") && shown.contains("README.md") && shown.contains("draft.txt"), "{shown}");

        // A repository with nothing committed yet has no history to quote and says so instead of
        // failing: `git log` is the question that cannot be answered here.
        let fresh = root.path().join("fresh");
        std::fs::create_dir_all(&fresh).unwrap();
        git(&fresh, &["init", "-q", "-b", "main"]);
        let state = Git::default().repository(&fresh).unwrap().expect("an empty repository is still a repository");
        assert!(state.empty && state.commits.is_empty(), "{state:?}");
        assert!(state.lines().iter().any(|line| line.contains("no commits yet")), "{:?}", state.lines());

        // And a directory outside any repository is not an error, just nothing to say.
        let elsewhere = root.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        assert!(Git::default().repository(&elsewhere).unwrap().is_none());
        assert!(describe(&elsewhere).contains("not inside a Git repository"), "{}", describe(&elsewhere));
    }

    #[cfg(unix)]
    #[test]
    fn a_git_that_does_not_answer_is_stopped_rather_than_waited_for() {
        let root = tempfile::tempdir().unwrap();
        let slow = root.path().join("slow-git");
        std::fs::write(&slow, "#!/bin/sh\nsleep 30\n").unwrap();
        let mut permissions = std::fs::metadata(&slow).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
        std::fs::set_permissions(&slow, permissions).unwrap();

        // The bound is what keeps a session opening: without it, a Git waiting on a lock somebody
        // else left would hold up the whole program.
        let git = Git::asking(&slow, Duration::from_millis(50));
        let started = Instant::now();
        let problem = git.repository(root.path()).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(5), "the wait was not bounded: {:?}", started.elapsed());
        assert!(problem.contains("did not answer in 50 ms"), "{problem}");
    }

    #[test]
    fn a_machine_without_git_says_where_to_look_rather_than_failing() {
        let root = tempfile::tempdir().unwrap();
        let missing = Git::asking(root.path().join("no-such-git"), Duration::from_secs(1));
        let problem = missing.repository(root.path()).unwrap_err();
        assert!(problem.contains("could not be started") && problem.contains("PATH"), "{problem}");
        // The person asking gets the same sentence, because there is nothing else useful to say.
        let shown = describe_with(&missing, root.path());
        assert!(shown.contains("Is Git installed"), "{shown}");
    }

    #[test]
    fn a_word_that_is_not_a_question_is_taken_for_a_path() {
        // `/git README.md` means that file. Answering "unknown word" to a person who typed what
        // they meant is how a command stops being typed.
        assert_eq!(arguments(""), (Question::Status, vec![]));
        assert_eq!(arguments("diff"), (Question::Diff, vec![]));
        assert_eq!(arguments("diff src/main.rs"), (Question::Diff, vec!["src/main.rs".to_owned()]));
        // A name is not a question, so it is a path — and the question a path answers is the diff.
        assert_eq!(arguments("README.md"), (Question::Diff, vec!["README.md".to_owned()]));
        assert_eq!(arguments("src/a.rs src/b.rs"), (Question::Diff, vec!["src/a.rs".to_owned(), "src/b.rs".to_owned()]));
        assert_eq!(arguments("status"), (Question::Status, vec![]));
        assert_eq!(arguments("  diff   a.md   b.md "), (Question::Diff, vec!["a.md".to_owned(), "b.md".to_owned()]));
    }

    #[test]
    fn the_diff_shows_what_would_be_committed_and_what_is_only_written_down() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        git(&project, &["init", "-q", "-b", "main"]);
        git(&project, &["config", "user.email", "tau@example.invalid"]);
        git(&project, &["config", "user.name", "Tau"]);
        std::fs::write(project.join("notes.md"), "one\ntwo\n").unwrap();
        git(&project, &["add", "-A"]);
        git(&project, &["commit", "-qm", "Notes"]);

        // Nothing changed yet, and that is said instead of printing nothing.
        assert_eq!(diff(&project, &[]), "Nothing in this working tree differs from the last commit.");

        std::fs::write(project.join("notes.md"), "one\nTWO three\n").unwrap();
        std::fs::write(project.join("extra.md"), "new file\n").unwrap();
        let shown = diff(&project, &[]);
        // The changed file, with its lines: this is the answer the person cannot get from the
        // summary, which only names the file.
        assert!(shown.contains("Not staged:") && shown.contains("-two") && shown.contains("+TWO three"), "{shown}");
        // A file Git has never seen has no diff at all, and the summary is where it is named.
        assert!(!shown.contains("extra.md"), "an untracked file has no diff to print:\n{shown}");

        // One path narrows it, and a path with nothing changed in it says so by name.
        std::fs::write(project.join("other.md"), "x\n").unwrap();
        git(&project, &["add", "other.md"]);
        let shown = diff(&project, &["notes.md".to_owned()]);
        assert!(shown.contains("Not staged:") && shown.contains("TWO three"), "{shown}");
        assert!(!shown.contains("Staged:"), "the staged half belongs to other.md:\n{shown}");
        let shown = diff(&project, &["nothing.md".to_owned()]);
        assert_eq!(shown, "Nothing here differs from the last commit: nothing.md.");
    }

    #[test]
    fn a_long_diff_is_cut_and_says_that_it_was() {
        let text = (1..=600).map(|number| format!("line {number}")).collect::<Vec<_>>().join("\n");
        let shortened = cut(&text);
        assert!(shortened.lines().count() <= DIFF_LINES + 3, "{} lines", shortened.lines().count());
        assert!(shortened.contains("200 lines of this diff are not shown"), "{}", shortened.lines().last().unwrap());
        assert!(shortened.starts_with("line 1\nline 2"), "the beginning is what you read first");
        assert_eq!(cut("short"), "short", "an answer that fits is left alone");
    }

    /// Run Git in a directory, for the test repositories this builds.
    fn git(working: &Path, arguments: &[&str]) {
        let output = Command::new("git").args(arguments).current_dir(working).output().expect("git is needed for this test");
        assert!(output.status.success(), "git {arguments:?}: {}", String::from_utf8_lossy(&output.stderr));
    }
}
