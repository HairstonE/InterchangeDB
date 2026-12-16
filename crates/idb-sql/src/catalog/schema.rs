//! Table, column, and index metadata.
//!
//! Phase 9 Task 9.4 (this commit) defines the data shapes; Phase 9.6's
//! Catalog instantiates and persists them via the system tables defined
//! in Phase 9.5.

use serde::{Deserialize, Serialize};

use crate::catalog::TableId;
use crate::common::ids::IndexBackend;
use crate::common::{Error, Result};
use crate::types::{ColumnType, Value};

/// Stored as the `default` of a TIMESTAMP column declared `DEFAULT now()`: the
/// binder turns it into a `now()` call for each INSERT that omits the column
/// (the default is read when the row is inserted, not when the table is made).
/// `i64::MIN` is not a timestamp any statement can produce.
pub const DEFAULT_NOW_MICROS: i64 = i64::MIN;

/// Stored, as `Value::Timestamp`, as the `default` of an INT column declared
/// `DEFAULT EXTRACT(EPOCH FROM now())::int`: the binder turns it into that
/// expression for each INSERT that omits the column. A literal default of an
/// INT column is an `Int32`, so it cannot be this value.
pub const DEFAULT_EPOCH_NOW: i64 = i64::MIN + 1;

/// Name of the hidden row-number key of a table that declares no PRIMARY KEY.
/// The `?` makes it a name no unquoted identifier can have, and CREATE TABLE
/// refuses a user column of this name. The column is always the LAST one, so
/// every visible column keeps its position.
pub const HIDDEN_ROW_ID: &str = "?row_id";

// NOTE: like `DEFAULT_NOW_MICROS`, these are in-band markers in
// `ColumnDef.default` (a real "default kind" field would touch the 160
// `ColumnDef` literals). `Value::Int64(NEXT_VALUE_DEFAULT)` means "the next
// value of this column's counter" (SERIAL, IDENTITY BY DEFAULT, the hidden
// key); `ALWAYS_IDENTITY_DEFAULT` is the same for GENERATED ALWAYS, where a
// user-supplied value is an error. The column type decides Int32 or Int64.
pub const NEXT_VALUE_DEFAULT: i64 = i64::MIN;
pub const ALWAYS_IDENTITY_DEFAULT: i64 = i64::MIN + 1;

impl ColumnDef {
    /// True for the hidden row-number key.
    pub fn is_hidden(&self) -> bool {
        self.name == HIDDEN_ROW_ID
    }

    /// True for a column whose default is a counter value.
    pub fn is_counter(&self) -> bool {
        matches!(
            self.default,
            Some(Value::Int64(NEXT_VALUE_DEFAULT | ALWAYS_IDENTITY_DEFAULT))
        )
    }

    /// True for `GENERATED ALWAYS AS IDENTITY`.
    pub fn is_always_identity(&self) -> bool {
        self.default == Some(Value::Int64(ALWAYS_IDENTITY_DEFAULT))
    }
}

/// A single column's declared metadata.
///
/// Persisted into `__sys_columns` (one row per column per table) — see
/// Phase 9.5. The `default` field carries any column default value declared
/// at `CREATE TABLE` time; `Some(Value::Null)` (default IS NULL) is distinct
/// from `None` (no default declared).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnDef {
    pub name: String,
    pub ty: ColumnType,
    pub nullable: bool,
    pub default: Option<Value>,
}

/// Full table schema: name, table id, columns, and which columns form the PK.
///
/// `primary_key` is a list of column indices into `columns`, in PK order.
/// Composite PKs are supported by construction (TPC-C `ORDER_LINE` uses a
/// 4-column PK; single-column PKs are the common case but not special-cased).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schema {
    pub name: String,
    pub table_id: TableId,
    pub columns: Vec<ColumnDef>,
    pub primary_key: Vec<usize>,
}

