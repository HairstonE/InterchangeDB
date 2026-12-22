//! The batch form of the hash join (DB-85, step 4 of
//! `docs/plan-batch-executor.md`): inner, LEFT OUTER, semi and anti joins.
//! It gives the rows of the row `HashJoin` in the same order: for each outer
//! row in turn, its matching inner rows in build order, then the NULL pad of
//! a LEFT OUTER row that kept none.
//!
//! The keys are the row join's: `key_bytes` puts each key part in the form
//! whose equality agrees with `Value::compare_sql`, and a NULL part matches
//! nothing. The table is built when the first outer batch arrives,
//! and an outer key is evaluated only when the table is not empty (see the
//! NOTEs on `HashJoin`). A semi or anti join's table is the row join's
//! (`HashTable`, `KeptHashTable`); an inner or LEFT OUTER join holds its
//! inner rows as columns (`BuildSide`), and its output picks rows of both
//! sides (`Column::pick`, DB-91), so no value is copied.
//!
//! Errors follow the rule of `batch_operators` (decision 123): a batch run
//! that ends in an error runs again under `Volcano`. NOTE: this join evaluates
//! every key part of a batch's rows where the row join stops at a row's
//! first NULL part, so it may fail where the row join does not; the rerun
//! then gives the row join's answer.

use std::sync::Arc;

use crate::catalog::Schema;
use crate::common::{Error, Result};
use crate::execution::batch::{Batch, BatchOperator, Column, BATCH_ROW_COUNT_MAX, PICKED_NULL};
use crate::execution::batch_operators::{passing, select};
use crate::execution::kernel::{ColumnExpression, RowsOnce};
use crate::execution::key_bytes::{ByteMap, KeyMode, KeySource};
use crate::execution::operators::join::{concat_schemas, HashTable};
use crate::execution::KeptHashTable;
use crate::sql::ir::expr::{Expression, InSubquerySet, Predicate};
use crate::sql::ir::logical::JoinKind;

/// The hash key of each row of a batch, as slices of one buffer; no key for a
/// row with a NULL part, or for any row when the table is empty.
struct Keys {
    bytes: Vec<u8>,
    spans: Vec<Option<std::ops::Range<usize>>>,
}

impl Keys {
    fn none(row_count: usize) -> Self {
        Keys {
            bytes: Vec::new(),
            spans: vec![None; row_count],
        }
    }

    fn len(&self) -> usize {
        self.spans.len()
    }

    /// Row `row`'s key bytes, `None` for a NULL part.
    fn get(&self, row: usize) -> Option<&[u8]> {
        self.spans[row].clone().map(|span| &self.bytes[span])
    }
}

/// The build side of an inner or LEFT OUTER join: the inner rows as one set
/// of columns, joined once when the table is built, and each key's row
/// numbers in build order.
///
/// NOTE: before DB-91 the table held the inner rows as rows (the row join's
/// `HashTable`), and each output batch built its inner columns again from
/// those values. A semi or anti join still uses `HashTable`, which holds
/// keys only, so the kept table of a recursive step (DB-60) serves both
/// forms.
#[derive(Default)]
struct BuildSide {
    columns: Vec<Arc<Column>>,
    rows_by_key: ByteMap<Vec<u32>>,
}

/// One outer batch being probed, and how far.
struct Probe {
    /// The batch's columns, shared by the picks of every output chunk.
    columns: Vec<Arc<Column>>,
    row_count: usize,
    keys: Keys,
    /// The row being probed, and its next match.
    row: usize,
    match_index: usize,
    /// Whether the row being probed kept a pair: a LEFT OUTER row that kept
    /// none is padded once its matches are done.
    kept_pair: bool,
}

