//! LSM-tree storage engine.
//!
//! An append-oriented storage engine that writes to an in-memory memtable
//! and periodically flushes sorted runs (SSTables) to disk. Uses leveled
//! compaction to bound read amplification.
//!
//! Read path: memtable → immutable memtables → L0 SSTables → L1+ SSTables.
//! Write path: insert into memtable; flush when size threshold is reached.

pub mod bloom;
pub mod compaction;
pub mod config;
pub mod engine;
pub mod manifest;
pub mod memtable;
pub mod merge_iterator;
pub mod scan;
pub mod sstable;

pub use engine::LsmEngine;
pub use scan::LsmScan;

/// A key-value entry where `None` value indicates a tombstone.
pub(crate) type Entry = (Vec<u8>, Option<Vec<u8>>);

/// A memtable frozen by a flush — the sorted map a memtable freezes to
/// (`None` value = tombstone). Shared via `Arc` between the reader-visible
/// immutable list and the off-lock SSTable writer (see `LsmTree::flush`).
type FrozenMemtable = std::collections::BTreeMap<Vec<u8>, Option<Vec<u8>>>;

use parking_lot::Mutex;
use std::collections::HashMap;
use std::ops::{Bound, RangeBounds};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use crate::common::error::Result;
use config::{DEFAULT_MEMTABLE_SIZE_BYTES, MAX_LEVEL_COUNT};
use manifest::{LevelState, Manifest};
use memtable::Memtable;
use scan::{ScanSource, SharedReader, SortedRun};
use sstable::{write_sstable_with, DirSync, SSTableMeta, SSTableReader};

/// Mutable state grouped behind a single Mutex for interior mutability.
///
/// `immutable_memtables` holds memtables that have been frozen by a flush but
/// not yet written to disk. The read path consults them between the active
/// memtable and L0, so a flush can drop the `inner` lock during its disk I/O
/// without the frozen keys ever becoming invisible. Frozen maps are `Arc`'d so
/// the off-lock writer can iterate the same map the readers see, with no clone
/// under the lock.
struct LsmInner {
    memtable: Memtable,
    immutable_memtables: Vec<Arc<FrozenMemtable>>,
    level_state: LevelState,
}

/// LSM-tree data structure.
///
/// Uses interior mutability via `Mutex<LsmInner>` for write state and
/// `Mutex<HashMap>` for SSTable readers. All public methods take `&self`.
pub struct LsmTree {
    inner: Mutex<LsmInner>,
    /// Shared so an open scan keeps the readers of its snapshot (DB-77).
    readers: Mutex<HashMap<u64, SharedReader>>,
    /// The manifest lives outside `inner` so a flush can append + fsync it
    /// without holding the lock that every read takes.
    manifest: Mutex<Manifest>,
    /// Serializes flushes so SSTable ids, manifest records, and L0 order all
    /// agree, and bounds `immutable_memtables` to a single in-flight entry.
    /// Reads never take this lock.
    flush_lock: Mutex<()>,
    /// The directory fsync after each SSTable rename (Q-69).
    dir_sync: DirSync,
    /// Test failpoint: the Nth compaction-output reader open fails; 0 is off.
    output_reader_failpoint: AtomicU32,
    #[allow(dead_code)]
    data_dir: PathBuf,
    sst_dir: PathBuf,
    memtable_size_limit: usize,
}

impl LsmTree {
    /// Open or create an LSM-tree at the given directory.
    pub fn open(data_dir: &Path) -> Result<Self> {
        Self::open_with_memtable_size(data_dir, DEFAULT_MEMTABLE_SIZE_BYTES)
    }

    /// Open or create an LSM-tree with a custom memtable size limit.
    pub fn open_with_memtable_size(data_dir: &Path, memtable_size_limit: usize) -> Result<Self> {
        Self::open_with_failpoint(data_dir, memtable_size_limit, None)
    }

