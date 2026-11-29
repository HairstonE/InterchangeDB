//! Q-37: deterministic model check of concurrent B+Tree scans racing
//! structural mutation (stability.md pillar C extension). The B+Tree's own
//! locking goes entirely through BPM page guards — no `parking_lot` or
//! `crate::sync` usage appears anywhere in `engines/btree/*.rs` directly —
//! and the BPM cone is already `shuttle`-instrumented (`idb-core`'s `sync`
//! shim), so this interleaving space is explorable with zero new
//! instrumentation. Run with:
//!
//! ```sh
//! cargo test --features shuttle --release --test it btree_scan_shuttle
//! ```
//!
//! `BTreeScanIterator` (`crates/idb-storage/src/engines/btree/iterator.rs`)
//! holds no page guard across `next()` calls — it fetches one leaf, copies
//! its live entries, drops the guard, then follows a `next_page_id`
//! captured while that guard was held. Two structural assumptions of the
//! PRE-FIX iterator made that safe only in a tree with no concurrent
//! writers:
//!
//!   1. The start-bound filter ran only on the first page loaded
//!      (`first_page`, cleared unconditionally after that one page — even
//!      if it yielded nothing). Correct only if no later page could ever
//!      hold a key below the start bound.
//!   2. `next_page_id`, captured while a page was held, was trusted as the
//!      correct successor, even though nothing pins that successor in
//!      place between the capture and the next fetch.
//!
//! CONFIRMED on both counts pre-fix (PCT found each in under a second;
//! the captured replay schedules were dropped with the fix — a schedule
//! is only valid for the exact code it was captured against, the Q-35
//! precedent):
//!
//!   - LEAK (`scan_vs_split_scenario`): `scan()`'s own `find_leaf` resolves
//!     the start page *before* either thread races. A concurrent insert
//!     that overflows that exact leaf completes an entire split before the
//!     iterator's first real fetch of it — so the iterator's first fetch
//!     sees the leaf already shrunk (correctly filtered, usually to
//!     nothing) and then follows its *new* `next_page_id` to the split's
//!     new right-hand page with `first_page` already false. Whatever the
//!     split's `mid` point left on the wrong side of the start bound rides
//!     along unfiltered.
//!   - MISS (`scan_vs_merge_scenario`): a redistribute moves one entry
//!     between two sibling leaves as two *separate* page writes
//!     (`redistribute_leaf_from_left_ctx`/`_from_right_ctx` in `tree.rs`:
//!     remove from the source under one guard, drop it, then insert into
//!     the destination under a second guard). Between those two writes the
//!     entry exists in neither leaf. The iterator's unguarded, page-at-a-
//!     time traversal can straddle exactly that gap: it fetches the source
//!     leaf *after* the entry was removed and the destination leaf
//!     *before* the entry arrives.
//!
//! Both are instances of the same root cause: the iterator's two
//! first-page/next-page assumptions (above) are invariants of a
//! *quiescent* tree, and nothing stops a concurrent writer from
//! invalidating either one in the window between the iterator reading a
//! pointer and following it.
//!
//! Both models use MVCC-shaped keys (`cluster_prefix || big-endian ts`) so
//! a bounded scan over one logical row's version range sits structurally
//! next to an adjacent "neighbor" cluster — the layout a real MVCC
//! point-row scan produces, and exactly what a LEAK would expose.
//!
//! STATUS (2026-11-13, Q-37 fix landed): both races are FIXED — the
//! iterator bounds-filters and validates every page and recovers broken
//! chain links by re-descending from the root (`reseek`), and `tree.rs`'s
//! redistributes hold both sibling guards across the whole handoff
//! (leaf steal-from-right removed entirely). Post-fix, both PCT hunts
//! explored 50,000 scheduling decisions clean (pre-fix: violation in
//! under a second), so they are un-ignored below as the permanent
//! regression guards; the uniform-random sweeps stay `#[ignore]`d as
//! slow soak.

use interchangedb::buffer::BufferPoolManager;
use interchangedb::common::PageId;
use interchangedb::engines::btree::{BTree, BTreeHeaderPage};
use interchangedb::storage::MemoryDiskManager;

use shuttle::scheduler::{PctScheduler, RandomScheduler};
use shuttle::sync::Arc;
use shuttle::{Config, Runner};

/// Buffer pool large enough that no page is ever evicted. This model
/// targets the B+Tree's own scan-vs-split/merge race, not the (separately
/// modeled, Q-30/Q-35) BPM eviction races — eviction noise would just
/// widen the schedule space without adding anything relevant.
const POOL_SIZE: usize = 64;

/// The scanned cluster's prefix byte.
const CLUSTER_A: u8 = 0xAA;
/// A lexicographically adjacent neighbor cluster. Its entries must never
/// appear in a scan bounded to CLUSTER_A — any appearance is a LEAK.
const CLUSTER_B: u8 = 0xAB;

