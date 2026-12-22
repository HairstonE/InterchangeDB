//! `Session<E>` — user-facing SQL entry point.
//!
//! Owns a `Database<E>` (for txn lifecycle) and a `Catalog<E>` (for schema
//! lookup). One `Session` per connection. `execute(sql)` does the full
//! parse → bind → plan → run pipeline and returns a `QueryResult`.
//!
//! ## Transaction lifecycle
//!
//! - `BEGIN` / `COMMIT` / `ROLLBACK` toggle `current_txn`.
//! - Writes (INSERT/UPDATE/DELETE) outside an explicit txn are wrapped in
//!   an implicit single-statement transaction — auto-begin on entry,
//!   auto-commit on Ok, auto-abort on Err.
//! - Reads (SELECT) outside an explicit txn use the `AUTO_COMMIT` TxnEngine
//!   handle — cheap, no WAL begin/commit pair.
//!
//! ## What's NOT here (yet)
//!
//! - Multi-statement `execute("a; b")` — single statement per call.
//!   Callers wanting batches loop.
//! - Workload log — Step 8.
//!
//! ## Prepared statements (P13.7)
//!
//! `Session::prepare(sql)` parses + binds once, returning a
//! `PreparedStatement` that holds the resulting `LogicalPlan`. Every
//! call to `Session::execute_prepared(ps, params)` substitutes the
//! parameter values, re-plans (cheap — no parsing/binding), and runs.
//!
//! Parameter placeholders use `$1`, `$2`, … syntax (1-based). The
//! anonymous `?` form requires occurrence-order tracking in the binder
//! and is deferred — Phase 14 territory.

use sqlparser::ast::Statement;
use std::collections::hash_map::DefaultHasher;
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use crate::catalog::{Catalog, ColumnDef, Schema};
use crate::common::{Error, Result};
use crate::database::Database;
use crate::execution::build::TableCache;
use crate::execution::{ExecModel, Tuple};
use crate::sql::binder::Binder;
use crate::sql::binder::MAX_DERIVED_DEPTH;
use crate::sql::frontend::parse;
use crate::sql::ir::expr::{Expression, SubquerySlice, MORE_THAN_ONE_ROW};
use crate::sql::ir::logical::{DerivedTable, LogicalPlan, TableFunctionCall};
use crate::sql::ir::physical::PhysOp;
use crate::sql::plan_cache::{
    is_cacheable_shape, keeps_physical, planner_fingerprint, values_identical, CachedPhysical,
    PlanCacheStats, PlanEntry, PLAN_CACHE_SQL_BYTES_MAX,
};
use crate::sql::planner::{PhysicalPlan, Planner};
use crate::sql::workload_log::WorkloadLog;
use crate::sql::{CorrelatedEvaluator, InSubquerySet};
use crate::storage::StorageEngine;
use crate::txn::engine::TxnEngine;
use crate::txn::{TxnId, TxnMode};
use crate::types::Value;

/// Upper bound on rows an uncorrelated `IN` subquery may materialize into a
/// set. These rows are already in memory (the inner query ran to completion),
/// so this is a guard against a pathologically large set. The row count is
/// user-triggerable (any subquery can return arbitrarily many rows), so
/// exceeding it is a returned error, NOT a panic — per the max-bound rule
/// (see `materialize_in_set`).
const MAX_IN_SUBQUERY_ROWS: usize = 1 << 20;

thread_local! {
    /// How many correlated evaluations are running on this thread, one inside
    /// another (see `CorrelatedDepth`).
    static CORRELATED_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A guard on the nesting of per-row correlated evaluations: each evaluator
/// call holds one while its inner query plans and runs. WHY a bound: an inner
/// query that itself evaluated per-row subqueries would recurse once per
/// level, and the binder's own nesting bound (`MAX_DERIVED_DEPTH`) is the
/// number reused here. NOTE: the binder refuses a subquery inside a correlated
/// one today, so the depth never passes 1; the guard keeps the bound explicit
/// when that refusal is lifted.
struct CorrelatedDepth;

impl CorrelatedDepth {
    fn enter() -> Result<CorrelatedDepth> {
        let depth = CORRELATED_DEPTH.with(|d| d.get());
        if depth >= MAX_DERIVED_DEPTH {
            return Err(Error::SqlParse(format!(
                "correlated subqueries evaluated per row nested deeper than {MAX_DERIVED_DEPTH} \
                 levels are not supported"
            )));
        }
        CORRELATED_DEPTH.with(|d| d.set(depth + 1));
        Ok(CorrelatedDepth)
    }
}

impl Drop for CorrelatedDepth {
    fn drop(&mut self) {
        CORRELATED_DEPTH.with(|d| {
            assert!(d.get() > 0, "correlated depth underflow");
            d.set(d.get() - 1);
        });
    }
}

/// A parsed + bound SQL statement, ready for repeated execution with
/// different parameter bindings. Returned by `Session::prepare`.
#[derive(Debug, Clone)]
pub struct PreparedStatement {
    /// The statement bound once, at prepare, with its parameters untyped.
    pub logical: LogicalPlan,
    /// The parsed statement, bound again with the values at each execution.
    statement: Statement,
}

/// Outcome of a single `Session::execute` call.
#[derive(Debug)]
pub enum QueryResult {
    /// SELECT result. `schema` describes the columns of `rows`.
    Rows { schema: Schema, rows: Vec<Tuple> },
    /// Row count from INSERT / UPDATE / DELETE.
    Affected(u64),
    /// DDL or transaction-control acknowledgment.
    Ack,
    /// EXPLAIN plan as a rendered tree.
    Explain(String),
}

pub struct Session<E: StorageEngine + 'static> {
    database: Arc<Database<E>>,
    catalog: Arc<Catalog<E>>,
    binder: Binder<E>,
    current_txn: Option<TxnId>,
    /// Wall clock (UTC microseconds) read at the start of the current
    /// transaction, or of the running statement outside a block: `now()`.
    transaction_start_micros: i64,
    log: Option<Arc<WorkloadLog>>,
    planner: Planner,
    execution_model: ExecModel,
    /// How many times a correlated subquery's inner query was planned: once
    /// per statement for its kept plan, and once more per outer row the kept
    /// plan cannot take (DB-57). Read by `correlated_plan_count`.
    correlated_plans: Arc<AtomicU64>,
    /// Whether a read shares the result of a derived table that appears
    /// several times with one plan (DB-62). Always on but for tests, which
    /// turn it off to compare against unshared execution.
    share_derived: bool,
    /// Whether a recursive step keeps the rows of its base table scans
    /// across rounds (DB-76). Always on but for tests. NOTE: it changes how
    /// a plan is run, not how it is built, so it is not in `plan_config`.
    keep_base_scans: bool,
    /// `planner_fingerprint` of `planner`, kept so a statement does not hash
    /// the planner's parameters at every execution (DB-70).
    planner_fingerprint: u64,
    /// Whether `execute` uses the database's plan cache (DB-70). On unless a
    /// test or an ablation turns it off.
    plan_cache_enabled: bool,
    /// How many times this session planned a statement itself, not the
    /// inner query of one of its subqueries (DB-96). Read by
    /// `statement_plan_count`.
    statement_plans: u64,
}

/// The scalar subquery values one resolution splices into a plan as
/// literals, in resolution order over every SELECT of that plan (its own,
/// its derived tables', its union branches', its recursive parts').
/// NOTE (DB-96): the values inside a subquery's own inner query (a scalar
/// in a scalar) are not here: they go into that query's plan, which is made
/// at every execution, and reach the kept plan only through the outer
/// value, which is here.
#[derive(Default)]
struct BakedScalars {
    values: Vec<Value>,
    /// Whether a NULL stood in for a scalar subquery that did not run (one
    /// under LIMIT 0). A plan with a stand-in is never kept nor reused.
    stand_in: bool,
}

