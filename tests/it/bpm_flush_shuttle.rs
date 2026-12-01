//! Q-46 / Q-47 / Q-48 / Q-51: shuttle models for races on the buffer
//! pool's disk-I/O paths (`handle_cache_miss` publish, `flush_frame` dirty
//! clear, `flush_page`/`flush_all_pages` with no pin). Verification path 6
//! (shuttle model checking). See `specs/buffer_pool/mapping.md` sections 4, 5, 8.
//!
//! ```sh
//! cargo test --features shuttle --test it bpm_flush_shuttle -j 2
//! ```
//!
//! The older models in `bpm_swap_shuttle.rs` check only bytes 0 and 4095 (a
//! page-identity marker), so they cannot see a LOST UPDATE. Here every page
//! also carries a VERSION byte. A writer bumps it; the final check demands
//! every page holds the last version a completed write put there, and its own
//! marker (never another page's bytes), both from cache and after every frame
//! has been evicted and reloaded from disk.
//!
//! Each test failed on the code before its fix and now guards that fix.

use interchangedb::buffer::BufferPoolManager;
use interchangedb::common::Error;
use interchangedb::storage::MemoryDiskManager;
use interchangedb::PageId;
use testkit::faults::FaultInjectionDiskManager;

use shuttle::scheduler::{PctScheduler, RandomScheduler};
use shuttle::sync::Arc;
use shuttle::{Config, Runner};

const POOL_SIZE: usize = 2;
const N_PAGES: u8 = 3; // > POOL_SIZE so fetches force evictions
const VERSION_OFFSET: usize = 8;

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

fn write_version(bpm: &BufferPoolManager, pid: PageId, version: u8) {
    let mut guard = bpm.fetch_page_write(pid).expect("writer fetch");
    guard.as_mut_slice()[VERSION_OFFSET] = version;
}

fn read_version(bpm: &BufferPoolManager, pid: PageId) -> u8 {
    bpm.fetch_page_read(pid).expect("reader fetch").as_slice()[VERSION_OFFSET]
}

/// Push every resident page out of the pool: holding one new page pinned while
/// allocating a second forces both old frames to be evicted (and flushed if
/// dirty), so the next fetch of any seeded page is a disk read.
fn evict_everything(bpm: &BufferPoolManager) {
    let first = bpm.new_page().expect("evict_everything first");
    let second = bpm.new_page().expect("evict_everything second");
    drop(second);
    drop(first);
}

/// Every page holds its own marker and the expected version. `order` lists
/// page indexes in the order they are checked (the first failure is reported).
fn check_all(
    bpm: &BufferPoolManager,
    pages: &[PageId],
    versions: &[u8],
    order: &[usize],
    when: &str,
) {
    for &i in order {
        let pid = &pages[i];
        let guard = bpm.fetch_page_read(*pid).expect("check fetch");
        assert_eq!(
            guard.as_slice()[0],
            i as u8 + 1,
            "{when}: {pid:?} holds another page's bytes"
        );
        assert_eq!(
            guard.as_slice()[VERSION_OFFSET],
            versions[i],
            "{when}: {pid:?} lost an update"
        );
    }
}

/// Q-46: a miss reads page P from disk with no lock held, then publishes under
/// the page-table write lock if P is unmapped. Schedule: A reads P (old bytes);
/// B loads P, writes version 2, unpins, and evicts it (flushed, unmapped); A
/// then finds P unmapped and publishes its stale copy. A reader that fetches P
/// right after sees version 1: a committed write is lost.
fn stale_publish_scenario() {
    let bpm = Arc::new(BufferPoolManager::new(POOL_SIZE, MemoryDiskManager::new()));
    let pages = seed(&bpm);
    let target = pages[0]; // on disk only, so both threads miss on it

    let b = bpm.clone();
    let loader = shuttle::thread::spawn(move || drop(b.fetch_page_read(target).expect("A")));
    let b = bpm.clone();
    let others = [pages[1], pages[2]];
    let writer = shuttle::thread::spawn(move || {
        write_version(&b, target, 2);
        // Evict `target`: one of these misses takes its frame. With two frames
        // and two concurrent missers, NoFreeFrames is legitimate; skip it.
        for pid in others {
            drop(b.fetch_page_read(pid));
        }
    });
    loader.join().unwrap();
    writer.join().unwrap();

    // No eviction between the joins and this read: a stale publish is still
    // mapped, so it answers.
    assert_eq!(read_version(&bpm, target), 2, "stale publish: write lost");
    evict_everything(&bpm);
    check_all(&bpm, &pages, &[2, 1, 1], &[0, 1, 2], "after reload");
}

