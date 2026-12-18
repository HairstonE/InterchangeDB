//! A filter on a derived table is pushed into its plan (DB-68). Once a
//! statement is bound, one top-down pass visits every SELECT: each WHERE
//! conjunct that reads one derived table (a view, a CTE use, a FROM subquery)
//! moves into that table's plan, and from there on down, as far as each step
//! is provably equivalent. Where a step is not provable the conjunct stays
//! where it is. A conjunct that every row of the derived plan now satisfies
//! leaves the WHERE; otherwise it stays above as well (always sound when the
//! copy below is).
//!
//! The rules, each with the condition it is built on:
//! - A SELECT (rule 1): an output column maps to its input column or select
//!   list expression, which is substituted. Not under LIMIT (rule 3: it keeps
//!   the first rows; a filter below changes which). ORDER BY alone is fine.
//! - An aggregate, DISTINCT included (rule 2): only conjuncts on group keys,
//!   and only with a GROUP BY (a global aggregate gives one row on no input).
//!   The keys must be of a type whose `=` holds only between identical values,
//!   so the conjunct gives one answer for every row of a group; it then drops
//!   whole groups, which HAVING would see or not see the same way.
//! - UNION ALL (rule 4): into every branch, by position, through the branch's
//!   casts. UNION, INTERSECT and EXCEPT do not bind (refused by name), so
//!   there is nothing to push into.
//! - A window (rule 1): `row_number()` only when every column the conjunct
//!   reads is in the PARTITION BY (whole partitions are kept or dropped, so
//!   the numbers do not change). The binder supports one window per SELECT.
//! - A table function: conjuncts on the columns of the items to its left go
//!   into those items (the function runs per input row).
//! - A recursive union (rule 6): see `passes_through`. A derived table that
//!   holds a walk and is used several times takes a conjunct only when all its
//!   uses are offered the same ones (see `Walks`).
//! - Joins (rule 5): into the head or an inner-joined derived item; never as a
//!   WHERE into the NULL-padded side of a LEFT JOIN. A conjunct of an ON on the
//!   joined item alone goes into that item (for a LEFT JOIN this only changes
//!   which right rows can match, as the ON does). Equalities `a = b` of the
//!   WHERE and of inner ONs copy a one-column conjunct on `a` to `b`; the ON
//!   equality `preserved = padded` of a LEFT JOIN copies a WHERE conjunct on
//!   the preserved column into the padded item: a padded row whose column
//!   fails it can only match preserved rows that fail the WHERE. Both copies
//!   need equal types whose `=` is identity. Semi and anti joins: only their
//!   left side receives conjuncts (their right columns are not in the row).
//! - Never pushed (rule 8): a conjunct with a subquery, an outer reference, a
//!   parameter, `nextval` or `now()`.
//!
//! NOTE (rule 8): a conjunct pushed below a join or a filter can be evaluated
//! on rows the original plan never evaluated it on, so an expression that can
//! fail (a division, a cast) can now fail on such a row. Postgres, DuckDB and
//! DataFusion push filters the same way and accept this; the DOOMbench
//! statements give Postgres's answers (`scripts/doombench/equiv.py`).

use std::collections::{HashMap, HashSet};

use super::Catalog;
use crate::common::Result;
use crate::sql::ir::expr::{CompareOp, Expression, Predicate};
use crate::sql::ir::function::FunctionId;
use crate::sql::ir::logical::{DerivedTable, JoinClause, JoinKind, LogicalPlan};
use crate::sql::planner::{
    and_all, flatten_conjuncts, referenced_columns, resolve_relation_schema, shift_predicate,
};
use crate::storage::StorageEngine;
use crate::types::ColumnType;

/// Most conjuncts the equality rule may add to one WHERE. The copies are
/// finite anyway (one per conjunct and column); this bounds the work.
const COPIES_MAX: usize = 256;

/// One FROM item of a SELECT: where its columns start in the row, how many it
/// has, its entry in `derived` (if it is a derived table) and how it is
/// joined (`Inner` for the head).
struct Item {
    start: usize,
    width: usize,
    derived: Option<usize>,
    kind: JoinKind,
}

