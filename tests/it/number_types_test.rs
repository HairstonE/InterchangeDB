//! DB-01b: the number type rule, the parts a `.slt` file cannot say.
//!
//! `tests/slt/number_types.slt` pins values and errors against Postgres 18.
//! This file pins what an slt cell hides or cannot reach: the TYPE of each
//! result (every expectation below was read with `pg_typeof` on Postgres 18),
//! prepared-statement parameters (rule 4: a `$n` beside a typed operand takes
//! its type) and statements that carry a `$n` through `Session::execute`
//! (Q-102). All of it runs on every preset (engine), every planner and both execution models.
//!
//! Path 2 (equivalence): the same statements, every planner x model, one answer.

use interchangedb::doombench::{exec_model_by_name, planner_by_name};
use interchangedb::preset::{open_scratch, AnySession, OpenDb, Preset};
use interchangedb::session::QueryResult;
use interchangedb::types::{ColumnType, Value};
use interchangedb::wal::SyncMode;

const PLANNERS: [&str; 3] = ["rule-based", "selinger", "memo"];
const MODELS: [&str; 3] = interchangedb::doombench::EXEC_MODEL_NAMES;

/// A scratch database for `preset` with the planner and model overridden, and
/// the test tables loaded. The `OpenDb` keeps the scratch directory alive.
fn session(preset: &'static Preset, planner: &str, model: &str) -> (AnySession, OpenDb) {
    let db = open_scratch(preset, SyncMode::NoSync).unwrap();
    let mut s = db.session();
    s.set_planner(planner_by_name(planner).unwrap());
    s.set_execution_model(exec_model_by_name(model).unwrap());
    for sql in [
        "CREATE TABLE nt (id INT PRIMARY KEY, a INT, b BIGINT, c DECIMAL(10,2))",
        "INSERT INTO nt VALUES (1, 7, 7, 7.50), (2, 2147483647, 2147483648, -1.25), (3, -5, -5, -2.50)",
    ] {
        s.execute(sql).unwrap();
    }
    (s, db)
}

/// The one matrix helper: every preset (engine) x planner x execution model.
/// A failure message names the config through the `config` string.
fn for_each_config(check: impl Fn(&mut AnySession, &str)) {
    for preset in Preset::all() {
        for planner in PLANNERS {
            for model in MODELS {
                let (mut s, _db) = session(preset, planner, model);
                check(&mut s, &format!("{} x {planner} x {model}", preset.name));
            }
        }
    }
}

fn rows(r: QueryResult) -> Vec<Vec<Value>> {
    match r {
        QueryResult::Rows { rows, .. } => rows,
        other => panic!("expected Rows, got {other:?}"),
    }
}

fn first_type(s: &mut AnySession, sql: &str) -> ColumnType {
    match s.execute(sql).unwrap() {
        // Precision is not part of the rule (a numeric result carries its
        // operands' scale); compare the scale only.
        QueryResult::Rows { schema, .. } => match schema.columns[0].ty {
            ColumnType::Decimal { scale, .. } => ColumnType::Decimal {
                precision: 18,
                scale,
            },
            other => other,
        },
        other => panic!("expected Rows, got {other:?}"),
    }
}

/// Every result type below equals Postgres 18's `pg_typeof` for the same query
/// (integer = Int32, bigint = Int64, numeric = Decimal).
#[test]
fn result_types_follow_the_promotion_order() {
    let dec = |scale| ColumnType::Decimal {
        precision: 18,
        scale,
    };
    let cases: [(&str, ColumnType); 15] = [
        ("SELECT 1", ColumnType::Int32),
        ("SELECT 2147483647", ColumnType::Int32),
        ("SELECT -2147483648", ColumnType::Int32),
        ("SELECT 2147483648", ColumnType::Int64),
        ("SELECT -2147483649", ColumnType::Int64),
        ("SELECT a + a FROM nt", ColumnType::Int32),
        ("SELECT a / a FROM nt", ColumnType::Int32),
        ("SELECT a + b FROM nt", ColumnType::Int64),
        ("SELECT b + a FROM nt", ColumnType::Int64),
        ("SELECT a + 2147483648 FROM nt", ColumnType::Int64),
        ("SELECT a + c FROM nt", dec(2)),
        ("SELECT b * c FROM nt", dec(2)),
        (
            "SELECT CASE WHEN id = 1 THEN a ELSE b END FROM nt",
            ColumnType::Int64,
        ),
        ("SELECT COALESCE(a, b) FROM nt", ColumnType::Int64),
        ("SELECT count(*) FROM nt", ColumnType::Int64),
    ];
    for_each_config(|s, config| {
        for (sql, expected) in &cases {
            // Row 2 holds the int4 maximum, where `a + a` is an error; the
            // type is read from row 1.
            let sql = if sql.contains("FROM nt") {
                format!("{sql} WHERE id = 1")
            } else {
                sql.to_string()
            };
            assert_eq!(first_type(s, &sql), *expected, "{config}: {sql}");
        }
        // sum(int4) is bigint in Postgres, too.
        assert_eq!(
            first_type(s, "SELECT sum(a) FROM nt"),
            ColumnType::Int64,
            "{config}"
        );
    });
}

