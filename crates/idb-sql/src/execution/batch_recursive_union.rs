//! The batch forms of `RecursiveUnion` and `WorkTableScan` (DB-94, step 6
//! of `docs/plan-batch-executor.md`).
//!
//! The algorithm is the row form's (`operators/recursive_union.rs`): emit
//! the start's batches and keep them as the work table; then, per round,
//! rebuild the step over the previous round's batches, emit its batches and
//! keep them as the next work table; stop when a round is empty. The work
//! table holds batches, so a step whose plan is batch runs its rounds with
//! no bridge.
//!
//! NOTE (design deviation): the design's "Recursive union" builds the step
//! once per statement and resets it each round. The row form rebuilds it
//! instead, and this form does what the row form does, so both keep the
//! same state between rounds. Building once and resetting is a later lever.
//!
//! The step is rebuilt every round from its plan, as the row form does, so
//! no operator of one round's step (a hash table, a drained input, a kernel
//! scratch) can reach the next round. What the rounds keep is what the row
//! form keeps, through the same `ReplaySource`: the resolved tables, the
//! base table scans (DB-76, `KeptScans`) and the semi or anti joins' hash
//! tables (DB-60, `KeptHashTable`). Each statement builds a new union, so
//! nothing passes from one statement to the next.
//!
//! Bounds and errors: the row form's two caps, with its errors. The row form
//! fails at the first row past a cap; this form at the first batch that
//! holds such a row, so it may emit fewer rows before the error. A failed
//! batch run is run again under `Volcano` (decision 123), whose error the
//! caller gets.

use crate::catalog::{ColumnDef, Schema, TableId};
use crate::common::{Error, Result};
use crate::execution::batch::{Batch, BatchOperator};
use crate::execution::operators::recursive_union::{
    count_execution, count_rows, WorkSlot, WorkTable, MAX_RECURSIVE_ROWS, MAX_WORK_TABLE_ROWS,
};

/// Builds the batch form of the step for one round.
pub type BatchStepFactory = Box<dyn FnMut() -> Result<Box<dyn BatchOperator>> + Send>;

fn synthetic_schema(alias: &str, columns: Vec<ColumnDef>) -> Schema {
    Schema {
        name: alias.to_string(),
        table_id: TableId(0),
        columns,
        primary_key: vec![],
    }
}

/// Leaf of the step: yields the previous round's batches, taken from the
/// slot on the first call (the slot is full by then; one scan reads it per
/// round). Rows a row union left are cut into batches.
pub struct BatchWorkTableScan {
    schema: Schema,
    slot: WorkSlot,
    batches: Option<std::vec::IntoIter<Batch>>,
}

impl BatchWorkTableScan {
    pub fn new(alias: &str, columns: Vec<ColumnDef>, slot: WorkSlot) -> Self {
        Self {
            schema: synthetic_schema(alias, columns),
            slot,
            batches: None,
        }
    }
}

impl BatchOperator for BatchWorkTableScan {
    fn next_batch(&mut self) -> Result<Option<Batch>> {
        let slot = &self.slot;
        let batches = self.batches.get_or_insert_with(|| {
            std::mem::take(&mut *slot.lock().expect("work table lock"))
                .into_batches()
                .into_iter()
        });
        let batch = batches.next();
        assert!(batch.as_ref().is_none_or(
            |batch| batch.row_count() > 0 && batch.columns().len() == self.schema.columns.len()
        ));
        Ok(batch)
    }

    fn schema(&self) -> &Schema {
        &self.schema
    }
}

/// The batch form of `RecursiveUnion`: the lazy fixpoint of the module
/// comment, one batch at a time.
pub struct BatchRecursiveUnion {
    schema: Schema,
    slot: WorkSlot,
    /// Not yet started; taken when the first round begins.
    start: Option<Box<dyn BatchOperator>>,
    rebuild_step: BatchStepFactory,
    /// The running round's operator, `None` between rounds.
    current: Option<Box<dyn BatchOperator>>,
    started: bool,
    done: bool,
    /// Batches the running round has emitted: the next work table.
    next_work: Vec<Batch>,
    /// The rows of `next_work`.
    next_work_rows: usize,
    total_rows: usize,
    work_table_limit: usize,
    total_limit: usize,
}

impl BatchRecursiveUnion {
    pub fn new(
        alias: &str,
        columns: Vec<ColumnDef>,
        slot: WorkSlot,
        start: Box<dyn BatchOperator>,
        rebuild_step: BatchStepFactory,
    ) -> Self {
        Self {
            schema: synthetic_schema(alias, columns),
            slot,
            start: Some(start),
            rebuild_step,
            current: None,
            started: false,
            done: false,
            next_work: Vec::new(),
            next_work_rows: 0,
            total_rows: 0,
            work_table_limit: MAX_WORK_TABLE_ROWS,
            total_limit: MAX_RECURSIVE_ROWS,
        }
    }

