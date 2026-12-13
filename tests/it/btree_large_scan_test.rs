//! Q-66: a B+Tree scan must not stop after a fixed number of leaf pages.
//!
//! `iterator.rs` caps a scan at `MAX_SCAN_PAGES = 10_000` and then returns
//! `StorageCorrupted("Scan exceeded 10000 pages")` (the cap is gone on the Q-66 fix); `BTree::count_leaves`
//! stops silently at 10,000. A healthy tree with more leaves is not corrupt.
//!
//! How: fill one in-memory tree with 1,800-byte values, so each leaf holds
//! one row (measured: 22,000 rows give 22,415 pages), then scan it. Value
//! bytes 0..8 repeat the key, so a scan that returns the wrong row is
//! caught. The leaf-count precondition is
//! checked with `disk_page_count()`, which has no cap of its own.
//!
//! Path: B+Tree scan (tests the iterator the `StorageEngine` scan streams
//! through unchanged). Not run through the engine matrix: the cap is in
//! B+Tree code, and the LSM variant would add ~100 MB for no extra signal.

use interchangedb::buffer::BufferPoolManager;
use interchangedb::common::PageId;
use interchangedb::engines::btree::{encode_leaf_node, BTree, BTreeHeaderPage, NodeType};
use interchangedb::storage::page::PageHeader;
use interchangedb::storage::MemoryDiskManager;
use interchangedb::storage::StorageEngine;

const VALUE_BYTES: usize = 1_800;
/// Frames in the pool. Larger than any tree built here, so nothing evicts.
const POOL_FRAMES: usize = 30_000;
/// Rows that give a tree with more than 10,000 leaf pages.
const ROWS_OVER_LIMIT: u64 = 22_000;
/// Rows that give a tree safely below 10,000 leaf pages.
const ROWS_UNDER_LIMIT: u64 = 9_000;
const LEAF_LIMIT: usize = 10_000;

struct Fixture {
    bpm: BufferPoolManager,
    header_id: PageId,
    rows: u64,
}

impl Fixture {
    fn build(rows: u64) -> Self {
        let bpm = BufferPoolManager::new(POOL_FRAMES, MemoryDiskManager::new());
        let mut header_page = bpm.new_page().unwrap();
        let header_id = header_page.page_id();
        BTreeHeaderPage::new().encode(header_page.as_mut_slice());
        drop(header_page);
        let fixture = Self {
            bpm,
            header_id,
            rows,
        };
        let tree = fixture.tree();
        for i in 0..rows {
            assert!(tree.insert(&i.to_be_bytes(), &value_for(i)).unwrap());
        }
        fixture
    }

    fn tree(&self) -> BTree<'_> {
        BTree::new(&self.bpm, self.header_id)
    }

    fn pages(&self) -> u32 {
        self.bpm.disk_page_count()
    }
}

fn value_for(key: u64) -> Vec<u8> {
    let mut value = vec![0xAB; VALUE_BYTES];
    value[..8].copy_from_slice(&key.to_be_bytes());
    value
}

/// Scan `range` and check every item is `Ok`, keys are strictly ascending
/// from `first_key`, each value carries its key, and the count is `expected`.
fn assert_scan_returns(
    fixture: &Fixture,
    range: impl std::ops::RangeBounds<Vec<u8>>,
    first_key: u64,
    expected: u64,
) {
    let mut count = 0u64;
    let mut previous: Option<u64> = None;
    for (position, item) in fixture.tree().scan(range).unwrap().enumerate() {
        let (key, value) = item.unwrap_or_else(|e| {
            panic!("scan failed after {position} rows ({expected} expected): {e:?}")
        });
        let key = u64::from_be_bytes(key.as_slice().try_into().unwrap());
        assert_eq!(key, first_key + count, "wrong key at position {position}");
        assert!(previous.is_none_or(|p| p < key), "keys not ascending");
        assert_eq!(value.len(), VALUE_BYTES);
        assert_eq!(&value[..8], &key.to_be_bytes(), "value does not match key");
        previous = Some(key);
        count += 1;
    }
    assert_eq!(count, expected, "row count");
    assert_eq!(previous, Some(first_key + expected - 1), "last key");
}

/// Independent leaf count: read every page of the file through the pool and
/// count those whose node-type byte (right after the `PageHeader`) says leaf.
/// It never follows `next_page_id`, so it shares nothing with `count_leaves`.
/// Page 0 is the tree header, not a node. Valid because this fixture only
/// inserts, so no page is freed or orphaned.
fn leaf_pages_by_page_type(fixture: &Fixture) -> usize {
    (0..fixture.pages())
        .map(PageId::new)
        .filter(|&page_id| page_id != fixture.header_id)
        .filter(|&page_id| {
            let guard = fixture.bpm.fetch_page_read(page_id).unwrap();
            guard.as_slice()[PageHeader::SIZE] == NodeType::Leaf as u8
        })
        .count()
}

fn big_fixture() -> Fixture {
    let fixture = Fixture::build(ROWS_OVER_LIMIT);
    println!(
        "q66 big tree: {} rows, {} pages on disk",
        fixture.rows,
        fixture.pages()
    );
    assert!(
        fixture.pages() as usize > LEAF_LIMIT,
        "precondition: more than {LEAF_LIMIT} pages, got {}",
        fixture.pages()
    );
    fixture
}

#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "22,000-row fixture is slow in debug; runs under --release"
)]
fn q66_full_scan_of_more_than_10000_leaf_pages_returns_every_row() {
    let fixture = big_fixture();
    assert_scan_returns(&fixture, .., 0, fixture.rows);
}

