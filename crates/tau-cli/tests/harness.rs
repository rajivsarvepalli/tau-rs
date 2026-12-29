//! `tau harness`, run as a command: what it lists, what it refuses, and the status a script
//! branches on.
//!
//! None of these need a model. A harness is files, and so is every answer this command gives.

#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::process::Command;

struct Run {
    status: i32,
    stdout: String,
    stderr: String,
}

/// A scratch home and a scratch directory to work in, with nothing in `~/.tau`.
struct Scratch {
    root: tempfile::TempDir,
}

impl Scratch {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("home/.tau")).unwrap();
        std::fs::create_dir_all(root.path().join("work")).unwrap();
        Self { root }
    }

    fn work(&self) -> PathBuf {
        self.root.path().join("work")
    }

    /// `tau` in the scratch directory. No provider is configured and none is contacted: these
    /// subcommands read a directory and print.
    fn tau(&self, arguments: &[&str]) -> Run {
        self.tau_in(&self.work(), arguments)
    }

    /// The same, with `TAU_FAKE_PROVIDER` pointed at a script of answers, so a run needs no model
    /// and no network. The script is written into the scratch directory and named by path.
    fn tau_scripted(&self, script: &str, arguments: &[&str]) -> Run {
        let path = self.write("script.json", script);
        let output = self.command(&self.work(), arguments).env("TAU_FAKE_PROVIDER", path).output().unwrap();
        run_of(output)
    }

    fn tau_in(&self, directory: &Path, arguments: &[&str]) -> Run {
        run_of(self.command(directory, arguments).output().unwrap())
    }

    fn command(&self, directory: &Path, arguments: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tau"));
        command
            .args(arguments)
            .current_dir(directory)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.root.path().join("home"))
            .env("TAU_HOME", self.root.path().join("home/.tau"))
            // Without this the run re-execs the installed `tau`, which does not know the
            // subcommand and answers `harness components` as a prompt.
            .env("TAU_NO_HANDOVER", "1");
        command
    }

    /// Write a file under the scratch directory, creating its parents.
    fn write(&self, relative: &str, text: &str) -> PathBuf {
        let path = self.work().join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }

    /// `tau … --json`, parsed. A failing status is not an error here: `validate` reports its
    /// findings as JSON and exits 1, and the findings are the thing under test.
    fn json(&self, arguments: &[&str]) -> serde_json::Value {
        let run = self.tau(&[arguments.to_vec(), vec!["--json"]].concat());
        serde_json::from_str(&run.stdout).unwrap_or_else(|error| panic!("{error}\nstdout: {}\nstderr: {}", run.stdout, run.stderr))
    }
}

