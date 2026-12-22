//! DB-95, paths 1 and 4: the batch table function scan against the row one.
//!
//! WHAT: over the same input rows, the batch form gives the row form's rows
//! in its order (exact bytes), and fails exactly when it does. WHY: the batch
//! form shares the call logic but evaluates arguments for a whole batch and
//! cuts its output into batches; the cuts (a call longer than a batch, a call
//! that ends at the border, input rows with no rows) are where it can lose or
//! repeat a row. HOW: proptest draws input rows (NULLs, edge values at the
//! `i32` limit, ranges that run across 1024 and 2048 rows), a series with
//! literal or column arguments (step 0, negative steps, both output types),
//! an `unnest` and a VALUES list over the input columns, in random picked
//! forms, from a source that may fail after its rows.

use proptest::prelude::*;

use crate::catalog::ColumnDef;
use crate::execution::batch::BatchOperator;
use crate::execution::batch_operators::tests::forms;
use crate::execution::batch_sort::tests::{batch_size, row_count, schema_of, Source};
use crate::execution::batch_table_function::BatchTableFunctionScan;
use crate::execution::operators::table_function::TABLE_FUNCTION_ROWS_MAX;
use crate::execution::TableFunctionScan;
use crate::execution::Tuple;
use crate::sql::ir::expr::Expression;
use crate::sql::ir::logical::TableFunctionCall;
use crate::types::{ColumnType, Value};

fn column(ty: ColumnType) -> ColumnDef {
    ColumnDef {
        name: "g".into(),
        ty,
        nullable: true,
        default: None,
    }
}

/// Input columns: an Int32 (a start), an Int64 (a stop), an Int32 (a step).
fn input_schema() -> crate::catalog::Schema {
    schema_of(&[ColumnType::Int32, ColumnType::Int64, ColumnType::Int32])
}

fn start_value() -> impl Strategy<Value = Value> {
    prop_oneof![
        1 => Just(Value::Null),
        6 => (-3..4i32).prop_map(Value::Int32),
        1 => proptest::sample::select(vec![i32::MAX - 1, i32::MAX, i32::MIN])
            .prop_map(Value::Int32),
    ]
}

/// A stop that, over a few start values, makes 0 to a few thousand rows.
fn stop_value(long: bool) -> BoxedStrategy<Value> {
    let long_stops = vec![1022i64, 1023, 1024, 1025, 2046, 2047, 2048, 2049, 3000];
    let edge = vec![
        i64::from(i32::MAX),
        i64::from(i32::MAX) + 1,
        i64::from(i32::MAX) + 2,
    ];
    let small = prop_oneof![
        1 => Just(Value::Null),
        6 => (-3..8i64).prop_map(Value::Int64),
        2 => proptest::sample::select(edge).prop_map(Value::Int64),
    ];
    match long {
        true => prop_oneof![
            3 => small,
            2 => proptest::sample::select(long_stops).prop_map(Value::Int64),
        ]
        .boxed(),
        false => small.boxed(),
    }
}

fn step_value() -> impl Strategy<Value = Value> {
    prop_oneof![
        1 => Just(Value::Null),
        5 => proptest::sample::select(vec![1, 1, 1, 2, 3, -1, -2, 0]).prop_map(Value::Int32),
    ]
}

/// Input rows: few rows with long calls, or many rows (up to the batch
/// border and past) with short ones.
fn source() -> impl Strategy<Value = Source> {
    (row_count(), batch_size(), any::<bool>(), forms()).prop_flat_map(
        |(count, size, fails, forms)| {
            let long = count <= 6;
            let row =
                (start_value(), stop_value(long), step_value()).prop_map(|(a, b, c)| vec![a, b, c]);
            proptest::collection::vec(row, count).prop_map(move |rows| Source {
                batches: rows.chunks(size).map(<[Tuple]>::to_vec).collect(),
                fails,
                forms,
                schema: input_schema(),
            })
        },
    )
}

fn series_call() -> impl Strategy<Value = (TableFunctionCall, Vec<ColumnDef>)> {
    let step = prop_oneof![
        Just(Expression::Column(2)),
        Just(Expression::Literal(Value::Int32(1))),
        Just(Expression::Literal(Value::Int64(-1))),
    ];
    let ty = prop_oneof![Just(ColumnType::Int32), Just(ColumnType::Int64)];
    (step, ty).prop_map(|(step, ty)| {
        let call = TableFunctionCall::Series {
            start: Expression::Column(0),
            stop: Expression::Column(1),
            step,
            ty,
        };
        (call, vec![column(ty)])
    })
}

