//! RPC mode: drive a session from another program over JSON lines.
//!
//! The client writes one JSON object per line on standard input; Tau writes one per line on
//! standard output. Every command gets exactly one `response`; session events are written as
//! they happen, in the same format the rest of Tau uses.
//!
//! ```text
//! -> {"id": 1, "type": "prompt", "message": "hello"}
//! <- {"type": "response", "command": "prompt", "success": true, "id": 1, "data": {"outcome": "started"}}
//! <- {"type": "agent_start"} ... {"type": "agent_settled"}
//! ```

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::Deserialize;
use serde_json::{Value, json};
use tau_agent::session::EntryKind;
use tau_ai::{BoxFuture, ImageContent};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

use crate::commands::{BUILTIN_COMMANDS, CommandOutcome, ExportFormat, FrontendAction, HtmlExportOptions};
use crate::events::SessionEvent;
use crate::extensions::{Choice, InputSource, UiBridge};
use crate::session::{CodingSession, PromptOptions, PromptOutcome, SessionError, SessionTarget, StreamingBehavior};
use crate::thinking::ThinkingLevel;

/// Longest command line accepted.
const MAX_RECORD_BYTES: usize = 16 * 1024 * 1024;

/// What one read of the client's input produced.
#[derive(Debug, PartialEq, Eq)]
enum Received {
    /// The bytes of a line, without its newline.
    Text(String),
    /// More bytes than `MAX_RECORD_BYTES`, which is not a command and is not buffered further.
    TooLong,
    /// A line whose bytes are not UTF-8. Kept apart from a line that is text but not JSON, because
    /// the difference is between "I cannot read what you sent" and "I read it and it is wrong".
    NotUtf8,
    /// The input ended.
    End,
}

#[derive(Debug, Clone, Copy, Deserialize)]
enum WireBehavior {
    #[serde(rename = "steer")]
    Steer,
    #[serde(rename = "followUp", alias = "follow_up")]
    FollowUp,
}

impl From<WireBehavior> for StreamingBehavior {
    fn from(behavior: WireBehavior) -> Self {
        match behavior {
            WireBehavior::Steer => Self::Steer,
            WireBehavior::FollowUp => Self::FollowUp,
        }
    }
}

/// The commands a client can send.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", rename_all_fields = "camelCase")]
enum Command {
    Prompt {
        message: String,
        #[serde(default)]
        streaming_behavior: Option<WireBehavior>,
        #[serde(default)]
        images: Vec<ImageContent>,
    },
    Steer {
        message: String,
    },
    FollowUp {
        message: String,
    },
    Abort,
    GetState,
    GetMessages,
    GetEntries {
        /// The id of an entry the client has: only what was written after it is sent.
        #[serde(default)]
        since: Option<String>,
    },
    GetTree,
    GetLastAssistantText,
    GetForkMessages,
    GetSessionStats,
    GetCommands,
    GetAvailableModels,
    SetModel {
        provider: String,
        model_id: String,
    },
    CycleModel {
        #[serde(default)]
        reverse: bool,
    },
    GetAvailableThinkingLevels,
    SetThinkingLevel {
        level: String,
    },
    CycleThinkingLevel,
    Compact {
        #[serde(default)]
        custom_instructions: Option<String>,
    },
    SetAutoCompaction {
        enabled: bool,
    },
    Bash {
        command: String,
        #[serde(default)]
        exclude_from_context: bool,
    },
    AbortBash,
    /// A slash command, as typed.
    #[serde(rename = "run_command")]
    Slash {
        text: String,
    },
    Reload,
    NewSession,
    SwitchSession {
        #[serde(default)]
        session_id: Option<String>,
        #[serde(default)]
        session_path: Option<PathBuf>,
    },
    Fork {
        #[serde(default)]
        entry_id: Option<String>,
    },
    Branch {
        entry_id: String,
        #[serde(default)]
        summarize: bool,
        #[serde(default)]
        custom_instructions: Option<String>,
    },
    SetLabel {
        entry_id: String,
        #[serde(default)]
        label: Option<String>,
    },
    SetSessionName {
        name: String,
    },
    /// `export_html` and `outputPath` are the names Pi's clients use.
    #[serde(alias = "export_html")]
    Export {
        #[serde(default)]
        format: Option<String>,
        #[serde(default, alias = "outputPath")]
        path: Option<PathBuf>,
        #[serde(default)]
        include_jsonl: bool,
        #[serde(default)]
        include_system: bool,
    },
    ExtensionUiResponse {
        request_id: String,
        #[serde(default)]
        value: Value,
    },
}

type Reply = Result<Value, String>;

/// Lets extensions ask the RPC client questions.
struct RpcUi {
    out: mpsc::UnboundedSender<Option<String>>,
    pending: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    next_id: AtomicU64,
}

impl RpcUi {
    async fn ask(&self, mut request: Value) -> Value {
        let id = format!("ui-{}", self.next_id.fetch_add(1, Ordering::SeqCst));
        let (sender, receiver) = oneshot::channel();
        self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(id.clone(), sender);
        request["type"] = json!("extension_ui_request");
        request["id"] = json!(id);
        let _ = self.out.send(Some(request.to_string()));
        receiver.await.unwrap_or(Value::Null)
    }

    fn answer(&self, id: &str, value: Value) -> bool {
        let sender = self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(id);
        sender.is_some_and(|sender| sender.send(value).is_ok())
    }
}

