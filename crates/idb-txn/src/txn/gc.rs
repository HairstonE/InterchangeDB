//! Garbage collection for MVCC versions (DB-74, design
//! `docs/plan-version-cleanup.md`, sections 2 and 3).
//!
//! [`prune_key`] removes the versions of one user key that no live or future
//! snapshot can read, by the interval rule: one version is kept per live
//! snapshot, plus the newest committed version. [`gc_collect`] walks the
//! engine once and prunes each user key in turn, so the memory it holds is the
//! version chain of one key, not the database.
//!
//! Tombstones are removed only at or below the last checkpoint (DB-82, design
//! step 5); see [`prune_key`].

use std::collections::HashSet;

use crate::common::Result;
use crate::storage::StorageEngine;
use crate::txn::mvcc::{
    decode_mvcc_key, decode_mvcc_value, encode_mvcc_key_end, encode_mvcc_key_start, MvccValue,
};
use crate::txn::snapshot_registry::Horizon;
use crate::txn::{Timestamp, TransactionManager, TxnId};

/// A chain longer than this is corruption or a runaway writer, not a loop to
/// run (design section 9).
pub const MAX_VERSIONS_PER_KEY: usize = 100_000;

/// Statistics from a garbage collection run.
#[derive(Debug, Clone, Default)]
pub struct GcStats {
    /// Total MVCC versions scanned.
    pub versions_scanned: u64,
    /// Versions physically removed.
    pub versions_removed: u64,
    /// Tombstones physically removed.
    pub tombstones_removed: u64,
    /// Distinct user keys processed.
    pub keys_processed: u64,
    /// Writers known not to have committed (aborted or recovered unresolved)
    /// that still have versions after the run: their tombstones above the
    /// last checkpoint, which stay. Any other such writer has no version left.
    pub not_committed_left: HashSet<TxnId>,
}

/// What [`prune_key`] did to one user key.
#[derive(Debug, Clone, Default)]
pub struct PruneStats {
    /// Versions of the key found by the scan.
    pub versions_scanned: u64,
    /// Versions deleted, tombstones included.
    pub versions_removed: u64,
    /// Tombstones among the versions deleted.
    pub tombstones_removed: u64,
    /// Writers known not to have committed whose versions stay (tombstones).
    pub not_committed_left: Vec<TxnId>,
}

/// What [`prune_key`] reads besides the engine and the horizon. No set is
/// copied: each prune locks the transaction manager's sets once, for the
/// lookups of one key.
pub struct PruneView<'a> {
    pub txn_mgr: &'a TransactionManager,
    /// The pre-checkpoint heuristic mark, as in `mvcc::is_visible`. Also the
    /// bound of tombstone removal.
    pub checkpoint_ts: Timestamp,
    /// The caller holds what keeps every engine flush out of this prune
    /// (`Database`'s checkpoint gate, shared), so a crash image holds all of
    /// the prune's deletes up to some point, in order. Tombstones are removed
    /// only then.
    pub remove_tombstones: bool,
}

/// Observability snapshot of current GC state, without running a collection.
///
/// All fields are read from the `TransactionManager` at one instant — there
/// is no engine scan, so the call is cheap (O(active txns) + a couple of
/// hashmap sizes). Useful for monitoring and the Phase 16 perf harness.
#[derive(Debug, Clone)]
pub struct GcStatus {
    /// Current watermark — the timestamp below which versions can be
    /// reclaimed. Equal to the oldest active snapshot's read_ts, or to
    /// the latest issued timestamp if no transactions are active.
    pub low_water_mark: Timestamp,
    /// Oldest active snapshot's read_ts (pinning the watermark).
    /// `None` when no active transactions exist.
    pub oldest_active_read_ts: Option<Timestamp>,
    /// Number of currently active transactions. Each active snapshot
    /// blocks GC of versions below its read_ts.
    pub active_snapshot_count: usize,
    /// Number of committed-txn metadata entries currently retained for
    /// visibility checks.
    pub committed_txns_tracked: usize,
    /// Number of aborted-txn ids currently retained for skip-on-read.
    /// Entries are forgotten once their versions are fully GC'd.
    pub aborted_txns_tracked: usize,
    /// Latest timestamp issued by the oracle. The watermark would
    /// advance to this if every active transaction committed or aborted.
    pub current_timestamp: Timestamp,
    /// Transactions whose write set reached its bound, so the commit-time
    /// prune left some of their keys to `gc` (DB-78).
    pub write_set_overflows: u64,
    /// Commit-time prunes that failed after their commit or abort was
    /// durable; their keys are left for `gc` (DB-78, owner decision 112).
    pub commit_prune_failures: u64,
    /// The text of the first such failure, for diagnosis.
    pub commit_prune_first_error: Option<String>,
}

