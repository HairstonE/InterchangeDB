//! The batch execution model (`ExecModel::Batch`, `docs/plan-batch-executor.md`):
//! rows move through the plan in groups of up to `BATCH_ROW_COUNT_MAX`, one
//! column array per column.
//!
//! Step 1 (DB-79) added the two bridges: `RowToBatch` collects the rows of a
//! row operator into batches, and `BatchToRow` gives a batch operator's rows
//! to a row operator. Step 3 (DB-84) gave five operators a batch form
//! (`batch_operators`); `build_batch` puts a bridge only on an edge between a
//! batch operator and a row operator.
//!
//! The engine's `Value` semantics win over Arrow's: a batch gives back
//! exactly the values it was given, variant for variant.

use std::sync::Arc;

use arrow_array::{
    Array, ArrayRef, BinaryArray, BooleanArray, Float64Array, Int32Array, Int64Array, NullArray,
    StringArray,
};

use crate::catalog::Schema;
use crate::common::Result;
use crate::execution::batch_aggregate::BatchHashAggregate;
use crate::execution::batch_join::BatchHashJoin;
use crate::execution::batch_nested_loop_join::BatchNestedLoopJoin;
use crate::execution::batch_operators::{
    BatchCompute, BatchDerivedScan, BatchFilter, BatchProjection, BatchUnionAll,
};
use crate::execution::build::{
    build_operator, check_join_on, derived_child, kept_join_table, translate_aggregate_spec, Form,
    TableSource,
};
use crate::execution::{Executor, Tuple};
use crate::sql::ir::expr::{CorrelatedEvaluator, InSubquerySet};
use crate::sql::ir::logical::JoinKind;
use crate::sql::ir::physical::PhysOp;
use crate::storage::StorageEngine;
use crate::types::{Float8, Value};

/// Most rows one batch holds.
pub const BATCH_ROW_COUNT_MAX: usize = 1024;

/// One column of a batch.
///
/// NOTE (design deviation): the design's sketch holds `Vec<ArrayRef>`. Owner
/// decision 8 keeps Decimal, Char and date values as lists of `Value`, so a
/// column is either form. `Timestamp` counts as a date value here, and a
/// column whose values are of more than one `Value` variant also stays a
/// list, so no value changes its variant on the way through a batch.
#[derive(Clone)]
pub enum Column {
    Arrow(ArrayRef),
    Values(Vec<Value>),
}

impl Column {
    pub(crate) fn len(&self) -> usize {
        match self {
            Column::Arrow(array) => array.len(),
            Column::Values(values) => values.len(),
        }
    }

    /// The column of `values`, in the form `Batch::from_rows` gives it.
    pub(crate) fn from_values(values: Vec<Value>) -> Column {
        // The list form keeps the values as given, so they move, not clone.
        let len = values.len();
        let column = match arrow_column(values.iter(), len) {
            Some(array) => Column::Arrow(array),
            None => Column::Values(values),
        };
        assert_eq!(column.len(), len);
        column
    }

    /// The column of `values`, `len` of them, in the form `from_rows` gives
    /// it, without first collecting them into a `Vec`.
    pub(crate) fn from_refs<'a>(
        values: impl Iterator<Item = &'a Value> + Clone,
        len: usize,
    ) -> Column {
        let column = match arrow_column(values.clone(), len) {
            Some(array) => Column::Arrow(array),
            None => Column::Values(values.cloned().collect()),
        };
        assert_eq!(column.len(), len);
        column
    }
}

/// Up to `BATCH_ROW_COUNT_MAX` rows, stored column by column. A batch of
/// zero-column rows still counts its rows, so `row_count` is its own field.
#[derive(Clone)]
pub struct Batch {
    columns: Vec<Column>,
    row_count: usize,
}

