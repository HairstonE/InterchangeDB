//! `DerivedScan` — a materialized FROM-subquery leaf (H4a).
//!
//! A leaf of the outer operator tree that presents an inner subquery's output
//! as though it were a table scan. On the first `next()` it drains the child
//! (the built subplan) into an owned buffer, then iterates the buffer across
//! subsequent calls — the same eager-collect shape as `SeqScan` /
//! `HashAggregate`, for the same reason (the child's borrow can't be held
//! inside a self-referential iterator).
//!
//! The output `schema` travels in the `PhysOp::DerivedScan` IR, so the builder
//! constructs this leaf with NO catalog lookup (a derived table has no catalog
//! entry — its alias is its only name).

use std::sync::Arc;

use crate::catalog::{ColumnDef, Schema, TableId};
use crate::common::{Error, Result};
use crate::execution::batch::Batch;
use crate::execution::build::{DerivedStore, StoredResult};
use crate::execution::{Executor, Tuple};

/// Explicit bound on the rows a derived table materializes (limit on
/// everything): 2^20 rows — the same rationale and scale as
/// `HashAggregate`'s `MAX_GROUP_COUNT`. The whole subquery output is buffered
/// in memory; exceeding this is a query error
/// (`Error::DerivedRowLimit`) rather than growth without bound. (Recorded lever: a streaming
/// derived scan / spill; today the buffer is eager.)
pub(crate) const MAX_DERIVED_ROWS: usize = 1 << 20;

/// The subplan of a shared derived scan (DB-62): built with the scan (the
/// first use of its plan in the statement), or built only if this use runs
/// before the rows are stored. `T` is the operator: a row operator here, a
/// batch operator in `BatchDerivedScan`.
pub enum SharedChild<T = Box<dyn Executor>> {
    Built(T),
    Later(Box<dyn FnMut() -> Result<T> + Send>),
}

/// A shared derived scan's statement store and plan key (DB-62).
pub(crate) type SharedPlan = (Arc<DerivedStore>, Vec<u8>);

/// A shared derived scan's place in the statement's store.
struct Sharing {
    store: Arc<DerivedStore>,
    key: Vec<u8>,
}

/// The rows a derived scan yields: its own, or the stored rows of its plan.
enum Rows {
    Owned(std::vec::IntoIter<Tuple>),
    Stored { rows: Arc<Vec<Tuple>>, next: usize },
}

/// Volcano leaf operator: materialize a subquery's rows, then yield them.
pub struct DerivedScan {
    schema: Arc<Schema>,
    /// The FROM-clause alias — for `explain`.
    alias: String,
    /// The subplan executor; drained once into `rows`. A shared scan whose
    /// rows are stored never takes it.
    child: Option<SharedChild>,
    /// `Some` when the statement shares this scan's plan (DB-62).
    sharing: Option<Sharing>,
    /// `None` until the first `next()` materializes; then the buffered rows.
    rows: Option<Rows>,
    /// `MAX_DERIVED_ROWS`, lowered only by tests.
    row_limit: usize,
}

impl DerivedScan {
    /// Construct a `DerivedScan` over a built subplan `child`. `columns` is the
    /// derived table's output schema (carried in the IR); the synthetic
    /// `Schema` reuses the alias as its name, has no PK, and `TableId(0)`
    /// (not a catalog table).
    pub fn new(alias: String, child: Box<dyn Executor>, columns: Vec<ColumnDef>) -> Self {
        Self::with_child(alias, columns, SharedChild::Built(child), None)
    }

    /// A derived scan whose plan, keyed `key`, every equal use of the
    /// statement shares through `store` (DB-62), when `shared` is
    /// `Some((store, key))`: the first use to run materializes and offers
    /// its rows; a later one reads them.
    pub(crate) fn shared(
        alias: String,
        columns: Vec<ColumnDef>,
        child: SharedChild,
        shared: Option<SharedPlan>,
    ) -> Self {
        let sharing = shared.map(|(store, key)| Sharing { store, key });
        Self::with_child(alias, columns, child, sharing)
    }

    fn with_child(
        alias: String,
        columns: Vec<ColumnDef>,
        child: SharedChild,
        sharing: Option<Sharing>,
    ) -> Self {
        let schema = Arc::new(Schema {
            name: alias.clone(),
            table_id: TableId(0),
            columns,
            primary_key: vec![],
        });
        Self {
            schema,
            alias,
            child: Some(child),
            sharing,
            rows: None,
            row_limit: MAX_DERIVED_ROWS,
        }
    }

    /// Lower the row limit so a test reaches it without a million rows.
    pub fn with_row_limit(mut self, row_limit: usize) -> Self {
        self.row_limit = row_limit;
        self
    }

