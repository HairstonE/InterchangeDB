//! B+Tree range scan iterator.
//!
//! Lazy, page-at-a-time buffered iterator over leaf entries.
//! Fetches one leaf page, yields its entries, then advances via
//! `next_page_id`. Does not hold page guards across `next()` calls —
//! each page is fetched, decoded into owned data, and released.
//!
//! ## Q-37: guard-free chain walk hardening
//!
//! `current_page_id` is a plain value copied out of the previous leaf —
//! no latch is held on it between pages. Two things can make the page we
//! jump to stale or wrong by the time we fetch it:
//!
//! - **split** can leave the cached `next_page_id` pointing at a page that
//!   now holds entries outside this scan's bounds (a *leak* of neighbor
//!   entries), and
//! - **redistribute** (a steal between siblings) can move entries across
//!   the sibling boundary the cached pointer straddles — the destination
//!   page's first live key no longer continues past what we've already
//!   returned, decoded via the exact same leaf-shape checks the Q-05 fix
//!   already runs (a *miss* of entries that got relocated).
//!
//! Separately, and not a concurrency issue at all: a torn/zeroed write
//! during crash recovery (Q-32) can leave a page that decodes as a
//! structurally-valid-but-empty leaf. The same validation path below
//! treats that identically to a stale pointer — see `reseek()`'s doc
//! comment for why a bounded retry (not a hard failure) is still correct
//! there.
//!
//! **What this does *not* have to defend against:** a page a merge
//! absorbs its sibling out of. This engine never reuses a page id —
//! nothing in `tree.rs` frees or recycles one (no `delete_page`-style
//! path exists), and both `DiskManager::allocate_page` implementations
//! are monotonic counters — so an absorbed page is orphaned (unreachable
//! from the tree) with its pre-merge content fully intact, not handed
//! back out for something else. A reader that still holds a pointer to
//! it sees a complete, consistent *old* snapshot of that one page, never
//! a corrupted or repurposed one. See the dependency note on
//! `just_reseeked` below — this is load-bearing, not incidental.
//!
//! Two independent hardening measures close the above, with no change to
//! the on-disk B-link structure:
//!
//! 1. Bounds filtering (`start_bound`/`end_bound`) now runs on *every*
//!    page, not just the first — this alone kills the leak mode, and costs
//!    nothing extra since the per-entry comparisons already happen.
//! 2. Every page reached via a followed `next_page_id` is validated before
//!    its entries are trusted (reusing the existing leaf-shape checks below
//!    plus a new ordering check against `last_yielded_key`). A validation
//!    failure no longer fails the whole scan — it re-seeks: re-descend from
//!    the root positioned strictly after the last key this scan yielded,
//!    and resume there. This is safe because a scan never retracts a
//!    result already returned, and a fresh root descent can only observe
//!    the current (or a newer) tree, never a staler one.
//!
//! **Caveat, stated plainly:** a scan that re-seeks observes more than one
//! tree state over its lifetime — it was never a point-in-time snapshot of
//! the leaf chain (that's what guard-free scanning gives up), and re-
//! seeking just makes the multi-state nature explicit instead of silently
//! wrong. Transactional read consistency is MVCC's job, layered above this;
//! this iterator's contract is only "walk the live leaf chain correctly
//! under concurrent structural mutation," not "see one snapshot of it."

use std::ops::Bound;

use crate::buffer::BufferPoolManager;
use crate::common::{Error, PageId, Result};

use super::node::NodeType;
use super::page_layout::EncodedLeaf;
use super::tree::BTree;
use crate::storage::page::PageHeader;

/// Safety bound on *consecutive* re-seeks with no progress (no entry
/// yielded) in between. Each re-seek is cheap (one root-to-leaf descent),
/// and a live tree under realistic concurrent churn resolves in a handful
/// of attempts — see `reseek()`'s doc comment for the termination
/// argument. `reseeks` resets to 0 on every yield (`next()`), so this
/// bounds "how long can the chain stay broken in a row," not "how many
/// re-seeks can one scan need over its whole life" — a long scan that
/// resolves many separate, scattered stale-chain episodes over its
/// lifetime is healthy and should not be bounded by the same number that
/// catches a single episode that never converges.
const MAX_RESEEKS: usize = 64;

