//! T-4: shuttle model of two concurrent committers, checked by a crash-recovery oracle.
//! Verification path 6 (shuttle model checking) over path 5 (crash recovery).
//!
//! ```sh
//! cargo test --release --features shuttle --test it txn_checkpoint_shuttle -j 2
//! ```
//!
//! ## The seam
//!
//! With cargo feature `shuttle`, the transaction crate and the log crate take
//! their locks, atomics and condition variables from `idb_core::sync` (a shim)
//! instead of `parking_lot` and `std`. Under the feature the shim is shuttle's
//! deterministic scheduler, so thread schedules through the group-commit path
//! (`Wal::sync_to`) and the transaction manager can be enumerated and replayed.
//! Without the feature the shim is the ordinary primitives.
//!
//! ## What the control proves
//!
//! Two tasks run on one WAL-enabled `Database` (NoSync) over a file-backed
//! B+Tree: A begins, puts `KEY_A`, commits; B begins, puts `KEY_B`, commits.
//! After both joined, the data directory is copied (a crash image), the
//! database is dropped normally, and the copy is reopened, which runs
//! recovery. Oracle: both rows are present by point read, and a full scan
//! equals exactly those two rows. A second variant runs a checkpoint after
//! both joined and before the image, with the same oracle. No checkpoint runs
//! beside a writer here: those races are Q-74 and Q-75, unfixed on `main`.
//!
//! A third model covers the seam's timed wait: a lock request that times out
//! while its holder is still held (`LockTimeout`, no deadlock report).
//!
//! The models for Q-75 (commit beside checkpoint, task 128), Q-74 (checkpoint
//! flush beside inserts, task 127) and the open-transaction row (Q-81/Q-73,
//! task 134) live on branch `t4-models-full` until their fixes land, then come
//! back green with no skip machinery.
//!
//! Real file I/O inside a shuttle task is plain code (no yield inside the
//! syscall), so it adds no schedule points: the yield points are the shim's
//! locks and atomics.

use std::path::Path;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::database::Database;
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::storage::FileDiskManager;
use interchangedb::txn::TxnMode;
use interchangedb::wal::SyncMode;

use shuttle::scheduler::RandomScheduler;
use shuttle::sync::Arc;
use shuttle::{Config, Runner};

const KEY_A: &[u8] = b"t4key_a";
const KEY_B: &[u8] = b"t4key_b";
const VALUE_A: &[u8] = b"t4value_a";
const VALUE_B: &[u8] = b"t4value_b";
/// Enough frames that no page is evicted: only an explicit flush writes the page file.
const POOL_FRAMES: usize = 64;
const SCHEDULES: usize = 200;

fn config_with_stack() -> Config {
    let mut config = Config::new();
    // Pages are copied on the stack; shuttle's default stack overflows.
    config.stack_size = 4 * 1024 * 1024;
    config
}

fn open_db(dir: &Path) -> Database<BTreeEngine> {
    let dm = FileDiskManager::open_or_create(dir.join("test.db")).unwrap();
    let engine = BTreeEngine::new(BufferPoolManager::new(POOL_FRAMES, dm)).unwrap();
    Database::open_with_sync_mode(dir, engine, SyncMode::NoSync).unwrap()
}

/// Crash image of a live data directory: a recursive copy of every file
/// except `LOCK`, taken while the database is still open. That copy is
/// exactly what a kill at this instant leaves on disk: the bytes the OS shows
/// for every file (synced and written-but-unsynced alike); pages still only
/// in the buffer pool are in no file. The OS lock dies with a killed process
/// and the copy holds none. The caller may drop the live database afterwards:
/// the drop writes only to the source directory, and the image is a separate
/// directory that was copied before, so it cannot change the image.
fn crash_image(source: &Path) -> tempfile::TempDir {
    fn copy_tree(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            if name == "LOCK" {
                continue;
            }
            if entry.file_type().unwrap().is_dir() {
                copy_tree(&entry.path(), &to.join(&name));
            } else {
                std::fs::copy(entry.path(), to.join(&name)).unwrap();
            }
        }
    }
    let image = tempfile::tempdir().unwrap();
    copy_tree(source, image.path());
    assert!(
        !image.path().join("LOCK").exists(),
        "the crash image must hold no lock file"
    );
    image
}

