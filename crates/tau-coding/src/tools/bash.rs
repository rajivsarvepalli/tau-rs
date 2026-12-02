//! The `bash` tool: run a shell command in the working directory.
//!
//! Output is streamed as it arrives, so frontends can show progress, and only its tail is
//! kept in memory. When the output is cut, the whole of it is in a log file the model can read.
//! A timeout or a cancel kills the command's whole process group, not just the shell.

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

/// Kills a command's process group, also when the tool call is abandoned.
struct ProcessGroup {
    pid: Option<u32>,
}

impl ProcessGroup {
    fn kill(&self, child: &mut tokio::process::Child) {
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            use nix::sys::signal::{Signal, killpg};
            use nix::unistd::Pid;
            let _ = killpg(Pid::from_raw(pid as i32), Signal::SIGKILL);
        }
        let _ = child.start_kill();
    }

    fn disarm(&mut self) {
        self.pid = None;
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            use nix::sys::signal::{Signal, killpg};
            use nix::unistd::Pid;
            let _ = killpg(Pid::from_raw(pid as i32), Signal::SIGKILL);
        }
    }
}

/// Collects output: everything goes to a log file once it is large, the tail stays in memory.
struct Output {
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

/// Run a shell command in the tool environment: the engine behind the `bash` tool and the
/// user's own `!command`.
pub async fn run_command(env: &ToolEnv, command: &str, timeout: Option<f64>, context: &ToolContext) -> Result<CommandRun, ToolError> {
    if context.is_cancelled() {
        return Err(ToolError::new("Command cancelled"));
    }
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
        // No terminal input: interactive programs must not compete with Tau for the keyboard.
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    process.process_group(0);
    let started = Instant::now();
    let mut child = process.spawn().map_err(|error| ToolError::new(format!("Could not start {}: {error}", program.display())))?;
    let mut group = ProcessGroup { pid: child.id() };
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();

    let deadline = timeout.map(|timeout| started + Duration::from_secs_f64(timeout));
    let mut output = Output::new();
    let mut stdout_buffer = vec![0u8; 16 * 1024];
    let mut stderr_buffer = vec![0u8; 16 * 1024];
    let mut status: Option<std::process::ExitStatus> = None;
    let mut drain_deadline: Option<Instant> = None;
    let (mut timed_out, mut cancelled) = (false, false);
    let mut updates = tokio::time::interval(UPDATE_INTERVAL);
    updates.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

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
                group.kill(&mut child);
            }
            () = sleep_until(deadline), if !cancelled && !timed_out && status.is_none() => {
                timed_out = true;
                group.kill(&mut child);
            }
            () = sleep_until(drain_deadline) => break,
            _ = updates.tick(), if output.changed => {
                output.changed = false;
                let tail = output.tail(UPDATE_MAX_LINES, UPDATE_MAX_BYTES);
                context.update(AgentToolResult::text(tail.content));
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
        Some(format!("Command timed out after {} seconds", seconds(timeout.unwrap_or_default())))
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
    let run = run_command(&env, &arguments.command, arguments.timeout, &context).await?;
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
                "timeout": {"type": "number", "exclusiveMinimum": 0, "description": "Timeout in seconds (optional, no default timeout)"},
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

    #[tokio::test]
    async fn a_timeout_kills_the_whole_process_group() {
        let directory = tempfile::tempdir().unwrap();
        let tool = tool(directory.path());
        let started = Instant::now();
        // The timeout leaves a busy machine time to start the shell and print the first line.
        let error =
            call(&tool, json!({"command": "echo start; (sleep 3; echo late > leaked.txt) & sleep 30", "description": "Sleeping", "timeout": 1.5}), context())
                .await
                .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(error.message, "start\n\nCommand timed out after 1.5 seconds");
        assert_eq!(error.details["timedOut"], true);
        assert!(error.details["exitCode"].is_null());
        // That something does not happen can only be seen by letting its time pass.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert!(!directory.path().join("leaked.txt").exists(), "the background child was killed with the group");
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
