//! DB-01a/b/c, DB-02: the float8 type, the parts `tests/slt/float.slt` cannot
//! say.
//!
//! - Path 2 (equivalence): the whole `float.slt` under every planner and both
//!   execution models (the slt runner alone covers one configuration; the
//!   preset corpus test covers every engine).
//! - The result TYPE of mixed arithmetic and the float functions, read with
//!   `pg_typeof` on Postgres 18 (an slt cell shows only text).
//! - Path 4 (property): the key encoding orders every f64 bit pattern, NaNs
//!   of every payload included, as the SQL order does, and round-trips.
//! - Path 1: a float column type and its values survive a catalog reopen.

use std::sync::Arc;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::catalog::{Catalog, ColumnDef, Schema, TableId};
use interchangedb::doombench::{exec_model_by_name, planner_by_name};
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::layout::RowLayout;
use interchangedb::preset::{open_scratch, Preset};
use interchangedb::session::QueryResult;
use interchangedb::storage::{FileDiskManager, StorageEngine};
use interchangedb::table::Table;
use interchangedb::types::keyenc::{decode_key_components, encode_key_components};
use interchangedb::types::{ColumnType, Float8, Value};
use interchangedb::wal::SyncMode;
use proptest::prelude::*;

#[test]
fn float_slt_runs_under_every_configuration() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/slt/float.slt");
    for planner in ["rule-based", "selinger", "memo"] {
        for model in interchangedb::doombench::EXEC_MODEL_NAMES {
            crate::slt::run_slt_file(&path, move || crate::slt::slt_db_with(planner, model))
                .unwrap_or_else(|e| panic!("float.slt under {planner}/{model}: {e}"));
        }
    }
}

/// Every expectation equals Postgres 18's `pg_typeof` of the same expression
/// (double precision = Float8, numeric = Decimal, integer = Int32): float8 is
/// the top of the promotion order, a literal with a point or an exponent is a
/// numeric, and `floor` / `round` of an integer resolve to the float8 version.
#[test]
fn result_types_follow_postgres() {
    let float = ColumnType::Float8;
    let numeric = |scale| ColumnType::Decimal {
        precision: 18,
        scale,
    };
    let cases: [(&str, ColumnType); 16] = [
        ("SELECT x + i FROM t", float),
        ("SELECT b * x FROM t", float),
        ("SELECT c - x FROM t", float),
        ("SELECT x / 2 FROM t", float),
        ("SELECT x + 0.5 FROM t", float),
        ("SELECT -x FROM t", float),
        ("SELECT 1e9 FROM t", numeric(0)),
        ("SELECT 1.5e-3 FROM t", numeric(4)),
        ("SELECT pi() / 3 FROM t", float),
        ("SELECT cos(i) FROM t", float),
        ("SELECT floor(i) FROM t", float),
        ("SELECT round(b) FROM t", float),
        ("SELECT floor(c) FROM t", numeric(0)),
        ("SELECT round(c) FROM t", numeric(0)),
        ("SELECT COALESCE(x, 2) FROM t", float),
        ("SELECT CASE WHEN i = 1 THEN x ELSE c END FROM t", float),
    ];
    for preset in Preset::all() {
        let db = open_scratch(preset, SyncMode::NoSync).unwrap();
        let mut s = db.session();
        s.execute(
            "CREATE TABLE t (id INT PRIMARY KEY, x DOUBLE PRECISION, i INT, b BIGINT, c DECIMAL(10,2))",
        )
        .unwrap();
        s.execute("INSERT INTO t VALUES (1, 1.5, 1, 2, 0.25)")
            .unwrap();
        for (sql, expected) in &cases {
            let ty = match s.execute(sql).unwrap() {
                QueryResult::Rows { schema, .. } => match schema.columns[0].ty {
                    ColumnType::Decimal { scale, .. } => numeric(scale),
                    other => other,
                },
                other => panic!("{sql}: expected rows, got {other:?}"),
            };
            assert_eq!(ty, *expected, "{} / {sql}", preset.name);
        }
    }
}

/// The same statements give the same answers under every planner x model,
/// including a float compared with an integer column in a join (the binder
/// casts the integer side to float8, so a hash join never meets mixed keys).
#[test]
fn mixed_float_int_join_matches_on_every_configuration() {
    for planner in ["rule-based", "selinger", "memo"] {
        for model in interchangedb::doombench::EXEC_MODEL_NAMES {
            let db = open_scratch(Preset::by_name("default").unwrap(), SyncMode::NoSync).unwrap();
            let mut s = db.session();
            s.set_planner(planner_by_name(planner).unwrap());
            s.set_execution_model(exec_model_by_name(model).unwrap());
            s.execute("CREATE TABLE a (id INT PRIMARY KEY, x DOUBLE PRECISION)")
                .unwrap();
            s.execute("CREATE TABLE b (id INT PRIMARY KEY, n INT)")
                .unwrap();
            s.execute("INSERT INTO a VALUES (1, 2), (2, 2.5), (3, '-0'), (4, NULL)")
                .unwrap();
            s.execute("INSERT INTO b VALUES (10, 2), (11, 0), (12, 3)")
                .unwrap();
            let rows = match s
                .execute("SELECT a.id, b.id FROM a JOIN b ON a.x = b.n ORDER BY a.id")
                .unwrap()
            {
                QueryResult::Rows { rows, .. } => rows,
                other => panic!("{other:?}"),
            };
            assert_eq!(
                rows,
                vec![
                    vec![Value::Int32(1), Value::Int32(10)],
                    vec![Value::Int32(3), Value::Int32(11)],
                ],
                "{planner}/{model}"
            );
        }
    }
}

