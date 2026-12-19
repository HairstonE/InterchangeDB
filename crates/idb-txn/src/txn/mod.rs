//! Transaction management — lifecycle tracking for active transactions.
//!
//! The `TransactionManager` assigns unique transaction IDs, tracks active
//! transactions, and coordinates begin/commit/abort with the WAL.
//!
//! ## Design
//!
//! Each transaction gets a monotonically increasing `TxnId`. The manager
//! maintains a map of active transactions and their state. WAL integration
//! uses the existing `LogRecord` format which already supports `txn_id`,
//! `prev_lsn` chains, and Begin/Commit/Abort record types.
//!
//! ## Prev-LSN Chain
//!
//! Each WAL record for a transaction stores the LSN of the previous record
//! for that same transaction. This creates a backward chain used by abort
//! to walk and undo writes without scanning the entire WAL.
//!
//! ```text
//! Begin(txn=1, prev=INVALID) → Put(txn=1, prev=lsn0) → Put(txn=1, prev=lsn1) → Commit(txn=1, prev=lsn2)
//! ```

pub mod engine;
pub mod gc;
pub mod isolation;
pub mod lock_manager;
pub mod mvcc;
pub mod snapshot_registry;

use std::collections::HashMap;
use std::fmt;

use crate::common::{Error, Result};
use crate::txn::isolation::{IsolationPolicy, SnapshotIsolation};
use crate::wal::Lsn;
use idb_core::sync::{AtomicBool, AtomicU64, Ordering};
use idb_core::sync::{Mutex, RwLock};
pub use lock_manager::{LockManager, LockMode};
use snapshot_registry::{Horizon, SnapshotGuard, SnapshotRegistry};
use std::collections::HashSet;
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Timestamp — monotonic counter for MVCC version ordering
// ---------------------------------------------------------------------------

/// Monotonic timestamp for MVCC version ordering.
///
/// Assigned by `TimestampOracle`. Each transaction gets a `begin_ts` at start
/// and a `commit_ts` at commit. Visibility rules use these to determine which
/// versions a snapshot can see.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Timestamp(pub u64);

impl Timestamp {
    pub const INVALID: Timestamp = Timestamp(u64::MAX);
    pub const ZERO: Timestamp = Timestamp(0);

    pub fn new(value: u64) -> Self {
        Timestamp(value)
    }

    pub fn is_valid(&self) -> bool {
        *self != Self::INVALID
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if *self == Self::INVALID {
            write!(f, "Ts(INVALID)")
        } else {
            write!(f, "Ts({})", self.0)
        }
    }
}

// ---------------------------------------------------------------------------
// TimestampOracle — atomic monotonic timestamp generator
// ---------------------------------------------------------------------------

/// Assigns globally unique, monotonically increasing timestamps.
///
/// Thread-safe via atomic operations. Used by TransactionManager to assign
/// begin_ts and commit_ts to transactions.
pub struct TimestampOracle {
    next_ts: AtomicU64,
}

impl Default for TimestampOracle {
    fn default() -> Self {
        Self::new()
    }
}

impl TimestampOracle {
    pub fn new() -> Self {
        Self {
            next_ts: AtomicU64::new(1),
        }
    }

    /// Assign the next timestamp. Never returns the same value twice.
    pub fn next(&self) -> Timestamp {
        let ts = self.next_ts.fetch_add(1, Ordering::SeqCst);
        assert!(ts < u64::MAX, "timestamp overflow");
        Timestamp(ts)
    }

    /// Peek at the current value without consuming it.
    pub fn peek(&self) -> Timestamp {
        Timestamp(self.next_ts.load(Ordering::SeqCst))
    }
}

// ---------------------------------------------------------------------------
// Snapshot — frozen view of the database at transaction begin time
// ---------------------------------------------------------------------------

/// Captures what a transaction can see at the moment it begins.
///
/// A version is visible iff its writer is in `committed_txns` with a
/// `commit_ts <= read_ts` (or assumed-committed via the pre-checkpoint
/// heuristic). Standard SI: `committed_txns` is authoritative.
#[derive(Debug, Clone)]
pub struct Snapshot {
    /// Versions committed at or before this timestamp are candidates for visibility.
    pub read_ts: Timestamp,
}
// ---------------------------------------------------------------------------
// TxnId — newtype over u64, follows PageId/Lsn pattern
// ---------------------------------------------------------------------------

/// Transaction identifier — monotonically increasing, never reused.
///
/// `TxnId(0)` is reserved for auto-commit operations (no explicit transaction).
/// `INVALID` (u64::MAX) is the sentinel for "no transaction".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TxnId(pub u64);

impl TxnId {
    /// Sentinel value representing "no transaction" or uninitialized state.
    pub const INVALID: TxnId = TxnId(u64::MAX);

    /// Reserved ID for auto-commit operations (no explicit transaction).
    pub const AUTO_COMMIT: TxnId = TxnId(0);

