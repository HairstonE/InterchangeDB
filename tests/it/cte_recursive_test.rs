//! SQL-6 part 2: `WITH RECURSIVE` (`tests/slt/cte_recursive.slt`).
//!
//! - The whole slt file under three planners x two execution models (path 2).
//! - A `$1` inside the start and inside the step, prepared (path 2).
//! - The two row caps, through the `with_limits` seam (the real caps are
//!   1,048,576 and 16,777,216 rows, too many for a test).
//! - The DoomBench-style ray walk against a plain Rust loop (path 2).
//! - The work-table cap with subqueries in the step, through SQL (DB-48 B).

use std::sync::Arc;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::catalog::{Catalog, ColumnDef, Schema, TableId};
use interchangedb::common::Error;
use interchangedb::doombench::{exec_model_by_name, planner_by_name};
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::execution::operators::recursive_union::{RecursiveUnion, WorkSlot};
use interchangedb::execution::{Executor, Tuple};
use interchangedb::session::{QueryResult, Session};
use interchangedb::storage::MemoryDiskManager;
use interchangedb::types::{ColumnType, Value};
use interchangedb::wal::SyncMode;
use interchangedb::Database;

const PLANNERS: [&str; 3] = ["rule-based", "selinger", "memo"];
const MODELS: [&str; 3] = interchangedb::doombench::EXEC_MODEL_NAMES;

fn session() -> (Session<BTreeEngine>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let bpm = BufferPoolManager::new(512, MemoryDiskManager::new());
    let engine = BTreeEngine::new(bpm).unwrap();
    let database =
        Arc::new(Database::open_with_sync_mode(dir.path(), engine, SyncMode::NoSync).unwrap());
    let catalog = Arc::new(Catalog::open(database.engine_arc().clone()).unwrap());
    (Session::new(database, catalog), dir)
}

fn rows(result: QueryResult) -> Vec<Vec<Value>> {
    match result {
        QueryResult::Rows { rows, .. } => rows,
        other => panic!("expected rows, got {other:?}"),
    }
}

fn for_each_config(
    s: &mut Session<BTreeEngine>,
    mut check: impl FnMut(&mut Session<BTreeEngine>, &str),
) {
    for planner in PLANNERS {
        for model in MODELS {
            s.set_planner(planner_by_name(planner).unwrap());
            s.set_execution_model(exec_model_by_name(model).unwrap());
            check(s, &format!("{planner}/{model}"));
        }
    }
}

#[test]
fn cte_recursive_slt_file_runs_under_every_configuration() {
    crate::cte_equivalence_test::run_whole_file("cte_recursive.slt", 1);
}

/// A `$1` in the start and a `$2` in the step are substituted: the prepared
/// statement gives the rows of the literal query. `substitute_params` must
/// reach both parts of the recursive union.
#[test]
fn parameters_in_start_and_step_are_substituted() {
    let cases = [
        (
            "WITH RECURSIVE c(n) AS (SELECT CAST($1 AS BIGINT) UNION ALL \
             SELECT n + 1 FROM c WHERE n < $2) SELECT n FROM c ORDER BY n",
            "WITH RECURSIVE c(n) AS (SELECT CAST(3 AS BIGINT) UNION ALL \
             SELECT n + 1 FROM c WHERE n < 9) SELECT n FROM c ORDER BY n",
            7,
        ),
        (
            "WITH RECURSIVE tree(id, depth) AS (SELECT id, 0 FROM nodes WHERE parent = $1 \
             UNION ALL SELECT n.id, tree.depth + 1 FROM nodes n JOIN tree ON n.parent = tree.id \
             WHERE n.id <> $2) SELECT id, depth FROM tree ORDER BY id",
            "WITH RECURSIVE tree(id, depth) AS (SELECT id, 0 FROM nodes WHERE parent = 3 \
             UNION ALL SELECT n.id, tree.depth + 1 FROM nodes n JOIN tree ON n.parent = tree.id \
             WHERE n.id <> 9) SELECT id, depth FROM tree ORDER BY id",
            4,
        ),
    ];
    let (mut s, _dir) = session();
    s.execute("CREATE TABLE nodes (id INT PRIMARY KEY, parent INT)")
        .unwrap();
    s.execute("INSERT INTO nodes VALUES (1, NULL), (2, 3), (3, 1), (4, 3), (5, 4), (6, 2)")
        .unwrap();
    for_each_config(&mut s, |s, config| {
        for (with_parameters, with_literals, expected_rows) in cases {
            let want = rows(s.execute(with_literals).unwrap());
            assert_eq!(want.len(), expected_rows, "{config}: `{with_literals}`");
            let ps = s.prepare(with_parameters).unwrap();
            let params = [Value::Int32(3), Value::Int32(9)];
            let got = rows(s.execute_prepared(&ps, &params).unwrap());
            assert_eq!(got, want, "{config}: `{with_parameters}`");
        }
    });
}