/// Page-at-a-time buffered iterator over B+Tree leaf entries.
///
/// Yields `Result<(Vec<u8>, Vec<u8>)>` — key-value pairs in sorted order.
/// Filters by the provided range bounds, skipping tombstoned entries.
pub struct BTreeScanIterator<'a> {
    bpm: &'a BufferPoolManager,
    /// Root of the tree this scan walks. Only read on a re-seek (Q-37) —
    /// the normal page-to-page walk never needs it.
    header_page_id: PageId,
    /// Page ID of the next leaf to load. INVALID = no more pages.
    current_page_id: PageId,
    /// Buffered entries from the current leaf, reversed for efficient pop().
    buffer: Vec<(Vec<u8>, Vec<u8>)>,
    start_bound: Bound<Vec<u8>>,
    end_bound: Bound<Vec<u8>>,
    /// The last key this scan actually yielded to the caller. `None` until
    /// the first entry is returned. Used two ways: (1) the chain-ordering
    /// check in `load_next_page` — a followed page whose first live key
    /// isn't strictly greater is stale; (2) the re-seek target, so a
    /// re-descent resumes exactly where the scan left off.
    last_yielded_key: Option<Vec<u8>>,
    /// True for exactly the one page immediately after a re-seek. A page
    /// reached that way came from a fresh, correct root descent for
    /// "smallest key > last_yielded_key" — it can legitimately span across
    /// `last_yielded_key` (e.g. a redistribute merged a left sibling's
    /// tail, which we've already seen, together with a right sibling's
    /// head, which we haven't), so the chain-ordering check below must not
    /// run against it. That check is only meaningful for a page reached by
    /// *following a cached `next_page_id`*, where anything not strictly
    /// past `last_yielded_key` really does mean the pointer went stale.
    ///
    /// DEPENDENCY NOTE: this exemption trusts that whatever leaf a fresh
    /// root descent lands on is a legitimate current (or newer) state of
    /// the key range being searched for — no matter what it physically
    /// contains. That trust additionally rests on page ids never being
    /// reused: if a free-list, vacuum, or `delete_page` path were ever
    /// added to the B+Tree, a reseek could land on a page id that used to
    /// belong to an unrelated, already-scanned leaf and now holds
    /// completely different content that still happens to decode as
    /// structurally valid — `just_reseeked` would wrongly exempt it from
    /// the ordering check that would otherwise catch that. Re-audit this
    /// field (and the orphaned-page argument in the module doc above) if
    /// that assumption ever stops holding.
    just_reseeked: bool,
    /// Consecutive re-seeks since the last yield, capped at `MAX_RESEEKS`.
    /// Reset to 0 every time `next()` yields an entry.
    reseeks: usize,
    /// Number of pages visited so far.
    pages_visited: usize,
    /// Terminal state: error occurred or scan exhausted.
    done: bool,
}

impl<'a> BTreeScanIterator<'a> {
    /// Create a new scan iterator.
    ///
    /// `start_page_id` is the first leaf page to read (found by the caller
    /// via `find_leaf()` or `get_first_leaf()`). Pass `PageId::INVALID` for
    /// an empty tree. `header_page_id` is the owning tree's root pointer —
    /// kept only so a Q-37 re-seek can re-descend from the root.
    pub fn new(
        bpm: &'a BufferPoolManager,
        header_page_id: PageId,
        start_page_id: PageId,
        start_bound: Bound<Vec<u8>>,
        end_bound: Bound<Vec<u8>>,
    ) -> Self {
        let done = start_page_id == PageId::INVALID;
        Self {
            bpm,
            header_page_id,
            current_page_id: start_page_id,
            buffer: Vec::new(),
            start_bound,
            end_bound,
            last_yielded_key: None,
            just_reseeked: false,
            reseeks: 0,
            pages_visited: 0,
            done,
        }
    }

