//! Deliver `agent_settled` in extension order. Reentrant work can deliver the rest first.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tau_ai::CancellationToken;
use tokio::time::Instant;

use super::{CallbackKind, CodingSession, lock};

#[cfg(test)]
use super::Graces;
use crate::events::{NoticeLevel, SessionEvent};

pub(super) struct Telling {
    session: usize,
    created: Instant,
    progress: Mutex<Progress>,
}

struct Progress {
    next: usize,
    retired: bool,
    /// A handler can await another handler inside the same telling. The newest one owns
    /// the deadline until it returns; older deadlines are not reset by that hand-off.
    running: BTreeMap<usize, Instant>,
}

impl Telling {
    fn at(session: usize, next: usize) -> Arc<Self> {
        Arc::new(Self { session, created: Instant::now(), progress: Mutex::new(Progress { next, retired: false, running: BTreeMap::new() }) })
    }

    fn deadline(&self, progress: &Progress, grace: Duration) -> Instant {
        progress.running.last_key_value().map_or(self.created, |(_, since)| *since) + grace
    }
}

tokio::task_local! {
    static TELLING: Arc<Telling>;
}

pub(super) struct Settling {
    pub(super) session: CodingSession,
    pub(super) telling: Arc<Telling>,
}

impl Drop for Settling {
    fn drop(&mut self) {
        lock(&self.session.shared.tellings).retain(|telling| !Arc::ptr_eq(telling, &self.telling));
        self.session.shared.idle.notify_waiters();
    }
}

struct Step<'a> {
    session: &'a CodingSession,
    telling: &'a Telling,
    place: usize,
}

impl Drop for Step<'_> {
    fn drop(&mut self) {
        lock(&self.telling.progress).running.remove(&self.place);
        self.session.shared.idle.notify_waiters();
    }
}

impl CodingSession {
    pub(super) fn telling_here(&self) -> Option<Arc<Telling>> {
        TELLING.try_with(Arc::clone).ok().filter(|telling| telling.session == self.address())
    }

    /// The caller holds the run lock: nobody can see an idle session until this is registered.
    pub(super) fn begin_telling(&self) -> Settling {
        let telling = Telling::at(self.address(), 0);
        lock(&self.shared.tellings).push(Arc::clone(&telling));
        Settling { session: self.clone(), telling }
    }

    pub(super) async fn tell_settled(&self, telling: &Arc<Telling>) {
        TELLING.scope(Arc::clone(telling), async { while self.tell_next(telling).await {} }).await;
    }

    async fn tell_next(&self, telling: &Telling) -> bool {
        let step = {
            let mut progress = lock(&telling.progress);
            if progress.retired || progress.next >= self.shared.extensions.len() {
                return false;
            }
            let place = progress.next;
            progress.next += 1;
            progress.running.insert(place, Instant::now());
            Step { session: self, telling, place }
        };
        self.shared.idle.notify_waiters();
        self.tell_extension(&self.shared.extensions[step.place], &SessionEvent::AgentSettled, CallbackKind::Settled).await;
        true
    }

    /// If an extension starts some work from its settled handler, tell the extensions after
    /// it first. The task has the same telling context, allowing another nested hand-off.
    /// Neither waiting nor timing out cancels a callback that has already started.
    pub(super) async fn finish_telling(&self) {
        let Some(telling) = self.telling_here() else { return };
        let grace = lock(&self.shared.graces).settled;
        loop {
            {
                let progress = lock(&telling.progress);
                if progress.retired || progress.next >= self.shared.extensions.len() {
                    return;
                }
            }
            let session = self.clone();
            let inner = Arc::clone(&telling);
            let mut task = tokio::spawn(TELLING.scope(Arc::clone(&telling), async move { session.tell_next(&inner).await }));
            loop {
                let changed = self.shared.idle.notified();
                let deadline = {
                    let progress = lock(&telling.progress);
                    if progress.retired {
                        return;
                    }
                    telling.deadline(&progress, grace)
                };
                tokio::select! {
                    biased;
                    result = &mut task => {
                        if !result.unwrap_or(false) {
                            return;
                        }
                        break;
                    }
                    () = sleep_until(deadline) => {
                        // Recheck under the progress lock. A child may just have begun or
                        // returned, changing whose grace applies.
                        self.give_up_on(&telling, Some(grace));
                    }
                    () = changed => {}
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) fn set_graces(&self, graces: Graces) {
        *lock(&self.shared.graces) = graces;
    }

    #[cfg(test)]
    pub(super) async fn settled_told(&self) {
        loop {
            let changed = self.shared.idle.notified();
            if lock(&self.shared.tellings).is_empty() {
                return;
            }
            changed.await;
        }
    }

    /// Wait for earlier tellings before a new run, a manual compaction or closing. The
    /// caller cannot wait on its own telling. On interruption, pass the active handler
    /// over once, then give the remaining handlers their usual grace.
    pub(super) async fn after_settled_told(&self, mut interrupt: Option<&CancellationToken>, own: Option<Arc<Telling>>) {
        let grace = lock(&self.shared.graces).settled;
        loop {
            let changed = self.shared.idle.notified();
            let others: Vec<_> =
                lock(&self.shared.tellings).iter().filter(|telling| !own.as_ref().is_some_and(|own| Arc::ptr_eq(own, telling))).cloned().collect();
            let Some(deadline) = others.iter().map(|telling| telling.deadline(&lock(&telling.progress), grace)).min() else { return };
            let interrupted = tokio::select! {
                () = changed => continue,
                () = sleep_until(deadline) => false,
                () = cancelled(interrupt) => true,
            };
            if interrupted {
                interrupt = None;
            }
            for telling in &others {
                self.give_up_on(telling, (!interrupted).then_some(grace));
            }
        }
    }

    /// Move only the untouched suffix to a new task. The retired telling cannot claim it
    /// even if one of its callbacks comes back while the new telling is under way.
    fn give_up_on(&self, telling: &Arc<Telling>, grace: Option<Duration>) {
        let (rest, busy) = {
            let mut tellings = lock(&self.shared.tellings);
            let Some(position) = tellings.iter().position(|known| Arc::ptr_eq(known, telling)) else { return };
            let mut progress = lock(&telling.progress);
            if grace.is_some_and(|grace| telling.deadline(&progress, grace) > Instant::now()) {
                return;
            }
            progress.retired = true;
            tellings.remove(position);
            let busy = progress.running.last_key_value().map(|(&place, _)| place);
            let rest = (progress.next < self.shared.extensions.len()).then(|| {
                let rest = Telling::at(self.address(), progress.next);
                tellings.push(Arc::clone(&rest));
                Settling { session: self.clone(), telling: rest }
            });
            (rest, busy)
        };
        if let Some(place) = busy {
            let name = &self.shared.extensions[place].name;
            self.notice(NoticeLevel::Warning, format!("The extension {name} is still busy with agent_settled. Tau goes on without waiting for it."));
        }
        if let Some(rest) = rest {
            tokio::spawn(async move { rest.session.tell_settled(&rest.telling).await });
        }
        self.shared.idle.notify_waiters();
    }
}

async fn cancelled(signal: Option<&CancellationToken>) {
    match signal {
        Some(signal) => signal.cancelled().await,
        None => std::future::pending().await,
    }
}

async fn sleep_until(deadline: Instant) {
    tokio::time::sleep_until(deadline).await;
    tokio::task::yield_now().await;
}
