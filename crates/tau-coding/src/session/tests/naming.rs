//! The model can finish before, during, or after the post-run compaction.

use tau_ai::{AssistantMessage, AssistantMessageEvent, DoneReason, EventStream, StreamRequest};
use tokio::sync::Notify;
use tokio::time::timeout;

use super::*;

const LIMIT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Gates {
    name: Notify,
    replied: Notify,
    dropped: Notify,
    summarizing: Notify,
    summary: Notify,
}

struct NamingStream(Arc<Gates>);

impl Drop for NamingStream {
    fn drop(&mut self) {
        self.0.dropped.notify_one();
    }
}

struct NamingAndSummary {
    fake: FakeProvider,
    gates: Arc<Gates>,
    break_compaction: bool,
}

impl ModelProvider for NamingAndSummary {
    fn stream(&self, request: StreamRequest, signal: CancellationToken) -> EventStream {
        let gates = Arc::clone(&self.gates);
        match request.system.as_str() {
            run::SESSION_NAME_SYSTEM_PROMPT => {
                let guard = NamingStream(Arc::clone(&gates));
                Box::pin(futures_util::stream::once(async move {
                    let _guard = guard;
                    gates.name.notified().await;
                    gates.replied.notify_one();
                    done("A title from the model")
                }))
            }
            SUMMARIZATION_SYSTEM_PROMPT => {
                let breaks = self.break_compaction;
                Box::pin(futures_util::stream::once(async move {
                    gates.summarizing.notify_one();
                    gates.summary.notified().await;
                    assert!(!breaks, "the summarizer broke while being polled");
                    done("A short summary")
                }))
            }
            _ => self.fake.stream(request, signal),
        }
    }
}

fn done(text: &str) -> AssistantMessageEvent {
    AssistantMessageEvent::Done { reason: DoneReason::Stop, message: AssistantMessage::from_text(text) }
}

struct CompactAfterAnswer;

impl Extension for CompactAfterAnswer {
    fn name(&self) -> &str {
        "compact-after-answer"
    }

    fn on_event<'a>(&'a self, event: &'a SessionEvent, context: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if matches!(event, SessionEvent::AgentEnd { .. }) {
                context.session.inner.set_auto_compaction_enabled(true);
            }
        })
    }
}

async fn open(fixture: &Fixture, breaks: bool, grace: Duration) -> (CodingSession, Arc<Gates>, Arc<InMemorySessionStorage>) {
    let (gates, storage) = (Arc::new(Gates::default()), Arc::new(InMemorySessionStorage::default()));
    let mut options = fixture.options();
    options.config.session_naming = Some(true);
    options.config.auto_compact = Some(false);
    options.config.auto_compact_threshold = Some(512);
    options.storage = Some(storage.clone());
    options.extensions = vec![Arc::new(CompactAfterAnswer)];
    options.provider_override = Some(Arc::new(NamingAndSummary { fake: fixture.provider.clone(), gates: gates.clone(), break_compaction: breaks }));
    let session = CodingSession::open(options).await.unwrap();
    session.set_graces(Graces { naming: grace, ..Graces::default() });
    (session, gates, storage)
}

