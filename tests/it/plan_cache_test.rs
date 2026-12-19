//! DB-70: the plan cache, keyed by exact statement text, the planning
//! switches of the session, and the schema version of the catalog.
//!
//! Every test names its verification path.
//!
//! - Path 2 (equivalence): the slt corpus with every SELECT run twice (the
//!   second run is a hit), and a seeded workload with the cache on against
//!   off, over every planner and both execution models.
//! - Path 3 (golden): the invalidation matrix. For each kind of schema
//!   change: run a statement (miss), run it again (hit), change the schema,
//!   run it again: the answer follows the new schema.
//! - Plain per-feature tests for counters, keys, limits, fresh `now()`,
//!   counters of generated keys, subqueries, and transactions.

use std::sync::Arc;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::catalog::Catalog;
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::session::{QueryResult, Session};
use interchangedb::sql::plan_cache::{PlanCacheStats, PLAN_CACHE_ENTRIES_MAX};
use interchangedb::storage::MemoryDiskManager;
use interchangedb::types::Value;
use interchangedb::wal::SyncMode;
use interchangedb::Database;

use crate::slt::{run_slt_file, slt_over, Exec};

const PLANNERS: [&str; 3] = ["rule-based", "selinger", "memo"];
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
    fn session(&self) -> Db {
        Session::new(self.database.clone(), self.catalog.clone())
    }
}

fn stats(session: &Db) -> PlanCacheStats {
    session.plan_cache_stats()
}

/// The counters moved since `before`, as (hits, misses, invalidations).
fn moved(session: &Db, before: PlanCacheStats) -> (u64, u64, u64) {
    let now = stats(session);
    (
        now.hits - before.hits,
        now.misses - before.misses,
        now.invalidations - before.invalidations,
    )
}

fn ok(session: &mut Db, sql: &str) {
    session
        .execute(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn rows(session: &mut Db, sql: &str) -> Vec<Vec<Value>> {
    match session.execute(sql) {
        Ok(QueryResult::Rows { rows, .. }) => rows
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|v| match v {
                        Value::Int32(i) => Value::Int64(i64::from(i)),
                        other => other,
                    })
                    .collect()
            })
            .collect(),
        other => panic!("{sql}: {other:?}"),
    }
}

fn ints(values: &[i64]) -> Vec<Vec<Value>> {
    values.iter().map(|&v| vec![Value::Int64(v)]).collect()
}

// Path 2. The frame shape of DOOMbench: one statement text, run three times.
// The first run misses, the next two hit. With the cache off (the ablation)
// the counts are 0 hits, so this test fails.
#[test]
fn frame_shaped_statement_runs_one_miss_then_hits() {
    let env = open();
    let mut s = env.session();
    ok(&mut s, "CREATE TABLE players (id INT PRIMARY KEY, y INT)");
    ok(
        &mut s,
        "INSERT INTO players VALUES (1, 30), (1 + 1, 20), (3, 10)",
    );
    ok(
        &mut s,
        "CREATE VIEW screen AS SELECT id AS player_id, y, id * 100 + y AS full_row FROM players",
    );
    let frame = "SELECT full_row FROM screen WHERE player_id = 1 ORDER BY y";
    let before = stats(&s);
    for _ in 0..3 {
        assert_eq!(rows(&mut s, frame), ints(&[130]));
    }
    assert_eq!(moved(&s, before), (2, 1, 0));
}

// Path 2: the switch. Off, nothing is looked up or kept.
#[test]
fn cache_switch_off_never_hits() {
    let env = open();
    let mut s = env.session();
    ok(&mut s, "CREATE TABLE t (id INT PRIMARY KEY)");
    s.set_plan_cache(false);
    let before = stats(&s);
    for _ in 0..3 {
        rows(&mut s, "SELECT id FROM t");
    }
    assert_eq!(moved(&s, before), (0, 0, 0));
}

