//! `build_executor` — compile a `PhysOp` IR into a Volcano pull-operator tree.
//!
//! This is the build half of the `Volcano` `ExecutionModel`: it walks a
//! model-neutral [`PhysOp`] plan and constructs the concrete
//! `Box<dyn Executor>` tree the pull driver runs. All the table/index handle
//! resolution and predicate/expression compilation that used to live inline
//! in the planner lives here — the planner emits data, the builder makes it
//! runnable.
//!
//! Engine generics live on the builder (it constructs `Table<E, RowLayout>`);
//! the IR stays monomorphic. User and system tables are `RowLayout` in V2.

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;

use crate::catalog::{Catalog, Schema};
use crate::common::{Error, Result};
use crate::execution::batch::{build_batch, Batch, BatchToRow};
use crate::execution::operators::derived_scan::{SharedChild, SharedPlan};
use crate::execution::operators::recursive_union::{StepSource, WorkSlot};
use crate::execution::{
    AggregateFn, Compute, Delete, DerivedScan, Executor, Filter, HashAggregate, HashJoin,
    IndexNestedLoopJoin, IndexScan, Insert, JoinPredicate, KeptHashTable, KeptScans, KeyFn, Limit,
    MergeJoin, NestedLoopJoin, OneRow, PkLookup, Projection, RecursiveUnion, SeqScan, SetExpr,
    Sort, SortDir, Tuple, Update, WorkTableScan,
};
use crate::layout::RowLayout;
use crate::sql::ir::expr::{
    contains_correlated, new_correlated_fault, CorrelatedEvaluator, Expression, InSubquerySet,
    Predicate,
};
use crate::sql::ir::logical::{AggregateSpec, JoinKind, OrderDir};
use crate::sql::ir::physical::PhysOp;
use crate::storage::StorageEngine;
use crate::table::{IndexHandle, Table};
use crate::types::Value;

/// A resolved `RowLayout` table handle paired with its index handles.
type ResolvedTable<E> = (Arc<Table<E, RowLayout>>, Vec<IndexHandle>);

/// Where the builder finds tables. The catalog is the usual source; a
/// recursive step (SQL-6) is rebuilt every round and so reads from an owned
/// record of what round one resolved. `dyn` keeps `build_executor` from being
/// instantiated once per nesting level of recursive queries.
pub(crate) trait TableSource {
    /// The schema and index handles of table `name`.
    fn resolve(&self, name: &str) -> Result<(Arc<Schema>, Vec<IndexHandle>)>;

    /// The schema of table `name`, for a reader that needs no index.
    fn schema(&self, name: &str) -> Result<Arc<Schema>> {
        Ok(self.resolve(name)?.0)
    }

    /// The rows a `WorkTableScan` reads; only a recursive step has them.
    fn work_slot(&self) -> Result<WorkSlot> {
        Err(Error::Internal(
            "WorkTableScan built outside a recursive step".into(),
        ))
    }

    /// Where the semi or anti join named `key` keeps its hash table for the
    /// rest of the statement (DB-60). Only the rounds of a recursive step
    /// have one: there the step is rebuilt every round, while the join's
    /// inner table cannot change within the statement.
    fn kept_hash_table(&self, _key: &str) -> Option<KeptHashTable> {
        None
    }

    /// Where a recursive step keeps the rows of its base table scans for the
    /// rest of the statement (DB-76); `None` where a scan reads its table
    /// each time it is built.
    fn kept_scans(&self) -> Option<&KeptScans> {
        None
    }

    /// The statement's store of derived table results (DB-62). Only the
    /// source a SELECT's execution builds through has one; a recursive
    /// step's sources and a correlated subquery's `TableCache` do not.
    fn derived_store(&self) -> Option<Arc<DerivedStore>> {
        None
    }

    /// The key under which the derived plan `subplan` (the body of a
    /// `DerivedScan` of the plan being built) is shared, or `None` when each
    /// use runs it. Only a source with a store gives one (DB-69).
    fn shared_plan_key(&self, _subplan: &PhysOp) -> Option<Vec<u8>> {
        None
    }
}

impl<CatE: StorageEngine> TableSource for Catalog<CatE> {
    fn resolve(&self, name: &str) -> Result<(Arc<Schema>, Vec<IndexHandle>)> {
        let schema = self.get_table(name)?;
        let indexes = self.indexes_for_table(schema.table_id, &schema)?;
        Ok((schema, indexes))
    }

    // The schema alone is in memory; the index list is a catalog read.
    fn schema(&self, name: &str) -> Result<Arc<Schema>> {
        self.get_table(name)
    }
}

/// A table's schema and index handles, as `TableSource::resolve` gives them.
type TableFacts = (Arc<Schema>, Vec<IndexHandle>);

/// The tables a correlated subquery's kept plan reads (DB-57): each is
/// resolved through the catalog on its first use and kept for the rest of
/// the statement, so the catalog's index list is read once per statement,
/// not once per outer row. The map holds at most the plan's distinct table
/// names. The catalog cannot change under one statement.
pub struct TableCache<CatE: StorageEngine> {
    catalog: Arc<Catalog<CatE>>,
    tables: Mutex<HashMap<String, TableFacts>>,
}

impl<CatE: StorageEngine> TableCache<CatE> {
    pub fn new(catalog: Arc<Catalog<CatE>>) -> Self {
        Self {
            catalog,
            tables: Mutex::new(HashMap::new()),
        }
    }
}

impl<CatE: StorageEngine> TableSource for TableCache<CatE> {
    fn resolve(&self, name: &str) -> Result<TableFacts> {
        if let Some(resolved) = self.tables.lock().get(name) {
            return Ok(resolved.clone());
        }
        let resolved = self.catalog.resolve(name)?;
        self.tables
            .lock()
            .insert(name.to_string(), resolved.clone());
        Ok(resolved)
    }
}

/// Most rows the store of one statement holds, over all its entries: 2^20.
/// A result that does not fit is not stored, and each use runs its plan.
pub(crate) const MAX_STORED_DERIVED_ROWS: usize = 1 << 20;

/// What the store of one statement execution holds.
#[derive(Default)]
struct StoreState {
    /// Every table the statement resolved, for the uses built late.
    tables: HashMap<String, TableFacts>,
    /// The keys of the derived plans whose first use is built.
    built: std::collections::HashSet<Vec<u8>>,
    /// The complete result of each derived plan that has run, by key.
    rows: HashMap<Vec<u8>, StoredResult>,
    /// The rows in `rows`, at most `MAX_STORED_DERIVED_ROWS`.
    stored_row_count: usize,
    /// Whether the recursive steps of the statement keep their base table
    /// scans (DB-76).
    keep_base_scans: bool,
    /// The id of each derived plan's key that a larger plan's key holds in
    /// its place (DB-69). Equal keys get one id for the whole statement.
    interned: HashMap<Vec<u8>, u32>,
    /// How many `DerivedScan`s of the statement's plan have each key. A key
    /// of one use is not shared: nothing would read its rows again.
    uses: HashMap<Vec<u8>, usize>,
}

/// The complete result of a derived plan in the store, in the form its
/// producer gave it: rows from a row operator, flat batches from a batch
/// operator (DB-94). A reader of the other form converts.
#[derive(Clone)]
pub(crate) enum StoredResult {
    Rows(Arc<Vec<Tuple>>),
    Batches(Arc<Vec<Batch>>),
}

