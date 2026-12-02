//! # tau-agent
//!
//! Tau's portable agent core: transcript messages, tools, events, the agent loop, the harness
//! and session primitives.
//!
//! ```text
//! AgentHarness = reusable agent brain
//! ```
//!
//! Nothing in this crate knows about a terminal, a config directory, slash commands or
//! rendering. A frontend sends a prompt, reads [`AgentEvent`]s, and draws what it sees:
//!
//! ```no_run
//! # use std::sync::Arc;
//! # use futures_util::StreamExt;
//! # use tau_agent::{AgentHarness, AgentHarnessConfig, AgentMessage};
//! # async fn example(provider: Arc<dyn tau_ai::ModelProvider>) -> Result<(), tau_agent::HarnessError> {
//! let harness = AgentHarness::new(AgentHarnessConfig::new(provider, "my-model", "You are a helpful coding agent."));
//! let mut events = harness.prompt(AgentMessage::user("Explain this package"))?;
//! while let Some(event) = events.next().await {
//!     println!("{}", event.kind());
//! }
//! # Ok(())
//! # }
//! ```

pub mod agent_loop;
pub mod event;
pub mod harness;
pub mod hooks;
pub mod message;
mod panic_payload;
pub mod schema;
pub mod session;
pub mod tool;
mod tool_exec;
pub mod tool_history;
pub mod transcript;

pub use agent_loop::{AgentLoopConfig, RunInput, provider_context, run_agent_loop};
pub use event::AgentEvent;
pub use harness::{AgentHarness, AgentHarnessConfig, AgentRun, EventListener, HarnessError, QueueMode, QueuedMessages, Subscription};
pub use hooks::{AgentHooks, AgentTurnContext, NoHooks, RequestOptions, ToolGate, ToolOutcome, TurnDecision, TurnSettings};
pub use message::{AgentMessage, BashExecutionMessage, BranchSummaryMessage, CompactionSummaryMessage, CustomMessage, INTERRUPTED_TOOL_RESULT, convert_to_llm};
pub use panic_payload::discard_panic;
pub use tool::{AgentTool, AgentToolResult, ToolContext, ToolError, ToolExecutionMode, ToolExecutor, ToolResult};
pub use tool_exec::TOOL_ABORT_GRACE;
pub use tool_history::{ToolHistoryRepair, repair_tool_history, replayable_history, strip_failed_turns};
pub use transcript::Transcript;
