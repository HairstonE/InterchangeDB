//! `RecursiveUnion` and `WorkTableScan` — `WITH RECURSIVE` (SQL-6).
//!
//! Algorithm (Postgres): emit the start rows and keep them as the work table;
//! then, per round, run the step with its `WorkTableScan` reading the previous
//! round's rows, emit the step's rows, and keep them as the next work table;
//! stop when a round is empty.
//!
//! Output is lazy: `next()` hands up a row as soon as the running round makes
//! it, so a consumer that stops early (`LIMIT`) stops the recursion.
//!
//! Re-running the step: the step's executor tree cannot be reset (its table
//! scans are eager), so each round rebuilds it from the step's physical plan.
//! Cost per round: one re-scan of every table the step reads, plus the build
//! of any hash table; with R rounds that is R times the step's non-recursive
//! work. The tables are resolved once, by a trial build when the operator is
//! made (one more such build, with an empty work table), so a round touches no
//! catalog. Recorded lever: reuse the non-recursive subtrees across rounds.
//! One such reuse exists (DB-60): a semi or anti join keeps its hash table in
//! the `ReplaySource`, so the step builds it in the first round that has an
//! outer row and every later round probes it without reading its table.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::catalog::{ColumnDef, Schema, TableId};
use crate::common::{Error, Result};
use crate::execution::batch::{Batch, BATCH_ROW_COUNT_MAX};
use crate::execution::build::{TableSource, MAX_STORED_DERIVED_ROWS};
use crate::execution::{Executor, KeptHashTable, KeptScans, Tuple};
use crate::table::IndexHandle;

/// Most rows one round may hold in memory (the work table): 2^20.
pub(crate) const MAX_WORK_TABLE_ROWS: usize = 1 << 20;
/// Most rows one recursive query may produce in total: 2^24.
pub(crate) const MAX_RECURSIVE_ROWS: usize = 1 << 24;

