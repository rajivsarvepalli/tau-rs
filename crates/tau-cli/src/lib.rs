//! # tau-cli
//!
//! The `tau` command. It parses the command line, opens a coding session, and hands it to one
//! of the frontends: the interactive interface, print mode, or RPC mode.
//!
//! The library exists so that a binary with extra extensions is one function call:
//!
//! ```no_run
//! fn main() -> std::process::ExitCode {
//!     // let extensions = vec![my_extension::extension()];
//!     let extensions = tau_cli::builtin_extensions();
//!     tau_cli::main_with(extensions)
//! }
//! ```
//!
//! `tau install` writes exactly such a `main` and builds it.

mod args;
mod harness_command;
mod install;
mod local_setup;
mod login;
mod output;
mod print;
mod subcommands;

use std::io::{IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use tau_ai::providers::fake::FakeProvider;
use tau_coding::Extension;
use tau_coding::config::Config;
use tau_coding::paths::TauPaths;
use tau_coding::render::OutputMode;
use tau_coding::session::{CodingSession, SessionOptions, SessionTarget};
use tau_coding::thinking::ThinkingLevel;

pub use args::{Cli, Command, Mode, RunArgs};

/// Set to the path of a JSON script to replace the model with scripted answers. For tests
/// and demos that must not use the network.
const FAKE_PROVIDER_ENV: &str = "TAU_FAKE_PROVIDER";
const FAKE_PROVIDER_TABLE: &str = "[[providers]]\nname = \"fake\"\ndisplay_name = \"Scripted answers\"\nkind = \"openai-compatible\"\n\
                                   base_url = \"http://127.0.0.1:1\"\nmodels = [\"fake-model\"]\ndefault_model = \"fake-model\"\n";

/// The extensions every `tau` has.
pub fn builtin_extensions() -> Vec<Arc<dyn Extension>> {
    Vec::new()
}

/// The command line as it was typed, with the one spelling clap cannot express put right:
/// `-na`, which the Python version has for `--no-approve`.
fn arguments() -> Vec<std::ffi::OsString> {
    let mut after_options = false;
    std::env::args_os()
        .enumerate()
        // The mark of a build that was handed over to is not part of what was typed.
        .filter(|(index, argument)| !(*index == 1 && argument == install::HANDED_OVER))
        .map(|(_, argument)| {
            after_options |= argument == "--";
            if !after_options && argument == "-na" { "--no-approve".into() } else { argument }
        })
        .collect()
}

/// Run the `tau` command with these extensions. Call it from `main`.
pub fn main_with(extensions: Vec<Arc<dyn Extension>>) -> ExitCode {
    let cli = Cli::parse_from(arguments());
    // What changes the installed build is done by this program, never by the build it is
    // about to replace: that one may be out of date, and on some systems a program cannot
    // replace its own file.
    let changes_the_build = matches!(cli.command, Some(Command::Install { .. } | Command::Uninstall { .. }));
    if !changes_the_build && let Some(code) = install::hand_over_to_installed_build(&extensions) {
        return code;
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("tau: could not start: {error}");
            return ExitCode::FAILURE;
        }
    };
    let code = runtime.block_on(async {
        match run(cli, extensions).await {
            Ok(code) => code,
            Err(message) => {
                // Without a panic when there is nowhere to say it: a terminal that was closed.
                let _ = writeln!(std::io::stderr(), "tau: {message}");
                ExitCode::FAILURE
            }
        }
    });
    // A read of standard input that is still blocked must not keep the process alive.
    runtime.shutdown_background();
    code
}

async fn run(cli: Cli, extensions: Vec<Arc<dyn Extension>>) -> Result<ExitCode, String> {
    let paths = TauPaths::from_env().map_err(|error| error.to_string())?;
    match cli.command {
        Some(command) => subcommands::run(command, &paths, &extensions).await,
        None => match &cli.run.export {
            Some(session) => {
                let destination = match cli.run.prompt.as_slice() {
                    [] => None,
                    [destination] => Some(destination.into()),
                    _ => return Err("--export takes one path to write to".to_owned()),
                };
                subcommands::export(&paths, session, None, destination, false).await
            }
            None => run_session(cli.run, paths, extensions).await,
        },
    }
}

