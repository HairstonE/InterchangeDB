# Buffer pool: mapping from code to state machines

Status: draft for line-by-line review. No TLA+ is written yet.
Code base: commit `ac36af2` (2026-12-01). The first draft (2026-11-30) was
written against commit `7af6fdd`, and the 2026-11-30 update against `88357f9`.
Every `bpm:` and `frame:` line number below is a line of the `ac36af2` file,
except in sections 7.1 to 7.4, which describe old code.

## Changes since the first draft (2026-11-30)

The code now contains six fixes (four from the 2026-11-30 update, two from
2026-12-01). This list gives each one in a few lines and
the sections of this document that it changes. Three terms first. A **pin**
is a count that stops eviction from reusing a frame. A **latch** is the read
or write lock on the page bytes of one frame. The **page table** (`pt`) maps
page ids to frame ids.

1. **Q-47, fixed.** The old flush cleared the dirty flag after it released the
   latch, so a write that landed in between was lost. Now `write_back_if_dirty`
   (`bpm:854`) clears the flag while the caller still holds the latch and a
   pin. The window W4 is closed. Touches sections 1, 2, 3.1, 4.3, 4.4, 5.4, 6.2, 8 (Q8-5).
2. **Q-48, fixed.** The old public flush used a frame with no pin. Eviction
   could reuse the frame and the flush could write another page's bytes into
   the wrong disk slot. Now `flush_page` (`bpm:262`) pins the frame under the
   `pt` read lock through `pin_resident` (`bpm:507`). It takes the read latch
   after it releases `pt`. A `PageReadGuard` unpins it. `flush_all_pages`
   snapshots page ids only and calls `flush_page` for each. The windows W8 and
   W8b are closed. Touches sections 1, 2, 3.1, 4.3, 4.4, 5.1, 5.4, 5.8, 8 (Q8-4).
3. **Q-51, fixed.** A lock cycle existed. Eviction blocked on a victim's latch
   while the latch holder waited for a latch that the evictor's caller held.
   Now eviction phase 2 calls `try_flush_frame` (`bpm:831`), which uses a
   non-blocking read (`Frame::try_page`, `frame:64`). If the latch is busy,
   `flushed` is false and phase 3 abandons the victim. Eviction never blocks on
   a latch. Touches sections 3.5, 4.2, 4.3, 5.3, 5.4, 6.2.
4. **Q-46, fixed. Half of Q-49, fixed.** The old cache miss read the page from
   disk with no lock and then published a possibly stale copy. Now
   `handle_cache_miss` (`bpm:535`) write-latches the private frame, sets its
   page id, pins it, and publishes the mapping. Only then does it read from
   disk, still holding the latch. A new frame state, `LOADING`, covers the
   read. A thread that hits the frame pins it and waits on the latch. If the
   read fails, the loader unmaps the page and clears the page id under `pt`
   write. Each waiter then calls `release_load_waiter` (`bpm:638`). The thread
   that drops the last pin frees the frame, which also closes the frame leak
   on a read error. The window W2b is closed. Touches sections 1, 2, 3, 4, 5.2, 5.8, 6, 8 (Q8-6, Q8-7).

5. **Q-49, other half, fixed (2026-12-01, `0ed291d`).** The old flush in
   eviction phase 2 used `?`. A disk error returned from `evict_page` with the
   reservation pin still held and the frame out of the replacer, so the frame
   was stuck. Now phase 2 keeps the result as a value (`flush_result`,
   `bpm:752-755`). Phase 3 unpins, restores the replacer state (the same
   abandon branch as for a busy latch), drops `pt`, and only then returns the
   error (`flush_result?`, `bpm:802`). The victim stays mapped and dirty, so no
   write is lost. Touches sections 3.5, 4.3, 5.3, 7.5, 8 (Q8-7 b).
6. **Q-50, fixed (2026-12-01, `a71ea53`).** The old `delete_page` released `pt`
   after the unmap. An evictor could then pick the frame, which was still
   tracked and evictable, and `delete_page` also pushed it to the free list.
   The frame then had two owners. Now `delete_page` (`bpm:227-255`) does the
   unmap, `set_page_id(None)`, `clear_dirty`, the replacer remove and the
   free-list push all under one `pt` write hold (`bpm:247-252`). The window W7
   is closed. A new lock nesting exists: `pt` then `free_list`. Touches
   sections 2, 3.1, 3.6, 4.2, 4.3, 4.4, 8 (Q8-3).

Also on 2026-12-01 (`ac36af2`): `delete_page` on a pinned page now returns
`Error::PagePinned` ("Page N is pinned and cannot be deleted"), so Q8-17 is
resolved.

Nothing from the first draft is still open in this list. Section 7 describes
the old code and is history. Its step ids and line numbers for old code are
not updated. The line numbers in all other sections were moved to `ac36af2`
on 2026-12-01. On 2026-12-01 every `bpm:`, `frame:` and `sync:` citation
outside sections 7.1 to 7.4 was checked against commit `1a237cc` (the pool
source is identical at `ac36af2` and `1a237cc`).


## How to read this document

TLA+ describes a system as a set of **state variables** and a set of
**steps** (also called actions). A step changes the variables. A behavior is
any sequence of steps. A step is **atomic**: no other thread can act in the
middle of it. An **invariant** is a statement about the variables that must
be true after every step. An **interleaving** is one particular order in
which steps from different threads run.

The spec is only as good as its list of atomic steps. If the spec calls two
code lines one step but another thread can run between them, the spec cannot
find bugs in that gap. This document therefore marks every gap.

### File aliases

Every citation is `alias:line` or `alias:first-last`.

| Alias | Path |
|-------|------|
| `bpm` | `crates/idb-storage/src/buffer/buffer_pool_manager.rs` |
| `frame` | `crates/idb-storage/src/buffer/frame.rs` |
| `guard` | `crates/idb-storage/src/buffer/page_guard.rs` |
| `traits` | `crates/idb-storage/src/buffer/replacer/traits.rs` |
| `fifo`, `lru`, `lru_k`, `two_q`, `arc`, `clock` | `crates/idb-storage/src/buffer/replacer/<name>.rs` (`lru_k.rs`, `two_q.rs`) |
| `sync` | `crates/idb-core/src/sync.rs` |
| `dm` | `crates/idb-storage/src/storage/disk_manager.rs` |
| `shuttle` | `tests/it/bpm_swap_shuttle.rs` |
| `flush_shuttle` | `tests/it/bpm_flush_shuttle.rs` (the Q-46, Q-47, Q-48 and Q-51 models) |
| `engine` | `crates/idb-storage/src/engines/btree/engine.rs` |

`crates/idb-storage/src/lib.rs:15` re-exports `idb_core::sync` as `crate::sync`,
so the `crate::sync::{Mutex, RwLock, ...}` imports in `bpm:12` and
`frame:8-10` resolve to the shim in `sync`.

### Where the history comes from

Q-27, Q-30 and Q-35 come from the local forge (issues 31, 34, 39). Their
text says "commit: (uncommitted)", so it names no commit. For pre-fix code I
read git diffs. The relevant commits are:

- `483c838` (Q-27 fix; the diff shows the code before it).
- `8f25803` (Q-30 first root cause).
- `81295a1` (Q-30 second root cause).
- `ef2b579` (Q-35).

Citations into those diffs are by commit id, not by line, because I did not
check line numbers in historical trees.

---

## 1. Scope

### In the model

| Operation | Code | Why it is in |
|-----------|------|--------------|
| Pin | `Frame::pin` (`frame:96-98`), called at `bpm:203`, `509`, `545`, `560`, `727` | The pin count is the safety fence for eviction. Every past bug involved it. |
| Unpin | `unpin_page_internal` (`bpm:446-479`), called from guard drop (`guard:85-91`, `177-183`) | It writes replacer state outside the page-table lock. This is the Q-35 site. |
| Fetch, cache hit | `fetch_page_internal` + `handle_cache_hit` + `pin_resident` (`bpm:485-521`) | The hot path. It races with eviction. `pin_resident` is shared with the public flush. |
| Fetch, cache miss | `handle_cache_miss`, `release_failed_frame`, `release_load_waiter` (`bpm:535-645`) | Q-30 root cause 2 lived here. The Q-46 fix (load under the latch, failed-load path) lives here too. |
| Eviction | `get_free_frame` + `evict_page` (`bpm:651-828`) | Q-27, Q-30 root cause 1, Q-35 all live here. |
| Flush | `write_back_if_dirty` (`bpm:854-877`), `try_flush_frame` (`bpm:831-842`), `flush_page` (`bpm:262-293`), `flush_all_pages` (`bpm:296-308`) | Disk write-back. Eviction uses `try_flush_frame`. The public flush uses `flush_page`. `engine:260` calls `flush_all_pages`. |
| New page | `new_page` + `fetch_page_write_new` (`bpm:181-218`) | A third way a frame gets a page. |
| Policy swap | `swap_policy` (`bpm:376-439`) | Rewrites the replacer while others use it. Q-27 and Q-30 involved it. |

### Left out

| Left out | Reason |
|----------|--------|
| `delete_page` (`bpm:227-255`) | The task did not list it, and grep over `crates/` finds no caller outside the BPM's own tests. The only other mentions are two comments in `crates/idb-storage/src/engines/btree/iterator.rs` (lines 32 and 124). I record its lock window in section 4 and section 8, because the window looks unsafe. |
| Statistics (`bpm:65`, `stats.rs`) | Only `AtomicU64` counters (`crates/idb-storage/src/buffer/stats.rs` lines 29-44). No BPM control flow reads them. |
| Replacer internals: ordering, ARC ghost lists, 2Q queues, scores | The BPM sees only a *tracked set* and an *evictable set* plus a victim choice. The model keeps those and lets the victim choice be any evictable frame. Policy quality is not a safety property. |
| Warm-swap state transfer (`export_state`, `import_state`, `traits:183-193`) | It changes ranking only. It does not change which frames are tracked or evictable (the BPM re-registers every frame afterwards, `bpm:410-423`). |
| Disk manager internals (`dm`) | Treated as a map from page id to page content with atomic read, write and allocate. Failures are a separate question (section 8, Q8-7). |
| Page bytes | Abstracted to a version tag per page. Real bytes, checksums and page headers do not affect any BPM control decision. |
| Guard idempotence (`dropped` flag, `guard:43`, `135`) | RAII gives exactly one unpin per guard. The model drops each guard once. |
| `checked_read_page`, `checked_write_page` (`bpm:142-151`) | Thin wrappers over the fetch calls. |
| The btree latch-crabbing protocol above the BPM | A user of the BPM. The model uses abstract threads that fetch, hold and drop. Deadlock between user-held latches is the user's concern. |
| Crash recovery, WAL | Separate subsystem (`docs/stability.md`). The BPM has no WAL hook. |
| Memory ordering | The code uses `Ordering::Relaxed` for pin and dirty (`frame:97`, `106`, `114`, `130`, `136`, `142`). The model assumes sequential consistency. See Q8-8. |
| Query methods (`stats`, `pool_size`, `free_frame_count`, `page_count`, `get_pin_count`, `contains_page`, `get_policy_name`, `disk_page_count`; `bpm:311-352`) | Read-only observers. The model reads the variables directly. `free_frame_count` + `page_count` are the two reads the shuttle test uses for "frame conservation" (`shuttle:192-193`). They are two separate lock holds, so they are valid only at rest. |

---

## 2. State variables

One row per variable the spec will have. "Lock" is the lock that must be
held to *change* it. "Read rule" says what a reader needs.

Notation: `f` is a frame id in `0..pool_size`. `p` is a page id.

