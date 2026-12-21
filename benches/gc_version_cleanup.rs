//! DB-73 step 1 harness for the version cleanup (`docs/plan-version-cleanup.md`,
//! "Measurement plan"). It changes no library code: it reads only public APIs.
//!
//! Part 1: after N update pairs on a few hot keys (a pair is two committed
//! updates of one key), report versions per hot key, the engine key count,
//! the time of a full snapshot scan, and the writer's commit latency p50/p99.
//! Part 2: for a key with D dead versions followed by a next key, the cost of
//! stepping over the dead versions against opening a fresh scan at the next
//! key (the stand-in for a seek).
//!
//! Part 3 (DB-74, step 3): `Database::gc` on the database after the last
//! stage (no snapshot held): its peak heap growth, measured by a counting
//! global allocator, its time, and the versions it removed.
//!
//! Part 4 (DB-74, step 3): the cost of one `prune_key` (design section 2):
//! per key, with deletes, with nothing to delete, and the scan of what is
//! kept; for the interval rule and, once, the simple minimum-snapshot rule as
//! the reference.
//!
//! Part 1 runs twice (DB-78, step 4): with the commit-time prune off, which is
//! the database of `main`, and on (`Database::set_commit_prune`).
//!
//! Run: `cargo bench -j 2 --bench gc_version_cleanup`
//! Both parts run per engine of `testkit::for_each_engine!`, 3 passes each;
//! the tables print the median and the min..max spread over the passes.
//!
//! The WAL directory is a temp dir. On a RAM disk (`/tmp` here is tmpfs) the
//! fsync is nearly free, so commit latency then excludes real disk cost.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use interchangedb::database::Database;
use interchangedb::storage::StorageEngine;
use interchangedb::txn::gc::{prune_key, PruneView};
use interchangedb::txn::mvcc::{
    decode_mvcc_key, encode_mvcc_key, encode_mvcc_key_end, encode_mvcc_key_start,
    encode_mvcc_value, MvccValue,
};
use interchangedb::txn::snapshot_registry::Horizon;
use interchangedb::txn::{Timestamp, TransactionManager, TxnId, TxnMode};
use interchangedb::wal::Lsn;
use interchangedb::wal::SyncMode;
use testkit::handles::Built;

/// Durable: commit latency includes the fsync, as the plan's claim needs.
const SYNC_MODE: SyncMode = SyncMode::Durable;
const PASSES: usize = 3;
const HOT_KEYS: usize = 4;
/// Cumulative update pairs at which the hot range is measured.
const PAIR_STAGES: [usize; 3] = [0, 1000, 3000];
const DEAD_VERSIONS: [usize; 7] = [1, 2, 4, 8, 16, 64, 256];
/// Repeats of one step or seek operation, to lift it above the timer.
const MICRO_REPEATS: usize = 2000;

/// The system allocator, counting live heap bytes and their peak, so part 3
/// can read the peak heap growth of one call.
struct CountingAllocator;

static HEAP_LIVE: AtomicUsize = AtomicUsize::new(0);
static HEAP_PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            let live = HEAP_LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            HEAP_PEAK.fetch_max(live, Ordering::Relaxed);
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) };
        HEAP_LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// Run `f` and return its result and the peak heap growth above the live
/// heap at the start, in bytes.
fn peak_heap_growth<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let base = HEAP_LIVE.load(Ordering::Relaxed);
    HEAP_PEAK.store(base, Ordering::Relaxed);
    let result = f();
    (result, HEAP_PEAK.load(Ordering::Relaxed) - base)
}

/// Part 3: one `gc` on the last stage's database.
#[derive(Clone, Copy)]
struct GcRun {
    peak_kib: f64,
    ms: f64,
    versions_removed: u64,
}

fn hot_key(index: usize) -> Vec<u8> {
    format!("hot{index}").into_bytes()
}

#[derive(Clone, Copy)]
struct Stage {
    versions_per_key: usize,
    key_count: u64,
    scan_ms: f64,
    commit_p50_us: f64,
    commit_p99_us: f64,
}

fn percentile_us(sorted: &[Duration], percent: usize) -> f64 {
    assert!(!sorted.is_empty(), "no commit samples");
    sorted[(sorted.len() - 1) * percent / 100].as_secs_f64() * 1e6
}

/// Versions of one user key in the raw engine, through the MVCC key helpers.
fn count_versions<E: StorageEngine>(engine: &E, user_key: &[u8]) -> usize {
    let range = encode_mvcc_key_start(user_key)..=encode_mvcc_key_end(user_key);
    engine.scan(range).fold(0, |count, row| {
        row.unwrap();
        count + 1
    })
}

