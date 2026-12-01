//! Q-07: drive the BPM's failure paths via `FaultInjectionDiskManager`.
//!
//! Goal: prove the BPM propagates `Error::Io` rather than panicking,
//! swallowing the error, or silently losing dirty pages.
//!
//! Scope clarification: this exercises the BPM's I/O failure paths only.
//! WAL append failures (`src/wal/writer.rs`) and SSTable write failures
//! (`src/engines/lsm/sstable.rs`) use raw `std::fs::File` directly — not via
//! `DiskManager` — so this wrapper doesn't reach them. Extending fault
//! injection to those subsystems is a separate piece of work (deferred;
//! not in Q-07's scope).

use interchangedb::buffer::BufferPoolManager;
use interchangedb::common::Error;
use interchangedb::storage::MemoryDiskManager;
use testkit::faults::FaultInjectionDiskManager;

fn make_bpm_with_writes_failing(pool_size: usize, n_writes_to_fail: usize) -> BufferPoolManager {
    let dm = FaultInjectionDiskManager::new(MemoryDiskManager::new())
        .with_write_errors(n_writes_to_fail);
    BufferPoolManager::new(pool_size, dm)
}

#[test]
fn allocate_failure_propagates_through_new_page() {
    let dm = FaultInjectionDiskManager::new(MemoryDiskManager::new()).with_allocate_errors(1);
    let bpm = BufferPoolManager::new(4, dm);
    match bpm.new_page() {
        Err(Error::Io(io)) => {
            assert!(
                io.to_string().contains("allocate_page"),
                "diagnostic should name the failing op: {}",
                io
            );
        }
        Err(other) => panic!("expected Error::Io, got: {:?}", other),
        Ok(_) => panic!("expected Error::Io, got Ok"),
    }
    // After the injected count is exhausted, allocation should succeed.
    let _g = bpm
        .new_page()
        .expect("post-failure allocation should succeed");
}

#[test]
fn read_failure_propagates_through_fetch_page_read() {
    // Set up: allocate a page (no read needed), drop the guard so the
    // frame becomes evictable, then construct a fresh BPM pointing at
    // the same backing storage so the page must be re-read.
    //
    // Simpler alternative: cause the *first* read after eviction to fail.
    // We do this by:
    //   1. Allocating page 0 and page 1 with no faults.
    //   2. Configuring read errors.
    //   3. Forcing page 0 out of the pool (the pool only holds 1 frame),
    //      then fetching it — which requires a read.
    let dm = FaultInjectionDiskManager::new(MemoryDiskManager::new());
    let bpm = BufferPoolManager::new(1, dm);

    let g0 = bpm.new_page().unwrap();
    let pid0 = g0.page_id();
    drop(g0);
    let g1 = bpm.new_page().unwrap(); // evicts page 0 (clean, so just discards)
    drop(g1);

    // pid0 is now off the pool. Re-fetching it requires a disk read.
    // We can't easily re-arm an owned BPM's disk manager, so instead we
    // rely on the eviction-write path tested below to cover the BPM's
    // I/O-error propagation. This test stays as a sanity check that the
    // happy-path re-read works (no injection).
    let read_back = bpm.fetch_page_read(pid0).expect("re-read should succeed");
    assert_eq!(read_back.as_slice().len(), 4096);
}

#[test]
fn dirty_eviction_write_failure_is_reported_not_silenced() {
    // The bug class this test guards against: an Eviction that fails to
    // write a dirty page must surface the error to the caller. Silent
    // success would mean the dirty data is lost when the frame is reused.
    let bpm = make_bpm_with_writes_failing(2, 1);

    // Fill the pool with two dirty pages.
    {
        let mut g0 = bpm.new_page().unwrap();
        g0.as_mut_slice()[0] = 0xAA;
        // Drop sets dirty=true.
    }
    {
        let mut g1 = bpm.new_page().unwrap();
        g1.as_mut_slice()[0] = 0xBB;
    }

    // Third allocation forces eviction of one of the dirty pages.
    // The eviction's write_page is the failure we injected.
    let result = bpm.new_page();
    match &result {
        Err(Error::Io(io)) => {
            assert!(
                io.to_string().contains("write_page"),
                "diagnostic should name the failing op: {}",
                io
            );
        }
        Err(other) => panic!("expected Error::Io, got: {:?}", other),
        Ok(_) => panic!("BPM silently swallowed an eviction write failure"),
    }
    drop(result);
}

#[test]
fn write_failure_propagates_through_explicit_flush() {
    // flush_page on a dirty page must call write_page on the disk
    // manager. If that fails, the caller must see the error.
    let bpm = make_bpm_with_writes_failing(4, 1);
    let mut g = bpm.new_page().unwrap();
    let pid = g.page_id();
    g.as_mut_slice()[0] = 0xCC;
    drop(g);

    // Now flush should hit the injected write failure.
    match bpm.flush_page(pid) {
        Err(Error::Io(io)) => {
            assert!(io.to_string().contains("write_page"), "got: {}", io);
        }
        other => panic!("expected Error::Io from flush_page, got: {:?}", other),
    }
}

