//! The agent harness: a stateful, reusable agent brain around the loop.
//!
//! The harness owns a transcript, the queues for messages typed while a run is active, and a
//! list of event listeners. `prompt` and `continue_run` start a run on its own task and return
//! its events as a stream.
//!
//! The run does not depend on anyone reading that stream. Listeners (persistence, for one) see
//! every event before the stream's reader does, and if the reader goes away the run is
//! cancelled but still finishes properly: tool calls get their results and listeners see them.

use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};

use futures_core::Stream;
use futures_util::{FutureExt, StreamExt};
use tau_ai::{AssistantMessage, BoxFuture, CancellationToken, Message, ModelProvider, StopReason, ToolCall};
use tokio::sync::mpsc;

use crate::agent_loop::{AgentLoopConfig, RunInput, run_agent_loop};
use crate::event::AgentEvent;
use crate::hooks::{AgentHooks, AgentTurnContext, NoHooks, RequestOptions, ToolGate, ToolOutcome, TurnDecision, TurnSettings};
use crate::message::{AgentMessage, INTERRUPTED_TOOL_RESULT, interrupted_result};
use crate::panic_payload::discard_panic;
use crate::tool::{AgentTool, AgentToolResult, ToolExecutionMode};
use crate::tool_exec::{panic_text, result_message};
use crate::tool_history::repair_tool_history;
use crate::transcript::Transcript;

/// Events buffered between the run and a slow reader before the run waits.
const EVENT_BUFFER: usize = 256;

/// How queued messages are handed to the loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QueueMode {
    /// One queued message per turn.
    #[default]
    OneAtATime,
    /// Every queued message at the next opportunity.
    All,
}

/// What a harness runs with. It can be changed between runs and between turns of a run.
#[derive(Clone)]
pub struct AgentHarnessConfig {
    pub provider: Arc<dyn ModelProvider>,
    pub model: String,
    pub system: String,
    pub tools: Vec<AgentTool>,
    pub options: RequestOptions,
    pub max_turns: Option<u32>,
    pub queue_mode: QueueMode,
    pub tool_execution: ToolExecutionMode,
    pub hooks: Arc<dyn AgentHooks>,
}

impl AgentHarnessConfig {
    pub fn new(provider: Arc<dyn ModelProvider>, model: impl Into<String>, system: impl Into<String>) -> Self {
        Self {
            provider,
            model: model.into(),
            system: system.into(),
            tools: Vec::new(),
            options: RequestOptions::default(),
            max_turns: None,
            queue_mode: QueueMode::default(),
            tool_execution: ToolExecutionMode::default(),
            hooks: Arc::new(NoHooks),
        }
    }

    pub fn with_tools(mut self, tools: Vec<AgentTool>) -> Self {
        self.tools = tools;
        self
    }

    pub fn with_hooks(mut self, hooks: Arc<dyn AgentHooks>) -> Self {
        self.hooks = hooks;
        self
    }
}

impl std::fmt::Debug for AgentHarnessConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AgentHarnessConfig")
            .field("model", &self.model)
            .field("tools", &self.tools.iter().map(|tool| tool.name.as_str()).collect::<Vec<_>>())
            .field("max_turns", &self.max_turns)
            .field("queue_mode", &self.queue_mode)
            .finish_non_exhaustive()
    }
}

/// Messages waiting for the running agent.
#[derive(Debug, Clone, Default)]
pub struct QueuedMessages {
    pub steering: Vec<Arc<AgentMessage>>,
    pub follow_up: Vec<Arc<AgentMessage>>,
}

