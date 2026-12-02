//! Project trust: whether files inside a project may shape the agent.
//!
//! Skills, prompt templates, themes, system prompt files and `AGENTS.md` instructions found in
//! a project are text the model will follow. Tau loads them only from a project the user has
//! approved. This guards what is *loaded*; it is not a sandbox for what the agent then does.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tau_ai::BoxFuture;

use crate::config::TrustDefault;
use crate::context_files::find_project_root;
use crate::fsutil::{FileLock, write_private_atomic};
use crate::paths::TauPaths;

pub const TRUST_VERSION: u32 = 1;
const MAX_SAMPLE_PATHS: usize = 12;
const INSTRUCTION_FILE_NAMES: [&str; 2] = ["AGENTS.md", "CLAUDE.md"];

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct TrustError(pub String);

/// A saved answer for one directory. It covers every project below that directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrustDecision {
    Trusted,
    Untrusted,
}

/// Where a resolution came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustSource {
    /// A command-line flag for this run.
    Override,
    /// The project has nothing that needs trust.
    Empty,
    /// A saved decision for the directory or one above it.
    Saved,
    /// The configured default, or "no" when nobody could be asked.
    Default,
    /// The user answered a prompt.
    Prompt,
    /// An extension's policy refused, and nobody was asked. A person's `--approve` outranks it.
    Policy,
}

impl TrustSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Override => "override",
            Self::Policy => "policy",
            Self::Empty => "empty",
            Self::Saved => "saved",
            Self::Default => "default",
            Self::Prompt => "prompt",
        }
    }
}

/// What the user can answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustChoice {
    /// Trust this directory and remember it.
    TrustExact,
    /// Trust the parent directory, and so every project in it, and remember it.
    TrustParent,
    /// Trust for this run only.
    TrustRun,
    /// Do not trust this directory, and remember it.
    DeclineExact,
    /// Do not trust for this run only.
    DeclineRun,
}

/// The project inputs that need trust, by category. Names and counts only: no content is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtectedResources {
    /// The canonical working directory.
    pub cwd: PathBuf,
    /// Categories that have at least one file, with their counts.
    pub counts: Vec<(&'static str, usize)>,
    pub sample_paths: Vec<PathBuf>,
}

impl ProtectedResources {
    pub fn is_empty(&self) -> bool {
        self.counts.is_empty()
    }

    pub fn total(&self) -> usize {
        self.counts.iter().map(|(_, count)| count).sum()
    }

    /// For example `skills=2, context=1`.
    pub fn describe(&self) -> String {
        if self.counts.is_empty() {
            return "none".to_owned();
        }
        self.counts.iter().map(|(category, count)| format!("{category}={count}")).collect::<Vec<_>>().join(", ")
    }
}

fn files_matching(directory: &Path, accept: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        // A directory that exists but cannot be listed still counts: something is there.
        return if directory.is_dir() { vec![directory.to_path_buf()] } else { Vec::new() };
    };
    let mut found: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).filter(|path| accept(path)).collect();
    found.sort();
    found
}

/// Whether a file is there. "Not there" is one answer and "cannot tell" is another, and the
/// second is an error: a trust file that cannot be reached may hold a "no".
fn is_there(path: &Path) -> std::io::Result<bool> {
    match std::fs::metadata(path) {
        Ok(_) => Ok(true),
        // Nothing of that name, or something on the way to it that is no directory.
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => Ok(false),
        Err(error) => Err(error),
    }
}

fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension().is_some_and(|found| found.eq_ignore_ascii_case(extension))
}

/// Find the project inputs of `cwd` that Tau would load if the project were trusted.
pub fn detect_protected_resources(paths: &TauPaths, cwd: &Path) -> ProtectedResources {
    // Resolved, and then plain: the decision is saved under this path and read back by name, and
    // the Python version that shares the file knows only the plain spelling.
    let cwd = crate::fsutil::plain_path(&cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf()));
    let project_dirs = [paths.project_tau_dir(&cwd), paths.project_agents_dir(&cwd)];
    let mut found: Vec<(&'static str, Vec<PathBuf>)> = Vec::new();

    let mut skills = Vec::new();
    let mut prompts = Vec::new();
    for directory in &project_dirs {
        // A skill is a directory with a SKILL.md, exactly as the loader sees it.
        skills.extend(files_matching(&directory.join("skills"), |path| path.join("SKILL.md").is_file()));
        prompts.extend(files_matching(&directory.join("prompts"), |path| has_extension(path, "md")));
    }
    found.push(("skills", skills));
    found.push(("prompts", prompts));
    found.push(("themes", files_matching(&project_dirs[0].join("themes"), |path| has_extension(path, "toml"))));
    let system_prompts = ["SYSTEM.md", "APPEND_SYSTEM.md"].iter().map(|name| project_dirs[0].join(name)).filter(|path| path.is_file());
    found.push(("system-prompts", system_prompts.collect()));

    let root = find_project_root(&cwd);
    let mut context: Vec<PathBuf> = Vec::new();
    let mut chain: Vec<&Path> = cwd.ancestors().take_while(|directory| directory.starts_with(&root)).collect();
    chain.reverse();
    for directory in chain.into_iter().chain(project_dirs.iter().map(PathBuf::as_path)) {
        context.extend(INSTRUCTION_FILE_NAMES.iter().map(|name| directory.join(name)).find(|path| path.is_file()));
    }
    found.push(("context", context));

    let counts = found.iter().filter(|(_, files)| !files.is_empty()).map(|(category, files)| (*category, files.len())).collect();
    let sample_paths = found.into_iter().flat_map(|(_, files)| files).take(MAX_SAMPLE_PATHS).collect();
    ProtectedResources { cwd, counts, sample_paths }
}

