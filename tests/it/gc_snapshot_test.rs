//! DB-63 step 2: version cleanup (`Database::gc`) must never remove a version
//! that a live snapshot can still read. Design: `docs/plan-version-cleanup.md`,
//! sections "Three bugs in the current cleanup" and "Verification".
//!
//! Every test here is written once and runs on every engine of the registry
//! (`testkit::for_each_engine!`); the tests whose subject depends on the
//! isolation level also run on every level (`testkit::for_each_isolation!`).
//! A failure names the configuration as `engine/level`.
//!
//! Bug 2 (the watermark sampled in the wrong order) needs a thread schedule;
//! its regression test is the shuttle model in `gc_registry_shuttle.rs`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use proptest::prelude::*;
use tempfile::TempDir;

use interchangedb::database::Database;
use interchangedb::storage::StorageEngine;
use interchangedb::txn::isolation::{IsolationPolicy, SnapshotIsolation};
use interchangedb::txn::mvcc::{
    decode_mvcc_key, decode_mvcc_value, encode_mvcc_key_end, encode_mvcc_key_start, MvccValue,
};
use interchangedb::txn::{TxnId, TxnMode};
use interchangedb::wal::SyncMode;
use interchangedb::Error;
use testkit::handles::Built;
use testkit::workload::{txn_op_strategy, TxnOp};

type Rows = Vec<(Vec<u8>, Vec<u8>)>;
/// A write: the value, or `None` for a delete.
type Write = Option<Vec<u8>>;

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

const KEY: &[u8] = b"key";

/// Bug 1, named regression (path 4). Cleanup judged a version by its write
/// time, not its commit time. A writer writes v1, a reader begins, then the
/// writer commits: v1's write timestamp is below the reader's snapshot, its
/// commit timestamp above it. The reader must still read v0. Before the fix,
/// `gc` kept v1 as "the newest committed version below the watermark" and
/// deleted v0, so the reader read nothing.
///
/// Snapshot isolation only: a read-committed reader reads at a fresh
/// timestamp and sees v1, so the scenario has no teeth there.
fn commit_time_scenario<E: StorageEngine>(config: &str, built: Built<E>) {
    let opened = open(built, Arc::new(SnapshotIsolation));
    let db = &opened.db;
    db.put(KEY, b"v0").unwrap();
    let writer = db.begin_txn(TxnMode::ReadWrite).unwrap();
    db.txn_put(writer, KEY, b"v1").unwrap();
    let reader = db.begin_txn(TxnMode::ReadOnly).unwrap();
    db.commit_txn(writer).unwrap();

    db.gc().unwrap();

    assert_eq!(
        db.txn_get(reader, KEY).unwrap().as_deref(),
        Some(&b"v0"[..]),
        "{config}: cleanup removed the version the reader's snapshot reads"
    );
    db.commit_txn(reader).unwrap();
    assert_eq!(
        db.get(KEY).unwrap().as_deref(),
        Some(&b"v1"[..]),
        "{config}: the newest committed version must survive cleanup"
    );
}

/// Bug 3, named regression (path 4). A read outside a transaction
/// (`AUTO_COMMIT`) was not registered, so cleanup did not hold its snapshot.
/// An auto-commit scan is started and partly read; every row is then updated
/// twice and cleanup runs; the scan finishes and must return the old rows.
///
/// The keys have two lengths, so the streaming MVCC scan opens a second
/// engine scan (one per key-length bucket) after cleanup ran. That makes the
/// loss visible on both engines (the LSM collects one engine scan up front).
fn auto_commit_scan_scenario<E: StorageEngine>(
    config: &str,
    built: Built<E>,
    policy: Arc<dyn IsolationPolicy>,
) {
    let opened = open(built, policy);
    let db = &opened.db;
    let keys: [&[u8]; 4] = [b"a0", b"a1", b"bb0", b"bb1"];
    for key in keys {
        db.put(key, b"old").unwrap();
    }
    let handle = db.txn_engine_handle(TxnId::AUTO_COMMIT).unwrap();
    let mut scan = handle.scan(..);
    let first = scan.next().expect("a first row").unwrap();
    assert_eq!(first, (b"a0".to_vec(), b"old".to_vec()), "{config}");

    for value in [&b"new1"[..], b"new2"] {
        for key in keys {
            db.put(key, value).unwrap();
        }
    }
    db.gc().unwrap();

    let rest: Rows = scan.map(|row| row.unwrap()).collect();
    let expected: Rows = keys[1..]
        .iter()
        .map(|key| (key.to_vec(), b"old".to_vec()))
        .collect();
    assert_eq!(
        rest, expected,
        "{config}: cleanup removed rows under a running auto-commit scan"
    );
}