fn run_of(output: std::process::Output) -> Run {
    Run {
        status: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// A task, with a request and the material it refers to.
fn write_task(scratch: &Scratch) -> PathBuf {
    scratch.write("task/task.md", "Add the totals to totals.md, using ledger.csv.\n");
    scratch.write("task/source/ledger.csv", "a,1\nb,2\n");
    scratch.work().join("task")
}

/// A harness small enough to read at a glance, with one standing rule.
fn write_small_harness(scratch: &Scratch) -> PathBuf {
    scratch.write("mini/system-prompt.md", "You are an agent that finishes the file it was asked for.\n");
    scratch.write("mini/guardrails.md", "Write the answer to the file the task names.\n");
    scratch.work().join("mini")
}

/// Two model requests: write the deliverable, then say it is done.
const WRITE_THEN_ANSWER: &str = r#"[{"toolCalls":[{"name":"write","arguments":{"path":"totals.md","content":"total,3\n"}}]},{"text":"Wrote totals.md."}]"#;

#[test]
fn a_run_leaves_a_record_beside_the_work_it_did() {
    let scratch = Scratch::new();
    let task = write_task(&scratch);
    let harness = write_small_harness(&scratch);
    let ran = scratch.tau_scripted(WRITE_THEN_ANSWER, &["harness", "run", task.to_str().unwrap(), harness.to_str().unwrap()]);
    assert_eq!(ran.status, 0, "{}{}", ran.stdout, ran.stderr);
    // The default label is the harness's own name, which is what two runs of one task under two
    // harnesses are told apart by.
    assert!(ran.stdout.contains("mini [mini] completed — task"), "{}", ran.stdout);
    assert!(ran.stdout.contains("`totals.md`"), "the deliverable is named: {}", ran.stdout);
    assert!(ran.stdout.contains("transcript"), "{}", ran.stdout);

    let runs = task.join("runs/mini");
    assert!(runs.join("execution.json").is_file(), "the record is where the run said it was");
    assert!(runs.join("session.jsonl").is_file(), "the trajectory is a session file");
    assert_eq!(std::fs::read_to_string(runs.join("work/totals.md")).unwrap(), "total,3\n");
    // The material came with the task, so it is not something the run produced.
    assert!(runs.join("work/ledger.csv").is_file());
    let record: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(runs.join("execution.json")).unwrap()).unwrap();
    assert_eq!(record["outcome"], "completed");
    assert_eq!(record["steps"], 2);
    assert_eq!(record["deliverables"].as_array().unwrap().len(), 1);
    assert_eq!(record["deliverables"][0]["path"], "totals.md");
    assert_eq!(record["task"], "task");
    assert_eq!(record["harness"], "mini");
    assert!(record["prompt"].as_str().unwrap().contains("Add the totals"), "{record}");
    assert_eq!(record["conditions"]["model"], "fake-model");
}

#[test]
fn a_run_can_be_named_and_its_label_is_its_directory() {
    let scratch = Scratch::new();
    let task = write_task(&scratch);
    let harness = write_small_harness(&scratch);
    let ran =
        scratch.tau_scripted(WRITE_THEN_ANSWER, &["harness", "run", task.to_str().unwrap(), harness.to_str().unwrap(), "--label", "candidate-1", "--json"]);
    assert_eq!(ran.status, 0, "{}{}", ran.stdout, ran.stderr);
    let record: serde_json::Value = serde_json::from_str(ran.stdout.trim()).unwrap();
    assert_eq!(record["label"], "candidate-1");
    assert!(task.join("runs/candidate-1/execution.json").is_file(), "the label is the workspace's name");
    assert!(task.join("runs/candidate-1/work/totals.md").is_file());
}

#[test]
fn a_run_that_needs_more_turns_than_it_has_ends_with_that_status() {
    let scratch = Scratch::new();
    let task = write_task(&scratch);
    let harness = write_small_harness(&scratch);
    // Three tool calls against a budget of one: the loop stops before the answer.
    let script = r#"[{"toolCalls":[{"name":"write","arguments":{"path":"one.md","content":"1"}}]},{"toolCalls":[{"name":"write","arguments":{"path":"two.md","content":"2"}}]},{"text":"done"}]"#;
    let ran = scratch.tau_scripted(script, &["harness", "run", task.to_str().unwrap(), harness.to_str().unwrap(), "--max-turns", "1", "--json"]);
    assert_eq!(ran.status, 1, "an unfinished run is not a success a script can ignore: {}{}", ran.stdout, ran.stderr);
    let record: serde_json::Value = serde_json::from_str(ran.stdout.trim()).unwrap();
    assert_eq!(record["outcome"], "max_turns", "{record}");
    assert!(record["error"].as_str().unwrap().contains("max_turns"), "{record}");
}

#[test]
fn a_run_out_of_time_says_so_and_keeps_what_it_got_to() {
    let scratch = Scratch::new();
    let task = write_task(&scratch);
    let harness = write_small_harness(&scratch);
    let ran = scratch.tau_scripted(r#"[{"hang":true}]"#, &["harness", "run", task.to_str().unwrap(), harness.to_str().unwrap(), "--timeout", "1", "--json"]);
    assert_eq!(ran.status, 1, "{}{}", ran.stdout, ran.stderr);
    let record: serde_json::Value = serde_json::from_str(ran.stdout.trim()).unwrap();
    assert_eq!(record["outcome"], "timed_out", "{record}");
    let workspace = task.join("runs/mini");
    assert!(workspace.join("execution.json").is_file(), "a run that was stopped still leaves its record");
    assert!(workspace.join("session.jsonl").is_file());
}

#[test]
fn a_run_refuses_a_directory_that_is_not_a_task() {
    let scratch = Scratch::new();
    scratch.write("notatask/README.md", "# Nothing\n");
    let harness = write_small_harness(&scratch);
    let ran = scratch.tau_scripted(WRITE_THEN_ANSWER, &["harness", "run", "notatask", harness.to_str().unwrap()]);
    assert_eq!(ran.status, 1, "{}{}", ran.stdout, ran.stderr);
    assert!(ran.stderr.contains("has no task.md"), "{}", ran.stderr);
}

#[test]
fn the_task_keeps_its_harness_by_default() {
    // `tau harness run task` with no second directory uses `task/harness`.
    let scratch = Scratch::new();
    scratch.write("task/task.md", "Add the totals to totals.md.\n");
    scratch.write("task/source/ledger.csv", "a,1\n");
    scratch.write("task/harness/guardrails.md", "One line per total.\n");
    let ran = scratch.tau_scripted(WRITE_THEN_ANSWER, &["harness", "run", "task"]);
    assert_eq!(ran.status, 0, "{}{}", ran.stdout, ran.stderr);
    assert!(ran.stdout.contains("[harness] completed — task"), "the harness read was the task's own: {}", ran.stdout);
    assert!(scratch.work().join("task/runs/harness/execution.json").is_file());
}

/// A harness with one of every kind of component, the way the guide shows it.
fn complete_harness(scratch: &Scratch) {
    scratch.write("harness/system-prompt.md", "You are an agent working in this directory.\n");
    scratch.write("harness/guardrails.md", "# Guardrails\n\nNo force pushes.\n");
    scratch.write("harness/memory.md", "# Memory\n\nThe deploy script is `scripts/deploy.sh`.\n");
    scratch.write("harness/tool-guidance.md", "# Tool guidance\n\nPrefer `read` over `bash cat`.\n");
    scratch.write("harness/skills/release-notes/SKILL.md", "---\ndescription: Write release notes\n---\n\nFill in template.md.\n");
    scratch.write("harness/subagents/reviewer/AGENT.md", "---\ndescription: Review a diff\n---\n\nRead the diff, name the risks.\n");
    scratch.write("harness/scripts/deploy.sh", "#!/bin/sh\n# Deploy to staging.\necho deploying\n");
    scratch.write("harness/plugin/keep-secrets.md", "---\nextension: keep-secrets\ndescription: Keep sensitive files out of the conversation\n---\n");
}

#[test]
fn components_names_every_component_and_what_it_costs() {
    let scratch = Scratch::new();
    complete_harness(&scratch);
    let listed = scratch.tau(&["harness", "components"]);
    assert_eq!(listed.status, 0, "{}{}", listed.stdout, listed.stderr);
    for line in [
        "system prompt",
        "guardrails",
        "memory",
        "tool guidance",
        "skill          release-notes",
        "subagent       reviewer",
        "script         deploy.sh",
        "plugin         keep-secrets",
    ] {
        assert!(listed.stdout.contains(line), "{line} is missing from:\n{}", listed.stdout);
    }
    // The cost line counts only what every request pays for: the four root files.
    let root = &scratch.json(&["harness", "components"]);
    assert_eq!(root["components"].as_array().unwrap().len(), 8);
    assert_eq!(root["always_on_files"], 4);
    assert_eq!(root["on_demand"], 1);
    assert_eq!(root["own_context"], 1);
    assert_eq!(root["in_loop"], 1);
    let bytes = root["always_on_bytes"].as_u64().unwrap();
    let written: u64 = ["system-prompt.md", "guardrails.md", "memory.md", "tool-guidance.md"]
        .iter()
        .map(|name| std::fs::metadata(scratch.work().join("harness").join(name)).unwrap().len())
        .sum();
    assert_eq!(bytes, written, "the always-on total is the size of the four files, not of everything");
}

#[test]
fn the_directory_read_by_default_is_harness_here() {
    // A project with a `harness/` directory and its own top-level `scripts/` is harness-shaped in
    // two places. The one actually called `harness` is the one meant.
    let scratch = Scratch::new();
    complete_harness(&scratch);
    scratch.write("scripts/build.sh", "#!/bin/sh\necho building\n");
    let listed = scratch.tau(&["harness", "components"]);
    assert_eq!(listed.status, 0, "{}{}", listed.stdout, listed.stderr);
    assert!(listed.stdout.contains("/work/harness "), "should read the project's harness:\n{}", listed.stdout);
    assert!(!listed.stdout.contains("build.sh"), "the project's own scripts are not components:\n{}", listed.stdout);

    // Standing in the harness itself reads it too, which is what `cd harness && tau harness` is for.
    let inside = scratch.tau_in(&scratch.work().join("harness"), &["harness", "validate"]);
    assert_eq!(inside.status, 0, "{}{}", inside.stdout, inside.stderr);
}

#[test]
fn validate_refuses_a_directory_that_is_not_a_harness() {
    let scratch = Scratch::new();
    // Nothing here was meant to be a harness, so there is nothing to mount.
    scratch.write("README.md", "# A project\n");
    let plain = scratch.tau(&["harness", "validate", "."]);
    assert_eq!(plain.status, 1, "a directory with no components must not pass:\n{}{}", plain.stdout, plain.stderr);
    assert!(plain.stdout.contains("has none of the eight components"), "{}", plain.stdout);
    assert!(plain.stdout.contains("tau harness init"), "the fix is named in the complaint:\n{}", plain.stdout);

    // The default directory is `./harness`, and a project without one says where the skeleton is.
    let absent = scratch.tau(&["harness", "validate"]);
    assert_eq!(absent.status, 1, "{}{}", absent.stdout, absent.stderr);
    assert!(absent.stderr.contains("there is no harness at") && absent.stderr.contains("tau harness init"), "{}", absent.stderr);

    // The shape of a harness, with nothing in it: the directories are there, the components are not.
    std::fs::create_dir_all(scratch.work().join("empty/skills")).unwrap();
    let empty = scratch.tau(&["harness", "validate", "empty"]);
    assert_eq!(empty.status, 1, "{}{}", empty.stdout, empty.stderr);
    assert!(empty.stdout.contains("no component in any of them"), "{}", empty.stdout);
}

#[test]
fn validate_fails_where_the_harness_cannot_do_what_it_says() {
    let scratch = Scratch::new();
    complete_harness(&scratch);
    scratch.write("harness/guardrails.md", "# Guardrails\n\nAlways run `scripts/deploy.sh --check` first.\n");
    // The file it names is there, so this harness is sound.
    let sound = scratch.tau(&["harness", "validate"]);
    assert_eq!(sound.status, 0, "{}{}", sound.stdout, sound.stderr);

    std::fs::remove_file(scratch.work().join("harness/scripts/deploy.sh")).unwrap();
    let broken = scratch.tau(&["harness", "validate"]);
    assert_eq!(broken.status, 1, "an instruction to run a script that is not there is an error:\n{}", broken.stdout);
    assert!(broken.stdout.contains("scripts/deploy.sh"), "{}", broken.stdout);
    let report = &scratch.json(&["harness", "validate"]);
    assert_eq!(report["ok"], serde_json::json!(false));
    assert!(report["errors"].as_u64().unwrap() >= 1);
}

#[test]
fn diff_says_what_changed_and_what_it_costs() {
    let scratch = Scratch::new();
    complete_harness(&scratch);
    let base = scratch.work().join("harness");
    let candidate = scratch.root.path().join("candidate");
    std::fs::create_dir_all(&candidate).unwrap();
    // A copy, then one line added to an always-on file and a skill taken out.
    copy(&base, &candidate);
    std::fs::write(candidate.join("guardrails.md"), "# Guardrails\n\nNo force pushes.\nNever push to main.\n").unwrap();
    std::fs::remove_dir_all(candidate.join("skills/release-notes")).unwrap();

    // Naming the second directory says what the comparison is, so the action can be left out.
    let named = scratch.tau(&["harness", "diff", base.to_str().unwrap(), candidate.to_str().unwrap()]);
    assert_eq!(named.status, 0, "{}{}", named.stdout, named.stderr);
    let implicit = scratch.tau(&["harness", base.to_str().unwrap(), candidate.to_str().unwrap()]);
    assert_eq!(implicit.status, 0, "{}{}", implicit.stdout, implicit.stderr);
    for output in [&named.stdout, &implicit.stdout] {
        assert!(output.contains("~ guardrails.md"), "{output}");
        assert!(output.contains("- skills/release-notes/SKILL.md"), "{output}");
        assert!(output.contains("always-on cost: +20 B"), "the line added is 20 bytes, and that is the cost of the candidate:\n{output}");
    }
}

#[test]
fn init_writes_a_skeleton_and_never_over_a_thing_that_has_files() {
    let scratch = Scratch::new();
    let created = scratch.tau(&["harness", "init"]);
    assert_eq!(created.status, 0, "{}{}", created.stdout, created.stderr);
    assert!(created.stdout.contains("Wrote a skeleton harness"), "{}", created.stdout);
    for name in ["system-prompt.md", "guardrails.md", "memory.md", "tool-guidance.md"] {
        assert!(scratch.work().join("harness").join(name).is_file(), "{name} was not written");
    }
    for directory in ["skills", "subagents", "scripts", "plugin"] {
        assert!(scratch.work().join("harness").join(directory).is_dir(), "{directory}/ was not made");
    }
    // What was written is a harness by its own rules, and mounts as four always-on files.
    let report = &scratch.json(&["harness", "validate"]);
    assert_eq!(report["ok"], serde_json::json!(true), "{report}");

    // A second init reads the directory it made as it is, and the guard there is against writing
    // over a person's own files.
    let again = scratch.tau(&["harness", "init"]);
    assert_eq!(again.status, 1, "an init over a directory with files in it must fail:\n{}", again.stdout);
    assert!(again.stderr.contains("already has files in it"), "{}", again.stderr);
    scratch.write("elsewhere/README.md", "# Not empty\n");
    let over = scratch.tau(&["harness", "init", "elsewhere"]);
    assert_eq!(over.status, 1, "{}{}", over.stdout, over.stderr);
}

#[test]
fn a_mistaken_action_names_the_one_meant() {
    let scratch = Scratch::new();
    complete_harness(&scratch);
    let typo = scratch.tau(&["harness", "componentz"]);
    assert_eq!(typo.status, 1, "{}{}", typo.stdout, typo.stderr);
    assert!(typo.stderr.contains("Did you mean `tau harness components`?"), "{}", typo.stderr);
    // A word that resembles none of them gets the list instead of a guess.
    let nonsense = scratch.tau(&["harness", "quarantine-the-files"]);
    assert_eq!(nonsense.status, 1, "{}{}", nonsense.stdout, nonsense.stderr);
    assert!(nonsense.stderr.contains("It does: components, validate, diff, run, improve, adopt, library, init"), "{}", nonsense.stderr);
}

#[test]
fn a_harness_that_asks_for_an_extension_this_build_lacks_says_so() {
    let scratch = Scratch::new();
    complete_harness(&scratch);
    // `components` reads the directory only, so it cannot know what the run has; that question is
    // the session's, and the session's answer is checked in tau-coding's own harness tests. Here
    // the claim to hold is that the declaration is read and named at all.
    let listed = scratch.json(&["harness", "components"]);
    let plugin = listed["components"].as_array().unwrap().iter().find(|component| component["kind"] == "plugin").unwrap();
    assert_eq!(plugin["name"], "keep-secrets");
    assert_eq!(plugin["activation"], "in the loop");
}

/// A run of the task: write the deliverable, then say so.
const RUN: &str = r##"{"toolCalls":[{"name":"write","arguments":{"path":"totals.md","content":"total,3\n"}}]},{"text":"Wrote totals.md."}"##;
/// A run that answers and writes nothing: the failure the record exists to catch.
const RUN_NOTHING: &str = r##"{"text":"The ledger sums to three."}"##;

/// An editor session: one file written into the working harness, then its notes. The JSON is written
/// out rather than built with `serde_json`, so reading the test says what the model was asked to do.
fn stage(path: &str, body: &str, notes: &str) -> String {
    format!(
        r##"{{"toolCalls":[{{"name":"write","arguments":{{"path":"{path}","content":"{body}"}}}}]}},{{"text":"<notes>\n{notes}\n</notes>"}}"##,
        path = path,
        body = body,
        notes = notes
    )
}

/// The fourteen turns of one whole step, in the order the step runs them: the reference run, a
/// proposal and a probe per dimension, the composition, and the successor's run. One scripted model
/// answers all five sessions, which is what makes the order part of the test.
const WHOLE_STEP_TWO_AXES: &str = r##"[
 {"toolCalls":[{"name":"write","arguments":{"path":"totals.md","content":"total,3\n"}}]},{"text":"Wrote totals.md."},
 {"toolCalls":[{"name":"write","arguments":{"path":"harness/guardrails.md","content":"Write the answer to the file the task names, then reopen it.\n"}}]},{"text":"<notes>\nkept -> guardrails.md: reopen the file -> the reference run answered without checking the file it wrote\n</notes>"},
 {"toolCalls":[{"name":"write","arguments":{"path":"totals.md","content":"total,3\n"}}]},{"text":"Wrote totals.md."},
 {"toolCalls":[{"name":"write","arguments":{"path":"harness/memory.md","content":"- The ledger's second column is the amount.\n"}}]},{"text":"<notes>\nkept -> memory.md: which column is money -> the run summed the wrong column\n</notes>"},
 {"toolCalls":[{"name":"write","arguments":{"path":"totals.md","content":"total,3\n"}}]},{"text":"Wrote totals.md."},
 {"toolCalls":[{"name":"write","arguments":{"path":"context/harness/tool-guidance.md","content":"# Tool guidance\n\nRead the material before writing.\n"}}]},{"text":"<notes>\nkept -> guardrails.md reopen -> both proposals' runs wrote the file and checked it\nrevised -> memory.md -> merged with the tool guidance\ndropped -> a second skill -> nothing in the trajectories asked for one\n</notes>"},
 {"toolCalls":[{"name":"write","arguments":{"path":"totals.md","content":"total,3\n"}}]},{"text":"Wrote totals.md."}]"##;

fn whole_step(successor: &str) -> String {
    let parts = [
        RUN.to_owned(),
        stage(
            "harness/guardrails.md",
            "Write the answer to the file the task names, then reopen it.\\n",
            "kept -> guardrails.md: reopen the file -> the reference run answered without checking the file it wrote",
        ),
        RUN.to_owned(),
        stage(
            "harness/memory.md",
            "- The ledger's second column is the amount.\\n",
            "kept -> memory.md: which column is money -> the run summed the wrong column",
        ),
        RUN.to_owned(),
        stage(
            "context/harness/tool-guidance.md",
            "# Tool guidance\\n\\nRead the material before writing.\\n",
            "kept -> guardrails.md reopen -> both proposals' runs wrote the file and checked it\\nrevised -> memory.md -> merged with the tool guidance\\ndropped -> a second skill -> nothing in the trajectories asked for one\\napplied -> reopen-the-file -> the reference run answered without reading totals.md",
        ),
        successor.to_owned(),
    ];
    format!("[{}]", parts.join(","))
}

#[test]
fn an_improvement_step_leaves_the_whole_step_on_disk() {
    let scratch = Scratch::new();
    let task = write_task(&scratch);
    let harness = write_small_harness(&scratch);
    let script = whole_step(RUN);
    let ran = scratch.tau_scripted(&script, &["harness", "improve", task.to_str().unwrap(), harness.to_str().unwrap(), "--out", "steps"]);
    assert_eq!(ran.status, 0, "{}{}", ran.stdout, ran.stderr);
    assert!(ran.stdout.contains("Successor:"), "{}", ran.stdout);
    assert!(ran.stdout.contains("dropped a second skill"), "the decisions are printed: {}", ran.stdout);

    let steps = scratch.work().join("steps");
    let run = std::fs::read_dir(&steps).unwrap().map(|entry| entry.unwrap().path()).find(|path| path.is_dir()).expect("one step directory");
    let record: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(run.join("step.json")).unwrap()).unwrap();
    assert_eq!(record["candidates"].as_array().unwrap().len(), 2);
    assert_eq!(record["successor_touched"], serde_json::json!(["tool guidance"]));
    assert_eq!(record["references"][0]["outcome"], "completed");
    assert_eq!(record["successor"]["outcome"], "completed");
    assert!(record["successor_problems"].as_array().unwrap().is_empty(), "{record}");
    assert_eq!(record["decisions"].as_array().unwrap().len(), 3);

    // Every piece of evidence the successor was composed from is in the same directory.
    for path in [
        "step.md",
        "context/task.md",
        "context/source/ledger.csv",
        "context/base_harness/guardrails.md",
        "context/harness/tool-guidance.md",
        "context/reference/execution.json",
        "context/proposals/invariant-1/harness/guardrails.md",
        "context/candidates/invariant-1/harness/guardrails.md",
        "context/candidates/invariant-1/diff.md",
        "context/candidates/invariant-1/execution.json",
        "context/candidates/domain-1/harness/memory.md",
        "stages/propose-invariant-1.jsonl",
        "stages/compose.notes.md",
        "successor/work/totals.md",
    ] {
        assert!(run.join(path).is_file(), "{path} is missing from the step at {}", run.display());
    }
    // The base harness was never edited: each proposal went into its own copy.
    assert_eq!(std::fs::read_to_string(run.join("context/base_harness/guardrails.md")).unwrap(), "Write the answer to the file the task names.\n");
    assert!(std::fs::read_to_string(run.join("step.md")).unwrap().contains("## The successor"));
}

