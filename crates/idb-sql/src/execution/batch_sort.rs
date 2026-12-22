//! The batch forms of `Sort`, `Limit` and `RowNumber` (DB-95, step 7 of
//! `docs/plan-batch-executor.md`). Each gives the rows of its row operator in
//! its order, with the same `Value` variants.
//!
//! Error rule (decision 123, see `batch_operators`): a batch run that ends in
//! an error runs again under `Volcano`. So a batch `Limit` may read its input
//! ahead of the rows it takes, and the input of a LIMIT is built in batch
//! form: a fault in a row the LIMIT never takes fails only the batch run.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::sync::Arc;

use arrow_array::Int64Array;

use crate::catalog::Schema;
use crate::common::{Error, Result};
use crate::execution::batch::{
    column_values, Batch, BatchOperator, Column, BATCH_ROW_COUNT_MAX, PICKED_NULL,
};
use crate::execution::operators::hash_aggregate::compare_keys;
use crate::execution::operators::row_number::row_number_schema;
use crate::execution::operators::sort::compare_key;
use crate::execution::SortDir;
use crate::types::Value;

/// The input rows, held as one flat column per column, and the order in which
/// the sort gives them.
struct Sorted {
    columns: Vec<Arc<Column>>,
    order: Vec<u32>,
    next: usize,
}

/// The batch form of `Sort`: drains its input on the first call, orders the
/// row numbers with the row sort's comparator, then gives the rows as picks.
pub struct BatchSort {
    schema: Schema,
    input: Option<Box<dyn BatchOperator>>,
    keys: Vec<(usize, SortDir)>,
    sorted: Option<Sorted>,
}

impl BatchSort {
    pub fn new(input: Box<dyn BatchOperator>, keys: Vec<(usize, SortDir)>) -> Result<Self> {
        if keys.is_empty() {
            return Err(Error::SqlParse(
                "Sort requires at least one sort key".into(),
            ));
        }
        let schema = input.schema().clone();
        assert!(keys
            .iter()
            .all(|&(column, _)| column < schema.columns.len()));
        Ok(Self {
            schema,
            input: Some(input),
            keys,
            sorted: None,
        })
    }

    fn build_sorted(&mut self, mut input: Box<dyn BatchOperator>) -> Result<Sorted> {
        let width = self.schema.columns.len();
        let mut parts: Vec<Vec<Column>> = vec![Vec::new(); width];
        let mut row_count = 0usize;
        while let Some(batch) = input.next_batch()? {
            assert_eq!(batch.columns().len(), width);
            row_count += batch.row_count();
            // A row number must fit a pick (`PICKED_NULL` is not one).
            if row_count >= PICKED_NULL as usize {
                return Err(Error::Internal("a batch sort has too many rows".into()));
            }
            for (part, column) in parts.iter_mut().zip(batch.into_columns()) {
                part.push(column);
            }
        }
        if row_count == 0 {
            return Ok(Sorted {
                columns: Vec::new(),
                order: Vec::new(),
                next: 0,
            });
        }
        let columns: Vec<Arc<Column>> = parts
            .into_iter()
            .map(|part| Arc::new(Column::concat(part)))
            .collect();
        assert!(columns.iter().all(|column| column.len() == row_count));
        // The row sort's comparator on the key values; a stable sort of row
        // numbers keeps equal rows in input order, as `sort_by` on rows does.
        let keys: Vec<(Cow<[Value]>, SortDir)> = self
            .keys
            .iter()
            .map(|&(column, dir)| (key_values(&columns[column]), dir))
            .collect();
        let mut order: Vec<u32> = (0..row_count as u32).collect();
        order.sort_by(|&a, &b| {
            keys.iter().fold(Ordering::Equal, |ord, (values, dir)| {
                ord.then_with(|| compare_key(&values[a as usize], &values[b as usize], *dir))
            })
        });
        Ok(Sorted {
            columns,
            order,
            next: 0,
        })
    }
}

/// The values of a flat column; a list is borrowed, not copied.
fn key_values(column: &Column) -> Cow<'_, [Value]> {
    match column {
        Column::Values(values) => Cow::Borrowed(values),
        column => Cow::Owned(column_values(column.clone())),
    }
}

