//! Print mode: run one prompt, write the answer, exit.

use std::io::{IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use tau_coding::commands::{CommandOutcome, FrontendAction, parse_terminal_command};
use tau_coding::events::{SessionEvent, SessionStartReason};
use tau_coding::render::{OutputMode, PrintRenderer};
use tau_coding::resources::Severity;
use tau_coding::session::{CodingSession, PromptOptions, PromptOutcome, SessionOptions, Submission};
use tokio::sync::mpsc;

use crate::output::say_aside;

/// What an interactive-only command says when it is used here.
fn needs_interface(action: &FrontendAction) -> String {
    let what = match action {
        FrontendAction::Quit => return String::new(),
        FrontendAction::Local(_) => "Local model management is done with `tau local`",
        FrontendAction::Open(_) => "This command opens a list to choose from",
        FrontendAction::Login { .. } => "Logging in is done with `tau login`",
        FrontendAction::SetTheme(_) | FrontendAction::ToggleSidebar | FrontendAction::ShowHotkeys | FrontendAction::Find(_) => {
            "This command changes or searches the interactive interface"
        }
        // Nothing here can hold a half-written message, but the text is the useful part of the
        // command, so it is printed like `/copy` prints its text: print mode gives it to you and
        // your editor takes it from there.
        FrontendAction::Copy { text, said } => {
            // Standard error, because standard output is the answer itself and a script piping it
            // somewhere must not have a sentence about which answer it was stuck on the front.
            crate::output::say_aside!("{said}");
            return text.clone();
        }
        FrontendAction::Compose(text) => return text.clone(),
        // Print mode draws nothing that needs rebuilding.
        FrontendAction::Resync(note) => return note.clone().unwrap_or_default(),
        FrontendAction::SwitchSession(session) => return format!("Started session {}.", session.session_id()),
    };
    format!("{what}, which print mode does not have. Run `tau` without -p to use it.")
}

/// How long a session may take to close before Tau exits without it.
const CLOSE_GRACE: Duration = Duration::from_secs(10);

/// Hand the input to the session.
///
/// A command is something the user typed: the prompt on the command line, when it begins
/// with `/` or `!`. What is piped in is text for the model and nothing else, whatever it
/// begins with. A file whose first character is `!` must not run as a shell command.
async fn submit(session: &CodingSession, prompt: &str, piped: Option<&str>) -> Result<Submission, String> {
    let prompt = prompt.trim();
    let Some(piped) = piped else {
        return session.submit(prompt, PromptOptions::default()).await.map_err(|error| error.to_string());
    };
    if parse_terminal_command(prompt).is_some() || session.is_command(prompt) {
        return Err("piped input cannot go with a command. Give the command alone, or pipe into a prompt".to_owned());
    }
    // The prompt can still name a prompt template or a skill. Piped input comes first, the
    // instruction after it, and none of it is looked at again.
    let instruction = session.expand_prompt_text(prompt).map_err(|error| error.to_string())?;
    let text = if instruction.is_empty() { piped.to_owned() } else { format!("{}\n\n{instruction}", piped.trim_end()) };
    let options = PromptOptions { raw: true, ..PromptOptions::default() };
    session.prompt(&text, options).await.map(Submission::Prompt).map_err(|error| error.to_string())
}

/// Why a stop was asked for.
#[derive(Clone, Copy)]
enum Stop {
    /// Ctrl+C: a key the user pressed.
    Interrupt,
    /// The run outlived the `--timeout` it was given. It stops the run exactly as a key would --
    /// the agent is cancelled, the session comes to rest, what happened is saved -- but nobody
    /// pressed anything, so it is said as a timeout and ends with 124, the status `timeout(1)`
    /// gives a command that ran out of time. A script that treats "interrupted" and "too slow" as
    /// one answer cannot tell its own bug from the model's.
    Expired(Duration),
    /// The process was asked to end, or its controlling terminal went away: a shell command
    /// the session is running is in its own process group (`tau_coding::tools::bash`), which
    /// the default action of either signal would leave running, orphaned. The number is the
    /// signal, for the status a shell gives a program a signal ended.
    Ending(i32),
}

/// Every stop asked for from now on, one message each: a `tokio::signal` listener delivers
/// every signal that comes while nobody is `recv`-ing, so that none is missed between two
/// looks. Before this is called, every one of these signals ends the program as usual
/// (interrupted, or by the default action of the other two).
fn interrupts() -> mpsc::UnboundedReceiver<Stop> {
    let (sender, receiver) = mpsc::unbounded_channel();
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let listen = |kind: SignalKind, make: fn(i32) -> Stop, sender: mpsc::UnboundedSender<Stop>| {
            let Ok(mut heard) = signal(kind) else { return };
            let raw = kind.as_raw_value();
            tokio::spawn(async move { while heard.recv().await.is_some() && sender.send(make(raw)).is_ok() {} });
        };
        listen(SignalKind::interrupt(), |_| Stop::Interrupt, sender.clone());
        listen(SignalKind::terminate(), Stop::Ending, sender.clone());
        listen(SignalKind::hangup(), Stop::Ending, sender);
    }
    #[cfg(not(unix))]
    tokio::spawn(async move { while tokio::signal::ctrl_c().await.is_ok() && sender.send(Stop::Interrupt).is_ok() {} });
    receiver
}