/// The SQL order on floats: NaN above everything (and equal to every NaN),
/// -0 equal to 0, else numeric order.
fn sql_order(a: f64, b: f64) -> std::cmp::Ordering {
    match (a.is_nan(), b.is_nan()) {
        (true, true) => std::cmp::Ordering::Equal,
        (true, false) => std::cmp::Ordering::Greater,
        (false, true) => std::cmp::Ordering::Less,
        (false, false) => a.partial_cmp(&b).unwrap(),
    }
}

fn float_key(x: f64) -> Vec<u8> {
    encode_key_components(&[&Value::Float8(Float8(x))], &[ColumnType::Float8]).unwrap()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4096))]

    /// encode(a) < encode(b) iff a < b, and equal iff SQL-equal, over raw
    /// bit patterns (every NaN payload and sign, both zeros, denormals).
    #[test]
    fn float_key_order_is_sql_order(a_bits in any::<u64>(), b_bits in any::<u64>()) {
        let (a, b) = (f64::from_bits(a_bits), f64::from_bits(b_bits));
        prop_assert_eq!(float_key(a).cmp(&float_key(b)), sql_order(a, b), "{:e} vs {:e}", a, b);
        prop_assert_eq!(
            Value::Float8(Float8(a)).compare_sql(&Value::Float8(Float8(b))),
            Some(sql_order(a, b))
        );
    }

    /// Decoding a key gives a value SQL-equal to the one encoded, and the
    /// same bits for every value that is not -0 or a NaN.
    #[test]
    fn float_key_round_trips(bits in any::<u64>()) {
        let x = f64::from_bits(bits);
        let back = decode_key_components(&float_key(x), &[ColumnType::Float8]).unwrap();
        let Value::Float8(Float8(y)) = back[0] else { panic!("{:?}", back) };
        prop_assert_eq!(sql_order(x, y), std::cmp::Ordering::Equal);
        if !x.is_nan() && x != 0.0 {
            prop_assert_eq!(x.to_bits(), y.to_bits());
        }
    }
}

/// The edge patterns proptest may not draw, checked every run.
#[test]
fn float_key_order_edges() {
    let ascending = [
        f64::NEG_INFINITY,
        f64::MIN,
        -1.0,
        -f64::MIN_POSITIVE,
        -5e-324,
        0.0,
        5e-324,
        f64::MIN_POSITIVE,
        1.0,
        f64::MAX,
        f64::INFINITY,
        f64::NAN,
    ];
    for pair in ascending.windows(2) {
        assert!(
            float_key(pair[0]) < float_key(pair[1]),
            "{:e} !< {:e}",
            pair[0],
            pair[1]
        );
    }
    assert_eq!(float_key(-0.0), float_key(0.0));
    assert_eq!(float_key(f64::from_bits(u64::MAX)), float_key(f64::NAN));
}

/// A float8 column type and a float primary key survive closing and reopening
/// the catalog (the type is stored in `__sys_columns`), with -0 and a NaN
/// payload written in the row read back bit for bit.
#[test]
fn float_column_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("float.db");
    let schema = Schema {
        name: "f".into(),
        table_id: TableId(0),
        columns: vec![
            ColumnDef {
                name: "k".into(),
                ty: ColumnType::Float8,
                nullable: false,
                default: None,
            },
            ColumnDef {
                name: "x".into(),
                ty: ColumnType::Float8,
                nullable: true,
                default: None,
            },
        ],
        primary_key: vec![0],
    };
    let nan = f64::from_bits(0xfff0_0000_0000_0001);
    {
        let dm = FileDiskManager::create(&path).unwrap();
        let engine = Arc::new(BTreeEngine::new(BufferPoolManager::new(64, dm)).unwrap());
        let catalog = Catalog::open(engine.clone()).unwrap();
        catalog.create_table("f".into(), schema).unwrap();
        let table = Table::new(engine.clone(), catalog.get_table("f").unwrap(), RowLayout);
        table
            .insert(&[Value::Float8(Float8(2.5)), Value::Float8(Float8(-0.0))])
            .unwrap();
        table
            .insert(&[Value::Float8(Float8(-1.0)), Value::Float8(Float8(nan))])
            .unwrap();
        engine.flush().unwrap();
    }
    let dm = FileDiskManager::open(&path).unwrap();
    let engine = Arc::new(BTreeEngine::new(BufferPoolManager::new(64, dm)).unwrap());
    let catalog = Catalog::open(engine.clone()).unwrap();
    let schema = catalog.get_table("f").unwrap();
    assert_eq!(schema.columns[0].ty, ColumnType::Float8);
    assert_eq!(schema.columns[1].ty, ColumnType::Float8);
    let table = Table::new(engine, schema, RowLayout);
    let bits = |row: Vec<Value>| match row[1] {
        Value::Float8(Float8(x)) => x.to_bits(),
        ref other => panic!("{other:?}"),
    };
    let row = table
        .get_by_pk(&[Value::Float8(Float8(2.5))])
        .unwrap()
        .unwrap();
    assert_eq!(bits(row), (-0.0f64).to_bits());
    let row = table
        .get_by_pk(&[Value::Float8(Float8(-1.0))])
        .unwrap()
        .unwrap();
    assert_eq!(bits(row), nan.to_bits());
}
