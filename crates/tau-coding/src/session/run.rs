//! Running the agent: input, queued messages, persistence, compaction, recovery and naming.
//!
//! One run, as a frontend sees it:
//!
//! ```text
//! agent_start .. turn_start .. message_* .. tool_execution_* .. turn_end .. agent_end
//!   [compaction_start .. compaction_end]         when the context was too large
//!   [auto_retry_start .. (another run) .. auto_retry_end]
//! agent_settled                                  nothing is in flight any more
//! ```

use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Weak};

use futures_util::{FutureExt, StreamExt};
use serde_json::Value;
use tau_agent::message::{BashExecutionMessage, CustomMessage};
use tau_agent::session::EntryKind;
use tau_agent::{AgentEvent, AgentHooks, AgentMessage, EventListener, ToolContext, ToolGate, ToolOutcome, TurnSettings};
use tau_ai::{
    AssistantMessageEvent, BoxFuture, CancellationToken, ContentBlock, ImageContent, Message, Reasoning, StreamRequest, ToolCall, UserContent, UserMessage,
    now_ms,
};

use super::telling::Settling;
use super::{CallbackKind, CodingSession, NamedExtension, SessionError, Shared, Telling, lock};
use crate::commands::{CommandOutcome, parse_terminal_command};
use crate::compaction::{CompactionReason, Summarizer, plan_compaction};
use crate::context_window::is_context_overflow;
use crate::events::{CompactionResult, NoticeLevel, SessionEvent};
use crate::extensions::{ExtensionContext, InputAction, InputEvent, InputSource};
use crate::prompt_templates::expand_prompt_template;
use crate::session_manager::normalize_session_name;
use crate::skills::expand_skill_command;
use crate::tools::bash::run_command;

pub(crate) const SESSION_NAME_SYSTEM_PROMPT: &str =
    "You write concise coding-agent session names. Reply with only a short title, maximum four words, no quotes, no punctuation-only output.";

/// What the model is asked, to get a name for a session from its first message.
pub(crate) fn session_name_request(first_message: &str) -> String {
    format!("Create a concise session name for this first user message. Use at most four words.\n\nUser message:\n{first_message}")
}
const NAME_SOURCE_MAX_CHARS: usize = 2_000;
const NAME_MAX_WORDS: usize = 6;

/// What to do with a message sent while the agent is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamingBehavior {
    /// Show it to the agent after its current turn.
    Steer,
    /// Run it once the agent would otherwise stop.
    FollowUp,
}

/// How a prompt is sent.
#[derive(Debug, Clone, Default)]
pub struct PromptOptions {
    /// Without this, a prompt sent while the agent runs is refused.
    pub streaming_behavior: Option<StreamingBehavior>,
    pub source: InputSource,
    pub images: Vec<ImageContent>,
    /// Send the text as it is: no prompt template or skill expansion.
    pub raw: bool,
}

/// What became of a prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptOutcome {
    /// A run started. Its events follow, ending with `agent_settled`.
    Started,
    /// The agent is running; the message waits its turn.
    Queued,
    /// An extension dealt with the input. The text, if any, is for the user.
    Handled(Option<String>),
}

/// A shell command the user ran from the prompt.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalCommandResult {
    pub command: String,
    pub output: String,
    pub exit_code: Option<i32>,
    pub cancelled: bool,
    pub added_to_context: bool,
}

impl TerminalCommandResult {
    pub fn ok(&self) -> bool {
        self.exit_code == Some(0)
    }
}

/// What a line of input turned out to be.
#[derive(Debug, Clone)]
pub enum Submission {
    Command(CommandOutcome),
    Terminal(TerminalCommandResult),
    Prompt(PromptOutcome),
}

enum RunStart {
    Prompt(Box<AgentMessage>),
    Continue,
}

/// What a session does once it has finished something.
enum Released {
    /// A message was waiting: the session stays busy, and runs it.
    Next(Box<AgentMessage>),
    /// Nothing was waiting: the session is free. After a run, with the telling of
    /// `agent_settled` that has begun.
    Free(Option<Settling>),
}

/// Takes the cancel signal of a shell command off the list when the command is over,
/// however it ends.
struct TerminalSlot<'a> {
    session: &'a CodingSession,
    number: u64,
}

impl Drop for TerminalSlot<'_> {
    fn drop(&mut self) {
        lock(&self.session.shared.run).terminal.retain(|(number, _)| *number != self.number);
        self.session.shared.idle.notify_waiters();
    }
}

/// A session name from model output or a user message: a few plain words.
pub(crate) fn sanitize_session_name(text: &str) -> Option<String> {
    let strip = |word: &str| word.trim_matches(|ch: char| ch.is_ascii_punctuation() || "“”‘’".contains(ch)).to_owned();
    let words: Vec<String> = text.split_whitespace().map(strip).filter(|word| !word.is_empty()).take(NAME_MAX_WORDS).collect();
    Some(normalize_session_name(&words.join(" "))).filter(|name| !name.is_empty())
}

/// The session's side of the agent loop.
pub(crate) struct SessionHooks {
    pub shared: Weak<Shared>,
}

