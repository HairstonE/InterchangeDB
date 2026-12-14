//! Q-74 spike, verification path 5 (crash recovery): the page journal under
//! the B+Tree data file.
//!
//! Claims: after a kill the data file equals the tree at the last engine
//! flush; a committed journal is finished on open; an uncommitted or torn one
//! is dropped; a damaged, reordered or foreign journal is refused without a
//! byte changed (format 3, see the module comment of the manager).
//!
//! Method: the first test re-executes this binary as a child that aborts (same
//! pattern as `page_journal_wal_rule_test`). The others drive
//! `JournaledDiskManager` directly, use `crash_point_commit_without_copy` for
//! "committed, not copied", and drop the manager without `sync`, which leaves
//! the files exactly as a kill would.

use std::os::unix::fs::FileExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

use tempfile::tempdir;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::database::Database;
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::storage::{DiskManager, JournaledDiskManager};
use interchangedb::txn::TxnMode;
use interchangedb::{FileDiskManager, Page, PAGE_SIZE};

const DIR_VAR: &str = "Q74_CHILD_DIR";
const POOL_FRAMES: usize = 8;
const ROWS_FLUSHED: u32 = 50;
const ROWS_TOTAL: u32 = 250;
const VALUE_BYTES: usize = 1024;

fn open_db(dir: &Path) -> Database<BTreeEngine> {
    let disk = JournaledDiskManager::open_or_create(dir.join("data.db")).unwrap();
    let engine = BTreeEngine::new(BufferPoolManager::new(POOL_FRAMES, disk)).unwrap();
    Database::open(dir, engine).unwrap()
}

fn key(i: u32) -> Vec<u8> {
    format!("row{i:05}").into_bytes()
}

fn put_committed(db: &Database<BTreeEngine>, rows: std::ops::Range<u32>) {
    let t = db.begin_txn(TxnMode::ReadWrite).unwrap();
    for i in rows {
        db.txn_put(t, &key(i), &vec![b'v'; VALUE_BYTES]).unwrap();
    }
    db.commit_txn(t).unwrap();
}

/// Child: commit the first rows, checkpoint (engine flush), snapshot the data
/// file, commit more rows (many evictions, no flush), abort.
#[test]
#[ignore = "child of q74_ parent test; runs only with Q74_CHILD_DIR set"]
fn child_q74_evictions_without_flush() {
    let Some(dir) = std::env::var_os(DIR_VAR) else {
        return;
    };
    let dir = Path::new(&dir);
    let db = open_db(dir);
    put_committed(&db, 0..ROWS_FLUSHED);
    db.checkpoint().unwrap();
    std::fs::copy(dir.join("data.db"), dir.join("data.snap")).unwrap();
    for start in (ROWS_FLUSHED..ROWS_TOTAL).step_by(10) {
        put_committed(&db, start..start + 10);
    }
    std::process::abort();
}

/// (a) Path 5. The pool evicts dirty pages after the checkpoint; none of them
/// may reach the data file, yet every committed row comes back on reopen.
#[test]
fn q74_kill_after_evictions_data_file_equals_last_flush() {
    let dir = tempdir().unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "page_journal_test::child_q74_evictions_without_flush",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(DIR_VAR, dir.path())
        .status()
        .unwrap();
    assert_eq!(status.signal(), Some(6), "expected SIGABRT: {status:?}");

    let journal_bytes = std::fs::metadata(dir.path().join("data.db.journal"))
        .unwrap()
        .len();
    assert!(
        journal_bytes > 2 * PAGE_SIZE as u64,
        "journal holds {journal_bytes} bytes: no page was evicted, the scenario did not happen"
    );
    let data = std::fs::read(dir.path().join("data.db")).unwrap();
    let snapshot = std::fs::read(dir.path().join("data.snap")).unwrap();
    assert!(data == snapshot, "data file changed after the last flush");

    let db = open_db(dir.path());
    for i in 0..ROWS_TOTAL {
        assert_eq!(
            db.get(&key(i)).unwrap().map(|v| v.len()),
            Some(VALUE_BYTES),
            "row {i} lost"
        );
    }
}

fn page_filled(byte: u8) -> Page {
    let mut page = Page::new();
    page.as_mut_slice().fill(byte);
    page
}

