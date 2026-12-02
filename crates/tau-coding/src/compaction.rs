//! Compaction and branch summaries: deciding what to summarize, and asking the model to do it.
//!
//! Compaction never rewrites history. It appends an entry that says "from here on, read this
//! summary instead of everything before entry X"; the session file keeps every message.

use std::collections::BTreeSet;
use std::sync::Arc;

use futures_util::StreamExt;
use tau_agent::{AgentMessage, RequestOptions};
use tau_ai::{AssistantMessage, AssistantMessageEvent, CancellationToken, Message, ModelProvider, Reasoning, StopReason, StreamRequest, Usage, UserMessage};

use crate::context_window::{CompactionBudget, estimate_message_tokens, is_context_overflow};

pub const SUMMARIZATION_SYSTEM_PROMPT: &str = "You are a context summarization assistant. Your task is to read a conversation \
between a user and an AI coding assistant, then produce a structured summary following the exact format specified.\n\n\
Do NOT continue the conversation. Do NOT respond to any questions in the conversation. ONLY output the structured summary.";

const SUMMARY_FORMAT: &str = "## Goal\n\
[What is the user trying to accomplish? Can be multiple items if the session covers different tasks.]\n\n\
## Constraints & Preferences\n\
- [Any constraints, preferences, or requirements mentioned by user]\n\
- [Or \"(none)\" if none were mentioned]\n\n\
## Progress\n\
### Done\n\
- [x] [Completed tasks/changes]\n\n\
### In Progress\n\
- [ ] [Current work]\n\n\
### Blocked\n\
- [Issues preventing progress, if any]\n\n\
## Key Decisions\n\
- **[Decision]**: [Brief rationale]\n\n\
## Next Steps\n\
1. [Ordered list of what should happen next]\n\n\
## Critical Context\n\
- [Any data, examples, or references needed to continue]\n\
- [Or \"(none)\" if not applicable]\n\n\
Keep each section concise. Preserve exact file paths, function names, and error messages.";

/// The format asked for when an earlier summary is brought up to date.
const UPDATE_FORMAT: &str = "## Goal\n\
[Preserve existing goals, add new ones if the task expanded]\n\n\
## Constraints & Preferences\n\
- [Preserve existing, add new ones discovered]\n\n\
## Progress\n\
### Done\n\
- [x] [Include previously done items AND newly completed items]\n\n\
### In Progress\n\
- [ ] [Current work - update based on progress]\n\n\
### Blocked\n\
- [Current blockers - remove if resolved]\n\n\
## Key Decisions\n\
- **[Decision]**: [Brief rationale] (preserve all previous, add new)\n\n\
## Next Steps\n\
1. [Update based on current state]\n\n\
## Critical Context\n\
- [Preserve important context, add new if needed]\n\n\
Keep each section concise. Preserve exact file paths, function names, and error messages.";

const SUMMARIZATION_INTRO: &str = "The messages above are a conversation to summarize. Create a structured context checkpoint \
summary that another LLM will use to continue the work.\n\nUse this EXACT format:\n\n";

const UPDATE_INTRO: &str = "The messages above are NEW conversation messages to incorporate into the existing summary provided \
in <previous-summary> tags.\n\n\
Update the existing structured summary with new information. RULES:\n\
- PRESERVE all existing information from the previous summary\n\
- ADD new progress, decisions, and context from the new messages\n\
- UPDATE the Progress section: move items from \"In Progress\" to \"Done\" when completed\n\
- UPDATE \"Next Steps\" based on what was accomplished\n\
- PRESERVE exact file paths, function names, and error messages\n\
- If something is no longer relevant, you may remove it\n\n\
Use this EXACT format:\n\n";

/// The request for the summary of a branch that is being left.
const BRANCH_PROMPT: &str = "Create a structured summary of this conversation branch for context\n\
when returning later.\n\n\
Use this EXACT format:\n\n\
## Goal\n\
[What was the user trying to accomplish in this branch?]\n\n\
## Constraints & Preferences\n\
- [Any constraints, preferences, or requirements mentioned]\n\
- [Or \"(none)\" if none were mentioned]\n\n\
## Progress\n\
### Done\n\
- [x] [Completed tasks/changes]\n\n\
### In Progress\n\
- [ ] [Work that was started but not finished]\n\n\
### Blocked\n\
- [Issues preventing progress, if any]\n\n\
## Key Decisions\n\
- **[Decision]**: [Brief rationale]\n\n\
## Next Steps\n\
1. [What should happen next to continue this work]\n\n\
Keep each section concise. Preserve exact file paths, function names, and error messages.";

