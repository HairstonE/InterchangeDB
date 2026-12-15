//! `CAST(expr AS type)` / `expr::type` between the column types.
//!
//! One implementation, called from `Expression::Cast`'s compiled closure, so
//! every execution model gets identical results. Rules follow Postgres 16
//! explicit casts; each pair is documented on `cast_value`.
//!
//! ## Errors
//!
//! Compiled expression closures are infallible (`-> Value`), so a failing
//! cast (overflow, bad text) records its error in a thread-local cell and the
//! closure yields NULL. Each model's `execute` takes the cell after the
//! statement's operators finish and returns the error, so a fault is
//! never a silent wrong value. Statements run on one thread, so a thread-local
//! cell sees exactly the faults of the statement being executed.
//!
//! ## Decimal scale
//!
//! `Decimal` is `i64` mantissa + scale, and a column type fixes both scale and
//! precision. A cast to `DECIMAL(p, s)` rescales to exactly `s` (rounding half
//! away from zero when digits are dropped, as Postgres does) and errors when
//! the result needs more than `p` digits. Bare `DECIMAL` is `DECIMAL(18, 0)`
//! here (the binder's existing mapping), unlike Postgres' unconstrained numeric.

use std::cell::RefCell;

use serde::{Deserialize, Serialize};

use crate::common::{Error, Result};
use crate::sql::binder::parse_date_literal;
use crate::types::decimal::div_i128_round_half_away;
use crate::types::{ColumnType, Decimal, Value};

const MICROS_PER_DAY: i64 = 86_400_000_000;

/// Most digits a decimal text may carry: keeps the i128 mantissa and every
/// rescale (at most 10^36 apart) clear of overflow.
const DECIMAL_TEXT_DIGITS_MAX: usize = 36;

thread_local! {
    static CAST_FAULT: RefCell<Option<Error>> = const { RefCell::new(None) };
}

/// Record the FIRST cast fault of the running statement (it is the honest cause).
pub(crate) fn record_cast_fault(err: Error) {
    CAST_FAULT.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = Some(err);
        }
    });
}

/// Forget any fault left by an earlier statement on this thread.
pub fn clear_cast_fault() {
    CAST_FAULT.with(|cell| cell.borrow_mut().take());
}

/// Take (and clear) the recorded cast fault, if any.
pub(crate) fn take_cast_fault() -> Option<Error> {
    CAST_FAULT.with(|cell| cell.borrow_mut().take())
}

/// Is a fault recorded and not yet raised? The DML write phases assert it is
/// not: a fault must fail the statement before its first write.
pub(crate) fn cast_fault_pending() -> bool {
    CAST_FAULT.with(|cell| cell.borrow().is_some())
}

/// Where an untyped operand (a quoted literal, or a parameter value) sits, which
/// decides how it takes the type of the operand beside it (`type_untyped`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Context {
    /// An operand of a comparison or an IN list.
    Compare,
    /// An operand of `+ - * /`.
    Arithmetic,
    /// A CASE result or an argument of a function that unifies its argument
    /// types (COALESCE): the value must become exactly the common type.
    Unify,
    /// An INSERT value or an UPDATE SET result, converted to the column type.
    Assign,
}

