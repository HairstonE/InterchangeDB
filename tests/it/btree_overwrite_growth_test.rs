//! Q-76: does a B+Tree overwrite grow the data file?
//!
//! `BTreeEngine::put` on an existing key is get + delete + re-insert. When the
//! key is the only row, the delete empties the root leaf (the header root is
//! reset to INVALID) and the re-insert allocates a fresh leaf page. These tests
//! measure `BufferPoolManager::disk_page_count()` (in memory) and the data file
//! length (on disk) before and after repeated overwrites, to confirm or refute
//! that pages leak. Path 4 (workload-style) plus a recovery case (path 5 area).
//! Every assertion message carries the measured counts.

use std::ops::Bound;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::database::Database;
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::storage::engine::StorageEngine;
use interchangedb::storage::{FileDiskManager, MemoryDiskManager};

fn memory_engine() -> BTreeEngine {
    BTreeEngine::new(BufferPoolManager::new(256, MemoryDiskManager::new())).unwrap()
}

// Collects a full scan, failing on any `Err` item (a bare `count()` would
// count an error as a row).
fn scan_rows(engine: &BTreeEngine) -> Vec<(Vec<u8>, Vec<u8>)> {
    engine
        .scan_range(Bound::Unbounded, Bound::Unbounded)
        .collect::<interchangedb::common::Result<Vec<_>>>()
        .unwrap()
}

fn pages(engine: &BTreeEngine) -> u64 {
    engine.status().disk_size / interchangedb::common::config::PAGE_SIZE as u64
}

const PAGE_BYTES: u64 = interchangedb::common::config::PAGE_SIZE as u64;

