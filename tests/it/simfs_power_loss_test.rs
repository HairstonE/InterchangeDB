//! T-3a, verification path 5 (crash recovery): power loss
//! on the write-ahead log, modelled by `SimFs`, an in-memory file system that
//! keeps a durable and a volatile copy of every file and every directory
//! entry. Only `fsync` (`sync_data` / `sync_all`) and directory fsync move
//! data from volatile to durable; `SimFs::crash` throws the rest away.
//!
//! ## Method
//!
//! The database is a B-tree on a memory disk manager, so the WAL on the
//! `SimFs` is the only durable state: after a crash the reopened engine is
//! empty and recovery must rebuild every key from the log. The `LOCK` file
//! stays on the real file system in a temporary directory.
//!
//! Each case runs `k` single-put committed transactions, crashes, drops the
//! database, reopens on the same `SimFs`, and reads every key back.

use std::path::{Path, PathBuf};
use std::time::Instant;

use tempfile::tempdir;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::common::fs::{FileSystem, SimFs};
use interchangedb::database::Database;
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::storage::MemoryDiskManager;
use interchangedb::wal::segment::list_segments_in;
use interchangedb::wal::SyncMode;

/// Crash points swept by the main test: crash after 0, 1, ..., N-1 commits.
const CRASH_POINTS: u64 = 200;
const SEEDS: [u64; 3] = [1, 7, 0xDEAD_BEEF];

fn key_for(i: u64) -> Vec<u8> {
    format!("key-{i:08}").into_bytes()
}

fn value_for(i: u64, len: usize) -> Vec<u8> {
    vec![(i % 251) as u8; len]
}

fn open(fs: &SimFs, lock_dir: &Path, sync_mode: SyncMode) -> Database<BTreeEngine> {
    open_at(fs, Path::new("/db"), lock_dir, sync_mode)
}

fn open_at(
    fs: &SimFs,
    data_dir: &Path,
    lock_dir: &Path,
    sync_mode: SyncMode,
) -> Database<BTreeEngine> {
    let bpm = BufferPoolManager::new(256, MemoryDiskManager::new());
    let engine = BTreeEngine::new(bpm).unwrap();
    Database::open_in(
        std::sync::Arc::new(fs.clone()),
        data_dir,
        lock_dir,
        engine,
        sync_mode,
    )
    .unwrap()
}

/// How a case ends the first run.
#[derive(Clone, Copy, Debug)]
enum Crash {
    Strict,
    Seeded(u64),
}

fn power_loss(fs: &SimFs, crash: Crash) {
    match crash {
        Crash::Strict => fs.crash(),
        Crash::Seeded(seed) => fs.crash_seeded(seed),
    }
}

/// Commit keys `0..count` one transaction each, crash, reopen, and return
/// the reopened database.
fn commit_crash_reopen(
    count: u64,
    value_len: usize,
    sync_mode: SyncMode,
    crash: Crash,
    lock_dir: &Path,
) -> Database<BTreeEngine> {
    let fs = SimFs::new();
    let db = open(&fs, lock_dir, sync_mode);
    for i in 0..count {
        db.put(&key_for(i), &value_for(i, value_len)).unwrap();
    }
    power_loss(&fs, crash);
    drop(db);
    open(&fs, lock_dir, sync_mode)
}

/// Covers: every commit the database acknowledged under `SyncMode::Durable`
/// survives power loss, and nothing that was never written appears.
/// How: for each crash point k, k commits, then `crash()` (strict) or
/// `crash_seeded(seed)` for three seeds, reopen, read back all k keys with
/// their exact values, and check that the next keys are absent. A log write
/// that skipped its fsync, or a segment entry that skipped its directory
/// fsync, shows up as a missing key at some k.
#[test]
fn acknowledged_commits_survive_power_loss() {
    let lock_dir = tempdir().unwrap();
    let started = Instant::now();
    let mut cycles = 0u64;
    let crashes = std::iter::once(Crash::Strict).chain(SEEDS.map(Crash::Seeded));
    for crash in crashes {
        for k in 0..CRASH_POINTS {
            let db = commit_crash_reopen(k, 16, SyncMode::Durable, crash, lock_dir.path());
            for i in 0..k {
                assert_eq!(
                    db.get(&key_for(i)).unwrap(),
                    Some(value_for(i, 16)),
                    "acknowledged key {i} lost: {k} commits, {crash:?}"
                );
            }
            for i in k..k + 3 {
                assert_eq!(db.get(&key_for(i)).unwrap(), None, "phantom key {i}, k={k}");
            }
            cycles += 1;
        }
    }
    let seconds = started.elapsed().as_secs_f64();
    eprintln!(
        "simfs: {cycles} crash-reopen cycles in {seconds:.2}s = {:.0} per second",
        cycles as f64 / seconds
    );
}

