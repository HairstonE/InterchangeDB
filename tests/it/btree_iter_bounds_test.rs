//! Q-05 / Q-37 regression tests: `BTreeScanIterator` must reject corrupt
//! leaf pages instead of following bogus `next_page_id` pointers off the
//! end of the buffer pool or yielding mismatched key/value arrays.
//!
//! The original (Q-05) bug was a silent follow: a corrupt page with
//! `next_page_id = u32::MAX` would cause the iterator to request a
//! non-existent page, and whatever the BPM did (panic, return junk,
//! depending on the path) would be the user-visible failure mode. The
//! Q-05 fix made the iterator validate the decoded leaf and the sibling
//! pointer, returning `Error::StorageCorrupted` with a precise diagnostic.
//!
//! Q-37 changed *how* that validation failure is handled: the same
//! leaf-shape check also has to catch a page a concurrent redistribute
//! legitimately changed mid-scan, so a failure first tries a re-seek from
//! the tree root instead of failing outright (see `iterator.rs`'s module
//! doc). The two tests below build a page whose corruption is permanent —
//! no tree mutation is racing it, so every re-seek's root descent lands
//! right back on the exact same broken page, every time. `reseek()` has
//! no same-page short-circuit — its termination argument is a plain
//! counter (`MAX_RESEEKS = 64` consecutive no-progress re-seeks), not a
//! same-page comparison (see `reseek()`'s doc comment: a torn-page cycle
//! through several mutually-broken pages, not just one, needs the
//! counter and would slip past a same-page check). So detection here
//! still happens, and still within the one `next()` call that runs the
//! whole retry loop internally — but only after up to `MAX_RESEEKS` (64)
//! re-seek attempts, not the original Q-05 behavior's immediate failure.

use std::ops::Bound;
use std::sync::Arc;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::common::{Error, PageId};
use interchangedb::engines::btree::{
    encode_leaf_node, BTreeHeaderPage, BTreeScanIterator, LeafNode,
};
use interchangedb::storage::MemoryDiskManager;

/// Build a fresh BPM with a small pool over in-memory backing.
fn fresh_bpm() -> Arc<BufferPoolManager> {
    let dm = MemoryDiskManager::new();
    Arc::new(BufferPoolManager::new(16, dm))
}

/// Allocate a new page, encode `leaf` into it, drop the write guard.
/// Returns the page id.
fn write_leaf(bpm: &BufferPoolManager, leaf: &LeafNode) -> PageId {
    let mut guard = bpm.new_page().unwrap();
    let pid = guard.page_id();
    encode_leaf_node(leaf, guard.as_mut_slice());
    drop(guard);
    pid
}

/// Allocate a header page whose root points at `root_page_id`. The Q-37
/// re-seek path needs a real header to re-descend from (unlike the Q-05
/// fix it replaces, which never looked past the single corrupt leaf).
fn write_header(bpm: &BufferPoolManager, root_page_id: PageId) -> PageId {
    let mut guard = bpm.new_page().unwrap();
    let pid = guard.page_id();
    let header = BTreeHeaderPage { root_page_id };
    header.encode(guard.as_mut_slice());
    drop(guard);
    pid
}

#[test]
fn out_of_range_next_page_id_returns_storage_corrupted() {
    let bpm = fresh_bpm();

    // Build a valid one-entry leaf, then set its sibling pointer to a
    // page id beyond the BPM's disk_page_count (which is small here).
    let mut leaf = LeafNode::new(10);
    leaf.keys.push(b"k1".to_vec());
    leaf.values.push(b"v1".to_vec());
    leaf.next_page_id = PageId(999_999); // far beyond any allocated page

    let pid = write_leaf(&bpm, &leaf);
    let header_pid = write_header(&bpm, pid);

    let mut iter =
        BTreeScanIterator::new(&bpm, header_pid, pid, Bound::Unbounded, Bound::Unbounded);

    // Nothing is racing this leaf's corruption, so every re-seek re-finds
    // the exact same `pid`. After `MAX_RESEEKS` (64) consecutive
    // no-progress re-seeks the counter-based check returns a typed error
    // — still within this one `next()` call, which runs the whole retry
    // loop internally.
    match iter.next().expect("expected an error item") {
        Err(Error::StorageCorrupted(msg)) => {
            assert!(
                msg.contains("no progress"),
                "diagnostic missing the no-progress reason: {}",
                msg
            );
        }
        other => panic!("expected StorageCorrupted, got: {:?}", other),
    }
}

#[test]
fn valid_invalid_terminator_iterates_cleanly() {
    // Regression guard: the bounds check must not reject `PageId::INVALID`
    // (the normal terminator for the leaf chain). A single-leaf tree with
    // next_page_id == INVALID is the most common scan shape.
    let bpm = fresh_bpm();

    let mut leaf = LeafNode::new(10);
    leaf.keys.push(b"a".to_vec());
    leaf.values.push(b"1".to_vec());
    leaf.keys.push(b"b".to_vec());
    leaf.values.push(b"2".to_vec());
    leaf.next_page_id = PageId::INVALID;

    let pid = write_leaf(&bpm, &leaf);

    // No re-seek is exercised by this test, so the header pointer is never
    // dereferenced — any value is fine.
    let mut iter = BTreeScanIterator::new(
        &bpm,
        PageId::INVALID,
        pid,
        Bound::Unbounded,
        Bound::Unbounded,
    );
    let collected: Vec<_> = (&mut iter).collect::<Result<_, _>>().unwrap();
    assert_eq!(
        collected,
        vec![
            (b"a".to_vec(), b"1".to_vec()),
            (b"b".to_vec(), b"2".to_vec())
        ]
    );
    assert!(iter.next().is_none());
}

#[test]
fn next_page_id_at_disk_page_count_is_out_of_range() {
    // Edge case: next_page_id exactly equal to disk_page_count is invalid
    // (page ids are 0..disk_page_count, exclusive). The check uses >=, not >.
    let bpm = fresh_bpm();

    let mut leaf = LeafNode::new(10);
    leaf.keys.push(b"k".to_vec());
    leaf.values.push(b"v".to_vec());

    let pid = write_leaf(&bpm, &leaf);
    // Allocate the header before reading disk_page_count, so `boundary`
    // reflects every page this test allocates — otherwise the header's own
    // allocation would push disk_page_count past `boundary` and the
    // "out of range" condition wouldn't hold by the time the iterator
    // checks it.
    let header_pid = write_header(&bpm, pid);
    let boundary = PageId(bpm.disk_page_count()); // == count, NOT count - 1

    // Patch next_page_id in place.
    let mut guard = bpm.fetch_page_write(pid).unwrap();
    let mut patched = leaf.clone();
    patched.next_page_id = boundary;
    encode_leaf_node(&patched, guard.as_mut_slice());
    drop(guard);

    // Same permanent-corruption shape as the test above: every re-seek
    // re-finds `pid`, and after `MAX_RESEEKS` (64) consecutive attempts
    // the counter-based check returns a typed error, still within this
    // one `next()` call.
    let mut iter =
        BTreeScanIterator::new(&bpm, header_pid, pid, Bound::Unbounded, Bound::Unbounded);
    match iter.next() {
        Some(Err(Error::StorageCorrupted(msg))) => {
            assert!(msg.contains("no progress"), "got: {}", msg);
        }
        other => panic!("expected StorageCorrupted, got: {:?}", other),
    }
}
