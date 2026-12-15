//! A scripted provider for deterministic tests, demos and offline end-to-end runs.
//!
//! Each request consumes the next [`FakeTurn`]. Turns can be built in code or loaded from a JSON
//! array, so the real `tau` binary can be exercised without network access.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use crate::builder::{BlockMode, StreamBuilder};
use crate::event::DoneReason;
use crate::message::{JsonObject, Usage};
use crate::provider::{CancellationToken, EventStream, ModelProvider, ProviderError, StreamRequest};
use crate::retry::sleep_unless_cancelled;

/// One scripted response.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FakeTurn {
    #[serde(default)]
    pub thinking: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub tool_calls: Vec<FakeToolCall>,
    /// End with this provider error instead of completing.
    #[serde(default)]
    pub error: Option<String>,
    /// Stream nothing more and wait for cancellation.
    #[serde(default)]
    pub hang: bool,
    #[serde(default)]
    pub usage: Option<Usage>,
    /// Pause before each streamed fragment.
    #[serde(default)]
    pub delay_ms: u64,
    /// `stop` (default) or `length` when the turn has no tool calls.
    #[serde(default)]
    pub stop_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FakeToolCall {
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub arguments: JsonObject,
}

impl FakeTurn {
    pub fn text(text: impl Into<String>) -> Self {
        Self { text: Some(text.into()), ..Self::default() }
    }

    /// A turn that calls one tool. `arguments` must be a JSON object.
    pub fn tool_call(name: impl Into<String>, arguments: Value) -> Self {
        Self::default().with_tool_call(name, arguments)
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self { error: Some(message.into()), ..Self::default() }
    }

    pub fn hang() -> Self {
        Self { hang: true, ..Self::default() }
    }

    pub fn with_tool_call(mut self, name: impl Into<String>, arguments: Value) -> Self {
        let arguments = match arguments {
            Value::Object(object) => object,
            _ => JsonObject::new(),
        };
        self.tool_calls.push(FakeToolCall { id: None, name: name.into(), arguments });
        self
    }

    pub fn with_text(mut self, text: impl Into<String>) -> Self {
        self.text = Some(text.into());
        self
    }

    pub fn with_thinking(mut self, thinking: impl Into<String>) -> Self {
        self.thinking = Some(thinking.into());
        self
    }

    pub fn with_usage(mut self, usage: Usage) -> Self {
        self.usage = Some(usage);
        self
    }

    pub fn with_delay(mut self, delay: Duration) -> Self {
        self.delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
        self
    }
}

#[derive(Debug, Default)]
struct FakeState {
    turns: VecDeque<FakeTurn>,
    requests: Vec<StreamRequest>,
    /// Tool calls made so far, so every call gets its own id as with a real provider.
    calls: usize,
    /// The script to refill from when `turns` runs out, if this provider cycles. A script that runs
    /// off the end answers with an empty turn, which is the right behaviour for a test that counts
    /// requests and the wrong one for a test whose sessions run side by side: there, whose turn lands
    /// first is not knowable, so every session has to be answerable.
    script: Vec<FakeTurn>,
    cycle: bool,
}

/// Replays scripted turns and records every request it receives.
#[derive(Debug, Clone, Default)]
pub struct FakeProvider {
    state: Arc<Mutex<FakeState>>,
}

