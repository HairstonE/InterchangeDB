//! The first batch operators (DB-84, step 3 of `docs/plan-batch-executor.md`):
//! filter, projection, compute, derived scan and union all. Each is the
//! batch form of the row operator of the same name and gives the same rows
//! in the same order. `build_batch` joins adjacent batch operators without a
//! bridge.
//!
//! Error rule (decision 123, `ExecModel` in `model.rs`): when a plan's
//! batch run ends in any error, the plan runs again under `Volcano` and the
//! row model's answer is the plan's. So these operators need not raise the
//! row model's error: they must give the row model's rows when no error
//! comes, and an error whenever the row operators give one. Expressions
//! park a fault in the cast fault cell (the kernel's rule within one
//! expression), and an `Err` of an input passes on as is.

use std::sync::Arc;

use arrow_array::{Array, BooleanArray, NullArray};
use arrow_select::filter::prep_null_mask_filter;

use crate::catalog::{ColumnDef, Schema, TableId};
use crate::common::{Error, Result};
use crate::execution::batch::{Batch, BatchOperator, Column, BATCH_ROW_COUNT_MAX};
use crate::execution::build::StoredResult;
use crate::execution::kernel::{ColumnExpression, RowsOnce};
use crate::execution::operators::compute::build_compute_schema;
use crate::execution::operators::derived_scan::{SharedChild, SharedPlan, MAX_DERIVED_ROWS};
use crate::execution::operators::projection::projection_schema;
use crate::execution::Tuple;
use crate::sql::ir::expr::{CorrelatedEvaluator, Expression, InSubquerySet, Predicate};

/// The batch form of `Filter`. A correlated predicate's fault is parked in
/// the cast fault cell (`compile_value`), where the row `Filter` returns it
/// at once; either way the plan fails, and the rerun gives its error.
pub struct BatchFilter {
    input: Box<dyn BatchOperator>,
    predicate: ColumnExpression,
}

impl BatchFilter {
    pub fn new(
        input: Box<dyn BatchOperator>,
        predicate: Predicate,
        subqueries: &[InSubquerySet],
        correlated: &[CorrelatedEvaluator],
    ) -> Self {
        let predicate = Expression::Predicate(Box::new(predicate));
        let predicate = ColumnExpression::new(predicate, subqueries, correlated);
        Self { input, predicate }
    }
}

impl BatchOperator for BatchFilter {
    fn next_batch(&mut self) -> Result<Option<Batch>> {
        // Ends: each pass yields a batch or takes the next batch of a finite
        // input. A batch no row of which passes is not yielded.
        while let Some(batch) = self.input.next_batch()? {
            let keep = passing(&self.predicate.evaluate(&batch));
            assert_eq!(keep.len(), batch.row_count());
            match keep.true_count() {
                0 => continue,
                count if count == batch.row_count() => return Ok(Some(batch)),
                count => return Ok(Some(select(batch, &keep, count))),
            }
        }
        Ok(None)
    }

    fn schema(&self) -> &Schema {
        self.input.schema()
    }
}

/// The rows a predicate's values pass: TRUE only, as `Predicate::compile`.
pub(crate) fn passing(truth: &Column) -> BooleanArray {
    let Column::Arrow(array) = truth else {
        unreachable!("a predicate's values are booleans or NULL, which have an Arrow form")
    };
    if array.as_any().is::<NullArray>() {
        return BooleanArray::from(vec![false; array.len()]);
    }
    let truth = array
        .as_any()
        .downcast_ref::<BooleanArray>()
        .expect("a predicate gives booleans");
    // `prep_null_mask_filter` needs a null buffer (UNKNOWN to FALSE).
    match truth.nulls() {
        Some(_) => prep_null_mask_filter(truth),
        None => truth.clone(),
    }
}

/// The rows of `batch` that `keep` (no NULLs) marks, `count` of them, in
/// order: picked rows (`Column::pick`), so no value is copied.
pub(crate) fn select(batch: Batch, keep: &BooleanArray, count: usize) -> Batch {
    assert!(keep.null_count() == 0 && keep.true_count() == count);
    assert_eq!(keep.len(), batch.row_count());
    let rows: Vec<u32> = keep.values().set_indices().map(|row| row as u32).collect();
    let columns = batch
        .into_columns()
        .into_iter()
        .map(|column| Column::pick(&Arc::new(column), &rows))
        .collect();
    Batch::from_columns(columns, count)
}

