//! DB-88, paths 1 and 4: the batch nested loop join against the row
//! `NestedLoopJoin`.
//!
//! WHAT, the contract: over the same two inputs, when the batch join ends
//! without an error, it gives the row join's rows (exact bytes) in the row
//! join's order, and the row join ends without an error too; when the row
//! join fails (a source, the inner drain at build, or the ON on some pair),
//! the batch join fails. Every batch it yields holds 1 to 1024 rows. Unlike
//! the hash join there is no case where the batch join may fail alone: both
//! forms evaluate the ON once per pair of the rows they are given, and the
//! kernels short-circuit AND and OR per row as the row evaluator does, so
//! this test asks for equal failure.
//! WHY: frames are compared byte for byte, so the batch join must keep the
//! row join's rows and order for inner joins, LEFT OUTER joins and cross
//! products.
//! HOW: proptest draws two inputs over `(k1, k2, v)`: `k1` a small number of
//! mixed numeric types (Int32, Int64, Decimal, Float8) or Int32 only, NULL
//! one time in six; `k2` a small Int32; `v` a text that a cast to INT turns
//! into a number and that fails the cast one time in eight. Few rows or none
//! on a side, or 1025 or 2049 rows on one side. The ON (or none) is a tree
//! of `<`, `<>`, `=`, `>=` comparisons over numeric columns or casts of `v`,
//! joined by AND, OR and NOT. Upstream batches of 1024 rows or of a random
//! size, and sources that may fail after their rows.

use proptest::prelude::*;

use super::*;
use crate::catalog::{ColumnDef, TableId};
use crate::execution::batch_operators::tests::{
    drain_batches, drain_rows, forms, BatchSource, Outcome, RowSource,
};
use crate::execution::{Executor, JoinPredicate, NestedLoopJoin, Tuple};
use crate::sql::ir::expr::CompareOp;
use crate::types::Value;
use crate::types::{ColumnType, Decimal, Float8};

const WIDTH: usize = 3;

fn schema(name: &str) -> Schema {
    let column = |name: &str, ty: ColumnType| ColumnDef {
        name: name.into(),
        ty,
        nullable: true,
        default: None,
    };
    Schema {
        name: name.into(),
        table_id: TableId(1),
        columns: vec![
            column("k1", ColumnType::Int64),
            column("k2", ColumnType::Int32),
            column("v", ColumnType::Varchar(8)),
        ],
        primary_key: vec![],
    }
}

/// The rows of one side, in the batches the batch source yields, and
/// whether the source fails after them.
#[derive(Clone, Debug)]
struct Side {
    batches: Vec<Vec<Tuple>>,
    fails: bool,
    /// The seed of the batch source's column forms (`picked_forms`).
    forms: Option<u64>,
}

impl Side {
    fn rows(&self) -> Box<dyn Executor> {
        Box::new(RowSource {
            rows: self.batches.concat().into_iter(),
            fails: self.fails,
            schema: schema("s"),
        })
    }

    fn batches(&self) -> Box<dyn BatchOperator> {
        Box::new(BatchSource {
            batches: self.batches.clone().into_iter(),
            fails: self.fails,
            forms: self.forms,
            schema: schema("s"),
        })
    }
}

fn side(count: impl Strategy<Value = usize>) -> impl Strategy<Value = Side> {
    let max = BATCH_ROW_COUNT_MAX;
    let size = prop_oneof![Just(max), 1..=max];
    (count, size, 1..6i64, any::<bool>(), any::<bool>(), forms()).prop_flat_map(
        |(count, size, domain, mixed, fails, forms)| {
            let number = (0..domain, 0..4u8).prop_map(move |(x, variant)| match variant {
                _ if !mixed => Value::Int32(x as i32),
                0 => Value::Int32(x as i32),
                1 => Value::Int64(x),
                2 => Value::Decimal(Decimal::from_i64_with_scale(x * 10, 1)),
                _ => Value::Float8(Float8(x as f64)),
            });
            let k1 = prop_oneof![1 => Just(Value::Null), 5 => number];
            let k2 = prop_oneof![1 => Just(Value::Null), 5 => (0..3i32).prop_map(Value::Int32)];
            let v = prop_oneof![
                1 => Just(Value::Null),
                1 => Just(Value::Varchar("x".into())),
                6 => (0..domain).prop_map(|x| Value::Varchar(x.to_string())),
            ];
            let row = (k1, k2, v).prop_map(|(a, b, c)| vec![a, b, c]);
            proptest::collection::vec(row, count).prop_map(move |rows| Side {
                batches: rows.chunks(size).map(<[Tuple]>::to_vec).collect(),
                fails,
                forms,
            })
        },
    )
}

