//! Column types and runtime values.
//!
//! Phase 9 Task 9.1 fleshes out methods (matches, type_of, decimal arithmetic,
//! serde derives). Task 9.0 only needs the enum *shapes* to compile and to
//! pattern-match against in keyenc.

use serde::{Deserialize, Serialize};

use crate::types::Decimal;

/// SQL column type. Determines storage representation and value compatibility.
///
/// `Copy` because every variant is small (≤ 4 bytes of data); cheap-to-copy
/// avoids `Clone` calls in the catalog and constraint layers that thread
/// schemas through query execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ColumnType {
    Int32,
    Int64,
    Varchar(u16),
    Char(u16),
    Bytes(u16),
    Decimal {
        precision: u8,
        scale: u8,
    },
    Timestamp,
    Boolean,
    // NOTE (serde): `Date` is appended so bincode's variant discriminants for
    // the pre-existing variants stay stable — old persisted catalogs still
    // decode. Every new variant here MUST go last for the same reason.
    Date,
    /// IEEE 754 binary64, Postgres `double precision` (DB-01a). Appended last
    /// for the serde rule above.
    Float8,
    /// Postgres' unconstrained `numeric` (a bare `NUMERIC`, DB-04): a
    /// `Value::Decimal` of any scale, each value keeping the scale it was
    /// given (1.50 stays 1.50). The digit limit is `Decimal`'s (an i64
    /// mantissa, scale at most `Decimal::MAX_SCALE`). Appended last for the
    /// serde rule above.
    Numeric,
}

/// A runtime value, tagged with its type. `Null` is its own variant rather
/// than wrapping every other variant in `Option` — keeps `Vec<Value>` flat
/// (one layer of nullability) instead of `Vec<Option<Value>>`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Value {
    Int32(i32),
    Int64(i64),
    Varchar(String),
    Char(String),
    Bytes(Vec<u8>),
    Decimal(Decimal),
    Timestamp(i64), // microseconds since Unix epoch
    Boolean(bool),
    Null,
    /// A calendar date, stored as days since 1970-01-01 (see `types::civil`).
    /// A dedicated variant (not a reused `Timestamp`) keeps the key encoding
    /// four bytes narrower and the display honest (no midnight-µs suffix).
    //
    // NOTE (serde): appended AFTER `Null` so every pre-existing variant's
    // bincode discriminant is unchanged — old persisted rows still decode.
    // New variants MUST go last here for the same reason.
    Date(i32),
    /// A Postgres `double precision`. Appended last for the serde rule above.
    Float8(Float8),
}

/// An `f64` whose equality and hash follow SQL, as Postgres does for float8:
/// `-0.0` equals `0.0`, and every NaN equals every other NaN. The derived
/// `Eq`/`Hash` of `Value` (GROUP BY, DISTINCT, hash join, IN sets) then agree
/// with `compare_sql`, so no float key needs special handling there.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Float8(pub f64);

impl Float8 {
    /// The one bit pattern for each class of SQL-equal values: `+0.0` for
    /// both zeros, the quiet positive NaN for every NaN.
    pub fn canonical_bits(self) -> u64 {
        if self.0.is_nan() {
            f64::NAN.to_bits() & !(1 << 63)
        } else if self.0 == 0.0 {
            0
        } else {
            self.0.to_bits()
        }
    }

    /// SQL order: numeric order, with NaN above every other value
    /// (including `Infinity`) and equal to itself, as Postgres.
    pub fn sql_cmp(self, other: Float8) -> std::cmp::Ordering {
        match (self.0.is_nan(), other.0.is_nan()) {
            (true, true) => std::cmp::Ordering::Equal,
            (true, false) => std::cmp::Ordering::Greater,
            (false, true) => std::cmp::Ordering::Less,
            (false, false) => self
                .0
                .partial_cmp(&other.0)
                .expect("non-NaN floats are ordered"),
        }
    }
}

impl PartialEq for Float8 {
    fn eq(&self, other: &Self) -> bool {
        self.canonical_bits() == other.canonical_bits()
    }
}

impl Eq for Float8 {}

impl std::hash::Hash for Float8 {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.canonical_bits().hash(state);
    }
}

/// Postgres' text form of a float8 (`float8out` with the default
/// `extra_float_digits = 1`): the shortest digits that read back to the same
/// value, in plain notation when the decimal exponent is in -4..15, else as
/// `d.ddde+XX` with at least two exponent digits. `Infinity`, `-Infinity`,
/// `NaN` and `-0` as Postgres spells them.
pub fn float8_text(x: f64) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    if x == 0.0 {
        return if x.is_sign_negative() { "-0" } else { "0" }.into();
    }
    // Rust's `{:e}` is the shortest round-trip form: `1.2345e17`, `5e-324`.
    let scientific = format!("{:e}", x.abs());
    let (mantissa, exponent) = scientific
        .split_once('e')
        .expect("{:e} always writes an exponent");
    let exponent: i32 = exponent.parse().expect("{:e} exponent is an integer");
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    debug_assert!(!digits.is_empty() && !digits.starts_with('0'));
    let sign = if x < 0.0 { "-" } else { "" };
    if !(-4..15).contains(&exponent) {
        let (first, rest) = digits.split_at(1);
        let point = if rest.is_empty() { "" } else { "." };
        let exponent_sign = if exponent < 0 { '-' } else { '+' };
        return format!(
            "{sign}{first}{point}{rest}e{exponent_sign}{:02}",
            exponent.unsigned_abs()
        );
    }
    let count = digits.len() as i32;
    let body = if exponent < 0 {
        format!("0.{}{digits}", "0".repeat((-exponent - 1) as usize))
    } else if exponent + 1 >= count {
        format!("{digits}{}", "0".repeat((exponent + 1 - count) as usize))
    } else {
        let (whole, fraction) = digits.split_at((exponent + 1) as usize);
        format!("{whole}.{fraction}")
    };
    format!("{sign}{body}")
}

