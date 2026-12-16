//! Self-hosted system tables: `__sys_tables`, `__sys_columns`, `__sys_indexes`.
//!
//! These three tables hold the catalog. They are stored in the same engine
//! as user data, using `RowLayout` regardless of the user's chosen layout
//! (rationale: catalog access is point-lookup-heavy on small rows; row layout
//! is the right tool, and forcing every catalog read through `ColumnLayout`'s
//! per-column reassembly would slow Phase 11+'s query planning for no benefit).
//!
//! # Bootstrap chicken-and-egg
//!
//! Reading `__sys_tables` requires knowing its schema. We solve this with
//! hardcoded schemas (this module): `sys_tables_schema()`, `sys_columns_schema()`,
//! and `sys_indexes_schema()` are baked into the binary. On a fresh data dir,
//! `initialize_system_tables` materializes them on disk; on reopen,
//! `load_system_tables` reads them back and validates that the stored form
//! still matches the hardcoded form (drift detection).
//!
//! Same approach as Postgres (`pg_class.h` constants), SQLite (`sqlite_master`
//! at fixed root page 1), and Cockroach (`pkg/sql/catalog/systemschema/system.go`).
//!
//! # Plan deviation
//!
//! The Phase 9 plan specified `Int32` for table_id columns, but
//! `FIRST_SYSTEM_TABLE_ID = 0xFFFF_0001` overflows `i32::MAX`. Switched to
//! `Int64` for all id columns in system tables; `i64` holds `u32` cleanly
//! with no sign-bit reinterpretation.

use std::collections::HashMap;
use std::sync::Arc;

use crate::catalog::ids::{
    SYS_COLUMNS_ID, SYS_COLUMN_STATS_ID, SYS_INDEXES_ID, SYS_TABLES_ID, SYS_TABLE_STATS_ID,
    SYS_VIEWS_ID,
};
use crate::catalog::{ColumnDef, Schema, TableId, ViewDef};
use crate::common::{Error, Result};
use crate::layout::{DataLayout, LayoutCtx, RowLayout};
use crate::storage::StorageEngine;
use crate::types::{keyenc, tuple, ColumnType, Value};

// ---- hardcoded schemas ----------------------------------------------------

/// Hardcoded schema for `__sys_tables`. Lists every table in the database
/// (including system tables, which describe themselves via this table).
pub fn sys_tables_schema() -> Schema {
    Schema {
        name: "__sys_tables".to_string(),
        table_id: SYS_TABLES_ID,
        columns: vec![
            ColumnDef {
                name: "table_id".to_string(),
                ty: ColumnType::Int64,
                nullable: false,
                default: None,
            },
            ColumnDef {
                name: "name".to_string(),
                ty: ColumnType::Varchar(128),
                nullable: false,
                default: None,
            },
            ColumnDef {
                name: "schema_blob".to_string(),
                ty: ColumnType::Bytes(u16::MAX),
                nullable: false,
                default: None,
            },
        ],
        primary_key: vec![0],
    }
}

/// Hardcoded schema for `__sys_columns`. One row per column per table.
pub fn sys_columns_schema() -> Schema {
    Schema {
        name: "__sys_columns".to_string(),
        table_id: SYS_COLUMNS_ID,
        columns: vec![
            ColumnDef {
                name: "table_id".to_string(),
                ty: ColumnType::Int64,
                nullable: false,
                default: None,
            },
            ColumnDef {
                name: "column_id".to_string(),
                ty: ColumnType::Int64,
                nullable: false,
                default: None,
            },
            ColumnDef {
                name: "name".to_string(),
                ty: ColumnType::Varchar(128),
                nullable: false,
                default: None,
            },
            ColumnDef {
                name: "type_blob".to_string(),
                ty: ColumnType::Bytes(1024),
                nullable: false,
                default: None,
            },
            ColumnDef {
                name: "nullable".to_string(),
                ty: ColumnType::Boolean,
                nullable: false,
                default: None,
            },
            ColumnDef {
                name: "default_blob".to_string(),
                // Always present (encodes Option<Value>); None encodes to ~1 byte.
                ty: ColumnType::Bytes(u16::MAX),
                nullable: false,
                default: None,
            },
        ],
        primary_key: vec![0, 1],
    }
}

/// Hardcoded schema for `__sys_indexes`. One row per index. Phase 9 doesn't
/// register any indexes, so this table is empty after `initialize_system_tables`.
pub fn sys_indexes_schema() -> Schema {
    Schema {
        name: "__sys_indexes".to_string(),
        table_id: SYS_INDEXES_ID,
        columns: vec![
            ColumnDef {
                name: "index_id".to_string(),
                ty: ColumnType::Int64,
                nullable: false,
                default: None,
            },
            ColumnDef {
                name: "table_id".to_string(),
                ty: ColumnType::Int64,
                nullable: false,
                default: None,
            },
            ColumnDef {
                name: "name".to_string(),
                ty: ColumnType::Varchar(128),
                nullable: false,
                default: None,
            },
            ColumnDef {
                name: "columns_blob".to_string(),
                ty: ColumnType::Bytes(8192),
                nullable: false,
                default: None,
            },
            ColumnDef {
                name: "unique".to_string(),
                ty: ColumnType::Boolean,
                nullable: false,
                default: None,
            },
            ColumnDef {
                name: "backend".to_string(),
                ty: ColumnType::Int32,
                nullable: false,
                default: None,
            },
        ],
        primary_key: vec![0],
    }
}

/// Hardcoded schema for `__sys_table_stats` (P14.1). One row per user
/// table. Populated by `ANALYZE TABLE` (P14.2) and consumed by the
/// `SelingerPlanner` (P14.7) for cardinality estimates.
pub fn sys_table_stats_schema() -> Schema {
    Schema {
        name: "__sys_table_stats".to_string(),
        table_id: SYS_TABLE_STATS_ID,
        columns: vec![
            ColumnDef {
                name: "table_id".to_string(),
                ty: ColumnType::Int64,
                nullable: false,
                default: None,
            },
            ColumnDef {
                name: "row_count".to_string(),
                ty: ColumnType::Int64,
                nullable: false,
                default: None,
            },
        ],
        primary_key: vec![0],
    }
}

