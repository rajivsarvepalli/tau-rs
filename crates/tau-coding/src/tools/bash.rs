//! The `bash` tool: run a shell command in the working directory.
//!
//! Output is streamed as it arrives, so frontends can show progress, and only its tail is
//! kept in memory. When the output is cut, the whole of it is in a log file the model can read.
//! A timeout or a cancel stops everything the command started and not only the shell: the process
//! group on Unix, the child's whole process tree on Windows.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};
use tau_agent::{AgentTool, AgentToolResult, ToolContext, ToolError};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

use crate::tools::ToolEnv;
use crate::tools::truncate::{DEFAULT_MAX_OUTPUT_BYTES, DEFAULT_MAX_OUTPUT_LINES, TruncatedBy, Truncation, format_size, truncate_tail};

/// Recent output kept in memory. Twice the output limit, so the kept tail never starts inside
/// a line that was cut when older output was dropped.
const WINDOW_BYTES: usize = 2 * DEFAULT_MAX_OUTPUT_BYTES;
/// How often progress is reported while a command runs.
const UPDATE_INTERVAL: Duration = Duration::from_millis(200);
/// How long a command may print nothing before that is said anyway.
///
/// The rule an update follows is "there is something new", which is right for a build and leaves
/// a silent command with a screen that does not move. Two minutes into `cargo build` recompiling
/// forty crates with the output buffered, or a `pnpm install` that says nothing until it is done,
/// the person has nothing but a still cursor to go on — and the honest reading of that is that Tau
/// has hung. Something printed after that long is the difference between "working" and "stuck", so
/// the waiting itself gets reported.
const SILENT_AFTER: Duration = Duration::from_secs(2);
/// Progress updates carry a short tail; the final result carries the full limits.
const UPDATE_MAX_LINES: usize = 200;
const UPDATE_MAX_BYTES: usize = 16 * 1024;
/// How long to keep reading after the shell exits, for output still in the pipes. A background
/// process that keeps a pipe open must not keep the tool waiting.
const DRAIN_GRACE: Duration = Duration::from_millis(500);

#[derive(Debug, Deserialize)]
struct BashArgs {
    command: String,
    #[serde(default)]
    timeout: Option<f64>,
    #[serde(default)]
    input: Option<String>,
}

/// The environment that keeps a command from taking over the terminal Tau is drawing in.
/// A program with no terminal of its own must not reach the user's screen through `/dev/tty`:
/// a pager, an editor, or a credential prompt that redraws or uses the alternate screen would
/// corrupt the interface and could block forever waiting for a keystroke that Tau owns. These
/// defaults make those programs fail or print plainly instead. A value the user already set in
/// the environment is left alone, so `tau` stays configurable.
const NON_INTERACTIVE_ENV: [(&str, &str); 8] = [
    // No alternate screen, colours, or full redraws from curses/ncurses programs.
    ("TERM", "dumb"),
    // Pagers print straight through instead of grabbing the screen.
    ("PAGER", "cat"),
    ("GIT_PAGER", "cat"),
    ("SYSTEMD_PAGER", "cat"),
    // git must not open an editor or prompt for credentials on a terminal.
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_EDITOR", "true"),
    ("GIT_SEQUENCE_EDITOR", "true"),
    // apt and friends install without a question.
    ("DEBIAN_FRONTEND", "noninteractive"),
];

/// Apply the non-interactive defaults to a command's environment without overwriting a value
/// the user already exported.
fn set_non_interactive_env(process: &mut tokio::process::Command) {
    for (key, value) in non_interactive_defaults(&|name| std::env::var_os(name)) {
        process.env(key, value);
    }
}

