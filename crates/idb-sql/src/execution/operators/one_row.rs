//! `OneRow` - the source of a `SELECT` with no FROM clause: one tuple with no
//! columns, then end of stream. Filter, Compute, HashAggregate and Limit run
//! above it unchanged, so `SELECT 1 + 1` needs no special executor path.

use crate::catalog::{Schema, TableId};
use crate::common::Result;
use crate::execution::{Executor, Tuple};

pub struct OneRow {
    schema: Schema,
    emitted: bool,
}

impl OneRow {
    pub fn new() -> Self {
        Self {
            schema: Schema {
                name: "one_row".into(),
                table_id: TableId(0),
                columns: Vec::new(),
                primary_key: Vec::new(),
            },
            emitted: false,
        }
    }
}

impl Default for OneRow {
    fn default() -> Self {
        Self::new()
    }
}

impl Executor for OneRow {
    fn next(&mut self) -> Result<Option<Tuple>> {
        if self.emitted {
            return Ok(None);
        }
        self.emitted = true;
        Ok(Some(Vec::new()))
    }

    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn explain(&self, indent: usize) -> String {
        format!("{}OneRow\n", "  ".repeat(indent))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yields_exactly_one_empty_tuple() {
        let mut op = OneRow::new();
        assert_eq!(op.schema().columns.len(), 0);
        assert_eq!(op.next().unwrap(), Some(Vec::new()));
        assert_eq!(op.next().unwrap(), None);
        assert_eq!(op.next().unwrap(), None, "stays exhausted");
    }
}