/// MVCC-shaped key: a logical row's cluster prefix, then a big-endian
/// version timestamp, so versions of one row sort together in ascending
/// `ts` order — the key shape a real MVCC version scan walks.
fn mvcc_key(cluster: u8, ts: u32) -> Vec<u8> {
    let mut key = Vec::with_capacity(5);
    key.push(cluster);
    key.extend_from_slice(&ts.to_be_bytes());
    key
}

/// Allocate the header page for a fresh, empty tree.
fn setup_tree(bpm: &BufferPoolManager) -> PageId {
    let header_page = bpm.new_page().expect("header page alloc");
    let header_page_id = header_page.page_id();
    {
        let mut guard = header_page;
        BTreeHeaderPage::new().encode(guard.as_mut_slice());
    }
    header_page_id
}

fn config_with_stack() -> Config {
    let mut config = Config::new();
    // B+Tree traversal depth times 4 KiB pages copied on the stack during
    // fetch/decode overflows shuttle's default green-thread stack.
    config.stack_size = 4 * 1024 * 1024;
    config
}

// =============================================================================
// Variant 1: scan vs. concurrent insert-driven split (LEAK — confirmed)
// =============================================================================

const SPLIT_LEAF_MAX: u16 = 2;
const SPLIT_INTERNAL_MAX: u16 = 3;

/// Thread A scans CLUSTER_A's ts range `[2, 3]` — neither value exists yet
/// — while thread B concurrently inserts ts 2 then ts 3, the pair that
/// forces the tree's only leaf to split.
///
/// Why this exact shape, not "insert above the scanned range": the
/// start-bound filter only runs on the page `scan()`'s own `find_leaf`
/// resolved *before* either thread raced (`iterator.rs` `first_page`,
/// cleared after the first page regardless of what it held). End-bound
/// filtering runs on *every* page unconditionally, so an entry inserted
/// above the range can never leak — it's always caught. The exposed seam
/// is below the range: seed exactly 2 entries (ts 0, 1) in the tree's one
/// leaf — both below the scan's start bound, so `find_leaf(2)` still
/// resolves to that single leaf (nothing else exists for it to resolve
/// to). Thread B's insert of ts 2 overflows that leaf (`SPLIT_LEAF_MAX` =
/// 2): with `mid = 3 / 2 = 1`, the split keeps only the smallest key (ts
/// 0) on the left and moves the *other* below-start key (ts 1) into the
/// new right page alongside ts 2. If the scanner's first real fetch of
/// the (now-shrunk) left page happens after that split, it correctly
/// filters ts 0 (it's still `first_page`) and then follows the leaf's
/// now-updated `next_page_id` to the new right page with `first_page`
/// already false — so ts 1, still below the scan's start bound, is never
/// re-checked.
///
/// LEAK guard: ts 0 and ts 1 — both seeded below the scan's start bound —
/// must never appear in the result. (This variant has no MISS target:
/// nothing pre-exists inside `[2, 3]`, and ts 2 / ts 3 are inserted
/// concurrently, so their presence is legitimately racy; the MISS
/// invariant is covered by `scan_vs_merge_scenario` instead.)
fn scan_vs_split_scenario() {
    let bpm = Arc::new(BufferPoolManager::new(POOL_SIZE, MemoryDiskManager::new()));
    let header_id = setup_tree(&bpm);

    {
        let tree = BTree::with_sizes(&bpm, header_id, SPLIT_LEAF_MAX, SPLIT_INTERNAL_MAX);
        for ts in 0..=1u32 {
            tree.insert(&mvcc_key(CLUSTER_A, ts), b"v").expect("seed A");
        }
    }

    let start = mvcc_key(CLUSTER_A, 2);
    let end = mvcc_key(CLUSTER_A, 3);

    let b_scan = bpm.clone();
    let scanner = shuttle::thread::spawn(move || {
        let tree = BTree::with_sizes(&b_scan, header_id, SPLIT_LEAF_MAX, SPLIT_INTERNAL_MAX);
        let iter = tree.scan(start..=end).expect("scan construction");
        let mut results = Vec::new();
        for item in iter {
            results.push(item.expect("scan hit a structural error mid-traversal"));
        }
        results
    });

    let b_insert = bpm.clone();
    let inserter = shuttle::thread::spawn(move || {
        let tree = BTree::with_sizes(&b_insert, header_id, SPLIT_LEAF_MAX, SPLIT_INTERNAL_MAX);
        for ts in 2..=3u32 {
            tree.insert(&mvcc_key(CLUSTER_A, ts), b"v")
                .expect("concurrent insert");
        }
    });

    let results = scanner.join().unwrap();
    inserter.join().unwrap();

    let keys: Vec<Vec<u8>> = results.into_iter().map(|(k, _)| k).collect();

    // LEAK guard: both entries seeded below the scan's start bound must
    // never surface, regardless of how the concurrent split lands them.
    for ts in [0u32, 1] {
        let k = mvcc_key(CLUSTER_A, ts);
        assert!(
            !keys.contains(&k),
            "LEAK: below-start-bound entry ts={} appeared in scan result",
            ts
        );
    }
}