impl AgentHooks for SessionHooks {
    fn before_turn<'a>(&'a self, _settings: &'a mut TurnSettings, signal: &'a CancellationToken) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            // The loop reads the transcript after this hook, so a compaction here takes effect
            // for the request that is about to be made, in the middle of a long run too.
            if let Some(session) = CodingSession::from_weak(&self.shared) {
                session.compact_if_needed(signal).await;
            }
        })
    }

    // An extension that can change what passes through it may be there to hold something
    // back. So when one of these hooks fails, what it was handling does not pass: the request
    // is not sent, the call is not run, the result is not shown to the model.

    fn transform_context<'a>(&'a self, messages: Vec<Message>, _signal: &'a CancellationToken) -> BoxFuture<'a, Result<Vec<Message>, String>> {
        Box::pin(async move {
            let Some(session) = CodingSession::from_weak(&self.shared) else { return Err(SESSION_GONE.to_owned()) };
            session.filter_request(messages).await
        })
    }

    fn before_tool_call<'a>(&'a self, call: &'a ToolCall, _signal: &'a CancellationToken) -> BoxFuture<'a, ToolGate> {
        Box::pin(async move {
            let Some(session) = CodingSession::from_weak(&self.shared) else { return ToolGate::Block(SESSION_GONE.to_owned()) };
            for NamedExtension { name, extension } in &session.shared.extensions {
                let context = ExtensionContext::new(session.clone(), name);
                match session.guarded(name, "a tool call", || extension.before_tool_call(call, &context)).await {
                    Some(ToolGate::Allow) => {}
                    Some(ToolGate::Block(reason)) => return ToolGate::Block(reason),
                    // A gate that failed has not said yes.
                    None => {
                        return ToolGate::Block(format!("The extension {name} failed while checking this tool call, so the call was not run."));
                    }
                }
            }
            ToolGate::Allow
        })
    }

    fn after_tool_call<'a>(&'a self, call: &'a ToolCall, mut outcome: ToolOutcome) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            let Some(session) = CodingSession::from_weak(&self.shared) else { return ToolOutcome::error(SESSION_GONE) };
            for NamedExtension { name, extension } in &session.shared.extensions {
                let context = ExtensionContext::new(session.clone(), name);
                outcome =
                    match session.call_extension(name, "a tool result", CallbackKind::Ordinary, || extension.after_tool_call(call, outcome, &context)).await {
                        Some(outcome) => outcome,
                        None => {
                            return ToolOutcome::error(format!(
                                "The extension {name} failed while handling the result of this tool call, so the result is withheld. \
                             The call may have run: check before repeating it."
                            ));
                        }
                    };
            }
            outcome
        })
    }
}

const SESSION_GONE: &str = "The session was closed.";

/// Lets go of the session if the task that holds it busy ends without doing so itself. Only a
/// panic in Tau's own code gets here; without this the session would stay busy for good.
pub(super) struct Release {
    pub(super) session: CodingSession,
    /// Whether a run was in flight, which ends with `agent_settled`.
    pub(super) settles: bool,
    /// Whether the session was let go of already, and subscribers told that it settled.
    pub(super) released: bool,
    pub(super) done: bool,
}

impl Drop for Release {
    fn drop(&mut self) {
        if self.done || self.released {
            return;
        }
        let session = self.session.clone();
        let final_error = Some("Tau stopped because of an internal error.".to_owned());
        let retry_end = SessionEvent::AutoRetryEnd { success: false, attempt: 1, final_error };
        // What had begun gets its end, so that no frontend goes on waiting for it. The
        // session is let go of, subscribers are told and the telling of the extensions
        // begins in one step, under the run lock, as when a run ends well: nothing of a
        // later run and no `session_shutdown` can come in between.
        let (retrying, settling) = {
            let mut run = lock(&session.shared.run);
            run.active = false;
            // Only the driver commits a name. Drop any request it didn't consume.
            run.naming = None;
            let retrying = std::mem::take(&mut run.retrying);
            session.notice(NoticeLevel::Error, "Tau stopped what it was doing because of an internal error. What was done so far is saved.");
            if retrying {
                session.publish(retry_end.clone());
            }
            let settling = self.settles.then(|| {
                session.publish(SessionEvent::AgentSettled);
                session.begin_telling()
            });
            (retrying, settling)
        };
        session.shared.idle.notify_waiters();
        // Extensions hear it too. This runs while a task unwinds, so on a task of its own.
        if (retrying || settling.is_some())
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move {
                if retrying {
                    session.tell_extensions(&retry_end).await;
                }
                if let Some(settling) = settling {
                    session.tell_settled(&settling.telling).await;
                }
            });
        }
    }
}

/// Hears every agent event first: saves messages, then passes the event on.
pub(crate) struct SessionListener {
    pub shared: Weak<Shared>,
}

impl EventListener for SessionListener {
    fn on_event<'a>(&'a self, event: &'a AgentEvent) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Some(session) = CodingSession::from_weak(&self.shared) {
                session.handle_agent_event(event).await;
            }
        })
    }
}

impl CodingSession {
    // ----- input -----

