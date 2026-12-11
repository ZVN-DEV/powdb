//! Offload hook for long blocking sections run from an async worker.
//!
//! `powdb-server` executes bounded point DML inline on a Tokio worker thread:
//! the success path is a few microseconds of CPU and a buffered WAL append.
//! The failure path is not bounded. A statement that fails after opening its
//! statement transaction (a unique violation, a type error, a divide by zero)
//! is rolled back by truncating the WAL, syncing it and reopening the catalog
//! from disk, which takes tens of milliseconds on a large table. Run on the
//! worker, that stalls every other task queued on it, including connections
//! that never touch the engine.
//!
//! The executor cannot call into Tokio itself, so the server installs a hook
//! for the scope of an inline statement with [`install`]. The executor wraps
//! each long blocking section in [`run`], which hands it to the hook (the
//! server's hook uses `tokio::task::block_in_place`, which moves the worker's
//! other tasks to another thread for the duration). With no hook installed,
//! which is every embedded caller and every `spawn_blocking` thread, [`run`]
//! calls the section directly.
//!
//! The hook is thread-local for the same reason the cancellation token is
//! (see [`crate::cancel`]): a statement runs to completion synchronously on
//! one thread, and the guard returned by [`install`] is `!Send`, so it cannot
//! leak onto another thread.

use std::cell::Cell;
use std::marker::PhantomData;

/// A function that runs a blocking section exactly once, possibly after
/// moving the caller's other work elsewhere.
///
/// The hook MUST call the section exactly once before returning. [`run`]
/// panics if it does not, because the section is a rollback the engine relies
/// on having happened.
pub type BlockingHook = fn(&mut dyn FnMut());

thread_local! {
    static HOOK: Cell<Option<BlockingHook>> = const { Cell::new(None) };
}

/// Restores the previously installed hook (usually none) when dropped.
///
/// Returned by [`install`]. Hold it for the whole statement.
#[must_use = "the hook is uninstalled when the guard drops"]
pub struct BlockingHookGuard {
    prev: Option<BlockingHook>,
    // `!Send`: the hook belongs to the thread that installed it.
    _not_send: PhantomData<*const ()>,
}

impl Drop for BlockingHookGuard {
    fn drop(&mut self) {
        let prev = self.prev;
        HOOK.with(|h| h.set(prev));
    }
}

/// Install `hook` for the current thread until the returned guard drops.
pub fn install(hook: BlockingHook) -> BlockingHookGuard {
    let prev = HOOK.with(|h| h.replace(Some(hook)));
    BlockingHookGuard {
        prev,
        _not_send: PhantomData,
    }
}

/// Run a long blocking section through the installed hook, or directly when
/// none is installed.
///
/// The hook is cleared while the section runs, so a nested section runs
/// directly instead of re-entering the hook.
pub(crate) fn run<R>(section: impl FnOnce() -> R) -> R {
    let Some(hook) = HOOK.with(Cell::get) else {
        return section();
    };
    let _restore = BlockingHookGuard {
        prev: HOOK.with(|h| h.replace(None)),
        _not_send: PhantomData,
    };
    let mut section = Some(section);
    let mut out = None;
    hook(&mut || {
        if let Some(section) = section.take() {
            out = Some(section());
        }
    });
    out.expect("blocking hook must run its section exactly once")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::Engine;

    thread_local! {
        static HOOK_CALLS: Cell<usize> = const { Cell::new(0) };
    }

    fn hook_calls() -> usize {
        HOOK_CALLS.with(Cell::get)
    }

    fn counting_hook(section: &mut dyn FnMut()) {
        HOOK_CALLS.with(|c| c.set(c.get() + 1));
        section();
    }

    #[test]
    fn run_without_hook_calls_section_directly() {
        assert_eq!(run(|| 7), 7);
    }

    #[test]
    fn installed_hook_wraps_sections_and_is_restored_on_drop() {
        let before = hook_calls();
        {
            let _guard = install(counting_hook);
            // A nested section runs directly: the hook is cleared inside it.
            let v = run(|| run(|| 3) + 1);
            assert_eq!(v, 4);
            assert_eq!(hook_calls(), before + 1);
            // The hook is back after the outer section returns.
            assert_eq!(run(|| 5), 5);
            assert_eq!(hook_calls(), before + 2);
        }
        assert_eq!(run(|| 9), 9);
        assert_eq!(hook_calls(), before + 2);
    }

    #[test]
    #[should_panic(expected = "exactly once")]
    fn a_hook_that_skips_the_section_panics() {
        fn skipping_hook(_section: &mut dyn FnMut()) {}
        let _guard = install(skipping_hook);
        run(|| ());
    }

    /// The executor routes a failed statement's rollback (WAL truncate, sync
    /// and catalog reopen) through the hook, and nothing else: a successful
    /// write and a read never reach it.
    #[test]
    fn failed_statement_rollback_runs_through_the_hook() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::new(dir.path()).unwrap();
        engine
            .execute_powql("type K { required unique id: int, v: int }")
            .unwrap();
        engine
            .execute_powql("insert K { id := 1, v := 1 }")
            .unwrap();

        let _guard = install(counting_hook);
        let before = hook_calls();
        engine
            .execute_powql("insert K { id := 2, v := 2 }")
            .unwrap();
        engine.execute_powql("K filter .id = 1 { .v }").unwrap();
        assert_eq!(hook_calls(), before, "success paths must not offload");

        // Duplicate key: the statement transaction is open when it fails.
        assert!(engine
            .execute_powql("insert K { id := 1, v := 9 }")
            .is_err());
        assert_eq!(hook_calls(), before + 1);
        // Divide by zero inside an update: fails mid-statement.
        assert!(engine
            .execute_powql("K filter .id = 2 update { v := .v / 0 }")
            .is_err());
        assert_eq!(hook_calls(), before + 2);

        assert_eq!(
            format!("{:?}", engine.execute_powql("count(K)").unwrap()),
            "Scalar(Int(2))"
        );
    }
}
