//! Q-54, verification path 5 (crash recovery): when the commit record's WAL
//! append or fsync fails, the process must die, and recovery must leave the
//! failed transaction atomic.
//!
//! ## Method
//!
//! Each case is a parent test plus a child entry function. The parent
//! re-executes this test binary (`current_exe`) to run exactly one child
//! function (`--exact ... --ignored`), passing the data directory in
//! `Q54_CHILD_DIR`. The child opens the database there, commits a baseline
//! key, arms a WAL failpoint (`WalFailpoint::Sync` / `Append`,
//! one-shot) and commits a transaction that wrote two keys. A correct build
//! aborts inside that commit. If the commit returns, the child exits with
//! `CHILD_RETURNED` so the parent fails.
//!
//! The parent asserts the child died of SIGABRT, reopens the directory
//! (recovery) and asserts: the baseline key survived; the failed
//! transaction is atomic (both keys present or neither); and a new
//! read-write transaction on the same keys commits (no leaked lock).
//!
//! The child functions are `#[ignore]` and return at once unless
//! `Q54_CHILD_DIR` is set, so the nightly `--ignored` run does not abort.
//!
//! Group commit: two threads commit at the same moment (released together by
//! a barrier) with a sync failure armed. Whichever becomes sync leader first
//! hits the failure and aborts the process, so the other thread cannot make
//! the failed record durable and then carry on. True overlap is NOT forced:
//! the failpoint has no delay, so one thread may finish its commit first.
//! The assertions hold for every interleaving: death by SIGABRT, and each
//! of A and B atomic after recovery.

use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Barrier};

use tempfile::tempdir;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::database::Database;
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::engines::lsm::LsmEngine;
use interchangedb::storage::MemoryDiskManager;
use interchangedb::txn::{TxnId, TxnMode};
use interchangedb::wal::WalFailpoint;

type Db = Database<BTreeEngine>;

const DIR_VAR: &str = "Q54_CHILD_DIR";
const CHILD_RETURNED: i32 = 77;
const SIGABRT: i32 = 6;

fn open(dir: &Path) -> Db {
    let engine = BTreeEngine::new(BufferPoolManager::new(64, MemoryDiskManager::new())).unwrap();
    Database::open(dir, engine).unwrap()
}

fn write_txn(db: &Db, pairs: &[(&[u8], &[u8])]) -> TxnId {
    let t = db.begin_txn(TxnMode::ReadWrite).unwrap();
    for (k, v) in pairs {
        db.txn_put(t, k, v).unwrap();
    }
    t
}

/// Child side: the data directory, or `None` when run outside a parent.
fn child_dir() -> Option<std::path::PathBuf> {
    std::env::var_os(DIR_VAR).map(Into::into)
}

/// Child side: open the database and commit the baseline transaction.
fn child_open_with_baseline(dir: &Path) -> Db {
    let db = open(dir);
    let t = write_txn(&db, &[(b"base", b"1")]);
    db.commit_txn(t).unwrap();
    db
}

/// Child side: reaching this line means the commit returned instead of aborting.
fn child_survived() -> ! {
    std::process::exit(CHILD_RETURNED)
}

#[test]
#[ignore = "child of q54_ parent tests; runs only with Q54_CHILD_DIR set"]
fn child_q54_sync_failure() {
    let Some(dir) = child_dir() else { return };
    let db = child_open_with_baseline(&dir);
    let t = write_txn(&db, &[(b"a1", b"x"), (b"a2", b"x")]);
    db.arm_wal_failpoint(WalFailpoint::Sync);
    let _ = db.commit_txn(t);
    child_survived()
}

#[test]
#[ignore = "child of q54_ parent tests; runs only with Q54_CHILD_DIR set"]
fn child_q54_append_failure() {
    let Some(dir) = child_dir() else { return };
    let db = child_open_with_baseline(&dir);
    let t = write_txn(&db, &[(b"a1", b"x"), (b"a2", b"x")]);
    db.arm_wal_failpoint(WalFailpoint::Append);
    let _ = db.commit_txn(t);
    child_survived()
}

