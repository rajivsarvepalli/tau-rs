//! Runs the tool calls of one assistant message.
//!
//! Calls run side by side unless the batch contains a tool that asked for sequential execution.
//! Progress updates are forwarded the moment a tool reports them. Result messages are released
//! in the order the model made the calls, so the transcript always pairs calls and results the
//! way providers require, whatever order the tools finished in.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use futures_core::Stream;
use futures_util::stream::FuturesUnordered;
use futures_util::{FutureExt, StreamExt};
use tau_ai::{ABORTED_MESSAGE, BoxFuture, CancellationToken, JsonObject, ToolCall, ToolResultMessage, now_ms};
use tokio::sync::mpsc;

use crate::event::AgentEvent;
use crate::hooks::{AgentHooks, ToolGate, ToolOutcome};
use crate::message::AgentMessage;
use crate::panic_payload::discard_panic;
use crate::tool::{AgentTool, AgentToolResult, ToolContext, ToolExecutionMode};

/// How long a tool may keep running after cancellation before the loop stops waiting for it.
pub const TOOL_ABORT_GRACE: Duration = Duration::from_secs(3);

pub(crate) enum ToolStep {
    Event(Box<AgentEvent>),
    /// The result message of one call, released in call order.
    Finished {
        message: Arc<AgentMessage>,
        terminate: bool,
        cancelled_before: bool,
    },
}

enum Prepared {
    Immediate(ToolOutcome),
    Run { tool: AgentTool, arguments: JsonObject },
}

enum Progress {
    Update(usize, AgentToolResult),
    Done(usize, ToolOutcome),
    Idle,
}

fn start_event(call: &ToolCall) -> AgentEvent {
    AgentEvent::ToolExecutionStart { tool_call_id: call.id.clone(), tool_name: call.name.clone(), args: call.arguments.clone() }
}

fn update_event(call: &ToolCall, partial: AgentToolResult) -> AgentEvent {
    AgentEvent::ToolExecutionUpdate { tool_call_id: call.id.clone(), tool_name: call.name.clone(), args: call.arguments.clone(), partial_result: partial }
}

/// Decide whether a call runs: the tool must exist, its arguments must be valid, and the host
/// must allow it.
///
/// Also returns the call as the host's hooks see it: with the checked arguments once they
/// passed the check (those are what the tool runs with), as the model sent it before that.
async fn prepare(call: &ToolCall, tools: &[AgentTool], hooks: &dyn AgentHooks, signal: &CancellationToken) -> (ToolCall, Prepared) {
    let unchecked = |outcome: ToolOutcome| (call.clone(), Prepared::Immediate(outcome));
    if signal.is_cancelled() {
        return unchecked(ToolOutcome::error(ABORTED_MESSAGE));
    }
    let Some(tool) = tools.iter().find(|tool| tool.name == call.name) else {
        let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
        let available = if names.is_empty() { "none".to_owned() } else { names.join(", ") };
        return unchecked(ToolOutcome::error(format!("Tool {} not found. Available tools: {available}", call.name)));
    };
    let arguments = match tool.check_arguments(&call.arguments) {
        Ok(arguments) => arguments,
        Err(message) => return unchecked(ToolOutcome::error(message)),
    };
    let checked = ToolCall { arguments: arguments.clone(), ..call.clone() };
    if let ToolGate::Block(reason) = hooks.before_tool_call(&checked, signal).await {
        let reason = if reason.trim().is_empty() { "Tool execution was blocked".to_owned() } else { reason };
        return (checked, Prepared::Immediate(ToolOutcome::error(reason)));
    }
    if signal.is_cancelled() {
        return (checked, Prepared::Immediate(ToolOutcome::error(ABORTED_MESSAGE)));
    }
    (checked, Prepared::Run { tool: tool.clone(), arguments })
}

async fn abandoned(signal: &CancellationToken) {
    signal.cancelled().await;
    tokio::time::sleep(TOOL_ABORT_GRACE).await;
}