/// Put in front of a branch summary so the model knows what it is reading.
pub const BRANCH_SUMMARY_PREAMBLE: &str = "The user explored a different conversation branch before returning here.\nSummary of that exploration:\n\n";

/// Longest tool output quoted to the summarizer, in characters.
const TOOL_RESULT_MAX_CHARS: usize = 2_000;
const TOOL_ARGUMENTS_MAX_CHARS: usize = 1_000;
const FALLBACK_LINE_MAX_CHARS: usize = 500;

/// Which rule decides how much to keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionReason {
    /// The user asked.
    Manual,
    /// The context passed the automatic threshold.
    Threshold,
    /// The provider rejected a request as too large.
    Overflow,
}

/// What one compaction will replace.
#[derive(Debug, Clone)]
pub struct CompactionPlan {
    /// The first context entry kept as it is. `None` keeps only the summary.
    pub first_kept_entry_id: Option<String>,
    /// How many context entries the summary replaces.
    pub replaced: usize,
    pub to_summarize: Vec<Arc<AgentMessage>>,
}

fn starts_turn(message: &AgentMessage) -> bool {
    matches!(message, AgentMessage::User(_) | AgentMessage::Custom(_) | AgentMessage::BashExecution(_))
}

/// The index of the first message to keep so that about `keep_recent` tokens stay, moved
/// forward to a point where the kept part reads on its own: the start of a turn if there is
/// one, otherwise anything but a tool result (which would lose its call).
fn recent_cut(messages: &[Arc<AgentMessage>], keep_recent: u64) -> Option<usize> {
    let mut accumulated = 0;
    let mut candidate = None;
    for (index, message) in messages.iter().enumerate().rev() {
        accumulated += estimate_message_tokens(message);
        if accumulated >= keep_recent {
            candidate = Some(index);
            break;
        }
    }
    let candidate = candidate?;
    let candidate_starts_turn = starts_turn(&messages[candidate]);
    if candidate_starts_turn && candidate > 0 {
        return Some(candidate);
    }
    let search_from = if candidate_starts_turn { 1 } else { candidate + 1 };
    if let Some(next) = (search_from..messages.len()).find(|&index| starts_turn(&messages[index])) {
        return Some(next);
    }
    if candidate == 0 {
        return None;
    }
    let cut = (candidate..messages.len()).find(|&index| !matches!(messages[index].as_ref(), AgentMessage::ToolResult(_)));
    Some(cut.unwrap_or(messages.len()))
}

/// Decide what a compaction of this context replaces. `ids` name the entry of each message.
///
/// A threshold compaction happens only when a recent tail can be kept. A manual one falls back
/// to keeping the last turn. After an overflow the context must shrink whatever it takes: when
/// even the recent tail is too large to keep, only the summary stays.
pub fn plan_compaction(ids: &[String], messages: &[Arc<AgentMessage>], budget: &CompactionBudget, reason: CompactionReason) -> Option<CompactionPlan> {
    let len = messages.len();
    if len == 0 || ids.len() != len {
        return None;
    }
    let last_turn = || (1..len).rev().find(|&index| starts_turn(&messages[index]));
    let mut cut = recent_cut(messages, budget.keep_recent).filter(|&cut| cut > 0);
    match reason {
        CompactionReason::Threshold => {}
        CompactionReason::Manual => {
            if cut.is_none_or(|cut| cut >= len) {
                cut = last_turn();
            }
        }
        CompactionReason::Overflow => {
            if cut.is_none() {
                cut = last_turn();
            }
            let kept: u64 = cut.map_or(u64::MAX, |cut| messages[cut.min(len)..].iter().map(|message| estimate_message_tokens(message)).sum());
            if kept > budget.threshold {
                cut = Some(len);
            }
        }
    }
    let cut = cut?.min(len);
    let only_an_old_summary = messages[..cut].iter().all(|message| matches!(message.as_ref(), AgentMessage::CompactionSummary(_)));
    if reason != CompactionReason::Overflow && (cut >= len || only_an_old_summary) {
        return None;
    }
    Some(CompactionPlan { first_kept_entry_id: ids.get(cut).cloned(), replaced: cut, to_summarize: messages[..cut].to_vec() })
}

fn truncate_chars(text: &str, max_chars: usize) -> (&str, usize) {
    match text.char_indices().nth(max_chars) {
        Some((offset, _)) => (&text[..offset], text[offset..].chars().count()),
        None => (text, 0),
    }
}