/// Index declaration: name, target table, indexed columns, uniqueness,
/// and the per-index storage backend.
///
/// `columns` are positions in the target table's `Schema::columns`. The
/// same column may appear in arbitrarily many secondary indexes; the PK
/// is *not* represented as an `IndexDef` (it's implicit in
/// `Schema::primary_key`, though Phase 12 may materialize a unique PK
/// index — the `Schema` remains the source of truth for "what is the PK").
///
/// `backend` selects which storage engine type holds this index. Each
/// index gets its own engine instance allocated at create time and
/// re-instantiated on reopen. See `IndexBackend`.
///
/// No `id` field — `IndexId` is assigned by `Catalog::create_index` and
/// stored alongside this blob in `__sys_indexes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexDef {
    pub name: String,
    pub table_id: TableId,
    pub columns: Vec<usize>,
    pub unique: bool,
    pub backend: IndexBackend,
}

impl Schema {
    /// Owned `Vec<ColumnType>` with the PK columns' types, in PK order.
    /// Used by `keyenc::encode_key_components` / `decode_key_components`,
    /// which take `&[ColumnType]` and don't know about `Schema`.
    pub fn pk_types(&self) -> Vec<ColumnType> {
        self.primary_key
            .iter()
            .map(|&i| self.columns[i].ty)
            .collect()
    }

    /// Owned `Vec<ColumnType>` with every column's type, in declaration order.
    /// Used by `tuple::encode` / `tuple::decode`.
    pub fn column_types(&self) -> Vec<ColumnType> {
        self.columns.iter().map(|c| c.ty).collect()
    }

    /// Serialize this schema to bytes for storage in `__sys_tables.schema_blob`.
    pub fn serialize_to_blob(&self) -> Result<Vec<u8>> {
        bincode::serialize(self)
            .map_err(|e| Error::StorageCorrupted(format!("Schema::serialize_to_blob: {}", e)))
    }

    /// Inverse of `serialize_to_blob`. Used by `Catalog::open` to load
    /// table schemas back from `__sys_tables`.
    pub fn deserialize_from_blob(bytes: &[u8]) -> Result<Self> {
        bincode::deserialize(bytes)
            .map_err(|e| Error::StorageCorrupted(format!("Schema::deserialize_from_blob: {}", e)))
    }
}

