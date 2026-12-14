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

    fn tau_in(&self, directory: &Path, arguments: &[&str]) -> Run {
        let output = Command::new(env!("CARGO_BIN_EXE_tau"))
            .args(arguments)
            .current_dir(directory)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.root.path().join("home"))
            .env("TAU_HOME", self.root.path().join("home/.tau"))
            // Without this the run re-execs the installed `tau`, which does not know the
            // subcommand and answers `harness components` as a prompt.
            .env("TAU_NO_HANDOVER", "1")
            .output()
            .unwrap();
        Run {
            status: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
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

/// A harness with one of every kind of component, the way the guide shows it.
fn complete_harness(scratch: &Scratch) {
    scratch.write("harness/system-prompt.md", "You are an agent working in this directory.\n");
    scratch.write("harness/guardrails.md", "# Guardrails\n\nNo force pushes.\n");
    scratch.write("harness/memory.md", "# Memory\n\nThe deploy script is `scripts/deploy.sh`.\n");
    scratch.write("harness/tool-guidance.md", "# Tool guidance\n\nPrefer `search` over `bash grep`.\n");
    scratch.write("harness/skills/release-notes/SKILL.md", "---\ndescription: Write release notes\n---\n\nFill in template.md.\n");
    scratch.write("harness/subagents/reviewer/AGENT.md", "---\ndescription: Review a diff\n---\n\nRead the diff, name the risks.\n");
    scratch.write("harness/scripts/deploy.sh", "#!/bin/sh\n# Deploy to staging.\necho deploying\n");
    scratch.write("harness/plugin/permission-gate.md", "---\nextension: permission-gate\ndescription: Ask before writing\n---\n");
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
        "plugin         permission-gate",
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
    assert!(nonsense.stderr.contains("It does: components, validate, diff, init"), "{}", nonsense.stderr);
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
    assert_eq!(plugin["name"], "permission-gate");
    assert_eq!(plugin["activation"], "in the loop");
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
