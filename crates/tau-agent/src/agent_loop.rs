//! The agent loop: ask the model, run the tools it asks for, feed the results back, repeat.
//!
//! The loop is a pure stream of [`AgentEvent`]s over a [`Transcript`]. It knows nothing about
//! terminals, files, config or sessions; hosts observe it through events and steer it through
//! [`AgentHooks`].

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_core::Stream;
use futures_util::StreamExt;
use tau_ai::builder::generated_tool_call_id;
use tau_ai::providers::codex::CODEX_API;
use tau_ai::{
    ABORTED_MESSAGE, AssistantContent, AssistantMessage, AssistantMessageEvent, CancellationToken, Message, ResponseTiming, StopReason, StreamRequest, ToolCall,
};

use crate::event::AgentEvent;
use crate::hooks::{AgentHooks, AgentTurnContext, TurnDecision, TurnSettings};
use crate::message::{AgentMessage, convert_to_llm};
use crate::tool::{AgentTool, ToolExecutionMode};
use crate::tool_exec::{ToolStep, execute_tool_calls};
use crate::tool_history::replayable_history;
use crate::transcript::Transcript;

/// What a run is made with.
#[derive(Clone)]
pub struct AgentLoopConfig {
    pub settings: TurnSettings,
    /// Stop with an error after this many model requests.
    pub max_turns: Option<u32>,
    /// `Sequential` runs every tool batch one call at a time.
    pub tool_execution: ToolExecutionMode,
    pub hooks: Arc<dyn AgentHooks>,
}

impl std::fmt::Debug for AgentLoopConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AgentLoopConfig")
            .field("settings", &self.settings)
            .field("max_turns", &self.max_turns)
            .field("tool_execution", &self.tool_execution)
            .finish_non_exhaustive()
    }
}

/// The messages that start a run.
#[derive(Debug, Clone, Default)]
pub struct RunInput {
    /// New messages to append and answer. Empty continues from the transcript as it is.
    pub prompts: Vec<Arc<AgentMessage>>,
    /// Messages already appended to the transcript that this run announces first, so that
    /// listeners persist them (repairs of dangling tool calls).
    pub prelude: Vec<Arc<AgentMessage>>,
}

/// The messages a provider receives for a transcript: agent-only roles converted, failed turns
/// stripped, tool history repaired.
pub fn provider_context(transcript: &[Arc<AgentMessage>]) -> Vec<Message> {
    convert_to_llm(&replayable_history(transcript))
}

fn turn_context(
    message: &Arc<AgentMessage>,
    tool_results: &[Arc<AgentMessage>],
    transcript: &Transcript,
    new_messages: &[Arc<AgentMessage>],
) -> AgentTurnContext {
    AgentTurnContext { message: Arc::clone(message), tool_results: tool_results.to_vec(), messages: transcript.snapshot(), new_messages: new_messages.to_vec() }
}

/// Make a synthetic assistant message (turn limit, cancellation) the last message of the
/// run. Returns it with the events that announce it.
fn last_message(message: AssistantMessage, transcript: &Transcript, new_messages: &mut Vec<Arc<AgentMessage>>) -> (Arc<AgentMessage>, [AgentEvent; 2]) {
    let message = Arc::new(AgentMessage::Assistant(message));
    transcript.push(Arc::clone(&message));
    new_messages.push(Arc::clone(&message));
    let announced = [AgentEvent::MessageStart { message: Arc::clone(&message) }, AgentEvent::MessageEnd { message: Arc::clone(&message) }];
    (message, announced)
}