/// Hardcoded schema for `__sys_column_stats` (P14.1). One row per
/// (table_id, column_id). NDV = number of distinct values; histogram
/// is a bincode-serialized blob whose decoded shape is the
/// `CostModel`-side concern. Phase 14 uses equi-width int/decimal
/// histograms; later phases may evolve the blob format — readers
/// version-check via `histogram_kind`.
pub fn sys_column_stats_schema() -> Schema {
    Schema {
        name: "__sys_column_stats".to_string(),
        table_id: SYS_COLUMN_STATS_ID,
        columns: vec![
            ColumnDef {
                name: "table_id".to_string(),
                ty: ColumnType::Int64,
                nullable: false,
                default: None,
            },
            ColumnDef {
                name: "column_id".to_string(),
                ty: ColumnType::Int64,
                nullable: false,
                default: None,
            },
            ColumnDef {
                name: "ndv".to_string(),
                ty: ColumnType::Int64,
                nullable: false,
                default: None,
            },
            ColumnDef {
                name: "null_count".to_string(),
                ty: ColumnType::Int64,
                nullable: false,
                default: None,
            },
            ColumnDef {
                name: "histogram_kind".to_string(),
                // 0 = none, 1 = equi-width int. Discriminator so future
                // histogram formats can coexist with stable on-disk reads.
                ty: ColumnType::Int32,
                nullable: false,
                default: None,
            },
            ColumnDef {
                name: "histogram_blob".to_string(),
                ty: ColumnType::Bytes(8192),
                nullable: false,
                default: None,
            },
        ],
        // Composite PK: (table_id, column_id). Same encoding pattern as
        // __sys_columns.
        primary_key: vec![0, 1],
    }
}

/// Bytes of a view definition per `__sys_views` row: a row must fit one
/// B-tree leaf (about 4 KB), and a view's text can be longer.
const VIEW_CHUNK_BYTES: usize = 3072;

/// Hardcoded schema for `__sys_views` (DB-22). A view's definition is a
/// bincode blob cut into `VIEW_CHUNK_BYTES` pieces, one row each, keyed by
/// (view id, piece number). View ids come from the table id space, so a view
/// and a table never share an id.
pub fn sys_views_schema() -> Schema {
    Schema {
        name: "__sys_views".to_string(),
        table_id: SYS_VIEWS_ID,
        columns: vec![
            ColumnDef {
                name: "view_id".to_string(),
                ty: ColumnType::Int64,
                nullable: false,
                default: None,
            },
            ColumnDef {
                name: "part".to_string(),
                ty: ColumnType::Int64,
                nullable: false,
                default: None,
            },
            ColumnDef {
                name: "def_part".to_string(),
                ty: ColumnType::Bytes(VIEW_CHUNK_BYTES as u16),
                nullable: false,
                default: None,
            },
        ],
        primary_key: vec![0, 1],
    }
}

/// All six system schemas, in initialization order. Earlier schemas
/// must be initialized first because each `create_table` step writes a
/// row into `__sys_tables` + `__sys_columns`.
fn all_system_schemas() -> [Schema; 6] {
    [
        sys_tables_schema(),
        sys_columns_schema(),
        sys_indexes_schema(),
        sys_table_stats_schema(),
        sys_column_stats_schema(),
        sys_views_schema(),
    ]
}

// ---- public API -----------------------------------------------------------

/// Probe whether the engine has been initialized as a catalog.
///
/// Cheap: one engine.get for the `__sys_tables` row that describes itself.
pub fn is_initialized<E: StorageEngine>(engine: &E) -> Result<bool> {
    let sys_tables = sys_tables_schema();
    let column_types = sys_tables.column_types();
    let ctx = LayoutCtx {
        column_types: &column_types,
        table_id: SYS_TABLES_ID,
    };
    let pk = encode_int64_pk(SYS_TABLES_ID.0 as i64)?;
    Ok(RowLayout.get_row(engine, ctx, &pk)?.is_some())
}

/// Materialize the three system tables from the hardcoded schemas.
///
/// Idempotent: re-running on an already-initialized engine overwrites the
/// system rows with the same content. Catalog::open is the gatekeeper that
/// only calls this when `is_initialized` returns false.
pub fn initialize_system_tables<E: StorageEngine>(engine: &E) -> Result<()> {
    for schema in all_system_schemas() {
        write_sys_tables_row(engine, &schema)?;
        write_sys_columns_rows(engine, &schema)?;
    }
    // __sys_indexes intentionally has no rows here; Phase 9 doesn't register
    // indexes for system tables, and no user indexes exist yet.
    Ok(())
}

/// Read all schemas from `__sys_tables` and return them as a name → Schema map.
///
/// Performs drift detection: every system table's stored schema must equal
/// the hardcoded schema, byte-for-byte (via PartialEq). Errors with
/// `CatalogDrift` if any system schema is missing or differs.
pub fn load_system_tables<E: StorageEngine>(engine: &E) -> Result<HashMap<String, Arc<Schema>>> {
    let sys_tables = sys_tables_schema();
    let column_types = sys_tables.column_types();
    let ctx = LayoutCtx {
        column_types: &column_types,
        table_id: SYS_TABLES_ID,
    };

    let mut schemas: HashMap<String, Arc<Schema>> = HashMap::new();
    for row_result in RowLayout.scan_table(engine, ctx) {
        let (_pk_encoded, values) = row_result?;
        // Row shape: [Int64 table_id, Varchar name, Bytes schema_blob].
        let blob = match &values[2] {
            Value::Bytes(b) => b,
            other => {
                return Err(Error::StorageCorrupted(format!(
                    "__sys_tables.schema_blob is not Bytes: {:?}",
                    other
                )))
            }
        };
        let schema = Schema::deserialize_from_blob(blob)?;
        schemas.insert(schema.name.clone(), Arc::new(schema));
    }

    // NOTE (DB-22): a catalog made before views has no `__sys_views`. It is
    // created here, once, so such a catalog opens (instead of failing the
    // drift check below); every other missing system table is still drift.
    if !schemas.contains_key("__sys_views") && schemas.contains_key("__sys_tables") {
        let views = sys_views_schema();
        write_sys_tables_row(engine, &views)?;
        write_sys_columns_rows(engine, &views)?;
        schemas.insert(views.name.clone(), Arc::new(views));
    }

    // Drift detection — every hardcoded system schema must be present and
    // match its stored form.
    for sys_schema in all_system_schemas() {
        match schemas.get(&sys_schema.name) {
            Some(stored) if stored.as_ref() == &sys_schema => { /* OK */ }
            Some(_) => {
                return Err(Error::CatalogDrift(format!(
                    "stored schema for {} differs from hardcoded",
                    sys_schema.name
                )))
            }
            None => {
                return Err(Error::CatalogDrift(format!(
                    "system table {} missing from __sys_tables",
                    sys_schema.name
                )))
            }
        }
    }

    Ok(schemas)
}

