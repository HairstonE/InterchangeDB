//! Physical planner — `LogicalPlan` → `PhysicalPlan`.
//!
//! Rule-based: each LogicalPlan variant maps deterministically to one
//! shape of `PhysOp` plan (or to a non-executable descriptor for DDL /
//! transaction control); an `ExecutionModel` later builds the `PhysOp`
//! into a runnable operator tree. No cost model, no statistics, no choice
//! between alternative plans. Phase 14 (Selinger) and Phase 17/18
//! (Cascades) will replace this with cost-based selection.
//!
//! Tree shapes produced:
//!
//! ```text
//!   SELECT → SeqScan → [Filter] → [Projection] → [Limit]
//!   INSERT → Insert
//!   UPDATE → Update wrapping (SeqScan → [Filter])
//!   DELETE → Delete wrapping (SeqScan → [Filter])
//! ```
//!
//! `[ … ]` brackets indicate optional wrappers — emitted only when the
//! corresponding clause is present in the logical plan.

use std::collections::HashMap;
use std::sync::Arc;

use crate::catalog::{Catalog, ColumnDef, Schema, TableId};
use crate::common::Result;
use crate::sql::ir::expr::{Expression, Predicate};
use crate::sql::ir::logical::{DerivedTable, JoinKind, LogicalPlan};
use crate::sql::ir::physical::PhysOp;
use crate::sql::optimizer::cost::{CostModel, DefaultCostModel};
use crate::sql::optimizer::join_order::JoinAlgorithm;
use crate::sql::optimizer::memo::VolcanoPlanner;
use crate::sql::optimizer::selectivity::join_selectivity;
use crate::sql::optimizer::selinger::SelingerPlanner;
use crate::sql::optimizer::stats::QueryStats;
use crate::storage::StorageEngine;
use crate::types::ColumnType;

/// How a `SELECT`'s joins pick their algorithm. The difference between
/// the rule-based and Selinger planners is *only* this choice — both
/// build the same textual-order, same-layout tree (P14.13a).
pub(crate) enum JoinSelection<'a> {
    /// Rule-based: `IndexNestedLoopJoin` when the inner side is indexed on the
    /// join column, `HashJoin` for an equi-key with no usable index (Phase D),
    /// else `NestedLoopJoin`. No cost model — purely shape-driven.
    Heuristic,
    /// P14.13a cost-based: the cheapest of NLJ / Hash / INLJ under the
    /// model, with join order left textual (no layout change). `stats` is
    /// the query's `QueryStats` snapshot.
    CostBased {
        cost_model: &'a dyn CostModel,
        stats: &'a QueryStats,
    },
}

/// Output of the planner: either an executable operator tree, a
/// descriptor for a side-effect-only plan, or an EXPLAIN string.
pub enum PhysicalPlan {
    Query(PhysOp),
    CreateTable {
        name: String,
        columns: Vec<ColumnDef>,
        primary_key: Vec<usize>,
    },
    CreateIndex {
        name: String,
        table: String,
        columns: Vec<usize>,
        unique: bool,
        backend: crate::catalog::IndexBackend,
    },
    /// `ANALYZE TABLE t` (P14.2). Side-effect-only — session handler
    /// scans the table and persists stats; nothing runs through the
    /// operator tree.
    Analyze {
        table: String,
    },
    BeginTxn,
    CommitTxn,
    AbortTxn,
    Explain(String),
}

/// A strategy for turning a `LogicalPlan` into a `PhysicalPlan`.
///
/// V1 has one impl (`RuleBasedPlanner`); Selinger (P14.7) will add a
/// second. The trait exists so the session — and tests — can swap
/// planners without touching call sites. It is intentionally NOT
/// dyn-compatible: `plan` is generic over the catalog's storage engine, so a
/// trait object would force erasure that buys nothing. The planner set is
/// closed (rule-based, Selinger), so the `Planner` enum dispatches instead.
pub trait PlannerStrategy {
    /// Plan a single logical statement.
    fn plan<CatE>(&self, logical: LogicalPlan, catalog: &Catalog<CatE>) -> Result<PhysicalPlan>
    where
        CatE: StorageEngine;

    /// Short identifier for logging / EXPLAIN headers.
    fn name(&self) -> &'static str;
}

/// V1 planner: each LogicalPlan variant maps to one shape of `PhysOp` plan.
/// No cost model, no statistics. See module docs for tree shapes.
pub struct RuleBasedPlanner;

impl PlannerStrategy for RuleBasedPlanner {
    fn plan<CatE>(&self, logical: LogicalPlan, catalog: &Catalog<CatE>) -> Result<PhysicalPlan>
    where
        CatE: StorageEngine,
    {
        plan(logical, catalog)
    }

    fn name(&self) -> &'static str {
        "rule-based"
    }
}

/// Runtime-selectable planner held by a `Session` (P14.14).
///
/// Enum dispatch rather than `Box<dyn PlannerStrategy>` because
/// `PlannerStrategy::plan` is generic over the catalog's storage engine, so
/// the trait isn't object-safe. The planner set is closed and known (rule-based,
/// Selinger now; Volcano, Cascades later), so an enum is the right
/// pragmatic swap. The Option-C refactor (rework the trait to be
/// object-safe) is the escape hatch if an *open* set is ever needed.
pub enum Planner {
    RuleBased(RuleBasedPlanner),
    Selinger(SelingerPlanner<DefaultCostModel>),
    VolcanoMemo(VolcanoPlanner<DefaultCostModel>),
}

impl Default for Planner {
    fn default() -> Self {
        // Rule-based stays the default — Selinger is opt-in until the
        // Phase 16 harness validates it (see the P14.13a watch item).
        Planner::RuleBased(RuleBasedPlanner)
    }
}

impl Planner {
    /// Plan one statement with the selected strategy.
    pub fn plan<CatE>(&self, logical: LogicalPlan, catalog: &Catalog<CatE>) -> Result<PhysicalPlan>
    where
        CatE: StorageEngine,
    {
        match self {
            Planner::RuleBased(p) => p.plan(logical, catalog),
            Planner::Selinger(p) => p.plan(logical, catalog),
            Planner::VolcanoMemo(p) => p.plan(logical, catalog),
        }
    }

    /// Identifier of the active strategy, for logging / introspection.
    pub fn name(&self) -> &'static str {
        match self {
            Planner::RuleBased(p) => p.name(),
            Planner::Selinger(p) => p.name(),
            Planner::VolcanoMemo(p) => p.name(),
        }
    }
}

/// Plan a single logical statement.
///
/// `catalog` is the schema-lookup + index/stats source. Planning is
/// engine-free: it emits a `PhysOp` IR that an `ExecutionModel` later builds
/// against a storage engine.
pub fn plan<CatE>(logical: LogicalPlan, catalog: &Catalog<CatE>) -> Result<PhysicalPlan>
where
    CatE: StorageEngine,
{
    plan_inner(logical, catalog, &JoinSelection::Heuristic)
}

/// Plan with an explicit join-selection strategy. `plan()` is the
/// rule-based entry (`Heuristic`); `SelingerPlanner` (P14.13a) calls this
/// with `CostBased`. Only `SELECT` join lowering reads `selection`; every
/// other arm is identical across planners.
///
/// Planning is engine-free — it produces a `PhysOp` IR; building it into a
/// runnable tree is the `ExecutionModel`'s job.
pub(crate) fn plan_inner<CatE>(
    logical: LogicalPlan,
    catalog: &Catalog<CatE>,
    selection: &JoinSelection,
) -> Result<PhysicalPlan>
where
    CatE: StorageEngine,
{
    match logical {
        LogicalPlan::CreateIndex {
            name,
            table,
            columns,
            unique,
            backend,
        } => Ok(PhysicalPlan::CreateIndex {
            name,
            table,
            columns,
            unique,
            backend,
        }),
        LogicalPlan::CreateTable {
            name,
            columns,
            primary_key,
            if_not_exists: _,
        } => Ok(PhysicalPlan::CreateTable {
            name,
            columns,
            primary_key,
        }),
        LogicalPlan::CreateTableWithIndexes { .. } => Err(crate::common::Error::Internal(
            "CREATE TABLE with UNIQUE is run by the session, never planned".into(),
        )),
        LogicalPlan::DropTable { .. } => Err(crate::common::Error::Internal(
            "DROP TABLE is run by the session, never planned".into(),
        )),
        LogicalPlan::CreateView { .. } | LogicalPlan::DropView { .. } => {
            Err(crate::common::Error::Internal(
                "CREATE / DROP VIEW is run by the session, never planned".into(),
            ))
        }
        LogicalPlan::Analyze { table } => Ok(PhysicalPlan::Analyze { table }),
        LogicalPlan::BeginTxn => Ok(PhysicalPlan::BeginTxn),
        LogicalPlan::CommitTxn => Ok(PhysicalPlan::CommitTxn),
        LogicalPlan::AbortTxn => Ok(PhysicalPlan::AbortTxn),
        LogicalPlan::Explain(inner) => {
            // Capture the subquery inner plans BEFORE planning consumes
            // `inner` (the reordering planners may drop the lists during
            // reconstruction). Rendered under `Subquery[i]:` headers after
            // the outer plan; NEVER executed (EXPLAIN plans only).
            let subplans = subquery_plans_of(&inner);
            let inner_phys = plan_inner(*inner, catalog, selection)?;
            let mut text = render_explain(&inner_phys);
            for (i, (label, sub)) in subplans.into_iter().enumerate() {
                let sub_phys = plan_inner(sub, catalog, selection)?;
                // Label the provenance so a derived table's subqueries are
                // distinguishable from the outer SELECT's own (`(in <alias>)`).
                let header = match label {
                    None => format!("Subquery[{}]:\n", i),
                    Some(alias) => format!("Subquery[{}] (in {}):\n", i, alias),
                };
                text.push_str(&header);
                text.push_str(&render_explain(&sub_phys));
            }
            Ok(PhysicalPlan::Explain(text))
        }
        LogicalPlan::Select {
            table,
            joins,
            derived,
            // Subqueries are resolved by the session before planning (scalars
            // substituted to literals, IN/EXISTS materialized into sets, and
            // correlated templates turned into per-row evaluators threaded to
            // build); the planner treats their leftovers as vestigial. EXPLAIN
            // reads them via the `Explain` arm above, not here.
            scalar_subqueries: _,
            in_subqueries: _,
            correlated_subqueries: _,
            projection,
            aggregates,
            select_list,
            filter,
            order_by,
            having,
            limit,
        } => {
            let physop = plan_select(
                table,
                joins,
                derived,
                projection,
                aggregates,
                select_list,
                filter,
                order_by,
                having,
                limit,
                catalog,
                selection,
            )?;
            Ok(PhysicalPlan::Query(physop))
        }
        LogicalPlan::Insert { table, rows } => {
            let physop = plan_insert(table, rows, catalog)?;
            Ok(PhysicalPlan::Query(physop))
        }
        // The session runs the source and plans the rows as an `Insert`; the
        // planner sees this node only under EXPLAIN.
        LogicalPlan::InsertSelect { .. } => Err(crate::common::Error::SqlParse(
            "EXPLAIN of INSERT ... SELECT is not supported".into(),
        )),
        // The session runs the source and plans the write; the planner sees
        // this node only under EXPLAIN.
        LogicalPlan::JoinedWrite { .. } => Err(crate::common::Error::SqlParse(
            "EXPLAIN of UPDATE ... FROM or DELETE ... USING is not supported".into(),
        )),
        // The subquery lists are the session's, as for `Select`.
        LogicalPlan::Update {
            table,
            set_clauses,
            filter,
            subqueries: _,
        } => {
            let physop = plan_update(table, set_clauses, filter, catalog)?;
            Ok(PhysicalPlan::Query(physop))
        }
        LogicalPlan::Delete {
            table,
            filter,
            subqueries: _,
        } => {
            let physop = plan_delete(table, filter, catalog)?;
            Ok(PhysicalPlan::Query(physop))
        }
        // A derived table's plan; the caller wraps it in its `DerivedScan`.
        LogicalPlan::RowNumber { input, partition } => Ok(PhysicalPlan::Query(PhysOp::RowNumber {
            input: Box::new(plan_query_op(&input, catalog, selection)?),
            partition,
        })),
        LogicalPlan::UnionAll { branches, casts } => {
            assert_eq!(branches.len(), casts.len());
            let mut inputs = Vec::with_capacity(branches.len());
            for (branch, exprs) in branches.iter().zip(casts) {
                let op = plan_query_op(branch, catalog, selection)?;
                inputs.push(if exprs.is_empty() {
                    op
                } else {
                    PhysOp::Compute {
                        input: Box::new(op),
                        exprs,
                    }
                });
            }
            Ok(PhysicalPlan::Query(PhysOp::UnionAll { inputs }))
        }
        // Planned through `plan_derived_leaves`, which knows the alias and
        // schema of the FROM-list use these belong to.
        LogicalPlan::RecursiveUnion { .. }
        | LogicalPlan::WorkTable
        | LogicalPlan::TableFunction { .. } => Err(crate::common::Error::Internal(
            "recursive and table-function plan nodes plan only as derived tables".into(),
        )),
    }
}

