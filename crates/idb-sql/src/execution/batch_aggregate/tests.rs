//! DB-86, paths 1 and 4: the batch hash aggregate against the row
//! `HashAggregate`.
//!
//! WHAT, the contract: over the same input, the batch aggregate fails
//! exactly when the row aggregate fails (an `Err`, or a fault left in the
//! cast fault cell); when neither fails, it gives the row aggregate's rows,
//! exact bytes, in canonical key order. The one freedom: groups whose keys
//! compare equal but are not equal (Int32(5) and Int64(5)) come out in the
//! row form's `HashMap` order, which is random, so both outputs are put in
//! one order for those ties before they are compared. Every batch holds 1 to
//! 1024 rows.
//! WHY: frames are compared byte for byte, and an aggregate is where a
//! changed NULL rule, sum, tie or group shows.
//! HOW: proptest draws rows over `(k1, k2, v, d, s, f, b)`: `k1` mixed
//! Int32 and Int64 from a small or a large domain (so up to 3000 groups that
//! span batches), `k2` floats with -0.0, 0.0, NaN and infinity, `v` mixed
//! integers, `d` Decimal, `s` text, `f`
//! floats, `b` booleans; NULL in every column. In one case in four, `v` is
//! near i64::MAX one time in twenty (SUM overflows) and `s` is a text that
//! a CAST to INT fails on one time in eight. One to four aggregates of
//! every kind over these columns, GROUP BY none, one or two columns,
//! upstream batches of 1024 rows or a random size, and a source that may
//! fail after its rows.

use proptest::prelude::*;

use super::*;
use crate::catalog::{ColumnDef, TableId};
use crate::common::Error;
use crate::execution::batch_operators::tests::{
    drain_batches, drain_rows, forms, BatchSource, Outcome, RowSource,
};
use crate::execution::{Executor, HashAggregate};
use crate::sql::ir::expr::Expression;
use crate::sql::ir::logical::OrderDir;
use crate::types::{ColumnType, Decimal, Float8};

fn schema() -> Schema {
    let column = |name: &str, ty: ColumnType| ColumnDef {
        name: name.into(),
        ty,
        nullable: true,
        default: None,
    };
    Schema {
        name: "t".into(),
        table_id: TableId(1),
        columns: vec![
            column("k1", ColumnType::Int64),
            column("k2", ColumnType::Float8),
            column("v", ColumnType::Int64),
            column(
                "d",
                ColumnType::Decimal {
                    precision: 18,
                    scale: 2,
                },
            ),
            column("s", ColumnType::Varchar(8)),
            column("f", ColumnType::Float8),
            column("b", ColumnType::Boolean),
        ],
        primary_key: vec![],
    }
}

#[derive(Clone, Debug)]
struct Input {
    batches: Vec<Vec<Tuple>>,
    fails: bool,
    /// The seed of the batch source's column forms (`picked_forms`).
    forms: Option<u64>,
}

impl Input {
    fn rows(&self) -> Box<dyn Executor> {
        Box::new(RowSource {
            rows: self.batches.concat().into_iter(),
            fails: self.fails,
            schema: schema(),
        })
    }

    fn batches(&self) -> Box<dyn BatchOperator> {
        Box::new(BatchSource {
            batches: self.batches.clone().into_iter(),
            fails: self.fails,
            forms: self.forms,
            schema: schema(),
        })
    }
}

fn null_or(value: impl Strategy<Value = Value> + 'static) -> BoxedStrategy<Value> {
    prop_oneof![1 => Just(Value::Null), 5 => value].boxed()
}