/// Rule 6: arithmetic that overflows its type is an error on every config.
#[test]
fn overflow_and_division_by_zero_are_errors_on_every_config() {
    for_each_config(|s, config| {
        for (sql, message) in [
            ("SELECT a + 1 FROM nt WHERE id = 2", "integer out of range"),
            (
                "SELECT b * b * 2 FROM nt WHERE id = 2",
                "bigint out of range",
            ),
            (
                "SELECT a / (a - a) FROM nt WHERE id = 1",
                "division by zero",
            ),
        ] {
            let err = s.execute(sql).expect_err(sql).to_string();
            assert!(err.contains(message), "{config}: {sql}: {err}");
        }
    });
}

/// Rule 4 for parameters: a `$n` beside a typed operand takes that type. An
/// int8 value for an int4 column converts when it fits; text parses; neither
/// changes the plan (the value is folded into a literal before planning).
#[test]
fn parameters_take_the_type_of_the_other_side() {
    for_each_config(|s, config| {
        let ps = s.prepare("SELECT id FROM nt WHERE a = $1").unwrap();
        for param in [Value::Int32(7), Value::Int64(7), Value::Varchar("7".into())] {
            let got = rows(
                s.execute_prepared(&ps, std::slice::from_ref(&param))
                    .unwrap(),
            );
            assert_eq!(got, vec![vec![Value::Int32(1)]], "{config}: {param:?}");
        }
        // An int8 parameter beyond int4 matches nothing: Postgres compares
        // `a = $1::int8` as int8 (psql: no row, no error). It used to raise.
        let got = rows(
            s.execute_prepared(&ps, &[Value::Int64(2_147_483_648)])
                .unwrap(),
        );
        assert!(got.is_empty(), "{config}: out of range matches nothing");
        // Quoted text IS typed as the column: out of range is an error.
        let err = s
            .execute_prepared(&ps, &[Value::Varchar("2147483648".into())])
            .expect_err("text out of range");
        assert!(err.to_string().contains("out of range"), "{config}: {err}");
        // Text that is not a number is an error, not UNKNOWN.
        let err = s
            .execute_prepared(&ps, &[Value::Varchar("x".into())])
            .expect_err("bad text");
        assert!(
            err.to_string().contains("invalid input syntax"),
            "{config}: {err}"
        );
        // Beside a bigint column the same int4 value widens.
        let ps = s.prepare("SELECT id FROM nt WHERE b = $1").unwrap();
        let got = rows(s.execute_prepared(&ps, &[Value::Int32(7)]).unwrap());
        assert_eq!(got, vec![vec![Value::Int32(1)]], "{config}");
        // In arithmetic a number parameter keeps its own type and the operator
        // promotes: int4 + int8 is int8 (psql: `PREPARE q(int8) AS SELECT 7 + $1;
        // EXECUTE q(1)` is bigint 8); an int4 value stays int4.
        let ps = s.prepare("SELECT a + $1 FROM nt WHERE id = 1").unwrap();
        let got = rows(s.execute_prepared(&ps, &[Value::Int64(1)]).unwrap());
        assert_eq!(got, vec![vec![Value::Int64(8)]], "{config}");
        let got = rows(s.execute_prepared(&ps, &[Value::Int32(1)]).unwrap());
        assert_eq!(got, vec![vec![Value::Int32(8)]], "{config}");
    });
}