// CLIPPY-ALLOW(too_many_arguments): a SELECT carries table/joins/projection/
// aggregates/filter/order/limit plus catalog + join selection; a params
// struct would just rename the same fields without simplifying callers.
#[allow(clippy::too_many_arguments)]
fn plan_select<CatE>(
    table_name: String,
    joins: Vec<crate::sql::ir::logical::JoinClause>,
    derived: Vec<DerivedTable>,
    projection: Vec<usize>,
    aggregates: Vec<crate::sql::ir::logical::AggregateSpec>,
    select_list: Vec<Expression>,
    filter: Option<Predicate>,
    order_by: Vec<(usize, crate::sql::ir::logical::OrderDir)>,
    having: Option<Predicate>,
    limit: Option<usize>,
    catalog: &Catalog<CatE>,
    selection: &JoinSelection,
) -> Result<PhysOp>
where
    CatE: StorageEngine,
{
    // A SELECT with no FROM clause (empty table name, binder contract) reads
    // the one-row source; its WHERE, if any, filters that row.
    if table_name.is_empty() {
        assert!(joins.is_empty() && derived.is_empty());
        let residual = filter.into_iter().collect();
        return Ok(apply_select_spine(
            PhysOp::OneRow,
            residual,
            aggregates,
            order_by,
            having,
            projection,
            select_list,
            limit,
        ));
    }

    // Pre-plan every derived table's subquery ONCE into a `DerivedScan` leaf,
    // keyed by alias (H4a). Rule-based lowering: a derived leaf materializes
    // its subplan; no predicate pushdown across the boundary and no index
    // paths (recorded lever — cross-boundary optimization is future work). The
    // leaf builders below clone the matching `DerivedScan` for a derived alias
    // instead of emitting a table scan.
    let derived_leaves = plan_derived_leaves(&derived, catalog, selection)?;

    let left_schema = resolve_relation_schema(&table_name, &derived, catalog)?;
    let left_table_id = left_schema.table_id;
    let left_indexes = relation_indexes(&table_name, &derived, &left_schema, catalog)?;

    // Per-table column ranges (left = index 0, then each join's right table) —
    // used to route each WHERE conjunct to the table it constrains.
    let ranges = table_ranges(&left_schema, &joins, &derived, catalog)?;

    // Build the left leaf and collect the conjuncts we can't place on it into
    // `residual`. With no joins the whole WHERE scopes to the one table. With
    // joins (Phase B) we push the left-table-only conjuncts onto the left leaf
    // and leave the rest in `residual` — which the join loop then drains
    // (promoting an equi-key, pushing right-table predicates), and whatever
    // survives becomes a Filter on top.
    let mut current: PhysOp;
    let mut residual: Vec<Predicate> = Vec::new();
    if joins.is_empty() {
        // Single table: flatten the WHERE and route every conjunct through the
        // same leaf builder the joins path uses. An indexable equality conjunct
        // lowers to an IndexScan/PkLookup seek even when ANDed with other
        // predicates (the non-lowered conjuncts + MVCC recheck ride as a Filter
        // baked onto the leaf, so `residual` stays empty here). Previously the
        // whole conjunction went to `try_lower_index_predicate`, which matches
        // only a bare equality — so `WHERE indexed = ? AND …` fell back to a
        // full SeqScan. That is the H6 finding: correlated inners (Q4/Q20/Q21)
        // full-scanned per outer row despite an index on the correlation key.
        let left_preds = filter.map(flatten_conjuncts).unwrap_or_default();
        current = build_left_leaf(
            left_preds,
            &left_schema,
            &table_name,
            &left_indexes,
            &derived_leaves,
        );
    } else {
        let mut left_preds = Vec::new();
        for conjunct in filter.map(flatten_conjuncts).unwrap_or_default() {
            let mut cols = Vec::new();
            referenced_columns(&conjunct, &mut cols);
            match bucket_of(&cols, &ranges) {
                Bucket::SingleTable(0) => left_preds.push(conjunct),
                _ => residual.push(conjunct),
            }
        }
        current = build_left_leaf(
            left_preds,
            &left_schema,
            &table_name,
            &left_indexes,
            &derived_leaves,
        );
    }

    // P13.1 + Phase C: chain joins onto the left side. For each join we first
    // promote a residual equi-predicate into the join's ON (so a comma join
    // `FROM a, b WHERE … a.k = b.k …` gets a real join key) and push that
    // table's single-table predicates onto its inner leaf; then pick the
    // algorithm — INLJ when the inner is indexed on the key, HashJoin for an
    // equi-key with no usable index (Phase D), else NestedLoopJoin.
    let mut outer_offset = left_schema.columns.len();
    // The column types of the running join tuple: a hash key part needs the
    // static type of both its sides (`key_pair`).
    let mut tuple_types: Vec<ColumnType> = left_schema.columns.iter().map(|c| c.ty).collect();
    // Running output-cardinality estimate — used only in cost mode. Seeded from
    // the left table's base row count. NOTE (P14.13a): ignores narrowing from
    // the left's filter; an over-estimate only biases toward Hash (the safe
    // direction). Exact figure arrives with the P14.12 table-relative refactor.
    let mut outer_card: f64 = match selection {
        JoinSelection::CostBased { stats, .. } => stats.row_count(left_table_id),
        JoinSelection::Heuristic => 0.0,
    };
    for (i, join) in joins.into_iter().enumerate() {
        let right_range = &ranges[i + 1];
        // A join's right side may be a derived table (H4a): resolve its schema
        // from the pre-planned derived schema (indexes empty — no index paths),
        // otherwise from the catalog. The leaf builders emit a DerivedScan for a
        // derived alias and a table scan otherwise.
        let right_schema = resolve_relation_schema(&join.right_table, &derived, catalog)?;
        let right_indexes = relation_indexes(&join.right_table, &derived, &right_schema, catalog)?;
        let right_cols = right_schema.columns.len();
        let right_table = join.right_table.clone();
        let join_kind = join.kind;
        tuple_types.extend(right_schema.columns.iter().map(|c| c.ty));
        assert_eq!(tuple_types.len(), right_range.end);
        assert_eq!(outer_offset, right_range.start);

        // Phase C.1: promote the residual equi-predicates connecting the outer
        // to this right table into the join's ON — only when the join has no
        // explicit ON (a comma/cross join). A LEFT OUTER join always carries an
        // ON (binder invariant), so this never fires for one. DB-55: every
        // such conjunct, not only the first, so they form one composite key.
        let mut on = join.on;
        if on.is_none() {
            let (keys, rest): (Vec<Predicate>, Vec<Predicate>) = residual
                .drain(..)
                .partition(|c| key_pair(c, outer_offset, &tuple_types).is_some());
            residual = rest;
            on = and_all(keys);
        }

        // Phase C.2: pull this right table's single-table predicates out of the
        // residual to push onto its inner leaf. They carry global join-tuple
        // indices; `build_right_leaf` rebases them to the table's local columns.
        //
        // R2 (H3b): this pushdown is INVALID below a LEFT OUTER join — the
        // right side is null-padded, and a WHERE conjunct on a right column
        // must run ABOVE the pad (it drops padded rows), never below it (which
        // would re-filter the right table before padding and change which left
        // rows pad). So for an outer join we push NOTHING onto the inner leaf;
        // right-referencing conjuncts stay in `residual` → a Filter above the
        // join. Left-side pushdown stays valid and already happened at the left
        // leaf. Gated on kind, not incidental.
        let mut right_preds = Vec::new();
        if join_kind == JoinKind::Inner {
            let mut keep = Vec::new();
            for c in residual.drain(..) {
                let mut cols = Vec::new();
                referenced_columns(&c, &mut cols);
                let right_only = !cols.is_empty()
                    && cols
                        .iter()
                        .all(|&col| col >= right_range.start && col < right_range.end);
                if right_only {
                    right_preds.push(c);
                } else {
                    keep.push(c);
                }
            }
            residual = keep;
        }

        let next: PhysOp = match join_kind {
            // DB-60: a correlated `[NOT] EXISTS` the binder made a join. The
            // binder put it after every other join and checked that each ON
            // conjunct is a hash key part or reads the right table only.
            JoinKind::Semi | JoinKind::Anti => {
                let on = on.expect("the binder gives a semi or anti join an ON");
                let (inner_preds, keyed): (Vec<Predicate>, Vec<Predicate>) =
                    flatten_conjuncts(on).into_iter().partition(|c| {
                        let mut cols = Vec::new();
                        referenced_columns(c, &mut cols);
                        cols.iter().all(|&col| col >= right_range.start)
                    });
                let keys = and_all(keyed)
                    .and_then(|p| extract_equi_join_keys(&p, outer_offset, &tuple_types))
                    .expect("the binder checked the key parts");
                assert!(
                    keys.residual.is_none(),
                    "every outer conjunct is a key part"
                );
                // The WHERE's other conjuncts run first: a row they drop is
                // never probed, so its key is not evaluated (as in Postgres,
                // which filters below the join).
                if let Some(pred) = and_all(std::mem::take(&mut residual)) {
                    current = PhysOp::Filter {
                        input: Box::new(current),
                        predicate: pred,
                    };
                }
                let inner_leaf = build_right_leaf(
                    inner_preds,
                    &right_schema,
                    &right_table,
                    &right_indexes,
                    right_range.start,
                    &derived_leaves,
                );
                // The output is the outer tuple: the right columns go.
                tuple_types.truncate(outer_offset);
                current = keys.into_hash_join(current, inner_leaf, join_kind);
                continue;
            }
            // LEFT OUTER (H3b): only two algorithms are candidates —
            // hash-outer (with a residual ON) when equi conjuncts are
            // extractable, else NLJ-outer running the full ON per pair. INLJ
            // and MergeJoin are STRUCTURALLY excluded (never candidates), not
            // guarded at runtime: neither can null-pad. `right_preds` is empty
            // here (R2 gated the pushdown off), so the inner leaf is unfiltered.
            JoinKind::LeftOuter => {
                let on_pred = on.expect("binder guarantees a LEFT OUTER join carries an ON");
                let split = extract_equi_join_keys(&on_pred, outer_offset, &tuple_types);
                let use_hash = match selection {
                    JoinSelection::Heuristic => split.is_some(),
                    JoinSelection::CostBased { cost_model, stats } => {
                        let inner_card = stats.row_count(right_schema.table_id);
                        let edge_sel = match &split {
                            Some(keys) => join_selectivity(0, keys.inner_ndv(stats, &right_schema)),
                            None => 1.0,
                        };
                        // Choose with the pre-join outer cardinality; hash-outer
                        // only competes when an equi key exists.
                        let chosen = split.is_some()
                            && matches!(
                                choose_join_algorithm(
                                    *cost_model,
                                    outer_card,
                                    inner_card,
                                    edge_sel,
                                    true,
                                    false,
                                ),
                                JoinAlgorithm::Hash
                            );
                        // A LEFT OUTER emits at least every outer row — floor the
                        // running estimate at `outer_card`.
                        outer_card = (outer_card * inner_card * edge_sel)
                            .max(outer_card)
                            .max(1.0);
                        chosen
                    }
                };
                let inner_leaf = build_right_leaf(
                    right_preds,
                    &right_schema,
                    &right_table,
                    &right_indexes,
                    right_range.start,
                    &derived_leaves,
                );
                if use_hash {
                    let keys = split.expect("hash-outer chosen only when an equi key exists");
                    keys.into_hash_join(current, inner_leaf, JoinKind::LeftOuter)
                } else {
                    PhysOp::NestedLoopJoin {
                        outer: Box::new(current),
                        inner: Box::new(inner_leaf),
                        on: Some(on_pred),
                        kind: JoinKind::LeftOuter,
                    }
                }
            }
            // Phase 11 heuristic + Phase D: INLJ when the inner is indexed on
            // the key, HashJoin for an equi-key without a usable index, else NLJ.
            JoinKind::Inner => {
                let keys = on
                    .as_ref()
                    .and_then(|p| extract_equi_join_keys(p, outer_offset, &tuple_types));
                let inlj = on
                    .as_ref()
                    .and_then(|p| try_match_inlj(p, outer_offset, &right_indexes));
                let algorithm = match selection {
                    JoinSelection::Heuristic => {
                        if inlj.is_some() {
                            JoinAlgorithm::IndexNestedLoop
                        } else if keys.is_some() {
                            JoinAlgorithm::Hash
                        } else {
                            JoinAlgorithm::NestedLoop
                        }
                    }
                    // P14.13a cost-based: cheapest of NLJ / Hash / INLJ, textual
                    // order preserved. Reads the promoted `on`.
                    JoinSelection::CostBased { cost_model, stats } => {
                        let inner_card = stats.row_count(right_schema.table_id);
                        // NOTE (P14.13a): the outer join key can't be mapped back
                        // to a (table, col) for its NDV until P14.12, so
                        // selectivity uses the inner key's NDV only — adequate
                        // for Hash-vs-NLJ (cardinality-driven).
                        let edge_sel = match &keys {
                            Some(keys) => join_selectivity(0, keys.inner_ndv(stats, &right_schema)),
                            None => 1.0,
                        };
                        let algorithm = choose_join_algorithm(
                            *cost_model,
                            outer_card,
                            inner_card,
                            edge_sel,
                            keys.is_some(),
                            inlj.is_some(),
                        );
                        outer_card = (outer_card * inner_card * edge_sel).max(1.0);
                        algorithm
                    }
                };
                match algorithm {
                    JoinAlgorithm::IndexNestedLoop => {
                        let (outer_col, handle, rest) =
                            inlj.expect("INLJ chosen only when available");
                        // INLJ probes the index; its right predicates and the
                        // other ON conjuncts can't ride the probe, so they
                        // return to the residual (a Filter on top).
                        residual.extend(right_preds);
                        residual.extend(rest);
                        PhysOp::IndexNestedLoopJoin {
                            outer: Box::new(current),
                            inner_table: right_table,
                            inner_index: handle.def.name.clone(),
                            outer_key_cols: vec![outer_col],
                        }
                    }
                    JoinAlgorithm::Hash => {
                        let inner_leaf = build_right_leaf(
                            right_preds,
                            &right_schema,
                            &right_table,
                            &right_indexes,
                            right_range.start,
                            &derived_leaves,
                        );
                        keys.expect("Hash chosen only when equi-keys exist")
                            .into_hash_join(current, inner_leaf, JoinKind::Inner)
                    }
                    JoinAlgorithm::NestedLoop => PhysOp::NestedLoopJoin {
                        outer: Box::new(current),
                        inner: Box::new(build_right_leaf(
                            right_preds,
                            &right_schema,
                            &right_table,
                            &right_indexes,
                            right_range.start,
                            &derived_leaves,
                        )),
                        on,
                        kind: JoinKind::Inner,
                    },
                }
            }
        };
        outer_offset += right_cols;
        current = next;
    }

    Ok(apply_select_spine(
        current,
        residual,
        aggregates,
        order_by,
        having,
        projection,
        select_list,
        limit,
    ))
}

