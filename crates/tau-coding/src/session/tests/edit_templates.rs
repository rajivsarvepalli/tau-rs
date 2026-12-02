//! Editing a prompt template's expansion before it goes, two ways: the file's own `edit:`, and
//! the `/edit` command.

use super::*;
use crate::commands::FrontendAction;
use crate::prompt_templates::PromptTemplate;
use crate::session::CodingSession;

/// Put a template in the user's `prompts/` directory, the way a person would.
fn write_template(fixture: &Fixture, text: &str) {
    let directory = fixture.paths.home.join("prompts");
    std::fs::create_dir_all(&directory).unwrap_or_else(|error| panic!("{directory:?}: {error}"));
    std::fs::write(directory.join("commit.md"), text).unwrap_or_else(|error| panic!("{error}"));
}

/// The text of what a command answered, panicking on the other two outcomes so a test that
/// expects an answer cannot pass by getting something else.
fn answered(outcome: crate::commands::CommandOutcome) -> String {
    match outcome {
        crate::commands::CommandOutcome::Done(text) => text.unwrap_or_else(|| panic!("a command answered with nothing")),
        other => panic!("expected an answer, got {other:?}"),
    }
}

const DRAFT: &str = "---\ndescription: Draft a commit message\nedit: true\n---\nSummarize what changed in $1.\n";

async fn open(fixture: &Fixture) -> CodingSession {
    CodingSession::open(fixture.options()).await.unwrap_or_else(|error| panic!("{error}"))
}

#[tokio::test]
async fn a_template_marked_for_editing_is_not_sent_when_it_is_typed() {
    let fixture = fixture([FakeTurn::text("unused")]);
    write_template(&fixture, DRAFT);
    let session = open(&fixture).await;

    // The newline is the file's own last line, and it is kept: trimming here would make the
    // composed text differ from what the same template sends when it is *not* marked for editing.
    assert_eq!(session.template_to_edit("/commit src/x.rs").as_deref(), Some("Summarize what changed in src/x.rs.\n"));
    // The message it would have sent is not in the conversation: the frontend that asks this
    // question puts the answer in the input instead, and this is the session's half of that.
    assert!(roles(&session).is_empty());
}

#[tokio::test]
async fn a_template_without_the_flag_is_still_a_thing_you_send() {
    // The default is the whole point of the flag: adding it changes one behavior, and leaving it
    // out must not turn every existing template into a draft.
    let fixture = fixture([FakeTurn::text("unused")]);
    write_template(&fixture, "---\ndescription: Review\ntitle: x\n---\nReview $1.\n");
    let session = open(&fixture).await;
    assert_eq!(session.template_to_edit("/commit src/x.rs"), None, "a template with an unrelated front matter key was read as wanting editing");
}

#[tokio::test]
async fn editing_one_that_does_not_exist_names_the_word_that_was_not_found() {
    let fixture = fixture([FakeTurn::text("unused")]);
    let session = open(&fixture).await;
    let output = answered(session.run_command("/edit commit src/x.rs").await.unwrap());
    assert!(output.contains("commit"), "{output}");
    assert!(output.contains("/prompts"), "the answer should say where to look: {output}");
    assert!(session.template_to_edit("/anything").is_none());
}

#[tokio::test]
async fn the_edit_command_expands_the_same_way_the_template_itself_does() {
    let fixture = fixture([FakeTurn::text("unused")]);
    // No `edit:` here, so the only way this template gets edited is by asking for it.
    write_template(&fixture, "---\ndescription: Review a change\n---\nReview $1 for ${@:2}.\n");
    let session = open(&fixture).await;

    let outcome = session.run_command("/edit commit src/parser.rs error handling").await.unwrap();
    let crate::commands::CommandOutcome::Frontend(FrontendAction::Compose(text)) = outcome else {
        panic!("`/edit` did not hand the text to the frontend: {outcome:?}");
    };
    assert_eq!(text, "Review src/parser.rs for error handling.\n");
    // The same line typed bare renders identically, which is the pair of guarantees the command
    // exists to keep: one expansion rule, whichever way the text was asked for.
    assert_eq!(session.expand_prompt_text("/commit src/parser.rs error handling").unwrap(), text);
    assert!(session.template_to_edit("/commit src/parser.rs").is_none(), "a template without the flag must still send on the bare path");
}

#[tokio::test]
async fn the_edit_command_with_no_arguments_asks_which_one() {
    let fixture = fixture([FakeTurn::text("unused")]);
    let session = open(&fixture).await;
    let output = answered(session.run_command("/edit").await.unwrap());
    assert!(output.contains("Which template"), "{output}");
}

#[test]
fn a_project_may_carry_a_template_that_wants_editing() {
    // The flag is read from wherever templates come from; a project's own directory is one of
    // them, subject to the same trust rule as its skills.
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("project");
    let directory = cwd.join(".tau").join("prompts");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("commit.md"), DRAFT).unwrap_or_else(|error| panic!("{error}"));
    let paths = crate::paths::TauPaths::new(root.path().join("home/.tau"), root.path().join("home/.agents"));
    let resources = crate::resources::ResourcePaths::new(paths, &cwd, true);
    let (templates, problems) = crate::prompt_templates::load_prompt_templates(&resources, &crate::commands::reserved_command_names());
    assert!(problems.is_empty(), "{problems:?}");
    let commit: &PromptTemplate = templates
        .iter()
        .find(|template| template.name == "commit")
        .unwrap_or_else(|| panic!("names: {:?}", templates.iter().map(|t| &t.name).collect::<Vec<_>>()));
    assert!(commit.edit, "a project's template lost its flag");
}
