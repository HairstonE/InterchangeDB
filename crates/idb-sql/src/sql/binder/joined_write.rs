//! `UPDATE t SET ... FROM items WHERE ...` and `DELETE FROM t USING items
//! WHERE ...` (DB-30).
//!
//! As in Postgres, the target is joined to the FROM (USING) items under the
//! WHERE. The statement binds as the SELECT `SELECT <SET values> FROM t
//! [alias], items WHERE ...`, so every FROM form a SELECT reads (tables,
//! views, derived tables, WITH names, joins, subqueries) works here too. Its
//! output list is then replaced by the target row as it will be written: the
//! SET columns by their values, converted by the assignment rule as in a plain
//! UPDATE, the other columns as read (the whole row as read for DELETE). The
//! session runs that SELECT to completion before the first write, as for
//! INSERT ... SELECT, keeps one row per target row and writes them through
//! the UPDATE or DELETE operator.

use sqlparser::ast::{self, Expr as AstExpr, SetExpr, Statement};

use super::{assign_to_column, dml_target_name, set_target_index, Binder, Scope};
use crate::common::{Error, Result};
use crate::sql::frontend;
use crate::sql::ir::expr::Expression;
use crate::sql::ir::logical::LogicalPlan;
use crate::storage::StorageEngine;

impl<E: StorageEngine> Binder<E> {
    /// Bind `verb` (UPDATE or DELETE; `assignments` is empty for DELETE) of
    /// `target` joined to `from` under `selection`.
    pub(super) fn bind_joined_write(
        &self,
        target: ast::TableWithJoins,
        from: Vec<ast::TableWithJoins>,
        assignments: Vec<ast::Assignment>,
        selection: Option<AstExpr>,
        verb: &str,
    ) -> Result<LogicalPlan> {
        assert!(verb == "UPDATE" || assignments.is_empty());
        if !target.joins.is_empty() {
            return Err(Error::SqlParse(format!(
                "binder: {verb} with JOIN is Phase 12"
            )));
        }
        let (table_name, _alias) = dml_target_name(&target.relation, verb)?;
        self.refuse_view_target(&table_name, verb)?;
        // In the SELECT below the target is a FROM item, where a WITH name
        // would hide the table; Postgres writes the table.
        if self.is_visible_cte(&table_name) {
            return Err(Error::SqlParse(format!(
                "binder: an {verb} target with the name of a WITH query is not supported"
            )));
        }
        let schema = self.catalog.get_table(&table_name)?;
        let target_scope = Scope::single(table_name.clone(), schema.clone());

        let mut set_columns: Vec<usize> = Vec::with_capacity(assignments.len());
        let mut values: Vec<ast::SelectItem> = Vec::with_capacity(assignments.len());
        for a in assignments {
            set_columns.push(set_target_index(&target_scope, a.target, &set_columns)?);
            values.push(ast::SelectItem::UnnamedExpr(a.value));
        }
        // DELETE reads no value; one item keeps the SELECT well formed.
        if values.is_empty() {
            values.push(ast::SelectItem::UnnamedExpr(AstExpr::Value(
                ast::Value::Boolean(true).into(),
            )));
        }
        let item_count = values.len();

        // A parsed `SELECT 1` gives every field of the query its empty value.
        let mut statements = frontend::parse("SELECT 1")?;
        let Some(Statement::Query(mut query)) = statements.pop() else {
            unreachable!("`SELECT 1` parses to one query");
        };
        let SetExpr::Select(select) = &mut *query.body else {
            unreachable!("`SELECT 1` is a SELECT");
        };
        select.projection = values;
        select.from = std::iter::once(target).chain(from).collect();
        select.selection = selection;
        let bound = self.bind_select_query(*query, 0, Vec::new())?;

        let LogicalPlan::Select {
            projection,
            aggregates,
            select_list,
            order_by,
            having,
            limit,
            ..
        } = &bound.plan
        else {
            unreachable!("bind_select_query yields a Select");
        };
        if !aggregates.is_empty() {
            return Err(Error::SqlParse(format!(
                "aggregate functions are not allowed in {verb}"
            )));
        }
        assert!(order_by.is_empty() && having.is_none() && limit.is_none());
        // A list of bare columns binds as a projection, any other as expressions.
        let items: Vec<Expression> = if select_list.is_empty() {
            projection.iter().map(|&i| Expression::Column(i)).collect()
        } else {
            assert!(projection.is_empty());
            select_list.clone()
        };
        assert_eq!(items.len(), item_count);
        // The target is the first FROM item, so its columns lead the joined row.
        let input_types: Vec<_> = bound.input.columns.iter().map(|c| c.ty).collect();
        assert!(input_types.len() >= schema.columns.len());
        assert!(bound
            .input
            .columns
            .iter()
            .zip(&schema.columns)
            .all(|(read, column)| read.name == column.name && read.ty == column.ty));

        let mut row: Vec<Expression> = (0..schema.columns.len()).map(Expression::Column).collect();
        for (&column, value) in set_columns.iter().zip(items) {
            row[column] = assign_to_column(&input_types, value, schema.columns[column].ty)?;
        }
        let mut source = bound.plan;
        let LogicalPlan::Select {
            projection,
            select_list,
            ..
        } = &mut source
        else {
            unreachable!("matched a Select above");
        };
        projection.clear();
        *select_list = row;
        Ok(LogicalPlan::JoinedWrite {
            table: table_name,
            source: Box::new(source),
            set_columns: (verb == "UPDATE").then_some(set_columns),
        })
    }
}
