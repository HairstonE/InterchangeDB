//! Q-39 regression guard: committed-write shadowing via begin_ts-ordered
//! version keys; see ISSUES.md Q-39.
//!
//! Ported from D3's original Q-37 investigation unit (this file predates the
//! Q-39 root-cause and was written to chase a different symptom — committed
//! writes vanishing under concurrency). The probe itself turned out to be the
//! correct minimal repro for Q-39, not Q-37: Q-39 is a begin_ts-vs-commit-order
//! inversion in the MVCC version key (`TxnEngine::put`/`delete` used to stamp
//! `begin_ts`; a later-committed writer with an earlier `begin_ts` sorted
//! *behind* an earlier-committed writer and was permanently shadowed). The fix
//! (`TransactionManager::next_write_ts`, stamped at write time under the
//! X-lock) makes this file's smoke test below pass; Q-37 (the B-tree-specific
//! SI conflict-check escape) remains open and separate — see its own entry.
//!
//! INVESTIGATION-TURNED-REGRESSION-TEST. `q39_smoke` runs on every `cargo
//! test` as the fast canary; `q37_shrink_protocol` keeps the full shrink
//! ladder available on demand (`--ignored`) for re-deriving the fail-rate
//! table if either bug ever regresses.
//!
//! The invariant under test: every ATOMIC APPEND that commits successfully
//! must have its element present in the key's final list once every thread
//! has quiesced. "Atomic" here means the X-lock is acquired BEFORE the read
//! (see `append_atomic` below) — i.e. textbook lock-based read-modify-write.
//! If a logged-committed element goes missing, a committed write was lost.
//! We also track the inverse (a ghost element with no logged committer) —
//! that would indicate an aborted/uncommitted write leaking into the final
//! state.
//!
//! Setup mirrors the Elle harness (`docs/plan-elle.md`, E2 workload runner):
//! `BTreeEngine` + `MemoryDiskManager`, `SyncMode::NoSync` (durability is not
//! the subject — isolation is), list-append values encoded as comma-separated
//! i64s.
//!
//! MEASURED DEVIATION from the brief's suggested starting point (5x500
//! over 2 keys): at that scale the per-key value (every element appended so
//! far, comma-joined) grows past what a single B-tree leaf page can hold
//! and trips the unrelated, already-known Q-36 panic
//! (`range end index 4115 out of range for slice of length 4096` at
//! `page_layout.rs:451`) before quiescence is ever reached — and because the
//! panic happens while a worker thread holds that key's X-lock forever, every
//! other thread queued on the same key times out one by one, which is why
//! that single run took ~37 minutes instead of crashing fast. Confirmed by
//! running the original config once (see investigation notes). All configs
//! below cap total appends per key low enough to stay well under the page
//! budget, so the bug under test (Q-39) isn't masked by the bug already on
//! file (Q-36).

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;

use tempfile::TempDir;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::common::{Error, Result};
use interchangedb::database::Database;
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::storage::{MemoryDiskManager, StorageEngine};
use interchangedb::txn::isolation::IsolationPolicy;
use interchangedb::txn::TxnMode;
use interchangedb::wal::SyncMode;

// ---------------------------------------------------------------------------
// Helpers (mirrors elle_history_test.rs's fresh_db/elle_key/encode/decode)
// ---------------------------------------------------------------------------

/// Fresh in-memory, NoSync database under the given isolation policy.
/// `TempDir` is returned only to keep the WAL directory alive — the storage
/// engine itself never touches disk.
fn fresh_db(policy: Arc<dyn IsolationPolicy>) -> (Database<BTreeEngine>, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let dm = MemoryDiskManager::new();
    let bpm = BufferPoolManager::new(1000, dm);
    let engine = BTreeEngine::new(bpm).unwrap();
    let db =
        Database::open_with_isolation_and_sync_mode(dir.path(), engine, policy, SyncMode::NoSync)
            .unwrap();
    (db, dir)
}

/// Hot key `i` (`k0`, `k1`, ...) — small keyspace so threads collide.
fn elle_key(i: usize) -> Vec<u8> {
    format!("k{i}").into_bytes()
}

