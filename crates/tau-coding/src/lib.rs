//! # tau-coding
//!
//! Tau's coding-agent environment. It wraps the portable agent core with everything that makes
//! it a coding agent someone can run: the file and shell tools, providers and models, project
//! instructions, skills, prompt templates, and sessions on disk.
//!
//! ```text
//! CodingSession = coding-agent environment
//! ```
//!
//! No rendering lives here. Frontends (print mode, the TUI, RPC clients, your own) consume the
//! session's events.

pub mod catalog;
pub mod catalog_refresh;
pub mod commands;
pub mod compaction;
pub mod config;
pub mod context_files;
pub mod context_window;
pub mod credentials;
pub mod diagnostics;
pub mod events;
pub mod export;
pub mod extensions;
pub mod fsutil;
pub mod harness;
pub mod local;
pub mod login;
pub mod managed_providers;
pub mod oauth;
pub mod paths;
pub mod prompt_templates;
pub mod provider_probe;
pub mod provider_runtime;
#[cfg(test)]
mod python_reference;
pub mod render;
pub mod resources;
pub mod rpc;
pub mod session;
pub mod session_manager;
pub mod session_search;
pub mod skills;
pub mod state;
pub mod stats;
mod suggest;
/// The name a mistyped word most resembles, from a list of the names it could have been. Tau's
/// own commands and model ids answer a typo this way; a command line of your own gets the same
/// answer for the same cost.
pub use suggest::closest;
pub mod system_prompt;
#[cfg(feature = "testing")]
pub mod testing;
pub mod thinking;
pub mod tools;
pub mod trust;
pub mod usage;

pub use events::SessionEvent;
pub use extensions::{Extension, ExtensionApi, ExtensionContext};
pub use harness::{ComponentKind, Contents, Harness, HarnessDiff, Mount};
/// How many prompts a session's entries have queued with `/later` and not spent, for whoever is
/// about to delete the file and take them with it. See [`session`](crate::session) for the queue
/// itself, and [`session_manager::queued_prompts`] for reading it off disk.
pub use session::later::pending_prompts;
pub use session::{CodingSession, PromptOptions, PromptOutcome, SessionError, SessionOptions, SessionTarget};
