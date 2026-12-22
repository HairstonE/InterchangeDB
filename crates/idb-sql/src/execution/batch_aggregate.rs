//! The batch form of the hash aggregate (DB-86, step 5 of
//! `docs/plan-batch-executor.md`). It gives the rows of the row
//! `HashAggregate`: one row per group, groups in canonical key order, or one
//! row with no GROUP BY, also on an empty input.
//!
//! The groups and the states are the row aggregate's: a map from the key
//! bytes (`encode_group_part`: equal exactly when the `Value`s are equal under
//! `Eq`) to one `AggState` per aggregate,
//! made by `AggState::new_for` and finished by `finalize_state`. So grouping,
//! NULL handling, the result types and the group bound (`MAX_GROUP_COUNT`)
//! are the row form's. Each aggregate's argument is evaluated once per batch
//! (`ColumnExpression`), and the states are updated from the typed Arrow
//! arrays where a kernel path exists: COUNT(*), COUNT, and SUM, AVG, MIN and
//! MAX of integers. Every other form goes through the row update
//! (`update_state`) value by value, so no form gives another answer.
//!
//! NOTE (design deviation): the plan asks for typed state for COUNT, SUM,
//! AVG, MIN, MAX and `string_agg`. The state is the row form's `AggState`,
//! whose variants are typed (`SumInt`, `AvgDecimal`, ...); it is not a column
//! of states per aggregate. MIN and MAX of floats and text, SUM and AVG of
//! Decimal values (a `Column::Values` column, owner decision 8) and
//! `string_agg` take the row update: a float or text MIN needs the engine
//! comparator anyway (rule 3), and a `string_agg` entry holds its own
//! `String`, so the row update makes the same one allocation per value.
//!
//! Rule 2: an integer SUM or AVG adds with `checked_sum` in row order within
//! each group, so it fails exactly where the row form does, on the first
//! partial sum that leaves i64, even when a later value would bring the sum
//! back into range.
//!
//! Errors follow the rule of `batch_operators` (decision 123): a batch run
//! that ends in an error runs again under `Volcano`.

use arrow_array::{Array, Int32Array, Int64Array, NullArray};

use crate::catalog::Schema;
use crate::common::Result;
use crate::execution::batch::{column_values, Batch, BatchOperator, Column, BATCH_ROW_COUNT_MAX};
use crate::execution::kernel::{ColumnExpression, RowsOnce};
use crate::execution::key_bytes::{ByteMap, KeyMode, KeySource};
use crate::execution::operators::hash_aggregate::{
    aggregate_schema, check_group_limit, checked_sum, compare_keys, compare_values, finalize_state,
    update_state, AggState, MAX_GROUP_COUNT,
};
use crate::execution::{AggregateFn, Tuple};
use crate::types::Value;

/// The batch form of `HashAggregate`.
pub struct BatchHashAggregate {
    schema: Schema,
    input: Box<dyn BatchOperator>,
    group_by: Vec<usize>,
    aggregates: Vec<AggregateFn>,
    /// Each aggregate's argument (`None` for `COUNT(*)`) and its extra
    /// expressions (`string_agg`'s delimiter and ORDER BY keys), as `AggArgs`.
    arguments: Vec<Option<ColumnExpression>>,
    extra: Vec<Vec<ColumnExpression>>,
    /// `None` until the first call computes; then the output rows left.
    output: Option<std::vec::IntoIter<Tuple>>,
    /// Most distinct groups held; `MAX_GROUP_COUNT` unless a test lowers it.
    pub(crate) group_limit: usize,
}

/// The groups seen so far: each key's index, and the keys and states by
/// index, in the order the groups first appeared.
#[derive(Default)]
struct Groups {
    index: ByteMap<usize>,
    keys: Vec<Vec<Value>>,
    states: Vec<Vec<AggState>>,
}

impl BatchHashAggregate {
    pub fn new(
        input: Box<dyn BatchOperator>,
        group_by: Vec<usize>,
        aggregates: Vec<AggregateFn>,
    ) -> Result<Self> {
        let schema = aggregate_schema(input.schema(), &group_by, &aggregates)?;
        // The row form compiles the arguments with no subquery (`AggArgs`).
        let compile =
            |e: &crate::sql::ir::expr::Expression| ColumnExpression::new(e.clone(), &[], &[]);
        let arguments = aggregates.iter().map(|a| a.arg().map(compile)).collect();
        let extra = aggregates
            .iter()
            .map(|a| a.extra_args().into_iter().map(compile).collect())
            .collect();
        Ok(Self {
            schema,
            input,
            group_by,
            aggregates,
            arguments,
            extra,
            output: None,
            group_limit: MAX_GROUP_COUNT,
        })
    }

    fn new_states(&self) -> Result<Vec<AggState>> {
        let input_schema = self.input.schema();
        // A loop, not `collect` through `Result`, which has no size hint.
        let mut states = Vec::with_capacity(self.aggregates.len());
        for aggregate in &self.aggregates {
            states.push(AggState::new_for(aggregate, input_schema)?);
        }
        Ok(states)
    }

