//! WHY this file exists: guards Q-37 — a B-tree-specific SI
//! conflict-check escape where `check_write`'s pre-insert version scan could
//! miss or leak entries during concurrent split/merge/redistribute churn.
//! This probe found and quantified it directly against raw `BTreeEngine`
//! (no txn/MVCC layer): ~75k misses/leaks over ~427k checks across the
//! sweep below, before the fix. Q-37 is now fixed — `BTreeScanIterator`'s
//! guard-free chain walk hardening (`engines/btree/iterator.rs`'s module
//! doc) plus the residual steal-from-right ban in `rebalance_leaf_ctx`
//! (`engines/btree/tree.rs`) — and all 12 tests below are permanent
//! regression guards: every config must report 0 misses and 0 leaks.
//!
//! Q-37 unit D5: raw BTree-level probe for a concurrent scan-freshness miss.
//!
//! ## Hypothesis under test
//!
//! Q-37 is a B-tree-only SI anomaly: under concurrent SI storms, two
//! overlapping transactions both commit writes to one key even though SI's
//! first-committer-wins rule (`check_write` in
//! `crates/idb-txn/src/txn/engine.rs`) is supposed to make the second writer
//! see the first's already-inserted version and abort. `check_write` scans
//! the key's full MVCC version range (`mvcc::encode_mvcc_key_start`/`_end`)
//! *before* performing its own insert. Every prior probe used stable,
//! pre-existing sentinel keys; this probe instead races the scan against
//! versions inserted **milliseconds earlier by other concurrently-racing
//! threads**, with constant leaf splits/merges churning the same region of
//! the tree — the one combination not yet tested.
//!
//! ## Design
//!
//! Raw `BTreeEngine` only (no txn/lock/WAL layer) — isolates the B-tree
//! itself as the suspect. Keys are MVCC-encoded exactly as the real system
//! encodes them (`mvcc::encode_mvcc_key`, user_key || inverted_ts), so
//! versions of one user key cluster together on disk exactly as they do in
//! production, and the scan bounds are the literal
//! `encode_mvcc_key_start`/`_end` functions `check_write`/`mvcc_get` call.
//!
//! Each run drives a small pool of user keys (2-8) through concurrent
//! threads with small node sizes (`LEAF_MAX`/`INTERNAL_MAX` = 4), forcing a
//! split or merge roughly every 4 inserts/deletes in the hot region. Three
//! variants, all exercised together in every run:
//!
//! - **(a) read-your-own-write**: a writer thread scans the key's version
//!   range immediately after its own insert returns, and asserts (1) the
//!   version it just inserted appears, and (2) every version it previously
//!   inserted for that key (and hasn't itself deleted) still appears.
//! - **(b) cross-thread freshness** (the actual Q-37 shape): each writer is
//!   paired with a dedicated "prober" thread via an `mpsc` channel. The
//!   writer sends `(key, ts)` the instant its insert returns; the channel's
//!   send/recv is a real synchronizes-with edge, so the prober's scan is
//!   guaranteed to start strictly after the writer's insert physically
//!   completed. The prober asserts that version is visible.
//! - **(c) deletes mixed in**: each writer keeps only its last
//!   `SELF_HISTORY_CAP` versions per key live, physically deleting older
//!   ones — bounds cluster growth for long runs and adds merge/redistribute
//!   churn on top of split churn.
//!
//! ## Q-45 (2026-11-14): the delete-vs-probe confound, and why it was NOT a bug
//!
//! The `_del` configs appeared to lose writes under CPU oversubscription
//! (thousands of cross_thread misses) and were briefly tracked as Q-45, a
//! critical data-loss bug. It was a measurement artifact. The cross_thread
//! prober lags the writer badly under load (unbounded channel + a full scan
//! per message); the writer races far ahead, inserts >`SELF_HISTORY_CAP`
//! more versions, and legitimately cap-deletes (variant (c)) the very
//! version still sitting unprocessed in the prober's queue. When the
//! backlogged prober finally scans, that version is correctly *gone* —
//! deleted, not lost. Proven by two lag-immune signals staying at zero
//! under full load while the phantom misses numbered in the thousands: the
//! own_write check (a thread reading back its own just-inserted version)
//! and own_history (re-verifying its own still-live versions). The fix: the
//! cross_thread prober excludes any absence whose version is in the shared
//! `deleted` set (see `run_probe`). The B-tree was never at fault; shuttle
//! model-checking of ~1.5M schedules and full static analysis both found it
//! correct, consistent with this conclusion.
//!
//! Configs are separate `#[test]` functions (not one mega-sweep) so each
//! stays comfortably inside a sane wall-clock budget and a slow/failing
//! config can't block the rest from reporting.
//!
//! ## Pre-fix finding (historical — see each test's forensics on a
//! regression)
//!
//! The very first config run surfaced something *before* any same-key
//! freshness miss was ever observed: a bounded scan over one user key's
//! MVCC version range returned an entry decoded as a **different**
//! (lexicographically adjacent) user key — i.e. the scan did not honor its
//! own `[start, end]` bounds under concurrent insert-driven splits. That was
//! recorded as a `Leak`, distinct from a `Miss` (an expected version simply
//! absent). The leak was the more direct confirmation of the Q-37
//! hypothesis: a bounded scan returning data from *outside* its range
//! during a concurrent split could equally plausibly drop data that was
//! *inside* its range — exactly the failure mode `check_write` needs to
//! avoid first-committer-wins. Both modes are now closed (see the WHY note
//! at the top of this file); a nonzero count on any config below is a real
//! regression, not an expected finding.

