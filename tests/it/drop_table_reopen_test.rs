//! DB-06: DROP TABLE survives close and reopen on a file-backed database, and
//! a table or index id is never handed out twice.
//!
//! Path 5 (durability), narrow: catalog rows go to the engine directly, so a
//! checkpoint (engine flush) is what makes a catalog change durable. Logging
//! table definitions without a checkpoint is the known old defect Q-56; not
//! tested here.
//!
//! Why ids matter: table rows are keyed `[table_id|pk]`. If a dropped table's
//! id came back after a reopen, the new table would read the old table's
//! leftover rows. The catalog keeps a persisted high-water mark of ids.
//!
//! Not asserted: that the dropped table's row versions are physically gone.
//! They stay as MVCC tombstones until GC, so a raw scan cannot tell.

use std::path::Path;
use std::sync::Arc;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::catalog::system_tables::{read_all_index_rows, read_id_marks};
use interchangedb::catalog::Catalog;
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::session::{QueryResult, Session};
use interchangedb::storage::{FileDiskManager, StorageEngine};
use interchangedb::Database;

struct Open {
    database: Arc<Database<BTreeEngine>>,
    catalog: Arc<Catalog<BTreeEngine>>,
    session: Session<BTreeEngine>,
}

fn open(dir: &Path) -> Open {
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
    let session = Session::new(database.clone(), catalog.clone());
    Open {
        database,
        catalog,
        session,
    }
}

fn count(session: &mut Session<BTreeEngine>, sql: &str) -> usize {
    match session.execute(sql).unwrap() {
        QueryResult::Rows { rows, .. } => rows.len(),
        other => panic!("expected rows, got {other:?}"),
    }
}

fn table_id(db: &Open, name: &str) -> u32 {
    db.catalog.get_table(name).unwrap().table_id.0
}

fn max_index_id(db: &Open) -> u32 {
    read_all_index_rows(&**db.catalog.engine())
        .unwrap()
        .iter()
        .map(|(id, _)| id.0)
        .max()
        .unwrap()
}

#[test]
fn dropped_table_stays_dropped_and_its_id_is_not_reused_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let dropped_id;
    {
        let mut db = open(dir.path());
        let s = &mut db.session;
        s.execute("CREATE TABLE a (id INT PRIMARY KEY)").unwrap();
        s.execute("CREATE TABLE b (id INT PRIMARY KEY, v INT)")
            .unwrap();
        s.execute("INSERT INTO a VALUES (1)").unwrap();
        s.execute("INSERT INTO b VALUES (1, 10), (2, 20)").unwrap();
        s.execute("CREATE INDEX b_by_v ON b (v)").unwrap();
        dropped_id = table_id(&db, "b");
        db.session.execute("DROP TABLE b").unwrap();
        db.database.checkpoint().unwrap();
    }
    let mut db = open(dir.path());
    assert!(
        db.session.execute("SELECT * FROM b").is_err(),
        "b must stay dropped"
    );
    assert_eq!(count(&mut db.session, "SELECT * FROM a"), 1);

    db.session
        .execute("CREATE TABLE c (id INT PRIMARY KEY, v INT)")
        .unwrap();
    assert!(table_id(&db, "c") > dropped_id, "the dropped id came back");
    assert_eq!(count(&mut db.session, "SELECT * FROM c"), 0);
    db.session.execute("CREATE INDEX b_by_v ON c (v)").unwrap();
    db.session.execute("INSERT INTO c VALUES (5, 10)").unwrap();
    assert_eq!(count(&mut db.session, "SELECT * FROM c WHERE v = 10"), 1);
}