impl StoredResult {
    pub(crate) fn row_count(&self) -> usize {
        match self {
            StoredResult::Rows(rows) => rows.len(),
            StoredResult::Batches(batches) => batches.iter().map(Batch::row_count).sum(),
        }
    }
}

/// The results of the derived tables of one statement execution (DB-62).
/// A derived plan's key is the bincode encoding of its plan, in which each
/// derived table nested in it stands as a placeholder that holds the id of
/// that table's own key (DB-69). `PhysOp` round-trips through serde exactly
/// (floats by their bits, text by its bytes), and ids are equal only for
/// equal keys, so by induction on the nesting two plans with equal keys are
/// equal plans, every literal included.
///
/// It is also the table source of a use built late: such a use has the plan
/// of a use built earlier, whose build resolved its tables through
/// `SharingSource`, which records them here. (A derived table inside that
/// plan that was itself built late has the plan of an earlier first build,
/// whose tables were recorded the same way.)
pub struct DerivedStore {
    state: Mutex<StoreState>,
}

impl DerivedStore {
    /// An empty store, for a test that shares plans by hand.
    #[cfg(test)]
    pub(crate) fn for_test() -> Arc<DerivedStore> {
        Arc::new(DerivedStore {
            state: Mutex::new(StoreState::default()),
        })
    }

    pub(crate) fn keeps_base_scans(&self) -> bool {
        self.state.lock().keep_base_scans
    }

    /// Mark `key` built; true for its first use only.
    fn first_build(&self, key: &[u8]) -> bool {
        self.state.lock().built.insert(key.to_vec())
    }

    /// The complete result of the plan with `key`, if a use has stored it.
    pub(crate) fn rows(&self, key: &[u8]) -> Option<StoredResult> {
        self.state.lock().rows.get(key).cloned()
    }

    /// Store the complete result of the plan with `key`, unless its rows
    /// pass the store's bound. Only a materialization that ran to its end
    /// calls this.
    pub(crate) fn offer(&self, key: &[u8], result: StoredResult) {
        let row_count = result.row_count();
        let mut state = self.state.lock();
        assert!(!state.rows.contains_key(key), "a stored plan ran again");
        if state.stored_row_count + row_count > MAX_STORED_DERIVED_ROWS {
            return;
        }
        state.stored_row_count += row_count;
        state.rows.insert(key.to_vec(), result);
    }
}

/// The keys of the derived plans of one plan value, by the address of each
/// `DerivedScan`'s subplan. An address stands for its node only while the
/// plan lives, so each plan value has its own memo.
#[derive(Default)]
struct KeyMemo(Mutex<HashMap<usize, Option<Vec<u8>>>>);

impl DerivedStore {
    /// Compute the keys of every derived plan in `plan` (a `DerivedScan`'s
    /// subplan, or a whole plan) into `memo`, each node once. `count` adds
    /// the uses to the store's count.
    fn analyze(&self, plan: &PhysOp, memo: &KeyMemo, count: bool) {
        let mut state = self.state.lock();
        let StoreState { interned, uses, .. } = &mut *state;
        let mut analysis = ShareAnalysis {
            interned,
            memo: memo.0.lock(),
            uses: count.then_some(uses),
        };
        let mut work = plan.clone();
        analysis.walk(plan, &mut work);
    }

    /// The key of the derived plan `subplan`, for a use to share, or `None`
    /// when it must run at each use or is the only use.
    fn plan_key(&self, subplan: &PhysOp, memo: &KeyMemo) -> Option<Vec<u8>> {
        let address = subplan as *const PhysOp as usize;
        if !memo.0.lock().contains_key(&address) {
            // A plan not seen up front (the body of a derived plan built
            // late): its keys are computed now, without counting uses.
            let mut state = self.state.lock();
            let mut analysis = ShareAnalysis {
                interned: &mut state.interned,
                memo: memo.0.lock(),
                uses: None,
            };
            let mut work = subplan.clone();
            analysis.walk(subplan, &mut work);
            analysis.record(subplan, &work);
        }
        let key = memo.0.lock().get(&address).cloned().flatten()?;
        (self.state.lock().uses.get(&key) != Some(&1)).then_some(key)
    }
}

/// The table source of a derived plan built late: resolves through the
/// store's record of the tables, and has its own key memo, because the plan
/// it builds is a copy.
struct LateSource {
    store: Arc<DerivedStore>,
    memo: KeyMemo,
}

impl TableSource for LateSource {
    fn resolve(&self, name: &str) -> Result<TableFacts> {
        self.store
            .state
            .lock()
            .tables
            .get(name)
            .cloned()
            .ok_or_else(|| {
                Error::Internal(format!(
                    "a shared derived plan reads table '{name}' that no earlier build did"
                ))
            })
    }

    fn derived_store(&self) -> Option<Arc<DerivedStore>> {
        Some(self.store.clone())
    }

    fn shared_plan_key(&self, subplan: &PhysOp) -> Option<Vec<u8>> {
        self.store.plan_key(subplan, &self.memo)
    }
}

/// The table source of one SELECT's execution (DB-62): resolves through
/// `parent` and records each table in a store that lives as long as it.
pub(crate) struct SharingSource<'a> {
    parent: &'a dyn TableSource,
    store: Arc<DerivedStore>,
    memo: KeyMemo,
}

/// What `DerivedStore::analyze` leaves in a fresh store for one plan value
/// (DB-96): the interned ids, the use counts and the key memo. The walk
/// reads the plan and nothing else (no table, no row, no session state), so
/// these are a function of the plan, and the plan cache keeps them with a
/// kept plan. Each execution starts its store from a copy, so it starts
/// exactly as a fresh analysis would leave it. The memo is by node address:
/// the keys are for the one plan value they were computed from.
#[derive(Clone)]
pub struct ShareKeys {
    plan_address: usize,
    interned: HashMap<Vec<u8>, u32>,
    uses: HashMap<Vec<u8>, usize>,
    memo: HashMap<usize, Option<Vec<u8>>>,
}

impl ShareKeys {
    pub fn of(plan: &PhysOp) -> ShareKeys {
        let store = DerivedStore {
            state: Mutex::new(StoreState::default()),
        };
        let memo = KeyMemo::default();
        store.analyze(plan, &memo, true);
        let state = store.state.into_inner();
        assert!(state.tables.is_empty() && state.rows.is_empty() && state.built.is_empty());
        ShareKeys {
            plan_address: plan as *const PhysOp as usize,
            interned: state.interned,
            uses: state.uses,
            memo: memo.0.into_inner(),
        }
    }
}

impl<'a> SharingSource<'a> {
    /// A source for the execution of `plan`: its derived tables' keys and
    /// use counts are computed here, once (DB-69), or copied from `keys`,
    /// computed before from this same plan value (DB-96).
    pub(crate) fn new(
        parent: &'a dyn TableSource,
        plan: &PhysOp,
        keep_base_scans: bool,
        keys: Option<&ShareKeys>,
    ) -> Self {
        let keys = match keys {
            Some(keys) => keys.clone(),
            None => ShareKeys::of(plan),
        };
        assert_eq!(
            keys.plan_address, plan as *const PhysOp as usize,
            "share keys of another plan value"
        );
        Self {
            parent,
            store: Arc::new(DerivedStore {
                state: Mutex::new(StoreState {
                    keep_base_scans,
                    interned: keys.interned,
                    uses: keys.uses,
                    ..StoreState::default()
                }),
            }),
            memo: KeyMemo(Mutex::new(keys.memo)),
        }
    }
}