/// Apply the fixed statement spine above an optimized core (D3): residual
/// Filter → HashAggregate → HAVING Filter → Sort → Projection/Compute →
/// Limit. Factored from `plan_select`'s tail (T17-A.4) so the memo
/// planner's emission applies the identical spine; column indices in every
/// argument must already be in the core's output coordinates — except
/// `having` (and `select_list`/`order_by` when aggregated), whose indices
/// are in the aggregate OUTPUT row (the binder's coordinate rule), which no
/// core optimization can move.
// CLIPPY-ALLOW(too_many_arguments): the spine mirrors the Select display
// fields (residual/aggregates/order_by/having/projection/select_list/limit);
// a params struct would just rename them without simplifying the two callers.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_select_spine(
    mut current: PhysOp,
    residual: Vec<Predicate>,
    aggregates: Vec<crate::sql::ir::logical::AggregateSpec>,
    order_by: Vec<(usize, crate::sql::ir::logical::OrderDir)>,
    having: Option<Predicate>,
    projection: Vec<usize>,
    select_list: Vec<Expression>,
    limit: Option<usize>,
) -> PhysOp {
    // Binder invariant: HAVING only exists alongside aggregates.
    assert!(having.is_none() || !aggregates.is_empty());
    // Negative space (binder invariant): a non-empty `select_list` is a
    // display over either the aggregate output row (grouped keeps
    // `projection` as its keys) or, when unaggregated, a core whose columns
    // the Compute reads directly — in which case `projection` is empty (the
    // Compute subsumes the Projection).
    assert!(select_list.is_empty() || (!aggregates.is_empty() || projection.is_empty()));
    if let Some(pred) = and_all(residual) {
        current = PhysOp::Filter {
            input: Box::new(current),
            predicate: pred,
        };
    }
    let aggregated = !aggregates.is_empty();
    if aggregated {
        // P13.4/H1: with GROUP BY, the projected plain columns ARE the
        // group keys (binder contract), so `projection` doubles as
        // `group_by` — empty for whole-table aggregation. Either way the
        // aggregate's output is already in final column order (keys ++
        // aggregates), so no trailing Projection runs above it.
        current = PhysOp::HashAggregate {
            input: Box::new(current),
            group_by: projection.clone(),
            aggregates,
        };
        if let Some(pred) = having {
            // HAVING filters aggregate output rows, so it sits directly
            // above the aggregate and below Sort/Limit.
            current = PhysOp::Filter {
                input: Box::new(current),
                predicate: pred,
            };
        }
    }
    // P13.6: Sort BEFORE Projection so sort keys can reference columns
    // even if they're not in the projection (TPC-C Payment does this).
    // Binder resolves ORDER BY indices against the pre-projection scope —
    // or against the aggregate output row when aggregated (coordinate
    // rule), where the Sort correctly sits above the HashAggregate.
    if !order_by.is_empty() {
        current = PhysOp::Sort {
            input: Box::new(current),
            keys: order_by,
        };
    }
    if !aggregated && !projection.is_empty() {
        current = PhysOp::Projection {
            input: Box::new(current),
            cols: projection,
        };
    }
    // H2b: the computed display sits AFTER Sort (sort keys are pre-Compute
    // coordinates — same reasoning as Sort-before-Projection above) and
    // BEFORE Limit. A non-empty `select_list` subsumes the bare Projection,
    // so the two are mutually exclusive above (the assert guarantees it).
    if !select_list.is_empty() {
        current = PhysOp::Compute {
            input: Box::new(current),
            exprs: select_list,
        };
    }
    if let Some(n) = limit {
        current = PhysOp::Limit {
            input: Box::new(current),
            max_rows: n,
        };
    }
    current
}

/// The hash key of an equi-join (DB-55): one part per ON conjunct of the
/// form `<expr over the outer only> = <expr over the inner only>`, in either
/// order. `outer` is in outer-tuple coordinates, `inner` in the inner's local
/// columns; `residual` is every other conjunct (ANDed), in the global
/// `outer ++ inner` coordinates the operator evaluates it over per candidate
/// pair. Keys and residual together are the WHOLE ON (R1): nothing is dropped
/// or hoisted.
struct JoinKeys {
    outer: Vec<Expression>,
    inner: Vec<Expression>,
    residual: Option<Predicate>,
}

impl JoinKeys {
    /// The NDV the cost model reads for the edge: the first key part's when
    /// it is a plain inner column, else unknown (0, the selectivity
    /// fallback).
    fn inner_ndv(&self, stats: &QueryStats, inner_schema: &Schema) -> i64 {
        match self.inner[0] {
            Expression::Column(col) => stats.ndv(inner_schema.table_id, col as u32),
            _ => 0,
        }
    }

    fn into_hash_join(self, outer: PhysOp, inner: PhysOp, kind: JoinKind) -> PhysOp {
        PhysOp::HashJoin {
            outer: Box::new(outer),
            inner: Box::new(inner),
            outer_keys: self.outer,
            inner_keys: self.inner,
            kind,
            residual: self.residual,
        }
    }
}

/// Split a join ON into its hash key parts and the residual. `types` are
/// the column types of the `outer ++ inner` tuple (so its length is where
/// the inner ends). `None` when no conjunct is a key part — the join stays a
/// nested loop running the full ON per pair. A single `Column = Column`
/// gives the one-column key the hash join always had.
fn extract_equi_join_keys(
    pred: &Predicate,
    outer_offset: usize,
    types: &[ColumnType],
) -> Option<JoinKeys> {
    let mut keys = JoinKeys {
        outer: Vec::new(),
        inner: Vec::new(),
        residual: None,
    };
    let mut rest = Vec::new();
    for conjunct in flatten_conjuncts(pred.clone()) {
        match key_pair(&conjunct, outer_offset, types) {
            Some((outer, inner)) => {
                keys.outer.push(outer);
                keys.inner.push(inner);
            }
            None => rest.push(conjunct),
        }
    }
    if keys.outer.is_empty() {
        return None;
    }
    assert_eq!(keys.outer.len(), keys.inner.len());
    keys.residual = and_all(rest);
    Some(keys)
}

/// One hash key part: `(outer expression, inner expression rebased to the
/// inner's local columns)` when `pred` is `a = b` with one side over outer
/// columns only and the other over inner columns only (`types.len()` is the
/// end of the inner). Each side must reference a column, be evaluable on its
/// own row (`hashable_key_expr`), and have a static type whose pair with the
/// other side's hashes exactly as `=` compares (`hash_comparable`).
pub(crate) fn key_pair(
    pred: &Predicate,
    outer_offset: usize,
    types: &[ColumnType],
) -> Option<(Expression, Expression)> {
    let Predicate::Compare {
        op: crate::sql::ir::expr::CompareOp::Eq,
        left,
        right,
    } = pred
    else {
        return None;
    };
    // `Some(true)`: over the outer only; `Some(false)`: over the inner only.
    let side = |e: &Expression| -> Option<bool> {
        if !hashable_key_expr(e) {
            return None;
        }
        let mut cols = Vec::new();
        columns_in_expr(e, &mut cols);
        if cols.is_empty() {
            None
        } else if cols.iter().all(|&c| c < outer_offset) {
            Some(true)
        } else if cols.iter().all(|&c| c >= outer_offset && c < types.len()) {
            Some(false)
        } else {
            None
        }
    };
    let (outer, inner) = match (side(left)?, side(right)?) {
        (true, false) => (left, right),
        (false, true) => (right, left),
        _ => return None,
    };
    if !hash_comparable(&outer.column_type(types)?, &inner.column_type(types)?) {
        return None;
    }
    Some((
        outer.clone(),
        shift_expr(inner.clone(), -(outer_offset as isize)),
    ))
}