    /// Create a new TxnId.
    #[inline]
    pub fn new(id: u64) -> Self {
        TxnId(id)
    }

    /// Check if this transaction ID is valid (not the sentinel value).
    #[inline]
    pub fn is_valid(&self) -> bool {
        *self != Self::INVALID
    }
}

impl fmt::Display for TxnId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if *self == Self::INVALID {
            write!(f, "Txn(INVALID)")
        } else {
            write!(f, "Txn({})", self.0)
        }
    }
}

// ---------------------------------------------------------------------------
// TxnState / TxnMode
// ---------------------------------------------------------------------------

/// Transaction lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxnState {
    /// Transaction is active and accepting operations.
    Active,
    /// Transaction has been committed — all writes are durable.
    Committed,
    /// Transaction has been aborted — all writes have been undone.
    Aborted,
}

/// Transaction access mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxnMode {
    /// Read-only — acquires only shared locks, never modifies data.
    ReadOnly,
    /// Read-write — can acquire exclusive locks and modify data.
    ReadWrite,
}

// ---------------------------------------------------------------------------
// Transaction
// ---------------------------------------------------------------------------

/// Per-transaction state tracked by the manager.
///
/// The `start_lsn` and `last_lsn` fields enable WAL-based undo: on abort,
/// walk backward from `last_lsn` via `prev_lsn` chains to undo each write.
pub struct Transaction {
    /// Unique transaction identifier.
    pub id: TxnId,
    /// Current lifecycle state.
    pub state: TxnState,
    /// Access mode (read-only vs read-write).
    pub mode: TxnMode,
    /// LSN of the Begin WAL record.
    pub start_lsn: Lsn,
    /// LSN of the most recent WAL record for this transaction.
    /// Updated after each append. Used as `prev_lsn` for the next record.
    pub last_lsn: Lsn,

    pub begin_ts: Timestamp,
    pub commit_ts: Option<Timestamp>,
    pub snapshot: Snapshot,
    /// The user keys this transaction wrote, for the commit-time prune.
    write_set: WriteSet,
}

/// Bound on the keys one transaction records for the commit-time prune
/// (design section 9, open list item 3). Keys written after the bound is
/// reached are left to `Database::gc` (the later sweep, design step 8).
pub const MAX_WRITE_SET_KEYS: usize = 1024;

/// The user keys a transaction wrote, in key order, at most
/// [`MAX_WRITE_SET_KEYS`] of them: the first distinct keys in write order
/// (design open list item 4, option a). `commit` and `abort` hand it to the
/// caller, which prunes these keys (DB-78, design section 4, trigger A).
///
/// NOTE (DB-78): the design records pairs of (engine id, user key), so the
/// prune can reach index engines (section 8). Every `TxnEngine` of a
/// `Database` wraps its one engine today, so only the user key is kept; the
/// engine id comes with the index engines (Q-57).
#[derive(Debug, Default)]
pub struct WriteSet {
    keys: std::collections::BTreeSet<Vec<u8>>,
    /// A key was dropped because the set was full.
    overflowed: bool,
}

