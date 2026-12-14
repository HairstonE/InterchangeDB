//! Q-64, verification path 5 (crash recovery): the write-ahead rule.
//!
//! A transactional put appends its log record to the WAL's in-process buffer
//! and then writes the version into the storage engine. With a tiny LSM
//! memtable the engine flushes that version to an SSTable at once, while the
//! log record is still only in the buffer. If the process then dies,
//! recovery sees no record of the transaction, so it may hand the same
//! transaction id to a new transaction. When that one commits, the old
//! uncommitted version would look committed.
//!
//! ## Method
//!
//! The parent re-executes this test binary to run the child function
//! (`--exact ... --ignored`), passing the data directory in
//! `Q64_CHILD_DIR`. The child opens a file-backed LSM database (memtable
//! limit 512 bytes, `SyncMode::Durable`), begins a transaction, puts `x`
//! with a 2 KB value (so the memtable flushes inside the put), and calls
//! `std::process::abort()` without committing. The WAL buffer holds well
//! under its 8 KB capacity, so no log byte has reached the OS.
//!
//! The parent asserts SIGABRT and that an `.sst` file exists (otherwise the
//! scenario did not happen and the test proves nothing), reopens, commits a
//! transaction on an unrelated key, and asserts `x` is absent.
//!
//! The child is `#[ignore]` and returns at once unless `Q64_CHILD_DIR` is
//! set, so the nightly `--ignored` run does not abort.

use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Command;

use tempfile::tempdir;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::database::Database;
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::engines::lsm::LsmEngine;
use interchangedb::storage::JournaledDiskManager;
use interchangedb::txn::TxnMode;

const DIR_VAR: &str = "Q64_CHILD_DIR";
const CHILD_RETURNED: i32 = 77;
const SIGABRT: i32 = 6;
const MEMTABLE_BYTES: usize = 512;
const VALUE_BYTES: usize = 2048;
/// B+Tree variant: 8 frames of 4 KB against about 200 KB of rows, so dirty
/// leaves are evicted (written to the data file) during the transaction.
const POOL_FRAMES: usize = 8;
const BTREE_ROWS: u32 = 200;
const BTREE_VALUE_BYTES: usize = 1024;
const COMMIT_VAR: &str = "Q64_CHILD_COMMIT";

fn open(dir: &Path) -> Database<LsmEngine> {
    let engine = LsmEngine::with_memtable_size(&dir.join("lsm"), MEMTABLE_BYTES).unwrap();
    Database::open(dir, engine).unwrap()
}

#[test]
#[ignore = "child of q64_ parent tests; runs only with Q64_CHILD_DIR set"]
fn child_q64_lsm_uncommitted_put() {
    let Some(dir) = std::env::var_os(DIR_VAR) else {
        return;
    };
    let db = open(Path::new(&dir));
    let t = db.begin_txn(TxnMode::ReadWrite).unwrap();
    db.txn_put(t, b"x", &vec![b'u'; VALUE_BYTES]).unwrap();
    std::process::abort();
}

/// Parent side: run one child function, assert it died by SIGABRT.
fn run_child_expect_abort(child: &str, dir: &Path, commit: bool) {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            &format!("page_journal_wal_rule_test::{child}"),
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(DIR_VAR, dir);
    if commit {
        command.env(COMMIT_VAR, "1");
    }
    let status = command.status().unwrap();
    assert_ne!(status.code(), Some(CHILD_RETURNED), "child survived");
    assert_eq!(
        status.signal(),
        Some(SIGABRT),
        "expected SIGABRT: {status:?}"
    );
}

fn sst_count(dir: &Path) -> usize {
    std::fs::read_dir(dir.join("lsm").join("sst"))
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("sst"))
                .count()
        })
        .unwrap_or(0)
}