impl TableSource for SharingSource<'_> {
    fn resolve(&self, name: &str) -> Result<TableFacts> {
        let resolved = self.parent.resolve(name)?;
        let mut state = self.store.state.lock();
        state.tables.insert(name.to_string(), resolved.clone());
        Ok(resolved)
    }

    // The push model's own scans need no index list, as with the catalog.
    fn schema(&self, name: &str) -> Result<Arc<Schema>> {
        self.parent.schema(name)
    }

    fn derived_store(&self) -> Option<Arc<DerivedStore>> {
        Some(self.store.clone())
    }

    fn shared_plan_key(&self, subplan: &PhysOp) -> Option<Vec<u8>> {
        self.store.plan_key(subplan, &self.memo)
    }
}

/// The key of a derived plan whose result every equal plan of the statement
/// may share, or `None` when it must run at each use (DB-62): it reads an
/// enclosing row or a statement slot (`OuterRef`, `Parameter`, a subquery
/// slot, a correlated form), a work table it does not own, calls a volatile
/// function, or writes. The walk is over the plan's serde form, so it sees
/// every expression of every operator; a name in a text literal can only
/// refuse a plan, never admit one. A plan that cannot be encoded (a decimal
/// wider than 18 digits) is not shared.
///
/// DB-69: a derived table nested in the plan is cut out of it before the
/// plan is encoded and walked, and stands in it as a placeholder of its own
/// key's id and flags. So each node is encoded and walked once, however
/// deep the nesting.
#[cfg(test)]
fn share_key(plan: &PhysOp) -> Option<Vec<u8>> {
    share_keys(&[plan]).remove(0)
}

/// `share_key` of each plan, as one statement's store gives them: the ids
/// of nested keys are shared among the plans.
#[cfg(test)]
fn share_keys(plans: &[&PhysOp]) -> Vec<Option<Vec<u8>>> {
    let mut interned = HashMap::new();
    let memo = KeyMemo::default();
    let mut analysis = ShareAnalysis {
        interned: &mut interned,
        memo: memo.0.lock(),
        uses: None,
    };
    plans
        .iter()
        .map(|plan| {
            let mut work = (*plan).clone();
            analysis.walk(plan, &mut work);
            analysis.record(plan, &work);
            analysis.memo[&(*plan as *const PhysOp as usize)].clone()
        })
        .collect()
}

/// The start of the table name of a placeholder (see `ShareAnalysis`). A
/// real table name has no NUL.
const PLACEHOLDER: &str = "\0derived:";

/// What the walk of a plan finds in it.
#[derive(Default)]
struct Flags {
    /// A node that must run at each use, or a plan that cannot be encoded.
    forbidden: bool,
    /// A `WorkTableScan` that no `RecursiveUnion` step of the plan encloses.
    free_work_table: bool,
}

/// The keys of the derived plans of one plan value (DB-69): `walk` visits
/// the plan's nodes in post-order, in a copy of the plan, and cuts each
/// `DerivedScan`'s subplan out of the copy once its key is known, leaving a
/// placeholder `SeqScan` that names the key's id and flags.
struct ShareAnalysis<'a> {
    interned: &'a mut HashMap<Vec<u8>, u32>,
    memo: parking_lot::MutexGuard<'a, HashMap<usize, Option<Vec<u8>>>>,
    /// `Some` to count each shareable key's uses.
    uses: Option<&'a mut HashMap<Vec<u8>, usize>>,
}

impl ShareAnalysis<'_> {
    /// `work` is a copy of `plan`. Both are visited in the same order.
    fn walk(&mut self, plan: &PhysOp, work: &mut PhysOp) {
        assert_eq!(
            std::mem::discriminant(plan),
            std::mem::discriminant(&*work),
            "the copy of a plan has the plan's shape"
        );
        let (children, work_children) = (child_plans(plan), child_plans_mut(work));
        assert_eq!(children.len(), work_children.len());
        for (child, work_child) in children.into_iter().zip(work_children) {
            self.walk(child, work_child);
        }
        if let (
            PhysOp::DerivedScan { subplan, .. },
            PhysOp::DerivedScan {
                subplan: work_subplan,
                ..
            },
        ) = (plan, work)
        {
            let placeholder = self.record(subplan, work_subplan);
            **work_subplan = placeholder;
        }
    }

    /// Record the key of the derived plan `subplan`, whose copy `shell` has
    /// its nested derived plans cut out. Gives the placeholder for it.
    fn record(&mut self, subplan: &PhysOp, shell: &PhysOp) -> PhysOp {
        let mut flags = Flags::default();
        let encoded = match serde_json::to_value(shell) {
            Ok(tree) => {
                scan_for_flags(&tree, false, &mut flags);
                bincode::serialize(shell).ok()
            }
            Err(_) => None,
        };
        let key = encoded.filter(|_| !flags.forbidden);
        let id = match &key {
            Some(key) => {
                let next = u32::try_from(self.interned.len()).expect("fewer than 2^32 keys");
                *self.interned.entry(key.clone()).or_insert(next)
            }
            None => {
                flags.forbidden = true;
                u32::MAX
            }
        };
        let shared = key.filter(|_| !flags.free_work_table);
        if let (Some(key), Some(uses)) = (&shared, &mut self.uses) {
            *uses.entry(key.clone()).or_insert(0) += 1;
        }
        self.memo.insert(subplan as *const PhysOp as usize, shared);
        PhysOp::SeqScan {
            table: format!(
                "{PLACEHOLDER}{id}:{}:{}",
                u8::from(flags.forbidden),
                u8::from(flags.free_work_table)
            ),
        }
    }
}

/// The plans a node reads from, in field order. Every variant is named, so
/// a new one cannot be missed. A plan inside an expression is not a child:
/// it stays in its node's encoding, which costs time and not exactness.
fn child_plans(plan: &PhysOp) -> Vec<&PhysOp> {
    match plan {
        PhysOp::SeqScan { .. }
        | PhysOp::IndexScan { .. }
        | PhysOp::PkLookup { .. }
        | PhysOp::Insert { .. }
        | PhysOp::OneRow
        | PhysOp::WorkTableScan { .. } => vec![],
        PhysOp::DerivedScan { subplan: input, .. }
        | PhysOp::Filter { input, .. }
        | PhysOp::Projection { input, .. }
        | PhysOp::Compute { input, .. }
        | PhysOp::IndexNestedLoopJoin { outer: input, .. }
        | PhysOp::HashAggregate { input, .. }
        | PhysOp::Sort { input, .. }
        | PhysOp::Limit { input, .. }
        | PhysOp::Update { input, .. }
        | PhysOp::Delete { input, .. }
        | PhysOp::TableFunctionScan { input, .. }
        | PhysOp::RowNumber { input, .. } => vec![input],
        PhysOp::NestedLoopJoin { outer, inner, .. } | PhysOp::HashJoin { outer, inner, .. } => {
            vec![outer, inner]
        }
        PhysOp::MergeJoin { left, right, .. } => vec![left, right],
        PhysOp::RecursiveUnion { start, step, .. } => vec![start, step],
        PhysOp::UnionAll { inputs } => inputs.iter().collect(),
    }
}