fn trimmed(text: &str, max_chars: usize) -> String {
    let text = text.trim();
    if text.is_empty() {
        return "(empty)".to_owned();
    }
    match truncate_chars(text, max_chars) {
        (text, 0) => text.to_owned(),
        (head, omitted) => format!("{}\n\n[... {omitted} more characters truncated]", head.trim_end()),
    }
}

fn render_message(message: &AgentMessage, max_chars: usize) -> String {
    match message {
        AgentMessage::User(user) => {
            let images = user.content.images().len();
            let note = if images > 0 { format!(" [{images} image(s) attached]") } else { String::new() };
            format!("[User]: {}{note}", trimmed(&user.text(), max_chars))
        }
        AgentMessage::Assistant(assistant) => {
            let mut parts = Vec::new();
            let text = assistant.text();
            if !text.trim().is_empty() {
                parts.push(format!("[Assistant]: {}", trimmed(&text, max_chars)));
            }
            let calls: Vec<String> = assistant
                .tool_calls()
                .map(|call| {
                    let arguments: Vec<String> = call.arguments.iter().map(|(key, value)| format!("{key}={value}")).collect();
                    format!("{}({})", call.name, truncate_chars(&arguments.join(", "), TOOL_ARGUMENTS_MAX_CHARS).0)
                })
                .collect();
            if !calls.is_empty() {
                parts.push(format!("[Assistant tool calls]: {}", calls.join("; ")));
            }
            if let (StopReason::Error, Some(error)) = (assistant.stop_reason, &assistant.error_message) {
                parts.push(format!("[Assistant error]: {}", trimmed(error, FALLBACK_LINE_MAX_CHARS)));
            }
            if parts.is_empty() { "[Assistant]: (empty)".to_owned() } else { parts.join("\n") }
        }
        AgentMessage::ToolResult(result) => {
            let status = if result.is_error { "failed" } else { "ok" };
            format!("[Tool result: {} ({status})]: {}", result.tool_name, trimmed(&result.text(), TOOL_RESULT_MAX_CHARS))
        }
        AgentMessage::BashExecution(bash) => {
            format!("[User ran `{}`]: {}", bash.command, trimmed(&bash.output, TOOL_RESULT_MAX_CHARS))
        }
        AgentMessage::Custom(custom) => format!("[{}]: {}", custom.custom_type, trimmed(&custom.content.text(), max_chars)),
        AgentMessage::BranchSummary(summary) => format!("[Summary of another branch]: {}", trimmed(&summary.summary, max_chars)),
        AgentMessage::CompactionSummary(summary) => format!("[Earlier summary]: {}", trimmed(&summary.summary, max_chars)),
    }
}

/// Write a conversation as text for the summarizer, within `max_bytes`.
///
/// Tool output is cut short. When the text is still too long the middle is left out: the start
/// holds the original request and the end holds the latest work.
pub fn serialize_conversation(messages: &[Arc<AgentMessage>], max_bytes: usize) -> String {
    if messages.is_empty() {
        return "(no messages)".to_owned();
    }
    let per_message = (max_bytes / 8).max(TOOL_RESULT_MAX_CHARS);
    let parts: Vec<String> = messages.iter().map(|message| render_message(message, per_message)).collect();
    let cost = |part: &String| part.len() + 2;
    if parts.iter().map(cost).sum::<usize>() <= max_bytes {
        return parts.join("\n\n");
    }
    let head_budget = max_bytes / 4;
    let tail_budget = max_bytes - head_budget;
    let (mut head, mut used) = (0, 0);
    while head < parts.len() && used + cost(&parts[head]) <= head_budget {
        used += cost(&parts[head]);
        head += 1;
    }
    let (mut tail, mut used) = (parts.len(), 0);
    while tail > head && used + cost(&parts[tail - 1]) <= tail_budget {
        used += cost(&parts[tail - 1]);
        tail -= 1;
    }
    let mut kept: Vec<String> = parts[..head].to_vec();
    if tail > head {
        kept.push(format!("[... {} message(s) omitted because the conversation was too long]", tail - head));
    }
    kept.extend_from_slice(&parts[tail..]);
    kept.join("\n\n")
}

