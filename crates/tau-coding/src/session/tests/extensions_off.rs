//! Leaving a compiled-in extension out of a run: the user's file, the project's file (only when
//! trusted), and the command line.

use std::sync::Arc;

use super::*;
use crate::extensions::{Extension, ExtensionApi, ExtensionContext};
use crate::session::CodingSession;

/// An extension with one tool and one command, so both of the ways a person can see an extension
/// are checkable.
struct TwoSurface {
    name: &'static str,
}

impl Extension for TwoSurface {
    fn name(&self) -> &str {
        self.name
    }

    fn register(&self, api: &mut ExtensionApi<'_>) {
        let stem = self.name.replace('-', "_");
        api.register_tool(tau_agent::AgentTool::new(
            format!("{stem}_tool"),
            "a tool that does nothing",
            serde_json::json!({}),
            |_arguments: tau_ai::JsonObject, _context: tau_agent::ToolContext| async move { Ok(tau_agent::AgentToolResult::text("done")) },
        ));
        struct Handler;
        impl crate::extensions::CommandHandler for Handler {
            fn run<'a>(&'a self, _args: &'a str, _context: &'a ExtensionContext) -> tau_ai::BoxFuture<'a, Result<Option<String>, String>> {
                Box::pin(async { Ok(None) })
            }
        }
        api.register_command(&format!("{stem}_cmd"), "a command that does nothing", Handler);
    }
}

/// A fixture whose session has these extensions compiled in, which is the only way to ask what a
/// run does with the list it was given.
fn fixture_with(extensions: Vec<Arc<dyn Extension>>) -> Fixture {
    fixture([FakeTurn::text("ok")]).with_extensions(extensions)
}

fn tool_names(session: &CodingSession) -> Vec<String> {
    session.tools().into_iter().map(|tool| tool.name).collect()
}

fn command_names(session: &CodingSession) -> Vec<String> {
    session.extension_commands().into_iter().map(|command| command.name).collect()
}

#[tokio::test]
async fn an_extension_named_in_the_users_config_is_not_used() {
    let fixture = fixture_with(vec![Arc::new(TwoSurface { name: "search" }), Arc::new(TwoSurface { name: "memory" })]);
    let mut options = fixture.options();
    options.config.extensions.off = vec!["search".to_owned()];
    let session = CodingSession::open(options).await.unwrap();

    assert_eq!(session.extension_names(), ["memory"], "the turned-off extension is still listed as in use");
    assert!(!tool_names(&session).contains(&"search_tool".to_owned()), "its tool was offered to the model anyway");
    assert!(!command_names(&session).contains(&"search_cmd".to_owned()), "its command was accepted anyway");
    // The other one is untouched: this is a list of exclusions, not a whitelist.
    assert!(tool_names(&session).contains(&"memory_tool".to_owned()));
}

#[tokio::test]
async fn an_only_list_leaves_out_everything_it_does_not_name() {
    // The mirror of the setting above, for someone who installed nine examples and wants two. It
    // subtracts like `off` does — it cannot reach an extension this binary was not built with.
    let fixture = fixture_with(vec![Arc::new(TwoSurface { name: "search" }), Arc::new(TwoSurface { name: "memory" })]);
    let mut options = fixture.options();
    options.config.extensions.only = Some(vec!["memory".to_owned()]);
    let session = CodingSession::open(options).await.unwrap();

    assert_eq!(session.extension_names(), ["memory"]);
    assert!(!tool_names(&session).contains(&"search_tool".to_owned()), "a tool from an unnamed extension reached the model");
    assert!(tool_names(&session).contains(&"memory_tool".to_owned()));
    // Why it went is carried on the exclusion itself — "`search` … not in the `only` list of
    // <file>" — which is what `tau extensions` prints under "Left out by your settings". An
    // exclusion is not a mistake, so the session says nothing about it, exactly as it says nothing
    // when `off` names an extension that is there. The unit test in `extensions.rs` pins the text.
}

#[tokio::test]
async fn the_command_line_can_narrow_to_the_extensions_it_names() {
    let fixture = fixture_with(vec![Arc::new(TwoSurface { name: "search" }), Arc::new(TwoSurface { name: "memory" })]);
    let mut options = fixture.options();
    options.extensions_only = vec!["search".to_owned()];
    let session = CodingSession::open(options).await.unwrap();

    assert_eq!(session.extension_names(), ["search"], "`--only-extension` did not apply");
    assert!(command_names(&session).contains(&"search_cmd".to_owned()));
    assert!(!command_names(&session).contains(&"memory_cmd".to_owned()));
}