    /// Drain the child into an owned buffer, bounded by `MAX_DERIVED_ROWS`.
    fn materialize(&mut self) -> Result<Vec<Tuple>> {
        let mut child = match self.child.take().expect("a derived scan materializes once") {
            SharedChild::Built(child) => child,
            SharedChild::Later(mut build) => build()?,
        };
        let mut buffer = Vec::new();
        while let Some(row) = child.next()? {
            // A query error, not a panic: one large client query must not
            // stop the process.
            if buffer.len() >= self.row_limit {
                return Err(Error::DerivedRowLimit {
                    limit: self.row_limit,
                });
            }
            buffer.push(row);
        }
        Ok(buffer)
    }

    /// The rows of this scan. A shared scan reads its plan's stored rows if
    /// a use stored them; else it runs its plan to the end, then offers the
    /// rows, so the store never holds a partial or failed result.
    fn fill(&mut self) -> Result<Rows> {
        let Some(sharing) = &self.sharing else {
            return Ok(Rows::Owned(self.materialize()?.into_iter()));
        };
        match sharing.store.rows(&sharing.key) {
            Some(StoredResult::Rows(rows)) => {
                self.child = None;
                return Ok(Rows::Stored { rows, next: 0 });
            }
            // A batch producer stored columns (DB-94): this row reader
            // converts them once, for itself.
            Some(StoredResult::Batches(batches)) => {
                self.child = None;
                let rows = batches.iter().cloned().flat_map(Batch::into_rows);
                return Ok(Rows::Owned(rows.collect::<Vec<_>>().into_iter()));
            }
            None => {}
        }
        let rows = Arc::new(self.materialize()?);
        let sharing = self.sharing.as_ref().expect("checked above");
        sharing
            .store
            .offer(&sharing.key, StoredResult::Rows(rows.clone()));
        Ok(Rows::Stored { rows, next: 0 })
    }
}

impl Executor for DerivedScan {
    fn next(&mut self) -> Result<Option<Tuple>> {
        if self.rows.is_none() {
            self.rows = Some(self.fill()?);
        }
        match self.rows.as_mut().expect("filled above") {
            Rows::Owned(rows) => Ok(rows.next()),
            Rows::Stored { rows, next } => {
                let row = rows.get(*next).cloned();
                *next += usize::from(row.is_some());
                Ok(row)
            }
        }
    }

    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn explain(&self, indent: usize) -> String {
        // Matches `PhysOp::DerivedScan`'s IR rendering: `DerivedScan(alias)`
        // header, then the materialized subplan indented one level (when it
        // is built and not yet run).
        let pad = "  ".repeat(indent);
        let mut out = format!("{pad}DerivedScan({})\n", self.alias);
        if let Some(SharedChild::Built(child)) = &self.child {
            out.push_str(&child.explain(indent + 1));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::test_util::VecExecutor;
    use crate::types::{ColumnType, Value};

    fn one_int_schema() -> Schema {
        Schema {
            name: "inner".into(),
            table_id: TableId(1),
            columns: vec![ColumnDef {
                name: "x".into(),
                ty: ColumnType::Int32,
                nullable: false,
                default: None,
            }],
            primary_key: vec![0],
        }
    }

    // The scan yields exactly the child's rows, in order, then None — and the
    // output schema is the alias-named derived schema, not the child's.
    #[test]
    fn yields_child_rows_under_derived_schema() {
        let child = Box::new(VecExecutor::new(
            one_int_schema(),
            vec![vec![Value::Int32(1)], vec![Value::Int32(2)]],
        ));
        let columns = vec![ColumnDef {
            name: "y".into(),
            ty: ColumnType::Int32,
            nullable: true,
            default: None,
        }];
        let mut op = DerivedScan::new("d".into(), child, columns);
        assert_eq!(op.schema().name, "d");
        assert_eq!(op.schema().columns[0].name, "y");
        assert_eq!(op.next().unwrap(), Some(vec![Value::Int32(1)]));
        assert_eq!(op.next().unwrap(), Some(vec![Value::Int32(2)]));
        assert_eq!(op.next().unwrap(), None);
        // Idempotent post-stream.
        assert_eq!(op.next().unwrap(), None);
    }

    // Empty subquery → no rows.
    #[test]
    fn empty_subquery_yields_none() {
        let child = Box::new(VecExecutor::new(one_int_schema(), vec![]));
        let columns = one_int_schema().columns;
        let mut op = DerivedScan::new("d".into(), child, columns);
        assert_eq!(op.next().unwrap(), None);
    }
}