/// Whether a key side can be computed once per row by a plain compiled
/// closure. A subquery form or a nested predicate needs the statement's
/// subquery state, which the key closures do not carry; `nextval` must run
/// once per pair, as the nested loop runs it. Parameters are literals by plan
/// time, so an unsubstituted one is refused too.
fn hashable_key_expr(e: &Expression) -> bool {
    match e {
        // An outer value is a literal by the time a kept plan is built
        // (DB-57), so it hashes as one.
        Expression::Column(_) | Expression::Literal(_) | Expression::OuterRef { .. } => true,
        Expression::BinaryOp { left, right, .. } => {
            hashable_key_expr(left) && hashable_key_expr(right)
        }
        Expression::ExtractYear(input)
        | Expression::Substring { input, .. }
        | Expression::Cast { input, .. } => hashable_key_expr(input),
        Expression::Function { id, args } => {
            *id != crate::sql::ir::function::FunctionId::NextValue
                && args.iter().all(hashable_key_expr)
        }
        Expression::Parameter(_)
        | Expression::TypedParameter { .. }
        | Expression::SubqueryResult(_)
        | Expression::CorrelatedScalar { .. }
        | Expression::Case { .. }
        | Expression::Predicate(_) => false,
    }
}

/// Whether `Value::join_key_normalized` agrees with `Value::compare_sql` for
/// every pair of values of these two static types, so the hash table finds
/// exactly the pairs `=` calls equal. Integers and numerics normalize to one
/// form (`1` = `1.0` = `1.00`); CHAR and VARCHAR are one string domain
/// (stored unpadded); float8 keys only meet float8 keys (the binder casts the
/// other side of a mixed float compare, and float8's own `Eq` makes
/// -0 = 0 and NaN = NaN, as its comparator does). Every other pair of
/// different types (a date against a timestamp) stays a nested loop.
fn hash_comparable(a: &ColumnType, b: &ColumnType) -> bool {
    let exact_number = |t: &ColumnType| {
        matches!(
            t,
            ColumnType::Int32
                | ColumnType::Int64
                | ColumnType::Decimal { .. }
                | ColumnType::Numeric
        )
    };
    let text = |t: &ColumnType| matches!(t, ColumnType::Varchar(_) | ColumnType::Char(_));
    (exact_number(a) && exact_number(b))
        || (text(a) && text(b))
        || std::mem::discriminant(a) == std::mem::discriminant(b)
}

/// Pick the cheapest join algorithm under `cost_model` for one
/// textual-order join. `Hash` is considered only when equi-join keys
/// exist; `IndexNestedLoop` only when the inner side is indexed on the
/// join column. The caller builds the executor for the returned choice.
fn choose_join_algorithm(
    cost_model: &dyn CostModel,
    outer_card: f64,
    inner_card: f64,
    edge_sel: f64,
    hash_available: bool,
    inlj_available: bool,
) -> JoinAlgorithm {
    let mut best_algorithm = JoinAlgorithm::NestedLoop;
    let mut best_cost = cost_model.scalar(cost_model.cost_nested_loop_join(outer_card, inner_card));

    if hash_available {
        let (build, probe) = if outer_card <= inner_card {
            (outer_card, inner_card)
        } else {
            (inner_card, outer_card)
        };
        let hash_cost = cost_model.scalar(cost_model.cost_hash_join(build, probe));
        if hash_cost < best_cost {
            best_cost = hash_cost;
            best_algorithm = JoinAlgorithm::Hash;
        }
    }
    if inlj_available {
        let avg_matches = (inner_card * edge_sel).max(0.0);
        let inlj_cost =
            cost_model.scalar(cost_model.cost_index_nested_loop_join(outer_card, avg_matches));
        if inlj_cost < best_cost {
            best_algorithm = JoinAlgorithm::IndexNestedLoop;
        }
    }
    best_algorithm
}

/// Try to lower a join ON predicate into IndexNestedLoopJoin. Recognized
/// shape: a conjunct `Column(outer) = Column(inner_col)` where the right
/// table has a single-column index on exactly `inner_col` (local). The first
/// such conjunct drives the probe; the other conjuncts come back so the
/// caller keeps them as a residual Filter.
///
/// Returns `(outer_col_idx_in_outer_tuple, IndexHandle, other conjuncts)`.
fn try_match_inlj(
    pred: &Predicate,
    outer_offset: usize,
    right_indexes: &[crate::table::IndexHandle],
) -> Option<(usize, crate::table::IndexHandle, Vec<Predicate>)> {
    let mut conjuncts = flatten_conjuncts(pred.clone());
    let (position, outer_col, handle) =
        conjuncts
            .iter()
            .enumerate()
            .find_map(|(position, conjunct)| {
                let (outer_col, handle) =
                    match_inlj_conjunct(conjunct, outer_offset, right_indexes)?;
                Some((position, outer_col, handle))
            })?;
    conjuncts.remove(position);
    Some((outer_col, handle, conjuncts))
}

/// One conjunct of `try_match_inlj`: `Column = Column` across the boundary
/// with a single-column index on the inner column.
fn match_inlj_conjunct(
    pred: &Predicate,
    outer_offset: usize,
    right_indexes: &[crate::table::IndexHandle],
) -> Option<(usize, crate::table::IndexHandle)> {
    let (l, r) = match pred {
        Predicate::Compare {
            op: crate::sql::ir::expr::CompareOp::Eq,
            left: crate::sql::ir::expr::Expression::Column(l),
            right: crate::sql::ir::expr::Expression::Column(r),
        } => (*l, *r),
        _ => return None,
    };
    // Identify which side is outer (< outer_offset) and which is inner.
    let (outer_col, inner_col_global) = if l < outer_offset && r >= outer_offset {
        (l, r)
    } else if r < outer_offset && l >= outer_offset {
        (r, l)
    } else {
        return None;
    };
    let inner_col_local = inner_col_global - outer_offset;
    for ix in right_indexes {
        if ix.def.columns == [inner_col_local] {
            return Some((outer_col, ix.clone()));
        }
    }
    None
}

/// Try to lower a conjunction into a primary-key point lookup: every column
/// of the primary key (one or several, DB-54) must be pinned by a conjunct
/// `Column(pk) = constant` (or the mirror), in any order. Returns the key in
/// PK column order and the positions in `conjuncts` of the conjuncts it
/// consumed; the caller keeps the others as a residual filter. A prefix of
/// the key, a non-equality, or a value the column type cannot hold exactly
/// (1.5 against INT, out of range) or NULL falls through to the index / scan
/// paths, where the residual filter gives the answer. This is the strongest
/// access path for `WHERE pk = ...`, so callers try it first.
/// `pub(crate)`: the memo planner's leaf candidates share this lowering
/// verbatim (D6) — re-implementing it is forbidden (recheck bug class).
pub(crate) fn try_lower_pk_lookup(
    conjuncts: &[Predicate],
    schema: &Schema,
) -> Option<(Vec<Expression>, Vec<usize>)> {
    let mut key = Vec::with_capacity(schema.primary_key.len());
    let mut used: Vec<usize> = Vec::with_capacity(schema.primary_key.len());
    for &pk_col in &schema.primary_key {
        let (position, value) = conjuncts.iter().enumerate().find_map(|(i, pred)| {
            if used.contains(&i) {
                return None;
            }
            let constant = pinned_constant(pred, pk_col)?;
            // A key read from the outer row (DB-57) is taken here as though
            // its value were good; the kept plan's binding checks the value
            // per row (`pk_key_value`) and plans a row with a bad one on its
            // own, so every row gets the lookup this function would choose.
            if is_outer_key(constant) {
                return Some((i, constant.clone()));
            }
            let value = pk_key_value(constant, &schema.columns[pk_col].ty)?;
            Some((i, Expression::Literal(value)))
        })?;
        used.push(position);
        key.push(value);
    }
    // Negative space: a table always has a key (a hidden one when declared
    // without), so an empty key is never a lookup.
    if key.is_empty() {
        return None;
    }
    assert_eq!(key.len(), schema.primary_key.len());
    Some((key, used))
}

/// Drop the conjuncts at `positions` (the ones a key lookup consumed) from
/// `conjuncts`, keeping the order of the rest.
pub(crate) fn remove_positions(conjuncts: &mut Vec<Predicate>, positions: &[usize]) {
    let count_before = conjuncts.len();
    let mut i = 0;
    conjuncts.retain(|_| {
        i += 1;
        !positions.contains(&(i - 1))
    });
    assert_eq!(
        conjuncts.len() + positions.len(),
        count_before,
        "every position names a conjunct"
    );
}

/// The constant `pred` pins column `col` to, when it is `col = constant`: a
/// literal (also a parameter, a literal by plan time) or a CAST of one
/// (`m.x = CAST(rt.fx AS INT)`), or the same over an outer value
/// (`is_outer_key`).
fn pinned_constant(pred: &Predicate, col: usize) -> Option<&Expression> {
    use crate::sql::ir::expr::CompareOp;
    let Predicate::Compare {
        op: CompareOp::Eq,
        left,
        right,
    } = pred
    else {
        return None;
    };
    match (left, right) {
        (Expression::Column(i), other) | (other, Expression::Column(i)) if *i == col => Some(other),
        _ => None,
    }
}

/// The primary-key value a pinned constant gives a column of type `ty`: its
/// value (`constant_value`), never NULL, coerced by the comparison rule (the
/// key encoder demands the column's exact type: an unconstrained `1` binds
/// as Int64 but a w_id PK is Int32). A cast that fails, a NULL, or a value
/// the column cannot hold gives none, and the conjunct is left to the
/// residual filter, which raises the cast's error or matches no row.
/// Shared by plan time and by the per-row binding of a kept plan (DB-57).
pub(crate) fn pk_key_value(constant: &Expression, ty: &ColumnType) -> Option<crate::types::Value> {
    let value = constant_value(constant)?;
    if matches!(value, crate::types::Value::Null) {
        return None;
    }
    value.coerce_exact(ty)
}

/// The index key a literal gives an index column of type `ty`: the literal,
/// exactly representable in the column type (the IndexScan prefix is
/// key-encoded strictly against it). Shared by plan time and by the per-row
/// binding of a kept plan (DB-57).
pub(crate) fn index_key_value(
    constant: &Expression,
    ty: &ColumnType,
) -> Option<crate::types::Value> {
    match constant {
        Expression::Literal(v) => v.coerce_exact(ty),
        _ => None,
    }
}

/// Whether a key constant is read from the outer row of a correlated
/// subquery (DB-57): an `OuterRef`, or CASTs around one. Only a correlated
/// subquery's kept plan has one; a lookup keyed by it is bound per row.
pub(crate) fn is_outer_key(e: &Expression) -> bool {
    match e {
        Expression::OuterRef { .. } => true,
        Expression::Cast { input, .. } => is_outer_key(input),
        _ => false,
    }
}

/// The value of a literal, or of CASTs around one.
fn constant_value(e: &Expression) -> Option<crate::types::Value> {
    match e {
        Expression::Literal(v) => Some(v.clone()),
        Expression::Cast { input, to } => {
            crate::sql::ir::cast::cast_value(constant_value(input)?, to).ok()
        }
        _ => None,
    }
}

/// Result of attempting to lower a `WHERE` clause into an IndexScan.
/// `pub(crate)`: shared with the memo planner's leaf candidates (D6).
pub(crate) enum IndexLowering {
    /// A single-column equality predicate matched a single-column index.
    /// `handle` is the index; `prefix` is the literal value to scan for (or
    /// an outer value, bound per row by a kept plan, DB-57).
    /// `recheck` is the original predicate, which the caller MUST re-apply
    /// as a Filter above the IndexScan: secondary indexes are unversioned
    /// (raw engine, physical delete on update) while table reads are MVCC,
    /// so a stale index entry can dereference to a snapshot-visible row
    /// whose current indexed value no longer equals `prefix`. The recheck
    /// drops those false positives (E1/O12).
    Matched {
        handle: crate::table::IndexHandle,
        prefix: Vec<Expression>,
        recheck: Predicate,
    },
    /// No index matched. Original predicate returned unchanged so the
    /// caller can drop it onto a `Filter` on top of `SeqScan`.
    Unmatched(Predicate),
}

