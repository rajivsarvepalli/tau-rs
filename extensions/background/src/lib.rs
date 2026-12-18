//! Background commands: start something that keeps running, read it later, stop it when done.
//!
//! The `bash` tool waits. That is right for `cargo build` and wrong for a dev server, a
//! watch-mode test run, or a long training job: the command does not finish, so the tool call
//! does not, so the run sits there and the model can do nothing until the command is interrupted
//! — which kills it.
//!
//! This extension adds five tools for the commands that outlive the question:
//!
//! | Tool | Does |
//! |---|---|
//! | `bg_start` | Starts a command and answers at once with an id. |
//! | `bg_output` | What it has printed, numbered from the start, like `read`. Without an offset it continues where the last answer left off. |
//! | `bg_wait` | Waits for it to end, up to a limit, and says what it ended with. |
//! | `bg_stop` | Stops it: the whole process group, not just the shell. |
//! | `bg_list` | What is running, and what ended. |
//!
//! Commands are started through `tau_coding::tools::bash::start_command`, so they get the same
//! shell, the same non-interactive environment, and the same process-group handling as `bash`
//! itself: a background command cannot redraw over the terminal the interface is drawing in, and
//! `bg_stop` leaves nothing behind holding a port. Output goes to a log file under
//! `~/.tau/background/` as well as to memory, so a command that prints a great deal loses
//! nothing — memory holds a window, the file holds everything.
//!
//! A command is stopped when the session closes: an extension that leaves a server running after
//! its session is gone has leaked a process into the user's machine. Between turns it is left
//! alone, which is the point of it.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::Deserialize;
use tau_ai::CancellationToken;
use tau_coding::extensions::prelude::*;
use tau_coding::tools::ToolEnv;
use tau_coding::tools::bash::{Started, start_command};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;

/// Lines of output kept in memory for one command. Everything is in the log file; the window is
/// what a tool call returns without reading a file.
const WINDOW_LINES: usize = 2_000;
/// Bytes of output kept in memory, so one enormous line cannot push the window out by itself.
const WINDOW_BYTES: usize = 256 * 1024;
/// The default and the most lines one answer carries.
const DEFAULT_LIMIT_LINES: usize = 200;
const MAX_LIMIT_LINES: usize = 2_000;
/// How long `bg_wait` waits when not told, the most it may be asked to, and how long `bg_stop`
/// gives a command to notice before the answer says it is still going.
const DEFAULT_WAIT_SECONDS: f64 = 30.0;
const MAX_WAIT_SECONDS: f64 = 600.0;
const STOP_GRACE: Duration = Duration::from_secs(5);
/// How long a first read waits for a command to start printing. Long enough for a shell to be
/// forked and echo one line; short enough that a silent command is not a hang.
const FIRST_OUTPUT_GRACE: Duration = Duration::from_millis(400);
/// Commands one session may have going at once.
const MAX_RUNNING: usize = 16;
/// A line of output longer than this is cut in the answer, and the cut is named.
const MAX_LINE_CHARS: usize = 500;

/// How a command ended.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Ended {
    /// The exit code, or `None` when a signal or `bg_stop` ended it.
    pub code: Option<i32>,
    pub signal: Option<i32>,
    /// Whether `bg_stop` asked for it, rather than the command finishing on its own.
    pub stopped: bool,
    pub seconds: f64,
}

impl Ended {
    fn words(&self) -> String {
        match (self.stopped, self.code, self.signal) {
            (true, _, _) => format!("stopped after {}", seconds(self.seconds)),
            (_, Some(0), _) => format!("ended cleanly in {}", seconds(self.seconds)),
            (_, Some(code), _) => format!("exited with code {code} after {}", seconds(self.seconds)),
            (_, _, Some(signal)) => format!("killed by signal {signal} after {}", seconds(self.seconds)),
            (false, None, None) => "ended".to_owned(),
        }
    }
}

fn seconds(value: f64) -> String {
    if value < 10.0 { format!("{value:.1} seconds") } else { format!("{value:.0} seconds") }
}

/// What one command is, and what it has said.
struct Background {
    id: u64,
    command: String,
    description: Option<String>,
    started: Instant,
    /// Where everything it printed went. A path a person can `tail -f`.
    log: PathBuf,
    state: Mutex<State>,
    /// Signalled when the process is gone, so a `bg_wait` wakes instead of timing out.
    finished: tokio::sync::Notify,
    /// Signalled when the last of its output has been read, which is *after* `finished` and can be
    /// much later. The two are separate because they answer different questions: whether the command
    /// is still running, and whether everything it printed has been seen.
    drained: tokio::sync::Notify,
    /// Cancelling this stops the command.
    stop: CancellationToken,
}

/// The mutable part of one command: its output window, its read cursor, and how it ended.
struct State {
    lines: Vec<(usize, String)>,
    /// The line number of `lines[0]`, counting from 1.
    first: usize,
    /// How many lines the command has printed in total.
    total: usize,
    /// The line the next answer starts at when no offset is given.
    cursor: usize,
    /// The part of a line that has no newline yet, per stream.
    stdout_tail: Vec<u8>,
    stderr_tail: Vec<u8>,
    ended: Option<Ended>,
    /// Whether the command has ended *and* its last output has been read. Nothing is reported as
    /// finished until this is true, so "ended cleanly" cannot arrive without the lines before it.
    complete: bool,
    log: tokio::fs::File,
}

/// Which stream an output chunk came from. Stderr lines are marked, so a model reading one
/// answer cannot tell a warning from a log line except by its prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stream {
    Out,
    Err,
}

impl State {
    async fn push(&mut self, stream: Stream, bytes: &[u8]) {
        let partial = match stream {
            Stream::Out => &mut self.stdout_tail,
            Stream::Err => &mut self.stderr_tail,
        };
        partial.extend_from_slice(bytes);
        // A line is a line when its newline arrives; the rest waits for the next chunk. The
        // whole lines are collected first, because the loop holds the tail of this stream.
        let mut complete: Vec<String> = Vec::new();
        while let Some(index) = partial.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = partial.drain(..=index).collect();
            complete.push(String::from_utf8_lossy(&line[..line.len() - 1]).trim_end_matches('\r').to_owned());
        }
        for text in complete {
            self.add(stream, text);
        }
        // A log write that fails loses the file, not the answer: the window keeps the output
        // either way, and the command is not stopped because a disk is full.
        let _ = self.log.write_all(bytes).await;
    }

    fn add(&mut self, stream: Stream, text: String) {
        self.total += 1;
        let text = match stream {
            Stream::Out => text,
            Stream::Err if text.is_empty() => text,
            Stream::Err => format!("[err] {text}"),
        };
        self.lines.push((self.total, text));
        // Keep the window within both bounds. `first` keeps counting, so a line number a previous
        // answer named still means the same line, and the answer can say where the rest is.
        while self.lines.len() > WINDOW_LINES || self.lines.iter().map(|(_, text)| text.len() + 1).sum::<usize>() > WINDOW_BYTES {
            if let Some((dropped, _)) = self.lines.first() {
                self.first = dropped + 1;
            }
            self.lines.remove(0);
        }
    }

    /// The last bytes of a stream, with no newline after them. They are a line as soon as the
    /// command ends.
    fn flush_tails(&mut self) {
        for stream in [Stream::Out, Stream::Err] {
            let tail = match stream {
                Stream::Out => std::mem::take(&mut self.stdout_tail),
                Stream::Err => std::mem::take(&mut self.stderr_tail),
            };
            if !tail.is_empty() {
                self.add(stream, String::from_utf8_lossy(&tail).to_string());
            }
        }
    }
}

