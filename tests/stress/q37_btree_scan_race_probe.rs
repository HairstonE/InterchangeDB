//! WHY this file exists: opened for Q-37 but found Q-40 instead (ISSUES.md)
//! — raw `get`/`contains` strands on a stale root across a racing root
//! change (`get_root_page_id`'s first hop is not latch-coupled, unlike every
//! later hop) and can return `None` for a live key; `scan` self-heals via its
//! forward leaf-chain walk and never missed in ~1.6M checks. Kept as the
//! Q-40 repro plus a permanent "scan is safe" guard.
//!
//! STATUS (2026-11-13): Q-40 FIXED — `get_root_read_guard` latch-couples the
//! header→root hop. Post-fix: minimal repro 0 misses (was 73/167K every
//! run), full sweep 0/600,909. The minimal repro runs un-ignored as the
//! permanent guard; the full sweep stays `#[ignore]`d as soak.
//!
//! Q-37 investigation probe — raw B+Tree, no txn/MVCC layer.
//!
//! ISSUES.md Q-37: under concurrent SI storms, two overlapping txns both
//! commit a write to the same key — first-committer-wins must not have SEEN
//! the already-committed version, implying `engine.scan`/`get` can miss a
//! durably-inserted entry during concurrent B-tree structural change (split,
//! merge, redistribute). This file tests that hypothesis directly against
//! `BTree`/`BufferPoolManager` — no `TxnEngine`, no `mvcc.rs`, no lock
//! manager involved. Investigation only; no fix attempted here.
//!
//! ## Result, up front
//!
//! A real concurrent-miss bug **was found and reproduced reliably**, but in
//! `get`/`contains`, not in `scan` — the opposite of this probe's initial
//! hypothesis (below, kept for the record since it's what motivated forcing
//! continuous redistribution in every config). Across the full sweep
//! (1,623,006 narrow+wide scan-equivalent checks, 5 configs including one
//! designed specifically to maximize redistribute frequency) `scan` never
//! missed once. `get` missed up to ~0.7% of checks in the most aggressive
//! config, and the miss minimizes to 2 writers + 1 reader on a single
//! sentinel (`q37_minimal_repro_2w1r_1sentinel`, 73 misses / 167K checks
//! over 5 runs — every run). See "Confirmed root cause" below.
//!
//! Since Q-37's conflict check calls `engine.scan` (`scan_versions` in
//! `idb-txn/src/txn/engine.rs`), **this specific bug does not explain Q-37's
//! reported symptom** — scan_versions's underlying scan primitive held up
//! under everything this probe could throw at it. Two implications: (a) the
//! `get` bug found here is real and worth its own tracker entry regardless;
//! (b) Q-37 is still open, and Q-39 (opened the same day: MVCC version order
//! keyed by begin_ts, not commit order) is a more promising lead — it is a
//! deterministic ordering bug, not a timing-dependent race, so it doesn't
//! share this probe's "didn't reproduce" caveat (narrow timing windows can
//! need `shuttle`-style scheduling control rather than wall-clock racing to
//! surface at all — this probe used plain threads, not `shuttle`, so a
//! narrower scan-specific race than the one found here is not fully ruled
//! out, just not found in ~1.6M attempts).
//!
//! ## Confirmed root cause (of the `get`/`contains` bug)
//!
//! `find_leaf_read` (used by `get`/`contains`) and `find_leaf` (used by
//! `scan` to find its starting page) both begin with `get_root_page_id()`
//! (`tree.rs`): that function takes a **read lock on the header page,
//! reads `root_page_id`, and releases the lock** before returning. The
//! caller then separately does `fetch_page_read(root_page_id)` — a second,
//! uncoupled lock acquisition. Every non-root hop after that is correctly
//! latch-coupled (child latch acquired before the parent latch is
//! dropped); only this very first hop is not.
//!
//! If the root changes between those two steps — most acutely when the
//! root **is a leaf** and splits (small/churning trees, exactly this
//! probe's single-sentinel configs), or when the root leaf goes empty and
//! the header resets to `PageId::INVALID` and then regrows under a new page
//! — a reader holding the stale `root_page_id` fetches a real page, still
//! correctly typed, but no longer the authoritative root. For `get`, this
//! is fatal: it does exactly one leaf lookup (`lookup_in_encoded_leaf`) and
//! returns `None` on a miss, with no fallback to a sibling. If the key
//! being looked up straddled the split (ended up in the *new* half) or the
//! root was reset to empty while the reader's stale copy still shows no
//! entries, `get` returns `None` for a key that was never deleted.
//!
//! `scan` has the identical stale-root gap at its own `find_leaf` call, but
//! recovers from it: `BTreeScanIterator` walks forward via each leaf's own
//! `next_page_id` sibling pointer (`iterator.rs`), so even a stale/too-early
//! starting leaf still reaches the key by continuing right. That is the
//! most likely reason this probe's extensive scan checks came back clean —
//! not that `scan`'s first hop is race-free (architecturally it is not),
//! but that its leaf-chain walk happens to paper over this particular
//! failure mode for forward range scans.
//!
//! ## Probe design
//!
//! Keys mimic MVCC's `user_key || inverted_ts` layout
//! (`idb-txn/src/txn/mvcc.rs::encode_mvcc_key`) without pulling in the MVCC
//! crate: `user_key:u32_be || inverted_version:u64_be` (12 bytes, no length
//! prefix needed since every user key here is a fixed 4 bytes). All
//! versions of one `user_key` sort contiguously, so churning versions under
//! a user key reproduces the "insert/delete many versions of the same row"
//! pattern that drives real MVCC-induced splits/merges/redistributes.
//!
//! Per config: `sentinel_count` sentinel user-keys each get a "version 0"
//! entry inserted (and confirmed present) *before* the storm starts.
//! Writer threads then continuously insert fresh versions — and, in the
//! delete-churn configs, delete their own older versions — under those same
//! sentinel user-keys, never touching version 0. Reader threads
//! continuously: (a) `get` every sentinel's version-0 key, (b) `scan` just
//! that sentinel's version bucket and check version 0 is in the results
//! (this also covers the brief's "one level up" bonus check — a version
//! range scan over one user key racing concurrent inserts of new versions of
//! that *same* key), (c) `scan` the full window spanning every sentinel and
//! check all version-0 keys appear (the "wide scan sees N sentinels"
//! check). Any miss or unexpected `Err` is forensic-logged (which sentinel,
//! which check, each writer's insert count at the moment of the miss) into
//! a shared `Mutex<Vec<String>>`, and the reader keeps going; the test only
//! fails at the end if that log is non-empty.
//!
//! Run with (release recommended for throughput — this file is `#[ignore]`d
//! like the other soak-style stress probes):
//! ```text
//! cargo test --test stress --release -- --ignored q37_ --nocapture
//! ```

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use interchangedb::buffer::BufferPoolManager;
use interchangedb::common::PageId;
use interchangedb::engines::btree::{BTree, BTreeHeaderPage};
use interchangedb::storage::MemoryDiskManager;

