//! Expression kernels of the batch model (DB-80, step 2 of
//! `docs/plan-batch-executor.md`): an `Expression` evaluated over a whole
//! `Batch`, one column at a time.
//!
//! The row evaluator (`Expression::compile_value`) is the oracle. The entry
//! point, `ColumnExpression::evaluate`, first tries the kernels. A kernel
//! declines (`Fallback`) on an expression or a type it does not cover, on a
//! `Column::Values` column, and on any row that fails. The entry point then
//! runs the row evaluator over the batch, row by row, so its result is the
//! row evaluator's in every case.
//!
//! Error rule: the kernels are pure and record no fault. When one row of a
//! batch fails, the whole batch runs through the row evaluator in row order,
//! and that records the fault (`record_cast_fault`). So the fault the
//! statement raises is the row evaluator's: the first failing row in row
//! order, and in that row the first failing node in the row evaluator's
//! order. A fault recorded by an earlier batch stays first, because the cell
//! keeps the first fault.
//!
//! The rules where Arrow differs from the engine (the design's numbering):
//! 1. float arithmetic runs `float8_op` per row (`float_arithmetic`);
//! 2. integer arithmetic uses only the checked Arrow kernels (`arithmetic`);
//! 3. a float comparison runs the engine comparator per row (`compare`);
//! 4. a CAST runs `cast_value` per row, so float to integer rounds half to
//!    even with the engine range check (`per_row`, and `per_element` for the
//!    hot casts of DB-98);
//! 5. a function runs `function::call` per row (`per_row`, and
//!    `per_element` and `extreme_pair` for the hot functions of DB-98);
//! 7. AND, OR, CASE and COALESCE evaluate each later operand only on the rows
//!    the earlier ones leave open (`kleene`, `case`, `coalesce`).

use std::cell::OnceCell;
use std::sync::Arc;

use arrow_arith::{boolean, numeric};
use arrow_array::builder::PrimitiveBuilder;
use arrow_array::types::{Float64Type, Int32Type};
use arrow_array::{
    new_null_array, Array, ArrayRef, ArrowPrimitiveType, BooleanArray, Float64Array, Int32Array,
    Int64Array, NullArray, PrimitiveArray, StringArray, UInt32Array,
};
use arrow_ord::cmp;
use arrow_select::{interleave::interleave, take::take};

use crate::execution::batch::{column_values, take_rows, Batch, Column, PICKED_NULL};
use crate::sql::ir::cast::cast_value;
use crate::sql::ir::expr::{
    eval_compare, expr_contains_correlated, float8_op, BinaryOp, CompareOp, CorrelatedEvaluator,
    Expression, InSubquerySet, Predicate,
};
use crate::sql::ir::function::{self, FunctionId};
use crate::types::{ColumnType, Float8, Tuple, Value};

/// A kernel declines this input: an uncovered expression or type, or a row
/// that fails. The entry point then runs the row evaluator.
#[derive(Debug)]
struct Fallback;

/// An expression compiled for batches: the kernels, and the row evaluator
/// they fall back to.
pub struct ColumnExpression {
    expression: Expression,
    /// The batch columns `row` reads, ascending, when `row` was compiled from
    /// the expression with its columns renumbered to 0..k in that order
    /// (DB-93); `None` when `row` reads the full row.
    ///
    /// Safety rule: an expression is narrowed only when
    /// `expr_contains_correlated` is false. A correlated form reads the outer
    /// tuple by `outer_cols`, not through `Column`, so it keeps the full row.
    /// Every other node reads the tuple only through `Expression::Column`
    /// (`InSubquery` sets are captured by index, not by row).
    narrow: Option<Vec<usize>>,
    row: Box<dyn Fn(&Tuple) -> Value + Send>,
}

