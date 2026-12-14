//! Synchronization-primitive shim for deterministic concurrency testing.
//!
//! The buffer pool's lock and atomic types are imported through this one
//! module so a single `cfg` switch can swap them for `shuttle`'s
//! instrumented versions during model checking (Q-30 / `docs/stability.md`
//! pillar C), without touching any call site.
//!
//! ## Why a shim instead of using `shuttle` directly
//!
//! `shuttle` is a **test-only** tool: its primitives cooperate with a
//! controlled scheduler that only exists inside a `shuttle::check_*` run, and
//! they panic on real OS threads. So production must keep its real primitives;
//! a prod-vs-test switch is unavoidable.
//!
//! Production stays on `parking_lot` (a deliberate performance choice — the
//! per-page-hit replacer mutex is the documented hot-path bottleneck).
//! `parking_lot`'s `lock()/read()/
//! write()` return a guard directly, whereas `shuttle` mirrors `std::sync`
//! and returns a `Result`. The thin wrappers below absorb that one API
//! difference so every call site uses the same guard-returning API under both
//! backends. Enable the model backend with `--features shuttle`.

#[cfg(feature = "shuttle")]
pub use model::*;
#[cfg(not(feature = "shuttle"))]
pub use real::*;

/// Trace point for `shuttle` model-check debugging. Under `--features shuttle`
/// it prints with the current task id (replay is deterministic, so output
/// order is the interleaving); in production it compiles to nothing.
#[cfg(feature = "shuttle")]
#[macro_export]
macro_rules! sync_trace {
    ($($arg:tt)*) => {
        // Guard drops run during panic unwinding, and `current::me()`
        // borrows shuttle's ExecutionState — which shuttle itself holds
        // while serializing the failing schedule. Tracing then would
        // panic-in-panic and destroy the replay diagnostics.
        if !::std::thread::panicking() {
            eprintln!("[task {:?}] {}", ::shuttle::current::me(), format_args!($($arg)*))
        }
    };
}

#[cfg(not(feature = "shuttle"))]
#[macro_export]
macro_rules! sync_trace {
    ($($arg:tt)*) => {{}};
}

/// Production backend: real `parking_lot` locks and `std` atomics, re-exported
/// verbatim. Zero overhead — these are the exact types used before the shim.
#[cfg(not(feature = "shuttle"))]
mod real {
    pub use parking_lot::{Condvar, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};
    pub use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
    /// The real clock, re-exported: callers pair a timed wait with this type
    /// so the model build can swap in a logical clock (see `model::Instant`).
    pub use std::time::Instant;
}

/// Model backend: `shuttle`'s instrumented primitives, wrapped to present the
/// `parking_lot`-style guard-returning API. `Ordering` is identical to `std`'s
/// (shuttle reuses it), so it passes through untouched.
#[cfg(feature = "shuttle")]
mod model {
    pub use shuttle::sync::atomic::{AtomicBool, AtomicU32, AtomicU64};
    pub use shuttle::sync::{RwLockReadGuard, RwLockWriteGuard};
    use std::ops::{Deref, DerefMut};
    pub use std::sync::atomic::Ordering;
    use std::time::Duration;