/// Two concurrent committers, then (optionally) a checkpoint after both
/// joined, then crash image, normal drop, reopen, oracle.
fn two_committers_scenario(checkpoint_after_join: bool) {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(open_db(dir.path()));

    let commit_row = |key: &'static [u8], value: &'static [u8]| {
        let db = db.clone();
        shuttle::thread::spawn(move || {
            let t = db.begin_txn(TxnMode::ReadWrite).unwrap();
            db.txn_put(t, key, value).unwrap();
            db.commit_txn(t).unwrap();
        })
    };
    let task_a = commit_row(KEY_A, VALUE_A);
    let task_b = commit_row(KEY_B, VALUE_B);
    task_a.join().unwrap();
    task_b.join().unwrap();

    if checkpoint_after_join {
        db.checkpoint().unwrap();
    }
    let image = crash_image(dir.path());
    drop(db);

    let reopened = open_db(image.path());
    let reader = reopened.begin_txn(TxnMode::ReadOnly).unwrap();
    assert_eq!(
        reopened.txn_get(reader, KEY_A).unwrap().as_deref(),
        Some(VALUE_A),
        "row A committed before the crash is lost after recovery"
    );
    assert_eq!(
        reopened.txn_get(reader, KEY_B).unwrap().as_deref(),
        Some(VALUE_B),
        "row B committed before the crash is lost after recovery"
    );
    let rows: Vec<_> = reopened.scan(..).map(|row| row.unwrap()).collect();
    assert_eq!(
        rows,
        vec![
            (KEY_A.to_vec(), VALUE_A.to_vec()),
            (KEY_B.to_vec(), VALUE_B.to_vec())
        ],
        "scan after recovery must hold exactly the two committed rows"
    );
}

#[test]
fn control_two_committers_survive_a_crash() {
    let start = std::time::Instant::now();
    let count = Runner::new(RandomScheduler::new(SCHEDULES), config_with_stack())
        .run(|| two_committers_scenario(false));
    eprintln!(
        "txn_checkpoint control: {count} schedules green in {:?}",
        start.elapsed()
    );
}

#[test]
fn control_two_committers_then_checkpoint_survive_a_crash() {
    let start = std::time::Instant::now();
    let count = Runner::new(RandomScheduler::new(SCHEDULES), config_with_stack())
        .run(|| two_committers_scenario(true));
    eprintln!(
        "txn_checkpoint control with checkpoint: {count} schedules green in {:?}",
        start.elapsed()
    );
}

/// Model (a), timeout: the model clock makes the timeout a pure function of
/// the schedule (no wall clock). The parent holds an exclusive lock as txn 1;
/// task B (txn 2) requests it with a timeout; the parent joins B BEFORE
/// releasing. B must return `LockTimeout` in every schedule and the model must
/// not report a deadlock. Then txn 1 releases and txn 3 acquires, which also
/// shows B's timed-out request left no stale queue entry.
fn lock_wait_times_out_scenario() {
    use interchangedb::common::error::Error;
    use interchangedb::txn::lock_manager::{LockManager, LockMode};
    use interchangedb::txn::TxnId;

    let lm = Arc::new(LockManager::with_timeout(std::time::Duration::from_millis(
        5,
    )));
    lm.acquire(TxnId::new(1), b"k", LockMode::Exclusive)
        .unwrap();
    let waiter = {
        let lm = lm.clone();
        shuttle::thread::spawn(move || lm.acquire(TxnId::new(2), b"k", LockMode::Exclusive))
    };
    let result = waiter.join().unwrap();
    assert!(
        matches!(result, Err(Error::LockTimeout)),
        "waiter must time out, got {result:?}"
    );
    lm.release(TxnId::new(1), b"k");
    lm.acquire(TxnId::new(3), b"k", LockMode::Exclusive)
        .unwrap();
}

