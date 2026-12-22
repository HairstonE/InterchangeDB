//! The batch form of `TableFunctionScan` (DB-95, step 7 of
//! `docs/plan-batch-executor.md`): for each input row, the call's rows are
//! appended to it, in the row form's order. The call logic (`start_call`,
//! `Rows::advance`, the row cap) is the row form's own.
//!
//! The arguments of a batch are evaluated for every row at once with the
//! kernels; the row form evaluates them as it reaches a row, and a series with
//! a NULL start never evaluates its stop. A fault in an argument the row form
//! never evaluates fails only the batch run, and the rerun answers
//! (decision 123, see `batch_operators`).
//!
//! An output batch holds the rows of one input batch only, so the input
//! columns are picked from one shared base. A batch may be shorter than 1024
//! rows where an input batch ends; none is empty.

use std::sync::Arc;

use crate::catalog::{ColumnDef, Schema, TableId};
use crate::common::Result;
use crate::execution::batch::{column_values, Batch, BatchOperator, Column, BATCH_ROW_COUNT_MAX};
use crate::execution::kernel::{ColumnExpression, RowsOnce};
use crate::execution::operators::table_function::{start_call, Rows};
use crate::sql::ir::logical::TableFunctionCall;
use crate::types::Value;

/// One input batch being expanded, and how far.
struct Current {
    columns: Vec<Arc<Column>>,
    /// The values of each argument, one list per argument, a value per row.
    arguments: Vec<Vec<Value>>,
    row_count: usize,
    /// The next input row to start a call for.
    next_row: usize,
    /// The input row whose call is being read, and what is left of it.
    open: Option<(u32, Rows)>,
}

impl Current {
    /// Up to `BATCH_ROW_COUNT_MAX` output rows: the input row number of each,
    /// and the values the call appends to it, one list per added column.
    fn fill(
        &mut self,
        call: &TableFunctionCall,
        added_count: usize,
    ) -> Result<(Vec<u32>, Vec<Vec<Value>>)> {
        // At least one output row per input row left, unless a call is empty.
        let hint = (self.row_count - self.next_row).min(BATCH_ROW_COUNT_MAX);
        let mut source_rows: Vec<u32> = Vec::with_capacity(hint);
        let mut added: Vec<Vec<Value>> =
            (0..added_count).map(|_| Vec::with_capacity(hint)).collect();
        // Ends: each pass emits a row, closes a call, or starts the call of
        // the next input row of a finite batch.
        while source_rows.len() < BATCH_ROW_COUNT_MAX {
            if let Some((row, rows)) = &mut self.open {
                match rows.advance() {
                    Some(values) => {
                        assert_eq!(values.len(), added_count);
                        source_rows.push(*row);
                        for (list, value) in added.iter_mut().zip(values) {
                            list.push(value);
                        }
                    }
                    None => self.open = None,
                }
            } else if self.next_row < self.row_count {
                let row = self.next_row;
                self.next_row += 1;
                let arguments = &self.arguments;
                let argument = |index: usize| arguments[index][row].clone();
                if let Some(rows) = start_call(call, arguments.len(), &argument)? {
                    self.open = Some((row as u32, rows));
                }
            } else {
                break;
            }
        }
        Ok((source_rows, added))
    }

    fn is_done(&self) -> bool {
        self.open.is_none() && self.next_row == self.row_count
    }
}

pub struct BatchTableFunctionScan {
    schema: Schema,
    input: Box<dyn BatchOperator>,
    call: TableFunctionCall,
    arguments: Vec<ColumnExpression>,
    /// Columns the call adds to the input's.
    added_count: usize,
    current: Option<Current>,
}

impl BatchTableFunctionScan {
    pub fn new(
        alias: String,
        input: Box<dyn BatchOperator>,
        call: TableFunctionCall,
        columns: Vec<ColumnDef>,
    ) -> Self {
        let input_width = input.schema().columns.len();
        assert!(
            columns.len() > input_width,
            "a table function adds at least one column to its input"
        );
        // As the row form: no subquery sets or correlated evaluators.
        let arguments = call
            .arguments()
            .into_iter()
            .cloned()
            .map(|e| ColumnExpression::new(e, &[], &[]))
            .collect();
        let added_count = columns.len() - input_width;
        let schema = Schema {
            name: alias,
            table_id: TableId(0),
            columns,
            primary_key: Vec::new(),
        };
        Self {
            schema,
            input,
            call,
            arguments,
            added_count,
            current: None,
        }
    }

    fn open(&self, batch: Batch) -> Current {
        let rows = RowsOnce::new();
        let arguments = self
            .arguments
            .iter()
            .map(|e| column_values(e.evaluate_with(&batch, &rows)))
            .collect();
        let row_count = batch.row_count();
        Current {
            columns: batch.into_columns().into_iter().map(Arc::new).collect(),
            arguments,
            row_count,
            next_row: 0,
            open: None,
        }
    }
}

impl BatchOperator for BatchTableFunctionScan {
    fn next_batch(&mut self) -> Result<Option<Batch>> {
        // Ends: each pass returns, or finishes one batch of a finite input.
        loop {
            if self.current.is_none() {
                let Some(batch) = self.input.next_batch()? else {
                    return Ok(None);
                };
                self.current = Some(self.open(batch));
            }
            let current = self.current.as_mut().expect("opened above");
            let (source_rows, added) = current.fill(&self.call, self.added_count)?;
            let output = (!source_rows.is_empty()).then(|| {
                let row_count = source_rows.len();
                let mut columns = Column::pick_all(&current.columns, &source_rows);
                columns.extend(added.into_iter().map(Column::from_values));
                Batch::from_columns(columns, row_count)
            });
            if current.is_done() {
                self.current = None;
            }
            if let Some(batch) = output {
                return Ok(Some(batch));
            }
        }
    }

    fn schema(&self) -> &Schema {
        &self.schema
    }
}

#[cfg(test)]
mod tests;
