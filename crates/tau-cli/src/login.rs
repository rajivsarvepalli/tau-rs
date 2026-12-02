//! `tau login`: connect a provider from the terminal.

use std::io::{IsTerminal, Write};
use std::process::ExitCode;

use tau_ai::{BoxFuture, CancellationToken};
use tau_coding::catalog::{Catalog, ProviderEntry};
use tau_coding::credentials::{Credential, CredentialStore};
use tau_coding::login::{LoginMethod, login_methods, login_with_oauth, resolve_login_name, save_api_key};
use tau_coding::managed_providers::{ManagedProvider, ManagedProviders, normalize_base_url, normalize_thinking_format};
use tau_coding::oauth::{LoginUi, OAuthError};
use tau_coding::paths::TauPaths;
use tau_coding::provider_probe::ModelFacts;
use tau_coding::provider_runtime::auth_status;
use tau_coding::{provider_probe, thinking};
use tau_tui::crossterm;
use tau_tui::crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};

use crate::output::say;

/// Read one line from standard input without holding up the async runtime.
pub(crate) async fn read_line(prompt: String) -> Result<String, String> {
    tokio::task::spawn_blocking(move || {
        eprint!("{prompt}");
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        match std::io::stdin().read_line(&mut line) {
            Ok(0) => Err("no input".to_owned()),
            Ok(_) => Ok(line.trim().to_owned()),
            Err(error) => Err(error.to_string()),
        }
    })
    .await
    .map_err(|error| error.to_string())?
}

/// Read a secret from the terminal without showing it. From a pipe it is read as a line.
fn read_secret(prompt: &str) -> Result<String, String> {
    eprint!("{prompt}");
    let _ = std::io::stderr().flush();
    if !std::io::stdin().is_terminal() {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).map_err(|error| error.to_string())?;
        return Ok(line.trim().to_owned());
    }
    crossterm::terminal::enable_raw_mode().map_err(|error| error.to_string())?;
    let mut secret = String::new();
    let outcome = loop {
        match crossterm::event::read() {
            Ok(Event::Key(key)) if key.kind != KeyEventKind::Release => match key.code {
                KeyCode::Enter => break Ok(()),
                KeyCode::Esc => break Err("cancelled".to_owned()),
                KeyCode::Char('c' | 'd') if key.modifiers.contains(KeyModifiers::CONTROL) => break Err("cancelled".to_owned()),
                KeyCode::Char(ch) => secret.push(ch),
                KeyCode::Backspace => {
                    secret.pop();
                }
                _ => {}
            },
            Ok(Event::Paste(text)) => secret.push_str(&text),
            Ok(_) => {}
            Err(error) => break Err(error.to_string()),
        }
    };
    let _ = crossterm::terminal::disable_raw_mode();
    eprintln!();
    outcome.map(|()| secret.trim().to_owned())
}

struct TerminalLogin;

impl LoginUi for TerminalLogin {
    fn show_url(&self, url: &str, instructions: &str) {
        eprintln!("{instructions}\n\n  {url}\n");
    }

    fn show_device_code(&self, user_code: &str, verification_uri: &str) {
        eprintln!("Open {verification_uri} and enter this code: {user_code}");
    }

    fn progress(&self, message: &str) {
        eprintln!("{message}");
    }

    fn prompt<'a>(&'a self, message: &'a str, allow_empty: bool) -> BoxFuture<'a, Result<String, OAuthError>> {
        Box::pin(async move {
            let line = read_line(format!("{message} ")).await.map_err(OAuthError)?;
            if line.is_empty() && !allow_empty { Err(OAuthError("no input".to_owned())) } else { Ok(line) }
        })
    }
}

async fn choose_provider(catalog: &Catalog, credentials: &CredentialStore) -> Result<Choice, String> {
    eprintln!("Providers:");
    for entry in &catalog.providers {
        let methods: Vec<&str> = login_methods(entry).iter().map(|method| if *method == LoginMethod::OAuth { "account login" } else { "API key" }).collect();
        if methods.is_empty() {
            continue;
        }
        let ready = if auth_status(entry, credentials).is_usable() { " (ready)" } else { "" };
        eprintln!("  {:<22} {}{ready}", entry.name, methods.join(" or "));
    }
    eprintln!("  {:<22} add a local OpenAI-compatible server", "add");
    let name = read_line("\nProvider (or \"add\"): ".to_owned()).await?;
    if name.eq_ignore_ascii_case("add") || name.eq_ignore_ascii_case("new") {
        return Ok(Choice::Add);
    }
    catalog.provider(&name).cloned().map(|entry| Choice::Existing(Box::new(entry))).ok_or_else(|| format!("unknown provider: {name}"))
}

enum Choice {
    Existing(Box<ProviderEntry>),
    Add,
}

