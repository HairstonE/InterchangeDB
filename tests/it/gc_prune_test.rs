//! DB-74 step 3: the interval prune (`docs/plan-version-cleanup.md`, design
//! sections 2 and 3, "Verification" paths 1 and 4). `Database::gc` now prunes
//! each key by the interval rule: one version per live snapshot, plus the
//! newest committed version.
//!
//! Every test is written once and runs on every engine of the registry
//! (`testkit::for_each_engine!`) and every isolation level
//! (`testkit::for_each_isolation!`). A failure names `engine/level`.
//!
//! The thread schedules (a reader that opens while a commit and a prune run)
//! are the shuttle model in `gc_interval_shuttle.rs`.

use std::sync::Arc;

use tempfile::TempDir;

use interchangedb::database::Database;
use interchangedb::storage::StorageEngine;
use interchangedb::txn::isolation::IsolationPolicy;
use interchangedb::txn::mvcc::{encode_mvcc_key_end, encode_mvcc_key_start};
use interchangedb::txn::{TxnId, TxnMode};
use interchangedb::wal::SyncMode;
use interchangedb::Error;
use testkit::handles::Built;

type Rows = Vec<(Vec<u8>, Vec<u8>)>;

/// A WAL-enabled database over a fresh registry engine. `NoSync`: the
/// subject is visibility, not durability. Fields drop in order, so the
/// database closes before its directories go.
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

/// The key under test. A first key of another length (`FIRST`) sorts in an
/// earlier length bucket of the version key space, so a streaming scan that
/// has returned `FIRST` opens its engine scan of `KEY` only on the next
/// pull, after the prune ran (the LSM collects one engine scan per bucket).
const KEY: &[u8] = b"bb0";
const FIRST: &[u8] = b"a0";

/// Stored versions of `key` in the raw engine.
fn version_count<E: StorageEngine>(engine: &E, key: &[u8]) -> usize {
    engine
        .scan(encode_mvcc_key_start(key)..=encode_mvcc_key_end(key))
        .inspect(|row| assert!(row.is_ok()))
        .count()
}

/// Path 1, the prune contract of the design ("Verification", path 1). For
/// every history of 1 to 5 committed updates of one key and every set of
/// snapshots held between them (a read-only transaction begun after a chosen
/// subset of the commits; all 2^n subsets), `gc` must:
///
/// - leave every held snapshot reading what it read before;
/// - leave at most one version per held snapshot plus one (the newest);
/// - be idempotent: a second run removes nothing;
/// - after the snapshots end, leave exactly one version.
///
/// The simple minimum-snapshot rule (step 2) fails the bound: a snapshot
/// after the first commit kept every later version.
fn prune_contract<E: StorageEngine>(
    config: &str,
    make: fn() -> Built<E>,
    policy: &Arc<dyn IsolationPolicy>,
) {
    for updates in 1..=5usize {
        for held_after in 0..(1u32 << updates) {
            let opened = open(make(), policy.clone());
            let db = &opened.db;
            let mut snapshots: Vec<TxnId> = Vec::new();
            for update in 0..updates {
                db.put(KEY, format!("v{update}").as_bytes()).unwrap();
                if held_after & (1 << update) != 0 {
                    snapshots.push(db.begin_txn(TxnMode::ReadOnly).unwrap());
                }
            }
            let case = format!("{config}: {updates} updates, snapshots after {held_after:#b}");
            let before: Vec<Option<Vec<u8>>> = snapshots
                .iter()
                .map(|txn| db.txn_get(*txn, KEY).unwrap())
                .collect();

            db.gc().unwrap();
            for (txn, before) in snapshots.iter().zip(&before) {
                assert_eq!(
                    &db.txn_get(*txn, KEY).unwrap(),
                    before,
                    "{case}: a snapshot read changed"
                );
            }
            let kept = version_count(db.engine(), KEY);
            assert!(kept <= snapshots.len() + 1, "{case}: {kept} versions kept");
            assert_eq!(db.gc().unwrap().versions_removed, 0, "{case}: second prune");

            for txn in snapshots {
                db.commit_txn(txn).unwrap();
            }
            db.gc().unwrap();
            assert_eq!(
                version_count(db.engine(), KEY),
                1,
                "{case}: after the snapshots end"
            );
            let newest = format!("v{}", updates - 1).into_bytes();
            assert_eq!(
                db.get(KEY).unwrap(),
                Some(newest),
                "{case}: the newest value"
            );
        }
    }
}

