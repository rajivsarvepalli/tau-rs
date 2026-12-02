//! The same local commands are parsed and run by the terminal, RPC and command line.

use std::fmt::Write;

use tau_ai::CancellationToken;

use super::{Endpoint, LocalError, Mutation, Operation, Snapshot, perform, refresh, search_gguf};
use crate::config::Config;
use crate::paths::TauPaths;

pub const USAGE: &str = "Local models: status, refresh, search QUERY, use MODEL, load MODEL, unload MODEL, download OWNER/REPO[:QUANT], cancel-download MODEL";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalCommand {
    Status,
    Refresh,
    Search(String),
    Use(String),
    Mutate(Operation, String),
}

impl LocalCommand {
    /// The argument is the entire model ID or search text. No shell expansion is performed.
    pub fn parse(line: &str) -> Result<Self, LocalError> {
        let (verb, argument) = line.trim().split_once(char::is_whitespace).unwrap_or((line.trim(), ""));
        let argument = argument.trim();
        let require = || {
            if super::clean_text(argument, 512) { Ok(argument.to_owned()) } else { Err(LocalError::new(USAGE)) }
        };
        Ok(match verb {
            "" | "status" if argument.is_empty() => Self::Status,
            "refresh" if argument.is_empty() => Self::Refresh,
            "search" => Self::Search(require()?),
            "use" => Self::Use(require()?),
            "load" => Self::Mutate(Operation::Load, require()?),
            "unload" => Self::Mutate(Operation::Unload, require()?),
            "download" => Self::Mutate(Operation::Download, require()?),
            "cancel-download" => Self::Mutate(Operation::CancelDownload, require()?),
            _ => return Err(LocalError::new(USAGE)),
        })
    }

    pub fn needs_network(&self) -> bool {
        matches!(self, Self::Refresh | Self::Search(_) | Self::Mutate(_, _))
    }

    /// Prepare a mutation whose action, target and endpoint can be shown at confirmation.
    pub fn mutation(&self, config: &Config) -> Result<Option<Mutation>, LocalError> {
        match self {
            Self::Mutate(operation, target) => Mutation::new(Endpoint::from_config(config)?, *operation, target).map(Some),
            _ => Ok(None),
        }
    }
}

#[derive(Debug)]
pub struct LocalResult {
    pub text: String,
    pub snapshot: Option<Snapshot>,
}

/// Read status, refresh, or search. This entry point cannot change a router.
pub async fn inspect(paths: &TauPaths, config: &Config, command: LocalCommand, signal: &CancellationToken) -> Result<LocalResult, LocalError> {
    if command.needs_network() && config.model_discovery_offline() {
        return Err(LocalError::new("Local model discovery and management are disabled in offline mode."));
    }
    let result = match command {
        LocalCommand::Status => {
            let endpoint = Endpoint::from_config(config)?;
            let text = Snapshot::cached(paths, &endpoint).map_or_else(
                || format!("No cached model list for {}. Run a local refresh to discover it.", endpoint.root()),
                |snapshot| snapshot.describe(true),
            );
            LocalResult { text, snapshot: None }
        }
        LocalCommand::Refresh => {
            let snapshot = refresh(paths, Endpoint::from_config(config)?, signal).await?;
            LocalResult { text: snapshot.describe(false), snapshot: Some(snapshot) }
        }
        LocalCommand::Search(query) => {
            let mut text = String::new();
            for repo in search_gguf(&query, signal).await? {
                let gated = if repo.gated { " (gated)" } else { "" };
                let _ = writeln!(text, "{}{gated}", repo.id);
                for variant in repo.variants {
                    let size = variant.bytes.map_or_else(|| "size not reported".to_owned(), |bytes| format!("{:.2} GiB", bytes as f64 / 1_073_741_824.0));
                    let _ = writeln!(text, "  {}:{} · {size}", repo.id, variant.quantization);
                }
            }
            if text.is_empty() {
                text = "No public GGUF repositories found.".to_owned();
            }
            LocalResult { text: text.trim_end().to_owned(), snapshot: None }
        }
        LocalCommand::Use(_) => return Err(LocalError::new("Choose a model in an open Tau session, or start with `--provider llama.cpp --model MODEL`.")),
        LocalCommand::Mutate(..) => return Err(LocalError::new("Confirm the exact local model operation before sending it.")),
    };
    Ok(result)
}

/// Apply the confirmed request only if it still matches configuration and the network is allowed.
pub async fn apply(paths: &TauPaths, config: &Config, confirmed: Mutation, signal: &CancellationToken) -> Result<LocalResult, LocalError> {
    if config.model_discovery_offline() {
        return Err(LocalError::new("Local model management is disabled in offline mode."));
    }
    if &Endpoint::from_config(config)? != confirmed.endpoint() {
        return Err(LocalError::new("The llama.cpp endpoint changed. Confirm the operation again."));
    }
    let (text, snapshot) = perform(paths, confirmed, signal).await?;
    Ok(LocalResult { text, snapshot })
}