#[test]
fn lock_wait_times_out_without_deadlock() {
    let start = std::time::Instant::now();
    let count = Runner::new(RandomScheduler::new(SCHEDULES), config_with_stack())
        .run(lock_wait_times_out_scenario);
    eprintln!(
        "lock timeout: {count} schedules green in {:?}",
        start.elapsed()
    );
}

/// Outcome of one execution of model (b).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WaiterOutcome {
    Granted,
    TimedOut,
}

/// Model (b), lock manager: waiter B requests the key held by txn 1 with a
/// short timeout; releaser A releases it only after B has set `requested`
/// (a model flag B sets immediately before its request). The lock manager has
/// no accessor that shows a queued waiter, and product code is not added for
/// a test, so a window remains between the flag and B's queue insert: if A
/// releases inside it, B is granted without waiting. Both outcomes of a wait
/// that did queue are still reached, which the oracle checks on every
/// execution:
/// - B returned Ok: B holds the lock (`holds_exclusive`);
/// - B returned `LockTimeout`: B does NOT hold it and left the queue (txn 3
///   acquires at once, with the same short timeout, so a stale queue entry
///   or a held lock would make it fail).
fn lock_release_races_timeout_scenario(trace: &std::sync::Mutex<Vec<WaiterOutcome>>) {
    use interchangedb::common::error::Error;
    use interchangedb::txn::lock_manager::{LockManager, LockMode};
    use interchangedb::txn::TxnId;
    use shuttle::sync::atomic::{AtomicBool, Ordering};

    let lm = Arc::new(LockManager::with_timeout(std::time::Duration::from_millis(
        5,
    )));
    let requested = Arc::new(AtomicBool::new(false));
    lm.acquire(TxnId::new(1), b"k", LockMode::Exclusive)
        .unwrap();
    let releaser = {
        let (lm, requested) = (lm.clone(), requested.clone());
        shuttle::thread::spawn(move || {
            let mut spins = 0;
            while !requested.load(Ordering::SeqCst) {
                spins += 1;
                assert!(spins < 10_000, "waiter never started");
                shuttle::thread::yield_now();
            }
            lm.release(TxnId::new(1), b"k");
        })
    };
    let waiter = {
        let (lm, requested) = (lm.clone(), requested.clone());
        shuttle::thread::spawn(move || {
            requested.store(true, Ordering::SeqCst);
            lm.acquire(TxnId::new(2), b"k", LockMode::Exclusive)
        })
    };
    releaser.join().unwrap();
    let outcome = match waiter.join().unwrap() {
        Ok(()) => {
            assert!(
                lm.holds_exclusive(TxnId::new(2), b"k"),
                "waiter returned Ok but does not hold the lock"
            );
            lm.release(TxnId::new(2), b"k");
            WaiterOutcome::Granted
        }
        Err(Error::LockTimeout) => {
            assert!(
                !lm.holds_exclusive(TxnId::new(2), b"k"),
                "waiter returned LockTimeout but holds the lock"
            );
            WaiterOutcome::TimedOut
        }
        Err(other) => panic!("unexpected error {other:?}"),
    };
    lm.acquire(TxnId::new(3), b"k", LockMode::Exclusive)
        .expect("a third request must succeed at once: the lock is free and the queue is clean");
    trace.lock().unwrap().push(outcome);
}

/// Run model (b) under the fixed-seed scheduler and return the outcome trace.
fn lock_release_races_timeout_trace(seed: u64) -> Vec<WaiterOutcome> {
    let trace = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let shared = trace.clone();
    Runner::new(
        RandomScheduler::new_from_seed(seed, SCHEDULES),
        config_with_stack(),
    )
    .run(move || lock_release_races_timeout_scenario(&shared));
    let result = trace.lock().unwrap().clone();
    result
}

