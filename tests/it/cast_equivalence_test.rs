//! SQL-1: `CAST` gives identical rows and identical errors under Volcano and
//! Push (path 2, equivalence). The `slt` corpus runs only the default model,
//! so this is what proves the cast lives in the shared evaluator, not in one
//! operator. Three result queries hit three different Push shapes (a native
//! filter+projection pipeline, a native computed display, a delegated sort
//! over a cast), and one failing query must fail the same way in both.

use std::sync::Arc;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::catalog::Catalog;
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::execution::ExecModel;
use interchangedb::session::{QueryResult, Session};
use interchangedb::storage::MemoryDiskManager;
use interchangedb::txn::TxnId;
use interchangedb::types::Value;
use interchangedb::wal::SyncMode;
use interchangedb::Database;

fn setup() -> (Session<BTreeEngine>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let bpm = BufferPoolManager::new(512, MemoryDiskManager::new());
    let engine = BTreeEngine::new(bpm).unwrap();
    let database =
        Arc::new(Database::open_with_sync_mode(dir.path(), engine, SyncMode::NoSync).unwrap());
    let catalog = Arc::new(Catalog::open(database.engine_arc().clone()).unwrap());
    let mut session = Session::new(database, catalog);
    session
        .execute("CREATE TABLE t (id INT PRIMARY KEY, price DECIMAL(12,2), label VARCHAR(8))")
        .unwrap();
    for sql in [
        "INSERT INTO t VALUES (1, 2.50, '10')",
        "INSERT INTO t VALUES (2, -2.50, '20')",
        "INSERT INTO t VALUES (3, 7.49, 'x')",
    ] {
        session.execute(sql).unwrap();
    }
    (session, dir)
}

fn run(
    session: &mut Session<BTreeEngine>,
    model: ExecModel,
    sql: &str,
) -> Result<Vec<Vec<Value>>, String> {
    session.set_execution_model(model);
    match session.execute(sql) {
        Ok(QueryResult::Rows { rows, .. }) => Ok(rows),
        Ok(other) => panic!("expected rows for `{sql}`, got {other:?}"),
        Err(e) => Err(e.to_string()),
    }
}

#[test]
fn cast_rows_match_across_models() {
    let (mut s, _dir) = setup();
    for (sql, expected) in [
        // Filter + projection: price rounds half away from zero (3, then 7).
        (
            "SELECT id, CAST(price AS INT) FROM t WHERE CAST(price AS INT) > 0 ORDER BY id",
            vec![
                vec![Value::Int32(1), Value::Int32(3)],
                vec![Value::Int32(3), Value::Int32(7)],
            ],
        ),
        // Computed display next to a bare column, with `::` and arithmetic.
        (
            "SELECT id, id::BIGINT * 2 FROM t WHERE id < 3",
            vec![
                vec![Value::Int32(1), Value::Int64(2)],
                vec![Value::Int32(2), Value::Int64(4)],
            ],
        ),
        // Sort over a cast column, through a derived table.
        (
            "SELECT x FROM (SELECT CAST(price AS INT) FROM t) AS d (x) ORDER BY x DESC",
            vec![
                vec![Value::Int32(7)],
                vec![Value::Int32(3)],
                vec![Value::Int32(-3)],
            ],
        ),
    ] {
        let volcano = run(&mut s, ExecModel::Volcano, sql);
        let push = run(&mut s, ExecModel::Push, sql);
        assert_eq!(volcano, push, "Volcano vs Push diverged for: {sql}");
        assert_eq!(volcano, Ok(expected), "unexpected rows for: {sql}");
    }
}

#[test]
fn cast_failure_errors_in_both_models() {
    let (mut s, _dir) = setup();
    // Row 3's label 'x' is not an integer: both models must raise the cast
    // error itself, not some earlier failure.
    let sql = "SELECT CAST(label AS INT) FROM t";
    let volcano = run(&mut s, ExecModel::Volcano, sql);
    let push = run(&mut s, ExecModel::Push, sql);
    let message = volcano.clone().expect_err("Volcano must fail");
    assert!(
        message.contains("invalid input syntax for type integer"),
        "not the cast error: {message}"
    );
    assert_eq!(volcano, push, "Volcano and Push errors differ");
}

/// A DML statement whose cast fails on a later row writes nothing, in either
/// model, even when the surrounding transaction then commits (path 2).
#[test]
fn cast_failure_in_dml_writes_nothing_in_both_models() {
    for model in interchangedb::doombench::EXEC_MODEL_NAMES
        .map(|name| interchangedb::doombench::exec_model_by_name(name).unwrap())
    {
        let (mut s, _dir) = setup();
        s.set_execution_model(model);
        // Row 1 ('10') matches; row 3 ('x') faults after it.
        for sql in [
            "DELETE FROM t WHERE CAST(label AS INT) = 10",
            "UPDATE t SET label = CAST(CAST(label AS INT) + 1 AS VARCHAR(8))",
        ] {
            s.execute("BEGIN").unwrap();
            let err = s.execute(sql).expect_err(sql).to_string();
            assert!(
                err.contains("invalid input syntax for type integer"),
                "{err}"
            );
            s.execute("COMMIT").unwrap();
            let rows = run(&mut s, model, "SELECT id, label FROM t ORDER BY id").unwrap();
            assert_eq!(rows.len(), 3, "rows lost after `{sql}`");
            assert_eq!(
                rows[0][1],
                Value::Varchar("10".into()),
                "row 1 changed by `{sql}`"
            );
            assert_eq!(
                rows[1][1],
                Value::Varchar("20".into()),
                "row 2 changed by `{sql}`"
            );
        }
    }
}

