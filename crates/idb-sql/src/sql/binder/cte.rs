//! `WITH name [(columns)] AS (query)` — common table expressions.
//!
//! A CTE is not a plan node of its own. Each use of its name in a FROM list
//! is bound as a derived table (the same `DerivedTable` a FROM-subquery makes),
//! so every planner, both execution models, and the prepared-statement
//! walkers already handle it.
//!
//! The binder keeps one `CteState` per statement: the names declared so far
//! (as AST, rebound at each use) and how many of them the query being bound
//! may see. The body of CTE `k` sees only CTEs `0..k`, so a name inside its
//! own body (or a later one) is never itself.

use std::sync::Arc;

use sqlparser::ast::{
    GroupByExpr, Ident, Query, SetExpr, SetOperator, SetQuantifier, Statement, TableAlias,
};

use super::{alias_column_names, Binder, BoundSelect, MAX_DERIVED_DEPTH};
use crate::catalog::{ColumnDef, Schema, TableId};
use crate::common::{Error, Result};
use crate::sql::ir::expr::Expression;
use crate::sql::ir::logical::{DerivedTable, LogicalPlan};
use crate::storage::StorageEngine;
use crate::types::Value;

/// One declared CTE, kept as AST because each use binds it again.
#[derive(Clone)]
struct CteDef {
    name: String,
    /// The optional `name(a, b)` column list; empty when absent.
    columns: Vec<Ident>,
    query: Query,
    /// `WITH RECURSIVE` and a `UNION` body: bound as start and step.
    recursive: bool,
}

/// The recursive name whose start or step is being bound.
struct RecursiveScope {
    name: String,
    /// The columns of the name, typed by the start query.
    columns: Vec<ColumnDef>,
    /// True while binding the step, where the name is the work table.
    in_step: bool,
    /// How many times the step has referred to the name.
    uses: usize,
    /// The subquery depth the step binds at: a reference from deeper is
    /// inside a subquery of the step.
    depth: usize,
}

/// What the binder knows about the CTEs of the statement being bound.
#[derive(Default)]
pub(super) struct CteState {
    defs: Vec<CteDef>,
    /// `defs[..visible]` are the CTEs the query being bound may use.
    visible: usize,
    recursive: Option<RecursiveScope>,
    /// The statement said `WITH RECURSIVE`: every name of the list is then in
    /// scope of every query of the list (Postgres), also the later ones.
    all_names_in_scope: bool,
}

/// A FROM-list entry: `(scope name, scope alias, schema)`.
pub(super) type FromEntry = (String, Option<String>, Arc<Schema>);

impl<E: StorageEngine> Binder<E> {
    /// Bind a top-level query that starts with `WITH`. The state is cleared
    /// on every exit so one statement's names never reach the next.
    pub(super) fn bind_with_query(&self, mut query: Query) -> Result<LogicalPlan> {
        let with = query.with.take().expect("caller checked `with` is present");
        // `WITH ... INSERT INTO t SELECT ...` (DB-45): the WITH belongs to the
        // INSERT's source query, which binds it with its own names.
        if let SetExpr::Insert(Statement::Insert(insert)) = &mut *query.body {
            if let Some(source) = insert.source.as_mut().filter(|s| s.with.is_none()) {
                if !matches!(*source.body, SetExpr::Values(_)) {
                    source.with = Some(with);
                    let SetExpr::Insert(Statement::Insert(insert)) = *query.body else {
                        unreachable!("matched an INSERT above");
                    };
                    return self.bind_insert(insert);
                }
            }
        }
        // `WITH ... UPDATE` (DB-30): the names are visible in the UPDATE's
        // FROM items and in its subqueries.
        if let SetExpr::Update(update) = *query.body {
            let result = self.declare_ctes(with).and_then(|()| self.bind(update));
            *self.cte.borrow_mut() = CteState::default();
            return result;
        }
        if matches!(*query.body, SetExpr::Insert(_)) {
            return Err(Error::SqlParse(
                "binder: WITH in front of INSERT ... VALUES is not supported".into(),
            ));
        }
        let result = self
            .declare_ctes(with)
            .and_then(|()| self.bind_select_query(query, 0, Vec::new()));
        *self.cte.borrow_mut() = CteState::default();
        Ok(result?.plan)
    }