/// Try to lower `pred` into an IndexScan against any of `indexes`. First
/// cut handles only the simplest indexable shape: a single equality
/// between one indexed column and a literal. Composite indexes, range
/// predicates, and AND-decomposition land in later phases.
/// `pub(crate)`: shared with the memo planner's leaf candidates (D6).
pub(crate) fn try_lower_index_predicate(
    pred: Predicate,
    indexes: &[crate::table::IndexHandle],
) -> IndexLowering {
    // Extract `(col_idx, constant)` from `Compare(Eq, Column(i), Literal(v))`
    // and the mirror `Compare(Eq, Literal(v), Column(i))`; an outer value
    // stands where the literal does (DB-57).
    let extracted = match &pred {
        Predicate::Compare {
            op: crate::sql::ir::expr::CompareOp::Eq,
            left: Expression::Column(i),
            right: constant @ (Expression::Literal(_) | Expression::OuterRef { .. }),
        }
        | Predicate::Compare {
            op: crate::sql::ir::expr::CompareOp::Eq,
            left: constant @ (Expression::Literal(_) | Expression::OuterRef { .. }),
            right: Expression::Column(i),
        } => Some((*i, constant)),
        _ => None,
    };

    if let Some((col_idx, constant)) = extracted {
        for ix in indexes {
            // Only single-column indexes match this simple shape.
            if ix.def.columns == [col_idx] {
                // The IndexScan prefix is key-encoded strictly against the
                // indexed column's type, so lower only when the literal is
                // exactly representable in it. This must live HERE, not
                // just in the binder: prepared statements substitute
                // parameters after binding, so an Int64-bound `$1` against
                // an Int32 index reaches this point un-narrowed. A
                // non-representable literal (`WHERE int32_col = 5e9`)
                // falls back to SeqScan + Filter → correctly zero rows.
                // An outer value is checked the same way per row, by the
                // kept plan's binding (DB-57).
                let prefix = if is_outer_key(constant) {
                    constant.clone()
                } else {
                    match index_key_value(constant, &ix.key_types[0]) {
                        Some(coerced) => Expression::Literal(coerced),
                        None => break,
                    }
                };
                return IndexLowering::Matched {
                    handle: ix.clone(),
                    prefix: vec![prefix],
                    recheck: pred,
                };
            }
        }
    }
    IndexLowering::Unmatched(pred)
}

// ---------------------------------------------------------------------------
// Predicate pushdown (Phase A helpers + Phase B left-leaf lowering).
//
// `plan_select` used to drop the whole `WHERE` as one `Filter` on top of the
// joins — for `FROM a, b WHERE a.x = $1 AND …` that means the join runs over
// the *unfiltered* left table. These helpers split the conjunction and route
// each conjunct to the table it constrains, so a single-table predicate
// shrinks its base scan before the join sees it. (Right-side pushdown and
// join-key promotion are Phase C.)
// ---------------------------------------------------------------------------

/// Flatten a predicate's top-level `AND` chain into its conjuncts. `Or`, `Not`,
/// and `Compare` are leaf conjuncts — an `OR`/`NOT` is one indivisible unit, we
/// never push half of it. Iterative (an explicit stack) so the recursion depth
/// is the parsed `WHERE`'s `AND` nesting, not the call stack.
/// `pub(crate)`: also used by `selinger.rs` to route WHERE conjuncts into
/// per-relation selectivities (O10).
pub(crate) fn flatten_conjuncts(pred: Predicate) -> Vec<Predicate> {
    let mut out = Vec::new();
    let mut stack = vec![pred];
    while let Some(p) = stack.pop() {
        match p {
            Predicate::And(a, b) => {
                // Push right then left so `pop` yields left-to-right order.
                stack.push(*b);
                stack.push(*a);
            }
            leaf => out.push(leaf),
        }
    }
    out
}

/// Collect every column index a predicate references (into the join's running
/// tuple). `Parameter`s and `Literal`s contribute nothing; by plan time
/// parameters are substituted to literals anyway. Duplicates are allowed — the
/// caller only checks each index against a range.
pub(crate) fn referenced_columns(pred: &Predicate, out: &mut Vec<usize>) {
    match pred {
        Predicate::Compare { left, right, .. } => {
            columns_in_expr(left, out);
            columns_in_expr(right, out);
        }
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            referenced_columns(a, out);
            referenced_columns(b, out);
        }
        Predicate::Not(p) => referenced_columns(p, out),
        Predicate::Like { expr, .. } => columns_in_expr(expr, out),
        Predicate::IsNull(expr) => columns_in_expr(expr, out),
        // Only the probe expression touches the OUTER tuple; the subquery's
        // own columns live in a separate coordinate space (and it is
        // uncorrelated). `EXISTS` (expr = None) references no outer column —
        // it stays a residual constant, matching `Bucket::NoColumns` routing.
        Predicate::InSubquery { expr, .. } => {
            if let Some(e) = expr {
                columns_in_expr(e, out);
            }
        }
        // A correlated EXISTS (H4c) references exactly its `outer_cols` in the
        // outer tuple — reporting them is what routes the conjunct to where all
        // those columns are available (a residual Filter for the 6 target
        // queries). The inner template's own columns are a separate space.
        Predicate::CorrelatedExists { outer_cols, .. } => out.extend_from_slice(outer_cols),
    }
}

/// Column indices referenced by an expression (recursing through arithmetic).
fn columns_in_expr(expr: &Expression, out: &mut Vec<usize>) {
    match expr {
        Expression::Column(i) => out.push(*i),
        // A `SubqueryResult` is resolved to a `Literal` before planning, just
        // like `Parameter`; neither references an input column. `OuterRef` is a
        // template placeholder (never in an outer expression being routed) — it
        // names no outer-tuple column, so it contributes nothing.
        Expression::Literal(_)
        | Expression::Parameter(_)
        | Expression::TypedParameter { .. }
        | Expression::SubqueryResult(_)
        | Expression::OuterRef { .. } => {}
        // A correlated scalar (H4c) references exactly its `outer_cols` in the
        // outer tuple — report them so the conjunct routes correctly.
        Expression::CorrelatedScalar { outer_cols, .. } => out.extend_from_slice(outer_cols),
        Expression::BinaryOp { left, right, .. } => {
            columns_in_expr(left, out);
            columns_in_expr(right, out);
        }
        Expression::ExtractYear(arg) => columns_in_expr(arg, out),
        // SUBSTRING references whatever columns its input does; `start`/`length`
        // are constants.
        Expression::Substring { input, .. } => columns_in_expr(input, out),
        Expression::Cast { input, .. } => columns_in_expr(input, out),
        Expression::Function { args, .. } => args.iter().for_each(|a| columns_in_expr(a, out)),
        Expression::Predicate(pred) => referenced_columns(pred, out),
        // A CASE references columns in its branch conditions (via
        // `referenced_columns`) and its branch/else results.
        Expression::Case {
            branches,
            else_expr,
        } => {
            for (pred, result) in branches {
                referenced_columns(pred, out);
                columns_in_expr(result, out);
            }
            if let Some(e) = else_expr {
                columns_in_expr(e, out);
            }
        }
    }
}

/// A table's column range `[start, end)` in the join's running output tuple.
struct TableRange {
    start: usize,
    end: usize,
}

/// Pre-plan every derived table's inner query into a `DerivedScan` leaf,
/// keyed by alias. Recurses through `plan_inner` (so a nested derived table
/// lowers too), carrying the same `JoinSelection` — but NO cross-boundary
/// optimization: the subplan is lowered independently, and the leaf is used
/// as an opaque source (recorded lever). The subquery's schema travels in the
/// `DerivedScan`, so the executor builds it without a catalog lookup.
///
/// Scope limit (honest, exceeds the documented "no cross-boundary
/// optimization"): we call `plan_inner` directly, NOT the active `Planner`.
/// `plan_inner` is the rule-based join *lowering* — it honors the carried
/// `JoinSelection` (so a subplan's own joins still get cost-based algorithm
/// choice under Selinger/memo) but keeps joins in textual order. Join
/// *reordering* lives in `SelingerPlanner`/`VolcanoPlanner::plan`, which we do
/// not re-enter here, so a derived subplan's joins are never reordered even
/// when the outer query is. Threading the active `Planner` through this call
/// (to reorder inside the boundary) is a recorded lever — see docs/plan-tpch.md
/// H4 ("optimization across the boundary recorded as a lever").
fn plan_derived_leaves<CatE>(
    derived: &[DerivedTable],
    catalog: &Catalog<CatE>,
    selection: &JoinSelection,
) -> Result<HashMap<String, PhysOp>>
where
    CatE: StorageEngine,
{
    let mut leaves = HashMap::with_capacity(derived.len());
    for d in derived {
        // A recursive name's leaf is not materialized (it must stay lazy), so
        // it replaces the `DerivedScan` wrapper altogether.
        // NOTE (plan deviation): the owner's design asks for an estimate of ten
        // times the start query's. No planner reads an estimate off a derived
        // leaf: every derived alias is a synthetic `TableId(0)` relation that the
        // cost-based planners price at `DEFAULT_ROW_COUNT`. So the recursive leaf
        // is priced like any derived table, and the 10x rule has no consumer yet.
        match &*d.plan {
            LogicalPlan::WorkTable => {
                leaves.insert(
                    d.alias.clone(),
                    PhysOp::WorkTableScan {
                        alias: d.alias.clone(),
                        schema: d.schema.clone(),
                    },
                );
                continue;
            }
            // Not materialized either: the function's rows stream.
            LogicalPlan::TableFunction { input, call } => {
                leaves.insert(
                    d.alias.clone(),
                    PhysOp::TableFunctionScan {
                        alias: d.alias.clone(),
                        input: Box::new(plan_query_op(input, catalog, selection)?),
                        call: call.clone(),
                        schema: d.schema.clone(),
                    },
                );
                continue;
            }
            LogicalPlan::RecursiveUnion { start, step } => {
                leaves.insert(
                    d.alias.clone(),
                    PhysOp::RecursiveUnion {
                        alias: d.alias.clone(),
                        start: Box::new(plan_query_op(start, catalog, selection)?),
                        step: Box::new(plan_query_op(step, catalog, selection)?),
                        schema: d.schema.clone(),
                    },
                );
                continue;
            }
            _ => {}
        }
        let subplan = match plan_inner((*d.plan).clone(), catalog, selection)? {
            PhysicalPlan::Query(op) => op,
            // A derived table's inner query is always a SELECT, which lowers to
            // a `Query`; anything else is a binder bug.
            _ => {
                return Err(crate::common::Error::Internal(
                    "derived table subquery did not lower to a query".into(),
                ))
            }
        };
        leaves.insert(
            d.alias.clone(),
            PhysOp::DerivedScan {
                alias: d.alias.clone(),
                subplan: Box::new(subplan),
                schema: d.schema.clone(),
            },
        );
    }
    Ok(leaves)
}

/// Lower one SELECT of a recursive union to its operator tree.
fn plan_query_op<CatE>(
    plan: &LogicalPlan,
    catalog: &Catalog<CatE>,
    selection: &JoinSelection,
) -> Result<PhysOp>
where
    CatE: StorageEngine,
{
    match plan_inner(plan.clone(), catalog, selection)? {
        PhysicalPlan::Query(op) => Ok(op),
        _ => Err(crate::common::Error::Internal(
            "recursive query part did not lower to a query".into(),
        )),
    }
}

/// Resolve a FROM relation name to its schema. A derived alias (H4a) resolves
/// to a synthetic schema over its output columns and shadows any catalog
/// table of the same name; every other name is a catalog table.
pub(crate) fn resolve_relation_schema<CatE>(
    name: &str,
    derived: &[DerivedTable],
    catalog: &Catalog<CatE>,
) -> Result<Arc<Schema>>
where
    CatE: StorageEngine,
{
    match derived.iter().find(|d| d.alias == name) {
        Some(d) => Ok(Arc::new(Schema {
            name: d.alias.clone(),
            // Synthetic — not a catalog table; TableId(0) has no stats, so the
            // cost-based planners read the un-ANALYZEd default row count.
            table_id: TableId(0),
            columns: d.schema.clone(),
            primary_key: vec![],
        })),
        None => catalog.get_table(name),
    }
}

/// The index handles usable for a relation's access paths — empty for a
/// derived table (no index paths across the materialization boundary; a
/// recorded lever), the catalog's indexes for a real table.
fn relation_indexes<CatE>(
    name: &str,
    derived: &[DerivedTable],
    schema: &Schema,
    catalog: &Catalog<CatE>,
) -> Result<Vec<crate::table::IndexHandle>>
where
    CatE: StorageEngine,
{
    if derived.iter().any(|d| d.alias == name) {
        Ok(Vec::new())
    } else {
        catalog.indexes_for_table(schema.table_id, schema)
    }
}

