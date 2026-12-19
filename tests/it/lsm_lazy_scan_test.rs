//! DB-77: the LSM range scan is lazy and bounded.
//!
//! The scan contract itself is proven across engines by the conformance and
//! equivalence suites (`engine_conformance`, `cross_engine_differential`).
//! These tests cover what is specific to the LSM implementation (testkit
//! rule 6: impl-specific behavior stays out of the matrix):
//! - a model differential over random workloads with random early stops
//!   (path 4, property-based workloads);
//! - point-in-time content of a scan held across a flush and a compaction;
//! - the laziness guard: an early stop reads a bounded number of blocks;
//! - a corrupt block surfaces as an error at that point (path 5, detected
//!   corruption);
//! - a threaded stress of scans against concurrent flushes and compactions.
//!
//! The trait's scan is forward-only (`ScanIterator` in idb-core), so there is
//! no reverse scan to test.

use std::collections::BTreeMap;
use std::io::{Seek, SeekFrom, Write};
use std::ops::Bound;
use std::sync::{Arc, Mutex};

use interchangedb::common::Error;
use interchangedb::engines::lsm::LsmTree;
use proptest::prelude::*;

/// SSTable data block size (`sstable.rs`): data blocks start at offset 0.
const BLOCK_BYTES: u64 = 4096;

fn key(index: u32) -> Vec<u8> {
    index.to_be_bytes().to_vec()
}