impl ColumnExpression {
    /// `subqueries` and `correlated` are the statement's, as for
    /// `Expression::compile_value`. The kernels cover no subquery form; the
    /// row evaluator runs those.
    pub fn new(
        expression: Expression,
        subqueries: &[InSubquerySet],
        correlated: &[CorrelatedEvaluator],
    ) -> ColumnExpression {
        if expr_contains_correlated(&expression) {
            let row = expression.clone().compile_value(subqueries, correlated);
            return ColumnExpression {
                expression,
                narrow: None,
                row,
            };
        }
        let mut narrowed = expression.clone();
        let mut referenced = Vec::new();
        narrowed.for_each_column(&mut |index| referenced.push(*index));
        referenced.sort_unstable();
        referenced.dedup();
        narrowed.for_each_column(&mut |index| {
            *index = referenced
                .binary_search(index)
                .expect("a column read was listed");
        });
        let row = narrowed.compile_value(subqueries, correlated);
        ColumnExpression {
            expression,
            narrow: Some(referenced),
            row,
        }
    }

    /// The value of the expression for each row of `batch`, in row order.
    /// Equal to the row evaluator's values and faults (see the module doc).
    pub fn evaluate(&self, batch: &Batch) -> Column {
        self.evaluate_with(batch, &RowsOnce::new())
    }

    /// `evaluate`, for an operator that evaluates several expressions on
    /// `batch`: `rows` is made once for the batch, and shared by every
    /// expression that declines. `rows` must be this batch's, and only its.
    pub fn evaluate_with(&self, batch: &Batch, rows: &RowsOnce) -> Column {
        if let Ok(array) = evaluate(&self.expression, &Input::of(batch)) {
            assert_eq!(array.len(), batch.row_count(), "a kernel keeps every row");
            return Column::Arrow(array);
        }
        let values = match &self.narrow {
            Some(referenced) => self.evaluate_narrow(batch, referenced),
            None => {
                let rows = rows.of(batch);
                assert_eq!(rows.len(), batch.row_count(), "the rows are this batch's");
                rows.iter().map(|row| (self.row)(row)).collect()
            }
        };
        let column = Column::from_values(values);
        assert_eq!(column.len(), batch.row_count());
        column
    }

    /// The row evaluator over the referenced columns only: one scratch tuple
    /// of `referenced.len()` values, each row's values cloned into it.
    fn evaluate_narrow(&self, batch: &Batch, referenced: &[usize]) -> Vec<Value> {
        // A batch of zero rows has zero columns (see `evaluate`).
        if batch.row_count() == 0 {
            return Vec::new();
        }
        let sources: Vec<ValueSource> = referenced
            .iter()
            .map(|&index| {
                let column = batch.columns().get(index).expect("a referenced column");
                assert_eq!(column.len(), batch.row_count(), "a column has every row");
                ValueSource::of(column)
            })
            .collect();
        let mut scratch: Tuple = vec![Value::Null; sources.len()];
        (0..batch.row_count())
            .map(|row| {
                for (slot, source) in scratch.iter_mut().zip(&sources) {
                    slot.clone_from(source.get(row));
                }
                (self.row)(&scratch)
            })
            .collect()
    }
}

/// The values of one column, read by row without a copy of the column where
/// it is already a list of `Value`.
enum ValueSource<'a> {
    List(&'a [Value]),
    Picked(&'a [Value], &'a [u32]),
    /// An Arrow column (or a pick of one), made into values once.
    Owned(Vec<Value>),
}

impl<'a> ValueSource<'a> {
    fn of(column: &'a Column) -> ValueSource<'a> {
        match column {
            Column::Values(values) => ValueSource::List(values),
            Column::Picked(picked) => match picked.base() {
                Column::Values(values) => ValueSource::Picked(values, picked.rows()),
                _ => ValueSource::Owned(column_values(column.clone())),
            },
            Column::Arrow(_) => ValueSource::Owned(column_values(column.clone())),
        }
    }

    fn get(&self, row: usize) -> &Value {
        static NULL: Value = Value::Null;
        match self {
            ValueSource::List(values) => &values[row],
            ValueSource::Picked(values, rows) => match rows[row] {
                PICKED_NULL => &NULL,
                base_row => &values[base_row as usize],
            },
            ValueSource::Owned(values) => &values[row],
        }
    }
}

/// The rows of one batch, made when the first expression declines and kept
/// for the others (DB-90): a declined expression cost a conversion of the
/// whole batch to rows each, before.
///
/// NOTE: one holder serves one batch. It does not hold the batch, so that an
/// operator makes it per batch with no borrow; `of` checks the row count.
pub struct RowsOnce(OnceCell<Vec<Tuple>>);

impl RowsOnce {
    pub fn new() -> RowsOnce {
        RowsOnce(OnceCell::new())
    }

