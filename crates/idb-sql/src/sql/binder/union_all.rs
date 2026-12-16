//! `query UNION ALL query [UNION ALL ...] [ORDER BY ...] [LIMIT n]` (DB-53).
//!
//! The branches bind as SELECTs at the depth of the query they stand in for
//! (a union is no deeper than a SELECT). Their rows are concatenated by a
//! `UnionAll` plan, which a SELECT reads as a derived table; the ORDER BY and
//! LIMIT of the whole query are that SELECT's. Column names come from the
//! first branch; column `j` takes one type by the CASE rule
//! (`unify_results`), and a branch whose type differs converts to it.
//!
//! NOTE (plan deviation, as for CASE and VALUES): Postgres types an int
//! beside a numeric(6,2) as numeric with no scale, so the int rows keep
//! their own (`1`); the CASE rule here gives numeric(_, 2) (`1.00`). Equal by
//! value; the upstream SQL mixes no numerics in a union.

use std::sync::Arc;

use sqlparser::ast::{self, Expr as AstExpr, Query, SetExpr, SetOperator, SetQuantifier};

use super::{
    order_keys, resolve_column_expr, unify_results, Binder, BoundSelect, OuterColumn, Scope,
};
use crate::catalog::{ColumnDef, Schema, TableId};
use crate::common::{Error, Result};
use crate::sql::ir::expr::Expression;
use crate::sql::ir::logical::{DerivedTable, LogicalPlan, OrderDir};
use crate::storage::StorageEngine;

/// The derived table a union's SELECT reads; `$` keeps it apart from every
/// name a statement can write unquoted.
const UNION_ALIAS: &str = "$union";

/// Most branches one UNION ALL chain may have. The chain is in the statement
/// text, so this only bounds the binder's work.
const UNION_BRANCHES_MAX: usize = 1024;

impl<E: StorageEngine> Binder<E> {
    /// Bind a query whose body is a set operation. The caller has refused
    /// OFFSET, the unread clauses and NULLS spellings already.
    pub(super) fn bind_union_query(
        &self,
        q: Query,
        depth: usize,
        correlated_columns: Vec<OuterColumn>,
    ) -> Result<BoundSelect> {
        // The template each branch's query is made from: no WITH (taken off
        // by the caller), no ORDER BY or LIMIT (those belong to the union).
        let template = Query {
            order_by: None,
            limit: None,
            ..q.clone()
        };
        assert!(template.with.is_none() && template.offset.is_none());
        let (plan, columns) = self.bind_union_all(*q.body, &template, depth, correlated_columns)?;
        let schema = Arc::new(Schema {
            name: UNION_ALIAS.into(),
            table_id: TableId(0),
            columns: columns.clone(),
            primary_key: vec![],
        });
        let scope = Scope::single(UNION_ALIAS.into(), schema.clone());
        let mut order_by = Vec::new();
        for key in q.order_by.iter().flat_map(order_keys) {
            let column = match &key.expr {
                AstExpr::Identifier(_) => resolve_column_expr(&scope, &key.expr)?,
                AstExpr::Value(ast::ValueWithSpan {
                    value: ast::Value::Number(n, _),
                    ..
                }) => match n.parse::<usize>() {
                    Ok(position) if (1..=columns.len()).contains(&position) => position - 1,
                    _ => {
                        return Err(Error::SqlParse(format!(
                            "ORDER BY position {n} is not in select list"
                        )))
                    }
                },
                // Postgres: "Only result column names can be used, not
                // expressions or functions."
                _ => {
                    return Err(Error::SqlParse(
                        "invalid UNION/INTERSECT/EXCEPT ORDER BY clause: only result column \
                         names or positions can be used"
                            .into(),
                    ))
                }
            };
            let dir = match key.options.asc {
                Some(false) => OrderDir::Desc,
                _ => OrderDir::Asc,
            };
            order_by.push((column, dir));
        }
        let plan = LogicalPlan::Select {
            table: UNION_ALIAS.into(),
            joins: Vec::new(),
            derived: vec![DerivedTable {
                alias: UNION_ALIAS.into(),
                plan: Box::new(plan),
                schema: columns,
            }],
            scalar_subqueries: Vec::new(),
            in_subqueries: Vec::new(),
            correlated_subqueries: Vec::new(),
            projection: Vec::new(),
            aggregates: Vec::new(),
            select_list: Vec::new(),
            filter: None,
            order_by,
            having: None,
            limit: super::bind_limit(q.limit)?,
        };
        Ok(BoundSelect {
            plan,
            input: (*schema).clone(),
            output_aliases: Vec::new(),
            outer_cols: Vec::new(),
        })
    }

