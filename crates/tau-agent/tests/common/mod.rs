//! Helpers shared by the agent loop and harness tests.

#![allow(dead_code, clippy::unwrap_used)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tau_agent::{AgentEvent, AgentHarness, AgentHarnessConfig, AgentMessage, AgentTool, AgentToolResult, ToolContext, ToolError};
use tau_ai::JsonObject;
use tau_ai::providers::fake::{FakeProvider, FakeTurn};

pub fn object(value: Value) -> JsonObject {
    value.as_object().cloned().unwrap()
}

/// Event names, with the role of message events and the tool of tool events.
pub fn kinds(events: &[AgentEvent]) -> Vec<String> {
    events
        .iter()
        .filter(|event| !matches!(event, AgentEvent::MessageUpdate { .. }))
        .map(|event| match event {
            AgentEvent::MessageStart { message } | AgentEvent::MessageEnd { message } => {
                format!("{}:{}", event.kind(), message.role())
            }
            AgentEvent::ToolExecutionStart { tool_call_id, .. }
            | AgentEvent::ToolExecutionUpdate { tool_call_id, .. }
            | AgentEvent::ToolExecutionEnd { tool_call_id, .. } => format!("{}:{tool_call_id}", event.kind()),
            other => other.kind().to_owned(),
        })
        .collect()
}

pub fn roles(messages: &[Arc<AgentMessage>]) -> Vec<&'static str> {
    messages.iter().map(|message| message.role()).collect()
}

/// A tool that returns its `text` argument.
pub fn echo_tool() -> AgentTool {
    AgentTool::new(
        "echo",
        "Echo text.",
        json!({"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}),
        |arguments: JsonObject, _context: ToolContext| async move { Ok(AgentToolResult::text(arguments["text"].as_str().unwrap_or_default())) },
    )
}

/// Counts how many calls run at the same time.
#[derive(Debug, Default)]
pub struct Concurrency {
    active: AtomicUsize,
    pub peak: AtomicUsize,
    pub order: Mutex<Vec<String>>,
}

/// A tool that sleeps for `ms` milliseconds and records when it starts and ends.
pub fn sleep_tool(name: &str, concurrency: Arc<Concurrency>) -> AgentTool {
    AgentTool::new(
        name,
        "Sleep.",
        json!({"type": "object", "properties": {"ms": {"type": "integer"}, "tag": {"type": "string"}}, "required": ["ms"]}),
        move |arguments: JsonObject, context: ToolContext| {
            let concurrency = Arc::clone(&concurrency);
            async move {
                let tag = arguments.get("tag").and_then(Value::as_str).unwrap_or("?").to_owned();
                let active = concurrency.active.fetch_add(1, Ordering::SeqCst) + 1;
                concurrency.peak.fetch_max(active, Ordering::SeqCst);
                concurrency.order.lock().unwrap().push(format!("start:{tag}"));
                let ms = arguments["ms"].as_u64().unwrap_or(0);
                let finished = tokio::select! {
                    () = tokio::time::sleep(Duration::from_millis(ms)) => true,
                    () = context.signal.cancelled() => false,
                };
                concurrency.active.fetch_sub(1, Ordering::SeqCst);
                concurrency.order.lock().unwrap().push(format!("end:{tag}"));
                if finished { Ok(AgentToolResult::text(format!("slept {tag}"))) } else { Err(ToolError::new(format!("{tag} interrupted"))) }
            }
        },
    )
}

pub fn harness(turns: Vec<FakeTurn>, tools: Vec<AgentTool>) -> (AgentHarness, FakeProvider) {
    let provider = FakeProvider::new(turns);
    let config = AgentHarnessConfig::new(Arc::new(provider.clone()), "fake-model", "system prompt").with_tools(tools);
    (AgentHarness::new(config), provider)
}

/// The text of the tool results in a transcript, in order.
pub fn tool_results(messages: &[Arc<AgentMessage>]) -> Vec<(String, bool)> {
    messages.iter().filter_map(|message| message.as_tool_result()).map(|result| (result.text(), result.is_error)).collect()
}

/// Fail unless starts and ends pair up, in the order a run has them.
pub fn assert_well_formed(what: &str, events: &[AgentEvent]) {
    let said = kinds(events);
    let (mut runs, mut turn, mut message) = (0, false, false);
    let mut tools: Vec<&str> = Vec::new();
    for (index, event) in events.iter().enumerate() {
        let here = format!("{what}: event {index} ({}) of {said:?}", event.kind());
        match event {
            AgentEvent::AgentStart => {
                assert_eq!(index, 0, "{here}");
                runs += 1;
            }
            AgentEvent::AgentEnd { .. } => assert!(index == events.len() - 1 && !turn && !message && tools.is_empty(), "{here}"),
            AgentEvent::TurnStart => {
                assert!(runs == 1 && !turn && !message, "{here}");
                turn = true;
            }
            AgentEvent::TurnEnd { .. } => {
                assert!(turn && !message && tools.is_empty(), "{here}");
                turn = false;
            }
            AgentEvent::MessageStart { .. } => {
                assert!(turn && !message, "{here}");
                message = true;
            }
            AgentEvent::MessageUpdate { .. } => assert!(message, "{here}"),
            AgentEvent::MessageEnd { .. } => {
                assert!(message, "{here}");
                message = false;
            }
            AgentEvent::ToolExecutionStart { tool_call_id, .. } => {
                assert!(turn && !tools.contains(&tool_call_id.as_str()), "{here}");
                tools.push(tool_call_id);
            }
            AgentEvent::ToolExecutionUpdate { tool_call_id, .. } => assert!(tools.contains(&tool_call_id.as_str()), "{here}"),
            AgentEvent::ToolExecutionEnd { tool_call_id, .. } => {
                assert!(tools.contains(&tool_call_id.as_str()), "{here}");
                tools.retain(|id| id != tool_call_id);
            }
            AgentEvent::ProviderRetry { .. } => assert!(turn, "{here}"),
        }
    }
    assert!(matches!(events.last(), Some(AgentEvent::AgentEnd { .. })), "{what}: {said:?}");
}