#[test]
#[ignore = "child of q54_ parent tests; runs only with Q54_CHILD_DIR set"]
fn child_q54_group_commit() {
    let Some(dir) = child_dir() else { return };
    let db = Arc::new(child_open_with_baseline(&dir));
    let ta = write_txn(&db, &[(b"a1", b"x"), (b"a2", b"x")]);
    let tb = write_txn(&db, &[(b"b1", b"y"), (b"b2", b"y")]);
    db.arm_wal_failpoint(WalFailpoint::Sync);
    let barrier = Arc::new(Barrier::new(2));
    let handles: Vec<_> = [ta, tb]
        .into_iter()
        .map(|t| {
            let (db, barrier) = (db.clone(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                db.commit_txn(t)
            })
        })
        .collect();
    for h in handles {
        let _ = h.join();
    }
    // Both commits returned (or a thread panicked): the process survived.
    child_survived()
}

/// One value must fit in one 4 KB LSM block (a larger value panics in the SSTable writer).
const ROTATION_VALUE_LEN: usize = 2_000;
/// 16 MB default segment / 2 KB records is about 8,400 puts; this is a bound.
const ROTATION_PUTS_MAX: u32 = 12_000;

fn rotation_key(i: u32) -> Vec<u8> {
    format!("k{i:05}").into_bytes()
}

/// Child: durable puts of 2 KB values until the first segment rotation,
/// whose fsync is made to fail. Each acknowledged put is counted in the
/// `acked` file (a plain write survives the abort).
#[test]
#[ignore = "child of q54_ parent tests; runs only with Q54_CHILD_DIR set"]
fn child_q54_rotation_failure() {
    let Some(dir) = child_dir() else { return };
    let db = Database::open(&dir, LsmEngine::new(&dir.join("lsm")).unwrap()).unwrap();
    db.arm_wal_failpoint(WalFailpoint::RotationSync);
    let value = vec![b'v'; ROTATION_VALUE_LEN];
    for i in 0..ROTATION_PUTS_MAX {
        db.put(&rotation_key(i), &value).unwrap();
        std::fs::write(dir.join("acked"), (i + 1).to_string()).unwrap();
    }
    child_survived()
}

/// Parent side: run one child function, assert it died by SIGABRT.
fn run_child_expect_abort(child: &str, dir: &Path) {
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("wal_commit_failure_test::{child}"),
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(DIR_VAR, dir)
        .status()
        .unwrap();
    assert_ne!(
        status.code(),
        Some(CHILD_RETURNED),
        "{child}: the commit returned; the process survived"
    );
    assert_eq!(
        status.signal(),
        Some(SIGABRT),
        "{child}: expected SIGABRT, got {status:?}"
    );
}

/// Parent side: reopen, check baseline, check each key group is atomic with the committed value, and
/// check a fresh read-write transaction on those keys commits.
fn assert_recovered(dir: &Path, groups: &[([&[u8]; 2], &[u8])]) {
    let db = open(dir);
    assert_eq!(
        db.get(b"base").unwrap().as_deref(),
        Some(&b"1"[..]),
        "baseline key lost"
    );
    for ([k1, k2], committed_value) in groups {
        let (v1, v2) = (db.get(k1).unwrap(), db.get(k2).unwrap());
        assert_eq!(v1, v2, "txn not atomic: {k1:?}={v1:?}, {k2:?}={v2:?}");
        assert!(
            v1.is_none() || v1.as_deref() == Some(*committed_value),
            "{k1:?} has a wrong value: {v1:?}"
        );
        let t = write_txn(&db, &[(k1, b"new"), (k2, b"new")]);
        db.commit_txn(t).unwrap();
        assert_eq!(db.get(k1).unwrap().as_deref(), Some(&b"new"[..]));
    }
}

