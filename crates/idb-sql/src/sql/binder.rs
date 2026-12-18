//! Binder — sqlparser AST → catalog-resolved `LogicalPlan`.
//!
//! Resolves table & column names against `Catalog<E>`, maps sqlparser data
//! types and literals to our `ColumnType` / `Value`, and rejects shapes we
//! don't yet support with `Error::SqlParse`.
//!
//! Phase 11 surface — what binds:
//!   CREATE TABLE, INSERT VALUES, SELECT, UPDATE, DELETE,
//!   BEGIN / COMMIT / ROLLBACK, EXPLAIN `<stmt>`.
//!
//! Joins, aggregates, ORDER BY, subqueries — deferred to Phase 12/13.
//! Each unsupported variant errors with a descriptive message so the
//! caller learns *which* shape the binder rejected.

use std::cell::{Cell, RefCell};
use std::sync::Arc;

use sqlparser::ast::{
    self, BinaryOperator, ColumnDef as AstColumnDef, ColumnOption, DataType as AstDataType,
    Expr as AstExpr, ObjectName, Query, SetExpr, Statement, TableConstraint, TableFactor,
    UnaryOperator, Value as AstValue, Values,
};

use crate::catalog::constraints::{
    check_type_compat_one, check_value_bounds_one, cut_excess_spaces,
};
use crate::catalog::schema::{
    ALWAYS_IDENTITY_DEFAULT, DEFAULT_EPOCH_NOW, DEFAULT_NOW_MICROS, HIDDEN_ROW_ID,
    NEXT_VALUE_DEFAULT,
};
use crate::catalog::{Catalog, ColumnDef, IndexBackend, Schema, TableId};
use crate::common::{Error, Result};
use crate::sql::ir::cast::{cast_supported, cast_value, type_untyped, Context};
use crate::sql::ir::expr::{expr_contains_correlated, BinaryOp, CompareOp, Expression, Predicate};
use crate::sql::ir::function::{bind_call, unify, FunctionId};
use crate::sql::ir::logical::{
    select_output_schema, AggregateSpec, DerivedTable, JoinKind, LogicalPlan, OrderDir,
    SubqueryPlans,
};
use crate::storage::StorageEngine;
use crate::types::{ColumnType, Decimal, Float8, Value};

/// Maximum nesting depth for derived tables / FROM-subqueries (H4a),
/// enforced at bind time. A bounded limit on bind recursion — a query
/// nesting derived tables deeper than this is rejected loudly rather than
/// risking a stack-deep bind. WHY a bound at all: bind recursion is the only
/// thing that depends on it (no fixed array or slot space is sized by it; the
/// plan and executor trees recurse once per level too). NOTE: it was 4, which
/// the DoomBench frame query wrapped in a string_agg exceeds (five levels),
/// then 16. DB-53: the upstream DOOMbench SQL needs 17 (CREATE VIEW screen)
/// and 18 (the frame query); 20 leaves two levels. Measured smallest stack
/// that parses, binds, plans and runs a chain at 20 under both models
/// (`nesting_stack_probe`; derived tables / scalar subqueries): release
/// 751 / 687 KiB, debug 1582 / 1806 KiB, against the 2 MiB (2048 KiB) of a
/// tokio worker or a test thread. The debug scalar chain is what limits it:
/// 2205 KiB at 20 before `bind_from_list` took the FROM list's temporaries
/// out of `bind_select_core`'s frame (57 KiB per level in debug, now 36).
pub const MAX_DERIVED_DEPTH: usize = 20;

/// Bound SELECT items: `(projection, aggregates, select_list, output_aliases)`.
/// The per-item output `AS` aliases (H4a step 1) ride alongside the three
/// coordinate vectors so a derived table can name its output schema.
type BoundSelectItems = (
    Vec<usize>,
    Vec<AggregateSpec>,
    Vec<Expression>,
    Vec<Option<String>>,
);

mod cte;
mod exists_join;
mod filter_pushdown;
mod insert_select;
mod joined_write;
mod table_function;
mod union_all;
mod view;

/// Bind one SQL statement against the catalog.
pub struct Binder<E: StorageEngine> {
    catalog: Arc<Catalog<E>>,
    /// The WITH names of the statement being bound (empty between statements).
    cte: RefCell<cte::CteState>,
    /// The values of `$1, $2, ...` while `bind_with_params` runs; `None` for a
    /// plain bind, where a placeholder binds as a `Parameter`.
    params: RefCell<Option<Vec<Value>>>,
    /// The views being expanded, innermost last (DB-22): a name already here
    /// is a cycle. At CREATE VIEW it holds the view being made.
    views_expanding: RefCell<Vec<String>>,
    /// `Some` while CREATE VIEW binds its query: the relations it names.
    view_deps: RefCell<Option<Vec<String>>>,
    /// Whether a SELECT's filters are pushed into its derived tables (DB-68).
    /// Always on but for tests, which turn it off to compare the two.
    filter_pushdown: Cell<bool>,
}

/// A scope a statement's expressions resolve against. May span multiple
/// tables (joins). Column references resolve to *tuple-global* indices —
/// each table contributes a contiguous run of columns starting at its
/// `column_offset`.
///
/// Single-table queries have `tables.len() == 1`; column indices then
/// match the schema's column order directly (`column_offset == 0`).
struct Scope {
    tables: Vec<ScopedTable>,
    /// Columns visible from ENCLOSING scopes, for correlation resolution (H4c).
    /// A subquery is bound in a FRESH scope; a reference its own `tables` cannot
    /// resolve is looked up here. A LEVEL-1 hit (the immediate enclosing query)
    /// binds to `Expression::OuterRef`, recording the outer index into
    /// `outer_refs`; a level-≥2 hit is the loud "multi-level correlation"
    /// refusal (TPC-H never needs it); a miss is the plain "column not found".
    /// Empty for every top-level statement (no enclosing scope).
    correlated_columns: Vec<OuterColumn>,
    /// Accumulator: the OUTER tuple-global indices this scope's correlated
    /// references resolved to, in first-reference order (deduped). Interior-
    /// mutable because column resolution runs behind `&Scope`. On completion it
    /// becomes the correlating form's `outer_cols`, and `OuterRef(k)` indexes
    /// position `k` here. Empty unless this scope made a correlated reference.
    outer_refs: RefCell<Vec<usize>>,
}

/// A column visible from an ENCLOSING scope, for correlation resolution (H4c).
/// `outer_index` is its tuple-global index in the IMMEDIATE enclosing scope;
/// it is meaningful only at `level == 1`, the sole correlation level supported
/// (a level-≥2 reference is rejected before the index is read).
#[derive(Clone)]
struct OuterColumn {
    /// The exposed relation name (alias if aliased, else table name) the column
    /// belongs to in its enclosing scope — for qualified `q.col` resolution.
    qualifier: String,
    name: String,
    outer_index: usize,
    ty: ColumnType,
    /// 1 = the immediate enclosing query; 2+ = an outer-outer scope.
    level: usize,
}

/// Statement-level accumulator threaded through predicate/comparison binding
/// so an uncorrelated subquery (scalar, IN, or EXISTS) in a WHERE / HAVING /
/// ON position collects its already-bound inner plan into the right list and
/// yields the matching IR leaf (`SubqueryResult` for scalar, `InSubquery` for
/// IN/EXISTS). `binder` recurses into the inner query; `depth` bounds that
/// recursion alongside `MAX_DERIVED_DEPTH`.
struct SubqueryCtx<'a, E: StorageEngine> {
    binder: &'a Binder<E>,
    depth: usize,
    scalar_subqueries: Vec<LogicalPlan>,
    in_subqueries: Vec<LogicalPlan>,
    /// Correlated subquery templates (H4c) collected from this SELECT's
    /// WHERE / compare positions, indexed by the `subquery` field of the
    /// `CorrelatedExists` / `CorrelatedScalar` that references them. Each still
    /// carries `OuterRef` placeholders for the outer columns it correlates on.
    correlated_subqueries: Vec<LogicalPlan>,
    /// `Some(width)` while the SELECT list binds: a window call there binds
    /// as column `width` of the input row (one past the FROM columns).
    /// `None` elsewhere, where a window call is refused.
    window_column: Option<usize>,
    /// The window of this SELECT's window call: `(partition, order)` in input
    /// coordinates. One window per SELECT (DB-53).
    window: Option<RowNumberWindow>,
}

/// `row_number() OVER (PARTITION BY .. ORDER BY ..)`, bound: the partition
/// columns and the order keys, in input coordinates.
type RowNumberWindow = (Vec<usize>, Vec<(usize, OrderDir)>);

/// NOTE: the upstream SQL numbers the rows of a plain join; a window over
/// groups, or beside subqueries (whose slots would have to be split between
/// the two SELECTs a window makes), is refused.
const WINDOW_BESIDE_GROUPING: &str = "binder: a window function in a SELECT with GROUP BY, \
     aggregates, subqueries or outer references is not supported";

/// The derived table a SELECT with a window call reads (DB-53); the `$`
/// keeps it apart from every name a statement can write unquoted.
const WINDOW_ALIAS: &str = "$window";

impl<'a, E: StorageEngine> SubqueryCtx<'a, E> {
    fn new(binder: &'a Binder<E>, depth: usize) -> Self {
        Self {
            binder,
            depth,
            scalar_subqueries: Vec::new(),
            in_subqueries: Vec::new(),
            correlated_subqueries: Vec::new(),
            window_column: None,
            window: None,
        }
    }

    /// The collected lists, for a DML plan.
    fn into_plans(self) -> SubqueryPlans {
        SubqueryPlans {
            scalar: self.scalar_subqueries,
            in_sets: self.in_subqueries,
            correlated: self.correlated_subqueries,
        }
    }

    /// Subqueries collected so far, of every kind.
    fn slot_count(&self) -> usize {
        self.scalar_subqueries.len() + self.in_subqueries.len() + self.correlated_subqueries.len()
    }
}

struct ScopedTable {
    /// Original catalog table name (used for qualified refs like `t.col`
    /// when no alias is given). For a derived table this is its alias — the
    /// alias IS the relation's name (there is no catalog name).
    table_name: String,
    /// FROM-clause alias, if any. Qualified refs prefer alias over name.
    alias: Option<String>,
    schema: Arc<Schema>,
    /// Start index of this table's columns in the joined tuple.
    column_offset: usize,
}

/// The result of binding a SELECT body: the plan plus the ingredients to
/// type its output as a derived table's schema. Top-level queries use only
/// `plan`; a derived table computes its output columns from `input` +
/// `output_aliases` (so the schema-typing pass — which can error on
/// uninferable aggregate/computed types — runs ONLY for FROM-subqueries,
/// leaving top-level typing where it was: at executor build time).
struct BoundSelect {
    plan: LogicalPlan,
    /// The join-tuple input schema (the FROM relations concatenated) — the
    /// coordinate space `select_output_schema` types the output against.
    input: Schema,
    /// Per-output-column `AS` alias, positionally aligned with the output
    /// columns (`Some` overrides the derived-schema default name; `None`
    /// keeps it). Empty for `SELECT *` (no items to name).
    output_aliases: Vec<Option<String>>,
    /// The OUTER tuple-global column indices this SELECT correlated on (H4c),
    /// in `OuterRef` slot order — the `outer_cols` of the correlating form. EMPTY
    /// when the SELECT is uncorrelated (every subquery and top-level query);
    /// non-empty only when bound as a correlated subquery that referenced its
    /// enclosing scope. The caller (scalar / EXISTS binder) uses non-emptiness to
    /// route the subquery to the correlated IR instead of the uncorrelated H4b IR.
    outer_cols: Vec<usize>,
}

impl BoundSelect {
    /// The output columns this SELECT presents as a derived table: types
    /// from `select_output_schema`, names overridden by any explicit per-item
    /// `AS` alias. The column-list alias (`AS d (a, b)`), when present, is a
    /// further positional override applied by the caller.
    fn derived_columns(&self) -> Result<Vec<ColumnDef>> {
        let LogicalPlan::Select {
            projection,
            aggregates,
            select_list,
            ..
        } = &self.plan
        else {
            unreachable!("bind_select_query always yields LogicalPlan::Select");
        };
        let mut columns = select_output_schema(&self.input, projection, aggregates, select_list)?;
        for (column, alias) in columns.iter_mut().zip(&self.output_aliases) {
            if let Some(name) = alias {
                column.name = name.clone();
            }
        }
        Ok(columns)
    }
}

impl Scope {
    /// Single-table scope. Identical resolution to pre-P13.1 binder.
    fn single(table_name: String, schema: Arc<Schema>) -> Self {
        Self {
            tables: vec![ScopedTable {
                table_name,
                alias: None,
                schema,
                column_offset: 0,
            }],
            correlated_columns: Vec::new(),
            outer_refs: RefCell::new(Vec::new()),
        }
    }

    /// The `correlated_columns` a nested subquery bound inside this scope
    /// inherits (H4c): every column of THIS scope's own tables at LEVEL 1
    /// (correlatable — a reference to one binds to `OuterRef`), plus the columns
    /// this scope itself inherited, at their level + 1 (a reference to one is
    /// multi-level and rejected). The level-1 `outer_index` is the column's
    /// tuple-global position in THIS scope — the coordinate space the outer
    /// query's Filter runs on.
    fn child_correlated_columns(&self) -> Vec<OuterColumn> {
        let mut columns = Vec::new();
        for t in &self.tables {
            let qualifier = t.alias.clone().unwrap_or_else(|| t.table_name.clone());
            for (local, c) in t.schema.columns.iter().enumerate() {
                columns.push(OuterColumn {
                    qualifier: qualifier.clone(),
                    name: c.name.clone(),
                    outer_index: t.column_offset + local,
                    ty: c.ty,
                    level: 1,
                });
            }
        }
        // Inherited columns move one level further out.
        for oc in &self.correlated_columns {
            columns.push(OuterColumn {
                level: oc.level + 1,
                ..oc.clone()
            });
        }
        columns
    }

    /// Record a correlated reference to outer tuple-global index `outer_index`,
    /// returning its positional slot `k` in `outer_refs` (deduped — a column
    /// referenced twice reuses one slot). `OuterRef(k)` will read it.
    fn record_outer_ref(&self, outer_index: usize) -> usize {
        let mut refs = self.outer_refs.borrow_mut();
        if let Some(k) = refs.iter().position(|&i| i == outer_index) {
            k
        } else {
            refs.push(outer_index);
            refs.len() - 1
        }
    }

    /// Append another table to the scope. The new table's
    /// `column_offset` is the sum of all prior tables' column counts.
    ///
    /// Rejects a relation whose *exposed* name (its alias if aliased, else its
    /// name) duplicates one already in this statement's scope. Two relations
    /// sharing an exposed name make every qualified ref resolve to whichever
    /// the resolver hits first — silent wrong results: `SELECT x, y FROM
    /// (SELECT 1 AS x) d, (SELECT 2 AS y) d` returned the second subquery's row
    /// for both columns. SQL requires each FROM item be uniquely named; this is
    /// the one point every relation (catalog table, aliased table, or derived
    /// alias) enters the scope, so enforce it here. Catalog-SHADOWING by a
    /// single derived alias stays legal — that is one relation named `t`, not
    /// two — because it is only ever one push into an otherwise-clear scope.
    ///
    /// NOTE: this also closes a pre-H4a latent bug. Before derived tables, a
    /// duplicate catalog-table alias (`FROM t AS a, u AS a`) was likewise never
    /// rejected — `column_index_qualified` returns the first match, so `a.col`
    /// silently resolved to `t`. The exposed-name check catches that case too;
    /// it was not introduced by H4a but is fixed by the same guard.
    fn push(
        &mut self,
        table_name: String,
        alias: Option<String>,
        schema: Arc<Schema>,
    ) -> Result<()> {
        let exposed = alias.as_deref().unwrap_or(&table_name);
        for existing in &self.tables {
            let existing_exposed = existing.alias.as_deref().unwrap_or(&existing.table_name);
            if existing_exposed == exposed {
                return Err(Error::SqlParse(format!(
                    "binder: relation name '{}' specified more than once in FROM",
                    exposed
                )));
            }
        }
        let column_offset: usize = self.tables.iter().map(|t| t.schema.columns.len()).sum();
        self.tables.push(ScopedTable {
            table_name,
            alias,
            schema,
            column_offset,
        });
        Ok(())
    }
}

impl<E: StorageEngine> Binder<E> {
    pub fn new(catalog: Arc<Catalog<E>>) -> Self {
        Self {
            catalog,
            cte: RefCell::default(),
            params: RefCell::default(),
            views_expanding: RefCell::default(),
            view_deps: RefCell::default(),
            filter_pushdown: Cell::new(true),
        }
    }

    /// Test switch: turn off (or back on) the push of filters into derived
    /// tables (DB-68), so a test can compare the two.
    pub fn set_filter_pushdown(&self, on: bool) {
        self.filter_pushdown.set(on);
    }

    /// Whether the filter push (DB-68) is on. The plan cache key reads it.
    pub fn filter_pushdown(&self) -> bool {
        self.filter_pushdown.get()
    }

    /// Bind `stmt`, whose text is `sql`. CREATE VIEW needs the text: a view is
    /// stored as the text of its query (DB-22).
    pub fn bind_with_source(&self, stmt: Statement, sql: &str) -> Result<LogicalPlan> {
        match stmt {
            Statement::CreateView { .. } => self.bind_create_view(stmt, sql),
            other => self.bind(other),
        }
    }

    /// Bind `stmt` with each `$n` read as the literal `params[n - 1]`: a
    /// prepared statement types exactly like the same statement with its
    /// values written in (DB-01b). A number value keeps its own type (an int8
    /// 10 is a bigint, as a parameter declared bigint), a text value is an
    /// untyped quoted literal, NULL an untyped NULL. Every typing rule of the
    /// binder then runs over the whole statement with the values known.
    pub fn bind_with_params(&self, stmt: Statement, params: &[Value]) -> Result<LogicalPlan> {
        assert!(
            self.params.borrow().is_none(),
            "bind_with_params re-entered"
        );
        *self.params.borrow_mut() = Some(params.to_vec());
        let bound = self.bind(stmt);
        *self.params.borrow_mut() = None;
        bound
    }

    /// The value of placeholder `$n` while `bind_with_params` runs.
    fn param_value(&self, n: usize) -> Option<Result<Value>> {
        let params = self.params.borrow();
        let params = params.as_ref()?;
        Some(params.get(n - 1).cloned().ok_or_else(|| {
            Error::SqlParse(format!(
                "prepared statement: parameter ${n} not bound (only {} provided)",
                params.len()
            ))
        }))
    }

    pub fn bind(&self, stmt: Statement) -> Result<LogicalPlan> {
        match stmt {
            Statement::CreateTable(ct) => self.bind_create_table(ct),
            Statement::CreateIndex(ci) => self.bind_create_index(ci),
            Statement::CreateView { .. } => Err(Error::SqlParse(
                "binder: CREATE VIEW as a prepared statement is not supported".into(),
            )),
            Statement::Drop {
                object_type,
                if_exists,
                names,
                cascade,
                restrict: _, // The Postgres default; accepting it changes nothing.
                purge,
                temporary,
            } => bind_drop(object_type, if_exists, names, cascade, purge, temporary),
            Statement::Truncate {
                table_names,
                partitions,
                table: _, // The optional TABLE keyword.
                only,
                identity,
                cascade,
                on_cluster,
            } => {
                refuse_present(&[
                    (table_names.len() > 1, "TRUNCATE of several tables"),
                    (only, "TRUNCATE ONLY"),
                    // CONTINUE IDENTITY and RESTRICT are the Postgres
                    // defaults and what TRUNCATE does here: no-ops.
                    (
                        matches!(identity, Some(ast::TruncateIdentityOption::Restart)),
                        "TRUNCATE ... RESTART IDENTITY",
                    ),
                    (
                        matches!(cascade, Some(ast::CascadeOption::Cascade)),
                        "TRUNCATE ... CASCADE",
                    ),
                    (on_cluster.is_some(), "ON CLUSTER"),
                ])?;
                let [target] = table_names.as_slice() else {
                    unreachable!("the parser reads at least one table name");
                };
                self.bind_truncate(&target.name, partitions.is_some())
            }
            Statement::Query(q) => self.bind_query(*q),
            Statement::Insert(ins) => self.bind_insert(ins),
            Statement::Update {
                table,
                assignments,
                from,
                selection,
                returning,
                or,
            } => {
                refuse_present(&[
                    (
                        matches!(from, Some(ast::UpdateTableFromKind::BeforeSet(_))),
                        "UPDATE ... FROM ... SET (FROM before SET)",
                    ),
                    (returning.is_some(), "UPDATE ... RETURNING"),
                    (or.is_some(), "UPDATE OR ..."),
                ])?;
                match from {
                    Some(ast::UpdateTableFromKind::AfterSet(from)) => {
                        self.bind_joined_write(table, from, assignments, selection, "UPDATE")
                    }
                    Some(ast::UpdateTableFromKind::BeforeSet(_)) => {
                        unreachable!("refused above")
                    }
                    None => self.bind_update(table, assignments, selection),
                }
            }
            Statement::Delete(del) => self.bind_delete(del),
            Statement::StartTransaction {
                modes,
                // BEGIN vs START TRANSACTION: the same statement.
                begin: _,
                // The optional TRANSACTION / WORK keyword.
                transaction: _,
                modifier,
                statements,
                exception_statements,
                has_end_keyword,
            } => {
                refuse_present(&[
                    (
                        !modes.is_empty(),
                        "a transaction mode (isolation level, READ ONLY/WRITE)",
                    ),
                    (
                        modifier.is_some(),
                        "a transaction modifier (DEFERRED/IMMEDIATE/EXCLUSIVE)",
                    ),
                    (
                        !statements.is_empty() || exception_statements.is_some() || has_end_keyword,
                        "a BEGIN ... END block",
                    ),
                ])?;
                Ok(LogicalPlan::BeginTxn)
            }
            Statement::Commit {
                chain,
                // `END` is Postgres' spelling of COMMIT.
                end: _,
                modifier,
            } => {
                refuse_present(&[
                    (chain, "COMMIT AND CHAIN"),
                    (modifier.is_some(), "END TRY / END CATCH"),
                ])?;
                Ok(LogicalPlan::CommitTxn)
            }
            Statement::Rollback { chain, savepoint } => {
                refuse_present(&[
                    (chain, "ROLLBACK AND CHAIN"),
                    (savepoint.is_some(), "ROLLBACK TO SAVEPOINT"),
                ])?;
                Ok(LogicalPlan::AbortTxn)
            }
            Statement::Explain {
                // EXPLAIN, DESCRIBE and DESC are the same statement here.
                describe_alias: _,
                analyze,
                verbose,
                query_plan,
                estimate,
                statement,
                format,
                options,
            } => {
                refuse_present(&[
                    (analyze, "EXPLAIN ANALYZE"),
                    (verbose, "EXPLAIN VERBOSE"),
                    (format.is_some(), "EXPLAIN FORMAT"),
                    (query_plan, "EXPLAIN QUERY PLAN"),
                    (estimate, "EXPLAIN ESTIMATE"),
                    (options.is_some(), "EXPLAIN options in parentheses"),
                ])?;
                let inner = self.bind(*statement)?;
                Ok(LogicalPlan::Explain(Box::new(inner)))
            }
            Statement::Analyze {
                table_name,
                // Accepted on purpose: Phase 14 always does a full table scan
                // over all columns, which satisfies every one of these
                // options (only the amount of statistics work differs).
                partitions: _,
                for_columns: _,
                columns: _,
                cache_metadata: _,
                noscan: _,
                compute_statistics: _,
                has_table_keyword: _,
            } => {
                let name = object_name_to_string(&table_name);
                // Validate the table exists at bind time so the SQL surface
                // returns a clean error rather than dispatching an executor
                // that immediately fails.
                self.catalog.get_table(&name)?;
                Ok(LogicalPlan::Analyze { table: name })
            }
            other => Err(Error::SqlParse(format!(
                "binder: unsupported statement: {}",
                other
            ))),
        }
    }

    // -----------------------------------------------------------------------
    // CREATE TABLE
    // -----------------------------------------------------------------------

    /// `CREATE [UNIQUE] INDEX name ON table [USING btree|lsm] (col, …)`.
    /// Options we don't implement (CONCURRENTLY, IF NOT EXISTS, INCLUDE,
    /// partial WHERE, per-column DESC / NULLS ordering) are rejected
    /// loudly — silently ignoring index options would corrupt the user's
    /// expectations about what the index provides.
    fn bind_create_index(&self, ci: ast::CreateIndex) -> Result<LogicalPlan> {
        // Exhaustive: a field sqlparser adds later must be handled here.
        let ast::CreateIndex {
            name,
            table_name,
            using,
            columns: index_columns,
            unique,
            concurrently,
            if_not_exists,
            include,
            nulls_distinct,
            with,
            predicate,
        } = ci;
        let name = match &name {
            Some(n) => object_name_to_string(n),
            None => {
                return Err(Error::SqlParse(
                    "CREATE INDEX requires an index name".into(),
                ))
            }
        };
        if concurrently || if_not_exists || !include.is_empty() {
            return Err(Error::SqlParse(
                "unsupported CREATE INDEX option (CONCURRENTLY / IF NOT EXISTS / INCLUDE)".into(),
            ));
        }
        if nulls_distinct.is_some() || predicate.is_some() {
            return Err(Error::SqlParse(
                "unsupported CREATE INDEX option (NULLS DISTINCT / partial WHERE)".into(),
            ));
        }
        refuse_present(&[(
            !with.is_empty(),
            "CREATE INDEX ... WITH (storage parameters)",
        )])?;
        let backend = match &using {
            None => IndexBackend::BTree,
            Some(id) => match id.value.to_ascii_lowercase().as_str() {
                "btree" => IndexBackend::BTree,
                "lsm" => IndexBackend::Lsm,
                other => {
                    return Err(Error::SqlParse(format!(
                        "unknown index backend `{other}`; expected btree or lsm"
                    )))
                }
            },
        };

        let table = object_name_to_string(&table_name);
        self.refuse_view_target(&table, "CREATE INDEX")?;
        let schema = self.catalog.get_table(&table)?;
        let mut columns = Vec::with_capacity(index_columns.len());
        for obe in &index_columns {
            if obe.options.asc == Some(false)
                || obe.options.nulls_first.is_some()
                || obe.with_fill.is_some()
            {
                return Err(Error::SqlParse(
                    "index columns support neither DESC nor NULLS ordering".into(),
                ));
            }
            let AstExpr::Identifier(ident) = &obe.expr else {
                return Err(Error::SqlParse(
                    "index columns must be plain column names".into(),
                ));
            };
            let idx = schema
                .columns
                .iter()
                .position(|c| c.name == ident.value)
                .ok_or_else(|| {
                    Error::SqlParse(format!(
                        "unknown column `{}` in CREATE INDEX on `{table}`",
                        ident.value
                    ))
                })?;
            refuse_numeric_key(&schema.columns[idx])?;
            columns.push(idx);
        }
        if columns.is_empty() {
            return Err(Error::SqlParse(
                "CREATE INDEX requires at least one column".into(),
            ));
        }

        Ok(LogicalPlan::CreateIndex {
            name,
            table,
            columns,
            unique,
            backend,
        })
    }

    fn bind_create_table(&self, ct: ast::CreateTable) -> Result<LogicalPlan> {
        refuse_unread_create_table_clauses(&ct)?;
        let name = object_name_to_string(&ct.name);
        refuse_empty_name(&name)?;
        let mut columns: Vec<ColumnDef> = Vec::with_capacity(ct.columns.len());
        let mut inline_pk: Option<Vec<usize>> = None;

        for (idx, col) in ct.columns.iter().enumerate() {
            let coldef = self.bind_column_def(col)?;
            if coldef.is_hidden() {
                return Err(Error::SqlParse(format!(
                    "binder: column name '{HIDDEN_ROW_ID}' is reserved"
                )));
            }
            if columns.iter().any(|seen| seen.name == coldef.name) {
                return Err(Error::SqlParse(format!(
                    "binder: column '{}' specified more than once",
                    coldef.name
                )));
            }
            // Detect inline `PRIMARY KEY` column option.
            let inline_pk_options = col
                .options
                .iter()
                .filter(|opt| {
                    matches!(
                        opt.option,
                        ColumnOption::Unique {
                            is_primary: true,
                            ..
                        }
                    )
                })
                .count();
            if inline_pk_options > 0 {
                // `a INT PRIMARY KEY PRIMARY KEY` is a second key too.
                if inline_pk.is_some() || inline_pk_options > 1 {
                    return Err(multiple_primary_keys());
                }
                inline_pk = Some(vec![idx]);
            }
            columns.push(coldef);
        }

        // Table-level PRIMARY KEY (...) constraint.
        let mut table_pk: Option<Vec<usize>> = None;
        for c in &ct.constraints {
            if let TableConstraint::PrimaryKey {
                columns: pk_cols, ..
            } = c
            {
                if table_pk.is_some() {
                    return Err(multiple_primary_keys());
                }
                let mut indices = Vec::with_capacity(pk_cols.len());
                for name in pk_cols {
                    let pos = columns
                        .iter()
                        .position(|cd| cd.name == name.value)
                        .ok_or_else(|| {
                            Error::SqlParse(format!(
                                "PRIMARY KEY references unknown column '{}'",
                                name.value
                            ))
                        })?;
                    if indices.contains(&pos) {
                        return Err(Error::SqlParse(format!(
                            "binder: column '{}' appears twice in primary key constraint",
                            name.value
                        )));
                    }
                    indices.push(pos);
                }
                table_pk = Some(indices);
            }
        }

        let primary_key = match (inline_pk, table_pk) {
            (Some(_), Some(_)) => return Err(multiple_primary_keys()),
            (Some(pk), None) | (None, Some(pk)) => pk,
            // No PRIMARY KEY: rows are keyed by a hidden row number (owner
            // decision DB-07). Duplicate rows stay allowed.
            (None, None) => {
                columns.push(ColumnDef {
                    name: HIDDEN_ROW_ID.to_string(),
                    ty: ColumnType::Int64,
                    nullable: false,
                    default: Some(Value::Int64(NEXT_VALUE_DEFAULT)),
                });
                vec![columns.len() - 1]
            }
        };

        // Force PK columns non-nullable. Inline PK already handled this in
        // `bind_column_def`; table-level `PRIMARY KEY (col)` doesn't touch
        // the column's options, so we patch here. Catalog rejects nullable
        // PK columns at create_table.
        for &i in &primary_key {
            refuse_numeric_key(&columns[i])?;
            columns[i].nullable = false;
        }
        check_defaults_fit(&name, &mut columns, &primary_key)?;

        // Column UNIQUE becomes a unique index named as Postgres names it. A
        // primary key column already is unique, and Postgres creates one index
        // however often UNIQUE is written.
        let indexes: Vec<LogicalPlan> = ct
            .columns
            .iter()
            .enumerate()
            .filter(|(idx, col)| {
                !primary_key.contains(idx)
                    && col.options.iter().any(|o| {
                        matches!(
                            o.option,
                            ColumnOption::Unique {
                                is_primary: false,
                                ..
                            }
                        )
                    })
            })
            .map(|(idx, col)| LogicalPlan::CreateIndex {
                name: format!("{name}_{}_key", col.name.value),
                table: name.clone(),
                columns: vec![idx],
                unique: true,
                backend: IndexBackend::BTree,
            })
            .collect();

        let create = LogicalPlan::CreateTable {
            name,
            columns,
            primary_key,
            if_not_exists: ct.if_not_exists,
        };
        if indexes.is_empty() {
            return Ok(create);
        }
        Ok(LogicalPlan::CreateTableWithIndexes {
            table: Box::new(create),
            indexes,
        })
    }

    fn bind_column_def(&self, c: &AstColumnDef) -> Result<ColumnDef> {
        refuse_unread_column_options(c)?;
        let serial = serial_width(&c.data_type);
        let ty = match serial {
            Some(4) => ColumnType::Int32,
            Some(_) => ColumnType::Int64,
            None => map_data_type(&c.data_type)?,
        };
        // SERIAL and GENERATED ... AS IDENTITY: the counter's next value is the
        // default; the column is NOT NULL. `ALWAYS` also refuses given values.
        let mut counter = serial.map(|_| NEXT_VALUE_DEFAULT);
        for option in &c.options {
            if let ColumnOption::Generated { generated_as, .. } = &option.option {
                if !matches!(ty, ColumnType::Int32 | ColumnType::Int64) || counter.is_some() {
                    return Err(Error::SqlParse(format!(
                        "binder: column '{}' cannot be an identity column here (needs INT or BIGINT, once)",
                        c.name.value
                    )));
                }
                counter = Some(if matches!(generated_as, ast::GeneratedAs::Always) {
                    ALWAYS_IDENTITY_DEFAULT
                } else {
                    NEXT_VALUE_DEFAULT
                });
            }
        }
        // ANSI SQL: inline PRIMARY KEY implies NOT NULL. Our catalog
        // enforces non-nullable PK columns, so collapse both cases here.
        let nullable = counter.is_none()
            && !c.options.iter().any(|o| {
                matches!(
                    o.option,
                    ColumnOption::NotNull
                        | ColumnOption::Unique {
                            is_primary: true,
                            ..
                        }
                )
            });
        let mut defaults = c.options.iter().filter_map(|o| match &o.option {
            ColumnOption::Default(expr) => Some(expr),
            _ => None,
        });
        let default = match (defaults.next(), defaults.next()) {
            (Some(_), _) if counter.is_some() => {
                return Err(Error::SqlParse(format!(
                    "binder: both default and identity specified for column '{}'",
                    c.name.value
                )))
            }
            (None, _) => counter.map(Value::Int64),
            (Some(expr), None) if is_now_call(expr) => {
                if ty != ColumnType::Timestamp {
                    return Err(Error::SqlParse(format!(
                        "binder: DEFAULT now() needs a TIMESTAMP column, '{}' is {ty:?}",
                        c.name.value
                    )));
                }
                Some(Value::Timestamp(DEFAULT_NOW_MICROS))
            }
            (Some(expr), None) if is_epoch_now_int(expr) => {
                if ty != ColumnType::Int32 {
                    return Err(Error::SqlParse(format!(
                        "binder: DEFAULT EXTRACT(EPOCH FROM now())::int needs an INT column, '{}' is {ty:?}",
                        c.name.value
                    )));
                }
                Some(Value::Timestamp(DEFAULT_EPOCH_NOW))
            }
            (Some(expr), None) => Some(literal_from_expr(expr.clone(), &ty)?),
            (Some(_), Some(_)) => {
                return Err(Error::SqlParse(format!(
                    "binder: multiple default values specified for column '{}'",
                    c.name.value
                )))
            }
        };
        for option in &c.options {
            if let ColumnOption::ForeignKey {
                foreign_table,
                referred_columns,
                ..
            } = &option.option
            {
                self.check_reference(foreign_table, referred_columns)?;
            }
        }
        Ok(ColumnDef {
            name: c.name.value.clone(),
            ty,
            nullable,
            default,
        })
    }

    /// `REFERENCES table [(column)]`: the table and the column must exist.
    // NOTE (owner decision 2026-12-15): REFERENCES is accepted and not enforced;
    // DOOMbench never violates one. Nothing is stored.
    fn check_reference(&self, foreign_table: &ObjectName, referred: &[ast::Ident]) -> Result<()> {
        let schema = self
            .catalog
            .get_table(&object_name_to_string(foreign_table))?;
        match referred.first() {
            Some(column) if !schema.columns.iter().any(|c| c.name == column.value) => {
                Err(Error::SqlParse(format!(
                    "binder: column '{}' referenced in REFERENCES does not exist in table '{}'",
                    column.value, schema.name
                )))
            }
            _ => Ok(()),
        }
    }

    // -----------------------------------------------------------------------
    // SELECT (Query)
    // -----------------------------------------------------------------------

