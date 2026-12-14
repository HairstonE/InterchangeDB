//! Buffer Pool Manager - the core page caching layer.
//!
//! The [`BufferPoolManager`] provides:
//! - Page caching between disk and memory
//! - Pin-based reference counting
//! - Automatic dirty page write-back
//! - Pluggable eviction policies

use std::collections::HashMap;
use std::time::Instant;

use crate::sync::{Mutex, Ordering, RwLock};

use crate::buffer::replacer::{EvictionPolicy, FifoReplacer};
use crate::buffer::swap::{SwapMode, SwapResult};
use crate::buffer::{BufferPoolStats, Frame, PageReadGuard, PageWriteGuard};
use crate::common::{Error, FrameId, PageId, Result};
use crate::storage::page::Page;
use crate::storage::DiskManager;

/// Manages a pool of buffer frames for caching disk pages.
///
/// # Architecture
/// ```text
/// ┌─────────────────────────────────────────────────────────────┐
/// │                    BufferPoolManager                        │
/// │  ┌──────────────┐  ┌───────────────────────────────────┐   │
/// │  │ page_table   │  │        frames: Vec<Frame>         │   │
/// │  │PageId → Fid  │─▶│  [Frame0] [Frame1] [Frame2] ...   │   │
/// │  └──────────────┘  └───────────────────────────────────┘   │
/// │  ┌──────────────┐  ┌──────────────┐  ┌──────────────┐      │
/// │  │  free_list   │  │   replacer   │  │disk_manager  │      │
/// │  │ Vec<FrameId> │  │ dyn Policy   │  │   Mutex      │      │
/// │  └──────────────┘  └──────────────┘  └──────────────┘      │
/// └─────────────────────────────────────────────────────────────┘
/// ```
///
/// # Thread Safety
/// - `page_table`: `RwLock` — many readers, few writers
/// - `free_list`: `Mutex` — always modified
/// - `replacer`: `Mutex` — internal state changes on access
/// - `disk_manager`: `Mutex` — single-threaded I/O
/// - `frames`: No lock — fixed size, each Frame has internal locks
/// - `stats`: No lock — all atomic counters
pub struct BufferPoolManager {
    /// Fixed pool of frames allocated at startup.
    frames: Vec<Frame>,

    /// Maps page IDs to frame IDs.
    page_table: RwLock<HashMap<PageId, FrameId>>,

    /// Stack of free frame IDs (LIFO for cache locality).
    free_list: Mutex<Vec<FrameId>>,

    /// Eviction policy for selecting victim frames.
    /// Uses trait object for runtime policy swapping.
    replacer: Mutex<Box<dyn EvictionPolicy>>,

    /// Handles all disk I/O. `Box<dyn DiskManager>` allows runtime
    /// substitution of file-backed, in-memory, or fault-injection backends.
    /// Vtable dispatch cost is negligible next to the I/O it gates.
    disk_manager: Mutex<Box<dyn DiskManager>>,

    /// Performance statistics.
    stats: BufferPoolStats,

    /// Number of frames in the pool (immutable after construction).
    pool_size: usize,
}

impl BufferPoolManager {
    /// Create a new buffer pool manager.
    ///
    /// # Arguments
    /// * `pool_size` - Number of frames in the pool
    /// * `disk_manager` - Handles disk I/O
    ///
    /// # Panics
    /// Panics if `pool_size` is 0.
    pub fn new<D: DiskManager + 'static>(pool_size: usize, disk_manager: D) -> Self {
        assert!(pool_size > 0, "pool_size must be > 0");

        let frames: Vec<Frame> = (0..pool_size).map(|_| Frame::new()).collect();
        let free_list: Vec<FrameId> = (0..pool_size).map(FrameId::new).collect();

