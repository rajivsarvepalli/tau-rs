//! Behaviour of the harness: queues, listeners, run ownership and repair.

#![allow(clippy::unwrap_used)]

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Concurrency, assert_well_formed, echo_tool, harness, kinds, roles, sleep_tool, tool_results};
use futures_util::StreamExt;
use serde_json::json;
use tau_agent::{
    AgentEvent, AgentHarness, AgentHarnessConfig, AgentHooks, AgentMessage, AgentTool, AgentToolResult, AgentTurnContext, HarnessError,
    INTERRUPTED_TOOL_RESULT, QueueMode, ToolContext, TurnDecision,
};
use tau_ai::providers::fake::FakeTurn;
use tau_ai::{
    AssistantMessage, AssistantMessageEvent, BoxFuture, CancellationToken, DoneReason, EventStream, JsonObject, Message, ModelProvider, StopReason,
    StreamRequest, ToolCall,
};

#[tokio::test]
async fn a_second_run_is_refused_while_one_is_active() {
    let (harness, _) = harness(vec![FakeTurn::hang()], vec![]);
    let run = harness.prompt(AgentMessage::user("go")).unwrap();
    assert!(harness.is_running());
    assert_eq!(harness.prompt(AgentMessage::user("again")).unwrap_err(), HarnessError::AlreadyRunning);
    assert_eq!(harness.continue_run().unwrap_err(), HarnessError::AlreadyRunning);
    harness.cancel();
    run.collect().await;
    assert!(!harness.is_running());
    assert_eq!(roles(&harness.messages()), ["user", "assistant"], "the refused prompt was not appended");
}

#[tokio::test]
async fn steering_is_read_after_the_current_turn_and_follow_ups_when_the_run_would_stop() {
    let turns = vec![FakeTurn::tool_call("echo", json!({"text": "x"})), FakeTurn::text("saw steering"), FakeTurn::text("saw follow-up")];
    let (harness, provider) = harness(turns, vec![echo_tool()]);
    // Queue from a listener: it runs inside the run, exactly when the tool starts. A reader
    // may see the same event later, because the run does not wait for its reader.
    let queueing = harness.clone();
    let queued = std::sync::atomic::AtomicBool::new(false);
    let _subscription = harness.subscribe_fn(move |event| {
        if matches!(event, AgentEvent::ToolExecutionStart { .. }) && !queued.swap(true, std::sync::atomic::Ordering::SeqCst) {
            queueing.follow_up(AgentMessage::user("and then this"));
            let queue = queueing.steer(AgentMessage::user("actually, do that"));
            assert_eq!((queue.steering.len(), queue.follow_up.len()), (1, 1));
        }
    });
    harness.prompt(AgentMessage::user("go")).unwrap().collect().await;
    let texts: Vec<String> = harness.messages().iter().map(|message| message.text()).collect();
    assert_eq!(
        texts,
        ["go", "", "x", "actually, do that", "saw steering", "and then this", "saw follow-up"],
        "steering comes right after the tool results; the follow-up waits until the agent would stop"
    );
    assert_eq!(provider.requests().len(), 3);
    assert_eq!(harness.queued_messages().count(), 0);
}

#[tokio::test]
async fn queue_modes_and_queue_editing() {
    let (harness, provider) = harness(vec![FakeTurn::text("one"), FakeTurn::text("two"), FakeTurn::text("three")], vec![]);
    harness.follow_up(AgentMessage::user("a"));
    harness.follow_up(AgentMessage::user("b"));
    harness.follow_up(AgentMessage::user("c"));
    assert_eq!(harness.pop_latest_follow_up().unwrap().text(), "c");
    harness.prompt(AgentMessage::user("go")).unwrap().collect().await;
    assert_eq!(provider.requests().len(), 3, "one follow-up per turn by default");

    let (harness, provider) = common::harness(vec![FakeTurn::text("one"), FakeTurn::text("two")], vec![]);
    harness.update_config(|config| config.queue_mode = QueueMode::All);
    harness.follow_up(AgentMessage::user("a"));
    harness.follow_up(AgentMessage::user("b"));
    harness.steer(AgentMessage::user("s"));
    assert_eq!(harness.pop_latest_steering().unwrap().text(), "s");
    harness.prompt(AgentMessage::user("go")).unwrap().collect().await;
    assert_eq!(provider.requests().len(), 2, "both follow-ups in one turn");
    assert_eq!(provider.requests()[1].messages.len(), 4);
    harness.steer(AgentMessage::user("left over"));
    assert_eq!(harness.clear_queues().count(), 1);
    assert_eq!(harness.queued_messages().count(), 0);
}

