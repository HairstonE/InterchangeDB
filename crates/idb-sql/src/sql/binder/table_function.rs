//! Table functions in FROM (DB-45): `generate_series`, and `unnest` of an
//! ARRAY literal WITH ORDINALITY.
//!
//! A table function reads the FROM items to its left (Postgres treats a
//! function in FROM as LATERAL). The binder folds those items and the function
//! into one relation: a derived table whose plan is `LogicalPlan::TableFunction`
//! over `SELECT *` of the items. The scope keeps every item's name and columns
//! at their usual places in the row, so the rest of the query binds as before;
//! the planners see one relation, which keeps a cost-based planner from moving
//! the function away from the items it reads.

use std::sync::Arc;

use sqlparser::ast::{self, Expr as AstExpr, SetExpr, TableAlias, TableFactor};

use super::{
    alias_column_names, bind_plain_expression, bind_predicate, object_name_to_string,
    refuse_empty_name, Binder, Scope, SubqueryCtx,
};
use crate::catalog::{ColumnDef, Schema, TableId};
use crate::common::{Error, Result};
use crate::sql::ir::expr::Expression;
use crate::sql::ir::logical::{DerivedTable, JoinClause, JoinKind, LogicalPlan, TableFunctionCall};
use crate::storage::StorageEngine;
use crate::types::{ColumnType, Value};

/// The FROM items bound so far, as the plan will name them: the first
/// relation (`None` until one exists), then one join clause per later item.
pub(super) struct FromItems {
    pub head: Option<String>,
    pub joins: Vec<(String, Option<String>, Option<AstExpr>, JoinKind)>,
}

/// A table function call in FROM, taken apart.
struct Call {
    name: String,
    args: Vec<AstExpr>,
    alias: Option<TableAlias>,
    /// `WITH ORDINALITY` (only the UNNEST form carries it).
    ordinality: bool,
}

/// Is `factor` a function call or a VALUES list (as opposed to a table,
/// subquery or join)?
pub(super) fn is_table_function(factor: &TableFactor) -> bool {
    matches!(
        factor,
        TableFactor::Table { args: Some(_), .. }
            | TableFactor::Function { .. }
            | TableFactor::UNNEST { .. }
    ) || matches!(factor, TableFactor::Derived { subquery, .. }
        if matches!(*subquery.body, SetExpr::Values(_)))
}

impl<E: StorageEngine> Binder<E> {
    /// Bind the table function `factor`, joined to the items before it with
    /// `kind` and `on`: fold those items and the function into one relation
    /// (module doc). Returns the ON predicate, which the caller adds to WHERE
    /// (for an inner join that is the same filter); `None` for `ON TRUE`.
    pub(super) fn bind_table_function(
        &self,
        factor: TableFactor,
        on: Option<AstExpr>,
        scope: &mut Scope,
        items: &mut FromItems,
        derived: &mut Vec<DerivedTable>,
        ctx: &mut SubqueryCtx<E>,
    ) -> Result<Option<AstExpr>> {
        if self.in_recursive_step() {
            return Err(Error::SqlParse(
                "binder: a table function in the step of a recursive WITH query is not supported"
                    .into(),
            ));
        }
        let (call_bound, table_name, function_columns) = match factor {
            TableFactor::Derived { .. } => self.bind_values(factor, scope)?,
            other => self.bind_call(take_call(other)?, scope)?,
        };

        let input = self.fold_input(scope, items, derived, ctx)?;
        let mut columns: Vec<ColumnDef> = scope
            .tables
            .iter()
            .flat_map(|t| t.schema.columns.iter().cloned())
            .collect();
        columns.extend(function_columns.iter().cloned());
        let alias = format!("$tf{}", scope.tables.len());
        derived.push(DerivedTable {
            alias: alias.clone(),
            plan: Box::new(LogicalPlan::TableFunction {
                input: Box::new(input),
                call: call_bound,
            }),
            schema: columns,
        });
        let schema = Arc::new(Schema {
            name: table_name.clone(),
            table_id: TableId(0),
            columns: function_columns,
            primary_key: vec![],
        });
        scope.push(table_name, None, schema)?;
        items.head = Some(alias);
        Ok(on.filter(|e| !is_true_literal(e)))
    }