impl QueuedMessages {
    pub fn count(&self) -> usize {
        self.steering.len() + self.follow_up.len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HarnessError {
    #[error("the agent is already running; use steer() or follow_up() to queue a message")]
    AlreadyRunning,
}

/// Receives every event of every run, before the run's stream does.
pub trait EventListener: Send + Sync {
    fn on_event<'a>(&'a self, event: &'a AgentEvent) -> BoxFuture<'a, ()>;
}

struct FnListener<F>(F);

impl<F: Fn(&AgentEvent) + Send + Sync> EventListener for FnListener<F> {
    fn on_event<'a>(&'a self, event: &'a AgentEvent) -> BoxFuture<'a, ()> {
        (self.0)(event);
        Box::pin(async {})
    }
}

struct Inner {
    config: Mutex<AgentHarnessConfig>,
    transcript: Transcript,
    steering: Mutex<VecDeque<Arc<AgentMessage>>>,
    follow_up: Mutex<VecDeque<Arc<AgentMessage>>>,
    listeners: Mutex<Vec<(u64, Arc<dyn EventListener>)>>,
    next_listener_id: AtomicU64,
    /// The cancellation token of the active run.
    active: Mutex<Option<CancellationToken>>,
    /// The messages the loop of the active run has taken from the queues and not begun.
    taken: Mutex<Vec<Arc<AgentMessage>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Inner {
    fn drain(&self, queue: &Mutex<VecDeque<Arc<AgentMessage>>>) -> Vec<Arc<AgentMessage>> {
        let mode = lock(&self.config).queue_mode;
        let mut queue = lock(queue);
        match mode {
            QueueMode::All => queue.drain(..).collect(),
            QueueMode::OneAtATime => queue.pop_front().into_iter().collect(),
        }
    }

    /// Hand an event to every listener, in the order they subscribed. A listener that
    /// panics does not keep the event from the ones after it; what the first of them
    /// panicked with is returned.
    async fn notify(&self, event: &AgentEvent) -> Option<Box<dyn std::any::Any + Send>> {
        let listeners: Vec<Arc<dyn EventListener>> = lock(&self.listeners).iter().map(|(_, listener)| Arc::clone(listener)).collect();
        let mut failed = None;
        for listener in listeners {
            let heard = match std::panic::catch_unwind(AssertUnwindSafe(|| listener.on_event(event))) {
                Ok(heard) => AssertUnwindSafe(heard).catch_unwind().await,
                Err(panic) => Err(panic),
            };
            if let Err(panic) = heard {
                // The first is kept for the caller; any other is dropped here, and its own
                // value may panic again as it is dropped.
                if failed.is_none() {
                    failed = Some(panic);
                } else {
                    discard_panic(panic);
                }
            }
        }
        failed
    }
}

/// Removes a listener when dropped or when `unsubscribe` is called.
#[must_use = "dropping a Subscription removes the listener"]
pub struct Subscription {
    inner: std::sync::Weak<Inner>,
    id: u64,
}

impl std::fmt::Debug for Subscription {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Subscription").field("id", &self.id).finish()
    }
}

impl Subscription {
    pub fn unsubscribe(self) {}

    /// Keep the listener for the lifetime of the harness.
    pub fn forever(mut self) {
        self.inner = std::sync::Weak::new();
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.upgrade() {
            lock(&inner.listeners).retain(|(id, _)| *id != self.id);
        }
    }
}

/// The loop-facing side of the harness: current settings and queues, then the host's hooks.
struct HarnessHooks {
    inner: Arc<Inner>,
    host: Arc<dyn AgentHooks>,
}

impl AgentHooks for HarnessHooks {
    fn before_turn<'a>(&'a self, settings: &'a mut TurnSettings, signal: &'a CancellationToken) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            // Read the configuration again so a change made during the run applies from here.
            *settings = settings_of(&lock(&self.inner.config));
            self.host.before_turn(settings, signal).await;
        })
    }

    fn transform_context<'a>(&'a self, messages: Vec<Message>, signal: &'a CancellationToken) -> BoxFuture<'a, Result<Vec<Message>, String>> {
        self.host.transform_context(messages, signal)
    }

    fn before_tool_call<'a>(&'a self, call: &'a ToolCall, signal: &'a CancellationToken) -> BoxFuture<'a, ToolGate> {
        self.host.before_tool_call(call, signal)
    }

    fn after_tool_call<'a>(&'a self, call: &'a ToolCall, outcome: ToolOutcome) -> BoxFuture<'a, ToolOutcome> {
        self.host.after_tool_call(call, outcome)
    }

    fn finish_turn<'a>(&'a self, turn: &'a AgentTurnContext, signal: &'a CancellationToken) -> BoxFuture<'a, Option<TurnDecision>> {
        self.host.finish_turn(turn, signal)
    }

    // What the loop takes is in no queue any more and not in the conversation yet. It is
    // kept in `taken` until it begins, so that a run that is closed after a panic can still
    // make it part of the conversation.

    fn steering_messages(&self) -> Vec<Arc<AgentMessage>> {
        // Recorded as taken before the host's own hook runs, which can panic: these are
        // already out of the queue, and must not be lost along with it if it does.
        let mut messages = self.inner.drain(&self.inner.steering);
        lock(&self.inner.taken).extend(messages.iter().cloned());
        let host_messages = self.host.steering_messages();
        lock(&self.inner.taken).extend(host_messages.iter().cloned());
        messages.extend(host_messages);
        messages
    }

    fn follow_up_messages(&self) -> Vec<Arc<AgentMessage>> {
        let mut messages = self.inner.drain(&self.inner.follow_up);
        lock(&self.inner.taken).extend(messages.iter().cloned());
        let host_messages = self.host.follow_up_messages();
        lock(&self.inner.taken).extend(host_messages.iter().cloned());
        messages.extend(host_messages);
        messages
    }
}

