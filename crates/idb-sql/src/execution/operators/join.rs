//! Join operators (Phase 12).
//!
//! ## `JoinStrategy` trait
//!
//! Marker trait for join algorithms. Every join algorithm impls
//! `JoinStrategy` *and* `Executor` — the marker is a Phase-12 anchor for
//! the interchangeability thesis (Phase 14's `HashJoin` is the second
//! impl; Phase 18's planner-comparison harness picks among them).
//!
//! ## `NestedLoopJoin`
//!
//! Classic two-loop join: for each row of `outer`, scan `inner` and
//! emit `outer || inner` whenever `predicate(outer_row, inner_row)`
//! returns true. Output schema is the concatenation of outer + inner
//! schemas.
//!
//! Inner and LEFT OUTER (H3b): `new` is inner; `new_left_outer` pads every
//! outer row that matches nothing with a right side of NULLs. RIGHT and FULL
//! outer are not implemented (the binder rejects them). `HashJoin` mirrors
//! this with `new` / `new_left_outer` (the latter carrying a residual ON).
//!
//! ## Cost shape
//!
//! O(outer × inner). The inner side is re-iterated for every outer row,
//! so this is the worst-case join algorithm — fine for small inners
//! (TPC-C's district / warehouse tables) or correctness baselines, not
//! for analytical workloads. Phase 14 introduces `HashJoin` as the
//! second `JoinStrategy` for those cases.

use std::sync::Arc;

use crate::catalog::{ColumnDef, Schema, TableId};
use crate::common::Result;
use crate::execution::key_bytes::encode_key_part;
use crate::execution::{Executor, Tuple};
use crate::sql::ir::logical::JoinKind;
use crate::types::Value;

/// Marker trait for join-algorithm operators. Every implementor also
/// implements `Executor`; this exists so the planner / cost model can
/// reason about join strategies as a distinct family.
pub trait JoinStrategy: Executor {
    /// Identifier of the join algorithm — e.g., `"nested-loop"`,
    /// `"index-nested-loop"`, `"hash"`. Used in EXPLAIN output and by
    /// the Phase-14 cost model for algorithm-aware plan comparison.
    fn algorithm(&self) -> &'static str;
}

/// Predicate over a pair of `(outer, inner)` tuples. The join operator
/// owns the closure and calls it per pair. Returns `true` to emit a
/// joined row.
pub type JoinPredicate = Box<dyn Fn(&Tuple, &Tuple) -> bool + Send>;

/// Nested-loop join. Eager-materializes the inner side once, then iterates
/// the outer side lazily, scanning the buffered inner on each outer row.
/// `kind` selects inner vs LEFT OUTER (H3b): under `LeftOuter`, an outer
/// row that matches no inner row emits `outer ++ NULLs` (R1) instead of
/// dropping.
pub struct NestedLoopJoin {
    schema: Arc<Schema>,
    outer: Box<dyn Executor>,
    inner_rows: Vec<Tuple>,
    predicate: JoinPredicate,
    kind: JoinKind,
    /// Right-side column count — the width of the NULL pad a `LeftOuter`
    /// emits for an unmatched outer row.
    right_width: usize,

    /// Cached current outer row; we walk through all inner rows for each.
    current_outer: Option<Tuple>,
    inner_cursor: usize,
    /// Whether the current outer row matched any inner row — drives the
    /// LEFT OUTER pad (emit `outer ++ NULLs` iff this stayed false).
    matched_current: bool,

    /// Debug-only bound: rows emitted for the current outer row. Exceeds
    /// `inner_rows.len()` only if the scan cursor regressed and re-matched
    /// a row — the emit-path analogue of the structurally bounded scan in
    /// `next()` (explicit-limits rule: crash, don't stream forever).
    #[cfg(debug_assertions)]
    emitted_for_outer: usize,
}

impl NestedLoopJoin {
    /// Inner join from two children + a join predicate.
    ///
    /// `outer` is the driving side (iterated once); `inner` is buffered
    /// up-front by draining it via `next()` and stored in a `Vec`. The
    /// caller decides which side is outer — heuristic: pick the smaller
    /// expected output as the inner to minimize buffered memory.
    /// (Phase 14's cost model automates this choice.)
    pub fn new(
        outer: Box<dyn Executor>,
        inner: Box<dyn Executor>,
        predicate: JoinPredicate,
    ) -> Result<Self> {
        Self::build(outer, inner, predicate, JoinKind::Inner)
    }

    /// LEFT OUTER join (H3b): identical materialization, but an outer row
    /// that matches no inner row emits padded with `right_width` NULLs, and
    /// the output's right columns are nullable. `predicate` is the FULL ON
    /// (R1 — the whole ON gates the match; no conjunct is hoisted).
    pub fn new_left_outer(
        outer: Box<dyn Executor>,
        inner: Box<dyn Executor>,
        predicate: JoinPredicate,
    ) -> Result<Self> {
        Self::build(outer, inner, predicate, JoinKind::LeftOuter)
    }

    fn build(
        outer: Box<dyn Executor>,
        mut inner: Box<dyn Executor>,
        predicate: JoinPredicate,
        kind: JoinKind,
    ) -> Result<Self> {
        let right_width = inner.schema().columns.len();
        // Pre-materialize the inner side.
        let mut inner_rows = Vec::new();
        while let Some(t) = inner.next()? {
            inner_rows.push(t);
        }
        let right_nullable = matches!(kind, JoinKind::LeftOuter);
        let schema = Arc::new(concat_schemas(
            outer.schema(),
            inner.schema(),
            right_nullable,
        ));
        Ok(Self {
            schema,
            outer,
            inner_rows,
            predicate,
            kind,
            right_width,
            current_outer: None,
            inner_cursor: 0,
            matched_current: false,
            #[cfg(debug_assertions)]
            emitted_for_outer: 0,
        })
    }
}

