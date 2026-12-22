//! DB-95, paths 1 and 4: batch sort, limit and row number against the row
//! operators, over inputs built to hit what the general contract list
//! (`batch_operators/tests.rs`, which holds these operators too) rarely
//! draws: equal keys with a payload that tells the rows apart (stability),
//! the float values that order differently in Arrow (NaN, -0.0), long
//! partitions across the 1024 row border, and limits at the border.
//!
//! HOW: the rows have a small key domain (so keys repeat) and a last column
//! that holds the row's input position. The row operator reads the same rows
//! through a row source; the batch operator reads them cut into batches in
//! random picked forms (`picked_forms`). The rows (exact bytes: variants and
//! float bits) and the failure must be the same (decision 123: which error is
//! not part of the contract).

use proptest::prelude::*;

use crate::catalog::{ColumnDef, Schema, TableId};
use crate::execution::batch::{BatchOperator, BATCH_ROW_COUNT_MAX};
use crate::execution::batch_operators::tests::{
    drain_batches, drain_rows, forms, BatchSource, RowSource,
};
use crate::execution::batch_sort::{BatchLimit, BatchRowNumber, BatchSort};
use crate::execution::{Executor, Limit, RowNumber, Sort, SortDir, Tuple};
use crate::types::{ColumnType, Float8, Value};

pub(crate) fn schema_of(types: &[ColumnType]) -> Schema {
    Schema {
        name: "t".into(),
        table_id: TableId(1),
        columns: types
            .iter()
            .enumerate()
            .map(|(index, ty)| ColumnDef {
                name: format!("c{index}"),
                ty: *ty,
                nullable: true,
                default: None,
            })
            .collect(),
        primary_key: vec![],
    }
}

/// Rows in batches, and whether the source fails after them.
#[derive(Clone, Debug)]
pub(crate) struct Source {
    pub(crate) batches: Vec<Vec<Tuple>>,
    pub(crate) fails: bool,
    pub(crate) forms: Option<u64>,
    pub(crate) schema: Schema,
}

impl Source {
    pub(crate) fn rows(&self) -> Box<dyn Executor> {
        Box::new(RowSource {
            rows: self.batches.concat().into_iter(),
            fails: self.fails,
            schema: self.schema.clone(),
        })
    }

    pub(crate) fn batches(&self) -> Box<dyn BatchOperator> {
        Box::new(BatchSource {
            batches: self.batches.clone().into_iter(),
            fails: self.fails,
            forms: self.forms,
            schema: self.schema.clone(),
        })
    }

    /// The contract: both forms fail together, and give the same rows when
    /// they do not.
    pub(crate) fn check(
        &self,
        row: Box<dyn Executor>,
        mut batch: Box<dyn BatchOperator>,
    ) -> Result<(), TestCaseError> {
        prop_assert_eq!(row.schema().columns.len(), batch.schema().columns.len());
        let (expected, got) = (drain_rows(row), drain_batches(&mut *batch));
        prop_assert_eq!(got.1, expected.1, "failure");
        prop_assert!(expected.1 || got.0 == expected.0, "rows differ");
        Ok(())
    }
}

/// The row counts that sit on the batch border, and a few small ones.
pub(crate) fn row_count() -> impl Strategy<Value = usize> {
    let max = BATCH_ROW_COUNT_MAX;
    prop_oneof![
        Just(0),
        Just(1),
        Just(max - 1),
        Just(max),
        Just(max + 1),
        Just(2 * max),
        Just(2 * max + 1),
        2..40usize,
    ]
}

pub(crate) fn batch_size() -> impl Strategy<Value = usize> {
    prop_oneof![Just(BATCH_ROW_COUNT_MAX), 1..=BATCH_ROW_COUNT_MAX]
}

/// Float keys that repeat: the values Arrow and the engine order alike or
/// differently (NaN of either sign, -0.0 and 0.0, infinities), and NULL.
fn float_key() -> impl Strategy<Value = Value> {
    prop_oneof![
        2 => Just(Value::Null),
        1 => Just(Value::Float8(Float8(f64::NAN))),
        1 => Just(Value::Float8(Float8(-f64::NAN))),
        2 => Just(Value::Float8(Float8(0.0))),
        2 => Just(Value::Float8(Float8(-0.0))),
        1 => Just(Value::Float8(Float8(f64::INFINITY))),
        1 => Just(Value::Float8(Float8(f64::NEG_INFINITY))),
        2 => (-2..=2i32).prop_map(|n| Value::Float8(Float8(f64::from(n)))),
    ]
}

fn int_key(domain: i32) -> impl Strategy<Value = Value> {
    prop_oneof![1 => Just(Value::Null), 5 => (0..domain).prop_map(Value::Int32)]
}