    fn bind_query(&self, q: Query) -> Result<LogicalPlan> {
        let mut plan = if q.with.is_some() {
            self.bind_with_query(q)?
        } else {
            // Top-level: bind at depth 0 and keep only the plan. The derived-table
            // schema ingredients (`input` / `output_aliases`) are discarded, so a
            // top-level query never runs the output-typing pass — its type errors
            // stay at executor build time, exactly as before.
            self.bind_select_query(q, 0, Vec::new())?.plan
        };
        // DB-68: once the whole statement is bound, every planner and both
        // execution models see the same plan with its filters pushed down.
        if self.filter_pushdown.get() {
            filter_pushdown::push_filters(&mut plan, &self.catalog)?;
        }
        Ok(plan)
    }

    /// Bind a SELECT body, returning the plan plus what a derived table needs
    /// to type its output schema. `depth` is the FROM-subquery / subquery
    /// nesting level (0 = top level); each derived table or subquery recurses
    /// at `depth + 1`, bounded by `MAX_DERIVED_DEPTH`. `correlated_columns` are
    /// the columns resolvable in ENCLOSING scopes — non-empty only when this is
    /// a subquery; a reference to a level-1 one binds to `OuterRef` (H4c), a
    /// level-≥2 one is the multi-level refusal.
    fn bind_select_query(
        &self,
        q: Query,
        depth: usize,
        correlated_columns: Vec<OuterColumn>,
    ) -> Result<BoundSelect> {
        // A top-level WITH was taken off by `bind_with_query`, so one seen
        // here sits inside a subquery, a derived table or a WITH query.
        if q.with.is_some() {
            return self.bind_nested_with(q, depth, correlated_columns);
        }
        // Forms the plan IR cannot carry are refused before anything is
        // dropped: a silently ignored OFFSET or NULLS clause is a wrong answer.
        if q.offset.is_some() {
            return Err(Error::SqlParse("binder: OFFSET not supported".into()));
        }
        refuse_unread_clauses(&q)?;
        for obe in q.order_by.iter().flat_map(order_keys) {
            // The engine sorts NULLs last under ASC and first under DESC
            // (Postgres's defaults), so only that spelling is accepted.
            if obe
                .options
                .nulls_first
                .is_some_and(|nf| nf != (obe.options.asc == Some(false)))
            {
                return Err(Error::SqlParse(
                    "binder: ORDER BY NULLS FIRST/LAST other than the default for the direction \
                     is not supported"
                        .into(),
                ));
            }
        }
        if matches!(*q.body, SetExpr::SetOperation { .. }) {
            return self.bind_union_query(q, depth, correlated_columns);
        }
        self.bind_select_core(q, depth, correlated_columns, true)
    }

    /// The body of `bind_select_query`. `reshape` is true for a query as
    /// written and false for the output of `reshape_query`, which is already
    /// in the normal form the code below binds (so reshaping runs once).
    fn bind_select_core(
        &self,
        q: Query,
        depth: usize,
        correlated_columns: Vec<OuterColumn>,
        reshape: bool,
    ) -> Result<BoundSelect> {
        let original = reshape.then(|| (q.clone(), correlated_columns.clone()));
        let limit = bind_limit(q.limit)?;

        let select = match *q.body {
            SetExpr::Select(s) => s,
            other => {
                return Err(Error::SqlParse(format!(
                    "binder: only SELECT supported, got {:?}",
                    other
                )))
            }
        };

        // FROM clause. Two forms produce multi-table queries:
        //   - Implicit cross join: `FROM a, b, c` → from.len() > 1, joins empty.
        //   - Explicit join: `FROM a JOIN b ON …` → from.len() == 1, joins
        //     attached to that entry.
        // We support both, plus mixtures (`FROM a, b JOIN c ON …`).
        //
        // Build a scope incrementally + a parallel `JoinClause` list. The
        // first table becomes `LogicalPlan::Select::table`; the rest become
        // entries in `joins`.
        let mut scope = Scope {
            tables: Vec::new(),
            correlated_columns,
            outer_refs: RefCell::new(Vec::new()),
        };
        // The FROM items as the plan names them: the first relation, then one
        // join clause per later item. A table function (DB-45) folds the items
        // before it into one relation, so this can be shorter than the scope.
        let mut items = table_function::FromItems {
            head: None,
            joins: Vec::new(),
        };
        // ON predicates of table-function joins, added to WHERE (inner joins).
        let mut function_filters: Vec<AstExpr> = Vec::new();
        // Subquery accumulator for this SELECT's WHERE / HAVING / ON positions.
        let mut ctx = SubqueryCtx::new(self, depth);
        // FROM-subqueries collected as we resolve the FROM factors (H4a).
        let mut derived: Vec<DerivedTable> = Vec::new();

        self.bind_from_list(
            select.from,
            depth,
            &mut scope,
            &mut items,
            &mut function_filters,
            &mut ctx,
            &mut derived,
        )?;

        // Expression keys, aliases, positions and DISTINCT are rewritten into
        // a normal form (plain-column keys, direct sort keys) over a derived
        // table, then bound again without reshaping.
        if let Some((original, outer_columns)) = original {
            if let Some(expanded) = expand_wildcards(&scope, &original)? {
                return self.bind_select_core(expanded, depth, outer_columns, true);
            }
            if let Some(rewritten) = distinct_over_grouped(&original)? {
                return self.bind_select_core(rewritten, depth, outer_columns, true);
            }
            if let Some(rewritten) = distinct_on_over_row_number(&scope, &original)? {
                return self.bind_select_core(rewritten, depth, outer_columns, true);
            }
            if let Some(reshaped) = reshape_query(&scope, &original)? {
                return self.bind_select_core(reshaped, depth, outer_columns, false);
            }
        }

        // Silently dropping a clause returns confidently wrong rows — a
        // DISTINCT that reshaping did not lower must reject loudly.
        if select.distinct.is_some() {
            return Err(Error::SqlParse(
                "binder: SELECT DISTINCT not supported".into(),
            ));
        }

        // The first scoped table becomes the LogicalPlan's `table`. A SELECT
        // with no FROM has no table: the empty name is the contract the
        // planners read as "one row, no columns".
        let table_name = items.head.take().unwrap_or_default();

        // Bind each join's ON predicate against the scope built up to
        // that join's position. Easiest: bind against the *final* scope
        // — predicates over earlier tables still work, and over later
        // tables that haven't been joined yet would be a forward
        // reference (unusual, the binder rejects via column-not-found).
        let mut joins: Vec<crate::sql::ir::logical::JoinClause> =
            Vec::with_capacity(items.joins.len());
        for (right_table, right_alias, on_expr, kind) in items.joins {
            let on = match on_expr {
                Some(e) => Some(bind_predicate(&scope, e, &mut ctx)?),
                None => None,
            };
            joins.push(crate::sql::ir::logical::JoinClause {
                right_table,
                right_alias,
                on,
                kind,
            });
        }

        // GROUP BY clause → input-space plain columns. H1 scope:
        // expressions and Snowflake-style ALL reject loudly. Parsed BEFORE
        // the SELECT items because whether the query is aggregated (which
        // fixes each item's coordinate space) depends on the GROUP BY
        // clause as well as on aggregate calls in the list.
        let group_cols: Vec<usize> = match &select.group_by {
            ast::GroupByExpr::Expressions(exprs, modifiers) => {
                if !modifiers.is_empty() {
                    return Err(Error::SqlParse(
                        "binder: GROUP BY modifiers (ROLLUP/CUBE/…) not supported".into(),
                    ));
                }
                exprs
                    .iter()
                    .map(|e| resolve_column_expr(&scope, e))
                    .collect::<Result<Vec<_>>>()?
            }
            ast::GroupByExpr::All(_) => {
                return Err(Error::SqlParse("binder: GROUP BY ALL not supported".into()))
            }
        };

        // Projection + aggregates + display list + captured output-column
        // aliases. Empty projection/aggregates = SELECT *; empty select_list =
        // identity display (the zero-churn invariant — see LogicalPlan::Select).
        // `output_aliases` (H4a step 1) names the derived-table schema when
        // this SELECT is a FROM-subquery; it is positionally aligned with the
        // output columns and ignored for top-level queries.
        // A window call binds as one more input column (DB-53). While the
        // items bind, that column is in scope as a relation of its own, so
        // the expressions around the call see its type; its `$` names cannot
        // be written unquoted.
        let windowed = select.projection.iter().any(has_over_keyword);
        if windowed {
            ctx.window_column = Some(scope_column_types(&scope).len());
            let number = Schema {
                name: WINDOW_ALIAS.into(),
                table_id: TableId(0),
                columns: vec![row_number_column()],
                primary_key: vec![],
            };
            scope.push(WINDOW_ALIAS.into(), None, Arc::new(number))?;
        }
        let items = bind_select_items(&scope, &select.projection, &group_cols, &mut ctx);
        if windowed {
            scope.tables.pop();
            ctx.window_column = None;
        }
        let (projection, mut aggregates, mut select_list, output_aliases) = items?;

        // A query is aggregated iff it groups OR the SELECT list already
        // contains an aggregate. HAVING / ORDER BY may reference an aggregate
        // that is NOT in the SELECT list (Q18's `HAVING SUM(l_quantity) > n`
        // over a subquery projecting only `l_orderkey`); those aggregates are
        // COMPUTED (appended below) and PROJECTED OUT of the display. Remember
        // how many aggregates are display aggregates so the trailing
        // computed-only ones can be dropped.
        let is_aggregated = !group_cols.is_empty() || !aggregates.is_empty();
        let display_agg_count = aggregates.len();

        // Grouping rules. The IR carries group keys IN `projection`
        // (LogicalPlan::Select's contract), so the GROUP BY clause and the
        // projected plain columns must name the same set — each direction
        // violated gets its own blame. The "GROUP BY needs an aggregate"
        // check is deferred until after HAVING/ORDER BY (either may supply the
        // sole aggregate).
        if group_cols.is_empty() {
            if !projection.is_empty() && !aggregates.is_empty() {
                return Err(Error::SqlParse(
                    "binder: mixed column-and-aggregate projection requires GROUP BY".into(),
                ));
            }
        } else {
            for &p in &projection {
                if !group_cols.contains(&p) {
                    return Err(Error::SqlParse(format!(
                        "binder: column '{}' must appear in GROUP BY",
                        column_name_at(&scope, p)
                    )));
                }
            }
        }

        // WHERE clause, with the ON predicates of table-function joins.
        let selection = function_filters
            .into_iter()
            .fold(select.selection, |acc, on| match acc {
                None => Some(on),
                Some(w) => Some(AstExpr::BinaryOp {
                    left: Box::new(w),
                    op: BinaryOperator::And,
                    right: Box::new(on),
                }),
            });
        let filter = match selection {
            Some(e) => Some(bind_predicate(&scope, e, &mut ctx)?),
            None => None,
        };

        // HAVING filters the aggregate output row — legal only for an
        // aggregated query (GROUP BY or a whole-table aggregate). A HAVING
        // aggregate absent from the SELECT list is appended to `aggregates`
        // (computed, then projected out).
        let having = match select.having {
            Some(e) => {
                if !is_aggregated {
                    return Err(Error::SqlParse(
                        "binder: HAVING requires an aggregate in the SELECT list".into(),
                    ));
                }
                Some(bind_having_predicate(
                    &scope,
                    e,
                    &projection,
                    &mut aggregates,
                    &mut ctx,
                )?)
            }
            None => None,
        };

        // P13.6: ORDER BY. sqlparser exposes `Option<OrderBy>` on Query;
        // each `OrderByExpr` has the expression + an optional ASC/DESC
        // flag (None defaults to ASC). Coordinate rule: without
        // aggregates, keys are input-space columns; with aggregates the
        // Sort runs above the HashAggregate, so keys resolve into its
        // output row (group key position, or SELECT-list aggregate).
        let order_by = match q.order_by {
            Some(ob) => {
                let keys_given = order_keys(&ob);
                let mut keys: Vec<(usize, OrderDir)> = Vec::with_capacity(keys_given.len());
                for obe in keys_given {
                    let col = if !is_aggregated {
                        resolve_column_expr(&scope, &obe.expr)?
                    } else {
                        resolve_aggregate_output_column(
                            &scope,
                            &obe.expr,
                            &projection,
                            &mut aggregates,
                            self,
                        )?
                    };
                    let dir = match obe.options.asc {
                        Some(false) => OrderDir::Desc,
                        _ => OrderDir::Asc, // None defaults to ASC per SQL spec
                    };
                    keys.push((col, dir));
                }
                keys
            }
            None => Vec::new(),
        };

        // Deferred grouping check: a GROUP BY that has produced no aggregate
        // anywhere (SELECT list, HAVING, or ORDER BY) is meaningless.
        // A group-only query (also how DISTINCT lowers) computes a hidden
        // COUNT(*) that the display below projects out, so the aggregate
        // operator stays the single grouping mechanism.
        if !group_cols.is_empty() && aggregates.is_empty() {
            aggregates.push(AggregateSpec::CountStar);
        }

        // If HAVING / ORDER BY appended aggregates the SELECT list does not
        // display, make the display explicit so those trailing aggregates are
        // projected out. An already-explicit `select_list` references only
        // display positions (which are unchanged), so leave it alone.
        if is_aggregated && aggregates.len() > display_agg_count && select_list.is_empty() {
            select_list = (0..projection.len() + display_agg_count)
                .map(Expression::Column)
                .collect();
        }

        // The join-tuple input schema: every scoped relation's columns
        // concatenated in tuple-global order. This is the coordinate space the
        // output columns are typed against when this SELECT is a derived table.
        //
        // Join-kind-aware nullability: a LEFT OUTER join pads its right side
        // with NULLs for outer rows that found no match, so those columns are
        // nullable in the joined tuple regardless of their base declaration.
        // This mirrors the executor's `concat_schemas`, which ORs a
        // `right_nullable` flag into each right column of an outer join; the
        // derived schema must agree, or an outer-join-padded column would be
        // reported `nullable: false` through the derived table while the
        // runtime can hand back NULLs there. `scope.tables[0]` is the left
        // relation (never padded); each later `scope.tables[i]` pairs with
        // `joins[i - 1]` in textual order (every push past the first appended
        // exactly one join clause above).
        // A table function folds the relations before it into the first one
        // (none of them NULL-padded), so the last `joins.len()` relations pair
        // with the join clauses.
        assert!(
            joins.len() < scope.tables.len() || scope.tables.is_empty(),
            "each join clause pairs with a scoped relation past the first"
        );
        let first_joined = scope.tables.len() - joins.len();
        let mut input_columns: Vec<ColumnDef> =
            Vec::with_capacity(scope.tables.iter().map(|t| t.schema.columns.len()).sum());
        for (i, scoped) in scope.tables.iter().enumerate() {
            let right_nullable =
                i >= first_joined && joins[i - first_joined].kind == JoinKind::LeftOuter;
            for col in &scoped.schema.columns {
                input_columns.push(ColumnDef {
                    nullable: col.nullable || right_nullable,
                    ..col.clone()
                });
            }
        }
        // A window call reads column `input_columns.len()`: its number.
        let window = ctx.window.take();
        if window.is_some() {
            if !aggregates.is_empty()
                || ctx.slot_count() > 0
                || !scope.outer_refs.borrow().is_empty()
            {
                return Err(Error::SqlParse(WINDOW_BESIDE_GROUPING.into()));
            }
            input_columns.push(row_number_column());
        }
        let input = Schema {
            name: "derived-input".into(),
            table_id: TableId(0),
            columns: input_columns,
            primary_key: vec![],
        };

        // DB-60: a correlated `[NOT] EXISTS` on equality keys becomes a semi
        // or anti join, after every FROM item (`input` is already typed).
        let (mut filter, mut having) = (filter, having);
        exists_join::exists_as_joins(
            exists_join::SelectParts {
                joins: &mut joins,
                filter: &mut filter,
                having: &mut having,
                select_list: &mut select_list,
                aggregates: &mut aggregates,
                correlated: &mut ctx.correlated_subqueries,
                derived: &derived,
                input_types: &input.column_types(),
            },
            &self.catalog,
        )?;

        let plan = LogicalPlan::Select {
            table: table_name,
            joins,
            derived,
            scalar_subqueries: ctx.scalar_subqueries,
            in_subqueries: ctx.in_subqueries,
            correlated_subqueries: ctx.correlated_subqueries,
            projection,
            aggregates,
            select_list,
            filter,
            order_by,
            having,
            limit,
        };
        let plan = match window {
            Some((partition, order)) => {
                select_over_row_number(plan, partition, order, input.columns.clone())
            }
            None => plan,
        };
        // The correlated references THIS SELECT made to its enclosing scope, in
        // `OuterRef` slot order — empty unless it was a correlated subquery.
        let outer_cols = scope.outer_refs.into_inner();
        Ok(BoundSelect {
            plan,
            input,
            output_aliases,
            outer_cols,
        })
    }

    /// The FROM list of `bind_select_core`: each item into `scope`, `items`
    /// and `derived`. A function of its own (never inlined) so that its
    /// temporaries are not in the frame of `bind_select_core`, which every
    /// nesting level of a query holds on the stack (DB-53: in a debug build
    /// that frame bounds how deep a query can nest on a 2 MiB thread).
    // CLIPPY-ALLOW(too_many_arguments): the pieces `bind_select_core` builds
    // up and reads after the FROM list.
    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    fn bind_from_list(
        &self,
        from: Vec<ast::TableWithJoins>,
        depth: usize,
        scope: &mut Scope,
        items: &mut table_function::FromItems,
        function_filters: &mut Vec<AstExpr>,
        ctx: &mut SubqueryCtx<E>,
        derived: &mut Vec<DerivedTable>,
    ) -> Result<()> {
        for twj in from {
            if table_function::is_table_function(&twj.relation) {
                let on =
                    self.bind_table_function(twj.relation, None, scope, items, derived, ctx)?;
                assert!(on.is_none(), "a comma-joined function has no ON");
            } else {
                // The "head" relation of this TableWithJoins — a catalog table
                // or a derived table (FROM-subquery).
                let (head_name, head_alias, head_schema) =
                    self.resolve_from_factor(twj.relation, depth, derived)?;
                scope.push(head_name.clone(), head_alias.clone(), head_schema)?;
                if items.head.is_none() {
                    items.head = Some(head_name);
                } else {
                    // Implicit cross join with the running scope.
                    items
                        .joins
                        .push((head_name, head_alias, None, JoinKind::Inner));
                }
            }

            // Explicit joins attached to this entry.
            for j in twj.joins {
                if table_function::is_table_function(&j.relation) {
                    let on = function_join_on(j.join_operator)?;
                    if let Some(filter) =
                        self.bind_table_function(j.relation, on, scope, items, derived, ctx)?
                    {
                        function_filters.push(filter);
                    }
                    continue;
                }
                let derived_before = derived.len();
                let (right_name, right_alias, right_schema) =
                    self.resolve_from_factor(j.relation, depth, derived)?;
                let right_is_work_table = derived.len() > derived_before
                    && matches!(derived.last(), Some(d) if matches!(*d.plan, LogicalPlan::WorkTable));
                // The ON predicate (when present) must bind against a scope
                // that already includes the right side, so push first.
                scope.push(right_name.clone(), right_alias.clone(), right_schema)?;

                // R1 (H3b): a LEFT OUTER join's ON filters the *match*, so it
                // must carry an ON — an outer join without one can never leave
                // a row unmatched and is meaningless; reject it loudly. RIGHT
                // and FULL OUTER are named rejections (unsupported, not silent
                // mis-plans).
                // sqlparser 0.55 keeps the spelling: `JOIN` is `Join` and
                // `INNER JOIN` is `Inner`; `LEFT JOIN` is `Left` and `LEFT
                // OUTER JOIN` is `LeftOuter`. Each pair is one join.
                let (kind, on_expr) = match j.join_operator {
                    ast::JoinOperator::Inner(ast::JoinConstraint::On(e))
                    | ast::JoinOperator::Join(ast::JoinConstraint::On(e)) => {
                        (JoinKind::Inner, Some(e))
                    }
                    ast::JoinOperator::Inner(ast::JoinConstraint::None)
                    | ast::JoinOperator::Join(ast::JoinConstraint::None) => (JoinKind::Inner, None),
                    ast::JoinOperator::CrossJoin => (JoinKind::Inner, None),
                    ast::JoinOperator::LeftOuter(ast::JoinConstraint::On(e))
                    | ast::JoinOperator::Left(ast::JoinConstraint::On(e)) => {
                        (JoinKind::LeftOuter, Some(e))
                    }
                    ast::JoinOperator::LeftOuter(_) | ast::JoinOperator::Left(_) => {
                        return Err(Error::SqlParse(
                            "binder: LEFT OUTER JOIN requires an ON clause".into(),
                        ))
                    }
                    ast::JoinOperator::RightOuter(_) | ast::JoinOperator::Right(_) => {
                        return Err(Error::SqlParse(
                            "binder: RIGHT OUTER JOIN not supported".into(),
                        ))
                    }
                    ast::JoinOperator::FullOuter(_) => {
                        return Err(Error::SqlParse(
                            "binder: FULL OUTER JOIN not supported".into(),
                        ))
                    }
                    other => {
                        return Err(Error::SqlParse(format!(
                            "binder: only INNER, CROSS, and LEFT OUTER JOIN supported, got {:?}",
                            other
                        )))
                    }
                };
                // The work table of a recursive step must not be padded with
                // NULLs: rows it lacks would be re-fed to the next round.
                if right_is_work_table && kind == JoinKind::LeftOuter {
                    return Err(Error::SqlParse(
                        "binder: the recursive name must not be on the nullable side of an \
                         outer join in its step"
                            .into(),
                    ));
                }
                items.joins.push((right_name, right_alias, on_expr, kind));
            }
        }
        Ok(())
    }

    /// Bind a subquery's inner query in a FRESH scope, depth-bounded, with the
    /// enclosing scope's `child_correlated_columns()` travelling in for
    /// correlation resolution (H4c): a reference to a level-1 enclosing column
    /// binds to `OuterRef` and records into the inner scope's `outer_refs`; a
    /// level-≥2 reference is the multi-level refusal. The returned
    /// `BoundSelect.outer_cols` is empty iff the subquery is uncorrelated.
    /// Shared by the scalar, IN, and EXISTS binders below.
    fn bind_subquery_inner(
        &self,
        subquery: Query,
        outer: &Scope,
        depth: usize,
    ) -> Result<BoundSelect> {
        if depth + 1 > MAX_DERIVED_DEPTH {
            return Err(Error::SqlParse(format!(
                "binder: subqueries nested deeper than {} levels not supported",
                MAX_DERIVED_DEPTH
            )));
        }
        self.bind_select_query(subquery, depth + 1, outer.child_correlated_columns())
    }

    /// Scalar subquery (a compare or HAVING operand), correlated or not.
    /// Asserts exactly one output column; the caller reads `outer_cols` to route
    /// it to `SubqueryResult` (uncorrelated) or `CorrelatedScalar` (correlated).
    fn bind_scalar_subquery(
        &self,
        subquery: Query,
        outer: &Scope,
        depth: usize,
    ) -> Result<BoundSelect> {
        let bound = self.bind_subquery_inner(subquery, outer, depth)?;
        let column_count = bound.derived_columns()?.len();
        if column_count != 1 {
            return Err(Error::SqlParse(format!(
                "binder: subquery must return only one column (a scalar subquery must return \
                 exactly one column, got {})",
                column_count
            )));
        }
        Ok(bound)
    }

    /// `IN` subquery. Asserts exactly one output column (the value set the probe
    /// matches against). Only the UNCORRELATED form is supported (H4b) — a
    /// correlated IN would need a per-row set the `InSubquery` machinery has no
    /// place for, so it is a loud, named refusal (TPC-H never needs it).
    fn bind_in_subquery(
        &self,
        subquery: Query,
        outer: &Scope,
        depth: usize,
    ) -> Result<LogicalPlan> {
        let bound = self.bind_subquery_inner(subquery, outer, depth)?;
        let column_count = bound.derived_columns()?.len();
        if column_count != 1 {
            return Err(Error::SqlParse(format!(
                "binder: IN subquery must return exactly one column, got {}",
                column_count
            )));
        }
        if !bound.outer_cols.is_empty() {
            return Err(Error::SqlParse(
                "binder: correlated IN subqueries are not supported (rewrite as EXISTS)".into(),
            ));
        }
        Ok(bound.plan)
    }

    /// `EXISTS` subquery (correlated or not). No output-arity constraint —
    /// EXISTS only observes whether ANY row survives — so cap the inner plan at
    /// one row, letting materialization / per-row execution early-exit at the
    /// first row. The caller reads `outer_cols` to route it.
    fn bind_exists_subquery(
        &self,
        subquery: Query,
        outer: &Scope,
        depth: usize,
    ) -> Result<BoundSelect> {
        let mut pruned = subquery.clone();
        if prune_exists_query(&mut pruned, self.params.borrow().is_some()) {
            // Bind the query as written for its errors only: Postgres analyzes
            // the dropped select list and ORDER BY too, so a bad literal or an
            // unknown column there is still refused.
            self.bind_subquery_inner(subquery, outer, depth)?;
        }
        let mut bound = self.bind_subquery_inner(pruned, outer, depth)?;
        if let LogicalPlan::Select { limit, .. } = &mut bound.plan {
            *limit = Some(match *limit {
                Some(existing) => existing.min(1),
                None => 1,
            });
        }
        Ok(bound)
    }

    /// Resolve one FROM `TableFactor` into a scope entry
    /// `(scope_name, scope_alias, schema)`. A catalog table resolves against
    /// the catalog. A derived table (FROM-subquery, H4a) is bound recursively
    /// here in a FRESH scope (uncorrelated), its output schema computed, and
    /// its `(alias, plan, schema)` recorded in `derived`; the ALIAS becomes the
    /// scope name (there is no catalog name), so the outer query refers to it
    /// by that alias and it shadows any catalog table of the same name.
    fn resolve_from_factor(
        &self,
        factor: TableFactor,
        depth: usize,
        derived: &mut Vec<DerivedTable>,
    ) -> Result<(String, Option<String>, Arc<Schema>)> {
        match factor {
            TableFactor::Table { name, alias, .. } => {
                let table_name = object_name_to_string(&name);
                // A WITH name shadows a catalog table of the same name.
                if let Some(entry) =
                    self.resolve_cte_use(&table_name, alias.as_ref(), depth, derived)?
                {
                    return Ok(entry);
                }
                // A view binds its stored query here, as a derived table.
                if let Some(entry) =
                    self.resolve_view_use(&table_name, alias.as_ref(), depth, derived)?
                {
                    return Ok(entry);
                }
                // A WITH name reads the alias column list (above); a catalog
                // table does not, so refuse it there.
                if alias.as_ref().is_some_and(|a| !a.columns.is_empty()) {
                    return Err(Error::SqlParse(
                        "binder: a column list on a table alias is not supported".into(),
                    ));
                }
                let alias = alias.as_ref().map(|a| a.name.value.clone());
                refuse_empty_name(&table_name)?;
                refuse_empty_name(alias.as_deref().unwrap_or("x"))?;
                let schema = self
                    .catalog
                    .get_table(&table_name)
                    .map_err(|e| self.explain_missing_table(e, &table_name))?;
                self.record_relation(&table_name);
                Ok((table_name, alias, schema))
            }
            TableFactor::Derived {
                lateral,
                subquery,
                alias,
            } => {
                if self.in_recursive_step() {
                    return Err(Error::SqlParse(
                        "binder: a subquery is not supported in the step of a recursive WITH query"
                            .into(),
                    ));
                }
                // LATERAL is correlated (the subquery may reference columns of
                // earlier FROM items) — out of scope for uncorrelated H4a.
                if lateral {
                    return Err(Error::SqlParse(
                        "binder: LATERAL derived tables not supported".into(),
                    ));
                }
                // A derived table with no alias has no name to reference its
                // columns by — required, rejected loudly.
                let alias = alias.ok_or_else(|| {
                    Error::SqlParse(
                        "binder: derived table (FROM-subquery) requires an alias".into(),
                    )
                })?;
                // Depth bound: the inner query sits one level deeper. Reject
                // before recursing so nesting can't blow the bind stack.
                if depth + 1 > MAX_DERIVED_DEPTH {
                    return Err(Error::SqlParse(format!(
                        "binder: derived tables nested deeper than {} levels not supported",
                        MAX_DERIVED_DEPTH
                    )));
                }

                // Bind the inner query in a fresh scope (no enclosing columns,
                // so it — AND any subquery inside it — cannot correlate to the
                // OUTER statement's scope; such a reference is "column not found
                // in scope", the unchanged loud rejection) and compute its
                // output columns (types + per-item `AS` names).
                //
                // H4d: a derived table's inner query MAY now carry its own
                // scalar / IN / EXISTS / correlated subqueries — the session's
                // subquery resolution recurses into `derived` plans bottom-up
                // (`Session::resolve_subqueries`), resolving each against the same
                // statement engine handle before its `DerivedScan` runs. Its
                // correlated forms correlate WITHIN the derived plan's own scope
                // (Q22's `NOT EXISTS … o_custkey = c_custkey` references the
                // derived's own `customer`), which the fresh scope handles like
                // any other query.
                let bound = self.bind_select_query(*subquery, depth + 1, Vec::new())?;
                let mut columns = bound.derived_columns()?;

                // Column-list alias `AS d (c1, c2, …)` (Q13 verbatim): a
                // positional rename of EVERY output column — the count must
                // match exactly, or it is a loud error, never a silent partial.
                if !alias.columns.is_empty() {
                    if alias.columns.len() != columns.len() {
                        return Err(Error::SqlParse(format!(
                            "binder: derived table '{}' column list has {} names but the \
                             subquery produces {} columns",
                            alias.name.value,
                            alias.columns.len(),
                            columns.len()
                        )));
                    }
                    for (column, ident) in
                        columns.iter_mut().zip(alias_column_names(&alias.columns)?)
                    {
                        column.name = ident.value.clone();
                    }
                }

                let alias_name = alias.name.value.clone();
                refuse_empty_name(&alias_name)?;
                let schema = Arc::new(Schema {
                    name: alias_name.clone(),
                    table_id: TableId(0),
                    columns: columns.clone(),
                    primary_key: vec![],
                });
                derived.push(DerivedTable {
                    alias: alias_name.clone(),
                    plan: Box::new(bound.plan),
                    schema: columns,
                });
                // A derived table's alias IS its relation name (no catalog
                // name), so `scope_alias` is None — qualified refs match on the
                // scope name.
                Ok((alias_name, None, schema))
            }
            other => Err(Error::SqlParse(format!(
                "binder: FROM/JOIN must be a named table or derived table, got {:?}",
                other
            ))),
        }
    }

    // -----------------------------------------------------------------------
    // INSERT
    // -----------------------------------------------------------------------

    fn bind_insert(&self, ins: ast::Insert) -> Result<LogicalPlan> {
        refuse_unread_insert_clauses(&ins)?;
        let ast::TableObject::TableName(table_name) = &ins.table else {
            return Err(Error::SqlParse(
                "binder: INSERT INTO a table function is not supported".into(),
            ));
        };
        let table_name = object_name_to_string(table_name);
        self.refuse_view_target(&table_name, "INSERT")?;
        let schema = self.catalog.get_table(&table_name)?;

        let source = ins
            .source
            .ok_or_else(|| Error::SqlParse("binder: INSERT without source not supported".into()))?;

        // Column list. INSERT INTO t VALUES … → schema order;
        // INSERT INTO t (a, b) VALUES … → those columns in that order.
        let col_indices: Vec<usize> = if ins.columns.is_empty() {
            (0..schema.columns.len())
                .filter(|&i| !schema.columns[i].is_hidden())
                .collect()
        } else {
            ins.columns
                .iter()
                .map(|ident| {
                    schema
                        .columns
                        .iter()
                        .position(|c| c.name == ident.value && !c.is_hidden())
                        .ok_or_else(|| {
                            Error::SqlParse(format!(
                                "column '{}' not found in table '{}'",
                                ident.value, table_name
                            ))
                        })
                })
                .collect::<Result<Vec<_>>>()?
        };

        for (pos, idx) in col_indices.iter().enumerate() {
            if col_indices[..pos].contains(idx) {
                return Err(Error::SqlParse(format!(
                    "binder: column '{}' specified more than once",
                    schema.columns[*idx].name
                )));
            }
        }

        // Any source but a VALUES list is a query (DB-45).
        if !matches!(*source.body, SetExpr::Values(_)) {
            return self.bind_insert_select(table_name, &schema, col_indices, *source, ins.on);
        }
        if ins.on.is_some() {
            return Err(refused("ON CONFLICT on INSERT ... VALUES"));
        }
        refuse_unread_insert_source(&source)?;
        let SetExpr::Values(Values { rows: values, .. }) = *source.body else {
            unreachable!("checked a VALUES body above");
        };

        let mut rows: Vec<Vec<Expression>> = Vec::with_capacity(values.len());
        for row in values {
            if row.len() != col_indices.len() {
                return Err(Error::SqlParse(format!(
                    "INSERT row arity {} doesn't match column list arity {}",
                    row.len(),
                    col_indices.len()
                )));
            }
            // Build a full-width row of Expressions; fill specified columns,
            // leave others as Literal(Null) (column list semantics).
            let mut full: Vec<Expression> = (0..schema.columns.len())
                .map(|index| omitted_column_value(&schema, index))
                .collect::<Result<_>>()?;
            for (src_pos, expr) in row.into_iter().enumerate() {
                let dst = col_indices[src_pos];
                if schema.columns[dst].is_always_identity() {
                    return Err(Error::SqlParse(format!(
                        "cannot insert a non-DEFAULT value into column \"{}\"",
                        schema.columns[dst].name
                    )));
                }
                full[dst] = insert_value_expr(self, expr, &schema.columns[dst].ty)?;
            }
            rows.push(full);
        }

        Ok(LogicalPlan::Insert {
            table: table_name,
            rows,
        })
    }

    // -----------------------------------------------------------------------
    // UPDATE
    // -----------------------------------------------------------------------

    fn bind_update(
        &self,
        table: ast::TableWithJoins,
        assignments: Vec<ast::Assignment>,
        selection: Option<AstExpr>,
    ) -> Result<LogicalPlan> {
        if !table.joins.is_empty() {
            return Err(Error::SqlParse(
                "binder: UPDATE with JOIN is Phase 12".into(),
            ));
        }
        let (table_name, alias) = dml_target_name(&table.relation, "UPDATE")?;
        self.refuse_view_target(&table_name, "UPDATE")?;
        let schema = self.catalog.get_table(&table_name)?;
        let mut scope = Scope::single(table_name.clone(), schema.clone());
        scope.tables[0].alias = alias;
        // One collector for the SET values and the WHERE: their subqueries
        // share the statement's slot lists.
        let mut ctx = SubqueryCtx::new(self, 0);

        let mut set_clauses: Vec<(usize, Expression)> = Vec::with_capacity(assignments.len());
        for a in assignments {
            let assigned: Vec<usize> = set_clauses.iter().map(|(seen, _)| *seen).collect();
            let idx = set_target_index(&scope, a.target, &assigned)?;
            // Single-table scope in UPDATE — table[0] is the target.
            let target_ty = scope.tables[0].schema.columns[idx].ty;
            let expr = bind_expression(&scope, a.value, &mut ctx)?;
            // The SET result converts to the target column's type (rule 5).
            let expr = assign_to_column(&scope_column_types(&scope), expr, target_ty)?;
            set_clauses.push((idx, expr));
        }

        let filter = match selection {
            Some(e) => Some(bind_predicate(&scope, e, &mut ctx)?),
            None => None,
        };
        Ok(LogicalPlan::Update {
            table: table_name,
            set_clauses,
            filter,
            subqueries: ctx.into_plans(),
        })
    }