/// Baseline: one page of 0x11, flushed.
fn manager_with_baseline(data_path: &Path) -> JournaledDiskManager {
    let mut dm = JournaledDiskManager::open_or_create(data_path).unwrap();
    let id = dm.allocate_page().unwrap();
    dm.write_page(id, &page_filled(0x11)).unwrap();
    dm.sync().unwrap();
    dm
}

fn dm_id(i: u32) -> interchangedb::PageId {
    interchangedb::PageId::new(i)
}

fn journal_path(dir: &Path) -> std::path::PathBuf {
    dir.join("data.db.journal")
}

/// Byte offset of record `seq` in a journal: the 512-byte header, then records
/// of 4 + 4 + PAGE_SIZE + 4 bytes.
fn record_at(seq: u64) -> u64 {
    512 + seq * (4 + 4 + PAGE_SIZE as u64 + 4)
}

fn write_bytes(path: &Path, offset: u64, bytes: &[u8]) {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .write_all_at(bytes, offset)
        .unwrap();
}

fn assert_corrupted(error: interchangedb::Error) {
    assert!(
        matches!(error, interchangedb::Error::StorageCorrupted(_)),
        "{error}"
    );
}

/// Baseline plus one batch of two writes to page 0 (0x22 then 0x33), committed
/// but not copied, manager dropped: the files a kill between commit and copy
/// leaves.
fn committed_not_copied_two_writes_to_one_page(dir: &Path) {
    let mut dm = manager_with_baseline(&dir.join("data.db"));
    dm.write_page(dm_id(0), &page_filled(0x22)).unwrap();
    dm.write_page(dm_id(0), &page_filled(0x33)).unwrap();
    dm.crash_point_commit_without_copy().unwrap();
}

/// (b) An uncommitted journal whose last record was cut short by the kill is
/// discarded: the data file stays at the last flush.
#[test]
fn q74_torn_tail_of_an_uncommitted_journal_is_discarded() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("data.db");
    let mut dm = manager_with_baseline(&path);
    dm.write_page(dm_id(0), &page_filled(0x22)).unwrap();
    dm.write_page(dm_id(0), &page_filled(0x44)).unwrap();
    drop(dm);
    let journal = journal_path(dir.path());
    let len = std::fs::metadata(&journal).unwrap().len();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&journal)
        .unwrap()
        .set_len(len - 100)
        .unwrap();

    let mut dm = JournaledDiskManager::open_or_create(&path).unwrap();
    assert_eq!(dm.page_count(), 1);
    assert_eq!(dm.read_page(dm_id(0)).unwrap().as_slice()[0], 0x11);
    assert_eq!(std::fs::metadata(&journal).unwrap().len(), 0);
}

/// Review 2 blocker 1 (test a). Two intact records of one batch are swapped:
/// the same page written 0x22 then 0x33. Copying in file order would leave the
/// older value; open must call it corruption and change nothing.
#[test]
fn q74_swapped_records_of_a_committed_batch_are_corruption() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("data.db");
    committed_not_copied_two_writes_to_one_page(dir.path());
    let journal = journal_path(dir.path());
    let mut bytes = std::fs::read(&journal).unwrap();
    let (first, second) = (record_at(0) as usize, record_at(1) as usize);
    let size = second - first;
    let first_record = bytes[first..first + size].to_vec();
    bytes.copy_within(second..second + size, first);
    bytes[second..second + size].copy_from_slice(&first_record);
    std::fs::write(&journal, &bytes).unwrap();
    let data_before = std::fs::read(&path).unwrap();

    assert_corrupted(
        JournaledDiskManager::open_or_create(&path)
            .err()
            .expect("open must fail"),
    );
    assert_eq!(std::fs::read(&journal).unwrap(), bytes, "journal kept");
    assert_eq!(std::fs::read(&path).unwrap(), data_before, "data untouched");
}

