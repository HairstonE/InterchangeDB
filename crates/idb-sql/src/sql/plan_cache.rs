//! Plan cache (DB-70): the bound statement, and for most reads and writes its
//! physical plan, kept by exact statement text.
//!
//! ## What is cached
//!
//! - The `LogicalPlan` after parse and bind. It depends on the text and on
//!   the schema only, so it is valid while the schema version is unchanged.
//! - The `PhysOp` after planning, unless the statement is an INSERT (the
//!   planner evaluates the VALUES expressions, so `nextval` and `now()`
//!   would be frozen), or a scalar subquery value in it was a stand-in (the
//!   NULL of a subquery under LIMIT 0 that did not run). Operators are built
//!   from the `PhysOp` at every execution.
//! - With it, the values of the scalar subqueries that were spliced into it
//!   as literals (DB-96). Those values are data: every execution runs the
//!   subqueries again, under its own snapshot, and uses the kept plan only
//!   if each value is identical to the kept one (`values_identical`).
//!   Otherwise it plans again and the new plan and values replace the kept
//!   ones. The planner is a function of the bound plan with the literals in
//!   it and of the schema, so equal values give the plan it would make.
//! - With it, the keys of its shared derived tables (`ShareKeys`, DB-96),
//!   computed at its first execution that shares: they depend on the plan
//!   alone.
//!
//! ## Key and validity
//!
//! An entry is found by the exact statement bytes plus a `config` hash of
//! every session switch that changes planning (see `Session::plan_config`).
//! It is used only if its recorded schema version equals the catalog's
//! version read at lookup time. The catalog bumps the version at the end of
//! every schema or statistics change (`Catalog::schema_version`), so a stale
//! entry is never used and is dropped when found.
//!
//! One cache lives in each `Catalog`, so all sessions of a database share it.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;

use super::ir::logical::LogicalPlan;
use super::ir::physical::PhysOp;
use super::planner::Planner;
use crate::execution::build::ShareKeys;
use crate::types::Value;

/// Most entries held. When a new entry would pass it, the cache is cleared:
/// the simplest policy that bounds the memory.
pub const PLAN_CACHE_ENTRIES_MAX: usize = 256;

/// Longest statement text that is cached, in bytes. A longer text is a bulk
/// statement that is unlikely to repeat, and it would also be held twice
/// (as text and inside the plan).
pub const PLAN_CACHE_SQL_BYTES_MAX: usize = 16 * 1024;

/// The physical plan of a cached statement.
pub struct CachedPhysical {
    pub physop: PhysOp,
    /// Whether subqueries must still be resolved at each execution, to get
    /// the scalar values to compare with `scalars`, the IN/EXISTS sets and
    /// the correlated evaluators the plan refers to by slot. False when the
    /// statement has none.
    pub resolves_subqueries: bool,
    /// The scalar subquery values spliced into `physop` as literals, in
    /// resolution order (DB-96). None of them is a stand-in.
    pub scalars: Vec<Value>,
    share_keys: OnceLock<ShareKeys>,
}

impl CachedPhysical {
    pub fn new(physop: PhysOp, resolves_subqueries: bool, scalars: Vec<Value>) -> Self {
        assert!(resolves_subqueries || scalars.is_empty());
        Self {
            physop,
            resolves_subqueries,
            scalars,
            share_keys: OnceLock::new(),
        }
    }

    /// The keys of the shared derived tables of `physop`, computed at the
    /// first call. They are for this plan value (the memo is by node
    /// address), which never moves: the entry holds it in an `Arc`.
    pub fn share_keys(&self) -> &ShareKeys {
        self.share_keys.get_or_init(|| ShareKeys::of(&self.physop))
    }
}

/// Whether the scalar values resolved now are those spliced into a kept
/// plan: the same count, and each the same variant with the same bits.
/// `Value`'s `==` is not enough: it holds `-0.0` equal to `0.0` and every
/// NaN equal to every other, whose plans differ (`-0.0` prints `-0`).
pub fn values_identical(kept: &[Value], resolved: &[Value]) -> bool {
    kept.len() == resolved.len()
        && kept
            .iter()
            .zip(resolved)
            .all(|(kept, resolved)| value_identical(kept, resolved))
}

fn value_identical(kept: &Value, resolved: &Value) -> bool {
    // Every variant is named, so a new one cannot be missed: the derived
    // `==` is exact for all but `Float8` (a `Decimal` compares mantissa
    // and scale, so 1.5 and 1.50 differ).
    match (kept, resolved) {
        (Value::Float8(kept), Value::Float8(resolved)) => kept.0.to_bits() == resolved.0.to_bits(),
        (
            Value::Int32(_)
            | Value::Int64(_)
            | Value::Varchar(_)
            | Value::Char(_)
            | Value::Bytes(_)
            | Value::Decimal(_)
            | Value::Timestamp(_)
            | Value::Boolean(_)
            | Value::Null
            | Value::Date(_)
            | Value::Float8(_),
            _,
        ) => kept == resolved,
    }
}

