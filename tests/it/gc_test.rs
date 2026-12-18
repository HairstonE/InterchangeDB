//! Garbage collection tests for MVCC version reclamation.
//!
//! Verifies that GC correctly identifies and removes old versions while
//! preserving the newest committed version per key and respecting active
//! snapshot boundaries.

use tempfile::tempdir;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::database::Database;
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::storage::MemoryDiskManager;
use interchangedb::txn::TxnMode;
use interchangedb::wal::SyncMode;

fn setup() -> (Database<BTreeEngine>, tempfile::TempDir) {
    let dir = tempdir().unwrap();
    let dm = MemoryDiskManager::new();
    let bpm = BufferPoolManager::new(1000, dm);
    let engine = BTreeEngine::new(bpm).unwrap();
    let db = Database::open_with_sync_mode(dir.path(), engine, SyncMode::NoSync).unwrap();
    (db, dir)
}

#[test]
fn gc_single_version_kept() {
    // One key, one committed version. GC keeps it (it's the newest below WM).
    let (db, _dir) = setup();
    db.put(b"key", b"value").unwrap();

    let stats = db.gc().unwrap();
    assert_eq!(stats.versions_removed, 0);

    // Key still readable.
    assert_eq!(db.get(b"key").unwrap(), Some(b"value".to_vec()));
}

#[test]
fn gc_removes_old_versions() {
    // Write same key 5 times. GC should keep only the newest version.
    let (db, _dir) = setup();

    for i in 0..5 {
        let val = format!("v{}", i);
        db.put(b"key", val.as_bytes()).unwrap();
    }

    let stats = db.gc().unwrap();
    // 4 old versions removed, 1 kept (newest).
    assert_eq!(stats.versions_removed, 4, "Should remove 4 old versions");

    // Newest version still readable.
    assert_eq!(db.get(b"key").unwrap(), Some(b"v4".to_vec()));

    // Second GC run — nothing left to remove.
    let stats2 = db.gc().unwrap();
    assert_eq!(stats2.versions_removed, 0, "Second GC should be a no-op");
}

#[test]
fn gc_keeps_reader_version_and_newest() {
    // Start a long-running read txn, then write new versions.
    // GC keeps the version the reader reads and the newest version. The
    // version between them is read by no snapshot, so the interval rule
    // removes it (DB-74, owner decision 2026-12-18).
    let (db, _dir) = setup();

    db.put(b"key", b"v1").unwrap();

    // Long-running reader holds its snapshot.
    let reader = db.begin_txn(TxnMode::ReadOnly).unwrap();
    let _val = db.txn_get(reader, b"key").unwrap();

    // Write new versions after reader's snapshot.
    db.put(b"key", b"v2").unwrap();
    db.put(b"key", b"v3").unwrap();

    // GC: v1 is the reader's version, v3 the newest; v2 is removed.
    let stats = db.gc().unwrap();
    assert_eq!(
        stats.versions_removed, 1,
        "Only the version no snapshot reads (v2) is removed while the reader is active"
    );

    // Reader still sees v1.
    let val = db.txn_get(reader, b"key").unwrap();
    assert_eq!(val, Some(b"v1".to_vec()));

    db.commit_txn(reader).unwrap();

    // Now GC can clean up v1, the one old version left.
    let stats2 = db.gc().unwrap();
    assert_eq!(
        stats2.versions_removed, 1,
        "Should remove the reader's version after the reader commits"
    );

    // Latest version still visible.
    assert_eq!(db.get(b"key").unwrap(), Some(b"v3".to_vec()));
}

#[test]
fn gc_removes_aborted_versions() {
    // Write via txn and abort. GC should remove the aborted version.
    let (db, _dir) = setup();

    let txn = db.begin_txn(TxnMode::ReadWrite).unwrap();
    db.txn_put(txn, b"ghost", b"aborted_data").unwrap();
    db.txn_abort(txn).unwrap();

    // Version exists in engine but invisible.
    assert_eq!(db.get(b"ghost").unwrap(), None);

    let stats = db.gc().unwrap();
    assert_eq!(
        stats.versions_removed, 1,
        "Aborted version should be removed"
    );

    // Still not visible (was never visible).
    assert_eq!(db.get(b"ghost").unwrap(), None);
}

#[test]
fn gc_tombstone_cleanup() {
    // Write key, commit. Delete key, commit. GC — tombstone is the keeper.
    // Second GC with no older versions... tombstone stays (conservative).
    // This documents current behavior: full tombstone cleanup needs two passes
    // or lookahead.
    let (db, _dir) = setup();

    db.put(b"key", b"value").unwrap();
    db.delete(b"key").unwrap();

    // Key is deleted.
    assert_eq!(db.get(b"key").unwrap(), None);

    // First GC: removes the old value version, tombstone is the keeper.
    let stats = db.gc().unwrap();
    assert!(stats.versions_removed >= 1 || stats.tombstones_removed > 0);

    // Key still deleted.
    assert_eq!(db.get(b"key").unwrap(), None);
}