/// A SELECT's FROM items and the column types of its row.
struct FromList {
    items: Vec<Item>,
    types: Vec<ColumnType>,
}

/// Rule 6 with DB-62. A derived table that a statement uses several times with
/// one plan runs once, and a walk (a recursive union) is shared through the
/// derived table around it. A conjunct pushed into some uses and not into
/// others makes the uses differ, and the walk inside then runs once per form:
/// in the DOOMbench frame the minimap needs every player's tiles (`mm_dims`
/// aggregates over all players), so pushing `player_id = 1` into the other
/// uses of `visible_tiles` would add a second walk. So a derived table that
/// holds a walk takes a pushed conjunct only when every use of it is offered
/// the same conjuncts; otherwise the conjunct stays above it (not pushing is
/// always sound). Derived tables without a walk are cheap to run twice and
/// are not held back. A dry run of the pass over a copy of the statement
/// collects the offers.
#[derive(Default)]
struct Walks {
    /// Per derived plan that holds a walk (the plan as printed), the
    /// conjuncts offered to each use.
    offers: HashMap<String, Vec<Vec<String>>>,
    /// `None` in the dry run; then the plans whose uses were all offered the
    /// same conjuncts.
    agreed: Option<HashSet<String>>,
}

/// Push the filters of every SELECT in `plan` into its derived tables, top
/// down, so a conjunct pushed into a SELECT travels on from there.
pub(super) fn push_filters<E: StorageEngine>(
    plan: &mut LogicalPlan,
    catalog: &Catalog<E>,
) -> Result<()> {
    let mut walks = Walks::default();
    let is_walk = |p: &LogicalPlan| matches!(p, LogicalPlan::RecursiveUnion { .. });
    if count_nodes(plan, &is_walk) > 0 {
        push_all(&mut plan.clone(), catalog, &mut walks)?;
    }
    let agreed = walks
        .offers
        .iter()
        .filter(|(_, uses)| uses.windows(2).all(|pair| pair[0] == pair[1]))
        .map(|(walk, _)| walk.clone())
        .collect();
    walks.agreed = Some(agreed);
    push_all(plan, catalog, &mut walks)
}

/// One pass of `push_filters` (the dry run or the real one).
fn push_all<E: StorageEngine>(
    plan: &mut LogicalPlan,
    catalog: &Catalog<E>,
    walks: &mut Walks,
) -> Result<()> {
    match plan {
        LogicalPlan::Select { .. } => {
            push_select(plan, catalog, walks)?;
            let LogicalPlan::Select {
                derived,
                scalar_subqueries,
                in_subqueries,
                correlated_subqueries,
                ..
            } = plan
            else {
                unreachable!("matched a Select");
            };
            for d in derived.iter_mut() {
                push_all(&mut d.plan, catalog, walks)?;
            }
            for p in scalar_subqueries
                .iter_mut()
                .chain(in_subqueries.iter_mut())
                .chain(correlated_subqueries.iter_mut())
            {
                push_all(p, catalog, walks)?;
            }
        }
        LogicalPlan::UnionAll { branches, .. } => {
            for branch in branches {
                push_all(branch, catalog, walks)?;
            }
        }
        LogicalPlan::RecursiveUnion { start, step } => {
            push_all(start, catalog, walks)?;
            push_all(step, catalog, walks)?;
        }
        LogicalPlan::RowNumber { input, .. } | LogicalPlan::TableFunction { input, .. } => {
            push_all(input, catalog, walks)?;
        }
        _ => {}
    }
    Ok(())
}