impl UiBridge for RpcUi {
    fn is_interactive(&self) -> bool {
        true
    }

    fn select<'a>(&'a self, title: &'a str, options: &'a [String]) -> BoxFuture<'a, Option<usize>> {
        Box::pin(async move {
            let answer = self.ask(json!({"method": "select", "title": title, "options": options})).await;
            answer.as_u64().and_then(|index| usize::try_from(index).ok()).filter(|index| *index < options.len())
        })
    }

    fn select_or_type<'a>(&'a self, title: &'a str, options: &'a [String]) -> BoxFuture<'a, Option<Choice>> {
        Box::pin(async move {
            let list = options.to_vec();
            let answer = self.ask(json!({ "method": "select", "title": title, "options": list, "allowTyped": true })).await;
            match answer {
                // A client that answers with text has given its own answer; a number is an option.
                // Blank text is nobody answering, not an answer that says nothing.
                Value::String(text) => (!text.trim().is_empty()).then_some(Choice::Typed(text)),
                index => index.as_u64().and_then(|number| usize::try_from(number).ok()).filter(|number| *number < options.len()).map(Choice::Selected),
            }
        })
    }

    fn confirm<'a>(&'a self, title: &'a str, message: &'a str) -> BoxFuture<'a, Option<bool>> {
        Box::pin(async move { self.ask(json!({"method": "confirm", "title": title, "message": message})).await.as_bool() })
    }

    fn input<'a>(&'a self, title: &'a str, placeholder: Option<&'a str>) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let answer = self.ask(json!({"method": "input", "title": title, "placeholder": placeholder})).await;
            answer.as_str().map(str::to_owned)
        })
    }
}

/// A command waiting for its turn, with what its response needs.
type Queued = (Value, String, Command);

/// The task that passes a session's events on to the client, and the way to end it.
struct Forwarder {
    task: tokio::task::JoinHandle<()>,
    stop: oneshot::Sender<()>,
}

impl Forwarder {
    /// Pass on what the session has said so far, then stop. When this returns, all of it is
    /// in line to be written.
    async fn finish(self) {
        let _ = self.stop.send(());
        let _ = self.task.await;
    }
}

struct Server {
    session: Mutex<CodingSession>,
    out: mpsc::UnboundedSender<Option<String>>,
    ui: Arc<RpcUi>,
    forwarder: Mutex<Option<Forwarder>>,
    /// The commands that are handled at once, each on a task of its own. They are waited for
    /// when the input ends, so that each still gets its response.
    cutting_in: Mutex<tokio::task::JoinSet<()>>,
}

impl Command {
    /// Commands that must be heard while another one is still running.
    fn cuts_in(&self) -> bool {
        matches!(self, Self::Abort | Self::AbortBash | Self::Steer { .. } | Self::FollowUp { .. } | Self::ExtensionUiResponse { .. })
    }
}

fn failure(error: SessionError) -> String {
    error.to_string()
}

fn model_json(session: &CodingSession) -> Value {
    let model = session.model();
    let entry = session.provider_entry();
    let (window, source) = session.context_window();
    json!({
        "provider": model.provider,
        "id": model.model,
        "name": entry.model_name(&model.model),
        "contextWindow": window,
        "contextWindowSource": source,
        "supportsImages": entry.supports_images(&model.model),
    })
}