    /// Test seam: lower both limits, as `RecursiveUnion::with_limits`.
    #[cfg(test)]
    pub(crate) fn with_limits(mut self, work_table_rows: usize, total_rows: usize) -> Self {
        self.work_table_limit = work_table_rows;
        self.total_limit = total_rows;
        self
    }

    /// Begin the next round: the start, or a step over the batches the last
    /// round emitted. An empty last round ends the recursion.
    fn begin_round(&mut self) -> Result<()> {
        if !self.started {
            self.started = true;
            count_execution();
            self.current = self.start.take();
        } else if self.next_work.is_empty() {
            assert_eq!(self.next_work_rows, 0);
            self.done = true;
        } else {
            assert!(self.next_work_rows > 0);
            *self.slot.lock().expect("work table lock") =
                WorkTable::Batches(std::mem::take(&mut self.next_work));
            self.next_work_rows = 0;
            // The slot is full before the build: a join drains its inputs,
            // the work table among them, while it is constructed.
            self.current = Some((self.rebuild_step)()?);
        }
        Ok(())
    }
}

impl BatchOperator for BatchRecursiveUnion {
    fn next_batch(&mut self) -> Result<Option<Batch>> {
        // Ends: each pass yields a batch, ends a finite round, or begins a
        // round; the caps bound the rounds' rows, and an empty round ends.
        loop {
            if self.done {
                return Ok(None);
            }
            let Some(round) = self.current.as_mut() else {
                self.begin_round()?;
                continue;
            };
            let Some(batch) = round.next_batch()? else {
                self.current = None;
                continue;
            };
            let rows = batch.row_count();
            if rows == 0 {
                continue;
            }
            assert_eq!(batch.columns().len(), self.schema.columns.len());
            // The row form refuses the row that would pass a cap; a batch
            // that holds that row is refused whole.
            if self.next_work_rows + rows > self.work_table_limit {
                return Err(Error::RecursiveWorkTableLimit {
                    limit: self.work_table_limit,
                });
            }
            if self.total_rows + rows > self.total_limit {
                return Err(Error::RecursiveRowLimit {
                    limit: self.total_limit,
                });
            }
            self.total_rows += rows;
            self.next_work_rows += rows;
            count_rows(rows);
            self.next_work.push(batch.clone());
            return Ok(Some(batch));
        }
    }