/// The arguments that define a new server added during setup: a base URL, its models, and how
/// it takes a thinking level. Any part left out of a non-interactive call is asked for.
pub struct NewProvider {
    pub name: Option<String>,
    pub url: Option<String>,
    pub models: Vec<String>,
    pub thinking: Option<String>,
    pub thinking_format: Option<String>,
}

/// Ask a server what it serves, once. When it refuses for want of a key, the key is asked for and
/// the question repeated, and the same key is saved at the end of the flow.
async fn ask_server(name: &str, base_url: &str, signal: &CancellationToken) -> (Vec<ModelFacts>, Option<String>) {
    match provider_probe::probe(base_url, None, &[], signal).await {
        Ok(models) => (models, None),
        Err(error) if error.needs_key() => {
            let key = match read_secret(&format!("API key for {name} (not shown): ")) {
                Ok(key) => key,
                Err(_) => return (Vec::new(), None),
            };
            let models = provider_probe::probe(base_url, Some(&key), &[], signal).await.unwrap_or_default();
            (models, if key.is_empty() { None } else { Some(key) })
        }
        Err(error) => {
            say!("{base_url} did not list its models ({error}), so Tau will ask you instead.");
            (Vec::new(), None)
        }
    }
}

/// Collect the facts for a new local OpenAI-compatible server and save it. The server is asked
/// about its own models before the user is: what it answers is recorded, and only what it leaves
/// out is asked for. A key is optional: a server on this machine may need none.
async fn add_local_provider(paths: &TauPaths, catalog: &Catalog, args: NewProvider) -> Result<ExitCode, String> {
    let NewProvider { name, url, models, thinking, thinking_format } = args;
    let credentials = CredentialStore::new(paths.credentials_file());
    let name = match name {
        Some(name) => resolve_login_name(&name).0,
        None => read_line("Provider name: ".to_owned()).await?,
    };
    if name.trim().is_empty() {
        return Err("a provider needs a name.".to_owned());
    }
    // Re-adding a provider Tau saved replaces it. A name that comes from elsewhere belongs to a
    // table Tau does not write, so it is refused with a way to find the settings to add there.
    let resaved = ManagedProviders::load(paths).into_iter().any(|saved| saved.name == name);
    if !resaved && let Some(existing) = catalog.provider(&name) {
        return Err(if existing.builtin {
            format!("a provider named {name} already exists. `tau providers` lists them.")
        } else {
            format!(
                "a provider named {name} is set in your config.toml, which Tau does not rewrite. Name this server differently, or add what it offers to that table: `tau models {name} --probe` prints the lines."
            )
        });
    }
    let raw_url = match url {
        Some(url) => url,
        None => read_line("Server URL (for example http://localhost:11434/v1): ".to_owned()).await?,
    };
    let base_url = normalize_base_url(&raw_url).map_err(|error| error.to_string())?;
    let signal = CancellationToken::new();
    let (listed, asked_key) = ask_server(&name, &base_url, &signal).await;
    if !listed.is_empty() {
        say!("{} lists {} {}:", base_url, listed.len(), if listed.len() == 1 { "model" } else { "models" });
        for model in &listed {
            say!("  {model}");
        }
    }
    let models = if !models.is_empty() {
        models
    } else if listed.is_empty() {
        let line = read_line("Model IDs, separated by spaces: ".to_owned()).await?;
        line.split_whitespace().map(str::to_owned).collect()
    } else {
        // From a pipe nothing can be answered, so every model the server lists is taken.
        let line = if std::io::stdin().is_terminal() {
            read_line("Model IDs, separated by spaces (blank for every model it lists): ".to_owned()).await?
        } else {
            String::new()
        };
        if line.trim().is_empty() { listed.iter().map(|model| model.id.clone()).collect() } else { line.split_whitespace().map(str::to_owned).collect() }
    };
    if models.is_empty() {
        return Err("list at least one model the server serves.".to_owned());
    }
    // What the server said about the models being added, and only those.
    let chosen: Vec<ModelFacts> = listed.into_iter().filter(|model| models.iter().any(|listed| listed == &model.id)).collect();
    let discovered = chosen.iter().any(ModelFacts::reasons);
    let thinking_levels = match thinking {
        Some(line) => levels_of(&line)?,
        // A server that lists its own levels has answered the question already.
        None if discovered => ModelFacts::union(&chosen).iter().map(|level| level.as_str().to_owned()).collect(),
        None => levels_of(
            &read_line("Thinking levels the server accepts, separated by spaces (off minimal low medium high xhigh max; blank for none): ".to_owned()).await?,
        )?,
    };
    let thinking_format = if thinking_levels.is_empty() {
        None
    } else {
        let line = match thinking_format {
            Some(format) => format,
            // The words a server lists are the ones the OpenAI field takes.
            None if discovered => String::new(),
            None => {
                read_line(
                    "How the server takes the level - openai, qwen, qwen-chat-template, deepseek, openrouter, zai, together (blank for openai): ".to_owned(),
                )
                .await?
            }
        };
        match normalize_thinking_format(&line) {
            Some(format) => Some(format),
            None if line.trim().is_empty() => None,
            None => return Err(format!("unknown thinking format: {line}. Try one of: {}.", tau_coding::managed_providers::THINKING_FORMATS.join(", "))),
        }
    };
    let key = match asked_key {
        Some(key) => key,
        None => read_secret(&format!("API key for {name} (blank if none, not shown): "))?,
    };
    let mut provider = ManagedProvider {
        name: name.clone(),
        base_url: base_url.clone(),
        models: models.clone(),
        default_model: Some(models[0].clone()),
        thinking_levels,
        thinking_format,
        ..ManagedProvider::default()
    };
    provider.record_facts(&chosen);
    ManagedProviders::upsert(paths, provider).map_err(|error| error.to_string())?;
    let has_key = !key.is_empty();
    if has_key {
        credentials.set(&name, Credential::ApiKey { key }).map_err(|error| error.to_string())?;
    }
    let model = &models[0];
    say!("Added {name} at {base_url}.");
    if discovered {
        let names: Vec<&str> = ModelFacts::union(&chosen).iter().map(|level| level.as_str()).collect();
        say!("Thinking is set from what the server says: {}", names.join(", "));
        say!("`/thinking low` picks a level; Shift+Tab steps through them.");
    }
    if !has_key {
        say!("No key saved. `tau login {name} --api-key` adds one later if the server needs it.");
    }
    say!("Use it with: tau --provider {name} --model {model}");
    Ok(ExitCode::SUCCESS)
}

