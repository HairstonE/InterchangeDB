//! The batch form of the nested loop join (DB-88, step 4b of
//! `docs/plan-batch-executor.md`): inner and LEFT OUTER, or a cross product
//! when there is no ON. It gives the rows of the row `NestedLoopJoin` in its
//! order: each outer row in turn, its matching inner rows in inner order,
//! then the NULL pad of a LEFT OUTER row that kept none.
//!
//! The row join drains its inner side when it is built and then scans it for
//! every outer row. This join drains the inner side on the first
//! `next_batch`, before it takes any outer batch (so a failing inner side
//! fails the join even when the outer side is empty, as in the row join),
//! and keeps it as one set of columns. Pairs `(outer row, inner row)` are
//! taken in the row join's order, at most 1024 at a time, and the ON is
//! evaluated on that candidate batch with the step 2 kernels.
//!
//! Errors follow the rule of `batch_operators` (decision 123): a batch run
//! that ends in an error runs again under `Volcano`. The row join evaluates
//! the ON on every pair of the rows it is asked for, and so does this join
//! (a plan whose input a LIMIT takes is built in row form), so a pair that
//! fails in one form fails in the other; the rerun answers.

use std::sync::Arc;

use crate::catalog::Schema;
use crate::common::{Error, Result};
use crate::execution::batch::{Batch, BatchOperator, Column, BATCH_ROW_COUNT_MAX, PICKED_NULL};
use crate::execution::batch_operators::{passing, select};
use crate::execution::kernel::ColumnExpression;
use crate::execution::operators::join::concat_schemas;
use crate::sql::ir::expr::{Expression, InSubquerySet, Predicate};
use crate::sql::ir::logical::JoinKind;

/// One outer batch being joined, and how far.
struct Probe {
    /// The batch's columns, shared by the picks of every output chunk.
    columns: Vec<Arc<Column>>,
    row_count: usize,
    /// The outer row being joined, and its next inner row.
    row: usize,
    inner_cursor: usize,
    /// Whether the row being joined kept a pair: a LEFT OUTER row that kept
    /// none is padded once its inner scan is done.
    kept_pair: bool,
}

/// One step of a scan, in output order.
enum Slot {
    /// A candidate pair: an outer row and an inner row.
    Pair(u32, u32),
    /// The outer row's scan is done.
    End(u32),
}

/// The batch form of `NestedLoopJoin`.
pub struct BatchNestedLoopJoin {
    schema: Schema,
    outer: Box<dyn BatchOperator>,
    /// The inner side until the first `next_batch` drains it.
    inner: Option<Box<dyn BatchOperator>>,
    /// The inner rows, column by column.
    inner_columns: Vec<Arc<Column>>,
    inner_count: usize,
    kind: JoinKind,
    /// The whole ON, over `outer ++ inner` columns; `None` is a cross product.
    on: Option<ColumnExpression>,
    right_width: usize,
    probe: Option<Probe>,
}

impl BatchNestedLoopJoin {
    pub fn new(
        outer: Box<dyn BatchOperator>,
        inner: Box<dyn BatchOperator>,
        on: Option<Predicate>,
        kind: JoinKind,
        subqueries: &[InSubquerySet],
    ) -> Self {
        assert!(
            matches!(kind, JoinKind::Inner | JoinKind::LeftOuter),
            "a semi or anti join is planned as a hash join"
        );
        let right_width = inner.schema().columns.len();
        let nullable = kind == JoinKind::LeftOuter;
        let schema = concat_schemas(outer.schema(), inner.schema(), nullable);
        let on = on.map(|predicate| {
            let predicate = Expression::Predicate(Box::new(predicate));
            ColumnExpression::new(predicate, subqueries, &[])
        });
        Self {
            schema,
            outer,
            inner: Some(inner),
            inner_columns: Vec::new(),
            inner_count: 0,
            kind,
            on,
            right_width,
            probe: None,
        }
    }

    /// Drain the inner side into `inner_columns`, as `NestedLoopJoin::build`.
    ///
    /// NOTE: the inner side is held whole, as in the row join (it has no
    /// bound of its own either). It is held as columns, not as rows, so that
    /// a candidate batch picks rows of each column (DB-91) and copies no
    /// value. A side of `PICKED_NULL` rows or more has no row number; it
    /// fails, and the statement runs again under `Volcano` (decision 123).
    fn build_inner(&mut self, mut inner: Box<dyn BatchOperator>) -> Result<()> {
        let mut parts: Vec<Vec<Column>> = vec![Vec::new(); self.right_width];
        while let Some(batch) = inner.next_batch()? {
            assert_eq!(batch.columns().len(), self.right_width);
            self.inner_count += batch.row_count();
            if self.inner_count >= PICKED_NULL as usize {
                return Err(Error::Internal(
                    "the inner side of a batch nested loop join has too many rows".into(),
                ));
            }
            for (part, column) in parts.iter_mut().zip(batch.into_columns()) {
                part.push(column);
            }
        }
        self.inner_columns = parts
            .into_iter()
            .map(|part| Arc::new(Column::concat(part)))
            .collect();
        assert!(self
            .inner_columns
            .iter()
            .all(|column| column.len() == self.inner_count));
        Ok(())
    }

