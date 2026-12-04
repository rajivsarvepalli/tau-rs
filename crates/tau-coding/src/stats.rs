//! Activity and usage totals for a conversation.

use tau_agent::AgentMessage;
use tau_agent::session::{EntryKind, SessionEntry};
use tau_ai::Usage;

use crate::catalog::Cost;

const TOKENS_PER_MILLION: f64 = 1_000_000.0;

/// Totals for one branch of a session, including what compaction has since replaced.
#[derive(Debug, Clone, Copy, PartialEq, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStats {
    /// Messages from the user (and from extensions on the user's behalf).
    pub turn_count: u64,
    pub assistant_message_count: u64,
    pub tool_call_count: u64,
    /// Prompt tokens: fresh input plus cache reads and writes.
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_write_tokens: u64,
    pub latest_prompt_tokens: u64,
    pub latest_cached_input_tokens: u64,
    pub timed_output_tokens: u64,
    pub response_duration_ms: u64,
    pub time_to_first_output_ms: u64,
    pub timed_first_output_count: u64,
    /// US dollars. `None` when some request has no known price, rather than a total that is
    /// too low.
    pub estimated_cost: Option<f64>,
}

impl SessionStats {
    /// The share of prompt tokens served from the provider's cache. `None` when no request
    /// touched a cache, so providers without caching do not show a permanent 0%.
    pub fn cache_hit_rate(&self) -> Option<f64> {
        let cached = self.cached_input_tokens > 0 || self.cache_write_tokens > 0;
        (self.input_tokens > 0 && cached).then(|| self.cached_input_tokens as f64 / self.input_tokens as f64)
    }

    /// The same share for the newest request alone.
    pub fn latest_cache_hit_rate(&self) -> Option<f64> {
        let cached = self.cached_input_tokens > 0 || self.cache_write_tokens > 0;
        (self.latest_prompt_tokens > 0 && cached).then(|| self.latest_cached_input_tokens as f64 / self.latest_prompt_tokens as f64)
    }

    /// Output speed over the responses that were timed, weighted by their size.
    pub fn output_tokens_per_second(&self) -> Option<f64> {
        (self.timed_output_tokens > 0 && self.response_duration_ms > 0).then(|| self.timed_output_tokens as f64 * 1000.0 / self.response_duration_ms as f64)
    }

    pub fn average_time_to_first_output_ms(&self) -> Option<f64> {
        (self.timed_first_output_count > 0).then(|| self.time_to_first_output_ms as f64 / self.timed_first_output_count as f64)
    }
}

/// The price of one response at per-million-token rates. One-hour cache writes are part of
/// the reported cache writes and are billed at their own rate when the catalog has one.
pub fn response_cost(usage: &Usage, rates: &Cost) -> f64 {
    let write_1h = usage.cache_write_1h.unwrap_or(0).min(usage.cache_write);
    let write_5m = usage.cache_write - write_1h;
    (usage.input as f64 * rates.input
        + usage.output as f64 * rates.output
        + usage.cache_read as f64 * rates.cache_read
        + write_5m as f64 * rates.cache_write
        + write_1h as f64 * rates.cache_write_1h.unwrap_or(rates.cache_write))
        / TOKENS_PER_MILLION
}

