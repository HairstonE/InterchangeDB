//! DB-84, Q-124, path 2: a plan whose batch run fails runs again under
//! `Volcano`, and the statement's answer is the row model's (decisions 123
//! and 124, `ExecModel` in `model.rs`).
//!
//! WHAT: the error a statement raises, and the rows of a statement the batch
//! run alone would fail, are the row model's under every model and planner;
//! a clean statement never reruns and a failing one reruns once; a write
//! reruns only when its batch run failed before its first write; a rerun
//! never hands out a counter value twice.
//! WHY: a batch evaluates rows in another order than the row model and reads
//! ahead of an early-stopping consumer, so its own error may differ (Q-124)
//! or be spurious.
//! HOW: SQL through a session per model and planner, on the first preset;
//! the read-ahead case is a hand-built merge join plan (the planners put a
//! Sort under each merge input, which reads every row in every model).
//! `batch_rerun_count` is per thread, and each test runs on one thread.

use std::sync::Arc;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::catalog::{Catalog, ColumnDef, Schema, TableId};
use interchangedb::doombench::{exec_model_by_name, planner_by_name, EXEC_MODEL_NAMES};
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::execution::model::batch_rerun_count;
use interchangedb::execution::ExecModel;
use interchangedb::layout::RowLayout;
use interchangedb::preset::{open_scratch, AnySession, OpenDb, Preset};
use interchangedb::session::QueryResult;
use interchangedb::sql::ir::expr::Expression;
use interchangedb::sql::PhysOp;
use interchangedb::storage::MemoryDiskManager;
use interchangedb::table::Table;
use interchangedb::types::{ColumnType, Value};
use interchangedb::wal::SyncMode;

const PLANNERS: [&str; 3] = ["rule-based", "selinger", "memo"];

/// A session of `model` and `planner` over table `r`: row 1 passes
/// `100 / y > 0` and fails `CAST(s AS INT)`; row 2 fails `100 / y`.
fn session(model: &str, planner: &str) -> (AnySession, OpenDb) {
    let db = open_scratch(&Preset::all()[0], SyncMode::NoSync).unwrap();
    let mut s = db.session();
    s.set_planner(planner_by_name(planner).unwrap());
    s.set_execution_model(exec_model_by_name(model).unwrap());
    s.execute("CREATE TABLE r (id INT PRIMARY KEY, s VARCHAR(8), y INT NOT NULL)")
        .unwrap();
    s.execute("INSERT INTO r VALUES (1, 'a', 1), (2, '1', 0)")
        .unwrap();
    (s, db)
}

fn error(s: &mut AnySession, sql: &str) -> String {
    s.execute(sql).expect_err(sql).to_string()
}

fn rows(s: &mut AnySession, sql: &str) -> Vec<Vec<Value>> {
    match s.execute(sql).unwrap() {
        QueryResult::Rows { rows, .. } => rows,
        other => panic!("expected rows for {sql}, got {other:?}"),
    }
}

/// Run `check` once per model and planner.
fn for_each_config(check: impl Fn(&mut AnySession, &str)) {
    for model in EXEC_MODEL_NAMES {
        for planner in PLANNERS {
            let (mut s, _db) = session(model, planner);
            check(&mut s, &format!("{model} x {planner}"));
        }
    }
}

// Q-124: the filter fails on row 2, the compute on row 1. The row model
// raises row 1's CAST error (as Postgres 18 does); the batch run alone
// raised row 2's division by zero.
#[test]
fn a_statement_raises_the_row_models_error() {
    for_each_config(|s, config| {
        let got = error(s, "SELECT CAST(s AS INT) FROM r WHERE 100 / y > 0");
        assert!(got.contains("invalid input syntax"), "{config}: {got}");
    });
}

// A clean statement never reruns; a failing one reruns once (its one plan).
#[test]
fn only_a_failing_statement_reruns() {
    let (mut s, _db) = session("batch", "memo");
    let before = batch_rerun_count();
    assert_eq!(
        rows(&mut s, "SELECT id FROM r WHERE id > 0 ORDER BY id").len(),
        2
    );
    assert_eq!(batch_rerun_count(), before, "a clean statement reruns");
    error(&mut s, "SELECT CAST(s AS INT) FROM r WHERE 100 / y > 0");
    assert_eq!(batch_rerun_count(), before + 1);
    let (mut volcano, _db) = session("volcano", "memo");
    error(
        &mut volcano,
        "SELECT CAST(s AS INT) FROM r WHERE 100 / y > 0",
    );
    assert_eq!(
        batch_rerun_count(),
        before + 1,
        "only the batch model reruns"
    );
}