impl BatchOperator for BatchSort {
    fn next_batch(&mut self) -> Result<Option<Batch>> {
        if let Some(input) = self.input.take() {
            self.sorted = Some(self.build_sorted(input)?);
        }
        let sorted = self.sorted.as_mut().expect("sorted on the first call");
        let end = sorted.order.len().min(sorted.next + BATCH_ROW_COUNT_MAX);
        if sorted.next == end {
            return Ok(None);
        }
        let rows = &sorted.order[sorted.next..end];
        let columns = sorted
            .columns
            .iter()
            .map(|column| Column::pick(column, rows))
            .collect();
        let batch = Batch::from_columns(columns, rows.len());
        sorted.next = end;
        Ok(Some(batch))
    }

    fn schema(&self) -> &Schema {
        &self.schema
    }
}

/// The batch form of `Limit`: the first `max_rows` rows of its input. Once
/// the budget is spent it does not pull its input, so `LIMIT 0` pulls nothing.
pub struct BatchLimit {
    input: Box<dyn BatchOperator>,
    max_rows: usize,
    yielded: usize,
}

impl BatchLimit {
    pub fn new(input: Box<dyn BatchOperator>, max_rows: usize) -> Self {
        Self {
            input,
            max_rows,
            yielded: 0,
        }
    }
}

impl BatchOperator for BatchLimit {
    fn next_batch(&mut self) -> Result<Option<Batch>> {
        assert!(self.yielded <= self.max_rows);
        let left = self.max_rows - self.yielded;
        if left == 0 {
            return Ok(None);
        }
        let Some(batch) = self.input.next_batch()? else {
            return Ok(None);
        };
        if batch.row_count() <= left {
            self.yielded += batch.row_count();
            return Ok(Some(batch));
        }
        // The batch crosses the limit: its first `left` rows, as picks.
        assert!(left < BATCH_ROW_COUNT_MAX);
        let rows: Vec<u32> = (0..left as u32).collect();
        let columns = batch
            .into_columns()
            .into_iter()
            .map(|column| Column::pick(&Arc::new(column), &rows))
            .collect();
        self.yielded = self.max_rows;
        Ok(Some(Batch::from_columns(columns, left)))
    }

    fn schema(&self) -> &Schema {
        self.input.schema()
    }
}

/// The batch form of `RowNumber`: the input's columns and the number of each
/// row in its partition, counted over the batches in order.
pub struct BatchRowNumber {
    schema: Schema,
    input: Box<dyn BatchOperator>,
    partition: Vec<usize>,
    /// The partition columns of the previous row; `None` before the first.
    previous: Option<Vec<Value>>,
    /// The number the previous row got.
    number: i64,
}

impl BatchRowNumber {
    pub fn new(input: Box<dyn BatchOperator>, partition: Vec<usize>) -> Self {
        let schema = row_number_schema(input.schema(), &partition);
        Self {
            schema,
            input,
            partition,
            previous: None,
            number: 0,
        }
    }
}

impl BatchOperator for BatchRowNumber {
    fn next_batch(&mut self) -> Result<Option<Batch>> {
        let Some(batch) = self.input.next_batch()? else {
            return Ok(None);
        };
        let partitions: Vec<Vec<Value>> = self
            .partition
            .iter()
            .map(|&column| column_values(batch.columns()[column].clone()))
            .collect();
        let mut numbers = Vec::with_capacity(batch.row_count());
        for row in 0..batch.row_count() {
            // As the row form: compare with the previous row's key, whatever
            // partition it was in.
            let key: Vec<Value> = partitions
                .iter()
                .map(|column| column[row].clone())
                .collect();
            let same_partition = self
                .previous
                .as_ref()
                .is_some_and(|previous| compare_keys(previous, &key) == Ordering::Equal);
            self.number = if same_partition { self.number + 1 } else { 1 };
            assert!(self.number >= 1);
            numbers.push(self.number);
            self.previous = Some(key);
        }
        let row_count = batch.row_count();
        let mut columns = batch.into_columns();
        columns.push(Column::Arrow(Arc::new(Int64Array::from(numbers))));
        Ok(Some(Batch::from_columns(columns, row_count)))
    }

    fn schema(&self) -> &Schema {
        &self.schema
    }
}

#[cfg(test)]
pub(crate) mod tests;
