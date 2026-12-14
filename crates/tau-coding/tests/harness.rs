//! Mounting a harness directory into a session: what the model is given, what overrides what, and
//! what is said out loud when a harness asks for something the run does not have.
//!
//! The scripted session is a real one — real prompt, real tools, real resources — with a model made
//! of a list of answers, so what these tests assert is what a run would actually send.

#![allow(clippy::unwrap_used)]

use std::fs;
use std::path::Path;
use std::sync::Arc;

use tau_ai::providers::fake::FakeProvider;
use tau_coding::extensions::{Extension, ExtensionApi};
use tau_coding::session::{CodingSession, SessionOptions, SessionTarget};
use tau_coding::testing::scripted_options;

/// A harness with one of every component except a subagent, which one test adds on its own.
fn content() -> Vec<(&'static str, &'static str)> {
    vec![
        ("system-prompt.md", "You are the deploy agent for this repository.\n"),
        ("guardrails.md", "Never force-push.\n"),
        ("memory.md", "- The staging host is `edge-2`.\n"),
        ("tool-guidance.md", "Run `bash` from the repository root.\n"),
        ("skills/roll-back/SKILL.md", "---\ndescription: Undo the last deploy\n---\n1. Read the deploy log.\n"),
        ("scripts/status.sh", "#!/bin/sh\n# Print what is deployed.\n"),
        ("plugin/guard.md", "---\nextension: keep-secrets\ndescription: Refuse to read a private file\n---\n"),
    ]
}

fn write_files(root: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        let target = root.join(path);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, text).unwrap();
    }
}

/// The options for an ephemeral session in `project`, with the harness at `harness` mounted.
fn options(project: &Path, harness: &Path) -> SessionOptions {
    let provider = FakeProvider::new(vec![]);
    let mut options = scripted_options(project, &provider).unwrap();
    options.harness = Some(harness.to_path_buf());
    options.target = SessionTarget::Ephemeral;
    options
}

/// Write `files` as a harness and open a session with it mounted. Both directories live as long as
/// the returned session.
async fn mount(files: Vec<(&str, &str)>, extensions: Vec<Arc<dyn Extension>>) -> (CodingSession, tempfile::TempDir, tempfile::TempDir) {
    let harness = tempfile::tempdir().unwrap();
    write_files(harness.path(), &files);
    let project = tempfile::tempdir().unwrap();
    let mut options = options(project.path(), harness.path());
    options.extensions = extensions;
    let session = CodingSession::open(options).await.unwrap();
    (session, project, harness)
}

fn harness_of(session: &CodingSession) -> tau_coding::harness::Harness {
    session.mounted_harness().expect("a harness was mounted for this session")
}

fn harness_notes(session: &CodingSession) -> Vec<String> {
    session.diagnostics().into_iter().filter(|note| note.kind == "harness").map(|note| note.message).collect()
}

#[tokio::test]
async fn a_mounted_harness_becomes_what_the_model_is_given() {
    let (session, _project, _harness) = mount(content(), Vec::new()).await;
    let prompt = session.system_prompt();

    assert!(prompt.text.contains("You are the deploy agent for this repository."), "the harness does not own the prompt:\n{}", prompt.text);
    assert!(!prompt.text.contains("expert coding assistant"), "Tau's default prompt is still in front of the harness's");
    assert!(prompt.text.contains("Never force-push."));
    assert!(prompt.text.contains("The staging host is `edge-2`"));
    assert!(prompt.text.contains("Run `bash` from the repository root."));
    // A script is named with what it does, because the agent has to decide to run it.
    assert!(prompt.text.contains("`scripts/status.sh`: Print what is deployed."));
    // Skills from the harness are advertised the way every other skill is: Tau's own index.
    assert!(prompt.text.contains("<available_skills>"), "{}", prompt.text);
    assert_eq!(session.skills().iter().map(|skill| skill.name.as_str()).collect::<Vec<_>>(), ["roll-back"]);

    // Every part says where it came from: that is what `/system` shows, and what keeps a harness
    // you cannot traced from being a problem you have to fix twice.
    let sources: Vec<String> = prompt.sources.iter().map(|source| source.source.clone()).collect();
    assert!(sources.iter().any(|source| source.ends_with("system-prompt.md")), "{sources:?}");
    assert!(sources.iter().any(|source| source.ends_with("guardrails.md")), "{sources:?}");
    assert!(sources.iter().any(|source| source.ends_with("scripts")), "{sources:?}");
    assert_eq!(harness_of(&session).components().len(), 7);
}

#[tokio::test]
async fn a_mounted_harness_outranks_a_skill_of_the_same_name() {
    let harness = tempfile::tempdir().unwrap();
    write_files(harness.path(), &content());
    let project = tempfile::tempdir().unwrap();
    // The same skill name, worded differently, at the user layer: the harness was chosen for this
    // run, so it is the one that answers.
    write_files(&project.path().join("home/.tau"), &[("skills/roll-back/SKILL.md", "---\ndescription: The user's own\n---\nOld way.\n")]);
    let session = CodingSession::open(options(project.path(), harness.path())).await.unwrap();
    let skill = session.skills().into_iter().find(|skill| skill.name == "roll-back").unwrap();
    assert_eq!(skill.description.as_deref(), Some("Undo the last deploy"), "the harness's skill did not win: {skill:?}");
    assert!(skill.path.starts_with(harness_of(&session).root()));
}

