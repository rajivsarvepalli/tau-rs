//! The points where a host can observe and steer a run.
//!
//! Every method has a default that does nothing, so a host implements only what it needs. The
//! loop knows nothing about who is listening: a coding session, a test, or another application.

use std::sync::Arc;

use tau_ai::{BoxFuture, CancellationToken, Message, ModelProvider, Reasoning, ToolCall};

use crate::message::AgentMessage;
use crate::tool::{AgentTool, AgentToolResult};

/// Per-request options passed through to the provider.
#[derive(Debug, Clone, Default)]
pub struct RequestOptions {
    pub reasoning: Reasoning,
    pub max_tokens: Option<u64>,
    /// Whether the model accepts images.
    pub supports_images: bool,
    /// The model name to send when it differs from the model id.
    pub wire_model: Option<String>,
    /// Stable id for provider-side routing and prompt-cache affinity.
    pub session_id: Option<String>,
}

/// Everything one model request is made with. `before_turn` may change any of it.
#[derive(Clone)]
pub struct TurnSettings {
    pub provider: Arc<dyn ModelProvider>,
    pub model: String,
    pub system: String,
    pub tools: Vec<AgentTool>,
    pub options: RequestOptions,
}

impl std::fmt::Debug for TurnSettings {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TurnSettings")
            .field("model", &self.model)
            .field("tools", &self.tools.iter().map(|tool| tool.name.as_str()).collect::<Vec<_>>())
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

/// The answer of `before_tool_call`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolGate {
    Allow,
    /// Do not run the tool; the reason becomes the tool's error result.
    Block(String),
}

/// A finished tool call as the model will see it.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolOutcome {
    pub result: AgentToolResult,
    pub is_error: bool,
}

impl ToolOutcome {
    pub fn error(message: impl Into<String>) -> Self {
        Self { result: AgentToolResult::text(message), is_error: true }
    }
}

/// A finished turn, given to `finish_turn` before `turn_end` is emitted.
#[derive(Debug, Clone)]
pub struct AgentTurnContext {
    /// The turn's assistant message.
    pub message: Arc<AgentMessage>,
    pub tool_results: Vec<Arc<AgentMessage>>,
    /// The whole transcript at this point.
    pub messages: Vec<Arc<AgentMessage>>,
    /// The messages this run has added so far, prompts included.
    pub new_messages: Vec<Arc<AgentMessage>>,
}

/// What `finish_turn` may ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnDecision {
    /// End the run now, successfully, without reading the queues again.
    End,
    /// Make sure one more model request follows, even if nothing else asks for one.
    Continue,
}

/// The host side of a run.
pub trait AgentHooks: Send + Sync {
    /// Before each model request. Change the request's settings here; this is also the place to
    /// compact or replace the transcript, which the request reads afterwards.
    fn before_turn<'a>(&'a self, settings: &'a mut TurnSettings, signal: &'a CancellationToken) -> BoxFuture<'a, ()> {
        let _ = (settings, signal);
        Box::pin(async {})
    }

    /// Edit the provider-bound copy of the context for one request. Nothing here is persisted.
    ///
    /// An error means the host could not prepare the request. Nothing is sent then: the turn
    /// ends with the error as its message. Sending the context as it was would undo whatever
    /// the host meant to do to it.
    fn transform_context<'a>(&'a self, messages: Vec<Message>, signal: &'a CancellationToken) -> BoxFuture<'a, Result<Vec<Message>, String>> {
        let _ = signal;
        Box::pin(async move { Ok(messages) })
    }

    /// Before a tool runs, with its checked arguments.
    fn before_tool_call<'a>(&'a self, call: &'a ToolCall, signal: &'a CancellationToken) -> BoxFuture<'a, ToolGate> {
        let _ = (call, signal);
        Box::pin(async { ToolGate::Allow })
    }

    /// After a tool finished (or was blocked or failed). Return the outcome to record. `call`
    /// has the arguments `before_tool_call` saw.
    fn after_tool_call<'a>(&'a self, call: &'a ToolCall, outcome: ToolOutcome) -> BoxFuture<'a, ToolOutcome> {
        let _ = call;
        Box::pin(async move { outcome })
    }

    /// After a turn's messages are in the transcript and before `turn_end`.
    ///
    /// A decision is ignored when the turn failed or was aborted.
    fn finish_turn<'a>(&'a self, turn: &'a AgentTurnContext, signal: &'a CancellationToken) -> BoxFuture<'a, Option<TurnDecision>> {
        let _ = (turn, signal);
        Box::pin(async { None })
    }

    /// Messages to inject after the current turn (the user typed while the agent worked).
    fn steering_messages(&self) -> Vec<Arc<AgentMessage>> {
        Vec::new()
    }

    /// Messages to run once the agent would otherwise stop.
    fn follow_up_messages(&self) -> Vec<Arc<AgentMessage>> {
        Vec::new()
    }
}

/// Hooks that do nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoHooks;

impl AgentHooks for NoHooks {}