/// Push the WHERE and ON conjuncts of one SELECT into its derived items.
fn push_select<E: StorageEngine>(
    plan: &mut LogicalPlan,
    catalog: &Catalog<E>,
    walks: &mut Walks,
) -> Result<()> {
    let LogicalPlan::Select {
        table,
        joins,
        derived,
        filter,
        ..
    } = plan
    else {
        unreachable!("the caller matched a Select");
    };
    if derived.is_empty() {
        return Ok(());
    }
    let list = from_list(table, joins, derived, catalog)?;
    // The plan of each item that holds a walk, printed before anything is
    // pushed into it, and the conjuncts offered to it here.
    let is_walk = |p: &LogicalPlan| matches!(p, LogicalPlan::RecursiveUnion { .. });
    let walk_keys: Vec<Option<String>> = derived
        .iter()
        .map(|d| (count_nodes(&d.plan, &is_walk) > 0).then(|| format!("{:?}", d.plan)))
        .collect();
    let mut offered: Vec<Vec<String>> = vec![Vec::new(); derived.len()];
    let mut offer = |derived: &mut [DerivedTable], d: usize, pred: Predicate| -> Result<bool> {
        if let Some(walk) = &walk_keys[d] {
            offered[d].push(format!("{pred:?}"));
            if walks.agreed.as_ref().is_some_and(|a| !a.contains(walk)) {
                return Ok(false);
            }
        }
        push_into(&mut derived[d].plan, pred, catalog)
    };
    let mut conjuncts = filter.take().map(flatten_conjuncts).unwrap_or_default();
    copy_through_equalities(&mut conjuncts, joins, &list);
    // Every WHERE conjunct holds for every output row, also one that leaves.
    let facts: Vec<Predicate> = conjuncts
        .iter()
        .filter(|c| single_column(c).is_some() && pushable(c))
        .cloned()
        .collect();
    let mut kept = Vec::with_capacity(conjuncts.len());
    for c in conjuncts {
        let target = single_item(&c, &list)
            .map(|k| &list.items[k])
            .filter(|item| item.kind == JoinKind::Inner && item.derived.is_some() && pushable(&c));
        if let Some(item) = target {
            let local = shift_predicate(c.clone(), -(item.start as isize));
            let d = item.derived.expect("filtered on a derived item");
            if offer(derived, d, local)? {
                continue;
            }
        }
        kept.push(c);
    }
    *filter = and_all(kept);

    for (i, join) in joins.iter().enumerate() {
        let item = &list.items[i + 1];
        let (Some(d), Some(on)) = (item.derived, &join.on) else {
            continue;
        };
        if !matches!(join.kind, JoinKind::Inner | JoinKind::LeftOuter) {
            continue;
        }
        let start = item.start;
        for c in flatten_conjuncts(on.clone()) {
            // The ON keeps its conjunct: a LEFT JOIN must keep an ON.
            if single_item(&c, &list) == Some(i + 1) && pushable(&c) {
                offer(derived, d, shift_predicate(c, -(start as isize)))?;
                continue;
            }
            if join.kind != JoinKind::LeftOuter {
                continue;
            }
            let Some((a, b)) = equality(&c, &list.types) else {
                continue;
            };
            let in_item = |col: usize| col >= start && col < start + item.width;
            let (preserved, padded) = match (in_item(a), in_item(b)) {
                (false, true) if a < start => (a, b),
                (true, false) if b < start => (b, a),
                _ => continue,
            };
            for fact in facts.iter().filter(|f| single_column(f) == Some(preserved)) {
                let copy = map_pred(fact, &|_| Some(Expression::Column(padded - start)))
                    .expect("a pushable conjunct maps");
                offer(derived, d, copy)?;
            }
        }
    }
    if walks.agreed.is_none() {
        for (walk, mut conjuncts) in walk_keys.into_iter().zip(offered) {
            if let Some(walk) = walk {
                conjuncts.sort();
                walks.offers.entry(walk).or_default().push(conjuncts);
            }
        }
    }
    Ok(())
}