/// The DB-01b rule for an untyped operand: the ONE place that decides how a
/// quoted literal or a parameter value takes the type `other` of the operand
/// beside it (Postgres resolves an unknown-type literal from its context).
///
/// - Text (a quoted literal, a text parameter) beside a number parses EXACTLY:
///   as `other` when that is an integer type (Postgres: `int4_col = '2147483648'`
///   is `integer out of range`, `= '1.5'` invalid input), and as a numeric with
///   its own digits and scale beside a numeric (`dec_col = '1.004'` is not
///   rounded to the column's scale). A numeric this engine cannot hold exactly
///   is an error that says so, never a rounded value. Beside a boolean, date or
///   timestamp it parses as that type; beside text or bytes it stays text.
/// - A number (a parameter value keeps the type it was given, as a Postgres
///   parameter declared with that type): in a comparison it is narrowed to
///   `other` only when that is exact, else compared as it is (an int8 beyond
///   int4 matches no int4); in arithmetic it keeps its type and the operator
///   promotes (`promote_operands`); in a CASE / COALESCE it must convert
///   exactly to `other`, or it is an error.
/// - Assignment converts to the column type with Postgres assignment rules:
///   numeric to integer rounds, out of range and too many digits are errors.
///   Text into a text column is kept whole (the table refuses one too long,
///   where an explicit cast would cut it).
///
/// NULL stays NULL. A new number type (float, DB-01a) is one more arm per
/// context here.
pub(crate) fn type_untyped(value: Value, other: ColumnType, context: Context) -> Result<Value> {
    let is_text = |ty: &ColumnType| matches!(ty, ColumnType::Varchar(_) | ColumnType::Char(_));
    let is_number = |ty: &ColumnType| {
        matches!(
            ty,
            ColumnType::Int32 | ColumnType::Int64 | ColumnType::Decimal { .. }
        )
    };
    match (value, context) {
        (Value::Null, _) => Ok(Value::Null),
        (Value::Varchar(text) | Value::Char(text), Context::Assign) => match other {
            ColumnType::Char(_) | ColumnType::Varchar(_) => assign_text(text, other),
            ColumnType::Bytes(_) => Ok(Value::Varchar(text)),
            to => cast_value(Value::Varchar(text), &to),
        },
        // Assignment of a typed value: within its type family it converts
        // (numbers round and range-check, a date widens to a timestamp); into
        // text it is written out and must fit (Postgres assignment I/O
        // conversion); any other family is refused now, before any write.
        (value, Context::Assign) => {
            if is_text(&other) {
                return assign_text(text_of(&value)?, other);
            }
            let same_family = match &value {
                Value::Int32(_) | Value::Int64(_) | Value::Decimal(_) => is_number(&other),
                Value::Date(_) | Value::Timestamp(_) => {
                    matches!(other, ColumnType::Date | ColumnType::Timestamp)
                }
                Value::Boolean(_) => other == ColumnType::Boolean,
                Value::Bytes(_) => matches!(other, ColumnType::Bytes(_)),
                _ => false,
            };
            if !same_family {
                return Err(Error::SqlParse(format!(
                    "column is of type {other:?} but expression is of type {:?}",
                    value.type_of()
                )));
            }
            cast_value(value, &other)
        }
        (Value::Varchar(text) | Value::Char(text), _) => match other {
            ColumnType::Decimal { .. } => decimal_from_text_exact(&text),
            ColumnType::Varchar(_) | ColumnType::Char(_) | ColumnType::Bytes(_) => {
                Ok(Value::Varchar(text))
            }
            to => cast_value(Value::Varchar(text), &to),
        },
        (value @ (Value::Int32(_) | Value::Int64(_) | Value::Decimal(_)), context) => match context
        {
            Context::Compare => Ok(value.coerce_exact(&other).unwrap_or(value)),
            Context::Arithmetic => Ok(value),
            Context::Unify => value.coerce_exact(&other).ok_or_else(|| {
                Error::NumericOverflow(format!(
                    "value {value:?} cannot be converted exactly to {other:?}; add a CAST"
                ))
            }),
            Context::Assign => unreachable!("assignment is handled above"),
        },
        // Booleans, dates, timestamps and bytes have a type of their own; the
        // comparison or the table checks it.
        (value, _) => Ok(value),
    }
}

/// Text assigned to a `VARCHAR(n)` / `CHAR(n)` column: kept whole when it fits
/// (lengths in bytes, as `check_value_bounds`), else cut only if everything
/// past the limit is spaces, else an error (Postgres: value too long for type
/// character varying(n)). Never the silent cut of an explicit cast.
fn assign_text(text: String, to: ColumnType) -> Result<Value> {
    let (max, name) = match to {
        ColumnType::Varchar(max) => (max, "character varying"),
        ColumnType::Char(max) => (max, "character"),
        other => unreachable!("assign_text given {other:?}"),
    };
    let limit = usize::from(max);
    let fits = text.len() <= limit;
    let spaces_past_limit = text.is_char_boundary(limit.min(text.len()))
        && text[limit.min(text.len())..].bytes().all(|b| b == b' ');
    if !fits && !spaces_past_limit {
        return Err(Error::SqlParse(format!(
            "value too long for type {name}({max})"
        )));
    }
    let mut text = text;
    text.truncate(limit.min(text.len()));
    Ok(match to {
        ColumnType::Char(_) => Value::Char(text),
        _ => Value::Varchar(text),
    })
}