    /// `TRUNCATE [TABLE] name` is an unfiltered DELETE: same row and index
    /// maintenance, and it is transactional (ROLLBACK restores the rows), as in
    /// Postgres. The parser rejects several tables, ONLY, RESTART IDENTITY and
    /// CASCADE before the binder sees them; PARTITION it accepts, so we refuse it.
    fn bind_truncate(&self, name: &ObjectName, has_partitions: bool) -> Result<LogicalPlan> {
        refuse_present(&[(has_partitions, "TRUNCATE ... PARTITION")])?;
        let table = object_name_to_string(name);
        self.refuse_view_target(&table, "TRUNCATE")?;
        self.catalog.get_table(&table)?;
        Ok(LogicalPlan::Delete {
            table,
            filter: None,
            subqueries: SubqueryPlans::default(),
        })
    }

    // -----------------------------------------------------------------------
    // DELETE
    // -----------------------------------------------------------------------

    fn bind_delete(&self, del: ast::Delete) -> Result<LogicalPlan> {
        let ast::Delete {
            tables,
            from,
            using,
            selection,
            returning,
            order_by,
            limit,
        } = del;
        refuse_present(&[
            (!tables.is_empty(), "DELETE of several named tables"),
            (returning.is_some(), "DELETE ... RETURNING"),
            (!order_by.is_empty(), "DELETE ... ORDER BY"),
            (limit.is_some(), "DELETE ... LIMIT"),
        ])?;
        // sqlparser 0.50 Delete.from is FromTable, which contains the table list.
        let tables = match from {
            ast::FromTable::WithFromKeyword(t) | ast::FromTable::WithoutKeyword(t) => t,
        };
        if tables.len() != 1 {
            return Err(Error::SqlParse(
                "binder: DELETE supports exactly one table".into(),
            ));
        }
        let twj = &tables[0];
        if !twj.joins.is_empty() {
            return Err(Error::SqlParse(
                "binder: DELETE with JOIN is Phase 12".into(),
            ));
        }
        if let Some(using) = using {
            let [target] = <[_; 1]>::try_from(tables).expect("one table, checked above");
            return self.bind_joined_write(target, using, Vec::new(), selection, "DELETE");
        }
        let (table_name, alias) = dml_target_name(&twj.relation, "DELETE")?;
        self.refuse_view_target(&table_name, "DELETE")?;
        let schema = self.catalog.get_table(&table_name)?;
        let mut scope = Scope::single(table_name.clone(), schema);
        scope.tables[0].alias = alias;

        let mut ctx = SubqueryCtx::new(self, 0);
        let filter = match selection {
            Some(e) => Some(bind_predicate(&scope, e, &mut ctx)?),
            None => None,
        };
        Ok(LogicalPlan::Delete {
            table: table_name,
            filter,
            subqueries: ctx.into_plans(),
        })
    }
}

// ===========================================================================
// Free helpers
// ===========================================================================

/// The keys of an ORDER BY. `ORDER BY ALL` has none here: `refuse_unread_clauses`
/// refuses it before a query is bound, and an EXISTS body may drop it unread.
fn order_keys(order_by: &ast::OrderBy) -> &[ast::OrderByExpr] {
    match &order_by.kind {
        ast::OrderByKind::Expressions(keys) => keys,
        ast::OrderByKind::All(_) => &[],
    }
}

/// `LIMIT n`: only a literal non-negative integer.
fn bind_limit(limit: Option<AstExpr>) -> Result<Option<usize>> {
    match limit {
        Some(AstExpr::Value(ast::ValueWithSpan {
            value: AstValue::Number(n, _),
            ..
        })) => Ok(Some(n.parse::<usize>().map_err(|e| {
            Error::SqlParse(format!("LIMIT must be a non-negative integer: {}", e))
        })?)),
        Some(other) => Err(Error::SqlParse(format!(
            "binder: only literal integer LIMIT supported, got {:?}",
            other
        ))),
        None => Ok(None),
    }
}

/// The keys of an ORDER BY that `refuse_unread_clauses` already accepted.
fn order_keys_mut(order_by: &mut ast::OrderBy) -> &mut Vec<ast::OrderByExpr> {
    match &mut order_by.kind {
        ast::OrderByKind::Expressions(keys) => keys,
        ast::OrderByKind::All(_) => unreachable!("ORDER BY ALL is refused before rewriting"),
    }
}

/// Refuse every clause the parser accepts and the binder does not read. The
/// parser is generic (many dialects), so a clause that is parsed and then
/// dropped would return rows as if it had been honored: a silent wrong answer.
/// One list, checked for every query, before anything is bound.
fn refuse_unread_clauses(q: &Query) -> Result<()> {
    let mut unread: Vec<&str> = Vec::new();
    let mut flag = |present: bool, clause: &'static str| {
        if present {
            unread.push(clause);
        }
    };
    flag(q.fetch.is_some(), "FETCH (use LIMIT)");
    flag(!q.limit_by.is_empty(), "LIMIT BY");
    flag(q.for_clause.is_some(), "FOR XML/JSON/BROWSE");
    flag(!q.locks.is_empty(), "FOR UPDATE/SHARE");
    if let Some(order_by) = &q.order_by {
        flag(order_by.interpolate.is_some(), "INTERPOLATE");
        flag(
            matches!(order_by.kind, ast::OrderByKind::All(_)),
            "ORDER BY ALL",
        );
        flag(
            order_keys(order_by).iter().any(|e| e.with_fill.is_some()),
            "WITH FILL",
        );
    }
    if let SetExpr::Select(s) = &*q.body {
        flag(s.top.is_some(), "TOP (use LIMIT)");
        // `FROM t SELECT ...` is the same query as `SELECT ... FROM t`.
        flag(
            s.flavor == ast::SelectFlavor::FromFirstNoSelect,
            "FROM without SELECT",
        );
        flag(s.into.is_some(), "SELECT INTO");
        flag(!s.lateral_views.is_empty(), "LATERAL VIEW");
        flag(s.prewhere.is_some(), "PREWHERE");
        flag(!s.cluster_by.is_empty(), "CLUSTER BY");
        flag(!s.distribute_by.is_empty(), "DISTRIBUTE BY");
        flag(!s.sort_by.is_empty(), "SORT BY");
        flag(!s.named_window.is_empty(), "WINDOW");
        flag(s.qualify.is_some(), "QUALIFY");
        flag(s.value_table_mode.is_some(), "AS VALUE/STRUCT");
        flag(s.connect_by.is_some(), "CONNECT BY");
        flag(
            s.projection.iter().any(|item| match item {
                ast::SelectItem::Wildcard(o) | ast::SelectItem::QualifiedWildcard(_, o) => {
                    o.opt_ilike.is_some()
                        || o.opt_exclude.is_some()
                        || o.opt_except.is_some()
                        || o.opt_replace.is_some()
                        || o.opt_rename.is_some()
                }
                _ => false,
            }),
            "a modifier on * (EXCLUDE, EXCEPT, REPLACE, RENAME, ILIKE)",
        );
        let factors = s.from.iter().flat_map(|twj| {
            std::iter::once(&twj.relation).chain(twj.joins.iter().map(|j| &j.relation))
        });
        for factor in factors {
            // Exhaustive: a field sqlparser adds later must be handled here.
            if let TableFactor::Table {
                name: _,  // Read by the FROM binding.
                alias: _, // Read by the FROM binding.
                args,
                with_hints,
                version,
                with_ordinality,
                partitions,
                json_path,
                sample,
                index_hints,
            } = factor
            {
                // A function call (`args`) is bound as a table function.
                let _ = args;
                flag(
                    !with_hints.is_empty()
                        || version.is_some()
                        || *with_ordinality
                        || !partitions.is_empty()
                        || json_path.is_some()
                        || !index_hints.is_empty(),
                    "a table function, hint, version, ordinality or partition clause",
                );
                flag(sample.is_some(), "TABLESAMPLE");
            }
        }
    }
    match unread.first() {
        None => Ok(()),
        Some(clause) => Err(Error::SqlParse(format!(
            "binder: {clause} is not supported"
        ))),
    }
}

/// The ON of a join to a table function: an inner or cross join only.
fn function_join_on(operator: ast::JoinOperator) -> Result<Option<AstExpr>> {
    match operator {
        ast::JoinOperator::Inner(ast::JoinConstraint::On(e))
        | ast::JoinOperator::Join(ast::JoinConstraint::On(e)) => Ok(Some(e)),
        ast::JoinOperator::Inner(ast::JoinConstraint::None)
        | ast::JoinOperator::Join(ast::JoinConstraint::None)
        | ast::JoinOperator::CrossJoin => Ok(None),
        _ => Err(Error::SqlParse(
            "binder: a join to a table function other than an inner or cross join is not \
             supported"
                .into(),
        )),
    }
}

/// Refuse the first present clause, in the wording of `refuse_unread_clauses`.
fn refuse_present(clauses: &[(bool, &str)]) -> Result<()> {
    match clauses.iter().find(|(present, _)| *present) {
        None => Ok(()),
        Some((_, clause)) => Err(refused(clause)),
    }
}

/// Postgres wording: `multiple primary keys for table "t" are not allowed`.
/// NOTE (DB-04): an unconstrained numeric is no key column. A key is
/// encoded by its mantissa at one column-wide scale, and 1.5 and 1.50 must be
/// one key; Postgres allows it. DOOMbench keys none.
fn refuse_numeric_key(column: &ColumnDef) -> Result<()> {
    if column.ty == ColumnType::Numeric {
        return Err(Error::SqlParse(format!(
            "binder: column '{}' is an unconstrained NUMERIC, which cannot be a key; \
             declare NUMERIC(p, s)",
            column.name
        )));
    }
    Ok(())
}

fn multiple_primary_keys() -> Error {
    Error::SqlParse("binder: multiple primary keys for table are not allowed".into())
}

/// The target column of one SET assignment: a single unqualified column of
/// `scope`'s one table, not an identity or key column, and not one of the
/// columns `assigned` before it.
fn set_target_index(
    scope: &Scope,
    target: ast::AssignmentTarget,
    assigned: &[usize],
) -> Result<usize> {
    assert_eq!(scope.tables.len(), 1, "a SET target names the target table");
    // sqlparser 0.55: `target: AssignmentTarget`. We only support
    // single-column targets in Phase 11.
    let col_name = match target {
        ast::AssignmentTarget::ColumnName(ObjectName(parts)) => {
            if parts.len() != 1 {
                return Err(Error::SqlParse(
                    "binder: qualified SET targets unsupported".into(),
                ));
            }
            name_part(&parts[0]).value.clone()
        }
        other => {
            return Err(Error::SqlParse(format!(
                "binder: SET target shape unsupported: {:?}",
                other
            )))
        }
    };
    let idx = column_index(scope, &col_name)?;
    let schema = &scope.tables[0].schema;
    if schema.columns[idx].is_always_identity() {
        return Err(Error::SqlParse(format!(
            "column \"{col_name}\" can only be updated to DEFAULT"
        )));
    }
    // NOTE (Q-107): the row stays under its OLD storage key, so a later
    // lookup by the new key finds nothing. Refused (even `SET id = id`,
    // the simplest rule) until the row move lands; then remove this.
    if schema.primary_key.contains(&idx) {
        return Err(refused_q107());
    }
    // Postgres refuses a column assigned twice; the last would win silently.
    if assigned.contains(&idx) {
        return Err(Error::SqlParse(format!(
            "binder: multiple assignments to the same column '{col_name}'"
        )));
    }
    Ok(idx)
}

fn refused_q107() -> Error {
    Error::SqlParse("binder: UPDATE of a primary key column is not supported (Q-107)".into())
}

fn refused(clause: &str) -> Error {
    Error::SqlParse(format!("binder: {clause} is not supported"))
}

/// A column default must fit its column, as an INSERT value must (Postgres
/// refuses a bad default at CREATE TABLE, not at the first INSERT). Excess
/// trailing spaces of a text default are cut, as on assignment.
fn check_defaults_fit(name: &str, columns: &mut [ColumnDef], primary_key: &[usize]) -> Result<()> {
    let probe = Schema {
        name: name.to_string(),
        table_id: TableId(0),
        columns: columns.to_vec(),
        primary_key: primary_key.to_vec(),
    };
    for (idx, column) in columns.iter_mut().enumerate() {
        let Some(default) = &column.default else {
            continue;
        };
        if column.is_counter() || *default == Value::Timestamp(DEFAULT_EPOCH_NOW) {
            continue;
        }
        let fitted = cut_excess_spaces(&probe.columns[idx], default);
        check_type_compat_one(&probe, idx, &fitted)?;
        check_value_bounds_one(&probe, idx, &fitted)?;
        column.default = Some(fitted);
    }
    Ok(())
}

/// `DROP TABLE [IF EXISTS] name [, name ...]`. Other object kinds, CASCADE,
/// PURGE and TEMPORARY are refused.
fn bind_drop(
    object_type: ast::ObjectType,
    if_exists: bool,
    names: Vec<ObjectName>,
    cascade: bool,
    purge: bool,
    temporary: bool,
) -> Result<LogicalPlan> {
    let is_view = object_type == ast::ObjectType::View;
    refuse_present(&[
        (
            object_type != ast::ObjectType::Table && !is_view,
            "DROP of anything but a table or a view",
        ),
        (cascade && !is_view, "DROP TABLE ... CASCADE"),
        (cascade && is_view, "DROP VIEW ... CASCADE"),
        (purge, "DROP TABLE ... PURGE"),
        (temporary, "DROP TEMPORARY TABLE"),
    ])?;
    assert!(!names.is_empty(), "the parser requires at least one name");
    let names = names.iter().map(object_name_to_string).collect();
    Ok(match is_view {
        true => LogicalPlan::DropView { names, if_exists },
        false => LogicalPlan::DropTable { names, if_exists },
    })
}

/// The table an UPDATE or DELETE writes to. Every field of the table factor
/// is named so that a new one cannot be dropped silently; `name` is the only
/// one the binder reads. An alias is refused because the WHERE and SET
/// scopes are keyed by the table name, so `x.id` would not resolve (or worse,
/// would resolve to another table).
/// The DML target's table name and its alias (`DELETE FROM mobs b`), which a
/// qualified reference then uses in place of the name, as in Postgres. A
/// column list on the alias is refused.
fn dml_target_name(relation: &TableFactor, verb: &str) -> Result<(String, Option<String>)> {
    let TableFactor::Table {
        name,
        alias,
        args,
        with_hints,
        version,
        with_ordinality,
        partitions,
        json_path,
        sample,
        index_hints,
    } = relation
    else {
        return Err(Error::SqlParse(format!(
            "binder: {verb} target must be a named table, got {relation:?}"
        )));
    };
    let alias_clause = format!("a column list on the {verb} target's alias");
    refuse_present(&[
        (
            alias.as_ref().is_some_and(|a| !a.columns.is_empty()),
            &alias_clause,
        ),
        (
            args.is_some()
                || !with_hints.is_empty()
                || version.is_some()
                || *with_ordinality
                || !partitions.is_empty()
                || json_path.is_some()
                || !index_hints.is_empty(),
            "a table function, hint, version, ordinality or partition clause on a DML target",
        ),
        (sample.is_some(), "TABLESAMPLE on a DML target"),
    ])?;
    let alias = alias.as_ref().map(|a| a.name.value.clone());
    refuse_empty_name(alias.as_deref().unwrap_or("x"))?;
    Ok((object_name_to_string(name), alias))
}

/// `CREATE TABLE` fields the binder does not read. Exhaustive destructure: a
/// field sqlparser adds later fails to compile here instead of being ignored.
/// Only `name`, `columns` and `constraints` are read elsewhere (constraints
/// are checked in `refuse_unread_constraints`); every other field is refused
/// when set. `CREATE TABLE IF NOT EXISTS` is read by `bind_create_table`
/// and checked against the catalog by the session.
fn refuse_unread_create_table_clauses(ct: &ast::CreateTable) -> Result<()> {
    let ast::CreateTable {
        or_replace,
        temporary,
        external,
        global,
        if_not_exists: _, // Read by `bind_create_table`.
        transient,
        volatile,
        iceberg,
        name: _,
        columns: _,
        constraints,
        hive_distribution,
        hive_formats,
        table_properties,
        with_options,
        file_format,
        location,
        query,
        without_rowid,
        like,
        clone,
        engine,
        comment,
        auto_increment_offset,
        default_charset,
        collation,
        on_commit,
        on_cluster,
        primary_key,
        order_by,
        partition_by,
        cluster_by,
        options,
        strict,
        copy_grants,
        enable_schema_evolution,
        change_tracking,
        data_retention_time_in_days,
        max_data_extension_time_in_days,
        default_ddl_collation,
        with_aggregation_policy,
        with_row_access_policy,
        with_tags,
        clustered_by,
        external_volume,
        base_location,
        catalog,
        catalog_sync,
        storage_serialization_policy,
    } = ct;
    refuse_present(&[
        (*or_replace, "CREATE OR REPLACE TABLE"),
        (*temporary || global.is_some(), "CREATE TEMPORARY TABLE"),
        (*external, "CREATE EXTERNAL TABLE"),
        (*transient, "CREATE TRANSIENT TABLE"),
        (*volatile, "CREATE VOLATILE TABLE"),
        (*iceberg, "CREATE ICEBERG TABLE"),
        (
            *hive_distribution != ast::HiveDistributionStyle::NONE
                || hive_formats
                    .as_ref()
                    .is_some_and(|h| *h != ast::HiveFormat::default())
                || file_format.is_some()
                || location.is_some()
                || clustered_by.is_some(),
            "a Hive table clause (PARTITIONED BY, STORED AS, LOCATION)",
        ),
        (
            !table_properties.is_empty() || !with_options.is_empty() || options.is_some(),
            "CREATE TABLE ... WITH / OPTIONS / TBLPROPERTIES",
        ),
        (query.is_some(), "CREATE TABLE ... AS"),
        (*without_rowid, "WITHOUT ROWID"),
        (like.is_some(), "CREATE TABLE ... LIKE"),
        (clone.is_some(), "CREATE TABLE ... CLONE"),
        (engine.is_some(), "CREATE TABLE ... ENGINE"),
        (comment.is_some(), "CREATE TABLE ... COMMENT"),
        (auto_increment_offset.is_some(), "AUTO_INCREMENT"),
        (
            default_charset.is_some() || collation.is_some(),
            "CHARSET / COLLATE on a table",
        ),
        (on_commit.is_some(), "CREATE TABLE ... ON COMMIT"),
        (on_cluster.is_some(), "CREATE TABLE ... ON CLUSTER"),
        (
            primary_key.is_some()
                || order_by.is_some()
                || partition_by.is_some()
                || cluster_by.is_some(),
            "CREATE TABLE ... PRIMARY KEY / ORDER BY / PARTITION BY / CLUSTER BY expression",
        ),
        (*strict, "CREATE TABLE ... STRICT"),
        (*copy_grants, "COPY GRANTS"),
        (
            enable_schema_evolution.is_some()
                || change_tracking.is_some()
                || data_retention_time_in_days.is_some()
                || max_data_extension_time_in_days.is_some()
                || default_ddl_collation.is_some()
                || with_aggregation_policy.is_some()
                || with_row_access_policy.is_some()
                || with_tags.is_some()
                || external_volume.is_some()
                || base_location.is_some()
                || catalog.is_some()
                || catalog_sync.is_some()
                || storage_serialization_policy.is_some(),
            "a Snowflake table option",
        ),
        (
            constraints
                .iter()
                .any(|c| !matches!(c, TableConstraint::PrimaryKey { .. })),
            "a table constraint other than PRIMARY KEY",
        ),
    ])?;
    // The one accepted constraint kind still has fields the binder drops.
    for constraint in constraints {
        if let TableConstraint::PrimaryKey {
            name: _, // The constraint name is not kept in the catalog; harmless.
            index_name,
            index_type,
            columns: _,
            index_options,
            characteristics,
        } = constraint
        {
            refuse_present(&[(
                index_name.is_some()
                    || index_type.is_some()
                    || !index_options.is_empty()
                    || characteristics.is_some(),
                "a PRIMARY KEY index option or DEFERRABLE characteristic",
            )])?;
        }
    }
    Ok(())
}

/// Column fields and options the binder does not read. `NULL`, `NOT NULL`
/// and an inline `PRIMARY KEY` are read by `bind_column_def`; everything else
/// is refused, with the full set of option kinds matched so a new one fails to
/// compile here. The optional `CONSTRAINT name` on an option is harmless: the
/// catalog keeps no constraint names.
fn refuse_unread_column_options(c: &AstColumnDef) -> Result<()> {
    let AstColumnDef {
        name: _,
        data_type: _,
        options,
    } = c;
    for ast::ColumnOptionDef { name: _, option } in options {
        let unread = match option {
            ColumnOption::Null | ColumnOption::NotNull => None,
            ColumnOption::Unique {
                is_primary: true,
                characteristics,
            } => characteristics
                .is_some()
                .then_some("a DEFERRABLE characteristic on PRIMARY KEY"),
            ColumnOption::Unique {
                is_primary: false,
                characteristics,
            } => characteristics
                .is_some()
                .then_some("a DEFERRABLE characteristic on UNIQUE"),
            ColumnOption::Default(expr) => (!is_default_literal(expr) && !is_epoch_now_int(expr))
                .then_some("a DEFAULT expression (only literals)"),
            ColumnOption::Materialized(_) => Some("MATERIALIZED"),
            ColumnOption::Ephemeral(_) => Some("EPHEMERAL"),
            ColumnOption::Alias(_) => Some("ALIAS"),
            ColumnOption::ForeignKey {
                foreign_table: _,
                referred_columns,
                on_delete,
                on_update,
                characteristics,
            } => {
                if referred_columns.len() > 1 {
                    Some("REFERENCES with several columns")
                } else if on_delete.is_some() || on_update.is_some() {
                    Some("ON DELETE / ON UPDATE on REFERENCES")
                } else {
                    characteristics
                        .is_some()
                        .then_some("a DEFERRABLE characteristic on REFERENCES")
                }
            }
            ColumnOption::Check(_) => Some("CHECK"),
            ColumnOption::DialectSpecific(_) => Some("a dialect-specific column option"),
            ColumnOption::CharacterSet(_) => Some("CHARACTER SET"),
            ColumnOption::Comment(_) => Some("a column COMMENT"),
            ColumnOption::OnUpdate(_) => Some("ON UPDATE"),
            ColumnOption::Generated {
                generated_as,
                sequence_options,
                generation_expr,
                generation_expr_mode,
                generated_keyword: _,
            } => {
                if generation_expr.is_some()
                    || generation_expr_mode.is_some()
                    || matches!(generated_as, ast::GeneratedAs::ExpStored)
                {
                    Some("GENERATED ... AS (expression)")
                } else {
                    sequence_options
                        .as_ref()
                        .is_some_and(|options| !options.is_empty())
                        .then_some("sequence options on IDENTITY")
                }
            }
            ColumnOption::Options(_) => Some("a column OPTIONS list"),
            ColumnOption::Collation(_) => Some("COLLATE on a column"),
            ColumnOption::Identity(_) => Some("IDENTITY / AUTOINCREMENT"),
            ColumnOption::OnConflict(_) => Some("ON CONFLICT on a column"),
            ColumnOption::Policy(_) => Some("a column POLICY"),
            ColumnOption::Tags(_) => Some("column TAGS"),
        };
        if let Some(clause) = unread {
            return Err(refused(clause));
        }
    }
    Ok(())
}

/// What an INSERT stores in a column it does not name: the column's default
/// (a `now()` call is evaluated for this statement), else NULL. An explicit
/// NULL is not an omitted column and stays NULL.
fn omitted_column_value(table: &Schema, index: usize) -> Result<Expression> {
    let column = &table.columns[index];
    match &column.default {
        None => Ok(Expression::Literal(Value::Null)),
        Some(_) if column.is_counter() => {
            let width = if column.ty == ColumnType::Int32 { 4 } else { 8 };
            Ok(Expression::Function {
                id: FunctionId::NextValue,
                args: vec![
                    Expression::Literal(Value::Int64(i64::from(table.table_id.0))),
                    Expression::Literal(Value::Int64(index as i64)),
                    Expression::Literal(Value::Int64(width)),
                ],
            })
        }
        Some(Value::Timestamp(DEFAULT_NOW_MICROS)) => bind_call("now", Vec::new(), &[]),
        Some(Value::Timestamp(DEFAULT_EPOCH_NOW)) => Ok(Expression::Cast {
            input: Box::new(bind_call(
                "?extract_epoch",
                vec![bind_call("now", Vec::new(), &[])?],
                &[],
            )?),
            to: ColumnType::Int32,
        }),
        Some(value) => Ok(Expression::Literal(value.clone())),
    }
}

/// Byte width of a SERIAL (4) or BIGSERIAL (8) column type, `None` for any
/// other type. The parser reads these as custom type names.
fn serial_width(ty: &AstDataType) -> Option<u8> {
    let AstDataType::Custom(ObjectName(parts), modifiers) = ty else {
        return None;
    };
    let [name] = parts.as_slice() else {
        return None;
    };
    if !modifiers.is_empty() {
        return None;
    }
    match name_part(name).value.to_ascii_lowercase().as_str() {
        "serial" | "serial4" => Some(4),
        "bigserial" | "serial8" => Some(8),
        _ => None,
    }
}

/// A DEFAULT the binder can read: a number, string, boolean or NULL literal,
/// with an optional minus sign on a number, or `now()`.
fn is_default_literal(expr: &AstExpr) -> bool {
    is_now_call(expr)
        || match expr {
            AstExpr::Value(ast::ValueWithSpan {
                value: AstValue::Placeholder(_),
                ..
            }) => false,
            AstExpr::Value(_) => true,
            AstExpr::UnaryOp {
                op: UnaryOperator::Minus,
                expr,
            } => matches!(
                **expr,
                AstExpr::Value(ast::ValueWithSpan {
                    value: AstValue::Number(..),
                    ..
                })
            ),
            _ => false,
        }
}

/// `EXTRACT(EPOCH FROM now())::int`, `now()` alone or in parentheses: the one
/// DEFAULT expression DOOMbench declares (`players.last_ammo_refill`). Other
/// expressions stay refused.
fn is_epoch_now_int(expr: &AstExpr) -> bool {
    let AstExpr::Cast {
        kind: ast::CastKind::DoubleColon,
        expr,
        data_type: AstDataType::Int(None) | AstDataType::Integer(None) | AstDataType::Int4(None),
        format: None,
    } = expr
    else {
        return false;
    };
    let AstExpr::Extract {
        field: ast::DateTimeField::Epoch,
        expr,
        ..
    } = &**expr
    else {
        return false;
    };
    match &**expr {
        AstExpr::Nested(inner) => is_now_call(inner),
        other => is_now_call(other),
    }
}

/// `now()` with no arguments (the only function a DEFAULT may call).
fn is_now_call(expr: &AstExpr) -> bool {
    let AstExpr::Function(func) = expr else {
        return false;
    };
    object_name_to_string(&func.name).eq_ignore_ascii_case("now")
        && matches!(&func.args, ast::FunctionArguments::List(list) if list.args.is_empty())
        && func.over.is_none()
        && func.filter.is_none()
}

/// `INSERT` fields the binder does not read. Exhaustive destructure, as for
/// CREATE TABLE. `into` and `table` are only optional keywords (`INSERT INTO
/// TABLE t`) and change nothing; `table`, `columns` and `source` are read
/// by `bind_insert`.
fn refuse_unread_insert_clauses(ins: &ast::Insert) -> Result<()> {
    let ast::Insert {
        or,
        ignore,
        into: _,
        table: _,
        table_alias,
        columns: _,
        overwrite,
        source: _,
        assignments,
        partitioned,
        after_columns,
        has_table_keyword: _,
        on: _,
        returning,
        replace_into,
        priority,
        insert_alias,
        settings,
        format_clause,
    } = ins;
    refuse_present(&[
        (or.is_some(), "INSERT OR ..."),
        (*ignore, "INSERT IGNORE"),
        (table_alias.is_some(), "an alias on the INSERT target"),
        (*overwrite, "INSERT OVERWRITE"),
        (
            partitioned.is_some() || !after_columns.is_empty(),
            "INSERT ... PARTITION",
        ),
        (returning.is_some(), "INSERT ... RETURNING"),
        (*replace_into, "REPLACE INTO"),
        (priority.is_some(), "an INSERT priority"),
        (insert_alias.is_some(), "an INSERT row alias"),
        (!assignments.is_empty(), "INSERT ... SET"),
        (settings.is_some(), "INSERT ... SETTINGS"),
        (format_clause.is_some(), "INSERT ... FORMAT"),
    ])
}

/// The query behind `INSERT ... <source>`. Only a plain `VALUES` list is read;
/// every other part of the query (and `INSERT ... SELECT`, which a later task
/// builds) is refused, so `VALUES (1), (2) LIMIT 0` cannot insert both rows.
fn refuse_unread_insert_source(q: &Query) -> Result<()> {
    let Query {
        with,
        body,
        order_by,
        limit,
        limit_by,
        offset,
        fetch,
        locks,
        for_clause,
        settings,
        format_clause,
    } = q;
    refuse_present(&[
        (with.is_some(), "WITH on an INSERT source"),
        (order_by.is_some(), "ORDER BY on an INSERT source"),
        (
            limit.is_some() || !limit_by.is_empty(),
            "LIMIT on an INSERT source",
        ),
        (offset.is_some(), "OFFSET on an INSERT source"),
        (fetch.is_some(), "FETCH on an INSERT source"),
        (!locks.is_empty(), "FOR UPDATE/SHARE on an INSERT source"),
        (
            for_clause.is_some() || settings.is_some() || format_clause.is_some(),
            "FOR / SETTINGS / FORMAT on an INSERT source",
        ),
    ])?;
    match &**body {
        // Each row is bound expression by expression in `bind_insert`.
        SetExpr::Values(Values {
            explicit_row,
            rows: _,
        }) => refuse_present(&[(*explicit_row, "ROW in VALUES")]),
        _ => Err(refused("INSERT ... SELECT (or any non-VALUES source)")),
    }
}

/// The empty table name is the binder's marker for a SELECT without FROM, so
/// a table or alias written as `""` must never reach the planner. Postgres
/// refuses it too ("zero-length delimited identifier").
fn refuse_empty_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(Error::SqlParse(
            "binder: zero-length delimited identifier".into(),
        ));
    }
    Ok(())
}

fn object_name_to_string(n: &ObjectName) -> String {
    n.0.iter()
        .map(|part| name_part(part).value.as_str())
        .collect::<Vec<_>>()
        .join(".")
}

/// The names of a table alias' column list, `AS t(a, b)`. A column type in
/// the list (`AS t(a INT)`, for table functions) is not read, so it is refused.
fn alias_column_names(columns: &[ast::TableAliasColumnDef]) -> Result<Vec<ast::Ident>> {
    columns
        .iter()
        .map(
            |ast::TableAliasColumnDef { name, data_type }| match data_type {
                None => Ok(name.clone()),
                Some(_) => Err(refused("a column type in a table alias")),
            },
        )
        .collect()
}

/// The text of `DATE '...'`. sqlparser 0.55 reads any literal after a type
/// name (`DATE 5`); 0.50 took only a quoted string and failed on the rest, so
/// the rest is refused here.
fn typed_string_text(value: &AstValue) -> Result<&str> {
    match value {
        AstValue::SingleQuotedString(s)
        | AstValue::EscapedStringLiteral(s)
        | AstValue::UnicodeStringLiteral(s) => Ok(s),
        other => Err(Error::SqlParse(format!(
            "binder: a typed literal needs a quoted string, got {other}"
        ))),
    }
}

/// The identifier of one part of a dotted name (the only kind of part).
fn name_part(part: &ast::ObjectNamePart) -> &ast::Ident {
    match part {
        ast::ObjectNamePart::Identifier(ident) => ident,
    }
}

/// Resolve `name` against THIS scope's tables only. `Ok(Some(idx))` on a unique
/// local hit, `Ok(None)` on no local hit (the caller decides: correlated, or a
/// genuine miss), `Err` on ambiguity across joined tables.
fn local_column_index(scope: &Scope, name: &str) -> Result<Option<usize>> {
    let mut hits: Vec<usize> = Vec::new();
    for t in &scope.tables {
        if let Some(local) = t.schema.columns.iter().position(|c| c.name == name) {
            hits.push(t.column_offset + local);
        }
    }
    match hits.len() {
        0 => Ok(None),
        1 => Ok(Some(hits[0])),
        _ => Err(Error::SqlParse(format!(
            "column '{}' is ambiguous across joined tables — qualify it (e.g. `t.{}`)",
            name, name
        ))),
    }
}

/// Resolve an unqualified column name to a tuple-global index — for NON-
/// expression positions (GROUP BY / ORDER BY / aggregate argument) that have no
/// `OuterRef` to bind to. A correlated reference there is a loud refusal (it is
/// legal only in a WHERE/ON comparison — see `resolve_ref`).
fn column_index(scope: &Scope, name: &str) -> Result<usize> {
    if let Some(idx) = local_column_index(scope, name)? {
        return Ok(idx);
    }
    if scope.correlated_columns.iter().any(|c| c.name == name) {
        return Err(Error::SqlParse(format!(
            "correlated reference to column '{}' is only supported in a WHERE/ON comparison, \
             not in this position",
            name
        )));
    }
    let names: Vec<String> = scope.tables.iter().map(|t| t.table_name.clone()).collect();
    Err(Error::SqlParse(format!(
        "column '{}' not found in scope (tables: {:?})",
        name, names
    )))
}

/// Resolve a qualified column reference (`table_or_alias.col`) to a tuple-global
/// index — the NON-expression-position mirror of `column_index`.
fn column_index_qualified(scope: &Scope, qualifier: &str, name: &str) -> Result<usize> {
    if let Some(idx) = local_column_index_qualified(scope, qualifier, name)? {
        return Ok(idx);
    }
    if scope
        .correlated_columns
        .iter()
        .any(|c| c.qualifier == qualifier)
    {
        return Err(Error::SqlParse(format!(
            "correlated reference to column '{}.{}' is only supported in a WHERE/ON comparison, \
             not in this position",
            qualifier, name
        )));
    }
    Err(qualifier_not_in_scope(scope, qualifier))
}

/// The error for a qualifier no scope resolves. Postgres names the case where
/// it is the own name of an aliased local table.
fn qualifier_not_in_scope(scope: &Scope, qualifier: &str) -> Error {
    if scope
        .tables
        .iter()
        .any(|t| t.alias.is_some() && t.table_name == qualifier)
    {
        return Error::SqlParse(format!(
            "invalid reference to FROM-clause entry for table \"{qualifier}\""
        ));
    }
    Error::SqlParse(format!("table or alias '{}' not in FROM scope", qualifier))
}

/// Resolve `qualifier.name` against THIS scope's tables only. `Ok(Some(idx))` on
/// a hit, `Ok(None)` when the qualifier names no local relation, `Err` when the
/// qualifier IS local but lacks the column.
fn local_column_index_qualified(
    scope: &Scope,
    qualifier: &str,
    name: &str,
) -> Result<Option<usize>> {
    for t in &scope.tables {
        // Postgres: a table with an alias is reachable only by its alias; its
        // own name then names nothing here (an outer scope may still hold it).
        let matches_qualifier = t.alias.as_deref().unwrap_or(&t.table_name) == qualifier;
        if matches_qualifier {
            let local = t
                .schema
                .columns
                .iter()
                .position(|c| c.name == name)
                .ok_or_else(|| {
                    Error::SqlParse(format!(
                        "column '{}' not found in table '{}'",
                        name, qualifier
                    ))
                })?;
            return Ok(Some(t.column_offset + local));
        }
    }
    Ok(None)
}

/// Resolve an unqualified column reference in an EXPRESSION position (WHERE / ON
/// / a compare operand). A local hit binds to `Column`; a miss the IMMEDIATE
/// enclosing scope resolves binds to `OuterRef` (H4c, recording the outer
/// index); a miss only an outer-outer scope resolves is the multi-level refusal;
/// any other miss is "column not found".
fn resolve_ref(scope: &Scope, name: &str) -> Result<Expression> {
    if let Some(idx) = local_column_index(scope, name)? {
        return Ok(Expression::Column(idx));
    }
    let matches: Vec<&OuterColumn> = scope
        .correlated_columns
        .iter()
        .filter(|c| c.name == name)
        .collect();
    resolve_correlated_ref(scope, &matches, name)
}