use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::storage::MemoryDiskManager;
use interchangedb::txn::mvcc::{
    decode_mvcc_key, decode_mvcc_value, encode_mvcc_key, encode_mvcc_key_end,
    encode_mvcc_key_start, encode_mvcc_value, MvccValue,
};
use interchangedb::txn::{Timestamp, TxnId};
use interchangedb::{BTreeEngine, StorageEngine};

// ---------------------------------------------------------------------------
// Tree shape — small enough that splits/merges happen constantly in a
// cluster of a few dozen versions.
// ---------------------------------------------------------------------------

const LEAF_MAX: u16 = 4;
const INTERNAL_MAX: u16 = 4;

/// How many of its own live versions per key a writer keeps before deleting
/// the oldest (variant (c)). Bounds cluster size for long runs.
const SELF_HISTORY_CAP: usize = 20;

/// Shared set of `(user_key, ts)` versions a writer has cap-deleted, so a
/// lagging cross_thread prober can tell a legitimate delete from a loss.
type DeletedVersions = Arc<Mutex<std::collections::HashSet<(Vec<u8>, u64)>>>;

/// Cap on full forensic records kept per run — once hit, occurrences still
/// count (via the atomic totals returned in `RunTotals`) but stop
/// cloning/storing `Vec<u8>` data, so a systemic (not rare) bug can't turn
/// the probe itself into the slow part.
const MAX_RECORDED_PER_RUN: usize = 25;

fn fresh_engine() -> BTreeEngine {
    let dm = MemoryDiskManager::new();
    let bpm = BufferPoolManager::new(2048, dm);
    BTreeEngine::with_sizes(bpm, LEAF_MAX, INTERNAL_MAX, 0).unwrap()
}

/// Insert one fresh MVCC version of `user_key`, encoded exactly as
/// `TxnEngine::put` encodes it.
fn insert_version(engine: &BTreeEngine, user_key: &[u8], ts: u64, txn: u64) {
    let key = encode_mvcc_key(user_key, Timestamp(ts));
    let val = encode_mvcc_value(&MvccValue::Value {
        txn_id: TxnId(txn),
        data: ts.to_le_bytes().to_vec(),
    });
    engine.put(&key, &val).unwrap();
}

/// Physically delete one version (variant (c) — merge/redistribute churn).
fn delete_version(engine: &BTreeEngine, user_key: &[u8], ts: u64) {
    let key = encode_mvcc_key(user_key, Timestamp(ts));
    engine.delete(&key).unwrap();
}

// ---------------------------------------------------------------------------
// Forensics
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Miss {
    config: String,
    variant: &'static str,
    thread: usize,
    user_key: Vec<u8>,
    missing_ts: u64,
    found: Vec<u64>,
    op_index: u64,
}

