//! The `bash` tool and a `!` command are documented to run the same shell rules, and the one
//! difference between them is a setting the person wrote. This proves the documented sentence,
//! because nothing else did: the guide describes what a gate sees, and the description was trusted.

use tau_ai::message::blocks_text;

use super::*;

/// A prefix that defines something, because a prefix that only prints would pass a test that never
/// proved the two routes ran the same shell.
const PREFIX: &str = "greet() { echo \"hello $1\"; }";

#[cfg(unix)]
#[tokio::test]
async fn a_command_the_person_ran_themself_gets_the_same_shell_as_the_bash_tool() {
    // The tool route, driven by the model: this is the half the guide was written against.
    let heard = fixture([FakeTurn::tool_call("bash", json!({"command": "greet person", "description": "say hello"})), FakeTurn::text("done")]);
    let mut options = heard.options();
    options.config.shell_command_prefix = Some(PREFIX.to_owned());
    let session = CodingSession::open(options).await.unwrap();
    // The prompt starts a run; the tool result only exists once it has settled.
    let mut events = session.subscribe();
    session.prompt("say hello", PromptOptions::default()).await.unwrap();
    events.until_settled().await;
    let by_tool = results(&session);
    assert!(!by_tool.is_empty(), "the bash tool never ran");
    assert!(by_tool.iter().any(|text| text.contains("hello person")), "the prefix did not reach the bash tool: {by_tool:?}");

    // The `!` route: what the person typed, in the same shell rules, and the same settings.
    let mine = fixture([FakeTurn::text("not asked for anything")]);
    let mut options = mine.options();
    options.config.shell_command_prefix = Some(PREFIX.to_owned());
    let session = CodingSession::open(options).await.unwrap();
    let by_user = session.run_terminal_command("greet person", false).await.unwrap();
    assert!(by_user.output.contains("hello person"), "the prefix did not reach a `!` command: {:?}", by_user.output);
    assert_eq!(by_user.exit_code, Some(0), "{by_user:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn the_prefix_runs_before_every_command_and_not_only_the_first() {
    // The prefix is text run ahead of each command rather than a file sourced once per session, so
    // what it defines is there for the first command and for the tenth. A shared shell would have
    // made the second test below pass for the wrong reason.
    let fixture = fixture([FakeTurn::text("unused")]);
    let mut options = fixture.options();
    options.config.shell_command_prefix = Some("MARKER=one".to_owned());
    let session = CodingSession::open(options).await.unwrap();

    for attempt in 1..=2 {
        let run = session.run_terminal_command("echo \"${MARKER:-unset}\"", false).await.unwrap();
        assert_eq!(run.output.trim(), "one", "the {attempt}th command did not see the prefix: {:?}", run.output);
    }
}

/// The text of every tool result in the conversation, which is where a blocked or an executed call
/// leaves what happened.
fn results(session: &CodingSession) -> Vec<String> {
    session.messages().iter().filter_map(|message| message.as_tool_result()).map(|result| blocks_text(&result.content)).collect()
}
