# Buffer pool: mapping from code to state machines

Status: draft for line-by-line review. No TLA+ is written yet.
Code base: commit `7af6fdd` (HEAD of `main` when this was drafted).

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
| Pin | `Frame::pin` (`frame:89-91`), called at `bpm:192`, `474`, `510`, `535`, `643` | The pin count is the safety fence for eviction. Every past bug involved it. |
| Unpin | `unpin_page_internal` (`bpm:418-451`), called from guard drop (`guard:85-91`, `177-183`) | It writes replacer state outside the page-table lock. This is the Q-35 site. |
| Fetch, cache hit | `fetch_page_internal` + `handle_cache_hit` (`bpm:457-488`) | The hot path. It races with eviction. |
| Fetch, cache miss | `handle_cache_miss` (`bpm:490-561`) | Q-30 root cause 2 lived here. |
| Eviction | `get_free_frame` + `evict_page` (`bpm:567-728`) | Q-27, Q-30 root cause 1, Q-35 all live here. |
| Flush | `flush_frame` (`bpm:730-749`), `flush_page` (`bpm:254-263`), `flush_all_pages` (`bpm:266-276`) | Disk write-back. Evict uses it. `engine:260` calls `flush_all_pages`. |
| New page | `new_page` + `fetch_page_write_new` (`bpm:170-207`) | A third way a frame gets a page. |
| Policy swap | `swap_policy` (`bpm:348-411`) | Rewrites the replacer while others use it. Q-27 and Q-30 involved it. |

### Left out

| Left out | Reason |
|----------|--------|
| `delete_page` (`bpm:216-247`) | The task did not list it, and grep over `crates/` finds no caller outside the BPM's own tests. The only other mentions are two comments in `crates/idb-storage/src/engines/btree/iterator.rs` (lines 32 and 124). I record its lock window in section 4 and section 8, because the window looks unsafe. |
| Statistics (`bpm:64`, `stats.rs`) | Only `AtomicU64` counters (`crates/idb-storage/src/buffer/stats.rs` lines 29-44). No BPM control flow reads them. |
| Replacer internals: ordering, ARC ghost lists, 2Q queues, scores | The BPM sees only a *tracked set* and an *evictable set* plus a victim choice. The model keeps those and lets the victim choice be any evictable frame. Policy quality is not a safety property. |
| Warm-swap state transfer (`export_state`, `import_state`, `traits:183-193`) | It changes ranking only. It does not change which frames are tracked or evictable (the BPM re-registers every frame afterwards, `bpm:382-395`). |
| Disk manager internals (`dm`) | Treated as a map from page id to page content with atomic read, write and allocate. Failures are a separate question (section 8, Q8-7). |
| Page bytes | Abstracted to a version tag per page. Real bytes, checksums and page headers do not affect any BPM control decision. |
| Guard idempotence (`dropped` flag, `guard:43`, `135`) | RAII gives exactly one unpin per guard. The model drops each guard once. |
| `checked_read_page`, `checked_write_page` (`bpm:131-140`) | Thin wrappers over the fetch calls. |
| The btree latch-crabbing protocol above the BPM | A user of the BPM. The model uses abstract threads that fetch, hold and drop. Deadlock between user-held latches is the user's concern. |
| Crash recovery, WAL | Separate subsystem (`docs/stability.md`). The BPM has no WAL hook. |
| Memory ordering | The code uses `Ordering::Relaxed` for pin and dirty (`frame:90`, `99`, `107`, `123`, `129`, `135`). The model assumes sequential consistency. See Q8-8. |
| Query methods (`stats`, `pool_size`, `free_frame_count`, `page_count`, `get_pin_count`, `contains_page`, `get_policy_name`, `disk_page_count`; `bpm:283-324`) | Read-only observers. The model reads the variables directly. `free_frame_count` + `page_count` are the two reads the shuttle test uses for "frame conservation" (`shuttle:192-193`). They are two separate lock holds, so they are valid only at rest. |

---

## 2. State variables

One row per variable the spec will have. "Lock" is the lock that must be
held to *change* it. "Read rule" says what a reader needs.

Notation: `f` is a frame id in `0..pool_size`. `p` is a page id.

| Spec variable | Where it lives | Type in code | Lock that protects it | Legal values |
|---|---|---|---|---|
| `pool_size` (constant) | `bpm:67`, set `bpm:92` | `usize` | none (immutable) | `> 0`, asserted at `bpm:80` |
| `page_table` | `bpm:49` | `RwLock<HashMap<PageId, FrameId>>` | `pt` write lock for every change: inserts at `bpm:196`, `552`; removes at `bpm:230`, `719`. Read lock for lookups (`bpm:256`, `268`, `299`, `311`, `318`, `460`). | Partial map from page to frame. Must be injective (no two pages on one frame). At most `pool_size` entries. |
| `free_list` | `bpm:52`, built full at `bpm:83` | `Mutex<Vec<FrameId>>` | `free_list` mutex. Push at `bpm:243`, `547`; pop at `bpm:570`; length read at `bpm:294`. | Set of frames with no duplicates. LIFO order (`bpm:51`) only affects locality, so the model may treat it as a set. |
| `frame[f].page_id` | `frame:31` | `Mutex<Option<PageId>>` (its own tiny lock, `frame:74`, `80`) | The per-frame `page_id` mutex makes each get/set atomic. Written at `bpm:191`, `233`, `509`, `545`, `721`. Read at `bpm:644`. | `None` or `Some(p)`. See section 3 for when it may disagree with `page_table`. |
| `frame[f].pin` | `frame:34` | `AtomicU32` | No lock. One atomic instruction per change. Increments: `bpm:192`, `474`, `510`, `535`, `643`. Decrements: `bpm:425`, `544`, `671`. Underflow is asserted (`frame:100`). | `0 ..`. Unbounded in code; the model needs a constant bound (threads plus 1). |
| `frame[f].dirty` | `frame:37` | `AtomicBool` | No lock. Set at `bpm:422` (via `frame:122-124`). Cleared at `bpm:234`, `546`, `744`. | `true` or `false`. |
| `frame[f].latch` (the data latch) | `frame:28` | `RwLock<Page>` | It is itself the lock. Acquired at `bpm:111` (read), `124`, `190`, `205`, `505` (write), `737` (read). Held by guards (`guard:41`, `133`). | `Free`, `Readers(n >= 1)`, `Writer`. |
| `frame[f].data` | inside `frame:28` | `Page` (4 KiB) | The data latch. Written under write latch (`bpm:190`, `506`, and user code through `PageWriteGuard`). Read under read latch (`bpm:737`). | Abstract: a version tag, such as `(page, version)`. Needed so the spec can say "disk has the latest version". |
| `disk[p]` | behind `bpm:61` | `Mutex<Box<dyn DiskManager>>` | The `disk_manager` mutex. Read `bpm:497`; write `bpm:740`; allocate `bpm:157`; count `bpm:304`. | Map from allocated page to version tag. `allocate_page` returns the next id (`dm:188-192` for the memory backend). |
| `replacer.tracked` | policy-specific. FIFO: `in_queue` (`fifo:24`). LRU: keys of `cache` (`lru:27`, tested at `lru:91`). LRU-K: keys of `history` (`lru_k:178`). 2Q, ARC: keys of `frame_location` (`two_q:185`, `arc:431`). Clock: keys of `frame_to_index` (`clock:40`, `113`). | inside `Mutex<Box<dyn EvictionPolicy>>` at `bpm:56` | The `replacer` mutex. `record_access` adds. `evict`, `remove` delete. | Subset of frames. |
| `replacer.evictable` | FIFO `evictable` (`fifo:27`), LRU `lru:30`, ARC and 2Q `evictable` (`arc:434`, `two_q:188`), LRU-K `lru_k:181`. Clock: per-entry bool plus counter `num_evictable` (`clock:114-122`). | same | the `replacer` mutex | Subset of `tracked` (the Q-35 contract, `traits:136-143`). |
| `replacer.policy` | `bpm:56`, replaced at `bpm:369` and `374` | `Box<dyn EvictionPolicy>` | the `replacer` mutex (and `pt` write, `bpm:357`) | Abstract: not needed except that a swap resets `tracked` and `evictable`. |
| Thread-local: program counter | n/a | n/a | n/a | Position in the steps of section 5. |
| Thread-local: `frame_id`, `old_page_id`, retry counter | `bpm:604-605`, loop `bpm:603` | locals | n/a | `frame_id`: frame owned by this thread (see section 3, HANDOFF). Retry counter `0..64` (`bpm:602`). |
| Thread-local: held guards | `guard:32-44`, `124-136` | `PageReadGuard`, `PageWriteGuard` | n/a | A guard holds one pin and one latch hold on `(frame_id, page_id)`. |
| Stats | `bpm:64` | atomics | none | Left out. |