/// One line of `trust.json`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TrustEntry {
    path: PathBuf,
    decision: TrustDecision,
}

/// `trust.json` as it is stored. The format is the Python version's, so that a decision made
/// with either version holds in both. It is read strictly: a file that is not exactly this is
/// an error, because guessing here could turn into trust nobody gave.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TrustFile {
    version: u32,
    decisions: Vec<TrustEntry>,
}

/// The saved trust decisions, in `trust.json`.
#[derive(Debug, Clone)]
pub struct TrustStore {
    path: PathBuf,
}

impl TrustStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    fn error(&self, what: &str, error: impl std::fmt::Display) -> TrustError {
        TrustError(format!("Could not {what} the trust file {}: {error}", self.path.display()))
    }

    /// The spelling a path is kept in: the plain one, without the `\\?\\` prefix a canonicalized
    /// Windows path carries.
    ///
    /// A decision is saved for a directory, and the same directory has two spellings on Windows:
    /// `C:\\work\\project`, which is what the Python version writes and what a person sees in
    /// Explorer, and `\\\\?\\C:\\work\\project`, which is what `canonicalize` answers here. They are
    /// the same place to the system and different text to this file, so one spelling has to be the
    /// one kept. It is the plain one: the file is shared with the other version of Tau, and a
    /// verbatim prefix belongs to no tool but the one that made it.
    fn kept(&self, path: &Path) -> PathBuf {
        crate::fsutil::plain_path(path)
    }

    /// The lock file, by the name the Python version uses, so that the two take turns.
    fn lock_file(&self) -> PathBuf {
        self.path.with_extension("json.lock")
    }

    /// What the Python version leaves behind while it replaces the file. If it is still there,
    /// an update did not finish, and which state is the right one cannot be known.
    fn pending_file(&self) -> PathBuf {
        self.path.with_extension("json.pending")
    }

    /// Every saved decision. A missing file is no decisions; a damaged one is an error, never
    /// silent trust.
    ///
    /// The file is read under its lock, as the Python version reads it. That version writes
    /// its recovery file on every save and removes it before it lets go of the lock, so a
    /// recovery file seen under the lock is one that was really left behind.
    pub fn read(&self) -> Result<BTreeMap<PathBuf, TrustDecision>, TrustError> {
        // Nothing there, and nobody in the middle of making it: no decisions, and no reason
        // to create a directory and a lock file just to find that out.
        let there = |path: &Path| is_there(path).map_err(|error| self.error("read", error));
        if !there(&self.path)? && !there(&self.pending_file())? {
            return Ok(BTreeMap::new());
        }
        let _lock = FileLock::acquire_at(&self.lock_file()).map_err(|error| self.error("lock", error))?;
        self.read_unlocked()
    }

    fn read_unlocked(&self) -> Result<BTreeMap<PathBuf, TrustDecision>, TrustError> {
        let pending = self.pending_file();
        if is_there(&pending).map_err(|error| self.error("read", error))? {
            return Err(self.error("read", format!("an update of it did not finish; {} is left over and has to be looked at first", pending.display())));
        }
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(error) => return Err(self.error("read", error)),
        };
        let file: TrustFile = serde_json::from_str(&text).map_err(|error| self.error("read", error))?;
        if file.version != TRUST_VERSION {
            return Err(self.error("read", format!("it has version {}, and this Tau reads version {TRUST_VERSION}", file.version)));
        }
        let mut decisions = BTreeMap::new();
        for entry in file.decisions {
            if !entry.path.is_absolute() {
                return Err(self.error("read", format!("{} is not an absolute path", entry.path.display())));
            }
            let path = self.kept(&entry.path);
            if decisions.insert(path, entry.decision).is_some() {
                return Err(self.error("read", format!("{} is listed twice", entry.path.display())));
            }
        }
        Ok(decisions)
    }

    /// The decision for `cwd` or the nearest directory above it.
    pub fn nearest(&self, cwd: &Path) -> Result<Option<(PathBuf, TrustDecision)>, TrustError> {
        let decisions = self.read()?;
        let cwd = self.kept(cwd);
        Ok(cwd.ancestors().find_map(|directory| decisions.get(directory).map(|decision| (directory.to_path_buf(), *decision))))
    }

    fn update<T>(&self, change: impl FnOnce(&mut BTreeMap<PathBuf, TrustDecision>) -> T) -> Result<T, TrustError> {
        let _lock = FileLock::acquire_at(&self.lock_file()).map_err(|error| self.error("lock", error))?;
        let mut projects = self.read_unlocked()?;
        let result = change(&mut projects);
        let mut decisions: Vec<TrustEntry> = projects.into_iter().map(|(path, decision)| TrustEntry { path, decision }).collect();
        // Written plain, whatever the caller had in hand.
        for entry in &mut decisions {
            entry.path = self.kept(&entry.path);
        }
        // The order the Python version writes: by the path as text.
        decisions.sort_by(|a, b| a.path.to_string_lossy().cmp(&b.path.to_string_lossy()));
        let mut text = serde_json::to_string_pretty(&TrustFile { version: TRUST_VERSION, decisions }).map_err(|error| self.error("write", error))?;
        text.push('\n');
        write_private_atomic(&self.path, text.as_bytes()).map_err(|error| self.error("write", error))?;
        Ok(result)
    }

    pub fn set(&self, path: &Path, decision: TrustDecision) -> Result<(), TrustError> {
        let path = self.kept(path);
        self.update(move |projects| {
            projects.insert(path, decision);
        })
    }

    /// Trust the parent of `cwd`; a decision saved for `cwd` itself is dropped as redundant.
    pub fn trust_parent(&self, cwd: &Path) -> Result<PathBuf, TrustError> {
        let cwd = self.kept(cwd);
        let parent = cwd.parent().unwrap_or(&cwd).to_path_buf();
        self.update(|projects| {
            projects.remove(&cwd);
            projects.insert(parent.clone(), TrustDecision::Trusted);
        })?;
        Ok(parent)
    }

    /// Remove the decision saved for exactly `path`. Returns whether there was one.
    pub fn remove(&self, path: &Path) -> Result<bool, TrustError> {
        let path = self.kept(path);
        self.update(|projects| projects.remove(&path).is_some())
    }

    /// Remove the decision saved for `cwd`, and say what is true afterwards: a decision saved
    /// for a directory above it is not touched, and goes on deciding for this one.
    pub fn forget(&self, cwd: &Path) -> Result<String, TrustError> {
        let removed = self.remove(cwd)?;
        let mut said = match removed {
            true => format!("The saved decision for {} was removed.", cwd.display()),
            false => format!("No decision was saved for {} itself.", cwd.display()),
        };
        if let Some((above, decision)) = self.nearest(cwd)? {
            let state = if decision == TrustDecision::Trusted { "trusted" } else { "not trusted" };
            said.push_str(&format!(
                " The decision saved for {above} still applies, so this project is {state}. To remove that one too: tau trust forget --cwd {above}",
                above = above.display()
            ));
        }
        Ok(said)
    }
}