fn settings_of(config: &AgentHarnessConfig) -> TurnSettings {
    TurnSettings {
        provider: Arc::clone(&config.provider),
        model: config.model.clone(),
        system: config.system.clone(),
        tools: config.tools.clone(),
        options: config.options.clone(),
    }
}

/// Clears the running state when the run task ends, however it ends.
struct RunGuard {
    inner: Arc<Inner>,
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        // active's lock stays held while taken is cleared: start() takes the same lock
        // first too, so a new run cannot begin and take its own messages into taken between
        // this clearing active and this clearing taken, only to have the latter wipe them.
        let mut active = lock(&self.inner.active);
        *active = None;
        lock(&self.inner.taken).clear();
    }
}

/// What a run has begun and not ended, and what it has added so far. A run that is closed
/// after a panic ends what is open, so that every start event has its end event and
/// `agent_end` lists the run's messages, whatever happened.
#[derive(Default)]
struct Open {
    /// Whether the run has said that it began.
    run: bool,
    /// Whether the run has said that it ended. Nothing is closed after that.
    ended: bool,
    turn: bool,
    /// The assistant message of the open turn, once it is complete, and the tool results
    /// that came after it.
    answer: Option<Arc<AgentMessage>>,
    results: Vec<Arc<AgentMessage>>,
    /// The message that has begun and not ended.
    message: Option<Arc<AgentMessage>>,
    /// The tools that are running: the id of the call, and the tool's name.
    tools: Vec<(String, String)>,
    /// The tools that have ended, with what they ended with, whose result message has not
    /// been announced. The loop adds that message after the end event, so a run that is
    /// closed right after the end was announced has the end and not the result.
    finished: Vec<(String, String, AgentToolResult, bool)>,
    /// The messages a run begins with and has not announced yet: repairs of the
    /// conversation as it was, which the run did not add (`false`), then the prompts.
    unannounced: Vec<(Arc<AgentMessage>, bool)>,
    /// The messages the run has added and announced.
    added: Vec<Arc<AgentMessage>>,
}

impl Open {
    fn note(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::AgentStart => self.run = true,
            AgentEvent::AgentEnd { .. } => self.ended = true,
            AgentEvent::TurnStart | AgentEvent::TurnEnd { .. } => {
                self.turn = matches!(event, AgentEvent::TurnStart);
                self.answer = None;
                self.results.clear();
                self.finished.clear();
            }
            AgentEvent::MessageStart { message } => self.message = Some(Arc::clone(message)),
            AgentEvent::MessageEnd { message } => {
                self.message = None;
                let begun_with = self.unannounced.iter().position(|(known, _)| Arc::ptr_eq(known, message));
                if begun_with.is_none_or(|index| self.unannounced.remove(index).1) {
                    self.added.push(Arc::clone(message));
                }
                match message.as_ref() {
                    AgentMessage::Assistant(_) => self.answer = Some(Arc::clone(message)),
                    AgentMessage::ToolResult(result) => {
                        self.finished.retain(|(id, ..)| *id != result.tool_call_id);
                        if self.answer.is_some() {
                            self.results.push(Arc::clone(message));
                        }
                    }
                    _ => {}
                }
            }
            AgentEvent::ToolExecutionStart { tool_call_id, tool_name, .. } => self.tools.push((tool_call_id.clone(), tool_name.clone())),
            AgentEvent::ToolExecutionEnd { tool_call_id, tool_name, result, is_error } => {
                self.tools.retain(|(id, _)| id != tool_call_id);
                self.finished.push((tool_call_id.clone(), tool_name.clone(), result.clone(), *is_error));
            }
            _ => {}
        }
    }
}