/// Q-102: a parameter inside a subquery is substituted like any other.
#[test]
fn parameters_inside_subqueries_are_substituted() {
    for_each_config(|s, config| {
        let scalar = s
            .prepare("SELECT id FROM nt WHERE id = (SELECT MAX(id) FROM nt WHERE id < $1)")
            .unwrap();
        let got = rows(s.execute_prepared(&scalar, &[Value::Int32(3)]).unwrap());
        assert_eq!(got, vec![vec![Value::Int32(2)]], "{config}: scalar");

        let in_list = s
            .prepare("SELECT id FROM nt WHERE id IN (SELECT id FROM nt WHERE id > $1) ORDER BY id")
            .unwrap();
        let got = rows(s.execute_prepared(&in_list, &[Value::Int32(1)]).unwrap());
        assert_eq!(
            got,
            vec![vec![Value::Int32(2)], vec![Value::Int32(3)]],
            "{config}: IN"
        );

        let exists = s
            .prepare(
                "SELECT id FROM nt o WHERE EXISTS \
                 (SELECT 1 FROM nt i WHERE i.id = o.id AND i.id > $1) ORDER BY id",
            )
            .unwrap();
        let got = rows(s.execute_prepared(&exists, &[Value::Int32(2)]).unwrap());
        assert_eq!(
            got,
            vec![vec![Value::Int32(3)]],
            "{config}: correlated EXISTS"
        );

        // The SQL-6 review's case: a parameter in a CTE inlined into a subquery.
        let cte = s
            .prepare(
                "WITH x AS (SELECT CAST($1 AS INT) AS n) \
                 SELECT n FROM x WHERE n IN (SELECT n FROM x)",
            )
            .unwrap();
        let got = rows(s.execute_prepared(&cte, &[Value::Int32(5)]).unwrap());
        assert_eq!(got, vec![vec![Value::Int32(5)]], "{config}: CTE");
    });
}

/// Q-102, second part: `execute` has no values for `$n`, so it refuses the
/// statement before any work instead of evaluating the parameter as NULL.
#[test]
fn execute_refuses_a_statement_with_a_parameter() {
    for_each_config(|s, config| {
        for sql in [
            "SELECT $1",
            "UPDATE nt SET a = id + $1",
            "SELECT id FROM nt WHERE id = (SELECT MAX(id) FROM nt WHERE id < $1)",
        ] {
            let err = s.execute(sql).expect_err(sql).to_string();
            assert!(
                err.contains("parameter $1 not bound"),
                "{config}: {sql}: {err}"
            );
        }
        // The refused UPDATE changed nothing.
        let got = rows(s.execute("SELECT a FROM nt WHERE id = 1").unwrap());
        assert_eq!(got, vec![vec![Value::Int32(7)]], "{config}");
    });
}

/// Rule 5 for parameters: an INSERT value converts to the column's type, and a
/// value that does not fit is an error, never a wrap or a stored NULL.
#[test]
fn insert_parameters_convert_to_the_column_type() {
    for_each_config(|s, config| {
        let ps = s.prepare("INSERT INTO nt VALUES ($1, $2, $3, $4)").unwrap();
        // int8 into int4 and int4 into int8 and numeric(10,2).
        let params = [
            Value::Int64(9),
            Value::Int64(5),
            Value::Int32(6),
            Value::Int32(3),
        ];
        s.execute_prepared(&ps, &params).unwrap();
        let got = rows(s.execute("SELECT a, b, c FROM nt WHERE id = 9").unwrap());
        let three = Value::Decimal(interchangedb::types::Decimal::from_i64_with_scale(300, 2));
        assert_eq!(
            got,
            vec![vec![Value::Int32(5), Value::Int64(6), three]],
            "{config}"
        );
        // 2^31 does not fit the int4 column.
        let params = [
            Value::Int64(10),
            Value::Int64(1 << 31),
            Value::Int32(0),
            Value::Int32(0),
        ];
        let err = s.execute_prepared(&ps, &params).expect_err("out of range");
        assert!(err.to_string().contains("out of range"), "{config}: {err}");
        let got = rows(s.execute("SELECT id FROM nt WHERE id = 10").unwrap());
        assert!(got.is_empty(), "{config}: the failed insert stored a row");
    });
}

fn affected(r: QueryResult) -> u64 {
    match r {
        QueryResult::Affected(n) => n,
        other => panic!("expected Affected, got {other:?}"),
    }
}