/// The status a shell gives a program a signal ended, or 130 for a plain interrupt.
fn stop_status(stop: Stop) -> ExitCode {
    match stop {
        Stop::Interrupt => ExitCode::from(130),
        Stop::Expired(_) => ExitCode::from(124),
        Stop::Ending(signal) => ExitCode::from(u8::try_from(128 + signal).unwrap_or(1)),
    }
}

/// The stops from `listen`, with a deadline's added: when the time is up, the same stop a key
/// would send arrives by itself. Two tasks rather than a second `select` in three places, because
/// a run has one idea of what "this was stopped" means and the code that answers it should stay in
/// one piece. Without a deadline the caller's channel is handed on untouched.
fn with_deadline(timeout: Option<Duration>, mut listen: mpsc::UnboundedReceiver<Stop>) -> mpsc::UnboundedReceiver<Stop> {
    let Some(timeout) = timeout else { return listen };
    let (sender, receiver) = mpsc::unbounded_channel();
    let forwards = sender.clone();
    tokio::spawn(async move {
        while let Some(stop) = listen.recv().await {
            if forwards.send(stop).is_err() {
                break;
            }
        }
    });
    tokio::spawn(async move {
        tokio::time::sleep(timeout).await;
        let _ = sender.send(Stop::Expired(timeout));
    });
    receiver
}

/// One line where the run's answer goes: standard output, or the file `--output` named.
///
/// A closed pipe is the same story [`crate::output::line`] tells -- the reader has gone, and
/// printing into nothing serves nobody -- so it leaves with 141. Anything else that goes wrong is
/// said on standard error and the run goes on: a full disk is told about once, not twice by way of
/// a panic, and the session is still worth closing.
fn say_to(out: &mut dyn Write, text: std::fmt::Arguments<'_>) {
    match out.write_fmt(text).and_then(|()| out.write_all(b"\n")) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => std::process::exit(crate::output::CLOSED_PIPE),
        Err(error) => say_aside!("tau: could not write the answer: {error}"),
    }
}

/// Open where the answer goes.
///
/// A file that is already there stays there unless `--force` says otherwise, which is how the other
/// commands that write behave: an afternoon's notes are not something to discover a run replaced.
/// The file is opened before the model is asked anything, because a path that cannot be written is
/// worth knowing now rather than after a minute of somebody's tokens.
fn open_destination(path: &Path, force: bool) -> Result<std::fs::File, String> {
    let failed = |error: std::io::Error| format!("could not write {}: {error}", path.display());
    if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty() && !parent.is_dir()) {
        return Err(format!("there is no directory {} to write {} in.", parent.display(), path.display()));
    }
    if force {
        return std::fs::OpenOptions::new().write(true).create(true).truncate(true).open(path).map_err(failed);
    }
    match std::fs::OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(file) => Ok(file),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(format!("{} already exists. Tau will not write over it: name another file, or say --force to replace that one.", path.display()))
        }
        Err(error) => Err(failed(error)),
    }
}

pub async fn run(
    options: SessionOptions,
    prompt: &str,
    piped: Option<&str>,
    mode: OutputMode,
    timeout: Option<Duration>,
    destination: Option<&Path>,
    force: bool,
) -> Result<ExitCode, String> {
    let mut err = std::io::stderr();
    // Colour belongs to a terminal. A file is not one, and neither is what a script reads.
    let color = err.is_terminal() && destination.is_none() && std::env::var_os("NO_COLOR").is_none();
    let mut file = destination.map(|path| open_destination(path, force)).transpose()?;
    let mut stdout = std::io::stdout();
    let out: &mut dyn Write = file.as_mut().map(|file| file as &mut dyn Write).unwrap_or(&mut stdout);
    let code = run_with(options, prompt, piped, Output { mode, out, err: &mut err, color }, || with_deadline(timeout, interrupts())).await?;
    if let Some(path) = destination {
        // On standard error, because standard output is the file now, and a script that asked for
        // the answer in a file does not want a sentence about it in the way.
        say_aside!("tau: wrote the answer to {}", path.display());
    }
    Ok(code)
}

