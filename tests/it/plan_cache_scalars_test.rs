//! DB-96: the plan cache keeps the physical plan of a statement whose
//! scalar subquery values were spliced into it, with those values, and uses
//! it only when every value resolved now is identical to the kept one.
//!
//! Every test names its verification path.
//!
//! - Paths 2 and 4 (equivalence, property): random streams of statements
//!   with scalar subqueries, interleaved with writes to the tables those
//!   subqueries read, in two sessions of one database (one of them in an
//!   explicit transaction at times), with the cache on against a twin
//!   database with it off. Every outcome must be equal, step by step.
//! - Plain per-feature tests: the planner counter (`statement_plan_count`)
//!   proves when the kept plan is used and when the statement is planned
//!   again; the LIMIT 0 stand-in case; float bits.

use std::sync::Arc;

use proptest::prelude::*;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::catalog::Catalog;
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::session::{QueryResult, Session};
use interchangedb::storage::MemoryDiskManager;
use interchangedb::types::Value;
use interchangedb::wal::SyncMode;
use interchangedb::Database;

const MODELS: [&str; 3] = interchangedb::doombench::EXEC_MODEL_NAMES;

type Db = Session<BTreeEngine>;

struct Env {
    database: Arc<Database<BTreeEngine>>,
    catalog: Arc<Catalog<BTreeEngine>>,
    _dir: tempfile::TempDir,
}

fn open() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let engine = BTreeEngine::new(BufferPoolManager::new(512, MemoryDiskManager::new())).unwrap();
    let database =
        Arc::new(Database::open_with_sync_mode(dir.path(), engine, SyncMode::NoSync).unwrap());
    let catalog = Arc::new(
        Catalog::open_persistent(
            database.engine_arc().clone(),
            dir.path().join("indexes"),
            interchangedb::default_index_opener(),
        )
        .unwrap(),
    );
    Env {
        database,
        catalog,
        _dir: dir,
    }
}

impl Env {
    fn session(&self, model: &str) -> Db {
        let mut session = Session::new(self.database.clone(), self.catalog.clone());
        session.set_execution_model(interchangedb::doombench::exec_model_by_name(model).unwrap());
        session
    }
}

/// An outcome as text: the rows by `Debug` (which tells `-0.0` from `0.0`
/// and each variant apart), the count, or the error text.
fn outcome(result: interchangedb::Result<QueryResult>) -> String {
    match result {
        Ok(QueryResult::Rows { rows, .. }) => format!("rows {rows:?}"),
        Ok(QueryResult::Affected(n)) => format!("affected {n}"),
        Ok(other) => format!("{other:?}"),
        Err(e) => format!("error {e}"),
    }
}