/// `child_plans`, mutable; the same nodes in the same order.
fn child_plans_mut(plan: &mut PhysOp) -> Vec<&mut PhysOp> {
    match plan {
        PhysOp::SeqScan { .. }
        | PhysOp::IndexScan { .. }
        | PhysOp::PkLookup { .. }
        | PhysOp::Insert { .. }
        | PhysOp::OneRow
        | PhysOp::WorkTableScan { .. } => vec![],
        PhysOp::DerivedScan { subplan: input, .. }
        | PhysOp::Filter { input, .. }
        | PhysOp::Projection { input, .. }
        | PhysOp::Compute { input, .. }
        | PhysOp::IndexNestedLoopJoin { outer: input, .. }
        | PhysOp::HashAggregate { input, .. }
        | PhysOp::Sort { input, .. }
        | PhysOp::Limit { input, .. }
        | PhysOp::Update { input, .. }
        | PhysOp::Delete { input, .. }
        | PhysOp::TableFunctionScan { input, .. }
        | PhysOp::RowNumber { input, .. } => vec![input],
        PhysOp::NestedLoopJoin { outer, inner, .. } | PhysOp::HashJoin { outer, inner, .. } => {
            vec![outer, inner]
        }
        PhysOp::MergeJoin { left, right, .. } => vec![left, right],
        PhysOp::RecursiveUnion { start, step, .. } => vec![start, step],
        PhysOp::UnionAll { inputs } => inputs.iter_mut().collect(),
    }
}

/// The walk of `record`; `in_step` is true inside the step of a recursive
/// union of the plan, where a `WorkTableScan` reads that union's own rows.
/// Recursion is bounded by the plan's depth, which the binder bounds.
fn scan_for_flags(node: &serde_json::Value, in_step: bool, flags: &mut Flags) {
    use serde_json::Value as Json;
    match node {
        // `?next_value` (a serial default) is volatile, as `nextval` is in
        // Postgres. `now()` and `version()` are stable within a statement;
        // every other function is immutable.
        Json::String(text) if text == "NextValue" => flags.forbidden = true,
        // A cut-out derived plan: it counts as the nodes it held.
        Json::String(text) if text.starts_with(PLACEHOLDER) => {
            match text[PLACEHOLDER.len()..].split(':').collect::<Vec<_>>()[..] {
                [_, forbidden, free_work_table] => {
                    flags.forbidden |= forbidden != "0";
                    flags.free_work_table |= free_work_table != "0" && !in_step;
                }
                _ => flags.forbidden = true,
            }
        }
        Json::Array(items) => items
            .iter()
            .for_each(|item| scan_for_flags(item, in_step, flags)),
        Json::Object(fields) => {
            for (name, value) in fields {
                match name.as_str() {
                    "OuterRef" | "Parameter" | "SubqueryResult" | "InSubquery"
                    | "CorrelatedScalar" | "CorrelatedExists" | "Insert" | "Update" | "Delete" => {
                        flags.forbidden = true;
                    }
                    "WorkTableScan" => flags.free_work_table |= !in_step,
                    "RecursiveUnion" => match value {
                        Json::Object(union) => union.iter().for_each(|(field, part)| {
                            scan_for_flags(part, in_step || field.as_str() == "step", flags);
                        }),
                        _ => flags.forbidden = true,
                    },
                    _ => scan_for_flags(value, in_step, flags),
                }
            }
        }
        Json::String(_) | Json::Null | Json::Bool(_) | Json::Number(_) => {}
    }
}

/// The values of a lookup's keys, which are literals by build time: a kept
/// plan's outer-valued keys are bound before it is built (DB-57).
fn literal_keys(keys: &[Expression]) -> Result<Vec<Value>> {
    keys.iter()
        .map(|key| match key {
            Expression::Literal(value) => Ok(value.clone()),
            other => Err(Error::Internal(format!(
                "a lookup key reached the builder unbound: {other}"
            ))),
        })
        .collect()
}

/// Compile a physical plan into a runnable pull-operator tree, with no
/// materialized subquery sets or correlated evaluators — a test convenience for
/// plans that carry no `InSubquery` / correlated form. Production callers go
/// through the model, which threads both into `build_executor_with_subqueries`.
#[cfg(test)]
pub(crate) fn build_executor<E, CatE>(
    plan: &PhysOp,
    engine: &Arc<E>,
    catalog: &Catalog<CatE>,
) -> Result<Box<dyn Executor>>
where
    E: StorageEngine + 'static,
    CatE: StorageEngine,
{
    build_executor_with_subqueries(plan, engine, catalog, &[], &[])
}

type TuplePredicate = Box<dyn Fn(&Tuple) -> bool + Send>;

/// Compile a join's ON (or hash-join residual) with the statement's
/// materialized `InSubquery` sets, so an uncorrelated IN / EXISTS / scalar
/// subquery in it runs. A correlated form in an ON has no per-row evaluator
/// path here, so it is refused with an error instead of reaching a
/// compile-time panic (DB-46).
fn compile_join_predicate(
    predicate: &Predicate,
    subqueries: &[InSubquerySet],
) -> Result<TuplePredicate> {
    check_join_on(predicate)?;
    Ok(predicate.clone().compile_with_subqueries(subqueries))
}

/// A join ON the executor can run: no correlated subquery.
pub(crate) fn check_join_on(predicate: &Predicate) -> Result<()> {
    if contains_correlated(predicate) {
        return Err(Error::SqlParse(
            "a correlated subquery in a join ON is not supported".to_string(),
        ));
    }
    Ok(())
}

/// Compile a physical plan into a runnable pull-operator tree. Recurses into
/// child plans; resolves table/index names against `catalog`; re-compiles
/// `Predicate`/`Expression` ASTs into the closures operators drive per tuple.
/// `subqueries` are the statement's materialized `InSubquery` sets (empty
/// unless the plan filters on an uncorrelated IN/EXISTS subquery); `correlated`
/// its per-outer-row correlated evaluators (H4c, empty unless the plan filters
/// on a correlated EXISTS / scalar). A `Filter` carrying a correlated form
/// compiles through `compile_correlated` with a shared fault cell it also holds,
/// surfacing a correlated evaluation error loudly.
pub(crate) fn build_executor_with_subqueries<E>(
    plan: &PhysOp,
    engine: &Arc<E>,
    catalog: &dyn TableSource,
    subqueries: &[InSubquerySet],
    correlated: &[CorrelatedEvaluator],
) -> Result<Box<dyn Executor>>
where
    E: StorageEngine + 'static,
{
    build_operator(plan, engine, catalog, subqueries, correlated, Form::Row)
}

/// The sort keys of a plan, in the row sort's form; shared with the batch
/// form.
pub(crate) fn sort_keys(keys: &[(usize, OrderDir)]) -> Vec<(usize, SortDir)> {
    keys.iter()
        .map(|&(col, dir)| match dir {
            OrderDir::Asc => (col, SortDir::Asc),
            OrderDir::Desc => (col, SortDir::Desc),
        })
        .collect()
}

/// The form the builder gives the operators of a plan.
#[derive(Clone, Copy)]
pub(crate) enum Form {
    /// Row operators (Volcano, and the row parts of Push).
    Row,
    /// Batch operators (`ExecModel::Batch`): each operator is a batch
    /// operator, given to a row operator through `BatchToRow` (DB-79).
    Batch,
}

