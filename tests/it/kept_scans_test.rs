//! DB-76: a recursive step reads each base table once per statement, not once
//! per round. The rows are kept by the step's table source; the session's test
//! switch `set_keep_base_scans` turns this off.
//!
//! - Path 2 (the read-once claim): `seq_scan_table_reads` is the count of
//!   table reads by `SeqScan`s on this thread. A recursive walk over `base`
//!   is run with 10 and with 40 rounds. Kept, the count is 1 for both;
//!   unkept, it grows with the rounds. With the keeping removed from the
//!   engine this test fails.
//! - Path 2 (equivalence): several recursive queries, each run kept and
//!   unkept under every planner and both execution models, answers equal row
//!   for row. They include joins, a semi join, an anti join and a table over
//!   the bound of 2^20 rows. (The binder refuses a derived table over the work
//!   table in a step, so that shape cannot be written; the work table read
//!   twice by the outer query is the nearest.)
//! - Path 2 (statement reuse): one statement text run twice with a data
//!   change between, kept, with the plan cache on and off. The second run must
//!   see the change: the rows live as long as one execution only.

use interchangedb::execution::{recursive_union_executions, seq_scan_table_reads};
use interchangedb::session::QueryResult;
use interchangedb::types::Value;

use crate::slt::slt_db_with;

const PLANNERS: [&str; 3] = ["rule-based", "selinger", "memo"];
const MODELS: [&str; 3] = interchangedb::doombench::EXEC_MODEL_NAMES;

type Session = interchangedb::session::Session<interchangedb::engines::btree::BTreeEngine>;

fn rows(session: &mut Session, sql: &str) -> Vec<Vec<Value>> {
    match session.execute(sql) {
        Ok(QueryResult::Rows { rows, .. }) => rows,
        Ok(_) => Vec::new(),
        Err(e) => panic!("{sql}: {e}"),
    }
}

/// `base` maps id to id + 1 for 1..=60; `flag` marks the even ids.
fn seed(session: &mut Session) {
    rows(session, "CREATE TABLE base (id INT PRIMARY KEY, nxt INT)");
    rows(session, "CREATE TABLE flag (id INT PRIMARY KEY)");
    for id in 1..=60 {
        rows(
            session,
            &format!("INSERT INTO base VALUES ({id}, {})", id + 1),
        );
        if id % 2 == 0 {
            rows(session, &format!("INSERT INTO flag VALUES ({id})"));
        }
    }
}

fn walk(limit: u32) -> String {
    format!(
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL \
         SELECT b.nxt FROM r JOIN base b ON b.id = r.n WHERE r.n < {limit}) \
         SELECT n FROM r ORDER BY n"
    )
}

/// The table reads and recursive unions of one statement, and its rows.
fn counted(session: &mut Session, sql: &str) -> (u64, u64, Vec<Vec<Value>>) {
    let (reads, unions) = (seq_scan_table_reads(), recursive_union_executions());
    let result = rows(session, sql);
    (
        seq_scan_table_reads() - reads,
        recursive_union_executions() - unions,
        result,
    )
}

#[test]
fn a_recursive_step_reads_its_base_table_once() {
    for planner in PLANNERS {
        for model in MODELS {
            let mut db = slt_db_with(planner, model);
            let session = &mut db.session;
            seed(session);
            let config = format!("{planner}/{model}");
            for limit in [10, 40] {
                let sql = walk(limit);
                session.set_keep_base_scans(true);
                let (kept_reads, unions, kept_rows) = counted(session, &sql);
                session.set_keep_base_scans(false);
                let (unkept_reads, _, unkept_rows) = counted(session, &sql);
                assert_eq!(kept_rows, unkept_rows, "{config}: {sql}");
                assert_eq!(kept_rows.len(), limit as usize, "{config}: {sql}");
                assert_eq!(unions, 1, "{config}: {sql}");
                assert_eq!(kept_reads, 1, "{config}: {sql}");
                // One read for the trial build, one per round.
                assert!(unkept_reads > u64::from(limit), "{config}: {sql}");
            }
        }
    }
}

