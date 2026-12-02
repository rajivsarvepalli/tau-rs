//! Provider-safe repair of tool-call history.
//!
//! Providers reject a transcript unless every assistant tool call is followed by exactly one
//! matching tool result. Interrupted runs, crashes and old session files can break that rule.
//! [`repair_tool_history`] restores it deterministically and reports what it changed; applying
//! it to its own output changes nothing.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use tau_ai::{AssistantContent, AssistantMessage, StopReason, ToolResultMessage};

use crate::message::{AgentMessage, interrupted_result, is_interruption};

/// A repaired transcript and a count of each kind of repair.
#[derive(Debug, Clone, Default)]
pub struct ToolHistoryRepair {
    pub messages: Vec<Arc<AgentMessage>>,
    pub changed: bool,
    /// Calls that had no result and received an interruption error.
    pub synthesized_results: usize,
    /// Results whose call does not exist. They are dropped: a call cannot be reconstructed.
    pub dropped_orphan_results: usize,
    /// Extra results for a call that already has one.
    pub dropped_duplicate_results: usize,
    /// Results moved next to their call.
    pub reordered_results: usize,
}

/// Where a selected result came from: its position in the input, or synthesized.
#[derive(Clone)]
struct Selected {
    position: Option<usize>,
    message: Arc<AgentMessage>,
}

fn as_result(message: &AgentMessage) -> Option<&ToolResultMessage> {
    message.as_tool_result()
}

/// Return history where every tool call has exactly one adjacent result, in call order.
///
/// Existing results move next to their calls. A call without a result gets an interruption
/// error. A result without a call is dropped. Of several results for one call, a real result
/// wins over a synthetic interruption.
pub fn repair_tool_history(messages: &[Arc<AgentMessage>]) -> ToolHistoryRepair {
    // (assistant index, call offset from 1) for every tool call, in transcript order.
    let mut occurrences: Vec<(usize, usize, &str, &str)> = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        if let Some(assistant) = message.as_assistant() {
            for (offset, call) in assistant.tool_calls().enumerate() {
                occurrences.push((index, offset + 1, call.id.as_str(), call.name.as_str()));
            }
        }
    }
    let mut results_by_id: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, message) in messages.iter().enumerate() {
        if let Some(result) = as_result(message) {
            results_by_id.entry(result.tool_call_id.as_str()).or_default().push(index);
        }
    }
    if occurrences.is_empty() && results_by_id.is_empty() {
        return ToolHistoryRepair { messages: messages.to_vec(), ..ToolHistoryRepair::default() };
    }

    let mut selected: Vec<Option<Selected>> = vec![None; occurrences.len()];
    let mut used: HashSet<usize> = HashSet::new();

    // Pairs that are already adjacent keep each other, so a repeated id stays with its own turn.
    for (slot, (index, offset, id, _)) in occurrences.iter().enumerate() {
        let expected = index + offset;
        if let Some(candidate) = messages.get(expected)
            && as_result(candidate).is_some_and(|result| result.tool_call_id == *id)
            && used.insert(expected)
        {
            selected[slot] = Some(Selected { position: Some(expected), message: Arc::clone(candidate) });
        }
    }

    let mut repair = ToolHistoryRepair::default();
    let is_real = |position: usize| as_result(&messages[position]).is_some_and(|result| !is_interruption(result));
    for (slot, (index, _, id, name)) in occurrences.iter().enumerate() {
        if selected[slot].is_some() {
            continue;
        }
        let candidates: Vec<usize> =
            results_by_id.get(id).map(|positions| positions.iter().copied().filter(|position| !used.contains(position)).collect()).unwrap_or_default();
        if candidates.is_empty() {
            let synthetic = AgentMessage::ToolResult(interrupted_result(id, name));
            selected[slot] = Some(Selected { position: None, message: Arc::new(synthetic) });
            repair.synthesized_results += 1;
            continue;
        }
        let after: Vec<usize> = candidates.iter().copied().filter(|position| position > index).collect();
        let pool = if after.is_empty() { &candidates } else { &after };
        let choice = pool.iter().copied().find(|position| is_real(*position)).unwrap_or(pool[0]);
        used.insert(choice);
        selected[slot] = Some(Selected { position: Some(choice), message: Arc::clone(&messages[choice]) });
    }

    // A selected interruption gives way to an unused real result for the same call.
    for (slot, (_, _, id, _)) in occurrences.iter().enumerate() {
        let Some(Selected { position: Some(position), .. }) = &selected[slot] else { continue };
        if is_real(*position) {
            continue;
        }
        let replacement =
            results_by_id.get(id).and_then(|positions| positions.iter().copied().find(|candidate| !used.contains(candidate) && is_real(*candidate)));
        if let Some(replacement) = replacement {
            used.remove(position);
            used.insert(replacement);
            selected[slot] = Some(Selected { position: Some(replacement), message: Arc::clone(&messages[replacement]) });
        }
    }

    let mut repaired: Vec<Arc<AgentMessage>> = Vec::with_capacity(messages.len());
    let mut slot = 0;
    for (index, message) in messages.iter().enumerate() {
        if as_result(message).is_some() {
            continue;
        }
        repaired.push(Arc::clone(message));
        while slot < occurrences.len() && occurrences[slot].0 == index {
            if let Some(choice) = selected[slot].take() {
                if choice.position.is_some_and(|position| position != index + occurrences[slot].1) {
                    repair.reordered_results += 1;
                }
                repaired.push(choice.message);
            }
            slot += 1;
        }
    }

    let call_ids: HashSet<&str> = occurrences.iter().map(|(_, _, id, _)| *id).collect();
    for (id, positions) in &results_by_id {
        let unused = positions.iter().filter(|position| !used.contains(position)).count();
        if call_ids.contains(id) {
            repair.dropped_duplicate_results += unused;
        } else {
            repair.dropped_orphan_results += unused;
        }
    }
    repair.changed = repaired.len() != messages.len() || repaired.iter().zip(messages).any(|(new, old)| !Arc::ptr_eq(new, old));
    repair.messages = repaired;
    repair
}