#[test]
fn gc_multiple_keys() {
    // Multiple keys, each with multiple versions. GC keeps newest per key.
    let (db, _dir) = setup();

    for i in 0..5 {
        for v in 0..3 {
            let key = format!("k{}", i);
            let val = format!("v{}_{}", i, v);
            db.put(key.as_bytes(), val.as_bytes()).unwrap();
        }
    }

    let stats = db.gc().unwrap();
    // 5 keys × 2 old versions each = 10 removed.
    assert_eq!(stats.versions_removed, 10);
    assert_eq!(stats.keys_processed, 5);

    // All keys still have their latest values.
    for i in 0..5 {
        let key = format!("k{}", i);
        let expected = format!("v{}_2", i);
        assert_eq!(db.get(key.as_bytes()).unwrap(), Some(expected.into_bytes()));
    }
}

#[test]
fn gc_idempotent() {
    // Run GC multiple times — second and subsequent runs are no-ops.
    let (db, _dir) = setup();

    for i in 0..10 {
        let val = format!("v{}", i);
        db.put(b"key", val.as_bytes()).unwrap();
    }

    let stats1 = db.gc().unwrap();
    assert_eq!(stats1.versions_removed, 9);

    let stats2 = db.gc().unwrap();
    assert_eq!(
        stats2.versions_removed, 0,
        "Second GC should remove nothing"
    );

    let stats3 = db.gc().unwrap();
    assert_eq!(stats3.versions_removed, 0, "Third GC should remove nothing");
}

#[test]
fn gc_does_not_corrupt_active_transaction() {
    // Begin a write txn, run GC, commit — data should be intact.
    let (db, _dir) = setup();

    db.put(b"existing", b"before").unwrap();

    let txn = db.begin_txn(TxnMode::ReadWrite).unwrap();
    db.txn_put(txn, b"new_key", b"new_val").unwrap();

    // GC while txn is active — should not touch txn's versions.
    let _stats = db.gc().unwrap();

    db.commit_txn(txn).unwrap();

    assert_eq!(db.get(b"new_key").unwrap(), Some(b"new_val".to_vec()));
    assert_eq!(db.get(b"existing").unwrap(), Some(b"before".to_vec()));
}

#[test]
fn gc_stats_accurate() {
    let (db, _dir) = setup();

    // 3 keys, 4 versions each = 12 total versions.
    for k in 0..3 {
        for v in 0..4 {
            let key = format!("key{}", k);
            let val = format!("val{}_{}", k, v);
            db.put(key.as_bytes(), val.as_bytes()).unwrap();
        }
    }

    let stats = db.gc().unwrap();
    assert_eq!(stats.keys_processed, 3);
    assert_eq!(stats.versions_removed, 9); // 3 keys × 3 old versions
    assert_eq!(stats.versions_scanned, 12); // 3 keys × 4 versions total
}

// ---- Q-26: gc_status() observability hook ----

#[test]
fn gc_status_no_active_txns_advances_to_current_ts() {
    let (db, _dir) = setup();
    db.put(b"k", b"v").unwrap();
    let s = db.gc_status().unwrap();
    assert!(s.oldest_active_read_ts.is_none());
    assert_eq!(s.active_snapshot_count, 0);
    // With no active txns, the watermark is the latest issued timestamp.
    assert_eq!(s.low_water_mark, s.current_timestamp);
}

#[test]
fn gc_status_active_snapshot_pins_watermark() {
    let (db, _dir) = setup();
    db.put(b"k", b"v1").unwrap();
    let t = db.begin_txn(TxnMode::ReadOnly).unwrap();
    db.put(b"k", b"v2").unwrap(); // bumps current_timestamp past T's read_ts

    let s = db.gc_status().unwrap();
    assert_eq!(s.active_snapshot_count, 1);
    let read_ts = s.oldest_active_read_ts.expect("active snapshot present");
    assert_eq!(s.low_water_mark, read_ts);
    assert!(
        s.current_timestamp > read_ts,
        "current_timestamp ({:?}) should be past the pinned read_ts ({:?}) — proves the watermark is held DOWN, not just bumped",
        s.current_timestamp,
        read_ts
    );

    db.commit_txn(t).unwrap();

    // After commit, no active txns; watermark catches up to current_timestamp.
    let s2 = db.gc_status().unwrap();
    assert_eq!(s2.active_snapshot_count, 0);
    assert_eq!(s2.low_water_mark, s2.current_timestamp);
}