fn ok(session: &mut Db, sql: &str) {
    session
        .execute(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// The outcome of `sql`, and how many times the statement itself was planned.
fn run(session: &mut Db, sql: &str) -> (String, u64) {
    let before = session.statement_plan_count();
    let result = outcome(session.execute(sql));
    (result, session.statement_plan_count() - before)
}

/// The outcome of `sql` in `session` with the cache off: what the same
/// statement gives with no kept plan, in the same transaction and snapshot.
fn uncached(session: &mut Db, sql: &str) -> String {
    session.set_plan_cache(false);
    let result = outcome(session.execute(sql));
    session.set_plan_cache(true);
    result
}

const SETUP: [&str; 5] = [
    "CREATE TABLE src (id INT PRIMARY KEY, k INT, v INT, f DOUBLE PRECISION)",
    "CREATE TABLE t (id INT PRIMARY KEY, g INT, w INT)",
    "INSERT INTO src VALUES (1, 1, 2, 0), (2, 0, 3, 1.5), (3, 0, NULL, '-0')",
    "INSERT INTO t VALUES (1, 1, 0), (2, 2, 0), (3, 3, 0), (4, 2, 0), (5, 5, 0)",
    // A view with a scalar subquery: the value is spliced into a derived
    // table's plan, one nesting level below the statement's.
    "CREATE VIEW tv AS SELECT id, g + (SELECT MAX(v) FROM src) AS gv FROM t",
];

/// The scalar of most statements: NULL with no row of `k = 1`, `v` with one,
/// an error with more than one.
const ONE_V: &str = "(SELECT v FROM src WHERE k = 1)";

// Path 2 (counter). The second execution with equal values uses the kept
// plan: no planning. A changed value plans again and is kept; the next run
// with that value uses it. Over a plain SELECT, a view (a derived table's
// scalar), a scalar inside a scalar, an UPDATE with scalars in SET and WHERE,
// and a DELETE. With the comparison skipped (ablation 1) the changed-value
// runs return the old answer; with plans never kept they plan every time.
#[test]
fn equal_values_reuse_the_kept_plan_and_a_changed_value_plans_again() {
    for model in MODELS {
        let env = open();
        let mut s = env.session(model);
        for sql in SETUP {
            ok(&mut s, sql);
        }
        let texts = [
            format!("SELECT id FROM t WHERE g = {ONE_V} ORDER BY id"),
            "SELECT a.id, a.gv, b.gv FROM tv a JOIN tv b ON a.id = b.id ORDER BY a.id".to_string(),
            format!("SELECT (SELECT MAX(g) FROM t WHERE g < {ONE_V} + 1)"),
            format!("UPDATE t SET w = {ONE_V} WHERE g >= (SELECT MIN(v) FROM src)"),
            format!("DELETE FROM t WHERE w = {ONE_V} + 100"),
        ];
        for text in &texts {
            let (first, plans) = run(&mut s, text);
            assert_eq!(plans, 1, "{model}: first run of {text}");
            let (second, plans) = run(&mut s, text);
            assert_eq!(plans, 0, "{model}: equal values must reuse: {text}");
            assert_eq!(first, second, "{model}: {text}");
        }
        // Every scalar above moves: `v` of `k = 1` and MAX(v), MIN(v).
        ok(&mut s, "UPDATE src SET v = 1 WHERE id = 1");
        ok(&mut s, "UPDATE src SET v = 9 WHERE id = 2");
        for text in &texts {
            let expected = uncached(&mut s, text);
            let (moved, plans) = run(&mut s, text);
            assert_eq!(moved, expected, "{model}: after the value moved: {text}");
            assert_eq!(plans, 1, "{model}: a moved value plans again: {text}");
            let (again, plans) = run(&mut s, text);
            assert_eq!(plans, 0, "{model}: the new plan was kept: {text}");
            assert_eq!(again, uncached(&mut s, text), "{model}: {text}");
        }
    }
}

// Path 2 (counter). A float that changes only in its bits: `-0.0` against
// `0.0` is equal under `Value`'s `==` but prints `-0`. The statement must be
// planned again and return `-0.0`. With `==` as the comparison (ablation 2)
// the kept plan's `0.0` comes back.
#[test]
fn a_float_that_changes_only_in_bits_plans_again() {
    for model in MODELS {
        let env = open();
        let mut s = env.session(model);
        for sql in SETUP {
            ok(&mut s, sql);
        }
        let text = "SELECT id, (SELECT f FROM src WHERE id = 1) FROM t WHERE id = 1";
        let (zero, _) = run(&mut s, text);
        assert!(zero.contains("Float8(0.0)"), "{model}: {zero}");
        let (_, plans) = run(&mut s, text);
        assert_eq!(plans, 0, "{model}");
        ok(&mut s, "UPDATE src SET f = '-0' WHERE id = 1");
        let (negative, plans) = run(&mut s, text);
        assert_eq!(plans, 1, "{model}: -0.0 is not the kept 0.0");
        assert!(negative.contains("Float8(-0.0)"), "{model}: {negative}");
        assert_eq!(negative, uncached(&mut s, text), "{model}");
    }
}

// Path 2. NULL and no row (both NULL), and an error at a later execution:
// the error is the uncached one, the kept plan stays, and once the value is
// back the kept plan is used again.
#[test]
fn null_no_row_and_a_later_error_act_as_uncached() {
    for model in MODELS {
        let env = open();
        let mut s = env.session(model);
        for sql in SETUP {
            ok(&mut s, sql);
        }
        let text = format!("SELECT id, {ONE_V} FROM t WHERE g <> {ONE_V} OR id = 1 ORDER BY id");
        let check = |s: &mut Db, what: &str| {
            let expected = uncached(s, &text);
            let (got, plans) = run(s, &text);
            assert_eq!(got, expected, "{model}: {what}");
            plans
        };
        check(&mut s, "first");
        ok(&mut s, "UPDATE src SET v = NULL WHERE id = 1");
        assert_eq!(check(&mut s, "v is NULL"), 1, "{model}");
        assert_eq!(check(&mut s, "v is NULL again"), 0, "{model}");
        // No row: the value is NULL as well, so the kept plan holds.
        ok(&mut s, "UPDATE src SET k = 0 WHERE id = 1");
        assert_eq!(check(&mut s, "no row"), 0, "{model}");
        // Two rows: the subquery errors, as without the cache.
        ok(&mut s, "UPDATE src SET k = 1 WHERE id IN (1, 2)");
        check(&mut s, "two rows");
        assert!(run(&mut s, &text).0.starts_with("error"), "{model}");
        // Back to no row: the plan of NULL is still kept.
        ok(&mut s, "UPDATE src SET k = 0 WHERE id IN (1, 2)");
        assert_eq!(check(&mut s, "no row after the error"), 0, "{model}");
    }
}

// Path 2. Under LIMIT 0 the subqueries do not run and NULL stands in for
// each scalar (DB-01b D4). That plan must not be kept: a stand-in is no
// value this execution resolved. So such a statement plans every time, and
// its answer, and that of a statement with a real scalar and a derived table
// under LIMIT 0, equals the uncached one. Keeping the stand-in plan
// (ablation 3) fails the counts.
#[test]
fn a_plan_with_limit_zero_stand_ins_is_never_kept() {
    for model in MODELS {
        let env = open();
        let mut s = env.session(model);
        for sql in SETUP {
            ok(&mut s, sql);
        }
        // The scalar errors if it runs (two rows), so a run would fail.
        ok(&mut s, "UPDATE src SET k = 1 WHERE id IN (1, 2)");
        let texts = [
            format!("SELECT id, {ONE_V} FROM t LIMIT 0"),
            format!(
                "SELECT t.id, d.x, (SELECT MAX(v) FROM src) FROM t \
                 LEFT JOIN (SELECT id, {ONE_V} AS x FROM t LIMIT 0) d ON d.id = t.id ORDER BY t.id"
            ),
        ];
        for text in &texts {
            for round in 0..3 {
                let expected = uncached(&mut s, text);
                let (got, plans) = run(&mut s, text);
                assert_eq!(got, expected, "{model} round {round}: {text}");
                assert!(!got.starts_with("error"), "{model}: {got}");
                assert_eq!(plans, 1, "{model} round {round}: a stand-in plan was kept");
            }
            ok(&mut s, "UPDATE src SET v = v + 1 WHERE id = 2");
        }
    }
}

// Path 2. Two sessions share the catalog's cache. Session `a` changes the
// scalar's source inside an open transaction; only `a` sees it. Executions of
// one text alternate between the sessions: each must get the answer of its
// own snapshot (checked against the uncached run in the same session), so a
// plan kept by one is used by the other only with values it resolved equal.
#[test]
fn sessions_with_different_snapshots_never_use_each_others_values() {
    for model in MODELS {
        let env = open();
        let mut a = env.session(model);
        let mut b = env.session(model);
        for sql in SETUP {
            ok(&mut a, sql);
        }
        let text = format!("SELECT id FROM t WHERE g = {ONE_V} ORDER BY id");
        let check = |s: &mut Db, what: &str| {
            let expected = uncached(s, &text);
            let (got, plans) = run(s, &text);
            assert_eq!(got, expected, "{model}: {what}");
            (got, plans)
        };
        let (before, _) = check(&mut a, "a before");
        check(&mut b, "b before");
        ok(&mut a, "BEGIN");
        ok(&mut a, "UPDATE src SET v = 3 WHERE id = 1");
        let (in_txn, plans) = check(&mut a, "a in its transaction");
        assert_ne!(in_txn, before, "{model}: the change is visible to a");
        assert_eq!(plans, 1, "{model}");
        let (b_sees, plans) = check(&mut b, "b beside the open transaction");
        assert_eq!(
            b_sees, before,
            "{model}: b does not see the uncommitted change"
        );
        assert_eq!(plans, 1, "{model}: a's plan has a's value");
        check(&mut a, "a again");
        // A change between two executions in the same transaction.
        ok(&mut a, "UPDATE src SET v = 5 WHERE id = 1");
        check(&mut a, "a after a second change");
        check(&mut b, "b again");
        ok(&mut a, "COMMIT");
        let (committed, _) = check(&mut b, "b after the commit");
        assert_eq!(committed, check(&mut a, "a after the commit").0);
    }
}

// --- Paths 2 and 4: the property --------------------------------------------------

/// One step of the stream: which session runs it, and the statement.
#[derive(Debug, Clone)]
struct Step {
    session_b: bool,
    sql: String,
}

/// The statements with scalar subqueries. Each reads `src`, some through the
/// view, some in a derived table under LIMIT 0, some nested.
fn reads() -> Vec<String> {
    vec![
        format!("SELECT id FROM t WHERE g = {ONE_V} ORDER BY id"),
        "SELECT id, (SELECT f FROM src WHERE k = 1) FROM t ORDER BY id".to_string(),
        "SELECT (SELECT f FROM src WHERE id = 3), (SELECT MIN(f) FROM src)".to_string(),
        "SELECT a.id, a.gv, b.gv FROM tv a JOIN tv b ON a.id = b.id ORDER BY a.id".to_string(),
        format!("SELECT (SELECT MAX(g) FROM t WHERE g < {ONE_V} + 1)"),
        format!("SELECT id FROM t WHERE g IN (SELECT v FROM src WHERE v <= {ONE_V}) ORDER BY id"),
        format!("SELECT id, {ONE_V} FROM t LIMIT 0"),
        format!(
            "SELECT t.id, d.x, (SELECT MAX(v) FROM src) FROM t \
             LEFT JOIN (SELECT id, {ONE_V} AS x FROM t LIMIT 0) d ON d.id = t.id ORDER BY t.id"
        ),
        "SELECT (SELECT MAX(v) FROM src) UNION ALL SELECT g FROM t WHERE id = (SELECT MIN(v) FROM src)"
            .to_string(),
    ]
}

/// The writes: to `src` (the scalars' source: a value, NULL, a float bit,
/// no row, two rows) and statements over `t` that carry scalars themselves.
fn write_strategy() -> impl Strategy<Value = String> {
    prop_oneof![
        (1..=3i32, 0..=1i32).prop_map(|(id, k)| format!("UPDATE src SET k = {k} WHERE id = {id}")),
        (
            1..=3i32,
            prop_oneof![
                Just("NULL".to_string()),
                (0..=5i32).prop_map(|v| v.to_string())
            ]
        )
            .prop_map(|(id, v)| format!("UPDATE src SET v = {v} WHERE id = {id}")),
        (
            1..=3i32,
            prop_oneof![Just("0"), Just("'-0'"), Just("1.5"), Just("NULL")]
        )
            .prop_map(|(id, f)| format!("UPDATE src SET f = {f} WHERE id = {id}")),
        Just(format!(
            "UPDATE t SET w = {ONE_V} WHERE g >= (SELECT MIN(v) FROM src)"
        )),
        Just(format!("DELETE FROM t WHERE w = {ONE_V} + 1")),
        (1..=8i32, 0..=5i32).prop_map(|(id, g)| format!("INSERT INTO t VALUES ({id}, {g}, 0)")),
    ]
}

/// A step: a read (most often), a write, or a transaction control of
/// session `a`. Session `b` only reads and writes in autocommit, so it never
/// waits on `a`'s open transaction: it runs reads only.
fn step_strategy() -> impl Strategy<Value = Step> {
    let reads = reads();
    let read = (0..reads.len()).prop_map(move |i| reads[i].clone());
    prop_oneof![
        5 => (any::<bool>(), read).prop_map(|(session_b, sql)| Step { session_b, sql }),
        3 => write_strategy().prop_map(|sql| Step { session_b: false, sql }),
        1 => prop_oneof![Just("BEGIN"), Just("COMMIT"), Just("ROLLBACK")]
            .prop_map(|sql| Step { session_b: false, sql: sql.to_string() }),
    ]
}

/// Two sessions on a database, with the cache on or off.
struct Pair {
    a: Db,
    b: Db,
    _env: Env,
}

fn pair(model: &str, cache_on: bool) -> Pair {
    let env = open();
    let (mut a, mut b) = (env.session(model), env.session(model));
    a.set_plan_cache(cache_on);
    b.set_plan_cache(cache_on);
    for sql in SETUP {
        ok(&mut a, sql);
    }
    Pair { a, b, _env: env }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    // HOW: one stream of steps runs on two databases, each with sessions `a`
    // and `b` (`b` reads beside `a`'s open transactions); the cache is on in
    // one database and off in the other. Statement texts repeat, so the
    // cached side reuses kept plans, plans again when a value moves, and
    // shares kept plans between its two sessions. Every outcome (rows by
    // `Debug`, counts, error texts) must be equal at every step.
    #[test]
    fn scalar_plans_with_the_cache_match_without_it(
        model in prop_oneof![Just(MODELS[0]), Just(MODELS[1]), Just(MODELS[2])],
        steps in proptest::collection::vec(step_strategy(), 1..60),
    ) {
        let (mut on, mut off) = (pair(model, true), pair(model, false));
        for (index, step) in steps.iter().enumerate() {
            let (on_session, off_session) = if step.session_b {
                (&mut on.b, &mut off.b)
            } else {
                (&mut on.a, &mut off.a)
            };
            let expected = outcome(off_session.execute(&step.sql));
            let got = outcome(on_session.execute(&step.sql));
            prop_assert_eq!(got, expected, "{} step {}: {:?}", model, index, step);
        }
    }
}

// The values the test above relies on: `Debug` tells the float bits apart.
#[test]
fn debug_text_tells_negative_zero_apart() {
    assert_ne!(
        format!("{:?}", Value::Float8(interchangedb::types::Float8(-0.0))),
        format!("{:?}", Value::Float8(interchangedb::types::Float8(0.0)))
    );
}