/// Files the conversation read, and files it changed. A changed file is not listed as read.
pub fn file_operations(messages: &[Arc<AgentMessage>]) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut read = BTreeSet::new();
    let mut modified = BTreeSet::new();
    for call in messages.iter().filter_map(|message| message.as_assistant()).flat_map(AssistantMessage::tool_calls) {
        let Some(path) = call.arguments.get("path").and_then(|path| path.as_str()).filter(|path| !path.is_empty()) else {
            continue;
        };
        match call.name.as_str() {
            "read" => read.insert(path.to_owned()),
            "edit" | "write" => modified.insert(path.to_owned()),
            _ => false,
        };
    }
    read.retain(|path| !modified.contains(path));
    (read, modified)
}

fn take_block(text: &mut String, tag: &str, into: &mut BTreeSet<String>) {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    while let Some(start) = text.find(&open) {
        let Some(end) = text[start..].find(&close).map(|offset| start + offset) else { break };
        into.extend(text[start + open.len()..end].lines().map(str::trim).filter(|line| !line.is_empty()).map(str::to_owned));
        text.replace_range(start..end + close.len(), "");
    }
}

/// Split the file lists off a summary written by [`with_file_lists`].
pub fn take_file_lists(summary: &str) -> (String, BTreeSet<String>, BTreeSet<String>) {
    let (mut text, mut read, mut modified) = (summary.to_owned(), BTreeSet::new(), BTreeSet::new());
    take_block(&mut text, "read-files", &mut read);
    take_block(&mut text, "modified-files", &mut modified);
    (text.trim().to_owned(), read, modified)
}

/// Append the files a summarized conversation touched, so the model still knows them.
pub fn with_file_lists(summary: &str, read: &BTreeSet<String>, modified: &BTreeSet<String>) -> String {
    let mut text = summary.trim().to_owned();
    let read: Vec<&str> = read.iter().filter(|path| !modified.contains(*path)).map(String::as_str).collect();
    if !read.is_empty() {
        text.push_str(&format!("\n\n<read-files>\n{}\n</read-files>", read.join("\n")));
    }
    if !modified.is_empty() {
        let modified: Vec<&str> = modified.iter().map(String::as_str).collect();
        text.push_str(&format!("\n\n<modified-files>\n{}\n</modified-files>", modified.join("\n")));
    }
    text
}

/// The request text for a compaction summary. `previous` is the summary being extended.
pub fn compaction_prompt(previous: Option<&str>, messages: &[Arc<AgentMessage>], instructions: Option<&str>, max_bytes: usize) -> String {
    let mut prompt = format!("<conversation>\n{}\n</conversation>\n\n", serialize_conversation(messages, max_bytes));
    if let Some(previous) = previous {
        prompt.push_str(&format!("<previous-summary>\n{previous}\n</previous-summary>\n\n"));
    }
    let (intro, format) = if previous.is_some() { (UPDATE_INTRO, UPDATE_FORMAT) } else { (SUMMARIZATION_INTRO, SUMMARY_FORMAT) };
    prompt.push_str(intro);
    prompt.push_str(format);
    if let Some(instructions) = instructions.map(str::trim).filter(|instructions| !instructions.is_empty()) {
        prompt.push_str(&format!("\n\nAdditional focus: {instructions}"));
    }
    prompt
}

/// The request text for the summary of a branch the user is leaving.
pub fn branch_prompt(messages: &[Arc<AgentMessage>], instructions: Option<&str>, replace_instructions: bool, max_bytes: usize) -> String {
    let conversation = serialize_conversation(messages, max_bytes);
    let instructions = instructions.map(str::trim).filter(|instructions| !instructions.is_empty());
    let request = match instructions {
        Some(instructions) if replace_instructions => instructions.to_owned(),
        Some(instructions) => format!("{BRANCH_PROMPT}\n\nAdditional focus: {instructions}"),
        None => BRANCH_PROMPT.to_owned(),
    };
    format!("<conversation>\n{conversation}\n</conversation>\n\n{request}")
}

/// A summary that needs no model: one clipped line per visible message. Do not copy
/// context-only extension text verbatim into the visible transcript as a fallback.
pub fn fallback_summary(messages: &[Arc<AgentMessage>]) -> String {
    let messages: Vec<_> = messages.iter().filter(|message| !message.is_context_only()).collect();
    if messages.is_empty() {
        return "No prior messages.".to_owned();
    }
    let mut lines = vec![format!("Summary of {} earlier message(s), written without a model:", messages.len())];
    for (index, message) in messages.iter().enumerate() {
        let rendered = render_message(message, FALLBACK_LINE_MAX_CHARS);
        let line = rendered.split_whitespace().collect::<Vec<_>>().join(" ");
        let (line, omitted) = truncate_chars(&line, FALLBACK_LINE_MAX_CHARS);
        lines.push(format!("{}. {line}{}", index + 1, if omitted > 0 { "..." } else { "" }));
    }
    lines.join("\n")
}