// =============================================================================
// Key encoding — mimics mvcc.rs's `user_key || inverted_ts`, fixed-width.
// =============================================================================

/// `user_key:u32_be || inverted_version:u64_be`.
fn encode_entry(user_key: u32, version: u64) -> Vec<u8> {
    let inverted_version = u64::MAX - version;
    let mut out = Vec::with_capacity(12);
    out.extend_from_slice(&user_key.to_be_bytes());
    out.extend_from_slice(&inverted_version.to_be_bytes());
    out
}

/// The sentinel's own key: version 0, inserted before the storm, never
/// deleted. Must be found by `get` and both scans at every instant.
fn sentinel_key(user_key: u32) -> Vec<u8> {
    encode_entry(user_key, 0)
}

/// Inclusive bound covering every version of one user key (mirrors
/// `encode_mvcc_key_start`/`encode_mvcc_key_end` for a single key's range).
fn bucket_bounds(user_key: u32) -> (Vec<u8>, Vec<u8>) {
    (encode_entry(user_key, u64::MAX), encode_entry(user_key, 0))
}

/// Inclusive bound covering every version of every sentinel in
/// `0..sentinel_count` (the "wide window" scan).
fn wide_bounds(sentinel_count: u32) -> (Vec<u8>, Vec<u8>) {
    (
        encode_entry(0, u64::MAX),
        encode_entry(sentinel_count - 1, 0),
    )
}