impl WriteSet {
    /// The recorded keys, ascending.
    pub fn keys(&self) -> impl Iterator<Item = &Vec<u8>> {
        self.keys.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Record `user_key`. Returns true if this is the first key the bound
    /// dropped.
    fn record(&mut self, user_key: &[u8]) -> bool {
        if self.keys.contains(user_key) {
            return false;
        }
        if self.keys.len() == MAX_WRITE_SET_KEYS {
            let first_overflow = !self.overflowed;
            self.overflowed = true;
            return first_overflow;
        }
        assert!(self.keys.len() < MAX_WRITE_SET_KEYS);
        self.keys.insert(user_key.to_vec());
        false
    }
}

impl Transaction {
    /// Create a new active transaction.
    fn new(
        id: TxnId,
        mode: TxnMode,
        start_lsn: Lsn,
        begin_ts: Timestamp,
        snapshot: Snapshot,
    ) -> Self {
        Self {
            id,
            state: TxnState::Active,
            mode,
            start_lsn,
            last_lsn: start_lsn,
            begin_ts,
            commit_ts: None,
            snapshot,
            write_set: WriteSet::default(),
        }
    }
}

// ---------------------------------------------------------------------------
// TransactionManager
// ---------------------------------------------------------------------------

/// Maximum number of concurrent active transactions.
///
/// Bounded to prevent unbounded memory growth from leaked transactions.
const MAX_ACTIVE_TRANSACTIONS: usize = 65536;

/// Manages transaction lifecycle: begin, commit, abort.
///
/// All methods take `&self`. Internal state uses Mutex/RwLock for concurrency.
/// The lock manager and timestamp oracle are already thread-safe.
pub struct TransactionManager {
    /// Next transaction ID to assign. Starts at 1 (0 = auto-commit).
    next_txn_id: AtomicU64,
    /// All currently active (uncommitted, non-aborted) transactions.
    active_txns: Mutex<HashMap<TxnId, Transaction>>,
    /// Key-level lock manager for transaction isolation.
    lock_manager: LockManager,
    ts_oracle: TimestampOracle,
    /// Committed txns map: txn_id -> commit_ts. Readers frequent, writers rare.
    committed_txns: RwLock<HashMap<TxnId, Timestamp>>,
    /// Transactions known to be uncommitted (Begin but no Commit/Abort in WAL).
    uncommitted_txns: RwLock<HashSet<TxnId>>,
    /// Transactions known to have aborted in-memory. Distinct from
    /// `uncommitted_txns` (which is recovery-loaded "begun but unresolved").
    /// Without this, a recently-aborted txn whose `begin_ts <= checkpoint_ts`
    /// falls into the "assumed committed pre-checkpoint" branch of visibility
    /// → ghost commit.
    aborted_txns: RwLock<HashSet<TxnId>>,
    /// Watermark: versions written before this timestamp are assumed committed.
    checkpoint_ts: AtomicU64,
    /// The concurrency-control protocol (isolation level). Default: SI.
    policy: Arc<dyn IsolationPolicy>,
    /// Live snapshots, for cleanup (DB-63). Lock order: `active_txns`, then
    /// this registry's mutex.
    snapshots: SnapshotRegistry,
    /// Whether writes are recorded in the write set for the commit-time
    /// prune (DB-78). Off by default; see `Database::set_commit_prune`.
    commit_prune: AtomicBool,
    /// Transactions whose write set reached [`MAX_WRITE_SET_KEYS`] and
    /// dropped a key.
    write_set_overflows: AtomicU64,
}

impl Default for TransactionManager {
    fn default() -> Self {
        Self::new()
    }
}

impl TransactionManager {
    /// Create a new transaction manager at the default isolation level
    /// (Snapshot Isolation).
    pub fn new() -> Self {
        Self::with_policy(Arc::new(SnapshotIsolation))
    }

    /// Create a transaction manager running the given concurrency-control
    /// protocol (isolation level).
    pub fn with_policy(policy: Arc<dyn IsolationPolicy>) -> Self {
        Self {
            next_txn_id: AtomicU64::new(1),
            active_txns: Mutex::new(HashMap::new()),
            lock_manager: LockManager::new(),
            ts_oracle: TimestampOracle::new(),
            committed_txns: RwLock::new(HashMap::new()),
            uncommitted_txns: RwLock::new(HashSet::new()),
            aborted_txns: RwLock::new(HashSet::new()),
            checkpoint_ts: AtomicU64::new(Timestamp::ZERO.0),
            policy,
            snapshots: SnapshotRegistry::new(),
            commit_prune: AtomicBool::new(false),
            write_set_overflows: AtomicU64::new(0),
        }
    }

    /// Turn the recording of write sets for the commit-time prune on or off
    /// (DB-78). A transaction running when it changes records only the
    /// writes made while it was on; what it missed is left to `gc`.
    pub fn set_commit_prune(&self, on: bool) {
        self.commit_prune.store(on, Ordering::Relaxed);
    }

    /// Whether the commit-time prune is on.
    pub fn commit_prune(&self) -> bool {
        self.commit_prune.load(Ordering::Relaxed)
    }

