# Design: version cleanup

Status: draft, updated with the owner decisions of 2026-12-17. The owner
chose level 1 ("see how it goes and then level 2 if needed or at a later
date"). Level 1 is the design below. Level 2 is kept in "Later, if needed",
with the one measured condition that reopens it. The section "Owner
decisions" lists the decisions. A short open list at the end holds the
questions those decisions created.

Timing. The build starts after the first valid DOOMbench score. Tracker
task 274 does not block that score.

## Goal

The DOOMbench frame must not get slower as updates pile up. Today the
frame CPU time grows with the number of dead row versions:

| State of the database | Frame CPU |
|---|---|
| Clean | 7.2 s |
| After 1000 update pairs | 15.0 s |
| After 3000 update pairs | 29.5 s |

These numbers come from the owner. The slope is about 7.3 to 7.8 s per
1000 pairs, close to linear. The target for this design is a frame after
3000 update pairs that costs about the same as the clean frame, with the
writer still running. This is an estimate from the slope. Step 1 measures
it.

Terms. A version is one stored copy of a row at one write time. A dead
version is a version that no snapshot can read. A snapshot is the point in
time a transaction reads at, its read timestamp (`read_ts`). Cleanup, also
called garbage collection or GC, deletes dead versions. A watermark is the
oldest snapshot still in use. An update pair is the benchmark step that
updates one set of rows twice.

## The seam

This design touches two seams. The first changes. The second does not.

- `StorageEngine` (`crates/idb-core/src/storage/engine/mod.rs`). The
  engines (B+Tree, LSM) store opaque bytes. The cleanup itself uses only
  `scan`, `delete` and `get`. But the owner decided to add a seek
  operation to the scan iterator now (see section 6). `ScanIterator` is
  today a marker trait with a blanket implementation for any matching
  iterator (`engine/mod.rs:76-79`). A seek method ends the blanket
  implementation. Every scan iterator type must then implement it. Six
  files mention `Box<dyn ScanIterator` (`engine/mod.rs`, both engine
  files, `src/database.rs`, `txn/engine.rs`, `txn/mvcc.rs`). This is a
  seam change. It has its own build steps and its own conformance tests.
- `IsolationPolicy` (`crates/idb-txn/src/txn/isolation/mod.rs`). Policies
  decide which version a reader sees. Two exist: snapshot isolation (SI)
  and read committed (RC). A third, serializable snapshot isolation (SSI),
  is named as future work in the same file (`isolation/mod.rs:6`, `:81`).
  It does not exist in code. This design does not change the trait. The
  owner decided that no `gc_horizon` hook is added now.

The MVCC key layout does not change (level 1). MVCC means multi-version
concurrency control: readers and writers do not block each other because
each write adds a version.

## How it works today

Facts below were checked against the code at `main` on this branch.

Key layout. One engine key per version:
`key_len:u32_be || user_key || (u64::MAX - write_ts):u64_be`
(`crates/idb-txn/src/txn/mvcc.rs:1-16`, encoder at `mvcc.rs:47`). All
versions of one user key sit next to each other, newest first. The suffix
has fixed width, so no other user key can sort between two versions of one
key. The write timestamp is drawn at the moment of the write, under the
key lock (`mvcc.rs:19-31`, `engine.rs:149-168`). The commit timestamp is
drawn later from the same oracle, so it is larger.

The cleanup, `Database::gc` (`src/database.rs:429`):

- It takes the minimum `begin_ts` of the active transactions. If none is
  active it uses the oracle peek (`database.rs:432-436`).
- It copies the committed map, the aborted set and the known-not-committed
  set (`database.rs:438-441`), then calls `gc_collect`
  (`crates/idb-txn/src/txn/gc.rs:72`).
- `gc_collect` reads the whole engine into one `Vec` (`gc.rs:82`). Table
  rows, indexes and the catalog all sit in that engine. It walks each key
  newest first. It keeps every version with write timestamp at or above the
  watermark, and the newest committed version below it. It deletes the
  rest, one `engine.delete` per version, after the scan (`gc.rs:105-162`).
- Then `gc` scans the whole engine a second time to find aborted
  transaction ids with no versions left (`database.rs:462-481`). A `NOTE`
  there already says to fold this into the first pass.
- Nothing calls `gc` automatically. Only tests call it
  (`tests/it/gc_test.rs`, `tests/stress/soak_test.rs:168`,
  `tests/stress/concurrency_stress_test.rs:280`, and two others).
- The deletes are not written to the WAL.

The read side:

- A point read, `mvcc_get` (`mvcc.rs:220`), scans the versions of one key
  from the newest and stops at the first visible one.
- A range scan, `MvccScan` (`mvcc.rs:358`, `next` at `mvcc.rs:464`), walks
  every version in the range. For each version it decodes the key. Until a
  visible version is found for a key, it also decodes the value and runs
  the visibility check. After the visible version it still reads and
  decodes the key of every older version, then skips it
  (`mvcc.rs:490-492`: `if self.found_visible_for_current { continue; }`; the key decode is at `mvcc.rs:476-483`).
  So a scan costs one step per stored version, not one per live row. This
  matches the measured linear growth.

## Three bugs in the current cleanup

The research notes listed two suspected bugs. Reading the code confirmed
both and found a third. None has a failing test yet. Each is a defect to
fix first, because an automatic trigger (this design) makes them live.
Today only manual calls and tests reach them.

Bug 1: the version is judged by write time, not commit time.
`gc_collect` compares the write timestamp in the key with the watermark
(`gc.rs:105-108`). A reader sees a version only if its commit timestamp is
at or before the reader's `read_ts` (`mvcc.rs:184-212`). The commit
timestamp is larger than the write timestamp.

Example: a writer writes v1 at ts 10. A reader begins at ts 15. The
writer commits at ts 20. The watermark is 15. v1 has write ts 10, below
15, and the writer is in the committed map, so `gc_collect` keeps v1 as
the "newest committed version below the watermark" and deletes the older
v0. The reader cannot see v1 (commit 20 is above 15) and v0 is gone. The
row disappears for that reader. `assign_commit_ts` puts the writer in the
committed map before the log fsync (`mod.rs:545-554`), so the window is
real.

Bug 2: the peek is read after the active list. When no transaction is
active, `gc` reads the active list first and the oracle peek second
(`database.rs:432-436`). A transaction that begins between the two reads
gets a `begin_ts` below the peek value. The watermark passes its snapshot.
The oracle peek returns the next timestamp to be assigned
(`mod.rs:109-111`), so reading it first fixes this.

Bug 3 (new): reads outside a transaction are not registered. A `SELECT`
outside `BEGIN` runs on a handle bound to `TxnId::AUTO_COMMIT`
(`src/session.rs:334`, `:13-14`). So do `Database::get` and
`Database::scan` (`database.rs:257-259`, `:309`). Under SI, such a read
takes `read_ts` from the oracle peek (`isolation/si.rs:22-30`) and never
enters the active set (`TransactionManager::begin` is the only insert,
`mod.rs:337-351`). A scan that runs for seconds is invisible to `gc`. The
iterator streams lazily and keeps its `read_ts` for its whole life
(`engine.rs:223-260`). If `gc` runs in the middle, it can delete the
version that the scan still needs. The DOOMbench readers run outside a
transaction if the driver does not send `BEGIN`. This was not checked, see
"Not verified".

Another fact that shapes the design: cleanup deletes bypass the WAL.
After a crash, redo can put an old version back. That is harmless while
the newer version is also replayed. It is not harmless if the newer
version was a tombstone that cleanup removed. The tombstone rule below
covers this.

## What other databases do

Our layout, one engine key per version with the timestamp in the key,
newest first, is the layout of the key-value-store family: CockroachDB,
TiKV and YugabyteDB. So this family is the model. HyPer and DuckDB keep
the newest version in place and old versions in memory undo chains. That
is level 2, discussed later.

Each fact is marked CONFIRMED with a source, PARTLY, or NOT CONFIRMED.

### TiKV and TiDB

- A safe point is computed as "the current time minus GC life time".
  Obsolete data is removed only where all snapshots after the safe point
  stay intact. CONFIRMED.
  https://docs.pingcap.com/tidb/stable/garbage-collection-overview/
- The default GC life time is 10 minutes. CONFIRMED (same page).
- The safe point does not pass the `start_ts` of running transactions, so
  a long transaction keeps its snapshot. CONFIRMED (same page).
- One TiDB node is the GC leader. It sends the safe point to PD. TiKV
  detects the change and runs GC on every region leader on its node.
  CONFIRMED (same page).
- Since v5.0, GC runs inside the RocksDB compaction filter by default, in
  place of a separate scan worker. The older mode walks each region and
  scans old versions. PARTLY: stated by a search summary of PingCAP docs
  and community posts. I did not read the primary page.
  https://docs.pingcap.com/tidb/dev/garbage-collection-configuration/
- The `gc_worker` module by name, and the exact compaction-filter code:
  NOT CONFIRMED.
- Scans. TiKV cannot know which versions of a key exist, so it cannot jump
  to one version. It uses a seek, and a design proposal says it tried a
  few `next` calls before falling back to a seek (the "near seek").
  PARTLY: from a search summary of
  https://github.com/tikv/rfcs/pull/95 . The constant name `SEEK_BOUND`
  and the step count: NOT CONFIRMED.
- With many old versions, the scanner steps through each one with `next`
  before it reaches the next user key. PARTLY:
  https://ask.pingcap.com/t/analysis-of-whether-the-cause-of-query-performance-degradation-in-tidb-due-to-excessive-historical-versions-is-correct/5643
  (search summary).

### CockroachDB

- Old values are removed when a newer value has a timestamp older than the
  GC period, set by the `gc.ttlseconds` zone variable. CONFIRMED.
  https://docs.cockroachlabs.com/docs/stable/architecture/storage-layer
- Protected timestamps stop GC for data that backups and changefeeds
  need. GC "can only run on MVCC values which are not covered by a
  protected timestamp". CONFIRMED (same page).
- A shorter TTL lowers query cost, because "the SQL layer has to scan over
  previous MVCC values to find the current value of a row". CONFIRMED
  (same page).
- Reads below the GC threshold of a replica are refused. An MVCC GC queue
  processes each replica. PARTLY: search summary of
  https://www.cockroachlabs.com/blog/protected-timestamps-for-less-garbage/
  and the v23.2 operational FAQ. I did not read them in full.
- Default of `gc.ttlseconds`. NOT CONFIRMED. Sources conflict: 25 hours
  (older, from the blog) and 4 hours (newer).
- The watermark is wall clock minus TTL, not the oldest reader. This
  follows from the pages above (reads below the threshold are refused).
  PARTLY.
- How the scanner skips old versions (step with `next` or seek to the next
  key). NOT CONFIRMED. I did not find the source of
  `pkg/storage/pebble_mvcc_scanner.go`. An old CockroachDB iterator has a
  `NextKey` call, distinct from `Next` (next version), which shows the
  engine supports both moves. PARTLY (archived v1.1.9 file, search
  summary only).
- Whether the leaseholder alone runs GC. NOT CONFIRMED.

### YugabyteDB and DocDB

- MVCC uses hybrid timestamps that are part of the encoded key.
  CONFIRMED. https://docs.yugabyte.com/preview/architecture/docdb/performance/
  (the page also says expired values are cleaned by "customized compaction
  hooks").
- During compaction, a key-value pair that was overwritten or deleted and
  is no longer needed for history retention is skipped, not copied. The
  history retention default is 15 minutes
  (`timestamp_history_retention_interval_sec`). PARTLY: search summary of
  a Yugabyte blog and a community article.
  https://www.yugabyte.com/blog/maximize-database-performance-full-compactions/
- A full compaction starts on its own when most reads in a tablet go to
  skipping tombstones and obsolete keys. PARTLY: search summary of
  https://github.com/yugabyte/yugabyte-db/pull/17667
- How `history_cutoff` is computed, and how reads skip old versions:
  NOT CONFIRMED.

### The Steam paper and HyPer

"Scalable Garbage Collection for In-Memory MVCC Systems", Bottcher, Leis,
Neumann, Kemper, PVLDB 13(2), pages 128-141, DOI 10.14778/3364324.3364328.
https://db.cit.tum.de/~boettcher/p128-boettcher.pdf . The facts below were
read in the paper by the earlier research pass. CONFIRMED.

- HyPer cleans at commit, driven by a watermark. Each thread cleans its
  own obsolete versions during normal work.
- With one global minimum, a long query stops the minimum from advancing.
  Chains grow and the long query slows down (the paper calls this a
  vicious cycle).
- Steam prunes in between: when a chain grows on an update, it drops
  versions that no active transaction needs. The chain length is bounded
  by the number of active transactions.
- Hekaton cleans only the versions that scans pass over.

DuckDB runs cleanup at the end of every commit and rollback, in the
committing thread, with the minimum start time of the active transactions
as the bound. CONFIRMED in part, from a summary of
https://raw.githubusercontent.com/duckdb/duckdb/main/src/transaction/duck_transaction_manager.cpp
(not the raw text).

### What the family teaches

1. The unit of cleanup is the version below a time bound, found by a scan
   of a key range, never a whole-database copy.
2. TiKV and YugabyteDB do the work during compaction, which is an LSM
   feature. CockroachDB runs a queue. None of the three has a B+Tree
   story. We have two engines, so the work must live above the engine
   trait.
3. All three use a time-based bound (now minus a life time) and refuse
   reads older than it, or hold the bound back (TiKV). We have readers that
   run for seconds and writers that run all the time. A "keep one version
   per active snapshot" rule fits us better than a life time. It needs a
   registry of live snapshots, which the family does not need.
4. Scans in the family have two moves, step and seek. We use only steps.

## Design of level 1

### 1. A registry of live snapshots

New in `TransactionManager`: a multiset of live `read_ts` values, a
`BTreeMap<Timestamp, usize>` behind one mutex. `begin` inserts the
`begin_ts`. `commit` and `abort` remove it. A statement outside a
transaction (`AUTO_COMMIT`) gets a guard: a small value that inserts
`read_ts` when the statement makes its snapshot and removes it on drop.
The scan iterator owns the guard, so the entry lives as long as the
streaming scan. Point reads hold it for the call.

The registry must give the sorted set of live snapshot timestamps, not
only the minimum, because the interval rule (section 2) needs every one.
New method: `horizon() -> Horizon`, where `Horizon` holds the peek value
and the live `read_ts` values in ascending order, without duplicates.
Because the map is already ordered, the copy is one pass over at most a
few dozen entries, under the mutex.

The timestamp is drawn while the registry mutex is held, as `begin`
already does with the active mutex (`mod.rs:337-351`). `horizon()` reads
the peek first, then locks the registry. Then this holds: any snapshot with
a timestamp below the sampled peek is already in the registry when cleanup
locks it, and any snapshot drawn later has a timestamp at or above the peek.
This fixes bug 3 (every read registers) and bug 2 (one fixed order).

Read committed. Each read takes a fresh `read_ts` (`read_committed.rs:21-31`),
never below the `begin_ts`. The owner decided: an RC transaction is
registered for its whole life, by its `begin_ts`. This is correct and a
little too careful, because an idle RC transaction pins old versions. The
measurement plan reports versions pinned by RC transactions, so the cost is
visible.

### 2. The prune rule: the interval rule, by commit time (fixes bug 1)

The owner decided: the interval rule from the start. The simple rule
(keep every version above the oldest snapshot) is not built first.

For one user key, take its versions newest first. Classify each writer at
one instant: under the active mutex, with the committed map, the aborted set
and the recovered uncommitted set read while it is held. A writer moves
between these sets only under the active mutex (`assign_commit_ts`,
`commit`, `abort`), so each writer is in exactly one state:

- Committed: the writer is in the committed map with commit timestamp `c`.
  A committing writer is in the map and still active; the map decides.
- Running: the writer is in the active set. Keep. It is neither "newer"
  nor "older" for the rule below, so the committed version below it is
  kept while it runs (that version is the visible one again if the writer
  aborts).
- Known not committed: in the aborted set or the recovered uncommitted
  set. Delete at any time, because no snapshot can ever see it.
- Committed by the pre-checkpoint heuristic: in none of these sets, and
  the version is at or below `checkpoint_ts`. Such a writer finished and a
  checkpoint dropped its map entry, so it committed at or before the
  checkpoint. Use `c = write_ts` (`mvcc.rs:199-205`). A writer in none of
  these sets with a later version is not expected; it is kept.

The gate review of step 3 found that the first build applied the heuristic
before it looked at the active set. A read committed writer that began
before a checkpoint, wrote a key after another client committed it, and
was still running, was then judged committed at its write time. The rule
removed the committed version below it, and when the writer aborted the
key's value was lost. The same heuristic in `mvcc::is_visible` let every
reader see such a writer's uncommitted version (a dirty read, under both
isolation levels). Both are fixed: the prune checks the active set first,
and `known_not_committed`, which readers pass to `is_visible`, now includes
the running writers. Readers read it before the committed map. Test:
`gc_keeps_committed_version_below_running_writer_after_checkpoint`; the
path 4 proptest now runs checkpoints while transactions are open.

The heuristic holds only if no unfinished writer reaches it after a restart.
Q-123 and Q-73 broke that. Recovery reads the log from the last checkpoint,
so a writer whose records all precede the checkpoint was in no recovered
set. A writer still open at the checkpoint, and a writer that aborted
before or after it, were then judged committed after a crash. As built, the
checkpoint record lists every writer that is not known to have committed:
the running writers, the aborted writers, and the writers left unresolved
by an earlier crash (`Database::checkpoint`). Recovery keeps the listed
writers and every aborted writer in the recovered uncommitted set, unless a
Commit record follows the checkpoint (`recovery::recover`). A recovered
writer is never forgotten, so the set survives the next checkpoint and the
next reopen. A commit cannot fall between the list and the record
(`Database::commit_record_gate`), and a `gc` cannot forget an aborted
writer between the flush and the list (`checkpoint_gate`). Test: the
writer-state matrix in `tests/it/recovery_writer_state_test.rs`.

`gc` runs one at a time (`Database::gc_gate`). A `gc` forgets an aborted
writer after it removed the writer's versions. A concurrent `gc` that had
scanned such a version before the removal would find the writer in no set,
and the heuristic would judge it committed.

A checkpoint that changes under a reader is covered as well. A checkpoint
sets `checkpoint_ts` before it drops map entries, and it drops only entries
below every live snapshot. A reader reads the committed map before
`checkpoint_ts` (a scan clones the map first; a point read holds the map's
read lock, which blocks the drop). So a reader that lacks an entry also has
the newer `checkpoint_ts`, and judges that version committed at its write
time, as the prune does; both place it below every live snapshot.

For committed versions, order by `c`. Within one key this order equals the
key order, because the writer holds the key lock from write to commit
(`mvcc.rs:19-31`). Let `c_newer` be the commit timestamp of the next newer
committed version of the same key (infinity for the newest). Let `S` be the
sorted live snapshot set from the registry, and `peek` the oracle peek that
`horizon()` sampled first. A committed version V with commit `c_V` is
needed if and only if one of these holds:

- V is the newest committed version, or `c_newer >= peek` (a reader that
  takes its snapshot later may need it);
- some `s` in `S` has `c_V <= s <= c_newer`: V may be the version that `s`
  reads.

Delete V if it is not needed. This keeps one version per running snapshot,
plus the newest. It is the interval rule of the Steam paper, adapted to
commit timestamps (paper facts above). The check for one V is one binary
search in `S` for the first `s >= c_V`, then a compare with `c_newer`.

Both bounds are closed, and the peek clause is needed. The reason is a
timestamp shared by a reader and a commit. A statement snapshot (a read
outside a transaction, or a read committed read) is the oracle peek. It
does not consume the timestamp, so a later commit can draw exactly that
value. The reader sees that commit only if the commit reached the committed
map before the reader read the map. So a snapshot `s` reads either the
version with `c == s`, or the newest version with `c < s`. Every commit
with `c < s` is in the reader's map, because the commit draws `c` and
publishes it under the active mutex, and the snapshot is drawn under the
same mutex. The version with `c == s` has `c_V == s <= c_newer`. The newest
version with `c < s` has `c_newer >= s`. Both are inside the closed
interval. With a half-open interval `c_V <= s < c_newer`, the version below
a commit at exactly `s` is deleted while `s` may still read it. A snapshot
drawn after the horizon has `s >= peek`, so the same argument gives
`c_newer >= peek`: the peek clause. A version whose writer is not yet in
the committed map is kept and skipped by the rule; if it commits later,
that only raised the `c_newer` of the version below it, which keeps more.
The full proof is the doc comment of `prune_key` in `gc.rs`. The
deterministic test `gc_keeps_version_below_commit_at_snapshot` and the
shuttle model `gc_interval_shuttle.rs` fail when either bound is made open
or the peek clause is removed.

Cost per prune. Let v be the versions of the key and s the live
snapshots. One prune is one range scan of v entries, v binary searches of
O(log s), and d deletes (d is at most v minus the kept ones). Taking the
horizon is one mutex lock and a copy of s numbers, once per commit, not
once per key. With s about 5 and v about 7, the searches cost tens of
nanoseconds in total. The scan and the deletes dominate (assumed: about 1
us for the seek plus 0.1 to 0.2 us per step, plus one engine delete per
dead version, a few us each on the B+Tree). These are assumptions. Step 3
measures them. The rule is no slower than the simple one in big-O terms
and needs the sorted set, which the registry gives.

Tombstones. A tombstone that is needed by a snapshot stays. A tombstone
that is the newest committed version and below every snapshot is removable,
but only after all older versions of the key are gone, and only if its
write timestamp is at or below the last checkpoint (`checkpoint_ts`). The
owner decided: cleanup deletes are not written to the WAL, and this is
the rule that makes that safe. Redo replays only records after the last
checkpoint, so it cannot put an older version back behind a tombstone that
predates the checkpoint. Delete order inside one key: oldest first,
tombstone last. The crash sweep must prove this (see verification and
step 5). Until step 5 is green, tombstones are never removed. This includes
the tombstones of aborted writers: they are invisible, but step 3 keeps
them, so such a writer stays in the aborted set until step 5. Value
versions of aborted writers are removed.

Pruned committed-map entries. `prune_committed_below` drops entries at or
below a bound computed in `Database::checkpoint`. Their versions then use
`c = write_ts`. This is safe only if the bound is below every live
snapshot, so that every snapshot classifies the version the same way. The
old bound was `min(checkpoint_ts, oldest active read_ts)`. It read only the
active transactions, so it ignored statement snapshots, and a running
statement could lose its version. The test
`gc_after_checkpoint_keeps_statement_snapshot_version` failed on `main`.
Step 3 changed the bound to `min(checkpoint_ts, low-water mark - 1)`, with
the low-water mark taken from the registry (`horizon()`). It is one below
the oldest snapshot because a commit can draw exactly a statement
snapshot's timestamp (see the rule above). The test now passes, and
`gc_prunes_versions_whose_entries_a_checkpoint_dropped` checks that such
versions are still pruned.

### 3. Per-key prune function

New function in `crates/idb-txn/src/txn/gc.rs`:
`prune_key(engine, user_key, horizon, view) -> Result<PruneStats>`. It
scans `encode_mvcc_key_start(user_key)..=encode_mvcc_key_end(user_key)`
(the same shape as `mvcc_get`, `mvcc.rs:220-226`), applies the rule,
collects the dead keys, and deletes them, oldest first. Cost is one range
scan of one key plus the deletes. Memory is the chain of one key.

`view` borrows the committed map under its read lock (`committed_txns_read`,
`mod.rs:462`), not a clone. As built, the prune takes the read lock once
per key, after the scan of the key and before its deletes, for the lookups
of that key only. The clone of the
whole committed map on every `gc` call (`database.rs:438`) goes away.

`gc_collect` becomes a loop over keys that calls `prune_key`. So there is
one rule, not two. The whole-database `Vec` goes away. The second engine
scan for aborted ids folds in: the loop sees every remaining version of an
aborted writer, so it can collect the ids that still have versions.

Safety of concurrent prunes. A version that is dead stays dead: later
snapshots only get larger timestamps. A concurrent writer only adds a
newer version, which makes the rule keep more, not less. A writer that
commits after the committed map was read looks "still running", so its
version is kept. `assign_commit_ts` draws the timestamp and inserts into
the map under the active mutex (`mod.rs:545-554`), the same mutex that
snapshot registration uses, so no snapshot can slip between them. Two
pruners of one key may delete the same version twice. The B+Tree delete of
a missing key returns `Ok` (`btree/engine.rs:216-232`). The LSM delete
writes a tombstone even if the key is gone (`lsm/engine.rs:98-110`). So a
double delete costs one extra LSM tombstone. The duplicate is rare (two
pruners must reach the same key at the same time) and is accepted. NOTE: the
measurement plan counts duplicate deletes.

### 4. Trigger

Two triggers, one rule.

A. The committing transaction prunes the keys it wrote. The owner decided:
the commit thread does it, after the fsync, bounded. This is what
HyPer and DuckDB do (confirmed above for both). Today
`TxnEngine::put` and `delete` write the version (`engine.rs:149-218`) and
the transaction does not remember the key. The lock manager has
`held_by(txn)` (`lock_manager.rs:303`) but it returns bytes only, with no
engine name, and with Q-57 candidate A the index entries live in other
engines. So the transaction records its own write set: pairs of
(engine id, user key), added in `put` and `delete`. The write set has a
fixed bound (proposed 1024 keys, see the open list). Beyond it, the rest is left to the
sweep. In `Database::commit_txn` (`database.rs:538`), after
`txn_mgr.commit` removes the transaction from the registry, the committing
thread prunes the write set. The log fsync is already done, so group
commit is not slowed (`database.rs:545-553`). The committing transaction no
longer holds its own old snapshot back. Read-only transactions have an
empty write set and pay nothing. The abort path prunes the aborted
versions the same way.

B. A background sweep for keys nobody writes again. It walks the keyspace
in small steps from a saved cursor: take N keys (proposed 256, see the
open list), prune each,
save the cursor, sleep. After the last key it wraps. To step to the next
user key, seek past all versions of the current one, with the scan
iterator seek of section 6 (target: `encode_mvcc_key_end(user_key)` plus
one byte). The fixed 8-byte suffix makes this exact. The sweep runs in one
thread owned by `Database`, stopped in `Drop`. The owner decided: one
background thread, in bounded steps. A shuttle model for it is required
(see verification). It also covers versions left by aborted writers and
versions whose commit-time prune was skipped by the write set bound.

Compared with a timer that calls the current `gc` (see "Rejected"): a
timer does work proportional to the whole database, once per tick. A
commit-time prune does work proportional to what the transaction wrote,
and keeps each hot chain short at once. The sweep is the safety net, and
its cost is bounded by N keys per tick.

Estimate of the steady state. Assume one update pair is one transaction,
the writer does 8 to 20 transactions per second, and the oldest reader is
up to 4 s old (from the research notes, not measured). Under the interval
rule, the chain is at most the number of live snapshots plus one, about 5
with 4 readers and 1 writer. (The simple rule would keep 32 to 80 pairs per
hot row, which is why it is not built.) With the measured slope of 7.3 to
7.8 s per 1000 pairs, 5 pairs add about 0.04 s. So the frame should cost
about 7.2 to 7.3 s in steady state, against 15.0 and 29.5 s. This is an
estimate. It is checked in the measurement plan.

### 5. Long readers

Our readers run for seconds. With a plain minimum, one slow reader holds
back every version written after it began, and the chain grows (the
"vicious cycle" of the Steam paper). With the interval rule, the slow
reader keeps exactly one version per key (the one at its `read_ts`), and the
versions between it and the newer snapshots are removed.

What the interval rule needs from the transaction manager:

- the registry of section 1, with `horizon()` returning the sorted set;
- every statement registers a snapshot (bug 3), or its versions can vanish;
- the commit timestamp of each version (already in the committed map);
- a cheap copy of the registry: one mutex, a list of at most a few dozen
  numbers, taken once per commit. If it shows up in the profile, replace
  it by a per-thread slot array and a scan of the slots, as Steam does
  (paper section 4.2). Not in the first build.

### 6. The read side: a seek on the scan iterator

The owner decided: the seek is added now, as a seek operation on the scan
iterator of the `StorageEngine` trait, in both engines. Scans use it to
skip the old versions of a key after the visible one. It is no longer
conditional and it is not the last step.

The operation. `ScanIterator` gains
`fn seek(&mut self, key: &[u8]) -> Result<()>`. After the call, the next
item is the first entry at or after `key`, inside the original range. The
target must be at or after the current position. A backward target is a
programming error and asserts. A target past the range end ends the
iterator. The blanket implementation goes away. Each engine implements
the method on its own iterator type. Wrapper iterators (`MvccScan`, the
collected `Vec` iterator in `Database::scan`, `database.rs:305-319`)
forward or implement it.

How scans use it. Two moves exist:

- Skip older versions: after the visible version of a key, seek to the
  first key after all versions of this user key (the same target as the
  sweep).
- Skip newer dead versions: when the first version of a key has a write
  timestamp above the snapshot, seek to `(user_key, read_ts)`. Versions
  with a write timestamp above `read_ts` have a commit timestamp above it
  too, so they are invisible. This holds only for transactions without
  their own writes, because own writes are always visible
  (`mvcc.rs:193-195`).

Step versus seek. A seek is not always cheaper than a step. Back-of-envelope
cost: a step costs one key decode with a `Vec` allocation, about 100 to 200
ns (assumed). A B+Tree seek from the current leaf is a binary search in the
page if the target is in it, or a descent of 3 to 4 pages, about 0.5 to 1
us (assumed). The seek wins from about 5 skipped versions. An LSM seek moves
every source iterator (memtable, up to 4 level-0 files, one file per other
level): about 12 sources at 1 to 2 us each, so 10 to 25 us (assumed), and the
seek wins only past about 50 to 100 skipped versions. The rule is therefore
"step up to N times, then seek", the near-seek idea that a TiKV design
proposal describes (PARTLY confirmed above). N is per engine and comes from
measurement: step 7 sweeps N and records the crossover. If a seek is cheap
enough on both engines, N is 0 and the rule is "always seek". The N value
is a named constant with the measurement beside it. The existing
`MvccScan` creates a fresh scan for each length bucket (`mvcc.rs:399-445`),
which is a coarser seek. It stays.

Expected gain. With cleanup in place the chains stay near 5 versions, so
the gain of the read side is about 4 steps per hot key. It is larger when a
long reader pins many versions, and it protects scans in the time between
cleanups. The measurement (with and without seek, same cleanup) gives the
number.

### 7. How it stays behind the traits

- `StorageEngine`: cleanup uses `scan`, `delete` and `get`. The seek is
  one new method on `ScanIterator`, implemented by both engines. The
  conformance matrix (`for_each_engine!`) runs the prune contract and the
  seek contract on both. Engines still do not know about MVCC.
- `IsolationPolicy`: the rule needs the committed map, the checkpoint
  timestamp and the sorted snapshot list. None is policy specific. SI and
  RC use the same rule. An RC read takes a fresh timestamp, above its
  registered `begin_ts`. The `begin_ts` alone is not enough under the
  interval rule: the rule keeps only the version that each registered
  snapshot reads, so an unregistered fresh read could lose its version.
  So each RC read registers its own snapshot for the life of the
  statement, with the same guard as a read outside a transaction
  (`TxnEngine::read_view`). The RC transaction also stays registered by its
  `begin_ts` for its whole life (owner decision 8). The test
  `gc_keeps_version_below_commit_at_snapshot` (read committed, inside a
  transaction) fails without the per-statement registration.
- SSI (future). The SI write check scans all versions of the key and
  rejects if any committed version has `c > begin_ts` (`si.rs:55-69`).
  Pruning keeps the newest version, so if any removed version had
  `c > begin_ts`, the newest also has it. The check gives the same answer.
  SSI needs more: it must keep read and write sets of committed
  transactions until every overlapping transaction ends. That is state in
  the transaction manager, not versions. If SSI needs older versions than
  the oldest snapshot, the horizon must be lowered. The owner decided: no
  `gc_horizon` hook on `IsolationPolicy` now. The horizon is one function of
  the manager (`horizon()`), so the hook can be added when SSI exists. Not
  verified, because SSI is not built.

### 8. Index entries

Q-57 candidate A stores index entries as versioned rows too (from the
owner, the tracker is not in the repository). Then each index engine has
the same key layout and the same dead versions, and the same rule applies.
`docs/plan-versioned-indexes.md` section 3.4 (lines 109-117) already says:
run `gc_collect` per index engine with the same watermark. Two
consequences:

- the write set holds (engine id, user key), so commit-time prune reaches
  index engines;
- the sweep needs the list of index engines. That is the provider hook
  described in section 3.4 of that document.

The first build covers the one engine that exists. Index engines follow
when Q-57 is decided.

### 9. Limits

Every loop has a fixed bound, per `CLAUDE.md`: the write set (1024 keys),
the sweep step (256 keys per tick), the versions per key in one prune (a
chain longer than 100000 versions is an assertion failure, not a loop),
the registry size (the existing 65536 active transaction bound, plus a
bound on statement guards), and the steps before a seek (the constant N).

## Verification

The eight paths in `CLAUDE.md`. Each bug gets a test that fails on `main`
first. I cannot run tests in this draft, so "fails first" is a promise for
step 2: the task records the red run before the fix.

1. Conformance. Two contracts over `for_each_engine!`.
   - `prune_contract`: build a key with a known history, hold a set of
     snapshots, prune, and assert that every snapshot reads the same value
     as before, that the version count is at most the snapshot count plus
     one, and that a second prune removes nothing. The bound holds when the
     snapshots are transactions, whose timestamps no commit can share. A
     statement snapshot whose timestamp equals a commit timestamp keeps two
     versions (both candidates of the closed interval), so in general the
     bound is the snapshot count plus one, plus one for each such snapshot.
     The contract test (`gc_prune_test.rs`) holds transaction snapshots.
   - `seek_contract` (new, step 6): over random sorted data, a seek to any
     target at or after the position yields the same items as a fresh scan
     from that target; a seek past the range end ends the iterator; a seek
     to the current position changes nothing; a seek to a key inside the
     range bounds never leaves the bounds. A failure names the engine.
2. Equivalence. One seeded workload with cleanup off, cleanup at commit,
   cleanup plus sweep, and with seek on and off, on both engines, under SI
   and RC. Every statement answer must be equal (`assert_all_equal`).
3. Golden pins. The sqllogictest corpus and EXPLAIN pins must not change.
   Neither cleanup nor seek changes plans, so any diff is a bug.
4. Property tests. An op stream over `workload::Vec<Op>` with begin,
   commit, abort, put, delete, a read at a random held snapshot, a scan
   with random seeks, and a prune at random points. The oracle is a model
   with the full history. Every held snapshot must read what the model
   says, with and without seek. The three bugs have named regression tests
   as well:
   - bug 1: writer writes v1, reader begins, writer commits, prune, reader
     reads v0 (today the row vanishes);
   - bug 2: a transaction begins between the active-list read and the peek
     (needs a hook or the shuttle test);
   - bug 3: an auto-commit scan is started, partly read, rows are updated
     twice, prune runs, the scan finishes and must return the old rows.
5. Crash sweep. Crash at every WAL position during a workload with commit
   prune on. Recover and check the oracle. Cases: a tombstone removed after
   a checkpoint, a tombstone that must stay because it is above the
   checkpoint, and a crash between the deletes of one key. This path proves
   the tombstone rule and the claim that redo may replay old versions
   harmlessly. It is the evidence for the decision not to log cleanup
   deletes. If a case fails, the decision is reopened.
6. shuttle. The registry mutex and the sweep thread are new
   synchronization, so a shuttle model is required. Model 1: three threads,
   one registers a snapshot, one commits, one computes `horizon()` and
   prunes. The invariant: a registered snapshot never loses a version it
   can read. This also covers bug 2 by schedule. Model 2: the sweep thread
   against a writer and a reader on the same key, with the stop flag.
7. Fuzzing. No new decode surface. Existing targets run unchanged. The seek
   target is a byte string the engine already compares, so it adds no new
   format. If the B+Tree seek decodes pages in a new way, add the fuzz
   target of the page decoder to the run.
8. Isolation checking. The Hermitage matrix per policy with commit-time
   prune and seek on, and an Elle history run (`scripts/elle_check.sh`)
   with both on. A lost version shows up as an anomaly in the history.

`cargo-mutants` is the meter. Run it on the whole `gc.rs` module after step
3, on the registry module after step 2, and on the seek code of each engine
and on `MvccScan` after step 6 and 7. Report killed over total.

## Measurement plan

Harness: the DOOMbench frame, same machine, quiet, interleaved repeats
(3 passes each). Control: `main`, and for the seek, the same build with the
seek switched off.

- Frame CPU on a clean database, and after 1000 and 3000 update pairs,
  with the writer running. Today: 7.2 s, 15.0 s, 29.5 s. The level 2
  condition reads the ratio of the 3000-pair frame to the clean frame.
- Commit latency of the writer, p50 and p99. Target: no change beyond
  noise. The prune runs after the fsync, so group commit should not move.
- Versions per hot key after the run, and in total (engine key count from
  `engine.status()`). Also the versions pinned by RC transactions.
- Prune cost per commit: keys pruned, versions deleted, time for the scan,
  the binary searches and the deletes (the cost named in section 2). The
  sweep cost per tick. The count of duplicate deletes.
- Seek: steps and seeks per scan, and the step-versus-seek crossover per
  engine, from a micro-benchmark over a key with 1, 2, 4, 8, 16, 64 and 256
  dead versions. This fixes N.
- Candidates compared with the same harness: (a) interval rule with commit
  prune; (b) (a) plus the sweep; (c) (b) plus seek, with N swept; (d) a
  timer calling today's `gc` (the rejected control, to show what it costs).
  The simple minimum-snapshot rule is measured once as a reference, in the
  prune micro-benchmark only, to show what the interval rule buys. If two
  candidates cannot be told apart by a number, take the simpler one.

## Measured in step 3

Harness: `benches/gc_version_cleanup.rs`, parts 3 and 4. The machine was
not quiet, so the numbers are rough (3 passes, medians).

- Peak heap growth of `gc` on the 3000-pair database: B+Tree 1089 KiB on
  `main`, 195 KiB after step 3. LSM 1461 KiB on `main`, 1325 KiB after
  step 3. On the LSM the engine's own range scan collects its whole range,
  so `gc` no longer copies the database but the engine still does.
- Cost of one `prune_key`, 200 keys of 7 versions with 5 live snapshots:
  B+Tree about 8 us to scan the key, about 1.6 us to classify and search,
  and about 16 to 24 us per delete. LSM about 190 us per key, because the
  LSM range scan collects its range. These are far above the assumptions
  in section 2 (about 1 us per seek plus 0.1 to 0.2 us per step).
- The simple minimum-snapshot rule, measured once as the reference, keeps
  all 7 versions of such a key (all 64 of a 64-version key). The interval
  rule keeps 6 (one per snapshot plus the newest).

The owner decided (2026-12-18) that the LSM scan becomes lazy before step
4, so that a commit-time prune of one key does not pay for a collected
range.

## Measured in step 4

Harness: `benches/gc_version_cleanup.rs`, part 1, with the commit-time
prune off (the code path of `main`) and on, interleaved pass by pass. The
machine was shared and not quiet, and the WAL sits on tmpfs, so the fsync is
nearly free. The numbers are rough (3 passes, medians).

| Engine | Prune | Versions per hot key at 3000 pairs | Hot scan at 3000 pairs | Commit p50 | Commit p99 |
|---|---|---|---|---|---|
| B+Tree | off | 1501 | 1.53 ms | 3.7 us | 14.5 us |
| B+Tree | on | 1 | 0.05 ms | 7.8 us | 16.2 us |
| LSM | off | 1501 | 2.12 ms | 3.6 us | 9.4 us |
| LSM | on | 1 | 1.34 ms | 132 us | 218 us |

- B+Tree: the hot scan after 3000 pairs is about 30 times faster, close to
  the clean figure (0.009 ms for 4 rows). The prune adds about 4 us to the
  commit p50; the p99 moves within noise.
- LSM: the chain stays at one version, but an LSM delete writes an engine
  tombstone, and the tombstones stay until compaction. Each prune's range
  scan of the key and the hot scan step over them. So the hot scan gains
  less (2.1 to 1.3 ms), and the commit cost grows with the history: p50
  about 40 us at 1000 pairs and 132 us at 3000. This is the risk named in
  "Risks" (LSM tombstones add reads until compaction). It is not a step 4
  fix; it needs compaction to drop the tombstones, or the seek of steps 6
  and 7. By owner decision 111 the prune stays off in the server for LSM
  presets until then, and step 4's Done-when is amended for it ("Plan in
  steps", item 4).
- With the prune on, a later `gc` removes nothing (0 versions on both
  engines).

As built (DB-78):

- The commit-time prune is a switch, `Database::set_commit_prune`, off by
  default in the library (owner decision 110; with it on by default, `gc`
  finds less to remove, and existing tests assert exact `gc` counts). The
  server, `idb-pgserver`, turns it on for B+Tree presets and leaves it off
  for LSM presets (`open_server_database`, owner decision 111). The suites
  of step 4 (Hermitage, the isolation contract, the Elle generators, the
  path 4 proptest) run with it on.
- A prune that fails after its commit or abort is durable does not fail the
  call (owner decision 112). The failure is counted in
  `GcStatus::commit_prune_failures`, with the first error's text in
  `commit_prune_first_error`, and the keys are left for `gc`. Test:
  `gc_commit_prune_fault_test.rs`, through `Database` and `Session`.
- The write set holds user keys only, not (engine id, user key): every
  transaction handle of a `Database` wraps its one engine. The engine id
  comes with the index engines (Q-57).
- `gc_gate` is a shared/exclusive lock, not a mutex. Every prune (the pass
  of `gc`, and the commit-time prune) holds it shared from its scan of a key
  to its judgment of the writers; the forget of aborted writers in `gc`
  holds it exclusive. Without the shared hold in the commit-time prune, the
  shuttle model `gc_commit_prune_shuttle.rs` finds a schedule where a
  forgotten aborted writer is judged committed and a reader's version is
  removed.
- The abort path prunes the aborted versions, but does not forget the
  writer; only `gc` forgets.

## Measured in step 5

As built (DB-82):

- A tombstone is removed only if its write timestamp is below the last
  checkpoint (`write_ts < checkpoint_ts`), no live snapshot needs it, and
  every older version of its key is removed in the same prune. Deletes run
  oldest first, tombstone last. Aborted tombstones follow the same
  checkpoint condition (owner decision 120).
- The bound is `<`, not the "at or below" of section 2. `checkpoint_ts` is
  the oracle peek, the next timestamp to be drawn, so a write at exactly
  that value is after the checkpoint. There is a NOTE at the site
  (`gc::prune_key`).
- `Database::flush` now takes `checkpoint_gate` exclusive, and every prune
  takes it with `try_read`. A prune that cannot get it removes no
  tombstones in that run. So no engine flush falls between the deletes of
  one prune, and the engine image after a crash holds a prefix of the
  delete order (Q-88 class).
- Tests:
  - Path 1: `gc_tombstone_contract` (5 histories × every set of held
    snapshots × with and without a checkpoint).
  - Path 1: `gc_removes_aborted_tombstone_below_checkpoint`.
  - Path 4: the full-history model in `gc_snapshot_test.rs` now counts
    tombstones, runs checkpoints, and is stateful (a removal is decided at
    the time of each prune).
  - Path 5: `gc_tombstone_crash_at_every_log_position`, on both engines
    and both isolation levels. It has 5 cases: `removed_below_checkpoint`,
    `kept_above_checkpoint`, `removed_at_commit`, `aborted_tombstone`, and
    `held_by_reader`. Every log prefix is combined with every engine image
    that the prefix allows. The state is checked before and after `gc`.
- Before Q-123 and Q-73 were fixed (745f20a), `removed_at_commit` and
  `aborted_tombstone` failed for those bugs, not for the tombstone rule.
  After the merge, all 5 cases pass.
- Ablations:
  - Without the checkpoint condition, no crash case fails. Redo replays one
    key's records in key-lock order, so redo of an older version also
    redoes the tombstone above it. The engine image is a prefix of the
    delete order. Only the path 1 contract and the path 4 model, which pin
    the designed rule, fail. The condition stays as designed (decision
    120).
  - With the deletes in reverse order (measured before the merge, on
    9fe7799), `removed_below_checkpoint` fails on both engines: after 11 records, an image of 5 writes reads `v2` where
    the oracle reads nothing.
  - Without the snapshot condition, the contract fails: history `[v0,
    delete]` with a snapshot held after the first commit keeps 0 versions
    instead of 1.

## Plan in steps

No step starts before the first valid DOOMbench score. Within the list, no
step starts before the one it depends on has its number. Steps 6 and 7 (the
seek) depend only on step 1, so they can run in a second lane while steps 2
to 5 run. Every step lands through the gate script. Active hours and
candidates tried are recorded at close.

1. Measure on `main`. Add the "versions per key" counter to the harness (no
   behavior change). Done when the three control numbers are recorded on
   `main`, with their spread over 3 passes, and the step-versus-seek
   micro-benchmark has a first run on the current engines using fresh scans
   as the seek.
2. Three bugs, red first, and the registry. Write the three regression
   tests and show each failing on `main`. Then build the registry with
   guards and `horizon()` (the sorted set), fix the horizon order, and use
   commit time in `gc_collect`. Done when all three tests pass, the
   proptest of path 4 is green on both engines, `tests/it/gc_test.rs`
   still passes, the registry shuttle model (model 1) passes, and
   `cargo-mutants` on the registry module reports N of N killed.
3. Interval prune and streaming `gc_collect`. Build `prune_key` with the
   interval rule, make `gc_collect` a loop over it, fold in the aborted-id
   pass. Tombstones are kept. Done when the prune contract passes on both
   engines, `gc` builds no whole-database `Vec`, peak memory of `gc` on the
   3000-pair database is measured and below the old figure, the cost per
   prune of section 2 is measured, and `cargo-mutants` on `gc.rs` reports N
   of N killed (survivors listed).
4. Commit-time prune with the write set. Add the write set, its bound, and
   the prune in `commit_txn` after the fsync (and on abort). Done when the
   frame after 3000 pairs is measured against the control, commit p99 is
   within noise, and Hermitage and Elle pass with it on. Amended by the
   owner (2026-12-19): commit p99 within noise on the B+Tree; on the LSM
   the cost is recorded and the prune stays off in the server until steps 6
   and 7.
5. Tombstone removal and the crash sweep. Add tombstone removal below the
   last checkpoint, with the cases of path 5. Done when the crash cases
   pass on both engines and tombstone removal is enabled only after they
   pass.
6. Seek on the scan iterator, both engines. Change `ScanIterator`, remove
   the blanket implementation, implement `seek` in the B+Tree and LSM
   iterators and in the wrappers. No caller uses it yet. Done when the seek
   contract passes through `for_each_engine!`, the existing suite is green
   in debug and release, the proptest with random seeks passes, and
   `cargo-mutants` on the seek code reports N of N killed.
7. Scans use the seek. `MvccScan` and `mvcc_get` skip the versions after the
   visible one, and the newer dead versions where allowed, with the
   constant N per engine. Done when the micro-benchmark has fixed N from
   numbers, the frame after 3000 pairs is measured with and without seek,
   the equivalence matrix is equal with seek on and off, and Hermitage and
   Elle pass.
8. Background sweep. One thread, bounded steps, using the seek. Done when
   keys written once and never written again are pruned (test), shuttle
   model 2 passes, the sweep cost per tick is measured, and the thread
   stops in `Drop` without a leak (test).
9. Level 1 evaluation. Done when the frame after 1000 and 3000 pairs is
   recorded against `main` (3 quiet passes), the ratio to the clean frame is
   computed, and the level 2 condition is evaluated and written down.
10. Index engines, after the Q-57 decision. Done when the equivalence test
    of path 2 covers an indexed table and index engines show no growth in
    versions per key.
11. Docs: update `docs/plan-versioned-indexes.md` section 3.4 and add the
    new terms (horizon, registry, seek) to `CONTEXT.md`.

## Risks

- Deleting under live scans. B+Tree uses latch crabbing, and LSM writes
  tombstones. LSM disk space returns only at compaction, and tombstones add
  reads until then. Step 3 and 4 measure it on both engines.
- A wrong rule loses data for a reader, silently. This is why the three
  tests come first and why path 4 compares against a full-history model.
- Cost on the commit path. Prune after the fsync still adds time to the
  committing thread. The write set bound and the p99 measure keep it in
  check.
- Redo may replay old versions after a crash (unlogged deletes). Harmless
  while the newer version also replays. The tombstone rule and path 5
  guard the one dangerous case. Logging the deletes was the alternative;
  the owner chose not to log. If path 5 fails, the choice is reopened.
- The seek changes a core trait. Every scan iterator type must implement
  it, and a wrong seek hides rows. This is why it has its own steps, a
  contract over both engines, and a random-seek property test.
- If the seek measurement shows no gain (see the open list).
- The registry mutex adds contention on every statement. It is one short
  lock, as `begin` already takes. Measured in step 4.
- The interval rule needs the whole sorted snapshot set. The copy is
  small, but it is taken once per commit. If it shows up in a profile, use
  the per-thread slot array.

## Later, if needed: level 2

Level 2 changes the version storage itself. The newest version stays in
place in the engine, one entry per user key. Older versions move to an undo
chain: a list of before-images linked from the newest entry, as in
PostgreSQL heap with HOT (heap-only tuples) pruning, InnoDB undo logs,
HyPer and DuckDB. DuckDB keeps its undo buffer in memory
(https://duckdb.org/2024/10/30/analytics-optimized-concurrent-transactions.html,
CONFIRMED by a search snippet only).

What it would change:

- MVCC key layout: the engine key becomes the user key. The timestamp
  suffix goes. `mvcc.rs` keys, `MvccScan` and its length buckets, and the
  bound functions change.
- Writes: an update overwrites in place. The before-image goes to the undo
  chain first. Rollback restores from the chain.
- Recovery: today recovery ignores uncommitted versions, because they are
  separate keys that nobody can see. With in-place writes, recovery must
  undo uncommitted overwrites from logged before-images. The WAL record
  carries the before-image. This is a new recovery pass and a new crash
  sweep matrix.
- Both engines: B+Tree overwrites a page entry. LSM writes a new entry for
  the same key, and the old one is still garbage until compaction, so the
  LSM still produces dead entries.
- Every scan: one entry per key, check visibility, walk the chain only if
  the newest is too new. First-committer-wins moves to a header check.
- Index entries (Q-57): in-place index entries need the same chain, or
  stay versioned rows.
- The undo store itself needs a cleanup rule. It is the watermark and
  interval rule of level 1 again, moved to the chain.

Gain. A scan costs one step per live row. Dead versions never sit among
live ones. This is the largest advantage: scan cost does not depend on
cleanup timing. But level 1 bounds the chain to about 5 versions per hot
key, so the gain over level 1 is the cost of about 4 extra steps per hot
key and the delay between cleanups. I give no number. The frame would not
fall below the clean frame of 7.2 s by this change alone.

Cost and risk. It touches the key layout, the write path, rollback,
recovery, both engines, every scan, and the index design. All eight
verification paths need new cases. A bug that the gates miss here loses
committed data. The task is large, and I give no estimate.

Condition that reopens level 2. The owner decided: level 2 reopens if the
frame after 3000 update pairs, with the writer running, costs more than 1.2
times the clean frame after level 1 is built (steps 1 to 8). With the clean
frame at 7.2 s, that is about 8.6 s. Step 9 evaluates it. If the frame is at
or below the limit, level 2 stays closed. There are no other reopen
conditions. Other numbers (commit latency, versions per key) are reported
in step 9, but they do not reopen level 2 by themselves.

## Rejected

- A timer that calls today's `gc`. Each pass copies the whole database
  into a `Vec`, scans twice, and clones the committed map. At 1 s it would
  take a core and add memory spikes. The chain between passes is the
  growth between ticks plus the reader age. It also makes the three bugs
  live. It stays as measurement control (d) only. (The owner chose the commit
  thread plus one sweep thread instead.)
- Scans that prune the dead versions they pass (the Hekaton and Postgres
  HOT style). Readers would write to the engine and fight the writer and
  other readers for latches. Cold data is never cleaned. A reader cannot
  prune what its own snapshot needs, so the slow frame itself gets no
  help. The first slow frame is the one that hurts.
- An LSM-only compaction hook (the TiKV and YugabyteDB way). It leaves the
  B+Tree growing, and it makes the engine understand MVCC keys, which breaks
  the seam: engines store opaque bytes. RocksDB documents the hook, with
  the caveat that since version 6.0 filtering ignores snapshots
  (https://github.com/facebook/rocksdb/wiki/Compaction-Filter , CONFIRMED).
  A hook can still be added later as an extra for LSM space.

## Owner decisions (2026-12-17)

1. Prune rule: the interval rule (one version per running snapshot) from the
   start. The simple minimum-snapshot rule is not built first. The registry
   gives the sorted set of live snapshots. The cost per prune is in
   section 2.
2. Commit-time prune: the commit thread prunes its write set after the
   fsync, bounded.
3. No WAL logging of cleanup deletes. A tombstone is removed only below the
   last checkpoint. The crash sweep (step 5) must prove it.
4. The scan seek is added now: a seek operation on the scan iterator of the
   `StorageEngine` trait, in both engines, and scans use it to skip the old
   versions of a key after the visible one. Its own steps (6 and 7), with
   conformance tests through `for_each_engine!`, a step-versus-seek
   threshold if needed, and a measurement against a control without seek.
5. The sweep: one background thread in bounded steps. A shuttle model for it
   is required.
6. Level 2 reopens if the frame after 3000 update pairs costs more than 1.2
   times the clean frame after level 1 is built.
7. No `gc_horizon` hook on `IsolationPolicy` now.
8. Read committed: a transaction is registered for its whole life.
9. Timing: the build starts after the first valid DOOMbench score. Tracker
   task 274 does not block that score.
10. 2026-12-18: closed interval bounds, per-statement registration for read
    committed, checkpoint bound respects statement snapshots; test
    `gc_preserves_versions_above_watermark` updated to the interval rule.
    The test is renamed `gc_keeps_reader_version_and_newest`, because the
    old name says the opposite of the new expectation. The LSM scan becomes
    lazy before step 4.
110. 2026-12-19: the commit-time prune switch is on in the server only.
     `idb-pgserver` turns it on; the library default stays off. No existing
     test changes.
111. 2026-12-19: in the server it is on for B+Tree presets only. LSM presets
     keep it off until the scan seek (steps 6 and 7) lands and the cost is
     measured again.
112. 2026-12-19: if the prune fails after the commit or abort is durable,
     the call returns success, the failure is counted in the cleanup status,
     and the keys are left for the later full `gc`. No error is returned from
     commit or abort because of the prune.

## Open list (questions that these decisions created)

1. Shape of the seek. Options: (a) forward only, `seek(&mut self, key)`,
   with an assertion on a backward target; (b) allow any target. Which
   engine iterators can move backward is not checked. Recommendation: (a),
   it is what both uses need (sweep and version skipping) and it is cheaper
   to implement and to test.
2. If step 7 shows no gain from the seek on either engine, keep it or
   remove it? Options: (a) keep it only if the sweep needs it or one engine
   gains; otherwise remove the trait method; (b) keep it anyway. The owner
   said the seek is not conditional. This asks only what to do if the
   number is flat. Recommendation: (a), because unused code in a core trait
   has a cost and "minimal code" is a project rule.
3. The proposed bounds: write set of 1024 keys, sweep step of 256 keys per
   tick, tick interval (not set; proposed 100 ms). Options: (a) take these as
   the first values and let step 4 and step 8 measure them; (b) set other
   values now. Recommendation: (a).
4. Which transactions the commit prune skips. A transaction whose commit
   writes more than the bound leaves the rest to the sweep. Options: (a)
   prune the first 1024 keys in write order; (b) prune the last 1024.
   Recommendation: (a), simplest.

## Not verified

- No code, test or benchmark was run for this draft. All timings, chain
  sizes and costs are estimates from the numbers the owner gave and the
  slope of 7.3 to 7.8 s per 1000 pairs.
- None of the three bugs has a failing test. They come from reading code.
  Bug 3 depends on the DOOMbench driver sending a `SELECT` outside
  `BEGIN`. I did not check this. I also did not check how an update pair
  maps to rows and keys.
- The statement in the first research notes that plan.md records
  "incremental GC" (plan.md:1532) is not checked. `plan.md` is not in this
  checkout, and the code has no such parameter.
- That cleanup deletes are lost by a crash and that redo may re-put old
  versions follows from reading `gc_collect` and the WAL path. It was not
  tested.
- External facts. TiKV compaction-filter GC, the TiKV near seek, the
  CockroachDB GC queue and threshold, the YugabyteDB compaction cleanup
  and the DuckDB cleanup are PARTLY confirmed from search summaries or a
  fetch tool that summarizes. The raw pages were not read. NOT CONFIRMED:
  the CockroachDB default `gc.ttlseconds` (25 hours in an older source, 4
  hours in a newer one), how the CockroachDB scanner skips versions, whether
  the leaseholder runs GC, how YugabyteDB computes `history_cutoff`, the
  TiKV `gc_worker` and `SEEK_BOUND` names. CedarDB specifics were not
  looked up. How InnoDB finds the purge view was not looked up.
- The Steam paper facts come from the earlier research pass that read the
  PDF text. I did not read the paper again.
- Q-57 is cited from the owner's brief. The task tracker is not in the
  repository.
- SSI interactions are reasoned, not tested, because SSI is not built.
- The costs in the read-side section (step 100 to 200 ns, B+Tree seek 0.5
  to 1 us, LSM seek 10 to 25 us) and the prune costs in section 2 are
  assumptions. Steps 1, 3 and 7 measure them.
- How many scan iterator types need the new seek method. Six files mention
  `Box<dyn ScanIterator`, but I did not read each implementation. Whether
  the B+Tree iterator can seek from its current leaf, and whether the LSM
  scan sees a fixed point in time, was not checked.
- The CPU split of the frame between versions newer and older than the
  snapshot was not measured, so the gain of each seek move is unknown.
- Line numbers were checked by search, but a few ranges are approximate.

## Done when

- Steps 1 to 9 are landed through the gate script, each with its record.
- The three bug tests exist, and each was shown failing on `main` first.
- The seek contract passes through `for_each_engine!` on both engines.
- The frame after 1000 and 3000 update pairs is measured against `main`,
  and against the same build without seek, 3 quiet passes each, and
  recorded in the tracker task.
- The eight verification paths that touch the change are green, and the
  closing report names which ran. The crash sweep proves the tombstone
  rule, and both shuttle models pass.
- The level 2 condition (3000-pair frame above 1.2 times the clean frame) is
  evaluated with the numbers and the result is recorded.

Started: not started. The build starts after the first valid DOOMbench
score.
