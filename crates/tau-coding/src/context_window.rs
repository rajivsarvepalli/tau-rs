//! How full the model's context is, and when to compact it.
//!
//! Token counts are estimates unless the provider reported usage. The newest successful
//! response says exactly how large the context was at that point; only what came after it is
//! estimated.

use std::sync::Arc;

use tau_agent::{AgentMessage, AgentTool};
use tau_ai::{AssistantContent, AssistantMessage, ContentBlock, UserContent};

/// Bytes of UTF-8 per token, roughly. English runs near four characters per token; scripts
/// with multi-byte characters use more tokens per character, which counting bytes follows.
pub const BYTES_PER_TOKEN: u64 = 4;
pub const MESSAGE_OVERHEAD_TOKENS: u64 = 4;
pub const TOOL_OVERHEAD_TOKENS: u64 = 16;
/// What one image costs, whatever its size: providers scale images down before reading them.
pub const IMAGE_TOKENS: u64 = 1_200;
/// Assumed when neither the provider nor the catalog knows the model's window.
pub const DEFAULT_CONTEXT_WINDOW_TOKENS: u64 = 128_000;
/// Room kept free for the model's answer and the next request.
pub const COMPACTION_RESERVE_TOKENS: u64 = 16_384;
/// How much recent conversation a compaction keeps word for word.
pub const COMPACTION_KEEP_RECENT_TOKENS: u64 = 20_000;

/// When to compact for one model, and how much to keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionBudget {
    pub context_window: u64,
    /// Compact once the context estimate is above this.
    pub threshold: u64,
    /// Recent conversation kept as it is.
    pub keep_recent: u64,
}

impl CompactionBudget {
    /// The budget for a context window. Small windows scale the reserve and the kept tail down,
    /// so a local model with an 8k window still compacts instead of overflowing.
    pub fn for_window(context_window: u64) -> Option<Self> {
        if context_window == 0 {
            return None;
        }
        let reserve = COMPACTION_RESERVE_TOKENS.min(context_window / 5);
        Some(Self::with_threshold(context_window, context_window - reserve))
    }

    /// A budget with an explicit threshold, for example one set in the configuration.
    pub fn with_threshold(context_window: u64, threshold: u64) -> Self {
        let threshold = threshold.max(1);
        Self { context_window, threshold, keep_recent: COMPACTION_KEEP_RECENT_TOKENS.min(threshold / 2) }
    }
}

pub fn estimate_text_tokens(text: &str) -> u64 {
    (text.len() as u64).div_ceil(BYTES_PER_TOKEN)
}

fn blocks_tokens(blocks: &[ContentBlock]) -> u64 {
    blocks
        .iter()
        .map(|block| match block {
            ContentBlock::Text(text) => estimate_text_tokens(&text.text),
            ContentBlock::Image(_) => IMAGE_TOKENS,
        })
        .sum()
}

fn user_content_tokens(content: &UserContent) -> u64 {
    match content {
        UserContent::Text(text) => estimate_text_tokens(text),
        UserContent::Blocks(blocks) => blocks_tokens(blocks),
    }
}

fn json_tokens<T: serde::Serialize>(value: &T) -> u64 {
    serde_json::to_string(value).map(|text| estimate_text_tokens(&text)).unwrap_or(0)
}

/// A rough size for one transcript message.
pub fn estimate_message_tokens(message: &AgentMessage) -> u64 {
    let content = match message {
        AgentMessage::User(message) => user_content_tokens(&message.content),
        AgentMessage::Assistant(message) => message
            .content
            .iter()
            .map(|block| match block {
                AssistantContent::Text(text) => estimate_text_tokens(&text.text),
                AssistantContent::Thinking(thinking) => estimate_text_tokens(&thinking.thinking),
                AssistantContent::ToolCall(call) => estimate_text_tokens(&call.name) + json_tokens(&call.arguments),
            })
            .sum(),
        AgentMessage::ToolResult(message) => estimate_text_tokens(&message.tool_name) + blocks_tokens(&message.content),
        AgentMessage::BashExecution(message) if message.exclude_from_context => return 0,
        AgentMessage::BashExecution(message) => estimate_text_tokens(&message.command) + estimate_text_tokens(&message.output) + 8,
        AgentMessage::Custom(message) => user_content_tokens(&message.content),
        // The summary wrappers add a sentence around the text.
        AgentMessage::BranchSummary(message) => estimate_text_tokens(&message.summary) + 24,
        AgentMessage::CompactionSummary(message) => estimate_text_tokens(&message.summary) + 24,
    };
    MESSAGE_OVERHEAD_TOKENS + content
}