impl std::fmt::Display for Miss {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "[{} / {}] thread={} key={:?} op={} missing_ts={} found.len()={}",
            self.config,
            self.variant,
            self.thread,
            self.user_key,
            self.op_index,
            self.missing_ts,
            self.found.len()
        )
    }
}

/// A scan returned an entry outside its requested user-key range — the scan
/// leaked into (or never left) a neighboring key's bucket.
#[derive(Debug, Clone)]
struct Leak {
    config: String,
    variant: &'static str,
    thread: usize,
    op_index: u64,
    requested_key: Vec<u8>,
    leaked_key: Vec<u8>,
    leaked_ts: u64,
}

impl std::fmt::Display for Leak {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "[{} / {}] thread={} op={} requested_key={:?} LEAKED entry key={:?} ts={}",
            self.config,
            self.variant,
            self.thread,
            self.op_index,
            self.requested_key,
            self.leaked_key,
            self.leaked_ts
        )
    }
}

/// Shared forensics sink for one run. Cheap on the hot path (one atomic
/// increment per event); the `Vec` samples are capped so a systemic (not
/// rare) bug can't make recording itself the bottleneck.
#[derive(Debug)]
struct Forensics {
    checks: AtomicU64,
    miss_count: AtomicU64,
    leak_count: AtomicU64,
    misses: Mutex<Vec<Miss>>,
    leaks: Mutex<Vec<Leak>>,
}

impl Forensics {
    fn new() -> Self {
        Self {
            checks: AtomicU64::new(0),
            miss_count: AtomicU64::new(0),
            leak_count: AtomicU64::new(0),
            misses: Mutex::new(Vec::new()),
            leaks: Mutex::new(Vec::new()),
        }
    }

    fn record_leak(&self, leak: Leak) {
        self.leak_count.fetch_add(1, Ordering::Relaxed);
        let mut g = self.leaks.lock().unwrap();
        if g.len() < MAX_RECORDED_PER_RUN {
            g.push(leak);
        }
    }

    fn record_miss(&self, miss: Miss) {
        self.miss_count.fetch_add(1, Ordering::Relaxed);
        let mut g = self.misses.lock().unwrap();
        if g.len() < MAX_RECORDED_PER_RUN {
            g.push(miss);
        }
    }
}

struct RunTotals {
    checks: u64,
    miss_count: u64,
    leak_count: u64,
    misses: Vec<Miss>,
    leaks: Vec<Leak>,
}

/// Scan context, carried only for forensics labeling on a miss/leak.
struct ScanCtx<'a> {
    config: &'a str,
    variant: &'static str,
    thread: usize,
    op_index: u64,
}

/// Scan every physically-present version of `user_key` — the exact bounds
/// `check_write`/`mvcc_get` use. Returns the `ts` of every version found
/// *for `user_key` itself*.
///
/// The start/end bounds are pinned to this exact length-prefix + user_key,
/// so every hit should decode back to the same user key — the range cannot
/// overlap a neighboring key's bucket if the scan honors its bounds. A
/// mismatch is recorded as a `Leak` rather than panicking, so one
/// occurrence doesn't abort the run.
fn scan_versions(
    engine: &BTreeEngine,
    user_key: &[u8],
    forensics: &Forensics,
    ctx: ScanCtx,
) -> Vec<u64> {
    let start = encode_mvcc_key_start(user_key);
    let end = encode_mvcc_key_end(user_key);
    let mut found = Vec::new();
    for result in engine.scan(start..=end) {
        let (encoded_key, encoded_value) = result.expect("scan I/O error");
        let (found_key, version_ts) = decode_mvcc_key(&encoded_key).expect("mvcc key decode");
        decode_mvcc_value(&encoded_value).expect("mvcc value decode");
        if found_key == user_key {
            found.push(version_ts.0);
        } else {
            forensics.record_leak(Leak {
                config: ctx.config.to_string(),
                variant: ctx.variant,
                thread: ctx.thread,
                op_index: ctx.op_index,
                requested_key: user_key.to_vec(),
                leaked_key: found_key,
                leaked_ts: version_ts.0,
            });
        }
    }
    found
}

// ---------------------------------------------------------------------------
// One run
// ---------------------------------------------------------------------------

/// Wall-clock bound on one `run_probe` call (see the watchdog inside).
const RUN_TIME_LIMIT: Duration = Duration::from_secs(600);