/// Whether what was given for a session names a file. A bare name is always a session id,
/// also when a file of that name happens to be in the current directory.
pub(crate) fn names_a_file(value: &str) -> bool {
    value.contains('/') || value.contains(std::path::MAIN_SEPARATOR) || value.starts_with('~') || value.ends_with(".jsonl")
}

/// The value of an option that takes text or the path of a file holding the text.
///
/// Reading a file is opportunistic, so a typo is not an error: the value becomes prompt text. That
/// is the option's meaning, and it is also almost always a mistake, so the swap is said out loud
/// rather than left as a session running on a one-line prompt that reads like a path.
fn text_or_file(value: &str, flag: &str) -> Result<String, String> {
    let path = Path::new(value);
    if value.len() < 4096 && !value.contains('\n') {
        if path.is_file() {
            return std::fs::read_to_string(path).map_err(|error| format!("could not read {value}: {error}"));
        }
        if reads_as_a_path(value) {
            eprintln!("tau: {flag} {value} is not a file, so it is used as the prompt text itself.");
        }
    }
    Ok(value.to_owned())
}

/// Whether a value reads as a file someone meant rather than text they typed: a path that starts
/// where paths start, or a bare name with an extension prompts are kept in. Plain text that happens
/// to mention a path ("read docs/guides/tui.md first") is not this, and neither is anything with two
/// words in it: a warning nobody asked for is noise that trains people to ignore warnings.
fn reads_as_a_path(value: &str) -> bool {
    const EXTENSIONS: [&str; 6] = [".md", ".markdown", ".txt", ".text", ".prompt", ".toml"];
    let lowered = value.to_ascii_lowercase();
    if value.split_whitespace().count() > 1 {
        return false;
    }
    let rooted = value.starts_with('/') || value.starts_with("./") || value.starts_with("../") || value.starts_with("~/");
    let drive = value.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) && value.get(1..3).is_some_and(|rest| rest.starts_with(':'));
    rooted || drive || EXTENSIONS.iter().any(|extension| lowered.ends_with(extension))
}

fn session_target(args: &RunArgs) -> Result<SessionTarget, String> {
    match (&args.resume, args.continue_session, args.no_session) {
        (Some(_), true, _) => Err("--resume and --continue cannot be used together".to_owned()),
        (Some(_), _, true) | (None, true, true) => Err("--no-session cannot be combined with --resume or --continue".to_owned()),
        (Some(session), false, false) => {
            Ok(if names_a_file(session) { SessionTarget::File(tau_coding::paths::expand_user(session)) } else { SessionTarget::Resume(session.clone()) })
        }
        (None, true, false) => Ok(SessionTarget::Continue),
        (None, false, true) => Ok(SessionTarget::Ephemeral),
        (None, false, false) => Ok(SessionTarget::New),
    }
}