#[test]
fn a_step_whose_successor_produces_nothing_exits_nonzero() {
    let scratch = Scratch::new();
    let task = write_task(&scratch);
    let harness = write_small_harness(&scratch);
    let script = whole_step(RUN_NOTHING);
    let ran = scratch.tau_scripted(&script, &["harness", "improve", task.to_str().unwrap(), harness.to_str().unwrap(), "--out", "steps"]);
    assert_eq!(ran.status, 1, "a successor that did worse than the reference is a finding: {}{}", ran.stdout, ran.stderr);
    let steps = scratch.work().join("steps");
    let run = std::fs::read_dir(&steps).unwrap().map(|entry| entry.unwrap().path()).find(|path| path.is_dir()).expect("one step directory");
    let record: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(run.join("step.json")).unwrap()).unwrap();
    assert!(record["successor"]["deliverables"].as_array().unwrap().is_empty(), "{record}");
    assert!(!record["successor_diff"].as_array().unwrap().is_empty(), "and it did change the harness: {record}");
    assert!(ran.stdout.contains("produced nothing"), "{}", ran.stdout);
}

#[test]
fn adopting_a_successor_replaces_the_harness_and_keeps_the_old_one() {
    let scratch = Scratch::new();
    let task = write_task(&scratch);
    let harness = write_small_harness(&scratch);
    let script = whole_step(RUN);
    let ran = scratch.tau_scripted(&script, &["harness", "improve", task.to_str().unwrap(), harness.to_str().unwrap(), "--out", "steps"]);
    assert_eq!(ran.status, 0, "{}{}", ran.stdout, ran.stderr);
    let steps = scratch.work().join("steps");
    let run = std::fs::read_dir(&steps).unwrap().map(|entry| entry.unwrap().path()).find(|path| path.is_dir()).expect("one step directory");
    let before = std::fs::read_to_string(harness.join("guardrails.md")).unwrap();

    let adopted = scratch.tau(&["harness", "adopt", run.to_str().unwrap()]);
    assert_eq!(adopted.status, 0, "{}{}", adopted.stdout, adopted.stderr);
    // The live harness is the successor: it carries the file the composer wrote, which the base
    // never had. (The composer in this script rewrote the guidance and left the guardrail alone, so
    // the guardrail is still what it was — adopting replaces the directory, not the diff.)
    assert!(std::fs::read_to_string(harness.join("tool-guidance.md")).unwrap().contains("Read the material before writing."));
    assert_eq!(std::fs::read_to_string(harness.join("guardrails.md")).unwrap(), before);
    // The harness it replaced is still there, named for the step that replaced it.
    let kept_prefix = format!("{}.before-", harness.file_name().unwrap().to_string_lossy());
    assert!(
        harness.parent().unwrap().read_dir().unwrap().flatten().any(|entry| entry.file_name().to_string_lossy().starts_with(&kept_prefix)),
        "the old harness is kept beside the new one as {kept_prefix}*"
    );
    // A second adopt of the same step has nothing left to move, and says so.
    let again = scratch.tau(&["harness", "adopt", run.to_str().unwrap()]);
    assert_eq!(again.status, 1, "the step's base is gone: {}", again.stderr);
}