/// The batch form of `Projection`: the same column arrays, picked.
pub struct BatchProjection {
    input: Box<dyn BatchOperator>,
    cols: Vec<usize>,
    schema: Schema,
}

impl BatchProjection {
    pub fn new(input: Box<dyn BatchOperator>, cols: Vec<usize>) -> Result<Self> {
        let schema = projection_schema(input.schema(), &cols)?;
        Ok(Self {
            input,
            cols,
            schema,
        })
    }
}

impl BatchOperator for BatchProjection {
    fn next_batch(&mut self) -> Result<Option<Batch>> {
        let Some(batch) = self.input.next_batch()? else {
            return Ok(None);
        };
        let columns = self
            .cols
            .iter()
            .map(|&index| batch.columns()[index].clone())
            .collect();
        Ok(Some(Batch::from_columns(columns, batch.row_count())))
    }

    fn schema(&self) -> &Schema {
        &self.schema
    }
}

/// The batch form of `Compute`: one kernel expression per output column.
pub struct BatchCompute {
    input: Box<dyn BatchOperator>,
    exprs: Vec<ColumnExpression>,
    schema: Schema,
}

impl BatchCompute {
    pub fn new(
        input: Box<dyn BatchOperator>,
        exprs: Vec<Expression>,
        subqueries: &[InSubquerySet],
        correlated: &[CorrelatedEvaluator],
    ) -> Result<Self> {
        let schema = build_compute_schema(input.schema(), &exprs)?;
        let exprs = exprs
            .into_iter()
            .map(|expr| ColumnExpression::new(expr, subqueries, correlated))
            .collect();
        Ok(Self {
            input,
            exprs,
            schema,
        })
    }
}

impl BatchOperator for BatchCompute {
    fn next_batch(&mut self) -> Result<Option<Batch>> {
        let Some(batch) = self.input.next_batch()? else {
            return Ok(None);
        };
        let rows = RowsOnce::new();
        let columns: Vec<Column> = self
            .exprs
            .iter()
            .map(|e| e.evaluate_with(&batch, &rows))
            .collect();
        assert_eq!(columns.len(), self.exprs.len());
        Ok(Some(Batch::from_columns(columns, batch.row_count())))
    }

    fn schema(&self) -> &Schema {
        &self.schema
    }
}

/// The batch form of `UnionAll`: the batches of every input, input after
/// input. A stream: nothing is buffered.
pub struct BatchUnionAll {
    inputs: Vec<Box<dyn BatchOperator>>,
    /// The input being read; `inputs.len()` once all are done.
    current: usize,
}

impl BatchUnionAll {
    pub fn new(inputs: Vec<Box<dyn BatchOperator>>) -> Result<Self> {
        assert!(inputs.len() >= 2, "a union has two sides");
        let width = inputs[0].schema().columns.len();
        if inputs.iter().any(|i| i.schema().columns.len() != width) {
            return Err(Error::Internal(
                "UNION ALL inputs of different column counts".into(),
            ));
        }
        Ok(Self { inputs, current: 0 })
    }
}

impl BatchOperator for BatchUnionAll {
    fn next_batch(&mut self) -> Result<Option<Batch>> {
        // Bounded: each pass either returns or moves past one input.
        while self.current < self.inputs.len() {
            if let Some(batch) = self.inputs[self.current].next_batch()? {
                return Ok(Some(batch));
            }
            self.current += 1;
        }
        Ok(None)
    }

    fn schema(&self) -> &Schema {
        self.inputs[0].schema()
    }
}

/// What a batch derived scan yields: its own batches, the stored batches of
/// its plan, or the stored rows of its plan (a row producer's), cut into
/// batches as they are read.
enum Output {
    Owned(std::vec::IntoIter<Batch>),
    Batches {
        batches: Arc<Vec<Batch>>,
        next: usize,
    },
    Rows {
        rows: Arc<Vec<Tuple>>,
        next: usize,
    },
}

