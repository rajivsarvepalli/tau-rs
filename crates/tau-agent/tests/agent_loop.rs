//! Behaviour of the agent loop, driven by a scripted provider.

#![allow(clippy::unwrap_used)]

mod common;

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Concurrency, echo_tool, harness, kinds, object, roles, sleep_tool, tool_results};
use futures_util::StreamExt;
use serde_json::json;
use tau_agent::{
    AgentEvent, AgentHooks, AgentMessage, AgentTool, AgentToolResult, AgentTurnContext, ToolContext, ToolExecutionMode, ToolGate, ToolOutcome, TurnDecision,
    TurnSettings,
};
use tau_ai::providers::fake::FakeTurn;
use tau_ai::{BoxFuture, CancellationToken, JsonObject, Message, StopReason, ToolCall};

#[tokio::test]
async fn a_text_response_is_one_turn() {
    let (harness, provider) = harness(vec![FakeTurn::text("Hello there")], vec![]);
    let events = harness.prompt(AgentMessage::user("hi")).unwrap().collect().await;
    common::assert_well_formed("a run", &events);
    assert_eq!(
        kinds(&events),
        ["agent_start", "turn_start", "message_start:user", "message_end:user", "message_start:assistant", "message_end:assistant", "turn_end", "agent_end"]
    );
    assert!(events.iter().any(|event| matches!(event, AgentEvent::MessageUpdate { .. })));
    let messages = harness.messages();
    assert_eq!(roles(&messages), ["user", "assistant"]);
    let assistant = messages[1].as_assistant().unwrap();
    assert_eq!(assistant.text(), "Hello there");
    assert!(assistant.timing.is_some(), "the loop measures provider time");
    let request = &provider.requests()[0];
    assert_eq!((request.model.as_str(), request.system.as_str()), ("fake-model", "system prompt"));
    assert_eq!(request.messages.len(), 1);
    let Some(AgentEvent::AgentEnd { messages: new_messages }) = events.last() else { panic!() };
    assert_eq!(new_messages.len(), 2);
    assert!(!harness.is_running());
}

#[tokio::test]
async fn tool_results_go_back_to_the_model() {
    let (harness, provider) = harness(vec![FakeTurn::tool_call("echo", json!({"text": "ping"})), FakeTurn::text("done")], vec![echo_tool()]);
    let events = harness.prompt(AgentMessage::user("go")).unwrap().collect().await;
    common::assert_well_formed("a run", &events);
    assert_eq!(
        kinds(&events),
        [
            "agent_start",
            "turn_start",
            "message_start:user",
            "message_end:user",
            "message_start:assistant",
            "message_end:assistant",
            "tool_execution_start:fake_call_0",
            "tool_execution_end:fake_call_0",
            "message_start:toolResult",
            "message_end:toolResult",
            "turn_end",
            "turn_start",
            "message_start:assistant",
            "message_end:assistant",
            "turn_end",
            "agent_end"
        ]
    );
    assert_eq!(roles(&harness.messages()), ["user", "assistant", "toolResult", "assistant"]);
    let second = &provider.requests()[1];
    let Message::ToolResult(result) = &second.messages[2] else { panic!() };
    assert_eq!(result.text(), "ping");
    assert_eq!(second.tools[0].name, "echo");
    let turn_ends: Vec<usize> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::TurnEnd { tool_results, .. } => Some(tool_results.len()),
            _ => None,
        })
        .collect();
    assert_eq!(turn_ends, [1, 0]);
}

