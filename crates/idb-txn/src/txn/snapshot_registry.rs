//! The registry of live snapshots (DB-63; design `docs/plan-version-cleanup.md`,
//! section 1). Cleanup must not remove a version that a live snapshot can
//! read, so every snapshot is registered here for as long as something reads
//! at it: a transaction from `begin` to commit or abort, a read outside a
//! transaction (`AUTO_COMMIT`) for the life of its [`SnapshotGuard`].
//!
//! Order rule (fixes bug 2 of the design): a snapshot timestamp is drawn while
//! the registry mutex is held, and [`SnapshotRegistry::horizon`] reads the
//! oracle peek *before* it takes the mutex. So a snapshot below the sampled
//! peek is already registered when `horizon` copies the set, and a snapshot
//! drawn later is at or above the peek.

use std::collections::BTreeMap;

use crate::common::{Error, Result};
use crate::txn::Timestamp;
use idb_core::sync::Mutex;

/// Bound on live registrations: the 65536 active transactions of
/// `TransactionManager` plus as many statement guards.
pub const MAX_LIVE_SNAPSHOTS: usize = 131_072;

/// A multiset of live snapshot timestamps behind one mutex. Reads outside a
/// transaction at the same oracle peek share one timestamp, hence the counts.
pub struct SnapshotRegistry {
    live: Mutex<Live>,
}

#[derive(Default)]
struct Live {
    /// Snapshot timestamp -> number of live registrations at it (never 0).
    counts: BTreeMap<Timestamp, usize>,
    /// Sum of `counts`, the number checked against `MAX_LIVE_SNAPSHOTS`.
    total: usize,
}

/// What cleanup may not pass: the oracle peek sampled before the registry was
/// read, and every live snapshot timestamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Horizon {
    /// Every snapshot drawn after the sample is at or above this.
    pub peek: Timestamp,
    /// Live snapshot timestamps, ascending, without duplicates.
    pub live: Vec<Timestamp>,
}

impl Horizon {
    /// The oldest snapshot a reader holds now or can take later.
    pub fn low_water_mark(&self) -> Timestamp {
        self.live
            .first()
            .map_or(self.peek, |oldest| (*oldest).min(self.peek))
    }
}

/// Keeps one snapshot registered until it is dropped.
pub struct SnapshotGuard<'a> {
    registry: &'a SnapshotRegistry,
    read_ts: Timestamp,
}

impl SnapshotGuard<'_> {
    pub fn read_ts(&self) -> Timestamp {
        self.read_ts
    }
}

impl Drop for SnapshotGuard<'_> {
    fn drop(&mut self) {
        self.registry.unregister(self.read_ts);
    }
}

impl Default for SnapshotRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl SnapshotRegistry {
    pub fn new() -> Self {
        Self {
            live: Mutex::new(Live::default()),
        }
    }

    /// Draw a snapshot timestamp with `draw` while the registry mutex is held,
    /// and register it. The caller unregisters it with [`Self::unregister`].
    pub fn register(&self, draw: impl FnOnce() -> Result<Timestamp>) -> Result<Timestamp> {
        let mut live = self.live.lock();
        if live.total >= MAX_LIVE_SNAPSHOTS {
            return Err(Error::TxnLimit(MAX_LIVE_SNAPSHOTS));
        }
        let read_ts = draw()?;
        assert!(read_ts.is_valid(), "a snapshot timestamp is valid");
        *live.counts.entry(read_ts).or_insert(0) += 1;
        live.total += 1;
        assert!(live.counts.len() <= live.total);
        Ok(read_ts)
    }