// Writes. An UPDATE whose read phase fails reruns, raises the row model's
// error and leaves the table as it was. An UPDATE that fails in its write
// phase (a NULL for a NOT NULL column, found by the checks after the
// write-phase mark) is not run again.
#[test]
fn a_write_reruns_only_before_its_first_write() {
    for_each_config(|s, config| {
        let table = rows(s, "SELECT id, s, y FROM r ORDER BY id");
        let before = batch_rerun_count();
        let got = error(s, "UPDATE r SET y = CAST(s AS INT) WHERE 100 / y > 0");
        assert!(got.contains("invalid input syntax"), "{config}: {got}");
        let reruns = u64::from(config.starts_with("batch"));
        assert_eq!(batch_rerun_count(), before + reruns, "{config}");
        assert_eq!(
            rows(s, "SELECT id, s, y FROM r ORDER BY id"),
            table,
            "{config}"
        );
        let before = batch_rerun_count();
        let got = error(s, "UPDATE r SET y = CASE WHEN id = 1 THEN NULL ELSE y END");
        assert!(got.contains("NOT NULL"), "{config}: {got}");
        assert_eq!(batch_rerun_count(), before, "{config}: a write phase reran");
        assert_eq!(
            rows(s, "SELECT id, s, y FROM r ORDER BY id"),
            table,
            "{config}"
        );
    });
}

// Decision 124: a failing statement may use counter values twice over
// (gaps), never hand one out twice.
#[test]
fn a_failing_statement_leaves_no_duplicate_counter_value() {
    for_each_config(|s, config| {
        s.execute("CREATE TABLE q (id SERIAL PRIMARY KEY, v INT)")
            .unwrap();
        s.execute("INSERT INTO q (v) VALUES (1)").unwrap();
        error(
            s,
            "INSERT INTO q (v) SELECT CAST(s AS INT) FROM r WHERE 100 / y > 0",
        );
        s.execute("INSERT INTO q (v) VALUES (2), (3)").unwrap();
        let ids: Vec<i64> = rows(s, "SELECT id FROM q ORDER BY v")
            .iter()
            .map(|row| match row[0] {
                Value::Int32(id) => i64::from(id),
                Value::Int64(id) => id,
                ref other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(ids.len(), 3, "{config}");
        assert!(
            ids.windows(2).all(|pair| pair[0] < pair[1]),
            "{config}: {ids:?}"
        );
    });
}

/// A table's name, columns and rows.
type Loaded = (&'static str, Vec<ColumnDef>, Vec<Vec<Value>>);

fn column(name: &str, ty: ColumnType) -> ColumnDef {
    ColumnDef {
        name: name.into(),
        ty,
        nullable: false,
        default: None,
    }
}

// Read-ahead: a merge join stops reading its right side once the left side
// ends. The row model never computes right row 3, whose CAST fails; a
// batch computes the whole right batch and fails. The rerun answers with
// the row model's rows.
#[test]
fn a_spurious_batch_error_gives_the_row_models_rows() {
    let engine =
        Arc::new(BTreeEngine::new(BufferPoolManager::new(64, MemoryDiskManager::new())).unwrap());
    let catalog = Catalog::open(engine.clone()).unwrap();
    let tables: [Loaded; 2] = [
        (
            "l",
            vec![column("id", ColumnType::Int32)],
            vec![vec![Value::Int32(1)]],
        ),
        (
            "rr",
            vec![
                column("id", ColumnType::Int32),
                column("s", ColumnType::Varchar(8)),
            ],
            [(1, "5"), (2, "6"), (3, "x")]
                .iter()
                .map(|&(id, s)| vec![Value::Int32(id), Value::Varchar(s.into())])
                .collect(),
        ),
    ];
    for (name, columns, values) in tables {
        let schema = Schema {
            name: name.into(),
            table_id: TableId(0),
            columns,
            primary_key: vec![0],
        };
        catalog.create_table(name.into(), schema).unwrap();
        let table = Table::with_indexes(
            engine.clone(),
            catalog.get_table(name).unwrap(),
            RowLayout,
            Vec::new(),
        );
        values.iter().for_each(|row| table.insert(row).unwrap());
    }
    let plan = PhysOp::MergeJoin {
        left: Box::new(PhysOp::SeqScan { table: "l".into() }),
        right: Box::new(PhysOp::Compute {
            input: Box::new(PhysOp::SeqScan { table: "rr".into() }),
            exprs: vec![
                Expression::Column(0),
                Expression::Cast {
                    input: Box::new(Expression::Column(1)),
                    to: ColumnType::Int32,
                },
            ],
        }),
        left_key_col: 0,
        right_key_col: 0,
    };
    let expected = vec![vec![Value::Int32(1), Value::Int32(1), Value::Int32(5)]];
    let run = |model: ExecModel| {
        model
            .execute(&plan, &engine, &catalog, &[], &[])
            .map(|r| r.1)
    };
    assert_eq!(run(ExecModel::Volcano).unwrap(), expected);
    let before = batch_rerun_count();
    assert_eq!(run(ExecModel::Batch).unwrap(), expected);
    assert_eq!(
        batch_rerun_count(),
        before + 1,
        "the batch run alone failed"
    );
}