    /// Bind a query whose WITH sits inside another query (a subquery, a
    /// derived table, a WITH query's body). As in Postgres its names are
    /// visible only inside this query and shadow the names visible here.
    /// The query binds in a state of its own: the names visible here, then
    /// its own; the outer state comes back on every exit.
    pub(super) fn bind_nested_with(
        &self,
        mut query: Query,
        depth: usize,
        correlated_columns: Vec<super::OuterColumn>,
    ) -> Result<BoundSelect> {
        let with = query.with.take().expect("caller checked `with` is present");
        // NOTE: WITH RECURSIVE nested in a query, and any WITH nested in a
        // WITH RECURSIVE statement (where every name of the outer list is in
        // scope everywhere, also inside the nested query) are refused: the
        // upstream DOOMbench SQL needs neither.
        if with.recursive {
            return Err(Error::SqlParse(
                "binder: WITH RECURSIVE inside a subquery, a derived table or a WITH query \
                 is not supported"
                    .into(),
            ));
        }
        let outer = std::mem::take(&mut *self.cte.borrow_mut());
        if outer.all_names_in_scope {
            *self.cte.borrow_mut() = outer;
            return Err(Error::SqlParse(
                "binder: WITH inside a query of a WITH RECURSIVE statement is not supported".into(),
            ));
        }
        assert!(
            outer.recursive.is_none(),
            "a recursive scope implies WITH RECURSIVE"
        );
        {
            let mut state = self.cte.borrow_mut();
            state.defs = outer.defs[..outer.visible].to_vec();
            state.visible = state.defs.len();
        }
        let result = self
            .declare_ctes(with)
            .and_then(|()| self.bind_select_query(query, depth, correlated_columns));
        *self.cte.borrow_mut() = outer;
        result
    }

    fn declare_ctes(&self, with: sqlparser::ast::With) -> Result<()> {
        let mut state = self.cte.borrow_mut();
        state.all_names_in_scope = with.recursive;
        // The names of an enclosing query come first (a nested WITH); only
        // this list's own names must be distinct.
        let list_start = state.defs.len();
        for cte in with.cte_tables {
            let name = cte.alias.name.value.clone();
            super::refuse_empty_name(&name)?;
            // Refuse what is not read (`WITH x AS (...) FROM y`).
            if cte.from.is_some() {
                return Err(Error::SqlParse(format!(
                    "binder: WITH query '{name}': a FROM after the definition is not supported"
                )));
            }
            // An unused WITH query is never bound, so a write in one would
            // be dropped with no error: refuse it here.
            if !matches!(
                *cte.query.body,
                SetExpr::Select(_) | SetExpr::SetOperation { .. } | SetExpr::Query(_)
            ) {
                return Err(Error::SqlParse(format!(
                    "binder: WITH query '{name}': only SELECT is supported"
                )));
            }
            if state.defs[list_start..].iter().any(|d| d.name == name) {
                return Err(Error::SqlParse(format!(
                    "binder: WITH query name '{name}' specified more than once"
                )));
            }
            state.defs.push(CteDef {
                name,
                columns: alias_column_names(&cte.alias.columns)?,
                recursive: with.recursive
                    && matches!(*cte.query.body, SetExpr::SetOperation { .. }),
                query: *cte.query,
            });
        }
        state.visible = state.defs.len();
        Ok(())
    }