// Covers: the only row overwritten 100 times, on every disk manager. Matters
// because the empty-root path used to allocate a new leaf each time. The file
// disk also asserts the length on the file system, not only the page count.
#[test]
fn q76_overwriting_the_only_row_does_not_grow_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("only_row.db");
    let disks: Vec<(&str, BTreeEngine)> = vec![
        ("memory", memory_engine()),
        (
            "file",
            BTreeEngine::new(BufferPoolManager::new(
                256,
                FileDiskManager::create(&path).unwrap(),
            ))
            .unwrap(),
        ),
    ];
    // Run every disk and assert once at the end, so one failing disk does not
    // hide the others.
    let mut failures = Vec::new();
    for (disk, engine) in &disks {
        engine.put(b"key", b"value-000").unwrap();
        let before = pages(engine);
        let length_before = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        for i in 0..100 {
            engine
                .put(b"key", format!("value-{i:03}").as_bytes())
                .unwrap();
        }
        let after = pages(engine);
        let length_after = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        println!("only_row[{disk}]: pages before={before} after={after}; file bytes before={length_before} after={length_after}");
        if after != before {
            failures.push(format!(
                "[{disk}] pages before={before} after={after} (100 overwrites)"
            ));
        }
        if *disk == "file" && length_after != length_before {
            failures.push(format!(
                "[{disk}] file bytes before={length_before} after={length_after} (100 overwrites)"
            ));
        }
        if *disk == "file" && length_after != after * PAGE_BYTES {
            failures.push(format!(
                "[{disk}] file length {length_after} vs pages {after} * {PAGE_BYTES}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("; "));
}

// Covers: overwrite among many rows. Leaf is not emptied, so no growth expected.
#[test]
fn q76_overwriting_one_row_among_many_does_not_grow_the_file() {
    let engine = memory_engine();
    for i in 0..1000 {
        engine
            .put(format!("key-{i:05}").as_bytes(), b"value-0000")
            .unwrap();
    }
    let before = pages(&engine);
    for i in 0..1000 {
        engine
            .put(b"key-00500", format!("value-{:04}", i % 10000).as_bytes())
            .unwrap();
    }
    let after = pages(&engine);
    println!("one_of_many: pages before={before} after={after}");
    assert_eq!(
        after, before,
        "pages before={before} after={after} (1000 overwrites of one key)"
    );
}

#[test]
fn q76_overwriting_every_row_once_does_not_grow_the_file() {
    let engine = memory_engine();
    for i in 0..1000 {
        engine
            .put(format!("key-{i:05}").as_bytes(), b"value-0000")
            .unwrap();
    }
    let before = pages(&engine);
    for i in 0..1000 {
        engine
            .put(format!("key-{i:05}").as_bytes(), b"value-1111")
            .unwrap();
    }
    let after = pages(&engine);
    println!("every_row: pages before={before} after={after}");
    assert_eq!(
        after, before,
        "pages before={before} after={after} (every key overwritten once)"
    );
}

// Covers: whether freed pages are ever reused. May be a known limit.
#[test]
#[ignore = "no page reuse, task 129 part 2"]
fn q76_delete_all_then_reinsert_cycles_do_not_grow_the_file() {
    let engine = BTreeEngine::new(BufferPoolManager::new(1024, MemoryDiskManager::new())).unwrap();
    let mut after_cycle_2 = 0;
    let mut after_cycle_50 = 0;
    for cycle in 1..=50 {
        for i in 0..500 {
            engine
                .put(format!("key-{i:05}").as_bytes(), b"value-0000")
                .unwrap();
        }
        for i in 0..500 {
            engine.delete(format!("key-{i:05}").as_bytes()).unwrap();
        }
        if cycle == 2 {
            after_cycle_2 = pages(&engine);
        }
        if cycle == 50 {
            after_cycle_50 = pages(&engine);
        }
    }
    println!("cycles: pages after_cycle_2={after_cycle_2} after_cycle_50={after_cycle_50}");
    assert!(
        after_cycle_50 <= after_cycle_2,
        "pages after_cycle_2={after_cycle_2} after_cycle_50={after_cycle_50}"
    );
}

fn open_file_db(dir: &std::path::Path) -> Database<BTreeEngine> {
    let path = dir.join("test.db");
    let dm = if path.exists() {
        FileDiskManager::open(&path).unwrap()
    } else {
        FileDiskManager::create(&path).unwrap()
    };
    let engine = BTreeEngine::new(BufferPoolManager::new(1000, dm)).unwrap();
    Database::open(dir, engine).unwrap()
}

// Reopens `dir` ten times and returns the data file length after the drop
// that precedes the first reopen, then after every reopen.
// The engine's own page count is read from the reopened database before it is
// dropped, so the assertion does not rest on the file length alone.
fn reopen_lengths(dir: &std::path::Path) -> (u64, Vec<u64>) {
    let data_file = dir.join("test.db");
    let baseline = std::fs::metadata(&data_file).unwrap().len();
    let mut lengths = Vec::new();
    for reopen in 1..=10 {
        let db = open_file_db(dir);
        let engine_pages = db.status().disk_size / PAGE_BYTES;
        assert_eq!(
            engine_pages,
            baseline / PAGE_BYTES,
            "reopen {reopen}: engine page count {engine_pages} vs baseline {} pages ({baseline} bytes)",
            baseline / PAGE_BYTES
        );
        drop(db);
        lengths.push(std::fs::metadata(&data_file).unwrap().len());
    }
    (baseline, lengths)
}

// Covers: WAL replay of an already-flushed committed put on each reopen
// (commit, then flush). Baseline is the length before the first reopen.
#[test]
fn q76_replay_after_reopen_does_not_grow_the_file() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open_file_db(dir.path());
        db.put(b"key", b"value").unwrap();
        db.flush().unwrap();
    }
    let (baseline, lengths) = reopen_lengths(dir.path());
    println!("replay[commit-then-flush]: baseline={baseline} after each reopen={lengths:?}");
    for (i, length) in lengths.iter().enumerate() {
        assert_eq!(
            *length,
            baseline,
            "[commit-then-flush] baseline={baseline} (pages {}) but after reopen {} = {length} (pages {}); all: {lengths:?}",
            baseline / PAGE_BYTES,
            i + 1,
            length / PAGE_BYTES
        );
    }
}

// Covers: flush-then-commit. The row is committed and flushed, then the SAME
// key is overwritten and committed with no flush. Recovery replays the
// overwrite into the tree; it may write pages but must not allocate any, so
// every reopen must keep the pre-recovery page count.
#[test]
fn q76_replay_of_unflushed_overwrite_does_not_grow_the_file() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open_file_db(dir.path());
        db.put(b"key", b"value-1").unwrap();
        db.flush().unwrap();
        db.put(b"key", b"value-2").unwrap();
    }
    let (baseline, lengths) = reopen_lengths(dir.path());
    println!("replay[flush-then-commit]: baseline={baseline} after each reopen={lengths:?}");
    for (i, length) in lengths.iter().enumerate() {
        assert_eq!(
            *length,
            baseline,
            "[flush-then-commit] baseline={baseline} (pages {}) but after reopen {} = {length} (pages {}); all: {lengths:?}",
            baseline / PAGE_BYTES,
            i + 1,
            length / PAGE_BYTES
        );
    }
    let db = open_file_db(dir.path());
    assert_eq!(db.get(b"key").unwrap(), Some(b"value-2".to_vec()));
}