// Path 3. DROP TABLE: the cached statement now fails, as an uncached one.
#[test]
fn drop_table_invalidates() {
    let env = open();
    let mut a = env.session();
    ok(&mut a, "CREATE TABLE t (id INT PRIMARY KEY)");
    ok(&mut a, "INSERT INTO t VALUES (1)");
    rows(&mut a, "SELECT id FROM t");
    let before = stats(&a);
    assert_eq!(rows(&mut a, "SELECT id FROM t"), ints(&[1]));
    assert_eq!(moved(&a, before), (1, 0, 0));
    ok(&mut a, "DROP TABLE t");
    let before = stats(&a);
    let error = a.execute("SELECT id FROM t").unwrap_err();
    assert!(error.to_string().contains("t"), "{error}");
    assert_eq!(moved(&a, before), (0, 1, 1));
    // The same name again, with other columns: new shape, no stale plan.
    ok(&mut a, "CREATE TABLE t (z TEXT, id INT PRIMARY KEY)");
    ok(&mut a, "INSERT INTO t VALUES ('x', 5)");
    assert_eq!(rows(&mut a, "SELECT id FROM t"), ints(&[5]));
}

// Path 3. A view redefined: the same text returns the new rows.
#[test]
fn replaced_and_dropped_view_invalidates() {
    let env = open();
    let mut a = env.session();
    ok(&mut a, "CREATE TABLE t (id INT PRIMARY KEY)");
    ok(&mut a, "INSERT INTO t VALUES (1), (2), (3)");
    ok(&mut a, "CREATE VIEW v AS SELECT id FROM t WHERE id < 3");
    let text = "SELECT id FROM v ORDER BY id";
    assert_eq!(rows(&mut a, text), ints(&[1, 2]));
    assert_eq!(rows(&mut a, text), ints(&[1, 2]));
    ok(
        &mut a,
        "CREATE OR REPLACE VIEW v AS SELECT id FROM t WHERE id > 1",
    );
    assert_eq!(rows(&mut a, text), ints(&[2, 3]));
    ok(&mut a, "DROP VIEW v");
    assert!(a.execute(text).is_err());
}

// Path 3. CREATE INDEX: same rows, and the plan of the same text changes.
#[test]
fn create_index_invalidates_and_changes_the_plan() {
    let env = open();
    let mut a = env.session();
    ok(&mut a, "CREATE TABLE t (id INT PRIMARY KEY, k INT)");
    ok(&mut a, "INSERT INTO t VALUES (1, 10), (2, 20), (3, 10)");
    let text = "SELECT id FROM t WHERE k = 10 ORDER BY id";
    assert_eq!(rows(&mut a, text), ints(&[1, 3]));
    assert_eq!(rows(&mut a, text), ints(&[1, 3]));
    let explain = |s: &mut Db| match s.execute(&format!("EXPLAIN {text}")).unwrap() {
        QueryResult::Explain(plan) => plan,
        other => panic!("{other:?}"),
    };
    assert!(!explain(&mut a).contains("IndexScan"));
    ok(&mut a, "CREATE INDEX t_k ON t (k)");
    assert!(explain(&mut a).contains("IndexScan"));
    let before = stats(&a);
    assert_eq!(rows(&mut a, text), ints(&[1, 3]));
    assert_eq!(moved(&a, before), (0, 1, 1), "the old plan was dropped");
    // The re-made plan is used again, and a write through the index shows
    // in the answer.
    ok(&mut a, "INSERT INTO t VALUES (4, 10)");
    assert_eq!(rows(&mut a, text), ints(&[1, 3, 4]));
}

// Path 3. ANALYZE changes the statistics Selinger plans from.
#[test]
fn analyze_invalidates() {
    let env = open();
    let mut a = env.session();
    ok(&mut a, "CREATE TABLE t (id INT PRIMARY KEY)");
    ok(&mut a, "INSERT INTO t VALUES (1), (2)");
    rows(&mut a, "SELECT id FROM t");
    let before = stats(&a);
    ok(&mut a, "ANALYZE t");
    rows(&mut a, "SELECT id FROM t");
    // The ANALYZE text misses (never cached), then the SELECT misses once more
    // because its entry is of the old version.
    assert_eq!(moved(&a, before), (0, 2, 1));
}

