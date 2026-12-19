//! Execution models — *how* a physical plan is evaluated into result rows.
//!
//! An `Executor` is a single pull operator; an [`ExecutionModel`] is the
//! driver that turns a whole [`PhysOp`] plan into rows. The model owns both
//! halves: *build* (compile the model-neutral plan into its runnable form) and
//! *run* (drive that form to completion). [`Volcano`] builds a pull-operator
//! tree (via `build_executor`) and pulls it to exhaustion; a push-based
//! second impl will build a push pipeline from the same [`PhysOp`].
//!
//! The model takes `&PhysOp` plus the engine + catalog it resolves table
//! handles against — never a pre-built operator tree, so a second model is
//! free to build differently. That is the execution-model interchange seam.

use std::sync::Arc;

use crate::catalog::{Catalog, Schema};
use crate::common::Result;
use crate::execution::build::{build_child, Form, SharingSource, TableCache, TableSource};
use crate::execution::Tuple;
use crate::sql::ir::cast::take_cast_fault;
use crate::sql::ir::expr::{CorrelatedEvaluator, InSubquerySet};
use crate::sql::ir::physical::PhysOp;
use crate::storage::StorageEngine;

/// How a physical plan is evaluated into result rows. The model owns build +
/// drive; the session swaps models to change evaluation strategy (the
/// interchangeability promise).
pub trait ExecutionModel {
    /// Build `plan` into a runnable form and drive it to completion. Returns
    /// the output schema (for framing `SELECT` results) alongside the rows.
    /// `subqueries` are the statement's materialized uncorrelated `InSubquery`
    /// sets (empty for a plan with no IN/EXISTS subquery filter); `correlated`
    /// its per-outer-row correlated evaluators (empty for a plan with no
    /// correlated EXISTS / scalar). `Err(_)` if building or any operator faults.
    fn execute<E, CatE>(
        &self,
        plan: &PhysOp,
        engine: &Arc<E>,
        catalog: &Catalog<CatE>,
        subqueries: &[InSubquerySet],
        correlated: &[CorrelatedEvaluator],
    ) -> Result<(Schema, Vec<Tuple>)>
    where
        E: StorageEngine + 'static,
        CatE: StorageEngine;

    /// Short identifier for logging / introspection.
    fn name(&self) -> &'static str;
}

/// NOTE: expression closures are infallible, so a failing CAST parks its error
/// in a thread-local cell (see `sql::ir::cast`). Each model's `execute` raises
/// it through here, so the public model API never returns a NULL for a failed
/// cast; it outranks any operator error it caused.
pub(crate) fn raise_cast_fault<T>(result: Result<T>) -> Result<T> {
    match take_cast_fault() {
        Some(fault) => Err(fault),
        None => result,
    }
}

/// Pull-based (Volcano) execution: build a pull-operator tree, then `next()`
/// the root to exhaustion.
pub struct Volcano;

impl ExecutionModel for Volcano {
    fn execute<E, CatE>(
        &self,
        plan: &PhysOp,
        engine: &Arc<E>,
        catalog: &Catalog<CatE>,
        subqueries: &[InSubquerySet],
        correlated: &[CorrelatedEvaluator],
    ) -> Result<(Schema, Vec<Tuple>)>
    where
        E: StorageEngine + 'static,
        CatE: StorageEngine,
    {
        execute_volcano(plan, engine, catalog, subqueries, correlated, Form::Row)
    }

    fn name(&self) -> &'static str {
        "volcano"
    }
}

/// Volcano's `execute` over any table source (a kept correlated plan reads a
/// `TableCache`, DB-57), with the operators in `form`: the batch model is
/// pulled through the same driver, its root behind a `BatchToRow` bridge.
fn execute_volcano<E>(
    plan: &PhysOp,
    engine: &Arc<E>,
    catalog: &dyn TableSource,
    subqueries: &[InSubquerySet],
    correlated: &[CorrelatedEvaluator],
    form: Form,
) -> Result<(Schema, Vec<Tuple>)>
where
    E: StorageEngine + 'static,
{
    let result = (|| {
        let mut root = build_child(plan, engine, catalog, subqueries, correlated, form)?;
        let schema = root.schema().clone();
        // Pull discipline: ask the root for its next tuple until end-of-stream.
        // Each `?` propagates a fatal operator error.
        let mut rows = Vec::new();
        while let Some(tuple) = root.next()? {
            rows.push(tuple);
        }
        Ok((schema, rows))
    })();
    raise_cast_fault(result)
}

