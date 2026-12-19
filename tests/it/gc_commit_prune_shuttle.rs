//! DB-78 step 4: shuttle model of the commit-time prune against `gc`
//! (`docs/plan-version-cleanup.md`, section 4, trigger A; verification path
//! 6, shuttle model checking).
//!
//! ```sh
//! cargo test --release --features shuttle --test it gc_commit_prune_shuttle -j 2
//! ```
//!
//! The race: a prune scans a key, then judges each version's writer. If an
//! aborted writer `X` has a version in that scan, and between the scan and
//! the judgment `gc` removes `X`'s version and forgets `X`, the judgment finds
//! `X` in no set. `X` wrote before the last checkpoint, so the pre-checkpoint
//! heuristic judges `X`'s version committed at its write time, and the
//! interval rule then removes the committed version below it, which a reader
//! still reads. `gc_gate` closes this: every prune holds it shared from scan
//! to judgment, the forget holds it exclusive (`Database::prune_write_set`).
//!
//! Setup, snapshot isolation: `v0` is committed to `KEY`. `X` writes `KEY`
//! with the commit-time prune off (so its abort leaves its version for `gc`).
//! A reader `R` begins (it reads `v0`). A checkpoint runs (its mark is above
//! `X`'s write). `X` aborts. The prune is turned on, and `W` writes `v2`.
//! Two tasks:
//!
//! - a committer commits `W`, which then prunes `KEY`: the scan finds `v2`,
//!   `X`'s version and `v0`;
//! - a cleaner runs `gc`, which removes `X`'s version and forgets `X`.
//!
//! Afterwards `R` must still read `v0`, and `KEY` must read `v2`. Without the
//! shared gate in the commit-time prune, a schedule that stops the committer
//! between its scan and its judgment while `gc` runs to the end judges `X`'s
//! version committed between `v0` and `R`'s snapshot, and removes `v0`.
//!
//! The subject is the transaction manager's synchronization, which no engine
//! changes, so the model runs on one engine (as the other `gc_*` shuttle
//! models do).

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
const POOL_FRAMES: usize = 64;

fn config_with_stack() -> Config {
    let mut config = Config::new();
    // Pages are copied on the stack; shuttle's default stack overflows.
    config.stack_size = 4 * 1024 * 1024;
    config
}

fn commit_prune_scenario() {
    let dir = tempfile::tempdir().unwrap();
    let engine = BTreeEngine::new(BufferPoolManager::new(
        POOL_FRAMES,
        MemoryDiskManager::new(),
    ))
    .unwrap();
    let db = Arc::new(Database::open_with_sync_mode(dir.path(), engine, SyncMode::NoSync).unwrap());
    db.put(KEY, b"v0").unwrap();
    let x = db.begin_txn(TxnMode::ReadWrite).unwrap();
    db.txn_put(x, KEY, b"aborted").unwrap();
    let reader = db.begin_txn(TxnMode::ReadOnly).unwrap();
    db.checkpoint().unwrap();
    db.txn_abort(x).unwrap();
    db.set_commit_prune(true);
    let w = db.begin_txn(TxnMode::ReadWrite).unwrap();
    db.txn_put(w, KEY, b"v2").unwrap();

    let committer = {
        let db = db.clone();
        shuttle::thread::spawn(move || {
            db.commit_txn(w).unwrap();
        })
    };
    let cleaner = {
        let db = db.clone();
        shuttle::thread::spawn(move || {
            db.gc().unwrap();
        })
    };
    committer.join().unwrap();
    cleaner.join().unwrap();

    assert_eq!(
        db.txn_get(reader, KEY).unwrap().as_deref(),
        Some(&b"v0"[..]),
        "a prune judged a forgotten aborted writer committed and removed the reader's version"
    );
    db.commit_txn(reader).unwrap();
    assert_eq!(db.get(KEY).unwrap().as_deref(), Some(&b"v2"[..]));
}

#[test]
fn gc_commit_prune_keeps_reader_version_pct() {
    Runner::new(PctScheduler::new(3, 20_000), config_with_stack()).run(commit_prune_scenario);
}

#[test]
fn gc_commit_prune_keeps_reader_version_random() {
    Runner::new(RandomScheduler::new(5_000), config_with_stack()).run(commit_prune_scenario);
}
