//! Use cooperative gates, no blocking test threads or live provider calls.

use futures_util::poll;
use tokio::sync::Notify;
use tokio::time::{Instant, sleep, timeout, timeout_at};

use super::*;

const LIMIT: Duration = Duration::from_secs(5);

async fn drain(events: &mut SessionEvents) -> Vec<SessionEvent> {
    timeout(LIMIT, async {
        let mut seen = Vec::new();
        while let Some(event) = events.recv().await {
            seen.push(event);
        }
        seen
    })
    .await
    .expect("the owner subscription reached EOF")
}

#[derive(Default)]
struct CloseFromFilter {
    entered: Notify,
    resume: Notify,
    owner: Mutex<Option<CodingSession>>,
    outcome: Mutex<Option<Result<CloseReport, CloseError>>>,
}

impl Extension for CloseFromFilter {
    fn name(&self) -> &str {
        "close-from-filter"
    }

    fn transform_context<'a>(&'a self, messages: Vec<Message>, _: &'a ExtensionContext) -> BoxFuture<'a, Vec<Message>> {
        Box::pin(async move {
            // Deliberately use an owner handle rather than the callback's restricted handle.
            // Take it to avoid retaining a session/extension reference cycle.
            let owner = lock(&self.owner).take().unwrap();
            self.entered.notify_one();
            self.resume.notified().await;
            let result = owner.close().await;
            *lock(&self.outcome) = Some(result);
            messages
        })
    }
}

#[tokio::test]
async fn dropping_the_first_close_waiter_does_not_cancel_shutdown_or_deadlock_a_run_hook() {
    let fixture = fixture([FakeTurn::text("not requested")]);
    let filter = Arc::new(CloseFromFilter::default());
    let records = Records::default();
    let heard = Arc::clone(&records.heard);
    let mut options = fixture.options();
    options.extensions = vec![filter.clone(), Arc::new(records)];
    options.storage = Some(Arc::new(InMemorySessionStorage::default()));
    let session = CodingSession::open(options).await.unwrap();
    *lock(&filter.owner) = Some(session.clone());
    let mut stream = session.subscribe();
    session.prompt("go", PromptOptions::default()).await.unwrap();
    timeout(LIMIT, filter.entered.notified()).await.unwrap();
    {
        let mut first = Box::pin(session.close());
        assert!(poll!(&mut first).is_pending());
        assert!(session.is_closed());
        // No waiter owns the lifetime of the close task.
    }
    let mut other = Box::pin(session.close());
    assert!(poll!(&mut other).is_pending());
    filter.resume.notify_one();
    assert_eq!(timeout(LIMIT, other).await.unwrap(), Ok(CloseReport::default()));
    assert_eq!(*lock(&filter.outcome), Some(Err(CloseError::Reentrant)));
    assert!(fixture.provider.requests().is_empty());
    let said = drain(&mut stream).await;
    let heard = heard_by(&heard);
    for events in [kinds(&said), heard] {
        assert_eq!(&events[events.len() - 2..], &["agent_settled", "session_shutdown"]);
        assert_eq!(places(&events, "session_shutdown").len(), 1);
    }
}

#[derive(Default)]
struct ClosesThenReads {
    outcomes: Mutex<Option<(bool, bool)>>,
}

impl Extension for ClosesThenReads {
    fn name(&self) -> &str {
        "closes-then-reads"
    }

    fn on_event<'a>(&'a self, event: &'a SessionEvent, context: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if matches!(event, SessionEvent::Agent(AgentEvent::AgentStart)) {
                let mut events = context.session.subscribe().unwrap();
                context.session.request_close();
                let new_is_closed = matches!(context.session.subscribe(), Err(SessionError::Closed));
                let old_is_closed = matches!(events.until_settled().await, Err(SessionError::Closed));
                *lock(&self.outcomes) = Some((new_is_closed, old_is_closed));
            }
        })
    }
}

#[tokio::test]
async fn requesting_close_from_an_active_callback_wakes_its_run_waiters_before_shutdown() {
    let fixture = fixture([]);
    let extension = Arc::new(ClosesThenReads::default());
    let mut options = fixture.options();
    options.extensions = vec![extension.clone()];
    options.storage = Some(Arc::new(InMemorySessionStorage::default()));
    let session = CodingSession::open(options).await.unwrap();
    let mut events = session.subscribe();
    session.prompt("go", PromptOptions::default()).await.unwrap();
    let seen = drain(&mut events).await;
    assert_eq!(*lock(&extension.outcomes), Some((true, true)));
    let names = kinds(&seen);
    assert_eq!(names[names.len() - 2..], ["agent_settled", "session_shutdown"]);
    assert_eq!(session.close().await, Ok(CloseReport::default()));
}