#[tokio::test]
async fn tools_of_one_message_run_side_by_side_and_results_keep_call_order() {
    let concurrency = Arc::new(Concurrency::default());
    let turn = FakeTurn::tool_call("nap", json!({"ms": 150, "tag": "slow"})).with_tool_call("nap", json!({"ms": 10, "tag": "fast"}));
    let (harness, _) = harness(vec![turn, FakeTurn::text("ok")], vec![sleep_tool("nap", Arc::clone(&concurrency))]);
    let events = harness.prompt(AgentMessage::user("go")).unwrap().collect().await;
    common::assert_well_formed("a run", &events);
    assert_eq!(concurrency.peak.load(Ordering::SeqCst), 2, "both calls were running at once");
    let names = kinds(&events);
    let position = |name: &str| names.iter().position(|kind| kind == name).unwrap();
    assert!(position("tool_execution_end:fake_call_1") < position("tool_execution_end:fake_call_0"), "the fast call reports its end first: {names:?}");
    assert_eq!(tool_results(&harness.messages()), [("slept slow".to_owned(), false), ("slept fast".to_owned(), false)]);
}

#[tokio::test]
async fn a_sequential_tool_makes_the_whole_batch_sequential() {
    let concurrency = Arc::new(Concurrency::default());
    let turn = FakeTurn::tool_call("nap", json!({"ms": 30, "tag": "a"})).with_tool_call("ask", json!({"ms": 5, "tag": "b"}));
    let tools = vec![sleep_tool("nap", Arc::clone(&concurrency)), sleep_tool("ask", Arc::clone(&concurrency)).sequential()];
    let (harness, _) = harness(vec![turn, FakeTurn::text("ok")], tools);
    harness.prompt(AgentMessage::user("go")).unwrap().collect().await;
    assert_eq!(concurrency.peak.load(Ordering::SeqCst), 1);
    assert_eq!(*concurrency.order.lock().unwrap(), ["start:a", "end:a", "start:b", "end:b"]);

    let (harness, _) = common::harness(
        vec![FakeTurn::tool_call("nap", json!({"ms": 20, "tag": "a"})).with_tool_call("nap", json!({"ms": 5, "tag": "b"})), FakeTurn::text("ok")],
        vec![sleep_tool("nap", Arc::new(Concurrency::default()))],
    );
    harness.update_config(|config| config.tool_execution = ToolExecutionMode::Sequential);
    let events = harness.prompt(AgentMessage::user("go")).unwrap().collect().await;
    common::assert_well_formed("a run", &events);
    let names = kinds(&events);
    let position = |name: &str| names.iter().position(|kind| kind == name).unwrap();
    assert!(position("tool_execution_end:fake_call_0") < position("tool_execution_start:fake_call_1"));
}

#[tokio::test]
async fn tool_progress_is_delivered_while_the_tool_is_still_running() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let tool_gate = Arc::clone(&gate);
    let tool = AgentTool::new("build", "Build.", json!({"type": "object"}), move |_arguments: JsonObject, context: ToolContext| {
        let gate = Arc::clone(&tool_gate);
        async move {
            context.update(AgentToolResult::text("compiling"));
            gate.notified().await;
            Ok(AgentToolResult::text("built"))
        }
    });
    let (harness, _) = harness(vec![FakeTurn::tool_call("build", json!({})), FakeTurn::text("ok")], vec![tool]);
    let mut run = harness.prompt(AgentMessage::user("go")).unwrap();
    let mut saw_update_before_end = false;
    while let Some(event) = run.next().await {
        match event {
            AgentEvent::ToolExecutionUpdate { partial_result, .. } => {
                assert_eq!(partial_result.text_content(), "compiling");
                saw_update_before_end = true;
                gate.notify_one();
            }
            AgentEvent::ToolExecutionEnd { result, .. } => {
                assert!(saw_update_before_end, "the update arrived only after the tool returned");
                assert_eq!(result.text_content(), "built");
            }
            _ => {}
        }
    }
    assert!(saw_update_before_end);
}