/// Hands a run's events to the listeners, then to whoever reads the run.
struct Delivery {
    inner: Arc<Inner>,
    reader: Option<mpsc::Sender<AgentEvent>>,
    signal: CancellationToken,
    detached: Arc<AtomicBool>,
    open: Open,
}

impl Delivery {
    /// Deliver an event. Every listener and the reader get it, also when a listener fails
    /// on it: nobody is left with a part of the run that the others did not see. The failure
    /// ends the run after that.
    async fn send(&mut self, event: AgentEvent) {
        if let AgentEvent::MessageStart { message } = &event {
            // A message the loop took from a queue has begun.
            lock(&self.inner.taken).retain(|taken| !Arc::ptr_eq(taken, message));
        }
        self.open.note(&event);
        let failed = self.inner.notify(&event).await;
        self.hand_to_reader(event).await;
        if let Some(panic) = failed {
            std::panic::resume_unwind(panic);
        }
    }

    /// Deliver an event of a run that is being closed after a panic. A listener that fails
    /// on it is passed over: the other listeners and the reader still get it.
    async fn send_closing(&mut self, event: AgentEvent) {
        if let Some(panic) = self.inner.notify(&event).await {
            discard_panic(panic);
        }
        self.hand_to_reader(event).await;
    }

    async fn hand_to_reader(&mut self, event: AgentEvent) {
        if let Some(sender) = &self.reader
            && sender.send(event).await.is_err()
        {
            // Nobody reads the run any more. Stop it, but let it finish: every tool call still
            // gets its result and listeners still hear about it.
            self.reader = None;
            if !self.detached.load(Ordering::SeqCst) {
                self.signal.cancel();
            }
        }
    }
}

/// The events of one run.
///
/// Read it to the end to follow the run. Dropping it early cancels the run, unless
/// [`detach`](AgentRun::detach) was called.
#[must_use = "an AgentRun cancels its run when dropped; read it to the end or detach it"]
pub struct AgentRun {
    events: mpsc::Receiver<AgentEvent>,
    signal: CancellationToken,
    detached: Arc<AtomicBool>,
}

impl std::fmt::Debug for AgentRun {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("AgentRun").finish_non_exhaustive()
    }
}

impl AgentRun {
    /// Let the run continue on its own. Listeners still receive its events.
    pub fn detach(self) {
        self.detached.store(true, Ordering::SeqCst);
    }

    /// Ask the run to stop. It still ends with `agent_end`.
    pub fn cancel(&self) {
        self.signal.cancel();
    }

    /// Read the run to its end and return every event.
    pub async fn collect(mut self) -> Vec<AgentEvent> {
        let mut events = Vec::new();
        while let Some(event) = self.next().await {
            events.push(event);
        }
        events
    }
}

impl Stream for AgentRun {
    type Item = AgentEvent;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<AgentEvent>> {
        self.events.poll_recv(context)
    }
}

impl Drop for AgentRun {
    fn drop(&mut self) {
        if !self.detached.load(Ordering::SeqCst) {
            self.signal.cancel();
        }
    }
}

/// A reusable agent: transcript, queues, listeners, and runs over them.
///
/// Cloning a harness gives another handle to the same agent.
#[derive(Clone)]
pub struct AgentHarness {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for AgentHarness {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("AgentHarness").field("messages", &self.inner.transcript.len()).field("running", &self.is_running()).finish_non_exhaustive()
    }
}

impl AgentHarness {
    pub fn new(config: AgentHarnessConfig) -> Self {
        Self::with_messages(config, Vec::new())
    }