impl Server {
    fn session(&self) -> CodingSession {
        self.session.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    fn write(&self, value: &Value) {
        let _ = self.out.send(Some(value.to_string()));
    }

    fn respond(&self, id: &Value, command: &str, reply: Reply) {
        let mut response = json!({"type": "response", "command": command, "success": reply.is_ok()});
        if !id.is_null() {
            response["id"] = id.clone();
        }
        match reply {
            Ok(Value::Null) => {}
            Ok(data) => response["data"] = data,
            Err(error) => response["error"] = json!(error),
        }
        self.write(&response);
    }

    /// Write the events of `session` until another session takes over.
    fn forward_events(&self, session: &CodingSession) {
        let mut events = session.subscribe();
        let out = self.out.clone();
        let (stop, mut stopped) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            // Whether the output still takes lines. An event that cannot be written as JSON
            // is left out.
            let pass_on = |event: &SessionEvent| match serde_json::to_string(event) {
                Ok(line) => out.send(Some(line)).is_ok(),
                Err(_) => true,
            };
            loop {
                tokio::select! {
                    biased;
                    _ = &mut stopped => {
                        // What the session has already said still goes out.
                        while let Some(event) = events.try_recv() {
                            if !pass_on(&event) {
                                break;
                            }
                        }
                        break;
                    }
                    event = events.recv() => match event {
                        Some(event) if pass_on(&event) => {}
                        _ => break,
                    },
                }
            }
        });
        let previous = self.forwarder.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).replace(Forwarder { task, stop });
        if let Some(previous) = previous {
            previous.task.abort();
        }
    }

    /// End the passing on of the current session's events, once everything it has said so
    /// far is in line to be written.
    async fn stop_forwarding(&self) {
        let forwarder = self.forwarder.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
        if let Some(forwarder) = forwarder {
            forwarder.finish().await;
        }
    }

    /// Make `next` the session the server talks to. The session that is left has closed by
    /// now, and what it still had to say is written before anything of the next one.
    async fn adopt(&self, next: CodingSession) -> Value {
        next.set_ui(self.ui.clone());
        self.stop_forwarding().await;
        self.forward_events(&next);
        let data = json!({"sessionId": next.session_id(), "sessionFile": next.session_file(), "messageCount": next.messages().len()});
        *self.session.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = next;
        data
    }

    async fn prompt(&self, message: &str, behavior: Option<StreamingBehavior>, images: Vec<ImageContent>) -> Reply {
        let options = PromptOptions { streaming_behavior: behavior, source: InputSource::Api, images, raw: false };
        Ok(match self.session().prompt(message, options).await.map_err(failure)? {
            PromptOutcome::Started => json!({"outcome": "started"}),
            PromptOutcome::Queued => json!({"outcome": "queued"}),
            PromptOutcome::Handled(message) => json!({"outcome": "handled", "message": message}),
        })
    }

    fn state(&self) -> Value {
        let session = self.session();
        let usage = session.context_usage();
        let (window, _) = session.context_window();
        let queued = session.queued_messages();
        json!({
            "model": model_json(&session),
            "thinkingLevel": session.thinking_level().map(|level| level.as_str()),
            "isStreaming": session.is_running(),
            "sessionId": session.session_id(),
            "sessionFile": session.session_file(),
            "sessionName": session.session_name(),
            "cwd": session.cwd(),
            "autoCompactionEnabled": session.auto_compaction_enabled(),
            "messageCount": session.messages().len(),
            "pendingMessageCount": queued.count(),
            "contextTokens": usage.total_tokens,
            "contextWindow": window,
        })
    }

    fn commands(&self) -> Value {
        let session = self.session();
        let mut commands: Vec<Value> = BUILTIN_COMMANDS
            .iter()
            .map(|command| json!({"name": command.name, "usage": command.usage, "description": command.description, "source": "builtin", "aliases": command.aliases}))
            .collect();
        commands.extend(session.extension_commands().iter().map(|command| {
            json!({"name": command.name, "usage": command.usage, "description": command.description, "source": "extension", "extension": command.source, "aliases": command.aliases})
        }));
        commands
            .extend(session.prompt_templates().iter().map(|template| json!({"name": template.name, "description": template.description, "source": "prompt"})));
        commands
            .extend(session.skills().iter().map(|skill| json!({"name": format!("skill:{}", skill.name), "description": skill.description, "source": "skill"})));
        json!({"commands": commands})
    }

    async fn run_command(&self, text: &str) -> Reply {
        let session = self.session();
        Ok(match session.run_command(text).await.map_err(failure)? {
            CommandOutcome::NotACommand => return Err(format!("Not a command: {text}")),
            CommandOutcome::Done(output) => json!({"output": output}),
            CommandOutcome::Frontend(action) => match action {
                FrontendAction::SwitchSession(next) => self.adopt(next).await,
                FrontendAction::Quit => json!({"action": "quit"}),
                FrontendAction::Copy { text, said } => json!({"action": "copy", "text": text, "note": said}),
                // RPC has no box to type into, but its client does: the text is handed over for the
                // same reason the terminal interface gets it, and a client that wants it sent can
                // send it, which is what "in place" means here.
                FrontendAction::Compose(text) => json!({"action": "compose", "text": text}),
                // Nothing to rebuild here, but a client with a transcript of its own has the same
                // problem the terminal interface does, so the move is reported.
                FrontendAction::Resync(note) => json!({"action": "resync", "note": note}),
                FrontendAction::Login { provider, method } => json!({"action": "login", "provider": provider, "method": method}),
                FrontendAction::Local(_) => json!({"action": "local", "message": "Use tau local to run network operations."}),
                FrontendAction::SetTheme(name) => json!({"action": "set_theme", "name": name}),
                FrontendAction::ToggleSidebar => json!({"action": "toggle_sidebar"}),
                FrontendAction::ShowHotkeys => json!({"action": "show_hotkeys"}),
                FrontendAction::Open(picker) => json!({"action": "open_picker", "picker": format!("{picker:?}").to_lowercase()}),
                // A client with a transcript of its own can do what the terminal interface does; the
                // words are what it needs, and this side has no drawing to search.
                FrontendAction::Find(words) => json!({"action": "find", "words": words}),
            },
        })
    }

    /// Answer one command.
    async fn handle(&self, command: Command) -> Reply {
        let session = self.session();
        match command {
            Command::Prompt { message, streaming_behavior, images } => self.prompt(&message, streaming_behavior.map(Into::into), images).await,
            Command::Steer { message } => self.prompt(&message, Some(StreamingBehavior::Steer), Vec::new()).await,
            Command::FollowUp { message } => self.prompt(&message, Some(StreamingBehavior::FollowUp), Vec::new()).await,
            Command::Abort => {
                session.cancel();
                Ok(Value::Null)
            }
            Command::GetState => Ok(self.state()),
            Command::GetMessages => Ok(json!({"messages": session.messages()})),
            Command::GetEntries { since } => {
                let state = session.state();
                let mut entries = session.entries();
                if let Some(since) = since {
                    let position = entries.iter().position(|entry| entry.id == since).ok_or_else(|| format!("Entry not found: {since}"))?;
                    entries.drain(..=position);
                }
                Ok(json!({"entries": entries, "leafId": state.leaf_id}))
            }
            Command::GetTree => Ok(json!({"rows": session.tree()})),
            Command::GetLastAssistantText => {
                let text = session.messages().iter().rev().find_map(|message| message.as_assistant().map(|assistant| assistant.text()));
                Ok(json!({"text": text}))
            }
            Command::GetForkMessages => {
                let state = session.state();
                let messages: Vec<Value> = state
                    .path
                    .iter()
                    .filter_map(|entry| match &entry.kind {
                        EntryKind::Message { message } if message.role() == "user" => Some(json!({"entryId": entry.id, "text": message.text()})),
                        _ => None,
                    })
                    .collect();
                Ok(json!({"messages": messages}))
            }
            Command::GetSessionStats => {
                let usage = session.context_usage();
                Ok(json!({"stats": session.stats(), "contextTokens": usage.total_tokens, "contextWindow": session.context_window().0}))
            }
            Command::GetCommands => Ok(self.commands()),
            Command::GetAvailableModels => Ok(json!({"models": session.model_choices()})),
            Command::SetModel { provider, model_id } => {
                session.set_model(&provider, &model_id).await.map_err(failure)?;
                Ok(json!({"model": model_json(&session)}))
            }
            Command::CycleModel { reverse } => {
                let changed = session.cycle_favorite_model(reverse).await.map_err(failure)?;
                Ok(json!({"model": changed.map(|_| model_json(&session))}))
            }
            Command::GetAvailableThinkingLevels => {
                let levels: Vec<&str> = session.available_thinking_levels().iter().map(|level| level.as_str()).collect();
                Ok(json!({"levels": levels, "current": session.thinking_level().map(|level| level.as_str())}))
            }
            Command::SetThinkingLevel { level } => {
                let level: ThinkingLevel = level.parse().map_err(|error: crate::thinking::UnknownThinkingLevel| error.to_string())?;
                let level = session.set_thinking_level(level).await.map_err(failure)?;
                Ok(json!({"level": level.as_str()}))
            }
            Command::CycleThinkingLevel => {
                let level = session.cycle_thinking_level().await.map_err(failure)?;
                Ok(json!({"level": level.map(|level| level.as_str())}))
            }
            Command::Compact { custom_instructions } => {
                let result = session.compact(custom_instructions.as_deref()).await.map_err(failure)?;
                serde_json::to_value(result).map_err(|error| error.to_string())
            }
            Command::SetAutoCompaction { enabled } => {
                session.set_auto_compaction_enabled(enabled);
                Ok(Value::Null)
            }
            Command::Bash { command, exclude_from_context } => {
                let result = session.run_terminal_command(&command, !exclude_from_context).await.map_err(failure)?;
                serde_json::to_value(result).map_err(|error| error.to_string())
            }
            Command::AbortBash => {
                session.cancel_terminal_command();
                Ok(Value::Null)
            }
            Command::Slash { text } => self.run_command(&text).await,
            Command::Reload => Ok(json!({"summary": session.reload().await.map_err(failure)?.format()})),
            Command::NewSession => Ok(self.adopt(session.switch_to(SessionTarget::New).await.map_err(failure)?).await),
            Command::SwitchSession { session_id, session_path } => {
                let target = match (session_path, session_id) {
                    (Some(path), _) => SessionTarget::File(path),
                    (None, Some(id)) => SessionTarget::Resume(id),
                    (None, None) => return Err("switch_session needs sessionId or sessionPath".to_owned()),
                };
                Ok(self.adopt(session.switch_to(target).await.map_err(failure)?).await)
            }
            Command::Fork { entry_id } => Ok(self.adopt(session.fork(entry_id.as_deref()).await.map_err(failure)?).await),
            Command::Branch { entry_id, summarize, custom_instructions } => {
                let result = session.branch_to(&entry_id, summarize, custom_instructions.as_deref(), false).await.map_err(failure)?;
                serde_json::to_value(result).map_err(|error| error.to_string())
            }
            Command::SetLabel { entry_id, label } => {
                let entry = session.set_label(&entry_id, label.as_deref()).await.map_err(failure)?;
                Ok(json!({"entry": entry}))
            }
            Command::SetSessionName { name } => Ok(json!({"name": session.set_session_name(&name).await.map_err(failure)?})),
            Command::Export { format, path, include_jsonl, include_system } => {
                let format = match format {
                    Some(format) => format.parse::<ExportFormat>()?,
                    None => path.as_ref().and_then(|path| path.extension()).and_then(|extension| extension.to_str()?.parse().ok()).unwrap_or_default(),
                };
                let report = session.export_report(format, path.as_deref(), HtmlExportOptions { include_jsonl, include_system }).map_err(failure)?;
                Ok(match report.warning {
                    Some(warning) => json!({"path": report.path, "warning": warning}),
                    None => json!({"path": report.path}),
                })
            }
            Command::ExtensionUiResponse { request_id, value } => {
                if self.ui.answer(&request_id, value) {
                    Ok(Value::Null)
                } else {
                    Err(format!("No question is waiting with id {request_id}"))
                }
            }
        }
    }

    /// An answer to input that never became a command. There is no id to echo back: the id is
    /// inside the bytes that could not be read.
    fn reject(self: &Arc<Self>, message: &str) {
        self.respond(&Value::Null, "parse", Err(message.to_owned()));
    }

    /// Read one line. Commands run one at a time through `queue`, in the order they arrived;
    /// the few that must be heard while another runs get their own task.
    fn dispatch(self: &Arc<Self>, line: &str, queue: &mpsc::UnboundedSender<Queued>) {
        // The bound is applied where the bytes arrive, in `read_line`, so a line that reached here
        // is one that was actually read.
        let value: Value = match serde_json::from_str(line) {
            Ok(Value::Object(object)) => Value::Object(object),
            Ok(_) => return self.respond(&Value::Null, "parse", Err("A command must be a JSON object".to_owned())),
            Err(error) => return self.respond(&Value::Null, "parse", Err(format!("Could not parse the command: {error}"))),
        };
        let id = value.get("id").cloned().unwrap_or(Value::Null);
        let name = value.get("type").and_then(Value::as_str).unwrap_or("parse").to_owned();
        let command: Command = match serde_json::from_value(value) {
            Ok(command) => command,
            Err(error) => return self.respond(&id, &name, Err(format!("Invalid command: {error}"))),
        };
        if command.cuts_in() {
            let server = Arc::clone(self);
            let mut tasks = self.cutting_in.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            // Forget the ones that are done.
            while tasks.try_join_next().is_some() {}
            tasks.spawn(async move {
                let reply = server.handle(command).await;
                server.respond(&id, &name, reply);
            });
        } else {
            let _ = queue.send((id, name, command));
        }
    }
}

