//! Views (DB-22). `CREATE VIEW` binds the view's query once, to check it and
//! to fix its column names and types, and stores the query's text. A FROM item
//! that names a view parses that text again and binds it there as a derived
//! table, so a view over a view expands the same way.

use std::sync::Arc;

use sqlparser::ast::{self, Query, Statement, TableAlias};

use super::cte::FromEntry;
use super::{object_name_to_string, refuse_empty_name, refuse_present, Binder, MAX_DERIVED_DEPTH};
use crate::catalog::{Schema, TableId, ViewDef};
use crate::common::{Error, Result};
use crate::sql::frontend;
use crate::sql::ir::logical::{DerivedTable, LogicalPlan};
use crate::storage::StorageEngine;

impl<E: StorageEngine> Binder<E> {
    /// `CREATE [OR REPLACE] VIEW name [(columns)] AS query`. `sql` is the
    /// statement's text, from which the query is stored as written.
    pub(super) fn bind_create_view(&self, stmt: Statement, sql: &str) -> Result<LogicalPlan> {
        // Exhaustive: a field sqlparser adds later must be handled here.
        let Statement::CreateView {
            or_replace,
            materialized,
            name,
            columns,
            query,
            options,
            cluster_by,
            comment,
            with_no_schema_binding,
            if_not_exists,
            temporary,
            to,
            params,
        } = stmt
        else {
            unreachable!("the caller matched CREATE VIEW");
        };
        refuse_present(&[
            (materialized, "CREATE MATERIALIZED VIEW"),
            (temporary, "CREATE TEMPORARY VIEW"),
            (
                options != ast::CreateTableOptions::None,
                "view options (WITH ...)",
            ),
            (!cluster_by.is_empty(), "CLUSTER BY on a view"),
            (comment.is_some(), "a view COMMENT"),
            (with_no_schema_binding, "WITH NO SCHEMA BINDING"),
            (if_not_exists, "CREATE VIEW IF NOT EXISTS"),
            (to.is_some(), "CREATE VIEW ... TO"),
            (
                params.is_some(),
                "ALGORITHM / DEFINER / SQL SECURITY on a view",
            ),
            (
                columns
                    .iter()
                    .any(|c| c.data_type.is_some() || c.options.is_some()),
                "a type or option in a view column list",
            ),
        ])?;
        let name = object_name_to_string(&name);
        refuse_empty_name(&name)?;
        let body = frontend::view_body_text(sql)?;
        let parsed = parse_view_query(body, &name)?;
        // Pair check: the stored text must be the query the parser read.
        if parsed != *query {
            return Err(Error::Internal(format!(
                "CREATE VIEW {name}: the text after AS does not parse to the view's query"
            )));
        }

        *self.view_deps.borrow_mut() = Some(Vec::new());
        self.views_expanding.borrow_mut().push(name.clone());
        let bound = self.bind_view_body(parsed, 0);
        self.views_expanding.borrow_mut().pop();
        let mut depends_on = self
            .view_deps
            .borrow_mut()
            .take()
            .expect("set before the bind");
        let mut view_columns = bound?.derived_columns()?;

        // Postgres: fewer names rename the first columns; more is an error.
        if columns.len() > view_columns.len() {
            return Err(Error::SqlParse(
                "CREATE VIEW specifies more column names than columns".into(),
            ));
        }
        for (column, given) in view_columns.iter_mut().zip(&columns) {
            column.name = given.name.value.clone();
        }
        for (i, column) in view_columns.iter().enumerate() {
            if view_columns[..i].iter().any(|c| c.name == column.name) {
                return Err(Error::SqlParse(format!(
                    "column \"{}\" specified more than once",
                    column.name
                )));
            }
        }
        depends_on.sort();
        depends_on.dedup();
        Ok(LogicalPlan::CreateView {
            view: ViewDef {
                name,
                sql: body.to_string(),
                columns: view_columns,
                depends_on,
            },
            or_replace,
        })
    }

