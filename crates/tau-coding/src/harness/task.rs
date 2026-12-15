//! A task: the work one harness is judged on.
//!
//! The improvement pipeline compares harnesses by running them, and a comparison is only worth
//! anything if every side is given the same task. A task directory is that task, kept as files:
//!
//! ```text
//! task.md      the request, verbatim
//! source/      the material the work is done from (optional)
//! ```
//!
//! Nothing here judges the answer. There is no rubric, no expected output and no reference
//! solution in a task, because the setting this is built for has none: the pipeline reads what a
//! run did, not what it should have done.

use std::path::{Path, PathBuf};

use crate::harness::components::{HarnessError, copy_tree, shown};

/// The file the request is read from, and the directory the material is read from.
pub const TASK_FILE: &str = "task.md";
pub const SOURCE_DIRECTORY: &str = "source";

/// A task that cannot be used: no request, or a request with nothing in it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct TaskError(pub String);

/// One task, read from its directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    root: PathBuf,
    prompt: String,
    /// `source/`, when the task has one. Its contents are copied into every workspace, so each
    /// run starts from the same material.
    source: Option<PathBuf>,
    /// The files under `source/`, relative to it, with the bytes each one holds. The inventory is
    /// what tells a run's deliverables apart from the material it was given.
    inventory: Vec<(String, u64)>,
}

impl Task {
    /// Read `root/task.md`, and inventory `root/source/` when it is there. A task with an empty
    /// request is refused: the pipeline would run an agent against nothing and call the result
    /// evidence.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, TaskError> {
        let root = root.into();
        if !root.is_dir() {
            return Err(TaskError(format!("there is no task at {}", shown(&root))));
        }
        // D.2: no session is handed a directory containing a grader verdict, a rubric or a score. Checked
        // when the task is opened rather than when a workspace is staged, so it fails before a model is
        // asked anything and before a byte of the answer key has been copied six times into six run
        // directories.
        crate::harness::guard::refuse_grading_material("the task", &root).map_err(TaskError)?;
        let file = root.join(TASK_FILE);
        let raw = std::fs::read_to_string(&file).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => TaskError(format!("{} has no {TASK_FILE}, which is where a task's request lives", shown(&root))),
            _ => TaskError(format!("could not read {}: {error}", shown(&file))),
        })?;
        let prompt = raw.trim().to_owned();
        if prompt.is_empty() {
            return Err(TaskError(format!("{} is empty: a task has to ask for something", shown(&file))));
        }
        let source = {
            let directory = root.join(SOURCE_DIRECTORY);
            directory.is_dir().then_some(directory)
        };
        let inventory = match &source {
            Some(directory) => inventory(directory),
            None => Vec::new(),
        };
        Ok(Task { root, prompt, source, inventory })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The directory's name, which is how a run labels its records.
    pub fn label(&self) -> String {
        self.root.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_else(|| shown(&self.root))
    }

    /// The request, sent to the agent exactly as written. It is not a template: nothing in a task
    /// is substituted, because a task that changes between two runs compares two different things.
    pub fn prompt(&self) -> &str {
        &self.prompt
    }

    pub fn source(&self) -> Option<&Path> {
        self.source.as_deref()
    }

    /// The material the task came with, by path relative to `source/`.
    pub fn inventory(&self) -> &[(String, u64)] {
        &self.inventory
    }

    /// What the task is, in one line, for a record or a log. The first line of the request, with
    /// the rest left out — a task usually opens by saying what it wants.
    pub fn summary(&self) -> String {
        let line = self.prompt.lines().map(str::trim).find(|line| !line.is_empty() && !line.starts_with('#')).unwrap_or("");
        let line = if line.chars().count() > 100 { format!("{}…", line.chars().take(100).collect::<String>()) } else { line.to_owned() };
        if line.is_empty() { self.label() } else { line }
    }

    /// Copy the material into a workspace, so a run starts where the task says it starts. The
    /// copy is a fresh one for every execution: two harnesses that share a directory would see
    /// each other's deliverables, and the contrast would be about the order they ran in.
    pub fn stage(&self, workspace: &Path) -> Result<(), HarnessError> {
        match &self.source {
            Some(source) => {
                copy_tree(source, workspace).map_err(|error| HarnessError(format!("could not copy {} to {}: {error}", shown(source), shown(workspace))))
            }
            // A task with no material still needs a directory to work in.
            None => std::fs::create_dir_all(workspace).map_err(|error| HarnessError(format!("could not create {}: {error}", shown(workspace)))),
        }
    }
}