Not state: `frames` (`bpm:46`) is a fixed `Vec` and is never resized.

Notes on the table:

1. `frame[f].pin` has four kinds of holder, and the code does not tell them
   apart: user guards, an in-flight fetch between `bpm:474` and guard
   creation (`bpm:111`), a loader before publish (`bpm:510`, `bpm:192`), and
   an evictor's reservation (`bpm:643`). The spec may keep only the sum. If
   it also keeps the holder kind, it can state "the reservation pin is never
   leaked" (see Q8-7).
2. `page_table` and `frame[f].page_id` store the same fact twice. They are
   written in different steps, so they can disagree between steps. The spec
   needs both variables to see those gaps.
3. Ownership of an unmapped frame (after `bpm:570` or `bpm:725`, before
   `bpm:552`) is not stored in any field. It exists only as a local variable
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
| `LOADING` (owner fills it, not yet published) | no | no | 1 | no | no | Some(p) | no |
| `PINNED` (resident, in use) | no | yes | >= 1 | yes | no | Some(p) | any |
| `DRAINING` (resident, last pin dropped, replacer not yet told) | no | yes | 0 | yes | no | Some(p) | any |
| `IDLE` (resident, evictable) | no | yes | 0 | yes | yes | Some(p) | any |
| `RESERVED` (an evictor picked it; victim) | no | yes | >= 1 (includes the reservation) | no, or yes if a hit re-tracked it | no | Some(p) | any |
| `DELETING` (only `delete_page`) | no | no | 0 | yes | yes | Some(p), then None | any, then no |

`HANDOFF` and `LOADING` have no field that marks them. A thread holds the
frame id in a local variable and no one else can reach the frame, because it
is neither free, mapped, nor tracked.

Transitions:

| From | Event (function, step id from section 5) | To | Code |
|---|---|---|---|
| `FREE` | pop from free list (`get_free_frame`, M2) | `HANDOFF` | `bpm:569-578` (pop at `570`) |
| `IDLE` | evictor picks victim and reserves it (`evict_page`, V2 + V4) | `RESERVED` | `bpm:613` (leaves replacer), `bpm:643` (pin) |
| `RESERVED` | evictor commits (V12) | `HANDOFF` | `bpm:715-722`, return `bpm:725` |
| `RESERVED` | evictor abandons (V11) | `PINNED` if `pin > 0`; else `IDLE` | `bpm:697-701` |
| `HANDOFF` | miss loads page (M6, M7) | `LOADING` | `bpm:509-510` |
| `HANDOFF` | new page (N3-N5) | `LOADING` | `bpm:190-192` |
| `LOADING` | publish after miss, won (M11) | `PINNED` | `bpm:552-558` |
| `LOADING` | publish after new page (N6, N7) | `PINNED` | `bpm:195-203` |
| `LOADING` | miss lost the race (M10) | `FREE` | `bpm:544-547` (briefly neither loading nor free between `bpm:541` and `547`) |
| `IDLE` | cache hit (H3, H4) | `PINNED` | `bpm:474`, `bpm:483-484` |
| `PINNED` (pin n >= 2) | guard drop (U2) | `PINNED` (pin n-1) | `bpm:425`; `new_pin_count != 0` so `bpm:433` does not fire |
| `PINNED` (pin 1) | guard drop (U2) | `DRAINING` | `bpm:425` |
| `DRAINING` | replacer told (U6), pin still 0 | `IDLE` | `bpm:443`, `449` |
| `DRAINING` | a hit pinned it first (H3), then U6 reads pin > 0 | `PINNED` | `bpm:443`, `449` writes `false` |
| any resident state | policy swap (S5) | same state; `tracked` and `evictable` recomputed from `pin` | `bpm:382-395` |
| `IDLE` or `DRAINING` (pin 0) | `delete_page` (D1-D9) | `DELETING`, then `FREE` | `bpm:217-244` |

The dirty flag is a second, independent machine on top of the frame state:

| From | Event | To | Code |
|---|---|---|---|
| clean | write guard drops (U1) | dirty | `bpm:421-423`, caller `guard:181` always passes `true` |
| dirty | `flush_frame` finishes writing (F5) | clean | `bpm:744` |
| dirty | frame discarded by `delete_page` | clean | `bpm:234` |
| any | lost-race loser frame cleaned (M10) | clean | `bpm:546` |

No code path clears dirty when a frame is loaded. The code relies on the
frame already being clean when it arrives (every route into `HANDOFF` is
through `free_list`, whose pushes clear dirty, or through `evict_page`
commit, which requires `!is_dirty()` at `bpm:672`).

