//! `PhysOp` — the model-neutral physical plan IR.
//!
//! A planner emits a `PhysOp` tree; an `ExecutionModel` compiles it into its
//! own runnable form (`Volcano` → a pull operator tree, `Push` → a push
//! pipeline). It is the seam that makes execution-model interchange *real*:
//! both models read the same neutral plan and build differently.
//!
//! ## Data-only by design
//!
//! `PhysOp` carries **names, ASTs, and column indices** — never `Arc<Table>`
//! handles, never closures, never engine generics. Runtime handles are
//! re-resolved against the catalog/engine by the builder; the `Predicate` /
//! `Expression` ASTs are re-compiled to closures at build time (see
//! `Predicate::compile`). That keeps the IR a pure value: cloneable,
//! inspectable, and serde-clean (the Phase-19 plan-store / workload-log
//! prerequisite).
//!
//! ## What the planner decides vs. what the builder does
//!
//! The planner keeps all its intelligence — cost-based join-algorithm choice,
//! index selection — and *records the decision in the variant it emits*
//! (`NestedLoopJoin` vs `HashJoin` vs `IndexNestedLoopJoin`). The builder is
//! mechanical: it constructs exactly the operator the variant names.
//!
//! ## PK lookup
//!
//! `PkLookup` is a single-row primary-key access — the planner emits it when a
//! `WHERE` pins a single-column PK by equality (`WHERE pk = lit`), in place of
//! `SeqScan + Filter`. Composite PKs fall back to scan+filter for now.

use serde::{Deserialize, Serialize};

use crate::common::{Error, Result};
use crate::execution::build::{TableCache, TableSource};
use crate::sql::ir::expr::{Expression, Predicate};
use crate::sql::ir::logical::{AggregateSpec, JoinKind, OrderDir, TableFunctionCall};
use crate::sql::planner::{index_key_value, is_outer_key, pk_key_value};
use crate::storage::StorageEngine;
use crate::types::Value;