/// Path 4, the boundary of the interval rule. A statement snapshot is the
/// oracle peek, so the next commit can draw exactly its timestamp `s`; the
/// reader does not see that commit (it read the committed map first), so it
/// still reads the version below it. The rule must keep that version, whose
/// next newer version commits at exactly `s`: the upper bound of the interval
/// is closed. With a half-open interval `c <= s < c_newer` (the design text)
/// the version is removed and the scan loses the row.
///
/// History: `v0` committed; the reader slot begins (when `in_txn`); `v1`
/// committed; a writer writes `v2` and stays open; the reader opens a scan
/// and reads `FIRST`; the writer commits (drawing `s`, checked through the
/// oracle peek); `gc` runs; the scan finishes.
///
/// Readers: a scan outside a transaction, and a scan inside one. Inside a
/// read-committed transaction the scan reads at a fresh snapshot, not at the
/// transaction's registered `begin_ts`, so this also checks that such a scan
/// registers its own snapshot (design section 5: "every statement registers
/// a snapshot"). Under snapshot isolation the transaction reads `v0`.
fn commit_at_snapshot_scenario<E: StorageEngine>(
    config: &str,
    built: Built<E>,
    policy: Arc<dyn IsolationPolicy>,
    in_txn: bool,
) {
    let snapshot_isolation = policy.name() == "si";
    let opened = open(built, policy);
    let db = &opened.db;
    db.put(FIRST, b"first").unwrap();
    db.put(KEY, b"v0").unwrap();
    let reader = if in_txn {
        db.begin_txn(TxnMode::ReadOnly).unwrap()
    } else {
        TxnId::AUTO_COMMIT
    };
    db.put(KEY, b"v1").unwrap();
    let writer = db.begin_txn(TxnMode::ReadWrite).unwrap();
    db.txn_put(writer, KEY, b"v2").unwrap();

    let peek = db.gc_status().unwrap().current_timestamp;
    let handle = db.txn_engine_handle(reader).unwrap();
    let mut scan = handle.scan(..);
    let first = scan.next().expect("a first row").unwrap();
    assert_eq!(first, (FIRST.to_vec(), b"first".to_vec()), "{config}");
    assert_eq!(
        db.gc_status().unwrap().current_timestamp,
        peek,
        "{config}: a scan draws no timestamp"
    );
    db.commit_txn(writer).unwrap();
    assert_eq!(
        db.gc_status().unwrap().current_timestamp.0,
        peek.0 + 1,
        "{config}: the commit drew the oracle peek, the scan's snapshot"
    );

    db.gc().unwrap();

    let rest: Rows = scan.map(|row| row.unwrap()).collect();
    let expected: &[u8] = if in_txn && snapshot_isolation {
        b"v0"
    } else {
        b"v1"
    };
    assert_eq!(
        rest,
        vec![(KEY.to_vec(), expected.to_vec())],
        "{config}: cleanup removed the version a running scan reads"
    );
}