    /// `open_with_memtable_size` with one manifest sync made to fail (test
    /// support, for child-process tests): the full production open runs.
    #[doc(hidden)]
    pub fn open_with_failpoint(
        data_dir: &Path,
        memtable_size_limit: usize,
        failpoint: Option<manifest::OpenSyncFailpoint>,
    ) -> Result<Self> {
        // Phase 1 (read only): the manifest plan (which checks every listed
        // table exists as a regular file), then the REAL reader of each, kept.
        // Nothing has changed on disk until `apply`, so any refusal below
        // leaves the directory byte-identical (Q-69).
        let manifest_path = data_dir.join("MANIFEST");
        let sst_dir = data_dir.join("sst");
        let plan = Manifest::plan(&manifest_path, &sst_dir)?;
        let mut readers = HashMap::new();
        for meta in plan.state().levels.iter().flatten() {
            let reader = SSTableReader::open(&meta.path, meta.id)?;
            readers.insert(meta.id, Arc::new(Mutex::new(reader)));
        }
        // Phase 2: the first change to the disk.
        let (manifest, level_state) = plan.apply(failpoint)?;

        let inner = LsmInner {
            memtable: Memtable::new(),
            immutable_memtables: Vec::new(),
            level_state,
        };

        Ok(Self {
            inner: Mutex::new(inner),
            readers: Mutex::new(readers),
            manifest: Mutex::new(manifest),
            flush_lock: Mutex::new(()),
            dir_sync: DirSync::with_manifest(manifest_path),
            output_reader_failpoint: AtomicU32::new(0),
            data_dir: data_dir.to_path_buf(),
            sst_dir,
            memtable_size_limit,
        })
    }

    /// Insert a key-value pair. Flushes the memtable if it exceeds the size limit.
    pub fn put(&self, key: Vec<u8>, value: Vec<u8>) -> Result<()> {
        let over_limit = {
            let mut inner = self.inner.lock();
            inner.memtable.put(key, value);
            inner.memtable.size_bytes() >= self.memtable_size_limit
        };
        if over_limit {
            self.flush(false)?;
        }
        Ok(())
    }

    /// Delete a key by inserting a tombstone.
    pub fn delete(&self, key: Vec<u8>) -> Result<()> {
        let over_limit = {
            let mut inner = self.inner.lock();
            inner.memtable.delete(key);
            inner.memtable.size_bytes() >= self.memtable_size_limit
        };
        if over_limit {
            self.flush(false)?;
        }
        Ok(())
    }

    /// Look up a key. Returns the value, or `None` if not found (or deleted).
    ///
    /// Read path: memtable → immutable memtables → L0 → L1+.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        // Lock inner to read memtable and level_state snapshot.
        let inner = self.inner.lock();

        // 1. Check active memtable.
        if let Some(entry) = inner.memtable.get(key) {
            return match entry {
                Some(value) => Ok(Some(value.clone())),
                None => Ok(None), // Tombstone.
            };
        }

        // 2. Check immutable memtables (newest first).
        for imm in inner.immutable_memtables.iter().rev() {
            if let Some(entry) = imm.get(key) {
                return match entry {
                    Some(value) => Ok(Some(value.clone())),
                    None => Ok(None), // Tombstone.
                };
            }
        }

        // Clone level_state to release inner lock before acquiring readers lock.
        let level_state = inner.level_state.clone();
        drop(inner);

        // 3. Check L0 SSTables (newest first, may overlap).
        let readers = self.readers.lock();
        for meta in level_state.levels[0].iter().rev() {
            if let Some(mut reader) = readers.get(&meta.id).map(|reader| reader.lock()) {
                if !reader.may_contain(key) {
                    continue;
                }
                if let Some(result) = reader.get(key)? {
                    return match result {
                        Some(value) => Ok(Some(value)),
                        None => Ok(None), // Tombstone.
                    };
                }
            }
        }

        // 4. Check L1+ SSTables (non-overlapping within each level).
        for level_idx in 1..level_state.levels.len() {
            let level = &level_state.levels[level_idx];
            if level.is_empty() {
                continue;
            }

            // Binary search for the SSTable whose key range contains the key.
            let sst_idx = level.partition_point(|m| m.last_key.as_slice() < key);
            if sst_idx >= level.len() {
                continue;
            }
            let meta = &level[sst_idx];
            if key < meta.first_key.as_slice() {
                continue;
            }

            if let Some(mut reader) = readers.get(&meta.id).map(|reader| reader.lock()) {
                if !reader.may_contain(key) {
                    continue;
                }
                if let Some(result) = reader.get(key)? {
                    return match result {
                        Some(value) => Ok(Some(value)),
                        None => Ok(None), // Tombstone.
                    };
                }
            }
        }