/// One step of a probe, in output order.
enum Slot {
    /// A candidate pair: the outer row and an inner row with its key.
    Pair(u32, u32),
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
    /// The keys of a semi or anti join; empty for the other kinds.
    table: Arc<HashTable>,
    kept: Option<KeptHashTable>,
    /// The inner rows of an inner or LEFT OUTER join; empty for the others.
    build: BuildSide,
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
            build: BuildSide::default(),
            outer_keys: compile(outer_keys),
            inner_keys: compile(inner_keys),
            kind,
            residual,
            right_width,
            probe: None,
        }
    }

    fn keys_only(&self) -> bool {
        matches!(self.kind, JoinKind::Semi | JoinKind::Anti)
    }

    /// The hash key of each row of `batch` (`encode_key_part`), all in one
    /// buffer.
    fn keys(parts: &[ColumnExpression], batch: &Batch) -> Keys {
        let rows = RowsOnce::new();
        // Arrow key columns are read as arrays, with no `Value` per row.
        let evaluated: Vec<Column> = parts
            .iter()
            .map(|part| part.evaluate_with(batch, &rows))
            .collect();
        let sources: Vec<KeySource> = evaluated.iter().map(KeySource::new).collect();
        assert!(sources.iter().all(|part| part.len() == batch.row_count()));
        let parts: Vec<_> = sources
            .iter()
            .map(|source| source.encoder(KeyMode::Join))
            .collect();
        let mut keys = Keys {
            // NOTE: a guess of one 9-byte integer part per key part.
            bytes: Vec::with_capacity(batch.row_count() * parts.len() * 9),
            spans: Vec::with_capacity(batch.row_count()),
        };
        for row in 0..batch.row_count() {
            // Every part of the row is read, NULL or not.
            let start = keys.bytes.len();
            let mut null = false;
            for part in &parts {
                null |= !part(row, &mut keys.bytes);
            }
            if null {
                keys.bytes.truncate(start);
                keys.spans.push(None);
            } else {
                keys.spans.push(Some(start..keys.bytes.len()));
            }
        }
        keys
    }

    /// Drain the build side into the table, as `HashJoin::build_table`: the
    /// keys of a semi or anti join, the rows of the other kinds.
    fn build_table(&mut self, mut inner: Box<dyn BatchOperator>) -> Result<()> {
        assert!(self.table.is_empty() && self.build.rows_by_key.is_empty());
        // A kept table exists only for a semi or anti join.
        assert!(self.kept.is_none() || self.keys_only());
        if !self.keys_only() {
            return self.build_rows(inner);
        }
        let mut table = HashTable::default();
        while let Some(batch) = inner.next_batch()? {
            let keys = Self::keys(&self.inner_keys, &batch);
            for key in (0..keys.len()).filter_map(|row| keys.get(row)) {
                if !table.contains_key(key) {
                    table.insert(key.to_vec(), Vec::new());
                }
            }
        }
        self.table = Arc::new(table);
        if let Some(kept) = &self.kept {
            // As in `HashJoin::build_table`: equal tables, the first kept.
            self.table = kept.get_or_init(|| self.table.clone()).clone();
        }
        Ok(())
    }

    /// The `BuildSide` of an inner or LEFT OUTER join. A side of
    /// `PICKED_NULL` rows or more has no row number; it fails, and the
    /// statement runs again under `Volcano` (decision 123).
    fn build_rows(&mut self, mut inner: Box<dyn BatchOperator>) -> Result<()> {
        let mut parts: Vec<Vec<Column>> = vec![Vec::new(); self.right_width];
        let mut rows_by_key = ByteMap::<Vec<u32>>::default();
        let mut row_count = 0usize;
        while let Some(batch) = inner.next_batch()? {
            if row_count + batch.row_count() >= PICKED_NULL as usize {
                return Err(Error::Internal(
                    "the build side of a batch hash join has too many rows".into(),
                ));
            }
            let keys = Self::keys(&self.inner_keys, &batch);
            for offset in 0..keys.len() {
                let Some(key) = keys.get(offset) else {
                    continue;
                };
                let row = (row_count + offset) as u32;
                // Allocate the key only for a key the table has not seen.
                match rows_by_key.get_mut(key) {
                    Some(rows) => rows.push(row),
                    None => {
                        rows_by_key.insert(key.to_vec(), vec![row]);
                    }
                }
            }
            row_count += batch.row_count();
            assert_eq!(batch.columns().len(), self.right_width);
            for (part, column) in parts.iter_mut().zip(batch.into_columns()) {
                part.push(column);
            }
        }
        let columns: Vec<Arc<Column>> = parts
            .into_iter()
            .map(|part| Arc::new(Column::concat(part)))
            .collect();
        assert!(columns.iter().all(|column| column.len() == row_count));
        self.build = BuildSide {
            columns,
            rows_by_key,
        };
        Ok(())
    }

    /// The next outer batch with rows and its keys; `None` at the end.
    fn next_outer(&mut self) -> Result<Option<(Batch, Keys)>> {
        // Ends: each pass takes a batch of a finite input.
        while let Some(batch) = self.outer.next_batch()? {
            if batch.row_count() == 0 {
                continue;
            }
            if let Some(inner) = self.inner.take() {
                self.build_table(inner)?;
            }
            // An empty table matches nothing: no outer key is evaluated.
            let empty = match self.keys_only() {
                true => self.table.is_empty(),
                false => self.build.rows_by_key.is_empty(),
            };
            let keys = if empty {
                Keys::none(batch.row_count())
            } else {
                Self::keys(&self.outer_keys, &batch)
            };
            assert_eq!(keys.len(), batch.row_count());
            return Ok(Some((batch, keys)));
        }
        Ok(None)
    }

    /// The outer rows of `batch` a semi or anti join keeps, or `None` for
    /// none.
    fn semi_or_anti(&self, batch: Batch, keys: &Keys) -> Option<Batch> {
        let semi = self.kind == JoinKind::Semi;
        let keep: arrow_array::BooleanArray = (0..keys.len())
            .map(|row| {
                let found = keys.get(row).is_some_and(|k| self.table.contains_key(k));
                Some(found == semi)
            })
            .collect();
        match keep.true_count() {
            0 => None,
            count if count == batch.row_count() => Some(batch),
            count => Some(select(batch, &keep, count)),
        }
    }

    /// The next slots of `probe`, at most `BATCH_ROW_COUNT_MAX` of them: a
    /// pair, or the end of a row that had no match, takes one; the end of a
    /// row that had matches takes none. So a chunk's output, a kept pair or
    /// a pad per slot at most, fits one batch.
    fn slots(rows_by_key: &ByteMap<Vec<u32>>, probe: &mut Probe) -> Vec<Slot> {
        // Sized by the rows left, not `BATCH_ROW_COUNT_MAX`: a correlated
        // subquery runs this on batches of about one row.
        let mut slots = Vec::with_capacity((probe.row_count - probe.row).min(BATCH_ROW_COUNT_MAX));
        let mut cost = 0;
        while probe.row < probe.row_count && cost < BATCH_ROW_COUNT_MAX {
            let row = probe.row as u32;
            let matches = probe
                .keys
                .get(probe.row)
                .and_then(|key| rows_by_key.get(key))
                .map_or(&[][..], Vec::as_slice);
            if matches.is_empty() {
                cost += 1;
            }
            let take = (matches.len() - probe.match_index).min(BATCH_ROW_COUNT_MAX - cost);
            for &inner in &matches[probe.match_index..probe.match_index + take] {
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
    /// row `inner`, or to NULLs for `PICKED_NULL`: picks of both sides.
    fn joined(&self, outer: &[Arc<Column>], rows: &[u32], inner: &[u32]) -> Batch {
        assert_eq!(rows.len(), inner.len());
        assert!(!rows.contains(&PICKED_NULL), "every pair has its outer row");
        assert_eq!(self.build.columns.len(), self.right_width);
        let mut columns = Column::pick_all(outer, rows);
        columns.extend(Column::pick_all(&self.build.columns, inner));
        assert_eq!(columns.len(), self.schema.columns.len());
        Batch::from_columns(columns, rows.len())
    }

    /// The output of one chunk of an inner or LEFT OUTER probe, in the row
    /// join's order; `None` when it has no row.
    fn chunk(&self, probe: &mut Probe) -> Option<Batch> {
        let slots = Self::slots(&self.build.rows_by_key, probe);
        let mut pairs: Vec<(u32, u32)> = Vec::with_capacity(slots.len());
        pairs.extend(slots.iter().filter_map(|slot| match slot {
            Slot::Pair(row, inner) => Some((*row, *inner)),
            Slot::End(_) => None,
        }));
        let pass = match &self.residual {
            Some(residual) if !pairs.is_empty() => {
                let (rows, inner): (Vec<u32>, Vec<u32>) = pairs.iter().copied().unzip();
                let candidates = self.joined(&probe.columns, &rows, &inner);
                let pass = passing(&residual.evaluate(&candidates));
                assert_eq!(pass.len(), pairs.len());
                pass.values().iter().collect()
            }
            _ => vec![true; pairs.len()],
        };
        let mut pass = pass.into_iter();
        let mut rows = Vec::with_capacity(slots.len());
        let mut inner = Vec::with_capacity(slots.len());
        for slot in slots {
            match slot {
                Slot::Pair(row, inner_row) => {
                    if pass.next().expect("a verdict per pair") {
                        probe.kept_pair = true;
                        rows.push(row);
                        inner.push(inner_row);
                    }
                }
                Slot::End(row) => {
                    if self.kind == JoinKind::LeftOuter && !probe.kept_pair {
                        rows.push(row);
                        inner.push(PICKED_NULL);
                    }
                    probe.kept_pair = false;
                }
            }
        }
        assert!(pass.next().is_none() && rows.len() <= BATCH_ROW_COUNT_MAX);
        (!rows.is_empty()).then(|| self.joined(&probe.columns, &rows, &inner))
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
                None => match self.next_outer()? {
                    None => return Ok(None),
                    Some((batch, keys)) if self.keys_only() => {
                        match self.semi_or_anti(batch, &keys) {
                            Some(batch) => return Ok(Some(batch)),
                            None => continue,
                        }
                    }
                    Some((batch, keys)) => Probe {
                        row_count: batch.row_count(),
                        columns: batch.into_columns().into_iter().map(Arc::new).collect(),
                        keys,
                        row: 0,
                        match_index: 0,
                        kept_pair: false,
                    },
                },
            };
            // Each chunk moves the probe on, so this loop ends.
            let before = (probe.row, probe.match_index);
            let output = self.chunk(&mut probe);
            assert!((probe.row, probe.match_index) > before, "a chunk moves on");
            if probe.row < probe.row_count {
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