| Spec variable | Where it lives | Type in code | Lock that protects it | Legal values |
|---|---|---|---|---|
| `pool_size` (constant) | `bpm:68`, set `bpm:93` | `usize` | none (immutable) | `> 0`, asserted at `bpm:81` |
| `page_table` | `bpm:50` | `RwLock<HashMap<PageId, FrameId>>` | `pt` write lock for every change: inserts at `bpm:207`, `578`; removes at `bpm:247` (`delete_page`), `603` (failed load), `819`. Read lock for lookups (`bpm:269`, `298`, `327`, `339`, `346`, `488`). | Partial map from page to frame. Must be injective (no two pages on one frame). At most `pool_size` entries. |
| `free_list` | `bpm:53`, built full at `bpm:84` | `Mutex<Vec<FrameId>>` | `free_list` mutex. Push at `bpm:251` (`delete_page`, under `pt.w`), `573`, `609` (failed load), `643` (load waiter); pop at `bpm:654`; length read at `bpm:322`. | Set of frames with no duplicates. LIFO order (`bpm:52`) only affects locality, so the model may treat it as a set. |
| `frame[f].page_id` | `frame:31` | `Mutex<Option<PageId>>` (its own tiny lock, `frame:81`, `87`) | The per-frame `page_id` mutex makes each get/set atomic. Written at `bpm:202`, `248`, `544`, `570`, `604` (failed load), `821`. Read at `bpm:112`, `131`, `284` (the load checks), `728`, and in the asserts at `bpm:622`, `856`. | `None` or `Some(p)`. See section 3 for when it may disagree with `page_table`. |
| `frame[f].pin` | `frame:34` | `AtomicU32` | No lock. One atomic instruction per change. Increments: `bpm:203`, `509` (cache hit and public flush), `545`, `560`, `727`. Decrements: `bpm:453`, `569`, `626` (failed load), `767`. Underflow is asserted (`frame:107`). | `0 ..`. Unbounded in code; the model needs a constant bound (threads plus 1). |
| `frame[f].dirty` | `frame:37` | `AtomicBool` | No lock. Set at `bpm:450` (via `frame:129-131`). Cleared at `bpm:249`, `571`, `630` (failed load), `872` (inside the latch hold, Q-47). | `true` or `false`. |
| `frame[f].latch` (the data latch) | `frame:28` | `RwLock<Page>` | It is itself the lock. Read acquires: `bpm:111`, `283` (public flush), `836` (try-read in eviction, never blocks). Write acquires: `bpm:130`, `201`, `216`, `543` (the loader, held across the disk read). Held by guards (`guard:41`, `133`). | `Free`, `Readers(n >= 1)`, `Writer`. |
| `frame[f].data` | inside `frame:28` | `Page` (4 KiB) | The data latch. Written under write latch (`bpm:201`, `595`, and user code through `PageWriteGuard`). Read under read latch (`bpm:869`, through the `page` argument of `write_back_if_dirty`). | Abstract: a version tag, such as `(page, version)`. Needed so the spec can say "disk has the latest version". |
| `disk[p]` | behind `bpm:62` | `Mutex<Box<dyn DiskManager>>` | The `disk_manager` mutex. Read `bpm:590` (under the loader's write latch); write `bpm:869` (under a read latch); allocate `bpm:168`; count `bpm:332`. | Map from allocated page to version tag. `allocate_page` returns the next id (`dm:188-192` for the memory backend). |
| `replacer.tracked` | policy-specific. FIFO: `in_queue` (`fifo:24`). LRU: keys of `cache` (`lru:27`, tested at `lru:91`). LRU-K: keys of `history` (`lru_k:178`). 2Q, ARC: keys of `frame_location` (`two_q:185`, `arc:431`). Clock: keys of `frame_to_index` (`clock:40`, `113`). | inside `Mutex<Box<dyn EvictionPolicy>>` at `bpm:57` | The `replacer` mutex. `record_access` adds. `evict`, `remove` delete. | Subset of frames. |
| `replacer.evictable` | FIFO `evictable` (`fifo:27`), LRU `lru:30`, ARC and 2Q `evictable` (`arc:434`, `two_q:188`), LRU-K `lru_k:181`. Clock: per-entry bool plus counter `num_evictable` (`clock:114-122`). | same | the `replacer` mutex | Subset of `tracked` (the Q-35 contract, `traits:136-143`). |
| `replacer.policy` | `bpm:57`, replaced at `bpm:397` and `402` | `Box<dyn EvictionPolicy>` | the `replacer` mutex (and `pt` write, `bpm:385`) | Abstract: not needed except that a swap resets `tracked` and `evictable`. |
| Thread-local: program counter | n/a | n/a | n/a | Position in the steps of section 5. |
| Thread-local: `frame_id`, `old_page_id`, retry counter | `bpm:688-689`, loop `bpm:687` | locals | n/a | `frame_id`: frame owned by this thread (see section 3, HANDOFF). Retry counter `0..64` (`bpm:686`). |
| Thread-local: held guards | `guard:32-44`, `124-136` | `PageReadGuard`, `PageWriteGuard` | n/a | A guard holds one pin and one latch hold on `(frame_id, page_id)`. |
| Stats | `bpm:65` | atomics | none | Left out. |

Not state: `frames` (`bpm:47`) is a fixed `Vec` and is never resized.

Notes on the table:

1. `frame[f].pin` has six kinds of holder, and the code does not tell them
   apart. They are user guards, and an in-flight fetch between `bpm:509` and
   guard creation (`bpm:117`, `136`). They are also a loader from `bpm:545`
   until it succeeds or fails (and `bpm:203` for a new page), a thread that
   waits on a loading frame's latch, a public flush between `bpm:272` and its
   guard drop, and an evictor's reservation (`bpm:727`). The spec may keep
   only the sum. If it also keeps the holder kind, it can state "the
   reservation pin is never leaked" (see Q8-7).
2. `page_table` and `frame[f].page_id` store the same fact twice. They are
   written in different steps, so they can disagree between steps. The spec
   needs both variables to see those gaps.
3. Ownership of an unmapped frame (after `bpm:654` or `bpm:825`, before
   `bpm:578`, and after `release_failed_frame` returns true until `bpm:609`
   or `bpm:643`) is not stored in any field. It exists only as a local variable
   in the owning thread. The spec needs a thread-local `owned` variable, or
   an auxiliary variable `owner[f]`, to express "only one thread owns this
   frame". See Q8-10.

---

## 3. Implicit state machines

### 3.1 Frame lifecycle

The code has no `FrameState` enum. The states below are combinations of the
variables in section 2. Predicates:

- **mapped**: `f` is a value of `page_table`.
- **tracked / evictable**: membership in the replacer sets.
- **free**: `f` is in `free_list`.

| State | free | mapped | pin | tracked | evictable | `page_id` | dirty |
|---|---|---|---|---|---|---|---|
| `FREE` | yes | no | 0 | no | no | None | no |
| `HANDOFF` (owned by one thread, nothing yet loaded) | no | no | 0 | no | no | None | no |
| `STAGED` (owner set the page id and pin, not yet published) | no | no | 1 | no | no | Some(p) | no |
| `LOADING` (mapped, pinned, write-latched by the loader while it reads from disk) | no | yes | >= 1 (the loader, plus any waiter) | yes | no | Some(p) | no |
| `FAILED` (the disk read failed, waiters remain) | no | no | >= 1 (waiters only) | yes | no | None | no |
| `PINNED` (resident, in use) | no | yes | >= 1 | yes | no | Some(p) | any |
| `DRAINING` (resident, last pin dropped, replacer not yet told) | no | yes | 0 | yes | no | Some(p) | any |
| `IDLE` (resident, evictable) | no | yes | 0 | yes | yes | Some(p) | any |
| `RESERVED` (an evictor picked it; victim) | no | yes | >= 1 (includes the reservation) | no, or yes if a hit re-tracked it | no | Some(p) | any |
| `DELETING` (only `delete_page`) | no | no | 0 | yes | yes | Some(p), then None | any, then no |

`HANDOFF` and `STAGED` have no field that marks them. A thread holds the
frame id in a local variable and no one else can reach the frame, because it
is neither free, mapped, nor tracked. In the miss path the loader already
holds the write latch in `STAGED` (`bpm:543`). The latch is free, so the
loader never blocks.

`LOADING` is marked by the latch: the loader holds the write latch from
`bpm:543` until the read ends (`bpm:596`) or fails (`bpm:607`). A hit or a
flush on the frame finds the mapping, pins the frame, and then waits on the
latch (section 4.3). A thread that pins a `LOADING` frame does not change its
state name. It only raises `pin`.

`FAILED` holds only pins from waiters. The loader has already dropped its own
pin. The frame is unmapped and its `page_id` is `None`, but it is still
tracked. This is the one place besides `DELETING` where a tracked frame is not
mapped (invariant I7). A waiter that gets the latch sees `page_id() != Some(p)`
(`bpm:112`, `131`, `284`) and calls `release_load_waiter` (`bpm:638`). The
waiter that drops `pin` to 0 removes the frame from the replacer, clears
dirty, and pushes it to the free list (`bpm:620-632`, `643`). If the loader's
own unpin reaches 0, the loader does that work instead and the state skips
`FAILED`.

Transitions:

| From | Event (function, step id from section 5) | To | Code |
|---|---|---|---|
| `FREE` | pop from free list (`get_free_frame`, M2) | `HANDOFF` | `bpm:653-662` (pop at `654`) |
| `IDLE` | evictor picks victim and reserves it (`evict_page`, V2 + V4) | `RESERVED` | `bpm:697` (leaves replacer), `bpm:727` (pin) |
| `RESERVED` | evictor commits (V12a-d) | `HANDOFF` | `bpm:815-822`, return `bpm:825` |
| `RESERVED` | evictor abandons (V11a, V11b): latch busy (`flushed` false), pin held, or dirty | `PINNED` if `pin > 0`; else `IDLE` | `bpm:768-803` |
| `HANDOFF` | miss takes the write latch, sets page id, pins (M5, M6, M7) | `STAGED` | `bpm:543-545` |
| `HANDOFF` | new page (N3-N5) | `STAGED` | `bpm:201-203` |
| `STAGED` | publish after miss, won (M11) | `LOADING` | `bpm:578-584` |
| `STAGED` | publish after new page (N6, N7) | `PINNED` | `bpm:206-214` |
| `STAGED` | miss lost the race (M10) | `FREE` | `bpm:560-573` (briefly neither staged nor free between `bpm:566` and `573`) |
| `LOADING` | read succeeds, copy done, loader drops the latch (M13) | `PINNED` | `bpm:593-596`, latch drop at the end of `handle_cache_miss` |
| `LOADING` | read fails, loader is the last pin (M14a) | `FREE` | `bpm:602-610` |
| `LOADING` | read fails, waiters hold pins (M14b) | `FAILED` | `bpm:602-607` |
| `FAILED` | a waiter drops the last pin (W-rel) | `FREE` | `bpm:638-644`, `620-632` |
| `IDLE` | cache hit (H3, H4) | `PINNED` | `bpm:509`, `bpm:518-519` |
| `IDLE` | public flush pins the frame (L1) | `PINNED` | `bpm:272` calls `pin_resident`, `bpm:509`, `518-519` |
| `PINNED` (pin n >= 2) | guard drop (U2) | `PINNED` (pin n-1) | `bpm:453`; `new_pin_count != 0` so `bpm:461` does not fire |
| `PINNED` (pin 1) | guard drop (U2) | `DRAINING` | `bpm:453` |
| `DRAINING` | replacer told (U4), pin still 0 | `IDLE` | `bpm:471`, `477` |
| `DRAINING` | a hit pinned it first (H3), then U4 reads pin > 0 | `PINNED` | `bpm:471`, `477` writes `false` |
| any resident state | policy swap (S2) | same state; `tracked` and `evictable` recomputed from `pin` | `bpm:410-423` |
| `IDLE` or `DRAINING` (pin 0) | `delete_page` (section 4.3, no step ids) | `DELETING`, then `FREE` | `bpm:227-255` |

The dirty flag is a second, independent machine on top of the frame state:

| From | Event | To | Code |
|---|---|---|---|
| clean | write guard drops (U1) | dirty | `bpm:449-451`, caller `guard:181` always passes `true` |
| dirty | `write_back_if_dirty` finishes writing (F4), latch still held | clean | `bpm:872` |
| dirty | frame discarded by `delete_page` | clean | `bpm:249` |
| any | lost-race loser frame cleaned (M10) | clean | `bpm:571` |
| any | failed-load frame released by its last pin (M14, W-rel) | clean | `bpm:630` |

No code path clears dirty when a frame is loaded. The code relies on the
frame already being clean when it arrives (every route into `HANDOFF` is
through `free_list`, whose pushes clear dirty, or through `evict_page`
commit, which requires `!is_dirty()` at `bpm:768`).

### 3.2 Replacer entry (per frame)

| From | Event | To | Code |
|---|---|---|---|
| untracked | `record_access(f, p)` | tracked, not evictable (new entries start non-evictable; Clock says so explicitly) | `clock:103`; sites `bpm:212`, `411`, `518`, `563`, `581`, `796` |
| tracked | `record_access` again | unchanged evictability | FIFO: `fifo:78` skips if already in queue |
| tracked | `set_evictable(f, true)` | evictable | `bpm:422`, `477`, `797` |
| untracked | `set_evictable(f, true)` | **no change** (the contract) | `traits:136-143`; guards at `fifo:102`, `lru:91`, `lru_k:178`, `two_q:185`, `arc:431`; Clock does nothing for unknown frames (`clock:113`) |
| tracked | `set_evictable(f, false)` | not evictable | `bpm:213`, `422`, `477`, `519`, `564`, `582`, `797` |
| evictable | `evict` / `evict_for_page` | untracked | `bpm:697`; `traits:155` ("removed from the policy's tracking structures") |
| tracked | `remove` | untracked | `bpm:250`, `629` (failed load, last pin), `816` |
| any | `swap_policy` | all untracked, then every mapped frame re-tracked; evictable iff `pin == 0` | `bpm:397`, `402`, `410-423` |

### 3.3 Data latch (per frame)

| From | Event | To | Code |
|---|---|---|---|
| `Free` | read acquire | `Readers(1)` | `bpm:111`, `283` (public flush), `836` (try-read in eviction, may fail) |
| `Readers(n)` | read acquire | `Readers(n+1)` | same |
| `Free` | write acquire | `Writer` | `bpm:130`, `201`, `216`, `543` (the loader, held across the disk read) |
| `Readers`, `Writer` | release | smaller or `Free` | `guard:88`, `180` (guard drop), `bpm:113`, `132`, `287` (waiter drops after a failed load), `572`, `607` and function end (loader), `bpm:837-839` (end of the try-flush arm), end of statement `bpm:201` |

A guard releases the latch *before* it unpins (`guard:88` then `89`;
`guard:180` then `181`). So "latch held" implies "pinned", but not the other
way round. Two exceptions exist in the loader. It holds the write latch at
`bpm:543` before its pin at `bpm:545`. In the failed-load path it unpins at
`bpm:626` before it drops the latch at `bpm:607`. The frame is unreachable by
other threads in the first case. In the second case no other thread can pin
it, because it is unmapped.

A write guard marks dirty *after* it releases the latch (`guard:180`, then
`bpm:450`). The flush clears dirty *while* it holds a latch (`bpm:872`, Q-47).
This order is what keeps a write from being lost. A write that the flush
missed has not yet marked dirty, so its mark lands after the clear.

### 3.4 Guard (per guard)

`HELD -> DROPPED` once (`guard:86-90`, `178-182`). `HELD` implies: pin
`>= 1` on the frame, and the latch is held in the guard's mode.

### 3.5 Eviction attempt (thread-local machine of `evict_page`)

| From | Event | To | Code |
|---|---|---|---|
| `SELECT` | replacer has no evictable frame | return `Err(NoFreeFrames)` | `bpm:699-706` |
| `SELECT` | victim has `pin > 0` | `SELECT` (retry) | `bpm:711-720` |
| `SELECT` | victim pinned by reservation | `RESERVED` | `bpm:727-735` |
| `RESERVED` | `old_page_id` is `None` | `FLUSHED` with `flushed = true` | `bpm:754` |
| `RESERVED` | frame is clean (`try_flush_frame` returns early) | `FLUSHED` with `flushed = true` | `bpm:833-834` |
| `RESERVED` | frame is dirty, `try_page` gets the read latch, write succeeds | `FLUSHED` with `flushed = true` | `bpm:836-839` |
| `RESERVED` | frame is dirty, `try_page` fails because a writer holds the latch (Q-51) | `FLUSHED` with `flushed = false` | `bpm:840` |
| `RESERVED` | frame is dirty, latch obtained, `write_page` returns an error (Q-49) | `FLUSHED` with the error kept in `flush_result`. Phase 3 abandons the victim (unpin, restore the replacer) and then returns the error, so the pin is not leaked. | `bpm:753`, `869`, `768-803` |
| `FLUSHED` | after unpin, `!flushed` or `pin > 0` or dirty | `SELECT` (abandon, retry) | `bpm:768-803` |
| `FLUSHED` | after unpin, `pin == 0` and clean | `DONE` (commit) | `bpm:805-825` |
| `SELECT` | 64 retries used | return `Err(NoFreeFrames)` | `bpm:686-687`, `827` |

### 3.6 Combinations that are meant to be impossible

Marked **doc** if a comment or contract states it; **inferred** if I derived
it from reading.

| # | Impossible combination | Source |
|---|---|---|
| I1 | `f` free and mapped | inferred |
| I2 | `f` free and (`pin > 0` or tracked or dirty or `page_id` is `Some`) | inferred. The pushes at `bpm:251`, `573`, `609` and `643` come after `set_page_id(None)` and `clear_dirty`. For `251`, `replacer.remove` also comes first. For `609` and `643`, `release_failed_frame` does the remove (`bpm:629`) and pushes only if it returned true. For `573`, the loser frame was never tracked. |
| I3 | Two pages map to one frame | inferred. Q-30 root cause 2 produced a version of this. |
| I4 | `f` in `evictable` but not in `tracked` | **doc**: `traits:136-143` |
| I5 | `f` mapped, `pin == 0`, tracked, not evictable, with no thread in `unpin_page_internal` or in an eviction attempt (the Q-35 leak; "stuck") | **doc** in the Q-35 comments at `bpm:772-781` |
| I6 | `pin > 0` and `evictable`, *and* no hit thread currently between `bpm:509` and `519` | inferred. Inside that gap the combination is allowed. See the note below. |
| I7 | `f` tracked but not mapped, except in `DELETING` and `FAILED` (the "ghost") | **doc**: `bpm:547-549` (the comment names the Q-30 ghost-frame fix and the long explanation was cut). `DELETING` is the exception I found in `delete_page`. Since Q-50 it lasts only inside one `pt.w` hold, so no other thread can see it. `FAILED` is the new exception from Q-46. |
| I8 | `f` dirty and `page_id == None`; `f` dirty and free | inferred |
| I9 | Two threads own the same unmapped or reserved frame (double ownership) | **doc**: `bpm:722-726` |
| I10 | At rest: `|free| + |mapped| != pool_size` | **doc**: `shuttle:26-27`, `191-201`, `265-276` |
| I11 | `page_table[p] = f` but `frame[f].page_id != Some(p)` | inferred. It holds at every step boundary I checked except `bpm:202-207` and `bpm:544-578` where `page_id` is set first and the map entry comes later (that is the other direction: `page_id` set, not mapped). The failed-load path clears the map entry and `page_id` in one `pt` write hold (`bpm:602-604`), so they do not disagree. |

**Note on I6.** `pin` and `evictable` are written at different instants. The
gap is real and is allowed. A hit does `pin` at `bpm:509`, then writes
`evictable = false` at `bpm:519`. Before that, an unpinner may have
written `evictable = true` (`bpm:477`). So `pin > 0 and evictable` exists for
a short time. It is safe only because the hit holds `pt` read across both
lines (`bpm:488`-`494`) and every consumer of `evictable` that checks `pin`
(eviction, `bpm:711`; swap, `bpm:413`) holds `pt` write. Do **not** write
`evictable => pin = 0` as a plain invariant. It will fail.

**Note (inferred, mine).** Every *increment* of a mapped frame's pin count
happens while holding `pt` (read at `bpm:509`, write at `bpm:560`, `727`).
The two increments without `pt` (`bpm:203`, `545`) are on frames no one else
can reach. Decrements need no lock (`bpm:453`, `569`, `767`). This is why
pin reads under `pt` write are stable against increments.

---

## 4. Locks and their order

### 4.1 Every lock

| # | Lock | Declared | Kind | Held across |
|---|------|----------|------|-------------|
| L1 | `pt` (page table) | `bpm:50` | `RwLock` | short critical sections; never across disk I/O |
| L2 | `free_list` | `bpm:53` | `Mutex` | one pop or push |
| L3 | `replacer` | `bpm:57` | `Mutex` | policy calls; never across I/O |
| L4 | `disk_manager` | `bpm:62` | `Mutex` | one disk call (`FileDiskManager::write_page` ends with `sync_all`, `dm:114`) |
| L5 | `frame[f].latch` | `frame:28` | `RwLock` | long: held by user guards for as long as the user keeps the guard. The loader also holds the write latch across a disk read (`bpm:543-596`). |
| L6 | `frame[f].page_id` | `frame:31` | `Mutex` | only inside `page_id()` / `set_page_id()` (`frame:80-88`); a leaf lock |

Also: atomics `pin_count`, `is_dirty` (no lock), and the stats atomics.

`parking_lot` is the production backend; `shuttle` swaps in instrumented
locks (`sync:23-26`, `54-57`, `63-105`). The shim gained `try_read` (`sync:101-104`) for Q-51. The doc at `bpm:38-44` lists the
lock kinds; it does not list `frame.page_id` or the latch.

### 4.2 Order observed

- Outer to inner: `L5 (user-held) -> L1 -> L3`. `L1 -> L3` appears in hit,
  miss, evict, swap, the public flush (through `pin_resident`) and the
  failed-load release. `L3` is never held while taking `L1`.
- The loader also follows `L5 -> L1 -> L3`. It write-latches its private
  frame (`bpm:543`) and then takes `pt.w` (`bpm:550`, `602`) and the replacer
  (`bpm:580`, `629`). The latch never blocks there. It relies on every latch
  holder keeping its pin until after it drops the latch, so that no one holds
  the latch of a frame that sits on the free list or in `HANDOFF`.
- Since Q-50, `delete_page` takes `L2` while it holds `L1` (`L1 -> L2`, `bpm:251`). No other site nests them, because every other free-list push happens after `pt` is released. `L2` is still a leaf: nothing is taken while it is held, so the new edge cannot close a cycle.
- `L2`, `L4`, `L6` are leaves. Nothing is acquired while one is held.
  Exception: `write_back_if_dirty` runs under a read latch `L5` and takes `L4`
  (`bpm:868`). The loader takes `L4` under its write latch (`bpm:589`). So
  `L5 -> L4` exists on both paths.
- `L1` is never held while taking `L5` with a blocking call. Checked sites:
  `bpm:111`, `130`, `201`, `216`, `283`, `543` and `836` are all outside `pt`.
  Eviction phase 2 runs after `pt.w` is released (`bpm:735`) and uses a
  try-read at `bpm:836`. This matters: a thread that already holds a user
  guard (latch) and then needs `pt` cannot deadlock against a thread holding
  `pt` and waiting for that latch.
- Eviction never blocks on `L5` (Q-51). Before the fix, the flush in phase 2
  waited for the victim's read latch. A cache hit that held the victim's write
  latch could be waiting for a latch that the evictor's caller held. Now the
  evictor gives up and abandons the victim instead of waiting.
- I found no recursive acquisition of `pt` read (the `parking_lot` read
  lock is not safe to take twice if a writer is queued). `flush_all_pages`
  calls `flush_page`, but it has released its own `pt.r` before the loop.

### 4.3 Per operation: exact acquire and release sequence

Notation: `A(x)` acquire, `R(x)` release. `W` marks a window: a lock was
released and state read under it is used afterwards.

**Cache hit** (`fetch_page_read` / `fetch_page_write`, `bpm:109-137`, `485-521`)

1. `A(pt.r)` `bpm:488`
2. lookup `bpm:489`; hit
3. pin `bpm:509` (atomic)
4. `A(replacer)` `bpm:517`; `record_access`, `set_evictable(false)`; `R(replacer)` `bpm:520`
5. `R(pt.r)` `bpm:494` (block end; `bpm:492` returns first)
6. **W1**: `frame_id` is used at `bpm:111` / `130` with no lock. Only the pin protects it.
7. `A(latch)` read `bpm:111` or write `bpm:130`. Can block while another guard holds the latch, or while a loader holds it during a disk read (`LOADING`). The thread is pinned while it waits.
8. Check `frame.page_id() == Some(page_id)` at `bpm:112` or `131`. If not, the load failed: `R(latch)`, then `release_load_waiter` (below), then return an I/O error that names the page (`load_failed_error`; `bpm:113-115`, `132-134`). Otherwise create the guard (`bpm:117`, `136`).

**Cache miss** (`bpm:494-497`, `535-645`)

1. `R(pt.r)` `bpm:494`. **W2**: the miss decision is now stale.
2. `A(free_list)` `bpm:653`; pop `bpm:654`; `R(free_list)` `bpm:662`. If empty, go to evict (below).
3. `A(latch.w)` `bpm:543` on the private frame. It does not block. The loader holds it until the function returns (steps 7 and 8).
4. `set_page_id(Some)` `bpm:544` (leaf lock `L6`); pin `bpm:545`. The frame is `STAGED`.
5. `A(pt.w)` `bpm:550`. Re-check `bpm:551`.
   - **Lost the race**: pin winner `bpm:560`; `A(replacer)` `bpm:562`; track, not evictable; `R(replacer)` `bpm:565`; `R(pt.w)` `bpm:566`. **W10**: loser frame has `pin 1`, `page_id Some`, is unmapped, untracked, not free, and is write-latched by this thread. Then unpin `bpm:569`, `set_page_id(None)` `bpm:570`, `clear_dirty` `bpm:571`, `R(latch.w)` `bpm:572`, `A(free_list)` `bpm:573`, push, `R(free_list)`. Return the winner (`bpm:575`). The winner may still be `LOADING`. The caller then waits for its latch.
   - **Won**: `pt.insert` `bpm:578`; `A(replacer)` `bpm:580`; `record_access`, `set_evictable(false)`; `R(replacer)` `bpm:583`; `R(pt.w)` `bpm:584`. The frame is now `LOADING`: mapped, pinned, tracked, write-latched.
6. `A(disk)` `bpm:589`; `read_page` `bpm:590`; `R(disk)` `bpm:591`. The loader holds the write latch and no BPM lock. **W2b is closed**: the mapping exists before the read, so no other thread can load, change and evict the page in between. A hit on the frame pins it and waits on the latch.
7. **Read succeeds** (`bpm:593-596`): add to `pages_read`, copy the bytes into the frame (`bpm:595`), return the frame id. The write latch drops when the function returns. **W14**: the latch is free and the loader's pin is held until the caller's `fetch_page_*` takes the latch again (step 7 of the hit list). The pin protects the frame.
8. **Read fails** (`bpm:598-612`): `A(pt.w)` `bpm:602`; `pt.remove` `bpm:603`; `set_page_id(None)` `bpm:604`; `release_failed_frame` `bpm:605`. That function asserts `page_id` is `None` (`bpm:622`) and unpins (`bpm:626`). If the result is 0, it takes the replacer lock, removes the frame (`bpm:629`), clears dirty (`bpm:630`) and returns true. Then `R(pt.w)` `bpm:606`, `R(latch.w)` `bpm:607`, and if true, `A(free_list)` push `bpm:608-610`. Return the error. If the result is above 0, waiters hold pins and the frame is `FAILED`.
9. **Waiter** (a thread that pinned the frame during `LOADING`, then got the latch and saw `page_id != Some(p)`): it has already dropped its latch (`bpm:113`, `132`, `287`). `release_load_waiter` takes `A(pt.w)` `bpm:639`, calls `release_failed_frame` `bpm:640`, `R(pt.w)` `bpm:641`, and pushes to the free list if the result is true (`bpm:642-644`). `pt.w` serializes the unpins, so exactly one thread sees 0.

**Evict** (`evict_page`, `bpm:666-828`, entered from `bpm:663` or from `bpm:196`)

Loop up to 64 times (`bpm:686-687`):

1. `A(pt.w)` `bpm:694`.
2. `A(replacer)` `bpm:696`; `evict_for_page` `bpm:697`; `R(replacer)` `bpm:709`. If none: return `Err` at `bpm:706` (both released by scope exit).
3. Load `pin` `bpm:711`. If `> 0`: `R(pt.w)` `bpm:719`, retry.
4. Pin (reservation) `bpm:727`; read `page_id` `bpm:728`; `R(pt.w)` `bpm:735`.
5. **W3**: victim frame id and `old_page_id` are used for the flush and for phase 3. Safety rests on the reservation pin and on the page staying mapped.
6. Flush with no BPM lock held: `try_flush_frame` (below), `bpm:753`. It returns `false` if the victim's latch is busy (Q-51). An `Err` is kept as a value in `flush_result` (`bpm:752`) and does not return here (Q-49, fixed): phase 3 handles it.
7. `A(pt.w)` `bpm:762`. Unpin `bpm:767`. Test `!flushed`, then load `pin`, then `dirty` `bpm:768`.
   - **Abandon** (flush error, latch busy, pinned, or dirty): if `old_page_id` is `Some`: `A(replacer)` `bpm:795`; `record_access` `bpm:796`; read `pin` `bpm:797`; `set_evictable(pin == 0)` `bpm:797`; `R(replacer)` `bpm:798`. `R(pt.w)` `bpm:799`. If the flush returned an `Err` (Q-49), return it now (`bpm:802`), after the unpin and the replacer restore. Otherwise retry.
   - **Commit**: `A(replacer)` `bpm:815`; `remove` `bpm:816`; `R(replacer)` `bpm:817`; `pt.remove` `bpm:819`; `set_page_id(None)` `bpm:821`; `R(pt.w)` `bpm:822`.
8. **W3b**: after return (`bpm:825`) the frame is `HANDOFF`: unmapped, untracked, pin 0, `page_id None`. Nothing but the caller's local variable owns it.

**`try_flush_frame`** (`bpm:831-842`; the evictor holds the reservation pin and no BPM lock)

1. Load `dirty` `bpm:833`. If clean, return true with no latch.
2. Try to take the read latch: `frame.try_page()` `bpm:836`. It never waits. If a writer holds the latch, return false (`bpm:840`). The pin check and the dirty check in phase 3 then decide the rest.
3. `write_back_if_dirty` (below) with the latch held, `bpm:837-838`. `R(latch.r)` at the end of the match arm. Return true.

**`write_back_if_dirty`** (`bpm:854-877`; the caller holds a read latch and a pin)

1. Assert the frame holds `page_id` (`bpm:856-860`) and that `pin > 0` (`bpm:861`).
2. Load `dirty` `bpm:863`.
3. `A(disk)` `bpm:868`; `write_page` `bpm:869`; `R(disk)` `bpm:870`. An error returns here with no `clear_dirty` (`bpm:869`).
4. `clear_dirty` `bpm:872`. The caller still holds the latch. **W4 is closed**: a writer needs the write latch to change the bytes, so none can run between the disk write and the clear. A writer that finished earlier but has not yet marked dirty (`guard:88`, then `bpm:450`) marks after the clear and stays dirty.
5. The caller releases the latch: `try_flush_frame` at `bpm:839`, `flush_page` when its guard drops.

**Guard drop / unpin** (`guard:85-91`, `177-183`; `bpm:446-479`)

1. `R(latch)` `guard:88` / `180`.
2. Write guard only: `mark_dirty` `bpm:450`.
3. Unpin `bpm:453`. **W5**: `new_pin_count` is a local copy. It is used at `bpm:461`.
4. If `new_pin_count == 0`: `A(replacer)` `bpm:462`; load `pin` `bpm:471`; `set_evictable(pin == 0)` `bpm:477`; `R(replacer)` `bpm:478`.

**New page** (`bpm:181-218`)

1. `A(disk)` `bpm:167`; `allocate_page` `bpm:168`; `R(disk)`.
2. `get_free_frame` `bpm:196` (as in miss step 2 / evict). **W13**: frame is `HANDOFF`.
3. `A(latch.w)` and zero the page `bpm:201`; released at the end of the statement. **W6** starts.
4. `set_page_id(Some)` `bpm:202`; pin `bpm:203`.
5. `A(pt.w)` `bpm:206`; `pt.insert` `bpm:207`; `R(pt.w)` `bpm:208`. No existence check (the miss path has one at `bpm:551`).
6. `A(replacer)` `bpm:211`; track, not evictable; `R(replacer)` `bpm:214`.
7. `A(latch.w)` `bpm:216`. **W6** ends: the page was visible in `pt` from step 5 and the latch was free between steps 3 and 7.

**Policy swap** (`bpm:376-439`)

1. `A(pt.w)` `bpm:385`; snapshot `bpm:386-387`.
2. `A(replacer)` `bpm:389`.
3. Replace the policy `bpm:397` (cold) or `bpm:400-403` (warm).
4. For each mapped frame: `record_access` `bpm:411`; load `pin` (`is_pinned`) `bpm:413`; `set_evictable(!pinned)` `bpm:422`.
5. `R(replacer)` `bpm:426`; `R(pt.w)` `bpm:427`.

No window: the snapshot is used only while `pt.w` is held.

**`delete_page`** (left out of the model; `bpm:227-255`)

1. `A(pt.w)` `bpm:228`; lookup `bpm:230`; pin check `bpm:237`. A pinned page returns `Error::PagePinned` (`bpm:238`) with nothing changed.
2. Still under `pt.w` (Q-50): `pt.remove` `bpm:247`; `set_page_id(None)` `bpm:248`; `clear_dirty` `bpm:249`; `A(replacer)`, `remove` `bpm:250`, `R(replacer)`; `A(free_list)`, push `bpm:251`, `R(free_list)`; `R(pt.w)` `bpm:252`.
3. **W7 is closed.** The frame is unmapped, untracked, clean and free before `pt.w` is released. An evictor selects its victim under `pt.w` (phase 1), so it can never see the frame between "unmapped" and "free". Lock nesting here: `pt -> replacer` and `pt -> free_list`, one after the other, never `replacer -> free_list`.

**`flush_page`** (`bpm:262-293`)

1. `A(pt.r)` `bpm:269`; lookup `bpm:270`. If the page is not mapped, return `Ok` (`bpm:275`). Otherwise `pin_resident` `bpm:272` (pin `bpm:509`, `A(replacer)` `bpm:517`, `record_access`, `set_evictable(false)`, `R(replacer)` `bpm:520`); `R(pt.r)` `bpm:277`. Q-48: the pin is taken under `pt.r`, as in a hit.
2. **W8'**: between `bpm:277` and the latch at `bpm:283` the frame id is used with no lock. The pin protects it, as in W1. **W8 is closed.**
3. `A(latch.r)` `bpm:283`. It may block, for example on a loader. No BPM lock is held.
4. Check `page_id() == Some(page_id)` `bpm:284`. If not, the load failed: `R(latch)` `bpm:287`, `release_load_waiter` `bpm:288` (as in the miss list, step 9), return `Ok` `bpm:289`.
5. Build the `PageReadGuard` `bpm:291`. `write_back_if_dirty` `bpm:292` (above). The guard drops at function return: `R(latch)`, then `unpin_page_internal(frame, false)` (guard drop list below).

**`flush_all_pages`** (`bpm:296-308`)

1. `A(pt.r)` `bpm:298`; copy all page ids (not frame ids) `bpm:299`; `R(pt.r)` `bpm:300`.
2. For each page id, `flush_page` (`bpm:304-306`). Each call looks the page up again and pins it. A page evicted since the snapshot is skipped, because eviction flushed it. The first `Err` stops the loop (`bpm:305`). **W8b is closed**: the snapshot holds only page ids, so a stale frame id cannot be used.

### 4.4 Window summary

| Id | Window | What is used afterwards | What protects it |
|----|--------|-------------------------|------------------|
| W1 | `pt.r` released (`bpm:494`) to latch acquire (`bpm:111`, `130`) | `frame_id` | the pin from `bpm:509` |
| W2 | `pt.r` released (`bpm:494`) to `pt.w` acquired (`bpm:550`) | "page is not mapped" | re-check at `bpm:551` |
| W2b (closed, Q-46) | was: disk read to publish. Now the mapping (`bpm:578`) comes before the read (`bpm:590`) | the bytes read | the loader's write latch and pin, held from `bpm:543` and `545` |
| W3 | `pt.w` released (`bpm:735`) to `pt.w` acquired (`bpm:762`) | victim frame, `old_page_id` | reservation pin (`bpm:727`) and page still mapped |
| W3b / W13 | frame returned by `get_free_frame` to first pin (`bpm:545` or `bpm:203`) | the frame as private | convention only; no field |
| W4 (closed, Q-47) | was: read latch released to `clear_dirty`. Now `clear_dirty` (`bpm:872`) runs inside the latch hold | "I wrote the page; it is clean now" | the caller's latch, held across the write and the clear |
| W5 | unpin (`bpm:453`) to replacer lock (`bpm:462`) | `new_pin_count == 0` | pin is re-read inside the lock (`bpm:471`) |
| W6 | `new_page` latch released (`bpm:201`) to re-acquired (`bpm:216`), with the page mapped at `bpm:207` | page was zeroed | **nothing** (see Q8-9) |
| W7 (closed, Q-50) | was: `pt.w` released after the unmap to the free-list push. Now the unmap (`bpm:247`) to the push (`bpm:251`) is inside one `pt.w` hold | "frame is being deleted" | `pt.w`, held to `bpm:252` (see Q8-3) |
| W8, W8b (closed, Q-48) | was: snapshot to `flush_frame` with no pin. Now `flush_page` pins under `pt.r` (`bpm:272`) | the frame id | the pin from `bpm:509` (see W8' in the list above) |
| W8' | `pt.r` released (`bpm:277`) to latch acquire (`bpm:283`) | the frame id | the pin from `bpm:509` |
| W14 | loader drops its latch (function return, after `bpm:596`) to the caller's latch acquire (`bpm:111`, `130`) | the frame as loaded | the loader's pin, which the guard takes over |
| W15 | waiter pins a `LOADING` frame under `pt.r` (`bpm:509`) to latch acquire (`bpm:111`, `130`, `283`) | `frame_id` and the page id check | the pin. The check at `bpm:112`, `131`, `284` detects a failed load. |
| W10 | `pt.w` released (`bpm:566`) to free-list push (`bpm:573`) | loser frame stays private | frame is untracked and unmapped, so no one can reach it |
| W12 | hit: pin (`bpm:509`) to `set_evictable(false)` (`bpm:519`) | pin > 0 and evictable | `pt.r` held (blocks `pt.w` users) |

---

## 5. Atomic steps

A step is atomic here only when (a) one lock hold covers it, or (b) it is one
atomic instruction. For each step, the justification is given. "Lock hold"
means all the lines inside one acquire-to-release span.

Reading pins and `pt`: `pt` is changed only under `pt.w` (sites listed in
section 2). So a `pt.r` hold sees a fixed `pt`. The pin value is read only
while holding `pt` (read or write) or `replacer` or both (`bpm:237`, `341`,
`413`, `471`, `711`, `768`, `787-793` trace, `797`). The one exception is the
assert at `bpm:861`, which checks only that `pin > 0`. The caller's own pin
guarantees that. So a step that holds `pt.w` sees no pin *increase* from a
hit, a flush or a loader, but may see decreases.

### 5.1 Cache hit

| Step | Code | Atomic because | Notes |
|------|------|----------------|-------|
| H1 | `A(pt.r)` `bpm:488` | one lock operation | |
| H2 | lookup `bpm:489` | `pt.r` hold | miss: go to M0 |
| H3 | `pin` `bpm:509` | one atomic instruction (`frame:97`) | other pt readers can run between H2 and H3 |
| H4 | `record_access` + `set_evictable(false)` `bpm:517-520` | `replacer` hold | policy calls run as one step |
| H5 | `R(pt.r)` `bpm:494` | one lock operation | |
| H6 | latch acquire `bpm:111` / `130` | the latch itself | may block; pin is held while waiting (W1). Waits for a loader if the frame is `LOADING`. |
| H7 | check `page_id() == Some(page_id)` `bpm:112` / `131` | one `page_id` mutex read, under the latch | On mismatch the load failed. Drop the latch (`bpm:113`, `132`), run WR steps (section 5.2), return an I/O error that names the page. |

H1 to H5 all sit inside one `pt.r` hold. The public flush runs the same steps as H3 to H4 (`pin_resident`). Relative to anything that takes
`pt.w` (evict phase 1 and 3, miss publish, swap, delete, new page) they act
as one block. They are *not* one step relative to unpin (no `pt`) or other
hits (also `pt.r`).

### 5.2 Cache miss

Step ids M4 and M5 changed meaning with the Q-46 fix. The disk read that was
M4 is now M12. The old M5 (copy bytes) is now M13a. M5 is now the latch
acquire.

| Step | Code | Atomic because |
|------|------|----------------|
| M0 | miss decision `bpm:494-497` | local control flow, stale (W2) |
| M2 | pop free frame `bpm:653-662` | `free_list` hold |
| M3 | evict (V steps), only if M2 found none, `bpm:663` | see 5.3 |
| M5 | `A(latch.w)` on the private frame `bpm:543` | the latch. It does not block because no one else can reach the frame. |
| M6 | `set_page_id(Some)` `bpm:544` | `page_id` mutex |
| M7 | pin `bpm:545` | one atomic instruction |
| M8 | `A(pt.w)` `bpm:550` | one lock operation |
| M9 | re-check `bpm:551` | `pt.w` hold |
| M10a | pin winner `bpm:560` | one atomic instruction, under `pt.w` |
| M10b | track winner, not evictable `bpm:562-565` | `replacer` hold |
| M10c | `R(pt.w)` `bpm:566` | one lock operation |
| M10d | unpin loser `bpm:569` | one atomic instruction |
| M10e | `set_page_id(None)` `bpm:570` | `page_id` mutex |
| M10f | `clear_dirty` `bpm:571` | one atomic instruction |
| M10g | `R(latch.w)` `bpm:572` | the latch |
| M10h | push to free list `bpm:573` | `free_list` hold |
| M11a | `pt.insert` `bpm:578` | `pt.w` hold |
| M11b | track, not evictable `bpm:580-583` | `replacer` hold |
| M11c | `R(pt.w)` `bpm:584` | one lock operation |
| M12 | `read_page` `bpm:588-591` | `disk` hold, inside the write-latch hold. The result is `Ok` or `Err`. |
| M13a | success: copy bytes into the frame `bpm:594-595` | write-latch hold |
| M13b | success: return, the latch drops at function end `bpm:596` | the latch |
| M14a | failure: `A(pt.w)` `bpm:602`; `pt.remove` `bpm:603`; `set_page_id(None)` `bpm:604` | `pt.w` hold |
| M14b | failure: `release_failed_frame` `bpm:605`. Unpin; if the result is 0, `replacer.remove` and `clear_dirty` (`bpm:620-632`) | `pt.w` hold plus a `replacer` hold. The unpin is one atomic instruction. |
| M14c | failure: `R(pt.w)` `bpm:606`; `R(latch.w)` `bpm:607` | one lock operation each |
| M14d | failure, last pin only: push to free list `bpm:608-610` | `free_list` hold |
| WR1 | waiter: latch acquire, then page id check (H6, H7 or L2, L3) | see 5.1 and 5.8 |
| WR2 | waiter: `R(latch)` `bpm:113`, `132`, `287` | the latch |
| WR3 | waiter: `A(pt.w)` `bpm:639`; `release_failed_frame` `bpm:640` | `pt.w` hold plus a `replacer` hold |
| WR4 | waiter: `R(pt.w)` `bpm:641` | one lock operation |
| WR5 | waiter, last pin only: push to free list `bpm:642-644` | `free_list` hold |

M10d to M10h are five separate steps (W10). The frame is private and
unreachable, so the order among them cannot be observed. The spec may merge
them into one step with this reason. Keep them separate if the reviewer wants
the code order shown.

M14a to M14c are one `pt.w` hold, with the loader's latch held around it.
`pt.w` serializes every unpin in `release_failed_frame`, so exactly one thread
sees 0 and frees the frame (comment at `bpm:616-619`). The pin count that
`release_failed_frame` returns is the only thing that decides who frees. A
spec that models M14b as two separate steps (unpin, then replacer remove)
would be unfaithful, because both run under the same `pt.w` hold.

### 5.3 Evict (`evict_page`)

| Step | Code | Atomic because |
|------|------|----------------|
| V1 | `A(pt.w)` `bpm:694` | one lock operation |
| V2 | `evict_for_page` `bpm:696-709` | `replacer` hold. Result: `Some(f)` (removed from `tracked` and `evictable`) or `None`. |
| V3 | load `pin` `bpm:711`; if `> 0`, `R(pt.w)` and retry `bpm:719-720` | one atomic load under `pt.w` |
| V4 | pin (reservation) `bpm:727` | one atomic instruction under `pt.w` |
| V5 | read `page_id` `bpm:728` | `page_id` mutex (and `pt.w`) |
| V6 | `R(pt.w)` `bpm:735` | one lock operation |
| V7 | `try_flush_frame`: steps F1 to F5 | see 5.4. The result is `flush_result` (`bpm:752`): `Ok(true)`, `Ok(false)` (latch busy) or `Err`. An `Err` no longer returns here (Q-49, fixed). V10 treats it like a busy latch, and V11b returns it. |
| V8 | `A(pt.w)` `bpm:762` | one lock operation |
| V9 | unpin (drop reservation) `bpm:767` | one atomic instruction |
| V10 | test `flush_result` is not `Ok(true)` `\|\| pin > 0 \|\| dirty` `bpm:768` | a local boolean, then two atomic loads (`pin` first, then `dirty`) under `pt.w`. Treat as one step because `pin` cannot increase under `pt.w`, and every dirtying (`bpm:450`) comes before its unpin (`bpm:453`). Weak-memory caveat in Q8-8. |
| V11a | abandon (for any of the three reasons, including a busy latch): `record_access`, read `pin`, `set_evictable(pin == 0)` `bpm:794-798` | `replacer` hold (the pin read is inside the hold, per the Q-35 rule) |
| V11b | abandon: `R(pt.w)` `bpm:799`; retry, or, if `flush_result` is an `Err`, return it (`bpm:802`, Q-49) | one lock operation |
| V12a | commit: `replacer.remove(f)` `bpm:815-817` | `replacer` hold |
| V12b | commit: `pt.remove(old_page)` `bpm:819` | `pt.w` hold |
| V12c | commit: `set_page_id(None)` `bpm:821` | `page_id` mutex |
| V12d | commit: `R(pt.w)` `bpm:822`; return frame | one lock operation |

V11a and V12a-c each run under `pt.w`, so relative to every actor that needs
`pt` they are one block. They are *not* one step relative to unpin, which
needs only `replacer`.

### 5.4 `try_flush_frame` and `write_back_if_dirty`

| Step | Code | Atomic because |
|------|------|----------------|
| F1 | eviction only: load `dirty` `bpm:833`. If clean, return `flushed = true` | one atomic load |
| F2 | acquire the read latch: `try_page` `bpm:836` (eviction) or `A(latch.r)` `bpm:283` (public flush) | the latch. The try form returns at once. On failure, `flushed = false` (`bpm:840`). |
| F3 | load `dirty` `bpm:863`; `write_page` `bpm:868-870` | `disk` hold, inside F2's read-latch hold |
| F4 | `clear_dirty` `bpm:872` | one atomic instruction, still inside F2's latch hold |
| F5 | `R(latch.r)`: `bpm:839` (eviction) or guard drop (public flush) | the latch |

F1 is only a pre-check. F3 reads `dirty` again under the latch. If F3
returns `Err` from `write_page`, the code leaves at `bpm:869` with the latch
held until scope exit and without `clear_dirty`. The frame stays dirty.
Q-47: F4 comes before F5, so no writer can change the bytes between the disk
write and the clear. That was the old window W4.

### 5.5 Guard drop (unpin)

| Step | Code | Atomic because |
|------|------|----------------|
| U0 | release latch `guard:88` / `180` | the latch |
| U1 | `mark_dirty` (write guards) `bpm:449-451` | one atomic store |
| U2 | unpin `bpm:453` | one atomic instruction; returns the new count |
| U3 | test `new_pin_count == 0` `bpm:461` | local |
| U4 | `A(replacer)`, read `pin`, `set_evictable(pin == 0)`, `R(replacer)` `bpm:462-478` | `replacer` hold. Keep the pin read inside this step. |

U1 comes before U2 by code order (`bpm:450` then `453`), so a reader that
sees the new pin count after U2 also sees `dirty` in an SC execution.

### 5.6 New page

| Step | Code | Atomic because |
|------|------|----------------|
| N1 | `allocate_page` `bpm:167-168` | `disk` hold |
| N2 | `get_free_frame` `bpm:196` | M2 + V steps |
| N3 | zero the page `bpm:201` | write-latch hold (one statement) |
| N4 | `set_page_id(Some)` `bpm:202` | `page_id` mutex |
| N5 | pin `bpm:203` | one atomic instruction |
| N6 | `pt.insert` `bpm:206-208` | `pt.w` hold |
| N7 | track, not evictable `bpm:211-214` | `replacer` hold |
| N8 | latch acquire `bpm:216` | the latch |

### 5.7 Policy swap

| Step | Code | Atomic because |
|------|------|----------------|
| S1 | `A(pt.w)` + snapshot `bpm:385-387` | `pt.w` hold |
| S2 | replace policy and re-register all mapped frames `bpm:389-426` | `replacer` hold (one hold from `bpm:389` to `426`) |
| S3 | `R(pt.w)` `bpm:427` | one lock operation |

S2 is atomic relative to every other `replacer` user. It reads pins at
`bpm:413` while other threads may be *decrementing* pins without a lock
(U2). That decrement can land mid-S2. It is harmless: the decrementer next
needs `replacer` (U4), so its write comes after S2. And every other pin
reader needs `pt` or `replacer`. So S2 can be one step in the model.

### 5.8 Public flush (`flush_page`, `flush_all_pages`)

`delete_page` appears in section 4 with its window and has no steps. I give
the steps for `flush_page` and `flush_all_pages` because flush is in scope:

| Step | Code | Atomic because |
|------|------|----------------|
| L1 | `A(pt.r)`, lookup, `pin_resident`, `R(pt.r)` `bpm:269-277` | one `pt.r` hold. The pin and the replacer update (`bpm:509-520`) are H3 and H4. Not mapped: return `Ok` (`bpm:275`). |
| L2 | `A(latch.r)` `bpm:283` | the latch. It may block. The thread holds a pin and no BPM lock. |
| L3 | check `page_id() == Some(page_id)` `bpm:284` | one `page_id` mutex read, under the latch |
| L4 | mismatch only: `R(latch)` `bpm:287`, then WR3 to WR5 (section 5.2), return `Ok` `bpm:289` | see 5.2 |
| L5 | `write_back_if_dirty` (F3, F4) `bpm:292` | inside the latch hold from L2 |
| L6 | guard drop at function return: U0, U2 to U4 (section 5.5), with `is_dirty` false | see 5.5 |

For `flush_all_pages`: LA1 snapshot of page ids `bpm:297-300` (`pt.r` hold),
then one L1 to L6 sequence per page id `bpm:304-306`. The pin from L1 is held
until L6, so the flush uses the right frame (Q-48).

---

## 6. Candidate invariants found in the code

Label: **from the code.** These are quotes of existing assertions and
documented rules. The approved invariants will come from a reference system
later, not from this list.

### 6.1 Runtime assertions in the component (complete list)

I searched `bpm:1-888` and `frame:1-177` for `assert`, `expect`, `panic`
(outside the `#[cfg(test)]` module).

- `bpm:81`: `assert!(pool_size > 0, "pool_size must be > 0");`
- `bpm:622-625`: `assert!(frame.page_id().is_none(), "failed frame still has a page id")`.
  This is new with Q-46. A frame released after a failed load has no page id.
- `bpm:856-860`: `assert_eq!(frame.page_id(), Some(page_id), "flush of a frame that does not hold the page")`.
  This is new with Q-48. It states the "right slot" rule directly.
- `bpm:861`: `assert!(frame.pin_count() > 0, "flush of an unpinned frame")`. New with Q-48.
- `frame:107`: `assert!(old > 0, "pin count underflow");`
- `guard:101`, `193`, `202`: `.expect("... used after drop_guard()")`.

That is all. In particular, no code asserts "free frame is unmapped" or
"frame is not already owned". The assert at `bpm:856` covers one direction of
"mapped frame has the page id the map says", but only for flushes.

### 6.2 Documented rules and contracts

1. `traits:136-143`: "`set_evictable(_, true)` for a frame this policy does
   not currently track (never `record_access`ed, or removed by
   `evict`/`remove`) MUST be a no-op." This is `evictable ⊆ tracked`.
   Guards: `fifo:102`, `lru:91`, `lru_k:178`, `two_q:185`, `arc:431`; Clock is
   per-entry (`clock:113`).
2. `traits:133-134`: "Pinned frames (pin_count > 0) must never be evicted."
3. `traits:155`: the chosen victim "is removed from the policy's tracking
   structures".
4. `bpm:463-470` (Q-35 rule): "derive evictability from a pin-count read taken
   INSIDE the replacer lock. Every evictability writer serializes on this
   lock; whichever write lands last must reflect the freshest pin state".
   Also applied at `bpm:782-786` and `bpm:797`.
5. `bpm:672-678` (Q-27): the pin check under `pt.write` "sees the final
   value", because `handle_cache_hit` holds `pt.read` for its entirety.
6. `bpm:679-685` (Q-30): "a dirty victim must be flushed to disk *before* it
   leaves the page table."
7. `bpm:722-726`: the reservation pin "makes the frame un-reusable: a
   concurrent evictor's pin check sees our pin and abandons, so the frame
   can't be double-owned".
8. `bpm:547-549`: publish under `pt.write`, "re-checking for a concurrent
   loader of the same page (Q-30 ghost-frame fix)". The older, longer
   comment that explained the "ghost" frame is gone.
9. `bpm:532-534`: "Lock order: frame latch (taken while the frame is private,
   so it never blocks for long) -> page_table -> replacer." This replaces the
   old "page_table outer, replacer inner" comment.
10. `bpm:810-813`: after a read-only hit during the flush, "remove it again so
    no other evictor can select it while handle_cache_miss reloads it".
11. `bpm:222-223`: "The page must not be pinned" (delete).
12. `frame:30`: `page_id` is "Which page is currently loaded, or None if
    frame is empty."
13. `bpm:52`: the free list holds "free frame IDs".
14. `bpm:43`: "`frames`: No lock — fixed size, each Frame has internal locks."
15. `bpm:523-531` (Q-46): the frame is "write-latched and published in the page
    table BEFORE the disk read, so the page is never 'in flight' and
    unmapped". A hit "pins it and then waits on the latch, so it never sees
    half-loaded bytes".
16. `bpm:616-619` (Q-46): "pt.write serializes these decrements, so exactly
    one thread sees zero." That thread frees the frame.
17. `bpm:844-853` (Q-47): the dirty flag is cleared "while that latch is still
    held". A writer's guard releases the latch and only then marks the frame
    dirty.
18. `bpm:263-267` (Q-48): the pin "keeps eviction from reusing the frame for
    another page between the lookup and the write".
19. `bpm:742-746` (Q-51): "the flush must never BLOCK on the victim's latch".
    If the latch is busy, the frame is abandoned in phase 3.

### 6.3 Invariants the existing tests check

- `shuttle:26-27`: "every fetch of page P returns P's own marker (never
  another page's), and at rest every frame is either free or mapped (no
  ghost)."