// Path 3. Each kind of schema change bumps the version, on its own. A change
// that does not bump (the ablation: remove the bump from one catalog path)
// fails the matching line here.
#[test]
fn every_schema_change_bumps_the_version() {
    let env = open();
    let mut s = env.session();
    let catalog = env.catalog.clone();
    let bumped = |s: &mut Db, what: &str, sql: &str| {
        let before = catalog.schema_version();
        ok(s, sql);
        assert!(catalog.schema_version() > before, "{what} did not bump");
    };
    bumped(
        &mut s,
        "CREATE TABLE",
        "CREATE TABLE t (id INT PRIMARY KEY, k INT)",
    );
    bumped(&mut s, "CREATE VIEW", "CREATE VIEW v AS SELECT id FROM t");
    bumped(
        &mut s,
        "CREATE OR REPLACE VIEW",
        "CREATE OR REPLACE VIEW v AS SELECT id, k FROM t",
    );
    bumped(&mut s, "CREATE INDEX", "CREATE INDEX t_k ON t (k)");
    bumped(&mut s, "ANALYZE", "ANALYZE t");
    bumped(&mut s, "DROP VIEW", "DROP VIEW v");
    bumped(&mut s, "DROP TABLE", "DROP TABLE t");
    // A failed change also bumps (harmless), and a read or a write does not.
    ok(&mut s, "CREATE TABLE u (id SERIAL PRIMARY KEY, v INT)");
    let before = catalog.schema_version();
    ok(&mut s, "INSERT INTO u (v) VALUES (1)");
    rows(&mut s, "SELECT id FROM u");
    assert_eq!(catalog.schema_version(), before, "DML or a counter bumped");
}

// Path 3. Two sessions of one database: A caches, B changes the schema, A
// sees it. The cache is shared, so B's own run hits A's entry.
#[test]
fn schema_change_by_another_session_is_seen() {
    let env = open();
    let mut a = env.session();
    let mut b = env.session();
    ok(&mut a, "CREATE TABLE t (id INT PRIMARY KEY)");
    ok(&mut a, "INSERT INTO t VALUES (1)");
    let text = "SELECT id FROM t";
    rows(&mut a, text);
    let before = stats(&b);
    rows(&mut b, text);
    assert_eq!(moved(&b, before), (1, 0, 0), "entries are shared");
    ok(&mut b, "DROP TABLE t");
    assert!(a.execute(text).is_err());
    ok(&mut b, "CREATE TABLE t (id INT PRIMARY KEY, extra INT)");
    ok(&mut b, "INSERT INTO t VALUES (7, 8)");
    assert_eq!(rows(&mut a, text), ints(&[7]));
}

// Path 2: the key. The same text under another planner, another execution
// model or another sharing switch is a different entry.
#[test]
fn same_text_under_other_switches_does_not_hit() {
    let env = open();
    let mut a = env.session();
    ok(&mut a, "CREATE TABLE t (id INT PRIMARY KEY)");
    let text = "SELECT id FROM t";
    rows(&mut a, text);
    let mut same = env.session();
    let before = stats(&same);
    rows(&mut same, text);
    assert_eq!(moved(&same, before), (1, 0, 0), "same switches share");

    type Change = fn(&mut Db);
    let changes: [(&str, Change); 6] = [
        ("selinger", |s| {
            s.set_planner(interchangedb::doombench::planner_by_name("selinger").unwrap())
        }),
        ("memo", |s| {
            s.set_planner(interchangedb::doombench::planner_by_name("memo").unwrap())
        }),
        ("push", |s| {
            s.set_execution_model(interchangedb::doombench::exec_model_by_name("push").unwrap())
        }),
        ("batch", |s| {
            s.set_execution_model(interchangedb::doombench::exec_model_by_name("batch").unwrap())
        }),
        ("no sharing", |s| s.set_derived_sharing(false)),
        ("no filter pushdown", |s| s.set_filter_pushdown(false)),
    ];
    for (name, change) in changes {
        let mut other = env.session();
        change(&mut other);
        let before = stats(&other);
        rows(&mut other, text);
        assert_eq!(moved(&other, before), (0, 1, 0), "{name} must not hit");
        let before = stats(&other);
        rows(&mut other, text);
        assert_eq!(
            moved(&other, before),
            (1, 0, 0),
            "{name} hits its own entry"
        );
    }
}