    /// The group of each row of `batch`, made in row order; a new group past
    /// the limit fails as in `HashAggregate::compute_grouped`.
    fn group_ids(&self, batch: &Batch, groups: &mut Groups) -> Result<Vec<usize>> {
        // Arrow key columns are read as arrays, with no `Value` per row.
        let columns: Vec<KeySource> = self
            .group_by
            .iter()
            .map(|&c| KeySource::new(&batch.columns()[c]))
            .collect();
        assert!(columns.iter().all(|c| c.len() == batch.row_count()));
        let encoders: Vec<_> = columns
            .iter()
            .map(|column| column.encoder(KeyMode::Group))
            .collect();
        let mut ids = Vec::with_capacity(batch.row_count());
        // One buffer for every row's key; a key is copied only for a new group.
        let mut key_bytes = Vec::new();
        for row in 0..batch.row_count() {
            key_bytes.clear();
            for encode in &encoders {
                encode(row, &mut key_bytes);
            }
            let id = match groups.index.get(key_bytes.as_slice()) {
                Some(&id) => id,
                None => {
                    check_group_limit(groups.keys.len(), self.group_limit)?;
                    groups.states.push(self.new_states()?);
                    // The first-seen values are the output's key columns.
                    // Room for the aggregates the output row appends.
                    let mut key = Vec::with_capacity(columns.len() + self.aggregates.len());
                    key.extend(columns.iter().map(|column| column.value(row)));
                    groups.keys.push(key);
                    groups
                        .index
                        .insert(key_bytes.clone(), groups.keys.len() - 1);
                    groups.keys.len() - 1
                }
            };
            ids.push(id);
        }
        assert_eq!(groups.index.len(), groups.keys.len());
        Ok(ids)
    }

    /// Drain the input into the groups and finish them: the output rows.
    fn compute(&mut self) -> Result<Vec<Tuple>> {
        let grouped = !self.group_by.is_empty();
        let mut groups = Groups::default();
        if !grouped {
            // One group even on an empty input, made first as in
            // `HashAggregate::compute_ungrouped`.
            groups.keys.push(Vec::with_capacity(self.aggregates.len()));
            groups.states.push(self.new_states()?);
        }
        while let Some(batch) = self.input.next_batch()? {
            let ids = if grouped {
                self.group_ids(&batch, &mut groups)?
            } else {
                vec![0; batch.row_count()]
            };
            let rows = RowsOnce::new();
            for (k, agg) in self.aggregates.iter().enumerate() {
                let argument = self.arguments[k]
                    .as_ref()
                    .map(|e| e.evaluate_with(&batch, &rows));
                let extra: Vec<Column> = self.extra[k]
                    .iter()
                    .map(|e| e.evaluate_with(&batch, &rows))
                    .collect();
                update_column(agg, k, &mut groups.states, &ids, argument, extra)?;
            }
        }
        // Canonical key order. Keys that compare equal but are not equal
        // (Int32(5) and Int64(5)) keep the order they first appeared in.
        // NOTE: the row form emits such ties in its `HashMap`'s order, which
        // is random per run, so no model can promise one order there.
        let mut order: Vec<usize> = (0..groups.keys.len()).collect();
        order.sort_by(|&a, &b| compare_keys(&groups.keys[a], &groups.keys[b]));
        let mut states: Vec<Option<Vec<AggState>>> = groups.states.into_iter().map(Some).collect();
        let mut output = Vec::with_capacity(order.len());
        for id in order {
            let mut row = std::mem::take(&mut groups.keys[id]);
            let group = states[id].take().expect("each group is finished once");
            for (agg, state) in self.aggregates.iter().zip(group) {
                row.push(finalize_state(agg, state)?);
            }
            assert_eq!(row.len(), self.schema.columns.len());
            output.push(row);
        }
        Ok(output)
    }
}

/// The integer arrays an integer state reads without a `Value` per row.
enum Integers<'a> {
    I32(&'a Int32Array),
    I64(&'a Int64Array),
}

impl Integers<'_> {
    fn of(column: &Column) -> Option<Integers<'_>> {
        let Column::Arrow(array) = column else {
            return None;
        };
        let any = array.as_any();
        any.downcast_ref::<Int32Array>()
            .map(Integers::I32)
            .or_else(|| any.downcast_ref::<Int64Array>().map(Integers::I64))
    }

    /// Row `i`'s value, `None` for NULL.
    fn get(&self, i: usize) -> Option<i64> {
        match self {
            Integers::I32(a) => a.is_valid(i).then(|| i64::from(a.value(i))),
            Integers::I64(a) => a.is_valid(i).then(|| a.value(i)),
        }
    }

    /// The `Value` of row `i`'s non-NULL value `v`, of the array's variant.
    fn value(&self, v: i64) -> Value {
        match self {
            Integers::I32(_) => Value::Int32(v as i32),
            Integers::I64(_) => Value::Int64(v),
        }
    }
}

