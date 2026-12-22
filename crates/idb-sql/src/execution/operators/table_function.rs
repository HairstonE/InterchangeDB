//! `TableFunctionScan` - a table function in FROM (DB-45). For each input row
//! (the FROM items to the function's left), the call's arguments are evaluated
//! against that row and each of the call's rows is emitted appended to it. The
//! rows are produced one at a time: a call is never materialized.

use std::sync::Arc;

use crate::catalog::{ColumnDef, Schema, TableId};
use crate::common::{Error, Result};
use crate::execution::operators::compute::ColumnEvaluator;
use crate::execution::{Executor, Tuple};
use crate::sql::ir::logical::TableFunctionCall;
use crate::types::{ColumnType, Value};

/// Most rows one call may produce. Postgres has no such bound; this one keeps a
/// runaway argument (`generate_series(1, 9223372036854775807)`) from running
/// for hours. A call past it fails before its first row.
pub const TABLE_FUNCTION_ROWS_MAX: u64 = 100_000_000;

pub struct TableFunctionScan {
    alias: String,
    child: Box<dyn Executor>,
    call: TableFunctionCall,
    arguments: Vec<ColumnEvaluator>,
    schema: Arc<Schema>,
    /// The input row being expanded and what is left of its call.
    current: Option<(Tuple, Rows)>,
}

/// What is left of one call.
pub(crate) enum Rows {
    Series(Series),
    /// `unnest(ARRAY[...]) WITH ORDINALITY`: the evaluated elements and the
    /// index of the next one to emit.
    Unnest {
        elements: Vec<Value>,
        next: usize,
    },
    /// A VALUES list: the evaluated rows, `width` values each, one after
    /// another, and the index of the next row to emit.
    Values {
        values: Vec<Value>,
        width: usize,
        next: usize,
    },
}

/// What is left of one `generate_series` call: the next value, the last one
/// allowed, the step, and the bounds of the output type.
pub(crate) struct Series {
    next: i128,
    stop: i128,
    step: i128,
    ty: ColumnType,
}

impl TableFunctionScan {
    pub fn new(
        alias: String,
        child: Box<dyn Executor>,
        call: TableFunctionCall,
        columns: Vec<ColumnDef>,
    ) -> Self {
        assert!(
            columns.len() > child.schema().columns.len(),
            "a table function adds at least one column to its input"
        );
        let arguments = call
            .arguments()
            .into_iter()
            .cloned()
            .map(|e| e.compile())
            .collect();
        let schema = Arc::new(Schema {
            name: alias.clone(),
            table_id: TableId(0),
            columns,
            primary_key: Vec::new(),
        });
        Self {
            alias,
            child,
            call,
            arguments,
            schema,
            current: None,
        }
    }

    /// Start the call for `row`; `None` when it has no rows.
    fn start(&self, row: &Tuple) -> Result<Option<Rows>> {
        start_call(&self.call, self.arguments.len(), &|i| {
            self.arguments[i](row)
        })
    }
}

/// Start `call`, whose `argument_count` arguments `argument(i)` evaluates
/// for one input row; `None` when it has no rows. Shared with the batch
/// form (`batch_table_function`). The arguments are evaluated on demand, so a
/// series with a NULL start never evaluates its stop.
pub(crate) fn start_call(
    call: &TableFunctionCall,
    argument_count: usize,
    argument: &dyn Fn(usize) -> Value,
) -> Result<Option<Rows>> {
    let all = || (0..argument_count).map(argument).collect::<Vec<Value>>();
    match call {
        TableFunctionCall::Series { ty, .. } => {
            Ok(start_series(argument_count, argument, *ty)?.map(Rows::Series))
        }
        TableFunctionCall::Unnest { elements, .. } => {
            // The binder caps the ARRAY literal's length, so this is bounded.
            assert_eq!(elements.len(), argument_count);
            let elements = all();
            Ok((!elements.is_empty()).then_some(Rows::Unnest { elements, next: 0 }))
        }
        TableFunctionCall::Values { rows, types } => {
            // The binder caps the list's length, so this is bounded.
            assert!(!rows.is_empty() && !types.is_empty());
            assert_eq!(rows.len() * types.len(), argument_count);
            Ok(Some(Rows::Values {
                values: all(),
                width: types.len(),
                next: 0,
            }))
        }
    }
}

fn start_series(
    argument_count: usize,
    argument: &dyn Fn(usize) -> Value,
    ty: ColumnType,
) -> Result<Option<Series>> {
    let mut values = Vec::with_capacity(3);
    for index in 0..argument_count {
        match argument(index) {
            // Postgres: a NULL argument gives no rows.
            Value::Null => return Ok(None),
            Value::Int32(v) => values.push(i128::from(v)),
            Value::Int64(v) => values.push(i128::from(v)),
            other => {
                return Err(Error::Internal(format!(
                    "generate_series: argument {other:?} is not an integer (the binder types it)"
                )))
            }
        }
    }
    let [start, stop, step] = values[..] else {
        unreachable!("generate_series has three arguments after binding");
    };
    if step == 0 {
        return Err(Error::SqlParse("step size cannot equal zero".into()));
    }
    let count = if (step > 0 && start > stop) || (step < 0 && start < stop) {
        0
    } else {
        (stop - start) / step + 1
    };
    assert!(count >= 0, "the row count of a series is never negative");
    if count as u128 > u128::from(TABLE_FUNCTION_ROWS_MAX) {
        return Err(Error::SqlParse(format!(
            "generate_series: a call of more than {TABLE_FUNCTION_ROWS_MAX} rows is not supported"
        )));
    }
    Ok((count > 0).then_some(Series {
        next: start,
        stop,
        step,
        ty,
    }))
}

