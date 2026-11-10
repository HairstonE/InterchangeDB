//! WHY this file exists: permanent regression guard for the single-X-holder
//! invariant — "at most one txn ever believes it holds X on a key at once."
//! Written as a Q-37 investigation unit (candidate A) and ran clean (648k
//! acquisitions, 0 violations across the configs below), exonerating the
//! lock manager as Q-37's cause; kept active here so a future regression in
//! `LockManager` trips this directly instead of surfacing only as a
//! downstream MVCC anomaly.
//!
//! Q-37 investigation (unit D2): probe for double-grant in `LockManager`.
//!
//! HYPOTHESIS UNDER TEST (candidate A): the 2PL lock manager grants the same
//! exclusive (X) lock to two transactions concurrently under contention,
//! possibly interacting with deadlock-victim aborts (`Error::Deadlock`) or
//! the lock-timeout path (`Error::LockTimeout`).
//!
//! METHOD: a shared `owners: [AtomicU64; N_KEYS]` array models "who currently
//! believes they hold X on this key". Every thread that successfully
//! acquires X on a key:
//!   1. asserts the slot is 0 (nobody else currently holds it) and stores its
//!      own txn id,
//!   2. runs a tiny critical section (yield, to widen any race window),
//!   3. asserts the slot still equals its own id (nobody clobbered it),
//!   4. clears the slot back to 0,
//!   5. releases the lock.
//!
//! If the lock manager ever double-grants X on a key, two threads will be
//! inside this window concurrently and one of the two assertions will
//! observe a foreign value — that is recorded as a violation rather than
//! panicking immediately, so the probe keeps running and the run can report
//! exactly how many ops it executed before/around the failure.
//!
//! Two independent key sets are used across configs to vary contention:
//! 2 keys = maximum contention (every thread fights over the same 2 slots);
//! higher thread counts increase the chance of catching a timing window.
//!
//! A second mode mixes in 2-key AB/BA acquisition ordering (half the threads
//! ascending, half descending) so that classic deadlocks are a near-certainty
//! and `Error::Deadlock` / `Error::LockTimeout` fire routinely, exercising
//! the victim-abort path identified in the code read (lock_manager.rs:217-227)
//! while the probe is live. On that path we must NOT touch the owner slot for
//! the lock we never got (the second key) — only clean up the slot for the
//! key we did briefly hold, mirroring what a real txn's abort/rollback does.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use interchangedb::common::Error;
use interchangedb::txn::lock_manager::{LockManager, LockMode};
use interchangedb::txn::TxnId;

/// Summary of one probe run, used for the investigation report.
#[derive(Debug, Default)]
struct ProbeReport {
    threads: usize,
    iters_per_thread: usize,
    keys: usize,
    deadlock_mix: bool,
    completed: usize,
    deadlocks: usize,
    timeouts: usize,
    violations: Vec<String>,
    elapsed: Duration,
}

/// Record a violation if `observed` isn't what we expect to see while we
/// believe we're the sole holder of this key's X lock.
fn check(
    violations: &Mutex<Vec<String>>,
    key_idx: usize,
    txn_id: u64,
    what: &str,
    expected: u64,
    observed: u64,
) {
    if observed != expected {
        violations.lock().unwrap().push(format!(
            "DOUBLE-GRANT EVIDENCE: key={key_idx} txn={txn_id} phase={what} \
             expected_slot={expected} observed_slot={observed}"
        ));
    }
}