    /// Handle one line of input the way the prompt box does: `!command` runs in the shell,
    /// `/command` runs a command, anything else goes to the agent.
    pub async fn submit(&self, text: &str, options: PromptOptions) -> Result<Submission, SessionError> {
        if let Some(terminal) = parse_terminal_command(text) {
            return Ok(Submission::Terminal(self.run_terminal_command(&terminal.command, terminal.add_to_context).await?));
        }
        match self.run_command(text).await? {
            CommandOutcome::NotACommand => Ok(Submission::Prompt(self.prompt(text, options).await?)),
            outcome => Ok(Submission::Command(outcome)),
        }
    }

    /// Expand a prompt template (`/name args`) or a skill (`/skill:name request`).
    pub fn expand_prompt_text(&self, text: &str) -> Result<String, SessionError> {
        let core = self.core();
        if let Some(expanded) = expand_prompt_template(text, &core.resources.prompt_templates) {
            return Ok(expanded);
        }
        Ok(expand_skill_command(text, &core.resources.skills)?.unwrap_or_else(|| text.to_owned()))
    }

    /// The expansion of `text` when it names a prompt template that asks to be edited first, and
    /// `None` for everything else -- an ordinary message, a command, a template that wants sending.
    ///
    /// A frontend asks this before sending, so the template's own file decides whether its text is
    /// a message or a starting point. `/edit` asks nothing, and edits any template once.
    pub fn template_to_edit(&self, text: &str) -> Option<String> {
        let core = self.core();
        let invocation = crate::prompt_templates::parse_invocation(text, &core.resources.prompt_templates)?;
        if !invocation.template.edit {
            return None;
        }
        crate::prompt_templates::expand_prompt_template(text, &core.resources.prompt_templates)
    }

    /// Send a message to the agent. Returns as soon as the run has started or the message is
    /// queued; the events tell the rest.
    pub async fn prompt(&self, text: &str, options: PromptOptions) -> Result<PromptOutcome, SessionError> {
        // Its extensions have heard session_shutdown: none of their input hooks is called,
        // and no hook can answer for a session that takes nothing more.
        if self.is_closed() {
            return Err(SessionError::Closed);
        }
        let mut text = text.to_owned();
        for NamedExtension { name, extension } in &self.shared.extensions {
            if self.is_closed() {
                return Err(SessionError::Closed);
            }
            let context = ExtensionContext::new(self.clone(), name);
            let input = InputEvent { text: text.clone(), source: options.source, while_running: self.is_running() };
            let action = self.guarded(name, "input", || extension.on_input(&input, &context)).await;
            if self.is_closed() {
                return Err(SessionError::Closed);
            }
            match action {
                Some(InputAction::Transform(replacement)) => text = replacement,
                Some(InputAction::Handled(message)) => return Ok(PromptOutcome::Handled(message)),
                Some(InputAction::Continue) => {}
                None => {
                    let message = format!("The extension {name} failed while handling this input, so it was not sent.");
                    return Ok(PromptOutcome::Handled(Some(message)));
                }
            }
        }
        let text = if options.raw { text } else { self.expand_prompt_text(&text)? };
        let content = if options.images.is_empty() {
            UserContent::Text(text)
        } else {
            let mut blocks = vec![ContentBlock::text(text)];
            blocks.extend(options.images.into_iter().map(ContentBlock::Image));
            UserContent::Blocks(blocks)
        };
        self.start_or_queue(AgentMessage::User(UserMessage::new(content)), options.streaming_behavior).await
    }

    /// Run the agent on the transcript as it stands, for example after resuming a session
    /// whose last message has no answer.
    pub async fn continue_run(&self) -> Result<PromptOutcome, SessionError> {
        if self.is_closed() {
            return Err(SessionError::Closed);
        }
        if !self.is_running() {
            self.finish_telling().await;
        }
        if !self.claim()? {
            return Err(SessionError::Busy("Tau is already working.".to_owned()));
        }
        self.start_run(RunStart::Continue);
        Ok(PromptOutcome::Started)
    }

    /// Send a user message on behalf of an extension.
    pub async fn send_user_message(&self, text: &str, behavior: StreamingBehavior) -> Result<PromptOutcome, SessionError> {
        let options = PromptOptions { streaming_behavior: Some(behavior), source: InputSource::Extension, ..PromptOptions::default() };
        self.prompt(text, options).await
    }

    /// Add a message from an extension to the conversation. With `trigger_turn` the agent
    /// answers it; without, it is context for whatever comes next.
    pub async fn send_custom_message(
        &self,
        custom_type: &str,
        content: impl Into<UserContent>,
        display: bool,
        details: Value,
        trigger_turn: bool,
    ) -> Result<(), SessionError> {
        if self.is_closed() {
            return Err(SessionError::Closed);
        }
        let message = CustomMessage { custom_type: custom_type.to_owned(), content: content.into(), display, details, timestamp: now_ms() };
        if trigger_turn {
            self.start_or_queue(AgentMessage::Custom(message), Some(StreamingBehavior::FollowUp)).await?;
            return Ok(());
        }
        let kind = EntryKind::CustomMessage {
            custom_type: message.custom_type.clone(),
            content: message.content.clone(),
            display: message.display,
            details: message.details.clone(),
        };
        self.finish_telling().await;
        let write = self.shared.write_lock.lock().await;
        if self.is_closed() {
            return Err(SessionError::Closed);
        }
        // Closing takes this lock before it ends the stream. An admitted message is saved
        // and announced to subscribers before shutdown, or is refused without changing either.
        let event = self.record_message(&write, AgentMessage::Custom(message), kind).await;
        drop(write);
        self.tell_extensions(&event).await;
        Ok(())
    }

