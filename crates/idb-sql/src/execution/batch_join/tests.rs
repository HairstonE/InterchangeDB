//! DB-85, paths 1 and 4: the batch hash join against the row `HashJoin`.
//!
//! WHAT, the contract: over the same two inputs, when the batch join ends
//! without an error, it gives the row join's rows (exact bytes) in the row
//! join's order, and the row join ends without an error too; when the row
//! join fails, the batch join fails. Every batch it yields holds 1 to 1024
//! rows. The batch join may fail alone in one case only: it evaluates every
//! key part of a row where the row join stops at the row's first NULL part,
//! so a failing part after a NULL part fails the batch join alone (the
//! rerun of decision 123 then gives the row join's answer).
//! WHY: frames are compared byte for byte, so the batch join must keep the
//! row join's rows and order, for all four join kinds.
//! HOW: proptest draws two inputs over `(k1, k2, v)`: `k1` a small key of
//! mixed numeric types (Int32, Int64, Decimal, Float8) or Int32 only, NULL
//! one time in six; `k2` a small Int32; `v` a text that a key part casts to
//! INT and that fails the cast one time in eight. Few rows or none on both
//! sides, or 1025 or 2049 on one side, so one outer row can have more
//! matches than one batch holds. Keys of one or two parts, a residual for
//! inner and LEFT OUTER joins, upstream batches of 1024 rows or of a random
//! size, and sources that may fail after their rows.

use proptest::prelude::*;

use super::*;
use crate::catalog::{ColumnDef, TableId};
use crate::execution::batch_operators::tests::{
    drain_batches, drain_rows, forms, BatchSource, Outcome, RowSource,
};
use crate::execution::Tuple;
use crate::execution::{Executor, HashJoin, JoinPredicate, KeyFn};
use crate::sql::ir::expr::CompareOp;
use crate::types::{ColumnType, Decimal, Float8, Value};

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

/// One key part, the same on both sides: a column, or the cast of `v`.
#[derive(Clone, Copy, Debug)]
enum Part {
    K1,
    K2,
    /// The text column, a key as it is.
    V,
    CastV,
}

impl Part {
    fn expression(self) -> Expression {
        match self {
            Part::K1 => Expression::Column(0),
            Part::K2 => Expression::Column(1),
            Part::V => Expression::Column(2),
            Part::CastV => Expression::Cast {
                input: Box::new(Expression::Column(2)),
                to: ColumnType::Int32,
            },
        }
    }
}

#[derive(Clone, Debug)]
struct Case {
    kind: JoinKind,
    parts: Vec<Part>,
    /// Over `outer ++ inner`: inner and LEFT OUTER joins only.
    residual: Option<Predicate>,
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
    let kind = proptest::sample::select(vec![
        JoinKind::Inner,
        JoinKind::LeftOuter,
        JoinKind::Semi,
        JoinKind::Anti,
    ]);
    let part = proptest::sample::select(vec![Part::K1, Part::K2, Part::CastV]);
    let op = proptest::sample::select(vec![
        CompareOp::Eq,
        CompareOp::Neq,
        CompareOp::Lt,
        CompareOp::Gte,
    ]);
    // Numeric columns only (`k1`, `k2` of each side): no cast, no fault.
    let residual = (op, 0..2usize, 0..2usize).prop_map(|(op, left, right)| Predicate::Compare {
        op,
        left: Expression::Column(left),
        right: Expression::Column(WIDTH + right),
    });
    (
        kind,
        proptest::collection::vec(part, 1..=2),
        proptest::option::of(residual),
        sides,
    )
        .prop_map(|(kind, parts, residual, (outer, inner))| {
            let residual =
                residual.filter(|_| matches!(kind, JoinKind::Inner | JoinKind::LeftOuter));
            Case {
                kind,
                parts,
                residual,
                outer,
                inner,
            }
        })
}

/// The row join of `case`, as `build.rs` builds it.
fn row_join(case: &Case, kept: Option<KeptHashTable>) -> Box<dyn Executor> {
    let keys = || -> Vec<KeyFn> {
        case.parts
            .iter()
            .map(|part| part.expression().compile())
            .collect()
    };
    if matches!(case.kind, JoinKind::Semi | JoinKind::Anti) {
        let built = kept.as_ref().is_some_and(|k| k.get().is_some());
        let inner = (!built).then(|| case.inner.rows());
        return Box::new(HashJoin::semi_or_anti(
            case.outer.rows(),
            inner,
            keys(),
            keys(),
            case.kind,
            kept,
        ));
    }
    let residual = case.residual.clone().map(|predicate| {
        let f = predicate.compile_with_subqueries(&[]);
        Box::new(move |outer: &Tuple, inner: &Tuple| {
            let mut combined = outer.clone();
            combined.extend_from_slice(inner);
            f(&combined)
        }) as JoinPredicate
    });
    Box::new(HashJoin::with_keys(
        case.outer.rows(),
        case.inner.rows(),
        keys(),
        keys(),
        case.kind,
        residual,
    ))
}