/// One pass of part 1 on one engine: a single database grows through the
/// stages, so stage 3000 is stage 1000 plus 2000 more pairs.
fn run_stages<E: StorageEngine>(built: Built<E>, commit_prune: bool) -> (Vec<Stage>, GcRun) {
    let (engine, _engine_dir) = built.into_parts();
    let wal_dir = tempfile::tempdir().unwrap();
    let db = Database::open_with_sync_mode(wal_dir.path(), engine, SYNC_MODE).unwrap();
    db.set_commit_prune(commit_prune);
    for index in 0..HOT_KEYS {
        db.put(&hot_key(index), b"v0").unwrap();
    }
    let mut stages = Vec::new();
    let mut done = 0;
    for target in PAIR_STAGES {
        let mut commits = Vec::new();
        for pair in done..target {
            for update in 0..2 {
                let txn = db.begin_txn(TxnMode::ReadWrite).unwrap();
                db.txn_put(txn, &hot_key(pair % HOT_KEYS), &[update as u8; 8])
                    .unwrap();
                let started = Instant::now();
                db.commit_txn(txn).unwrap();
                commits.push(started.elapsed());
            }
        }
        done = target;
        commits.sort();
        let started = Instant::now();
        let rows = db.scan(..).count();
        let scan_ms = started.elapsed().as_secs_f64() * 1e3;
        assert_eq!(rows, HOT_KEYS, "the scan returns one row per hot key");
        let versions_per_key = count_versions(db.engine(), &hot_key(0));
        stages.push(Stage {
            versions_per_key,
            key_count: db.engine().status().keys as u64,
            scan_ms,
            commit_p50_us: if commits.is_empty() {
                0.0
            } else {
                percentile_us(&commits, 50)
            },
            commit_p99_us: if commits.is_empty() {
                0.0
            } else {
                percentile_us(&commits, 99)
            },
        });
    }
    let started = Instant::now();
    let (stats, peak_bytes) = peak_heap_growth(|| db.gc().unwrap());
    let gc = GcRun {
        peak_kib: peak_bytes as f64 / 1024.0,
        ms: started.elapsed().as_secs_f64() * 1e3,
        versions_removed: stats.versions_removed,
    };
    (stages, gc)
}

/// One pass of part 2 on one engine: (step ns, seek ns) per dead-version count.
fn run_micro<E: StorageEngine>(make: fn() -> Built<E>) -> Vec<(f64, f64)> {
    DEAD_VERSIONS
        .iter()
        .map(|&dead| {
            let built = make();
            let engine = built.get();
            let dead_value = encode_mvcc_value(&MvccValue::Tombstone { txn_id: TxnId(1) });
            for ts in 1..=dead as u64 {
                engine
                    .put(&encode_mvcc_key(b"a", Timestamp(ts)), &dead_value)
                    .unwrap();
            }
            engine
                .put(&encode_mvcc_key(b"b", Timestamp(1)), &dead_value)
                .unwrap();
            engine.flush().unwrap();

            let started = Instant::now();
            for _ in 0..MICRO_REPEATS {
                let mut scan = engine.scan(encode_mvcc_key_start(b"a")..);
                let mut stepped = 0;
                loop {
                    let (key, _) = scan.next().expect("the next key follows").unwrap();
                    if decode_mvcc_key(&key).unwrap().0 == b"b" {
                        break;
                    }
                    stepped += 1;
                }
                assert_eq!(stepped, dead, "stepping crosses every dead version");
            }
            let step_ns = started.elapsed().as_nanos() as f64 / MICRO_REPEATS as f64;

            let started = Instant::now();
            for _ in 0..MICRO_REPEATS {
                let mut scan = engine.scan(encode_mvcc_key_start(b"b")..);
                let (key, _) = scan.next().expect("the next key").unwrap();
                assert_eq!(decode_mvcc_key(&key).unwrap().0, b"b");
            }
            let seek_ns = started.elapsed().as_nanos() as f64 / MICRO_REPEATS as f64;
            (step_ns, seek_ns)
        })
        .collect()
}

/// Part 4 shapes: (versions per key, live snapshots). The snapshots begin
/// after the first commits, one each, so the interval rule keeps one version
/// per snapshot plus the newest. (7, 5) is the design's estimate (section 2).
const PRUNE_SHAPES: [(usize, usize); 2] = [(7, 5), (64, 5)];
/// Keys per shape; the per-prune figures are averages over them.
const PRUNE_KEYS: usize = 200;

/// Part 4 on one engine and one shape, for one rule.
#[derive(Clone, Copy)]
struct PruneRun {
    scan_ns: f64,
    prune_delete_ns: f64,
    prune_keep_ns: f64,
    deleted_per_key: f64,
    kept_per_key: f64,
}