/// Q-47: `flush_frame` writes under the read latch, drops it, then clears the
/// dirty flag. A writer that updates the page and drops its guard (which sets
/// dirty) in that gap has its flag erased: the frame looks clean and the next
/// eviction drops it unflushed. Reachable via `flush_page` / `flush_all_pages`
/// (and eviction phase 2, which uses the same function).
fn dirty_cleared_scenario() {
    let bpm = Arc::new(BufferPoolManager::new(POOL_SIZE, MemoryDiskManager::new()));
    let pages = seed(&bpm);
    let target = pages[1]; // resident and dirty from seeding

    let b = bpm.clone();
    let flusher = shuttle::thread::spawn(move || b.flush_page(target).expect("flush"));
    let b = bpm.clone();
    let writer = shuttle::thread::spawn(move || write_version(&b, target, 2));
    flusher.join().unwrap();
    writer.join().unwrap();

    evict_everything(&bpm);
    check_all(&bpm, &pages, &[1, 2, 1], &[0, 1, 2], "after reload");
}

/// Q-48: `flush_all_pages` snapshots (page, frame) pairs, drops the page-table
/// lock, then calls `flush_frame(frame, page)`, which checks only `is_dirty`.
/// Schedule: the frame is evicted and reloaded with dirty page Q, then the
/// flush writes Q's bytes into P's disk slot. Reading P back gives Q's bytes.
fn flush_without_pin_scenario() {
    let bpm = Arc::new(BufferPoolManager::new(POOL_SIZE, MemoryDiskManager::new()));
    let pages = seed(&bpm);

    let b = bpm.clone();
    let flusher = shuttle::thread::spawn(move || b.flush_all_pages().expect("flush all"));
    let b = bpm.clone();
    let target = pages[0]; // a miss: evicts a frame the flusher has snapshotted
    let evictor = shuttle::thread::spawn(move || write_version(&b, target, 2));
    flusher.join().unwrap();
    evictor.join().unwrap();

    evict_everything(&bpm);
    // Check page 1 before page 0: a flush into the wrong slot shows up as
    // page 1 holding page 0's marker, distinct from the lost-update symptom.
    check_all(&bpm, &pages, &[2, 1, 1], &[1, 0, 2], "after reload");
}

/// Q-46 fix, error path: the loader maps the page before the disk read, so
/// other threads can pin the frame while it loads. Here the first disk read
/// fails. Two fetchers and a flusher race on the page: each either waits on
/// the failed load (and must give its pin back) or arrives later and loads
/// the page itself. Afterward no frame is leaked or left pinned, and every
/// page still holds its own bytes.
fn failed_load_with_waiters_scenario() {
    let disk = FaultInjectionDiskManager::new(MemoryDiskManager::new()).with_read_errors(1);
    let bpm = Arc::new(BufferPoolManager::new(POOL_SIZE, disk));
    let pages = seed(&bpm);
    let target = pages[0]; // on disk only, so the first fetch is a failed read

    let fetchers: Vec<_> = (0..2)
        .map(|_| {
            let b = bpm.clone();
            // The fetch that reads first fails; one that waits on it fails too.
            // Both report an I/O error, never a missing page.
            shuttle::thread::spawn(move || {
                if let Err(error) = b.fetch_page_read(target) {
                    assert!(matches!(error, Error::Io(_)), "got: {error:?}");
                }
            })
        })
        .collect();
    let b = bpm.clone();
    let flusher = shuttle::thread::spawn(move || b.flush_page(target).expect("flush"));
    for fetcher in fetchers {
        fetcher.join().unwrap();
    }
    flusher.join().unwrap();

    assert_eq!(
        bpm.free_frame_count() + bpm.page_count(),
        POOL_SIZE,
        "a failed load leaked a frame"
    );
    // Needs both frames unpinned, and reloads every page from disk.
    evict_everything(&bpm);
    check_all(&bpm, &pages, &[1, 1, 1], &[0, 1, 2], "after failed load");
}

