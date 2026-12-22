//! The batch form of `SeqScan` (DB-87, step 7 of
//! `docs/plan-batch-executor.md`): the stored rows of a table are decoded
//! straight into column arrays, 1024 rows to a batch, with no `Vec<Value>`
//! row in between.
//!
//! Like `SeqScan::new`, `BatchScan::new` reads the whole table when it is
//! built, so a corrupt row fails at the same point and a LIMIT above the scan
//! cannot hide it. The decode is `tuple::decode_cells`, the loop the row
//! decoder itself runs, so the checks and the errors are the same.
//!
//! The column forms are the ones `Batch::from_rows` gives the same rows
//! (decision 8): Arrow arrays for Int32, Int64, Float8, Boolean, Varchar and
//! Bytes; a list of `Value` for the other types; and an all-NULL column is a
//! `NullArray` in either case.

use std::sync::Arc;

use arrow_array::builder::{
    BinaryBuilder, BooleanBuilder, Float64Builder, Int32Builder, Int64Builder, StringBuilder,
};
use arrow_array::{ArrayRef, NullArray};

use crate::catalog::Schema;
use crate::common::Result;
use crate::execution::batch::{Batch, BatchOperator, Column, BATCH_ROW_COUNT_MAX};
use crate::execution::operators::seq_scan::note_table_read;
use crate::layout::RowLayout;
use crate::storage::StorageEngine;
use crate::table::Table;
use crate::types::{tuple, ColumnType, Value};
use tuple::Cell;

/// The values of one column of the batch being cut.
enum Values {
    Int32(Int32Builder),
    Int64(Int64Builder),
    Float8(Float64Builder),
    Boolean(BooleanBuilder),
    Varchar(StringBuilder),
    Bytes(BinaryBuilder),
    /// Decimal, Char, Date, Timestamp: kept as `Value` (decision 8).
    List(Vec<Value>),
}

struct ColumnBuilder {
    values: Values,
    /// How many of the rows cut so far are not NULL.
    non_null: usize,
}

impl ColumnBuilder {
    fn new(ty: &ColumnType) -> Self {
        let capacity = BATCH_ROW_COUNT_MAX;
        let values = match ty {
            ColumnType::Int32 => Values::Int32(Int32Builder::with_capacity(capacity)),
            ColumnType::Int64 => Values::Int64(Int64Builder::with_capacity(capacity)),
            ColumnType::Float8 => Values::Float8(Float64Builder::with_capacity(capacity)),
            ColumnType::Boolean => Values::Boolean(BooleanBuilder::with_capacity(capacity)),
            ColumnType::Varchar(_) => Values::Varchar(StringBuilder::with_capacity(capacity, 0)),
            ColumnType::Bytes(_) => Values::Bytes(BinaryBuilder::with_capacity(capacity, 0)),
            ColumnType::Char(_)
            | ColumnType::Date
            | ColumnType::Timestamp
            | ColumnType::Decimal { .. }
            | ColumnType::Numeric => Values::List(Vec::with_capacity(capacity)),
        };
        Self {
            values,
            non_null: 0,
        }
    }

    fn push(&mut self, cell: Cell) {
        if matches!(cell, Cell::Null) {
            match &mut self.values {
                Values::Int32(b) => b.append_null(),
                Values::Int64(b) => b.append_null(),
                Values::Float8(b) => b.append_null(),
                Values::Boolean(b) => b.append_null(),
                Values::Varchar(b) => b.append_null(),
                Values::Bytes(b) => b.append_null(),
                Values::List(list) => list.push(Value::Null),
            }
            return;
        }
        self.non_null += 1;
        match (&mut self.values, cell) {
            (Values::Int32(b), Cell::Int32(n)) => b.append_value(n),
            (Values::Int64(b), Cell::Int64(n)) => b.append_value(n),
            (Values::Float8(b), Cell::Float8(x)) => b.append_value(x),
            (Values::Boolean(b), Cell::Boolean(x)) => b.append_value(x),
            (Values::Varchar(b), Cell::Varchar(s)) => b.append_value(s),
            (Values::Bytes(b), Cell::Bytes(s)) => b.append_value(s),
            (Values::List(list), Cell::Other(value)) => list.push(value),
            _ => unreachable!("the decoder gives each column the cell of its type"),
        }
    }