fn text_key() -> impl Strategy<Value = Value> {
    prop_oneof![
        1 => Just(Value::Null),
        4 => proptest::sample::select(vec!["", "a", "b", "ab", "B"]).prop_map(|t| Value::Varchar(t.into())),
    ]
}

/// Columns: an int key, a float key, a text key, and the input position.
pub(crate) fn key_schema() -> Schema {
    schema_of(&[
        ColumnType::Int32,
        ColumnType::Float8,
        ColumnType::Varchar(u16::MAX),
        ColumnType::Int64,
    ])
}

/// A source of key rows. With `sorted`, the rows come ordered by the int key
/// (so partitions run long); the position column is set after that.
fn key_source(int_domain: i32) -> impl Strategy<Value = Source> {
    (
        row_count(),
        batch_size(),
        any::<bool>(),
        forms(),
        any::<bool>(),
    )
        .prop_flat_map(move |(count, size, fails, forms, sorted)| {
            let row = (int_key(int_domain), float_key(), text_key());
            proptest::collection::vec(row, count).prop_map(move |mut keys| {
                if sorted {
                    keys.sort_by_key(|(int, _, _)| match int {
                        Value::Int32(v) => (0, *v),
                        _ => (1, 0),
                    });
                }
                let rows: Vec<Tuple> = keys
                    .into_iter()
                    .enumerate()
                    .map(|(position, (a, b, c))| vec![a, b, c, Value::Int64(position as i64)])
                    .collect();
                Source {
                    batches: rows.chunks(size).map(<[Tuple]>::to_vec).collect(),
                    fails,
                    forms,
                    schema: key_schema(),
                }
            })
        })
}

fn direction() -> impl Strategy<Value = SortDir> {
    prop_oneof![Just(SortDir::Asc), Just(SortDir::Desc)]
}

// WHAT: `BatchSort` gives the row sort's rows, in its order. WHY (path 4):
// rule 6 of the design (Arrow's sort is unstable and orders floats by total
// order); the batch sort must keep the row comparator, NULL order (last under
// ASC, first under DESC) and stability. HOW: keys from a domain of 3 ints, 9
// floats (NaN, -NaN, -0.0, 0.0, infinities, NULL) and 5 texts, so keys repeat;
// the last column is the input position, which stays in input order among
// equal keys only if the sort is stable. One to four keys in random
// directions over the key columns, and the position column too (a total
// order), batches of 1 to 1024 rows in random picked forms, counts around the
// 1024 row border (and zero), and a source that may fail after its rows.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn sort_equals_the_row_sort(
        source in key_source(3),
        keys in proptest::collection::vec((0..4usize, direction()), 1..5),
    ) {
        let row = Sort::new(source.rows(), keys.clone()).unwrap();
        let batch = BatchSort::new(source.batches(), keys).unwrap();
        source.check(Box::new(row), Box::new(batch))?;
    }
}