/// Resolve a qualified column reference (`qualifier.name`) in an EXPRESSION
/// position — the qualified mirror of `resolve_ref`.
fn resolve_ref_qualified(scope: &Scope, qualifier: &str, name: &str) -> Result<Expression> {
    if let Some(idx) = local_column_index_qualified(scope, qualifier, name)? {
        return Ok(Expression::Column(idx));
    }
    // Not local. If the qualifier names no enclosing relation at all it is a
    // typo (never a correlation misdiagnosis — keyed on the qualifier).
    if !scope
        .correlated_columns
        .iter()
        .any(|c| c.qualifier == qualifier)
    {
        return Err(qualifier_not_in_scope(scope, qualifier));
    }
    let display = format!("{}.{}", qualifier, name);
    let matches: Vec<&OuterColumn> = scope
        .correlated_columns
        .iter()
        .filter(|c| c.qualifier == qualifier && c.name == name)
        .collect();
    if matches.is_empty() {
        return Err(Error::SqlParse(format!(
            "column '{}' not found in outer relation '{}'",
            name, qualifier
        )));
    }
    resolve_correlated_ref(scope, &matches, &display)
}

/// Turn a set of enclosing-scope candidate columns for one reference into an
/// `OuterRef` (H4c) or a loud refusal. Exactly one LEVEL-1 candidate →
/// `OuterRef` (recording its outer index); no level-1 but a level-≥2 candidate →
/// the multi-level refusal; more than one level-1 → an ambiguous correlated
/// reference; none at all → "column not found".
fn resolve_correlated_ref(
    scope: &Scope,
    matches: &[&OuterColumn],
    display: &str,
) -> Result<Expression> {
    let level1: Vec<&&OuterColumn> = matches.iter().filter(|c| c.level == 1).collect();
    match level1.len() {
        1 => {
            let slot = scope.record_outer_ref(level1[0].outer_index);
            Ok(Expression::OuterRef {
                slot,
                ty: level1[0].ty,
            })
        }
        0 => {
            if matches.iter().any(|c| c.level >= 2) {
                Err(Error::SqlParse(format!(
                    "multi-level correlation not supported: '{}' refers to a query more than one \
                     level out",
                    display
                )))
            } else {
                Err(Error::SqlParse(format!(
                    "column '{}' not found in scope",
                    display
                )))
            }
        }
        _ => Err(Error::SqlParse(format!(
            "correlated column '{}' is ambiguous across outer relations — qualify it",
            display
        ))),
    }
}

/// Bind SELECT items into `(projection, aggregates, select_list)`.
///
/// - `projection` (H1 meaning): grouped → the group keys in
///   first-appearance order; ungrouped bare-only list → the projected
///   columns; ungrouped with any computed item → EMPTY (the `Compute`
///   built from `select_list` replaces the Projection).
/// - `aggregates`: aggregate specs extracted from the items, deduped by
///   `PartialEq`, in first-encounter order.
/// - `select_list` (H2b): the display row — one `Expression` per item, or
///   EMPTY when the display is the identity over its coordinate space (the
///   zero-churn invariant; see `LogicalPlan::Select`). Space follows the
///   aggregate rule: input tuple when unaggregated, aggregate output row
///   (keys ++ aggregates) otherwise.
///
/// A query is *aggregated* iff a GROUP BY clause is present or any item
/// contains an aggregate call. The two regimes bind separately: the
/// aggregated path resolves items into aggregate-output coordinates; the
/// unaggregated path binds items straight against the input scope.
///
/// The fourth return value (H4a step 1) captures each item's explicit `AS`
/// alias — `Some(name)` overrides the derived-table schema's default column
/// name for that item, `None` keeps it. It is positionally aligned with the
/// output columns (one per item, in item order) in every non-wildcard case;
/// empty for `SELECT *`. Top-level queries ignore it (their output naming is
/// unchanged); only derived tables consume it.
fn bind_select_items<E: StorageEngine>(
    scope: &Scope,
    items: &[ast::SelectItem],
    group_cols: &[usize],
    ctx: &mut SubqueryCtx<E>,
) -> Result<BoundSelectItems> {
    // Single Wildcard → SELECT * (columns keep their catalog names, so no
    // aliases to capture).
    if items.len() == 1 && matches!(items[0], ast::SelectItem::Wildcard(_)) {
        if scope.tables.is_empty() {
            return Err(Error::SqlParse(
                "binder: SELECT * with no tables specified is not valid".into(),
            ));
        }
        // A table with a hidden row key must not show it: list the visible
        // columns (the hidden one is always last, so positions are unchanged).
        let visible: Vec<usize> = scope
            .tables
            .iter()
            .flat_map(|t| {
                t.schema
                    .columns
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| !c.is_hidden())
                    .map(move |(i, _)| t.column_offset + i)
            })
            .collect();
        let hides_a_column = scope
            .tables
            .iter()
            .any(|t| t.schema.columns.iter().any(|c| c.is_hidden()));
        if hides_a_column {
            let aliases = vec![None; visible.len()];
            return Ok((visible, Vec::new(), Vec::new(), aliases));
        }
        return Ok((Vec::new(), Vec::new(), Vec::new(), Vec::new()));
    }

    // Unwrap each item to its expression, capturing its `AS` alias alongside.
    let mut exprs: Vec<&AstExpr> = Vec::with_capacity(items.len());
    let mut aliases: Vec<Option<String>> = Vec::with_capacity(items.len());
    for it in items {
        match it {
            ast::SelectItem::UnnamedExpr(e) => {
                exprs.push(e);
                aliases.push(None);
            }
            ast::SelectItem::ExprWithAlias { expr, alias } => {
                exprs.push(expr);
                aliases.push(Some(alias.value.clone()));
            }
            other => {
                return Err(Error::SqlParse(format!(
                    "binder: projection item shape unsupported: {:?}",
                    other
                )))
            }
        }
    }

    let aggregated = !group_cols.is_empty() || exprs.iter().any(|e| expr_contains_aggregate(e));
    let (projection, aggregates, select_list) = if aggregated {
        bind_select_items_grouped(scope, &exprs, group_cols, ctx)?
    } else {
        bind_select_items_ungrouped(scope, &exprs, ctx)?
    };
    Ok((projection, aggregates, select_list, aliases))
}

/// Unaggregated display: bind each item against the input scope. A list of
/// only bare columns keeps today's projection path (a `Projection` selects
/// / reorders them, `select_list` empty — zero churn, including pure
/// reorderings like `SELECT b, a`). Any computed item switches to the
/// `Compute` path: `projection` empty, `select_list` carries every item in
/// input coordinates.
fn bind_select_items_ungrouped<E: StorageEngine>(
    scope: &Scope,
    exprs: &[&AstExpr],
    ctx: &mut SubqueryCtx<E>,
) -> Result<(Vec<usize>, Vec<AggregateSpec>, Vec<Expression>)> {
    let bound: Vec<Expression> = exprs
        .iter()
        .map(|e| bind_expression(scope, (*e).clone(), ctx))
        .collect::<Result<Vec<_>>>()?;
    if bound.iter().all(|e| matches!(e, Expression::Column(_))) {
        let projection = bound
            .iter()
            .map(|e| match e {
                Expression::Column(i) => *i,
                _ => unreachable!("guarded by the all-Column check above"),
            })
            .collect();
        Ok((projection, Vec::new(), Vec::new()))
    } else {
        Ok((Vec::new(), Vec::new(), bound))
    }
}

/// Aggregated display, in two passes. Pass 1 collects the top-level
/// bare-column items — the group keys, first-appearance order — into
/// `projection`; the aggregate output row is exactly these keys followed
/// by the aggregates, so a key's output position is its index in
/// `projection`. Pass 2 binds every item into that output space,
/// extracting aggregate calls into `aggregates` (deduped) and resolving
/// each bare column — wherever it appears — to its key position (a non-key
/// column errors). An identity display (keys then aggregates, in order)
/// elides to an empty `select_list`. Two passes so pass 2's key lookups see
/// the complete key set regardless of display order (`SELECT COUNT(*),
/// region`).
fn bind_select_items_grouped<E: StorageEngine>(
    scope: &Scope,
    exprs: &[&AstExpr],
    group_cols: &[usize],
    ctx: &mut SubqueryCtx<E>,
) -> Result<(Vec<usize>, Vec<AggregateSpec>, Vec<Expression>)> {
    // Pass 1: group keys = the top-level bare-column items, deduped, then the
    // GROUP BY columns the SELECT list does not show (the display drops them).
    let mut projection: Vec<usize> = Vec::new();
    for e in exprs {
        if let Some(col) = as_bare_column(scope, e)? {
            if !projection.contains(&col) {
                projection.push(col);
            }
        }
    }
    for &col in group_cols {
        if !projection.contains(&col) {
            projection.push(col);
        }
    }
    // Pass 2: bind each item into aggregate-output coordinates.
    let mut aggregates: Vec<AggregateSpec> = Vec::new();
    let mut select_list: Vec<Expression> = Vec::with_capacity(exprs.len());
    for e in exprs {
        select_list.push(bind_output_expr(
            scope,
            e,
            &projection,
            &mut aggregates,
            ctx,
        )?);
    }
    if select_list.len() == projection.len() + aggregates.len()
        && is_identity_select_list(&select_list)
    {
        select_list.clear();
    }
    Ok((projection, aggregates, select_list))
}

/// The tuple-global column index if `e` is a plain column reference
/// (`Identifier` or two-part `CompoundIdentifier`), else `None`. `Err` only
/// when it *is* a column shape but names an unknown column.
fn as_bare_column(scope: &Scope, e: &AstExpr) -> Result<Option<usize>> {
    match e {
        AstExpr::Identifier(ident) => Ok(Some(column_index(scope, &ident.value)?)),
        AstExpr::CompoundIdentifier(parts) if parts.len() == 2 => Ok(Some(column_index_qualified(
            scope,
            &parts[0].value,
            &parts[1].value,
        )?)),
        // A parenthesized column is still a bare column: unwrap so pass 1
        // registers `(region)` as a group key (matching `bind_output_expr`,
        // `bind_having_predicate`, `bind_expression`, and `bind_predicate`,
        // which all unwrap `Nested` before resolving columns).
        AstExpr::Nested(inner) => as_bare_column(scope, inner),
        _ => Ok(None),
    }
}

/// The column types of the aggregate output row (keys, then aggregates). It
/// stops at the first aggregate it cannot type: later slots read as unknown.
fn output_row_types(
    scope: &Scope,
    projection: &[usize],
    aggregates: &[AggregateSpec],
) -> Vec<ColumnType> {
    let input_types = scope_column_types(scope);
    let mut types: Vec<ColumnType> = projection.iter().map(|&col| input_types[col]).collect();
    for aggregate in aggregates {
        match aggregate.output_type(&input_types) {
            Ok(ty) => types.push(ty),
            Err(_) => break,
        }
    }
    types
}

/// Bind one SELECT item into aggregate-output coordinates. Aggregate calls
/// are extracted into `aggregates` (deduped by `PartialEq`) and referenced
/// by their output slot (`projection.len()` + position); bare columns
/// resolve to their group-key position; arithmetic recurses.
fn bind_output_expr<E: StorageEngine>(
    scope: &Scope,
    e: &AstExpr,
    projection: &[usize],
    aggregates: &mut Vec<AggregateSpec>,
    ctx: &mut SubqueryCtx<E>,
) -> Result<Expression> {
    if matches!(e, AstExpr::Function(f) if f.over.is_some()) {
        return Err(Error::SqlParse(WINDOW_BESIDE_GROUPING.into()));
    }
    if let Some((name, args)) = scalar_call_parts(e)? {
        let bound = args
            .iter()
            .map(|a| bind_output_expr(scope, a, projection, aggregates, ctx))
            .collect::<Result<Vec<_>>>()?;
        // The output row is the group keys, then the aggregates.
        let input_types = scope_column_types(scope);
        let mut output_types: Vec<ColumnType> =
            projection.iter().map(|&col| input_types[col]).collect();
        for aggregate in aggregates.iter() {
            output_types.push(aggregate.output_type(&input_types)?);
        }
        return bind_call(&name, bound, &output_types);
    }
    match e {
        AstExpr::Function(func) => {
            let spec = bind_aggregate_function(scope, func, ctx.binder)?;
            let pos = match aggregates.iter().position(|a| *a == spec) {
                Some(pos) => pos,
                None => {
                    aggregates.push(spec);
                    aggregates.len() - 1
                }
            };
            Ok(Expression::Column(projection.len() + pos))
        }
        AstExpr::Identifier(_) | AstExpr::CompoundIdentifier(_) => {
            let col = as_bare_column(scope, e)?.ok_or_else(|| {
                Error::SqlParse(format!("binder: unsupported column reference: {:?}", e))
            })?;
            match projection.iter().position(|&p| p == col) {
                Some(pos) => Ok(Expression::Column(pos)),
                None => Err(Error::SqlParse(format!(
                    "binder: column '{}' must be a group key",
                    column_name_at(scope, col)
                ))),
            }
        }
        // A boolean form over keys and aggregates: the HAVING binder resolves
        // operands into the aggregate output row.
        form if is_boolean_form(form) => {
            let pred = bind_having_predicate(scope, form.clone(), projection, aggregates, ctx)?;
            Ok(Expression::Predicate(Box::new(pred)))
        }
        AstExpr::BinaryOp { left, op, right } => {
            let arith_op = map_arith_op(op)?;
            let l = bind_output_expr(scope, left, projection, aggregates, ctx)?;
            let r = bind_output_expr(scope, right, projection, aggregates, ctx)?;
            // The same literal alignment as the plain binder, over the types of
            // the output row. `align_target` leaves Mul and Div on a Decimal
            // alone, so TPC-H Q14's `100.00 * SUM(x) / SUM(y)` is unchanged.
            let types = output_row_types(scope, projection, aggregates);
            let (l, r) = align_operands(&types, arith_op, l, r)?;
            Ok(Expression::BinaryOp {
                op: arith_op,
                left: Box::new(l),
                right: Box::new(r),
            })
        }
        AstExpr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => match &**expr {
            AstExpr::Value(ast::ValueWithSpan {
                value: AstValue::Number(n, _),
                ..
            }) => Ok(Expression::Literal(ast_value_to_value_unconstrained(
                AstValue::Number(format!("-{}", n), false),
            )?)),
            other => {
                let inner = bind_output_expr(scope, other, projection, aggregates, ctx)?;
                negate(&output_row_types(scope, projection, aggregates), inner)
            }
        },
        // A parameter is not a literal: bind it as `bind_expression` does.
        AstExpr::Value(ast::ValueWithSpan {
            value: AstValue::Placeholder(_),
            ..
        }) => bind_expression(scope, e.clone(), ctx),
        AstExpr::Value(v) => Ok(Expression::Literal(ast_value_to_value_unconstrained(
            v.value.clone(),
        )?)),
        AstExpr::Cast {
            kind,
            expr,
            data_type,
            format,
        } => {
            let to = cast_target_type(kind, data_type, format.is_some())?;
            let input = cast_input_literal(
                bind_output_expr(scope, expr, projection, aggregates, ctx)?,
                &to,
            );
            // The output row is the group keys, then the aggregates; type it so
            // an unsupported pair (`CAST(SUM(x) AS DATE)`) is refused at bind.
            let input_types = scope_column_types(scope);
            let mut output_types: Vec<ColumnType> =
                projection.iter().map(|&col| input_types[col]).collect();
            for aggregate in aggregates.iter() {
                // An untypable aggregate keeps its own error for later.
                match aggregate.output_type(&input_types) {
                    Ok(ty) => output_types.push(ty),
                    Err(_) => {
                        return Ok(Expression::Cast {
                            to,
                            input: Box::new(input),
                        })
                    }
                }
            }
            check_cast_source(&input, &output_types, &to)?;
            Ok(Expression::Cast {
                to,
                input: Box::new(input),
            })
        }
        AstExpr::Nested(inner) => bind_output_expr(scope, inner, projection, aggregates, ctx),
        // An uncorrelated scalar subquery is a statement constant, legal over
        // the aggregate output row. A correlated one would read the outer row
        // from that row's coordinates, which hold keys and aggregates only.
        AstExpr::Subquery(q) => {
            let value = bind_scalar_subquery_value(scope, (**q).clone(), ctx)?;
            if expr_contains_correlated(&value) {
                return Err(refused(
                    "a correlated subquery in an aggregated SELECT list",
                ));
            }
            Ok(value)
        }
        other => Err(Error::SqlParse(format!(
            "binder: SELECT item shape unsupported: {:?}",
            other
        ))),
    }
}

/// True if an AST expression contains an aggregate call anywhere — the
/// signal (with a GROUP BY clause) that a query is aggregated. Only
/// aggregate-named functions count; unsupported non-aggregate functions are
/// rejected later by binding.
fn expr_contains_aggregate(e: &AstExpr) -> bool {
    match e {
        AstExpr::Function(func) if is_aggregate_name(&object_name_to_string(&func.name)) => true,
        AstExpr::BinaryOp { left, right, .. } => {
            expr_contains_aggregate(left) || expr_contains_aggregate(right)
        }
        AstExpr::UnaryOp { expr, .. } | AstExpr::Cast { expr, .. } => expr_contains_aggregate(expr),
        AstExpr::IsNull(inner) | AstExpr::IsNotNull(inner) => expr_contains_aggregate(inner),
        AstExpr::Nested(inner) => expr_contains_aggregate(inner),
        other => match scalar_call_parts(other) {
            Ok(Some((_, args))) => args.iter().any(expr_contains_aggregate),
            _ => false,
        },
    }
}

/// EXISTS observes only whether a row exists (DB-01b D4). Without LIMIT,
/// OFFSET, DISTINCT, GROUP BY or HAVING, a select list and an ORDER BY that
/// hold no aggregate, window, subquery or unbound parameter decide nothing,
/// so they are dropped before binding (Postgres does not evaluate them either:
/// `EXISTS (SELECT 10 / q AS x ... ORDER BY x)` over a zero must not fail).
/// Any other shape is left exactly as written. `params_known` is true under
/// `bind_with_params`, where a placeholder is a value. Returns whether it
/// pruned.
fn prune_exists_query(q: &mut Query, params_known: bool) -> bool {
    if q.limit.is_some() || q.offset.is_some() || q.fetch.is_some() {
        return false;
    }
    let SetExpr::Select(select) = q.body.as_mut() else {
        return false;
    };
    let ungrouped =
        matches!(&select.group_by, ast::GroupByExpr::Expressions(keys, _) if keys.is_empty());
    if select.distinct.is_some() || select.having.is_some() || !ungrouped {
        return false;
    }
    let mut dropped: Vec<&AstExpr> = Vec::new();
    for item in &select.projection {
        match item {
            ast::SelectItem::UnnamedExpr(e) | ast::SelectItem::ExprWithAlias { expr: e, .. } => {
                dropped.push(e)
            }
            ast::SelectItem::QualifiedWildcard(..) | ast::SelectItem::Wildcard(_) => {}
        }
    }
    if let Some(order_by) = &q.order_by {
        dropped.extend(order_keys(order_by).iter().map(|o| &o.expr));
    }
    // `SELECT *` without ORDER BY computes nothing; the plan stays as it is.
    if dropped.is_empty() || !dropped.iter().all(|e| inert_in_exists(e, params_known)) {
        return false;
    }
    select.projection = vec![ast::SelectItem::UnnamedExpr(AstExpr::value(
        AstValue::Number("1".into(), false),
    ))];
    q.order_by = None;
    true
}

/// Can `e` be dropped from an EXISTS without changing what the statement
/// means? Read from the expression's tokens, not by walking the AST: a token
/// scan cannot miss a node kind, so it errs only on the side of keeping. An
/// aggregate or window call changes how many rows there are, a subquery or an
/// unbound placeholder must still be bound (and refused).
fn inert_in_exists(e: &AstExpr, params_known: bool) -> bool {
    use sqlparser::dialect::GenericDialect;
    use sqlparser::keywords::Keyword;
    use sqlparser::tokenizer::{Token, Tokenizer};
    let text = e.to_string();
    let Ok(tokens) = Tokenizer::new(&GenericDialect {}, &text).tokenize() else {
        return false;
    };
    let mut significant = tokens
        .iter()
        .filter(|t| !matches!(t, Token::Whitespace(_)))
        .peekable();
    while let Some(token) = significant.next() {
        let keep = match token {
            Token::Placeholder(_) => !params_known,
            Token::Word(w) => {
                matches!(w.keyword, Keyword::SELECT | Keyword::OVER)
                    || (is_aggregate_name(&w.value)
                        && matches!(significant.peek(), Some(Token::LParen)))
            }
            _ => false,
        };
        if keep {
            return false;
        }
    }
    true
}

/// The function names the binder treats as aggregates.
fn is_aggregate_name(name: &str) -> bool {
    matches!(
        name.to_uppercase().as_str(),
        "COUNT" | "SUM" | "MIN" | "MAX" | "AVG" | "STRING_AGG" | "BOOL_AND" | "BOOL_OR"
    )
}

/// A `select_list` that is exactly `[Column(0), Column(1), …, Column(n-1)]`
/// — the identity display over its coordinate space — elides to empty (the
/// zero-churn invariant): the plan then reproduces the pre-H2b shape (bare
/// projection, or keys-then-aggregates straight out of the aggregate).
fn is_identity_select_list(list: &[Expression]) -> bool {
    list.iter()
        .enumerate()
        .all(|(i, e)| matches!(e, Expression::Column(c) if *c == i))
}

/// Reverse of `column_index`: the display name of joined-tuple position
/// `idx`, for error messages. Positions come from successful binding, so
/// out-of-range is a binder bug.
fn column_name_at(scope: &Scope, idx: usize) -> String {
    for t in &scope.tables {
        if idx >= t.column_offset && idx < t.column_offset + t.schema.columns.len() {
            return t.schema.columns[idx - t.column_offset].name.clone();
        }
    }
    unreachable!("column_name_at: {} out of scope", idx)
}

/// Resolve an ORDER BY / HAVING operand into the aggregate OUTPUT row
/// (keys ++ aggregates): a plain column must be a group key (→ its
/// position in `projection`); an aggregate call must match a SELECT-list
/// spec (→ `projection.len()` + its position).
fn resolve_aggregate_output_column<E: StorageEngine>(
    scope: &Scope,
    e: &AstExpr,
    projection: &[usize],
    aggregates: &mut Vec<AggregateSpec>,
    binder: &Binder<E>,
) -> Result<usize> {
    match e {
        AstExpr::Function(func) => {
            let spec = bind_aggregate_function(scope, func, binder)?;
            // An aggregate the SELECT list does not display is still legal in
            // HAVING / ORDER BY: compute it (append to the aggregate row) and
            // reference its slot; the caller projects trailing computed-only
            // aggregates back out.
            let pos = match aggregates.iter().position(|a| *a == spec) {
                Some(pos) => pos,
                None => {
                    aggregates.push(spec);
                    aggregates.len() - 1
                }
            };
            Ok(projection.len() + pos)
        }
        other => {
            let input_col = resolve_column_expr(scope, other)?;
            match projection.iter().position(|&p| p == input_col) {
                Some(pos) => Ok(pos),
                None => Err(Error::SqlParse(format!(
                    "binder: column '{}' in ORDER BY/HAVING must be a group key",
                    column_name_at(scope, input_col)
                ))),
            }
        }
    }
}

/// Bind a HAVING predicate over the aggregate output row. Mirrors
/// `bind_predicate`'s shape (And/Or/Not over comparisons) but resolves
/// operands through `resolve_aggregate_output_column` — the input scope
/// no longer exists above the aggregate.
fn bind_having_predicate<E: StorageEngine>(
    scope: &Scope,
    e: AstExpr,
    projection: &[usize],
    aggregates: &mut Vec<AggregateSpec>,
    ctx: &mut SubqueryCtx<E>,
) -> Result<Predicate> {
    match e {
        AstExpr::BinaryOp { left, op, right } => match op {
            BinaryOperator::And => {
                let l = bind_having_predicate(scope, *left, projection, aggregates, ctx)?;
                let r = bind_having_predicate(scope, *right, projection, aggregates, ctx)?;
                Ok(Predicate::And(Box::new(l), Box::new(r)))
            }
            BinaryOperator::Or => {
                let l = bind_having_predicate(scope, *left, projection, aggregates, ctx)?;
                let r = bind_having_predicate(scope, *right, projection, aggregates, ctx)?;
                Ok(Predicate::Or(Box::new(l), Box::new(r)))
            }
            cmp => {
                let cmp_op = map_compare_op(&cmp)?;
                let l = bind_having_operand(scope, *left, projection, aggregates, ctx)?;
                let r = bind_having_operand(scope, *right, projection, aggregates, ctx)?;
                let types = output_row_types(scope, projection, aggregates);
                let (l, r) = adopt_untyped(&types, l, r, Context::Compare)?;
                check_comparable(&types, cmp_op, &l, &r)?;
                Ok(Predicate::Compare {
                    op: cmp_op,
                    left: l,
                    right: r,
                })
            }
        },
        AstExpr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => {
            let inner = bind_having_predicate(scope, *expr, projection, aggregates, ctx)?;
            Ok(Predicate::Not(Box::new(inner)))
        }
        AstExpr::Nested(inner) => bind_having_predicate(scope, *inner, projection, aggregates, ctx),
        // IS [NOT] NULL over a key or aggregate; total, never UNKNOWN.
        AstExpr::IsNull(inner) => Ok(Predicate::IsNull(bind_having_operand(
            scope, *inner, projection, aggregates, ctx,
        )?)),
        AstExpr::IsNotNull(inner) => Ok(Predicate::Not(Box::new(Predicate::IsNull(
            bind_having_operand(scope, *inner, projection, aggregates, ctx)?,
        )))),
        other => Err(Error::SqlParse(format!(
            "binder: HAVING shape unsupported: {:?}",
            other
        ))),
    }
}

/// One comparison operand inside HAVING: a literal, an uncorrelated scalar
/// subquery (→ `SubqueryResult`, resolved by the session like a WHERE scalar),
/// or anything `resolve_aggregate_output_column` accepts. A CORRELATED scalar
/// in HAVING is a loud refusal — it would reference the outer row from the
/// aggregate-output coordinate space, which none of the target queries need.
fn bind_having_operand<E: StorageEngine>(
    scope: &Scope,
    e: AstExpr,
    projection: &[usize],
    aggregates: &mut Vec<AggregateSpec>,
    ctx: &mut SubqueryCtx<E>,
) -> Result<Expression> {
    match e {
        AstExpr::Value(ast::ValueWithSpan {
            value: AstValue::Placeholder(_),
            ..
        }) => bind_expression(scope, e, ctx),
        AstExpr::Value(v) => Ok(Expression::Literal(ast_value_to_value_unconstrained(
            v.value,
        )?)),
        AstExpr::Nested(inner) => bind_having_operand(scope, *inner, projection, aggregates, ctx),
        AstExpr::Subquery(q) => {
            let bound = ctx.binder.bind_scalar_subquery(*q, scope, ctx.depth)?;
            if !bound.outer_cols.is_empty() {
                return Err(Error::SqlParse(
                    "binder: correlated scalar subquery in HAVING is not supported".into(),
                ));
            }
            let slot = ctx.scalar_subqueries.len();
            ctx.scalar_subqueries.push(bound.plan);
            Ok(Expression::SubqueryResult(slot))
        }
        // A bare aggregate or key keeps its own errors; any other shape
        // (`CAST(SUM(x) AS INT)`, `SUM(x) + 1`) is an expression over keys
        // and aggregates, bound like a SELECT item.
        AstExpr::Function(_) | AstExpr::Identifier(_) | AstExpr::CompoundIdentifier(_)
            if is_aggregate_call(&e) || is_bare_column_expr(&e) =>
        {
            Ok(Expression::Column(resolve_aggregate_output_column(
                scope, &e, projection, aggregates, ctx.binder,
            )?))
        }
        other => bind_output_expr(scope, &other, projection, aggregates, ctx),
    }
}

/// Translate a sqlparser `Function` AST node into our `AggregateSpec`.
/// Supported: `COUNT(*)`, `COUNT(col)`, `COUNT(DISTINCT col)`,
/// `SUM(col)`, `MIN(col)`, `MAX(col)`, `AVG(col)`. Anything else is a
/// non-aggregate function call — we error rather than silently treating
/// it as a row-level expression (no scalar-function support yet).
fn bind_aggregate_function<E: StorageEngine>(
    scope: &Scope,
    func: &ast::Function,
    binder: &Binder<E>,
) -> Result<AggregateSpec> {
    let name = object_name_to_string(&func.name).to_uppercase();
    let (args, distinct, clauses) = match &func.args {
        ast::FunctionArguments::List(list) => {
            let distinct = matches!(
                list.duplicate_treatment,
                Some(ast::DuplicateTreatment::Distinct)
            );
            (&list.args, distinct, &list.clauses)
        }
        ast::FunctionArguments::None => {
            return Err(Error::SqlParse(format!(
                "binder: function '{}' with no argument list not supported",
                name
            )));
        }
        ast::FunctionArguments::Subquery(_) => {
            return Err(Error::SqlParse(format!(
                "binder: function '{}' with subquery argument not supported",
                name
            )));
        }
    };

    // Reject window-function modifiers (OVER), FILTER, WITHIN GROUP, etc.
    if func.over.is_some() {
        return Err(Error::SqlParse(format!(
            "binder: window functions ('{}' OVER ...) not supported",
            name
        )));
    }
    if func.filter.is_some() {
        return Err(Error::SqlParse(format!(
            "binder: FILTER clauses on '{}' not supported",
            name
        )));
    }

    if !func.within_group.is_empty() {
        return Err(Error::SqlParse(format!(
            "binder: WITHIN GROUP on '{}' not supported",
            name
        )));
    }

    match name.as_str() {
        "STRING_AGG" => bind_string_agg(scope, args, distinct, clauses, binder),
        "BOOL_AND" | "BOOL_OR" => {
            // Refuse what is not read: an ORDER BY inside the call cannot
            // change the answer, but its expression must not go unbound.
            if !clauses.is_empty() {
                return Err(Error::SqlParse(format!(
                    "{name}: ORDER BY and other clauses inside the call are not supported"
                )));
            }
            if distinct {
                return Err(Error::SqlParse(format!(
                    "{name}(DISTINCT ...) not supported"
                )));
            }
            let [ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(e))] = args.as_slice() else {
                return Err(Error::SqlParse(format!(
                    "{name} takes exactly one boolean argument"
                )));
            };
            let arg = bind_plain_expression(scope, e.clone(), binder, "an aggregate argument")?;
            Ok(if name == "BOOL_AND" {
                AggregateSpec::BoolAnd(arg)
            } else {
                AggregateSpec::BoolOr(arg)
            })
        }
        "COUNT" => {
            if args.len() != 1 {
                return Err(Error::SqlParse(
                    "COUNT takes exactly one argument (* or a column)".into(),
                ));
            }
            match &args[0] {
                ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Wildcard) => {
                    if distinct {
                        return Err(Error::SqlParse("COUNT(DISTINCT *) is not valid SQL".into()));
                    }
                    Ok(AggregateSpec::CountStar)
                }
                ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(e)) => {
                    let arg =
                        bind_plain_expression(scope, e.clone(), binder, "an aggregate argument")?;
                    Ok(AggregateSpec::Count { arg, distinct })
                }
                other => Err(Error::SqlParse(format!(
                    "binder: unsupported COUNT argument shape: {:?}",
                    other
                ))),
            }
        }
        "SUM" | "MIN" | "MAX" | "AVG" => {
            if distinct {
                return Err(Error::SqlParse(format!(
                    "{}(DISTINCT …) not supported (Phase 13 only handles COUNT(DISTINCT))",
                    name
                )));
            }
            if args.len() != 1 {
                return Err(Error::SqlParse(format!(
                    "{} takes exactly one column argument",
                    name
                )));
            }
            let arg = match &args[0] {
                ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(e)) => {
                    bind_plain_expression(scope, e.clone(), binder, "an aggregate argument")?
                }
                other => {
                    return Err(Error::SqlParse(format!(
                        "binder: unsupported {} argument shape: {:?}",
                        name, other
                    )));
                }
            };
            Ok(match name.as_str() {
                "SUM" => AggregateSpec::Sum(arg),
                "MIN" => AggregateSpec::Min(arg),
                "MAX" => AggregateSpec::Max(arg),
                "AVG" => AggregateSpec::Avg(arg),
                _ => unreachable!(),
            })
        }
        other => Err(Error::SqlParse(format!(
            "binder: unsupported function '{}'",
            other
        ))),
    }
}

/// `string_agg(value, delimiter [ORDER BY key [ASC|DESC], ...])`. The ORDER
/// BY keys are ordinary expressions over the input row. `DISTINCT`, NULLS
/// FIRST/LAST and any other clause (LIMIT, ON OVERFLOW) are refused.
fn bind_string_agg<E: StorageEngine>(
    scope: &Scope,
    args: &[ast::FunctionArg],
    distinct: bool,
    clauses: &[ast::FunctionArgumentClause],
    binder: &Binder<E>,
) -> Result<AggregateSpec> {
    if distinct {
        return Err(Error::SqlParse(
            "binder: string_agg(DISTINCT ...) is not supported".into(),
        ));
    }
    let [ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(value)), ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(delimiter))] =
        args
    else {
        return Err(Error::SqlParse(
            "string_agg takes exactly two arguments: a value and a delimiter".into(),
        ));
    };
    let mut order_by = Vec::new();
    for clause in clauses {
        let ast::FunctionArgumentClause::OrderBy(keys) = clause else {
            return Err(Error::SqlParse(format!(
                "binder: string_agg clause not supported: {clause}"
            )));
        };
        for key in keys {
            if key.options.nulls_first.is_some() {
                return Err(Error::SqlParse(
                    "binder: NULLS FIRST/LAST inside string_agg is not supported".into(),
                ));
            }
            let dir = if key.options.asc == Some(false) {
                OrderDir::Desc
            } else {
                OrderDir::Asc
            };
            order_by.push((
                bind_plain_expression(scope, key.expr.clone(), binder, "an aggregate argument")?,
                dir,
            ));
        }
    }
    Ok(AggregateSpec::StringAgg {
        arg: bind_plain_expression(scope, value.clone(), binder, "an aggregate argument")?,
        delimiter: bind_plain_expression(
            scope,
            delimiter.clone(),
            binder,
            "an aggregate argument",
        )?,
        order_by,
    })
}

/// Resolve an AST expression that must be a plain column reference to a
/// tuple-global index. Serves GROUP BY and ORDER BY keys (which are
/// column-only); aggregate arguments now bind through `bind_expression`.
fn resolve_column_expr(scope: &Scope, e: &AstExpr) -> Result<usize> {
    match e {
        AstExpr::Identifier(ident) => column_index(scope, &ident.value),
        AstExpr::CompoundIdentifier(parts) if parts.len() == 2 => {
            column_index_qualified(scope, &parts[0].value, &parts[1].value)
        }
        AstExpr::Nested(inner) => resolve_column_expr(scope, inner),
        other => Err(Error::SqlParse(format!(
            "binder: expected a plain column reference, got {:?}",
            other
        ))),
    }
}

