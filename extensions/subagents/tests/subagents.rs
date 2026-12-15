//! A question asked of a second session: what comes back, what stays out, and what each bound does.
//!
//! The scripted provider is shared by the parent and the child — the child inherits the parent's
//! provider, which is the point of `ExtensionSession::provider_override` — so the script is the
//! conversation of both, in the order they asked. Turn one is the parent's tool call, turn two the
//! child's answer, turn three the parent's.

#![allow(clippy::unwrap_used)]

use serde_json::json;
use tau_agent::AgentMessage;
use tau_coding::testing::ScriptedSession;
use tau_coding::testing::fake::FakeTurn;

use tau_ext_subagent::extension;

/// The text the parent was given back for its `subagent` call.
fn answers(scripted: &ScriptedSession) -> Vec<String> {
    scripted
        .session
        .messages()
        .iter()
        .filter_map(|message| match message.as_ref() {
            AgentMessage::ToolResult(result) if result.tool_name == "subagent" => Some(result.text()),
            _ => None,
        })
        .collect()
}

/// Ask the session a slash command and take what it answered.
async fn run(scripted: &ScriptedSession, command: &str) -> String {
    match scripted.session.run_command(command).await.unwrap() {
        tau_coding::commands::CommandOutcome::Done(Some(answer)) => answer,
        other => panic!("{command} answered {other:?}"),
    }
}

fn tool_names(request: &tau_ai::StreamRequest) -> Vec<String> {
    let mut names: Vec<String> = request.tools.iter().map(|tool| tool.name.clone()).collect();
    names.sort();
    names
}

#[tokio::test]
async fn a_question_is_answered_in_a_context_of_its_own() {
    let scripted = ScriptedSession::open(
        vec![
            FakeTurn::tool_call("subagent", json!({"task": "Where is the retry loop, and what does it catch?"})),
            FakeTurn::text("src/gateway/retry.py:12 catches 502 and re-sends the capture."),
            FakeTurn::text("It is at retry.py:12."),
        ],
        vec![extension()],
    )
    .await
    .unwrap();
    scripted.ask("find the retry loop").await.unwrap();

    let said = answers(&scripted);
    assert_eq!(said.len(), 1, "{said:?}");
    // The answer arrives, and arrives labelled: whose words these are, and what they cost.
    assert!(said[0].contains("src/gateway/retry.py:12 catches 502"), "{}", said[0]);
    assert!(said[0].starts_with("Subagent on scripted/scripted-model answered in 1 responses, 0 tool calls"), "{}", said[0]);
    assert!(said[0].contains("cost unknown"), "nothing priced this: {}", said[0]);

    // Two requests were made, and the second is the child's: it asks with the brief appended to the
    // ordinary prompt, and its own question is the only conversation it has.
    let requests = scripted.provider.requests();
    assert_eq!(requests.len(), 3, "{requests:?}");
    let (parent_before, child, parent_after) = (&requests[0], &requests[1], &requests[2]);
    assert!(child.system.contains("You are a subagent"), "{}", child.system);
    assert!(!parent_before.system.contains("You are a subagent"), "the parent was never told any of this");
    // The child sees its task and nothing else: no parent transcript, no project instructions.
    assert_eq!(child.messages.len(), 1, "the brief is in the system prompt, the task is the message");
    assert!(child.messages[0].text().contains("Where is the retry loop"), "{:?}", child.messages);
    assert!(!parent_after.messages.iter().any(|message| message.text().contains("You are a subagent")), "the child's context stayed with it");

    // And what the child could have done is settled before it started: it cannot edit, and it
    // cannot ask a question of its own.
    assert_eq!(tool_names(child), ["bash", "read"], "the default is to look, not to touch");
}

#[tokio::test]
async fn the_tools_a_child_may_use_are_the_ones_it_was_given() {
    let scripted = ScriptedSession::open(
        vec![
            FakeTurn::tool_call("subagent", json!({"task": "Rename the module.", "tools": ["read", "edit", "subagent"]})),
            FakeTurn::text("Renamed it."),
            FakeTurn::text("done"),
        ],
        vec![extension()],
    )
    .await
    .unwrap();
    scripted.ask("rename the module").await.unwrap();

    let child = &scripted.provider.requests()[1];
    // `subagent` is asked for and never given: a question that could open another would be a tree
    // of sessions nobody asked for, running on a budget nobody set.
    assert_eq!(tool_names(child), ["edit", "read"], "what was asked for, minus what a child may not have");
}