/// Path 4, the claim of design section 2, "Pruned committed-map entries":
/// a checkpoint drops committed-map entries at or below
/// `min(checkpoint_ts, oldest snapshot)`, and their versions are then judged
/// by write time. That is safe only if the bound is below every live
/// snapshot, statement snapshots included.
///
/// A writer writes `v1` (write time `w`), a statement scan opens (`s > w`),
/// the writer commits (`c >= s`, so the scan does not see `v1`). A
/// checkpoint follows, then `gc`. If the checkpoint ignores the statement
/// snapshot, it drops the writer's entry, `gc` judges `v1` committed at
/// `w < s`, and removes `v0`, which the scan still reads.
fn checkpoint_under_statement_scenario<E: StorageEngine>(
    config: &str,
    built: Built<E>,
    policy: Arc<dyn IsolationPolicy>,
) {
    let opened = open(built, policy);
    let db = &opened.db;
    db.put(FIRST, b"first").unwrap();
    db.put(KEY, b"v0").unwrap();
    let writer = db.begin_txn(TxnMode::ReadWrite).unwrap();
    db.txn_put(writer, KEY, b"v1").unwrap();

    let handle = db.txn_engine_handle(TxnId::AUTO_COMMIT).unwrap();
    let mut scan = handle.scan(..);
    assert_eq!(
        scan.next().expect("a first row").unwrap().0,
        FIRST,
        "{config}"
    );
    db.commit_txn(writer).unwrap();
    db.checkpoint().unwrap();
    db.gc().unwrap();

    let rest: Rows = scan.map(|row| row.unwrap()).collect();
    assert_eq!(
        rest,
        vec![(KEY.to_vec(), b"v0".to_vec())],
        "{config}: cleanup after a checkpoint removed the version a running scan reads"
    );
}

/// Path 4: versions whose committed-map entries a checkpoint dropped are
/// judged by write time (the pre-checkpoint heuristic, design section 2),
/// so they are still pruned. Without the heuristic they would look like
/// running writers and stay forever.
fn pruned_after_checkpoint_scenario<E: StorageEngine>(
    config: &str,
    built: Built<E>,
    policy: Arc<dyn IsolationPolicy>,
) {
    let opened = open(built, policy);
    let db = &opened.db;
    for update in 0..4 {
        db.put(KEY, format!("v{update}").as_bytes()).unwrap();
    }
    db.checkpoint().unwrap();
    assert_eq!(
        db.gc_status().unwrap().committed_txns_tracked,
        0,
        "{config}: entries dropped"
    );

    let stats = db.gc().unwrap();
    assert_eq!(stats.versions_removed, 3, "{config}");
    assert_eq!(version_count(db.engine(), KEY), 1, "{config}");
    assert_eq!(
        db.get(KEY).unwrap().as_deref(),
        Some(&b"v3"[..]),
        "{config}"
    );
}

/// Path 4, gate review blocker of DB-74. A writer `W` that is still running
/// and wrote before the last checkpoint is not in the committed map, and its
/// write time is at or below `checkpoint_ts`. The pre-checkpoint heuristic
/// must not judge it committed: if it did, the interval rule would treat
/// `W`'s version as the newer version, delete the committed `v0` below it,
/// and when `W` aborts the key's committed value is gone.
///
/// History: `v0` committed (before `W` begins when `v0_first`, otherwise
/// after, which only read committed allows: snapshot isolation rejects
/// `W`'s write as a conflict); `W` writes `v1`; a checkpoint; `gc`; `W`
/// aborts; `gc`. The key must read `v0` throughout, and keep a version.
///
/// Snapshot isolation reaches this state only with `v0_first`; then `W`'s
/// own registered `begin_ts` lies between `v0` and `W`'s write, so the rule
/// keeps `v0` even with the misjudged writer. The case runs on both levels
/// anyway.
fn running_writer_after_checkpoint_scenario<E: StorageEngine>(
    config: &str,
    built: Built<E>,
    policy: Arc<dyn IsolationPolicy>,
    v0_first: bool,
) {
    let opened = open(built, policy);
    let db = &opened.db;
    if v0_first {
        db.put(KEY, b"v0").unwrap();
    }
    let writer = db.begin_txn(TxnMode::ReadWrite).unwrap();
    if !v0_first {
        db.put(KEY, b"v0").unwrap();
    }
    db.txn_put(writer, KEY, b"v1").unwrap();
    db.checkpoint().unwrap();

    db.gc().unwrap();
    assert_eq!(
        db.get(KEY).unwrap().as_deref(),
        Some(&b"v0"[..]),
        "{config}: before the abort"
    );
    db.txn_abort(writer).unwrap();
    db.gc().unwrap();
    assert_eq!(
        db.get(KEY).unwrap().as_deref(),
        Some(&b"v0"[..]),
        "{config}: the committed value was lost when the running writer aborted"
    );
    assert_eq!(version_count(db.engine(), KEY), 1, "{config}");
}

