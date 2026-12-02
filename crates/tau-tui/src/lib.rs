//! # tau-tui
//!
//! Tau's interactive terminal interface.
//!
//! It is a frontend like any other: it opens a `CodingSession`, turns keys into calls on it,
//! and draws what the session's events say. Nothing about the agent, the tools or the session
//! file lives here.
//!
//! ```text
//! keys ──▶ App ──▶ CodingSession ──▶ events ──▶ Transcript ──▶ view
//! ```

pub mod app;
pub mod bridge;
pub mod completion;
pub mod drop;
pub mod editor;
pub mod git;
pub mod keys;
pub mod markdown;
pub mod panics;
pub mod picker;
pub mod theme;
pub mod transcript;
pub mod view;
pub mod wrap;

use std::io::{Write, stdout};
use std::time::Duration;

use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, EventStream, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode, supports_keyboard_enhancement};
use futures_util::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tau_coding::session::SessionOptions;

use crate::panics::Contained;

pub use app::{App, Incoming, Leaving};
pub use crossterm;

/// How often the screen is redrawn while things are changing.
const FRAME: Duration = Duration::from_millis(33);

/// How the interface was left.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Left {
    /// The id of the session, if it was saved and its file is still there to be resumed.
    pub session: Option<String>,
    /// The signal that asked Tau to end, when that is why it ended.
    pub signal: Option<i32>,
    /// How many entries of the session could not be written, and are lost with it.
    pub unsaved: usize,
}

/// The number of the signal that says the terminal went away.
const HANGUP: i32 = 1;

/// The signals that ask a program to end: the terminal went away, or something asked the
/// process to stop or interrupted it. Left alone they end the process on the spot, with the
/// terminal still in the state the interface put it in. (Ctrl+C is a key while the interface
/// is up, not a signal: an interrupt signal comes from another program.)
#[cfg(unix)]
struct EndSignals {
    terminate: Option<tokio::signal::unix::Signal>,
    hangup: Option<tokio::signal::unix::Signal>,
    interrupt: Option<tokio::signal::unix::Signal>,
}

#[cfg(unix)]
impl EndSignals {
    /// Listens for every one it can. Registering a signal's handler can fail (for example,
    /// too many are already registered for this process); that signal is then not heard at
    /// all, silently unless the caller reads the names this returns.
    fn listen() -> (Self, Vec<&'static str>) {
        use tokio::signal::unix::{SignalKind, signal};
        let mut missing = Vec::new();
        let one = |kind: SignalKind, name: &'static str, missing: &mut Vec<&'static str>| match signal(kind) {
            Ok(signal) => Some(signal),
            Err(_) => {
                missing.push(name);
                None
            }
        };
        let signals = Self {
            terminate: one(SignalKind::terminate(), "SIGTERM", &mut missing),
            hangup: one(SignalKind::hangup(), "SIGHUP", &mut missing),
            interrupt: one(SignalKind::interrupt(), "SIGINT", &mut missing),
        };
        (signals, missing)
    }

    /// Wait for one of them, and say which by its number.
    async fn next(&mut self) -> i32 {
        async fn one(signal: &mut Option<tokio::signal::unix::Signal>) {
            match signal {
                Some(signal) => {
                    signal.recv().await;
                }
                None => std::future::pending().await,
            }
        }
        tokio::select! {
            () = one(&mut self.terminate) => tokio::signal::unix::SignalKind::terminate().as_raw_value(),
            () = one(&mut self.hangup) => tokio::signal::unix::SignalKind::hangup().as_raw_value(),
            () = one(&mut self.interrupt) => tokio::signal::unix::SignalKind::interrupt().as_raw_value(),
        }
    }
}

#[cfg(not(unix))]
struct EndSignals;

#[cfg(not(unix))]
impl EndSignals {
    fn listen() -> (Self, Vec<&'static str>) {
        (Self, Vec::new())
    }

    async fn next(&mut self) -> i32 {
        std::future::pending().await
    }
}

/// Put the terminal back the way it was. Safe to call more than once.
fn restore_terminal(enhanced_keys: bool) {
    let mut out = stdout();
    if enhanced_keys {
        let _ = crossterm::execute!(out, PopKeyboardEnhancementFlags);
    }
    let _ = crossterm::execute!(out, DisableMouseCapture, DisableBracketedPaste, LeaveAlternateScreen);
    let _ = disable_raw_mode();
}