#[test]
#[ignore = "Q-64: confirmed bug, fix pending"]
fn q64_uncommitted_version_flushed_before_its_log_record_is_not_visible_after_a_crash() {
    let dir = tempdir().unwrap();
    run_child_expect_abort("child_q64_lsm_uncommitted_put", dir.path(), false);
    assert!(
        sst_count(dir.path()) >= 1,
        "no SSTable exists before the reopen: the memtable never flushed, so the scenario did not happen"
    );

    let db = open(dir.path());
    let t = db.begin_txn(TxnMode::ReadWrite).unwrap();
    db.txn_put(t, b"other", b"1").unwrap();
    db.commit_txn(t).unwrap();

    assert_eq!(db.get(b"other").unwrap().as_deref(), Some(&b"1"[..]));
    let leaked_len = db.get(b"x").unwrap().map(|value| value.len());
    assert_eq!(
        leaked_len, None,
        "Q-64: an uncommitted version, flushed before its log record, became visible"
    );
}

fn open_btree(dir: &Path) -> Database<BTreeEngine> {
    let disk = JournaledDiskManager::open_or_create(dir.join("data.db")).unwrap();
    let engine = BTreeEngine::new(BufferPoolManager::new(POOL_FRAMES, disk)).unwrap();
    Database::open(dir, engine).unwrap()
}

fn btree_key(i: u32) -> Vec<u8> {
    format!("row{i:05}").into_bytes()
}

/// Child: write `BTREE_ROWS` large rows in one transaction through a small
/// pool, commit only when `Q64_CHILD_COMMIT` is set, then abort.
#[test]
#[ignore = "child of q64_ parent tests; runs only with Q64_CHILD_DIR set"]
fn child_q64_btree_rows() {
    let Some(dir) = std::env::var_os(DIR_VAR) else {
        return;
    };
    let db = open_btree(Path::new(&dir));
    let t = db.begin_txn(TxnMode::ReadWrite).unwrap();
    for i in 0..BTREE_ROWS {
        db.txn_put(t, &btree_key(i), &vec![b'u'; BTREE_VALUE_BYTES])
            .unwrap();
    }
    if std::env::var_os(COMMIT_VAR).is_some() {
        db.commit_txn(t).unwrap();
    }
    std::process::abort();
}

/// Rows visible after reopen and one unrelated commit.
fn btree_visible_rows_after_crash(dir: &Path) -> usize {
    let db = open_btree(dir);
    let t = db.begin_txn(TxnMode::ReadWrite).unwrap();
    db.txn_put(t, b"other", b"1").unwrap();
    db.commit_txn(t).unwrap();
    (0..BTREE_ROWS)
        .filter(|&i| db.get(&btree_key(i)).unwrap().is_some())
        .count()
}

/// Path 5. B+Tree twin of the LSM test: eviction, not a memtable flush, is
/// the way a version reaches the data file before its log record is durable.
#[test]
fn q64_btree_uncommitted_version_evicted_before_its_log_record_is_not_visible_after_a_crash() {
    let dir = tempdir().unwrap();
    run_child_expect_abort("child_q64_btree_rows", dir.path(), false);
    let data_bytes = std::fs::metadata(dir.path().join("data.db.journal"))
        .unwrap()
        .len();
    assert!(
        data_bytes > 4096,
        "journal holds {data_bytes} bytes: no page was evicted, so the scenario did not happen"
    );
    assert_eq!(
        btree_visible_rows_after_crash(dir.path()),
        0,
        "Q-64: uncommitted B+Tree rows became visible after the crash"
    );
}

/// Control: the same workload committed before the kill is fully readable.
#[test]
fn q64_btree_control_committed_rows_are_visible_after_a_crash() {
    let dir = tempdir().unwrap();
    run_child_expect_abort("child_q64_btree_rows", dir.path(), true);
    assert_eq!(
        btree_visible_rows_after_crash(dir.path()),
        BTREE_ROWS as usize,
        "committed rows lost after the crash"
    );
}