thread_local! {
    static EXECUTIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static ROWS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many recursive unions this thread has started to run (DB-62): a
/// statement runs on its session's thread, so a test reads this before and
/// after one to count the ray walks it executed.
pub fn recursive_union_executions() -> u64 {
    EXECUTIONS.with(|count| count.get())
}

/// How many rows the recursive unions on this thread have emitted, start and
/// step rows together (DB-68): a test reads it around one statement to see
/// how much of the walk a filter pushed into the start removed.
pub fn recursive_union_rows() -> u64 {
    ROWS.with(|count| count.get())
}

/// Count one recursive union that starts to run (`recursive_union_executions`);
/// the batch form (`BatchRecursiveUnion`, DB-94) counts as the row form does.
pub(crate) fn count_execution() {
    EXECUTIONS.with(|count| count.set(count.get() + 1));
}

/// Count `rows` rows a recursive union emitted (`recursive_union_rows`).
pub(crate) fn count_rows(rows: usize) {
    ROWS.with(|count| count.set(count.get() + rows as u64));
}

/// The previous round's rows, as the union that filled the slot holds them:
/// rows from the row form, batches from the batch form (DB-94). A reader of
/// the other form converts (a row step may sit inside a batch step, under a
/// LIMIT, and the other way round).
pub enum WorkTable {
    Rows(Vec<Tuple>),
    Batches(Vec<Batch>),
}

impl Default for WorkTable {
    fn default() -> Self {
        WorkTable::Rows(Vec::new())
    }
}

impl WorkTable {
    /// The rows, in order: a batch reader's batches converted.
    pub(crate) fn into_rows(self) -> Vec<Tuple> {
        match self {
            WorkTable::Rows(rows) => rows,
            WorkTable::Batches(batches) => batches.into_iter().flat_map(Batch::into_rows).collect(),
        }
    }

    /// The batches, in order: rows cut into batches of `BATCH_ROW_COUNT_MAX`.
    pub(crate) fn into_batches(self) -> Vec<Batch> {
        match self {
            WorkTable::Batches(batches) => batches,
            WorkTable::Rows(rows) => rows
                .chunks(BATCH_ROW_COUNT_MAX)
                .map(Batch::from_rows)
                .collect(),
        }
    }
}

/// The rows the step's `WorkTableScan` reads; the `RecursiveUnion` fills it
/// before each round.
pub type WorkSlot = Arc<Mutex<WorkTable>>;

/// Builds the step's executor tree for one round.
pub type StepFactory = Box<dyn FnMut() -> Result<Box<dyn Executor>> + Send>;

fn synthetic_schema(alias: &str, columns: Vec<ColumnDef>) -> Arc<Schema> {
    Arc::new(Schema {
        name: alias.to_string(),
        table_id: TableId(0),
        columns,
        primary_key: vec![],
    })
}

/// Leaf of the step: yields the previous round's rows, taken from the slot on
/// the first `next()` (the slot is full by then; one scan reads it per round).
pub struct WorkTableScan {
    schema: Arc<Schema>,
    slot: WorkSlot,
    rows: Option<std::vec::IntoIter<Tuple>>,
}

impl WorkTableScan {
    pub fn new(alias: &str, columns: Vec<ColumnDef>, slot: WorkSlot) -> Self {
        Self {
            schema: synthetic_schema(alias, columns),
            slot,
            rows: None,
        }
    }
}

impl Executor for WorkTableScan {
    fn next(&mut self) -> Result<Option<Tuple>> {
        let slot = &self.slot;
        let rows = self.rows.get_or_insert_with(|| {
            std::mem::take(&mut *slot.lock().expect("work table lock"))
                .into_rows()
                .into_iter()
        });
        Ok(rows.next())
    }

    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn explain(&self, indent: usize) -> String {
        format!(
            "{}WorkTableScan({})\n",
            "  ".repeat(indent),
            self.schema.name
        )
    }
}

/// Volcano operator: the lazy fixpoint described in the module comment.
pub struct RecursiveUnion {
    schema: Arc<Schema>,
    slot: WorkSlot,
    /// Not yet started; taken when the first round begins.
    start: Option<Box<dyn Executor>>,
    rebuild_step: StepFactory,
    /// The running round's executor, `None` between rounds.
    current: Option<Box<dyn Executor>>,
    started: bool,
    done: bool,
    /// Rows the running round has emitted: the next work table.
    next_work: Vec<Tuple>,
    total_rows: usize,
    work_table_limit: usize,
    total_limit: usize,
}

impl RecursiveUnion {
    pub fn new(
        alias: &str,
        columns: Vec<ColumnDef>,
        slot: WorkSlot,
        start: Box<dyn Executor>,
        rebuild_step: StepFactory,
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
            total_rows: 0,
            work_table_limit: MAX_WORK_TABLE_ROWS,
            total_limit: MAX_RECURSIVE_ROWS,
        }
    }

    /// Test seam: lower both limits so the limit errors need few rows.
    pub fn with_limits(mut self, work_table_rows: usize, total_rows: usize) -> Self {
        self.work_table_limit = work_table_rows;
        self.total_limit = total_rows;
        self
    }

    /// Begin the next round: the start, or a step over the rows the last
    /// round emitted. An empty last round ends the recursion.
    fn begin_round(&mut self) -> Result<()> {
        if !self.started {
            self.started = true;
            count_execution();
            self.current = self.start.take();
        } else if self.next_work.is_empty() {
            self.done = true;
        } else {
            *self.slot.lock().expect("work table lock") =
                WorkTable::Rows(std::mem::take(&mut self.next_work));
            // The slot is full before the build: a join drains its inputs, the
            // work table among them, while it is constructed.
            self.current = Some((self.rebuild_step)()?);
        }
        Ok(())
    }
}

impl Executor for RecursiveUnion {
    fn next(&mut self) -> Result<Option<Tuple>> {
        loop {
            if self.done {
                return Ok(None);
            }
            let Some(round) = self.current.as_mut() else {
                self.begin_round()?;
                continue;
            };
            let Some(row) = round.next()? else {
                self.current = None;
                continue;
            };
            if self.next_work.len() >= self.work_table_limit {
                return Err(Error::RecursiveWorkTableLimit {
                    limit: self.work_table_limit,
                });
            }
            if self.total_rows >= self.total_limit {
                return Err(Error::RecursiveRowLimit {
                    limit: self.total_limit,
                });
            }
            self.total_rows += 1;
            count_rows(1);
            self.next_work.push(row.clone());
            return Ok(Some(row));
        }
    }

    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn explain(&self, indent: usize) -> String {
        format!(
            "{}RecursiveUnion({})\n",
            "  ".repeat(indent),
            self.schema.name
        )
    }
}