// ---------------------------------------------------------------------------
// Path 4: property test against a full-history model.
// ---------------------------------------------------------------------------

/// The oracle: every committed write of every key, in commit order, plus the
/// open transactions. A snapshot is a commit count; it reads, per key, the
/// last write committed at or before that count.
#[derive(Default)]
struct Model {
    /// key -> (commit number, value or `None` for a delete), ascending.
    history: BTreeMap<Vec<u8>, Vec<(u64, Write)>>,
    commits: u64,
}

impl Model {
    fn read_at(&self, key: &[u8], snapshot: u64) -> Option<Vec<u8>> {
        let versions = self.history.get(key)?;
        let (_, value) = versions.iter().rev().find(|(n, _)| *n <= snapshot)?;
        value.clone()
    }

    fn rows_at(&self, snapshot: u64, own: &BTreeMap<Vec<u8>, Write>) -> Rows {
        let mut keys: Vec<&Vec<u8>> = self.history.keys().chain(own.keys()).collect();
        keys.sort();
        keys.dedup();
        keys.into_iter()
            .filter_map(|key| {
                let value = match own.get(key) {
                    Some(value) => value.clone(),
                    None => self.read_at(key, snapshot),
                };
                value.map(|value| (key.clone(), value))
            })
            .collect()
    }

    /// DB-74 step 3: how many committed values of `key` the interval prune
    /// keeps when the snapshots `held` (commit counts) are live and nothing
    /// commits during the prune: the version each held snapshot reads, and
    /// the newest. Deletes count as tombstones, which stay, so they are not
    /// values.
    fn kept_values(&self, key: &[u8], held: &[u64]) -> usize {
        let Some(versions) = self.history.get(key) else {
            return 0;
        };
        let mut kept: BTreeSet<usize> = BTreeSet::from([versions.len() - 1]);
        for snapshot in held {
            if let Some(index) = versions.iter().rposition(|(n, _)| n <= snapshot) {
                kept.insert(index);
            }
        }
        kept.into_iter()
            .filter(|index| versions[*index].1.is_some())
            .count()
    }

    fn commit(&mut self, writes: BTreeMap<Vec<u8>, Write>) {
        self.commits += 1;
        for (key, value) in writes {
            self.history
                .entry(key)
                .or_default()
                .push((self.commits, value));
        }
    }
}

/// One open transaction: its id, its snapshot (commit count at begin), its
/// writes (which also are the keys it holds X-locks on).
struct Open {
    txn: TxnId,
    begin: u64,
    writes: BTreeMap<Vec<u8>, Write>,
}

struct Run<'a, E: StorageEngine> {
    db: &'a Database<E>,
    config: &'a str,
    snapshot_isolation: bool,
    model: Model,
    slots: Vec<Option<Open>>,
    mid_scan_writes: u64,
    /// DB-78: the commit-time prune is on.
    commit_prune: bool,
}

