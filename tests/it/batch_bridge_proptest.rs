//! DB-79, path 4: the batch model's bridges carry any rows unchanged.
//!
//! WHAT: rows -> `RowToBatch` -> `BatchToRow` -> rows gives back the same
//! rows, in order, with the same `Value` variant and the same float bits.
//! WHY: in step 1 every operator of `ExecModel::Batch` runs behind these
//! bridges, so a value the bridge changes is a wrong answer in every plan.
//! HOW: proptest draws a row width, a kind per column (one `Value` variant,
//! or any mix), NULLs at random, and a row count that is often on a batch
//! boundary (0, 1023, 1024, 1025, 2048, 2049). Equality is on the bincode
//! bytes, which `Value`'s own `==` would blur (it merges -0.0 and 0.0, and
//! NaN payloads).

use proptest::prelude::*;

use interchangedb::catalog::{Schema, TableId};
use interchangedb::execution::batch::{BatchToRow, RowToBatch, BATCH_ROW_COUNT_MAX};
use interchangedb::execution::{Executor, Tuple};
use interchangedb::types::{Decimal, Float8, Value};

/// Yields owned rows in order.
struct Rows {
    rows: std::vec::IntoIter<Tuple>,
    schema: Schema,
}

impl Executor for Rows {
    fn next(&mut self) -> interchangedb::Result<Option<Tuple>> {
        Ok(self.rows.next())
    }

    fn schema(&self) -> &Schema {
        &self.schema
    }
}

/// One value of column kind `kind` (0..=10); kind 11 is any of them.
fn value(kind: u8) -> BoxedStrategy<Value> {
    match kind {
        0 => any::<i32>().prop_map(Value::Int32).boxed(),
        1 => any::<i64>().prop_map(Value::Int64).boxed(),
        2 => prop_oneof![
            any::<u64>().prop_map(f64::from_bits),
            Just(-0.0),
            Just(f64::NAN),
            Just(f64::INFINITY),
            Just(f64::NEG_INFINITY),
        ]
        .prop_map(|x| Value::Float8(Float8(x)))
        .boxed(),
        3 => any::<bool>().prop_map(Value::Boolean).boxed(),
        4 => ".{0,8}".prop_map(Value::Varchar).boxed(),
        5 => ".{0,8}".prop_map(Value::Char).boxed(),
        6 => proptest::collection::vec(any::<u8>(), 0..8)
            .prop_map(Value::Bytes)
            .boxed(),
        7 => (any::<i64>(), 0..=Decimal::MAX_SCALE)
            .prop_map(|(mantissa, scale)| {
                Value::Decimal(Decimal::from_i64_with_scale(mantissa, scale))
            })
            .boxed(),
        8 => any::<i32>().prop_map(Value::Date).boxed(),
        9 => any::<i64>().prop_map(Value::Timestamp).boxed(),
        10 => Just(Value::Null).boxed(),
        _ => (0..=10u8).prop_flat_map(value).boxed(),
    }
}

/// A value of `kind`, or NULL one time in four.
fn cell(kind: u8) -> BoxedStrategy<Value> {
    prop_oneof![1 => Just(Value::Null), 3 => value(kind)].boxed()
}

fn rows() -> impl Strategy<Value = Vec<Tuple>> {
    let max = BATCH_ROW_COUNT_MAX;
    let count = prop_oneof![
        Just(0),
        Just(max - 1),
        Just(max),
        Just(max + 1),
        Just(2 * max),
        Just(2 * max + 1),
        0..=(2 * max + 1),
    ];
    (proptest::collection::vec(0..=11u8, 0..4), count).prop_flat_map(|(kinds, count)| {
        let row: Vec<BoxedStrategy<Value>> = kinds.iter().map(|&kind| cell(kind)).collect();
        proptest::collection::vec(row, count)
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]
    #[test]
    fn bridges_give_back_every_row_exactly(rows in rows()) {
        let width = rows.first().map_or(0, Vec::len);
        let schema = Schema {
            name: "t".into(),
            table_id: TableId(0),
            columns: vec![],
            primary_key: vec![],
        };
        let source = Rows { rows: rows.clone().into_iter(), schema };
        let mut bridged = BatchToRow::new(Box::new(RowToBatch::new(Box::new(source))));
        let mut back = Vec::new();
        while let Some(row) = bridged.next().unwrap() {
            prop_assert_eq!(row.len(), width);
            back.push(row);
        }
        prop_assert!(bridged.next().unwrap().is_none());
        prop_assert_eq!(bincode::serialize(&back).unwrap(), bincode::serialize(&rows).unwrap());
    }
}