#[tokio::test]
async fn an_only_list_that_names_nothing_in_the_build_says_so_and_keeps_nothing() {
    // The literal meaning is kept — only what you named, and you named nothing that exists — with
    // the mistake said out loud, which is the same deal `off` makes: the setting does what it says
    // and reports the name that matches nothing. Quietly ignoring the list would be worse: the
    // person would go on believing they had narrowed the run to one extension.
    let fixture = fixture_with(vec![Arc::new(TwoSurface { name: "search" })]);
    let mut options = fixture.options();
    options.extensions_only = vec!["memoryy".to_owned()];
    let session = CodingSession::open(options).await.unwrap();

    assert!(session.extension_names().is_empty(), "the allowlist did not narrow: {:?}", session.extension_names());
    let messages: Vec<String> = session.diagnostics().iter().map(|diagnostic| diagnostic.message.clone()).collect();
    assert!(
        messages.iter().any(|message| message.contains("memoryy") && message.contains("no extension of this build")),
        "a name in `only` that matches nothing went unreported: {messages:?}"
    );
}

#[tokio::test]
async fn a_trusted_project_can_leave_an_extension_out() {
    let fixture = fixture_with(vec![Arc::new(TwoSurface { name: "browser" })]);
    std::fs::create_dir_all(fixture.cwd.join(".tau")).unwrap();
    std::fs::write(fixture.cwd.join(".tau/config.toml"), "[extensions]\noff = [\"browser\"]\n").unwrap();

    let mut options = fixture.options();
    options.trust_override = Some(true);
    let session = CodingSession::open(options).await.unwrap();
    assert!(session.extension_names().is_empty(), "the project's own file did not apply");

    // The same project, not trusted: its file is not read for anything.
    let mut options = fixture.options();
    options.trust_override = Some(false);
    let session = CodingSession::open(options).await.unwrap();
    assert_eq!(session.extension_names(), ["browser"], "an untrusted project changed what the run uses");
}

#[tokio::test]
async fn a_setting_in_a_projects_config_is_reported_as_not_read() {
    // Only `[extensions]` is honored from a project. A file that looked like it set a global
    // preference, and did nothing, would be worse than one that could not say it.
    let fixture = fixture_with(vec![Arc::new(TwoSurface { name: "search" })]);
    std::fs::create_dir_all(fixture.cwd.join(".tau")).unwrap();
    std::fs::write(fixture.cwd.join(".tau/config.toml"), "default_model = \"someone-elses-model\"\n[extensions]\noff = [\"search\"]\n").unwrap();

    let mut options = fixture.options();
    options.trust_override = Some(true);
    let session = CodingSession::open(options).await.unwrap();
    let messages: Vec<String> = session.diagnostics().iter().map(|diagnostic| diagnostic.message.clone()).collect();
    assert!(messages.iter().any(|message| message.contains("default_model") && message.contains("not read from a project")), "{messages:?}");
    // The part that is read still took effect, in the same breath as the complaint about the rest.
    assert!(session.extension_names().is_empty(), "{messages:?}");
}

#[tokio::test]
async fn a_name_that_matches_nothing_is_said_out_loud() {
    // The purpose of the setting is removal. A typo that removed nothing has to be visible, or a
    // person keeps believing an extension they meant to turn off is off.
    let fixture = fixture_with(vec![Arc::new(TwoSurface { name: "keep-secrets" })]);
    let mut options = fixture.options();
    options.extensions_off = vec!["keep-sekrets".to_owned()];
    let session = CodingSession::open(options).await.unwrap();

    let messages: Vec<String> = session.diagnostics().iter().map(|diagnostic| diagnostic.message.clone()).collect();
    assert!(
        messages
            .iter()
            .any(|message| message.contains("keep-sekrets") && message.contains("--without-extension") && message.contains("no extension of this build")),
        "an unmatched name passed without a word: {messages:?}"
    );
    assert_eq!(session.extension_names(), ["keep-secrets"]);
}

#[tokio::test]
async fn a_project_file_that_cannot_be_parsed_leaves_the_session_open() {
    // Trusting a project and finding a broken file in it happen together, so a bad
    // `.tau/config.toml` is a warning and not a session that refuses to start.
    let fixture = fixture_with(vec![Arc::new(TwoSurface { name: "search" })]);
    std::fs::create_dir_all(fixture.cwd.join(".tau")).unwrap();
    std::fs::write(fixture.cwd.join(".tau/config.toml"), "[extensions\noff = ").unwrap();

    let mut options = fixture.options();
    options.trust_override = Some(true);
    let session = CodingSession::open(options).await.unwrap();
    let messages: Vec<String> = session.diagnostics().iter().map(|diagnostic| diagnostic.message.clone()).collect();
    assert!(messages.iter().any(|message| message.contains("config.toml")), "{messages:?}");
    // With the file unreadable, its exclusions are simply not known, and the build's default stands.
    assert_eq!(session.extension_names(), ["search"]);
}
