//! Pure mappings from engine results and errors to wire values: column type to
//! type OID, value to text, error to SQLSTATE, statement to command tag.

use interchangedb::common::ConstraintRule;
use interchangedb::sql::ir::cast::text_of;
use interchangedb::types::{civil, float8_text, ColumnType, Value};
use interchangedb::Error;
use pgwire::api::Type;
use sqlparser::ast::{ObjectType, SetExpr, Statement};
use sqlparser::dialect::GenericDialect;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Location, Token, Tokenizer};

/// The Postgres type for an engine column type. The OIDs are int4 23, int8 20,
/// varchar 1043, bpchar 1042, bool 16, numeric 1700, timestamp 1114, date 1082,
/// bytea 17 and float8 701.
pub fn wire_type(column_type: &ColumnType) -> Type {
    match column_type {
        ColumnType::Int32 => Type::INT4,
        ColumnType::Int64 => Type::INT8,
        ColumnType::Varchar(_) => Type::VARCHAR,
        ColumnType::Char(_) => Type::BPCHAR,
        ColumnType::Boolean => Type::BOOL,
        ColumnType::Decimal { .. } | ColumnType::Numeric => Type::NUMERIC,
        ColumnType::Timestamp => Type::TIMESTAMP,
        ColumnType::Date => Type::DATE,
        ColumnType::Bytes(_) => Type::BYTEA,
        ColumnType::Float8 => Type::FLOAT8,
    }
}

/// Postgres `pg_type.typlen` for a column type: the byte width of a fixed-width
/// type, -1 for a variable-width one (checked against Postgres 18).
pub fn type_size(column_type: &ColumnType) -> i16 {
    match column_type {
        ColumnType::Boolean => 1,
        ColumnType::Int32 | ColumnType::Date => 4,
        ColumnType::Int64 | ColumnType::Timestamp | ColumnType::Float8 => 8,
        ColumnType::Varchar(_)
        | ColumnType::Char(_)
        | ColumnType::Bytes(_)
        | ColumnType::Decimal { .. }
        | ColumnType::Numeric => -1,
    }
}

