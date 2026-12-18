//! DB-63 step 2: shuttle model 1 of `docs/plan-version-cleanup.md`
//! (verification path 6, shuttle model checking). It is also the named
//! regression test of bug 2 (the cleanup watermark sampled in the wrong
//! order), which only a thread schedule can show.
//!
//! ```sh
//! cargo test --release --features shuttle --test it gc_registry_shuttle -j 2
//! ```
//!
//! Three tasks on one WAL-enabled database (`NoSync`, in-memory B+Tree) whose
//! key holds `v0`: a reader registers snapshots (an auto-commit point read,
//! then a read-only transaction that reads the key), a writer commits `v1`,
//! and a cleaner runs `Database::gc`. The key has a committed value at every
//! moment, so every snapshot must read `v0` or `v1`, never nothing, and the
//! transaction must read the same value again after all tasks joined.
//!
//! Bug 2: `gc` read the active list, then the oracle peek. If the reader
//! begins and the writer commits between the two reads, the watermark passes
//! the reader's snapshot and `gc` deletes `v0`, which the reader still reads.
//! The window is a few scheduler steps, so the PCT scheduler (which keeps one
//! task off the processor for long stretches) is the one that finds it.
//!
//! The subject is the transaction manager's synchronization, which no
//! engine changes, so the model runs on one engine (as the other `txn_*`
//! shuttle models do).

use interchangedb::buffer::BufferPoolManager;
use interchangedb::database::Database;
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::storage::MemoryDiskManager;
use interchangedb::txn::TxnMode;
use interchangedb::wal::SyncMode;

use shuttle::scheduler::{PctScheduler, RandomScheduler};
use shuttle::sync::Arc;
use shuttle::{Config, Runner};

const KEY: &[u8] = b"key";
const V0: &[u8] = b"v0";
const V1: &[u8] = b"v1";
const POOL_FRAMES: usize = 64;

fn config_with_stack() -> Config {
    let mut config = Config::new();
    // Pages are copied on the stack; shuttle's default stack overflows.
    config.stack_size = 4 * 1024 * 1024;
    config
}

fn assert_readable(value: &Option<Vec<u8>>, what: &str) {
    assert!(
        value.as_deref() == Some(V0) || value.as_deref() == Some(V1),
        "{what} read {value:?}: cleanup removed the version its snapshot reads"
    );
}

fn registry_scenario() {
    let dir = tempfile::tempdir().unwrap();
    let engine = BTreeEngine::new(BufferPoolManager::new(
        POOL_FRAMES,
        MemoryDiskManager::new(),
    ))
    .unwrap();
    let db = Arc::new(Database::open_with_sync_mode(dir.path(), engine, SyncMode::NoSync).unwrap());
    db.put(KEY, V0).unwrap();

    let reader = {
        let db = db.clone();
        shuttle::thread::spawn(move || {
            assert_readable(&db.get(KEY).unwrap(), "an auto-commit read");
            let txn = db.begin_txn(TxnMode::ReadOnly).unwrap();
            let first = db.txn_get(txn, KEY).unwrap();
            (txn, first)
        })
    };
    let writer = {
        let db = db.clone();
        shuttle::thread::spawn(move || db.put(KEY, V1).unwrap())
    };
    let cleaner = {
        let db = db.clone();
        shuttle::thread::spawn(move || {
            db.gc().unwrap();
        })
    };
    writer.join().unwrap();
    cleaner.join().unwrap();
    let (txn, first) = reader.join().unwrap();

    assert_readable(&first, "a transaction");
    assert_eq!(
        db.txn_get(txn, KEY).unwrap(),
        first,
        "a snapshot read changed after cleanup"
    );
    db.commit_txn(txn).unwrap();
    db.gc().unwrap();
    assert_eq!(db.get(KEY).unwrap().as_deref(), Some(V1));
}

#[test]
fn gc_registry_snapshot_never_loses_its_version_pct() {
    Runner::new(PctScheduler::new(3, 20_000), config_with_stack()).run(registry_scenario);
}

#[test]
fn gc_registry_snapshot_never_loses_its_version_random() {
    Runner::new(RandomScheduler::new(5_000), config_with_stack()).run(registry_scenario);
}
