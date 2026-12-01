//! Q-50: shuttle model for `delete_page` racing an evictor. Verification path 6
//! (shuttle model checking).
//!
//! ```sh
//! cargo test --features shuttle --test it bpm_delete_shuttle -j 2 -- --ignored
//! ```
//!
//! `delete_page` removes the mapping under `pt.write`, RELEASES it, and only
//! then clears the frame's page id and dirty flag, removes it from the replacer
//! and pushes it to the free list. In that gap the frame is unmapped but still
//! evictable: an evictor can reserve it in `evict_page` phase 1 and commit it
//! as its own, and then `delete_page` also pushes it to the free list. Two
//! pages end up in one frame. The evictor may also read the old page id before
//! `delete_page` clears it and trip the `write_back_if_dirty` assertion.
//!
//! Same style as `bpm_flush_shuttle.rs`: every page carries a marker byte
//! (page index + 1) and a VERSION byte. After the joins every page that was not
//! deleted must hold its own marker and its last completed version, from cache
//! and after every frame has been evicted and reloaded. Any panic inside the
//! pool is also a catch. The deleted page's own bytes are NOT checked: the
//! delete discards unflushed content by design.

use interchangedb::buffer::BufferPoolManager;
use interchangedb::common::Error;
use interchangedb::storage::MemoryDiskManager;
use interchangedb::PageId;

use shuttle::scheduler::{PctScheduler, RandomScheduler};
use shuttle::sync::Arc;
use shuttle::{Config, Runner};

const POOL_SIZE: usize = 2;
const N_PAGES: u8 = 3; // > POOL_SIZE so seeding leaves page 0 on disk only
const VERSION_OFFSET: usize = 8;
const NEW_PAGE_MARKER: u8 = 100;

fn config_with_stack() -> Config {
    let mut config = Config::new();
    // Pages are copied on the stack; shuttle's default stack overflows.
    config.stack_size = 4 * 1024 * 1024;
    config
}

/// Seed `N_PAGES` pages: marker `i + 1` in byte 0, version 1. The pool ends
/// holding the last `POOL_SIZE` pages (dirty); page 0 lives only on disk.
fn seed(bpm: &BufferPoolManager) -> Vec<PageId> {
    (0..N_PAGES)
        .map(|i| {
            let mut guard = bpm.new_page().expect("seed allocate");
            guard.as_mut_slice()[0] = i + 1;
            guard.as_mut_slice()[VERSION_OFFSET] = 1;
            guard.page_id()
        })
        .collect()
}

/// Fetch `pid`, bump its version and report whether the write happened. A tiny
/// pool may legitimately have no frame to give; that is the only error allowed.
fn try_write_version(bpm: &BufferPoolManager, pid: PageId, version: u8) -> bool {
    match bpm.fetch_page_write(pid) {
        Ok(mut guard) => {
            guard.as_mut_slice()[VERSION_OFFSET] = version;
            true
        }
        Err(Error::NoFreeFrames) => false,
        Err(other) => panic!("writer fetch: {other:?}"),
    }
}

/// Delete `pid`; true if deleted. An evictor that reserved the frame (phase 1
/// pins it) makes the delete legitimately fail with `PageNotPinned`, so the
/// page then stays and is checked like any other.
fn try_delete(bpm: &BufferPoolManager, pid: PageId) -> bool {
    match bpm.delete_page(pid) {
        Ok(()) => true,
        Err(Error::PageNotPinned(_)) => false,
        Err(other) => panic!("delete: {other:?}"),
    }
}

/// Create a page carrying `NEW_PAGE_MARKER`, or `None` on `NoFreeFrames`.
fn try_new_marked_page(bpm: &BufferPoolManager) -> Option<PageId> {
    match bpm.new_page() {
        Ok(mut guard) => {
            guard.as_mut_slice()[0] = NEW_PAGE_MARKER;
            guard.as_mut_slice()[VERSION_OFFSET] = 1;
            Some(guard.page_id())
        }
        Err(Error::NoFreeFrames) => None,
        Err(other) => panic!("new_page: {other:?}"),
    }
}

/// Hold two new pages at once so both old frames are evicted (and flushed).
fn evict_everything(bpm: &BufferPoolManager) {
    let first = bpm.new_page().expect("evict_everything first");
    let second = bpm.new_page().expect("evict_everything second");
    drop(second);
    drop(first);
}

/// `expected` lists (page, marker, version) for every page that must have
/// survived; checked from cache, or from disk after `evict_everything`.
fn check_all(bpm: &BufferPoolManager, expected: &[(PageId, u8, u8)], when: &str) {
    for &(pid, marker, version) in expected {
        let guard = bpm.fetch_page_read(pid).expect("check fetch");
        assert_eq!(
            guard.as_slice()[0],
            marker,
            "{when}: {pid:?} holds another page's bytes"
        );
        assert_eq!(
            guard.as_slice()[VERSION_OFFSET],
            version,
            "{when}: {pid:?} lost an update"
        );
    }
}

