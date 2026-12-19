//! DB-78, version cleanup step 4: the commit-time prune
//! (`docs/plan-version-cleanup.md`, section 4, trigger A). With
//! `Database::set_commit_prune(true)`, a transaction records the keys it
//! writes, and its commit or abort prunes them with the rule of `gc`. No test
//! here calls `gc` before its main assertions: what they check is the work of
//! the commit and abort paths alone.
//!
//! Every test is written once and runs on every engine of the registry
//! (`testkit::for_each_engine!`) and every isolation level
//! (`testkit::for_each_isolation!`). A failure names `engine/level`.
//! Verification path 1 (conformance contracts). The property test over a
//! full-history model is path 4 (`gc_snapshot_test.rs`), the thread
//! schedules against `gc` are path 6 (`gc_commit_prune_shuttle.rs`).

use std::sync::Arc;

use tempfile::TempDir;

use interchangedb::database::Database;
use interchangedb::storage::StorageEngine;
use interchangedb::txn::isolation::IsolationPolicy;
use interchangedb::txn::mvcc::{encode_mvcc_key_end, encode_mvcc_key_start};
use interchangedb::txn::{TxnId, TxnMode, MAX_WRITE_SET_KEYS};
use interchangedb::wal::SyncMode;
use testkit::handles::Built;

/// A WAL-enabled database over a fresh registry engine, with the commit-time
/// prune on. `NoSync`: the subject is cleanup, not durability. Fields drop in
/// order, so the database closes before its directories go.
struct Opened<E: StorageEngine> {
    db: Database<E>,
    _wal_dir: TempDir,
    _engine_dir: Option<TempDir>,
}

fn open<E: StorageEngine>(built: Built<E>, policy: Arc<dyn IsolationPolicy>) -> Opened<E> {
    let (engine, engine_dir) = built.into_parts();
    let wal_dir = tempfile::tempdir().unwrap();
    let db = Database::open_with_isolation_and_sync_mode(
        wal_dir.path(),
        engine,
        policy,
        SyncMode::NoSync,
    )
    .unwrap();
    db.set_commit_prune(true);
    Opened {
        db,
        _wal_dir: wal_dir,
        _engine_dir: engine_dir,
    }
}

/// Every isolation level of the registry, by name.
fn isolation_levels() -> Vec<(&'static str, Arc<dyn IsolationPolicy>)> {
    let mut levels = Vec::new();
    macro_rules! push_level {
        ($name:ident, $ctor:path) => {
            levels.push((stringify!($name), $ctor()));
        };
    }
    testkit::for_each_isolation!(push_level);
    assert!(levels.len() >= 2, "the isolation registry lists SI and RC");
    levels
}

const KEY: &[u8] = b"key";

/// Stored versions of `key` in the raw engine.
fn version_count<E: StorageEngine>(engine: &E, key: &[u8]) -> usize {
    engine
        .scan(encode_mvcc_key_start(key)..=encode_mvcc_key_end(key))
        .inspect(|row| assert!(row.is_ok()))
        .count()
}

fn value(update: usize) -> Vec<u8> {
    format!("v{update}").into_bytes()
}

/// Updates in the no-reader part of the contract.
const UPDATES_WITHOUT_READER: usize = 40;

/// The contract of the commit-time prune.
///
/// 1. No reader: after each of `UPDATES_WITHOUT_READER` committed updates of
///    one key, auto-commit and explicit transactions alternating, the key
///    holds one version, the newest. Without the prune it holds one per
///    update.
/// 2. Held readers: for every history of 1 to 5 updates and every set of
///    read-only transactions begun between them (all 2^n subsets), after the
///    last commit the key holds exactly the versions the interval rule needs:
///    the one each reader's registered snapshot reads, plus the newest. Each
///    reader still reads its value: the version at its begin under snapshot
///    isolation, the newest under read committed (a fresh snapshot per read).
///    When the readers end, the next commit leaves one version.
fn commit_prune_contract<E: StorageEngine>(
    config: &str,
    make: fn() -> Built<E>,
    policy: &Arc<dyn IsolationPolicy>,
) {
    let snapshot_isolation = policy.name() == "si";
    let opened = open(make(), policy.clone());
    let db = &opened.db;
    for update in 0..UPDATES_WITHOUT_READER {
        if update % 2 == 0 {
            db.put(KEY, &value(update)).unwrap();
        } else {
            let txn = db.begin_txn(TxnMode::ReadWrite).unwrap();
            db.txn_put(txn, KEY, &value(update)).unwrap();
            db.commit_txn(txn).unwrap();
        }
        assert_eq!(
            version_count(db.engine(), KEY),
            1,
            "{config}: no reader, after update {update}"
        );
    }

    for updates in 1..=5usize {
        for held_after in 0..(1u32 << updates) {
            let opened = open(make(), policy.clone());
            let db = &opened.db;
            let mut readers: Vec<(TxnId, usize)> = Vec::new();
            for update in 0..updates {
                db.put(KEY, &value(update)).unwrap();
                if held_after & (1 << update) != 0 {
                    readers.push((db.begin_txn(TxnMode::ReadOnly).unwrap(), update));
                }
            }
            let case = format!("{config}: {updates} updates, readers after {held_after:#b}");
            let newest = updates - 1;
            let mut needed: Vec<usize> = readers.iter().map(|(_, update)| *update).collect();
            needed.push(newest);
            needed.dedup();
            assert_eq!(
                version_count(db.engine(), KEY),
                needed.len(),
                "{case}: versions kept"
            );
            for (txn, update) in &readers {
                let expected = if snapshot_isolation { *update } else { newest };
                assert_eq!(
                    db.txn_get(*txn, KEY).unwrap(),
                    Some(value(expected)),
                    "{case}: the reader after update {update}"
                );
            }
            for (txn, _) in readers {
                db.commit_txn(txn).unwrap();
            }
            db.put(KEY, &value(updates)).unwrap();
            assert_eq!(
                version_count(db.engine(), KEY),
                1,
                "{case}: after the readers end"
            );
        }
    }
}