/// Text as a numeric that keeps every digit written: `'1.004'` is 1.004 at
/// scale 3. Trailing fraction zeros beyond the engine's scale are dropped (the
/// value is unchanged); a value that still needs more than
/// `Decimal::MAX_SCALE` fraction digits or `Decimal::MAX_PRECISION` digits is
/// an error, because the engine's decimal (an i64 mantissa) cannot hold it and
/// rounding would change what is compared or computed.
fn decimal_from_text_exact(text: &str) -> Result<Value> {
    let trimmed = text.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\x0b');
    let too_precise = || {
        Error::NumericOverflow(format!(
            "numeric value \"{trimmed}\" has more digits than this engine's numeric holds \
             exactly ({} digits, {} after the point)",
            Decimal::MAX_PRECISION,
            Decimal::MAX_SCALE
        ))
    };
    // `parse_decimal_text` cuts digits past its cap; a cut is not exact.
    let written_scale = trimmed.split_once('.').map_or(0, |(_, f)| f.len());
    let (mut mantissa, scale) = parse_decimal_text(trimmed)?;
    if usize::from(scale) != written_scale {
        return Err(too_precise());
    }
    let mut scale = scale;
    while scale > Decimal::MAX_SCALE && mantissa % 10 == 0 {
        mantissa /= 10;
        scale -= 1;
    }
    // Check the scale BEFORE constructing: `from_i64_with_scale` asserts it,
    // and client text must never reach an assert.
    if scale > Decimal::MAX_SCALE {
        return Err(too_precise());
    }
    let mantissa = i64::try_from(mantissa).map_err(|_| too_precise())?;
    let decimal = Decimal::from_i64_with_scale(mantissa, scale);
    if decimal.exceeds_precision(Decimal::MAX_PRECISION) {
        return Err(too_precise());
    }
    Ok(Value::Decimal(decimal))
}

/// Can a value of type `from` be cast to `to`? The bind-time gate; mirrors
/// Postgres, which has no boolean<->bigint, boolean<->numeric, or
/// date/timestamp<->number casts. `Bytes` casts only to itself.
pub(crate) fn cast_supported(from: &ColumnType, to: &ColumnType) -> bool {
    use ColumnType::*;
    match (from, to) {
        (Bytes(_), Bytes(_)) => true,
        (Bytes(_), _) | (_, Bytes(_)) => false,
        // Everything has a text form, and text parses to everything.
        (_, Varchar(_) | Char(_)) | (Varchar(_) | Char(_), _) => true,
        (Int32 | Int64 | Decimal { .. }, Int32 | Int64 | Decimal { .. }) => true,
        (Boolean, Boolean | Int32) | (Int32, Boolean) => true,
        (Date | Timestamp, Date | Timestamp) => true,
        _ => false,
    }
}

/// Cast `value` to `to`. NULL casts to NULL. Rules (Postgres 16):
///
/// - Int32/Int64/Decimal among themselves: widening is exact; narrowing to an
///   integer rounds half away from zero and errors when out of range; to
///   `DECIMAL(p, s)` rescales (rounding half away) and errors past `p` digits.
/// - Boolean <-> Int32: `true` is 1, `false` is 0; any nonzero int is `true`.
/// - Anything -> Varchar/Char: its text form (a Char loses its trailing
///   spaces going to Varchar), truncated to the declared length
///   (an explicit cast truncates silently, per Postgres).
/// - Varchar/Char -> a type: surrounding spaces trimmed, then parsed strictly
///   (integers: sign and digits; decimals: sign, digits, one point; booleans:
///   the Postgres spellings; dates: `YYYY-MM-DD`; timestamps:
///   `YYYY-MM-DD[ |T]HH:MM:SS[.ffffff]`).
/// - Date -> Timestamp is midnight; Timestamp -> Date truncates toward the
///   earlier day.
pub(crate) fn cast_value(value: Value, to: &ColumnType) -> Result<Value> {
    if matches!(value, Value::Null) {
        return Ok(Value::Null);
    }
    match (&value, to) {
        (_, ColumnType::Varchar(max) | ColumnType::Char(max)) => {
            let text = text_of(&value)?;
            // Postgres drops the padding of a char(n) cast to text/varchar.
            let text = match (&value, to) {
                (Value::Char(padded), ColumnType::Varchar(_)) => {
                    padded.trim_end_matches(' ').to_string()
                }
                _ => text,
            };
            let text = fit_text(text, *max)?;
            Ok(if matches!(to, ColumnType::Varchar(_)) {
                Value::Varchar(text)
            } else {
                Value::Char(text)
            })
        }
        // ASCII whitespace only, as Postgres: other Unicode spaces are
        // malformed input and must fail the parse.
        (Value::Varchar(text) | Value::Char(text), _) => cast_from_text(
            text.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\x0b'),
            to,
        ),
        (Value::Int32(_) | Value::Int64(_) | Value::Decimal(_), _) => cast_from_numeric(&value, to),
        (Value::Boolean(b), ColumnType::Boolean) => Ok(Value::Boolean(*b)),
        (Value::Boolean(b), ColumnType::Int32) => Ok(Value::Int32(i32::from(*b))),
        (Value::Date(days), ColumnType::Date) => Ok(Value::Date(*days)),
        (Value::Date(days), ColumnType::Timestamp) => i64::from(*days)
            .checked_mul(MICROS_PER_DAY)
            .map(Value::Timestamp)
            .ok_or_else(|| Error::NumericOverflow("timestamp out of range".into())),
        (Value::Timestamp(micros), ColumnType::Timestamp) => Ok(Value::Timestamp(*micros)),
        (Value::Timestamp(micros), ColumnType::Date) => {
            let days = i32::try_from(micros.div_euclid(MICROS_PER_DAY))
                .map_err(|_| Error::NumericOverflow("date out of range".into()))?;
            Ok(Value::Date(days))
        }
        (Value::Bytes(bytes), ColumnType::Bytes(_)) => Ok(Value::Bytes(bytes.clone())),
        _ => Err(Error::SqlParse(format!(
            "cannot cast {:?} to {:?}",
            value.type_of(),
            to
        ))),
    }
}

