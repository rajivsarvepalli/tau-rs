//! A prompt handed in now, to run when the session is quiet.
//!
//! Tau already queues a message sent while the agent works: *steering*, which the agent reads
//! after its current step, and a *follow-up*, which it reads when it would otherwise stop. Both
//! live in memory and belong to the run that is going. Close Tau between two thoughts, or let the
//! run end before the queue was filled, and what you had not got round to typing again is gone.
//!
//! This is the third queue: a prompt handed in while nothing is running, kept in the session file,
//! and run when the session next settles. It is the difference between "wait until you are done
//! with that" and "remember to ask this later" — the second survives the session closing.
//!
//! The queue is one custom entry of type `later` holding the prompts still waiting, appended every
//! time it changes; the last of them is the queue. Reading it through [`CodingSession::custom_data`]
//! means an abandoned branch takes its queue with it, the way it takes its messages: a prompt
//! queued before `/tree` went back is not something the new branch owes an answer to.
//!
//! Four rules shape the rest:
//!
//! - **A settle spends one prompt.** What is queued runs in the order it was handed in, each as its
//!   own run with its own events — the run that spends a prompt settles in turn, so a queue drains
//!   in order rather than arriving as one batched message. A queue is not a script to execute.
//! - **An interrupt is the person saying stop.** A run that was cancelled drains nothing: the
//!   queue waits for the next settle that was not forced.
//! - **The prompt comes off the file after its run has started**, not before. The failure mode of
//!   a crash in between is the same question asked twice, which is visible and cheap, rather than
//!   one that vanished, which is neither.
//! - **Nothing runs the moment a session opens.** A resumed session says how many prompts wait and
//!   where to read them; the next settle runs one, and `/later run` starts one immediately for
//!   whoever does not want to wait. Opening a session to look at something else must not start a
//!   run you did not ask for.

use serde::{Deserialize, Serialize};
use tau_ai::message::now_ms;

use super::run::{PromptOutcome, StreamingBehavior};
use super::{CodingSession, SessionError, lock};
use crate::commands::CommandOutcome;
use crate::session_manager::format_time;
use std::collections::VecDeque;
use tau_agent::AgentMessage;

/// The answer a command gives with text to show.
fn message(text: impl Into<String>) -> CommandOutcome {
    CommandOutcome::Done(Some(text.into()))
}

/// A prompt cut to fit one line, with the cut marked.
fn short(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= 70 {
        return collapsed;
    }
    format!("{}…", collapsed.chars().take(70).collect::<String>())
}

/// Quotes a phrase that may already hold quotes of its own.
fn quoted(text: String) -> String {
    if text.contains('"') {
        return format!("‘{text}’");
    }
    format!("\"{text}\"")
}

/// The entry type the queue is stored under.
pub(crate) const LATER_ENTRY: &str = "later";

/// One prompt waiting to run when the session is quiet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LaterPrompt {
    /// When it was handed in. The number `/later run 2` counts is the position in the list, but
    /// the time is what makes the list readable when several wait.
    pub queued_at: i64,
    pub text: String,
}

/// What one `later` entry holds: the whole queue as it stood when it was written, and which
/// session wrote it.
///
/// The origin is there because `/fork` copies entries verbatim, queue included. Without it a fork
/// inherits a prompt its parent asked for, runs it, and the parent runs the same one when it is next
/// resumed - two answers, two bills, and nothing said either time. The session that asked is the one
/// that owes the answer; a copy is a copy.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LaterQueue {
    items: Vec<LaterPrompt>,
    /// Empty for a queue written before this existed, which is read as belonging to the file it is
    /// in: those prompts were never copied anywhere, because nothing copied them.
    #[serde(default)]
    origin: String,
}

/// What a session says when it opens with prompts waiting: said rather than run, because opening a
/// session to look at something else must not start a run nobody asked for.
pub(crate) fn waiting_note(count: usize) -> String {
    format!(
        "{count} prompt{} queued with /later {} still waiting to run when this session is quiet. /later lists {}; `/later run` starts {} now.",
        if count == 1 { "" } else { "s" },
        if count == 1 { "is" } else { "are" },
        if count == 1 { "it" } else { "them" },
        if count == 1 { "it" } else { "one" }
    )
}

