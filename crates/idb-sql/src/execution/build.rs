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
use crate::execution::operators::derived_scan::SharedChild;
use crate::execution::operators::recursive_union::{StepSource, WorkSlot};
use crate::execution::{
    AggregateFn, Compute, Delete, DerivedScan, Executor, Filter, HashAggregate, HashJoin,
    IndexNestedLoopJoin, IndexScan, Insert, JoinPredicate, KeptHashTable, KeyFn, Limit, MergeJoin,
    NestedLoopJoin, OneRow, PkLookup, Projection, RecursiveUnion, SeqScan, SetExpr, Sort, SortDir,
    Tuple, Update, WorkTableScan,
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

    /// The statement's store of derived table results (DB-62). Only the
    /// source a SELECT's execution builds through has one; a recursive
    /// step's sources and a correlated subquery's `TableCache` do not.
    fn derived_store(&self) -> Option<Arc<DerivedStore>> {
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
    /// The complete rows of each derived plan that has run, by key.
    rows: HashMap<Vec<u8>, Arc<Vec<Tuple>>>,
    /// The rows in `rows`, at most `MAX_STORED_DERIVED_ROWS`.
    stored_row_count: usize,
}

/// The results of the derived tables of one statement execution (DB-62).
/// A derived plan's key is its bincode encoding: `PhysOp` round-trips
/// through serde exactly (floats by their bits, text by its bytes), so two
/// plans with equal keys are equal plans, every literal included.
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
    /// Mark `key` built; true for its first use only.
    fn first_build(&self, key: &[u8]) -> bool {
        self.state.lock().built.insert(key.to_vec())
    }

    /// The complete rows of the plan with `key`, if a use has stored them.
    pub(crate) fn rows(&self, key: &[u8]) -> Option<Arc<Vec<Tuple>>> {
        self.state.lock().rows.get(key).cloned()
    }

    /// Store the complete rows of the plan with `key`, unless they pass the
    /// store's bound. Only a materialization that ran to its end calls this.
    pub(crate) fn offer(&self, key: &[u8], rows: &Arc<Vec<Tuple>>) {
        let mut state = self.state.lock();
        assert!(!state.rows.contains_key(key), "a stored plan ran again");
        if state.stored_row_count + rows.len() > MAX_STORED_DERIVED_ROWS {
            return;
        }
        state.stored_row_count += rows.len();
        state.rows.insert(key.to_vec(), rows.clone());
    }
}

impl TableSource for Arc<DerivedStore> {
    fn resolve(&self, name: &str) -> Result<TableFacts> {
        self.state.lock().tables.get(name).cloned().ok_or_else(|| {
            Error::Internal(format!(
                "a shared derived plan reads table '{name}' that no earlier build did"
            ))
        })
    }

    fn derived_store(&self) -> Option<Arc<DerivedStore>> {
        Some(self.clone())
    }
}

/// The table source of one SELECT's execution (DB-62): resolves through
/// `parent` and records each table in a store that lives as long as it.
pub(crate) struct SharingSource<'a> {
    parent: &'a dyn TableSource,
    store: Arc<DerivedStore>,
}

