//! DB-80, path 4: every kernel against the row evaluator.
//!
//! WHAT: `ColumnExpression::evaluate` gives, per row, the value the row
//! evaluator gives (same `Value` variant, same float bits), and leaves the
//! same first fault in the fault cell (same error variant and text). Where
//! the row evaluator raises nothing on an Arrow-only input, the kernels must
//! also finish without falling back ("complete").
//! WHY: the row evaluator is the oracle of the batch model. The complete
//! check is what makes the rules visible: a kernel that falls back on every
//! batch is always equal, but a kernel that evaluates a side the row
//! evaluator skips falls back where it must not.
//! HOW: proptest draws rows over a fixed schema (two columns each of Int32,
//! Int64 and Float8, one Boolean, one Varchar), NULL one time in four, with
//! extreme integers, -0.0, NaN and the infinities, and 0, 1, 1024 or 1025
//! rows (1025 rows are two batches, so a fault of the second batch is
//! checked behind a clean first one). One test per difference rule of the
//! design (1 to 5 and 7), one over random typed expression trees, and one
//! over `Column::Values` columns, which always fall back. Every check runs
//! over the flat forms and again over random picked-row forms
//! (`picked_forms`, DB-91).

use proptest::prelude::*;
use proptest::strategy::Union;

use super::*;
use crate::execution::batch::BATCH_ROW_COUNT_MAX;
use crate::execution::test_util::picked_forms;
use crate::sql::ir::cast::{clear_cast_fault, take_cast_fault};
use crate::types::{ColumnType, Decimal};

/// Column types of the test schema.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Ty {
    I32,
    I64,
    F64,
    Bool,
    Text,
}

pub(crate) const TYPES: [Ty; 5] = [Ty::I32, Ty::I64, Ty::F64, Ty::Bool, Ty::Text];

/// The test schema: the type of each column.
pub(crate) const SCHEMA: [Ty; 8] = [
    Ty::I32,
    Ty::I32,
    Ty::I64,
    Ty::I64,
    Ty::F64,
    Ty::F64,
    Ty::Bool,
    Ty::Text,
];

fn float() -> BoxedStrategy<f64> {
    prop_oneof![
        any::<f64>(),
        (-4..=4i32).prop_map(|n| f64::from(n) / 2.0),
        Just(0.0),
        Just(-0.0),
        Just(f64::NAN),
        Just(-f64::NAN),
        Just(f64::INFINITY),
        Just(f64::NEG_INFINITY),
        Just(f64::MAX),
        Just(f64::MIN_POSITIVE),
        Just(1e-300),
        Just(2147483647.5),
        Just(9.3e18),
        // DB-98: both sides of each Int32 limit, and halves that round.
        proptest::sample::select(vec![
            2147483646.5,
            2147483647.0,
            2147483647.4999,
            2147483648.0,
            -2147483647.5,
            -2147483648.0,
            -2147483648.5,
            -2147483648.4999,
            -2147483649.0,
            0.5,
            -0.5,
            1.5,
            -1.5,
            2.5,
            -2.5,
        ]),
        // NaN with a payload, both signs.
        proptest::sample::select(vec![0x7ff8_0000_0000_0001u64, 0xfff8_0000_0000_00ffu64])
            .prop_map(f64::from_bits),
    ]
    .boxed()
}

fn value(ty: Ty) -> BoxedStrategy<Value> {
    match ty {
        Ty::I32 => prop_oneof![any::<i32>(), Just(i32::MIN), Just(i32::MAX), -2..=2i32]
            .prop_map(Value::Int32)
            .boxed(),
        Ty::I64 => prop_oneof![any::<i64>(), Just(i64::MIN), Just(i64::MAX), -2..=2i64]
            .prop_map(Value::Int64)
            .boxed(),
        Ty::F64 => float().prop_map(|x| Value::Float8(Float8(x))).boxed(),
        Ty::Bool => any::<bool>().prop_map(Value::Boolean).boxed(),
        Ty::Text => "[a-cA-C ]{0,4}".prop_map(Value::Varchar).boxed(),
    }
}

/// A value of `ty`, or NULL one time in four.
pub(crate) fn cell(ty: Ty) -> BoxedStrategy<Value> {
    prop_oneof![1 => Just(Value::Null), 3 => value(ty)].boxed()
}