### 3.2 Replacer entry (per frame)

| From | Event | To | Code |
|---|---|---|---|
| untracked | `record_access(f, p)` | tracked, not evictable (new entries start non-evictable; Clock says so explicitly) | `clock:103`; sites `bpm:201`, `383`, `483`, `538`, `555`, `699` |
| tracked | `record_access` again | unchanged evictability | FIFO: `fifo:78` skips if already in queue |
| tracked | `set_evictable(f, true)` | evictable | `bpm:394`, `449`, `700` |
| untracked | `set_evictable(f, true)` | **no change** (the contract) | `traits:136-143`; guards at `fifo:102`, `lru:91`, `lru_k:178`, `two_q:185`, `arc:431`; Clock does nothing for unknown frames (`clock:113`) |
| tracked | `set_evictable(f, false)` | not evictable | `bpm:202`, `394`, `449`, `484`, `539`, `556`, `700` |
| evictable | `evict` / `evict_for_page` | untracked | `bpm:613`; `traits:155` ("removed from the policy's tracking structures") |
| tracked | `remove` | untracked | `bpm:238`, `716` |
| any | `swap_policy` | all untracked, then every mapped frame re-tracked; evictable iff `pin == 0` | `bpm:369`, `374`, `382-395` |

### 3.3 Data latch (per frame)

| From | Event | To | Code |
|---|---|---|---|
| `Free` | read acquire | `Readers(1)` | `bpm:111`, `737` |
| `Readers(n)` | read acquire | `Readers(n+1)` | same |
| `Free` | write acquire | `Writer` | `bpm:124`, `190`, `205`, `505` |
| `Readers`, `Writer` | release | smaller or `Free` | `guard:88`, `180` (guard drop), `bpm:742` (drop after flush write), end of block `bpm:507`, end of statement `bpm:190` |

A guard releases the latch *before* it unpins (`guard:88` then `89`;
`guard:180` then `181`). So "latch held" implies "pinned", but not the other
way round.

### 3.4 Guard (per guard)

`HELD -> DROPPED` once (`guard:86-90`, `178-182`). `HELD` implies: pin
`>= 1` on the frame, and the latch is held in the guard's mode.

### 3.5 Eviction attempt (thread-local machine of `evict_page`)

| From | Event | To | Code |
|---|---|---|---|
| `SELECT` | replacer has no evictable frame | return `Err(NoFreeFrames)` | `bpm:615-622` |
| `SELECT` | victim has `pin > 0` | `SELECT` (retry) | `bpm:627-636` |
| `SELECT` | victim pinned by reservation | `RESERVED` | `bpm:643-651` |
| `RESERVED` | flush victim | `FLUSHED` | `bpm:657-659` |
| `FLUSHED` | after unpin, `pin > 0` or dirty | `SELECT` (abandon, retry) | `bpm:672-703` |
| `FLUSHED` | after unpin, `pin == 0` and clean | `DONE` (commit) | `bpm:705-725` |
| `SELECT` | 64 retries used | return `Err(NoFreeFrames)` | `bpm:602-603`, `727` |

### 3.6 Combinations that are meant to be impossible

Marked **doc** if a comment or contract states it; **inferred** if I derived
it from reading.

| # | Impossible combination | Source |
|---|---|---|
| I1 | `f` free and mapped | inferred |
| I2 | `f` free and (`pin > 0` or tracked or dirty or `page_id` is `Some`) | inferred. The pushes at `bpm:243` and `547` come after `set_page_id(None)`, `clear_dirty`, and (for `243`) `replacer.remove`. For `547`, the loser frame was never tracked. |
| I3 | Two pages map to one frame | inferred. Q-30 root cause 2 produced a version of this. |
| I4 | `f` in `evictable` but not in `tracked` | **doc**: `traits:136-143` |
| I5 | `f` mapped, `pin == 0`, tracked, not evictable, with no thread in `unpin_page_internal` or in an eviction attempt (the Q-35 leak; "stuck") | **doc** in the Q-35 comments at `bpm:675-684` |
| I6 | `pin > 0` and `evictable`, *and* no hit thread currently between `bpm:474` and `484` | inferred. Inside that gap the combination is allowed. See the note below. |
| I7 | `f` tracked but not mapped, except in `DELETING` (the "ghost") | **doc**: `bpm:514-518`. `DELETING` is the exception I found in `delete_page`. |
| I8 | `f` dirty and `page_id == None`; `f` dirty and free | inferred |
| I9 | Two threads own the same unmapped or reserved frame (double ownership) | **doc**: `bpm:638-642` |
| I10 | At rest: `|free| + |mapped| != pool_size` | **doc**: `shuttle:26-27`, `191-201`, `265-276` |
| I11 | `page_table[p] = f` but `frame[f].page_id != Some(p)` | inferred. It holds at every step boundary I checked except `bpm:191-196` and `bpm:509-552` where `page_id` is set first and the map entry comes later (that is the other direction: `page_id` set, not mapped). |

**Note on I6.** `pin` and `evictable` are written at different instants. The
gap is real and is allowed. A hit does `pin` at `bpm:474`, then writes
`evictable = false` at `bpm:484`. Before that, an unpinner may have
written `evictable = true` (`bpm:449`). So `pin > 0 and evictable` exists for
a short time. It is safe only because the hit holds `pt` read across both
lines (`bpm:460`-`466`) and every consumer of `evictable` that checks `pin`
(eviction, `bpm:627`; swap, `bpm:385`) holds `pt` write. Do **not** write
`evictable => pin = 0` as a plain invariant. It will fail.

**Note (inferred, mine).** Every *increment* of a mapped frame's pin count
happens while holding `pt` (read at `bpm:474`, write at `bpm:535`, `643`).
The two increments without `pt` (`bpm:192`, `510`) are on frames no one else
can reach. Decrements need no lock (`bpm:425`, `544`, `671`). This is why
pin reads under `pt` write are stable against increments.

---

## 4. Locks and their order

### 4.1 Every lock

| # | Lock | Declared | Kind | Held across |
|---|------|----------|------|-------------|
| L1 | `pt` (page table) | `bpm:49` | `RwLock` | short critical sections; never across disk I/O |
| L2 | `free_list` | `bpm:52` | `Mutex` | one pop or push |
| L3 | `replacer` | `bpm:56` | `Mutex` | policy calls; never across I/O |
| L4 | `disk_manager` | `bpm:61` | `Mutex` | one disk call (`FileDiskManager::write_page` ends with `sync_all`, `dm:114`) |
| L5 | `frame[f].latch` | `frame:28` | `RwLock` | long: held by user guards for as long as the user keeps the guard |
| L6 | `frame[f].page_id` | `frame:31` | `Mutex` | only inside `page_id()` / `set_page_id()` (`frame:73-81`); a leaf lock |