/// Runtime-selectable execution model held by a `Session`.
///
/// Enum dispatch (like the `Planner` enum) rather than `Box<dyn ExecutionModel>`
/// because `execute` is generic over the storage engine — so the trait isn't
/// object-safe — and the model set is closed (`Volcano`, `Push`, `Batch`). The session
/// swaps this to change evaluation strategy at runtime.
/// `Copy` so the session can capture the active model by value into a
/// correlated evaluator's `'static` closure (H4c).
#[derive(Default, Clone, Copy)]
pub enum ExecModel {
    #[default]
    Volcano,
    Push,
    /// Column batches (`execution::batch`, DB-79): every operator behind the
    /// row/batch bridges until later steps give it a batch form.
    Batch,
}

impl ExecModel {
    /// Execute `plan` with the selected model, returning its output schema and
    /// rows. `subqueries` are the statement's materialized uncorrelated
    /// `InSubquery` sets (empty when the plan has no IN/EXISTS filter);
    /// `correlated` its per-outer-row correlated evaluators (empty when none).
    pub fn execute<E, CatE>(
        &self,
        plan: &PhysOp,
        engine: &Arc<E>,
        catalog: &Catalog<CatE>,
        subqueries: &[InSubquerySet],
        correlated: &[CorrelatedEvaluator],
    ) -> Result<(Schema, Vec<Tuple>)>
    where
        E: StorageEngine + 'static,
        CatE: StorageEngine,
    {
        match self {
            ExecModel::Volcano => Volcano.execute(plan, engine, catalog, subqueries, correlated),
            ExecModel::Batch => {
                execute_volcano(plan, engine, catalog, subqueries, correlated, Form::Batch)
            }
            ExecModel::Push => {
                crate::execution::push::Push.execute(plan, engine, catalog, subqueries, correlated)
            }
        }
    }

    /// `execute` for a plan that writes nothing (DB-62): within this one
    /// execution, derived tables with equal shareable plans are computed
    /// once and their rows reused. The caller vouches that no write of the
    /// statement happens while the plan runs: it is a SELECT, or a read the
    /// statement finishes before its first write.
    pub fn execute_read<E, CatE>(
        &self,
        plan: &PhysOp,
        engine: &Arc<E>,
        catalog: &Catalog<CatE>,
        subqueries: &[InSubquerySet],
        correlated: &[CorrelatedEvaluator],
        keep_base_scans: bool,
    ) -> Result<(Schema, Vec<Tuple>)>
    where
        E: StorageEngine + 'static,
        CatE: StorageEngine,
    {
        assert!(
            !matches!(
                plan,
                PhysOp::Insert { .. } | PhysOp::Update { .. } | PhysOp::Delete { .. }
            ),
            "a write plan shares no derived table"
        );
        let source = SharingSource::new(catalog, plan, keep_base_scans);
        match self {
            ExecModel::Volcano => {
                execute_volcano(plan, engine, &source, subqueries, correlated, Form::Row)
            }
            ExecModel::Batch => {
                execute_volcano(plan, engine, &source, subqueries, correlated, Form::Batch)
            }
            ExecModel::Push => {
                crate::execution::push::execute_push(plan, engine, &source, subqueries, correlated)
            }
        }
    }

    /// `execute`, resolving tables through `tables` instead of the catalog:
    /// a correlated subquery's kept plan reads each table's catalog facts
    /// once per statement (DB-57).
    pub fn execute_cached<E, CatE>(
        &self,
        plan: &PhysOp,
        engine: &Arc<E>,
        tables: &TableCache<CatE>,
    ) -> Result<(Schema, Vec<Tuple>)>
    where
        E: StorageEngine + 'static,
        CatE: StorageEngine,
    {
        // A kept plan carries no subquery of its own (binder-refused).
        match self {
            ExecModel::Volcano => execute_volcano(plan, engine, tables, &[], &[], Form::Row),
            ExecModel::Batch => execute_volcano(plan, engine, tables, &[], &[], Form::Batch),
            ExecModel::Push => crate::execution::push::execute_push(plan, engine, tables, &[], &[]),
        }
    }

    /// Identifier of the active model, for logging / introspection.
    pub fn name(&self) -> &'static str {
        match self {
            ExecModel::Volcano => Volcano.name(),
            ExecModel::Push => crate::execution::push::Push.name(),
            ExecModel::Batch => "batch",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // `execute` (build + drive) is exercised end-to-end by every SELECT/DML in
    // the e2e suite, and its build half by the `execution::build` tests; here
    // we just pin the models' identities.
    #[test]
    fn model_names() {
        assert_eq!(Volcano.name(), "volcano");
        assert_eq!(ExecModel::default().name(), "volcano");
        assert_eq!(ExecModel::Push.name(), "push");
        assert_eq!(ExecModel::Batch.name(), "batch");
    }
}