/// The defaults to add, given a way to read the current environment: each pair whose variable
/// is not already set. Split out so the "do not overwrite a user's value" rule is testable
/// without touching the real environment.
fn non_interactive_defaults(lookup: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> Vec<(&'static str, &'static str)> {
    NON_INTERACTIVE_ENV.iter().copied().filter(|(key, _)| lookup(key).is_none()).collect()
}

/// The shell to run commands with: `bash` when it is installed, else the system shell.
fn shell() -> &'static (PathBuf, &'static str) {
    static SHELL: OnceLock<(PathBuf, &'static str)> = OnceLock::new();
    SHELL.get_or_init(|| {
        let name = if cfg!(windows) { "bash.exe" } else { "bash" };
        let found = std::env::var_os("PATH").and_then(|paths| std::env::split_paths(&paths).map(|directory| directory.join(name)).find(|path| path.is_file()));
        match found {
            Some(path) => (path, "-c"),
            None if cfg!(windows) => (PathBuf::from("cmd.exe"), "/C"),
            None => (PathBuf::from("/bin/sh"), "-c"),
        }
    })
}

/// Stops everything a command started, also when the call that started it is abandoned.
///
/// The group, not only the child: the shell forks, and a `cargo` left behind by a killed shell
/// keeps compiling, keeps holding the port, and keeps writing to a pipe nobody reads. Unix has a
/// name for the set of processes a command starts -- a process group, killed with one signal.
/// Windows has no groups, so the tree under the shell is walked and stopped process by process.
#[derive(Debug)]
pub struct ProcessGroup {
    pid: Option<u32>,
}

impl ProcessGroup {
    /// Stop the command now: everything it started, then the shell itself.
    ///
    /// On Windows the order is the whole of the difference, and it is why this is `async`.
    /// `taskkill /T` walks the tree as it is at the moment it runs, out of the parent links still in
    /// the process table; kill the shell first and what it forked is no longer anybody's child to
    /// find. The first version of this did not wait, and the Windows runner said so by writing the
    /// file it was supposed to prevent. Unix needs no order at all: `killpg` names a group, and a
    /// group outlives the process that gave it its number.
    pub async fn kill(&self, child: &mut tokio::process::Child) {
        if let Some(pid) = self.pid {
            #[cfg(unix)]
            kill_group(pid);
            #[cfg(windows)]
            {
                let _ = taskkill(pid).status().await;
            }
            #[cfg(not(any(unix, windows)))]
            let _ = pid;
        }
        let _ = child.start_kill();
    }

    /// Let go of it: the command ended by itself, so there is nothing left to kill.
    pub fn disarm(&mut self) {
        self.pid = None;
    }
}

impl Drop for ProcessGroup {
    /// The same promise, kept as well as a destructor can: `taskkill` is started and not waited
    /// for, so on Windows an abandoned call can lose the race that [`ProcessGroup::kill`] does not.
    /// The `Started` field order is what keeps this worth doing at all -- see its comment.
    fn drop(&mut self) {
        let Some(pid) = self.pid else { return };
        #[cfg(unix)]
        kill_group(pid);
        #[cfg(windows)]
        {
            let _ = taskkill(pid).spawn();
        }
        #[cfg(not(any(unix, windows)))]
        let _ = pid;
    }
}

/// One signal to the group, which is everything the command started. The process that named the
/// group may already be gone; the group is not, while any member of it is.
#[cfg(unix)]
fn kill_group(pid: u32) {
    use nix::sys::signal::{Signal, killpg};
    use nix::unistd::Pid;
    let _ = killpg(Pid::from_raw(pid as i32), Signal::SIGKILL);
}

/// The Windows shape of [`kill_group`]: `taskkill` takes a process, the `/T` that walks its
/// children, and the `/F` that does not ask them politely first.
///
/// A job object is the proper answer -- the kernel stops everything inside when the last handle
/// closes, and there is no enumeration to race -- and it is FFI, which this workspace forbids at
/// its root. So it is a program, run with `CREATE_NO_WINDOW` so that no console appears for someone
/// who started `tau` without one, which is every piped and RPC run. `creation_flags` is a method on
/// the command rather than a trait to import here, which is the one way in which this is not the
/// `std` command of the same name.
#[cfg(windows)]
fn taskkill(pid: u32) -> tokio::process::Command {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut command = tokio::process::Command::new("taskkill");
    command.args(["/PID", &pid.to_string(), "/T", "/F"]).creation_flags(CREATE_NO_WINDOW).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    command
}

/// Collects output: everything goes to a log file once it is large, the tail stays in memory.
struct Output {
    /// Everything the command has printed so far, in a ring the size of the window.
    window: Vec<u8>,
    total_bytes: usize,
    newlines: usize,
    last_byte: Option<u8>,
    log: Option<(tokio::fs::File, PathBuf)>,
    changed: bool,
}

impl Output {
    fn new() -> Self {
        Self { window: Vec::new(), total_bytes: 0, newlines: 0, last_byte: None, log: None, changed: false }
    }

    /// Whether the command has printed nothing at all. Not `changed`: a command that wrote
    /// something an hour ago and has been quiet since is silent in the way that matters only for
    /// the tail, and this one is about whether anything has ever arrived.
    fn silent(&self) -> bool {
        self.total_bytes == 0
    }

    fn total_lines(&self) -> usize {
        self.newlines + usize::from(self.last_byte.is_some_and(|byte| byte != b'\n'))
    }

    async fn log_file(&mut self) -> std::io::Result<&mut (tokio::fs::File, PathBuf)> {
        if self.log.is_none() {
            let path = std::env::temp_dir().join(format!("tau-bash-{}.log", uuid::Uuid::new_v4().simple()));
            let mut options = tokio::fs::OpenOptions::new();
            options.create_new(true).write(true);
            #[cfg(unix)]
            options.mode(0o600);
            self.log = Some((options.open(&path).await?, path));
        }
        self.log.as_mut().ok_or_else(|| std::io::Error::other("log file unavailable"))
    }

    async fn push(&mut self, chunk: &[u8]) {
        self.total_bytes += chunk.len();
        self.newlines += chunk.iter().filter(|byte| **byte == b'\n').count();
        self.last_byte = chunk.last().copied().or(self.last_byte);
        self.changed = true;
        if self.log.is_some() {
            if let Ok((file, _)) = self.log_file().await {
                let _ = file.write_all(chunk).await;
            }
        } else if self.window.len() + chunk.len() > WINDOW_BYTES {
            // The window is about to lose its beginning: put everything so far in the log.
            let so_far = std::mem::take(&mut self.window);
            if let Ok((file, _)) = self.log_file().await {
                let _ = file.write_all(&so_far).await;
                let _ = file.write_all(chunk).await;
            }
            self.window = so_far;
        }
        self.window.extend_from_slice(chunk);
        if self.window.len() > WINDOW_BYTES {
            let excess = self.window.len() - WINDOW_BYTES;
            self.window.drain(..excess);
        }
    }

    fn tail(&self, max_lines: usize, max_bytes: usize) -> Truncation {
        let text = clean_output(&String::from_utf8_lossy(&self.window));
        let mut truncation = truncate_tail(&text, max_lines, max_bytes);
        if self.total_bytes > self.window.len() {
            truncation.truncated = true;
            truncation.truncated_by.get_or_insert(TruncatedBy::Bytes);
            truncation.total_bytes = self.total_bytes;
            truncation.total_lines = self.total_lines();
        }
        truncation
    }

    /// Make sure the whole output is in the log file and return its path.
    async fn finish_log(&mut self) -> Option<PathBuf> {
        if self.log.is_none() {
            let window = self.window.clone();
            let (file, _) = self.log_file().await.ok()?;
            file.write_all(&window).await.ok()?;
        }
        let (file, path) = self.log.as_mut()?;
        let _ = file.flush().await;
        Some(path.clone())
    }
}

/// Remove terminal control sequences, and resolve carriage returns the way a terminal would:
/// text before a `\r` on the same line is overwritten.
pub fn clean_output(text: &str) -> String {
    let mut stripped = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\u{1b}' => match chars.next() {
                // CSI: parameters, then one final byte.
                Some('[') => {
                    for next in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&next) {
                            break;
                        }
                    }
                }
                // OSC: ends with BEL or ESC \.
                Some(']') => {
                    while let Some(next) = chars.next() {
                        if next == '\u{7}' {
                            break;
                        }
                        if next == '\u{1b}' {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\n' | '\t' | '\r' => stripped.push(ch),
            ch if ch.is_control() => {}
            ch => stripped.push(ch),
        }
    }
    if !stripped.contains('\r') {
        return stripped;
    }
    let mut cleaned = String::with_capacity(stripped.len());
    for (index, line) in stripped.split('\n').enumerate() {
        if index > 0 {
            cleaned.push('\n');
        }
        let line = line.strip_suffix('\r').unwrap_or(line);
        cleaned.push_str(line.rsplit('\r').next().unwrap_or(line));
    }
    cleaned
}