// Covers: the exact sequence from the task. A row is written in a transaction,
// the engine is flushed while that transaction is still active, then the
// transaction commits and the database is dropped with no checkpoint. Recovery
// replays the committed put onto a tree that already holds the row; it must
// not allocate a page. Baseline is the length and page count before reopen 1.
#[test]
fn q76_replay_of_a_row_flushed_before_its_commit_does_not_grow_the_file() {
    use interchangedb::txn::TxnMode;

    let dir = tempfile::tempdir().unwrap();
    {
        let db = open_file_db(dir.path());
        let txn = db.begin_txn(TxnMode::ReadWrite).unwrap();
        db.txn_put(txn, b"key", b"value").unwrap();
        db.flush().unwrap();
        db.commit_txn(txn).unwrap();
    }
    let (baseline, lengths) = reopen_lengths(dir.path());
    println!("replay[flush-before-commit]: baseline={baseline} after each reopen={lengths:?}");
    for (i, length) in lengths.iter().enumerate() {
        assert_eq!(
            *length,
            baseline,
            "[flush-before-commit] baseline={baseline} (pages {}) but after reopen {} = {length} (pages {}); all: {lengths:?}",
            baseline / PAGE_BYTES,
            i + 1,
            length / PAGE_BYTES
        );
    }
    let db = open_file_db(dir.path());
    let txn = db.begin_txn(TxnMode::ReadOnly).unwrap();
    assert_eq!(db.txn_get(txn, b"key").unwrap(), Some(b"value".to_vec()));
    db.commit_txn(txn).unwrap();
}

// Covers: a tree emptied by deletes behaves like a new tree (get, scan, count
// empty; reinsert reads back; survives a reopen). Guards the Q-76 fix that
// keeps an emptied root leaf instead of resetting the root pointer.
#[test]
fn q76_empty_tree_after_delete_behaves_like_a_new_tree() {
    let engine = memory_engine();
    for i in 0..5 {
        engine.put(format!("k{i}").as_bytes(), b"v").unwrap();
    }
    for i in 0..5 {
        engine.delete(format!("k{i}").as_bytes()).unwrap();
    }
    assert_eq!(engine.get(b"k0").unwrap(), None);
    assert_eq!(
        scan_rows(&engine).len(),
        0,
        "scan rows: {:?}",
        scan_rows(&engine)
    );
    assert_eq!(engine.status().keys, 0);
    for i in 0..5 {
        engine
            .put(format!("k{i}").as_bytes(), format!("w{i}").as_bytes())
            .unwrap();
    }
    for i in 0..5 {
        assert_eq!(
            engine.get(format!("k{i}").as_bytes()).unwrap(),
            Some(format!("w{i}").into_bytes())
        );
    }
    assert_eq!(
        scan_rows(&engine).len(),
        5,
        "scan rows: {:?}",
        scan_rows(&engine)
    );
    assert_eq!(engine.status().keys, 5);

    // Same on a file: empty, reopen, read back.
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open_file_db(dir.path());
        db.put(b"a", b"1").unwrap();
        db.delete(b"a").unwrap();
        db.flush().unwrap();
    }
    {
        let db = open_file_db(dir.path());
        assert_eq!(db.get(b"a").unwrap(), None);
        db.put(b"a", b"2").unwrap();
        db.flush().unwrap();
    }
    let db = open_file_db(dir.path());
    assert_eq!(db.get(b"a").unwrap(), Some(b"2".to_vec()));
}