/// A comparison with a parameter is exact: the parameter keeps its own value,
/// it is never rounded or wrapped into the column's type. Review item 1: a
/// numeric 1.004 against DECIMAL(5,2) = 1.00 matched (and DELETE removed the
/// row); an int8 beyond int4 against an INT column raised or wrapped.
#[test]
fn comparison_parameters_are_compared_exactly() {
    for_each_config(|s, config| {
        s.execute("CREATE TABLE am (id INT PRIMARY KEY, amount DECIMAL(5,2))")
            .unwrap();
        s.execute("INSERT INTO am VALUES (1, 1.00), (2, 2.00)")
            .unwrap();
        let milli =
            |m: i64| Value::Decimal(interchangedb::types::Decimal::from_i64_with_scale(m, 3));
        let delete = s.prepare("DELETE FROM am WHERE amount = $1").unwrap();
        assert_eq!(
            affected(s.execute_prepared(&delete, &[milli(1004)]).unwrap()),
            0,
            "{config}"
        );
        let select = s.prepare("SELECT id FROM am WHERE amount = $1").unwrap();
        for (param, want) in [
            (milli(1000), vec![vec![Value::Int32(1)]]),
            (milli(1004), vec![]),
            (Value::Varchar("1.004".into()), vec![]),
            (Value::Varchar("2".into()), vec![vec![Value::Int32(2)]]),
        ] {
            let got = rows(
                s.execute_prepared(&select, std::slice::from_ref(&param))
                    .unwrap(),
            );
            assert_eq!(got, want, "{config}: {param:?}");
        }
        // int8 beyond int4 against an INT column: no match, no error, no wrap
        // (Postgres: `a = $1::int8` promotes to int8). 2^32 + 7 wraps to 7.
        let ps = s.prepare("SELECT id FROM nt WHERE a = $1").unwrap();
        for big in [2_147_483_648_i64, (1 << 32) + 7] {
            let got = rows(s.execute_prepared(&ps, &[Value::Int64(big)]).unwrap());
            assert!(got.is_empty(), "{config}: {big}");
        }
        let got = rows(s.execute_prepared(&ps, &[Value::Int64(7)]).unwrap());
        assert_eq!(got, vec![vec![Value::Int32(1)]], "{config}");
        let after = rows(s.execute("SELECT count(*) FROM am").unwrap());
        assert_eq!(
            after,
            vec![vec![Value::Int64(2)]],
            "{config}: rows were deleted"
        );
    });
}

/// Review items 4 and 5: a typed NULL parameter keeps its type, and a cast is
/// evaluated only if its branch is.
#[test]
fn parameter_casts_keep_their_type_and_stay_lazy() {
    for_each_config(|s, config| {
        let ps = s.prepare("SELECT COUNT(CAST($1 AS INT)) FROM nt").unwrap();
        let got = rows(s.execute_prepared(&ps, &[Value::Null]).unwrap());
        assert_eq!(got, vec![vec![Value::Int64(0)]], "{config}: NULL parameter");
        let ps = s
            .prepare("SELECT CASE WHEN 1 = 0 THEN CAST($1 AS INT) ELSE 7 END FROM nt WHERE id = 1")
            .unwrap();
        let bad = Value::Varchar("not an integer".into());
        let got = rows(s.execute_prepared(&ps, std::slice::from_ref(&bad)).unwrap());
        assert_eq!(
            got,
            vec![vec![Value::Int32(7)]],
            "{config}: branch not taken"
        );
        let taken = s
            .prepare("SELECT CASE WHEN 1 = 1 THEN CAST($1 AS INT) ELSE 7 END FROM nt WHERE id = 1")
            .unwrap();
        let err = s
            .execute_prepared(&taken, &[bad])
            .expect_err("branch taken");
        assert!(
            err.to_string().contains("invalid input syntax"),
            "{config}: {err}"
        );
    });
}

/// Review items 6 and 7: an EXISTS needs no select-list values, and a fault
/// for a row the statement never needed does not fail it.
#[test]
fn faults_for_rows_or_values_not_needed_do_not_fail_the_statement() {
    for_each_config(|s, config| {
        s.execute("CREATE TABLE zq (id INT PRIMARY KEY, q INT)")
            .unwrap();
        s.execute("INSERT INTO zq VALUES (1, 5), (2, 0), (3, 4)")
            .unwrap();
        s.execute("CREATE TABLE zf (id INT PRIMARY KEY, q INT)")
            .unwrap();
        s.execute("INSERT INTO zf VALUES (1, 0), (2, 5)").unwrap();
        let ids = |sql: &str, s: &mut AnySession| -> Vec<Vec<Value>> {
            rows(
                s.execute(sql)
                    .unwrap_or_else(|e| panic!("{config}: {sql}: {e}")),
            )
        };
        let all = vec![
            vec![Value::Int32(1)],
            vec![Value::Int32(2)],
            vec![Value::Int32(3)],
        ];
        assert_eq!(
            ids(
                "SELECT id FROM zq WHERE EXISTS (SELECT 10 / q FROM zq) ORDER BY id",
                s
            ),
            all
        );
        assert!(ids(
            "SELECT id FROM zq WHERE NOT EXISTS (SELECT 10 / q FROM zq)",
            s
        )
        .is_empty());
        // LIMIT 0 pulls no row; LIMIT 1 over (5, 0, 4) never reaches the zero.
        assert!(
            ids("SELECT 10 / q FROM zf LIMIT 0", s).is_empty(),
            "{config}"
        );
        assert_eq!(
            ids("SELECT 10 / q FROM zq ORDER BY id LIMIT 1", s),
            vec![vec![Value::Int32(2)]],
            "{config}"
        );
        assert_eq!(
            ids("SELECT 10 / q FROM zf ORDER BY id DESC LIMIT 1", s),
            vec![vec![Value::Int32(2)]],
            "{config}"
        );
        // IN (SELECT ...) does need the values: Postgres raises here too.
        let err = s
            .execute("SELECT id FROM zq WHERE id IN (SELECT 10 / q FROM zq)")
            .expect_err("IN subquery needs the values");
        assert!(
            err.to_string().contains("division by zero"),
            "{config}: {err}"
        );
    });
}