    /// A function call: the bound call, its relation name and its columns.
    fn bind_call(
        &self,
        call: Call,
        scope: &Scope,
    ) -> Result<(TableFunctionCall, String, Vec<ColumnDef>)> {
        // The call, and its columns as (default name, type, nullable).
        let (call_bound, outputs) = match call.name.as_str() {
            "generate_series" => {
                let bound = self.bind_series(&call, scope)?;
                let TableFunctionCall::Series { ty, .. } = &bound else {
                    unreachable!("bind_series binds a series");
                };
                let ty = *ty;
                (bound, vec![("generate_series", ty, false)])
            }
            "unnest" if call.ordinality => {
                let bound = self.bind_unnest(&call, scope)?;
                let TableFunctionCall::Unnest { ty, .. } = &bound else {
                    unreachable!("bind_unnest binds an unnest");
                };
                let ty = *ty;
                (
                    bound,
                    vec![
                        ("unnest", ty, true),
                        ("ordinality", ColumnType::Int64, false),
                    ],
                )
            }
            "unnest" => {
                return Err(Error::SqlParse(
                    "binder: unnest without WITH ORDINALITY is not supported".into(),
                ))
            }
            other => {
                return Err(Error::SqlParse(format!(
                    "binder: table function {other} is not supported"
                )))
            }
        };
        let defaults: Vec<&str> = outputs.iter().map(|(name, _, _)| *name).collect();
        let (table_name, names) = output_names(&call, &defaults)?;
        let function_columns: Vec<ColumnDef> = names
            .into_iter()
            .zip(outputs)
            .map(|(name, (_, ty, nullable))| ColumnDef {
                name,
                ty,
                nullable,
                default: None,
            })
            .collect();
        Ok((call_bound, table_name, function_columns))
    }

    /// `(VALUES (...), ...) AS t(a, b)`: each column takes one type by the
    /// CASE rule (`unify_results`: int4 < int8 < numeric, a quoted literal
    /// reads as that type); a column of quoted literals and NULLs only is text
    /// (VARCHAR of its longest literal), as in Postgres. The columns are
    /// `column1`, `column2`, ... unless the alias names them.
    fn bind_values(
        &self,
        factor: TableFactor,
        scope: &Scope,
    ) -> Result<(TableFunctionCall, String, Vec<ColumnDef>)> {
        // LATERAL changes nothing: a VALUES list of constants reads nothing.
        let TableFactor::Derived {
            lateral: _,
            subquery,
            alias,
        } = factor
        else {
            unreachable!("is_table_function chose a VALUES list");
        };
        super::refuse_unread_clauses(&subquery)?;
        if subquery.with.is_some()
            || subquery.order_by.is_some()
            || subquery.limit.is_some()
            || subquery.offset.is_some()
        {
            return Err(Error::SqlParse(
                "binder: WITH, ORDER BY, LIMIT or OFFSET on a VALUES list in FROM is not \
                 supported"
                    .into(),
            ));
        }
        let alias = alias.ok_or_else(|| {
            Error::SqlParse("binder: derived table (FROM-subquery) requires an alias".into())
        })?;
        let SetExpr::Values(ast::Values { explicit_row, rows }) = *subquery.body else {
            unreachable!("is_table_function chose a VALUES body");
        };
        if explicit_row {
            return Err(Error::SqlParse(
                "binder: ROW in VALUES is not supported".into(),
            ));
        }
        if rows.len() > LIST_ELEMENTS_MAX {
            return Err(Error::SqlParse(format!(
                "binder: a VALUES list of more than {LIST_ELEMENTS_MAX} rows is not supported"
            )));
        }
        let width = rows.first().map_or(0, Vec::len);
        assert!(width > 0, "the parser reads at least one value per row");
        if rows.iter().any(|row| row.len() != width) {
            return Err(Error::SqlParse(
                "VALUES lists must all be the same length".into(),
            ));
        }
        let mut bound: Vec<Vec<Expression>> = rows
            .iter()
            .map(|row| self.bind_arguments(row, scope))
            .collect::<Result<_>>()?;
        let scope_types = super::scope_column_types(scope);
        let mut types = Vec::with_capacity(width);
        for j in 0..width {
            let column: Vec<&mut Expression> = bound.iter_mut().map(|row| &mut row[j]).collect();
            types.push(values_column_type(&scope_types, column)?);
        }
        let table = alias.name.value.clone();
        refuse_empty_name(&table)?;
        let mut names: Vec<String> = (1..=width).map(|i| format!("column{i}")).collect();
        rename_columns(&table, &alias, &mut names)?;
        let columns = names
            .into_iter()
            .zip(&types)
            .map(|(name, ty)| ColumnDef {
                name,
                ty: *ty,
                nullable: true,
                default: None,
            })
            .collect();
        let call = TableFunctionCall::Values { rows: bound, types };
        Ok((call, table, columns))
    }