    /// A harness that continues an existing transcript.
    pub fn with_messages(config: AgentHarnessConfig, messages: Vec<Arc<AgentMessage>>) -> Self {
        let inner = Inner {
            config: Mutex::new(config),
            transcript: Transcript::new(messages),
            steering: Mutex::new(VecDeque::new()),
            follow_up: Mutex::new(VecDeque::new()),
            listeners: Mutex::new(Vec::new()),
            next_listener_id: AtomicU64::new(0),
            active: Mutex::new(None),
            taken: Mutex::new(Vec::new()),
        };
        Self { inner: Arc::new(inner) }
    }

    /// The current transcript.
    pub fn messages(&self) -> Vec<Arc<AgentMessage>> {
        self.inner.transcript.snapshot()
    }

    pub fn append_message(&self, message: impl Into<AgentMessage>) {
        self.inner.transcript.push(Arc::new(message.into()));
    }

    /// Replace the transcript, for example after compaction. A running agent uses the new
    /// transcript from its next model request.
    pub fn replace_messages(&self, messages: Vec<Arc<AgentMessage>>) {
        self.inner.transcript.replace(messages);
    }

    pub fn config(&self) -> AgentHarnessConfig {
        lock(&self.inner.config).clone()
    }

    /// Change the configuration. A running agent picks the change up at its next model request.
    pub fn update_config(&self, change: impl FnOnce(&mut AgentHarnessConfig)) {
        change(&mut lock(&self.inner.config));
    }

    pub fn is_running(&self) -> bool {
        lock(&self.inner.active).is_some()
    }

    /// Ask the active run to stop.
    pub fn cancel(&self) {
        if let Some(signal) = lock(&self.inner.active).as_ref() {
            signal.cancel();
        }
    }

    /// Listen to every event of every run. Listeners run in subscription order, before the
    /// run's own stream sees the event, and each is awaited before the run continues.
    pub fn subscribe(&self, listener: Arc<dyn EventListener>) -> Subscription {
        let id = self.inner.next_listener_id.fetch_add(1, Ordering::SeqCst);
        lock(&self.inner.listeners).push((id, listener));
        Subscription { inner: Arc::downgrade(&self.inner), id }
    }

    /// [`subscribe`](Self::subscribe) with a plain function.
    pub fn subscribe_fn(&self, listener: impl Fn(&AgentEvent) + Send + Sync + 'static) -> Subscription {
        self.subscribe(Arc::new(FnListener(listener)))
    }

    /// Queue a message for the running agent to read after its current turn.
    pub fn steer(&self, message: impl Into<AgentMessage>) -> QueuedMessages {
        lock(&self.inner.steering).push_back(Arc::new(message.into()));
        self.queued_messages()
    }

    /// Queue a message for when the agent would otherwise stop.
    pub fn follow_up(&self, message: impl Into<AgentMessage>) -> QueuedMessages {
        lock(&self.inner.follow_up).push_back(Arc::new(message.into()));
        self.queued_messages()
    }

    pub fn queued_messages(&self) -> QueuedMessages {
        QueuedMessages { steering: lock(&self.inner.steering).iter().cloned().collect(), follow_up: lock(&self.inner.follow_up).iter().cloned().collect() }
    }

    /// Empty both queues and return what was in them.
    pub fn clear_queues(&self) -> QueuedMessages {
        QueuedMessages { steering: lock(&self.inner.steering).drain(..).collect(), follow_up: lock(&self.inner.follow_up).drain(..).collect() }
    }

    pub fn pop_latest_steering(&self) -> Option<Arc<AgentMessage>> {
        lock(&self.inner.steering).pop_back()
    }

    pub fn pop_latest_follow_up(&self) -> Option<Arc<AgentMessage>> {
        lock(&self.inner.follow_up).pop_back()
    }

    /// Append a message and run the agent on it.
    pub fn prompt(&self, message: impl Into<AgentMessage>) -> Result<AgentRun, HarnessError> {
        self.start(vec![Arc::new(message.into())], CancellationToken::new())
    }

    /// Run the agent on the transcript as it is.
    pub fn continue_run(&self) -> Result<AgentRun, HarnessError> {
        self.start(Vec::new(), CancellationToken::new())
    }