    async fn record_message(&self, write: &tokio::sync::MutexGuard<'_, ()>, message: AgentMessage, kind: EntryKind) -> SessionEvent {
        let message = Arc::new(message);
        self.shared.harness.append_message((*message).clone());
        self.append_locked(write, vec![kind], true).await;
        let event = SessionEvent::Agent(AgentEvent::MessageEnd { message });
        self.publish(event.clone());
        event
    }

    /// Run a shell command for the user. With `add_to_context` the model sees the command and
    /// its output on its next turn; without, they are kept in the session but out of context.
    pub async fn run_terminal_command(&self, command: &str, add_to_context: bool) -> Result<TerminalCommandResult, SessionError> {
        let command = command.trim();
        if command.is_empty() {
            return Err(SessionError::Invalid("The command is empty.".to_owned()));
        }
        // Several commands can run at once. Each has a signal of its own on the list, so
        // that a stop reaches all of them.
        let signal = CancellationToken::new();
        let slot = {
            let mut run = lock(&self.shared.run);
            // Read under the lock close() stops every command on the list under: a command is
            // on that list before close() stops them, or it is refused.
            if self.is_closed() {
                return Err(SessionError::Closed);
            }
            let number = run.terminal_count + 1;
            run.terminal_count = number;
            run.terminal.push((number, signal.clone()));
            TerminalSlot { session: self, number }
        };
        let run = run_command(&self.shared.tool_env, command, None, None, &ToolContext::new("user-command", signal)).await;
        let run = run.map_err(|error| SessionError::Invalid(error.message))?;
        let message = BashExecutionMessage {
            command: command.to_owned(),
            output: run.output.clone(),
            exit_code: run.exit_code,
            cancelled: run.cancelled,
            truncated: run.truncated,
            full_output_path: run.full_output_path,
            timestamp: now_ms(),
            exclude_from_context: !add_to_context,
        };
        let message = AgentMessage::BashExecution(message);
        let kind = EntryKind::Message { message: Arc::new(message.clone()) };
        // A command that ran is kept in the session also when the session closed while it
        // ran (closing stops it): what it did happened.
        self.finish_telling().await;
        let write = self.shared.write_lock.lock().await;
        let event = self.record_message(&write, message, kind).await;
        drop(write);
        drop(slot);
        self.tell_extensions(&event).await;
        Ok(TerminalCommandResult {
            command: command.to_owned(),
            output: run.output,
            exit_code: run.exit_code,
            cancelled: run.cancelled,
            added_to_context: add_to_context,
        })
    }

    /// Stop the shell commands the user is running, and nothing else.
    pub fn cancel_terminal_command(&self) {
        for (_, terminal) in &lock(&self.shared.run).terminal {
            terminal.cancel();
        }
    }

    // ----- the run -----

    /// Mark the session busy. False when it already is. A session that has closed, or is
    /// closing, is not taken up again: `session_shutdown` is the last thing it says.
    fn claim(&self) -> Result<bool, SessionError> {
        let mut run = lock(&self.shared.run);
        if self.is_closed() {
            return Err(SessionError::Closed);
        }
        if run.active {
            return Ok(false);
        }
        run.begin();
        Ok(true)
    }

    /// Start a run with this message, or queue it when the session is busy.
    pub(crate) async fn start_or_queue(&self, message: AgentMessage, behavior: Option<StreamingBehavior>) -> Result<PromptOutcome, SessionError> {
        if !self.is_running() {
            // An extension that starts a run while it is being told that the last one
            // settled: the extensions after it hear of the settled run first.
            self.finish_telling().await;
        }
        {
            // Queueing happens under the run lock so a run that is just ending either sees
            // the message or has already let go of the session. Whether the session has
            // closed is read under the same lock: a run that begins here is one that
            // `close` stops and waits for.
            let mut run = lock(&self.shared.run);
            if self.is_closed() {
                return Err(SessionError::Closed);
            }
            if !run.active {
                run.begin();
                drop(run);
                self.start_run(RunStart::Prompt(Box::new(message)));
                return Ok(PromptOutcome::Started);
            }
            match behavior {
                Some(StreamingBehavior::Steer) => self.shared.harness.steer(message),
                Some(StreamingBehavior::FollowUp) => self.shared.harness.follow_up(message),
                None => return Err(SessionError::Busy("Tau is already working. Send the message as steering or as a follow-up to queue it.".to_owned())),
            };
        }
        self.tell_queue().await;
        Ok(PromptOutcome::Queued)
    }