/// Run garbage collection on the engine: one pass over the engine, and
/// [`prune_key`] on each user key it finds (design section 3). Entries that do
/// not decode as MVCC keys are skipped.
///
/// The pass does not collect the engine. It steps over every version, but
/// holds only the user key it is on; `prune_key` holds that key's chain.
pub fn gc_collect<E: StorageEngine>(
    engine: &E,
    horizon: &Horizon,
    view: &PruneView<'_>,
) -> Result<GcStats> {
    let mut stats = GcStats::default();
    let mut current_user_key: Option<Vec<u8>> = None;
    for entry in engine.scan(..) {
        let (encoded_key, _) = entry?;
        let Ok((user_key, _)) = decode_mvcc_key(&encoded_key) else {
            continue;
        };
        if current_user_key.as_ref() == Some(&user_key) {
            continue;
        }
        let pruned = prune_key(engine, &user_key, horizon, view)?;
        stats.keys_processed += 1;
        stats.versions_scanned += pruned.versions_scanned;
        stats.versions_removed += pruned.versions_removed;
        stats.tombstones_removed += pruned.tombstones_removed;
        stats.not_committed_left.extend(pruned.not_committed_left);
        current_user_key = Some(user_key);
    }
    Ok(stats)
}

/// One version of the chain under prune, newest first.
struct ChainVersion {
    encoded_key: Vec<u8>,
    write_ts: Timestamp,
    txn_id: TxnId,
    tombstone: bool,
}

/// How the prune sees one version's writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Writer {
    Committed(Timestamp),
    NotCommitted,
    /// Not known to have committed or aborted: kept, and skipped by the rule.
    Running,
}