    /// Load the next leaf page into the buffer.
    ///
    /// Fetches `current_page_id`, decodes the leaf, filters entries by
    /// bounds, fills `buffer` (reversed), and advances `current_page_id`.
    /// A page that fails validation (Q-37: wrong node type, an out-of-range
    /// tombstone/sibling pointer, or live keys that don't continue past
    /// `last_yielded_key`) is treated as a broken chain link, not a hard
    /// failure — `reseek()` recovers by re-descending from the root. Only
    /// a genuine BPM error, or visiting more pages than the file holds (`disk_page_count()`), or exceeding `MAX_RESEEKS`,
    /// ends the scan.
    fn load_next_page(&mut self) -> Result<()> {
        debug_assert!(self.current_page_id != PageId::INVALID);
        debug_assert!(!self.done);

        // Safety bound: prevent infinite scans. A healthy chain visits each
        // page of the file at most once, so more visits than the file has
        // pages means a cycle. Read live at each check, so a tree that grows
        // during the scan raises the bound with it.
        // NOTE (Q-66): `pages_visited` counts only pages that passed
        // validation (it is bumped after the `chain_broken` early return) and
        // `reseek()` does not reset it. A page re-visited after a re-seek
        // counts again, so a scan visits at most (distinct leaves + re-seeks)
        // pages. The file also holds the header and every internal page, which
        // a scan never visits, so the bound is loose by at least that much.
        let pages_in_file = self.bpm.disk_page_count() as usize;
        if self.pages_visited >= pages_in_file {
            self.done = true;
            return Err(Error::StorageCorrupted(format!(
                "Scan visited {} pages but the file holds {}",
                self.pages_visited, pages_in_file
            )));
        }

        let guard = self.bpm.fetch_page_read(self.current_page_id)?;
        let data = guard.as_slice();

        // Snapshot-and-clear: the flag only ever governs the validation of
        // THIS one page. Clearing it unconditionally here (not only on the
        // structurally-valid path) means a page that fails structural
        // validation right after a re-seek doesn't leave a stale `true`
        // lying around for whatever page the next re-seek lands on.
        let just_reseeked = self.just_reseeked;
        self.just_reseeked = false;

        // chain_broken stays true unless the Leaf arm below runs the full
        // validation and clears it. entries/next_page_id/hit_end_bound are
        // only meaningful when chain_broken ends up false.
        let mut chain_broken = true;
        let mut entries = Vec::new();
        let mut next_page_id = PageId::INVALID;
        let mut hit_end_bound = false;

        if let Some(NodeType::Leaf) = NodeType::from_u8(data[PageHeader::SIZE]) {
            // Walk the encoded leaf in place: no per-entry decode
            // allocation, just the one owned copy of each surviving entry
            // pushed into the buffer. `leaf`/`entries_iter` borrow `data`
            // (which borrows `guard`), so they are scoped to this `if`
            // block and end before the guard is dropped below.
            let leaf = EncodedLeaf::parse(data);
            let leaf_next = leaf.next_page_id;
            let page_count = self.bpm.disk_page_count();

            // Reuse the existing leaf-shape validation (Q-05): a page that
            // still passes its checksum (a writer bug, or — new under
            // Q-37 — a torn/zeroed write from crash recovery, Q-32) could
            // carry an out-of-range tombstone index or a bogus sibling
            // pointer.
            let structurally_valid = leaf.tombstones_in_range()
                && (leaf_next == PageId::INVALID || leaf_next.0 < page_count);

            if structurally_valid {
                let mut entries_iter = leaf.live_entries().peekable();

                // Chain-ordering check (Q-37): a page reached by *following
                // a cached next_page_id* must pick up strictly after the
                // last key we yielded, or the pointer we followed was
                // stale (a concurrent redistribute moved entries across
                // the sibling boundary while we were mid-flight to this
                // page) and its entries can't be trusted.
                //
                // This does NOT apply to the page a re-seek just landed
                // on (`just_reseeked`): that page came from a fresh root
                // descent for "smallest key > last_yielded_key," and can
                // legitimately have physically-earlier entries we've
                // already seen sitting alongside later ones we haven't
                // (e.g. a redistribute merging a left sibling's tail with
                // a right sibling's head) — the per-entry start_bound
                // filter right below already skips the already-seen ones
                // correctly. Applying this check there too was an earlier,
                // buggy revision: it rejected that page outright forever,
                // since its physically-first key never stops being <=
                // last_yielded_key no matter how many times we re-seek —
                // confirmed with a single-threaded, non-concurrent repro
                // (no race possible), so it was a real logic bug, not a
                // contention/liveness characteristic.
                let stale = !just_reseeked
                    && match (&self.last_yielded_key, entries_iter.peek()) {
                        (Some(last), Some((first_key, _))) => *first_key <= last.as_slice(),
                        _ => false,
                    };

                if !stale {
                    next_page_id = leaf_next;
                    for (key, value) in entries_iter {
                        // Start bound: every page is filtered now (Q-37
                        // fix (a)), not just the first — a page reached
                        // after a concurrent split can carry neighbor
                        // entries outside the scan's own range.
                        let skip = match &self.start_bound {
                            Bound::Included(start) => key < start.as_slice(),
                            Bound::Excluded(start) => key <= start.as_slice(),
                            Bound::Unbounded => false,
                        };
                        if skip {
                            continue;
                        }

                        let past_end = match &self.end_bound {
                            Bound::Included(end) => key > end.as_slice(),
                            Bound::Excluded(end) => key >= end.as_slice(),
                            Bound::Unbounded => false,
                        };
                        if past_end {
                            hit_end_bound = true;
                            break;
                        }

                        entries.push((key.to_vec(), value.to_vec()));
                    }
                    chain_broken = false;
                }
            }
        }

        // Drop the page guard before updating state or re-seeking (both
        // may fetch other pages).
        drop(guard);

        if chain_broken {
            return self.reseek();
        }

        self.pages_visited += 1;

        // If we hit the end bound, no more pages needed.
        if hit_end_bound {
            self.current_page_id = PageId::INVALID;
        } else {
            self.current_page_id = next_page_id;
        }

        // Reverse so pop() yields entries in sorted order.
        entries.reverse();
        self.buffer = entries;

        Ok(())
    }

