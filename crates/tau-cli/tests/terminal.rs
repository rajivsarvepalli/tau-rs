//! The interface in a terminal: the real program on a pseudo-terminal.
//!
//! The other tests of the interface draw on a screen in memory. This is the one place where
//! raw mode, the alternate screen, reading keys from a terminal and the way back out are
//! really used.

#![cfg(unix)]
#![allow(clippy::unwrap_used)]

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nix::pty::{Winsize, openpty};
use nix::sys::termios::{LocalFlags, tcgetattr};

const ROWS: usize = 30;
const COLUMNS: usize = 100;
/// What a program writes to go to the terminal's second screen, and to come back from it.
const ENTER_SCREEN: &str = "\x1b[?1049h";
const LEAVE_SCREEN: &str = "\x1b[?1049l";
const PATIENCE: Duration = Duration::from_secs(30);

/// What a terminal of this size shows after everything in `written`. It knows as much of a
/// terminal's language as the interface speaks: where the cursor goes, and clearing.
fn screen(written: &str) -> Vec<String> {
    let mut grid = vec![vec![' '; COLUMNS]; ROWS];
    let (mut row, mut column) = (0, 0);
    let mut chars = written.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\x1b' => match chars.next() {
                Some('[') => {
                    let mut arguments = String::new();
                    let command = chars.by_ref().find(|ch| {
                        let ends = ('\x40'..='\x7e').contains(ch);
                        if !ends {
                            arguments.push(*ch);
                        }
                        ends
                    });
                    match command {
                        Some('H') => {
                            let mut numbers = arguments.split(';').map(|number| number.parse::<usize>().unwrap_or(1));
                            row = numbers.next().unwrap_or(1).clamp(1, ROWS) - 1;
                            column = numbers.next().unwrap_or(1).clamp(1, COLUMNS) - 1;
                        }
                        Some('J') if arguments == "2" => grid.iter_mut().for_each(|line| line.fill(' ')),
                        _ => {}
                    }
                }
                // A title or the clipboard: up to the bell.
                Some(']') => {
                    let _ = chars.by_ref().find(|ch| *ch == '\x07');
                }
                _ => {}
            },
            '\r' => column = 0,
            '\n' => row = (row + 1).min(ROWS - 1),
            ch if ch.is_control() => {}
            ch => {
                grid[row][column] = ch;
                column = (column + 1).min(COLUMNS - 1);
            }
        }
    }
    grid.into_iter().map(|line| line.into_iter().collect::<String>().trim_end().to_owned()).collect()
}

/// Everything the program has written to the terminal so far.
#[derive(Clone, Default)]
struct Written(Arc<Mutex<Vec<u8>>>);

impl Written {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }

    /// Wait until what was written is what `wanted` looks for, and return it.
    fn wait_for(&self, what: &str, wanted: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let text = self.text();
            if wanted(&text) {
                return text;
            }
            assert!(Instant::now() < deadline, "gave up waiting for {what}. The screen:\n{}", screen(&text).join("\n"));
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Wait until a line of the screen has `text` in it.
    fn wait_for_line(&self, text: &str) {
        self.wait_for(&format!("a line with {text:?}"), |written| screen(written).iter().any(|line| line.contains(text)));
    }
}

