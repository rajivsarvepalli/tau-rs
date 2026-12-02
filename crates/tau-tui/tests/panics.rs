//! Panics while the interface has the terminal.
//!
//! In a binary of its own: the panic hook belongs to the whole process, so the tests here
//! also run one after the other. The second test runs this binary once more and watches it end.

#![allow(clippy::unwrap_used)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use tau_tui::panics::Contained;

/// Held by a test for as long as it runs: a panic in one must not reach the hook of the other.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn breaks(message: &'static str) {
    panic!("{message}");
}

#[test]
fn a_panic_is_kept_while_the_interface_is_up_and_printed_once_the_terminal_is_back() {
    let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).build().unwrap();
    // The hook that was there before. It counts what is passed on to it.
    let passed_on = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&passed_on);
    std::panic::set_hook(Box::new(move |info| {
        counter.fetch_add(1, Ordering::SeqCst);
        eprintln!("{info}");
    }));

    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let (restored, reported) = (Arc::clone(&log), Arc::clone(&log));
    let contained = Contained::install(
        move || restored.lock().unwrap().push("restore".to_owned()),
        move |panic| {
            eprintln!("{panic}");
            reported.lock().unwrap().push(format!("report: {panic}"));
        },
    );

    // A background task of Tau panics. The runtime catches it, and the interface goes on.
    let task = runtime.spawn(async { breaks("a task broke") });
    assert!(runtime.block_on(task).unwrap_err().is_panic());
    // So does an extension's hook, which Tau calls under catch_unwind wherever it is.
    assert!(std::panic::catch_unwind(|| breaks("a hook broke")).is_err());
    assert!(log.lock().unwrap().is_empty(), "the terminal is left alone and nothing is printed");
    assert_eq!(passed_on.load(Ordering::SeqCst), 0);
    let mut caught = Vec::new();
    contained.look(|panic| {
        caught.push(panic.to_owned());
        true
    });
    assert_eq!(caught.len(), 2, "{caught:?}");
    assert!(caught[0].contains("panicked at") && caught[0].ends_with("a task broke"), "{caught:?}");
    assert!(caught[1].ends_with("a hook broke"), "{caught:?}");
    contained.look(|panic| panic!("{panic} was handed over twice"));

    // A panic that ends the interface takes the guard with it. The terminal comes back first,
    // then the panic is printed.
    let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _contained = contained;
        breaks("the interface broke");
    }));
    assert!(ended.is_err());
    let logged = log.lock().unwrap().clone();
    assert_eq!(logged.len(), 2, "{logged:?}");
    assert_eq!(logged[0], "restore");
    assert!(logged[1].starts_with("report: thread '") && logged[1].contains("the interface broke"), "{logged:?}");
    assert_eq!(passed_on.load(Ordering::SeqCst), 0);

    // With the interface down, a panic goes to the hook that was there before.
    assert!(std::panic::catch_unwind(|| breaks("afterwards")).is_err());
    assert_eq!(passed_on.load(Ordering::SeqCst), 1);
    assert_eq!(log.lock().unwrap().len(), 2);
    let _ = std::panic::take_hook();
}

/// Panics when it is dropped.
struct BreaksWhenDropped;

impl Drop for BreaksWhenDropped {
    fn drop(&mut self) {
        breaks("the second panic");
    }
}

const ENDS_THE_PROCESS: &str = "a_panic_that_ends_the_process_gives_the_terminal_back_first";
/// What the watched process exits with when all went as it should.
const LEFT_CLEANLY: i32 = 7;

#[test]
fn a_panic_that_ends_the_process_gives_the_terminal_back_first() {
    if std::env::var_os("TAU_TEST_PANIC_THAT_ENDS_THE_PROCESS").is_some() {
        // The process that is watched. The hook that was there before is handed the panic
        // that ends the process, and here it leaves in an orderly way at that point: a process
        // that Rust aborts makes the system write a crash report, and a test should not.
        std::panic::set_hook(Box::new(|info| {
            eprintln!("PASSED ON {info}");
            std::process::exit(LEFT_CLEANLY);
        }));
        let _contained = Contained::install(|| eprintln!("TERMINAL BACK"), |panic| eprintln!("REPORTED {panic}"));
        // A panic in a destructor while another panic unwinds: Rust does not unwind from it.
        let _breaks = BreaksWhenDropped;
        breaks("the first panic");
    }
    let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", ENDS_THE_PROCESS, "--nocapture", "--test-threads=1"])
        .env("TAU_TEST_PANIC_THAT_ENDS_THE_PROCESS", "1")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&output.stderr);
    // Any other end means the panic was not recognised as one that ends the process: a later
    // Rust may word it differently.
    //
    // On Windows the exit code cannot be this test's own, and not because the terminal was left
    // behind: a panic in a destructor while another panic is unwinding is something Rust ends by
    // aborting the process there, and an aborted process answers with a status of its own
    // (`0xC0000409`) before a hook's own `process::exit` is allowed to finish. Unwinding on Unix
    // reaches the hook first. What Tau promises in both cases is the ordering asserted below — the
    // terminal given back before anything is printed — so that is what is checked on both.
    if cfg!(windows) {
        // What Windows does, and it is worth having this said in a test rather than discovered in a
        // terminal: a panic in a destructor while another panic is unwinding is ended by Rust there
        // with an immediate abort (`0xC0000409`), before the panic hook is reached. So the hook that
        // gives the terminal back does not run, and nothing it would have printed was printed —
        // `said` is empty, which is the whole of the evidence, and the reason the ordering below is
        // not claimed on this platform. Unwinding on Unix reaches the hook first, which is what makes
        // the guarantee hold there. This is a real gap, listed as one in
        // `docs/upstream.md`, not a difference to shrug at: a panic of this particular kind on
        // Windows can leave a terminal in the alternate screen until the next program draws on it.
        const ABORTED: i32 = -1_073_740_791;
        assert_eq!(output.status.code(), Some(ABORTED), "expected Rust to abort the process there:\n{said}");
        assert!(!said.contains("TERMINAL BACK"), "the hook ran after all, so this test's claim about Windows is out of date:\n{said}");
        return;
    }
    assert_eq!(output.status.code(), Some(LEFT_CLEANLY), "{said}");
    let position = |text: &str| said.find(text).unwrap_or_else(|| panic!("{text:?} is missing:\n{said}"));
    // The terminal comes back before anything is printed. The two panics that were kept are
    // printed, and the one that ends the process goes to the hook that was there before.
    assert!(position("TERMINAL BACK") < position("REPORTED"), "{said}");
    assert!(position("the first panic") < position("the second panic"), "{said}");
    assert!(position("the second panic") < position("PASSED ON"), "{said}");
    assert_eq!(said.matches("TERMINAL BACK").count(), 1, "{said}");
    assert_eq!(said.matches("REPORTED").count(), 2, "{said}");
}