/// Every file under `directory`, by path relative to it, with its size. A task's material is text
/// and spreadsheets, not a build tree; anything above a megabyte is reported and left out of the
/// inventory rather than hashed into it.
fn inventory(directory: &Path) -> Vec<(String, u64)> {
    fn walk(root: &Path, directory: &Path, found: &mut Vec<(String, u64)>) {
        for entry in crate::resources::sorted_entries(directory) {
            if entry.is_dir() {
                walk(root, &entry, found);
                continue;
            }
            let relative = entry.strip_prefix(root).unwrap_or(&entry).display().to_string().replace('\\', "/");
            let bytes = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
            found.push((relative, bytes));
        }
    }
    let mut found = Vec::new();
    walk(directory, directory, &mut found);
    found.sort();
    found
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn task(root: &Path, prompt: &str, materials: &[(&str, &str)]) -> Task {
        fs::create_dir_all(root).unwrap();
        fs::write(root.join(TASK_FILE), prompt).unwrap();
        for (name, body) in materials {
            let path = root.join(SOURCE_DIRECTORY).join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, body).unwrap();
        }
        Task::open(root).unwrap()
    }

    #[test]
    fn a_task_holding_its_own_answer_key_is_not_opened() {
        // The guard at the door every run walks through. Refusing here, rather than when a workspace is
        // staged, means the key is never copied into six run directories and no session is ever asked a
        // question it has been handed the answer to.
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join(SOURCE_DIRECTORY)).unwrap();
        fs::write(root.path().join(TASK_FILE), "Add the totals to report.csv.\n").unwrap();
        fs::write(root.path().join(SOURCE_DIRECTORY).join("answer_key.csv"), "total,3\n").unwrap();

        let error = Task::open(root.path()).unwrap_err().to_string();
        assert!(error.contains("answer_key.csv"), "it names the file: {error}");
        assert!(error.contains(crate::harness::guard::ALLOW_ENV), "and the way out: {error}");

        // The same task without the key opens normally. The guard is about that file, not about the task,
        // and a refusal that outlives its cause would look like a bug in the tool.
        fs::remove_file(root.path().join(SOURCE_DIRECTORY).join("answer_key.csv")).unwrap();
        assert!(Task::open(root.path()).is_ok());
    }

    #[test]
    fn a_task_is_its_request_and_its_material() {
        let root = tempfile::tempdir().unwrap();
        let read = task(
            root.path(),
            "Add the missing totals to report.csv.\n\nUse the ledger as the source of truth.\n",
            &[("ledger.csv", "a,1\n"), ("notes.md", "# Notes\n")],
        );
        assert_eq!(read.label(), root.path().file_name().unwrap().to_string_lossy());
        assert!(read.prompt().starts_with("Add the missing totals"));
        assert_eq!(read.source().unwrap().file_name().unwrap().to_string_lossy(), "source");
        let names: Vec<&str> = read.inventory().iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["ledger.csv", "notes.md"]);
        assert_eq!(read.summary(), "Add the missing totals to report.csv.");
    }

    #[test]
    fn a_task_with_no_request_is_refused_because_it_cannot_be_run() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path()).unwrap();
        let missing = Task::open(root.path()).unwrap_err().0;
        assert!(missing.contains("has no task.md"), "{missing}");
        fs::write(root.path().join(TASK_FILE), "   \n").unwrap();
        let error = Task::open(root.path()).unwrap_err().0;
        assert!(error.contains("a task has to ask for something"), "{error}");
        assert!(Task::open(root.path().join("nowhere")).unwrap_err().0.contains("no task at"));
    }

    #[test]
    fn a_task_without_material_is_still_a_task() {
        let root = tempfile::tempdir().unwrap();
        let read = task(root.path(), "Explain what is in this directory.\n", &[]);
        assert!(read.source().is_none());
        assert!(read.inventory().is_empty());
        let workspace = root.path().join("work");
        read.stage(&workspace).unwrap();
        assert!(workspace.is_dir(), "a run still needs somewhere to work");
        assert!(workspace.read_dir().unwrap().next().is_none());
    }

    #[test]
    fn staging_copies_the_material_and_keeps_the_directories() {
        let root = tempfile::tempdir().unwrap();
        let read = task(root.path(), "Fix the totals.\n", &[("ledger.csv", "a,1\n"), ("nested/other.csv", "b,2\n")]);
        let workspace = root.path().join("work");
        read.stage(&workspace).unwrap();
        assert_eq!(fs::read_to_string(workspace.join("ledger.csv")).unwrap(), "a,1\n");
        assert_eq!(fs::read_to_string(workspace.join("nested/other.csv")).unwrap(), "b,2\n");
        // The task's own directory is untouched: the workspace is a copy, and the record of what
        // was asked has to survive the runs that answer it.
        assert!(!workspace.join(TASK_FILE).exists(), "the request goes to the agent, not into its working tree");
        assert!(read.root().join(TASK_FILE).is_file());
    }

    #[test]
    fn a_summary_stops_where_reading_more_would_not_help() {
        let root = tempfile::tempdir().unwrap();
        let long = format!("{}\n", "x".repeat(200));
        let read = task(root.path(), &long, &[]);
        assert_eq!(read.summary().chars().count(), 101, "cut at 100 characters plus the ellipsis");
        let headed = task(root.path(), "# Title\n\nThe ask is on the next line.\n", &[]);
        assert_eq!(headed.summary(), "The ask is on the next line.");
    }
}