/// What `bg_output` and `bg_wait` answer with.
struct Snapshot {
    lines: Vec<(usize, String)>,
    total: usize,
    first: usize,
    ended: Option<Ended>,
    /// Where the next answer would start, when no offset is given.
    cursor: usize,
    /// Whether the last of the output has been read. The command can be gone with a line still in
    /// its pipe, and several of the claims an answer makes are only true after the pipe closes.
    complete: bool,
}

impl Background {
    async fn running(&self) -> bool {
        self.state.lock().await.ended.is_none()
    }

    /// Wait a moment for the command to print its *first* line, and no longer than that.
    ///
    /// `bg_start` returns as soon as the process is spawned, so a read asked for immediately can
    /// arrive before the shell has run at all. "(no output yet)" is then a true sentence about
    /// microsecond timing and a misleading one about the command: a model that starts a dev server,
    /// reads, and is told it has printed nothing may well go on to conclude it did not start.
    ///
    /// Only the first line is waited for, only while nothing has been seen and the command is
    /// alive, and only up to a short grace. A read of a command that has printed twelve lines
    /// answers at once; a read of one that will never print costs the grace and says so.
    async fn wait_for_first_output(&self, grace: Duration) {
        if self.state.try_lock().is_ok_and(|state| state.total > 0 || state.ended.is_some()) {
            return;
        }
        let deadline = tokio::time::Instant::now() + grace;
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let seen = self.state.lock().await;
            if seen.total > 0 || seen.ended.is_some() {
                return;
            }
        }
    }

    /// Wait until the command's output is complete: its own answer once the process and its pipes
    /// are done, or the wait limit if a pipe never closes.
    ///
    /// This exists because a process ending and its last lines arriving are two different moments.
    /// Without it, `bg_wait` woke the instant the process exited and answered from a log that had not
    /// yet taken the last write -- so a command that printed five lines reported that it had printed
    /// three and ended cleanly, and the two lines were never in any answer. It passed on a quick
    /// machine and failed on a loaded one, on all three systems at once, which is what a race looks
    /// like rather than what a bug looks like.
    ///
    /// The wait is bounded by the same grace the supervisor uses for its own drain, and a limit given
    /// to `bg_wait` is honoured rather than swallowed: the promise that a wait comes back when told
    /// to matters more than the few lines a stuck pipe is holding.
    async fn settled(&self, limit: Duration) -> bool {
        // The notify is armed *before* the state is read. Otherwise a drain that lands between the
        // check and the waiting is missed, and the caller sleeps for the whole of its limit.
        let mut settled = Box::pin(self.drained.notified());
        settled.as_mut().enable();
        if self.state.try_lock().is_ok_and(|state| state.complete) {
            return true;
        }
        tokio::time::timeout(limit, settled).await.is_ok()
    }

    /// The lines a call asks for. `offset` of `None` continues from the cursor.
    async fn snapshot(&self, offset: Option<usize>, limit: usize) -> Snapshot {
        let mut state = self.state.lock().await;
        let from = offset.unwrap_or(state.cursor).max(1);
        let lines: Vec<(usize, String)> = state.lines.iter().filter(|(number, _)| *number >= from).take(limit).cloned().collect();
        let cursor = lines.last().map(|(number, _)| number + 1).unwrap_or(from);
        if offset.is_none() {
            state.cursor = cursor;
        }
        // The end is only reported once the output is complete. A process can exit with a line still
        // in its pipe, and a reader that is told "ended cleanly" while the last lines are missing
        // believes it has seen all of the output -- which is worse than being told the truth a moment
        // later. `complete` is the second condition for exactly this reason.
        Snapshot { lines, total: state.total, first: state.first, ended: state.ended.clone(), cursor, complete: state.complete }
    }

    fn end(&self) -> Option<Ended> {
        // The state lock is held only by short sections; `try_lock` reads it without waiting
        // behind a chunk of output.
        self.state.try_lock().ok().and_then(|state| state.ended.clone())
    }

    /// The answer, in the shape `read` uses: numbered lines, then what was left out.
    fn text(&self, snapshot: &Snapshot, running: bool) -> String {
        let mut out = String::new();
        for (number, text) in &snapshot.lines {
            let shown = shown_line(text);
            out.push_str(&format!("{number}: {shown}\n"));
        }
        if snapshot.lines.is_empty() {
            // "Nothing yet", "nothing new", and "nothing you have not already been shown" are
            // three different answers, and a model that gets the wrong one of them draws the
            // wrong conclusion about the command.
            let nothing = match (running, snapshot.total) {
                (true, 0) => "(no output yet)".to_owned(),
                (true, _) => "(no new output)".to_owned(),
                (false, 0) if snapshot.complete => "(the command printed nothing)".to_owned(),
                (false, 0) => "(no output read yet; the command ended a moment ago and its output is still arriving)".to_owned(),
                // Only once the pipe has closed may an answer promise that what was read is all there
                // was. A stopped command can leave a child holding the pipe for seconds, and a reader
                // told "everything has been read" does not ask again.
                (false, total) if !snapshot.complete => {
                    format!("(nothing after line {total} so far; the command ended and the last of its output is still being read. Ask again in a moment.)")
                }
                (false, total) => format!("(nothing after line {total}: everything it printed has been read. Ask with offset 1 to read it again.)"),
            };
            out.push_str(&nothing);
            out.push('\n');
        }
        let last = snapshot.lines.last().map(|(number, _)| *number);
        let state = match &snapshot.ended {
            Some(ended) if snapshot.complete => ended.words(),
            // The command is gone and is said to be gone; what is qualified is whether the answer has
            // all of it. Hiding the ending instead makes a stopped command look still running.
            Some(ended) => format!("{}; the last of its output is still being read", ended.words().trim_end_matches('.')),
            None => format!("running for {}", seconds(self.started.elapsed().as_secs_f64())),
        };
        let mut notes = vec![format!("{}: {state}.", self.describe())];
        if snapshot.first > 1 {
            notes.push(format!("Lines 1 to {} are out of the window; the whole output is in {}.", snapshot.first - 1, self.log.display()));
        }
        if let Some(last) = last
            && last < snapshot.total
        {
            notes.push(format!(
                "{} more line{} after line {last}; ask for them with offset {}.",
                snapshot.total - last,
                plural(snapshot.total - last),
                last + 1
            ));
        }
        format!("{}\n{}", out, notes.join("\n"))
    }

    /// What the caller said it was for, or the command itself.
    fn label(&self) -> String {
        collapse(self.description.as_deref().unwrap_or(&self.command))
    }

    fn describe(&self) -> String {
        format!("`bg{}` {}", self.id, self.label())
    }

    fn details(&self, snapshot: &Snapshot, running: bool) -> Value {
        json!({
            "id": self.id,
            "command": self.command,
            "description": self.description,
            "log": self.log.display().to_string(),
            "running": running,
            "seconds": self.started.elapsed().as_secs_f64(),
            "totalLines": snapshot.total,
            "firstKeptLine": snapshot.first,
            "nextOffset": snapshot.cursor,
            "ended": snapshot.ended,
            "lines": snapshot.lines.iter().map(|(number, text)| json!({"line": number, "text": text})).collect::<Vec<_>>(),
        })
    }
}

