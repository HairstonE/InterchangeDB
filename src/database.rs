//! Database struct with compile-time engine selection.
//!
//! `Database<E>` is the primary user-facing type. It wraps a `StorageEngine`
//! and optionally a WAL for crash recovery. Engine selection is a compile-time
//! decision via generics — zero-cost abstraction with no vtable overhead.
//!
//! ## Usage
//!
//! ```ignore
//! // Without WAL (all existing tests unchanged):
//! let db = Database::new(engine);
//!
//! // With WAL (durability + crash recovery):
//! let db = Database::open(data_dir, engine)?;
//! ```
//!
//! ## Type Aliases
//!
//! - `BTreeDatabase` = `Database<BTreeEngine>`
//! - `LsmDatabase` = `Database<LsmEngine>`

use std::ops::RangeBounds;
use std::path::Path;
use std::sync::Arc;

use crate::buffer::BufferPoolManager;
use crate::catalog::{CatalogLog, CatalogRow};
use crate::common::Error;
use crate::common::Result;
use crate::engines::btree::BTreeEngine;
use crate::engines::lsm::LsmEngine;
use crate::storage::{ScanIterator, StorageEngine, StorageStatus};
use crate::txn::engine::TxnEngine;
use crate::txn::gc::{self, GcStats};
use crate::txn::isolation::{IsolationPolicy, SnapshotIsolation};
use crate::txn::{TransactionManager, TxnId, TxnMode};
use crate::wal::{LogRecord, Wal};

/// A database instance parameterized by storage engine.
///
/// When `wal` is `Some`, every mutation is logged before being applied
/// to the engine (write-ahead discipline). When `None`, the database
/// operates without durability guarantees (backward compatible).
///
/// Fields are `Arc` so transaction-scoped `TxnEngine<E>` handles can be
/// constructed cheaply (one atomic ref-count bump per shared piece) without
/// borrowing from `&self`. This keeps the shim through `TxnEngine` free
/// of lifetime gymnastics.
pub struct Database<E: StorageEngine> {
    engine: Arc<E>,
    wal: Option<Arc<Wal>>,
    txn_manager: Option<Arc<TransactionManager>>,
    /// Q-56: a catalog statement (`commit_rows`) holds it shared from its
    /// first log record to its last engine write; `checkpoint` holds it
    /// exclusive. So no checkpoint falls inside a catalog statement.
    ///
    /// DB-82: `flush` holds it exclusive too, and a prune that may remove
    /// tombstones holds it shared (taken with `try_read`, never waited on), so
    /// no engine flush falls between the deletes of a prune (see
    /// `gc::prune_key`, "Why a crash cannot bring an older version back").
    ///
    /// NOTE (DB-82): the design does not name this gate. Without it a B+Tree
    /// flush that runs beside the deletes can write the page of a removed
    /// tombstone after the delete and the page of an older version before
    /// its delete (Q-88), and the crash image then shows the older version.
    checkpoint_gate: idb_core::sync::RwLock<()>,
    /// Q-123: a commit holds it shared from drawing its commit timestamp to
    /// appending its Commit record; `checkpoint` holds it exclusive from
    /// listing the writers not known to have committed to appending the
    /// Checkpoint record. So a writer the record lists has no Commit record
    /// before it: recovery keeps listed writers unresolved unless a Commit
    /// record follows the checkpoint, and a commit in between would be lost.
    commit_record_gate: idb_core::sync::RwLock<()>,
    /// DB-74: a `gc` forgets an aborted writer after its pass removed the
    /// writer's versions. Another prune could have scanned such a version
    /// before the removal and judge it after the forget: in no set, so
    /// committed by the pre-checkpoint heuristic, and the committed version
    /// below it would be removed.
    ///
    /// DB-78: so every prune holds this gate shared, from its scan of a key
    /// to its judgment of the writers (the pass of `gc`, and the commit-time
    /// prune of `prune_write_set`), and the forget holds it exclusive. Prunes
    /// run side by side; none of them forgets anything.
    ///
    /// NOTE (DB-78): DB-74 made this a mutex held for the whole `gc`. A
    /// commit-time prune must not wait for a whole `gc` pass, so the gate is
    /// a shared/exclusive lock, exclusive only for the forget.
    gc_gate: idb_core::sync::RwLock<()>,
    /// DB-78, owner decision 112: commit-time prunes that failed after their
    /// commit or abort was durable, and the text of the first such error.
    commit_prune_failures: idb_core::sync::AtomicU64,
    commit_prune_first_error: std::sync::OnceLock<String>,
}

/// B-tree backed database (point-lookup optimized).
pub type BTreeDatabase = Database<BTreeEngine>;