/// Remove the versions of `user_key` that no live or future snapshot can read
/// (design section 2, the interval rule judged by commit time). Deletes run
/// oldest first. Tombstones stay.
///
/// # The rule
///
/// Committed versions are ordered by commit timestamp `c`. Let `c_newer` be
/// the commit timestamp of the next newer committed version of the key (none
/// for the newest). A committed version `V` stays if and only if
///
/// 1. `V` is the newest committed version, or `c_newer >= horizon.peek`, or
/// 2. some live snapshot `s` has `c_V <= s <= c_newer`.
///
/// # Why it never removes a version a snapshot can read
///
/// A snapshot `s` reads a key's newest version visible to it. Visible means
/// committed with `c <= s` in the committed map the reader looked at.
///
/// - Every commit with `c < s` is in that map. `assign_commit_ts` draws `c`
///   and publishes it under the active mutex, and a snapshot is drawn under
///   the same mutex (`begin`, `statement_snapshot`), so the commit finished
///   before the snapshot was drawn.
/// - A commit with `c == s` may or may not be in it. A statement snapshot is
///   the oracle peek, which a later commit can draw. The reader then sees
///   that version only if the commit published before the reader read the
///   map. (A transaction snapshot is a drawn timestamp, so no commit equals
///   it.)
/// - A commit with `c > s` is never visible.
///
/// So `s` reads either the version with `c == s` or the newest version with
/// `c < s`. The first has `c_V == s <= c_newer`. The second has
/// `c_newer >= s`, because a newer version with `c < s` would be newer than
/// it. Both satisfy clause 2. The upper bound must be `<=`, not `<`: with
/// `<`, the version below a commit at exactly `s` is removed while `s` may
/// still read it. The lower bound must be `<=`: the version at exactly `s`
/// may be the one `s` reads.
///
/// Snapshots drawn after the horizon have `s >= peek` (the order rule of
/// `snapshot_registry`). The same two cases put `s` in `[c_V, c_newer]`, so
/// `c_newer >= peek`: clause 1.
///
/// A version whose writer is not yet in the committed map is kept, and the
/// rule skips it. If it commits later, skipping it only raised the `c_newer`
/// of the version below it, which keeps more. Versions whose map entry was
/// dropped at a checkpoint use `c = write_ts`; the checkpoint drops only
/// entries below every live snapshot (`Database::checkpoint`), so every
/// snapshot judges them the same way (design section 2, "Pruned
/// committed-map entries").
///
/// # Tombstones (DB-82, design section 2, "Tombstones", step 5)
///
/// A tombstone goes only if the view allows it (no engine flush runs during
/// this prune) and it was written before the last checkpoint. Then:
///
/// - a tombstone of a writer known not to have committed goes; no snapshot
///   ever reads it;
/// - a committed tombstone goes only if every older version of the key goes
///   in this prune, and either the rule above finds it dead (a newer
///   committed version exists) or it is the newest committed version and its
///   commit is below every snapshot, live or future (`c < low-water mark`).
///   Every snapshot then read "deleted" before, and reads nothing after. A
///   transaction's first-committer-wins check gives the same answer, as its
///   `begin_ts` is above `c`.
///
/// Why a crash cannot bring an older version back. After a crash, the engine
/// holds its own image and redo puts back the committed versions logged after
/// the last checkpoint. (1) Redo: a version's records precede in the log the
/// records of every newer version of its key, because the writer holds the
/// key lock from its write until its commit or abort is durable. So a redo
/// that puts back an older committed version also puts back the tombstone
/// above it. (2) The engine image: the deletes run oldest first, the
/// tombstone last, and no flush runs between them (`remove_tombstones`). An
/// image is the engine at one point of its sequence of writes (the B+Tree
/// page journal holds the tree at the last flush; the LSM persists whole
/// memtables, in order), so an image without the tombstone lacks every older
/// version removed before it. Versions removed by an earlier prune were gone
/// before this prune scanned.
///
/// NOTE (DB-82): the design gives the checkpoint bound as what keeps redo
/// from putting an older version back behind a removed tombstone. By (1)
/// redo cannot do that with or without the bound, and its ablation fails no
/// crash case (`tests/it/gc_tombstone_crash_test.rs`); what the crash sweep
/// does need is (2), the delete order. The bound is kept, as the design and
/// owner decision 3 state it.
pub fn prune_key<E: StorageEngine>(
    engine: &E,
    user_key: &[u8],
    horizon: &Horizon,
    view: &PruneView<'_>,
) -> Result<PruneStats> {
    let chain = scan_chain(engine, user_key)?;
    let writers = classify_writers(&chain, view);
    assert_eq!(writers.len(), chain.len());

    let mut stats = PruneStats {
        versions_scanned: chain.len() as u64,
        ..PruneStats::default()
    };
    let mut remove: Vec<bool> = Vec::with_capacity(chain.len());
    // Commit timestamp of the next newer committed version; none above the
    // newest.
    let mut newer_commit_ts: Option<Timestamp> = None;
    for (version, writer) in chain.iter().zip(&writers) {
        let dead = match *writer {
            Writer::Running => false,
            Writer::NotCommitted => true,
            Writer::Committed(commit_ts) => {
                // Within one key, key order is commit order (the writer
                // holds the key lock from write to commit; two versions of
                // one writer share a commit timestamp).
                assert!(
                    newer_commit_ts.is_none_or(|newer| commit_ts <= newer),
                    "versions of one key out of commit order"
                );
                let dead = if version.tombstone && newer_commit_ts.is_none() {
                    commit_ts < horizon.low_water_mark()
                } else {
                    !needed(horizon, commit_ts, newer_commit_ts)
                };
                newer_commit_ts = Some(commit_ts);
                dead
            }
        };
        // NOTE (DB-82): the design says "at or below `checkpoint_ts`". That
        // mark is the oracle peek at the checkpoint, which the next write can
        // draw, so `<=` also takes a tombstone written just after the
        // checkpoint. `<` is "written before the last checkpoint".
        let tombstone_may_go = view.remove_tombstones && version.write_ts < view.checkpoint_ts;
        remove.push(dead && (!version.tombstone || tombstone_may_go));
    }

    // A committed tombstone stays while an older version stays.
    let mut older_all_removed = true;
    for ((version, writer), remove) in chain.iter().zip(&writers).zip(&mut remove).rev() {
        if version.tombstone && matches!(writer, Writer::Committed(_)) {
            *remove &= older_all_removed;
        }
        older_all_removed &= *remove;
    }

    // Oldest first, so a tombstone is deleted after the versions below it.
    for ((version, writer), remove) in chain.iter().zip(&writers).zip(&remove).rev() {
        if !*remove {
            if version.tombstone && *writer == Writer::NotCommitted {
                stats.not_committed_left.push(version.txn_id);
            }
            continue;
        }
        engine.delete(&version.encoded_key)?;
        stats.versions_removed += 1;
        stats.tombstones_removed += u64::from(version.tombstone);
    }
    assert!(stats.versions_removed <= stats.versions_scanned);
    assert!(stats.tombstones_removed <= stats.versions_removed);
    Ok(stats)
}