    /// Guard of the model `Mutex`. It keeps a reference to the mutex so
    /// `Condvar` can wait through `&mut guard` (the `parking_lot` shape);
    /// `inner` is `None` only while a `Condvar` call is moving the guard.
    pub struct MutexGuard<'a, T> {
        mutex: &'a shuttle::sync::Mutex<T>,
        inner: Option<shuttle::sync::MutexGuard<'a, T>>,
    }

    impl<T> Deref for MutexGuard<'_, T> {
        type Target = T;
        fn deref(&self) -> &T {
            self.inner.as_ref().unwrap()
        }
    }

    impl<T> DerefMut for MutexGuard<'_, T> {
        fn deref_mut(&mut self) -> &mut T {
            self.inner.as_mut().unwrap()
        }
    }

    /// `parking_lot`-API `Mutex` backed by `shuttle`'s. A poisoned lock is a
    /// bug in the model harness, so unwrapping (which `parking_lot` has no
    /// equivalent of) is the right failure mode under test.
    #[derive(Debug, Default)]
    pub struct Mutex<T>(shuttle::sync::Mutex<T>);

    impl<T> Mutex<T> {
        pub fn new(value: T) -> Self {
            Self(shuttle::sync::Mutex::new(value))
        }

        pub fn lock(&self) -> MutexGuard<'_, T> {
            MutexGuard {
                mutex: &self.0,
                inner: Some(self.0.lock().unwrap()),
            }
        }

        /// Non-blocking lock, `parking_lot`-style: `None` if held elsewhere.
        /// Panics on poison like `lock()` (the real `parking_lot` has no
        /// poisoning, so the model is stricter: poison means a harness bug).
        pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
            match self.0.try_lock() {
                Ok(inner) => Some(MutexGuard {
                    mutex: &self.0,
                    inner: Some(inner),
                }),
                Err(std::sync::TryLockError::WouldBlock) => None,
                Err(std::sync::TryLockError::Poisoned(_)) => {
                    panic!("model mutex poisoned (harness bug)")
                }
            }
        }
    }

    shuttle::thread_local! {
        /// Epoch of the current shuttle TASK: the number of timed waits it has
        /// finished. Shuttle's own task-local storage, so the value is created
        /// at zero for every task of every execution and dropped with the task:
        /// no state survives from one execution to the next, and a replay on
        /// any thread starts from the same state. (shuttle-engine 0.1.10:
        /// `thread_support.rs` `try_with_slot` creates the value in the current
        /// task's own storage on first use; `runtime/execution.rs:1575` and
        /// `:1628` pop and drop a task's, and the main task's, locals at its
        /// end; a new execution builds new tasks.)
        static TASK_EPOCH: std::cell::Cell<u64> = std::cell::Cell::new(0);
    }

    /// Next epoch. 2^64 timed waits in one task cannot happen; the `expect`
    /// documents that, so no saturating arithmetic is needed.
    fn next_epoch(epoch: u64) -> u64 {
        epoch
            .checked_add(1)
            .expect("more than 2^64 timed waits in one task")
    }

    /// Model clock. No model-build code reads the wall clock: a recorded
    /// schedule must replay identically, so every result is a pure function
    /// of the schedule. The clock counts TIMED WAITS, not time:
    /// - `Instant` is a per-task epoch number. `now()` is the task's current
    ///   epoch. An `Instant` is only comparable inside the task that made it
    ///   (the lock manager's waiter computes and compares its own deadline).
    /// - `Instant + Duration` is `epoch + 1` for a nonzero duration and the
    ///   same epoch for a zero duration. The magnitude is ignored, so two
    ///   deadlines made at the same epoch with different timeouts are equal.
    ///   That is consistent with the rule below: whatever the timeout, the
    ///   timeout fires after one scheduling point. Nanoseconds are not
    ///   modelled, so nothing can saturate or overflow.
    /// - A timed wait finishes by moving the task to the epoch of its deadline
    ///   (`wait_until`) or to the next epoch (`wait_for`, nonzero timeout).
    ///
    /// Outside a shuttle execution there is no task, shuttle's task-local
    /// panics, and `now()` falls back to epoch zero (the panic is caught;
    /// shuttle prints its diagnostic). Nothing in the model build reaches that
    /// path: the lock manager's and the log's mutexes are shuttle's and
    /// already panic outside an execution.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
    pub struct Instant(u64);

    impl Instant {
        pub fn now() -> Self {
            let epoch = std::panic::catch_unwind(|| TASK_EPOCH.with(|epoch| epoch.get()));
            Self(epoch.unwrap_or(0))
        }
    }

    impl std::ops::Add<Duration> for Instant {
        type Output = Instant;
        fn add(self, rhs: Duration) -> Instant {
            if rhs.is_zero() {
                self
            } else {
                Instant(next_epoch(self.0))
            }
        }
    }

    /// `parking_lot`-API `Condvar` backed by `shuttle`'s.
    ///
    /// NOTE: shuttle has no clock, so one rule covers both timed waits: a
    /// timed wait is "one scheduling point, then the timeout has fired". It
    /// releases the mutex, yields once (the only point where another task can
    /// grant or notify before the timeout, which is the interesting race),
    /// reacquires, advances the task's epoch and reports "timed out":
    /// - `wait_until(deadline)` sets the epoch to at least `deadline`.
    /// - `wait_for(timeout)` moves to the next epoch if `timeout` is nonzero
    ///   and leaves it unchanged for a zero timeout.
    ///
    /// Callers loop on their own predicate and re-check it first, so a grant
    /// that arrived during the yield wins over the reported timeout.
    ///
    /// The timed waits return `timed_out` (a `bool`, where `parking_lot` has
    /// its `WaitTimeoutResult`); callers here ignore it.
    #[derive(Debug, Default)]
    pub struct Condvar(shuttle::sync::Condvar);

    impl Condvar {
        pub fn new() -> Self {
            Self(shuttle::sync::Condvar::new())
        }

        pub fn notify_all(&self) {
            self.0.notify_all();
        }

        pub fn notify_one(&self) {
            self.0.notify_one();
        }

        pub fn wait_until<T>(&self, guard: &mut MutexGuard<'_, T>, deadline: Instant) -> bool {
            drop(guard.inner.take());
            shuttle::thread::yield_now();
            guard.inner = Some(guard.mutex.lock().unwrap());
            TASK_EPOCH.with(|epoch| epoch.set(epoch.get().max(deadline.0)));
            true
        }

        pub fn wait_for<T>(&self, guard: &mut MutexGuard<'_, T>, timeout: Duration) -> bool {
            drop(guard.inner.take());
            shuttle::thread::yield_now();
            guard.inner = Some(guard.mutex.lock().unwrap());
            if !timeout.is_zero() {
                TASK_EPOCH.with(|epoch| epoch.set(next_epoch(epoch.get())));
            }
            true
        }
    }

    /// `parking_lot`-API `RwLock` backed by `shuttle`'s.
    #[derive(Debug, Default)]
    pub struct RwLock<T>(shuttle::sync::RwLock<T>);

    impl<T> RwLock<T> {
        pub fn new(value: T) -> Self {
            Self(shuttle::sync::RwLock::new(value))
        }

        pub fn read(&self) -> RwLockReadGuard<'_, T> {
            self.0.read().unwrap()
        }

        pub fn write(&self) -> RwLockWriteGuard<'_, T> {
            self.0.write().unwrap()
        }

        /// Non-blocking read, `parking_lot`-style: `None` if a writer holds it.
        pub fn try_read(&self) -> Option<RwLockReadGuard<'_, T>> {
            self.0.try_read().ok()
        }
    }
}