    fn of(&self, batch: &Batch) -> &[Tuple] {
        self.0.get_or_init(|| batch.clone().into_rows())
    }
}

impl Default for RowsOnce {
    fn default() -> Self {
        Self::new()
    }
}

/// The columns a kernel reads: the batch's Arrow arrays and picks of Arrow
/// arrays, `None` for a list of `Value` or a pick of one (a kernel that
/// reads one declines).
struct Input {
    columns: Vec<Option<InputColumn>>,
    row_count: usize,
}

/// One column of an `Input`: rows `rows` of `array` (all of them, in order,
/// for `None`), made flat on its first read, so a column no kernel reads is
/// never copied.
struct InputColumn {
    array: ArrayRef,
    rows: Option<Arc<[u32]>>,
    flat: OnceCell<ArrayRef>,
}

impl InputColumn {
    fn new(array: ArrayRef, rows: Option<Arc<[u32]>>) -> InputColumn {
        InputColumn {
            array,
            rows,
            flat: OnceCell::new(),
        }
    }

    fn read(&self) -> ArrayRef {
        let Some(rows) = &self.rows else {
            return self.array.clone();
        };
        let flat = self.flat.get_or_init(|| take_rows(&self.array, rows));
        assert_eq!(flat.len(), rows.len());
        flat.clone()
    }
}

impl Input {
    fn of(batch: &Batch) -> Input {
        let columns = batch
            .columns()
            .iter()
            .map(|column| match column {
                Column::Arrow(array) => Some(InputColumn::new(array.clone(), None)),
                Column::Picked(picked) => match picked.base() {
                    Column::Arrow(array) => {
                        Some(InputColumn::new(array.clone(), Some(picked.rows().clone())))
                    }
                    _ => None,
                },
                Column::Values(_) => None,
            })
            .collect();
        Input {
            columns,
            row_count: batch.row_count(),
        }
    }

    /// The array of column `index`; `None` for a column no kernel reads.
    fn column(&self, index: usize) -> Option<ArrayRef> {
        self.columns.get(index)?.as_ref().map(InputColumn::read)
    }