/// Review 2 blocker 2 (test b). A damaged header of a committed journal is
/// corruption, not an empty journal: open fails and touches nothing. Two
/// damages: a flipped record count, and a committed flag with a wrong value.
#[test]
fn q74_damaged_header_of_a_committed_journal_is_corruption() {
    for (offset, byte) in [(11u64, 0x07u8), (10, 2)] {
        let dir = tempdir().unwrap();
        let path = dir.path().join("data.db");
        committed_not_copied_two_writes_to_one_page(dir.path());
        let journal = journal_path(dir.path());
        write_bytes(&journal, offset, &[byte]);
        let journal_before = std::fs::read(&journal).unwrap();
        let data_before = std::fs::read(&path).unwrap();

        assert_corrupted(
            JournaledDiskManager::open_or_create(&path)
                .err()
                .expect("open must fail"),
        );
        assert_eq!(std::fs::read(&journal).unwrap(), journal_before);
        assert_eq!(std::fs::read(&path).unwrap(), data_before);
    }
}

/// Damage INSIDE a committed batch (the header is intact) is detected
/// corruption: open fails, applies nothing, does not clear the journal.
#[test]
fn q74_damaged_record_in_a_committed_journal_is_corruption_and_keeps_it() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("data.db");
    committed_not_copied_two_writes_to_one_page(dir.path());
    let journal = journal_path(dir.path());
    write_bytes(&journal, record_at(1) + 100, &[0xFF]);
    let journal_before = std::fs::read(&journal).unwrap();
    let data_before = std::fs::read(&path).unwrap();

    assert_corrupted(
        JournaledDiskManager::open_or_create(&path)
            .err()
            .expect("open must fail"),
    );
    assert_eq!(std::fs::read(&journal).unwrap(), journal_before);
    assert_eq!(std::fs::read(&path).unwrap(), data_before);
}

/// Review 2 blocker 4 (test d). Two flushed pages, both updated in the journal,
/// the second record damaged before `sync`. Sync fails and the first page is
/// NOT overwritten. The batch never committed, so reopen discards it: the data
/// file equals the last flush.
#[test]
fn q74_damaged_record_before_sync_changes_no_byte_of_the_data_file() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("data.db");
    let mut dm = manager_with_baseline(&path);
    let second = dm.allocate_page().unwrap();
    dm.write_page(second, &page_filled(0x11)).unwrap();
    dm.sync().unwrap();
    dm.write_page(dm_id(0), &page_filled(0x22)).unwrap();
    dm.write_page(second, &page_filled(0x33)).unwrap();
    write_bytes(&journal_path(dir.path()), record_at(1) + 100, &[0xFF]);
    let data_before = std::fs::read(&path).unwrap();
    assert_eq!(data_before.len(), 2 * PAGE_SIZE);

    assert_corrupted(dm.sync().unwrap_err());
    assert_eq!(
        std::fs::read(&path).unwrap(),
        data_before,
        "the data file must be byte-identical: page 0 was not copied"
    );
    // Poisoned, and the crash-point function obeys the rule too.
    assert!(dm.sync().is_err());
    assert!(dm
        .crash_point_commit_without_copy()
        .unwrap_err()
        .to_string()
        .contains("a previous sync failed"));
    drop(dm);

    // The header never became committed: reopen discards the journal.
    let mut dm = JournaledDiskManager::open_or_create(&path).unwrap();
    assert_eq!(dm.read_page(dm_id(0)).unwrap().as_slice()[0], 0x11);
    assert_eq!(dm.read_page(second).unwrap().as_slice()[0], 0x11);
    assert_eq!(
        std::fs::metadata(journal_path(dir.path())).unwrap().len(),
        0
    );
    assert_eq!(std::fs::read(&path).unwrap(), data_before);
}

/// Review 2 blocker 5 (test e). Another database's data file sits at the
/// derived journal path. Opening `store.db` fails and that file is untouched.
#[test]
fn q74_foreign_file_at_the_journal_path_is_never_touched() {
    let dir = tempdir().unwrap();
    let foreign = dir.path().join("store.db.journal");
    std::fs::write(&foreign, vec![0x11u8; PAGE_SIZE]).unwrap();

    let error = JournaledDiskManager::open_or_create(dir.path().join("store.db"))
        .err()
        .expect("open must fail");
    assert!(error.to_string().contains("not a page journal"), "{error}");
    assert_eq!(std::fs::read(&foreign).unwrap(), vec![0x11u8; PAGE_SIZE]);
}