Also: atomics `pin_count`, `is_dirty` (no lock), and the stats atomics.

`parking_lot` is the production backend; `shuttle` swaps in instrumented
locks (`sync:23-26`, `54-57`, `63-100`). The doc at `bpm:37-43` lists the
lock kinds; it does not list `frame.page_id` or the latch.

### 4.2 Order observed

- Outer to inner: `L5 (user-held) -> L1 -> L3`. `L1 -> L3` appears in hit,
  miss, evict, swap. `L3` is never held while taking `L1`.
- `L2`, `L4`, `L6` are leaves. Nothing is acquired while one is held.
  Exception: `flush_frame` holds the read latch `L5` while taking `L4`
  (`bpm:737` then `739`). So `L5 -> L4` exists.
- `L1` is never held while taking `L5`. Checked sites: `bpm:111`, `124`,
  `190`, `205`, `505`, `737` are all outside `pt`. This matters: a thread
  that already holds a user guard (latch) and then needs `pt` cannot
  deadlock against a thread holding `pt` and waiting for that latch.
- I found no recursive acquisition of `pt` read (the `parking_lot` read
  lock is not safe to take twice if a writer is queued).

### 4.3 Per operation: exact acquire and release sequence

Notation: `A(x)` acquire, `R(x)` release. `W` marks a window: a lock was
released and state read under it is used afterwards.

**Cache hit** (`fetch_page_read` / `fetch_page_write`, `bpm:108-126`, `457-488`)

1. `A(pt.r)` `bpm:460`
2. lookup `bpm:461`; hit
3. pin `bpm:474` (atomic)
4. `A(replacer)` `bpm:482`; `record_access`, `set_evictable(false)`; `R(replacer)` `bpm:485`
5. `R(pt.r)` `bpm:466` (block end; `bpm:464` returns first)
6. **W1**: `frame_id` is used at `bpm:111` / `124` with no lock. Only the pin protects it.
7. `A(latch)` read `bpm:111` or write `bpm:124`. Can block while another guard holds the latch. The thread is pinned while it waits.

**Cache miss** (`bpm:466-469`, `490-561`)

1. `R(pt.r)` `bpm:466`. **W2**: the miss decision is now stale.
2. `A(free_list)` `bpm:569`; pop `bpm:570`; `R(free_list)` `bpm:578`. If empty, go to evict (below).
3. `A(disk)` `bpm:496`; `read_page` `bpm:497`; `R(disk)` `bpm:498`. **W2b**: the page bytes read are used up to `bpm:552` with no lock.
4. `A(latch.w)` `bpm:505`; copy; `R(latch.w)` `bpm:507`.
5. `set_page_id(Some)` `bpm:509` (leaf lock `L6`); pin `bpm:510`.
6. `A(pt.w)` `bpm:523`. Re-check `bpm:524`.
   - **Lost the race**: pin winner `bpm:535`; `A(replacer)` `bpm:537`; track, not evictable; `R(replacer)` `bpm:540`; `R(pt.w)` `bpm:541`. **W10**: loser frame has `pin 1`, `page_id Some`, is unmapped, untracked, not free. Then unpin `bpm:544`, `set_page_id(None)` `bpm:545`, `clear_dirty` `bpm:546`, `A(free_list)` `bpm:547`, push, `R(free_list)`.
   - **Won**: `pt.insert` `bpm:552`; `A(replacer)` `bpm:554`; `record_access`, `set_evictable(false)`; `R(replacer)` `bpm:557`; `R(pt.w)` `bpm:558`.
7. `A(latch)` as in hit step 7 (`bpm:111` or `124`).

**Evict** (`evict_page`, `bpm:582-728`, entered from `bpm:579` or from `bpm:185`)

Loop up to 64 times (`bpm:602-603`):

1. `A(pt.w)` `bpm:610`.
2. `A(replacer)` `bpm:612`; `evict_for_page` `bpm:613`; `R(replacer)` `bpm:625`. If none: return `Err` at `bpm:622` (both released by scope exit).
3. Load `pin` `bpm:627`. If `> 0`: `R(pt.w)` `bpm:635`, retry.
4. Pin (reservation) `bpm:643`; read `page_id` `bpm:644`; `R(pt.w)` `bpm:651`.
5. **W3**: victim frame id and `old_page_id` are used for the flush and for phase 3. Safety rests on the reservation pin and on the page staying mapped.
6. Flush with no BPM lock held: `flush_frame` (below), `bpm:657-659`. An `Err` returns from `evict_page` here (`bpm:658`).
7. `A(pt.w)` `bpm:666`. Unpin `bpm:671`. Load `pin`, then `dirty` `bpm:672`.
   - **Abandon**: if `old_page_id` is `Some`: `A(replacer)` `bpm:698`; `record_access` `bpm:699`; read `pin` `bpm:700`; `set_evictable(pin == 0)` `bpm:700`; `R(replacer)` `bpm:701`. `R(pt.w)` `bpm:702`. Retry.
   - **Commit**: `A(replacer)` `bpm:715`; `remove` `bpm:716`; `R(replacer)` `bpm:717`; `pt.remove` `bpm:719`; `set_page_id(None)` `bpm:721`; `R(pt.w)` `bpm:722`.
8. **W3b**: after return (`bpm:725`) the frame is `HANDOFF`: unmapped, untracked, pin 0, `page_id None`. Nothing but the caller's local variable owns it.

**`flush_frame`** (`bpm:730-749`; no BPM lock and no pin held on entry)

1. Load `dirty` `bpm:733`.
2. `A(latch.r)` `bpm:737`.
3. `A(disk)` `bpm:739`; `write_page` `bpm:740`; `R(disk)` `bpm:741`.
4. `R(latch.r)` `bpm:742`. **W4**: between here and the next line another thread may take the write latch, change the page, drop its guard (which sets dirty, `bpm:422`).
5. `clear_dirty` `bpm:744`.

**Guard drop / unpin** (`guard:85-91`, `177-183`; `bpm:418-451`)

1. `R(latch)` `guard:88` / `180`.
2. Write guard only: `mark_dirty` `bpm:422`.
3. Unpin `bpm:425`. **W5**: `new_pin_count` is a local copy. It is used at `bpm:433`.
4. If `new_pin_count == 0`: `A(replacer)` `bpm:434`; load `pin` `bpm:443`; `set_evictable(pin == 0)` `bpm:449`; `R(replacer)` `bpm:450`.

**New page** (`bpm:170-207`)