    /// `generate_series(start, stop[, step])`: integer arguments, the step 1
    /// when absent; the type is int8 when an argument is int8, else int4.
    fn bind_series(&self, call: &Call, scope: &Scope) -> Result<TableFunctionCall> {
        if !(2..=3).contains(&call.args.len()) {
            return Err(Error::SqlParse(format!(
                "binder: generate_series takes 2 or 3 arguments, got {}",
                call.args.len()
            )));
        }
        let mut args = self.bind_arguments(&call.args, scope)?;
        if args.len() == 2 {
            args.push(Expression::Literal(Value::Int32(1)));
        }
        let column_types = super::scope_column_types(scope);
        let mut ty = ColumnType::Int32;
        for arg in &args {
            match arg.column_type(&column_types) {
                // A NULL or a parameter has no type of its own.
                None | Some(ColumnType::Int32) => {}
                Some(ColumnType::Int64) => ty = ColumnType::Int64,
                Some(other) => {
                    return Err(Error::SqlParse(format!(
                        "binder: generate_series over {other:?} is not supported \
                         (only integers)"
                    )))
                }
            }
        }
        let [start, stop, step]: [Expression; 3] = args
            .try_into()
            .expect("three arguments after the default step");
        Ok(TableFunctionCall::Series {
            start,
            stop,
            step,
            ty,
        })
    }

    /// `unnest(ARRAY[...]) WITH ORDINALITY` over strings: the element type is
    /// the longest string's VARCHAR (Postgres says text).
    fn bind_unnest(&self, call: &Call, scope: &Scope) -> Result<TableFunctionCall> {
        assert!(call.ordinality, "only the WITH ORDINALITY form is bound");
        if call.args.len() > LIST_ELEMENTS_MAX {
            return Err(Error::SqlParse(format!(
                "binder: an ARRAY of more than {LIST_ELEMENTS_MAX} elements is not supported"
            )));
        }
        let elements = self.bind_arguments(&call.args, scope)?;
        let column_types = super::scope_column_types(scope);
        let mut length = 1;
        for element in &elements {
            match element.column_type(&column_types) {
                // A NULL has no type of its own.
                None => {}
                Some(ColumnType::Varchar(n) | ColumnType::Char(n)) => length = length.max(n),
                Some(other) => {
                    return Err(Error::SqlParse(format!(
                        "binder: unnest over an ARRAY of {other:?} is not supported \
                         (only strings)"
                    )))
                }
            }
        }
        Ok(TableFunctionCall::Unnest {
            elements,
            ty: ColumnType::Varchar(length),
        })
    }