#[tokio::test]
async fn a_custom_message_waiting_to_write_is_refused_when_close_wins_admission() {
    let fixture = fixture([]);
    let session = fixture.open().await;
    let before = session.entries().len();
    let mut events = session.subscribe();
    let write = session.shared.write_lock.lock().await;
    let mut adding = Box::pin(session.send_custom_message("note", "not admitted", true, json!({}), false));
    assert!(poll!(&mut adding).is_pending());
    session.request_close();
    drop(write);
    assert!(matches!(timeout(LIMIT, adding).await.unwrap(), Err(SessionError::Closed)));
    assert_eq!(session.entries().len(), before);
    assert!(session.messages().is_empty());
    assert!(session.session_file().is_none());
    assert_eq!(kinds(&drain(&mut events).await), ["session_shutdown"]);
}

#[derive(Default)]
struct WaitsOnFirstWrite {
    inner: InMemorySessionStorage,
    entered: Notify,
    resume: Notify,
    writes: AtomicUsize,
}

impl SessionStorage for WaitsOnFirstWrite {
    fn append<'a>(&'a self, entries: &'a [SessionEntry]) -> BoxFuture<'a, Result<(), tau_agent::session::SessionError>> {
        Box::pin(async move {
            if self.writes.fetch_add(1, Ordering::SeqCst) == 0 {
                self.entered.notify_one();
                self.resume.notified().await;
            }
            self.inner.append(entries).await
        })
    }

    fn read(&self) -> BoxFuture<'_, Result<tau_agent::session::SessionRead, tau_agent::session::SessionError>> {
        self.inner.read()
    }
}

#[tokio::test]
async fn closing_flushes_and_publishes_an_admitted_message_before_the_stream_ends() {
    let fixture = fixture([]);
    let storage = Arc::new(WaitsOnFirstWrite::default());
    let mut options = fixture.options();
    options.storage = Some(storage.clone());
    let session = CodingSession::open(options).await.unwrap();
    let mut events = session.subscribe();
    let mut adding = Box::pin(session.send_custom_message("note", "admitted", true, json!({}), false));
    assert!(poll!(&mut adding).is_pending());
    timeout(LIMIT, storage.entered.notified()).await.unwrap();
    let mut closing = Box::pin(session.close());
    assert!(poll!(&mut closing).is_pending());
    storage.resume.notify_one();
    timeout(LIMIT, adding).await.unwrap().unwrap();
    timeout(LIMIT, closing).await.unwrap().unwrap();
    let seen = drain(&mut events).await;
    assert_eq!(kinds(&seen), ["message_end", "session_shutdown"]);
    assert!(matches!(&seen[0], SessionEvent::Agent(AgentEvent::MessageEnd { message }) if message.text() == "admitted"));
    assert_eq!(storage.inner.entries().len(), 3);
}

#[tokio::test]
async fn dropping_a_write_future_does_not_drop_the_batch_that_close_still_owes() {
    let fixture = fixture([]);
    let storage = Arc::new(WaitsOnFirstWrite::default());
    let mut options = fixture.options();
    options.storage = Some(storage.clone());
    let session = CodingSession::open(options).await.unwrap();
    {
        let mut rename = Box::pin(session.set_session_name("save after interruption"));
        assert!(poll!(&mut rename).is_pending());
        timeout(LIMIT, storage.entered.notified()).await.unwrap();
        // The caller stopped awaiting the storage write, before storage acknowledged it.
    }
    assert_eq!(session.session_name().as_deref(), Some("save after interruption"));
    assert_eq!(storage.inner.entries().len(), 0);
    assert_eq!(session.unsaved_entries(), 3);
    timeout(LIMIT, session.close()).await.unwrap().unwrap();
    assert_eq!(storage.inner.entries().len(), 3);
    assert_eq!(session.unsaved_entries(), 0);
}

#[derive(Default)]
struct NestedTelling {
    outer_returned: Notify,
    let_second_return: Notify,
}

struct TellingStep(&'static str, Arc<NestedTelling>);

impl Extension for TellingStep {
    fn name(&self) -> &str {
        self.0
    }

    fn on_event<'a>(&'a self, event: &'a SessionEvent, context: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if !matches!(event, SessionEvent::AgentSettled) {
                return;
            }
            match self.0 {
                "outer" => {
                    context.session.inner.finish_telling().await;
                    self.1.outer_returned.notify_one();
                }
                "second" => {
                    sleep(Duration::from_secs(6)).await;
                    context.session.inner.finish_telling().await;
                    self.1.let_second_return.notified().await;
                }
                "third" => sleep(Duration::from_secs(6)).await,
                _ => unreachable!(),
            }
        })
    }
}