fn input() -> impl Strategy<Value = Input> {
    let max = BATCH_ROW_COUNT_MAX;
    let count = prop_oneof![Just(0usize), Just(1), 2..60usize, Just(max + 1), Just(3000)];
    let size = prop_oneof![Just(max), 1..=max];
    let domain = prop_oneof![1..5i64, Just(2000)];
    // One case in four has values that fail: near-i64::MAX integers and the
    // text "x", so the other cases reach the end of long inputs.
    let faulty = proptest::bool::weighted(0.25);
    let fails = proptest::bool::weighted(0.125);
    (count, size, domain, any::<bool>(), fails, faulty, forms()).prop_flat_map(
        |(count, size, domain, mixed, fails, faulty, forms)| {
            let k1 = null_or((0..domain, any::<bool>()).prop_map(move |(x, wide)| {
                if wide && mixed {
                    Value::Int64(x)
                } else {
                    Value::Int32(x as i32)
                }
            }));
            let float = || {
                proptest::sample::select(vec![
                    -0.0,
                    0.0,
                    f64::NAN,
                    1.5,
                    -2.25,
                    f64::INFINITY,
                    f64::NEG_INFINITY,
                ])
                .prop_map(|x| Value::Float8(Float8(x)))
            };
            let v = null_or(prop_oneof![
                19 => (-1000i64..1000, any::<bool>()).prop_map(move |(x, narrow)| {
                    if narrow && mixed {
                        Value::Int32(x as i32)
                    } else {
                        Value::Int64(x)
                    }
                }),
                u32::from(faulty) => (0..3i64).prop_map(|x| Value::Int64(i64::MAX - x)),
            ]);
            let d = null_or(
                (-99_999i64..99_999)
                    .prop_map(|x| Value::Decimal(Decimal::from_i64_with_scale(x, 2))),
            );
            let s = null_or(prop_oneof![
                u32::from(faulty) => Just(Value::Varchar("x".into())),
                7 => (0..30i64).prop_map(|x| Value::Varchar(x.to_string())),
            ]);
            let b = null_or(any::<bool>().prop_map(Value::Boolean));
            let row = (k1, null_or(float()), v, d, s, null_or(float()), b)
                .prop_map(|(a, b, c, d, e, f, g)| vec![a, b, c, d, e, f, g]);
            proptest::collection::vec(row, count).prop_map(move |rows| Input {
                batches: rows.chunks(size).map(<[Tuple]>::to_vec).collect(),
                fails,
                forms,
            })
        },
    )
}

fn column(i: usize) -> Expression {
    Expression::Column(i)
}

/// `CAST(s AS INT)`: fails on the text "x".
fn cast_s() -> Expression {
    Expression::Cast {
        input: Box::new(column(4)),
        to: ColumnType::Int32,
    }
}

fn aggregate() -> impl Strategy<Value = AggregateFn> {
    let any_column = || (0..7usize).prop_map(column);
    let min_max_argument = || {
        prop_oneof![
            (0..7usize)
                .prop_filter("no boolean MIN", |&i| i != 6)
                .prop_map(column),
            Just(cast_s()),
        ]
    };
    let sum_argument = || prop_oneof![Just(column(2)), Just(column(3)), Just(cast_s())];
    let delimiter = prop_oneof![
        Just(Expression::Literal(Value::Varchar(",".into()))),
        Just(Expression::Literal(Value::Null)),
        Just(column(4)),
    ];
    let order_by = proptest::option::of(proptest::sample::select(vec![
        OrderDir::Asc,
        OrderDir::Desc,
    ]));
    prop_oneof![
        Just(AggregateFn::CountStar),
        any_column().prop_map(AggregateFn::Count),
        any_column().prop_map(AggregateFn::CountDistinct),
        sum_argument().prop_map(AggregateFn::Sum),
        sum_argument().prop_map(AggregateFn::Avg),
        min_max_argument().prop_map(AggregateFn::Min),
        min_max_argument().prop_map(AggregateFn::Max),
        Just(AggregateFn::BoolAnd(column(6))),
        Just(AggregateFn::BoolOr(column(6))),
        (delimiter, order_by).prop_map(|(delimiter, order_by)| AggregateFn::StringAgg {
            arg: column(4),
            delimiter,
            order_by: order_by.map(|dir| (column(0), dir)).into_iter().collect(),
        }),
    ]
}

fn group_by() -> impl Strategy<Value = Vec<usize>> {
    proptest::sample::select(vec![
        vec![],
        vec![0],
        vec![1],
        vec![0, 1],
        vec![4],
        vec![3],
        vec![0, 3, 4],
    ])
}

/// `rows` in canonical key order, ties of `compare_keys` put in one order by
/// their bytes (see the module doc).
fn canonical(rows: &[Tuple], key_count: usize) -> Vec<Vec<u8>> {
    let mut rows: Vec<&Tuple> = rows.iter().collect();
    rows.sort_by(|a, b| {
        compare_keys(&a[..key_count], &b[..key_count]).then_with(|| {
            bincode::serialize(a)
                .unwrap()
                .cmp(&bincode::serialize(b).unwrap())
        })
    });
    rows.iter()
        .map(|row| bincode::serialize(row).unwrap())
        .collect()
}

