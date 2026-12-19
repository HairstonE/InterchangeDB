//! DB-78, owner decision 112: a commit-time prune that fails after the commit
//! (or abort) is durable must not fail the commit or the abort. The call
//! returns `Ok`, the failure is counted in `gc_status`, and the keys are left
//! for a later `gc`.
//!
//! How: the registry engine is wrapped in `FailingDeletes`, which fails every
//! engine delete while armed. The commit path writes versions with `put`
//! only; the only deletes are the prune's. So with the wrapper armed, a
//! commit that leaves a dead version reaches a durable commit and then a
//! failed prune. Verification path 1 (conformance), on every engine of
//! `testkit::for_each_engine!`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tempfile::TempDir;

use interchangedb::catalog::Catalog;
use interchangedb::common::{Error, Result};
use interchangedb::database::Database;
use interchangedb::session::Session;
use interchangedb::storage::{ScanIterator, StorageEngine, StorageStatus};
use interchangedb::txn::mvcc::{encode_mvcc_key_end, encode_mvcc_key_start};
use interchangedb::txn::TxnMode;
use interchangedb::wal::SyncMode;
use testkit::handles::Built;

/// An engine whose deletes fail while `armed` is set; everything else is the
/// wrapped engine's.
struct FailingDeletes<E: StorageEngine> {
    inner: E,
    armed: Arc<AtomicBool>,
}

impl<E: StorageEngine> StorageEngine for FailingDeletes<E> {
    fn name(&self) -> &'static str {
        self.inner.name()
    }

    fn check_entry_size(&self, key_len: usize, value_len: usize) -> Result<()> {
        self.inner.check_entry_size(key_len, value_len)
    }

    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.inner.get(key)
    }

    fn put(&self, key: &[u8], value: &[u8]) -> Result<()> {
        self.inner.put(key, value)
    }

    fn delete(&self, key: &[u8]) -> Result<()> {
        if self.armed.load(Ordering::SeqCst) {
            return Err(Error::Io(std::io::Error::other("injected delete failure")));
        }
        self.inner.delete(key)
    }

    fn scan_range(
        &self,
        start: std::ops::Bound<Vec<u8>>,
        end: std::ops::Bound<Vec<u8>>,
    ) -> Box<dyn ScanIterator + '_> {
        self.inner.scan_range(start, end)
    }

    fn status(&self) -> StorageStatus {
        self.inner.status()
    }

    fn flush(&self) -> Result<()> {
        self.inner.flush()
    }
}

/// A WAL-enabled database over a wrapped registry engine, with the
/// commit-time prune on. Fields drop in order, so the database closes before
/// its directories go.
struct Opened<E: StorageEngine + 'static> {
    db: Arc<Database<FailingDeletes<E>>>,
    armed: Arc<AtomicBool>,
    _wal_dir: TempDir,
    _engine_dir: Option<TempDir>,
}

fn open<E: StorageEngine + 'static>(built: Built<E>) -> Opened<E> {
    let (inner, engine_dir) = built.into_parts();
    let armed = Arc::new(AtomicBool::new(false));
    let engine = FailingDeletes {
        inner,
        armed: armed.clone(),
    };
    let wal_dir = tempfile::tempdir().unwrap();
    let db = Database::open_with_sync_mode(wal_dir.path(), engine, SyncMode::NoSync).unwrap();
    db.set_commit_prune(true);
    Opened {
        db: Arc::new(db),
        armed,
        _wal_dir: wal_dir,
        _engine_dir: engine_dir,
    }
}

const KEY: &[u8] = b"key";

fn version_count<E: StorageEngine>(engine: &E, key: &[u8]) -> usize {
    engine
        .scan(encode_mvcc_key_start(key)..=encode_mvcc_key_end(key))
        .inspect(|row| assert!(row.is_ok()))
        .count()
}