    /// Recover from a broken leaf chain link by re-descending from the
    /// tree's root, positioned strictly after the last key this scan
    /// yielded (or at the original start bound, if nothing has been
    /// yielded yet — the broken page was then the very first one, reached
    /// before any latch-free race window had a chance to matter less).
    ///
    /// **Correctness.** A re-seek never retracts a result already
    /// returned: it only looks for keys strictly greater than
    /// `last_yielded_key`, and the B-tree's own per-leaf ordering
    /// guarantees any such key found by a fresh root descent is a key this
    /// scan hasn't produced yet. It also cannot observe a *staler* tree
    /// than before — concurrent mutations only move forward — so this is
    /// "re-seek into the future," never into the past.
    ///
    /// **Termination.** `reseeks` counts *consecutive* re-seeks since the
    /// last entry this scan actually yielded (`next()` resets it to 0 on
    /// every yield) and is capped at `MAX_RESEEKS`. In the common case
    /// each re-seek also makes progress quickly — the fresh descent is
    /// racing a concurrent split/merge/redistribute that is itself bounded
    /// (a handful of page writes, not an unbounded operation), so it loses
    /// the race only a few times before it wins. But the *proof* of
    /// termination is the counter, not that race: a chain that is
    /// genuinely corrupted (not just transiently stale) — or cycling
    /// through a small loop of mutually-broken pages, which a single
    /// "same page as before" check would miss but a run of never-any-
    /// progress reseeks still catches — fails this same validation over
    /// and over without `last_yielded_key` ever advancing, and the cap is
    /// what turns that into a bounded, typed error instead of a silent
    /// unbounded retry.
    ///
    /// NOTE (plan deviation #1): the task described re-seeking as the
    /// response to a *stale-pointer* anomaly specifically. This
    /// implementation folds the pre-existing Q-05 structural checks (wrong
    /// node type, out-of-range tombstone index, out-of-range sibling
    /// pointer) into the same `chain_broken` signal, so they re-seek too
    /// rather than hard-failing.
    ///
    /// NOTE (plan deviation #2): the task suggested asserting (crashing)
    /// past the cap. This returns a plain `Err(StorageCorrupted)` instead,
    /// matching how every other corruption check in this file already
    /// signals failure to a caller that's already set up to handle
    /// `Result` — and confirmed necessary, not just stylistic, by running
    /// it against `tests/it/torn_page_recovery_test.rs` (a pre-existing
    /// Q-32 regression test): a torn node page can decode as a
    /// *structurally valid but empty* leaf (zeroed body passes the
    /// tombstone/next_page_id checks), so the chain walk cycles through a
    /// small loop of such pages rather than sitting on one — exactly the
    /// case this counter-based (not same-page-based) check is for. Both
    /// still read as "crash on corruption": the caller gets a definite,
    /// typed failure either way, just without unwinding through a panic.
    fn reseek(&mut self) -> Result<()> {
        self.reseeks += 1;
        if self.reseeks > MAX_RESEEKS {
            self.done = true;
            return Err(Error::StorageCorrupted(format!(
                "BTreeScanIterator: {} consecutive re-seeks with no progress \
                 (page {}, last_yielded_key={:?}) — chain is not converging, \
                 treating as corruption",
                MAX_RESEEKS, self.current_page_id.0, self.last_yielded_key,
            )));
        }

        // Tighten the lower bound to "strictly after what we've already
        // yielded." Once set, this is always at least as tight as the
        // original start_bound (we only update it after an entry that
        // already passed the original bound's filter), so overwriting is
        // safe and makes every later page's bounds filter above do the
        // "resume after last_yielded_key" work for free.
        if let Some(last) = &self.last_yielded_key {
            // Assert the monotonicity this overwrite depends on: `last`
            // is a key this scan already yielded, so it must have passed
            // whatever bound was in effect at the time — it can only be
            // >= that bound's key, never a regression behind it.
            debug_assert!(
                match &self.start_bound {
                    Bound::Included(prev) | Bound::Excluded(prev) =>
                        last.as_slice() >= prev.as_slice(),
                    Bound::Unbounded => true,
                },
                "reseek: last_yielded_key regressed behind the current start_bound"
            );
            self.start_bound = Bound::Excluded(last.clone());
        }

        // A cheap handle: BTree::new() does no I/O, it just pairs the BPM
        // reference with the root pointer for one descent.
        let tree = BTree::new(self.bpm, self.header_page_id);
        let target = match &self.last_yielded_key {
            // `find_leaf(key)` finds the leaf that *contains* `key` — for
            // `last_yielded_key` itself that is the page we were just on
            // (this is a read-only scan, so the key is still physically
            // there), which would send us straight back to the broken
            // page we're trying to get away from. Probe with the key's
            // immediate lexicographic successor instead (`last` with one
            // 0x00 byte appended): no real key can sort strictly between
            // a byte string and that one-byte extension of itself (any
            // extension is >= it; anything else that's bigger than `last`
            // is bigger than this too), so `find_leaf` on the successor
            // always lands on the leaf holding the smallest real key
            // greater than `last` — never back on `last`'s own leaf.
            Some(last) => {
                let mut successor = last.clone();
                successor.push(0u8);
                tree.find_leaf(&successor)?
            }
            None => match &self.start_bound {
                Bound::Unbounded => tree.get_first_leaf()?,
                Bound::Included(key) | Bound::Excluded(key) => tree.find_leaf(key)?,
            },
        };

        self.buffer.clear();
        match target {
            Some(page_id) => {
                self.current_page_id = page_id;
                self.just_reseeked = true;
            }
            None => {
                // Nothing at or past this bound in the current tree —
                // the scan has legitimately run off the end.
                self.current_page_id = PageId::INVALID;
                self.done = true;
            }
        }
        Ok(())
    }
}

