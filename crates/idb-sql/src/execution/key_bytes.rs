//! Byte keys for hash joins and GROUP BY (DB-92, part 1).
//!
//! Today those keys are `Vec<Value>` built by `normalized_key` (each part
//! through `Value::join_key_normalized`) and hashed with SipHash. This module
//! appends the same key to one reusable `Vec<u8>`, straight from `&Value`
//! references, so a caller needs no `Vec<Value>` and no clone.
//!
//! Contract: for two rows `a` and `b` with no NULL part, the encoded bytes are
//! equal exactly when `normalized_key(a) == normalized_key(b)`. The encoding
//! is a type tag plus a fixed-width or length-prefixed payload per part, so a
//! multi-part key is unambiguous: `("ab","c")` differs from `("a","bc")`.
//!
//! Why a new file: the encoder is shared by the row, batch and aggregate
//! tables that part 2 will switch over, and it owns its own proof (the
//! property test against `normalized_key`). It depends only on `Value`.
//!
//! DB-92 part 2: the hash joins and both hash aggregates use these keys, in
//! maps hashed with `ahash` (`ByteMap`). A GROUP BY key is a second encoding,
//! `encode_group_part`, because group equality is `Value`'s own `Eq` (Int32(5)
//! and Int64(5) are two groups, NULL is a group), not the join's.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use arrow_array::{
    Array, ArrayRef, BinaryArray, BooleanArray, Float64Array, Int32Array, Int64Array, NullArray,
    StringArray,
};

use crate::execution::batch::{column_values, Column, PICKED_NULL};
use crate::types::{Float8, Value};

/// A hash map keyed by encoded key bytes. `ahash::RandomState` keeps a random
/// key per process.
pub(crate) type ByteMap<V> = HashMap<Vec<u8>, V, ahash::RandomState>;

const TAG_INT: u8 = 1; // Int32 and Int64 (Int32 widens), integral Decimal in i64
const TAG_TEXT: u8 = 2; // Varchar and Char (one string domain)
const TAG_BYTES: u8 = 3;
const TAG_DECIMAL: u8 = 4; // non-integral, or wider than i64, after zero stripping
const TAG_TIMESTAMP: u8 = 5;
const TAG_BOOLEAN: u8 = 6;
const TAG_DATE: u8 = 7;
const TAG_FLOAT: u8 = 8;

/// Appends one key part. Returns `false`, appending nothing, for NULL (a NULL
/// part gives no key, as `normalized_key` does).
pub(crate) fn encode_key_part(value: &Value, out: &mut Vec<u8>) -> bool {
    match value {
        Value::Null => return false,
        Value::Int32(n) => encode_int(i64::from(*n), out),
        Value::Int64(n) => encode_int(*n, out),
        Value::Varchar(s) | Value::Char(s) => put_text(s, out),
        Value::Bytes(b) => put_bytes(b, out),
        Value::Decimal(d) => {
            // Same normalization as `join_key_normalized`: strip trailing
            // fractional zeros; an integral value that fits i64 is an Int64.
            let mut mantissa = d.mantissa();
            let mut scale = d.scale();
            while scale > 0 && mantissa % 10 == 0 {
                mantissa /= 10;
                scale -= 1;
            }
            match i64::try_from(mantissa) {
                Ok(integer) if scale == 0 => encode_int(integer, out),
                _ => {
                    out.push(TAG_DECIMAL);
                    out.extend_from_slice(&mantissa.to_be_bytes());
                    out.push(scale);
                }
            }
        }
        Value::Timestamp(t) => {
            out.push(TAG_TIMESTAMP);
            out.extend_from_slice(&t.to_be_bytes());
        }
        Value::Boolean(b) => put_bool(*b, out),
        Value::Date(d) => {
            out.push(TAG_DATE);
            out.extend_from_slice(&d.to_be_bytes());
        }
        Value::Float8(f) => put_float(f.0, out),
    }
    true
}

/// Appends a whole key, clearing `out` first. `None` (and `out` cleared) when
/// any part is NULL; later parts are not visited.
#[cfg(test)]
pub(crate) fn encode_key<'a>(
    parts: impl Iterator<Item = &'a Value>,
    out: &mut Vec<u8>,
) -> Option<()> {
    out.clear();
    for part in parts {
        if !encode_key_part(part, out) {
            out.clear();
            return None;
        }
    }
    Some(())
}

