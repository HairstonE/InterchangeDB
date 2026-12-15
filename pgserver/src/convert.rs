//! Pure mappings from engine results and errors to wire values: column type to
//! type OID, value to text, error to SQLSTATE, statement to command tag.

use interchangedb::types::{civil, ColumnType, Value};
use interchangedb::Error;
use pgwire::api::Type;
use sqlparser::ast::Statement;

/// The Postgres type for an engine column type. The OIDs are int4 23, int8 20,
/// varchar 1043, bpchar 1042, bool 16, numeric 1700, timestamp 1114, date 1082
/// and bytea 17.
pub fn wire_type(column_type: &ColumnType) -> Type {
    match column_type {
        ColumnType::Int32 => Type::INT4,
        ColumnType::Int64 => Type::INT8,
        ColumnType::Varchar(_) => Type::VARCHAR,
        ColumnType::Char(_) => Type::BPCHAR,
        ColumnType::Boolean => Type::BOOL,
        ColumnType::Decimal { .. } => Type::NUMERIC,
        ColumnType::Timestamp => Type::TIMESTAMP,
        ColumnType::Date => Type::DATE,
        ColumnType::Bytes(_) => Type::BYTEA,
    }
}

/// Postgres `pg_type.typlen` for a column type: the byte width of a fixed-width
/// type, -1 for a variable-width one (checked against Postgres 18).
pub fn type_size(column_type: &ColumnType) -> i16 {
    match column_type {
        ColumnType::Boolean => 1,
        ColumnType::Int32 | ColumnType::Date => 4,
        ColumnType::Int64 | ColumnType::Timestamp => 8,
        ColumnType::Varchar(_)
        | ColumnType::Char(_)
        | ColumnType::Bytes(_)
        | ColumnType::Decimal { .. } => -1,
    }
}

/// Text-format rendering of one value; `None` is SQL NULL.
// NOTE: DB-38 owns exact Postgres formatting. Today a timestamp is the
// engine's microseconds since the epoch as an integer (not `YYYY-MM-DD
// HH:MM:SS`), so a client that parses timestamps will reject it.
pub fn value_text(value: &Value) -> Option<String> {
    Some(match value {
        Value::Null => return None,
        Value::Int32(number) => number.to_string(),
        Value::Int64(number) => number.to_string(),
        Value::Boolean(flag) => if *flag { "t" } else { "f" }.to_string(),
        Value::Varchar(text) | Value::Char(text) => text.clone(),
        Value::Bytes(bytes) => {
            let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
            format!("\\x{hex}")
        }
        Value::Timestamp(microseconds) => microseconds.to_string(),
        Value::Date(days) => {
            let (year, month, day) = civil::ymd_from_days(*days);
            format!("{year:04}-{month:02}-{day:02}")
        }
        Value::Decimal(decimal) => {
            let sign = if decimal.mantissa() < 0 { "-" } else { "" };
            let digits = decimal.mantissa().unsigned_abs().to_string();
            let scale = usize::from(decimal.scale());
            if scale == 0 {
                format!("{sign}{digits}")
            } else if digits.len() <= scale {
                format!("{sign}0.{digits:0>scale$}")
            } else {
                let (whole, fraction) = digits.split_at(digits.len() - scale);
                format!("{sign}{whole}.{fraction}")
            }
        }
    })
}

/// SQLSTATE for an engine error: `42601` syntax, `0A000` feature not
/// supported, `XX000` anything else.
// NOTE: only these three codes exist so far. Finer codes (42P01 undefined
// table, 23505 unique violation) are a later task; clients see `XX000` now.
pub fn sqlstate(error: &Error) -> &'static str {
    match error {
        Error::SqlParse(message) => {
            let message = message.to_ascii_lowercase();
            if message.contains("not supported") || message.contains("unsupported") {
                "0A000"
            } else {
                "42601"
            }
        }
        Error::TxnNotSupported => "0A000",
        _ => "XX000",
    }
}

/// The Postgres command tag name of a statement kind, as Postgres 18 prints it
/// (`START TRANSACTION` stays that, `BEGIN` stays `BEGIN`, a unique index is
/// still `CREATE INDEX`). Row counts are added by the caller.
pub fn command_name(statement: &Statement) -> &'static str {
    match statement {
        Statement::CreateTable(_) => "CREATE TABLE",
        Statement::CreateIndex(_) => "CREATE INDEX",
        Statement::Query(_) => "SELECT",
        Statement::Insert(_) => "INSERT",
        Statement::Update { .. } => "UPDATE",
        Statement::Delete(_) => "DELETE",
        Statement::StartTransaction { begin: true, .. } => "BEGIN",
        Statement::StartTransaction { .. } => "START TRANSACTION",
        Statement::Commit { .. } => "COMMIT",
        Statement::Rollback { .. } => "ROLLBACK",
        Statement::Explain { .. } => "EXPLAIN",
        Statement::Analyze { .. } => "ANALYZE",
        // The engine's binder rejects every other kind before a result exists.
        other => unreachable!("the engine accepted an unsupported statement: {other}"),
    }
}
