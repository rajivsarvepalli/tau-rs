//! # tau-ai
//!
//! Tau's provider layer. It owns the provider-neutral message model and the canonical
//! assistant event stream, and translates each vendor API into that stream.
//!
//! Nothing here knows about agents, tools that run, sessions, config files or terminals. The
//! layers above meet this one at two types: [`Message`] going in and
//! [`AssistantMessageEvent`] coming out of [`ModelProvider::stream`].

pub mod builder;
pub mod convert;
pub mod event;
pub mod eventstream;
pub mod http;
pub mod json;
pub mod message;
pub mod model;
pub mod provider;
pub mod providers;
pub mod retry;
pub mod sse;

pub use builder::{ABORTED_MESSAGE, BlockMode, StreamBuilder};
pub use event::{AssistantMessageEvent, DoneReason, ErrorReason};
pub use message::{
    AssistantContent, AssistantDiagnosticError, AssistantMessage, AssistantMessageDiagnostic, ContentBlock, ImageContent, JsonObject, Message, ResponseTiming,
    StopReason, TextContent, ThinkingContent, ToolCall, ToolResultMessage, Usage, UsageCost, UserContent, UserMessage, now_ms,
};
pub use model::{InputModality, RuntimeModel, RuntimeModelCatalog, RuntimeModelLimits};
pub use provider::{BoxFuture, CancellationToken, EventStream, ModelProvider, ProviderError, Reasoning, StreamRequest, ToolSpec};
pub use retry::RetryPolicy;
