//! Test-only utilities for the execution layer.
//!
//! Provides a `VecExecutor` mock that yields tuples from a pre-built Vec.
//! Lets pipeline-operator tests (`Filter`, `Projection`, `Limit`) construct
//! input streams without standing up a `Table` + storage stack.
//! `picked_forms` gives a batch's columns random picked-row forms (DB-91).

use std::collections::HashMap;
use std::sync::Arc;

use crate::catalog::Schema;
use crate::common::Result;
use crate::execution::batch::{column_values, Batch, Column, PICKED_NULL};
use crate::execution::{Executor, Tuple};
use crate::types::Value;

/// Yields tuples from an owned `Vec<Tuple>` in insertion order, then None.
pub struct VecExecutor {
    schema: Arc<Schema>,
    rows: std::vec::IntoIter<Tuple>,
}

impl VecExecutor {
    pub fn new(schema: Schema, rows: Vec<Tuple>) -> Self {
        Self {
            schema: Arc::new(schema),
            rows: rows.into_iter(),
        }
    }
}

impl Executor for VecExecutor {
    fn next(&mut self) -> Result<Option<Tuple>> {
        Ok(self.rows.next())
    }

    fn schema(&self) -> &Schema {
        &self.schema
    }
}

/// A small deterministic generator (xorshift64*), so one proptest seed
/// decides every form `picked_forms` draws, and a failing case replays.
struct Draw(u64);

impl Draw {
    /// A number in `0..bound`; `bound` is not zero.
    fn below(&mut self, bound: usize) -> usize {
        assert!(bound > 0);
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 33) as usize % bound
    }
}

/// `batch` with its columns in random forms of the same values (DB-91):
/// a column as given, or its rows picked from a shuffled base that repeats
/// values, holds rows no pick reads, gives a NULL by the NULL marker, may be
/// a list of `Value` where `Batch::from_rows` would give Arrow, and may be a
/// pick itself (a pick of a pick, composed by `Column::pick`).
///
/// WHY: operators consume every form an upstream operator may give; the
/// contract tests read their batch input through this, so one generator
/// covers every form for every operator.
pub fn picked_forms(batch: Batch, seed: u64) -> Batch {
    let mut draw = Draw(seed | 1);
    let row_count = batch.row_count();
    let columns = batch
        .into_columns()
        .into_iter()
        .map(|column| reform(column, &mut draw, 2))
        .collect();
    Batch::from_columns(columns, row_count)
}

/// `column`'s values in a form `draw` picks; at most `depth` levels of
/// picks are drawn, composed into one.
fn reform(column: Column, draw: &mut Draw, depth: u32) -> Column {
    if depth == 0 || draw.below(4) == 0 {
        return column;
    }
    let values = column_values(column);
    let row_count = values.len();
    // Each row takes a new slot of the base, or the slot of an equal earlier
    // value (exact bytes, so -0.0 and 0.0 stay apart); a NULL may instead
    // be the marker.
    let (mut base, mut rows) = (Vec::new(), Vec::with_capacity(row_count));
    let mut slot_of: HashMap<Vec<u8>, u32> = HashMap::new();
    for value in values {
        if matches!(value, Value::Null) && draw.below(2) == 0 {
            rows.push(PICKED_NULL);
            continue;
        }
        let bytes = bincode::serialize(&value).unwrap();
        match slot_of.get(&bytes) {
            Some(&slot) if draw.below(2) == 0 => rows.push(slot),
            _ => {
                slot_of.insert(bytes, base.len() as u32);
                rows.push(base.len() as u32);
                base.push(value);
            }
        }
    }
    // Rows no pick reads: NULL or a copy, so the base keeps its variants.
    for _ in 0..draw.below(4) {
        let extra = match base.is_empty() || draw.below(2) == 0 {
            true => Value::Null,
            false => base[draw.below(base.len())].clone(),
        };
        base.push(extra);
    }
    // Shuffle the base (Fisher-Yates) and follow each slot to its place.
    let mut place: Vec<u32> = (0..base.len() as u32).collect();
    for i in (1..place.len()).rev() {
        place.swap(i, draw.below(i + 1));
    }
    let mut shuffled = vec![Value::Null; base.len()];
    for (slot, value) in base.into_iter().enumerate() {
        shuffled[place[slot] as usize] = value;
    }
    let rows: Vec<u32> = rows
        .into_iter()
        .map(|row| match row {
            PICKED_NULL => PICKED_NULL,
            row => place[row as usize],
        })
        .collect();
    let base = match draw.below(3) {
        0 => Column::Values(Arc::new(shuffled)),
        1 => reform(Column::from_values(shuffled), draw, depth - 1),
        _ => Column::from_values(shuffled),
    };
    let column = Column::pick(&Arc::new(base), &rows);
    assert_eq!(column.len(), row_count);
    column
}