impl Executor for NestedLoopJoin {
    fn next(&mut self) -> Result<Option<Tuple>> {
        loop {
            // If we don't have a current outer row, pull the next one.
            if self.current_outer.is_none() {
                self.current_outer = self.outer.next()?;
                self.inner_cursor = 0;
                self.matched_current = false;
                #[cfg(debug_assertions)]
                {
                    self.emitted_for_outer = 0;
                }
                if self.current_outer.is_none() {
                    // Outer exhausted → join is done.
                    return Ok(None);
                }
            }
            let outer_row = self.current_outer.as_ref().unwrap();

            // Scan inner from the current cursor; emit on first match.
            // `for` over the remaining range is structurally bounded, so
            // the no-match scan terminates even if the cursor bookkeeping
            // regresses; the emit path is bounded by `emitted_for_outer`
            // above (together: the explicit-limits rule — a progress bug
            // crashes in debug instead of spinning or streaming forever).
            for idx in self.inner_cursor..self.inner_rows.len() {
                self.inner_cursor = idx + 1;
                let inner_row = &self.inner_rows[idx];
                if (self.predicate)(outer_row, inner_row) {
                    self.matched_current = true;
                    #[cfg(debug_assertions)]
                    {
                        self.emitted_for_outer += 1;
                        debug_assert!(
                            self.emitted_for_outer <= self.inner_rows.len(),
                            "nested-loop emitted more rows for one outer row than the inner holds"
                        );
                    }
                    let mut joined = outer_row.clone();
                    joined.extend_from_slice(inner_row);
                    return Ok(Some(joined));
                }
            }

            // Inner exhausted for this outer row. LEFT OUTER (H3b): if
            // nothing matched, emit the outer row once padded with a
            // right-width run of NULLs, then advance. `take()` clears
            // `current_outer` so the next call pulls a fresh outer and this
            // pad fires at most once.
            if matches!(self.kind, JoinKind::LeftOuter) && !self.matched_current {
                let mut joined = self.current_outer.take().unwrap();
                joined.extend(std::iter::repeat_n(Value::Null, self.right_width));
                return Ok(Some(joined));
            }

            // Advance outer.
            self.current_outer = None;
        }
    }

    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn explain(&self, indent: usize) -> String {
        let pad = "  ".repeat(indent);
        let marker = match self.kind {
            JoinKind::Inner => "",
            JoinKind::LeftOuter => "(outer)",
            JoinKind::Semi | JoinKind::Anti => unreachable!("a nested loop is inner or outer"),
        };
        let mut out = format!("{}NestedLoopJoin{}\n", pad, marker);
        out.push_str(&self.outer.explain(indent + 1));
        // The inner side was consumed at construction time so we can't
        // recurse into it for EXPLAIN. Render a placeholder so plan
        // readers know an inner existed. Phase 14 (where join planning
        // becomes interesting) will retain the inner plan separately.
        out.push_str(&format!(
            "{}<materialized inner: {} rows>\n",
            "  ".repeat(indent + 1),
            self.inner_rows.len()
        ));
        out
    }
}

impl JoinStrategy for NestedLoopJoin {
    fn algorithm(&self) -> &'static str {
        "nested-loop"
    }
}

// ===========================================================================
// IndexNestedLoopJoin
// ===========================================================================

/// Index nested-loop join. For each outer row, build a key from the
/// configured outer columns and probe the inner table's secondary
/// index. Emits one joined row per matching inner row.
///
/// Cost: O(outer × index_lookup) — typically O(outer × log inner) for
/// BTree-backed indexes. Strictly better than `NestedLoopJoin` when the
/// inner has a usable index on the join key; Phase 14's cost model
/// picks between them.
pub struct IndexNestedLoopJoin<
    E: crate::storage::StorageEngine + 'static,
    L: crate::layout::DataLayout,
> {
    schema: Arc<Schema>,
    outer: Box<dyn Executor>,
    inner_table: Arc<crate::table::Table<E, L>>,
    inner_index: crate::table::IndexHandle,
    /// Column indices on the outer side that supply the index probe key.
    /// e.g. for `WHERE w.w_id = d.d_w_id` joined with an index on
    /// `district.d_w_id`, this is `[outer position of w_id]`.
    outer_key_cols: Vec<usize>,

    /// Cached current outer row + buffered matches we're streaming back.
    current_outer: Option<crate::execution::Tuple>,
    current_inner_buffer: Vec<crate::execution::Tuple>,
    inner_cursor: usize,
}

impl<E: crate::storage::StorageEngine + 'static, L: crate::layout::DataLayout>
    IndexNestedLoopJoin<E, L>
{
    pub fn new(
        outer: Box<dyn Executor>,
        inner_table: Arc<crate::table::Table<E, L>>,
        inner_index: crate::table::IndexHandle,
        outer_key_cols: Vec<usize>,
    ) -> Result<Self> {
        // Validate arity now so test failures are precise. The probe key
        // arity must match the index's indexed-column count.
        if outer_key_cols.len() != inner_index.def.columns.len() {
            return Err(crate::common::Error::IndexLookupArity {
                index: inner_index.def.name.clone(),
                expected: inner_index.def.columns.len(),
                actual: outer_key_cols.len(),
            });
        }
        let schema = Arc::new(concat_schemas(outer.schema(), inner_table.schema(), false));
        Ok(Self {
            schema,
            outer,
            inner_table,
            inner_index,
            outer_key_cols,
            current_outer: None,
            current_inner_buffer: Vec::new(),
            inner_cursor: 0,
        })
    }

    /// Re-fill `current_inner_buffer` by probing the index with the
    /// current outer row's key.
    fn refill_inner(&mut self) -> Result<()> {
        self.current_inner_buffer.clear();
        self.inner_cursor = 0;
        let outer_row = match &self.current_outer {
            Some(r) => r,
            None => return Ok(()),
        };
        // Build the probe prefix, coercing each outer key to the indexed
        // column's type (`Int64(5)` outer vs `Int32` indexed column must
        // match, exactly as NestedLoopJoin's predicate would say). A NULL
        // key never matches (SQL equi-join), and a value not exactly
        // representable in the indexed type can't equal any entry — both
        // mean an empty probe result, not an error.
        let mut prefix: Vec<crate::types::Value> = Vec::with_capacity(self.outer_key_cols.len());
        for &i in &self.outer_key_cols {
            if matches!(outer_row[i], crate::types::Value::Null) {
                return Ok(());
            }
            let indexed_col = self.inner_index.def.columns[prefix.len()];
            let ty = &self.inner_table.schema().columns[indexed_col].ty;
            match outer_row[i].coerce_exact(ty) {
                Some(v) => prefix.push(v),
                None => return Ok(()),
            }
        }
        let mut scan =
            crate::execution::IndexScan::new(&*self.inner_table, &self.inner_index, &prefix)?;
        while let Some(row) = scan.next()? {
            // Recheck: secondary indexes are unversioned, so a stale entry
            // can dereference to a visible row whose indexed columns no
            // longer equal the probe key (same exposure as the planner's
            // IndexScan recheck Filter, which INLJ bypasses because the ON
            // predicate is consumed at plan time).
            let matches_probe =
                self.inner_index
                    .def
                    .columns
                    .iter()
                    .zip(&prefix)
                    .all(|(&col, probe)| {
                        row[col].compare_sql(probe) == Some(std::cmp::Ordering::Equal)
                    });
            if matches_probe {
                self.current_inner_buffer.push(row);
            }
        }
        Ok(())
    }
}