// Measurement probe (release): milliseconds and final page count.
#[test]
#[ignore = "measurement probe, run with --release --nocapture"]
fn q76_probe_overwrite_timing() {
    let engine = BTreeEngine::new(BufferPoolManager::new(1024, MemoryDiskManager::new())).unwrap();
    for i in 0..1000 {
        engine
            .put(format!("key-{i:05}").as_bytes(), b"value-0000")
            .unwrap();
    }
    let start = std::time::Instant::now();
    for i in 0..200_000u32 {
        engine
            .put(b"key-00500", format!("value-{:04}", i % 10000).as_bytes())
            .unwrap();
    }
    println!(
        "PROBE (i) overwrite among 1000: {} ms, pages {}",
        start.elapsed().as_millis(),
        pages(&engine)
    );

    let engine = BTreeEngine::new(BufferPoolManager::new(1024, MemoryDiskManager::new())).unwrap();
    let start = std::time::Instant::now();
    for _ in 0..200_000u32 {
        engine.put(b"key", b"value-0000").unwrap();
        engine.delete(b"key").unwrap();
    }
    println!(
        "PROBE (ii) put/delete single key: {} ms, pages {}",
        start.elapsed().as_millis(),
        pages(&engine)
    );
}

// Covers: engine level, no MVCC. A delete physically empties the root leaf
// (through `Database` a delete writes a tombstone entry, so the root leaf is
// never empty there). The emptied tree is flushed, the engine dropped and
// reopened on the same file; it must read empty, accept inserts into the
// retained root leaf, and not allocate a page.
#[test]
fn q76_engine_file_empty_root_reopens_like_a_new_tree() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("engine.db");
    let open = || {
        let dm = if path.exists() {
            FileDiskManager::open(&path).unwrap()
        } else {
            FileDiskManager::create(&path).unwrap()
        };
        BTreeEngine::new(BufferPoolManager::new(256, dm)).unwrap()
    };

    let pages_before_drop = {
        let engine = open();
        engine.put(b"key", b"value").unwrap();
        engine.delete(b"key").unwrap();
        assert_eq!(engine.status().keys, 0, "delete must empty the root leaf");
        engine.flush().unwrap();
        pages(&engine)
    };

    let engine = open();
    assert_eq!(engine.get(b"key").unwrap(), None);
    assert_eq!(
        scan_rows(&engine).len(),
        0,
        "scan rows: {:?}",
        scan_rows(&engine)
    );
    engine.put(b"key", b"again").unwrap();
    assert_eq!(engine.get(b"key").unwrap(), Some(b"again".to_vec()));
    assert_eq!(
        scan_rows(&engine).len(),
        1,
        "scan rows: {:?}",
        scan_rows(&engine)
    );
    let pages_after_reopen_insert = pages(&engine);
    println!("engine_file: pages before drop={pages_before_drop} after reopen+insert={pages_after_reopen_insert}");
    assert_eq!(
        pages_after_reopen_insert, pages_before_drop,
        "pages before drop={pages_before_drop} after reopen+insert={pages_after_reopen_insert}"
    );
}