/// Run one request without tools and return its final message. `Err` holds the failed message,
/// boxed: it is a whole answer, and the ok one is the same size.
pub async fn complete(provider: &dyn ModelProvider, request: StreamRequest, signal: CancellationToken) -> Result<AssistantMessage, Box<AssistantMessage>> {
    let model = request.model.clone();
    let mut stream = provider.stream(request, signal);
    while let Some(event) = stream.next().await {
        match event {
            AssistantMessageEvent::Done { message, .. } => return Ok(message),
            AssistantMessageEvent::Error { error, .. } => return Err(error.into()),
            _ => {}
        }
    }
    Err(AssistantMessage::failure(model, StopReason::Error, "The provider ended the response without a result").into())
}

/// What the messages of a summary request pass through before they are sent. An error stops
/// the request.
pub type RequestFilter = Arc<dyn Fn(Vec<Message>) -> tau_ai::BoxFuture<'static, Result<Vec<Message>, String>> + Send + Sync>;

/// Who writes summaries, and with what limits.
#[derive(Clone)]
pub struct Summarizer {
    pub provider: Arc<dyn ModelProvider>,
    pub model: String,
    /// The session's request options. Reasoning is not requested for summaries.
    pub options: RequestOptions,
    /// Most conversation text to send, in bytes.
    pub max_bytes: usize,
    /// A session's extensions, which see every request before it is sent.
    pub filter: Option<RequestFilter>,
}

impl std::fmt::Debug for Summarizer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Summarizer").field("model", &self.model).field("max_bytes", &self.max_bytes).finish_non_exhaustive()
    }
}

/// A summary and what it cost.
#[derive(Debug, Clone, PartialEq)]
pub struct GeneratedSummary {
    pub text: String,
    pub usage: Option<Usage>,
    pub response_provider: Option<String>,
}

impl Summarizer {
    /// The text budget for a model: three bytes per token of the room below the threshold.
    pub fn max_bytes_for(budget: &CompactionBudget) -> usize {
        usize::try_from(budget.threshold.saturating_mul(3)).unwrap_or(usize::MAX).max(8_000)
    }

    /// One plain request with a system prompt and a single user message.
    pub async fn ask(&self, system: &str, prompt: String, signal: &CancellationToken) -> Result<AssistantMessage, Box<AssistantMessage>> {
        let mut messages = vec![Message::User(UserMessage::new(prompt))];
        if let Some(filter) = &self.filter {
            messages = filter(messages).await.map_err(|reason| Box::new(AssistantMessage::failure(self.model.clone(), StopReason::Error, reason)))?;
        }
        let request = StreamRequest {
            model: self.model.clone(),
            wire_model: self.options.wire_model.clone(),
            system: system.to_owned(),
            messages,
            tools: Vec::new(),
            reasoning: Reasoning::Default,
            max_tokens: self.options.max_tokens,
            supports_images: false,
            session_id: self.options.session_id.clone(),
        };
        complete(self.provider.as_ref(), request, signal.clone()).await
    }

    /// Summarize the messages a compaction replaces. A leading earlier summary is extended
    /// rather than summarized again. A request the model rejects as too large is retried once
    /// with half the text.
    pub async fn compaction_summary(
        &self,
        messages: &[Arc<AgentMessage>],
        instructions: Option<&str>,
        signal: &CancellationToken,
    ) -> Result<GeneratedSummary, String> {
        let (previous, new_messages) = match messages.first().map(Arc::as_ref) {
            Some(AgentMessage::CompactionSummary(summary)) => (Some(take_file_lists(&summary.summary)), &messages[1..]),
            _ => (None, messages),
        };
        let (mut read, mut modified) = file_operations(new_messages);
        if let Some((_, earlier_read, earlier_modified)) = &previous {
            read.extend(earlier_read.iter().cloned());
            modified.extend(earlier_modified.iter().cloned());
        }
        let previous_text = previous.as_ref().map(|(text, _, _)| text.as_str());

        let mut max_bytes = self.max_bytes;
        let mut retried = false;
        loop {
            let prompt = compaction_prompt(previous_text, new_messages, instructions, max_bytes);
            match self.ask(SUMMARIZATION_SYSTEM_PROMPT, prompt, signal).await {
                Ok(message) => {
                    let text = message.text().trim().to_owned();
                    if text.is_empty() {
                        return Err("Compaction summarization returned an empty summary".to_owned());
                    }
                    return Ok(GeneratedSummary {
                        text: with_file_lists(&text, &read, &modified),
                        usage: Some(message.usage).filter(|usage| !usage.is_empty()),
                        response_provider: message.response_provider,
                    });
                }
                Err(error) if !retried && is_context_overflow(&error) => {
                    retried = true;
                    max_bytes /= 2;
                }
                Err(error) => {
                    let reason = error.error_message.unwrap_or_else(|| "the request was aborted".to_owned());
                    return Err(format!("Compaction summarization failed: {reason}"));
                }
            }
        }
    }

