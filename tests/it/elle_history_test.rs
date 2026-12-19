//! Elle workload runner + deterministic anomaly scenarios (plan-elle.md
//! steps E2 + E3).
//!
//! The recorder (`testkit::elle`) only knows how to log a history; it has no
//! idea what a sound transaction looks like. This file supplies that: a
//! shared list-append workload (one Elle key == one DB key, list encoded as
//! comma-separated ASCII i64) plus two execution modes —
//! a randomized storm (E2, proves the PASS cells need no luck to reach) and
//! two hand-sequenced scenarios (E3, force the expected-FAIL cells on cue).
//!
//! Uses `Database::open_with_isolation_and_sync_mode` (added on main,
//! f8fe47b, in response to this file's earlier NOTE that no public
//! constructor combined a custom `IsolationPolicy` with `NoSync`) with
//! `MemoryDiskManager` — matches the test-tier convention: durability is not
//! under test, so no fsync cost should dilute the timing numbers below.
//!
//! WHY the storm driver is generic over `StorageEngine` (ported from the
//! Q-37 investigation's D1 unit): Q-37 is a B-tree-specific SI escape, and
//! the fastest way to confirm "specific to the B-tree" is to run the
//! identical workload, unmodified, against an engine with no buffer-pool /
//! eviction concept at all (`LsmEngine`) and see whether it stays clean —
//! same principle as the matrix-first rule (one workload, many configs,
//! never copy the test). `elle_generate_si_history_btree_no_eviction` and
//! `elle_generate_si_history_lsm` below are the two extra discriminators
//! this bought; `ELLE_RUN_ID` lets an external driver repeat any of them
//! into distinct output files/seeds without clobbering a prior run's history.

use std::path::Path;
use std::sync::Mutex;
use std::thread;
use std::time::Instant;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::common::{Error, Result};
use interchangedb::database::Database;
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::engines::lsm::LsmEngine;
use interchangedb::storage::{MemoryDiskManager, StorageEngine};
use interchangedb::txn::{TxnId, TxnMode};
use interchangedb::wal::SyncMode;
use testkit::elle::{HistoryRecorder, MicroOp};

// ---------------------------------------------------------------------------
// Shared list-append workload
// ---------------------------------------------------------------------------

/// Deterministic SplitMix64-style RNG — mirrors `testkit::workload::Rng`
/// (private to that module, so not reusable here) so the storm generator is
/// a pure function of its seed on every platform.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed ^ 0x9E37_79B9_7F4A_7C15)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let mut x = self.0;
        x ^= x >> 33;
        x = x.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
        x ^= x >> 33;
        x
    }
}

/// A logical micro-op requested by the workload before execution. An
/// `Append` expands into two recorded `MicroOp`s (a `Read` then the
/// `Append`) because the RMW read that discovers the prior list IS the
/// observation Elle needs to place the write in version order.
#[derive(Clone, Copy)]
enum PlannedOp {
    Read(u64),
    Append(u64, i64),
}

/// One Elle key maps to one DB key: `elle/{k}`.
fn elle_key(key: u64) -> Vec<u8> {
    format!("elle/{key}").into_bytes()
}

/// NOTE: comma-separated ASCII i64 — a micro choice for debuggability (a
/// `cat` of the raw DB value is human-readable); any lossless encoding works.
fn encode_list(list: &[i64]) -> Vec<u8> {
    list.iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",")
        .into_bytes()
}

fn decode_list(bytes: &[u8]) -> Vec<i64> {
    let text = std::str::from_utf8(bytes).unwrap();
    if text.is_empty() {
        Vec::new()
    } else {
        text.split(',').map(|part| part.parse().unwrap()).collect()
    }
}

/// Reads key's list within `txn_id`; a missing key is an empty list (no
/// append has landed yet). Generic over the storage engine (Q-37 D1): the
/// workload itself must not care whether it is driving a B-tree or an LSM.
fn read_list<E: StorageEngine>(db: &Database<E>, txn_id: TxnId, key: u64) -> Vec<i64> {
    match db.txn_get(txn_id, &elle_key(key)).unwrap() {
        Some(bytes) => decode_list(&bytes),
        None => Vec::new(),
    }
}