        Ok(None)
    }

    /// Scan a range of keys. Returns entries in sorted order, excluding tombstones.
    ///
    /// Collects `scan_iter`; kept for callers that want the whole range.
    pub fn scan<R: RangeBounds<Vec<u8>>>(&self, range: R) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        self.scan_iter(range).collect()
    }

    /// Open a lazy scan of a range (DB-77; design and invariants in `scan.rs`).
    ///
    /// Opening does no I/O. T16.5b pruning still applies: SSTables whose
    /// `[first_key, last_key]` span misses the range are not sources.
    ///
    /// NOTE: the memtables' parts of the range are copied at open, which keeps
    /// the point-in-time guarantee the eager scan gave (later writes are not
    /// seen). The copy is bounded by the memtable size limit; a snapshot
    /// structure (versioned memtable) is the lever if it shows up in profiles.
    pub fn scan_iter<R: RangeBounds<Vec<u8>>>(&self, range: R) -> LsmScan {
        let range = (range.start_bound().cloned(), range.end_bound().cloned());
        // Concrete bound pair — pins `BTreeMap::range`'s search type to
        // Vec<u8> (Borrow is ambiguous with a bare bound tuple).
        let bounds: (Bound<&Vec<u8>>, Bound<&Vec<u8>>) = (range.0.as_ref(), range.1.as_ref());
        let copy = |(key, value): (&Vec<u8>, &Option<Vec<u8>>)| (key.clone(), value.clone());

        // Every source is taken under `inner` (see the snapshot invariant in
        // `scan.rs`): flush publish and compaction hold it while they change
        // the level state and the reader map. Lock order: inner, then readers.
        let inner = self.inner.lock();
        let mut sources = vec![ScanSource::Memtable(
            inner
                .memtable
                .range(bounds)
                .map(copy)
                .collect::<Vec<_>>()
                .into_iter(),
        )];
        for imm in inner.immutable_memtables.iter().rev() {
            let entries: Vec<Entry> = imm.range::<Vec<u8>, _>(bounds).map(copy).collect();
            sources.push(ScanSource::Memtable(entries.into_iter()));
        }
        let readers = self.readers.lock();
        let run = |metas: Vec<&SSTableMeta>| {
            let tables = metas
                .into_iter()
                .map(|meta| {
                    let reader = readers.get(&meta.id);
                    Arc::clone(reader.expect("every listed table has a published reader"))
                })
                .collect();
            ScanSource::Run(SortedRun::new(tables, range.0.clone(), range.1.clone()))
        };
        let overlaps =
            |meta: &&SSTableMeta| span_overlaps_range(&meta.first_key, &meta.last_key, &range);
        // L0 tables may overlap each other: one run each, newest first.
        for meta in inner.level_state.levels[0].iter().rev().filter(overlaps) {
            sources.push(run(vec![meta]));
        }
        // L1+ tables are disjoint and sorted within a level: one run each.
        for level in &inner.level_state.levels[1..] {
            let metas: Vec<&SSTableMeta> = level.iter().filter(overlaps).collect();
            if !metas.is_empty() {
                sources.push(run(metas));
            }
        }
        // Bounded: the memtables (the flush lock allows one frozen memtable
        // in flight), one run per L0 table, one per lower level.
        assert!(inner.immutable_memtables.len() <= 1);
        assert!(sources.len() < 2 + inner.level_state.levels[0].len() + MAX_LEVEL_COUNT);
        drop(readers);
        drop(inner);
        LsmScan::new(sources)
    }

    /// Force-flush the active memtable to an L0 SSTable.
    pub fn flush_memtable(&self) -> Result<()> {
        self.flush(true)
    }

    /// Flush the active memtable to an L0 SSTable without holding `inner` across
    /// the disk I/O.
    ///
    /// Reads (`get`/`scan`) only ever hold `inner` briefly; the slow part of a
    /// flush — writing the SSTable and fsyncing the manifest — must NOT run
    /// under `inner`, or every concurrent reader stalls behind it (the cause of
    /// LSM's negative read scaling under a write-mixed load). The flush runs in
    /// three phases:
    ///
    ///   1. Under `inner`: swap the active memtable into the immutable list and
    ///      install a fresh one. Reads now serve the frozen data from the
    ///      immutable list. O(1) — no disk I/O.
    ///   2. No locks held (serialized by `flush_lock`): write the SSTable and
    ///      append + fsync the manifest. Reads run concurrently.
    ///   3. Under `inner`: publish the SSTable into L0 and drop the now-durable
    ///      frozen memtable from the immutable list, atomically.
    ///
    /// `force` flushes a memtable that is below the size limit (explicit
    /// `flush_memtable`); a put-triggered flush passes `false` so a flush that
    /// lost the race to drain the memtable becomes a no-op.
    ///
    /// NOTE: `maybe_compact` still runs under `inner` in phase 3. Compaction is
    /// ~4x rarer than flush (L0 trigger) but rewrites whole levels; moving it
    /// off-lock is a separate, larger change tracked as a follow-up.
    fn flush(&self, force: bool) -> Result<()> {
        // Serialize flushes: keeps SSTable id / manifest / L0 order consistent
        // and bounds the immutable list to a single in-flight entry.
        let _flush = self.flush_lock.lock();

        // Phase 1 — swap under `inner` (O(1), no disk I/O).
        let (frozen, sst_id) = {
            let mut inner = self.inner.lock();
            if inner.memtable.is_empty() {
                return Ok(());
            }
            if !force && inner.memtable.size_bytes() < self.memtable_size_limit {
                // A racing flush already drained it below the limit.
                return Ok(());
            }
            let frozen = Arc::new(std::mem::take(&mut inner.memtable).freeze());
            inner.immutable_memtables.push(Arc::clone(&frozen));
            let sst_id = inner.level_state.next_id();
            (frozen, sst_id)
        };

        // Phase 2 — write the SSTable and fsync the manifest, no `inner` held.
        // The entries are cloned out of the shared frozen map (it must stay
        // readable in the immutable list until phase 3); the clone is off the
        // critical section and dwarfed by the disk write it feeds.
        let sst_path = self.sst_dir.join(format!("{sst_id:06}.sst"));
        let entries = frozen.iter().map(|(k, v)| (k.clone(), v.clone()));
        // Every fallible step runs before the ADD line (Q-69): the table is
        // written, synced, renamed and its directory synced, then its real
        // reader is opened. On error nothing durable changed and the file is an
        // unlisted orphan (nothing sweeps it; its id is not reused in this
        // process, and after a reopen the next flush overwrites it by rename).
        // The frozen entries go back to the active memtable, so the next flush
        // writes them, and the retired list never holds a stale copy.
        let written = match write_sstable_with(&sst_path, sst_id, entries, &self.dir_sync) {
            Ok(Some(meta)) => compaction::open_output_readers(
                std::slice::from_ref(&meta),
                &self.output_reader_failpoint,
            )
            .map(|mut opened| Some((meta, opened.remove(0).1))),
            Ok(None) => Ok(None),
            Err(e) => Err(e),
        };
        let written = match written {
            Ok(written) => written,
            Err(e) => {
                self.restore_frozen(&frozen);
                return Err(e);
            }
        };

        // After the ADD line nothing returns an error until phase 3 ends.
        let (meta, reader) = match written {
            Some((meta, reader)) => {
                self.manifest.lock().log_add(0, &meta);
                (Some(meta), Some(reader))
            }
            None => (None, None),
        };

        // Phase 3 — publish into L0 and retire the frozen memtable, under `inner`.
        // The flush is complete once the table is listed, its reader is
        // published and the memtable is retired, in that order and under one
        // guard, so no reader sees the memtable gone before the table is
        // there. Compaction runs after, so an error from it leaves a
        // consistent read path (no stranded memtable); the next flush retries.
        {
            let mut inner = self.inner.lock();
            let published = meta.is_some();
            if let Some(meta) = meta {
                // The reader must be visible before the L0 entry that names it.
                let reader = Arc::new(Mutex::new(reader.unwrap()));
                self.readers.lock().insert(meta.id, reader);
                inner.level_state.levels[0].push(meta);
            }
            inner
                .immutable_memtables
                .retain(|m| !Arc::ptr_eq(m, &frozen));
            if published {
                compaction::maybe_compact(
                    &mut inner.level_state,
                    &mut self.manifest.lock(),
                    &self.readers,
                    &self.sst_dir,
                    &self.dir_sync,
                    &self.output_reader_failpoint,
                    self.memtable_size_limit,
                )?;
            }
        }

        Ok(())
    }

    /// Put a failed flush's frozen entries back into the active memtable, where
    /// a newer write or delete of the same key wins, and retire the frozen copy.
    ///
    /// NOTE: deviation from the Q-69 plan (round 15). The frozen copy is read
    /// before L0, so a stranded copy would mask a later flushed value, and its
    /// data is not durable. A newer delete wins too: the memtable stores a
    /// tombstone as an entry, so `get(..).is_some()` covers it.
    fn restore_frozen(&self, frozen: &Arc<FrozenMemtable>) {
        let mut inner = self.inner.lock();
        for (key, value) in frozen.iter() {
            if inner.memtable.get(key).is_some() {
                continue;
            }
            match value {
                Some(value) => inner.memtable.put(key.clone(), value.clone()),
                None => inner.memtable.delete(key.clone()),
            }
        }
        inner
            .immutable_memtables
            .retain(|m| !Arc::ptr_eq(m, frozen));
    }

    /// Make the next SSTable directory fsync fail, which aborts the process
    /// (test support, for child-process tests).
    #[doc(hidden)]
    pub fn arm_dir_sync_failure(&self) {
        self.dir_sync.arm_failure();
    }

    /// Make the `nth` flush or compaction-output reader open (counted from 1)
    /// fail with a returned error, before the ADD or SWAP line (test support).
    #[doc(hidden)]
    pub fn arm_output_reader_open_failure(&self, nth: u32) {
        self.output_reader_failpoint.store(nth, Ordering::SeqCst);
    }

    /// Observation at each recent SSTable directory fsync: the manifest
    /// length and whether the final SSTable path existed (test support).
    #[doc(hidden)]
    pub fn dir_sync_observations(&self) -> Vec<(u64, bool)> {
        self.dir_sync.observations()
    }

    /// Bytes of torn manifest tail that open cut away (test support).
    #[doc(hidden)]
    pub fn torn_tail_bytes_cut(&self) -> u64 {
        self.manifest.lock().torn_tail_bytes_cut()
    }

    /// Let `appends_to_skip` manifest appends succeed, then make the next one
    /// write half its line and fail, which aborts the process (test support,
    /// for child-process tests).
    #[doc(hidden)]
    pub fn arm_manifest_append_failure(&self, appends_to_skip: u32) {
        self.manifest.lock().arm_append_failure(appends_to_skip);
    }

    /// Lower the longest manifest SWAP line the tree writes, so a compaction
    /// fails with a returned error (test support).
    #[doc(hidden)]
    pub fn set_manifest_line_bytes_max(&self, bytes: usize) {
        self.manifest.lock().set_line_bytes_max(bytes);
    }

    /// Access the level state (for status reporting).
    /// Returns a clone since the original is behind a Mutex.
    pub fn level_state(&self) -> LevelState {
        self.inner.lock().level_state.clone()
    }
}