/// Q-51: eviction phase 2 must never block on a victim's latch. With a
/// blocking read, a latch cycle forms with no page-table lock involved.
/// Schedule (pool of 2, pages 1 and 2 resident and dirty, page 0 on disk):
/// B write-latches page 1, then misses on page 0. Its only victim is page 2's
/// frame, which phase 1 reserves with a pin. C then hits page 2, write-latches
/// it, and asks for page 1, which B holds. B's phase 2 flush needs page 2's
/// latch, which C holds: a cycle B -> C -> B. The fix uses `try_page`, so B
/// abandons the victim and fails with `NoFreeFrames` instead. Shuttle reports
/// the broken code as a deadlock (all threads blocked). Afterward no frame
/// may be leaked or pinned. Verification path 6 (shuttle model checking).
fn evict_vs_latch_holder_scenario() {
    let bpm = Arc::new(BufferPoolManager::new(POOL_SIZE, MemoryDiskManager::new()));
    let pages = seed(&bpm);
    let (cold, held, victim) = (pages[0], pages[1], pages[2]);

    let b = bpm.clone();
    let evictor = shuttle::thread::spawn(move || {
        let latch = b.fetch_page_write(held).expect("B latches its own page");
        // Needs a frame: the only candidate is `victim`'s. NoFreeFrames is the
        // fixed code's answer when C has pinned both frames; skip it.
        drop(b.fetch_page_read(cold));
        drop(latch);
    });
    let b = bpm.clone();
    let holder = shuttle::thread::spawn(move || {
        // C may find `victim` already evicted and the pool full; skip then.
        if let Ok(first) = b.fetch_page_write(victim) {
            drop(b.fetch_page_write(held));
            drop(first);
        }
    });
    evictor.join().unwrap();
    holder.join().unwrap();

    assert_eq!(
        bpm.free_frame_count() + bpm.page_count(),
        POOL_SIZE,
        "an abandoned eviction leaked a frame"
    );
    evict_everything(&bpm);
    check_all(
        &bpm,
        &pages,
        &[1, 1, 1],
        &[0, 1, 2],
        "after abandoned eviction",
    );
}

// PCT finds each race in a few iterations. Uniform-random also finds Q-46 and
// Q-47 but missed Q-48 in 100k iterations, so Q-48 has no random variant.
#[test]
fn shuttle_q46_stale_publish_pct() {
    Runner::new(PctScheduler::new(5, 50_000), config_with_stack()).run(stale_publish_scenario);
}

#[test]
fn shuttle_q46_stale_publish_random() {
    Runner::new(RandomScheduler::new(100_000), config_with_stack()).run(stale_publish_scenario);
}

#[test]
fn shuttle_q47_dirty_cleared_pct() {
    Runner::new(PctScheduler::new(5, 50_000), config_with_stack()).run(dirty_cleared_scenario);
}

#[test]
fn shuttle_q47_dirty_cleared_random() {
    Runner::new(RandomScheduler::new(100_000), config_with_stack()).run(dirty_cleared_scenario);
}

#[test]
fn shuttle_q48_flush_without_pin_pct() {
    Runner::new(PctScheduler::new(5, 50_000), config_with_stack()).run(flush_without_pin_scenario);
}

#[test]
fn shuttle_q46_failed_load_with_waiters_pct() {
    Runner::new(PctScheduler::new(5, 50_000), config_with_stack())
        .run(failed_load_with_waiters_scenario);
}

#[test]
fn shuttle_q51_evict_vs_latch_holder_pct() {
    Runner::new(PctScheduler::new(5, 50_000), config_with_stack())
        .run(evict_vs_latch_holder_scenario);
}