/// `plan` as a row operator, its operators in `form`.
pub(crate) fn build_child<E>(
    plan: &PhysOp,
    engine: &Arc<E>,
    catalog: &dyn TableSource,
    subqueries: &[InSubquerySet],
    correlated: &[CorrelatedEvaluator],
    form: Form,
) -> Result<Box<dyn Executor>>
where
    E: StorageEngine + 'static,
{
    match form {
        Form::Row => build_operator(plan, engine, catalog, subqueries, correlated, Form::Row),
        Form::Batch => Ok(Box::new(BatchToRow::new(build_batch(
            plan, engine, catalog, subqueries, correlated,
        )?))),
    }
}

/// The row operator of `plan`'s root, with its children in `form`.
pub(crate) fn build_operator<E>(
    plan: &PhysOp,
    engine: &Arc<E>,
    catalog: &dyn TableSource,
    subqueries: &[InSubquerySet],
    correlated: &[CorrelatedEvaluator],
    form: Form,
) -> Result<Box<dyn Executor>>
where
    E: StorageEngine + 'static,
{
    let build_executor = |plan: &PhysOp, engine: &Arc<E>, catalog: &dyn TableSource| {
        build_child(plan, engine, catalog, subqueries, correlated, form)
    };
    match plan {
        PhysOp::SeqScan { table } => {
            let (tbl, _indexes) = resolve_table(table, engine, catalog)?;
            match catalog.kept_scans() {
                Some(kept) => Ok(Box::new(kept.scan(table, &*tbl)?)),
                None => Ok(Box::new(SeqScan::new(&*tbl)?)),
            }
        }
        PhysOp::IndexScan {
            table,
            index,
            prefix,
        } => {
            let (tbl, indexes) = resolve_table(table, engine, catalog)?;
            let handle = find_index(&indexes, index)?;
            Ok(Box::new(IndexScan::new(
                &*tbl,
                &handle,
                &literal_keys(prefix)?,
            )?))
        }
        PhysOp::PkLookup { table, pk } => {
            let (tbl, _indexes) = resolve_table(table, engine, catalog)?;
            Ok(Box::new(PkLookup::new(&*tbl, &literal_keys(pk)?)?))
        }
        PhysOp::DerivedScan {
            alias,
            subplan,
            schema,
        } => {
            // A derived table (H4a): build the subplan's executor and wrap it
            // in a DerivedScan carrying the alias-named output schema. No
            // catalog lookup — the schema travels in the IR (a derived table
            // has no catalog entry).
            let build = move |plan: &PhysOp,
                              engine: &Arc<E>,
                              source: &dyn TableSource,
                              subqueries: &[InSubquerySet],
                              correlated: &[CorrelatedEvaluator]| {
                build_child(plan, engine, source, subqueries, correlated, form)
            };
            let (child, shared) =
                derived_child(subplan, engine, catalog, subqueries, correlated, build)?;
            Ok(Box::new(DerivedScan::shared(
                alias.clone(),
                schema.clone(),
                child,
                shared,
            )))
        }
        PhysOp::Filter { input, predicate } => {
            let child = build_executor(input, engine, catalog)?;
            // A Filter, a Compute and an Update's SET values can carry an
            // `InSubquery` or a correlated form (the latter two compile through
            // `Expression::compile_value`). Route per-PREDICATE, not per-statement: a plain predicate
            // (no correlated form) compiles the faultless plain path even inside
            // a correlated statement, so it never locks the shared fault mutex
            // per row (Q2's several plain per-relation Filters). Only a predicate
            // that actually carries a `CorrelatedExists` / `CorrelatedScalar`
            // compiles through `compile_correlated`, which captures a fresh shared
            // fault cell the Filter also holds so a correlated evaluation error
            // surfaces loudly.
            if correlated.is_empty() || !contains_correlated(predicate) {
                Ok(Box::new(Filter::from_boxed(
                    child,
                    predicate.clone().compile_with_subqueries(subqueries),
                )))
            } else {
                let fault = new_correlated_fault();
                let closure = predicate
                    .clone()
                    .compile_correlated(subqueries, correlated, &fault);
                Ok(Box::new(Filter::from_boxed_correlated(
                    child, closure, fault,
                )))
            }
        }
        PhysOp::Projection { input, cols } => {
            let child = build_executor(input, engine, catalog)?;
            Ok(Box::new(Projection::new(child, cols.clone())?))
        }
        PhysOp::Compute { input, exprs } => {
            let child = build_executor(input, engine, catalog)?;
            Ok(Box::new(Compute::with_subqueries(
                child,
                exprs.clone(),
                subqueries,
                correlated,
            )?))
        }
        PhysOp::NestedLoopJoin {
            outer,
            inner,
            on,
            kind,
        } => {
            let outer_ex = build_executor(outer, engine, catalog)?;
            let inner_ex = build_executor(inner, engine, catalog)?;
            // Reconstruct the join predicate over the concatenated
            // `outer || inner` tuple — column indices are tuple-global because
            // joins are lowered in textual order. `None` is a cross product.
            // Under LEFT OUTER this is the FULL ON (R1): the whole predicate
            // gates the match, and the operator pads unmatched outer rows.
            let pred_fn: JoinPredicate = match on {
                Some(p) => {
                    let f = compile_join_predicate(p, subqueries)?;
                    Box::new(move |outer, inner| {
                        let mut combined = outer.clone();
                        combined.extend_from_slice(inner);
                        f(&combined)
                    })
                }
                None => Box::new(|_, _| true),
            };
            match kind {
                JoinKind::Inner => Ok(Box::new(NestedLoopJoin::new(outer_ex, inner_ex, pred_fn)?)),
                JoinKind::LeftOuter => Ok(Box::new(NestedLoopJoin::new_left_outer(
                    outer_ex, inner_ex, pred_fn,
                )?)),
                JoinKind::Semi | JoinKind::Anti => {
                    unreachable!("a semi or anti join is planned as a hash join")
                }
            }
        }
        PhysOp::IndexNestedLoopJoin {
            outer,
            inner_table,
            inner_index,
            outer_key_cols,
        } => {
            let outer_ex = build_executor(outer, engine, catalog)?;
            let (tbl, indexes) = resolve_table(inner_table, engine, catalog)?;
            let handle = find_index(&indexes, inner_index)?;
            Ok(Box::new(IndexNestedLoopJoin::new(
                outer_ex,
                tbl,
                handle,
                outer_key_cols.clone(),
            )?))
        }
        PhysOp::HashJoin {
            outer,
            inner,
            outer_keys,
            inner_keys,
            kind,
            residual,
        } => {
            let outer_ex = build_executor(outer, engine, catalog)?;
            let compile_keys = |keys: &[Expression]| -> Vec<KeyFn> {
                keys.iter().map(|k| k.clone().compile()).collect()
            };
            if matches!(kind, JoinKind::Semi | JoinKind::Anti) {
                assert!(residual.is_none());
                let kept = kept_join_table(catalog, inner, inner_keys);
                let inner_ex = match kept.as_ref().and_then(|k| k.get()) {
                    Some(_) => None,
                    None => Some(build_executor(inner, engine, catalog)?),
                };
                return Ok(Box::new(HashJoin::semi_or_anti(
                    outer_ex,
                    inner_ex,
                    compile_keys(outer_keys),
                    compile_keys(inner_keys),
                    *kind,
                    kept,
                )));
            }
            let inner_ex = build_executor(inner, engine, catalog)?;
            // Compile the residual ON (compound-ON conjuncts beyond the
            // hashed key) over the concatenated pair, same coordinates as the
            // NLJ predicate above.
            let residual_fn: Option<JoinPredicate> = match residual {
                Some(p) => {
                    let f = compile_join_predicate(p, subqueries)?;
                    Some(Box::new(move |outer: &Tuple, inner: &Tuple| {
                        let mut combined = outer.clone();
                        combined.extend_from_slice(inner);
                        f(&combined)
                    }) as JoinPredicate)
                }
                None => None,
            };
            Ok(Box::new(HashJoin::with_keys(
                outer_ex,
                inner_ex,
                compile_keys(outer_keys),
                compile_keys(inner_keys),
                *kind,
                residual_fn,
            )))
        }
        PhysOp::MergeJoin {
            left,
            right,
            left_key_col,
            right_key_col,
        } => {
            let left_ex = build_executor(left, engine, catalog)?;
            let right_ex = build_executor(right, engine, catalog)?;
            Ok(Box::new(MergeJoin::new(
                left_ex,
                right_ex,
                *left_key_col,
                *right_key_col,
            )?))
        }
        PhysOp::HashAggregate {
            input,
            group_by,
            aggregates,
        } => {
            let child = build_executor(input, engine, catalog)?;
            let agg_fns: Vec<AggregateFn> = aggregates
                .iter()
                .cloned()
                .map(translate_aggregate_spec)
                .collect();
            Ok(Box::new(HashAggregate::new(
                child,
                group_by.clone(),
                agg_fns,
            )?))
        }
        PhysOp::Sort { input, keys } => {
            let child = build_executor(input, engine, catalog)?;
            Ok(Box::new(Sort::new(child, sort_keys(keys))?))
        }
        PhysOp::Limit { input, max_rows } => {
            // NOTE (DB-79, design deviation): a LIMIT's input stays in row
            // form in every model. A bridge pulls up to 1024 rows ahead, so
            // below a LIMIT it would evaluate rows the LIMIT never takes: an
            // error in such a row would fail a statement the row models
            // answer (`faults_for_rows_or_values_not_needed_do_not_fail_the_statement`).
            // DB-95: `build_batch` builds a batch LIMIT with a batch input
            // (a failed batch run reruns, decision 123); this arm serves the
            // row models.
            let child = build_child(input, engine, catalog, subqueries, correlated, Form::Row)?;
            Ok(Box::new(Limit::new(child, *max_rows)))
        }
        PhysOp::OneRow => Ok(Box::new(OneRow::new())),
        PhysOp::UnionAll { inputs } => {
            let children = inputs
                .iter()
                .map(|input| build_executor(input, engine, catalog))
                .collect::<Result<Vec<_>>>()?;
            Ok(Box::new(crate::execution::UnionAll::new(children)?))
        }
        PhysOp::RowNumber { input, partition } => {
            let child = build_executor(input, engine, catalog)?;
            Ok(Box::new(crate::execution::RowNumber::new(
                child,
                partition.clone(),
            )))
        }
        PhysOp::TableFunctionScan {
            alias,
            input,
            call,
            schema,
        } => {
            let child = build_executor(input, engine, catalog)?;
            Ok(Box::new(crate::execution::TableFunctionScan::new(
                alias.clone(),
                child,
                call.clone(),
                schema.clone(),
            )))
        }
        PhysOp::WorkTableScan { alias, schema } => Ok(Box::new(WorkTableScan::new(
            alias,
            schema.clone(),
            catalog.work_slot()?,
        ))),
        PhysOp::RecursiveUnion {
            alias,
            start,
            step,
            schema,
        } => {
            let start_ex = build_executor(start, engine, catalog)?;
            let build = move |plan: &PhysOp,
                              engine: &Arc<E>,
                              source: &dyn TableSource,
                              subqueries: &[InSubquerySet],
                              correlated: &[CorrelatedEvaluator]| {
                build_child(plan, engine, source, subqueries, correlated, form)
            };
            let (slot, rebuild) =
                recursive_step(step, engine, catalog, subqueries, correlated, build)?;
            Ok(Box::new(RecursiveUnion::new(
                alias,
                schema.clone(),
                slot,
                start_ex,
                rebuild,
            )))
        }
        PhysOp::Insert { table, rows } => {
            let (tbl, _indexes) = resolve_table(table, engine, catalog)?;
            Ok(Box::new(Insert::new(tbl, rows.clone())))
        }
        PhysOp::Update { table, input, set } => {
            let (tbl, _indexes) = resolve_table(table, engine, catalog)?;
            let child = build_executor(input, engine, catalog)?;
            let set_exprs: Vec<SetExpr> = set
                .iter()
                .map(|(idx, expr)| (*idx, expr.clone().compile_value(subqueries, correlated)))
                .collect();
            Ok(Box::new(Update::new(tbl, child, set_exprs)))
        }
        PhysOp::Delete { table, input } => {
            let (tbl, _indexes) = resolve_table(table, engine, catalog)?;
            let child = build_executor(input, engine, catalog)?;
            Ok(Box::new(Delete::new(tbl, child)))
        }
    }
}