fn lock(state: &Mutex<FakeState>) -> MutexGuard<'_, FakeState> {
    state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl FakeProvider {
    pub fn new(turns: impl IntoIterator<Item = FakeTurn>) -> Self {
        let turns: Vec<FakeTurn> = turns.into_iter().collect();
        let state = FakeState { turns: turns.clone().into(), requests: Vec::new(), calls: 0, script: turns, cycle: false };
        Self { state: Arc::new(Mutex::new(state)) }
    }

    /// Replay the same script for ever instead of running out.
    ///
    /// For concurrent sessions only: with several running at once the order their requests arrive in
    /// is not knowable, so a script that means "the first session gets this turn" cannot be honoured.
    /// A cycling provider answers every session the same way, which is what a test of *how many*
    /// sessions ran, and what each left on disk, needs.
    pub fn cycling(turns: impl IntoIterator<Item = FakeTurn>) -> Self {
        let turns: Vec<FakeTurn> = turns.into_iter().collect();
        let state = FakeState { turns: turns.clone().into(), requests: Vec::new(), calls: 0, script: turns, cycle: true };
        Self { state: Arc::new(Mutex::new(state)) }
    }

    /// Load turns from a JSON array such as `[{"text": "hi"}, {"toolCalls": [...]}]`.
    pub fn from_json(text: &str) -> Result<Self, ProviderError> {
        let turns: Vec<FakeTurn> = serde_json::from_str(text).map_err(|error| ProviderError::Config(format!("invalid fake provider script: {error}")))?;
        Ok(Self::new(turns))
    }

    pub fn push(&self, turn: FakeTurn) {
        lock(&self.state).turns.push_back(turn);
    }

    /// Every request received so far, in order.
    pub fn requests(&self) -> Vec<StreamRequest> {
        lock(&self.state).requests.clone()
    }

    /// Scripted turns not yet consumed.
    pub fn remaining(&self) -> usize {
        lock(&self.state).turns.len()
    }
}

/// Split text into small fragments, the way real providers stream it.
fn fragments(text: &str) -> Vec<String> {
    let mut pieces = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        current.push(ch);
        if ch == ' ' || ch == '\n' || current.len() >= 12 {
            pieces.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        pieces.push(current);
    }
    pieces
}