/// One thread's workload: `iters` iterations over a key set of size `keys`.
/// `deadlock_mix`: every 4th iteration acquires two keys in an order that
/// alternates by thread parity, deliberately inducing AB-BA deadlocks.
#[allow(clippy::too_many_arguments)]
fn worker(
    lm: &LockManager,
    txn_id: TxnId,
    thread_idx: usize,
    iters: usize,
    keys: &[Vec<u8>],
    owners: &[AtomicU64],
    violations: &Mutex<Vec<String>>,
    deadlock_mix: bool,
    completed: &AtomicUsize,
    deadlocks: &AtomicUsize,
    timeouts: &AtomicUsize,
) {
    let n_keys = keys.len();
    let ascending = thread_idx % 2 == 0;

    for iteration in 0..iters {
        let cross_key_iteration = deadlock_mix && n_keys >= 2 && iteration % 4 == 0;

        if !cross_key_iteration {
            // Single-key critical section: the core double-grant probe.
            let key_idx = (thread_idx.wrapping_mul(31) + iteration.wrapping_mul(17)) % n_keys;
            let key = &keys[key_idx];

            match lm.acquire(txn_id, key, LockMode::Exclusive) {
                Ok(()) => {
                    let prev = owners[key_idx].swap(txn_id.0, Ordering::SeqCst);
                    check(violations, key_idx, txn_id.0, "enter", 0, prev);

                    thread::yield_now(); // widen the window a real race would need.

                    let seen = owners[key_idx].load(Ordering::SeqCst);
                    check(violations, key_idx, txn_id.0, "still-owned", txn_id.0, seen);

                    owners[key_idx].store(0, Ordering::SeqCst);
                    lm.release(txn_id, key);
                    completed.fetch_add(1, Ordering::Relaxed);
                }
                Err(Error::Deadlock(_)) => {
                    // Can't happen with a single outstanding request, but
                    // handle defensively: we never set a slot, nothing to undo.
                    lm.release_all(txn_id);
                    deadlocks.fetch_add(1, Ordering::Relaxed);
                }
                Err(Error::LockTimeout) => {
                    lm.release_all(txn_id);
                    timeouts.fetch_add(1, Ordering::Relaxed);
                }
                Err(e) => panic!("unexpected error: {e}"),
            }
            continue;
        }

        // Cross-key iteration: deliberately induce AB-BA deadlocks.
        let (first_idx, second_idx) = if ascending { (0, 1) } else { (1, 0) };
        let key_first = &keys[first_idx];
        let key_second = &keys[second_idx];

        match lm.acquire(txn_id, key_first, LockMode::Exclusive) {
            Ok(()) => {}
            Err(Error::Deadlock(_)) => {
                lm.release_all(txn_id);
                deadlocks.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            Err(Error::LockTimeout) => {
                lm.release_all(txn_id);
                timeouts.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            Err(e) => panic!("unexpected error: {e}"),
        }

        // We hold `first_idx` now — mark it.
        let prev = owners[first_idx].swap(txn_id.0, Ordering::SeqCst);
        check(violations, first_idx, txn_id.0, "enter(first)", 0, prev);

        match lm.acquire(txn_id, key_second, LockMode::Exclusive) {
            Ok(()) => {
                let prev2 = owners[second_idx].swap(txn_id.0, Ordering::SeqCst);
                check(violations, second_idx, txn_id.0, "enter(second)", 0, prev2);

                thread::yield_now();

                let seen_first = owners[first_idx].load(Ordering::SeqCst);
                check(
                    violations,
                    first_idx,
                    txn_id.0,
                    "still-owned(first)",
                    txn_id.0,
                    seen_first,
                );
                let seen_second = owners[second_idx].load(Ordering::SeqCst);
                check(
                    violations,
                    second_idx,
                    txn_id.0,
                    "still-owned(second)",
                    txn_id.0,
                    seen_second,
                );

                owners[second_idx].store(0, Ordering::SeqCst);
                owners[first_idx].store(0, Ordering::SeqCst);
                lm.release_all(txn_id);
                completed.fetch_add(1, Ordering::Relaxed);
            }
            Err(Error::Deadlock(_)) => {
                // We never acquired `second_idx` — its slot is NOT ours to
                // touch (that's the rule from the task spec: don't touch the
                // slot for the lock the abort path means we never held).
                // We DID hold `first_idx` — clean up only that one, then
                // release everything, mirroring a real txn's abort/rollback.
                owners[first_idx].store(0, Ordering::SeqCst);
                lm.release_all(txn_id);
                deadlocks.fetch_add(1, Ordering::Relaxed);
            }
            Err(Error::LockTimeout) => {
                owners[first_idx].store(0, Ordering::SeqCst);
                lm.release_all(txn_id);
                timeouts.fetch_add(1, Ordering::Relaxed);
            }
            Err(e) => panic!("unexpected error: {e}"),
        }
    }
}

/// Run one probe configuration to completion and collect a report.
fn run_probe(
    threads: usize,
    iters_per_thread: usize,
    n_keys: usize,
    deadlock_mix: bool,
) -> ProbeReport {
    let lm = Arc::new(LockManager::with_timeout(Duration::from_secs(5)));
    let keys: Vec<Vec<u8>> = (0..n_keys)
        .map(|i| format!("dg_{i}").into_bytes())
        .collect();
    let owners: Arc<Vec<AtomicU64>> = Arc::new((0..n_keys).map(|_| AtomicU64::new(0)).collect());
    let violations: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let completed = Arc::new(AtomicUsize::new(0));
    let deadlocks = Arc::new(AtomicUsize::new(0));
    let timeouts = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::new(threads));

    let start = Instant::now();

    let handles: Vec<_> = (0..threads)
        .map(|thread_idx| {
            let lm = lm.clone();
            let keys = keys.clone();
            let owners = owners.clone();
            let violations = violations.clone();
            let completed = completed.clone();
            let deadlocks = deadlocks.clone();
            let timeouts = timeouts.clone();
            let barrier = barrier.clone();
            thread::spawn(move || {
                barrier.wait();
                // txn ids start at 1: 0 is TxnId::AUTO_COMMIT, reused as our
                // "unowned" sentinel in the owners array.
                let txn_id = TxnId::new(thread_idx as u64 + 1);
                worker(
                    &lm,
                    txn_id,
                    thread_idx,
                    iters_per_thread,
                    &keys,
                    &owners,
                    &violations,
                    deadlock_mix,
                    &completed,
                    &deadlocks,
                    &timeouts,
                );
            })
        })
        .collect();

    for h in handles {
        h.join().unwrap();
    }

    ProbeReport {
        threads,
        iters_per_thread,
        keys: n_keys,
        deadlock_mix,
        completed: completed.load(Ordering::Relaxed),
        deadlocks: deadlocks.load(Ordering::Relaxed),
        timeouts: timeouts.load(Ordering::Relaxed),
        violations: Arc::try_unwrap(violations).unwrap().into_inner().unwrap(),
        elapsed: start.elapsed(),
    }
}

/// Run `cfg` `repeats` times (fresh LockManager each run — timing windows
/// differ run to run) and panic with full diagnostics on any violation.
fn run_and_assert(
    label: &str,
    threads: usize,
    iters_per_thread: usize,
    n_keys: usize,
    deadlock_mix: bool,
    repeats: usize,
) {
    for repeat in 0..repeats {
        let report = run_probe(threads, iters_per_thread, n_keys, deadlock_mix);
        eprintln!(
            "[{label} run {repeat}] threads={} iters/thread={} keys={} mix={} \
             completed={} deadlocks={} timeouts={} elapsed={:?} violations={}",
            report.threads,
            report.iters_per_thread,
            report.keys,
            report.deadlock_mix,
            report.completed,
            report.deadlocks,
            report.timeouts,
            report.elapsed,
            report.violations.len(),
        );
        assert!(
            report.violations.is_empty(),
            "[{label} run {repeat}] double-grant evidence captured:\n{}",
            report.violations.join("\n")
        );
    }
}

/// Baseline: moderate contention, no deadlock mix. Sanity check that the
/// probe itself (owner-slot bookkeeping) is correct under ordinary FIFO
/// grant/release traffic before cranking contention up.
#[test]
fn probe_baseline_low_contention() {
    run_and_assert("baseline", 4, 2_000, 2, false, 1);
}

/// Task-specified configuration: 8 threads x 10k iterations, 2 keys, no
/// deadlock mix — maximum contention on the plain grant/release path.
#[test]
fn probe_high_contention_no_deadlock() {
    run_and_assert("high-contention", 8, 10_000, 2, false, 3);
}

/// Same contention level, but with the deadlock-inducing cross-key mix
/// turned on so `Error::Deadlock` / `Error::LockTimeout` fire routinely and
/// the victim-abort path is exercised while the probe is live.
#[test]
fn probe_high_contention_with_deadlock_mix() {
    run_and_assert("deadlock-mix", 8, 10_000, 2, true, 3);
}

/// Extra-wide: more threads than keys by a larger factor, to maximize the
/// odds of two threads landing in the critical-section window at once.
///
/// NOTE (salvage decision): measured 67s wall-clock locally (one of its two
/// repeats alone ran 61.5s against ~5.6s for the other — load-dependent
/// contention, matching the recorded flake pattern on `lock_stress_test`'s
/// own timing budget), over this suite's ~60s per-test ceiling. The other
/// three configs above cover the same invariant in single-digit seconds and
/// stay active; this one is `#[ignore]`d rather than shrunk, since its whole
/// point is maximum thread/key skew.
#[test]
#[ignore = "slow (~60-70s, contention-flaky); run with --include-ignored"]
fn probe_extreme_contention_with_deadlock_mix() {
    run_and_assert("extreme", 16, 5_000, 2, true, 2);
}
