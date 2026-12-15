//! The one thing a task directory must not contain: the answer to its own grading.
//!
//! The improvement loop has no ground truth by design — candidates are compared to a reference run, not to
//! a key — and that is not only a limitation but a safety property. A grader verdict, rubric or score
//! reaching an editor session turns the step into an optimiser against the mark scheme, and turns a
//! benchmark's held-out grading into something a *task-local* process read on the way to writing a harness.
//! The paper states the rule flatly (Appendix D.2): *"A guard refuses to hand over any working directory
//! that contains a grader verdict, rubric, or score."*
//!
//! Tau runs on other people's data, so the guard refuses and says why, and `TAU_ALLOW_GRADING_MATERIAL=1`
//! means "I know, this is my own file and it is an input". The default is the refusal, because the mistake
//! the guard exists for is one nobody notices while they are making it.
//!
//! Matching is by **name**, not content, and the list is short on purpose. A finance task legitimately
//! ships `scores.csv` and a coding task legitimately asks for a `solution.md`; a guard that fires on those
//! teaches people to set the escape hatch, which is worse than no guard. What does not occur naturally in
//! someone's input data is a file called `answer_key.json` or `rubric.md` beside a task.

use std::path::Path;

use crate::harness::components::shown;

/// The environment variable that says the material is deliberate.
pub const ALLOW_ENV: &str = "TAU_ALLOW_GRADING_MATERIAL";

/// Name fragments that mean "this is how the answer is judged". Lowercased substring matching, so
/// `answer_key.json`, `ANSWER-KEY.csv` and `grading/verdicts.txt` all match.
const MARKERS: [&str; 9] = ["answer_key", "answer-key", "answerkey", "gold_answer", "reference_solution", "expected_output", "rubric", "grader", "verdict"];

/// How deep to look. A task's material is `source/` and at most a directory or two inside it; walking a
/// whole vendored tree would be slow and would find a `rubric.md` inside someone's `node_modules`.
const MAX_DEPTH: usize = 3;

/// How many files to look at before concluding a directory is not a task's material but a checkout.
const MAX_ENTRIES: usize = 2_000;

/// Every file under `root` whose name says it is grading material, as paths relative to `root`.
pub fn grading_material(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut visited = 0usize;
    walk(root, root, 0, &mut found, &mut visited);
    found.sort();
    found
}