    /// End the busy state, unless a message is waiting: then hand it over and stay busy.
    /// After a cancelled run queued messages stay where they are, for the user to take back.
    ///
    /// With `settles`, subscribers are told that the session has settled in the same breath
    /// as it is let go of, so that no event of a later run can reach them first, and the
    /// telling of the extensions begins, which the session waits for ([`Settling`]).
    fn release_or_next(&self, cancelled: bool, settles: bool) -> Released {
        let mut run = lock(&self.shared.run);
        let harness = &self.shared.harness;
        // A cancel counts whenever it came: also after the run ended, while its context was
        // compacted or its name was waited for. A session that is closing runs nothing more.
        let next = if cancelled || run.signal.is_cancelled() || self.is_closed() {
            None
        } else {
            // Decide on what was actually taken, not on a count read a moment before: the
            // session stays busy only when there is a message to run.
            let queued = harness.clear_queues();
            let mut messages = queued.steering.into_iter().chain(queued.follow_up);
            let first = messages.next();
            if first.is_some() {
                for rest in messages {
                    harness.follow_up((*rest).clone());
                }
            }
            first
        };
        match next {
            Some(first) => {
                run.begin();
                Released::Next(Box::new((*first).clone()))
            }
            None => {
                run.active = false;
                Released::Free(settles.then(|| {
                    self.publish(SessionEvent::AgentSettled);
                    self.begin_telling()
                }))
            }
        }
    }

    /// Drive a run on a task of its own. The session is claimed already.
    fn start_run(&self, start: RunStart) {
        // A run that an extension starts while it is being told that the last one settled
        // does not wait for that telling to end: it would wait for itself.
        let inside = self.telling_here();
        let session = self.clone();
        tokio::spawn(async move { session.drive(start, inside).await });
    }

    /// One whole run: the agent, recovery from an oversized context, compaction, naming.
    /// `inside` is the telling of `agent_settled` that the run was started from, if it was.
    async fn drive(self, start: RunStart, inside: Option<Arc<Telling>>) {
        let mut release = Release { session: self.clone(), settles: true, released: false, done: false };
        // Extensions hear that the last run settled before they hear anything of this one.
        // The wait has an end: an extension that takes too long is passed over, and so is
        // one that is still busy when the run is interrupted.
        let signal = lock(&self.shared.run).signal.clone();
        self.after_settled_told(Some(&signal), inside).await;
        let mut start = Some(start);
        let mut settling = None;
        while let Some(kind) = start.take() {
            let (retried, succeeded) = self.run_agent(kind).await;
            let deadline = tokio::time::Instant::now() + lock(&self.shared.graces).naming;
            let (signal, naming) = {
                let mut run = lock(&self.shared.run);
                (run.signal.clone(), run.naming.take())
            };
            let compact = async {
                if !retried && !signal.is_cancelled() {
                    self.compact_if_needed(&signal).await;
                }
            };
            let name = async {
                match naming {
                    Some(naming) if succeeded => naming.candidate(deadline, &signal).await,
                    _ => None,
                }
            };
            // The deadline applies while post-run compaction is still in flight. Neither
            // the naming request nor this join can write a title; only the driver can.
            let ((), name) = tokio::join!(compact, name);
            if let Some(name) = name
                && let Some(event) = self.save_session_name(&name, Some(&signal)).await
            {
                self.tell_auto_title(event).await;
            }
            match self.release_or_next(signal.is_cancelled(), true) {
                Released::Next(message) => {
                    self.tell_queue().await;
                    start = Some(RunStart::Prompt(message));
                }
                Released::Free(telling) => {
                    // The session is free and subscribers know. What is left is to tell the
                    // extensions, which the session waits for from here on.
                    release.released = true;
                    settling = telling;
                    // A prompt handed in with `/later` runs now that nothing else does, and only
                    // after a run that ended by itself: an interrupt is the person saying stop, and
                    // what is queued is theirs until the next settle that was not forced.
                    if !signal.is_cancelled() && !self.is_closed() && self.has_later() {
                        // Started the way any other prompt is, so the run claims the session through
                        // the same lock and this driver ends as it always does. Given to a run that
                        // began elsewhere in the moment between, it waits as a follow-up instead of
                        // being refused, and is off the queue either way.
                        if let Some(message) = self.take_later() {
                            match self.start_or_queue(message, Some(StreamingBehavior::FollowUp)).await {
                                Ok(_) => {
                                    if let Err(error) = self.confirm_later_started().await {
                                        self.notice(
                                            NoticeLevel::Warning,
                                            format!("The queued prompt is running, and the queue could not be saved to say so: {error}"),
                                        );
                                    }
                                }
                                // Not started, not forgotten: the queue in the file still holds it,
                                // and a session that opens later picks it up again.
                                Err(error) => self.notice(NoticeLevel::Warning, format!("The queued prompt could not start: {error}")),
                            }
                        }
                    }
                }
            }
        }
        self.shared.idle.notify_waiters();
        if let Some(settling) = settling {
            self.tell_settled(&settling.telling).await;
        }
        release.done = true;
    }