/// Convert an INSERT VALUES expression into an `Expression`. Most cases
/// are literals (typed against the target column); placeholders become
/// `Expression::Parameter(i)` for prepared statements (P13.7).
fn insert_value_expr<E: StorageEngine>(
    binder: &Binder<E>,
    e: AstExpr,
    target_ty: &ColumnType,
) -> Result<Expression> {
    if let AstExpr::Value(ast::ValueWithSpan {
        value: AstValue::Placeholder(s),
        ..
    }) = &e
    {
        if let Some(rest) = s.strip_prefix('$') {
            let n: usize = rest
                .parse()
                .map_err(|err| Error::SqlParse(format!("invalid placeholder '{}': {}", s, err)))?;
            if n == 0 {
                return Err(Error::SqlParse(
                    "parameter placeholders are 1-based ($1, $2, …)".into(),
                ));
            }
            // A known value converts to the column's type now, with the
            // assignment rule; else once it is known (rule 5).
            if let Some(value) = binder.param_value(n) {
                return type_untyped(value?, *target_ty, Context::Assign).map(Expression::Literal);
            }
            return adopt(Expression::Parameter(n - 1), *target_ty, Context::Assign);
        }
        return Err(Error::SqlParse(
            "use $1, $2, … for parameter placeholders in INSERT VALUES".into(),
        ));
    }
    let is_literal = match &e {
        AstExpr::Value(_) | AstExpr::TypedString { .. } => true,
        AstExpr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => matches!(
            **expr,
            AstExpr::Value(ast::ValueWithSpan {
                value: AstValue::Number(..),
                ..
            })
        ),
        _ => false,
    };
    if is_literal {
        return literal_from_expr(e, target_ty).map(Expression::Literal);
    }
    // NOTE (DB-01a): a column-free expression (`PI()/3`, DOOMbench
    // schema.sql) binds in an empty scope and converts with the assignment
    // rule; `plan_insert` evaluates it once. A column reference fails to
    // resolve here, as in Postgres.
    let scope = Scope {
        tables: Vec::new(),
        correlated_columns: Vec::new(),
        outer_refs: RefCell::new(Vec::new()),
    };
    let bound = bind_plain_expression(&scope, e, binder, "an INSERT VALUES item")?;
    assign_to_column(&[], bound, *target_ty)
}

/// Convert an AST expression that must be a literal (used by INSERT VALUES).
fn literal_from_expr(e: AstExpr, target_ty: &ColumnType) -> Result<Value> {
    // A `DATE 'YYYY-MM-DD'` literal binds only against a Date target column.
    if let AstExpr::TypedString {
        data_type: AstDataType::Date,
        value,
    } = &e
    {
        let value = typed_string_text(value)?;
        if !matches!(target_ty, ColumnType::Date) {
            return Err(Error::SqlParse(format!(
                "binder: DATE literal '{value}' cannot bind to column type {target_ty:?}"
            )));
        }
        return Ok(Value::Date(parse_date_literal(value)?));
    }
    let inner = match e {
        AstExpr::Value(v) => v.value,
        // Unary minus on a number literal — handle `-5`.
        AstExpr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => match *expr {
            AstExpr::Value(ast::ValueWithSpan {
                value: AstValue::Number(n, _),
                ..
            }) => AstValue::Number(format!("-{}", n), false),
            other => {
                return Err(Error::SqlParse(format!(
                    "binder: VALUES literal expected, got -{:?}",
                    other
                )))
            }
        },
        other => {
            return Err(Error::SqlParse(format!(
                "binder: VALUES literal expected, got {:?}",
                other
            )))
        }
    };
    ast_value_to_value(inner, target_ty)
}

/// Map a sqlparser literal to our `Value`, coerced to `target_ty`.
fn ast_value_to_value(v: AstValue, target_ty: &ColumnType) -> Result<Value> {
    match (v, target_ty) {
        (AstValue::Null, _) => Ok(Value::Null),
        (AstValue::Boolean(b), ColumnType::Boolean) => Ok(Value::Boolean(b)),
        // A number converts to the column type; a value that does not fit is
        // an error (`integer out of range`, `numeric field overflow`). A quoted
        // literal is untyped: it parses as the column's type (rule 5).
        // Into a text column it is written out and must fit (assignment).
        (
            v @ AstValue::Number(..),
            ty @ (ColumnType::Int32
            | ColumnType::Int64
            | ColumnType::Decimal { .. }
            | ColumnType::Float8
            | ColumnType::Numeric
            | ColumnType::Varchar(_)
            | ColumnType::Char(_)),
        ) => type_untyped(ast_value_to_value_unconstrained(v)?, *ty, Context::Assign),
        (AstValue::SingleQuotedString(s), ty) => {
            type_untyped(Value::Varchar(s), *ty, Context::Assign)
        }
        (other_v, other_ty) => Err(Error::SqlParse(format!(
            "binder: cannot bind literal {:?} to column type {:?}",
            other_v, other_ty
        ))),
    }
}

/// `1.5e3` as `1500`, `15e-1` as `1.5`: the same digits with the point moved,
/// so the numeric keeps the scale Postgres gives it (`1.50e1` is `15.0`).
fn number_without_exponent(n: &str) -> Result<String> {
    let invalid = || Error::SqlParse(format!("binder: invalid number literal {n}"));
    let (mantissa, exponent) = n.split_once(['e', 'E']).ok_or_else(invalid)?;
    let (sign, mantissa) = match mantissa.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", mantissa),
    };
    let exponent: i64 = exponent.parse().map_err(|_| invalid())?;
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{whole}{fraction}");
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid());
    }
    // Beyond this the numeric cannot hold the value anyway (18 digits).
    if exponent.unsigned_abs() > 64 {
        return Err(Error::NumericOverflow(format!(
            "number literal {n} is out of range for this engine's numeric"
        )));
    }
    let point = whole.len() as i64 + exponent;
    let plain = if point <= 0 {
        format!("0.{}{digits}", "0".repeat(point.unsigned_abs() as usize))
    } else if point as usize >= digits.len() {
        format!("{digits}{}", "0".repeat(point as usize - digits.len()))
    } else {
        let (int, frac) = digits.split_at(point as usize);
        format!("{int}.{frac}")
    };
    Ok(format!("{sign}{plain}"))
}

/// Parse a decimal string ("123.45") at a target scale.
fn decimal_from_str(s: &str, scale: u8) -> Result<Decimal> {
    let (sign, body) = if let Some(rest) = s.strip_prefix('-') {
        (-1i128, rest)
    } else {
        (1i128, s)
    };
    let (int_part, frac_part) = match body.split_once('.') {
        Some((i, f)) => (i, f),
        None => (body, ""),
    };
    if frac_part.len() > scale as usize {
        return Err(Error::SqlParse(format!(
            "decimal literal '{}' has more fractional digits than scale {}",
            s, scale
        )));
    }
    let mut digits = String::with_capacity(int_part.len() + scale as usize);
    digits.push_str(int_part);
    digits.push_str(frac_part);
    // Right-pad with zeros to reach `scale` fractional digits.
    for _ in frac_part.len()..scale as usize {
        digits.push('0');
    }
    let mantissa: i128 = digits
        .parse::<i128>()
        .map_err(|e| Error::SqlParse(format!("parse decimal '{}': {}", s, e)))?;
    Decimal::from_i128_with_scale(sign * mantissa, scale)
}

// -------- expression binding (in-WHERE / RHS-of-SET) -----------------------

/// Parse an AST expression that MUST be a non-negative integer literal into a
/// `usize` (SUBSTRING's FROM / FOR). A non-literal or non-integer is a loud,
/// named refusal — there is no bind-time value to fold, so guessing would be a
/// silent wrong answer. `context` names the position in the error.
fn literal_usize(e: &AstExpr, context: &str) -> Result<usize> {
    match e {
        AstExpr::Value(ast::ValueWithSpan {
            value: AstValue::Number(n, _),
            ..
        }) => n.parse::<usize>().map_err(|err| {
            Error::SqlParse(format!(
                "binder: {context} must be a non-negative integer: {err}"
            ))
        }),
        other => Err(Error::SqlParse(format!(
            "binder: {context} must be a literal integer, got {other:?}"
        ))),
    }
}

/// A scalar function call in any of its SQL spellings, as the registry name
/// and the argument ASTs: `f(a, b)`, `a % b`, `a || b`, `POSITION(a IN b)`,
/// `TRIM(...)`, and `SUBSTRING` unless it is the literal `FROM n FOR m` form
/// (that one keeps `Expression::Substring`). `None` for anything else,
/// including aggregate calls.
fn scalar_call_parts(e: &AstExpr) -> Result<Option<(String, Vec<AstExpr>)>> {
    let parts = match e {
        AstExpr::Function(func) => {
            let name = object_name_to_string(&func.name);
            if is_aggregate_name(&name) {
                return Ok(None);
            }
            if func.over.is_some() || func.filter.is_some() {
                return Err(Error::SqlParse(format!(
                    "binder: function {name}: OVER and FILTER are not supported"
                )));
            }
            let ast::FunctionArguments::List(list) = &func.args else {
                return Err(Error::SqlParse(format!(
                    "binder: function {name} does not exist"
                )));
            };
            if list.duplicate_treatment.is_some() || !list.clauses.is_empty() {
                return Err(Error::SqlParse(format!(
                    "binder: function {name}: DISTINCT and argument clauses are for aggregates"
                )));
            }
            let mut args = Vec::with_capacity(list.args.len());
            for arg in &list.args {
                match arg {
                    ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(x)) => {
                        args.push(x.clone())
                    }
                    other => {
                        return Err(Error::SqlParse(format!(
                            "binder: function {name}: unsupported argument {other:?}"
                        )))
                    }
                }
            }
            (name, args)
        }
        AstExpr::BinaryOp { left, op, right } => {
            // The parser gives `||` the precedence of `*`; Postgres puts it
            // below `+`. So `'n=' || n + 1` parses here as `('n=' || n) + 1`,
            // another query than the one Postgres runs. Refuse the mix and
            // ask for parentheses (a parenthesized operand is `Nested`).
            let is_concat = |e: &AstExpr| {
                matches!(
                    e,
                    AstExpr::BinaryOp {
                        op: BinaryOperator::StringConcat,
                        ..
                    }
                )
            };
            let is_arithmetic = matches!(
                op,
                BinaryOperator::Plus
                    | BinaryOperator::Minus
                    | BinaryOperator::Multiply
                    | BinaryOperator::Divide
                    | BinaryOperator::Modulo
            );
            if is_arithmetic && (is_concat(left) || is_concat(right)) {
                return Err(Error::SqlParse(
                    "binder: || beside an arithmetic operator needs parentheses".into(),
                ));
            }
            let name = match op {
                BinaryOperator::Modulo => "mod",
                BinaryOperator::StringConcat => "||",
                _ => return Ok(None),
            };
            (name.to_string(), vec![(**left).clone(), (**right).clone()])
        }
        AstExpr::Position { expr, r#in } => (
            "position".to_string(),
            vec![(**expr).clone(), (**r#in).clone()],
        ),
        // The parser reads `floor(x)` as its own node, not a function call.
        // Postgres has no `floor(x, n)` and no `floor(x TO field)`.
        AstExpr::Floor { expr, field } => {
            if *field != ast::CeilFloorKind::DateTimeField(ast::DateTimeField::NoDateTime) {
                return Err(Error::SqlParse(
                    "binder: function floor takes one argument".into(),
                ));
            }
            ("floor".to_string(), vec![(**expr).clone()])
        }
        AstExpr::Trim {
            expr,
            trim_where,
            trim_what,
            trim_characters,
        } => {
            if trim_characters.is_some() {
                return Err(Error::SqlParse(
                    "binder: function trim: the comma form is not supported".into(),
                ));
            }
            let name = match trim_where {
                None | Some(ast::TrimWhereField::Both) => "btrim",
                Some(ast::TrimWhereField::Leading) => "ltrim",
                Some(ast::TrimWhereField::Trailing) => "rtrim",
            };
            let mut args = vec![(**expr).clone()];
            args.extend(trim_what.iter().map(|w| (**w).clone()));
            (name.to_string(), args)
        }
        AstExpr::Substring {
            expr,
            substring_from,
            substring_for,
            ..
        } => {
            // The literal `FROM n FOR m` form with n >= 1 keeps
            // `Expression::Substring`; any other start (0 or below counts
            // positions before 1 against the length, as in Postgres) goes to
            // `substr`, which has the Postgres rules.
            let literal_form = matches!((substring_from, substring_for), (Some(from), Some(len))
                if literal_usize(from, "").is_ok_and(|n| n >= 1) && literal_usize(len, "").is_ok());
            if literal_form {
                return Ok(None);
            }
            let Some(from) = substring_from else {
                return Err(Error::SqlParse(
                    "binder: function substring: FROM is required".into(),
                ));
            };
            let mut args = vec![(**expr).clone(), (**from).clone()];
            args.extend(substring_for.iter().map(|l| (**l).clone()));
            ("substr".to_string(), args)
        }
        _ => return Ok(None),
    };
    Ok(Some(parts))
}

/// True for the AST shapes `bind_predicate` accepts that yield a boolean:
/// comparisons, AND, OR, NOT, IS [NOT] NULL, BETWEEN, IN-list, LIKE. (A
/// subquery form is bound too, then refused by the caller.)
fn is_boolean_form(e: &AstExpr) -> bool {
    match e {
        AstExpr::BinaryOp { op, .. } => matches!(
            op,
            BinaryOperator::Eq
                | BinaryOperator::NotEq
                | BinaryOperator::Lt
                | BinaryOperator::LtEq
                | BinaryOperator::Gt
                | BinaryOperator::GtEq
                | BinaryOperator::And
                | BinaryOperator::Or
        ),
        AstExpr::UnaryOp {
            op: UnaryOperator::Not,
            ..
        } => true,
        AstExpr::IsNull(_)
        | AstExpr::IsNotNull(_)
        | AstExpr::Between { .. }
        | AstExpr::InList { .. }
        | AstExpr::Like { .. }
        | AstExpr::ILike { .. }
        | AstExpr::InSubquery { .. }
        | AstExpr::Exists { .. } => true,
        _ => false,
    }
}

fn bind_expression<E: StorageEngine>(
    scope: &Scope,
    e: AstExpr,
    ctx: &mut SubqueryCtx<E>,
) -> Result<Expression> {
    if let AstExpr::Function(func) = &e {
        if func.over.is_some() {
            return bind_window_call(scope, func, ctx);
        }
    }
    if let Some((name, args)) = scalar_call_parts(&e)? {
        let bound = args
            .into_iter()
            .map(|a| bind_expression(scope, a, ctx))
            .collect::<Result<Vec<_>>>()?;
        return bind_call(&name, bound, &scope_column_types(scope));
    }
    // DATE literals and `date_literal ± INTERVAL 'n' DAY|MONTH|YEAR` fold to a
    // plain `Value::Date` here, at bind time — planners and executors then see
    // an ordinary literal, with zero date-arithmetic machinery downstream.
    if let Some(days) = fold_date_expr(&e)? {
        return Ok(Expression::Literal(Value::Date(days)));
    }
    // A comparison / AND / OR / NOT / IS [NOT] NULL / BETWEEN / IN-list / LIKE
    // / [NOT] IN (subquery) / [NOT] EXISTS in value position: bind it with the
    // predicate binder and wrap it, so the one predicate evaluator (3VL) gives
    // the value. Its subqueries land in the statement's collector.
    if is_boolean_form(&e) {
        let pred = bind_predicate(scope, e, ctx)?;
        return Ok(Expression::Predicate(Box::new(pred)));
    }
    match e {
        AstExpr::Value(ast::ValueWithSpan {
            value: AstValue::Placeholder(s),
            ..
        }) => {
            // P13.7: SQL parameter placeholder. Accept both `?` (anonymous,
            // index-by-occurrence) and `$N` (PostgreSQL-style positional).
            // For `?`, we use the running placeholder count tracked by the
            // binder's recursion order; here the simplest correct approach
            // is to require `$N` syntax for explicit indexing.
            //
            // sqlparser passes the source token verbatim, so `?` arrives as
            // "?". For Phase 13 we support both styles:
            // - "?": treated as $1 if it's the only one, else require $N.
            //   To keep things simple we assign indices in the order they
            //   appear via a counter on the binder. But Binder is &self
            //   here, not &mut self — so we use atomic interior mutability
            //   later. For now, accept only $N to keep this stateless.
            if let Some(rest) = s.strip_prefix('$') {
                let n: usize = rest.parse().map_err(|e| {
                    Error::SqlParse(format!("invalid parameter placeholder '{}': {}", s, e))
                })?;
                if n == 0 {
                    return Err(Error::SqlParse(
                        "parameter placeholders are 1-based ($1, $2, …)".into(),
                    ));
                }
                match ctx.binder.param_value(n) {
                    // A known value is the literal it would be if written in.
                    // An int8 that fits int4 cannot be written as a literal
                    // (it would read as int4), so it is the typed bigint
                    // `CAST(v AS BIGINT)`, which no literal rule narrows.
                    Some(Ok(Value::Int64(v))) if i32::try_from(v).is_ok() => Ok(Expression::Cast {
                        input: Box::new(Expression::Literal(Value::Int64(v))),
                        to: ColumnType::Int64,
                    }),
                    Some(value) => Ok(Expression::Literal(value?)),
                    None => Ok(Expression::Parameter(n - 1)),
                }
            } else if s == "?" {
                // For "?" without explicit numbering, we'd need to track
                // occurrence order in the binder. Defer to a Phase 14
                // refactor; for now require explicit `$N`.
                Err(Error::SqlParse(
                    "use $1, $2, … for parameter placeholders (anonymous `?` not supported yet)"
                        .into(),
                ))
            } else {
                Err(Error::SqlParse(format!(
                    "unrecognized placeholder syntax: '{}'",
                    s
                )))
            }
        }
        AstExpr::Value(v) => {
            // Literals in expression position get an inferred type from
            // their syntactic shape — narrowing happens at compile time
            // via NULL semantics if the receiving op expects a different
            // shape. For Phase 11 we keep this simple.
            Ok(Expression::Literal(ast_value_to_value_unconstrained(
                v.value,
            )?))
        }
        AstExpr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => match *expr {
            AstExpr::Value(ast::ValueWithSpan {
                value: AstValue::Number(n, _),
                ..
            }) => {
                let neg = format!("-{}", n);
                Ok(Expression::Literal(ast_value_to_value_unconstrained(
                    AstValue::Number(neg, false),
                )?))
            }
            other => {
                let inner = bind_expression(scope, other, ctx)?;
                negate(&scope_column_types(scope), inner)
            }
        },
        // Expression-position column refs resolve through `resolve_ref`, which
        // binds an enclosing-scope reference to `OuterRef` (H4c) rather than
        // erroring — the correlation flip. A top-level query has no enclosing
        // columns, so this is exactly `Column` there.
        AstExpr::Identifier(ident) => resolve_ref(scope, &ident.value),
        AstExpr::CompoundIdentifier(parts) => {
            // `qualifier.column` — qualifier is a table name or alias.
            // Two parts: standard SQL. Three+: schema-qualified (we don't
            // support a notion of SQL schemas yet — error).
            match parts.len() {
                1 => resolve_ref(scope, &parts[0].value),
                2 => resolve_ref_qualified(scope, &parts[0].value, &parts[1].value),
                _ => Err(Error::SqlParse(format!(
                    "binder: compound identifier with {} parts not supported",
                    parts.len()
                ))),
            }
        }
        AstExpr::BinaryOp { left, op, right } => {
            let arith_op = map_arith_op(&op)?;
            let l = bind_expression(scope, *left, ctx)?;
            let r = bind_expression(scope, *right, ctx)?;
            // Align an integer literal to the other operand's numeric type
            // so the arithmetic is well-typed under eval_binary_op (which
            // otherwise resolves the mismatch to NULL).
            let (l, r) = align_operands(&scope_column_types(scope), arith_op, l, r)?;
            Ok(Expression::BinaryOp {
                op: arith_op,
                left: Box::new(l),
                right: Box::new(r),
            })
        }
        AstExpr::Extract { field, expr, .. } => {
            // Only YEAR and EPOCH are supported; other fields are a loud,
            // named refusal.
            if field == ast::DateTimeField::Epoch {
                let arg = bind_expression(scope, *expr, ctx)?;
                return bind_call("?extract_epoch", vec![arg], &scope_column_types(scope));
            }
            if !matches!(field, ast::DateTimeField::Year) {
                return Err(Error::SqlParse(format!(
                    "binder: EXTRACT({field}) not supported (only YEAR and EPOCH)"
                )));
            }
            let arg = bind_expression(scope, *expr, ctx)?;
            // Bind-time typing: EXTRACT(YEAR FROM …) is defined only over a
            // DATE argument. Refuse anything else here rather than let the
            // runtime silently return NULL.
            match arg.column_type(&scope_column_types(scope)) {
                Some(ColumnType::Date) => Ok(Expression::ExtractYear(Box::new(arg))),
                other => Err(Error::SqlParse(format!(
                    "binder: EXTRACT(YEAR FROM …) requires a DATE argument, got {other:?}"
                ))),
            }
        }
        // A bare INTERVAL (not folded into a literal DATE above) has no runtime
        // type in this engine — refuse it loudly with the supported shape.
        AstExpr::Interval(_) => Err(Error::SqlParse(
            "binder: INTERVAL is only supported as `DATE '…' ± INTERVAL '…' DAY|MONTH|YEAR`".into(),
        )),
        // `SUBSTRING(<input> FROM <start> FOR <length>)` (H4d — Q22). FROM and
        // FOR must be literal integers (a non-literal offset/length has no
        // bind-time value to fold — refuse loudly rather than guess); FROM is
        // 1-based per SQL (assert `start >= 1`); a missing FOR is refused (Q22
        // always has both, and an unbounded-length SUBSTRING is a separate
        // shape). The input must infer Varchar/Char, or it is a loud error —
        // the runtime handles only the string domain.
        AstExpr::Substring {
            expr,
            substring_from,
            substring_for,
            ..
        } => {
            let start = match substring_from {
                Some(from) => literal_usize(&from, "SUBSTRING FROM")?,
                None => {
                    return Err(Error::SqlParse(
                        "binder: SUBSTRING without FROM not supported".into(),
                    ))
                }
            };
            // `scalar_call_parts` sends a start below 1 to `substr`.
            assert!(start >= 1, "SUBSTRING FROM 0 binds as substr");
            let length = match substring_for {
                Some(for_len) => literal_usize(&for_len, "SUBSTRING FOR")?,
                None => {
                    return Err(Error::SqlParse(
                        "binder: SUBSTRING without FOR not supported".into(),
                    ))
                }
            };
            let input = bind_expression(scope, *expr, ctx)?;
            // Bind-time typing: SUBSTRING is defined only over a string input.
            // Refuse anything else here rather than let the runtime silently
            // return NULL for every row.
            match input.column_type(&scope_column_types(scope)) {
                Some(ColumnType::Varchar(_)) | Some(ColumnType::Char(_)) => {
                    Ok(Expression::Substring {
                        input: Box::new(input),
                        start,
                        length,
                    })
                }
                other => Err(Error::SqlParse(format!(
                    "binder: SUBSTRING requires a VARCHAR/CHAR input, got {other:?}"
                ))),
            }
        }
        AstExpr::Cast {
            kind,
            expr,
            data_type,
            format,
        } => {
            let to = cast_target_type(&kind, &data_type, format.is_some())?;
            let input = cast_input_literal(bind_expression(scope, *expr, ctx)?, &to);
            check_cast_source(&input, &scope_column_types(scope), &to)?;
            Ok(Expression::Cast {
                input: Box::new(input),
                to,
            })
        }
        AstExpr::Case {
            operand,
            conditions,
            else_result,
        } => bind_case(scope, operand, conditions, else_result, ctx),
        AstExpr::Nested(inner) => bind_expression(scope, *inner, ctx),
        // A scalar subquery anywhere a value binds (`x + (SELECT ...)`, a SET
        // value, a CASE branch).
        AstExpr::Subquery(q) => bind_scalar_subquery_value(scope, *q, ctx),
        other => Err(Error::SqlParse(format!(
            "binder: expression shape unsupported: {:?}",
            other
        ))),
    }
}

/// The number type rule for arithmetic (DB-01b), at bind time: after this the
/// executor sees two operands of ONE number type (or an Int beside a Decimal
/// for MUL/DIV, where the runtime promotes the Int to scale 0).
///
/// 1. A whole-number literal takes the other operand's type when that is
///    value-preserving (`coerce_exact`), so `int4_col + 1` stays int4.
/// 2. A quoted literal or parameter takes the other operand's type.
/// 3. Two numbers of different type convert to the higher one in the order
///    int4 < int8 < numeric: the lower operand gets an explicit `Cast`.
///    ADD/SUB over numerics also need equal scales, so the lower scale is cast
///    up; MUL/DIV keep their scale algebra (sum / max) and the Int stays an Int.
/// 4. Any other pair is a bind error, as in Postgres, never a NULL at run time.
///
/// An operand with no static type yet (NULL literal, subquery result) is left
/// alone: it takes its type when its value arrives.
fn align_operands(
    types: &[ColumnType],
    op: BinaryOp,
    l: Expression,
    r: Expression,
) -> Result<(Expression, Expression)> {
    // Two operands without a type (`NULL + NULL`, `'5' + NULL`) leave the
    // operator unresolved, as in Postgres.
    let unknown =
        |e: &Expression| matches!(e, Expression::Literal(Value::Varchar(_) | Value::Null));
    if unknown(&l) && unknown(&r) {
        return Err(Error::SqlParse(format!(
            "binder: operator is not unique: unknown {} unknown; add a CAST",
            arith_symbol(op)
        )));
    }
    let (l, r) = align_numeric_literal(types, op, l, r);
    let (l, r) = adopt_untyped(types, l, r, Context::Arithmetic)?;
    let (Some(lt), Some(rt)) = (l.column_type(types), r.column_type(types)) else {
        return Ok((l, r));
    };
    promote_operands(op, l, lt, r, rt)
}

/// Rules 3 and 4 of `align_operands` over operands of known types `lt` and
/// `rt`.
fn promote_operands(
    op: BinaryOp,
    l: Expression,
    lt: ColumnType,
    r: Expression,
    rt: ColumnType,
) -> Result<(Expression, Expression)> {
    if !is_number(&lt) || !is_number(&rt) {
        return Err(operator_missing(&lt, &rt, arith_symbol(op)));
    }
    let add_sub = matches!(op, BinaryOp::Add | BinaryOp::Sub);
    Ok(match (lt, rt) {
        (a, b) if a == b => (l, r),
        // float8 is the top of the order (DB-01a): the other operand, any
        // integer or numeric, converts to float8, as Postgres casts it.
        (ColumnType::Float8, _) => (l, cast_to(r, ColumnType::Float8)),
        (_, ColumnType::Float8) => (cast_to(l, ColumnType::Float8), r),
        // An unconstrained numeric is next (DB-04): the other operand, an
        // integer or a constrained numeric, becomes one too; the values keep
        // their scales and the arithmetic aligns them (`align_scales`).
        (ColumnType::Numeric, _) => (l, cast_to(r, ColumnType::Numeric)),
        (_, ColumnType::Numeric) => (cast_to(l, ColumnType::Numeric), r),
        // Same scale: the precisions differ but the values already align.
        (ColumnType::Decimal { scale: s1, .. }, ColumnType::Decimal { scale: s2, .. })
            if s1 == s2 =>
        {
            (l, r)
        }
        (ColumnType::Int32, ColumnType::Int64) => (cast_to(l, ColumnType::Int64), r),
        (ColumnType::Int64, ColumnType::Int32) => (l, cast_to(r, ColumnType::Int64)),
        (ColumnType::Decimal { scale: s1, .. }, ColumnType::Decimal { scale: s2, .. })
            if add_sub =>
        {
            let wide = decimal_of_scale(s1.max(s2));
            (cast_to(l, wide), cast_to(r, wide))
        }
        (ColumnType::Decimal { scale, .. }, _) if add_sub => {
            (l, cast_to(r, decimal_of_scale(scale)))
        }
        (_, ColumnType::Decimal { scale, .. }) if add_sub => {
            (cast_to(l, decimal_of_scale(scale)), r)
        }
        _ => (l, r),
    })
}

fn decimal_of_scale(scale: u8) -> ColumnType {
    ColumnType::Decimal {
        precision: Decimal::MAX_COLUMN_PRECISION,
        scale,
    }
}

fn is_number(ty: &ColumnType) -> bool {
    matches!(
        ty,
        ColumnType::Int32
            | ColumnType::Int64
            | ColumnType::Decimal { .. }
            | ColumnType::Float8
            | ColumnType::Numeric
    )
}

fn is_text(ty: &ColumnType) -> bool {
    matches!(ty, ColumnType::Varchar(_) | ColumnType::Char(_))
}

fn arith_symbol(op: BinaryOp) -> &'static str {
    match op {
        BinaryOp::Add => "+",
        BinaryOp::Sub => "-",
        BinaryOp::Mul => "*",
        BinaryOp::Div => "/",
    }
}

/// Postgres' name for a column type in an error message.
fn type_name(ty: &ColumnType) -> &'static str {
    match ty {
        ColumnType::Int32 => "integer",
        ColumnType::Int64 => "bigint",
        ColumnType::Decimal { .. } | ColumnType::Numeric => "numeric",
        ColumnType::Varchar(_) | ColumnType::Char(_) => "character varying",
        ColumnType::Boolean => "boolean",
        ColumnType::Date => "date",
        ColumnType::Timestamp => "timestamp without time zone",
        ColumnType::Bytes(_) => "bytea",
        ColumnType::Float8 => "double precision",
    }
}

fn operator_missing(l: &ColumnType, r: &ColumnType, symbol: &str) -> Error {
    Error::SqlParse(format!(
        "binder: operator does not exist: {} {symbol} {}",
        type_name(l),
        type_name(r)
    ))
}

/// Convert `e` to `to` explicitly. A literal converts at bind time (the plan
/// keeps a plain literal, so key lookups still see one) unless the value does
/// not fit, which stays a run-time `Cast` that reports the error.
fn cast_to(e: Expression, to: ColumnType) -> Expression {
    if let Expression::Literal(v) = &e {
        if let Ok(folded) = cast_value(v.clone(), &to) {
            return Expression::Literal(folded);
        }
    }
    Expression::Cast {
        input: Box::new(e),
        to,
    }
}

/// A quoted literal or a parameter beside an operand of known type takes that
/// operand's type (Postgres resolves an unknown-type literal this way), in
/// `context`. Beside an operand with no type, nothing changes.
fn adopt_untyped(
    types: &[ColumnType],
    l: Expression,
    r: Expression,
    context: Context,
) -> Result<(Expression, Expression)> {
    let (lt, rt) = (l.column_type(types), r.column_type(types));
    let l = match rt {
        Some(to) => adopt(l, to, context)?,
        None => l,
    };
    let r = match lt {
        Some(to) => adopt(r, to, context)?,
        None => r,
    };
    Ok((l, r))
}

/// Give an untyped operand the type `to` in `context`: a quoted literal is
/// converted now (a bad or inexact value is a bind error), a parameter becomes
/// a `TypedParameter` that `substitute_params` converts once its value is
/// known. Both go through `cast::type_untyped`, the one rule. Any other
/// expression has a type of its own and is returned unchanged.
pub(crate) fn adopt(e: Expression, to: ColumnType, context: Context) -> Result<Expression> {
    match e {
        Expression::Literal(text @ Value::Varchar(_)) => {
            Ok(Expression::Literal(type_untyped(text, to, context)?))
        }
        Expression::Parameter(index) => Ok(Expression::TypedParameter { index, to, context }),
        // In arithmetic a NULL takes the other operand's type, so `a + NULL`
        // has a type (a cast of NULL is NULL). Elsewhere a NULL needs none.
        Expression::Literal(Value::Null) if context == Context::Arithmetic => {
            Ok(Expression::Cast {
                input: Box::new(Expression::Literal(Value::Null)),
                to,
            })
        }
        other => Ok(other),
    }
}

/// Unary minus as `0 - x`, with the zero aligned to the type of `x` like any
/// other arithmetic operand: `-a` of an int4 column stays int4 (and
/// overflows on -2147483648), `-b` of an int8 is int8, `-c` of a numeric keeps
/// its scale. A number literal is negated as Postgres negates it, as text,
/// then typed by its value: `-(-2147483648)` is the bigint 2147483648 and
/// `-(2147483648)` the integer -2147483648. A quoted literal or NULL has no
/// type to negate (Postgres: `operator is not unique: - unknown`).
fn negate(types: &[ColumnType], inner: Expression) -> Result<Expression> {
    let overflow = || Error::NumericOverflow("bigint out of range".into());
    let folded = match &inner {
        Expression::Literal(Value::Int32(v)) => Some(whole_number_value(-i64::from(*v))),
        Expression::Literal(Value::Int64(v)) => {
            Some(whole_number_value(v.checked_neg().ok_or_else(overflow)?))
        }
        Expression::Literal(Value::Decimal(d)) => {
            // |mantissa| < 10^38, so the negation always fits.
            Some(Value::Decimal(Decimal::from_i128_with_scale(
                -d.mantissa(),
                d.scale(),
            )?))
        }
        Expression::Literal(Value::Float8(f)) => Some(Value::Float8(Float8(-f.0))),
        Expression::Literal(Value::Varchar(_) | Value::Null) => {
            return Err(Error::SqlParse(
                "binder: operator is not unique: - unknown; add a CAST".into(),
            ))
        }
        _ => None,
    };
    if let Some(value) = folded {
        return Ok(Expression::Literal(value));
    }
    // A float is negated as `-1 * x`, not `0 - x`: IEEE `0 - 0` is `+0`, and
    // Postgres' `-x` of `0` is `-0` (and of `-0` is `0`). `-1 * x` is exact
    // and can neither overflow nor underflow.
    if inner.column_type(types) == Some(ColumnType::Float8) {
        return Ok(Expression::BinaryOp {
            op: BinaryOp::Mul,
            left: Box::new(Expression::Literal(Value::Float8(Float8(-1.0)))),
            right: Box::new(inner),
        });
    }
    let zero = Expression::Literal(Value::Int32(0));
    let (zero, inner) = align_operands(types, BinaryOp::Sub, zero, inner)?;
    Ok(Expression::BinaryOp {
        op: BinaryOp::Sub,
        left: Box::new(zero),
        right: Box::new(inner),
    })
}

/// A whole number as Postgres types a literal: integer when it fits int4,
/// else bigint.
fn whole_number_value(n: i64) -> Value {
    match i32::try_from(n) {
        Ok(narrow) => Value::Int32(narrow),
        Err(_) => Value::Int64(n),
    }
}

/// Bind-time integer-literal alignment for arithmetic. `eval_binary_op`
/// only combines matching numeric representations, so a whole-number
/// literal can resolve an entire arithmetic expression to a mismatch against
/// a column of another width or a Decimal. Coerce the literal to the other
/// operand's type when value-preserving (`coerce_exact`); an unrepresentable
/// literal (e.g. an out-of-i32 value) is left for `align_operands` to cast
/// the other side up.
fn align_numeric_literal(
    types: &[ColumnType],
    op: BinaryOp,
    l: Expression,
    r: Expression,
) -> (Expression, Expression) {
    if let Expression::Literal(v @ (Value::Int32(_) | Value::Int64(_))) = &l {
        if let Some(target) = align_target(op, r.column_type(types)) {
            if let Some(coerced) = v.coerce_exact(&target) {
                return (Expression::Literal(coerced), r);
            }
        }
    }
    if let Expression::Literal(v @ (Value::Int32(_) | Value::Int64(_))) = &r {
        if let Some(target) = align_target(op, l.column_type(types)) {
            if let Some(coerced) = v.coerce_exact(&target) {
                return (l, Expression::Literal(coerced));
            }
        }
    }
    (l, r)
}

/// The type an integer literal should coerce toward, given the other
/// operand's inferred type and the operator: an integer type for any op;
/// Decimal for Add/Sub but NOT Mul or Div. The split follows the runtime
/// decimal algebra:
/// - Mul *promotes* (result scale = sum of operand scales), so an Int literal
///   already promotes to a scale-0 Decimal in `eval_binary_op` and coercing it
///   to the column's scale would change the result scale.
/// - Add/Sub *require equal scales* at runtime, so coercing the literal to the
///   Decimal side's scale is what makes the operation legal instead of NULL.
/// - Div is native max-scale (`Decimal::div`): `price / 2` promotes `2` to a
///   scale-0 Decimal and takes scale = max(price_scale, 0) = price_scale with
///   the identical value, so it needs NO alignment.
pub(crate) fn align_target(op: BinaryOp, other: Option<ColumnType>) -> Option<ColumnType> {
    match other {
        Some(ty @ (ColumnType::Int32 | ColumnType::Int64)) => Some(ty),
        Some(ty @ ColumnType::Decimal { .. }) if matches!(op, BinaryOp::Add | BinaryOp::Sub) => {
            Some(ty)
        }
        _ => None,
    }
}