/// Whether an SSTable whose keys span `[first, last]` (inclusive, from its
/// manifest metadata) can contain any key of `range`. Pruning on this test
/// skips the file entirely — no disk read (T16.5b).
fn span_overlaps_range<R: RangeBounds<Vec<u8>>>(first: &[u8], last: &[u8], range: &R) -> bool {
    let reaches_start = match range.start_bound() {
        Bound::Included(s) => last >= s.as_slice(),
        Bound::Excluded(s) => last > s.as_slice(),
        Bound::Unbounded => true,
    };
    let starts_before_end = match range.end_bound() {
        Bound::Included(e) => first <= e.as_slice(),
        Bound::Excluded(e) => first < e.as_slice(),
        Bound::Unbounded => true,
    };
    reaches_start && starts_before_end
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn test_tree() -> (LsmTree, TempDir) {
        let dir = TempDir::new().unwrap();
        let tree = LsmTree::open(dir.path()).unwrap();
        (tree, dir)
    }

    #[test]
    fn put_get_memtable_only() {
        let (tree, _dir) = test_tree();
        tree.put(b"hello".to_vec(), b"world".to_vec()).unwrap();
        assert_eq!(tree.get(b"hello").unwrap(), Some(b"world".to_vec()));
        assert_eq!(tree.get(b"missing").unwrap(), None);
    }

    #[test]
    fn tombstone() {
        let (tree, _dir) = test_tree();
        tree.put(b"key".to_vec(), b"value".to_vec()).unwrap();
        tree.delete(b"key".to_vec()).unwrap();
        assert_eq!(tree.get(b"key").unwrap(), None);
    }

    #[test]
    fn overwrite() {
        let (tree, _dir) = test_tree();
        tree.put(b"key".to_vec(), b"old".to_vec()).unwrap();
        tree.put(b"key".to_vec(), b"new".to_vec()).unwrap();
        assert_eq!(tree.get(b"key").unwrap(), Some(b"new".to_vec()));
    }

    #[test]
    fn scan_all() {
        let (tree, _dir) = test_tree();
        tree.put(b"c".to_vec(), b"3".to_vec()).unwrap();
        tree.put(b"a".to_vec(), b"1".to_vec()).unwrap();
        tree.put(b"b".to_vec(), b"2".to_vec()).unwrap();

        let results = tree.scan::<std::ops::RangeFull>(..).unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0], (b"a".to_vec(), b"1".to_vec()));
        assert_eq!(results[1], (b"b".to_vec(), b"2".to_vec()));
        assert_eq!(results[2], (b"c".to_vec(), b"3".to_vec()));
    }

    #[test]
    fn scan_range() {
        let (tree, _dir) = test_tree();
        for i in 0u8..10 {
            tree.put(vec![i], vec![i * 10]).unwrap();
        }

        let results = tree.scan(vec![3u8]..vec![7u8]).unwrap();
        assert_eq!(results.len(), 4);
        assert_eq!(results[0].0, vec![3]);
        assert_eq!(results[3].0, vec![6]);
    }

    #[test]
    fn scan_empty() {
        let (tree, _dir) = test_tree();
        let results = tree.scan::<std::ops::RangeFull>(..).unwrap();
        assert!(results.is_empty());
    }

    #[test]
    fn flush_and_read() {
        let (tree, _dir) = test_tree();
        tree.put(b"key1".to_vec(), b"val1".to_vec()).unwrap();
        tree.put(b"key2".to_vec(), b"val2".to_vec()).unwrap();

        // Force flush.
        tree.flush_memtable().unwrap();

        // Memtable should be empty now — verify via get returning from SSTable.
        // (Can't access inner.memtable directly from test anymore.)

        // Reads should still work via SSTable.
        assert_eq!(tree.get(b"key1").unwrap(), Some(b"val1".to_vec()));
        assert_eq!(tree.get(b"key2").unwrap(), Some(b"val2".to_vec()));
    }

    #[test]
    fn read_across_memtable_and_sstable() {
        let (tree, _dir) = test_tree();

        // Put some entries and flush.
        tree.put(b"a".to_vec(), b"1".to_vec()).unwrap();
        tree.put(b"b".to_vec(), b"2".to_vec()).unwrap();
        tree.flush_memtable().unwrap();

        // Put more entries in active memtable.
        tree.put(b"c".to_vec(), b"3".to_vec()).unwrap();
        tree.put(b"b".to_vec(), b"2-new".to_vec()).unwrap();

        // Active memtable overwrite should win.
        assert_eq!(tree.get(b"b").unwrap(), Some(b"2-new".to_vec()));
        // SSTable entry still readable.
        assert_eq!(tree.get(b"a").unwrap(), Some(b"1".to_vec()));
        // New memtable entry.
        assert_eq!(tree.get(b"c").unwrap(), Some(b"3".to_vec()));

        // Scan should merge correctly.
        let results = tree.scan::<std::ops::RangeFull>(..).unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[1].1, b"2-new"); // "b" should have new value.
    }

    #[test]
    fn reopen_preserves_data() {
        let dir = TempDir::new().unwrap();

        // Write and flush.
        {
            let tree = LsmTree::open(dir.path()).unwrap();
            tree.put(b"persist".to_vec(), b"me".to_vec()).unwrap();
            tree.flush_memtable().unwrap();
        }

        // Reopen.
        {
            let tree = LsmTree::open(dir.path()).unwrap();
            assert_eq!(tree.get(b"persist").unwrap(), Some(b"me".to_vec()));
        }
    }

    /// Q-69. The restore rule, with the newer entries already in the active
    /// memtable (the order one thread cannot reach through a failed flush).
    /// How: a hand-built frozen map holds x, y, z = old and sits in the
    /// immutable list; the active memtable holds a tombstone for x and y = new.
    /// After the restore: x stays a tombstone, y stays new, z comes back old,
    /// and the immutable list is empty.
    #[test]
    fn restore_frozen_keeps_newer_writes_and_deletes() {
        let (tree, _dir) = test_tree();
        let old = |k: &[u8]| (k.to_vec(), Some(b"old".to_vec()));
        let frozen: Arc<FrozenMemtable> =
            Arc::new([old(b"x"), old(b"y"), old(b"z")].into_iter().collect());
        tree.inner
            .lock()
            .immutable_memtables
            .push(Arc::clone(&frozen));
        tree.delete(b"x".to_vec()).unwrap();
        tree.put(b"y".to_vec(), b"new".to_vec()).unwrap();

        tree.restore_frozen(&frozen);

        let inner = tree.inner.lock();
        assert!(inner.immutable_memtables.is_empty());
        assert_eq!(inner.memtable.get(b"x"), Some(&None));
        assert_eq!(inner.memtable.get(b"y"), Some(&Some(b"new".to_vec())));
        assert_eq!(inner.memtable.get(b"z"), Some(&Some(b"old".to_vec())));
    }
}