#[tokio::test]
async fn listeners_hear_every_event_before_the_reader_and_can_be_removed() {
    let (harness, _) = harness(vec![FakeTurn::text("hi"), FakeTurn::text("again")], vec![]);
    let heard = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&heard);
    let subscription = harness.subscribe_fn(move |event| sink.lock().unwrap().push(event.kind()));
    let mut run = harness.prompt(AgentMessage::user("go")).unwrap();
    let mut read = 0;
    while let Some(event) = run.next().await {
        read += 1;
        assert!(heard.lock().unwrap().len() >= read, "listener had not heard {} yet", event.kind());
    }
    assert_eq!(heard.lock().unwrap().len(), read);
    subscription.unsubscribe();
    harness.prompt(AgentMessage::user("more")).unwrap().collect().await;
    assert_eq!(heard.lock().unwrap().len(), read, "a removed listener hears nothing");
}

#[tokio::test]
async fn a_run_whose_reader_goes_away_is_cancelled_but_finishes_for_listeners() {
    let concurrency = Arc::new(Concurrency::default());
    let (harness, _) =
        harness(vec![FakeTurn::tool_call("nap", json!({"ms": 60000, "tag": "t"})), FakeTurn::text("never")], vec![sleep_tool("nap", concurrency)]);
    let heard = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&heard);
    harness.subscribe_fn(move |event| sink.lock().unwrap().push(event.clone())).forever();
    let mut run = harness.prompt(AgentMessage::user("go")).unwrap();
    while let Some(event) = run.next().await {
        if matches!(event, AgentEvent::ToolExecutionStart { .. }) {
            break;
        }
    }
    drop(run);
    for _ in 0..200 {
        if !harness.is_running() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!harness.is_running(), "the run ended after its reader was dropped");
    let heard = heard.lock().unwrap();
    let names = kinds(&heard);
    assert!(names.contains(&"message_end:toolResult".to_owned()), "{names:?}");
    assert_eq!(names.last().map(String::as_str), Some("agent_end"));
    assert_eq!(tool_results(&harness.messages()), [("t interrupted".to_owned(), true)]);
    assert_eq!(roles(&harness.messages()), ["user", "assistant", "toolResult", "assistant"]);
}