/// Add up a branch. `pricing` returns the rates for a provider, a model and a prompt size.
pub fn calculate_session_stats(path: &[SessionEntry], pricing: &dyn Fn(&str, &str, u64) -> Option<Cost>) -> SessionStats {
    let mut stats = SessionStats::default();
    let mut cost = 0.0;
    let (mut billable, mut priced) = (false, true);
    let (mut provider, mut model) = ("unknown".to_owned(), "unknown".to_owned());

    for entry in path {
        let (usage, timing) = match &entry.kind {
            EntryKind::CustomMessage { .. } => {
                stats.turn_count += 1;
                continue;
            }
            EntryKind::ModelChange { provider: changed, model: changed_model } => {
                model.clone_from(changed_model);
                if let Some(changed) = changed {
                    provider.clone_from(changed);
                }
                continue;
            }
            EntryKind::Message { message } => match message.as_ref() {
                AgentMessage::User(_) | AgentMessage::Custom(_) => {
                    stats.turn_count += 1;
                    continue;
                }
                AgentMessage::Assistant(assistant) => {
                    stats.assistant_message_count += 1;
                    stats.tool_call_count += assistant.tool_calls().count() as u64;
                    provider.clone_from(&assistant.provider);
                    model.clone_from(&assistant.model);
                    (assistant.usage, assistant.timing)
                }
                _ => continue,
            },
            EntryKind::Compaction { usage: Some(usage), provider: used, model: used_model, .. }
            | EntryKind::BranchSummary { usage: Some(usage), provider: used, model: used_model, .. } => {
                // A summary request is billed like any other; it may name its own model.
                let (previous_provider, previous_model) = (provider.clone(), model.clone());
                provider = used.clone().unwrap_or(previous_provider);
                model = used_model.clone().unwrap_or(previous_model);
                (*usage, None)
            }
            _ => continue,
        };

        let prompt_tokens = usage.prompt_tokens();
        stats.latest_prompt_tokens = prompt_tokens;
        stats.latest_cached_input_tokens = usage.cache_read;
        stats.input_tokens += prompt_tokens;
        stats.cached_input_tokens += usage.cache_read;
        stats.cache_write_tokens += usage.cache_write;
        stats.output_tokens += usage.output;
        if let Some(timing) = timing {
            if usage.output > 0 && timing.total_duration_ms > 0 {
                stats.timed_output_tokens += usage.output;
                stats.response_duration_ms += timing.total_duration_ms;
            }
            if let Some(first) = timing.time_to_first_output_ms {
                stats.time_to_first_output_ms += first;
                stats.timed_first_output_count += 1;
            }
        }
        if prompt_tokens == 0 && usage.output == 0 {
            continue;
        }
        billable = true;
        match pricing(&provider, &model, prompt_tokens) {
            Some(rates) => cost += response_cost(&usage, &rates),
            // No catalog price: trust a cost the provider reported itself, if it did.
            None if usage.cost.total > 0.0 => cost += usage.cost.total,
            None => priced = false,
        }
    }
    stats.estimated_cost = (billable && priced).then_some(cost);
    stats
}

/// One response a session paid for, as its file recorded it.
///
/// The provider and model travel with the tokens rather than sitting on the session because a
/// session answers its own question about them: `/model` in the middle of a conversation changes
/// what is answering, and a compaction may name a model of its own. A total over a whole project
/// therefore has nothing else to group by.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageRecord {
    /// The entry the usage was written in.
    ///
    /// This is the field that lets a total across several files count one response once. `/fork`
    /// copies its parent's entries with their ids, so the same response sits in two files; adding
    /// the files together without this would bill the shared history twice.
    pub entry_id: String,
    /// Unix milliseconds, from the entry that carries the usage.
    pub timestamp: i64,
    pub provider: String,
    pub model: String,
    pub usage: Usage,
}

/// Every response a branch paid for, in the order its file recorded them.
///
/// This walks the same entries [`calculate_session_stats`] adds up, and the two agree by test: a
/// change to what counts as a billed response has to show in both. The difference is shape --
/// the one returns a sum for a branch, this returns the parts, so a caller can add them up by
/// model, by day, or by project instead of by conversation.
pub fn usage_records(path: &[SessionEntry]) -> Vec<UsageRecord> {
    let mut records = Vec::new();
    let (mut provider, mut model) = ("unknown".to_owned(), "unknown".to_owned());
    for entry in path {
        let (usage, used_provider, used_model) = match &entry.kind {
            EntryKind::Message { message } => match message.as_ref() {
                AgentMessage::Assistant(assistant) => {
                    provider.clone_from(&assistant.provider);
                    model.clone_from(&assistant.model);
                    (assistant.usage, provider.clone(), model.clone())
                }
                _ => continue,
            },
            EntryKind::Compaction { usage: Some(usage), provider: used, model: used_model, .. }
            | EntryKind::BranchSummary { usage: Some(usage), provider: used, model: used_model, .. } => {
                // A summary request is billed like any other, and may name the model that ran it.
                provider = used.clone().unwrap_or_else(|| provider.clone());
                model = used_model.clone().unwrap_or_else(|| model.clone());
                (*usage, provider.clone(), model.clone())
            }
            _ => continue,
        };
        records.push(UsageRecord { entry_id: entry.id.clone(), timestamp: entry.timestamp, provider: used_provider, model: used_model, usage });
    }
    records
}

/// `1234567` as `1.2M`, `45300` as `45.3k`.
pub fn format_tokens(value: u64) -> String {
    match value {
        0..=999 => value.to_string(),
        1_000..=999_999 => format!("{:.1}k", value as f64 / 1_000.0),
        _ => format!("{:.1}M", value as f64 / 1_000_000.0),
    }
}