impl<E: crate::storage::StorageEngine + 'static, L: crate::layout::DataLayout> Executor
    for IndexNestedLoopJoin<E, L>
{
    fn next(&mut self) -> Result<Option<crate::execution::Tuple>> {
        loop {
            if self.current_outer.is_none() {
                self.current_outer = self.outer.next()?;
                if self.current_outer.is_none() {
                    return Ok(None);
                }
                self.refill_inner()?;
            }
            // Drain the current inner buffer.
            if self.inner_cursor < self.current_inner_buffer.len() {
                let inner_row = &self.current_inner_buffer[self.inner_cursor];
                self.inner_cursor += 1;
                let outer_row = self.current_outer.as_ref().unwrap();
                let mut joined = outer_row.clone();
                joined.extend_from_slice(inner_row);
                return Ok(Some(joined));
            }
            // Inner buffer exhausted for this outer row — advance.
            self.current_outer = None;
        }
    }

    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn explain(&self, indent: usize) -> String {
        let pad = "  ".repeat(indent);
        let mut out = format!(
            "{}IndexNestedLoopJoin(probe via {})\n",
            pad, self.inner_index.def.name
        );
        out.push_str(&self.outer.explain(indent + 1));
        out.push_str(&format!(
            "{}<inner: IndexScan on {}>\n",
            "  ".repeat(indent + 1),
            self.inner_index.def.name
        ));
        out
    }
}

impl<E: crate::storage::StorageEngine + 'static, L: crate::layout::DataLayout> JoinStrategy
    for IndexNestedLoopJoin<E, L>
{
    fn algorithm(&self) -> &'static str {
        "index-nested-loop"
    }
}

// ===========================================================================
// HashJoin (P14.5)
// ===========================================================================

/// One hash key part, compiled: evaluates the key expression on one side's
/// row.
pub type KeyFn = Box<dyn Fn(&Tuple) -> Value + Send>;

/// A hash join's build side: the inner rows by key. A semi or anti join
/// keeps the keys only, each with an empty row list (DB-60). The key is the
/// bytes of `key_bytes::encode_key_part` for each part (DB-92); NULL has none.
pub type HashTable = crate::execution::key_bytes::ByteMap<Vec<crate::execution::Tuple>>;

/// Where a semi or anti join in a recursive step keeps the table it built in
/// one round for the later rounds of the same statement (DB-60).
pub type KeptHashTable = Arc<std::sync::OnceLock<Arc<HashTable>>>;

/// Equi-join via hash table. The `inner` side is fully materialized into
/// a `HashTable` keyed by the bytes of the inner key parts; the
/// `outer` side is then iterated and each outer row probes the table
/// once.
///
/// Cost shape: build is O(|inner|) memory + O(|inner|) CPU; probe is
/// O(|outer|) lookups. Strictly linear in total — beats `NestedLoopJoin`
/// (O(|outer| × |inner|)) past a few hundred rows per side, which is
/// why the cost model (P14.3) ranks `HashJoin` cheaper at scale.
///
/// ## Limitations
///
/// - **Equi-join key required.** The hash key is one or more `outer expr =
///   inner expr` conjuncts (DB-55; the planner proves each pair of key types
///   hashes as `=` compares). Extra ON conjuncts ride the `residual` (H3b);
///   a fully non-equi ON falls back to `NestedLoopJoin`.
/// - **Inner, LEFT OUTER, semi and anti** (`kind`); no RIGHT/FULL. A semi
///   join emits an outer row once when its key is in the table; an anti join
///   emits it when its key is not, a key with a NULL part included (DB-60:
///   `x = NULL` is never true, so `NOT EXISTS` holds).
/// - **NULL-skipping.** A NULL in any key part never matches (standard SQL
///   equi-join semantics). The key bytes put each part in the form whose
///   equality agrees with `join_key_normalized` (`key_bytes`, DB-92).
/// - **In-memory only, no bound on the build side** (as before DB-55).
///   Spill-to-disk for oversized inner sides is Phase 20.
///
/// NOTE (DB-55, when a key expression runs): the nested loop evaluates the
/// ON only on the pairs it reaches, so a failing key expression (a CAST out
/// of range) on a row that matches nothing may never run there. This
/// operator evaluates every key part of every row once — the build side when
/// the first outer row arrives (an empty outer evaluates no build key), each
/// outer row's key only when the build side is not empty — and stops at the
/// first NULL part. Postgres 18 does the same: its hash join on these tables
/// raises `integer out of range` for an outer row whose CAST fails and that
/// matches nothing (its default merge join too, even with an empty inner),
/// and returns 0 rows without error when the inner is empty; only its nested
/// loop gives rows without the error. So an error appears here only where a
/// Postgres hash join gives it too.
///
/// NOTE (DB-60, the same rule for semi and anti joins): the per-row
/// `[NOT] EXISTS` these replace stops at its first matching inner row, so it
/// may never evaluate a failing inner key or inner filter that the build
/// here evaluates on every inner row; Postgres 18's hash semi join raises
/// there too (`invalid input syntax for type integer`). One difference, kept
/// on purpose: with an empty build side an anti join emits every outer row
/// without evaluating its key, as the per-row form did, where Postgres 18's
/// hash anti join still evaluates the key and raises `integer out of range`
/// for a CAST that fails. So the join gives no error that Postgres does not.
pub struct HashJoin {
    schema: Arc<Schema>,
    outer: Box<dyn Executor>,
    /// The build side until the first outer row arrives; `None` once the
    /// hash table is built, or from the start when `kept` holds it.
    inner: Option<Box<dyn Executor>>,
    inner_table: Arc<HashTable>,
    /// A semi or anti join in a recursive step: the statement's table for
    /// this join, built by the first round that has an outer row.
    kept: Option<KeptHashTable>,
    outer_keys: Vec<KeyFn>,
    inner_keys: Vec<KeyFn>,
    kind: JoinKind,
    /// Residual ON predicate (H3b): the compound-ON conjuncts beyond the
    /// hashed equi key (Q13's `o_comment NOT LIKE …`), evaluated per
    /// candidate `(outer, inner)` pair. `None` is a bare equi join.
    residual: Option<JoinPredicate>,
    /// Right-side column count — the width of the NULL pad a `LeftOuter`
    /// probe emits when no candidate survives.
    right_width: usize,
    /// Cached current outer row + probe cursor through matched inner rows.
    current_outer: Option<crate::execution::Tuple>,
    matches_for_current: Vec<crate::execution::Tuple>,
    match_cursor: usize,
    /// Whether the current outer row emitted any surviving pair — drives
    /// the LEFT OUTER pad (emit `outer ++ NULLs` iff this stayed false).
    emitted_current: bool,
    /// The probe key of the current outer row, reused by every row (DB-92).
    key_buffer: Vec<u8>,
}

