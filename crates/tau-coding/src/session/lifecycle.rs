//! Closing is owned by the session, not by whichever caller first asks it to close.

use std::collections::BTreeMap;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use futures_util::FutureExt;
use tokio::time::{Instant, sleep_until, timeout_at};

use super::{CodingSession, lock};
use crate::events::{NoticeLevel, SessionEvent};
use crate::extensions::NamedExtension;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CloseError {
    /// The request was accepted, but the callback must return before shutdown can finish.
    #[error("An extension must request close and return before the session can finish closing.")]
    Reentrant,
    #[error("An internal error interrupted session shutdown.")]
    Internal,
}

/// Shutdown completed. Incomplete extension cleanup is reported separately from failure to
/// close the session itself, and the same report goes to every owner waiting for close.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CloseReport {
    /// The shutdown handler was skipped because earlier work by the extension was still active.
    pub skipped_busy: Vec<String>,
    /// Shutdown handlers that did not finish within the shared grace.
    pub unfinished_shutdown: Vec<String>,
}

impl CloseReport {
    pub fn warning(&self) -> Option<String> {
        let mut warnings = Vec::new();
        if !self.skipped_busy.is_empty() {
            warnings.push(format!("Skipped shutdown for extensions still handling an earlier call: {}.", self.skipped_busy.join(", ")));
        }
        if !self.unfinished_shutdown.is_empty() {
            warnings.push(format!("Extension shutdown did not finish: {}.", self.unfinished_shutdown.join(", ")));
        }
        (!warnings.is_empty()).then(|| warnings.join(" "))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum CallbackKind {
    Operation,
    Ordinary,
    Settled,
    Shutdown,
}

#[derive(Default)]
pub(super) struct Callbacks {
    stopped: bool,
    active: BTreeMap<(CallbackKind, String), usize>,
}

struct Callback<'a> {
    session: &'a CodingSession,
    key: (CallbackKind, String),
}

impl Drop for Callback<'_> {
    fn drop(&mut self) {
        {
            let mut callbacks = lock(&self.session.shared.callbacks);
            if let Some(count) = callbacks.active.get_mut(&self.key) {
                *count -= 1;
                if *count == 0 {
                    callbacks.active.remove(&self.key);
                }
            }
        }
        self.session.shared.idle.notify_waiters();
    }
}

tokio::task_local! {
    static CALLBACK_SESSIONS: Vec<usize>;
}