impl Rows {
    /// The values the next row appends to the input row, or `None` when the
    /// call is done.
    pub(crate) fn advance(&mut self) -> Option<Vec<Value>> {
        match self {
            Rows::Series(series) => series.advance().map(|v| vec![v]),
            Rows::Unnest { elements, next } => {
                let element = elements.get(*next)?.clone();
                *next += 1;
                // WITH ORDINALITY: the 1-based position, as int8.
                let ordinality = i64::try_from(*next).expect("an ARRAY literal is short");
                Some(vec![element, Value::Int64(ordinality)])
            }
            Rows::Values {
                values,
                width,
                next,
            } => {
                let row = values.get(*next * *width..(*next + 1) * *width)?.to_vec();
                *next += 1;
                Some(row)
            }
        }
    }
}

impl Series {
    /// The next value, or `None` when the series is done. A step past the
    /// output type's range ends the series (it never wraps), as in Postgres.
    fn advance(&mut self) -> Option<Value> {
        let past_stop = |v: i128| {
            if self.step > 0 {
                v > self.stop
            } else {
                v < self.stop
            }
        };
        if past_stop(self.next) {
            return None;
        }
        let value = match self.ty {
            ColumnType::Int32 => Value::Int32(i32::try_from(self.next).ok()?),
            ColumnType::Int64 => Value::Int64(i64::try_from(self.next).ok()?),
            other => unreachable!("generate_series yields Int32 or Int64, not {other:?}"),
        };
        // i128 holds any int8 plus any int8 step, so this cannot overflow; a
        // value past the type's range is caught by `try_from` on the next call.
        self.next += self.step;
        Some(value)
    }
}

impl Executor for TableFunctionScan {
    fn next(&mut self) -> Result<Option<Tuple>> {
        // Bounded: each pass either emits a row or consumes one input row.
        loop {
            if let Some((row, rows)) = &mut self.current {
                if let Some(values) = rows.advance() {
                    let mut out = Vec::with_capacity(row.len() + values.len());
                    out.extend_from_slice(row);
                    out.extend(values);
                    assert_eq!(out.len(), self.schema.columns.len());
                    return Ok(Some(out));
                }
                self.current = None;
            }
            let Some(row) = self.child.next()? else {
                return Ok(None);
            };
            if let Some(rows) = self.start(&row)? {
                self.current = Some((row, rows));
            }
        }
    }

    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn explain(&self, indent: usize) -> String {
        format!(
            "{}TableFunctionScan({})\n{}",
            "  ".repeat(indent),
            self.alias,
            self.child.explain(indent + 1)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::OneRow;
    use crate::sql::ir::expr::Expression;

    fn series(start: i64, stop: i64, step: i64, ty: ColumnType) -> TableFunctionScan {
        let call = TableFunctionCall::Series {
            start: Expression::Literal(Value::Int64(start)),
            stop: Expression::Literal(Value::Int64(stop)),
            step: Expression::Literal(Value::Int64(step)),
            ty,
        };
        let column = ColumnDef {
            name: "g".into(),
            ty,
            nullable: false,
            default: None,
        };
        TableFunctionScan::new("g".into(), Box::new(OneRow::new()), call, vec![column])
    }

    /// Streaming: a call at the cap hands out its first rows without making
    /// the rest. The test pulls three rows of a 100 000 000-row call; built up
    /// front, that would take seconds and gigabytes, so the bound on the
    /// elapsed time is a loose guard, and `current` holds only the counter.
    #[test]
    fn rows_are_made_one_at_a_time() {
        let started = std::time::Instant::now();
        let mut scan = series(1, TABLE_FUNCTION_ROWS_MAX as i64, 1, ColumnType::Int64);
        for expected in 1..=3 {
            assert_eq!(scan.next().unwrap(), Some(vec![Value::Int64(expected)]));
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        let Some((_, Rows::Series(state))) = scan.current.as_ref() else {
            panic!("the series is still open");
        };
        assert_eq!(state.next, 4);
    }

    /// Past the cap the call fails before its first row; at the int4 limit
    /// the series stops instead of wrapping.
    #[test]
    fn cap_and_type_limit() {
        let mut over = series(1, TABLE_FUNCTION_ROWS_MAX as i64 + 1, 1, ColumnType::Int64);
        assert!(over.next().is_err());
        let max = i64::from(i32::MAX);
        let mut edge = series(max - 1, max, 1, ColumnType::Int32);
        assert_eq!(edge.next().unwrap(), Some(vec![Value::Int32(i32::MAX - 1)]));
        assert_eq!(edge.next().unwrap(), Some(vec![Value::Int32(i32::MAX)]));
        assert_eq!(edge.next().unwrap(), None);
    }
}