- `shuttle:191-201` and `265-276`: `free_frame_count() + page_count() ==
  POOL_SIZE` at rest.
- `shuttle:65-70`: held page bytes 0 and 4095 equal the seeded marker.
- Not checked by that model: byte 2048, which the workers write (`shuttle:71`).
  So that model cannot see a lost update of worker data.
- `flush_shuttle:11-15`: the newer model gives every page a version byte
  (`VERSION_OFFSET`, byte 8). The final check demands that every page holds
  the last version a completed write put there and its own marker, both from
  the cache and after every frame is evicted and reloaded. It has scenarios
  for Q-46 (`stale_publish_scenario`), Q-47 (`dirty_cleared_scenario`), Q-48
  (`flush_without_pin_scenario`) and the failed load with waiters
  (`failed_load_with_waiters_scenario`, `flush_shuttle:177`). The failed-load
  scenario also checks `free_frame_count() + page_count() == POOL_SIZE`
  afterwards.
- `tests/it/fault_injection_test.rs`: `failed_read_returns_the_error_and_leaks_no_frame`
  checks the same frame conservation for a single failed read.

---

## 7. Past bugs as interleavings

Step ids are from section 5. "Pre-fix" step lists describe the code before
the fix, read from git diffs. I mark every place where the history does not
let me reconstruct an exact order. Sections 7.1 to 7.4 use the step ids of the
first draft. In those sections M4 means the disk read and M5 means the byte
copy. Today those are M12 and M13a, and M5 is the latch acquire. Line numbers
in "Fix lines" point at the current code. Section 7.5 is new.