/// Where a run is written, and how.
struct Output<'a> {
    mode: OutputMode,
    out: &'a mut dyn Write,
    err: &'a mut dyn Write,
    color: bool,
}

/// [`run`], with the output and the source of interrupts given by the caller. `listen` is
/// called when the session is open. From then on an interrupt stops what the session is
/// doing (the agent, a `!` command, a slash command) and Tau ends with its work saved; one
/// more ends Tau at once.
async fn run_with(
    options: SessionOptions,
    prompt: &str,
    piped: Option<&str>,
    output: Output<'_>,
    listen: impl FnOnce() -> mpsc::UnboundedReceiver<Stop>,
) -> Result<ExitCode, String> {
    let session = CodingSession::open(options).await.map_err(|error| error.to_string())?;
    // Anything that changes what the agent sees is worth a line, even in a pipe.
    for diagnostic in session.diagnostics().iter().filter(|diagnostic| diagnostic.severity != Severity::Info) {
        say_aside!("{}", diagnostic.format());
    }
    let mut events = session.subscribe();
    let mut interrupts = listen();
    let mut interrupted = false;
    let mut last_stop = None;
    // A command runs to its end inside this call, so stops are heard beside it. A signal
    // that asks the process to end is treated the same as an interrupt from here on: it
    // cancels what is running (killing a shell command's process group with it, which the
    // signal's own default action would not do) and the usual closing follows.
    let submission = {
        let submitting = submit(&session, prompt, piped);
        tokio::pin!(submitting);
        loop {
            tokio::select! {
                submission = &mut submitting => break Some(submission),
                Some(stop) = interrupts.recv() => {
                    last_stop = Some(stop);
                    if interrupted {
                        break None;
                    }
                    interrupted = true;
                    session.cancel();
                }
            }
        }
    };
    // The second stop: now. A shell command that was running ends with the call.
    let Some(submission) = submission else { return Ok(last_stop.map_or(ExitCode::from(130), stop_status)) };
    let mut stopped = false;
    let mut code = match submission {
        Err(error) => {
            say_aside!("tau: {error}");
            ExitCode::FAILURE
        }
        Ok(Submission::Terminal(result)) => {
            let context = if result.added_to_context { "added to context" } else { "not added to context" };
            say_to(output.out, format_args!("$ {}\n[{context}]\n{}", result.command, result.output.trim_end()));
            if result.ok() { ExitCode::SUCCESS } else { ExitCode::FAILURE }
        }
        Ok(Submission::Command(outcome)) => {
            let Output { out, err, .. } = output;
            while let Some(event) = events.try_recv() {
                if let SessionEvent::Notice { level: tau_coding::events::NoticeLevel::Warning | tau_coding::events::NoticeLevel::Error, message, .. } = event {
                    let _ = writeln!(err, "{message}");
                }
            }
            let text = match outcome {
                CommandOutcome::Done(text) => text.unwrap_or_default(),
                CommandOutcome::Frontend(action) => needs_interface(&action),
                CommandOutcome::NotACommand => String::new(),
            };
            if !text.is_empty() {
                say_to(out, format_args!("{text}"));
            }
            ExitCode::SUCCESS
        }
        Ok(Submission::Prompt(PromptOutcome::Handled(message))) => {
            if let Some(message) = message {
                say_to(output.out, format_args!("{message}"));
            }
            ExitCode::SUCCESS
        }
        Ok(Submission::Prompt(PromptOutcome::Started | PromptOutcome::Queued)) => {
            if interrupted {
                // The stop came before the run had begun: it is for this run.
                session.cancel();
            }
            let (code, second_stop) = follow(&session, &mut events, output, &mut interrupts, &mut interrupted, &mut last_stop).await;
            stopped = second_stop;
            code
        }
    };
    if interrupted {
        code = last_stop.map_or(ExitCode::from(130), stop_status);
    }
    // Said after the run rather than when the stop arrives, because the stop only asks for the run
    // to end: what was saved, and whether it saved cleanly, is known once the closing is done.
    if let Some(Stop::Expired(after)) = last_stop {
        say_aside!(
            "tau: the run reached its limit of {} second{} and stopped. What it had done is saved.",
            after.as_secs(),
            if after.as_secs() == 1 { "" } else { "s" }
        );
    }
    // What was asked for is over, and only the session's closing is left. An interrupt
    // now means now: Tau does not wait for a run that did not stop at the first one, nor
    // for a session that is slow to close.
    if !stopped {
        tokio::select! {
            closed = tokio::time::timeout(CLOSE_GRACE, session.close()) => {
                match closed {
                    Ok(Ok(report)) => {
                        if let Some(warning) = report.warning() {
                            say_aside!("tau: {warning}");
                        }
                    }
                    Ok(Err(error)) => { say_aside!("tau: {error}"); }
                    Err(_) => { say_aside!("tau: the session did not come to rest in {} seconds; exiting without it", CLOSE_GRACE.as_secs()); }
                }
            }
            Some(stop) = interrupts.recv() => code = stop_status(stop),
        }
    }
    match session.unsaved_entries() {
        0 => {}
        count => say_aside!("tau: {count} entries of this session could not be saved"),
    }
    Ok(code)
}