    /// The rows at `rows` (indexes into this input), in that order: picks
    /// of the same arrays, composed, so no value is copied here.
    fn take(&self, rows: &[usize]) -> Input {
        assert!(rows.iter().all(|&row| row < self.row_count));
        // Columns of one pick (or all the flat ones) share one mapping, made
        // once; the key is the address of the columns' own row numbers.
        let mut mappings: Vec<(Option<*const u32>, Arc<[u32]>)> = Vec::new();
        let columns = self
            .columns
            .iter()
            .map(|column| {
                column.as_ref().map(|column| {
                    let key = column
                        .rows
                        .as_ref()
                        .map(|rows| Arc::as_ptr(rows).cast::<u32>());
                    let picked = match mappings.iter().find(|(seen, _)| *seen == key) {
                        Some((_, picked)) => picked.clone(),
                        None => {
                            let picked: Arc<[u32]> = rows
                                .iter()
                                .map(|&row| match &column.rows {
                                    Some(base_rows) => base_rows[row],
                                    None => u32::try_from(row).expect("a batch row index fits u32"),
                                })
                                .collect();
                            mappings.push((key, picked.clone()));
                            picked
                        }
                    };
                    InputColumn::new(column.array.clone(), Some(picked))
                })
            })
            .collect();
        Input {
            columns,
            row_count: rows.len(),
        }
    }
}

/// The Arrow array of `values`, as `Batch::from_rows` would build it, or
/// `Fallback` when it would stay a list of `Value`.
fn arrow_of(values: Vec<Value>) -> Result<ArrayRef, Fallback> {
    match Column::from_values(values) {
        Column::Arrow(array) => Ok(array),
        Column::Values(_) => Err(Fallback),
        Column::Picked(_) => unreachable!("`from_values` gives a flat column"),
    }
}

fn is_null_array(array: &ArrayRef) -> bool {
    array.as_any().is::<NullArray>()
}

fn evaluate(expression: &Expression, input: &Input) -> Result<ArrayRef, Fallback> {
    let array = match expression {
        // `get`: a batch of zero rows has zero columns.
        Expression::Column(index) => input.column(*index).ok_or(Fallback)?,
        Expression::Literal(value) => {
            // One row, repeated by `take`: `from_values` of the whole batch
            // would build a row per value (measured 4 times the row path).
            repeat(value.clone(), input.row_count)?
        }
        Expression::BinaryOp { op, left, right } => {
            arithmetic(*op, &evaluate(left, input)?, &evaluate(right, input)?)?
        }
        Expression::Predicate(predicate) => Arc::new(evaluate_predicate(predicate, input)?),
        Expression::Case {
            branches,
            else_expr,
        } => case(branches, else_expr.as_deref(), input)?,
        Expression::Cast { input: inner, to } => cast(inner, to, input)?,
        Expression::Function {
            id: FunctionId::Coalesce,
            args,
        } => coalesce(args, input)?,
        // Every one-argument function is pure (`NextValue` takes three).
        Expression::Function { id, args } if args.len() == 1 => {
            let def = function::def_of(*id);
            let array = evaluate(&args[0], input)?;
            match (id, array.as_any().downcast_ref::<Float64Array>()) {
                (FunctionId::Cos | FunctionId::Sin | FunctionId::Floor, Some(floats)) => {
                    per_element::<Float64Type, Float64Type>(floats, |value| {
                        function::call(def, &[value])
                    })?
                }
                _ => per_row(&array, |value| function::call(def, &[value]))?,
            }
        }
        Expression::Function {
            id: id @ (FunctionId::Greatest | FunctionId::Least),
            args,
        } if args.len() == 2 => {
            let def = function::def_of(*id);
            let (left, right) = (evaluate(&args[0], input)?, evaluate(&args[1], input)?);
            extreme_pair(def, &left, &right)?
        }
        _ => return Err(Fallback),
    };
    assert_eq!(array.len(), input.row_count);
    Ok(array)
}

/// `value` in each of `row_count` rows.
fn repeat(value: Value, row_count: usize) -> Result<ArrayRef, Fallback> {
    let one = arrow_of(vec![value])?;
    let zeros = UInt32Array::from(vec![0; row_count]);
    Ok(take(one.as_ref(), &zeros, None).expect("row 0 of a one-row array"))
}

/// Rule 4 (DB-98). The hot casts run `cast_value` on one element at a time
/// over the Arrow buffer, with no column of `Value` in between; the rest go
/// through `per_row`.
fn cast(inner: &Expression, to: &ColumnType, input: &Input) -> Result<ArrayRef, Fallback> {
    if let Expression::Literal(value) = inner {
        // A literal cast is one cast, repeated; a failing cast declines.
        let cast = cast_value(value.clone(), to).map_err(|_| Fallback)?;
        return repeat(cast, input.row_count);
    }
    let array = evaluate(inner, input)?;
    let to_value = |value| cast_value(value, to);
    if let (Some(floats), ColumnType::Int32) = (array.as_any().downcast_ref::<Float64Array>(), to) {
        return per_element::<Float64Type, Int32Type>(floats, to_value);
    }
    if let (Some(ints), ColumnType::Float8) = (array.as_any().downcast_ref::<Int32Array>(), to) {
        return per_element::<Int32Type, Float64Type>(ints, to_value);
    }
    // A text cast to VARCHAR(max) changes nothing when no value is longer
    // than `max` bytes: `fit_text` neither truncates nor fails (the bytes
    // bound the characters from above). A longer value declines.
    if let (Some(texts), ColumnType::Varchar(max)) =
        (array.as_any().downcast_ref::<StringArray>(), to)
    {
        let fits = texts
            .iter()
            .flatten()
            .all(|text| text.len() <= usize::from(*max));
        return if fits { Ok(array) } else { Err(Fallback) };
    }
    per_row(&array, to_value)
}

/// A native element of an Arrow primitive array that has a `Value` form.
trait Element: Sized {
    fn wrap(self) -> Value;
    fn unwrap(value: Value) -> Self;
}

impl Element for f64 {
    fn wrap(self) -> Value {
        Value::Float8(Float8(self))
    }
    fn unwrap(value: Value) -> f64 {
        match value {
            Value::Float8(Float8(f)) => f,
            other => unreachable!("a float8 result, not {other:?}"),
        }
    }
}

impl Element for i32 {
    fn wrap(self) -> Value {
        Value::Int32(self)
    }
    fn unwrap(value: Value) -> i32 {
        match value {
            Value::Int32(n) => n,
            other => unreachable!("an int32 result, not {other:?}"),
        }
    }
}

impl Element for i64 {
    fn wrap(self) -> Value {
        Value::Int64(self)
    }
    fn unwrap(value: Value) -> i64 {
        match value {
            Value::Int64(n) => n,
            other => unreachable!("an int64 result, not {other:?}"),
        }
    }
}

/// DB-98: `f` (the row evaluator's own function) on each non-NULL element of
/// `array`, over the buffer. NULL stays NULL, as `cast_value` and a strict
/// function give. Any error declines, and the row path raises it.
fn per_element<T, R>(
    array: &PrimitiveArray<T>,
    f: impl Fn(Value) -> crate::common::Result<Value>,
) -> Result<ArrayRef, Fallback>
where
    T: ArrowPrimitiveType,
    R: ArrowPrimitiveType,
    T::Native: Element,
    R::Native: Element,
{
    // A builder with the length known, not `collect` through `Result`.
    let mut builder = PrimitiveBuilder::<R>::with_capacity(array.len());
    for element in array.iter() {
        match element {
            None => builder.append_null(),
            Some(native) => match f(native.wrap()) {
                Ok(value) => builder.append_value(R::Native::unwrap(value)),
                Err(_) => return Err(Fallback),
            },
        }
    }
    Ok(Arc::new(builder.finish()))
}

/// DB-98: `greatest` or `least` of two columns of one number type, `call`
/// per row with a NULL passed as `Value::Null` (the functions are not strict).
/// Two types, or a type not listed, decline.
fn extreme_pair(
    def: &function::FunctionDef,
    left: &ArrayRef,
    right: &ArrayRef,
) -> Result<ArrayRef, Fallback> {
    fn pairs<T>(
        def: &function::FunctionDef,
        left: &PrimitiveArray<T>,
        right: &PrimitiveArray<T>,
    ) -> Result<ArrayRef, Fallback>
    where
        T: ArrowPrimitiveType,
        T::Native: Element,
    {
        let argument = |array: &PrimitiveArray<T>, row: usize| match array.is_null(row) {
            true => Value::Null,
            false => array.value(row).wrap(),
        };
        let mut result = Vec::with_capacity(left.len());
        for row in 0..left.len() {
            match function::call(def, &[argument(left, row), argument(right, row)]) {
                Ok(Value::Null) => result.push(None),
                Ok(value) => result.push(Some(T::Native::unwrap(value))),
                Err(_) => return Err(Fallback),
            }
        }
        Ok(Arc::new(PrimitiveArray::<T>::from_iter(result)))
    }
    assert_eq!(left.len(), right.len());
    // An all-NULL side leaves the other side's value in every row.
    if is_null_array(left) {
        return Ok(right.clone());
    }
    if is_null_array(right) {
        return Ok(left.clone());
    }
    if let (Some(left), Some(right)) = (
        left.as_any().downcast_ref::<Int32Array>(),
        right.as_any().downcast_ref::<Int32Array>(),
    ) {
        return pairs(def, left, right);
    }
    if let (Some(left), Some(right)) = (
        left.as_any().downcast_ref::<Int64Array>(),
        right.as_any().downcast_ref::<Int64Array>(),
    ) {
        return pairs(def, left, right);
    }
    if let (Some(left), Some(right)) = (
        left.as_any().downcast_ref::<Float64Array>(),
        right.as_any().downcast_ref::<Float64Array>(),
    ) {
        return pairs(def, left, right);
    }
    Err(Fallback)
}

/// Rules 4 and 5: `f` (the row evaluator's own function) on each row.
///
/// NOTE (design deviation): the design asks for a loop over the Arrow
/// buffers; this one goes through `Value` (`column_values`, then
/// `Column::from_values`), which is exact by construction for every CAST and
/// every one-argument function, at the cost of a `Value` per row. The hot
/// forms have a typed loop (`per_element`, DB-98).
fn per_row(
    array: &ArrayRef,
    f: impl Fn(Value) -> crate::common::Result<Value>,
) -> Result<ArrayRef, Fallback> {
    let values = column_values(Column::Arrow(array.clone()))
        .into_iter()
        .map(|value| f(value).map_err(|_| Fallback))
        .collect::<Result<Vec<Value>, Fallback>>()?;
    arrow_of(values)
}

/// `left op right`. A NULL operand gives NULL before any type check, as in
/// `eval_binary_op`, so an all-NULL operand gives an all-NULL result.
fn arithmetic(op: BinaryOp, left: &ArrayRef, right: &ArrayRef) -> Result<ArrayRef, Fallback> {
    assert_eq!(left.len(), right.len());
    if is_null_array(left) || is_null_array(right) {
        return Ok(Arc::new(NullArray::new(left.len())));
    }
    let floats = (
        left.as_any().downcast_ref::<Float64Array>(),
        right.as_any().downcast_ref::<Float64Array>(),
    );
    if let (Some(left), Some(right)) = floats {
        return float_arithmetic(op, left, right);
    }
    let integers = left.data_type() == right.data_type()
        && (left.as_any().is::<Int32Array>() || left.as_any().is::<Int64Array>());
    if !integers {
        // Mixed or non-number operands: the row evaluator converts or fails.
        return Err(Fallback);
    }
    // Rule 2: the checked kernels only; an overflow or a zero divisor is an
    // Arrow error, and the row evaluator gives the engine's error.
    let result = match op {
        BinaryOp::Add => numeric::add(left, right),
        BinaryOp::Sub => numeric::sub(left, right),
        BinaryOp::Mul => numeric::mul(left, right),
        BinaryOp::Div => numeric::div(left, right),
    };
    result.map_err(|_| Fallback)
}

/// Rule 1: the engine's `float8_op` per row, which raises where Arrow gives
/// an infinity, a NaN or a zero.
///
/// NOTE (design deviation): the design's first choice is the Arrow kernel
/// plus a post-check; the post-check would repeat `float8_op`'s conditions
/// (dividend NaN, finite operands, zero from nonzero), so this is the
/// design's fallback choice, the custom loop, calling `float8_op` itself.
fn float_arithmetic(
    op: BinaryOp,
    left: &Float64Array,
    right: &Float64Array,
) -> Result<ArrayRef, Fallback> {
    let mut values = Vec::with_capacity(left.len());
    for row in 0..left.len() {
        if left.is_null(row) || right.is_null(row) {
            values.push(None);
            continue;
        }
        match float8_op(op, left.value(row), right.value(row)) {
            Ok(Value::Float8(result)) => values.push(Some(result.0)),
            Ok(other) => unreachable!("float8_op gives a float8, not {other:?}"),
            Err(_) => return Err(Fallback),
        }
    }
    Ok(Arc::new(Float64Array::from(values)))
}

fn evaluate_predicate(predicate: &Predicate, input: &Input) -> Result<BooleanArray, Fallback> {
    let truth = match predicate {
        Predicate::Compare { op, left, right } => {
            compare(*op, &evaluate(left, input)?, &evaluate(right, input)?)?
        }
        Predicate::And(left, right) => kleene(left, right, false, input)?,
        Predicate::Or(left, right) => kleene(left, right, true, input)?,
        Predicate::Not(inner) => {
            boolean::not(&evaluate_predicate(inner, input)?).expect("NOT of a boolean array")
        }
        // Never NULL: IS NULL turns a NULL into a truth value, and a NULL
        // array (`NullArray`) is NULL in every row.
        Predicate::IsNull(inner) => {
            let inner = evaluate(inner, input)?;
            match is_null_array(&inner) {
                true => BooleanArray::from(vec![true; input.row_count]),
                false => boolean::is_null(inner.as_ref()).expect("IS NULL of an array"),
            }
        }
        _ => return Err(Fallback),
    };
    assert_eq!(truth.len(), input.row_count);
    Ok(truth)
}

/// `left op right` in three-valued logic: NULL is UNKNOWN.
fn compare(op: CompareOp, left: &ArrayRef, right: &ArrayRef) -> Result<BooleanArray, Fallback> {
    assert_eq!(left.len(), right.len());
    if is_null_array(left) || is_null_array(right) {
        return Ok(BooleanArray::new_null(left.len()));
    }
    let floats = (
        left.as_any().downcast_ref::<Float64Array>(),
        right.as_any().downcast_ref::<Float64Array>(),
    );
    if let (Some(left), Some(right)) = floats {
        // Rule 3: the engine comparator; Arrow's total order splits -0.0
        // from 0.0 and orders NaNs by their bits.
        return Ok((0..left.len())
            .map(|row| {
                let value = |array: &Float64Array| Value::Float8(Float8(array.value(row)));
                if left.is_null(row) || right.is_null(row) {
                    return None;
                }
                eval_compare(op, &value(left), &value(right))
            })
            .collect());
    }
    if left.data_type() != right.data_type() {
        // Int32 against Int64, or a pair `compare_sql` calls UNKNOWN.
        return Err(Fallback);
    }
    // One type of Int32, Int64, Boolean, Utf8 or Binary: Arrow's order is
    // the engine's (numbers, false before true, bytewise strings).
    let result = match op {
        CompareOp::Eq => cmp::eq(left, right),
        CompareOp::Neq => cmp::neq(left, right),
        CompareOp::Lt => cmp::lt(left, right),
        CompareOp::Lte => cmp::lt_eq(left, right),
        CompareOp::Gt => cmp::gt(left, right),
        CompareOp::Gte => cmp::gt_eq(left, right),
    };
    Ok(result.expect("two arrays of one ordered type"))
}

/// Rule 7: Kleene AND (`decides` false) or OR (`decides` true). The right
/// side runs only on the rows the left side leaves open, as in the row
/// evaluator, so it cannot fail on a row the left side decides.
///
/// The open rows are picks of the input's columns (`Input::take`, DB-91):
/// only a column the right side reads is copied.
fn kleene(
    left: &Predicate,
    right: &Predicate,
    decides: bool,
    input: &Input,
) -> Result<BooleanArray, Fallback> {
    let left = evaluate_predicate(left, input)?;
    let open: Vec<usize> = (0..left.len())
        .filter(|&row| left.is_null(row) || left.value(row) != decides)
        .collect();
    if open.is_empty() {
        return Ok(left);
    }
    let right = evaluate_predicate(right, &input.take(&open))?;
    // Back to full length: UNKNOWN on the decided rows, where the left side
    // wins the Kleene combination.
    let mut scattered = vec![None; left.len()];
    for (offset, &row) in open.iter().enumerate() {
        scattered[row] = right.is_valid(offset).then(|| right.value(offset));
    }
    let scattered = BooleanArray::from(scattered);
    let combined = if decides {
        boolean::or_kleene(&left, &scattered)
    } else {
        boolean::and_kleene(&left, &scattered)
    };
    Ok(combined.expect("two boolean arrays of one length"))
}

/// Rule 7 for CASE: each condition runs on the rows no earlier branch took,
/// and each result only on the rows its branch takes.
fn case(
    branches: &[(Predicate, Expression)],
    else_expr: Option<&Expression>,
    input: &Input,
) -> Result<ArrayRef, Fallback> {
    let mut assembly = Assembly::new(input.row_count);
    let mut open: Vec<usize> = (0..input.row_count).collect();
    for (condition, result) in branches {
        if open.is_empty() {
            break;
        }
        let rows = input.take(&open);
        let truth = evaluate_predicate(condition, &rows)?;
        let (taken, rest): (Vec<usize>, Vec<usize>) =
            (0..open.len()).partition(|&k| truth.is_valid(k) && truth.value(k));
        if !taken.is_empty() {
            let values = evaluate(result, &rows.take(&taken))?;
            assembly.add(values, taken.iter().enumerate().map(|(j, &k)| (open[k], j)));
        }
        open = rest.iter().map(|&k| open[k]).collect();
    }
    if let (Some(else_expr), false) = (else_expr, open.is_empty()) {
        let values = evaluate(else_expr, &input.take(&open))?;
        assembly.add(values, open.iter().enumerate().map(|(j, &row)| (row, j)));
    }
    assembly.finish()
}

/// Rule 7 for COALESCE: each argument runs only on the rows every earlier
/// argument left NULL.
fn coalesce(args: &[Expression], input: &Input) -> Result<ArrayRef, Fallback> {
    let mut assembly = Assembly::new(input.row_count);
    let mut open: Vec<usize> = (0..input.row_count).collect();
    for arg in args {
        if open.is_empty() {
            break;
        }
        let values = evaluate(arg, &input.take(&open))?;
        // `logical_nulls`: a `NullArray` has no null buffer of its own.
        let nulls = values.logical_nulls();
        let (found, rest): (Vec<usize>, Vec<usize>) =
            (0..open.len()).partition(|&k| nulls.as_ref().is_none_or(|nulls| nulls.is_valid(k)));
        assembly.add(values, found.iter().map(|&k| (open[k], k)));
        open = rest.iter().map(|&k| open[k]).collect();
    }
    assembly.finish()
}

/// A result put together from parts: each output row comes from one row of
/// one part, or is NULL.
struct Assembly {
    parts: Vec<ArrayRef>,
    sources: Vec<Option<(usize, usize)>>,
}

impl Assembly {
    fn new(row_count: usize) -> Assembly {
        Assembly {
            parts: Vec::new(),
            sources: vec![None; row_count],
        }
    }