impl<E: StorageEngine + 'static> Session<E> {
    pub fn new(database: Arc<Database<E>>, catalog: Arc<Catalog<E>>) -> Self {
        let binder = Binder::new(catalog.clone());
        Self {
            database,
            catalog,
            binder,
            current_txn: None,
            transaction_start_micros: 0,
            log: None,
            planner: Planner::default(),
            execution_model: ExecModel::default(),
            correlated_plans: Arc::new(AtomicU64::new(0)),
            share_derived: true,
            keep_base_scans: true,
            planner_fingerprint: planner_fingerprint(&Planner::default()),
            plan_cache_enabled: true,
            statement_plans: 0,
        }
    }

    /// Turn the plan cache (DB-70) off or on for this session. Off, every
    /// statement is parsed, bound and planned, as before the cache.
    pub fn set_plan_cache(&mut self, on: bool) {
        self.plan_cache_enabled = on;
    }

    /// Counters of the database's plan cache (shared by all its sessions).
    pub fn plan_cache_stats(&self) -> PlanCacheStats {
        self.catalog.plan_cache().stats()
    }

    /// A hash of every switch of this session that changes how a statement
    /// is bound, planned or rewritten. It is part of the plan cache key, so
    /// two sessions share an entry only if they agree on all of them. A new
    /// switch is one more element of the tuple.
    fn plan_config(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        (
            self.planner_fingerprint,
            self.execution_model.name(),
            self.share_derived,
            self.binder.filter_pushdown(),
        )
            .hash(&mut hasher);
        hasher.finish()
    }

    /// How many times this session planned a statement itself (DB-96): the
    /// proof that a kept plan was used.
    pub fn statement_plan_count(&self) -> u64 {
        self.statement_plans
    }

    /// How many times this session planned a correlated subquery's inner
    /// query (DB-57): the proof that a statement plans each one once.
    pub fn correlated_plan_count(&self) -> u64 {
        self.correlated_plans.load(Ordering::Relaxed)
    }

    /// Test switch: turn off (or back on) the sharing of derived table
    /// results within a statement (DB-62), so a test can compare the two.
    pub fn set_derived_sharing(&mut self, on: bool) {
        self.share_derived = on;
    }

    /// Test switch: turn off (or back on) the keeping of base table scans
    /// across the rounds of a recursive step (DB-76).
    pub fn set_keep_base_scans(&mut self, on: bool) {
        self.keep_base_scans = on;
    }

    /// Test switch: turn off (or back on) the push of a filter on a derived
    /// table into its plan (DB-68), so a test can compare the two.
    pub fn set_filter_pushdown(&mut self, on: bool) {
        self.binder.set_filter_pushdown(on);
    }

    /// Swap the planner strategy for subsequent statements. Defaults to
    /// rule-based; the Phase 16/18 harness uses this to run the same
    /// workload through each `PlannerStrategy`. (Future: a `SET planner`
    /// pragma drives this.)
    pub fn set_planner(&mut self, planner: Planner) {
        self.planner_fingerprint = planner_fingerprint(&planner);
        self.planner = planner;
    }

    /// Name of the active planner strategy.
    pub fn planner_name(&self) -> &'static str {
        self.planner.name()
    }

    /// Swap the execution model (Volcano pull vs. push) for subsequent
    /// statements. Defaults to Volcano. Both produce identical results; the
    /// Phase 16 harness uses this to benchmark the two.
    pub fn set_execution_model(&mut self, model: ExecModel) {
        self.execution_model = model;
    }

    /// Name of the active execution model.
    pub fn execution_model_name(&self) -> &'static str {
        self.execution_model.name()
    }

    /// Attach a workload log. Each subsequent `execute` call appends one
    /// entry before parsing — captures intent including malformed SQL.
    pub fn with_log(mut self, log: Arc<WorkloadLog>) -> Self {
        self.log = Some(log);
        self
    }

    /// Run a single SQL statement.
    pub fn execute(&mut self, sql: &str) -> Result<QueryResult> {
        if let Some(ref log) = self.log {
            if let Err(e) = log.append(sql) {
                // Best-effort logging. Disk-full / IO errors shouldn't
                // crash a working session; surface to stderr and move on.
                eprintln!("workload log append failed: {}", e);
            }
        }
        // DB-70: the schema version is read once, BEFORE the lookup and the
        // bind. A change that lands later bumps it after it is visible, so an
        // entry made from this read is dropped at the next lookup.
        let use_cache = self.plan_cache_enabled && sql.len() <= PLAN_CACHE_SQL_BYTES_MAX;
        let config = self.plan_config();
        let version = self.catalog.schema_version();
        if use_cache {
            if let Some(entry) = self.catalog.plan_cache().get(sql, config, version) {
                return match entry.physical() {
                    Some(cached) => self.execute_planned(&entry, &cached),
                    None => self.execute_logical(entry.logical.clone(), Some(entry.clone())),
                };
            }
        }
        let stmts = parse(sql)?;
        if stmts.is_empty() {
            return Ok(QueryResult::Ack);
        }
        if stmts.len() > 1 {
            return Err(Error::SqlParse(
                "session: multiple statements per execute() not supported".into(),
            ));
        }
        let stmt = stmts.into_iter().next().unwrap();
        // A `$n` has no value here: substituting nothing refuses the statement
        // before any work, instead of running it with the parameter as NULL.
        let logical = self
            .binder
            .bind_with_source(stmt, sql)?
            .substitute_params(&[])?;
        let entry = (use_cache && is_cacheable_shape(&logical)).then(|| {
            let entry = Arc::new(PlanEntry::new(sql, config, version, logical.clone()));
            self.catalog.plan_cache().insert(entry.clone());
            entry
        });
        self.execute_logical(logical, entry)
    }

    /// Whether the session currently has an explicit transaction open.
    pub fn in_transaction(&self) -> bool {
        self.current_txn.is_some()
    }

    /// P13.7: Parse + bind a SQL statement, returning a
    /// `PreparedStatement` that can be executed many times with
    /// different parameter values. Parsing is paid once, and the bind
    /// here reports the statement's errors at prepare time; each
    /// `execute_prepared` call binds again with the values and re-plans
    /// against the current catalog state.
    pub fn prepare(&self, sql: &str) -> Result<PreparedStatement> {
        let stmts = parse(sql)?;
        if stmts.is_empty() {
            return Err(Error::SqlParse("prepare: empty SQL".into()));
        }
        if stmts.len() > 1 {
            return Err(Error::SqlParse(
                "prepare: multiple statements per prepare() not supported".into(),
            ));
        }
        let statement = stmts.into_iter().next().unwrap();
        let logical = self.binder.bind(statement.clone())?;
        Ok(PreparedStatement { logical, statement })
    }

    /// Execute a previously-prepared statement with bound parameters.
    /// `params[i]` substitutes for `$(i+1)` placeholders in the SQL.
    pub fn execute_prepared(
        &mut self,
        ps: &PreparedStatement,
        params: &[Value],
    ) -> Result<QueryResult> {
        // DB-01b: the values are bound as the literals they are, so every
        // typing rule runs over the whole statement and a prepared statement
        // types exactly like the same statement with its values written in.
        // Substituting values into the plan bound at prepare would keep the
        // types guessed there (`($1 + 1) + 2` with a bigint).
        // NOTE: this costs one bind per execution (planning already runs per
        // execution); the share is measured in the DB-01b round 3 report.
        let logical = self.binder.bind_with_params(ps.statement.clone(), params)?;
        self.execute_logical(logical, None)
    }

    // -----------------------------------------------------------------------
    // Logical dispatch
    // -----------------------------------------------------------------------

    /// Set up the thread-local state a statement's expressions read: the
    /// clock for `now()` (fresh at every execution, cached plan or not) and
    /// the counter source for `nextval`.
    fn begin_statement(&mut self) {
        // A fault parked by an earlier use of this thread must not reach this statement.
        crate::sql::ir::cast::clear_cast_fault();
        // One clock reading per transaction; outside a block, one per statement
        // (BEGIN reads it here, then the block keeps it).
        if self.current_txn.is_none() {
            self.transaction_start_micros = wall_clock_micros();
        }
        crate::sql::ir::function::set_transaction_start_micros(self.transaction_start_micros);
        // Weak: the thread-local outlives this session, and a logged catalog
        // holds the database, whose directory lock must go with the session.
        let catalog = Arc::downgrade(&self.catalog);
        crate::sql::ir::function::set_counter_source(std::rc::Rc::new(move |table_id, column| {
            let catalog = catalog
                .upgrade()
                .ok_or_else(|| Error::Internal("counter source outlived its session".into()))?;
            catalog.next_counter_value(crate::catalog::TableId(table_id), column)
        }));
    }

    /// `cached` is the plan cache entry of this statement, if it has one: a
    /// statement that plans with no per-execution state stores its physical
    /// plan there (DB-70).
    fn execute_logical(
        &mut self,
        logical: LogicalPlan,
        cached: Option<Arc<PlanEntry>>,
    ) -> Result<QueryResult> {
        self.begin_statement();
        match logical {
            LogicalPlan::BeginTxn => self.handle_begin(),
            LogicalPlan::CommitTxn => self.handle_commit(),
            LogicalPlan::AbortTxn => self.handle_abort(),
            LogicalPlan::CreateTable {
                name,
                columns,
                primary_key,
                if_not_exists,
            } => self.handle_create_table(name, columns, primary_key, if_not_exists),
            LogicalPlan::CreateTableWithIndexes { table, indexes } => {
                self.handle_create_table_with_indexes(*table, indexes)
            }
            LogicalPlan::DropTable { names, if_exists } => self.handle_drop_table(names, if_exists),
            LogicalPlan::CreateView { view, or_replace } => {
                self.catalog.create_view(view, or_replace)?;
                Ok(QueryResult::Ack)
            }
            LogicalPlan::DropView { names, if_exists } => self.handle_drop_view(names, if_exists),
            LogicalPlan::CreateIndex {
                name,
                table,
                columns,
                unique,
                backend,
            } => self.handle_create_index(name, table, columns, unique, backend),
            LogicalPlan::Analyze { table } => self.handle_analyze(table),
            // Everything else (Select/Insert/Update/Delete/Explain) needs
            // an engine handle and possibly an implicit txn.
            other => self.execute_engine_bound(other, cached),
        }
    }

    /// The transaction a statement runs in, and its engine handle (one MVCC
    /// snapshot). `implicit` is true when the statement began the transaction
    /// and must end it.
    fn statement_handle(&self, needs_write: bool) -> Result<(TxnId, bool, Arc<TxnEngine<E>>)> {
        let (txn_id, implicit) = match self.current_txn {
            Some(t) => (t, false),
            None if needs_write => {
                let t = self.database.begin_txn(TxnMode::ReadWrite)?;
                (t, true)
            }
            None => (TxnId::AUTO_COMMIT, false),
        };
        match self.database.txn_engine_handle(txn_id) {
            Ok(h) => Ok((txn_id, implicit, Arc::new(h))),
            Err(e) => {
                if implicit {
                    let _ = self.database.txn_abort(txn_id);
                }
                Err(e)
            }
        }
    }

    /// Run a statement from its plan cache entry, which holds the physical
    /// plan (DB-70): no bind, and no plan unless a scalar value moved.
    /// Subqueries are resolved again, as at every execution, for the
    /// IN/EXISTS sets and correlated evaluators the plan refers to, and for
    /// the scalar values (DB-96): the kept plan is used only if they are
    /// identical to the values spliced into it; else the statement is
    /// planned again from this resolution and the new plan is kept. The
    /// engine handle is made now, so the statement reads the snapshot of the
    /// current transaction, not that of the execution that made the entry.
    fn execute_planned(
        &mut self,
        entry: &PlanEntry,
        cached: &CachedPhysical,
    ) -> Result<QueryResult> {
        self.begin_statement();
        let is_select_shape = matches!(&entry.logical, LogicalPlan::Select { .. });
        let (txn_id, implicit, engine_handle) = self.statement_handle(is_write(&entry.logical))?;
        let result = (|| {
            if !cached.resolves_subqueries {
                assert!(cached.scalars.is_empty());
                return self.finish_query(
                    &cached.physop,
                    is_select_shape,
                    &engine_handle,
                    &[],
                    &[],
                    Some(cached),
                );
            }
            let mut baked = BakedScalars::default();
            let (logical, in_sets, correlated) =
                self.resolve_subqueries(entry.logical.clone(), &engine_handle, false, &mut baked)?;
            if !baked.stand_in && values_identical(&cached.scalars, &baked.values) {
                return self.finish_query(
                    &cached.physop,
                    is_select_shape,
                    &engine_handle,
                    &in_sets,
                    &correlated,
                    Some(cached),
                );
            }
            let physical = self.plan_statement(logical)?;
            keep_plan(entry, &physical, baked, &in_sets, &correlated);
            self.run_physical(
                physical,
                is_select_shape,
                &engine_handle,
                &in_sets,
                &correlated,
            )
        })();
        if implicit {
            match &result {
                Ok(_) => self.database.commit_txn(txn_id)?,
                Err(_) => {
                    let _ = self.database.txn_abort(txn_id);
                }
            }
        }
        result
    }

    fn execute_engine_bound(
        &mut self,
        logical: LogicalPlan,
        cached: Option<Arc<PlanEntry>>,
    ) -> Result<QueryResult> {
        let is_select_shape = matches!(&logical, LogicalPlan::Select { .. });
        let needs_write = is_write(&logical);
        let keeps_plan = keeps_physical(&logical);
        let (txn_id, implicit, engine_handle) = self.statement_handle(needs_write)?;

        // Resolve subqueries against THIS engine handle (same snapshot) BEFORE
        // planning — the SELECT's own AND every derived table's, bottom-up
        // (H4d): run each scalar subquery and splice its value as a literal,
        // materialize each IN/EXISTS subquery into a set, and build each
        // correlated template into a per-outer-row evaluator, all captured by
        // the executor build. SELECT, UPDATE and DELETE carry subqueries; for a
        // DML statement this runs before its first write, so an uncorrelated
        // subquery reads the state from before the statement (a correlated one
        // runs in the operator's read phase, also before any write). EXPLAIN
        // renders subqueries in the planner (never executing them) and passes
        // through with empty slices.
        // INSERT ... SELECT (DB-45): run the source to completion on this
        // handle, then insert its rows as VALUES rows.
        let logical = match logical {
            LogicalPlan::InsertSelect {
                table,
                source,
                conflict_key,
            } => match self.insert_select_rows(&table, *source, conflict_key, &engine_handle) {
                Ok(rows) => LogicalPlan::Insert { table, rows },
                Err(e) => {
                    if implicit {
                        let _ = self.database.txn_abort(txn_id);
                    }
                    return Err(e);
                }
            },
            other => other,
        };
        // UPDATE ... FROM and DELETE ... USING (DB-30): the write is planned
        // here, over the rows of the source, not by the planner.
        if let LogicalPlan::JoinedWrite {
            table,
            source,
            set_columns,
        } = logical
        {
            let result = self.joined_write(&table, *source, set_columns, &engine_handle);
            if implicit {
                match &result {
                    Ok(_) => self.database.commit_txn(txn_id)?,
                    Err(_) => {
                        let _ = self.database.txn_abort(txn_id);
                    }
                }
            }
            return result;
        }
        let carries_subqueries = matches!(
            &logical,
            LogicalPlan::Select { .. } | LogicalPlan::Update { .. } | LogicalPlan::Delete { .. }
        );
        let mut baked = BakedScalars::default();
        let (logical, in_sets, correlated) = if carries_subqueries {
            match self.resolve_subqueries(logical, &engine_handle, false, &mut baked) {
                Ok(triple) => triple,
                Err(e) => {
                    if implicit {
                        let _ = self.database.txn_abort(txn_id);
                    }
                    return Err(e);
                }
            }
        } else {
            (logical, Vec::new(), Vec::new())
        };

        let physical = match self.plan_statement(logical) {
            Ok(p) => p,
            Err(e) => {
                if implicit {
                    let _ = self.database.txn_abort(txn_id);
                }
                return Err(e);
            }
        };

        if let Some(entry) = &cached {
            if keeps_plan {
                keep_plan(entry, &physical, baked, &in_sets, &correlated);
            }
        }

        let result = self.run_physical(
            physical,
            is_select_shape,
            &engine_handle,
            &in_sets,
            &correlated,
        );

        if implicit {
            match &result {
                Ok(_) => self.database.commit_txn(txn_id)?,
                Err(_) => {
                    let _ = self.database.txn_abort(txn_id);
                }
            }
        }
        result
    }

    /// Plan the statement itself, not a subquery's inner query (DB-96).
    fn plan_statement(&mut self, logical: LogicalPlan) -> Result<PhysicalPlan> {
        self.statement_plans += 1;
        self.planner.plan(logical, &self.catalog)
    }

    fn run_physical<H>(
        &self,
        physical: PhysicalPlan,
        is_select_shape: bool,
        engine: &Arc<H>,
        subqueries: &[InSubquerySet],
        correlated: &[CorrelatedEvaluator],
    ) -> Result<QueryResult>
    where
        H: StorageEngine + 'static,
    {
        match physical {
            PhysicalPlan::Query(physop) => self.finish_query(
                &physop,
                is_select_shape,
                engine,
                subqueries,
                correlated,
                None,
            ),
            PhysicalPlan::Explain(text) => Ok(QueryResult::Explain(text)),
            // DDL / TC variants are handled in execute_logical before plan()
            // is even called — they shouldn't reach here.
            other => Err(Error::SqlParse(format!(
                "session: unexpected physical plan in run_physical: {:?}",
                kind_name(&other)
            ))),
        }
    }

    /// Run a query plan: a SELECT's rows, or a write's count. `cached` is
    /// the plan cache's value that holds `physop`, if it is a kept plan.
    fn finish_query<H>(
        &self,
        physop: &PhysOp,
        is_select_shape: bool,
        engine: &Arc<H>,
        subqueries: &[InSubquerySet],
        correlated: &[CorrelatedEvaluator],
        cached: Option<&CachedPhysical>,
    ) -> Result<QueryResult>
    where
        H: StorageEngine + 'static,
    {
        let (schema, rows) = self.execute_query(physop, engine, subqueries, correlated, cached)?;
        if is_select_shape {
            Ok(QueryResult::Rows { schema, rows })
        } else {
            // DML — yields exactly one [Int64(count)] tuple.
            let count = extract_count(rows)?;
            Ok(QueryResult::Affected(count))
        }
    }

    /// Run one physical plan of the statement. A plan that writes nothing
    /// shares its derived tables' results (DB-62): it is the SELECT itself,
    /// or a read (a subquery, the source of an INSERT ... SELECT or of a
    /// joined write) that runs to its end before the statement's first
    /// write, so no use of a derived table can see a write of the statement.
    /// Every use reads through the one engine handle of the statement: in a
    /// transaction, one snapshot.
    /// NOTE (DB-62): outside a transaction a read sees the latest committed
    /// state at each scan (`AUTO_COMMIT`), so two unshared uses could see
    /// different commits; shared uses read one run, so they agree.
    /// A kept plan (`cached`, which holds `physop`) shares with the keys
    /// kept with it, instead of walking the plan again (DB-96).
    fn execute_query<H>(
        &self,
        physop: &PhysOp,
        engine: &Arc<H>,
        subqueries: &[InSubquerySet],
        correlated: &[CorrelatedEvaluator],
        cached: Option<&CachedPhysical>,
    ) -> Result<(Schema, Vec<Tuple>)>
    where
        H: StorageEngine + 'static,
    {
        let writes = matches!(
            physop,
            PhysOp::Insert { .. } | PhysOp::Update { .. } | PhysOp::Delete { .. }
        );
        assert!(cached.is_none_or(|cached| std::ptr::eq(&cached.physop, physop)));
        let model = self.execution_model;
        if self.share_derived && !writes {
            model.execute_read(
                physop,
                engine,
                &self.catalog,
                subqueries,
                correlated,
                self.keep_base_scans,
                cached.map(CachedPhysical::share_keys),
            )
        } else {
            model.execute(physop, engine, &self.catalog, subqueries, correlated)
        }
    }

    // -----------------------------------------------------------------------
    // Statement subquery resolution (H4b uncorrelated, H4c correlated,
    // H4d recursion into derived tables)
    // -----------------------------------------------------------------------

    /// Resolve ALL of a statement's subqueries — the SELECT's own AND every
    /// derived table's, bottom-up (H4d) — against `engine` (one MVCC snapshot).
    /// Returns the fully-resolved plan plus the statement-global IN/EXISTS sets
    /// and correlated evaluators the executor build captures.
    ///
    /// Three layers, reusing the H4b/H4c primitives per plan:
    /// - Scalar subqueries are run and spliced as literals PER-PLAN — each
    ///   Select's `SubqueryResult` slots bind to ITS OWN values (the per-Select
    ///   namespace). Two derived tables' identically-numbered scalar slots never
    ///   collide because each is baked against its own values here, before the
    ///   outer plan ever sees a literal (`substitute_subquery_results` no longer
    ///   recurses into `derived` — the fix that keeps the namespaces apart).
    /// - IN/EXISTS sets and correlated evaluators are STATEMENT-GLOBAL slices;
    ///   each derived table's (and a recursive step's) are appended after the
    ///   enclosing Select's own (or the start's). A derived plan's slots are
    ///   0-based into its own slices, so `renumber_subquery_slots` shifts them
    ///   by the global slices' lengths before the append.
    ///
    /// `returns_no_row` is true below a SELECT under LIMIT 0: then no subquery
    /// runs at any depth, derived tables and WITH queries included (DB-01b D4).
    fn resolve_subqueries<H>(
        &self,
        logical: LogicalPlan,
        engine: &Arc<H>,
        returns_no_row: bool,
        baked: &mut BakedScalars,
    ) -> Result<(LogicalPlan, Vec<InSubquerySet>, Vec<CorrelatedEvaluator>)>
    where
        H: StorageEngine + 'static,
    {
        // A table function (DB-45) has no subqueries of its own; its input
        // SELECT (the FROM items to its left) may.
        if let LogicalPlan::TableFunction { input, call } = logical {
            let (input, in_sets, correlated) =
                self.resolve_subqueries(*input, engine, returns_no_row, baked)?;
            let logical = LogicalPlan::TableFunction {
                input: Box::new(input),
                call,
            };
            return Ok((logical, in_sets, correlated));
        }
        // A window (DB-53) has no subqueries of its own; its input may.
        if let LogicalPlan::RowNumber { input, partition } = logical {
            let (input, in_sets, correlated) =
                self.resolve_subqueries(*input, engine, returns_no_row, baked)?;
            let logical = LogicalPlan::RowNumber {
                input: Box::new(input),
                partition,
            };
            return Ok((logical, in_sets, correlated));
        }
        // A union (DB-53): each branch is a SELECT with subqueries of its
        // own; the later branches' slots follow the earlier ones'.
        if let LogicalPlan::UnionAll { branches, casts } = logical {
            let (mut in_sets, mut correlated) = (Vec::new(), Vec::new());
            let mut resolved = Vec::with_capacity(branches.len());
            for branch in branches {
                let (mut branch, b_in, b_corr) =
                    self.resolve_subqueries(branch, engine, returns_no_row, baked)?;
                renumber_subquery_slots(&mut branch, &mut in_sets, &mut correlated, b_in, b_corr);
                resolved.push(branch);
            }
            let logical = LogicalPlan::UnionAll {
                branches: resolved,
                casts,
            };
            return Ok((logical, in_sets, correlated));
        }
        // A recursive query (DB-48 B): the start and the step are each a
        // SELECT with subqueries of their own, resolved here once per
        // statement. The step runs once per round over the same sets and
        // evaluators: an uncorrelated scalar or IN/EXISTS is not run again (it
        // reads no work-table row, so every round would get the same answer),
        // and a correlated one runs per step row, as it does per outer row.
        if let LogicalPlan::RecursiveUnion { start, step } = logical {
            let (start, mut in_sets, mut correlated) =
                self.resolve_subqueries(*start, engine, returns_no_row, baked)?;
            let (mut step, step_in, step_corr) =
                self.resolve_subqueries(*step, engine, returns_no_row, baked)?;
            renumber_subquery_slots(&mut step, &mut in_sets, &mut correlated, step_in, step_corr);
            let logical = LogicalPlan::RecursiveUnion {
                start: Box::new(start),
                step: Box::new(step),
            };
            return Ok((logical, in_sets, correlated));
        }
        let returns_no_row =
            returns_no_row || matches!(logical, LogicalPlan::Select { limit: Some(0), .. });
        // 1. THIS Select's OWN scalars (baked to literals) + OWN IN/EXISTS sets.
        let (mut logical, mut in_sets) =
            self.resolve_select_subqueries(logical, engine, returns_no_row, baked)?;
        // 2. THIS Select's OWN correlated templates → per-outer-row evaluators.
        let mut correlated = self.build_correlated_evaluators(&logical, engine);

        // 3. Recurse into derived tables (bottom-up), appending their resolved
        //    global slices. Take them out, resolve each, put them back resolved.
        let derived = match &mut logical {
            LogicalPlan::Select { derived, .. } => std::mem::take(derived),
            // Only a SELECT carries derived tables; every other shape is done.
            _ => Vec::new(),
        };
        if !derived.is_empty() {
            let mut resolved_derived = Vec::with_capacity(derived.len());
            for d in derived {
                let (mut dp, d_in, d_corr) =
                    self.resolve_subqueries(*d.plan, engine, returns_no_row, baked)?;
                renumber_subquery_slots(&mut dp, &mut in_sets, &mut correlated, d_in, d_corr);
                resolved_derived.push(DerivedTable {
                    alias: d.alias,
                    plan: Box::new(dp),
                    schema: d.schema,
                });
            }
            match &mut logical {
                LogicalPlan::Select { derived, .. } => *derived = resolved_derived,
                // `derived` was non-empty above, so `logical` IS a Select.
                _ => unreachable!("derived tables came from a Select"),
            }
        }
        Ok((logical, in_sets, correlated))
    }

    /// Resolve a SELECT's uncorrelated subqueries against `engine` (the same
    /// snapshot the outer query reads): run each scalar subquery and substitute
    /// its single value as a literal, and materialize each IN/EXISTS subquery
    /// into an `InSubquerySet`. Returns the substituted plan (planners then see
    /// literals) and the slot-indexed IN/EXISTS sets, and adds the scalar
    /// values to `baked`. Recurses: an inner query resolves its OWN
    /// subqueries through `run_subquery` before it runs.
    /// A non-SELECT plan, or a SELECT with no subqueries, is returned unchanged
    /// with empty sets.
    fn resolve_select_subqueries<H>(
        &self,
        logical: LogicalPlan,
        engine: &Arc<H>,
        returns_no_row: bool,
        baked: &mut BakedScalars,
    ) -> Result<(LogicalPlan, Vec<InSubquerySet>)>
    where
        H: StorageEngine + 'static,
    {
        let (scalar_plans, in_plans) = match logical.subquery_lists() {
            Some((scalar, in_sets, _)) if !scalar.is_empty() || !in_sets.is_empty() => {
                (scalar.to_vec(), in_sets.to_vec())
            }
            // No subqueries (or a shape without lists): nothing to resolve.
            _ => return Ok((logical, Vec::new())),
        };

        // A SELECT under LIMIT 0 (its own, or an enclosing one) returns no row,
        // so its subqueries are not run (DB-01b D4, as Postgres: a division by
        // zero inside one must not fail the statement). Each scalar slot stands
        // in as NULL and each IN/EXISTS set as empty only so the plan builds;
        // the LIMIT pulls no row on either execution model.
        if returns_no_row {
            // DB-96: a stand-in is no resolved value, so the plan is not kept.
            baked.stand_in |= !scalar_plans.is_empty();
            let nulls = vec![Value::Null; scalar_plans.len()];
            let empty_sets = vec![InSubquerySet::default(); in_plans.len()];
            return Ok((logical.substitute_subquery_results(&nulls)?, empty_sets));
        }

        // Scalar subqueries first: run each, reduce to a value, then substitute
        // every `SubqueryResult(slot)` with `Literal(values[slot])`. A SEPARATE
        // namespace from user `$N` parameters (substituted earlier in
        // `execute_prepared`), so this pass cannot clobber — nor be clobbered
        // by — a prepared statement's bound parameters.
        let mut scalar_values = Vec::with_capacity(scalar_plans.len());
        for plan in scalar_plans {
            let rows = self.run_subquery(plan, engine)?;
            scalar_values.push(scalar_value_of(rows)?);
        }
        // DB-96: each value goes into the plan as a literal, so a kept plan
        // is valid only for these values.
        baked.values.extend(scalar_values.iter().cloned());
        let logical = logical.substitute_subquery_results(&scalar_values)?;

        // IN/EXISTS subqueries: materialize each into a set, slot-indexed to
        // match `Predicate::InSubquery.subquery`.
        let mut in_sets = Vec::with_capacity(in_plans.len());
        for plan in in_plans {
            let rows = self.run_subquery(plan, engine)?;
            in_sets.push(materialize_in_set(rows)?);
        }
        Ok((logical, in_sets))
    }

    /// The rows an INSERT ... SELECT writes: the source's rows, all read
    /// before the first write, less those an `ON CONFLICT (key) DO NOTHING`
    /// skips (a key already in the table, or in an earlier row; a key with a
    /// NULL never conflicts, as in Postgres).
    fn insert_select_rows<H>(
        &self,
        table: &str,
        source: LogicalPlan,
        conflict_key: Option<Vec<usize>>,
        engine: &Arc<H>,
    ) -> Result<Vec<Vec<Expression>>>
    where
        H: StorageEngine + 'static,
    {
        let schema = self.catalog.get_table(table)?;
        let rows = self
            .run_subquery(source, engine)?
            .into_iter()
            .map(|row| crate::sql::ir::cast::assign_row(&schema, row))
            .collect::<Result<Vec<_>>>()?;
        let Some(key) = conflict_key else {
            return Ok(literal_rows(rows));
        };
        // NOTE (DB-45): the present keys come from a scan of the table in
        // this statement's snapshot. A row another transaction inserts with
        // the same key meanwhile is not skipped: the write then fails on the
        // unique key, where Postgres would wait and skip it.
        let present = self.run_subquery(
            LogicalPlan::Select {
                table: table.to_string(),
                joins: Vec::new(),
                derived: Vec::new(),
                scalar_subqueries: Vec::new(),
                in_subqueries: Vec::new(),
                correlated_subqueries: Vec::new(),
                projection: key.clone(),
                aggregates: Vec::new(),
                select_list: Vec::new(),
                filter: None,
                order_by: Vec::new(),
                having: None,
                limit: None,
            },
            engine,
        )?;
        let mut seen: HashSet<Vec<Value>> = present.into_iter().collect();
        let mut kept = Vec::with_capacity(rows.len());
        for row in rows {
            let row_key: Vec<Value> = key.iter().map(|&i| row[i].clone()).collect();
            assert_eq!(row_key.len(), key.len());
            if row_key.iter().any(|v| matches!(v, Value::Null)) || seen.insert(row_key) {
                kept.push(row);
            }
        }
        Ok(literal_rows(kept))
    }

    /// Run the source of an UPDATE ... FROM or DELETE ... USING to completion
    /// on `engine`, keep the first row per target row (its key), and write
    /// those rows through the UPDATE or DELETE operator, which checks every
    /// row before its first write. All reads end before the first write.
    fn joined_write<H>(
        &self,
        table: &str,
        source: LogicalPlan,
        set_columns: Option<Vec<usize>>,
        engine: &Arc<H>,
    ) -> Result<QueryResult>
    where
        H: StorageEngine + 'static,
    {
        let schema = self.catalog.get_table(table)?;
        let rows = self.run_subquery(source, engine)?;
        // NOTE (DB-30): Postgres writes a target row at most once; when
        // several joined rows match it, it uses one of them, which one is not
        // defined. This keeps the first in the source's output order, which
        // can differ from the row Postgres picks.
        let mut seen: HashSet<Vec<Value>> = HashSet::new();
        let rows: Vec<Tuple> = rows
            .into_iter()
            .filter(|row| {
                assert_eq!(row.len(), schema.columns.len());
                seen.insert(schema.primary_key.iter().map(|&i| row[i].clone()).collect())
            })
            .collect();
        // The VALUES scan needs at least one row; none to write is a count of 0.
        if rows.is_empty() {
            return Ok(QueryResult::Affected(0));
        }
        let input = Box::new(PhysOp::TableFunctionScan {
            alias: table.to_string(),
            input: Box::new(PhysOp::OneRow),
            call: TableFunctionCall::Values {
                rows: literal_rows(rows),
                types: schema.columns.iter().map(|c| c.ty).collect(),
            },
            schema: schema.columns.clone(),
        });
        let table = table.to_string();
        let write = match set_columns {
            Some(columns) => PhysOp::Update {
                table,
                input,
                set: columns
                    .into_iter()
                    .map(|i| (i, Expression::Column(i)))
                    .collect(),
            },
            None => PhysOp::Delete { table, input },
        };
        self.run_physical(PhysicalPlan::Query(write), false, engine, &[], &[])
    }

    /// Plan and run one subquery's inner query through the same engine handle,
    /// resolving ITS uncorrelated subqueries and building ITS correlated
    /// evaluators first (nesting is bounded by the binder's depth limit; Q20's
    /// uncorrelated IN whose inner carries a correlated scalar composes here).
    /// Returns the raw output rows.
    fn run_subquery<H>(&self, logical: LogicalPlan, engine: &Arc<H>) -> Result<Vec<Tuple>>
    where
        H: StorageEngine + 'static,
    {
        // The inner query's values go into its own plan, made here at every
        // execution, so they are not the enclosing plan's `BakedScalars`.
        let (resolved, in_sets, correlated) =
            self.resolve_subqueries(logical, engine, false, &mut BakedScalars::default())?;
        let physical = self.planner.plan(resolved, &self.catalog)?;
        match physical {
            PhysicalPlan::Query(physop) => {
                let (_schema, rows) =
                    self.execute_query(&physop, engine, &in_sets, &correlated, None)?;
                Ok(rows)
            }
            other => Err(Error::SqlParse(format!(
                "session: subquery planned to a non-query {:?}",
                kind_name(&other)
            ))),
        }
    }

    /// Build the per-outer-row evaluators for a SELECT's correlated subquery
    /// templates (H4c), in slot order (empty for any plan without one). Each
    /// evaluator OWNS a clone of the engine handle (same MVCC snapshot), the
    /// catalog, and the execution model. The inner query is planned once, on
    /// the first call, with its `OuterRef` placeholders kept (rule-based —
    /// the inner plan shape is planner-invariant and never reorders the
    /// outer, so this is faithful under every outer planner), and each call
    /// runs that kept plan with the outer values bound (`bind_outer_refs`),
    /// its tables resolved through the catalog once (`TableCache`) (DB-57).
    /// A row whose values a lookup in the kept plan cannot take (a NULL key,
    /// a key the column cannot hold, a failing CAST) is planned on its own
    /// with its values as literals, as every row was before DB-57, so it
    /// gets the plan (and the answer or error) it always had. The inner
    /// template carries no further subquery/correlated layer (single-level,
    /// binder-guaranteed), so it needs no sets or nested evaluators of its own.
    fn build_correlated_evaluators<H>(
        &self,
        logical: &LogicalPlan,
        engine: &Arc<H>,
    ) -> Vec<CorrelatedEvaluator>
    where
        H: StorageEngine + 'static,
    {
        let templates = match logical.subquery_lists() {
            Some((_, _, correlated)) => correlated,
            None => return Vec::new(),
        };
        let mut evaluators: Vec<CorrelatedEvaluator> = Vec::with_capacity(templates.len());
        for template in templates {
            let template = template.clone();
            let engine = engine.clone();
            let catalog = self.catalog.clone();
            let model = self.execution_model;
            let plans = self.correlated_plans.clone();
            let tables = TableCache::new(catalog.clone());
            // Planned on the first call, so a statement whose outer query
            // yields no row plans nothing, as before.
            let kept: OnceLock<PhysOp> = OnceLock::new();
            evaluators.push(Arc::new(
                move |outer_values: &[Value]| -> Result<Vec<Tuple>> {
                    let _depth = CorrelatedDepth::enter()?;
                    let kept = match kept.get() {
                        Some(physop) => physop,
                        None => {
                            let physop = plan_correlated(template.clone(), &catalog, &plans)?;
                            kept.get_or_init(|| physop)
                        }
                    };
                    let physop = match kept.bind_outer_refs(outer_values, &tables)? {
                        Some(bound) => bound,
                        None => {
                            let substituted =
                                template.clone().substitute_outer_refs(outer_values)?;
                            plan_correlated(substituted, &catalog, &plans)?
                        }
                    };
                    Ok(model.execute_cached(&physop, &engine, &tables)?.1)
                },
            ));
        }
        evaluators
    }

    // -----------------------------------------------------------------------
    // Transaction control
    // -----------------------------------------------------------------------

    fn handle_begin(&mut self) -> Result<QueryResult> {
        if self.current_txn.is_some() {
            return Err(Error::SqlParse(
                "session: nested transactions not supported".into(),
            ));
        }
        let t = self.database.begin_txn(TxnMode::ReadWrite)?;
        self.current_txn = Some(t);
        Ok(QueryResult::Ack)
    }

    fn handle_commit(&mut self) -> Result<QueryResult> {
        let t = self
            .current_txn
            .ok_or_else(|| Error::SqlParse("session: COMMIT with no active txn".into()))?;
        self.database.commit_txn(t)?;
        self.current_txn = None;
        Ok(QueryResult::Ack)
    }

    fn handle_abort(&mut self) -> Result<QueryResult> {
        let t = self
            .current_txn
            .ok_or_else(|| Error::SqlParse("session: ROLLBACK with no active txn".into()))?;
        self.database.txn_abort(t)?;
        self.current_txn = None;
        Ok(QueryResult::Ack)
    }

    // -----------------------------------------------------------------------
    // DDL
    // -----------------------------------------------------------------------

    fn handle_create_table(
        &self,
        name: String,
        columns: Vec<ColumnDef>,
        primary_key: Vec<usize>,
        if_not_exists: bool,
    ) -> Result<QueryResult> {
        // Catalog assigns the real `table_id` — we pass 0 as a placeholder.
        let schema = Schema {
            name: name.clone(),
            table_id: crate::catalog::TableId(0),
            columns,
            primary_key,
        };
        match self.catalog.create_table(name, schema) {
            Ok(_) => Ok(QueryResult::Ack),
            // As Postgres: an existing table is success even if its columns differ.
            Err(Error::TableAlreadyExists { .. }) if if_not_exists => Ok(QueryResult::Ack),
            Err(e) => Err(e),
        }
    }

    /// `CREATE TABLE` with column `UNIQUE`: create the table, then its unique
    /// indexes through the `CREATE UNIQUE INDEX` path. If an index fails (its
    /// name is taken) the new table is dropped again, so the statement leaves
    /// nothing behind. `IF NOT EXISTS` on an existing table creates no index.
    fn handle_create_table_with_indexes(
        &mut self,
        table: LogicalPlan,
        indexes: Vec<LogicalPlan>,
    ) -> Result<QueryResult> {
        let LogicalPlan::CreateTable {
            name,
            if_not_exists,
            ..
        } = &table
        else {
            unreachable!("the binder wraps a CreateTable");
        };
        let name = name.clone();
        let existed = *if_not_exists && self.catalog.get_table(&name).is_ok();
        self.execute_logical(table, None)?;
        if existed {
            return Ok(QueryResult::Ack);
        }
        for index in indexes {
            if let Err(e) = self.execute_logical(index, None) {
                self.handle_drop_table(vec![name], false)?;
                return Err(e);
            }
        }
        Ok(QueryResult::Ack)
    }

    /// `DROP TABLE [IF EXISTS] a, b`. All names are checked first, so a missing
    /// one fails the whole statement before anything is dropped (as Postgres).
    ///
    /// NOTE: DDL is not transactional in this engine. Like CREATE TABLE, a DROP
    /// takes effect at once and ROLLBACK does not undo it. The catalog entries
    /// go first; the table's rows and index entries are deleted afterwards as
    /// cleanup, in a transaction of their own (in the session's, a ROLLBACK
    /// would bring them back). Table and index ids are never reused, so rows
    /// the cleanup cannot see or delete (for example rows inserted by a
    /// transaction still open) are unreachable garbage, not another table's
    /// rows; the DROP has succeeded either way. Dropped index files stay on
    /// disk (leaked space).
    fn handle_drop_table(&mut self, names: Vec<String>, if_exists: bool) -> Result<QueryResult> {
        assert!(!names.is_empty(), "the binder keeps at least one name");
        let mut present = Vec::with_capacity(names.len());
        for name in names {
            if self.catalog.get_view(&name).is_some() {
                return Err(Error::SqlParse(format!(
                    "\"{name}\" is not a table (use DROP VIEW to remove a view)"
                )));
            }
            match self.catalog.get_table(&name) {
                Ok(_) => {
                    crate::catalog::manager::refuse_dependents(
                        &self.catalog.view_dependents(&name),
                        "table",
                        &name,
                    )?;
                    present.push(name)
                }
                Err(Error::TableNotFound { .. }) if if_exists => {}
                Err(e) => return Err(e),
            }
        }
        for name in present {
            let (schema, indexes) = self.catalog.drop_table(&name)?;
            if let Err(e) = self.delete_dropped_rows(schema, indexes) {
                eprintln!("DROP TABLE {name}: row cleanup failed, rows left as garbage: {e}");
            }
        }
        Ok(QueryResult::Ack)
    }

    /// `DROP VIEW [IF EXISTS] a, b` (DB-22). As for DROP TABLE, every name is
    /// checked before anything is dropped. A view has no rows to clean up.
    fn handle_drop_view(&mut self, names: Vec<String>, if_exists: bool) -> Result<QueryResult> {
        assert!(!names.is_empty(), "the binder keeps at least one name");
        let mut present = Vec::with_capacity(names.len());
        for name in names {
            if self.catalog.get_table(&name).is_ok() {
                return Err(Error::SqlParse(format!(
                    "\"{name}\" is not a view (use DROP TABLE to remove a table)"
                )));
            }
            match self.catalog.get_view(&name) {
                Some(_) => present.push(name),
                None if if_exists => {}
                None => return Err(Error::SqlParse(format!("view \"{name}\" does not exist"))),
            }
        }
        if !present.is_empty() {
            self.catalog.drop_views(&present)?;
        }
        Ok(QueryResult::Ack)
    }

    /// Delete every row (and index entry) of a table already removed from the
    /// catalog, in one transaction of its own.
    fn delete_dropped_rows(
        &self,
        schema: Arc<Schema>,
        indexes: Vec<crate::catalog::IndexHandle>,
    ) -> Result<()> {
        let txn_id = self.database.begin_txn(TxnMode::ReadWrite)?;
        let run = || -> Result<()> {
            let table = crate::table::Table::with_indexes(
                Arc::new(self.database.txn_engine_handle(txn_id)?),
                schema.clone(),
                crate::layout::RowLayout,
                indexes,
            );
            for row in table.scan()? {
                let pk: Vec<Value> = schema.primary_key.iter().map(|&i| row[i].clone()).collect();
                table.delete_by_pk(&pk)?;
            }
            Ok(())
        };
        match run() {
            Ok(()) => self.database.commit_txn(txn_id),
            Err(e) => {
                let _ = self.database.txn_abort(txn_id);
                Err(e)
            }
        }
    }

    /// P14.2: ANALYZE TABLE. Single full-table scan that materializes
    /// row count + per-column NDV + null counts + equi-width histograms
    /// for Int32/Int64 columns. Persists everything via the catalog's
    /// stats accessors so the planner (P14.7) can read it back.
    ///
    /// Reads at AUTO_COMMIT — ANALYZE is observational; no implicit
    /// txn needed and stat rows write straight to the engine.
    /// `CREATE INDEX`: register the index with the catalog (which builds
    /// its engine via the injected opener), then backfill entries for
    /// every row that existed before the index did — scanned at the
    /// session's transaction scope, same as SELECT. Rows arriving later
    /// are maintained by the normal mutation paths.
    fn handle_create_index(
        &mut self,
        name: String,
        table: String,
        columns: Vec<usize>,
        unique: bool,
        backend: crate::catalog::IndexBackend,
    ) -> Result<QueryResult> {
        let schema = self.catalog.get_table(&table)?;
        let txn_id = match self.current_txn {
            Some(t) => t,
            None => crate::txn::TxnId::AUTO_COMMIT,
        };
        let txn_engine = self.database.txn_engine_handle(txn_id)?;
        if unique {
            // No DROP INDEX exists yet, so duplicate detection must run
            // BEFORE registration — a failing backfill must not strand a
            // half-created index.
            let plain = crate::table::Table::new(
                Arc::new(self.database.txn_engine_handle(txn_id)?),
                schema.clone(),
                crate::layout::RowLayout,
            );
            plain.assert_unique_feasible(&columns, &name)?;
        }
        let def = crate::catalog::IndexDef {
            name,
            table_id: schema.table_id,
            columns,
            unique,
            backend,
        };
        // Q-56: the backfill runs inside the catalog call, before the
        // definition is made durable, so a crash during it leaves no index.
        self.catalog.create_index_filled(def, |index_id| {
            let handles = self.catalog.indexes_for_table(schema.table_id, &schema)?;
            let new_index: Vec<_> = handles.into_iter().filter(|h| h.id == index_id).collect();
            assert_eq!(
                new_index.len(),
                1,
                "created index must resolve to exactly one handle"
            );
            let backfill_table = crate::table::Table::with_indexes(
                Arc::new(txn_engine),
                schema.clone(),
                crate::layout::RowLayout,
                new_index,
            );
            backfill_table.backfill_indexes().map(|_| ())
        })?;

        // An unlogged catalog is flushed, as before Q-56.
        if !self.catalog.is_logged() {
            self.catalog.engine().flush()?;
        }
        Ok(QueryResult::Ack)
    }

    fn handle_analyze(&mut self, table_name: String) -> Result<QueryResult> {
        // Read through the MVCC layer at AUTO_COMMIT so we see committed
        // user rows (not raw versioned engine bytes) — same pattern as
        // SELECT. The stats computation itself lives with the planner's
        // stats machinery: `sql::optimizer::stats::analyze_table`.
        let txn_id = match self.current_txn {
            Some(t) => t,
            None => crate::txn::TxnId::AUTO_COMMIT,
        };
        let txn_engine = self.database.txn_engine_handle(txn_id)?;
        crate::sql::optimizer::stats::analyze_table(&self.catalog, &txn_engine, &table_name)?;
        Ok(QueryResult::Ack)
    }
}

