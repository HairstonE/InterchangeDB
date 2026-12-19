//! Lazy, bounded range scan of the LSM tree (DB-77).
//!
//! A scan merges, newest first: a copy of the active memtable's part of the
//! range, a copy of the frozen memtable's part (if a flush is in flight), one
//! run per overlapping L0 table, and one run per L1+ level holding that
//! level's overlapping tables in key order. A run seeks its first block
//! through the SSTable index and then reads one block at a time, only when
//! the merge needs its next entry, so a consumer that stops early stops the
//! reads.
//!
//! Snapshot invariant: every source is fixed when the scan opens. The
//! memtable copies are taken and the table readers are cloned (`Arc`) under
//! the tree's `inner` lock, the lock every flush publish and every compaction
//! holds, so the set is one consistent state of the tree. A later flush or
//! compaction swaps the tree's reader map and unlinks input files, but the
//! scan's `Arc`s keep their readers, and each reader keeps its open file
//! handle, so the file's bytes stay readable until the last holder drops
//! (POSIX unlink semantics). SSTables are immutable, so the bytes are the
//! bytes of the snapshot.
//!
//! Bounds: one decoded block (at most 4 KiB of entries) per run, plus the
//! memtable copies, each at most one memtable (`memtable_size_limit`). The
//! run count is the L0 table count plus one per lower level.

use parking_lot::Mutex;
use std::ops::Bound;
use std::sync::Arc;

use super::merge_iterator::MergeIterator;
use super::sstable::SSTableReader;
use super::Entry;
use crate::common::error::{Error, Result};

/// A table reader shared between the tree's reader map and open scans.
pub(crate) type SharedReader = Arc<Mutex<SSTableReader>>;

/// One source of a scan, in the merge's priority order.
pub(crate) enum ScanSource {
    /// A point-in-time copy of a memtable's part of the range.
    Memtable(std::vec::IntoIter<Entry>),
    /// One L0 table, or the overlapping tables of one L1+ level.
    Run(SortedRun),
}

impl Iterator for ScanSource {
    type Item = Result<Entry>;

    fn next(&mut self) -> Option<Result<Entry>> {
        match self {
            ScanSource::Memtable(entries) => entries.next().map(Ok),
            ScanSource::Run(run) => run.next(),
        }
    }
}

/// Non-overlapping tables in key order, read block by block within a range.
pub(crate) struct SortedRun {
    tables: Vec<SharedReader>,
    table_index: usize,
    /// The next block to read in `tables[table_index]`; `None` until the run
    /// has sought into that table.
    block_index: Option<usize>,
    block: std::vec::IntoIter<Entry>,
    /// The last key of the previous block: the next block must start above.
    last_block_key: Option<Vec<u8>>,
    start: Bound<Vec<u8>>,
    end: Bound<Vec<u8>>,
    blocks_read: u64,
    done: bool,
}

impl SortedRun {
    pub(crate) fn new(
        tables: Vec<SharedReader>,
        start: Bound<Vec<u8>>,
        end: Bound<Vec<u8>>,
    ) -> Self {
        assert!(!tables.is_empty(), "a run holds at least one table");
        Self {
            tables,
            table_index: 0,
            block_index: None,
            block: Vec::new().into_iter(),
            last_block_key: None,
            start,
            end,
            blocks_read: 0,
            done: false,
        }
    }

    /// Load the next block that can hold an in-range key. `Ok(false)` when
    /// the run has no more: every table is read, or the next block starts
    /// past the end of the range.
    fn load_next_block(&mut self) -> Result<bool> {
        while self.table_index < self.tables.len() {
            let mut reader = self.tables[self.table_index].lock();
            let block_index = self
                .block_index
                .unwrap_or_else(|| reader.first_block_for(self.start.as_ref()));
            if block_index == reader.block_count() as usize {
                drop(reader);
                self.table_index += 1;
                self.block_index = None;
                continue;
            }
            assert!(block_index < reader.block_count() as usize);
            // Tables in a run are in key order, so a block that starts past
            // the end means nothing later is in range: no read.
            if !before_end(reader.block_first_key(block_index), &self.end) {
                return Ok(false);
            }
            let entries = reader.read_block_at(block_index)?;
            // The merge relies on each run being in strictly increasing key
            // order; a damaged block that is not is corruption, not a crash.
            let sorted = entries.windows(2).all(|pair| pair[0].0 < pair[1].0);
            let after_previous = match (&self.last_block_key, entries.first()) {
                (Some(last), Some(first)) => first.0 > *last,
                _ => true,
            };
            if !(sorted && after_previous) {
                return Err(Error::StorageCorrupted(format!(
                    "SSTable {} block {block_index}: keys out of order",
                    reader.meta.id
                )));
            }
            if let Some(last) = entries.last() {
                self.last_block_key = Some(last.0.clone());
            }
            self.block = entries.into_iter();
            self.block_index = Some(block_index + 1);
            self.blocks_read += 1;
            return Ok(true);
        }
        Ok(false)
    }
}

impl Iterator for SortedRun {
    type Item = Result<Entry>;

    fn next(&mut self) -> Option<Result<Entry>> {
        while !self.done {
            let Some(entry) = self.block.next() else {
                match self.load_next_block() {
                    Ok(true) => continue,
                    Ok(false) => self.done = true,
                    Err(e) => {
                        self.done = true;
                        return Some(Err(e));
                    }
                }
                continue;
            };
            if !after_start(&entry.0, &self.start) {
                continue;
            }
            if !before_end(&entry.0, &self.end) {
                self.done = true;
                continue;
            }
            return Some(Ok(entry));
        }
        None
    }
}

/// Whether `key` is at or after the start bound.
fn after_start(key: &[u8], start: &Bound<Vec<u8>>) -> bool {
    match start {
        Bound::Included(s) => key >= s.as_slice(),
        Bound::Excluded(s) => key > s.as_slice(),
        Bound::Unbounded => true,
    }
}

/// Whether `key` is at or before the end bound.
fn before_end(key: &[u8], end: &Bound<Vec<u8>>) -> bool {
    match end {
        Bound::Included(e) => key <= e.as_slice(),
        Bound::Excluded(e) => key < e.as_slice(),
        Bound::Unbounded => true,
    }
}

/// A lazy range scan: live entries in key order, newest version of each
/// key, tombstones suppressed. Holds no lock between calls.
pub struct LsmScan {
    merge: MergeIterator<ScanSource>,
}

impl LsmScan {
    pub(crate) fn new(sources: Vec<ScanSource>) -> Self {
        Self {
            merge: MergeIterator::from_sources(sources),
        }
    }

    /// SSTable data blocks this scan has read so far (test support: the
    /// laziness guard).
    #[doc(hidden)]
    pub fn blocks_read(&self) -> u64 {
        self.merge
            .sources()
            .iter()
            .map(|source| match source {
                ScanSource::Run(run) => run.blocks_read,
                ScanSource::Memtable(_) => 0,
            })
            .sum()
    }
}

impl Iterator for LsmScan {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match self.merge.next()? {
                Ok((key, Some(value))) => return Some(Ok((key, value))),
                Ok((_, None)) => continue,
                Err(e) => return Some(Err(e)),
            }
        }
    }
}