/// Bind a searched `CASE WHEN … THEN … [ELSE …] END`. Simple CASE
/// (`CASE <operand> WHEN v THEN …`) is a loud refusal. Each WHEN binds as a
/// predicate and each THEN/ELSE as an expression, all against the input
/// `scope` (so a CASE inside `SUM(…)` resolves the same columns the
/// aggregate sees). Bare integer-literal branches are then coerced toward
/// the non-literal branches' type (see `coerce_case_literal_branches`).
fn bind_case<E: StorageEngine>(
    scope: &Scope,
    operand: Option<Box<AstExpr>>,
    conditions: Vec<ast::CaseWhen>,
    else_result: Option<Box<AstExpr>>,
    ctx: &mut SubqueryCtx<E>,
) -> Result<Expression> {
    if operand.is_some() {
        return Err(Error::SqlParse(
            "binder: only searched CASE (CASE WHEN … THEN … END) is supported, not simple CASE \
             (CASE <expr> WHEN …)"
                .into(),
        ));
    }
    let mut branches: Vec<(Predicate, Expression)> = Vec::with_capacity(conditions.len());
    for ast::CaseWhen {
        condition: cond,
        result,
    } in conditions
    {
        // A branch condition or result may hold a subquery (`CASE WHEN EXISTS
        // (...)`); it lands in the statement's collector like any other.
        let pred = bind_predicate(scope, cond, ctx)?;
        let expr = bind_expression(scope, result, ctx)?;
        branches.push((pred, expr));
    }
    let mut else_expr = match else_result {
        Some(e) => Some(Box::new(bind_expression(scope, *e, ctx)?)),
        None => None,
    };
    coerce_case_literal_branches(scope, &mut branches, &mut else_expr);
    unify_case_branches(scope, &mut branches, &mut else_expr)?;
    Ok(Expression::Case {
        branches,
        else_expr,
    })
}

/// Coerce every bare integer-literal CASE result branch toward the type the
/// NON-literal branches agree on, when that shared type is Int32 or a
/// Decimal. This is the TPC-H Q12/Q14 shape: `CASE WHEN … THEN price ELSE 0
/// END` binds `0` at the default Int64 width, which would fail
/// `Expression::column_type`'s strict same-type unification against a
/// `Decimal` THEN branch and make the CASE (and any aggregate over it)
/// uninferable. Coercing `0` to the Decimal side via `coerce_exact` — the
/// same value-preserving mechanism `align_numeric_literal` uses for
/// arithmetic — lets it unify to the Decimal type instead.
///
/// If the non-literal branches DON'T agree on a single Int32/Decimal type
/// (e.g. a Varchar branch, or mixed types), no coercion happens and the
/// strict unification in `column_type` errors loudly at build — the
/// intended type-mismatch contract.
fn coerce_case_literal_branches(
    scope: &Scope,
    branches: &mut [(Predicate, Expression)],
    else_expr: &mut Option<Box<Expression>>,
) {
    let types = scope_column_types(scope);

    // Pass 1: the single Int32/Decimal type shared by all non-integer-literal
    // result branches, or `None` if they disagree / aren't Int32/Decimal.
    let mut target: Option<ColumnType> = None;
    {
        let results = branches
            .iter()
            .map(|(_, result)| result)
            .chain(else_expr.as_deref());
        for result in results {
            if is_bare_integer_literal(result) {
                continue;
            }
            // Same rule as `Expression::column_type`'s Case arm: a bare NULL
            // literal carries no type. Skip it so its `None` isn't read as a
            // non-Int32/Decimal branch that bails the pass (leaving genuine
            // integer literals uncoerced). It is never itself coerced — pass 2
            // only rewrites integer literals.
            if matches!(result, Expression::Literal(Value::Null)) {
                continue;
            }
            match result.column_type(&types) {
                Some(ty @ (ColumnType::Int32 | ColumnType::Decimal { .. })) => match target {
                    None => target = Some(ty),
                    Some(existing) if existing == ty => {}
                    // Disagreement — bail; the build-time unification errors.
                    Some(_) => return,
                },
                // A non-Int32/Decimal (or uninferable) non-literal branch:
                // there's nothing to coerce integer literals toward.
                _ => return,
            }
        }
    }
    let target = match target {
        Some(ty) => ty,
        // Every branch is a bare integer literal (e.g. `THEN 1 ELSE 0`) —
        // they already share Int64 and unify on their own; nothing to do.
        None => return,
    };

    // Pass 2: rewrite each bare integer-literal branch to the target type.
    for (_, result) in branches.iter_mut() {
        coerce_integer_literal_to(result, &target);
    }
    if let Some(result) = else_expr.as_deref_mut() {
        coerce_integer_literal_to(result, &target);
    }
}

/// The type rule for CASE results: the typed results meet in one type
/// (`function::unify`: int4 < int8 < numeric, text with text), a quoted literal
/// or parameter result takes that type through `adopt` (exactly, or an error),
/// and a number result of another type is cast to it, so the CASE has one type
/// and no branch returns a value of another width. A Decimal of the same scale
/// counts as agreeing, as in `unify_case_type`. Results that do not meet are
/// left alone (the CASE then has no type, the existing loud error).
fn unify_case_branches(
    scope: &Scope,
    branches: &mut [(Predicate, Expression)],
    else_expr: &mut Option<Box<Expression>>,
) -> Result<()> {
    let types = scope_column_types(scope);
    let mut results: Vec<&mut Expression> = branches.iter_mut().map(|(_, r)| r).collect();
    if let Some(e) = else_expr.as_deref_mut() {
        results.push(e);
    }
    unify_results(&types, results)?;
    Ok(())
}

/// The CASE type rule (`unify_case_branches`) over any list of results, also
/// a VALUES column (DB-45): converts the results and returns their common
/// type, `None` when they do not meet (they are then left alone).
fn unify_results(
    types: &[ColumnType],
    mut results: Vec<&mut Expression>,
) -> Result<Option<ColumnType>> {
    read_quoted_numbers(types, &mut results)?;
    let Some(common) = common_type(types, results.iter().map(|r| &**r)) else {
        return Ok(None);
    };
    for result in results {
        let taken = std::mem::replace(result, Expression::Literal(Value::Null));
        // An untyped result first reads as `common` (a quoted '7' beside 7.50
        // is the numeric 7), then converts like any typed number result.
        let taken = if is_untyped(&taken) {
            adopt(taken, common, Context::Unify)?
        } else {
            taken
        };
        *result = match taken.column_type(types) {
            Some(ty)
                if is_number(&ty)
                    && is_number(&common)
                    && ty != common
                    && !same_decimal_scale(&ty, &common) =>
            {
                cast_to(taken, common)
            }
            _ => taken,
        };
    }
    Ok(Some(common))
}

/// In a CASE or a function that unifies its arguments, a quoted literal beside
/// typed NUMBER operands is read first, exactly, as a number of their common
/// type (`type_untyped`, Unify): '1.255' beside a DECIMAL(5,2) is the numeric
/// 1.255, so the common type computed after it grows to scale 3 and nothing is
/// rounded (Postgres: numeric 1.255). More digits than the engine holds is an
/// error; text that is not a number of that type is an error, as in Postgres.
pub(crate) fn read_quoted_numbers(
    types: &[ColumnType],
    operands: &mut [&mut Expression],
) -> Result<()> {
    let typed = common_type(types, operands.iter().map(|o| &**o));
    let Some(common) = typed.filter(is_number) else {
        return Ok(());
    };
    for operand in operands.iter_mut() {
        if matches!(operand, Expression::Literal(Value::Varchar(_))) {
            let text = std::mem::replace(&mut **operand, Expression::Literal(Value::Null));
            **operand = adopt(text, common, Context::Unify)?;
        }
    }
    Ok(())
}

/// A quoted literal or a parameter: an operand with no type of its own.
fn is_untyped(e: &Expression) -> bool {
    matches!(
        e,
        Expression::Literal(Value::Varchar(_)) | Expression::Parameter(_)
    )
}

/// The type the typed operands among `operands` meet in (`function::unify`).
/// Untyped operands and NULL take no part; an operand whose type is not known
/// yet (a subquery result) is skipped. `None` when there is no typed operand,
/// or two do not meet (the comparison then reports it).
fn common_type<'a>(
    types: &[ColumnType],
    operands: impl Iterator<Item = &'a Expression>,
) -> Option<ColumnType> {
    let mut common: Option<ColumnType> = None;
    for operand in operands {
        if is_untyped(operand) {
            continue;
        }
        let Some(ty) = operand.column_type(types) else {
            continue;
        };
        common = Some(match common {
            None => ty,
            Some(c) => unify(c, ty)?,
        });
    }
    common
}

fn same_decimal_scale(a: &ColumnType, b: &ColumnType) -> bool {
    matches!((a, b), (ColumnType::Decimal { scale: s1, .. }, ColumnType::Decimal { scale: s2, .. }) if s1 == s2)
}

/// True when `e` is a bare `Int32`/`Int64` literal — the branch shape
/// `coerce_case_literal_branches` may retype.
fn is_bare_integer_literal(e: &Expression) -> bool {
    matches!(e, Expression::Literal(Value::Int32(_) | Value::Int64(_)))
}

/// Replace a bare integer-literal expression with the same value coerced to
/// `target`, when `coerce_exact` finds a value-preserving representation.
/// Non-literals and unrepresentable literals are left untouched.
fn coerce_integer_literal_to(e: &mut Expression, target: &ColumnType) {
    if let Expression::Literal(v @ (Value::Int32(_) | Value::Int64(_))) = e {
        if let Some(coerced) = v.coerce_exact(target) {
            *e = Expression::Literal(coerced);
        }
    }
}

/// Flatten the scope's tables into a tuple-global `Vec<ColumnType>`, the
/// view `Expression::column_type` infers against. Order matches
/// `column_index`'s tuple-global layout (each table contributes a
/// contiguous run at its `column_offset`).
fn scope_column_types(scope: &Scope) -> Vec<ColumnType> {
    scope
        .tables
        .iter()
        .flat_map(|t| t.schema.columns.iter().map(|c| c.ty))
        .collect()
}

/// Map a literal without a target column type. Used inside expressions
/// where the receiver context isn't known at parse time.
fn ast_value_to_value_unconstrained(v: AstValue) -> Result<Value> {
    match v {
        AstValue::Null => Ok(Value::Null),
        AstValue::Boolean(b) => Ok(Value::Boolean(b)),
        AstValue::Number(n, _) => {
            // Postgres literal typing: a whole number is integer when it
            // fits int4 and bigint when it fits int8 (`-2147483648` is an
            // integer, `-2147483649` a bigint). Beyond bigint, or with a
            // point, it is a numeric. With an exponent it is a numeric too
            // (`1e9` is numeric 1000000000, never a float, in Postgres).
            if n.contains(['e', 'E']) {
                let plain = number_without_exponent(&n)?;
                let scale = plain.split_once('.').map_or(0, |(_, f)| f.len());
                let scale = u8::try_from(scale)
                    .ok()
                    .filter(|&scale| scale <= Decimal::MAX_SCALE)
                    .ok_or_else(|| {
                        Error::NumericOverflow(format!(
                            "number literal {n} needs more than {} fractional digits",
                            Decimal::MAX_SCALE
                        ))
                    })?;
                Ok(Value::Decimal(decimal_from_str(&plain, scale)?))
            } else if let Ok(i) = n.parse::<i64>() {
                Ok(whole_number_value(i))
            } else if n.contains('.') {
                let fraction_digits = n.split_once('.').map_or(0, |(_, f)| f.len());
                let scale = u8::try_from(fraction_digits)
                    .ok()
                    .filter(|&scale| scale <= Decimal::MAX_SCALE)
                    .ok_or_else(|| {
                        Error::SqlParse(format!(
                            "decimal literal '{n}' has {fraction_digits} fractional digits; at most {} are supported",
                            Decimal::MAX_SCALE
                        ))
                    })?;
                Ok(Value::Decimal(decimal_from_str(&n, scale)?))
            } else {
                Err(Error::NumericOverflow(format!(
                    "number literal {n} is out of range (whole numbers go to bigint, numerics have at most {} digits)",
                    Decimal::MAX_PRECISION
                )))
            }
        }
        AstValue::SingleQuotedString(s) => Ok(Value::Varchar(s)),
        other => Err(Error::SqlParse(format!(
            "binder: literal unsupported in expression: {:?}",
            other
        ))),
    }
}

// -------- DATE literals, INTERVAL folding ----------------------------------

/// The three `INTERVAL` units we fold. DAY shifts the day count directly;
/// MONTH/YEAR decompose to civil (y, m, d) and shift the month, clamping the
/// day into the target month.
enum IntervalUnit {
    Day,
    Month,
    Year,
}

/// Try to fold an AST expression to a `Date` day-count at bind time.
///
/// - `Ok(Some(days))` — a `DATE 'YYYY-MM-DD'` literal, or a
///   `date_literal ± INTERVAL 'n' DAY|MONTH|YEAR` chain (folded recursively,
///   so `date … - interval … + interval …` works). Every TPC-H date
///   expression is literal-only, so planners only ever see a `Value::Date`.
/// - `Ok(None)` — not a date-shaped expression; the caller binds it normally.
/// - `Err` — date-shaped but malformed, or `INTERVAL` in an unsupported
///   position (loud, naming the limitation).
fn fold_date_expr(e: &AstExpr) -> Result<Option<i32>> {
    match e {
        AstExpr::TypedString {
            data_type: AstDataType::Date,
            value,
        } => Ok(Some(parse_date_literal(typed_string_text(value)?)?)),
        AstExpr::Nested(inner) => fold_date_expr(inner),
        AstExpr::BinaryOp { left, op, right }
            if matches!(op, BinaryOperator::Plus | BinaryOperator::Minus) =>
        {
            match fold_date_expr(left)? {
                // Literal date on the left: the right MUST be an INTERVAL.
                Some(base) => {
                    let iv = match &**right {
                        AstExpr::Interval(iv) => iv,
                        other => {
                            return Err(Error::SqlParse(format!(
                                "binder: DATE arithmetic expects an INTERVAL operand, got {other:?}"
                            )))
                        }
                    };
                    let (amount, unit) = interval_amount(iv)?;
                    let signed = if matches!(op, BinaryOperator::Minus) {
                        -amount
                    } else {
                        amount
                    };
                    Ok(Some(apply_interval(base, signed, unit)?))
                }
                // Left didn't fold to a literal DATE. An INTERVAL on the right
                // still makes this DATE-arithmetic shaped, but the left is
                // unusable — split the diagnostic so the two failure modes read
                // differently:
                //   - the left references a column (`o_date + INTERVAL …`): it
                //     may well be DATE-typed, but only *literal* dates fold at
                //     bind time.
                //   - the left is anything else (`1 + INTERVAL …`): it isn't a
                //     DATE expression at all.
                None => {
                    if matches!(**right, AstExpr::Interval(_)) {
                        let left_is_column = matches!(
                            **left,
                            AstExpr::Identifier(_) | AstExpr::CompoundIdentifier(_)
                        );
                        if left_is_column {
                            Err(Error::SqlParse(
                                "binder: INTERVAL arithmetic requires a literal DATE operand \
                                 (`DATE '…' ± INTERVAL '…' DAY|MONTH|YEAR`); the left side is a \
                                 DATE expression but not a literal one"
                                    .into(),
                            ))
                        } else {
                            Err(Error::SqlParse(
                                "binder: INTERVAL arithmetic requires a literal DATE operand \
                                 (`DATE '…' ± INTERVAL '…' DAY|MONTH|YEAR`); the left operand is \
                                 not a DATE expression"
                                    .into(),
                            ))
                        }
                    } else {
                        Ok(None)
                    }
                }
            }
        }
        _ => Ok(None),
    }
}

/// Parse a strict `YYYY-MM-DD` date literal to days-since-epoch. Validates the
/// calendar via the civil round-trip (a day that normalizes forward — e.g.
/// 1900-02-29 → 1900-03-01 — isn't a real date and is rejected). Malformed
/// input is a loud error, never a silent coercion.
pub(crate) fn parse_date_literal(value: &str) -> Result<i32> {
    let bytes = value.as_bytes();
    // Exactly 10 chars, dashes at [4] and [7], digits everywhere else.
    let well_formed = bytes.len() == 10
        && bytes.iter().enumerate().all(|(i, &b)| {
            if i == 4 || i == 7 {
                b == b'-'
            } else {
                b.is_ascii_digit()
            }
        });
    if !well_formed {
        return Err(Error::SqlParse(format!(
            "invalid DATE literal '{value}': expected strict YYYY-MM-DD"
        )));
    }
    // Slices are ASCII-digit-validated above, so these parses cannot fail.
    let year: i32 = value[0..4].parse().unwrap();
    let month: u32 = value[5..7].parse().unwrap();
    let day: u32 = value[8..10].parse().unwrap();
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return Err(Error::SqlParse(format!(
            "invalid DATE literal '{value}': month/day out of range"
        )));
    }
    let days = crate::types::civil::days_from_ymd(year, month, day);
    if crate::types::civil::ymd_from_days(days) != (year, month, day) {
        return Err(Error::SqlParse(format!(
            "invalid DATE literal '{value}': not a real calendar date"
        )));
    }
    Ok(days)
}

/// Extract the signed amount and unit from a sqlparser `INTERVAL` node. Only
/// integer-literal amounts and DAY/MONTH/YEAR units fold; anything else is a
/// loud error (matching the "fold at bind time, else refuse" contract).
fn interval_amount(iv: &ast::Interval) -> Result<(i64, IntervalUnit)> {
    let amount = match &*iv.value {
        AstExpr::Value(ast::ValueWithSpan {
            value: AstValue::SingleQuotedString(s),
            ..
        })
        | AstExpr::Value(ast::ValueWithSpan {
            value: AstValue::Number(s, _),
            ..
        }) => s
            .trim()
            .parse::<i64>()
            .map_err(|e| Error::SqlParse(format!("invalid INTERVAL amount '{s}': {e}")))?,
        other => {
            return Err(Error::SqlParse(format!(
                "binder: INTERVAL amount must be an integer literal, got {other:?}"
            )))
        }
    };
    let unit = match &iv.leading_field {
        Some(ast::DateTimeField::Day) => IntervalUnit::Day,
        Some(ast::DateTimeField::Month) => IntervalUnit::Month,
        Some(ast::DateTimeField::Year) => IntervalUnit::Year,
        other => {
            return Err(Error::SqlParse(format!(
                "binder: INTERVAL unit {other:?} not supported (DAY, MONTH, YEAR only)"
            )))
        }
    };
    Ok((amount, unit))
}

/// Apply a signed interval to a day count. DAY is exact addition. MONTH/YEAR
/// decompose to civil (y, m, d), shift the absolute month index, then clamp
/// the day into the target month: `1996-01-31 + 1 MONTH = 1996-02-29`
/// (February has no 31st, so SQL pins it to the month's last valid day).
fn apply_interval(base_days: i32, signed_amount: i64, unit: IntervalUnit) -> Result<i32> {
    match unit {
        IntervalUnit::Day => {
            let delta = i32::try_from(signed_amount).map_err(|_| interval_overflow())?;
            base_days.checked_add(delta).ok_or_else(interval_overflow)
        }
        IntervalUnit::Month => add_months(base_days, signed_amount),
        IntervalUnit::Year => add_months(
            base_days,
            signed_amount
                .checked_mul(12)
                .ok_or_else(interval_overflow)?,
        ),
    }
}

/// Shift a day count by `delta_months`, clamping the day-of-month (see
/// `apply_interval` for the clamp rule).
fn add_months(base_days: i32, delta_months: i64) -> Result<i32> {
    let (year, month, day) = crate::types::civil::ymd_from_days(base_days);
    // Absolute 0-based month index (year*12 + month-1), shifted, then split
    // back with Euclidean division so negative deltas borrow correctly.
    let total = (year as i64) * 12 + (month as i64 - 1) + delta_months;
    let new_year = i32::try_from(total.div_euclid(12)).map_err(|_| interval_overflow())?;
    let new_month = (total.rem_euclid(12)) as u32 + 1;
    let clamped_day = day.min(last_day_of_month(new_year, new_month));
    Ok(crate::types::civil::days_from_ymd(
        new_year,
        new_month,
        clamped_day,
    ))
}

/// The last valid day of `(year, month)` — computed as the day before the
/// first of the following month, so leap Februaries fall out for free.
fn last_day_of_month(year: i32, month: u32) -> u32 {
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let first_of_next = crate::types::civil::days_from_ymd(next_year, next_month, 1);
    crate::types::civil::ymd_from_days(first_of_next - 1).2
}

fn interval_overflow() -> Error {
    Error::SqlParse("INTERVAL arithmetic overflowed the DATE range".into())
}

// -------- predicate binding -------------------------------------------------

fn bind_predicate<E: StorageEngine>(
    scope: &Scope,
    e: AstExpr,
    ctx: &mut SubqueryCtx<E>,
) -> Result<Predicate> {
    match e {
        AstExpr::BinaryOp { left, op, right } => match op {
            BinaryOperator::And => {
                let l = bind_predicate(scope, *left, ctx)?;
                let r = bind_predicate(scope, *right, ctx)?;
                Ok(Predicate::And(Box::new(l), Box::new(r)))
            }
            BinaryOperator::Or => {
                let l = bind_predicate(scope, *left, ctx)?;
                let r = bind_predicate(scope, *right, ctx)?;
                Ok(Predicate::Or(Box::new(l), Box::new(r)))
            }
            cmp => {
                let cmp_op = map_compare_op(&cmp)?;
                bind_compare(scope, cmp_op, *left, *right, ctx)
            }
        },
        AstExpr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => {
            let inner = bind_predicate(scope, *expr, ctx)?;
            Ok(Predicate::Not(Box::new(inner)))
        }
        // `[NOT] IN (subquery)` (H4b): bind the probe against the current
        // scope, bind the (uncorrelated) inner query into `in_subqueries`, and
        // emit an `InSubquery` leaf indexing its slot. The set is materialized
        // by the session; NULL-aware 3VL lives in `eval_in`.
        AstExpr::InSubquery {
            expr,
            subquery,
            negated,
        } => {
            let probe = bind_expression(scope, *expr, ctx)?;
            let plan = ctx.binder.bind_in_subquery(*subquery, scope, ctx.depth)?;
            let slot = ctx.in_subqueries.len();
            ctx.in_subqueries.push(plan);
            Ok(Predicate::InSubquery {
                expr: Some(probe),
                subquery: slot,
                negated,
            })
        }
        // `[NOT] EXISTS (subquery)`: the inner is capped at one row. If it made
        // NO correlated reference it is a statement constant → the uncorrelated
        // H4b `InSubquery` (materialized once). If it DID (H4c), route it to
        // `CorrelatedExists` with the outer columns it referenced (Q4, Q21, Q22)
        // — re-run per outer row.
        AstExpr::Exists { subquery, negated } => {
            let bound = ctx
                .binder
                .bind_exists_subquery(*subquery, scope, ctx.depth)?;
            if bound.outer_cols.is_empty() {
                let slot = ctx.in_subqueries.len();
                ctx.in_subqueries.push(bound.plan);
                Ok(Predicate::InSubquery {
                    expr: None,
                    subquery: slot,
                    negated,
                })
            } else {
                reject_nested_subqueries_in_correlated(&bound.plan)?;
                let slot = ctx.correlated_subqueries.len();
                ctx.correlated_subqueries.push(bound.plan);
                Ok(Predicate::CorrelatedExists {
                    subquery: slot,
                    outer_cols: bound.outer_cols,
                    negated,
                })
            }
        }
        // BETWEEN desugars to `expr >= low AND expr <= high`; NOT BETWEEN
        // wraps the whole thing in NOT. Kleene-correct: a NULL `expr` makes
        // both comparisons UNKNOWN, so BETWEEN is UNKNOWN and NOT BETWEEN is
        // NOT(UNKNOWN)=UNKNOWN — both drop the row under WHERE, matching SQL.
        // Range selectivity falls out of the existing And/compare estimation.
        AstExpr::Between {
            expr,
            negated,
            low,
            high,
        } => {
            let lower = bind_compare(scope, CompareOp::Gte, (*expr).clone(), *low, ctx)?;
            let upper = bind_compare(scope, CompareOp::Lte, *expr, *high, ctx)?;
            let between = Predicate::And(Box::new(lower), Box::new(upper));
            Ok(maybe_negate(between, negated))
        }
        // IN-list desugars to an OR-chain of equalities: `expr = a OR expr = b
        // OR …`. This is 3VL-EXACT for SQL: with a NULL in the list,
        // `x IN (1, NULL)` is TRUE when x=1 else UNKNOWN (never FALSE), and
        // `x NOT IN (1, NULL)` is NOT(UNKNOWN)=UNKNOWN → zero rows — the
        // classic behavior, reproduced for free by Kleene OR/NOT (pinned in
        // scalar.slt). Selectivity rides the existing Or-chain estimator.
        AstExpr::InList {
            expr,
            list,
            negated,
        } => {
            if list.is_empty() {
                return Err(Error::SqlParse(
                    "binder: IN-list requires at least one value".into(),
                ));
            }
            // WHY bound: the desugared Or-chain's depth equals the item count,
            // and every later pass that walks a Predicate — compile_3vl,
            // substitute_params, apply_predicate, shift_predicate, and Drop —
            // recurses to that same depth, so an unbounded list is an
            // unbounded native-stack risk (the repo rule that took
            // `flatten_conjuncts` iterative). 1000 is orders of magnitude above
            // TPC-H's largest IN-list (3), so it never refuses a real query.
            const MAX_IN_LIST_ITEMS: usize = 1000;
            if list.len() > MAX_IN_LIST_ITEMS {
                return Err(Error::SqlParse(format!(
                    "binder: IN-list has {} items, exceeding MAX_IN_LIST_ITEMS ({}) — the \
                     desugared OR-chain and the predicate passes that walk it recurse to a depth \
                     equal to the item count",
                    list.len(),
                    MAX_IN_LIST_ITEMS
                )));
            }
            // Postgres resolves ONE type for the probe and every item before
            // it converts a quoted item or parameter: `a IN (7, 2147483648,
            // '2147483648')` with an int4 `a` is a bigint list, so the quoted
            // item is a valid bigint rather than an out-of-range int4, and a
            // quoted probe takes the list's type. The probe is bound once; a
            // subquery in it is one slot shared by every equality.
            let probe = bind_compare_operand(scope, *expr, ctx)?;
            let items = list
                .into_iter()
                .map(|item| bind_compare_operand(scope, item, ctx))
                .collect::<Result<Vec<_>>>()?;
            let types = scope_column_types(scope);
            let common = common_type(&types, std::iter::once(&probe).chain(&items));
            let mut chain: Option<Predicate> = None;
            for item in items {
                let (l, r) = match common {
                    Some(common) => (
                        adopt(probe.clone(), common, Context::Compare)?,
                        adopt(item, common, Context::Compare)?,
                    ),
                    None => adopt_untyped(&types, probe.clone(), item, Context::Compare)?,
                };
                let eq = finish_compare(scope, &types, CompareOp::Eq, l, r)?;
                chain = Some(match chain {
                    None => eq,
                    Some(acc) => Predicate::Or(Box::new(acc), Box::new(eq)),
                });
            }
            let chain = chain.expect("non-empty list guarantees a chain");
            Ok(maybe_negate(chain, negated))
        }
        AstExpr::Like {
            negated,
            any: false,
            expr,
            pattern,
            escape_char,
        } => bind_like(scope, negated, *expr, *pattern, escape_char, ctx),
        AstExpr::Like { any: true, .. } => Err(refused("LIKE ANY")),
        // ILIKE (case-insensitive) has different matching semantics we don't
        // implement — a loud, named refusal rather than a silent LIKE.
        AstExpr::ILike { .. } => Err(Error::SqlParse(
            "binder: ILIKE (case-insensitive LIKE) is not supported".into(),
        )),
        // IS NULL / IS NOT NULL over any expression. The predicate is total
        // (never UNKNOWN), so IS NOT NULL is a plain NOT wrap.
        AstExpr::IsNull(inner) => Ok(Predicate::IsNull(bind_expression(scope, *inner, ctx)?)),
        AstExpr::IsNotNull(inner) => Ok(Predicate::Not(Box::new(Predicate::IsNull(
            bind_expression(scope, *inner, ctx)?,
        )))),
        AstExpr::Nested(inner) => bind_predicate(scope, *inner, ctx),
        other => Err(Error::SqlParse(format!(
            "binder: predicate shape unsupported: {:?}",
            other
        ))),
    }
}

/// Reject any subquery collected in a position whose bound IR has no place to
/// carry the inner plan and no session resolution path (a DML `WHERE`, a
/// `CASE` branch): a subquery there is a loud, named refusal rather than a
/// silently dropped filter or an unmaterialized set.
fn reject_unsupported_subqueries<E: StorageEngine>(
    ctx: &SubqueryCtx<E>,
    position: &str,
) -> Result<()> {
    if ctx.scalar_subqueries.is_empty()
        && ctx.in_subqueries.is_empty()
        && ctx.correlated_subqueries.is_empty()
    {
        Ok(())
    } else {
        Err(Error::SqlParse(format!(
            "binder: subqueries in {} are not supported yet",
            position
        )))
    }
}

/// Bind `e` in a position whose IR has no place for a subquery's plan (an
/// aggregate argument, an INSERT VALUES item, a table function argument): a
/// subquery there is a named refusal.
fn bind_plain_expression<E: StorageEngine>(
    scope: &Scope,
    e: AstExpr,
    binder: &Binder<E>,
    position: &str,
) -> Result<Expression> {
    let mut ctx = SubqueryCtx::new(binder, 0);
    let bound = bind_expression(scope, e, &mut ctx)?;
    reject_unsupported_subqueries(&ctx, position)?;
    Ok(bound)
}

/// A CORRELATED subquery's inner template is re-planned + executed PER OUTER ROW
/// by the session's correlated evaluator, which runs it with EMPTY subquery sets
/// and correlated evaluators (`build_correlated_evaluators`): it does not
/// materialize a nested IN/EXISTS set, splice a nested scalar, or build a nested
/// per-row evaluator. So a correlated template that itself carries a scalar / IN
/// / EXISTS / correlated subquery would silently mis-evaluate (its nested leaf
/// captures an empty set) — reject it loudly instead. None of the target TPC-H
/// queries nest a subquery inside a correlated one (Q20's nesting is the reverse:
/// a correlated scalar inside an UNCORRELATED IN, which the session's
/// `run_subquery` resolves recursively). Recorded lever: nested subqueries inside
/// a correlated subquery. This enforces the invariant `substitute_outer_refs`
/// relies on (a template's own subquery lists are empty).
fn reject_nested_subqueries_in_correlated(plan: &LogicalPlan) -> Result<()> {
    // A correlated template must be subquery-free at EVERY level: the per-outer-
    // row evaluator plans + runs it with no materialized sets and no nested
    // evaluators, so a subquery inside it has no home. H4d lifted the
    // derived-table restriction only for TOP-level statements (whose session
    // resolution recurses into `derived`); a correlated template gets no such
    // recursion, so a subquery hiding inside a derived table it contains is
    // caught here too (a plain derived table — no subqueries of its own — stays
    // legal inside a correlated template).
    if plan_contains_any_subquery(plan) {
        return Err(Error::SqlParse(
            "binder: a correlated subquery whose inner query itself contains a subquery is \
             not supported yet"
                .into(),
        ));
    }
    Ok(())
}

/// `row_number() OVER ([PARTITION BY cols] [ORDER BY cols])` in the SELECT
/// list (DB-53): records the window in `ctx` and binds the call as the input
/// row's number column. Every other window form is refused by name.
fn bind_window_call<E: StorageEngine>(
    scope: &Scope,
    func: &ast::Function,
    ctx: &mut SubqueryCtx<E>,
) -> Result<Expression> {
    let name = object_name_to_string(&func.name);
    let refuse = |what: &str| Err(Error::SqlParse(format!("binder: {what} is not supported")));
    let Some(column) = ctx.window_column else {
        return refuse(&format!("window function {name} outside the SELECT list"));
    };
    if name != "row_number" {
        return refuse(&format!("window function {name} (only row_number)"));
    }
    let ast::Function {
        name: _,
        uses_odbc_syntax,
        parameters,
        args,
        filter,
        null_treatment,
        over,
        within_group,
    } = func;
    let no_arguments = matches!(args, ast::FunctionArguments::List(list)
        if list.args.is_empty() && list.clauses.is_empty() && list.duplicate_treatment.is_none());
    if *uses_odbc_syntax
        || !matches!(parameters, ast::FunctionArguments::None)
        || !no_arguments
        || null_treatment.is_some()
        || !within_group.is_empty()
    {
        return refuse("row_number with arguments, IGNORE NULLS or WITHIN GROUP");
    }
    if filter.is_some() {
        return refuse("FILTER on a window function");
    }
    let spec = match over {
        Some(ast::WindowType::WindowSpec(spec)) => spec,
        Some(ast::WindowType::NamedWindow(_)) => return refuse("a named window"),
        None => unreachable!("the caller saw OVER"),
    };
    let ast::WindowSpec {
        window_name,
        partition_by,
        order_by,
        window_frame,
    } = spec;
    if window_name.is_some() {
        return refuse("a named window");
    }
    if window_frame.is_some() {
        return refuse("a window frame clause");
    }
    let partition = partition_by
        .iter()
        .map(|e| resolve_column_expr(scope, e))
        .collect::<Result<Vec<usize>>>()?;
    let mut order = Vec::with_capacity(order_by.len());
    for key in order_by {
        let descending = key.options.asc == Some(false);
        // NULLs sort last under ASC and first under DESC, as in Postgres.
        if key.with_fill.is_some() || key.options.nulls_first.is_some_and(|f| f != descending) {
            return refuse("WITH FILL or a non-default NULLS FIRST/LAST in a window ORDER BY");
        }
        let dir = if descending {
            OrderDir::Desc
        } else {
            OrderDir::Asc
        };
        order.push((resolve_column_expr(scope, &key.expr)?, dir));
    }
    let window = (partition, order);
    if ctx.window.as_ref().is_some_and(|w| *w != window) {
        return refuse("two different windows in one SELECT");
    }
    ctx.window = Some(window);
    Ok(Expression::Column(column))
}

/// The number column a window call reads.
fn row_number_column() -> ColumnDef {
    ColumnDef {
        name: "$row_number".into(),
        ty: ColumnType::Int64,
        nullable: false,
        default: None,
    }
}

/// Does a SELECT item hold the keyword OVER (a window call)? Read from the
/// item's tokens, as `inert_in_exists` does: a token scan cannot miss a node
/// kind. A miss would only make the call refused as outside the SELECT list.
fn has_over_keyword(item: &ast::SelectItem) -> bool {
    use sqlparser::dialect::GenericDialect;
    use sqlparser::keywords::Keyword;
    use sqlparser::tokenizer::{Token, Tokenizer};
    let text = item.to_string();
    let Ok(tokens) = Tokenizer::new(&GenericDialect {}, &text).tokenize() else {
        return false;
    };
    tokens
        .iter()
        .any(|t| matches!(t, Token::Word(w) if w.keyword == Keyword::OVER))
}