#[tokio::test]
async fn a_child_that_runs_out_of_time_says_so_with_what_it_had() {
    let scripted = ScriptedSession::open(
        vec![
            FakeTurn::tool_call("subagent", json!({"task": "Read the whole repository.", "timeoutSeconds": 1})),
            // The child's answer arrives after its own limit, so it never reaches the parent.
            FakeTurn::text("here is the third of it").with_delay(std::time::Duration::from_secs(30)),
            FakeTurn::text("The subagent ran out of time; ask it again for less."),
        ],
        vec![extension()],
    )
    .await
    .unwrap();
    scripted.ask("survey the repository").await.unwrap();

    let said = answers(&scripted);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("ran out of time"), "{}", said[0]);
    assert!(said[0].contains("1-second limit"), "{}", said[0]);
    assert!(said[0].contains("may be a part of what it would have said"), "{}", said[0]);
    // Nothing was invented to fill the gap: the parent is told there is no answer.
    assert!(said[0].contains("(nothing to report: ran out of time)"), "{}", said[0]);
}

#[tokio::test]
async fn an_empty_task_costs_nothing_because_nothing_starts() {
    let scripted =
        ScriptedSession::open(vec![FakeTurn::tool_call("subagent", json!({"task": "   "})), FakeTurn::text("I asked it nothing.")], vec![extension()])
            .await
            .unwrap();
    scripted.ask("go on").await.unwrap();
    // Refused as a failed tool call, with the reason in its text: the model has to be able to read
    // what it did wrong and ask again properly.
    let refused = scripted.tool_results();
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert!(refused[0].1, "the empty task is an error, not an answer: {refused:?}");
    assert!(refused[0].0.contains("`task` is the question"), "{:?}", refused[0]);

    // One request only: the parent's. The refusal is the tool's own, before a session was opened.
    // The parent asked twice — once to call the tool, once to say what it made of the refusal — and
    // no child session was opened at all: the brief appears only in a child's system prompt.
    assert_eq!(scripted.provider.requests().len(), 2, "the parent still finished its own turn");
    assert!(!scripted.provider.requests().iter().any(|request| request.system.contains("You are a subagent")), "nothing was asked of a child");
}

#[tokio::test]
async fn the_turn_limit_reaches_the_child_and_not_only_the_parent() {
    // The same bound `--max-turns` puts on a run, put on the child: one question that needs forty
    // reads must stop at the number the caller wrote down, not at whatever the model feels like.
    let scripted = ScriptedSession::open(
        vec![
            FakeTurn::tool_call("subagent", json!({"task": "Look at everything.", "maxTurns": 1})),
            // The child's one allowed request: a tool call, so it has said nothing yet.
            FakeTurn::tool_call("read", json!({"path": "Cargo.toml"})),
            FakeTurn::text("It stopped at its limit."),
        ],
        vec![extension()],
    )
    .await
    .unwrap();
    scripted.ask("look at everything").await.unwrap();

    // The child's requests are the ones carrying its brief, and there is exactly one.
    let children: Vec<usize> =
        scripted.provider.requests().iter().enumerate().filter(|(_, request)| request.system.contains("You are a subagent")).map(|(index, _)| index).collect();
    assert_eq!(children.len(), 1, "the child stopped at one request, not wherever it would have gone: {children:?}");

    // And the parent is told why there is no answer, in the words the run itself used, so it can
    // raise the bound instead of guessing that the child found nothing.
    let said = answers(&scripted);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("nothing to report"), "{}", said[0]);
    assert!(said[0].contains("max_turns"), "the reason travels with the answer:\n{}", said[0]);
}

/// The run is written down where the session can read it back: the child is not saved, and Tau's
/// own totals read the files on disk, so this record is the only trace a question leaves.
#[tokio::test]
async fn a_child_run_is_recorded_in_the_session_that_asked_for_it() {
    let scripted = ScriptedSession::open(
        vec![
            FakeTurn::tool_call("subagent", json!({"task": "Where does the rate limiter watch the queue?"})),
            FakeTurn::text("limiter.py:44."),
            FakeTurn::text("It is limiter.py:44."),
        ],
        vec![extension()],
    )
    .await
    .unwrap();
    scripted.ask("find the limiter").await.unwrap();

    let said = run(&scripted, "/subagents").await;
    // The question, the outcome and the figures, in the session that will still exist tomorrow.
    assert!(said.contains("Subagents asked in this session: 1"), "{said}");
    assert!(said.contains("answered"), "{said}");
    assert!(said.contains("Where does the rate limiter watch the queue?"), "{said}");
    assert!(said.contains("scripted/scripted-model"), "{said}");
    assert!(said.contains("cost unknown"), "an unpriced model is not shown as free: {said}");
    // And it says where these numbers are *not*, which is the thing a person comparing costs needs.
    assert!(said.contains("not saved") && said.contains("adds them in"), "the limits of the record, and where they end: {said}");

    // The question text lives in the session's own entries, so `tau sessions --query`
    // can find a session by a question it asked somewhere else.
    let found = scripted.session.custom_data("subagent");
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0]["task"].as_str().unwrap().contains("rate limiter"), "{:?}", found[0]);
    assert_eq!(found[0]["outcome"], "answered", "{:?}", found[0]);
}