// Q-37 regression guard: PCT — house history (Q-30, Q-35) says it finds
// these structural races orders of magnitude faster than uniform-random,
// and it did pre-fix: sub-second, every run. Post-fix it explores 50k
// scheduling decisions clean, so it runs un-ignored on every
// `--features shuttle` test invocation (Q-35 storm precedent).
#[test]
fn shuttle_scan_vs_split_pct() {
    let scheduler = PctScheduler::new(5, 50_000);
    Runner::new(scheduler, config_with_stack()).run(scan_vs_split_scenario);
}

// Q-37 soak: uniform-random sweep as the complementary explorer (it also
// found the pre-fix bug sub-second). Slower and weaker than PCT here, so
// it stays `#[ignore]`d — the PCT variant above is the suite guard.
#[test]
#[ignore = "slow soak — the PCT variant is the suite guard"]
fn shuttle_scan_vs_split_random() {
    let scheduler = RandomScheduler::new(100_000);
    Runner::new(scheduler, config_with_stack()).run(scan_vs_split_scenario);
}

// =============================================================================
// Variant 2: scan vs. concurrent delete-driven merge (MISS — confirmed)
// =============================================================================

const MERGE_LEAF_MAX: u16 = 4;
const MERGE_INTERNAL_MAX: u16 = 4;

/// Thread A scans CLUSTER_A's ts range [1, 4] while thread B deletes
/// CLUSTER_B's entries (plus CLUSTER_A's own out-of-bounds boundary
/// padding), forcing underflow-driven merges/redistributes in the leaves
/// adjacent to the scanned range.
///
/// Deletes never touch anything inside the MISS set — only the neighbor
/// cluster and the out-of-bounds padding — so "did the scanner see it
/// before or after the delete" timing ambiguity cannot produce a false
/// positive: the in-bounds entries are never deleted, only possibly
/// relocated across a leaf boundary by the rebalancing their neighbors'
/// deletion triggers.
///
/// Confirmed mechanism: `redistribute_leaf_from_left_ctx`/`_from_right_ctx`
/// (`tree.rs`) move one entry between sibling leaves as two *separate*
/// page writes — remove it from the source under one guard, drop that
/// guard, then insert it into the destination under a second guard. The
/// iterator can fetch the source leaf just after the removal and the
/// destination leaf just before the insertion, catching the one entry in
/// neither leaf's committed content.
///
/// MISS guard: {ts 1, 2, 3, 4} (seeded, in-bounds) must all be present.
/// LEAK guard: nothing else may appear.
fn scan_vs_merge_scenario() {
    let bpm = Arc::new(BufferPoolManager::new(POOL_SIZE, MemoryDiskManager::new()));
    let header_id = setup_tree(&bpm);

    {
        let tree = BTree::with_sizes(&bpm, header_id, MERGE_LEAF_MAX, MERGE_INTERNAL_MAX);
        for ts in 0..=5u32 {
            tree.insert(&mvcc_key(CLUSTER_A, ts), b"v").expect("seed A");
        }
        for ts in 0..=3u32 {
            tree.insert(&mvcc_key(CLUSTER_B, ts), b"v").expect("seed B");
        }
    }

    let start = mvcc_key(CLUSTER_A, 1);
    let end = mvcc_key(CLUSTER_A, 4);

    let b_scan = bpm.clone();
    let scanner = shuttle::thread::spawn(move || {
        let tree = BTree::with_sizes(&b_scan, header_id, MERGE_LEAF_MAX, MERGE_INTERNAL_MAX);
        let iter = tree.scan(start..=end).expect("scan construction");
        let mut results = Vec::new();
        for item in iter {
            results.push(item.expect("scan hit a structural error mid-traversal"));
        }
        results
    });

    let b_delete = bpm.clone();
    let deleter = shuttle::thread::spawn(move || {
        let tree = BTree::with_sizes(&b_delete, header_id, MERGE_LEAF_MAX, MERGE_INTERNAL_MAX);
        for ts in 0..=3u32 {
            tree.delete(&mvcc_key(CLUSTER_B, ts))
                .expect("concurrent delete B");
        }
        tree.delete(&mvcc_key(CLUSTER_A, 0))
            .expect("concurrent delete A pad lo");
        tree.delete(&mvcc_key(CLUSTER_A, 5))
            .expect("concurrent delete A pad hi");
    });

    let results = scanner.join().unwrap();
    deleter.join().unwrap();

    let keys: Vec<Vec<u8>> = results.into_iter().map(|(k, _)| k).collect();

    // MISS guard: every pre-existing, in-bounds entry must survive the scan.
    for ts in [1u32, 2, 3, 4] {
        let k = mvcc_key(CLUSTER_A, ts);
        assert!(
            keys.contains(&k),
            "MISS: pre-existing in-bounds entry ts={} absent from scan result",
            ts
        );
    }

    // LEAK guard: nothing structurally out-of-bounds may surface.
    for &(cluster, ts) in &[
        (CLUSTER_A, 0),
        (CLUSTER_A, 5),
        (CLUSTER_B, 0),
        (CLUSTER_B, 1),
        (CLUSTER_B, 2),
        (CLUSTER_B, 3),
    ] {
        let k = mvcc_key(cluster, ts);
        assert!(
            !keys.contains(&k),
            "LEAK: out-of-bounds entry cluster={:#x} ts={} appeared in scan result",
            cluster,
            ts
        );
    }
}