1. `A(disk)` `bpm:156`; `allocate_page` `bpm:157`; `R(disk)`.
2. `get_free_frame` `bpm:185` (as in miss step 2 / evict). **W13**: frame is `HANDOFF`.
3. `A(latch.w)` and zero the page `bpm:190`; released at the end of the statement. **W6** starts.
4. `set_page_id(Some)` `bpm:191`; pin `bpm:192`.
5. `A(pt.w)` `bpm:195`; `pt.insert` `bpm:196`; `R(pt.w)` `bpm:197`. No existence check (the miss path has one at `bpm:524`).
6. `A(replacer)` `bpm:200`; track, not evictable; `R(replacer)` `bpm:203`.
7. `A(latch.w)` `bpm:205`. **W6** ends: the page was visible in `pt` from step 5 and the latch was free between steps 3 and 7.

**Policy swap** (`bpm:348-411`)

1. `A(pt.w)` `bpm:357`; snapshot `bpm:358-359`.
2. `A(replacer)` `bpm:361`.
3. Replace the policy `bpm:369` (cold) or `bpm:372-375` (warm).
4. For each mapped frame: `record_access` `bpm:383`; load `pin` (`is_pinned`) `bpm:385`; `set_evictable(!pinned)` `bpm:394`.
5. `R(replacer)` `bpm:398`; `R(pt.w)` `bpm:399`.

No window: the snapshot is used only while `pt.w` is held.

**`delete_page`** (left out of the model; `bpm:216-247`)

1. `A(pt.w)` `bpm:217`; lookup `bpm:219`; pin check `bpm:226`; `pt.remove` `bpm:230`; `R(pt.w)` `bpm:231`.
2. **W7**: the frame is unmapped, pin 0, still `page_id Some`, still tracked and evictable, and not free.
3. `set_page_id(None)` `bpm:233`; `clear_dirty` `bpm:234`; `A(replacer)` `bpm:237`; `remove` `bpm:238`; `R(replacer)`; `A(free_list)` `bpm:242`; push `bpm:243`; `R(free_list)`.

**`flush_page`** (`bpm:254-263`)

1. `A(pt.r)` `bpm:256`; lookup `bpm:257`; `R(pt.r)` `bpm:261`.
2. **W8**: the frame id is used at `bpm:262` with no lock and no pin.
3. `flush_frame` as above.

**`flush_all_pages`** (`bpm:266-276`)

1. `A(pt.r)` `bpm:268`; copy all `(page, frame)` pairs `bpm:269`; `R(pt.r)` `bpm:270`.
2. **W8b**: the whole snapshot is used one entry at a time (`bpm:272-274`) with no lock and no pin. The first `Err` stops the loop (`bpm:273`).

### 4.4 Window summary

| Id | Window | What is used afterwards | What protects it |
|----|--------|-------------------------|------------------|
| W1 | `pt.r` released (`bpm:466`) to latch acquire (`bpm:111`, `124`) | `frame_id` | the pin from `bpm:474` |
| W2 | `pt.r` released (`bpm:466`) to `pt.w` acquired (`bpm:523`) | "page is not mapped" | re-check at `bpm:524` |
| W2b | disk read (`bpm:497`) to publish (`bpm:552`) | the bytes read | **nothing** (see Q8-6) |
| W3 | `pt.w` released (`bpm:651`) to `pt.w` acquired (`bpm:666`) | victim frame, `old_page_id` | reservation pin (`bpm:643`) and page still mapped |
| W3b / W13 | frame returned by `get_free_frame` to first pin (`bpm:510` or `bpm:192`) | the frame as private | convention only; no field |
| W4 | read latch released (`bpm:742`) to `clear_dirty` (`bpm:744`) | "I wrote the page; it is clean now" | **nothing** (see Q8-5) |
| W5 | unpin (`bpm:425`) to replacer lock (`bpm:434`) | `new_pin_count == 0` | pin is re-read inside the lock (`bpm:443`) |
| W6 | `new_page` latch released (`bpm:190`) to re-acquired (`bpm:205`), with the page mapped at `bpm:196` | page was zeroed | **nothing** (see Q8-9) |
| W7 | `delete_page` `pt.w` released (`bpm:231`) to free-list push (`bpm:243`) | "frame is being deleted" | **nothing** (see Q8-3) |
| W8, W8b | `flush_page` / `flush_all_pages` snapshot to `flush_frame` | `(page, frame)` pair | **nothing** (see Q8-4) |
| W10 | `pt.w` released (`bpm:541`) to free-list push (`bpm:547`) | loser frame stays private | frame is untracked and unmapped, so no one can reach it |
| W12 | hit: pin (`bpm:474`) to `set_evictable(false)` (`bpm:484`) | pin > 0 and evictable | `pt.r` held (blocks `pt.w` users) |

---

## 5. Atomic steps

A step is atomic here only when (a) one lock hold covers it, or (b) it is one
atomic instruction. For each step, the justification is given. "Lock hold"
means all the lines inside one acquire-to-release span.

Reading pins and `pt`: `pt` is changed only under `pt.w` (sites listed in
section 2). So a `pt.r` hold sees a fixed `pt`. The pin value is read only
while holding `pt` (read or write) or `replacer` or both (`bpm:313`, `385`,
`443`, `627`, `672`, `690-695` trace, `700`, `226`). So a step that holds `pt.w`
sees no pin *increase* from a hit or a loader, but may see decreases.

### 5.1 Cache hit

| Step | Code | Atomic because | Notes |
|------|------|----------------|-------|
| H1 | `A(pt.r)` `bpm:460` | one lock operation | |
| H2 | lookup `bpm:461` | `pt.r` hold | miss: go to M0 |
| H3 | `pin` `bpm:474` | one atomic instruction (`frame:90`) | other pt readers can run between H2 and H3 |
| H4 | `record_access` + `set_evictable(false)` `bpm:482-485` | `replacer` hold | policy calls run as one step |
| H5 | `R(pt.r)` `bpm:466` | one lock operation | |
| H6 | latch acquire `bpm:111` / `124` | the latch itself | may block; pin is held while waiting (W1) |

H1 to H5 all sit inside one `pt.r` hold. Relative to anything that takes
`pt.w` (evict phase 1 and 3, miss publish, swap, delete, new page) they act
as one block. They are *not* one step relative to unpin (no `pt`) or other
hits (also `pt.r`).

### 5.2 Cache miss