#[tokio::test]
async fn a_detached_run_continues_without_a_reader() {
    let (harness, _) = harness(vec![FakeTurn::tool_call("echo", json!({"text": "x"})), FakeTurn::text("finished")], vec![echo_tool()]);
    harness.prompt(AgentMessage::user("go")).unwrap().detach();
    for _ in 0..200 {
        if !harness.is_running() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(harness.messages().last().unwrap().text(), "finished");
}

#[tokio::test]
async fn dangling_tool_calls_are_repaired_at_run_start_and_announced() {
    let mut interrupted = AssistantMessage::from_text("working");
    interrupted.content.push(ToolCall::new("lost", "echo", JsonObject::new()).into());
    let (harness, provider) = harness(vec![FakeTurn::text("resumed")], vec![echo_tool()]);
    harness.append_message(AgentMessage::user("earlier"));
    harness.append_message(AgentMessage::Assistant(interrupted));
    let events = harness.prompt(AgentMessage::user("continue")).unwrap().collect().await;
    common::assert_well_formed("a run", &events);
    assert_eq!(
        kinds(&events)[..6],
        ["agent_start", "turn_start", "message_start:toolResult", "message_end:toolResult", "message_start:user", "message_end:user"]
    );
    assert_eq!(tool_results(&harness.messages()), [(INTERRUPTED_TOOL_RESULT.to_owned(), true)]);
    let request = &provider.requests()[0];
    let Message::ToolResult(result) = &request.messages[2] else { panic!("{:?}", request.messages) };
    assert_eq!(result.tool_call_id, "lost");
    assert!(harness.append_interrupted_tool_results().is_empty(), "nothing left to repair");
}

#[tokio::test]
async fn a_run_under_the_hosts_signal_stops_with_it_even_when_it_was_cancelled_first() {
    let (harness, provider) = harness(vec![FakeTurn::text("never asked for")], vec![]);
    let signal = CancellationToken::new();
    signal.cancel();
    let events = harness.prompt_under(AgentMessage::user("go"), &signal).unwrap().collect().await;
    common::assert_well_formed("a run", &events);
    assert_eq!(kinds(&events).last().map(String::as_str), Some("agent_end"));
    assert!(provider.requests().is_empty(), "no request is made for a run that was cancelled before it began");
    assert_eq!(harness.messages().last().unwrap().as_assistant().unwrap().stop_reason, StopReason::Aborted);
    assert_eq!(roles(&harness.messages()), ["user", "assistant"]);

    let (harness, _) = common::harness(vec![FakeTurn::hang()], vec![]);
    let signal = CancellationToken::new();
    let run = harness.prompt_under(AgentMessage::user("go"), &signal).unwrap();
    signal.cancel();
    run.collect().await;
    assert_eq!(harness.messages().last().unwrap().as_assistant().unwrap().stop_reason, StopReason::Aborted);
    assert!(!harness.is_running());
}

#[tokio::test]
async fn a_panic_inside_a_run_still_ends_it_with_agent_end_and_a_sound_transcript() {
    let turns = vec![FakeTurn::tool_call("echo", json!({"text": "x"})), FakeTurn::text("still usable")];
    let (harness, _) = harness(turns, vec![echo_tool()]);
    harness
        .subscribe_fn(|event| {
            if matches!(event, AgentEvent::ToolExecutionStart { .. }) {
                panic!("the listener broke");
            }
        })
        .forever();
    let events = harness.prompt(AgentMessage::user("go")).unwrap().collect().await;
    common::assert_well_formed("a run", &events);
    assert_eq!(kinds(&events).last().map(String::as_str), Some("agent_end"));
    assert!(!harness.is_running());
    assert_eq!(roles(&harness.messages()), ["user", "assistant", "toolResult", "assistant"]);
    assert_eq!(tool_results(&harness.messages()), [(INTERRUPTED_TOOL_RESULT.to_owned(), true)], "the call that was cut off has a result");
    let last = harness.messages().last().unwrap().as_assistant().unwrap().clone();
    assert_eq!(last.stop_reason, StopReason::Error);
    assert_eq!(last.error_message.as_deref(), Some("The agent stopped because of an internal error: the listener broke"));

    harness.prompt(AgentMessage::user("again")).unwrap().collect().await;
    assert_eq!(harness.messages().last().unwrap().text(), "still usable", "the harness runs again afterwards");
}

#[tokio::test]
async fn a_listener_that_keeps_failing_does_not_keep_agent_end_from_the_others() {
    let (harness, _) = harness(vec![FakeTurn::text("an answer")], vec![]);
    // One listener fails on every message that ends, also on the ones that close the run.
    harness
        .subscribe_fn(|event| {
            if matches!(event, AgentEvent::MessageEnd { .. }) {
                panic!("the listener broke again");
            }
        })
        .forever();
    let heard = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&heard);
    harness.subscribe_fn(move |event| sink.lock().unwrap().push(event.kind().to_owned())).forever();

    let events = harness.prompt(AgentMessage::user("go")).unwrap().collect().await;
    common::assert_well_formed("a run", &events);
    assert_eq!(kinds(&events).last().map(String::as_str), Some("agent_end"), "the reader still gets the end of the run");
    assert_eq!(heard.lock().unwrap().last().map(String::as_str), Some("agent_end"), "and so does a listener that works");
    assert!(!harness.is_running());
    let last = harness.messages().last().unwrap().as_assistant().unwrap().clone();
    assert_eq!(last.error_message.as_deref(), Some("The agent stopped because of an internal error: the listener broke again"));
}