#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "22,000-row fixture is slow in debug; runs under --release"
)]
fn q66_range_scan_that_crosses_more_than_10000_leaf_pages() {
    let fixture = big_fixture();
    assert_scan_returns(
        &fixture,
        10u64.to_be_bytes().to_vec()..,
        10,
        fixture.rows - 10,
    );
}

#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "22,000-row fixture is slow in debug; runs under --release"
)]
fn q66_count_leaves_reports_the_true_leaf_count() {
    let fixture = big_fixture();
    let leaves = fixture.tree().count_leaves().unwrap();
    assert!(leaves > LEAF_LIMIT, "count_leaves returned {leaves}");
    assert_eq!(leaves, leaf_pages_by_page_type(&fixture));
}

/// Control: same shape below the limit must pass today.
#[test]
fn q66_scan_of_9000_leaf_pages_control() {
    let fixture = Fixture::build(ROWS_UNDER_LIMIT);
    println!(
        "q66 control tree: {} rows, {} pages on disk",
        fixture.rows,
        fixture.pages()
    );
    assert!((fixture.pages() as usize) < LEAF_LIMIT, "precondition");
    assert_scan_returns(&fixture, .., 0, fixture.rows);
    assert_eq!(
        fixture.tree().count_leaves().unwrap(),
        leaf_pages_by_page_type(&fixture)
    );
}

/// Rewrite the only leaf of a one-row tree as empty and valid, with its
/// `next_page_id` pointing at itself. An empty valid leaf yields nothing and
/// never fails validation, so only a page-visit bound can stop a walk of it.
fn make_only_leaf_cycle_to_itself(fixture: &Fixture) {
    let tree = fixture.tree();
    let leaf_id = tree.get_first_leaf().unwrap().unwrap();
    let mut leaf = tree.read_leaf(leaf_id).unwrap();
    leaf.keys.clear();
    leaf.values.clear();
    leaf.tombstones.clear();
    leaf.header.size = 0;
    leaf.next_page_id = leaf_id;
    let mut guard = fixture.bpm.fetch_page_write(leaf_id).unwrap();
    encode_leaf_node(&leaf, guard.as_mut_slice());
}

/// Guard for the scan bound that replaced the fixed cap. How: build a tree
/// with one row, make its leaf cycle to itself, then scan. The scan must end
/// in `StorageCorrupted` and must not loop. Stays in the debug suite (tiny).
#[test]
fn q66_scan_bound_still_stops_a_cyclic_leaf_chain() {
    let fixture = Fixture::build(1);
    make_only_leaf_cycle_to_itself(&fixture);

    let error = fixture
        .tree()
        .scan(..)
        .unwrap()
        .find_map(|item| item.err())
        .expect("a cyclic chain must end in an error, not exhaust");
    assert!(
        format!("{error:?}").contains("StorageCorrupted"),
        "unexpected error: {error:?}"
    );
}

/// Same self-pointing leaf: `count_leaves` must report corruption, not
/// loop and not return a made-up count. Stays in the debug suite (tiny).
#[test]
fn q66_count_leaves_reports_a_cyclic_leaf_chain() {
    let fixture = Fixture::build(1);
    make_only_leaf_cycle_to_itself(&fixture);

    let error = fixture
        .tree()
        .count_leaves()
        .expect_err("a cyclic chain must be an error");
    assert!(
        format!("{error:?}").contains("StorageCorrupted"),
        "unexpected error: {error:?}"
    );
}

/// Path 1 (conformance), one body over every engine: more than 10,000 leaf
/// pages worth of rows, put through the `StorageEngine` trait, then a full
/// scan through `scan_range`. A failure names the engine.
fn assert_engine_scans_every_row<E: StorageEngine>(name: &str, engine: &E) {
    for i in 0..ROWS_OVER_LIMIT {
        engine.put(&i.to_be_bytes(), &value_for(i)).unwrap();
    }
    let mut count = 0u64;
    let scan = engine.scan_range(std::ops::Bound::Unbounded, std::ops::Bound::Unbounded);
    for item in scan {
        let (key, value) =
            item.unwrap_or_else(|e| panic!("{name}: scan failed after {count} rows: {e:?}"));
        let key = u64::from_be_bytes(key.as_slice().try_into().unwrap());
        assert_eq!(key, count, "{name}: wrong key at position {count}");
        assert_eq!(
            &value[..8],
            &key.to_be_bytes(),
            "{name}: value/key mismatch"
        );
        count += 1;
    }
    assert_eq!(count, ROWS_OVER_LIMIT, "{name}: row count");
}

/// Module name carries the `q66_` filter prefix; test names are the engine names.
mod q66_engines {
    use super::*;

    macro_rules! engine_large_scan {
        ($name:ident, $ty:ty, $ctor:path) => {
            #[test]
            #[cfg_attr(
                debug_assertions,
                ignore = "22,000-row fixture is slow in debug; runs under --release"
            )]
            fn $name() {
                let built = $ctor();
                assert_engine_scans_every_row(stringify!($name), built.get());
            }
        };
    }

    testkit::for_each_engine!(engine_large_scan);
}

/// Probe, not a gate: prints the wall time of one full scan of the control
/// tree (after one warm-up scan), to compare the per-page `disk_page_count()`
/// read against the old fixed cap. Run with `--ignored --nocapture`.
#[test]
#[ignore = "probe, prints milliseconds"]
fn q66_probe_scan_milliseconds() {
    let fixture = Fixture::build(ROWS_UNDER_LIMIT);
    let tree = fixture.tree();
    assert_eq!(tree.scan(..).unwrap().count() as u64, fixture.rows);
    let start = std::time::Instant::now();
    let rows = tree.scan(..).unwrap().count() as u64;
    let elapsed = start.elapsed();
    assert_eq!(rows, fixture.rows);
    println!("PROBE_MS {:.3}", elapsed.as_secs_f64() * 1000.0);
}