/// Commit and abort, through `Database`. With deletes failing:
///
/// - an auto-commit update returns `Ok`, the new value is visible, the old
///   version is left, and the failure is counted once, with its error text;
/// - an explicit transaction's update and commit return `Ok` (second count);
/// - an aborted write returns `Ok` from `txn_abort` and stays invisible
///   (third count).
///
/// Then deletes work again, and one `gc` removes what the prunes left.
fn prune_failure_scenario<E: StorageEngine + 'static>(config: &str, built: Built<E>) {
    let opened = open(built);
    let db = &opened.db;
    db.put(KEY, b"v0").unwrap();
    opened.armed.store(true, Ordering::SeqCst);

    db.put(KEY, b"v1")
        .unwrap_or_else(|error| panic!("{config}: auto-commit failed on the prune: {error}"));
    assert_eq!(
        db.get(KEY).unwrap().as_deref(),
        Some(&b"v1"[..]),
        "{config}"
    );
    assert_eq!(version_count(db.engine(), KEY), 2, "{config}: left for gc");
    let status = db.gc_status().unwrap();
    assert_eq!(status.commit_prune_failures, 1, "{config}");
    assert!(
        status
            .commit_prune_first_error
            .as_deref()
            .is_some_and(|text| text.contains("injected delete failure")),
        "{config}: {:?}",
        status.commit_prune_first_error
    );

    let txn = db.begin_txn(TxnMode::ReadWrite).unwrap();
    db.txn_put(txn, KEY, b"v2").unwrap();
    db.commit_txn(txn)
        .unwrap_or_else(|error| panic!("{config}: commit failed on the prune: {error}"));
    assert_eq!(
        db.get(KEY).unwrap().as_deref(),
        Some(&b"v2"[..]),
        "{config}"
    );
    assert_eq!(db.gc_status().unwrap().commit_prune_failures, 2, "{config}");

    let aborted = db.begin_txn(TxnMode::ReadWrite).unwrap();
    db.txn_put(aborted, KEY, b"never").unwrap();
    db.txn_abort(aborted)
        .unwrap_or_else(|error| panic!("{config}: abort failed on the prune: {error}"));
    assert_eq!(
        db.get(KEY).unwrap().as_deref(),
        Some(&b"v2"[..]),
        "{config}"
    );
    assert_eq!(db.gc_status().unwrap().commit_prune_failures, 3, "{config}");
    assert_eq!(version_count(db.engine(), KEY), 4, "{config}");

    opened.armed.store(false, Ordering::SeqCst);
    let stats = db.gc().unwrap();
    assert_eq!(
        stats.versions_removed, 3,
        "{config}: v0, v1 and the aborted write"
    );
    assert_eq!(version_count(db.engine(), KEY), 1, "{config}");
    assert_eq!(
        db.get(KEY).unwrap().as_deref(),
        Some(&b"v2"[..]),
        "{config}"
    );
}

/// The same through `Session` (review finding: a prune error after a durable
/// commit made a client retry and double-apply, and an explicit `COMMIT`
/// returned before clearing the session's transaction). With deletes failing,
/// an implicit `UPDATE` and an explicit `UPDATE` plus `COMMIT` succeed, the
/// session holds no transaction afterwards, a new `BEGIN` works, and the
/// rows read back. An `UPDATE` is used, not an `INSERT`: only a statement
/// that leaves a dead version makes the prune delete.
fn session_scenario<E: StorageEngine + 'static>(config: &str, built: Built<E>) {
    let opened = open(built);
    let catalog = Arc::new(Catalog::open(opened.db.engine_arc().clone()).unwrap());
    let mut session = Session::new(opened.db.clone(), catalog);
    session
        .execute("CREATE TABLE t (id INT PRIMARY KEY, v INT)")
        .unwrap();
    session.execute("INSERT INTO t VALUES (1, 10)").unwrap();
    opened.armed.store(true, Ordering::SeqCst);

    session
        .execute("UPDATE t SET v = 11 WHERE id = 1")
        .unwrap_or_else(|error| panic!("{config}: implicit UPDATE: {error}"));
    session.execute("BEGIN").unwrap();
    session.execute("UPDATE t SET v = 12 WHERE id = 1").unwrap();
    session
        .execute("COMMIT")
        .unwrap_or_else(|error| panic!("{config}: COMMIT: {error}"));
    assert!(
        !session.in_transaction(),
        "{config}: a dead transaction handle"
    );
    session.execute("BEGIN").unwrap();
    session.execute("ROLLBACK").unwrap();

    let failures = opened.db.gc_status().unwrap().commit_prune_failures;
    assert!(failures >= 2, "{config}: {failures} prune failures counted");
    opened.armed.store(false, Ordering::SeqCst);
    let rows = format!("{:?}", session.execute("SELECT v FROM t").unwrap());
    assert!(rows.contains("12"), "{config}: {rows}");
}

macro_rules! engine_tests {
    ($engine:ident, $ty:ty, $ctor:path) => {
        mod $engine {
            use super::*;

            #[test]
            fn failed_prune_leaves_commit_and_abort_ok() {
                prune_failure_scenario(stringify!($engine), $ctor());
            }

            #[test]
            fn failed_prune_leaves_session_commit_ok() {
                session_scenario(stringify!($engine), $ctor());
            }
        }
    };
}

testkit::for_each_engine!(engine_tests);