/// Column ranges for the left table (index 0) then each joined right table, in
/// textual order — mirroring how `plan_select` grows `outer_offset`. Widths
/// come through `resolve_relation_schema`, so a derived alias contributes its
/// derived-schema width like any table.
fn table_ranges<CatE>(
    left: &Schema,
    joins: &[crate::sql::ir::logical::JoinClause],
    derived: &[DerivedTable],
    catalog: &Catalog<CatE>,
) -> Result<Vec<TableRange>>
where
    CatE: StorageEngine,
{
    let mut ranges = Vec::with_capacity(1 + joins.len());
    let mut end = left.columns.len();
    ranges.push(TableRange { start: 0, end });
    for join in joins {
        let right = resolve_relation_schema(&join.right_table, derived, catalog)?;
        let start = end;
        // A semi or anti join's right columns are not in its output (DB-60),
        // so the next join's columns start where they did.
        if matches!(join.kind, JoinKind::Semi | JoinKind::Anti) {
            ranges.push(TableRange {
                start,
                end: start + right.columns.len(),
            });
            continue;
        }
        end = start + right.columns.len();
        ranges.push(TableRange { start, end });
    }
    Ok(ranges)
}

/// Where a conjunct's columns fall. `SingleTable(k)` iff *every* referenced
/// column is within table `k`'s range; `Spans` if they cross tables (a join or
/// otherwise un-pushable predicate); `NoColumns` for a constant predicate.
enum Bucket {
    SingleTable(usize),
    Spans,
    NoColumns,
}

fn bucket_of(cols: &[usize], ranges: &[TableRange]) -> Bucket {
    let first = match cols.first() {
        Some(&c) => c,
        None => return Bucket::NoColumns,
    };
    let table = match ranges
        .iter()
        .position(|r| first >= r.start && first < r.end)
    {
        Some(t) => t,
        None => return Bucket::Spans,
    };
    let r = &ranges[table];
    if cols.iter().all(|&c| c >= r.start && c < r.end) {
        Bucket::SingleTable(table)
    } else {
        Bucket::Spans
    }
}

/// Re-combine conjuncts into one left-associative `AND`, or `None` if empty.
/// `pub(crate)`: also used by the memo planner's leaf candidates (D6).
pub(crate) fn and_all(preds: Vec<Predicate>) -> Option<Predicate> {
    preds
        .into_iter()
        .reduce(|acc, p| Predicate::And(Box::new(acc), Box::new(p)))
}

/// Build the left leaf scan from the predicates that reference only the left
/// table: lower one to a `PkLookup`/`IndexScan` access path when possible, and
/// drop the rest onto a leaf `Filter`. Left columns sit at offset 0, so the
/// global column indices are already local — no rebasing needed.
///
/// A derived alias (H4a) resolves to its pre-planned `DerivedScan` instead:
/// local predicates become a `Filter` ABOVE the leaf (no pushdown into the
/// subplan, no index / PK access path — recorded lever).
fn build_left_leaf(
    left_preds: Vec<Predicate>,
    schema: &Schema,
    table_name: &str,
    indexes: &[crate::table::IndexHandle],
    derived_leaves: &HashMap<String, PhysOp>,
) -> PhysOp {
    if let Some(scan) = derived_leaves.get(table_name) {
        let mut leaf = scan.clone();
        if let Some(pred) = and_all(left_preds) {
            leaf = PhysOp::Filter {
                input: Box::new(leaf),
                predicate: pred,
            };
        }
        return leaf;
    }
    let mut access: Option<PhysOp> = None;
    let mut leftover: Vec<Predicate> = Vec::new();
    let mut left_preds = left_preds;
    if let Some((pk, used)) = try_lower_pk_lookup(&left_preds, schema) {
        access = Some(PhysOp::PkLookup {
            table: table_name.to_string(),
            pk,
        });
        remove_positions(&mut left_preds, &used);
    }
    for pred in left_preds {
        if access.is_some() {
            leftover.push(pred);
            continue;
        }
        match try_lower_index_predicate(pred, indexes) {
            IndexLowering::Matched {
                handle,
                prefix,
                recheck,
            } => {
                access = Some(PhysOp::IndexScan {
                    table: table_name.to_string(),
                    index: handle.def.name.clone(),
                    prefix,
                });
                // MVCC recheck (see IndexLowering::Matched) — ANDed into the
                // leaf Filter alongside the non-lowered conjuncts.
                leftover.push(recheck);
            }
            IndexLowering::Unmatched(pred) => leftover.push(pred),
        }
    }
    let mut leaf = access.unwrap_or(PhysOp::SeqScan {
        table: table_name.to_string(),
    });
    if let Some(pred) = and_all(leftover) {
        leaf = PhysOp::Filter {
            input: Box::new(leaf),
            predicate: pred,
        };
    }
    leaf
}

/// Shift every column index in an expression by `delta` — negative to
/// rebase a join-tuple index down to a table-local one, positive to
/// raise a local index into a join tuple. One walk for both directions
/// (review fix #5): a new `Expression` variant is handled here exactly
/// once. Underflow is a coordinate-space bug and crashes.
fn shift_expr(expr: Expression, delta: isize) -> Expression {
    match expr {
        Expression::Column(i) => {
            let shifted = i as isize + delta;
            assert!(shifted >= 0, "column {i} shifted below zero by {delta}");
            Expression::Column(shifted as usize)
        }
        lit_or_param @ (Expression::Literal(_)
        | Expression::Parameter(_)
        | Expression::TypedParameter { .. }
        | Expression::SubqueryResult(_)
        // `OuterRef(k)` is a positional index into the outer form's `outer_cols`,
        // NOT a tuple index in this coordinate space — never shifted.
        | Expression::OuterRef { .. }) => lit_or_param,
        // A correlated scalar's `outer_cols` ARE outer-tuple indices — shift them
        // like `Column`s when the whole predicate is rebased.
        Expression::CorrelatedScalar {
            subquery,
            outer_cols,
        } => Expression::CorrelatedScalar {
            subquery,
            outer_cols: shift_indices(outer_cols, delta),
        },
        Expression::BinaryOp { op, left, right } => Expression::BinaryOp {
            op,
            left: Box::new(shift_expr(*left, delta)),
            right: Box::new(shift_expr(*right, delta)),
        },
        Expression::ExtractYear(arg) => Expression::ExtractYear(Box::new(shift_expr(*arg, delta))),
        // Shift columns inside the SUBSTRING input; `start`/`length` are
        // constants in a different (character-offset) space — never shifted.
        Expression::Substring {
            input,
            start,
            length,
        } => Expression::Substring {
            input: Box::new(shift_expr(*input, delta)),
            start,
            length,
        },
        Expression::Cast { input, to } => Expression::Cast {
            input: Box::new(shift_expr(*input, delta)),
            to,
        },
        Expression::Function { id, args } => Expression::Function {
            id,
            args: args.into_iter().map(|a| shift_expr(a, delta)).collect(),
        },
        Expression::Predicate(pred) => Expression::Predicate(Box::new(shift_predicate(*pred, delta))),
        Expression::Case {
            branches,
            else_expr,
        } => Expression::Case {
            branches: branches
                .into_iter()
                .map(|(pred, result)| (shift_predicate(pred, delta), shift_expr(result, delta)))
                .collect(),
            else_expr: else_expr.map(|e| Box::new(shift_expr(*e, delta))),
        },
    }
}

/// Shift every column in a predicate by `delta` (see `shift_expr`).
pub(crate) fn shift_predicate(pred: Predicate, delta: isize) -> Predicate {
    match pred {
        Predicate::Compare { op, left, right } => Predicate::Compare {
            op,
            left: shift_expr(left, delta),
            right: shift_expr(right, delta),
        },
        Predicate::And(a, b) => Predicate::And(
            Box::new(shift_predicate(*a, delta)),
            Box::new(shift_predicate(*b, delta)),
        ),
        Predicate::Or(a, b) => Predicate::Or(
            Box::new(shift_predicate(*a, delta)),
            Box::new(shift_predicate(*b, delta)),
        ),
        Predicate::Not(p) => Predicate::Not(Box::new(shift_predicate(*p, delta))),
        Predicate::Like { expr, pattern } => Predicate::Like {
            expr: shift_expr(expr, delta),
            pattern,
        },
        Predicate::IsNull(expr) => Predicate::IsNull(shift_expr(expr, delta)),
        // Only the probe lives in the (shiftable) outer tuple; the subquery
        // index and inner plan are coordinate-independent.
        Predicate::InSubquery {
            expr,
            subquery,
            negated,
        } => Predicate::InSubquery {
            expr: expr.map(|e| shift_expr(e, delta)),
            subquery,
            negated,
        },
        // A correlated EXISTS's `outer_cols` are outer-tuple indices — shift
        // them; the subquery index and inner template are coordinate-independent.
        Predicate::CorrelatedExists {
            subquery,
            outer_cols,
            negated,
        } => Predicate::CorrelatedExists {
            subquery,
            outer_cols: shift_indices(outer_cols, delta),
            negated,
        },
    }
}

/// Shift a list of tuple-global column indices by `delta` (see `shift_expr`).
/// Underflow is a coordinate-space bug and crashes.
fn shift_indices(indices: Vec<usize>, delta: isize) -> Vec<usize> {
    indices
        .into_iter()
        .map(|i| {
            let shifted = i as isize + delta;
            assert!(shifted >= 0, "column {i} shifted below zero by {delta}");
            shifted as usize
        })
        .collect()
}

/// Build a join's right (inner) leaf from the predicates that reference only
/// that table. The predicates carry *global* join-tuple column indices, so we
/// rebase them to the table's local indices (`- offset`) before lowering — the
/// rebasing is what `build_left_leaf` doesn't need (the left table is at
/// offset 0).
fn build_right_leaf(
    global_preds: Vec<Predicate>,
    schema: &Schema,
    table_name: &str,
    indexes: &[crate::table::IndexHandle],
    offset: usize,
    derived_leaves: &HashMap<String, PhysOp>,
) -> PhysOp {
    let local_preds = global_preds
        .into_iter()
        .map(|p| shift_predicate(p, -(offset as isize)))
        .collect();
    build_left_leaf(local_preds, schema, table_name, indexes, derived_leaves)
}

fn plan_insert<CatE>(
    table_name: String,
    rows: Vec<Vec<crate::sql::ir::expr::Expression>>,
    catalog: &Catalog<CatE>,
) -> Result<PhysOp>
where
    CatE: StorageEngine,
{
    // Evaluate each expression against an empty tuple — INSERT VALUES
    // exprs are literals or pre-substituted parameters, never column
    // refs. (Parameter substitution happens upstream in
    // PreparedStatement::execute; any unsubstituted parameters here are
    // a bug — `Expression::compile` debug-asserts.)
    let rows: Vec<Vec<crate::types::Value>> = rows
        .into_iter()
        .map(|row| row.into_iter().map(|e| e.compile()(&Vec::new())).collect())
        .collect();
    // A value that failed to convert evaluated to NULL and parked its error;
    // raise it now, before the `Insert` operator writes a row (DB-01b D3).
    if let Some(fault) = crate::sql::ir::cast::take_cast_fault() {
        return Err(fault);
    }
    // Validate the table exists at plan time (the builder would also catch a
    // missing table, but this preserves the plan-time error the prior
    // table-construction had).
    catalog.get_table(&table_name)?;
    Ok(PhysOp::Insert {
        table: table_name,
        rows,
    })
}