/// A SELECT whose window call was bound as column `columns.len() - 1` of its
/// input row becomes the same SELECT over a derived table: the FROM, the
/// WHERE and the window's sort (partition, then order) number the rows below;
/// the select list, ORDER BY and LIMIT run above, on the same coordinates
/// (`SELECT *` of the FROM keeps every input column where it was).
fn select_over_row_number(
    plan: LogicalPlan,
    partition: Vec<usize>,
    order: Vec<(usize, OrderDir)>,
    columns: Vec<ColumnDef>,
) -> LogicalPlan {
    let LogicalPlan::Select {
        table,
        joins,
        derived,
        scalar_subqueries,
        in_subqueries,
        correlated_subqueries,
        projection,
        aggregates,
        select_list,
        filter,
        order_by,
        having,
        limit,
    } = plan
    else {
        unreachable!("bind_select_core builds a Select");
    };
    assert!(
        aggregates.is_empty() && having.is_none(),
        "caller refused grouping"
    );
    assert!(scalar_subqueries.is_empty() && in_subqueries.is_empty());
    assert!(correlated_subqueries.is_empty());
    let mut keys: Vec<(usize, OrderDir)> = partition.iter().map(|&c| (c, OrderDir::Asc)).collect();
    keys.extend(order);
    let numbered = LogicalPlan::Select {
        table,
        joins,
        derived,
        scalar_subqueries: Vec::new(),
        in_subqueries: Vec::new(),
        correlated_subqueries: Vec::new(),
        projection: Vec::new(),
        aggregates: Vec::new(),
        select_list: Vec::new(),
        filter,
        order_by: keys,
        having: None,
        limit: None,
    };
    LogicalPlan::Select {
        table: WINDOW_ALIAS.into(),
        joins: Vec::new(),
        derived: vec![DerivedTable {
            alias: WINDOW_ALIAS.into(),
            plan: Box::new(LogicalPlan::RowNumber {
                input: Box::new(numbered),
                partition,
            }),
            schema: columns,
        }],
        scalar_subqueries: Vec::new(),
        in_subqueries: Vec::new(),
        correlated_subqueries: Vec::new(),
        projection,
        aggregates: Vec::new(),
        select_list,
        filter: None,
        order_by,
        having: None,
        limit,
    }
}

/// True if `plan` — or any derived table nested within it, recursively — carries
/// its own scalar / IN / correlated subquery. Drives
/// `reject_nested_subqueries_in_correlated`.
fn plan_contains_any_subquery(plan: &LogicalPlan) -> bool {
    if let LogicalPlan::Select {
        scalar_subqueries,
        in_subqueries,
        correlated_subqueries,
        derived,
        ..
    } = plan
    {
        !scalar_subqueries.is_empty()
            || !in_subqueries.is_empty()
            || !correlated_subqueries.is_empty()
            || derived.iter().any(|d| plan_contains_any_subquery(&d.plan))
    } else if let LogicalPlan::RecursiveUnion { start, step } = plan {
        plan_contains_any_subquery(start) || plan_contains_any_subquery(step)
    } else if let LogicalPlan::TableFunction { input, .. } | LogicalPlan::RowNumber { input, .. } =
        plan
    {
        plan_contains_any_subquery(input)
    } else if let LogicalPlan::UnionAll { branches, .. } = plan {
        branches.iter().any(plan_contains_any_subquery)
    } else {
        false
    }
}

/// Bind a comparison `left <op> right` with O13 operand narrowing — the
/// shared path for a plain comparison and for BETWEEN/IN desugaring.
/// Narrowing reconciles a literal operand with the compared column's type
/// (where the type is known here): runtime comparison is already exact
/// across numeric representations, but PkLookup/IndexScan lowering
/// key-encodes the literal against the column type strictly.
fn bind_compare<E: StorageEngine>(
    scope: &Scope,
    op: CompareOp,
    left: AstExpr,
    right: AstExpr,
    ctx: &mut SubqueryCtx<E>,
) -> Result<Predicate> {
    let l = bind_compare_operand(scope, left, ctx)?;
    let r = bind_compare_operand(scope, right, ctx)?;
    let types = scope_column_types(scope);
    let (l, r) = adopt_untyped(&types, l, r, Context::Compare)?;
    finish_compare(scope, &types, op, l, r)
}

/// The tail every comparison shares once untyped operands have their type:
/// O13 literal narrowing, then the comparability check.
fn finish_compare(
    scope: &Scope,
    types: &[ColumnType],
    op: CompareOp,
    l: Expression,
    r: Expression,
) -> Result<Predicate> {
    let (l, r) = float_compare_operands(types, l, r);
    let (l, r) = narrow_compare_operands(scope, l, r);
    check_comparable(types, op, &l, &r)?;
    Ok(Predicate::Compare {
        op,
        left: l,
        right: r,
    })
}

/// A comparison of a float8 with an integer or numeric is a float8 comparison
/// in Postgres (the other side converts to float8). Cast it here so every
/// comparison the plan holds is float-with-float: a hash join or an index
/// probe then never meets a float key beside an int key (their join keys
/// differ although `compare_sql` calls them equal), and a literal folds to a
/// float8 literal that probes a float index.
fn float_compare_operands(
    types: &[ColumnType],
    l: Expression,
    r: Expression,
) -> (Expression, Expression) {
    match (l.column_type(types), r.column_type(types)) {
        (Some(ColumnType::Float8), Some(other))
            if other != ColumnType::Float8 && is_number(&other) =>
        {
            (l, cast_to(r, ColumnType::Float8))
        }
        (Some(other), Some(ColumnType::Float8))
            if other != ColumnType::Float8 && is_number(&other) =>
        {
            (cast_to(l, ColumnType::Float8), r)
        }
        _ => (l, r),
    }
}

/// The number type rule for comparisons: two operands of known type must be
/// both numbers (int4, int8 and numeric compare exactly through
/// `Value::compare_sql`, so no cast is needed and a key lookup keeps its
/// column type), both text, or the same type; a date also compares with a
/// timestamp. Anything else has no operator in Postgres and is a bind error,
/// never an UNKNOWN that silently matches nothing.
fn check_comparable(
    types: &[ColumnType],
    op: CompareOp,
    l: &Expression,
    r: &Expression,
) -> Result<()> {
    let (Some(lt), Some(rt)) = (l.column_type(types), r.column_type(types)) else {
        return Ok(());
    };
    let comparable = (is_number(&lt) && is_number(&rt))
        || (is_text(&lt) && is_text(&rt))
        || std::mem::discriminant(&lt) == std::mem::discriminant(&rt)
        || matches!(
            (lt, rt),
            (ColumnType::Date, ColumnType::Timestamp) | (ColumnType::Timestamp, ColumnType::Date)
        );
    if comparable {
        Ok(())
    } else {
        let symbol = match op {
            CompareOp::Eq => "=",
            CompareOp::Neq => "<>",
            CompareOp::Lt => "<",
            CompareOp::Lte => "<=",
            CompareOp::Gt => ">",
            CompareOp::Gte => ">=",
        };
        Err(operator_missing(&lt, &rt, symbol))
    }
}

/// One comparison operand: a scalar subquery collapses to a placeholder — an
/// `Expression::SubqueryResult(slot)` when uncorrelated (the session substitutes
/// its value before planning), or an `Expression::CorrelatedScalar` when it
/// referenced the enclosing scope (H4c — Q2/Q17/Q20; re-run per outer row).
/// Anything else binds as an ordinary expression. A subquery is supported only
/// as a DIRECT operand here — one buried inside arithmetic (`x = (SELECT …) + 1`)
/// falls through to `bind_expression`'s loud refusal.
fn bind_compare_operand<E: StorageEngine>(
    scope: &Scope,
    e: AstExpr,
    ctx: &mut SubqueryCtx<E>,
) -> Result<Expression> {
    match e {
        AstExpr::Subquery(q) => Ok(collect_scalar_subquery(scope, *q, ctx)?.0),
        AstExpr::Nested(inner) => bind_compare_operand(scope, *inner, ctx),
        other => bind_expression(scope, other, ctx),
    }
}

/// Bind a scalar subquery into `ctx`'s lists: an uncorrelated one becomes a
/// `SubqueryResult` slot (resolved once per statement), a correlated one a
/// `CorrelatedScalar` (re-run per outer row). Returns the placeholder and the
/// subquery's output column type.
fn collect_scalar_subquery<E: StorageEngine>(
    scope: &Scope,
    q: Query,
    ctx: &mut SubqueryCtx<E>,
) -> Result<(Expression, ColumnType)> {
    let bound = ctx.binder.bind_scalar_subquery(q, scope, ctx.depth)?;
    let columns = bound.derived_columns()?;
    assert_eq!(columns.len(), 1, "bind_scalar_subquery checked the arity");
    let ty = columns[0].ty;
    if bound.outer_cols.is_empty() {
        let slot = ctx.scalar_subqueries.len();
        ctx.scalar_subqueries.push(bound.plan);
        return Ok((Expression::SubqueryResult(slot), ty));
    }
    reject_nested_subqueries_in_correlated(&bound.plan)?;
    let slot = ctx.correlated_subqueries.len();
    ctx.correlated_subqueries.push(bound.plan);
    let placeholder = Expression::CorrelatedScalar {
        subquery: slot,
        outer_cols: bound.outer_cols,
    };
    Ok((placeholder, ty))
}

/// A scalar subquery in value position (inside arithmetic, a function, a CASE
/// branch, a SELECT item, an UPDATE SET). The placeholder is wrapped in a
/// `Cast` to the subquery's output type, so the expression around it types at
/// bind time like one over a column (`int4_col + (SELECT int8 ...)` promotes),
/// and the `Compute` output schema can be inferred. A text result casts to the
/// widest `varchar`, so the cast never cuts a value. The direct compare operand
/// (`bind_compare_operand`) keeps the bare placeholder: its EXPLAIN shapes and
/// index lowering are pinned.
fn bind_scalar_subquery_value<E: StorageEngine>(
    scope: &Scope,
    q: Query,
    ctx: &mut SubqueryCtx<E>,
) -> Result<Expression> {
    let (placeholder, ty) = collect_scalar_subquery(scope, q, ctx)?;
    let to = match ty {
        ColumnType::Varchar(_) => ColumnType::Varchar(u16::MAX),
        other => other,
    };
    Ok(Expression::Cast {
        input: Box::new(placeholder),
        to,
    })
}

/// Wrap `pred` in `Not` when `negated` — the shared tail of BETWEEN, IN,
/// and LIKE desugaring.
fn maybe_negate(pred: Predicate, negated: bool) -> Predicate {
    if negated {
        Predicate::Not(Box::new(pred))
    } else {
        pred
    }
}

/// Bind `expr LIKE pattern` into `Predicate::Like` (NOT LIKE → `Not`).
/// The pattern must be a string literal and `expr` must infer Varchar/Char;
/// ESCAPE is refused. All three refusals are loud and named.
fn bind_like<E: StorageEngine>(
    scope: &Scope,
    negated: bool,
    expr: AstExpr,
    pattern: AstExpr,
    escape_char: Option<String>,
    ctx: &mut SubqueryCtx<E>,
) -> Result<Predicate> {
    if escape_char.is_some() {
        return Err(Error::SqlParse(
            "binder: LIKE ... ESCAPE is not supported".into(),
        ));
    }
    let pattern = match pattern {
        AstExpr::Value(ast::ValueWithSpan {
            value: AstValue::SingleQuotedString(s),
            ..
        }) => s,
        other => {
            return Err(Error::SqlParse(format!(
                "binder: LIKE pattern must be a string literal, got {other:?}"
            )))
        }
    };
    let operand = bind_expression(scope, expr, ctx)?;
    // The operand must be a string; refuse anything else at bind time rather
    // than let a non-string silently evaluate to UNKNOWN every row.
    match operand.column_type(&scope_column_types(scope)) {
        Some(ColumnType::Varchar(_) | ColumnType::Char(_)) => {}
        other => {
            return Err(Error::SqlParse(format!(
                "binder: LIKE requires a Varchar/Char operand, got {other:?}"
            )))
        }
    }
    Ok(maybe_negate(
        Predicate::Like {
            expr: operand,
            pattern,
        },
        negated,
    ))
}

/// When one comparison operand is a column and the other a literal, narrow
/// the literal to the column's type — but only when the conversion is
/// value-preserving (`Value::coerce_exact`): `WHERE int32_col = 5` carries
/// Int32(5) into plan lowering, `WHERE char_col = 'x'` a Char. A literal no
/// value of the column type can equal (`int32_col = 5000000000`) is left
/// untouched: it correctly matches nothing at runtime instead of erroring.
fn narrow_compare_operands(
    scope: &Scope,
    l: Expression,
    r: Expression,
) -> (Expression, Expression) {
    match (&l, &r) {
        (Expression::Column(i), Expression::Literal(v)) => {
            match column_type_at(scope, *i).and_then(|ty| v.coerce_exact(&ty)) {
                Some(narrowed) => (l, Expression::Literal(narrowed)),
                None => (l, r),
            }
        }
        (Expression::Literal(v), Expression::Column(i)) => {
            match column_type_at(scope, *i).and_then(|ty| v.coerce_exact(&ty)) {
                Some(narrowed) => (Expression::Literal(narrowed), r),
                None => (l, r),
            }
        }
        _ => (l, r),
    }
}

/// Column type at joined-tuple position `idx`, resolved through the
/// scope's table layout. `None` when out of range — the caller leaves the
/// operand untouched.
fn column_type_at(scope: &Scope, idx: usize) -> Option<ColumnType> {
    for t in &scope.tables {
        if idx >= t.column_offset && idx < t.column_offset + t.schema.columns.len() {
            return Some(t.schema.columns[idx - t.column_offset].ty);
        }
    }
    None
}

fn map_arith_op(op: &BinaryOperator) -> Result<BinaryOp> {
    match op {
        BinaryOperator::Plus => Ok(BinaryOp::Add),
        BinaryOperator::Minus => Ok(BinaryOp::Sub),
        BinaryOperator::Multiply => Ok(BinaryOp::Mul),
        BinaryOperator::Divide => Ok(BinaryOp::Div),
        other => Err(Error::SqlParse(format!(
            "binder: arithmetic op {:?} unsupported",
            other
        ))),
    }
}

fn map_compare_op(op: &BinaryOperator) -> Result<CompareOp> {
    match op {
        BinaryOperator::Eq => Ok(CompareOp::Eq),
        BinaryOperator::NotEq => Ok(CompareOp::Neq),
        BinaryOperator::Lt => Ok(CompareOp::Lt),
        BinaryOperator::LtEq => Ok(CompareOp::Lte),
        BinaryOperator::Gt => Ok(CompareOp::Gt),
        BinaryOperator::GtEq => Ok(CompareOp::Gte),
        other => Err(Error::SqlParse(format!(
            "binder: comparison op {:?} unsupported",
            other
        ))),
    }
}

// -------- DataType mapping --------------------------------------------------

/// One arm per type the engine stores; every modifier the parser can attach
/// is either honored or refused here, never dropped. Arms, by parser variant:
/// - `Int/Integer/Int4/BigInt/Int8(width)`: the MySQL display width has no
///   effect in Postgres (which rejects it); refused when written.
/// - `Varchar/CharacterVarying/CharVarying(length)`: `(n)` and `(n CHARACTERS)`
///   honored up to u16; no length (unbounded in Postgres), `(MAX)`, an
///   `OCTETS` unit and `(0)` refused.
/// - `Char/Character(length)`: same; bare `CHAR` is `CHAR(1)`.
/// - `Decimal/Numeric(info)`: `(p)` is scale 0 and `(p, s)` exact, as in
///   Postgres; bare `NUMERIC` is unconstrained (DB-04): each value keeps its
///   own scale, within `Decimal`'s digit limit.
/// - `Timestamp(precision, timezone)`: stored as UTC-free microseconds, so
///   only precision 6 (or none) and no time zone are honored.
/// - `Boolean/Bool`, `Date`: no modifiers.
/// - `Text`: the unbounded string (`VARCHAR(65535)`).
/// - `DOUBLE PRECISION`, `FLOAT8`, `FLOAT`, `FLOAT(25..=53)`: float8 (DB-01a);
///   `REAL`, `FLOAT4`, `FLOAT(1..=24)` (a 4-byte float) refused.
/// - everything else (SMALLINT, DOUBLE, BYTEA, TIME,
///   arrays, UNSIGNED, custom names): refused by the last arm.
fn map_data_type(t: &AstDataType) -> Result<ColumnType> {
    match t {
        // NOTE: `int4`/`int8`/`character varying` are Postgres spellings; this
        // shared mapping serves CREATE TABLE too, so those spell the same types there.
        AstDataType::Int(width) | AstDataType::Integer(width) | AstDataType::Int4(width) => {
            refuse_display_width("INT", width)?;
            Ok(ColumnType::Int32)
        }
        AstDataType::BigInt(width) | AstDataType::Int8(width) => {
            refuse_display_width("BIGINT", width)?;
            Ok(ColumnType::Int64)
        }
        AstDataType::Int2(_) | AstDataType::SmallInt(_) => Err(Error::SqlParse(
            "binder: 16-bit integers (smallint/int2) are not supported; use INT".into(),
        )),
        AstDataType::Varchar(n)
        | AstDataType::CharacterVarying(n)
        | AstDataType::CharVarying(n) => Ok(ColumnType::Varchar(character_length(
            "VARCHAR",
            n.as_ref(),
        )?)),
        // A bare CHAR is CHAR(1), as in Postgres.
        AstDataType::Char(None) | AstDataType::Character(None) => Ok(ColumnType::Char(1)),
        AstDataType::Char(n) | AstDataType::Character(n) => {
            Ok(ColumnType::Char(character_length("CHAR", n.as_ref())?))
        }
        // NOTE: TEXT is the engine's unbounded string, the same type as an
        // unbounded VARCHAR (accepted: Postgres treats them alike too).
        AstDataType::Text => Ok(ColumnType::Varchar(u16::MAX)),
        AstDataType::Boolean | AstDataType::Bool => Ok(ColumnType::Boolean),
        AstDataType::Decimal(info) | AstDataType::Numeric(info) => {
            if matches!(info, ast::ExactNumberInfo::None) {
                return Ok(ColumnType::Numeric);
            }
            let (precision, scale) = decimal_args(info)?;
            Ok(ColumnType::Decimal { precision, scale })
        }
        AstDataType::Timestamp(precision, timezone) => {
            if let Some(precision) = precision.filter(|p| *p != 6) {
                return Err(Error::SqlParse(format!(
                    "binder: TIMESTAMP({precision}) is not supported (only microsecond precision, 6)"
                )));
            }
            match timezone {
                ast::TimezoneInfo::None | ast::TimezoneInfo::WithoutTimeZone => {
                    Ok(ColumnType::Timestamp)
                }
                ast::TimezoneInfo::WithTimeZone | ast::TimezoneInfo::Tz => {
                    Err(refused("TIMESTAMP WITH TIME ZONE"))
                }
            }
        }
        AstDataType::Date => Ok(ColumnType::Date),
        // Postgres: FLOAT(p) is real for p in 1..=24 and double precision for
        // 25..=53; outside 1..=53 it is an error.
        AstDataType::DoublePrecision | AstDataType::Float8 | AstDataType::Float(None) => {
            Ok(ColumnType::Float8)
        }
        AstDataType::Float(Some(bits)) => match bits {
            25..=53 => Ok(ColumnType::Float8),
            1..=24 => Err(refused(&format!("FLOAT({bits}) (real, 4-byte float)"))),
            0 => Err(Error::SqlParse(
                "binder: precision for type float must be at least 1 bit".into(),
            )),
            _ => Err(Error::SqlParse(
                "binder: precision for type float must be less than 54 bits".into(),
            )),
        },
        AstDataType::Real | AstDataType::Float4 => Err(refused("REAL (4-byte float)")),
        other => Err(Error::SqlParse(format!(
            "binder: data type {:?} unsupported",
            other
        ))),
    }
}

fn refuse_display_width(type_name: &str, width: &Option<u64>) -> Result<()> {
    match width {
        None => Ok(()),
        Some(width) => Err(refused(&format!("{type_name}({width})"))),
    }
}

/// Bind-time check of a cast's source, shared by the plain and grouped binders.
/// A typed source must be a supported pair. A source with no type is allowed
/// only when it is a value that arrives later (NULL literal, parameter,
/// subquery result, outer column): NULL casts to NULL and the runtime cast is
/// total. A computed source with no type (`price + tax` with different scales)
/// is invalid, and the cast's own target type must not hide that: without this
/// check the statement would succeed with NULL.
fn check_cast_source(input: &Expression, types: &[ColumnType], to: &ColumnType) -> Result<()> {
    match input.column_type(types) {
        Some(from) if cast_supported(&from, to) => Ok(()),
        Some(from) => Err(Error::SqlParse(format!(
            "binder: cannot cast {from:?} to {to:?}"
        ))),
        None if matches!(
            input,
            Expression::Literal(_)
                | Expression::Parameter(_)
                | Expression::SubqueryResult(_)
                | Expression::CorrelatedScalar { .. }
        ) =>
        {
            Ok(())
        }
        None => Err(Error::SqlParse(
            "binder: cannot infer the type of the CAST operand (mismatched operand types?)".into(),
        )),
    }
}

/// Postgres types a small integer literal as integer, so `CAST(0 AS BOOLEAN)`
/// works; the binder's default is Int64. Shared by the plain and grouped binders.
fn cast_input_literal(input: Expression, to: &ColumnType) -> Expression {
    match (&input, to) {
        (Expression::Literal(Value::Int64(n)), ColumnType::Boolean) => match i32::try_from(*n) {
            Ok(narrow) => Expression::Literal(Value::Int32(narrow)),
            Err(_) => input,
        },
        _ => input,
    }
}

/// Target type of a cast. Differs from `map_data_type` for text: a bare
/// `VARCHAR` / `TEXT` is unbounded in Postgres (here the column maximum, so a
/// cast never truncates unless a length is written), and bare `CHAR` is `CHAR(1)`.
/// `TRY_CAST` / `SAFE_CAST` return NULL on failure — a different contract from
/// the erroring cast implemented here, so they are refused.
fn cast_target_type(kind: &ast::CastKind, t: &AstDataType, has_format: bool) -> Result<ColumnType> {
    if !matches!(kind, ast::CastKind::Cast | ast::CastKind::DoubleColon) {
        return Err(Error::SqlParse(format!(
            "binder: {kind:?} is not supported (only CAST and ::)"
        )));
    }
    // A FORMAT clause changes how text is read, so ignoring it would store
    // another value than the one the client wrote.
    if has_format {
        return Err(Error::SqlParse(
            "binder: CAST ... FORMAT is not supported".into(),
        ));
    }
    // An explicit length or precision must survive the narrowing to the column
    // types, so refuse what it cannot hold instead of wrapping or ignoring it.
    match t {
        AstDataType::Varchar(Some(ast::CharacterLength::IntegerLength { length, .. }))
        | AstDataType::CharacterVarying(Some(ast::CharacterLength::IntegerLength {
            length, ..
        }))
        | AstDataType::CharVarying(Some(ast::CharacterLength::IntegerLength { length, .. }))
        | AstDataType::Char(Some(ast::CharacterLength::IntegerLength { length, .. }))
        | AstDataType::Character(Some(ast::CharacterLength::IntegerLength { length, .. }))
            if *length > u64::from(u16::MAX) =>
        {
            return Err(Error::SqlParse(format!(
                "binder: string length {length} exceeds the maximum of {}",
                u16::MAX
            )));
        }
        _ => {}
    }
    match t {
        AstDataType::Varchar(None)
        | AstDataType::CharacterVarying(None)
        | AstDataType::CharVarying(None) => Ok(ColumnType::Varchar(u16::MAX)),
        other => map_data_type(other),
    }
}

/// A declared length above what a `u16` holds is an error, never a wrap to a
/// small limit (`VARCHAR(65537)` must not become `VARCHAR(1)`). Called only
/// with a written length for CHAR; a bare VARCHAR is refused (a CAST handles
/// it before reaching here, as unbounded).
fn character_length(type_name: &str, n: Option<&ast::CharacterLength>) -> Result<u16> {
    match n {
        Some(ast::CharacterLength::IntegerLength { length, unit }) => {
            if let Some(unit) = unit {
                return Err(refused(&format!("{type_name}({length} {unit})")));
            }
            if *length == 0 {
                return Err(refused(&format!("{type_name}(0)")));
            }
            u16::try_from(*length).map_err(|_| {
                Error::SqlParse(format!(
                    "binder: string length {length} exceeds the maximum of {}",
                    u16::MAX
                ))
            })
        }
        Some(ast::CharacterLength::Max) => Err(refused(&format!("{type_name}(MAX)"))),
        None => Err(refused(&format!("{type_name} without a length"))),
    }
}

/// The number type rule for UPDATE SET (rule 5): the value converts to the
/// column's type with the assignment conversion. A literal (written in, or a
/// prepared value under `bind_with_params`) converts now, so a value that
/// does not fit is refused before any row is written. A quoted literal or a
/// parameter parses as the column type; a number expression of another number
/// type is cast, which errors when the value does not fit (int8 into int4, too
/// many digits for the numeric) instead of wrapping or storing NULL. The
/// RESULT is converted, never the operands, so `n = b + 1` over a bigint `b`
/// and an int `n` adds as bigint and then range-checks. A non-literal of
/// another family is left to the table's type check, which refuses it.
fn assign_to_column(types: &[ColumnType], e: Expression, target: ColumnType) -> Result<Expression> {
    let e = match e {
        Expression::Literal(value) => {
            Expression::Literal(type_untyped(value, target, Context::Assign)?)
        }
        other => adopt(other, target, Context::Assign)?,
    };
    match e.column_type(types) {
        Some(ty) if is_number(&ty) && is_number(&target) && ty != target => Ok(cast_to(e, target)),
        _ => Ok(e),
    }
}

fn decimal_args(info: &ast::ExactNumberInfo) -> Result<(u8, u8)> {
    // Keep these as the parser's `u64` until validated — casting to `u8`
    // first would alias out-of-range values (e.g. `274 as u8 == 18`) past
    // the bounds check.
    let (precision, scale): (u64, u64) = match info {
        ast::ExactNumberInfo::None => (Decimal::MAX_COLUMN_PRECISION as u64, 0),
        ast::ExactNumberInfo::Precision(p) => (*p, 0),
        ast::ExactNumberInfo::PrecisionAndScale(p, s) => (*p, *s),
    };
    // A declared column stores an i64 mantissa (`MAX_COLUMN_PRECISION`).
    // Validate at the SQL surface so an out-of-range type can never reach
    // `Decimal::from_i64_with_scale`, whose precondition `assert!` would
    // otherwise crash the process on a later INSERT or read.
    if precision < 1 || precision > Decimal::MAX_COLUMN_PRECISION as u64 {
        return Err(Error::SqlParse(format!(
            "DECIMAL precision {} out of range 1..={}",
            precision,
            Decimal::MAX_COLUMN_PRECISION
        )));
    }
    if scale > precision {
        return Err(Error::SqlParse(format!(
            "DECIMAL scale {} exceeds precision {}",
            scale, precision
        )));
    }
    Ok((precision as u8, scale as u8))
}

// ===========================================================================
// Query reshaping (SQL-4): GROUP BY / ORDER BY on expressions, output aliases
// and positions, and SELECT DISTINCT.
//
// The plan IR groups and sorts on plain columns only. A query that needs more
// is rewritten, at the AST, into the same query over a derived table whose
// extra (hidden) columns hold the key expressions; the outer query groups or
// sorts on those columns and shows only the original items. Every planner and
// both execution models then run it unchanged. DISTINCT is a GROUP BY over
// all output columns (a group-only query), placed before ORDER BY and LIMIT.
// ===========================================================================

/// Alias of the derived table a reshaped query reads from.
const RESHAPE_ALIAS: &str = "$shape";

fn ast_ident(name: &str) -> AstExpr {
    AstExpr::Identifier(ast::Ident::new(name))
}

/// `e` without parentheses around it.
fn unnest(e: &AstExpr) -> &AstExpr {
    match e {
        AstExpr::Nested(inner) => unnest(inner),
        other => other,
    }
}

fn same_expr(a: &AstExpr, b: &AstExpr) -> bool {
    unnest(a) == unnest(b)
}

/// `a` and `b` are the same select item: equal expressions, or two spellings
/// (`id`, `t.id`) of one input column.
fn same_output_item(scope: &Scope, a: &AstExpr, b: &AstExpr) -> bool {
    if is_bare_column_expr(a) && is_bare_column_expr(b) {
        if let (Ok(Some(x)), Ok(Some(y))) = (as_bare_column(scope, a), as_bare_column(scope, b)) {
            return x == y;
        }
    }
    same_expr(a, b)
}

fn is_bare_column_expr(e: &AstExpr) -> bool {
    match unnest(e) {
        AstExpr::Identifier(_) => true,
        AstExpr::CompoundIdentifier(parts) => parts.len() == 2,
        _ => false,
    }
}

fn is_aggregate_call(e: &AstExpr) -> bool {
    matches!(unnest(e), AstExpr::Function(f)
        if is_aggregate_name(&object_name_to_string(&f.name)))
}

/// The column name a bare column reference shows as.
fn bare_column_name(e: &AstExpr) -> Option<String> {
    match unnest(e) {
        AstExpr::Identifier(id) => Some(id.value.clone()),
        AstExpr::CompoundIdentifier(parts) if parts.len() == 2 => Some(parts[1].value.clone()),
        _ => None,
    }
}

/// Rebuild `e`, trying `f` on each node first (`Some` replaces the node and
/// stops there). Descends only through the shapes the expression binders
/// accept; anything else is copied as is and fails to bind later if it names a
/// column the derived table lacks.
fn map_expr(e: &AstExpr, f: &mut dyn FnMut(&AstExpr) -> Option<AstExpr>) -> AstExpr {
    if let Some(replacement) = f(e) {
        return replacement;
    }
    let mut out = e.clone();
    match &mut out {
        AstExpr::BinaryOp { left, right, .. } => {
            **left = map_expr(left, f);
            **right = map_expr(right, f);
        }
        AstExpr::UnaryOp { expr, .. }
        | AstExpr::Cast { expr, .. }
        | AstExpr::Extract { expr, .. }
        | AstExpr::Trim { expr, .. } => **expr = map_expr(expr, f),
        // Predicates are values (SQL-10), so they appear in select lists.
        AstExpr::IsNull(expr) | AstExpr::IsNotNull(expr) => **expr = map_expr(expr, f),
        AstExpr::InList { expr, list, .. } => {
            **expr = map_expr(expr, f);
            for item in list {
                *item = map_expr(item, f);
            }
        }
        AstExpr::Between {
            expr, low, high, ..
        } => {
            **expr = map_expr(expr, f);
            **low = map_expr(low, f);
            **high = map_expr(high, f);
        }
        AstExpr::Like { expr, pattern, .. } => {
            **expr = map_expr(expr, f);
            **pattern = map_expr(pattern, f);
        }
        AstExpr::Substring {
            expr,
            substring_from,
            substring_for,
            ..
        } => {
            **expr = map_expr(expr, f);
            for part in substring_from.iter_mut().chain(substring_for.iter_mut()) {
                **part = map_expr(part, f);
            }
        }
        AstExpr::Nested(inner) => **inner = map_expr(inner, f),
        AstExpr::Function(func) => {
            if let ast::FunctionArguments::List(list) = &mut func.args {
                for arg in &mut list.args {
                    if let ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(x)) = arg {
                        *x = map_expr(x, f);
                    }
                }
            }
        }
        AstExpr::Position { expr, r#in } => {
            **expr = map_expr(expr, f);
            **r#in = map_expr(r#in, f);
        }
        AstExpr::Floor { expr, .. } => **expr = map_expr(expr, f),
        AstExpr::Case {
            operand,
            conditions,
            else_result,
        } => {
            if let Some(o) = operand {
                **o = map_expr(o, f);
            }
            for ast::CaseWhen { condition, result } in conditions.iter_mut() {
                *condition = map_expr(condition, f);
                *result = map_expr(result, f);
            }
            if let Some(x) = else_result {
                **x = map_expr(x, f);
            }
        }
        _ => {}
    }
    out
}

/// Position `n` (1-based) of the select list, as the expression it names.
fn item_at_position(items: &[(AstExpr, Option<String>)], n: &str, clause: &str) -> Result<AstExpr> {
    let position: usize = n.parse().unwrap_or(0);
    match position.checked_sub(1).and_then(|i| items.get(i)) {
        Some((expr, _)) => Ok(expr.clone()),
        None => Err(Error::SqlParse(format!(
            "binder: {clause} position {n} is not in the select list"
        ))),
    }
}

/// An unqualified name that is an output alias, as the item expression it
/// names; `None` when no item carries that alias.
fn item_by_alias(items: &[(AstExpr, Option<String>)], name: &str) -> Result<Option<AstExpr>> {
    let mut hits = items
        .iter()
        .filter(|(_, alias)| alias.as_deref() == Some(name))
        .map(|(expr, _)| expr);
    let Some(first) = hits.next() else {
        return Ok(None);
    };
    if hits.any(|other| !same_expr(first, other)) {
        return Err(Error::SqlParse(format!(
            "binder: '{name}' is ambiguous: several select items carry that alias"
        )));
    }
    Ok(Some(first.clone()))
}

/// Resolve one GROUP BY / ORDER BY operand: a position, or an output alias
/// (`prefer_alias`: ORDER BY prefers an alias over an input column of the same
/// name, GROUP BY the other way round), or the expression itself.
fn resolve_operand(
    scope: &Scope,
    items: &[(AstExpr, Option<String>)],
    e: &AstExpr,
    prefer_alias: bool,
    clause: &str,
) -> Result<AstExpr> {
    match unnest(e) {
        AstExpr::Value(ast::ValueWithSpan {
            value: AstValue::Number(n, _),
            ..
        }) => item_at_position(items, n, clause),
        AstExpr::Identifier(id) => {
            let is_input_column = !matches!(local_column_index(scope, &id.value), Ok(None));
            if prefer_alias || !is_input_column {
                if let Some(item) = item_by_alias(items, &id.value)? {
                    return Ok(item);
                }
            }
            Ok(e.clone())
        }
        _ => Ok(e.clone()),
    }
}

/// The select list as `(expression, alias)` pairs; a lone `*` expands to the
/// scope's columns. `None` for an item shape the normal path reports itself.
fn reshape_items(
    scope: &Scope,
    projection: &[ast::SelectItem],
) -> Option<Vec<(AstExpr, Option<String>)>> {
    if let [ast::SelectItem::Wildcard(_)] = projection {
        let mut items = Vec::new();
        for t in &scope.tables {
            let qualifier = t.alias.clone().unwrap_or_else(|| t.table_name.clone());
            for c in t.schema.columns.iter().filter(|c| !c.is_hidden()) {
                let parts = vec![ast::Ident::new(&qualifier), ast::Ident::new(&c.name)];
                items.push((AstExpr::CompoundIdentifier(parts), None));
            }
        }
        return Some(items);
    }
    projection
        .iter()
        .map(|item| match item {
            ast::SelectItem::UnnamedExpr(e) => Some((e.clone(), None)),
            ast::SelectItem::ExprWithAlias { expr, alias } => {
                Some((expr.clone(), Some(alias.value.clone())))
            }
            _ => None,
        })
        .collect()
}

/// DISTINCT together with GROUP BY (DB-22): DISTINCT runs over the grouped
/// rows, as `SELECT DISTINCT * FROM (<the query without DISTINCT>)`. The outer
/// query has no GROUP BY, so this does not fire again on it. A sort or limit
/// would have to move to the outer query; that is not built.
fn distinct_over_grouped(q: &Query) -> Result<Option<Query>> {
    let SetExpr::Select(select) = &*q.body else {
        return Ok(None);
    };
    let grouped = matches!(&select.group_by,
        ast::GroupByExpr::Expressions(keys, _) if !keys.is_empty());
    if !grouped || !matches!(select.distinct, Some(ast::Distinct::Distinct)) {
        return Ok(None);
    }
    if q.order_by.is_some() || q.limit.is_some() || q.offset.is_some() {
        return Err(Error::SqlParse(
            "binder: DISTINCT together with GROUP BY and ORDER BY, LIMIT or OFFSET \
             is not supported"
                .into(),
        ));
    }
    let mut inner = (**select).clone();
    inner.distinct = None;
    let outer = ast::Select {
        projection: vec![ast::SelectItem::Wildcard(
            ast::WildcardAdditionalOptions::default(),
        )],
        group_by: group_by_of(Vec::new()),
        having: None,
        distinct: Some(ast::Distinct::Distinct),
        ..derived_select(select, with_select(q, inner))
    };
    Ok(Some(with_select(q, outer)))
}