### 7.1 Q-27 (reopened as Q-30; forge issue 31)

The text of Q-27 gives two layers. Fix commit: `483c838`.

**Layer (a): evictor reuses a frame a hit just pinned.**

Where history and code disagree: the issue text says "`handle_cache_hit` pins
*after* releasing pt.read". The pre-fix code (`483c838`, diff context)
shows the pin *inside* the `pt.r` block (`fetch_page_internal` called
`handle_cache_hit` before the block closed). So the issue's sentence does
not match the code. What the diff does show is this pre-fix `evict_page`:
it took only `replacer.lock`, called `evict_for_page`, and did not take
`pt.w` or check pin count. This interleaving follows from that code, not
from the issue text:

| Order | Thread | Step | State after |
|-------|--------|------|-------------|
| 1 | E (evictor) | pre-fix: `replacer.lock; evict_for_page` returns `F` | `F`: still mapped to page `P`, pin 0, untracked |
| 2 | H (hit on `P`) | H1, H2, H3, H4 | `F`: pin 1, tracked, not evictable. H returns `F` and waits for or takes the latch |
| 3 | E | pre-fix: reads `old_page_id`, flushes if dirty, `pt.remove(P)`, clears dirty, `set_page_id(None)` | `F`: unmapped, pin 1 |
| 4 | E's caller | M4-M11 for page `Q` into `F` | `F` holds `Q`'s bytes while H's guard is on it |