| Step | Code | Atomic because |
|------|------|----------------|
| M0 | miss decision `bpm:466-469` | local control flow, stale (W2) |
| M2 | pop free frame `bpm:569-578` | `free_list` hold |
| M3 | evict (V steps), only if M2 found none, `bpm:579` | see 5.3 |
| M4 | `read_page` `bpm:496-498` | `disk` hold. `Err` returns at `bpm:497` with the frame still owned (Q8-7). |
| M5 | copy bytes into the frame `bpm:504-507` | write-latch hold |
| M6 | `set_page_id(Some)` `bpm:509` | `page_id` mutex |
| M7 | pin `bpm:510` | one atomic instruction |
| M8 | `A(pt.w)` `bpm:523` | one lock operation |
| M9 | re-check `bpm:524` | `pt.w` hold |
| M10a | pin winner `bpm:535` | one atomic instruction, under `pt.w` |
| M10b | track winner, not evictable `bpm:537-540` | `replacer` hold |
| M10c | `R(pt.w)` `bpm:541` | one lock operation |
| M10d | unpin loser `bpm:544` | one atomic instruction |
| M10e | `set_page_id(None)` `bpm:545` | `page_id` mutex |
| M10f | `clear_dirty` `bpm:546` | one atomic instruction |
| M10g | push to free list `bpm:547` | `free_list` hold |
| M11a | `pt.insert` `bpm:552` | `pt.w` hold |
| M11b | track, not evictable `bpm:554-557` | `replacer` hold |
| M11c | `R(pt.w)` `bpm:558` | one lock operation |

M10d to M10g are four separate steps (W10). The frame is private and
unreachable, so the order among them cannot be observed. The spec may merge
them into one step with this reason. Keep them separate if the reviewer wants
the code order shown.

### 5.3 Evict (`evict_page`)

| Step | Code | Atomic because |
|------|------|----------------|
| V1 | `A(pt.w)` `bpm:610` | one lock operation |
| V2 | `evict_for_page` `bpm:612-625` | `replacer` hold. Result: `Some(f)` (removed from `tracked` and `evictable`) or `None`. |
| V3 | load `pin` `bpm:627`; if `> 0`, `R(pt.w)` and retry `bpm:635-636` | one atomic load under `pt.w` |
| V4 | pin (reservation) `bpm:643` | one atomic instruction under `pt.w` |
| V5 | read `page_id` `bpm:644` | `page_id` mutex (and `pt.w`) |
| V6 | `R(pt.w)` `bpm:651` | one lock operation |
| V7 | flush: steps F1 to F5 | see 5.4. `Err` returns here (`bpm:658`). |
| V8 | `A(pt.w)` `bpm:666` | one lock operation |
| V9 | unpin (drop reservation) `bpm:671` | one atomic instruction |
| V10 | test `pin > 0 \|\| dirty` `bpm:672` | two atomic loads (`pin` first, then `dirty`) under `pt.w`. Treat as one step because `pin` cannot increase under `pt.w`, and every dirtying (`bpm:422`) comes before its unpin (`bpm:425`). Weak-memory caveat in Q8-8. |
| V11a | abandon: `record_access`, read `pin`, `set_evictable(pin == 0)` `bpm:697-701` | `replacer` hold (the pin read is inside the hold, per the Q-35 rule) |
| V11b | abandon: `R(pt.w)` `bpm:702`; retry | one lock operation |
| V12a | commit: `replacer.remove(f)` `bpm:715-717` | `replacer` hold |
| V12b | commit: `pt.remove(old_page)` `bpm:719` | `pt.w` hold |
| V12c | commit: `set_page_id(None)` `bpm:721` | `page_id` mutex |
| V12d | commit: `R(pt.w)` `bpm:722`; return frame | one lock operation |

V11a and V12a-c each run under `pt.w`, so relative to every actor that needs
`pt` they are one block. They are *not* one step relative to unpin, which
needs only `replacer`.

### 5.4 `flush_frame`

| Step | Code | Atomic because |
|------|------|----------------|
| F1 | load `dirty` `bpm:733` | one atomic load |
| F2 | `A(latch.r)` `bpm:737` | the latch |
| F3 | `write_page` `bpm:739-741` | `disk` hold, inside F2's read-latch hold |
| F4 | `R(latch.r)` `bpm:742` | the latch |
| F5 | `clear_dirty` `bpm:744` | one atomic instruction |

F1 and F5 are separate from F2-F4: the dirty flag is not under the latch
(W4). If F3 returns `Err`, the code leaves at `bpm:740` with the latch held
until scope exit and without `clear_dirty`.

### 5.5 Guard drop (unpin)

| Step | Code | Atomic because |
|------|------|----------------|
| U0 | release latch `guard:88` / `180` | the latch |
| U1 | `mark_dirty` (write guards) `bpm:421-423` | one atomic store |
| U2 | unpin `bpm:425` | one atomic instruction; returns the new count |
| U3 | test `new_pin_count == 0` `bpm:433` | local |
| U4 | `A(replacer)`, read `pin`, `set_evictable(pin == 0)`, `R(replacer)` `bpm:434-450` | `replacer` hold. Keep the pin read inside this step. |

U1 comes before U2 by code order (`bpm:422` then `425`), so a reader that
sees the new pin count after U2 also sees `dirty` in an SC execution.

### 5.6 New page

| Step | Code | Atomic because |
|------|------|----------------|
| N1 | `allocate_page` `bpm:156-157` | `disk` hold |
| N2 | `get_free_frame` `bpm:185` | M2 + V steps |
| N3 | zero the page `bpm:190` | write-latch hold (one statement) |
| N4 | `set_page_id(Some)` `bpm:191` | `page_id` mutex |
| N5 | pin `bpm:192` | one atomic instruction |
| N6 | `pt.insert` `bpm:195-197` | `pt.w` hold |
| N7 | track, not evictable `bpm:200-203` | `replacer` hold |
| N8 | latch acquire `bpm:205` | the latch |

### 5.7 Policy swap

| Step | Code | Atomic because |
|------|------|----------------|
| S1 | `A(pt.w)` + snapshot `bpm:357-359` | `pt.w` hold |
| S2 | replace policy and re-register all mapped frames `bpm:361-398` | `replacer` hold (one hold from `bpm:361` to `398`) |
| S3 | `R(pt.w)` `bpm:399` | one lock operation |

S2 is atomic relative to every other `replacer` user. It reads pins at
`bpm:385` while other threads may be *decrementing* pins without a lock
(U2). That decrement can land mid-S2. It is harmless: the decrementer next
needs `replacer` (U4), so its write comes after S2. And every other pin
reader needs `pt` or `replacer`. So S2 can be one step in the model.

### 5.8 Left out of section 5

`delete_page`, `flush_page`, `flush_all_pages` appear in section 4 with their
windows. I give the steps for `flush_page` and `flush_all_pages` because
flush is in scope:

| Step | Code | Atomic because |
|------|------|----------------|
| L1 | `pt.r` lookup `bpm:255-261` | `pt.r` hold |
| L2 | `flush_frame` (F1-F5) `bpm:262` | no lock or pin held across (W8) |