/// Performs one atomic list-append: lock, THEN read, append, write. Returns
/// the `Read` micro-op observing the pre-append list (the caller still pushes
/// the matching `Append` micro-op itself).
///
/// WHY lock-before-read, not read-then-lock-on-write (what `db.txn_put`'s own
/// internal `lock_for_write` call gives you for free): Elle's list-append
/// model assumes every append is atomic — a single read-modify-write with no
/// gap a concurrent writer can land in. `txn_get` takes no lock, so a plain
/// read-then-`txn_put` has exactly that gap between the read and `txn_put`'s
/// internal lock acquisition. Under `ReadCommitted` that gap is live: a
/// concurrent append can commit inside it, and this transaction's write —
/// built from a list that never saw that commit — clobbers it. Elle correctly
/// flags that as a G0 dirty-write cycle, but it is harness noise, not an
/// isolation-engine bug: the harness's own append just wasn't atomic. Taking
/// the X-lock first closes the gap — once held, no other txn can write `key`
/// until this one commits or aborts, so the read immediately below is
/// guaranteed fresh, making the whole read-modify-write atomic. `txn_put`
/// below still calls `lock_for_write` again internally; re-acquiring a lock
/// this txn already holds is a no-op (`GrantResult::AlreadyHeld`), not a
/// self-deadlock.
///
/// Under SI this changes nothing about the property write_skew exercises:
/// the read stays bound to the txn's begin-time snapshot regardless of when
/// the lock is taken, and first-committer-wins at commit — not this lock —
/// remains the guard under test. The lock here only serializes the RMW's
/// write ordering, which SI's own commit-time check already serializes.
fn append_atomic<E: StorageEngine>(
    db: &Database<E>,
    txn_id: TxnId,
    key: u64,
    val: i64,
) -> Result<MicroOp> {
    let handle = db.txn_engine_handle(txn_id)?;
    handle.lock_for_write(&elle_key(key))?;
    let mut list = read_list(db, txn_id, key);
    let observed = MicroOp::Read {
        key,
        list: Some(list.clone()),
    };
    list.push(val);
    db.txn_put(txn_id, &elle_key(key), &encode_list(&list))?;
    Ok(observed)
}

/// Expands `plan` into the invoke-time micro-ops: `Read`s carry `list: None`
/// (unobserved); `Append`s contribute their RMW pre-read (also `None`) plus
/// the append itself. This must stay in lockstep with `run_ops`' completed
/// ops — `HistoryRecorder::ok` pair-asserts the two sequences match shape.
fn invoke_ops_for(plan: &[PlannedOp]) -> Vec<MicroOp> {
    let mut ops = Vec::with_capacity(plan.len() * 2);
    for op in plan {
        match *op {
            PlannedOp::Read(key) => ops.push(MicroOp::Read { key, list: None }),
            PlannedOp::Append(key, val) => {
                ops.push(MicroOp::Read { key, list: None });
                ops.push(MicroOp::Append { key, val });
            }
        }
    }
    ops
}

/// Runs `plan` against `txn_id` through the public read/write API, building
/// the completed-ops vector the recorder's `ok` call needs. Propagates a
/// `txn_put` conflict error to the caller (`run_txn` sorts definite-abort
/// errors from programmer bugs); any other panic path is upstream of this
/// function.
fn run_ops<E: StorageEngine>(
    db: &Database<E>,
    txn_id: TxnId,
    plan: &[PlannedOp],
) -> Result<Vec<MicroOp>> {
    assert!(!plan.is_empty(), "a transaction must have at least one op");
    let mut completed = Vec::with_capacity(plan.len() * 2);
    for op in plan {
        match *op {
            PlannedOp::Read(key) => {
                let list = read_list(db, txn_id, key);
                completed.push(MicroOp::Read {
                    key,
                    list: Some(list),
                });
            }
            PlannedOp::Append(key, val) => {
                completed.push(append_atomic(db, txn_id, key, val)?);
                completed.push(MicroOp::Append { key, val });
            }
        }
    }
    Ok(completed)
}

