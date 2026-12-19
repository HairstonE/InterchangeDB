//! Crash recovery — replays WAL records into the storage engine.
//!
//! Three-phase recovery with MVCC awareness:
//! 1. Analysis: scan forward, classify transactions (committed vs aborted vs uncommitted).
//! 2. Redo: replay committed txn operations and auto-commit operations.
//! 3. Under MVCC, uncommitted versions are NOT undone — they stay in the engine
//!    but are invisible (their txn_id never appears in committed_txns).
//!    GC in Phase 7 physically removes them.
//!
//! Recovery is idempotent — replaying the same WAL twice produces the
//! same engine state.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use crate::common::Result;
use crate::storage::StorageEngine;
use crate::wal::{LogPayload, LogRecord, Lsn, WalReader};

/// Statistics from a recovery run.
#[derive(Debug, Clone)]
pub struct RecoveryStats {
    /// Total records scanned (including skipped types).
    pub records_scanned: u64,
    /// Records actually replayed into the engine.
    pub records_redone: u64,
    /// Number of committed transactions found.
    pub txns_committed: u64,
    /// Wall-clock duration of recovery.
    pub duration: std::time::Duration,
    /// Committed transactions map: txn_id -> commit_ts.
    /// Passed to TransactionManager for MVCC visibility checks.
    pub committed_txns: HashMap<u64, u64>,
    /// Oracle timestamp from the last checkpoint record.
    /// Used to restore the oracle on reopen so timestamps don't collide.
    pub checkpoint_oracle_ts: u64,
    /// Transactions not known to have committed: every writer with a record
    /// after the checkpoint or listed in it, and no Commit record after it.
    /// Aborted writers are among them. Their versions must stay invisible.
    pub uncommitted_txns: HashSet<u64>,
    /// Highest txn_id observed during recovery — across all post-checkpoint
    /// records and the persisted `next_txn_id` from the last Checkpoint.
    /// The transaction manager must advance its counter past this value so
    /// new transactions never reuse an id that could collide with an
    /// existing MVCC version (committed, aborted, or uncommitted).
    pub max_txn_id: u64,
}

/// Replay WAL records into the engine, starting from `last_checkpoint_lsn`.
///
/// Returns recovery stats including the committed_txns map needed by MVCC.
pub fn recover<E: StorageEngine>(
    reader: &WalReader,
    engine: &E,
    last_checkpoint_lsn: Lsn,
) -> Result<RecoveryStats> {
    let start = Instant::now();

    let start_lsn = if last_checkpoint_lsn.is_valid() {
        last_checkpoint_lsn
    } else {
        Lsn::new(0)
    };

    let records: Vec<LogRecord> = reader.scan_forward(start_lsn).collect::<Result<Vec<_>>>()?;

    let records_scanned = records.len() as u64;

    // Phase 1: Analysis — who committed, who aborted, last checkpoint
    // oracle_ts, and the txn-id high-water mark recorded at that checkpoint.
    let (committed_map, checkpoint_unresolved, checkpoint_oracle_ts, checkpoint_max_txn_id) =
        analyze_transactions(&records);

    // Phase 2: Redo — replay committed operations.
    let committed_set: HashSet<u64> = committed_map.keys().copied().collect();
    let records_redone = redo_committed(engine, &records, &committed_set)?;

    // Phase 3: Identify the transactions not known to have committed. Their
    // versions are in the engine but must be invisible.
    //
    // Q-123 and Q-73: a version whose writer is in no set and whose write
    // timestamp is at or below the checkpoint mark is judged committed (the
    // pre-checkpoint heuristic, `mvcc::is_visible`). Writers whose records
    // all precede the checkpoint are not seen here, so the checkpoint record
    // lists every writer not known to have committed then
    // (`Database::checkpoint`): they stay unresolved unless a Commit record
    // follows the checkpoint. An aborted writer stays unresolved too: before
    // Q-73 the aborted ids were filtered out here, and the heuristic then
    // judged an aborted writer's pre-checkpoint version committed.
    // Also track the highest txn_id seen so the txn manager can advance
    // past it on reopen (prevents id reuse → wrong-visibility bugs).
    let mut seen_txns: HashSet<u64> = HashSet::new();
    let mut max_txn_id_records: u64 = 0;
    for record in &records {
        if record.txn_id != 0 {
            seen_txns.insert(record.txn_id);
            if record.txn_id > max_txn_id_records {
                max_txn_id_records = record.txn_id;
            }
        }
    }
    let uncommitted_txns: HashSet<u64> = seen_txns
        .into_iter()
        .chain(checkpoint_unresolved)
        .filter(|id| !committed_set.contains(id))
        .collect();

    let max_txn_id = max_txn_id_records.max(checkpoint_max_txn_id);

    Ok(RecoveryStats {
        records_scanned,
        records_redone,
        txns_committed: committed_map.len() as u64,
        duration: start.elapsed(),
        committed_txns: committed_map,
        checkpoint_oracle_ts,
        uncommitted_txns,
        max_txn_id,
    })
}