        Self {
            frames,
            page_table: RwLock::new(HashMap::new()),
            free_list: Mutex::new(free_list),
            replacer: Mutex::new(Box::new(FifoReplacer::new())),
            disk_manager: Mutex::new(Box::new(disk_manager)),
            stats: BufferPoolStats::new(),
            pool_size,
        }
    }

    // ========================================================================
    // Public API: Fetch pages
    // ========================================================================

    /// Fetch a page for reading (shared access).
    ///
    /// If the page is already in the buffer pool, returns immediately.
    /// Otherwise, loads the page from disk (possibly evicting another page).
    ///
    /// # Errors
    /// - `Error::PageNotFound` if the page doesn't exist on disk
    /// - `Error::NoFreeFrames` if all frames are pinned
    pub fn fetch_page_read(&self, page_id: PageId) -> Result<PageReadGuard<'_>> {
        let frame_id = self.fetch_page_internal(page_id)?;
        let lock = self.frames[frame_id.0].page();
        if self.frames[frame_id.0].page_id() != Some(page_id) {
            drop(lock);
            self.release_load_waiter(frame_id);
            return Err(Self::load_failed_error(page_id));
        }
        Ok(PageReadGuard::new(self, frame_id, page_id, lock))
    }

    /// Fetch a page for writing (exclusive access).
    ///
    /// Same as `fetch_page_read`, but returns an exclusive guard.
    /// The page is automatically marked dirty when the guard drops.
    ///
    /// # Errors
    /// - `Error::PageNotFound` if the page doesn't exist on disk
    /// - `Error::NoFreeFrames` if all frames are pinned
    pub fn fetch_page_write(&self, page_id: PageId) -> Result<PageWriteGuard<'_>> {
        let frame_id = self.fetch_page_internal(page_id)?;
        let lock = self.frames[frame_id.0].page_mut();
        if self.frames[frame_id.0].page_id() != Some(page_id) {
            drop(lock);
            self.release_load_waiter(frame_id);
            return Err(Self::load_failed_error(page_id));
        }
        Ok(PageWriteGuard::new(self, frame_id, page_id, lock))
    }

    /// Fetch a page for reading, returning None if not possible.
    ///
    /// Matches BusTub's `CheckedReadPage()`.
    pub fn checked_read_page(&self, page_id: PageId) -> Option<PageReadGuard<'_>> {
        self.fetch_page_read(page_id).ok()
    }

    /// Fetch a page for writing, returning None if not possible.
    ///
    /// Matches BusTub's `CheckedWritePage()`.
    pub fn checked_write_page(&self, page_id: PageId) -> Option<PageWriteGuard<'_>> {
        self.fetch_page_write(page_id).ok()
    }

    // ========================================================================
    // Public API: Create and delete pages
    // ========================================================================

    /// Allocate a new page ID on disk.
    ///
    /// This just allocates the page ID without bringing it into the buffer pool.
    /// Use `fetch_page_write()` to actually load the page.
    ///
    /// Matches BusTub's `NewPage()` which only allocates the ID.
    ///
    /// # Errors
    /// - I/O errors from disk allocation
    pub fn allocate_page_id(&self) -> Result<PageId> {
        let mut dm = self.disk_manager.lock();
        dm.allocate_page()
    }

    /// Allocate a new page on disk and load it into the buffer pool.
    ///
    /// This is a convenience method that combines `allocate_page_id()` and
    /// `fetch_page_write()`. For BusTub-style usage, call them separately.
    ///
    /// Returns a write guard for the new page.
    ///
    /// # Errors
    /// - `Error::NoFreeFrames` if all frames are pinned
    /// - I/O errors from disk allocation
    pub fn new_page(&self) -> Result<PageWriteGuard<'_>> {
        // Allocate page ID first (this always succeeds unless I/O error)
        let page_id = self.allocate_page_id()?;

        // Now try to bring it into the buffer pool
        // If this fails with NoFreeFrames, the page ID is "leaked" on disk
        // but that's acceptable - BusTub has the same behavior
        self.fetch_page_write_new(page_id)
    }

    /// Fetch a newly allocated page for writing.
    ///
    /// Unlike `fetch_page_write`, this initializes the page to zeros
    /// instead of reading from disk (since it's a new page).
    fn fetch_page_write_new(&self, page_id: PageId) -> Result<PageWriteGuard<'_>> {
        let frame_id = self.get_free_frame(page_id)?;

        let frame = &self.frames[frame_id.0];

        // Initialize to zeros (new page)
        frame.page_mut().reset();
        frame.set_page_id(Some(page_id));
        frame.pin();

        {
            let mut pt = self.page_table.write();
            pt.insert(page_id, frame_id);
        }

        {
            let mut replacer = self.replacer.lock();
            replacer.record_access(frame_id, page_id);
            replacer.set_evictable(frame_id, false);
        }

        let lock = frame.page_mut();
        Ok(PageWriteGuard::new(self, frame_id, page_id, lock))
    }

    /// Delete a page from the buffer pool.
    ///
    /// The page must not be pinned. This removes the page from the buffer pool
    /// but does NOT deallocate it on disk.
    ///
    /// # Errors
    /// - Returns error if page is still pinned
    pub fn delete_page(&self, page_id: PageId) -> Result<()> {
        let mut pt = self.page_table.write();

        let frame_id = match pt.get(&page_id) {
            Some(&fid) => fid,
            None => return Ok(()), // Page not in pool
        };

        let frame = &self.frames[frame_id.0];

        if frame.is_pinned() {
            return Err(Error::PagePinned(page_id.0));
        }

        // Q-50: finish the whole delete under pt.write. An evictor selects its
        // victim under pt.write (phase 1), so it can never see the frame
        // between "unmapped" and "off the replacer"; releasing pt earlier let
        // it reserve the frame and then have us push it to the free list too.
        // Lock order stays pt -> replacer; the free-list mutex is a leaf (no
        // site holds it while taking another lock), so nesting it is safe.
        pt.remove(&page_id);
        frame.set_page_id(None);
        frame.clear_dirty();
        self.replacer.lock().remove(frame_id);
        self.free_list.lock().push(frame_id);
        drop(pt);

        Ok(())
    }

    // ========================================================================
    // Public API: Flush pages
    // ========================================================================

    /// Flush a specific page to disk if it's dirty.
    pub fn flush_page(&self, page_id: PageId) -> Result<()> {
        // Q-48: pin the frame while `pt.read` still proves the mapping, exactly
        // as a cache hit does. The pin keeps eviction from reusing the frame
        // for another page between the lookup and the write, so the bytes go
        // to the right disk slot. A page that is not resident has nothing to
        // flush (eviction already wrote it), and is not loaded.
        let frame_id = {
            let pt = self.page_table.read();
            match pt.get(&page_id) {
                Some(&fid) => {
                    self.pin_resident(fid, page_id);
                    fid
                }
                None => return Ok(()),
            }
        };
        // The latch is taken after `pt.read` is released: blocking on a latch
        // while holding the page table would invert the latch -> pt order.
        // The guard's drop releases the latch, then unpins through the normal
        // path, so the replacer state is restored under the Q-35 rule.
        let frame = &self.frames[frame_id.0];
        let page = frame.page();
        if frame.page_id() != Some(page_id) {
            // Q-46: the frame was still loading when we pinned it, and the
            // load failed. The page is not resident, so nothing to flush.
            drop(page);
            self.release_load_waiter(frame_id);
            return Ok(());
        }
        let guard = PageReadGuard::new(self, frame_id, page_id, page);
        self.write_back_if_dirty(frame_id, page_id, &guard)
    }

    /// Flush all dirty pages to disk.
    pub fn flush_all_pages(&self) -> Result<()> {
        let page_ids: Vec<PageId> = {
            let pt = self.page_table.read();
            pt.keys().copied().collect()
        };

        // Q-48: re-resolve each page under its own pin. A page evicted since
        // the snapshot is skipped; eviction flushed it.
        for page_id in page_ids {
            self.flush_page(page_id)?;
        }
        // Commit point for backends that journal their writes (Q-74).
        // Lock order: the loop above takes and releases page_table, replacer
        // and disk_manager one at a time and holds none of them here, so this
        // is the only lock held. Eviction takes pt -> replacer and releases
        // them, then holds a page latch (try_flush_frame) and takes disk_manager for
        // its write (write_back_if_dirty): latch -> disk_manager. sync takes
        // disk_manager and no latch, and no path takes another lock while
        // holding disk_manager, so the two cannot form a cycle. Callers (engine.rs flush, benches, tests) go
        // through the pool and never hold disk_manager, which is private.
        self.disk_manager.lock().sync()
    }

    /// Get buffer pool statistics.
    pub fn stats(&self) -> &BufferPoolStats {
        &self.stats
    }

    /// Get the pool size.
    pub fn pool_size(&self) -> usize {
        self.pool_size
    }

    /// Get the number of free frames.
    pub fn free_frame_count(&self) -> usize {
        self.free_list.lock().len()
    }

    /// Get the number of pages in the buffer pool.
    pub fn page_count(&self) -> usize {
        self.page_table.read().len()
    }

    /// Get the total number of pages allocated on disk.
    pub fn disk_page_count(&self) -> u32 {
        self.disk_manager.lock().page_count()
    }

    /// Get pin count for a page. Returns None if page not in pool.
    ///
    /// Matches BusTub's `GetPinCount()`.
    pub fn get_pin_count(&self, page_id: PageId) -> Option<u32> {
        let pt = self.page_table.read();
        let &frame_id = pt.get(&page_id)?;
        Some(self.frames[frame_id.0].pin_count())
    }

    /// Check if a page is in the buffer pool.
    pub fn contains_page(&self, page_id: PageId) -> bool {
        self.page_table.read().contains_key(&page_id)
    }

    /// Get the name of the current eviction policy.
    pub fn get_policy_name(&self) -> &'static str {
        self.replacer.lock().name()
    }

    // ========================================================================
    // Public API: Policy swapping
    // ========================================================================

    /// Swap the eviction policy at runtime.
    ///
    /// # Arguments
    /// * `new_policy` - The new eviction policy to use
    /// * `mode` - `Cold` (fresh start) or `Warm` (transfer hot page knowledge)
    ///
    /// # How it works
    /// 1. Snapshots the current page table (frame → page mappings)
    /// 2. Acquires the replacer lock (brief blocking period)
    /// 3. For warm swap: exports state from old policy, imports into new
    /// 4. Re-registers all in-pool frames with the new policy
    /// 5. Sets correct evictability based on current pin counts
    ///
    /// # Warm vs Cold
    /// - **Cold**: New policy starts with no access pattern knowledge. Good when
    ///   changing workload characteristics entirely.
    /// - **Warm**: Transfers "hot page" scores so the new policy knows which pages
    ///   are frequently accessed. Avoids a burst of poor eviction decisions.
    pub fn swap_policy(&self, new_policy: Box<dyn EvictionPolicy>, mode: SwapMode) -> SwapResult {
        // Q-27: hold pt.write across the entire swap (snapshot + replace +
        // re-register). evict_page also holds pt.write across its
        // evict_for_page → pt.remove sequence. With both paths gated on
        // pt.write, swap_policy cannot run while a victim is mid-eviction
        // (between evict_for_page and pt.remove) — preventing the new
        // replacer from re-marking that victim evictable and letting a
        // second concurrent eviction pick it.
        let start = Instant::now();
        let pt = self.page_table.write();
        let frame_mappings: Vec<(FrameId, PageId)> =
            pt.iter().map(|(&pid, &fid)| (fid, pid)).collect();

        let mut replacer = self.replacer.lock();

        let old_name = replacer.name();
        let pages_transferred;

        match mode {
            SwapMode::Cold => {
                pages_transferred = 0;
                *replacer = new_policy;
            }
            SwapMode::Warm => {
                let state = replacer.export_state();
                pages_transferred = state.hot_pages.len();
                *replacer = new_policy;
                replacer.import_state(&state);
            }
        }

        let new_name = replacer.name();

        // Re-register all in-pool frames with the new policy.
        for &(frame_id, page_id) in &frame_mappings {
            replacer.record_access(frame_id, page_id);

            let evictable = !self.frames[frame_id.0].is_pinned();
            crate::sync_trace!(
                "swap {}->{}: re-register f{} (p{}) evictable={}",
                old_name,
                new_name,
                frame_id.0,
                page_id.0,
                evictable
            );
            replacer.set_evictable(frame_id, evictable);
        }

        let swap_duration = start.elapsed();
        drop(replacer);
        drop(pt);

        self.stats.policy_swaps.fetch_add(1, Ordering::Relaxed);

        SwapResult {
            old_policy: old_name,
            new_policy: new_name,
            mode,
            pages_transferred,
            frames_registered: frame_mappings.len(),
            swap_duration,
        }
    }

    // ========================================================================
    // Internal: Called by PageGuard on drop
    // ========================================================================

    /// Unpin a page. Called by PageReadGuard/PageWriteGuard on drop.
    pub(crate) fn unpin_page_internal(&self, frame_id: FrameId, is_dirty: bool) {
        let frame = &self.frames[frame_id.0];

        if is_dirty {
            frame.mark_dirty();
        }

        let new_pin_count = frame.unpin();
        crate::sync_trace!(
            "unpin f{} -> pin={} dirty={}",
            frame_id.0,
            new_pin_count,
            is_dirty
        );

        if new_pin_count == 0 {
            let mut replacer = self.replacer.lock();
            // Q-35 discipline: derive evictability from a pin-count read
            // taken INSIDE the replacer lock. Every evictability writer
            // serializes on this lock; whichever write lands last must
            // reflect the freshest pin state, or a stale `true` marks a
            // re-pinned (or re-owned) frame evictable — the eviction/swap
            // race family. Between our unpin and this lock a fetch may
            // have pinned the frame; its own set_evictable(false) also
            // serializes here, so all orders converge to the truth.
            let evictable = frame.pin_count() == 0;
            crate::sync_trace!(
                "unpin f{}: deferred set_evictable({})",
                frame_id.0,
                evictable
            );
            replacer.set_evictable(frame_id, evictable);
        }
    }

    // ========================================================================
    // Internal: Core fetch logic
    // ========================================================================

    fn fetch_page_internal(&self, page_id: PageId) -> Result<FrameId> {
        // Fast path: cache hit
        {
            let pt = self.page_table.read();
            if let Some(&frame_id) = pt.get(&page_id) {
                crate::sync_trace!("fetch p{}: HIT f{}", page_id.0, frame_id.0);
                self.handle_cache_hit(frame_id, page_id);
                return Ok(frame_id);
            }
        }
        crate::sync_trace!("fetch p{}: MISS", page_id.0);
        // Cache miss
        self.handle_cache_miss(page_id)
    }

    fn handle_cache_hit(&self, frame_id: FrameId, page_id: PageId) {
        self.pin_resident(frame_id, page_id);
        self.stats.cache_hits.fetch_add(1, Ordering::Relaxed);
    }

    /// Pin a frame whose mapping the caller holds `pt.read` over. Shared by
    /// cache hits and flushes; only hits count toward `cache_hits`.
    fn pin_resident(&self, frame_id: FrameId, page_id: PageId) {
        let frame = &self.frames[frame_id.0];
        frame.pin();

        // NOTE (perf): this per-hit `replacer` mutex is the dominant
        // concurrency bottleneck for the write-heavy TPC-C mix (profiled —
        // every page hit serializes here). Removing it is a known lever but
        // conflicts with the push-based, pluggable `EvictionPolicy` — weigh
        // the refactor options carefully before touching this.
        {
            let mut replacer = self.replacer.lock();
            replacer.record_access(frame_id, page_id);
            replacer.set_evictable(frame_id, false);
        }
    }

    /// Cache miss: reserve the mapping first, then read the page (Q-46).
    ///
    /// The frame is write-latched and published in the page table BEFORE the
    /// disk read, so the page is never "in flight" and unmapped. A second
    /// loader of the same page finds the mapping and adopts it; no thread can
    /// load, change and evict the page behind our back, because our pin keeps
    /// the frame resident until the bytes are in. A hit on the frame pins it
    /// and then waits on the latch, so it never sees half-loaded bytes.
    ///
    /// Lock order: frame latch (taken while the frame is private, so it never
    /// blocks for long) -> page_table -> replacer. The disk lock is taken under
    /// the latch with no other BPM lock held, as the flush path already does.
    fn handle_cache_miss(&self, page_id: PageId) -> Result<FrameId> {
        self.stats.cache_misses.fetch_add(1, Ordering::Relaxed);

        let frame_id = self.get_free_frame(page_id)?;
        let frame = &self.frames[frame_id.0];

        // The frame is private (not free, not mapped, not tracked), so no
        // thread holds its latch and this does not block.
        let mut page = frame.page_mut();
        frame.set_page_id(Some(page_id));
        frame.pin();

        // Publish under pt.write, re-checking for a concurrent loader of the
        // same page (Q-30 ghost-frame fix). Two threads can pass the fast-path
        // miss check; the second one adopts the winner here.
        let mut pt = self.page_table.write();
        if let Some(&winner) = pt.get(&page_id) {
            // Lost the load race. Adopt the winner as a cache hit, pinned
            // under pt.write so a racing evictor's pin check abandons it.
            crate::sync_trace!(
                "miss p{}: LOST race, adopt f{}, free f{}",
                page_id.0,
                winner.0,
                frame_id.0
            );
            self.frames[winner.0].pin();
            {
                let mut replacer = self.replacer.lock();
                replacer.record_access(winner, page_id);
                replacer.set_evictable(winner, false);
            }
            drop(pt);
            self.stats.cache_hits.fetch_add(1, Ordering::Relaxed);

            frame.unpin();
            frame.set_page_id(None);
            frame.clear_dirty();
            drop(page);
            self.free_list.lock().push(frame_id);

            return Ok(winner);
        }
        crate::sync_trace!("miss p{}: publish f{}", page_id.0, frame_id.0);
        pt.insert(page_id, frame_id);
        {
            let mut replacer = self.replacer.lock();
            replacer.record_access(frame_id, page_id);
            replacer.set_evictable(frame_id, false);
        }
        drop(pt);

        // Read with only the write latch held; the mapping and our pin already
        // protect the frame.
        let read_result = {
            let mut dm = self.disk_manager.lock();
            dm.read_page(page_id)
        };
        match read_result {
            Ok(page_data) => {
                self.stats.pages_read.fetch_add(1, Ordering::Relaxed);
                page.as_mut_slice().copy_from_slice(page_data.as_slice());
                Ok(frame_id)
            }
            Err(error) => {
                // Unmap and clear the id under the latch, so every waiter that
                // already hit this frame sees `page_id() == None` when it gets
                // the latch (see `release_load_waiter`).
                let mut pt = self.page_table.write();
                pt.remove(&page_id);
                frame.set_page_id(None);
                let free_now = self.release_failed_frame(frame_id);
                drop(pt);
                drop(page);
                if free_now {
                    self.free_list.lock().push(frame_id);
                }
                Err(error)
            }
        }
    }

    /// Drops one pin on a frame whose load failed (caller holds pt.write and
    /// the page is unmapped). The thread that drops the last pin untracks the
    /// frame and must push it to the free list: returns true for that thread.
    /// pt.write serializes these decrements, so exactly one thread sees zero.
    fn release_failed_frame(&self, frame_id: FrameId) -> bool {
        let frame = &self.frames[frame_id.0];
        assert!(
            frame.page_id().is_none(),
            "failed frame still has a page id"
        );
        if frame.unpin() != 0 {
            return false;
        }
        self.replacer.lock().remove(frame_id);
        frame.clear_dirty();
        true
    }

    /// Called by a thread that pinned a mapped frame, waited on its latch,
    /// and found that the frame holds no page: the load it waited for failed.
    /// The caller has already dropped its latch. Drops the caller's pin and
    /// frees the frame if that was the last pin.
    fn release_load_waiter(&self, frame_id: FrameId) {
        let pt = self.page_table.write();
        let free_now = self.release_failed_frame(frame_id);
        drop(pt);
        if free_now {
            self.free_list.lock().push(frame_id);
        }
    }

    // ========================================================================
    // Internal: Frame allocation and eviction
    // ========================================================================

    fn get_free_frame(&self, incoming_page: PageId) -> Result<FrameId> {
        {
            let mut fl = self.free_list.lock();
            if let Some(frame_id) = fl.pop() {
                crate::sync_trace!(
                    "free_frame for p{}: f{} from free list",
                    incoming_page.0,
                    frame_id.0
                );
                return Ok(frame_id);
            }
        }
        self.evict_page(incoming_page)
    }

    fn evict_page(&self, incoming_page: PageId) -> Result<FrameId> {
        // Selecting and reusing a victim frame races two other operations:
        // concurrent cache-hits (which pin) and concurrent fetches of the
        // victim's *own* page. Both are handled by serializing on `pt.write`
        // plus a flush-before-unmap ordering.
        //
        // Q-27 (pin check under pt.write): `evict_for_page` consults the
        // replacer's evictable set, but a cache-hit may have selected the same
        // frame and be about to pin it. `handle_cache_hit` holds `pt.read` for
        // its entirety, which is exclusive with `pt.write`; so checking
        // `pin_count` under `pt.write` sees the final value, and `swap_policy`
        // (also gated on pt.write) cannot re-register a mid-eviction victim.
        //
        // Q-30 (flush before unmap): a dirty victim must be flushed to disk
        // *before* it leaves the page table. Otherwise a concurrent fetch of
        // the victim's page would miss the cache and read the stale, un-flushed
        // disk slot — a lost write. So we keep the page mapped across the flush
        // (concurrent fetches cache-hit the correct in-pool data), flush
        // without holding `pt.write` (keeping disk I/O off the hot path), then
        // re-validate and unmap under `pt.write`.
        const MAX_EVICT_RETRIES: usize = 64;
        for _ in 0..MAX_EVICT_RETRIES {
            let frame_id;
            let old_page_id;

            // Phase 1: select + reserve a victim (removed from the replacer),
            // but leave it in the page table for now.
            {
                let pt = self.page_table.write();
                frame_id = {
                    let mut replacer = self.replacer.lock();
                    match replacer.evict_for_page(incoming_page) {
                        Some(fid) => fid,
                        None => {
                            crate::sync_trace!(
                                "evict for p{}: NO victim ({} size={})",
                                incoming_page.0,
                                replacer.name(),
                                replacer.size()
                            );
                            return Err(Error::NoFreeFrames);
                        }
                    }
                };
                let frame = &self.frames[frame_id.0];
                if frame.pin_count() > 0 {
                    // Cache-hit raced ahead (and re-tracked the frame via
                    // record_access). Abandon and retry.
                    crate::sync_trace!(
                        "evict for p{}: f{} pinned, abandon",
                        incoming_page.0,
                        frame_id.0
                    );
                    drop(pt);
                    continue;
                }
                // Reserve the victim by pinning it. While we flush it below
                // (pt.write released, page still mapped), this pin makes the
                // frame un-reusable: a concurrent evictor's pin check sees our
                // pin and abandons, so the frame can't be double-owned even if
                // a cache-hit re-tracks it in the replacer.
                frame.pin();
                old_page_id = frame.page_id();
                crate::sync_trace!(
                    "evict for p{}: phase1 reserved f{} (old p{:?})",
                    incoming_page.0,
                    frame_id.0,
                    old_page_id.map(|p| p.0)
                );
            }

            // Phase 2: flush the (possibly dirty) victim while it is still
            // mapped, so a concurrent fetch of `old_page_id` cache-hits the
            // correct in-pool frame rather than the stale disk slot.
            // The flush is a no-op when the frame is clean.
            //
            // Q-51: the flush must never BLOCK on the victim's latch. A racing
            // cache-hit may hold that latch (write) while waiting on a latch
            // our caller holds (B+Tree split holding ancestors) — a cycle. If
            // the latch is busy the frame is in use, so abandon it in phase 3
            // exactly like a re-pinned victim.
            //
            // Q-49: a failed flush is kept as a value, not returned with `?`.
            // Returning here would leave the reservation pin held and the
            // frame out of the replacer forever. Phase 3 abandons the frame
            // first, then returns the error.
            let flush_result = match old_page_id {
                Some(pid) => self.try_flush_frame(frame_id, pid),
                None => Ok(true),
            };

            // Phase 3: commit. If a racing fetch pinned or re-dirtied the frame
            // during the flush, abandon — that racer re-tracked it in the
            // replacer, so nothing is lost — and retry. Otherwise unmap it and
            // hand off a clean frame.
            {
                let mut pt = self.page_table.write();
                let frame = &self.frames[frame_id.0];
                // Drop our reservation; the remaining pin count and dirty flag
                // now reflect only other threads that touched the page during
                // the flush.
                frame.unpin();
                if !matches!(flush_result, Ok(true)) || frame.pin_count() > 0 || frame.is_dirty() {
                    // Latch busy (Q-51), still in use, or re-dirtied during the
                    // flush — abandon.
                    //
                    // Q-35: restore the replacer state OURSELVES. The racing
                    // fetch that pinned/re-dirtied the frame did re-track it
                    // (record_access at hit time), but its unpin ran while our
                    // reservation pin masked the pin count's zero-crossing, so
                    // its deferred `set_evictable(true)` never fired — leaving
                    // a mapped, unpinned frame permanently un-evictable (the
                    // storm model's NoFreeFrames leak). record_access first so
                    // the frame is tracked even if the racer's own re-track
                    // predates our phase-1 removal.
                    //
                    // The pin count is read INSIDE the replacer lock (Q-35
                    // discipline; see unpin_page_internal): guard drops take
                    // only this lock — not pt — so a pre-lock read races the
                    // racer's own unpin and whichever evictability write
                    // lands second would carry stale truth.
                    crate::sync_trace!(
                        "evict for p{}: phase3 abandon f{} (pin={} dirty={})",
                        incoming_page.0,
                        frame_id.0,
                        frame.pin_count(),
                        frame.is_dirty()
                    );
                    if let Some(pid) = old_page_id {
                        let mut replacer = self.replacer.lock();
                        replacer.record_access(frame_id, pid);
                        replacer.set_evictable(frame_id, frame.pin_count() == 0);
                    }
                    drop(pt);
                    // Q-49: the victim is restored and still dirty; hand the
                    // caller the disk error instead of trying another victim.
                    flush_result?;
                    continue;
                }
                crate::sync_trace!(
                    "evict for p{}: phase3 commit f{}",
                    incoming_page.0,
                    frame_id.0
                );
                // Safe to evict. A read-only cache-hit during the flush may
                // have re-tracked this frame in the replacer (record_access);
                // remove it again so no other evictor can select it while
                // handle_cache_miss reloads it.
                {
                    let mut replacer = self.replacer.lock();
                    replacer.remove(frame_id);
                }
                if let Some(pid) = old_page_id {
                    pt.remove(&pid);
                }
                frame.set_page_id(None);
            }

            self.stats.evictions.fetch_add(1, Ordering::Relaxed);
            return Ok(frame_id);
        }
        Err(Error::NoFreeFrames)
    }

    /// Non-blocking flush for eviction. Returns `false` if the latch is busy.
    fn try_flush_frame(&self, frame_id: FrameId, page_id: PageId) -> Result<bool> {
        let frame = &self.frames[frame_id.0];
        if !frame.is_dirty() {
            return Ok(true);
        }
        match frame.try_page() {
            Some(page) => self
                .write_back_if_dirty(frame_id, page_id, &page)
                .map(|()| true),
            None => Ok(false),
        }
    }

    /// Write `page` to `page_id`'s disk slot if the frame is dirty, then clear
    /// the dirty flag. The caller holds a latch on the frame and a pin that
    /// keeps the frame mapped to `page_id`, and passes the page the latch
    /// covers.
    ///
    /// Q-47: the flag is cleared while that latch is still held. A writer's
    /// guard releases the latch and only then marks the frame dirty, so any
    /// write that could be missed by this flush has not marked yet and will
    /// mark after our clear. Clearing after the latch is dropped would erase
    /// that mark and lose the write.
    fn write_back_if_dirty(&self, frame_id: FrameId, page_id: PageId, page: &Page) -> Result<()> {
        let frame = &self.frames[frame_id.0];
        assert_eq!(
            frame.page_id(),
            Some(page_id),
            "flush of a frame that does not hold the page"
        );
        assert!(frame.pin_count() > 0, "flush of an unpinned frame");

        if frame.is_dirty() {
            // Checksum is computed at encode time (encode_leaf_node, encode_internal_node,
            // BTreeHeaderPage::encode) when the page data is finalized. This avoids
            // corrupting raw pages that don't have a PageHeader prefix.
            {
                let mut dm = self.disk_manager.lock();
                dm.write_page(page_id, page)?;
            }

            frame.clear_dirty();
            self.stats.pages_written.fetch_add(1, Ordering::Relaxed);
        }

        Ok(())
    }

    /// The error for a fetch that waited on another thread's load of the same
    /// page, when that load failed. The loader itself returns the disk error;
    /// this names the page and says where the failure happened.
    fn load_failed_error(page_id: PageId) -> Error {
        Error::Io(std::io::Error::other(format!(
            "buffer pool: fetch of page {} waited on a concurrent load whose disk read failed",
            page_id.0
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn create_test_bpm(pool_size: usize) -> (BufferPoolManager, tempfile::TempDir) {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test.db");
        let dm = crate::storage::FileDiskManager::create(&path).unwrap();
        (BufferPoolManager::new(pool_size, dm), dir)
    }

    // ========================================================================
    // Core functionality tests
    // ========================================================================

    #[test]
    fn test_new_page_and_fetch() {
        let (bpm, _dir) = create_test_bpm(10);
        let data = b"Hello, world!";

        // Create and write
        let pid = {
            let mut guard = bpm.new_page().unwrap();
            assert_eq!(guard.page_id(), PageId::new(0));
            guard.as_mut_slice()[..data.len()].copy_from_slice(data);
            guard.page_id()
        };

        // Read back
        {
            let guard = bpm.fetch_page_read(pid).unwrap();
            assert_eq!(&guard.as_slice()[..data.len()], data);
        }

        // Delete
        bpm.delete_page(pid).unwrap();
        assert!(!bpm.contains_page(pid));
    }

    #[test]
    fn test_eviction_persists_data() {
        let (bpm, _dir) = create_test_bpm(1); // Only 1 frame!

        // Create page 0, write data
        let pid0 = {
            let mut guard = bpm.new_page().unwrap();
            guard.as_mut_slice()[0] = 0x42;
            guard.page_id()
        };

        // Create page 1 (evicts page 0)
        let _pid1 = bpm.new_page().unwrap().page_id();

        assert_eq!(bpm.stats().snapshot().evictions, 1);

        // Fetch page 0 - should load from disk with data intact
        {
            let guard = bpm.fetch_page_read(pid0).unwrap();
            assert_eq!(guard.as_slice()[0], 0x42);
        }
    }

    #[test]
    fn test_no_free_frames_when_all_pinned() {
        let (bpm, _dir) = create_test_bpm(2);

        let _guard1 = bpm.new_page().unwrap();
        let _guard2 = bpm.new_page().unwrap();

        // All frames pinned
        assert!(bpm.new_page().is_err());
    }

    // ========================================================================
    // BusTub compatibility: drop_guard and pin counting
    // ========================================================================

    #[test]
    fn test_drop_guard_idempotent() {
        let (bpm, _dir) = create_test_bpm(10);

        let pid = bpm.new_page().unwrap().page_id();

        let mut guard = bpm.fetch_page_write(pid).unwrap();
        assert_eq!(bpm.get_pin_count(pid), Some(1));

        // First drop
        guard.drop_guard();
        assert!(guard.is_dropped());
        assert_eq!(bpm.get_pin_count(pid), Some(0));

        // Second drop - no effect
        guard.drop_guard();
        assert_eq!(bpm.get_pin_count(pid), Some(0));

        // Can acquire again after drop
        let _guard2 = bpm.fetch_page_write(pid).unwrap();
    }

    #[test]
    fn test_pin_count_with_checked_methods() {
        let (bpm, _dir) = create_test_bpm(2);

        let pid0 = bpm.new_page().unwrap().page_id();
        let pid1 = bpm.new_page().unwrap().page_id();

        // Hold both pages
        {
            let mut g0 = bpm.checked_write_page(pid0).expect("should get page0");
            let mut g1 = bpm.checked_write_page(pid1).expect("should get page1");

            g0.as_mut_slice()[0] = 0xAA;
            g1.as_mut_slice()[0] = 0xBB;

            assert_eq!(bpm.get_pin_count(pid0), Some(1));
            assert_eq!(bpm.get_pin_count(pid1), Some(1));

            // All frames pinned - can't create new page
            assert!(bpm.new_page().is_err());

            // Drop one
            g0.drop_guard();
            assert_eq!(bpm.get_pin_count(pid0), Some(0));

            // Still can't create - need to check if evictable
            // (g1 still pinned, so new_page would evict pid0)
        }

        // After both dropped, verify data persisted
        let g0 = bpm.checked_read_page(pid0).unwrap();
        assert_eq!(g0.as_slice()[0], 0xAA);
    }

    // ========================================================================
    // Concurrent access
    // ========================================================================

    #[test]
    fn test_concurrent_readers() {
        use std::sync::Arc;
        use std::thread;

        let (bpm, _dir) = create_test_bpm(10);
        let bpm = Arc::new(bpm);

        let pid = {
            let mut guard = bpm.new_page().unwrap();
            guard.as_mut_slice()[0] = 0x42;
            guard.page_id()
        };

        let mut handles = vec![];
        for _ in 0..10 {
            let bpm_clone = Arc::clone(&bpm);
            handles.push(thread::spawn(move || {
                let guard = bpm_clone.fetch_page_read(pid).unwrap();
                assert_eq!(guard.as_slice()[0], 0x42);
            }));
        }

        for h in handles {
            h.join().unwrap();
        }
    }

    /// BusTub: EvictableTest - pinned pages cannot be evicted
    #[test]
    fn test_evictable_under_contention() {
        use std::sync::{Arc, Barrier};
        use std::thread;

        let (bpm, _dir) = create_test_bpm(1);
        let bpm = Arc::new(bpm);

        let winner_pid = bpm.new_page().unwrap().page_id();
        let loser_pid = bpm.new_page().unwrap().page_id(); // Evicts winner

        // KEY: Main thread fetches winner and HOLDS IT before spawning threads.
        // This ensures winner is in the pool and pinned.
        let _winner_guard = bpm.fetch_page_read(winner_pid).unwrap();

        let barrier = Arc::new(Barrier::new(5));
        let mut handles = vec![];

        for _ in 0..4 {
            let bpm_clone = Arc::clone(&bpm);
            let barrier_clone = Arc::clone(&barrier);

            handles.push(thread::spawn(move || {
                barrier_clone.wait();
                // Cache HIT - winner already in pool, just increments pin count
                let _guard = bpm_clone.fetch_page_read(winner_pid).unwrap();
                // Can't evict winner (pinned by main + this thread) - loser fetch fails
                assert!(bpm_clone.checked_read_page(loser_pid).is_none());
            }));
        }

        barrier.wait();

        for h in handles {
            h.join().unwrap();
        }
        // _winner_guard drops here after all threads complete
    }

    #[test]
    fn test_get_policy_name() {
        let (bpm, _dir) = create_test_bpm(10);
        assert_eq!(bpm.get_policy_name(), "fifo");
    }

    // ========================================================================
    // Policy swap tests
    // ========================================================================

    #[test]
    fn test_cold_swap_idle() {
        use crate::buffer::replacer::LruReplacer;

        let (bpm, _dir) = create_test_bpm(10);
        assert_eq!(bpm.get_policy_name(), "fifo");

        let result = bpm.swap_policy(Box::new(LruReplacer::new(10)), SwapMode::Cold);

        assert_eq!(result.old_policy, "fifo");
        assert_eq!(result.new_policy, "lru");
        assert_eq!(result.mode, SwapMode::Cold);
        assert_eq!(result.pages_transferred, 0);
        assert_eq!(result.frames_registered, 0);
        assert_eq!(bpm.get_policy_name(), "lru");
        assert_eq!(bpm.stats().snapshot().policy_swaps, 1);
    }

    #[test]
    fn test_cold_swap_with_pages_in_pool() {
        use crate::buffer::replacer::LruReplacer;

        let (bpm, _dir) = create_test_bpm(5);

        // Create some pages (all unpinned after guard drops)
        let pid0 = bpm.new_page().unwrap().page_id();
        let pid1 = bpm.new_page().unwrap().page_id();
        let pid2 = bpm.new_page().unwrap().page_id();

        assert_eq!(bpm.page_count(), 3);

        let result = bpm.swap_policy(Box::new(LruReplacer::new(5)), SwapMode::Cold);

        assert_eq!(result.frames_registered, 3);
        assert_eq!(result.pages_transferred, 0);
        assert_eq!(bpm.get_policy_name(), "lru");

        // All pages should still be accessible after swap
        let g0 = bpm.fetch_page_read(pid0).unwrap();
        let g1 = bpm.fetch_page_read(pid1).unwrap();
        let g2 = bpm.fetch_page_read(pid2).unwrap();
        drop((g0, g1, g2));
    }

    #[test]
    fn test_warm_swap_preserves_hot_pages() {
        use crate::buffer::replacer::LruReplacer;

        let (bpm, _dir) = create_test_bpm(3);

        // Create 3 pages with written data
        let pid0 = {
            let mut g = bpm.new_page().unwrap();
            g.as_mut_slice()[0] = 0xAA;
            g.page_id()
        };
        let pid1 = {
            let mut g = bpm.new_page().unwrap();
            g.as_mut_slice()[0] = 0xBB;
            g.page_id()
        };
        let pid2 = {
            let mut g = bpm.new_page().unwrap();
            g.as_mut_slice()[0] = 0xCC;
            g.page_id()
        };

        // Re-access pid2 to make it "hot" under FIFO → doesn't matter for FIFO,
        // but the export scores will reflect insertion order
        let _ = bpm.fetch_page_read(pid2).unwrap();

        let result = bpm.swap_policy(Box::new(LruReplacer::new(3)), SwapMode::Warm);

        assert_eq!(result.old_policy, "fifo");
        assert_eq!(result.new_policy, "lru");
        assert_eq!(result.mode, SwapMode::Warm);
        assert_eq!(result.frames_registered, 3);
        assert!(result.pages_transferred > 0);

        // All data intact after warm swap
        {
            let g = bpm.fetch_page_read(pid0).unwrap();
            assert_eq!(g.as_slice()[0], 0xAA);
        }
        {
            let g = bpm.fetch_page_read(pid1).unwrap();
            assert_eq!(g.as_slice()[0], 0xBB);
        }
        {
            let g = bpm.fetch_page_read(pid2).unwrap();
            assert_eq!(g.as_slice()[0], 0xCC);
        }
    }

    #[test]
    fn test_warm_swap_eviction_order() {
        use crate::buffer::replacer::LruReplacer;

        let (bpm, _dir) = create_test_bpm(3);

        // Create 3 pages. Under FIFO, insertion order: pid0, pid1, pid2
        let pid0 = bpm.new_page().unwrap().page_id();
        let pid1 = bpm.new_page().unwrap().page_id();
        let pid2 = bpm.new_page().unwrap().page_id();

        // Warm swap to LRU — imported scores should preserve FIFO ordering:
        // pid0 coldest (lowest score), pid2 hottest (highest score)
        bpm.swap_policy(Box::new(LruReplacer::new(3)), SwapMode::Warm);

        // Pool is full (3/3). Creating a new page forces eviction.
        // With imported scores, pid0 should be evicted first (coldest).
        let _pid3 = bpm.new_page().unwrap().page_id();

        assert!(
            !bpm.contains_page(pid0),
            "pid0 should have been evicted (coldest)"
        );
        assert!(bpm.contains_page(pid1));
        assert!(bpm.contains_page(pid2));
    }

    #[test]
    fn test_swap_with_pinned_pages() {
        use crate::buffer::replacer::LruReplacer;

        let (bpm, _dir) = create_test_bpm(3);

        let pid0 = bpm.new_page().unwrap().page_id();
        let _pid1 = bpm.new_page().unwrap().page_id();

        // Hold pid0 pinned during swap
        let _guard = bpm.fetch_page_read(pid0).unwrap();

        bpm.swap_policy(Box::new(LruReplacer::new(3)), SwapMode::Cold);

        // pid0 is pinned → should NOT be evictable after swap
        // pid1 is unpinned → should be evictable
        // Create a 3rd page (uses free frame, no eviction needed)
        let _pid2 = bpm.new_page().unwrap().page_id();

        // Now pool is full. Create 4th → must evict. pid0 is pinned, so pid1 is evicted.
        let _pid3 = bpm.new_page().unwrap().page_id();
        assert!(bpm.contains_page(pid0), "pinned page should not be evicted");
    }

    #[test]
    fn test_multiple_consecutive_swaps() {
        use crate::buffer::replacer::{ClockReplacer, LruKReplacer, LruReplacer};

        let (bpm, _dir) = create_test_bpm(5);

        // Create some pages
        let pid0 = {
            let mut g = bpm.new_page().unwrap();
            g.as_mut_slice()[0] = 0x11;
            g.page_id()
        };
        let pid1 = {
            let mut g = bpm.new_page().unwrap();
            g.as_mut_slice()[0] = 0x22;
            g.page_id()
        };

        // FIFO → LRU (warm)
        bpm.swap_policy(Box::new(LruReplacer::new(5)), SwapMode::Warm);
        assert_eq!(bpm.get_policy_name(), "lru");

        // LRU → Clock (cold)
        bpm.swap_policy(Box::new(ClockReplacer::new()), SwapMode::Cold);
        assert_eq!(bpm.get_policy_name(), "clock");

        // Clock → LRU-K (warm)
        bpm.swap_policy(Box::new(LruKReplacer::new(2)), SwapMode::Warm);
        assert_eq!(bpm.get_policy_name(), "lru-k");

        assert_eq!(bpm.stats().snapshot().policy_swaps, 3);

        // Data integrity preserved through all swaps
        {
            let g = bpm.fetch_page_read(pid0).unwrap();
            assert_eq!(g.as_slice()[0], 0x11);
        }
        {
            let g = bpm.fetch_page_read(pid1).unwrap();
            assert_eq!(g.as_slice()[0], 0x22);
        }
    }

    #[test]
    fn test_swap_during_active_workload() {
        use crate::buffer::replacer::LruReplacer;
        use std::sync::Arc;
        use std::thread;

        let (bpm, _dir) = create_test_bpm(10);
        let bpm = Arc::new(bpm);

        // Create pages
        let mut pids = vec![];
        for i in 0..5u8 {
            let mut g = bpm.new_page().unwrap();
            g.as_mut_slice()[0] = i;
            pids.push(g.page_id());
        }

        // Spawn readers in background
        let mut handles = vec![];
        for _ in 0..4 {
            let bpm_clone = Arc::clone(&bpm);
            let pids_clone = pids.clone();
            handles.push(thread::spawn(move || {
                for _ in 0..20 {
                    for &pid in &pids_clone {
                        if let Ok(g) = bpm_clone.fetch_page_read(pid) {
                            let _ = g.as_slice()[0];
                        }
                    }
                }
            }));
        }

        // Swap while readers are active
        bpm.swap_policy(Box::new(LruReplacer::new(10)), SwapMode::Warm);

        for h in handles {
            h.join().unwrap();
        }

        // Verify data integrity after concurrent swap
        for (i, &pid) in pids.iter().enumerate() {
            let g = bpm.fetch_page_read(pid).unwrap();
            assert_eq!(g.as_slice()[0], i as u8);
        }
    }
}