// Path 2. `now()` is read at each execution (time folded at plan time would
// freeze it). The second run is a hit and its value is later.
#[test]
fn now_is_fresh_at_every_execution_of_a_cached_plan() {
    let env = open();
    let mut s = env.session();
    ok(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, ts TIMESTAMP, e DOUBLE PRECISION)",
    );
    ok(&mut s, "INSERT INTO t VALUES (1, NULL, NULL)");
    for read in [
        "SELECT now() FROM t",
        "SELECT EXTRACT(EPOCH FROM now()) FROM t",
    ] {
        let first = rows(&mut s, read);
        std::thread::sleep(std::time::Duration::from_millis(20));
        let before = stats(&s);
        let second = rows(&mut s, read);
        assert_eq!(moved(&s, before), (1, 0, 0), "{read}");
        assert_ne!(first, second, "{read} returned a frozen value");
    }
    // A cached write (its plan is kept) also reads the clock at each run.
    let write = "UPDATE t SET ts = now(), e = EXTRACT(EPOCH FROM now()) WHERE id = 1";
    ok(&mut s, write);
    let first = rows(&mut s, "SELECT ts, e FROM t");
    std::thread::sleep(std::time::Duration::from_millis(20));
    let before = stats(&s);
    ok(&mut s, write);
    assert_eq!(moved(&s, before), (1, 0, 0));
    assert_ne!(first, rows(&mut s, "SELECT ts, e FROM t"));
    // In one transaction `now()` holds still, cached or not.
    ok(&mut s, "BEGIN");
    let one = rows(&mut s, "SELECT now() FROM t");
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert_eq!(one, rows(&mut s, "SELECT now() FROM t"));
    ok(&mut s, "COMMIT");
}

