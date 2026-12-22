//! DB-84, paths 1 and 4: every batch operator against its row operator.
//!
//! WHAT, the operator contract (decision 123): over the same input, when
//! the row form ends without an error, the batch form gives its rows (exact
//! bytes: same `Value` variant, same float bits) in the same order; the
//! batch form ends with an error (an `Err` or a parked fault) exactly when
//! the row form does. Which error is not part of the contract: the model
//! runs a failed batch plan again under `Volcano` (`model.rs`). Every batch
//! an operator yields holds 1 to 1024 rows.
//! WHY: this is the contract of a batch operator (design, "Verification",
//! path 1); one list of operators (`Op`) covers all five, and a chain of
//! three adjacent batch operators (filter, compute, projection) with no
//! bridge between them.
//! HOW: proptest draws rows over the kernel tests' schema plus a Decimal
//! column (a `Column::Values` column the operators must carry), NULL one
//! time in four, 0, 1, 1023, 1024, 1025, 2049 or a few rows, cut into
//! upstream batches of 1024 rows or of a random size, and a source that may
//! fail after its last row. Expressions and predicates are the kernel tests'
//! random trees, which divide by zero, overflow and fail casts in the middle
//! of a batch. The row form reads the same rows through a row source. In
//! half the cases the batch source gives its columns random picked-row
//! forms (`picked_forms`, DB-91), which every operator test shares.

use proptest::prelude::*;

use super::*;
use crate::execution::kernel::tests::{cell, expression, predicate, Ty, SCHEMA, TYPES};
use crate::execution::operators::derived_scan::DerivedScan;
use crate::execution::test_util::picked_forms;
use crate::execution::{Compute, Executor, Filter, Projection, UnionAll};
use crate::sql::ir::cast::{clear_cast_fault, take_cast_fault};
use crate::sql::ir::expr::BinaryOp;
use crate::sql::ir::function::FunctionId;
use crate::types::{ColumnType, Decimal, Value};

/// The error of a source that fails after its rows.
const SOURCE_FAILS: &str = "the source fails after its rows";

fn schema() -> Schema {
    let column = |name: String, ty: ColumnType| ColumnDef {
        name,
        ty,
        nullable: true,
        default: None,
    };
    let mut columns: Vec<ColumnDef> = SCHEMA
        .iter()
        .enumerate()
        .map(|(index, ty)| {
            let ty = match ty {
                Ty::I32 => ColumnType::Int32,
                Ty::I64 => ColumnType::Int64,
                Ty::F64 => ColumnType::Float8,
                Ty::Bool => ColumnType::Boolean,
                Ty::Text => ColumnType::Varchar(u16::MAX),
            };
            column(format!("c{index}"), ty)
        })
        .collect();
    columns.push(column("d".into(), ColumnType::Numeric));
    Schema {
        name: "t".into(),
        table_id: TableId(1),
        columns,
        primary_key: vec![],
    }
}

const WIDTH: usize = SCHEMA.len() + 1;

/// The rows of one case, in the batches the batch source yields, and
/// whether the source fails after them.
#[derive(Clone, Debug)]
struct Input {
    batches: Vec<Vec<Tuple>>,
    fails: bool,
    /// The seed of the batches' column forms (`picked_forms`), or `None`
    /// for the forms `Batch::from_rows` gives.
    forms: Option<u64>,
}

impl Input {
    /// The input of the batches `range`; only the last part may fail.
    fn part(&self, range: std::ops::Range<usize>) -> Input {
        let fails = self.fails && range.end == self.batches.len();
        Input {
            batches: self.batches[range].to_vec(),
            fails,
            forms: self.forms,
        }
    }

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

pub(crate) struct RowSource {
    pub(crate) rows: std::vec::IntoIter<Tuple>,
    pub(crate) fails: bool,
    pub(crate) schema: Schema,
}

impl Executor for RowSource {
    fn next(&mut self) -> Result<Option<Tuple>> {
        match self.rows.next() {
            Some(row) => Ok(Some(row)),
            None if self.fails => Err(Error::Internal(SOURCE_FAILS.into())),
            None => Ok(None),
        }
    }