/// Drives one full transaction end to end: invoke -> begin -> run `plan` ->
/// commit, recording `ok` on success or aborting + recording `fail` on a
/// definite conflict. Returns whether it committed.
///
/// NOTE: the task brief named "WriteConflict / LockTimeout family" as the
/// abort-worthy errors; under multi-key storm contention the lock manager's
/// deadlock detector also fires (`Error::Deadlock` — "this transaction was
/// chosen as victim", a normal designed outcome, not a bug). The two hand-
/// sequenced E3 scenarios never trigger it (no lock cycles), but the storm's
/// 5 threads crossing 8 shared keys did. Same family, same handling.
fn run_txn<E: StorageEngine>(
    db: &Database<E>,
    recorder: &HistoryRecorder,
    process: u32,
    plan: Vec<PlannedOp>,
) -> bool {
    let token = recorder.invoke(process, invoke_ops_for(&plan));
    let txn_id = db.begin_txn(TxnMode::ReadWrite).unwrap();
    let outcome =
        run_ops(db, txn_id, &plan).and_then(|completed| db.commit_txn(txn_id).map(|()| completed));
    match outcome {
        Ok(completed) => {
            recorder.ok(token, completed);
            true
        }
        Err(Error::WriteConflict { .. }) | Err(Error::LockTimeout) | Err(Error::Deadlock(_)) => {
            db.txn_abort(txn_id).unwrap();
            recorder.fail(token);
            false
        }
        Err(e) => panic!("unexpected error running elle txn: {e:?}"),
    }
}

/// Fresh BTree-backed DB at `policy`'s isolation level, with an explicit
/// buffer-pool `pool_size` (Q-37 D1 eviction-hypothesis knob, ported): a
/// small pool (the historical default, 64) lets the storm's hot pages
/// contend for frames and evict; a pool sized past the storm's total page
/// footprint makes eviction structurally impossible, so a clean/dirty flip
/// between the two pool sizes would implicate eviction specifically rather
/// than the B-tree or lock manager in the abstract. In-memory disk, no
/// fsync — durability is not under test here (test-tier convention).
fn fresh_db_btree(
    policy: std::sync::Arc<dyn interchangedb::txn::isolation::IsolationPolicy>,
    pool_size: usize,
) -> (Database<BTreeEngine>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let bpm = BufferPoolManager::new(pool_size, MemoryDiskManager::new());
    let engine = BTreeEngine::new(bpm).unwrap();
    let db =
        Database::open_with_isolation_and_sync_mode(dir.path(), engine, policy, SyncMode::NoSync)
            .unwrap();
    // DB-78: the histories are checked with the commit-time prune on.
    db.set_commit_prune(true);
    (db, dir)
}

/// Fresh LSM-backed DB at `policy`'s isolation level (Q-37 D1 engine-seam
/// discriminator, ported): `LsmEngine` has no buffer pool / eviction concept
/// at all — it owns its memtable + SSTables directly on `dir` — so a clean
/// history here while the B-tree fails would place the bug above the engine
/// seam (lock manager / MVCC), not inside BPM eviction or the B-tree itself.
fn fresh_db_lsm(
    policy: std::sync::Arc<dyn interchangedb::txn::isolation::IsolationPolicy>,
) -> (Database<LsmEngine>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let engine = LsmEngine::new(dir.path()).unwrap();
    let db =
        Database::open_with_isolation_and_sync_mode(dir.path(), engine, policy, SyncMode::NoSync)
            .unwrap();
    // DB-78: the histories are checked with the commit-time prune on.
    db.set_commit_prune(true);
    (db, dir)
}

// ---------------------------------------------------------------------------
// E2 — randomized storm generators
// ---------------------------------------------------------------------------

const PROCESS_COUNT: u32 = 5;
const TXNS_PER_THREAD: usize = 500;