// WHAT: a sort of rows in a known order gives the order the standard says:
// the check against the row sort above only shows equality, so this pins the
// order itself. WHY: if both forms shared a wrong order the equality test
// would pass; ASC puts NULL last and DESC first. HOW: seven rows with an int
// key and a position, sorted by hand.
#[test]
fn sort_orders_nulls_and_keeps_equal_keys_in_input_order() {
    let int = |v: Option<i32>| v.map_or(Value::Null, Value::Int32);
    let keys = [Some(2), None, Some(1), Some(2), None, Some(1), Some(0)];
    let rows: Vec<Tuple> = keys
        .iter()
        .enumerate()
        .map(|(i, k)| vec![int(*k), Value::Int64(i as i64)])
        .collect();
    let schema = schema_of(&[ColumnType::Int32, ColumnType::Int64]);
    let sorted = |dir| {
        let input = Box::new(BatchSource {
            batches: vec![rows.clone()].into_iter(),
            fails: false,
            forms: None,
            schema: schema.clone(),
        });
        let mut sort = BatchSort::new(input, vec![(0, dir)]).unwrap();
        let mut out: Vec<Tuple> = Vec::new();
        while let Some(batch) = sort.next_batch().unwrap() {
            out.extend(batch.into_rows());
        }
        out.iter()
            .map(|row| match row[1] {
                Value::Int64(position) => position,
                _ => unreachable!(),
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(sorted(SortDir::Asc), vec![6, 2, 5, 0, 3, 1, 4]);
    assert_eq!(sorted(SortDir::Desc), vec![1, 4, 0, 3, 2, 5, 6]);
}

// WHAT: `BatchLimit` gives the first `n` rows of its input, for `n` inside a
// batch, exactly at a batch border, past the end, and zero. WHY (path 4): the
// cut of the batch that crosses the limit is the one place a batch limit can
// give one row too many or too few; LIMIT 0 and a spent budget must not pull
// the input (a failing source after the last row must not fail a limit that
// the rows already satisfy). HOW: counts around the border, limits at 0, 1,
// the border, one either side of it, and the count; sources that may fail
// after their rows; random picked forms.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn limit_equals_the_row_limit(
        source in key_source(3),
        limit in prop_oneof![
            Just(0usize), Just(1), Just(1023), Just(1024), Just(1025), Just(2048),
            Just(2049), 0..60usize,
        ],
    ) {
        let row = Limit::new(source.rows(), limit);
        let batch = BatchLimit::new(source.batches(), limit);
        source.check(Box::new(row), Box::new(batch))?;
    }
}

// WHAT: after a limit is spent the input is not pulled again. WHY: the row
// `Limit` documents `LIMIT 0` as a zero-cost short circuit; a batch limit
// that pulls first would run an input the row model never starts. HOW: an
// input that fails on its first pull, under LIMIT 0 (gives no rows, no
// error), and a one-batch input under a limit it fills, which then ends on
// the next call although the input would fail.
#[test]
fn a_spent_limit_does_not_pull_its_input() {
    let schema = schema_of(&[ColumnType::Int32]);
    let failing = |batches: Vec<Vec<Tuple>>| {
        Box::new(BatchSource {
            batches: batches.into_iter(),
            fails: true,
            forms: None,
            schema: schema.clone(),
        })
    };
    let mut zero = BatchLimit::new(failing(vec![]), 0);
    assert!(zero.next_batch().unwrap().is_none());
    let rows: Vec<Tuple> = (0..5).map(|i| vec![Value::Int32(i)]).collect();
    let mut five = BatchLimit::new(failing(vec![rows]), 5);
    assert_eq!(five.next_batch().unwrap().unwrap().row_count(), 5);
    assert!(five.next_batch().unwrap().is_none());
    assert!(five.next_batch().unwrap().is_none());
    let mut more = BatchLimit::new(failing(vec![vec![vec![Value::Int32(1)]]]), 2);
    assert_eq!(more.next_batch().unwrap().unwrap().row_count(), 1);
    assert!(more.next_batch().is_err(), "the input fails after its rows");
}

// WHAT: `BatchRowNumber` numbers rows as the row form does: from 1 in each
// run of equal partition keys, with NULL equal to NULL, across batch borders.
// WHY (path 4): the count and the previous key carry over from one batch to
// the next, and a run may start or end exactly at the border. HOW: no, one or
// two partition columns over the key columns (int, float with NaN and -0.0,
// text), rows in random order or sorted by the int key (long runs, so a run
// crosses 1024), counts around the border, random picked forms.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn row_number_equals_the_row_form(
        source in key_source(3),
        partition in proptest::collection::vec(0..3usize, 0..3),
    ) {
        let row = RowNumber::new(source.rows(), partition.clone());
        let batch = BatchRowNumber::new(source.batches(), partition);
        source.check(Box::new(row), Box::new(batch))?;
    }
}

// WHAT: a run of one partition longer than a batch is numbered 1, 2, 3, ...
// through the border. WHY: the random test above makes long runs only by
// sorting; this pins the numbers themselves, so a counter that restarts per
// batch fails by value. HOW: 2500 rows with one partition key, three
// batches, the numbers read back.
#[test]
fn row_number_counts_through_the_batch_border() {
    let rows: Vec<Tuple> = (0..2500).map(|_| vec![Value::Int32(7)]).collect();
    let schema = schema_of(&[ColumnType::Int32]);
    let input = Box::new(BatchSource {
        batches: rows
            .chunks(BATCH_ROW_COUNT_MAX)
            .map(<[Tuple]>::to_vec)
            .collect::<Vec<_>>()
            .into_iter(),
        fails: false,
        forms: None,
        schema,
    });
    let mut op = BatchRowNumber::new(input, vec![0]);
    let mut numbers = Vec::new();
    while let Some(batch) = op.next_batch().unwrap() {
        numbers.extend(batch.into_rows().into_iter().map(|row| row[1].clone()));
    }
    let expected: Vec<Value> = (1..=2500).map(Value::Int64).collect();
    assert_eq!(numbers, expected);
}

// An empty `Batch` never reaches the sort's output; the contract list checks
// batch sizes through `drain_batches`. Kept here as a unit check of a sort
// of no rows: no batch, and a second call is still `None`.
#[test]
fn sort_of_no_rows_is_empty_and_stays_empty() {
    let mut sort = BatchSort::new(
        Box::new(BatchSource {
            batches: Vec::new().into_iter(),
            fails: false,
            forms: None,
            schema: key_schema(),
        }),
        vec![(0, SortDir::Asc)],
    )
    .unwrap();
    assert!(sort.next_batch().unwrap().is_none());
    assert!(sort.next_batch().unwrap().is_none());
}