/// A journal of zero bytes, no longer than the header, is what a power loss
/// leaves when the new length became durable before the header bytes. No
/// batch was committed: the open succeeds, empties the journal, and the data
/// file keeps its flushed pages.
#[test]
fn q74_zero_filled_journal_is_an_empty_journal() {
    for zero_bytes in [1usize, 512] {
        let dir = tempdir().unwrap();
        let data = dir.path().join("data.db");
        drop(manager_with_baseline(&data));
        let before = std::fs::read(&data).unwrap();
        let journal = dir.path().join("data.db.journal");
        std::fs::write(&journal, vec![0u8; zero_bytes]).unwrap();
        drop(JournaledDiskManager::open_or_create(&data).unwrap());
        assert_eq!(
            std::fs::metadata(&journal).unwrap().len(),
            0,
            "{zero_bytes}"
        );
        assert_eq!(std::fs::read(&data).unwrap(), before, "{zero_bytes}");
    }
}

/// A file that starts with zeros and is longer than the header is not a
/// journal that a power loss left: it is refused and not changed.
#[test]
fn q74_file_with_zero_header_and_later_bytes_is_refused_and_untouched() {
    let dir = tempdir().unwrap();
    let data = dir.path().join("data.db");
    drop(manager_with_baseline(&data));
    let journal = dir.path().join("data.db.journal");
    let mut later_bytes = vec![0u8; 3 * PAGE_SIZE];
    *later_bytes.last_mut().unwrap() = 7;
    // One zero page is also what another store's data file can look like.
    for content in [later_bytes, vec![0u8; PAGE_SIZE]] {
        std::fs::write(&journal, &content).unwrap();
        let error = JournaledDiskManager::open_or_create(&data)
            .err()
            .expect("open must fail");
        assert!(error.to_string().contains("not a page journal"), "{error}");
        assert_eq!(std::fs::read(&journal).unwrap(), content);
    }
}

/// A non-empty file shorter than the header is never a journal of ours (its
/// creation is one sector write): open refuses it and leaves it alone, for a
/// one-byte file and for a 100-byte prefix of a real header.
#[test]
fn q74_short_non_empty_journal_file_is_refused_and_untouched() {
    let mut header_prefix = b"IDBPGJRNL\x03".to_vec();
    header_prefix.resize(100, 0);
    for content in [b"I".to_vec(), header_prefix] {
        let dir = tempdir().unwrap();
        let journal = journal_path(dir.path());
        std::fs::write(&journal, &content).unwrap();
        let error = JournaledDiskManager::open_or_create(dir.path().join("data.db"))
            .err()
            .expect("open must fail");
        assert!(error.to_string().contains("not a page journal"), "{error}");
        assert_eq!(std::fs::read(&journal).unwrap(), content);
    }
}

/// Review 4 blocker 1. A data file path that is a symbolic link is refused
/// before anything is opened or created; the target and its journal are not
/// touched, and no journal is made for the alias. Opening the real path then
/// applies the committed journal.
#[test]
fn q74_open_through_a_symlink_is_refused() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("data.db");
    let mut dm = manager_with_baseline(&path);
    let second = dm.allocate_page().unwrap();
    dm.write_page(second, &page_filled(0x11)).unwrap();
    dm.sync().unwrap();
    dm.write_page(dm_id(0), &page_filled(0x22)).unwrap();
    dm.write_page(second, &page_filled(0x33)).unwrap();
    dm.crash_point_commit_without_copy().unwrap();
    drop(dm);
    let journal = journal_path(dir.path());
    let (data_before, journal_before) = (
        std::fs::read(&path).unwrap(),
        std::fs::read(&journal).unwrap(),
    );
    let alias = dir.path().join("alias.db");
    std::os::unix::fs::symlink(&path, &alias).unwrap();

    let error = JournaledDiskManager::open_or_create(&alias)
        .err()
        .expect("open must fail");
    assert!(error.to_string().contains("is a symbolic link"), "{error}");
    assert_eq!(std::fs::read(&path).unwrap(), data_before);
    assert_eq!(std::fs::read(&journal).unwrap(), journal_before);
    assert!(!dir.path().join("alias.db.journal").exists());

    let mut dm = JournaledDiskManager::open_or_create(&path).unwrap();
    assert_eq!(dm.read_page(dm_id(0)).unwrap().as_slice()[0], 0x22);
    assert_eq!(dm.read_page(second).unwrap().as_slice()[0], 0x33);
}