/// The turns of a second round: the composer writes a skill this time, so the round has something
/// the first round's successor does not already hold.
fn second_round() -> String {
    let parts = [
        RUN.to_owned(),
        stage("harness/guardrails.md", "Reopen it.\\n", "kept -> guardrails.md: reopen -> the run answered unchecked"),
        RUN.to_owned(),
        stage("harness/tool-guidance.md", "Read first.\\n", "kept -> tool-guidance.md: read -> the run guessed the columns"),
        RUN.to_owned(),
        stage(
            "context/harness/skills/reconcile/SKILL.md",
            "---\\ndescription: Reconcile the ledger\\n---\\n1. Read the ledger.\\n",
            "kept -> a skill -> the runs did the reconciliation by hand\\ndropped -> the memory line -> already in the base",
        ),
        RUN.to_owned(),
    ];
    format!(",{}]", parts.join(","))
}

#[test]
fn two_rounds_carry_the_successor_forward_and_say_so() {
    let scratch = Scratch::new();
    let task = write_task(&scratch);
    let harness = write_small_harness(&scratch);
    let script = format!("{}{}", whole_step(RUN).trim_end_matches(']'), second_round());
    let ran = scratch.tau_scripted(&script, &["harness", "improve", task.to_str().unwrap(), harness.to_str().unwrap(), "--out", "steps", "--rounds", "2"]);
    assert_eq!(ran.status, 0, "{}{}", ran.stdout, ran.stderr);
    assert!(ran.stdout.contains("Round 1: changed"), "{}", ran.stdout);
    assert!(ran.stdout.contains("Round 2: changed"), "{}", ran.stdout);
    assert!(ran.stdout.contains("task runs: 8"), "the series counts what it spent:\n{}", ran.stdout);

    let steps = scratch.work().join("steps");
    let series = std::fs::read_dir(&steps).unwrap().map(|entry| entry.unwrap().path()).find(|path| path.is_dir()).expect("one series directory");
    let record: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(series.join("series.json")).unwrap()).unwrap();
    assert_eq!(record["rounds"].as_array().unwrap().len(), 2);
    assert_eq!(record["best_round"], serde_json::json!(2));
    // Round two improved what round one produced, not the harness that was handed in.
    assert!(
        std::fs::read_to_string(series.join("step-2/context/base_harness/tool-guidance.md")).unwrap().contains("Read the material"),
        "round 1's successor was not carried forward"
    );
    assert!(series.join("series.md").is_file());
    // `adopt` on the series directory takes the best of the rounds.
    let adopted = scratch.tau(&["harness", "adopt", series.to_str().unwrap()]);
    assert_eq!(adopted.status, 0, "{}{}", adopted.stdout, adopted.stderr);
    assert!(std::fs::read_to_string(harness.join("skills/reconcile/SKILL.md")).unwrap().contains("Read the ledger"));
}