#[test]
fn q54_commit_sync_failure_aborts_process() {
    let dir = tempdir().unwrap();
    run_child_expect_abort("child_q54_sync_failure", dir.path());
    assert_recovered(dir.path(), &[([b"a1", b"a2"], b"x")]);
}

#[test]
fn q54_commit_append_failure_aborts_process() {
    let dir = tempdir().unwrap();
    run_child_expect_abort("child_q54_append_failure", dir.path());
    assert_recovered(dir.path(), &[([b"a1", b"a2"], b"x")]);
}

#[test]
fn q54_group_commit_sync_failure_aborts_process() {
    let dir = tempdir().unwrap();
    run_child_expect_abort("child_q54_group_commit", dir.path());
    assert_recovered(
        dir.path(),
        &[([b"a1", b"a2"], b"x"), ([b"b1", b"b2"], b"y")],
    );
}

/// Rotation fsync failure (the old segment is synced under the leader lock):
/// the process dies, and every acknowledged put survives recovery.
/// About 8,400 durable 2 KB puts.
#[test]
fn q54_rotation_fsync_failure_aborts_process() {
    let dir = tempdir().unwrap();
    run_child_expect_abort("child_q54_rotation_failure", dir.path());
    let acked: u32 = std::fs::read_to_string(dir.path().join("acked"))
        .unwrap()
        .parse()
        .unwrap();
    assert!(acked > 0, "the child died before any put was acknowledged");
    let db = Database::open(dir.path(), LsmEngine::new(&dir.path().join("lsm")).unwrap()).unwrap();
    for i in 0..acked {
        let value = db.get(&rotation_key(i)).unwrap();
        assert_eq!(
            value.as_deref().map(<[u8]>::len),
            Some(ROTATION_VALUE_LEN),
            "acknowledged put {i} lost"
        );
    }
}

// ---------------------------------------------------------------------------
// Q-53, verification path 5 (crash recovery): a failed fsync of the WAL
// directory (rotation, segment creation, parent of a new WAL directory) must
// kill the process, and recovery must keep every acknowledged commit.
//
// NOTE: these tests prove the fsync call happens and that its failure is
// fatal. They do not model a lost directory entry after power loss, because
// the WAL has no file-system seam; that needs the fault-injecting disk layer
// (tracker follow-up: "Q-53 follow-up: file-system seam for the WAL").
//
// Method: same parent/child scheme as above. The failpoint REPLACES the
// result of the real directory fsync. Rotation uses `WalFailpoint::DirSync`
// (about 8,400 durable 2 KB puts, as in the Q-54 rotation test). The
// open-time syncs run before any `Wal` exists, so those children arm the
// static `arm_open_dir_sync_failure(nth)` before `Database::open`.
// ---------------------------------------------------------------------------

fn open_lsm(dir: &Path) -> Database<LsmEngine> {
    Database::open(dir, LsmEngine::new(&dir.join("lsm")).unwrap()).unwrap()
}

#[test]
#[ignore = "child of q53_ parent tests; runs only with Q54_CHILD_DIR set"]
fn child_q53_rotation_dir_sync_failure() {
    let Some(dir) = child_dir() else { return };
    let db = open_lsm(&dir);
    db.arm_wal_failpoint(WalFailpoint::DirSync);
    let value = vec![b'v'; ROTATION_VALUE_LEN];
    for i in 0..ROTATION_PUTS_MAX {
        db.put(&rotation_key(i), &value).unwrap();
        std::fs::write(dir.join("acked"), (i + 1).to_string()).unwrap();
    }
    child_survived()
}