/// Turn the command line into what a session is opened with.
pub(crate) fn session_options(args: &RunArgs, paths: TauPaths, extensions: Vec<Arc<dyn Extension>>) -> Result<SessionOptions, String> {
    let cwd = match &args.cwd {
        Some(cwd) => cwd.clone(),
        None => std::env::current_dir().map_err(|error| format!("could not find the current directory: {error}"))?,
    };
    let mut options = SessionOptions::load(paths, cwd).map_err(|error| error.to_string())?;
    options.target = session_target(args)?;
    options.session_id.clone_from(&args.session_id);
    options.provider.clone_from(&args.provider);
    options.model.clone_from(&args.model);
    if let Some(level) = &args.thinking {
        options.thinking = Some(level.parse::<ThinkingLevel>().map_err(|error| error.to_string())?);
    }
    options.system_prompt = args.system_prompt.as_deref().map(|value| text_or_file(value, "--system-prompt")).transpose()?;
    let appended: Vec<String> = args.append_system_prompt.iter().map(|value| text_or_file(value, "--append-system-prompt")).collect::<Result<_, _>>()?;
    options.append_system_prompt = Some(appended.join("\n\n")).filter(|text| !text.trim().is_empty());
    options.allowed_tools = match (&args.tools, args.no_tools) {
        (_, true) => Some(Vec::new()),
        (Some(names), false) => {
            let names: Vec<String> = names.iter().map(|name| name.trim().to_owned()).filter(|name| !name.is_empty()).collect();
            if names.is_empty() {
                return Err("--tools needs at least one tool name. Use --no-tools to give the agent none".to_owned());
            }
            Some(names)
        }
        (None, false) => None,
    };
    options.skills_enabled = !args.no_skills;
    options.context_files_enabled = !args.no_context_files;
    options.trust_override = match (args.approve, args.no_approve) {
        (true, _) => Some(true),
        (_, true) => Some(false),
        _ => None,
    };
    options.extensions = if args.no_extensions { Vec::new() } else { extensions };
    options.extensions_off = args.without_extension.iter().map(|name| name.trim().to_owned()).filter(|name| !name.is_empty()).collect();
    options.extensions_only = args.only_extension.iter().map(|name| name.trim().to_owned()).filter(|name| !name.is_empty()).collect();
    if args.no_extensions {
        // Nothing is in use, so a name to leave out cannot fail to match. Reporting the whole list
        // as unmatched would turn one flag into a page of complaints about the other.
        options.extensions_off.clear();
    }
    options.harness = args.harness.clone();
    options.max_turns = args.max_turns;
    options.docs = install::documentation();
    if args.no_auto_compact {
        // The switch, not a threshold far away: a run that says "do not summarize" and then
        // summarizes at the first pressure is saying something else.
        options.config.auto_compact = Some(false);
    }
    if args.auto_compact_threshold.is_some() {
        options.config.auto_compact_threshold = args.auto_compact_threshold;
    }
    if args.offline {
        options.config.offline = Some(true);
    }
    apply_scripted_provider(&mut options)?;
    Ok(options)
}

/// Point a session's model at a script, when `TAU_FAKE_PROVIDER` names one.
///
/// Print mode has always done this, and `tau harness run` has to do exactly the same: a scripted
/// probe that only works in one of the two would mean the pipeline is tested against a model no
/// real run uses. Naming is off because a naming request would take the first scripted answer, and
/// discovery is off because there is no server to discover.
pub(crate) fn apply_scripted_provider(options: &mut SessionOptions) -> Result<(), String> {
    let Ok(script) = std::env::var(FAKE_PROVIDER_ENV) else { return Ok(()) };
    let text = std::fs::read_to_string(&script).map_err(|error| format!("could not read {script}: {error}"))?;
    let provider = FakeProvider::from_json(&text).map_err(|error| error.to_string())?;
    let (table, _) = Config::parse(FAKE_PROVIDER_TABLE, FAKE_PROVIDER_ENV).map_err(|error| error.0)?;
    options.catalog = options.catalog.clone().with_user_tables(table.providers).map_err(|error| error.0)?;
    options.provider_override = Some(Arc::new(provider));
    options.provider.get_or_insert_with(|| "fake".to_owned());
    options.config.session_naming = Some(false);
    options.config.offline = Some(true);
    Ok(())
}

/// What is piped in, when something is.
fn read_piped() -> Result<Option<String>, String> {
    if std::io::stdin().is_terminal() {
        return Ok(None);
    }
    let piped = std::io::read_to_string(std::io::stdin()).map_err(|error| format!("could not read standard input: {error}"))?;
    Ok(Some(piped).filter(|piped| !piped.trim().is_empty()))
}