    /// [`prompt`](Self::prompt) for a host that has a cancel signal of its own. The run stops
    /// when `signal` is cancelled, and ends at once, as aborted, if it already was.
    pub fn prompt_under(&self, message: impl Into<AgentMessage>, signal: &CancellationToken) -> Result<AgentRun, HarnessError> {
        self.start(vec![Arc::new(message.into())], signal.child_token())
    }

    /// [`continue_run`](Self::continue_run) under the host's cancel signal.
    pub fn continue_under(&self, signal: &CancellationToken) -> Result<AgentRun, HarnessError> {
        self.start(Vec::new(), signal.child_token())
    }

    /// The events that close a run whose task panicked: a result for every tool call it left
    /// unanswered, then a failed assistant message that says what happened.
    fn closing_events(&self, model: &str, reason: &str, mut open: Open) -> Vec<AgentEvent> {
        let mut events = Vec::new();
        let mut say = |open: &mut Open, event: AgentEvent| {
            open.note(&event);
            events.push(event);
        };
        if !open.run {
            say(&mut open, AgentEvent::AgentStart);
        }
        // A message that had begun. A response that was still streaming is no part of the
        // conversation, and the error message ends it. Any other is complete, and ends as
        // what it is.
        let conversation = self.inner.transcript.snapshot();
        let streaming = open.message.as_ref().is_some_and(|message| !conversation.iter().any(|known| Arc::ptr_eq(known, message)));
        if let Some(message) = open.message.clone().filter(|_| !streaming) {
            say(&mut open, AgentEvent::MessageEnd { message });
        }
        // What the run began with and has not announced: the prompt, for one.
        for (message, _) in open.unannounced.clone() {
            if !open.turn {
                say(&mut open, AgentEvent::TurnStart);
            }
            say(&mut open, AgentEvent::MessageStart { message: Arc::clone(&message) });
            say(&mut open, AgentEvent::MessageEnd { message });
        }
        // What the loop had taken from the queues and not begun. It was sent to be part of
        // the conversation, and it is.
        for message in std::mem::take(&mut *lock(&self.inner.taken)) {
            if !conversation.iter().any(|known| Arc::ptr_eq(known, &message)) {
                self.inner.transcript.push(Arc::clone(&message));
            }
            if !open.turn {
                say(&mut open, AgentEvent::TurnStart);
            }
            say(&mut open, AgentEvent::MessageStart { message: Arc::clone(&message) });
            say(&mut open, AgentEvent::MessageEnd { message });
        }
        let finished = std::mem::take(&mut open.finished);
        for (tool_call_id, tool_name) in open.tools.clone() {
            let result = AgentToolResult::text(INTERRUPTED_TOOL_RESULT);
            say(&mut open, AgentEvent::ToolExecutionEnd { tool_call_id, tool_name, result, is_error: true });
        }
        // The loop releases a prefix of this turn's results, in call order. Fill the
        // suffix in the same order, using actual outcomes wherever already announced.
        // Results from earlier turns may reuse an id and are unrelated to this suffix.
        let answer = open.answer.clone();
        if let Some(answer) = answer.as_deref().and_then(AgentMessage::as_assistant).filter(|answer| !answer.stop_reason.is_failure()) {
            for call in answer.tool_calls().skip(open.results.len()) {
                let message = finished.iter().find(|(id, ..)| *id == call.id).map_or_else(
                    || Arc::new(AgentMessage::ToolResult(interrupted_result(&call.id, &call.name))),
                    |(_, _, result, is_error)| result_message(call, result, *is_error),
                );
                self.inner.transcript.push(Arc::clone(&message));
                say(&mut open, AgentEvent::MessageStart { message: Arc::clone(&message) });
                say(&mut open, AgentEvent::MessageEnd { message });
            }
        }
        // A turn that has its answer ends with it and with its results. The error message is
        // the answer of the turn it is in, as it is when a run ends for any other reason.
        if let Some(message) = open.answer.clone().filter(|_| open.turn) {
            let tool_results = open.results.clone();
            say(&mut open, AgentEvent::TurnEnd { message, tool_results });
        }
        if !open.turn {
            say(&mut open, AgentEvent::TurnStart);
        }
        let text = format!("The agent stopped because of an internal error: {reason}");
        let failure = Arc::new(AgentMessage::Assistant(AssistantMessage::failure(model, StopReason::Error, text)));
        self.inner.transcript.push(Arc::clone(&failure));
        if !streaming {
            say(&mut open, AgentEvent::MessageStart { message: Arc::clone(&failure) });
        }
        say(&mut open, AgentEvent::MessageEnd { message: Arc::clone(&failure) });
        say(&mut open, AgentEvent::TurnEnd { message: failure, tool_results: Vec::new() });
        events.push(AgentEvent::AgentEnd { messages: open.added });
        events
    }