/// What a session says when its file holds a queue written by the session it was copied from. Both
/// halves matter and they are opposite: the prompts are not gone, and they are not this session's to
/// run. Silent on either one, and the person finds out by watching which session answers.
pub(crate) fn forked_queue_note(count: usize) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!(
        "{count} queued prompt{plural} {} in the session this one was forked from, and will not run here. Resume that session and /later lists {}.",
        if count == 1 { "stays" } else { "stay" },
        if count == 1 { "it" } else { "them" }
    )
}

/// How many prompts a session's entries still hold queued, read without opening the session.
///
/// `tau delete` is the place this matters: the file goes and the queue goes with it. The newest
/// `later` entry is the queue, and a queue written by a *different* session - which is what a fork's
/// file holds - is not this one's to lose.
pub fn pending_prompts(entries: &[tau_agent::session::SessionEntry], session_id: &str) -> usize {
    entries
        .iter()
        .rev()
        .find_map(|entry| match &entry.kind {
            tau_agent::session::EntryKind::Custom { custom_type, data } if custom_type == LATER_ENTRY => {
                serde_json::from_value::<LaterQueue>(data.clone()).ok()
            }
            _ => None,
        })
        .filter(|queue| queue.origin.is_empty() || queue.origin == session_id)
        .map_or(0, |queue| queue.items.len())
}

impl CodingSession {
    /// The prompts waiting, oldest first: the order they run in.
    pub(crate) fn later(&self) -> Vec<LaterPrompt> {
        lock(&self.shared.later).iter().cloned().collect()
    }

    /// Whether a prompt waits. Checked at every settle.
    pub(crate) fn has_later(&self) -> bool {
        !lock(&self.shared.later).is_empty()
    }

    /// Hand a prompt in, and say how many now wait.
    pub(crate) async fn queue_later(&self, text: &str) -> Result<usize, SessionError> {
        let mut queue = self.later();
        queue.push(LaterPrompt { queued_at: now_ms(), text: text.trim().to_owned() });
        let waiting = queue.len();
        self.write_later(&queue).await?;
        *lock(&self.shared.later) = queue.into();
        Ok(waiting)
    }

    /// Drop everything waiting, and say how much that was.
    pub(crate) async fn clear_later(&self) -> Result<usize, SessionError> {
        let dropped = lock(&self.shared.later).len();
        if dropped > 0 {
            self.write_later(&[]).await?;
            lock(&self.shared.later).clear();
        }
        Ok(dropped)
    }

    /// Take the prompt that runs next, leaving the rest to wait. The queue in memory shrinks now;
    /// the file is rewritten by [`confirm_later_started`] once the run is under way, so a crash in
    /// between spends the prompt twice rather than losing it.
    pub(crate) fn take_later(&self) -> Option<AgentMessage> {
        let taken = lock(&self.shared.later).pop_front()?;
        Some(AgentMessage::user(taken.text))
    }

    /// Take the `index`th prompt (counting from 1, as `/later` numbers them) so it can be started
    /// now rather than at the next settle.
    pub(crate) fn take_later_at(&self, index: usize) -> Option<LaterPrompt> {
        let mut queue = lock(&self.shared.later);
        (index > 0 && index <= queue.len()).then(|| queue.remove(index - 1)).flatten()
    }

    /// Put a prompt back at the front of the queue, for a run that could not be started.
    pub(crate) fn return_later(&self, prompt: LaterPrompt) {
        lock(&self.shared.later).push_front(prompt);
    }

    /// What `/later` answers: list what waits, hand a prompt in, start one now, or drop them all.
    ///
    /// `run` and `clear` are read as commands only when they stand alone or carry a number, so
    /// `/later run the tests before merging` queues the sentence a person meant rather than being
    /// mistaken for an instruction to start nothing.
    pub(crate) async fn later_command(&self, args: &str) -> Result<CommandOutcome, SessionError> {
        let args = args.trim();
        if args.is_empty() {
            return Ok(message(self.later_listed()));
        }
        let (head, rest) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
        let rest = rest.trim();
        if head.eq_ignore_ascii_case("clear") && rest.is_empty() {
            let dropped = self.clear_later().await?;
            return Ok(message(match dropped {
                0 => "Nothing was queued.".to_owned(),
                1 => "Dropped the queued prompt.".to_owned(),
                count => format!("Dropped {count} queued prompts."),
            }));
        }
        let number = rest.parse::<usize>().ok();
        if head.eq_ignore_ascii_case("run") && (rest.is_empty() || number.is_some()) {
            return self.start_queued_later(number.unwrap_or(1)).await;
        }
        let waiting = self.queue_later(args).await?;
        Ok(message(format!(
            "Queued to run when this session is quiet: {}.{}",
            quoted(short(args)),
            match waiting {
                1 => " It is the only thing waiting; /later lists it.".to_owned(),
                count => format!(" {count} prompts are waiting, oldest first; /later lists them."),
            }
        )))
    }