/// One line of the client's input, read to the bound and no further.
///
/// Not `AsyncBufReadExt::lines`, for two reasons. That iterator fails when a line is not UTF-8, and
/// `serve` passed the failure on, which ended an RPC session that had done nothing wrong: one stray
/// byte from a client -- a terminal that sent a control character, a script that piped a whole
/// directory of files at it -- took the run down with it, with no answer written and no session
/// closed. And `MAX_RECORD_BYTES` was checked *after* the whole line had been buffered, so the
/// limit on a command was really a limit on how much memory a client could ask Tau to hold. The
/// bytes are counted as they arrive here, and the rest of an over-long line is read and thrown away
/// so that the next command is still found.
async fn read_line(input: &mut (impl AsyncBufRead + Unpin), buffer: &mut Vec<u8>, limit: usize) -> std::io::Result<Received> {
    buffer.clear();
    let mut too_long = false;
    loop {
        let (finished, consumed) = {
            let available = input.fill_buf().await?;
            if available.is_empty() {
                // The input ended with a line that had no newline. It was sent to be read.
                if buffer.is_empty() {
                    return Ok(Received::End);
                }
                (true, 0)
            } else {
                let newline = available.iter().position(|byte| *byte == b'\n');
                let text_end = newline.unwrap_or(available.len());
                let room = limit.saturating_sub(buffer.len());
                let take = text_end.min(room);
                buffer.extend_from_slice(&available[..take]);
                too_long |= take < text_end;
                (newline.is_some(), text_end + usize::from(newline.is_some()))
            }
        };
        input.consume(consumed);
        if finished {
            if too_long {
                return Ok(Received::TooLong);
            }
            return Ok(match String::from_utf8(std::mem::take(buffer)) {
                Ok(text) => Received::Text(text),
                Err(_) => Received::NotUtf8,
            });
        }
    }
}