#[tokio::test]
async fn a_prompt_given_on_the_command_line_outranks_the_harness_and_says_so() {
    let harness = tempfile::tempdir().unwrap();
    write_files(harness.path(), &content());
    let project = tempfile::tempdir().unwrap();
    let mut options = options(project.path(), harness.path());
    options.system_prompt = Some("What the person typed.".to_owned());
    let session = CodingSession::open(options).await.unwrap();

    let prompt = session.system_prompt();
    assert!(prompt.text.starts_with("What the person typed."), "a flag is a person speaking, and outranks a file");
    // The rest of the harness still mounts: the guardrails are not the prompt.
    assert!(prompt.text.contains("Never force-push."));
    let notes = harness_notes(&session);
    assert!(notes.iter().any(|note| note.contains("--system-prompt")), "{notes:?}");
}

#[tokio::test]
async fn what_a_harness_asks_for_that_the_run_lacks_is_reported_to_the_session() {
    let (session, _project, _harness) = mount(content(), Vec::new()).await;
    let messages = harness_notes(&session);
    assert!(messages.iter().any(|message| message.contains("keep-secrets")), "{messages:?}");
    assert!(
        !messages.iter().any(|message| message.contains("is not one of the eight") || message.contains("carried as data")),
        "a well-formed harness reports only what the run lacks: {messages:?}"
    );

    // The same harness, with the named extension in the run, is silent about the plugin.
    let (with, _project, _harness) = mount(content(), vec![Arc::new(Guard)]).await;
    let messages = harness_notes(&with);
    assert!(!messages.iter().any(|message| message.contains("keep-secrets")), "{messages:?}");
}

#[tokio::test]
async fn subagent_definitions_are_reported_once_by_what_can_use_them() {
    let mut files = content();
    files.push(("subagents/auditor/AGENT.md", "---\ndescription: Read the diff and say what is wrong with it\n---\nLook at the change.\n"));
    let (session, _project, _harness) = mount(files, Vec::new()).await;
    let messages = harness_notes(&session);
    assert!(messages.iter().any(|message| message.contains("subagent definition") && message.contains("nothing in this run can delegate")), "{messages:?}");
    assert_eq!(harness_of(&session).subagents().len(), 1, "the definition is carried whether or not it is reachable");
}

#[tokio::test]
async fn a_harness_that_is_not_a_directory_refuses_the_run() {
    let project = tempfile::tempdir().unwrap();
    let missing = project.path().join("typo");
    let error = CodingSession::open(options(project.path(), &missing)).await.unwrap_err().to_string();
    assert!(error.contains("no harness at"), "a run that silently dropped the harness would be a lie: {error}");
}

#[tokio::test]
async fn reloading_reads_the_harness_again() {
    let (session, _project, _harness) = mount(content(), Vec::new()).await;
    assert!(!session.system_prompt().text.contains("Never delete a file you have not read."));

    // Editing a harness is the whole point of it being files; `/reload` is when a running session
    // notices, and the edit is what the next turn is built from.
    fs::write(harness_of(&session).root().join("guardrails.md"), "Never delete a file you have not read.\n").unwrap();
    let summary = session.reload().await.unwrap();
    assert!(summary.system_prompt_changed);
    assert!(session.system_prompt().text.contains("Never delete a file you have not read."));
}

#[tokio::test]
async fn resources_names_the_mount_and_what_it_costs() {
    use tau_coding::commands::CommandOutcome;

    let (session, _project, _harness) = mount(content(), Vec::new()).await;
    let CommandOutcome::Done(Some(report)) = session.run_command("/resources").await.unwrap() else {
        panic!("/resources answers with text");
    };
    // The mount is the first thing said, because it decides what the lines under it mean.
    assert!(report.starts_with("Harness: "), "{report}");
    assert!(report.contains("B always on across 4 file(s)"), "the cost of the mount belongs in the line: {report}");

    // A session with no harness says nothing about one.
    let provider = FakeProvider::new(vec![]);
    let project = tempfile::tempdir().unwrap();
    let plain = CodingSession::open(scripted_options(project.path(), &provider).unwrap()).await.unwrap();
    let CommandOutcome::Done(Some(plain)) = plain.run_command("/resources").await.unwrap() else {
        panic!("/resources answers with text");
    };
    assert!(!plain.contains("Harness:"), "an absent harness is not a finding:\n{plain}");
}

/// Stands in for a compiled-in extension a harness's `plugin/` names. A declaration names an
/// extension and mounts nothing else; what the extension does is its own business.
struct Guard;

impl Extension for Guard {
    fn name(&self) -> &str {
        "keep-secrets"
    }

    fn register(&self, _api: &mut ExtensionApi<'_>) {}
}