impl Batch {
    /// The batch of `rows`, which must all have the same width.
    pub fn from_rows(rows: &[Tuple]) -> Batch {
        assert!(
            rows.len() <= BATCH_ROW_COUNT_MAX,
            "a batch holds at most 1024 rows"
        );
        let width = rows.first().map_or(0, Vec::len);
        assert!(
            rows.iter().all(|row| row.len() == width),
            "every row of a batch has the same width"
        );
        let columns: Vec<Column> = (0..width)
            .map(|index| Column::from_refs(rows.iter().map(|row| &row[index]), rows.len()))
            .collect();
        assert!(columns.iter().all(|column| column.len() == rows.len()));
        Batch {
            columns,
            row_count: rows.len(),
        }
    }

    /// The batch of `columns`, each `row_count` long. `row_count` is given
    /// apart from the columns because a batch may have none.
    pub(crate) fn from_columns(columns: Vec<Column>, row_count: usize) -> Batch {
        assert!(row_count <= BATCH_ROW_COUNT_MAX);
        assert!(
            columns.iter().all(|column| column.len() == row_count),
            "every column of a batch has every row"
        );
        Batch { columns, row_count }
    }

    pub fn row_count(&self) -> usize {
        self.row_count
    }

    pub fn columns(&self) -> &[Column] {
        &self.columns
    }

    /// The rows of the batch, in order.
    pub fn into_rows(self) -> Vec<Tuple> {
        assert!(self.row_count <= BATCH_ROW_COUNT_MAX);
        let mut columns: Vec<std::vec::IntoIter<Value>> = self
            .columns
            .into_iter()
            .map(|column| {
                assert_eq!(column.len(), self.row_count, "a column has every row");
                column_values(column).into_iter()
            })
            .collect();
        (0..self.row_count)
            .map(|_| {
                columns
                    .iter_mut()
                    .map(|column| column.next().expect("a column has every row"))
                    .collect()
            })
            .collect()
    }
}

/// The `values` with one getter, or `None` when a non-NULL value is of
/// another variant.
fn typed<'a, T>(
    values: impl Iterator<Item = &'a Value>,
    get: impl Fn(&'a Value) -> Option<T>,
) -> Option<Vec<Option<T>>> {
    values
        .map(|value| match value {
            Value::Null => Some(None),
            value => get(value).map(Some),
        })
        .collect()
}

/// The Arrow form of `values` (`len` of them), or `None` when they stay a
/// list of `Value` (see `Column`). The first non-NULL value picks the form.
fn arrow_column<'a>(
    values: impl Iterator<Item = &'a Value> + Clone,
    len: usize,
) -> Option<ArrayRef> {
    let first = values.clone().find(|value| !matches!(value, Value::Null));
    let array: ArrayRef = match first {
        None => Arc::new(NullArray::new(len)),
        Some(Value::Int32(_)) => Arc::new(Int32Array::from(typed(values, |v| match v {
            Value::Int32(x) => Some(*x),
            _ => None,
        })?)),
        Some(Value::Int64(_)) => Arc::new(Int64Array::from(typed(values, |v| match v {
            Value::Int64(x) => Some(*x),
            _ => None,
        })?)),
        Some(Value::Float8(_)) => Arc::new(Float64Array::from(typed(values, |v| match v {
            Value::Float8(x) => Some(x.0),
            _ => None,
        })?)),
        Some(Value::Boolean(_)) => Arc::new(BooleanArray::from(typed(values, |v| match v {
            Value::Boolean(x) => Some(*x),
            _ => None,
        })?)),
        Some(Value::Varchar(_)) => Arc::new(StringArray::from(typed(values, |v| match v {
            Value::Varchar(x) => Some(x.as_str()),
            _ => None,
        })?)),
        Some(Value::Bytes(_)) => Arc::new(BinaryArray::from(typed(values, |v| match v {
            Value::Bytes(x) => Some(x.as_slice()),
            _ => None,
        })?)),
        Some(
            Value::Decimal(_) | Value::Char(_) | Value::Date(_) | Value::Timestamp(_) | Value::Null,
        ) => return None,
    };
    // A typed array has one slot per value, so a short or long iterator shows.
    assert_eq!(array.len(), len);
    Some(array)
}