type Resolved = (Arc<Schema>, Vec<IndexHandle>);

/// The `TableSource` the trial build of a step runs against: it resolves
/// through `parent` (the catalog) and records each table, so `detach` can hand
/// the rounds an owned source that holds no borrow of the catalog.
pub(crate) struct StepSource<'a> {
    parent: &'a dyn TableSource,
    tables: RefCell<HashMap<String, Resolved>>,
    slot: WorkSlot,
    /// Handed on to the `ReplaySource`, so the trial build's scans are the
    /// rounds' first.
    kept_scans: Option<KeptScans>,
}

impl<'a> StepSource<'a> {
    pub(crate) fn new(parent: &'a dyn TableSource) -> Self {
        // NOTE (DB-76): only a read-only execution keeps scans, and only
        // when its switch is on: the parent has a store exactly then.
        let kept_scans = parent
            .derived_store()
            .filter(|store| store.keeps_base_scans())
            .map(|_| KeptScans::new(MAX_STORED_DERIVED_ROWS));
        Self {
            parent,
            tables: RefCell::new(HashMap::new()),
            slot: WorkSlot::default(),
            kept_scans,
        }
    }

    pub(crate) fn slot(&self) -> WorkSlot {
        self.slot.clone()
    }

    pub(crate) fn detach(self) -> ReplaySource {
        ReplaySource {
            tables: self.tables.into_inner(),
            slot: self.slot,
            hash_tables: Mutex::default(),
            kept_scans: self.kept_scans,
        }
    }
}

impl TableSource for StepSource<'_> {
    fn resolve(&self, name: &str) -> Result<Resolved> {
        let resolved = self.parent.resolve(name)?;
        self.tables
            .borrow_mut()
            .insert(name.to_string(), resolved.clone());
        Ok(resolved)
    }

    fn work_slot(&self) -> Result<WorkSlot> {
        Ok(self.slot.clone())
    }

    fn kept_scans(&self) -> Option<&KeptScans> {
        self.kept_scans.as_ref()
    }
}

/// The tables the trial build resolved, for the rounds.
pub(crate) struct ReplaySource {
    tables: HashMap<String, Resolved>,
    slot: WorkSlot,
    /// The semi and anti joins' hash tables (DB-60), one per distinct join of
    /// the step, so the map is bounded by the step's plan.
    hash_tables: Mutex<HashMap<String, KeptHashTable>>,
    /// The base tables the step scans, kept across rounds (DB-76). A step's
    /// `SeqScan` reads no work table and takes no parameter, so a round's
    /// scan returns what the first one did: the statement has one snapshot
    /// and, being read-only, writes nothing.
    kept_scans: Option<KeptScans>,
}

impl TableSource for ReplaySource {
    fn resolve(&self, name: &str) -> Result<Resolved> {
        self.tables.get(name).cloned().ok_or_else(|| {
            Error::Internal(format!(
                "recursive step reads table '{name}' that the trial build did not"
            ))
        })
    }

    fn work_slot(&self) -> Result<WorkSlot> {
        Ok(self.slot.clone())
    }

    fn kept_scans(&self) -> Option<&KeptScans> {
        self.kept_scans.as_ref()
    }

    fn kept_hash_table(&self, key: &str) -> Option<KeptHashTable> {
        let mut hash_tables = self.hash_tables.lock().expect("hash table lock");
        Some(hash_tables.entry(key.to_string()).or_default().clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The caps are part of the design (owner decision, 2026-12-14); a change
    // here is a design change.
    #[test]
    fn caps_are_the_decided_values() {
        assert_eq!(MAX_WORK_TABLE_ROWS, 1_048_576);
        assert_eq!(MAX_RECURSIVE_ROWS, 16_777_216);
    }
}