#[tokio::test]
async fn bad_calls_become_error_results_the_model_can_act_on() {
    let panicking = AgentTool::new("explode", "Panic.", json!({"type": "object"}), |_arguments: JsonObject, _context: ToolContext| async move {
        if true {
            panic!("boom");
        }
        Ok(AgentToolResult::text("unreachable"))
    });
    let failing = AgentTool::new("fail", "Fail.", json!({"type": "object"}), |_arguments: JsonObject, _context: ToolContext| async move {
        Err(tau_agent::ToolError::new("disk full"))
    });
    let turn = FakeTurn::tool_call("missing", json!({}))
        .with_tool_call("echo", json!({"text": 5, "extra": true}))
        .with_tool_call("echo", json!({}))
        .with_tool_call("explode", json!({}))
        .with_tool_call("fail", json!({}));
    let (harness, provider) = harness(vec![turn, FakeTurn::text("recovered")], vec![echo_tool(), panicking, failing]);
    harness.prompt(AgentMessage::user("go")).unwrap().collect().await;
    let results = tool_results(&harness.messages());
    assert_eq!(results.len(), 5);
    assert_eq!(results[0], ("Tool missing not found. Available tools: echo, explode, fail".to_owned(), true));
    assert_eq!(results[1], ("5".to_owned(), false), "a number where a string is expected is fixed, not refused");
    assert!(results[2].0.starts_with("Invalid arguments for tool \"echo\""), "{}", results[2].0);
    assert!(results[2].0.contains("- text: missing required property"));
    assert_eq!(results[3], ("Tool explode crashed: boom".to_owned(), true));
    assert_eq!(results[4], ("disk full".to_owned(), true));
    assert_eq!(provider.requests().len(), 2, "the run continued so the model could react");
    assert_eq!(harness.messages().last().unwrap().text(), "recovered");
}

#[derive(Default)]
struct Hooks {
    block: Option<String>,
    rewrite: Option<String>,
    decide: Mutex<Vec<Option<TurnDecision>>>,
    seen_turns: Mutex<Vec<(usize, usize, usize)>>,
    seen_calls: Mutex<Vec<JsonObject>>,
    seen_results: Mutex<Vec<JsonObject>>,
    refuse_request: Option<String>,
}

impl AgentHooks for Hooks {
    fn before_tool_call<'a>(&'a self, call: &'a ToolCall, _signal: &'a CancellationToken) -> BoxFuture<'a, ToolGate> {
        Box::pin(async move {
            self.seen_calls.lock().unwrap().push(call.arguments.clone());
            match &self.block {
                Some(reason) => ToolGate::Block(reason.clone()),
                None => ToolGate::Allow,
            }
        })
    }

    fn transform_context<'a>(&'a self, messages: Vec<Message>, _signal: &'a CancellationToken) -> BoxFuture<'a, Result<Vec<Message>, String>> {
        Box::pin(async move {
            match &self.refuse_request {
                Some(reason) => Err(reason.clone()),
                None => Ok(messages),
            }
        })
    }

    fn after_tool_call<'a>(&'a self, call: &'a ToolCall, outcome: ToolOutcome) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            self.seen_results.lock().unwrap().push(call.arguments.clone());
            match &self.rewrite {
                Some(text) => ToolOutcome { result: AgentToolResult::text(text.clone()), is_error: false },
                None => outcome,
            }
        })
    }

    fn finish_turn<'a>(&'a self, turn: &'a AgentTurnContext, _signal: &'a CancellationToken) -> BoxFuture<'a, Option<TurnDecision>> {
        Box::pin(async move {
            self.seen_turns.lock().unwrap().push((turn.tool_results.len(), turn.messages.len(), turn.new_messages.len()));
            let mut decisions = self.decide.lock().unwrap();
            if decisions.is_empty() { None } else { decisions.remove(0) }
        })
    }
}