/// Phase 1: Forward scan to classify transactions.
/// Returns:
/// - committed: txn_id -> commit_ts
/// - the writers the last Checkpoint record lists as not committed
/// - last checkpoint's oracle_ts (0 if no checkpoint)
/// - txn-id high-water mark seeded by the last Checkpoint record
///   (covers ids whose original records were truncated by that checkpoint)
fn analyze_transactions(records: &[LogRecord]) -> (HashMap<u64, u64>, HashSet<u64>, u64, u64) {
    let mut committed = HashMap::new();
    let mut checkpoint_unresolved = HashSet::new();
    let mut checkpoint_oracle_ts: u64 = 0;
    let mut checkpoint_max_txn_id: u64 = 0;

    for record in records {
        match &record.payload {
            LogPayload::Commit { commit_ts } => {
                committed.insert(record.txn_id, *commit_ts);
            }
            LogPayload::Checkpoint {
                oracle_ts,
                next_txn_id,
                active_txn_ids,
            } => {
                checkpoint_oracle_ts = *oracle_ts;
                // Ids are never reused: every listed writer is below the
                // next id (0 in records older than that field).
                assert!(
                    *next_txn_id == 0 || active_txn_ids.iter().all(|id| id < next_txn_id),
                    "a checkpoint lists a transaction id at or above its next id"
                );
                checkpoint_unresolved = active_txn_ids.iter().copied().collect();
                // The persisted next_txn_id is the authoritative high-water
                // mark; active_txn_ids is included as a defensive fallback
                // for older checkpoint records that lack next_txn_id (read
                // back as 0 via backward-compat decode).
                let from_active = active_txn_ids.iter().copied().max().unwrap_or(0);
                let from_next = next_txn_id.saturating_sub(1);
                let candidate = from_active.max(from_next);
                if candidate > checkpoint_max_txn_id {
                    checkpoint_max_txn_id = candidate;
                }
            }
            _ => {}
        }
    }

    (
        committed,
        checkpoint_unresolved,
        checkpoint_oracle_ts,
        checkpoint_max_txn_id,
    )
}

/// Phase 2: Replay committed transaction writes and auto-commit operations.
fn redo_committed<E: StorageEngine>(
    engine: &E,
    records: &[LogRecord],
    committed: &HashSet<u64>,
) -> Result<u64> {
    let mut redone: u64 = 0;

    for record in records {
        match &record.payload {
            // Auto-commit put (legacy format, txn_id == 0).
            LogPayload::Put { key, value } => {
                engine.put(key, value)?;
                redone += 1;
            }
            // Auto-commit delete (legacy format, txn_id == 0).
            LogPayload::Delete { key } => {
                engine.delete(key)?;
                redone += 1;
            }
            // Transactional put (MVCC-encoded key+value) — redo only if committed.
            LogPayload::TxnPut { key, value, .. } => {
                if committed.contains(&record.txn_id) {
                    engine.put(key, value)?;
                    redone += 1;
                }
            }
            // Transactional delete — redo only if committed.
            LogPayload::TxnDelete { key, .. } => {
                if committed.contains(&record.txn_id) {
                    engine.delete(key)?;
                    redone += 1;
                }
            }
            _ => {}
        }
    }

    Ok(redone)
}