/// Both outcomes occur, every execution passes the oracle above, and the run
/// is replayable: the same seed gives the same per-execution outcomes, which
/// a wall-clock dependency would break.
#[test]
fn lock_release_races_timeout_both_outcomes_occur() {
    let start = std::time::Instant::now();
    let first = lock_release_races_timeout_trace(7);
    let second = lock_release_races_timeout_trace(7);
    let granted = first
        .iter()
        .filter(|o| **o == WaiterOutcome::Granted)
        .count();
    let timed_out = first.len() - granted;
    eprintln!(
        "lock release vs timeout: {} schedules, granted {granted}, timed out {timed_out}, replay identical {}, in {:?}",
        first.len(),
        first == second,
        start.elapsed()
    );
    assert_eq!(first.len(), SCHEDULES);
    assert_eq!(first, second, "same seed must replay the same outcomes");
    assert!(granted > 0, "no schedule granted B");
    assert!(timed_out > 0, "no schedule timed B out");
}

/// No state survives from one execution to the next, and the clock cannot
/// saturate: many executions on ONE runner, each task making three
/// CONSECUTIVE timed waits with the largest possible timeout. Each wait must
/// see "not yet expired" before it and "expired" after it. (A clock in
/// nanoseconds, or one that accumulated across executions, ran out after a
/// few waits: the next deadline equalled `now()` and no wait happened.) The
/// counter lives outside the closure and must equal the waits made.
#[test]
fn timed_wait_state_does_not_survive_an_execution() {
    use idb_core::sync::{Condvar, Instant, Mutex};
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    const EXECUTIONS: usize = 2_000;
    const WAITS_PER_EXECUTION: usize = 3;
    let waits = std::sync::Arc::new(AtomicUsize::new(0));
    let shared = waits.clone();
    // The clock reading at the start of every execution. A clock that leaked
    // from one execution into the next still passes every wait below (each
    // deadline is one epoch ahead), so the start value itself is compared.
    let starts = std::sync::Arc::new(std::sync::Mutex::new(Vec::with_capacity(EXECUTIONS)));
    let shared_starts = starts.clone();
    let count = Runner::new(RandomScheduler::new(EXECUTIONS), config_with_stack()).run(move || {
        shared_starts.lock().unwrap().push(Instant::now());
        let pair = Arc::new((Mutex::new(()), Condvar::new()));
        for _ in 0..WAITS_PER_EXECUTION {
            let deadline = Instant::now() + std::time::Duration::MAX;
            assert!(
                Instant::now() < deadline,
                "deadline already passed before the wait"
            );
            let mut guard = pair.0.lock();
            pair.1.wait_until(&mut guard, deadline);
            assert!(
                Instant::now() >= deadline,
                "wait returned before the deadline"
            );
            shared.fetch_add(1, Relaxed);
        }
    });
    assert_eq!(count, EXECUTIONS);
    assert_eq!(waits.load(Relaxed), WAITS_PER_EXECUTION * EXECUTIONS);
    let starts = starts.lock().unwrap();
    assert_eq!(starts.len(), EXECUTIONS);
    assert!(
        starts.iter().all(|start| *start == starts[0]),
        "an execution started with the clock of an earlier one"
    );
}