fn check(
    group_by: &[usize],
    aggregates: &[AggregateFn],
    input: &Input,
) -> std::result::Result<(), TestCaseError> {
    let row = HashAggregate::new(input.rows(), group_by.to_vec(), aggregates.to_vec());
    let batch = BatchHashAggregate::new(input.batches(), group_by.to_vec(), aggregates.to_vec());
    prop_assert_eq!(row.is_ok(), batch.is_ok());
    let (Ok(row), Ok(mut batch)) = (row, batch) else {
        return Ok(());
    };
    prop_assert_eq!(row.schema().columns.len(), batch.schema().columns.len());
    let expected: Outcome = drain_rows(Box::new(row));
    let got: Outcome = drain_batches(&mut batch);
    prop_assert_eq!(got.1, expected.1, "failure of {:?}", aggregates);
    if got.1 {
        return Ok(());
    }
    prop_assert!(
        batch.next_batch().unwrap().is_none(),
        "the end stays the end"
    );
    let expected: Vec<Tuple> = bincode::deserialize(&expected.0).unwrap();
    let got: Vec<Tuple> = bincode::deserialize(&got.0).unwrap();
    if group_by.is_empty() {
        prop_assert_eq!(got.len(), 1, "one row without GROUP BY");
    }
    let keys = group_by.len();
    prop_assert!(
        got.windows(2)
            .all(|pair| compare_keys(&pair[0][..keys], &pair[1][..keys]).is_le()),
        "groups in canonical key order"
    );
    prop_assert!(
        canonical(&got, keys) == canonical(&expected, keys),
        "rows of {:?}",
        aggregates
    );
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn the_batch_hash_aggregate_equals_the_row_hash_aggregate(
        group_by in group_by(),
        aggregates in proptest::collection::vec(aggregate(), 1..=4),
        input in input(),
    ) {
        check(&group_by, &aggregates, &input)?;
    }
}

fn int_rows(keys_values: &[(i64, i64)]) -> Vec<Tuple> {
    keys_values
        .iter()
        .map(|&(k, v)| {
            let mut row = vec![Value::Null; 7];
            row[0] = Value::Int64(k);
            row[2] = Value::Int64(v);
            row
        })
        .collect()
}

// WHAT: a new group past the limit fails with `GroupLimit` under batch, also
// when the groups come in two batches, and exactly the limit's number of
// groups does not; the default limit is `MAX_GROUP_COUNT`. WHY: the row form
// keeps this bound (rules section, "Limits"); the batch form must keep it,
// not grow without bound. HOW: the limit is lowered to 2, as the row test
// `group_count_over_the_limit_is_an_error` does; 2^20 groups is too many.
#[test]
fn the_group_limit_holds_under_batch() {
    let aggregate = |batches: Vec<Vec<Tuple>>| {
        let input = Input {
            batches,
            fails: false,
            forms: None,
        };
        let batch = BatchHashAggregate::new(input.batches(), vec![0], vec![AggregateFn::CountStar])
            .unwrap();
        assert_eq!(batch.group_limit, MAX_GROUP_COUNT);
        BatchHashAggregate {
            group_limit: 2,
            ..batch
        }
    };
    let mut over = aggregate(vec![
        int_rows(&[(1, 0), (2, 0)]),
        int_rows(&[(1, 0), (3, 0)]),
    ]);
    let error = over.next_batch().err().expect("a third group fails");
    assert!(matches!(error, Error::GroupLimit { limit: 2 }), "{error:?}");
    let mut at = aggregate(vec![
        int_rows(&[(1, 0), (2, 0)]),
        int_rows(&[(2, 0), (1, 0)]),
    ]);
    assert_eq!(at.next_batch().unwrap().unwrap().row_count(), 2);
}

// WHAT: a SUM whose partial sum leaves i64 fails, even when a later value
// brings the sum back, under batch as under the row form; the values of the
// group are split across two batches. WHY: rule 2; a sum taken in a wider
// type and checked at the end would give a number where the row form fails.
#[test]
fn a_sum_fails_where_a_partial_sum_overflows() {
    let input = Input {
        batches: vec![int_rows(&[(1, i64::MAX)]), int_rows(&[(1, 1), (1, -1)])],
        fails: false,
        forms: None,
    };
    for group_by in [vec![], vec![0]] {
        for aggregate in [AggregateFn::Sum(column(2)), AggregateFn::Avg(column(2))] {
            let row = HashAggregate::new(input.rows(), group_by.clone(), vec![aggregate.clone()]);
            let mut batch =
                BatchHashAggregate::new(input.batches(), group_by.clone(), vec![aggregate])
                    .unwrap();
            assert!(drain_rows(Box::new(row.unwrap())).1);
            assert!(drain_batches(&mut batch).1);
        }
    }
}