async fn read_chunk<R: AsyncRead + Unpin>(reader: &mut Option<R>, buffer: &mut [u8]) -> usize {
    match reader {
        Some(reader) => reader.read(buffer).await.unwrap_or(0),
        None => std::future::pending().await,
    }
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
        None => std::future::pending().await,
    }
}

/// `2.5` rather than `2.500000`, and `30` rather than `30.0`.
fn seconds(value: f64) -> String {
    let text = format!("{value:.3}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// The longest wait the `bash` tool's `timeout` can ask for: a day.
///
/// The number a model puts in `timeout` is not a number anyone has read. `Duration::from_secs_f64`
/// panics on a negative, a non-finite or a too-large value, and `Instant + Duration` overflows
/// below the largest of them, so both conversions go through [`timeout_after`] and the schema says
/// where the top is. A day is arbitrary in itself and not in its effect: it is long enough that no
/// command worth waiting for in the foreground is refused, and short enough that the arithmetic
/// after it is ordinary. It is the same bound [`crate::oauth`] puts on a wait a server asks for,
/// and for the same reason: the number is not the program's own.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(86_400);

/// A requested timeout as a wait, or `None` for "no limit": never a panic, and never a wait that
/// cannot be added to an `Instant`. A number that is not a finite, non-negative count of seconds
/// is no limit at all, and a number over [`MAX_TIMEOUT`] is that one day rather than the refusal it
/// is as a tool call: `run_command` is also the engine of the user's own `!command` and of
/// extensions, which have no schema in front of their number. The `bash` tool's own schema refuses
/// the same value, so that the model is told what to write instead.
fn timeout_after(requested: Option<f64>) -> Option<Duration> {
    let seconds = requested.filter(|seconds| seconds.is_finite() && *seconds >= 0.0)?.min(MAX_TIMEOUT.as_secs_f64());
    Some(Duration::try_from_secs_f64(seconds).unwrap_or(MAX_TIMEOUT))
}

/// A finished shell command.
#[derive(Debug, Clone)]
pub struct CommandRun {
    /// What the command printed, cut to the output limits, with a note when it was cut.
    pub output: String,
    /// Why the command counts as failed, if it does.
    pub failure: Option<String>,
    pub exit_code: Option<i32>,
    pub cancelled: bool,
    pub timed_out: bool,
    pub truncated: bool,
    /// Where the whole output was saved when it was cut.
    pub full_output_path: Option<String>,
    pub details: Value,
}

/// A command that could not be started: the shell that was tried, and what it said.
#[derive(Debug, thiserror::Error)]
#[error("could not start {}: {source}", program.display())]
pub struct SpawnError {
    pub program: PathBuf,
    pub source: std::io::Error,
}

/// A command that is running, and the guard for its process group.
///
/// The order of the two process fields is the whole of the story: a struct's fields drop in the
/// order they are written, and the guard has to run while the shell it names is still there to be
/// looked up. `child` carries `kill_on_drop`, which reaps the shell; on Windows the guard asks
/// `taskkill` to walk the shell's children, and a shell that is already gone has no children for
/// it to find. Unix does not care -- a process group outlives the process that named it -- but
/// one order is easier to hold in mind than two.
#[derive(Debug)]
pub struct Started {
    pub group: ProcessGroup,
    pub child: tokio::process::Child,
    /// The shell the command is under, for a message about it.
    pub program: PathBuf,
}

/// Start `command` the way the `bash` tool does: the same shell, the same non-interactive
/// environment, `env`'s working directory with its `shell_command_prefix` in front, a process
/// group of its own, no terminal, and pipes for its output.
///
/// This is public so that a command is started one way in this program. The rules it applies are
/// not decoration: a command with a terminal of its own can redraw over the interface, which is
/// what the non-interactive environment and the closed stdin are for (issue #1), and a command
/// killed without its process group leaves children behind holding ports and pipes. An extension
/// that runs something in the background should start it here rather than write those rules
/// again, somewhere else, a little differently.
///
/// `input` is written to standard input and the pipe closed, on a task of its own: a command that
/// reads none of it must not wedge the caller before its output is being read.
pub fn start_command(env: &ToolEnv, command: &str, input: Option<&str>) -> Result<Started, SpawnError> {
    let script = match &env.shell_command_prefix {
        Some(prefix) => format!("{prefix}\n{command}"),
        None => command.to_owned(),
    };
    let (program, flag) = shell();
    let mut process = tokio::process::Command::new(program);
    process
        .arg(flag)
        .arg(&script)
        .current_dir(&env.cwd)
        // A command that takes no input reads from the end of the world, never from the
        // terminal Tau is drawing in; `input` instead feeds it a closed pipe.
        .stdin(match input {
            Some(_) => Stdio::piped(),
            None => Stdio::null(),
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    set_non_interactive_env(&mut process);
    #[cfg(unix)]
    process.process_group(0);
    let mut child = process.spawn().map_err(|source| SpawnError { program: program.clone(), source })?;
    if let (Some(feed), Some(mut stdin)) = (input.map(str::to_owned), child.stdin.take()) {
        tokio::spawn(async move {
            let _ = stdin.write_all(feed.as_bytes()).await;
            let _ = stdin.flush().await;
            // Dropping `stdin` closes the pipe, which is the end-of-input the program waits for.
        });
    }
    let group = ProcessGroup { pid: child.id() };
    Ok(Started { group, child, program: program.clone() })
}

/// Run a shell command in the tool environment: the engine behind the `bash` tool and the
/// user's own `!command`.
///
/// `input` is written to the command's standard input and the input closed. With none, stdin is
/// `/dev/null` so a program that reads it sees the end at once rather than waiting on a terminal
/// Tau owns; set it to answer a prompt (a password on stdin, a `y` confirmation).
pub async fn run_command(env: &ToolEnv, command: &str, timeout: Option<f64>, input: Option<&str>, context: &ToolContext) -> Result<CommandRun, ToolError> {
    if context.is_cancelled() {
        return Err(ToolError::new("Command cancelled"));
    }
    let started = Instant::now();
    let Started { mut child, mut group, .. } = start_command(env, command, input).map_err(|error| ToolError::new(error.to_string()))?;
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();

    let deadline = timeout_after(timeout).map(|wait| started + wait);
    let mut output = Output::new();
    let mut stdout_buffer = vec![0u8; 16 * 1024];
    let mut stderr_buffer = vec![0u8; 16 * 1024];
    let mut status: Option<std::process::ExitStatus> = None;
    let mut drain_deadline: Option<Instant> = None;
    let (mut timed_out, mut cancelled) = (false, false);
    // `interval_at`, not `interval`: an interval is ready the first time it is asked, which would
    // publish an update for a command that finished in the time it takes to start one. Progress is
    // for the person who is still waiting.
    let first = tokio::time::Instant::now() + UPDATE_INTERVAL;
    // The silence timer is measured from `started`, the same instant the timeout and the elapsed
    // seconds are counted from, so "two seconds with nothing printed" means the same thing in all
    // three places.
    let silence_start = tokio::time::Instant::from_std(started) + SILENT_AFTER;
    let mut updates = tokio::time::interval_at(first, UPDATE_INTERVAL);
    updates.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut silence = tokio::time::interval_at(silence_start, SILENT_AFTER);
    silence.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    while !(status.is_some() && stdout.is_none() && stderr.is_none()) {
        tokio::select! {
            count = read_chunk(&mut stdout, &mut stdout_buffer) => {
                if count == 0 { stdout = None } else { output.push(&stdout_buffer[..count]).await }
            }
            count = read_chunk(&mut stderr, &mut stderr_buffer) => {
                if count == 0 { stderr = None } else { output.push(&stderr_buffer[..count]).await }
            }
            exited = child.wait(), if status.is_none() => {
                status = Some(exited.map_err(|error| ToolError::new(format!("Could not wait for the command: {error}")))?);
                drain_deadline = Some(Instant::now() + DRAIN_GRACE);
            }
            () = context.signal.cancelled(), if !cancelled && !timed_out && status.is_none() => {
                cancelled = true;
                group.kill(&mut child).await;
            }
            () = sleep_until(deadline), if !cancelled && !timed_out && status.is_none() => {
                timed_out = true;
                group.kill(&mut child).await;
            }
            () = sleep_until(drain_deadline) => break,
            // Only while the command is still running. After the shell has exited there is
            // nothing left to report early: the result that follows carries all of it, and an
            // update in between is an event the frontend draws for no reason.
            _ = updates.tick(), if output.changed && status.is_none() => {
                output.changed = false;
                let tail = output.tail(UPDATE_MAX_LINES, UPDATE_MAX_BYTES);
                context.update(AgentToolResult::text(tail.content));
            }
            // The condition is only ever about *now*: whether the command is still running and
            // whether it has printed. It must not include the elapsed time, because a branch
            // whose guard is false is not polled at all, and a timer that is not polled registers
            // no waker — so a tick that arrives a moment before the guard turns true is simply
            // lost, and nothing wakes the loop to notice it. That is how the first version of this
            // published no update for a silent command, some of the time.
            _ = silence.tick(), if status.is_none() && output.silent() => {
                // Nothing new to show, so the fact of waiting is what is shown. The seconds count
                // up, which is what tells a person the command is still being answered rather than
                // having stopped being heard from.
                context.update(AgentToolResult::text(format!("(no output after {}s; still running)", started.elapsed().as_secs())));
            }
        }
    }
    group.disarm();

    let truncation = output.tail(DEFAULT_MAX_OUTPUT_LINES, DEFAULT_MAX_OUTPUT_BYTES);
    let mut text = if truncation.content.is_empty() { "(no output)".to_owned() } else { truncation.content.clone() };
    let mut full_output_path = None;
    if truncation.truncated {
        full_output_path = output.finish_log().await.map(|path| path.display().to_string());
        let location = full_output_path.as_deref().unwrap_or("unavailable");
        let last = truncation.total_lines;
        let first = (last + 1).saturating_sub(truncation.output_lines);
        if truncation.last_line_partial {
            text.push_str(&format!("\n\n[Showing last {} of line {last}. Full output: {location}]", format_size(truncation.output_bytes)));
        } else if truncation.truncated_by == Some(TruncatedBy::Lines) {
            text.push_str(&format!("\n\n[Showing lines {first}-{last} of {last}. Full output: {location}]"));
        } else {
            text.push_str(&format!("\n\n[Showing lines {first}-{last} of {last} ({} limit). Full output: {location}]", format_size(DEFAULT_MAX_OUTPUT_BYTES)));
        }
    }

    let exit_code = status.and_then(|status| status.code());
    let failure = if timed_out {
        // The wait that fired, which is the clamped one, not the number that was asked for: a
        // model that asked for a year is told what it actually got.
        let waited = timeout_after(timeout).unwrap_or_default();
        Some(format!("Command timed out after {} seconds", seconds(waited.as_secs_f64())))
    } else if cancelled {
        Some("Command cancelled".to_owned())
    } else {
        match exit_code {
            Some(0) => None,
            Some(code) => Some(format!("Command exited with code {code}")),
            None => Some("Command was terminated by a signal".to_owned()),
        }
    };
    let details = json!({
        "command": command,
        "exitCode": exit_code,
        "timedOut": timed_out,
        "cancelled": cancelled,
        "durationSeconds": (started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0,
        "truncation": truncation,
        "fullOutputPath": full_output_path,
        "shellCommandPrefixApplied": env.shell_command_prefix.is_some(),
    });
    Ok(CommandRun { output: text, failure, exit_code, cancelled, timed_out, truncated: truncation.truncated, full_output_path, details })
}

async fn run(env: ToolEnv, arguments: BashArgs, context: ToolContext) -> Result<AgentToolResult, ToolError> {
    let run = run_command(&env, &arguments.command, arguments.timeout, arguments.input.as_deref(), &context).await?;
    match run.failure {
        None => Ok(AgentToolResult::text(run.output).with_details(run.details)),
        Some(failure) => Err(ToolError::new(format!("{}\n\n{failure}", run.output.trim_end())).with_details(run.details)),
    }
}

pub fn bash_tool(env: ToolEnv) -> AgentTool {
    AgentTool::typed(
        "bash",
        format!(
            "Execute a bash command in the current working directory. Returns stdout and stderr. Output is \
             truncated to last {DEFAULT_MAX_OUTPUT_LINES} lines or {}KB (whichever is hit first). If truncated, \
             full output is saved to a temp file. Optionally provide a timeout in seconds.",
            DEFAULT_MAX_OUTPUT_BYTES / 1024
        ),
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "minLength": 1, "description": "Bash command to execute"},
                "description": {
                    "type": "string",
                    "description": "Brief present-participle summary of the command's purpose, such as 'Running tests' or 'Validating and committing changes'",
                },
                "timeout": {"type": "number", "exclusiveMinimum": 0, "maximum": MAX_TIMEOUT.as_secs(), "description": "Timeout in seconds (optional, no default timeout)"},
                "input": {"type": "string", "description": "Text to send to the command's standard input, then close it. Use it to answer a prompt (a password, a y/n); omit it so the command cannot wait on the terminal."},
            },
            "required": ["command", "description"],
        }),
        move |arguments: BashArgs, context: ToolContext| run(env.clone(), arguments, context),
    )
    .with_prompt_snippet("Execute bash commands (ls, grep, find, etc.)")
    .with_prompt_guidelines(["When using bash, include a brief present-participle description of the command's purpose (for example, 'Running tests')."])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tau_ai::{CancellationToken, JsonObject};

    async fn call(tool: &AgentTool, arguments: serde_json::Value, context: ToolContext) -> Result<AgentToolResult, ToolError> {
        let arguments: JsonObject = arguments.as_object().cloned().unwrap();
        let checked = tool.check_arguments(&arguments).map_err(ToolError::new)?;
        tool.execute(checked, context).await
    }

    fn tool(directory: &std::path::Path) -> AgentTool {
        bash_tool(ToolEnv::new(directory))
    }

    fn context() -> ToolContext {
        ToolContext::new("call", CancellationToken::new())
    }

    #[tokio::test]
    async fn input_is_given_to_the_command_and_the_pipe_is_closed() {
        let directory = tempfile::tempdir().unwrap();
        let tool = tool(directory.path());
        // `cat` with no input and a closed pipe must return, not wait on a terminal.
        let result = call(&tool, json!({"command": "cat", "description": "Echoing", "input": "hello\nworld\n"}), context()).await.unwrap();
        assert_eq!(result.text_content(), "hello\nworld\n");
        // A command that reads a line answers from the input instead of blocking.
        let result =
            call(&tool, json!({"command": "read -r first; echo \"got: $first\"", "description": "Reading", "input": "secret\n"}), context()).await.unwrap();
        assert_eq!(result.text_content(), "got: secret\n");
    }

    #[tokio::test]
    async fn a_command_with_no_input_receives_the_end_instead_of_a_terminal() {
        let directory = tempfile::tempdir().unwrap();
        let tool = tool(directory.path());
        // stdin is /dev/null, so `read` fails at once rather than hanging on the TTY.
        let result =
            call(&tool, json!({"command": "if read -r x; then echo read-it; else echo no-input; fi", "description": "Probing"}), context()).await.unwrap();
        assert!(result.text_content().contains("no-input"), "{}", result.text_content());
    }

    #[tokio::test]
    async fn the_environment_defaults_to_not_taking_over_the_terminal() {
        let directory = tempfile::tempdir().unwrap();
        let tool = tool(directory.path());
        // GIT_TERMINAL_PROMPT and DEBIAN_FRONTEND are not part of a normal interactive shell's
        // environment, so they are reliably added (TERM/PAGER may already be set by the caller).
        let result = call(&tool, json!({"command": "echo [$GIT_TERMINAL_PROMPT][$DEBIAN_FRONTEND]", "description": "Checking"}), context()).await.unwrap();
        assert_eq!(result.text_content(), "[0][noninteractive]\n");
    }

    #[test]
    fn a_value_the_user_set_is_left_alone() {
        // A lookup that already has PAGER set must not be overwritten; the rest are added.
        let present = |key: &str| (key == "PAGER").then(|| std::ffi::OsString::from("existing"));
        let defaults = non_interactive_defaults(&present);
        assert!(!defaults.iter().any(|(key, _)| *key == "PAGER"), "PAGER must not be forced when the user set it");
        assert!(defaults.iter().any(|(key, _)| *key == "GIT_TERMINAL_PROMPT"), "the other defaults are still added");
    }

    #[tokio::test]
    async fn output_of_both_streams_is_returned_and_failures_are_errors_with_details() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("here.txt"), "").unwrap();
        let tool = tool(directory.path());
        let result = call(&tool, json!({"command": "ls; echo warn 1>&2", "description": "Listing"}), context()).await.unwrap();
        assert_eq!(result.text_content(), "here.txt\nwarn\n");
        assert_eq!(result.details["exitCode"], 0);

        let error = call(&tool, json!({"command": "echo before; exit 3", "description": "Failing"}), context()).await.unwrap_err();
        assert_eq!(error.message, "before\n\nCommand exited with code 3");
        assert_eq!(error.details["exitCode"], 3);
        let quiet = call(&tool, json!({"command": "true", "description": "Nothing"}), context()).await.unwrap();
        assert_eq!(quiet.text_content(), "(no output)");
        let error = call(&tool, json!({"command": "true"}), context()).await.unwrap_err();
        assert!(error.message.contains("description: missing required property"), "{}", error.message);
    }

    /// A `timeout` is a number the model chose, and `Duration::from_secs_f64` panics on a value
    /// too large to hold (Rust std) -- after the shell has already been started, so the panic
    /// also leaves a command running behind a tool call that never answers. The schema refuses
    /// one up front and says what to write instead; the conversion underneath does not care who
    /// forgot to check.
    #[tokio::test]
    async fn a_timeout_too_large_for_a_duration_is_refused_and_not_a_panic() {
        let directory = tempfile::tempdir().unwrap();
        let tool = tool(directory.path());
        for timeout in [1e300, f64::MAX, 1.8e19] {
            let error = call(&tool, json!({"command": "echo hi", "description": "Nothing", "timeout": timeout}), context()).await.unwrap_err();
            assert!(error.message.contains("timeout: must be at most 86400"), "{timeout:?}: {error:?}");
        }
        // Nothing was spawned for a value the schema refused, so there is no command left running
        // behind the answer.
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
        // A limit inside the range is honoured exactly as it was.
        let error = call(&tool, json!({"command": "sleep 30", "description": "Sleeping", "timeout": 1.5}), context()).await.unwrap_err();
        assert!(error.message.ends_with("Command timed out after 1.5 seconds"), "{error:?}");
    }

    #[test]
    fn a_wait_that_no_instant_can_hold_is_bounded_rather_than_a_panic() {
        // `run_command` is public: the user's own `!command` and extensions reach it with no
        // schema between their number and the arithmetic. None of them may panic.
        assert_eq!(timeout_after(None), None);
        assert_eq!(timeout_after(Some(1.5)), Some(Duration::from_secs_f64(1.5)));
        assert_eq!(timeout_after(Some(0.0)), Some(Duration::ZERO), "no time at all stops the command at once; it is not the same as no limit");
        assert_eq!(timeout_after(Some(-3.0)), None, "a negative is not a wait");
        assert_eq!(timeout_after(Some(f64::NAN)), None, "not a number is not a wait");
        assert_eq!(timeout_after(Some(f64::INFINITY)), None);
        assert_eq!(timeout_after(Some(1e300)), Some(MAX_TIMEOUT));
        for requested in [1e300, f64::MAX, 1.8e19] {
            // The thing that actually overflowed: an `Instant` plus a `Duration` too big for one.
            let wait = timeout_after(Some(requested)).expect("a positive number gives a wait");
            assert!(Instant::now().checked_add(wait).is_some(), "{requested:?} must not overflow an Instant");
        }
    }

    #[tokio::test]
    async fn a_timeout_kills_the_whole_process_group() {
        let directory = tempfile::tempdir().unwrap();
        let tool = tool(directory.path());
        let started = Instant::now();
        // The child writes six seconds in, and the timeout is set at 1.5. The old margin was
        // 1.5 s against 3 s, which a loaded runner ate: the timeout can only fire after the shell
        // has been started, and on a busy machine that gap is not 50 ms. Six seconds says nothing
        // about how fast the machine is and still proves the kill reached the child -- the file
        // would exist if it had not.
        let error =
            call(&tool, json!({"command": "echo start; (sleep 6; echo late > leaked.txt) & sleep 30", "description": "Sleeping", "timeout": 1.5}), context())
                .await
                .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(10));
        // Not `assert_eq!` on the whole message. Killing the group kills the background `sleep` too, and
        // if the shell is scheduled before it dies it notices the children went and prints a job
        // notification for each -- `/bin/bash: line 1: 4172 Killed: 9  sleep 6` -- which arrives on the
        // pipe and lands in the text between `start` and the timeout sentence. That is bash speaking,
        // not the tool, and whether it gets the chance to speak is a scheduling race: on a loaded macOS
        // runner this test failed for weeks while passing on a quiet machine and on Linux, where bash 5
        // does not report killed background jobs the same way. What the tool promises is the frame: the
        // output it captured, then the sentence saying why it stopped. The middle belongs to the shell.
        assert!(error.message.starts_with("start"), "{}", error.message);
        assert!(error.message.ends_with("Command timed out after 1.5 seconds"), "{}", error.message);
        assert_eq!(error.details["timedOut"], true);
        // On Unix the command is stopped by killing its process group, so nothing reports an exit
        // code. Windows has no process groups: the shell is killed and answers with a code, and the
        // tree under it is stopped by `taskkill /T` walking it instead. What the two have in common
        // -- and what the rest of this test is about -- is that what the shell started does not
        // outlive it, which is the promise `ProcessGroup` makes on both.
        #[cfg(unix)]
        assert!(error.details["exitCode"].is_null(), "{:?}", error.details);
        // That something does not happen can only be seen by letting its time pass -- longer than
        // the child's own wait, so the file is missing because of the kill and not because of luck.
        tokio::time::sleep(Duration::from_millis(7_000)).await;
        assert!(!directory.path().join("leaked.txt").exists(), "the background child was killed with the group");
    }

    // Job control and `/dev/null` redirection are shell features; the Windows path runs `cmd.exe`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_line_about_a_killed_process_does_not_hide_the_timeout() {
        // The failure above is a race, so the same message is provoked instead of waited for.
        //
        // The first attempt provoked it with job control — `(sleep 6) & kill -9 %1` — which makes macOS's
        // bash 3.2 print `Killed: 9` and Linux's bash 5 print nothing at all. That is the same
        // shell-version difference that made the original test flake, so a test built on it would flake
        // in the other direction. The line is written to stderr here instead: what is under test is the
        // tool's framing surviving text it did not write, and that does not need the shell's
        // cooperation. It does need stderr, because the tool merges the two streams into one text, and a
        // line that reads like a process dying is exactly the thing that might be mistaken for one.
        //
        // The promise: a line about a killed process must not be read as the command having ended. The
        // timeout still owns the last word, and `timedOut` is still true. A tool result that merely
        // looked like it finished is how a harness concludes a run completed when it was cut off.
        let directory = tempfile::tempdir().unwrap();
        let tool = tool(directory.path());
        let error = call(
            &tool,
            json!({"command": "echo start; echo '/bin/bash: line 1:  4172 Killed: 9               sleep 6' >&2; sleep 30", "description": "Noisy", "timeout": 1.5}),
            context(),
        )
        .await
        .unwrap_err();
        assert!(error.message.contains("Killed: 9"), "stderr reaches the same text as stdout: {error:?}");
        assert!(error.message.ends_with("Command timed out after 1.5 seconds"), "and the timeout still closes the message: {error:?}");
        assert_eq!(error.details["timedOut"], true);
    }

    #[tokio::test]
    async fn cancelling_stops_the_command_and_keeps_its_output() {
        let directory = tempfile::tempdir().unwrap();
        let tool = tool(directory.path());
        let signal = CancellationToken::new();
        let canceller = signal.clone();
        // Cancel once the command has been seen to work, however long it took to start.
        let context = ToolContext::new("c", signal).with_updates(move |partial| {
            if partial.text_content().contains("working") {
                canceller.cancel();
            }
        });
        let started = Instant::now();
        let error = call(&tool, json!({"command": "echo working; sleep 30", "description": "Working"}), context).await.unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(error.message, "working\n\nCommand cancelled");
        assert_eq!(error.details["cancelled"], true);
    }

    #[tokio::test]
    async fn progress_is_reported_while_the_command_runs() {
        let directory = tempfile::tempdir().unwrap();
        let tool = tool(directory.path());
        let updates = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&updates);
        let context = context().with_updates(move |partial| sink.lock().unwrap().push(partial.text_content()));
        let result = call(&tool, json!({"command": "echo one; sleep 0.6; echo two", "description": "Stepping"}), context).await.unwrap();
        assert_eq!(result.text_content(), "one\ntwo\n");
        let updates = updates.lock().unwrap();
        assert!(updates.iter().any(|update| update == "one\n"), "an update arrived before the command finished: {updates:?}");
    }

    #[tokio::test]
    async fn a_command_that_says_nothing_says_that_it_is_saying_nothing() {
        // The screen otherwise shows nothing at all, which looks exactly like a hang.
        let directory = tempfile::tempdir().unwrap();
        let tool = tool(directory.path());
        let updates = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&updates);
        let context = context().with_updates(move |partial| sink.lock().unwrap().push(partial.text_content()));
        // Comfortably longer than the two seconds, because a loaded machine is allowed to be
        // slow to notice: the first version used 2.6 and failed when the tick landed after the
        // command had already exited.
        let result = call(&tool, json!({"command": "sleep 4.5", "description": "Waiting"}), context).await.unwrap();
        assert_eq!(result.text_content(), "(no output)");

        let updates = updates.lock().unwrap();
        let silent: Vec<&String> = updates.iter().filter(|update| update.contains("no output after")).collect();
        assert!(!silent.is_empty(), "a silent command published no waiting: {updates:?}");
        assert!(silent[0].contains("still running"), "{}", silent[0]);
        // The seconds count up, which is the whole point: the same sentence twice in a row would
        // say as little as saying nothing.
        let waited = |said: &str| said.split(' ').nth(3).unwrap_or("").trim_end_matches(';').to_owned();
        assert_eq!(waited(silent[0]), "2s", "{}", silent[0]);
        if silent.len() > 1 {
            assert_ne!(waited(silent[0]), waited(silent[silent.len() - 1]), "the wait did not move: {silent:?}");
        }
    }

    #[tokio::test]
    async fn a_command_that_prints_is_not_told_to_print() {
        let directory = tempfile::tempdir().unwrap();
        let tool = tool(directory.path());
        let updates = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&updates);
        let context = context().with_updates(move |partial| sink.lock().unwrap().push(partial.text_content()));
        call(&tool, json!({"command": "echo one; sleep 2.4; echo two", "description": "Talking"}), context).await.unwrap();

        let updates = updates.lock().unwrap();
        assert!(updates.iter().any(|update| update == "one\n"), "the output itself was not reported: {updates:?}");
        assert!(!updates.iter().any(|update| update.contains("no output after")), "a talking command was told it was silent: {updates:?}");
    }

    #[tokio::test]
    async fn a_quick_command_reports_nothing_on_the_way() {
        // The common case is one command and one answer. An update is for a person who is
        // watching; nobody watches a command that finished before the screen could show it.
        // (Getting here meant moving the "still running" sentence off the branch that published
        // the tail of a command that had already exited, which is the same event for no reason.)
        let directory = tempfile::tempdir().unwrap();
        let tool = tool(directory.path());
        let updates = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&updates);
        let context = context().with_updates(move |partial| sink.lock().unwrap().push(partial.text_content()));
        call(&tool, json!({"command": "echo quick", "description": "Fast"}), context).await.unwrap();
        assert!(updates.lock().unwrap().is_empty(), "a command that finished in a moment still sent updates");
    }

    #[tokio::test]
    async fn long_output_keeps_its_tail_and_saves_everything_to_a_log() {
        let directory = tempfile::tempdir().unwrap();
        let tool = tool(directory.path());
        let result = call(&tool, json!({"command": "seq 1 30000", "description": "Counting"}), context()).await.unwrap();
        let text = result.text_content();
        let path = result.details["fullOutputPath"].as_str().unwrap().to_owned();
        assert!(text.contains("\n30000\n\n[Showing lines 28001-30000 of 30000. Full output: "), "{}", &text[text.len() - 160..]);
        assert_eq!(result.details["truncation"]["totalLines"], 30000);
        let log = std::fs::read_to_string(&path).unwrap();
        assert!(log.starts_with("1\n2\n") && log.ends_with("29999\n30000\n"));
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn the_shell_prefix_runs_before_every_command() {
        let directory = tempfile::tempdir().unwrap();
        let env = ToolEnv::new(directory.path()).with_shell_command_prefix(Some("greet() { echo \"hello $1\"; }".into()));
        let result = call(&bash_tool(env), json!({"command": "greet tau", "description": "Greeting"}), context()).await.unwrap();
        assert_eq!(result.text_content(), "hello tau\n");
        assert_eq!(result.details["shellCommandPrefixApplied"], true);
    }

    #[test]
    fn terminal_control_sequences_and_overwritten_lines_are_cleaned() {
        assert_eq!(clean_output("\u{1b}[1;32mgreen\u{1b}[0m plain"), "green plain");
        assert_eq!(clean_output("\u{1b}]0;title\u{7}text"), "text");
        assert_eq!(clean_output("10%\r50%\r100%\ndone\r\n"), "100%\ndone\n");
        assert_eq!(clean_output("tab\there\u{8}"), "tab\there");
        assert_eq!(seconds(0.3), "0.3");
        assert_eq!(seconds(30.0), "30");
    }
}
