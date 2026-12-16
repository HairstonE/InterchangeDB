//! Decimal type backed by an `i128` mantissa (DB-46).
//!
//! A `Decimal` represents `mantissa * 10^(-scale)`. For example
//! `from_i64_with_scale(12345, 2)` represents `123.45`.
//!
//! # Limits
//!
//! - A value holds at most 38 digits (`MAX_PRECISION`): `|mantissa| < 10^38`,
//!   and its scale is at most 38 (`MAX_SCALE`). Arithmetic past that is an
//!   error, never a wrong value.
//! - A declared `NUMERIC(p, s)` column stores its values in 8 bytes, so its
//!   precision is at most 18 (`MAX_COLUMN_PRECISION`). A bare `NUMERIC`
//!   column stores the wider values too (`tuple`).
//!
//! # Arithmetic semantics (Postgres `numeric.c`)
//!
//! - `add` / `sub` require operands to have the same scale (`align_scales`
//!   makes them so).
//! - `mul` produces a result whose scale is the sum of operand scales.
//! - `div` chooses the scale as Postgres' `select_div_scale`: at least 16
//!   significant digits (`NUMERIC_MIN_SIG_DIGITS`), never less than either
//!   operand's scale, and rounds half away from zero at that scale.

use serde::{Deserialize, Serialize};

use crate::common::{Error, Result};

/// A decimal value: `mantissa * 10^(-scale)`, `|mantissa| < 10^38`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(from = "StoredDecimal")]
pub struct Decimal {
    mantissa: i128,
    scale: u8,
}

/// The serde form, the one written before DB-46 (an i64 mantissa), so a
/// catalog that holds a decimal default still reads. A value wider than an
/// i64 cannot be serialized (`Serialize` errors).
#[derive(Serialize, Deserialize)]
struct StoredDecimal {
    mantissa: i64,
    scale: u8,
}

impl From<StoredDecimal> for Decimal {
    fn from(stored: StoredDecimal) -> Self {
        Decimal {
            mantissa: i128::from(stored.mantissa),
            scale: stored.scale,
        }
    }
}

impl Serialize for Decimal {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        let mantissa = self.mantissa_i64().ok_or_else(|| {
            <S::Error as serde::ser::Error>::custom(format!(
                "numeric value {}e-{} is wider than 18 digits and cannot be stored here",
                self.mantissa, self.scale
            ))
        })?;
        StoredDecimal {
            mantissa,
            scale: self.scale,
        }
        .serialize(serializer)
    }
}

/// 10^38: the bound on a mantissa's magnitude.
const MANTISSA_LIMIT: i128 = 10i128.pow(38);

/// Postgres `NUMERIC_MIN_SIG_DIGITS`: a quotient has at least this many
/// significant digits.
const DIVISION_SIGNIFICANT_DIGITS: i32 = 16;

impl Decimal {
    /// Maximum supported scale (digits after the decimal point).
    pub const MAX_SCALE: u8 = 38;

    /// Maximum supported precision (total significant digits) of a value.
    pub const MAX_PRECISION: u8 = 38;

    /// Maximum precision of a declared `NUMERIC(p, s)` column: its values are
    /// stored in 8 bytes (an i64 mantissa).
    pub const MAX_COLUMN_PRECISION: u8 = 18;

    /// Construct from an i64 mantissa + scale. Asserts `scale <= MAX_SCALE`.
    pub const fn from_i64_with_scale(mantissa: i64, scale: u8) -> Self {
        assert!(scale <= Self::MAX_SCALE, "Decimal scale exceeds MAX_SCALE");
        Self {
            mantissa: mantissa as i128,
            scale,
        }
    }