async fn run_session(args: RunArgs, paths: TauPaths, extensions: Vec<Arc<dyn Extension>>) -> Result<ExitCode, String> {
    let mut options = session_options(&args, paths, extensions)?;
    if args.mode == Some(Mode::Rpc) {
        options.config.offline = Some(true);
        if !args.prompt.is_empty() {
            return Err("RPC mode takes its prompts as commands on standard input, not as arguments".to_owned());
        }
        if args.timeout.is_some() {
            // A deadline would end the session its client is still using. RPC mode runs until the
            // client closes it, and says so rather than ignoring a flag that was typed.
            return Err("`--timeout` stops a run that ends on its own; RPC mode keeps the session open until its client closes it".to_owned());
        }
        if args.output.is_some() {
            // RPC mode has no one answer to write: its client takes each of them as they come, on
            // the standard output this would have taken over.
            return Err("`--output` writes the answer of one run; RPC mode streams events for its client to read".to_owned());
        }
        let session = CodingSession::open(options).await.map_err(|error| error.to_string())?;
        let input = tokio::io::BufReader::new(tokio::io::stdin());
        tau_coding::rpc::serve(session, input, tokio::io::stdout()).await.map_err(|error| error.to_string())?;
        return Ok(ExitCode::SUCCESS);
    }

    let interactive_terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let headless = args.print || args.mode.is_some() || !interactive_terminal;
    if args.timeout.is_some() && !headless {
        return Err("`--timeout` stops a print-mode run. The interface has no deadline: Ctrl+C stops a run there, and what had happened is saved".to_owned());
    }
    if args.output.is_some() && !headless {
        return Err("`--output` writes a print-mode answer to a file. The interface prints nothing to leave: the conversation is on your screen and saved in the session".to_owned());
    }
    if headless {
        options.config.offline = Some(true);
        let mode = match args.mode {
            Some(Mode::Json) => OutputMode::Json,
            Some(Mode::Transcript) => OutputMode::Transcript,
            _ => OutputMode::Text,
        };
        let prompt = args.prompt.join(" ");
        let piped = read_piped()?;
        if prompt.trim().is_empty() && piped.is_none() {
            return Err(if args.print || args.mode.is_some() {
                "there is no prompt. Pass one as an argument or pipe it in".to_owned()
            } else {
                "the interactive interface needs a terminal. Use -p with a prompt to run without one".to_owned()
            });
        }
        return print::run(options, &prompt, piped.as_deref(), mode, args.timeout.map(Duration::from_secs), args.output.as_deref(), args.force).await;
    }
    let prompt = Some(args.prompt.join(" ")).filter(|prompt| !prompt.trim().is_empty());
    let left = tau_tui::run(options, prompt).await?;
    // The terminal may be gone, which is no reason to fail on the way out.
    if left.unsaved > 0 {
        output::say_aside!("tau: {} entries of this session could not be saved", left.unsaved);
    }
    if let Some(session) = &left.session {
        output::say!("To resume this session: tau --resume {session}");
    }
    // Asked to end by a signal: the status a shell gives a program that a signal ended.
    Ok(left.signal.map_or(ExitCode::SUCCESS, |signal| ExitCode::from(u8::try_from(128 + signal).unwrap_or(1))))
}

#[cfg(test)]
mod tests {
    use super::reads_as_a_path;

    #[test]
    fn a_value_reads_as_a_path_when_only_a_path_would() {
        // These get the warning when the file is not there.
        for path in ["./a.md", "../a.md", "/tmp/a.txt", "~/a.prompt", "C:\\prompts\\a.md", "review.md", "a.toml"] {
            assert!(reads_as_a_path(path), "{path} reads as a path");
        }
        // These are text, and a warning about them is noise that trains people to ignore warnings.
        for text in ["Answer in rhyme.", "read docs/guides/tui.md first", "keep it short", "yes/no", "a/b/c", "3 - 5 bullets", ""] {
            assert!(!reads_as_a_path(text), "{text} does not read as a path");
        }
    }
}