/// Finding 1: a cast to VARCHAR(n) never yields a value the column check of the
/// same type refuses, so the UPDATE succeeds or fails as a whole (path 2).
/// Here `\u{e9}z` cut to 1 character is `\u{e9}` (DB-43: lengths count
/// characters), so both rows update; a stored value never exceeds the column's length.
#[test]
fn cast_to_varchar_never_exceeds_column_check() {
    for model in interchangedb::doombench::EXEC_MODEL_NAMES
        .map(|name| interchangedb::doombench::exec_model_by_name(name).unwrap())
    {
        let (mut s, _dir) = setup();
        s.set_execution_model(model);
        s.execute("CREATE TABLE u (id INT PRIMARY KEY, src VARCHAR(8), dst VARCHAR(1))")
            .unwrap();
        s.execute("INSERT INTO u VALUES (1, 'ab', 'x'), (2, '\u{e9}z', 'x')")
            .unwrap();
        s.execute("BEGIN").unwrap();
        // The cast cuts at one character, so both results fit the column and
        // the UPDATE must succeed.
        s.execute("UPDATE u SET dst = CAST(src AS VARCHAR(1))")
            .unwrap();
        s.execute("COMMIT").unwrap();
        let rows = run(&mut s, model, "SELECT id, dst FROM u ORDER BY id").unwrap();
        assert_eq!(
            rows,
            vec![
                vec![Value::Int32(1), Value::Varchar("a".into())],
                vec![Value::Int32(2), Value::Varchar("\u{e9}".into())],
            ]
        );
    }
}

/// Finding 2: the public Volcano and Push execute API returns the cast error
/// itself, and the failed statement leaves nothing pending for a later
/// statement on the same thread (path 2).
#[test]
fn model_api_returns_cast_error_and_leaves_no_residue() {
    use interchangedb::execution::{ExecutionModel, Volcano};
    use interchangedb::sql::{parse, plan, Binder, PhysicalPlan};
    let (mut s, _dir) = setup();
    // A second view of the same data: the public binder, planner and Volcano API.
    let dir = tempfile::tempdir().unwrap();
    let engine = BTreeEngine::new(BufferPoolManager::new(512, MemoryDiskManager::new())).unwrap();
    let database =
        Arc::new(Database::open_with_sync_mode(dir.path(), engine, SyncMode::NoSync).unwrap());
    let catalog = Arc::new(Catalog::open(database.engine_arc().clone()).unwrap());
    let mut direct = Session::new(database.clone(), catalog.clone());
    direct
        .execute("CREATE TABLE t (id INT PRIMARY KEY, label VARCHAR(8))")
        .unwrap();
    direct
        .execute("INSERT INTO t VALUES (1, '10'), (3, 'x')")
        .unwrap();
    // The same read handle a Session uses for a SELECT.
    let engine = Arc::new(database.txn_engine_handle(TxnId::AUTO_COMMIT).unwrap());
    let logical = Binder::new(catalog.clone())
        .bind(parse("SELECT CAST(label AS INT) FROM t").unwrap().remove(0))
        .unwrap();
    let PhysicalPlan::Query(physop) = plan(logical, catalog.as_ref()).unwrap() else {
        panic!("expected a query plan");
    };
    let volcano = Volcano.execute(&physop, &engine, catalog.as_ref(), &[], &[]);
    let message = volcano
        .expect_err("Volcano must return the cast error")
        .to_string();
    assert!(
        message.contains("invalid input syntax for type integer"),
        "{message}"
    );
    // A later valid statement on this thread must not see the earlier error.
    assert_eq!(
        run(&mut s, ExecModel::Volcano, "SELECT id FROM t WHERE id = 1").unwrap(),
        vec![vec![Value::Int32(1)]]
    );
}

/// Review round 6: a parameter inside an aggregate argument is substituted
/// (`COUNT(CAST($1 AS INT))` counts every row), in both models (path 2).
#[test]
fn parameter_inside_an_aggregate_cast_is_substituted() {
    for name in interchangedb::doombench::EXEC_MODEL_NAMES {
        let model = interchangedb::doombench::exec_model_by_name(name).unwrap();
        let (mut s, _dir) = setup();
        s.set_execution_model(model);
        let ps = s.prepare("SELECT COUNT(CAST($1 AS INT)) FROM t").unwrap();
        let total = match s.execute("SELECT COUNT(*) FROM t").unwrap() {
            QueryResult::Rows { rows, .. } => rows,
            other => panic!("expected rows, got {other:?}"),
        };
        match s.execute_prepared(&ps, &[Value::Int32(7)]).unwrap() {
            QueryResult::Rows { rows, .. } => assert_eq!(rows, total, "{name}"),
            other => panic!("expected rows, got {other:?}"),
        }
    }
}