impl Value {
    /// True if this value is shape-compatible with the given column type.
    ///
    /// `Null` matches any column type — null *permission* is the column's
    /// `nullable` flag, checked separately by the constraint layer. `matches`
    /// is purely about runtime variant agreement.
    ///
    /// For `Decimal`, scale must agree (cross-scale values are not comparable);
    /// `Numeric` holds a decimal of any scale.
    /// For `Varchar` / `Char` / `Bytes`, length is *not* checked here — that's
    /// `check_value_bounds`' job.
    pub fn matches(&self, ty: &ColumnType) -> bool {
        match (self, ty) {
            (Value::Null, _) => true,
            (Value::Int32(_), ColumnType::Int32) => true,
            (Value::Int64(_), ColumnType::Int64) => true,
            (Value::Varchar(_), ColumnType::Varchar(_)) => true,
            (Value::Char(_), ColumnType::Char(_)) => true,
            (Value::Bytes(_), ColumnType::Bytes(_)) => true,
            // A declared column stores an i64 mantissa (`Decimal::MAX_COLUMN_PRECISION`).
            (Value::Decimal(d), ColumnType::Decimal { scale, .. }) => {
                d.scale() == *scale && d.mantissa_i64().is_some()
            }
            (Value::Decimal(_), ColumnType::Numeric) => true,
            (Value::Timestamp(_), ColumnType::Timestamp) => true,
            (Value::Boolean(_), ColumnType::Boolean) => true,
            (Value::Date(_), ColumnType::Date) => true,
            (Value::Float8(_), ColumnType::Float8) => true,
            _ => false,
        }
    }

    /// Best-effort `ColumnType` the value inhabits. `Null` returns `None`
    /// (it has no intrinsic type).
    ///
    /// For varlen variants, the returned type's length parameter is the value's
    /// actual byte length, saturated at `u16::MAX`. For `Decimal`, precision is
    /// reported as `Decimal::MAX_COLUMN_PRECISION` since the value alone doesn't carry
    /// the column's declared precision.
    ///
    /// Used primarily for human-readable error messages from the constraint
    /// layer (e.g., "expected Int32, got Varchar(13)").
    pub fn type_of(&self) -> Option<ColumnType> {
        match self {
            Value::Null => None,
            Value::Int32(_) => Some(ColumnType::Int32),
            Value::Int64(_) => Some(ColumnType::Int64),
            Value::Varchar(s) => Some(ColumnType::Varchar(saturating_u16(s.len()))),
            Value::Char(s) => Some(ColumnType::Char(saturating_u16(s.len()))),
            Value::Bytes(b) => Some(ColumnType::Bytes(saturating_u16(b.len()))),
            // A value past what a declared column holds is a bare numeric.
            Value::Decimal(d) if d.mantissa_i64().is_none() => Some(ColumnType::Numeric),
            Value::Decimal(d) => Some(ColumnType::Decimal {
                precision: Decimal::MAX_COLUMN_PRECISION,
                scale: d.scale(),
            }),
            Value::Timestamp(_) => Some(ColumnType::Timestamp),
            Value::Boolean(_) => Some(ColumnType::Boolean),
            Value::Date(_) => Some(ColumnType::Date),
            Value::Float8(_) => Some(ColumnType::Float8),
        }
    }
}

impl Value {
    /// Canonical SQL comparison — THE single source of truth for value
    /// ordering and equality across the engine. `eval_compare` (filter and
    /// join predicates), `Sort`, MIN/MAX aggregation, and join-key matching
    /// all derive from this so every execution strategy stays equivalent.
    ///
    /// Returns `None` when the pair is not comparable under SQL semantics:
    /// either operand is NULL (the comparison is UNKNOWN) or the types are
    /// incompatible (e.g. Int vs Varchar). Callers pick the policy —
    /// predicates treat `None` as UNKNOWN (row dropped); `Sort` asserts
    /// incomparable non-NULL pairs can't happen (single-typed columns).
    ///
    /// Numerics compare by mathematical value across representations:
    /// Int32/Int64 promote to i64; Int↔Decimal and cross-scale Decimals
    /// compare exactly (`compare_decimals`), with no rounding.
    pub fn compare_sql(&self, other: &Value) -> Option<std::cmp::Ordering> {
        match (self, other) {
            (Value::Null, _) | (_, Value::Null) => None,
            (Value::Int32(a), Value::Int32(b)) => Some(a.cmp(b)),
            (Value::Int64(a), Value::Int64(b)) => Some(a.cmp(b)),
            (Value::Int32(a), Value::Int64(b)) => Some((*a as i64).cmp(b)),
            (Value::Int64(a), Value::Int32(b)) => Some(a.cmp(&(*b as i64))),
            (Value::Varchar(a), Value::Varchar(b)) => Some(a.cmp(b)),
            (Value::Char(a), Value::Char(b)) => Some(a.cmp(b)),
            // Char and Varchar are one comparable string domain (values are
            // stored unpadded, so plain string compare is exact). Keeps
            // `WHERE char_col = 'lit'` (literal binds Varchar) meaningful.
            (Value::Varchar(a), Value::Char(b)) => Some(a.cmp(b)),
            (Value::Char(a), Value::Varchar(b)) => Some(a.cmp(b)),
            (Value::Bytes(a), Value::Bytes(b)) => Some(a.cmp(b)),
            (Value::Boolean(a), Value::Boolean(b)) => Some(a.cmp(b)),
            (Value::Timestamp(a), Value::Timestamp(b)) => Some(a.cmp(b)),
            // Date compares only against Date (days since epoch, so numeric
            // order IS calendar order). No implicit Date↔Int/Timestamp
            // coercion — a mismatched pair falls through to `None` (UNKNOWN).
            (Value::Date(a), Value::Date(b)) => Some(a.cmp(b)),
            (Value::Decimal(a), Value::Decimal(b)) => Some(compare_decimals(a, b)),
            (Value::Int32(a), Value::Decimal(d)) => Some(compare_int_decimal(*a as i64, d)),
            (Value::Int64(a), Value::Decimal(d)) => Some(compare_int_decimal(*a, d)),
            (Value::Decimal(d), Value::Int32(b)) => {
                Some(compare_int_decimal(*b as i64, d).reverse())
            }
            (Value::Decimal(d), Value::Int64(b)) => Some(compare_int_decimal(*b, d).reverse()),
            (Value::Float8(a), Value::Float8(b)) => Some(a.sql_cmp(*b)),
            // Postgres compares a float8 with an integer or numeric by
            // converting that side to float8 (`int48` / `numeric` -> float8),
            // so a bigint past 2^53 may equal a float it does not equal
            // exactly. The binder casts the non-float side for every compare
            // it types; these arms serve operands typed only at run time (a
            // subquery result).
            (Value::Float8(a), other) => Some(a.sql_cmp(Float8(other.as_f64()?))),
            (other, Value::Float8(b)) => Some(Float8(other.as_f64()?).sql_cmp(*b)),
            _ => None,
        }
    }