pub fn format_cost(value: f64) -> String {
    if value > 0.0 && value < 0.01 { format!("${value:.4}") } else { format!("${value:.2}") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tau_ai::{AssistantContent, AssistantMessage, ResponseTiming, ToolCall};

    fn entry(kind: EntryKind) -> SessionEntry {
        SessionEntry::new(None, kind)
    }

    fn assistant(model: &str, usage: Usage, calls: usize, timing: Option<ResponseTiming>) -> SessionEntry {
        let mut message = AssistantMessage::new("api", "anthropic", model);
        message.usage = usage;
        message.timing = timing;
        message.content = (0..calls).map(|index| AssistantContent::ToolCall(ToolCall::new(index.to_string(), "bash", Default::default()))).collect();
        entry(EntryKind::Message { message: Arc::new(AgentMessage::Assistant(message)) })
    }

    fn rates(_provider: &str, model: &str, _prompt: u64) -> Option<Cost> {
        (model == "priced").then_some(Cost { input: 3.0, output: 15.0, cache_read: 0.3, cache_write: 3.75, cache_write_1h: Some(6.0) })
    }

    #[test]
    fn a_branch_is_added_up_with_prices_from_the_catalog() {
        let first = Usage { input: 1_000, output: 500, cache_read: 4_000, cache_write: 2_000, cache_write_1h: Some(1_000), ..Usage::default() };
        let timing = ResponseTiming { time_to_first_output_ms: Some(400), total_duration_ms: 5_000 };
        let summary = Usage { input: 10_000, output: 1_000, ..Usage::default() };
        let path = vec![
            entry(EntryKind::ModelChange { provider: Some("anthropic".into()), model: "priced".into() }),
            entry(EntryKind::Message { message: Arc::new(AgentMessage::user("go")) }),
            assistant("priced", first, 2, Some(timing)),
            entry(EntryKind::Compaction {
                summary: "s".into(),
                first_kept_entry_id: None,
                tokens_before: None,
                usage: Some(summary),
                provider: None,
                model: None,
                response_provider: None,
                replaces_entry_ids: None,
            }),
        ];
        let stats = calculate_session_stats(&path, &rates);
        assert_eq!((stats.turn_count, stats.assistant_message_count, stats.tool_call_count), (1, 1, 2));
        assert_eq!(stats.input_tokens, 7_000 + 10_000);
        assert_eq!(stats.output_tokens, 1_500);
        assert_eq!(stats.latest_prompt_tokens, 10_000);
        assert_eq!(stats.output_tokens_per_second(), Some(100.0));
        assert_eq!(stats.average_time_to_first_output_ms(), Some(400.0));
        assert!((stats.cache_hit_rate().unwrap() - 4_000.0 / 17_000.0).abs() < 1e-9);
        let expected = (1_000.0 * 3.0 + 500.0 * 15.0 + 4_000.0 * 0.3 + 1_000.0 * 3.75 + 1_000.0 * 6.0 + 10_000.0 * 3.0 + 1_000.0 * 15.0) / 1e6;
        assert!((stats.estimated_cost.unwrap() - expected).abs() < 1e-9);
    }

    #[test]
    fn an_unpriced_request_makes_the_total_unknown_unless_the_provider_priced_it() {
        let usage = Usage { input: 100, output: 10, ..Usage::default() };
        let stats = calculate_session_stats(&[assistant("mystery", usage, 0, None)], &rates);
        assert_eq!(stats.estimated_cost, None);
        assert_eq!(stats.cache_hit_rate(), None);
        let mut reported = usage;
        reported.cost.total = 0.25;
        let stats = calculate_session_stats(&[assistant("mystery", reported, 0, None)], &rates);
        assert_eq!(stats.estimated_cost, Some(0.25));
        assert_eq!(calculate_session_stats(&[], &rates).estimated_cost, None);
    }

    #[test]
    fn numbers_are_shortened_for_display() {
        assert_eq!(format_tokens(999), "999");
        assert_eq!(format_tokens(45_300), "45.3k");
        assert_eq!(format_tokens(1_234_567), "1.2M");
        assert_eq!(format_cost(0.0042), "$0.0042");
        assert_eq!(format_cost(12.345), "$12.35");
        assert_eq!(format_cost(0.0), "$0.00");
    }
}