/// Review 4 blocker 3. A committed journal that updates only page 1 needs the
/// two pages the data file held before it. With the data file moved aside,
/// open is `StorageCorrupted` and the journal is byte-identical; with the file
/// back, open applies the journal.
#[test]
fn q74_committed_journal_with_a_missing_data_file_is_refused() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("data.db");
    let mut dm = manager_with_baseline(&path);
    let second = dm.allocate_page().unwrap();
    dm.write_page(second, &page_filled(0x11)).unwrap();
    dm.sync().unwrap();
    dm.write_page(second, &page_filled(0x33)).unwrap();
    dm.crash_point_commit_without_copy().unwrap();
    drop(dm);
    let journal = journal_path(dir.path());
    let journal_before = std::fs::read(&journal).unwrap();
    let aside = dir.path().join("aside.db");
    std::fs::rename(&path, &aside).unwrap();

    let error = JournaledDiskManager::open_or_create(&path)
        .err()
        .expect("open must fail");
    assert_corrupted(error);
    assert_eq!(std::fs::read(&journal).unwrap(), journal_before);

    std::fs::rename(&aside, &path).unwrap();
    let mut dm = JournaledDiskManager::open_or_create(&path).unwrap();
    assert_eq!(dm.read_page(dm_id(0)).unwrap().as_slice()[0], 0x11);
    assert_eq!(dm.read_page(second).unwrap().as_slice()[0], 0x33);
}

/// Review 3 blocker 3. The record on disk must be the one this manager wrote,
/// not just an intact one. Page 0 is written in two batches; the newer record is
/// replaced by the intact record of the first batch.
#[test]
fn q74_read_page_refuses_an_intact_record_of_an_older_batch() {
    let dir = tempdir().unwrap();
    let mut dm = JournaledDiskManager::open_or_create(dir.path().join("data.db")).unwrap();
    let id = dm.allocate_page().unwrap();
    dm.write_page(id, &page_filled(0x11)).unwrap();
    let journal = journal_path(dir.path());
    let size = (record_at(1) - record_at(0)) as usize;
    let old_record = std::fs::read(&journal).unwrap()[record_at(0) as usize..][..size].to_vec();
    dm.sync().unwrap();
    dm.write_page(id, &page_filled(0x22)).unwrap();
    write_bytes(&journal, record_at(0), &old_record);

    assert_corrupted(
        dm.read_page(id)
            .err()
            .expect("stale bytes must not be returned"),
    );
    assert!(dm
        .allocate_page()
        .unwrap_err()
        .to_string()
        .contains("a previous sync failed"));
}

/// The same replacement with an intact record of ANOTHER page at the same
/// sequence: an error, not a panic.
#[test]
fn q74_read_page_refuses_an_intact_record_of_another_page() {
    let dir = tempdir().unwrap();
    let mut dm = JournaledDiskManager::open_or_create(dir.path().join("data.db")).unwrap();
    let (first, second) = (dm.allocate_page().unwrap(), dm.allocate_page().unwrap());
    dm.write_page(second, &page_filled(0x55)).unwrap();
    let journal = journal_path(dir.path());
    let size = (record_at(1) - record_at(0)) as usize;
    let other_page_record =
        std::fs::read(&journal).unwrap()[record_at(0) as usize..][..size].to_vec();
    dm.sync().unwrap();
    dm.write_page(first, &page_filled(0x22)).unwrap();
    write_bytes(&journal, record_at(0), &other_page_record);

    assert_corrupted(dm.read_page(first).err().expect("must be an error"));
    assert!(dm.sync().is_err());
}