/// Rolling active-key window (coordinator decision, 2026-11-09, superseding
/// this file's original fixed 8-key `KEYSPACE`): standard Jepsen/Elle
/// generator practice bounds appends-per-key with a max-writes-per-key knob
/// rather than letting any one key's list grow forever. `WINDOW_SIZE` keys
/// are "hot" at a time, drawn from an unbounded minted-id counter; a slot's
/// key is retired (replaced by the next minted id) once it crosses
/// `RETIRE_AT` appends. This keeps contention high — always `WINDOW_SIZE`
/// live append targets — while bounding every list to ~`RETIRE_AT` elements.
///
/// NOTE (Q-36 closed, ceiling lifted 10 -> 64): `RETIRE_AT` was capped at 10
/// because the B+Tree's split heuristics (`needs_split`/`is_safe_for_insert`
/// in `crates/idb-storage/src/engines/btree/node.rs`) were entry-count-only,
/// sized for a ~64-byte average value (`DEFAULT_AVG_VALUE_SIZE`). A leaf's
/// default capacity (`calculate_leaf_max_size(32, 64)`) is 40 entries, but at
/// RETIRE_AT=64 each of `WINDOW_SIZE`'s 8 *concurrently* growing lists can
/// reach ~700 bytes — the active window alone (8 x ~700 = ~5.6KB) blew past
/// the leaf's real ~4047-byte budget well before entry count neared 40, so
/// the count-based heuristic never got a chance to split. Both checks are
/// now also byte-aware (`LeafNode`/`InternalNode::encoded_size`,
/// `node.rs`), so a leaf splits the moment its encoded bytes — not just its
/// entry count — would exceed the page, regardless of how few keys are on
/// it. `RETIRE_AT=64` matches the original brief's ~700-byte-per-list
/// target.
const WINDOW_SIZE: usize = 8;
const RETIRE_AT: u32 = 64;

/// Shared window state: `active[slot]` is the key id currently targeted by
/// `slot`; `counts[slot]` is its append count since last retirement.
/// `next_id` is the unbounded minted-key counter. Lives behind one `Mutex`
/// shared by all storm threads — contention is cheap (one counter bump),
/// and precision of the count isn't load-bearing, only its boundedness is.
struct KeyWindow {
    active: [u64; WINDOW_SIZE],
    counts: [u32; WINDOW_SIZE],
    next_id: u64,
}

impl KeyWindow {
    fn new() -> Self {
        let mut active = [0u64; WINDOW_SIZE];
        for (i, slot) in active.iter_mut().enumerate() {
            *slot = i as u64;
        }
        KeyWindow {
            active,
            counts: [0; WINDOW_SIZE],
            next_id: WINDOW_SIZE as u64,
        }
    }

    /// Current key occupying `slot`, for a plain `Read` — no bookkeeping;
    /// which exact key a concurrent read lands on doesn't need to be precise.
    fn peek(&self, slot: usize) -> u64 {
        self.active[slot]
    }

    /// Records an append against `slot`'s current key, retiring it into the
    /// next minted id once its count crosses `RETIRE_AT`. Returns the key
    /// that was actually targeted (i.e. before any retirement this call
    /// triggers) — that is the key the caller's `Append` must land on.
    fn record_append(&mut self, slot: usize) -> u64 {
        let key = self.active[slot];
        self.counts[slot] += 1;
        if self.counts[slot] >= RETIRE_AT {
            self.active[slot] = self.next_id;
            self.next_id += 1;
            self.counts[slot] = 0;
        }
        key
    }
}

