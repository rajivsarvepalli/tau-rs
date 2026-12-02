//! What happens to a panic while the interface has the terminal.
//!
//! Rust prints a panic where it happens. With the interface up, that text lands in the middle
//! of the conversation and is gone when the interface closes. Putting the terminal back first
//! is right only when the interface is about to end, and most panics do not end it: Tau
//! catches those of extensions and of its own background tasks, and goes on.
//!
//! So while the interface is up, a panic is kept instead of printed:
//!
//! - one that is caught is shown as a notice in the conversation, or, when the interface
//!   has shown enough of them, printed once the terminal is back to normal;
//! - one that ends the interface is printed once the terminal is back to normal;
//! - one that ends the whole process on the spot puts the terminal back first.
//!
//! The last kind is a panic Rust does not unwind from: one in a destructor while another
//! panic unwinds, or one in a function that cannot unwind. Rust says which panics those are
//! only through an API that is not stable yet (`PanicHookInfo::can_unwind`), so they are
//! recognised by what they say. A test makes such a panic happen and fails if a later Rust
//! words it differently. Other ways for a process to end at once, a failed check of an unsafe
//! precondition for one, are not recognised: the terminal then stays as the interface had it.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::panic::PanicHookInfo;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

/// More panics than this are counted, not kept.
const KEPT: usize = 50;
/// What the panics that Rust does not unwind from say.
const NO_UNWIND: [&str; 2] = ["panic in a destructor during cleanup", "panic in a function that cannot unwind"];