/// The same replacement is caught by the read-back of `sync` too.
#[test]
fn q74_sync_refuses_an_intact_record_of_an_older_batch() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("data.db");
    let mut dm = JournaledDiskManager::open_or_create(&path).unwrap();
    let id = dm.allocate_page().unwrap();
    dm.write_page(id, &page_filled(0x11)).unwrap();
    let journal = journal_path(dir.path());
    let size = (record_at(1) - record_at(0)) as usize;
    let old_record = std::fs::read(&journal).unwrap()[record_at(0) as usize..][..size].to_vec();
    dm.sync().unwrap();
    let data_before = std::fs::read(&path).unwrap();
    dm.write_page(id, &page_filled(0x22)).unwrap();
    write_bytes(&journal, record_at(0), &old_record);
    assert_corrupted(dm.sync().unwrap_err());
    assert_eq!(std::fs::read(&path).unwrap(), data_before);
}

/// Review 3 major 4. A short read of a journal record (the last byte is gone)
/// poisons the manager: a later write and allocation are refused.
#[test]
fn q74_short_journal_read_poisons() {
    let dir = tempdir().unwrap();
    let mut dm = manager_with_baseline(&dir.path().join("data.db"));
    dm.write_page(dm_id(0), &page_filled(0x22)).unwrap();
    let journal = journal_path(dir.path());
    let len = std::fs::metadata(&journal).unwrap().len();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&journal)
        .unwrap()
        .set_len(len - 1)
        .unwrap();

    assert!(dm.read_page(dm_id(0)).is_err());
    for error in [
        dm.write_page(dm_id(0), &page_filled(0x33)).unwrap_err(),
        dm.allocate_page().unwrap_err(),
    ] {
        assert!(
            error.to_string().contains("a previous sync failed"),
            "{error}"
        );
    }
}

/// A page that sits in the journal is checked when it is read back.
#[test]
fn q74_read_page_checks_the_journal_record() {
    let dir = tempdir().unwrap();
    let mut dm = manager_with_baseline(&dir.path().join("data.db"));
    dm.write_page(dm_id(0), &page_filled(0x22)).unwrap();
    write_bytes(&journal_path(dir.path()), record_at(0) + 100, &[0xFF]);
    assert_corrupted(dm.read_page(dm_id(0)).err().unwrap());
}

/// An empty batch does nothing; an allocation alone still extends the file.
#[test]
fn q74_sync_with_an_empty_batch_writes_no_journal() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("data.db");
    let mut dm = JournaledDiskManager::open_or_create(&path).unwrap();
    dm.sync().unwrap();
    assert_eq!(
        std::fs::metadata(journal_path(dir.path())).unwrap().len(),
        0
    );
    dm.allocate_page().unwrap();
    dm.sync().unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().len(), PAGE_SIZE as u64);
    assert_eq!(
        std::fs::metadata(journal_path(dir.path())).unwrap().len(),
        0
    );
}

/// A second opener fails before it reads or truncates anything.
#[test]
fn q74_second_open_is_refused_and_leaves_the_journal_alone() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("data.db");
    let mut first = manager_with_baseline(&path);
    first.write_page(dm_id(0), &page_filled(0x22)).unwrap();
    let journal = journal_path(dir.path());
    let before = std::fs::read(&journal).unwrap();
    assert!(!before.is_empty());

    let error = JournaledDiskManager::open_or_create(&path)
        .err()
        .expect("second open must fail");
    assert!(error.to_string().contains("already open"), "{error}");
    assert_eq!(std::fs::read(&journal).unwrap(), before);
    assert_eq!(first.read_page(dm_id(0)).unwrap().as_slice()[0], 0x22);
}

/// (c) Journal records with no commit are discarded, including an allocation.
#[test]
fn q74_journal_without_commit_is_discarded() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("data.db");
    let mut dm = manager_with_baseline(&path);
    let second = dm.allocate_page().unwrap();
    dm.write_page(dm_id(0), &page_filled(0x22)).unwrap();
    dm.write_page(second, &page_filled(0x33)).unwrap();
    drop(dm);

    let mut dm = JournaledDiskManager::open_or_create(&path).unwrap();
    assert_eq!(dm.page_count(), 1);
    assert_eq!(dm.read_page(dm_id(0)).unwrap().as_slice()[0], 0x11);
    assert!(dm.read_page(second).is_err());
    assert_eq!(
        std::fs::metadata(journal_path(dir.path())).unwrap().len(),
        0
    );
}