/// `PRUNE_KEYS` keys, each with `versions` committed versions, written
/// interleaved so every key has the same history, and `snapshots` read-only
/// transactions begun after the first commits (kept open).
fn build_chains<E: StorageEngine>(
    engine: &E,
    mgr: &TransactionManager,
    versions: usize,
    snapshots: usize,
) {
    for version in 0..versions {
        for key in 0..PRUNE_KEYS {
            let txn = mgr.begin(TxnMode::ReadWrite, Lsn::INVALID).unwrap();
            let write_ts = mgr.next_write_ts();
            let value = MvccValue::Value {
                txn_id: txn,
                data: vec![version as u8; 8],
            };
            engine
                .put(
                    &encode_mvcc_key(&prune_key_name(key), write_ts),
                    &encode_mvcc_value(&value),
                )
                .unwrap();
            mgr.assign_commit_ts(txn).unwrap();
            mgr.commit(txn).unwrap();
        }
        if version < snapshots {
            mgr.begin(TxnMode::ReadOnly, Lsn::INVALID).unwrap();
        }
    }
}

fn prune_key_name(index: usize) -> Vec<u8> {
    format!("p{index:04}").into_bytes()
}

/// One pass of part 4: the interval rule with the registry's horizon, and the
/// simple minimum-snapshot rule as the reference (design "Measurement plan").
/// The minimum rule is the interval rule with no live snapshot and the peek at
/// the oldest snapshot: it keeps every version whose next newer version
/// commits at or after the oldest snapshot.
fn run_prune<E: StorageEngine>(
    make: fn() -> Built<E>,
    versions: usize,
    snapshots: usize,
) -> [PruneRun; 2] {
    [false, true].map(|minimum_rule| {
        let built = make();
        let engine = built.get();
        let mgr = TransactionManager::new();
        build_chains(engine, &mgr, versions, snapshots);
        engine.flush().unwrap();
        let mut horizon = mgr.horizon();
        assert_eq!(horizon.live.len(), snapshots);
        if minimum_rule {
            horizon = Horizon {
                peek: horizon.low_water_mark(),
                live: Vec::new(),
            };
        }
        let view = PruneView {
            txn_mgr: &mgr,
            checkpoint_ts: mgr.checkpoint_ts(),
            remove_tombstones: false,
        };
        let keys: Vec<Vec<u8>> = (0..PRUNE_KEYS).map(prune_key_name).collect();
        let per_key = |started: Instant| started.elapsed().as_nanos() as f64 / PRUNE_KEYS as f64;

        let started = Instant::now();
        let mut deleted = 0;
        for key in &keys {
            deleted += prune_key(engine, key, &horizon, &view)
                .unwrap()
                .versions_removed;
        }
        let prune_delete_ns = per_key(started);

        let started = Instant::now();
        for key in &keys {
            assert_eq!(
                prune_key(engine, key, &horizon, &view)
                    .unwrap()
                    .versions_removed,
                0
            );
        }
        let prune_keep_ns = per_key(started);

        let started = Instant::now();
        let kept: usize = keys.iter().map(|key| count_versions(engine, key)).sum();
        let scan_ns = per_key(started);
        PruneRun {
            scan_ns,
            prune_delete_ns,
            prune_keep_ns,
            deleted_per_key: deleted as f64 / PRUNE_KEYS as f64,
            kept_per_key: kept as f64 / PRUNE_KEYS as f64,
        }
    })
}

fn report_prune(engine: &str, shape: (usize, usize), passes: &[[PruneRun; 2]]) {
    let (versions, snapshots) = shape;
    println!("\n[{engine}] part 4: prune_key, {versions} versions per key, {snapshots} live snapshots, ns per key, median (min..max)");
    println!(
        "{:>8} | {:>8} | {:>8} | {:>22} | {:>22} | {:>22}",
        "rule",
        "deleted",
        "kept",
        "prune with deletes ns",
        "prune, nothing to do ns",
        "scan of the kept ns"
    );
    for (index, rule) in ["interval", "minimum"].iter().enumerate() {
        let column = |f: fn(&PruneRun) -> f64, precision| {
            spread(
                passes.iter().map(|pass| f(&pass[index])).collect(),
                precision,
            )
        };
        println!(
            "{:>8} | {:>8} | {:>8} | {:>22} | {:>22} | {:>22}",
            rule,
            column(|run| run.deleted_per_key, 1),
            column(|run| run.kept_per_key, 1),
            column(|run| run.prune_delete_ns, 0),
            column(|run| run.prune_keep_ns, 0),
            column(|run| run.scan_ns, 0),
        );
    }
}