/// Render the run until it settles. Ctrl+C, or a signal asking Tau to end, stops the agent;
/// a second one stops Tau, which the second value says. `interrupted` says whether the
/// first one has come; `last_stop` is the most recent one, for its exit status.
async fn follow(
    session: &CodingSession,
    events: &mut tau_coding::session::SessionEvents,
    output: Output<'_>,
    interrupts: &mut mpsc::UnboundedReceiver<Stop>,
    interrupted: &mut bool,
    last_stop: &mut Option<Stop>,
) -> (ExitCode, bool) {
    let Output { mode, out, err, color } = output;
    let cwd = session.cwd().to_path_buf();
    let mut renderer = PrintRenderer::new(mode, &mut *out, err, color, Some(&cwd));
    // The session opened before anyone could listen. Say which one it is, so that a program
    // reading the events knows the session's id.
    renderer.render(&SessionEvent::SessionStart { reason: SessionStartReason::Startup, session_id: Some(session.session_id()) });
    loop {
        tokio::select! {
            event = events.recv() => match event {
                Some(SessionEvent::AgentSettled) => {
                    renderer.render(&SessionEvent::AgentSettled);
                    break;
                }
                Some(event) => renderer.render(&event),
                None => break,
            },
            Some(stop) = interrupts.recv() => {
                *last_stop = Some(stop);
                if *interrupted {
                    return (stop_status(stop), true);
                }
                *interrupted = true;
                session.cancel();
            }
        }
    }
    let succeeded = renderer.finish();
    let _ = out.flush();
    (if succeeded { ExitCode::SUCCESS } else { ExitCode::FAILURE }, false)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Instant;

    use tau_ai::BoxFuture;
    use tau_ai::providers::fake::{FakeProvider, FakeTurn};
    use tau_coding::catalog::Catalog;
    use tau_coding::config::Config;
    use tau_coding::extensions::{Extension, ExtensionContext};
    use tau_coding::paths::TauPaths;

    use super::*;

    const PROVIDERS: &str = r#"
[[providers]]
name = "fake"
kind = "openai-compatible"
base_url = "http://localhost:1"
models = ["fake-model"]
default_model = "fake-model"
"#;

    /// Never comes back from one kind of event.
    /// An extension that never returns from one named event, so a run reaches a point it cannot
    /// leave. It raises `parked` as it parks, which is how the test knows the run got there
    /// instead of guessing with a timer.
    struct StuckOn(&'static str, Arc<std::sync::atomic::AtomicBool>);

    impl Extension for StuckOn {
        fn name(&self) -> &str {
            "stuck"
        }

        fn on_event<'a>(&'a self, event: &'a SessionEvent, _context: &'a ExtensionContext) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                if event.kind() == self.0 {
                    self.1.store(true, std::sync::atomic::Ordering::SeqCst);
                    std::future::pending::<()>().await;
                }
            })
        }
    }

    /// Run a prompt with an extension that gets stuck, and interrupt it `times` times.
    async fn interrupted(stuck_on: &'static str, times: usize) -> (ExitCode, String, Duration) {
        run_interrupted("hi", stuck_on, times).await
    }

    async fn run_interrupted(prompt: &str, stuck_on: &'static str, times: usize) -> (ExitCode, String, Duration) {
        let root = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
        let base = root.path().canonicalize().unwrap_or_else(|error| panic!("{error}"));
        std::fs::create_dir_all(base.join("project")).unwrap_or_else(|error| panic!("{error}"));
        let (parsed, _) = Config::parse(PROVIDERS, "test").unwrap_or_else(|error| panic!("{error}"));
        let catalog = Catalog::builtin().and_then(|catalog| catalog.with_user_tables(parsed.providers)).unwrap_or_else(|error| panic!("{error}"));
        let config = Config { session_naming: Some(false), offline: Some(true), ..Config::default() };
        let mut options = SessionOptions::new(TauPaths::new(base.join(".tau"), base.join(".agents")), base.join("project"), config, catalog);
        options.provider = Some("fake".to_owned());
        options.provider_override = Some(Arc::new(FakeProvider::new([FakeTurn::text("an answer")])));

        let parked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        options.extensions = vec![Arc::new(StuckOn(stuck_on, parked.clone()))];

        let (sender, receiver) = mpsc::unbounded_channel();
        // When the first interrupt went in. The tests ask whether the run *left* promptly, and the
        // clock has to start at the press: opening the session, registering extensions and the
        // bounded wait for the run to reach the point it cannot leave all happen before it, and on a
        // loaded Windows runner those alone ate the budget. `windows-latest` failed
        // `a_second_interrupt_ends_a_run_that_did_not_stop_at_the_first` and
        // `an_interrupt_ends_the_wait_for_a_session_that_is_slow_to_close` that way -- two `took <
        // 5s` assertions on a run that had escaped in milliseconds.
        let pressed = Arc::new(std::sync::Mutex::new(None::<Instant>));
        let presses = {
            let parked = parked.clone();
            let pressed = pressed.clone();
            tokio::spawn(async move {
                // Wait for the run to reach the point it cannot leave, rather than for a fixed 150 ms.
                // A timer measured the machine, not the run: on a loaded runner the answer had not been
                // printed yet when the first interrupt landed, so the interrupt ended the *prompt* and
                // `an_interrupt_ends_the_wait_for_a_session_that_is_slow_to_close` failed with an empty
                // stdout -- a test of the close that never reached the close. The wait is bounded, so a
                // case that parks on nothing at all (`!sleep 30`, which is stopped rather than stuck)
                // still presses.
                for _ in 0..400 {
                    if parked.load(std::sync::atomic::Ordering::SeqCst) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                for _ in 0..times {
                    {
                        // The guard is dropped before the await: a held Mutex makes the spawned
                        // future not Send, and tokio::spawn says so at the call site.
                        let mut pressed = pressed.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                        *pressed = Some(pressed.unwrap_or_else(Instant::now));
                    }
                    let _ = sender.send(Stop::Interrupt);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                // Keep the sending side open: an end of it is not an interrupt.
                std::future::pending::<()>().await
            })
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let output = Output { mode: OutputMode::Text, out: &mut out, err: &mut err, color: false };
        let code = run_with(options, prompt, None, output, || receiver).await.unwrap_or_else(|error| panic!("{error}"));
        presses.abort();
        let since_press = pressed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .map(|when| when.elapsed())
            .unwrap_or_else(|| panic!("the test pressed no interrupt, so it measured nothing"));
        (code, String::from_utf8_lossy(&out).into_owned(), since_press)
    }

    #[tokio::test]
    async fn a_second_interrupt_ends_a_run_that_did_not_stop_at_the_first() {
        // The run cannot end: an extension never comes back from the answer's last event.
        let (code, _, took) = interrupted("agent_end", 2).await;
        assert_eq!(code, ExitCode::from(130));
        assert!(took < Duration::from_secs(5), "left at once, not after the time a session is given to close: {took:?}");
    }

    #[tokio::test]
    async fn an_interrupt_stops_a_command_and_a_second_one_ends_tau_at_once() {
        // A shell command given as the prompt: stopped by the first interrupt, and Tau ends
        // with the status of a run that was interrupted.
        let (code, _, took) = run_interrupted("!sleep 30", "nothing", 1).await;
        assert_eq!(code, ExitCode::from(130));
        assert!(took < Duration::from_secs(10), "the command was stopped: {took:?}");
        // A slash command that cannot end: an extension never comes back from the event it
        // makes. The second interrupt does not wait for it.
        let (code, _, took) = run_interrupted("/name stuck", "session_info_changed", 2).await;
        assert_eq!(code, ExitCode::from(130));
        assert!(took < Duration::from_secs(5), "{took:?}");
    }

    #[tokio::test]
    async fn an_interrupt_ends_the_wait_for_a_session_that_is_slow_to_close() {
        // The run ends and is answered. Then the session does not close: an extension never
        // comes back from being told that it does.
        let (code, out, took) = interrupted("session_shutdown", 1).await;
        assert_eq!(out, "an answer\n");
        assert_eq!(code, ExitCode::from(130));
        assert!(took < Duration::from_secs(5), "{took:?}");
    }
}