    /// The column of the `len` rows pushed since the last call, which resets
    /// the builder. All NULL is a `NullArray`, as `Batch::from_rows` gives.
    fn finish(&mut self, len: usize) -> Column {
        let non_null = std::mem::take(&mut self.non_null);
        let array: ArrayRef = match &mut self.values {
            _ if non_null == 0 => {
                // Drop the NULLs this column holds, whatever its form.
                match &mut self.values {
                    Values::Int32(b) => drop(b.finish()),
                    Values::Int64(b) => drop(b.finish()),
                    Values::Float8(b) => drop(b.finish()),
                    Values::Boolean(b) => drop(b.finish()),
                    Values::Varchar(b) => drop(b.finish()),
                    Values::Bytes(b) => drop(b.finish()),
                    Values::List(list) => list.clear(),
                }
                Arc::new(NullArray::new(len))
            }
            Values::Int32(b) => Arc::new(b.finish()),
            Values::Int64(b) => Arc::new(b.finish()),
            Values::Float8(b) => Arc::new(b.finish()),
            Values::Boolean(b) => Arc::new(b.finish()),
            Values::Varchar(b) => Arc::new(b.finish()),
            Values::Bytes(b) => Arc::new(b.finish()),
            Values::List(list) => {
                let list = std::mem::replace(list, Vec::with_capacity(BATCH_ROW_COUNT_MAX));
                assert_eq!(list.len(), len);
                return Column::Values(Arc::new(list));
            }
        };
        assert_eq!(array.len(), len);
        Column::Arrow(array)
    }
}

/// Every row of `table`, in PK order, as batches of 1024 rows (the last may
/// be shorter; none is empty).
fn read_batches<E: StorageEngine>(table: &Table<E, RowLayout>) -> Result<Vec<Batch>> {
    note_table_read();
    let types = table.schema().column_types();
    let mut builders: Vec<ColumnBuilder> = types.iter().map(ColumnBuilder::new).collect();
    let mut batches = Vec::new();
    let mut rows = 0;
    for tuple in table.scan_tuples() {
        tuple::decode_cells(&types, &tuple?, |index, cell| builders[index].push(cell))?;
        rows += 1;
        if rows == BATCH_ROW_COUNT_MAX {
            let columns = builders.iter_mut().map(|b| b.finish(rows)).collect();
            batches.push(Batch::from_columns(columns, rows));
            rows = 0;
        }
    }
    if rows > 0 {
        let columns = builders.iter_mut().map(|b| b.finish(rows)).collect();
        batches.push(Batch::from_columns(columns, rows));
    }
    Ok(batches)
}

enum Batches {
    Owned(std::vec::IntoIter<Batch>),
    /// Batches kept by `KeptScans`, and the index of the next one to give.
    Kept(Arc<Vec<Batch>>, usize),
}

/// A leaf batch operator: yields every row of a table in PK order.
pub struct BatchScan {
    schema: Arc<Schema>,
    batches: Batches,
}

impl BatchScan {
    /// Read `table` into batches. Cost is paid once, here.
    pub fn new<E: StorageEngine>(table: &Table<E, RowLayout>) -> Result<Self> {
        let batches = read_batches(table)?;
        Ok(Self::owned(table, batches))
    }

    pub(crate) fn read<E: StorageEngine>(table: &Table<E, RowLayout>) -> Result<Vec<Batch>> {
        read_batches(table)
    }

    pub(crate) fn owned<E: StorageEngine>(
        table: &Table<E, RowLayout>,
        batches: Vec<Batch>,
    ) -> Self {
        Self {
            schema: Arc::new(table.schema().clone()),
            batches: Batches::Owned(batches.into_iter()),
        }
    }

    pub(crate) fn kept<E: StorageEngine>(
        table: &Table<E, RowLayout>,
        batches: Arc<Vec<Batch>>,
    ) -> Self {
        Self {
            schema: Arc::new(table.schema().clone()),
            batches: Batches::Kept(batches, 0),
        }
    }
}

impl BatchOperator for BatchScan {
    fn next_batch(&mut self) -> Result<Option<Batch>> {
        Ok(match &mut self.batches {
            Batches::Owned(batches) => batches.next(),
            Batches::Kept(batches, next) => {
                let batch = batches.get(*next).cloned();
                *next += usize::from(batch.is_some());
                batch
            }
        })
    }

    fn schema(&self) -> &Schema {
        &self.schema
    }
}