    /// The value as a float8 when it is a number (Postgres' implicit cast of
    /// an integer or numeric to float8: the nearest double), else `None`.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Int32(n) => Some(f64::from(*n)),
            Value::Int64(n) => Some(*n as f64),
            Value::Decimal(d) => Some(decimal_to_f64(d)),
            Value::Float8(f) => Some(f.0),
            _ => None,
        }
    }

    /// Canonical join-key form: two values normalize to the same key IFF
    /// `compare_sql` says they are Equal. Lets `HashJoin`'s hash-table
    /// matching (derived `Hash`/`Eq` on the normalized value) agree exactly
    /// with the predicate-driven strategies — strategy equivalence (E11).
    ///
    /// Int32 widens to Int64; Decimals strip trailing fractional zeros, and
    /// integral Decimals that fit an i64 collapse to Int64 (a wider one equals
    /// no Int64); Char collapses to Varchar (one string domain). All
    /// other variants are already canonical.
    pub fn join_key_normalized(&self) -> Value {
        match self {
            Value::Int32(a) => Value::Int64(*a as i64),
            Value::Char(s) => Value::Varchar(s.clone()),
            Value::Decimal(d) => {
                let mut mantissa = d.mantissa();
                let mut scale = d.scale();
                // Strip trailing zeros: 5.00 → 5, 1.50 → 1.5. Bounded by
                // MAX_SCALE iterations.
                while scale > 0 && mantissa % 10 == 0 {
                    mantissa /= 10;
                    scale -= 1;
                }
                match i64::try_from(mantissa) {
                    Ok(integer) if scale == 0 => Value::Int64(integer),
                    _ => Value::Decimal(
                        Decimal::from_i128_with_scale(mantissa, scale)
                            .expect("stripping zeros keeps a valid decimal valid"),
                    ),
                }
            }
            // NOTE: a float key stays a float: its `Eq`/`Hash` already make
            // -0 = 0 and NaN = NaN. A float never equals an int or numeric
            // key here, so the binder casts the other side of a mixed
            // float comparison to float8 before any hash join sees it.
            Value::Float8(_) => self.clone(),
            other => other.clone(),
        }
    }

    /// Value-preserving conversion to `ty`. `Some` only when the converted
    /// value is mathematically equal to `self` (no truncation, no rounding);
    /// `None` means no value of type `ty` can equal `self` — callers treat
    /// that as "matches nothing" (e.g. an Int64 join key of 5 billion can
    /// never equal any Int32). Used to encode index-probe keys whose source
    /// column type differs from the indexed column's type.
    pub fn coerce_exact(&self, ty: &ColumnType) -> Option<Value> {
        match (self, ty) {
            (Value::Int64(n), ColumnType::Int32) => i32::try_from(*n).ok().map(Value::Int32),
            (Value::Int32(n), ColumnType::Int64) => Some(Value::Int64(*n as i64)),
            (Value::Int32(n), ColumnType::Decimal { scale, .. }) => {
                int_to_decimal_exact(*n as i64, *scale)
            }
            (Value::Int64(n), ColumnType::Decimal { scale, .. }) => {
                int_to_decimal_exact(*n, *scale)
            }
            (Value::Decimal(d), ColumnType::Int32) => {
                decimal_to_int_exact(d).and_then(|n| i32::try_from(n).ok().map(Value::Int32))
            }
            (Value::Decimal(d), ColumnType::Int64) => decimal_to_int_exact(d).map(Value::Int64),
            // An unconstrained numeric holds an integer at scale 0 (DB-04).
            (Value::Int32(n), ColumnType::Numeric) => int_to_decimal_exact(i64::from(*n), 0),
            (Value::Int64(n), ColumnType::Numeric) => int_to_decimal_exact(*n, 0),
            (Value::Decimal(d), ColumnType::Decimal { scale, .. }) if d.scale() != *scale => {
                rescale_decimal_exact(d, *scale)
            }
            // Postgres compares an integer or numeric with a float8 by
            // converting it to float8, so that conversion is the probe key.
            (Value::Int32(_) | Value::Int64(_) | Value::Decimal(_), ColumnType::Float8) => {
                self.as_f64().map(|f| Value::Float8(Float8(f)))
            }
            (Value::Float8(f), ColumnType::Int32 | ColumnType::Int64) => {
                float_to_int_exact(f.0, ty)
            }
            // NOTE: float8 to numeric is never needed exactly: a float beside
            // a numeric makes the comparison a float8 one (the binder casts).
            (Value::Float8(_), ColumnType::Decimal { .. }) => None,
            // One string domain, two storage variants (both unpadded).
            (Value::Varchar(s), ColumnType::Char(_)) => Some(Value::Char(s.clone())),
            (Value::Char(s), ColumnType::Varchar(_)) => Some(Value::Varchar(s.clone())),
            // Same-shape values (incl. same-scale Decimal) pass through;
            // anything else is not representable in `ty`.
            (v, _) if v.matches(ty) => Some(v.clone()),
            _ => None,
        }
    }
}