// ---------------------------------------------------------------------------
// Free helpers
// ---------------------------------------------------------------------------

fn wall_clock_micros() -> i64 {
    let since_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the system clock is after 1970");
    i64::try_from(since_epoch.as_micros()).expect("microseconds since 1970 fit i64")
}

/// Rows of values as rows of literal expressions, the form INSERT takes.
fn literal_rows(rows: Vec<Tuple>) -> Vec<Vec<Expression>> {
    rows.into_iter()
        .map(|row| row.into_iter().map(Expression::Literal).collect())
        .collect()
}

/// Keep `physical` as the plan of `entry` (DB-70), with the scalar values
/// spliced into it (DB-96), unless a stand-in was one of them. The caller
/// has checked that the statement's shape keeps its plan.
fn keep_plan(
    entry: &PlanEntry,
    physical: &PhysicalPlan,
    baked: BakedScalars,
    in_sets: &[InSubquerySet],
    correlated: &[CorrelatedEvaluator],
) {
    let PhysicalPlan::Query(physop) = physical else {
        unreachable!("a SELECT, UPDATE or DELETE plans to a query");
    };
    if baked.stand_in {
        return;
    }
    let resolves_subqueries =
        !baked.values.is_empty() || !in_sets.is_empty() || !correlated.is_empty();
    entry.set_physical(CachedPhysical::new(
        physop.clone(),
        resolves_subqueries,
        baked.values,
    ));
}