impl HashJoin {
    /// Inner equi-join on one column of each side: `outer_key_col` /
    /// `inner_key_col` are the column positions within each side's tuple.
    pub fn new(
        outer: Box<dyn Executor>,
        inner: Box<dyn Executor>,
        outer_key_col: usize,
        inner_key_col: usize,
    ) -> Result<Self> {
        let column = |col: usize| -> KeyFn { Box::new(move |row: &Tuple| row[col].clone()) };
        Ok(Self::with_keys(
            outer,
            inner,
            vec![column(outer_key_col)],
            vec![column(inner_key_col)],
            JoinKind::Inner,
            None,
        ))
    }

    /// Equi-join on key parts `outer_keys[i] = inner_keys[i]`, of `kind`,
    /// with an optional `residual` ON checked per candidate pair. Under
    /// LEFT OUTER, an outer row whose candidates all fail the residual — or
    /// which has no candidate at all, including a NULL key part — emits
    /// padded with NULLs. The build side is drained on the first `next()`.
    pub fn with_keys(
        outer: Box<dyn Executor>,
        inner: Box<dyn Executor>,
        outer_keys: Vec<KeyFn>,
        inner_keys: Vec<KeyFn>,
        kind: JoinKind,
        residual: Option<JoinPredicate>,
    ) -> Self {
        assert!(!outer_keys.is_empty(), "a hash join needs a key");
        assert_eq!(outer_keys.len(), inner_keys.len());
        assert!(matches!(kind, JoinKind::Inner | JoinKind::LeftOuter));
        let right_width = inner.schema().columns.len();
        let right_nullable = matches!(kind, JoinKind::LeftOuter);
        let schema = Arc::new(concat_schemas(
            outer.schema(),
            inner.schema(),
            right_nullable,
        ));
        Self {
            schema,
            outer,
            inner: Some(inner),
            inner_table: Arc::default(),
            kept: None,
            outer_keys,
            inner_keys,
            kind,
            residual,
            right_width,
            current_outer: None,
            matches_for_current: Vec::new(),
            match_cursor: 0,
            emitted_current: false,
            key_buffer: Vec::new(),
        }
    }

    /// Semi (`EXISTS`) or anti (`NOT EXISTS`) join on key parts
    /// `outer_keys[i] = inner_keys[i]` (DB-60), emitting outer rows only.
    /// `kept` is the statement's table for this join in a recursive step:
    /// when it holds one, `inner` is `None` (never built) and the table is
    /// probed as it is; otherwise the first `next()` builds from `inner` and
    /// stores the table there for the later rounds.
    pub fn semi_or_anti(
        outer: Box<dyn Executor>,
        inner: Option<Box<dyn Executor>>,
        outer_keys: Vec<KeyFn>,
        inner_keys: Vec<KeyFn>,
        kind: JoinKind,
        kept: Option<KeptHashTable>,
    ) -> Self {
        assert!(!outer_keys.is_empty(), "a hash join needs a key");
        assert_eq!(outer_keys.len(), inner_keys.len());
        assert!(matches!(kind, JoinKind::Semi | JoinKind::Anti));
        let built = kept.as_ref().and_then(|k| k.get()).cloned();
        assert_eq!(
            inner.is_none(),
            built.is_some(),
            "build once, from one side"
        );
        Self {
            schema: Arc::new(outer.schema().clone()),
            outer,
            inner,
            inner_table: built.unwrap_or_default(),
            kept,
            outer_keys,
            inner_keys,
            kind,
            residual: None,
            right_width: 0,
            current_outer: None,
            matches_for_current: Vec::new(),
            match_cursor: 0,
            emitted_current: false,
            key_buffer: Vec::new(),
        }
    }

    /// Drain the build side into the hash table, skipping rows with a NULL
    /// key part (SQL equi-join: NULL never matches). A semi or anti join
    /// keeps the keys only, and hands its table to `kept` if it has one.
    fn build_table(&mut self, mut inner: Box<dyn Executor>) -> Result<()> {
        assert!(self.inner_table.is_empty());
        let keys_only = matches!(self.kind, JoinKind::Semi | JoinKind::Anti);
        let mut table = HashTable::default();
        let mut key = Vec::new();
        while let Some(row) = inner.next()? {
            if join_key(&self.inner_keys, &row, &mut key) {
                // Allocate the key only for a key the table has not seen.
                if !table.contains_key(key.as_slice()) {
                    table.insert(key.clone(), Vec::new());
                }
                if !keys_only {
                    table
                        .get_mut(key.as_slice())
                        .expect("inserted above")
                        .push(row);
                }
            }
        }
        self.inner_table = Arc::new(table);
        if let Some(kept) = &self.kept {
            assert!(keys_only);
            // Two joins of one step with the same inner plan and keys share
            // the slot and may both build in the first round: the tables are
            // equal (same table, same snapshot), so the first one stored is
            // the one both keep.
            self.inner_table = kept.get_or_init(|| self.inner_table.clone()).clone();
        }
        Ok(())
    }
}

/// The hash key of `row`: each part evaluated in order and put in the
/// canonical form whose equality agrees with `Value::compare_sql` (Int32(5)
/// joins Int64(5), 5 joins 5.00) — or the same query returns different rows
/// under HashJoin than under NestedLoopJoin (strategy inequivalence, E11).
/// `false` at the first NULL part: the row matches nothing, and the later
/// parts are not evaluated (as in Postgres). Otherwise `out` holds the key
/// bytes (DB-92); `out` is cleared first, so one buffer serves every row.
fn join_key(keys: &[KeyFn], row: &Tuple, out: &mut Vec<u8>) -> bool {
    out.clear();
    for part in keys {
        if !encode_key_part(&part(row), out) {
            out.clear();
            return false;
        }
    }
    assert!(!out.is_empty(), "a key has a part, and a part has a tag");
    true
}

