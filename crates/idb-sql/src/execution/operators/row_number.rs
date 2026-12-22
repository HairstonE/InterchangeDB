//! `RowNumber` — `row_number() OVER ([PARTITION BY p] ORDER BY o)` (DB-53).
//!
//! The child arrives sorted by the partition columns, then the window's
//! order (the planner puts that ORDER BY on the input SELECT), so numbering
//! is a stream: each row gets the count of rows seen in its partition so
//! far. A partition ends where its columns compare unequal by the grouping
//! comparator (`compare_keys`: NULL equals NULL, numbers by value), the same
//! rule GROUP BY uses.

use std::cmp::Ordering;

use crate::catalog::{ColumnDef, Schema};
use crate::common::Result;
use crate::execution::operators::hash_aggregate::compare_keys;
use crate::execution::{Executor, Tuple};
use crate::types::{ColumnType, Value};

pub struct RowNumber {
    schema: Schema,
    child: Box<dyn Executor>,
    partition: Vec<usize>,
    /// The partition columns of the previous row; `None` before the first.
    previous: Option<Vec<Value>>,
    /// The number the previous row got.
    number: i64,
}

impl RowNumber {
    pub fn new(child: Box<dyn Executor>, partition: Vec<usize>) -> Self {
        let schema = row_number_schema(child.schema(), &partition);
        Self {
            schema,
            child,
            partition,
            previous: None,
            number: 0,
        }
    }
}

/// The input's schema and the `$row_number` column; shared with the batch
/// form (`batch_sort`).
pub(crate) fn row_number_schema(input: &Schema, partition: &[usize]) -> Schema {
    let mut schema = input.clone();
    assert!(
        partition.iter().all(|&c| c < schema.columns.len()),
        "partition columns index the input row"
    );
    schema.columns.push(ColumnDef {
        name: "$row_number".into(),
        ty: ColumnType::Int64,
        nullable: false,
        default: None,
    });
    schema.primary_key = vec![];
    schema
}

impl Executor for RowNumber {
    fn next(&mut self) -> Result<Option<Tuple>> {
        let Some(mut row) = self.child.next()? else {
            return Ok(None);
        };
        let key: Vec<Value> = self.partition.iter().map(|&c| row[c].clone()).collect();
        let same_partition = self
            .previous
            .as_ref()
            .is_some_and(|p| compare_keys(p, &key) == Ordering::Equal);
        self.number = if same_partition { self.number + 1 } else { 1 };
        assert!(self.number >= 1);
        self.previous = Some(key);
        row.push(Value::Int64(self.number));
        Ok(Some(row))
    }

    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn explain(&self, indent: usize) -> String {
        let mut out = format!(
            "{}RowNumber(partition {:?})\n",
            "  ".repeat(indent),
            self.partition
        );
        out.push_str(&self.child.explain(indent + 1));
        out
    }
}