    fn schema(&self) -> &Schema {
        &self.schema
    }
}

pub(crate) struct BatchSource {
    pub(crate) batches: std::vec::IntoIter<Vec<Tuple>>,
    pub(crate) fails: bool,
    /// The seed of the batches' column forms (`picked_forms`, DB-91), or
    /// `None` for the forms `Batch::from_rows` gives.
    pub(crate) forms: Option<u64>,
    pub(crate) schema: Schema,
}

impl BatchOperator for BatchSource {
    fn next_batch(&mut self) -> Result<Option<Batch>> {
        match self.batches.next() {
            Some(rows) => {
                let batch = Batch::from_rows(&rows);
                // Each batch draws its own forms: the seed moves with the
                // batches left.
                let left = self.batches.len() as u64;
                Ok(Some(match self.forms {
                    Some(seed) => picked_forms(batch, seed.wrapping_add(left)),
                    None => batch,
                }))
            }
            None if self.fails => Err(Error::Internal(SOURCE_FAILS.into())),
            None => Ok(None),
        }
    }

    fn schema(&self) -> &Schema {
        &self.schema
    }
}

fn input() -> impl Strategy<Value = Input> {
    let max = BATCH_ROW_COUNT_MAX;
    let count = prop_oneof![
        Just(0),
        Just(1),
        Just(max - 1),
        Just(max),
        Just(max + 1),
        Just(2 * max + 1),
        2..40usize,
    ];
    let size = prop_oneof![Just(max), 1..=max];
    let decimal = (-999_999i64..=999_999, 0..=3u8).prop_map(|(mantissa, scale)| {
        Value::Decimal(Decimal::from_i64_with_scale(mantissa, scale))
    });
    let mut row: Vec<BoxedStrategy<Value>> = SCHEMA.iter().map(|&ty| cell(ty)).collect();
    row.push(prop_oneof![1 => Just(Value::Null), 3 => decimal].boxed());
    (count, size, any::<bool>(), forms()).prop_flat_map(move |(count, size, fails, forms)| {
        proptest::collection::vec(row.clone(), count).prop_map(move |rows| Input {
            batches: rows.chunks(size).map(<[Tuple]>::to_vec).collect(),
            fails,
            forms,
        })
    })
}

/// The seed of the column forms of a source: half the cases keep the forms
/// `Batch::from_rows` gives, half draw picked rows (`picked_forms`, DB-91).
pub(crate) fn forms() -> impl Strategy<Value = Option<u64>> + Clone {
    prop_oneof![Just(None), any::<u64>().prop_map(Some)]
}

/// One operator of the contract.
#[derive(Clone, Debug)]
enum Op {
    Filter(Predicate),
    Projection(Vec<usize>),
    Compute(Vec<Expression>),
    /// A derived scan with this row limit.
    Derived(usize),
    /// A union of the batches before and after this index.
    Union(usize),
    /// A filter, then a compute, then a projection of the compute's
    /// columns in reverse order.
    Chain(Predicate, Vec<Expression>),
}

fn op() -> impl Strategy<Value = Op> {
    let typed = || proptest::sample::select(TYPES.to_vec()).prop_flat_map(|ty| expression(ty, 2));
    prop_oneof![
        predicate(2).prop_map(Op::Filter),
        proptest::collection::vec(0..WIDTH, 0..5).prop_map(Op::Projection),
        proptest::collection::vec(typed(), 0..4).prop_map(Op::Compute),
        prop_oneof![Just(usize::MAX), 0..3000usize].prop_map(Op::Derived),
        (0..4usize).prop_map(Op::Union),
        (predicate(1), proptest::collection::vec(typed(), 1..4))
            .prop_map(|(predicate, exprs)| Op::Chain(predicate, exprs)),
    ]
}

type Built = (Box<dyn Executor>, Box<dyn BatchOperator>);

/// The row form and the batch form of `op` over `input`.
fn build(op: &Op, input: &Input) -> Result<Built> {
    Ok(match op {
        Op::Filter(predicate) => (
            Box::new(Filter::from_boxed(
                input.rows(),
                predicate.clone().compile_with_subqueries(&[]),
            )),
            Box::new(BatchFilter::new(
                input.batches(),
                predicate.clone(),
                &[],
                &[],
            )),
        ),
        Op::Projection(cols) => both(
            Projection::new(input.rows(), cols.clone()),
            BatchProjection::new(input.batches(), cols.clone()),
        )?,
        Op::Compute(exprs) => both(
            Compute::new(input.rows(), exprs.clone()),
            BatchCompute::new(input.batches(), exprs.clone(), &[], &[]),
        )?,
        Op::Derived(limit) => {
            let columns = schema().columns;
            let row = DerivedScan::new("d".into(), input.rows(), columns.clone());
            let child = SharedChild::Built(input.batches());
            let mut batch = BatchDerivedScan::new("d".into(), columns, child, None);
            batch.row_limit = *limit;
            (Box::new(row.with_row_limit(*limit)), Box::new(batch))
        }
        Op::Union(split) => {
            let split = (*split).min(input.batches.len());
            let parts = [input.part(0..split), input.part(split..input.batches.len())];
            (
                Box::new(UnionAll::new(parts.iter().map(Input::rows).collect())?),
                Box::new(BatchUnionAll::new(
                    parts.iter().map(Input::batches).collect(),
                )?),
            )
        }
        Op::Chain(predicate, exprs) => {
            let reverse: Vec<usize> = (0..exprs.len()).rev().collect();
            let filter = predicate.clone().compile_with_subqueries(&[]);
            let row = Compute::new(
                Box::new(Filter::from_boxed(input.rows(), filter)),
                exprs.clone(),
            );
            let batch = BatchFilter::new(input.batches(), predicate.clone(), &[], &[]);
            let batch = BatchCompute::new(Box::new(batch), exprs.clone(), &[], &[]);
            let (row, batch) = both(row, batch)?;
            both(
                Projection::new(row, reverse.clone()),
                BatchProjection::new(batch, reverse),
            )?
        }
    })
}

/// Both forms, or the error both constructors give (the batch form shares
/// the row form's checks).
fn both<R, B>(row: Result<R>, batch: Result<B>) -> Result<Built>
where
    R: Executor + 'static,
    B: BatchOperator + 'static,
{
    let text = |result: &std::result::Result<(), &Error>| result.err().map(ToString::to_string);
    assert_eq!(
        text(&row.as_ref().map(|_| ())),
        text(&batch.as_ref().map(|_| ()))
    );
    Ok((Box::new(row?), Box::new(batch?)))
}

/// What one form gave: its rows (exact bytes) and whether it failed (an
/// `Err` that ended it, or a fault it left in the cell).
pub(crate) type Outcome = (Vec<u8>, bool);

pub(crate) fn drain_rows(mut op: Box<dyn Executor>) -> Outcome {
    clear_cast_fault();
    let mut rows = Vec::new();
    let end = loop {
        match op.next() {
            Ok(Some(row)) => rows.push(row),
            Ok(None) => break false,
            Err(_) => break true,
        }
    };
    let failed = end | take_cast_fault().is_some();
    (bincode::serialize(&rows).unwrap(), failed)
}

pub(crate) fn drain_batches(op: &mut dyn BatchOperator) -> Outcome {
    clear_cast_fault();
    let mut rows = Vec::new();
    let end = loop {
        match op.next_batch() {
            Ok(Some(batch)) => {
                let count = batch.row_count();
                assert!((1..=BATCH_ROW_COUNT_MAX).contains(&count), "{count} rows");
                rows.extend(batch.into_rows());
            }
            Ok(None) => break false,
            Err(_) => break true,
        }
    };
    let failed = end | take_cast_fault().is_some();
    (bincode::serialize(&rows).unwrap(), failed)
}

/// The contract: both forms build or both fail to; they fail together, and
/// give the same rows when they do not.
fn check(op: &Op, input: &Input) -> std::result::Result<(), TestCaseError> {
    let Ok((row, mut batch)) = build(op, input) else {
        return Ok(());
    };
    prop_assert_eq!(row.schema().columns.len(), batch.schema().columns.len());
    let (expected, got) = (drain_rows(row), drain_batches(&mut *batch));
    prop_assert_eq!(got.1, expected.1, "failure of {:?}", op);
    prop_assert!(expected.1 || got.0 == expected.0, "rows of {:?}", op);
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn every_batch_operator_equals_its_row_operator(op in op(), input in input()) {
        check(&op, &input)?;
    }
}

// WHAT: a BatchCompute whose expressions are some kernel and some declined
// (a Decimal column has no kernel, a two-argument function has none) gives
// the row Compute's rows, over inputs of several batches of different rows.
// WHY (path 4): a declined expression shares one row form of its batch with
// the others (DB-90); a row form kept from another batch, or built from
// another column set, would give another batch's values here.
// HOW: two to four expressions, each a random typed tree or one of four
// fixed declined forms over the Decimal column (c8) and two integer columns,
// through the contract's own `check`.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn compute_with_declined_and_kernel_expressions_equals_the_row_compute(
        exprs in proptest::collection::vec(
            prop_oneof![
                proptest::sample::select(TYPES.to_vec()).prop_flat_map(|ty| expression(ty, 2)),
                proptest::sample::select(declined()),
            ],
            2..5,
        ),
        input in input(),
    ) {
        check(&Op::Compute(exprs), &input)?;
    }
}

