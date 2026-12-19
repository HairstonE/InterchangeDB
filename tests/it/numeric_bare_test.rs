//! DB-04: bare NUMERIC (Postgres' unconstrained numeric), the parts
//! `tests/slt/numeric_bare.slt` cannot say.
//!
//! - Path 2 (equivalence): the whole `numeric_bare.slt` under every planner
//!   and both execution models.
//! - Path 1: the column type and each value's own scale survive a catalog
//!   reopen (the row codec stores the scale per value).

use std::sync::Arc;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::catalog::{Catalog, ColumnDef, Schema, TableId};
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::layout::RowLayout;
use interchangedb::storage::{FileDiskManager, StorageEngine};
use interchangedb::table::Table;
use interchangedb::types::{ColumnType, Decimal, Value};

#[test]
fn numeric_bare_slt_runs_under_every_configuration() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/slt/numeric_bare.slt");
    for planner in ["rule-based", "selinger", "memo"] {
        for model in interchangedb::doombench::EXEC_MODEL_NAMES {
            crate::slt::run_slt_file(&path, move || crate::slt::slt_db_with(planner, model))
                .unwrap_or_else(|e| panic!("numeric_bare.slt under {planner}/{model}: {e}"));
        }
    }
}

/// An unconstrained numeric column, and values at three scales in it (1.50,
/// 1.5, -0.001) and a NULL, read back exactly after closing and reopening the
/// file: the type from `__sys_columns`, each scale from the row.
#[test]
fn numeric_column_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("numeric.db");
    let column = |name: &str, ty, nullable| ColumnDef {
        name: name.into(),
        ty,
        nullable,
        default: None,
    };
    let schema = Schema {
        name: "n".into(),
        table_id: TableId(0),
        columns: vec![
            column("k", ColumnType::Int32, false),
            column("n", ColumnType::Numeric, true),
        ],
        primary_key: vec![0],
    };
    let dec = |m, s| Value::Decimal(Decimal::from_i64_with_scale(m, s));
    let rows = [
        vec![Value::Int32(1), dec(150, 2)],
        vec![Value::Int32(2), dec(15, 1)],
        vec![Value::Int32(3), dec(-1, 3)],
        vec![Value::Int32(4), Value::Null],
    ];
    {
        let dm = FileDiskManager::create(&path).unwrap();
        let engine = Arc::new(BTreeEngine::new(BufferPoolManager::new(64, dm)).unwrap());
        let catalog = Catalog::open(engine.clone()).unwrap();
        catalog.create_table("n".into(), schema).unwrap();
        let table = Table::new(engine.clone(), catalog.get_table("n").unwrap(), RowLayout);
        for row in &rows {
            table.insert(row).unwrap();
        }
        engine.flush().unwrap();
    }
    let dm = FileDiskManager::open(&path).unwrap();
    let engine = Arc::new(BTreeEngine::new(BufferPoolManager::new(64, dm)).unwrap());
    let catalog = Catalog::open(engine.clone()).unwrap();
    let schema = catalog.get_table("n").unwrap();
    assert_eq!(schema.columns[1].ty, ColumnType::Numeric);
    let table = Table::new(engine, schema, RowLayout);
    for row in &rows {
        // `Value` equality on decimals is per scale: 1.50 is not 1.5 here.
        assert_eq!(&table.get_by_pk(&row[..1]).unwrap().unwrap(), row);
    }
}