/// The levels named on one command line or answer, by Tau's name and in Tau's order.
fn levels_of(line: &str) -> Result<Vec<String>, String> {
    Ok(thinking::parse_levels(&line.split_whitespace().collect::<Vec<_>>())
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|level| level.as_str().to_owned())
        .collect())
}

pub async fn run(paths: &TauPaths, catalog: &Catalog, provider: Option<String>, api_key: bool, new: Option<NewProvider>) -> Result<ExitCode, String> {
    let credentials = CredentialStore::new(paths.credentials_file());
    if let Some(new) = new {
        return add_local_provider(paths, catalog, new).await;
    }
    let (entry, wanted) = match provider {
        Some(name) => {
            // `claude`, `codex` and `copilot` name a provider and ask for its account login.
            let (name, wanted) = resolve_login_name(&name);
            let entry = catalog
                .provider(&name)
                .cloned()
                .ok_or_else(|| format!("unknown provider: {name}. `tau providers` lists them. Add a new one with `tau login NAME --url URL`"))?;
            (entry, wanted)
        }
        None => match choose_provider(catalog, &credentials).await? {
            Choice::Add => {
                return add_local_provider(paths, catalog, NewProvider { name: None, url: None, models: Vec::new(), thinking: None, thinking_format: None })
                    .await;
            }
            Choice::Existing(entry) => (*entry, None),
        },
    };
    let methods = login_methods(&entry);
    let wanted = if api_key { Some(LoginMethod::ApiKey) } else { wanted };
    let method = match wanted {
        Some(wanted) => methods.iter().find(|method| **method == wanted),
        None => methods.first(),
    };
    match method {
        Some(LoginMethod::OAuth) => {
            let signal = CancellationToken::new();
            let interrupt = signal.clone();
            tokio::spawn(async move {
                if tokio::signal::ctrl_c().await.is_ok() {
                    interrupt.cancel();
                }
            });
            login_with_oauth(&credentials, &entry, &TerminalLogin, &signal).await?;
            say!("Logged in to {}.", entry.display_name);
        }
        Some(LoginMethod::ApiKey) => {
            if let Some(url) = &entry.docs_url {
                eprintln!("Get a key at {url}");
            }
            let key = read_secret(&format!("API key for {} (not shown): ", entry.display_name))?;
            save_api_key(&credentials, &entry, &key)?;
            say!("Saved the API key for {} in {}.", entry.display_name, credentials.path().display());
        }
        None => {
            let hint = match (&entry.api_key_env, entry.auth_methods.iter().any(|method| method == "aws")) {
                (_, true) => "It uses your AWS credentials: set AWS_PROFILE or the AWS access key variables.".to_owned(),
                (Some(name), false) => format!("Set the environment variable {name}."),
                (None, false) => "It needs no credentials.".to_owned(),
            };
            return Err(format!("{} has nothing to log in to. {hint}", entry.display_name));
        }
    }
    Ok(ExitCode::SUCCESS)
}