    /// [`Self::register`], unregistered when the returned guard drops.
    pub fn register_guard(
        &self,
        draw: impl FnOnce() -> Result<Timestamp>,
    ) -> Result<SnapshotGuard<'_>> {
        let read_ts = self.register(draw)?;
        Ok(SnapshotGuard {
            registry: self,
            read_ts,
        })
    }

    /// Remove one registration of `read_ts`. Removing a snapshot that is not
    /// registered is a programming error.
    pub fn unregister(&self, read_ts: Timestamp) {
        let mut live = self.live.lock();
        let count = live
            .counts
            .get_mut(&read_ts)
            .expect("unregister of a snapshot that is not registered");
        assert!(*count > 0, "a registered snapshot has a count");
        *count -= 1;
        if *count == 0 {
            live.counts.remove(&read_ts);
        }
        live.total -= 1;
        assert!(live.counts.len() <= live.total);
    }

    /// The horizon: `peek` is called first, then the registry is copied under
    /// its mutex (the order rule of the module comment).
    pub fn horizon(&self, peek: impl FnOnce() -> Timestamp) -> Horizon {
        let peek = peek();
        let live = self.live.lock();
        let live: Vec<Timestamp> = live.counts.keys().copied().collect();
        assert!(live.windows(2).all(|pair| pair[0] < pair[1]));
        Horizon { peek, live }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(value: u64) -> Timestamp {
        Timestamp(value)
    }

    #[test]
    fn horizon_lists_live_snapshots_sorted_without_duplicates() {
        let registry = SnapshotRegistry::new();
        for value in [7, 3, 7, 5] {
            registry.register(|| Ok(ts(value))).unwrap();
        }
        let horizon = registry.horizon(|| ts(9));
        assert_eq!(horizon.peek, ts(9));
        assert_eq!(horizon.live, vec![ts(3), ts(5), ts(7)]);
        assert_eq!(horizon.low_water_mark(), ts(3));
    }

    #[test]
    fn a_snapshot_stays_until_its_last_registration_goes() {
        let registry = SnapshotRegistry::new();
        registry.register(|| Ok(ts(4))).unwrap();
        registry.register(|| Ok(ts(4))).unwrap();
        registry.unregister(ts(4));
        assert_eq!(registry.horizon(|| ts(10)).live, vec![ts(4)]);
        registry.unregister(ts(4));
        let horizon = registry.horizon(|| ts(10));
        assert!(horizon.live.is_empty());
        assert_eq!(horizon.low_water_mark(), ts(10));
    }

    #[test]
    fn low_water_mark_is_the_peek_when_it_is_below_every_snapshot() {
        let registry = SnapshotRegistry::new();
        registry.register(|| Ok(ts(12))).unwrap();
        assert_eq!(registry.horizon(|| ts(11)).low_water_mark(), ts(11));
        assert_eq!(registry.horizon(|| ts(12)).low_water_mark(), ts(12));
        assert_eq!(registry.horizon(|| ts(13)).low_water_mark(), ts(12));
    }

    #[test]
    fn a_guard_unregisters_on_drop() {
        let registry = SnapshotRegistry::new();
        let guard = registry.register_guard(|| Ok(ts(6))).unwrap();
        assert_eq!(guard.read_ts(), ts(6));
        assert_eq!(registry.horizon(|| ts(8)).live, vec![ts(6)]);
        drop(guard);
        assert!(registry.horizon(|| ts(8)).live.is_empty());
    }

    #[test]
    fn a_failed_draw_registers_nothing() {
        let registry = SnapshotRegistry::new();
        let result = registry.register(|| Err(Error::TxnNotSupported));
        assert!(matches!(result, Err(Error::TxnNotSupported)));
        assert!(registry.horizon(|| ts(1)).live.is_empty());
    }

    #[test]
    fn registrations_are_bounded() {
        let registry = SnapshotRegistry::new();
        for _ in 0..MAX_LIVE_SNAPSHOTS {
            registry.register(|| Ok(ts(2))).unwrap();
        }
        let refused = registry.register(|| panic!("no draw past the bound"));
        assert!(matches!(refused, Err(Error::TxnLimit(MAX_LIVE_SNAPSHOTS))));
        registry.unregister(ts(2));
        registry.register(|| Ok(ts(3))).unwrap();
        assert_eq!(registry.horizon(|| ts(4)).live, vec![ts(2), ts(3)]);
    }

    #[test]
    #[should_panic(expected = "not registered")]
    fn unregister_of_an_unknown_snapshot_panics() {
        SnapshotRegistry::new().unregister(ts(1));
    }

    /// The order rule: `horizon` samples the peek before it locks, so a
    /// registration that waits on the lock is not missed below the peek.
    #[test]
    fn horizon_samples_the_peek_before_the_registry() {
        let registry = SnapshotRegistry::new();
        let horizon = registry.horizon(|| {
            assert!(
                registry.live.try_lock().is_some(),
                "the peek is sampled before the registry is locked"
            );
            // A snapshot registered after the peek sample, before the copy.
            registry.register(|| Ok(ts(5))).unwrap();
            ts(6)
        });
        assert_eq!(horizon.live, vec![ts(5)]);
    }
}
