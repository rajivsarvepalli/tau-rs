//! The provider contract: one request in, one canonical event stream out.

use std::future::Future;
use std::pin::Pin;

use futures_core::Stream;
use serde::{Deserialize, Serialize};
pub use tokio_util::sync::CancellationToken;

use crate::event::AssistantMessageEvent;
use crate::message::{JsonObject, Message};
use crate::model::{RuntimeModelCatalog, RuntimeModelLimits};

/// A boxed, sendable future. Used where a trait must stay object-safe.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The stream a provider returns: canonical events ending in exactly one terminal event.
pub type EventStream = Pin<Box<dyn Stream<Item = AssistantMessageEvent> + Send + 'static>>;

/// What a model needs to know about a tool: its name, what it does, and its JSON Schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: JsonObject,
}

/// How much the model should reason on one request, in terms each adapter maps to its API.
///
/// The coding layer turns a user-facing thinking level into one of these using the model's
/// catalog metadata, so adapters never need to know about levels or catalogs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Reasoning {
    /// Send no reasoning parameter: the provider's default.
    #[default]
    Default,
    /// Ask the provider to switch reasoning off, explicitly. Use it only for models that
    /// accept an explicit "off"; for others send `Default`.
    Off,
    /// An effort value in the provider's own vocabulary, such as `low`, `high` or `max`.
    Effort(String),
    /// A thinking-token budget.
    Budget(u64),
    /// Provider-managed (adaptive) thinking with an effort hint.
    Adaptive(String),
}

impl Reasoning {
    /// True when the request asks for reasoning.
    pub fn is_enabled(&self) -> bool {
        matches!(self, Self::Effort(_) | Self::Budget(_) | Self::Adaptive(_))
    }
}

/// One model request.
#[derive(Debug, Clone, Default)]
pub struct StreamRequest {
    /// Tau's model id, recorded on the response.
    pub model: String,
    /// The model name to send when it differs from `model`, for example a gateway route suffix.
    pub wire_model: Option<String>,
    pub system: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    pub reasoning: Reasoning,
    pub max_tokens: Option<u64>,
    /// Whether the model accepts images; without it images become explicit placeholders.
    pub supports_images: bool,
    /// Stable id a provider may use for request routing or prompt-cache affinity.
    pub session_id: Option<String>,
}

impl StreamRequest {
    /// The model name to put on the wire.
    pub fn wire_model(&self) -> &str {
        self.wire_model.as_deref().filter(|model| !model.is_empty()).unwrap_or(&self.model)
    }
}

/// A failure outside a response stream: configuration, credentials, discovery.
///
/// Failures *inside* a response are not errors of this type; they arrive as the stream's
/// terminal `error` event so that frontends see them like any other outcome.
#[derive(Debug, Clone, thiserror::Error)]
pub enum ProviderError {
    #[error("{0}")]
    Config(String),
    #[error("{0}")]
    Auth(String),
    #[error("{provider} request failed with status {status}: {detail}")]
    Http { provider: String, status: u16, detail: String },
    #[error("{0}")]
    Transport(String),
    #[error("{0}")]
    InvalidResponse(String),
}

/// A model provider: translates one vendor API into Tau's canonical event stream.
pub trait ModelProvider: Send + Sync {
    /// Stream one response.
    ///
    /// The stream always ends with `done` or `error`; it never panics on provider failures and
    /// never ends silently. Cancelling `signal` ends it promptly with an `aborted` error event.
    fn stream(&self, request: StreamRequest, signal: CancellationToken) -> EventStream;

    /// The models this account can use, when the provider can report them.
    fn discover_models(&self) -> BoxFuture<'_, Result<Option<RuntimeModelCatalog>, ProviderError>> {
        Box::pin(async { Ok(None) })
    }

    /// Live limits for one model, when the provider can report them.
    fn discover_model_limits<'a>(&'a self, _model: &'a str) -> BoxFuture<'a, Result<Option<RuntimeModelLimits>, ProviderError>> {
        Box::pin(async { Ok(None) })
    }
}

impl<P: ModelProvider + ?Sized> ModelProvider for std::sync::Arc<P> {
    fn stream(&self, request: StreamRequest, signal: CancellationToken) -> EventStream {
        (**self).stream(request, signal)
    }

    fn discover_models(&self) -> BoxFuture<'_, Result<Option<RuntimeModelCatalog>, ProviderError>> {
        (**self).discover_models()
    }

    fn discover_model_limits<'a>(&'a self, model: &'a str) -> BoxFuture<'a, Result<Option<RuntimeModelLimits>, ProviderError>> {
        (**self).discover_model_limits(model)
    }
}