    /// Record that `txn_id` wrote `user_key`, if the commit-time prune is on.
    /// Called by `TxnEngine::put` and `delete` after the version is written.
    pub fn record_write(&self, txn_id: TxnId, user_key: &[u8]) -> Result<()> {
        if !self.commit_prune() {
            return Ok(());
        }
        let mut active = self.active_txns.lock();
        let txn = active
            .get_mut(&txn_id)
            .ok_or(Error::TxnNotActive(txn_id.0))?;
        if txn.write_set.record(user_key) {
            self.write_set_overflows.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Transactions whose write set dropped keys at the bound, so that the
    /// commit-time prune left those keys to `gc`.
    pub fn write_set_overflow_count(&self) -> u64 {
        self.write_set_overflows.load(Ordering::Relaxed)
    }

    /// Access the lock manager (for Database to acquire/release locks).
    pub fn lock_manager(&self) -> &LockManager {
        &self.lock_manager
    }

    /// The concurrency-control protocol in force (isolation level).
    pub fn policy(&self) -> &dyn IsolationPolicy {
        self.policy.as_ref()
    }

    /// Draw a fresh timestamp from the shared oracle at WRITE time (Q-39
    /// option A). `put`/`delete` stamp the MVCC version key with this instead
    /// of the writer's `begin_ts`.
    ///
    /// Why this is sound: writes to the same key are serialized by the
    /// X-lock, held from acquire through commit-or-abort (`Database::
    /// commit_txn`/`txn_abort` release it). So whichever writer's `put`/
    /// `delete` call reaches this method first is guaranteed to commit (or
    /// abort) and release the lock before the next writer's call can reach
    /// it — draws on the single shared, monotonic oracle therefore land in
    /// the same relative order as commit order for every version of a given
    /// key. Begin_ts had no such guarantee (a txn can begin long before it
    /// gets around to writing/committing a given key), which is what let a
    /// later-committed write sort *before* an earlier-committed one in the
    /// version scan and be permanently shadowed.
    pub fn next_write_ts(&self) -> Timestamp {
        self.ts_oracle.next()
    }

    /// Begin a new transaction, returning its assigned ID.
    pub fn begin(&self, mode: TxnMode, start_lsn: Lsn) -> Result<TxnId> {
        let mut active = self.active_txns.lock();
        if active.len() >= MAX_ACTIVE_TRANSACTIONS {
            return Err(Error::TxnLimit(MAX_ACTIVE_TRANSACTIONS));
        }

        let id = TxnId::new(self.next_txn_id.fetch_add(1, Ordering::SeqCst));

        // Read committed too: a transaction is registered by its `begin_ts`
        // for its whole life (DB-63 owner decision 8).
        let begin_ts = self.snapshots.register(|| Ok(self.ts_oracle.next()))?;
        let snapshot = Snapshot { read_ts: begin_ts };

        let txn = Transaction::new(id, mode, start_lsn, begin_ts, snapshot);
        active.insert(id, txn);

        Ok(id)
    }

    /// Mark a transaction as committed and remove from active set. Returns
    /// the keys it wrote, for the commit-time prune (DB-78).
    pub fn commit(&self, txn_id: TxnId) -> Result<WriteSet> {
        let mut active = self.active_txns.lock();
        let txn = active
            .get_mut(&txn_id)
            .ok_or(Error::TxnNotActive(txn_id.0))?;
        txn.state = TxnState::Committed;
        self.snapshots.unregister(txn.begin_ts);
        let txn = active.remove(&txn_id).expect("found above");
        Ok(txn.write_set)
    }

    /// Mark a transaction as aborted and remove from active set.
    ///
    /// Inserts into `aborted_txns` while still holding the active-set lock so
    /// no concurrent `begin()` can produce a snapshot that sees this txn as
    /// "neither active nor aborted" (a window that would re-open the ghost
    /// commit race). Returns the keys it wrote, for the prune of its versions
    /// (DB-78).
    pub fn abort(&self, txn_id: TxnId) -> Result<WriteSet> {
        let mut active = self.active_txns.lock();
        let txn = active
            .get_mut(&txn_id)
            .ok_or(Error::TxnNotActive(txn_id.0))?;
        txn.state = TxnState::Aborted;
        self.snapshots.unregister(txn.begin_ts);
        self.aborted_txns.write().insert(txn_id);
        let txn = active.remove(&txn_id).expect("found above");
        Ok(txn.write_set)
    }

    /// Update the last LSN for a transaction after a WAL append.
    pub fn update_last_lsn(&self, txn_id: TxnId, lsn: Lsn) -> Result<()> {
        let mut active = self.active_txns.lock();
        let txn = active
            .get_mut(&txn_id)
            .ok_or(Error::TxnNotActive(txn_id.0))?;
        txn.last_lsn = lsn;
        Ok(())
    }

    /// Get the last LSN for a transaction (for prev_lsn chain).
    pub fn last_lsn(&self, txn_id: TxnId) -> Result<Lsn> {
        let active = self.active_txns.lock();
        let txn = active.get(&txn_id).ok_or(Error::TxnNotActive(txn_id.0))?;
        Ok(txn.last_lsn)
    }

    /// Get the mode of a transaction.
    pub fn mode(&self, txn_id: TxnId) -> Result<TxnMode> {
        let active = self.active_txns.lock();
        let txn = active.get(&txn_id).ok_or(Error::TxnNotActive(txn_id.0))?;
        Ok(txn.mode)
    }

    /// Get all active transaction IDs — used by checkpoint.
    pub fn active_txn_ids(&self) -> Vec<u64> {
        self.active_txns.lock().keys().map(|id| id.0).collect()
    }

    /// Number of currently active transactions.
    pub fn active_count(&self) -> usize {
        self.active_txns.lock().len()
    }

    /// Get all active snapshot read_ts values (for GC watermark computation).
    pub fn active_read_timestamps(&self) -> Vec<Timestamp> {
        self.active_txns
            .lock()
            .values()
            .map(|txn| txn.begin_ts)
            .collect()
    }

    /// What cleanup may not pass (DB-63): the oracle peek, sampled first,
    /// and every live snapshot.
    pub fn horizon(&self) -> Horizon {
        self.snapshots.horizon(|| self.ts_oracle.peek())
    }

    /// Register the snapshot of a read outside a transaction
    /// (`AUTO_COMMIT`), for as long as the returned guard lives (DB-63 bug 3).
    ///
    /// The active mutex is held as `begin` holds it: `assign_commit_ts` draws
    /// a commit timestamp and publishes it in the committed map under that
    /// mutex, so no statement snapshot falls between the two. The policy's
    /// auto-commit read view reads only the oracle and the checkpoint mark,
    /// so it takes no lock here.
    ///
    /// NOTE: design section 1 names only the registry mutex for a statement
    /// snapshot; section 3 relies on registration sharing the mutex that
    /// `assign_commit_ts` holds. Taking the active mutex here meets both.
    pub fn statement_snapshot(&self) -> Result<SnapshotGuard<'_>> {
        let _active = self.active_txns.lock();
        self.snapshots
            .register_guard(|| Ok(self.policy.read_view(TxnId::AUTO_COMMIT, self)?.read_ts))
    }

    /// Peek at the next transaction ID without consuming it.
    pub fn next_txn_id_peek(&self) -> u64 {
        self.next_txn_id.load(Ordering::SeqCst)
    }

    /// Get a transaction's snapshot (for MVCC reads). Returns a clone.
    pub fn snapshot(&self, txn_id: TxnId) -> Result<Snapshot> {
        let active = self.active_txns.lock();
        active
            .get(&txn_id)
            .map(|txn| txn.snapshot.clone())
            .ok_or(Error::TxnNotActive(txn_id.0))
    }

    /// Get a transaction's begin timestamp.
    pub fn begin_ts(&self, txn_id: TxnId) -> Result<Timestamp> {
        let active = self.active_txns.lock();
        active
            .get(&txn_id)
            .map(|txn| txn.begin_ts)
            .ok_or(Error::TxnNotActive(txn_id.0))
    }

    /// Access the committed transactions map (for visibility checks).
    /// Returns a clone — use for callers that need an owned snapshot they
    /// hold across engine iteration (GC purge, the scan iterator).
    pub fn committed_txns(&self) -> HashMap<TxnId, Timestamp> {
        self.committed_txns.read().clone()
    }

    /// Borrow the committed map without cloning. Single-shot hot paths
    /// (`mvcc_get`, the write-conflict check) hold this guard only for the
    /// brief duration of one lookup, so a read is O(1) regardless of how
    /// large the map has grown — rather than deep-cloning it every time.
    /// The guard blocks commits (which take the write lock) for just that
    /// lookup. Growth is bounded by `prune_committed_below`, called at
    /// checkpoint time (T16.1).
    pub fn committed_txns_read(
        &self,
    ) -> idb_core::sync::RwLockReadGuard<'_, HashMap<TxnId, Timestamp>> {
        self.committed_txns.read()
    }

