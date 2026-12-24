//! Recovery from panics that the caller expects and handles.

use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};

thread_local! {
    static PANIC_IS_EXPECTED: Cell<bool> = const { Cell::new(false) };
}

/// Runs `work` and returns `None` if it panics.
///
/// Use this only around code that can panic on unusual input, such as a third-party parser,
/// and only if the caller has a fallback. The panic hook of the app then neither writes a crash
/// report nor tells the user that a background task failed. `work` must not leave shared state
/// half changed, because it is not checked for unwind safety.
pub fn catch_expected_panic<T>(work: impl FnOnce() -> T) -> Option<T> {
    let was_expected = PANIC_IS_EXPECTED.replace(true);
    let result = catch_unwind(AssertUnwindSafe(work));
    PANIC_IS_EXPECTED.set(was_expected);
    result.ok()
}

/// Tells a panic hook whether [`catch_expected_panic`] will catch a panic of this thread.
#[must_use]
pub fn is_panic_expected() -> bool {
    // A panic can also happen while the thread ends and its locals are gone.
    PANIC_IS_EXPECTED.try_with(Cell::get).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::{catch_expected_panic, is_panic_expected};

    #[test]
    fn a_panic_is_expected_only_inside_the_call() {
        assert!(!is_panic_expected());
        let inner_and_after = catch_expected_panic(|| {
            let inner = catch_expected_panic(|| panic!("expected by this test"));
            (inner.is_none(), is_panic_expected())
        });
        assert_eq!(inner_and_after, Some((true, true)));
        assert!(!is_panic_expected());
    }
}
