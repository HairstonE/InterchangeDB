//! `now()` and `DEFAULT now()` (path 2 style, wall clock): the value is the start
//! time of the transaction, so it is equal within a transaction, never goes
//! backwards across transactions, is read at INSERT time (not at CREATE time),
//! and round-trips through storage. A wall-clock value cannot be pinned, so the
//! checks are equalities and orderings.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use interchangedb::buffer::BufferPoolManager;
use interchangedb::catalog::Catalog;
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::session::{QueryResult, Session};
use interchangedb::storage::MemoryDiskManager;
use interchangedb::types::Value;
use interchangedb::Database;

fn session() -> (Session<BTreeEngine>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let engine = BTreeEngine::new(BufferPoolManager::new(256, MemoryDiskManager::new())).unwrap();
    let database = Arc::new(
        Database::open_with_sync_mode(dir.path(), engine, interchangedb::wal::SyncMode::NoSync)
            .unwrap(),
    );
    let catalog = Arc::new(Catalog::open(database.engine_arc().clone()).unwrap());
    (Session::new(database, catalog), dir)
}

fn micros(s: &mut Session<BTreeEngine>, sql: &str) -> Vec<i64> {
    match s.execute(sql).unwrap() {
        QueryResult::Rows { rows, .. } => rows
            .iter()
            .map(|r| match r[0] {
                Value::Timestamp(m) => m,
                ref other => panic!("expected a timestamp, got {other:?}"),
            })
            .collect(),
        other => panic!("expected rows, got {other:?}"),
    }
}

fn wall_clock_micros() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_micros(),
    )
    .unwrap()
}

#[test]
fn now_is_one_value_per_transaction_and_grows_across_transactions() {
    let (mut s, _dir) = session();
    s.execute("CREATE TABLE t (id INT PRIMARY KEY)").unwrap();
    s.execute("INSERT INTO t VALUES (1)").unwrap();
    let before_create = wall_clock_micros();
    s.execute("CREATE TABLE ev (id INT PRIMARY KEY, ts TIMESTAMP DEFAULT now())")
        .unwrap();
    s.execute("BEGIN").unwrap();
    s.execute("INSERT INTO ev (id) VALUES (1), (2)").unwrap();
    let first = micros(&mut s, "SELECT now() FROM t");
    std::thread::sleep(std::time::Duration::from_millis(5));
    s.execute("INSERT INTO ev (id) VALUES (3)").unwrap();
    let second = micros(&mut s, "SELECT now() FROM t");
    s.execute("COMMIT").unwrap();
    assert_eq!(first, second, "now() is fixed for the whole transaction");

    let stored = micros(&mut s, "SELECT ts FROM ev ORDER BY id");
    assert_eq!(stored.len(), 3);
    assert!(
        stored.iter().all(|m| *m == first[0]),
        "{stored:?} vs {first:?}"
    );
    assert!(
        first[0] >= before_create,
        "the default is read at INSERT time"
    );

    s.execute("INSERT INTO ev (id) VALUES (4)").unwrap();
    let later = micros(&mut s, "SELECT ts FROM ev WHERE id = 4");
    assert!(
        later[0] > stored[0],
        "a later transaction has a later now()"
    );
}