/// The abort path prunes the aborted versions. A put that aborts leaves no
/// version of a new key and only the committed version of an old one. A
/// delete that aborts leaves its tombstone (tombstones wait for design step
/// 5), and the key still reads its committed value. The aborted writers stay
/// tracked until `gc` forgets them (only `gc` forgets, see
/// `Database::prune_write_set`).
fn abort_prune_scenario<E: StorageEngine>(
    config: &str,
    built: Built<E>,
    policy: Arc<dyn IsolationPolicy>,
) {
    let opened = open(built, policy);
    let db = &opened.db;
    db.put(KEY, b"v0").unwrap();

    let put = db.begin_txn(TxnMode::ReadWrite).unwrap();
    db.txn_put(put, b"ghost", b"never").unwrap();
    db.txn_put(put, KEY, b"never").unwrap();
    db.txn_abort(put).unwrap();
    assert_eq!(version_count(db.engine(), b"ghost"), 0, "{config}: new key");
    assert_eq!(version_count(db.engine(), KEY), 1, "{config}: old key");

    let delete = db.begin_txn(TxnMode::ReadWrite).unwrap();
    db.txn_delete(delete, KEY).unwrap();
    db.txn_abort(delete).unwrap();
    assert_eq!(
        version_count(db.engine(), KEY),
        2,
        "{config}: the aborted tombstone stays"
    );
    assert_eq!(
        db.get(KEY).unwrap().as_deref(),
        Some(&b"v0"[..]),
        "{config}"
    );
    assert_eq!(db.gc_status().unwrap().aborted_txns_tracked, 2, "{config}");
    let stats = db.gc().unwrap();
    assert_eq!(stats.versions_removed, 0, "{config}: nothing left for gc");
    assert_eq!(
        db.gc_status().unwrap().aborted_txns_tracked,
        1,
        "{config}: gc forgets the writer with no version left"
    );
}

/// Keys past the write set bound in one transaction.
const KEYS_PAST_BOUND: usize = 20;

/// The write set bound (design section 9). Two transactions each write the
/// same `MAX_WRITE_SET_KEYS + KEYS_PAST_BOUND` keys, in descending order. The
/// second one's commit prunes the first `MAX_WRITE_SET_KEYS` keys it wrote
/// (the largest) to one version, and leaves the `KEYS_PAST_BOUND` smallest,
/// written last, with two. Both transactions count as an overflow. A later
/// `gc` removes exactly the versions the bound left.
fn write_set_bound_scenario<E: StorageEngine>(
    config: &str,
    built: Built<E>,
    policy: Arc<dyn IsolationPolicy>,
) {
    let opened = open(built, policy);
    let db = &opened.db;
    let key = |index: usize| format!("k{index:05}").into_bytes();
    let keys = MAX_WRITE_SET_KEYS + KEYS_PAST_BOUND;
    for round in 0..2 {
        let txn = db.begin_txn(TxnMode::ReadWrite).unwrap();
        for index in (0..keys).rev() {
            db.txn_put(txn, &key(index), &value(round)).unwrap();
        }
        db.commit_txn(txn).unwrap();
    }
    for index in 0..keys {
        let expected = if index < KEYS_PAST_BOUND { 2 } else { 1 };
        assert_eq!(
            version_count(db.engine(), &key(index)),
            expected,
            "{config}: versions of key {index}"
        );
    }
    assert_eq!(db.gc_status().unwrap().write_set_overflows, 2, "{config}");
    let stats = db.gc().unwrap();
    assert_eq!(
        stats.versions_removed, KEYS_PAST_BOUND as u64,
        "{config}: gc removes what the bound left"
    );
    assert_eq!(
        db.get(&key(0)).unwrap(),
        Some(value(1)),
        "{config}: the newest value"
    );
}

macro_rules! engine_tests {
    ($engine:ident, $ty:ty, $ctor:path) => {
        mod $engine {
            use super::*;

            #[test]
            fn commit_prune_contract_holds() {
                for (level, policy) in isolation_levels() {
                    let config = format!("{}/{level}", stringify!($engine));
                    commit_prune_contract(&config, $ctor, &policy);
                }
            }

            #[test]
            fn abort_prunes_the_aborted_versions() {
                for (level, policy) in isolation_levels() {
                    let config = format!("{}/{level}", stringify!($engine));
                    abort_prune_scenario(&config, $ctor(), policy);
                }
            }

            #[test]
            fn write_set_bound_leaves_the_rest_to_gc() {
                for (level, policy) in isolation_levels() {
                    let config = format!("{}/{level}", stringify!($engine));
                    write_set_bound_scenario(&config, $ctor(), policy);
                }
            }
        }
    };
}

testkit::for_each_engine!(engine_tests);