#[test]
fn proposals_per_axis_get_directories_of_their_own() {
    let scratch = Scratch::new();
    let task = write_task(&scratch);
    let harness = write_small_harness(&scratch);
    // The script has one turn per session; with two per axis the extras answer with nothing, which
    // is a real outcome — a proposal that changed no file is recorded as having done that.
    let ran = scratch
        .tau_scripted(WHOLE_STEP_TWO_AXES, &["harness", "improve", task.to_str().unwrap(), harness.to_str().unwrap(), "--out", "steps", "--parallel", "2"]);
    assert_eq!(ran.status, 0, "{}{}", ran.stdout, ran.stderr);
    let steps = scratch.work().join("steps");
    let run = std::fs::read_dir(&steps).unwrap().map(|entry| entry.unwrap().path()).find(|path| path.is_dir()).expect("one step directory");
    for label in ["invariant-1", "invariant-2", "domain-1", "domain-2"] {
        assert!(run.join(format!("context/proposals/{label}/harness/system-prompt.md")).is_file(), "{label} has no copy of the base");
        assert!(run.join(format!("stages/propose-{label}.jsonl")).is_file(), "{label} left no trajectory");
    }
    let record: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(run.join("step.json")).unwrap()).unwrap();
    assert_eq!(record["candidates"].as_array().unwrap().len(), 4, "all four proposals are in the record");
}

