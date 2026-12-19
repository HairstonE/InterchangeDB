//! sqllogictest harness: SQL correctness as declarative `.slt` data files
//! under `tests/slt/`, run against a full `Session` on the default tier
//! (memory engine + WAL `NoSync`). Adopted from production practice
//! (RisingWave / Databend / DataFusion all test SQL through
//! `sqllogictest-rs`) —
//! editing a SQL test no longer recompiles anything, and the same corpus
//! can later run against every engine config.
//!
//! One `#[test]` per `.slt` file keeps failures addressable by name.

use std::sync::Arc;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::catalog::Catalog;
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::session::{QueryResult, Session};
use interchangedb::storage::MemoryDiskManager;
use interchangedb::types::{ColumnType, Value};
use interchangedb::wal::SyncMode;
use interchangedb::Database;
use sqllogictest::{DBOutput, DefaultColumnType};

/// What the harness needs from a session, so one runner serves both the
/// plain `Session<BTreeEngine>` and a preset's `AnySession`.
pub(crate) trait Exec {
    fn exec(&mut self, sql: &str) -> interchangedb::Result<QueryResult>;
}

impl Exec for Session<BTreeEngine> {
    fn exec(&mut self, sql: &str) -> interchangedb::Result<QueryResult> {
        self.execute(sql)
    }
}

impl Exec for interchangedb::preset::AnySession {
    fn exec(&mut self, sql: &str) -> interchangedb::Result<QueryResult> {
        self.execute(sql)
    }
}

pub(crate) struct SltDb<S: Exec> {
    pub(crate) session: S,
    _dir: Option<tempfile::TempDir>,
}

fn slt_db() -> SltDb<Session<BTreeEngine>> {
    let dir = tempfile::tempdir().unwrap();
    let dm = MemoryDiskManager::new();
    let bpm = BufferPoolManager::new(512, dm);
    let engine = BTreeEngine::new(bpm).unwrap();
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
    SltDb {
        session: Session::new(database, catalog),
        _dir: Some(dir),
    }
}

/// The default-tier database with a named planner and execution model.
pub(crate) fn slt_db_with(planner: &str, model: &str) -> SltDb<Session<BTreeEngine>> {
    let mut db = slt_db();
    db.session
        .set_planner(interchangedb::doombench::planner_by_name(planner).unwrap());
    db.session
        .set_execution_model(interchangedb::doombench::exec_model_by_name(model).unwrap());
    db
}

/// slt cell rendering. The conventions are sqllogictest's: `NULL` for SQL
/// NULL, `(empty)` for the empty string (so a blank cell is never
/// ambiguous), everything else in its canonical text form.
fn value_text(v: &Value) -> String {
    match v {
        Value::Null => "NULL".to_string(),
        Value::Int32(i) => i.to_string(),
        Value::Int64(i) => i.to_string(),
        Value::Boolean(b) => b.to_string(),
        Value::Varchar(s) | Value::Char(s) => {
            if s.is_empty() {
                "(empty)".to_string()
            } else {
                s.clone()
            }
        }
        Value::Bytes(b) => format!("{b:02x?}"),
        Value::Timestamp(us) => us.to_string(),
        // Zero-padded `YYYY-MM-DD` from the day-count (see `types::civil`).
        Value::Date(days) => {
            let (y, m, d) = interchangedb::types::civil::ymd_from_days(*days);
            format!("{y:04}-{m:02}-{d:02}")
        }
        // mantissa * 10^(-scale), rendered with an explicit decimal point.
        Value::Float8(f) => interchangedb::types::float8_text(f.0),
        Value::Decimal(d) => {
            let digits = d.mantissa().abs().to_string();
            let scale = d.scale() as usize;
            let sign = if d.mantissa() < 0 { "-" } else { "" };
            if scale == 0 {
                format!("{sign}{digits}")
            } else if digits.len() <= scale {
                format!("{sign}0.{digits:0>scale$}")
            } else {
                let (int, frac) = digits.split_at(digits.len() - scale);
                format!("{sign}{int}.{frac}")
            }
        }
    }
}

fn column_code(ty: &ColumnType) -> DefaultColumnType {
    match ty {
        ColumnType::Int32 | ColumnType::Int64 => DefaultColumnType::Integer,
        // Date renders as `YYYY-MM-DD` text, so it takes the text column code.
        ColumnType::Varchar(_) | ColumnType::Char(_) | ColumnType::Date => DefaultColumnType::Text,
        _ => DefaultColumnType::Any,
    }
}

impl<S: Exec + Send + 'static> sqllogictest::DB for SltDb<S> {
    type Error = interchangedb::Error;
    type ColumnType = DefaultColumnType;

    fn run(&mut self, sql: &str) -> Result<DBOutput<DefaultColumnType>, Self::Error> {
        match self.session.exec(sql)? {
            QueryResult::Rows { schema, rows } => Ok(DBOutput::Rows {
                types: schema.columns.iter().map(|c| column_code(&c.ty)).collect(),
                rows: rows
                    .iter()
                    .map(|r| r.iter().map(value_text).collect())
                    .collect(),
            }),
            QueryResult::Affected(n) => Ok(DBOutput::StatementComplete(n)),
            QueryResult::Ack => Ok(DBOutput::StatementComplete(0)),
            QueryResult::Explain(text) => Ok(DBOutput::Rows {
                types: vec![DefaultColumnType::Text],
                rows: text.lines().map(|l| vec![l.trim().to_string()]).collect(),
            }),
        }
    }
}