/// Final invariants shared by every scenario shape.
fn check_pool(bpm: &BufferPoolManager, pages: &[PageId], expected: &[(PageId, u8, u8)]) {
    assert_eq!(
        bpm.free_frame_count() + bpm.page_count(),
        POOL_SIZE,
        "frame double-owned or leaked: free list and page table disagree"
    );
    for pid in pages {
        if let Some(pins) = bpm.get_pin_count(*pid) {
            assert_eq!(pins, 0, "{pid:?} left pinned");
        }
    }
    check_all(bpm, expected, "from cache");
    evict_everything(bpm);
    check_all(bpm, expected, "after reload");
}

/// Shape 1: D deletes resident page 2 (dirty). E1 loads page 0 from disk and
/// bumps it; E2 creates a new page. One needs the frame D frees, the other
/// must evict page 1's frame, and an evictor can grab D's frame in the gap.
fn delete_vs_fetch_and_new_scenario() {
    let bpm = Arc::new(BufferPoolManager::new(POOL_SIZE, MemoryDiskManager::new()));
    let pages = seed(&bpm);
    let victim = pages[2];

    let b = bpm.clone();
    let deleter = shuttle::thread::spawn(move || try_delete(&b, victim));
    let b = bpm.clone();
    let target = pages[0];
    let fetcher = shuttle::thread::spawn(move || try_write_version(&b, target, 2));
    let b = bpm.clone();
    let creator = shuttle::thread::spawn(move || try_new_marked_page(&b));
    let deleted = deleter.join().unwrap();
    let wrote = fetcher.join().unwrap();
    let created = creator.join().unwrap();

    let mut expected = vec![(pages[0], 1, if wrote { 2 } else { 1 }), (pages[1], 2, 1)];
    if !deleted {
        expected.push((victim, 3, 1));
    }
    let mut all_pages = pages.clone();
    if let Some(pid) = created {
        expected.push((pid, NEW_PAGE_MARKER, 1));
        all_pages.push(pid);
    }
    check_pool(&bpm, &all_pages, &expected);
}

/// Shape 2: two fetchers of disk-only pages race the delete (page 0 and a
/// second page are both missing from the pool after the delete frees a frame).
/// Uses a fourth page, so pages 0 and 1 are on disk and 2, 3 are resident.
fn delete_vs_two_fetchers_scenario() {
    let bpm = Arc::new(BufferPoolManager::new(POOL_SIZE, MemoryDiskManager::new()));
    let mut pages = seed(&bpm);
    {
        let mut guard = bpm.new_page().expect("seed fourth page");
        guard.as_mut_slice()[0] = 4;
        guard.as_mut_slice()[VERSION_OFFSET] = 1;
        pages.push(guard.page_id());
    }
    // Resident now: pages 2 and 3 (dirty). Pages 0 and 1 are on disk only.
    let victim = pages[3];

    let b = bpm.clone();
    let deleter = shuttle::thread::spawn(move || try_delete(&b, victim));
    let fetchers: Vec<_> = [pages[0], pages[1]]
        .into_iter()
        .map(|pid| {
            let b = bpm.clone();
            shuttle::thread::spawn(move || try_write_version(&b, pid, 2))
        })
        .collect();
    let deleted = deleter.join().unwrap();
    let wrote: Vec<bool> = fetchers.into_iter().map(|f| f.join().unwrap()).collect();

    let mut expected = vec![
        (pages[0], 1, if wrote[0] { 2 } else { 1 }),
        (pages[1], 2, if wrote[1] { 2 } else { 1 }),
        (pages[2], 3, 1),
    ];
    if !deleted {
        expected.push((victim, 4, 1));
    }
    check_pool(&bpm, &pages, &expected);
}

#[test]
#[ignore = "Q-50: reproduces an open bug; un-ignore with the fix"]
fn shuttle_q50_delete_vs_evict_pct() {
    Runner::new(PctScheduler::new(5, 50_000), config_with_stack())
        .run(delete_vs_fetch_and_new_scenario);
}

#[test]
#[ignore = "Q-50: reproduces an open bug; un-ignore with the fix"]
fn shuttle_q50_delete_vs_two_fetchers_pct() {
    Runner::new(PctScheduler::new(5, 50_000), config_with_stack())
        .run(delete_vs_two_fetchers_scenario);
}

#[test]
#[ignore = "Q-50: reproduces an open bug; un-ignore with the fix"]
fn shuttle_q50_delete_vs_evict_random() {
    Runner::new(RandomScheduler::new(100_000), config_with_stack())
        .run(delete_vs_fetch_and_new_scenario);
}