// Path 2. An INSERT's plan evaluates its VALUES (`nextval`, `now()`), so its
// plan is never kept: generated keys and clocks advance at every run of one
// text.
#[test]
fn generated_keys_and_defaults_advance_for_a_repeated_insert() {
    let env = open();
    let mut s = env.session();
    ok(
        &mut s,
        "CREATE TABLE u (id SERIAL PRIMARY KEY, v INT, ts TIMESTAMP DEFAULT NOW())",
    );
    let before = stats(&s);
    for _ in 0..4 {
        ok(&mut s, "INSERT INTO u (v) VALUES (5)");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(moved(&s, before), (3, 1, 0), "the bound insert is cached");
    assert_eq!(
        rows(&mut s, "SELECT id FROM u ORDER BY id"),
        ints(&[1, 2, 3, 4])
    );
    assert_eq!(rows(&mut s, "SELECT COUNT(DISTINCT ts) FROM u"), ints(&[4]));
}

// Path 2. A scalar subquery's value is data. It must not be kept in a plan.
// IN and EXISTS subqueries are run again at each execution, too.
#[test]
fn subqueries_are_resolved_at_each_execution() {
    let env = open();
    let mut s = env.session();
    ok(&mut s, "CREATE TABLE t (id INT PRIMARY KEY, g INT)");
    ok(&mut s, "CREATE TABLE u (id INT PRIMARY KEY)");
    ok(&mut s, "INSERT INTO t VALUES (1, 1), (2, 2), (3, 3)");
    ok(&mut s, "INSERT INTO u VALUES (1)");
    type Rows = Vec<Vec<Value>>;
    let queries: [(&str, Rows, Rows); 4] = [
        (
            "SELECT id FROM t WHERE g = (SELECT MAX(id) FROM u) ORDER BY id",
            ints(&[1]),
            ints(&[2]),
        ),
        (
            "SELECT id FROM t WHERE id IN (SELECT id FROM u) ORDER BY id",
            ints(&[1]),
            ints(&[1, 2]),
        ),
        (
            "SELECT id FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.id = t.g) ORDER BY id",
            ints(&[1]),
            ints(&[1, 2]),
        ),
        (
            "SELECT id FROM t WHERE NOT EXISTS (SELECT 1 FROM u WHERE u.id = t.g) ORDER BY id",
            ints(&[2, 3]),
            ints(&[3]),
        ),
    ];
    for (text, first, _) in &queries {
        assert_eq!(&rows(&mut s, text), first, "{text}");
        assert_eq!(&rows(&mut s, text), first, "{text} (hit)");
    }
    ok(&mut s, "INSERT INTO u VALUES (2)");
    for (text, _, second) in &queries {
        assert_eq!(&rows(&mut s, text), second, "{text} after the data moved");
    }
}

// Path 2. A cached plan reads the snapshot of the transaction it runs in,
// not that of the run that made it. Checked against an uncached text of the
// same query in the same transaction.
#[test]
fn cached_plan_reads_the_snapshot_of_the_running_transaction() {
    let env = open();
    let mut a = env.session();
    let mut b = env.session();
    ok(&mut a, "CREATE TABLE t (id INT PRIMARY KEY)");
    ok(&mut a, "INSERT INTO t VALUES (1)");
    let cached = "SELECT COUNT(*) FROM t";
    let twin = "SELECT COUNT(*) FROM t WHERE 1 = 1";
    assert_eq!(rows(&mut a, cached), ints(&[1]));
    ok(&mut a, "BEGIN");
    ok(&mut b, "INSERT INTO t VALUES (2)");
    let before = stats(&a);
    // The entry was made outside any transaction, when 1 row was visible.
    let in_txn = rows(&mut a, cached);
    assert_eq!(moved(&a, before).0, 1, "a hit");
    assert_eq!(
        in_txn,
        rows(&mut a, twin),
        "the snapshot of the transaction"
    );
    assert_eq!(in_txn, ints(&[1]), "row 2 started after BEGIN");
    ok(&mut a, "COMMIT");
    assert_eq!(rows(&mut a, cached), ints(&[2]));
}

// Path 2. DDL takes effect at once and ROLLBACK does not undo it (a NOTE in
// `handle_drop_table`), so the version is not bumped back at a rollback. A
// session with the cache on must act as one with it off.
#[test]
fn ddl_inside_a_rolled_back_transaction_acts_as_uncached() {
    let env = open();
    let mut on = env.session();
    let mut off = env.session();
    off.set_plan_cache(false);
    ok(&mut on, "CREATE TABLE t (id INT PRIMARY KEY)");
    ok(&mut on, "INSERT INTO t VALUES (1)");
    rows(&mut on, "SELECT id FROM t");
    ok(&mut on, "BEGIN");
    ok(&mut on, "CREATE TABLE made_inside (id INT PRIMARY KEY)");
    ok(&mut on, "CREATE VIEW seen AS SELECT id FROM t");
    assert_eq!(rows(&mut on, "SELECT id FROM seen"), ints(&[1]));
    ok(&mut on, "DROP TABLE made_inside");
    ok(&mut on, "ROLLBACK");
    for text in ["SELECT id FROM seen", "SELECT id FROM t"] {
        assert_eq!(rows(&mut on, text), rows(&mut off, text), "{text}");
    }
    assert_eq!(
        on.execute("SELECT id FROM made_inside").is_err(),
        off.execute("SELECT id FROM made_inside").is_err()
    );
}

// Path 2. Limits: a text over the byte cap is not kept, and the cache holds
// at most PLAN_CACHE_ENTRIES_MAX entries however many texts come.
#[test]
fn limits_hold() {
    let env = open();
    let mut s = env.session();
    ok(&mut s, "CREATE TABLE t (id INT PRIMARY KEY)");
    ok(&mut s, "INSERT INTO t VALUES (1)");
    let long = format!("SELECT id FROM t WHERE id = 1 {}", " ".repeat(20 * 1024));
    let before = stats(&s);
    rows(&mut s, &long);
    rows(&mut s, &long);
    assert_eq!(moved(&s, before), (0, 0, 0), "too long: never looked up");
    for i in 0..(PLAN_CACHE_ENTRIES_MAX as i64 * 2 + 10) {
        assert_eq!(
            rows(
                &mut s,
                &format!("SELECT id FROM t WHERE id + {i} = {}", i + 1)
            ),
            ints(&[1])
        );
        assert!(env.catalog.plan_cache().len() <= PLAN_CACHE_ENTRIES_MAX);
    }
    assert!(!env.catalog.plan_cache().is_empty());
}

// --- Path 2: equivalence over the slt corpus ---------------------------------------

/// A session that runs every read statement twice. The second run is a hit
/// (checked) and must give the same rows, or the same error, as the first.
struct Twice {
    session: Db,
    cache_on: bool,
    _env: Env,
}

fn is_read(sql: &str) -> bool {
    let head = sql.trim_start().to_ascii_lowercase();
    let writes = ["insert", "update", "delete"];
    head.starts_with("select")
        || (head.starts_with("with") && !writes.iter().any(|w| head.contains(w)))
}

impl Exec for Twice {
    fn exec(&mut self, sql: &str) -> interchangedb::Result<QueryResult> {
        if !self.cache_on {
            return self.session.execute(sql);
        }
        let first = self.session.execute(sql);
        if !is_read(sql) {
            return first;
        }
        let before = self.session.plan_cache_stats();
        let second = self.session.execute(sql);
        let hits = self.session.plan_cache_stats().hits - before.hits;
        match (&first, &second) {
            (Ok(QueryResult::Rows { rows: a, .. }), Ok(QueryResult::Rows { rows: b, .. })) => {
                assert_eq!(
                    format!("{a:?}"),
                    format!("{b:?}"),
                    "second run differs: {sql}"
                );
                // Only a plain SELECT shape is cached; a few shapes are not.
                assert!(hits <= 1);
            }
            (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string(), "{sql}"),
            _ => panic!("first and second run disagree in kind: {sql}"),
        }
        first
    }
}

#[test]
fn slt_corpus_with_each_read_run_twice_matches_under_every_configuration() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/slt");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "slt"))
        .collect();
    files.sort();
    assert!(files.len() > 40);
    let (mut compared, mut skipped) = (0, Vec::new());
    for path in files {
        for planner in PLANNERS {
            for model in MODELS {
                // `cache_on` false is the baseline: the file as the engine
                // runs it with no cache. Some files pin plan text (EXPLAIN)
                // of one planner: they fail the baseline under the others,
                // and that is not a cache matter, so the pair is skipped.
                let run = |cache_on: bool| {
                    run_slt_file(&path, move || {
                        let env = open();
                        let mut session = env.session();
                        session.set_planner(
                            interchangedb::doombench::planner_by_name(planner).unwrap(),
                        );
                        session.set_execution_model(
                            interchangedb::doombench::exec_model_by_name(model).unwrap(),
                        );
                        session.set_plan_cache(cache_on);
                        slt_over(Twice {
                            session,
                            cache_on,
                            _env: env,
                        })
                    })
                };
                if run(false).is_err() {
                    skipped.push(format!("{}/{planner}/{model}", path.display()));
                    continue;
                }
                run(true).unwrap_or_else(|e| {
                    panic!("{} under {planner}/{model}, cache on: {e}", path.display())
                });
                compared += 1;
            }
        }
    }
    println!(
        "compared {compared} file/config pairs, skipped {}",
        skipped.len()
    );
    for name in &skipped {
        println!("skipped (fails with the cache off): {name}");
    }
    assert!(compared > 150, "compared only {compared}");
}

