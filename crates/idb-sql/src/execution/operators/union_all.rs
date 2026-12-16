//! `UnionAll` — the rows of every child, child after child (DB-53).
//!
//! A stream: nothing is buffered. The children agree on the column count and
//! the kind of each column (the planner converts a branch with a `Compute`); the output
//! schema is the first child's, whose names the union shows.

use crate::catalog::Schema;
use crate::common::{Error, Result};
use crate::execution::{Executor, Tuple};

pub struct UnionAll {
    children: Vec<Box<dyn Executor>>,
    /// The child being read; `children.len()` once all are done.
    current: usize,
}

impl UnionAll {
    pub fn new(children: Vec<Box<dyn Executor>>) -> Result<Self> {
        assert!(children.len() >= 2, "a union has two sides");
        // Types may differ in a length or a precision (only numbers of
        // another kind are converted), never in the column count.
        let width = children[0].schema().columns.len();
        if children.iter().any(|c| c.schema().columns.len() != width) {
            return Err(Error::Internal(
                "UNION ALL inputs of different column counts".into(),
            ));
        }
        Ok(Self {
            children,
            current: 0,
        })
    }
}

impl Executor for UnionAll {
    fn next(&mut self) -> Result<Option<Tuple>> {
        // Bounded: each pass either returns or moves past one child.
        while self.current < self.children.len() {
            if let Some(row) = self.children[self.current].next()? {
                return Ok(Some(row));
            }
            self.current += 1;
        }
        Ok(None)
    }

    fn schema(&self) -> &Schema {
        self.children[0].schema()
    }

    fn explain(&self, indent: usize) -> String {
        let mut out = format!("{}UnionAll\n", "  ".repeat(indent));
        for child in &self.children {
            out.push_str(&child.explain(indent + 1));
        }
        out
    }
}
