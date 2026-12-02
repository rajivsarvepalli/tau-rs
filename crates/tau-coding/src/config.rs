//! `config.toml`: the user's settings.
//!
//! This file belongs to the user. Tau reads it and never rewrites it, so comments and layout
//! survive. Everything Tau itself needs to remember lives in `state.json` instead.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

use crate::catalog::ProviderTable;
use crate::resources::{ResourceDiagnostic, Severity};
use crate::thinking::ThinkingLevel;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ConfigError(pub String);

/// What to do with a project's own instructions, skills and prompts when Tau has not been
/// told whether to trust the project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrustDefault {
    /// Ask in interactive use; decline otherwise.
    #[default]
    Ask,
    Always,
    Never,
}

/// How the interface tells you that a long run has finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TurnNotification {
    #[default]
    Off,
    /// Ring the terminal bell.
    Bell,
    /// Ask the terminal to show a desktop notification.
    Desktop,
}

/// Where the sidebar opens. An initially hidden sidebar opens on the right unless
/// a side was configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SidebarPosition {
    Left,
    Right,
    Off,
}

/// Settings of the built-in terminal frontend. Other frontends may ignore them.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct TuiConfig {
    pub theme: Option<String>,
    /// Start with the sidebar open.
    pub sidebar: Option<bool>,
    pub sidebar_position: Option<SidebarPosition>,
    pub turn_notification: Option<TurnNotification>,
    /// Start with the model's thinking shown.
    pub show_thinking: Option<bool>,
    /// Action name to key, for example `toggle_thinking = "f2"`.
    pub keybindings: BTreeMap<String, String>,
}

/// The parsed `config.toml`.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    pub default_thinking: Option<String>,
    pub default_project_trust: TrustDefault,
    /// Shell text run before every command of the `bash` tool and of `!` commands.
    pub shell_command_prefix: Option<String>,
    /// Summarize older context automatically when the model's window fills up.
    pub auto_compact: Option<bool>,
    /// Compact above this many tokens instead of a threshold derived from the model.
    pub auto_compact_threshold: Option<u64>,
    /// Name new sessions from their first message.
    pub session_naming: Option<bool>,
    /// Never use the network for anything but model requests.
    pub offline: Option<bool>,
    pub llama_base_url: Option<String>,
    pub tui: TuiConfig,
    /// Additional providers, and overrides of built-in ones.
    pub providers: Vec<ProviderTable>,
}

/// Every top-level setting of `config.toml`.
pub const SETTINGS: [&str; 12] = [
    "default_provider",
    "default_model",
    "default_thinking",
    "default_project_trust",
    "shell_command_prefix",
    "auto_compact",
    "auto_compact_threshold",
    "session_naming",
    "offline",
    "llama_base_url",
    "tui",
    "providers",
];
/// Every setting under `[tui]`.
pub const TUI_SETTINGS: [&str; 6] = ["theme", "sidebar", "sidebar_position", "turn_notification", "show_thinking", "keybindings"];

impl Config {
    /// Parse the text of a config file. Unknown settings are reported, not fatal, so a file
    /// written for a newer Tau still loads; wrong values and unknown provider keys are errors.
    pub fn parse(text: &str, origin: &str) -> Result<(Self, Vec<ResourceDiagnostic>), ConfigError> {
        let table: toml::Table = toml::from_str(text).map_err(|error| ConfigError(format!("{origin}: {error}")))?;
        let mut diagnostics = Vec::new();
        let mut unknown = |key: &str, scope: &str| {
            diagnostics.push(ResourceDiagnostic::new("config", Severity::Warning, format!("unknown setting {scope}{key} in {origin} (ignored)")));
        };
        for key in table.keys().filter(|key| !SETTINGS.contains(&key.as_str())) {
            unknown(key, "");
        }
        if let Some(toml::Value::Table(tui)) = table.get("tui") {
            for key in tui.keys().filter(|key| !TUI_SETTINGS.contains(&key.as_str())) {
                unknown(key, "tui.");
            }
        }
        let config: Config = table.try_into().map_err(|error| ConfigError(format!("{origin}: {error}")))?;
        if let Some(level) = &config.default_thinking {
            level.parse::<ThinkingLevel>().map_err(|error| ConfigError(format!("{origin}: default_thinking: {error}")))?;
        }
        Ok((config, diagnostics))
    }