impl<E: StorageEngine> Run<'_, E> {
    /// The snapshot a read in `slot` uses now: SI reads at begin, RC and
    /// auto-commit at the latest commit.
    fn snapshot(&self, slot: usize) -> u64 {
        match &self.slots[slot] {
            Some(open) if self.snapshot_isolation => open.begin,
            _ => self.model.commits,
        }
    }

    fn locked(&self, key: &[u8]) -> bool {
        self.slots
            .iter()
            .flatten()
            .any(|open| open.writes.contains_key(key))
    }

    fn write(&mut self, slot: usize, key: &[u8], value: Option<&[u8]>) {
        let Some(open) = &self.slots[slot] else {
            return;
        };
        let txn = open.txn;
        let held_by_me = open.writes.contains_key(key);
        if self.locked(key) && !held_by_me {
            return; // It would wait on another slot's lock.
        }
        // SI first-committer-wins: a commit of this key after our begin.
        let conflict = self.snapshot_isolation
            && self
                .model
                .history
                .get(key)
                .is_some_and(|versions| versions.last().is_some_and(|(n, _)| *n > open.begin));
        let result = match value {
            Some(value) => self.db.txn_put(txn, key, value),
            None => self.db.txn_delete(txn, key),
        };
        match result {
            Ok(()) => {
                assert!(
                    !conflict,
                    "{}: a write-write conflict was missed",
                    self.config
                );
                let open = self.slots[slot].as_mut().unwrap();
                open.writes.insert(key.to_vec(), value.map(<[u8]>::to_vec));
            }
            Err(Error::WriteConflict { .. }) => {
                assert!(conflict, "{}: a write conflict without cause", self.config);
                self.db.txn_abort(txn).unwrap();
                self.slots[slot] = None;
            }
            Err(error) => panic!("{}: write failed: {error}", self.config),
        }
    }

    /// A single-statement write; skipped if a slot holds the key's lock.
    fn auto_put(&mut self, key: &[u8], value: &[u8]) {
        if self.locked(key) {
            return;
        }
        self.db.put(key, value).unwrap();
        self.model
            .commit(BTreeMap::from([(key.to_vec(), Some(value.to_vec()))]));
    }

    fn txn_of(&self, slot: usize) -> TxnId {
        self.slots[slot]
            .as_ref()
            .map_or(TxnId::AUTO_COMMIT, |open| open.txn)
    }

    fn own_writes(&self, slot: usize) -> BTreeMap<Vec<u8>, Write> {
        self.slots[slot]
            .as_ref()
            .map_or_else(BTreeMap::new, |open| open.writes.clone())
    }

    fn read(&self, slot: usize, key: &[u8]) {
        let expected = match self.own_writes(slot).get(key) {
            Some(value) => value.clone(),
            None => self.model.read_at(key, self.snapshot(slot)),
        };
        let txn = self.txn_of(slot);
        let actual = if txn == TxnId::AUTO_COMMIT {
            self.db.get(key).unwrap()
        } else {
            self.db.txn_get(txn, key).unwrap()
        };
        assert_eq!(
            actual,
            expected,
            "{}: read of {:?} in slot {slot}",
            self.config,
            String::from_utf8_lossy(key)
        );
    }

    /// A streaming scan that is partly read, then every unlocked key is
    /// written twice outside any slot and cleanup runs, then the scan
    /// finishes. It must return the rows of its snapshot at the start.
    fn scan_with_cleanup(&mut self, slot: usize, rows_before: usize, key_space: usize) {
        let expected = self
            .model
            .rows_at(self.snapshot(slot), &self.own_writes(slot));
        let handle = self.db.txn_engine_handle(self.txn_of(slot)).unwrap();
        let mut scan = handle.scan(..);
        let mut actual: Rows = Vec::new();
        for _ in 0..rows_before {
            match scan.next() {
                Some(row) => actual.push(row.unwrap()),
                None => break,
            }
        }
        for _ in 0..2 {
            for k in 0..key_space {
                self.mid_scan_writes += 1;
                let value = format!("mid{}", self.mid_scan_writes).into_bytes();
                self.auto_put(&vec![b'k'; k + 1], &value);
            }
        }
        self.db.gc().unwrap();
        actual.extend(scan.map(|row| row.unwrap()));
        assert_eq!(
            actual, expected,
            "{}: scan in slot {slot} after cleanup at row {rows_before}",
            self.config
        );
    }

    /// DB-74 step 3, after a `gc` with no scan open: every key holds exactly
    /// the committed values the model says the interval prune keeps (see
    /// `Model::kept_values`). Values of open slots are not counted; values
    /// of aborted writers must be gone, so any left would be counted.
    fn assert_pruned(&self) {
        let open_txns: Vec<TxnId> = self.slots.iter().flatten().map(|open| open.txn).collect();
        let held: Vec<u64> = self.slots.iter().flatten().map(|open| open.begin).collect();
        let mut stored: BTreeMap<Vec<u8>, usize> = BTreeMap::new();
        for row in self.db.engine().scan(..) {
            let (encoded_key, encoded_value) = row.unwrap();
            let (key, _) = decode_mvcc_key(&encoded_key).unwrap();
            if let MvccValue::Value { txn_id, .. } = decode_mvcc_value(&encoded_value).unwrap() {
                if !open_txns.contains(&txn_id) {
                    *stored.entry(key).or_default() += 1;
                }
            }
        }
        for key in self.model.history.keys().chain(stored.keys()) {
            assert_eq!(
                stored.get(key).copied().unwrap_or(0),
                self.model.kept_values(key, &held),
                "{}: committed values of {:?} after the prune",
                self.config,
                String::from_utf8_lossy(key)
            );
        }
    }

    /// DB-78, with the commit-time prune on: right after a commit or an
    /// abort, outside any scan, each key it wrote holds exactly the committed
    /// values the interval prune keeps (see `Model::kept_values`), with no
    /// `gc`. The held snapshots are the open slots, which are all the live
    /// snapshots then. Values of open slots are not counted; values of
    /// aborted writers on these keys must be gone.
    fn assert_keys_pruned(&self, keys: &[Vec<u8>]) {
        if !self.commit_prune {
            return;
        }
        let open_txns: Vec<TxnId> = self.slots.iter().flatten().map(|open| open.txn).collect();
        let held: Vec<u64> = self.slots.iter().flatten().map(|open| open.begin).collect();
        for key in keys {
            let range = encode_mvcc_key_start(key)..=encode_mvcc_key_end(key);
            let stored = self
                .db
                .engine()
                .scan(range)
                .filter(|row| {
                    let (_, encoded_value) = row.as_ref().unwrap();
                    match decode_mvcc_value(encoded_value).unwrap() {
                        MvccValue::Value { txn_id, .. } => !open_txns.contains(&txn_id),
                        MvccValue::Tombstone { .. } => false,
                    }
                })
                .count();
            assert_eq!(
                stored,
                self.model.kept_values(key, &held),
                "{}: committed values of {:?} after the commit-time prune",
                self.config,
                String::from_utf8_lossy(key)
            );
        }
    }

    fn apply(&mut self, op: &TxnOp, key_space: usize) {
        match op {
            TxnOp::Begin(slot) => {
                if self.slots[*slot].is_none() {
                    let txn = self.db.begin_txn(TxnMode::ReadWrite).unwrap();
                    self.slots[*slot] = Some(Open {
                        txn,
                        begin: self.model.commits,
                        writes: BTreeMap::new(),
                    });
                }
            }
            TxnOp::Put(slot, key, value) => self.write(*slot, key, Some(value)),
            TxnOp::Delete(slot, key) => self.write(*slot, key, None),
            TxnOp::Commit(slot) => {
                if let Some(open) = self.slots[*slot].take() {
                    self.db.commit_txn(open.txn).unwrap();
                    let keys: Vec<Vec<u8>> = open.writes.keys().cloned().collect();
                    self.model.commit(open.writes);
                    self.assert_keys_pruned(&keys);
                }
            }
            TxnOp::Abort(slot) => {
                if let Some(open) = self.slots[*slot].take() {
                    self.db.txn_abort(open.txn).unwrap();
                    let keys: Vec<Vec<u8>> = open.writes.keys().cloned().collect();
                    self.assert_keys_pruned(&keys);
                }
            }
            TxnOp::AutoPut(key, value) => {
                // A put skipped for a slot's lock commits nothing to check.
                let commits = !self.locked(key);
                self.auto_put(key, value);
                if commits {
                    self.assert_keys_pruned(std::slice::from_ref(key));
                }
            }
            TxnOp::Read(slot, key) => self.read(*slot, key),
            TxnOp::ScanWithCleanup(slot, rows_before) => {
                self.scan_with_cleanup(*slot, *rows_before, key_space)
            }
            TxnOp::Cleanup => {
                self.db.gc().unwrap();
                self.assert_pruned();
            }
            // DB-74: a checkpoint while slots hold uncommitted writes; a
            // later abort must leave the committed versions in place.
            TxnOp::Checkpoint => self.db.checkpoint().unwrap(),
        }
    }
}