/// Review item 9: every statement kind refuses a parameter `execute` cannot
/// bind, EXPLAIN included.
#[test]
fn explain_refuses_an_unbound_parameter() {
    for_each_config(|s, config| {
        for sql in [
            "EXPLAIN SELECT id FROM nt WHERE EXISTS (SELECT 1 FROM nt WHERE id = $1)",
            "EXPLAIN SELECT id FROM nt WHERE id = $1",
            "EXPLAIN UPDATE nt SET a = $1",
        ] {
            let err = s.execute(sql).expect_err(sql).to_string();
            assert!(
                err.contains("parameter $1 not bound"),
                "{config}: {sql}: {err}"
            );
        }
    });
}

// ---- Round 2 review findings. Each test failed on 86f7479 and names the
// ---- finding it pins. Expected values were read from Postgres 18 (psql,
// ---- TEMP tables), unless the comment says the engine deliberately differs.

/// Finding 1: a prepared INSERT whose value does not fit the column is refused
/// before anything is written, so a later COMMIT keeps nothing. It used to
/// write (1, NULL) and then return the range error.
#[test]
fn round2_failed_prepared_insert_writes_nothing() {
    for_each_config(|s, config| {
        s.execute("CREATE TABLE fi (id INT PRIMARY KEY, n INT)")
            .unwrap();
        s.execute("BEGIN").unwrap();
        let ps = s.prepare("INSERT INTO fi VALUES ($1, $2)").unwrap();
        let err = s
            .execute_prepared(&ps, &[Value::Int32(1), Value::Int64(2_147_483_648)])
            .expect_err("out of range");
        assert!(err.to_string().contains("out of range"), "{config}: {err}");
        s.execute("COMMIT").unwrap();
        let got = rows(s.execute("SELECT count(*) FROM fi").unwrap());
        assert_eq!(got, vec![vec![Value::Int64(0)]], "{config}");
    });
}

/// Finding 2: a user-written cast of an outer column survives substitution
/// (Postgres: 1.40 casts to 1, so the row matches itself).
#[test]
fn round2_outer_reference_keeps_a_user_cast() {
    for_each_config(|s, config| {
        s.execute("CREATE TABLE oc (id INT PRIMARY KEY, amount DECIMAL(5,2))")
            .unwrap();
        s.execute("INSERT INTO oc VALUES (1, 1.40)").unwrap();
        let got = rows(
            s.execute(
                "SELECT o.id FROM oc o WHERE EXISTS \
                 (SELECT 1 FROM oc i WHERE i.id = CAST(o.amount AS INT))",
            )
            .unwrap(),
        );
        assert_eq!(got, vec![vec![Value::Int32(1)]], "{config}");
    });
}

/// Finding 3: a quoted numeric with more digits than the column holds is
/// never rounded into a match. Postgres 18 compares exactly
/// (`0.333333333333333333 = '0.33333333333333333333'::numeric` is f) and
/// deletes nothing. DB-46: the engine's numeric holds 38 digits, so it now
/// compares exactly too; past 38 digits it still refuses ("exactly").
#[test]
fn round2_too_precise_quoted_numeric_is_not_rounded() {
    for_each_config(|s, config| {
        s.execute("CREATE TABLE ratios (id INT PRIMARY KEY, amount DECIMAL(18,18))")
            .unwrap();
        s.execute("INSERT INTO ratios VALUES (1, 0.333333333333333333)")
            .unwrap();
        let deleted = s
            .execute("DELETE FROM ratios WHERE amount = '0.33333333333333333333'")
            .unwrap();
        assert!(
            matches!(deleted, QueryResult::Affected(0)),
            "{config}: {deleted:?}"
        );
        let err = s
            .execute(
                "DELETE FROM ratios WHERE amount = '0.333333333333333333333333333333333333333'",
            )
            .expect_err("too many digits");
        assert!(err.to_string().contains("exactly"), "{config}: {err}");
        let got = rows(s.execute("SELECT count(*) FROM ratios").unwrap());
        assert_eq!(got, vec![vec![Value::Int64(1)]], "{config}");
    });
}