/// The child of a derived scan of `subplan`, built by `build`, and its
/// store and key when the statement shares its plan (DB-62). The first use
/// builds now, as an unshared one would; a later use builds only if it runs
/// before the rows are stored (or they did not fit). It needs no statement
/// slot: its plan reads none (`share_key`).
pub(crate) fn derived_child<E, T, F>(
    subplan: &PhysOp,
    engine: &Arc<E>,
    catalog: &dyn TableSource,
    subqueries: &[InSubquerySet],
    correlated: &[CorrelatedEvaluator],
    build: F,
) -> Result<(SharedChild<T>, Option<SharedPlan>)>
where
    E: StorageEngine + 'static,
    F: Fn(
            &PhysOp,
            &Arc<E>,
            &dyn TableSource,
            &[InSubquerySet],
            &[CorrelatedEvaluator],
        ) -> Result<T>
        + Send
        + 'static,
{
    let shared = catalog
        .derived_store()
        .and_then(|store| Some((catalog.shared_plan_key(subplan)?, store)));
    let Some((key, store)) = shared else {
        let child = build(subplan, engine, catalog, subqueries, correlated)?;
        return Ok((SharedChild::Built(child), None));
    };
    let child = if store.first_build(&key) {
        SharedChild::Built(build(subplan, engine, catalog, subqueries, correlated)?)
    } else {
        let (plan, engine, late) = (subplan.clone(), engine.clone(), store.clone());
        SharedChild::Later(Box::new(move || {
            let source = LateSource {
                store: late.clone(),
                memo: KeyMemo::default(),
            };
            build(&plan, &engine, &source, &[], &[])
        }))
    };
    Ok((child, Some((store, key))))
}

/// The work slot of a recursive union's step and the factory that builds
/// the step for each round, in the form `build` gives (the row form or the
/// batch form, DB-94). A trial build now records the tables the step
/// resolves; each round then rebuilds from the record (see the
/// `recursive_union` module comment for the cost). Every round shares the
/// statement's subquery sets and correlated evaluators, resolved once
/// (DB-48 B).
#[allow(clippy::type_complexity)]
pub(crate) fn recursive_step<E, T, F>(
    step: &PhysOp,
    engine: &Arc<E>,
    catalog: &dyn TableSource,
    subqueries: &[InSubquerySet],
    correlated: &[CorrelatedEvaluator],
    build: F,
) -> Result<(WorkSlot, Box<dyn FnMut() -> Result<T> + Send>)>
where
    E: StorageEngine + 'static,
    T: 'static,
    F: Fn(
            &PhysOp,
            &Arc<E>,
            &dyn TableSource,
            &[InSubquerySet],
            &[CorrelatedEvaluator],
        ) -> Result<T>
        + Send
        + 'static,
{
    let source = StepSource::new(catalog);
    build(step, engine, &source, subqueries, correlated)?;
    let slot = source.slot();
    let source = source.detach();
    let (engine, step) = (engine.clone(), step.clone());
    let (subqueries, correlated) = (subqueries.to_vec(), correlated.to_vec());
    let rebuild = move || build(&step, &engine, &source, &subqueries, &correlated);
    Ok((slot, Box::new(rebuild)))
}