const KEY_SPACE: usize = 4;
const SLOTS: usize = 3;

/// Path 4: run one op stream against the database and the model. Every read
/// and every scan, at every held snapshot, must return what the model says,
/// with cleanup run at random points (and in the middle of scans). At the
/// end, the open slots are committed and an auto-commit scan must equal the
/// model's latest state. DB-74 step 3: after every cleanup outside a scan,
/// the stored versions are exactly what the interval prune keeps
/// (`Run::assert_pruned`). The stream also runs checkpoints while slots
/// hold uncommitted writes, and those slots may then abort. DB-78: the
/// stream runs with the commit-time prune off and on; with it on, every
/// commit and abort outside a scan is checked by `Run::assert_keys_pruned`.
fn model_check<E: StorageEngine>(
    config: &str,
    built: Built<E>,
    policy: Arc<dyn IsolationPolicy>,
    ops: &[TxnOp],
    commit_prune: bool,
) {
    let snapshot_isolation = policy.name() == "si";
    let opened = open(built, policy);
    opened.db.set_commit_prune(commit_prune);
    let mut run = Run {
        db: &opened.db,
        config,
        snapshot_isolation,
        model: Model::default(),
        slots: (0..SLOTS).map(|_| None).collect(),
        mid_scan_writes: 0,
        commit_prune,
    };
    for op in ops {
        run.apply(op, KEY_SPACE);
    }
    for slot in 0..SLOTS {
        run.apply(&TxnOp::Commit(slot), KEY_SPACE);
    }
    run.apply(&TxnOp::Cleanup, KEY_SPACE);
    let latest = run.model.rows_at(run.model.commits, &BTreeMap::new());
    let actual: Rows = run.db.scan(..).map(|row| row.unwrap()).collect();
    assert_eq!(actual, latest, "{config}: final state");
}

macro_rules! engine_tests {
    ($engine:ident, $ty:ty, $ctor:path) => {
        mod $engine {
            use super::*;

            #[test]
            fn gc_keeps_version_by_commit_time() {
                commit_time_scenario(stringify!($engine), $ctor());
            }

            #[test]
            fn gc_keeps_rows_of_running_auto_commit_scan() {
                for (level, policy) in isolation_levels() {
                    let config = format!("{}/{level}", stringify!($engine));
                    auto_commit_scan_scenario(&config, $ctor(), policy);
                }
            }

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(64))]
                #[test]
                fn gc_matches_full_history_model(
                    ops in txn_op_strategy(60, KEY_SPACE, SLOTS)
                ) {
                    for (level, policy) in isolation_levels() {
                        // DB-78: with the commit-time prune off and on.
                        for commit_prune in [false, true] {
                            let config = format!(
                                "{}/{level}/commit_prune={commit_prune}",
                                stringify!($engine)
                            );
                            model_check(&config, $ctor(), policy.clone(), &ops, commit_prune);
                        }
                    }
                }
            }
        }
    };
}

testkit::for_each_engine!(engine_tests);