For `flush_all_pages`: LA1 snapshot `bpm:267-270` (`pt.r` hold), then one
L2 per pair `bpm:272-274`.

---

## 6. Candidate invariants found in the code

Label: **from the code.** These are quotes of existing assertions and
documented rules. The approved invariants will come from a reference system
later, not from this list.

### 6.1 Runtime assertions in the component (complete list)

I searched `bpm:1-750` and `frame:1-170` for `assert`, `expect`, `panic`.

- `bpm:80`: `assert!(pool_size > 0, "pool_size must be > 0");`
- `frame:100`: `assert!(old > 0, "pin count underflow");`
- `guard:101`, `193`, `202`: `.expect("... used after drop_guard()")`.

That is all. In particular, no code asserts "free frame is unmapped",
"mapped frame has the page id the map says", or "frame is not already owned".

### 6.2 Documented rules and contracts

1. `traits:136-143`: "`set_evictable(_, true)` for a frame this policy does
   not currently track (never `record_access`ed, or removed by
   `evict`/`remove`) MUST be a no-op." This is `evictable ⊆ tracked`.
   Guards: `fifo:102`, `lru:91`, `lru_k:178`, `two_q:185`, `arc:431`; Clock is
   per-entry (`clock:113`).
2. `traits:133-134`: "Pinned frames (pin_count > 0) must never be evicted."
3. `traits:155`: the chosen victim "is removed from the policy's tracking
   structures".
4. `bpm:435-442` (Q-35 rule): "derive evictability from a pin-count read taken
   INSIDE the replacer lock. Every evictability writer serializes on this
   lock; whichever write lands last must reflect the freshest pin state".
   Also applied at `bpm:685-689` and `bpm:700`.
5. `bpm:588-594` (Q-27): the pin check under `pt.write` "sees the final
   value", because `handle_cache_hit` holds `pt.read` for its entirety.
6. `bpm:595-601` (Q-30): "a dirty victim must be flushed to disk *before* it
   leaves the page table."
7. `bpm:638-642`: the reservation pin "makes the frame un-reusable: a
   concurrent evictor's pin check sees our pin and abandons, so the frame
   can't be double-owned".
8. `bpm:512-518`: without the re-check at publish, the loser "becomes a
   'ghost' frame (holds the page, mapped nowhere but still evictable)".
9. `bpm:520-522`: "Lock order matches evict_page / swap_policy /
   delete_page: page_table outer, replacer inner."
10. `bpm:710-713`: after a read-only hit during the flush, "remove it again so
    no other evictor can select it while handle_cache_miss reloads it".
11. `bpm:211-212`: "The page must not be pinned" (delete).
12. `frame:30`: `page_id` is "Which page is currently loaded, or None if
    frame is empty."
13. `bpm:51`: the free list holds "free frame IDs".
14. `bpm:42`: "`frames`: No lock — fixed size, each Frame has internal locks."

### 6.3 Invariants the existing tests check

- `shuttle:26-27`: "every fetch of page P returns P's own marker (never
  another page's), and at rest every frame is either free or mapped (no
  ghost)."
- `shuttle:191-201` and `265-276`: `free_frame_count() + page_count() ==
  POOL_SIZE` at rest.
- `shuttle:65-70`: held page bytes 0 and 4095 equal the seeded marker.
- Not checked by that model: byte 2048, which the workers write (`shuttle:71`).
  So the model cannot see a lost update of worker data (Q8-6).

---

## 7. Past bugs as interleavings

Step ids are from section 5. "Pre-fix" step lists describe the code before
the fix, read from git diffs. I mark every place where the history does not
let me reconstruct an exact order.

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

Fix lines: `bpm:610` (`pt.w` taken before `evict_for_page`) and `bpm:627`
(pin check under `pt.w`).

**Layer (b): swap re-registers a frame an evictor already took.**

Pre-fix `swap_policy` (diff of `483c838`): snapshot under `pt.r`, released
before locking the replacer; then `set_evictable(frame, !is_pinned)`.

| Order | Thread | Step | State after |
|-------|--------|------|-------------|
| 1 | E1 | `evict_for_page` returns `F` (pre-fix: no pin yet) | `F` untracked, mapped, pin 0 |
| 2 | S | snapshot includes `F`; re-register: `record_access`, `set_evictable(true)` since pin is 0 | `F` tracked and evictable |
| 3 | E2 | `evict_for_page` returns `F` again | two evictors own `F` |