/// The double nearest the decimal's exact value: its digits parsed as text,
/// which Rust rounds correctly (an i64 mantissa divided by a power of ten in
/// f64 would round twice).
pub fn decimal_to_f64(d: &Decimal) -> f64 {
    format!("{}e-{}", d.mantissa(), d.scale())
        .parse()
        .expect("an integer with an exponent parses as f64")
}

/// Exact cross-scale Decimal compare: by sign, then by magnitude at the
/// larger scale. Only the smaller-scale side widens; if that overflows a
/// u128 it is larger than the other side, whose magnitude is below 10^38.
fn compare_decimals(a: &Decimal, b: &Decimal) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let sign = a.mantissa().signum().cmp(&b.mantissa().signum());
    if sign != Ordering::Equal || a.mantissa() == 0 {
        return sign;
    }
    let widen = |magnitude: u128, by: u8| {
        10u128
            .checked_pow(u32::from(by))
            .and_then(|factor| magnitude.checked_mul(factor))
    };
    let (lhs, rhs) = (a.mantissa().unsigned_abs(), b.mantissa().unsigned_abs());
    let magnitude = match a.scale().cmp(&b.scale()) {
        Ordering::Equal => lhs.cmp(&rhs),
        Ordering::Less => {
            widen(lhs, b.scale() - a.scale()).map_or(Ordering::Greater, |l| l.cmp(&rhs))
        }
        Ordering::Greater => {
            widen(rhs, a.scale() - b.scale()).map_or(Ordering::Less, |r| lhs.cmp(&r))
        }
    };
    if a.mantissa() < 0 {
        magnitude.reverse()
    } else {
        magnitude
    }
}

/// Exact Int-vs-Decimal compare: the integer as a scale-0 decimal.
fn compare_int_decimal(i: i64, d: &Decimal) -> std::cmp::Ordering {
    compare_decimals(&Decimal::from_i64_with_scale(i, 0), d)
}

/// `i` as a Decimal with exactly `scale`: i·10^scale, `None` on i64
/// mantissa overflow (then no Decimal at that scale equals `i`).
fn int_to_decimal_exact(i: i64, scale: u8) -> Option<Value> {
    let mantissa = i.checked_mul(10i64.checked_pow(scale as u32)?)?;
    Some(Value::Decimal(Decimal::from_i64_with_scale(
        mantissa, scale,
    )))
}

/// `f` as an Int32 / Int64 when it is a whole number in range, else None.
fn float_to_int_exact(f: f64, ty: &ColumnType) -> Option<Value> {
    // 2^63 is exact in f64; every whole float in [-2^63, 2^63) fits i64.
    const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;
    if f.fract() != 0.0 || !(-TWO_POW_63..TWO_POW_63).contains(&f) {
        return None;
    }
    let n = f as i64;
    match ty {
        ColumnType::Int32 => i32::try_from(n).ok().map(Value::Int32),
        ColumnType::Int64 => Some(Value::Int64(n)),
        other => unreachable!("float_to_int_exact given {other:?}"),
    }
}

/// The Decimal's integer value when it has no fractional part and fits an
/// i64, else None.
fn decimal_to_int_exact(d: &Decimal) -> Option<i64> {
    let divisor = 10i128.pow(u32::from(d.scale()));
    if d.mantissa() % divisor == 0 {
        i64::try_from(d.mantissa() / divisor).ok()
    } else {
        None
    }
}

/// Rescale to `scale` only when exact: widening multiplies the mantissa
/// (None past 38 digits); narrowing requires the dropped digits be zero.
fn rescale_decimal_exact(d: &Decimal, scale: u8) -> Option<Value> {
    let mantissa = if scale > d.scale() {
        let factor = 10i128.checked_pow(u32::from(scale - d.scale()))?;
        d.mantissa().checked_mul(factor)?
    } else {
        let factor = 10i128.pow(u32::from(d.scale() - scale));
        if d.mantissa() % factor != 0 {
            return None;
        }
        d.mantissa() / factor
    };
    Decimal::from_i128_with_scale(mantissa, scale)
        .ok()
        .map(Value::Decimal)
}