/// One randomly generated transaction: 1-4 micro-ops over the `window`'s
/// `WINDOW_SIZE` active keys, at most one `Append` per key (keeps the RMW
/// simple — avoids a txn reading back its own uncommitted append). NOTE:
/// 50/50 read/append mix is a micro choice; any mix that exercises both is
/// fine for a storm.
fn gen_plan(
    rng: &mut Rng,
    process: u32,
    counter: &mut i64,
    window: &Mutex<KeyWindow>,
) -> Vec<PlannedOp> {
    let op_count = 1 + (rng.next_u64() % 4) as usize;
    let mut appended = std::collections::HashSet::new();
    let mut plan = Vec::with_capacity(op_count);
    for _ in 0..op_count {
        let slot = (rng.next_u64() % WINDOW_SIZE as u64) as usize;
        if rng.next_u64() % 2 == 0 {
            let key = window.lock().unwrap().record_append(slot);
            if appended.insert(key) {
                let val = ((process as i64) << 32) | *counter;
                *counter += 1;
                plan.push(PlannedOp::Append(key, val));
            } else {
                // Already targeted this key for append earlier in this txn
                // (the one-append-per-key rule) — fall back to a read. The
                // window's counter was still bumped above; that's fine, it
                // only makes retirement marginally more eager, never less
                // bounded.
                plan.push(PlannedOp::Read(key));
            }
        } else {
            let key = window.lock().unwrap().peek(slot);
            plan.push(PlannedOp::Read(key));
        }
    }
    assert!(!plan.is_empty());
    plan
}