    /// Construct from an i128 mantissa + scale; an error past 38 digits or a
    /// scale past `MAX_SCALE`.
    pub fn from_i128_with_scale(mantissa: i128, scale: u8) -> Result<Self> {
        if scale > Self::MAX_SCALE {
            return Err(Error::DecimalArithmetic(format!(
                "numeric scale {scale} exceeds the maximum {}",
                Self::MAX_SCALE
            )));
        }
        if mantissa.unsigned_abs() >= MANTISSA_LIMIT.unsigned_abs() {
            return Err(Error::DecimalArithmetic(format!(
                "numeric value overflow: more than {} digits",
                Self::MAX_PRECISION
            )));
        }
        Ok(Self { mantissa, scale })
    }

    /// Raw integer mantissa.
    pub const fn mantissa(&self) -> i128 {
        self.mantissa
    }

    /// The mantissa when it fits an i64 (every value of a declared column).
    pub fn mantissa_i64(&self) -> Option<i64> {
        i64::try_from(self.mantissa).ok()
    }

    /// Number of digits after the decimal point.
    pub const fn scale(&self) -> u8 {
        self.scale
    }

    /// True if this decimal's scale equals `scale`.
    pub const fn matches_scale(&self, scale: u8) -> bool {
        self.scale == scale
    }

    /// True if `|mantissa|` requires more than `precision` significant digits.
    /// (Mantissa = 0 has zero significant digits; never exceeds.)
    pub fn exceeds_precision(&self, precision: u8) -> bool {
        if self.mantissa == 0 {
            return false;
        }
        let abs = self.mantissa.unsigned_abs();
        // 10^precision; saturates past u128 (precision > 38).
        let bound = 10_u128
            .checked_pow(u32::from(precision))
            .unwrap_or(u128::MAX);
        abs >= bound
    }

    /// Add two same-scale decimals. Errors on scale mismatch or overflow.
    pub fn add(&self, other: &Decimal) -> Result<Decimal> {
        if self.scale != other.scale {
            return Err(Error::DecimalArithmetic(format!(
                "add: scale mismatch: {} vs {}",
                self.scale, other.scale
            )));
        }
        let mantissa = self.mantissa.checked_add(other.mantissa).ok_or_else(|| {
            Error::DecimalArithmetic(format!(
                "add: overflow: {} + {}",
                self.mantissa, other.mantissa
            ))
        })?;
        Decimal::from_i128_with_scale(mantissa, self.scale)
    }

    /// Subtract two same-scale decimals. Errors on scale mismatch or overflow.
    pub fn sub(&self, other: &Decimal) -> Result<Decimal> {
        if self.scale != other.scale {
            return Err(Error::DecimalArithmetic(format!(
                "sub: scale mismatch: {} vs {}",
                self.scale, other.scale
            )));
        }
        let mantissa = self.mantissa.checked_sub(other.mantissa).ok_or_else(|| {
            Error::DecimalArithmetic(format!(
                "sub: overflow: {} - {}",
                self.mantissa, other.mantissa
            ))
        })?;
        Decimal::from_i128_with_scale(mantissa, self.scale)
    }

    /// Multiply two decimals. Result scale = sum of operand scales (Postgres
    /// `numeric_mul`). Errors if that scale exceeds `MAX_SCALE` or the product
    /// passes 38 digits.
    pub fn mul(&self, other: &Decimal) -> Result<Decimal> {
        let result_scale = self.scale + other.scale;
        if result_scale > Self::MAX_SCALE {
            return Err(Error::DecimalArithmetic(format!(
                "mul: result scale {} exceeds MAX_SCALE {}",
                result_scale,
                Self::MAX_SCALE
            )));
        }
        let product = self.mantissa.checked_mul(other.mantissa).ok_or_else(|| {
            Error::DecimalArithmetic(format!(
                "mul: mantissa overflow: {} * {}",
                self.mantissa, other.mantissa
            ))
        })?;
        Decimal::from_i128_with_scale(product, result_scale)
    }