fn plan_update<CatE>(
    table_name: String,
    set_clauses: Vec<(usize, crate::sql::ir::expr::Expression)>,
    filter: Option<Predicate>,
    catalog: &Catalog<CatE>,
) -> Result<PhysOp>
where
    CatE: StorageEngine,
{
    let schema = catalog.get_table(&table_name)?;
    let indexes = catalog.indexes_for_table(schema.table_id, &schema)?;

    // Same IndexScan lowering as plan_select. Index-driven updates are
    // common in OLTP: `UPDATE customer SET … WHERE c_id = ?`.
    let mut child: PhysOp;
    let mut residual_filter: Option<Predicate> = filter;
    if let Some(pred) = residual_filter {
        let mut conjuncts = flatten_conjuncts(pred.clone());
        if let Some((pk, used)) = try_lower_pk_lookup(&conjuncts, &schema) {
            child = PhysOp::PkLookup {
                table: table_name.clone(),
                pk,
            };
            remove_positions(&mut conjuncts, &used);
            residual_filter = and_all(conjuncts);
        } else {
            match try_lower_index_predicate(pred, &indexes) {
                IndexLowering::Matched {
                    handle,
                    prefix,
                    recheck,
                } => {
                    child = PhysOp::IndexScan {
                        table: table_name.clone(),
                        index: handle.def.name.clone(),
                        prefix,
                    };
                    // MVCC recheck (see IndexLowering::Matched). Vital here:
                    // a false positive would UPDATE the wrong row.
                    residual_filter = Some(recheck);
                }
                IndexLowering::Unmatched(pred) => {
                    child = PhysOp::SeqScan {
                        table: table_name.clone(),
                    };
                    residual_filter = Some(pred);
                }
            }
        }
    } else {
        child = PhysOp::SeqScan {
            table: table_name.clone(),
        };
    }
    if let Some(pred) = residual_filter {
        child = PhysOp::Filter {
            input: Box::new(child),
            predicate: pred,
        };
    }

    Ok(PhysOp::Update {
        table: table_name,
        input: Box::new(child),
        set: set_clauses,
    })
}

fn plan_delete<CatE>(
    table_name: String,
    filter: Option<Predicate>,
    catalog: &Catalog<CatE>,
) -> Result<PhysOp>
where
    CatE: StorageEngine,
{
    let schema = catalog.get_table(&table_name)?;
    let indexes = catalog.indexes_for_table(schema.table_id, &schema)?;

    let mut child: PhysOp;
    let mut residual_filter: Option<Predicate> = filter;
    if let Some(pred) = residual_filter {
        let mut conjuncts = flatten_conjuncts(pred.clone());
        if let Some((pk, used)) = try_lower_pk_lookup(&conjuncts, &schema) {
            child = PhysOp::PkLookup {
                table: table_name.clone(),
                pk,
            };
            remove_positions(&mut conjuncts, &used);
            residual_filter = and_all(conjuncts);
        } else {
            match try_lower_index_predicate(pred, &indexes) {
                IndexLowering::Matched {
                    handle,
                    prefix,
                    recheck,
                } => {
                    child = PhysOp::IndexScan {
                        table: table_name.clone(),
                        index: handle.def.name.clone(),
                        prefix,
                    };
                    // MVCC recheck (see IndexLowering::Matched). Vital here:
                    // a false positive would DELETE the wrong row.
                    residual_filter = Some(recheck);
                }
                IndexLowering::Unmatched(pred) => {
                    child = PhysOp::SeqScan {
                        table: table_name.clone(),
                    };
                    residual_filter = Some(pred);
                }
            }
        }
    } else {
        child = PhysOp::SeqScan {
            table: table_name.clone(),
        };
    }
    if let Some(pred) = residual_filter {
        child = PhysOp::Filter {
            input: Box::new(child),
            predicate: pred,
        };
    }
    Ok(PhysOp::Delete {
        table: table_name,
        input: Box::new(child),
    })
}

/// Render an EXPLAIN string for a `PhysicalPlan`. For query plans this walks
/// the `PhysOp` IR directly (engine-free — no build, no scan); for descriptors
/// it emits a one-line summary.
/// `pub(crate)`: the memo planner renders its own EXPLAIN arm (T17-A.6).
/// The inner plans of every subquery reachable from a `SELECT`, each paired
/// with a provenance label: `None` for a subquery on the statement's OWN SELECT,
/// `Some(alias)` for one buried inside a derived table `alias`. Order is
/// deterministic and depth-first: the SELECT's own subqueries first (scalar,
/// then IN/EXISTS, then correlated), then each derived table in FROM order,
/// recursing into its plan. Empty for any non-`SELECT` or a `SELECT` with no
/// subqueries. A correlated template still carries its `OuterRef` placeholders
/// (rendered as `outer{k}`), so EXPLAIN shows the correlation shape unresolved.
///
/// Recursing into `derived` is what makes a Q22-shaped statement — every
/// subquery buried in the derived, the outer SELECT carrying none — render its
/// `Subquery[i]` trailers at all (EXPLAIN was blind to them before).
fn subquery_plans_of(logical: &LogicalPlan) -> Vec<(Option<String>, LogicalPlan)> {
    match logical {
        LogicalPlan::Select {
            derived,
            scalar_subqueries,
            in_subqueries,
            correlated_subqueries,
            ..
        } => {
            let mut plans: Vec<(Option<String>, LogicalPlan)> = scalar_subqueries
                .iter()
                .chain(in_subqueries.iter())
                .chain(correlated_subqueries.iter())
                .map(|plan| (None, plan.clone()))
                .collect();
            for table in derived {
                for (inner_label, plan) in subquery_plans_of(&table.plan) {
                    // The subquery lives inside this derived table; a deeper
                    // `inner_label` extends the provenance path (`d0 > d1`).
                    let label = match inner_label {
                        None => table.alias.clone(),
                        Some(inner) => format!("{} > {}", table.alias, inner),
                    };
                    plans.push((Some(label), plan));
                }
            }
            plans
        }
        // An UPDATE / DELETE's own subqueries (it has no derived tables).
        other => match other.subquery_lists() {
            Some((scalar, in_sets, correlated)) => scalar
                .iter()
                .chain(in_sets)
                .chain(correlated)
                .map(|plan| (None, plan.clone()))
                .collect(),
            None => Vec::new(),
        },
    }
}