/// Recursive queries over `base` and `flag`, each with a step the keeping
/// must leave exact.
const QUERIES: [&str; 4] = [
    // A join with a base table.
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL \
     SELECT b.nxt FROM r JOIN base b ON b.id = r.n WHERE r.n < 50) SELECT n FROM r ORDER BY n",
    // Two base tables, one in a semi join.
    "WITH RECURSIVE r(n) AS (SELECT 2 UNION ALL \
     SELECT b.nxt + 1 FROM r JOIN base b ON b.id = r.n \
     WHERE r.n < 50 AND b.id IN (SELECT id FROM flag)) SELECT n FROM r ORDER BY n",
    // A left join and an anti join.
    "WITH RECURSIVE r(n, f) AS (SELECT 1, 0 UNION ALL \
     SELECT b.nxt, CASE WHEN fl.id IS NULL THEN 0 ELSE 1 END FROM r \
     JOIN base b ON b.id = r.n LEFT JOIN flag fl ON fl.id = b.nxt WHERE r.n < 40 \
     AND NOT EXISTS (SELECT 1 FROM flag z WHERE z.id = r.n + 100)) \
     SELECT n, f FROM r ORDER BY n",
    // The recursive result read twice.
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL \
     SELECT b.nxt FROM r JOIN base b ON b.id = r.n WHERE r.n < 30) \
     SELECT a.n, c.n FROM r a JOIN r c ON c.n = a.n + 1 ORDER BY 1",
];

#[test]
fn kept_and_unkept_scans_give_equal_answers() {
    for planner in PLANNERS {
        for model in MODELS {
            let mut db = slt_db_with(planner, model);
            let session = &mut db.session;
            seed(session);
            let config = format!("{planner}/{model}");
            for sql in QUERIES {
                session.set_keep_base_scans(true);
                let kept = rows(session, sql);
                session.set_keep_base_scans(false);
                let unkept = rows(session, sql);
                assert!(!kept.is_empty(), "{config}: {sql}");
                assert_eq!(kept, unkept, "{config}: {sql}");
            }
        }
    }
}

// A table of more than 2^20 rows is over the bound: its scan is not kept, and the
// answer is still equal. Run under the volcano model and one planner only,
// because filling the table is the cost. The unit test in `seq_scan.rs` covers
// the bound itself on a small limit. Filling 1M rows takes minutes in a debug
// build, so this runs in release only.
#[test]
#[cfg_attr(debug_assertions, ignore = "fills 1M rows: release only")]
fn a_table_over_the_bound_is_read_by_each_round_and_answers_equal() {
    let mut db = slt_db_with("rule-based", "volcano");
    let session = &mut db.session;
    rows(session, "CREATE TABLE big (id INT PRIMARY KEY)");
    // 1025 inserts of 1025 rows each: 2^20 + 2^11 + 1 rows, past the bound.
    rows(session, "CREATE TABLE small (x INT PRIMARY KEY)");
    rows(
        session,
        "INSERT INTO small SELECT x FROM generate_series(1, 1025) AS g(x)",
    );
    for i in 0..1025 {
        rows(
            session,
            &format!("INSERT INTO big SELECT {i} * 1025 + x FROM small"),
        );
    }
    let sql = "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL \
               SELECT b.id + 1 FROM r JOIN big b ON b.id = r.n WHERE r.n < 3) \
               SELECT n FROM r ORDER BY n";
    session.set_keep_base_scans(true);
    let (kept_reads, _, kept) = counted(session, sql);
    session.set_keep_base_scans(false);
    let (unkept_reads, _, unkept) = counted(session, sql);
    assert_eq!(kept, unkept);
    assert_eq!(kept.len(), 3);
    assert_eq!(kept_reads, unkept_reads, "over the bound nothing is kept");
}

// The statement text is run, the table changes, the text is run again, with
// the plan cache on and off: the second run sees the change.
#[test]
fn a_rerun_statement_sees_the_new_data() {
    for plan_cache in [true, false] {
        for model in MODELS {
            let mut db = slt_db_with("rule-based", model);
            let session = &mut db.session;
            session.set_plan_cache(plan_cache);
            seed(session);
            let sql = walk(10);
            let first = rows(session, &sql);
            assert_eq!(first.len(), 10);
            // Cut the chain at 5: the walk now stops there.
            rows(session, "DELETE FROM base WHERE id = 5");
            let second = rows(session, &sql);
            let config = format!("cache {plan_cache}, {model}");
            assert_eq!(second.len(), 5, "{config}");
            rows(session, "INSERT INTO base VALUES (5, 6)");
            assert_eq!(rows(session, &sql), first, "{config}");
        }
    }
}
