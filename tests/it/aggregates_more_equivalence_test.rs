//! SQL-5: `tests/slt/aggregates_more.slt` and the DoomBench text frame give
//! identical rows under all three planners and both execution models (path 2,
//! equivalence). The slt runner covers only the default configuration, so this
//! is what proves string_agg, bool_and, bool_or and COUNT(DISTINCT) do not
//! depend on one planner or model. A failure names the configuration.

use std::sync::Arc;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::catalog::Catalog;
use interchangedb::doombench::{self, assemble_frame, exec_model_by_name, planner_by_name};
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::preset::{open_scratch, Preset};
use interchangedb::session::{QueryResult, Session};
use interchangedb::storage::MemoryDiskManager;
use interchangedb::types::Value;
use interchangedb::wal::SyncMode;
use interchangedb::Database;

/// The WHOLE `aggregates_more.slt` under every planner and both execution
/// models (six runs), the failing configuration named in the panic.
#[test]
fn aggregates_more_slt_file_runs_under_every_configuration() {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/slt/aggregates_more.slt");
    for planner in ["rule-based", "selinger", "memo"] {
        for model in ["volcano", "push"] {
            crate::slt::run_slt_file(&path, move || crate::slt::slt_db_with(planner, model))
                .unwrap_or_else(|e| panic!("aggregates_more.slt under {planner}/{model}: {e}"));
        }
    }
}

/// The draft frame query `frame_a.sql` (DoomBench prep), as a body with named
/// columns and without its ORDER BY. It has the same output as `FRAME_SQL`
/// (`r`, `col`, `ch`) but nests derived tables only 3 deep.
const FRAME_A_BODY: &str = "\
SELECT rw.r AS r, h.col AS col, \
CASE WHEN rw.r < 12 - h.lh THEN ' ' \
WHEN rw.r >= 12 + h.lh THEN '.' \
WHEN h.dist < 2048 THEN '#' \
WHEN h.dist < 4096 THEN '=' \
ELSE '-' END AS ch \
FROM (SELECT g.col AS col, MIN(g.dist) AS dist, 8192 / MIN(g.dist) AS lh \
FROM (SELECT r.col AS col, r.dist AS dist, \
(p.x + r.ox) / 1024 + ((p.y + r.oy) / 1024) * 16 AS cell \
FROM rays r, player p WHERE r.angle = p.angle) g \
JOIN map m ON m.cell = g.cell \
WHERE m.wall = 1 \
GROUP BY g.col) h, \
rows rw";

/// The frame wrapped so the database returns the 25 text lines. NOTE: the
/// derived table needs the alias `frame` in this engine.
fn lines_sql(body: &str) -> String {
    format!(
        "SELECT r, string_agg(ch, '' ORDER BY col) FROM ({body}) AS frame GROUP BY r ORDER BY r"
    )
}

/// Run `sql` under 3 planners x 2 models; every run must give the 25 lines in
/// `want`.
fn assert_lines(session: &mut interchangedb::preset::AnySession, sql: &str, want: &[&str]) {
    for planner in doombench::PLANNER_NAMES {
        for model in doombench::EXEC_MODEL_NAMES {
            session.set_planner(planner_by_name(planner).unwrap());
            session.set_execution_model(exec_model_by_name(model).unwrap());
            let rows = match session.execute(sql) {
                Ok(QueryResult::Rows { rows, .. }) => rows,
                other => panic!("{planner}/{model}: {other:?}"),
            };
            assert_eq!(rows.len(), 25, "{planner}/{model}");
            for (r, row) in rows.iter().enumerate() {
                assert_eq!(row[0], Value::Int32(r as i32), "{planner}/{model}");
                assert_eq!(
                    row[1],
                    Value::Varchar(want[r].to_string()),
                    "{planner}/{model}: line {r}"
                );
            }
        }
    }
}

fn loaded() -> (
    interchangedb::preset::OpenDb,
    interchangedb::preset::AnySession,
) {
    let db = open_scratch(Preset::by_name("default").unwrap(), SyncMode::NoSync).unwrap();
    let mut session = db.session();
    doombench::load(&mut session, 4).unwrap();
    (db, session)
}

/// Goal: the database itself returns the 25 lines of a DoomBench frame.
/// Method: load 4 view angles; the client builds the lines from the 2000 rows
/// of the ordered frame_a query; the wrapped string_agg query must return the
/// same 25 lines under 3 planners x 2 models.
#[test]
fn doombench_frame_lines_come_from_string_agg() {
    let (_db, mut session) = loaded();
    let ordered = format!("{FRAME_A_BODY} ORDER BY rw.r, h.col");
    let rows = match session.execute(&ordered).unwrap() {
        QueryResult::Rows { rows, .. } => rows,
        other => panic!("{other:?}"),
    };
    let text = assemble_frame(&rows).unwrap();
    let want: Vec<&str> = text.lines().collect();
    assert_eq!(want.len(), 25);
    assert_lines(&mut session, &lines_sql(FRAME_A_BODY), &want);
}

/// The same wrap around the REAL `FRAME_SQL`. Blocked by the binder's limit
/// of 4 nested subquery levels (the frame uses 5 with the wrap), which has
/// nothing to do with aggregates: the error is "binder: subqueries nested
/// deeper than 4 levels not supported". Runnable with `--ignored` once the
/// limit moves.
#[test]
#[ignore = "blocked by the nested subquery limit, not by aggregates"]
fn doombench_real_frame_lines_come_from_string_agg() {
    let (_db, mut session) = loaded();
    let want = doombench::frame(&mut session).unwrap();
    let want: Vec<&str> = want.lines().collect();
    let body = doombench::FRAME_SQL
        .strip_suffix(" ORDER BY sc.r, h.col")
        .expect("frame query ends with its ORDER BY")
        .replacen("ELSE '-' END ", "ELSE '-' END AS ch ", 1)
        .replacen("SELECT sc.r, h.col,", "SELECT sc.r AS r, h.col AS col,", 1);
    assert_lines(&mut session, &lines_sql(&body), &want);
}

/// A parameter inside string_agg's delimiter and ORDER BY key is substituted
/// (path 2: both models).
#[test]
fn parameter_inside_string_agg_is_substituted() {
    for model in ["volcano", "push"] {
        let dir = tempfile::tempdir().unwrap();
        let bpm = BufferPoolManager::new(512, MemoryDiskManager::new());
        let engine = BTreeEngine::new(bpm).unwrap();
        let database =
            Arc::new(Database::open_with_sync_mode(dir.path(), engine, SyncMode::NoSync).unwrap());
        let catalog = Arc::new(Catalog::open(database.engine_arc().clone()).unwrap());
        let mut s = Session::new(database, catalog);
        s.set_execution_model(exec_model_by_name(model).unwrap());
        s.execute("CREATE TABLE t (id INT PRIMARY KEY, s VARCHAR(8))")
            .unwrap();
        s.execute("INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c')")
            .unwrap();
        let ps = s
            .prepare("SELECT string_agg(s, $1 ORDER BY id DESC) FROM t")
            .unwrap();
        match s
            .execute_prepared(&ps, &[Value::Varchar("-".into())])
            .unwrap()
        {
            QueryResult::Rows { rows, .. } => {
                assert_eq!(rows, vec![vec![Value::Varchar("c-b-a".into())]], "{model}")
            }
            other => panic!("expected rows, got {other:?}"),
        }
    }
}