#[tokio::test(start_paused = true)]
async fn a_nested_settled_handler_returning_restores_the_earlier_deadline() {
    let fixture = fixture([FakeTurn::text("done")]);
    let state = Arc::new(NestedTelling::default());
    let mut options = fixture.options();
    options.storage = Some(Arc::new(InMemorySessionStorage::default()));
    options.extensions = ["outer", "second", "third"].map(|name| Arc::new(TellingStep(name, state.clone())) as Arc<dyn Extension>).into();
    let session = CodingSession::open(options).await.unwrap();
    session.set_graces(Graces { settled: Duration::from_secs(10), ..Graces::default() });
    let start = Instant::now();
    // The second handler began at t=0, hands off at t=6 and gets control back at t=12.
    // Its deadline has already expired. t=16 would be the third handler's deadline.
    session.prompt("go", PromptOptions::default()).await.unwrap();
    timeout_at(start + Duration::from_secs(14), state.outer_returned.notified()).await.expect("the parent's deadline was restored");
    state.let_second_return.notify_one();
}

struct SlowShutdown(&'static str, Arc<AtomicUsize>);

impl Extension for SlowShutdown {
    fn name(&self) -> &str {
        self.0
    }

    fn on_event<'a>(&'a self, event: &'a SessionEvent, _: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if matches!(event, SessionEvent::SessionShutdown) {
                self.1.fetch_add(1, Ordering::SeqCst);
                std::future::pending::<()>().await;
            }
        })
    }
}

#[tokio::test(start_paused = true)]
async fn shutdown_handlers_share_one_grace_and_a_slow_one_does_not_hold_the_stream() {
    let fixture = fixture([]);
    let seen = Arc::new(AtomicUsize::new(0));
    let records = Records::default();
    let heard = Arc::clone(&records.heard);
    let mut options = fixture.options();
    options.storage = Some(Arc::new(InMemorySessionStorage::default()));
    options.extensions = vec![Arc::new(SlowShutdown("slow-a", seen.clone())), Arc::new(SlowShutdown("slow-b", seen.clone())), Arc::new(records)];
    let session = CodingSession::open(options).await.unwrap();
    session.set_graces(Graces { settled: Duration::from_secs(3), ..Graces::default() });
    let mut events = session.subscribe();
    let (first, second) = timeout(Duration::from_secs(4), async { tokio::join!(session.close(), session.close()) }).await.unwrap();
    assert_eq!(first, second);
    let report = first.unwrap();
    assert!(report.skipped_busy.is_empty());
    assert_eq!(report.unfinished_shutdown, ["slow-a", "slow-b"]);
    assert_eq!(seen.load(Ordering::SeqCst), 2);
    assert_eq!(heard_by(&heard), ["session_start", "session_shutdown"]);
    assert_eq!(kinds(&drain(&mut events).await), ["notice", "session_shutdown"]);
}

/// A first settled handler asks another run to start, then asks to close while it is active.
#[derive(Default)]
struct ClosesWhileNextRunIsActive {
    asked: AtomicBool,
    starting_second: Notify,
    requested: Notify,
}

impl Extension for ClosesWhileNextRunIsActive {
    fn name(&self) -> &str {
        "closes-while-next-run-is-active"
    }

    fn on_event<'a>(&'a self, event: &'a SessionEvent, context: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            match event {
                SessionEvent::AgentSettled if !self.asked.swap(true, Ordering::SeqCst) => {
                    assert_eq!(context.session.send_user_message("again", StreamingBehavior::FollowUp).await.unwrap(), PromptOutcome::Started);
                    self.starting_second.notified().await;
                    assert!(context.session.inner.is_running());
                    assert!(!context.session.is_closed());
                    context.session.request_close();
                    self.requested.notify_one();
                }
                SessionEvent::Agent(AgentEvent::AgentStart) if self.asked.load(Ordering::SeqCst) => self.starting_second.notify_one(),
                _ => {}
            }
        })
    }
}

#[tokio::test]
async fn a_settled_handler_can_request_close_while_a_new_run_is_active() {
    let fixture = fixture([FakeTurn::text("done"), FakeTurn::hang()]);
    let extension = Arc::new(ClosesWhileNextRunIsActive::default());
    let records = Records::default();
    let heard = Arc::clone(&records.heard);
    let mut options = fixture.options();
    options.storage = Some(Arc::new(InMemorySessionStorage::default()));
    options.extensions = vec![extension.clone(), Arc::new(records)];
    let session = CodingSession::open(options).await.unwrap();
    let mut events = session.subscribe();
    session.prompt("go", PromptOptions::default()).await.unwrap();
    timeout(LIMIT, extension.requested.notified()).await.unwrap();
    let seen = drain(&mut events).await;
    for events in [kinds(&seen), heard_by(&heard)] {
        let settled = places(&events, "agent_settled");
        let starts = places(&events, "agent_start");
        assert_eq!((settled.len(), starts.len()), (2, 2));
        assert!(settled[0] < starts[1] && settled[1] < events.len() - 1);
        assert_eq!(events.last(), Some(&"session_shutdown"));
    }
}