/// One cached statement.
pub struct PlanEntry {
    sql: Box<str>,
    config: u64,
    version: u64,
    pub logical: LogicalPlan,
    physical: Mutex<Option<Arc<CachedPhysical>>>,
}

impl PlanEntry {
    /// `version` is the schema version read BEFORE the statement was bound.
    pub fn new(sql: &str, config: u64, version: u64, logical: LogicalPlan) -> Self {
        Self {
            sql: sql.into(),
            config,
            version,
            logical,
            physical: Mutex::new(None),
        }
    }

    /// The kept plan. It and its scalar values are one immutable value, so
    /// an execution compares its values with those the plan was made from,
    /// whatever another session keeps meanwhile.
    pub fn physical(&self) -> Option<Arc<CachedPhysical>> {
        self.physical.lock().clone()
    }

    /// Keep `physical`, in place of any plan kept before: the latest plan's
    /// scalar values are the likeliest at the next execution (DB-96). Two
    /// sessions racing on one entry each keep a plan that is valid for the
    /// values kept with it.
    pub fn set_physical(&self, physical: CachedPhysical) {
        *self.physical.lock() = Some(Arc::new(physical));
    }
}

/// Counters, readable by tests and benches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PlanCacheStats {
    /// Lookups that found a valid entry.
    pub hits: u64,
    /// Lookups that found nothing valid (this includes statements that are
    /// never cached, such as DDL, because the shape is known only after bind).
    pub misses: u64,
    /// Lookups that found an entry of an older schema version.
    pub invalidations: u64,
}

#[derive(Default)]
pub struct PlanCache {
    entries: Mutex<HashMap<u64, Arc<PlanEntry>>>,
    hits: AtomicU64,
    misses: AtomicU64,
    invalidations: AtomicU64,
}

fn slot_of(sql: &str, config: u64) -> u64 {
    let mut hasher = DefaultHasher::new();
    (sql, config).hash(&mut hasher);
    hasher.finish()
}

impl PlanCache {
    /// The entry for `sql` under `config` if it was made at `version`.
    /// `version` is the catalog's schema version, read by the caller now.
    pub fn get(&self, sql: &str, config: u64, version: u64) -> Option<Arc<PlanEntry>> {
        let slot = slot_of(sql, config);
        let mut entries = self.entries.lock();
        let found = match entries.get(&slot) {
            // The slot is a hash: the text and the config must match too.
            Some(entry) if &*entry.sql == sql && entry.config == config => Some(entry.clone()),
            _ => None,
        };
        match found {
            Some(entry) if entry.version == version => {
                self.hits.fetch_add(1, Ordering::Relaxed);
                Some(entry)
            }
            Some(_) => {
                entries.remove(&slot);
                self.invalidations.fetch_add(1, Ordering::Relaxed);
                self.misses.fetch_add(1, Ordering::Relaxed);
                None
            }
            None => {
                self.misses.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    pub fn insert(&self, entry: Arc<PlanEntry>) {
        assert!(entry.sql.len() <= PLAN_CACHE_SQL_BYTES_MAX);
        let slot = slot_of(&entry.sql, entry.config);
        let mut entries = self.entries.lock();
        if entries.len() >= PLAN_CACHE_ENTRIES_MAX && !entries.contains_key(&slot) {
            entries.clear();
        }
        entries.insert(slot, entry);
        assert!(entries.len() <= PLAN_CACHE_ENTRIES_MAX);
    }

    pub fn stats(&self) -> PlanCacheStats {
        PlanCacheStats {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            invalidations: self.invalidations.load(Ordering::Relaxed),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A hash of everything that makes two planners plan differently: the kind
/// and its parameters. Two planners with the same fingerprint plan alike.
pub fn planner_fingerprint(planner: &Planner) -> u64 {
    let mut hasher = DefaultHasher::new();
    planner.name().hash(&mut hasher);
    match planner {
        Planner::RuleBased(_) => {}
        Planner::Selinger(p) => {
            p.time_budget_ms.hash(&mut hasher);
            format!("{:?}", p.cost_model).hash(&mut hasher);
        }
        Planner::VolcanoMemo(p) => format!("{:?}", p.cost_model).hash(&mut hasher),
    }
    hasher.finish()
}

/// Whether a bound statement may be cached: the reads and writes whose
/// bound plan is a function of the text and the schema.
pub fn is_cacheable_shape(logical: &LogicalPlan) -> bool {
    matches!(
        logical,
        LogicalPlan::Select { .. }
            | LogicalPlan::Insert { .. }
            | LogicalPlan::Update { .. }
            | LogicalPlan::Delete { .. }
    )
}

/// Whether the physical plan of a cacheable statement may be kept: not an
/// INSERT (see the module docs).
pub fn keeps_physical(logical: &LogicalPlan) -> bool {
    matches!(
        logical,
        LogicalPlan::Select { .. } | LogicalPlan::Update { .. } | LogicalPlan::Delete { .. }
    )
}