#[test]
fn adopting_into_a_directory_leaves_the_live_harness_alone() {
    let scratch = Scratch::new();
    let task = write_task(&scratch);
    let harness = write_small_harness(&scratch);
    let ran = scratch.tau_scripted(WHOLE_STEP_TWO_AXES, &["harness", "improve", task.to_str().unwrap(), harness.to_str().unwrap(), "--out", "steps"]);
    assert_eq!(ran.status, 0, "{}{}", ran.stdout, ran.stderr);
    let steps = scratch.work().join("steps");
    let run = std::fs::read_dir(&steps).unwrap().map(|entry| entry.unwrap().path()).find(|path| path.is_dir()).expect("one step directory");
    let dest = scratch.work().join("adopted");

    let adopted = scratch.tau(&["harness", "adopt", run.to_str().unwrap(), "--out", dest.to_str().unwrap()]);
    assert_eq!(adopted.status, 0, "{}{}", adopted.stdout, adopted.stderr);
    assert!(dest.join("tool-guidance.md").is_file(), "the successor was not written to {dest:?}");
    assert!(dest.join("guardrails.md").is_file(), "a copy is a whole harness, not a diff");
    // The harness that was improved is untouched, and nothing was moved aside to keep it.
    assert_eq!(std::fs::read_to_string(harness.join("guardrails.md")).unwrap(), "Write the answer to the file the task names.\n");
    let siblings: Vec<String> = harness.parent().unwrap().read_dir().unwrap().flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).collect();
    assert!(!siblings.iter().any(|name| name.contains(".before-")), "nothing should have been moved aside: {siblings:?}");
}

