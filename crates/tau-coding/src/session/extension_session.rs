//! An extension can work with its session and request shutdown, but only the owner waits
//! for shutdown. Otherwise a callback could wait for the session to finish that callback.

use std::path::Path;
use std::sync::{Arc, RwLock, Weak};

use tau_agent::AgentMessage;
use tau_agent::session::SessionEntry;
use tau_ai::{CancellationToken, UserContent};

use super::{CodingSession, PromptOutcome, SessionError, SessionEvents, Shared, StreamingBehavior};
use crate::catalog::Catalog;
use crate::config::Config;
use crate::events::{CompactionResult, SessionEvent};
use crate::extensions::UiBridge;
use crate::paths::TauPaths;
use crate::state::ModelRef;
use crate::stats::SessionStats;
use crate::trust::{ProtectedResources, TrustResolution};

/// A tool's weak link to the session, which does not exist when the tool is registered.
#[derive(Clone, Default)]
pub struct SessionHandle {
    slot: Arc<RwLock<Weak<Shared>>>,
}

impl std::fmt::Debug for SessionHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionHandle").field("bound", &self.get().is_some()).finish()
    }
}

impl SessionHandle {
    pub fn get(&self) -> Option<ExtensionSession> {
        let slot = self.slot.read().unwrap_or_else(|poisoned| poisoned.into_inner());
        CodingSession::from_weak(&slot).map(ExtensionSession::new)
    }

    pub(super) fn bind(&self, session: &CodingSession) {
        *self.slot.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::downgrade(&session.shared);
    }
}

/// A session as seen from extension code. Only the owner of a `CodingSession` can await
/// close. A callback that requests close must return rather than wait for the owner.
#[derive(Clone, Debug)]
pub struct ExtensionSession {
    pub(crate) inner: CodingSession,
}

impl ExtensionSession {
    pub(crate) fn new(inner: CodingSession) -> Self {
        Self { inner }
    }

    pub fn request_close(&self) {
        self.inner.request_close();
    }

    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }

    pub fn cancel(&self) {
        self.inner.cancel();
    }

    /// Listen for another run. The subscription wakes as closed at the start of shutdown,
    /// so waiting for that run from a callback cannot prevent the session from closing.
    pub fn subscribe(&self) -> Result<ExtensionEvents, SessionError> {
        if self.inner.is_closed() {
            return Err(SessionError::Closed);
        }
        Ok(ExtensionEvents { events: self.inner.subscribe(), closing: self.inner.shared.close_requested.clone() })
    }

    /// Which session this is. An extension that keeps files of its own files them under this,
    /// so that two sessions in one directory do not share what each has saved.
    pub fn session_id(&self) -> String {
        self.inner.session_id()
    }

    pub fn cwd(&self) -> &Path {
        self.inner.cwd()
    }

    pub fn paths(&self) -> &TauPaths {
        self.inner.paths()
    }

    pub fn config(&self) -> &Config {
        self.inner.config()
    }

    pub fn catalog(&self) -> Catalog {
        self.inner.catalog()
    }

    /// The provider this session was given instead of one built from the catalog, if it was
    /// handed one.
    ///
    /// An extension that opens a *second* session — a subagent answering one question in its own
    /// context, a checker that re-asks the last one — has to give the child the same provider the
    /// person is talking through. Without it the child goes to the network where the parent goes to
    /// a scripted provider or a local proxy, which makes the child both untestable and wrong.
    pub fn provider_override(&self) -> Option<Arc<dyn tau_ai::ModelProvider>> {
        self.inner.provider_override()
    }

    pub fn project_trust(&self) -> (ProtectedResources, TrustResolution) {
        self.inner.project_trust()
    }

    pub fn model(&self) -> ModelRef {
        self.inner.model()
    }

    /// The name a person or the model gave this session, if it has one. An extension that writes
    /// something about the session — a hand-off file, an export, a line in a tracker — wants this
    /// rather than an id a person cannot read.
    pub fn session_name(&self) -> Option<String> {
        self.inner.session_name()
    }

    pub fn stats(&self) -> SessionStats {
        self.inner.stats()
    }

    pub fn messages(&self) -> Vec<Arc<AgentMessage>> {
        self.inner.messages()
    }

    pub fn ui(&self) -> Arc<dyn UiBridge> {
        self.inner.ui()
    }

    pub async fn send_user_message(&self, text: &str, behavior: StreamingBehavior) -> Result<PromptOutcome, SessionError> {
        self.inner.send_user_message(text, behavior).await
    }

    pub async fn send_custom_message(
        &self,
        custom_type: &str,
        content: impl Into<UserContent>,
        display: bool,
        details: serde_json::Value,
        trigger_turn: bool,
    ) -> Result<(), SessionError> {
        self.inner.send_custom_message(custom_type, content, display, details, trigger_turn).await
    }

    pub async fn append_custom_entry(&self, custom_type: &str, data: serde_json::Value) -> Result<SessionEntry, SessionError> {
        self.inner.append_custom_entry(custom_type, data).await
    }

    /// What the session's conversation is made of, oldest first: every entry of the line the
    /// person is on. Use [`messages`](Self::messages) for what the model is shown.
    pub fn line(&self) -> Vec<SessionEntry> {
        self.inner.line()
    }

    /// The data an extension stored with [`append_custom_entry`](Self::append_custom_entry), of
    /// one type, oldest first — read back from the conversation as it now stands.
    ///
    /// An extension that keeps state of its own has to answer two questions when it is asked for
    /// it: which type is mine, and which of these entries still count. This answers the second by
    /// walking only the current line, so a value saved in a branch that was abandoned does not
    /// come back. The last of what it returns is the current one; all of them are the history.
    pub fn custom_entries(&self, custom_type: &str) -> Vec<serde_json::Value> {
        self.inner.custom_data(custom_type)
    }

    pub async fn continue_run(&self) -> Result<PromptOutcome, SessionError> {
        self.inner.continue_run().await
    }

    pub async fn compact(&self, instructions: Option<&str>) -> Result<CompactionResult, SessionError> {
        self.inner.compact(instructions).await
    }
}

/// Run events for extension code. A close request is an error instead of a final event:
/// shutdown can be waiting for the callback doing the reading to return.
#[derive(Debug)]
pub struct ExtensionEvents {
    events: SessionEvents,
    closing: CancellationToken,
}

impl ExtensionEvents {
    pub async fn recv(&mut self) -> Result<SessionEvent, SessionError> {
        tokio::select! {
            biased;
            () = self.closing.cancelled() => Err(SessionError::Closed),
            event = self.events.recv() => event.ok_or(SessionError::Closed),
        }
    }

    pub async fn until_settled(&mut self) -> Result<Vec<SessionEvent>, SessionError> {
        let mut events = Vec::new();
        loop {
            let event = self.recv().await?;
            let settled = matches!(event, SessionEvent::AgentSettled);
            events.push(event);
            if settled {
                return Ok(events);
            }
        }
    }
}
