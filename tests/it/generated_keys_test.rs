//! Counters (hidden row key, SERIAL, IDENTITY): a value is never handed out
//! twice, across reopen, rollback and a crash-style restart from the stored
//! mark (path 5, narrow; durability of the mark is what the reopen proves).
//!
//! Method: file-backed database; insert, checkpoint, drop the session and
//! reopen. The counter must restart above every earlier value (the stored mark
//! runs ahead in chunks, so values are skipped, never repeated).

use std::path::Path;
use std::sync::Arc;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::catalog::Catalog;
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::session::{QueryResult, Session};
use interchangedb::storage::FileDiskManager;
use interchangedb::types::Value;
use interchangedb::Database;

fn open(dir: &Path) -> (Arc<Database<BTreeEngine>>, Session<BTreeEngine>) {
    let dm = FileDiskManager::open_or_create(dir.join("data.db")).unwrap();
    let engine = BTreeEngine::new(BufferPoolManager::new(256, dm)).unwrap();
    let database = Arc::new(Database::open(dir, engine).unwrap());
    let catalog = Arc::new(
        Catalog::open_persistent(
            database.engine_arc().clone(),
            dir.join("indexes"),
            interchangedb::default_index_opener(),
        )
        .unwrap(),
    );
    let session = Session::new(database.clone(), catalog);
    (database, session)
}

fn ints(session: &mut Session<BTreeEngine>, sql: &str) -> Vec<i64> {
    match session.execute(sql).unwrap() {
        QueryResult::Rows { rows, .. } => rows
            .iter()
            .map(|r| match r[0] {
                Value::Int32(n) => i64::from(n),
                Value::Int64(n) => n,
                ref other => panic!("expected an integer, got {other:?}"),
            })
            .collect(),
        other => panic!("expected rows, got {other:?}"),
    }
}

#[test]
fn serial_and_hidden_key_continue_above_every_earlier_value_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    {
        let (database, mut s) = open(dir.path());
        s.execute("CREATE TABLE s (id SERIAL PRIMARY KEY, v INT)")
            .unwrap();
        s.execute("CREATE TABLE h (v INT)").unwrap();
        s.execute("INSERT INTO s (v) VALUES (1), (2), (3)").unwrap();
        s.execute("INSERT INTO h VALUES (1), (1), (1)").unwrap();
        database.checkpoint().unwrap();
    }
    let (_database, mut s) = open(dir.path());
    s.execute("INSERT INTO s (v) VALUES (4)").unwrap();
    // No duplicate-key error: the hidden key restarted above its old values.
    s.execute("INSERT INTO h VALUES (1), (1)").unwrap();
    let ids = ints(&mut s, "SELECT id FROM s ORDER BY id");
    assert_eq!(ids.len(), 4);
    assert!(ids[3] > ids[2], "{ids:?}");
    assert_eq!(ints(&mut s, "SELECT COUNT(*) FROM h"), vec![5]);
}

#[test]
fn rolled_back_values_are_not_reused() {
    let dir = tempfile::tempdir().unwrap();
    let (_database, mut s) = open(dir.path());
    s.execute("CREATE TABLE s (id SERIAL PRIMARY KEY, v INT)")
        .unwrap();
    s.execute("INSERT INTO s (v) VALUES (1)").unwrap();
    s.execute("BEGIN").unwrap();
    s.execute("INSERT INTO s (v) VALUES (2), (3)").unwrap();
    s.execute("ROLLBACK").unwrap();
    s.execute("INSERT INTO s (v) VALUES (4)").unwrap();
    // Postgres: a sequence is not transactional, so 2 and 3 are gone.
    assert_eq!(ints(&mut s, "SELECT id FROM s ORDER BY id"), vec![1, 4]);
}

#[test]
fn a_recreated_table_starts_its_counter_at_one() {
    let dir = tempfile::tempdir().unwrap();
    let (_database, mut s) = open(dir.path());
    s.execute("CREATE TABLE s (id SERIAL PRIMARY KEY, v INT)")
        .unwrap();
    s.execute("INSERT INTO s (v) VALUES (1), (2), (3)").unwrap();
    s.execute("DROP TABLE s").unwrap();
    s.execute("CREATE TABLE s (id SERIAL PRIMARY KEY, v INT)")
        .unwrap();
    s.execute("INSERT INTO s (v) VALUES (1), (2)").unwrap();
    assert_eq!(ints(&mut s, "SELECT id FROM s ORDER BY id"), vec![1, 2]);
}
