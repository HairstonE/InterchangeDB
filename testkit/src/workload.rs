//! Seeded op-stream workloads — the single workload definition that the
//! equivalence tests *assert* and the benches *measure* (and a future shuttle
//! harness could *replay*). Pure data (`Vec<Op>`) plus appliers, so none of
//! those modes knows about the others.

use interchangedb::storage::StorageEngine;
use proptest::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Op {
    Put(Vec<u8>, Vec<u8>),
    Delete(Vec<u8>),
}

/// A proptest strategy producing op streams up to `max_len` ops over
/// `key_space` distinct keys (~3:1 puts to deletes). Crossed with the config
/// registry, this drives **property-based** differentials: every config must
/// agree on every generated stream — the deterministic [`seeded`] differential
/// upgraded to explore the workload space.
pub fn op_strategy(max_len: usize, key_space: u32) -> impl Strategy<Value = Vec<Op>> {
    let key = (0..key_space).prop_map(|k| format!("k{k:04}").into_bytes());
    let op = prop_oneof![
        3 => (key.clone(), any::<u16>())
            .prop_map(|(k, v)| Op::Put(k, format!("v{v}").into_bytes())),
        1 => key.prop_map(Op::Delete),
    ];
    prop::collection::vec(op, 0..max_len)
}

/// Deterministic SplitMix64-style RNG — a pure function of the seed.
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

/// A deterministic op stream: `len` ops over `key_space` distinct keys, ~1 in 5
/// a delete. Same seed ⇒ same stream, on every platform.
pub fn seeded(seed: u64, len: usize, key_space: u32) -> Vec<Op> {
    let mut rng = Rng::new(seed);
    let mut ops = Vec::with_capacity(len);
    for _ in 0..len {
        let key = format!("k{:04}", (rng.next_u64() as u32) % key_space).into_bytes();
        if rng.next_u64() % 5 == 0 {
            ops.push(Op::Delete(key));
        } else {
            let value = format!("v{}", rng.next_u64() % 1000).into_bytes();
            ops.push(Op::Put(key, value));
        }
    }
    ops
}

/// Apply an op stream to an engine.
pub fn apply<E: StorageEngine>(engine: &E, ops: &[Op]) {
    for op in ops {
        match op {
            Op::Put(k, v) => engine.put(k, v).unwrap(),
            Op::Delete(k) => engine.delete(k).unwrap(),
        }
    }
}

/// The observable state of an engine: every live `(key, value)` pair, sorted.
/// The unit of cross-config comparison.
pub fn snapshot<E: StorageEngine>(engine: &E) -> Vec<(Vec<u8>, Vec<u8>)> {
    engine.scan(..).map(|r| r.unwrap()).collect()
}

/// One step of a transactional op stream (DB-63, verification path 4). A
/// `slot` names one of a few transactions that are open at the same time.
/// Every generated stream is valid: an op on an empty slot, a `Begin` on an
/// open one, or a write that would wait on another slot's lock is a no-op
/// for both the database and the model that checks it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TxnOp {
    Begin(usize),
    Put(usize, Vec<u8>, Vec<u8>),
    Delete(usize, Vec<u8>),
    Commit(usize),
    Abort(usize),
    /// A single-statement write outside any slot (begin, put, commit).
    AutoPut(Vec<u8>, Vec<u8>),
    /// A point read in the slot's transaction; outside a transaction when
    /// the slot is empty.
    Read(usize, Vec<u8>),
    /// A full streaming scan in the slot's transaction (outside a transaction
    /// when the slot is empty). After this many rows, every key is written
    /// twice outside any slot and cleanup runs; then the scan finishes.
    ScanWithCleanup(usize, usize),
    /// Cleanup (`Database::gc`).
    Cleanup,
    /// A checkpoint (`Database::checkpoint`), with the open slots still
    /// running (DB-74).
    Checkpoint,
}

/// A proptest strategy for [`TxnOp`] streams up to `max_len` ops over
/// `key_space` keys and `slots` transaction slots. Key `i` is `i + 1` bytes
/// long, so every key sits in its own length bucket of the version key space,
/// and a streaming scan opens a fresh engine scan per key.
pub fn txn_op_strategy(
    max_len: usize,
    key_space: usize,
    slots: usize,
) -> impl Strategy<Value = Vec<TxnOp>> {
    let key = (0..key_space).prop_map(|k| vec![b'k'; k + 1]);
    let value = any::<u8>().prop_map(|v| format!("v{v}").into_bytes());
    let slot = 0..slots;
    let op = prop_oneof![
        2 => slot.clone().prop_map(TxnOp::Begin),
        4 => (slot.clone(), key.clone(), value.clone())
            .prop_map(|(s, k, v)| TxnOp::Put(s, k, v)),
        1 => (slot.clone(), key.clone()).prop_map(|(s, k)| TxnOp::Delete(s, k)),
        2 => slot.clone().prop_map(TxnOp::Commit),
        1 => slot.clone().prop_map(TxnOp::Abort),
        2 => (key.clone(), value).prop_map(|(k, v)| TxnOp::AutoPut(k, v)),
        3 => (slot.clone(), key).prop_map(|(s, k)| TxnOp::Read(s, k)),
        1 => (slot, 0..key_space).prop_map(|(s, n)| TxnOp::ScanWithCleanup(s, n)),
        2 => Just(TxnOp::Cleanup),
        1 => Just(TxnOp::Checkpoint),
    ];
    prop::collection::vec(op, 0..max_len)
}