#[tokio::test]
async fn hooks_gate_and_rewrite_tool_calls() {
    let hooks = Arc::new(Hooks { block: Some("not allowed here".into()), ..Hooks::default() });
    let (harness, _) = harness(vec![FakeTurn::tool_call("echo", json!({"text": "7"})), FakeTurn::text("ok")], vec![echo_tool()]);
    harness.update_config(|config| config.hooks = hooks.clone());
    harness.prompt(AgentMessage::user("go")).unwrap().collect().await;
    assert_eq!(tool_results(&harness.messages()), [("not allowed here".to_owned(), true)]);
    assert_eq!(hooks.seen_calls.lock().unwrap()[0], object(json!({"text": "7"})));

    let hooks = Arc::new(Hooks { rewrite: Some("redacted".into()), ..Hooks::default() });
    let (harness, _) = common::harness(vec![FakeTurn::tool_call("echo", json!({"text": "secret"})), FakeTurn::text("ok")], vec![echo_tool()]);
    harness.update_config(|config| config.hooks = hooks.clone());
    harness.prompt(AgentMessage::user("go")).unwrap().collect().await;
    assert_eq!(tool_results(&harness.messages()), [("redacted".to_owned(), false)]);
    assert_eq!(*hooks.seen_turns.lock().unwrap(), [(1, 3, 3), (0, 4, 4)]);
}

#[tokio::test]
async fn both_tool_hooks_see_the_arguments_the_tool_ran_with() {
    let hooks = Arc::new(Hooks::default());
    let turn = FakeTurn::tool_call("echo", json!({"text": 5})).with_tool_call("echo", json!({})).with_tool_call("missing", json!({"a": 1}));
    let (harness, _) = harness(vec![turn, FakeTurn::text("ok")], vec![echo_tool()]);
    harness.update_config(|config| config.hooks = hooks.clone());
    harness.prompt(AgentMessage::user("go")).unwrap().collect().await;
    // The number was turned into the string the schema asks for before the gate saw the call.
    assert_eq!(*hooks.seen_calls.lock().unwrap(), [object(json!({"text": "5"}))], "calls that never passed the check do not reach the gate");
    // The two calls that were refused are closed first; the one that ran, when it has run.
    assert_eq!(*hooks.seen_results.lock().unwrap(), [object(json!({})), object(json!({"a": 1})), object(json!({"text": "5"}))]);
}

#[tokio::test]
async fn a_host_that_cannot_prepare_a_request_ends_the_turn_and_sends_nothing() {
    let hooks = Arc::new(Hooks { refuse_request: Some("the redaction step failed".into()), ..Hooks::default() });
    let (harness, provider) = harness(vec![FakeTurn::text("never sent")], vec![]);
    harness.update_config(|config| config.hooks = hooks.clone());
    let events = harness.prompt(AgentMessage::user("go")).unwrap().collect().await;
    common::assert_well_formed("a run", &events);
    assert_eq!(kinds(&events).last().map(String::as_str), Some("agent_end"));
    assert!(provider.requests().is_empty());
    let last = harness.messages().last().unwrap().as_assistant().unwrap().clone();
    assert_eq!((last.stop_reason, last.error_message.as_deref()), (StopReason::Error, Some("the redaction step failed")));
}

fn submit_tool() -> AgentTool {
    AgentTool::new("submit", "Submit the final answer.", json!({"type": "object"}), |_arguments: JsonObject, _context: ToolContext| async move {
        Ok(AgentToolResult::text("submitted").terminating())
    })
}

#[tokio::test]
async fn a_batch_ends_the_run_only_when_every_result_terminates() {
    let (harness, provider) = harness(vec![FakeTurn::tool_call("submit", json!({}))], vec![submit_tool()]);
    let events = harness.prompt(AgentMessage::user("go")).unwrap().collect().await;
    common::assert_well_formed("a run", &events);
    assert_eq!(provider.requests().len(), 1, "no follow-up request after a terminating batch");
    assert_eq!(kinds(&events).last().map(String::as_str), Some("agent_end"));
    assert_eq!(roles(&harness.messages()), ["user", "assistant", "toolResult"]);

    let mixed = FakeTurn::tool_call("submit", json!({})).with_tool_call("echo", json!({"text": "x"}));
    let (harness, provider) = common::harness(vec![mixed, FakeTurn::text("continuing")], vec![submit_tool(), echo_tool()]);
    harness.prompt(AgentMessage::user("go")).unwrap().collect().await;
    assert_eq!(provider.requests().len(), 2, "a mixed batch continues");
}