/// list-append value encoding: comma-separated i64s, `""` for empty/missing.
fn encode(list: &[i64]) -> Vec<u8> {
    list.iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",")
        .into_bytes()
}

fn decode(bytes: &[u8]) -> Vec<i64> {
    if bytes.is_empty() {
        return Vec::new();
    }
    std::str::from_utf8(bytes)
        .expect("value is always ASCII digits/commas written by encode()")
        .split(',')
        .map(|s| s.parse().expect("encode() never emits a non-integer field"))
        .collect()
}

/// Lock-held atomic append: acquire the X-lock on `key` BEFORE reading it,
/// then read-modify-write-commit. This is the exact pattern Elle's
/// list-append model assumes is atomic — if locking + MVCC visibility are
/// correct, two threads can never interleave their get/put on the same key.
///
/// On any failure the txn is aborted and the error is returned so the
/// caller can distinguish an expected concurrency abort (WriteConflict /
/// LockTimeout / Deadlock) from a real bug.
fn append_atomic(db: &Database<BTreeEngine>, key: &[u8], elem: i64) -> Result<()> {
    let txn_id = db.begin_txn(TxnMode::ReadWrite)?;
    let outcome = (|| -> Result<()> {
        let handle = db.txn_engine_handle(txn_id)?;
        handle.lock_for_write(key)?; // X-lock BEFORE the read.
        let current = handle.get(key)?;
        let mut list = decode(current.as_deref().unwrap_or(&[]));
        list.push(elem);
        handle.put(key, &encode(&list))?;
        db.commit_txn(txn_id)
    })();
    if outcome.is_err() {
        let _ = db.txn_abort(txn_id);
    }
    outcome
}

// ---------------------------------------------------------------------------
// Workload: T threads x K atomic appends each, over `num_keys` hot keys.
// ---------------------------------------------------------------------------

/// One successfully committed append, as logged by the writing thread.
#[derive(Clone, Copy, Debug)]
struct CommitRecord {
    thread_id: usize,
    txn_index: usize,
    key_idx: usize,
    elem: i64,
    /// Position in a global commit-order counter, assigned immediately after
    /// `commit_txn` returns `Ok`. Approximate real-time order across
    /// threads (there's a small window between the DB's internal commit
    /// and this counter bump) but exact relative to each thread's own
    /// sequence of commits — good enough to characterize "who clobbered
    /// whom".
    commit_seq: u64,
}

struct ProbeResult {
    keys: Vec<Vec<u8>>,
    committed: Vec<CommitRecord>,
    finals: Vec<Vec<i64>>,
    /// Logged as committed but absent from the key's final list — a lost write.
    missing: Vec<CommitRecord>,
    /// Present in the final list but never logged as committed — a ghost write.
    ghosts: Vec<(usize, i64)>,
}

fn run_probe(
    threads: usize,
    txns_per_thread: usize,
    num_keys: usize,
    policy: &dyn Fn() -> Arc<dyn IsolationPolicy>,
) -> ProbeResult {
    let (db, _dir) = fresh_db(policy());
    let db = Arc::new(db);
    let elem_counter = Arc::new(AtomicI64::new(0));
    let commit_seq = Arc::new(AtomicU64::new(0));
    let keys: Vec<Vec<u8>> = (0..num_keys).map(elle_key).collect();

    let worker_handles: Vec<_> = (0..threads)
        .map(|t| {
            let db = Arc::clone(&db);
            let elem_counter = Arc::clone(&elem_counter);
            let commit_seq = Arc::clone(&commit_seq);
            let keys = keys.clone();
            thread::spawn(move || {
                let mut log = Vec::with_capacity(txns_per_thread);
                for i in 0..txns_per_thread {
                    // Round-robin key assignment, offset per thread so threads
                    // don't all hammer key 0 first — spreads contention like
                    // the storm workload while staying deterministic.
                    let key_idx = (t + i) % keys.len();
                    let elem = elem_counter.fetch_add(1, Ordering::SeqCst);
                    match append_atomic(&db, &keys[key_idx], elem) {
                        Ok(()) => {
                            let seq = commit_seq.fetch_add(1, Ordering::SeqCst);
                            log.push(CommitRecord {
                                thread_id: t,
                                txn_index: i,
                                key_idx,
                                elem,
                                commit_seq: seq,
                            });
                        }
                        Err(Error::WriteConflict { .. })
                        | Err(Error::LockTimeout)
                        | Err(Error::Deadlock(_)) => {
                            // Expected concurrency abort — record nothing.
                        }
                        Err(e) => panic!("thread {t} txn {i}: unexpected error {e:?}"),
                    }
                }
                log
            })
        })
        .collect();

    let mut committed: Vec<CommitRecord> = worker_handles
        .into_iter()
        .flat_map(|h| h.join().expect("worker thread panicked"))
        .collect();
    committed.sort_by_key(|r| r.commit_seq);

    // Quiescence: all threads joined, so these direct (auto-commit) reads
    // race nothing.
    let finals: Vec<Vec<i64>> = keys
        .iter()
        .map(|k| decode(&db.get(k).unwrap().unwrap_or_default()))
        .collect();

    let mut missing = Vec::new();
    for rec in &committed {
        if !finals[rec.key_idx].contains(&rec.elem) {
            missing.push(*rec);
        }
    }

    let mut ghosts = Vec::new();
    for (key_idx, list) in finals.iter().enumerate() {
        for &elem in list {
            if !committed
                .iter()
                .any(|r| r.key_idx == key_idx && r.elem == elem)
            {
                ghosts.push((key_idx, elem));
            }
        }
    }

    ProbeResult {
        keys,
        committed,
        finals,
        missing,
        ghosts,
    }
}