/// One node of a physical plan. Children are owned `Box<PhysOp>`, so a plan
/// is a self-contained value tree. Tables and indexes are referenced by name
/// and resolved against the catalog when an `ExecutionModel` builds the node.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PhysOp {
    /// Full-table scan in PK order.
    SeqScan { table: String },

    /// Range scan over a secondary index whose leading columns equal `prefix`:
    /// literals of the index column types, or, in a correlated subquery's
    /// kept plan only, outer values that `bind_outer_refs` turns into such
    /// literals per outer row (DB-57).
    IndexScan {
        table: String,
        index: String,
        prefix: Vec<Expression>,
    },

    /// Single-row lookup by primary key. `pk` holds the PK column values as
    /// literals coerced to the PK column types, or, in a correlated
    /// subquery's kept plan only, outer values (CASTs of them) that
    /// `bind_outer_refs` turns into such literals per outer row (DB-57).
    PkLookup { table: String, pk: Vec<Expression> },

    /// Materialized FROM-subquery (H4a). A leaf of the outer plan: the inner
    /// `subplan` runs, its rows are buffered, and the outer plan reads them as
    /// though scanning a table of `schema`. `alias` is the name the outer
    /// query used (rendered by EXPLAIN). The schema travels in the IR, so the
    /// executor builds this leaf without any catalog lookup. No predicate
    /// pushdown into `subplan` and no index paths (recorded lever): a WHERE on
    /// a derived column becomes a `Filter` ABOVE this leaf, never below the
    /// materialization boundary.
    DerivedScan {
        alias: String,
        subplan: Box<PhysOp>,
        schema: Vec<crate::catalog::ColumnDef>,
    },

    /// Row-wise selection: keep rows where `predicate` holds.
    Filter {
        input: Box<PhysOp>,
        predicate: Predicate,
    },

    /// Narrow / reorder columns. `cols` indexes into the input's schema.
    Projection {
        input: Box<PhysOp>,
        cols: Vec<usize>,
    },

    /// Row-level computed projection (H2b): emit one output column per
    /// `Expression`, evaluated against the input tuple. Subsumes
    /// `Projection` when the display is more than a column subset/reorder
    /// (`SELECT a + b`, `SELECT 100.00 * SUM(x) / SUM(y)`, reorderings like
    /// `SELECT COUNT(*), region`). Coordinates match the binder rule: input
    /// tuple when the plan is unaggregated, aggregate output row otherwise.
    Compute {
        input: Box<PhysOp>,
        exprs: Vec<Expression>,
    },

    /// Block nested-loop join. `inner` is the materialized side (today always
    /// a `SeqScan` of the right table). `on` is the ON predicate over the
    /// concatenated `outer || inner` tuple; `None` is a cross join. `kind`
    /// selects inner vs `LEFT OUTER` (H3b): under `LeftOuter`, the full `on`
    /// runs per pair (R1) and any left row that matches nothing emits padded
    /// with a right side of NULLs.
    NestedLoopJoin {
        outer: Box<PhysOp>,
        inner: Box<PhysOp>,
        on: Option<Predicate>,
        kind: JoinKind,
    },

    /// Index nested-loop join: probe `inner_index` on `inner_table` once per
    /// outer row, keyed by the outer columns `outer_key_cols`.
    IndexNestedLoopJoin {
        outer: Box<PhysOp>,
        inner_table: String,
        inner_index: String,
        outer_key_cols: Vec<usize>,
    },

    /// Hash equi-join: build a hash table on `inner` keyed by `inner_keys`
    /// (expressions over the inner's local columns), probe with `outer_keys`
    /// (over the outer tuple); part `i` of one matches part `i` of the other
    /// (DB-55: several parts, and expressions, not only one column). A key
    /// with a NULL part never matches (SQL equi-join).
    /// `kind` selects inner vs `LEFT OUTER` (H3b). `residual` is the rest of
    /// a compound ON after the hashed equi conjunct is removed (Q13's
    /// `o_comment NOT LIKE …`) — evaluated per candidate pair over the
    /// concatenated `outer || inner` tuple; a `LeftOuter` probe that finds no
    /// surviving pair emits the left row padded with NULLs. `None` for a bare
    /// equi join (inner, or a single-conjunct outer ON). `Semi` / `Anti`
    /// (DB-60) emit outer rows only and never carry a residual; their `inner`
    /// is one table's scan or lookup, optionally filtered.
    HashJoin {
        outer: Box<PhysOp>,
        inner: Box<PhysOp>,
        outer_keys: Vec<Expression>,
        inner_keys: Vec<Expression>,
        kind: JoinKind,
        residual: Option<Predicate>,
    },

    /// Merge equi-join (17-B): both inputs must arrive sorted ascending on
    /// their key columns — the planner guarantees it (Sort enforcer).
    /// NULL keys never match (SQL equi-join).
    MergeJoin {
        left: Box<PhysOp>,
        right: Box<PhysOp>,
        left_key_col: usize,
        right_key_col: usize,
    },

    /// Aggregation. `group_by` empty: whole-relation, one output row.
    /// Non-empty: one row per distinct key — key columns (input
    /// coordinates, in `group_by` order) then aggregates.
    HashAggregate {
        input: Box<PhysOp>,
        group_by: Vec<usize>,
        aggregates: Vec<AggregateSpec>,
    },

    /// In-memory sort by `keys` (column index + direction), major-to-minor.
    Sort {
        input: Box<PhysOp>,
        keys: Vec<(usize, OrderDir)>,
    },

    /// Pass through at most `max_rows` rows, then stop.
    Limit { input: Box<PhysOp>, max_rows: usize },

    /// Insert pre-evaluated literal rows (INSERT VALUES). Yields a row count.
    Insert {
        table: String,
        rows: Vec<Vec<Value>>,
    },

    /// Update columns of rows produced by `input`. Each `(col, expr)` computes
    /// the new value of `col` from the input row. Yields a row count.
    Update {
        table: String,
        input: Box<PhysOp>,
        set: Vec<(usize, Expression)>,
    },

    /// Delete rows produced by `input` (by their PK). Yields a row count.
    Delete { table: String, input: Box<PhysOp> },

    /// The source of a `SELECT` with no FROM clause: exactly one row with no
    /// columns. Appended last for bincode discriminant stability.
    OneRow,

    /// `start UNION ALL step` of a `WITH RECURSIVE` name (SQL-6), the leaf a
    /// FROM-list use of that name lowers to. Rows are produced lazily, one
    /// round at a time: the `start` rows first, then, per round, the `step`
    /// rows computed from the previous round's rows (the work table, read by
    /// the `WorkTableScan` inside `step`), until a round is empty. `schema`
    /// names the output columns, as for `DerivedScan`.
    RecursiveUnion {
        alias: String,
        start: Box<PhysOp>,
        step: Box<PhysOp>,
        schema: Vec<crate::catalog::ColumnDef>,
    },

    /// The previous round's rows of the enclosing `RecursiveUnion`; a leaf of
    /// its `step` only.
    WorkTableScan {
        alias: String,
        schema: Vec<crate::catalog::ColumnDef>,
    },

    /// A table function in FROM (DB-45): for each `input` row, that row with
    /// each of the call's rows appended, produced one at a time (never
    /// materialized). `schema` is the input columns then the call's.
    TableFunctionScan {
        alias: String,
        input: Box<PhysOp>,
        call: TableFunctionCall,
        schema: Vec<crate::catalog::ColumnDef>,
    },

    /// Each `input` row with its 1-based position appended (Int64), the
    /// count restarting where the `partition` columns change (DB-53,
    /// `row_number() OVER (...)`). The input arrives sorted.
    RowNumber {
        input: Box<PhysOp>,
        partition: Vec<usize>,
    },

    /// The rows of every input, in input order (DB-53, UNION ALL). Every
    /// input has the same column count and types (the planner put a
    /// `Compute` over a branch that converts).
    UnionAll { inputs: Vec<PhysOp> },
}