/// The extract session's two turns, as the tail of a step's script: one entry file, then its notes.
const EXTRACT_TURNS: &str = r##",{"toolCalls":[{"name":"write","arguments":{"path":"context/entries/reopen-before-finishing.md","content":"---\nslug: reopen-before-finishing\nkind: invariant\ncomponent: guardrails\nwhen: the run stated a number it had not read back\n---\n\nMake the agent reopen the artifact it wrote.\n\n## Evidence\n\n- task@step-1\n"}}]},{"text":"<notes>\nwrote 1 entry\n</notes>"}"##;

/// A whole step's script with extra turns bolted on the end.
fn step_plus(extra: &str) -> String {
    format!("{}{}]", whole_step(RUN).trim_end_matches(']'), extra)
}

#[test]
fn a_task_carrying_its_own_answer_key_is_refused_before_any_model_is_asked() {
    // D.2's guard, through the real binary. The message has to name the file and the way out, because the
    // alternative reading of this failure is "tau is broken", and the person it happens to has their own
    // directory in front of them and no reason to suspect the file they wrote themselves.
    let scratch = Scratch::new();
    let task = scratch.work().join("ledger");
    std::fs::create_dir_all(task.join("source")).unwrap();
    std::fs::write(task.join("task.md"), "Add the totals to totals.md, from ledger.csv.\n").unwrap();
    std::fs::write(task.join("source/ledger.csv"), "a,1\nb,2\n").unwrap();
    std::fs::write(task.join("source/answer_key.csv"), "total,3\n").unwrap();
    let harness = write_small_harness(&scratch);

    let ran = scratch.tau(&["harness", "run", task.to_str().unwrap(), harness.to_str().unwrap()]);
    assert_eq!(ran.status, 1, "{}{}", ran.stdout, ran.stderr);
    assert!(ran.stderr.contains("answer_key.csv"), "{}", ran.stderr);
    assert!(ran.stderr.contains("TAU_ALLOW_GRADING_MATERIAL"), "{}", ran.stderr);
    assert!(!task.join("runs").exists(), "nothing was staged: {}", task.join("runs").display());

    // Removing the file makes it an ordinary task again, so the refusal is traceable to one cause.
    std::fs::remove_file(task.join("source/answer_key.csv")).unwrap();
    let script = r#"[{"text":"Wrote it."}]"#;
    let second = scratch.tau_scripted(script, &["harness", "run", task.to_str().unwrap(), harness.to_str().unwrap()]);
    assert_eq!(second.status, 0, "{}{}", second.stdout, second.stderr);
}

#[test]
fn a_reflectors_attribution_table_is_filed_beside_the_tree_it_describes() {
    // Prompt 6 asks for two artifacts, not one: the edit rows and then at most one durable lesson. The
    // rows are what stop a later task from re-deriving the wrong cause, so they have to survive the run —
    // kept beside the adopted harness, where a reader looking at the tree also sees what was actually
    // shown to work in it.
    let scratch = Scratch::new();
    let task = write_task(&scratch);
    let harness = write_small_harness(&scratch);
    let library = scratch.work().join("library");
    std::fs::create_dir_all(library.join("entries")).unwrap();
    std::fs::create_dir_all(library.join("retired")).unwrap();

    let script = step_plus(
        r##",{"toolCalls":[{"name":"write","arguments":{"path":"context/entries/00-adopted.md","content":"---\nslug: task\nkind: adoption\ncomponent: harness\nwhen: a run states a total it never read back\n---\n\nReconcile the columns before aggregating.\n"}}]},{"text":"<edits>\ncomponent: guardrails.md\ncandidates: invariant-1\nchange: added a rule to re-read the artifact before answering\nobserved: invariant-1 opened totals.md at turn 4 and corrected the sum; the reference never reopened\nverdict: helped\n\ncomponent: memory.md\ncandidates: domain-1\nchange: named the amount column\nobserved: nothing separates the two runs\nverdict: confounded\n</edits>\n\n<experience>\ncue: a deliverable that aggregates a column from a second table\nlesson: reconcile named keys before aggregating, in memory.md\nevidence: the guardrails row, turn 4 of invariant-1\nconfidence: medium, one rollout\n</experience>\n\n<notes>\nwrote the task entry\n</notes>"}"##,
    );
    let ran = scratch.tau_scripted(
        &script,
        &["harness", "improve", task.to_str().unwrap(), harness.to_str().unwrap(), "--out", "steps", "--library", library.to_str().unwrap(), "--learn"],
    );
    assert_eq!(ran.status, 0, "{}{}", ran.stdout, ran.stderr);

    // The rows, filed next to the tree and not as a retrievable lesson.
    let edits = std::fs::read_to_string(library.join("entries/task/EDITS.md"));
    let edits = edits.expect("the attribution table should be beside the adopted tree");
    assert!(edits.contains("**guardrails.md**") && edits.contains("**helped**"), "{edits}");
    assert!(edits.contains("**memory.md**") && edits.contains("**confounded**"), "the weak claim survives too — it is the honest one: {edits}");
    assert!(edits.contains("1 helped, 1 confounded"), "the tally is readable: {edits}");
    assert!(!library.join("entries/edits.md").exists() && !library.join("entries/00-edits.md").exists(), "the table is not a lesson entry of its own");

    // The tree, the annotation, and the cue as the retrieval key.
    assert!(library.join("entries/task/harness/guardrails.md").is_file(), "the adopted harness is kept whole");
    let experience = std::fs::read_to_string(library.join("entries/task/EXPERIENCE.md")).unwrap();
    assert!(experience.contains("when: a deliverable that aggregates a column"), "the cue is the key, not the task's wording: {experience}");

    // And the CLI says both are there.
    let shown = scratch.tau(&["harness", "library", library.to_str().unwrap(), "task"]);
    assert_eq!(shown.status, 0, "{}{}", shown.stdout, shown.stderr);
    assert!(shown.stdout.contains("harness"), "the listing names the files it ships: {}", shown.stdout);
}

