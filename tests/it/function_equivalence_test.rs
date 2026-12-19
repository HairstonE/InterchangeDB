//! SQL-3: scalar function queries give identical rows under all three
//! planners and both execution models (path 2, equivalence). The slt runner
//! covers only the default configuration, so this proves the functions do not
//! depend on one planner or model. Each case names its expected row count so a
//! config that agrees on a wrong empty answer still fails. Rows are compared
//! sorted unless the query has an ORDER BY (then order is part of the answer).

use std::sync::Arc;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::catalog::Catalog;
use interchangedb::doombench::{exec_model_by_name, planner_by_name};
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::session::{QueryResult, Session};
use interchangedb::storage::MemoryDiskManager;
use interchangedb::types::{Decimal, Value};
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

/// (sql, expected row count) pairs: functions in the select list, WHERE,
/// GROUP BY, HAVING, ORDER BY, inside aggregates, with a join, and with no FROM.
const CASES: &[(&str, usize)] = &[
    ("SELECT id, abs(b - 35), mod(b, 7), b % 4 FROM t ORDER BY id", 6),
    ("SELECT id FROM t WHERE upper(c) = 'X' AND mod(b, 20) = 0", 1),
    ("SELECT id, coalesce(a, 0), nullif(c, 'x') FROM t ORDER BY id", 6),
    ("SELECT greatest(a, 2), least(a, 2, b) FROM t", 6),
    ("SELECT upper(c), count(*), sum(abs(b - 35)) FROM t GROUP BY upper(c) ORDER BY 1", 2),
    ("SELECT c || '-' || a, length(c || c) FROM t WHERE a IS NOT NULL ORDER BY 1, 2", 5),
    ("SELECT c, count(*) FROM t GROUP BY c HAVING max(length(c)) = 1 AND abs(sum(b) - 100) >= 0 ORDER BY c", 2),
    ("SELECT id FROM t ORDER BY abs(b - 35), id LIMIT 4", 4),
    ("SELECT u.id, repeat(t.c, 2), position('y' IN t.c) FROM t JOIN u ON t.id = u.id ORDER BY 1", 3),
    ("SELECT substr('abcdef', 2, 3), trim('  x  '), power(2, 10), concat('a', NULL, 1), version()", 1),
];

