//! SQL-4: the select shapes in `tests/slt/select_shapes.slt` give identical
//! rows under all three planners and both execution models (path 2,
//! equivalence). The slt runner covers only the default configuration, so
//! this is what proves the shapes do not depend on one planner or model.
//! Each case names its expected row count so a config that agrees on a wrong
//! empty answer still fails. Rows are compared sorted unless the query has an
//! ORDER BY (then order is part of the answer).

use std::sync::Arc;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::catalog::Catalog;
use interchangedb::doombench::{exec_model_by_name, planner_by_name};
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::session::{QueryResult, Session};
use interchangedb::storage::MemoryDiskManager;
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
        .execute("CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT, c VARCHAR(8))")
        .unwrap();
    session
        .execute("CREATE TABLE u (id INT PRIMARY KEY, a INT)")
        .unwrap();
    for sql in [
        "INSERT INTO t VALUES (1, 1, 10, 'x'), (2, 1, 20, 'y'), (3, 2, 30, 'x'), \
         (4, 2, 40, 'x'), (5, 3, 50, 'y'), (6, NULL, 60, 'y')",
        "INSERT INTO u VALUES (1, 1), (2, 2), (3, 2)",
    ] {
        session.execute(sql).unwrap();
    }
    (session, dir)
}

/// (sql, expected row count) pairs; extended by each SQL-4 work item.
const CASES: &[(&str, usize)] = &[
    ("SELECT 1 + 2, 'a'", 1),
    ("SELECT 5 WHERE 1 = 2", 0),
    ("SELECT COUNT(*)", 1),
    (
        "SELECT a + 1 AS k, SUM(b) FROM t GROUP BY a + 1 ORDER BY k",
        4,
    ),
    ("SELECT COUNT(*) FROM t GROUP BY a ORDER BY 1", 4),
    ("SELECT c, SUM(b) FROM t GROUP BY 1 ORDER BY 1", 2),
    ("SELECT c FROM t GROUP BY c ORDER BY SUM(b) DESC", 2),
    (
        "SELECT c, SUM(b) FROM t GROUP BY c ORDER BY SUM(b) / COUNT(*) DESC",
        2,
    ),
    ("SELECT SUM(a) FROM t HAVING CAST(SUM(a) AS INT) > 0", 1),
    ("SELECT id, b FROM t ORDER BY 100 - b LIMIT 3", 3),
    ("SELECT id, b + a AS s FROM t ORDER BY s DESC, id", 6),
    (
        "SELECT u.a + 1, COUNT(*) FROM t JOIN u ON t.id = u.id GROUP BY u.a + 1 ORDER BY 1",
        2,
    ),
    ("SELECT DISTINCT c FROM t ORDER BY c", 2),
    ("SELECT DISTINCT a FROM t ORDER BY a DESC", 4),
    ("SELECT DISTINCT a + 1 AS k FROM t ORDER BY k", 4),
    ("SELECT DISTINCT c, a FROM t ORDER BY c, a LIMIT 3", 3),
    ("SELECT DISTINCT c, a FROM t WHERE b >= 20 ORDER BY 1, 2", 4),
    ("SELECT DISTINCT * FROM t ORDER BY 1 LIMIT 2", 2),
    (
        "SELECT DISTINCT u.a FROM t JOIN u ON t.id = u.id ORDER BY u.a",
        2,
    ),
    ("SELECT DISTINCT c FROM t WHERE b > 1000", 0),
];

#[test]
fn select_shapes_match_across_planners_and_models() {
    let (mut s, _dir) = setup();
    for (sql, expected_count) in CASES {
        let ordered = sql.contains("ORDER BY");
        let mut baseline: Option<Vec<String>> = None;
        for planner in ["rule-based", "selinger", "memo"] {
            for model in interchangedb::doombench::EXEC_MODEL_NAMES {
                s.set_planner(planner_by_name(planner).unwrap());
                s.set_execution_model(exec_model_by_name(model).unwrap());
                let rows = match s.execute(sql) {
                    Ok(QueryResult::Rows { rows, .. }) => rows,
                    other => panic!("{planner}/{model}: `{sql}` gave {other:?}"),
                };
                let mut text: Vec<String> = rows.iter().map(|r| format!("{r:?}")).collect();
                if !ordered {
                    text.sort();
                }
                assert_eq!(text.len(), *expected_count, "{planner}/{model}: `{sql}`");
                match &baseline {
                    None => baseline = Some(text),
                    Some(b) => assert_eq!(b, &text, "{planner}/{model} differs for `{sql}`"),
                }
            }
        }
    }
}

/// The WHOLE `select_shapes.slt` under every planner and both execution models
/// (six runs), the failing configuration named in the panic. The EXPLAIN
/// records pin plan trees written for the rule-based planner, so for the other
/// planners they are rewritten in a copy of the file to `statement ok` + their
/// SQL (the statement still has to run); the rule-based planner keeps them
/// under both models. The rewrite is the one `preset_test` uses.
#[test]
fn select_shapes_slt_file_runs_under_every_configuration() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/slt/select_shapes.slt");
    let script = std::fs::read_to_string(&path).unwrap();
    let (relaxed, rewritten) = crate::preset_test::explain_records_to_statements(&script);
    assert_eq!(rewritten, 4, "EXPLAIN records in select_shapes.slt");
    let scratch = tempfile::tempdir().unwrap();
    let relaxed_path = scratch.path().join("select_shapes_relaxed.slt");
    std::fs::write(&relaxed_path, relaxed).unwrap();
    for planner in ["rule-based", "selinger", "memo"] {
        for model in interchangedb::doombench::EXEC_MODEL_NAMES {
            let file = if planner == "rule-based" {
                &path
            } else {
                &relaxed_path
            };
            crate::slt::run_slt_file(file, move || crate::slt::slt_db_with(planner, model))
                .unwrap_or_else(|e| panic!("select_shapes.slt under {planner}/{model}: {e}"));
        }
    }
}
