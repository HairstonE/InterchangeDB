//! DB-74 step 3: shuttle model of the interval prune
//! (`docs/plan-version-cleanup.md`, design section 2; verification path 6,
//! shuttle model checking).
//!
//! ```sh
//! cargo test --release --features shuttle --test it gc_interval_shuttle -j 2
//! ```
//!
//! Setup: `KEY` holds `v0` and `PAIR` holds `old`. A writer transaction
//! `W` has written `v1` to `KEY` and `new` to `PAIR`, and is not committed.
//! Then three tasks:
//!
//! - a reader opens a scan outside a transaction and reads it to the end,
//!   then makes one point read;
//! - a writer commits `W`, then commits `v2` to `KEY`;
//! - a cleaner runs `Database::gc` (the interval prune).
//!
//! The scan reads one snapshot, so it sees `W` on both keys or on neither:
//! `PAIR` reads `old` with `KEY` at `v0`, or `PAIR` reads `new` with `KEY`
//! at `v1` or `v2`. A missing row or a mixed pair means cleanup removed a
//! version the snapshot reads. `PAIR` has no later version, so its `W`
//! version always stays; `KEY`'s can be pruned.
//!
//! The schedules this model is for: a read takes its snapshot as the oracle
//! peek, then reads the committed map. `W`'s commit draws one timestamp, so
//! when it lands after the reader's peek it draws exactly that peek, and the
//! reader sees `W` only if the commit published before the reader read the
//! map. The prune must keep both candidates. A wrong boundary of the
//! interval (a half-open upper or lower bound, or a horizon that forgets
//! snapshots drawn after its peek) removes the version the reader is about
//! to read. The keys sit in a later length bucket than a first key, so the
//! scan's engine read of them comes after the scan opened, while the others
//! run.
//!
//! The subject is the prune rule and the transaction manager's
//! synchronization, which no engine changes, so the model runs on one
//! engine (as the other `txn_*` and `gc_*` shuttle models do).

use interchangedb::buffer::BufferPoolManager;
use interchangedb::database::Database;
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::storage::{MemoryDiskManager, StorageEngine};
use interchangedb::txn::{TxnId, TxnMode};
use interchangedb::wal::SyncMode;

use shuttle::scheduler::{PctScheduler, RandomScheduler};
use shuttle::sync::Arc;
use shuttle::{Config, Runner};

const FIRST: &[u8] = b"a0";
const KEY: &[u8] = b"bb0";
const PAIR: &[u8] = b"cc0";
const VALUES: [&[u8]; 3] = [b"v0", b"v1", b"v2"];
const POOL_FRAMES: usize = 64;

fn config_with_stack() -> Config {
    let mut config = Config::new();
    // Pages are copied on the stack; shuttle's default stack overflows.
    config.stack_size = 4 * 1024 * 1024;
    config
}

fn assert_readable(value: Option<&[u8]>, what: &str) {
    assert!(
        value.is_some_and(|value| VALUES.contains(&value)),
        "{what} read {value:?}: cleanup removed the version its snapshot reads"
    );
}

fn interval_scenario() {
    let dir = tempfile::tempdir().unwrap();
    let engine = BTreeEngine::new(BufferPoolManager::new(
        POOL_FRAMES,
        MemoryDiskManager::new(),
    ))
    .unwrap();
    let db = Arc::new(Database::open_with_sync_mode(dir.path(), engine, SyncMode::NoSync).unwrap());
    db.put(FIRST, b"first").unwrap();
    db.put(KEY, VALUES[0]).unwrap();
    db.put(PAIR, b"old").unwrap();
    let w = db.begin_txn(TxnMode::ReadWrite).unwrap();
    db.txn_put(w, KEY, VALUES[1]).unwrap();
    db.txn_put(w, PAIR, b"new").unwrap();

    let reader = {
        let db = db.clone();
        shuttle::thread::spawn(move || {
            let handle = db.txn_engine_handle(TxnId::AUTO_COMMIT).unwrap();
            let rows: Vec<(Vec<u8>, Vec<u8>)> = handle.scan(..).map(|row| row.unwrap()).collect();
            let read = |key: &[u8]| {
                rows.iter()
                    .find(|(found, _)| found == key)
                    .map(|(_, value)| value.clone())
            };
            let (key, pair) = (read(KEY), read(PAIR));
            assert_readable(key.as_deref(), "a scan");
            let consistent = match pair.as_deref() {
                Some(b"old") => key.as_deref() == Some(VALUES[0]),
                Some(b"new") => key.as_deref() != Some(VALUES[0]),
                _ => false,
            };
            assert!(
                consistent,
                "a scan read {key:?} with {pair:?}: cleanup removed the version its snapshot reads"
            );
            assert_readable(db.get(KEY).unwrap().as_deref(), "a point read");
        })
    };
    let writer = {
        let db = db.clone();
        shuttle::thread::spawn(move || {
            db.commit_txn(w).unwrap();
            db.put(KEY, VALUES[2]).unwrap();
        })
    };
    let cleaner = {
        let db = db.clone();
        shuttle::thread::spawn(move || {
            db.gc().unwrap();
        })
    };
    reader.join().unwrap();
    writer.join().unwrap();
    cleaner.join().unwrap();

    db.gc().unwrap();
    assert_eq!(db.get(KEY).unwrap().as_deref(), Some(VALUES[2]));
    let stored = db.engine().scan(..).count();
    assert_eq!(
        stored, 3,
        "with no snapshot left, one version per key stays"
    );
}

#[test]
fn gc_interval_reader_never_loses_its_version_pct() {
    Runner::new(PctScheduler::new(3, 20_000), config_with_stack()).run(interval_scenario);
}

#[test]
fn gc_interval_reader_never_loses_its_version_random() {
    Runner::new(RandomScheduler::new(5_000), config_with_stack()).run(interval_scenario);
}