/// One operand of a comparison: a numeric column, or the cast of `v`.
fn operand(side: usize, pick: u8) -> Expression {
    let base = side * WIDTH;
    match pick {
        0 => Expression::Column(base),
        1 => Expression::Column(base + 1),
        _ => Expression::Cast {
            input: Box::new(Expression::Column(base + 2)),
            to: ColumnType::Int32,
        },
    }
}

/// An ON over `outer ++ inner`: comparisons joined by AND, OR and NOT.
fn predicate() -> impl Strategy<Value = Predicate> {
    let op = proptest::sample::select(vec![
        CompareOp::Eq,
        CompareOp::Neq,
        CompareOp::Lt,
        CompareOp::Gte,
    ]);
    let leaf = (op, 0..3u8, 0..3u8).prop_map(|(op, left, right)| Predicate::Compare {
        op,
        left: operand(0, left),
        right: operand(1, right),
    });
    leaf.prop_recursive(2, 6, 2, |inner| {
        prop_oneof![
            (inner.clone(), inner.clone()).prop_map(|(a, b)| Predicate::And(a.into(), b.into())),
            (inner.clone(), inner.clone()).prop_map(|(a, b)| Predicate::Or(a.into(), b.into())),
            inner.prop_map(|a| Predicate::Not(a.into())),
        ]
    })
}

#[derive(Clone, Debug)]
struct Case {
    kind: JoinKind,
    on: Option<Predicate>,
    outer: Side,
    inner: Side,
}

fn case() -> impl Strategy<Value = Case> {
    let small = || prop_oneof![Just(0usize), Just(1), 2..40usize];
    let large = || {
        prop_oneof![
            Just(BATCH_ROW_COUNT_MAX + 1),
            Just(2 * BATCH_ROW_COUNT_MAX + 1)
        ]
    };
    let sides = prop_oneof![
        3 => (side(small()), side(small())),
        1 => (side(large()), side(small())),
        1 => (side(small()), side(large())),
    ];
    let kind = proptest::sample::select(vec![JoinKind::Inner, JoinKind::LeftOuter]);
    (kind, proptest::option::of(predicate()), sides).prop_map(|(kind, on, (outer, inner))| Case {
        kind,
        on,
        outer,
        inner,
    })
}

/// The row join of `case`, as `build.rs` builds it: its construction drains
/// the inner side, so it can fail (`None`).
fn row_join(case: &Case) -> Option<Box<dyn Executor>> {
    let on: JoinPredicate = match &case.on {
        Some(predicate) => {
            let f = predicate.clone().compile_with_subqueries(&[]);
            Box::new(move |outer: &Tuple, inner: &Tuple| {
                let mut combined = outer.clone();
                combined.extend_from_slice(inner);
                f(&combined)
            })
        }
        None => Box::new(|_, _| true),
    };
    let (outer, inner) = (case.outer.rows(), case.inner.rows());
    let join = match case.kind {
        JoinKind::LeftOuter => NestedLoopJoin::new_left_outer(outer, inner, on),
        _ => NestedLoopJoin::new(outer, inner, on),
    };
    join.ok().map(|join| Box::new(join) as Box<dyn Executor>)
}

/// The batch join of `case`, as `build_batch` builds it.
fn batch_join(case: &Case) -> BatchNestedLoopJoin {
    BatchNestedLoopJoin::new(
        case.outer.batches(),
        case.inner.batches(),
        case.on.clone(),
        case.kind,
        &[],
    )
}

fn row_outcome(case: &Case) -> Outcome {
    row_join(case).map_or((Vec::new(), true), drain_rows)
}

fn run(case: &Case) -> std::result::Result<(), TestCaseError> {
    let mut batch = batch_join(case);
    prop_assert_eq!(batch.schema().columns.len(), 2 * WIDTH);
    let expected = row_outcome(case);
    let got = drain_batches(&mut batch);
    if !got.1 {
        prop_assert!(
            batch.next_batch().unwrap().is_none(),
            "the end stays the end"
        );
    }
    prop_assert_eq!(got.1, expected.1, "failure differs");
    prop_assert!(got.1 || got.0 == expected.0, "rows differ");
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn the_batch_nested_loop_join_equals_the_row_nested_loop_join(case in case()) {
        run(&case)?;
    }
}