/// LSM-tree backed database (write-optimized).
pub type LsmDatabase = Database<LsmEngine>;

// ---------------------------------------------------------------------------
// Generic API (all engines)
// ---------------------------------------------------------------------------

/// Take the exclusive lock on `<data_dir>/LOCK`, before recovery reads the
/// log. A second opener (this process or another) gets an error naming the
/// directory. The OS drops the lock if the process dies, so a crash leaves
/// no stale lock.
fn lock_directory(data_dir: &Path) -> Result<std::fs::File> {
    // Every failure names the directory, whatever step failed.
    let named = |what: &str, error: std::io::Error| {
        Error::from(std::io::Error::new(
            error.kind(),
            format!("data directory {}: {what}: {error}", data_dir.display()),
        ))
    };
    std::fs::create_dir_all(data_dir).map_err(|e| named("create", e))?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(data_dir.join("LOCK"))
        .map_err(|e| named("open LOCK file", e))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            format!("data directory {} is already open", data_dir.display()),
        )
        .into()),
        Err(std::fs::TryLockError::Error(error)) => Err(named("lock", error)),
    }
}

impl<E: StorageEngine> Database<E> {
    /// Create a database wrapping the given storage engine (no WAL).
    ///
    /// This preserves backward compatibility — all existing tests continue
    /// to work unchanged.
    pub fn new(engine: E) -> Self {
        Self {
            engine: Arc::new(engine),
            wal: None,
            txn_manager: None,
            checkpoint_gate: idb_core::sync::RwLock::new(()),
            commit_record_gate: idb_core::sync::RwLock::new(()),
            gc_gate: idb_core::sync::RwLock::new(()),
            commit_prune_failures: idb_core::sync::AtomicU64::new(0),
            commit_prune_first_error: std::sync::OnceLock::new(),
        }
    }

    /// Open a WAL-enabled database.
    ///
    /// Creates or resumes the WAL in `data_dir/wal/`, runs crash recovery
    /// if needed, and returns the ready database. Uses Snapshot Isolation; for
    /// a different isolation level use [`Database::open_with_isolation`].
    pub fn open(data_dir: &Path, engine: E) -> Result<Self> {
        Self::open_with_isolation(data_dir, engine, Arc::new(SnapshotIsolation))
    }

    /// Open WAL-enabled with an explicit [`crate::wal::SyncMode`]. `NoSync`
    /// keeps the full WAL path but skips the sync syscall — for tests and
    /// throwaway environments whose subject is not crash durability.
    pub fn open_with_sync_mode(
        data_dir: &Path,
        engine: E,
        sync_mode: crate::wal::SyncMode,
    ) -> Result<Self> {
        Self::open_inner(data_dir, engine, Arc::new(SnapshotIsolation), sync_mode)
    }

    /// Open a WAL-enabled database running a specific concurrency-control
    /// protocol (isolation level).
    pub fn open_with_isolation(
        data_dir: &Path,
        engine: E,
        policy: Arc<dyn IsolationPolicy>,
    ) -> Result<Self> {
        Self::open_inner(data_dir, engine, policy, crate::wal::SyncMode::Durable)
    }

    /// Open with both an explicit isolation level and an explicit
    /// [`crate::wal::SyncMode`]. The two single-axis constructors above each
    /// fix the other axis at its default; harnesses that sweep isolation
    /// levels under `NoSync` (e.g. the Elle history generators, whose subject
    /// is isolation, not crash durability) need both free.
    pub fn open_with_isolation_and_sync_mode(
        data_dir: &Path,
        engine: E,
        policy: Arc<dyn IsolationPolicy>,
        sync_mode: crate::wal::SyncMode,
    ) -> Result<Self> {
        Self::open_inner(data_dir, engine, policy, sync_mode)
    }

    /// Open on an explicit file system (T-3): the log lives in
    /// `data_dir/wal` on `fs`, while the exclusive `LOCK` file stays on the
    /// real file system in `lock_dir`. Snapshot Isolation. The lock directory
    /// is the exclusion key: callers that share a data directory must share
    /// it. Production opens use `Database::open`.
    pub fn open_in(
        fs: Arc<dyn crate::common::fs::FileSystem>,
        data_dir: &Path,
        lock_dir: &Path,
        engine: E,
        sync_mode: crate::wal::SyncMode,
    ) -> Result<Self> {
        Self::open_on(
            fs,
            data_dir,
            lock_dir,
            engine,
            Arc::new(SnapshotIsolation),
            sync_mode,
        )
    }