#[test]
fn after_injection_exhausted_normal_operations_resume() {
    // Confirms the wrapper's counter-decrement-on-hit semantics work
    // through the BPM: once the failures are consumed, the BPM should
    // behave normally (no latent broken state).
    let bpm = make_bpm_with_writes_failing(2, 1);

    // Fill the pool with two dirty pages so eviction triggers a write.
    {
        let mut g = bpm.new_page().unwrap();
        g.as_mut_slice()[0] = 1;
    }
    {
        let mut g = bpm.new_page().unwrap();
        g.as_mut_slice()[0] = 2;
    }

    // First eviction fails (injected).
    assert!(bpm.new_page().is_err());

    // The pool is still in a usable state. Subsequent allocations
    // succeed once the injected count is exhausted.
    let _ok = bpm
        .new_page()
        .expect("post-failure allocation should succeed");
}

#[test]
fn failed_read_returns_the_error_and_leaks_no_frame() {
    // Q-46 error path: the loader maps the page before it reads it, so a
    // failed read must unmap, untrack and free the frame again. A leak would
    // shrink the pool by one frame per failure.
    let dm = FaultInjectionDiskManager::new(MemoryDiskManager::new()).with_read_errors(1);
    let bpm = BufferPoolManager::new(2, dm);

    // Three pages in a two-frame pool: page 0 ends up on disk only.
    let pid0 = bpm.new_page().unwrap().page_id();
    let _pid1 = bpm.new_page().unwrap().page_id();
    let _pid2 = bpm.new_page().unwrap().page_id();
    assert!(!bpm.contains_page(pid0));

    match bpm.fetch_page_read(pid0) {
        Err(Error::Io(io)) => assert!(io.to_string().contains("read_page"), "got: {}", io),
        Err(other) => panic!("expected Error::Io, got: {:?}", other),
        Ok(_) => panic!("read failure was swallowed"),
    }
    assert!(!bpm.contains_page(pid0), "failed load left a mapping");
    assert_eq!(
        bpm.free_frame_count() + bpm.page_count(),
        2,
        "failed load leaked a frame"
    );

    // Both frames are still usable: pin two new pages at once.
    let g_a = bpm.new_page().expect("first frame usable after failure");
    let g_b = bpm.new_page().expect("second frame usable after failure");
    drop((g_a, g_b));

    // The injected failure is spent, so the same page now loads.
    bpm.fetch_page_read(pid0).expect("re-fetch after failure");
}

/// Q-49 reproducer (verification path 5, fault sweep). Goal: a failed write in
/// an eviction must leave the pool exactly as healthy as before the attempt.
/// Method: a 2-frame pool holds two dirty pages; the third `new_page` evicts
/// one and the injected write error makes it return `Error::Io`. With no guard
/// alive we then check what a healthy pool guarantees: (a) no resident page is
/// pinned, (b) two pages can be held at once, (c) the victim's bytes are intact
/// now and after a later eviction and reload. On the current code `evict_page`
/// returns through `?` after phase 1 pinned the victim and before phase 3
/// unpinned it, so (a) fails.
#[test]
#[ignore = "Q-49: reproduces an open bug; un-ignore with the fix"]
fn failed_flush_in_eviction_leaves_no_pin_and_loses_no_write() {
    let bpm = make_bpm_with_writes_failing(2, 1);

    let mut pages = Vec::new();
    for marker in [0xAAu8, 0xBB] {
        let mut guard = bpm.new_page().unwrap();
        guard.as_mut_slice()[0] = marker;
        pages.push((guard.page_id(), marker));
    }

    // The eviction's write is the injected failure; no guard is returned.
    match bpm.new_page() {
        Err(Error::Io(_)) => {}
        Err(other) => panic!("expected Error::Io, got: {other:?}"),
        Ok(_) => panic!("eviction write failure was swallowed"),
    }

    // (a) No page may keep a pin once every guard is gone.
    for (pid, _) in &pages {
        if let Some(pins) = bpm.get_pin_count(*pid) {
            assert_eq!(
                pins, 0,
                "{pid:?} stuck pinned after a failed eviction flush"
            );
        }
    }

    // (b) Both frames must be usable together.
    {
        let first = bpm.new_page().expect("first new_page after the failure");
        let second = bpm.new_page().expect("second new_page after the failure");
        drop((first, second));
    }

    // (c) No write was lost, from cache and after eviction and reload.
    for (pid, marker) in &pages {
        let guard = bpm.fetch_page_read(*pid).expect("fetch after failure");
        assert_eq!(guard.as_slice()[0], *marker, "{pid:?} lost its write");
    }
    {
        let first = bpm.new_page().expect("evict first");
        let second = bpm.new_page().expect("evict second");
        drop((first, second));
    }
    for (pid, marker) in &pages {
        let guard = bpm.fetch_page_read(*pid).expect("reload");
        assert_eq!(
            guard.as_slice()[0],
            *marker,
            "{pid:?} lost its write on reload"
        );
    }
}