/// Run one probe: `num_threads` writer/prober pairs hammering `num_keys`
/// user keys with `ops_per_thread` inserts each. `mix_deletes` enables
/// variant (c).
fn run_probe(
    config: &str,
    num_threads: usize,
    num_keys: usize,
    ops_per_thread: u64,
    mix_deletes: bool,
) -> RunTotals {
    let engine = Arc::new(fresh_engine());
    let ts_counter = Arc::new(AtomicU64::new(1));
    let forensics = Arc::new(Forensics::new());

    // Versions legitimately cap-deleted by their owning writer (variant
    // (c)). The cross_thread prober lags the writer under load (unbounded
    // channel + a full scan per message); by the time it checks a version,
    // the writer may have raced >SELF_HISTORY_CAP ops ahead and deleted it.
    // A since-deleted version is *absent*, not *lost* — so a cross_thread
    // "miss" whose ts is in this set is a measurement confound and must not
    // count. Without this the probe reports thousands of phantom misses
    // under CPU oversubscription (the Q-45 false alarm, 2026-11-14). The
    // lag-immune own_write/own_history checks below need no such guard —
    // they run on the writer's own thread and `history` already drops
    // self-deleted versions.
    let deleted: DeletedVersions = Arc::new(Mutex::new(std::collections::HashSet::new()));
    // Diagnostic only: how many cross_thread checks hit a since-deleted
    // version (correctly not counted as misses).
    let confound_count = Arc::new(AtomicU64::new(0));

    let keys: Vec<Vec<u8>> = (0..num_keys)
        .map(|i| format!("q37k{:02}", i).into_bytes())
        .collect();

    let mut writer_handles = Vec::with_capacity(num_threads);
    let mut prober_handles = Vec::with_capacity(num_threads);

    for thread_idx in 0..num_threads {
        // Variant (b): a dedicated channel pairs this writer with its own
        // prober thread. The prober only ever races *this* writer, so its
        // scan reliably lands "immediately after" that writer's insert —
        // the exact cross-thread freshness shape in the Q-37 writeup.
        let (tx, rx) = mpsc::channel::<(Vec<u8>, u64)>();

        {
            let engine = engine.clone();
            let forensics = forensics.clone();
            let config = config.to_string();
            let deleted = deleted.clone();
            let confound_count = confound_count.clone();
            prober_handles.push(thread::spawn(move || {
                let mut op_index = 0u64;
                while let Ok((key, ts)) = rx.recv() {
                    let found = scan_versions(
                        &engine,
                        &key,
                        &forensics,
                        ScanCtx {
                            config: &config,
                            variant: "cross_thread",
                            thread: thread_idx,
                            op_index,
                        },
                    );
                    forensics.checks.fetch_add(1, Ordering::Relaxed);
                    if !found.contains(&ts) {
                        // The writer records a version in `deleted` BEFORE
                        // physically removing it, so if the delete is what
                        // made `ts` absent, it is already in the set by the
                        // time this scan observes the absence — a confound,
                        // not a lost write. Only an absence with no matching
                        // delete is a genuine miss.
                        let was_deleted = deleted.lock().unwrap().contains(&(key.clone(), ts));
                        if was_deleted {
                            confound_count.fetch_add(1, Ordering::Relaxed);
                        } else {
                            forensics.record_miss(Miss {
                                config: config.clone(),
                                variant: "cross_thread",
                                thread: thread_idx,
                                user_key: key.clone(),
                                missing_ts: ts,
                                found,
                                op_index,
                            });
                        }
                    }
                    op_index += 1;
                }
            }));
        }

        let engine = engine.clone();
        let ts_counter = ts_counter.clone();
        let forensics = forensics.clone();
        let keys = keys.clone();
        let config = config.to_string();
        let deleted = deleted.clone();
        writer_handles.push(thread::spawn(move || {
            // This thread's own live (not-yet-self-deleted) versions per key.
            let mut own_history: HashMap<Vec<u8>, Vec<u64>> = HashMap::new();

            for op_index in 0..ops_per_thread {
                let key = keys[(op_index as usize) % num_keys].clone();
                let ts = ts_counter.fetch_add(1, Ordering::Relaxed);

                insert_version(&engine, &key, ts, thread_idx as u64);

                // Variant (b): signal the prober the instant the insert
                // returns — before doing any more work on this thread.
                let _ = tx.send((key.clone(), ts));

                let history = own_history.entry(key.clone()).or_default();
                history.push(ts);

                // Variant (c): bound cluster growth by deleting this
                // thread's oldest own version for this key once the cap is
                // exceeded — forces leaf merges/redistributes on top of the
                // split churn from inserts.
                if mix_deletes && history.len() > SELF_HISTORY_CAP {
                    let oldest = history.remove(0);
                    // Record as deleted BEFORE physically removing it, so a
                    // concurrent prober observing the absence sees the delete
                    // record too and classifies it as a confound, not a loss.
                    deleted.lock().unwrap().insert((key.clone(), oldest));
                    delete_version(&engine, &key, oldest);
                }

                // Variant (a): read-your-own-write, right after the insert
                // (and optional self-delete) — mirrors check_write's own
                // scan-after-the-fact-of-a-write pattern on the same thread.
                let found = scan_versions(
                    &engine,
                    &key,
                    &forensics,
                    ScanCtx {
                        config: &config,
                        variant: "own_write",
                        thread: thread_idx,
                        op_index,
                    },
                );
                forensics.checks.fetch_add(1, Ordering::Relaxed);

                if !found.contains(&ts) {
                    // Lag-immune: same thread, checked right after insert;
                    // `ts` is just-inserted and never a self-delete target,
                    // so a miss here is a genuine lost write.
                    forensics.record_miss(Miss {
                        config: config.clone(),
                        variant: "own_write",
                        thread: thread_idx,
                        user_key: key.clone(),
                        missing_ts: ts,
                        found: found.clone(),
                        op_index,
                    });
                }
                for &prior_ts in history.iter() {
                    if !found.contains(&prior_ts) {
                        // `history` already drops self-deleted versions, so a
                        // miss here is a genuine loss of a still-live own
                        // version — lag-immune, no confound possible.
                        forensics.record_miss(Miss {
                            config: config.clone(),
                            variant: "own_history",
                            thread: thread_idx,
                            user_key: key.clone(),
                            missing_ts: prior_ts,
                            found: found.clone(),
                            op_index,
                        });
                    }
                }
            }
            // Dropping `tx` here (end of scope) lets the paired prober's
            // `recv()` observe channel closure and exit.
        }));
    }

    // Watchdog: with a Q-40 fault planted, this run intermittently goes
    // fully asleep (every worker parked on a futex, zero CPU) and `join`
    // below never returns. A clean run finishes in ~80 s on 4 cores, so
    // ten minutes without finishing is a hang: fail fast with a message
    // instead of stalling the whole suite (teeth/README.md, F-10).
    let (done_tx, done_rx) = mpsc::channel::<()>();
    thread::spawn(move || {
        if done_rx.recv_timeout(RUN_TIME_LIMIT) == Err(mpsc::RecvTimeoutError::Timeout) {
            // Raw stderr, not `eprintln!`: the harness captures the macro
            // and abort would discard the captured text.
            let message = format!("Q-37 probe HANG: run exceeded {RUN_TIME_LIMIT:?}; aborting\n");
            let _ = std::io::stderr().write_all(message.as_bytes());
            std::process::abort();
        }
    });

    for h in writer_handles {
        h.join().unwrap();
    }
    for h in prober_handles {
        h.join().unwrap();
    }
    let _ = done_tx.send(());

    // Any recorded miss is now a genuine lost write (confounds excluded
    // above); `confound_count` is reported only as a health signal that the
    // delete-vs-probe race was actually exercised.
    eprintln!(
        "[{}] cross_thread confounds correctly excluded: {}",
        config,
        confound_count.load(Ordering::Relaxed),
    );

    let forensics = Arc::try_unwrap(forensics).unwrap();
    RunTotals {
        checks: forensics.checks.load(Ordering::Relaxed),
        miss_count: forensics.miss_count.load(Ordering::Relaxed),
        leak_count: forensics.leak_count.load(Ordering::Relaxed),
        misses: forensics.misses.into_inner().unwrap(),
        leaks: forensics.leaks.into_inner().unwrap(),
    }
}

