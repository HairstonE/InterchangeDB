//! The batch form of the hash join (DB-85, step 4 of
//! `docs/plan-batch-executor.md`): inner, LEFT OUTER, semi and anti joins.
//! It gives the rows of the row `HashJoin` in the same order: for each outer
//! row in turn, its matching inner rows in build order, then the NULL pad of
//! a LEFT OUTER row that kept none.
//!
//! The keys are the row join's: `normalized_key` puts each key part in the
//! form whose equality agrees with `Value::compare_sql`, and a NULL part
//! matches nothing. The build side and the table are the row join's too
//! (`HashTable`, `KeptHashTable`): the inner rows by key, built when the
//! first outer batch arrives, and an outer key is evaluated only when the
//! table is not empty (see the NOTEs on `HashJoin`).
//!
//! Errors follow the rule of `batch_operators` (decision 123): a batch run
//! that ends in an error runs again under `Volcano`. NOTE: this join evaluates
//! every key part of a batch's rows where the row join stops at a row's
//! first NULL part, so it may fail where the row join does not; the rerun
//! then gives the row join's answer.

use std::sync::Arc;

use arrow_array::UInt32Array;
use arrow_select::take::take;

use crate::catalog::Schema;
use crate::common::Result;
use crate::execution::batch::{column_values, Batch, BatchOperator, Column, BATCH_ROW_COUNT_MAX};
use crate::execution::batch_operators::{passing, select};
use crate::execution::kernel::{ColumnExpression, RowsOnce};
use crate::execution::operators::join::{concat_schemas, normalized_key, HashTable};
use crate::execution::{KeptHashTable, Tuple};
use crate::sql::ir::expr::{Expression, InSubquerySet, Predicate};
use crate::sql::ir::logical::JoinKind;
use crate::types::Value;

/// The value a NULL pad refers to in `joined`.
static NULL: Value = Value::Null;

/// One outer batch being probed, and how far.
struct Probe {
    batch: Batch,
    /// Each row's hash key; `None` for a NULL part or an empty table.
    keys: Vec<Option<Vec<Value>>>,
    /// The row being probed, and its next match.
    row: usize,
    match_index: usize,
    /// Whether the row being probed kept a pair: a LEFT OUTER row that kept
    /// none is padded once its matches are done.
    kept_pair: bool,
}

/// One step of a probe, in output order.
enum Slot<'a> {
    /// A candidate pair: the outer row and an inner row with its key.
    Pair(u32, &'a Tuple),
    /// The outer row's matches are done.
    End(u32),
}

/// The batch form of `HashJoin`.
pub struct BatchHashJoin {
    schema: Schema,
    outer: Box<dyn BatchOperator>,
    /// The build side until the first outer batch arrives; `None` once the
    /// table is built, or from the start when `kept` holds it.
    inner: Option<Box<dyn BatchOperator>>,
    table: Arc<HashTable>,
    kept: Option<KeptHashTable>,
    outer_keys: Vec<ColumnExpression>,
    inner_keys: Vec<ColumnExpression>,
    kind: JoinKind,
    /// The ON conjuncts beyond the key, over `outer ++ inner` columns.
    residual: Option<ColumnExpression>,
    right_width: usize,
    probe: Option<Probe>,
}