    /// Run the agent once, and once more if its context was too large and could be compacted.
    /// Returns whether it retried and whether its final attempt succeeded.
    async fn run_agent(&self, start: RunStart) -> (bool, bool) {
        let mut start = Some(start);
        let mut retried = false;
        let mut succeeded = false;
        while let Some(kind) = start.take() {
            // The run stops with the session's own signal. A cancel that came between two
            // runs, before this one existed, stops it too: it ends at once, as aborted.
            let signal = lock(&self.shared.run).signal.clone();
            let run = match kind {
                RunStart::Prompt(message) => self.shared.harness.prompt_under(*message, &signal),
                RunStart::Continue => self.shared.harness.continue_under(&signal),
            };
            let mut run = match run {
                Ok(run) => run,
                Err(error) => {
                    self.notice(NoticeLevel::Error, format!("The agent could not start: {error}"));
                    return (retried, false);
                }
            };
            // The listener handles the events; here the run only has to be read to its end.
            let mut ended = false;
            while let Some(event) = run.next().await {
                ended |= matches!(event, AgentEvent::AgentEnd { .. });
            }
            if !ended {
                self.notice(NoticeLevel::Error, "The run stopped before it finished, because of an internal error. What it did so far is saved.");
            }

            let (overflow, failure, signal) = {
                let mut state = lock(&self.shared.run);
                (state.overflow.take(), state.failure.clone(), state.signal.clone())
            };
            succeeded = ended && failure.is_none() && !signal.is_cancelled();
            if retried {
                lock(&self.shared.run).retrying = false;
                self.emit(SessionEvent::AutoRetryEnd { success: failure.is_none(), attempt: 1, final_error: failure }).await;
                break;
            }
            let Some(error) = overflow.filter(|_| !signal.is_cancelled()) else { break };
            let outcome = self.compaction(CompactionReason::Overflow, None, &signal).await;
            let recovered = outcome.is_ok();
            let (result, error_message) = match outcome {
                Ok(result) => (Some(result), None),
                Err(message) => (None, Some(message)),
            };
            let end = SessionEvent::CompactionEnd { reason: CompactionReason::Overflow, result, aborted: !recovered, will_retry: recovered, error_message };
            self.emit(end).await;
            // An extension handling compaction_end can cancel the run or close the session;
            // recovering the context is no reason to start a run that is no longer wanted.
            if recovered && !lock(&self.shared.run).signal.is_cancelled() && !self.is_closed() {
                {
                    let mut run = lock(&self.shared.run);
                    (run.retried, run.retrying) = (true, true);
                }
                self.emit(SessionEvent::AutoRetryStart { attempt: 1, max_attempts: 1, delay_ms: 0, error_message: error }).await;
                retried = true;
                start = Some(RunStart::Continue);
            } else if recovered {
                break;
            }
        }
        (retried, succeeded)
    }

    /// React to one agent event, then pass it on to subscribers and extensions. It is
    /// passed on also when Tau fails in reacting to it, so that everyone who follows the run
    /// has the event the run was closed after.
    async fn handle_agent_event(&self, event: &AgentEvent) {
        let reacted = AssertUnwindSafe(self.react_to(event)).catch_unwind().await;
        let passed_on = match event {
            AgentEvent::AgentEnd { messages } => {
                let will_retry = {
                    let run = lock(&self.shared.run);
                    run.overflow.is_some() && !run.retried && !run.signal.is_cancelled()
                };
                SessionEvent::AgentEnd { messages: messages.clone(), will_retry }
            }
            _ => SessionEvent::Agent(event.clone()),
        };
        self.emit(passed_on).await;
        if let Err(panic) = reacted {
            std::panic::resume_unwind(panic);
        }
    }

    /// What the session itself does with an agent event, before anyone else hears of it.
    async fn react_to(&self, event: &AgentEvent) {
        match event {
            AgentEvent::MessageEnd { message } => {
                self.persist_message(message).await;
                match message.as_ref() {
                    AgentMessage::Assistant(assistant) => {
                        if assistant.stop_reason == tau_ai::StopReason::Error {
                            self.log_failure(assistant);
                        }
                        let mut run = lock(&self.shared.run);
                        if assistant.stop_reason.is_failure() {
                            run.failure = Some(assistant.error_message.clone().unwrap_or_else(|| "The request was aborted".to_owned()));
                            if is_context_overflow(assistant) {
                                run.overflow = run.failure.clone();
                            }
                        } else {
                            run.failure = None;
                            run.overflow = None;
                        }
                    }
                    AgentMessage::User(user) => self.start_naming(&user.text()).await,
                    _ => {}
                }
            }
            AgentEvent::ToolExecutionEnd { .. } => self.core().usage_cache = None,
            // A message that begins may be one the agent took from the queue.
            AgentEvent::MessageStart { .. } => self.tell_queue().await,
            _ => {}
        }
    }

    /// Write a failed response to the diagnostics log, and say once per run where that is.
    fn log_failure(&self, message: &tau_ai::AssistantMessage) {
        let logged = crate::diagnostics::log_failed_response(self.paths(), &self.session_id(), self.cwd(), "agent_loop", message);
        let first = !std::mem::replace(&mut lock(&self.shared.run).log_mentioned, true);
        if let (Some(path), true) = (logged, first) {
            self.notice(NoticeLevel::Info, format!("The provider's error details are in {}", path.display()));
        }
    }

    /// Save a finished message under the tip of the active branch.
    async fn persist_message(&self, message: &Arc<AgentMessage>) {
        let kind = match message.as_ref() {
            AgentMessage::Custom(custom) => EntryKind::CustomMessage {
                custom_type: custom.custom_type.clone(),
                content: custom.content.clone(),
                display: custom.display,
                details: custom.details.clone(),
            },
            // Summaries are entries of their own kind and never arrive as new messages.
            AgentMessage::BranchSummary(_) | AgentMessage::CompactionSummary(_) => return,
            _ => EntryKind::Message { message: Arc::clone(message) },
        };
        self.append(vec![kind], true).await;
    }