impl CodingSession {
    fn begin_callback(&self, kind: CallbackKind, name: &str) -> Option<Callback<'_>> {
        let mut callbacks = lock(&self.shared.callbacks);
        if (kind == CallbackKind::Operation && self.is_closed()) || (callbacks.stopped && kind != CallbackKind::Shutdown) {
            return None;
        }
        let key = (kind, name.to_owned());
        *callbacks.active.entry(key.clone()).or_default() += 1;
        Some(Callback { session: self, key })
    }

    async fn in_callback<T>(&self, work: impl Future<Output = T>) -> T {
        let mut stack = CALLBACK_SESSIONS.try_with(Clone::clone).unwrap_or_default();
        stack.push(self.address());
        CALLBACK_SESSIONS.scope(stack, work).await
    }

    pub(super) fn inside_own_callback(&self) -> bool {
        CALLBACK_SESSIONS.try_with(|stack| stack.contains(&self.address())).unwrap_or(false)
    }

    /// Stop admitting work and start closing. Safe to repeat, including from a callback.
    /// An extension must return after requesting close; it cannot wait for shutdown in a
    /// callback the session is waiting for. This method must be called from a Tokio runtime.
    pub fn request_close(&self) {
        if self.is_closed() {
            return;
        }
        // Check the runtime before election: even a misused call from outside Tokio
        // must not leave the session marked as closed with nobody to finish it.
        let runtime = tokio::runtime::Handle::current();
        if self.shared.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.shared.close_requested.cancel();
        self.cancel();
        let session = self.clone();
        runtime.spawn(async move {
            let result = match AssertUnwindSafe(session.finish_closing()).catch_unwind().await {
                Ok(result) => result,
                Err(panic) => {
                    lock(&session.shared.callbacks).stopped = true;
                    tau_agent::discard_panic(panic);
                    Err(CloseError::Internal)
                }
            };
            let warning = match &result {
                Ok(report) => report.warning(),
                Err(error) => Some(error.to_string()),
            };
            if let Some(warning) = warning {
                session.notice(NoticeLevel::Warning, warning);
            }
            session.end_subscriptions();
            *lock(&session.shared.close_result) = Some(result);
            session.shared.idle.notify_waiters();
        });
    }

    /// Request close and wait for the same result as every other caller. Dropping this future
    /// does not stop shutdown. Extensions use [`request_close`](Self::request_close) instead.
    /// A callback using an owner handle by mistake requests close but gets `Reentrant` back.
    pub async fn close(&self) -> Result<CloseReport, CloseError> {
        self.request_close();
        if self.inside_own_callback() {
            return Err(CloseError::Reentrant);
        }
        loop {
            let changed = self.shared.idle.notified();
            if let Some(result) = lock(&self.shared.close_result).clone() {
                return result;
            }
            changed.await;
        }
    }

    async fn finish_closing(&self) -> Result<CloseReport, CloseError> {
        loop {
            let changed = self.shared.idle.notified();
            let idle = {
                let run = lock(&self.shared.run);
                !run.active && run.terminal.is_empty()
            };
            if idle {
                break;
            }
            changed.await;
        }
        self.after_settled_told(None, None).await;
        self.write_what_is_owed().await;

        // Seal admissions before waiting. Already-running handlers may finish late, but
        // their dispatch cannot start another handler after this point. The settled handlers
        // got their own deadline from after_settled_told; don't give them a second one here.
        lock(&self.shared.callbacks).stopped = true;
        let grace = lock(&self.shared.graces).settled;
        let deadline = Instant::now() + grace;
        loop {
            let changed = self.shared.idle.notified();
            if !lock(&self.shared.callbacks).active.keys().any(|(kind, _)| matches!(kind, CallbackKind::Ordinary | CallbackKind::Operation)) {
                break;
            }
            tokio::select! {
                () = changed => {},
                () = sleep_until(deadline) => break,
            }
        }
        // No callback can move from not counted to counted after the seal. If a worker
        // was descheduled after admission, its guard is still in this snapshot. Never
        // deliver shutdown to that same extension ahead of the admitted callback.
        let mut skipped_busy: Vec<_> = lock(&self.shared.callbacks).active.keys().map(|(_, name)| name.clone()).collect();
        skipped_busy.sort_unstable();
        skipped_busy.dedup();
        let unfinished_shutdown = self.tell_shutdown(&skipped_busy).await;
        Ok(CloseReport { skipped_busy, unfinished_shutdown })
    }

    /// Keep installation order without letting one extension use the entire grace.
    /// Unused time rolls forward. A handler past its slice remains counted if it was admitted.
    pub(super) async fn tell_auto_title(&self, event: SessionEvent) {
        let end = Instant::now() + lock(&self.shared.graces).settled;
        let event = Arc::new(event);
        let mut late = Vec::new();
        let extensions = &self.shared.extensions;
        for (index, extension) in extensions.iter().enumerate() {
            let now = Instant::now();
            let remaining = u32::try_from(extensions.len() - index).unwrap_or(u32::MAX);
            let deadline = now + end.saturating_duration_since(now) / remaining;
            let task = self.spawn_notification(extension, Arc::clone(&event), CallbackKind::Ordinary, deadline);
            if !finish_notification(task, deadline, false).await {
                late.push(extension.name.as_str());
            }
        }
        if !late.is_empty() {
            self.notice(NoticeLevel::Warning, format!("Extensions did not finish handling the automatic title: {}.", late.join(", ")));
        }
    }

    /// Run independent shutdown duties concurrently under one deadline.
    async fn tell_shutdown(&self, skip: &[String]) -> Vec<String> {
        let deadline = Instant::now() + lock(&self.shared.graces).settled;
        let event = Arc::new(SessionEvent::SessionShutdown);
        let tasks: Vec<_> = self
            .shared
            .extensions
            .iter()
            .filter(|extension| !skip.contains(&extension.name))
            .map(|extension| (&extension.name, self.spawn_notification(extension, Arc::clone(&event), CallbackKind::Shutdown, deadline)))
            .collect();
        let mut late = Vec::new();
        for (name, task) in tasks {
            if !finish_notification(task, deadline, true).await {
                late.push(name.clone());
            }
        }
        late
    }

    fn spawn_notification(&self, extension: &NamedExtension, event: Arc<SessionEvent>, kind: CallbackKind, deadline: Instant) -> tokio::task::JoinHandle<bool> {
        let session = self.clone();
        let extension = extension.clone();
        tokio::spawn(async move {
            if Instant::now() >= deadline {
                return false;
            }
            session.tell_extension(&extension, &event, kind).await;
            Instant::now() <= deadline
        })
    }

    fn end_subscriptions(&self) {
        if let Some(subscribers) = lock(&self.shared.subscribers).take() {
            for subscriber in subscribers {
                let _ = subscriber.send(SessionEvent::SessionShutdown);
            }
        }
    }

    /// Invoke a third-party callback without holding a session lock, including while it
    /// constructs its future. Closing may bypass a callback that takes too long.
    pub(super) async fn call_extension<'a, T>(
        &self,
        name: &str,
        during: &str,
        kind: CallbackKind,
        hook: impl FnOnce() -> tau_ai::BoxFuture<'a, T>,
    ) -> Option<T> {
        self.in_callback(async {
            let _calling = self.begin_callback(kind, name)?;
            let outcome = match std::panic::catch_unwind(AssertUnwindSafe(hook)) {
                Ok(future) => AssertUnwindSafe(future).catch_unwind().await,
                Err(panic) => Err(panic),
            };
            match outcome {
                Ok(value) => {
                    let still_open = match kind {
                        CallbackKind::Operation => !self.is_closed(),
                        _ => true,
                    };
                    still_open.then_some(value)
                }
                Err(panic) => {
                    tau_agent::discard_panic(panic);
                    self.extension_panicked(name, during);
                    None
                }
            }
        })
        .await
    }

    pub(super) async fn guarded<'a, T>(&self, name: &str, during: &str, hook: impl FnOnce() -> tau_ai::BoxFuture<'a, T>) -> Option<T> {
        self.call_extension(name, during, CallbackKind::Operation, hook).await
    }
}