    /// Divide two decimals at the scale Postgres' `select_div_scale` picks
    /// (module doc), rounding half away from zero. Division by zero, a scale
    /// past `MAX_SCALE` and a quotient past 38 digits are errors.
    pub fn div(&self, other: &Decimal) -> Result<Decimal> {
        if other.mantissa == 0 {
            return Err(Error::DecimalArithmetic("div: division by zero".into()));
        }
        let result_scale = division_scale(self, other);
        if result_scale > i32::from(Self::MAX_SCALE) {
            return Err(Error::DecimalArithmetic(format!(
                "div: the quotient needs scale {result_scale}, more than {}",
                Self::MAX_SCALE
            )));
        }
        let result_scale = result_scale as u8;
        // m1·10^-s1 / (m2·10^-s2) at scale r has mantissa
        // round(m1·10^(r - s1 + s2) / m2); r >= s1, so the power is >= 0.
        let exponent = u32::from(result_scale - self.scale + other.scale);
        let magnitude = long_divide(
            self.mantissa.unsigned_abs(),
            other.mantissa.unsigned_abs(),
            exponent,
        )?;
        let negative = (self.mantissa < 0) != (other.mantissa < 0);
        let magnitude = i128::try_from(magnitude).map_err(|_| quotient_overflow())?;
        let mantissa = if negative { -magnitude } else { magnitude };
        Decimal::from_i128_with_scale(mantissa, result_scale)
    }
}

/// Postgres `select_div_scale` (numeric.c, REL_18): the weight and first
/// digit are those of the base-10000 form Postgres stores.
fn division_scale(dividend: &Decimal, divisor: &Decimal) -> i32 {
    let (weight1, first1) = base10000_lead(dividend);
    let (weight2, first2) = base10000_lead(divisor);
    let mut quotient_weight = weight1 - weight2;
    if first1 <= first2 {
        quotient_weight -= 1;
    }
    let scale = DIVISION_SIGNIFICANT_DIGITS - quotient_weight * 4;
    scale
        .max(i32::from(dividend.scale))
        .max(i32::from(divisor.scale))
        .max(0)
}

/// The weight (power of 10000) and value of the leading nonzero base-10000
/// digit of `d`; `(0, 0)` for zero, as Postgres.
fn base10000_lead(d: &Decimal) -> (i32, u128) {
    let magnitude = d.mantissa.unsigned_abs();
    if magnitude == 0 {
        return (0, 0);
    }
    let digit_count = magnitude.ilog10() as i32 + 1;
    // The leading decimal digit's power of ten, and the base-10000 group
    // (aligned at the decimal point) that holds it.
    let exponent = digit_count - 1 - i32::from(d.scale);
    let weight = exponent.div_euclid(4);
    let group_digits = exponent - weight * 4 + 1;
    assert!((1..=4).contains(&group_digits));
    // The group's low digits can lie past the mantissa's last digit
    // (0.003 is the group 0030): then they are zeros.
    let first = if digit_count >= group_digits {
        magnitude / 10u128.pow((digit_count - group_digits) as u32)
    } else {
        magnitude * 10u128.pow((group_digits - digit_count) as u32)
    };
    assert!((1..10_000).contains(&first));
    (weight, first)
}

/// round(dividend · 10^exponent / divisor), half away from zero, by long
/// division one decimal digit at a time so no intermediate overflows
/// silently: an error when one would.
fn long_divide(dividend: u128, divisor: u128, exponent: u32) -> Result<u128> {
    assert!(divisor != 0);
    let limit = MANTISSA_LIMIT.unsigned_abs();
    let mut quotient = dividend / divisor;
    let mut remainder = dividend % divisor;
    // Bounded: `exponent` <= 2 * MAX_SCALE.
    for _ in 0..exponent {
        let widened = remainder.checked_mul(10).ok_or_else(quotient_overflow)?;
        quotient = quotient
            .checked_mul(10)
            .and_then(|q| q.checked_add(widened / divisor))
            .filter(|&q| q < limit)
            .ok_or_else(quotient_overflow)?;
        remainder = widened % divisor;
    }
    // remainder < divisor < 10^38, so twice it fits a u128.
    if 2 * remainder >= divisor {
        quotient += 1;
    }
    Ok(quotient)
}