fn row_count() -> BoxedStrategy<usize> {
    let max = BATCH_ROW_COUNT_MAX;
    prop_oneof![Just(0), Just(1), Just(max), Just(max + 1), 2..40usize].boxed()
}

fn rows() -> BoxedStrategy<Vec<Tuple>> {
    let row: Vec<BoxedStrategy<Value>> = SCHEMA.iter().map(|&ty| cell(ty)).collect();
    row_count()
        .prop_flat_map(move |count| proptest::collection::vec(row.clone(), count))
        .boxed()
}

/// The values (as exact bytes) and the first fault of one model.
type Outcome = (Vec<u8>, Option<String>);

fn row_model(expression: &Expression, rows: &[Tuple]) -> Outcome {
    clear_cast_fault();
    let row = expression.clone().compile();
    let values: Vec<Value> = rows.iter().map(row).collect();
    let fault = take_cast_fault().map(|error| format!("{error:?}"));
    (bincode::serialize(&values).unwrap(), fault)
}

/// The batches of `rows`; zero rows are one empty batch. With `forms`, the
/// columns take random picked-row forms (`picked_forms`, DB-91), seeded by
/// the rows themselves so that a case replays.
fn batches(rows: &[Tuple], forms: bool) -> Vec<Batch> {
    let seed = {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        bincode::serialize(rows).unwrap().hash(&mut hasher);
        hasher.finish()
    };
    let flat = match rows.is_empty() {
        true => vec![Batch::from_rows(&[])],
        false => rows
            .chunks(BATCH_ROW_COUNT_MAX)
            .map(Batch::from_rows)
            .collect(),
    };
    match forms {
        false => flat,
        true => flat
            .into_iter()
            .enumerate()
            .map(|(index, batch)| picked_forms(batch, seed.wrapping_add(index as u64)))
            .collect(),
    }
}

fn batch_model(expression: &Expression, rows: &[Tuple], forms: bool) -> Outcome {
    clear_cast_fault();
    let kernel = ColumnExpression::new(expression.clone(), &[], &[]);
    let mut values = Vec::new();
    for batch in batches(rows, forms) {
        values.extend(column_values(kernel.evaluate(&batch)));
    }
    let fault = take_cast_fault().map(|error| format!("{error:?}"));
    (bincode::serialize(&values).unwrap(), fault)
}

/// Whether every column of `batch` is one a kernel reads: Arrow, or a pick
/// of Arrow.
fn arrow_only(batch: &Batch) -> bool {
    batch.columns().iter().all(|column| match column {
        Column::Arrow(_) => true,
        Column::Picked(picked) => matches!(picked.base(), Column::Arrow(_)),
        Column::Values(_) => false,
    })
}

/// The assertion of every test: equal values and fault, over the flat forms
/// and over picked rows; and, when `complete`, no fallback on a non-empty
/// batch the row evaluator passes whose columns a kernel reads.
fn check(expression: &Expression, rows: &[Tuple], complete: bool) -> Result<(), TestCaseError> {
    let expected = row_model(expression, rows);
    for forms in [false, true] {
        let got = batch_model(expression, rows, forms);
        prop_assert_eq!(
            &got.1,
            &expected.1,
            "fault of {:?}, forms {}",
            expression,
            forms
        );
        prop_assert!(
            got.0 == expected.0,
            "values of {:?}, forms {}",
            expression,
            forms
        );
        if !complete || expected.1.is_some() {
            continue;
        }
        for batch in batches(rows, forms) {
            if batch.row_count() > 0 && arrow_only(&batch) {
                let result = evaluate(expression, &Input::of(&batch));
                prop_assert!(
                    result.is_ok(),
                    "{:?} fell back, forms {}",
                    expression,
                    forms
                );
            }
        }
    }
    Ok(())
}

fn column(index: usize) -> Expression {
    Expression::Column(index)
}

fn literal(value: Value) -> Expression {
    Expression::Literal(value)
}

fn binary(op: BinaryOp, left: Expression, right: Expression) -> Expression {
    Expression::BinaryOp {
        op,
        left: Box::new(left),
        right: Box::new(right),
    }
}

fn compare(op: CompareOp, left: Expression, right: Expression) -> Predicate {
    Predicate::Compare { op, left, right }
}

fn function(id: FunctionId, args: Vec<Expression>) -> Expression {
    Expression::Function { id, args }
}