/// Child: make the `nth` open-time directory fsync fail, then open. A fresh
/// open syncs the data directory's parent (1), the data directory (2), the
/// WAL directory (3), the first segment's entry (4). With `reopen`, the
/// database is first opened and closed unarmed, so the armed open takes the
/// existing-segment path, which stops after (3).
fn child_open_failure(nth: u64, reopen: bool) {
    let Some(dir) = child_dir() else { return };
    if reopen {
        drop(open_lsm(&dir));
    }
    interchangedb::wal::arm_open_dir_sync_failure(nth);
    let _ = open_lsm(&dir);
    child_survived()
}

#[test]
#[ignore = "child of q53_ parent tests; runs only with Q54_CHILD_DIR set"]
fn child_q53_open_sync_1_fails() {
    child_open_failure(1, false)
}

#[test]
#[ignore = "child of q53_ parent tests; runs only with Q54_CHILD_DIR set"]
fn child_q53_open_sync_2_fails() {
    child_open_failure(2, false)
}

#[test]
#[ignore = "child of q53_ parent tests; runs only with Q54_CHILD_DIR set"]
fn child_q53_open_sync_3_fails() {
    child_open_failure(3, false)
}

#[test]
#[ignore = "child of q53_ parent tests; runs only with Q54_CHILD_DIR set"]
fn child_q53_open_sync_4_fails() {
    child_open_failure(4, false)
}

/// A reopen has three syncs; the third is the WAL directory.
#[test]
#[ignore = "child of q53_ parent tests; runs only with Q54_CHILD_DIR set"]
fn child_q53_reopen_sync_3_fails() {
    child_open_failure(3, true)
}

/// Child: a NoSync open must not consume the open-time failpoint (it issues
/// no directory sync). The failpoint is armed, a NoSync database is opened
/// and written, then a Durable open must still hit it and abort.
#[test]
#[ignore = "child of q53_ parent tests; runs only with Q54_CHILD_DIR set"]
fn child_q53_nosync_keeps_failpoint() {
    let Some(dir) = child_dir() else { return };
    interchangedb::wal::arm_open_dir_sync_failure(1);
    let engine = LsmEngine::new(&dir.join("lsm")).unwrap();
    let db =
        Database::open_with_sync_mode(&dir, engine, interchangedb::wal::SyncMode::NoSync).unwrap();
    db.put(b"k", b"v").unwrap();
    drop(db);
    // Proof that the abort below comes from the Durable open, not the NoSync one.
    std::fs::write(dir.join("nosync_phase_done"), b"").unwrap();
    let _ = open_lsm(&dir);
    child_survived()
}

/// Child: a WAL at a relative single-component path. The current directory
/// is process-wide, so this runs in its own process. The syncs name the
/// canonical current directory and its parent, then the WAL directory
/// exactly as given (`wal`).
#[test]
#[ignore = "child of q53_ parent tests; runs only with Q54_CHILD_DIR set"]
fn child_q53_relative_path_syncs_canonical() {
    let Some(dir) = child_dir() else { return };
    std::env::set_current_dir(&dir).unwrap();
    let writer = interchangedb::wal::WalWriter::create(Path::new("wal")).unwrap();
    let cwd = dir.canonicalize().unwrap();
    let parent = cwd.parent().unwrap().to_path_buf();
    let wal = std::path::PathBuf::from("wal");
    let mut synced = writer.dir_sync_paths().to_vec();
    synced.sort();
    let mut expected = [parent, cwd, wal.clone(), wal];
    expected.sort();
    assert_eq!(synced, expected);
}