/// The outcome for one working directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustResolution {
    pub trusted: bool,
    pub source: TrustSource,
    /// The directory whose saved decision applies, or that this resolution saved.
    pub saved_path: Option<PathBuf>,
    pub diagnostics: Vec<String>,
    /// Whether the project had anything that needs trust.
    pub had_candidates: bool,
    /// The user closed the prompt without answering.
    pub cancelled: bool,
}

/// What a frontend shows when it asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustRequest {
    pub cwd: PathBuf,
    pub resources: ProtectedResources,
}

/// A frontend that can ask the user. `None` means the prompt was dismissed.
pub trait TrustPrompt: Send + Sync {
    fn ask<'a>(&'a self, request: &'a TrustRequest) -> BoxFuture<'a, Option<TrustChoice>>;
}

/// A rule an extension applies to project trust.
///
/// An extension may **refuse**, and that is all. Returning a `TrustChoice` that grants trust is
/// ignored: the point of the guard is that project files are loaded because a person said so, and a
/// dependency three levels down deciding otherwise would make the prompt decorative. Tightening is
/// safe to delegate; loosening is not.
///
/// It runs after the saved decision and before anybody is asked, so a policy that refuses saves
/// nothing and says why. `--approve` outranks it, because that flag is a person speaking.
pub trait TrustPolicy: Send + Sync {
    /// `None` means no opinion; the question goes on to the next policy, or to the person.
    fn decide(&self, request: &TrustRequest) -> Option<TrustChoice>;
}

impl<F: Fn(&TrustRequest) -> Option<TrustChoice> + Send + Sync> TrustPolicy for F {
    fn decide(&self, request: &TrustRequest) -> Option<TrustChoice> {
        self(request)
    }
}