impl PhysOp {
    /// Render this plan as an indented tree, one operator per line, each line
    /// terminated by `\n`. Engine-free — reads only the IR — so EXPLAIN and
    /// plan-shape tests never have to build or scan.
    ///
    /// This IR renderer is the source of truth for SQL `EXPLAIN` output; its
    /// line formats may differ from the runtime operators' own
    /// `Executor::explain` debug rendering. An operator's explain can print
    /// runtime-only facts the IR cannot know — e.g. `HashJoin` prints its
    /// `build_size` (and a materialized-inner row/key-group count), whereas the
    /// IR prints `inner_key` and renders the inner subtree instead.
    pub fn explain(&self, indent: usize) -> String {
        let pad = "  ".repeat(indent);
        let inner_pad = "  ".repeat(indent + 1);
        match self {
            PhysOp::SeqScan { table } => format!("{pad}SeqScan({table})\n"),
            PhysOp::OneRow => format!("{pad}OneRow\n"),
            PhysOp::IndexScan { table, index, .. } => {
                format!("{pad}IndexScan({table}, on {index})\n")
            }
            PhysOp::PkLookup { table, .. } => format!("{pad}PkLookup({table})\n"),
            PhysOp::DerivedScan { alias, subplan, .. } => {
                // `DerivedScan(alias)` header, then the inner subplan indented
                // one level — the materialized subquery reads as a subtree.
                format!("{pad}DerivedScan({alias})\n{}", subplan.explain(indent + 1))
            }
            PhysOp::RecursiveUnion {
                alias, start, step, ..
            } => format!(
                "{pad}RecursiveUnion({alias})\n{inner_pad}Start\n{}{inner_pad}Step\n{}",
                start.explain(indent + 2),
                step.explain(indent + 2)
            ),
            PhysOp::WorkTableScan { alias, .. } => format!("{pad}WorkTableScan({alias})\n"),
            PhysOp::TableFunctionScan { alias, input, .. } => {
                format!("{pad}TableFunctionScan({alias})\n{}", input.explain(indent + 1))
            }
            PhysOp::Filter { input, .. } => {
                format!("{pad}Filter\n{}", input.explain(indent + 1))
            }
            PhysOp::UnionAll { inputs } => {
                let mut out = format!("{pad}UnionAll\n");
                for input in inputs {
                    out.push_str(&input.explain(indent + 1));
                }
                out
            }
            PhysOp::RowNumber { input, partition } => format!(
                "{pad}RowNumber(partition {partition:?})\n{}",
                input.explain(indent + 1)
            ),
            PhysOp::Projection { input, cols } => {
                format!("{pad}Projection({cols:?})\n{}", input.explain(indent + 1))
            }
            PhysOp::Compute { input, exprs } => {
                // Each expr renders through `Expression::Display` (`Column(i)
                // → c{i}`), so `SELECT a + b` reads `Compute[(c0 + c1)]`.
                let items: Vec<String> = exprs.iter().map(|e| e.to_string()).collect();
                format!(
                    "{pad}Compute[{}]\n{}",
                    items.join(", "),
                    input.explain(indent + 1)
                )
            }
            PhysOp::NestedLoopJoin {
                outer, inner, kind, ..
            } => {
                // Inner rendering byte-unchanged (golden stability); outer
                // gets a marker.
                let marker = match kind {
                    JoinKind::Inner => "",
                    JoinKind::LeftOuter => "(outer)",
                    JoinKind::Semi => "(semi)",
                    JoinKind::Anti => "(anti)",
                };
                format!(
                    "{pad}NestedLoopJoin{marker}\n{}{}",
                    outer.explain(indent + 1),
                    inner.explain(indent + 1)
                )
            }
            PhysOp::IndexNestedLoopJoin {
                outer, inner_index, ..
            } => format!(
                "{pad}IndexNestedLoopJoin(probe via {inner_index})\n{}{inner_pad}<inner: IndexScan on {inner_index}>\n",
                outer.explain(indent + 1)
            ),
            PhysOp::HashJoin {
                outer,
                inner,
                outer_keys,
                inner_keys,
                kind,
                ..
            } => {
                // Inner rendering byte-unchanged (golden stability); outer
                // prepends a `left_outer` marker before the keys. A one-column
                // key keeps its original form; a composite or expression key
                // lists its parts (DB-55).
                let marker = match kind {
                    JoinKind::Inner => "",
                    JoinKind::LeftOuter => "left_outer, ",
                    JoinKind::Semi => "semi, ",
                    JoinKind::Anti => "anti, ",
                };
                let keys = match (outer_keys.as_slice(), inner_keys.as_slice()) {
                    ([Expression::Column(outer_key)], [Expression::Column(inner_key)]) => {
                        format!("outer_key={outer_key}, inner_key={inner_key}")
                    }
                    _ => {
                        let list = |keys: &[Expression]| {
                            keys.iter()
                                .map(|k| k.to_string())
                                .collect::<Vec<_>>()
                                .join(", ")
                        };
                        format!(
                            "outer_keys=[{}], inner_keys=[{}]",
                            list(outer_keys),
                            list(inner_keys)
                        )
                    }
                };
                format!(
                    "{pad}HashJoin({marker}{keys})\n{}{}",
                    outer.explain(indent + 1),
                    inner.explain(indent + 1)
                )
            }
            PhysOp::MergeJoin {
                left,
                right,
                left_key_col,
                right_key_col,
            } => format!(
                "{pad}MergeJoin(left_key={left_key_col}, right_key={right_key_col})\n{}{}",
                left.explain(indent + 1),
                right.explain(indent + 1)
            ),
            PhysOp::HashAggregate {
                input,
                group_by,
                aggregates,
            } => {
                // group segment only when grouped — ungrouped rendering
                // stays byte-identical (EXPLAIN golden stability).
                let mut labels: Vec<String> = Vec::with_capacity(aggregates.len() + 1);
                if !group_by.is_empty() {
                    // `c{i}` matches how aggregate args render their columns,
                    // so group keys read as columns, not integer literals.
                    let keys: Vec<String> = group_by.iter().map(|c| format!("c{c}")).collect();
                    labels.push(format!("group=({})", keys.join(",")));
                }
                labels.extend(aggregates.iter().map(agg_label));
                format!(
                    "{pad}HashAggregate[{}]\n{}",
                    labels.join(", "),
                    input.explain(indent + 1)
                )
            }
            PhysOp::Sort { input, keys } => {
                let keys: Vec<String> = keys
                    .iter()
                    .map(|(col, dir)| {
                        let dir = match dir {
                            OrderDir::Asc => " ASC",
                            OrderDir::Desc => " DESC",
                        };
                        format!("{col}{dir}")
                    })
                    .collect();
                format!(
                    "{pad}Sort[{}]\n{}",
                    keys.join(", "),
                    input.explain(indent + 1)
                )
            }
            PhysOp::Limit { input, max_rows } => {
                format!("{pad}Limit({max_rows})\n{}", input.explain(indent + 1))
            }
            PhysOp::Insert { table, rows } => {
                format!("{pad}Insert({} rows → {table})\n", rows.len())
            }
            PhysOp::Update { table, input, set } => {
                let cols: Vec<usize> = set.iter().map(|(i, _)| *i).collect();
                format!(
                    "{pad}Update({table}, set_cols={cols:?})\n{}",
                    input.explain(indent + 1)
                )
            }
            PhysOp::Delete { table, input } => {
                format!("{pad}Delete({table})\n{}", input.explain(indent + 1))
            }
        }
    }
}