/// A rough size for one tool definition.
pub fn estimate_tool_tokens(tool: &AgentTool) -> u64 {
    TOOL_OVERHEAD_TOKENS + estimate_text_tokens(&tool.name) + estimate_text_tokens(&tool.description) + json_tokens(&tool.parameters)
}

/// The context size a response reports: everything the model read plus what it wrote.
pub fn provider_context_tokens(message: &AssistantMessage) -> u64 {
    let usage = &message.usage;
    if usage.total_tokens > 0 { usage.total_tokens } else { usage.input + usage.output + usage.cache_read + usage.cache_write }
}

/// The best available accounting of one request's context.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ContextUsage {
    pub total_tokens: u64,
    /// Estimated parts. With provider usage, only what follows the reporting response.
    pub system_tokens: u64,
    pub message_tokens: u64,
    pub tool_tokens: u64,
    pub message_count: usize,
    pub tool_count: usize,
    /// Tokens the provider reported for the prefix; zero when the whole figure is an estimate.
    pub provider_tokens: u64,
    /// Estimated tokens after the reporting response.
    pub trailing_tokens: u64,
}

impl ContextUsage {
    pub fn uses_provider_usage(&self) -> bool {
        self.provider_tokens > 0
    }

    /// Share of the window in use, from 0 to 1 and beyond.
    pub fn fraction_of(&self, context_window: u64) -> f64 {
        if context_window == 0 { 0.0 } else { self.total_tokens as f64 / context_window as f64 }
    }
}

/// The newest usage report that still describes the start of this context.
///
/// A compaction or a branch summary puts a newer message in front of older ones. A response
/// older than something before it was measured against a different context and is skipped.
fn last_applicable_usage(messages: &[Arc<AgentMessage>]) -> Option<(usize, u64)> {
    let mut newest_before = i64::MIN;
    let mut found = None;
    for (index, message) in messages.iter().enumerate() {
        if let AgentMessage::Assistant(assistant) = message.as_ref() {
            let tokens = provider_context_tokens(assistant);
            if assistant.timestamp >= newest_before && !assistant.stop_reason.is_failure() && tokens > 0 {
                found = Some((index, tokens));
            }
        }
        newest_before = newest_before.max(message.timestamp());
    }
    found
}

/// Account for the context of the next request.
pub fn estimate_context_usage(system: &str, messages: &[Arc<AgentMessage>], tools: &[AgentTool]) -> ContextUsage {
    let base = ContextUsage { message_count: messages.len(), tool_count: tools.len(), ..ContextUsage::default() };
    if let Some((index, provider_tokens)) = last_applicable_usage(messages) {
        let trailing = &messages[index + 1..];
        let message_tokens: u64 = trailing.iter().map(|message| estimate_message_tokens(message)).sum();
        // Tools a result added after the report were not part of the measured request.
        let added: Vec<&str> = trailing
            .iter()
            .filter_map(|message| message.as_tool_result())
            .filter_map(|result| result.added_tool_names.as_ref())
            .flatten()
            .map(String::as_str)
            .collect();
        let tool_tokens: u64 = tools.iter().filter(|tool| added.contains(&tool.name.as_str())).map(estimate_tool_tokens).sum();
        let trailing_tokens = message_tokens + tool_tokens;
        return ContextUsage { total_tokens: provider_tokens + trailing_tokens, message_tokens, tool_tokens, provider_tokens, trailing_tokens, ..base };
    }
    let system_tokens = estimate_text_tokens(system);
    let message_tokens: u64 = messages.iter().map(|message| estimate_message_tokens(message)).sum();
    let tool_tokens: u64 = tools.iter().map(estimate_tool_tokens).sum();
    let total_tokens = system_tokens + message_tokens + tool_tokens;
    ContextUsage { total_tokens, system_tokens, message_tokens, tool_tokens, trailing_tokens: total_tokens, ..base }
}