async fn finish_notification(mut task: tokio::task::JoinHandle<bool>, deadline: Instant, abort: bool) -> bool {
    match timeout_at(deadline, &mut task).await {
        Ok(Ok(finished)) => finished,
        Ok(Err(error)) => {
            if let Ok(panic) = error.try_into_panic() {
                tau_agent::discard_panic(panic);
            }
            false
        }
        Err(_) => {
            if abort {
                task.abort();
            }
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extensions::{Extension, ExtensionContext};
    use crate::testing::ScriptedSession;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;
    use tau_ai::BoxFuture;

    struct ChecksShutdown(Arc<AtomicBool>);

    impl Extension for ChecksShutdown {
        fn name(&self) -> &str {
            "checks-shutdown"
        }

        fn on_event<'a>(&'a self, event: &'a SessionEvent, _: &'a ExtensionContext) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                if matches!(event, SessionEvent::SessionShutdown) {
                    self.0.store(true, Ordering::SeqCst);
                }
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_does_not_overtake_a_callback_paused_between_admission_and_invocation() {
        let heard = Arc::new(AtomicBool::new(false));
        let opened = ScriptedSession::open(Vec::new(), vec![Arc::new(ChecksShutdown(heard.clone()))]).await.unwrap();
        let session = &opened.session;
        // Just a guard, as if the worker was descheduled before it invoked the hook.
        // This never holds the callbacks mutex across close.
        let admitted = session.begin_callback(CallbackKind::Ordinary, "checks-shutdown").unwrap();
        let report = tokio::time::timeout(Duration::from_secs(5), session.close()).await.unwrap().unwrap();
        assert_eq!(report.skipped_busy, ["checks-shutdown"]);
        assert!(session.begin_callback(CallbackKind::Settled, "checks-shutdown").is_none());
        drop(admitted);
        assert!(!heard.load(Ordering::SeqCst));
        assert_eq!(session.close().await.unwrap(), report, "no late shutdown for that extension");
    }
}