    /// Bind a call's arguments. They see the FROM items to their left (the
    /// scope so far), not the enclosing query's columns.
    fn bind_arguments(&self, arguments: &[AstExpr], scope: &Scope) -> Result<Vec<Expression>> {
        let outer_refs_before = scope.outer_refs.borrow().len();
        let mut args = Vec::with_capacity(arguments.len());
        for arg in arguments {
            let bound =
                bind_plain_expression(scope, arg.clone(), self, "a table function argument")?;
            if scope.outer_refs.borrow().len() != outer_refs_before {
                return Err(Error::SqlParse(
                    "binder: a table function argument that names a column of an enclosing \
                     query is not supported"
                        .into(),
                ));
            }
            args.push(bound);
        }
        assert_eq!(args.len(), arguments.len());
        Ok(args)
    }

    /// The FROM items bound so far as one `SELECT *` (a SELECT with no FROM
    /// when there are none), taking their join clauses and derived tables.
    fn fold_input(
        &self,
        scope: &Scope,
        items: &mut FromItems,
        derived: &mut Vec<DerivedTable>,
        ctx: &mut SubqueryCtx<E>,
    ) -> Result<LogicalPlan> {
        let slots_before = ctx.slot_count();
        let mut joins = Vec::with_capacity(items.joins.len());
        for (right_table, right_alias, on, kind) in std::mem::take(&mut items.joins) {
            // The folded items' columns are never NULL-padded in the outer
            // row (the derived schema copies them as they are).
            if kind == JoinKind::LeftOuter {
                return Err(Error::SqlParse(
                    "binder: a LEFT JOIN before a table function in the same FROM is not \
                     supported"
                        .into(),
                ));
            }
            let on = match on {
                Some(e) => Some(bind_predicate(scope, e, ctx)?),
                None => None,
            };
            joins.push(JoinClause {
                right_table,
                right_alias,
                on,
                kind,
            });
        }
        if ctx.slot_count() != slots_before {
            return Err(Error::SqlParse(
                "binder: a subquery in an ON clause before a table function is not supported"
                    .into(),
            ));
        }
        Ok(LogicalPlan::Select {
            table: items.head.take().unwrap_or_default(),
            joins,
            derived: std::mem::take(derived),
            scalar_subqueries: Vec::new(),
            in_subqueries: Vec::new(),
            correlated_subqueries: Vec::new(),
            projection: Vec::new(),
            aggregates: Vec::new(),
            select_list: Vec::new(),
            filter: None,
            order_by: Vec::new(),
            having: None,
            limit: None,
        })
    }
}

/// The parts of a table-function factor; any other clause is refused.
fn take_call(factor: TableFactor) -> Result<Call> {
    match factor {
        TableFactor::Table {
            name,
            alias,
            args: Some(args),
            with_hints,
            version,
            with_ordinality,
            partitions,
            json_path,
            sample,
            index_hints,
        } => {
            // `refuse_unread_clauses` already refused every other clause; the
            // pair check keeps this site honest on its own.
            assert!(
                with_hints.is_empty()
                    && version.is_none()
                    && !with_ordinality
                    && partitions.is_empty()
                    && json_path.is_none()
                    && sample.is_none()
                    && index_hints.is_empty(),
                "refuse_unread_clauses lets only the arguments through"
            );
            if args.settings.is_some() {
                return Err(Error::SqlParse(
                    "binder: SETTINGS in a table function is not supported".into(),
                ));
            }
            Ok(Call {
                name: object_name_to_string(&name).to_ascii_lowercase(),
                args: unnamed_args(args.args)?,
                alias,
                ordinality: false,
            })
        }
        // LATERAL changes nothing: a function in FROM reads the items to its
        // left with or without the word, as in Postgres.
        TableFactor::Function {
            lateral: _,
            name,
            args,
            alias,
        } => Ok(Call {
            name: object_name_to_string(&name).to_ascii_lowercase(),
            args: unnamed_args(args)?,
            alias,
            ordinality: false,
        }),
        TableFactor::UNNEST {
            alias,
            array_exprs,
            with_offset,
            with_offset_alias,
            with_ordinality,
        } => {
            if with_offset || with_offset_alias.is_some() {
                return Err(Error::SqlParse(
                    "binder: unnest WITH OFFSET is not supported".into(),
                ));
            }
            let [AstExpr::Array(array)] = <[AstExpr; 1]>::try_from(array_exprs).map_err(|_| {
                Error::SqlParse("binder: unnest of more than one array is not supported".into())
            })?
            else {
                return Err(Error::SqlParse(
                    "binder: unnest of anything but an ARRAY[...] literal is not supported".into(),
                ));
            };
            Ok(Call {
                name: "unnest".into(),
                args: array.elem,
                alias,
                ordinality: with_ordinality,
            })
        }
        _ => unreachable!("is_table_function chose this factor"),
    }
}

