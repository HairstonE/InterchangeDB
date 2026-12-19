//! DB-62: a derived table used several times in one statement is computed
//! once (`tests/slt/derived_once.slt`).
//!
//! - Path 3 (golden) and path 2 (equivalence): the whole slt file under every
//!   planner and both execution models; every expected value in it is
//!   Postgres 18's.
//! - Path 2 (equivalence): seeded random tables, each query run with sharing
//!   on and with it off (the session's test switch); the answers must be
//!   equal, row for row and in order.
//! - Path 2 (the computed-once claim): the count of recursive unions the
//!   statement ran, read around one statement with N uses of one recursive
//!   view. Shared, it is 1 for every N; unshared, it is N. With sharing
//!   disabled in the engine the first count fails and every result test
//!   still passes.

use interchangedb::execution::recursive_union_executions;
use interchangedb::session::QueryResult;
use interchangedb::types::Value;

use crate::slt::{run_slt_file, slt_db_with};

const PLANNERS: [&str; 3] = ["rule-based", "selinger", "memo"];
const MODELS: [&str; 3] = interchangedb::doombench::EXEC_MODEL_NAMES;

type Session = interchangedb::session::Session<interchangedb::engines::btree::BTreeEngine>;

#[test]
fn derived_once_slt_runs_under_every_configuration() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/slt/derived_once.slt");
    for planner in PLANNERS {
        for model in MODELS {
            run_slt_file(&path, move || slt_db_with(planner, model))
                .unwrap_or_else(|e| panic!("derived_once.slt under {planner}/{model}: {e}"));
        }
    }
}

fn rows(session: &mut Session, sql: &str) -> Vec<Vec<Value>> {
    match session.execute(sql) {
        Ok(QueryResult::Rows { rows, .. }) => rows,
        Ok(_) => Vec::new(),
        Err(e) => panic!("{sql}: {e}"),
    }
}

/// The recursive unions `sql` runs, and its rows.
fn counted(session: &mut Session, sql: &str) -> (u64, Vec<Vec<Value>>) {
    let before = recursive_union_executions();
    let result = rows(session, sql);
    (recursive_union_executions() - before, result)
}

// HOW: a view that holds a recursive CTE (the shape of DOOMbench's ray walk),
// used N = 1..=4 times in one SELECT (a chain of self-joins), and nested in a
// second view used twice (each use holds two uses of the first). The count
// of recursive unions that started to run is read around each statement.
// Shared, the walk runs once whatever N is; unshared, once per use.
#[test]
fn a_recursive_view_used_n_times_runs_once() {
    for planner in PLANNERS {
        for model in MODELS {
            let mut db = slt_db_with(planner, model);
            let session = &mut db.session;
            for sql in [
                "CREATE TABLE seed (id INT PRIMARY KEY, n INT)",
                "INSERT INTO seed VALUES (1, 1), (2, 3)",
                "CREATE VIEW walk AS WITH RECURSIVE r(id, n) AS (SELECT id, n FROM seed \
                 UNION ALL SELECT id, n + 1 FROM r WHERE n < 6) SELECT id, n FROM r",
                "CREATE VIEW pairs AS SELECT a.id, a.n FROM walk a JOIN walk b \
                 ON a.id = b.id AND a.n = b.n",
            ] {
                rows(session, sql);
            }
            let config = format!("{planner}/{model}");
            for uses in 1..=4u64 {
                let mut sql = "SELECT COUNT(*) FROM walk w0".to_string();
                for i in 1..uses {
                    sql.push_str(&format!(
                        " JOIN walk w{i} ON w{i}.id = w0.id AND w{i}.n = w0.n"
                    ));
                }
                session.set_derived_sharing(true);
                let (shared, shared_rows) = counted(session, &sql);
                session.set_derived_sharing(false);
                let (unshared, unshared_rows) = counted(session, &sql);
                assert_eq!(shared_rows, vec![vec![Value::Int64(10)]], "{config}: {sql}");
                assert_eq!(shared_rows, unshared_rows, "{config}: {sql}");
                assert_eq!((shared, unshared), (1, uses), "{config}: {sql}");
            }
            let sql = "SELECT COUNT(*) FROM pairs p JOIN pairs q ON p.id = q.id AND p.n = q.n";
            session.set_derived_sharing(true);
            let (shared, shared_rows) = counted(session, sql);
            session.set_derived_sharing(false);
            let (unshared, unshared_rows) = counted(session, sql);
            assert_eq!(shared_rows, unshared_rows, "{config}: {sql}");
            assert_eq!((shared, unshared), (1, 4), "{config}: {sql}");
        }
    }
}