/// Where the semi or anti join over `inner` on `inner_keys` keeps its table
/// (DB-60), for the row join and the batch join alike. The inner reads one
/// base table, never the work table, so a table kept across the rounds of a
/// recursive step is the table each round would build. Same inner plan and
/// keys, same table: the pair names the slot.
pub(crate) fn kept_join_table(
    catalog: &dyn TableSource,
    inner: &PhysOp,
    inner_keys: &[Expression],
) -> Option<KeptHashTable> {
    assert!(reads_one_table(inner));
    catalog.kept_hash_table(&format!("{inner:?} {inner_keys:?}"))
}

/// Whether `plan` reads one base table: a scan or a key lookup, under
/// filters only (the inner of a semi or anti join, DB-60).
fn reads_one_table(plan: &PhysOp) -> bool {
    match plan {
        PhysOp::Filter { input, .. } => reads_one_table(input),
        PhysOp::SeqScan { .. } | PhysOp::PkLookup { .. } | PhysOp::IndexScan { .. } => true,
        _ => false,
    }
}

/// Resolve a table name to a `RowLayout` table handle plus its index handles.
/// Returns the indexes alongside so callers that need a specific index can
/// pick it without a second catalog read.
pub(crate) fn resolve_table<E>(
    name: &str,
    engine: &Arc<E>,
    catalog: &dyn TableSource,
) -> Result<ResolvedTable<E>>
where
    E: StorageEngine + 'static,
{
    let (schema, indexes) = catalog.resolve(name)?;
    let table = Arc::new(Table::with_indexes(
        engine.clone(),
        schema,
        RowLayout,
        indexes.clone(),
    ));
    Ok((table, indexes))
}

/// Find the index handle named `name` among a table's indexes.
fn find_index(indexes: &[IndexHandle], name: &str) -> Result<IndexHandle> {
    indexes
        .iter()
        .find(|ix| ix.def.name == name)
        .cloned()
        .ok_or_else(|| Error::IndexNotFound {
            name: name.to_string(),
        })
}