/// Add to `conjuncts` the copy of each one-column conjunct on `a` with `b`
/// in its place, for each equality `a = b` of the WHERE or of an inner ON,
/// until no new copy appears (or `COPIES_MAX` were added).
fn copy_through_equalities(conjuncts: &mut Vec<Predicate>, joins: &[JoinClause], list: &FromList) {
    let inner_ons = joins
        .iter()
        .filter(|j| j.kind == JoinKind::Inner)
        .filter_map(|j| j.on.clone())
        .flat_map(flatten_conjuncts);
    let equalities: Vec<(usize, usize)> = conjuncts
        .iter()
        .cloned()
        .chain(inner_ons)
        .filter_map(|c| equality(&c, &list.types))
        .collect();
    let mut added = 0;
    let mut next = 0;
    while next < conjuncts.len() {
        let fact = conjuncts[next].clone();
        next += 1;
        let Some(column) = single_column(&fact).filter(|_| pushable(&fact)) else {
            continue;
        };
        for &(a, b) in &equalities {
            let other = match column {
                c if c == a => b,
                c if c == b => a,
                _ => continue,
            };
            let copy = map_pred(&fact, &|_| Some(Expression::Column(other)))
                .expect("a pushable conjunct maps");
            if conjuncts.contains(&copy) {
                continue;
            }
            if added == COPIES_MAX {
                return;
            }
            conjuncts.push(copy);
            added += 1;
        }
    }
}

/// Push `pred`, over the output columns of `plan`, into `plan`. True when
/// every output row now satisfies it, so the caller may drop its own copy.
fn push_into<E: StorageEngine>(
    plan: &mut LogicalPlan,
    pred: Predicate,
    catalog: &Catalog<E>,
) -> Result<bool> {
    match plan {
        LogicalPlan::Select { .. } => push_into_select(plan, pred, catalog),
        LogicalPlan::UnionAll { branches, casts } => {
            assert_eq!(branches.len(), casts.len());
            let mut absorbed = true;
            for (branch, exprs) in branches.iter_mut().zip(casts.iter()) {
                let mapped = if exprs.is_empty() {
                    Some(pred.clone())
                } else {
                    map_pred(&pred, &|j| exprs.get(j).cloned()).filter(pushable)
                };
                // A branch that refuses keeps its rows; the caller's copy
                // above then drops them.
                absorbed &= match mapped {
                    Some(p) => push_into(branch, p, catalog)?,
                    None => false,
                };
            }
            Ok(absorbed)
        }
        LogicalPlan::RecursiveUnion { start, step } => {
            if passes_through(step, &pred, catalog)? {
                push_into(start, pred, catalog)
            } else {
                Ok(false)
            }
        }
        LogicalPlan::RowNumber { input, partition } => {
            let Some(types) = bare_select_types(input, catalog)? else {
                return Ok(false);
            };
            let mut columns = Vec::new();
            referenced_columns(&pred, &mut columns);
            let partitioned = columns
                .iter()
                .all(|c| partition.contains(c) && equality_is_identity(types[*c]));
            if partitioned {
                push_into(input, pred, catalog)
            } else {
                Ok(false)
            }
        }
        LogicalPlan::TableFunction { input, .. } => {
            let Some(types) = bare_select_types(input, catalog)? else {
                return Ok(false);
            };
            let mut columns = Vec::new();
            referenced_columns(&pred, &mut columns);
            if columns.iter().all(|&c| c < types.len()) {
                push_into(input, pred, catalog)
            } else {
                Ok(false)
            }
        }
        _ => Ok(false),
    }
}

/// Push `pred` over a SELECT's output into its WHERE, mapped to its input.
fn push_into_select<E: StorageEngine>(
    plan: &mut LogicalPlan,
    pred: Predicate,
    catalog: &Catalog<E>,
) -> Result<bool> {
    let LogicalPlan::Select {
        table,
        joins,
        derived,
        projection,
        aggregates,
        select_list,
        filter,
        limit,
        ..
    } = plan
    else {
        unreachable!("the caller matched a Select");
    };
    if limit.is_some() {
        return Ok(false);
    }
    let mapped = if aggregates.is_empty() {
        map_pred(&pred, &|j| output_expr(projection, select_list, j))
    } else {
        if projection.is_empty() {
            return Ok(false);
        }
        // The aggregate row is the keys (`projection`), then the aggregates.
        let types = from_list(table, joins, derived, catalog)?.types;
        let key = |k: usize| {
            projection
                .get(k)
                .filter(|&&c| equality_is_identity(types[c]))
                .map(|&c| Expression::Column(c))
        };
        if select_list.is_empty() {
            map_pred(&pred, &key)
        } else {
            map_pred(&pred, &|j| {
                select_list.get(j).and_then(|e| map_expr(e, &key))
            })
        }
    };
    let Some(mapped) = mapped.filter(pushable) else {
        return Ok(false);
    };
    let mut conjuncts = filter.take().map(flatten_conjuncts).unwrap_or_default();
    for c in flatten_conjuncts(mapped) {
        if !conjuncts.contains(&c) {
            conjuncts.push(c);
        }
    }
    *filter = and_all(conjuncts);
    Ok(true)
}