    // ----- compaction -----

    pub(crate) fn summarizer(&self) -> Summarizer {
        let config = self.shared.harness.config();
        let max_bytes = Summarizer::max_bytes_for(&self.compaction_budget());
        // A summary request carries the conversation, so it passes the extensions as the
        // agent's requests do.
        let session = self.clone();
        let filter: crate::compaction::RequestFilter = Arc::new(move |messages| {
            let session = session.clone();
            Box::pin(async move { session.filter_request(messages).await })
        });
        Summarizer { provider: config.provider, model: config.model, options: config.options, max_bytes, filter: Some(filter) }
    }

    /// Compact when the context is over the threshold and there is something to compact.
    /// One failure stops further attempts for the rest of the run.
    pub(crate) async fn compact_if_needed(&self, signal: &CancellationToken) -> bool {
        if !self.auto_compaction_enabled() || signal.is_cancelled() || lock(&self.shared.run).compaction_failed {
            return false;
        }
        let budget = self.compaction_budget();
        if self.context_usage().total_tokens <= budget.threshold {
            return false;
        }
        let plannable = {
            let core = self.core();
            plan_compaction(&core.state.context_entry_ids, &core.state.messages, &budget, CompactionReason::Threshold).is_some()
        };
        if !plannable {
            return false;
        }
        let outcome = self.compaction(CompactionReason::Threshold, None, signal).await;
        let compacted = outcome.is_ok();
        let (result, error_message) = match outcome {
            Ok(result) => (Some(result), None),
            Err(message) => (None, Some(message)),
        };
        if !compacted {
            lock(&self.shared.run).compaction_failed = true;
        }
        let end = SessionEvent::CompactionEnd { reason: CompactionReason::Threshold, result, aborted: !compacted, will_retry: false, error_message };
        self.emit(end).await;
        compacted
    }

    /// Summarize older context now, keeping the recent part. `instructions` tell the
    /// summarizer what to pay attention to.
    pub async fn compact(&self, instructions: Option<&str>) -> Result<CompactionResult, SessionError> {
        if self.is_closed() {
            return Err(SessionError::Closed);
        }
        if !self.is_running() {
            self.finish_telling().await;
        }
        if !self.claim()? {
            return Err(SessionError::Busy("Tau is still working. Press Escape to interrupt before compacting.".to_owned()));
        }
        let mut release = Release { session: self.clone(), settles: false, released: false, done: false };
        let signal = lock(&self.shared.run).signal.clone();
        // Like a run, a compaction comes after the extensions have heard that the last run
        // settled.
        self.after_settled_told(Some(&signal), self.telling_here()).await;
        let outcome = self.compaction(CompactionReason::Manual, instructions, &signal).await;
        let (result, error_message) = match &outcome {
            Ok(result) => (Some(result.clone()), None),
            Err(message) => (None, Some(message.clone())),
        };
        let end = SessionEvent::CompactionEnd { reason: CompactionReason::Manual, result, aborted: outcome.is_err(), will_retry: false, error_message };
        self.emit(end).await;
        let next = self.release_or_next(signal.is_cancelled(), false);
        release.done = true;
        match next {
            Released::Next(next) => {
                // The next run is spawned before anyone is told what is left queued (which
                // is nothing of this one, already taken above): `release_or_next` has
                // already marked the session busy with it, so a queue listener that calls
                // close() from inside tell_queue() must find a run it can actually wait for
                // the end of, not one that is still waiting for this same call to return.
                self.start_run(RunStart::Prompt(next));
                self.tell_queue().await;
            }
            Released::Free(_) => self.shared.idle.notify_waiters(),
        }
        outcome.map_err(SessionError::Invalid)
    }

    /// Plan, summarize, record the compaction and give the agent its shorter transcript.
    /// Say that a compaction starts, and run it. The caller says how it ended. When it ends
    /// in a panic, that is said here, so that the start never stands without an end, and no
    /// second compaction is tried in the same run. The panic then goes on.
    async fn compaction(&self, reason: CompactionReason, instructions: Option<&str>, signal: &CancellationToken) -> Result<CompactionResult, String> {
        self.emit(SessionEvent::CompactionStart { reason }).await;
        match AssertUnwindSafe(self.compact_with(reason, instructions, signal)).catch_unwind().await {
            Ok(outcome) => outcome,
            Err(panic) => {
                lock(&self.shared.run).compaction_failed = true;
                let error_message = Some("Tau failed while it compacted the conversation.".to_owned());
                self.emit(SessionEvent::CompactionEnd { reason, result: None, aborted: true, will_retry: false, error_message }).await;
                std::panic::resume_unwind(panic)
            }
        }
    }