fn saved_names(storage: &InMemorySessionStorage) -> Vec<String> {
    storage
        .entries()
        .into_iter()
        .filter_map(|entry| match entry.kind {
            EntryKind::SessionInfo { name, .. } => name,
            _ => None,
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn naming_times_out_while_post_run_compaction_is_still_waiting() {
    let fixture = fixture([FakeTurn::text("x".repeat(4096))]);
    let (session, gates, storage) = open(&fixture, false, Duration::from_millis(100)).await;
    let mut events = session.subscribe();
    session.prompt("Keep the first words", PromptOptions::default()).await.unwrap();
    timeout(LIMIT, gates.summarizing.notified()).await.unwrap();
    // Keep compaction pending. The model's request must be dropped independently of it.
    timeout(Duration::from_secs(1), gates.dropped.notified()).await.expect("the naming deadline did not wait for compaction");
    assert!(session.is_running());
    assert!(saved_names(&storage).is_empty());
    gates.name.notify_one();
    gates.summary.notify_one();
    let seen = timeout(LIMIT, events.until_settled()).await.unwrap();
    assert_eq!(saved_names(&storage), ["Keep the first words"]);
    assert_eq!(session.session_name().as_deref(), Some("Keep the first words"));
    let kinds = kinds(&seen);
    assert_eq!(&kinds[kinds.len() - 3..], &["compaction_end", "session_info_changed", "agent_settled"]);
}

#[tokio::test]
async fn a_compaction_panic_cannot_leave_an_early_model_name_half_saved() {
    let fixture = fixture([FakeTurn::text("x".repeat(4096))]);
    let (session, gates, storage) = open(&fixture, true, LIMIT).await;
    let mut events = session.subscribe();
    session.prompt("go", PromptOptions::default()).await.unwrap();
    timeout(LIMIT, gates.summarizing.notified()).await.unwrap();
    gates.name.notify_one();
    timeout(LIMIT, gates.replied.notified()).await.unwrap();
    // The candidate is ready while compaction is still running, and has changed nothing.
    assert_eq!(session.session_name(), None);
    assert!(saved_names(&storage).is_empty());
    gates.summary.notify_one();
    let seen = timeout(LIMIT, events.until_settled()).await.unwrap();
    assert!(seen.iter().any(|event| matches!(event, SessionEvent::CompactionEnd { aborted: true, .. })));
    assert!(!kinds(&seen).contains(&"session_info_changed"));
    assert_eq!(session.session_name(), None);
    assert_eq!(storage.entries().len(), 4, "the prompt and answer were written");
    assert_eq!(session.unsaved_entries(), 0);
}

#[tokio::test]
async fn a_manual_name_wins_over_a_candidate_already_given_by_the_model() {
    let fixture = fixture([FakeTurn::text("x".repeat(4096))]);
    let (session, gates, storage) = open(&fixture, false, LIMIT).await;
    let mut events = session.subscribe();
    session.prompt("go", PromptOptions::default()).await.unwrap();
    timeout(LIMIT, gates.summarizing.notified()).await.unwrap();
    gates.name.notify_one();
    timeout(LIMIT, gates.replied.notified()).await.unwrap();
    session.set_session_name("My title").await.unwrap();
    gates.summary.notify_one();
    let seen = timeout(LIMIT, events.until_settled()).await.unwrap();
    assert_eq!(places(&kinds(&seen), "session_info_changed").len(), 1);
    assert_eq!(saved_names(&storage), ["My title"]);
    assert_eq!(session.session_name().as_deref(), Some("My title"));
}

#[tokio::test(start_paused = true)]
async fn a_slow_automatic_title_callback_cannot_hold_settlement_or_shutdown() {
    let fixture = fixture([FakeTurn::text("The title"), FakeTurn::text("An answer")]);
    let pauses = PausesOnRename::default();
    let resume = Arc::clone(&pauses.go);
    let records = Records::default();
    let heard = Arc::clone(&records.heard);
    let mut options = fixture.options();
    options.storage = Some(Arc::new(InMemorySessionStorage::default()));
    options.config.session_naming = Some(true);
    options.extensions = vec![Arc::new(pauses), Arc::new(records)];
    let session = CodingSession::open(options).await.unwrap();
    let grace = Duration::from_millis(100);
    session.set_graces(Graces { settled: grace, ..Graces::default() });
    let events = timeout(LIMIT, ask(&session, "start")).await.unwrap();
    assert_eq!(session.session_name().as_deref(), Some("The title"));
    assert!(events.iter().any(|event| matches!(event, SessionEvent::Notice { message, .. } if message.contains("pauses-on-rename"))));
    let report = timeout(LIMIT, session.close()).await.unwrap().unwrap();
    assert_eq!(report.skipped_busy, ["pauses-on-rename"]);
    resume.notify_one();
    let heard = heard_by(&heard);
    assert_eq!(&heard[heard.len() - 3..], &["session_info_changed", "agent_settled", "session_shutdown"]);
}

struct OrderedTitle(&'static str, Arc<Mutex<Vec<&'static str>>>);

impl Extension for OrderedTitle {
    fn name(&self) -> &str {
        self.0
    }

    fn on_event<'a>(&'a self, event: &'a SessionEvent, _: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if matches!(event, SessionEvent::SessionInfoChanged { .. }) {
                if self.0 == "first" {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                lock(&self.1).push(self.0);
            }
        })
    }
}

#[tokio::test(start_paused = true)]
async fn automatic_title_handlers_that_finish_run_in_installation_order() {
    let fixture = fixture([FakeTurn::text("A title"), FakeTurn::text("Done")]);
    let order = Arc::new(Mutex::new(Vec::new()));
    let mut options = fixture.options();
    options.storage = Some(Arc::new(InMemorySessionStorage::default()));
    options.config.session_naming = Some(true);
    options.extensions = vec![Arc::new(OrderedTitle("first", order.clone())), Arc::new(OrderedTitle("second", order.clone()))];
    let session = CodingSession::open(options).await.unwrap();
    let events = timeout(LIMIT, ask(&session, "start")).await.unwrap();
    assert_eq!(session.session_name().as_deref(), Some("A title"));
    assert_eq!(*lock(&order), ["first", "second"]);
    assert_eq!(kinds(&events).last(), Some(&"agent_settled"));
    assert!(session.close().await.unwrap().warning().is_none());
}