/// Rule 6: may a conjunct on the output of a recursive union whose step is
/// `step` move into the start? Yes when the step reads the work table exactly
/// once (anywhere in its plan, subqueries included), as its head or an inner
/// join, with no aggregate and no LIMIT, and each column `c` the conjunct
/// reads is output by the step as the bare work-table column `c`.
///
/// Proof. With one work-table reference, no aggregate and no LIMIT, the step
/// is a select-project-join over the work table in which each output row
/// comes from exactly one work-table row, and whether a work-table row yields
/// rows does not depend on any other work-table row (inner joins, WHERE, semi
/// and anti joins and per-row subqueries all read one work-table row at a
/// time; the work table is not NULL-padded). Each output column `c` is that
/// row's column `c`, unchanged. By induction over the rounds, every row of
/// the result carries the same values in those columns as the start row it
/// descends from, and the rows that descend from a set of start rows are the
/// same whatever other start rows there are. So the result rows that satisfy
/// the conjunct are exactly the rows that descend from the start rows that
/// satisfy it: filtering the start equals filtering the result. The union is
/// UNION ALL (the binder refuses UNION), so no row is removed as a duplicate
/// of a row from another start row.
fn passes_through<E: StorageEngine>(
    step: &LogicalPlan,
    pred: &Predicate,
    catalog: &Catalog<E>,
) -> Result<bool> {
    let LogicalPlan::Select {
        table,
        joins,
        derived,
        projection,
        aggregates,
        select_list,
        limit,
        ..
    } = step
    else {
        return Ok(false);
    };
    let is_work_table = |p: &LogicalPlan| matches!(p, LogicalPlan::WorkTable);
    if !aggregates.is_empty() || limit.is_some() || count_nodes(step, &is_work_table) != 1 {
        return Ok(false);
    }
    let list = from_list(table, joins, derived, catalog)?;
    let work_table = list.items.iter().find(|item| {
        item.kind == JoinKind::Inner
            && item
                .derived
                .is_some_and(|d| matches!(*derived[d].plan, LogicalPlan::WorkTable))
    });
    let Some(work_table) = work_table else {
        return Ok(false);
    };
    let mut columns = Vec::new();
    referenced_columns(pred, &mut columns);
    assert!(!columns.is_empty(), "a pushed conjunct reads a column");
    Ok(columns.iter().all(|&c| {
        output_expr(projection, select_list, c) == Some(Expression::Column(work_table.start + c))
    }))
}

/// How many nodes of `plan` (itself included, at any depth, subqueries
/// included) satisfy `is`.
fn count_nodes(plan: &LogicalPlan, is: &dyn Fn(&LogicalPlan) -> bool) -> usize {
    let below = match plan {
        LogicalPlan::Select {
            derived,
            scalar_subqueries,
            in_subqueries,
            correlated_subqueries,
            ..
        } => {
            derived
                .iter()
                .map(|d| count_nodes(&d.plan, is))
                .sum::<usize>()
                + scalar_subqueries
                    .iter()
                    .chain(in_subqueries)
                    .chain(correlated_subqueries)
                    .map(|p| count_nodes(p, is))
                    .sum::<usize>()
        }
        LogicalPlan::UnionAll { branches, .. } => branches.iter().map(|b| count_nodes(b, is)).sum(),
        LogicalPlan::RecursiveUnion { start, step } => {
            count_nodes(start, is) + count_nodes(step, is)
        }
        LogicalPlan::RowNumber { input, .. } | LogicalPlan::TableFunction { input, .. } => {
            count_nodes(input, is)
        }
        _ => 0,
    };
    below + usize::from(is(plan))
}