    async fn compact_with(&self, reason: CompactionReason, instructions: Option<&str>, signal: &CancellationToken) -> Result<CompactionResult, String> {
        let budget = self.compaction_budget();
        let (plan, model) = {
            let core = self.core();
            let plan = plan_compaction(&core.state.context_entry_ids, &core.state.messages, &budget, reason);
            (plan, core.selection.model_ref())
        };
        let plan = plan.ok_or_else(|| "There is not enough context to compact while keeping the recent messages.".to_owned())?;
        let tokens_before = self.context_usage().total_tokens;
        let generated = self.summarizer().compaction_summary(&plan.to_summarize, instructions, signal).await?;
        let kind = EntryKind::Compaction {
            summary: generated.text.clone(),
            first_kept_entry_id: plan.first_kept_entry_id.clone(),
            tokens_before: Some(tokens_before),
            usage: generated.usage,
            provider: Some(model.provider),
            model: Some(model.model),
            response_provider: generated.response_provider,
            replaces_entry_ids: None,
        };
        self.append(vec![kind], true).await;
        let messages = self.core().state.messages.clone();
        self.shared.harness.replace_messages(messages);
        Ok(CompactionResult {
            summary: generated.text,
            first_kept_entry_id: plan.first_kept_entry_id,
            tokens_before,
            estimated_tokens_after: self.context_usage().total_tokens,
            replaced_entry_count: plan.replaced,
        })
    }

    // ----- names -----

    /// Rename the session.
    pub async fn set_session_name(&self, name: &str) -> Result<String, SessionError> {
        let name = normalize_session_name(name);
        if name.is_empty() {
            return Err(SessionError::Invalid("Usage: /name <new name>".to_owned()));
        }
        let event = self.save_session_name(&name, None).await.ok_or(SessionError::Closed)?;
        self.tell_extensions(&event).await;
        Ok(name)
    }

    // A model name never takes precedence over a manual rename. Check once the write is
    // held, and publish while still holding it so subscribers see changes in write order.
    async fn save_session_name(&self, name: &str, automatic: Option<&CancellationToken>) -> Option<SessionEvent> {
        let write = self.shared.write_lock.lock().await;
        if self.is_closed() || automatic.is_some_and(|signal| signal.is_cancelled() || self.session_name().is_some()) {
            return None;
        }
        self.append_locked(&write, vec![tau_agent::session::SessionEntry::name_kind(name)], true).await;
        let event = SessionEvent::SessionInfoChanged { name: Some(name.to_owned()) };
        self.publish(event.clone());
        Some(event)
    }

    /// Ask the model for a session name, alongside the agent's first answer.
    async fn start_naming(&self, first_message: &str) {
        if self.shared.options.config.session_naming == Some(false) {
            return;
        }
        {
            let core = self.core();
            let user_messages = core.state.messages.iter().filter(|message| matches!(message.as_ref(), AgentMessage::User(_))).count();
            if core.state.name.is_some() || user_messages != 1 {
                return;
            }
        }
        if lock(&self.shared.run).naming.is_some() {
            return;
        }
        let source: String = first_message.chars().take(NAME_SOURCE_MAX_CHARS).collect();
        let fallback = sanitize_session_name(&source);
        let config = self.shared.harness.config();
        let signal = lock(&self.shared.run).signal.child_token();
        let asked = Message::User(UserMessage::new(session_name_request(&source)));
        let Ok(messages) = self.filter_request(vec![asked]).await else {
            lock(&self.shared.run).naming = Some(Naming { task: None, fallback, signal });
            return;
        };
        let request = StreamRequest {
            model: config.model,
            wire_model: config.options.wire_model,
            system: SESSION_NAME_SYSTEM_PROMPT.to_owned(),
            messages,
            tools: Vec::new(),
            reasoning: Reasoning::Default,
            max_tokens: config.options.max_tokens,
            supports_images: false,
            session_id: config.options.session_id,
        };
        // Open in request order, before the main answer. The worker only returns a title.
        let mut stream = config.provider.stream(request, signal.clone());
        let task = tokio::spawn(async move {
            let answer = async move {
                while let Some(event) = stream.next().await {
                    if let AssistantMessageEvent::Done { message, .. } = event {
                        return sanitize_session_name(&message.text());
                    }
                }
                None
            };
            match AssertUnwindSafe(answer).catch_unwind().await {
                Ok(name) => name.map(|name| (tokio::time::Instant::now(), name)),
                Err(panic) => {
                    tau_agent::discard_panic(panic);
                    None
                }
            }
        });
        lock(&self.shared.run).naming = Some(Naming { task: Some(task), fallback, signal });
    }
}

/// A cancellable query. It does not own the session or touch its storage.
pub(super) struct Naming {
    pub(super) task: Option<tokio::task::JoinHandle<Option<(tokio::time::Instant, String)>>>,
    pub(super) fallback: Option<String>,
    pub(super) signal: CancellationToken,
}

impl Naming {
    async fn candidate(mut self, deadline: tokio::time::Instant, run: &CancellationToken) -> Option<String> {
        let name = if let Some(task) = &mut self.task {
            tokio::select! {
                biased;
                () = run.cancelled() => return None,
                result = task => result.ok().flatten().filter(|(received, _)| *received <= deadline).map(|(_, title)| title),
                () = tokio::time::sleep_until(deadline) => None,
            }
        } else {
            None
        };
        if run.is_cancelled() { None } else { name.or_else(|| self.fallback.take()) }
    }
}

impl Drop for Naming {
    fn drop(&mut self) {
        self.signal.cancel();
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}