/// The batch form of `DerivedScan`: materializes its input, then yields it.
/// A shared plan (DB-62) stores its batches (DB-94), so a batch reader of
/// the result gets them with no conversion; a row form of the same plan in
/// the statement reads them as rows, converted at that reader, and a result
/// a row form stored is read here as rows cut into batches.
pub struct BatchDerivedScan {
    schema: Schema,
    child: Option<SharedChild<Box<dyn BatchOperator>>>,
    shared: Option<SharedPlan>,
    output: Option<Output>,
    /// `MAX_DERIVED_ROWS`, lowered only by tests.
    row_limit: usize,
}

impl BatchDerivedScan {
    pub(crate) fn new(
        alias: String,
        columns: Vec<ColumnDef>,
        child: SharedChild<Box<dyn BatchOperator>>,
        shared: Option<SharedPlan>,
    ) -> Self {
        let schema = Schema {
            name: alias,
            table_id: TableId(0),
            columns,
            primary_key: vec![],
        };
        Self {
            schema,
            child: Some(child),
            shared,
            output: None,
            row_limit: MAX_DERIVED_ROWS,
        }
    }

    /// Drain the input, bounded by the row limit with the row form's error.
    fn materialize(&mut self) -> Result<Vec<Batch>> {
        let mut input = match self.child.take().expect("a derived scan materializes once") {
            SharedChild::Built(input) => input,
            SharedChild::Later(mut build) => build()?,
        };
        let (mut batches, mut row_count) = (Vec::new(), 0);
        while let Some(batch) = input.next_batch()? {
            row_count += batch.row_count();
            if row_count > self.row_limit {
                return Err(Error::DerivedRowLimit {
                    limit: self.row_limit,
                });
            }
            batches.push(batch);
        }
        Ok(batches)
    }

    /// As `DerivedScan::fill`: a shared scan reads its plan's stored rows if
    /// a use stored them; else it runs its plan to the end, then offers the
    /// rows, so the store never holds a partial or failed result.
    fn fill(&mut self) -> Result<Output> {
        let Some((store, key)) = &self.shared else {
            return Ok(Output::Owned(self.materialize()?.into_iter()));
        };
        match store.rows(key) {
            Some(StoredResult::Batches(batches)) => {
                self.child = None;
                return Ok(Output::Batches { batches, next: 0 });
            }
            Some(StoredResult::Rows(rows)) => {
                self.child = None;
                return Ok(Output::Rows { rows, next: 0 });
            }
            None => {}
        }
        // NOTE (DB-94): the stored columns are flat. A picked column holds
        // its whole base alive, so a stored pick could hold far more values
        // than the store's row bound counts; flattening also does the work
        // once for every reader instead of once per reader.
        let batches: Vec<Batch> = self
            .materialize()?
            .into_iter()
            .map(Batch::flatten)
            .collect();
        let batches = Arc::new(batches);
        let (store, key) = self.shared.as_ref().expect("checked above");
        store.offer(key, StoredResult::Batches(batches.clone()));
        Ok(Output::Batches { batches, next: 0 })
    }
}

impl BatchOperator for BatchDerivedScan {
    fn next_batch(&mut self) -> Result<Option<Batch>> {
        if self.output.is_none() {
            self.output = Some(self.fill()?);
        }
        match self.output.as_mut().expect("filled above") {
            Output::Owned(batches) => Ok(batches.next()),
            Output::Batches { batches, next } => {
                let batch = batches.get(*next).cloned();
                *next += usize::from(batch.is_some());
                Ok(batch)
            }
            Output::Rows { rows, next } => {
                let end = rows.len().min(*next + BATCH_ROW_COUNT_MAX);
                if *next == end {
                    return Ok(None);
                }
                let batch = Batch::from_rows(&rows[*next..end]);
                *next = end;
                Ok(Some(batch))
            }
        }
    }

    fn schema(&self) -> &Schema {
        &self.schema
    }
}

#[cfg(test)]
pub(crate) mod tests;