/// Runs the storm against `db`/`recorder` with `PROCESS_COUNT` worker
/// threads (= Elle processes) sharing one `KeyWindow`, each a
/// deterministically seeded generator over `txns_per_thread` transactions.
/// Returns (committed, aborted) totals. Generic over `E` (Q-37 D1, ported):
/// the exact same interleaving-sensitive driver runs unmodified against any
/// `StorageEngine`.
fn run_storm<E: StorageEngine>(
    db: &Database<E>,
    recorder: &HistoryRecorder,
    base_seed: u64,
    txns_per_thread: usize,
) -> (usize, usize) {
    let window = Mutex::new(KeyWindow::new());
    thread::scope(|scope| {
        let handles: Vec<_> = (0..PROCESS_COUNT)
            .map(|process| {
                let window = &window;
                scope.spawn(move || {
                    let mut rng = Rng::new(base_seed + process as u64);
                    let mut counter: i64 = 0;
                    let mut committed = 0usize;
                    let mut aborted = 0usize;
                    for _ in 0..txns_per_thread {
                        let plan = gen_plan(&mut rng, process, &mut counter, window);
                        if run_txn(db, recorder, process, plan) {
                            committed += 1;
                        } else {
                            aborted += 1;
                        }
                    }
                    (committed, aborted)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .fold((0, 0), |(c, a), (c2, a2)| (c + c2, a + a2))
    })
}

/// WHY (Q-37 D1, ported): an external driver sets `ELLE_RUN_ID` to get a
/// distinct output file and RNG seed offset per repeated run of one of the
/// new engine-discriminator generators below, so N runs land in N separate
/// history files instead of overwriting one. Defaults to 0 so every test
/// here is still runnable bare. Not used by the two original generators
/// (`elle_generate_si_history`/`elle_generate_rc_history`) — their output
/// filenames are matched literally by `scripts/elle_check.sh`'s verdict
/// matrix and must stay fixed.
fn run_id() -> u64 {
    std::env::var("ELLE_RUN_ID")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

/// GOAL: generate a large randomized SI history that elle-cli's matrix row
/// expects to come back PASS at `read-committed` and `snapshot-isolation`,
/// FAIL only at `serializable` (write skew is SI's documented gap).
/// METHOD: 5 processes hammer an 8-key keyspace with seeded, deterministic
/// txns; the recorder's own real-time ordering guarantee (see testkit::elle
/// module docs) is what makes the resulting history sound to feed Elle.
/// `#[ignore]`: this is a storm, not a fast conformance check — E4's driver
/// script runs it on demand. B-tree, pool=64 (the historical default) — the
/// baseline the two Q-37 D1 discriminators below compare against.
#[test]
#[ignore]
fn elle_generate_si_history() {
    let (db, _dir) = fresh_db_btree(testkit::isolation::si(), 64);
    let recorder = HistoryRecorder::new();

    let started = Instant::now();
    let (committed, aborted) = run_storm(&db, &recorder, 0x5100_0000, TXNS_PER_THREAD);
    let elapsed = started.elapsed();

    std::fs::create_dir_all("target/elle/histories").unwrap();
    recorder
        .write_json(Path::new("target/elle/histories/si-storm.json"))
        .unwrap();

    eprintln!(
        "elle si-storm: elapsed={elapsed:?} txns={} committed={committed} aborted={aborted} events={}",
        PROCESS_COUNT as usize * TXNS_PER_THREAD,
        recorder.event_count()
    );
}

/// GOAL (Q-37 D1 — eviction discriminator, ported): identical SI storm
/// against the B-tree, but with the pool sized so large (100,000 frames)
/// that eviction can never occur — the storm's total page footprint is
/// nowhere close to that many pages. Clean here while the baseline above
/// fails would implicate eviction (Q-30/Q-35 family); still failing rules
/// eviction out. `ELLE_RUN_ID` lets a driver repeat this into distinct files.
#[test]
#[ignore]
fn elle_generate_si_history_btree_no_eviction() {
    let (db, _dir) = fresh_db_btree(testkit::isolation::si(), 100_000);
    let recorder = HistoryRecorder::new();
    let run = run_id();

    let started = Instant::now();
    let (committed, aborted) = run_storm(&db, &recorder, 0x5200_0000 + run, TXNS_PER_THREAD);
    let elapsed = started.elapsed();

    std::fs::create_dir_all("target/elle/histories").unwrap();
    recorder
        .write_json(Path::new(&format!(
            "target/elle/histories/si-storm-btree-no-eviction-{run}.json"
        )))
        .unwrap();

    eprintln!(
        "elle si-storm-btree-no-eviction run={run}: elapsed={elapsed:?} txns={} committed={committed} aborted={aborted} events={}",
        PROCESS_COUNT as usize * TXNS_PER_THREAD,
        recorder.event_count()
    );
}

/// GOAL (Q-37 D1 — engine-seam discriminator, ported): identical SI storm
/// against `LsmEngine` instead of `BTreeEngine`. LSM has no buffer pool /
/// eviction concept at all. Also failing here would place the bug above the
/// storage-engine seam (lock manager / MVCC); clean here while the B-tree
/// fails confines it to the B-tree/BPM cone. `ELLE_RUN_ID` lets a driver
/// repeat this into distinct files.
#[test]
#[ignore]
fn elle_generate_si_history_lsm() {
    let (db, _dir) = fresh_db_lsm(testkit::isolation::si());
    let recorder = HistoryRecorder::new();
    let run = run_id();

    let started = Instant::now();
    let (committed, aborted) = run_storm(&db, &recorder, 0x5300_0000 + run, TXNS_PER_THREAD);
    let elapsed = started.elapsed();

    std::fs::create_dir_all("target/elle/histories").unwrap();
    recorder
        .write_json(Path::new(&format!(
            "target/elle/histories/si-storm-lsm-{run}.json"
        )))
        .unwrap();

    eprintln!(
        "elle si-storm-lsm run={run}: elapsed={elapsed:?} txns={} committed={committed} aborted={aborted} events={}",
        PROCESS_COUNT as usize * TXNS_PER_THREAD,
        recorder.event_count()
    );
}

/// GOAL: generate the matching randomized RC history — same workload shape,
/// different isolation policy — so the verdict matrix's RC row (PASS at
/// read-committed, FAIL at snapshot-isolation and serializable) is checked
/// against a storm, not just the deterministic E3 scenario.
/// METHOD: identical to `elle_generate_si_history` but under `ReadCommitted`;
/// a different base seed keeps the two histories independent.
#[test]
#[ignore]
fn elle_generate_rc_history() {
    let (db, _dir) = fresh_db_btree(testkit::isolation::read_committed(), 64);
    let recorder = HistoryRecorder::new();

    let started = Instant::now();
    let (committed, aborted) = run_storm(&db, &recorder, 0xec00_0000, TXNS_PER_THREAD);
    let elapsed = started.elapsed();

    std::fs::create_dir_all("target/elle/histories").unwrap();
    recorder
        .write_json(Path::new("target/elle/histories/rc-storm.json"))
        .unwrap();

    eprintln!(
        "elle rc-storm: elapsed={elapsed:?} txns={} committed={committed} aborted={aborted} events={}",
        PROCESS_COUNT as usize * TXNS_PER_THREAD,
        recorder.event_count()
    );
}

// ---------------------------------------------------------------------------
// E3 — deterministic anomaly scenarios
// ---------------------------------------------------------------------------

/// GOAL: force SI's documented write-skew gap on cue (the matrix's
/// `serializable` FAIL cell for the SI row must not depend on the storm
/// getting unlucky). METHOD: explicit interleaving (no barriers — the txn
/// API is id-based, so real-time order is just call order): seed k1/k2 as a
/// committed setup transaction, open t1/t2 before either writes (so both
/// snapshot the pre-state), have them read the OTHER key and append to it
/// (disjoint writes — no write-write conflict), commit both, then assert
/// both succeeded and a final read sees both appends. NOTE: setup uses the
/// literal values 1/2 (readable in the resulting JSON); t1/t2 use the
/// standard `(process << 32) | counter` scheme since they are the genuinely
/// concurrent, uniqueness-sensitive writes.
#[test]
fn elle_scenario_si_write_skew() {
    const K1: u64 = 1;
    const K2: u64 = 2;
    let (db, _dir) = fresh_db_btree(testkit::isolation::si(), 64);
    let recorder = HistoryRecorder::new();

    run_txn(
        &db,
        &recorder,
        0,
        vec![PlannedOp::Append(K1, 1), PlannedOp::Append(K2, 2)],
    );

    let val_t1: i64 = 1i64 << 32; // t1 appends to k2 (process 1, counter 0)
    let val_t2: i64 = 2i64 << 32; // t2 appends to k1 (process 2, counter 0)
    let plan1 = vec![PlannedOp::Read(K1), PlannedOp::Append(K2, val_t1)];
    let plan2 = vec![PlannedOp::Read(K2), PlannedOp::Append(K1, val_t2)];

    let token1 = recorder.invoke(1, invoke_ops_for(&plan1));
    let token2 = recorder.invoke(2, invoke_ops_for(&plan2));

    // Both begin before either writes, so each snapshots the pre-state —
    // the precondition write skew needs (both read the OTHER's starting value).
    let txn1 = db.begin_txn(TxnMode::ReadWrite).unwrap();
    let txn2 = db.begin_txn(TxnMode::ReadWrite).unwrap();
    let completed1 = run_ops(&db, txn1, &plan1).unwrap();
    let completed2 = run_ops(&db, txn2, &plan2).unwrap();

    let c1 = db.commit_txn(txn1);
    let c2 = db.commit_txn(txn2);
    assert!(
        c1.is_ok() && c2.is_ok(),
        "SI must allow write skew: disjoint writes never conflict"
    );
    recorder.ok(token1, completed1);
    recorder.ok(token2, completed2);

    let final_plan = vec![PlannedOp::Read(K1), PlannedOp::Read(K2)];
    let final_token = recorder.invoke(3, invoke_ops_for(&final_plan));
    let final_txn = db.begin_txn(TxnMode::ReadOnly).unwrap();
    let final_completed = run_ops(&db, final_txn, &final_plan).unwrap();
    db.commit_txn(final_txn).unwrap();
    recorder.ok(final_token, final_completed);

    let final_k1 = read_list(&db, db.begin_txn(TxnMode::ReadOnly).unwrap(), K1);
    let final_k2 = read_list(&db, db.begin_txn(TxnMode::ReadOnly).unwrap(), K2);
    assert!(
        final_k1.contains(&val_t2) && final_k2.contains(&val_t1),
        "both skewed appends must be visible after both commits"
    );

    std::fs::create_dir_all("target/elle/histories").unwrap();
    recorder
        .write_json(Path::new("target/elle/histories/si-write-skew.json"))
        .unwrap();
}

/// GOAL: force RC's lost-update gap on cue (the matrix's `snapshot-isolation`
/// FAIL cell for the RC row). METHOD: classic lost update — both t1 and t2
/// run the read-half of their append (both see the setup's `[1]`) before
/// EITHER runs the write-half; t1 writes+commits first (releasing its lock),
/// then t2 writes from its now-stale read and commits too. RC validates
/// nothing at commit, so both succeed and t2's write clobbers t1's. NOTE: the
/// prose "appends 2"/"appends 3" names list positions, not literal values —
/// actual values use the standard `(process << 32) | counter` scheme so the
/// assertion below checks for the right one unambiguously.
///
/// NOTE: this does NOT route its t1/t2 appends through `append_atomic` (it
/// never did — the read/write halves below are already its own hand-written
/// inline RMW). That is deliberate, not an oversight: `append_atomic`'s
/// lock-before-read exists to close RC's TOCTOU gap so Elle doesn't flag
/// harness noise as a G0 anomaly, but THIS test's entire point is to
/// demonstrate the clobber RC legitimately permits when an application
/// doesn't close that gap itself — t2's read (line below) must happen before
/// t1 even writes, which a lock-first append would serialize away. So this
/// scenario keeps the read-then-lock-late pattern on purpose, modeling the
/// non-atomic RMW RC allows rather than the atomic one `append_atomic` forces.
#[test]
fn elle_scenario_rc_lost_update() {
    const K1: u64 = 1;
    let (db, _dir) = fresh_db_btree(testkit::isolation::read_committed(), 64);
    let recorder = HistoryRecorder::new();

    run_txn(&db, &recorder, 0, vec![PlannedOp::Append(K1, 1)]);

    let val1: i64 = 1i64 << 32; // t1's append (process 1, counter 0) — gets lost
    let val2: i64 = 2i64 << 32; // t2's append (process 2, counter 0) — clobbers t1's

    let plan1 = vec![PlannedOp::Append(K1, val1)];
    let plan2 = vec![PlannedOp::Append(K1, val2)];
    let token1 = recorder.invoke(1, invoke_ops_for(&plan1));
    let token2 = recorder.invoke(2, invoke_ops_for(&plan2));

    let txn1 = db.begin_txn(TxnMode::ReadWrite).unwrap();
    let txn2 = db.begin_txn(TxnMode::ReadWrite).unwrap();

    // Both run their append's RMW pre-read before either writes — this is
    // what makes the clobber possible: neither sees the other's write yet.
    let read1 = read_list(&db, txn1, K1);
    let read2 = read_list(&db, txn2, K1);
    assert_eq!(read1, vec![1]);
    assert_eq!(read2, vec![1]);

    // t1 writes from its read and commits, releasing its lock.
    let mut write1 = read1.clone();
    write1.push(val1);
    db.txn_put(txn1, &elle_key(K1), &encode_list(&write1))
        .unwrap();
    db.commit_txn(txn1).unwrap();
    recorder.ok(
        token1,
        vec![
            MicroOp::Read {
                key: K1,
                list: Some(read1),
            },
            MicroOp::Append { key: K1, val: val1 },
        ],
    );

    // t2 writes from its now-stale read (taken before t1 committed) and
    // commits too — RC allows this: both commits are Ok.
    let mut write2 = read2.clone();
    write2.push(val2);
    db.txn_put(txn2, &elle_key(K1), &encode_list(&write2))
        .unwrap();
    db.commit_txn(txn2).unwrap();
    recorder.ok(
        token2,
        vec![
            MicroOp::Read {
                key: K1,
                list: Some(read2),
            },
            MicroOp::Append { key: K1, val: val2 },
        ],
    );

    let final_plan = vec![PlannedOp::Read(K1)];
    let final_token = recorder.invoke(3, invoke_ops_for(&final_plan));
    let final_txn = db.begin_txn(TxnMode::ReadOnly).unwrap();
    let final_completed = run_ops(&db, final_txn, &final_plan).unwrap();
    db.commit_txn(final_txn).unwrap();
    recorder.ok(final_token, final_completed);

    let final_list = read_list(&db, db.begin_txn(TxnMode::ReadOnly).unwrap(), K1);
    assert!(
        !final_list.contains(&val1),
        "lost update: t1's append must be clobbered by t2's stale write — this IS the intended anomaly"
    );

    std::fs::create_dir_all("target/elle/histories").unwrap();
    recorder
        .write_json(Path::new("target/elle/histories/rc-lost-update.json"))
        .unwrap();
}
