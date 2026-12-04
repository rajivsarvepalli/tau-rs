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