// Covers: a torn write to the retained empty root must be detected, not read
// as a healthy tree. The injector keeps only the 13-byte header, so the node
// type byte reads zero (Internal) while the stored checksum no longer matches.
// `is_empty` must return `StorageCorrupted`; every other reader of the root
// must also detect it (corruption error or the repo's checksum panic).
fn torn_root_case(keep: usize) {
    use std::panic::{catch_unwind, AssertUnwindSafe};

    use interchangedb::common::{Error, PageId};
    use interchangedb::engines::btree::{BTree, BTreeHeaderPage};
    use testkit::faults::FaultInjectionDiskManager;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(format!("torn_root_{keep}.db"));
    {
        let dm = FaultInjectionDiskManager::new(FileDiskManager::create(&path).unwrap())
            .with_torn_next_node_write(keep);
        let bpm = BufferPoolManager::new(64, dm);
        let header_page = bpm.new_page().unwrap();
        let header_id = header_page.page_id();
        {
            let mut guard = header_page;
            BTreeHeaderPage::new().encode(guard.as_mut_slice());
        }
        assert_eq!(header_id, PageId::new(0));
        let tree = BTree::with_sizes(&bpm, header_id, 8, 9);
        tree.insert(b"key", b"value").unwrap();
        assert!(tree.delete(b"key").unwrap());
        assert!(
            tree.is_empty().unwrap(),
            "emptied root must read empty before the tear"
        );
        bpm.flush_all_pages().unwrap();
    }

    let reopen = || BufferPoolManager::new(64, FileDiskManager::open(&path).unwrap());
    let describe = |outcome: std::thread::Result<Result<String, Error>>| match outcome {
        Err(payload) => {
            let message = payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default();
            // Only the header-keeping tear is asserted for the general readers:
            // the zero-checksum tear (keep = 1) is outside their checksum guard
            // by repo rule, so it is measured and printed, not asserted.
            assert!(
                keep == 1 || message.contains("checksum mismatch"),
                "[keep={keep}] panic without a corruption message: {message:?}"
            );
            format!("panic: {message}")
        }
        Ok(Err(Error::StorageCorrupted(message))) => format!("StorageCorrupted: {message}"),
        Ok(other) if keep == 1 => format!("NOT DETECTED: {other:?}"),
        Ok(other) => panic!("[keep={keep}] torn root silently accepted: {other:?}"),
    };

    // is_empty must be an Err, not a panic and not Ok(false).
    let bpm = reopen();
    let tree = BTree::with_sizes(&bpm, PageId::new(0), 8, 9);
    match tree.is_empty() {
        Err(Error::StorageCorrupted(message)) => {
            println!("[keep={keep}] is_empty: StorageCorrupted: {message}")
        }
        other => panic!("[keep={keep}] is_empty on a torn root returned {other:?}"),
    }

    let bpm = reopen();
    let tree = BTree::with_sizes(&bpm, PageId::new(0), 8, 9);
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        tree.get(b"key").map(|v| format!("{v:?}"))
    }));
    println!("[keep={keep}] get: {}", describe(outcome));

    let bpm = reopen();
    let tree = BTree::with_sizes(&bpm, PageId::new(0), 8, 9);
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        tree.insert(b"key", b"value").map(|v| format!("{v:?}"))
    }));
    println!("[keep={keep}] insert: {}", describe(outcome));

    let bpm = reopen();
    let tree = BTree::with_sizes(&bpm, PageId::new(0), 8, 9);
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        tree.scan(..).and_then(|mut scan| match scan.next() {
            Some(Err(e)) => Err(e),
            other => Ok(format!("{:?}", other.map(|r| r.is_ok()))),
        })
    }));
    println!("[keep={keep}] scan: {}", describe(outcome));
}

// Covers: both tears of the retained empty root. keep = header size leaves a
// stale checksum; keep = 1 leaves only the page-type byte, so the checksum is
// zero as well. One body, both tears.
#[test]
fn q76_torn_retained_root_is_detected() {
    torn_root_case(interchangedb::PageHeader::SIZE);
    torn_root_case(1);
}

// Covers: Q-76 part 2 (not fixed here). In a multi-leaf tree, overwriting the
// largest key with a same-size large value deletes then re-inserts it; the
// delete merges the last leaf and the insert splits it again, allocating a
// page per overwrite. Red until overwrite happens in place or pages are reused.
#[test]
#[ignore = "Q-76 part 2, task 129"]
fn q76_overwriting_the_last_key_with_large_values_does_not_grow_the_file() {
    let engine = BTreeEngine::new(BufferPoolManager::new(1024, MemoryDiskManager::new())).unwrap();
    let value = vec![b'x'; 2000];
    for i in 0..30 {
        engine
            .put(format!("key-{i:03}").as_bytes(), &value)
            .unwrap();
    }
    let before = pages(&engine);
    for _ in 0..100 {
        engine.put(b"key-029", &value).unwrap();
    }
    let after = pages(&engine);
    println!("last_key_large: pages before={before} after={after}");
    assert_eq!(
        after, before,
        "pages before={before} after={after} (100 same-size overwrites of the last key, 30 keys x 2000 bytes)"
    );
}

// Covers: a valid root whose CRC32 is exactly zero must not read as corrupt.
// `is_empty` once treated stored checksum 0 as corruption. The leaf encoder
// keeps stale bytes past the entries, so the value written before the delete
// still feeds the CRC of the emptied page. Tree: leaf max 8, internal max 9,
// key `key`, value bytes found by the reviewer (see ZERO_CRC_VALUE).
const ZERO_CRC_VALUE: [u8; 4] = [0xed, 0x2f, 0x81, 0x76];