impl<'a> Iterator for BTreeScanIterator<'a> {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            // Step 1: yield from buffer.
            if let Some(entry) = self.buffer.pop() {
                // Perf (Q-37): reuse the existing Vec's allocation instead
                // of cloning a fresh one on every single yield — `clear` +
                // `extend_from_slice` only reallocates when `entry.0` is
                // longer than whatever capacity the buffer already grew
                // to, so a scan's steady-state key size pays zero
                // allocations after the first yield. The cold paths that
                // read `last_yielded_key` (reseek's successor probe,
                // `Bound::Excluded`) still `.clone()` it — they run at most
                // once per broken chain link, not once per entry.
                match &mut self.last_yielded_key {
                    Some(buf) => {
                        buf.clear();
                        buf.extend_from_slice(&entry.0);
                    }
                    None => self.last_yielded_key = Some(entry.0.clone()),
                }
                // Progress: whatever re-seek streak was in progress is
                // over. Each stale-chain episode gets its own full
                // MAX_RESEEKS budget to resolve.
                self.reseeks = 0;
                return Some(Ok(entry));
            }

            // Step 2: check terminal state.
            if self.done {
                return None;
            }

            // Step 3: check if exhausted (no more pages).
            if self.current_page_id == PageId::INVALID {
                self.done = true;
                return None;
            }

            // Step 4: load next page. A re-seek (Q-37) also lands here
            // with an empty buffer and an updated current_page_id, so the
            // loop naturally retries rather than yielding anything.
            match self.load_next_page() {
                Ok(()) => {
                    // Loop back to step 1 (handles empty pages — all
                    // tombstoned — and pages consumed entirely by a
                    // re-seek with no fetch yet).
                }
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            }
        }
    }
}