/// `unnest(ARRAY[c0, c1, 7])`: elements of mixed variants, and an ordinality.
fn unnest_call() -> (TableFunctionCall, Vec<ColumnDef>) {
    let call = TableFunctionCall::Unnest {
        elements: vec![
            Expression::Column(0),
            Expression::Column(1),
            Expression::Literal(Value::Int32(7)),
        ],
        ty: ColumnType::Int64,
    };
    (
        call,
        vec![column(ColumnType::Int64), column(ColumnType::Int64)],
    )
}

/// `(VALUES (c0, c1), (7, c2))`.
fn values_call() -> (TableFunctionCall, Vec<ColumnDef>) {
    let types = vec![ColumnType::Int64, ColumnType::Int64];
    let call = TableFunctionCall::Values {
        rows: vec![
            vec![Expression::Column(0), Expression::Column(1)],
            vec![Expression::Literal(Value::Int32(7)), Expression::Column(2)],
        ],
        types,
    };
    (
        call,
        vec![column(ColumnType::Int64), column(ColumnType::Int64)],
    )
}

/// Both forms of `call` over `source`, the call's columns added to the
/// input's.
fn check(
    source: &Source,
    call: TableFunctionCall,
    added: Vec<ColumnDef>,
) -> Result<(), TestCaseError> {
    let mut columns = source.schema.columns.clone();
    columns.extend(added);
    let row = TableFunctionScan::new("g".into(), source.rows(), call.clone(), columns.clone());
    let batch = BatchTableFunctionScan::new("g".into(), source.batches(), call, columns);
    source.check(Box::new(row), Box::new(batch))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn series_equals_the_row_form(source in source(), (call, added) in series_call()) {
        check(&source, call, added)?;
    }

    #[test]
    fn unnest_and_values_equal_the_row_form(source in source(), values in any::<bool>()) {
        let (call, added) = if values { values_call() } else { unnest_call() };
        check(&source, call, added)?;
    }
}

fn series_over_one_row(stop: i64) -> (Source, TableFunctionCall, Vec<ColumnDef>) {
    let source = Source {
        batches: vec![vec![Vec::new()]],
        fails: false,
        forms: None,
        schema: schema_of(&[]),
    };
    let call = TableFunctionCall::Series {
        start: Expression::Literal(Value::Int64(1)),
        stop: Expression::Literal(Value::Int64(stop)),
        step: Expression::Literal(Value::Int64(1)),
        ty: ColumnType::Int64,
    };
    (source, call, vec![column(ColumnType::Int64)])
}

// WHAT: a call of 2500 rows over one row of no columns (the shape of
// `FROM generate_series(1, 2500)`) comes out as batches of 1024, 1024 and 452
// rows, the values 1 to 2500. WHY: the sizes show that a call is cut at the
// border and resumed, not restarted. HOW: read the batches and their sizes.
#[test]
fn a_long_call_is_cut_into_full_batches() {
    let (source, call, added) = series_over_one_row(2500);
    let mut scan = BatchTableFunctionScan::new("g".into(), source.batches(), call, added);
    let (mut sizes, mut values) = (Vec::new(), Vec::new());
    while let Some(batch) = scan.next_batch().unwrap() {
        sizes.push(batch.row_count());
        values.extend(batch.into_rows().into_iter().map(|row| row[0].clone()));
    }
    assert_eq!(sizes, vec![1024, 1024, 452]);
    assert_eq!(values, (1..=2500).map(Value::Int64).collect::<Vec<_>>());
}

// WHAT: a call at the row cap gives its first batches at once, and a call
// past the cap fails before its first row. WHY: the row form streams its
// calls; a batch form that built a call up front would take seconds and
// gigabytes (`rows_are_made_one_at_a_time` in the row operator). HOW: three
// batches of a 100 000 000-row call under a loose time bound; one row past
// the cap is an error.
#[test]
fn calls_are_streamed_and_the_cap_holds() {
    let started = std::time::Instant::now();
    let (source, call, added) = series_over_one_row(TABLE_FUNCTION_ROWS_MAX as i64);
    let mut scan = BatchTableFunctionScan::new("g".into(), source.batches(), call, added);
    for first in [1i64, 1025, 2049] {
        let rows = scan.next_batch().unwrap().unwrap().into_rows();
        assert_eq!((rows.len(), &rows[0][0]), (1024, &Value::Int64(first)));
    }
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
    let (source, call, added) = series_over_one_row(TABLE_FUNCTION_ROWS_MAX as i64 + 1);
    let mut over = BatchTableFunctionScan::new("g".into(), source.batches(), call, added);
    assert!(over.next_batch().is_err());
}