fn binary_op() -> impl Strategy<Value = BinaryOp> {
    prop_oneof![
        Just(BinaryOp::Add),
        Just(BinaryOp::Sub),
        Just(BinaryOp::Mul),
        Just(BinaryOp::Div)
    ]
}

fn compare_op() -> impl Strategy<Value = CompareOp> {
    prop_oneof![
        Just(CompareOp::Eq),
        Just(CompareOp::Neq),
        Just(CompareOp::Lt),
        Just(CompareOp::Lte),
        Just(CompareOp::Gt),
        Just(CompareOp::Gte)
    ]
}

/// A column of `ty`, or a literal of `ty` (or NULL).
fn leaf(ty: Ty) -> BoxedStrategy<Expression> {
    let columns: Vec<usize> = (0..SCHEMA.len())
        .filter(|&index| std::mem::discriminant(&SCHEMA[index]) == std::mem::discriminant(&ty))
        .collect();
    prop_oneof![
        2 => proptest::sample::select(columns).prop_map(column),
        1 => cell(ty).prop_map(literal),
    ]
    .boxed()
}

/// A random expression of type `ty`, `depth` levels at most, built the way
/// the binder builds them (both operands of one type).
pub(crate) fn expression(ty: Ty, depth: u32) -> BoxedStrategy<Expression> {
    if depth == 0 {
        return leaf(ty);
    }
    let below = depth - 1;
    let case = (
        proptest::collection::vec((predicate(below), expression(ty, below)), 1..3),
        proptest::option::of(expression(ty, below)),
    )
        .prop_map(|(branches, else_expr)| Expression::Case {
            branches,
            else_expr: else_expr.map(Box::new),
        });
    let coalesce = proptest::collection::vec(expression(ty, below), 1..4)
        .prop_map(|args| function(FunctionId::Coalesce, args));
    let mut options = vec![leaf(ty), case.boxed(), coalesce.boxed()];
    let target = match ty {
        Ty::I32 => Some(ColumnType::Int32),
        Ty::I64 => Some(ColumnType::Int64),
        Ty::F64 => Some(ColumnType::Float8),
        Ty::Text => Some(ColumnType::Varchar(u16::MAX)),
        Ty::Bool => None,
    };
    if let Some(to) = target {
        let cast = proptest::sample::select(TYPES.to_vec())
            .prop_flat_map(move |from| expression(from, below))
            .prop_map(move |input| Expression::Cast {
                input: Box::new(input),
                to,
            });
        options.push(cast.boxed());
    }
    match ty {
        Ty::I32 | Ty::I64 | Ty::F64 => {
            let arithmetic = (binary_op(), expression(ty, below), expression(ty, below))
                .prop_map(|(op, left, right)| binary(op, left, right));
            options.push(arithmetic.boxed());
        }
        Ty::Bool => options.push(
            predicate(below)
                .prop_map(|p| Expression::Predicate(Box::new(p)))
                .boxed(),
        ),
        Ty::Text => {}
    }
    // Two-argument functions have no kernel: the row evaluator runs them.
    let pairs: &[FunctionId] = match ty {
        Ty::I32 | Ty::I64 => &[FunctionId::Greatest, FunctionId::Mod],
        Ty::F64 | Ty::Text => &[FunctionId::Greatest],
        Ty::Bool => &[],
    };
    if !pairs.is_empty() {
        let call = (
            proptest::sample::select(pairs.to_vec()),
            expression(ty, below),
            expression(ty, below),
        )
            .prop_map(|(id, a, b)| function(id, vec![a, b]));
        options.push(call.boxed());
    }
    let functions: &[FunctionId] = match ty {
        Ty::I32 => &[FunctionId::Abs, FunctionId::Sign],
        Ty::I64 => &[FunctionId::Abs],
        Ty::F64 => &[FunctionId::Cos, FunctionId::Sin, FunctionId::Floor],
        Ty::Text => &[FunctionId::Lower, FunctionId::Upper],
        Ty::Bool => &[],
    };
    if !functions.is_empty() {
        let call = (
            proptest::sample::select(functions.to_vec()),
            expression(ty, below),
        )
            .prop_map(|(id, arg)| function(id, vec![arg]));
        options.push(call.boxed());
    }
    Union::new(options).boxed()
}