/// Forensics for a failing run: which element(s) vanished, who wrote them,
/// the final list, and the neighbors in commit order on the same key.
fn print_forensics(result: &ProbeResult) {
    eprintln!(
        "=== forensics: {} missing, {} ghosts, {} total committed ===",
        result.missing.len(),
        result.ghosts.len(),
        result.committed.len()
    );
    for rec in &result.missing {
        let key_name = String::from_utf8_lossy(&result.keys[rec.key_idx]).into_owned();
        eprintln!(
            "MISSING elem={} key={key_name} written_by=thread#{} local_txn#{} commit_seq={}",
            rec.elem, rec.thread_id, rec.txn_index, rec.commit_seq
        );
        let same_key: Vec<&CommitRecord> = result
            .committed
            .iter()
            .filter(|r| r.key_idx == rec.key_idx)
            .collect();
        let pos = same_key
            .iter()
            .position(|r| r.commit_seq == rec.commit_seq)
            .expect("missing record was drawn from `committed`");
        let lo = pos.saturating_sub(3);
        let hi = (pos + 4).min(same_key.len());
        eprintln!(
            "  neighbors in commit order [{lo}..{hi}): {:?}",
            &same_key[lo..hi]
        );
    }
    for (key_idx, list) in result.finals.iter().enumerate() {
        eprintln!(
            "final[{}] ({}) = {:?}",
            key_idx,
            String::from_utf8_lossy(&result.keys[key_idx]),
            list
        );
    }
    if !result.ghosts.is_empty() {
        eprintln!(
            "GHOSTS (present, never logged committed): {:?}",
            result.ghosts
        );
    }
}

/// Run one config `n_runs` times, counting runs with any lost/ghost write.
/// Prints a one-line rate summary and, for the first failing run, full
/// forensics. Returns the fail count.
fn sweep_config(
    label: &str,
    threads: usize,
    txns_per_thread: usize,
    num_keys: usize,
    n_runs: usize,
    policy: &dyn Fn() -> Arc<dyn IsolationPolicy>,
) -> usize {
    let mut fail_count = 0;
    let mut printed_forensics = false;
    for run in 0..n_runs {
        let result = run_probe(threads, txns_per_thread, num_keys, policy);
        let failed = !result.missing.is_empty() || !result.ghosts.is_empty();
        if failed {
            fail_count += 1;
            if !printed_forensics {
                eprintln!("--- {label} first failure on run {run} ---");
                print_forensics(&result);
                printed_forensics = true;
            }
        }
    }
    eprintln!(
        "[{label}] T={threads} K={txns_per_thread} keys={num_keys}: {fail_count}/{n_runs} runs had a lost or ghost write"
    );
    fail_count
}