/// The reviewed blocker: a row inserted by a transaction that is still open
/// when the table is dropped is invisible to the drop's own cleanup. With
/// ids reused it came back inside the next table.
#[test]
fn row_of_an_open_transaction_does_not_reach_the_next_table() {
    let dir = tempfile::tempdir().unwrap();
    let old_id;
    {
        let mut db = open(dir.path());
        let s = &mut db.session;
        s.execute("CREATE TABLE t (id INT PRIMARY KEY)").unwrap();
        old_id = table_id(&db, "t");
        let s = &mut db.session;
        s.execute("BEGIN").unwrap();
        s.execute("INSERT INTO t VALUES (1)").unwrap();
        s.execute("DROP TABLE t").unwrap();
        s.execute("COMMIT").unwrap();
        db.database.checkpoint().unwrap();
    }
    let mut db = open(dir.path());
    db.session
        .execute("CREATE TABLE c (id INT PRIMARY KEY)")
        .unwrap();
    assert_ne!(table_id(&db, "c"), old_id);
    assert_eq!(count(&mut db.session, "SELECT * FROM c"), 0);
    db.session.execute("INSERT INTO c VALUES (1)").unwrap();
}

#[test]
fn dropped_index_id_is_not_reused_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let old_index_id;
    {
        let mut db = open(dir.path());
        let s = &mut db.session;
        s.execute("CREATE TABLE a (id INT PRIMARY KEY, v INT)")
            .unwrap();
        s.execute("CREATE INDEX a_by_v ON a (v)").unwrap();
        s.execute("DROP TABLE a").unwrap();
        old_index_id = 1; // The first index ever created in this catalog.
        db.database.checkpoint().unwrap();
    }
    let mut db = open(dir.path());
    let s = &mut db.session;
    s.execute("CREATE TABLE a (id INT PRIMARY KEY, v INT)")
        .unwrap();
    s.execute("CREATE INDEX a_by_v ON a (v)").unwrap();
    assert!(max_index_id(&db) > old_index_id, "the index id came back");
}

/// A catalog written before the marks existed has no mark row: it opens with
/// max+1, as before, and writes the mark.
#[test]
fn catalog_without_marks_opens_and_writes_them() {
    let dir = tempfile::tempdir().unwrap();
    let b_id;
    {
        let mut db = open(dir.path());
        db.session
            .execute("CREATE TABLE a (id INT PRIMARY KEY)")
            .unwrap();
        db.session
            .execute("CREATE TABLE b (id INT PRIMARY KEY)")
            .unwrap();
        b_id = table_id(&db, "b");
        // The mark row: __sys_table_stats (id 0xFFFF_0004), pseudo table id 0,
        // key = [table id BE | Int64 key encoding of 0].
        let key = interchangedb::types::keyenc::encode_key_components(
            &[&interchangedb::types::Value::Int64(0)],
            &[interchangedb::types::ColumnType::Int64],
        )
        .unwrap();
        let mut full = 0xFFFF_0004u32.to_be_bytes().to_vec();
        full.extend_from_slice(&key);
        assert!(db.catalog.engine().get(&full).unwrap().is_some());
        db.catalog.engine().delete(&full).unwrap();
        db.database.checkpoint().unwrap();
    }
    let mut db = open(dir.path());
    assert_eq!(
        read_id_marks(&**db.catalog.engine()).unwrap(),
        Some((b_id + 1, 1)),
        "mark computed as max+1 and written"
    );
    db.session
        .execute("CREATE TABLE c (id INT PRIMARY KEY)")
        .unwrap();
    assert_eq!(table_id(&db, "c"), b_id + 1);
}

/// A statement prepared before a DROP is bound again at each execution, so a
/// table recreated with other columns is read through its own positions.
#[test]
fn prepared_statement_binds_against_the_recreated_table() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(dir.path());
    let s = &mut db.session;
    s.execute("CREATE TABLE p (id INT PRIMARY KEY, v INT)")
        .unwrap();
    let ps = s.prepare("SELECT v FROM p").unwrap();
    s.execute("DROP TABLE p").unwrap();
    s.execute("CREATE TABLE p (v INT, id INT PRIMARY KEY)")
        .unwrap();
    s.execute("INSERT INTO p VALUES (7, 1)").unwrap();
    match s.execute_prepared(&ps, &[]).unwrap() {
        QueryResult::Rows { rows, .. } => {
            assert_eq!(rows, vec![vec![interchangedb::types::Value::Int32(7)]])
        }
        other => panic!("expected rows, got {other:?}"),
    }
}
