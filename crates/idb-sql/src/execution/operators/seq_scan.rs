//! `SeqScan` — full-table scan in PK order.
//!
//! Eagerly collects the table's scan output into an owned `Vec<Tuple>` at
//! construction. Subsequent `next()` calls iterate the Vec.
//!
//! ## Why eager collect
//!
//! `DataLayout::scan_table` returns `Box<dyn Iterator + 'a>` borrowing from
//! the engine reference. To hold that iterator inside SeqScan alongside the
//! engine would be self-referential, which Rust doesn't allow without
//! unsafe / pin-projection. Collecting up front sidesteps the problem.
//!
//! ## Cost
//!
//! Memory cost is proportional to total tuple bytes (one `Vec<Value>` per
//! row, all rows in memory). Fine for OLTP table sizes (TPC-C warehouse /
//! district / item / customer — tens of thousands of rows max). Not fine
//! for analytical full scans of `order_line` at scale > 10.
//!
//! NOTE (perf): Phase-11 streaming refactor. Either (a) thread engine
//! ownership into the iterator via `Arc<Table>` and an iterator that
//! holds the Arc, or (b) restructure `DataLayout::scan_table` to return
//! an owned-state iterator.

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;

use crate::catalog::Schema;
use crate::common::Result;
use crate::execution::batch::Batch;
use crate::execution::batch_scan::BatchScan;
use crate::execution::{Executor, Tuple};
use crate::layout::{DataLayout, RowLayout};
use crate::storage::StorageEngine;
use crate::table::Table;

thread_local! {
    static TABLE_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many times a `SeqScan` on this thread has read its table from the
/// engine (DB-76): a test reads it around a statement to count the scans a
/// recursive step made, as opposed to the ones it answered from kept rows.
pub fn seq_scan_table_reads() -> u64 {
    TABLE_READS.with(|count| count.get())
}

/// Count one read of a table from the engine, by a row or batch scan.
pub(crate) fn note_table_read() {
    TABLE_READS.with(|count| count.set(count.get() + 1));
}

enum Rows {
    Owned(std::vec::IntoIter<Tuple>),
    /// Rows kept by `KeptScans`, and the index of the next one to give.
    Kept(Arc<Vec<Tuple>>, usize),
}

/// Volcano leaf operator: yields every row of a table in PK order.
pub struct SeqScan {
    schema: Arc<Schema>,
    rows: Rows,
}

impl SeqScan {
    /// Construct a SeqScan over `table`. Performs the full scan and
    /// collects the rows. Cost is paid once, here.
    pub fn new<E: StorageEngine, L: DataLayout>(table: &Table<E, L>) -> Result<Self> {
        note_table_read();
        let rows = table.scan()?;
        let schema = Arc::new(table.schema().clone());
        Ok(Self {
            schema,
            rows: Rows::Owned(rows.into_iter()),
        })
    }
}

/// The rows of the base tables a recursive step reads, kept across its rounds
/// (DB-76). The owner vouches that the tables cannot change while it lives:
/// one read-only statement execution. The rows of all its tables together are
/// at most `limit`; a table that would pass it is read again by each round.
pub struct KeptScans {
    limit: usize,
    state: Mutex<KeptState>,
}

#[derive(Default)]
struct KeptState {
    rows: HashMap<String, Arc<Vec<Tuple>>>,
    /// The batch scans' kept batches (DB-87), within the same `row_count`.
    batches: HashMap<String, Arc<Vec<Batch>>>,
    row_count: usize,
}

impl KeptScans {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            state: Mutex::default(),
        }
    }

    /// A `SeqScan` over `table`, which the plan names `name`: the kept rows
    /// if an earlier call kept them, else a read of the table, kept if it fits.
    pub fn scan<E: StorageEngine, L: DataLayout>(
        &self,
        name: &str,
        table: &Table<E, L>,
    ) -> Result<SeqScan> {
        if let Some(rows) = self.state.lock().rows.get(name).cloned() {
            let schema = Arc::new(table.schema().clone());
            return Ok(SeqScan {
                schema,
                rows: Rows::Kept(rows, 0),
            });
        }
        let mut scan = SeqScan::new(table)?;
        let Rows::Owned(rows) = &mut scan.rows else {
            unreachable!("a new scan owns its rows")
        };
        let mut state = self.state.lock();
        if state.row_count + rows.len() > self.limit {
            return Ok(scan);
        }
        state.row_count += rows.len();
        let rows = Arc::new(std::mem::take(rows).collect::<Vec<_>>());
        let first = state.rows.insert(name.to_string(), rows.clone());
        assert!(first.is_none(), "a kept table was read again");
        scan.rows = Rows::Kept(rows, 0);
        Ok(scan)
    }
}

impl KeptScans {
    /// `scan` for the batch model: a `BatchScan` of `table`, with the same
    /// keeping and the same limit.
    pub fn scan_batches<E: StorageEngine>(
        &self,
        name: &str,
        table: &Table<E, RowLayout>,
    ) -> Result<BatchScan> {
        if let Some(batches) = self.state.lock().batches.get(name).cloned() {
            return Ok(BatchScan::kept(table, batches));
        }
        let batches = BatchScan::read(table)?;
        let row_count: usize = batches.iter().map(Batch::row_count).sum();
        let mut state = self.state.lock();
        if state.row_count + row_count > self.limit {
            return Ok(BatchScan::owned(table, batches));
        }
        state.row_count += row_count;
        let batches = Arc::new(batches);
        let first = state.batches.insert(name.to_string(), batches.clone());
        assert!(first.is_none(), "a kept table was read again");
        Ok(BatchScan::kept(table, batches))
    }
}