/// `count` rows of `k1` = `key`, `k2` their index, `v` NULL.
fn rows_of_key(key: i32, count: usize) -> Vec<Tuple> {
    (0..count)
        .map(|i| vec![Value::Int32(key), Value::Int32(i as i32), Value::Null])
        .collect()
}

// WHAT: one outer row whose matches fill more than two batches, between two
// other rows, for inner and LEFT OUTER joins, with an ON that keeps all,
// some in the first or the last chunk, or none of its pairs; and a cross
// product. WHY: this is where a chunk ends inside one outer row's scan; a
// lost pair, a pair out of order, or a pad that comes too early or twice
// changes the frame. HOW: the outer rows have `k1` 1, 2, 1; the ON is
// `outer.k1 = inner.k1` and a comparison of the inner `k2` (its index) with
// a literal; the inner has 2500 rows of `k1` 1 and one of `k1` 2.
#[test]
fn a_row_with_more_matches_than_one_batch_keeps_the_row_join_order() {
    let outer = vec![
        vec![Value::Int32(1), Value::Int32(0), Value::Null],
        vec![Value::Int32(2), Value::Int32(1), Value::Null],
        vec![Value::Int32(1), Value::Int32(2), Value::Null],
    ];
    let mut inner = rows_of_key(1, 2500);
    inner.extend(rows_of_key(2, 1));
    let side = |rows: Vec<Tuple>| Side {
        batches: rows.chunks(700).map(<[Tuple]>::to_vec).collect(),
        fails: false,
        forms: None,
    };
    let on = |op, limit| {
        let key = Predicate::Compare {
            op: CompareOp::Eq,
            left: Expression::Column(0),
            right: Expression::Column(WIDTH),
        };
        let index = Predicate::Compare {
            op,
            left: Expression::Column(WIDTH + 1),
            right: Expression::Literal(Value::Int32(limit)),
        };
        Predicate::And(key.into(), index.into())
    };
    for kind in [JoinKind::Inner, JoinKind::LeftOuter] {
        for on in [
            None,
            Some(on(CompareOp::Gte, 0)),
            Some(on(CompareOp::Gte, 2400)),
            Some(on(CompareOp::Lt, 100)),
            Some(on(CompareOp::Lt, 0)),
        ] {
            let case = Case {
                kind,
                on,
                outer: side(outer.clone()),
                inner: side(inner.clone()),
            };
            let expected = row_outcome(&case);
            let got = drain_batches(&mut batch_join(&case));
            assert!(!expected.1 && !got.1);
            assert!(got.0 == expected.0, "{case:?} rows differ");
        }
    }
}

// WHAT: an upstream batch of zero rows, between batches and at the start,
// gives the row join's rows. WHY: the operator must skip it and not stall
// on it: the progress assertion would fire on a probe with no row. HOW: the
// outer source yields `[], rows, [], rows`; the inner has two rows; both
// kinds, with an ON that drops some pairs.
#[test]
fn an_empty_upstream_batch_is_skipped() {
    let rows = |keys: &[i32]| -> Vec<Tuple> {
        keys.iter()
            .map(|&k| vec![Value::Int32(k), Value::Int32(0), Value::Null])
            .collect()
    };
    let on = Predicate::Compare {
        op: CompareOp::Eq,
        left: Expression::Column(0),
        right: Expression::Column(WIDTH),
    };
    for kind in [JoinKind::Inner, JoinKind::LeftOuter] {
        let case = Case {
            kind,
            on: Some(on.clone()),
            outer: Side {
                batches: vec![vec![], rows(&[1, 3]), vec![], rows(&[2])],
                fails: false,
                forms: None,
            },
            inner: Side {
                batches: vec![rows(&[1, 2])],
                fails: false,
                forms: None,
            },
        };
        let expected = row_outcome(&case);
        let got = drain_batches(&mut batch_join(&case));
        assert!(!expected.1 && !got.1);
        assert!(got.0 == expected.0, "{kind:?} rows differ");
    }
}