    /// Output row `row` takes row `offset` of `part`, for each pair.
    fn add(&mut self, part: ArrayRef, targets: impl Iterator<Item = (usize, usize)>) {
        let index = self.parts.len();
        for (row, offset) in targets {
            assert!(offset < part.len());
            assert!(self.sources[row].is_none(), "each row comes from one part");
            self.sources[row] = Some((index, offset));
        }
        self.parts.push(part);
    }

    /// The parts must share one type; an all-NULL part takes it. Parts of
    /// two types decline, as `Batch::from_rows` keeps such a column a list.
    fn finish(self) -> Result<ArrayRef, Fallback> {
        let typed: Vec<&ArrayRef> = self.parts.iter().filter(|p| !is_null_array(p)).collect();
        let Some(first) = typed.first() else {
            return Ok(Arc::new(NullArray::new(self.sources.len())));
        };
        if typed
            .iter()
            .any(|part| part.data_type() != first.data_type())
        {
            return Err(Fallback);
        }
        // One typed NULL stands for every NULL row, and for each all-NULL
        // part: `interleave` takes arrays of one type only.
        let null_part = new_null_array(first.data_type(), 1);
        let null = self.parts.len();
        let arrays: Vec<&dyn Array> = self
            .parts
            .iter()
            .map(|part| {
                if is_null_array(part) {
                    null_part.as_ref()
                } else {
                    part.as_ref()
                }
            })
            .chain(std::iter::once(null_part.as_ref()))
            .collect();
        let indices: Vec<(usize, usize)> = self
            .sources
            .iter()
            .map(|source| match source {
                Some((part, offset)) if !is_null_array(&self.parts[*part]) => (*part, *offset),
                _ => (null, 0),
            })
            .collect();
        Ok(interleave(&arrays, &indices).expect("parts of one type, indices in bounds"))
    }
}

#[cfg(test)]
pub(crate) mod tests;