    /// Bind every branch of a UNION ALL chain and unify the column types.
    fn bind_union_all(
        &self,
        body: SetExpr,
        template: &Query,
        depth: usize,
        correlated_columns: Vec<OuterColumn>,
    ) -> Result<(LogicalPlan, Vec<ColumnDef>)> {
        let mut bound: Vec<(LogicalPlan, Vec<ColumnDef>)> = Vec::new();
        for leaf in union_all_branches(body)? {
            let query = match leaf {
                // A parenthesized branch keeps its own ORDER BY and LIMIT.
                SetExpr::Query(query) => *query,
                leaf => Query {
                    body: Box::new(leaf),
                    ..template.clone()
                },
            };
            let branch = self.bind_select_query(query, depth, correlated_columns.clone())?;
            // NOTE: each branch would report its own outer references in its
            // own slot order; merging them is not built.
            if !branch.outer_cols.is_empty() {
                return Err(Error::SqlParse(
                    "binder: a UNION ALL branch that reads the enclosing query is not supported"
                        .into(),
                ));
            }
            let columns = branch.derived_columns()?;
            bound.push((branch.plan, columns));
        }
        assert!(bound.len() >= 2, "a set operation has two sides");
        let width = bound[0].1.len();
        if bound.iter().any(|(_, columns)| columns.len() != width) {
            return Err(Error::SqlParse(
                "each UNION query must have the same number of columns".into(),
            ));
        }
        let mut columns = bound[0].1.clone();
        // `casts[b]`: branch b's row as the union's types, or empty when it
        // already has them.
        let mut casts: Vec<Vec<Expression>> = vec![Vec::new(); bound.len()];
        for (j, column) in columns.iter_mut().enumerate() {
            let types: Vec<_> = bound.iter().map(|(_, c)| c[j].ty).collect();
            let mut results: Vec<Expression> = (0..bound.len()).map(Expression::Column).collect();
            let common = unify_results(&types, results.iter_mut().collect())?.ok_or_else(|| {
                let other = types.iter().find(|t| **t != types[0]).unwrap_or(&types[0]);
                Error::SqlParse(format!(
                    "UNION types {:?} and {:?} cannot be matched",
                    types[0], other
                ))
            })?;
            column.ty = common;
            column.nullable = bound.iter().any(|(_, c)| c[j].nullable);
            for (b, result) in results.into_iter().enumerate() {
                if result != Expression::Column(b) {
                    // The result is `Column(b)` converted; the branch row
                    // holds that column at `j`.
                    let Expression::Cast { to, .. } = result else {
                        unreachable!("unify_results only wraps a column in a cast");
                    };
                    casts[b].push(Expression::Cast {
                        input: Box::new(Expression::Column(j)),
                        to,
                    });
                } else {
                    casts[b].push(Expression::Column(j));
                }
            }
        }
        for cast in &mut casts {
            if cast
                .iter()
                .enumerate()
                .all(|(j, e)| *e == Expression::Column(j))
            {
                cast.clear();
            }
        }
        let branches = bound.into_iter().map(|(plan, _)| plan).collect();
        Ok((LogicalPlan::UnionAll { branches, casts }, columns))
    }
}

/// The branches of a `a UNION ALL b UNION ALL c` chain, left to right. Every
/// other set operation is refused by name.
fn union_all_branches(body: SetExpr) -> Result<Vec<SetExpr>> {
    let mut branches = Vec::new();
    // The parser nests a chain to the left; walk it with a stack.
    let mut pending = vec![body];
    while let Some(next) = pending.pop() {
        let SetExpr::SetOperation {
            op,
            set_quantifier,
            left,
            right,
        } = next
        else {
            branches.push(next);
            if branches.len() > UNION_BRANCHES_MAX {
                return Err(Error::SqlParse(format!(
                    "binder: a UNION ALL of more than {UNION_BRANCHES_MAX} queries is not supported"
                )));
            }
            continue;
        };
        match (op, set_quantifier) {
            (SetOperator::Union, SetQuantifier::All) => {}
            (SetOperator::Union, _) => {
                return Err(Error::SqlParse(
                    "binder: UNION without ALL is not supported".into(),
                ))
            }
            (SetOperator::Intersect, _) => {
                return Err(Error::SqlParse("binder: INTERSECT is not supported".into()))
            }
            (SetOperator::Except | SetOperator::Minus, _) => {
                return Err(Error::SqlParse("binder: EXCEPT is not supported".into()))
            }
        }
        // Right first, so the left side comes off the stack first.
        pending.push(*right);
        pending.push(*left);
    }
    Ok(branches)
}