#[tokio::test]
async fn whatever_a_listener_fails_on_every_start_has_its_end_and_everyone_gets_the_same_events() {
    type Breaks = fn(&AgentEvent) -> bool;
    let prompt: Breaks = |event| matches!(event, AgentEvent::MessageStart { message } if message.role() == "user");
    let answer: Breaks = |event| matches!(event, AgentEvent::MessageEnd { message } if message.role() == "assistant");
    let cases: [(&str, Breaks, &[&str]); 8] = [
        ("the start of the run", |event| matches!(event, AgentEvent::AgentStart), &["user", "assistant"]),
        ("the start of a turn", |event| matches!(event, AgentEvent::TurnStart), &["user", "assistant"]),
        ("the prompt", prompt, &["user", "assistant"]),
        ("a response that ends", answer, &["user", "assistant", "toolResult", "assistant"]),
        ("a response that is streaming", |event| matches!(event, AgentEvent::MessageUpdate { .. }), &["user", "assistant"]),
        ("a tool that starts", |event| matches!(event, AgentEvent::ToolExecutionStart { .. }), &["user", "assistant", "toolResult", "assistant"]),
        ("a tool that ends", |event| matches!(event, AgentEvent::ToolExecutionEnd { .. }), &["user", "assistant", "toolResult", "assistant"]),
        ("the end of a turn", |event| matches!(event, AgentEvent::TurnEnd { .. }), &["user", "assistant", "toolResult", "assistant"]),
    ];
    for (what, breaks, conversation) in cases {
        let turns = vec![FakeTurn::tool_call("echo", json!({"text": "x"})), FakeTurn::text("never asked for")];
        let (harness, provider) = harness(turns, vec![echo_tool()]);
        // A listener that fails once, and after it one that works.
        let failed = std::sync::atomic::AtomicBool::new(false);
        harness
            .subscribe_fn(move |event| {
                if breaks(event) && !failed.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    panic!("the listener broke");
                }
            })
            .forever();
        let heard = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&heard);
        harness.subscribe_fn(move |event| sink.lock().unwrap().push(event.clone())).forever();

        let events = harness.prompt(AgentMessage::user("go")).unwrap().collect().await;
        common::assert_well_formed("a run", &events);
        assert_well_formed(what, &events);
        assert_eq!(*heard.lock().unwrap(), events, "{what}: the listener that works and the reader get the same events");
        assert!(!harness.is_running(), "{what}");

        // The conversation is whole, ends with what went wrong, and `agent_end` lists it.
        let messages = harness.messages();
        assert_eq!(roles(&messages), conversation, "{what}");
        let last = messages.last().unwrap().as_assistant().unwrap();
        assert_eq!(last.error_message.as_deref(), Some("The agent stopped because of an internal error: the listener broke"), "{what}");
        let Some(AgentEvent::AgentEnd { messages: added }) = events.last() else { panic!("{what}") };
        assert!(added.len() == messages.len() && added.iter().zip(&messages).all(|(added, known)| Arc::ptr_eq(added, known)), "{what}: {:?}", roles(added));
        // Every message of it was announced once, so a listener that saves messages has it all.
        let ended: Vec<&Arc<AgentMessage>> =
            events.iter().filter_map(|event| if let AgentEvent::MessageEnd { message } = event { Some(message) } else { None }).collect();
        assert!(ended.len() == messages.len() && ended.iter().zip(&messages).all(|(ended, known)| Arc::ptr_eq(ended, known)), "{what}");
        assert!(provider.requests().len() <= 1, "{what}: the run did not go on");
    }
}