    /// Load a config file. A missing file is the default configuration.
    pub fn load(path: &Path) -> Result<(Self, Vec<ResourceDiagnostic>), ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text, &path.display().to_string()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok((Self::default(), Vec::new())),
            Err(error) => Err(ConfigError(format!("could not read {}: {error}", path.display()))),
        }
    }

    /// Skip optional model discovery and public catalog refresh.
    pub fn model_discovery_offline(&self) -> bool {
        self.offline == Some(true)
            || std::env::var("TAU_OFFLINE").is_ok_and(|value| !matches!(value.trim().to_ascii_lowercase().as_str(), "" | "0" | "false" | "no"))
    }

    pub fn default_thinking_level(&self) -> Option<ThinkingLevel> {
        self.default_thinking.as_deref().and_then(|level| level.parse().ok())
    }

    pub fn shell_prefix(&self) -> Option<String> {
        self.shell_command_prefix.as_deref().map(str::trim).filter(|prefix| !prefix.is_empty()).map(str::to_owned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_config_file_carries_settings_tui_options_and_provider_tables() {
        let text = r#"
default_provider = "local"
default_model = "qwen-coder"
default_thinking = "low"
default_project_trust = "never"
shell_command_prefix = "  source ~/.tau/aliases.bash  "
auto_compact = false
from_the_future = 1

[tui]
theme = "tau-light"
sidebar = true
sidebar_position = "left"
turn_notification = "bell"
shiny = true
[tui.keybindings]
cancel = "ctrl+g"

[[providers]]
name = "local"
kind = "openai-compatible"
base_url = "http://localhost:11434/v1"
models = ["qwen-coder"]
"#;
        let (config, diagnostics) = Config::parse(text, "config.toml").unwrap();
        assert_eq!(config.default_provider.as_deref(), Some("local"));
        assert_eq!(config.default_thinking_level(), Some(ThinkingLevel::Low));
        assert_eq!(config.default_project_trust, TrustDefault::Never);
        assert_eq!(config.shell_prefix().as_deref(), Some("source ~/.tau/aliases.bash"));
        assert_eq!(config.auto_compact, Some(false));
        assert_eq!(config.tui.sidebar_position, Some(SidebarPosition::Left));
        assert_eq!(config.tui.keybindings["cancel"], "ctrl+g");
        assert_eq!((config.tui.sidebar, config.tui.turn_notification), (Some(true), Some(TurnNotification::Bell)));
        assert_eq!(config.providers[0].models.as_deref(), Some(&["qwen-coder".to_owned()][..]));
        let messages: Vec<String> = diagnostics.iter().map(|diagnostic| diagnostic.message.clone()).collect();
        assert_eq!(messages, ["unknown setting from_the_future in config.toml (ignored)", "unknown setting tui.shiny in config.toml (ignored)"]);
    }

    /// The names of a struct's fields. Naming every field without `..` makes the compiler
    /// refuse this test when a field is added and the list is not.
    macro_rules! fields {
        ($ty:ident { $($field:ident),+ $(,)? }) => {{
            let $ty { $($field: _),+ } = $ty::default();
            [$(stringify!($field)),+]
        }};
    }

    #[test]
    fn the_setting_lists_name_every_field() {
        let settings = fields!(Config {
            default_provider,
            default_model,
            default_thinking,
            default_project_trust,
            shell_command_prefix,
            auto_compact,
            auto_compact_threshold,
            session_naming,
            offline,
            llama_base_url,
            tui,
            providers,
        });
        assert_eq!(settings, SETTINGS);
        assert_eq!(fields!(TuiConfig { theme, sidebar, sidebar_position, turn_notification, show_thinking, keybindings }), TUI_SETTINGS);
    }

    #[test]
    fn wrong_values_are_errors_and_a_missing_file_is_the_default() {
        let error = Config::parse("default_project_trust = \"maybe\"", "c").unwrap_err();
        assert!(error.0.contains("maybe") || error.0.contains("default_project_trust"), "{}", error.0);
        let error = Config::parse("default_thinking = \"ultra\"", "c").unwrap_err();
        assert!(error.0.contains("Unknown thinking mode: ultra"), "{}", error.0);
        let error = Config::parse("[tui]\nturn_notification = \"loud\"", "c").unwrap_err();
        assert!(error.0.contains("loud") || error.0.contains("turn_notification"), "{}", error.0);
        let error = Config::parse("[[providers]]\nname = \"x\"\nbase_ur = \"typo\"", "c").unwrap_err();
        assert!(error.0.contains("base_ur"), "{}", error.0);
        let (config, diagnostics) = Config::load(Path::new("/nonexistent/tau/config.toml")).unwrap();
        assert_eq!(config, Config::default());
        assert!(diagnostics.is_empty());
    }
}