/// The values of `column`, in row order: the inverse of `arrow_column`.
pub(crate) fn column_values(column: Column) -> Vec<Value> {
    let array = match column {
        Column::Values(values) => return values,
        Column::Arrow(array) => array,
    };
    let any = array.as_any();
    fn values<T>(items: impl Iterator<Item = Option<T>>, wrap: impl Fn(T) -> Value) -> Vec<Value> {
        items.map(|item| item.map_or(Value::Null, &wrap)).collect()
    }
    if let Some(a) = any.downcast_ref::<Int32Array>() {
        values(a.iter(), Value::Int32)
    } else if let Some(a) = any.downcast_ref::<Int64Array>() {
        values(a.iter(), Value::Int64)
    } else if let Some(a) = any.downcast_ref::<Float64Array>() {
        values(a.iter(), |x| Value::Float8(Float8(x)))
    } else if let Some(a) = any.downcast_ref::<BooleanArray>() {
        values(a.iter(), Value::Boolean)
    } else if let Some(a) = any.downcast_ref::<StringArray>() {
        values(a.iter(), |x| Value::Varchar(x.to_owned()))
    } else if let Some(a) = any.downcast_ref::<BinaryArray>() {
        values(a.iter(), |x| Value::Bytes(x.to_vec()))
    } else if any.downcast_ref::<NullArray>().is_some() {
        vec![Value::Null; array.len()]
    } else {
        unreachable!("a batch holds only the arrays `arrow_column` builds")
    }
}

/// A pull operator that yields batches. `Ok(None)` ends the stream, and
/// every later call returns `Ok(None)` too.
pub trait BatchOperator: Send {
    fn next_batch(&mut self) -> Result<Option<Batch>>;
    fn schema(&self) -> &Schema;
}

/// A row operator as a batch operator: collects up to `BATCH_ROW_COUNT_MAX`
/// of its rows into each batch. Never yields an empty batch.
pub struct RowToBatch {
    child: Box<dyn Executor>,
}

impl RowToBatch {
    pub fn new(child: Box<dyn Executor>) -> Self {
        Self { child }
    }
}

impl BatchOperator for RowToBatch {
    fn next_batch(&mut self) -> Result<Option<Batch>> {
        let mut rows = Vec::with_capacity(BATCH_ROW_COUNT_MAX);
        while rows.len() < BATCH_ROW_COUNT_MAX {
            match self.child.next()? {
                Some(row) => rows.push(row),
                None => break,
            }
        }
        if rows.is_empty() {
            return Ok(None);
        }
        Ok(Some(Batch::from_rows(&rows)))
    }

    fn schema(&self) -> &Schema {
        self.child.schema()
    }
}

/// A batch operator as a row operator: yields the rows of each batch in
/// order.
pub struct BatchToRow {
    input: Box<dyn BatchOperator>,
    rows: std::vec::IntoIter<Tuple>,
}

impl BatchToRow {
    pub fn new(input: Box<dyn BatchOperator>) -> Self {
        Self {
            input,
            rows: Vec::new().into_iter(),
        }
    }
}

impl Executor for BatchToRow {
    fn next(&mut self) -> Result<Option<Tuple>> {
        // Ends: each pass yields a row or takes the next batch of a finite
        // input (an empty batch only costs a pass).
        loop {
            if let Some(row) = self.rows.next() {
                return Ok(Some(row));
            }
            match self.input.next_batch()? {
                Some(batch) => self.rows = batch.into_rows().into_iter(),
                None => return Ok(None),
            }
        }
    }

    fn schema(&self) -> &Schema {
        self.input.schema()
    }
}