/// A line as it is shown: cut when it goes on forever.
fn shown_line(line: &str) -> String {
    let mut out = String::new();
    let mut cut = false;
    for ch in line.chars() {
        if out.chars().count() >= MAX_LINE_CHARS {
            cut = true;
            break;
        }
        out.push(if ch == '\t' { ' ' } else { ch });
    }
    if cut {
        out.push('…');
    }
    out
}

/// One line of text, whatever the command put in it.
fn collapse(text: &str) -> String {
    let one = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() > 80 { format!("{}…", one.chars().take(80).collect::<String>()) } else { one }
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

/// The background commands of one session.
struct Registry {
    commands: Mutex<HashMap<u64, Arc<Background>>>,
    next: AtomicU64,
}

impl Default for Registry {
    fn default() -> Self {
        // The first command of a session is `bg1`. A number a model has to type is not the place
        // to start counting from zero.
        Self { commands: Mutex::new(HashMap::new()), next: AtomicU64::new(1) }
    }
}

impl Registry {
    fn id(&self) -> u64 {
        self.next.fetch_add(1, Ordering::SeqCst)
    }

    async fn running_count(&self) -> usize {
        let commands = self.commands.lock().await;
        let mut running = 0;
        for command in commands.values() {
            if command.running().await {
                running += 1;
            }
        }
        running
    }

    /// Stop everything this session started.
    async fn stop_all(&self) {
        let commands: Vec<Arc<Background>> = self.commands.lock().await.values().cloned().collect();
        for command in commands {
            command.stop.cancel();
        }
    }
}

async fn lookup(registry: &Registry, id: u64) -> Result<Arc<Background>, ToolError> {
    registry
        .commands
        .lock()
        .await
        .get(&id)
        .cloned()
        .ok_or_else(|| ToolError::new(format!("No background command with the id {id}. bg_list names what this session has started.")))
}

/// Start the command, copy its output, and record how it ended. This task outlives the tool call
/// that started it: it ends when the command does, or when `stop` is cancelled.
async fn supervise(background: Arc<Background>, env: ToolEnv, input: Option<String>) {
    let Started { mut child, mut group, .. } = match start_command(&env, &background.command, input.as_deref()) {
        Ok(started) => started,
        Err(error) => {
            let mut state = background.state.lock().await;
            state.add(Stream::Err, format!("{error}"));
            state.ended = Some(Ended { code: None, signal: None, stopped: false, seconds: background.started.elapsed().as_secs_f64() });
            // There is no process and no pipe, so the answer is as complete as it will ever be.
            state.complete = true;
            drop(state);
            background.finished.notify_waiters();
            background.drained.notify_waiters();
            return;
        }
    };
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));

    // Both streams are read while the process runs, into the same window and the same log file,
    // so their order in it is the order they arrived in.
    let out = tokio::spawn(pump(Stream::Out, stdout, Arc::clone(&background)));
    let err = tokio::spawn(pump(Stream::Err, stderr, Arc::clone(&background)));

    let status = tokio::select! {
        waited = child.wait() => waited.ok(),
        () = background.stop.cancelled() => {
            // The group, not only the child: the shell forks, and a server's children keep the
            // port otherwise.
            group.kill(&mut child).await;
            stopped.store(true, Ordering::SeqCst);
            child.wait().await.ok()
        }
    };
    group.disarm();

    // The command is gone: say so at once. A grandchild that inherited the pipes can keep a
    // reader open for a long time, and a command that has exited must not go on being reported
    // as running because of it.
    let mut state = background.state.lock().await;
    state.ended = Some(Ended {
        code: status.and_then(|status| status.code()),
        signal: signal_of(&status),
        stopped: stopped.load(Ordering::SeqCst),
        seconds: background.started.elapsed().as_secs_f64(),
    });
    drop(state);
    background.finished.notify_waiters();

    // What is still in the pipes drains in, within a grace; then the last part line becomes a
    // line and the log is closed.
    let _ = tokio::time::timeout(STOP_GRACE, async {
        let _ = out.await;
        let _ = err.await;
    })
    .await;
    let mut state = background.state.lock().await;
    state.flush_tails();
    let _ = state.log.flush().await;
    // After the flush, so that a waiter woken by this sees the whole file as well as the whole
    // window. A pipe a grandchild still holds ends here too: the command is gone and its output is
    // what it is, and saying so is better than waiting for a reader that will never close.
    state.complete = true;
    drop(state);
    background.drained.notify_waiters();
}

/// Copy one stream into the window and the log until it ends.
async fn pump<R>(stream: Stream, reader: Option<R>, background: Arc<Background>)
where
    R: AsyncReadExt + Unpin + Send + 'static,
{
    let Some(mut reader) = reader else { return };
    let mut buffer = vec![0u8; 16 * 1024];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => return,
            Ok(count) => background.state.lock().await.push(stream, &buffer[..count]).await,
        }
    }
}

#[cfg(unix)]
fn signal_of(status: &Option<std::process::ExitStatus>) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.as_ref().and_then(|status| status.signal())
}

#[cfg(not(unix))]
fn signal_of(_status: &Option<std::process::ExitStatus>) -> Option<i32> {
    None
}

/// The extension. One registry per session, so two sessions in one program do not share commands.
struct BackgroundExtension {
    registry: Arc<Registry>,
}

impl Extension for BackgroundExtension {
    fn name(&self) -> &str {
        "background"
    }

