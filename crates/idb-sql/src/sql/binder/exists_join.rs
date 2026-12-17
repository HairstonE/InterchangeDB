//! Correlated `[NOT] EXISTS` as a semi or anti join (DB-60). A WHERE conjunct
//! `[NOT] EXISTS (subquery)` binds as a join clause of kind `Semi` (`Anti`)
//! instead of a per-row subquery when the subquery is a plain SELECT over one
//! catalog table whose WHERE is a conjunction in which every conjunct that
//! reads the outer query is `<inner-only expression> = <outer-only
//! expression>` (either order, a hash key part by DB-55's rule: `key_pair`)
//! and every other conjunct reads the inner table only. The planner runs the
//! join as a hash join keyed on those parts (Postgres 18 plans the DOOMbench
//! raytrace's `NOT EXISTS (SELECT 1 FROM map ...)` as a hash anti join). Any
//! other form keeps the per-row path.
//!
//! Only a SELECT's own WHERE is rewritten. The WHERE of an UPDATE or DELETE is
//! not bound here and keeps the per-row path.

use super::Catalog;
use crate::common::Result;
use crate::sql::ir::expr::{CompareOp, Expression, Predicate, SubquerySlice};
use crate::sql::ir::logical::{AggregateSpec, DerivedTable, JoinClause, JoinKind, LogicalPlan};
use crate::sql::planner::{and_all, flatten_conjuncts, key_pair, shift_predicate};
use crate::storage::StorageEngine;
use crate::types::ColumnType;

/// The parts of a bound SELECT that the rewrite reads or changes. Every
/// field that can hold a correlated slot is here, so removing a template
/// renumbers all of them.
pub(super) struct SelectParts<'a> {
    pub joins: &'a mut Vec<JoinClause>,
    pub filter: &'a mut Option<Predicate>,
    pub having: &'a mut Option<Predicate>,
    pub select_list: &'a mut Vec<Expression>,
    pub aggregates: &'a mut Vec<AggregateSpec>,
    pub correlated: &'a mut Vec<LogicalPlan>,
    pub derived: &'a [DerivedTable],
    /// The column types of the SELECT's join tuple (its FROM items).
    pub input_types: &'a [ColumnType],
}

/// Rewrite each qualifying `[NOT] EXISTS` conjunct of the WHERE into a join
/// appended to `joins`, and drop its template from `correlated`.
pub(super) fn exists_as_joins<E: StorageEngine>(
    parts: SelectParts<'_>,
    catalog: &Catalog<E>,
) -> Result<()> {
    let Some(filter) = parts.filter.take() else {
        return Ok(());
    };
    let mut kept = Vec::new();
    let mut taken: Vec<usize> = Vec::new();
    for conjunct in flatten_conjuncts(filter) {
        if let Predicate::CorrelatedExists {
            subquery,
            outer_cols,
            negated,
        } = &conjunct
        {
            let template = &parts.correlated[*subquery];
            if let Some(join) = exists_join(template, outer_cols, *negated, &parts, catalog)? {
                parts.joins.push(join);
                taken.push(*subquery);
                continue;
            }
        }
        kept.push(conjunct);
    }
    *parts.filter = and_all(kept);
    // Highest slot first, so each later removal's slots are still as bound.
    taken.sort_unstable_by(|a, b| b.cmp(a));
    for slot in taken {
        parts.correlated.remove(slot);
        let mut renumber = |slice: SubquerySlice, s: &mut usize| {
            assert!(
                slice != SubquerySlice::Correlated || *s != slot,
                "slot {slot} still read"
            );
            if slice == SubquerySlice::Correlated && *s > slot {
                *s -= 1;
            }
        };
        for p in parts.joins.iter_mut().filter_map(|j| j.on.as_mut()) {
            p.for_each_subquery_slot(&mut renumber);
        }
        for p in parts.filter.iter_mut().chain(parts.having.iter_mut()) {
            p.for_each_subquery_slot(&mut renumber);
        }
        for e in parts.select_list.iter_mut() {
            e.for_each_subquery_slot(&mut renumber);
        }
        for a in parts.aggregates.iter_mut() {
            a.for_each_subquery_slot(&mut renumber);
        }
    }
    Ok(())
}