#[tokio::test]
async fn two_runs_add_up_and_an_unpriced_one_takes_the_total_off() {
    let scripted = ScriptedSession::open(
        vec![
            FakeTurn::tool_call("subagent", json!({"task": "first question"})),
            FakeTurn::text("a"),
            FakeTurn::tool_call("subagent", json!({"task": "second question"})),
            FakeTurn::text("b"),
            FakeTurn::text("both answered"),
        ],
        vec![extension()],
    )
    .await
    .unwrap();
    scripted.ask("ask twice").await.unwrap();

    let said = run(&scripted, "/subagents").await;
    assert!(said.contains("Subagents asked in this session: 2"), "{said}");
    assert!(said.contains("1.") && said.contains("2."), "each run is its own line: {said}");
    assert!(said.contains("total:"), "{said}");
    assert!(said.contains("cost unknown"), "{said}");
}

#[tokio::test]
async fn a_session_that_asked_nothing_says_so() {
    let scripted = ScriptedSession::open(vec![FakeTurn::text("no questions asked")], vec![extension()]).await.unwrap();
    scripted.ask("get on with it").await.unwrap();
    let said = run(&scripted, "/subagents").await;
    assert!(said.starts_with("No subagent has been asked anything in this session."), "{said}");
    // An argument is answered rather than ignored, because `/subagents extra` looks like it means
    // something and quietly doing otherwise is the worst reply.
    let extra = run(&scripted, "/subagents extra").await;
    assert!(extra.contains("takes no arguments"), "{extra}");
}

#[tokio::test]
async fn the_transcript_shows_which_question_was_asked_and_what_came_back() {
    use tau_coding::extensions::prelude::ToolRenderer;
    use tau_coding::extensions::{ToolCallView, ToolResultView};

    let scripted = ScriptedSession::open(vec![FakeTurn::text("nothing")], vec![extension()]).await.unwrap();
    let arguments = scripted.session.messages();
    let _ = arguments;
    let renderer = tau_ext_subagent::SubagentRenderer;
    let call = serde_json::json!({"task": "Which files touch the payment gateway?", "timeoutSeconds": 90});
    let object = match call {
        serde_json::Value::Object(map) => map,
        other => panic!("{other}"),
    };
    let view = ToolCallView { name: "subagent", arguments: &object, title: "subagent", cwd: &scripted.cwd };
    let line = renderer.render_call(&view).expect("a call with a task renders");
    assert!(line.contains("Which files touch the payment gateway?"), "{line}");
    assert!(line.contains("90s limit"), "the bound belongs on the line: {line}");

    let answer = "Subagent on scripted/scripted-model answered in 1 responses, 0 tool calls, 0 in / 0 out (cost unknown).\n\nIt is in gateway.py:12, and the tests are next to it.";
    let result = ToolResultView { name: "subagent", text: answer, details: &serde_json::Value::Null, submitted: false, is_error: false, expanded: false };
    let rendered = renderer.render_result(&result).expect("an answer renders");
    assert!(rendered.starts_with("Subagent on scripted/scripted-model answered"), "{rendered}");
    assert!(rendered.contains("gateway.py:12"), "the collapsed view still shows the finding: {rendered}");
    // Opening the fold gives the whole thing back, which is what a fold promises.
    let opened = ToolResultView { name: "subagent", text: answer, details: &serde_json::Value::Null, submitted: false, is_error: false, expanded: true };
    assert!(renderer.render_result(&opened).is_none(), "expanded means the raw text");
    let refused = ToolResultView {
        name: "subagent",
        text: "`task` is the question the child is given, and it is empty.",
        details: &serde_json::Value::Null,
        submitted: false,
        is_error: true,
        expanded: false,
    };
    assert!(renderer.render_result(&refused).is_none(), "a refusal is not summarised");
}

/// `/subagents` is the extension's name; a built-in answering to it would shadow it.
#[test]
fn subagents_is_a_name_no_built_in_command_answers_to() {
    let reserved = tau_coding::commands::reserved_command_names();
    for name in ["subagents", "subagent"] {
        assert!(!reserved.contains(&name), "{name} belongs to a built-in command");
    }
}