/// Run the interactive interface until the user quits, or until the process is asked to end.
/// Returns the session the user left, if it was saved.
///
/// The session is opened after the interface is up, so the question about trusting the
/// project, and any problem opening the session, appear in it.
pub async fn run(options: SessionOptions, initial_prompt: Option<String>) -> Result<Left, String> {
    // Before the terminal is touched: from here on a signal that asks Tau to end is heard,
    // and never finds the terminal in a state nobody puts back. One that could not be
    // listened for is said now, on standard error, while that is still safe to write to:
    // nothing else says so, and the interface still works by its keys alone without it.
    let (mut end_signals, unheard) = EndSignals::listen();
    if !unheard.is_empty() {
        let _ = writeln!(std::io::stderr(), "tau: could not listen for {}; Esc and the keys still work", unheard.join(", "));
    }
    enable_raw_mode().map_err(|error| format!("could not take over the terminal: {error}"))?;
    let enhanced_keys = supports_keyboard_enhancement().unwrap_or(false);
    let mut out = stdout();
    let entered = crossterm::execute!(out, EnterAlternateScreen, EnableBracketedPaste, EnableMouseCapture);
    if let Err(error) = entered {
        restore_terminal(false);
        return Err(format!("could not set up the terminal: {error}"));
    }
    if enhanced_keys {
        // Lets the terminal tell Shift+Enter from Enter.
        let _ = crossterm::execute!(out, PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES));
    }
    // From here to the end of the loop a panic is not printed into the interface, and however
    // the loop ends, the terminal is given back.
    let contained = Contained::install(
        move || restore_terminal(enhanced_keys),
        |panic| {
            let _ = writeln!(std::io::stderr(), "{panic}");
        },
    );
    let mut app = App::new(options, initial_prompt);
    let ended = event_loop(&mut app, &contained, &mut end_signals).await;
    // The terminal first. Closing the session can take a while, and nobody should have to
    // watch a dead interface for it.
    drop(contained);
    let saved = app.session().filter(|session| session.session_file().is_some()).map(|session| session.session_id());
    let unsaved = app.session().map_or(0, |session| session.unsaved_entries());
    // A signal that comes while the session closes ends the wait: whoever sent it means now.
    let (leaving, hurried) = tokio::select! {
        leaving = app.shutdown() => (leaving, None),
        signal = end_signals.next() => (Leaving { saved, closed: true, unsaved }, Some(signal)),
    };
    if !leaving.closed {
        let _ =
            writeln!(std::io::stderr(), "tau: the session did not finish closing within {} seconds; left without waiting for it.", app::CLOSE_LIMIT.as_secs());
    }
    let signal = match ended? {
        Ended::Quit => None,
        Ended::Signal(signal) => Some(signal),
        // The same as being told that it went away. Said where it can still be read, if
        // what failed was not the terminal after all.
        Ended::TerminalGone(how) => {
            let _ = writeln!(std::io::stderr(), "tau: the terminal is gone: {how}");
            Some(HANGUP)
        }
    };
    Ok(Left { session: leaving.saved, signal: signal.or(hurried), unsaved: leaving.unsaved })
}

/// Why the interface ended.
enum Ended {
    /// The user quit.
    Quit,
    /// A signal asked the process to end.
    Signal(i32),
    /// The terminal cannot be drawn on or read from any more: its window was closed.
    TerminalGone(String),
}

/// Draw and react until the user quits, a signal asks for the end, or the terminal is gone.
async fn event_loop(app: &mut App, contained: &Contained, end_signals: &mut EndSignals) -> Result<Ended, String> {
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout())).map_err(|error| error.to_string())?;
    app.open_session();
    let mut keys = EventStream::new();
    let mut frames = tokio::time::interval(FRAME);
    frames.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut draw_now = true;
    while !app.quit {
        if draw_now && app.dirty {
            // A terminal whose window was closed can be gone before the signal that says so
            // is looked at. Whichever is noticed first, Tau leaves the same way.
            if std::mem::take(&mut app.clear_screen)
                && let Err(error) = terminal.clear()
            {
                return Ok(Ended::TerminalGone(format!("could not draw on it ({error})")));
            }
            if let Err(error) = terminal.draw(|frame| view::draw(frame, app)) {
                return Ok(Ended::TerminalGone(format!("could not draw on it ({error})")));
            }
            if !app.terminal_output.is_empty() {
                let mut out = stdout();
                for sequence in app.terminal_output.drain(..) {
                    let _ = out.write_all(sequence.as_bytes());
                }
                let _ = out.flush();
            }
        }
        // Keys are drawn at once; a flood of streaming events is drawn once per frame.
        draw_now = tokio::select! {
            event = keys.next() => match event {
                Some(Ok(event)) => {
                    app.on_terminal_event(event);
                    true
                }
                Some(Err(error)) => return Ok(Ended::TerminalGone(format!("could not read from it ({error})"))),
                None => return Ok(Ended::TerminalGone("it sends no more keys".to_owned())),
            },
            incoming = app.next() => {
                match incoming {
                    Incoming::Message(message) => app.on_message(message),
                    Incoming::Event(event) => app.on_session_event(*event),
                }
                false
            }
            _ = frames.tick() => {
                contained.look(|panic| app.failed_inside(panic));
                app.dirty |= app.tick();
                true
            }
            // Leave the way a quit does: the terminal is given back and the session closed.
            signal = end_signals.next() => return Ok(Ended::Signal(signal)),
        };
    }
    Ok(Ended::Quit)
}