// =============================================================================
// Harness setup — same pattern as tests/it/btree_concurrent_test.rs.
// =============================================================================

/// Pages are never freed back to a free list in this engine (confirmed by
/// code read — no `free_page`/`deallocate_page` exists), so a storm's page
/// count only grows. Generous enough for every config below at its storm
/// duration; a `NoFreeFrames` error would show up as a forensic `Err` entry
/// rather than quietly invalidating the run.
const POOL_SIZE: usize = 20_000;

fn setup_bpm() -> BufferPoolManager {
    BufferPoolManager::new(POOL_SIZE, MemoryDiskManager::new())
}

fn create_empty_tree(bpm: &BufferPoolManager) -> PageId {
    let header_page = bpm.new_page().unwrap();
    let header_page_id = header_page.page_id();
    {
        let mut guard = header_page;
        let header = BTreeHeaderPage::new();
        header.encode(guard.as_mut_slice());
    }
    header_page_id
}

// =============================================================================
// Config
// =============================================================================

struct Config {
    name: &'static str,
    writer_count: usize,
    reader_count: usize,
    sentinel_count: u32,
    /// Writers delete their own version `v - delete_window` after inserting
    /// version `v`, once `v > delete_window` — keeps leaves oscillating
    /// across the underflow threshold, forcing continuous redistribution
    /// (not just one-way growth via splits).
    delete_churn: bool,
    delete_window: u64,
    leaf_max: u16,
    internal_max: u16,
    storm: Duration,
    runs: usize,
}

const CONFIGS: &[Config] = &[
    Config {
        name: "2W2R_split_only",
        writer_count: 2,
        reader_count: 2,
        sentinel_count: 4,
        delete_churn: false,
        delete_window: 0,
        leaf_max: 4,
        internal_max: 5,
        storm: Duration::from_millis(800),
        runs: 8,
    },
    Config {
        name: "4W4R_split_only",
        writer_count: 4,
        reader_count: 4,
        sentinel_count: 4,
        delete_churn: false,
        delete_window: 0,
        leaf_max: 4,
        internal_max: 5,
        storm: Duration::from_millis(800),
        runs: 8,
    },
    Config {
        name: "2W2R_delete_churn",
        writer_count: 2,
        reader_count: 2,
        sentinel_count: 4,
        delete_churn: true,
        delete_window: 3,
        leaf_max: 4,
        internal_max: 5,
        storm: Duration::from_millis(800),
        runs: 8,
    },
    Config {
        name: "4W4R_delete_churn",
        writer_count: 4,
        reader_count: 4,
        sentinel_count: 4,
        delete_churn: true,
        delete_window: 3,
        leaf_max: 4,
        internal_max: 5,
        storm: Duration::from_millis(800),
        runs: 8,
    },
    // Minimized/focused config: one sentinel, tightest possible delete
    // window (delete v-1 immediately after inserting v) so the leaf
    // containing the sentinel's bucket sits right at the underflow
    // threshold as often as possible, maximizing redistribute frequency.
    // Readers spend every cycle on that one sentinel instead of splitting
    // attention across several, maximizing scan attempts per second.
    Config {
        name: "focused_redistribute_1sentinel",
        writer_count: 2,
        reader_count: 4,
        sentinel_count: 1,
        delete_churn: true,
        delete_window: 1,
        leaf_max: 4,
        internal_max: 5,
        storm: Duration::from_millis(1500),
        runs: 15,
    },
];

// =============================================================================
// Forensics
// =============================================================================

/// Snapshot every writer's completed-insert count, for "how far had the
/// storm gotten" context on a miss.
fn snapshot_counts(counts: &[AtomicU64]) -> Vec<u64> {
    counts.iter().map(|c| c.load(Ordering::Relaxed)).collect()
}