/// The hash key of the key part values `parts`, read in order: `None` at
/// the first NULL. Since DB-92 only the proof of `key_bytes` uses it: the
/// byte keys must be equal exactly when these keys are.
#[cfg(test)]
pub(crate) fn normalized_key(parts: impl Iterator<Item = Value>) -> Option<Vec<Value>> {
    let mut key = Vec::with_capacity(parts.size_hint().0);
    for value in parts {
        if matches!(value, Value::Null) {
            return None;
        }
        key.push(value.join_key_normalized());
    }
    Some(key)
}

impl Executor for HashJoin {
    fn next(&mut self) -> Result<Option<crate::execution::Tuple>> {
        loop {
            // Emit the next surviving pair for the current outer row. A
            // candidate survives iff the residual ON (if any) holds — the
            // hash key already matched the equi conjuncts.
            if self.current_outer.is_some() {
                while self.match_cursor < self.matches_for_current.len() {
                    let idx = self.match_cursor;
                    self.match_cursor += 1;
                    let passes = match &self.residual {
                        Some(f) => f(
                            self.current_outer.as_ref().unwrap(),
                            &self.matches_for_current[idx],
                        ),
                        None => true,
                    };
                    if passes {
                        self.emitted_current = true;
                        let mut joined = self.current_outer.as_ref().unwrap().clone();
                        joined.extend_from_slice(&self.matches_for_current[idx]);
                        return Ok(Some(joined));
                    }
                }
                // Candidates exhausted. LEFT OUTER (H3b): pad the outer row
                // once when nothing survived, then advance (`take()` clears
                // `current_outer` so the pad fires at most once).
                if matches!(self.kind, JoinKind::LeftOuter) && !self.emitted_current {
                    let mut joined = self.current_outer.take().unwrap();
                    joined.extend(std::iter::repeat_n(Value::Null, self.right_width));
                    return Ok(Some(joined));
                }
                self.current_outer = None;
            }
            // Need a new outer row.
            let row = match self.outer.next()? {
                Some(r) => r,
                None => return Ok(None),
            };
            if let Some(inner) = self.inner.take() {
                self.build_table(inner)?;
            }
            // Semi / anti (DB-60): the row once if its key is in the table
            // (semi) or not (anti); an empty table or a NULL part is "not".
            if matches!(self.kind, JoinKind::Semi | JoinKind::Anti) {
                let found = !self.inner_table.is_empty()
                    && join_key(&self.outer_keys, &row, &mut self.key_buffer)
                    && self.inner_table.contains_key(self.key_buffer.as_slice());
                if found == (self.kind == JoinKind::Semi) {
                    return Ok(Some(row));
                }
                continue;
            }
            // An empty build side matches nothing, so the outer key is not
            // evaluated (see the NOTE on the struct); a NULL key part matches
            // nothing either. A LEFT OUTER row still pads (the empty
            // candidate set flows through the pad path above).
            self.matches_for_current = if self.inner_table.is_empty() {
                Vec::new()
            } else {
                // Probe with the same canonical form the build side used.
                match join_key(&self.outer_keys, &row, &mut self.key_buffer) {
                    true => self
                        .inner_table
                        .get(self.key_buffer.as_slice())
                        .cloned()
                        .unwrap_or_default(),
                    false => Vec::new(),
                }
            };
            self.match_cursor = 0;
            self.emitted_current = false;
            self.current_outer = Some(row);
        }
    }

    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn explain(&self, indent: usize) -> String {
        let pad = "  ".repeat(indent);
        let marker = match self.kind {
            JoinKind::Inner => "",
            JoinKind::LeftOuter => "left_outer, ",
            JoinKind::Semi => "semi, ",
            JoinKind::Anti => "anti, ",
        };
        let mut out = format!(
            "{}HashJoin({}key_parts={}, build_size={})\n",
            pad,
            marker,
            self.outer_keys.len(),
            self.inner_table.len()
        );
        out.push_str(&self.outer.explain(indent + 1));
        out.push_str(&format!(
            "{}<hash-table inner: {} key groups>\n",
            "  ".repeat(indent + 1),
            self.inner_table.len()
        ));
        out
    }
}

impl JoinStrategy for HashJoin {
    fn algorithm(&self) -> &'static str {
        "hash"
    }
}

// ===========================================================================
// MergeJoin (T17-B.1)
// ===========================================================================

/// Merge equi-join over two inputs sorted ascending on their key
/// columns. The *caller* (the memo planner's Sort enforcer, 17-B.2)
/// guarantees the sortedness; this operator exploits it — and debug
/// builds verify it per pulled row, because an unsorted input would
/// silently drop matches (passed keys are discarded for good), which is
/// exactly the corruption the assert-and-crash doctrine exists to catch.
///
/// Algorithm: advance the lesser side via `Value::compare_sql` — the
/// canonical comparator, REQUIRED so `Int32(5)` merges with `Int64(5)`
/// exactly as Hash/NLJ match them (strategy equivalence, E11). On key
/// equality, buffer the full equal-key **run** from the right side and
/// emit its cross product with every left row sharing the key. NULL
/// keys never match (skipped, consistent with Hash/INLJ).
///
/// Both sides stream; memory is bounded by the largest equal-key run on
/// the right (not the input), plus a one-row lookahead. NOTE: the plan
/// (§7.1) allowed eager-materializing the right side if streaming was
/// awkward — it wasn't, so the streaming form landed.
pub struct MergeJoin {
    schema: Arc<Schema>,
    left: Box<dyn Executor>,
    right: Box<dyn Executor>,
    left_key_col: usize,
    right_key_col: usize,

    current_left: Option<Tuple>,
    /// Right rows sharing `run_key`, replayed (from `run_cursor`) for
    /// every left row that equals the key.
    run: Vec<Tuple>,
    run_key: Option<crate::types::Value>,
    run_cursor: usize,
    /// First right row past the current run — un-consumed lookahead.
    right_pending: Option<Tuple>,
    right_exhausted: bool,
    #[cfg(debug_assertions)]
    debug: MergeDebug,
}