#[tokio::test]
async fn a_tool_that_ended_keeps_its_own_result_when_a_listener_fails_on_its_end() {
    let turns = vec![FakeTurn::tool_call("echo", json!({"text": "it ran"})), FakeTurn::text("never asked for")];
    let (harness, _) = harness(turns, vec![echo_tool()]);
    let failed = std::sync::atomic::AtomicBool::new(false);
    harness
        .subscribe_fn(move |event| {
            if matches!(event, AgentEvent::ToolExecutionEnd { .. }) && !failed.swap(true, std::sync::atomic::Ordering::SeqCst) {
                panic!("the listener broke on the tool's end");
            }
        })
        .forever();
    let events = harness.prompt(AgentMessage::user("go")).unwrap().collect().await;
    assert_well_formed("a run whose listener fails on a tool's end", &events);
    // The tool ran and said so; the conversation has what it said, not an interruption.
    assert_eq!(tool_results(&harness.messages()), [("it ran".to_owned(), false)]);
    let announced: Vec<(String, bool)> = events
        .iter()
        .filter_map(|event| if let AgentEvent::MessageEnd { message } = event { message.as_tool_result() } else { None })
        .map(|result| (result.text(), result.is_error))
        .collect();
    assert_eq!(announced, [("it ran".to_owned(), false)], "the result announced once, as it was");
    assert!(!events.iter().any(|event| matches!(event, AgentEvent::MessageEnd { message } if message.text() == INTERRUPTED_TOOL_RESULT)));
}

#[tokio::test]
async fn recovery_gives_each_turn_its_own_tool_result_and_keeps_call_order() {
    let mut first = FakeTurn::tool_call("echo", json!({"text": "first turn"}));
    first.tool_calls[0].id = Some("reused".to_owned());
    let mut second = FakeTurn::tool_call("hang", json!({})).with_tool_call("echo", json!({"text": "second turn"}));
    second.tool_calls[1].id = Some("reused".to_owned());
    let hang = AgentTool::new("hang", "Wait indefinitely.", json!({"type": "object"}), |_: JsonObject, _: ToolContext| {
        std::future::pending::<Result<AgentToolResult, tau_agent::ToolError>>()
    });
    let (harness, _) = harness(vec![first, second], vec![echo_tool(), hang]);
    harness
        .subscribe_fn(|event| {
            if matches!(event, AgentEvent::ToolExecutionEnd { result, .. } if result.text_content() == "second turn") {
                panic!("the second echo ended first");
            }
        })
        .forever();
    let events = tokio::time::timeout(Duration::from_secs(5), harness.prompt(AgentMessage::user("go")).unwrap().collect()).await.unwrap();
    assert_well_formed("one run with a repeated id in two turns", &events);
    let results = [("first turn".to_owned(), false), (INTERRUPTED_TOOL_RESULT.to_owned(), true), ("second turn".to_owned(), false)];
    assert_eq!(tool_results(&harness.messages()), results);
    let ended: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::MessageEnd { message } => Some(Arc::clone(message)),
            _ => None,
        })
        .collect();
    assert_eq!(tool_results(&ended), results);
    assert!(harness.append_interrupted_tool_results().is_empty());
}

#[tokio::test]
async fn a_dangling_call_with_an_old_id_is_repaired_on_resume() {
    let (harness, _) = harness(vec![FakeTurn::text("done")], vec![echo_tool()]);
    let mut answer = AssistantMessage::from_text("working");
    answer.content.push(ToolCall::new("reused", "echo", JsonObject::new()).into());
    harness.append_message(AgentMessage::user("first"));
    harness.append_message(AgentMessage::Assistant(answer.clone()));
    assert_eq!(harness.append_interrupted_tool_results().len(), 1);
    harness.append_message(AgentMessage::user("second"));
    harness.append_message(AgentMessage::Assistant(answer));
    assert_eq!(harness.append_interrupted_tool_results().len(), 1);
    assert!(harness.append_interrupted_tool_results().is_empty());
}

/// Panics when dropped, with a second payload whose destructor panics too.
struct PanicsWhenDropped(u8);