fn quotient_overflow() -> Error {
    Error::DecimalArithmetic("div: numeric quotient overflow: more than 38 digits".into())
}

/// `a` and `b` at the larger of their scales, exactly: Postgres adds and
/// subtracts numerics at the larger scale (`1.5 + 1.50` is `3.00`). An error
/// when the widened mantissa passes 38 digits.
pub fn align_scales(a: &Decimal, b: &Decimal) -> Result<(Decimal, Decimal)> {
    let scale = a.scale.max(b.scale);
    let widen = |d: &Decimal| -> Result<Decimal> {
        let mantissa = 10i128
            .checked_pow(u32::from(scale - d.scale))
            .and_then(|factor| d.mantissa.checked_mul(factor))
            .ok_or_else(|| {
                Error::DecimalArithmetic(format!(
                    "numeric overflow: {} at scale {} does not fit at scale {scale}",
                    d.mantissa, d.scale
                ))
            })?;
        Decimal::from_i128_with_scale(mantissa, scale)
    };
    let (a, b) = (widen(a)?, widen(b)?);
    assert_eq!(a.scale, b.scale);
    Ok((a, b))
}

/// Integer division rounding half away from zero (SQL rounding), instead of
/// Rust's truncation toward zero. Shared by decimal division and the AVG
/// finalizers (E14/O4). `den` must be non-zero (callers check).
pub fn div_i128_round_half_away(num: i128, den: i128) -> i128 {
    debug_assert!(den != 0, "div_i128_round_half_away: zero divisor");
    let quotient = num / den;
    let remainder = num % den;
    if 2 * remainder.abs() >= den.abs() {
        // The discarded fraction is ≥ half: bump one step in the true
        // quotient's sign direction.
        if (num < 0) == (den < 0) {
            quotient + 1
        } else {
            quotient - 1
        }
    } else {
        quotient
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(mantissa: i128, scale: u8) -> Decimal {
        Decimal::from_i128_with_scale(mantissa, scale).unwrap()
    }

    /// 10^38 - 1, the widest mantissa.
    const WIDEST: i128 = MANTISSA_LIMIT - 1;

    #[test]
    fn from_i64_with_scale_basic() {
        let d = Decimal::from_i64_with_scale(12345, 2);
        assert_eq!(d.mantissa(), 12345);
        assert_eq!(d.scale(), 2);
        assert!(d.matches_scale(2));
        assert!(!d.matches_scale(3));
    }

    #[test]
    #[should_panic(expected = "Decimal scale exceeds MAX_SCALE")]
    fn from_i64_with_scale_panics_above_max() {
        let _ = Decimal::from_i64_with_scale(0, 39);
    }

    /// The 38-digit bound holds at construction: 10^38 - 1 is a value,
    /// 10^38 (either sign) and scale 39 are errors.
    #[test]
    fn from_i128_with_scale_bounds() {
        assert!(Decimal::from_i128_with_scale(WIDEST, 38).is_ok());
        assert!(Decimal::from_i128_with_scale(-WIDEST, 0).is_ok());
        assert!(Decimal::from_i128_with_scale(MANTISSA_LIMIT, 0).is_err());
        assert!(Decimal::from_i128_with_scale(-MANTISSA_LIMIT, 0).is_err());
        assert!(Decimal::from_i128_with_scale(1, 39).is_err());
    }

    #[test]
    fn exceeds_precision_zero_never_does() {
        let d = Decimal::from_i64_with_scale(0, 5);
        assert!(!d.exceeds_precision(0));
        assert!(!d.exceeds_precision(18));
    }

    #[test]
    fn exceeds_precision_boundary() {
        // 999 has 3 significant digits.
        let d = Decimal::from_i64_with_scale(999, 0);
        assert!(!d.exceeds_precision(3));
        assert!(d.exceeds_precision(2));
        // -1000 has 4 (sign doesn't count).
        let d = Decimal::from_i64_with_scale(-1000, 0);
        assert!(!d.exceeds_precision(4));
        assert!(d.exceeds_precision(3));
        // The widest value has 38.
        assert!(!self::d(WIDEST, 0).exceeds_precision(38));
        assert!(self::d(WIDEST, 0).exceeds_precision(37));
    }

    #[test]
    fn add_same_scale() {
        // 1.23 + 4.56 = 5.79
        let r = d(123, 2).add(&d(456, 2)).unwrap();
        assert_eq!(r, d(579, 2));
    }

    #[test]
    fn add_scale_mismatch_errors() {
        let err = d(1, 1).add(&d(1, 2)).unwrap_err();
        assert!(matches!(err, Error::DecimalArithmetic(ref m) if m.contains("scale mismatch")));
    }

    /// Postgres 18 with 38 nines plus 1 gives 39 digits; past this engine's
    /// 38 the sum is an error, never a wrapped value. Past i64 is fine now.
    #[test]
    fn add_overflow_errors() {
        let err = d(WIDEST, 0).add(&d(1, 0)).unwrap_err();
        assert!(matches!(err, Error::DecimalArithmetic(ref m) if m.contains("overflow")));
        let r = d(i128::from(i64::MAX), 0).add(&d(1, 0)).unwrap();
        assert_eq!(r.mantissa(), i128::from(i64::MAX) + 1);
    }

    #[test]
    fn sub_same_scale() {
        // 5.79 - 1.23 = 4.56
        assert_eq!(d(579, 2).sub(&d(123, 2)).unwrap(), d(456, 2));
    }

    #[test]
    fn sub_overflow_errors() {
        let err = d(-WIDEST, 0).sub(&d(1, 0)).unwrap_err();
        assert!(matches!(err, Error::DecimalArithmetic(ref m) if m.contains("overflow")));
    }

    #[test]
    fn mul_scale_sums() {
        // Postgres 18: 1.23 * 4.5 = 5.535; 1.2345 * 0.07 = 0.086415.
        assert_eq!(d(123, 2).mul(&d(45, 1)).unwrap(), d(5535, 3));
        assert_eq!(d(12345, 4).mul(&d(7, 2)).unwrap(), d(86415, 6));
    }

    /// A product past 38 digits is an error, both when it passes 10^38 and
    /// when it overflows the i128 itself.
    #[test]
    fn mul_overflow_errors() {
        let err = d(WIDEST, 0).mul(&d(2, 0)).unwrap_err();
        assert!(matches!(err, Error::DecimalArithmetic(ref m) if m.contains("overflow")));
        let err = d(WIDEST, 0).mul(&d(WIDEST, 0)).unwrap_err();
        assert!(matches!(err, Error::DecimalArithmetic(ref m) if m.contains("mantissa overflow")));
    }

    #[test]
    fn mul_result_scale_overflow_errors() {
        // 20 + 20 = 40 > MAX_SCALE (38).
        let err = d(1, 20).mul(&d(1, 20)).unwrap_err();
        assert!(matches!(err, Error::DecimalArithmetic(ref m) if m.contains("MAX_SCALE")));
    }

    /// Each case is the Postgres 18 result text (psql, 2026-12-16): the
    /// scale from `select_div_scale` and the rounded digits.
    #[test]
    fn div_matches_postgres() {
        // (dividend, divisor, quotient), each as (mantissa, scale).
        type Operand = (i128, u8);
        let cases: [(Operand, Operand, Operand); 16] = [
            // 1*1.0/127 = 0.00787401574803149606
            ((10, 1), (127, 0), (787401574803149606, 20)),
            // 1/3.0 = 0.33333333333333333333
            ((1, 0), (30, 1), (33333333333333333333, 20)),
            // 100.0/3 = 33.3333333333333333
            ((1000, 1), (3, 0), (333333333333333333, 16)),
            // 5000.0/3 = 1666.6666666666666667 (rounded up)
            ((50000, 1), (3, 0), (16666666666666666667, 16)),
            // 2.0/3 = 0.66666666666666666667
            ((20, 1), (3, 0), (66666666666666666667, 20)),
            // 1.0/0.003 = 333.3333333333333333
            ((10, 1), (3, 3), (3333333333333333333, 16)),
            // -1.0/3 = -0.33333333333333333333
            ((-10, 1), (3, 0), (-33333333333333333333, 20)),
            // 0.0001/10000 = 0.0000000100000000000000000000
            ((1, 4), (10000, 0), (100000000000000000000, 28)),
            // 5/2.0 = 2.5000000000000000; -5/2.0 = -2.5000000000000000
            ((5, 0), (20, 1), (25000000000000000, 16)),
            ((-5, 0), (20, 1), (-25000000000000000, 16)),
            // 2/2.0 = 1.00000000000000000000 (equal first digits: one more group)
            ((2, 0), (20, 1), (100000000000000000000, 20)),
            // 0.5/0.25 = 2.0000000000000000
            ((5, 1), (25, 2), (20000000000000000, 16)),
            // 1.0/9999 = 0.00010001000100010001; 1.0/10000 = 0.000100000000000000000000
            ((10, 1), (9999, 0), (10001000100010001, 20)),
            ((10, 1), (10000, 0), (100000000000000000000, 24)),
            // 123456789012345678.0/3 = 41152263004115226.0 (the input's scale wins)
            ((1234567890123456780, 1), (3, 0), (411522630041152260, 1)),
            // 1.2345 (numeric(10,4)) / 0.07 (numeric(6,2)) = 17.6357142857142857
            ((12345, 4), (7, 2), (176357142857142857, 16)),
        ];
        for ((m1, s1), (m2, s2), (m, s)) in cases {
            let r = d(m1, s1).div(&d(m2, s2)).unwrap();
            assert_eq!(r, d(m, s), "{m1}e-{s1} / {m2}e-{s2}");
        }
    }

    #[test]
    fn div_by_zero_errors() {
        let err = d(5, 0).div(&d(0, 4)).unwrap_err();
        assert!(matches!(err, Error::DecimalArithmetic(ref m) if m.contains("division by zero")));
    }

    /// Postgres 18 gives `7 / 1e-30` as a 31-digit integer at scale 30: 61
    /// digits, past this engine's 38, so an error. `1e-30 / 7` needs scale
    /// 48, past MAX_SCALE: an error too, never a rounded-off value.
    #[test]
    fn div_past_the_limit_errors() {
        let err = d(7, 0).div(&d(1, 30)).unwrap_err();
        assert!(matches!(err, Error::DecimalArithmetic(ref m) if m.contains("overflow")));
        let err = d(1, 30).div(&d(7, 0)).unwrap_err();
        assert!(matches!(err, Error::DecimalArithmetic(ref m) if m.contains("scale")));
    }

    #[test]
    fn serde_roundtrip_via_bincode() {
        // bincode is the catalog's encoding; the serde form keeps the i64
        // mantissa a catalog written before DB-46 holds.
        let d = Decimal::from_i64_with_scale(12345, 2);
        let bytes = bincode::serialize(&d).unwrap();
        assert_eq!(bytes.len(), 9);
        let back: Decimal = bincode::deserialize(&bytes).unwrap();
        assert_eq!(back, d);
        assert!(bincode::serialize(&self::d(WIDEST, 0)).is_err());
    }

    /// Postgres 18: `1.5 + 1.50` is `3.00` (the larger scale); a value that
    /// cannot widen to the other's scale is an error, never a rounded value.
    #[test]
    fn align_scales_widens_the_smaller_scale() {
        assert_eq!(
            align_scales(&d(15, 1), &d(150, 2)).unwrap(),
            (d(150, 2), d(150, 2))
        );
        assert_eq!(
            align_scales(&d(7, 0), &d(-3, 0)).unwrap(),
            (d(7, 0), d(-3, 0))
        );
        assert!(align_scales(&d(WIDEST, 0), &d(1, 1)).is_err());
    }
}