/// Debug-build guards for `MergeJoin` (review fix #2): per-side
/// sortedness verification plus pull counters for the no-progress
/// backstop in `next()`. Compiled out of release builds entirely.
#[cfg(debug_assertions)]
#[derive(Default)]
struct MergeDebug {
    last_left_key: Option<crate::types::Value>,
    last_right_key: Option<crate::types::Value>,
    left_pulled: u64,
    right_pulled: u64,
}

#[cfg(debug_assertions)]
impl MergeDebug {
    fn on_left_row(&mut self, key: &crate::types::Value) {
        self.left_pulled += 1;
        Self::assert_ascending(&mut self.last_left_key, key, "left");
    }

    fn on_right_row(&mut self, key: &crate::types::Value) {
        self.right_pulled += 1;
        Self::assert_ascending(&mut self.last_right_key, key, "right");
    }

    /// NULL keys are skipped by the merge, so their sort position is
    /// irrelevant; incomparable keys carry no order to violate.
    fn assert_ascending(
        last: &mut Option<crate::types::Value>,
        key: &crate::types::Value,
        side: &str,
    ) {
        if matches!(key, crate::types::Value::Null) {
            return;
        }
        if let Some(previous) = last {
            if let Some(ordering) = key.compare_sql(previous) {
                assert!(
                    ordering != std::cmp::Ordering::Less,
                    "merge join {side} input is not sorted ascending: {key:?} after {previous:?}"
                );
            }
        }
        *last = Some(key.clone());
    }
}

impl MergeJoin {
    pub fn new(
        left: Box<dyn Executor>,
        right: Box<dyn Executor>,
        left_key_col: usize,
        right_key_col: usize,
    ) -> Result<Self> {
        // Key columns must exist — fail precisely at construction, never
        // per-tuple (E16 discipline, matching Projection::new).
        if left_key_col >= left.schema().columns.len() {
            return Err(crate::common::Error::Internal(format!(
                "merge join left key column {} out of range ({} columns)",
                left_key_col,
                left.schema().columns.len()
            )));
        }
        if right_key_col >= right.schema().columns.len() {
            return Err(crate::common::Error::Internal(format!(
                "merge join right key column {} out of range ({} columns)",
                right_key_col,
                right.schema().columns.len()
            )));
        }
        let schema = Arc::new(concat_schemas(left.schema(), right.schema(), false));
        Ok(Self {
            schema,
            left,
            right,
            left_key_col,
            right_key_col,
            current_left: None,
            run: Vec::new(),
            run_key: None,
            run_cursor: 0,
            right_pending: None,
            right_exhausted: false,
            #[cfg(debug_assertions)]
            debug: MergeDebug::default(),
        })
    }

    /// Advance the right side to `target`'s equal-key run: keys below the
    /// target are dropped for good (the ascending left side can never
    /// need them again); the first key above it parks in `right_pending`.
    /// Leaves `run_key` as `None` when no right key equals the target.
    fn build_run(&mut self, target: &crate::types::Value) -> Result<()> {
        debug_assert!(
            !matches!(target, crate::types::Value::Null),
            "NULL left keys are skipped before run building"
        );
        self.run.clear();
        self.run_key = None;
        self.run_cursor = 0;
        loop {
            let row = match self.right_pending.take() {
                Some(row) => row,
                None => {
                    if self.right_exhausted {
                        return Ok(());
                    }
                    match self.right.next()? {
                        Some(row) => {
                            #[cfg(debug_assertions)]
                            self.debug.on_right_row(&row[self.right_key_col]);
                            row
                        }
                        None => {
                            self.right_exhausted = true;
                            return Ok(());
                        }
                    }
                }
            };
            if matches!(row[self.right_key_col], crate::types::Value::Null) {
                continue; // SQL equi-join: NULL right keys never match.
            }
            // Incomparable key domains (a join the binder let through,
            // e.g. Varchar vs Int) merge as "no match" — drop the right
            // row, mirroring Hash/NLJ, which simply find no pairs.
            let ordering = row[self.right_key_col]
                .compare_sql(target)
                .unwrap_or(std::cmp::Ordering::Less);
            match ordering {
                std::cmp::Ordering::Less => continue,
                std::cmp::Ordering::Greater => {
                    self.right_pending = Some(row);
                    return Ok(());
                }
                std::cmp::Ordering::Equal => {
                    self.run_key = Some(target.clone());
                    self.run.push(row);
                    // Collect the rest of the equal run; the first
                    // non-equal row parks as lookahead.
                    // Bounded: every iteration consumes one right row
                    // or returns.
                    loop {
                        let next_row = match self.right.next()? {
                            Some(row) => {
                                #[cfg(debug_assertions)]
                                self.debug.on_right_row(&row[self.right_key_col]);
                                row
                            }
                            None => {
                                self.right_exhausted = true;
                                return Ok(());
                            }
                        };
                        let equal = next_row[self.right_key_col].compare_sql(target)
                            == Some(std::cmp::Ordering::Equal);
                        if equal {
                            self.run.push(next_row);
                        } else {
                            self.right_pending = Some(next_row);
                            return Ok(());
                        }
                    }
                }
            }
        }
    }
}