type Hook = Box<dyn Fn(&PanicHookInfo<'_>) + Send + Sync>;

/// One panic: what it said and where, and how it got there when that was asked for.
struct Failure {
    summary: String,
    trace: Option<String>,
}

#[derive(Default)]
struct Kept {
    /// Caught, and not looked at yet.
    failures: Vec<Failure>,
    /// Looked at and not shown: the interface shows only the first few.
    unshown: Vec<Failure>,
    more: usize,
}

impl Kept {
    fn uncounted(&self) -> Option<String> {
        (self.more > 0).then(|| format!("… and {} more panics that were not kept", self.more))
    }
}

struct Shared {
    /// Whether the interface has the terminal.
    up: AtomicBool,
    restore: Box<dyn Fn() + Send + Sync>,
    report: Box<dyn Fn(&str) + Send + Sync>,
    previous: Hook,
    kept: Mutex<Kept>,
}

fn message_of(info: &PanicHookInfo<'_>) -> String {
    let payload = info.payload();
    match (payload.downcast_ref::<&str>(), payload.downcast_ref::<String>()) {
        (Some(text), _) => (*text).to_owned(),
        (None, Some(text)) => text.clone(),
        (None, None) => "(no message)".to_owned(),
    }
}

fn describe(info: &PanicHookInfo<'_>, message: &str) -> Failure {
    let thread = std::thread::current();
    let place = info.location().map_or_else(String::new, |location| format!(" at {location}"));
    let trace = Backtrace::capture();
    Failure {
        summary: format!("thread '{}' panicked{place}:\n{message}", thread.name().unwrap_or("unnamed")),
        trace: (trace.status() == BacktraceStatus::Captured).then(|| trace.to_string()),
    }
}

impl Shared {
    fn kept(&self) -> std::sync::MutexGuard<'_, Kept> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Deal with one panic. Returns whether it is passed on to the hook that was there before.
    fn record(&self, ends_the_process: bool, failure: impl FnOnce() -> Failure) -> bool {
        if !self.up.load(Ordering::SeqCst) {
            return true;
        }
        if ends_the_process {
            // Nothing of Tau runs after this panic, so this is the last chance.
            self.leave();
            return true;
        }
        let mut kept = self.kept();
        // `leave` reads and clears `up` under this same lock, so one of two things is true
        // of whatever it did: it ran before this line, in which case `up` is false here and
        // this panic is passed on instead of pushed where nothing reads it again; or it has
        // not yet taken the lock, in which case it cannot drain `kept` before this push is in
        // it. A panic caught on another thread right as the interface ends is one or the
        // other, never neither.
        if !self.up.load(Ordering::SeqCst) {
            return true;
        }
        if kept.failures.len() + kept.unshown.len() < KEPT {
            kept.failures.push(failure());
        } else {
            kept.more += 1;
        }
        false
    }

    /// Give the terminal back, then print what was kept and not shown. Happens once.
    fn leave(&self) {
        let kept = {
            let mut kept = self.kept();
            if !self.up.swap(false, Ordering::SeqCst) {
                return;
            }
            std::mem::take(&mut *kept)
        };
        (self.restore)();
        for failure in kept.unshown.iter().chain(&kept.failures) {
            match &failure.trace {
                Some(trace) => (self.report)(&format!("{}\nstack backtrace:\n{trace}", failure.summary)),
                None => (self.report)(&failure.summary),
            }
        }
        if let Some(uncounted) = kept.uncounted() {
            (self.report)(&uncounted);
        }
    }
}

/// Keeps panics off the screen for as long as it lives, and gives the terminal back when it
/// is dropped: at the end of the interface, however that end comes.
pub struct Contained {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for Contained {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Contained").field("up", &self.shared.up.load(Ordering::SeqCst)).finish_non_exhaustive()
    }
}

impl Contained {
    /// Start keeping panics. `restore` puts the terminal back. `report` prints one panic for
    /// the user; it is called only after `restore`.
    pub fn install(restore: impl Fn() + Send + Sync + 'static, report: impl Fn(&str) + Send + Sync + 'static) -> Self {
        let shared = Arc::new(Shared {
            up: AtomicBool::new(true),
            restore: Box::new(restore),
            report: Box::new(report),
            previous: std::panic::take_hook(),
            kept: Mutex::default(),
        });
        let hook = Arc::clone(&shared);
        // The hook stays for the rest of the process. Once the interface is down it only
        // passes panics on to the hook that was there before.
        std::panic::set_hook(Box::new(move |info| {
            let message = message_of(info);
            let ends_the_process = cfg!(panic = "abort") || NO_UNWIND.contains(&message.as_str());
            if hook.record(ends_the_process, || describe(info, &message)) {
                (hook.previous)(info);
            }
        }));
        Self { shared }
    }

    /// Hand each panic caught since the last call to `show`, which says whether it showed
    /// it. One that is not shown stays kept, and is printed when the interface ends.
    pub fn look(&self, mut show: impl FnMut(&str) -> bool) {
        loop {
            // One at a time, and never out of what is kept: if `show` panics on it, or the
            // interface ends on another thread meanwhile, it is still there to be printed.
            let summary = {
                let mut kept = self.shared.kept();
                if kept.failures.is_empty() {
                    return;
                }
                let failure = kept.failures.remove(0);
                let summary = failure.summary.clone();
                kept.unshown.push(failure);
                summary
            };
            // Not under the lock: a panic inside `show` comes here for it too.
            if show(&summary) {
                let mut kept = self.shared.kept();
                if let Some(place) = kept.unshown.iter().rposition(|failure| failure.summary == summary) {
                    kept.unshown.remove(place);
                }
            }
        }
    }
}

impl Drop for Contained {
    fn drop(&mut self) {
        self.shared.leave();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared(log: &Arc<Mutex<Vec<String>>>) -> Shared {
        let (restored, reported) = (Arc::clone(log), Arc::clone(log));
        Shared {
            up: AtomicBool::new(true),
            restore: Box::new(move || restored.lock().unwrap_or_else(PoisonError::into_inner).push("restore".to_owned())),
            report: Box::new(move |text| reported.lock().unwrap_or_else(PoisonError::into_inner).push(format!("report: {text}"))),
            previous: Box::new(|_| {}),
            kept: Mutex::default(),
        }
    }

    fn failure(text: &str) -> Failure {
        Failure { summary: text.to_owned(), trace: None }
    }

    fn logged(log: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
        log.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    #[test]
    fn a_panic_that_ends_the_process_puts_the_terminal_back_before_anything_is_printed() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let shared = shared(&log);
        assert!(!shared.record(false, || failure("caught earlier")), "a panic that can be caught is kept, not passed on");
        assert!(logged(&log).is_empty(), "and the terminal is left alone");

        assert!(shared.record(true, || failure("never asked for")), "the panic that ends the process is passed on, to be printed as usual");
        assert_eq!(logged(&log), ["restore", "report: caught earlier"]);

        assert!(shared.record(false, || failure("later")), "with the interface down, panics are passed on");
        shared.leave();
        assert_eq!(logged(&log).len(), 2, "the terminal is given back once");
    }

    #[test]
    fn a_panic_the_interface_did_not_show_is_printed_when_it_ends() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let contained = Contained { shared: Arc::new(shared(&log)) };
        for text in ["shown", "one too many", "another"] {
            contained.shared.record(false, || failure(text));
        }
        let mut seen = Vec::new();
        contained.look(|panic| {
            seen.push(panic.to_owned());
            panic == "shown"
        });
        assert_eq!(seen, ["shown", "one too many", "another"]);
        contained.look(|panic| panic!("{panic} was handed over twice"));
        contained.shared.record(false, || failure("not looked at"));
        drop(contained);
        // What was shown is not printed again. The rest is, oldest first.
        assert_eq!(logged(&log), ["restore", "report: one too many", "report: another", "report: not looked at"]);
    }

    #[test]
    fn a_panic_is_not_lost_when_showing_it_fails() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let contained = Contained { shared: Arc::new(shared(&log)) };
        for text in ["one", "two", "three"] {
            contained.shared.record(false, || failure(text));
        }
        // Showing the first one fails. No hook is installed here, so that failure is not kept.
        let looked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| contained.look(|panic| panic!("could not show {panic}"))));
        assert!(looked.is_err());
        drop(contained);
        assert_eq!(logged(&log), ["restore", "report: one", "report: two", "report: three"]);
    }

    #[test]
    fn a_panic_caught_as_the_interface_leaves_is_not_lost() {
        // `leave` can run between `record`'s first, lock-free check of `up` and the point
        // where it takes the lock to push. Simulate the narrowest case: `up` is already
        // false (as it would be the instant after `leave` took the lock first) by the time
        // `record` gets there; it must pass the panic on rather than keep it where `look`
        // and `leave` will never read it again.
        let log = Arc::new(Mutex::new(Vec::new()));
        let down = shared(&log);
        down.up.store(false, Ordering::SeqCst);
        assert!(down.record(false, || panic!("not reached: the panic text is not made when it will be passed on")));
        assert!(logged(&log).is_empty(), "nothing was pushed, and nothing was printed by this call: the caller prints it");

        // The ordinary case still keeps a panic while the interface is up.
        let up = shared(&log);
        assert!(!up.record(false, || failure("kept")));
        up.leave();
        assert_eq!(logged(&log), ["restore", "report: kept"]);
    }

    #[test]
    fn more_panics_than_are_kept_are_counted() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let shared = shared(&log);
        for index in 0..KEPT + 7 {
            shared.record(false, || failure(&format!("panic {index}")));
        }
        shared.leave();
        let logged = logged(&log);
        assert_eq!(logged.len(), 1 + KEPT + 1);
        assert_eq!(logged[1], "report: panic 0");
        assert_eq!(logged[KEPT + 1], "report: … and 7 more panics that were not kept");
    }
}