    /// If `name` is a CTE visible here, bind this use of it as a derived
    /// table and return its FROM-list entry; `None` means "not a CTE name".
    ///
    /// NOTE (plan deviation, owner decision): a name used twice is bound and
    /// planned twice, once per use. Materializing it once is a later choice.
    pub(super) fn resolve_cte_use(
        &self,
        name: &str,
        alias: Option<&TableAlias>,
        depth: usize,
        derived: &mut Vec<DerivedTable>,
    ) -> Result<Option<FromEntry>> {
        let work_columns = {
            let mut state = self.cte.borrow_mut();
            match state.recursive.as_mut() {
                Some(scope) if scope.name == name => {
                    if !scope.in_step {
                        return Err(Error::SqlParse(format!(
                            "binder: the start query of recursive WITH query '{name}' \
                             must not refer to it"
                        )));
                    }
                    // Postgres: the work table is read only by the step
                    // itself; a subquery of the step would see it mid-round.
                    if depth != scope.depth {
                        return Err(Error::SqlParse(format!(
                            "recursive reference to query \"{name}\" must not appear within a subquery"
                        )));
                    }
                    scope.uses += 1;
                    Some(scope.columns.clone())
                }
                _ => None,
            }
        };
        let (plan, mut columns, owner) = match work_columns {
            Some(columns) => (LogicalPlan::WorkTable, columns, name.to_string()),
            None => {
                let found = {
                    let state = self.cte.borrow();
                    let visible = &state.defs[..state.visible];
                    // The last match: a nested WITH's name shadows an
                    // enclosing query's name (they come first).
                    visible
                        .iter()
                        .rposition(|d| d.name == name)
                        .map(|index| (index, visible[index].clone()))
                };
                let Some((index, def)) = found else {
                    // Under WITH RECURSIVE a name declared LATER in the list
                    // is in scope, so it must not fall through to a catalog
                    // table of the same name. (Under a plain WITH it does.)
                    let state = self.cte.borrow();
                    if state.all_names_in_scope && state.defs.iter().any(|d| d.name == name) {
                        return Err(Error::SqlParse(format!(
                            "binder: WITH query '{name}' is used before its definition"
                        )));
                    }
                    return Ok(None);
                };
                if depth + 1 > MAX_DERIVED_DEPTH {
                    return Err(Error::SqlParse(format!(
                        "binder: derived tables nested deeper than {MAX_DERIVED_DEPTH} levels \
                         not supported"
                    )));
                }
                let (plan, columns) = self.bind_cte_body(index, &def, depth + 1)?;
                (plan, columns, def.name)
            }
        };
        let exposed = match alias {
            Some(a) => {
                // The planner finds a leaf by its exposed name, so an alias
                // that is also a catalog table joined in the same FROM would
                // name two leaves (a wrong answer). Refuse the alias.
                if self.catalog.get_table(&a.name.value).is_ok() {
                    return Err(Error::SqlParse(format!(
                        "binder: WITH query '{name}' cannot take the alias '{}': \
                         a table has that name",
                        a.name.value
                    )));
                }
                rename_columns(
                    &mut columns,
                    &alias_column_names(&a.columns)?,
                    &a.name.value,
                )?;
                a.name.value.clone()
            }
            None => owner,
        };
        let schema = Arc::new(Schema {
            name: exposed.clone(),
            table_id: TableId(0),
            columns: columns.clone(),
            primary_key: vec![],
        });
        derived.push(DerivedTable {
            alias: exposed.clone(),
            plan: Box::new(plan),
            schema: columns,
        });
        // The exposed name is the relation's only name, as for a FROM-subquery.
        Ok(Some((exposed, None, schema)))
    }

    /// Bind the body of CTE `index` for one use: against the CTEs declared
    /// before it only, outside any recursive scope of the query using it.
    fn bind_cte_body(
        &self,
        index: usize,
        def: &CteDef,
        depth: usize,
    ) -> Result<(LogicalPlan, Vec<ColumnDef>)> {
        let (saved_visible, saved_scope) = {
            let mut state = self.cte.borrow_mut();
            let saved = (state.visible, state.recursive.take());
            state.visible = index;
            saved
        };
        let result = if def.recursive {
            self.bind_recursive_cte(def, depth)
        } else {
            self.bind_select_query(def.query.clone(), depth, Vec::new())
                .and_then(|bound| {
                    let mut columns = bound.derived_columns()?;
                    rename_columns(&mut columns, &def.columns, &def.name)?;
                    Ok((bound.plan, columns))
                })
        };
        let mut state = self.cte.borrow_mut();
        state.visible = saved_visible;
        state.recursive = saved_scope;
        result
    }