// ---------------------------------------------------------------------------
// Report + assert helper — shared by every config's `#[test]`.
// ---------------------------------------------------------------------------

/// Runs `repeats` repetitions of one config, reports aggregate totals via
/// `eprintln!` (visible with `--nocapture`, and in the panic message on
/// failure either way), and fails with full forensics if anything was found.
fn run_and_report(
    label: &str,
    threads: usize,
    keys: usize,
    ops_per_thread: u64,
    mix_deletes: bool,
    repeats: u32,
) {
    let mut total_checks = 0u64;
    let mut total_miss_count = 0u64;
    let mut total_leak_count = 0u64;
    let mut sample_misses: Vec<Miss> = Vec::new();
    let mut sample_leaks: Vec<Leak> = Vec::new();

    for rep in 0..repeats {
        let config_name = format!("{label}#{rep}");
        let totals = run_probe(&config_name, threads, keys, ops_per_thread, mix_deletes);
        total_checks += totals.checks;
        total_miss_count += totals.miss_count;
        total_leak_count += totals.leak_count;
        sample_misses.extend(totals.misses);
        sample_leaks.extend(totals.leaks);
    }

    let report = format!(
        "Q-37 D5 [{label}]: threads={threads} keys={keys} ops/thread={ops_per_thread} deletes={mix_deletes} \
         -> {repeats} runs, {total_checks} checks, {total_miss_count} misses, {total_leak_count} leaks"
    );
    eprintln!("{report}");
    for l in &sample_leaks {
        eprintln!("  LEAK sample: {l}");
    }
    for m in &sample_misses {
        eprintln!("  MISS sample: {m}");
    }

    assert!(
        total_miss_count == 0 && total_leak_count == 0,
        "{report}\n\nMISS samples ({}, of {} total):\n{}\n\nLEAK samples ({}, of {} total):\n{}",
        sample_misses.len(),
        total_miss_count,
        sample_misses
            .iter()
            .map(|m| m.to_string())
            .collect::<Vec<_>>()
            .join("\n"),
        sample_leaks.len(),
        total_leak_count,
        sample_leaks
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n"),
    );
}