/// The batch join of `case`, as `build_batch` builds it.
fn batch_join(case: &Case, kept: Option<KeptHashTable>) -> BatchHashJoin {
    let keys = || case.parts.iter().map(|part| part.expression()).collect();
    let built = kept.as_ref().is_some_and(|k| k.get().is_some());
    let inner = (!built).then(|| case.inner.batches());
    BatchHashJoin::new(
        case.outer.batches(),
        inner,
        keys(),
        keys(),
        case.kind,
        case.residual.clone(),
        &[],
        kept,
    )
}

/// Whether the batch join may fail alone: a key part that can fail (the
/// cast of `v`) after another part (which can be NULL).
fn may_fail_alone(case: &Case) -> bool {
    case.parts
        .iter()
        .skip(1)
        .any(|part| matches!(part, Part::CastV))
}

/// The contract (module doc), for the outcomes of one case.
fn check(case: &Case, expected: &Outcome, got: &Outcome) -> std::result::Result<(), TestCaseError> {
    prop_assert!(
        !expected.1 || got.1,
        "the row join fails, the batch join not"
    );
    if got.1 {
        prop_assert!(
            expected.1 || may_fail_alone(case),
            "the batch join fails alone"
        );
        return Ok(());
    }
    prop_assert!(got.0 == expected.0, "rows differ");
    Ok(())
}

fn run(case: &Case) -> std::result::Result<(), TestCaseError> {
    let row = row_join(case, None);
    let mut batch = batch_join(case, None);
    prop_assert_eq!(row.schema().columns.len(), batch.schema().columns.len());
    let width = batch.schema().columns.len();
    prop_assert_eq!(
        width,
        match case.kind {
            JoinKind::Semi | JoinKind::Anti => WIDTH,
            _ => 2 * WIDTH,
        }
    );
    let expected = drain_rows(row);
    let got = drain_batches(&mut batch);
    if !got.1 {
        prop_assert!(
            batch.next_batch().unwrap().is_none(),
            "the end stays the end"
        );
    }
    check(case, &expected, &got)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn the_batch_hash_join_equals_the_row_hash_join(case in case()) {
        run(&case)?;
    }
}

/// `count` rows of key `key`, `k2` their index, `v` NULL.
fn rows_of_key(key: i32, count: usize) -> Vec<Tuple> {
    (0..count)
        .map(|i| vec![Value::Int32(key), Value::Int32(i as i32), Value::Null])
        .collect()
}

// WHAT: an outer row whose matches fill more than two batches, between two
// other rows, for inner and LEFT OUTER joins, with a residual that keeps
// all, some in the first or the last chunk, or none of its pairs. WHY: this is where a chunk ends inside
// one outer row's matches; a lost pair, a pair out of order, or a pad that
// comes too early or twice changes the frame. HOW: the outer rows have
// keys 1, 2, 1, the inner has 2500 rows of key 1 and one of key 2; the
// residual compares the inner `k2` (its index) with a literal.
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
    let residual = |op, limit| Predicate::Compare {
        op,
        left: Expression::Column(WIDTH + 1),
        right: Expression::Literal(Value::Int32(limit)),
    };
    for kind in [JoinKind::Inner, JoinKind::LeftOuter] {
        for residual in [
            None,
            Some(residual(CompareOp::Gte, 2400)),
            Some(residual(CompareOp::Lt, 100)),
            Some(residual(CompareOp::Lt, 0)),
        ] {
            let case = Case {
                kind,
                parts: vec![Part::K1],
                residual,
                outer: side(outer.clone()),
                inner: side(inner.clone()),
            };
            let expected = drain_rows(row_join(&case, None));
            let got = drain_batches(&mut batch_join(&case, None));
            assert!(!expected.1 && !got.1);
            assert!(got.0 == expected.0, "{case:?} rows differ");
        }
    }
}

// WHAT: a semi or anti join kept across the rounds of a recursive step
// (DB-60) probes the table a first join built, the row join's or the batch
// join's, and does not build again. WHY: the slot is shared by both forms,
// and the rerun of decision 123 may build under one form and probe under
// the other. HOW: one slot per pair; the second join gets no inner.
#[test]
fn a_kept_table_serves_both_forms() {
    let case = |kind| Case {
        kind,
        parts: vec![Part::K1],
        residual: None,
        outer: Side {
            batches: vec![rows_of_key(1, 2), rows_of_key(3, 1)],
            fails: false,
            forms: None,
        },
        inner: Side {
            batches: vec![rows_of_key(1, 1), rows_of_key(2, 1)],
            fails: false,
            forms: None,
        },
    };
    for kind in [JoinKind::Semi, JoinKind::Anti] {
        let case = case(kind);
        let alone = drain_rows(row_join(&case, None));
        let slot = KeptHashTable::default();
        let first = drain_batches(&mut batch_join(&case, Some(slot.clone())));
        assert_eq!(slot.get().map(|table| table.len()), Some(2));
        let second = drain_rows(row_join(&case, Some(slot.clone())));
        let slot = KeptHashTable::default();
        drain_rows(row_join(&case, Some(slot.clone())));
        let third = drain_batches(&mut batch_join(&case, Some(slot)));
        for outcome in [&first, &second, &third] {
            assert!(!outcome.1 && outcome.0 == alone.0, "{kind:?}");
        }
    }
}