    /// Number of tracked committed txns, without cloning the map.
    pub fn committed_txns_len(&self) -> usize {
        self.committed_txns.read().len()
    }

    /// Prune committed-txn entries with `commit_ts <= bound`. Returns the
    /// number pruned. Called at checkpoint time with
    /// `bound = min(checkpoint_ts, oldest_active_read_ts)` (T16.1: the map
    /// was insert-only, leaking under sustained load).
    ///
    /// # Why this is safe (and why that exact bound)
    ///
    /// A pruned writer T (commit_ts C ≤ bound) falls to `is_visible`'s
    /// assumed-committed heuristic, which answers with T's *begin* ts B in
    /// place of C (B < C, and B ≤ checkpoint_ts so the heuristic applies).
    /// The exact and heuristic answers can only differ for a reader whose
    /// `read_ts` lies in `[B, C)` — impossible, because every active reader
    /// has `read_ts ≥ oldest_active_read_ts ≥ bound ≥ C`, and every future
    /// reader draws a fresh, larger timestamp. The same argument covers
    /// first-committer-wins (`on_write`): an active writer's `begin_ts ≥
    /// bound ≥ C` means a pruned entry could never have produced a
    /// conflict. This also exactly matches post-recovery state: WAL
    /// truncation already drops pre-checkpoint Commit records, so a
    /// restart rebuilds precisely this pruned map — the heuristic exists
    /// for that case.
    pub fn prune_committed_below(&self, bound: Timestamp) -> usize {
        let mut committed = self.committed_txns.write();
        let before = committed.len();
        committed.retain(|_, commit_ts| *commit_ts > bound);
        before - committed.len()
    }

    /// Access the known-uncommitted transactions set (for visibility checks).
    pub fn uncommitted_txns(&self) -> HashSet<TxnId> {
        self.uncommitted_txns.read().clone()
    }

    /// Access the in-memory aborted-txn set (for visibility and GC).
    pub fn aborted_txns(&self) -> HashSet<TxnId> {
        self.aborted_txns.read().clone()
    }