/// Serve `session` over JSON lines until the input ends.
pub async fn serve<R, W>(session: CodingSession, mut input: R, mut output: W) -> std::io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (out, mut lines) = mpsc::unbounded_channel::<Option<String>>();
    let writer = tokio::spawn(async move {
        // `None` ends the output: senders live on inside the session and its tasks.
        while let Some(Some(line)) = lines.recv().await {
            output.write_all(line.as_bytes()).await?;
            output.write_all(b"\n").await?;
            output.flush().await?;
        }
        Ok::<(), std::io::Error>(())
    });
    let ui = Arc::new(RpcUi { out: out.clone(), pending: Mutex::new(HashMap::new()), next_id: AtomicU64::new(1) });
    session.set_ui(ui.clone());
    let (queue, mut queued) = mpsc::unbounded_channel::<Queued>();
    let server = Arc::new(Server {
        session: Mutex::new(session.clone()),
        out: out.clone(),
        ui,
        forwarder: Mutex::new(None),
        cutting_in: Mutex::new(tokio::task::JoinSet::new()),
    });
    server.forward_events(&session);
    let worker = {
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            while let Some((id, name, command)) = queued.recv().await {
                let reply = server.handle(command).await;
                server.respond(&id, &name, reply);
            }
        })
    };

    let mut buffer = Vec::new();
    loop {
        match read_line(&mut input, &mut buffer, MAX_RECORD_BYTES).await? {
            Received::End => break,
            Received::Text(line) => {
                if !line.trim().is_empty() {
                    server.dispatch(&line, &queue);
                }
            }
            Received::TooLong => server.reject("The command is longer than 16 MiB"),
            Received::NotUtf8 => server.reject("The command is not valid UTF-8"),
        }
    }
    // The client is gone. Finish the commands it sent, then stop the agent, let it settle,
    // and flush what it still has to say.
    drop(queue);
    let _ = worker.await;
    let mut cutting_in = std::mem::take(&mut *server.cutting_in.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
    while cutting_in.join_next().await.is_some() {}
    let closing = server.session().close().await;
    // The session's last words, `session_shutdown` among them, are written before the
    // output ends.
    server.stop_forwarding().await;
    let _ = out.send(None);
    writer.await.map_err(std::io::Error::other)??;
    closing.map(|_| ()).map_err(std::io::Error::other)
}