fn is_write(plan: &LogicalPlan) -> bool {
    match plan {
        LogicalPlan::Insert { .. }
        | LogicalPlan::InsertSelect { .. }
        | LogicalPlan::JoinedWrite { .. }
        | LogicalPlan::Update { .. }
        | LogicalPlan::Delete { .. } => true,
        // EXPLAIN is read-only at the storage level; it just builds the
        // executor tree for description. Even EXPLAIN INSERT doesn't insert.
        LogicalPlan::Explain(_) => false,
        _ => false,
    }
}

/// Plan a correlated subquery's inner query (its template, or the template
/// with one row's values substituted) with the rule-based planner, counting
/// the plan in `plans` (DB-57).
fn plan_correlated<CatE: StorageEngine>(
    logical: LogicalPlan,
    catalog: &Catalog<CatE>,
    plans: &AtomicU64,
) -> Result<PhysOp> {
    plans.fetch_add(1, Ordering::Relaxed);
    match crate::sql::planner::plan(logical, catalog)? {
        PhysicalPlan::Query(physop) => Ok(physop),
        other => Err(Error::SqlParse(format!(
            "session: correlated subquery planned to a non-query {:?}",
            kind_name(&other)
        ))),
    }
}

/// Append a derived (or recursive step) plan's resolved IN/EXISTS sets and
/// correlated evaluators to the statement-global slices. The plan's slots are
/// 0-based into its own slices, so each is first shifted by the global slice's
/// length; afterwards every slot in the plan must index the global slices.
fn renumber_subquery_slots(
    plan: &mut LogicalPlan,
    in_sets: &mut Vec<InSubquerySet>,
    correlated: &mut Vec<CorrelatedEvaluator>,
    plan_in_sets: Vec<InSubquerySet>,
    plan_correlated: Vec<CorrelatedEvaluator>,
) {
    let (in_offset, correlated_offset) = (in_sets.len(), correlated.len());
    plan.for_each_subquery_slot(&mut |slice, slot| match slice {
        SubquerySlice::InSets => {
            assert!(
                *slot < plan_in_sets.len(),
                "IN/EXISTS slot {slot} out of range"
            );
            *slot += in_offset;
        }
        SubquerySlice::Correlated => {
            assert!(
                *slot < plan_correlated.len(),
                "correlated slot {slot} out of range"
            );
            *slot += correlated_offset;
        }
    });
    in_sets.extend(plan_in_sets);
    correlated.extend(plan_correlated);
    plan.for_each_subquery_slot(&mut |slice, slot| match slice {
        SubquerySlice::InSets => assert!(*slot >= in_offset && *slot < in_sets.len()),
        SubquerySlice::Correlated => {
            assert!(*slot >= correlated_offset && *slot < correlated.len())
        }
    });
}