/// Appends one GROUP BY key part: bytes are equal exactly when the values are
/// equal under `Value`'s `Eq` (the exact variant, the exact decimal scale, the
/// float's SQL-equal bits; NULL equals NULL). Never fails.
pub(crate) fn encode_group_part(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Null => out.push(GROUP_NULL),
        Value::Int32(n) => group_int32(*n, out),
        Value::Int64(n) => group_int64(*n, out),
        Value::Varchar(s) => group_varchar(s, out),
        Value::Char(s) => encode_len_prefixed(GROUP_CHAR, s.as_bytes(), out),
        Value::Bytes(b) => group_bytes(b, out),
        Value::Decimal(d) => {
            out.push(6);
            out.extend_from_slice(&d.mantissa().to_be_bytes());
            out.push(d.scale());
        }
        Value::Timestamp(t) => {
            out.push(7);
            out.extend_from_slice(&t.to_be_bytes());
        }
        Value::Boolean(b) => group_bool(*b, out),
        Value::Date(d) => {
            out.push(9);
            out.extend_from_slice(&d.to_be_bytes());
        }
        Value::Float8(f) => group_float(f.0, out),
    }
}

// The byte layout of each part, written once: the value encoders above and
// the array encoders below both call these, so they cannot drift (DB-97).
const GROUP_NULL: u8 = 0;
const GROUP_INT32: u8 = 1;
const GROUP_INT64: u8 = 2;
const GROUP_VARCHAR: u8 = 3;
const GROUP_CHAR: u8 = 4;
const GROUP_BYTES: u8 = 5;
const GROUP_BOOLEAN: u8 = 8;
const GROUP_FLOAT: u8 = 10;

fn put_text(s: &str, out: &mut Vec<u8>) {
    encode_len_prefixed(TAG_TEXT, s.as_bytes(), out);
}

fn put_bytes(b: &[u8], out: &mut Vec<u8>) {
    encode_len_prefixed(TAG_BYTES, b, out);
}

fn put_bool(b: bool, out: &mut Vec<u8>) {
    out.push(TAG_BOOLEAN);
    out.push(u8::from(b));
}

fn put_float(f: f64, out: &mut Vec<u8>) {
    out.push(TAG_FLOAT);
    out.extend_from_slice(&Float8(f).canonical_bits().to_be_bytes());
}

fn group_int32(n: i32, out: &mut Vec<u8>) {
    out.push(GROUP_INT32);
    out.extend_from_slice(&n.to_be_bytes());
}

fn group_int64(n: i64, out: &mut Vec<u8>) {
    out.push(GROUP_INT64);
    out.extend_from_slice(&n.to_be_bytes());
}

fn group_varchar(s: &str, out: &mut Vec<u8>) {
    encode_len_prefixed(GROUP_VARCHAR, s.as_bytes(), out);
}

fn group_bytes(b: &[u8], out: &mut Vec<u8>) {
    encode_len_prefixed(GROUP_BYTES, b, out);
}

fn group_bool(b: bool, out: &mut Vec<u8>) {
    out.push(GROUP_BOOLEAN);
    out.push(u8::from(b));
}

fn group_float(f: f64, out: &mut Vec<u8>) {
    out.push(GROUP_FLOAT);
    out.extend_from_slice(&Float8(f).canonical_bits().to_be_bytes());
}

/// Which of the two key encodings an encoder writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyMode {
    /// `encode_key_part`: a NULL part gives no key (the encoder returns false).
    Join,
    /// `encode_group_part`: NULL is a group value (the encoder returns true).
    Group,
}

/// Appends the key part of one row; `false` (as `encode_key_part`) for a NULL
/// part of a join key.
pub(crate) type PartEncoder<'a> = Box<dyn Fn(usize, &mut Vec<u8>) -> bool + 'a>;

/// A key column, read without a `Value` per row when it is an Arrow array
/// (DB-97), or a pick of rows of one. Any other column is a list of `Value`.
pub(crate) enum KeySource<'a> {
    Array {
        array: ArrayRef,
        /// `Some` for a pick: row `i` is row `rows[i]` of `array`.
        rows: Option<Arc<[u32]>>,
    },
    /// Borrowed when the column is a list; a pick of a list is gathered.
    Values(Cow<'a, [Value]>),
}