impl Drop for PanicsWhenDropped {
    fn drop(&mut self) {
        if self.0 != 0 {
            std::panic::panic_any(Self(self.0 - 1));
        }
    }
}

#[tokio::test]
async fn a_panic_whose_payload_panics_when_dropped_still_ends_the_run() {
    let (harness, _) = harness(vec![FakeTurn::text("never asked for")], vec![]);
    let failed = std::sync::atomic::AtomicBool::new(false);
    harness
        .subscribe_fn(move |event| {
            if matches!(event, AgentEvent::TurnStart) && !failed.swap(true, std::sync::atomic::Ordering::SeqCst) {
                std::panic::panic_any(PanicsWhenDropped(2));
            }
        })
        .forever();
    let events = tokio::time::timeout(Duration::from_secs(10), harness.prompt(AgentMessage::user("go")).unwrap().collect()).await.expect("the run ended");
    assert_well_formed("a run whose listener's panic panics again when dropped", &events);
    assert!(matches!(events.last(), Some(AgentEvent::AgentEnd { .. })), "{:?}", kinds(&events));
    assert!(!harness.is_running());
}

#[tokio::test]
async fn panicking_payloads_from_multiple_listeners_do_not_cut_off_event_delivery() {
    let (harness, _) = harness(vec![FakeTurn::text("never asked for")], vec![]);
    for _ in 0..2 {
        harness
            .subscribe_fn(|event| {
                if matches!(event, AgentEvent::TurnStart | AgentEvent::AgentEnd { .. }) {
                    std::panic::panic_any(PanicsWhenDropped(2));
                }
            })
            .forever();
    }
    let heard = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&heard);
    harness.subscribe_fn(move |event| sink.lock().unwrap().push(event.clone())).forever();
    let events = tokio::time::timeout(Duration::from_secs(5), harness.prompt(AgentMessage::user("go")).unwrap().collect()).await.unwrap();
    assert_well_formed("a run with two panicking listeners", &events);
    assert_eq!(*heard.lock().unwrap(), events);
}

#[tokio::test]
async fn a_tool_whose_panic_payload_panics_still_only_fails_the_call() {
    let breaking = AgentTool::new("break", "Panic.", json!({"type": "object"}), |_: JsonObject, _: ToolContext| async move {
        std::panic::panic_any(PanicsWhenDropped(2));
    });
    let (harness, _) = harness(vec![FakeTurn::tool_call("break", json!({})), FakeTurn::text("handled the error")], vec![breaking]);
    let events = tokio::time::timeout(Duration::from_secs(5), harness.prompt(AgentMessage::user("go")).unwrap().collect()).await.unwrap();
    assert_well_formed("a run with one panicking tool", &events);
    assert_eq!(tool_results(&harness.messages()), [("Tool break crashed: unknown panic".to_owned(), true)]);
    assert_eq!(harness.messages().last().unwrap().text(), "handled the error");
}

#[tokio::test]
async fn a_listener_that_fails_on_the_end_of_a_run_leaves_the_run_as_it_ended() {
    let (harness, _) = harness(vec![FakeTurn::text("an answer"), FakeTurn::text("another")], vec![]);
    harness
        .subscribe_fn(|event| {
            if matches!(event, AgentEvent::AgentEnd { .. }) {
                panic!("the listener broke at the end");
            }
        })
        .forever();
    let heard = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&heard);
    harness.subscribe_fn(move |event| sink.lock().unwrap().push(event.clone())).forever();

    let events = harness.prompt(AgentMessage::user("go")).unwrap().collect().await;
    // The run ended once, for the reader and for the listener that works, and nothing was
    // added to a conversation that had ended well.
    assert_well_formed("a run whose listener fails on its end", &events);
    assert_eq!(kinds(&events).iter().filter(|kind| *kind == "agent_end").count(), 1, "{:?}", kinds(&events));
    assert_eq!(*heard.lock().unwrap(), events);
    let texts = |harness: &AgentHarness| harness.messages().iter().map(|message| message.text()).collect::<Vec<_>>();
    assert_eq!(texts(&harness), ["go", "an answer"]);
    assert!(!harness.is_running());

    harness.prompt(AgentMessage::user("again")).unwrap().collect().await;
    assert_eq!(texts(&harness), ["go", "an answer", "again", "another"], "the harness runs again afterwards");
}