/// The interval rule for one committed version; see [`prune_key`].
fn needed(horizon: &Horizon, commit_ts: Timestamp, newer_commit_ts: Option<Timestamp>) -> bool {
    let Some(newer_commit_ts) = newer_commit_ts else {
        return true;
    };
    assert!(commit_ts <= newer_commit_ts);
    if newer_commit_ts >= horizon.peek {
        return true;
    }
    // The first live snapshot at or after `commit_ts` (the list is sorted).
    let first = horizon
        .live
        .partition_point(|snapshot| *snapshot < commit_ts);
    horizon
        .live
        .get(first)
        .is_some_and(|snapshot| *snapshot <= newer_commit_ts)
}

/// Every version of `user_key`, newest first, without the values.
fn scan_chain<E: StorageEngine>(engine: &E, user_key: &[u8]) -> Result<Vec<ChainVersion>> {
    let range = encode_mvcc_key_start(user_key)..=encode_mvcc_key_end(user_key);
    let mut chain = Vec::new();
    for entry in engine.scan(range) {
        let (encoded_key, encoded_value) = entry?;
        let (found_key, write_ts) = decode_mvcc_key(&encoded_key)?;
        assert_eq!(found_key, user_key, "a key range holds one user key");
        let (txn_id, tombstone) = match decode_mvcc_value(&encoded_value)? {
            MvccValue::Value { txn_id, .. } => (txn_id, false),
            MvccValue::Tombstone { txn_id } => (txn_id, true),
        };
        chain.push(ChainVersion {
            encoded_key,
            write_ts,
            txn_id,
            tombstone,
        });
        assert!(
            chain.len() <= MAX_VERSIONS_PER_KEY,
            "more than {MAX_VERSIONS_PER_KEY} versions of one key"
        );
    }
    Ok(chain)
}

/// Each version's writer, judged at one instant: under the active mutex, with
/// the committed map, the aborted set and the unresolved set read while it is
/// held (the order `assign_commit_ts` and `abort` use: the active mutex
/// first). A writer moves between these sets only under the active mutex, so
/// each writer is in exactly one state here:
///
/// - in the committed map: committed (a committing writer is also still
///   active; the map decides, as in `mvcc::is_visible`);
/// - active: running. Kept, and skipped by the rule (DB-74 gate review:
///   the pre-checkpoint heuristic judged a running writer that wrote before
///   the checkpoint committed, and the rule then removed the committed
///   version below it, which is the visible version again if the writer
///   aborts);
/// - aborted or recovered unresolved: not committed;
/// - none of these: the writer finished and a checkpoint dropped its map
///   entry (`prune_committed_below`), so it committed at or before
///   `checkpoint_ts`, and `c = write_ts` (the heuristic). A finished writer
///   that is not in the map with a write after `checkpoint_ts` is not
///   expected; it is kept.
fn classify_writers(chain: &[ChainVersion], view: &PruneView<'_>) -> Vec<Writer> {
    let txn_mgr = view.txn_mgr;
    let active = txn_mgr.active_txns.lock();
    let committed = txn_mgr.committed_txns.read();
    let aborted = txn_mgr.aborted_txns.read();
    let unresolved = txn_mgr.uncommitted_txns.read();
    chain
        .iter()
        .map(|version| {
            if let Some(commit_ts) = committed.get(&version.txn_id) {
                return Writer::Committed(*commit_ts);
            }
            if let Some(writer) = active.get(&version.txn_id) {
                // Txn ids are never reused: the version is this writer's.
                assert!(
                    writer.begin_ts < version.write_ts,
                    "a running writer's version is written after its begin"
                );
                return Writer::Running;
            }
            if aborted.contains(&version.txn_id) || unresolved.contains(&version.txn_id) {
                return Writer::NotCommitted;
            }
            if version.write_ts <= view.checkpoint_ts {
                Writer::Committed(version.write_ts)
            } else {
                Writer::Running
            }
        })
        .collect()
}
