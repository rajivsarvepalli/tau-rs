//! `state.json`: what Tau remembers between runs.
//!
//! Unlike `config.toml`, this file is written by Tau: the last model picked with `/model`,
//! favorite models, the thinking level last used with each model, and small caches. Every
//! change re-reads the file under a lock first, so two running Taus do not undo each other.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use tau_ai::JsonObject;

use crate::fsutil::{FileLock, write_private_atomic};

pub const STATE_VERSION: u32 = 1;

/// A provider and one of its models.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModelRef {
    pub provider: String,
    pub model: String,
}

impl ModelRef {
    pub fn new(provider: impl Into<String>, model: impl Into<String>) -> Self {
        Self { provider: provider.into(), model: model.into() }
    }

    /// `provider/model`, the key used for per-model settings.
    pub fn key(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct State {
    pub version: u32,
    /// The model last chosen interactively. Used when `config.toml` names no default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_model: Option<ModelRef>,
    /// Favorite models, cycled with a key in the terminal frontend.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub favorites: Vec<ModelRef>,
    /// The thinking level last used with each model, by `provider/model`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub thinking_levels: BTreeMap<String, String>,
    /// The theme last chosen in the terminal interface. Used when `config.toml` names none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tui_theme: Option<String>,
    /// Fields written by a newer Tau. They are kept when the file is rewritten.
    #[serde(flatten)]
    pub other: JsonObject,
}

#[derive(Debug, thiserror::Error)]
pub enum StateError {
    #[error("could not read or write {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{path} is not valid Tau state: {message}")]
    Invalid { path: String, message: String },
}

fn io_error(path: &Path, source: std::io::Error) -> StateError {
    StateError::Io { path: path.display().to_string(), source }
}

impl State {
    /// Read the state file. A missing file is empty state.
    pub fn load(path: &Path) -> Result<Self, StateError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(io_error(path, error)),
        };
        let state: State = serde_json::from_str(&text).map_err(|error| StateError::Invalid { path: path.display().to_string(), message: error.to_string() })?;
        if state.version > STATE_VERSION {
            return Err(StateError::Invalid { path: path.display().to_string(), message: format!("version {} was written by a newer Tau", state.version) });
        }
        Ok(state)
    }

    /// Change the state file: read it under a lock, apply `change`, write it back atomically.
    pub fn update(path: &Path, change: impl FnOnce(&mut State)) -> Result<State, StateError> {
        let _lock = FileLock::acquire(path).map_err(|error| io_error(path, error))?;
        let mut state = Self::load(path)?;
        change(&mut state);
        state.version = STATE_VERSION;
        let mut text =
            serde_json::to_string_pretty(&state).map_err(|error| StateError::Invalid { path: path.display().to_string(), message: error.to_string() })?;
        text.push('\n');
        write_private_atomic(path, text.as_bytes()).map_err(|error| io_error(path, error))?;
        Ok(state)
    }

    pub fn is_favorite(&self, model: &ModelRef) -> bool {
        self.favorites.contains(model)
    }

    /// Add or remove a favorite. Returns whether it is a favorite afterwards.
    pub fn toggle_favorite(&mut self, model: ModelRef) -> bool {
        match self.favorites.iter().position(|favorite| *favorite == model) {
            Some(index) => {
                self.favorites.remove(index);
                false
            }
            None => {
                self.favorites.push(model);
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updates_are_read_modify_write_and_keep_unknown_fields() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.json");
        assert_eq!(State::load(&path).unwrap(), State::default());
        std::fs::write(&path, r#"{"version": 1, "fromTheFuture": {"k": 1}, "favorites": [{"provider": "a", "model": "m"}]}"#).unwrap();

        let state = State::update(&path, |state| {
            state.last_model = Some(ModelRef::new("anthropic", "claude-sonnet-5"));
            state.thinking_levels.insert("anthropic/claude-sonnet-5".into(), "high".into());
            assert!(!state.toggle_favorite(ModelRef::new("a", "m")));
            assert!(state.toggle_favorite(ModelRef::new("b", "n")));
        })
        .unwrap();
        assert_eq!(state.favorites, [ModelRef::new("b", "n")]);
        let reloaded = State::load(&path).unwrap();
        assert_eq!(reloaded, state);
        assert_eq!(reloaded.other["fromTheFuture"]["k"], 1);
        assert_eq!(reloaded.last_model.unwrap().key(), "anthropic/claude-sonnet-5");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"lastModel\"") && text.contains("\"thinkingLevels\"") && text.ends_with("}\n"));
    }

    #[test]
    fn state_from_a_newer_version_or_damaged_files_is_refused_not_overwritten() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.json");
        std::fs::write(&path, r#"{"version": 99}"#).unwrap();
        assert!(matches!(State::update(&path, |_| {}), Err(StateError::Invalid { .. })));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), r#"{"version": 99}"#);
        std::fs::write(&path, "not json").unwrap();
        assert!(matches!(State::load(&path), Err(StateError::Invalid { .. })));
    }
}