/// The policies of every extension that registered one, in the order they were loaded.
#[derive(Default, Clone)]
pub struct TrustPolicies(pub Vec<(String, std::sync::Arc<dyn TrustPolicy>)>);

impl std::fmt::Debug for TrustPolicies {
    /// Which extensions have a rule, not what the rule is: the policies are closures, and a
    /// diagnosis wants the names anyway.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("TrustPolicies").field("extensions", &self.0.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>()).finish()
    }
}

impl TrustPolicies {
    /// The first refusal, with the name of the extension that made it.
    pub fn refuse(&self, request: &TrustRequest) -> Option<(String, TrustChoice)> {
        self.0.iter().find_map(|(name, policy)| {
            // A policy that panics has no opinion; the run must not die in someone else's rule.
            let choice = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| policy.decide(request))).ok().flatten()?;
            match choice {
                TrustChoice::DeclineExact | TrustChoice::DeclineRun => Some((name.clone(), choice)),
                TrustChoice::TrustExact | TrustChoice::TrustParent | TrustChoice::TrustRun => {
                    // Ignored on purpose, and reported: silence here would make a broken extension
                    // look like it had been obeyed.
                    None
                }
            }
        })
    }
}

/// How to resolve trust for one run.
#[derive(Default, Clone, Copy)]
pub struct TrustOptions<'a> {
    /// What was decided for this run only (`--approve`, `--no-approve`, or an answer of
    /// that kind): it comes first, and saves nothing.
    pub override_decision: Option<bool>,
    pub default: TrustDefault,
    /// Extensions that want to refuse. Consulted before a person is asked.
    pub policies: Option<&'a TrustPolicies>,
    /// Present when a person can be asked.
    pub prompt: Option<&'a dyn TrustPrompt>,
}

impl std::fmt::Debug for TrustOptions<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TrustOptions")
            .field("override_decision", &self.override_decision)
            .field("default", &self.default)
            .field("prompt", &self.prompt.is_some())
            .finish()
    }
}

/// Decide whether the project inputs of `cwd` may be loaded.
///
/// Order: a decision for this run, nothing to protect, a saved decision (nearest directory
/// wins), the configured default, then a prompt. Without anyone to ask the answer is no. A
/// trust file that cannot be read never results in trust, and nobody is asked then either:
/// the file may hold a "no" for this project that an answer would put itself over.
pub async fn resolve_trust(paths: &TauPaths, store: &TrustStore, cwd: &Path, options: TrustOptions<'_>) -> (ProtectedResources, TrustResolution) {
    let resources = detect_protected_resources(paths, cwd);
    let had_candidates = !resources.is_empty();
    let resolution =
        |trusted: bool, source: TrustSource| TrustResolution { trusted, source, saved_path: None, diagnostics: Vec::new(), had_candidates, cancelled: false };
    if let Some(trusted) = options.override_decision {
        return (resources, resolution(trusted, TrustSource::Override));
    }
    if !had_candidates {
        return (resources, resolution(true, TrustSource::Empty));
    }
    let mut diagnostics = Vec::new();
    let saved = store.nearest(&resources.cwd).unwrap_or_else(|error| {
        diagnostics.push(error.0);
        None
    });
    if !diagnostics.is_empty() {
        diagnostics.push("Until the trust file can be read, this project's own files are not loaded. --approve loads them for one run.".to_owned());
        return (resources, TrustResolution { diagnostics, ..resolution(false, TrustSource::Default) });
    }
    if let Some((path, decision)) = saved {
        let result = TrustResolution { saved_path: Some(path), ..resolution(decision == TrustDecision::Trusted, TrustSource::Saved) };
        return (resources, result);
    }
    // An extension's rule comes before a person is asked, because there is no point asking somebody
    // to decide something a loaded extension has already refused. It never *saves*: a policy that
    // wrote the trust file would make a dependency's opinion persistent, and the next run would not
    // ask either. So the refusal is for this run, and `--approve` outranks it -- that flag is a
    // person speaking, and this guard exists to inform them rather than to overrule them.
    if let Some(policies) = options.policies.filter(|policies| !policies.0.is_empty()) {
        let request = TrustRequest { cwd: resources.cwd.clone(), resources: resources.clone() };
        if let Some((name, choice)) = policies.refuse(&request) {
            // A policy asked to remember; that is not its to ask. The sentence says both what
            // happened and what did not, because "declined" alone would leave a person looking for
            // the entry in the trust file that was never written.
            let wanted = match choice {
                TrustChoice::DeclineExact => ", and a policy cannot remember a decision -- that is a person's to make",
                _ => "",
            };
            diagnostics.push(format!(
                "The extension `{name}` declined to load this project's files for this run{wanted}. Nothing was saved. `--approve` overrides a policy for one run, and /trust yes overrides it for good."
            ));
            return (resources, TrustResolution { diagnostics, ..resolution(false, TrustSource::Policy) });
        }
    }
    let (prompt, default) = (options.prompt, options.default);
    let Some(prompt) = prompt.filter(|_| default == TrustDefault::Ask) else {
        return (resources, TrustResolution { diagnostics, ..resolution(default == TrustDefault::Always, TrustSource::Default) });
    };

    let request = TrustRequest { cwd: resources.cwd.clone(), resources: resources.clone() };
    let choice = prompt.ask(&request).await;
    let mut trusted = matches!(choice, Some(TrustChoice::TrustExact | TrustChoice::TrustParent | TrustChoice::TrustRun));
    let saved: Result<Option<PathBuf>, TrustError> = match choice {
        Some(TrustChoice::TrustExact) => store.set(&resources.cwd, TrustDecision::Trusted).map(|()| Some(resources.cwd.clone())),
        Some(TrustChoice::TrustParent) => store.trust_parent(&resources.cwd).map(Some),
        Some(TrustChoice::DeclineExact) => store.set(&resources.cwd, TrustDecision::Untrusted).map(|()| Some(resources.cwd.clone())),
        Some(TrustChoice::TrustRun | TrustChoice::DeclineRun) | None => Ok(None),
    };
    let saved_path = saved.unwrap_or_else(|error| {
        // A decision that could not be saved is not applied either: the next run asks again.
        diagnostics.push(error.0);
        trusted = false;
        None
    });
    let result = TrustResolution { saved_path, diagnostics, cancelled: choice.is_none(), ..resolution(trusted, TrustSource::Prompt) };
    (resources, result)
}

