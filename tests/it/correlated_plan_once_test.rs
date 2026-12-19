//! DB-57: a correlated subquery is planned once per statement.
//!
//! - Path 2 (equivalence): `correlated_plan_once.slt` under every planner and
//!   both execution models. Its shapes cover each way the kept plan binds an
//!   outer row (a primary-key or index lookup keyed by an outer value, the
//!   value as a plain operand) and each way a row falls back to being planned
//!   on its own (a NULL key, a key the column cannot hold, a failing CAST);
//!   every expected value is Postgres 18's.
//! - Path 2 (the plan-once claim): the session's count of correlated plans,
//!   read around one statement per configuration. A kept plan counts one; a
//!   row that falls back counts one more. With the kept plan disabled every
//!   row plans, and the counts below fail.

use crate::slt::{run_slt_file, slt_db_with};

const PLANNERS: [&str; 3] = ["rule-based", "selinger", "memo"];
const MODELS: [&str; 3] = interchangedb::doombench::EXEC_MODEL_NAMES;

#[test]
fn correlated_plan_once_slt_runs_under_every_configuration() {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/slt/correlated_plan_once.slt");
    for planner in PLANNERS {
        for model in MODELS {
            run_slt_file(&path, move || slt_db_with(planner, model)).unwrap_or_else(|e| {
                panic!("correlated_plan_once.slt under {planner}/{model}: {e}")
            });
        }
    }
}

// HOW: 40 outer rows, each probing a two-column primary key through CASTs of
// its own values (the DOOMbench raytrace form), 4 of them with a NULL value.
// Each EXISTS is wrapped in `NOT (...)` so it stays a per-row subquery: a bare
// one on these keys is a semi or anti join since DB-60, which plans nothing.
// The template plans once; the 4 NULL rows cannot key the lookup and each
// plans on its own, as before DB-57. A second statement runs the same form in
// the step of a recursive CTE: one plan for every round.
#[test]
fn a_correlated_subquery_plans_once_per_statement() {
    for planner in PLANNERS {
        for model in MODELS {
            let mut db = slt_db_with(planner, model);
            let session = &mut db.session;
            for sql in [
                "CREATE TABLE grid (x INT, y INT, tile VARCHAR(1), PRIMARY KEY (x, y))",
                "INSERT INTO grid VALUES (0, 0, '.'), (1, 0, '#'), (0, 1, '#'), (1, 1, '.')",
                "CREATE TABLE pts (id INT PRIMARY KEY, fx DOUBLE PRECISION, fy DOUBLE PRECISION)",
            ] {
                session.execute(sql).unwrap();
            }
            for id in 0..40 {
                let fx = if id % 10 == 9 {
                    "NULL".to_string()
                } else {
                    format!("{}.2", id % 2)
                };
                session
                    .execute(&format!(
                        "INSERT INTO pts VALUES ({id}, {fx}, {}.4)",
                        (id / 2) % 2
                    ))
                    .unwrap();
            }
            let config = format!("{planner}/{model}");

            let before = session.correlated_plan_count();
            let rows = rows_of(session.execute(
                "SELECT id FROM pts WHERE NOT (NOT EXISTS (SELECT 1 FROM grid \
                 WHERE x = CAST(fx AS INT) AND y = CAST(fy AS INT) AND tile = '#'))",
            ));
            // (1, 0) and (0, 1) are walls: ids with id % 4 in {1, 2}, less
            // ids 9 and 29, whose fx is NULL.
            assert_eq!(rows, 18, "{config}: wall hits");
            assert_eq!(
                session.correlated_plan_count() - before,
                1 + 4,
                "{config}: one kept plan, plus one plan per NULL-key row"
            );

            let before = session.correlated_plan_count();
            let rows = rows_of(session.execute(
                "WITH RECURSIVE walk AS (SELECT id, fx, fy, 0 AS steps FROM pts WHERE id < 8 \
                 UNION ALL SELECT w.id, w.fx + 0.25, w.fy, w.steps + 1 FROM walk w \
                 WHERE w.steps < 3 AND NOT (EXISTS (SELECT 1 FROM grid g \
                 WHERE g.x = CAST(w.fx AS INT) AND g.y = CAST(w.fy AS INT) AND g.tile = '#'))) \
                 SELECT id, steps FROM walk",
            ));
            assert!(rows > 8, "{config}: the walk takes steps");
            assert_eq!(
                session.correlated_plan_count() - before,
                1,
                "{config}: one plan for every round of the step"
            );
        }
    }
}

fn rows_of(result: interchangedb::Result<interchangedb::session::QueryResult>) -> usize {
    match result.unwrap() {
        interchangedb::session::QueryResult::Rows { rows, .. } => rows.len(),
        other => panic!("expected rows, got {other:?}"),
    }
}