// ---- row caps -----------------------------------------------------------------

/// Yields fixed rows; the stand-in for a start or a step.
struct Rows {
    schema: Schema,
    rows: std::vec::IntoIter<Tuple>,
}

fn rows_of(count: usize) -> Box<dyn Executor> {
    let schema = Schema {
        name: "r".into(),
        table_id: TableId(0),
        columns: vec![ColumnDef {
            name: "n".into(),
            ty: ColumnType::Int64,
            nullable: false,
            default: None,
        }],
        primary_key: vec![],
    };
    let rows: Vec<Tuple> = (0..count as i64).map(|i| vec![Value::Int64(i)]).collect();
    Box::new(Rows {
        schema,
        rows: rows.into_iter(),
    })
}

impl Executor for Rows {
    fn next(&mut self) -> interchangedb::Result<Option<Tuple>> {
        Ok(self.rows.next())
    }
    fn schema(&self) -> &Schema {
        &self.schema
    }
}

fn drain(op: &mut RecursiveUnion) -> (usize, Option<Error>) {
    let mut count = 0;
    loop {
        match op.next() {
            Ok(Some(_)) => count += 1,
            Ok(None) => return (count, None),
            Err(e) => return (count, Some(e)),
        }
    }
}

fn operator(
    start_rows: usize,
    step_rows: impl Fn(usize) -> usize + Send + 'static,
    work_table_limit: usize,
    total_limit: usize,
) -> RecursiveUnion {
    let mut round = 0;
    let step = move || {
        round += 1;
        Ok(rows_of(step_rows(round)))
    };
    RecursiveUnion::new(
        "r",
        rows_of(0).schema().columns.clone(),
        WorkSlot::default(),
        rows_of(start_rows),
        Box::new(step),
    )
    .with_limits(work_table_limit, total_limit)
}

/// One round bigger than the work table is a query error naming the limit,
/// and the rows before it were still delivered (the output is lazy).
#[test]
fn a_round_over_the_work_table_limit_is_an_error() {
    // Start: 1 row. Round 1: 4 rows against a limit of 3.
    let mut op = operator(1, |_| 4, 3, 1000);
    let (count, error) = drain(&mut op);
    assert_eq!(count, 1 + 3);
    let error = error.expect("expected the work table limit error");
    assert!(
        matches!(error, Error::RecursiveWorkTableLimit { limit: 3 }),
        "{error:?}"
    );
    assert!(error.to_string().contains("limit of 3"), "{error}");
}

/// A recursion that never ends stops at the total cap with an error naming it.
#[test]
fn a_recursion_over_the_total_limit_is_an_error() {
    let mut op = operator(1, |_| 1, 10, 25);
    let (count, error) = drain(&mut op);
    assert_eq!(count, 25);
    let error = error.expect("expected the total limit error");
    assert!(
        matches!(error, Error::RecursiveRowLimit { limit: 25 }),
        "{error:?}"
    );
    assert!(error.to_string().contains("limit of 25"), "{error}");
}

/// Exactly at both limits is still fine: the caps refuse row cap + 1.
#[test]
fn a_recursion_exactly_at_the_limits_succeeds() {
    // Start 4 rows, round 1 gives 4, round 2 gives none: 8 rows in total.
    let mut op = operator(4, |round| if round == 1 { 4 } else { 0 }, 4, 8);
    let (count, error) = drain(&mut op);
    assert_eq!((count, error.is_none()), (8, true));
}

// ---- ray walk -----------------------------------------------------------------

const GRID: usize = 8;
/// Inner walls; the border cells are walls too.
const INNER_WALLS: [(i32, i32); 3] = [(4, 3), (2, 5), (5, 5)];
/// (id, x0, y0, dx, dy): a ray starts in cell (x0, y0) and moves (dx, dy)
/// cells per round.
const RAYS: [(i32, i32, i32, i32, i32); 7] = [
    (1, 1, 1, 1, 0),
    (2, 2, 2, 1, 1),
    (3, 1, 6, 1, -1),
    (4, 3, 3, 0, 1),
    (5, 1, 3, 1, 0),
    (6, 0, 0, 1, 1),
    (7, 6, 2, -1, 0),
];