/// One line that says what was decided and why, without quoting any project content.
pub fn format_trust_diagnostic(resources: &ProtectedResources, resolution: &TrustResolution) -> String {
    let scope = resolution.saved_path.as_ref().map(|path| format!(" via {}", path.display())).unwrap_or_default();
    format!(
        "Project inputs for {}: {} (source={}{scope}; {}). Project trust is an input-loading guard, not a sandbox.",
        resources.cwd.display(),
        if resolution.trusted { "trusted" } else { "untrusted" },
        resolution.source.as_str(),
        resources.describe(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Answer(Option<TrustChoice>, Mutex<usize>);

    impl TrustPrompt for Answer {
        fn ask<'a>(&'a self, _request: &'a TrustRequest) -> BoxFuture<'a, Option<TrustChoice>> {
            *self.1.lock().unwrap() += 1;
            Box::pin(async move { self.0 })
        }
    }

    fn answer(choice: Option<TrustChoice>) -> Answer {
        Answer(choice, Mutex::new(0))
    }

    struct Fixture {
        _root: tempfile::TempDir,
        paths: TauPaths,
        store: TrustStore,
        project: PathBuf,
    }

    fn fixture() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        // Plain, as the store keeps it. See `TrustStore::kept`.
        let base = crate::fsutil::plain_path(&root.path().canonicalize().unwrap());
        let paths = TauPaths::new(base.join("home/.tau"), base.join("home/.agents"));
        // Joined part by part, not "work/project". On Windows a forward slash inside `join` stays
        // in the path's text, and this path is *written* to trust.json and sorted as text beside
        // paths written natively — `work/project` sorts before `work\a-new-one`, because `/` is a
        // lower byte than `\`. The order in that file is part of the shared format, so a mixed
        // spelling here is a different file.
        let project = base.join("work").join("project");
        std::fs::create_dir_all(project.join(".git")).unwrap();
        let store = TrustStore::new(paths.trust_file());
        Fixture { _root: root, paths, store, project }
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn ask(prompt: &Answer) -> TrustOptions<'_> {
        TrustOptions { prompt: Some(prompt), ..TrustOptions::default() }
    }

    #[tokio::test]
    async fn a_project_without_inputs_needs_no_decision() {
        let fixture = fixture();
        let prompt = answer(Some(TrustChoice::DeclineRun));
        let (resources, resolution) = resolve_trust(&fixture.paths, &fixture.store, &fixture.project, ask(&prompt)).await;
        assert!(resources.is_empty());
        assert!(resolution.trusted);
        assert_eq!(resolution.source, TrustSource::Empty);
        assert_eq!(*prompt.1.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn inputs_are_counted_by_category_without_reading_them() {
        let fixture = fixture();
        write(&fixture.project.join("AGENTS.md"), "rules");
        write(&fixture.project.join(".tau/skills/review/SKILL.md"), "skill");
        write(&fixture.project.join(".agents/skills/lint/SKILL.md"), "skill");
        write(&fixture.project.join(".agents/skills/loose-note.md"), "not a skill");
        write(&fixture.project.join(".tau/prompts/fix.md"), "prompt");
        write(&fixture.project.join(".tau/SYSTEM.md"), "system");
        let resources = detect_protected_resources(&fixture.paths, &fixture.project);
        assert_eq!(resources.counts, [("skills", 2), ("prompts", 1), ("system-prompts", 1), ("context", 1)]);
        assert_eq!(resources.describe(), "skills=2, prompts=1, system-prompts=1, context=1");
        assert_eq!(resources.total(), 5);
    }

    #[tokio::test]
    async fn an_answer_is_saved_and_reused_for_directories_below() {
        let fixture = fixture();
        write(&fixture.project.join("AGENTS.md"), "rules");
        let prompt = answer(Some(TrustChoice::TrustExact));
        let (_, resolution) = resolve_trust(&fixture.paths, &fixture.store, &fixture.project, ask(&prompt)).await;
        assert!(resolution.trusted);
        assert_eq!(resolution.source, TrustSource::Prompt);
        assert_eq!(resolution.saved_path.as_deref(), Some(fixture.project.as_path()));

        let nested = fixture.project.join("crates").join("core");
        write(&nested.join("AGENTS.md"), "nested rules");
        let (resources, resolution) = resolve_trust(&fixture.paths, &fixture.store, &nested, ask(&prompt)).await;
        assert!(resolution.trusted);
        assert_eq!(resolution.source, TrustSource::Saved);
        assert_eq!(resources.counts, [("context", 2)]);
        assert_eq!(*prompt.1.lock().unwrap(), 1);
        assert!(format_trust_diagnostic(&resources, &resolution).contains("trusted (source=saved via "));
    }

    #[tokio::test]
    async fn trusting_the_parent_covers_sibling_projects() {
        let fixture = fixture();
        write(&fixture.project.join("AGENTS.md"), "rules");
        let prompt = answer(Some(TrustChoice::TrustParent));
        let (_, resolution) = resolve_trust(&fixture.paths, &fixture.store, &fixture.project, ask(&prompt)).await;
        assert_eq!(resolution.saved_path.as_deref(), fixture.project.parent());
        let sibling = fixture.project.parent().unwrap().join("other");
        write(&sibling.join("CLAUDE.md"), "rules");
        let (_, resolution) = resolve_trust(&fixture.paths, &fixture.store, &sibling, TrustOptions::default()).await;
        assert!(resolution.trusted);
    }

    #[tokio::test]
    async fn nobody_to_ask_means_no_and_flags_decide_one_run() {
        let fixture = fixture();
        write(&fixture.project.join("AGENTS.md"), "rules");
        let (_, resolution) = resolve_trust(&fixture.paths, &fixture.store, &fixture.project, TrustOptions::default()).await;
        assert!(!resolution.trusted);
        assert_eq!(resolution.source, TrustSource::Default);

        let always = TrustOptions { default: TrustDefault::Always, ..TrustOptions::default() };
        assert!(resolve_trust(&fixture.paths, &fixture.store, &fixture.project, always).await.1.trusted);
        let flag = TrustOptions { override_decision: Some(true), ..TrustOptions::default() };
        let (_, resolution) = resolve_trust(&fixture.paths, &fixture.store, &fixture.project, flag).await;
        assert!(resolution.trusted);
        assert_eq!(resolution.source, TrustSource::Override);
        assert!(fixture.store.read().unwrap().is_empty());

        let dismissed = answer(None);
        let (_, resolution) = resolve_trust(&fixture.paths, &fixture.store, &fixture.project, ask(&dismissed)).await;
        assert!(!resolution.trusted && resolution.cancelled);
    }

    #[tokio::test]
    async fn a_saved_decision_is_kept_in_the_spelling_the_store_looks_up() {
        let fixture = fixture();
        fixture.store.set(&fixture.project, TrustDecision::Trusted).unwrap();
        let value: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(fixture.paths.trust_file()).unwrap()).unwrap();
        let kept = value["decisions"][0]["path"].as_str().unwrap();
        assert_eq!(
            Path::new(kept),
            crate::fsutil::plain_path(&fixture.project),
            "the file holds the same spelling the store compares with, not one it can never match"
        );
        assert_eq!(fixture.store.nearest(&fixture.project).unwrap().map(|(path, _)| path), Some(Path::new(kept).to_path_buf()));

        // A path has two spellings on Windows, and this version reads a canonicalized one: the
        // plain spelling is what the store keeps, so the other name of the same directory has to
        // find the same decision. Built from the plain one, because a temporary directory is
        // already resolved here and a resolved path on Windows carries the prefix — adding it to
        // a path that has it makes a name for nothing.
        //
        // This is written as an `if` rather than a `#[cfg(windows)]` block on purpose. A block
        // that only compiles on Windows is a block nobody reads until a Windows runner does, and
        // this one arrived with two bugs in it. Everywhere else `verbatim` is the path it already
        // was, and the two lines are the same checks as those above.
        let plain = crate::fsutil::plain_path(&fixture.project);
        // An escaped string, not a raw one: the prefix is `\\?\\` and a raw string cannot end in a
        // backslash. The line below is what proves it — `plain_path` strips that prefix and no
        // other, so a wrong spelling here is an unequal path there.
        let verbatim = if cfg!(windows) { format!("\\\\?\\{}", plain.display()) } else { plain.display().to_string() };
        assert_eq!(crate::fsutil::plain_path(Path::new(&verbatim)), plain, "{verbatim} is the same place");
        assert!(fixture.store.nearest(Path::new(&verbatim)).unwrap().is_some(), "{verbatim} is still trusted");
    }

    #[tokio::test]
    async fn decisions_are_shared_with_the_python_version() {
        let fixture = fixture();
        write(&fixture.project.join("AGENTS.md"), "rules");
        let work = fixture.project.parent().unwrap().to_path_buf();
        // What the Python version writes: this layout, with `json.dumps` escaping the paths.
        // Building the text by hand with `display()` inside a `\"...\"` produced a file whose
        // Windows paths (`C:\Users\...`) are not valid JSON strings, so the test passed only
        // where a path has no backslash in it.
        let python = format!(
            "{{\n  \"version\": 1,\n  \"decisions\": [\n    {{\n      \"path\": {},\n      \"decision\": \"untrusted\"\n    }},\n    {{\n      \"path\": {},\n      \"decision\": \"trusted\"\n    }}\n  ]\n}}\n",
            serde_json::to_string(&work.join("declined").to_string_lossy().into_owned()).unwrap(),
            serde_json::to_string(&fixture.project.to_string_lossy().into_owned()).unwrap(),
        );
        write(&fixture.paths.trust_file(), &python);
        let (_, resolution) = resolve_trust(&fixture.paths, &fixture.store, &fixture.project, TrustOptions::default()).await;
        assert!(resolution.trusted);
        assert_eq!(resolution.source, TrustSource::Saved);

        // A decision made here is added in the same format and the same order.
        fixture.store.set(&work.join("a-new-one"), TrustDecision::Trusted).unwrap();
        let text = std::fs::read_to_string(fixture.paths.trust_file()).unwrap();
        assert!(
            text.starts_with("{\n  \"version\": 1,\n  \"decisions\": [\n    {\n      \"path\": \"")
                && text.ends_with("\"decision\": \"trusted\"\n    }\n  ]\n}\n"),
            "{text}"
        );
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        let listed: Vec<(&str, &str)> =
            value["decisions"].as_array().unwrap().iter().map(|entry| (entry["path"].as_str().unwrap(), entry["decision"].as_str().unwrap())).collect();
        // Which projects the decisions name, in the order they were written. The last component
        // is spelled with either separator, because this file is written by whichever platform
        // is running the test.
        let names: Vec<(&str, &str)> = listed.iter().map(|(path, decision)| (path.rsplit(['/', '\\']).next().unwrap(), *decision)).collect();
        assert_eq!(names, [("a-new-one", "trusted"), ("declined", "untrusted"), ("project", "trusted")]);
        assert!(fixture.paths.trust_file().with_extension("json.lock").is_file(), "the lock file is the one the Python version locks");

        // An update the Python version did not finish: nothing is trusted until someone looks.
        let pending = fixture.paths.trust_file().with_extension("json.pending");
        write(&pending, "present\n{}");
        let (_, resolution) = resolve_trust(&fixture.paths, &fixture.store, &fixture.project, TrustOptions::default()).await;
        assert!(!resolution.trusted);
        assert!(resolution.diagnostics[0].contains("did not finish"), "{:?}", resolution.diagnostics);
        std::fs::remove_file(&pending).unwrap();

        // Another shape is an error, not a guess, and it is not replaced.
        let other = "{\"version\": 1, \"projects\": {}}";
        write(&fixture.paths.trust_file(), other);
        assert!(fixture.store.read().is_err());
        assert!(fixture.store.set(&work, TrustDecision::Trusted).is_err());
        assert_eq!(std::fs::read_to_string(fixture.paths.trust_file()).unwrap(), other);
    }

    #[tokio::test]
    async fn a_damaged_trust_file_never_grants_trust() {
        let fixture = fixture();
        write(&fixture.project.join("AGENTS.md"), "rules");
        write(&fixture.paths.trust_file(), "{not json");
        let always = TrustOptions { default: TrustDefault::Always, ..TrustOptions::default() };
        let (_, resolution) = resolve_trust(&fixture.paths, &fixture.store, &fixture.project, always).await;
        assert!(!resolution.trusted);
        assert_eq!(resolution.diagnostics.len(), 2, "what is wrong with the file, and what that means");
        // Nobody is asked either: an answer for this run would go over a decision that cannot be seen.
        for choice in [TrustChoice::TrustExact, TrustChoice::TrustRun] {
            let prompt = answer(Some(choice));
            let (_, resolution) = resolve_trust(&fixture.paths, &fixture.store, &fixture.project, ask(&prompt)).await;
            assert!(!resolution.trusted);
            assert_eq!(*prompt.1.lock().unwrap(), 0, "the question was not put");
        }
        // The user can still decide for one run, knowingly.
        let flag = TrustOptions { override_decision: Some(true), ..TrustOptions::default() };
        assert!(resolve_trust(&fixture.paths, &fixture.store, &fixture.project, flag).await.1.trusted);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_trust_file_that_cannot_be_reached_is_not_taken_for_no_file() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = fixture();
        write(&fixture.project.join("AGENTS.md"), "rules");
        fixture.store.set(&fixture.project, TrustDecision::Untrusted).unwrap();
        // The Tau home can no longer be entered, so nobody can tell what the file says.
        let home = fixture.paths.home.clone();
        let enter = |mode: u32| std::fs::set_permissions(&home, std::fs::Permissions::from_mode(mode)).unwrap();
        enter(0o000);
        if std::fs::metadata(fixture.paths.trust_file()).is_ok() {
            // Whoever runs this may enter every directory (root). Nothing to see here then.
            return enter(0o700);
        }
        let read = fixture.store.read();
        let always = TrustOptions { default: TrustDefault::Always, ..TrustOptions::default() };
        let (_, by_default) = resolve_trust(&fixture.paths, &fixture.store, &fixture.project, always).await;
        let prompt = answer(Some(TrustChoice::TrustRun));
        let (_, asked) = resolve_trust(&fixture.paths, &fixture.store, &fixture.project, ask(&prompt)).await;
        enter(0o700);
        assert!(read.is_err(), "not the same as a file that is not there");
        assert!(!by_default.trusted && !asked.trusted);
        assert_eq!(*prompt.1.lock().unwrap(), 0, "the question was not put: the file may hold a no, and it does");
        assert_eq!(by_default.diagnostics.len(), 2, "{:?}", by_default.diagnostics);
    }

    #[tokio::test]
    async fn a_decision_that_could_not_be_saved_is_not_applied() {
        let fixture = fixture();
        write(&fixture.project.join("AGENTS.md"), "rules");
        // The home is a file, so nothing can be saved in it; there is nothing to read either.
        write(fixture.paths.home.parent().unwrap(), "");
        let prompt = answer(Some(TrustChoice::TrustExact));
        let (_, resolution) = resolve_trust(&fixture.paths, &fixture.store, &fixture.project, ask(&prompt)).await;
        assert_eq!(*prompt.1.lock().unwrap(), 1);
        assert!(!resolution.trusted && resolution.saved_path.is_none());
        assert_eq!(resolution.diagnostics.len(), 1);
    }

    #[tokio::test]
    async fn forgetting_says_what_still_applies() {
        let fixture = fixture();
        let work = fixture.project.parent().unwrap().to_path_buf();
        fixture.store.set(&work, TrustDecision::Untrusted).unwrap();
        fixture.store.set(&fixture.project, TrustDecision::Trusted).unwrap();
        let said = fixture.store.forget(&fixture.project).unwrap();
        assert!(
            said.starts_with(&format!(
                "The saved decision for {} was removed. The decision saved for {} still applies",
                fixture.project.display(),
                work.display()
            )),
            "{said}"
        );
        assert!(said.contains("this project is not trusted"), "{said}");
        let again = fixture.store.forget(&fixture.project).unwrap();
        assert!(again.starts_with(&format!("No decision was saved for {} itself.", fixture.project.display())), "{again}");
        assert_eq!(fixture.store.forget(&work).unwrap(), format!("The saved decision for {} was removed.", work.display()));
        assert!(fixture.store.read().unwrap().is_empty());
    }

    /// The read blocks on the lock, so it runs on a thread of its own.
    #[test]
    fn a_save_by_the_python_version_in_flight_is_waited_for_not_mistaken_for_damage() {
        let fixture = fixture();
        fixture.store.set(&fixture.project, TrustDecision::Trusted).unwrap();
        // The Python version in the middle of a save: it holds the lock, and its recovery file is there.
        let lock = FileLock::acquire_at(&fixture.paths.trust_file().with_extension("json.lock")).unwrap();
        let pending = fixture.paths.trust_file().with_extension("json.pending");
        write(&pending, "present\n{}");
        let (store, project) = (fixture.store.clone(), fixture.project.clone());
        let reading = std::thread::spawn(move || store.nearest(&project));
        std::thread::sleep(std::time::Duration::from_millis(150));
        assert!(!reading.is_finished(), "the read waits for the save");
        // The save completes: the recovery file goes, then the lock.
        std::fs::remove_file(&pending).unwrap();
        drop(lock);
        let found = reading.join().unwrap().unwrap();
        assert_eq!(found.map(|(_, decision)| decision), Some(TrustDecision::Trusted));
    }
}