#[tokio::test]
async fn finish_turn_can_end_or_continue_a_run() {
    let hooks = Arc::new(Hooks { decide: Mutex::new(vec![Some(TurnDecision::End)]), ..Hooks::default() });
    let (harness, provider) = harness(vec![FakeTurn::tool_call("echo", json!({"text": "x"})), FakeTurn::text("never")], vec![echo_tool()]);
    harness.update_config(|config| config.hooks = hooks.clone());
    harness.follow_up(AgentMessage::user("queued"));
    harness.prompt(AgentMessage::user("go")).unwrap().collect().await;
    assert_eq!(provider.requests().len(), 1, "End stops before the tool results are sent back");
    assert_eq!(harness.queued_messages().count(), 1, "End does not read the queues");

    let hooks = Arc::new(Hooks { decide: Mutex::new(vec![Some(TurnDecision::Continue), None]), ..Hooks::default() });
    let (harness, provider) = common::harness(vec![FakeTurn::text("first"), FakeTurn::text("second")], vec![]);
    harness.update_config(|config| config.hooks = hooks.clone());
    harness.prompt(AgentMessage::user("go")).unwrap().collect().await;
    assert_eq!(provider.requests().len(), 2, "Continue asks for exactly one more request");
    assert_eq!(roles(&harness.messages()), ["user", "assistant", "assistant"]);
}

#[tokio::test]
async fn the_turn_limit_ends_the_run_with_an_error() {
    let turns = vec![FakeTurn::tool_call("echo", json!({"text": "1"})), FakeTurn::tool_call("echo", json!({"text": "2"})), FakeTurn::text("never reached")];
    let (harness, provider) = harness(turns, vec![echo_tool()]);
    harness.update_config(|config| config.max_turns = Some(2));
    let events = harness.prompt(AgentMessage::user("go")).unwrap().collect().await;
    common::assert_well_formed("a run", &events);
    assert_eq!(provider.requests().len(), 2);
    let last = harness.messages().last().cloned().unwrap();
    let assistant = last.as_assistant().unwrap();
    assert_eq!(assistant.stop_reason, StopReason::Error);
    assert_eq!(assistant.error_message.as_deref(), Some("Agent stopped after max_turns=2"));
    assert_eq!(kinds(&events).last().map(String::as_str), Some("agent_end"));
}

#[tokio::test]
async fn a_provider_failure_ends_the_run_and_is_not_replayed() {
    let (harness, provider) = harness(vec![FakeTurn::error("rate limited"), FakeTurn::text("fine now")], vec![]);
    let events = harness.prompt(AgentMessage::user("one")).unwrap().collect().await;
    common::assert_well_formed("a run", &events);
    assert_eq!(kinds(&events).last().map(String::as_str), Some("agent_end"));
    let failed = harness.messages()[1].as_assistant().cloned().unwrap();
    assert_eq!((failed.stop_reason, failed.error_message.as_deref()), (StopReason::Error, Some("rate limited")));

    harness.prompt(AgentMessage::user("two")).unwrap().collect().await;
    assert_eq!(roles(&harness.messages()), ["user", "assistant", "user", "assistant"], "the failure stays in the transcript");
    let second = &provider.requests()[1];
    let sent: Vec<String> = second.messages.iter().map(Message::text).collect();
    assert_eq!(sent, ["one", "two"], "the empty failed turn is not sent back");
}

#[tokio::test]
async fn cancelling_a_model_request_ends_with_an_aborted_message() {
    let (harness, _) =
        harness(vec![FakeTurn::text("partial answer").with_delay(Duration::from_millis(5)).with_tool_call("echo", json!({"text": "x"}))], vec![echo_tool()]);
    let mut run = harness.prompt(AgentMessage::user("go")).unwrap();
    let mut events = Vec::new();
    while let Some(event) = run.next().await {
        if matches!(event, AgentEvent::MessageUpdate { .. }) {
            harness.cancel();
        }
        events.push(event);
    }
    assert_eq!(kinds(&events).last().map(String::as_str), Some("agent_end"));
    // The response that was streaming ends, as aborted, and so does everything around it.
    common::assert_well_formed("a request that is cancelled", &events);
    let last = harness.messages().last().cloned().unwrap();
    assert_eq!(last.as_assistant().unwrap().stop_reason, StopReason::Aborted);
    assert!(tool_results(&harness.messages()).is_empty(), "no tool ran after the abort");
    assert!(!harness.is_running());
}