    fn schema(&self) -> &Schema {
        &self.schema
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow_array::Int64Array;

    use super::*;
    use crate::execution::batch::{Column, BATCH_ROW_COUNT_MAX};
    use crate::execution::operators::recursive_union::WorkTableScan;
    use crate::execution::{Executor, Tuple};
    use crate::types::{ColumnType, Value};

    fn columns() -> Vec<ColumnDef> {
        vec![ColumnDef {
            name: "n".into(),
            ty: ColumnType::Int64,
            nullable: false,
            default: None,
        }]
    }

    /// Fixed batches; the stand-in for a start or a step.
    struct Batches(std::vec::IntoIter<Batch>, Schema);

    impl BatchOperator for Batches {
        fn next_batch(&mut self) -> Result<Option<Batch>> {
            Ok(self.0.next())
        }

        fn schema(&self) -> &Schema {
            &self.1
        }
    }

    /// `rows` rows of one Int64 column, in batches of up to 1024 that share
    /// one array, so a million rows cost one array.
    fn batches_of(rows: usize) -> Box<dyn BatchOperator> {
        let full: Vec<i64> = (0..BATCH_ROW_COUNT_MAX as i64).collect();
        let full = Batch::from_columns(
            vec![Column::Arrow(Arc::new(Int64Array::from(full)))],
            BATCH_ROW_COUNT_MAX,
        );
        let mut batches = vec![full; rows / BATCH_ROW_COUNT_MAX];
        let rest = rows % BATCH_ROW_COUNT_MAX;
        if rest > 0 {
            let values: Vec<i64> = (0..rest as i64).collect();
            let array = Arc::new(Int64Array::from(values));
            batches.push(Batch::from_columns(vec![Column::Arrow(array)], rest));
        }
        Box::new(Batches(
            batches.into_iter(),
            synthetic_schema("r", columns()),
        ))
    }

    /// The union of `start_rows` and, per round, `step_rows(round)` rows.
    fn operator(
        start_rows: usize,
        step_rows: impl Fn(usize) -> usize + Send + 'static,
    ) -> BatchRecursiveUnion {
        let mut round = 0;
        let step = move || {
            round += 1;
            Ok(batches_of(step_rows(round)))
        };
        BatchRecursiveUnion::new(
            "r",
            columns(),
            WorkSlot::default(),
            batches_of(start_rows),
            Box::new(step),
        )
    }

    fn drain(op: &mut BatchRecursiveUnion) -> (usize, Option<Error>) {
        let mut count = 0;
        loop {
            match op.next_batch() {
                Ok(Some(batch)) => count += batch.row_count(),
                Ok(None) => return (count, None),
                Err(error) => return (count, Some(error)),
            }
        }
    }

    // WHAT: the real work table cap of 2^20 rows holds in the batch form:
    // a round of 2^20 + 1 rows fails with the cap's error, and a round of
    // exactly 2^20 rows passes. WHY: the cap is the design's bound on the
    // memory of one round (path 1); the batch form counts batches, so the
    // edge is where it could be off by a batch. HOW: as the row test, but
    // at the real cap: batches that share one array make a million rows
    // cheap. The step's second round is empty, which ends the recursion.
    #[test]
    fn the_work_table_cap_is_two_to_the_twenty_rows() {
        let cap = MAX_WORK_TABLE_ROWS;
        assert_eq!(cap, 1 << 20);
        let mut op = operator(1, move |round| if round == 1 { cap + 1 } else { 0 });
        let (count, error) = drain(&mut op);
        let error = error.expect("a round over the cap fails");
        assert!(
            matches!(error, Error::RecursiveWorkTableLimit { limit } if limit == cap),
            "{error:?}"
        );
        // The start row, and the full batches of round 1 below the cap.
        assert_eq!(count, 1 + cap);
        let mut op = operator(1, move |round| if round == 1 { cap } else { 0 });
        let (count, error) = drain(&mut op);
        assert!(error.is_none(), "{error:?}");
        assert_eq!(count, 1 + cap);
    }

    // WHAT: the two caps through the test seam, as the row tests
    // (`tests/it/cte_recursive_test.rs`): one round over the work table
    // cap, a recursion over the total cap, and a recursion exactly at both
    // caps. WHY: the caps refuse cap + 1 rows, never cap; a batch form that
    // counts the next round with the last one's rows, or checks after it
    // emits, would move the edge. HOW: small caps against row counts that
    // cut batches at and around the caps.
    #[test]
    fn the_caps_refuse_one_row_more_and_never_the_cap() {
        let mut op = operator(1, |_| 4).with_limits(3, 1000);
        let (count, error) = drain(&mut op);
        assert_eq!(count, 1, "the round of 4 rows is one batch, refused whole");
        let error = error.expect("the work table cap");
        assert!(
            matches!(error, Error::RecursiveWorkTableLimit { limit: 3 }),
            "{error:?}"
        );
        let mut op = operator(1, |_| 1).with_limits(10, 25);
        let (count, error) = drain(&mut op);
        assert_eq!(count, 25);
        let error = error.expect("the total cap");
        assert!(
            matches!(error, Error::RecursiveRowLimit { limit: 25 }),
            "{error:?}"
        );
        // Start 4 rows, round 1 gives 4, round 2 none: 8 rows, both caps met.
        let mut op = operator(4, |round| if round == 1 { 4 } else { 0 }).with_limits(4, 8);
        let (count, error) = drain(&mut op);
        assert!(error.is_none(), "{error:?}");
        assert_eq!(count, 8);
        // The work table cap is per round: three rounds of 1500 rows each
        // under a cap of 1500 pass, though together they pass it.
        let mut op =
            operator(1500, |round| if round <= 2 { 1500 } else { 0 }).with_limits(1500, 4500);
        let (count, error) = drain(&mut op);
        assert!(error.is_none(), "{error:?}");
        assert_eq!(count, 4500);
    }

    // WHAT: a work table filled by one form is read whole and in order by
    // the other: rows by `BatchWorkTableScan`, batches by `WorkTableScan`.
    // WHY: a step of one form may hold a scan of the other (a LIMIT keeps
    // its input in row form, DB-79). HOW: 2049 rows, so the batches are
    // cut at 1024; both reads end with the rows they were given.
    #[test]
    fn each_work_table_scan_reads_the_other_forms_work_table() {
        let rows: Vec<Tuple> = (0..2049).map(|i| vec![Value::Int64(i)]).collect();
        let slot = WorkSlot::default();
        *slot.lock().unwrap() = WorkTable::Rows(rows.clone());
        let mut scan = BatchWorkTableScan::new("r", columns(), slot.clone());
        let mut sizes = Vec::new();
        let mut read = Vec::new();
        while let Some(batch) = scan.next_batch().unwrap() {
            sizes.push(batch.row_count());
            read.extend(batch.into_rows());
        }
        assert_eq!((sizes, read), (vec![1024, 1024, 1], rows.clone()));
        let batches: Vec<Batch> = rows.chunks(700).map(Batch::from_rows).collect();
        *slot.lock().unwrap() = WorkTable::Batches(batches);
        let mut scan = WorkTableScan::new("r", columns(), slot.clone());
        let mut read = Vec::new();
        while let Some(row) = scan.next().unwrap() {
            read.push(row);
        }
        assert_eq!(read, rows);
        let left = std::mem::take(&mut *slot.lock().unwrap());
        assert!(left.into_rows().is_empty(), "a scan takes the rows");
    }
}