State reached: I9. Fix: `bpm:357` (hold `pt.w` for the whole swap). This
interleaving is the one the issue text describes ("between `evict_for_page` ...
and `pt.remove`"). I could confirm the pre-fix swap code from the diff; the
exact order of E1's lines against S is as the issue states and I did not
find a replay of it.

**Staleness warning.** The Q-27 comment at `bpm:349-355` says swap "cannot
run while a victim is mid-eviction (between evict_for_page and pt.remove)".
After the Q-30 fix that is no longer true. `evict_page` releases `pt.w`
between `bpm:651` and `bpm:666`, so swap can run in that window (W3). The
reservation pin (`bpm:643`) now provides the protection: swap sees
`pin > 0` and writes `evictable = false` (`bpm:385`, `394`). See Q8-2.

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

Fix lines: reservation pin `bpm:643`; flush while mapped `bpm:657-659`;
unmap only after the flush `bpm:719`. The history says a first cut without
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

Fix lines: re-check under `pt.w` at `bpm:523-550`. The shuttle model that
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
nothing is pinned. Fix: `bpm:697-701`. The pre-fix `abandon` block is in the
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
the lock at `bpm:700`, and in `unpin_page_internal` at `bpm:443`.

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

---

## 8. Open questions for the reviewer

Numbered Q8-n so section 7 and section 5 can refer to them.

**Q8-1. `bpm:627` (pin check in phase 1): reachable or dead?**
Under `pt.w`, no hit can pin (they hold `pt.r`). A frame that is in
`evictable` should have `pin == 0`. I found no interleaving that reaches the
`continue` at `bpm:635-636` under the current code. The comment at `bpm:628`
("Cache-hit raced ahead") describes the pre-Q-30 world. It *was* reachable
before Q-35: the old `unpin_page_internal` wrote `set_evictable(true)`
without re-reading the pin (`ef2b579` diff), so a hit could pin between the
unpin and that write and leave `pin > 0` with `evictable` true. After the
Q-35 re-read at `bpm:443` I believe it is unreachable. Is this branch
belt-and-braces? The spec can answer by modeling it and asserting it never
fires. Do you want that assertion?

**Q8-2. Comments that no longer match the code.**
(a) `bpm:349-355` says swap cannot run during a mid-eviction. Since the
flush moved outside `pt.w`, it can (W3). (b) `bpm:661-664` (phase 3 comment)
says the racer "re-tracked it in the replacer, so nothing is lost". The Q-35
comment at `bpm:675-684` says the opposite: the racer's deferred
`set_evictable(true)` never fires, so the evictor must restore it. (c) The
Q-27 issue text says a hit pinned after releasing `pt.r`; the pre-fix code
pinned inside it (section 7.1). Which text should the spec follow? I followed
the code.

**Q8-3. `delete_page` looks unsafe (W7), and no non-test code calls it.**
`bpm:231` releases `pt.w` while the frame is still tracked and evictable and
not yet on the free list. An evictor can pick it between `bpm:231` and
`bpm:238`. Then `delete_page` pushes the same frame to the free list
(`bpm:243`) while the evictor's caller also owns it: double ownership. Should
`delete_page` be in the model? It is not in the task's list. If it stays out,
should the code carry a `NOTE:`?

**Q8-4. `flush_page` and `flush_all_pages` hold no pin and no lock across
the use of the frame id (W8, W8b).** If the frame is evicted and reloaded
with another page between the lookup and `flush_frame`, `flush_frame`
(`bpm:730-749`) checks only `is_dirty`. It never checks that `frame.page_id`
still equals the `page_id` argument. A dirty new owner would be written into
the old page's disk slot. `engine:260` calls `flush_all_pages` from
`StorageEngine::flush`. Do callers guarantee no concurrent fetches? I could
not tell from the code. In the model, should flush be allowed to run
concurrently with fetch? The model will show whether this is a bug.

**Q8-5. `flush_frame` clears dirty after releasing the latch (W4).**
Between `bpm:742` and `bpm:744` another thread can take the write latch,
change the page, drop its guard (`mark_dirty`, `bpm:422`), and unpin. Then
`bpm:744` clears the flag. The new bytes are in the frame but the frame
looks clean, and an evictor's `pin > 0 || dirty` test (`bpm:672`) passes.
The change is lost on eviction. The window is small. Is it real? The spec
should find out. It needs `frame[f].data` as a version tag for this.

**Q8-6. Stale read published after a full load-modify-evict cycle (W2b).**
`handle_cache_miss` reads the disk at `bpm:497`, then publishes at `bpm:552`
if no entry for `P` exists at `bpm:524`. If, between those two lines,
another thread loads `P`, modifies it and gets it evicted and flushed, then
`P` is absent from `pt` again and the first thread publishes the older bytes.
A later flush of that frame can overwrite the newer disk bytes. I did not
see a lock or version check that prevents this. The shuttle invariants
(`shuttle:65-70`, `206-217`) check only bytes 0 and 4095 and would not see a
lost write to byte 2048 (`shuttle:71`). The spec needs a version tag per
page to check "pool copy is never older than disk". Does the reviewer know
whether the reference system has such an invariant?

**Q8-7. Error paths leak frames or pins.**
(a) `bpm:497`: `read_page(...)?` after `get_free_frame` succeeded. The frame
is `HANDOFF`; the early return never pushes it back to the free list. `dm:97-99`
and `dm:171-173` return `Err(PageNotFound)` for unallocated pages, so
fetching a page that does not exist leaks one frame each time.
(b) `bpm:658`: `flush_frame(...)?` in phase 2 returns with the reservation
pin (`bpm:643`) never dropped. The frame stays mapped, pin 1, untracked: stuck.
Should the model include disk failures? If yes, both leaks become checkable.
If no, they must be recorded outside the model.

**Q8-8. Memory ordering.**
Pin and dirty use `Relaxed` (`frame:90`, `99`, `107`, `123`, `129`, `135`). The
spec assumes sequential consistency. The code orders `mark_dirty` before
`unpin` (`bpm:422`, `425`) and the evictor reads `pin` then `dirty`
(`bpm:672`), but with `Relaxed` on both sides nothing forces another thread
to see them in that order on weak hardware. Is x86-only an acceptable
assumption? Does `shuttle` explore weak orderings? I do not know, and I did
not check.

**Q8-9. `new_page` publishes before it holds the latch (W6).**
It zeroes the page under a short latch (`bpm:190`), maps it (`bpm:196`),
and only then takes the guard's latch (`bpm:205`). Another thread that knew
the page id could fetch it in that gap. Today only `new_page`'s caller knows
the fresh id, so this may be unreachable. Also `pt.insert` at `bpm:196` has
no existence check, unlike `bpm:524`. Does the model need other threads to
guess ids? If not, this is documented but unexercised.

**Q8-10. Frame ownership is implicit (section 2, note 3).**
For `HANDOFF` and `LOADING` no field says who owns the frame. For the spec I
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
`bpm:975-1190`), so I could not check what capacity the caller uses.

**Q8-12. The shuttle models cover little of the model's scope.**
Pool size 2, 3 pages (`shuttle:37-38`). Initial replacer FIFO (`bpm:89`); swap
targets are LRU, FIFO, Clock only (`shuttle:95-97`, `256-257`). No ARC, LRU-K
or 2Q. Workers ignore fetch errors (`shuttle:63`, `177`), so a
`NoFreeFrames` inside a worker is silent. No `delete_page`, `flush_page`,
`flush_all_pages`, or concurrent `new_page`. Should the spec match that
size, or be broader? A broader spec would explore states the existing models
never reach.

**Q8-13. `frame.reset`, `is_evictable`, `is_empty` (`frame:142-162`) are
unused by the BPM.** Grep of `bpm` shows no call to them (the only `reset`
at `bpm:190` is `Page::reset`). I left them out. Please confirm they are dead.

**Q8-14. `old_page_id == None` on abandon (`bpm:697`).**
If it were `None`, the abandon path would skip the replacer restore. I could
not make a tracked frame have `page_id None`, so the branch is probably
unreachable. Should the spec assert `old_page_id.is_some()` in phase 1?

**Q8-15. Atomic grouping of the swap (S2).**
I treat `bpm:361-398` as one step, because every pin reader holds `pt` or
`replacer` (section 5.7). If you want a finer model (one step per frame
re-registered), the invariants that hold between frames of a half-finished
swap are not stated anywhere in the code.

**Q8-16. Retry bound.**
`MAX_EVICT_RETRIES = 64` (`bpm:602`). Each retry is one abandon. After 64 the
call returns `NoFreeFrames` even if frames are evictable (`bpm:727`). The
model needs a bound anyway. Should it use 64 or a smaller constant such as 2
for tractable state counts?

**Q8-17. `Error::PageNotPinned` returned when the page *is* pinned
(`bpm:226-227`).**
The name reads backwards. This is outside scope, noted so it is not
misread.