/// (d) Crash after the journal is committed and before the data file is
/// updated: open finishes the copy, and the last write of a page wins. Run
/// twice to show open is idempotent (the second open finds an empty journal).
#[test]
fn q74_crash_between_commit_and_copy_is_finished_on_open() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("data.db");
    let mut dm = manager_with_baseline(&path);
    let second = dm.allocate_page().unwrap();
    dm.write_page(dm_id(0), &page_filled(0x22)).unwrap();
    dm.write_page(second, &page_filled(0x33)).unwrap();
    dm.write_page(dm_id(0), &page_filled(0x44)).unwrap();
    dm.crash_point_commit_without_copy().unwrap();
    drop(dm);
    assert_eq!(
        std::fs::metadata(&path).unwrap().len(),
        PAGE_SIZE as u64,
        "data file must be stale"
    );

    for _ in 0..2 {
        let mut dm = JournaledDiskManager::open_or_create(&path).unwrap();
        assert_eq!(dm.page_count(), 2);
        assert_eq!(dm.read_page(dm_id(0)).unwrap().as_slice()[0], 0x44);
        assert_eq!(dm.read_page(second).unwrap().as_slice()[0], 0x33);
    }
}

/// The journal limit surfaces as an error, not unbounded growth. Uses a real
/// 256 MiB limit worth of writes of one page id: 65K small appends.
#[test]
fn q74_journal_limit_returns_an_error() {
    let dir = tempdir().unwrap();
    let mut dm = JournaledDiskManager::open_or_create(dir.path().join("data.db")).unwrap();
    let id = dm.allocate_page().unwrap();
    let page = page_filled(1);
    let mut writes = 0u64;
    let error = loop {
        match dm.write_page(id, &page) {
            Ok(()) => writes += 1,
            Err(error) => break error,
        }
        assert!(writes < 70_000, "no limit enforced");
    };
    assert!(error.to_string().contains("journal full"), "{error}");
}

/// Measurement probe, not a gate: `Q74_PROBE_DIR=<dir> cargo test --release
/// --test it q74_probe -- --ignored --nocapture`.
#[test]
#[ignore = "measurement probe; prints numbers"]
fn q74_probe_overhead() {
    let Some(root) = std::env::var_os("Q74_PROBE_DIR") else {
        return;
    };
    for run in 0..3 {
        for journaled in [false, true] {
            // The base side takes minutes (a sync per evicted page): this
            // switch runs the journal side alone.
            if !journaled && std::env::var_os("Q74_PROBE_JOURNALED_ONLY").is_some() {
                continue;
            }
            let dir = Path::new(&root).join(format!("run{run}_{journaled}"));
            // Never deletes: the probe wants an output directory without old runs.
            std::fs::create_dir(&dir).expect("Q74_PROBE_DIR must not hold an old run");
            let load = std::fs::read_to_string("/proc/loadavg").unwrap();
            let (db, peak) = if journaled {
                let disk = JournaledDiskManager::open_or_create(dir.join("data.db")).unwrap();
                let engine = BTreeEngine::new(BufferPoolManager::new(64, disk)).unwrap();
                (Database::open(&dir, engine).unwrap(), true)
            } else {
                let disk = FileDiskManager::open_or_create(dir.join("data.db")).unwrap();
                let engine = BTreeEngine::new(BufferPoolManager::new(64, disk)).unwrap();
                (Database::open(&dir, engine).unwrap(), false)
            };
            let start = Instant::now();
            let mut peak_bytes = 0u64;
            for batch in 0..200u32 {
                put_committed(&db, batch * 100..batch * 100 + 100);
                if peak {
                    let len = std::fs::metadata(dir.join("data.db.journal"))
                        .unwrap()
                        .len();
                    peak_bytes = peak_bytes.max(len);
                }
            }
            let load_ms = start.elapsed().as_secs_f64() * 1e3;
            let checkpoint_start = Instant::now();
            db.checkpoint().unwrap();
            let checkpoint_ms = checkpoint_start.elapsed().as_secs_f64() * 1e3;
            println!(
                "PROBE journaled={journaled} run={run} load_avg={} total_ms={:.0} load_phase_ms={load_ms:.0} checkpoint_ms={checkpoint_ms:.1} journal_peak_sampled_bytes={peak_bytes}",
                load.trim(),
                load_ms + checkpoint_ms
            );
        }
    }
}