fn is_wall(x: i32, y: i32) -> bool {
    let border = [0, GRID as i32 - 1];
    border.contains(&x) || border.contains(&y) || INNER_WALLS.contains(&(x, y))
}

/// The per-ray walk the recursive query must reproduce, in plain Rust.
fn expected_hits() -> Vec<Vec<Value>> {
    RAYS.iter()
        .map(|&(id, x0, y0, dx, dy)| {
            let (mut x, mut y, mut step) = (x0, y0, 0i32);
            while !is_wall(x, y) {
                (x, y, step) = (x + dx, y + dy, step + 1);
            }
            vec![
                Value::Int32(id),
                Value::Int32(x),
                Value::Int32(y),
                Value::Int32(step),
            ]
        })
        .collect()
}

/// The ray walk: each round moves every live ray one cell and looks the new
/// cell up in `map` with a JOIN (not a subquery). A ray stops being extended
/// once the cell it stands on is a wall, so the row on a wall cell is its hit.
const RAY_WALK: &str = "\
WITH RECURSIVE walk(ray, x, y, step) AS (\
 SELECT id, x0, y0, 0 FROM rays \
 UNION ALL \
 SELECT walk.ray, walk.x + rays.dx, walk.y + rays.dy, walk.step + 1 \
 FROM walk JOIN rays ON rays.id = walk.ray JOIN map ON map.x = walk.x AND map.y = walk.y \
 WHERE map.wall = 0) \
SELECT walk.ray, walk.x, walk.y, walk.step \
FROM walk JOIN map ON map.x = walk.x AND map.y = walk.y \
WHERE map.wall = 1 ORDER BY walk.ray";

#[test]
fn recursive_ray_walk_matches_a_plain_loop() {
    let (mut s, _dir) = session();
    s.execute("CREATE TABLE map (x INT, y INT, wall INT, PRIMARY KEY (x, y))")
        .unwrap();
    s.execute("CREATE TABLE rays (id INT PRIMARY KEY, x0 INT, y0 INT, dx INT, dy INT)")
        .unwrap();
    for x in 0..GRID as i32 {
        for y in 0..GRID as i32 {
            let wall = i32::from(is_wall(x, y));
            s.execute(&format!("INSERT INTO map VALUES ({x}, {y}, {wall})"))
                .unwrap();
        }
    }
    for (id, x0, y0, dx, dy) in RAYS {
        s.execute(&format!(
            "INSERT INTO rays VALUES ({id}, {x0}, {y0}, {dx}, {dy})"
        ))
        .unwrap();
    }
    let want = expected_hits();
    assert!(
        want.iter().any(|r| r[3] != Value::Int32(0)),
        "walks must move"
    );
    for_each_config(&mut s, |s, config| {
        assert_eq!(rows(s.execute(RAY_WALK).unwrap()), want, "{config}");
    });
}

/// The work-table cap still holds when the step carries subqueries (DB-48 B):
/// an uncorrelated IN (always true) and a correlated EXISTS (true for every
/// row) leave a fan-out of 1025 per round, so round 2 makes 1025 * 1025 =
/// 1,050,625 rows, over the 1,048,576-row cap. The query must fail with the
/// cap's error under both execution models, not run on or return rows. The
/// cap sits in the operator, below any planner choice, and each run moves a
/// million rows (about 6 s in debug), so one planner is enough.
#[test]
fn a_step_with_subqueries_still_stops_at_the_work_table_limit() {
    let (mut s, _dir) = session();
    s.execute("CREATE TABLE fan (k INT PRIMARY KEY)").unwrap();
    let values: Vec<String> = (0..1025).map(|k| format!("({k})")).collect();
    s.execute(&format!("INSERT INTO fan VALUES {}", values.join(", ")))
        .unwrap();
    let sql = "WITH RECURSIVE c(n) AS (SELECT 0 UNION ALL SELECT c.n + 1 FROM c CROSS JOIN fan \
               WHERE 1 IN (SELECT k FROM fan) AND EXISTS (SELECT 1 FROM fan f WHERE f.k = c.n)) \
               SELECT COUNT(*) FROM c";
    for model in MODELS {
        s.set_execution_model(exec_model_by_name(model).unwrap());
        let error = s.execute(sql).expect_err(model);
        assert!(
            matches!(error, Error::RecursiveWorkTableLimit { limit: 1_048_576 }),
            "{model}: {error:?}"
        );
    }
}