// DB-92, path 4. WHAT: GROUP BY keys of near-equal values give the groups of a
// reference that compares keys with `Value`'s `==`: Int32(1) and Int64(1) and
// Decimal 1.0 and 1.00 are four groups, Char and Varchar of one text are two,
// "a" and "a " are two, 0.0 and -0.0 one, every NaN one, NULL one.
// WHY: the group index is a map of key bytes (`encode_group_part`), so a part
// the encoder merges or splits wrongly changes the groups, and the row and
// batch aggregates share that encoder, so only a reference outside both can
// see it. HOW: rows of a number in `k1` and a text in `s`, drawn from small
// pools of near-equal values, grouped by both columns with COUNT(*); a nested
// loop over `==` makes the expected `(key, count)` pairs; both models must
// give the same set (output order is `compare_keys`, ties checked elsewhere).
fn near_equal_number() -> impl Strategy<Value = Value> {
    let dec = |m: i64, scale: u8| Value::Decimal(Decimal::from_i64_with_scale(m, scale));
    proptest::sample::select(vec![
        Value::Null,
        Value::Int32(1),
        Value::Int64(1),
        dec(10, 1),
        dec(100, 2),
        dec(15, 1),
        dec(150, 2),
        Value::Int32(0),
        Value::Float8(Float8(0.0)),
        Value::Float8(Float8(-0.0)),
        Value::Float8(Float8(f64::NAN)),
        Value::Float8(Float8(-f64::NAN)),
        Value::Float8(Float8(1.0)),
    ])
}

fn near_equal_text() -> impl Strategy<Value = Value> {
    let texts = ["", "a", "a ", " a", "ab"];
    proptest::sample::select(
        texts
            .iter()
            .flat_map(|t| [Value::Varchar((*t).into()), Value::Char((*t).into())])
            .chain([Value::Null])
            .collect::<Vec<_>>(),
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn groups_of_near_equal_keys_match_a_reference(
        keys in proptest::collection::vec((near_equal_number(), near_equal_text()), 0..300),
        size in 1..=BATCH_ROW_COUNT_MAX,
    ) {
        let rows: Vec<Tuple> = keys
            .iter()
            .map(|(number, text)| {
                let mut row = vec![Value::Null; 7];
                row[0] = number.clone();
                row[4] = text.clone();
                row
            })
            .collect();
        let mut expected: Vec<(Vec<Value>, i64)> = Vec::new();
        for (number, text) in &keys {
            let key = vec![number.clone(), text.clone()];
            match expected.iter_mut().find(|(k, _)| *k == key) {
                Some((_, count)) => *count += 1,
                None => expected.push((key, 1)),
            }
        }
        let sorted = |mut rows: Vec<Tuple>| {
            rows.sort_by_key(|row| format!("{row:?}"));
            rows
        };
        let expected = sorted(
            expected
                .into_iter()
                .map(|(mut key, count)| {
                    key.push(Value::Int64(count));
                    key
                })
                .collect(),
        );
        let input = Input {
            batches: rows.chunks(size).map(<[Tuple]>::to_vec).collect(),
            fails: false,
            forms: None,
        };
        let mut row_op =
            HashAggregate::new(input.rows(), vec![0, 4], vec![AggregateFn::CountStar]).unwrap();
        let mut got_rows = Vec::new();
        while let Some(row) = row_op.next().unwrap() {
            got_rows.push(row);
        }
        let mut batch_op =
            BatchHashAggregate::new(input.batches(), vec![0, 4], vec![AggregateFn::CountStar])
                .unwrap();
        let mut got_batches = Vec::new();
        while let Some(batch) = batch_op.next_batch().unwrap() {
            got_batches.extend(batch.into_rows());
        }
        prop_assert_eq!(sorted(got_rows), expected.clone(), "row aggregate");
        prop_assert_eq!(sorted(got_batches), expected, "batch aggregate");
    }
}