    /// If `name` is a view, bind this use of it as a derived table and return
    /// its FROM-list entry; `None` means "not a view".
    pub(super) fn resolve_view_use(
        &self,
        name: &str,
        alias: Option<&TableAlias>,
        depth: usize,
        derived: &mut Vec<DerivedTable>,
    ) -> Result<Option<FromEntry>> {
        let Some(view) = self.catalog.get_view(name) else {
            return Ok(None);
        };
        self.record_relation(name);
        // NOTE: Postgres accepts an OR REPLACE that makes views name each
        // other and fails each later use. Here CREATE binds its query with the
        // new view's name on the stack, so that REPLACE fails instead and no
        // cycle is ever stored; this check at use stays as the backstop.
        if self.views_expanding.borrow().iter().any(|v| v == name) {
            return Err(Error::SqlParse(format!(
                "infinite recursion detected in rules for relation \"{name}\""
            )));
        }
        if self.in_recursive_step() {
            return Err(Error::SqlParse(
                "binder: a view in the step of a recursive WITH query is not supported".into(),
            ));
        }
        if depth + 1 > MAX_DERIVED_DEPTH {
            return Err(Error::SqlParse(format!(
                "binder: derived tables nested deeper than {MAX_DERIVED_DEPTH} levels \
                 not supported"
            )));
        }
        if alias.is_some_and(|a| !a.columns.is_empty()) {
            return Err(Error::SqlParse(
                "binder: a column list on a table alias is not supported".into(),
            ));
        }
        let query = parse_view_query(&view.sql, name)?;
        self.views_expanding.borrow_mut().push(name.to_string());
        let bound = self.bind_view_body(query, depth + 1);
        self.views_expanding.borrow_mut().pop();
        let bound = bound?;
        let mut columns = bound.derived_columns()?;
        if columns.len() != view.columns.len() {
            return Err(Error::SqlParse(format!(
                "view \"{name}\" no longer matches its definition: its query gives {} \
                 columns, the view has {}",
                columns.len(),
                view.columns.len()
            )));
        }
        for (column, stored) in columns.iter_mut().zip(&view.columns) {
            column.name = stored.name.clone();
        }
        let exposed = match alias {
            Some(a) => {
                // As for a WITH name: the planner finds a leaf by its exposed
                // name, so an alias that is also a table would name two leaves.
                if self.catalog.get_table(&a.name.value).is_ok() {
                    return Err(Error::SqlParse(format!(
                        "binder: view '{name}' cannot take the alias '{}': a table has that name",
                        a.name.value
                    )));
                }
                a.name.value.clone()
            }
            None => name.to_string(),
        };
        refuse_empty_name(&exposed)?;
        let schema = Arc::new(Schema {
            name: exposed.clone(),
            table_id: TableId(0),
            columns: columns.clone(),
            primary_key: vec![],
        });
        derived.push(DerivedTable {
            alias: exposed.clone(),
            plan: Box::new(bound.plan),
            schema: columns,
        });
        // The exposed name is the relation's only name, as for a FROM-subquery.
        Ok(Some((exposed, None, schema)))
    }

    /// Note a table or view that the query of the view being made names
    /// directly (a name met while expanding another view is that view's).
    pub(super) fn record_relation(&self, name: &str) {
        if self.views_expanding.borrow().len() == 1 {
            if let Some(deps) = self.view_deps.borrow_mut().as_mut() {
                deps.push(name.to_string());
            }
        }
    }

    /// Refuse a write, TRUNCATE or index on a view by name.
    pub(super) fn refuse_view_target(&self, name: &str, verb: &str) -> Result<()> {
        match self.catalog.get_view(name) {
            Some(_) => Err(Error::SqlParse(format!(
                "binder: {verb} on a view is not supported"
            ))),
            None => Ok(()),
        }
    }
}

/// The stored query of a view, parsed: exactly one SELECT-shaped statement.
fn parse_view_query(text: &str, name: &str) -> Result<Query> {
    let mut statements = frontend::parse(text)?;
    match (statements.pop(), statements.is_empty()) {
        (Some(Statement::Query(query)), true) => Ok(*query),
        _ => Err(Error::SqlParse(format!(
            "view \"{name}\": its query is not one SELECT"
        ))),
    }
}