#[test]
fn a_step_with_a_library_reads_it_then_writes_what_it_learned() {
    let scratch = Scratch::new();
    let task = write_task(&scratch);
    let harness = write_small_harness(&scratch);
    let library = scratch.work().join("library");
    std::fs::create_dir_all(library.join("entries")).unwrap();
    std::fs::create_dir_all(library.join("retired")).unwrap();
    std::fs::write(
        library.join("entries/reopen-the-file.md"),
        "---\nslug: reopen-the-file\nkind: invariant\ncomponent: guardrails\nwhen: the run answered without reading the file it wrote\napplied: 2\ndelivered: 2\n---\n\nReopen the artifact before finishing.\n",
    )
    .unwrap();

    let script = step_plus(EXTRACT_TURNS);
    let ran = scratch.tau_scripted(
        &script,
        &["harness", "improve", task.to_str().unwrap(), harness.to_str().unwrap(), "--out", "steps", "--library", library.to_str().unwrap(), "--learn"],
    );
    assert_eq!(ran.status, 0, "{}{}", ran.stdout, ran.stderr);
    assert!(ran.stdout.contains("Learned: reopen-before-finishing"), "{}", ran.stdout);

    // The digest the step was shown is in the run, so the record shows what the step knew going in.
    let steps = scratch.work().join("steps");
    let run = std::fs::read_dir(&steps).unwrap().map(|entry| entry.unwrap().path()).find(|path| path.is_dir()).expect("one step directory");
    let digest = std::fs::read_to_string(run.join("context/library.md")).unwrap();
    assert!(digest.contains("`reopen-the-file`"), "{digest}");
    assert!(digest.contains("2/2"), "the counters are shown with the claim: {digest}");

    // Using the entry moved it; writing a new one grew the library. The seed above was written in the
    // flat shape a library from before entries shipped harnesses has, and it is read from there fine —
    // but the first write migrates it, so that one slug has one home and one set of counters.
    assert!(!library.join("entries/reopen-the-file.md").exists(), "the flat file is migrated, not left beside its replacement");
    let after = std::fs::read_to_string(library.join("entries/reopen-the-file/EXPERIENCE.md")).unwrap();
    assert!(after.contains("applied: 3"), "the citation should have counted: {after}");
    assert!(after.contains("delivered: 3"), "{after}");
    assert!(library.join("entries/reopen-before-finishing/EXPERIENCE.md").is_file());
    assert!(std::fs::read_to_string(library.join("INDEX.md")).unwrap().contains("reopen-before-finishing"));
    // A fresh entry starts unproven, whatever the draft's front matter said.
    let fresh = std::fs::read_to_string(library.join("entries/reopen-before-finishing/EXPERIENCE.md")).unwrap();
    assert!(fresh.contains("applied: 0") && fresh.contains("delivered: 0"), "{fresh}");
    // And the successor itself is kept: the library is a library of harnesses, not of notes about them.
    let adopted = library.join("entries/task/harness");
    assert!(adopted.is_dir(), "the adopted tree is in the library at {}", adopted.display());
    assert!(library.join("entries/task/EXPERIENCE.md").is_file(), "with its experience beside it");
    assert!(std::fs::read_to_string(library.join("INDEX.md")).unwrap().contains("ships `harness/`"), "the index says which entries ship files");
    // The next step gets those files handed to it, which is the whole point of keeping them.
    let staged = run.join("context/library");
    assert!(!staged.exists(), "this step was shown a prose-only library, so there was nothing to stage: {}", staged.display());

    let shown = scratch.tau(&["harness", "library", library.to_str().unwrap(), "task"]);
    assert_eq!(shown.status, 0, "{}{}", shown.stdout, shown.stderr);
    let printed = shown.stdout.clone();
    assert!(printed.contains("ships") && printed.contains("component file"), "the CLI names the files: {printed}");

    // And the library is readable as a thing.
    let listed = scratch.tau(&["harness", "library", library.to_str().unwrap()]);
    assert_eq!(listed.status, 0, "{}{}", listed.stdout, listed.stderr);
    assert!(listed.stdout.contains("reopen-the-file [invariant] (3/3 held)"), "{}", listed.stdout);
    let one = scratch.tau(&["harness", "library", library.to_str().unwrap(), "reopen-before-finishing"]);
    assert_eq!(one.status, 0, "{}{}", one.stdout, one.stderr);
    assert!(one.stdout.contains("when: the run stated a number"), "{}", one.stdout);
}

#[test]
fn an_unreadable_library_file_is_said_loudly() {
    let scratch = Scratch::new();
    let library = scratch.work().join("library");
    std::fs::create_dir_all(library.join("entries")).unwrap();
    std::fs::write(library.join("entries/reopen-the-file.md"), "---\nslug: ok\nkind: invariant\nwhen: fine\n---\n\nBody.\n").unwrap();
    std::fs::write(library.join("entries/oops.md"), "no front matter\n").unwrap();

    let listed = scratch.tau(&["harness", "library", library.to_str().unwrap()]);
    assert_eq!(listed.status, 1, "a library with a broken entry is not reported as fine: {}{}", listed.stdout, listed.stderr);
    assert!(listed.stderr.contains("oops.md"), "{}", listed.stderr);
    assert!(listed.stdout.contains("Unreadable"), "{}", listed.stdout);
}

/// Copy a directory by hand: the harness machinery can copy a harness, but a test that used it to
/// build its own fixture would be testing the thing under test.
fn copy(source: &Path, destination: &Path) {
    std::fs::create_dir_all(destination).unwrap();
    for entry in std::fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let target = destination.join(entry.file_name());
        if entry.path().is_dir() {
            copy(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}