/// Fit `text` to a declared length of `max` BYTES, the unit `check_value_bounds`
/// uses for the column check, cutting at a character boundary so the result
/// always passes that check.
/// NOTE: Postgres counts characters, so `CAST('éz' AS VARCHAR(1))` is `é` there
/// and the empty string here; staying byte-consistent keeps a cast result storable.
/// `u16::MAX` is what TEXT and bare VARCHAR map to (no length written), so it is
/// an error, never a silent cut (an explicit `VARCHAR(65535)` is refused alike).
fn fit_text(mut text: String, max: u16) -> Result<String> {
    let limit = usize::from(max);
    if text.len() <= limit {
        return Ok(text);
    }
    if max == u16::MAX {
        return Err(Error::SqlParse(format!(
            "value too long for type character varying({max}): {} bytes",
            text.len()
        )));
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    Ok(text)
}

/// The text form of a non-text, non-bytes value (Postgres `::text`).
fn text_of(value: &Value) -> Result<String> {
    Ok(match value {
        Value::Varchar(s) | Value::Char(s) => s.clone(),
        Value::Int32(n) => n.to_string(),
        Value::Int64(n) => n.to_string(),
        Value::Decimal(d) => decimal_text(d),
        Value::Boolean(b) => b.to_string(),
        Value::Date(days) => date_text(*days),
        Value::Timestamp(micros) => timestamp_text(*micros),
        other => {
            return Err(Error::SqlParse(format!(
                "cannot cast {:?} to text",
                other.type_of()
            )))
        }
    })
}

fn decimal_text(d: &Decimal) -> String {
    let digits = d.mantissa().unsigned_abs().to_string();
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

fn date_text(days: i32) -> String {
    let (y, m, d) = crate::types::civil::ymd_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

/// `YYYY-MM-DD HH:MM:SS`, plus `.ffffff` with trailing zeros dropped when the
/// microseconds are nonzero (Postgres' output form).
fn timestamp_text(micros: i64) -> String {
    // Days of an i64 microsecond count always fit i32 (|days| < 1.1e8).
    let days = i32::try_from(micros.div_euclid(MICROS_PER_DAY)).expect("i64 micros fit i32 days");
    let of_day = micros.rem_euclid(MICROS_PER_DAY);
    let (secs, frac) = (of_day / 1_000_000, of_day % 1_000_000);
    let mut out = format!(
        "{} {:02}:{:02}:{:02}",
        date_text(days),
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    );
    if frac != 0 {
        out.push_str(format!(".{frac:06}").trim_end_matches('0'));
    }
    out
}

fn syntax_error(type_name: &str, text: &str) -> Error {
    Error::SqlParse(format!(
        "invalid input syntax for type {type_name}: \"{text}\""
    ))
}

/// Parse already-trimmed `text` into the type `to`.
fn cast_from_text(text: &str, to: &ColumnType) -> Result<Value> {
    match to {
        ColumnType::Int32 | ColumnType::Int64 => {
            let name = if matches!(to, ColumnType::Int32) {
                "integer"
            } else {
                "bigint"
            };
            let n: i64 = text.parse().map_err(|e: std::num::ParseIntError| {
                use std::num::IntErrorKind::{NegOverflow, PosOverflow};
                match e.kind() {
                    PosOverflow | NegOverflow => out_of_range(name),
                    _ => syntax_error(name, text),
                }
            })?;
            integer_value(i128::from(n), 0, to)
        }
        ColumnType::Decimal { .. } => {
            let (mantissa, scale) = parse_decimal_text(text)?;
            integer_or_decimal(mantissa, scale, to)
        }
        ColumnType::Boolean => parse_boolean(text).map(Value::Boolean),
        ColumnType::Date => parse_date_literal(text).map(Value::Date),
        ColumnType::Timestamp => parse_timestamp(text),
        other => Err(Error::SqlParse(format!("cannot cast text to {other:?}"))),
    }
}

fn out_of_range(type_name: &str) -> Error {
    Error::NumericOverflow(format!("{type_name} out of range"))
}

/// Sign, digits, at most one point; no exponent. Returns the mantissa and the
/// number of fractional digits it carries.
fn parse_decimal_text(text: &str) -> Result<(i128, u8)> {
    let (negative, body) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let (int_part, frac_part) = body.split_once('.').unwrap_or((body, ""));
    let all_digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if !all_digits(int_part) || !all_digits(frac_part) || int_part.len() + frac_part.len() == 0 {
        return Err(syntax_error("numeric", text));
    }
    // Leading zeros carry no value and must not use up the digit cap.
    let int_part = int_part.trim_start_matches('0');
    if int_part.len() > DECIMAL_TEXT_DIGITS_MAX {
        return Err(Error::NumericOverflow("numeric field overflow".into()));
    }
    // Digits past the cap are cut: the target scale is at most 18, and half-away
    // rounding reads only the first dropped digit, so the result is unchanged.
    let frac_part = &frac_part[..frac_part
        .len()
        .min(DECIMAL_TEXT_DIGITS_MAX - int_part.len())];
    let digits = format!("{int_part}{frac_part}");
    let magnitude: i128 = if digits.is_empty() {
        0 // The text was zeros only.
    } else {
        digits
            .parse()
            .expect("validated digits within 36 places fit i128")
    };
    let scale = u8::try_from(frac_part.len()).expect("at most 36 fractional digits");
    Ok((if negative { -magnitude } else { magnitude }, scale))
}

/// Postgres boolean input: case-insensitive, unique prefixes accepted.
fn parse_boolean(text: &str) -> Result<bool> {
    match text.to_ascii_lowercase().as_str() {
        "t" | "tr" | "tru" | "true" | "y" | "ye" | "yes" | "on" | "1" => Ok(true),
        "f" | "fa" | "fal" | "fals" | "false" | "n" | "no" | "of" | "off" | "0" => Ok(false),
        _ => Err(syntax_error("boolean", text)),
    }
}

/// `YYYY-MM-DD`, optionally followed by ` ` or `T` and `HH:MM:SS[.f{1,6}]`.
/// The date part reuses the binder's strict date parser.
fn parse_timestamp(text: &str) -> Result<Value> {
    let (date_text, time_text) = if text.len() > 10 && text.is_char_boundary(10) {
        (&text[..10], Some(&text[10..]))
    } else {
        (text, None)
    };
    let days = parse_date_literal(date_text)?;
    let micros_of_day = match time_text {
        None => 0,
        Some(rest) => rest
            .strip_prefix([' ', 'T'])
            .and_then(parse_time_of_day)
            .ok_or_else(|| syntax_error("timestamp", text))?,
    };
    Ok(Value::Timestamp(
        i64::from(days) * MICROS_PER_DAY + micros_of_day,
    ))
}

fn parse_time_of_day(time: &str) -> Option<i64> {
    let (clock, fraction) = match time.split_once('.') {
        Some((clock, fraction)) => (clock, fraction),
        None => (time, ""),
    };
    // A present point needs at least one fractional digit.
    let point_without_digits = time.contains('.') && fraction.is_empty();
    let two = |s: &str| -> Option<i64> {
        if s.len() == 2 && s.bytes().all(|b| b.is_ascii_digit()) {
            s.parse().ok()
        } else {
            None
        }
    };
    let clock_bytes = clock.as_bytes();
    let well_formed = clock.len() == 8 && clock_bytes[2] == b':' && clock_bytes[5] == b':';
    let fraction_ok = fraction.len() <= 6
        && fraction.bytes().all(|b| b.is_ascii_digit())
        && !point_without_digits;
    if !well_formed || !fraction_ok {
        return None;
    }
    let (hours, minutes, seconds) = (two(&clock[0..2])?, two(&clock[3..5])?, two(&clock[6..8])?);
    if hours > 23 || minutes > 59 || seconds > 59 {
        return None;
    }
    let micros: i64 = format!("{fraction:0<6}").parse().ok()?;
    Some(((hours * 60 + minutes) * 60 + seconds) * 1_000_000 + micros)
}

fn cast_from_numeric(value: &Value, to: &ColumnType) -> Result<Value> {
    let (mantissa, scale) = match value {
        Value::Int32(n) => (i128::from(*n), 0),
        Value::Int64(n) => (i128::from(*n), 0),
        Value::Decimal(d) => (i128::from(d.mantissa()), d.scale()),
        other => unreachable!("cast_from_numeric given {other:?}"),
    };
    match to {
        ColumnType::Int32 | ColumnType::Int64 | ColumnType::Decimal { .. } => {
            integer_or_decimal(mantissa, scale, to)
        }
        ColumnType::Boolean => match value {
            Value::Int32(n) => Ok(Value::Boolean(*n != 0)),
            _ => Err(Error::SqlParse(format!(
                "cannot cast {:?} to Boolean",
                value.type_of()
            ))),
        },
        other => Err(Error::SqlParse(format!(
            "cannot cast {:?} to {other:?}",
            value.type_of()
        ))),
    }
}

/// `mantissa * 10^-from_scale` rescaled to `to_scale`, rounding half away from
/// zero when digits are dropped. `None` on i128 overflow.
fn rescale(mantissa: i128, from_scale: u8, to_scale: u8) -> Option<i128> {
    if to_scale >= from_scale {
        mantissa.checked_mul(10i128.pow(u32::from(to_scale - from_scale)))
    } else {
        Some(div_i128_round_half_away(
            mantissa,
            10i128.pow(u32::from(from_scale - to_scale)),
        ))
    }
}

/// Finish a numeric cast into Int32, Int64, or `DECIMAL(p, s)`.
fn integer_or_decimal(mantissa: i128, scale: u8, to: &ColumnType) -> Result<Value> {
    match to {
        ColumnType::Int32 | ColumnType::Int64 => integer_value(mantissa, scale, to),
        ColumnType::Decimal {
            precision,
            scale: to_scale,
        } => {
            let overflow = || Error::NumericOverflow("numeric field overflow".into());
            let rescaled = rescale(mantissa, scale, *to_scale).ok_or_else(overflow)?;
            let mantissa = i64::try_from(rescaled).map_err(|_| overflow())?;
            let decimal = Decimal::from_i64_with_scale(mantissa, *to_scale);
            if decimal.exceeds_precision(*precision) {
                return Err(overflow());
            }
            Ok(Value::Decimal(decimal))
        }
        other => unreachable!("integer_or_decimal given {other:?}"),
    }
}

fn integer_value(mantissa: i128, scale: u8, to: &ColumnType) -> Result<Value> {
    let whole = rescale(mantissa, scale, 0).ok_or_else(|| out_of_range("bigint"))?;
    match to {
        ColumnType::Int32 => i32::try_from(whole)
            .map(Value::Int32)
            .map_err(|_| out_of_range("integer")),
        ColumnType::Int64 => i64::try_from(whole)
            .map(Value::Int64)
            .map_err(|_| out_of_range("bigint")),
        other => unreachable!("integer_value given {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEC_10_2: ColumnType = ColumnType::Decimal {
        precision: 10,
        scale: 2,
    };

    fn dec(mantissa: i64, scale: u8) -> Value {
        Value::Decimal(Decimal::from_i64_with_scale(mantissa, scale))
    }

    fn text(s: &str) -> Value {
        Value::Varchar(s.into())
    }

    #[test]
    fn integer_limits() {
        let int = ColumnType::Int32;
        assert_eq!(
            cast_value(Value::Int64(i32::MAX as i64), &int).unwrap(),
            Value::Int32(i32::MAX)
        );
        assert_eq!(
            cast_value(Value::Int64(i32::MIN as i64), &int).unwrap(),
            Value::Int32(i32::MIN)
        );
        assert!(cast_value(Value::Int64(i32::MAX as i64 + 1), &int).is_err());
        assert!(cast_value(Value::Int64(i32::MIN as i64 - 1), &int).is_err());
        assert_eq!(
            cast_value(text("2147483647"), &int).unwrap(),
            Value::Int32(i32::MAX)
        );
        assert!(cast_value(text("2147483648"), &int).is_err());
        let big = ColumnType::Int64;
        assert_eq!(
            cast_value(text("9223372036854775807"), &big).unwrap(),
            Value::Int64(i64::MAX)
        );
        assert_eq!(
            cast_value(text("-9223372036854775808"), &big).unwrap(),
            Value::Int64(i64::MIN)
        );
        assert!(cast_value(text("9223372036854775808"), &big).is_err());
        // Decimal -> Int64 at the limit: i64::MAX is exact at scale 0, and 0.5 of
        // it cannot be reached through an i64 mantissa, so only range errors via text.
        assert_eq!(
            cast_value(dec(i64::MAX, 0), &big).unwrap(),
            Value::Int64(i64::MAX)
        );
        assert!(cast_value(dec(i64::MAX, 0), &int).is_err());
    }

    #[test]
    fn decimal_to_integer_rounds_half_away_from_zero() {
        let int = ColumnType::Int32;
        for (mantissa, scale, expected) in [
            (5, 1, 1),
            (-5, 1, -1),
            (15, 1, 2),
            (-15, 1, -2),
            (25, 1, 3),
            (-25, 1, -3),
            (4, 1, 0),
            (-4, 1, 0),
            (149, 2, 1),
            (150, 2, 2),
            (-150, 2, -2),
        ] {
            assert_eq!(
                cast_value(dec(mantissa, scale), &int).unwrap(),
                Value::Int32(expected),
                "{mantissa} at scale {scale}"
            );
        }
    }

    #[test]
    fn decimal_rescale_rounds_and_checks_precision() {
        assert_eq!(cast_value(dec(1235, 3), &DEC_10_2).unwrap(), dec(124, 2));
        assert_eq!(cast_value(dec(-1235, 3), &DEC_10_2).unwrap(), dec(-124, 2));
        assert_eq!(cast_value(dec(1234, 3), &DEC_10_2).unwrap(), dec(123, 2));
        assert_eq!(cast_value(Value::Int32(7), &DEC_10_2).unwrap(), dec(700, 2));
        // 10 digits allowed, 11 not.
        assert_eq!(
            cast_value(Value::Int64(99_999_999), &DEC_10_2).unwrap(),
            dec(9_999_999_900, 2)
        );
        assert!(cast_value(Value::Int64(100_000_000), &DEC_10_2).is_err());
        // i64 mantissa overflow on widening is an error, not a wrap.
        assert!(cast_value(Value::Int64(i64::MAX), &DEC_10_2).is_err());
    }

    #[test]
    fn text_to_number_trims_and_rejects_garbage() {
        assert_eq!(
            cast_value(text("  42 "), &ColumnType::Int32).unwrap(),
            Value::Int32(42)
        );
        assert_eq!(
            cast_value(text("+7"), &ColumnType::Int32).unwrap(),
            Value::Int32(7)
        );
        for bad in ["abc", "", "1.5", "--1", "1 2", "0x10"] {
            assert!(
                cast_value(text(bad), &ColumnType::Int32).is_err(),
                "{bad:?}"
            );
        }
        assert_eq!(
            cast_value(text(" -1.005 "), &DEC_10_2).unwrap(),
            dec(-101, 2)
        );
        assert_eq!(cast_value(text(".5"), &DEC_10_2).unwrap(), dec(50, 2));
        for bad in ["", ".", "-", "1.2.3", "1e3", "a"] {
            assert!(cast_value(text(bad), &DEC_10_2).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn boolean_spellings() {
        for yes in ["true", "TRUE", " t ", "yes", "on", "1", "y"] {
            assert_eq!(
                cast_value(text(yes), &ColumnType::Boolean).unwrap(),
                Value::Boolean(true),
                "{yes}"
            );
        }
        for no in ["false", "F", "no", "off", "of", "0", "n"] {
            assert_eq!(
                cast_value(text(no), &ColumnType::Boolean).unwrap(),
                Value::Boolean(false),
                "{no}"
            );
        }
        for bad in ["o", "2", "", "truee"] {
            assert!(
                cast_value(text(bad), &ColumnType::Boolean).is_err(),
                "{bad:?}"
            );
        }
        assert_eq!(
            cast_value(Value::Int32(-3), &ColumnType::Boolean).unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            cast_value(Value::Int32(0), &ColumnType::Boolean).unwrap(),
            Value::Boolean(false)
        );
        assert_eq!(
            cast_value(Value::Boolean(true), &ColumnType::Int32).unwrap(),
            Value::Int32(1)
        );
    }

    #[test]
    fn date_and_timestamp() {
        let ts = ColumnType::Timestamp;
        assert_eq!(
            cast_value(Value::Date(1), &ts).unwrap(),
            Value::Timestamp(MICROS_PER_DAY)
        );
        assert_eq!(
            cast_value(Value::Timestamp(MICROS_PER_DAY + 5), &ColumnType::Date).unwrap(),
            Value::Date(1)
        );
        // Truncation goes to the earlier day for pre-epoch instants.
        assert_eq!(
            cast_value(Value::Timestamp(-1), &ColumnType::Date).unwrap(),
            Value::Date(-1)
        );
        assert!(cast_value(Value::Date(i32::MAX), &ts).is_err());
        assert_eq!(
            cast_value(text("1970-01-02 01:02:03.5"), &ts).unwrap(),
            Value::Timestamp(MICROS_PER_DAY + 3_723_500_000)
        );
        assert_eq!(
            cast_value(text("1970-01-02"), &ts).unwrap(),
            Value::Timestamp(MICROS_PER_DAY)
        );
        for bad in [
            "1970-01-02 25:00:00",
            "1970-01-02x",
            "1970-01-02 1:02:03",
            "1970-02-30",
        ] {
            assert!(cast_value(text(bad), &ts).is_err(), "{bad:?}");
        }
        assert_eq!(
            cast_value(
                Value::Timestamp(MICROS_PER_DAY + 3_723_500_000),
                &ColumnType::Varchar(40)
            )
            .unwrap(),
            text("1970-01-02 01:02:03.5")
        );
        assert_eq!(
            cast_value(Value::Date(0), &ColumnType::Char(10)).unwrap(),
            Value::Char("1970-01-01".into())
        );
    }

    #[test]
    fn text_targets_truncate_and_null_passes() {
        assert_eq!(
            cast_value(Value::Int32(12345), &ColumnType::Varchar(3)).unwrap(),
            text("123")
        );
        assert_eq!(
            cast_value(dec(-5, 2), &ColumnType::Varchar(10)).unwrap(),
            text("-0.05")
        );
        assert_eq!(
            cast_value(Value::Boolean(true), &ColumnType::Varchar(10)).unwrap(),
            text("true")
        );
        assert_eq!(
            cast_value(Value::Null, &ColumnType::Date).unwrap(),
            Value::Null
        );
    }

    #[test]
    fn supported_pairs_match_postgres() {
        use ColumnType::*;
        assert!(cast_supported(&Boolean, &Int32));
        assert!(cast_supported(&Int32, &Boolean));
        assert!(!cast_supported(&Boolean, &Int64));
        assert!(!cast_supported(&Boolean, &DEC_10_2));
        assert!(!cast_supported(&Int32, &Date));
        assert!(!cast_supported(&Timestamp, &Int64));
        assert!(!cast_supported(&Date, &Boolean));
        assert!(!cast_supported(&Bytes(4), &Int32));
        assert!(cast_supported(&Date, &Timestamp));
        assert!(cast_supported(&Varchar(3), &Timestamp));
    }

    /// Finding 1: the cut is in bytes at a character boundary, so a cast result
    /// always passes the column's own length check.
    #[test]
    fn varchar_cut_is_bytes_at_a_char_boundary() {
        let cut = |s: &str, n: u16| cast_value(text(s), &ColumnType::Varchar(n)).unwrap();
        assert_eq!(cut("\u{e9}z", 1), text(""));
        assert_eq!(cut("\u{e9}z", 2), text("\u{e9}"));
        assert_eq!(cut("\u{e9}z", 3), text("\u{e9}z"));
        assert_eq!(cut("ab", 1), text("a"));
    }

    /// Finding 4: TEXT / bare VARCHAR (length 65535) never cut silently.
    #[test]
    fn unbounded_text_cast_errors_past_65535() {
        let max = ColumnType::Varchar(u16::MAX);
        let fits = "a".repeat(usize::from(u16::MAX));
        assert_eq!(cast_value(text(&fits), &max).unwrap(), text(&fits));
        let err = cast_value(text(&format!("{fits}a")), &max).unwrap_err();
        assert!(err.to_string().contains("value too long"), "{err}");
    }

    /// Finding 5: extra fraction digits round (half away from zero), not overflow.
    #[test]
    fn long_decimal_text_rounds_to_target_scale() {
        let long = |s: &str| cast_value(text(s), &DEC_10_2).unwrap();
        assert_eq!(long("1.2500000000000000000000000000000000000"), dec(125, 2));
        assert_eq!(
            long("-1.2550000000000000000000000000000000000"),
            dec(-126, 2)
        );
        assert!(cast_value(text(&"9".repeat(37)), &DEC_10_2).is_err());
    }
}
