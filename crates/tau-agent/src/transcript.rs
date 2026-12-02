//! The transcript a run reads and extends.

use std::sync::{Arc, Mutex, MutexGuard};

use crate::message::AgentMessage;

/// A shared, ordered list of finished messages.
///
/// The loop appends to it and the host may replace it (for example after compaction); the next
/// model request always reads the current contents. Cloning the handle shares the list.
#[derive(Debug, Clone, Default)]
pub struct Transcript {
    messages: Arc<Mutex<Vec<Arc<AgentMessage>>>>,
}

impl Transcript {
    pub fn new(messages: Vec<Arc<AgentMessage>>) -> Self {
        Self { messages: Arc::new(Mutex::new(messages)) }
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Arc<AgentMessage>>> {
        self.messages.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The current messages. Cheap: messages are shared, not copied.
    pub fn snapshot(&self) -> Vec<Arc<AgentMessage>> {
        self.lock().clone()
    }

    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    pub fn last(&self) -> Option<Arc<AgentMessage>> {
        self.lock().last().cloned()
    }

    pub fn push(&self, message: Arc<AgentMessage>) {
        self.lock().push(message);
    }

    pub fn extend(&self, messages: impl IntoIterator<Item = Arc<AgentMessage>>) {
        self.lock().extend(messages);
    }

    /// Replace the whole transcript.
    pub fn replace(&self, messages: Vec<Arc<AgentMessage>>) {
        *self.lock() = messages;
    }
}