impl<'a> KeySource<'a> {
    pub(crate) fn new(column: &'a Column) -> Self {
        match column {
            Column::Arrow(array) => Self::Array {
                array: array.clone(),
                rows: None,
            },
            Column::Picked(picked) => match picked.base() {
                Column::Arrow(array) => Self::Array {
                    array: array.clone(),
                    rows: Some(picked.rows().clone()),
                },
                _ => Self::Values(Cow::Owned(column_values(column.clone()))),
            },
            Column::Values(values) => Self::Values(Cow::Borrowed(values)),
        }
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Array {
                rows: Some(rows), ..
            } => rows.len(),
            Self::Array { array, rows: None } => array.len(),
            Self::Values(values) => values.len(),
        }
    }

    /// The value of `row`, as `column_values` gives it.
    pub(crate) fn value(&self, row: usize) -> Value {
        match self {
            Self::Values(values) => values[row].clone(),
            Self::Array { array, rows } => match rows.as_ref().map_or(row as u32, |r| r[row]) {
                PICKED_NULL => Value::Null,
                index => arrow_value(array, index as usize),
            },
        }
    }

    /// An encoder for `mode`. The array type is matched once, here; the
    /// returned closure runs per row with no type match.
    pub(crate) fn encoder(&self, mode: KeyMode) -> PartEncoder<'_> {
        match self {
            Self::Values(values) => match mode {
                KeyMode::Join => Box::new(|row, out| encode_key_part(&values[row], out)),
                KeyMode::Group => Box::new(|row, out| {
                    encode_group_part(&values[row], out);
                    true
                }),
            },
            Self::Array { array, rows } => array_encoder(array, rows.as_deref(), mode),
        }
    }
}

/// The part of a NULL row: no key for a join, the NULL byte for a group.
fn absent(mode: KeyMode, out: &mut Vec<u8>) -> bool {
    match mode {
        KeyMode::Join => false,
        KeyMode::Group => {
            out.push(GROUP_NULL);
            true
        }
    }
}

/// An encoder over a typed array: resolves the pick and NULL, then calls
/// `present` for a value.
fn typed_encoder<'a, A: Array + 'a>(
    array: &'a A,
    rows: Option<&'a [u32]>,
    mode: KeyMode,
    present: impl Fn(&A, usize, &mut Vec<u8>) + 'a,
) -> PartEncoder<'a> {
    Box::new(move |row, out| {
        let index = match rows {
            None => row,
            Some(rows) => match rows[row] {
                PICKED_NULL => return absent(mode, out),
                index => index as usize,
            },
        };
        if array.is_null(index) {
            return absent(mode, out);
        }
        present(array, index, out);
        true
    })
}

fn array_encoder<'a>(
    array: &'a ArrayRef,
    rows: Option<&'a [u32]>,
    mode: KeyMode,
) -> PartEncoder<'a> {
    let any = array.as_any();
    let join = mode == KeyMode::Join;
    if let Some(a) = any.downcast_ref::<Int32Array>() {
        typed_encoder(a, rows, mode, move |a, i, out| match join {
            true => encode_int(i64::from(a.value(i)), out),
            false => group_int32(a.value(i), out),
        })
    } else if let Some(a) = any.downcast_ref::<Int64Array>() {
        typed_encoder(a, rows, mode, move |a, i, out| match join {
            true => encode_int(a.value(i), out),
            false => group_int64(a.value(i), out),
        })
    } else if let Some(a) = any.downcast_ref::<Float64Array>() {
        typed_encoder(a, rows, mode, move |a, i, out| match join {
            true => put_float(a.value(i), out),
            false => group_float(a.value(i), out),
        })
    } else if let Some(a) = any.downcast_ref::<BooleanArray>() {
        typed_encoder(a, rows, mode, move |a, i, out| match join {
            true => put_bool(a.value(i), out),
            false => group_bool(a.value(i), out),
        })
    } else if let Some(a) = any.downcast_ref::<StringArray>() {
        // An Arrow text array is always Varchar (a Char column is a list).
        typed_encoder(a, rows, mode, move |a, i, out| match join {
            true => put_text(a.value(i), out),
            false => group_varchar(a.value(i), out),
        })
    } else if let Some(a) = any.downcast_ref::<BinaryArray>() {
        typed_encoder(a, rows, mode, move |a, i, out| match join {
            true => put_bytes(a.value(i), out),
            false => group_bytes(a.value(i), out),
        })
    } else if any.downcast_ref::<NullArray>().is_some() {
        Box::new(move |_, out| absent(mode, out))
    } else {
        unreachable!("a batch holds only the arrays `arrow_column` builds")
    }
}