    fn open_inner(
        data_dir: &Path,
        engine: E,
        policy: Arc<dyn IsolationPolicy>,
        sync_mode: crate::wal::SyncMode,
    ) -> Result<Self> {
        let fs = Arc::new(crate::common::fs::RealFs);
        Self::open_on(fs, data_dir, data_dir, engine, policy, sync_mode)
    }

    fn open_on(
        fs: Arc<dyn crate::common::fs::FileSystem>,
        data_dir: &Path,
        lock_dir: &Path,
        engine: E,
        policy: Arc<dyn IsolationPolicy>,
        sync_mode: crate::wal::SyncMode,
    ) -> Result<Self> {
        let directory_lock = lock_directory(lock_dir)?;
        let wal_dir = data_dir.join("wal");
        let mut wal = Wal::open_in(fs, &wal_dir, sync_mode)?;
        wal.hold_directory_lock(directory_lock);

        // Run recovery: replay WAL records into the engine.
        let reader = wal.reader()?;
        let stats = crate::wal::recovery::recover(&reader, &engine, wal.last_checkpoint_lsn())?;

        // Seed the transaction manager with committed_txns from recovery.
        let txn_mgr = TransactionManager::with_policy(policy);
        let recovered: std::collections::HashMap<TxnId, crate::txn::Timestamp> = stats
            .committed_txns
            .into_iter()
            .map(|(id, ts)| (TxnId::new(id), crate::txn::Timestamp::new(ts)))
            .collect();
        txn_mgr.load_committed_txns(recovered);

        // Load uncommitted txn_ids so visibility doesn't assume they're committed.
        let uncommitted: std::collections::HashSet<TxnId> =
            stats.uncommitted_txns.into_iter().map(TxnId::new).collect();
        txn_mgr.load_uncommitted_txns(uncommitted);

        // Advance the txn-id counter past every id the engine could still
        // hold MVCC versions for. Without this, a fresh transaction could
        // be assigned an id that collides with a leftover uncommitted txn
        // from a prior crash; a later commit on that reused id would
        // retroactively make the leftover versions visible.
        txn_mgr.advance_next_txn_id_past(stats.max_txn_id);

        // Restore oracle timestamp from checkpoint.
        if stats.checkpoint_oracle_ts > 0 {
            let ckpt_ts = crate::txn::Timestamp(stats.checkpoint_oracle_ts);
            if ckpt_ts > txn_mgr.checkpoint_ts() {
                txn_mgr.set_checkpoint_ts(ckpt_ts);
            }
            while txn_mgr.ts_oracle_peek().0 <= stats.checkpoint_oracle_ts {
                txn_mgr.advance_oracle();
            }
        }

        Ok(Self {
            engine: Arc::new(engine),
            wal: Some(Arc::new(wal)),
            txn_manager: Some(Arc::new(txn_mgr)),
            checkpoint_gate: idb_core::sync::RwLock::new(()),
            commit_record_gate: idb_core::sync::RwLock::new(()),
            gc_gate: idb_core::sync::RwLock::new(()),
            commit_prune_failures: idb_core::sync::AtomicU64::new(0),
            commit_prune_first_error: std::sync::OnceLock::new(),
        })
    }

