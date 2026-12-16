//! Shared bridge between the engine and Python callbacks.
//!
//! The engine runs a step with the GIL released and, at well-defined
//! points, re-acquires it to call into Python (a batch callback, and later
//! a custom-equipment hook). While such a call is in flight the calling
//! thread already holds the dwelling's mutex, so a Python callback that
//! calls back into the dwelling would park on that mutex forever instead of
//! returning. `ReentryGuard` marks the calling thread for the duration of
//! every engine-to-Python call; the dwelling's accessors read the mark and
//! refuse re-entry with a typed error instead of deadlocking.

use std::cell::Cell;
use std::sync::{Arc, Mutex};

use pyo3::{PyErr, Python};

/// The slot a host equipment's failing Python hook records its original
/// `PyErr` in: the exact exception object with its type, args and full
/// `__traceback__`, cloned under the GIL and kept so the dwelling's error
/// mapper can re-raise it instead of a flattened engine error.
///
/// One slot is shared by every adapter a dwelling (or blueprint) builds, and
/// the write is first-write-wins: the failing hook that ended the run is the
/// diagnosis, and a later failure must not overwrite it.
pub(crate) type PyErrorSlot = Arc<Mutex<Option<PyErr>>>;

/// Record `err` in `slot` unless it already holds one, first-write-wins.
pub(crate) fn record_py_error(slot: &PyErrorSlot, err: PyErr) {
    let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_none() {
        *guard = Some(err);
    }
}

/// Clone the recorded error without consuming it: a terminal run error
/// re-raises the same original exception on every later call.
pub(crate) fn peek_py_error(py: Python<'_>, slot: &PyErrorSlot) -> Option<PyErr> {
    slot.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .map(|err| err.clone_ref(py))
}

/// Take the recorded error, clearing the slot: a nonterminal entry point
/// drains its scoped slot so a later unrelated call cannot re-raise a stale
/// failure, and the terminal exception it held aside is restored afterward.
pub(crate) fn take_py_error(slot: &PyErrorSlot) -> Option<PyErr> {
    slot.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
}

/// Clear the slot: a successful `reset_with_seed` or `load_state`/`restore`
/// ends the latched failure.
pub(crate) fn clear_py_error(slot: &PyErrorSlot) {
    *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

thread_local! {
    /// How many engine-to-Python call scopes the calling thread is inside.
    /// Counted, not a flag: nested calls must keep the mark set until the
    /// outermost scope leaves, so an inner scope returning cannot clear the
    /// mark the outer scope still relies on.
    static REENTRY_DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// The message a dwelling accessor raises when an engine-to-Python call
/// re-enters the dwelling: the delivery thread already holds the dwelling's
/// mutex and the GIL across the call, so a re-entrant accessor would park
/// forever instead of returning.
pub(crate) const REENTRY_MESSAGE: &str = "a callback may not re-enter the dwelling";

/// Whether the calling thread is inside an engine-to-Python call. Dwelling
/// accessors check this before acquiring the dwelling and refuse re-entry.
pub(crate) fn reentry_in_progress() -> bool {
    REENTRY_DEPTH.with(Cell::get) > 0
}

/// Marks the calling thread as inside an engine-to-Python call for its
/// lifetime. The depth is counted, so nested guards hold the mark until the
/// outermost guard drops, whether by return or by unwind, and an inner
/// scope can never prematurely clear the mark the outer scope still needs.
#[must_use]
pub(crate) struct ReentryGuard;

impl ReentryGuard {
    pub(crate) fn new() -> Self {
        REENTRY_DEPTH.with(|depth| depth.set(depth.get().saturating_add(1)));
        Self
    }
}

impl Drop for ReentryGuard {
    fn drop(&mut self) {
        REENTRY_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use super::*;

    #[test]
    fn no_guard_means_no_reentry_mark() {
        assert!(!reentry_in_progress());
    }

    #[test]
    fn nested_guards_hold_until_the_outermost_drops() {
        let outer = ReentryGuard::new();
        assert!(reentry_in_progress());
        {
            let _inner = ReentryGuard::new();
            assert!(reentry_in_progress());
        }
        assert!(
            reentry_in_progress(),
            "an inner guard dropping must not clear the outer guard's mark"
        );
        drop(outer);
        assert!(!reentry_in_progress());
    }

    #[test]
    fn an_unwinding_scope_releases_its_guard() {
        let result = catch_unwind(AssertUnwindSafe(|| {
            let _guard = ReentryGuard::new();
            assert!(reentry_in_progress());
            panic!("unwind through the guarded scope");
        }));
        assert!(result.is_err(), "the guarded scope panicked");
        assert!(!reentry_in_progress(), "an unwind must release the guard");
    }

    #[test]
    fn an_inner_unwind_leaves_the_outer_guard_held() {
        let outer = ReentryGuard::new();
        let result = catch_unwind(AssertUnwindSafe(|| {
            let _inner = ReentryGuard::new();
            panic!("unwind through the inner scope");
        }));
        assert!(result.is_err(), "the inner scope panicked");
        assert!(
            reentry_in_progress(),
            "the outer guard must survive an inner unwind"
        );
        drop(outer);
        assert!(!reentry_in_progress());
    }
}