// Q-37 regression guard: PCT — found the pre-fix MISS sub-second, every
// run. Post-fix it explores 50k scheduling decisions clean, so it runs
// un-ignored on every `--features shuttle` test invocation.
#[test]
fn shuttle_scan_vs_merge_pct() {
    let scheduler = PctScheduler::new(5, 50_000);
    Runner::new(scheduler, config_with_stack()).run(scan_vs_merge_scenario);
}

// Q-37 soak: uniform-random sweep as the complementary explorer. Weaker
// at this race than PCT even pre-fix (a 100k-iteration run explored clean
// while PCT hit it sub-second), so it stays `#[ignore]`d — the PCT
// variant above is the suite guard.
#[test]
#[ignore = "slow soak — the PCT variant is the suite guard"]
fn shuttle_scan_vs_merge_random() {
    let scheduler = RandomScheduler::new(100_000);
    Runner::new(scheduler, config_with_stack()).run(scan_vs_merge_scenario);
}

// =============================================================================
// Variant 3: point reads vs. a concurrent ROOT transition (Q-40)
// =============================================================================

const ROOT_LEAF_MAX: u16 = 2;
const ROOT_INTERNAL_MAX: u16 = 3;

/// Q-40 model (verification path 6, shuttle model checking). Covers the
/// first hop of `get`/`contains`: the root page id must be latched before
/// the header latch is released. It matters because a root transition in
/// that gap strands the reader on the orphaned ex-root, so a live key reads
/// as absent.
///
/// How: the tree's only leaf (the root) holds ts 0 and ts 1, which are never
/// deleted. Thread B inserts ts 2, which overflows the root leaf and splits
/// it (`mid = 1`): ts 0 stays on the old root, ts 1 and ts 2 move to a new
/// right page under a new root. Thread A reads ts 0 and ts 1. If A resolved
/// the old root id and B's split then finishes, A's ts 1 read lands on the
/// shrunken old root and returns `None`.
fn get_vs_root_split_scenario() {
    let bpm = Arc::new(BufferPoolManager::new(POOL_SIZE, MemoryDiskManager::new()));
    let header_id = setup_tree(&bpm);

    {
        let tree = BTree::with_sizes(&bpm, header_id, ROOT_LEAF_MAX, ROOT_INTERNAL_MAX);
        for ts in 0..=1u32 {
            tree.insert(&mvcc_key(CLUSTER_A, ts), b"v").expect("seed");
        }
    }

    let b_read = bpm.clone();
    let reader = shuttle::thread::spawn(move || {
        let tree = BTree::with_sizes(&b_read, header_id, ROOT_LEAF_MAX, ROOT_INTERNAL_MAX);
        for ts in [1u32, 0] {
            let got = tree.get(&mvcc_key(CLUSTER_A, ts)).expect("get");
            assert_eq!(
                got.as_deref(),
                Some(&b"v"[..]),
                "MISS: live key ts={} read as absent during a root split",
                ts
            );
        }
        assert!(tree.contains(&mvcc_key(CLUSTER_A, 1)).expect("contains"));
    });

    let b_write = bpm.clone();
    let writer = shuttle::thread::spawn(move || {
        let tree = BTree::with_sizes(&b_write, header_id, ROOT_LEAF_MAX, ROOT_INTERNAL_MAX);
        tree.insert(&mvcc_key(CLUSTER_A, 2), b"v")
            .expect("root-splitting insert");
    });

    reader.join().unwrap();
    writer.join().unwrap();
}

#[test]
fn shuttle_get_vs_root_split_pct() {
    let scheduler = PctScheduler::new(5, 50_000);
    Runner::new(scheduler, config_with_stack()).run(get_vs_root_split_scenario);
}