/// Reduce a scalar subquery's output to a single `Value`: 0 rows → NULL
/// (SQL scalar-subquery semantics), 1 row → its (sole) column value, more
/// than 1 → a loud runtime error. The binder guarantees exactly one output
/// column, so the row's first element is the value.
fn scalar_value_of(rows: Vec<Tuple>) -> Result<Value> {
    match rows.len() {
        0 => Ok(Value::Null),
        1 => Ok(rows
            .into_iter()
            .next()
            .unwrap()
            .into_iter()
            .next()
            .unwrap_or(Value::Null)),
        n => Err(Error::SqlParse(format!(
            "{MORE_THAN_ONE_ROW} (scalar subquery returned {n} rows)"
        ))),
    }
}

/// Materialize an IN/EXISTS subquery's rows into an `InSubquerySet`. The value
/// set holds each first-column value `join_key_normalized` (so `IN` matches
/// exactly as `=` does); NULLs are excluded from the set and recorded in
/// `has_null` (the 3VL in `eval_in` needs "a NULL was present" distinct from
/// "absent"). `nonempty` drives `EXISTS`.
fn materialize_in_set(rows: Vec<Tuple>) -> Result<InSubquerySet> {
    // A subquery's row count is user-triggerable, so an over-limit set must not
    // panic — refuse loudly instead, naming the count and limit (the
    // MAX_IN_LIST_ITEMS pattern).
    if rows.len() > MAX_IN_SUBQUERY_ROWS {
        return Err(Error::SqlParse(format!(
            "IN subquery produced {} rows, exceeding MAX_IN_SUBQUERY_ROWS ({})",
            rows.len(),
            MAX_IN_SUBQUERY_ROWS
        )));
    }
    let nonempty = !rows.is_empty();
    let mut has_null = false;
    let mut values = HashSet::with_capacity(rows.len());
    for row in rows {
        // Exactly one column for IN (binder-enforced); EXISTS ignores the value
        // but a row always has at least one column.
        let value = row.into_iter().next().unwrap_or(Value::Null);
        if matches!(value, Value::Null) {
            has_null = true;
        } else {
            values.insert(value.join_key_normalized());
        }
    }
    Ok(InSubquerySet {
        values: Arc::new(values),
        has_null,
        nonempty,
    })
}