    fn register(&self, api: &mut ExtensionApi<'_>) {
        let env = ToolEnv::new(api.cwd());
        let logs = api.paths().home.join("background");
        let registry = Arc::clone(&self.registry);

        let start_env = env.clone();
        let start_registry = Arc::clone(&registry);
        let start_logs = logs.clone();
        api.register_tool(
            AgentTool::typed(
                "bg_start",
                "Start a shell command that keeps running — a dev server, a watch-mode test run, a \
                 long build — and answer at once with an id instead of waiting for it. Read it with \
                 bg_output, wait for it with bg_wait, stop it with bg_stop. It runs in the working \
                 directory with the same environment as bash, so it has no terminal of its own.",
                json!({
                    "type": "object",
                    "properties": {
                        "command": {"type": "string", "description": "The command to run."},
                        "description": {"type": "string", "description": "A few words on what it is for."},
                        "input": {"type": "string", "description": "Text sent to its standard input, then the input is closed."},
                    },
                    "required": ["command"],
                }),
                move |arguments: StartArgs, _context: ToolContext| {
                    let env = start_env.clone();
                    let registry = Arc::clone(&start_registry);
                    let logs = start_logs.clone();
                    async move {
                        if arguments.command.trim().is_empty() {
                            return Err(ToolError::new("Give a command to run."));
                        }
                        if registry.running_count().await >= MAX_RUNNING {
                            return Err(ToolError::new(format!(
                                "{MAX_RUNNING} commands are already running in the background. Stop one with bg_stop, then start this one."
                            )));
                        }
                        let id = registry.id();
                        let log = logs.join(format!("bg{id}.log"));
                        tokio::fs::create_dir_all(&logs).await.map_err(|error| ToolError::new(format!("could not make {}: {error}", logs.display())))?;
                        let file =
                            tokio::fs::File::create(&log).await.map_err(|error| ToolError::new(format!("could not write {}: {error}", log.display())))?;
                        let background = Arc::new(Background {
                            id,
                            command: arguments.command.clone(),
                            description: arguments.description.clone(),
                            started: Instant::now(),
                            log,
                            stop: CancellationToken::new(),
                            finished: tokio::sync::Notify::new(),
                            drained: tokio::sync::Notify::new(),
                            state: Mutex::new(State {
                                lines: Vec::new(),
                                first: 1,
                                total: 0,
                                cursor: 1,
                                stdout_tail: Vec::new(),
                                stderr_tail: Vec::new(),
                                ended: None,
                                complete: false,
                                log: file,
                            }),
                        });
                        registry.commands.lock().await.insert(id, Arc::clone(&background));
                        tokio::spawn(supervise(background, env, arguments.input.clone()));
                        Ok(AgentToolResult::text(format!(
                            "Started `bg{id}`. Read it with bg_output, wait for it with bg_wait, stop it with bg_stop. All of its output is also being \
                             written to {}.",
                            logs.join(format!("bg{id}.log")).display()
                        ))
                        .with_details(json!({"id": id, "log": logs.join(format!("bg{id}.log")).display().to_string()})))
                    }
                },
            )
            .with_prompt_snippet("Start a command that keeps running, and read or stop it later by its id."),
        );

        let output_registry = Arc::clone(&registry);
        api.register_tool(
            AgentTool::typed(
                "bg_output",
                "What a background command has printed, numbered from the start of its output like \
                 read. Without an offset it continues where the last answer for it left off, so \
                 repeated calls do not repeat lines. A first read waits briefly for the command to \
                 start printing.",
                json!({
                    "type": "object",
                    "properties": {
                        "id": {"type": "integer", "minimum": 1, "description": "The id bg_start answered with."},
                        "offset": {"type": "integer", "minimum": 1, "description": "The line to start at, counting from 1. Default: where the last answer left off."},
                        "limit": {"type": "integer", "minimum": 1, "maximum": 2000, "description": "The most lines to return. Default 200."},
                    },
                    "required": ["id"],
                }),
                move |arguments: OutputArgs, _context: ToolContext| {
                    let registry = Arc::clone(&output_registry);
                    async move {
                        let background = lookup(&registry, arguments.id).await?;
                        let limit = arguments.limit.unwrap_or(DEFAULT_LIMIT_LINES).clamp(1, MAX_LIMIT_LINES);
                        background.wait_for_first_output(FIRST_OUTPUT_GRACE).await;
                        let snapshot = background.snapshot(arguments.offset, limit).await;
                        let running = background.running().await;
                        Ok(AgentToolResult::text(background.text(&snapshot, running)).with_details(background.details(&snapshot, running)))
                    }
                },
            )
            .with_prompt_snippet("Read what a background command has printed, by line number."),
        );

        let wait_registry = Arc::clone(&registry);
        api.register_tool(
            AgentTool::typed(
                "bg_wait",
                "Wait for a background command to end, up to a limit in seconds, and say what it \
                 ended with. A command still running when the wait runs out is left running.",
                json!({
                    "type": "object",
                    "properties": {
                        "id": {"type": "integer", "minimum": 1, "description": "The id bg_start answered with."},
                        "seconds": {"type": "number", "minimum": 0, "maximum": 600, "description": "How long to wait. Default 30."},
                    },
                    "required": ["id"],
                }),
                move |arguments: WaitArgs, context: ToolContext| {
                    let registry = Arc::clone(&wait_registry);
                    async move {
                        let background = lookup(&registry, arguments.id).await?;
                        let limit = arguments.seconds.unwrap_or(DEFAULT_WAIT_SECONDS).clamp(0.0, MAX_WAIT_SECONDS);
                        // Three ways the wait ends: the command did, the wait ran out, or the run
                        // was interrupted. The last two leave the command alone.
                        let woke = tokio::select! {
                            _ = background.finished.notified() => true,
                            _ = tokio::time::sleep(Duration::from_secs_f64(limit)) => false,
                            _ = context.signal.cancelled() => false,
                        };
                        // The process being gone is half of an ending. Waiting for the rest is what
                        // keeps the last lines of output out of the next read's blind spot; if the
                        // pipe will not close, the answer is the same one as before this existed.
                        if woke {
                            background.settled(Duration::from_secs_f64(limit)).await;
                        }
                        let snapshot = background.snapshot(None, MAX_LIMIT_LINES).await;
                        let running = background.running().await;
                        let mut text = background.text(&snapshot, running);
                        if running {
                            text.push_str(if woke { " It ended while the answer was being made." } else { " It is still running; the wait ran out." });
                        }
                        Ok(AgentToolResult::text(text).with_details(background.details(&snapshot, running)))
                    }
                },
            )
            .with_prompt_snippet("Wait for a background command to finish, up to a limit."),
        );

        let stop_registry = Arc::clone(&registry);
        api.register_tool(
            AgentTool::typed(
                "bg_stop",
                "Stop a background command, or every one of them with all. It kills the whole \
                 process group, so what the command started goes with it and nothing is left \
                 holding a port.",
                json!({
                    "type": "object",
                    "properties": {
                        "id": {"type": "integer", "minimum": 1, "description": "The id bg_start answered with. Omit it with all."},
                        "all": {"type": "boolean", "description": "Stop every command still running."},
                    },
                }),
                move |arguments: StopArgs, _context: ToolContext| {
                    let registry = Arc::clone(&stop_registry);
                    async move {
                        if arguments.all {
                            registry.stop_all().await;
                            return Ok(AgentToolResult::text("Asked every background command to stop. bg_list says what is left."));
                        }
                        let id = arguments.id.ok_or_else(|| ToolError::new("Give the id of the command to stop, or all."))?;
                        let background = lookup(&registry, id).await?;
                        if !background.running().await {
                            return Ok(AgentToolResult::text(format!("`bg{}` had already ended.", background.id)));
                        }
                        background.stop.cancel();
                        // Wait for it to be noticed, so the answer says what happened rather than
                        // what was asked for.
                        let _ = tokio::time::timeout(STOP_GRACE, background.finished.notified()).await;
                        let snapshot = background.snapshot(None, DEFAULT_LIMIT_LINES).await;
                        let running = background.running().await;
                        Ok(AgentToolResult::text(background.text(&snapshot, running)).with_details(background.details(&snapshot, running)))
                    }
                },
            )
            .with_prompt_snippet("Stop a background command and everything it started."),
        );

        let list_registry = registry;
        api.register_tool(
            AgentTool::new(
                "bg_list",
                "The background commands of this session: what each is, whether it is still running, \
                 and what it ended with.",
                json!({"type": "object", "properties": {}}),
                move |_arguments: JsonObject, _context: ToolContext| {
                    let registry = Arc::clone(&list_registry);
                    async move {
                        let mut commands: Vec<Arc<Background>> = {
                            let mut commands: Vec<Arc<Background>> = registry.commands.lock().await.values().cloned().collect();
                            commands.sort_by_key(|background| background.id);
                            commands
                        };
                        if commands.is_empty() {
                            return Ok(AgentToolResult::text("Nothing has been started in the background by this session."));
                        }
                        let mut running = 0usize;
                        let mut lines = Vec::new();
                        while let Some(background) = commands.pop() {
                            let is_running = background.running().await;
                            if is_running {
                                running += 1;
                            }
                            let state = match background.end() {
                                Some(ended) => ended.words(),
                                None => format!("running for {}", seconds(background.started.elapsed().as_secs_f64())),
                            };
                            lines.push(format!("bg{}: {state} — {}", background.id, background.label()));
                        }
                        Ok(AgentToolResult::text(format!("{} of {} still running.\n{}", running, lines.len(), lines.join("\n"))))
                    }
                },
            )
            .with_prompt_snippet("List this session's background commands."),
        );

        api.add_prompt_guideline(
            "A command that does not finish on its own goes in the background with bg_start, and is stopped with bg_stop when it is no longer needed.",
        );
    }