#[tokio::test]
async fn a_message_the_loop_had_taken_from_the_queue_is_kept_when_the_run_fails_before_it_begins() {
    let turns = vec![FakeTurn::tool_call("echo", json!({"text": "x"})), FakeTurn::text("never asked for")];
    let (harness, provider) = harness(turns, vec![echo_tool()]);
    // Steering is queued while the tool runs. The loop takes it when the turn has ended.
    let queueing = harness.clone();
    harness
        .subscribe_fn(move |event| {
            if matches!(event, AgentEvent::ToolExecutionStart { .. }) {
                queueing.steer(AgentMessage::user("actually, do that"));
            }
        })
        .forever();
    // A listener fails on the start of the turn that the message was taken for.
    let turns_begun = std::sync::atomic::AtomicUsize::new(0);
    harness
        .subscribe_fn(move |event| {
            if matches!(event, AgentEvent::TurnStart) && turns_begun.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                panic!("the listener broke");
            }
        })
        .forever();

    let events = harness.prompt(AgentMessage::user("go")).unwrap().collect().await;
    assert_well_formed("a run that fails with a message in hand", &events);
    let messages = harness.messages();
    let texts: Vec<String> = messages.iter().map(|message| message.text()).collect();
    assert_eq!(texts[..4], ["go", "", "x", "actually, do that"], "the message is part of the conversation");
    assert_eq!(roles(&messages), ["user", "assistant", "toolResult", "user", "assistant"]);
    assert_eq!(harness.queued_messages().count(), 0);
    // It was announced, once, and the run lists it.
    let ended: Vec<&Arc<AgentMessage>> =
        events.iter().filter_map(|event| if let AgentEvent::MessageEnd { message } = event { Some(message) } else { None }).collect();
    assert!(ended.len() == messages.len() && ended.iter().zip(&messages).all(|(ended, known)| Arc::ptr_eq(ended, known)), "{:?}", kinds(&events));
    let Some(AgentEvent::AgentEnd { messages: added }) = events.last() else { panic!("{:?}", kinds(&events)) };
    assert_eq!(added.len(), messages.len());
    assert_eq!(provider.requests().len(), 1, "the run did not go on");
}

/// A host that fails when it is shown a finished turn.
struct BreaksAtTheEndOfATurn;

impl AgentHooks for BreaksAtTheEndOfATurn {
    fn finish_turn<'a>(&'a self, _turn: &'a AgentTurnContext, _signal: &'a CancellationToken) -> BoxFuture<'a, Option<TurnDecision>> {
        panic!("the host broke")
    }
}

#[tokio::test]
async fn a_host_that_fails_at_the_end_of_a_turn_leaves_no_message_unannounced() {
    // A run that was interrupted before it began ends with a message of the loop's own,
    // and the host is shown that turn.
    let (harness, provider) = harness(vec![FakeTurn::text("never asked for")], vec![]);
    harness.update_config(|config| config.hooks = Arc::new(BreaksAtTheEndOfATurn));
    let signal = CancellationToken::new();
    signal.cancel();
    let events = harness.prompt_under(AgentMessage::user("go"), &signal).unwrap().collect().await;
    assert_well_formed("a run whose host fails", &events);
    assert!(provider.requests().is_empty());
    let messages = harness.messages();
    assert_eq!(roles(&messages), ["user", "assistant", "assistant"]);
    let reasons: Vec<StopReason> = messages.iter().filter_map(|message| message.as_assistant()).map(|message| message.stop_reason).collect();
    assert_eq!(reasons, [StopReason::Aborted, StopReason::Error]);
    // Every message of the conversation was announced, the loop's own too.
    let ended: Vec<&Arc<AgentMessage>> =
        events.iter().filter_map(|event| if let AgentEvent::MessageEnd { message } = event { Some(message) } else { None }).collect();
    assert!(ended.len() == messages.len() && ended.iter().zip(&messages).all(|(ended, known)| Arc::ptr_eq(ended, known)), "{:?}", kinds(&events));
    let Some(AgentEvent::AgentEnd { messages: added }) = events.last() else { panic!("{:?}", kinds(&events)) };
    assert_eq!(added.len(), 3);
}