/// A view (DB-22): the text of its query, as the client sent it, and the
/// columns that query had when the view was made. A query that names the view
/// parses and binds `sql` again at that place, as a derived table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewDef {
    pub name: String,
    /// The query after `AS`, byte for byte.
    pub sql: String,
    /// Output columns: names (after the view's own column list) and types.
    pub columns: Vec<ColumnDef>,
    /// The tables and views the query names directly (not through another
    /// view). DROP of one of them is refused while this view exists.
    pub depends_on: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a TPC-C-style WAREHOUSE schema for tests:
    /// (w_id Int32 PK, w_name Varchar(10), w_ytd Decimal(12,2) NOT NULL).
    fn warehouse_schema() -> Schema {
        Schema {
            name: "warehouse".to_string(),
            table_id: TableId(1),
            columns: vec![
                ColumnDef {
                    name: "w_id".to_string(),
                    ty: ColumnType::Int32,
                    nullable: false,
                    default: None,
                },
                ColumnDef {
                    name: "w_name".to_string(),
                    ty: ColumnType::Varchar(10),
                    nullable: true,
                    default: None,
                },
                ColumnDef {
                    name: "w_ytd".to_string(),
                    ty: ColumnType::Decimal {
                        precision: 12,
                        scale: 2,
                    },
                    nullable: false,
                    default: Some(Value::Decimal(crate::types::Decimal::from_i64_with_scale(
                        0, 2,
                    ))),
                },
            ],
            primary_key: vec![0],
        }
    }

    #[test]
    fn schema_roundtrips_through_blob() {
        let schema = warehouse_schema();
        let bytes = schema.serialize_to_blob().unwrap();
        let back = Schema::deserialize_from_blob(&bytes).unwrap();
        assert_eq!(back, schema);
    }

    /// `pk_types` must return PK columns' types in PK order, not schema order.
    /// Build a schema with a composite PK whose declaration order differs
    /// from PK order to make this test meaningful.
    #[test]
    fn pk_types_in_pk_order_not_schema_order() {
        let schema = Schema {
            name: "order_line".to_string(),
            table_id: TableId(7),
            columns: vec![
                // Schema order: a, b, c
                ColumnDef {
                    name: "a".into(),
                    ty: ColumnType::Int32,
                    nullable: false,
                    default: None,
                },
                ColumnDef {
                    name: "b".into(),
                    ty: ColumnType::Varchar(10),
                    nullable: false,
                    default: None,
                },
                ColumnDef {
                    name: "c".into(),
                    ty: ColumnType::Boolean,
                    nullable: false,
                    default: None,
                },
            ],
            // PK order: c, a (skips b; reverses a/c)
            primary_key: vec![2, 0],
        };
        assert_eq!(
            schema.pk_types(),
            vec![ColumnType::Boolean, ColumnType::Int32]
        );
    }

    #[test]
    fn column_types_in_declaration_order() {
        let schema = warehouse_schema();
        assert_eq!(
            schema.column_types(),
            vec![
                ColumnType::Int32,
                ColumnType::Varchar(10),
                ColumnType::Decimal {
                    precision: 12,
                    scale: 2
                },
            ]
        );
    }

    /// `default: None` and `default: Some(Value::Null)` must round-trip
    /// distinguishably — they mean different things ("no default declared"
    /// vs "default IS NULL"). Bincode's Option encoding preserves this.
    #[test]
    fn column_def_default_none_vs_some_null_distinct() {
        let no_default = ColumnDef {
            name: "x".into(),
            ty: ColumnType::Int32,
            nullable: true,
            default: None,
        };
        let null_default = ColumnDef {
            name: "x".into(),
            ty: ColumnType::Int32,
            nullable: true,
            default: Some(Value::Null),
        };
        assert_ne!(no_default, null_default);

        let bytes_a = bincode::serialize(&no_default).unwrap();
        let bytes_b = bincode::serialize(&null_default).unwrap();
        assert_ne!(bytes_a, bytes_b, "encoded forms must differ");

        let back_a: ColumnDef = bincode::deserialize(&bytes_a).unwrap();
        let back_b: ColumnDef = bincode::deserialize(&bytes_b).unwrap();
        assert_eq!(back_a, no_default);
        assert_eq!(back_b, null_default);
    }

    #[test]
    fn index_def_roundtrips_through_bincode() {
        let def = IndexDef {
            name: "customer_by_last_name".to_string(),
            table_id: TableId(3),
            columns: vec![5, 1], // composite (c_last, c_w_id)
            unique: false,
            backend: IndexBackend::BTree,
        };
        let bytes = bincode::serialize(&def).unwrap();
        let back: IndexDef = bincode::deserialize(&bytes).unwrap();
        assert_eq!(back, def);
    }

    #[test]
    fn deserialize_corrupted_bytes_returns_storage_corrupted() {
        // Random bytes that aren't a valid bincode-encoded Schema.
        let garbage = vec![0xFF; 16];
        let err = Schema::deserialize_from_blob(&garbage)
            .expect_err("garbage bytes should not deserialize");
        assert!(matches!(err, Error::StorageCorrupted(_)));
    }

    #[test]
    fn empty_pk_is_constructible_at_type_level() {
        // Schema struct itself doesn't enforce "PK required" — that's
        // Catalog::create_table's job. The struct must allow constructing
        // an empty-PK Schema so tests can exercise rejection logic later.
        let schema = Schema {
            name: "tmp".into(),
            table_id: TableId(99),
            columns: vec![],
            primary_key: vec![],
        };
        assert!(schema.pk_types().is_empty());
        assert!(schema.column_types().is_empty());
        // And it round-trips fine.
        let bytes = schema.serialize_to_blob().unwrap();
        let back = Schema::deserialize_from_blob(&bytes).unwrap();
        assert_eq!(back, schema);
    }
}