fn wait_for_exit(child: &mut Child, written: &Written) -> ExitStatus {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("the program did not end. The screen:\n{}", screen(&written.text()).join("\n"));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A terminal as a shell leaves it: lines are edited by the terminal, and keys are echoed.
const COOKED: LocalFlags = LocalFlags::ICANON.union(LocalFlags::ECHO);

/// The program on a pseudo-terminal of its own, with the interface up and a session open.
struct Running {
    _root: tempfile::TempDir,
    base: std::path::PathBuf,
    terminal: nix::pty::OpenptyResult,
    child: Child,
    written: Written,
    keys: File,
}

/// One terminal is made and one program started at a time, so that no program is started
/// between the making of another one's terminal and the marking of its two ends.
static STARTING: Mutex<()> = Mutex::new(());

/// A scratch home and project, a pseudo-terminal, and the program started on it with the
/// model's answers in `script`.
fn program(script: &str) -> (tempfile::TempDir, std::path::PathBuf, nix::pty::OpenptyResult, Child) {
    use nix::fcntl::{FcntlArg, FdFlag, fcntl};

    let root = tempfile::tempdir().unwrap();
    let base = tau_coding::fsutil::plain_path(&root.path().canonicalize().unwrap());
    std::fs::create_dir_all(base.join("project")).unwrap();
    let answers = base.join("script.json");
    std::fs::write(&answers, script).unwrap();

    let _starting = STARTING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let size = Winsize { ws_row: ROWS as u16, ws_col: COLUMNS as u16, ws_xpixel: 0, ws_ypixel: 0 };
    let terminal = openpty(Some(&size), None).unwrap();
    // The program gets the terminal's own side as its input and output, and nothing else:
    // a program that also held the other side would keep its own terminal open.
    for end in [&terminal.master, &terminal.slave] {
        fcntl(end, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC)).unwrap();
    }
    assert!(tcgetattr(&terminal.slave).unwrap().local_flags.contains(COOKED));

    let end = |fd: &OwnedFd| Stdio::from(fd.try_clone().unwrap());
    let child = Command::new(env!("CARGO_BIN_EXE_tau"))
        .current_dir(base.join("project"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", base.join("user"))
        .env("TAU_HOME", base.join("user/.tau"))
        .env("TAU_NO_HANDOVER", "1")
        .env("TAU_FAKE_PROVIDER", &answers)
        .env("TERM", "xterm-256color")
        .stdin(end(&terminal.slave))
        .stdout(end(&terminal.slave))
        .stderr(end(&terminal.slave))
        .spawn()
        .unwrap();
    (root, base, terminal, child)
}

fn start() -> Running {
    start_with(r#"[{"text": "pong"}]"#)
}

/// The same, with the model's answers in `script`.
fn start_with(script: &str) -> Running {
    let (root, base, terminal, child) = program(script);
    let written = Written::default();
    let (mut output, sink) = (File::from(terminal.master.try_clone().unwrap()), written.clone());
    std::thread::spawn(move || {
        let mut buffer = [0; 4096];
        while let Ok(read @ 1..) = output.read(&mut buffer) {
            sink.0.lock().unwrap().extend_from_slice(&buffer[..read]);
        }
    });
    let keys = File::from(terminal.master.try_clone().unwrap());

    // The interface is up: on the second screen, with the session open, reading keys itself.
    written.wait_for("the second screen", |written| written.contains(ENTER_SCREEN));
    written.wait_for_line("fake/fake-model");
    assert!(!tcgetattr(&terminal.slave).unwrap().local_flags.intersects(COOKED), "the terminal is in raw mode");
    Running { _root: root, base, terminal, child, written, keys }
}

#[test]
fn the_interface_takes_the_terminal_answers_a_prompt_and_gives_the_terminal_back() {
    let Running { _root, base, terminal, mut child, written, mut keys } = start();
    let cooked = COOKED;

    keys.write_all(b"ping").unwrap();
    written.wait_for_line("› ping");
    keys.write_all(b"\r").unwrap();
    written.wait_for_line("pong");
    let shown = screen(&written.text());
    let line_of = |text: &str| shown.iter().position(|line| line.contains(text)).unwrap();
    assert!(line_of("› ping") < line_of("pong"), "{}", shown.join("\n"));

    // Ctrl+D on an empty prompt leaves.
    keys.write_all(&[0x04]).unwrap();
    let status = wait_for_exit(&mut child, &written);
    let goodbye = "To resume this session: tau --resume ";
    let text = written.wait_for("the way back", |written| written.contains(goodbye));
    assert!(status.success(), "{status:?}");
    // The terminal was given back before anything else was said, and it is as it was.
    assert!(text.rfind(LEAVE_SCREEN).unwrap() < text.rfind(goodbye).unwrap());
    assert!(tcgetattr(&terminal.slave).unwrap().local_flags.contains(cooked), "the terminal is back in the mode a shell expects");
    // The session that is named is on disk.
    let id: String = text[text.rfind(goodbye).unwrap() + goodbye.len()..].chars().take_while(|ch| !ch.is_whitespace()).collect();
    let projects = std::fs::read_dir(base.join("user/.tau/sessions")).unwrap().flatten().map(|entry| entry.path());
    assert!(projects.filter(|path| path.is_dir()).any(|project| project.join(format!("{id}.jsonl")).is_file()), "{id}");
}

/// The session files of the scratch home.
fn session_files(base: &std::path::Path) -> Vec<std::path::PathBuf> {
    let projects = std::fs::read_dir(base.join("user/.tau/sessions")).into_iter().flatten().flatten();
    projects
        .flat_map(|project| std::fs::read_dir(project.path()).into_iter().flatten().flatten())
        .map(|file| file.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "jsonl"))
        .collect()
}

#[test]
fn a_session_whose_file_was_moved_says_what_was_lost_and_is_not_offered_for_resuming() {
    let Running { _root, base, terminal: _terminal, mut child, written, mut keys } = start_with(r#"[{"text": "pong"}, {"text": "pong again"}]"#);
    keys.write_all(b"ping\r").unwrap();
    written.wait_for_line("pong");
    // Another program archives the session: its file is not where the session writes.
    let deadline = Instant::now() + PATIENCE;
    let file = loop {
        if let Some(file) = session_files(&base).pop() {
            break file;
        }
        assert!(Instant::now() < deadline, "the session has no file");
        std::thread::sleep(Duration::from_millis(20));
    };
    let moved = base.join("moved.jsonl");
    std::fs::rename(&file, &moved).unwrap();
    keys.write_all(b"again\r").unwrap();
    written.wait_for_line("pong again");
    // Ctrl+D on an empty prompt leaves, once Tau is no longer working.
    let deadline = Instant::now() + PATIENCE;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "the program did not end. The screen:\n{}", screen(&written.text()).join("\n"));
        let _ = keys.write_all(&[0x04]);
        std::thread::sleep(Duration::from_millis(100));
    };
    let lost = "entries of this session could not be saved";
    let text = written.wait_for("what was lost", |written| written.contains(lost));
    assert!(status.success(), "{status:?}");
    assert!(text.rfind(LEAVE_SCREEN).unwrap() < text.rfind(lost).unwrap(), "said after the terminal was given back");
    assert!(!text.contains("To resume this session"), "a session whose file is gone is not one to resume");
    assert!(session_files(&base).is_empty(), "no second file with the end of the session and not its start");
    assert!(std::fs::read_to_string(&moved).unwrap().contains("pong"), "what was saved before is in the moved file");
}

#[test]
fn a_program_that_is_asked_to_end_gives_the_terminal_back_too() {
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;

    // The last one is an interrupt sent by another program. Ctrl+C in the interface is a key.
    for (signal, status) in [(Signal::SIGTERM, 128 + 15), (Signal::SIGHUP, 128 + 1), (Signal::SIGINT, 128 + 2)] {
        let Running { _root, base, terminal, mut child, written, mut keys } = start();
        // A message that was answered, so that there is a session to save.
        keys.write_all(b"ping\r").unwrap();
        written.wait_for_line("pong");
        kill(Pid::from_raw(i32::try_from(child.id()).unwrap()), signal).unwrap();
        let ended = wait_for_exit(&mut child, &written);
        assert_eq!(ended.code(), Some(status), "{signal}: the status of a program that a signal ended");
        let text = written.wait_for("the way back", |written| written.contains(LEAVE_SCREEN));
        assert!(text.rfind(ENTER_SCREEN).unwrap() < text.rfind(LEAVE_SCREEN).unwrap(), "{signal}");
        assert!(tcgetattr(&terminal.slave).unwrap().local_flags.contains(COOKED), "{signal}: the terminal is back in the mode a shell expects");
        // The session was closed, not dropped: what was said is on disk.
        let sessions = base.join("user/.tau/sessions");
        let saved = std::fs::read_dir(&sessions).unwrap().flatten().flat_map(|project| std::fs::read_dir(project.path()).into_iter().flatten().flatten());
        assert!(saved.map(|file| std::fs::read_to_string(file.path()).unwrap_or_default()).any(|text| text.contains("pong")), "{signal}");
    }
}

#[test]
fn a_terminal_that_is_gone_ends_the_program_as_a_hang_up_does() {
    use nix::fcntl::{FcntlArg, OFlag, fcntl};

    // The model never answers, so the interface has something to draw all the time.
    let (_root, base, terminal, mut child) = program(r#"[{"hang": true}]"#);
    // The program holds its side of the terminal, and this test alone holds the other. A
    // read that would wait comes back at once, so that nothing here can wait for ever.
    let nix::pty::OpenptyResult { master, slave } = terminal;
    drop(slave);
    fcntl(&master, FcntlArg::F_SETFL(OFlag::O_NONBLOCK)).unwrap();
    let mut master = File::from(master);
    let written = Written::default();
    let read_until = |master: &mut File, text: &str| {
        let deadline = Instant::now() + PATIENCE;
        let mut buffer = [0; 4096];
        while !screen(&written.text()).iter().any(|line| line.contains(text)) {
            assert!(Instant::now() < deadline, "gave up waiting for {text:?}. The screen:\n{}", screen(&written.text()).join("\n"));
            match master.read(&mut buffer) {
                Ok(read) => written.0.lock().unwrap().extend_from_slice(&buffer[..read]),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(20)),
                Err(error) => panic!("{error}"),
            }
        }
    };
    read_until(&mut master, "fake/fake-model");
    master.write_all(b"ping\r").unwrap();
    read_until(&mut master, "Working");

    // The window is closed. No signal says so here, because this terminal is not the one
    // the program is controlled from: the program finds out when it draws.
    drop(master);
    let ended = wait_for_exit(&mut child, &written);
    assert_eq!(ended.code(), Some(128 + 1), "the status of a program whose terminal hung up");
    // The session was closed, not dropped: what was said is on disk.
    let sessions = base.join("user/.tau/sessions");
    let saved = std::fs::read_dir(&sessions).unwrap().flatten().flat_map(|project| std::fs::read_dir(project.path()).into_iter().flatten().flatten());
    assert!(saved.map(|file| std::fs::read_to_string(file.path()).unwrap_or_default()).any(|text| text.contains("ping")));
}