    /// Summarize a branch the user is leaving. `None` when the model could not.
    pub async fn branch_summary(
        &self,
        messages: &[Arc<AgentMessage>],
        instructions: Option<&str>,
        replace_instructions: bool,
        signal: &CancellationToken,
    ) -> Option<GeneratedSummary> {
        if messages.is_empty() {
            return None;
        }
        let prompt = branch_prompt(messages, instructions, replace_instructions, self.max_bytes);
        let message = self.ask(SUMMARIZATION_SYSTEM_PROMPT, prompt, signal).await.ok()?;
        let text = message.text().trim().to_owned();
        if text.is_empty() {
            return None;
        }
        let (read, modified) = file_operations(messages);
        Some(GeneratedSummary {
            text: with_file_lists(&format!("{BRANCH_SUMMARY_PREAMBLE}{text}"), &read, &modified),
            usage: Some(message.usage).filter(|usage| !usage.is_empty()),
            response_provider: message.response_provider,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tau_agent::message::CompactionSummaryMessage;
    use tau_ai::providers::fake::{FakeProvider, FakeTurn};
    use tau_ai::{AssistantContent, ContentBlock, ToolCall, ToolResultMessage};

    fn user(text: &str) -> Arc<AgentMessage> {
        Arc::new(AgentMessage::user(text))
    }

    fn assistant(text: &str) -> Arc<AgentMessage> {
        Arc::new(AgentMessage::Assistant(AssistantMessage::from_text(text)))
    }

    fn call(id: &str, name: &str, arguments: serde_json::Value) -> Arc<AgentMessage> {
        let mut message = AssistantMessage::from_text("");
        message.content = vec![AssistantContent::ToolCall(ToolCall::new(id, name, arguments.as_object().cloned().unwrap_or_default()))];
        Arc::new(AgentMessage::Assistant(message))
    }

    fn result(id: &str, name: &str, text: &str) -> Arc<AgentMessage> {
        Arc::new(AgentMessage::ToolResult(ToolResultMessage::new(id, name, vec![ContentBlock::text(text)], false)))
    }

    fn ids(count: usize) -> Vec<String> {
        (0..count).map(|index| format!("e{index}")).collect()
    }

    fn budget(threshold: u64, keep_recent: u64) -> CompactionBudget {
        CompactionBudget { context_window: threshold * 2, threshold, keep_recent }
    }

    #[test]
    fn a_plan_keeps_the_recent_turns_whole() {
        let big = "x".repeat(4_000);
        let messages = vec![user(&big), assistant(&big), user("second"), assistant(&big), user("third"), assistant("done")];
        let plan = plan_compaction(&ids(6), &messages, &budget(10_000, 500), CompactionReason::Threshold).unwrap();
        // The tail reaches 500 tokens inside the fourth message; the cut moves to the next turn.
        assert_eq!(plan.first_kept_entry_id.as_deref(), Some("e4"));
        assert_eq!(plan.replaced, 4);
        assert_eq!(plan.to_summarize.len(), 4);
    }

    #[test]
    fn one_long_turn_is_cut_inside_but_never_at_a_tool_result() {
        let big = "y".repeat(4_000);
        let messages = vec![
            user("do it"),
            call("1", "bash", json!({"command": "a"})),
            result("1", "bash", &big),
            call("2", "bash", json!({"command": "b"})),
            result("2", "bash", &big),
            call("3", "bash", json!({"command": "c"})),
            result("3", "bash", "ok"),
        ];
        let plan = plan_compaction(&ids(7), &messages, &budget(10_000, 600), CompactionReason::Threshold).unwrap();
        // The tail passes 600 tokens at the second result; the next message that is not a result is kept first.
        assert_eq!(plan.first_kept_entry_id.as_deref(), Some("e5"));
    }

    #[test]
    fn a_small_context_is_only_compacted_on_request() {
        let messages = vec![user("one"), assistant("two"), user("three"), assistant("four")];
        assert!(plan_compaction(&ids(4), &messages, &budget(10_000, 5_000), CompactionReason::Threshold).is_none());
        let manual = plan_compaction(&ids(4), &messages, &budget(10_000, 5_000), CompactionReason::Manual).unwrap();
        assert_eq!(manual.first_kept_entry_id.as_deref(), Some("e2"));
        // One turn cannot be compacted by hand, and an old summary alone is not worth a request.
        assert!(plan_compaction(&ids(2), &messages[..2], &budget(10_000, 5_000), CompactionReason::Manual).is_none());
        let summary = Arc::new(AgentMessage::CompactionSummary(CompactionSummaryMessage { summary: "s".into(), tokens_before: 1, timestamp: 1 }));
        let messages = vec![summary, user("next"), assistant("answer")];
        assert!(plan_compaction(&ids(3), &messages, &budget(10_000, 5_000), CompactionReason::Manual).is_none());
    }

    #[test]
    fn an_overflow_with_a_huge_tail_keeps_only_the_summary() {
        let huge = "z".repeat(400_000);
        let messages = vec![user("read it"), call("1", "read", json!({"path": "big.log"})), result("1", "read", &huge)];
        assert!(plan_compaction(&ids(3), &messages, &budget(50_000, 20_000), CompactionReason::Threshold).is_none());
        let plan = plan_compaction(&ids(3), &messages, &budget(50_000, 20_000), CompactionReason::Overflow).unwrap();
        assert_eq!(plan.first_kept_entry_id, None);
        assert_eq!(plan.replaced, 3);
        // A small context that overflowed anyway (the window is smaller than believed) keeps its last turn.
        let messages = vec![user("one"), assistant("two"), user("three")];
        let plan = plan_compaction(&ids(3), &messages, &budget(50_000, 20_000), CompactionReason::Overflow).unwrap();
        assert_eq!(plan.first_kept_entry_id.as_deref(), Some("e2"));
    }

    #[test]
    fn conversations_are_written_with_roles_and_clipped_tool_output() {
        let messages =
            vec![user("fix the bug"), call("1", "read", json!({"path": "src/main.rs"})), result("1", "read", &"line\n".repeat(1_000)), assistant("fixed")];
        let text = serialize_conversation(&messages, 100_000);
        assert!(text.starts_with("[User]: fix the bug\n\n[Assistant tool calls]: read(path=\"src/main.rs\")"));
        assert!(text.contains("[Tool result: read (ok)]: line"));
        assert!(text.contains("more characters truncated]"));
        assert!(text.ends_with("[Assistant]: fixed"));
        assert!(text.len() < 3_000);
    }

    #[test]
    fn a_conversation_over_budget_loses_its_middle() {
        let messages: Vec<_> = (0..40).map(|index| user(&format!("message {index} {}", "w".repeat(200)))).collect();
        let text = serialize_conversation(&messages, 3_000);
        assert!(text.len() <= 3_100);
        assert!(text.starts_with("[User]: message 0 "));
        assert!(text.contains("message(s) omitted because the conversation was too long]"));
        assert!(text.contains("[User]: message 39 "));
        assert!(!text.contains("[User]: message 20 "));
    }

    #[test]
    fn file_lists_are_added_and_read_back() {
        let messages = vec![
            call("1", "read", json!({"path": "a.rs"})),
            call("2", "read", json!({"path": "b.rs"})),
            call("3", "edit", json!({"path": "b.rs", "edits": []})),
            call("4", "write", json!({"path": "c.rs", "content": ""})),
        ];
        let (read, modified) = file_operations(&messages);
        let summary = with_file_lists("## Goal\nship", &read, &modified);
        assert_eq!(summary, "## Goal\nship\n\n<read-files>\na.rs\n</read-files>\n\n<modified-files>\nb.rs\nc.rs\n</modified-files>");
        let (text, read_back, modified_back) = take_file_lists(&summary);
        assert_eq!(text, "## Goal\nship");
        assert_eq!((read_back, modified_back), (read, modified));
    }

    fn summarizer(provider: &FakeProvider) -> Summarizer {
        Summarizer { provider: Arc::new(provider.clone()), model: "m".into(), options: RequestOptions::default(), max_bytes: 40_000, filter: None }
    }

    #[tokio::test]
    async fn an_earlier_summary_is_extended_and_its_files_carried_over() {
        let provider = FakeProvider::new([FakeTurn::text("## Goal\nupdated")]);
        let earlier = with_file_lists("## Goal\nfirst", &BTreeSet::from(["old.rs".to_owned()]), &BTreeSet::new());
        let summary = Arc::new(AgentMessage::CompactionSummary(CompactionSummaryMessage { summary: earlier, tokens_before: 9, timestamp: 1 }));
        let messages = vec![summary, user("now edit"), call("1", "edit", json!({"path": "new.rs"}))];
        let generated = summarizer(&provider).compaction_summary(&messages, Some("keep names"), &CancellationToken::new()).await.unwrap();
        assert_eq!(generated.text, "## Goal\nupdated\n\n<read-files>\nold.rs\n</read-files>\n\n<modified-files>\nnew.rs\n</modified-files>");
        let request = &provider.requests()[0];
        let prompt = request.messages[0].text();
        assert!(prompt.contains("<previous-summary>\n## Goal\nfirst\n</previous-summary>"));
        assert!(prompt.contains("NEW conversation messages"));
        // An update is asked for in the words for an update, not in those for a first summary.
        assert!(prompt.contains("## Goal\n[Preserve existing goals, add new ones if the task expanded]"));
        assert!(!prompt.contains("[What is the user trying to accomplish?"));
        assert!(prompt.ends_with("Additional focus: keep names"));
        assert!(!prompt.contains("[Earlier summary]"));
        assert!(request.tools.is_empty());
        assert_eq!(request.system, SUMMARIZATION_SYSTEM_PROMPT);
    }

    #[tokio::test]
    async fn a_summary_request_that_is_too_large_is_retried_with_less_text() {
        let provider = FakeProvider::new([FakeTurn::error("prompt is too long: 250000 tokens"), FakeTurn::text("short")]);
        let messages: Vec<_> = (0..60).map(|index| user(&format!("{index} {}", "q".repeat(900)))).collect();
        let generated = summarizer(&provider).compaction_summary(&messages, None, &CancellationToken::new()).await.unwrap();
        assert_eq!(generated.text, "short");
        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].messages[0].text().len() < requests[0].messages[0].text().len());

        let failing = FakeProvider::new([FakeTurn::error("upstream unavailable")]);
        let error = summarizer(&failing).compaction_summary(&messages, None, &CancellationToken::new()).await.unwrap_err();
        assert_eq!(error, "Compaction summarization failed: upstream unavailable");
    }

    #[tokio::test]
    async fn branch_summaries_carry_a_preamble_and_fall_back_without_a_model() {
        let provider = FakeProvider::new([FakeTurn::text("## Goal\ntry sqlite"), FakeTurn::error("down")]);
        let messages = vec![user("try sqlite"), call("1", "write", json!({"path": "db.rs", "content": "x"}))];
        let signal = CancellationToken::new();
        let generated = summarizer(&provider).branch_summary(&messages, None, false, &signal).await.unwrap();
        assert!(generated.text.starts_with(BRANCH_SUMMARY_PREAMBLE));
        let asked = provider.requests()[0].messages[0].text();
        assert!(asked.starts_with("<conversation>\n[User]: try sqlite\n"));
        assert!(asked.contains("## Goal\n[What was the user trying to accomplish in this branch?]"));
        assert!(asked.ends_with("Keep each section concise. Preserve exact file paths, function names, and error messages."));
        assert!(!asked.contains("## Critical Context"), "the summary of a branch has no such section");
        assert!(generated.text.ends_with("<modified-files>\ndb.rs\n</modified-files>"));
        assert!(summarizer(&provider).branch_summary(&messages, None, false, &signal).await.is_none());
        let mut messages = messages;
        messages.push(Arc::new(AgentMessage::Custom(tau_agent::CustomMessage {
            custom_type: "context-only".into(),
            content: "Hidden model context".into(),
            display: false,
            details: serde_json::Value::Null,
            timestamp: 0,
        })));
        let fallback = fallback_summary(&messages);
        assert!(!fallback.contains("Hidden model context"));
        assert!(!fallback.contains("context-only"));
        assert!(fallback.starts_with("Summary of 2 earlier message(s), written without a model:\n1. [User]: try sqlite\n2. [Assistant tool calls]: write("));
    }
}