/// Whether a failed response says the request did not fit the model's context.
pub fn is_context_overflow(message: &AssistantMessage) -> bool {
    const MARKERS: [&str; 16] = [
        "context length",
        "context window",
        "context limit",
        "context_length_exceeded",
        "maximum context",
        "max context",
        "input is too long",
        "input length",
        "prompt is too long",
        "too many tokens",
        "too many input tokens",
        "token limit",
        "exceeds the limit",
        "exceeded the limit",
        "request too large",
        "exceeds the model's maximum",
    ];
    if !message.stop_reason.is_failure() {
        return false;
    }
    let text = message.error_message.as_deref().unwrap_or_default().to_lowercase();
    MARKERS.iter().any(|marker| text.contains(marker))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tau_ai::{StopReason, ToolResultMessage, Usage};

    fn user(text: &str, timestamp: i64) -> Arc<AgentMessage> {
        let mut message = tau_ai::UserMessage::new(text);
        message.timestamp = timestamp;
        Arc::new(AgentMessage::User(message))
    }

    fn assistant(text: &str, timestamp: i64, total: u64) -> Arc<AgentMessage> {
        let mut message = AssistantMessage::from_text(text);
        message.timestamp = timestamp;
        message.usage = Usage { input: total, total_tokens: total, ..Usage::default() };
        Arc::new(AgentMessage::Assistant(message))
    }

    #[test]
    fn text_estimates_round_up_and_count_bytes() {
        assert_eq!(estimate_text_tokens(""), 0);
        assert_eq!(estimate_text_tokens("abc"), 1);
        assert_eq!(estimate_text_tokens("abcde"), 2);
        // Three bytes per character: more tokens than the same number of Latin letters.
        assert_eq!(estimate_text_tokens("日本語のテキスト"), 6);
    }

    #[test]
    fn images_and_tool_calls_count() {
        let blocks = vec![ContentBlock::text("abcd"), ContentBlock::image("AAAA", "image/png")];
        let message = AgentMessage::ToolResult(ToolResultMessage::new("1", "read", blocks, false));
        assert_eq!(estimate_message_tokens(&message), MESSAGE_OVERHEAD_TOKENS + 1 + 1 + IMAGE_TOKENS);
    }

    #[test]
    fn without_usage_everything_is_estimated() {
        let messages = vec![user("abcdefgh", 1)];
        let usage = estimate_context_usage("system..", &messages, &[]);
        assert!(!usage.uses_provider_usage());
        assert_eq!(usage.system_tokens, 2);
        assert_eq!(usage.message_tokens, MESSAGE_OVERHEAD_TOKENS + 2);
        assert_eq!(usage.total_tokens, usage.system_tokens + usage.message_tokens);
    }

    #[test]
    fn provider_usage_anchors_the_estimate() {
        let messages = vec![user("question", 1), assistant("answer", 2, 5_000), user("abcdefgh", 3)];
        let usage = estimate_context_usage("a long system prompt", &messages, &[]);
        assert_eq!(usage.provider_tokens, 5_000);
        assert_eq!(usage.trailing_tokens, MESSAGE_OVERHEAD_TOKENS + 2);
        assert_eq!(usage.total_tokens, 5_000 + MESSAGE_OVERHEAD_TOKENS + 2);
        assert_eq!(usage.system_tokens, 0);
    }

    #[test]
    fn usage_measured_before_a_newer_prefix_is_ignored() {
        // A compaction summary written at t=10 sits in front of a response from t=5.
        let summary = Arc::new(AgentMessage::CompactionSummary(tau_agent::message::CompactionSummaryMessage {
            summary: "earlier work".into(),
            tokens_before: 90_000,
            timestamp: 10,
        }));
        let messages = vec![summary, assistant("kept", 5, 90_000), user("next", 11)];
        let usage = estimate_context_usage("", &messages, &[]);
        assert!(!usage.uses_provider_usage());
        // A response after the compaction anchors again.
        let mut messages = messages;
        messages.push(assistant("new", 12, 4_000));
        assert_eq!(estimate_context_usage("", &messages, &[]).provider_tokens, 4_000);
    }

    #[test]
    fn failed_responses_do_not_anchor() {
        let mut failed = AssistantMessage::failure("m", StopReason::Error, "boom");
        failed.timestamp = 2;
        failed.usage.total_tokens = 900;
        let messages = vec![user("q", 1), Arc::new(AgentMessage::Assistant(failed))];
        assert!(!estimate_context_usage("", &messages, &[]).uses_provider_usage());
    }

    #[test]
    fn budgets_scale_with_the_window() {
        let large = CompactionBudget::for_window(200_000).unwrap();
        assert_eq!(large.threshold, 200_000 - COMPACTION_RESERVE_TOKENS);
        assert_eq!(large.keep_recent, COMPACTION_KEEP_RECENT_TOKENS);
        let small = CompactionBudget::for_window(8_192).unwrap();
        assert_eq!(small.threshold, 8_192 - 8_192 / 5);
        assert_eq!(small.keep_recent, small.threshold / 2);
        assert!(CompactionBudget::for_window(0).is_none());
    }

    #[test]
    fn overflow_errors_are_recognized() {
        let overflow = AssistantMessage::failure("m", StopReason::Error, "This model's maximum context length is 8192 tokens");
        assert!(is_context_overflow(&overflow));
        assert!(!is_context_overflow(&AssistantMessage::failure("m", StopReason::Error, "rate limited")));
        assert!(!is_context_overflow(&AssistantMessage::from_text("the context window is large")));
    }
}