#[tokio::test]
async fn cancelling_running_tools_still_gives_every_call_a_result() {
    let concurrency = Arc::new(Concurrency::default());
    let turn = FakeTurn::tool_call("nap", json!({"ms": 60000, "tag": "a"})).with_tool_call("nap", json!({"ms": 60000, "tag": "b"}));
    let (harness, provider) = harness(vec![turn, FakeTurn::text("never")], vec![sleep_tool("nap", concurrency)]);
    let mut run = harness.prompt(AgentMessage::user("go")).unwrap();
    let mut started = 0;
    let mut events = Vec::new();
    while let Some(event) = run.next().await {
        if matches!(event, AgentEvent::ToolExecutionStart { .. }) {
            started += 1;
            if started == 2 {
                let canceller = harness.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    canceller.cancel();
                });
            }
        }
        events.push(event);
    }
    assert_eq!(tool_results(&harness.messages()), [("a interrupted".to_owned(), true), ("b interrupted".to_owned(), true)]);
    // Both tools that were running have ended for whoever watched them start.
    common::assert_well_formed("tools that are cancelled", &events);
    let last = harness.messages().last().cloned().unwrap();
    let aborted = last.as_assistant().unwrap();
    assert_eq!(aborted.stop_reason, StopReason::Aborted);
    assert_eq!(aborted.error_message.as_deref(), Some("a interrupted"), "the first tool error explains the stop");
    assert_eq!(provider.requests().len(), 1, "no request is made after a cancel");
}

struct Compactor {
    harness: Mutex<Option<tau_agent::AgentHarness>>,
    calls: Mutex<u32>,
}

impl AgentHooks for Compactor {
    fn before_turn<'a>(&'a self, settings: &'a mut TurnSettings, _signal: &'a CancellationToken) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let call = {
                let mut calls = self.calls.lock().unwrap();
                *calls += 1;
                *calls
            };
            if call == 2 {
                // Replace everything before the last assistant turn with a summary, mid-run.
                let harness = self.harness.lock().unwrap().clone().unwrap();
                let messages = harness.messages();
                let mut compacted = vec![Arc::new(AgentMessage::user("summary of earlier work"))];
                compacted.extend(messages[messages.len() - 2..].iter().cloned());
                harness.replace_messages(compacted);
                settings.system = "changed mid-run".to_owned();
            }
        })
    }
}

#[tokio::test]
async fn the_transcript_can_be_compacted_between_turns_of_one_run() {
    let hooks = Arc::new(Compactor { harness: Mutex::new(None), calls: Mutex::new(0) });
    let (harness, provider) = harness(vec![FakeTurn::tool_call("echo", json!({"text": "x"})), FakeTurn::text("done")], vec![echo_tool()]);
    *hooks.harness.lock().unwrap() = Some(harness.clone());
    harness.update_config(|config| config.hooks = hooks.clone());
    harness.append_message(AgentMessage::user("old one"));
    harness.append_message(AgentMessage::Assistant(tau_ai::AssistantMessage::from_text("old answer")));
    harness.prompt(AgentMessage::user("go")).unwrap().collect().await;

    let requests = provider.requests();
    assert_eq!(requests[0].messages.len(), 3);
    let second: Vec<String> = requests[1].messages.iter().map(Message::text).collect();
    assert_eq!(second, ["summary of earlier work", "", "x"], "the second request reads the replaced transcript");
    assert_eq!(requests[1].system, "changed mid-run");
    assert_eq!(roles(&harness.messages()), ["user", "assistant", "toolResult", "assistant"]);
}