// ---- internals ------------------------------------------------------------

/// Encode a single Int64 PK component (used for __sys_tables and __sys_indexes).
fn encode_int64_pk(value: i64) -> Result<Vec<u8>> {
    keyenc::encode_key_components(&[&Value::Int64(value)], &[ColumnType::Int64])
}

/// Encode a (Int64, Int64) composite PK (used for __sys_columns).
fn encode_int64_pair_pk(a: i64, b: i64) -> Result<Vec<u8>> {
    keyenc::encode_key_components(
        &[&Value::Int64(a), &Value::Int64(b)],
        &[ColumnType::Int64, ColumnType::Int64],
    )
}

/// Bincode wrapper that maps the error to `StorageCorrupted` for caller uniformity.
fn to_blob<T: serde::Serialize>(value: &T, what: &str) -> Result<Vec<u8>> {
    bincode::serialize(value)
        .map_err(|e| Error::StorageCorrupted(format!("encode {}: {}", what, e)))
}

/// Insert / overwrite the row in `__sys_tables` that describes `described`.
fn write_sys_tables_row<E: StorageEngine>(engine: &E, described: &Schema) -> Result<()> {
    let sys_tables = sys_tables_schema();
    let column_types = sys_tables.column_types();
    let ctx = LayoutCtx {
        column_types: &column_types,
        table_id: SYS_TABLES_ID,
    };
    let pk = encode_int64_pk(described.table_id.0 as i64)?;
    let values = vec![
        Value::Int64(described.table_id.0 as i64),
        Value::Varchar(described.name.clone()),
        Value::Bytes(described.serialize_to_blob()?),
    ];
    // Sanity: the encoded tuple must round-trip through tuple::decode for
    // load_system_tables to work. We don't actually call decode here (waste
    // of cycles in the hot init path); tests cover the roundtrip property.
    let _ = tuple::encode(&column_types, &values)?; // catches arity / type mismatch early
    RowLayout.put_row(engine, ctx, &pk, &values)
}

/// Write the catalog rows for a user table (called by `Catalog::create_table`):
/// one row in `__sys_tables` plus one per column in `__sys_columns`.
pub fn write_user_table_rows<E: StorageEngine>(engine: &E, schema: &Schema) -> Result<()> {
    write_sys_tables_row(engine, schema)?;
    write_sys_columns_rows(engine, schema)?;
    Ok(())
}

/// Delete a user table's catalog rows (called by `Catalog::drop_table`).
/// Removes the `__sys_tables` row and every `__sys_columns` row for this
/// table_id. Does NOT touch user data — that's deferred.
pub fn delete_user_table_rows<E: StorageEngine>(engine: &E, schema: &Schema) -> Result<()> {
    // Remove the __sys_tables row.
    let sys_tables = sys_tables_schema();
    let st_types = sys_tables.column_types();
    let st_ctx = LayoutCtx {
        column_types: &st_types,
        table_id: SYS_TABLES_ID,
    };
    let st_pk = encode_int64_pk(schema.table_id.0 as i64)?;
    RowLayout.delete_row(engine, st_ctx, &st_pk)?;

    // Remove every __sys_columns row for this table_id.
    let sys_columns = sys_columns_schema();
    let sc_types = sys_columns.column_types();
    let sc_ctx = LayoutCtx {
        column_types: &sc_types,
        table_id: SYS_COLUMNS_ID,
    };
    for column_id in 0..schema.columns.len() {
        let pk = encode_int64_pair_pk(schema.table_id.0 as i64, column_id as i64)?;
        RowLayout.delete_row(engine, sc_ctx, &pk)?;
    }
    Ok(())
}

/// Insert one row into `__sys_indexes` for the given index definition.
pub fn write_index_row<E: StorageEngine>(
    engine: &E,
    index_id: crate::catalog::IndexId,
    def: &crate::catalog::IndexDef,
) -> Result<()> {
    let sys_indexes = sys_indexes_schema();
    let column_types = sys_indexes.column_types();
    let ctx = LayoutCtx {
        column_types: &column_types,
        table_id: SYS_INDEXES_ID,
    };
    let pk = encode_int64_pk(index_id.0 as i64)?;
    let columns_blob = to_blob(&def.columns, "Vec<usize>")?;
    let values = vec![
        Value::Int64(index_id.0 as i64),
        Value::Int64(def.table_id.0 as i64),
        Value::Varchar(def.name.clone()),
        Value::Bytes(columns_blob),
        Value::Boolean(def.unique),
        Value::Int32(def.backend.as_i32()),
    ];
    RowLayout.put_row(engine, ctx, &pk, &values)
}

/// Delete the `__sys_indexes` row of `index_id` (called by `Catalog::drop_table`).
pub fn delete_index_row<E: StorageEngine>(
    engine: &E,
    index_id: crate::catalog::IndexId,
) -> Result<()> {
    let sys_indexes = sys_indexes_schema();
    let column_types = sys_indexes.column_types();
    let ctx = LayoutCtx {
        column_types: &column_types,
        table_id: SYS_INDEXES_ID,
    };
    RowLayout.delete_row(engine, ctx, &encode_int64_pk(index_id.0 as i64)?)
}