/// End the run after its last message. The message has been announced by now, as every
/// message is before the host's `finish_turn` sees its turn.
async fn end_after(
    message: Arc<AgentMessage>,
    transcript: &Transcript,
    new_messages: Vec<Arc<AgentMessage>>,
    hooks: &dyn AgentHooks,
    signal: &CancellationToken,
) -> [AgentEvent; 2] {
    let context = turn_context(&message, &[], transcript, &new_messages);
    // Observed only: a failed or aborted turn cannot be continued by a decision.
    let _ = hooks.finish_turn(&context, signal).await;
    [AgentEvent::TurnEnd { message, tool_results: Vec::new() }, AgentEvent::AgentEnd { messages: new_messages }]
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn request_for(settings: &TurnSettings, messages: Vec<Message>) -> StreamRequest {
    StreamRequest {
        model: settings.model.clone(),
        wire_model: settings.options.wire_model.clone(),
        system: settings.system.clone(),
        messages,
        tools: settings.tools.iter().map(AgentTool::spec).collect(),
        reasoning: settings.options.reasoning.clone(),
        max_tokens: settings.options.max_tokens,
        supports_images: settings.options.supports_images,
        session_id: settings.options.session_id.clone(),
    }
}

/// A provider may repeat an ID in one response. Repair the final message before its
/// calls are run or persisted. Streamed blocks are provisional and indexed by position.
fn repair_call_ids(message: &mut AssistantMessage, transcript: &Transcript) {
    fn key(id: &str, codex: bool) -> &str {
        if codex { id.split_once('|').map_or(id, |(call, _)| call) } else { id }
    }
    let codex = message.api == CODEX_API;
    let mut seen = HashSet::new();
    let mut repeated = Vec::new();
    for (index, block) in message.content.iter().enumerate() {
        if let AssistantContent::ToolCall(call) = block {
            let id = key(&call.id, codex);
            if id.trim().is_empty() || !seen.insert(id) {
                repeated.push(index);
            }
        }
    }
    if repeated.is_empty() {
        return;
    }
    let mut used: HashSet<String> = seen.into_iter().map(str::to_owned).collect();
    for old in transcript.snapshot() {
        if let Some(old) = old.as_assistant() {
            used.extend(old.tool_calls().map(|call| key(&call.id, true).to_owned()));
        } else if let Some(old) = old.as_tool_result() {
            used.insert(key(&old.tool_call_id, true).to_owned());
        }
    }
    for index in repeated {
        if let AssistantContent::ToolCall(call) = &mut message.content[index] {
            call.id = loop {
                let id = generated_tool_call_id();
                if used.insert(id.clone()) {
                    break id;
                }
            };
        }
    }
}

/// Run the provider/tool loop over `transcript` and emit agent events.
///
/// The stream always ends with `agent_end`. Cancelling `signal` ends the run promptly: the
/// model request is aborted, running tools are told to stop, every tool call still gets a
/// result, and the run closes with an aborted assistant message.
pub fn run_agent_loop(config: AgentLoopConfig, transcript: Transcript, input: RunInput, signal: CancellationToken) -> impl Stream<Item = AgentEvent> + Send {
    async_stream::stream! {
        let AgentLoopConfig { mut settings, max_turns, tool_execution, hooks } = config;
        let mut new_messages: Vec<Arc<AgentMessage>> = input.prompts.clone();
        transcript.extend(input.prompts.iter().cloned());

        yield AgentEvent::AgentStart;
        yield AgentEvent::TurnStart;
        for message in input.prelude.into_iter().chain(input.prompts) {
            yield AgentEvent::MessageStart { message: Arc::clone(&message) };
            yield AgentEvent::MessageEnd { message };
        }

        if max_turns == Some(0) {
            let error = AssistantMessage::failure(&settings.model, StopReason::Error, "max_turns must be at least 1");
            let (error, announced) = last_message(error, &transcript, &mut new_messages);
            for event in announced {
                yield event;
            }
            for event in end_after(error, &transcript, new_messages, hooks.as_ref(), &signal).await {
                yield event;
            }
            return;
        }

        let mut turn: u32 = 1;
        let mut first_turn = true;
        let mut pending = hooks.steering_messages();
        // Error text of the tool call that cancelled the run, for example a hook's reason.
        let mut stop_note: Option<String> = None;
        let mut explicit_continuation = false;

        loop {
            let mut has_more_tools = true;
            while has_more_tools || !pending.is_empty() {
                if !first_turn {
                    yield AgentEvent::TurnStart;
                }
                first_turn = false;

                for message in std::mem::take(&mut pending) {
                    transcript.push(Arc::clone(&message));
                    new_messages.push(Arc::clone(&message));
                    yield AgentEvent::MessageStart { message: Arc::clone(&message) };
                    yield AgentEvent::MessageEnd { message };
                }

                if let Some(limit) = max_turns.filter(|limit| turn > *limit) {
                    let error = AssistantMessage::failure(
                        &settings.model,
                        StopReason::Error,
                        format!("Agent stopped after max_turns={limit}"),
                    );
                    let (error, announced) = last_message(error, &transcript, &mut new_messages);
                    for event in announced {
                        yield event;
                    }
                    for event in end_after(error, &transcript, new_messages, hooks.as_ref(), &signal).await {
                        yield event;
                    }
                    return;
                }

                if !signal.is_cancelled() {
                    hooks.before_turn(&mut settings, &signal).await;
                }
                if signal.is_cancelled() {
                    // A request started after a cancel would only fail as a provider error.
                    let reason = stop_note.take().unwrap_or_else(|| ABORTED_MESSAGE.to_owned());
                    let aborted = AssistantMessage::failure(&settings.model, StopReason::Aborted, reason);
                    let (aborted, announced) = last_message(aborted, &transcript, &mut new_messages);
                    for event in announced {
                        yield event;
                    }
                    for event in end_after(aborted, &transcript, new_messages, hooks.as_ref(), &signal).await {
                        yield event;
                    }
                    return;
                }

                let context = provider_context(&transcript.snapshot());
                let context = match hooks.transform_context(context, &signal).await {
                    Ok(context) => context,
                    Err(reason) => {
                        let error = AssistantMessage::failure(&settings.model, StopReason::Error, reason);
                        let (error, announced) = last_message(error, &transcript, &mut new_messages);
                        for event in announced {
                            yield event;
                        }
                        for event in end_after(error, &transcript, new_messages, hooks.as_ref(), &signal).await {
                            yield event;
                        }
                        return;
                    }
                };
                let mut stream = settings.provider.stream(request_for(&settings, context), signal.clone());

                // Only time spent waiting for the provider counts, not time the consumer of
                // this stream spends rendering or persisting between events.
                let mut waited = Duration::ZERO;
                let mut first_output: Option<Duration> = None;
                let mut started = false;
                let mut finished: Option<AssistantMessage> = None;
                loop {
                    let wait_started = Instant::now();
                    let Some(event) = stream.next().await else { break };
                    waited += wait_started.elapsed();
                    if first_output.is_none() && event.is_output() {
                        first_output = Some(waited);
                    }
                    match event {
                        AssistantMessageEvent::Start { partial } => {
                            started = true;
                            let message = Arc::new(AgentMessage::Assistant(partial.as_ref().clone()));
                            yield AgentEvent::MessageStart { message };
                        }
                        AssistantMessageEvent::Done { message, .. } => {
                            finished = Some(message);
                            break;
                        }
                        AssistantMessageEvent::Error { error, .. } => {
                            finished = Some(error);
                            break;
                        }
                        AssistantMessageEvent::Retry { attempt, max_attempts, delay_ms, message } => {
                            yield AgentEvent::ProviderRetry { attempt, max_attempts, delay_ms, message };
                        }
                        update => {
                            if let Some(partial) = update.partial().cloned() {
                                yield AgentEvent::MessageUpdate { message: partial, assistant_message_event: update };
                            }
                        }
                    }
                }
                drop(stream);

                let mut assistant = finished.unwrap_or_else(|| {
                    AssistantMessage::failure(&settings.model, StopReason::Error, "Provider produced no assistant message")
                });
                assistant.timing = Some(ResponseTiming {
                    time_to_first_output_ms: first_output.map(millis),
                    total_duration_ms: millis(waited),
                });
                let failed = assistant.stop_reason.is_failure();
                if !failed {
                    repair_call_ids(&mut assistant, &transcript);
                }
                let calls: Vec<ToolCall> = if failed { Vec::new() } else { assistant.tool_calls().cloned().collect() };
                let assistant = Arc::new(AgentMessage::Assistant(assistant));
                transcript.push(Arc::clone(&assistant));
                new_messages.push(Arc::clone(&assistant));
                if !started {
                    yield AgentEvent::MessageStart { message: Arc::clone(&assistant) };
                }
                yield AgentEvent::MessageEnd { message: Arc::clone(&assistant) };

                if failed {
                    let context = turn_context(&assistant, &[], &transcript, &new_messages);
                    let _ = hooks.finish_turn(&context, &signal).await;
                    yield AgentEvent::TurnEnd { message: assistant, tool_results: Vec::new() };
                    yield AgentEvent::AgentEnd { messages: new_messages };
                    return;
                }

                let mut tool_results: Vec<Arc<AgentMessage>> = Vec::new();
                // A batch ends the run only when every final result asks for it.
                let mut all_terminate = true;
                if !calls.is_empty() {
                    let steps = execute_tool_calls(
                        calls.clone(),
                        settings.tools.clone(),
                        Arc::clone(&hooks),
                        signal.clone(),
                        tool_execution,
                    );
                    let mut steps = std::pin::pin!(steps);
                    while let Some(step) = steps.next().await {
                        match step {
                            ToolStep::Event(event) => {
                                yield *event;
                            }
                            ToolStep::Finished { message, terminate, cancelled_before } => {
                                all_terminate &= terminate;
                                transcript.push(Arc::clone(&message));
                                new_messages.push(Arc::clone(&message));
                                if stop_note.is_none()
                                    && !cancelled_before
                                    && signal.is_cancelled()
                                    && let Some(result) = message.as_tool_result().filter(|result| result.is_error)
                                {
                                    stop_note = Some(result.text()).filter(|text| !text.is_empty());
                                }
                                tool_results.push(Arc::clone(&message));
                                yield AgentEvent::MessageStart { message: Arc::clone(&message) };
                                yield AgentEvent::MessageEnd { message };
                            }
                        }
                    }
                }

                has_more_tools = !calls.is_empty() && (!all_terminate || signal.is_cancelled());
                let context = turn_context(&assistant, &tool_results, &transcript, &new_messages);
                let decision = hooks.finish_turn(&context, &signal).await;
                yield AgentEvent::TurnEnd { message: assistant, tool_results };
                if decision == Some(TurnDecision::End) {
                    yield AgentEvent::AgentEnd { messages: new_messages };
                    return;
                }

                turn += 1;
                explicit_continuation = decision == Some(TurnDecision::Continue);
                pending = hooks.steering_messages();
                if has_more_tools || !pending.is_empty() {
                    explicit_continuation = false;
                }
            }

            let follow_ups = hooks.follow_up_messages();
            if !follow_ups.is_empty() {
                pending = follow_ups;
                explicit_continuation = false;
                continue;
            }
            if explicit_continuation {
                explicit_continuation = false;
                continue;
            }
            break;
        }

        yield AgentEvent::AgentEnd { messages: new_messages };
    }
}