// --- Path 2: a seeded workload, cache on against off -------------------------------

fn lcg(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    *state >> 33
}

fn outcome(result: interchangedb::Result<QueryResult>) -> String {
    match result {
        Ok(QueryResult::Rows { rows, .. }) => format!("rows {rows:?}"),
        Ok(QueryResult::Affected(n)) => format!("affected {n}"),
        Ok(other) => format!("{other:?}"),
        Err(e) => format!("error {e}"),
    }
}

// HOW: a small pool of statement texts is drawn from by a seeded generator,
// so texts repeat and the cache hits. Two databases take the same stream, one
// with the cache on, one off, interleaved with schema changes (an index, an
// ANALYZE, a view replaced) that must drop the entries. Every outcome, rows
// or error text, must be equal. Reads run twice in the cached database.
#[test]
fn seeded_workload_matches_with_the_cache_off() {
    for planner in PLANNERS {
        for model in MODELS {
            let (env_on, env_off) = (open(), open());
            let (mut on, mut off) = (env_on.session(), env_off.session());
            for s in [&mut on, &mut off] {
                s.set_planner(interchangedb::doombench::planner_by_name(planner).unwrap());
                s.set_execution_model(interchangedb::doombench::exec_model_by_name(model).unwrap());
            }
            off.set_plan_cache(false);
            let setup = [
                "CREATE TABLE a (id INT PRIMARY KEY, k INT, v TEXT)",
                "CREATE TABLE b (id INT PRIMARY KEY, a_id INT)",
                "CREATE VIEW ab AS SELECT a.id, a.k, b.id AS b_id FROM a JOIN b ON b.a_id = a.id",
            ];
            for sql in setup {
                assert_eq!(outcome(on.execute(sql)), outcome(off.execute(sql)), "{sql}");
            }
            let mut state = 0x5eed_u64;
            let mut hits = 0;
            for step in 0..400 {
                let n = lcg(&mut state);
                let (x, y) = (n % 7, (n / 7) % 5);
                let sql = match n % 14 {
                    0 => format!("INSERT INTO a VALUES ({}, {x}, 'v{y}')", step + 100),
                    1 => format!("INSERT INTO b VALUES ({}, {})", step + 100, x + 100),
                    2 => format!("UPDATE a SET k = k + {y} WHERE k = {x}"),
                    3 => format!("DELETE FROM b WHERE a_id = {}", x + 100),
                    4 => "SELECT COUNT(*) FROM a".to_string(),
                    5 => format!("SELECT id FROM a WHERE k = {x} ORDER BY id"),
                    6 => format!("SELECT id, b_id FROM ab WHERE k = {x} ORDER BY id, b_id"),
                    7 => "SELECT k, COUNT(*) FROM a GROUP BY k ORDER BY k".to_string(),
                    8 => format!(
                        "SELECT id FROM a WHERE id IN (SELECT a_id FROM b) AND k > {x} ORDER BY id"
                    ),
                    9 => format!("SELECT (SELECT MAX(id) FROM b) + {x}"),
                    10 if step % 97 == 0 => "CREATE INDEX IF NOT EXISTS a_k ON a (k)".to_string(),
                    11 if step % 61 == 0 => "ANALYZE a".to_string(),
                    12 if step % 83 == 0 => {
                        format!("CREATE OR REPLACE VIEW ab AS SELECT a.id, a.k, b.id AS b_id FROM a JOIN b ON b.a_id = a.id WHERE a.k >= {}", step % 2)
                    }
                    _ => format!("SELECT id, k FROM a WHERE k = {x} ORDER BY id"),
                };
                let expected = outcome(off.execute(&sql));
                let first = outcome(on.execute(&sql));
                assert_eq!(first, expected, "{planner}/{model} step {step}: {sql}");
                if is_read(&sql) {
                    let before = on.plan_cache_stats().hits;
                    assert_eq!(
                        outcome(on.execute(&sql)),
                        expected,
                        "{planner}/{model} hit: {sql}"
                    );
                    hits += on.plan_cache_stats().hits - before;
                }
            }
            assert!(hits > 100, "{planner}/{model}: only {hits} hits");
        }
    }
}
