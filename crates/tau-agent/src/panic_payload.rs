//! Disposal of panics at callback boundaries.

/// Dispose of a caught panic without letting its destructor unwind through recovery.
///
/// If that destructor panics, the new payload is deliberately not dropped: it can have
/// exactly the same destructor. Only that exceptional second payload is leaked.
#[doc(hidden)]
pub fn discard_panic(payload: Box<dyn std::any::Any + Send>) {
    if let Err(next) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(payload))) {
        std::mem::forget(next);
    }
}