    /// Get the engine name (e.g., "btree", "lsm").
    pub fn engine_name(&self) -> &'static str {
        self.engine.name()
    }

    /// Retrieve a value by key.
    ///
    /// If MVCC is enabled (WAL mode), reads through a `TxnEngine` handle
    /// bound to `AUTO_COMMIT` so the visibility/snapshot logic lives in one
    /// place. Otherwise: direct engine get.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        if self.txn_manager.is_some() {
            let handle = self.txn_engine_handle(TxnId::AUTO_COMMIT)?;
            handle.get(key)
        } else {
            self.engine.get(key)
        }
    }

    /// Insert or update a key-value pair.
    ///
    /// If MVCC is enabled, wraps in an implicit transaction (begin→put→commit).
    /// Otherwise: direct apply.
    pub fn put(&self, key: &[u8], value: &[u8]) -> Result<()> {
        if self.wal.is_some() {
            let txn = self.begin_txn(TxnMode::ReadWrite)?;
            self.txn_put(txn, key, value)?;
            self.commit_txn(txn)?;
            Ok(())
        } else {
            self.engine.put(key, value)
        }
    }

    /// Delete a key.
    ///
    /// If MVCC is enabled, wraps in an implicit transaction (begin→delete→commit).
    /// Otherwise: direct apply.
    pub fn delete(&self, key: &[u8]) -> Result<()> {
        if self.wal.is_some() {
            let txn = self.begin_txn(TxnMode::ReadWrite)?;
            self.txn_delete(txn, key)?;
            self.commit_txn(txn)?;
            Ok(())
        } else {
            self.engine.delete(key)
        }
    }

    /// Scan a range of keys in sorted order.
    ///
    /// Under MVCC, returns the newest visible version of each user key
    /// via a fresh `TxnEngine` handle bound to `AUTO_COMMIT`. The handle's
    /// streaming iterator is collected into an owned `Vec` here so the
    /// returned iterator outlives the local handle. Cost: one extra Vec on
    /// this specific path. Operators bypass `Database::scan` entirely —
    /// they call `TxnEngine::scan` directly through their own handle, so
    /// they pay the single-Vec cost from `mvcc_scan` only.
    pub fn scan(&self, range: impl RangeBounds<Vec<u8>>) -> Box<dyn ScanIterator + '_> {
        if self.txn_manager.is_none() {
            return self.engine.scan(range);
        }
        let handle = match self.txn_engine_handle(TxnId::AUTO_COMMIT) {
            Ok(h) => h,
            Err(e) => return Box::new(std::iter::once(Err(e))),
        };
        let collected: Result<Vec<_>> = handle.scan(range).collect();
        match collected {
            Ok(v) => Box::new(v.into_iter().map(Ok)),
            Err(e) => Box::new(std::iter::once(Err(e))),
        }
    }

    /// Get engine statistics.
    pub fn status(&self) -> StorageStatus {
        self.engine.status()
    }

    /// Flush buffered writes to durable storage.
    ///
    /// If WAL is enabled, syncs the WAL after flushing the engine.
    pub fn flush(&self) -> Result<()> {
        let _gate = self.checkpoint_gate.write();
        self.engine.flush()?;
        if let Some(ref wal) = self.wal {
            wal.sync()?;
        }
        Ok(())
    }

    /// Export all data as an iterator of key-value pairs.
    pub fn export_data(&self) -> Box<dyn ScanIterator + '_> {
        self.engine.export_data()
    }

    /// Import data from an iterator. Used for cross-engine transfer.
    pub fn import_data(
        &self,
        data: &mut dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>)>>,
    ) -> Result<()> {
        self.engine.import_data(data)
    }

    /// Access the underlying storage engine.
    pub fn engine(&self) -> &E {
        &self.engine
    }

    /// Arm a one-shot WAL failpoint (test support). Panics without a WAL.
    #[doc(hidden)]
    pub fn arm_wal_failpoint(&self, point: crate::wal::WalFailpoint) {
        self.wal.as_ref().unwrap().arm_failpoint(point);
    }

    /// Check if WAL is enabled.
    pub fn has_wal(&self) -> bool {
        self.wal.is_some()
    }

    /// Create a checkpoint: flush engine, write checkpoint record, truncate old segments.
    ///
    /// No-op if WAL is not enabled.
    pub fn checkpoint(&self) -> Result<()> {
        let Some(ref wal) = self.wal else {
            return Ok(());
        };
        let _gate = self.checkpoint_gate.write();

        // Step 1: Flush engine data to disk.
        self.engine.flush()?;

        // Q-123: the mark is read before the writers are listed, so a writer
        // that begins after the list draws its write timestamps above the
        // mark, and the pre-checkpoint heuristic never applies to it. The
        // list holds every writer not known to have committed (running,
        // aborted, unresolved since an earlier crash), so recovery keeps them
        // unresolved (`recovery::recover`). Commits wait from the list to the
        // record (`commit_record_gate`); a writer already in the committed map
        // has its Commit record before this one, so it is left out.
        let commit_records = self.commit_record_gate.write();
        let oracle_ts = self
            .txn_manager
            .as_ref()
            .map(|mgr| mgr.ts_oracle_peek().0)
            .unwrap_or(0);
        let not_committed_ids = self
            .txn_manager
            .as_ref()
            .map(|mgr| {
                let not_committed = mgr.known_not_committed();
                let committed = mgr.committed_txns_read();
                not_committed
                    .into_iter()
                    .filter(|id| !committed.contains_key(id))
                    .map(|id| id.0)
                    .collect()
            })
            .unwrap_or_default();
        let next_txn_id = self
            .txn_manager
            .as_ref()
            .map(|mgr| mgr.next_txn_id_peek())
            .unwrap_or(1);
        let mut record = LogRecord::checkpoint(not_committed_ids, oracle_ts, next_txn_id);
        let checkpoint_lsn = wal.append(&mut record)?;
        drop(commit_records);

        // Step 3: Sync WAL.
        wal.sync()?;

        // Step 4: Truncate old segments.
        wal.truncate_before(checkpoint_lsn)?;

        // Update cached checkpoint LSN.
        wal.set_last_checkpoint_lsn(checkpoint_lsn);

        // Update MVCC checkpoint watermark.
        if let Some(ref txn_mgr) = self.txn_manager {
            let checkpoint_ts = crate::txn::Timestamp(oracle_ts);
            txn_mgr.set_checkpoint_ts(checkpoint_ts);

            // T16.1: bound the committed-txns map. Entries at or below
            // min(checkpoint_ts, oldest active read_ts) are dead weight —
            // the assumed-committed heuristic answers for them identically
            // (see `prune_committed_below` for the proof). Without this the
            // map is insert-only and leaks under sustained load. A txn
            // beginning concurrently draws read_ts ≥ oracle_ts ≥ bound, so
            // the active-set snapshot racing new begins is benign.
            //
            // DB-74: the oldest snapshot comes from the registry, so reads
            // outside a transaction count too. With only the active
            // transactions, an entry above a running statement's snapshot
            // was dropped, and cleanup then judged that version by its write
            // time and removed the one the statement reads (design section
            // 2, "Pruned committed-map entries";
            // `gc_after_checkpoint_keeps_statement_snapshot_version`). The
            // bound is one below the oldest snapshot: a statement snapshot is
            // the oracle peek, so a commit can draw exactly its timestamp,
            // which that statement may not see (see `gc::prune_key`).
            let low_water_mark = txn_mgr.horizon().low_water_mark();
            assert!(
                low_water_mark > crate::txn::Timestamp::ZERO,
                "the oracle starts at 1"
            );
            let bound = crate::txn::Timestamp(low_water_mark.0 - 1).min(checkpoint_ts);
            txn_mgr.prune_committed_below(bound);
        }

        Ok(())
    }

    /// Run garbage collection — remove old MVCC versions no longer visible.
    pub fn gc(&self) -> Result<GcStats> {
        let txn_mgr = self.txn_manager.as_ref().ok_or(Error::TxnNotSupported)?;
        let pass = self.gc_gate.read();

        // DB-63 bug 2: the horizon reads the oracle peek before the live
        // snapshots, so a snapshot taken between the two reads is at or above
        // the peek (the old order read the active list first).
        let horizon = txn_mgr.horizon();

        // Read before the pass: an abort after this read may have versions
        // the pass does not see, so it stays tracked.
        let aborted_snapshot = txn_mgr.aborted_txns();
        // DB-82: tombstones go only if no flush can run during the pass.
        let no_flush = self.checkpoint_gate.try_read();
        let view = gc::PruneView {
            txn_mgr,
            checkpoint_ts: txn_mgr.checkpoint_ts(),
            remove_tombstones: no_flush.is_some(),
        };
        let stats = gc::gc_collect(&*self.engine, &horizon, &view)?;
        drop(no_flush);
        drop(pass);

        // Step 2.D, folded into the pass (DB-74): the pass met every version
        // of every snapshotted aborted writer, so one with no version left is
        // forgotten.
        let safe_to_forget: std::collections::HashSet<TxnId> = aborted_snapshot
            .difference(&stats.not_committed_left)
            .copied()
            .collect();
        // Q-123: no checkpoint is between its engine flush and its list of
        // writers not known to have committed. A writer forgotten there would
        // be missing from the list while the flushed engine may still hold a
        // version the pass removed after the flush. Taken before `gc_gate`:
        // `commit_rows` holds this gate when its commit prune takes `gc_gate`.
        let _no_checkpoint = self.checkpoint_gate.read();
        // Exclusive: no prune is between its scan and its judgment.
        let _forget = self.gc_gate.write();
        txn_mgr.remove_aborted_txns(&safe_to_forget);

        Ok(stats)
    }

    /// Snapshot current GC state without running a collection. Cheap —
    /// no engine scan; just reads `TransactionManager` fields. Returns
    /// `Error::TxnNotSupported` for databases opened without a txn manager
    /// (i.e. `Database::new()` rather than `Database::open()`).
    pub fn gc_status(&self) -> Result<gc::GcStatus> {
        let txn_mgr = self.txn_manager.as_ref().ok_or(Error::TxnNotSupported)?;
        let active = txn_mgr.active_read_timestamps();
        let oldest_active_read_ts = active.iter().min().copied();
        let current_timestamp = txn_mgr.ts_oracle_peek();
        let low_water_mark = oldest_active_read_ts.unwrap_or(current_timestamp);
        Ok(gc::GcStatus {
            low_water_mark,
            oldest_active_read_ts,
            active_snapshot_count: active.len(),
            committed_txns_tracked: txn_mgr.committed_txns_len(),
            aborted_txns_tracked: txn_mgr.aborted_txns().len(),
            current_timestamp,
            write_set_overflows: txn_mgr.write_set_overflow_count(),
            commit_prune_failures: self
                .commit_prune_failures
                .load(idb_core::sync::Ordering::Relaxed),
            commit_prune_first_error: self.commit_prune_first_error.get().cloned(),
        })
    }

    pub fn begin_txn(&self, mode: TxnMode) -> Result<TxnId> {
        let txn_mgr = self.txn_manager.as_ref().ok_or(Error::TxnNotSupported)?;

        // Allocate ID atomically first (avoids race between peek and begin).
        let txn_id = txn_mgr.begin(mode, crate::wal::Lsn::INVALID)?;

        if mode == TxnMode::ReadWrite {
            // Write WAL Begin record with the actual assigned ID.
            let wal = self.wal.as_ref().ok_or(Error::TxnNotSupported)?;
            let mut record = LogRecord::begin(txn_id.0);
            let begin_lsn = wal.append(&mut record)?;
            // Update last_lsn so subsequent records chain correctly.
            txn_mgr.update_last_lsn(txn_id, begin_lsn)?;
        }

        Ok(txn_id)
    }

    /// Commit a transaction — assign commit_ts, make writes visible.
    ///
    /// NOTE (correctness, narrow window): `assign_commit_ts` atomically bumps
    /// the oracle, inserts into `committed_txns`, and removes the txn from
    /// `active_txns`. Between that point and `wal.sync_to(commit_lsn)` below,
    /// in-process readers can already see this txn as committed. On a crash
    /// in that window, the WAL doesn't have the Commit record so recovery
    /// marks the txn uncommitted — any reader that acted on the in-memory
    /// "ghost commit" gets a post-recovery inconsistency. In practice the
    /// window is microseconds and a real WAL-sync failure usually aborts the
    /// process anyway. Phase-13 fix: two-phase commit-marking that holds
    /// txns in a "preparing" state until WAL sync returns.
    pub fn commit_txn(&self, txn_id: TxnId) -> Result<()> {
        let txn_mgr = self.txn_manager.as_ref().ok_or(Error::TxnNotSupported)?;
        let prev_lsn = txn_mgr.last_lsn(txn_id)?;
        let is_read_write = txn_mgr.mode(txn_id)? == TxnMode::ReadWrite;

        // Validate at commit and assign commit_ts via the isolation policy
        // (SI: just assigns from the oracle; SSI would validate first).
        // Q-123: from the commit timestamp to the Commit record, no
        // checkpoint lists the writers (see `commit_record_gate`). A read-only
        // transaction has no versions and no Commit record. Held to the end
        // of the commit: order `commit_record_gate`, then `gc_gate` (the
        // commit prune); no holder of `gc_gate` waits for this gate.
        let _commit_record = is_read_write.then(|| self.commit_record_gate.read());
        let commit_ts = txn_mgr.policy().validate_commit(txn_id, txn_mgr)?;

        if is_read_write {
            // Group commit: append the Commit record, then wait for durability.
            // sync_to batches multiple threads' fsyncs into one.
            let wal = self.wal.as_ref().ok_or(Error::TxnNotSupported)?;
            let mut record = LogRecord::commit(txn_id.0, prev_lsn, commit_ts.0);
            // NOTE (Q-54): a failed append (partial write, rotation fsync) or
            // a failed log fsync is fatal inside the WAL, with its lock held
            // (see `Wal::sync_to`/`Wal::append`), so these calls return only
            // on success: `sync_to` returns after the record is durable.
            let commit_lsn = wal.append(&mut record)?;
            wal.sync_to(commit_lsn)?;
        }

        txn_mgr.lock_manager().release_all(txn_id);
        let write_set = txn_mgr.commit(txn_id)?;
        self.prune_write_set(txn_mgr, &write_set);
        Ok(())
    }

    /// Turn the commit-time prune on or off (DB-78, design section 4, trigger
    /// A). When on, each transaction records the keys it writes, and its
    /// commit or abort prunes them. Off by default.
    ///
    /// NOTE (DB-78): the design has the commit thread always prune. It is a
    /// switch, off by default in the library (owner decision 110): with it on
    /// `gc` finds less to remove, and existing tests assert exact `gc` counts
    /// after auto-commit writes (`tests/it/gc_test.rs` and others). The
    /// server turns it on for B+Tree presets (`idb-pgserver`, owner decision
    /// 111). The design's equivalence path (cleanup off, cleanup at commit)
    /// needs the switch either way. No-op without a transaction manager.
    pub fn set_commit_prune(&self, on: bool) {
        if let Some(txn_mgr) = &self.txn_manager {
            txn_mgr.set_commit_prune(on);
        }
    }

    /// Whether the commit-time prune is on; false without a transaction
    /// manager.
    pub fn commit_prune(&self) -> bool {
        self.txn_manager
            .as_ref()
            .is_some_and(|txn_mgr| txn_mgr.commit_prune())
    }

    /// The commit-time prune (DB-78): prune each key a finished transaction
    /// wrote, with the rule of `gc` (`gc::prune_key`).
    ///
    /// Called after the transaction left the active set and the registry, so
    /// its own snapshot no longer holds versions back, and after its log
    /// record is durable, so group commit does not wait on it. Its key locks
    /// are already released: a writer that writes a key meanwhile adds a newer
    /// version, which `prune_key` keeps (running) and which only makes it keep
    /// more (see its proof). Each key's writers are judged in one consistent
    /// read, the active mutex first (`gc::classify_writers`, Q-122), so a
    /// running writer is never judged committed.
    ///
    /// Locks: `gc_gate` shared (see the field), then per key the engine's own
    /// latches for the scan, then the transaction manager's sets for the
    /// judgment, then the engine for the deletes. No transaction-manager lock
    /// is held across engine I/O, and `begin` and `commit` never take the
    /// gate, so neither waits on a prune. The exclusive holder of the gate (the
    /// forget in `gc`) takes only the aborted set under it.
    ///
    /// Read committed: every statement snapshot is in the registry while it
    /// reads (`TxnEngine::read_view`), so the horizon holds it. A transaction
    /// that wrote nothing has an empty write set and takes no lock here.
    ///
    /// Errors (owner decision 112): the commit or abort is durable and
    /// visible before the prune runs, so a failed prune does not fail it. The
    /// failure is counted in `gc_status` (with the first error's text), and
    /// the keys it did not finish are left for `gc`; a partial prune removed
    /// only versions the rule found dead. The abort path prunes the aborted
    /// versions the same way, but does not forget the writer: only `gc`
    /// forgets, under the exclusive gate.
    fn prune_write_set(
        &self,
        txn_mgr: &crate::txn::TransactionManager,
        write_set: &crate::txn::WriteSet,
    ) {
        if write_set.is_empty() {
            return;
        }
        if let Err(error) = self.prune_keys(txn_mgr, write_set) {
            self.commit_prune_failures
                .fetch_add(1, idb_core::sync::Ordering::Relaxed);
            // Only the first text is kept: a later `set` finds it set.
            let _ = self.commit_prune_first_error.set(error.to_string());
        }
    }

    /// The loop of [`Self::prune_write_set`], stopping at the first error.
    fn prune_keys(
        &self,
        txn_mgr: &crate::txn::TransactionManager,
        write_set: &crate::txn::WriteSet,
    ) -> Result<()> {
        let _prune = self.gc_gate.read();
        // As in `gc`: the checkpoint mark is read before the writers are
        // judged, so a checkpoint in between leaves a lower mark, which judges
        // more versions running and keeps them (design section 2).
        let horizon = txn_mgr.horizon();
        // DB-82: tombstones go only if no flush can run during the prune.
        let no_flush = self.checkpoint_gate.try_read();
        let view = gc::PruneView {
            txn_mgr,
            checkpoint_ts: txn_mgr.checkpoint_ts(),
            remove_tombstones: no_flush.is_some(),
        };
        for user_key in write_set.keys() {
            gc::prune_key(&*self.engine, user_key, &horizon, &view)?;
        }
        Ok(())
    }

    /// Borrow the underlying engine `Arc` (used by callers that need to
    /// hand the same engine to a peer like `Catalog`). Cheap — caller
    /// clones the Arc.
    pub fn engine_arc(&self) -> &Arc<E> {
        &self.engine
    }

    /// Number of WAL fsync syscalls issued so far (0 if WAL-disabled).
    /// Group commit keeps this well below the commit count under
    /// concurrency; used by benchmarks/tests to observe batching.
    pub fn wal_fsync_count(&self) -> u64 {
        self.wal.as_ref().map(|w| w.fsync_count()).unwrap_or(0)
    }

    /// Construct a per-call `TxnEngine` handle bound to `txn_id`. Cheap —
    /// three `Arc` clones + the `TxnId`. All MVCC/locking ops route through
    /// this handle so the visibility/conflict logic lives in one place.
    pub fn txn_engine_handle(&self, txn_id: TxnId) -> Result<TxnEngine<E>> {
        let txn_mgr = self.txn_manager.as_ref().ok_or(Error::TxnNotSupported)?;
        let wal = self.wal.as_ref().ok_or(Error::TxnNotSupported)?;
        Ok(TxnEngine::new(
            self.engine.clone(),
            txn_mgr.clone(),
            wal.clone(),
            txn_id,
        ))
    }

    /// Read a value within a transaction using snapshot isolation (no locks).
    pub fn txn_get(&self, txn_id: TxnId, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let handle = self.txn_engine_handle(txn_id)?;
        handle.get(key)
    }

    /// Put a key-value pair within a transaction. Creates a new MVCC version.
    pub fn txn_put(&self, txn_id: TxnId, key: &[u8], value: &[u8]) -> Result<()> {
        let handle = self.txn_engine_handle(txn_id)?;
        handle.lock_for_write(key)?;
        handle.put(key, value)
    }

    /// Delete a key within a transaction. Writes a tombstone MVCC version.
    pub fn txn_delete(&self, txn_id: TxnId, key: &[u8]) -> Result<()> {
        let handle = self.txn_engine_handle(txn_id)?;
        handle.lock_for_write(key)?;
        handle.delete(key)
    }

    /// Abort a transaction — no undo needed under MVCC.
    pub fn txn_abort(&self, txn_id: TxnId) -> Result<()> {
        let txn_mgr = self.txn_manager.as_ref().ok_or(Error::TxnNotSupported)?;
        let prev_lsn = txn_mgr.last_lsn(txn_id)?;

        let wal = self.wal.as_ref().ok_or(Error::TxnNotSupported)?;
        let mut record = LogRecord::abort(txn_id.0, prev_lsn);
        let abort_lsn = wal.append(&mut record)?;
        wal.sync_to(abort_lsn)?;

        txn_mgr.lock_manager().release_all(txn_id);
        let write_set = txn_mgr.abort(txn_id)?;
        self.prune_write_set(txn_mgr, &write_set);
        Ok(())
    }
}