    /// Every writer not known to have committed: the running transactions,
    /// the in-memory aborted ones, and the recovery-loaded unresolved ones.
    /// Used by MVCC visibility to override the "pre-checkpoint = assumed
    /// committed" heuristic. A committing writer is here and in the committed
    /// map at once; visibility checks the map first.
    ///
    /// DB-74: running writers are included. A running writer that wrote
    /// before the last checkpoint is not in the committed map and has a write
    /// timestamp at or below `checkpoint_ts`, so without it the heuristic
    /// judged its uncommitted version committed (a dirty read, and a lost
    /// value once cleanup removed the version below it).
    ///
    /// The active set is read first, under its mutex, and the other sets
    /// while it is held: `commit` and `abort` leave the active set under the
    /// same mutex, after `assign_commit_ts` published the commit or `abort`
    /// inserted the id into the aborted set. So every writer is in this set,
    /// or already in the committed map, or finished long enough ago that a
    /// checkpoint dropped its map entry. A caller reads this before the
    /// committed map: the lock order is the active mutex, then the map.
    pub fn known_not_committed(&self) -> HashSet<TxnId> {
        let active = self.active_txns.lock();
        let mut set = self.uncommitted_txns.read().clone();
        set.extend(self.aborted_txns.read().iter());
        set.extend(active.keys());
        set
    }

    /// Remove fully-cleaned aborted txn ids from the in-memory set. Caller
    /// is responsible for proving no versions remain in the engine (e.g., GC).
    pub fn remove_aborted_txns(&self, ids: &HashSet<TxnId>) {
        let mut set = self.aborted_txns.write();
        for id in ids {
            set.remove(id);
        }
    }

    /// Load uncommitted txn_ids from recovery.
    pub fn load_uncommitted_txns(&self, txns: HashSet<TxnId>) {
        *self.uncommitted_txns.write() = txns;
    }

    /// Advance the txn-id counter past `max_seen` so future `begin()` calls
    /// can never reuse an id that already appears in the engine. Recovery
    /// calls this with the highest txn_id seen across committed, aborted,
    /// and uncommitted transactions (and the persisted checkpoint mark).
    /// Reusing an id would let a fresh commit retroactively make leftover
    /// MVCC versions from a prior crash visible.
    pub fn advance_next_txn_id_past(&self, max_seen: u64) {
        let _ = self.next_txn_id.fetch_max(max_seen + 1, Ordering::SeqCst);
    }

    /// Assign a commit timestamp and record it. Called during commit.
    pub fn assign_commit_ts(&self, txn_id: TxnId) -> Result<Timestamp> {
        let mut active = self.active_txns.lock();
        let txn = active
            .get_mut(&txn_id)
            .ok_or(Error::TxnNotActive(txn_id.0))?;
        let commit_ts = self.ts_oracle.next();
        txn.commit_ts = Some(commit_ts);
        self.committed_txns.write().insert(txn_id, commit_ts);
        Ok(commit_ts)
    }

    /// Peek at the oracle's current timestamp (for auto-commit snapshots).
    pub fn ts_oracle_peek(&self) -> Timestamp {
        self.ts_oracle.peek()
    }

    /// Get the checkpoint watermark timestamp.
    pub fn checkpoint_ts(&self) -> Timestamp {
        Timestamp(self.checkpoint_ts.load(Ordering::Relaxed))
    }

    /// Update checkpoint watermark (called after successful checkpoint).
    pub fn set_checkpoint_ts(&self, ts: Timestamp) {
        self.checkpoint_ts.store(ts.0, Ordering::Relaxed);
    }

    /// Advance the oracle by one tick. Used during recovery to skip past
    /// persisted timestamps so new timestamps don't collide.
    pub fn advance_oracle(&self) {
        self.ts_oracle.next();
    }