/// The name of every command, as a client writes it.
#[cfg(test)]
pub(crate) fn command_names() -> Vec<String> {
    // serde names every command when it meets one it does not know.
    let error = serde_json::from_value::<Command>(json!({"type": "no_such_command"})).err().map(|error| error.to_string()).unwrap_or_default();
    error.split("expected one of").nth(1).unwrap_or_default().split('`').skip(1).step_by(2).map(str::to_owned).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tau_ai::providers::fake::{FakeProvider, FakeTurn};
    use tokio::io::{AsyncReadExt, BufReader, duplex};

    use crate::catalog::Catalog;
    use crate::config::Config;
    use crate::paths::TauPaths;
    use crate::session::SessionOptions;

    const PROVIDERS: &str = "[[providers]]\nname = \"fake\"\nkind = \"openai-compatible\"\nbase_url = \"http://localhost:1\"\nmodels = [\"fake-model\"]\n";

    async fn session(root: &std::path::Path, turns: Vec<FakeTurn>) -> CodingSession {
        let base = root.canonicalize().unwrap();
        std::fs::create_dir_all(base.join("project")).unwrap();
        let (parsed, _) = Config::parse(PROVIDERS, "test").unwrap();
        let catalog = Catalog::builtin().unwrap().with_user_tables(parsed.providers).unwrap();
        let config = Config { session_naming: Some(false), offline: Some(true), ..Config::default() };
        let mut options = SessionOptions::new(TauPaths::new(base.join(".tau"), base.join(".agents")), base.join("project"), config, catalog);
        options.provider = Some("fake".to_owned());
        options.provider_override = Some(Arc::new(FakeProvider::new(turns)));
        CodingSession::open(options).await.unwrap()
    }

    /// Send the lines, close the input, and return everything the server wrote.
    async fn exchange(session: CodingSession, lines: &[Value], settle: bool) -> Vec<Value> {
        let (mut client, server_input) = duplex(1 << 20);
        let (server_output, mut client_output) = duplex(1 << 20);
        let watcher = session.clone();
        let server = tokio::spawn(serve(session, BufReader::new(server_input), server_output));
        for line in lines {
            client.write_all(format!("{line}\n").as_bytes()).await.unwrap();
        }
        if settle {
            // The prompt has started once its message is in the conversation. Then wait for
            // the run to end.
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
            while watcher.messages().is_empty() {
                assert!(tokio::time::Instant::now() < deadline, "the prompt never started");
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            watcher.wait_idle().await;
        }
        drop(client);
        server.await.unwrap().unwrap();
        let mut text = String::new();
        client_output.read_to_string(&mut text).await.unwrap();
        text.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    }

    fn response(written: &[Value], id: u64) -> &Value {
        written.iter().find(|value| value["type"] == "response" && value["id"] == id).unwrap_or_else(|| panic!("no response {id} in {written:?}"))
    }

    #[tokio::test]
    async fn a_prompt_is_answered_and_its_events_are_streamed() {
        let root = tempfile::tempdir().unwrap();
        let session = session(root.path(), vec![FakeTurn::text("hello from tau")]).await;
        let lines = [json!({"id": 1, "type": "prompt", "message": "hi"})];
        let written = exchange(session, &lines, true).await;
        assert_eq!(response(&written, 1)["data"]["outcome"], "started");
        let kinds: Vec<&str> = written.iter().filter_map(|value| value["type"].as_str()).collect();
        for expected in ["agent_start", "message_end", "agent_end", "agent_settled", "session_shutdown"] {
            assert!(kinds.contains(&expected), "{expected} missing from {kinds:?}");
        }
        let answer = written.iter().rev().find(|value| value["type"] == "message_end").unwrap();
        assert_eq!(answer["message"]["role"], "assistant");
        assert_eq!(answer["message"]["content"][0]["text"], "hello from tau");
    }

    #[tokio::test]
    async fn a_client_written_for_pi_finds_the_names_it_knows() {
        let root = tempfile::tempdir().unwrap();
        let session = session(root.path(), vec![FakeTurn::text("first answer")]).await;
        let mut events = session.subscribe();
        session.prompt("question one", PromptOptions::default()).await.unwrap();
        events.until_settled().await;

        let page = root.path().join("out.html");
        let lines = [json!({"id": 1, "type": "get_fork_messages"}), json!({"id": 2, "type": "export_html", "outputPath": page})];
        let written = exchange(session, &lines, false).await;
        let messages = response(&written, 1)["data"]["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["text"], "question one");
        assert!(messages[0]["entryId"].is_string());
        assert!(response(&written, 2)["data"]["path"].as_str().unwrap().ends_with("out.html"));
        assert!(std::fs::read_to_string(&page).unwrap().contains("first answer"));
    }

    #[tokio::test]
    async fn entries_can_be_asked_for_from_the_last_one_the_client_has() {
        let root = tempfile::tempdir().unwrap();
        let session = session(root.path(), vec![FakeTurn::text("first answer")]).await;
        let mut events = session.subscribe();
        session.prompt("question one", PromptOptions::default()).await.unwrap();
        events.until_settled().await;
        let all = session.entries();
        let (first, last) = (all[0].id.clone(), all[all.len() - 1].id.clone());

        let lines = [
            json!({"id": 1, "type": "get_entries"}),
            json!({"id": 2, "type": "get_entries", "since": first}),
            json!({"id": 3, "type": "get_entries", "since": last}),
            json!({"id": 4, "type": "get_entries", "since": "no-such-entry"}),
        ];
        let written = exchange(session, &lines, false).await;
        let ids = |id: u64| -> Vec<String> {
            response(&written, id)["data"]["entries"].as_array().unwrap().iter().map(|entry| entry["id"].as_str().unwrap().to_owned()).collect()
        };
        let every: Vec<String> = all.iter().map(|entry| entry.id.clone()).collect();
        assert_eq!(ids(1), every);
        assert_eq!(ids(2), every[1..]);
        assert!(ids(3).is_empty());
        assert_eq!(response(&written, 3)["data"]["leafId"], last.as_str());
        assert_eq!(
            (response(&written, 4)["success"].as_bool(), response(&written, 4)["error"].as_str()),
            (Some(false), Some("Entry not found: no-such-entry"))
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_last_thing_written_is_that_the_session_closed() {
        // On several threads, as the program runs: the end of the output must not overtake
        // the session's last event.
        for _ in 0..40 {
            let root = tempfile::tempdir().unwrap();
            let session = session(root.path(), Vec::new()).await;
            let written = exchange(session, &[json!({"id": 1, "type": "get_state"})], false).await;
            assert_eq!(written.last().unwrap()["type"], "session_shutdown", "{written:?}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_session_that_is_left_says_so_before_the_next_one_is_named() {
        let root = tempfile::tempdir().unwrap();
        let session = session(root.path(), Vec::new()).await;
        let first = session.session_id();
        let written = exchange(session, &[json!({"id": 1, "type": "new_session"}), json!({"id": 2, "type": "get_state"})], false).await;
        let kinds: Vec<&str> = written.iter().map(|line| line["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["session_shutdown", "response", "response", "session_shutdown"], "{written:?}");
        let next = response(&written, 1)["data"]["sessionId"].as_str().unwrap();
        assert_ne!(next, first);
        assert_eq!(response(&written, 2)["data"]["sessionId"], next);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn every_way_of_leaving_a_session_says_so_before_the_next_one_is_named() {
        let root = tempfile::tempdir().unwrap();
        let session = session(root.path(), vec![FakeTurn::text("an answer")]).await;
        let first = session.session_id();
        let mut events = session.subscribe();
        session.prompt("a question", PromptOptions::default()).await.unwrap();
        events.until_settled().await;
        let lines = [
            json!({"id": 1, "type": "new_session"}),
            json!({"id": 2, "type": "switch_session", "sessionId": first}),
            json!({"id": 3, "type": "fork"}),
            json!({"id": 4, "type": "get_state"}),
        ];
        let written = exchange(session, &lines, false).await;
        let kinds: Vec<&str> = written.iter().map(|line| line["type"].as_str().unwrap()).collect();
        let expected = ["session_shutdown", "response", "session_shutdown", "response", "session_shutdown", "response", "response", "session_shutdown"];
        assert_eq!(kinds, expected, "{written:?}");
        assert_eq!(response(&written, 2)["data"]["sessionId"], first.as_str());
        let forked = response(&written, 3)["data"]["sessionId"].as_str().unwrap();
        assert_ne!(forked, first);
        assert_eq!(response(&written, 4)["data"]["sessionId"], forked);
    }

    /// The bytes of the input, read to a bound of one's own.
    async fn received(bytes: &[&[u8]], limit: usize) -> (Received, Received) {
        let joined: Vec<u8> = bytes.concat();
        let mut input = BufReader::new(&joined[..]);
        let mut buffer = Vec::new();
        let first = read_line(&mut input, &mut buffer, limit).await.unwrap();
        let second = read_line(&mut input, &mut buffer, limit).await.unwrap();
        (first, second)
    }

    #[tokio::test]
    async fn the_line_bound_is_applied_while_the_bytes_arrive() {
        // A line over the bound is refused, and the line after it is still found -- which is what
        // makes this a bound rather than a refusal to read anything more.
        assert_eq!(received(&[b"aaaaaaaaaaaaaaaaaaaa\nbbbb\n"], 8).await, (Received::TooLong, Received::Text("bbbb".to_owned())));
        // The bound counts the bytes of one line, not of the stream.
        assert_eq!(received(&[b"aaaa\nbbbb\n"], 8).await, (Received::Text("aaaa".to_owned()), Received::Text("bbbb".to_owned())));
        // Exactly at the bound is not over it.
        assert_eq!(received(&[b"aaaaaaaa\n"], 8).await, (Received::Text("aaaaaaaa".to_owned()), Received::End));
        // A last line with no newline after it was still sent to be read.
        assert_eq!(received(&[b"tail"], 8).await, (Received::Text("tail".to_owned()), Received::End));
        assert_eq!(received(&[], 8).await, (Received::End, Received::End));
        // Not UTF-8 is its own answer: the difference between "I cannot read what you sent" and "I
        // read it and it is not a command" is the difference between a client bug and a typo.
        assert_eq!(received(&[&[0xff, 0xfe, b'\n'], b"{\"type\":\"get_state\",\"id\":\"x\"}\n"], 128).await.0, Received::NotUtf8);
    }

    /// One stray byte from a client used to end the session. `AsyncBufReadExt::lines` fails on bytes
    /// that are not UTF-8, `serve` passed that error on, and everything after the byte -- the
    /// command that was next, the session's close, its last events -- never happened. The client saw
    /// a broken pipe, and Tau had stopped listening to a client that had done nothing worse than
    /// send a byte.
    #[tokio::test]
    async fn a_line_that_is_not_utf8_is_answered_and_the_session_carries_on() {
        let root = tempfile::tempdir().unwrap();
        let session = session(root.path(), vec![FakeTurn::text("ok")]).await;
        let (mut client, server_input) = duplex(1 << 16);
        let (server_output, mut client_output) = duplex(1 << 16);
        let server = tokio::spawn(serve(session, BufReader::new(server_input), server_output));

        client.write_all(&[0xff, 0xfe, b'\n']).await.unwrap();
        let asked = json!({"type": "get_session_stats", "id": "after"});
        client.write_all(format!("{asked}\n").as_bytes()).await.unwrap();
        drop(client);
        let mut text = String::new();
        tokio::time::timeout(std::time::Duration::from_secs(30), client_output.read_to_string(&mut text))
            .await
            .expect("the server never stopped writing")
            .unwrap();
        let written: Vec<Value> = text.lines().filter_map(|line| serde_json::from_str(line).ok()).collect();
        let refused: Vec<&Value> = written.iter().filter(|value| value["command"] == "parse" && value["success"] == false).collect();
        assert_eq!(refused.len(), 1, "the bad bytes were answered, once: {written:?}");
        assert!(refused[0]["error"].to_string().contains("not valid UTF-8"), "{:?}", refused[0]);
        assert!(written.iter().any(|value| value["id"] == "after"), "the command after the bad bytes was answered");
        assert!(server.await.unwrap().is_ok(), "and the session closed rather than failed");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_command_that_cuts_in_is_answered_before_the_session_closes() {
        // Each of the commands that are handled at once, whatever else is going on.
        let commands = [
            json!({"id": 9, "type": "follow_up", "message": "hello"}),
            json!({"id": 9, "type": "steer", "message": "hello"}),
            json!({"id": 9, "type": "abort"}),
            json!({"id": 9, "type": "abort_bash"}),
            json!({"id": 9, "type": "extension_ui_response", "requestId": "nobody-asked", "value": true}),
        ];
        for command in &commands {
            assert!(serde_json::from_value::<Command>(command.clone()).unwrap().cuts_in(), "{command}");
            for _ in 0..12 {
                let root = tempfile::tempdir().unwrap();
                let session = session(root.path(), vec![FakeTurn::text("an answer")]).await;
                // The client sends the command and goes away.
                let written = exchange(session, std::slice::from_ref(command), false).await;
                // An answer to a question nobody asked is refused, and the refusal is an answer.
                let succeeds = command["type"] != "extension_ui_response";
                assert_eq!(response(&written, 9)["success"], succeeds, "{written:?}");
                assert_eq!(written.last().unwrap()["type"], "session_shutdown", "{written:?}");
            }
        }
    }

    #[test]
    fn the_reference_lists_every_command_and_no_other() {
        let reference = include_str!("../../../docs/reference/rpc.md");
        let names = command_names();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        assert!(names.len() > 25, "{names:?}");
        for name in &names {
            assert!(reference.contains(&format!("`{name}`")), "the command {name} is missing from the RPC reference");
        }
        for row in reference.lines().filter(|line| line.starts_with("| `")) {
            let first = row.split('`').nth(1).unwrap();
            // One table lists the kinds of question an extension can ask, not commands.
            if !["method", "select", "confirm", "input"].contains(&first) {
                assert!(names.contains(&first), "the RPC reference lists {first}, which is not a command");
            }
        }
    }

    #[tokio::test]
    async fn state_models_commands_and_errors_have_plain_answers() {
        let root = tempfile::tempdir().unwrap();
        let session = session(root.path(), Vec::new()).await;
        let id = session.session_id();
        let lines = [
            json!({"id": 1, "type": "get_state"}),
            json!({"id": 2, "type": "set_session_name", "name": "  RPC   test "}),
            json!({"id": 3, "type": "run_command", "text": "/session"}),
            json!({"id": 4, "type": "set_model", "provider": "fake", "modelId": "missing"}),
            json!({"id": 5, "type": "no_such_command"}),
            json!({"id": 6, "type": "get_commands"}),
            json!({"id": 7, "type": "bash", "command": "echo from rpc", "excludeFromContext": true}),
            json!({"id": 8, "type": "new_session"}),
            json!("not an object"),
        ];
        let written = exchange(session, &lines, false).await;
        let state = &response(&written, 1)["data"];
        assert_eq!((state["sessionId"].as_str(), state["isStreaming"].as_bool()), (Some(id.as_str()), Some(false)));
        assert_eq!(state["model"]["id"], "fake-model");
        assert_eq!(response(&written, 2)["data"]["name"], "RPC test");
        assert!(response(&written, 3)["data"]["output"].as_str().unwrap().contains("Model: fake/fake-model"));
        let failed = response(&written, 4);
        assert_eq!(failed["success"], false);
        assert!(failed["error"].as_str().unwrap().contains("missing"));
        assert_eq!(response(&written, 5)["success"], false);
        assert!(response(&written, 6)["data"]["commands"].as_array().unwrap().iter().any(|command| command["name"] == "compact"));
        let bash = &response(&written, 7)["data"];
        assert_eq!(
            (bash["output"].as_str().map(str::trim), bash["exitCode"].as_i64(), bash["addedToContext"].as_bool()),
            (Some("from rpc"), Some(0), Some(false))
        );
        assert_ne!(response(&written, 8)["data"]["sessionId"], id.as_str());
        assert!(written.iter().any(|value| value["command"] == "parse" && value["success"] == false));
    }
}