    fn on_event<'a>(&'a self, event: &'a SessionEvent, _context: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        // A server left running after its session is gone is a process the user did not ask to
        // keep. Between turns it stays: that is what it is for.
        if matches!(event, SessionEvent::SessionShutdown) {
            let registry = Arc::clone(&self.registry);
            return Box::pin(async move { registry.stop_all().await });
        }
        Box::pin(async {})
    }
}

/// The arguments of `bg_start`.
#[derive(Debug, Deserialize)]
struct StartArgs {
    command: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    input: Option<String>,
}

/// The arguments of `bg_output`.
#[derive(Debug, Deserialize)]
struct OutputArgs {
    id: u64,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}

/// The arguments of `bg_wait`.
#[derive(Debug, Deserialize)]
struct WaitArgs {
    id: u64,
    #[serde(default)]
    seconds: Option<f64>,
}

/// The arguments of `bg_stop`.
#[derive(Debug, Deserialize)]
struct StopArgs {
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    all: bool,
}

/// The entry point `tau install` looks for.
pub fn extension() -> Arc<dyn Extension> {
    Arc::new(BackgroundExtension { registry: Arc::default() })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use tau_coding::testing::ScriptedSession;
    use tau_coding::testing::fake::FakeTurn;

    /// One command, asked about in turn: the script is the model's side, and each answer is one
    /// request, so the tools run in the order a person would use them.
    async fn session(turns: Vec<FakeTurn>) -> Result<ScriptedSession, Box<dyn std::error::Error>> {
        Ok(ScriptedSession::open(turns, vec![extension()]).await?)
    }

    #[tokio::test]
    async fn a_command_that_ends_is_read_and_says_so() -> Result<(), Box<dyn std::error::Error>> {
        let scripted = session(vec![
            FakeTurn::tool_call("bg_start", json!({"command": "printf 'one\\ntwo\\n'", "description": "print two lines"})),
            FakeTurn::tool_call("bg_wait", json!({"id": 1, "seconds": 10})),
            FakeTurn::text("it printed two lines"),
        ])
        .await?;
        let events = scripted.ask("print two lines and read them").await?;
        let results = scripted.tool_results();
        assert!(results[0].0.contains("Started `bg1`"), "{}", results[0].0);
        assert!(results[1].0.contains("1: one") && results[1].0.contains("2: two"), "{}", results[1].0);
        assert!(results[1].0.contains("ended cleanly"), "{}", results[1].0);
        assert_eq!(events.last().unwrap().kind(), "agent_settled");

        // Everything it printed is in the log file as well.
        let id = 1u64;
        let log = scripted.session.paths().home.join("background").join(format!("bg{id}.log"));
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "one\ntwo\n");
        Ok(())
    }

    #[tokio::test]
    async fn no_line_is_given_twice_across_reads_of_one_command() -> Result<(), Box<dyn std::error::Error>> {
        let scripted = session(vec![
            // The command paces itself. Without the pause, a first read made before the pump had
            // recorded anything answered "(no output yet)" -- which happened on macOS and on Windows
            // under CI load, and passed on Linux. The limit is what makes the first answer hold
            // exactly two lines, so the assertion no longer depends on how fast the machine is.
            FakeTurn::tool_call("bg_start", json!({"command": "echo line-1; echo line-2; sleep 0.5; for i in 3 4 5; do echo line-$i; done"})),
            FakeTurn::tool_call("bg_output", json!({"id": 1, "limit": 2})),
            FakeTurn::tool_call("bg_wait", json!({"id": 1, "seconds": 10})),
            FakeTurn::tool_call("bg_output", json!({"id": 1})),
            FakeTurn::text("read"),
        ])
        .await?;
        scripted.ask("print five lines and read them in twos").await?;
        let results = scripted.tool_results();
        // The first read takes lines 1 and 2; the wait continues from 3; the read after it has
        // nothing new to give, and says so instead of repeating or going quiet.
        assert!(results[1].0.contains("1: line-1") && results[1].0.contains("2: line-2"), "{}", results[1].0);
        assert!(results[2].0.contains("3: line-3") && results[2].0.contains("5: line-5"), "{}", results[2].0);
        // The numbered form, not the bare text: the command is quoted in the answer's own header,
        // and this command prints `line-1` in it.
        assert!(!results[2].0.contains("1: line-1"), "no line twice: {}", results[2].0);
        assert!(results[3].0.starts_with("(nothing after line 5"), "{}", results[3].0);
        assert!(results[3].0.contains("everything it printed has been read"), "{}", results[3].0);
        Ok(())
    }

    #[tokio::test]
    async fn output_from_a_child_that_outlived_the_command_is_not_lost() -> Result<(), Box<dyn std::error::Error>> {
        // The shell exits at once and a child it left behind holds the pipe open for a third of a
        // second longer. What it writes still has to reach the reader, and the command still has to be
        // reported as ended rather than running because of a pipe nobody will close. This is the whole
        // supervisor path end to end; the moment-by-moment ordering it leans on is pinned directly by
        // `an_ending_is_not_reported_while_output_is_still_coming_in`, because a test built on losing a
        // race can only ever pass on a fast machine -- which is how the bug got merged.
        if cfg!(windows) {
            // The shells differ here, and the race is about a pipe held open by a child, which is
            // what POSIX `&` does and PowerShell does not say in the same way.
            return Ok(());
        }
        let scripted = session(vec![
            FakeTurn::tool_call("bg_start", json!({"command": "{ sleep 0.3; echo late; } & echo early"})),
            FakeTurn::tool_call("bg_wait", json!({"id": 1, "seconds": 10})),
            FakeTurn::tool_call("bg_output", json!({"id": 1})),
            FakeTurn::text("read"),
        ])
        .await?;
        scripted.ask("start it and wait").await?;
        let results = scripted.tool_results();
        assert!(results[1].0.contains("early"), "{}", results[1].0);
        assert!(results[1].0.contains("late"), "the write of a child that outlived the shell was not read: {}", results[1].0);
        assert!(results[1].0.contains("ended cleanly"), "the wait did not say how it ended: {}", results[1].0);
        assert!(results[2].0.contains("nothing after line 2"), "{}", results[2].0);
        Ok(())
    }

    #[tokio::test]
    async fn a_read_made_at_once_finds_what_the_command_printed_first() -> Result<(), Box<dyn std::error::Error>> {
        // The sequence is deliberately impossible-looking: start a command and read it in the next
        // breath. Before the grace, the answer was "(no output yet)" about a command that had
        // already printed -- true of the schedule, misleading about the work, and enough to make a
        // model think its dev server had not started.
        let scripted = session(vec![
            FakeTurn::tool_call("bg_start", json!({"command": "echo hello from the server"})),
            FakeTurn::tool_call("bg_output", json!({"id": 1})),
            FakeTurn::text("read"),
        ])
        .await?;
        scripted.ask("start it and read at once").await?;
        let results = scripted.tool_results();
        assert!(results[1].0.contains("1: hello from the server"), "the first read missed output that existed: {}", results[1].0);
        Ok(())
    }

    #[tokio::test]
    async fn a_command_that_prints_nothing_is_not_a_hang() -> Result<(), Box<dyn std::error::Error>> {
        // The other side of the same wait: a command with nothing to say must cost the grace and no
        // more. Asserted on elapsed time because the whole point is that the read gives up -- but
        // timed from the answer, not from the fixture. Building the session reads the catalog,
        // parses the configuration and opens a session file, and on a runner with four test
        // binaries sharing it that is the slow part of this test. The first version started the
        // clock above `session(..)` and failed on load alone.
        let scripted = session(vec![
            FakeTurn::tool_call("bg_start", json!({"command": "true"})),
            FakeTurn::tool_call("bg_output", json!({"id": 1})),
            FakeTurn::text("read"),
        ])
        .await?;
        let started = Instant::now();
        scripted.ask("start it and read").await?;
        let elapsed = started.elapsed();
        // What is under test is the grace, and the span measured also contains starting a shell.
        // The bound is therefore the grace with room for that, rather than the grace doubled: a
        // hang here is minutes, not seconds, and the direct test of `wait_for_first_output` is
        // where the grace itself is timed tightly.
        assert!(elapsed < FIRST_OUTPUT_GRACE * 5 + Duration::from_secs(3), "the read waited {elapsed:?}; the grace is a moment, not a hang");
        let results = scripted.tool_results();
        assert!(results[1].0.contains("nothing"), "a silent command did not say so: {}", results[1].0);
        Ok(())
    }

    #[tokio::test]
    async fn a_line_can_be_asked_for_by_its_number() -> Result<(), Box<dyn std::error::Error>> {
        let scripted = session(vec![
            FakeTurn::tool_call("bg_start", json!({"command": "printf 'a\\nb\\nc\\n'"})),
            FakeTurn::tool_call("bg_wait", json!({"id": 1, "seconds": 10})),
            FakeTurn::tool_call("bg_output", json!({"id": 1, "offset": 2, "limit": 1})),
            FakeTurn::text("ok"),
        ])
        .await?;
        scripted.ask("read line 2").await?;
        let answer = &scripted.tool_results()[2].0;
        assert!(answer.contains("2: b") && !answer.contains("1: a") && !answer.contains("3: c"), "{answer}");
        Ok(())
    }

    #[tokio::test]
    async fn what_a_command_writes_to_its_error_side_is_marked() -> Result<(), Box<dyn std::error::Error>> {
        let scripted = session(vec![
            FakeTurn::tool_call("bg_start", json!({"command": "echo out; echo err >&2"})),
            FakeTurn::tool_call("bg_wait", json!({"id": 1, "seconds": 10})),
            FakeTurn::text("done"),
        ])
        .await?;
        scripted.ask("print to both").await?;
        let answer = &scripted.tool_results()[1].0;
        assert!(answer.contains("out") && answer.contains("[err] err"), "{answer}");
        Ok(())
    }

    #[tokio::test]
    async fn a_command_that_waits_can_be_stopped() -> Result<(), Box<dyn std::error::Error>> {
        let scripted = session(vec![
            FakeTurn::tool_call("bg_start", json!({"command": "sleep 30", "description": "a server that will not finish"})),
            FakeTurn::tool_call("bg_wait", json!({"id": 1, "seconds": 0.2})),
            FakeTurn::tool_call("bg_stop", json!({"id": 1})),
            FakeTurn::tool_call("bg_list", json!({})),
            FakeTurn::text("stopped"),
        ])
        .await?;
        scripted.ask("start a server, wait a moment, stop it").await?;
        let results = scripted.tool_results();
        assert!(results[1].0.contains("still running") && results[1].0.contains("wait ran out"), "{}", results[1].0);
        assert!(results[2].0.contains("stopped after"), "{}", results[2].0);
        assert!(results[3].0.contains("0 of 1 still running"), "{}", results[3].0);
        assert!(results[3].0.contains("a server that will not finish"), "{}", results[3].0);
        Ok(())
    }

    #[tokio::test]
    async fn input_is_fed_to_the_command_and_the_pipe_closed() -> Result<(), Box<dyn std::error::Error>> {
        let scripted = session(vec![
            FakeTurn::tool_call("bg_start", json!({"command": "cat", "input": "fed\n"})),
            FakeTurn::tool_call("bg_wait", json!({"id": 1, "seconds": 10})),
            FakeTurn::text("done"),
        ])
        .await?;
        scripted.ask("echo what I give you").await?;
        let answer = &scripted.tool_results()[1].0;
        assert!(answer.contains("1: fed"), "{answer}");
        assert!(answer.contains("ended cleanly"), "cat ends when its input is closed: {answer}");
        Ok(())
    }

    /// A test that something does *not* happen, which can only be seen by letting its time pass.
    ///
    /// `sleep 2 && touch late.txt &` runs in a child of the shell, and `sleep 30` keeps the
    /// shell alive in the foreground. Killing the shell alone would leave that child, and the file
    /// would arrive anyway: which is the orphan a dev server leaves behind, holding the port.
    #[cfg(unix)]
    #[tokio::test]
    async fn stopping_a_command_stops_what_it_started() -> Result<(), Box<dyn std::error::Error>> {
        let stopped = session(vec![
            // 2 seconds, not 0.4: the stop lands a turn boundary after the start, and on a loaded
            // runner that boundary was longer than 0.4 s, so `touch` had already run and this
            // assertion failed for a reason that had nothing to do with the group kill.
            FakeTurn::tool_call("bg_start", json!({"command": "echo ready; sleep 2 && touch late.txt & sleep 30"})),
            // Reading is what synchronises. Waiting for the first line means the shell is up and its
            // background job is forked before anything is killed -- which a marker on disk cannot
            // promise, because a scripted model stops the command in the same instant it started it,
            // and the shell may not have exec'd yet. That is how this test failed *after* the marker
            // was added: "ready.txt never appeared", ten seconds spent waiting for a `touch` that had
            // been killed before it ran.
            FakeTurn::tool_call("bg_output", json!({"id": 1})),
            FakeTurn::tool_call("bg_stop", json!({"id": 1})),
            FakeTurn::text("stopped"),
        ])
        .await?;
        let left = session(vec![
            // The same command, left alone: the file has to arrive, or the test above proves
            // nothing about stopping.
            // The control keeps its short delay: it has to prove the file *does* arrive when nothing
            // stops the command, inside the same window.
            FakeTurn::tool_call("bg_start", json!({"command": "echo ready; sleep 0.5 && touch kept.txt & sleep 30"})),
            FakeTurn::tool_call("bg_output", json!({"id": 1})),
            FakeTurn::text("started"),
        ])
        .await?;
        stopped.ask("start it and stop it").await?;
        left.ask("start it and leave it").await?;
        // Both shells answered, so the child that must not finish exists in each of them.
        assert_eq!(stopped.tool_results()[1].0.lines().next().unwrap_or_default(), "1: ready", "the read did not find a shell running");
        assert!(left.tool_results()[1].0.contains("ready"), "{}", left.tool_results()[1].0);
        assert!(stopped.tool_results()[2].0.contains("stopped after"), "{}", stopped.tool_results()[2].0);

        // Longer than the children's own wait, so a command left alive would have written its file.
        tokio::time::sleep(Duration::from_millis(3_000)).await;
        assert!(!stopped.cwd.join("late.txt").exists(), "the child of the stopped command outlived it");
        assert!(left.cwd.join("kept.txt").is_file(), "a command that is left alone finishes what it started");

        stopped.session.request_close();
        stopped.session.close().await.unwrap();
        left.session.request_close();
        left.session.close().await.unwrap();
        Ok(())
    }

    /// The same thing again, with the session's own end as the thing that stops it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_is_stopped_when_the_session_closes() -> Result<(), Box<dyn std::error::Error>> {
        // Read before closing, so the shell is known to be up and its child waiting. A marker on
        // disk cannot promise that: the scripted model closes the session the instant it is done, and
        // a shell that has not exec'd yet cannot write anything.
        let scripted = session(vec![
            FakeTurn::tool_call("bg_start", json!({"command": "echo ready; sleep 2 && touch after.txt & sleep 30"})),
            FakeTurn::tool_call("bg_output", json!({"id": 1})),
            FakeTurn::text("ok"),
        ])
        .await?;
        scripted.ask("start a slow command").await?;
        assert!(scripted.tool_results()[1].0.contains("ready"), "{}", scripted.tool_results()[1].0);
        scripted.session.request_close();
        scripted.session.close().await.unwrap();
        // Longer than the child's own wait, so a command left alive would have written the file.
        tokio::time::sleep(Duration::from_millis(3_000)).await;
        assert!(!scripted.cwd.join("after.txt").exists(), "the session closed and left its command running");
        Ok(())
    }

    #[tokio::test]
    async fn an_id_that_is_not_one_of_these_says_so_and_names_where_to_look() -> Result<(), Box<dyn std::error::Error>> {
        let scripted = session(vec![FakeTurn::tool_call("bg_output", json!({"id": 7})), FakeTurn::text("ok")]).await?;
        scripted.ask("read a command that was never started").await?;
        let answer = &scripted.tool_results()[0];
        assert!(answer.1, "an unknown id is an error result");
        assert!(answer.0.contains("No background command with the id 7") && answer.0.contains("bg_list"), "{}", answer.0);
        Ok(())
    }

    #[tokio::test]
    async fn a_command_that_cannot_be_started_is_reported_and_the_session_goes_on() -> Result<(), Box<dyn std::error::Error>> {
        // A shell that is not there cannot be spawned; the tool says so rather than hanging.
        let scripted = session(vec![
            FakeTurn::tool_call("bg_start", json!({"command": ""})),
            FakeTurn::tool_call("bg_start", json!({"command": "echo ok"})),
            FakeTurn::text("done"),
        ])
        .await?;
        scripted.ask("start nothing, then something").await?;
        let results = scripted.tool_results();
        assert!(results[0].1 && results[0].0.contains("Give a command"), "{}", results[0].0);
        assert!(!results[1].1, "{}", results[1].0);
        Ok(())
    }

    #[tokio::test]
    async fn the_tools_are_in_the_prompt_and_the_limit_says_stop_one_first() -> Result<(), Box<dyn std::error::Error>> {
        let mut turns = Vec::new();
        for _ in 0..MAX_RUNNING {
            turns.push(FakeTurn::tool_call("bg_start", json!({"command": "sleep 30"})));
        }
        turns.push(FakeTurn::tool_call("bg_start", json!({"command": "sleep 30"})));
        turns.push(FakeTurn::text("enough"));
        let scripted = session(turns).await?;
        let prompt = scripted.session.system_prompt().text;
        for name in ["bg_start", "bg_output", "bg_wait", "bg_stop", "bg_list"] {
            assert!(prompt.contains(&format!("{name}: ")), "{name} is not in the tool list");
        }
        assert!(prompt.contains("bg_start, and is stopped with bg_stop"), "the guideline is not in the prompt");
        scripted.ask("start more commands than are allowed").await?;
        let results = scripted.tool_results();
        assert_eq!(results.iter().filter(|(_, error)| *error).count(), 1, "only the last is refused");
        assert!(results[MAX_RUNNING].0.contains("already running in the background"), "{}", results[MAX_RUNNING].0);
        assert!(results[MAX_RUNNING].0.contains("bg_stop"), "it says what to do: {}", results[MAX_RUNNING].0);
        // Leave no server behind: the session close stops them all.
        scripted.session.request_close();
        scripted.session.close().await.unwrap();
        Ok(())
    }

    fn state(directory: &Path) -> State {
        State {
            lines: Vec::new(),
            first: 1,
            total: 0,
            cursor: 1,
            stdout_tail: Vec::new(),
            stderr_tail: Vec::new(),
            ended: None,
            complete: false,
            log: tokio::fs::File::from_std(std::fs::File::create(directory.join("bg.log")).unwrap()),
        }
    }

    #[tokio::test]
    async fn a_part_line_waits_for_its_newline_and_the_window_keeps_counting() {
        let directory = tempfile::tempdir().unwrap();
        let mut state = state(directory.path());
        // Chunks that split a line in the middle: one line, not two.
        state.push(Stream::Out, b"hal").await;
        state.push(Stream::Err, b"first err\n").await;
        state.push(Stream::Out, b"lo there\nsecond\n").await;
        assert_eq!(state.total, 3, "the split line counts once");
        // Both streams in one window, in the order their lines ended, the error side marked.
        assert_eq!(
            state.lines,
            [(1, "[err] first err".to_owned()), (2, "hallo there".to_owned()), (3, "second".to_owned())],
            "the window holds the whole lines that have ended"
        );
        assert_eq!(state.stdout_tail, b"");
        state.push(Stream::Out, b"unfinished").await;
        state.flush_tails();
        assert_eq!(state.total, 4, "the last part is a line once the command ends");
        assert_eq!(state.lines.last().unwrap(), &(4, "unfinished".to_owned()));
        // The log file is what the command sent, byte for byte, in the order it arrived: a person
        // reading it sees the interleaving the two streams really had, not the window's line
        // order. tokio buffers a file's writes, so the reader flushes first — as `supervise` does
        // when a command ends.
        state.log.flush().await.unwrap();
        let written = std::fs::read_to_string(directory.path().join("bg.log")).unwrap();
        assert_eq!(written, "halfirst err\nlo there\nsecond\nunfinished");
    }

    #[tokio::test]
    async fn a_window_past_its_bound_holds_the_newest_lines_and_says_where_the_rest_is() {
        let directory = tempfile::tempdir().unwrap();
        let mut state = state(directory.path());
        for round in 0..(WINDOW_LINES + 50) {
            state.push(Stream::Out, format!("line {round}\n").as_bytes()).await;
        }
        assert_eq!(state.total, WINDOW_LINES + 50);
        assert_eq!(state.lines.len(), WINDOW_LINES, "the window holds the newest lines");
        assert_eq!(state.first, 51, "and the numbers keep counting from the start");

        // The answer that comes out of it names the file the rest is in.
        let background = Background {
            id: 1,
            command: "chatty".to_owned(),
            description: None,
            started: Instant::now(),
            log: directory.path().join("bg.log"),
            state: Mutex::new(state),
            finished: tokio::sync::Notify::new(),
            drained: tokio::sync::Notify::new(),
            stop: CancellationToken::new(),
        };
        let snapshot = background.snapshot(Some(600), 2).await;
        let text = background.text(&snapshot, true);
        assert!(text.contains("600: line 599"), "{text}");
        assert!(text.contains("Lines 1 to 50 are out of the window"), "{text}");
        assert!(text.contains(&format!("the whole output is in {}", background.log.display())), "{text}");
        assert!(text.contains("more lines after line 601"), "{text}");
    }

    /// A command with the shape the tool keeps, for the tests that need one and not a session.
    fn command(directory: &std::path::Path) -> Arc<Background> {
        Arc::new(Background {
            id: 1,
            command: "a server".to_owned(),
            description: None,
            started: Instant::now(),
            log: directory.join("bg.log"),
            state: Mutex::new(state(directory)),
            finished: tokio::sync::Notify::new(),
            drained: tokio::sync::Notify::new(),
            stop: CancellationToken::new(),
        })
    }

    #[tokio::test]
    async fn the_first_read_waits_for_a_line_that_is_on_its_way() {
        // Timed on purpose, not on a process: what has to be proved is that a read arriving before
        // the first line waits for it, and that a read arriving before a line that will never come
        // gives up. A session test for the same thing passes on a quiet machine with the wait
        // removed, which is how the last two of these were written wrong.
        let directory = tempfile::tempdir().unwrap();
        let background = command(directory.path());
        let arriving = {
            let background = Arc::clone(&background);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(60)).await;
                background.state.lock().await.push(Stream::Out, b"hello\n").await;
            })
        };
        background.wait_for_first_output(FIRST_OUTPUT_GRACE).await;
        // Read *before* joining the task. Awaiting it first would make the assertion true whether
        // or not the wait did anything, which is exactly the mistake the wait was written to
        // survive -- and the reason to check a test by disabling the code it tests.
        let snapshot = background.snapshot(None, MAX_LIMIT_LINES).await;
        arriving.await.unwrap();
        assert_eq!(snapshot.total, 1, "the read gave up before the line that was 60 ms away");
        assert_eq!(snapshot.lines[0].1, "hello");
    }

    #[tokio::test]
    async fn a_command_with_nothing_to_say_costs_the_grace_and_no_more() {
        let directory = tempfile::tempdir().unwrap();
        let background = command(directory.path());
        let started = Instant::now();
        background.wait_for_first_output(FIRST_OUTPUT_GRACE).await;
        let waited = started.elapsed();
        assert!(waited >= FIRST_OUTPUT_GRACE / 2, "it answered before waiting: {waited:?}");
        assert!(waited < FIRST_OUTPUT_GRACE * 3, "the grace is a moment, not a hang: {waited:?}");
        assert_eq!(background.snapshot(None, MAX_LIMIT_LINES).await.total, 0);
    }

    #[tokio::test]
    async fn a_read_after_the_first_line_does_not_wait_at_all() {
        // The wait is for the *first* line. A watch-mode test that has printed twenty times should
        // not pay a grace on every read, and one that has already ended should not be waited on at
        // all -- its nothing is a fact, not a race.
        let directory = tempfile::tempdir().unwrap();
        let background = command(directory.path());
        background.state.lock().await.push(Stream::Out, b"one\n").await;
        let started = Instant::now();
        background.wait_for_first_output(FIRST_OUTPUT_GRACE).await;
        assert!(started.elapsed() < Duration::from_millis(50), "a command that has printed was still waited for");

        let ended = command(directory.path());
        let mut guard = ended.state.lock().await;
        guard.ended = Some(Ended { code: Some(0), signal: None, stopped: false, seconds: 0.1 });
        guard.complete = true;
        drop(guard);
        let started = Instant::now();
        ended.wait_for_first_output(FIRST_OUTPUT_GRACE).await;
        assert!(started.elapsed() < Duration::from_millis(50), "a finished command with no output was waited for");
    }

    #[tokio::test]
    async fn an_ending_is_not_reported_while_output_is_still_coming_in() {
        // The process and the last of its output are two separate moments, and an answer that uses the
        // first one to claim the second has finished lies about what it has read. This builds exactly
        // that state -- ended, not yet drained -- rather than trying to lose a race on purpose: a test
        // that waits for a 300 ms pipe can only ever pass on a fast machine, which is how the bug it
        // covers got merged.
        let directory = tempfile::tempdir().unwrap();
        let mut state = state(directory.path());
        state.push(Stream::Out, b"early\n").await;
        state.ended = Some(Ended { code: Some(0), signal: None, stopped: false, seconds: 0.1 });
        let background = Background {
            id: 1,
            command: "slow tail".to_owned(),
            description: None,
            started: Instant::now(),
            log: directory.path().join("bg.log"),
            state: Mutex::new(state),
            finished: tokio::sync::Notify::new(),
            drained: tokio::sync::Notify::new(),
            stop: CancellationToken::new(),
        };

        // Ended, but the pipe is still open. The command is *not* said to be running -- it is gone,
        // and a person who just stopped it has to be told so -- but no answer may claim to hold the
        // whole of its output either.
        let snapshot = background.snapshot(None, MAX_LIMIT_LINES).await;
        assert!(snapshot.ended.is_some(), "the ending is known, because the process is gone");
        assert!(!snapshot.complete, "the output is not all in yet");
        let text = background.text(&snapshot, false);
        assert!(text.contains("still being read"), "the answer says so instead of being quietly short: {text}");
        assert!(!text.contains("everything it printed has been read"), "no promise of completeness while a pipe is open: {text}");
        assert!(!text.contains("running for"), "a command that has ended is not reported as running: {text}");

        // The drain lands: now the whole output may be claimed.
        {
            let mut state = background.state.lock().await;
            state.push(Stream::Out, b"late\n").await;
            state.complete = true;
        }
        background.drained.notify_waiters();
        let snapshot = background.snapshot(None, MAX_LIMIT_LINES).await;
        assert_eq!(snapshot.ended.as_ref().map(|ended| ended.code), Some(Some(0)));
        let text = background.text(&snapshot, false);
        assert!(text.contains("ended cleanly"), "{text}");
        assert!(!text.contains("still being read"), "the qualification goes with the incompleteness: {text}");
        assert_eq!(snapshot.total, 2);
    }

    #[tokio::test]
    async fn a_waiter_is_woken_by_the_drain_and_not_only_by_the_exit() {
        let directory = tempfile::tempdir().unwrap();
        let background = Arc::new(Background {
            id: 1,
            command: "slow tail".to_owned(),
            description: None,
            started: Instant::now(),
            log: directory.path().join("bg.log"),
            state: Mutex::new(state(directory.path())),
            finished: tokio::sync::Notify::new(),
            drained: tokio::sync::Notify::new(),
            stop: CancellationToken::new(),
        });
        // Nothing has been marked complete, so the wait runs to its own limit instead of hanging.
        let (waited, _) = tokio::join!(background.settled(Duration::from_millis(60)), async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let mut state = background.state.lock().await;
            state.complete = true;
            drop(state);
            background.drained.notify_waiters();
        });
        assert!(waited, "a completion that lands after the wait started still wakes it");
    }

    #[test]
    fn long_words_and_short_ones_are_said_the_same_way() {
        assert_eq!(seconds(0.5), "0.5 seconds");
        assert_eq!(seconds(12.4), "12 seconds");
        assert_eq!(collapse("a   command\n  with   spaces"), "a command with spaces");
        assert_eq!(collapse(&"x".repeat(200)), format!("{}…", "x".repeat(80)));
        assert!(shown_line(&"y".repeat(600)).ends_with('…'));
    }
}