impl PhysOp {
    /// This kept plan of a correlated subquery with one outer row's `values`
    /// bound (DB-57): every `OuterRef(k)` becomes `Literal(values[k])`, and a
    /// lookup keyed by an outer value gets the key the planner would have
    /// given that literal (`pk_key_value`, `index_key_value`). `None` when a
    /// key has none (a NULL, a value the key column cannot hold, a CAST that
    /// fails): the planner would not have chosen that lookup for this row,
    /// so the caller plans the row on its own. Table facts come from
    /// `tables`, read from the catalog once per statement.
    pub fn bind_outer_refs<CatE: StorageEngine>(
        &self,
        values: &[Value],
        tables: &TableCache<CatE>,
    ) -> Result<Option<PhysOp>> {
        let mut bound = self.clone();
        Ok(bound.bind_in_place(values, tables)?.then_some(bound))
    }

    /// `bind_outer_refs` on `self` in place; false when a key has no value.
    /// Recursion is bounded by the plan's depth, which the binder bounds.
    fn bind_in_place(&mut self, values: &[Value], tables: &dyn TableSource) -> Result<bool> {
        match self {
            PhysOp::SeqScan { .. }
            | PhysOp::OneRow
            | PhysOp::WorkTableScan { .. }
            | PhysOp::Insert { .. } => Ok(true),
            PhysOp::IndexScan {
                table,
                index,
                prefix,
            } => {
                let (_, indexes) = tables.resolve(table)?;
                let handle = indexes
                    .iter()
                    .find(|ix| ix.def.name == *index)
                    .ok_or_else(|| Error::IndexNotFound {
                        name: index.clone(),
                    })?;
                assert!(prefix.len() <= handle.key_types.len());
                bind_keys(prefix, &handle.key_types, values, index_key_value)
            }
            PhysOp::PkLookup { table, pk } => {
                let (schema, _) = tables.resolve(table)?;
                let types: Vec<_> = schema
                    .primary_key
                    .iter()
                    .map(|&i| schema.columns[i].ty)
                    .collect();
                assert_eq!(pk.len(), types.len());
                bind_keys(pk, &types, values, pk_key_value)
            }
            PhysOp::Filter { input, predicate } => {
                bind_predicate(predicate, values)?;
                input.bind_in_place(values, tables)
            }
            PhysOp::Compute { input, exprs } => {
                for e in exprs.iter_mut() {
                    bind_expression(e, values)?;
                }
                input.bind_in_place(values, tables)
            }
            PhysOp::Update { input, set, .. } => {
                for (_, e) in set.iter_mut() {
                    bind_expression(e, values)?;
                }
                input.bind_in_place(values, tables)
            }
            PhysOp::HashAggregate {
                input, aggregates, ..
            } => {
                for a in aggregates.iter_mut() {
                    *a = std::mem::replace(a, AggregateSpec::CountStar)
                        .substitute_outer_refs(values)?;
                }
                input.bind_in_place(values, tables)
            }
            PhysOp::NestedLoopJoin {
                outer, inner, on, ..
            } => {
                if let Some(p) = on {
                    bind_predicate(p, values)?;
                }
                Ok(outer.bind_in_place(values, tables)? && inner.bind_in_place(values, tables)?)
            }
            PhysOp::HashJoin {
                outer,
                inner,
                outer_keys,
                inner_keys,
                residual,
                ..
            } => {
                for e in outer_keys.iter_mut().chain(inner_keys.iter_mut()) {
                    bind_expression(e, values)?;
                }
                if let Some(p) = residual {
                    bind_predicate(p, values)?;
                }
                Ok(outer.bind_in_place(values, tables)? && inner.bind_in_place(values, tables)?)
            }
            PhysOp::MergeJoin { left, right, .. } => {
                Ok(left.bind_in_place(values, tables)? && right.bind_in_place(values, tables)?)
            }
            PhysOp::RecursiveUnion { start, step, .. } => {
                Ok(start.bind_in_place(values, tables)? && step.bind_in_place(values, tables)?)
            }
            PhysOp::UnionAll { inputs } => {
                for input in inputs.iter_mut() {
                    if !input.bind_in_place(values, tables)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            // A table function's call is bound without the outer scope, so
            // it holds no `OuterRef`; its input may.
            PhysOp::TableFunctionScan { input, .. }
            | PhysOp::DerivedScan { subplan: input, .. }
            | PhysOp::Projection { input, .. }
            | PhysOp::IndexNestedLoopJoin { outer: input, .. }
            | PhysOp::Sort { input, .. }
            | PhysOp::Limit { input, .. }
            | PhysOp::RowNumber { input, .. }
            | PhysOp::Delete { input, .. } => input.bind_in_place(values, tables),
        }
    }
}

/// Bind the outer-valued keys of a lookup (`is_outer_key`) to the literal
/// `key_value` gives for the column type; false when it gives none. Every
/// other key is already a literal of its column type.
fn bind_keys(
    keys: &mut [Expression],
    types: &[crate::types::ColumnType],
    values: &[Value],
    key_value: fn(&Expression, &crate::types::ColumnType) -> Option<Value>,
) -> Result<bool> {
    for (key, ty) in keys.iter_mut().zip(types) {
        if !is_outer_key(key) {
            assert!(
                matches!(key, Expression::Literal(_)),
                "a lookup key is a literal"
            );
            continue;
        }
        bind_expression(key, values)?;
        match key_value(key, ty) {
            Some(value) => *key = Expression::Literal(value),
            None => return Ok(false),
        }
    }
    Ok(true)
}

fn bind_expression(e: &mut Expression, values: &[Value]) -> Result<()> {
    *e = std::mem::replace(e, Expression::Literal(Value::Null)).substitute_outer_refs(values)?;
    Ok(())
}

fn bind_predicate(p: &mut Predicate, values: &[Value]) -> Result<()> {
    let placeholder = Predicate::IsNull(Expression::Literal(Value::Null));
    *p = std::mem::replace(p, placeholder).substitute_outer_refs(values)?;
    Ok(())
}

/// Aggregate label for EXPLAIN, mirroring `HashAggregate`'s operator
/// labels. Args render through `Expression::Display`, whose `Column(i) →
/// c{i}` renders a column-only arg as `SUM(c3)`, not the ambiguous `SUM(3)`.
pub(crate) fn agg_label(spec: &AggregateSpec) -> String {
    match spec {
        AggregateSpec::CountStar => "COUNT(*)".to_string(),
        AggregateSpec::Count {
            arg,
            distinct: false,
        } => format!("COUNT({arg})"),
        AggregateSpec::Count {
            arg,
            distinct: true,
        } => format!("COUNT(DISTINCT {arg})"),
        AggregateSpec::Sum(arg) => format!("SUM({arg})"),
        AggregateSpec::Min(arg) => format!("MIN({arg})"),
        AggregateSpec::Max(arg) => format!("MAX({arg})"),
        AggregateSpec::Avg(arg) => format!("AVG({arg})"),
        AggregateSpec::BoolAnd(arg) => format!("BOOL_AND({arg})"),
        AggregateSpec::BoolOr(arg) => format!("BOOL_OR({arg})"),
        AggregateSpec::StringAgg {
            arg,
            delimiter,
            order_by,
        } => {
            let keys: Vec<String> = order_by
                .iter()
                .map(|(key, dir)| match dir {
                    OrderDir::Asc => format!("{key} ASC"),
                    OrderDir::Desc => format!("{key} DESC"),
                })
                .collect();
            if keys.is_empty() {
                format!("STRING_AGG({arg}, {delimiter})")
            } else {
                format!(
                    "STRING_AGG({arg}, {delimiter} ORDER BY {})",
                    keys.join(", ")
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::ir::expr::{CompareOp, Expression, Predicate};
    use crate::types::Value;

    // Proves the IR is serde-clean end to end: a tree carrying a `Predicate`
    // and an `Expression` AST round-trips through JSON unchanged. `PhysOp`
    // has no `PartialEq` (its AST leaves don't), so equality is checked by
    // re-serializing the decoded value and comparing the wire forms.
    #[test]
    fn phys_op_tree_round_trips_through_serde() {
        let plan = PhysOp::Update {
            table: "warehouse".into(),
            set: vec![(1, Expression::Literal(Value::Int64(9999)))],
            input: Box::new(PhysOp::Filter {
                predicate: Predicate::Compare {
                    op: CompareOp::Eq,
                    left: Expression::Column(0),
                    right: Expression::Literal(Value::Int32(1)),
                },
                input: Box::new(PhysOp::SeqScan {
                    table: "warehouse".into(),
                }),
            }),
        };

        let encoded = serde_json::to_string(&plan).unwrap();
        let decoded: PhysOp = serde_json::from_str(&encoded).unwrap();
        assert_eq!(serde_json::to_string(&decoded).unwrap(), encoded);
    }
}