fn saturating_u16(n: usize) -> u16 {
    n.min(u16::MAX as usize) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each non-null variant must match its corresponding ColumnType.
    #[test]
    fn matches_each_variant_against_its_type() {
        assert!(Value::Int32(42).matches(&ColumnType::Int32));
        assert!(Value::Int64(42).matches(&ColumnType::Int64));
        assert!(Value::Boolean(true).matches(&ColumnType::Boolean));
        assert!(Value::Timestamp(0).matches(&ColumnType::Timestamp));
        assert!(Value::Varchar("a".into()).matches(&ColumnType::Varchar(10)));
        assert!(Value::Char("a".into()).matches(&ColumnType::Char(10)));
        assert!(Value::Bytes(vec![0]).matches(&ColumnType::Bytes(10)));
        assert!(
            Value::Decimal(Decimal::from_i64_with_scale(0, 2)).matches(&ColumnType::Decimal {
                precision: 10,
                scale: 2
            })
        );
    }

    /// Cross-variant pairs must not match.
    #[test]
    fn matches_rejects_wrong_variants() {
        assert!(!Value::Int32(42).matches(&ColumnType::Int64));
        assert!(!Value::Int64(42).matches(&ColumnType::Int32));
        assert!(!Value::Boolean(true).matches(&ColumnType::Int32));
        assert!(!Value::Varchar("a".into()).matches(&ColumnType::Char(10)));
        assert!(!Value::Char("a".into()).matches(&ColumnType::Varchar(10)));
        assert!(!Value::Bytes(vec![0]).matches(&ColumnType::Varchar(10)));
        assert!(!Value::Timestamp(0).matches(&ColumnType::Int64));
    }

    /// Null is type-shape-compatible with any column. The nullable flag is
    /// what enforces null permission, not the type system.
    #[test]
    fn null_matches_any_type() {
        let types = [
            ColumnType::Int32,
            ColumnType::Int64,
            ColumnType::Varchar(10),
            ColumnType::Char(10),
            ColumnType::Bytes(10),
            ColumnType::Decimal {
                precision: 10,
                scale: 2,
            },
            ColumnType::Timestamp,
            ColumnType::Boolean,
        ];
        for ty in &types {
            assert!(Value::Null.matches(ty), "Null should match {:?}", ty);
        }
    }

    /// Decimal matches checks scale; precision is not a matches concern
    /// (precision is bounds-checking, handled by `Decimal::exceeds_precision`).
    #[test]
    fn decimal_matches_only_when_scale_agrees() {
        let d = Value::Decimal(Decimal::from_i64_with_scale(123, 2));
        // Same scale, different precision: matches.
        assert!(d.matches(&ColumnType::Decimal {
            precision: 5,
            scale: 2
        }));
        assert!(d.matches(&ColumnType::Decimal {
            precision: 18,
            scale: 2
        }));
        // Different scale: doesn't match.
        assert!(!d.matches(&ColumnType::Decimal {
            precision: 10,
            scale: 3
        }));
        assert!(!d.matches(&ColumnType::Decimal {
            precision: 10,
            scale: 0
        }));
    }

    #[test]
    fn type_of_null_is_none() {
        assert_eq!(Value::Null.type_of(), None);
    }

    #[test]
    fn type_of_returns_matching_type_for_simple_variants() {
        assert_eq!(Value::Int32(0).type_of(), Some(ColumnType::Int32));
        assert_eq!(Value::Int64(0).type_of(), Some(ColumnType::Int64));
        assert_eq!(Value::Boolean(false).type_of(), Some(ColumnType::Boolean));
        assert_eq!(Value::Timestamp(0).type_of(), Some(ColumnType::Timestamp));
    }

    /// Varlen variants report their actual byte length in the returned type.
    /// Useful for error messages like "expected Varchar(10), got Varchar(13)".
    #[test]
    fn type_of_varlen_carries_actual_length() {
        assert_eq!(
            Value::Varchar("hello".into()).type_of(),
            Some(ColumnType::Varchar(5))
        );
        assert_eq!(
            Value::Char("ab".into()).type_of(),
            Some(ColumnType::Char(2))
        );
        assert_eq!(
            Value::Bytes(vec![0, 1, 2]).type_of(),
            Some(ColumnType::Bytes(3))
        );
    }

    /// Strings longer than u16::MAX bytes saturate (rather than panicking
    /// from a `try_into` failure). type_of should never panic.
    #[test]
    fn type_of_varlen_saturates_at_u16_max() {
        let huge = "x".repeat(u16::MAX as usize + 100);
        match Value::Varchar(huge).type_of() {
            Some(ColumnType::Varchar(n)) => assert_eq!(n, u16::MAX),
            other => panic!("unexpected: {:?}", other),
        }
    }

    /// Decimal type_of reports the value's actual scale; precision is the
    /// MAX_COLUMN_PRECISION sentinel since the value alone doesn't know its
    /// declared column's precision.
    #[test]
    fn type_of_decimal_carries_value_scale() {
        let d = Value::Decimal(Decimal::from_i64_with_scale(0, 4));
        match d.type_of() {
            Some(ColumnType::Decimal { precision, scale }) => {
                assert_eq!(scale, 4);
                assert_eq!(precision, Decimal::MAX_COLUMN_PRECISION);
            }
            other => panic!("unexpected: {:?}", other),
        }
    }

    // ---- compare_sql: the canonical comparator ----

    fn dec(mantissa: i64, scale: u8) -> Value {
        Value::Decimal(Decimal::from_i64_with_scale(mantissa, scale))
    }

    /// NULL on either side is UNKNOWN — never an ordering.
    #[test]
    fn compare_sql_null_is_unknown() {
        assert_eq!(Value::Null.compare_sql(&Value::Int32(1)), None);
        assert_eq!(Value::Int32(1).compare_sql(&Value::Null), None);
        assert_eq!(Value::Null.compare_sql(&Value::Null), None);
    }

    /// Cross-representation numerics compare by mathematical value:
    /// Int32↔Int64 promotion, Int↔Decimal, and cross-scale Decimals.
    #[test]
    fn compare_sql_numeric_promotions() {
        use std::cmp::Ordering::*;
        assert_eq!(Value::Int32(5).compare_sql(&Value::Int64(5)), Some(Equal));
        assert_eq!(Value::Int64(4).compare_sql(&Value::Int32(5)), Some(Less));
        // 5 vs 5.00 (Int vs Decimal, both directions).
        assert_eq!(Value::Int64(5).compare_sql(&dec(500, 2)), Some(Equal));
        assert_eq!(dec(500, 2).compare_sql(&Value::Int32(5)), Some(Equal));
        // 0 < 0.01: the O2 shape `WHERE c_balance > 0` must work.
        assert_eq!(Value::Int64(0).compare_sql(&dec(1, 2)), Some(Less));
        // Cross-scale Decimals compare exactly: 1.50 == 1.5, 0.999 < 1.0.
        assert_eq!(dec(150, 2).compare_sql(&dec(15, 1)), Some(Equal));
        assert_eq!(dec(999, 3).compare_sql(&dec(10, 1)), Some(Less));
        // Extreme mantissa/scale spread must not overflow (i128 widening).
        assert_eq!(
            dec(i64::MAX, 0).compare_sql(&dec(i64::MIN, 18)),
            Some(Greater)
        );
    }

    /// Ordering exists for every same-typed orderable pair — including the
    /// Timestamp/Char/Bytes gaps eval_compare used to silently drop (O2).
    #[test]
    fn compare_sql_covers_all_orderable_types() {
        use std::cmp::Ordering::*;
        assert_eq!(
            Value::Timestamp(1).compare_sql(&Value::Timestamp(2)),
            Some(Less)
        );
        assert_eq!(
            Value::Char("a".into()).compare_sql(&Value::Char("b".into())),
            Some(Less)
        );
        assert_eq!(
            Value::Bytes(vec![1]).compare_sql(&Value::Bytes(vec![2])),
            Some(Less)
        );
        assert_eq!(
            Value::Boolean(false).compare_sql(&Value::Boolean(true)),
            Some(Less)
        );
    }

    /// Type-incompatible pairs are UNKNOWN, not false-equal or false-less:
    /// the negative space of the comparison matrix.
    #[test]
    fn compare_sql_incompatible_pairs_are_unknown() {
        assert_eq!(
            Value::Int32(1).compare_sql(&Value::Varchar("1".into())),
            None
        );
        assert_eq!(Value::Timestamp(5).compare_sql(&Value::Int64(5)), None);
        assert_eq!(Value::Boolean(true).compare_sql(&Value::Int32(1)), None);
    }

    /// Char and Varchar form one string domain (both stored unpadded):
    /// `WHERE char_col = 'lit'` binds the literal Varchar and must match.
    #[test]
    fn compare_sql_char_varchar_one_domain() {
        use std::cmp::Ordering::*;
        assert_eq!(
            Value::Varchar("a".into()).compare_sql(&Value::Char("a".into())),
            Some(Equal)
        );
        assert_eq!(
            Value::Char("a".into()).compare_sql(&Value::Varchar("b".into())),
            Some(Less)
        );
    }

    /// THE property join-key matching relies on: two values normalize to
    /// the same key IFF compare_sql says Equal. Checked over a catalog of
    /// pairs covering every equality-relevant representation split.
    #[test]
    fn join_key_normalized_agrees_with_compare_sql() {
        let values = [
            Value::Int32(5),
            Value::Int64(5),
            Value::Int32(6),
            dec(500, 2), // 5.00
            dec(5, 0),   // 5
            dec(550, 2), // 5.50
            dec(55, 1),  // 5.5
            dec(0, 2),   // 0.00
            Value::Int64(0),
            Value::Timestamp(5),
            Value::Varchar("5".into()),
            Value::Char("5".into()),
            Value::Boolean(true),
            // A pair of distinct dates, one pre-1970, so the invariant covers
            // DATE: dates equal-match only each other (never Int64/Timestamp of
            // the same numeric magnitude), and only when their day-counts match.
            Value::Date(8766), // 1994-01-01
            Value::Date(-1),   // 1969-12-31 (pre-epoch)
        ];
        for a in &values {
            for b in &values {
                let cmp_equal = a.compare_sql(b) == Some(std::cmp::Ordering::Equal);
                let norm_equal = a.join_key_normalized() == b.join_key_normalized();
                assert_eq!(
                    cmp_equal, norm_equal,
                    "normalize/compare disagree for {:?} vs {:?}",
                    a, b
                );
            }
        }
    }

    /// Negative mantissas strip trailing zeros correctly.
    #[test]
    fn join_key_normalized_negative_decimal() {
        // -15.00 → -15 (integral → Int64); -15.5 keeps its fraction.
        assert_eq!(dec(-1500, 2).join_key_normalized(), Value::Int64(-15));
        assert_eq!(dec(-155, 1).join_key_normalized(), dec(-155, 1));
    }

    // ---- coerce_exact ----

    /// Exact conversions succeed; value-changing ones return None.
    #[test]
    fn coerce_exact_int_and_decimal() {
        // Int64 → Int32 in range / out of range.
        assert_eq!(
            Value::Int64(5).coerce_exact(&ColumnType::Int32),
            Some(Value::Int32(5))
        );
        assert_eq!(
            Value::Int64(5_000_000_000).coerce_exact(&ColumnType::Int32),
            None
        );
        // Int → Decimal(scale 2): 5 → 5.00.
        assert_eq!(
            Value::Int32(5).coerce_exact(&ColumnType::Decimal {
                precision: 10,
                scale: 2
            }),
            Some(dec(500, 2))
        );
        // Decimal → Int only when integral.
        assert_eq!(
            dec(500, 2).coerce_exact(&ColumnType::Int64),
            Some(Value::Int64(5))
        );
        assert_eq!(dec(550, 2).coerce_exact(&ColumnType::Int64), None);
        // Decimal rescale: widening always exact, narrowing only when the
        // dropped digits are zero.
        assert_eq!(
            dec(55, 1).coerce_exact(&ColumnType::Decimal {
                precision: 10,
                scale: 2
            }),
            Some(dec(550, 2))
        );
        assert_eq!(
            dec(550, 2).coerce_exact(&ColumnType::Decimal {
                precision: 10,
                scale: 1
            }),
            Some(dec(55, 1))
        );
        assert_eq!(
            dec(555, 2).coerce_exact(&ColumnType::Decimal {
                precision: 10,
                scale: 1
            }),
            None
        );
        // Incompatible shapes.
        assert_eq!(
            Value::Varchar("5".into()).coerce_exact(&ColumnType::Int32),
            None
        );
    }

    /// Every Value variant round-trips through bincode (covers the serde
    /// derive on Value + the embedded Decimal serde derive).
    #[test]
    fn serde_roundtrip_value_via_bincode() {
        let cases = vec![
            Value::Int32(-42),
            Value::Int64(i64::MIN),
            Value::Varchar("hello\0world".into()),
            Value::Char("ab".into()),
            Value::Bytes(vec![0, 1, 2, 0xFF]),
            Value::Decimal(Decimal::from_i64_with_scale(12345, 2)),
            Value::Timestamp(1_700_000_000_000_000),
            Value::Boolean(true),
            Value::Null,
            Value::Date(8766), // 1994-01-01
            Value::Date(-1),   // 1969-12-31 (pre-epoch negative)
        ];
        for v in &cases {
            let bytes = bincode::serialize(v).unwrap();
            let back: Value = bincode::deserialize(&bytes).unwrap();
            assert_eq!(&back, v, "value roundtrip failed for {:?}", v);
        }
    }

    /// The serde-additivity guarantee, made concrete: appending `Date` after
    /// `Null` must NOT move any pre-existing variant's bincode discriminant.
    /// A blob captured before `Date` existed still decodes to the same value.
    /// (bincode tags enum variants by declaration index, so a mid-enum insert
    /// would silently remap old data — this pins the append.)
    #[test]
    fn serde_pre_date_discriminants_are_stable() {
        // Discriminants for the variants present before `Date` was added.
        let pre_date: [(u32, Value); 5] = [
            (0, Value::Int32(7)),
            (1, Value::Int64(7)),
            (6, Value::Timestamp(7)),
            (7, Value::Boolean(true)),
            (8, Value::Null),
        ];
        for (tag, value) in &pre_date {
            assert_eq!(
                bincode::serialize(value).unwrap()[0..4],
                tag.to_le_bytes(),
                "discriminant for {value:?} shifted — serde additivity broken"
            );
        }
        // And `Date` itself takes the next free tag (9), after `Null` (8).
        assert_eq!(
            bincode::serialize(&Value::Date(0)).unwrap()[0..4],
            9u32.to_le_bytes()
        );
    }

    /// ColumnType serde roundtrip — covers the types we'll persist into
    /// __sys_columns.type_blob in Phase 9 Task 9.5.
    #[test]
    fn serde_roundtrip_column_type_via_bincode() {
        let cases = vec![
            ColumnType::Int32,
            ColumnType::Int64,
            ColumnType::Varchar(64),
            ColumnType::Char(8),
            ColumnType::Bytes(256),
            ColumnType::Decimal {
                precision: 12,
                scale: 2,
            },
            ColumnType::Timestamp,
            ColumnType::Boolean,
            ColumnType::Date,
        ];
        for ty in &cases {
            let bytes = bincode::serialize(ty).unwrap();
            let back: ColumnType = bincode::deserialize(&bytes).unwrap();
            assert_eq!(&back, ty, "column type roundtrip failed for {:?}", ty);
        }
    }

    /// Date value ↔ type agreement and the comparison contract: Date orders
    /// against Date by day count (= calendar order); Date vs any other type is
    /// UNKNOWN (no implicit coercion), matching `compare_sql`'s `None`.
    #[test]
    fn date_matches_type_and_compares_date_only() {
        use std::cmp::Ordering::*;
        assert!(Value::Date(0).matches(&ColumnType::Date));
        assert!(!Value::Date(0).matches(&ColumnType::Timestamp));
        assert!(!Value::Int32(0).matches(&ColumnType::Date));
        assert_eq!(Value::Date(0).type_of(), Some(ColumnType::Date));

        assert_eq!(
            Value::Date(8766).compare_sql(&Value::Date(8766)),
            Some(Equal)
        );
        assert_eq!(Value::Date(-1).compare_sql(&Value::Date(0)), Some(Less));
        assert_eq!(Value::Date(1).compare_sql(&Value::Date(0)), Some(Greater));
        // No Date↔Int / Date↔Timestamp coercion — UNKNOWN, never a silent match.
        assert_eq!(Value::Date(0).compare_sql(&Value::Int32(0)), None);
        assert_eq!(Value::Date(0).compare_sql(&Value::Timestamp(0)), None);
    }

    // ---- Float8 (DB-01a) ----

    fn f(x: f64) -> Value {
        Value::Float8(Float8(x))
    }

    /// The SQL order Postgres gives float8: -Infinity < negatives < zero <
    /// positives < Infinity < NaN; -0 equals 0; NaN equals every NaN (also one
    /// with another payload or sign). Cross-type compares convert the int or
    /// numeric to float8 first.
    #[test]
    fn float8_compare_sql_is_the_postgres_order() {
        use std::cmp::Ordering::*;
        let other_nan = f64::from_bits(0xfff0_0000_0000_0001);
        let ascending = [
            f64::NEG_INFINITY,
            -1e300,
            -1.0,
            0.0,
            5e-324,
            1.0,
            f64::INFINITY,
            f64::NAN,
        ];
        for (i, a) in ascending.iter().enumerate() {
            for (j, b) in ascending.iter().enumerate() {
                assert_eq!(f(*a).compare_sql(&f(*b)), Some(i.cmp(&j)), "{a} vs {b}");
            }
        }
        assert_eq!(f(-0.0).compare_sql(&f(0.0)), Some(Equal));
        assert_eq!(f(other_nan).compare_sql(&f(f64::NAN)), Some(Equal));
        assert_eq!(f(f64::NAN).compare_sql(&f(f64::INFINITY)), Some(Greater));
        assert_eq!(f(5.0).compare_sql(&Value::Int32(5)), Some(Equal));
        assert_eq!(Value::Int64(5).compare_sql(&f(5.5)), Some(Less));
        assert_eq!(dec(1, 1).compare_sql(&f(0.1)), Some(Equal));
        assert_eq!(
            f(f64::NAN).compare_sql(&Value::Int64(i64::MAX)),
            Some(Greater)
        );
        assert_eq!(f(1.0).compare_sql(&Value::Varchar("1".into())), None);
        assert_eq!(f(1.0).compare_sql(&Value::Null), None);
    }

    /// Equality and hash agree with `compare_sql` for floats, so GROUP BY,
    /// DISTINCT and hash join put -0 with 0 and every NaN together.
    #[test]
    fn float8_eq_and_hash_follow_sql_equality() {
        use std::collections::HashSet;
        let other_nan = f64::from_bits(0x7ff0_0000_0000_0001);
        let values = [
            0.0,
            -0.0,
            f64::NAN,
            -f64::NAN,
            other_nan,
            1.0,
            -1.0,
            f64::INFINITY,
        ];
        for a in values {
            for b in values {
                let cmp_equal = f(a).compare_sql(&f(b)) == Some(std::cmp::Ordering::Equal);
                assert_eq!(cmp_equal, f(a) == f(b), "{a:?} vs {b:?}");
                assert_eq!(
                    cmp_equal,
                    f(a).join_key_normalized() == f(b).join_key_normalized()
                );
            }
        }
        let set: HashSet<Value> = values.iter().map(|x| f(*x)).collect();
        assert_eq!(set.len(), 5, "0, NaN, 1, -1, Infinity");
    }

    /// Text output equals Postgres 18 `float8out` (extra_float_digits = 1),
    /// each pair read from psql.
    #[test]
    fn float8_text_matches_postgres() {
        for (x, text) in [
            (1e20, "1e+20"),
            (1e15, "1e+15"),
            (1e14, "100000000000000"),
            (123456789012345.6, "123456789012345.6"),
            (1e-5, "1e-05"),
            (0.0001, "0.0001"),
            (0.1, "0.1"),
            (-0.0, "-0"),
            (0.0, "0"),
            (f64::NAN, "NaN"),
            (f64::INFINITY, "Infinity"),
            (f64::NEG_INFINITY, "-Infinity"),
            (1.5e300, "1.5e+300"),
            (2.2250738585072014e-308, "2.2250738585072014e-308"),
            (5e-324, "5e-324"),
            (123456789012345678.0, "1.2345678901234568e+17"),
            (0.30000000000000004, "0.30000000000000004"),
            (100.0, "100"),
            (-1.25e-7, "-1.25e-07"),
        ] {
            assert_eq!(float8_text(x), text, "{x:e}");
        }
    }

    /// Float8 joins the serde-additivity rule: it takes the next free tags
    /// (Value 10, ColumnType 9) and round-trips with -0 and NaN intact.
    #[test]
    fn float8_serde_tags_are_appended() {
        assert_eq!(
            bincode::serialize(&f(1.0)).unwrap()[0..4],
            10u32.to_le_bytes()
        );
        assert_eq!(
            bincode::serialize(&ColumnType::Float8).unwrap()[0..4],
            9u32.to_le_bytes()
        );
        for x in [-0.0, f64::NAN, 1.5] {
            let back: Value = bincode::deserialize(&bincode::serialize(&f(x)).unwrap()).unwrap();
            let Value::Float8(Float8(y)) = back else {
                panic!("{back:?}")
            };
            assert_eq!(y.to_bits(), x.to_bits());
        }
        let ty: ColumnType =
            bincode::deserialize(&bincode::serialize(&ColumnType::Float8).unwrap()).unwrap();
        assert_eq!(ty, ColumnType::Float8);
    }

    /// DB-04: the unconstrained numeric type is appended after Float8, so
    /// every older catalog still decodes; it holds a decimal of any scale.
    #[test]
    fn numeric_serde_tag_is_appended_and_matches_any_scale() {
        assert_eq!(
            bincode::serialize(&ColumnType::Numeric).unwrap()[0..4],
            10u32.to_le_bytes()
        );
        for scale in [0, 2, Decimal::MAX_SCALE] {
            assert!(Value::Decimal(Decimal::from_i64_with_scale(1, scale))
                .matches(&ColumnType::Numeric));
        }
        assert!(!Value::Int32(1).matches(&ColumnType::Numeric));
        assert!(!f(1.0).matches(&ColumnType::Numeric));
    }

    /// Probe-key conversion: ints and numerics become the float8 Postgres
    /// compares them as; a float reaches an integer type only when whole.
    #[test]
    fn float8_coerce_exact() {
        assert_eq!(
            Value::Int32(3).coerce_exact(&ColumnType::Float8),
            Some(f(3.0))
        );
        assert_eq!(dec(5, 1).coerce_exact(&ColumnType::Float8), Some(f(0.5)));
        assert_eq!(
            f(3.0).coerce_exact(&ColumnType::Int32),
            Some(Value::Int32(3))
        );
        assert_eq!(f(3.5).coerce_exact(&ColumnType::Int64), None);
        assert_eq!(f(3e9).coerce_exact(&ColumnType::Int32), None);
        assert_eq!(f(9.3e18).coerce_exact(&ColumnType::Int64), None);
        assert_eq!(f(f64::NAN).coerce_exact(&ColumnType::Int64), None);
        assert_eq!(f(f64::INFINITY).coerce_exact(&ColumnType::Int64), None);
        assert_eq!(f(0.5).coerce_exact(&ColumnType::Float8), Some(f(0.5)));
        assert!(f(0.5).matches(&ColumnType::Float8));
        assert!(!f(0.5).matches(&ColumnType::Int64));
        assert_eq!(f(0.5).type_of(), Some(ColumnType::Float8));
    }
}
