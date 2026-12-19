//! SQL-10: boolean-valued expressions (`tests/slt/boolean_expressions.slt`).
//! Path 2 (equivalence): the whole slt file gives identical rows under all
//! three planners and both execution models, the failing configuration named
//! in the panic. A second test covers the context the slt format cannot: a
//! `$1` parameter inside the new form (select list, aggregate argument, CAST,
//! grouped select list, CASE result, UPDATE SET), under both models, compared
//! with the same statement written with the literal.

use std::sync::Arc;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::catalog::Catalog;
use interchangedb::doombench::{exec_model_by_name, planner_by_name};
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::session::{QueryResult, Session};
use interchangedb::storage::MemoryDiskManager;
use interchangedb::types::Value;
use interchangedb::wal::SyncMode;
use interchangedb::Database;

/// The whole file under every planner and both models (six runs). The file
/// has no EXPLAIN record, so it runs unchanged.
#[test]
fn boolean_expressions_slt_runs_under_every_configuration() {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/slt/boolean_expressions.slt");
    for planner in ["rule-based", "selinger", "memo"] {
        for model in interchangedb::doombench::EXEC_MODEL_NAMES {
            crate::slt::run_slt_file(&path, move || crate::slt::slt_db_with(planner, model))
                .unwrap_or_else(|e| panic!("boolean_expressions.slt under {planner}/{model}: {e}"));
        }
    }
}

fn setup(model: &str) -> (Session<BTreeEngine>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let bpm = BufferPoolManager::new(512, MemoryDiskManager::new());
    let engine = BTreeEngine::new(bpm).unwrap();
    let database =
        Arc::new(Database::open_with_sync_mode(dir.path(), engine, SyncMode::NoSync).unwrap());
    let catalog = Arc::new(Catalog::open(database.engine_arc().clone()).unwrap());
    let mut s = Session::new(database, catalog);
    s.set_planner(planner_by_name("rule-based").unwrap());
    s.set_execution_model(exec_model_by_name(model).unwrap());
    for sql in [
        "CREATE TABLE b (id INT PRIMARY KEY, i INT, j BIGINT, f BOOLEAN, g INT)",
        "INSERT INTO b VALUES (1, 1, 10, NULL, 1), (2, 2, 20, NULL, 1), (3, 3, 30, NULL, 2), \
         (4, NULL, 40, NULL, 2), (5, 5, NULL, NULL, 3)",
    ] {
        s.execute(sql).unwrap();
    }
    (s, dir)
}

fn rows(result: QueryResult) -> Vec<Vec<Value>> {
    match result {
        QueryResult::Rows { rows, .. } => rows,
        other => panic!("expected rows, got {other:?}"),
    }
}

#[test]
fn parameter_inside_a_boolean_expression_is_substituted() {
    // (parameterized SQL, the same SQL with the literal 2 in place of $1)
    let cases = [
        // plain select list
        (
            "SELECT id, i > $1, i <= $1 AND j > 15 FROM b ORDER BY id",
            "SELECT id, i > 2, i <= 2 AND j > 15 FROM b ORDER BY id",
        ),
        // aggregate argument, and beside aggregates in a grouped query
        (
            "SELECT g, bool_and(i > $1), bool_or(j > $1) FROM b GROUP BY g ORDER BY g",
            "SELECT g, bool_and(i > 2), bool_or(j > 2) FROM b GROUP BY g ORDER BY g",
        ),
        (
            "SELECT g, SUM(i) > $1, COUNT(*) = $1 FROM b GROUP BY g ORDER BY g",
            "SELECT g, SUM(i) > 2, COUNT(*) = 2 FROM b GROUP BY g ORDER BY g",
        ),
        // CAST and CASE result
        (
            "SELECT id, CAST(i > $1 AS INT) FROM b ORDER BY id",
            "SELECT id, CAST(i > 2 AS INT) FROM b ORDER BY id",
        ),
        (
            "SELECT id, CASE WHEN j > 15 THEN i > $1 ELSE i IS NULL END FROM b ORDER BY id",
            "SELECT id, CASE WHEN j > 15 THEN i > 2 ELSE i IS NULL END FROM b ORDER BY id",
        ),
    ];
    for model in interchangedb::doombench::EXEC_MODEL_NAMES {
        let (mut s, _dir) = setup(model);
        for (with_parameter, with_literal) in cases {
            let want = rows(s.execute(with_literal).unwrap());
            assert!(
                want.len() >= 3,
                "{model}: `{with_literal}` is not a real test"
            );
            let ps = s.prepare(with_parameter).unwrap();
            let got = rows(s.execute_prepared(&ps, &[Value::Int32(2)]).unwrap());
            assert_eq!(got, want, "{model}: `{with_parameter}`");
        }
        // UPDATE SET with a parameter inside the boolean value.
        let ps = s
            .prepare("UPDATE b SET f = i > $1 AND j IS NOT NULL")
            .unwrap();
        s.execute_prepared(&ps, &[Value::Int32(2)]).unwrap();
        let got = rows(s.execute("SELECT id, f FROM b ORDER BY id").unwrap());
        let want = [
            Value::Boolean(false),
            Value::Boolean(false),
            Value::Boolean(true),
            Value::Null,
            Value::Boolean(false),
        ];
        for (row, expected) in got.iter().zip(want) {
            assert_eq!(row[1], expected, "{model}: row {:?}", row[0]);
        }
    }
}