#[test]
fn q76_root_whose_checksum_is_zero_is_not_corruption() {
    use interchangedb::common::PageId;
    use interchangedb::engines::btree::{BTree, BTreeHeaderPage};
    use interchangedb::PageHeader;

    let bpm = BufferPoolManager::new(64, MemoryDiskManager::new());
    let header_page = bpm.new_page().unwrap();
    let header_id = header_page.page_id();
    {
        let mut guard = header_page;
        BTreeHeaderPage::new().encode(guard.as_mut_slice());
    }
    let tree = BTree::with_sizes(&bpm, header_id, 8, 9);
    tree.insert(b"key", &ZERO_CRC_VALUE).unwrap();
    assert!(tree.delete(b"key").unwrap());

    let root_id: PageId = {
        let guard = bpm.fetch_page_read(header_id).unwrap();
        BTreeHeaderPage::decode(guard.as_slice()).root_page_id
    };
    let guard = bpm.fetch_page_read(root_id).unwrap();
    let data = guard.as_slice();
    let stored = u32::from_le_bytes(
        data[PageHeader::OFFSET_CHECKSUM..PageHeader::OFFSET_CHECKSUM + 4]
            .try_into()
            .unwrap(),
    );
    let computed = PageHeader::compute_checksum(data);
    println!("zero_crc: stored={stored} computed={computed} for value {ZERO_CRC_VALUE:02x?}");
    assert_eq!(
        (stored, computed),
        (0, 0),
        "precondition: the emptied root must have stored == computed == 0"
    );
    drop(guard);
    assert!(
        tree.is_empty().unwrap(),
        "a valid root with CRC 0 must read as empty"
    );
}

// Covers: the retained empty root must be the only leaf, with no sibling
// links. In this sequence (leaf max 6, internal max 3) deleting the right
// subtree leaves its emptied leaf linked from the surviving leaf; the tree
// then shrinks to that leaf and the last delete retains it with a stale
// `next_page_id`, so `count_leaves` reads 2. Repeating the cycle chains more
// empty leaves until a scan of the empty tree fails on the page bound.
const STALE_LINK_DELETE_ORDER: [u8; 20] = [
    6, 13, 16, 17, 15, 11, 1, 18, 4, 20, 19, 7, 5, 12, 3, 14, 8, 9, 2, 10,
];

fn stale_link_tree(bpm: &BufferPoolManager) -> interchangedb::engines::btree::BTree<'_> {
    use interchangedb::engines::btree::{BTree, BTreeHeaderPage};

    let header_page = bpm.new_page().unwrap();
    let header_id = header_page.page_id();
    {
        let mut guard = header_page;
        BTreeHeaderPage::new().encode(guard.as_mut_slice());
    }
    BTree::with_sizes(bpm, header_id, 6, 3)
}

fn stale_link_cycle(tree: &interchangedb::engines::btree::BTree<'_>) {
    for key in 1..=20u8 {
        assert!(tree.insert(&[key], &[key]).unwrap());
    }
    for key in STALE_LINK_DELETE_ORDER {
        assert!(tree.delete(&[key]).unwrap(), "key {key} must exist");
    }
}

// Asserts the final emptied state only. The single-leaf non-empty states along
// the sequence can still hold a stale link; that is the stale-chain task's
// subject, not this one.
#[test]
fn q76_emptied_tree_has_one_leaf_and_no_sibling_links() {
    let bpm = BufferPoolManager::new(512, MemoryDiskManager::new());
    let tree = stale_link_tree(&bpm);
    let mut leaf_counts = Vec::new();
    for cycle in 0..200 {
        stale_link_cycle(&tree);
        let leaves = tree.count_leaves().unwrap();
        leaf_counts.push(leaves);
        assert_eq!(
            leaves, 1,
            "cycle {cycle}: count_leaves after emptying; so far {leaf_counts:?}"
        );
        let started = std::time::Instant::now();
        let scanned = tree
            .scan(..)
            .unwrap()
            .collect::<interchangedb::common::Result<Vec<_>>>()
            .unwrap();
        assert!(
            scanned.is_empty(),
            "cycle {cycle}: scan of the emptied tree: {scanned:?}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "cycle {cycle}: empty scan took {:?}",
            started.elapsed()
        );
    }
    println!(
        "emptied tree: count_leaves per cycle (first 5 / last) = {:?} / {:?}",
        &leaf_counts[..5],
        leaf_counts.last()
    );
}

