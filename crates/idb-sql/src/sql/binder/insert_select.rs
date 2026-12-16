//! `INSERT INTO t [(columns)] SELECT ...` (DB-45), also behind a WITH, with
//! an optional `ON CONFLICT (columns) DO NOTHING`.
//!
//! The source query is bound as a derived table, and an outer SELECT over it
//! makes each full-width row of `t`: the target columns by the assignment
//! rule, defaults and generated keys for the rest, as `INSERT ... VALUES`
//! does. The session runs that SELECT to completion before the first write
//! (so the statement may read the table it writes, as in Postgres) and then
//! inserts its rows through the VALUES path, which checks every row first.

use sqlparser::ast::{self, Query};

use super::{omitted_column_value, Binder};
use crate::catalog::Schema;
use crate::common::{Error, Result};
use crate::sql::ir::expr::Expression;
use crate::sql::ir::logical::{DerivedTable, LogicalPlan};
use crate::storage::StorageEngine;
use crate::types::Value;

/// The derived-table name of the source query; `$` keeps it apart from any
/// name a statement can write without quotes.
const INSERT_SOURCE: &str = "$insert_source";

impl<E: StorageEngine> Binder<E> {
    /// Bind the SELECT source of an INSERT into `table` (`schema`), whose
    /// `targets[i]` is the column the source's column `i` fills.
    pub(super) fn bind_insert_select(
        &self,
        table: String,
        schema: &Schema,
        targets: Vec<usize>,
        source: Query,
        on: Option<ast::OnInsert>,
    ) -> Result<LogicalPlan> {
        let mut bound = self.bind_view_body(source, 1)?;
        // A bare NULL in the source list takes the type of the column it
        // fills, as in Postgres (a NULL alone has no type to compute with).
        if let LogicalPlan::Select { select_list, .. } = &mut bound.plan {
            for (item, &target) in select_list.iter_mut().zip(&targets) {
                if *item == Expression::Literal(Value::Null) {
                    *item = Expression::Cast {
                        input: Box::new(Expression::Literal(Value::Null)),
                        to: schema.columns[target].ty,
                    };
                }
            }
        }
        let source_columns = bound.derived_columns()?;
        match source_columns.len().cmp(&targets.len()) {
            std::cmp::Ordering::Greater => {
                return Err(Error::SqlParse(
                    "INSERT has more expressions than target columns".into(),
                ))
            }
            std::cmp::Ordering::Less => {
                return Err(Error::SqlParse(
                    "INSERT has more target columns than expressions".into(),
                ))
            }
            std::cmp::Ordering::Equal => {}
        }
        // An omitted column without a default is NULL, typed as the column so
        // the outer SELECT can type its output row.
        let mut row: Vec<Expression> = (0..schema.columns.len())
            .map(|index| {
                Ok(match omitted_column_value(schema, index)? {
                    Expression::Literal(Value::Null) => Expression::Cast {
                        input: Box::new(Expression::Literal(Value::Null)),
                        to: schema.columns[index].ty,
                    },
                    value => value,
                })
            })
            .collect::<Result<_>>()?;
        for (position, &target) in targets.iter().enumerate() {
            let column = &schema.columns[target];
            if column.is_always_identity() {
                return Err(Error::SqlParse(format!(
                    "cannot insert a non-DEFAULT value into column \"{}\"",
                    column.name
                )));
            }
            // The session converts each value by the assignment rule
            // (`cast::assign_row`) once the source has run.
            // NOTE (DB-45): converting values, not types, means a text value
            // into a number column parses as a quoted literal would, where
            // Postgres refuses a text-typed column; and a family mismatch is
            // found at the first row, not at bind time.
            row[target] = Expression::Column(position);
        }
        let conflict_key = match on {
            Some(on) => Some(self.conflict_key(schema, on)?),
            None => None,
        };
        let source = LogicalPlan::Select {
            table: INSERT_SOURCE.into(),
            joins: Vec::new(),
            derived: vec![DerivedTable {
                alias: INSERT_SOURCE.into(),
                plan: Box::new(bound.plan),
                schema: source_columns,
            }],
            scalar_subqueries: Vec::new(),
            in_subqueries: Vec::new(),
            correlated_subqueries: Vec::new(),
            projection: Vec::new(),
            aggregates: Vec::new(),
            select_list: row,
            filter: None,
            order_by: Vec::new(),
            having: None,
            limit: None,
        };
        Ok(LogicalPlan::InsertSelect {
            table,
            source: Box::new(source),
            conflict_key,
        })
    }

    /// `ON CONFLICT (columns) DO NOTHING`, the only form upstream uses: the
    /// columns, sorted, which must be those of the primary key or of a unique
    /// index.
    fn conflict_key(&self, schema: &Schema, on: ast::OnInsert) -> Result<Vec<usize>> {
        let ast::OnInsert::OnConflict(ast::OnConflict {
            conflict_target: Some(ast::ConflictTarget::Columns(columns)),
            action: ast::OnConflictAction::DoNothing,
        }) = on
        else {
            return Err(Error::SqlParse(
                "binder: only ON CONFLICT (columns) DO NOTHING is supported".into(),
            ));
        };
        let mut key = columns
            .iter()
            .map(|ident| {
                schema
                    .columns
                    .iter()
                    .position(|c| c.name == ident.value && !c.is_hidden())
                    .ok_or_else(|| {
                        Error::SqlParse(format!("column \"{}\" does not exist", ident.value))
                    })
            })
            .collect::<Result<Vec<usize>>>()?;
        key.sort_unstable();
        key.dedup();
        let indexes = self.catalog.indexes_for_table(schema.table_id, schema)?;
        let mut unique_keys = std::iter::once(schema.primary_key.clone())
            .chain(
                indexes
                    .into_iter()
                    .filter(|handle| handle.def.unique)
                    .map(|handle| handle.def.columns),
            )
            .map(|mut columns| {
                columns.sort_unstable();
                columns
            });
        if !unique_keys.any(|columns| columns == key) {
            return Err(Error::SqlParse(
                "there is no unique or exclusion constraint matching the ON CONFLICT \
                 specification"
                    .into(),
            ));
        }
        assert!(!key.is_empty());
        Ok(key)
    }
}