/// Text-format rendering of one value of a `column_type` column; `None` is
/// SQL NULL. A timestamp is Postgres' `YYYY-MM-DD HH:MM:SS[.ffffff]` (the
/// engine's `::text`), and a `char(n)` value is padded with spaces to `n`
/// characters, as Postgres 18 sends both.
pub fn value_text(value: &Value, column_type: &ColumnType) -> Option<String> {
    Some(match value {
        Value::Null => return None,
        Value::Varchar(text) | Value::Char(text) if matches!(column_type, ColumnType::Char(_)) => {
            let ColumnType::Char(length) = column_type else {
                unreachable!("guarded by the match arm")
            };
            format!("{text:<width$}", width = usize::from(*length))
        }
        Value::Int32(number) => number.to_string(),
        Value::Int64(number) => number.to_string(),
        Value::Boolean(flag) => if *flag { "t" } else { "f" }.to_string(),
        Value::Varchar(text) | Value::Char(text) => text.clone(),
        Value::Bytes(bytes) => {
            let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
            format!("\\x{hex}")
        }
        Value::Timestamp(_) => text_of(value).expect("a timestamp has a text form"),
        Value::Date(days) => {
            let (year, month, day) = civil::ymd_from_days(*days);
            format!("{year:04}-{month:02}-{day:02}")
        }
        Value::Float8(float) => float8_text(float.0),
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

/// How the binder starts the message of a missing column, in lower case. The
/// match is on the start because the rest holds names the client wrote:
/// binder.rs:1310, :1945, :1992, :2045 and :2077 write "column '<name>' not
/// found ..."; :475 writes "unknown column `<name>` in CREATE INDEX ...";
/// :552 writes "PRIMARY KEY references unknown column '<name>'".
const COLUMN_MISSING_PREFIXES: [&str; 3] = [
    "column '",
    "unknown column `",
    "primary key references unknown column '",
];

/// SQLSTATE for an error the engine returned for a statement that parsed.
/// A parse failure is not routed here: the handler gives it `42601` itself,
/// because the parser's message text may contain any word.
///
/// The kinds that exist as enum variants are matched on the variant. The
/// engine's binder reports "not supported" and "column not found" as
/// `Error::SqlParse` text, which has no kind, so those two are matched on the
/// text (see the NOTE in the body).
// NOTE: text matches kept, each because the engine has no variant for it:
// `42703` from the message start (`COLUMN_MISSING_PREFIXES`), `0A000` from
// "not supported" / "unsupported" anywhere in the message (the binder's
// refusals do not share one start; a refusal that quotes the client's text
// is still a refusal). A non-refusal `SqlParse` that quotes a client string
// holding those words would read as `0A000`: no such binder error is known.
// Any other `SqlParse` from the binder is `XX000`.
pub fn sqlstate(error: &Error) -> &'static str {
    match error {
        Error::TableNotFound { .. } => "42P01",
        Error::WriteConflict { .. } => "40001",
        Error::DuplicateKey { .. } | Error::UniqueViolation { .. } => "23505",
        Error::TxnNotSupported => "0A000",
        Error::ConstraintViolation {
            rule: ConstraintRule::NotNull | ConstraintRule::PkNotNull,
            ..
        } => "23502",
        Error::SqlParse(message) => {
            let message = message.to_ascii_lowercase();
            // The column check goes first: a missing column may be named
            // `unsupported`, and its message then holds that word.
            if COLUMN_MISSING_PREFIXES
                .iter()
                .any(|prefix| message.starts_with(prefix))
            {
                "42703"
            } else if message.contains("not supported") || message.contains("unsupported") {
                "0A000"
            } else {
                "XX000"
            }
        }
        _ => "XX000",
    }
}

/// The `atttypmod` Postgres sends for a column type: `varchar(n)` and
/// `char(n)` are `n + 4`, `numeric(p, s)` is `((p << 16) | s) + 4`, and every
/// other type has none (-1). Checked against Postgres 18.
// NOTE: the engine's result schema does not say whether a column is a plain
// column reference or an expression. Postgres sends -1 for an expression
// (`v || 'x'`, `d + 1`); this sends the modifier the schema carries.
pub fn type_modifier(column_type: &ColumnType) -> i32 {
    match column_type {
        ColumnType::Varchar(length) | ColumnType::Char(length) => i32::from(*length) + 4,
        ColumnType::Decimal { precision, scale } => {
            ((i32::from(*precision) << 16) | i32::from(*scale)) + 4
        }
        _ => -1,
    }
}

/// The transaction commands that Postgres treats as plain, so that the handler
/// may answer them itself (a warning when they do not fit the state).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TransactionCommand {
    Begin,
    End,
}

/// `Some` only for BEGIN / START TRANSACTION without modes and for COMMIT,
/// END, ROLLBACK and ABORT without `AND CHAIN` or `TO SAVEPOINT`. Every other
/// variant is the engine's to answer (it refuses what it does not build).
pub fn transaction_command(statement: &Statement) -> Option<TransactionCommand> {
    match statement {
        Statement::StartTransaction {
            modes, modifier, ..
        } if modes.is_empty() && modifier.is_none() => Some(TransactionCommand::Begin),
        Statement::Commit {
            chain: false,
            end: _,
            modifier: None,
        }
        | Statement::Rollback {
            chain: false,
            savepoint: None,
        } => Some(TransactionCommand::End),
        _ => None,
    }
}

/// The Postgres command tag name of a statement kind, as Postgres 18 prints it
/// (`START TRANSACTION` stays that, `BEGIN` stays `BEGIN`, a unique index is
/// still `CREATE INDEX`). Row counts are added by the caller.
pub fn command_name(statement: &Statement) -> &'static str {
    match statement {
        Statement::CreateTable(_) => "CREATE TABLE",
        Statement::CreateIndex(_) => "CREATE INDEX",
        // `WITH ... INSERT` is a query around an INSERT.
        Statement::Query(query) if matches!(*query.body, SetExpr::Insert(_)) => "INSERT",
        // `WITH ... UPDATE` likewise (DB-30).
        Statement::Query(query) if matches!(*query.body, SetExpr::Update(_)) => "UPDATE",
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
        // Postgres sends `CREATE VIEW` also for CREATE OR REPLACE VIEW.
        Statement::CreateView { .. } => "CREATE VIEW",
        Statement::Drop {
            object_type: ObjectType::View,
            ..
        } => "DROP VIEW",
        // The binder accepts only DROP TABLE and DROP VIEW; every other DROP
        // kind is refused.
        Statement::Drop { .. } => "DROP TABLE",
        Statement::Truncate { .. } => "TRUNCATE TABLE",
        // The binder refuses every other kind, so no result reaches here for
        // one; the tag is still total so that client input can never panic.
        _ => "OK",
    }
}

