//! SQL-6 part 1: WITH queries (`tests/slt/cte.slt`) give identical rows under
//! all three planners and both execution models (path 2, equivalence). The
//! slt runner covers only the default configuration. Each case names its
//! expected row count so a config that agrees on a wrong empty answer still
//! fails. Rows are compared sorted unless the query has an ORDER BY.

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

const PLANNERS: [&str; 3] = ["rule-based", "selinger", "memo"];
const MODELS: [&str; 3] = interchangedb::doombench::EXEC_MODEL_NAMES;

fn rows(result: QueryResult) -> Vec<String> {
    match result {
        QueryResult::Rows { rows, .. } => rows.iter().map(|r| format!("{r:?}")).collect(),
        other => panic!("expected rows, got {other:?}"),
    }
}

/// (sql, expected row count) pairs.
const CASES: &[(&str, usize)] = &[
    ("WITH x AS (SELECT id, b FROM t WHERE b > 20) SELECT id, b FROM x", 4),
    (
        "WITH x AS (SELECT id, b FROM t WHERE b > 20), y AS (SELECT id, b + 1 AS b1 FROM x) \
         SELECT * FROM y ORDER BY id",
        4,
    ),
    (
        "WITH x AS (SELECT id, a FROM t WHERE a IS NOT NULL) \
         SELECT p.id, q.id FROM x p JOIN x q ON p.a = q.a AND p.id < q.id",
        2,
    ),
    ("WITH u AS (SELECT 99 AS a) SELECT a FROM u", 1),
    ("WITH t AS (SELECT id, b FROM t WHERE id <= 2) SELECT COUNT(*), SUM(b) FROM t", 1),
    (
        "WITH x AS (SELECT c, b FROM t) SELECT c, SUM(b) FROM x GROUP BY c ORDER BY c",
        2,
    ),
    (
        "WITH x AS (SELECT c, b FROM t) SELECT c, COUNT(*) FROM x GROUP BY c ORDER BY COUNT(*) DESC, c",
        2,
    ),
    (
        "WITH x AS (SELECT id, a FROM t) SELECT x.id, u.id FROM x JOIN u ON x.a = u.a",
        6,
    ),
    (
        "WITH x AS (SELECT id FROM t WHERE b >= 50) \
         SELECT id FROM t WHERE id IN (SELECT id FROM x)",
        2,
    ),
    ("WITH x(k, v) AS (SELECT id, b FROM t) SELECT k, v FROM x WHERE k = 2", 1),
    ("WITH x AS (SELECT id FROM t ORDER BY id DESC LIMIT 2) SELECT id FROM x", 2),
];

#[test]
fn cte_queries_match_across_planners_and_models() {
    let (mut s, _dir) = setup();
    for (sql, expected_count) in CASES {
        let ordered = sql.contains("ORDER BY");
        let mut baseline: Option<Vec<String>> = None;
        for planner in PLANNERS {
            for model in MODELS {
                s.set_planner(planner_by_name(planner).unwrap());
                s.set_execution_model(exec_model_by_name(model).unwrap());
                let mut text = match s.execute(sql) {
                    Ok(result) => rows(result),
                    other => panic!("{planner}/{model}: `{sql}` gave {other:?}"),
                };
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

/// A `$1` inside a CTE body (and inside a second CTE built on the first) is
/// substituted: the prepared statement gives the rows of the literal query.
/// `LogicalPlan::substitute_params` must reach every derived table.
#[test]
fn parameter_inside_a_cte_body_is_substituted() {
    let cases = [
        (
            "WITH x AS (SELECT id, b FROM t WHERE b > $1) SELECT id FROM x ORDER BY id",
            "WITH x AS (SELECT id, b FROM t WHERE b > 20) SELECT id FROM x ORDER BY id",
        ),
        (
            "WITH x AS (SELECT id, b FROM t WHERE b > $1), y AS (SELECT id FROM x WHERE id < $1) \
             SELECT c, COUNT(*) FROM t JOIN y ON t.id = y.id GROUP BY c ORDER BY c",
            "WITH x AS (SELECT id, b FROM t WHERE b > 20), y AS (SELECT id FROM x WHERE id < 20) \
             SELECT c, COUNT(*) FROM t JOIN y ON t.id = y.id GROUP BY c ORDER BY c",
        ),
    ];
    let (mut s, _dir) = setup();
    for planner in PLANNERS {
        for model in MODELS {
            s.set_planner(planner_by_name(planner).unwrap());
            s.set_execution_model(exec_model_by_name(model).unwrap());
            for (with_parameter, with_literal) in cases {
                let want = rows(s.execute(with_literal).unwrap());
                assert!(!want.is_empty(), "`{with_literal}` is not a real test");
                let ps = s.prepare(with_parameter).unwrap();
                let got = rows(s.execute_prepared(&ps, &[Value::Int32(20)]).unwrap());
                assert_eq!(got, want, "{planner}/{model}: `{with_parameter}`");
            }
        }
    }
}

/// The WHOLE `cte.slt` under every planner and both execution models (six
/// runs), the failing configuration named in the panic. The EXPLAIN records
/// pin plan trees written for the rule-based planner, so for the other
/// planners they are rewritten in a copy of the file to `statement ok`.
#[test]
fn cte_slt_file_runs_under_every_configuration() {
    run_whole_file("cte.slt", 1);
}

pub(crate) fn run_whole_file(name: &str, explain_records: usize) {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/slt")
        .join(name);
    let script = std::fs::read_to_string(&path).unwrap();
    let (relaxed, rewritten) = crate::preset_test::explain_records_to_statements(&script);
    assert_eq!(rewritten, explain_records, "EXPLAIN records in {name}");
    let scratch = tempfile::tempdir().unwrap();
    let relaxed_path = scratch.path().join(name);
    std::fs::write(&relaxed_path, relaxed).unwrap();
    for planner in PLANNERS {
        for model in MODELS {
            let file = if planner == "rule-based" {
                &path
            } else {
                &relaxed_path
            };
            crate::slt::run_slt_file(file, move || crate::slt::slt_db_with(planner, model))
                .unwrap_or_else(|e| panic!("{name} under {planner}/{model}: {e}"));
        }
    }
}