/// A random predicate, `depth` levels at most.
pub(crate) fn predicate(depth: u32) -> BoxedStrategy<Predicate> {
    let comparison = proptest::sample::select(TYPES.to_vec())
        .prop_flat_map(move |ty| (compare_op(), expression(ty, depth), expression(ty, depth)))
        .prop_map(|(op, left, right)| compare(op, left, right));
    if depth == 0 {
        return comparison.boxed();
    }
    let below = depth - 1;
    let and = (predicate(below), predicate(below))
        .prop_map(|(a, b)| Predicate::And(Box::new(a), Box::new(b)));
    let or = (predicate(below), predicate(below))
        .prop_map(|(a, b)| Predicate::Or(Box::new(a), Box::new(b)));
    let not = predicate(below).prop_map(|p| Predicate::Not(Box::new(p)));
    prop_oneof![comparison, and, or, not].boxed()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    // Rule 1: float division by zero, overflow and underflow are errors,
    // where Arrow gives an infinity, a NaN or a zero.
    #[test]
    fn rule_1_float_arithmetic_raises_like_the_engine(
        op in binary_op(),
        nested in any::<bool>(),
        rows in rows(),
    ) {
        let simple = binary(op, column(4), column(5));
        let expression = if nested { binary(op, simple, column(4)) } else { simple };
        check(&expression, &rows, true)?;
    }

    // Rule 2: integer overflow and division by zero are errors (checked
    // kernels only), and the error is the row evaluator's for the first
    // failing row.
    #[test]
    fn rule_2_integer_arithmetic_is_checked(
        op in binary_op(),
        wide in any::<bool>(),
        with_literal in proptest::option::of(-2..=2i32),
        rows in rows(),
    ) {
        let (left, right) = if wide { (2, 3) } else { (0, 1) };
        let right = match with_literal {
            Some(n) if wide => literal(Value::Int64(i64::from(n))),
            Some(n) => literal(Value::Int32(n)),
            None => column(right),
        };
        check(&binary(op, column(left), right), &rows, true)?;
    }

    // Rule 3: -0.0 equals 0.0 and NaN equals NaN and sorts above infinity.
    #[test]
    fn rule_3_float_comparison_uses_the_engine_comparator(
        op in compare_op(),
        constant in proptest::option::of(float()),
        rows in rows(),
    ) {
        let right = match constant {
            Some(x) => literal(Value::Float8(Float8(x))),
            None => column(5),
        };
        let truth = compare(op, column(4), right);
        check(&Expression::Predicate(Box::new(truth)), &rows, true)?;
    }

    // Rule 4: float to integer rounds half to even and raises out of range
    // (NaN and the infinities included), where Arrow truncates.
    #[test]
    fn rule_4_float_to_integer_cast_rounds_like_the_engine(
        wide in any::<bool>(),
        rows in rows(),
    ) {
        let to = if wide { ColumnType::Int64 } else { ColumnType::Int32 };
        let expression = Expression::Cast { input: Box::new(column(4)), to };
        check(&expression, &rows, true)?;
    }

    // Rule 5: functions with no Arrow kernel run the engine's function.
    #[test]
    fn rule_5_functions_run_the_engine_function(
        call in prop_oneof![
            proptest::sample::select(vec![
                FunctionId::Cos, FunctionId::Sin, FunctionId::Tan,
                FunctionId::Floor, FunctionId::Round,
            ]).prop_map(|id| (id, 4)),
            proptest::sample::select(vec![FunctionId::Abs, FunctionId::Sign])
                .prop_map(|id| (id, 0)),
            proptest::sample::select(vec![
                FunctionId::Lower, FunctionId::Upper, FunctionId::Length,
            ]).prop_map(|id| (id, 7)),
        ],
        rows in rows(),
    ) {
        let (id, argument) = call;
        check(&function(id, vec![column(argument)]), &rows, true)?;
    }

    // DB-98: the typed casts and functions equal `cast_value` and
    // `function::call` per row (NULL, NaN, infinities, -0.0, the Int32 limits,
    // halves), and none declines unless the row evaluator raises.
    #[test]
    fn db98_float_to_int32_cast(rows in rows()) {
        let cast = Expression::Cast { input: Box::new(column(4)), to: ColumnType::Int32 };
        check(&cast, &rows, true)?;
    }

    #[test]
    fn db98_int32_to_float8_cast(rows in rows()) {
        let cast = Expression::Cast { input: Box::new(column(0)), to: ColumnType::Float8 };
        check(&cast, &rows, true)?;
    }

    #[test]
    fn db98_text_to_varchar_cast(max in prop_oneof![Just(65535u16), Just(1), Just(3), 0..40u16], rows in rows()) {
        let cast = Expression::Cast { input: Box::new(column(7)), to: ColumnType::Varchar(max) };
        // A cast to a short VARCHAR may truncate: the kernel declines then.
        check(&cast, &rows, max == u16::MAX)?;
    }

    #[test]
    fn db98_cos_sin_floor_on_float(id in proptest::sample::select(vec![
        FunctionId::Cos, FunctionId::Sin, FunctionId::Floor,
    ]), rows in rows()) {
        check(&function(id, vec![column(4)]), &rows, true)?;
    }

    #[test]
    fn db98_greatest_least_of_two(
        id in proptest::sample::select(vec![FunctionId::Greatest, FunctionId::Least]),
        pair in proptest::sample::select(vec![(0, 1), (2, 3), (4, 5), (0, 2), (0, 4), (7, 7)]),
        with_literal in any::<bool>(),
        rows in rows(),
    ) {
        let (left, right) = pair;
        let right = match with_literal {
            true => literal(Value::Int32(0)),
            false => column(right),
        };
        // Equal types have a kernel; the rest (and a literal against a
        // float or a bigint) decline and the row evaluator answers.
        let complete = !with_literal && matches!(pair, (0, 1) | (2, 3) | (4, 5));
        check(&function(id, vec![column(left), right]), &rows, complete)?;
    }

    // A literal cast once, here a Decimal to float, and a literal cast that
    // fails (the row evaluator raises it in the first row).
    #[test]
    fn db98_cast_of_a_literal(
        literal_value in prop_oneof![
            (any::<i64>(), 0..10u8).prop_map(|(x, scale)| Value::Decimal(Decimal::from_i64_with_scale(x, scale))),
            Just(Value::Null),
            Just(Value::Varchar("x".into())),
            Just(Value::Float8(Float8(f64::NAN))),
        ],
        to in proptest::sample::select(vec![ColumnType::Float8, ColumnType::Int32]),
        rows in rows(),
    ) {
        let expression = Expression::Cast { input: Box::new(literal(literal_value.clone())), to };
        let complete = matches!(literal_value, Value::Decimal(_) | Value::Null);
        check(&expression, &rows, complete)?;
    }

    // Rule 7: the right side of AND / OR, a CASE result, and a later
    // COALESCE argument run only on the rows the row evaluator runs them on,
    // so `100 / c0` never divides by zero here.
    #[test]
    fn rule_7_and_or_case_coalesce_are_lazy(shape in 0..4u8, rows in rows()) {
        let zero = || literal(Value::Int32(0));
        let quotient = || binary(BinaryOp::Div, literal(Value::Int32(100)), column(0));
        let is_zero = || compare(CompareOp::Eq, column(0), zero());
        let positive = || compare(CompareOp::Gt, quotient(), zero());
        let expression = match shape {
            0 => Expression::Predicate(Box::new(Predicate::And(
                Box::new(Predicate::Not(Box::new(is_zero()))),
                Box::new(positive()),
            ))),
            1 => Expression::Predicate(Box::new(Predicate::Or(
                Box::new(is_zero()),
                Box::new(positive()),
            ))),
            2 => Expression::Case {
                branches: vec![(is_zero(), zero())],
                else_expr: Some(Box::new(quotient())),
            },
            _ => function(FunctionId::Coalesce, vec![
                Expression::Case { branches: vec![(is_zero(), zero())], else_expr: None },
                quotient(),
            ]),
        };
        check(&expression, &rows, true)?;
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    // Random typed expression trees over every kernel at once.
    #[test]
    fn random_expressions_equal_the_row_evaluator(
        expression in proptest::sample::select(TYPES.to_vec())
            .prop_flat_map(|ty| expression(ty, 3)),
        rows in rows(),
    ) {
        // A two-argument function has no kernel, so its tree falls back.
        let text = format!("{expression:?}");
        let complete = !text.contains("Greatest") && !text.contains("Mod");
        check(&expression, &rows, complete)?;
    }

    // `IS NULL` has a kernel (DB-90): never NULL itself, so it equals the
    // row evaluator over every operand, a NULL literal (a `NullArray`)
    // included.
    #[test]
    fn is_null_equals_the_row_evaluator(
        operand in proptest::sample::select(TYPES.to_vec())
            .prop_flat_map(|ty| expression(ty, 2)),
        shape in 0..3u8,
        rows in rows(),
    ) {
        let operand = match shape {
            2 => literal(Value::Null),
            _ => operand,
        };
        let is_null = Predicate::IsNull(operand.clone());
        let is_null = match shape {
            1 => Predicate::Not(Box::new(is_null)),
            _ => is_null,
        };
        let text = format!("{operand:?}");
        let complete = !text.contains("Greatest") && !text.contains("Mod");
        check(&Expression::Predicate(Box::new(is_null)), &rows, complete)?;
    }

    // `Column::Values` columns (Decimal, Char, Date, Timestamp, mixed
    // variants) have no kernel: the row evaluator runs, with equal results.
    // DB-93: the row evaluator runs over the referenced columns only, so the
    // shapes read one column, one twice, several out of order, the last
    // column of a wide batch (c7, after three Int32 pads), and none.
    #[test]
    fn values_columns_fall_back_to_the_row_evaluator(
        shape in 0..10u8,
        rows in row_count().prop_flat_map(|count| proptest::collection::vec(
            (
                prop_oneof![1 => Just(Value::Null), 3 => (-99_999_999_999_999_999..=99_999_999_999_999_999i64, 0..=4u8)
                    .prop_map(|(m, s)| Value::Decimal(Decimal::from_i64_with_scale(m, s)))],
                prop_oneof![Just(Value::Null), "[ab ]{0,3}".prop_map(Value::Char)],
                prop_oneof![Just(Value::Null), any::<i32>().prop_map(Value::Date)],
                prop_oneof![
                    Just(Value::Null),
                    any::<i32>().prop_map(Value::Int32),
                    any::<i64>().prop_map(Value::Int64),
                ],
                (cell(Ty::I32), cell(Ty::I32), cell(Ty::I32)),
                // Small and of scale 0, so that a sum with the wide first
                // Decimal stays within 18 digits.
                prop_oneof![1 => Just(Value::Null), 3 => (-999_999..=999_999i64)
                    .prop_map(|m| Value::Decimal(Decimal::from_i64_with_scale(m, 0)))],
            ).prop_map(|(a, b, c, d, (p, q, r), e)| vec![a, b, c, d, p, q, r, e]),
            count,
        )),
    ) {
        let expression = match shape {
            0 => binary(BinaryOp::Add, column(0), column(0)),
            1 => Expression::Cast { input: Box::new(column(0)), to: ColumnType::Float8 },
            2 => Expression::Predicate(Box::new(compare(CompareOp::Lt, column(1), column(1)))),
            3 => function(FunctionId::Coalesce, vec![column(2), column(2)]),
            4 => binary(BinaryOp::Mul, column(3), column(3)),
            // The last column, then the first: remapped to 1 and 0.
            5 => binary(BinaryOp::Add, column(7), column(0)),
            6 => function(FunctionId::Coalesce, vec![column(7), column(0), column(7)]),
            7 => Expression::Predicate(Box::new(compare(CompareOp::Lt, column(7), column(0)))),
            // Three columns out of order, a pad between the Decimals.
            8 => binary(
                BinaryOp::Add,
                binary(BinaryOp::Add, column(7), Expression::Cast {
                    input: Box::new(column(4)),
                    to: ColumnType::Numeric,
                }),
                column(0),
            ),
            // No column at all, and no kernel.
            _ => literal(Value::Decimal(Decimal::from_i64_with_scale(12345, 2))),
        };
        check(&expression, &rows, false)?;
    }
}

// WHAT: two rows that fail with different errors; the statement raises the
// earlier row's error, from either side of the batch boundary. WHY: this is
// the error rule of the module, pinned without randomness. HOW: `(c0 + 1) /
// c1`, an overflow in one row and a division by zero in the other, in both
// orders, then the same two rows 1024 rows apart (two batches).
#[test]
fn the_first_failing_row_raises_its_error() {
    let overflow = vec![Value::Int32(i32::MAX), Value::Int32(5)];
    let zero = vec![Value::Int32(1), Value::Int32(0)];
    let clean = vec![Value::Int32(1), Value::Int32(1)];
    let expression = binary(
        BinaryOp::Div,
        binary(BinaryOp::Add, column(0), literal(Value::Int32(1))),
        column(1),
    );
    let mut spread = vec![zero.clone()];
    spread.extend(std::iter::repeat_n(clean, BATCH_ROW_COUNT_MAX));
    spread.push(overflow.clone());
    let cases = [
        (vec![overflow.clone(), zero.clone()], "out of range"),
        (vec![zero.clone(), overflow.clone()], "division by zero"),
        (spread, "division by zero"),
    ];
    for (rows, error) in cases {
        let got = batch_model(&expression, &rows, false);
        assert_eq!(got, row_model(&expression, &rows));
        assert_eq!(batch_model(&expression, &rows, true), got);
        let fault = got.1.expect("a row fails");
        assert!(fault.contains(error), "{fault}");
    }
}

// WHAT: an expression with a correlated scalar subquery keeps the full row,
// and gives the row evaluator's values. WHY (DB-93): a correlated form reads
// the outer tuple by `outer_cols`, not through `Expression::Column`, so
// narrowing the row to the referenced columns would hand it the wrong
// columns (or none). The rule: `expr_contains_correlated` means no narrowing.
// HOW: the evaluator returns one row holding the first outer value it is
// given; the expression compares it with `Column(3)`, and its `outer_cols`
// are `[3, 1]`, columns that narrowing would have moved. A Decimal column
// makes the batch decline the kernels.
#[test]
fn a_correlated_expression_keeps_the_full_row() {
    let evaluator: CorrelatedEvaluator =
        Arc::new(|outer: &[Value]| Ok(vec![vec![outer[0].clone()]]));
    let expression = Expression::Predicate(Box::new(compare(
        CompareOp::Eq,
        Expression::CorrelatedScalar {
            subquery: 0,
            outer_cols: vec![3, 1],
        },
        column(3),
    )));
    let rows: Vec<Tuple> = (0..6i64)
        .map(|i| {
            vec![
                Value::Decimal(Decimal::from_i64_with_scale(i, 2)),
                Value::Int64(i),
                Value::Int64(-i),
                match i % 3 {
                    0 => Value::Null,
                    _ => Value::Int64(i),
                },
            ]
        })
        .collect();
    let kernel = ColumnExpression::new(expression.clone(), &[], std::slice::from_ref(&evaluator));
    assert!(kernel.narrow.is_none(), "a correlated form is not narrowed");
    let row = expression.compile_value(&[], std::slice::from_ref(&evaluator));
    let expected: Vec<Value> = rows.iter().map(row).collect();
    let got = column_values(kernel.evaluate(&Batch::from_rows(&rows)));
    assert_eq!(got, expected);
    assert!(got.contains(&Value::Boolean(true)));
}

// WHAT: the narrowing rule on a plain expression: the referenced columns,
// ascending and once each. WHY: `evaluate_narrow` indexes the batch by this
// list, so a wrong list reads wrong columns.
#[test]
fn a_plain_expression_is_narrowed_to_its_columns() {
    let expression = binary(
        BinaryOp::Add,
        column(7),
        binary(BinaryOp::Add, column(2), column(7)),
    );
    let kernel = ColumnExpression::new(expression, &[], &[]);
    assert_eq!(kernel.narrow, Some(vec![2, 7]));
    let constant = ColumnExpression::new(literal(Value::Int32(1)), &[], &[]);
    assert_eq!(constant.narrow, Some(vec![]));
}

/// DB-98: a text cast to VARCHAR(max) passes through when every value fits
/// `max` bytes and declines when one does not (65536 bytes is the error of
/// `fit_text`; 3 chars of multibyte text is a truncation).
#[test]
fn a_text_cast_that_could_change_a_value_declines() {
    let row = |text: String| vec![Value::Varchar(text)];
    for (max, text) in [
        (u16::MAX, "a".repeat(65535)),
        (u16::MAX, "a".repeat(65536)),
        (3, "abc".to_string()),
        (3, "abcd".to_string()),
        (3, "\u{e9}\u{e9}".to_string()),
        (3, "\u{e9}\u{e9}\u{e9}".to_string()),
    ] {
        let rows = vec![row("x".into()), row(text.clone())];
        let cast = Expression::Cast {
            input: Box::new(column(0)),
            to: ColumnType::Varchar(max),
        };
        let fits = text.len() <= usize::from(max);
        let batch = Batch::from_rows(&rows);
        assert_eq!(
            evaluate(&cast, &Input::of(&batch)).is_ok(),
            fits,
            "{max} {text:.5}"
        );
        check(&cast, &rows, false).unwrap();
    }
}