fn range_of(
    model: &BTreeMap<Vec<u8>, Vec<u8>>,
    bounds: &(Bound<Vec<u8>>, Bound<Vec<u8>>),
) -> Vec<(Vec<u8>, Vec<u8>)> {
    model
        .range::<Vec<u8>, _>(bounds.clone())
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

fn all_ok(
    rows: impl Iterator<Item = interchangedb::common::Result<(Vec<u8>, Vec<u8>)>>,
) -> Vec<(Vec<u8>, Vec<u8>)> {
    rows.map(|row| row.unwrap()).collect()
}

/// SSTable runs a scan over `levels` would open: one per L0 table and one
/// per non-empty lower level (an upper bound; pruning can only lower it).
fn run_count(tree: &LsmTree) -> u64 {
    let levels = tree.level_state().levels;
    let lower = levels[1..].iter().filter(|level| !level.is_empty()).count();
    (levels[0].len() + lower) as u64
}

#[derive(Debug, Clone)]
enum Op {
    Put(u32, usize),
    Delete(u32),
    Flush,
    /// Scan a range, stop after `stop` rows; with `flush_mid`, half way
    /// through, flush (which may compact) and overwrite a key in the range.
    Scan {
        bounds: (Bound<Vec<u8>>, Bound<Vec<u8>>),
        stop: usize,
        flush_mid: bool,
    },
}

const MODEL_KEYS: u32 = 300;

fn bound_strategy() -> impl Strategy<Value = (Bound<Vec<u8>>, Bound<Vec<u8>>)> {
    (0u8..3, 0..MODEL_KEYS + 10, 0u8..3, 0..MODEL_KEYS + 10).prop_map(
        |(start_kind, a, end_kind, b)| {
            let (low, high) = (a.min(b), a.max(b));
            let make = |kind: u8, index: u32| match kind {
                0 => Bound::Included(key(index)),
                1 => Bound::Excluded(key(index)),
                _ => Bound::Unbounded,
            };
            let start = make(start_kind, low);
            // `BTreeMap::range` (and so the scan, as before DB-77) refuses an
            // empty excluded-excluded range; make such an end inclusive.
            let end = match (&start, make(end_kind, high)) {
                (Bound::Excluded(s), Bound::Excluded(e)) if *s == e => Bound::Included(e),
                (_, end) => end,
            };
            (start, end)
        },
    )
}

fn op_strategy() -> impl Strategy<Value = Op> {
    prop_oneof![
        6 => (0..MODEL_KEYS, 0usize..300).prop_map(|(k, len)| Op::Put(k, len)),
        2 => (0..MODEL_KEYS).prop_map(Op::Delete),
        1 => Just(Op::Flush),
        2 => (bound_strategy(), 0usize..400, any::<bool>())
            .prop_map(|(bounds, stop, flush_mid)| Op::Scan { bounds, stop, flush_mid }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// Path 4. The lazy scan against a `BTreeMap` model over random puts,
    /// deletes, flushes (and the compactions they trigger: a 2 KiB memtable
    /// makes many tables, and compaction makes multi-block L1 tables), and
    /// scans of random ranges and bound kinds with random early stops. A
    /// scan with `flush_mid` is held open across a flush, a possible
    /// compaction, and a write, and must still return the content at open.
    #[test]
    fn lazy_scan_matches_model(ops in prop::collection::vec(op_strategy(), 1..250)) {
        let dir = tempfile::tempdir().unwrap();
        let tree = LsmTree::open_with_memtable_size(dir.path(), 2048).unwrap();
        let mut model = BTreeMap::new();
        for op in ops {
            match op {
                Op::Put(k, len) => {
                    let value = vec![(k % 251) as u8; len];
                    tree.put(key(k), value.clone()).unwrap();
                    model.insert(key(k), value);
                }
                Op::Delete(k) => {
                    tree.delete(key(k)).unwrap();
                    model.remove(&key(k));
                }
                Op::Flush => tree.flush_memtable().unwrap(),
                Op::Scan { bounds, stop, flush_mid } => {
                    let expected: Vec<_> = range_of(&model, &bounds).into_iter().take(stop).collect();
                    let mut scan = tree.scan_iter(bounds.clone()).take(stop);
                    let mut actual = all_ok(scan.by_ref().take(stop / 2));
                    if flush_mid {
                        tree.flush_memtable().unwrap();
                        let written = match &bounds.0 {
                            Bound::Included(k) | Bound::Excluded(k) => k.clone(),
                            Bound::Unbounded => key(0),
                        };
                        tree.put(written.clone(), b"after open".to_vec()).unwrap();
                        model.insert(written, b"after open".to_vec());
                    }
                    actual.extend(all_ok(scan));
                    prop_assert_eq!(actual, expected);
                }
            }
        }
        let full = range_of(&model, &(Bound::Unbounded, Bound::Unbounded));
        prop_assert_eq!(all_ok(tree.scan_iter(..)), full);
    }
}

/// A scan opened before a flush and a compaction, and consumed after, returns
/// exactly the content at open. How: three L0 tables plus memtable entries;
/// open a scan and read 10 rows; then overwrite and delete everything and
/// flush until compaction has merged L0 away and unlinked the input files
/// the scan reads; then the rest of the scan must equal the snapshot. The
/// unlinked files stay readable through the scan's open readers.
#[test]
fn scan_held_across_flush_and_compaction_returns_point_in_time_content() {
    let dir = tempfile::tempdir().unwrap();
    let tree = LsmTree::open(dir.path()).unwrap();
    let mut model = BTreeMap::new();
    for round in 0..3u32 {
        for k in (round..400).step_by(3) {
            let value = format!("round {round} key {k}").into_bytes();
            tree.put(key(k), value.clone()).unwrap();
            model.insert(key(k), value);
        }
        tree.flush_memtable().unwrap();
    }
    for k in (0..400).step_by(7) {
        tree.delete(key(k)).unwrap();
        model.remove(&key(k));
    }
    assert_eq!(tree.level_state().levels[0].len(), 3);
    let snapshot_files: Vec<_> = tree.level_state().levels[0]
        .iter()
        .map(|m| m.path.clone())
        .collect();
    let expected = range_of(&model, &(Bound::Unbounded, Bound::Unbounded));

    let mut scan = tree.scan_iter(..);
    let mut actual = all_ok(scan.by_ref().take(10));

    for round in 0..2u32 {
        for k in 0..400 {
            if k % 5 == 0 {
                tree.delete(key(k)).unwrap();
            } else {
                tree.put(key(k), format!("later {round}").into_bytes())
                    .unwrap();
            }
        }
        tree.flush_memtable().unwrap();
    }
    assert!(tree.level_state().levels[0].len() < 3, "compaction ran");
    for path in &snapshot_files {
        assert!(
            !path.exists(),
            "compaction unlinked the input {}",
            path.display()
        );
    }

    actual.extend(all_ok(scan));
    assert_eq!(actual, expected);
}

/// The laziness guard (DB-77 regression). A scan that stops after a few rows
/// reads at most two blocks per run (the seek block, plus one more when the
/// start falls after a block's last key), however large the range. How:
/// 20,000 keys of 100-byte values in a tree with a 64 KiB memtable (many
/// flushes and compactions, hundreds of blocks); open-ended scans from the
/// start and from the middle take 5 rows; the block count must be bounded by
/// the run count, far below the tables' blocks.
#[test]
fn scan_stopping_early_reads_a_bounded_number_of_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let tree = LsmTree::open_with_memtable_size(dir.path(), 64 * 1024).unwrap();
    for k in 0..20_000u32 {
        tree.put(key(k.wrapping_mul(7919) % 20_000), vec![1u8; 100])
            .unwrap();
    }
    tree.flush_memtable().unwrap();
    let levels = tree.level_state().levels;
    let total_blocks: u64 = levels
        .iter()
        .flatten()
        .map(|m| m.file_size / BLOCK_BYTES)
        .sum();
    let bound = 2 * run_count(&tree);
    assert!(
        total_blocks > 20 * bound,
        "the data spans many blocks: {total_blocks}"
    );

    for start in [Bound::Unbounded, Bound::Included(key(10_000))] {
        let mut scan = tree.scan_iter((start.clone(), Bound::Unbounded));
        let rows = all_ok(scan.by_ref().take(5));
        assert_eq!(rows.len(), 5);
        assert!(
            scan.blocks_read() <= bound,
            "start {start:?}: read {} blocks, bound {bound}",
            scan.blocks_read()
        );
        assert!(scan.blocks_read() >= 1);
    }
}

/// Path 5 (detected corruption). A corrupt block in the middle of a range
/// surfaces as `StorageCorrupted` at that block, and not before. How: one
/// SSTable of 200 keys, 4-byte keys and 100-byte values: an entry takes
/// 2 + 4 + 2 + 100 = 108 bytes, so a 4094-byte block holds 37 entries and
/// block 2 starts at key 74. Block 2's first key length is overwritten with
/// 0xFFFF (in place, so the open reader sees it). A scan yields keys 0..74,
/// reading only blocks 0 and 1, then one error, then ends.
#[test]
fn corrupt_block_mid_range_surfaces_an_error_at_that_point() {
    let dir = tempfile::tempdir().unwrap();
    let tree = LsmTree::open(dir.path()).unwrap();
    for k in 0..200u32 {
        tree.put(key(k), vec![2u8; 100]).unwrap();
    }
    tree.flush_memtable().unwrap();
    let path = tree.level_state().levels[0][0].path.clone();
    let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(SeekFrom::Start(2 * BLOCK_BYTES)).unwrap();
    file.write_all(&[0xFF, 0xFF]).unwrap();
    file.sync_all().unwrap();

    let mut scan = tree.scan_iter(..);
    let good = all_ok(scan.by_ref().take(74));
    let expected: Vec<_> = (0..74).map(|k| (key(k), vec![2u8; 100])).collect();
    assert_eq!(good, expected);
    assert_eq!(
        scan.blocks_read(),
        2,
        "nothing past the good blocks was read"
    );
    match scan.next() {
        Some(Err(Error::StorageCorrupted(_))) => {}
        other => panic!("expected StorageCorrupted, got {other:?}"),
    }
    assert!(scan.next().is_none(), "the scan ends after the error");
}

/// Scans against concurrent flushes and compactions (threaded stress). How:
/// write number i (in a fixed order) sets key i % 200 to i, or deletes it
/// when i is a multiple of 7; a 2 KiB memtable makes the writer flush and
/// compact constantly. A reader opens a scan while holding the writer's lock
/// (so the open sits between two known writes, after write c - 1), releases
/// it, and consumes the scan slowly while writes, flushes, and compactions
/// run. Every row must be the last write to its key before c, every key
/// whose last write was a put must appear, in key order, once.
#[test]
fn scans_keep_their_snapshot_under_concurrent_flush_and_compaction() {
    const KEYS: u64 = 200;
    const WRITES: u64 = 4_000;
    const SCANS_PER_READER: usize = 30;
    let dir = tempfile::tempdir().unwrap();
    let tree = Arc::new(LsmTree::open_with_memtable_size(dir.path(), 2048).unwrap());
    let writes_done = Arc::new(Mutex::new(0u64));
    let write = |tree: &LsmTree, i: u64| {
        let k = key((i % KEYS) as u32);
        if i >= KEYS && i % 7 == 0 {
            tree.delete(k).unwrap();
        } else {
            let mut value = i.to_be_bytes().to_vec();
            value.resize(40, 0);
            tree.put(k, value).unwrap();
        }
    };
    for i in 0..KEYS {
        write(&tree, i);
        *writes_done.lock().unwrap() += 1;
    }

    std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            for i in KEYS..WRITES {
                let mut done = writes_done.lock().unwrap();
                write(&tree, i);
                *done += 1;
            }
        });
        for _ in 0..2 {
            scope.spawn(|| {
                for _ in 0..SCANS_PER_READER {
                    let (scan, c) = {
                        let done = writes_done.lock().unwrap();
                        (tree.scan_iter(..), *done)
                    };
                    let mut expected = Vec::new();
                    for k in 0..KEYS {
                        // The last write to k before c: c >= KEYS > k.
                        let last = k + (c - 1 - k) / KEYS * KEYS;
                        if !(last >= KEYS && last % 7 == 0) {
                            expected.push((key(k as u32), last));
                        }
                    }
                    let mut actual = Vec::new();
                    for row in scan {
                        let (k, value) = row.unwrap();
                        actual.push((k, u64::from_be_bytes(value[..8].try_into().unwrap())));
                        std::thread::yield_now();
                    }
                    assert_eq!(actual, expected, "scan opened after {c} writes");
                }
            });
        }
        writer.join().unwrap();
    });
    assert!(
        tree.level_state().levels[1..]
            .iter()
            .any(|level| !level.is_empty()),
        "compaction ran"
    );
}