pub(crate) fn panic_text(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|text| (*text).to_owned())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_owned())
}

/// Run one tool. Tools are an isolation boundary: an error, a panic, or a tool that ignores
/// cancellation all end as an error result, never as a failed run.
async fn run_tool(tool: AgentTool, arguments: JsonObject, context: ToolContext) -> ToolOutcome {
    let signal = context.signal.clone();
    let execution = AssertUnwindSafe(tool.execute(arguments, context)).catch_unwind();
    tokio::pin!(execution);
    let finished = tokio::select! {
        biased;
        finished = &mut execution => Some(finished),
        () = abandoned(&signal) => None,
    };
    match finished {
        Some(Ok(Ok(result))) => ToolOutcome { result, is_error: false },
        Some(Ok(Err(error))) => {
            let result = AgentToolResult::text(error.message).with_details(error.details);
            ToolOutcome { result, is_error: true }
        }
        Some(Err(panic)) => {
            let text = format!("Tool {} crashed: {}", tool.name, panic_text(panic.as_ref()));
            discard_panic(panic);
            ToolOutcome::error(text)
        }
        None => ToolOutcome::error(ABORTED_MESSAGE),
    }
}

/// Apply the host's `after_tool_call` and build the end event and the transcript message.
/// `call` is the call as `before_tool_call` saw it, so both hooks agree on the arguments.
async fn finalize(call: &ToolCall, outcome: ToolOutcome, hooks: &dyn AgentHooks) -> (AgentEvent, Arc<AgentMessage>, bool) {
    let outcome = hooks.after_tool_call(call, outcome).await;
    let terminate = outcome.result.terminate;
    let message = result_message(call, &outcome.result, outcome.is_error);
    let event =
        AgentEvent::ToolExecutionEnd { tool_call_id: call.id.clone(), tool_name: call.name.clone(), result: outcome.result, is_error: outcome.is_error };
    (event, message, terminate)
}

pub(crate) fn result_message(call: &ToolCall, result: &AgentToolResult, is_error: bool) -> Arc<AgentMessage> {
    Arc::new(AgentMessage::ToolResult(ToolResultMessage {
        tool_call_id: call.id.clone(),
        tool_name: call.name.clone(),
        content: result.content.clone(),
        details: result.details.clone(),
        added_tool_names: result.added_tool_names.clone(),
        is_error,
        timestamp: now_ms(),
    }))
}

fn context_for(call: &ToolCall, index: usize, signal: &CancellationToken, updates: &mpsc::UnboundedSender<(usize, AgentToolResult)>) -> ToolContext {
    let updates = updates.clone();
    ToolContext::new(call.id.clone(), signal.clone()).with_updates(move |partial| {
        let _ = updates.send((index, partial));
    })
}