/// Finding 4: a numeric parameter in a multiplication keeps its own scale
/// (Postgres: `PREPARE x(numeric) AS SELECT price * $1`, 1.255 gives 2.51000).
#[test]
fn round2_prepared_multiplication_keeps_the_parameter_scale() {
    for_each_config(|s, config| {
        s.execute("CREATE TABLE pr (id INT PRIMARY KEY, price DECIMAL(5,2))")
            .unwrap();
        s.execute("INSERT INTO pr VALUES (1, 2.00)").unwrap();
        let ps = s.prepare("SELECT price * $1 FROM pr").unwrap();
        let param = Value::Decimal(interchangedb::types::Decimal::from_i64_with_scale(1255, 3));
        let got = rows(s.execute_prepared(&ps, &[param]).unwrap());
        let want = Value::Decimal(interchangedb::types::Decimal::from_i64_with_scale(
            251_000, 5,
        ));
        assert_eq!(got, vec![vec![want]], "{config}");
    });
}

/// Finding 5: a parameter in an EXISTS select list is still a parameter of
/// the statement, so `execute` (which has no values) refuses it.
#[test]
fn round2_execute_refuses_a_parameter_in_an_exists_select_list() {
    for_each_config(|s, config| {
        let sql = "SELECT id FROM nt WHERE EXISTS (SELECT CAST($1 AS INT) FROM nt)";
        let err = s.execute(sql).expect_err(sql).to_string();
        assert!(err.contains("parameter $1 not bound"), "{config}: {err}");
    });
}

/// Finding 6: an EXISTS without LIMIT ignores its ORDER BY, so the ordering
/// key `10 / q` over a zero is never computed (Postgres returns the row).
#[test]
fn round2_exists_ignores_its_order_by() {
    for_each_config(|s, config| {
        s.execute("CREATE TABLE zo (id INT PRIMARY KEY, q INT)")
            .unwrap();
        s.execute("INSERT INTO zo VALUES (1, 0)").unwrap();
        let sql = "SELECT id FROM zo WHERE EXISTS (SELECT 10 / q AS x FROM zo ORDER BY x)";
        let got = rows(s.execute(sql).unwrap_or_else(|e| panic!("{config}: {e}")));
        assert_eq!(got, vec![vec![Value::Int32(1)]], "{config}");
    });
}

/// Finding 7: a top-level LIMIT 0 needs no row, so no subquery runs
/// (Postgres returns no row and no error).
#[test]
fn round2_limit_zero_runs_no_subquery() {
    for_each_config(|s, config| {
        s.execute("CREATE TABLE zl (id INT PRIMARY KEY, q INT)")
            .unwrap();
        s.execute("INSERT INTO zl VALUES (1, 0)").unwrap();
        let sql = "SELECT id FROM zl WHERE EXISTS (SELECT 1 FROM zl WHERE 1 / q = 1) LIMIT 0";
        let result = s.execute(sql).unwrap_or_else(|e| panic!("{config}: {e}"));
        let QueryResult::Rows { schema, rows } = result else {
            panic!("{config}: expected rows");
        };
        assert!(rows.is_empty(), "{config}");
        assert_eq!(schema.columns.len(), 1, "{config}");
        assert_eq!(schema.columns[0].ty, ColumnType::Int32, "{config}");
    });
}

/// Finding 8: an IN item that is a parenthesized subquery is unwrapped
/// (Postgres: 2).
#[test]
fn round2_in_list_unwraps_a_parenthesized_subquery() {
    for_each_config(|s, config| {
        let sql = "SELECT id FROM nt WHERE id IN (0, ((SELECT MAX(id) - 1 FROM nt)))";
        let got = rows(s.execute(sql).unwrap_or_else(|e| panic!("{config}: {e}")));
        assert_eq!(got, vec![vec![Value::Int32(2)]], "{config}");
    });
}

/// Finding 9: a quoted probe takes the IN list's common type, here bigint
/// (Postgres: true).
#[test]
fn round2_quoted_in_probe_takes_the_list_type() {
    for_each_config(|s, config| {
        let sql = "SELECT '2147483648' IN (1, 2147483648)";
        let got = rows(s.execute(sql).unwrap_or_else(|e| panic!("{config}: {e}")));
        assert_eq!(got, vec![vec![Value::Boolean(true)]], "{config}");
    });
}