/// Covers: the fake really drops data. Under `SyncMode::NoSync` no fsync of
/// any kind happens, so a strict crash must leave a database that opens and
/// holds a prefix of the commits; here the prefix is empty, and at least one
/// crash point must have lost data (otherwise `crash` is a no-op).
/// How: same loop as above, asserting prefix-ness instead of equality.
/// Then the torn-tail case: 10 durable commits, a reopen under `NoSync`, 20
/// more commits that are only flushed, and `crash_seeded` for many seeds. A
/// seeded prefix of the unsynced bytes survives, possibly cutting a record in
/// half; the reopen must cut the torn tail and hold exactly a prefix of the
/// 30 commits, at least the 10 durable ones.
#[test]
fn unsynced_tail_is_lost_under_nosync() {
    let lock_dir = tempdir().unwrap();
    let mut lost_something = false;
    for k in 0..CRASH_POINTS {
        let db = commit_crash_reopen(k, 16, SyncMode::NoSync, Crash::Strict, lock_dir.path());
        let present = present_prefix(&db, k);
        lost_something |= present < k;
    }
    assert!(
        lost_something,
        "strict crash never dropped an unsynced commit"
    );

    let segment = Path::new("/db/wal/00000000.wal");
    let mut lengths = Vec::new();
    let mut torn_seeds = Vec::new();
    for seed in 0..64 {
        let fs = SimFs::new();
        let db = open(&fs, lock_dir.path(), SyncMode::Durable);
        for i in 0..10 {
            db.put(&key_for(i), &value_for(i, 16)).unwrap();
        }
        drop(db);
        let db = open(&fs, lock_dir.path(), SyncMode::NoSync);
        // The segment length after every commit: each is a record boundary.
        let mut boundaries = vec![fs.file_len(segment).unwrap()];
        for i in 10..30 {
            db.put(&key_for(i), &value_for(i, 16)).unwrap();
            boundaries.push(fs.file_len(segment).unwrap());
        }
        fs.crash_seeded(seed);
        // A length off every boundary is a partial record on disk, before
        // the reopen cuts it.
        if !boundaries.contains(&fs.file_len(segment).unwrap()) {
            torn_seeds.push(seed);
        }
        drop(db);
        let db = open(&fs, lock_dir.path(), SyncMode::Durable);
        let present = present_prefix(&db, 30);
        assert!(present >= 10, "seed {seed}: a durable commit was lost");
        lengths.push(present);
    }
    eprintln!("simfs: torn-tail prefix lengths over 64 seeds: {lengths:?}");
    assert!(lengths.iter().any(|&n| n < 30), "no seed dropped any tail");
    assert!(lengths.iter().any(|&n| n > 10), "no seed kept any tail");
    eprintln!("simfs: seeds that left a partial record: {torn_seeds:?}");
    assert!(!torn_seeds.is_empty(), "no seed left a partial record");
}

/// Count the keys `0..limit` that are present, asserting they are a prefix
/// (no key present after a missing one) and that nothing past `limit` exists.
fn present_prefix(db: &Database<BTreeEngine>, limit: u64) -> u64 {
    let mut present = 0;
    while present < limit && db.get(&key_for(present)).unwrap().is_some() {
        present += 1;
    }
    for i in present..limit + 3 {
        assert_eq!(db.get(&key_for(i)).unwrap(), None, "key {i} after a gap");
    }
    present
}

/// Covers: WAL segment rotation under power loss. Each rotation fsyncs the
/// old segment and creates the next file plus a directory fsync; a crash
/// after several rotations must still give back every acknowledged commit.
/// How: segments are 16 MiB and not configurable from a `Database`, so the
/// test writes about 3.5 KB values (near the B-tree's per-entry limit), 10,000
/// commits (about 35 MB), checks that at least three segment files exist,
/// crashes, reopens, and reads every key and value back.
#[test]
fn segment_rotation_survives_power_loss() {
    const COMMITS: u64 = 10_000;
    const VALUE_LEN: usize = 3_500;
    let lock_dir = tempdir().unwrap();
    let fs = SimFs::new();
    let db = open(&fs, lock_dir.path(), SyncMode::Durable);
    for i in 0..COMMITS {
        db.put(&key_for(i), &value_for(i, VALUE_LEN)).unwrap();
    }
    let wal_dir: PathBuf = Path::new("/db/wal").to_path_buf();
    let segments = list_segments_in(&fs as &dyn FileSystem, &wal_dir)
        .unwrap()
        .len();
    assert!(
        segments >= 3,
        "expected at least 2 rotations, saw {segments} segments"
    );
    fs.crash();
    drop(db);
    let db = open(&fs, lock_dir.path(), SyncMode::Durable);
    for i in 0..COMMITS {
        assert_eq!(
            db.get(&key_for(i)).unwrap(),
            Some(value_for(i, VALUE_LEN)),
            "acknowledged key {i} lost across {segments} segments"
        );
    }
}

/// Covers: the data directory's place in the tree. A relative path is taken
/// under "/", and a nested path needs its parents durable first, as a real
/// system has them: the WAL syncs the directories from the data directory's
/// parent down, never the ones above.
/// How: for "/db", the relative "db", and "/tenant/db" (with "/tenant"
/// created and made durable beforehand), commit 20 keys, crash, reopen at the
/// same path, and read every key back.
#[test]
fn data_directory_layouts_survive_power_loss() {
    let lock_dir = tempdir().unwrap();
    for data_dir in ["/db", "db", "/tenant/db"] {
        let fs = SimFs::new();
        fs.create_dir_all(Path::new("/tenant")).unwrap();
        fs.sync_directory(Path::new("/")).unwrap();
        let data_dir = Path::new(data_dir);
        let db = open_at(&fs, data_dir, lock_dir.path(), SyncMode::Durable);
        for i in 0..20 {
            db.put(&key_for(i), &value_for(i, 16)).unwrap();
        }
        fs.crash();
        drop(db);
        let db = open_at(&fs, data_dir, lock_dir.path(), SyncMode::Durable);
        for i in 0..20 {
            assert_eq!(
                db.get(&key_for(i)).unwrap(),
                Some(value_for(i, 16)),
                "key {i} lost at data dir {data_dir:?}"
            );
        }
    }
}