/// The input expression of output column `j` of an unaggregated SELECT.
fn output_expr(projection: &[usize], select_list: &[Expression], j: usize) -> Option<Expression> {
    if !select_list.is_empty() {
        select_list.get(j).cloned()
    } else if !projection.is_empty() {
        projection.get(j).map(|&c| Expression::Column(c))
    } else {
        Some(Expression::Column(j))
    }
}

/// The row types of `plan` when it is a `SELECT *` (the input of a window or
/// a table function), else `None`.
fn bare_select_types<E: StorageEngine>(
    plan: &LogicalPlan,
    catalog: &Catalog<E>,
) -> Result<Option<Vec<ColumnType>>> {
    match plan {
        LogicalPlan::Select {
            table,
            joins,
            derived,
            projection,
            aggregates,
            select_list,
            ..
        } if projection.is_empty() && aggregates.is_empty() && select_list.is_empty() => {
            Ok(Some(from_list(table, joins, derived, catalog)?.types))
        }
        _ => Ok(None),
    }
}

/// The FROM items of a SELECT, in row order.
fn from_list<E: StorageEngine>(
    table: &str,
    joins: &[JoinClause],
    derived: &[DerivedTable],
    catalog: &Catalog<E>,
) -> Result<FromList> {
    let mut list = FromList {
        items: Vec::with_capacity(joins.len() + 1),
        types: Vec::new(),
    };
    // No FROM: one row with no columns.
    if table.is_empty() {
        assert!(joins.is_empty(), "a SELECT without FROM has no joins");
        return Ok(list);
    }
    let names = std::iter::once((table, JoinKind::Inner))
        .chain(joins.iter().map(|j| (j.right_table.as_str(), j.kind)));
    for (name, kind) in names {
        let schema = resolve_relation_schema(name, derived, catalog)?;
        let start = list.types.len();
        // A semi or anti join's right columns are not in the row (DB-60).
        if !matches!(kind, JoinKind::Semi | JoinKind::Anti) {
            list.types.extend(schema.columns.iter().map(|c| c.ty));
        }
        list.items.push(Item {
            start,
            width: schema.columns.len(),
            derived: derived.iter().position(|d| d.alias == name),
            kind,
        });
    }
    Ok(list)
}

/// The FROM item (not the right side of a semi or anti join) that holds
/// every column `pred` reads, if one does.
fn single_item(pred: &Predicate, list: &FromList) -> Option<usize> {
    let mut columns = Vec::new();
    referenced_columns(pred, &mut columns);
    let first = *columns.first()?;
    let holds = |item: &Item, c: usize| c >= item.start && c < item.start + item.width;
    let k = list.items.iter().position(|item| {
        !matches!(item.kind, JoinKind::Semi | JoinKind::Anti) && holds(item, first)
    })?;
    columns
        .iter()
        .all(|&c| holds(&list.items[k], c))
        .then_some(k)
}

/// The one column `pred` reads, if it reads exactly one.
fn single_column(pred: &Predicate) -> Option<usize> {
    let mut columns = Vec::new();
    referenced_columns(pred, &mut columns);
    let first = *columns.first()?;
    columns.iter().all(|&c| c == first).then_some(first)
}

/// `(a, b)` when `pred` is `a = b` over two columns of one type whose `=` is
/// identity.
fn equality(pred: &Predicate, types: &[ColumnType]) -> Option<(usize, usize)> {
    match pred {
        Predicate::Compare {
            op: CompareOp::Eq,
            left: Expression::Column(a),
            right: Expression::Column(b),
        } if a != b
            && types.get(*a).is_some()
            && types.get(*a) == types.get(*b)
            && equality_is_identity(types[*a]) =>
        {
            Some((*a, *b))
        }
        _ => None,
    }
}