/// Fold one batch's values of aggregate `k` into the states of the groups
/// `ids`, row by row in row order. `argument` is `None` only for COUNT(*).
fn update_column(
    agg: &AggregateFn,
    k: usize,
    states: &mut [Vec<AggState>],
    ids: &[usize],
    argument: Option<Column>,
    extra: Vec<Column>,
) -> Result<()> {
    let Some(argument) = argument else {
        assert!(matches!(agg, AggregateFn::CountStar));
        for &g in ids {
            let AggState::Count(count) = &mut states[g][k] else {
                unreachable!("COUNT(*) counts")
            };
            *count += 1;
        }
        return Ok(());
    };
    assert_eq!(argument.len(), ids.len());
    match (agg, &argument) {
        // An all-NULL column adds nothing to these (`update_state`).
        (
            AggregateFn::Count(_)
            | AggregateFn::Sum(_)
            | AggregateFn::Avg(_)
            | AggregateFn::Min(_)
            | AggregateFn::Max(_),
            Column::Arrow(array),
        ) if array.as_any().is::<NullArray>() => return Ok(()),
        // An Arrow array other than `NullArray` has its NULLs in its mask.
        (AggregateFn::Count(_), Column::Arrow(array)) => {
            for (i, &g) in ids.iter().enumerate() {
                let AggState::Count(count) = &mut states[g][k] else {
                    unreachable!("COUNT counts")
                };
                *count += u64::from(array.is_valid(i));
            }
            return Ok(());
        }
        _ => {}
    }
    let integer_form = matches!(
        agg,
        AggregateFn::Sum(_) | AggregateFn::Avg(_) | AggregateFn::Min(_) | AggregateFn::Max(_)
    );
    match Integers::of(&argument).filter(|_| integer_form && extra.is_empty()) {
        Some(integers) => {
            for (i, &g) in ids.iter().enumerate() {
                if let Some(v) = integers.get(i) {
                    update_integer(agg, &mut states[g][k], &integers, v)?;
                }
            }
        }
        None => {
            // The row update, value by value.
            let values = column_values(argument);
            let mut extra: Vec<std::vec::IntoIter<Value>> = extra
                .into_iter()
                .map(|column| column_values(column).into_iter())
                .collect();
            for (value, &g) in values.into_iter().zip(ids) {
                let row_extra = extra
                    .iter_mut()
                    .map(|column| column.next().expect("an extra column has every row"))
                    .collect();
                update_state(agg, &mut states[g][k], Some(value), row_extra)?;
            }
        }
    }
    Ok(())
}

/// `update_state` for a non-NULL integer `v` of `integers`, with no `Value`
/// where the state is the one the argument's type gives.
fn update_integer(
    agg: &AggregateFn,
    state: &mut AggState,
    integers: &Integers,
    v: i64,
) -> Result<()> {
    match (agg, state) {
        (AggregateFn::Sum(_), AggState::SumInt(sum)) => {
            *sum = Some(checked_sum(sum.unwrap_or(0), v, "SUM")?);
        }
        (AggregateFn::Avg(_), AggState::AvgInt { sum, count }) => {
            *sum = Some(checked_sum(sum.unwrap_or(0), v, "AVG")?);
            *count += 1;
        }
        (AggregateFn::Min(_) | AggregateFn::Max(_), AggState::MinMaxValue(kept)) => {
            let value = integers.value(v);
            // As `update_state`: a tie keeps the value first seen. Integers
            // of either width compare by value, as `compare_values` does.
            let ord = match kept.as_ref() {
                None => None,
                Some(Value::Int32(x)) => Some(i64::from(*x).cmp(&v)),
                Some(Value::Int64(x)) => Some(x.cmp(&v)),
                Some(other) => Some(compare_values(other, &value)),
            };
            let take = match ord {
                None => true,
                Some(ord) if matches!(agg, AggregateFn::Min(_)) => ord.is_gt(),
                Some(ord) => ord.is_lt(),
            };
            if take {
                *kept = Some(value);
            }
        }
        // Another state for an integer: the row update gives its answer.
        (agg, state) => update_state(agg, state, Some(integers.value(v)), Vec::new())?,
    }
    Ok(())
}

impl BatchOperator for BatchHashAggregate {
    fn next_batch(&mut self) -> Result<Option<Batch>> {
        if self.output.is_none() {
            self.output = Some(self.compute()?.into_iter());
        }
        let output = self.output.as_mut().expect("computed above");
        let rows: Vec<Tuple> = output.by_ref().take(BATCH_ROW_COUNT_MAX).collect();
        if rows.is_empty() {
            return Ok(None);
        }
        Ok(Some(Batch::from_rows(&rows)))
    }

    fn schema(&self) -> &Schema {
        &self.schema
    }
}

#[cfg(test)]
mod tests;