    /// The next slots of `probe`, at most `BATCH_ROW_COUNT_MAX` of them: a
    /// pair, or the end of a row that had no inner row, takes one; the end
    /// of a row that had pairs takes none. A chunk's output (a kept pair, or
    /// a pad of a row whose pairs were all dropped, per slot at most) then
    /// fits one batch.
    fn slots(&self, probe: &mut Probe) -> Vec<Slot> {
        // Sized by the rows left, not `BATCH_ROW_COUNT_MAX`: a correlated
        // subquery runs this on batches of about one row.
        let remaining = probe.row_count - probe.row;
        let mut slots = Vec::with_capacity(
            remaining
                .saturating_mul(self.inner_count.max(1))
                .min(BATCH_ROW_COUNT_MAX),
        );
        let mut cost = 0;
        while probe.row < probe.row_count && cost < BATCH_ROW_COUNT_MAX {
            let row = probe.row as u32;
            if self.inner_count == 0 {
                cost += 1;
            }
            let take = (self.inner_count - probe.inner_cursor).min(BATCH_ROW_COUNT_MAX - cost);
            for inner in probe.inner_cursor..probe.inner_cursor + take {
                slots.push(Slot::Pair(row, inner as u32));
            }
            cost += take;
            probe.inner_cursor += take;
            if probe.inner_cursor < self.inner_count {
                break;
            }
            slots.push(Slot::End(row));
            probe.row += 1;
            probe.inner_cursor = 0;
        }
        let pairs = slots
            .iter()
            .filter(|slot| matches!(slot, Slot::Pair(..)))
            .count();
        assert!(cost <= BATCH_ROW_COUNT_MAX && pairs <= BATCH_ROW_COUNT_MAX);
        slots
    }

    /// The batch of outer rows `rows` of `outer`, each joined to its inner
    /// row `inner`, or to NULLs for `PICKED_NULL`: picks of both sides.
    fn joined(&self, outer: &[Arc<Column>], rows: &[u32], inner: &[u32]) -> Batch {
        assert_eq!(rows.len(), inner.len());
        assert!(!rows.contains(&PICKED_NULL), "every pair has its outer row");
        assert_eq!(self.inner_columns.len(), self.right_width);
        let mut columns = Column::pick_all(outer, rows);
        columns.extend(Column::pick_all(&self.inner_columns, inner));
        assert_eq!(columns.len(), self.schema.columns.len());
        Batch::from_columns(columns, rows.len())
    }

    /// The output of one chunk of the scan, in the row join's order; `None`
    /// when it has no row.
    fn chunk(&self, probe: &mut Probe) -> Option<Batch> {
        let slots = self.slots(probe);
        let (rows, inner): (Vec<u32>, Vec<u32>) = slots
            .iter()
            .filter_map(|slot| match slot {
                Slot::Pair(row, inner) => Some((*row, *inner)),
                Slot::End(_) => None,
            })
            .unzip();
        // The candidate batch is built once; with no ON it is the output of
        // a chunk that has no pad.
        let candidates = (!rows.is_empty()).then(|| self.joined(&probe.columns, &rows, &inner));
        let pass: Option<arrow_array::BooleanArray> = match (&self.on, &candidates) {
            (Some(on), Some(candidates)) => {
                let pass = passing(&on.evaluate(candidates));
                assert_eq!(pass.len(), rows.len());
                Some(pass)
            }
            _ => None,
        };
        let verdict = |index: usize| pass.as_ref().is_none_or(|pass| pass.value(index));
        let mut out_rows = Vec::with_capacity(slots.len());
        let mut out_inner = Vec::with_capacity(slots.len());
        let (mut index, mut padded) = (0, false);
        for slot in &slots {
            match *slot {
                Slot::Pair(row, inner) => {
                    if verdict(index) {
                        probe.kept_pair = true;
                        out_rows.push(row);
                        out_inner.push(inner);
                    }
                    index += 1;
                }
                Slot::End(row) => {
                    if self.kind == JoinKind::LeftOuter && !probe.kept_pair {
                        padded = true;
                        out_rows.push(row);
                        out_inner.push(PICKED_NULL);
                    }
                    probe.kept_pair = false;
                }
            }
        }
        assert!(index == rows.len() && out_rows.len() <= BATCH_ROW_COUNT_MAX);
        if out_rows.is_empty() {
            return None;
        }
        // NOTE: the pairs are built again only when a pad joins them; a
        // chunk with no pad is the candidate batch, or its kept rows.
        match (candidates, pass) {
            (Some(candidates), _) if !padded && out_rows.len() == rows.len() => Some(candidates),
            (Some(candidates), Some(pass)) if !padded => {
                Some(select(candidates, &pass, out_rows.len()))
            }
            _ => Some(self.joined(&probe.columns, &out_rows, &out_inner)),
        }
    }
}

impl BatchOperator for BatchNestedLoopJoin {
    fn next_batch(&mut self) -> Result<Option<Batch>> {
        if let Some(inner) = self.inner.take() {
            self.build_inner(inner)?;
        }
        // Ends: each pass takes at least one slot of the current outer batch
        // or the next outer batch of a finite input; a pass with no output
        // row yields nothing.
        loop {
            let mut probe = match self.probe.take() {
                Some(probe) => probe,
                None => match self.outer.next_batch()? {
                    Some(batch) if batch.row_count() == 0 => continue,
                    Some(batch) => Probe {
                        row_count: batch.row_count(),
                        columns: batch.into_columns().into_iter().map(Arc::new).collect(),
                        row: 0,
                        inner_cursor: 0,
                        kept_pair: false,
                    },
                    None => return Ok(None),
                },
            };
            let before = (probe.row, probe.inner_cursor);
            let output = self.chunk(&mut probe);
            assert!((probe.row, probe.inner_cursor) > before, "a chunk moves on");
            if probe.row < probe.row_count {
                self.probe = Some(probe);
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