/// Finding 10: a quoted literal beside an OUTER column takes that column's
/// type (Postgres: 1).
#[test]
fn round2_quoted_literal_takes_an_outer_column_type() {
    for_each_config(|s, config| {
        s.execute("CREATE TABLE fl (id INT PRIMARY KEY, flag BOOLEAN)")
            .unwrap();
        s.execute("INSERT INTO fl VALUES (1, TRUE)").unwrap();
        let sql = "SELECT o.id FROM fl o WHERE EXISTS \
                   (SELECT 1 FROM fl i WHERE i.id = o.id AND o.flag = 'true')";
        let got = rows(s.execute(sql).unwrap_or_else(|e| panic!("{config}: {e}")));
        assert_eq!(got, vec![vec![Value::Int32(1)]], "{config}");
    });
}

// ---- Round 3 review findings (pre-review of bf31e31). Each test failed there
// ---- and names the finding it pins; expectations read from Postgres 18 psql.

fn decimal(mantissa: i64, scale: u8) -> Value {
    Value::Decimal(interchangedb::types::Decimal::from_i64_with_scale(
        mantissa, scale,
    ))
}

/// Finding 1: text with more fraction digits than the engine holds is the
/// documented refusal ("exactly"), never a panic, from a literal and from a
/// parameter. DB-46: the engine holds 38 fraction digits, so 20 compare
/// exactly as Postgres 18 (`SELECT 1.0 = '0.00000000000000000001'` is f) and
/// the refusal is checked with 39.
#[test]
fn round3_too_many_fraction_digits_is_an_error_not_a_panic() {
    for_each_config(|s, config| {
        let got = rows(s.execute("SELECT 1.0 = '0.00000000000000000001'").unwrap());
        assert_eq!(got, vec![vec![Value::Boolean(false)]], "{config}");
        let tiny = "0.000000000000000000000000000000000000001";
        let err = s
            .execute(&format!("SELECT 1.0 = '{tiny}'"))
            .expect_err("more than 18 fraction digits");
        assert!(err.to_string().contains("exactly"), "{config}: {err}");
        let ps = s.prepare("SELECT id FROM nt WHERE c = $1").unwrap();
        let err = s
            .execute_prepared(&ps, &[Value::Varchar(tiny.into())])
            .expect_err("more than 18 fraction digits");
        assert!(err.to_string().contains("exactly"), "{config}: {err}");
    });
}

/// Finding 2: a quoted number in a CASE beside a DECIMAL(5,2) keeps its own
/// digits (Postgres: numeric 1.255), so `= 1.26` matches nothing and the
/// DELETE removes no row.
#[test]
fn round3_quoted_case_branch_is_not_rounded() {
    for_each_config(|s, config| {
        s.execute("CREATE TABLE cr (id INT PRIMARY KEY, c DECIMAL(5,2))")
            .unwrap();
        s.execute("INSERT INTO cr VALUES (1, 2.00)").unwrap();
        let deleted = s
            .execute("DELETE FROM cr WHERE (CASE WHEN id = 1 THEN '1.255' ELSE c END) = 1.26")
            .unwrap();
        assert!(
            matches!(deleted, QueryResult::Affected(0)),
            "{config}: {deleted:?}"
        );
        let got = rows(s.execute("SELECT COALESCE('1.255', c) FROM cr").unwrap());
        assert_eq!(got, vec![vec![decimal(1255, 3)]], "{config}");
    });
}

/// Finding 3: every assignment into VARCHAR(n) / CHAR(n) is the assignment
/// conversion: a value that does not fit is an error (Postgres: value too long
/// for type character varying(2)), unless the excess is spaces, which are cut.
#[test]
fn round3_assignment_into_short_text_is_an_error() {
    for_each_config(|s, config| {
        s.execute("CREATE TABLE sv (id INT PRIMARY KEY, code VARCHAR(2), fixed CHAR(2))")
            .unwrap();
        let too_long = |r: interchangedb::Result<QueryResult>| {
            let err = r.expect_err("too long");
            assert!(err.to_string().contains("too long"), "{config}: {err}");
        };
        let ps = s.prepare("INSERT INTO sv VALUES ($1, $2, 'a')").unwrap();
        too_long(s.execute_prepared(&ps, &[Value::Int32(1), Value::Int32(123)]));
        too_long(s.execute_prepared(&ps, &[Value::Int32(1), Value::Varchar("abc".into())]));
        too_long(s.execute("INSERT INTO sv VALUES (1, 123, 'a')"));
        too_long(s.execute("INSERT INTO sv VALUES (1, 'a', 'abc')"));
        s.execute_prepared(&ps, &[Value::Int32(1), Value::Varchar("ab  ".into())])
            .unwrap();
        s.execute("INSERT INTO sv VALUES (2, 'xy', 'ab  ')")
            .unwrap();
        too_long(s.execute("UPDATE sv SET code = 123"));
        let got = rows(
            s.execute(
                "SELECT id FROM sv WHERE code IN ('ab', 'xy') AND fixed IN ('a', 'ab') ORDER BY id",
            )
            .unwrap(),
        );
        assert_eq!(
            got,
            vec![vec![Value::Int32(1)], vec![Value::Int32(2)]],
            "{config}"
        );
    });
}

