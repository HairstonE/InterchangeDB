//! DB-77 measurement: the LSM engine's scan path over 100,000 keys after
//! flushes, through the `StorageEngine` API the MVCC layer uses.
//!
//! What it times, per pass: `get`, a point read through `get` (the control;
//! DB-77 does not touch it); point via scan, `scan(key..)` taking one entry,
//! the way the MVCC layer probes a key with an open-ended scan; short range,
//! `scan(key..)` taking 10 entries; full scan, every key, as keys per second.
//! The point-via-scan probe runs twice: with an empty memtable, and again
//! after `MEMTABLE_KEYS` random overwrites sit unflushed in the memtable (the
//! scan copies the memtable's part of the range at open, so this shows its
//! cost).
//!
//! Run: `cargo bench -j 2 --bench lsm_scan`. Numbers are rough on a shared
//! machine; run several passes and compare medians.

use std::time::Instant;

use interchangedb::engines::lsm::LsmEngine;
use interchangedb::storage::StorageEngine;

const KEY_COUNT: u64 = 100_000;
/// Small enough that 100,000 keys make many flushes and compactions.
const MEMTABLE_BYTES: usize = 256 * 1024;
/// Unflushed overwrites for the second probe (about 100 KB, under the limit).
const MEMTABLE_KEYS: u64 = 2_000;
const PROBES: u64 = 2_000;
const SHORT_RANGE_KEYS: usize = 10;

fn key(index: u64) -> [u8; 8] {
    index.to_be_bytes()
}

/// A fixed xorshift sequence, so every pass probes the same keys.
fn next_random(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

/// Mean nanoseconds of `probe` over `PROBES` random keys.
fn time_probes(mut probe: impl FnMut(&[u8])) -> f64 {
    let mut state = 0x9E37_79B9_7F4A_7C15;
    let started = Instant::now();
    for _ in 0..PROBES {
        probe(&key(next_random(&mut state) % KEY_COUNT));
    }
    started.elapsed().as_nanos() as f64 / PROBES as f64
}

fn point_via_scan(engine: &LsmEngine) -> f64 {
    time_probes(|probe_key| {
        let (found, _) = engine.scan(probe_key.to_vec()..).next().unwrap().unwrap();
        assert_eq!(found, probe_key);
    })
}

fn main() {
    let dir = tempfile::tempdir().unwrap();
    let engine = LsmEngine::with_memtable_size(dir.path(), MEMTABLE_BYTES).unwrap();
    let mut state = 0x2545_F491_4F6C_DD1D;
    // Every key once, in a random order (a permutation by an odd multiplier),
    // so flushed tables overlap and compaction merges them.
    for index in 0..KEY_COUNT {
        let shuffled = index.wrapping_mul(0x9E37_79B9) % KEY_COUNT;
        engine.put(&key(shuffled), &[7u8; 16]).unwrap();
    }
    engine.flush().unwrap();

    let get_ns = time_probes(|probe_key| {
        assert!(engine.get(probe_key).unwrap().is_some());
    });
    let point_scan_ns = point_via_scan(&engine);
    let short_range_ns = time_probes(|probe_key| {
        let taken = engine
            .scan(probe_key.to_vec()..)
            .take(SHORT_RANGE_KEYS)
            .filter(|row| row.is_ok())
            .count();
        assert!(taken >= 1);
    });
    let started = Instant::now();
    let full_count = engine.scan(..).filter(|row| row.is_ok()).count();
    let full_keys_per_second = full_count as f64 / started.elapsed().as_secs_f64();
    assert_eq!(full_count as u64, KEY_COUNT);

    for _ in 0..MEMTABLE_KEYS {
        let index = next_random(&mut state) % KEY_COUNT;
        engine.put(&key(index), &[8u8; 16]).unwrap();
    }
    let point_scan_memtable_ns = point_via_scan(&engine);

    println!(
        "lsm_scan: get_ns={get_ns:.0} point_scan_ns={point_scan_ns:.0} \
         short_range_{SHORT_RANGE_KEYS}_ns={short_range_ns:.0} \
         full_scan_keys_per_s={full_keys_per_second:.0} \
         point_scan_with_{MEMTABLE_KEYS}_memtable_keys_ns={point_scan_memtable_ns:.0}"
    );
}