fn unnamed_args(args: Vec<ast::FunctionArg>) -> Result<Vec<AstExpr>> {
    args.into_iter()
        .map(|arg| match arg {
            ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(e)) => Ok(e),
            _ => Err(Error::SqlParse(
                "binder: a named or `*` argument to a table function is not supported".into(),
            )),
        })
        .collect()
}

/// The relation and column names of a call, as Postgres names them: without
/// an alias, relation `f` with the default column names; `AS x` names the
/// relation and the first column `x`; `AS t(a, b)` names the relation `t` and
/// the columns from the left.
fn output_names(call: &Call, defaults: &[&str]) -> Result<(String, Vec<String>)> {
    let mut names: Vec<String> = defaults.iter().map(|d| d.to_string()).collect();
    let Some(alias) = &call.alias else {
        return Ok((call.name.clone(), names));
    };
    let table = alias.name.value.clone();
    refuse_empty_name(&table)?;
    names[0] = table.clone();
    rename_columns(&table, alias, &mut names)?;
    Ok((table, names))
}

/// Rename `names` from the left by the alias' column list, `AS t(a, b)`.
fn rename_columns(table: &str, alias: &TableAlias, names: &mut [String]) -> Result<()> {
    let columns = alias_column_names(&alias.columns)?;
    if columns.len() > names.len() {
        return Err(Error::SqlParse(format!(
            "table \"{table}\" has {} columns available but {} columns specified",
            names.len(),
            columns.len()
        )));
    }
    for (name, column) in names.iter_mut().zip(columns) {
        *name = column.value;
    }
    Ok(())
}

/// The type of one VALUES column, after converting its values to it (the
/// CASE rule). Quoted literals and NULLs only: text, as VARCHAR of the
/// longest literal.
fn values_column_type(types: &[ColumnType], column: Vec<&mut Expression>) -> Result<ColumnType> {
    let mut length: u16 = 1;
    let mut typed = false;
    for value in &column {
        match &**value {
            Expression::Literal(Value::Varchar(text)) => {
                length = length.max(u16::try_from(text.chars().count()).unwrap_or(u16::MAX));
            }
            Expression::Literal(Value::Null) => {}
            _ => typed = true,
        }
    }
    if !typed {
        return Ok(ColumnType::Varchar(length));
    }
    let common = super::unify_results(types, column)?;
    common.ok_or_else(|| Error::SqlParse("binder: VALUES column types cannot be matched".into()))
}

/// Most elements of an ARRAY literal `unnest` reads, and most rows of a VALUES
/// list in FROM. The list is in the statement text, so this only bounds the
/// binder's work.
const LIST_ELEMENTS_MAX: usize = 100_000;

fn is_true_literal(e: &AstExpr) -> bool {
    matches!(
        e,
        AstExpr::Value(ast::ValueWithSpan {
            value: ast::Value::Boolean(true),
            ..
        })
    )
}