impl Executor for MergeJoin {
    fn next(&mut self) -> Result<Option<Tuple>> {
        // Each pass either returns a joined row, consumes a left row, or
        // advances the right side — progress is bounded by |left| + |right|.
        // The explicit-limits backstop below makes that claim mechanical:
        // two consecutive iterations with identical progress state would
        // be a livelock bug and crash debug builds.
        #[cfg(debug_assertions)]
        let mut previous_state = None;
        loop {
            #[cfg(debug_assertions)]
            {
                let state = (
                    self.debug.left_pulled,
                    self.debug.right_pulled,
                    self.run_cursor,
                    self.current_left.is_some(),
                    self.run_key.is_some(),
                );
                assert!(
                    previous_state != Some(state),
                    "merge join made no progress across an iteration"
                );
                previous_state = Some(state);
            }
            if self.current_left.is_none() {
                self.current_left = self.left.next()?;
                self.run_cursor = 0;
                if self.current_left.is_none() {
                    return Ok(None); // left exhausted → join done
                }
                #[cfg(debug_assertions)]
                self.debug
                    .on_left_row(&self.current_left.as_ref().unwrap()[self.left_key_col]);
            }
            let left_row = self.current_left.as_ref().unwrap();
            let left_key = &left_row[self.left_key_col];
            if matches!(left_key, crate::types::Value::Null) {
                // SQL equi-join: NULL left keys never match.
                self.current_left = None;
                continue;
            }

            if let Some(run_key) = &self.run_key {
                match left_key.compare_sql(run_key) {
                    Some(std::cmp::Ordering::Equal) => {
                        if self.run_cursor < self.run.len() {
                            let right_row = &self.run[self.run_cursor];
                            self.run_cursor += 1;
                            debug_assert!(self.run_cursor <= self.run.len());
                            let mut joined = left_row.clone();
                            joined.extend_from_slice(right_row);
                            return Ok(Some(joined));
                        }
                        // Run drained for this left row; the next left
                        // row may share the key and replay the run.
                        self.current_left = None;
                        continue;
                    }
                    Some(std::cmp::Ordering::Less) => {
                        // Left key below the run: the right side is
                        // already past every possible partner.
                        self.current_left = None;
                        continue;
                    }
                    // Greater or incomparable: the run is stale — build
                    // the next one below.
                    _ => {}
                }
            }

            let left_key = left_key.clone();
            self.build_run(&left_key)?;
            if self.run_key.is_none() {
                // No right key equals this left key.
                self.current_left = None;
            }
        }
    }

    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn explain(&self, indent: usize) -> String {
        let pad = "  ".repeat(indent);
        let mut out = format!(
            "{}MergeJoin(left_key={}, right_key={})\n",
            pad, self.left_key_col, self.right_key_col
        );
        out.push_str(&self.left.explain(indent + 1));
        out.push_str(&self.right.explain(indent + 1));
        out
    }
}

impl JoinStrategy for MergeJoin {
    fn algorithm(&self) -> &'static str {
        "merge"
    }
}

/// Build the output schema for a join: outer columns then inner columns,
/// with column names disambiguated by table-name prefix when both sides
/// have a column of the same name. `right_nullable` forces every right
/// column nullable — a LEFT OUTER join can NULL-pad them (H3b, R1) even
/// when the base column is `NOT NULL`.
pub(crate) fn concat_schemas(outer: &Schema, inner: &Schema, right_nullable: bool) -> Schema {
    let mut columns: Vec<ColumnDef> = Vec::with_capacity(outer.columns.len() + inner.columns.len());
    columns.extend_from_slice(&outer.columns);
    for col in &inner.columns {
        let name = if outer.columns.iter().any(|c| c.name == col.name) {
            format!("{}.{}", inner.name, col.name)
        } else {
            col.name.clone()
        };
        columns.push(ColumnDef {
            name,
            ty: col.ty,
            nullable: col.nullable || right_nullable,
            default: col.default.clone(),
        });
    }
    Schema {
        name: format!("{}_join_{}", outer.name, inner.name),
        // Joins yield synthetic tuples — no underlying table. Sentinel id.
        table_id: TableId(0),
        columns,
        // Joined tuples have no PK — primary_key positions would alias
        // ambiguously across sides.
        primary_key: vec![],
    }
}

#[cfg(test)]
mod merge_join_tests {
    use super::*;
    use crate::execution::test_util::VecExecutor;
    use crate::types::{ColumnType, Value};

    fn side_schema(name: &str, key_ty: ColumnType) -> Schema {
        Schema {
            name: name.into(),
            table_id: TableId(0),
            columns: vec![
                ColumnDef {
                    name: format!("{name}_id"),
                    ty: ColumnType::Int32,
                    nullable: false,
                    default: None,
                },
                ColumnDef {
                    name: format!("{name}_key"),
                    ty: key_ty,
                    nullable: true,
                    default: None,
                },
            ],
            primary_key: vec![0],
        }
    }

    fn exec(name: &str, key_ty: ColumnType, rows: Vec<Tuple>) -> Box<dyn Executor> {
        Box::new(VecExecutor::new(side_schema(name, key_ty), rows))
    }

    /// `(id, key)` row with an Int32 key; `None` → SQL NULL.
    fn row32(id: i32, key: Option<i32>) -> Tuple {
        vec![
            Value::Int32(id),
            key.map(Value::Int32).unwrap_or(Value::Null),
        ]
    }

    /// `(id, key)` row with an Int64 key; `None` → SQL NULL.
    fn row64(id: i32, key: Option<i64>) -> Tuple {
        vec![
            Value::Int32(id),
            key.map(Value::Int64).unwrap_or(Value::Null),
        ]
    }

    fn drain(mut join: MergeJoin) -> Vec<Tuple> {
        let mut out = Vec::new();
        while let Some(t) = join.next().unwrap() {
            out.push(t);
        }
        out
    }

    // HOW: duplicate keys on BOTH sides — the buffered right run must be
    // replayed for every equal left row, yielding the full cross product
    // per key group (2×3 for key 1, 1×2 for key 2).
    #[test]
    fn duplicate_key_runs_emit_full_cross_product() {
        let left = exec(
            "l",
            ColumnType::Int32,
            vec![row32(1, Some(1)), row32(2, Some(1)), row32(3, Some(2))],
        );
        let right = exec(
            "r",
            ColumnType::Int32,
            vec![
                row32(10, Some(1)),
                row32(11, Some(1)),
                row32(12, Some(1)),
                row32(13, Some(2)),
                row32(14, Some(2)),
            ],
        );
        let join = MergeJoin::new(left, right, 1, 1).unwrap();
        let rows = drain(join);
        assert_eq!(rows.len(), 2 * 3 + 2);
        // Positive space: every emitted pair actually matches on the key.
        for row in &rows {
            assert_eq!(row[1].compare_sql(&row[3]), Some(std::cmp::Ordering::Equal));
        }
    }

    #[test]
    fn empty_inputs_yield_no_rows() {
        let one = || vec![row32(1, Some(1))];
        let join = MergeJoin::new(
            exec("l", ColumnType::Int32, Vec::new()),
            exec("r", ColumnType::Int32, one()),
            1,
            1,
        )
        .unwrap();
        assert!(drain(join).is_empty(), "empty left");

        let join = MergeJoin::new(
            exec("l", ColumnType::Int32, one()),
            exec("r", ColumnType::Int32, Vec::new()),
            1,
            1,
        )
        .unwrap();
        assert!(drain(join).is_empty(), "empty right");

        let join = MergeJoin::new(
            exec("l", ColumnType::Int32, Vec::new()),
            exec("r", ColumnType::Int32, Vec::new()),
            1,
            1,
        )
        .unwrap();
        assert!(drain(join).is_empty(), "both empty");
    }