/// Expressions the kernels decline: over the Decimal column (`Values`), and
/// a two-argument function.
fn declined() -> Vec<Expression> {
    let decimal = || Box::new(Expression::Column(SCHEMA.len()));
    vec![
        Expression::BinaryOp {
            op: BinaryOp::Add,
            left: decimal(),
            right: decimal(),
        },
        Expression::Cast {
            input: decimal(),
            to: ColumnType::Float8,
        },
        Expression::Function {
            id: FunctionId::Coalesce,
            args: vec![*decimal(), *decimal()],
        },
        Expression::Function {
            id: FunctionId::Greatest,
            args: vec![Expression::Column(0), Expression::Column(1)],
        },
        // DB-93, the narrowed row form. Several columns out of order (c5, then
        // the last column c8, then c4): the closure sees them as 0, 2 and 1.
        Expression::BinaryOp {
            op: BinaryOp::Add,
            left: Box::new(Expression::Column(5)),
            right: Box::new(Expression::BinaryOp {
                op: BinaryOp::Add,
                left: Box::new(Expression::Cast {
                    input: decimal(),
                    to: ColumnType::Float8,
                }),
                right: Box::new(Expression::Column(4)),
            }),
        },
        // The same two columns twice, the Decimal column first.
        Expression::BinaryOp {
            op: BinaryOp::Add,
            left: Box::new(Expression::Cast {
                input: decimal(),
                to: ColumnType::Float8,
            }),
            right: Box::new(Expression::BinaryOp {
                op: BinaryOp::Add,
                left: Box::new(Expression::Column(4)),
                right: Box::new(Expression::BinaryOp {
                    op: BinaryOp::Add,
                    left: Box::new(Expression::Column(4)),
                    right: Box::new(Expression::Cast {
                        input: decimal(),
                        to: ColumnType::Float8,
                    }),
                }),
            }),
        },
        // No column at all: a Decimal literal has no kernel.
        Expression::Literal(Value::Decimal(Decimal::from_i64_with_scale(12345, 2))),
    ]
}