/// Row `row` of `array` as `column_values` gives it.
fn arrow_value(array: &ArrayRef, row: usize) -> Value {
    let any = array.as_any();
    if array.is_null(row) && any.downcast_ref::<NullArray>().is_none() {
        return Value::Null;
    }
    if let Some(a) = any.downcast_ref::<Int32Array>() {
        Value::Int32(a.value(row))
    } else if let Some(a) = any.downcast_ref::<Int64Array>() {
        Value::Int64(a.value(row))
    } else if let Some(a) = any.downcast_ref::<Float64Array>() {
        Value::Float8(Float8(a.value(row)))
    } else if let Some(a) = any.downcast_ref::<BooleanArray>() {
        Value::Boolean(a.value(row))
    } else if let Some(a) = any.downcast_ref::<StringArray>() {
        Value::Varchar(a.value(row).to_owned())
    } else if let Some(a) = any.downcast_ref::<BinaryArray>() {
        Value::Bytes(a.value(row).to_vec())
    } else if any.downcast_ref::<NullArray>().is_some() {
        Value::Null
    } else {
        unreachable!("a batch holds only the arrays `arrow_column` builds")
    }
}

fn encode_int(n: i64, out: &mut Vec<u8>) {
    out.push(TAG_INT);
    out.extend_from_slice(&n.to_be_bytes());
}