    /// Bind `start UNION ALL step` of a recursive name. The start fixes the
    /// column types; the step reads the name as the work table.
    fn bind_recursive_cte(
        &self,
        def: &CteDef,
        depth: usize,
    ) -> Result<(LogicalPlan, Vec<ColumnDef>)> {
        let name = &def.name;
        let q = &def.query;
        let refuse = |what: &str| {
            Err(Error::SqlParse(format!(
                "binder: recursive WITH query '{name}': {what}"
            )))
        };
        if q.with.is_some() {
            return refuse("a WITH inside its body is not supported");
        }
        if q.order_by.is_some() || q.limit.is_some() || q.offset.is_some() || q.fetch.is_some() {
            return refuse("ORDER BY / LIMIT / OFFSET / FETCH are not supported");
        }
        let SetExpr::SetOperation {
            op: SetOperator::Union,
            set_quantifier,
            left,
            right,
        } = &*q.body
        else {
            return refuse("the body must be `start UNION ALL step`");
        };
        if !matches!(set_quantifier, SetQuantifier::All) {
            return refuse("only UNION ALL is supported, not UNION");
        }
        let (SetExpr::Select(start), SetExpr::Select(step)) = (&**left, &**right) else {
            return refuse("the start and the step must each be a plain SELECT");
        };
        if step.distinct.is_some()
            || step.having.is_some()
            || !matches!(&step.group_by, GroupByExpr::Expressions(g, m) if g.is_empty() && m.is_empty())
        {
            return refuse("the step must not use DISTINCT, GROUP BY or HAVING");
        }
        let part = |select: &sqlparser::ast::Select| Query {
            body: Box::new(SetExpr::Select(Box::new(select.clone()))),
            ..q.clone()
        };

        // Start: the name is forbidden here, and its columns set the types.
        self.set_scope(RecursiveScope {
            name: name.clone(),
            columns: Vec::new(),
            in_step: false,
            uses: 0,
            depth,
        });
        let start = self.bind_select_query(part(start), depth, Vec::new());
        self.cte.borrow_mut().recursive = None;
        let start = start?;
        let mut columns = start.derived_columns()?;
        rename_columns(&mut columns, &def.columns, name)?;
        // A later round can feed a NULL into any column (through an outer
        // join in the step, then from column to column), so every column of
        // a recursive query can be NULL, for the step and for the reader.
        for column in &mut columns {
            column.nullable = true;
        }

        // Step: the name is the work table, read exactly once.
        let mut start = start;
        let step_select: &sqlparser::ast::Select = step;
        let mut step = self.bind_step(def, step_select, &columns, depth)?;
        let mut step_columns = align_step_literals(&mut step, &columns)?;
        // A bare integer literal in the start has no type of its own (it binds
        // at the default width), so a step column of another integer type
        // retargets it; the step is then bound again over the new types.
        if retarget_start_literals(&mut start, &mut columns, &step_columns) {
            step = self.bind_step(def, step_select, &columns, depth)?;
            step_columns = align_step_literals(&mut step, &columns)?;
        }
        check_step_types(&columns, &step_columns, name)?;
        let plan = LogicalPlan::RecursiveUnion {
            start: Box::new(start.plan),
            step: Box::new(step.plan),
        };
        Ok((plan, columns))
    }

    /// Bind the step with the name as a work table of `columns`, and check
    /// the rules that need the bound plan.
    fn bind_step(
        &self,
        def: &CteDef,
        step: &sqlparser::ast::Select,
        columns: &[ColumnDef],
        depth: usize,
    ) -> Result<BoundSelect> {
        self.set_scope(RecursiveScope {
            name: def.name.clone(),
            columns: columns.to_vec(),
            in_step: true,
            uses: 0,
            depth,
        });
        let part = Query {
            body: Box::new(SetExpr::Select(Box::new(step.clone()))),
            ..def.query.clone()
        };
        let bound = self.bind_select_query(part, depth, Vec::new());
        let uses = self.cte.borrow_mut().recursive.take().map_or(0, |s| s.uses);
        let bound = bound?;
        let refuse = |what: String| {
            Err(Error::SqlParse(format!(
                "binder: recursive WITH query '{}': {what}",
                def.name
            )))
        };
        if uses != 1 {
            return refuse(format!(
                "the step must refer to the name exactly once, found {uses} references"
            ));
        }
        if matches!(&bound.plan, LogicalPlan::Select { aggregates, .. } if !aggregates.is_empty()) {
            return refuse("the step must not use aggregates".into());
        }
        Ok(bound)
    }

    fn set_scope(&self, scope: RecursiveScope) {
        self.cte.borrow_mut().recursive = Some(scope);
    }