/// Path 5 (detected corruption). The merge needs every SSTable run in
/// strictly increasing key order; a damaged block that breaks the order is
/// `StorageCorrupted`, not a panic and not a duplicate or misordered row.
/// How: the 200-key table of the test above (37 entries per block, a 4-byte
/// key right after each 2-byte key length). Case 1: key 0's last byte
/// becomes 0xFF, above key 1, so block 0 is out of order: the error comes
/// first. Case 2: key 1 becomes key 0, a duplicate inside block 0: the error
/// comes first. Case 3: block 1's first key (37) becomes 0, below block 0's
/// last key (36): 37 good rows, then the error. Case 4: it becomes 36, equal
/// to block 0's last key: 37 good rows, then the error. Each case changes
/// the last byte of one key (an entry is 108 bytes; the key's last byte is
/// 2 + 3 bytes into it).
#[test]
fn out_of_order_block_surfaces_an_error() {
    let cases = [
        (2 + 3, 0xFF, 0usize),
        (108 + 2 + 3, 0, 0),
        (BLOCK_BYTES + 2 + 3, 0, 37),
        (BLOCK_BYTES + 2 + 3, 36, 37),
    ];
    for (offset, byte, good_rows) in cases {
        let dir = tempfile::tempdir().unwrap();
        let tree = LsmTree::open(dir.path()).unwrap();
        for k in 0..200u32 {
            tree.put(key(k), vec![2u8; 100]).unwrap();
        }
        tree.flush_memtable().unwrap();
        let path = tree.level_state().levels[0][0].path.clone();
        let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(SeekFrom::Start(offset)).unwrap();
        file.write_all(&[byte]).unwrap();
        file.sync_all().unwrap();

        let mut scan = tree.scan_iter(..);
        let good = all_ok(scan.by_ref().take(good_rows));
        let expected: Vec<_> = (0..good_rows as u32)
            .map(|k| (key(k), vec![2u8; 100]))
            .collect();
        assert_eq!(good, expected);
        match scan.next() {
            Some(Err(Error::StorageCorrupted(message))) => {
                assert!(message.contains("out of order"))
            }
            other => panic!("offset {offset}: expected StorageCorrupted, got {other:?}"),
        }
        assert!(scan.next().is_none());
    }
}