    /// `/later run [n]`: start one waiting prompt now, or hand it to the run that is going.
    async fn start_queued_later(&self, index: usize) -> Result<CommandOutcome, SessionError> {
        let Some(prompt) = self.take_later_at(index) else {
            return Ok(message(if self.has_later() {
                format!("There are {} prompts queued, so /later run {} is none of them. /later lists them.", self.later().len(), index)
            } else {
                "Nothing is queued. `/later <prompt>` hands one in.".to_owned()
            }));
        };
        match self.start_or_queue(AgentMessage::user(prompt.text.clone()), Some(StreamingBehavior::FollowUp)).await {
            Ok(outcome) => {
                self.confirm_later_started().await?;
                Ok(message(format!(
                    "{}: {}{}",
                    match outcome {
                        PromptOutcome::Started => "Starting what you queued",
                        _ => "A run is going, so what you queued waits as a follow-up",
                    },
                    quoted(short(&prompt.text)),
                    match self.later().len() {
                        0 => ".".to_owned(),
                        rest => format!(". {rest} still waiting."),
                    }
                )))
            }
            // Not started, not forgotten: it goes back on the queue, and the file still holds it
            // either way, so a session that opens later owes the answer still.
            Err(error) => {
                self.return_later(prompt);
                Err(error)
            }
        }
    }

    /// The list `/later` answers with when it is given nothing.
    fn later_listed(&self) -> String {
        let waiting = self.later();
        if waiting.is_empty() {
            return "Nothing is queued to run later. `/later <prompt>` hands one in, and it runs when this session is quiet.".to_owned();
        }
        let mut lines = vec![format!("Waiting to run when this session is quiet ({}):", waiting.len())];
        for (index, prompt) in waiting.iter().enumerate() {
            lines.push(format!("  {}. {} — queued {}", index + 1, quoted(short(&prompt.text)), format_time(prompt.queued_at)));
        }
        lines.push("A settle runs the next one, in this order. `/later run [n]` starts one now; `/later clear` drops them all.".to_owned());
        lines.join("\n")
    }

    /// Write the queue as it now stands, after a prompt left it.
    pub(crate) async fn confirm_later_started(&self) -> Result<(), SessionError> {
        self.write_later(&self.later()).await
    }

    /// The queue to carry over from a session file: the last `later` entry on the line the session
    /// is on, and how many prompts in there belong to a session this one was copied from.
    ///
    /// The second number is what a fork has waiting in its file but does not owe, so the person can
    /// be told where those prompts will run rather than finding out when they do not.
    pub(crate) fn load_later(&self) -> (VecDeque<LaterPrompt>, usize) {
        let here = self.session_id();
        let queues = self.custom_data(LATER_ENTRY).iter().filter_map(|value| serde_json::from_value::<LaterQueue>(value.clone()).ok()).collect::<Vec<_>>();
        // Prompts copied in from another session: written down in this file, owed somewhere else.
        let left_behind = queues.iter().filter(|queue| !queue.origin.is_empty() && queue.origin != here).map(|queue| queue.items.len()).sum();
        // The newest entry decides what is waiting here, as it always did - and if that one belongs
        // to a session this is a copy of, nothing is.
        let mine = queues.last().filter(|queue| queue.origin.is_empty() || queue.origin == here).map(|queue| queue.items.clone()).unwrap_or_default();
        (mine.into(), left_behind)
    }

    async fn write_later(&self, queue: &[LaterPrompt]) -> Result<(), SessionError> {
        let data =
            serde_json::to_value(LaterQueue { items: queue.to_vec(), origin: self.session_id() }).map_err(|error| SessionError::Setup(error.to_string()))?;
        self.append_custom_entry(LATER_ENTRY, data).await?;
        Ok(())
    }
}