    /// Seed the committed_txns map from recovery.
    /// Also advances the oracle past recovered timestamps.
    pub fn load_committed_txns(&self, recovered: HashMap<TxnId, Timestamp>) {
        let mut max_ts: u64 = 0;
        let mut max_txn_id: u64 = 0;
        for (&txn_id, &ts) in &recovered {
            if ts.0 > max_ts {
                max_ts = ts.0;
            }
            if txn_id.0 > max_txn_id {
                max_txn_id = txn_id.0;
            }
        }
        *self.committed_txns.write() = recovered;
        // Advance oracle past any recovered timestamp so new timestamps don't collide.
        while self.ts_oracle.peek().0 <= max_ts {
            self.ts_oracle.next();
        }
        // Advance txn_id counter past any recovered txn.
        // Use compare-and-swap to only raise it, never lower.
        let _ = self.next_txn_id.fetch_max(max_txn_id + 1, Ordering::SeqCst);
        // Set checkpoint watermark so pre-recovery versions are visible.
        self.checkpoint_ts.store(max_ts, Ordering::Relaxed);
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn txn_id_new_and_valid() {
        let id = TxnId::new(42);
        assert_eq!(id.0, 42);
        assert!(id.is_valid());
    }

    #[test]
    fn txn_id_invalid() {
        assert!(!TxnId::INVALID.is_valid());
        assert_eq!(TxnId::INVALID.0, u64::MAX);
    }

    #[test]
    fn txn_id_auto_commit() {
        assert_eq!(TxnId::AUTO_COMMIT.0, 0);
        assert!(TxnId::AUTO_COMMIT.is_valid());
    }

    #[test]
    fn txn_id_ordering() {
        assert!(TxnId::new(1) < TxnId::new(2));
        assert!(TxnId::new(5) > TxnId::new(3));
        assert_eq!(TxnId::new(7), TxnId::new(7));
    }

    #[test]
    fn txn_id_display() {
        assert_eq!(format!("{}", TxnId::new(42)), "Txn(42)");
        assert_eq!(format!("{}", TxnId::INVALID), "Txn(INVALID)");
    }

    #[test]
    fn txn_id_hash_and_eq() {
        use std::collections::HashSet;
        let mut set = HashSet::new();
        set.insert(TxnId::new(1));
        set.insert(TxnId::new(2));
        set.insert(TxnId::new(1));
        assert_eq!(set.len(), 2);
    }

    #[test]
    fn begin_assigns_unique_increasing_ids() {
        let mgr = TransactionManager::new();

        let id1 = mgr.begin(TxnMode::ReadWrite, Lsn::new(0)).unwrap();
        let id2 = mgr.begin(TxnMode::ReadWrite, Lsn::new(1)).unwrap();
        let id3 = mgr.begin(TxnMode::ReadOnly, Lsn::new(2)).unwrap();

        assert_eq!(id1, TxnId::new(1));
        assert_eq!(id2, TxnId::new(2));
        assert_eq!(id3, TxnId::new(3));
        assert!(id1 < id2);
        assert!(id2 < id3);
    }

    #[test]
    fn commit_removes_from_active_set() {
        let mgr = TransactionManager::new();

        let id = mgr.begin(TxnMode::ReadWrite, Lsn::new(0)).unwrap();
        assert_eq!(mgr.active_count(), 1);

        mgr.commit(id).unwrap();
        assert_eq!(mgr.active_count(), 0);
    }

    #[test]
    fn abort_removes_from_active_set() {
        let mgr = TransactionManager::new();

        let id = mgr.begin(TxnMode::ReadWrite, Lsn::new(0)).unwrap();
        assert_eq!(mgr.active_count(), 1);

        mgr.abort(id).unwrap();
        assert_eq!(mgr.active_count(), 0);
    }

    #[test]
    fn operations_after_commit_return_error() {
        let mgr = TransactionManager::new();

        let id = mgr.begin(TxnMode::ReadWrite, Lsn::new(0)).unwrap();
        mgr.commit(id).unwrap();

        // All operations on a committed txn should fail.
        assert!(mgr.commit(id).is_err());
        assert!(mgr.abort(id).is_err());
        assert!(mgr.update_last_lsn(id, Lsn::new(5)).is_err());
        assert!(mgr.last_lsn(id).is_err());
        assert!(mgr.mode(id).is_err());
    }

    #[test]
    fn operations_after_abort_return_error() {
        let mgr = TransactionManager::new();

        let id = mgr.begin(TxnMode::ReadWrite, Lsn::new(0)).unwrap();
        mgr.abort(id).unwrap();

        assert!(mgr.commit(id).is_err());
        assert!(mgr.abort(id).is_err());
        assert!(mgr.update_last_lsn(id, Lsn::new(5)).is_err());
    }

    #[test]
    fn multiple_concurrent_transactions() {
        let mgr = TransactionManager::new();

        let id1 = mgr.begin(TxnMode::ReadWrite, Lsn::new(0)).unwrap();
        let id2 = mgr.begin(TxnMode::ReadOnly, Lsn::new(1)).unwrap();
        let id3 = mgr.begin(TxnMode::ReadWrite, Lsn::new(2)).unwrap();

        assert_eq!(mgr.active_count(), 3);

        // Commit one, abort another — third still active.
        mgr.commit(id1).unwrap();
        assert_eq!(mgr.active_count(), 2);

        mgr.abort(id3).unwrap();
        assert_eq!(mgr.active_count(), 1);

        // id2 still active.
        assert_eq!(mgr.mode(id2).unwrap(), TxnMode::ReadOnly);
        assert_eq!(mgr.last_lsn(id2).unwrap(), Lsn::new(1));
    }

    #[test]
    fn active_txn_ids_for_checkpoint() {
        let mgr = TransactionManager::new();

        let id1 = mgr.begin(TxnMode::ReadWrite, Lsn::new(0)).unwrap();
        let _id2 = mgr.begin(TxnMode::ReadOnly, Lsn::new(1)).unwrap();
        let id3 = mgr.begin(TxnMode::ReadWrite, Lsn::new(2)).unwrap();

        mgr.commit(id1).unwrap();

        let mut active = mgr.active_txn_ids();
        active.sort();
        assert_eq!(active, vec![2, 3]);

        mgr.abort(id3).unwrap();
        let active = mgr.active_txn_ids();
        assert_eq!(active, vec![2]);
    }

    #[test]
    fn update_and_read_last_lsn() {
        let mgr = TransactionManager::new();

        let id = mgr.begin(TxnMode::ReadWrite, Lsn::new(10)).unwrap();
        assert_eq!(mgr.last_lsn(id).unwrap(), Lsn::new(10));

        mgr.update_last_lsn(id, Lsn::new(15)).unwrap();
        assert_eq!(mgr.last_lsn(id).unwrap(), Lsn::new(15));

        mgr.update_last_lsn(id, Lsn::new(22)).unwrap();
        assert_eq!(mgr.last_lsn(id).unwrap(), Lsn::new(22));
    }

    #[test]
    fn begin_respects_mode() {
        let mgr = TransactionManager::new();

        let rw = mgr.begin(TxnMode::ReadWrite, Lsn::new(0)).unwrap();
        let ro = mgr.begin(TxnMode::ReadOnly, Lsn::new(1)).unwrap();

        assert_eq!(mgr.mode(rw).unwrap(), TxnMode::ReadWrite);
        assert_eq!(mgr.mode(ro).unwrap(), TxnMode::ReadOnly);
    }

    fn write_set_keys(write_set: &WriteSet) -> Vec<Vec<u8>> {
        write_set.keys().cloned().collect()
    }

    /// DB-78: with the commit-time prune off, nothing is recorded, so a
    /// commit or abort hands back an empty write set and prunes nothing.
    #[test]
    fn write_set_is_empty_while_commit_prune_is_off() {
        let mgr = TransactionManager::new();
        let id = mgr.begin(TxnMode::ReadWrite, Lsn::new(0)).unwrap();
        mgr.record_write(id, b"k").unwrap();
        assert!(mgr.commit(id).unwrap().is_empty());
    }

    /// DB-78: a write set holds each key once, in key order, and `commit`
    /// and `abort` both hand it back. Recording for a finished transaction
    /// is an error, not a silent drop.
    #[test]
    fn write_set_records_each_key_once() {
        let mgr = TransactionManager::new();
        mgr.set_commit_prune(true);
        let id = mgr.begin(TxnMode::ReadWrite, Lsn::new(0)).unwrap();
        for key in [&b"b"[..], b"a", b"b"] {
            mgr.record_write(id, key).unwrap();
        }
        assert_eq!(
            write_set_keys(&mgr.commit(id).unwrap()),
            vec![b"a".to_vec(), b"b".to_vec()]
        );
        assert!(mgr.record_write(id, b"c").is_err());

        let id = mgr.begin(TxnMode::ReadWrite, Lsn::new(1)).unwrap();
        mgr.record_write(id, b"x").unwrap();
        assert_eq!(write_set_keys(&mgr.abort(id).unwrap()), vec![b"x".to_vec()]);
    }

    /// DB-78: the bound keeps the first `MAX_WRITE_SET_KEYS` distinct keys in
    /// write order. A key already held is not a new key at the bound. The
    /// overflow counts once per transaction, at its first dropped key.
    #[test]
    fn write_set_is_bounded_and_counts_overflowing_transactions() {
        let mgr = TransactionManager::new();
        mgr.set_commit_prune(true);
        let key = |index: usize| format!("k{index:05}").into_bytes();
        let id = mgr.begin(TxnMode::ReadWrite, Lsn::new(0)).unwrap();
        // Descending, so the first keys written are not the smallest.
        for index in (0..MAX_WRITE_SET_KEYS).rev() {
            mgr.record_write(id, &key(index + 10)).unwrap();
        }
        mgr.record_write(id, &key(10)).unwrap();
        assert_eq!(mgr.write_set_overflow_count(), 0, "a key already held");
        mgr.record_write(id, &key(1)).unwrap();
        assert_eq!(mgr.write_set_overflow_count(), 1, "the first dropped key");
        mgr.record_write(id, &key(2)).unwrap();
        assert_eq!(mgr.write_set_overflow_count(), 1, "once per transaction");

        let write_set = mgr.commit(id).unwrap();
        let expected: Vec<Vec<u8>> = (10..MAX_WRITE_SET_KEYS + 10).map(key).collect();
        assert_eq!(write_set_keys(&write_set), expected);

        let id = mgr.begin(TxnMode::ReadWrite, Lsn::new(1)).unwrap();
        for index in 0..=MAX_WRITE_SET_KEYS {
            mgr.record_write(id, &key(index)).unwrap();
        }
        assert_eq!(mgr.abort(id).unwrap().keys().count(), MAX_WRITE_SET_KEYS);
        assert_eq!(mgr.write_set_overflow_count(), 2);
    }

    #[test]
    fn unknown_txn_id_returns_error() {
        let mgr = TransactionManager::new();
        assert!(mgr.last_lsn(TxnId::new(999)).is_err());
        assert!(mgr.mode(TxnId::new(999)).is_err());
    }
}