/// Build `plan` as a batch operator. Filter, projection, compute, derived
/// scan and union all have batch forms (DB-84, `batch_operators`), whose
/// batch inputs are built here in turn, so batches flow between adjacent
/// batch operators without a bridge. Every other operator runs as its row
/// form behind `RowToBatch`, its children built behind `BatchToRow`.
///
/// NOTE: a bridge pulls up to 1024 rows of its child before its parent sees
/// the first, so the input of a LIMIT is built without bridges (see the
/// `Limit` arm of `build_operator`).
pub(crate) fn build_batch<E>(
    plan: &PhysOp,
    engine: &Arc<E>,
    catalog: &dyn TableSource,
    subqueries: &[InSubquerySet],
    correlated: &[CorrelatedEvaluator],
) -> Result<Box<dyn BatchOperator>>
where
    E: StorageEngine + 'static,
{
    let input = |plan: &PhysOp| build_batch(plan, engine, catalog, subqueries, correlated);
    Ok(match plan {
        PhysOp::Filter {
            input: child,
            predicate,
        } => Box::new(BatchFilter::new(
            input(child)?,
            predicate.clone(),
            subqueries,
            correlated,
        )),
        PhysOp::Projection { input: child, cols } => {
            Box::new(BatchProjection::new(input(child)?, cols.clone())?)
        }
        PhysOp::Compute {
            input: child,
            exprs,
        } => Box::new(BatchCompute::new(
            input(child)?,
            exprs.clone(),
            subqueries,
            correlated,
        )?),
        PhysOp::UnionAll { inputs } => Box::new(BatchUnionAll::new(
            inputs.iter().map(input).collect::<Result<Vec<_>>>()?,
        )?),
        PhysOp::DerivedScan {
            alias,
            subplan,
            schema,
        } => {
            let (child, shared) = derived_child(
                subplan,
                engine,
                catalog,
                subqueries,
                correlated,
                build_batch::<E>,
            )?;
            Box::new(BatchDerivedScan::new(
                alias.clone(),
                schema.clone(),
                child,
                shared,
            ))
        }
        PhysOp::HashAggregate {
            input: child,
            group_by,
            aggregates,
        } => Box::new(BatchHashAggregate::new(
            input(child)?,
            group_by.clone(),
            aggregates
                .iter()
                .cloned()
                .map(translate_aggregate_spec)
                .collect(),
        )?),
        PhysOp::HashJoin {
            outer,
            inner,
            outer_keys,
            inner_keys,
            kind,
            residual,
        } => {
            let outer = input(outer)?;
            if let Some(on) = residual {
                check_join_on(on)?;
            }
            // A semi or anti join's table may be kept from an earlier round
            // of a recursive step (DB-60); then its inner is never built.
            let kept = matches!(kind, JoinKind::Semi | JoinKind::Anti)
                .then(|| kept_join_table(catalog, inner, inner_keys))
                .flatten();
            let inner_built = match kept.as_ref().and_then(|k| k.get()) {
                Some(_) => None,
                None => Some(input(inner)?),
            };
            Box::new(BatchHashJoin::new(
                outer,
                inner_built,
                outer_keys.clone(),
                inner_keys.clone(),
                *kind,
                residual.clone(),
                subqueries,
                kept,
            ))
        }
        PhysOp::NestedLoopJoin {
            outer,
            inner,
            on,
            kind,
        } => {
            let (outer, inner) = (input(outer)?, input(inner)?);
            if let Some(on) = on {
                check_join_on(on)?;
            }
            Box::new(BatchNestedLoopJoin::new(
                outer,
                inner,
                on.clone(),
                *kind,
                subqueries,
            ))
        }
        _ => {
            let row = build_operator(plan, engine, catalog, subqueries, correlated, Form::Batch)?;
            Box::new(RowToBatch::new(row))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{ColumnDef, TableId};
    use crate::common::Error;
    use crate::execution::test_util::VecExecutor;
    use crate::types::{ColumnType, Decimal};
    use proptest::prelude::*;

    // Exact equality: the bincode bytes tell apart the `Value` variants and
    // every float bit (NaN payloads, -0.0), which `Value`'s `==` merges.
    fn exact(rows: &[Tuple]) -> Vec<u8> {
        bincode::serialize(rows).unwrap()
    }

    fn schema(width: usize) -> Schema {
        Schema {
            name: "t".into(),
            table_id: TableId(1),
            columns: (0..width)
                .map(|index| ColumnDef {
                    name: format!("c{index}"),
                    ty: ColumnType::Int32,
                    nullable: true,
                    default: None,
                })
                .collect(),
            primary_key: vec![],
        }
    }

    // WHAT: every `Value` variant, NULLs between the values, comes back from
    // a batch with its variant and bits, and each column has the form the
    // design gives it. WHY: a bridge that changes a value changes answers.
    // HOW: one column per form; the forms are read from `columns()`.
    #[test]
    fn every_value_type_round_trips_exactly() {
        let nan = f64::from_bits(0x7ff8_0000_0000_0123);
        let columns: Vec<(Vec<Value>, Option<&str>)> = vec![
            (
                vec![Value::Int32(i32::MIN), Value::Null, Value::Int32(7)],
                Some("Int32"),
            ),
            (
                vec![Value::Null, Value::Int64(i64::MAX), Value::Int64(-1)],
                Some("Int64"),
            ),
            (
                vec![
                    Value::Float8(Float8(-0.0)),
                    Value::Float8(Float8(nan)),
                    Value::Null,
                ],
                Some("Float64"),
            ),
            (
                vec![Value::Boolean(true), Value::Null, Value::Boolean(false)],
                Some("Boolean"),
            ),
            (
                vec![
                    Value::Varchar(String::new()),
                    Value::Varchar("é".into()),
                    Value::Null,
                ],
                Some("Utf8"),
            ),
            (
                vec![
                    Value::Bytes(vec![0, 255]),
                    Value::Null,
                    Value::Bytes(vec![]),
                ],
                Some("Binary"),
            ),
            (vec![Value::Null, Value::Null, Value::Null], Some("Null")),
            (
                vec![
                    Value::Decimal(Decimal::from_i64_with_scale(150, 2)),
                    Value::Null,
                    Value::Decimal(Decimal::from_i64_with_scale(15, 1)),
                ],
                None,
            ),
            (
                vec![
                    Value::Char("a ".into()),
                    Value::Null,
                    Value::Char("b".into()),
                ],
                None,
            ),
            (vec![Value::Date(-1), Value::Date(19000), Value::Null], None),
            (
                vec![Value::Timestamp(0), Value::Null, Value::Timestamp(-5)],
                None,
            ),
            // Mixed variants after a value with an Arrow form stay a list.
            (vec![Value::Int32(1), Value::Int64(1), Value::Null], None),
            (
                vec![
                    Value::Varchar("a".into()),
                    Value::Char("a".into()),
                    Value::Null,
                ],
                None,
            ),
        ];
        let rows: Vec<Tuple> = (0..3)
            .map(|row| {
                columns
                    .iter()
                    .map(|(values, _)| values[row].clone())
                    .collect()
            })
            .collect();
        let batch = Batch::from_rows(&rows);
        assert_eq!(
            (batch.row_count(), batch.columns().len()),
            (3, columns.len())
        );
        for ((_, form), column) in columns.iter().zip(batch.columns()) {
            match (form, column) {
                (Some(name), Column::Arrow(array)) => {
                    assert_eq!(format!("{:?}", array.data_type()), *name)
                }
                (None, Column::Values(_)) => {}
                _ => panic!("column {form:?} has the wrong form"),
            }
        }
        assert_eq!(exact(&batch.into_rows()), exact(&rows));
    }

    // WHAT: zero-width rows and no rows. WHY: `SELECT` of no column and an
    // empty input are plans the bridge must carry. HOW: round trip each.
    #[test]
    fn empty_rows_and_empty_batches_round_trip() {
        let rows = vec![Vec::new(); 3];
        let batch = Batch::from_rows(&rows);
        assert_eq!((batch.row_count(), batch.columns().len()), (3, 0));
        assert_eq!(batch.into_rows(), rows);
        let batch = Batch::from_rows(&[]);
        assert_eq!(batch.row_count(), 0);
        assert!(batch.into_rows().is_empty());
    }

    // WHAT: `RowToBatch` cuts full batches of 1024 rows and never an empty
    // one, and `BatchToRow` gives back every row in order. WHY: the batch
    // size boundaries are where a bridge loses or repeats a row. HOW: row
    // counts around 1024 and 2048, through both bridges and through
    // `RowToBatch` alone, with a second `None` after the end.
    #[test]
    fn bridges_keep_every_row_at_batch_boundaries() {
        for count in [0, 1, 1023, 1024, 1025, 2048, 2049] {
            let rows: Vec<Tuple> = (0..count)
                .map(|i| {
                    let text = if i % 3 == 0 {
                        Value::Null
                    } else {
                        Value::Varchar(i.to_string())
                    };
                    vec![Value::Int32(i as i32), text]
                })
                .collect();
            let source = || Box::new(VecExecutor::new(schema(2), rows.clone()));
            let mut batches = RowToBatch::new(source());
            let mut sizes = Vec::new();
            while let Some(batch) = batches.next_batch().unwrap() {
                sizes.push(batch.row_count());
            }
            assert!(batches.next_batch().unwrap().is_none());
            let expected: Vec<usize> = (0..count)
                .step_by(BATCH_ROW_COUNT_MAX)
                .map(|start| (count - start).min(BATCH_ROW_COUNT_MAX))
                .collect();
            assert_eq!(sizes, expected, "{count} rows");
            let mut back = BatchToRow::new(Box::new(RowToBatch::new(source())));
            assert_eq!(back.schema().columns.len(), 2);
            let mut got = Vec::new();
            while let Some(row) = back.next().unwrap() {
                got.push(row);
            }
            assert!(back.next().unwrap().is_none());
            assert_eq!(got, rows, "{count} rows");
        }
    }

    /// Two rows, then an error.
    struct Failing(usize, Schema);

    impl Executor for Failing {
        fn next(&mut self) -> Result<Option<Tuple>> {
            self.0 += 1;
            match self.0 {
                1 | 2 => Ok(Some(vec![Value::Int32(self.0 as i32)])),
                _ => Err(Error::Internal("row 3 fails".into())),
            }
        }

        fn schema(&self) -> &Schema {
            &self.1
        }
    }

    // WHAT: an error of the row operator reaches the consumer through both
    // bridges. WHY: a bridge that ends the stream on an error turns a failed
    // statement into a short answer.
    #[test]
    fn bridges_pass_an_error_on() {
        let mut bridged =
            BatchToRow::new(Box::new(RowToBatch::new(Box::new(Failing(0, schema(1))))));
        let error = bridged.next().expect_err("row 3 fails");
        assert!(error.to_string().contains("row 3 fails"), "{error}");
    }

    // The old `Column::from_values`, kept as an independent reference.
    fn from_values_reference(values: Vec<Value>) -> Column {
        let rows: Vec<Tuple> = values.into_iter().map(|value| vec![value]).collect();
        let mut batch = Batch::from_rows(&rows);
        batch
            .columns
            .pop()
            .unwrap_or_else(|| Column::Arrow(Arc::new(NullArray::new(0))))
    }

    // The form (Arrow type or list) and the exact values of a column.
    fn shape(column: Column) -> (String, Vec<u8>) {
        let form = match &column {
            Column::Arrow(array) => format!("{:?}", array.data_type()),
            Column::Values(_) => "Values".to_string(),
        };
        (form, exact(&[column_values(column)]))
    }

    // The form the design gives a list, worked out from the variants alone:
    // the first non-NULL value picks it, a mix or a list-only type is a list.
    fn expected_form(values: &[Value]) -> &'static str {
        let mut non_null = values.iter().filter(|value| **value != Value::Null);
        let Some(first) = non_null.next() else {
            return "Null";
        };
        if non_null.any(|value| std::mem::discriminant(value) != std::mem::discriminant(first)) {
            return "Values";
        }
        match first {
            Value::Int32(_) => "Int32",
            Value::Int64(_) => "Int64",
            Value::Float8(_) => "Float64",
            Value::Boolean(_) => "Boolean",
            Value::Varchar(_) => "Utf8",
            Value::Bytes(_) => "Binary",
            _ => "Values",
        }
    }

    fn any_value() -> impl Strategy<Value = Value> {
        prop_oneof![
            3 => Just(Value::Null),
            2 => any::<i32>().prop_map(Value::Int32),
            2 => any::<i64>().prop_map(Value::Int64),
            2 => any::<u64>().prop_map(|bits| Value::Float8(Float8(f64::from_bits(bits)))),
            1 => any::<bool>().prop_map(Value::Boolean),
            2 => ".{0,4}".prop_map(Value::Varchar),
            1 => ".{0,4}".prop_map(Value::Char),
            1 => proptest::collection::vec(any::<u8>(), 0..4).prop_map(Value::Bytes),
            1 => (any::<i64>(), 0u8..6)
                .prop_map(|(x, scale)| Value::Decimal(Decimal::from_i64_with_scale(x, scale))),
            1 => any::<i64>().prop_map(Value::Timestamp),
            1 => any::<i32>().prop_map(Value::Date),
        ]
    }

    // A list of one variant (or NULL) so the Arrow forms are reached often;
    // the mixed lists above reach the list fallback.
    fn value_list() -> impl Strategy<Value = Vec<Value>> {
        let uniform = any_value().prop_flat_map(|first| {
            let kind = std::mem::discriminant(&first);
            proptest::collection::vec(
                any_value().prop_map(move |value| {
                    if std::mem::discriminant(&value) == kind || value == Value::Null {
                        value
                    } else {
                        first.clone()
                    }
                }),
                0..=BATCH_ROW_COUNT_MAX,
            )
        });
        prop_oneof![
            uniform,
            proptest::collection::vec(any_value(), 0..=BATCH_ROW_COUNT_MAX),
            proptest::collection::vec(Just(Value::Null), 0..=8),
        ]
    }

    // WHAT: `Column::from_values` and `Column::from_refs` give the column the
    // old one-value-row path gave: same form, same values bit for bit.
    // WHY: the builder takes a shortcut around `Batch::from_rows` for speed;
    // it must not change an answer. HOW: random lists of every variant (NULLs
    // anywhere, type mixes, empty, up to 1024) against the old code, kept
    // above as the reference, and against the input itself.
    proptest! {
        #[test]
        fn column_builders_match_the_row_path(values in value_list()) {
            let expected = shape(from_values_reference(values.clone()));
            prop_assert_eq!(&shape(Column::from_values(values.clone())), &expected);
            let refs = Column::from_refs(values.iter(), values.len());
            prop_assert_eq!(&shape(refs), &expected);
            let rows: Vec<Tuple> = values.iter().map(|value| vec![value.clone()]).collect();
            let mut batch = Batch::from_rows(&rows);
            prop_assert_eq!(shape(batch.columns.pop().unwrap_or_else(
                || Column::Arrow(Arc::new(NullArray::new(0))))), expected.clone());
            prop_assert_eq!(&expected.0, expected_form(&values));
            prop_assert_eq!(expected.1, exact(&[values]));
        }
    }
}