// Probe: while the tree is non-empty, does the leaf chain (`count_leaves`)
// hold more leaves than the tree reaches from its root? Prints, per delete,
// chain length vs reachable leaves. Run on any code; not an assertion.
#[test]
#[ignore = "measurement probe, run with --nocapture"]
fn q76_probe_leaf_chain_vs_reachable() {
    use interchangedb::common::PageId;
    use interchangedb::engines::btree::BTreeHeaderPage;

    fn reachable(
        tree: &interchangedb::engines::btree::BTree<'_>,
        bpm: &BufferPoolManager,
        header_id: PageId,
    ) -> usize {
        let root = {
            let guard = bpm.fetch_page_read(header_id).unwrap();
            BTreeHeaderPage::decode(guard.as_slice()).root_page_id
        };
        if root == PageId::INVALID {
            return 0;
        }
        let mut stack = vec![root];
        let mut leaves = 0;
        while let Some(page) = stack.pop() {
            match tree.read_internal(page) {
                Ok(internal) => stack.extend(internal.children.iter().copied()),
                Err(_) => leaves += 1,
            }
        }
        leaves
    }

    let bpm = BufferPoolManager::new(512, MemoryDiskManager::new());
    let tree = stale_link_tree(&bpm);
    let header_id = PageId::new(0);
    for key in 1..=20u8 {
        tree.insert(&[key], &[key]).unwrap();
    }
    println!(
        "PROBE start: chain={} reachable={}",
        tree.count_leaves().unwrap(),
        reachable(&tree, &bpm, header_id)
    );
    for key in STALE_LINK_DELETE_ORDER {
        tree.delete(&[key]).unwrap();
        println!(
            "PROBE after delete {key:>2}: chain={} reachable={}",
            tree.count_leaves().unwrap(),
            reachable(&tree, &bpm, header_id)
        );
    }
}

// Covers: a file written by older code can hold a single root leaf that still
// links to a stale sibling. Deleting the last key must clear those links, so
// the emptied tree has one leaf and scans empty without walking the orphan.
// The old state is built by hand: rewrite the root leaf with a `next_page_id`
// that points at another allocated empty leaf.
#[test]
fn q76_emptied_root_with_old_stale_links_scans_empty() {
    use interchangedb::common::PageId;
    use interchangedb::engines::btree::{decode_leaf_node, encode_leaf_node};
    use interchangedb::engines::btree::{BTreeHeaderPage, LeafNode};

    let bpm = BufferPoolManager::new(64, MemoryDiskManager::new());
    let tree = stale_link_tree(&bpm);
    assert!(tree.insert(b"k", b"v").unwrap());

    let root_id = {
        let guard = bpm.fetch_page_read(PageId::new(0)).unwrap();
        BTreeHeaderPage::decode(guard.as_slice()).root_page_id
    };
    // The orphan: a valid empty leaf the root will link to.
    let orphan_id = {
        let mut guard = bpm.new_page().unwrap();
        encode_leaf_node(&LeafNode::new(6), guard.as_mut_slice());
        guard.page_id()
    };
    {
        let mut guard = bpm.fetch_page_write(root_id).unwrap();
        let mut root = decode_leaf_node(guard.as_slice());
        root.next_page_id = orphan_id;
        encode_leaf_node(&root, guard.as_mut_slice());
    }
    assert_eq!(
        tree.count_leaves().unwrap(),
        2,
        "precondition: stale link in place"
    );

    assert!(tree.delete(b"k").unwrap());
    assert_eq!(
        tree.count_leaves().unwrap(),
        1,
        "emptied root must have no links"
    );
    let rows = tree
        .scan(..)
        .unwrap()
        .collect::<interchangedb::common::Result<Vec<_>>>()
        .unwrap();
    assert!(rows.is_empty(), "scan of the emptied tree: {rows:?}");

    assert!(tree.insert(b"k2", b"v2").unwrap());
    let rows = tree
        .scan(..)
        .unwrap()
        .collect::<interchangedb::common::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(rows, vec![(b"k2".to_vec(), b"v2".to_vec())]);
}