/// Path 4: the aborted-id pass folded into the prune. An aborted write is
/// removed and its writer forgotten. An aborted delete leaves a tombstone,
/// which step 3 keeps (tombstones wait for step 5), so its writer stays
/// tracked; the row stays invisible.
fn aborted_writers_scenario<E: StorageEngine>(
    config: &str,
    built: Built<E>,
    policy: Arc<dyn IsolationPolicy>,
) {
    let opened = open(built, policy);
    let db = &opened.db;
    db.put(KEY, b"v0").unwrap();
    let put = db.begin_txn(TxnMode::ReadWrite).unwrap();
    db.txn_put(put, b"ghost", b"never").unwrap();
    db.txn_abort(put).unwrap();
    assert_eq!(db.gc_status().unwrap().aborted_txns_tracked, 1, "{config}");

    let stats = db.gc().unwrap();
    assert_eq!(stats.versions_removed, 1, "{config}: the aborted write");
    assert_eq!(
        db.gc_status().unwrap().aborted_txns_tracked,
        0,
        "{config}: forgotten"
    );
    assert_eq!(version_count(db.engine(), b"ghost"), 0, "{config}");

    let delete = db.begin_txn(TxnMode::ReadWrite).unwrap();
    db.txn_delete(delete, KEY).unwrap();
    db.txn_abort(delete).unwrap();
    let stats = db.gc().unwrap();
    assert_eq!(
        stats.versions_removed, 0,
        "{config}: the aborted tombstone stays"
    );
    assert_eq!(
        db.gc_status().unwrap().aborted_txns_tracked,
        1,
        "{config}: still tracked"
    );
    assert_eq!(
        db.get(KEY).unwrap().as_deref(),
        Some(&b"v0"[..]),
        "{config}"
    );
}

/// DB-82: histories of one key for the tombstone contract, oldest first, one
/// commit each: a value, or `None` for a delete. They cover a delete of a
/// value, a delete after several values, a key re-inserted after its delete,
/// two deletes with a re-insert between them, and a delete of a key that was
/// never written.
const TOMBSTONE_HISTORIES: [&[Option<&str>]; 5] = [
    &[Some("v0"), None],
    &[Some("v0"), Some("v1"), None],
    &[Some("v0"), None, Some("v1")],
    &[Some("v0"), None, Some("v1"), None],
    &[None],
];

/// The versions of a history that `gc` keeps (design section 2), when
/// transactions that began after `held` commits each (0 to the history
/// length) are live. Each one keeps the version it reads, and the newest
/// version stays, except a newest tombstone whose commit is below every
/// snapshot. A value no snapshot needs goes. A tombstone no snapshot needs
/// goes only after a checkpoint, and only if every older version goes.
fn tombstone_model_kept(history: &[Option<&str>], held: &[usize], checkpointed: bool) -> usize {
    let newest = history.len() - 1;
    let mut needed = vec![false; history.len()];
    for commits in held {
        if *commits > 0 {
            needed[commits - 1] = true;
        }
    }
    // A snapshot that reads the newest tombstone reads "deleted" with it and
    // nothing without it, so only one that began before it needs it.
    needed[newest] = !(history[newest].is_none() && held.iter().all(|commits| *commits > newest));
    let mut older_all_removed = true;
    let mut kept = 0;
    for (index, write) in history.iter().enumerate() {
        let removed = !needed[index] && (write.is_some() || (checkpointed && older_all_removed));
        older_all_removed &= removed;
        kept += usize::from(!removed);
    }
    kept
}