    /// Bind a view's query (DB-22) as the body of a derived table, in a WITH
    /// state of its own: the using statement's WITH names are not visible
    /// inside the view, and the view's own WITH is allowed.
    pub(super) fn bind_view_body(&self, mut query: Query, depth: usize) -> Result<BoundSelect> {
        let saved = std::mem::take(&mut *self.cte.borrow_mut());
        let result = match query.with.take() {
            Some(with) => self
                .declare_ctes(with)
                .and_then(|()| self.bind_select_query(query, depth, Vec::new())),
            None => self.bind_select_query(query, depth, Vec::new()),
        };
        *self.cte.borrow_mut() = saved;
        result
    }

    /// True if `name` is a WITH name the query being bound can see.
    pub(super) fn is_visible_cte(&self, name: &str) -> bool {
        let state = self.cte.borrow();
        state.defs[..state.visible].iter().any(|d| d.name == name)
    }

    /// True while the step of a recursive name is being bound, where a
    /// subquery in FROM is refused.
    pub(super) fn in_recursive_step(&self) -> bool {
        self.cte
            .borrow()
            .recursive
            .as_ref()
            .is_some_and(|s| s.in_step)
    }

    /// A catalog miss on a name that is a CTE declared at or after the one
    /// being bound is a self-reference: say so instead of "table not found".
    pub(super) fn explain_missing_table(&self, error: Error, name: &str) -> Error {
        let state = self.cte.borrow();
        if matches!(error, Error::TableNotFound { .. })
            && state.defs[state.visible..].iter().any(|d| d.name == name)
        {
            return Error::SqlParse(format!(
                "binder: WITH query '{name}' refers to itself (or to a later WITH query); \
                 a self-reference needs WITH RECURSIVE"
            ));
        }
        error
    }
}

/// Positionally rename every column; the count must match exactly.
fn rename_columns(columns: &mut [ColumnDef], names: &[Ident], owner: &str) -> Result<()> {
    if names.is_empty() {
        return Ok(());
    }
    if names.len() != columns.len() {
        return Err(Error::SqlParse(format!(
            "binder: '{owner}' has a column list of {} names but its query produces {} columns",
            names.len(),
            columns.len()
        )));
    }
    for (column, ident) in columns.iter_mut().zip(names) {
        column.name = ident.value.clone();
    }
    Ok(())
}

/// The step's output columns after aligning a bare integer literal in the
/// step to the start's type when that keeps its value (`SELECT 1` against an
/// INT start), as `align_numeric_literal` does for arithmetic. Types that
/// still differ are left for `check_step_types`.
fn align_step_literals(step: &mut BoundSelect, start: &[ColumnDef]) -> Result<Vec<ColumnDef>> {
    if let LogicalPlan::Select { select_list, .. } = &mut step.plan {
        for (item, want) in select_list.iter_mut().zip(start) {
            if let Expression::Literal(v @ (Value::Int32(_) | Value::Int64(_))) = item {
                if let Some(coerced) = v.coerce_exact(&want.ty) {
                    *v = coerced;
                }
            }
        }
    }
    step.derived_columns()
}

/// Retarget each bare integer literal of the start whose type differs from
/// the step's column to the step's type, when the value survives. Returns
/// whether anything changed.
fn retarget_start_literals(
    start: &mut BoundSelect,
    columns: &mut [ColumnDef],
    step_columns: &[ColumnDef],
) -> bool {
    let LogicalPlan::Select { select_list, .. } = &mut start.plan else {
        return false;
    };
    let mut changed = false;
    for ((item, column), got) in select_list.iter_mut().zip(columns).zip(step_columns) {
        if column.ty == got.ty {
            continue;
        }
        if let Expression::Literal(v @ (Value::Int32(_) | Value::Int64(_))) = item {
            if let Some(coerced) = v.coerce_exact(&got.ty) {
                *v = coerced;
                column.ty = got.ty;
                changed = true;
            }
        }
    }
    changed
}

/// The step must have exactly the start's column count and types.
fn check_step_types(start: &[ColumnDef], step: &[ColumnDef], name: &str) -> Result<()> {
    if step.len() != start.len() {
        return Err(Error::SqlParse(format!(
            "binder: recursive WITH query '{name}': the start has {} columns but the step {}",
            start.len(),
            step.len()
        )));
    }
    for (want, got) in start.iter().zip(step) {
        if got.ty != want.ty {
            return Err(Error::SqlParse(format!(
                "binder: recursive WITH query '{name}': column '{}' has type {:?} in the start \
                 but {:?} in the step",
                want.name, want.ty, got.ty
            )));
        }
    }
    Ok(())
}