// ---------------------------------------------------------------------------
// Configs — each its own test so one slow/failing config can't block the
// rest from running and reporting. 11 configs x 3 repeats = 33 runs, plus
// one dedicated long run = 34 total.
// ---------------------------------------------------------------------------

#[test]
fn q37_probe_2t_4k() {
    run_and_report("2t_4k", 2, 4, 300, false, 3);
}

#[test]
fn q37_probe_4t_4k() {
    run_and_report("4t_4k", 4, 4, 300, false, 3);
}

#[test]
fn q37_probe_8t_4k() {
    run_and_report("8t_4k", 8, 4, 300, false, 3);
}

#[test]
fn q37_probe_2t_2k_tight() {
    run_and_report("2t_2k_tight", 2, 2, 200, false, 3);
}

#[test]
fn q37_probe_8t_2k_tight() {
    run_and_report("8t_2k_tight", 8, 2, 200, false, 3);
}

#[test]
fn q37_probe_4t_8k_wide() {
    run_and_report("4t_8k_wide", 4, 8, 300, false, 3);
}

#[test]
fn q37_probe_6t_4k() {
    run_and_report("6t_4k", 6, 4, 300, false, 3);
}

#[test]
fn q37_probe_2t_4k_del() {
    run_and_report("2t_4k_del", 2, 4, 1500, true, 3);
}

#[test]
fn q37_probe_4t_4k_del() {
    run_and_report("4t_4k_del", 4, 4, 1500, true, 3);
}

#[test]
fn q37_probe_8t_4k_del() {
    run_and_report("8t_4k_del", 8, 4, 1500, true, 3);
}

#[test]
fn q37_probe_6t_4k_del() {
    run_and_report("6t_4k_del", 6, 4, 1500, true, 3);
}

/// Dedicated long run: large op count; deletes keep the cluster bounded so
/// the per-scan cost stays flat for the whole run.
#[test]
fn q37_probe_8t_4k_longrun() {
    run_and_report("8t_4k_longrun", 8, 4, 12_000, true, 1);
}