// DB-92, path 4. WHAT: joins on near-equal key values give the rows of a
// reference: a nested loop that pairs an outer row and an inner row when no
// key part is NULL and every part is `compare_sql`-equal. Int32 1, Int64 1,
// Decimal 1.0 and 1.00 all join; 0.0 joins -0.0; NaN joins NaN; Char joins
// Varchar of the same text; "a" does not join "a "; a NULL part joins
// nothing. All four kinds, both models (the row `HashJoin` and the batch
// join).
// WHY: both models build their keys with `key_bytes`, so comparing one with
// the other cannot see a wrong encoder; this reference uses neither the
// encoder nor a hash table.
// HOW: two-part keys (`k1`, a number or a float, and the text `v`) drawn from
// small pools; `k2` is the row's own index, so every row is distinct.
fn near_equal_number_part(numbers: bool) -> impl Strategy<Value = Value> {
    let dec = |m: i64, scale: u8| Value::Decimal(Decimal::from_i64_with_scale(m, scale));
    let pool: Vec<Value> = if numbers {
        vec![
            Value::Null,
            Value::Int32(1),
            Value::Int64(1),
            dec(10, 1),
            dec(100, 2),
            dec(15, 1),
            dec(150, 2),
            Value::Int32(0),
        ]
    } else {
        vec![
            Value::Null,
            Value::Float8(Float8(0.0)),
            Value::Float8(Float8(-0.0)),
            Value::Float8(Float8(f64::NAN)),
            Value::Float8(Float8(-f64::NAN)),
            Value::Float8(Float8(1.0)),
        ]
    };
    proptest::sample::select(pool)
}

fn near_equal_text_part() -> impl Strategy<Value = Value> {
    let texts = ["", "a", "a ", " a"];
    proptest::sample::select(
        texts
            .iter()
            .flat_map(|t| [Value::Varchar((*t).into()), Value::Char((*t).into())])
            .chain([Value::Null])
            .collect::<Vec<_>>(),
    )
}

fn near_equal_rows(numbers: bool) -> impl Strategy<Value = Vec<Tuple>> {
    proptest::collection::vec(
        (near_equal_number_part(numbers), near_equal_text_part()),
        0..25,
    )
    .prop_map(|keys| {
        keys.into_iter()
            .enumerate()
            .map(|(tag, (number, text))| vec![number, Value::Int32(tag as i32), text])
            .collect()
    })
}

fn drain_plain_rows(mut op: Box<dyn Executor>) -> Vec<Tuple> {
    let mut rows = Vec::new();
    while let Some(row) = op.next().unwrap() {
        rows.push(row);
    }
    rows
}

fn drain_plain_batches(op: &mut BatchHashJoin) -> Vec<Tuple> {
    let mut rows = Vec::new();
    while let Some(batch) = op.next_batch().unwrap() {
        rows.extend(batch.into_rows());
    }
    rows
}

/// The nested loop: the key parts are columns 0 and 2.
fn reference_join(kind: JoinKind, outer: &[Tuple], inner: &[Tuple]) -> Vec<Tuple> {
    let same = |a: &Tuple, b: &Tuple| {
        [0, 2]
            .iter()
            .all(|&i| a[i].compare_sql(&b[i]) == Some(std::cmp::Ordering::Equal))
    };
    let mut out = Vec::new();
    for o in outer {
        let matches: Vec<&Tuple> = inner.iter().filter(|i| same(o, i)).collect();
        match kind {
            JoinKind::Inner | JoinKind::LeftOuter => {
                for i in &matches {
                    out.push([o.as_slice(), i.as_slice()].concat());
                }
                if matches.is_empty() && kind == JoinKind::LeftOuter {
                    out.push([o.as_slice(), &vec![Value::Null; WIDTH]].concat());
                }
            }
            JoinKind::Semi if !matches.is_empty() => out.push(o.clone()),
            JoinKind::Anti if matches.is_empty() => out.push(o.clone()),
            JoinKind::Semi | JoinKind::Anti => {}
        }
    }
    out
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn joins_of_near_equal_keys_match_a_nested_loop(
        kind in proptest::sample::select(vec![
            JoinKind::Inner,
            JoinKind::LeftOuter,
            JoinKind::Semi,
            JoinKind::Anti,
        ]),
        (outer, inner) in any::<bool>().prop_flat_map(|numbers| {
            (near_equal_rows(numbers), near_equal_rows(numbers))
        }),
    ) {
        let side = |rows: &Vec<Tuple>| Side {
            batches: rows.chunks(7).map(<[Tuple]>::to_vec).collect(),
            fails: false,
            forms: None,
        };
        let case = Case {
            kind,
            parts: vec![Part::K1, Part::V],
            residual: None,
            outer: side(&outer),
            inner: side(&inner),
        };
        let expected = reference_join(kind, &outer, &inner);
        prop_assert_eq!(drain_plain_rows(row_join(&case, None)), expected.clone(), "row join");
        prop_assert_eq!(drain_plain_batches(&mut batch_join(&case, None)), expected, "batch join");
    }
}
