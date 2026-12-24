//! Lets a caller handle a panic of a library without a crash report.
//!
//! The panic hook of the app runs before `catch_unwind` returns, so it cannot tell on its own
//! that the caller has a fallback. [`catch_expected_panic`] tells it.

use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};

thread_local! {
    static IS_EXPECTED: Cell<bool> = const { Cell::new(false) };
}

/// Runs `call`, or returns `None` if it panics. The app does not report such a panic.
///
/// Use this only for a call that is known to panic on some input, and that leaves nothing half
/// changed when it does.
pub fn catch_expected_panic<T>(call: impl FnOnce() -> T) -> Option<T> {
    let before = IS_EXPECTED.replace(true);
    let result = catch_unwind(AssertUnwindSafe(call));
    IS_EXPECTED.set(before);
    result.ok()
}

/// Whether this thread is inside [`catch_expected_panic`]. For the panic hook.
#[must_use]
pub fn is_panic_expected() -> bool {
    IS_EXPECTED.get()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panic_is_expected_only_inside_the_call() {
        assert_eq!(catch_expected_panic(is_panic_expected), Some(true));
        // `resume_unwind` skips the panic hook, which keeps the output of the tests clean.
        let panicked: Option<()> =
            catch_expected_panic(|| std::panic::resume_unwind(Box::new("expected")));
        assert_eq!(panicked, None);
        assert!(!is_panic_expected());
    }
}