fn extract_count(rows: Vec<Tuple>) -> Result<u64> {
    let first = rows
        .into_iter()
        .next()
        .ok_or_else(|| Error::SqlParse("session: DML produced no count tuple".into()))?;
    let v = first
        .into_iter()
        .next()
        .ok_or_else(|| Error::SqlParse("session: DML count tuple is empty".into()))?;
    match v {
        Value::Int64(n) if n >= 0 => Ok(n as u64),
        other => Err(Error::SqlParse(format!(
            "session: DML count not Int64: {:?}",
            other
        ))),
    }
}

fn kind_name(p: &PhysicalPlan) -> &'static str {
    match p {
        PhysicalPlan::Query(_) => "Query",
        PhysicalPlan::CreateTable { .. } => "CreateTable",
        PhysicalPlan::CreateIndex { .. } => "CreateIndex",
        PhysicalPlan::Analyze { .. } => "Analyze",
        PhysicalPlan::BeginTxn => "BeginTxn",
        PhysicalPlan::CommitTxn => "CommitTxn",
        PhysicalPlan::AbortTxn => "AbortTxn",
        PhysicalPlan::Explain(_) => "Explain",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::BufferPoolManager;
    use crate::engines::btree::BTreeEngine;
    use crate::storage::FileDiskManager;
    use tempfile::TempDir;

    struct TestSession {
        session: Session<BTreeEngine>,
        _dir: TempDir,
    }

    fn setup() -> TestSession {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let dm = FileDiskManager::create(&db_path).unwrap();
        let bpm = BufferPoolManager::new(512, dm);
        let engine = BTreeEngine::new(bpm).unwrap();
        let database = Arc::new(Database::open(dir.path(), engine).unwrap());
        let catalog = Arc::new(Catalog::open(database.engine_arc().clone()).unwrap());
        let session = Session::new(database, catalog);
        TestSession { session, _dir: dir }
    }

    fn count_rows(result: QueryResult) -> usize {
        match result {
            QueryResult::Rows { rows, .. } => rows.len(),
            other => panic!("expected Rows, got {:?}", other),
        }
    }

    // ---- DDL ----

    #[test]
    fn session_create_table_then_describe_via_select() {
        let mut s = setup();
        let ack = s
            .session
            .execute("CREATE TABLE t (id INT PRIMARY KEY, name VARCHAR(20))")
            .unwrap();
        assert!(matches!(ack, QueryResult::Ack));

        // SELECT against empty table works.
        let r = s.session.execute("SELECT * FROM t").unwrap();
        assert_eq!(count_rows(r), 0);
    }

    // ---- Auto-commit INSERT + SELECT ----

    #[test]
    fn session_implicit_txn_for_insert_is_visible_after() {
        let mut s = setup();
        s.session
            .execute("CREATE TABLE t (id INT PRIMARY KEY, n BIGINT NOT NULL)")
            .unwrap();
        let r = s
            .session
            .execute("INSERT INTO t VALUES (1, 100), (2, 200)")
            .unwrap();
        match r {
            QueryResult::Affected(n) => assert_eq!(n, 2),
            other => panic!("expected Affected(2), got {:?}", other),
        }

        // SELECT confirms the insert is visible.
        let sel = s.session.execute("SELECT * FROM t").unwrap();
        assert_eq!(count_rows(sel), 2);
    }

    // ---- Explicit BEGIN/COMMIT ----

    #[test]
    fn session_explicit_txn_commit_persists() {
        let mut s = setup();
        s.session
            .execute("CREATE TABLE t (id INT PRIMARY KEY, n BIGINT NOT NULL)")
            .unwrap();

        s.session.execute("BEGIN").unwrap();
        assert!(s.session.in_transaction());
        s.session.execute("INSERT INTO t VALUES (1, 100)").unwrap();
        s.session.execute("COMMIT").unwrap();
        assert!(!s.session.in_transaction());

        let sel = s.session.execute("SELECT * FROM t").unwrap();
        assert_eq!(count_rows(sel), 1);
    }

    #[test]
    fn session_rollback_discards_writes() {
        let mut s = setup();
        s.session
            .execute("CREATE TABLE t (id INT PRIMARY KEY, n BIGINT NOT NULL)")
            .unwrap();

        s.session.execute("BEGIN").unwrap();
        s.session.execute("INSERT INTO t VALUES (1, 100)").unwrap();
        s.session.execute("ROLLBACK").unwrap();
        assert!(!s.session.in_transaction());

        let sel = s.session.execute("SELECT * FROM t").unwrap();
        assert_eq!(count_rows(sel), 0, "ROLLBACK must discard the insert");
    }

    // ---- TPC-C-shaped UPDATE end-to-end ----

    #[test]
    fn session_payment_style_update_persists() {
        let mut s = setup();
        s.session
            .execute(
                "CREATE TABLE warehouse (w_id INT NOT NULL, w_ytd BIGINT NOT NULL, PRIMARY KEY (w_id))",
            )
            .unwrap();
        s.session
            .execute("INSERT INTO warehouse VALUES (1, 1000), (2, 2000)")
            .unwrap();

        let r = s
            .session
            .execute("UPDATE warehouse SET w_ytd = w_ytd + 100 WHERE w_id = 1")
            .unwrap();
        match r {
            QueryResult::Affected(n) => assert_eq!(n, 1),
            other => panic!("expected Affected(1), got {:?}", other),
        }

        let sel = s
            .session
            .execute("SELECT w_ytd FROM warehouse WHERE w_id = 1")
            .unwrap();
        match sel {
            QueryResult::Rows { rows, .. } => {
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0][0], Value::Int64(1100));
            }
            other => panic!("got {:?}", other),
        }

        // The non-matching row is untouched.
        let sel2 = s
            .session
            .execute("SELECT w_ytd FROM warehouse WHERE w_id = 2")
            .unwrap();
        match sel2 {
            QueryResult::Rows { rows, .. } => {
                assert_eq!(rows[0][0], Value::Int64(2000));
            }
            _ => panic!(),
        }
    }

    // ---- DELETE ----

    #[test]
    fn session_delete_removes_filtered_rows() {
        let mut s = setup();
        s.session
            .execute("CREATE TABLE t (id INT PRIMARY KEY, n BIGINT NOT NULL)")
            .unwrap();
        s.session
            .execute("INSERT INTO t VALUES (1, 10), (2, 20), (3, 30)")
            .unwrap();

        let r = s.session.execute("DELETE FROM t WHERE id = 2").unwrap();
        assert!(matches!(r, QueryResult::Affected(1)));

        let sel = s.session.execute("SELECT * FROM t").unwrap();
        assert_eq!(count_rows(sel), 2);
    }

    // ---- EXPLAIN ----

    #[test]
    fn session_explain_returns_plan_string() {
        let mut s = setup();
        s.session
            .execute("CREATE TABLE t (id INT PRIMARY KEY)")
            .unwrap();
        let r = s
            .session
            .execute("EXPLAIN SELECT * FROM t WHERE id = 1")
            .unwrap();
        match r {
            QueryResult::Explain(text) => {
                assert!(text.contains("PkLookup(t)"));
            }
            other => panic!("expected Explain, got {:?}", other),
        }
    }

    // ---- Error paths ----

    #[test]
    fn session_commit_without_begin_errors() {
        let mut s = setup();
        let err = s.session.execute("COMMIT").unwrap_err();
        assert!(matches!(err, Error::SqlParse(ref m) if m.contains("no active")));
    }

    #[test]
    fn session_nested_begin_errors() {
        let mut s = setup();
        s.session.execute("BEGIN").unwrap();
        let err = s.session.execute("BEGIN").unwrap_err();
        assert!(matches!(err, Error::SqlParse(ref m) if m.contains("nested")));
    }

    #[test]
    fn session_multiple_statements_per_execute_rejected() {
        let mut s = setup();
        let err = s.session.execute("SELECT 1; SELECT 2").unwrap_err();
        assert!(matches!(err, Error::SqlParse(ref m) if m.contains("multiple")));
    }

    #[test]
    fn session_empty_input_returns_ack() {
        let mut s = setup();
        let r = s.session.execute("").unwrap();
        assert!(matches!(r, QueryResult::Ack));
    }
}