#[test]
fn functions_match_across_planners_and_models() {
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

/// Run `sql` and return its rows as Debug strings, one per row.
fn run_rows(s: &mut Session<BTreeEngine>, sql: &str) -> Vec<String> {
    match s.execute(sql) {
        Ok(QueryResult::Rows { rows, .. }) => rows.iter().map(|r| format!("{r:?}")).collect(),
        other => panic!("`{sql}` gave {other:?}"),
    }
}

/// Review SQL-3 findings 1 and 2 (path 2, both models): a function whose
/// result type the binder unifies returns exactly that type at run time even
/// when another argument is NULL (so `+ 1` is not NULL), and COALESCE stops
/// at the first non-NULL argument so a later failing argument never runs.
/// Method: the table rows put the NULL on each side; expected values were
/// checked against PostgreSQL 18 on a TEMP table with the same rows.
#[test]
fn unified_result_type_and_lazy_coalesce_in_both_models() {
    for (model, name) in interchangedb::doombench::EXEC_MODEL_NAMES.map(|model| (model, model)) {
        let (mut s, _dir) = setup();
        s.set_execution_model(exec_model_by_name(model).unwrap());
        for sql in [
            "CREATE TABLE w (id INT PRIMARY KEY, a INT, b BIGINT, d DECIMAL(12,2), n INT, dz INT, r BIGINT)",
            "INSERT INTO w VALUES (1, 7, NULL, NULL, 7, 0, 99), (2, NULL, 5, 1.25, 7, 0, 99), (3, NULL, NULL, NULL, 7, 0, 99)",
        ] {
            s.execute(sql).unwrap();
        }
        // Finding 1: the SELECT, with the sum going through BIGINT arithmetic.
        let got = run_rows(
            &mut s,
            "SELECT id, COALESCE(a, b) + 1, GREATEST(a, b) + 1, LEAST(a, b) + 1 FROM w ORDER BY id",
        );
        assert_eq!(got.len(), 3, "{name}");
        assert!(got[0].contains("Int64(8)"), "{name}: {got:?}");
        assert!(got[1].contains("Int64(6)"), "{name}: {got:?}");
        assert!(got[2].matches("Null").count() == 3, "{name}: {got:?}");
        // INT / DECIMAL and BIGINT / DECIMAL mixes with a NULL side.
        let got = run_rows(
            &mut s,
            "SELECT id, GREATEST(a, d) + 1, LEAST(b, d) + 1 FROM w ORDER BY id",
        );
        assert!(
            got[0].contains("mantissa: 800") && got[0].contains("Null"),
            "{name}: {got:?}"
        );
        assert!(got[1].contains("mantissa: 225"), "{name}: {got:?}");
        // The UPDATE of the review: 8, not NULL.
        s.execute("UPDATE w SET r = COALESCE(a, b) + 1 WHERE id = 1")
            .unwrap();
        let got = run_rows(&mut s, "SELECT r FROM w WHERE id = 1");
        assert!(got[0].contains("Int64(8)"), "{name}: {got:?}");
        // Grouped: three groups (8, 6, NULL), one row each.
        let got = run_rows(
            &mut s,
            "SELECT COALESCE(a, b) + 1, COUNT(*) FROM w GROUP BY COALESCE(a, b) + 1 ORDER BY 1",
        );
        assert_eq!(got.len(), 3, "{name}: {got:?}");
        // Prepared: `$1` is one argument; the other column is NULL for row 1.
        let ps = s
            .prepare("SELECT COALESCE($1, b) + 1, GREATEST($1, b) + 1 FROM w WHERE id = 1")
            .unwrap();
        match s.execute_prepared(&ps, &[Value::Int32(7)]).unwrap() {
            QueryResult::Rows { rows, .. } => {
                let text = format!("{rows:?}");
                assert_eq!(text.matches("Int64(8)").count(), 2, "{name}: {text}");
            }
            other => panic!("{name}: {other:?}"),
        }
        // Finding 2: n = 7, dz = 0; MOD(7, 0) would raise if it ran.
        for sql in [
            "SELECT COALESCE(n, MOD(n, dz)) FROM w",
            "SELECT COALESCE(n, MOD(n, dz)), COUNT(*) FROM w GROUP BY COALESCE(n, MOD(n, dz))",
        ] {
            let got = run_rows(&mut s, sql);
            assert!(got[0].contains("Int32(7)"), "{name}: {got:?}");
        }
        // GREATEST evaluates every argument, as Postgres does.
        assert!(
            s.execute("SELECT GREATEST(n, MOD(n, dz)) FROM w").is_err(),
            "{name}"
        );
    }
}

/// Review SQL-3 finding 3 (path 3 sibling): `concat` renders a boolean as
/// `t` / `f`, `||` as `true` / `false`, as Postgres does.
#[test]
fn concat_renders_booleans_as_postgres_does() {
    let (mut s, _dir) = setup();
    let got = run_rows(&mut s, "SELECT concat('s=', true, false), 'a' || true");
    assert_eq!(got.len(), 1);
    assert!(
        got[0].contains("s=tf") && got[0].contains("atrue"),
        "{got:?}"
    );
}

/// Review SQL-3 round 2 (path 2, both models): the call's type comes only
/// from typed arguments, an integer literal aligns with an INT argument, an
/// untyped argument is cast to the result, an outer column keeps its real
/// type, and CHAR / VARCHAR meet in one text type. Expected values checked
/// against PostgreSQL 18 on TEMP tables with the same rows.
#[test]
fn call_type_rule_in_both_models() {
    for model in interchangedb::doombench::EXEC_MODEL_NAMES {
        let (mut s, _dir) = setup();
        s.set_execution_model(exec_model_by_name(model).unwrap());
        for sql in [
            "CREATE TABLE k (id INT PRIMARY KEY, n INT)",
            "INSERT INTO k VALUES (1, 13), (2, 23), (3, 5), (4, -4)",
            "CREATE TABLE o (id INT PRIMARY KEY, amount DECIMAL(6,2))",
            "INSERT INTO o VALUES (1, 7.50), (2, 8.00)",
            "CREATE TABLE one (id INT PRIMARY KEY)",
            "INSERT INTO one VALUES (1)",
            "CREATE TABLE s2 (id INT PRIMARY KEY, c CHAR(4), v VARCHAR(4))",
            "INSERT INTO s2 VALUES (1, 'x', 'x'), (2, 'x', 'x'), (3, NULL, 'x'), (4, 'x', NULL)",
        ] {
            s.execute(sql).unwrap();
        }
        // The literal aligns: the result is INT, so the UPDATE is accepted.
        for set in ["n % 10", "mod(n, 10)", "greatest(n, 0)", "coalesce(n, 0)"] {
            s.execute(&format!("UPDATE k SET n = {set} WHERE id = 3"))
                .unwrap_or_else(|e| panic!("{model}: SET n = {set}: {e}"));
        }
        s.execute("UPDATE k SET n = n % 10").unwrap();
        let got = run_rows(&mut s, "SELECT n FROM k ORDER BY id");
        assert_eq!(got.len(), 4, "{model}");
        assert!(
            got[0].contains("Int32(3)")
                && got[1].contains("Int32(3)")
                && got[3].contains("Int32(-4)"),
            "{model}: {got:?}"
        );
        // Grouped on `n % 10`, which is also in the select list.
        let got = run_rows(
            &mut s,
            "SELECT n % 10, COUNT(*) FROM k GROUP BY n % 10 ORDER BY 1",
        );
        assert_eq!(got.len(), 3, "{model}: {got:?}");
        // A correlated decimal column keeps its type: 7.50 % 2 = 1.50.
        let got = run_rows(
            &mut s,
            "SELECT id FROM o WHERE EXISTS (SELECT 1 FROM one WHERE mod(o.amount, 2) = 1.50)",
        );
        assert_eq!(got.len(), 1, "{model}: {got:?}");
        assert!(got[0].contains("Int32(1)"), "{model}: {got:?}");
        // CHAR and VARCHAR under one text type: one distinct row.
        let got = run_rows(&mut s, "SELECT DISTINCT coalesce(c, v) FROM s2");
        assert_eq!(got.len(), 1, "{model}: {got:?}");
        // No argument has a type: a bind error that asks for a CAST.
        let err = s.prepare("SELECT mod($1, $2)").unwrap_err().to_string();
        assert!(
            err.contains("mod") && err.contains("CAST"),
            "{model}: {err}"
        );
        let ps = s
            .prepare("SELECT mod(CAST($1 AS DECIMAL(6,2)), CAST($2 AS DECIMAL(6,2)))")
            .unwrap();
        let params = [
            Value::Decimal(Decimal::from_i64_with_scale(550, 2)),
            Value::Decimal(Decimal::from_i64_with_scale(200, 2)),
        ];
        match s.execute_prepared(&ps, &params).unwrap() {
            QueryResult::Rows { rows, .. } => {
                let text = format!("{rows:?}");
                assert!(text.contains("mantissa: 150"), "{model}: {text}");
            }
            other => panic!("{model}: {other:?}"),
        }
    }
}

/// Review SQL-3 round 3 (path 2, both models): a text call never cuts a
/// value to one argument's length, and the integer-literal anchor skips
/// untyped arguments wherever they stand. Expected values checked against
/// PostgreSQL 18 on TEMP tables.
#[test]
fn text_never_cut_and_literal_anchor_skips_untyped() {
    for model in interchangedb::doombench::EXEC_MODEL_NAMES {
        let (mut s, _dir) = setup();
        s.set_execution_model(exec_model_by_name(model).unwrap());
        for sql in [
            "CREATE TABLE contacts (id INT PRIMARY KEY, name VARCHAR(8), short VARCHAR(4))",
            "INSERT INTO contacts VALUES (1, 'Bob', NULL)",
            "CREATE TABLE counters (id INT PRIMARY KEY, n INT)",
            "INSERT INTO counters VALUES (1, 7), (2, 7), (3, 7), (4, 7)",
        ] {
            s.execute(sql).unwrap();
        }
        // A parameter beside the literal '' is not cut to length 0.
        let ps = s
            .prepare("UPDATE contacts SET name = COALESCE($1, '') WHERE id = 1")
            .unwrap();
        s.execute_prepared(&ps, &[Value::Varchar("Alice".into())])
            .unwrap();
        let got = run_rows(&mut s, "SELECT name FROM contacts");
        assert!(got[0].contains("Alice"), "{model}: {got:?}");
        // A VARCHAR(4) column beside a longer literal: no cut, for every
        // text-returning unified function.
        let got = run_rows(
            &mut s,
            "SELECT COALESCE(short, 'abcdefgh'), GREATEST(short, 'abcdefgh'), \
             LEAST('abcdefgh', short), COALESCE(name, short) FROM contacts",
        );
        assert!(
            got[0].matches("abcdefgh").count() == 3 && got[0].contains("Alice"),
            "{model}: {got:?}"
        );
        // The column's own length check still fires on assignment.
        assert!(
            s.execute("UPDATE contacts SET short = COALESCE(short, 'abcdefgh')")
                .is_err(),
            "{model}"
        );
        // The anchor skips a leading NULL; the literal becomes INT.
        s.execute("UPDATE counters SET n = COALESCE(NULL, n, 0) WHERE id = 1")
            .unwrap();
        s.execute("UPDATE counters SET n = GREATEST(0, n) WHERE id = 2")
            .unwrap();
        let ps = s
            .prepare("UPDATE counters SET n = COALESCE($1, n, 0) WHERE id = 3")
            .unwrap();
        s.execute_prepared(&ps, &[Value::Null]).unwrap();
        let got = run_rows(&mut s, "SELECT n FROM counters ORDER BY id");
        for row in &got[..3] {
            assert!(row.contains("Int32(7)"), "{model}: {got:?}");
        }
    }
}