/// Execute `calls` and yield their events and result messages.
pub(crate) fn execute_tool_calls(
    calls: Vec<ToolCall>,
    tools: Vec<AgentTool>,
    hooks: Arc<dyn AgentHooks>,
    signal: CancellationToken,
    mode: ToolExecutionMode,
) -> impl Stream<Item = ToolStep> + Send {
    async_stream::stream! {
        let sequential = mode == ToolExecutionMode::Sequential
            || calls.iter().any(|call| {
                tools.iter().any(|tool| tool.name == call.name && tool.execution_mode == ToolExecutionMode::Sequential)
            });
        let (update_tx, mut update_rx) = mpsc::unbounded_channel::<(usize, AgentToolResult)>();

        if sequential {
            for (index, call) in calls.iter().enumerate() {
                let cancelled_before = signal.is_cancelled();
                yield ToolStep::Event(Box::new(start_event(call)));
                let (seen, prepared) = prepare(call, &tools, hooks.as_ref(), &signal).await;
                let outcome = match prepared {
                    Prepared::Immediate(outcome) => outcome,
                    Prepared::Run { tool, arguments } => {
                        let execution = run_tool(tool, arguments, context_for(call, index, &signal, &update_tx));
                        tokio::pin!(execution);
                        loop {
                            let progress = tokio::select! {
                                biased;
                                Some((index, partial)) = update_rx.recv() => Progress::Update(index, partial),
                                outcome = &mut execution => Progress::Done(index, outcome),
                            };
                            match progress {
                                Progress::Update(_, partial) => {
                                    yield ToolStep::Event(Box::new(update_event(call, partial)));
                                }
                                Progress::Done(_, outcome) => break outcome,
                                Progress::Idle => {}
                            }
                        }
                    }
                };
                while let Ok((_, partial)) = update_rx.try_recv() {
                    yield ToolStep::Event(Box::new(update_event(call, partial)));
                }
                let (event, message, terminate) = finalize(&seen, outcome, hooks.as_ref()).await;
                yield ToolStep::Event(Box::new(event));
                yield ToolStep::Finished { message, terminate, cancelled_before };
            }
            return;
        }

        let cancelled_before = signal.is_cancelled();
        let mut finished: Vec<Option<(Arc<AgentMessage>, bool)>> = calls.iter().map(|_| None).collect();
        let mut running: FuturesUnordered<BoxFuture<'static, (usize, ToolOutcome)>> = FuturesUnordered::new();
        // Each call as the host's hooks see it.
        let mut seen: Vec<ToolCall> = calls.clone();
        for (index, call) in calls.iter().enumerate() {
            yield ToolStep::Event(Box::new(start_event(call)));
            let (checked, prepared) = prepare(call, &tools, hooks.as_ref(), &signal).await;
            seen[index] = checked;
            match prepared {
                Prepared::Immediate(outcome) => {
                    let (event, message, terminate) = finalize(&seen[index], outcome, hooks.as_ref()).await;
                    yield ToolStep::Event(Box::new(event));
                    finished[index] = Some((message, terminate));
                }
                Prepared::Run { tool, arguments } => {
                    let context = context_for(call, index, &signal, &update_tx);
                    running.push(Box::pin(async move { (index, run_tool(tool, arguments, context).await) }));
                }
            }
        }

        let mut released = 0;
        loop {
            while released < calls.len() {
                let Some((message, terminate)) = finished[released].take() else { break };
                yield ToolStep::Finished { message, terminate, cancelled_before };
                released += 1;
            }
            if released == calls.len() {
                break;
            }
            let progress = tokio::select! {
                biased;
                Some((index, partial)) = update_rx.recv() => Progress::Update(index, partial),
                Some((index, outcome)) = running.next() => Progress::Done(index, outcome),
                else => Progress::Idle,
            };
            match progress {
                Progress::Update(index, partial) => {
                    yield ToolStep::Event(Box::new(update_event(&calls[index], partial)));
                }
                Progress::Done(index, outcome) => {
                    // Updates a tool sent right before finishing come before its end event.
                    while let Ok((update_index, partial)) = update_rx.try_recv() {
                        yield ToolStep::Event(Box::new(update_event(&calls[update_index], partial)));
                    }
                    let (event, message, terminate) = finalize(&seen[index], outcome, hooks.as_ref()).await;
                    yield ToolStep::Event(Box::new(event));
                    finished[index] = Some((message, terminate));
                }
                Progress::Idle => {
                    // Nothing is running and a result is still missing: never leave a call
                    // without a result.
                    for index in released..calls.len() {
                        if finished[index].is_none() {
                            let outcome = ToolOutcome::error(ABORTED_MESSAGE);
                            let (event, message, terminate) = finalize(&seen[index], outcome, hooks.as_ref()).await;
                            yield ToolStep::Event(Box::new(event));
                            finished[index] = Some((message, terminate));
                        }
                    }
                }
            }
        }
    }
}