/// What the rotation child leaves on disk, read without opening the
/// database. The failed directory fsync came after the new segment file was
/// created (the file exists), and the old segment was fully written and
/// synced first (it decodes to its last byte). A build that fsyncs the
/// directory BEFORE `File::create` leaves no second file, and fails here.
/// The new segment being empty is NOT proof of order on its own (a record
/// appended after the sync would also look empty, and one appended before it
/// sits in a buffer): the order against appends is guarded by the assertions
/// in `WalWriter::sync_segment_entry`, which every rotation here passes
/// through. This does not prove the directory fsync made the entry durable
/// (see the NOTE above).
fn assert_rotation_stopped_between_create_and_activation(wal_dir: &Path) {
    let segments = interchangedb::wal::segment::list_segments(wal_dir).unwrap();
    assert_eq!(segments.len(), 2, "expected the old and the new segment");
    let old = std::fs::read(&segments[0].1).unwrap();
    let mut offset = 0;
    while offset < old.len() {
        let (_, consumed) = interchangedb::wal::LogRecord::decode(&old[offset..])
            .expect("old segment has a damaged record");
        offset += consumed;
    }
    assert_eq!(offset, old.len(), "old segment is not whole records");
    assert_eq!(
        std::fs::metadata(&segments[1].1).unwrap().len(),
        0,
        "the new segment must be empty: the sync failed before any append to it"
    );
}

#[test]
fn q53_rotation_dir_sync_failure_aborts_process() {
    let dir = tempdir().unwrap();
    run_child_expect_abort("child_q53_rotation_dir_sync_failure", dir.path());
    let acked: u32 = std::fs::read_to_string(dir.path().join("acked"))
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        acked > 1_000,
        "the child aborted before rotation: {acked} puts"
    );
    assert_rotation_stopped_between_create_and_activation(&dir.path().join("wal"));
    let db = open_lsm(dir.path());
    for i in 0..acked {
        let value = db.get(&rotation_key(i)).unwrap();
        assert_eq!(
            value.as_deref().map(<[u8]>::len),
            Some(ROTATION_VALUE_LEN),
            "acknowledged put {i} lost"
        );
    }
    db.put(b"after", b"2").unwrap();
    assert_eq!(db.get(b"after").unwrap().as_deref(), Some(&b"2"[..]));
}

/// One parent test per open-time sync position (see `child_open_failure`).
fn open_sync_failure_aborts(child: &str) {
    let dir = tempdir().unwrap();
    run_child_expect_abort(child, dir.path());
    assert_reopens_empty_and_writable(dir.path());
}

#[test]
fn q53_data_dir_parent_sync_failure_aborts_process() {
    open_sync_failure_aborts("child_q53_open_sync_1_fails");
}

#[test]
fn q53_data_dir_sync_failure_aborts_process() {
    open_sync_failure_aborts("child_q53_open_sync_2_fails");
}

#[test]
fn q53_wal_dir_sync_failure_aborts_process() {
    open_sync_failure_aborts("child_q53_open_sync_3_fails");
}

#[test]
fn q53_first_segment_dir_sync_failure_aborts_process() {
    open_sync_failure_aborts("child_q53_open_sync_4_fails");
}

#[test]
fn q53_reopen_wal_dir_sync_failure_aborts_process() {
    open_sync_failure_aborts("child_q53_reopen_sync_3_fails");
}

#[test]
fn q53_nosync_open_does_not_consume_dir_sync_failpoint() {
    let dir = tempdir().unwrap();
    run_child_expect_abort("child_q53_nosync_keeps_failpoint", dir.path());
    assert!(
        dir.path().join("nosync_phase_done").exists(),
        "the child aborted during the NoSync open"
    );
}

#[test]
fn q53_relative_wal_path_syncs_current_directory() {
    let dir = tempdir().unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "wal_commit_failure_test::child_q53_relative_path_syncs_canonical",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(DIR_VAR, dir.path())
        .status()
        .unwrap();
    assert!(status.success(), "relative-path child failed: {status:?}");
}

/// Nothing was acknowledged before these failures, so recovery must find an
/// empty database that accepts a new commit.
fn assert_reopens_empty_and_writable(dir: &Path) {
    let db = open_lsm(dir);
    assert_eq!(db.get(b"anything").unwrap(), None);
    db.put(b"after", b"2").unwrap();
    assert_eq!(db.get(b"after").unwrap().as_deref(), Some(&b"2"[..]));
}