// =============================================================================
// One storm run
// =============================================================================

/// Runs one storm for `cfg.storm` and returns (checks_performed, misses).
/// Any miss or unexpected scan/get `Err` is appended to `forensics` before
/// this returns — the caller does not need to inspect the return value to
/// know whether something was found; it is already logged.
fn run_once(cfg: &Config, run_idx: usize, forensics: &Mutex<Vec<String>>) -> (u64, u64) {
    let bpm = setup_bpm();
    let header_id = create_empty_tree(&bpm);

    let tree = BTree::with_sizes(&bpm, header_id, cfg.leaf_max, cfg.internal_max);
    for s in 0..cfg.sentinel_count {
        let key = sentinel_key(s);
        assert!(
            tree.insert(&key, b"sentinel-v0").unwrap(),
            "sentinel pre-insert must not collide"
        );
        assert!(
            tree.get(&key).unwrap().is_some(),
            "sentinel must be visible to its own inserter immediately"
        );
    }

    let writer_counts: Vec<AtomicU64> = (0..cfg.writer_count).map(|_| AtomicU64::new(0)).collect();
    let checks = AtomicU64::new(0);
    let misses = AtomicU64::new(0);
    let deadline = Instant::now() + cfg.storm;

    thread::scope(|scope| {
        for w in 0..cfg.writer_count {
            let bpm = &bpm;
            let counts = &writer_counts;
            scope.spawn(move || {
                let tree = BTree::with_sizes(bpm, header_id, cfg.leaf_max, cfg.internal_max);
                let sentinel = (w as u32) % cfg.sentinel_count;
                let thread_tag = w as u64;
                let mut v: u64 = 1;

                while Instant::now() < deadline {
                    let key = encode_entry(sentinel, (thread_tag << 32) | v);
                    let _ = tree.insert(&key, &v.to_le_bytes());
                    counts[w].fetch_add(1, Ordering::Relaxed);

                    if cfg.delete_churn && v > cfg.delete_window {
                        let old_v = v - cfg.delete_window;
                        let old_key = encode_entry(sentinel, (thread_tag << 32) | old_v);
                        let _ = tree.delete(&old_key);
                    }
                    v += 1;
                }
            });
        }

        for r in 0..cfg.reader_count {
            let bpm = &bpm;
            let counts = &writer_counts;
            let checks = &checks;
            let misses = &misses;
            scope.spawn(move || {
                let tree = BTree::with_sizes(bpm, header_id, cfg.leaf_max, cfg.internal_max);
                let (wide_start, wide_end) = wide_bounds(cfg.sentinel_count);

                while Instant::now() < deadline {
                    for s in 0..cfg.sentinel_count {
                        checks.fetch_add(1, Ordering::Relaxed);
                        let key = sentinel_key(s);

                        match tree.get(&key) {
                            Ok(Some(_)) => {}
                            Ok(None) => {
                                misses.fetch_add(1, Ordering::Relaxed);
                                forensics.lock().unwrap().push(format!(
                                    "[{} run={} reader={}] GET miss: sentinel={} writer_counts={:?}",
                                    cfg.name, run_idx, r, s, snapshot_counts(counts)
                                ));
                            }
                            Err(e) => {
                                misses.fetch_add(1, Ordering::Relaxed);
                                forensics.lock().unwrap().push(format!(
                                    "[{} run={} reader={}] GET error: sentinel={} err={:?} writer_counts={:?}",
                                    cfg.name, run_idx, r, s, e, snapshot_counts(counts)
                                ));
                            }
                        }

                        checks.fetch_add(1, Ordering::Relaxed);
                        let (bucket_start, bucket_end) = bucket_bounds(s);
                        match tree.scan(bucket_start..=bucket_end) {
                            Ok(iter) => {
                                let mut found = false;
                                let mut scan_err = None;
                                for item in iter {
                                    match item {
                                        Ok((k, _)) => {
                                            if k == key {
                                                found = true;
                                            }
                                        }
                                        Err(e) => {
                                            scan_err = Some(e);
                                            break;
                                        }
                                    }
                                }
                                if let Some(e) = scan_err {
                                    misses.fetch_add(1, Ordering::Relaxed);
                                    forensics.lock().unwrap().push(format!(
                                        "[{} run={} reader={}] SCAN-NARROW error: sentinel={} err={:?} writer_counts={:?}",
                                        cfg.name, run_idx, r, s, e, snapshot_counts(counts)
                                    ));
                                } else if !found {
                                    misses.fetch_add(1, Ordering::Relaxed);
                                    forensics.lock().unwrap().push(format!(
                                        "[{} run={} reader={}] SCAN-NARROW miss: sentinel={} writer_counts={:?}",
                                        cfg.name, run_idx, r, s, snapshot_counts(counts)
                                    ));
                                }
                            }
                            Err(e) => {
                                misses.fetch_add(1, Ordering::Relaxed);
                                forensics.lock().unwrap().push(format!(
                                    "[{} run={} reader={}] SCAN-NARROW open error: sentinel={} err={:?} writer_counts={:?}",
                                    cfg.name, run_idx, r, s, e, snapshot_counts(counts)
                                ));
                            }
                        }
                    }

                    checks.fetch_add(1, Ordering::Relaxed);
                    match tree.scan(wide_start.clone()..=wide_end.clone()) {
                        Ok(iter) => {
                            let mut present = vec![false; cfg.sentinel_count as usize];
                            let mut scan_err = None;
                            for item in iter {
                                match item {
                                    Ok((k, _)) => {
                                        for (s, flag) in present.iter_mut().enumerate() {
                                            if !*flag && k == sentinel_key(s as u32) {
                                                *flag = true;
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        scan_err = Some(e);
                                        break;
                                    }
                                }
                            }
                            if let Some(e) = scan_err {
                                misses.fetch_add(1, Ordering::Relaxed);
                                forensics.lock().unwrap().push(format!(
                                    "[{} run={} reader={}] SCAN-WIDE error: err={:?} writer_counts={:?}",
                                    cfg.name, run_idx, r, e, snapshot_counts(counts)
                                ));
                            } else {
                                let missing: Vec<u32> = present
                                    .iter()
                                    .enumerate()
                                    .filter(|(_, found)| !**found)
                                    .map(|(i, _)| i as u32)
                                    .collect();
                                if !missing.is_empty() {
                                    misses.fetch_add(missing.len() as u64, Ordering::Relaxed);
                                    forensics.lock().unwrap().push(format!(
                                        "[{} run={} reader={}] SCAN-WIDE miss: sentinels={:?} writer_counts={:?}",
                                        cfg.name, run_idx, r, missing, snapshot_counts(counts)
                                    ));
                                }
                            }
                        }
                        Err(e) => {
                            misses.fetch_add(1, Ordering::Relaxed);
                            forensics.lock().unwrap().push(format!(
                                "[{} run={} reader={}] SCAN-WIDE open error: err={:?} writer_counts={:?}",
                                cfg.name, run_idx, r, e, snapshot_counts(counts)
                            ));
                        }
                    }
                }
            });
        }
    });

    (
        checks.load(Ordering::Relaxed),
        misses.load(Ordering::Relaxed),
    )
}

/// Minimized repro, found by bisecting down from the 5-config sweep below:
/// 1 writer + 1 reader does NOT reproduce (0 misses / 1.8M checks over 5
/// runs) — 2 writers + 1 reader does (73 misses / 167K checks over 5 runs,
/// every run). So the bug is real but needs two writers racing each other's
/// inserts/deletes on the *same* tiny sentinel bucket to flip the root
/// between "is a leaf" / "is internal" / "collapsed to empty" often enough
/// for a reader to land on a stale root reference (see module doc for the
/// `get_root_page_id` root cause). One writer alone churns too slowly
/// relative to one reader's sampling rate to hit the window measurably.
/// Kept as the tightest known-failing config.
const MINIMAL_CONFIG: Config = Config {
    name: "minimal_2w1r_1sentinel",
    writer_count: 2,
    reader_count: 1,
    sentinel_count: 1,
    delete_churn: true,
    delete_window: 1,
    leaf_max: 4,
    internal_max: 5,
    storm: Duration::from_millis(1500),
    runs: 5,
};

// =============================================================================
// Test entry point
// =============================================================================

/// Q-37 investigation probe. See module doc for design and hypothesis.
/// Prints a per-config, per-run progress line and a final summary table;
/// fails only if any config produced a non-empty forensic log.
///
/// NOTE (salvage decision): the task brief distinguished "GET-miss tests"
/// (ignore for Q-40) from "scan-side checks" (may stay active). This test's
/// `run_once` checks `get` and `scan` together per sentinel per iteration —
/// there is no separate scan-only test to leave active, and the forensic
/// log's GET misses make this test fail as a whole on main. So the whole
/// test is ignored for Q-40; the companion minimal repro below gets the same
/// treatment for the same reason. `scan`'s own clean record (0 misses /
/// 1.6M checks) is documented in the module doc rather than split into its
/// own always-on test, to avoid inventing test shapes beyond what was ported.
#[test]
#[ignore = "slow soak (~56s) — the minimal repro below is the always-on Q-40 guard"]
fn q37_raw_btree_concurrent_scan_get_miss_probe() {
    let forensics: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let mut summary = Vec::new();

    for cfg in CONFIGS {
        let mut total_checks = 0u64;
        let mut total_misses = 0u64;

        for run_idx in 0..cfg.runs {
            let (checks, misses) = run_once(cfg, run_idx, &forensics);
            total_checks += checks;
            total_misses += misses;
            eprintln!(
                "[{}] run {}/{}: checks={} misses_this_run={} (cumulative misses={})",
                cfg.name,
                run_idx + 1,
                cfg.runs,
                checks,
                misses,
                total_misses
            );
        }

        eprintln!(
            "=== [{}] DONE: {} runs, {} checks, {} misses ===",
            cfg.name, cfg.runs, total_checks, total_misses
        );
        summary.push((cfg.name, cfg.runs, total_checks, total_misses));
    }

    eprintln!("\n=== Q-37 raw B-tree probe summary ===");
    for (name, runs, checks, misses) in &summary {
        eprintln!(
            "{:<32} runs={:<4} checks={:<10} misses={}",
            name, runs, checks, misses
        );
    }

    let log = forensics.lock().unwrap();
    if !log.is_empty() {
        eprintln!("\n=== forensic log ({} entries) ===", log.len());
        for line in log.iter() {
            eprintln!("{line}");
        }
    }
    assert!(
        log.is_empty(),
        "raw B-tree get/scan missed a durably-inserted sentinel {} time(s) \
         during concurrent structural modification — see forensic log above",
        log.len()
    );
}

/// Standalone run of just `MINIMAL_CONFIG` — fast isolated check of the
/// tightest known-failing shape without re-running the full sweep above.
#[test]
fn q37_minimal_repro_2w1r_1sentinel() {
    let forensics: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let mut total_checks = 0u64;
    let mut total_misses = 0u64;

    for run_idx in 0..MINIMAL_CONFIG.runs {
        let (checks, misses) = run_once(&MINIMAL_CONFIG, run_idx, &forensics);
        total_checks += checks;
        total_misses += misses;
        eprintln!(
            "[{}] run {}/{}: checks={} misses_this_run={} (cumulative misses={})",
            MINIMAL_CONFIG.name,
            run_idx + 1,
            MINIMAL_CONFIG.runs,
            checks,
            misses,
            total_misses
        );
    }

    let log = forensics.lock().unwrap();
    eprintln!(
        "=== [{}] DONE: {} runs, {} checks, {} misses ===",
        MINIMAL_CONFIG.name, MINIMAL_CONFIG.runs, total_checks, total_misses
    );
    if !log.is_empty() {
        eprintln!("first 20 forensic lines:");
        for line in log.iter().take(20) {
            eprintln!("{line}");
        }
    }
    assert!(log.is_empty(), "minimal repro: {} misses", log.len());
}