impl ModelProvider for FakeProvider {
    fn stream(&self, request: StreamRequest, signal: CancellationToken) -> EventStream {
        let model = request.model.clone();
        let (turn, first_call) = {
            let mut state = lock(&self.state);
            state.requests.push(request);
            if state.turns.is_empty() && state.cycle {
                let script = state.script.clone();
                state.turns.extend(script);
            }
            let turn = state.turns.pop_front();
            let first_call = state.calls;
            state.calls += turn.as_ref().map_or(0, |turn| turn.tool_calls.len());
            (turn, first_call)
        };
        Box::pin(async_stream::stream! {
            let mut out = Vec::new();
            let mut builder = StreamBuilder::new("fake", "fake", &model, BlockMode::Sequential);
            let Some(turn) = turn else {
                builder.fail("fake provider has no scripted response left", None, &mut out);
                for event in out { yield event; }
                return;
            };
            let delay = Duration::from_millis(turn.delay_ms);
            builder.start(&mut out);
            for event in out.drain(..) { yield event; }

            let thinking = turn.thinking.as_deref().map(fragments).unwrap_or_default();
            let text = turn.text.as_deref().map(fragments).unwrap_or_default();
            let pieces = thinking.into_iter().map(|piece| (true, piece))
                .chain(text.into_iter().map(|piece| (false, piece)));
            for (is_thinking, piece) in pieces {
                if !sleep_unless_cancelled(delay, &signal).await {
                    builder.abort(&mut out);
                    for event in out { yield event; }
                    return;
                }
                if is_thinking {
                    builder.thinking_delta(&piece, &mut out);
                } else {
                    builder.text_delta(&piece, &mut out);
                }
                for event in out.drain(..) { yield event; }
            }

            for (index, call) in turn.tool_calls.iter().enumerate() {
                if !sleep_unless_cancelled(delay, &signal).await {
                    builder.abort(&mut out);
                    for event in out { yield event; }
                    return;
                }
                let key = index.to_string();
                let id = call.id.clone().unwrap_or_else(|| format!("fake_call_{}", first_call + index));
                builder.tool_call_start(&key, &id, &call.name, &mut out);
                let json = serde_json::to_string(&call.arguments).unwrap_or_default();
                let split = json.char_indices().nth(json.chars().count() / 2).map_or(0, |(at, _)| at);
                builder.tool_call_delta(&key, &json[..split], &mut out);
                builder.tool_call_delta(&key, &json[split..], &mut out);
                builder.tool_call_end(&key, None, &mut out);
                for event in out.drain(..) { yield event; }
            }

            if turn.hang {
                signal.cancelled().await;
                builder.abort(&mut out);
                for event in out { yield event; }
                return;
            }
            if signal.is_cancelled() {
                builder.abort(&mut out);
            } else if let Some(error) = turn.error {
                builder.fail(error, None, &mut out);
            } else {
                let reason = DoneReason::from_provider(turn.stop_reason.as_deref());
                builder.finish(reason, turn.usage.unwrap_or_default(), &mut out);
            }
            for event in out { yield event; }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{AssistantMessageEvent, ErrorReason};
    use crate::message::StopReason;
    use futures_util::StreamExt;
    use serde_json::json;

    async fn collect(provider: &FakeProvider, signal: CancellationToken) -> Vec<AssistantMessageEvent> {
        provider.stream(StreamRequest { model: "m".into(), ..Default::default() }, signal).collect().await
    }

    #[tokio::test]
    async fn replays_text_and_tool_calls_and_records_requests() {
        let provider = FakeProvider::new([FakeTurn::text("hello there world").with_tool_call("read", json!({"path": "a.txt"}))]);
        let events = collect(&provider, CancellationToken::new()).await;
        let Some(AssistantMessageEvent::Done { reason, message }) = events.last() else { panic!() };
        assert_eq!(*reason, DoneReason::ToolUse);
        assert_eq!(message.text(), "hello there world");
        assert_eq!(message.tool_calls().next().unwrap().arguments["path"], "a.txt");
        assert_eq!(provider.requests().len(), 1);
        assert_eq!(provider.remaining(), 0);

        let events = collect(&provider, CancellationToken::new()).await;
        let Some(AssistantMessageEvent::Error { error, .. }) = events.last() else { panic!() };
        assert!(error.error_message.as_deref().unwrap().contains("no scripted response"));
    }

    #[tokio::test]
    async fn hanging_turn_aborts_on_cancel() {
        let provider = FakeProvider::new([FakeTurn::hang()]);
        let signal = CancellationToken::new();
        let canceller = signal.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            canceller.cancel();
        });
        let events = collect(&provider, signal).await;
        let Some(AssistantMessageEvent::Error { reason, error }) = events.last() else { panic!() };
        assert_eq!(*reason, ErrorReason::Aborted);
        assert_eq!(error.stop_reason, StopReason::Aborted);
    }

    #[tokio::test]
    async fn a_cycling_script_never_runs_out_and_an_ordinary_one_does() {
        let cycling = FakeProvider::cycling([FakeTurn::text("again")]);
        for _ in 0..3 {
            let events = collect(&cycling, CancellationToken::new()).await;
            assert!(events.iter().any(|event| matches!(event, AssistantMessageEvent::TextDelta { .. })), "a turn every time");
        }
        assert_eq!(cycling.requests().len(), 3);
        // The plain provider runs out, which is what makes a forgotten turn show up as a failure.
        let once = FakeProvider::new([FakeTurn::text("only")]);
        collect(&once, CancellationToken::new()).await;
        let events = collect(&once, CancellationToken::new()).await;
        assert!(events.iter().any(|event| matches!(event, AssistantMessageEvent::Error { .. })), "the second caller is told there is nothing scripted");
    }

    #[test]
    fn scripts_load_from_json() {
        let provider =
            FakeProvider::from_json(r#"[{"text": "hi"}, {"toolCalls": [{"name": "bash", "arguments": {"command": "ls"}}]}, {"error": "x"}]"#).unwrap();
        assert_eq!(provider.remaining(), 3);
        assert!(FakeProvider::from_json(r#"[{"txt": "typo"}]"#).is_err());
    }
}