pub(crate) fn render_explain(plan: &PhysicalPlan) -> String {
    match plan {
        PhysicalPlan::Query(physop) => physop.explain(0),
        PhysicalPlan::CreateTable { name, .. } => format!("CreateTable({})\n", name),
        PhysicalPlan::CreateIndex { name, table, .. } => {
            format!("CreateIndex({name} on {table})\n")
        }
        PhysicalPlan::Analyze { table } => format!("Analyze({})\n", table),
        PhysicalPlan::BeginTxn => "BeginTxn\n".to_string(),
        PhysicalPlan::CommitTxn => "CommitTxn\n".to_string(),
        PhysicalPlan::AbortTxn => "AbortTxn\n".to_string(),
        PhysicalPlan::Explain(text) => {
            // Inner Explain already carries a rendered, newline-terminated string.
            // Indent each line so the nesting is visible in the output.
            let indented: String = text.lines().map(|l| format!("  {}\n", l)).collect();
            format!("Explain\n{}", indented)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::buffer::BufferPoolManager;
    use crate::catalog::{Schema, TableId};
    use crate::common::Error;
    use crate::engines::btree::BTreeEngine;
    use crate::execution::build::build_executor;
    use crate::sql::binder::Binder;
    use crate::sql::frontend::parse;
    use crate::storage::FileDiskManager;
    use crate::types::{ColumnType, Value};
    use tempfile::TempDir;

    struct TestEnv {
        engine: Arc<BTreeEngine>,
        catalog: Arc<Catalog<BTreeEngine>>,
        binder: Binder<BTreeEngine>,
        _dir: TempDir,
    }

    fn setup() -> TestEnv {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let dm = FileDiskManager::create(&path).unwrap();
        let bpm = BufferPoolManager::new(512, dm);
        let engine = Arc::new(BTreeEngine::new(bpm).unwrap());
        let catalog = Arc::new(Catalog::open(engine.clone()).unwrap());
        let binder = Binder::new(catalog.clone());
        TestEnv {
            engine,
            catalog,
            binder,
            _dir: dir,
        }
    }

    fn create_warehouse(env: &TestEnv) {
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
        env.catalog
            .create_table("warehouse".into(), schema)
            .unwrap();
    }

    fn plan_sql(env: &TestEnv, sql: &str) -> PhysicalPlan {
        let stmts = parse(sql).unwrap();
        let logical = env.binder.bind(stmts.into_iter().next().unwrap()).unwrap();
        plan(logical, &env.catalog).unwrap()
    }

    // ---- DDL / TC variants ----

    #[test]
    fn plans_create_table_to_descriptor() {
        let env = setup();
        let p = plan_sql(&env, "CREATE TABLE t (id INT PRIMARY KEY)");
        assert!(matches!(p, PhysicalPlan::CreateTable { .. }));
    }

    #[test]
    fn plans_transaction_control_to_descriptors() {
        let env = setup();
        assert!(matches!(plan_sql(&env, "BEGIN"), PhysicalPlan::BeginTxn));
        assert!(matches!(plan_sql(&env, "COMMIT"), PhysicalPlan::CommitTxn));
        assert!(matches!(plan_sql(&env, "ROLLBACK"), PhysicalPlan::AbortTxn));
    }

    // ---- SELECT shapes ----

    #[test]
    fn plans_select_star_to_seq_scan_only() {
        let env = setup();
        create_warehouse(&env);
        let p = plan_sql(&env, "SELECT * FROM warehouse");
        match p {
            PhysicalPlan::Query(physop) => {
                let tree = physop.explain(0);
                assert_eq!(tree, "SeqScan(warehouse)\n");
            }
            _ => panic!(),
        }
    }

    #[test]
    fn plans_select_with_where_to_filter_chain() {
        let env = setup();
        create_warehouse(&env);
        // Non-PK predicate (w_ytd is column 1, not the PK) → scan + filter.
        let p = plan_sql(&env, "SELECT w_id FROM warehouse WHERE w_ytd = 100");
        match p {
            PhysicalPlan::Query(physop) => {
                let tree = physop.explain(0);
                let expected = "\
Projection([0])
  Filter
    SeqScan(warehouse)
";
                assert_eq!(tree, expected);
            }
            _ => panic!(),
        }
    }

    #[test]
    fn plans_select_with_pk_equality_lowers_to_pk_lookup() {
        let env = setup();
        create_warehouse(&env);
        // w_id is the PK → a point lookup, not scan + filter.
        let p = plan_sql(&env, "SELECT w_id FROM warehouse WHERE w_id = 1");
        match p {
            PhysicalPlan::Query(physop) => {
                let tree = physop.explain(0);
                let expected = "\
Projection([0])
  PkLookup(warehouse)
";
                assert_eq!(tree, expected);
            }
            _ => panic!(),
        }
    }

    #[test]
    fn plans_select_with_full_chain() {
        let env = setup();
        create_warehouse(&env);
        // Non-PK predicate keeps the full scan + filter chain under the wrappers.
        let p = plan_sql(&env, "SELECT w_id FROM warehouse WHERE w_ytd = 100 LIMIT 3");
        match p {
            PhysicalPlan::Query(physop) => {
                let tree = physop.explain(0);
                // Order is: SeqScan → Filter → Projection → Limit (outermost wraps inward)
                let expected = "\
Limit(3)
  Projection([0])
    Filter
      SeqScan(warehouse)
";
                assert_eq!(tree, expected);
            }
            _ => panic!(),
        }
    }

    // ---- INSERT / UPDATE / DELETE ----

    #[test]
    fn plans_insert_to_insert_op_and_drives() {
        let env = setup();
        create_warehouse(&env);
        let p = plan_sql(&env, "INSERT INTO warehouse VALUES (1, 1000), (2, 2000)");
        match p {
            PhysicalPlan::Query(physop) => {
                let mut exec = build_executor(&physop, &env.engine, &env.catalog).unwrap();
                assert_eq!(exec.next().unwrap(), Some(vec![Value::Int64(2)]));
                assert_eq!(exec.next().unwrap(), None);
            }
            _ => panic!(),
        }
    }

    #[test]
    fn plans_update_with_where_and_drives() {
        let env = setup();
        create_warehouse(&env);
        // Seed: 1, 1000; 2, 2000.
        let seed = plan_sql(&env, "INSERT INTO warehouse VALUES (1, 1000), (2, 2000)");
        if let PhysicalPlan::Query(physop) = seed {
            build_executor(&physop, &env.engine, &env.catalog)
                .unwrap()
                .next()
                .unwrap();
        }
        // UPDATE w_ytd to 9999 WHERE w_id = 1.
        let p = plan_sql(&env, "UPDATE warehouse SET w_ytd = 9999 WHERE w_id = 1");
        match p {
            PhysicalPlan::Query(physop) => {
                // Verify the explain shape (engine-free, off the IR).
                let tree = physop.explain(0);
                assert!(tree.starts_with("Update(warehouse, set_cols=[1])"));
                assert!(tree.contains("PkLookup(warehouse)"));
                let mut exec = build_executor(&physop, &env.engine, &env.catalog).unwrap();
                assert_eq!(exec.next().unwrap(), Some(vec![Value::Int64(1)]));
            }
            _ => panic!(),
        }
    }

    #[test]
    fn plans_delete_with_where() {
        let env = setup();
        create_warehouse(&env);
        let p = plan_sql(&env, "DELETE FROM warehouse WHERE w_id = 99");
        match p {
            PhysicalPlan::Query(physop) => {
                let tree = physop.explain(0);
                assert!(tree.starts_with("Delete(warehouse)"));
                assert!(tree.contains("PkLookup(warehouse)"));
            }
            _ => panic!(),
        }
    }

    // ---- EXPLAIN ----

    #[test]
    fn plans_explain_returns_tree_string() {
        let env = setup();
        create_warehouse(&env);
        let p = plan_sql(&env, "EXPLAIN SELECT w_id FROM warehouse WHERE w_id = 1");
        match p {
            PhysicalPlan::Explain(text) => {
                assert!(text.contains("Projection"));
                assert!(text.contains("PkLookup(warehouse)"));
            }
            _ => panic!(),
        }
    }

    #[test]
    fn plans_explain_for_ddl_emits_descriptor_line() {
        let env = setup();
        let p = plan_sql(&env, "EXPLAIN CREATE TABLE t (id INT PRIMARY KEY)");
        match p {
            PhysicalPlan::Explain(text) => {
                assert!(text.starts_with("CreateTable(t)"));
            }
            _ => panic!(),
        }
    }

    // Regression: `render_explain` used to emit the stub "Explain[nested]\n"
    // when the inner plan was itself a `PhysicalPlan::Explain`, dropping the
    // inner text. The SQL surface forbids nested EXPLAIN at the parser layer
    // ("Explain must be root of the plan"), so we hand-build the nested
    // LogicalPlan to exercise the planner branch directly. The fix remains
    // load-bearing for any internal caller that constructs nested plans (e.g.
    // future optimizer rewrites or hand-built test plans).
    #[test]
    fn plans_nested_explain_preserves_inner_render() {
        let env = setup();
        create_warehouse(&env);
        let stmts = parse("EXPLAIN SELECT w_id FROM warehouse WHERE w_id = 1").unwrap();
        let inner_logical = env.binder.bind(stmts.into_iter().next().unwrap()).unwrap();
        let nested = LogicalPlan::Explain(Box::new(inner_logical));
        let p = plan(nested, &env.catalog).unwrap();
        match p {
            PhysicalPlan::Explain(text) => {
                assert!(text.starts_with("Explain\n"), "got: {}", text);
                assert!(
                    !text.contains("Explain[nested]"),
                    "old stub leaked: {}",
                    text
                );
                assert!(text.contains("  Projection"), "got: {}", text);
                assert!(text.contains("PkLookup(warehouse)"), "got: {}", text);
                for line in text.lines().skip(1).filter(|l| !l.is_empty()) {
                    assert!(line.starts_with("  "), "unindented inner line: {:?}", line);
                }
            }
            _ => panic!(),
        }
    }

    // ---- Error paths ----

    // ---- PlannerStrategy ----

    #[test]
    fn rule_based_planner_strategy_matches_free_function() {
        let env = setup();
        create_warehouse(&env);
        let stmts = parse("SELECT w_id FROM warehouse WHERE w_id = 1 LIMIT 3").unwrap();
        let logical_a = env
            .binder
            .bind(stmts.clone().into_iter().next().unwrap())
            .unwrap();
        let logical_b = env.binder.bind(stmts.into_iter().next().unwrap()).unwrap();

        let free = plan(logical_a, &env.catalog).unwrap();
        let via_strategy = RuleBasedPlanner.plan(logical_b, &env.catalog).unwrap();

        let (free_tree, strat_tree) = match (free, via_strategy) {
            (PhysicalPlan::Query(a), PhysicalPlan::Query(b)) => (a.explain(0), b.explain(0)),
            _ => panic!("expected two query plans"),
        };
        assert_eq!(free_tree, strat_tree);
        assert_eq!(RuleBasedPlanner.name(), "rule-based");
    }

    #[test]
    fn plan_on_unknown_table_errors() {
        // The binder normally catches unknown tables. Bypass it by
        // constructing a `LogicalPlan` directly to exercise the planner's
        // own catalog lookup path.
        let env = setup();
        let logical = LogicalPlan::Select {
            table: "nonexistent".to_string(),
            joins: vec![],
            derived: vec![],
            scalar_subqueries: vec![],
            in_subqueries: vec![],
            correlated_subqueries: vec![],
            projection: vec![],
            aggregates: vec![],
            select_list: vec![],
            filter: None,
            order_by: vec![],
            having: None,
            limit: None,
        };
        match plan(logical, &env.catalog) {
            Err(Error::TableNotFound { name }) => assert_eq!(name, "nonexistent"),
            other => panic!("expected TableNotFound, got {:?}", other.err()),
        }
    }

    // ---- Predicate-pushdown helpers (Phase A) ----

    fn col(i: usize) -> Expression {
        Expression::Column(i)
    }
    fn lit(n: i32) -> Expression {
        Expression::Literal(Value::Int32(n))
    }
    fn eq(l: Expression, r: Expression) -> Predicate {
        Predicate::Compare {
            op: crate::sql::ir::expr::CompareOp::Eq,
            left: l,
            right: r,
        }
    }
    fn and(a: Predicate, b: Predicate) -> Predicate {
        Predicate::And(Box::new(a), Box::new(b))
    }

    #[test]
    fn flatten_conjuncts_splits_only_top_level_and() {
        // `A AND B AND C` flattens to three conjuncts...
        let p = and(
            and(eq(col(0), lit(1)), eq(col(1), lit(2))),
            eq(col(2), lit(3)),
        );
        assert_eq!(flatten_conjuncts(p).len(), 3);
        // ...a bare compare is one conjunct...
        assert_eq!(flatten_conjuncts(eq(col(0), lit(1))).len(), 1);
        // ...and an `OR` is never split (one indivisible unit).
        let or = Predicate::Or(Box::new(eq(col(0), lit(1))), Box::new(eq(col(1), lit(2))));
        assert_eq!(flatten_conjuncts(and(eq(col(2), lit(3)), or)).len(), 2);
    }

    #[test]
    fn referenced_columns_walks_arithmetic_and_logic() {
        // Plain compare.
        let mut cols = Vec::new();
        referenced_columns(&eq(col(0), lit(5)), &mut cols);
        assert_eq!(cols, vec![0]);

        // Arithmetic on a side recurses: `col3 + col4 = col7`.
        let arith = Expression::BinaryOp {
            op: crate::sql::ir::expr::BinaryOp::Add,
            left: Box::new(col(3)),
            right: Box::new(col(4)),
        };
        let mut cols = Vec::new();
        referenced_columns(&eq(arith, col(7)), &mut cols);
        cols.sort();
        assert_eq!(cols, vec![3, 4, 7]);

        // `Not`/`And` recurse into their operands.
        let mut cols = Vec::new();
        let p = Predicate::Not(Box::new(and(eq(col(1), lit(0)), eq(col(2), lit(0)))));
        referenced_columns(&p, &mut cols);
        cols.sort();
        assert_eq!(cols, vec![1, 2]);
    }

    #[test]
    fn bucket_of_classifies_table_membership() {
        // Two tables: left = cols [0,2), right = cols [2,5).
        let ranges = vec![
            TableRange { start: 0, end: 2 },
            TableRange { start: 2, end: 5 },
        ];
        assert!(matches!(
            bucket_of(&[0, 1], &ranges),
            Bucket::SingleTable(0)
        ));
        assert!(matches!(
            bucket_of(&[2, 4], &ranges),
            Bucket::SingleTable(1)
        ));
        // Crosses both tables → a join/residual predicate.
        assert!(matches!(bucket_of(&[1, 3], &ranges), Bucket::Spans));
        // No columns → a constant predicate.
        assert!(matches!(bucket_of(&[], &ranges), Bucket::NoColumns));
        // Out of range → Spans (un-pushable, the safe default).
        assert!(matches!(bucket_of(&[9], &ranges), Bucket::Spans));
    }

    // ---- Phase B: left-table predicate pushdown (end-to-end) ----

    fn create_district(env: &TestEnv) {
        let schema = Schema {
            name: "district".into(),
            table_id: TableId(1),
            columns: vec![
                ColumnDef {
                    name: "d_id".into(),
                    ty: ColumnType::Int32,
                    nullable: false,
                    default: None,
                },
                ColumnDef {
                    name: "d_w_id".into(),
                    ty: ColumnType::Int32,
                    nullable: false,
                    default: None,
                },
                ColumnDef {
                    name: "d_ytd".into(),
                    ty: ColumnType::Int64,
                    nullable: false,
                    default: None,
                },
            ],
            primary_key: vec![0],
        };
        env.catalog.create_table("district".into(), schema).unwrap();
    }

    /// Descend through `Projection`/`Filter` wrappers to the first other op.
    fn skip_to_join(op: &PhysOp) -> &PhysOp {
        match op {
            PhysOp::Projection { input, .. } | PhysOp::Filter { input, .. } => skip_to_join(input),
            other => other,
        }
    }

    #[test]
    fn join_promotes_equi_key_to_hashjoin_with_left_pushdown() {
        // `FROM warehouse, district WHERE w_ytd = 100 AND d_w_id = w_id`:
        //  - `w_ytd = 100` (warehouse-only) is pushed onto the left leaf (a
        //    `Filter`, since `w_ytd` is neither PK nor indexed) BELOW the join
        //    (Phase B).
        //  - `d_w_id = w_id` (an equi-predicate across the two tables) is
        //    promoted to the join key; with no index on `d_w_id` the join becomes
        //    a `HashJoin` (Phase C.1 + D). Nothing is left over → no top `Filter`.
        let env = setup();
        create_warehouse(&env);
        create_district(&env);
        let p = plan_sql(
            &env,
            "SELECT w_id FROM warehouse, district WHERE w_ytd = 100 AND d_w_id = w_id",
        );
        let physop = match p {
            PhysicalPlan::Query(op) => op,
            other => panic!("expected Query, got {:?}", std::mem::discriminant(&other)),
        };
        match skip_to_join(&physop) {
            PhysOp::HashJoin { outer, .. } => assert!(
                matches!(outer.as_ref(), PhysOp::Filter { .. }),
                "left predicate not pushed below the join; outer = {:?}",
                outer
            ),
            other => panic!("expected HashJoin (equi-key promoted), got {:?}", other),
        }
    }

    #[test]
    fn join_pushes_right_table_predicate_onto_the_inner() {
        // `d_ytd = 5` touches only `district` (the right table) → pushed onto the
        // HashJoin's inner leaf (rebased to district-local columns), so the inner
        // is a `Filter`, not a bare `SeqScan`. `d_w_id = w_id` is the join key.
        let env = setup();
        create_warehouse(&env);
        create_district(&env);
        let p = plan_sql(
            &env,
            "SELECT w_id FROM warehouse, district WHERE d_ytd = 5 AND d_w_id = w_id",
        );
        let physop = match p {
            PhysicalPlan::Query(op) => op,
            other => panic!("expected Query, got {:?}", std::mem::discriminant(&other)),
        };
        match skip_to_join(&physop) {
            PhysOp::HashJoin { inner, .. } => assert!(
                matches!(inner.as_ref(), PhysOp::Filter { .. }),
                "right predicate not pushed onto the inner; inner = {:?}",
                inner
            ),
            other => panic!("expected HashJoin, got {:?}", other),
        }
    }
}