/// Scan all `__sys_indexes` rows back into `(IndexId, IndexDef)` pairs.
/// Used by `Catalog::open` (P12.3) to re-instantiate index engines on
/// reopen, and by tests that need to round-trip the persistence path.
pub fn read_all_index_rows<E: StorageEngine>(
    engine: &E,
) -> Result<Vec<(crate::catalog::IndexId, crate::catalog::IndexDef)>> {
    let sys_indexes = sys_indexes_schema();
    let column_types = sys_indexes.column_types();
    let ctx = LayoutCtx {
        column_types: &column_types,
        table_id: SYS_INDEXES_ID,
    };
    let mut out = Vec::new();
    for row_result in RowLayout.scan_table(engine, ctx) {
        let (_, values) = row_result?;
        let index_id = match &values[0] {
            Value::Int64(v) => crate::catalog::IndexId(*v as u32),
            _ => {
                return Err(Error::StorageCorrupted(
                    "__sys_indexes.index_id: expected Int64".into(),
                ))
            }
        };
        let table_id = match &values[1] {
            Value::Int64(v) => crate::catalog::TableId(*v as u32),
            _ => {
                return Err(Error::StorageCorrupted(
                    "__sys_indexes.table_id: expected Int64".into(),
                ))
            }
        };
        let name = match &values[2] {
            Value::Varchar(s) => s.clone(),
            _ => {
                return Err(Error::StorageCorrupted(
                    "__sys_indexes.name: expected Varchar".into(),
                ))
            }
        };
        let columns: Vec<usize> = match &values[3] {
            Value::Bytes(b) => bincode::deserialize(b).map_err(|e| {
                Error::StorageCorrupted(format!(
                    "__sys_indexes.columns_blob: bincode decode: {}",
                    e
                ))
            })?,
            _ => {
                return Err(Error::StorageCorrupted(
                    "__sys_indexes.columns_blob: expected Bytes".into(),
                ))
            }
        };
        let unique = match &values[4] {
            Value::Boolean(b) => *b,
            _ => {
                return Err(Error::StorageCorrupted(
                    "__sys_indexes.unique: expected Boolean".into(),
                ))
            }
        };
        let backend = match &values[5] {
            Value::Int32(v) => crate::catalog::IndexBackend::from_i32(*v)?,
            _ => {
                return Err(Error::StorageCorrupted(
                    "__sys_indexes.backend: expected Int32".into(),
                ))
            }
        };
        out.push((
            index_id,
            crate::catalog::IndexDef {
                name,
                table_id,
                columns,
                unique,
                backend,
            },
        ));
    }
    Ok(out)
}

// ---- P14.1: stats read/write helpers --------------------------------------

/// Table-level statistics. One row per user table in `__sys_table_stats`.
/// Populated by `ANALYZE TABLE` (P14.2); consumed by the cost-based
/// planner (P14.7) for cardinality estimates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableStats {
    pub row_count: i64,
}

/// Column-level statistics. One row per (table_id, column_id) in
/// `__sys_column_stats`. `histogram_kind` discriminates the on-disk
/// blob format (currently: 0 = none, 1 = equi-width int). Newer kinds
/// can be added without breaking older readers as long as the
/// discriminator is preserved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnStats {
    pub ndv: i64,
    pub null_count: i64,
    pub histogram_kind: i32,
    pub histogram_blob: Vec<u8>,
}

/// Stable discriminators for `ColumnStats::histogram_kind`. Don't
/// renumber existing variants.
pub const HISTOGRAM_KIND_NONE: i32 = 0;
pub const HISTOGRAM_KIND_EQUI_WIDTH_INT: i32 = 1;

/// Upsert a `__sys_table_stats` row.
pub fn write_table_stats<E: StorageEngine>(
    engine: &E,
    table_id: crate::catalog::TableId,
    stats: &TableStats,
) -> Result<()> {
    let schema = sys_table_stats_schema();
    let column_types = schema.column_types();
    let ctx = LayoutCtx {
        column_types: &column_types,
        table_id: SYS_TABLE_STATS_ID,
    };
    let pk = encode_int64_pk(table_id.0 as i64)?;
    let values = vec![
        Value::Int64(table_id.0 as i64),
        Value::Int64(stats.row_count),
    ];
    RowLayout.put_row(engine, ctx, &pk, &values)
}

/// Read the `__sys_table_stats` row for `table_id`, or `None` if no
/// ANALYZE has run for it yet.
pub fn read_table_stats<E: StorageEngine>(
    engine: &E,
    table_id: crate::catalog::TableId,
) -> Result<Option<TableStats>> {
    let schema = sys_table_stats_schema();
    let column_types = schema.column_types();
    let ctx = LayoutCtx {
        column_types: &column_types,
        table_id: SYS_TABLE_STATS_ID,
    };
    let pk = encode_int64_pk(table_id.0 as i64)?;
    let row = match RowLayout.get_row(engine, ctx, &pk)? {
        Some(r) => r,
        None => return Ok(None),
    };
    let row_count = match &row[1] {
        Value::Int64(v) => *v,
        _ => {
            return Err(Error::StorageCorrupted(
                "__sys_table_stats.row_count: expected Int64".into(),
            ))
        }
    };
    Ok(Some(TableStats { row_count }))
}

/// Key of a counter's row in `__sys_table_stats`: negative, so it never meets
/// a real table id (1 and up) or the id marks (key 0, `ID_MARKS_KEY`). Reusing this
/// table avoids a new system table, which older catalogs would fail to load
/// (drift check).
fn counter_key(table_id: crate::catalog::TableId, column: usize) -> i64 {
    // 16 bits for the column keep two counters' keys apart.
    assert!(column < 1 << 16, "counter column {column} out of range");
    -(1 + ((i64::from(table_id.0) << 16) | column as i64))
}