impl<'a> SharingSource<'a> {
    pub(crate) fn new(parent: &'a dyn TableSource) -> Self {
        Self {
            parent,
            store: Arc::new(DerivedStore {
                state: Mutex::new(StoreState::default()),
            }),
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
}

/// The key of a derived plan whose result every equal plan of the statement
/// may share, or `None` when it must run at each use (DB-62): it reads an
/// enclosing row or a statement slot (`OuterRef`, `Parameter`, a subquery
/// slot, a correlated form), a work table it does not own, calls a volatile
/// function, or writes. The walk is over the plan's serde form, so it sees
/// every expression of every operator; a name in a text literal can only
/// refuse a plan, never admit one. A plan that cannot be encoded (a decimal
/// wider than 18 digits) is not shared.
fn share_key(plan: &PhysOp) -> Option<Vec<u8>> {
    let tree = serde_json::to_value(plan).ok()?;
    if !shareable(&tree, false) {
        return None;
    }
    bincode::serialize(plan).ok()
}

/// `share_key`'s walk; `in_step` is true inside the step of a recursive
/// union of the plan, where a `WorkTableScan` reads that union's own rows.
/// Recursion is bounded by the plan's depth, which the binder bounds.
fn shareable(node: &serde_json::Value, in_step: bool) -> bool {
    use serde_json::Value as Json;
    match node {
        // `?next_value` (a serial default) is volatile, as `nextval` is in
        // Postgres. `now()` and `version()` are stable within a statement;
        // every other function is immutable.
        Json::String(text) => text != "NextValue",
        Json::Array(items) => items.iter().all(|item| shareable(item, in_step)),
        Json::Object(fields) => fields.iter().all(|(name, value)| match name.as_str() {
            "OuterRef" | "Parameter" | "SubqueryResult" | "InSubquery" | "CorrelatedScalar"
            | "CorrelatedExists" | "Insert" | "Update" | "Delete" => false,
            "WorkTableScan" => in_step,
            "RecursiveUnion" => match value {
                Json::Object(union) => union
                    .iter()
                    .all(|(field, part)| shareable(part, in_step || field.as_str() == "step")),
                _ => false,
            },
            _ => shareable(value, in_step),
        }),
        Json::Null | Json::Bool(_) | Json::Number(_) => true,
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
    if contains_correlated(predicate) {
        return Err(Error::SqlParse(
            "a correlated subquery in a join ON is not supported".to_string(),
        ));
    }
    Ok(predicate.clone().compile_with_subqueries(subqueries))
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
    let build_executor = |plan: &PhysOp, engine: &Arc<E>, catalog: &dyn TableSource| {
        build_executor_with_subqueries(plan, engine, catalog, subqueries, correlated)
    };
    match plan {
        PhysOp::SeqScan { table } => {
            let (tbl, _indexes) = resolve_table(table, engine, catalog)?;
            Ok(Box::new(SeqScan::new(&*tbl)?))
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
            let shared = catalog
                .derived_store()
                .and_then(|store| Some((share_key(subplan)?, store)));
            let Some((key, store)) = shared else {
                let child = build_executor(subplan, engine, catalog)?;
                return Ok(Box::new(DerivedScan::new(
                    alias.clone(),
                    child,
                    schema.clone(),
                )));
            };
            // DB-62: the first use builds now, as an unshared one would; a
            // later use builds only if it runs before the rows are stored
            // (or they did not fit). It needs no statement slot: its plan
            // reads none (`share_key`).
            let child = if store.first_build(&key) {
                SharedChild::Built(build_executor(subplan, engine, catalog)?)
            } else {
                let (plan, engine, source) = ((**subplan).clone(), engine.clone(), store.clone());
                SharedChild::Later(Box::new(move || {
                    build_executor_with_subqueries(&plan, &engine, &source, &[], &[])
                }))
            };
            Ok(Box::new(DerivedScan::shared(
                alias.clone(),
                schema.clone(),
                child,
                store,
                key,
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
                // The inner reads one base table, never the work table, so a
                // table kept across the rounds of a recursive step is the
                // table each round would build. Same inner plan and keys,
                // same table: the pair names the slot.
                assert!(residual.is_none() && reads_one_table(inner));
                let kept = catalog.kept_hash_table(&format!("{inner:?} {inner_keys:?}"));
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
            let sort_keys: Vec<(usize, SortDir)> = keys
                .iter()
                .map(|(col, dir)| {
                    let dir = match dir {
                        OrderDir::Asc => SortDir::Asc,
                        OrderDir::Desc => SortDir::Desc,
                    };
                    (*col, dir)
                })
                .collect();
            Ok(Box::new(Sort::new(child, sort_keys)?))
        }
        PhysOp::Limit { input, max_rows } => {
            let child = build_executor(input, engine, catalog)?;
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
            // A trial build now records the tables the step resolves; each
            // round then rebuilds from the record (see the `recursive_union`
            // module comment for the cost). Every round shares the statement's
            // subquery sets and correlated evaluators, resolved once (DB-48 B).
            let start_ex = build_executor(start, engine, catalog)?;
            let source = StepSource::new(catalog);
            build_executor_with_subqueries(step, engine, &source, subqueries, correlated)?;
            let slot = source.slot();
            let source = source.detach();
            let (engine, step) = (engine.clone(), (**step).clone());
            let (subqueries, correlated) = (subqueries.to_vec(), correlated.to_vec());
            let rebuild = move || {
                build_executor_with_subqueries(&step, &engine, &source, &subqueries, &correlated)
            };
            Ok(Box::new(RecursiveUnion::new(
                alias,
                schema.clone(),
                slot,
                start_ex,
                Box::new(rebuild),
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
fn resolve_table<E>(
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