/// Cut a message into the client's own text of each statement and parse each
/// one, before anything runs. The slices end at the top-level semicolons (the
/// tokenizer decides what is one: not a semicolon inside a string, a quoted
/// name or a comment) and keep their closing semicolon, which `COPY .. FROM
/// STDIN;` needs. Empty segments (stray semicolons, comments only) are dropped.
///
/// Each slice is parsed alone and must be exactly one statement: the parser's
/// own message loop stops silently at an `END` keyword that follows a
/// statement (`COMMIT END` parses as COMMIT and the rest is dropped), so
/// nothing but whitespace and one closing semicolon may follow the statement.
/// `Err` is the 42601 message: a tokenizer or parser error, or the first
/// token left over.
pub fn parse_message(sql: &str) -> Result<Vec<(&str, Statement)>, String> {
    split_statements(sql)?
        .into_iter()
        .map(|slice| parse_one_statement(slice).map(|statement| (slice, statement)))
        .collect()
}

fn split_statements(sql: &str) -> Result<Vec<&str>, String> {
    let tokens = Tokenizer::new(&GenericDialect {}, sql)
        .tokenize_with_location()
        .map_err(|error| error.to_string())?;
    // Byte offset where each line starts. The tokenizer counts a line per '\n'.
    let mut line_starts = vec![0usize];
    line_starts.extend(sql.match_indices('\n').map(|(at, _)| at + 1));
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut has_content = false;
    for token in &tokens {
        if token.token != Token::SemiColon {
            has_content |= !matches!(token.token, Token::Whitespace(_) | Token::EOF);
            continue;
        }
        // Columns count characters, not bytes.
        let end = byte_offset(sql, &line_starts, &token.span.start)
            .ok_or("could not locate the end of a statement")?;
        if has_content {
            // A semicolon is one byte.
            parts.push(&sql[start..=end]);
        }
        start = end + 1;
        has_content = false;
    }
    if has_content {
        parts.push(&sql[start..]);
    }
    Ok(parts)
}

fn byte_offset(sql: &str, line_starts: &[usize], location: &Location) -> Option<usize> {
    let line = usize::try_from(location.line).ok()?.checked_sub(1)?;
    let column = usize::try_from(location.column).ok()?.checked_sub(1)?;
    let line_start = *line_starts.get(line)?;
    let (offset, _) = sql[line_start..].char_indices().nth(column)?;
    Some(line_start + offset)
}

fn parse_one_statement(slice: &str) -> Result<Statement, String> {
    let dialect = GenericDialect {};
    let tokens = Tokenizer::new(&dialect, slice)
        .tokenize()
        .map_err(|error| error.to_string())?;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(interchangedb::sql::frontend::RECURSION_LIMIT)
        .with_tokens(tokens);
    let statement = parser
        .parse_statement()
        .map_err(|error| error.to_string())?;
    let mut semicolon_seen = false;
    // `next_token` skips whitespace and returns EOF forever at the end.
    loop {
        match parser.next_token().token {
            Token::EOF => return Ok(statement),
            Token::SemiColon if !semicolon_seen => semicolon_seen = true,
            other => return Err(format!("syntax error at or near \"{other}\"")),
        }
    }
}