/// Wrap a session as a harness database.
pub(crate) fn slt_over<S: Exec>(session: S) -> SltDb<S> {
    SltDb {
        session,
        _dir: None,
    }
}

/// The one runner: executes the `.slt` file at `path` against databases built
/// by `make`. Shared by the corpus tests below and the per-preset run in
/// `preset_test.rs`.
pub(crate) fn run_slt_file<D>(
    path: &std::path::Path,
    make: impl Fn() -> D + 'static,
) -> Result<(), sqllogictest::TestError>
where
    D: sqllogictest::DB<Error = interchangedb::Error, ColumnType = DefaultColumnType>
        + Send
        + 'static,
{
    let mut runner = sqllogictest::Runner::new(move || {
        let db = make();
        async move { Ok::<_, interchangedb::Error>(db) }
    });
    futures::executor::block_on(runner.run_file_async(path))
}

/// Run the corpus file `name` under every execution model of the matrix
/// (path 3, DB-79): each model must match the same golden file.
fn run_slt(name: &str) {
    let path = format!("{}/tests/slt/{}", env!("CARGO_MANIFEST_DIR"), name);
    for model in interchangedb::doombench::EXEC_MODEL_NAMES {
        run_slt_file(std::path::Path::new(&path), move || {
            let mut db = slt_db();
            db.session
                .set_execution_model(interchangedb::doombench::exec_model_by_name(model).unwrap());
            db
        })
        .unwrap_or_else(|error| panic!("{name} under {model}: {error}"));
    }
}

#[test]
fn slt_float() {
    run_slt("float.slt");
}

#[test]
fn slt_numeric_bare() {
    run_slt("numeric_bare.slt");
}

#[test]
fn slt_number_types() {
    run_slt("number_types.slt");
}

#[test]
fn slt_order_by() {
    run_slt("order_by.slt");
}

#[test]
fn slt_aggregate() {
    run_slt("aggregate.slt");
}

#[test]
fn slt_e2e() {
    run_slt("e2e.slt");
}

#[test]
fn slt_create_index() {
    run_slt("create_index.slt");
}

#[test]
fn slt_join() {
    run_slt("join.slt");
}

#[test]
fn slt_outer_join() {
    run_slt("outer_join.slt");
}

#[test]
fn slt_unique() {
    run_slt("unique.slt");
}

#[test]
fn slt_insert() {
    run_slt("insert.slt");
}

#[test]
fn slt_group_by() {
    run_slt("group_by.slt");
}

#[test]
fn slt_aggregate_expr() {
    run_slt("aggregate_expr.slt");
}

#[test]
fn slt_computed_select() {
    run_slt("computed_select.slt");
}

#[test]
fn slt_date() {
    run_slt("date.slt");
}

#[test]
fn slt_scalar() {
    run_slt("scalar.slt");
}

#[test]
fn slt_derived() {
    run_slt("derived.slt");
}

#[test]
fn slt_views() {
    run_slt("views.slt");
}

#[test]
fn slt_table_functions() {
    run_slt("table_functions.slt");
}

#[test]
fn slt_insert_select() {
    run_slt("insert_select.slt");
}

#[test]
fn slt_subquery() {
    run_slt("subquery.slt");
}

#[test]
fn slt_correlated() {
    run_slt("correlated.slt");
}

#[test]
fn slt_correlated_plan_once() {
    run_slt("correlated_plan_once.slt");
}

#[test]
fn slt_subquery_expr() {
    run_slt("subquery_expr.slt");
}

#[test]
fn slt_tpch_subquery() {
    run_slt("tpch_subquery.slt");
}

#[test]
fn slt_tpch_q2() {
    run_slt("tpch_q2.slt");
}

#[test]
fn slt_tpch_q4() {
    run_slt("tpch_q4.slt");
}

#[test]
fn slt_tpch_q17() {
    run_slt("tpch_q17.slt");
}

#[test]
fn slt_tpch_q20() {
    run_slt("tpch_q20.slt");
}

#[test]
fn slt_tpch_q21() {
    run_slt("tpch_q21.slt");
}

#[test]
fn slt_tpch_q22() {
    run_slt("tpch_q22.slt");
}

#[test]
fn slt_tpch_q11() {
    run_slt("tpch_q11.slt");
}

#[test]
fn slt_cast() {
    run_slt("cast.slt");
}

#[test]
fn slt_functions() {
    run_slt("functions.slt");
}

#[test]
fn slt_tpch_q15() {
    run_slt("tpch_q15.slt");
}

#[test]
fn slt_select_shapes() {
    run_slt("select_shapes.slt");
}

#[test]
fn slt_unread_clauses() {
    run_slt("unread_clauses.slt");
}

#[test]
fn slt_generated_keys() {
    run_slt("generated_keys.slt");
}

#[test]
fn slt_schema_columns() {
    run_slt("schema_columns.slt");
}

#[test]
fn slt_drop_truncate() {
    run_slt("drop_truncate.slt");
}

#[test]
fn slt_cte() {
    run_slt("cte.slt");
}

#[test]
fn slt_cte_recursive() {
    run_slt("cte_recursive.slt");
}

#[test]
fn slt_aggregates_more() {
    run_slt("aggregates_more.slt");
}

#[test]
fn slt_boolean_expressions() {
    run_slt("boolean_expressions.slt");
}
