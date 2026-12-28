//! Interactive onboarding for an independently run llama.cpp server.
//!
//! This is a terminal frontend flow, not another router operation. It uses the same
//! discovery, confirmation and mutation APIs as `tau local`; it never installs or starts
//! llama-server and never writes the user's config.toml.

use std::process::ExitCode;
use std::time::Duration;

use tau_ai::CancellationToken;
use tau_coding::config::Config;
use tau_coding::local::{self, Endpoint, LocalModel, ModelStatus, Mutation, Operation, Snapshot};
use tau_coding::paths::TauPaths;

use crate::login::read_line;
use crate::output::say;

const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Run the interactive flow, with the same Ctrl+C behavior as other local commands.
pub(crate) async fn run(paths: &TauPaths, config: Config, yes: bool) -> Result<ExitCode, String> {
    let signal = CancellationToken::new();
    let setup = setup(paths, config, yes, &signal);
    tokio::pin!(setup);
    let result = tokio::select! {
        result = &mut setup => result,
        interrupted = tokio::signal::ctrl_c() => {
            if interrupted.is_err() {
                setup.await
            } else {
                signal.cancel();
                crate::output::say_aside!("Local model setup cancelled. Any server operation already accepted may continue.");
                return Ok(ExitCode::from(130));
            }
        }
    };
    result.map(|()| ExitCode::SUCCESS)
}

async fn setup(paths: &TauPaths, config: Config, yes: bool, signal: &CancellationToken) -> Result<(), String> {
    if config.model_discovery_offline() {
        return Err("Local model discovery and management are disabled in offline mode.".to_owned());
    }

    say!("Local model setup");
    say!("Tau does not install or start llama-server. Start it with a model first; the server guide is");
    say!("https://github.com/ggml-org/llama.cpp/tree/master/tools/server");
    let configured = Endpoint::from_config(&config).map_err(|error| error.to_string())?;
    let answer = read_line(format!("Server URL [{}]: ", configured.root())).await?;
    let endpoint = if answer.is_empty() { configured.clone() } else { Endpoint::parse(&answer).map_err(|error| error.to_string())? };
    let changed = endpoint != configured;
    if changed {
        say!("For future runs, add this to {}:", paths.config_file().display());
        say!("  {}", config_line(&endpoint)?);
    }

    say!("Checking {} ...", endpoint.root());
    let snapshot = local::refresh(paths, endpoint.clone(), signal).await.map_err(|error| {
        format!("{error}\nStart llama-server with a model and retry. If it requires a key, configure a key for this exact endpoint and retry.")
    })?;
    say!("{}", snapshot.describe(false));
    if snapshot.models.is_empty() {
        say!("No models are listed yet.");
    }

    let mut downloaded = None;
    if snapshot.managed {
        let answer = read_line("Download a GGUF model now? [y/N]: ".to_owned()).await?;
        if matches!(answer.to_ascii_lowercase().as_str(), "y" | "yes") {
            let target = read_line("Model (owner/repository:quantization): ".to_owned()).await?;
            let mutation = Mutation::new(endpoint.clone(), Operation::Download, &target).map_err(|error| error.to_string())?;
            if !yes {
                let confirmation = read_line(format!("Confirm: {}? Type yes to continue: ", mutation.summary())).await?;
                if confirmation != "yes" {
                    say!("Download cancelled. Nothing was sent to the server.");
                    print_next_steps(None);
                    return Ok(());
                }
            }
            let (message, current) = local::perform(paths, mutation.clone(), signal).await.map_err(|error| error.to_string())?;
            say!("{message}");
            if let Some(current) = current {
                watch_download(paths, &mutation, current, signal).await;
                downloaded = Some(mutation.target().to_owned());
            }
        } else {
            say!("Skipped download.");
        }
    } else {
        say!("This server is inference-only. Downloads and loads need a compatible llama.cpp router.");
    }

    print_next_steps(downloaded.as_deref());
    Ok(())
}

fn config_line(endpoint: &Endpoint) -> Result<String, String> {
    let root = serde_json::to_string(endpoint.root()).map_err(|error| error.to_string())?;
    Ok(format!("llama_base_url = {root}"))
}

fn progress_line(row: &LocalModel) -> String {
    let mut line = format!("{}  {}", row.id, row.status.as_str());
    if let Some(transfer) = row.transfer {
        line.push_str(&format!(" · {}", local::format_transfer(transfer)));
    }
    line
}

/// Watch an accepted download without repeating the mutation. A refresh failure is only a
/// loss of progress information; the server may still have accepted the request.
async fn watch_download(paths: &TauPaths, mutation: &Mutation, mut snapshot: Snapshot, signal: &CancellationToken) {
    let mut last = String::new();
    loop {
        let (line, pending) = match snapshot.models.iter().find(|row| row.id == mutation.target()) {
            Some(row) => {
                let pending = matches!(row.status, ModelStatus::Downloading | ModelStatus::Loading);
                (progress_line(row), pending)
            }
            None => {
                say!("{} is not listed by the server. Run `tau local refresh` to check its state.", mutation.target());
                return;
            }
        };
        if line != last {
            say!("{line}");
            last = line;
        }
        if !pending {
            return;
        }
        tokio::select! {
            () = signal.cancelled() => {
                say!("Stopped watching. The server may still be downloading; run `tau local refresh` later.");
                return;
            }
            _ = tokio::time::sleep(POLL_INTERVAL) => {}
        }
        snapshot = match local::refresh(paths, mutation.endpoint().clone(), signal).await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                say!("Could not read download progress: {error} The download may still be running; run `tau local refresh` later.");
                return;
            }
        };
    }
}

fn print_next_steps(model: Option<&str>) {
    say!("\nNext steps:");
    say!("  tau local refresh");
    if let Some(model) = model {
        say!("  When it is ready: tau --provider llama.cpp --model '{model}'");
    } else {
        say!("  tau --provider llama.cpp --model 'exact-model-id'");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_lines_quote_the_endpoint() {
        let endpoint = Endpoint::parse("http://127.0.0.1:8080/v1").unwrap();
        assert_eq!(config_line(&endpoint).unwrap(), r#"llama_base_url = "http://127.0.0.1:8080""#);
    }

    #[test]
    fn progress_lines_include_status_and_readable_transfer() {
        let row = LocalModel {
            id: "owner/model:Q4_K_M".to_owned(),
            name: None,
            context_window: None,
            images: false,
            status: ModelStatus::Downloading,
            transfer: Some([1024, 2048]),
        };
        assert_eq!(progress_line(&row), "owner/model:Q4_K_M  downloading · 50% · 1.0 KiB / 2.0 KiB");
    }
}