/// Finding 4: a prepared multi-row INSERT converts every parameter of every
/// row before its first write; a boolean into an INT column is refused
/// (Postgres: column "n" is of type integer but expression is of type
/// boolean), and no row is written.
#[test]
fn round3_failed_parameter_in_a_later_row_writes_nothing() {
    for_each_config(|s, config| {
        s.execute("CREATE TABLE mr (id BIGINT PRIMARY KEY, n INT)")
            .unwrap();
        let ps = s
            .prepare("INSERT INTO mr VALUES ($1, $2), ($3, $4)")
            .unwrap();
        let params = [
            Value::Int64(1),
            Value::Int32(10),
            Value::Int32(2),
            Value::Boolean(true),
        ];
        // Inside a transaction, so a row written before the failure would
        // survive the COMMIT.
        s.execute("BEGIN").unwrap();
        s.execute_prepared(&ps, &params)
            .expect_err("boolean into INT");
        s.execute("COMMIT").unwrap();
        let got = rows(s.execute("SELECT count(*) FROM mr").unwrap());
        assert_eq!(got, vec![vec![Value::Int64(0)]], "{config}");
    });
}

/// Findings 5 and 6: a prepared statement types like the same statement with
/// its values inlined, at every level of the tree (Postgres: `($1 + 1) + 2`
/// with an int8 10 is bigint 13; `COALESCE('2.0', c) + c` is 9.50).
#[test]
fn round3_prepared_types_like_inlined() {
    for_each_config(|s, config| {
        let ps = s.prepare("SELECT ($1 + 1) + 2").unwrap();
        let got = rows(s.execute_prepared(&ps, &[Value::Int64(10)]).unwrap());
        assert_eq!(got, vec![vec![Value::Int64(13)]], "{config}");
        let ps = s
            .prepare("SELECT COALESCE($1, c) + c FROM nt WHERE id = 1")
            .unwrap();
        let got = rows(
            s.execute_prepared(&ps, &[Value::Varchar("2.0".into())])
                .unwrap(),
        );
        assert_eq!(got, vec![vec![decimal(950, 2)]], "{config}");
    });
}

/// Finding 7: under a top-level LIMIT 0 no subquery runs, also one inside a
/// derived table or a WITH query (Postgres returns no row; the division by
/// zero is never evaluated).
#[test]
fn round3_limit_zero_runs_no_subquery_in_a_derived_table() {
    for_each_config(|s, config| {
        let faulting = "SELECT id FROM nt WHERE EXISTS (SELECT 1 FROM nt WHERE 1 / (a - a) = 1)";
        for sql in [
            format!("SELECT id FROM ({faulting}) AS d LIMIT 0"),
            format!("WITH d AS ({faulting}) SELECT id FROM d LIMIT 0"),
        ] {
            let got = rows(s.execute(&sql).unwrap());
            assert!(got.is_empty(), "{config}: {sql}");
        }
    });
}

/// Findings 8 and 9: an EXISTS whose select list holds a parameter anywhere,
/// or that is DISTINCT, is left exactly as written: `Session::execute` refuses
/// the unbound `$1` inside TRIM, and a DISTINCT CAST($1 AS INT) prepares and
/// runs.
#[test]
fn round3_exists_with_a_parameter_or_distinct_is_not_pruned() {
    for_each_config(|s, config| {
        let err = s
            .execute("SELECT id FROM nt WHERE EXISTS (SELECT TRIM(BOTH $1 FROM 'xx') FROM nt)")
            .expect_err("unbound parameter");
        assert!(err.to_string().contains("parameter"), "{config}: {err}");
        let ps = s
            .prepare("SELECT id FROM nt WHERE EXISTS (SELECT DISTINCT CAST($1 AS INT) FROM nt) ORDER BY id")
            .unwrap();
        let got = rows(s.execute_prepared(&ps, &[Value::Int32(1)]).unwrap());
        assert_eq!(got.len(), 3, "{config}");
    });
}