    // HOW: NULL keys on both sides, placed first as an ascending Sort
    // would deliver them — SQL equi-join semantics say NULL matches
    // nothing, including another NULL.
    #[test]
    fn null_keys_never_match() {
        let left = exec(
            "l",
            ColumnType::Int32,
            vec![row32(1, None), row32(2, Some(1))],
        );
        let right = exec(
            "r",
            ColumnType::Int32,
            vec![row32(10, None), row32(11, Some(1))],
        );
        let join = MergeJoin::new(left, right, 1, 1).unwrap();
        let rows = drain(join);
        assert_eq!(rows.len(), 1, "only the non-NULL key pair joins");
        assert_eq!(rows[0][0], Value::Int32(2));
        assert_eq!(rows[0][2], Value::Int32(11));
    }

    // HOW: Int64 left keys against Int32 right keys — the canonical
    // comparator must merge Int64(2) with Int32(2) (E11 strategy
    // equivalence), and 5e9 (unrepresentable in i32) must match nothing.
    #[test]
    fn mixed_int32_int64_keys_match_via_compare_sql() {
        let left = exec(
            "l",
            ColumnType::Int64,
            vec![
                row64(1, Some(1)),
                row64(2, Some(2)),
                row64(3, Some(5_000_000_000)),
            ],
        );
        let right = exec(
            "r",
            ColumnType::Int32,
            vec![row32(10, Some(1)), row32(11, Some(2)), row32(12, Some(7))],
        );
        let join = MergeJoin::new(left, right, 1, 1).unwrap();
        let rows = drain(join);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][0], Value::Int32(1));
        assert_eq!(rows[1][0], Value::Int32(2));
    }

    // Review fix #2: sortedness is a hard precondition — violating it
    // silently loses matches, so debug builds must crash instead. The
    // violating key must actually be PULLED, hence the preceding
    // matching keys. The asserts are `MergeDebug` machinery that only
    // exists under debug_assertions, so the tests are gated the same way
    // — in release there is nothing to panic.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "not sorted ascending")]
    fn unsorted_right_input_panics_in_debug() {
        let left = exec("l", ColumnType::Int32, vec![row32(1, Some(5))]);
        let right = exec(
            "r",
            ColumnType::Int32,
            vec![row32(10, Some(5)), row32(11, Some(3))],
        );
        let join = MergeJoin::new(left, right, 1, 1).unwrap();
        drain(join);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "not sorted ascending")]
    fn unsorted_left_input_panics_in_debug() {
        let left = exec(
            "l",
            ColumnType::Int32,
            vec![row32(1, Some(5)), row32(2, Some(3))],
        );
        let right = exec("r", ColumnType::Int32, vec![row32(10, Some(5))]);
        let join = MergeJoin::new(left, right, 1, 1).unwrap();
        drain(join);
    }

    // Negative space: a key column outside the child schema must fail at
    // construction, never per-tuple.
    #[test]
    fn out_of_range_key_column_errors_at_construction() {
        let result = MergeJoin::new(
            exec("l", ColumnType::Int32, Vec::new()),
            exec("r", ColumnType::Int32, Vec::new()),
            9,
            1,
        );
        assert!(result.is_err());
    }
}

#[cfg(test)]
mod semi_anti_tests {
    use super::*;
    use crate::execution::test_util::VecExecutor;
    use crate::types::ColumnType;

    fn exec(rows: &[Option<i32>]) -> Box<dyn Executor> {
        let schema = Schema {
            name: "side".into(),
            table_id: TableId(0),
            columns: vec![ColumnDef {
                name: "k".into(),
                ty: ColumnType::Int32,
                nullable: true,
                default: None,
            }],
            primary_key: vec![],
        };
        let rows = rows
            .iter()
            .map(|k| vec![k.map(Value::Int32).unwrap_or(Value::Null)])
            .collect();
        Box::new(VecExecutor::new(schema, rows))
    }

    fn key() -> Vec<KeyFn> {
        vec![Box::new(|row: &Tuple| row[0].clone())]
    }

    fn drain(mut join: HashJoin) -> Vec<Option<i32>> {
        let mut out = Vec::new();
        while let Some(row) = join.next().unwrap() {
            assert_eq!(row.len(), 1, "outer columns only");
            out.push(match row[0] {
                Value::Int32(k) => Some(k),
                _ => None,
            });
        }
        out
    }

    // Plain per-operator test (DB-60). HOW: outer keys 1, 2, NULL, 1 against
    // an inner with 1 twice and a NULL. Semi emits each matching outer row
    // once (no duplicate from the two inner 1s); anti emits the rest, the
    // NULL-key row included.
    #[test]
    fn semi_emits_matches_once_and_anti_keeps_null_keys() {
        let (outer, inner) = (
            &[Some(1), Some(2), None, Some(1)],
            &[Some(1), None, Some(1)],
        );
        let semi = HashJoin::semi_or_anti(
            exec(outer),
            Some(exec(inner)),
            key(),
            key(),
            JoinKind::Semi,
            None,
        );
        assert_eq!(drain(semi), [Some(1), Some(1)]);
        let anti = HashJoin::semi_or_anti(
            exec(outer),
            Some(exec(inner)),
            key(),
            key(),
            JoinKind::Anti,
            None,
        );
        assert_eq!(drain(anti), [Some(2), None]);
    }

    // Plain per-operator test of the cross-round table (DB-60). HOW: the first
    // join builds into an empty kept slot; a second join over the same slot is
    // made with no inner at all and probes the stored table (the same `Arc`),
    // so a recursive step's later rounds read no inner row.
    #[test]
    fn a_kept_table_is_built_once_and_probed_by_the_next_round() {
        let kept = KeptHashTable::default();
        let first = HashJoin::semi_or_anti(
            exec(&[Some(3)]),
            Some(exec(&[Some(3), Some(4)])),
            key(),
            key(),
            JoinKind::Anti,
            Some(kept.clone()),
        );
        assert_eq!(drain(first), []);
        let built = kept
            .get()
            .expect("the first round stored its table")
            .clone();
        assert_eq!(built.len(), 2);
        let second = HashJoin::semi_or_anti(
            exec(&[Some(4), Some(5)]),
            None,
            key(),
            key(),
            JoinKind::Anti,
            Some(kept.clone()),
        );
        assert_eq!(drain(second), [Some(5)]);
        assert!(Arc::ptr_eq(&built, kept.get().unwrap()));
    }
}