/// Remove what must not be replayed from failed and aborted assistant turns.
///
/// Such a turn is kept in the durable transcript for diagnostics, but only its visible text is
/// safe to send back: partial thinking has no valid signature and a partial tool call has no
/// trustworthy arguments. A failed turn with no text is dropped from the request entirely.
pub fn strip_failed_turns(messages: &[Arc<AgentMessage>]) -> Vec<Arc<AgentMessage>> {
    messages
        .iter()
        .filter_map(|message| {
            let Some(assistant) = message.as_assistant() else { return Some(Arc::clone(message)) };
            if !matches!(assistant.stop_reason, StopReason::Error | StopReason::Aborted) {
                return Some(Arc::clone(message));
            }
            let text: Vec<AssistantContent> =
                assistant.content.iter().filter(|block| matches!(block, AssistantContent::Text(text) if !text.text.trim().is_empty())).cloned().collect();
            if text.is_empty() {
                return None;
            }
            if text.len() == assistant.content.len() {
                return Some(Arc::clone(message));
            }
            let stripped = AssistantMessage { content: text, ..assistant.clone() };
            Some(Arc::new(AgentMessage::Assistant(stripped)))
        })
        .collect()
}

/// The transcript as a provider may see it: failed turns stripped, tool history repaired.
pub fn replayable_history(messages: &[Arc<AgentMessage>]) -> Vec<Arc<AgentMessage>> {
    repair_tool_history(&strip_failed_turns(messages)).messages
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::INTERRUPTED_TOOL_RESULT;
    use tau_ai::{ContentBlock, JsonObject, TextContent, ThinkingContent, ToolCall};

    fn user(text: &str) -> Arc<AgentMessage> {
        Arc::new(AgentMessage::user(text))
    }

    fn assistant(calls: &[&str]) -> Arc<AgentMessage> {
        let mut message = AssistantMessage::from_text("working");
        for id in calls {
            message.content.push(ToolCall::new(*id, "read", JsonObject::new()).into());
        }
        message.stop_reason = if calls.is_empty() { StopReason::Stop } else { StopReason::ToolUse };
        Arc::new(AgentMessage::Assistant(message))
    }

    fn result(id: &str, text: &str) -> Arc<AgentMessage> {
        Arc::new(AgentMessage::ToolResult(ToolResultMessage::new(id, "read", vec![ContentBlock::text(text)], false)))
    }

    fn interrupted(id: &str) -> Arc<AgentMessage> {
        Arc::new(AgentMessage::ToolResult(interrupted_result(id, "read")))
    }

    fn shape(messages: &[Arc<AgentMessage>]) -> Vec<String> {
        messages
            .iter()
            .map(|message| match message.as_ref() {
                AgentMessage::ToolResult(result) => format!("result:{}:{}", result.tool_call_id, result.text()),
                other => other.role().to_owned(),
            })
            .collect()
    }

    #[test]
    fn valid_history_is_untouched_and_shares_its_messages() {
        let history = vec![user("go"), assistant(&["a", "b"]), result("a", "1"), result("b", "2"), assistant(&[])];
        let repair = repair_tool_history(&history);
        assert!(!repair.changed);
        assert!(repair.messages.iter().zip(&history).all(|(new, old)| Arc::ptr_eq(new, old)));
    }

    #[test]
    fn missing_results_are_synthesized_next_to_their_call() {
        let history = vec![user("go"), assistant(&["a", "b"]), result("b", "2"), user("next")];
        let repair = repair_tool_history(&history);
        assert!(repair.changed);
        assert_eq!(repair.synthesized_results, 1);
        assert_eq!(repair.reordered_results, 1);
        assert_eq!(shape(&repair.messages), ["user", "assistant", &format!("result:a:{INTERRUPTED_TOOL_RESULT}"), "result:b:2", "user"]);
        assert!(!repair_tool_history(&repair.messages).changed, "repair is idempotent");
    }

    #[test]
    fn misplaced_duplicate_and_orphan_results() {
        let history = vec![
            result("ghost", "x"),
            assistant(&["a", "b"]),
            user("interleaved"),
            result("b", "2"),
            interrupted("a"),
            result("a", "real"),
            result("a", "again"),
        ];
        let repair = repair_tool_history(&history);
        assert_eq!(shape(&repair.messages), ["assistant", "result:a:real", "result:b:2", "user"]);
        assert_eq!(repair.dropped_orphan_results, 1);
        assert_eq!(repair.dropped_duplicate_results, 2);
        assert_eq!(repair.reordered_results, 1, "b already sat at its expected position; only a moved");
        assert_eq!(repair.synthesized_results, 0);
    }

    #[test]
    fn repeated_ids_stay_with_their_own_turn() {
        let history = vec![assistant(&["x"]), result("x", "first"), assistant(&["x"]), result("x", "second")];
        let repair = repair_tool_history(&history);
        assert!(!repair.changed);
    }

    #[test]
    fn failed_turns_keep_only_their_text() {
        let mut aborted = AssistantMessage::from_text("partial answer");
        aborted.content.insert(0, ThinkingContent::new("unsigned").into());
        aborted.content.push(ToolCall::new("t1", "bash", JsonObject::new()).into());
        aborted.stop_reason = StopReason::Aborted;
        let empty_error = AssistantMessage { stop_reason: StopReason::Error, content: vec![TextContent::new("  ").into()], ..AssistantMessage::default() };
        let history =
            vec![user("go"), Arc::new(AgentMessage::Assistant(aborted)), interrupted("t1"), Arc::new(AgentMessage::Assistant(empty_error)), user("again")];
        let replayable = replayable_history(&history);
        assert_eq!(shape(&replayable), ["user", "assistant", "user"]);
        let kept = replayable[1].as_assistant().unwrap();
        assert_eq!(kept.content.len(), 1);
        assert_eq!(kept.text(), "partial answer");
        assert!(!kept.has_tool_calls());
    }
}
