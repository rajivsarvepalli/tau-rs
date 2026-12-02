//! Session entry writes and their retry queue.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures_util::FutureExt;
use tau_agent::session::{EntryKind, SessionEntry};
use tokio::sync::MutexGuard;

use super::{CodingSession, SessionError};
use crate::events::{NoticeLevel, SessionEvent};

impl CodingSession {
    /// Add entries under the active tip. A new session's settings alone do not make a file.
    pub(crate) async fn append(&self, kinds: Vec<EntryKind>, flush: bool) -> Vec<SessionEntry> {
        let write = self.shared.write_lock.lock().await;
        self.append_locked(&write, kinds, flush).await
    }

    /// Hold this lock across the write and any publication that must precede shutdown.
    /// Never call an extension before releasing it.
    pub(super) async fn append_locked(&self, write: &MutexGuard<'_, ()>, kinds: Vec<EntryKind>, flush: bool) -> Vec<SessionEntry> {
        if kinds.is_empty() {
            return Vec::new();
        }
        let (added, flush) = {
            let mut core = self.core();
            let mut added = Vec::with_capacity(kinds.len());
            for kind in kinds {
                let entry = SessionEntry::new(core.leaf_id.clone(), kind);
                core.leaf_id = Some(entry.id.clone());
                core.entries.push(entry.clone());
                added.push(entry);
            }
            core.unwritten.extend(added.iter().cloned());
            if let Err(error) = core.refresh_state() {
                drop(core);
                self.notice(NoticeLevel::Error, format!("The session tree could not be replayed: {error}"));
                return added;
            }
            let flush = flush || core.materialized || core.owes_entries;
            core.owes_entries = flush;
            (added, flush)
        };
        if flush {
            self.flush_pending(write, false).await;
        }
        added
    }

    async fn flush_pending(&self, _write: &MutexGuard<'_, ()>, closing: bool) {
        let (storage, batch) = {
            let core = self.core();
            if !core.owes_entries || core.unwritten.is_empty() {
                return;
            }
            // Keep the queue until the write has been acknowledged. Cancellation or a
            // storage panic is allowed to leave duplicate ids on disk, never missing entries.
            (Arc::clone(&core.storage), core.unwritten.clone())
        };
        let outcome = AssertUnwindSafe(async { storage.append(&batch).await }).catch_unwind().await;
        let error = match outcome {
            Ok(Ok(())) => {
                let mut core = self.core();
                core.unwritten.clear();
                core.owes_entries = false;
                core.materialized = true;
                core.storage_warned = false;
                return;
            }
            Ok(Err(error)) => error.to_string(),
            Err(panic) => {
                tau_agent::discard_panic(panic);
                "the session storage panicked".to_owned()
            }
        };
        if closing {
            self.notice(NoticeLevel::Error, format!("{} entries of this session could not be saved: {error}", batch.len()));
        } else if !std::mem::replace(&mut self.core().storage_warned, true) {
            self.notice(NoticeLevel::Error, format!("The session could not be saved and will be retried: {error}"));
        }
    }

    /// Store application or extension data that is never shown to the model.
    pub async fn append_custom_entry(&self, custom_type: &str, data: serde_json::Value) -> Result<SessionEntry, SessionError> {
        let write = self.shared.write_lock.lock().await;
        if self.is_closed() {
            return Err(SessionError::Closed);
        }
        let mut added = self.append_locked(&write, vec![EntryKind::Custom { custom_type: custom_type.to_owned(), data }], true).await;
        let entry = added.remove(0);
        let event = SessionEvent::EntryAppended { entry: entry.clone() };
        self.publish(event.clone());
        drop(write);
        self.tell_extensions(&event).await;
        Ok(entry)
    }

    /// Entries of an attempted write that storage has not yet confirmed.
    pub fn unsaved_entries(&self) -> usize {
        let core = self.core();
        if core.owes_entries { core.unwritten.len() } else { 0 }
    }

    pub(super) async fn write_what_is_owed(&self) {
        let write = self.shared.write_lock.lock().await;
        self.flush_pending(&write, true).await;
    }
}
