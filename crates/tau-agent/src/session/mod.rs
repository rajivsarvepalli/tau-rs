//! Portable session primitives: append-only entries, the tree they form, replay, and storage.
//!
//! Where session files live, how sessions are listed, and when entries are written is the
//! application's business; this module only defines what a session is.

pub mod entry;
mod legacy;
pub mod state;
pub mod storage;
pub mod tree;

pub use entry::{EntryKind, SESSION_FORMAT_VERSION, SessionEntry, SessionHeader, new_entry_id};
pub use state::{EntryLabel, Leaf, SessionState};
pub use storage::{
    InMemorySessionStorage, JsonlSessionStorage, SessionError, SessionRead, SessionStorage, SkippedLine, check_storage, entry_to_line, parse_session,
};
pub use tree::{SessionTreeError, detach_missing_parents, index_by_id, path_to_entry};