/// Seeded xorshift64: the workload is data fixed by its seed, with no
/// dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// Queries over the seeded tables, each with a derived table used more than
/// once: equal uses (shared), uses that differ in a literal or a filter (not
/// shared with each other), a use under LIMIT, a recursive view, a view read by
/// a correlated subquery, and uses in subqueries.
const QUERIES: [&str; 10] = [
    "SELECT a.g, a.s, b.s FROM sv a JOIN sv b ON a.g = b.g ORDER BY 1, 2, 3",
    "SELECT g, s FROM sv UNION ALL SELECT g, s FROM sv UNION ALL SELECT g, s FROM sv ORDER BY 1, 2",
    "SELECT a.g, b.g FROM (SELECT g FROM sv WHERE s > 3) a, (SELECT g FROM sv WHERE s > 4) b \
     ORDER BY 1, 2",
    "SELECT x.g, y.g FROM (SELECT g FROM sv ORDER BY g LIMIT 1) x CROSS JOIN sv y ORDER BY 1, 2",
    "SELECT g FROM sv WHERE s >= (SELECT MAX(s) FROM sv) AND g IN (SELECT g FROM sv) ORDER BY 1",
    "WITH c AS (SELECT g, COUNT(*) AS n FROM st GROUP BY g) \
     SELECT x.g, y.n FROM c x JOIN c y ON x.g = y.g ORDER BY 1, 2",
    "SELECT a.id, a.n, b.n FROM sw a JOIN sw b ON a.id = b.id AND a.n = b.n + 1 ORDER BY 1, 2, 3",
    "SELECT p.g, p.t, q.t FROM sn p JOIN sn q ON p.g = q.g ORDER BY 1, 2, 3",
    "SELECT d1.id, (SELECT MAX(z.s) FROM sv z WHERE z.g = d1.g) FROM st d1 ORDER BY 1",
    "SELECT COUNT(*), SUM(a.v) FROM (SELECT * FROM st WHERE v > 1) a, (SELECT * FROM st WHERE v > 1) b \
     WHERE a.g = b.g",
];

/// Fresh tables for one seed: `st` with up to 15 rows (0 too) whose group
/// and value columns draw from a few small values and NULL, and views over
/// it: a grouped view, a recursive walk from each row, and a nested view.
fn seeded_tables(session: &mut Session, rng: &mut Rng) {
    for sql in [
        "CREATE TABLE st (id INT PRIMARY KEY, g INT, v INT)",
        "CREATE VIEW sv AS SELECT g, SUM(v) AS s FROM st GROUP BY g",
        "CREATE VIEW sw AS WITH RECURSIVE r(id, n) AS (SELECT id, v FROM st WHERE v IS NOT NULL \
         UNION ALL SELECT id, n + 1 FROM r WHERE n < 4) SELECT id, n FROM r",
        "CREATE VIEW sn AS SELECT a.g, a.s + b.s AS t FROM sv a JOIN sv b ON a.g = b.g",
    ] {
        rows(session, sql);
    }
    let small = ["0", "1", "2", "3", "NULL"];
    let row_count = rng.next() % 16;
    for id in 0..row_count {
        let g = small[(rng.next() % 5) as usize];
        let v = small[(rng.next() % 5) as usize];
        rows(session, &format!("INSERT INTO st VALUES ({id}, {g}, {v})"));
    }
}

/// Path 2: for 20 seeds under every planner and both execution models, each
/// query in `QUERIES` gives the same rows, in the same order, with sharing on
/// and with it off.
#[test]
fn sharing_on_equals_sharing_off_on_seeded_tables() {
    for planner in PLANNERS {
        for model in MODELS {
            for seed in 1..=20u64 {
                let mut db = slt_db_with(planner, model);
                let session = &mut db.session;
                let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
                seeded_tables(session, &mut rng);
                for sql in QUERIES {
                    session.set_derived_sharing(true);
                    let shared = rows(session, sql);
                    session.set_derived_sharing(false);
                    let unshared = rows(session, sql);
                    assert_eq!(shared, unshared, "{planner}/{model} seed {seed}: {sql}");
                }
            }
        }
    }
}