// ---------------------------------------------------------------------------
// Fast smoke test — always on, catches a Q-39 regression in normal CI.
// ---------------------------------------------------------------------------

/// Q-39 regression guard: 2 threads x 4 txns x 2 keys under ReadCommitted,
/// 50 runs. ReadCommitted (not SI) because SI's first-committer-wins
/// structurally masks Q-39 by aborting the shadowed writer instead of
/// shadowing its committed value — RC has no such abort, so a begin_ts/
/// commit-order inversion on a key is exactly what used to go missing here.
/// This is the smallest config confirmed (via the shrink ladder below) to
/// reproduce the bug reliably pre-fix; it must be 0/50 post-fix.
#[test]
fn q39_smoke() {
    let rc = || Arc::new(interchangedb::txn::isolation::ReadCommitted) as Arc<dyn IsolationPolicy>;
    let fails = sweep_config("q39_smoke", 2, 4, 2, 50, &rc);
    assert_eq!(fails, 0, "Q-39 regressed: lost or ghost write under RC");
}

/// Shrink ladder, largest to smallest. Values chosen to stay well under the
/// Q-36 page-overflow threshold (see module doc).
///
/// MEASURED (not estimated): under MVCC, every commit to a key writes a
/// brand-new (key, timestamp) version — none are garbage-collected during
/// this short run — so the bytes resident on a key's leaf page are the SUM
/// of every version's list-so-far, not just the final list. That sum grows
/// ~quadratically in the per-key append count. 150 appends to one key
/// (5x60 over 2 keys, i.e. 75/key — still inside the originally-suggested
/// scale) was enough to overflow a page in well under a second. The ladder
/// below caps per-key append count at <=20 (5x8 over 2 keys), confirmed
/// panic-free empirically before trusting any fail-rate numbers from it.
const LADDER: &[(usize, usize, usize)] = &[
    (5, 8, 2),
    (4, 5, 2),
    (3, 4, 2),
    (2, 4, 2),
    (2, 4, 1),
    (2, 2, 1),
    (2, 1, 1),
];

const N_RUNS: usize = 200;

/// Runs the full shrink protocol (both isolation levels, every ladder step)
/// in one test so compiling/linking happens once. Never asserts mid-sweep —
/// a panic would cut the ladder short and we want the whole fail-rate table
/// plus the smallest failing config, whichever levels reproduce it.
///
/// Run with:
///   cargo test --test it q37_lost_write_probe::q37_shrink_protocol -- --ignored --nocapture
#[test]
#[ignore]
fn q37_shrink_protocol() {
    let si =
        || Arc::new(interchangedb::txn::isolation::SnapshotIsolation) as Arc<dyn IsolationPolicy>;
    let rc = || Arc::new(interchangedb::txn::isolation::ReadCommitted) as Arc<dyn IsolationPolicy>;

    eprintln!("\n### SnapshotIsolation ###");
    let mut si_results = Vec::new();
    for &(t, k, keys) in LADDER {
        let label = format!("si_{t}x{k}x{keys}");
        let fails = sweep_config(&label, t, k, keys, N_RUNS, &si);
        si_results.push((t, k, keys, fails));
    }

    eprintln!("\n### ReadCommitted ###");
    let mut rc_results = Vec::new();
    for &(t, k, keys) in LADDER {
        let label = format!("rc_{t}x{k}x{keys}");
        let fails = sweep_config(&label, t, k, keys, N_RUNS, &rc);
        rc_results.push((t, k, keys, fails));
    }

    eprintln!("\n### SUMMARY (fails/{N_RUNS}) ###");
    eprintln!("config            SI      RC");
    for ((t, k, keys, si_fails), (_, _, _, rc_fails)) in si_results.iter().zip(rc_results.iter()) {
        eprintln!("{t}x{k}x{keys:<6} {si_fails:>3}/{N_RUNS}  {rc_fails:>3}/{N_RUNS}");
    }

    let smallest_si = si_results.iter().filter(|&&(_, _, _, f)| f > 0).next_back();
    let smallest_rc = rc_results.iter().filter(|&&(_, _, _, f)| f > 0).next_back();
    eprintln!("smallest failing config under SI: {smallest_si:?}");
    eprintln!("smallest failing config under RC: {smallest_rc:?}");
}