State reached: **I9** (double ownership) and a guard that reads another
page's bytes: "byte 0 of page X is page Y's data".

Fix lines: `bpm:697` (`pt.w` taken before `evict_for_page`) and `bpm:714`
(pin check under `pt.w`).

**Layer (b): swap re-registers a frame an evictor already took.**

Pre-fix `swap_policy` (diff of `483c838`): snapshot under `pt.r`, released
before locking the replacer; then `set_evictable(frame, !is_pinned)`.

| Order | Thread | Step | State after |
|-------|--------|------|-------------|
| 1 | E1 | `evict_for_page` returns `F` (pre-fix: no pin yet) | `F` untracked, mapped, pin 0 |
| 2 | S | snapshot includes `F`; re-register: `record_access`, `set_evictable(true)` since pin is 0 | `F` tracked and evictable |
| 3 | E2 | `evict_for_page` returns `F` again | two evictors own `F` |

State reached: I9. Fix: `bpm:388` (hold `pt.w` for the whole swap). This
interleaving is the one the issue text describes ("between `evict_for_page` ...
and `pt.remove`"). I could confirm the pre-fix swap code from the diff; the
exact order of E1's lines against S is as the issue states and I did not
find a replay of it.

**Staleness warning.** The Q-27 comment at `bpm:380-386` says swap "cannot
run while a victim is mid-eviction (between evict_for_page and pt.remove)".
After the Q-30 fix that is no longer true. `evict_page` releases `pt.w`
between `bpm:738` and `bpm:760`, so swap can run in that window (W3). The
reservation pin (`bpm:730`) now provides the protection: swap sees
`pin > 0` and writes `evictable = false` (`bpm:416`, `425`). See Q8-2.

### 7.2 Q-30, root cause 1: dirty victim unmapped before flush (forge issue 34)

Fix commit: `8f25803`. Pre-fix `evict_page` is visible in the diff of
`483c838` (and `8f25803`'s `-` lines).

Pre-fix order inside the evictor: under `pt.w`: select, pin check,
`was_dirty = is_dirty`, `pt.remove(P)`, `set_page_id(None)`, release `pt.w`.
Only after that: `flush_frame(F, P)`.

| Order | Thread | Step | State after |
|-------|--------|------|-------------|
| 1 | E | pre-fix phase 1: selects `F` (page `P`, dirty), unmaps `P`, `page_id None`, releases `pt.w` | `P` not in `pt`; `disk[P]` stale; `F` holds `P`'s newer bytes |
| 2 | T | H1, H2: `P` not mapped. M0 | T decides miss |
| 3 | T | M2/M3, then M4: `read_page(P)` | T reads the **stale** `disk[P]` |
| 4 | E | pre-fix: `flush_frame(F, P)` | `disk[P]` now has the newer bytes, too late for T |
| 5 | T | M5-M11 publish | pool holds stale `P`; the dirtied data is lost for T |

State reached: a mapped copy of `P` older than the latest `P` ("lost write").
The history's symptom is "a writer holding `fetch_page_write(P2)` reads byte
0 == 0": the history calls the result "reloaded as the blank on-disk slot". That
fits step 3.

Fix lines: reservation pin `bpm:730`; flush while mapped `bpm:751`;
unmap only after the flush `bpm:814`. The history says a first cut without
the reservation pin "traded the stale-read for a double-owner race". That
shows the reservation pin was needed. It does not give the interleaving of
that failed cut, so I cannot give it.

### 7.3 Q-30, root cause 2: same-page concurrent miss, "ghost" frame

Fix commit: `81295a1`. The diff shows the pre-fix publish: an unconditional
`let mut pt = self.page_table.write(); pt.insert(page_id, frame_id);` with
no look-up first.

| Order | Thread | Step | State after |
|-------|--------|------|-------------|
| 1 | T1 | H1, H2, H5: `P` not mapped | |
| 2 | T2 | H1, H2, H5: `P` not mapped | |
| 3 | T1 | M2 (frame `f1`), M4, M5, M6, M7 | `f1`: `page_id Some(P)`, pin 1, unmapped |
| 4 | T2 | M2 (frame `f2`), M4, M5, M6, M7 | `f2`: same |
| 5 | T1 | pre-fix publish: `pt.insert(P, f1)`; track | `pt[P] = f1` |
| 6 | T2 | pre-fix publish: `pt.insert(P, f2)` replaces the entry (`HashMap::insert` overwrites); track | `pt[P] = f2`. `f1`: `page_id Some(P)`, pin 1, tracked, mapped nowhere |
| 7 | T1 | guard drop U2, U4 | `f1` becomes evictable: ghost |
| 8 | E | evicts `f1`: `pt.remove(P)` (keyed by `f1`'s page id) | removes the live entry `P -> f2` |

State reached: I7 (tracked, not mapped) then I3 and corruption of the map.
The history says the ghost "deletes a **live** page-table entry / frees a
frame the pool still treats as resident → an unrelated page's slot gets
another page's bytes" and that the failure showed `byte 0 of PageId(0) ==
174`. Steps 1-8 above are exact for ghost creation and ghost eviction. The
history does **not** spell out the last hop, how page 173's bytes ended up
in the slot of page 0. I cannot reconstruct that hop and I am not going to
guess it.

Fix lines: re-check under `pt.w` at `bpm:553-579`. The shuttle model that
catches it is `same_page_miss_scenario` (`shuttle:167-219`). The history
states the first model (`swap_vs_eviction_scenario`) did *not* catch it,
because each writer touches the shared page once (`shuttle:159-165`).

### 7.4 Q-35: three-writer storm (forge issue 39)

Fix commit: `ef2b579`. The closing text names two proven schedules
((a) leak, (b) clobber) and one contract change (c).

**(a) Leak: abandon path did not restore evictability.**

| Order | Thread | Step | State after |
|-------|--------|------|-------------|
| 1 | E | V1-V6: reserves `F` (page `P`) | `F`: mapped, pin 1 (reservation), untracked |
| 2 | H (write hit on `P`) | H1-H5 | `F`: pin 2, tracked, not evictable |
| 3 | E | V7 flush (clean or dirty) | |
| 4 | H | guard drop U0, U1 (dirty), U2: `new_pin_count == 1` | `F`: pin 1. U3 sees `!= 0`, so U4 never runs |
| 5 | E | V8, V9 (pin 0), V10 sees dirty, takes **abandon** | pre-fix: `drop(pt); continue` with no replacer write |

State reached: `F` mapped, `pin 0`, tracked, **not evictable**, nobody
holding it. That is I5, a permanent leak. With every frame leaked,
`evict_for_page` returns `None` and fetches fail with `NoFreeFrames` while
nothing is pinned. Fix: `bpm:792-796`. The pre-fix `abandon` block is in the
`ef2b579` diff (the old comment said "the racer re-tracked it").

**(b) Clobber: pin read before taking the replacer lock.**

The history describes the first version of the fix for (a): read `pin`
*before* locking the replacer, then write.

| Order | Thread | Step | State after |
|-------|--------|------|-------------|
| 1 | E | abandon: V9 unpin; reads `pin == 1` (H still holds) **outside** the replacer lock | |
| 2 | H | guard drop U2: pin 0; U4: `A(replacer)`, `pin == 0`, `set_evictable(true)`, `R(replacer)` | `F` evictable (correct) |
| 3 | E | `A(replacer)`, `record_access`, `set_evictable(false)` from the stale read | `F` not evictable with pin 0: leak again |

The history says this schedule was *proven* ("caught fix (a) racing"). It
gives the idea and the two writes, but not a replay seed for this exact
order. The order above is my reading of its sentence. Fix: read `pin` inside
the lock at `bpm:795`, and in `unpin_page_internal` at `bpm:474`.

**(c) Contract `evictable ⊆ tracked` in all six policies.**

The closing text calls an untracked phantom "the strongest candidate
mechanism for the historical cross-page corruption". The test comment
`shuttle:221-233` gives the schedule it had in mind:

| Order | Thread | Step | State after |
|-------|--------|------|-------------|
| 1 | U (guard drop) | U2: pin 0; preempted before U4 (W5) | |
| 2 | others | another thread hits `F` and drops its guard, so `F` is evictable (H1-H4, U0-U4); then E1 evicts it (V1-V12) and hands it to miss thread M (`HANDOFF`) | `F`: unmapped, untracked, pin 0 |
| 3 | U | U4: reads `pin == 0`; `set_evictable(true)` on untracked `F` | pre-fix LRU/FIFO inserted it: phantom evictable |
| 4 | E2 | V2: `evict_for_page` returns `F`; V3 sees `pin == 0` (M has not pinned yet, W3b) | two owners of `F`: I9 |

State reached: I4 and I9. Fix: the contract at `traits:136-143` and the
guards listed in 6.2 item 1.

**Honest limits of what the history shows for Q-35.**

- The symptom that opened Q-35 was cross-page corruption (`byte 0 of
  PageId(12) == 23`). The two schedules that shuttle *replayed* ((a), (b))
  are leaks (`NoFreeFrames`), not corruption. No replayed interleaving of the
  original corruption is in the history.
- Schedule (c) is a hypothesis stated in a test comment and in the closing
  text. The text never says a replay produced it.
- The replay seed `shuttle_q35_replay` (`shuttle:315-325`) is stale by its
  own comment (`shuttle:309-312`).

### 7.5 Windows closed since the first draft (Q-46, Q-47, Q-48, Q-49, Q-50, Q-51)

The first four were open in the first draft. Q-49 and Q-50 were added on 2026-12-01. The order of steps below comes from
the code comments, the `flush_shuttle` scenarios and the old text of Q8-4 to
Q8-6. I did not replay them. Step ids for the old code use the first draft
numbering.

**Q-46 (fixed): stale copy published after a read with no lock.**

| Order | Thread | Step | State after |
|-------|--------|------|-------------|
| 1 | A | miss for `P`: old M4, reads `disk[P]` (version 1), holds no lock | `P` not mapped |
| 2 | B | loads `P`, writes version 2, drops its guard, then an eviction flushes `P` and unmaps it | `disk[P]` is version 2, `P` not mapped |
| 3 | A | old M8, M9: no entry for `P`, so it publishes its version 1 copy | pool holds version 1, `disk[P]` holds version 2 |

Fix: M5 to M11 now come before M12. The mapping and the write latch exist
before the read, so step 2 cannot unmap `P` while A holds its pin. A second
loader finds the mapping at M9 and adopts it. State added by the fix:
`LOADING`, `FAILED`, and the waiter steps WR1 to WR5.

**Q-47 (fixed): dirty flag cleared after the latch release.**

| Order | Thread | Step | State after |
|-------|--------|------|-------------|
| 1 | F | old flush: F2, F3 write the bytes, then old F4 releases the read latch | `disk[P]` holds version 1 |
| 2 | W | takes the write latch, writes version 2, drops its guard: U0, U1 (dirty), U2 | frame holds version 2, dirty |
| 3 | F | old F5 `clear_dirty` | frame holds version 2 and looks clean |
| 4 | E | eviction V10 sees clean and unpinned, commits | version 2 is lost |

Fix: `clear_dirty` (F4) now runs before the latch release (F5). W cannot take
the write latch before F5. W marks dirty only after it releases the latch
(U0 then U1), so its mark lands after the clear.

**Q-48 (fixed): public flush used a frame with no pin.**

| Order | Thread | Step | State after |
|-------|--------|------|-------------|
| 1 | F | old L1: finds `P` in frame `f`, releases `pt.r` | no pin on `f` |
| 2 | E | evicts `P` from `f` (clean), a miss loads `Q` into `f`, and a writer dirties `Q` | `f` holds `Q`, dirty |
| 3 | F | old L2: `flush_frame(f, P)` tests only `dirty` | `Q`'s bytes go to `disk[P]` |

Fix: L1 now pins under `pt.r`. Eviction sees the pin at V3 or V10 and does
not reuse `f`. The assert at `bpm:856` checks that `f` still holds `P`.

**Q-51 (fixed): eviction blocked on a victim's latch.**

| Order | Thread | Step | State after |
|-------|--------|------|-------------|
| 1 | C | a caller of `get_free_frame` holds a latch `A` (for example a B+tree split holding an ancestor) and reaches V1 to V6 | victim `V` reserved |
| 2 | H | cache hit on `V`'s page, takes the write latch on `V` (H6) | `H` holds `V`'s latch |
| 3 | H | then waits for latch `A` | `H` waits for `C` |
| 4 | C | old V7: `flush_frame` waits for `V`'s read latch | `C` waits for `H`: a cycle |

Fix: V7 is now `try_flush_frame` (F2 is a try-read). On a busy latch the
evictor sets `flushed = false`, abandons `V` at V10 and V11, and retries.
The cycle needs a blocking wait and there is none left on the eviction path.
The comment at `bpm:742-746` gives this schedule. The B+tree side is outside
the model. The shuttle test `shuttle_q51_evict_vs_latch_holder_pct`
(`flush_shuttle`) reaches this cycle without the B+tree: one thread holds the
write latch on page 1 and misses on page 0, so its only victim is page 2's
frame. A second thread write-latches page 2 after the reservation and asks for
page 1. With the old blocking flush shuttle reports a deadlock.

**Q-49, other half (fixed, 2026-12-01): a flush error left the reservation pin.**

| Order | Thread | Step | State after |
|-------|--------|------|-------------|
| 1 | E | V1 to V6: reserves victim `V` (pin 1, out of the replacer) | `V` is `RESERVED` |
| 2 | E | old V7: `write_page` fails, `?` returns `Err` from `evict_page` | pin still 1, `V` mapped, untracked |
| 3 | any | later evictions never see `V`, because the replacer does not hold it | `V` is stuck: no pin owner, never evictable |

Fix: V7 keeps the error in `flush_result`. V10 treats an error like a busy
latch and abandons the victim: V9 unpins, V11a restores the replacer state.
V11b drops `pt` and then returns the error. The victim is still mapped and
dirty, so no write is lost.

**Q-50 (fixed, 2026-12-01): `delete_page` released `pt` before the cleanup.**

| Order | Thread | Step | State after |
|-------|--------|------|-------------|
| 1 | D | old `delete_page`: `pt.remove`, then releases `pt.w` | `P` unmapped, frame `f` still tracked and evictable |
| 2 | E | V1, V2: `evict_for_page` returns `f` (V4 reserves it) | `f` is owned by the evictor |
| 3 | D | `replacer.remove`, then pushes `f` to the free list | `f` is owned twice: in the free list and in the evictor's hands |

Fix: D does every step of the delete under one `pt.w` hold. E needs `pt.w` at
V1, so it sees either the whole delete or none of it. The shuttle test is
`bpm_delete_shuttle` (`tests/it/bpm_delete_shuttle.rs`). The order of steps
matches the old code (`a71ea53^`): `pt.remove`, release of `pt.w`,
`set_page_id(None)`, `clear_dirty`, `replacer.remove`, free-list push. The
table leaves out `set_page_id(None)` and `clear_dirty` because they do not
change the race. I did not replay the schedule.

---

## 8. Open questions for the reviewer

Numbered Q8-n so section 7 and section 5 can refer to them. Q8-4, Q8-5
and Q8-6 are now fixed and stay here as history. Q8-3, Q8-7 (part b) and
Q8-17 were fixed or resolved on 2026-12-01 and also stay as history. No
question in this section is still open because of a code bug.

**Q8-1. `bpm:711` (pin check in phase 1): reachable or dead?**
Under `pt.w`, no hit can pin (they hold `pt.r`). A frame that is in
`evictable` should have `pin == 0`. I found no interleaving that reaches the
`continue` at `bpm:719-720` under the current code. The comment at `bpm:712`
("Cache-hit raced ahead") describes the pre-Q-30 world. It *was* reachable
before Q-35: the old `unpin_page_internal` wrote `set_evictable(true)`
without re-reading the pin (`ef2b579` diff), so a hit could pin between the
unpin and that write and leave `pin > 0` with `evictable` true. After the
Q-35 re-read at `bpm:471` I believe it is unreachable. Is this branch
belt-and-braces? The spec can answer by modeling it and asserting it never
fires. Do you want that assertion?

**Q8-2. Comments that no longer match the code.**
(a) `bpm:377-383` says swap cannot run during a mid-eviction. Since the
flush moved outside `pt.w`, it can (W3). The Q-51 change did not touch this comment. (b) `bpm:757-760` (phase 3 comment)
says the racer "re-tracked it in the replacer, so nothing is lost". The Q-51
change left that sentence in place. The Q-35
comment at `bpm:772-781` says the opposite: the racer's deferred
`set_evictable(true)` never fires, so the evictor must restore it. (c) The
Q-27 issue text says a hit pinned after releasing `pt.r`; the pre-fix code
pinned inside it (section 7.1). Which text should the spec follow? I followed
the code.

**Q8-3. FIXED (Q-50, `a71ea53`, 2026-12-01). `delete_page` was unsafe (W7), and no non-test code calls it.**
The old code released `pt.w` after `pt.remove` while the frame was still
tracked and evictable and not yet on the free list. An evictor could pick it
in that gap. Then `delete_page` pushed the same frame to the free list while
the evictor's caller also owned it: double ownership. Now the unmap
(`bpm:247`), `set_page_id(None)` (`bpm:248`), `clear_dirty` (`bpm:249`), the
replacer remove (`bpm:250`) and the free-list push (`bpm:251`) all run under
one `pt.w` hold, which ends at `bpm:252`. An evictor selects its victim under
`pt.w`, so it cannot see the half-deleted frame. The new lock nesting is
`pt -> free_list`. The code comment says `free_list` is a leaf lock, and I
agree after reading every site (section 4.2). Still a question: should
`delete_page` be in the model? It is not in the task's list, and it is still
left out.

**Q8-4. FIXED (Q-48). `flush_page` and `flush_all_pages` held no pin across
the use of the frame id (W8, W8b).** The old `flush_frame` checked only
`is_dirty`. If the frame was evicted and reloaded with another page between the
lookup and the write, a dirty new owner went into the old page's disk slot.
Now `flush_page` pins under `pt.r` (`bpm:272`), so eviction cannot reuse the
frame. `write_back_if_dirty` asserts that the frame still holds the page
(`bpm:856`). `flush_all_pages` keeps only page ids and re-resolves each one
(`bpm:297-306`). `engine:260` still calls `flush_all_pages` from
`StorageEngine::flush`. The spec can now let flush run concurrently with
fetch and check that no disk slot ever receives another page's bytes.

**Q8-5. FIXED (Q-47). The old `flush_frame` cleared dirty after releasing the
latch (W4).** Another thread could take the write latch, change the page, drop
its guard (`mark_dirty`, `bpm:450`), and unpin. The old clear then erased the
mark and the change was lost on eviction. Now `write_back_if_dirty` clears
the flag at `bpm:872` while its caller holds the latch. The spec still needs
`frame[f].data` as a version tag to check this. One new fact for the spec:
dirty may be true when the bytes are already on disk. A writer marks dirty
after it releases the latch, so a flush can write the new bytes first. The
extra flush is harmless. The invariant to check is that newer bytes than
`disk[p]` imply `dirty`, or a write guard that has released its latch but not
yet marked.

**Q8-6. FIXED (Q-46). The old miss published a stale read after a full
load-modify-evict cycle (W2b).** The old code read the disk at one point and
published at a later point with no lock between. Now the mapping, the pin and
the write latch exist before the read (`bpm:543-590`). Another thread that
wants `P` finds the mapping and waits on the latch. The version byte in
`flush_shuttle` (`flush_shuttle:11-15`) checks for lost writes. The spec still
needs a version tag per page to check "pool copy is never older than disk".
Does the reviewer know whether the reference system has such an invariant?

**Q8-7. Error paths leak frames or pins. Part (a) FIXED (Q-46, half of Q-49).
Part (b) FIXED (Q-49, other half, `0ed291d`, 2026-12-01).**
(a) FIXED. The old `read_page(...)?` after `get_free_frame` returned with the
frame never pushed back to the free list. `dm:97-99` and `dm:171-173` return
`Err(PageNotFound)` for unallocated pages, so fetching a page that does not
exist leaked one frame each time. Now the failed-load path (`bpm:598-612`)
unmaps the page, clears the page id, and frees the frame through
`release_failed_frame`. The test
`failed_read_returns_the_error_and_leaks_no_frame` checks it.
(b) FIXED. The old `try_flush_frame(...)?` in phase 2 returned with the
reservation pin (`bpm:727`) never dropped when `write_page` (`bpm:869`)
failed. The frame stayed mapped, pin 1, untracked: stuck. Now phase 2 keeps
the result in `flush_result` (`bpm:752`). Phase 3 unpins, restores the
replacer state, drops `pt`, and then returns the error (`bpm:802`). The
victim stays mapped and dirty. The retry loop does not try another victim
after an error. Should the model include disk failures? If yes, the model can
check that no pin is ever leaked. Q-49 has two halves. The first is the
frame leak after a failed disk read on a cache miss, part (a), fixed with Q-46
in `f5205a2`. The second is the reservation pin left by a failed flush in
eviction phase 2, part (b), fixed in `0ed291d`.

**Q8-8. Memory ordering.**
Pin and dirty use `Relaxed` (`frame:97`, `106`, `114`, `130`, `136`, `142`). The
spec assumes sequential consistency. The code orders `mark_dirty` before
`unpin` (`bpm:450`, `453`) and the evictor reads `pin` then `dirty`
(`bpm:768`), but with `Relaxed` on both sides nothing forces another thread
to see them in that order on weak hardware. Is x86-only an acceptable
assumption? Does `shuttle` explore weak orderings? I do not know, and I did
not check.

**Q8-9. `new_page` publishes before it holds the latch (W6).**
It zeroes the page under a short latch (`bpm:201`), maps it (`bpm:207`),
and only then takes the guard's latch (`bpm:216`). Another thread that knew
the page id could fetch it in that gap. Today only `new_page`'s caller knows
the fresh id, so this may be unreachable. Also `pt.insert` at `bpm:207` has
no existence check, unlike `bpm:551`. Does the model need other threads to
guess ids? If not, this is documented but unexercised.

**Q8-10. Frame ownership is implicit (section 2, note 3).**
For `HANDOFF` and `STAGED` no field says who owns the frame. For `LOADING` the write latch and the page table entry say it, but only indirectly. For the spec I
propose an auxiliary variable `owner[f]` or a thread-local `owned` set. An
auxiliary variable adds state that the code does not have. Do you accept it?

**Q8-11. Replacer abstraction.**
The model keeps only `tracked` and `evictable`. The victim is any evictable
frame. Is that enough? One concrete risk: `LruReplacer` is built with a
capacity (`lru:46`, default 10000 at `lru:60`). `cache.put` at `lru:74` on a
full cache silently drops an entry, but the code does not remove it from
`evictable`. That would break `evictable ⊆ tracked` if capacity is less than
the number of tracked frames. Production does not construct `LruReplacer`
outside tests (my grep over `crates/` finds only test constructors,
`bpm:1108-1328`), so I could not check what capacity the caller uses.

**Q8-12. The shuttle models cover little of the model's scope.**
Pool size 2, 3 pages (`shuttle:37-38`). `flush_shuttle` has the same sizes
(`flush_shuttle:28-30`). Initial replacer FIFO (`bpm:90`); swap
targets are LRU, FIFO, Clock only (`shuttle:95-97`, `256-257`). No ARC, LRU-K
or 2Q. Workers ignore fetch errors (`shuttle:63`, `177`), so a
`NoFreeFrames` inside a worker is silent. No `delete_page`, or
concurrent `new_page` in `shuttle`. `flush_shuttle` covers `flush_page`,
`flush_all_pages`, and one failed read with two fetchers and a flusher, but
only for pool size 2 and with a read-only fault. Should the spec match that
size, or be broader? A broader spec would explore states the existing models
never reach.

**Q8-13. `frame.reset`, `is_evictable`, `is_empty` (`frame:149-169`) are
unused by the BPM.** Grep of `bpm` shows no call to them (the only `reset`
at `bpm:201` is `Page::reset`). I left them out. Please confirm they are dead.

**Q8-14. `old_page_id == None` on abandon (`bpm:794`) and in phase 2 (`bpm:754`).**
If it were `None`, the abandon path would skip the replacer restore. I could
not make a tracked frame have `page_id None` outside `FAILED`, and a `FAILED`
frame is not tracked as an eviction victim (it is never evictable), so the
branch is probably unreachable. Should the spec assert `old_page_id.is_some()` in phase 1?

**Q8-15. Atomic grouping of the swap (S2).**
I treat `bpm:389-426` as one step, because every pin reader holds `pt` or
`replacer` (section 5.7). If you want a finer model (one step per frame
re-registered), the invariants that hold between frames of a half-finished
swap are not stated anywhere in the code.

**Q8-16. Retry bound.**
`MAX_EVICT_RETRIES = 64` (`bpm:686`). Each retry is one abandon. After 64 the
call returns `NoFreeFrames` even if frames are evictable (`bpm:827`). The
model needs a bound anyway. Should it use 64 or a smaller constant such as 2
for tractable state counts?

**Q8-17. RESOLVED (`ac36af2`, 2026-12-01). The error for a pinned page was
`Error::PageNotPinned` (`bpm:237-238`).**
The name read backwards. `delete_page` now returns `Error::PagePinned`, with
the message "Page N is pinned and cannot be deleted" (`bpm:238`).
