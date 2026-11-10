//! Q-36 regression: leaf split must be byte-aware, not just entry-count-aware.
//!
//! `LeafNode::needs_split`/`is_safe_for_insert` (node.rs) historically counted
//! *entries*, sized assuming `DEFAULT_AVG_VALUE_SIZE` (64 bytes) per value.
//! With the default leaf capacity (40 entries), few-but-fat values never
//! reach the entry-count ceiling, yet 8 values at ~700 bytes each (≈5.6KB)
//! blow past the real ~4047-byte leaf budget. The split that was supposed
//! to fire never does, and `encode_leaf_node` indexes past the 4096-byte
//! page buffer — a panic, not a clean error (this is a storage-layer
//! invariant violation, not user input, so there is no `Result` to return).
//!
//! HOW: single-threaded, deterministic. Seed 8 keys on one leaf (a default
//! `BTreeEngine` leaf holds up to 40 entries, so 8 never triggers the old
//! count-based split), then grow every key's value in lockstep — the same
//! "few hot keys, repeated append" shape as the Elle list-append storm that
//! originally surfaced this bug (see `tests/it/elle_history_test.rs`). On
//! unfixed `main` this panics inside `encode_leaf_node` well before any
//! single value nears the 4043-byte single-entry cap (Q-16's guard, which
//! only protects one entry at a time, never their sum).

use interchangedb::buffer::BufferPoolManager;
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::storage::engine::StorageEngine;
use interchangedb::storage::MemoryDiskManager;

fn setup_engine() -> BTreeEngine {
    let dm = MemoryDiskManager::new();
    let bpm = BufferPoolManager::new(128, dm);
    BTreeEngine::new(bpm).unwrap()
}

fn setup_engine_with_sizes(leaf_max: u16, internal_max: u16) -> BTreeEngine {
    let dm = MemoryDiskManager::new();
    let bpm = BufferPoolManager::new(128, dm);
    BTreeEngine::with_sizes(bpm, leaf_max, internal_max, 0).unwrap()
}

#[test]
fn leaf_byte_overflow_from_few_fat_values() {
    let engine = setup_engine();

    let keys: Vec<Vec<u8>> = (0..8u8).map(|i| vec![b'k', i]).collect();
    for key in &keys {
        engine.put(key, &[0u8]).unwrap();
    }

    // Grow every key's value together, 60 bytes per round. By round 12 each
    // value is 720 bytes — 8 * 720 = 5760 bytes, well over the leaf's real
    // ~4047-byte budget, while entry count (8) stays far under the
    // count-based ceiling (40) that gated the old split decision.
    const ROUNDS: u32 = 12;
    const STEP_BYTES: u32 = 60;
    let mut value = Vec::new();
    for round in 1..=ROUNDS {
        value = vec![0xAB; (round * STEP_BYTES) as usize];
        for key in &keys {
            engine.put(key, &value).unwrap();
        }
    }

    // The tree must stay structurally sound through however many splits
    // fired along the way — every key still round-trips its latest value.
    for key in &keys {
        assert_eq!(engine.get(key).unwrap(), Some(value.clone()));
    }
}

/// Q-36 (redistribute-side): stealing one entry from a sibling during
/// delete-triggered rebalancing must not overflow the destination leaf —
/// the same overflow class as insert/merge, but on the steal path.
///
/// HOW: `with_sizes(leaf_max=8, internal_max=8)`. Insert key0 (tiny) then
/// key1 (3700 bytes) then key2..key9 (400 bytes each) in ascending key
/// order. The growing values force two splits, landing on:
///   LEFT  = [key0(tiny), key1(3700B)]   — 2 entries, 3744 bytes, AT
///           min_size(4)'s underflow line (2 < 4) once key0 is gone.
///   RIGHT = [key2..key9], 8 entries of 400B each — comfortably
///           safe_for_delete (8 > min_size 4).
/// Deleting key0 drops LEFT to 1 entry (key1, 3738 bytes) and triggers
/// rebalance. RIGHT is safe_for_delete, so the pre-fix code redistributes
/// unconditionally: LEFT gains RIGHT's first entry (key2, 400B) for
/// 3738 + 405 = 4143 bytes — over the 4096-byte page before any split
/// gate ever runs, since redistribution writes directly via
/// `encode_leaf_node`. On unfixed code this panics the same way the
/// original Q-36 insert path did.
#[test]
fn redistribute_leaf_byte_overflow_from_fat_neighbor() {
    let engine = setup_engine_with_sizes(8, 8);

    engine.put(&[0u8], &[0u8]).unwrap();
    engine.put(&[1u8], &vec![0xBBu8; 3700]).unwrap();
    for i in 2u8..=9u8 {
        engine.put(&[i], &vec![0xCCu8; 400]).unwrap();
    }

    engine.delete(&[0u8]).unwrap();

    // Everything else must still round-trip correctly — the rebalance
    // must have left the tree structurally sound (whether it redistributed,
    // merged, or left the leaf a little under min_size).
    assert_eq!(engine.get(&[1u8]).unwrap(), Some(vec![0xBBu8; 3700]));
    for i in 2u8..=9u8 {
        assert_eq!(engine.get(&[i]).unwrap(), Some(vec![0xCCu8; 400]));
    }
}