/// "median (min..max)" of one metric over the passes.
fn spread(mut values: Vec<f64>, precision: usize) -> String {
    assert_eq!(values.len(), PASSES);
    values.sort_by(|a, b| a.partial_cmp(b).unwrap());
    format!(
        "{:.p$} ({:.p$}..{:.p$})",
        values[PASSES / 2],
        values[0],
        values[PASSES - 1],
        p = precision
    )
}

fn report_stages(engine: &str, commit_prune: bool, passes: &[Vec<Stage>]) {
    println!("\n[{engine}] part 1: hot-key workload, {HOT_KEYS} hot keys, commit-time prune {}, median (min..max) of {PASSES} passes", if commit_prune { "on" } else { "off" });
    println!(
        "{:>6} | {:>16} | {:>16} | {:>22} | {:>24} | {:>24}",
        "pairs",
        "versions/hot key",
        "engine key count",
        "full scan ms",
        "commit p50 us",
        "commit p99 us"
    );
    for (index, &pairs) in PAIR_STAGES.iter().enumerate() {
        let column = |f: fn(&Stage) -> f64| passes.iter().map(|pass| f(&pass[index])).collect();
        println!(
            "{:>6} | {:>16} | {:>16} | {:>22} | {:>24} | {:>24}",
            pairs,
            spread(column(|s| s.versions_per_key as f64), 0),
            spread(column(|s| s.key_count as f64), 0),
            spread(column(|s| s.scan_ms), 3),
            if pairs == 0 {
                "-".into()
            } else {
                spread(column(|s| s.commit_p50_us), 1)
            },
            if pairs == 0 {
                "-".into()
            } else {
                spread(column(|s| s.commit_p99_us), 1)
            },
        );
    }
}

fn report_gc(engine: &str, commit_prune: bool, passes: &[GcRun]) {
    let pairs = PAIR_STAGES[PAIR_STAGES.len() - 1];
    println!("\n[{engine}] part 3: gc on the {pairs}-pair database, commit-time prune {}, median (min..max)", if commit_prune { "on" } else { "off" });
    println!(
        "{:>24} | {:>24} | {:>16}",
        "peak heap growth KiB", "gc ms", "versions removed"
    );
    println!(
        "{:>24} | {:>24} | {:>16}",
        spread(passes.iter().map(|run| run.peak_kib).collect(), 1),
        spread(passes.iter().map(|run| run.ms).collect(), 3),
        spread(
            passes
                .iter()
                .map(|run| run.versions_removed as f64)
                .collect(),
            0
        ),
    );
}

fn report_micro(engine: &str, passes: &[Vec<(f64, f64)>]) {
    println!("\n[{engine}] part 2: step over dead versions vs fresh scan at the next key, ns/op, median (min..max)");
    println!(
        "{:>5} | {:>24} | {:>24}",
        "dead", "step ns", "fresh scan (seek) ns"
    );
    for (index, &dead) in DEAD_VERSIONS.iter().enumerate() {
        let step = passes.iter().map(|pass| pass[index].0).collect();
        let seek = passes.iter().map(|pass| pass[index].1).collect();
        println!(
            "{:>5} | {:>24} | {:>24}",
            dead,
            spread(step, 0),
            spread(seek, 0)
        );
    }
}

macro_rules! run_engine {
    ($name:ident, $ty:ty, $ctor:path) => {
        // Off and on interleaved, pass by pass, so machine noise hits both.
        let mut runs: [(Vec<Vec<Stage>>, Vec<GcRun>); 2] = Default::default();
        for _ in 0..PASSES {
            for (index, commit_prune) in [false, true].into_iter().enumerate() {
                let (stages, gc) = run_stages($ctor(), commit_prune);
                runs[index].0.push(stages);
                runs[index].1.push(gc);
            }
        }
        for (index, (stages, gc)) in runs.iter().enumerate() {
            report_stages(stringify!($name), index == 1, stages);
            report_gc(stringify!($name), index == 1, gc);
        }
        let micro: Vec<_> = (0..PASSES).map(|_| run_micro::<$ty>($ctor)).collect();
        report_micro(stringify!($name), &micro);
        for shape in PRUNE_SHAPES {
            let prune: Vec<_> = (0..PASSES)
                .map(|_| run_prune::<$ty>($ctor, shape.0, shape.1))
                .collect();
            report_prune(stringify!($name), shape, &prune);
        }
    };
}

fn main() {
    println!("gc_version_cleanup: rough numbers (shared machine, durable WAL), {PASSES} passes");
    testkit::for_each_engine!(run_engine);
}