/// The join clause for one correlated EXISTS whose inner query is
/// `template`, or `None` when it does not qualify (see the module comment).
/// The ON reads the outer tuple at its own columns and the inner table at
/// the offset where the outer tuple ends.
fn exists_join<E: StorageEngine>(
    template: &LogicalPlan,
    outer_cols: &[usize],
    negated: bool,
    parts: &SelectParts<'_>,
    catalog: &Catalog<E>,
) -> Result<Option<JoinClause>> {
    let LogicalPlan::Select {
        table,
        joins,
        derived,
        scalar_subqueries,
        in_subqueries,
        correlated_subqueries,
        projection: _,
        aggregates,
        select_list,
        filter: Some(filter),
        order_by: _,
        having: None,
        limit: Some(1),
    } = template
    else {
        return Ok(None);
    };
    // One catalog table, no grouping (an aggregate always yields a row), no
    // computed output (it is not evaluated per row here), and a name no FROM
    // item of the outer query shadows (the planner resolves the join's table
    // among those first).
    let plain = !table.is_empty()
        && joins.is_empty()
        && derived.is_empty()
        && scalar_subqueries.is_empty()
        && in_subqueries.is_empty()
        && correlated_subqueries.is_empty()
        && aggregates.is_empty()
        && select_list
            .iter()
            .all(|e| matches!(e, Expression::Literal(_) | Expression::Column(_)))
        && !parts.derived.iter().any(|d| d.alias == *table);
    if !plain {
        return Ok(None);
    }
    let outer_width = parts.input_types.len();
    let schema = catalog.get_table(table)?;
    let mut types = parts.input_types.to_vec();
    types.extend(schema.columns.iter().map(|c| c.ty));
    let mut on = Vec::new();
    let mut keyed = false;
    for conjunct in flatten_conjuncts(filter.clone()) {
        let conjunct = shift_predicate(conjunct, outer_width as isize);
        // No outer value: a condition on the inner table alone.
        if conjunct.clone().substitute_outer_refs(&[]).is_ok() {
            on.push(conjunct);
            continue;
        }
        let Predicate::Compare {
            op: CompareOp::Eq,
            left,
            right,
        } = &conjunct
        else {
            return Ok(None);
        };
        let (Some(left), Some(right)) = (
            outer_columns(left, outer_cols, parts.input_types),
            outer_columns(right, outer_cols, parts.input_types),
        ) else {
            return Ok(None);
        };
        let pair = Predicate::Compare {
            op: CompareOp::Eq,
            left,
            right,
        };
        if key_pair(&pair, outer_width, &types).is_none() {
            return Ok(None);
        }
        on.push(pair);
        keyed = true;
    }
    if !keyed {
        return Ok(None);
    }
    Ok(Some(JoinClause {
        right_table: table.clone(),
        right_alias: None,
        on: and_all(on),
        kind: if negated {
            JoinKind::Anti
        } else {
            JoinKind::Semi
        },
    }))
}

/// `e` with each `OuterRef(k)` read from the outer tuple's column
/// `outer_cols[k]`, or `None` for a form a hash key cannot hold
/// (`planner::hashable_key_expr` refuses the rest as well).
fn outer_columns(
    e: &Expression,
    outer_cols: &[usize],
    outer_types: &[ColumnType],
) -> Option<Expression> {
    let each = |e: &Expression| outer_columns(e, outer_cols, outer_types).map(Box::new);
    Some(match e {
        Expression::OuterRef { slot, ty } => {
            let col = outer_cols[*slot];
            assert_eq!(
                outer_types[col], *ty,
                "an outer reference has its column's type"
            );
            Expression::Column(col)
        }
        Expression::Column(_) | Expression::Literal(_) => e.clone(),
        Expression::BinaryOp { op, left, right } => Expression::BinaryOp {
            op: *op,
            left: each(left)?,
            right: each(right)?,
        },
        Expression::Cast { input, to } => Expression::Cast {
            input: each(input)?,
            to: *to,
        },
        Expression::ExtractYear(input) => Expression::ExtractYear(each(input)?),
        Expression::Substring {
            input,
            start,
            length,
        } => Expression::Substring {
            input: each(input)?,
            start: *start,
            length: *length,
        },
        Expression::Function { id, args } => Expression::Function {
            id: *id,
            args: args
                .iter()
                .map(|a| outer_columns(a, outer_cols, outer_types))
                .collect::<Option<_>>()?,
        },
        _ => return None,
    })
}