/// Types whose `=` holds only between identical values, so a predicate gives
/// one answer for every value one `=` puts together. Left out: float8 (-0 =
/// 0), numeric (1.0 = 1.00) and char(n) (trailing blanks), bytea.
fn equality_is_identity(ty: ColumnType) -> bool {
    matches!(
        ty,
        ColumnType::Int32
            | ColumnType::Int64
            | ColumnType::Boolean
            | ColumnType::Date
            | ColumnType::Timestamp
            | ColumnType::Varchar(_)
    )
}

/// Whether `pred` may move at all (rule 8): no subquery, outer reference,
/// parameter or volatile function.
fn pushable(pred: &Predicate) -> bool {
    map_pred(pred, &|j| Some(Expression::Column(j))).is_some()
}

/// `pred` with each column `j` replaced by `column(j)`; `None` when a column
/// has no replacement or `pred` holds a form that must not move (rule 8).
fn map_pred(pred: &Predicate, column: &dyn Fn(usize) -> Option<Expression>) -> Option<Predicate> {
    Some(match pred {
        Predicate::Compare { op, left, right } => Predicate::Compare {
            op: *op,
            left: map_expr(left, column)?,
            right: map_expr(right, column)?,
        },
        Predicate::And(a, b) => Predicate::And(
            Box::new(map_pred(a, column)?),
            Box::new(map_pred(b, column)?),
        ),
        Predicate::Or(a, b) => Predicate::Or(
            Box::new(map_pred(a, column)?),
            Box::new(map_pred(b, column)?),
        ),
        Predicate::Not(p) => Predicate::Not(Box::new(map_pred(p, column)?)),
        Predicate::Like { expr, pattern } => Predicate::Like {
            expr: map_expr(expr, column)?,
            pattern: pattern.clone(),
        },
        Predicate::IsNull(expr) => Predicate::IsNull(map_expr(expr, column)?),
        Predicate::InSubquery { .. } | Predicate::CorrelatedExists { .. } => return None,
    })
}

/// `expr` with each column replaced (see `map_pred`).
fn map_expr(expr: &Expression, column: &dyn Fn(usize) -> Option<Expression>) -> Option<Expression> {
    Some(match expr {
        Expression::Column(j) => column(*j)?,
        Expression::Literal(v) => Expression::Literal(v.clone()),
        Expression::BinaryOp { op, left, right } => Expression::BinaryOp {
            op: *op,
            left: Box::new(map_expr(left, column)?),
            right: Box::new(map_expr(right, column)?),
        },
        Expression::ExtractYear(arg) => Expression::ExtractYear(Box::new(map_expr(arg, column)?)),
        Expression::Case {
            branches,
            else_expr,
        } => Expression::Case {
            branches: branches
                .iter()
                .map(|(p, e)| Some((map_pred(p, column)?, map_expr(e, column)?)))
                .collect::<Option<_>>()?,
            else_expr: match else_expr {
                Some(e) => Some(Box::new(map_expr(e, column)?)),
                None => None,
            },
        },
        Expression::Substring {
            input,
            start,
            length,
        } => Expression::Substring {
            input: Box::new(map_expr(input, column)?),
            start: *start,
            length: *length,
        },
        Expression::Cast { input, to } => Expression::Cast {
            input: Box::new(map_expr(input, column)?),
            to: *to,
        },
        // Volatile: a moved call runs on other rows, or a different number of times.
        Expression::Function {
            id: FunctionId::NextValue | FunctionId::Now,
            ..
        } => return None,
        Expression::Function { id, args } => Expression::Function {
            id: *id,
            args: args
                .iter()
                .map(|a| map_expr(a, column))
                .collect::<Option<_>>()?,
        },
        Expression::Predicate(p) => Expression::Predicate(Box::new(map_pred(p, column)?)),
        // Slots and parameters belong to the plan they were bound in.
        Expression::Parameter(_)
        | Expression::TypedParameter { .. }
        | Expression::SubqueryResult(_)
        | Expression::OuterRef { .. }
        | Expression::CorrelatedScalar { .. } => return None,
    })
}
