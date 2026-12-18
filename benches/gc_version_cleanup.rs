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
//! Run: `cargo bench -j 2 --bench gc_version_cleanup`
//! Both parts run per engine of `testkit::for_each_engine!`, 3 passes each;
//! the tables print the median and the min..max spread over the passes.
//!
//! The WAL directory is a temp dir. On a RAM disk (`/tmp` here is tmpfs) the
//! fsync is nearly free, so commit latency then excludes real disk cost.

use std::time::{Duration, Instant};

use interchangedb::database::Database;
use interchangedb::storage::StorageEngine;
use interchangedb::txn::mvcc::{
    decode_mvcc_key, encode_mvcc_key, encode_mvcc_key_end, encode_mvcc_key_start,
    encode_mvcc_value, MvccValue,
};
use interchangedb::txn::{Timestamp, TxnId, TxnMode};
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
fn run_stages<E: StorageEngine>(built: Built<E>) -> Vec<Stage> {
    let (engine, _engine_dir) = built.into_parts();
    let wal_dir = tempfile::tempdir().unwrap();
    let db = Database::open_with_sync_mode(wal_dir.path(), engine, SYNC_MODE).unwrap();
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
    stages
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

fn report_stages(engine: &str, passes: &[Vec<Stage>]) {
    println!("\n[{engine}] part 1: hot-key workload, {HOT_KEYS} hot keys, median (min..max) of {PASSES} passes");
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
        let stages: Vec<_> = (0..PASSES).map(|_| run_stages($ctor())).collect();
        report_stages(stringify!($name), &stages);
        let micro: Vec<_> = (0..PASSES).map(|_| run_micro::<$ty>($ctor)).collect();
        report_micro(stringify!($name), &micro);
    };
}

fn main() {
    println!("gc_version_cleanup: rough numbers (shared machine, durable WAL), {PASSES} passes");
    testkit::for_each_engine!(run_engine);
}