/// A provider that announces a retry before answering.
struct Retrying;

impl ModelProvider for Retrying {
    fn stream(&self, _request: StreamRequest, _signal: CancellationToken) -> EventStream {
        let message = AssistantMessage::from_text("after retry");
        Box::pin(futures_util::stream::iter(vec![
            AssistantMessageEvent::Retry { attempt: 2, max_attempts: 3, delay_ms: 250, message: "Retrying after HTTP 529".into() },
            AssistantMessageEvent::Done { reason: DoneReason::Stop, message },
        ]))
    }
}

#[tokio::test]
async fn provider_retries_are_visible_as_events() {
    let harness = AgentHarness::new(AgentHarnessConfig::new(Arc::new(Retrying), "m", "s"));
    let events = harness.prompt(AgentMessage::user("go")).unwrap().collect().await;
    common::assert_well_formed("a run", &events);
    let retry = events.iter().find_map(|event| match event {
        AgentEvent::ProviderRetry { attempt, max_attempts, message, .. } => Some((*attempt, *max_attempts, message.clone())),
        _ => None,
    });
    assert_eq!(retry, Some((2, 3, "Retrying after HTTP 529".to_owned())));
    assert_eq!(
        kinds(&events),
        [
            "agent_start",
            "turn_start",
            "message_start:user",
            "message_end:user",
            "provider_retry",
            "message_start:assistant",
            "message_end:assistant",
            "turn_end",
            "agent_end"
        ],
        "a response without a start event still gets a message_start"
    );
}

#[tokio::test]
async fn two_calls_in_one_response_with_the_same_id_keep_separate_results_on_recovery() {
    let mut turn = FakeTurn::tool_call("hang", json!({})).with_tool_call("echo", json!({"text": "only the second tool said this"}));
    for call in &mut turn.tool_calls {
        call.id = Some("from-provider".to_owned());
    }
    let hang = AgentTool::new("hang", "Wait indefinitely.", json!({"type": "object"}), |_: JsonObject, _: ToolContext| {
        std::future::pending::<Result<AgentToolResult, tau_agent::ToolError>>()
    });
    let (harness, _) = harness(vec![turn], vec![hang, echo_tool()]);
    harness
        .subscribe_fn(|event| {
            if matches!(event, AgentEvent::ToolExecutionEnd { tool_name, .. } if tool_name == "echo") {
                panic!("the faster tool completed");
            }
        })
        .forever();
    let events = tokio::time::timeout(Duration::from_secs(5), harness.prompt(AgentMessage::user("go")).unwrap().collect()).await.unwrap();
    assert_well_formed("two calls with one incoming ID", &events);
    let messages = harness.messages();
    let calls: Vec<_> = messages.iter().filter_map(|message| message.as_assistant()).flat_map(AssistantMessage::tool_calls).collect();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].id, "from-provider");
    assert_ne!(calls[0].id, calls[1].id);
    for result in [
        messages.iter().filter_map(|message| message.as_tool_result()).collect::<Vec<_>>(),
        events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::MessageEnd { message } => message.as_tool_result(),
                _ => None,
            })
            .collect(),
    ] {
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].tool_name, "hang");
        assert_eq!(result[0].tool_call_id, calls[0].id);
        assert_eq!(result[0].text(), INTERRUPTED_TOOL_RESULT);
        assert!(result[0].is_error);
        assert_eq!(result[1].tool_name, "echo");
        assert_eq!(result[1].tool_call_id, calls[1].id);
        assert_eq!(result[1].text(), "only the second tool said this");
        assert!(!result[1].is_error);
    }
}