/// Translate a logical aggregate spec into the executor's aggregate function.
pub(crate) fn translate_aggregate_spec(spec: AggregateSpec) -> AggregateFn {
    match spec {
        AggregateSpec::CountStar => AggregateFn::CountStar,
        AggregateSpec::Count {
            arg,
            distinct: false,
        } => AggregateFn::Count(arg),
        AggregateSpec::Count {
            arg,
            distinct: true,
        } => AggregateFn::CountDistinct(arg),
        AggregateSpec::Sum(arg) => AggregateFn::Sum(arg),
        AggregateSpec::Min(arg) => AggregateFn::Min(arg),
        AggregateSpec::Max(arg) => AggregateFn::Max(arg),
        AggregateSpec::Avg(arg) => AggregateFn::Avg(arg),
        AggregateSpec::BoolAnd(arg) => AggregateFn::BoolAnd(arg),
        AggregateSpec::BoolOr(arg) => AggregateFn::BoolOr(arg),
        AggregateSpec::StringAgg {
            arg,
            delimiter,
            order_by,
        } => AggregateFn::StringAgg {
            arg,
            delimiter,
            order_by,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::BufferPoolManager;
    use crate::catalog::{ColumnDef, Schema, TableId};
    use crate::engines::btree::BTreeEngine;
    use crate::execution::batch::BATCH_ROW_COUNT_MAX;
    use crate::sql::ir::expr::{CompareOp, Expression, Predicate};
    use crate::storage::FileDiskManager;
    use crate::types::{ColumnType, Value};

    // A fresh BTree-backed catalog + engine over a tempdir, plus a seeded
    // two-row `warehouse` table. Drains build_executor's tree directly (not
    // via an ExecutionModel) so this stays a pure builder test.
    fn seeded() -> (
        Arc<BTreeEngine>,
        Arc<Catalog<BTreeEngine>>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let dm = FileDiskManager::create(dir.path().join("test.db")).unwrap();
        let engine = Arc::new(BTreeEngine::new(BufferPoolManager::new(512, dm)).unwrap());
        let catalog = Arc::new(Catalog::open(engine.clone()).unwrap());

        let schema = Schema {
            name: "warehouse".into(),
            table_id: TableId(0),
            columns: vec![
                ColumnDef {
                    name: "w_id".into(),
                    ty: ColumnType::Int32,
                    nullable: false,
                    default: None,
                },
                ColumnDef {
                    name: "w_ytd".into(),
                    ty: ColumnType::Int64,
                    nullable: false,
                    default: None,
                },
            ],
            primary_key: vec![0],
        };
        catalog.create_table("warehouse".into(), schema).unwrap();
        let schema = catalog.get_table("warehouse").unwrap();
        let indexes = catalog.indexes_for_table(schema.table_id, &schema).unwrap();
        let table = Table::with_indexes(engine.clone(), schema, RowLayout, indexes);
        table.insert(&[Value::Int32(1), Value::Int64(100)]).unwrap();
        table.insert(&[Value::Int32(2), Value::Int64(200)]).unwrap();

        (engine, catalog, dir)
    }

    fn drain(mut exec: Box<dyn Executor>) -> Vec<crate::execution::Tuple> {
        let mut rows = Vec::new();
        while let Some(t) = exec.next().unwrap() {
            rows.push(t);
        }
        rows
    }

    // build_executor resolves the table by name; the built SeqScan yields
    // every row.
    #[test]
    fn builds_and_runs_seq_scan() {
        let (engine, catalog, _dir) = seeded();
        let plan = PhysOp::SeqScan {
            table: "warehouse".into(),
        };
        let exec = build_executor(&plan, &engine, &catalog).unwrap();
        assert_eq!(drain(exec).len(), 2);
    }

    // DB-62, the sharing rule, on small plans: a `Compute` of one
    // expression over one row, and recursive unions. HOW: each accepted
    // plan must get a key and each refused one none (a work table read
    // outside every step of the plan is an enclosing union's); the key must
    // tell apart literals that SQL calls equal but print differently (1.0
    // and 1.00, 0 and -0).
    #[test]
    fn share_key_refuses_what_must_run_at_each_use() {
        use crate::sql::ir::function::FunctionId;
        use crate::types::{ColumnType, Decimal, Float8};
        let compute = |expr: Expression| PhysOp::Compute {
            input: Box::new(PhysOp::OneRow),
            exprs: vec![expr],
        };
        let literal = |value: Value| compute(Expression::Literal(value));
        let work = PhysOp::WorkTableScan {
            alias: "w".into(),
            schema: vec![],
        };
        let union = |step: PhysOp| PhysOp::RecursiveUnion {
            alias: "w".into(),
            start: Box::new(PhysOp::OneRow),
            step: Box::new(step),
            schema: vec![],
        };
        for accepted in [
            literal(Value::Int32(1)),
            union(work.clone()),
            union(union(work.clone())),
        ] {
            assert!(share_key(&accepted).is_some(), "{accepted:?}");
        }
        for refused in [
            work.clone(),
            PhysOp::RecursiveUnion {
                alias: "w".into(),
                start: Box::new(work),
                step: Box::new(PhysOp::OneRow),
                schema: vec![],
            },
            compute(Expression::OuterRef {
                slot: 0,
                ty: ColumnType::Int32,
            }),
            compute(Expression::Parameter(0)),
            compute(Expression::SubqueryResult(0)),
            compute(Expression::Function {
                id: FunctionId::NextValue,
                args: vec![],
            }),
            PhysOp::Insert {
                table: "t".into(),
                rows: vec![],
            },
        ] {
            assert!(share_key(&refused).is_none(), "{refused:?}");
        }
        let decimal =
            |mantissa, scale| Value::Decimal(Decimal::from_i64_with_scale(mantissa, scale));
        assert_ne!(
            share_key(&literal(decimal(10, 1))),
            share_key(&literal(decimal(100, 2)))
        );
        assert_ne!(
            share_key(&literal(Value::Float8(Float8(0.0)))),
            share_key(&literal(Value::Float8(Float8(-0.0))))
        );
        assert_eq!(
            share_key(&literal(Value::Int32(1))),
            share_key(&literal(Value::Int32(1)))
        );
    }

    // DB-69, keys of nested derived tables. WHAT: a derived table inside a
    // derived plan is cut out of the outer key and stands as the id of its
    // own key. WHY it matters: a wrong "equal" shares a wrong result. HOW:
    // build plans whose inner and outer parts differ one at a time, take
    // all keys from one interner as a statement does, and compare.
    #[test]
    fn share_key_of_nested_derived_tables() {
        use crate::types::{ColumnType, Decimal};
        let compute = |expr: Expression| PhysOp::Compute {
            input: Box::new(PhysOp::OneRow),
            exprs: vec![expr],
        };
        let derived = |body: PhysOp| PhysOp::DerivedScan {
            alias: "d".into(),
            subplan: Box::new(body),
            schema: vec![],
        };
        let outer = |cols: Vec<usize>, nested: PhysOp| PhysOp::Projection {
            input: Box::new(derived(PhysOp::Projection {
                input: Box::new(nested),
                cols,
            })),
            cols: vec![0],
        };
        let one = || compute(Expression::Literal(Value::Int32(1)));
        let two = || compute(Expression::Literal(Value::Int32(2)));
        let decimal =
            |mantissa, scale| Value::Decimal(Decimal::from_i64_with_scale(mantissa, scale));
        let plans = [
            outer(vec![0], derived(one())),
            outer(vec![0], derived(one())),
            outer(vec![1], derived(one())),
            outer(vec![0], derived(two())),
            outer(
                vec![0],
                derived(compute(Expression::Literal(decimal(10, 1)))),
            ),
            outer(
                vec![0],
                derived(compute(Expression::Literal(decimal(100, 2)))),
            ),
            // Three levels, the innermost differing.
            outer(vec![0], outer(vec![0], derived(one()))),
            outer(vec![0], outer(vec![0], derived(two()))),
        ];
        let keys = share_keys(&plans.iter().collect::<Vec<_>>());
        assert!(keys.iter().all(Option::is_some));
        assert_eq!(keys[0], keys[1], "equal plans, equal keys");
        assert_ne!(keys[0], keys[2], "same inner, different outer");
        assert_ne!(keys[0], keys[3], "different inner, same outer");
        assert_ne!(keys[4], keys[5], "1.0 and 1.00 nested");
        assert_ne!(keys[6], keys[7], "innermost of three levels");
        // A nested plan that must run at each use refuses the outer one.
        let refused = outer(
            vec![0],
            derived(compute(Expression::OuterRef {
                slot: 0,
                ty: ColumnType::Int32,
            })),
        );
        assert!(share_key(&refused).is_none());
        // A work table nested in a step is the union's own; in the start,
        // it is not.
        let work = || {
            derived(PhysOp::WorkTableScan {
                alias: "w".into(),
                schema: vec![],
            })
        };
        let union = |start: PhysOp, step: PhysOp| PhysOp::RecursiveUnion {
            alias: "w".into(),
            start: Box::new(start),
            step: Box::new(step),
            schema: vec![],
        };
        assert!(share_key(&union(PhysOp::OneRow, work())).is_some());
        assert!(share_key(&union(work(), PhysOp::OneRow)).is_none());
    }

    // DB-62, the bound: a result that would take the store past
    // `MAX_STORED_DERIVED_ROWS` is not stored, and a smaller one still is.
    // HOW: empty rows cost no values, so the bound is reached cheaply.
    #[test]
    fn store_does_not_keep_rows_past_its_bound() {
        let store = DerivedStore {
            state: Mutex::new(StoreState::default()),
        };
        let rows = |count: usize| StoredResult::Rows(Arc::new(vec![Vec::new(); count]));
        store.offer(b"big", rows(MAX_STORED_DERIVED_ROWS + 1));
        assert!(store.rows(b"big").is_none());
        store.offer(b"fits", rows(MAX_STORED_DERIVED_ROWS));
        assert!(store.rows(b"fits").is_some());
        store.offer(b"after", rows(1));
        assert!(store.rows(b"after").is_none(), "the bound counts all keys");
    }

    // DB-94, the bound over stored batches: the store counts the rows of
    // the batches, the rows of every batch. HOW: zero-width batches of 1024
    // rows cost no values; one row past the bound is refused, exactly at
    // the bound is stored, and a row more after that is refused.
    #[test]
    fn store_bound_counts_the_rows_of_stored_batches() {
        let store = DerivedStore {
            state: Mutex::new(StoreState::default()),
        };
        let full = BATCH_ROW_COUNT_MAX;
        let batches = |count: usize| {
            let mut batches = vec![Batch::from_columns(vec![], full); count / full];
            if count % full > 0 {
                batches.push(Batch::from_columns(vec![], count % full));
            }
            StoredResult::Batches(Arc::new(batches))
        };
        assert_eq!(
            batches(MAX_STORED_DERIVED_ROWS + 1).row_count(),
            MAX_STORED_DERIVED_ROWS + 1
        );
        store.offer(b"big", batches(MAX_STORED_DERIVED_ROWS + 1));
        assert!(store.rows(b"big").is_none());
        store.offer(b"fits", batches(MAX_STORED_DERIVED_ROWS));
        assert!(matches!(
            store.rows(b"fits"),
            Some(StoredResult::Batches(_))
        ));
        store.offer(b"after", batches(1));
        assert!(store.rows(b"after").is_none(), "the bound counts all keys");
    }

    // Recursion + predicate compilation: Filter over SeqScan keeps only the
    // matching row.
    #[test]
    fn builds_and_runs_filter_over_seq_scan() {
        let (engine, catalog, _dir) = seeded();
        let plan = PhysOp::Filter {
            predicate: Predicate::Compare {
                op: CompareOp::Eq,
                left: Expression::Column(0),
                right: Expression::Literal(Value::Int32(1)),
            },
            input: Box::new(PhysOp::SeqScan {
                table: "warehouse".into(),
            }),
        };
        let exec = build_executor(&plan, &engine, &catalog).unwrap();
        assert_eq!(drain(exec), vec![vec![Value::Int32(1), Value::Int64(100)]]);
    }
}