impl BatchHashJoin {
    /// A join of `kind` on `outer_keys[i] = inner_keys[i]`. `inner` and
    /// `kept` are as for `HashJoin::semi_or_anti` (a semi or anti join), or
    /// `inner` is `Some` and `kept` `None` (inner and LEFT OUTER). Only an
    /// inner or LEFT OUTER join has a `residual`.
    // CLIPPY-ALLOW(too_many_arguments): the fields of `PhysOp::HashJoin`,
    // plus the statement's subqueries and the kept table, as `build.rs`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        outer: Box<dyn BatchOperator>,
        inner: Option<Box<dyn BatchOperator>>,
        outer_keys: Vec<Expression>,
        inner_keys: Vec<Expression>,
        kind: JoinKind,
        residual: Option<Predicate>,
        subqueries: &[InSubquerySet],
        kept: Option<KeptHashTable>,
    ) -> Self {
        assert!(!outer_keys.is_empty(), "a hash join needs a key");
        assert_eq!(outer_keys.len(), inner_keys.len());
        let keys_only = matches!(kind, JoinKind::Semi | JoinKind::Anti);
        assert!(!keys_only || residual.is_none());
        assert!(keys_only || (inner.is_some() && kept.is_none()));
        let built = kept.as_ref().and_then(|k| k.get()).cloned();
        assert_eq!(
            inner.is_none(),
            built.is_some(),
            "build once, from one side"
        );
        // A semi or anti join gives outer rows only, as `HashJoin`.
        let (schema, right_width) = match (&inner, kind) {
            (_, JoinKind::Semi | JoinKind::Anti) => (outer.schema().clone(), 0),
            (Some(inner), JoinKind::Inner | JoinKind::LeftOuter) => {
                let nullable = kind == JoinKind::LeftOuter;
                let schema = concat_schemas(outer.schema(), inner.schema(), nullable);
                (schema, inner.schema().columns.len())
            }
            (None, _) => unreachable!("an inner or LEFT OUTER join builds its inner"),
        };
        // The row join compiles its keys with no subquery (`build.rs`).
        let compile = |keys: Vec<Expression>| -> Vec<ColumnExpression> {
            keys.into_iter()
                .map(|key| ColumnExpression::new(key, &[], &[]))
                .collect()
        };
        let residual = residual.map(|predicate| {
            let predicate = Expression::Predicate(Box::new(predicate));
            ColumnExpression::new(predicate, subqueries, &[])
        });
        Self {
            schema,
            outer,
            inner,
            table: built.unwrap_or_default(),
            kept,
            outer_keys: compile(outer_keys),
            inner_keys: compile(inner_keys),
            kind,
            residual,
            right_width,
            probe: None,
        }
    }

    /// The hash key of each row of `batch` (`normalized_key`).
    fn keys(parts: &[ColumnExpression], batch: &Batch) -> Vec<Option<Vec<Value>>> {
        let rows = RowsOnce::new();
        let mut parts: Vec<std::vec::IntoIter<Value>> = parts
            .iter()
            .map(|part| column_values(part.evaluate_with(batch, &rows)).into_iter())
            .collect();
        let keys: Vec<Option<Vec<Value>>> = (0..batch.row_count())
            .map(|_| {
                // Every part's value of the row is taken, NULL or not, so the
                // parts stay at the same row.
                let values: Vec<Value> = parts
                    .iter_mut()
                    .map(|part| part.next().expect("a key part has every row"))
                    .collect();
                normalized_key(values.into_iter())
            })
            .collect();
        assert!(parts.iter_mut().all(|part| part.next().is_none()));
        keys
    }

    /// Drain the build side into the table, as `HashJoin::build_table`.
    ///
    /// NOTE: the table holds the inner rows as rows, the row join's
    /// `HashTable`, so the build side costs the row join's memory and the
    /// kept table of a recursive step (DB-60) serves both forms. The cost is
    /// that `joined` builds the inner columns of each output batch again
    /// from values. A column form of the build side would need a second
    /// table type; that is a measured choice for a later step.
    fn build_table(&mut self, mut inner: Box<dyn BatchOperator>) -> Result<()> {
        assert!(self.table.is_empty());
        let keys_only = matches!(self.kind, JoinKind::Semi | JoinKind::Anti);
        let mut table = HashTable::new();
        while let Some(batch) = inner.next_batch()? {
            let keys = Self::keys(&self.inner_keys, &batch);
            if keys_only {
                for key in keys.into_iter().flatten() {
                    table.entry(key).or_default();
                }
                continue;
            }
            for (key, row) in keys.into_iter().zip(batch.into_rows()) {
                if let Some(key) = key {
                    table.entry(key).or_default().push(row);
                }
            }
        }
        self.table = Arc::new(table);
        if let Some(kept) = &self.kept {
            assert!(keys_only);
            // As in `HashJoin::build_table`: equal tables, the first kept.
            self.table = kept.get_or_init(|| self.table.clone()).clone();
        }
        Ok(())
    }

    /// The next outer batch with rows, its keys evaluated; `None` at the end.
    fn next_probe(&mut self) -> Result<Option<Probe>> {
        // Ends: each pass takes a batch of a finite input.
        while let Some(batch) = self.outer.next_batch()? {
            if batch.row_count() == 0 {
                continue;
            }
            if let Some(inner) = self.inner.take() {
                self.build_table(inner)?;
            }
            // An empty table matches nothing: no outer key is evaluated.
            let keys = if self.table.is_empty() {
                vec![None; batch.row_count()]
            } else {
                Self::keys(&self.outer_keys, &batch)
            };
            assert_eq!(keys.len(), batch.row_count());
            return Ok(Some(Probe {
                batch,
                keys,
                row: 0,
                match_index: 0,
                kept_pair: false,
            }));
        }
        Ok(None)
    }

    /// The outer rows of `probe` a semi or anti join keeps, or `None` for none.
    fn semi_or_anti(&self, probe: &Probe) -> Option<Batch> {
        let semi = self.kind == JoinKind::Semi;
        let keep: arrow_array::BooleanArray = probe
            .keys
            .iter()
            .map(|key| {
                let found = key.as_ref().is_some_and(|k| self.table.contains_key(k));
                Some(found == semi)
            })
            .collect();
        match keep.true_count() {
            0 => None,
            count if count == probe.batch.row_count() => Some(probe.batch.clone()),
            count => Some(select(&probe.batch, &keep, count)),
        }
    }

    /// The next slots of `probe`, at most `BATCH_ROW_COUNT_MAX` of them: a
    /// pair, or the end of a row that had no match, takes one; the end of a
    /// row that had matches takes none. So a chunk's output, a kept pair or
    /// a pad per slot at most, fits one batch.
    fn slots<'a>(table: &'a HashTable, probe: &mut Probe) -> Vec<Slot<'a>> {
        let mut slots = Vec::new();
        let mut cost = 0;
        while probe.row < probe.batch.row_count() && cost < BATCH_ROW_COUNT_MAX {
            let row = probe.row as u32;
            let matches = probe.keys[probe.row]
                .as_ref()
                .and_then(|key| table.get(key))
                .map_or(&[][..], Vec::as_slice);
            if matches.is_empty() {
                cost += 1;
            }
            let take = (matches.len() - probe.match_index).min(BATCH_ROW_COUNT_MAX - cost);
            for inner in &matches[probe.match_index..probe.match_index + take] {
                slots.push(Slot::Pair(row, inner));
            }
            cost += take;
            probe.match_index += take;
            if probe.match_index < matches.len() {
                break;
            }
            slots.push(Slot::End(row));
            probe.row += 1;
            probe.match_index = 0;
        }
        assert!(cost <= BATCH_ROW_COUNT_MAX);
        slots
    }

    /// The batch of outer rows `rows` of `outer`, each joined to its inner
    /// row or, for `None`, to NULLs.
    fn joined(&self, outer: &Batch, rows: &[u32], inner: &[Option<&Tuple>]) -> Batch {
        assert_eq!(rows.len(), inner.len());
        let indices = UInt32Array::from(rows.to_vec());
        let mut columns: Vec<Column> = outer
            .columns()
            .iter()
            .map(|column| match column {
                Column::Arrow(array) => {
                    Column::Arrow(take(array, &indices, None).expect("indices of the batch"))
                }
                Column::Values(values) => {
                    Column::Values(rows.iter().map(|&i| values[i as usize].clone()).collect())
                }
            })
            .collect();
        for index in 0..self.right_width {
            // A NULL pad is a reference to `NULL`, so no value is cloned
            // unless the column stays a list.
            let values = inner.iter().map(|row| row.map_or(&NULL, |row| &row[index]));
            columns.push(Column::from_refs(values, inner.len()));
        }
        assert_eq!(columns.len(), self.schema.columns.len());
        Batch::from_columns(columns, rows.len())
    }

    /// The output of one chunk of an inner or LEFT OUTER probe, in the row
    /// join's order; `None` when it has no row.
    fn chunk(&self, probe: &mut Probe) -> Option<Batch> {
        let slots = Self::slots(&self.table, probe);
        let pairs: Vec<(u32, &Tuple)> = slots
            .iter()
            .filter_map(|slot| match slot {
                Slot::Pair(row, inner) => Some((*row, *inner)),
                Slot::End(_) => None,
            })
            .collect();
        let pass = match &self.residual {
            Some(residual) if !pairs.is_empty() => {
                let (rows, inner): (Vec<u32>, Vec<Option<&Tuple>>) =
                    pairs.iter().map(|&(row, inner)| (row, Some(inner))).unzip();
                let candidates = self.joined(&probe.batch, &rows, &inner);
                let pass = passing(&residual.evaluate(&candidates));
                assert_eq!(pass.len(), pairs.len());
                pass.values().iter().collect()
            }
            _ => vec![true; pairs.len()],
        };
        let mut pass = pass.into_iter();
        let (mut rows, mut inner) = (Vec::new(), Vec::new());
        for slot in slots {
            match slot {
                Slot::Pair(row, tuple) => {
                    if pass.next().expect("a verdict per pair") {
                        probe.kept_pair = true;
                        rows.push(row);
                        inner.push(Some(tuple));
                    }
                }
                Slot::End(row) => {
                    if self.kind == JoinKind::LeftOuter && !probe.kept_pair {
                        rows.push(row);
                        inner.push(None);
                    }
                    probe.kept_pair = false;
                }
            }
        }
        assert!(pass.next().is_none() && rows.len() <= BATCH_ROW_COUNT_MAX);
        (!rows.is_empty()).then(|| self.joined(&probe.batch, &rows, &inner))
    }
}

impl BatchOperator for BatchHashJoin {
    fn next_batch(&mut self) -> Result<Option<Batch>> {
        // Ends: each pass takes at least one slot of the current outer batch
        // or the next outer batch of a finite input; a pass with no output
        // row yields nothing.
        loop {
            let mut probe = match self.probe.take() {
                Some(probe) => probe,
                None => match self.next_probe()? {
                    Some(probe) => probe,
                    None => return Ok(None),
                },
            };
            if matches!(self.kind, JoinKind::Semi | JoinKind::Anti) {
                match self.semi_or_anti(&probe) {
                    Some(batch) => return Ok(Some(batch)),
                    None => continue,
                }
            }
            // Each chunk moves the probe on, so this loop ends.
            let before = (probe.row, probe.match_index);
            let output = self.chunk(&mut probe);
            assert!((probe.row, probe.match_index) > before, "a chunk moves on");
            if probe.row < probe.batch.row_count() {
                self.probe = Some(probe);
            }
            if let Some(batch) = output {
                return Ok(Some(batch));
            }
        }
    }

    fn schema(&self) -> &Schema {
        &self.schema
    }
}

#[cfg(test)]
mod tests;