    /// Give every tool call that has no result an interruption error. Returns the results that
    /// were appended to the transcript.
    pub fn append_interrupted_tool_results(&self) -> Vec<Arc<AgentMessage>> {
        let messages = self.inner.transcript.snapshot();
        let existing: std::collections::HashSet<_> = messages.iter().map(Arc::as_ptr).collect();
        let repair = repair_tool_history(&messages);
        let repairs: Vec<_> = repair.messages.into_iter().filter(|message| !existing.contains(&Arc::as_ptr(message))).collect();
        self.inner.transcript.extend(repairs.iter().cloned());
        repairs
    }

    fn start(&self, prompts: Vec<Arc<AgentMessage>>, signal: CancellationToken) -> Result<AgentRun, HarnessError> {
        {
            let mut active = lock(&self.inner.active);
            if active.is_some() {
                return Err(HarnessError::AlreadyRunning);
            }
            *active = Some(signal.clone());
            lock(&self.inner.taken).clear();
        }
        let guard = RunGuard { inner: Arc::clone(&self.inner) };

        // Dangling tool calls are repaired here, inside the run, so the repairs flow through
        // events and reach listeners such as persistence.
        let prelude = self.append_interrupted_tool_results();
        let begins_with = prelude.iter().map(|message| (Arc::clone(message), false)).chain(prompts.iter().map(|message| (Arc::clone(message), true))).collect();
        let config = self.config();
        let hooks = Arc::new(HarnessHooks { inner: Arc::clone(&self.inner), host: Arc::clone(&config.hooks) });
        let loop_config = AgentLoopConfig { settings: settings_of(&config), max_turns: config.max_turns, tool_execution: config.tool_execution, hooks };
        let events = run_agent_loop(loop_config, self.inner.transcript.clone(), RunInput { prompts, prelude }, signal.clone());

        let (sender, receiver) = mpsc::channel(EVENT_BUFFER);
        let detached = Arc::new(AtomicBool::new(false));
        let open = Open { unannounced: begins_with, ..Open::default() };
        let mut delivery = Delivery { inner: Arc::clone(&self.inner), reader: Some(sender), signal: signal.clone(), detached: Arc::clone(&detached), open };
        let harness = self.clone();
        let model = config.model.clone();
        tokio::spawn(async move {
            let _guard = guard;
            let run = async {
                let mut events = std::pin::pin!(events);
                while let Some(event) = events.next().await {
                    delivery.send(event).await;
                }
            };
            let outcome = AssertUnwindSafe(run).catch_unwind().await;
            if let Err(panic) = outcome {
                // A bug in the loop or in a listener. The run still ends the way every run
                // ends: what had begun gets its end, the transcript stays one a provider
                // accepts, and the last event is `agent_end`. Each closing event is delivered
                // by itself, so a listener that fails once more does not keep `agent_end`
                // from the others or from the reader.
                let reason = panic_text(panic.as_ref());
                discard_panic(panic);
                let open = std::mem::take(&mut delivery.open);
                if open.ended {
                    // A listener failed on `agent_end`. The run had ended, and everyone has
                    // been told so: there is nothing left to close.
                    return;
                }
                let events = std::panic::catch_unwind(AssertUnwindSafe(|| harness.closing_events(&model, &reason, open))).unwrap_or_else(|panic| {
                    discard_panic(panic);
                    vec![AgentEvent::AgentEnd { messages: Vec::new() }]
                });
                for event in events {
                    delivery.send_closing(event).await;
                }
            }
        });
        Ok(AgentRun { events: receiver, signal, detached })
    }
}