/// `t.*`, or `*` beside other items (DB-22): each becomes the qualified
/// columns it names (`t.a, t.b`), in FROM order, without hidden columns; `None`
/// when the select list has neither (a lone `*` stays the plain projection).
fn expand_wildcards(scope: &Scope, q: &Query) -> Result<Option<Query>> {
    let SetExpr::Select(select) = &*q.body else {
        return Ok(None);
    };
    let mixed = select.projection.len() > 1
        && select
            .projection
            .iter()
            .any(|item| matches!(item, ast::SelectItem::Wildcard(_)));
    let qualified = select
        .projection
        .iter()
        .any(|item| matches!(item, ast::SelectItem::QualifiedWildcard(..)));
    if !mixed && !qualified {
        return Ok(None);
    }
    let columns_of = |t: &ScopedTable| -> Vec<ast::SelectItem> {
        let qualifier = t.alias.clone().unwrap_or_else(|| t.table_name.clone());
        t.schema
            .columns
            .iter()
            .filter(|c| !c.is_hidden())
            .map(|c| {
                let parts = vec![ast::Ident::new(&qualifier), ast::Ident::new(&c.name)];
                ast::SelectItem::UnnamedExpr(AstExpr::CompoundIdentifier(parts))
            })
            .collect()
    };
    let mut projection = Vec::with_capacity(select.projection.len());
    for item in &select.projection {
        match item {
            ast::SelectItem::Wildcard(_) => {
                projection.extend(scope.tables.iter().flat_map(columns_of));
            }
            ast::SelectItem::QualifiedWildcard(
                ast::SelectItemQualifiedWildcardKind::ObjectName(name),
                _,
            ) => {
                let name = object_name_to_string(name);
                let table = scope
                    .tables
                    .iter()
                    .find(|t| t.alias.as_deref().unwrap_or(&t.table_name) == name)
                    .ok_or_else(|| {
                        Error::SqlParse(format!("table or alias '{name}' not in FROM scope"))
                    })?;
                projection.extend(columns_of(table));
            }
            ast::SelectItem::QualifiedWildcard(..) => {
                return Err(Error::SqlParse(
                    "binder: `<expression>.*` is not supported".into(),
                ))
            }
            other => projection.push(other.clone()),
        }
    }
    let mut select = (**select).clone();
    select.projection = projection;
    Ok(Some(with_select(q, select)))
}

/// A derived-table name for hidden column `index` of kind `prefix`, or the
/// preferred visible name when it is not taken yet.
fn unique_name(used: &mut Vec<String>, preferred: Option<String>, prefix: &str) -> String {
    let name = match preferred {
        Some(p) if !used.contains(&p) => p,
        _ => format!("{prefix}{}", used.len()),
    };
    used.push(name.clone());
    name
}

fn select_item(expr: AstExpr, name: &str) -> ast::SelectItem {
    ast::SelectItem::ExprWithAlias {
        expr,
        alias: ast::Ident::new(name),
    }
}

/// `inner` as the only FROM relation of a copy of `outer`'s select.
fn derived_select(outer: &ast::Select, inner: Query) -> ast::Select {
    let mut select = outer.clone();
    select.from = vec![ast::TableWithJoins {
        relation: TableFactor::Derived {
            lateral: false,
            subquery: Box::new(inner),
            alias: Some(ast::TableAlias {
                name: ast::Ident::new(RESHAPE_ALIAS),
                columns: Vec::new(),
            }),
        },
        joins: Vec::new(),
    }];
    select.selection = None;
    select.distinct = None;
    select
}

fn with_select(q: &Query, select: ast::Select) -> Query {
    let mut out = q.clone();
    out.body = Box::new(SetExpr::Select(Box::new(select)));
    out
}

fn group_by_of(keys: Vec<AstExpr>) -> ast::GroupByExpr {
    ast::GroupByExpr::Expressions(keys, Vec::new())
}

/// Rewrite `q` into the normal form the binder core handles, or `None` when
/// it already is in that form.
fn reshape_query(scope: &Scope, q: &Query) -> Result<Option<Query>> {
    let SetExpr::Select(select) = &*q.body else {
        return Ok(None);
    };
    let ast::GroupByExpr::Expressions(group_given, modifiers) = &select.group_by else {
        return Ok(None);
    };
    let order_given: Vec<&ast::OrderByExpr> = q.order_by.iter().flat_map(order_keys).collect();
    if !modifiers.is_empty()
        || (select.distinct.is_none() && group_given.is_empty() && order_given.is_empty())
    {
        return Ok(None);
    }
    let Some(items) = reshape_items(scope, &select.projection) else {
        return Ok(None);
    };

    // Group keys: GROUP BY entries resolved, or for DISTINCT the whole output.
    let mut keys: Vec<AstExpr> = Vec::new();
    for g in group_given {
        let key = resolve_operand(scope, &items, g, false, "GROUP BY")?;
        if expr_contains_aggregate(&key) {
            return Err(Error::SqlParse(
                "binder: aggregate functions are not allowed in GROUP BY".into(),
            ));
        }
        keys.push(key);
    }
    let items_aggregate = items.iter().any(|(e, _)| expr_contains_aggregate(e));
    let distinct = match &select.distinct {
        None => false,
        Some(ast::Distinct::Distinct) => true,
        Some(ast::Distinct::On(_)) => {
            unreachable!("distinct_on_over_row_number rewrites DISTINCT ON first")
        }
    };
    assert!(
        !distinct || group_given.is_empty(),
        "distinct_over_grouped rewrites DISTINCT with GROUP BY first"
    );
    // An aggregate-only query yields one row, so DISTINCT changes nothing.
    let distinct = distinct && !items_aggregate;
    if distinct {
        keys = items.iter().map(|(e, _)| e.clone()).collect();
    }
    let mut unique_keys: Vec<AstExpr> = Vec::new();
    for key in keys {
        if !unique_keys.iter().any(|k| same_expr(k, &key)) {
            unique_keys.push(key);
        }
    }
    let keys = unique_keys;
    let aggregated = !keys.is_empty() || items_aggregate;

    // ORDER BY operands resolved; each is then direct (the binder core sorts
    // on it as is) or needs a hidden column.
    let mut order: Vec<(AstExpr, Option<bool>)> = Vec::new();
    for obe in &order_given {
        let operand = resolve_operand(scope, &items, &obe.expr, true, "ORDER BY")?;
        if distinct && !keys.iter().any(|k| same_output_item(scope, k, &operand)) {
            return Err(Error::SqlParse(
                "binder: for SELECT DISTINCT, ORDER BY expressions must appear in the select list"
                    .into(),
            ));
        }
        order.push((operand, obe.options.asc));
    }
    let direct = |e: &AstExpr| {
        is_bare_column_expr(e)
            || (aggregated && is_aggregate_call(e))
            || keys.iter().any(|k| same_expr(k, e))
    };
    let order_needs_column = order.iter().any(|(e, _)| !direct(e));
    let keys_need_column = keys.iter().any(|k| !is_bare_column_expr(k));

    let reshaped = if order_needs_column {
        sort_over_derived(q, select, &items, &keys, &order)
    } else if keys_need_column {
        group_over_derived(scope, q, select, &items, &keys, &order)
    } else {
        // Plain-column keys and direct sort keys: only the clauses change.
        let mut select = (**select).clone();
        select.group_by = group_by_of(keys);
        select.distinct = None;
        // `SELECT *` over group keys lists the expanded columns, so each one
        // must be a key (the binder refuses the others).
        let wildcard_grouped = !group_given.is_empty()
            && matches!(select.projection[..], [ast::SelectItem::Wildcard(_)]);
        if distinct || wildcard_grouped {
            select.projection = items
                .iter()
                .map(|(e, a)| match a {
                    Some(name) => select_item(e.clone(), name),
                    None => ast::SelectItem::UnnamedExpr(e.clone()),
                })
                .collect();
        }
        let mut out = with_select(q, select);
        if let Some(ob) = &mut out.order_by {
            for (obe, (operand, _)) in order_keys_mut(ob).iter_mut().zip(&order) {
                obe.expr = operand.clone();
            }
        }
        out
    };
    Ok((reshaped != *q).then_some(reshaped))
}

/// `SELECT DISTINCT ON (keys) items FROM ... WHERE ... ORDER BY order` (DB-53)
/// keeps the first row of each group of equal keys, in ORDER BY order. It is
/// rewritten onto `row_number()`:
///
/// ```sql
/// SELECT $s.. FROM (
///   SELECT items AS $s.., order AS $o.., keys AS $o..,
///          row_number() OVER (PARTITION BY keys ORDER BY order) AS $rn
///   FROM ... WHERE ...) AS $shape
/// WHERE $rn = 1 ORDER BY $o.. LIMIT ...
/// ```
///
/// A window reads bare columns only, so when a key or an ORDER BY operand is
/// an expression, one more derived table computes them first. Keys equal as
/// in DISTINCT (NULL equals NULL). Rows that tie on the whole ORDER BY are
/// an arbitrary pick in Postgres too.
fn distinct_on_over_row_number(scope: &Scope, q: &Query) -> Result<Option<Query>> {
    let SetExpr::Select(select) = &*q.body else {
        return Ok(None);
    };
    let Some(ast::Distinct::On(on_given)) = &select.distinct else {
        return Ok(None);
    };
    let refuse = |what: &str| -> Result<Option<Query>> {
        Err(Error::SqlParse(format!(
            "binder: DISTINCT ON {what} is not supported"
        )))
    };
    let grouped = !matches!(&select.group_by, ast::GroupByExpr::Expressions(k, m) if k.is_empty() && m.is_empty());
    let Some(items) = reshape_items(scope, &select.projection) else {
        return refuse("with this select list");
    };
    if grouped || select.having.is_some() || items.iter().any(|(e, _)| expr_contains_aggregate(e)) {
        return refuse("together with GROUP BY, HAVING or an aggregate");
    }
    if select.projection.iter().any(has_over_keyword) {
        return refuse("together with a window function");
    }
    let mut keys: Vec<AstExpr> = Vec::with_capacity(on_given.len());
    for key in on_given {
        keys.push(resolve_operand(scope, &items, key, true, "DISTINCT ON")?);
    }
    let mut order: Vec<ast::OrderByExpr> = Vec::new();
    for obe in q.order_by.iter().flat_map(order_keys) {
        let mut obe = obe.clone();
        obe.expr = resolve_operand(scope, &items, &obe.expr, true, "ORDER BY")?;
        order.push(obe);
    }
    // Postgres's rule: the ORDER BY starts with the keys (any order, repeats
    // allowed), and once it holds anything else, every key was already seen.
    let is_key = |e: &AstExpr| keys.iter().any(|k| same_output_item(scope, k, e));
    let prefix = order.iter().take_while(|o| is_key(&o.expr)).count();
    let all_keys_in_prefix = keys.iter().all(|k| {
        order[..prefix]
            .iter()
            .any(|o| same_output_item(scope, k, &o.expr))
    });
    let later_key = order[prefix..].iter().any(|o| is_key(&o.expr));
    if later_key || (prefix < order.len() && !all_keys_in_prefix) {
        return Err(Error::SqlParse(
            "binder: SELECT DISTINCT ON expressions must match initial ORDER BY expressions".into(),
        ));
    }

    // The window's operands as hidden columns: the ORDER BY operands, then the
    // keys the ORDER BY does not hold (only when there is no ORDER BY tail).
    let mut used: Vec<String> = Vec::new();
    let mut inner_items = Vec::new();
    let mut outer_items = Vec::new();
    for (expr, alias) in &items {
        let preferred = alias.clone().or_else(|| bare_column_name(expr));
        let name = unique_name(&mut used, preferred, "$s");
        inner_items.push(select_item(expr.clone(), &name));
        outer_items.push(ast::SelectItem::UnnamedExpr(ast_ident(&name)));
    }
    let mut hidden: Vec<(AstExpr, String)> = Vec::new();
    for operand in order.iter().map(|o| &o.expr).chain(&keys) {
        if !hidden
            .iter()
            .any(|(e, _)| same_output_item(scope, e, operand))
        {
            let name = unique_name(&mut used, None, "$o");
            hidden.push((operand.clone(), name));
        }
    }
    let name_of = |e: &AstExpr| -> String {
        let (_, name) = hidden
            .iter()
            .find(|(h, _)| same_output_item(scope, h, e))
            .expect("every key and ORDER BY operand has a hidden column");
        name.clone()
    };
    let window_reads_columns = hidden.iter().all(|(e, _)| is_bare_column_expr(e));
    // Where the window reads its operands: straight from the FROM when they are
    // bare columns, else from the `$o` columns of one more derived table.
    let operand_of = |e: &AstExpr| {
        if window_reads_columns {
            e.clone()
        } else {
            ast_ident(&name_of(e))
        }
    };
    let window_order: Vec<ast::OrderByExpr> = order
        .iter()
        .map(|o| ast::OrderByExpr {
            expr: operand_of(&o.expr),
            ..o.clone()
        })
        .collect();
    let row_number = AstExpr::Function(ast::Function {
        name: ast::ObjectName::from(vec![ast::Ident::new("row_number")]),
        uses_odbc_syntax: false,
        parameters: ast::FunctionArguments::None,
        args: ast::FunctionArguments::List(ast::FunctionArgumentList {
            duplicate_treatment: None,
            args: Vec::new(),
            clauses: Vec::new(),
        }),
        filter: None,
        null_treatment: None,
        over: Some(ast::WindowType::WindowSpec(ast::WindowSpec {
            window_name: None,
            partition_by: keys.iter().map(operand_of).collect(),
            order_by: window_order,
            window_frame: None,
        })),
        within_group: Vec::new(),
    });
    let rn_name = unique_name(&mut used, None, "$rn");

    let mut numbered = select.clone();
    numbered.distinct = None;
    numbered.projection = if window_reads_columns {
        let mut list = inner_items;
        list.extend(hidden.iter().map(|(e, name)| select_item(e.clone(), name)));
        list
    } else {
        // The extra level: items and operands computed below the window.
        let mut computed = select.clone();
        computed.distinct = None;
        computed.projection = inner_items;
        computed
            .projection
            .extend(hidden.iter().map(|(e, name)| select_item(e.clone(), name)));
        let mut below = with_select(q, *computed);
        below.order_by = None;
        below.limit = None;
        numbered = Box::new(derived_select(select, below));
        numbered.projection = used[..items.len()]
            .iter()
            .chain(hidden.iter().map(|(_, name)| name))
            .map(|name| ast::SelectItem::UnnamedExpr(ast_ident(name)))
            .collect();
        numbered.projection.clone()
    };
    numbered.projection.push(select_item(row_number, &rn_name));
    let mut numbered = with_select(q, *numbered);
    numbered.order_by = None;
    numbered.limit = None;

    let mut outer_select = derived_select(select, numbered);
    outer_select.projection = outer_items;
    outer_select.selection = Some(AstExpr::BinaryOp {
        left: Box::new(ast_ident(&rn_name)),
        op: ast::BinaryOperator::Eq,
        right: Box::new(AstExpr::value(AstValue::Number("1".into(), false))),
    });
    let mut outer = with_select(q, outer_select);
    if let Some(ob) = &mut outer.order_by {
        let outer_order = order
            .iter()
            .map(|o| ast::OrderByExpr {
                expr: ast_ident(&name_of(&o.expr)),
                ..o.clone()
            })
            .collect();
        *order_keys_mut(ob) = outer_order;
    }
    assert!(outer != *q, "the rewrite removes DISTINCT ON");
    Ok(Some(outer))
}

/// ORDER BY on expressions: the sort runs over a derived table whose hidden
/// `$o` columns hold the sort expressions next to the (renamed) select items.
fn sort_over_derived(
    q: &Query,
    select: &ast::Select,
    items: &[(AstExpr, Option<String>)],
    keys: &[AstExpr],
    order: &[(AstExpr, Option<bool>)],
) -> Query {
    let mut used: Vec<String> = Vec::new();
    let mut inner_items = Vec::new();
    let mut outer_items = Vec::new();
    for (expr, alias) in items {
        let preferred = alias.clone().or_else(|| bare_column_name(expr));
        let name = unique_name(&mut used, preferred, "$s");
        inner_items.push(select_item(expr.clone(), &name));
        outer_items.push(ast::SelectItem::UnnamedExpr(ast_ident(&name)));
    }
    let mut outer_order = Vec::new();
    for (operand, asc) in order {
        let name = unique_name(&mut used, None, "$o");
        inner_items.push(select_item(operand.clone(), &name));
        outer_order.push(ast::OrderByExpr {
            expr: ast_ident(&name),
            options: ast::OrderByOptions {
                asc: *asc,
                nulls_first: None,
            },
            with_fill: None,
        });
    }
    let mut inner_select = select.clone();
    inner_select.projection = inner_items;
    // The inner query is bound again, so a key that resolved to a number
    // literal goes back as the position it came from, never as the number.
    let keys = keys.iter().map(|key| match unnest(key) {
        AstExpr::Value(ast::ValueWithSpan {
            value: AstValue::Number(..),
            ..
        }) => items
            .iter()
            .position(|(item, _)| same_expr(item, key))
            .map_or_else(
                || key.clone(),
                |i| AstExpr::value(AstValue::Number((i + 1).to_string(), false)),
            ),
        _ => key.clone(),
    });
    inner_select.group_by = group_by_of(keys.collect());
    inner_select.distinct = None;
    let mut inner = with_select(q, inner_select);
    inner.order_by = None;
    inner.limit = None;
    let mut outer = with_select(
        q,
        ast::Select {
            projection: outer_items,
            group_by: group_by_of(Vec::new()),
            having: None,
            ..derived_select(select, inner)
        },
    );
    if let Some(ob) = &mut outer.order_by {
        *order_keys_mut(ob) = outer_order;
    }
    outer
}

/// GROUP BY on expressions: the rows are projected first into a derived table
/// (`$g` columns for the keys, `$a` columns for the aggregate arguments), and
/// the select list, HAVING and ORDER BY are rewritten over those columns.
fn group_over_derived(
    scope: &Scope,
    q: &Query,
    select: &ast::Select,
    items: &[(AstExpr, Option<String>)],
    keys: &[AstExpr],
    order: &[(AstExpr, Option<bool>)],
) -> Query {
    let mut used: Vec<String> = Vec::new();
    let mut inner_items: Vec<ast::SelectItem> = Vec::new();
    let mut key_names: Vec<(AstExpr, String)> = Vec::new();
    for key in keys {
        let name = unique_name(&mut used, bare_column_name(key), "$g");
        inner_items.push(select_item(key.clone(), &name));
        key_names.push((key.clone(), name));
    }
    let mut args: Vec<(AstExpr, String)> = Vec::new();
    let mut rewrite = |e: &AstExpr| -> Option<AstExpr> {
        // `same_output_item`: a key `id` also stands for the item `t.id`.
        if let Some((_, name)) = key_names
            .iter()
            .find(|(k, _)| same_output_item(scope, k, e))
        {
            return Some(ast_ident(name));
        }
        let AstExpr::Function(func) = e else {
            return None;
        };
        // A scalar function is rewritten through its arguments by `map_expr`.
        if !is_aggregate_name(&object_name_to_string(&func.name)) {
            return None;
        }
        let mut func = func.clone();
        if let ast::FunctionArguments::List(list) = &mut func.args {
            // The arguments, and the keys of an ORDER BY inside the call
            // (`string_agg(x, ',' ORDER BY y)`), all read the derived table.
            let mut operands: Vec<&mut AstExpr> = Vec::new();
            for arg in &mut list.args {
                if let ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(x)) = arg {
                    operands.push(x);
                }
            }
            for clause in &mut list.clauses {
                if let ast::FunctionArgumentClause::OrderBy(keys) = clause {
                    operands.extend(keys.iter_mut().map(|key| &mut key.expr));
                }
            }
            for x in operands {
                let name = match args.iter().find(|(a, _)| a == x) {
                    Some((_, name)) => name.clone(),
                    None => {
                        let name = unique_name(&mut used, None, "$a");
                        inner_items.push(select_item(x.clone(), &name));
                        args.push((x.clone(), name.clone()));
                        name
                    }
                };
                *x = ast_ident(&name);
            }
        }
        Some(AstExpr::Function(func))
    };
    let outer_items: Vec<ast::SelectItem> = items
        .iter()
        .map(|(expr, alias)| {
            let rewritten = map_expr(expr, &mut rewrite);
            // A shown column keeps its original name.
            match alias.clone().or_else(|| bare_column_name(expr)) {
                Some(name) if is_bare_column_expr(expr) || alias.is_some() => {
                    select_item(rewritten, &name)
                }
                _ => ast::SelectItem::UnnamedExpr(rewritten),
            }
        })
        .collect();
    let having = select.having.as_ref().map(|h| map_expr(h, &mut rewrite));
    let order_exprs: Vec<AstExpr> = order
        .iter()
        .map(|(e, _)| map_expr(e, &mut rewrite))
        .collect();
    let group_by: Vec<AstExpr> = key_names.iter().map(|(_, n)| ast_ident(n)).collect();

    let mut inner_select = select.clone();
    inner_select.projection = inner_items;
    inner_select.group_by = group_by_of(Vec::new());
    inner_select.having = None;
    inner_select.distinct = None;
    let mut inner = with_select(q, inner_select);
    inner.order_by = None;
    inner.limit = None;
    let mut outer = with_select(
        q,
        ast::Select {
            projection: outer_items,
            group_by: group_by_of(group_by),
            having,
            ..derived_select(select, inner)
        },
    );
    if let Some(ob) = &mut outer.order_by {
        for (obe, expr) in order_keys_mut(ob).iter_mut().zip(order_exprs) {
            obe.expr = expr;
        }
    }
    outer
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::BufferPoolManager;
    use crate::engines::btree::BTreeEngine;
    use crate::sql::frontend::parse;
    use crate::storage::FileDiskManager;
    use tempfile::TempDir;

    fn fresh_catalog() -> (Binder<BTreeEngine>, TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let dm = FileDiskManager::create(&path).unwrap();
        let bpm = BufferPoolManager::new(256, dm);
        let engine = Arc::new(BTreeEngine::new(bpm).unwrap());
        let catalog = Arc::new(Catalog::open(engine).unwrap());
        (Binder::new(catalog), dir)
    }

    fn bind_first(binder: &Binder<BTreeEngine>, sql: &str) -> LogicalPlan {
        let stmts = parse(sql).unwrap();
        binder.bind(stmts.into_iter().next().unwrap()).unwrap()
    }

    // ---- CREATE TABLE ----

    #[test]
    fn create_table_inline_pk() {
        let (binder, _dir) = fresh_catalog();
        let plan = bind_first(
            &binder,
            "CREATE TABLE t (id INT PRIMARY KEY, name VARCHAR(20))",
        );
        match plan {
            LogicalPlan::CreateTable {
                name,
                columns,
                primary_key,
                if_not_exists: _,
            } => {
                assert_eq!(name, "t");
                assert_eq!(columns.len(), 2);
                assert_eq!(columns[0].name, "id");
                assert_eq!(columns[0].ty, ColumnType::Int32);
                assert_eq!(columns[1].name, "name");
                assert_eq!(columns[1].ty, ColumnType::Varchar(20));
                assert_eq!(primary_key, vec![0]);
            }
            other => panic!("expected CreateTable, got {:?}", other),
        }
    }

    #[test]
    fn create_table_decimal_and_table_pk() {
        let (binder, _dir) = fresh_catalog();
        let plan = bind_first(
            &binder,
            "CREATE TABLE warehouse (\
                 w_id INT NOT NULL, \
                 w_ytd DECIMAL(12,2) NOT NULL, \
                 PRIMARY KEY (w_id))",
        );
        match plan {
            LogicalPlan::CreateTable {
                columns,
                primary_key,
                ..
            } => {
                assert_eq!(columns[0].ty, ColumnType::Int32);
                assert!(!columns[0].nullable);
                assert_eq!(
                    columns[1].ty,
                    ColumnType::Decimal {
                        precision: 12,
                        scale: 2
                    }
                );
                assert_eq!(primary_key, vec![0]);
            }
            _ => panic!(),
        }
    }

    #[test]
    fn create_table_rejects_decimal_scale_over_max() {
        // Q-31 regression: DECIMAL with precision/scale > 18 was accepted by
        // the binder, then panicked `Decimal::from_i64_with_scale`'s assert on
        // a subsequent INSERT/read. Found by the Q-29 cargo-fuzz targets
        // (`tuple_decode` / `keyenc_decode`), which fed raw u8 scales.
        let (binder, _dir) = fresh_catalog();
        let stmts = parse("CREATE TABLE t (x DECIMAL(30, 25), id INT, PRIMARY KEY (id))").unwrap();
        let err = binder
            .bind(stmts.into_iter().next().unwrap())
            .expect_err("DECIMAL(30,25) must be rejected at bind time");
        let msg = format!("{err:?}");
        assert!(
            msg.contains("DECIMAL"),
            "expected a DECIMAL range error, got: {msg}"
        );
    }

    #[test]
    fn create_table_accepts_decimal_at_max_scale() {
        // The boundary (scale == precision == MAX_SCALE) must still bind.
        let (binder, _dir) = fresh_catalog();
        let plan = bind_first(
            &binder,
            "CREATE TABLE t (x DECIMAL(18, 18) NOT NULL, id INT, PRIMARY KEY (id))",
        );
        match plan {
            LogicalPlan::CreateTable { columns, .. } => assert_eq!(
                columns[0].ty,
                ColumnType::Decimal {
                    precision: 18,
                    scale: 18
                }
            ),
            other => panic!("expected CreateTable, got {:?}", other),
        }
    }

    #[test]
    fn create_table_without_primary_key_gets_a_hidden_last_key_column() {
        let (binder, _dir) = fresh_catalog();
        match bind_first(&binder, "CREATE TABLE t (id INT)") {
            LogicalPlan::CreateTable {
                columns,
                primary_key,
                ..
            } => {
                assert_eq!(columns.len(), 2);
                assert!(columns[1].is_hidden() && columns[1].is_counter());
                assert_eq!(primary_key, vec![1]);
            }
            other => panic!("expected CreateTable, got {other:?}"),
        }
    }

    // Helper: install a warehouse schema so the remaining tests can resolve names.
    fn binder_with_warehouse() -> (Binder<BTreeEngine>, TempDir) {
        let (binder, dir) = fresh_catalog();
        let plan = bind_first(
            &binder,
            "CREATE TABLE warehouse (\
                 w_id INT NOT NULL, \
                 w_ytd DECIMAL(12,2) NOT NULL, \
                 w_name VARCHAR(10) NOT NULL, \
                 PRIMARY KEY (w_id))",
        );
        // We need to actually create the table in the catalog so subsequent
        // binds can resolve it. Run the CreateTable plan through the catalog.
        match plan {
            LogicalPlan::CreateTable {
                name,
                columns,
                primary_key,
                if_not_exists: _,
            } => {
                let schema = Schema {
                    name: name.clone(),
                    table_id: crate::catalog::TableId(0), // will be assigned by catalog
                    columns,
                    primary_key,
                };
                binder.catalog.create_table(name, schema).unwrap();
            }
            _ => panic!(),
        }
        (binder, dir)
    }

    // ---- INSERT ----

    #[test]
    fn insert_values_in_schema_order() {
        let (binder, _dir) = binder_with_warehouse();
        let plan = bind_first(
            &binder,
            "INSERT INTO warehouse VALUES (1, 1000.00, 'north')",
        );
        match plan {
            LogicalPlan::Insert { table, rows } => {
                assert_eq!(table, "warehouse");
                assert_eq!(rows.len(), 1);
                assert!(matches!(&rows[0][0], Expression::Literal(Value::Int32(1))));
                assert!(matches!(
                    &rows[0][1],
                    Expression::Literal(Value::Decimal(d)) if d.mantissa() == 100000 && d.scale() == 2
                ));
                assert!(matches!(
                    &rows[0][2],
                    Expression::Literal(Value::Varchar(s)) if s == "north"
                ));
            }
            _ => panic!(),
        }
    }

    #[test]
    fn insert_with_column_list_reorders() {
        let (binder, _dir) = binder_with_warehouse();
        let plan = bind_first(
            &binder,
            "INSERT INTO warehouse (w_name, w_id, w_ytd) VALUES ('south', 2, 500.00)",
        );
        match plan {
            LogicalPlan::Insert { rows, .. } => {
                // Always materialized in schema order [w_id, w_ytd, w_name].
                assert!(matches!(&rows[0][0], Expression::Literal(Value::Int32(2))));
                assert!(matches!(
                    &rows[0][2],
                    Expression::Literal(Value::Varchar(s)) if s == "south"
                ));
            }
            _ => panic!(),
        }
    }

    // ---- SELECT ----

    #[test]
    fn select_star_no_where_no_limit() {
        let (binder, _dir) = binder_with_warehouse();
        let plan = bind_first(&binder, "SELECT * FROM warehouse");
        match plan {
            LogicalPlan::Select {
                table,
                joins,
                derived,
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
                assert_eq!(table, "warehouse");
                assert!(joins.is_empty());
                assert!(derived.is_empty());
                assert!(aggregates.is_empty());
                assert!(order_by.is_empty());
                assert!(projection.is_empty(), "SELECT * → empty projection");
                assert!(select_list.is_empty(), "SELECT * → identity display");
                assert!(filter.is_none());
                assert!(having.is_none());
                assert!(limit.is_none());
            }
            _ => panic!(),
        }
    }

    #[test]
    fn select_with_projection_where_and_limit() {
        let (binder, _dir) = binder_with_warehouse();
        let plan = bind_first(
            &binder,
            "SELECT w_name, w_ytd FROM warehouse WHERE w_id = 1 LIMIT 5",
        );
        match plan {
            LogicalPlan::Select {
                projection,
                filter,
                limit,
                ..
            } => {
                assert_eq!(projection, vec![2, 1]);
                assert!(matches!(filter, Some(Predicate::Compare { .. })));
                assert_eq!(limit, Some(5));
            }
            _ => panic!(),
        }
    }

    #[test]
    fn select_where_and_or_not_compose() {
        let (binder, _dir) = binder_with_warehouse();
        let plan = bind_first(
            &binder,
            "SELECT w_id FROM warehouse WHERE w_id > 0 AND NOT (w_id = 5 OR w_id = 7)",
        );
        match plan {
            LogicalPlan::Select {
                filter: Some(Predicate::And(_, b)),
                ..
            } => {
                assert!(matches!(*b, Predicate::Not(_)));
            }
            _ => panic!("expected And(_, Not(...))"),
        }
    }

    #[test]
    fn select_unknown_column_errors() {
        let (binder, _dir) = binder_with_warehouse();
        let stmts = parse("SELECT bogus FROM warehouse").unwrap();
        let err = binder.bind(stmts.into_iter().next().unwrap()).unwrap_err();
        assert!(matches!(err, Error::SqlParse(ref m) if m.contains("bogus")));
    }

    #[test]
    fn select_in_list_over_max_items_errors() {
        // The IN-list desugars to an Or-chain whose depth equals the item
        // count, and the predicate passes that later walk it recurse that
        // deep, so the binder refuses a list past MAX_IN_LIST_ITEMS (1000)
        // rather than risk a native-stack overflow. A 1001-item list
        // (`0..=1000`) trips the named refusal. No 1001-item slt exists (it
        // would be unwieldy); this unit test is the guard instead.
        let (binder, _dir) = binder_with_warehouse();
        let items = (0..=1000)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!("SELECT w_id FROM warehouse WHERE w_id IN ({items})");
        let stmts = parse(&sql).unwrap();
        let err = binder.bind(stmts.into_iter().next().unwrap()).unwrap_err();
        assert!(
            matches!(err, Error::SqlParse(ref m)
                if m.contains("MAX_IN_LIST_ITEMS") && m.contains("1001") && m.contains("1000")),
            "expected a MAX_IN_LIST_ITEMS refusal naming the count and limit, got: {err:?}"
        );
    }

    // ---- UPDATE ----

    #[test]
    fn update_set_with_compound_expr() {
        // TPC-C Payment shape: UPDATE warehouse SET w_ytd = w_ytd + 100 WHERE w_id = 1
        let (binder, _dir) = binder_with_warehouse();
        let plan = bind_first(
            &binder,
            "UPDATE warehouse SET w_ytd = w_ytd + 100.00 WHERE w_id = 1",
        );
        match plan {
            LogicalPlan::Update {
                set_clauses,
                filter,
                ..
            } => {
                assert_eq!(set_clauses.len(), 1);
                assert_eq!(set_clauses[0].0, 1); // w_ytd is index 1
                assert!(matches!(
                    set_clauses[0].1,
                    Expression::BinaryOp {
                        op: BinaryOp::Add,
                        ..
                    }
                ));
                assert!(filter.is_some());
            }
            _ => panic!(),
        }
    }

    // ---- DELETE ----

    #[test]
    fn delete_with_where() {
        let (binder, _dir) = binder_with_warehouse();
        let plan = bind_first(&binder, "DELETE FROM warehouse WHERE w_id = 99");
        match plan {
            LogicalPlan::Delete { table, filter, .. } => {
                assert_eq!(table, "warehouse");
                assert!(filter.is_some());
            }
            _ => panic!(),
        }
    }

    // ---- Transaction control + EXPLAIN ----

    #[test]
    fn transaction_control_binds() {
        let (binder, _dir) = fresh_catalog();
        assert!(matches!(
            bind_first(&binder, "BEGIN"),
            LogicalPlan::BeginTxn
        ));
        assert!(matches!(
            bind_first(&binder, "COMMIT"),
            LogicalPlan::CommitTxn
        ));
        assert!(matches!(
            bind_first(&binder, "ROLLBACK"),
            LogicalPlan::AbortTxn
        ));
    }

    #[test]
    fn explain_wraps_inner_plan() {
        let (binder, _dir) = binder_with_warehouse();
        let plan = bind_first(&binder, "EXPLAIN SELECT w_id FROM warehouse");
        match plan {
            LogicalPlan::Explain(inner) => {
                assert!(matches!(*inner, LogicalPlan::Select { .. }));
            }
            _ => panic!(),
        }
    }

    // ---- Unsupported shapes ----

    #[test]
    fn self_join_binds_with_alias_and_qualified_predicate() {
        // Replaces the legacy "JOINs reject" test — P13.1 adds the JOIN
        // surface. Self-join with aliases is the strictest qualification
        // test: same table on both sides, so resolution must rely on
        // aliases (`w` vs `w2`) to disambiguate columns.
        let (binder, _dir) = binder_with_warehouse();
        let stmts =
            parse("SELECT * FROM warehouse w JOIN warehouse w2 ON w.w_id = w2.w_id").unwrap();
        let plan = binder.bind(stmts.into_iter().next().unwrap()).unwrap();
        match plan {
            LogicalPlan::Select { table, joins, .. } => {
                assert_eq!(table, "warehouse");
                assert_eq!(joins.len(), 1);
                assert_eq!(joins[0].right_table, "warehouse");
                assert_eq!(joins[0].right_alias.as_deref(), Some("w2"));
                let on = joins[0].on.as_ref().expect("ON predicate");
                match on {
                    Predicate::Compare {
                        op: crate::sql::ir::expr::CompareOp::Eq,
                        left,
                        right,
                    } => {
                        // Left is `w.w_id` (column 0 of warehouse; tuple
                        // offset 0). Right is `w2.w_id` (column 0 of the
                        // second `warehouse`; tuple offset 3 — warehouse
                        // has 3 columns).
                        match (left, right) {
                            (Expression::Column(l), Expression::Column(r)) => {
                                assert_eq!(*l, 0);
                                assert_eq!(*r, 3);
                            }
                            _ => panic!("expected Column-Column ON"),
                        }
                    }
                    _ => panic!("expected Eq ON predicate"),
                }
            }
            _ => panic!(),
        }
    }
}