/// Path 1, the tombstone contract (DB-82, design section 2, "Tombstones").
/// For every history in [`TOMBSTONE_HISTORIES`], every set of transactions
/// held between its commits (one begun after each chosen commit count,
/// including before the first commit; all subsets), and with and without a
/// checkpoint after the history, `gc` must:
///
/// - leave every held snapshot reading what it read before, "deleted"
///   included;
/// - keep exactly the versions of [`tombstone_model_kept`]: a tombstone goes
///   only below the checkpoint, only after every older version, and only if
///   no snapshot reads it or began before it (the snapshot condition);
/// - leave first-committer-wins as it was: under snapshot isolation, a held
///   transaction that began before the last commit still conflicts on a
///   write of the key, also when no version it reads is left;
/// - after the snapshots end, keep the newest value or nothing (a deleted
///   key, after the checkpoint), and a re-insert after that reads back.
///
/// Without the snapshot condition, a transaction begun before the first
/// commit keeps nothing (it reads no version), the tombstone goes, and its
/// write no longer conflicts.
fn tombstone_contract<E: StorageEngine>(
    config: &str,
    make: fn() -> Built<E>,
    policy: &Arc<dyn IsolationPolicy>,
) {
    let snapshot_isolation = policy.name() == "si";
    for history in TOMBSTONE_HISTORIES {
        for held_after in 0..(1u32 << (history.len() + 1)) {
            for checkpointed in [false, true] {
                let opened = open(make(), policy.clone());
                let db = &opened.db;
                let mut held: Vec<(usize, TxnId)> = Vec::new();
                for commits in 0..=history.len() {
                    if held_after & (1 << commits) != 0 {
                        held.push((commits, db.begin_txn(TxnMode::ReadWrite).unwrap()));
                    }
                    match history.get(commits) {
                        Some(Some(value)) => db.put(KEY, value.as_bytes()).unwrap(),
                        Some(None) => db.delete(KEY).unwrap(),
                        None => {}
                    }
                }
                if checkpointed {
                    db.checkpoint().unwrap();
                }
                let case = format!(
                    "{config}: history {history:?}, held after {held_after:#b}, checkpoint {checkpointed}"
                );
                let before: Vec<Option<Vec<u8>>> = held
                    .iter()
                    .map(|(_, txn)| db.txn_get(*txn, KEY).unwrap())
                    .collect();

                db.gc().unwrap();
                for ((_, txn), before) in held.iter().zip(&before) {
                    assert_eq!(
                        &db.txn_get(*txn, KEY).unwrap(),
                        before,
                        "{case}: a snapshot read changed"
                    );
                }
                let commits_held: Vec<usize> = held.iter().map(|(commits, _)| *commits).collect();
                assert_eq!(
                    version_count(db.engine(), KEY),
                    tombstone_model_kept(history, &commits_held, checkpointed),
                    "{case}: versions kept"
                );
                for (commits, txn) in held {
                    let conflict = snapshot_isolation && commits < history.len();
                    match db.txn_put(txn, KEY, b"held") {
                        Ok(()) => assert!(!conflict, "{case}: a write conflict was missed"),
                        Err(Error::WriteConflict { .. }) => {
                            assert!(conflict, "{case}: a write conflict without cause")
                        }
                        Err(error) => panic!("{case}: write failed: {error}"),
                    }
                    db.txn_abort(txn).unwrap();
                }

                db.gc().unwrap();
                let newest = history[history.len() - 1];
                assert_eq!(
                    version_count(db.engine(), KEY),
                    tombstone_model_kept(history, &[], checkpointed),
                    "{case}: versions after the snapshots end"
                );
                assert_eq!(
                    db.get(KEY).unwrap().as_deref(),
                    newest.map(str::as_bytes),
                    "{case}: the newest value"
                );
                db.put(KEY, b"again").unwrap();
                assert_eq!(
                    db.get(KEY).unwrap().as_deref(),
                    Some(&b"again"[..]),
                    "{case}: a re-insert"
                );
            }
        }
    }
}