#[test]
fn gc_status_multiple_snapshots_watermark_is_oldest() {
    let (db, _dir) = setup();
    db.put(b"k", b"v").unwrap();
    let t1 = db.begin_txn(TxnMode::ReadOnly).unwrap();
    db.put(b"k", b"v2").unwrap();
    let t2 = db.begin_txn(TxnMode::ReadOnly).unwrap();
    db.put(b"k", b"v3").unwrap();

    let s = db.gc_status().unwrap();
    assert_eq!(s.active_snapshot_count, 2);
    // The oldest active read_ts pins the watermark, not the newest.
    let pinned = s.oldest_active_read_ts.unwrap();
    assert_eq!(s.low_water_mark, pinned);

    // Committing the younger snapshot doesn't advance the watermark.
    db.commit_txn(t2).unwrap();
    let s_after_t2 = db.gc_status().unwrap();
    assert_eq!(s_after_t2.active_snapshot_count, 1);
    assert_eq!(
        s_after_t2.low_water_mark, pinned,
        "older snapshot still pinning"
    );

    // Committing the older snapshot lets the watermark advance.
    db.commit_txn(t1).unwrap();
    let s_after_t1 = db.gc_status().unwrap();
    assert_eq!(s_after_t1.active_snapshot_count, 0);
    assert!(s_after_t1.low_water_mark > pinned);
}

#[test]
fn gc_status_tracks_committed_metadata_size() {
    let (db, _dir) = setup();
    let initial = db.gc_status().unwrap().committed_txns_tracked;

    for _ in 0..5 {
        let t = db.begin_txn(TxnMode::ReadWrite).unwrap();
        db.txn_put(t, b"k", b"v").unwrap();
        db.commit_txn(t).unwrap();
    }

    let after = db.gc_status().unwrap().committed_txns_tracked;
    assert!(
        after > initial,
        "committed_txns_tracked should grow with committed txns (initial={}, after={})",
        initial,
        after
    );
}

#[test]
fn gc_status_without_txn_manager_returns_error() {
    use interchangedb::buffer::BufferPoolManager;
    use interchangedb::engines::btree::BTreeEngine;
    use interchangedb::storage::MemoryDiskManager;
    let dm = MemoryDiskManager::new();
    let bpm = BufferPoolManager::new(64, dm);
    let engine = BTreeEngine::new(bpm).unwrap();
    // Database::new — no txn manager.
    let db = Database::new(engine);
    assert!(matches!(
        db.gc_status(),
        Err(interchangedb::Error::TxnNotSupported)
    ));
}

// ---------------------------------------------------------------------------
// Q-39 GC leg: keeper selection must follow commit order, not begin order.
// ---------------------------------------------------------------------------

/// Q-39's GC leg: `gc_collect` scans a key's versions newest-first and keeps
/// the first committed one it sees as the "current" value — correct only if
/// the newest-first scan order matches commit order. Before the fix, version
/// keys were stamped with `begin_ts`, so a txn that began EARLIER but
/// committed LATER (because another txn grabbed the key's X-lock first) sorted
/// BEHIND the earlier committer and GC reclaimed the wrong (later-committed)
/// version as if it were stale. This drives exactly that inversion — `first`
/// begins first but locks/writes/commits second — and asserts GC keeps
/// `first`'s (the later-committed) value.
///
/// Needs `ReadCommitted`: under the default `SnapshotIsolation`,
/// first-committer-wins would abort `first`'s commit on this exact
/// inversion instead of letting both commit with the wrong keeper — that
/// abort is how SI structurally masks Q-39 (see Q-39).
#[test]
fn gc_keeper_follows_commit_order_not_begin_order() {
    use std::sync::Arc;

    use interchangedb::txn::isolation::ReadCommitted;

    let dir = tempdir().unwrap();
    let dm = MemoryDiskManager::new();
    let bpm = BufferPoolManager::new(1000, dm);
    let engine = BTreeEngine::new(bpm).unwrap();
    let db = Database::open_with_isolation_and_sync_mode(
        dir.path(),
        engine,
        Arc::new(ReadCommitted),
        SyncMode::NoSync,
    )
    .unwrap();

    let first = db.begin_txn(TxnMode::ReadWrite).unwrap();
    let second = db.begin_txn(TxnMode::ReadWrite).unwrap(); // begins after `first`.

    // `second` locks, writes, and commits FIRST — inverting begin order.
    db.txn_put(second, b"key", b"from_second").unwrap();
    db.commit_txn(second).unwrap();

    // `first` locks, writes, and commits SECOND — later in commit order
    // despite having begun first.
    db.txn_put(first, b"key", b"from_first").unwrap();
    db.commit_txn(first).unwrap();

    // No active txns remain, so the watermark covers both versions and GC
    // must pick exactly one keeper between them.
    let stats = db.gc().unwrap();
    assert_eq!(
        stats.versions_removed, 1,
        "exactly one stale version should be reclaimed"
    );

    // The keeper must be the LATER-COMMITTED value (`first`'s), not
    // whichever txn happened to begin first.
    assert_eq!(db.get(b"key").unwrap(), Some(b"from_first".to_vec()));
}