/// Q-56: the rows of one catalog statement are logged as ONE transaction
/// (Begin, one `TxnPut` or `TxnDelete` per row with the raw catalog key,
/// Commit), and written to the engine only after the commit is durable.
/// Recovery redoes the rows of committed transactions only, so a crash leaves
/// all of a statement or none. The commit is the statement's one log sync.
impl<E: StorageEngine> CatalogLog for Database<E> {
    fn commit_rows(&self, rows: Vec<CatalogRow>) -> Result<()> {
        assert!(!rows.is_empty(), "a catalog statement writes a row");
        let txn_mgr = self.txn_manager.as_ref().ok_or(Error::TxnNotSupported)?;
        let wal = self.wal.as_ref().ok_or(Error::TxnNotSupported)?;
        // A row the engine would refuse must never reach the log: recovery
        // would retry it and fail at every open (review finding 1).
        for (key, value) in &rows {
            let value_len = value.as_ref().map_or(0, Vec::len);
            self.engine.check_entry_size(key.len(), value_len)?;
        }
        // A checkpoint between two records would start recovery inside the
        // statement; one between the commit and the engine writes would skip
        // rows that no flush saw (review finding 2).
        let _gate = self.checkpoint_gate.read();
        let txn_id = self.begin_txn(TxnMode::ReadWrite)?;
        for (key, value) in &rows {
            let prev_lsn = txn_mgr.last_lsn(txn_id)?;
            let mut record = match value {
                Some(value) => {
                    LogRecord::txn_put(txn_id.0, prev_lsn, key.clone(), value.clone(), None)
                }
                None => LogRecord::txn_delete(txn_id.0, prev_lsn, key.clone(), None),
            };
            let lsn = match wal.append(&mut record) {
                Ok(lsn) => lsn,
                Err(error) => {
                    self.txn_abort(txn_id)?;
                    return Err(error);
                }
            };
            txn_mgr.update_last_lsn(txn_id, lsn)?;
        }
        self.commit_txn(txn_id)?;
        for (key, value) in &rows {
            match value {
                Some(value) => self.engine.put(key, value)?,
                None => self.engine.delete(key)?,
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// B-tree convenience constructor
// ---------------------------------------------------------------------------

impl Database<BTreeEngine> {
    /// Create a B-tree backed database.
    pub fn btree(bpm: BufferPoolManager) -> Result<Self> {
        Ok(Self::new(BTreeEngine::new(bpm)?))
    }
}

// ---------------------------------------------------------------------------
// LSM-tree convenience constructor
// ---------------------------------------------------------------------------

impl Database<LsmEngine> {
    /// Create an LSM-tree backed database.
    pub fn lsm(data_dir: &Path) -> Result<Self> {
        Ok(Self::new(LsmEngine::new(data_dir)?))
    }
}