impl Executor for SeqScan {
    fn next(&mut self) -> Result<Option<Tuple>> {
        Ok(match &mut self.rows {
            Rows::Owned(rows) => rows.next(),
            Rows::Kept(rows, next) => {
                let row = rows.get(*next).cloned();
                *next += usize::from(row.is_some());
                row
            }
        })
    }

    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn explain(&self, indent: usize) -> String {
        format!("{}SeqScan({})\n", "  ".repeat(indent), self.schema.name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::BufferPoolManager;
    use crate::catalog::{ColumnDef, TableId};
    use crate::engines::btree::BTreeEngine;
    use crate::layout::RowLayout;
    use crate::storage::FileDiskManager;
    use crate::types::{ColumnType, Value};
    use tempfile::TempDir;

    fn fresh_engine() -> (Arc<BTreeEngine>, TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let dm = FileDiskManager::create(&path).unwrap();
        let bpm = BufferPoolManager::new(256, dm);
        (Arc::new(BTreeEngine::new(bpm).unwrap()), dir)
    }

    fn account_schema() -> Schema {
        Schema {
            name: "account".into(),
            table_id: TableId(1),
            columns: vec![
                ColumnDef {
                    name: "id".into(),
                    ty: ColumnType::Int32,
                    nullable: false,
                    default: None,
                },
                ColumnDef {
                    name: "balance".into(),
                    ty: ColumnType::Int64,
                    nullable: false,
                    default: None,
                },
            ],
            primary_key: vec![0],
        }
    }

    fn row(id: i32, balance: i64) -> Vec<Value> {
        vec![Value::Int32(id), Value::Int64(balance)]
    }

    fn fresh_table() -> (Table<BTreeEngine, RowLayout>, TempDir) {
        let (engine, dir) = fresh_engine();
        let schema = Arc::new(account_schema());
        (Table::new(engine, schema, RowLayout), dir)
    }

    #[test]
    fn empty_table_yields_none_immediately() {
        let (table, _dir) = fresh_table();
        let mut op = SeqScan::new(&table).unwrap();
        assert_eq!(op.next().unwrap(), None);
    }

    #[test]
    fn single_row_yields_then_none() {
        let (table, _dir) = fresh_table();
        table.insert(&row(1, 100)).unwrap();

        let mut op = SeqScan::new(&table).unwrap();
        assert_eq!(op.next().unwrap(), Some(row(1, 100)));
        assert_eq!(op.next().unwrap(), None);
        // Idempotent post-stream: still None on further calls.
        assert_eq!(op.next().unwrap(), None);
    }

    #[test]
    fn yields_all_rows_in_pk_order() {
        let (table, _dir) = fresh_table();
        // Insert scrambled to prove the ordering comes from the scan, not insertion.
        for id in [3, 1, 4, 1, 5, 9, 2, 6] {
            table.upsert(&row(id, id as i64 * 10)).unwrap();
        }

        let mut op = SeqScan::new(&table).unwrap();
        let mut ids = Vec::new();
        while let Some(t) = op.next().unwrap() {
            if let Value::Int32(n) = t[0] {
                ids.push(n);
            }
        }
        assert_eq!(ids, vec![1, 2, 3, 4, 5, 6, 9]);
    }

    #[test]
    fn schema_matches_table_schema() {
        let (table, _dir) = fresh_table();
        let op = SeqScan::new(&table).unwrap();
        assert_eq!(op.schema().name, "account");
        assert_eq!(op.schema().columns.len(), 2);
    }

    // DB-76, the bound (path 1, unit): with a limit of 3 rows, a 2-row table
    // is kept (the second scan reads nothing), and a second table that would
    // take the total past 3 is not (each scan of it reads again).
    #[test]
    fn kept_scans_stay_within_their_limit() {
        let (small, _dir) = fresh_table();
        small.insert(&row(1, 10)).unwrap();
        small.insert(&row(2, 20)).unwrap();
        let (big, _dir2) = fresh_table();
        big.insert(&row(1, 10)).unwrap();
        big.insert(&row(2, 20)).unwrap();
        let kept = KeptScans::new(3);
        let reads = seq_scan_table_reads();
        for _ in 0..3 {
            let mut scan = kept.scan("small", &small).unwrap();
            assert_eq!(scan.next().unwrap(), Some(row(1, 10)));
            assert_eq!(scan.next().unwrap(), Some(row(2, 20)));
            assert_eq!(scan.next().unwrap(), None);
        }
        assert_eq!(seq_scan_table_reads() - reads, 1);
        for _ in 0..3 {
            let mut scan = kept.scan("big", &big).unwrap();
            assert_eq!(scan.next().unwrap(), Some(row(1, 10)));
        }
        assert_eq!(seq_scan_table_reads() - reads, 4);
    }
}