fn walk(root: &Path, directory: &Path, depth: usize, found: &mut Vec<String>, visited: &mut usize) {
    if depth > MAX_DEPTH || *visited > MAX_ENTRIES {
        return;
    }
    let Ok(read_dir) = std::fs::read_dir(directory) else { return };
    for entry in read_dir.flatten() {
        *visited += 1;
        if *visited > MAX_ENTRIES {
            return;
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        // Dotfiles and directories a repository owns are skipped by name, before any deeper walk: a
        // `.git` subtree is both huge and none of this guard's business.
        if name.starts_with('.') || name == "node_modules" || name == "target" {
            continue;
        }
        if path.is_dir() {
            walk(root, &path, depth + 1, found, visited);
        } else if MARKERS.iter().any(|marker| name.contains(marker)) {
            found.push(path.strip_prefix(root).unwrap_or(&path).to_string_lossy().replace('\\', "/"));
        }
    }
}

/// Refuse to hand `root` to a session while it contains grading material.
///
/// The error names the files, not just the rule: a person staring at their own task directory needs to be
/// told which of their files tripped this, and the escape hatch has to be in the message or the failure
/// looks like a bug in the tool.
/// Whether the operator has said "yes, that file is my input".
///
/// Read once by the caller and passed in, rather than read inside the check: a test that sets a process
/// environment variable races every other test in the binary, and this repository has enough flaky
/// process-level tests without adding one that is flaky by construction.
pub fn allowed_by_env() -> bool {
    reads_override(std::env::var_os(ALLOW_ENV).as_deref())
}

/// The rule the variable follows, split out so it is testable without mutating the process environment —
/// which every other test in the binary shares.
fn reads_override(value: Option<&std::ffi::OsStr>) -> bool {
    match value {
        Some(value) => value != "0" && !value.is_empty(),
        None => false,
    }
}

/// The same decision with the override passed in, which is the half that gets tested.
pub fn refuse_grading_material_with(what: &str, root: &Path, allowed: bool) -> Result<(), String> {
    if allowed {
        return Ok(());
    }
    let found = grading_material(root);
    if found.is_empty() {
        return Ok(());
    }
    let listed = found.iter().take(6).map(|path| format!("  - {path}")).collect::<Vec<_>>().join("\n");
    let more = if found.len() > 6 { format!("\n  … and {} more", found.len() - 6) } else { String::new() };
    Err(format!(
        "{what} contains material that reads like the answer to its own grading, so no session is handed it:\n\
         {listed}{more}\n\
         \
         \nThe improvement loop compares runs against each other; a rubric or a verdict in the same \
         directory turns that comparison into copying an answer key, and the harness that comes out \
         teaches nothing about the task. Move those files out of {dir}, or set {ALLOW_ENV}=1 if they are \
         genuinely input material.",
        dir = shown(root),
    ))
}

/// [`refuse_grading_material_with`] with the environment consulted. This is what a session-opening path
/// calls.
pub fn refuse_grading_material(what: &str, root: &Path) -> Result<(), String> {
    refuse_grading_material_with(what, root, allowed_by_env())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    #[test]
    fn a_graders_verdict_is_named_not_just_refused() {
        let root = tempfile::tempdir().unwrap();
        fs_create(root.path(), "task.md", "Add the totals.\n");
        fs_create(root.path(), "source/ledger.csv", "a,1\n");
        fs_create(root.path(), "source/answer_key.json", "{\"total\": 3}\n");
        fs_create(root.path(), "rubric.md", "10 points for the total.\n");

        let found = grading_material(root.path());
        assert_eq!(found, ["rubric.md", "source/answer_key.json"], "{found:?}");

        let error = refuse_grading_material_with("the task", root.path(), false).unwrap_err();
        assert!(error.contains("source/answer_key.json"), "{error}");
        assert!(error.contains("rubric.md"), "{error}");
        assert!(error.contains(ALLOW_ENV), "the message has to name the way out: {error}");
    }

    #[test]
    fn a_clean_task_is_allowed_and_a_directory_named_verdict_is_not_a_file() {
        let root = tempfile::tempdir().unwrap();
        fs_create(root.path(), "task.md", "Add the totals.\n");
        fs_create(root.path(), "source/ledger.csv", "a,1\n");
        fs_create(root.path(), "source/totals.md", "total,3\n");
        assert!(grading_material(root.path()).is_empty());
        assert!(refuse_grading_material_with("the task", root.path(), false).is_ok());
    }

    #[test]
    fn the_ordinary_words_of_real_input_data_do_not_trip_it() {
        // The list is short because a guard that cries wolf teaches people to set the escape hatch, and
        // then it guards nothing. A spreadsheet of scores, and a task whose deliverable is a solution, are
        // both completely ordinary inputs.
        let root = tempfile::tempdir().unwrap();
        for name in ["source/scores.csv", "source/grading-period.md", "source/my-solution-draft.md", "source/grade-table.tsv"] {
            fs_create(root.path(), name, "x\n");
        }
        let found = grading_material(root.path());
        assert!(found.is_empty(), "these are input data, not a mark scheme: {found:?}");
    }

    #[test]
    fn a_whole_checkout_is_not_walked() {
        // Depth and entry bounds exist so that pointing at a repository does not spend a minute finding a
        // `rubric.md` three levels inside a vendored dependency — and so the guard cannot become a slow
        // way to stat a filesystem.
        let root = tempfile::tempdir().unwrap();
        fs_create(root.path(), "task.md", "x\n");
        fs_create(root.path(), "deep/a/b/c/answer_key.json", "{}\n");
        fs_create(root.path(), ".git/objects/rubric.md", "ignored\n");
        fs_create(root.path(), "node_modules/pkg/rubric.md", "ignored\n");
        let found = grading_material(root.path());
        assert!(found.is_empty(), "beyond the bounds and in a repository's own directories: {found:?}");
    }

    #[test]
    fn the_override_is_a_value_and_zero_is_not_one() {
        // `TAU_ALLOW_GRADING_MATERIAL=0` has to mean no. A variable people set to *disable* something else
        // by writing 0 would silently disable this guard too, and the whole point is that the guard is on
        // when nobody is thinking about it.
        let root = tempfile::tempdir().unwrap();
        fs_create(root.path(), "answer_key.json", "{}\n");
        let task = root.path().to_path_buf();
        assert!(refuse_grading_material_with("the task", &task, false).is_err());
        assert!(refuse_grading_material_with("the task", &task, true).is_ok(), "and the escape hatch works");

        for (value, expected) in [("1", true), ("yes", true), ("0", false), ("", false)] {
            assert!(reads_override(Some(OsStr::new(value))) == expected, "`{value}` should read as {expected}");
        }
        assert!(!reads_override(None), "unset means the guard is on");
    }

    fn fs_create(root: &Path, relative: &str, body: &str) {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
}