/// Lock manager, two consecutive requests by one task with a huge timeout:
/// B requests k1 (never released: times out through a modeled wait), then
/// k2, which the releaser A frees only after B's first request returned. The
/// SECOND request must be granted DURING a modeled wait in at least one
/// schedule. "During a wait" is read off B's own model clock: its epoch moved
/// across the request, which only a timed wait does (a grant found at once, or
/// a timeout with no wait, leaves it unchanged). A clock that ran out after
/// the first wait gave B a deadline equal to `now()` and timed the second
/// request out with no wait.
#[test]
fn second_lock_request_can_be_granted_during_its_wait() {
    use idb_core::sync::Instant;
    use interchangedb::common::error::Error;
    use interchangedb::txn::lock_manager::{LockManager, LockMode};
    use interchangedb::txn::TxnId;
    use shuttle::sync::atomic::{AtomicBool, Ordering};
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    let granted = std::sync::Arc::new(AtomicUsize::new(0));
    let timed_out = std::sync::Arc::new(AtomicUsize::new(0));
    let (granted_in, timed_out_in) = (granted.clone(), timed_out.clone());
    Runner::new(RandomScheduler::new(SCHEDULES), config_with_stack()).run(move || {
        let lm = Arc::new(LockManager::with_timeout(std::time::Duration::MAX));
        let first_done = Arc::new(AtomicBool::new(false));
        lm.acquire(TxnId::new(1), b"k1", LockMode::Exclusive)
            .unwrap();
        lm.acquire(TxnId::new(1), b"k2", LockMode::Exclusive)
            .unwrap();
        let releaser = {
            let (lm, first_done) = (lm.clone(), first_done.clone());
            shuttle::thread::spawn(move || {
                let mut spins = 0;
                while !first_done.load(Ordering::SeqCst) {
                    spins += 1;
                    assert!(spins < 10_000, "waiter never finished its first request");
                    shuttle::thread::yield_now();
                }
                lm.release(TxnId::new(1), b"k2");
            })
        };
        let waiter = {
            let (lm, first_done) = (lm.clone(), first_done.clone());
            shuttle::thread::spawn(move || {
                let first = lm.acquire(TxnId::new(2), b"k1", LockMode::Exclusive);
                assert!(matches!(first, Err(Error::LockTimeout)), "first: {first:?}");
                first_done.store(true, Ordering::SeqCst);
                let before = Instant::now();
                let second = lm.acquire(TxnId::new(2), b"k2", LockMode::Exclusive);
                (second, Instant::now() > before)
            })
        };
        releaser.join().unwrap();
        match waiter.join().unwrap() {
            (Ok(()), true) => granted_in.fetch_add(1, Relaxed),
            (Ok(()), false) => 0,
            (Err(Error::LockTimeout), _) => timed_out_in.fetch_add(1, Relaxed),
            (Err(other), _) => panic!("unexpected error {other:?}"),
        };
    });
    let (granted, timed_out) = (granted.load(Relaxed), timed_out.load(Relaxed));
    eprintln!("second request: granted during its wait {granted}, timed out {timed_out}");
    assert!(
        granted > 0,
        "the second request was never granted during its wait"
    );
}

/// `Instant::now()` in a model build outside any shuttle execution must not
/// unwind into the caller.
#[test]
fn model_clock_outside_an_execution_does_not_panic() {
    use idb_core::sync::Instant;
    let now = Instant::now();
    assert!(now <= now + std::time::Duration::MAX);
}

/// Model (b), the seam itself: a timed wait must RELEASE the mutex. B waits on
/// a flag with a deadline; A sets the flag under the same mutex. "Set during
/// the wait" means B saw the flag false before `wait_until` and true after it,
/// which is impossible if `wait_until` returned holding the guard (A would
/// stay blocked on the mutex). Counted over the run; must be nonzero.
#[test]
fn timed_wait_releases_the_mutex() {
    use idb_core::sync::{Condvar, Instant, Mutex};
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    let set_during_wait = std::sync::Arc::new(AtomicUsize::new(0));
    let shared = set_during_wait.clone();
    Runner::new(RandomScheduler::new(SCHEDULES), config_with_stack()).run(move || {
        let pair = Arc::new((Mutex::new(false), Condvar::new()));
        let setter = {
            let pair = pair.clone();
            shuttle::thread::spawn(move || {
                *pair.0.lock() = true;
                pair.1.notify_all();
            })
        };
        let mut guard = pair.0.lock();
        if !*guard {
            let deadline = Instant::now() + std::time::Duration::from_millis(5);
            pair.1.wait_until(&mut guard, deadline);
            if *guard {
                shared.fetch_add(1, Relaxed);
            }
        }
        // `wait_for`: a nonzero timeout moves the clock forward; a zero timeout
        // (legal in the model) leaves it unchanged.
        let before = Instant::now();
        pair.1
            .wait_for(&mut guard, std::time::Duration::from_millis(1));
        assert!(
            Instant::now() > before,
            "wait_for did not advance the clock"
        );
        let before = Instant::now();
        pair.1.wait_for(&mut guard, std::time::Duration::ZERO);
        assert!(Instant::now() == before, "a zero wait_for moved the clock");
        drop(guard);
        setter.join().unwrap();
    });
    let count = set_during_wait.load(Relaxed);
    eprintln!("timed wait: flag set during the wait in {count} schedules");
    assert!(
        count > 0,
        "no schedule ran the setter during the timed wait"
    );
}