/// The persisted high-water mark of the counter of `(table_id, column)`:
/// no value above it has been handed out. `None` if the counter never ran.
pub fn read_counter_mark<E: StorageEngine>(
    engine: &E,
    table_id: crate::catalog::TableId,
    column: usize,
) -> Result<Option<i64>> {
    let schema = sys_table_stats_schema();
    let column_types = schema.column_types();
    let ctx = LayoutCtx {
        column_types: &column_types,
        table_id: SYS_TABLE_STATS_ID,
    };
    let pk = encode_int64_pk(counter_key(table_id, column))?;
    match RowLayout.get_row(engine, ctx, &pk)? {
        None => Ok(None),
        Some(row) => match row[1] {
            Value::Int64(mark) => Ok(Some(mark)),
            _ => Err(Error::StorageCorrupted(
                "__sys_table_stats counter mark: expected Int64".into(),
            )),
        },
    }
}

/// Upsert the high-water mark of a counter.
pub fn write_counter_mark<E: StorageEngine>(
    engine: &E,
    table_id: crate::catalog::TableId,
    column: usize,
    mark: i64,
) -> Result<()> {
    let schema = sys_table_stats_schema();
    let column_types = schema.column_types();
    let ctx = LayoutCtx {
        column_types: &column_types,
        table_id: SYS_TABLE_STATS_ID,
    };
    let key = counter_key(table_id, column);
    let pk = encode_int64_pk(key)?;
    RowLayout.put_row(engine, ctx, &pk, &[Value::Int64(key), Value::Int64(mark)])
}

/// Remove the counter rows of every column of a dropped table.
pub fn delete_counter_marks<E: StorageEngine>(
    engine: &E,
    table_id: crate::catalog::TableId,
    column_count: usize,
) -> Result<()> {
    let schema = sys_table_stats_schema();
    let column_types = schema.column_types();
    let ctx = LayoutCtx {
        column_types: &column_types,
        table_id: SYS_TABLE_STATS_ID,
    };
    for column in 0..column_count {
        let pk = encode_int64_pk(counter_key(table_id, column))?;
        RowLayout.delete_row(engine, ctx, &pk)?;
    }
    Ok(())
}

/// Pseudo table id under which `__sys_table_stats` keeps the id high-water
/// marks. Real ids start at `FIRST_USER_TABLE_ID` (1), so 0 never collides, and
/// an older catalog simply has no such row. Reusing this table avoids a new
/// system table, which older catalogs would fail to load (drift check).
const ID_MARKS_KEY: crate::catalog::TableId = crate::catalog::TableId(0);

/// The next table id and the next index id that were ever handed out
/// (`None` if the catalog predates the marks). Packed into the one
/// `row_count` field: low 32 bits table mark, high 32 bits index mark.
pub fn read_id_marks<E: StorageEngine>(engine: &E) -> Result<Option<(u32, u32)>> {
    Ok(read_table_stats(engine, ID_MARKS_KEY)?.map(|s| {
        let packed = s.row_count as u64;
        (packed as u32, (packed >> 32) as u32)
    }))
}

/// Persist the id high-water marks. Ids only grow, so a dropped table's or
/// index's id is never handed out again, even after a reopen.
pub fn write_id_marks<E: StorageEngine>(
    engine: &E,
    next_table_id: u32,
    next_index_id: u32,
) -> Result<()> {
    let packed = (u64::from(next_index_id) << 32) | u64::from(next_table_id);
    write_table_stats(
        engine,
        ID_MARKS_KEY,
        &TableStats {
            row_count: packed as i64,
        },
    )
}

fn sys_views_ctx_types() -> Vec<ColumnType> {
    sys_views_schema().column_types()
}

/// Write the rows of a view's definition under `view_id`. `old_parts` rows of
/// an earlier definition (CREATE OR REPLACE) are removed first.
pub fn write_view_rows<E: StorageEngine>(
    engine: &E,
    view_id: TableId,
    def: &ViewDef,
    old_parts: usize,
) -> Result<usize> {
    delete_view_rows(engine, view_id, old_parts)?;
    let column_types = sys_views_ctx_types();
    let ctx = LayoutCtx {
        column_types: &column_types,
        table_id: SYS_VIEWS_ID,
    };
    let blob = to_blob(def, "ViewDef")?;
    let parts: Vec<&[u8]> = blob.chunks(VIEW_CHUNK_BYTES).collect();
    for (part, bytes) in parts.iter().enumerate() {
        let pk = encode_int64_pair_pk(i64::from(view_id.0), part as i64)?;
        let values = [
            Value::Int64(i64::from(view_id.0)),
            Value::Int64(part as i64),
            Value::Bytes(bytes.to_vec()),
        ];
        RowLayout.put_row(engine, ctx, &pk, &values)?;
    }
    assert!(!parts.is_empty(), "a serialized view is never empty");
    Ok(parts.len())
}

/// Remove the `parts` rows of the view `view_id`.
pub fn delete_view_rows<E: StorageEngine>(
    engine: &E,
    view_id: TableId,
    parts: usize,
) -> Result<()> {
    let column_types = sys_views_ctx_types();
    let ctx = LayoutCtx {
        column_types: &column_types,
        table_id: SYS_VIEWS_ID,
    };
    for part in 0..parts {
        let pk = encode_int64_pair_pk(i64::from(view_id.0), part as i64)?;
        RowLayout.delete_row(engine, ctx, &pk)?;
    }
    Ok(())
}