/// Path 4: an aborted delete's tombstone below the last checkpoint goes, and
/// its writer is then forgotten (only `gc` forgets, under the exclusive
/// gate). Above the checkpoint it stays: `gc_forgets_aborted_writers_with_no_versions`.
fn aborted_tombstone_below_checkpoint_scenario<E: StorageEngine>(
    config: &str,
    built: Built<E>,
    policy: Arc<dyn IsolationPolicy>,
) {
    let opened = open(built, policy);
    let db = &opened.db;
    db.put(KEY, b"v0").unwrap();
    let delete = db.begin_txn(TxnMode::ReadWrite).unwrap();
    db.txn_delete(delete, KEY).unwrap();
    db.txn_abort(delete).unwrap();
    db.checkpoint().unwrap();

    let stats = db.gc().unwrap();
    assert_eq!(stats.versions_removed, 1, "{config}");
    assert_eq!(stats.tombstones_removed, 1, "{config}");
    assert_eq!(
        db.gc_status().unwrap().aborted_txns_tracked,
        0,
        "{config}: forgotten"
    );
    assert_eq!(version_count(db.engine(), KEY), 1, "{config}");
    assert_eq!(
        db.get(KEY).unwrap().as_deref(),
        Some(&b"v0"[..]),
        "{config}"
    );
}

macro_rules! engine_tests {
    ($engine:ident, $ty:ty, $ctor:path) => {
        mod $engine {
            use super::*;

            #[test]
            fn gc_tombstone_contract() {
                for (level, policy) in isolation_levels() {
                    let config = format!("{}/{level}", stringify!($engine));
                    tombstone_contract(&config, $ctor, &policy);
                }
            }

            #[test]
            fn gc_removes_aborted_tombstone_below_checkpoint() {
                for (level, policy) in isolation_levels() {
                    let config = format!("{}/{level}", stringify!($engine));
                    aborted_tombstone_below_checkpoint_scenario(&config, $ctor(), policy);
                }
            }

            #[test]
            fn gc_prune_contract() {
                for (level, policy) in isolation_levels() {
                    let config = format!("{}/{level}", stringify!($engine));
                    prune_contract(&config, $ctor, &policy);
                }
            }

            #[test]
            fn gc_keeps_version_below_commit_at_snapshot() {
                for (level, policy) in isolation_levels() {
                    for in_txn in [false, true] {
                        let config = format!("{}/{level}/in_txn={in_txn}", stringify!($engine));
                        commit_at_snapshot_scenario(&config, $ctor(), policy.clone(), in_txn);
                    }
                }
            }

            #[test]
            fn gc_after_checkpoint_keeps_statement_snapshot_version() {
                for (level, policy) in isolation_levels() {
                    let config = format!("{}/{level}", stringify!($engine));
                    checkpoint_under_statement_scenario(&config, $ctor(), policy);
                }
            }

            #[test]
            fn gc_prunes_versions_whose_entries_a_checkpoint_dropped() {
                for (level, policy) in isolation_levels() {
                    let config = format!("{}/{level}", stringify!($engine));
                    pruned_after_checkpoint_scenario(&config, $ctor(), policy);
                }
            }

            #[test]
            fn gc_keeps_committed_version_below_running_writer_after_checkpoint() {
                for (level, policy) in isolation_levels() {
                    for v0_first in [false, true] {
                        if !v0_first && policy.name() == "si" {
                            continue; // A write conflict under snapshot isolation.
                        }
                        let config = format!("{}/{level}/v0_first={v0_first}", stringify!($engine));
                        running_writer_after_checkpoint_scenario(
                            &config,
                            $ctor(),
                            policy.clone(),
                            v0_first,
                        );
                    }
                }
            }

            #[test]
            fn gc_forgets_aborted_writers_with_no_versions() {
                for (level, policy) in isolation_levels() {
                    let config = format!("{}/{level}", stringify!($engine));
                    aborted_writers_scenario(&config, $ctor(), policy);
                }
            }
        }
    };
}

testkit::for_each_engine!(engine_tests);