fn encode_len_prefixed(tag: u8, bytes: &[u8], out: &mut Vec<u8>) {
    let len = u32::try_from(bytes.len()).expect("a key part is under 4 GiB");
    out.push(tag);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(bytes);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::batch::Batch;
    use crate::execution::operators::join::normalized_key;
    use crate::execution::test_util::picked_forms;
    use crate::types::{Decimal, Float8};
    use proptest::prelude::*;

    fn dec(mantissa: i128, scale: u8) -> Value {
        Value::Decimal(Decimal::from_i128_with_scale(mantissa, scale).unwrap())
    }

    /// Small domains on purpose, so random pairs often collide or nearly do:
    /// the same number as Int32/Int64/Decimal at several scales, both float
    /// zeros and NaNs, text with and without trailing spaces, Char against
    /// Varchar, empty strings, Date against Timestamp.
    fn value_strategy() -> impl Strategy<Value = Value> {
        let text = prop::sample::select(vec!["", " ", "a", "a ", "ab", "b", "c", "bc"]);
        prop_oneof![
            (-2i32..3).prop_map(Value::Int32),
            (-2i64..3).prop_map(Value::Int64),
            prop::sample::select(vec![i64::MAX, i64::MIN, i64::from(i32::MAX)])
                .prop_map(Value::Int64),
            text.clone().prop_map(|s| Value::Varchar(s.to_string())),
            text.prop_map(|s| Value::Char(s.to_string())),
            prop::sample::select(vec![vec![], vec![0u8], vec![0, 0], vec![1], vec![97]])
                .prop_map(Value::Bytes),
            (-30i128..30, 0u8..4).prop_map(|(m, s)| dec(m * 10, s)),
            (-2i128..3, 0u8..4).prop_map(|(m, s)| dec(m * 10i128.pow(u32::from(s)), s)),
            prop::sample::select(vec![
                dec(i128::from(i64::MAX) + 1, 0),
                dec(i128::from(i64::MIN) - 1, 0),
                dec(i128::from(i64::MAX) * 10, 1),
                dec(10i128.pow(37), 5),
                dec(15, 1),
                dec(150, 2),
            ]),
            (-2i64..3).prop_map(Value::Timestamp),
            any::<bool>().prop_map(Value::Boolean),
            Just(Value::Null),
            (-2i32..3).prop_map(Value::Date),
            prop::sample::select(vec![
                0.0,
                -0.0,
                1.0,
                -1.0,
                f64::NAN,
                -f64::NAN,
                f64::from_bits(0x7ff8_0000_0000_0001),
                f64::INFINITY,
                f64::NEG_INFINITY,
            ])
            .prop_map(|f| Value::Float8(Float8(f))),
        ]
    }

    fn row_pair() -> impl Strategy<Value = (Vec<Value>, Vec<Value>)> {
        prop::collection::vec(value_strategy(), 1..=4).prop_flat_map(|a| {
            let len = a.len();
            // Half the time, derive the second row from the first by
            // re-drawing each part with probability 1/4, so whole rows match.
            let redrawn = prop::collection::vec((0u8..4, value_strategy()), len).prop_map({
                let a = a.clone();
                move |draws| {
                    a.iter()
                        .zip(draws)
                        .map(|(keep, (roll, fresh))| if roll == 0 { fresh } else { keep.clone() })
                        .collect::<Vec<_>>()
                }
            });
            let independent = prop::collection::vec(value_strategy(), len);
            (Just(a), prop_oneof![redrawn, independent])
        })
    }

    fn bytes_of(row: &[Value]) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        encode_key(row.iter(), &mut out).map(|()| out)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(20_000))]

        /// Path 4. Byte equality equals `normalized_key` equality; a NULL part
        /// gives no key in both.
        #[test]
        fn byte_key_equality_matches_normalized_key((a, b) in row_pair()) {
            let (key_a, key_b) = (normalized_key(a.iter().cloned()), normalized_key(b.iter().cloned()));
            let (bytes_a, bytes_b) = (bytes_of(&a), bytes_of(&b));
            prop_assert_eq!(key_a.is_some(), bytes_a.is_some());
            prop_assert_eq!(key_b.is_some(), bytes_b.is_some());
            if let (Some(ka), Some(kb), Some(ba), Some(bb)) = (key_a, key_b, bytes_a, bytes_b) {
                prop_assert_eq!(ka == kb, ba == bb, "a={:?} b={:?}", a, b);
            }
        }
    }

    fn split_text_row() -> impl Strategy<Value = Vec<Value>> {
        let part = prop_oneof![
            prop::sample::select(vec![
                "", "a", "b", "ab", "ba", "aab", "\u{2}", "a\u{2}b", "\u{2}b"
            ])
            .prop_map(|s| Value::Varchar(s.to_string())),
            prop::sample::select(vec![vec![], vec![1u8], vec![1, 2], vec![2]])
                .prop_map(Value::Bytes),
        ];
        prop::collection::vec(part, 1..=4)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(20_000))]

        /// Path 4. Rows of short strings and bytes, so different splits of
        /// the same characters (`("ab","c")` against `("a","bc")`) are common.
        #[test]
        fn text_splits_match_normalized_key(a in split_text_row(), b in split_text_row()) {
            let same_key = normalized_key(a.iter().cloned()) == normalized_key(b.iter().cloned());
            prop_assert_eq!(same_key, bytes_of(&a) == bytes_of(&b), "a={:?} b={:?}", a, b);
        }
    }

    fn group_bytes_of(row: &[Value]) -> Vec<u8> {
        let mut out = Vec::new();
        for part in row {
            encode_group_part(part, &mut out);
        }
        out
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(20_000))]

        /// Path 4. Group key bytes are equal exactly when the rows are equal
        /// under `Value`'s `Eq` (what the maps keyed by `Vec<Value>` used),
        /// NULL parts included. Independent of the join encoder.
        #[test]
        fn group_bytes_equality_matches_value_eq((a, b) in row_pair()) {
            prop_assert_eq!(a == b, group_bytes_of(&a) == group_bytes_of(&b), "a={:?} b={:?}", a, b);
        }

        #[test]
        fn group_text_splits_match_value_eq(a in split_text_row(), b in split_text_row()) {
            prop_assert_eq!(a == b, group_bytes_of(&a) == group_bytes_of(&b), "a={:?} b={:?}", a, b);
        }
    }

    /// One column of `rows` values of a random type (Arrow types, all NULL,
    /// and Char, a list column), values drawn from small edge-case domains.
    fn column_of(rows: usize) -> impl Strategy<Value = Vec<Value>> {
        let nullable = |value: BoxedStrategy<Value>| {
            prop::collection::vec(prop_oneof![1 => Just(Value::Null), 4 => value], rows)
        };
        let text = prop::sample::select(vec!["", " ", "a", "a ", "é", "日本", "ab", "\u{0}"]);
        prop_oneof![
            nullable(
                prop::sample::select(vec![i32::MIN, -1, 0, 1, i32::MAX])
                    .prop_map(Value::Int32)
                    .boxed()
            ),
            nullable(
                prop::sample::select(vec![i64::MIN, -1, 0, 1, i64::from(i32::MAX), i64::MAX])
                    .prop_map(Value::Int64)
                    .boxed()
            ),
            nullable(
                prop::sample::select(vec![
                    0.0,
                    -0.0,
                    1.5,
                    f64::NAN,
                    -f64::NAN,
                    f64::from_bits(0x7ff8_0000_0000_0001),
                    f64::from_bits(0xfff0_0000_0000_0002),
                    f64::INFINITY,
                    f64::MIN,
                ])
                .prop_map(|f| Value::Float8(Float8(f)))
                .boxed()
            ),
            nullable(text.clone().prop_map(|s| Value::Varchar(s.into())).boxed()),
            nullable(text.prop_map(|s| Value::Char(s.into())).boxed()),
            nullable(any::<bool>().prop_map(Value::Boolean).boxed()),
            nullable(
                prop::sample::select(vec![vec![], vec![0u8], vec![0, 0], vec![255]])
                    .prop_map(Value::Bytes)
                    .boxed()
            ),
            Just(vec![Value::Null; rows]),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(5_000))]

        /// Path 4 (DB-97). For columns of every Arrow type (and a Char list
        /// column), in random picked forms, with several columns per key: the
        /// bytes from the array encoder equal the bytes from the value
        /// encoder on `column_values`, row for row, for the join and the group
        /// encoding, including the NULL rule (join: no key; group: a byte),
        /// and `KeySource::value` equals `column_values`.
        #[test]
        fn array_encoders_match_value_encoders(
            columns in (0usize..40).prop_flat_map(|rows| prop::collection::vec(column_of(rows), 1..=3)),
            seed in any::<u64>(),
        ) {
            let rows = columns[0].len();
            let batch = Batch::from_columns(
                columns.into_iter().map(Column::from_values).collect(),
                rows,
            );
            let columns = picked_forms(batch, seed).into_columns();
            let values: Vec<Vec<Value>> =
                columns.iter().map(|c| column_values(c.clone())).collect();
            let sources: Vec<KeySource> = columns.iter().map(KeySource::new).collect();
            let join: Vec<_> = sources.iter().map(|s| s.encoder(KeyMode::Join)).collect();
            let group: Vec<_> = sources.iter().map(|s| s.encoder(KeyMode::Group)).collect();
            for row in 0..rows {
                let parts: Vec<Value> = values.iter().map(|c| c[row].clone()).collect();
                // Join: every part is encoded, as `BatchHashJoin::keys` does;
                // the span is empty when any part is NULL.
                let (mut from_array, mut from_value) = (Vec::new(), Vec::new());
                let array_ok = join.iter().fold(true, |ok, e| e(row, &mut from_array) && ok);
                let value_ok = parts.iter().fold(true, |ok, p| encode_key_part(p, &mut from_value) && ok);
                prop_assert_eq!(array_ok, value_ok, "row {} {:?}", row, parts);
                prop_assert_eq!(&from_array, &from_value, "join row {} {:?}", row, parts);
                let (mut from_array, mut from_value) = (Vec::new(), Vec::new());
                for e in &group {
                    prop_assert!(e(row, &mut from_array));
                }
                for p in &parts {
                    encode_group_part(p, &mut from_value);
                }
                prop_assert_eq!(&from_array, &from_value, "group row {} {:?}", row, parts);
                for (source, column) in sources.iter().zip(&values) {
                    prop_assert_eq!(source.len(), rows);
                    prop_assert_eq!(
                        bincode::serialize(&source.value(row)).unwrap(),
                        bincode::serialize(&column[row]).unwrap()
                    );
                }
            }
        }
    }

    #[test]
    fn multi_part_keys_are_unambiguous() {
        let s = |x: &str| Value::Varchar(x.to_string());
        assert_ne!(bytes_of(&[s("ab"), s("c")]), bytes_of(&[s("a"), s("bc")]));
        assert_eq!(bytes_of(&[Value::Null]), None);
        assert_eq!(bytes_of(&[s("a"), Value::Null, s("b")]), None);
    }

    #[test]
    fn known_equalities() {
        let eq = |a: Value, b: Value| assert_eq!(bytes_of(&[a]), bytes_of(&[b]));
        eq(Value::Int32(7), Value::Int64(7));
        eq(dec(100, 2), Value::Int64(1));
        eq(dec(10, 1), dec(100, 2));
        eq(Value::Float8(Float8(0.0)), Value::Float8(Float8(-0.0)));
        eq(Value::Char("a ".into()), Value::Varchar("a ".into()));
        assert_ne!(
            bytes_of(&[Value::Char("a ".into())]),
            bytes_of(&[Value::Varchar("a".into())])
        );
        assert_ne!(
            bytes_of(&[Value::Date(1)]),
            bytes_of(&[Value::Timestamp(1)])
        );
        assert_ne!(
            bytes_of(&[Value::Float8(Float8(1.0))]),
            bytes_of(&[Value::Int64(1)])
        );
    }
}