/// Every stored view as `(view id, piece count, definition)`. Rows come in key
/// order, so a view's pieces arrive together and in order.
pub fn read_all_views<E: StorageEngine>(engine: &E) -> Result<Vec<(TableId, usize, ViewDef)>> {
    let column_types = sys_views_ctx_types();
    let ctx = LayoutCtx {
        column_types: &column_types,
        table_id: SYS_VIEWS_ID,
    };
    let corrupt = |what: &str| Error::StorageCorrupted(format!("__sys_views: {what}"));
    let mut pieces: Vec<(i64, Vec<u8>, usize)> = Vec::new();
    for row in RowLayout.scan_table(engine, ctx) {
        let (_pk, values) = row?;
        let [Value::Int64(view_id), Value::Int64(part), Value::Bytes(bytes)] = values.as_slice()
        else {
            return Err(corrupt("row shape"));
        };
        match pieces.last_mut() {
            Some((id, blob, count)) if id == view_id => {
                if *part != *count as i64 {
                    return Err(corrupt("pieces out of order"));
                }
                blob.extend_from_slice(bytes);
                *count += 1;
            }
            _ => {
                if *part != 0 {
                    return Err(corrupt("first piece missing"));
                }
                pieces.push((*view_id, bytes.clone(), 1));
            }
        }
    }
    pieces
        .into_iter()
        .map(|(id, blob, count)| {
            let def: ViewDef = bincode::deserialize(&blob)
                .map_err(|e| corrupt(&format!("decode view {id}: {e}")))?;
            let id = u32::try_from(id).map_err(|_| corrupt("view id out of range"))?;
            Ok((TableId(id), count, def))
        })
        .collect()
}

/// Upsert a `__sys_column_stats` row.
pub fn write_column_stats<E: StorageEngine>(
    engine: &E,
    table_id: crate::catalog::TableId,
    column_id: u32,
    stats: &ColumnStats,
) -> Result<()> {
    let schema = sys_column_stats_schema();
    let column_types = schema.column_types();
    let ctx = LayoutCtx {
        column_types: &column_types,
        table_id: SYS_COLUMN_STATS_ID,
    };
    let pk = encode_int64_pair_pk(table_id.0 as i64, column_id as i64)?;
    let values = vec![
        Value::Int64(table_id.0 as i64),
        Value::Int64(column_id as i64),
        Value::Int64(stats.ndv),
        Value::Int64(stats.null_count),
        Value::Int32(stats.histogram_kind),
        Value::Bytes(stats.histogram_blob.clone()),
    ];
    RowLayout.put_row(engine, ctx, &pk, &values)
}

/// Read the `__sys_column_stats` row for `(table_id, column_id)`, or
/// `None` if no ANALYZE has populated it.
pub fn read_column_stats<E: StorageEngine>(
    engine: &E,
    table_id: crate::catalog::TableId,
    column_id: u32,
) -> Result<Option<ColumnStats>> {
    let schema = sys_column_stats_schema();
    let column_types = schema.column_types();
    let ctx = LayoutCtx {
        column_types: &column_types,
        table_id: SYS_COLUMN_STATS_ID,
    };
    let pk = encode_int64_pair_pk(table_id.0 as i64, column_id as i64)?;
    let row = match RowLayout.get_row(engine, ctx, &pk)? {
        Some(r) => r,
        None => return Ok(None),
    };
    let ndv = match &row[2] {
        Value::Int64(v) => *v,
        _ => {
            return Err(Error::StorageCorrupted(
                "__sys_column_stats.ndv: expected Int64".into(),
            ))
        }
    };
    let null_count = match &row[3] {
        Value::Int64(v) => *v,
        _ => {
            return Err(Error::StorageCorrupted(
                "__sys_column_stats.null_count: expected Int64".into(),
            ))
        }
    };
    let histogram_kind = match &row[4] {
        Value::Int32(v) => *v,
        _ => {
            return Err(Error::StorageCorrupted(
                "__sys_column_stats.histogram_kind: expected Int32".into(),
            ))
        }
    };
    let histogram_blob = match &row[5] {
        Value::Bytes(b) => b.clone(),
        _ => {
            return Err(Error::StorageCorrupted(
                "__sys_column_stats.histogram_blob: expected Bytes".into(),
            ))
        }
    };
    Ok(Some(ColumnStats {
        ndv,
        null_count,
        histogram_kind,
        histogram_blob,
    }))
}

// ---------------------------------------------------------------------------

/// Insert / overwrite all `__sys_columns` rows describing `table`'s columns.
fn write_sys_columns_rows<E: StorageEngine>(engine: &E, table: &Schema) -> Result<()> {
    let sys_columns = sys_columns_schema();
    let column_types = sys_columns.column_types();
    let ctx = LayoutCtx {
        column_types: &column_types,
        table_id: SYS_COLUMNS_ID,
    };

    for (column_id, col) in table.columns.iter().enumerate() {
        let pk = encode_int64_pair_pk(table.table_id.0 as i64, column_id as i64)?;
        let values = vec![
            Value::Int64(table.table_id.0 as i64),
            Value::Int64(column_id as i64),
            Value::Varchar(col.name.clone()),
            Value::Bytes(to_blob(&col.ty, "ColumnType")?),
            Value::Boolean(col.nullable),
            Value::Bytes(to_blob(&col.default, "Option<Value>")?),
        ];
        RowLayout.put_row(engine, ctx, &pk, &values)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::BufferPoolManager;
    use crate::catalog::TableId;
    use crate::engines::btree::BTreeEngine;
    use crate::storage::FileDiskManager;
    use tempfile::TempDir;

    fn fresh_engine() -> (BTreeEngine, TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let dm = FileDiskManager::create(&path).unwrap();
        let bpm = BufferPoolManager::new(256, dm);
        let engine = BTreeEngine::new(bpm).unwrap();
        (engine, dir)
    }

    // ---- hardcoded schemas: shape sanity ----------------------------------

    /// `sys_tables_schema()` describes `__sys_tables` itself: name, table_id,
    /// and PK shape must be self-consistent.
    #[test]
    fn sys_tables_schema_shape() {
        let s = sys_tables_schema();
        assert_eq!(s.name, "__sys_tables");
        assert_eq!(s.table_id, SYS_TABLES_ID);
        assert_eq!(s.primary_key, vec![0]);
        assert_eq!(s.columns.len(), 3);
    }

    #[test]
    fn sys_columns_schema_shape() {
        let s = sys_columns_schema();
        assert_eq!(s.name, "__sys_columns");
        assert_eq!(s.table_id, SYS_COLUMNS_ID);
        // Composite PK: (table_id, column_id).
        assert_eq!(s.primary_key, vec![0, 1]);
        assert_eq!(s.columns.len(), 6);
    }

    #[test]
    fn sys_indexes_schema_shape() {
        let s = sys_indexes_schema();
        assert_eq!(s.name, "__sys_indexes");
        assert_eq!(s.table_id, SYS_INDEXES_ID);
        assert_eq!(s.primary_key, vec![0]);
        // 6 columns: index_id, table_id, name, columns_blob, unique, backend.
        // The trailing `backend` was added by P12.2 to persist the per-index
        // storage choice across reopens.
        assert_eq!(s.columns.len(), 6);
        assert_eq!(s.columns[5].name, "backend");
    }

    #[test]
    fn sys_table_stats_schema_shape() {
        let s = sys_table_stats_schema();
        assert_eq!(s.name, "__sys_table_stats");
        assert_eq!(s.table_id, SYS_TABLE_STATS_ID);
        assert_eq!(s.primary_key, vec![0]);
        assert_eq!(s.columns.len(), 2);
        assert_eq!(s.columns[0].name, "table_id");
        assert_eq!(s.columns[1].name, "row_count");
    }

    #[test]
    fn sys_column_stats_schema_shape() {
        let s = sys_column_stats_schema();
        assert_eq!(s.name, "__sys_column_stats");
        assert_eq!(s.table_id, SYS_COLUMN_STATS_ID);
        // Composite PK: (table_id, column_id).
        assert_eq!(s.primary_key, vec![0, 1]);
        assert_eq!(s.columns.len(), 6);
        assert_eq!(s.columns[2].name, "ndv");
        assert_eq!(s.columns[3].name, "null_count");
        assert_eq!(s.columns[4].name, "histogram_kind");
        assert_eq!(s.columns[5].name, "histogram_blob");
    }

    /// Hardcoded schemas must each round-trip through their own
    /// `serialize_to_blob` / `deserialize_from_blob`. (Bincode shape
    /// invariant — if this breaks, init/load both break.)
    #[test]
    fn each_system_schema_blob_roundtrips() {
        for schema in all_system_schemas() {
            let bytes = schema.serialize_to_blob().unwrap();
            let back = Schema::deserialize_from_blob(&bytes).unwrap();
            assert_eq!(back, schema);
        }
    }

    // ---- is_initialized ---------------------------------------------------

    #[test]
    fn is_initialized_false_on_empty_engine() {
        let (engine, _dir) = fresh_engine();
        assert!(!is_initialized(&engine).unwrap());
    }

    #[test]
    fn is_initialized_true_after_init() {
        let (engine, _dir) = fresh_engine();
        initialize_system_tables(&engine).unwrap();
        assert!(is_initialized(&engine).unwrap());
    }

    // ---- initialize -------------------------------------------------------

    /// After init, `__sys_tables` contains one row per system table.
    /// P14.1 added two stats tables → 5 system tables total.
    #[test]
    fn init_populates_three_sys_tables_rows() {
        let (engine, _dir) = fresh_engine();
        initialize_system_tables(&engine).unwrap();

        let sys_tables = sys_tables_schema();
        let column_types = sys_tables.column_types();
        let ctx = LayoutCtx {
            column_types: &column_types,
            table_id: SYS_TABLES_ID,
        };
        let rows: Vec<_> = RowLayout
            .scan_table(&engine, ctx)
            .collect::<Result<Vec<_>>>()
            .unwrap();
        assert_eq!(rows.len(), all_system_schemas().len());
    }

    /// After init, `__sys_columns` contains rows totaling the sum of every
    /// system schema's column count: 3 + 6 + 5 = 14.
    #[test]
    fn init_populates_correct_sys_columns_count() {
        let (engine, _dir) = fresh_engine();
        initialize_system_tables(&engine).unwrap();

        let sys_columns = sys_columns_schema();
        let column_types = sys_columns.column_types();
        let ctx = LayoutCtx {
            column_types: &column_types,
            table_id: SYS_COLUMNS_ID,
        };
        let rows: Vec<_> = RowLayout
            .scan_table(&engine, ctx)
            .collect::<Result<Vec<_>>>()
            .unwrap();
        let expected: usize = all_system_schemas().iter().map(|s| s.columns.len()).sum();
        assert_eq!(
            rows.len(),
            expected,
            "expected {} __sys_columns rows",
            expected
        );
    }

    /// After init, `__sys_indexes` is empty (Phase 9 registers no indexes).
    #[test]
    fn init_leaves_sys_indexes_empty() {
        let (engine, _dir) = fresh_engine();
        initialize_system_tables(&engine).unwrap();

        let sys_indexes = sys_indexes_schema();
        let column_types = sys_indexes.column_types();
        let ctx = LayoutCtx {
            column_types: &column_types,
            table_id: SYS_INDEXES_ID,
        };
        let rows: Vec<_> = RowLayout
            .scan_table(&engine, ctx)
            .collect::<Result<Vec<_>>>()
            .unwrap();
        assert!(rows.is_empty());
    }

    /// `init` is idempotent — calling it twice on the same engine produces
    /// the same final state (the second call upserts identical rows).
    #[test]
    fn init_is_idempotent() {
        let (engine, _dir) = fresh_engine();
        initialize_system_tables(&engine).unwrap();
        initialize_system_tables(&engine).unwrap();

        // Row counts unchanged.
        let sys_tables = sys_tables_schema();
        let column_types = sys_tables.column_types();
        let ctx = LayoutCtx {
            column_types: &column_types,
            table_id: SYS_TABLES_ID,
        };
        let rows: Vec<_> = RowLayout
            .scan_table(&engine, ctx)
            .collect::<Result<Vec<_>>>()
            .unwrap();
        assert_eq!(rows.len(), all_system_schemas().len());
    }

    // ---- load -------------------------------------------------------------

    /// Init → load returns a HashMap with all system schemas, keyed by
    /// name, each Schema byte-equal to the hardcoded one.
    #[test]
    fn load_returns_three_system_schemas() {
        let (engine, _dir) = fresh_engine();
        initialize_system_tables(&engine).unwrap();
        let schemas = load_system_tables(&engine).unwrap();

        assert_eq!(schemas.len(), all_system_schemas().len());
        assert_eq!(
            schemas.get("__sys_tables").unwrap().as_ref(),
            &sys_tables_schema()
        );
        assert_eq!(
            schemas.get("__sys_columns").unwrap().as_ref(),
            &sys_columns_schema()
        );
        assert_eq!(
            schemas.get("__sys_indexes").unwrap().as_ref(),
            &sys_indexes_schema()
        );
        assert_eq!(
            schemas.get("__sys_table_stats").unwrap().as_ref(),
            &sys_table_stats_schema()
        );
        assert_eq!(
            schemas.get("__sys_column_stats").unwrap().as_ref(),
            &sys_column_stats_schema()
        );
    }

    /// User schemas inserted into __sys_tables (e.g., by Catalog::create_table
    /// in Phase 9.6) are also surfaced by load. This is the integration test
    /// for "system + user schemas coexist."
    #[test]
    fn load_surfaces_user_schemas_alongside_system() {
        let (engine, _dir) = fresh_engine();
        initialize_system_tables(&engine).unwrap();

        // Manually insert a user table row into __sys_tables (mimicking what
        // Catalog::create_table will do in 9.6).
        let user_schema = Schema {
            name: "users".to_string(),
            table_id: TableId(42),
            columns: vec![ColumnDef {
                name: "id".to_string(),
                ty: ColumnType::Int32,
                nullable: false,
                default: None,
            }],
            primary_key: vec![0],
        };
        write_sys_tables_row(&engine, &user_schema).unwrap();

        let schemas = load_system_tables(&engine).unwrap();
        // 5 system schemas + 1 user schema = 6.
        assert_eq!(schemas.len(), all_system_schemas().len() + 1);
        assert_eq!(schemas.get("users").unwrap().as_ref(), &user_schema);
    }

    // ---- drift detection --------------------------------------------------

    /// Tampering with __sys_tables's row for itself (replacing schema_blob
    /// with a different Schema's blob) must be caught by load.
    #[test]
    fn drift_detected_when_self_blob_replaced() {
        let (engine, _dir) = fresh_engine();
        initialize_system_tables(&engine).unwrap();

        // Build a tampered schema and write it to __sys_tables under
        // __sys_tables's PK. Stored shape: name field still says "__sys_tables",
        // but the embedded schema_blob is for a different schema.
        let mut wrong = sys_tables_schema();
        wrong.name = "WRONG".to_string();

        let sys_tables = sys_tables_schema();
        let column_types = sys_tables.column_types();
        let ctx = LayoutCtx {
            column_types: &column_types,
            table_id: SYS_TABLES_ID,
        };
        let pk = encode_int64_pk(SYS_TABLES_ID.0 as i64).unwrap();
        let bad_row = vec![
            Value::Int64(SYS_TABLES_ID.0 as i64),
            Value::Varchar(sys_tables.name.clone()),
            Value::Bytes(wrong.serialize_to_blob().unwrap()),
        ];
        RowLayout.put_row(&engine, ctx, &pk, &bad_row).unwrap();

        let err = load_system_tables(&engine).expect_err("drift must be caught");
        assert!(matches!(err, Error::CatalogDrift(_)));
    }

    /// A column-type change in a stored system schema is also caught.
    #[test]
    fn drift_detected_when_column_type_changes() {
        let (engine, _dir) = fresh_engine();
        initialize_system_tables(&engine).unwrap();

        let mut tampered = sys_columns_schema();
        // Change one column's nullability — different from the hardcoded form.
        tampered.columns[0].nullable = !tampered.columns[0].nullable;

        let sys_tables = sys_tables_schema();
        let column_types = sys_tables.column_types();
        let ctx = LayoutCtx {
            column_types: &column_types,
            table_id: SYS_TABLES_ID,
        };
        let pk = encode_int64_pk(SYS_COLUMNS_ID.0 as i64).unwrap();
        let bad_row = vec![
            Value::Int64(SYS_COLUMNS_ID.0 as i64),
            Value::Varchar("__sys_columns".to_string()),
            Value::Bytes(tampered.serialize_to_blob().unwrap()),
        ];
        RowLayout.put_row(&engine, ctx, &pk, &bad_row).unwrap();

        let err = load_system_tables(&engine).expect_err("drift must be caught");
        assert!(matches!(err, Error::CatalogDrift(ref msg) if msg.contains("__sys_columns")));
    }

    /// If a system table's row is missing from __sys_tables, load must error
    /// with a CatalogDrift mentioning the missing table — not silently
    /// produce a partial catalog.
    #[test]
    fn drift_detected_when_system_row_missing() {
        let (engine, _dir) = fresh_engine();
        initialize_system_tables(&engine).unwrap();

        // Delete the __sys_indexes self-row.
        let sys_tables = sys_tables_schema();
        let column_types = sys_tables.column_types();
        let ctx = LayoutCtx {
            column_types: &column_types,
            table_id: SYS_TABLES_ID,
        };
        let pk = encode_int64_pk(SYS_INDEXES_ID.0 as i64).unwrap();
        RowLayout.delete_row(&engine, ctx, &pk).unwrap();

        let err = load_system_tables(&engine).expect_err("missing system table must be caught");
        assert!(matches!(err, Error::CatalogDrift(ref m) if m.contains("__sys_indexes")));
    }

    // ---- end-to-end -------------------------------------------------------

    /// The full bootstrap loop: init populates, load reads back, every
    /// hardcoded schema matches byte-for-byte. This is the "if this passes,
    /// the catalog is healthy" canary test.
    #[test]
    fn end_to_end_init_then_load_roundtrip() {
        let (engine, _dir) = fresh_engine();
        assert!(!is_initialized(&engine).unwrap());

        initialize_system_tables(&engine).unwrap();
        assert!(is_initialized(&engine).unwrap());

        let schemas = load_system_tables(&engine).unwrap();
        for hardcoded in all_system_schemas() {
            let stored = schemas
                .get(&hardcoded.name)
                .unwrap_or_else(|| panic!("missing {}", hardcoded.name));
            assert_eq!(stored.as_ref(), &hardcoded);
        }
    }
}
