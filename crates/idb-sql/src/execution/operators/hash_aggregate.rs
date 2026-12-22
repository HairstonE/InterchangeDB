//! `HashAggregate` — aggregation operator, whole-table or GROUP BY.
//!
//! Computes a fixed list of aggregates (`COUNT`, `SUM`, `MIN`, `MAX`,
//! `AVG`, `string_agg`, `bool_and`, `bool_or`) over the child's full output. With `group_by` empty it emits
//! exactly one row of aggregate results (even on empty input — SQL's
//! whole-table rule). With `group_by` columns it buckets rows by key in
//! a map from the bytes of the key (`key_bytes::encode_group_part`) to one
//! `Vec<AggState>` and emits one row per group —
//! key values first, then aggregates — and zero rows on empty input.
//! The key bytes are equal exactly when the `Value`s are equal under `Eq`
//! (`Null == Null`), so SQL's "NULLs form one group" rule holds.
//!
//! Groups are emitted in canonical key order (NULL first, then
//! `Value::compare_sql` — the same ordering Sort uses): SQL promises no
//! order, but deterministic emission keeps planner-parity and
//! exec-model-equivalence suites byte-comparable without sprinkling
//! ORDER BY everywhere.
//!
//! ## NULL semantics
//!
//! SQL aggregate semantics: aggregates skip NULL inputs except for
//! `COUNT(*)`, which counts every row including all-NULL rows.
//! `COUNT(col)` counts only non-NULL values. `MIN`/`MAX` ignore NULL.
//! `SUM`/`AVG` of an all-NULL or empty input is NULL (with the usual
//! exception that `COUNT` of an empty input is 0).
//!
//! ## Pull/finalize shape
//!
//! Eager-collect on first `next()`: drain the child, fold per-row into
//! accumulators, finalize to output rows, then drain that buffer across
//! subsequent `next()` calls.

use std::collections::HashSet;
use std::sync::Arc;

use crate::catalog::{Schema, TableId};
use crate::common::{Error, Result};
use crate::execution::key_bytes::{encode_group_part, ByteMap};
use crate::execution::{Executor, Tuple};
use crate::sql::ir::expr::Expression;
use crate::sql::ir::function::STRING_CHARS_MAX;
use crate::sql::ir::logical::{AggregateSpec, OrderDir};
use crate::types::decimal::align_scales;
use crate::types::{ColumnType, Decimal, Value};

/// A per-row argument evaluator, compiled once from an aggregate's
/// argument `Expression`. `COUNT(*)` has none.
pub(crate) type ArgEvaluator = Box<dyn Fn(&Tuple) -> Value + Send>;

/// The compiled per-row evaluators of a list of aggregates, parallel to it:
/// each aggregate's argument (`None` for `COUNT(*)`) and its extra
/// expressions (`string_agg`'s delimiter and ORDER BY keys). Compiled once at
/// construction so the hot loop just calls closures.
pub(crate) struct AggArgs {
    main: Vec<Option<ArgEvaluator>>,
    extra: Vec<Vec<ArgEvaluator>>,
}

impl AggArgs {
    pub(crate) fn new(aggregates: &[AggregateFn]) -> Self {
        Self {
            main: aggregates
                .iter()
                .map(|a| a.arg().cloned().map(Expression::compile))
                .collect(),
            extra: aggregates
                .iter()
                .map(|a| {
                    a.extra_args()
                        .into_iter()
                        .map(|e| Expression::compile(e.clone()))
                        .collect()
                })
                .collect(),
        }
    }

    /// Fold one input row into every aggregate's state.
    pub(crate) fn fold(
        &self,
        aggregates: &[AggregateFn],
        states: &mut [AggState],
        row: &Tuple,
    ) -> Result<()> {
        for (k, (agg, state)) in aggregates.iter().zip(states.iter_mut()).enumerate() {
            let value = self.main[k].as_ref().map(|f| f(row));
            let extra: Vec<Value> = self.extra[k].iter().map(|f| f(row)).collect();
            update_state(agg, state, value, extra)?;
        }
        Ok(())
    }
}

/// A single aggregate function applied to an argument expression (or the
/// entire row, for `COUNT(*)`). H2a: the argument is any `Expression`,
/// evaluated per row by a compiled closure — `SUM(price * (1 - disc))`.
#[derive(Debug, Clone)]
pub enum AggregateFn {
    /// `COUNT(*)` — counts every input row.
    CountStar,
    /// `COUNT(expr)` — counts non-NULL evaluated values.
    Count(Expression),
    /// `COUNT(DISTINCT expr)` — counts unique non-NULL values. Tracks a
    /// `HashSet<Value>` per evaluated value; finalizes to the set size.
    /// TPC-C StockLevel needs this for its `s_i_id` count.
    CountDistinct(Expression),
    /// `SUM(expr)` — running sum; NULL on empty / all-NULL input.
    Sum(Expression),
    /// `MIN(expr)` — smallest non-NULL value.
    Min(Expression),
    /// `MAX(expr)` — largest non-NULL value.
    Max(Expression),
    /// `AVG(expr)` — sum / count of non-NULL values. NULL on empty input.
    Avg(Expression),
    /// `string_agg(arg, delimiter [ORDER BY keys])` — text values joined by
    /// their row's delimiter. NULL values are skipped; empty group is NULL.
    StringAgg {
        arg: Expression,
        delimiter: Expression,
        order_by: Vec<(Expression, OrderDir)>,
    },
    /// `bool_and(expr)` — true when every non-NULL value is true.
    BoolAnd(Expression),
    /// `bool_or(expr)` — true when any non-NULL value is true.
    BoolOr(Expression),
}

impl AggregateFn {
    /// The argument expression, or `None` for `COUNT(*)`.
    pub(crate) fn arg(&self) -> Option<&Expression> {
        match self {
            AggregateFn::CountStar => None,
            AggregateFn::Count(e)
            | AggregateFn::CountDistinct(e)
            | AggregateFn::Sum(e)
            | AggregateFn::Min(e)
            | AggregateFn::Max(e)
            | AggregateFn::Avg(e)
            | AggregateFn::BoolAnd(e)
            | AggregateFn::BoolOr(e)
            | AggregateFn::StringAgg { arg: e, .. } => Some(e),
        }
    }

    /// The expressions evaluated per row besides `arg`: for `string_agg`
    /// the delimiter, then the ORDER BY keys; none for the others.
    pub(crate) fn extra_args(&self) -> Vec<&Expression> {
        match self {
            AggregateFn::StringAgg {
                delimiter,
                order_by,
                ..
            } => std::iter::once(delimiter)
                .chain(order_by.iter().map(|(key, _)| key))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Short name for error messages ("SUM: cannot infer argument type").
    fn label(&self) -> &'static str {
        match self {
            AggregateFn::CountStar => "COUNT(*)",
            AggregateFn::Count(_) => "COUNT",
            AggregateFn::CountDistinct(_) => "COUNT(DISTINCT)",
            AggregateFn::Sum(_) => "SUM",
            AggregateFn::Min(_) => "MIN",
            AggregateFn::Max(_) => "MAX",
            AggregateFn::Avg(_) => "AVG",
            AggregateFn::StringAgg { .. } => "string_agg",
            AggregateFn::BoolAnd(_) => "bool_and",
            AggregateFn::BoolOr(_) => "bool_or",
        }
    }
}

/// The static type an aggregate's argument produces over `input_schema`,
/// or `None` for `COUNT(*)`. Errors loudly when an argument expression's
/// type can't be inferred (mirrors `eval_binary_op`) — the accumulator
/// and output type are picked from this and MUST match the runtime values.
fn infer_arg_type(agg: &AggregateFn, input_schema: &Schema) -> Result<Option<ColumnType>> {
    match agg.arg() {
        None => Ok(None),
        Some(expr) => expr
            .column_type(&input_schema.column_types())
            .map(Some)
            .ok_or_else(|| Error::SqlParse(format!("{}: cannot infer argument type", agg.label()))),
    }
}

/// The `AggregateSpec` (IR) equivalent of this executor aggregate — the
/// inverse of `translate_aggregate_spec`. Lets the schema builder delegate
/// output typing/naming to the single-source IR rules
/// (`AggregateSpec::output_type` / `output_name`).
fn spec_of(agg: &AggregateFn) -> AggregateSpec {
    match agg {
        AggregateFn::CountStar => AggregateSpec::CountStar,
        AggregateFn::Count(e) => AggregateSpec::Count {
            arg: e.clone(),
            distinct: false,
        },
        AggregateFn::CountDistinct(e) => AggregateSpec::Count {
            arg: e.clone(),
            distinct: true,
        },
        AggregateFn::Sum(e) => AggregateSpec::Sum(e.clone()),
        AggregateFn::Min(e) => AggregateSpec::Min(e.clone()),
        AggregateFn::Max(e) => AggregateSpec::Max(e.clone()),
        AggregateFn::Avg(e) => AggregateSpec::Avg(e.clone()),
        AggregateFn::BoolAnd(e) => AggregateSpec::BoolAnd(e.clone()),
        AggregateFn::BoolOr(e) => AggregateSpec::BoolOr(e.clone()),
        AggregateFn::StringAgg {
            arg,
            delimiter,
            order_by,
        } => AggregateSpec::StringAgg {
            arg: arg.clone(),
            delimiter: delimiter.clone(),
            order_by: order_by.clone(),
        },
    }
}

/// Per-aggregate accumulator state.
pub(crate) enum AggState {
    /// `COUNT(*)` and `COUNT(col)`.
    Count(u64),
    /// `COUNT(DISTINCT col)` — tracks seen non-NULL values.
    DistinctSet(HashSet<Value>),
    /// `SUM`. None until the first non-NULL value. Numeric variant kept
    /// in lock-step with the argument's inferred type.
    SumInt(Option<i64>),
    SumDecimal(Option<Decimal>),
    /// `MIN` / `MAX`. None until the first non-NULL value.
    MinMaxValue(Option<Value>),
    /// `AVG` tracks both running sum and non-NULL count. Integer-sourced
    /// AVG uses `SumInt`; Decimal-sourced AVG uses `SumDecimal`.
    AvgInt {
        sum: Option<i64>,
        count: u64,
    },
    AvgDecimal {
        sum: Option<Decimal>,
        count: u64,
    },
    /// `bool_and` / `bool_or`. None until the first non-NULL value.
    Bool(Option<bool>),
    /// `string_agg`: the values of the group, joined when it is finished.
    StringAgg(StringAggState),
}

/// One `string_agg` input: its ORDER BY key values, the delimiter that goes
/// before it, and the text.
struct StringAggEntry {
    keys: Vec<Value>,
    delimiter: String,
    text: String,
}

/// The values of one `string_agg` group. Memory is the group's values: with
/// ORDER BY they must all be held until the group is finished, and without it
/// they are held too, so one code path serves both. Bounded: the characters
/// held (texts, plus the delimiters of all entries but the first) and the
/// number of entries are each capped at `STRING_CHARS_MAX`, so one group
/// holds at most about a VARCHAR of text however many rows feed it.
#[derive(Default)]
pub(crate) struct StringAggState {
    entries: Vec<StringAggEntry>,
    chars: usize,
}

fn string_agg_too_long() -> Error {
    Error::SqlParse(format!(
        "function string_agg: result is longer than {STRING_CHARS_MAX} characters"
    ))
}

impl StringAggState {
    fn push(&mut self, entry: StringAggEntry) -> Result<()> {
        // The first entry's delimiter is never printed, so it is not counted.
        let delimiter_chars = if self.entries.is_empty() {
            0
        } else {
            entry.delimiter.chars().count()
        };
        self.chars += entry.text.chars().count() + delimiter_chars;
        if self.chars > STRING_CHARS_MAX || self.entries.len() >= STRING_CHARS_MAX {
            return Err(string_agg_too_long());
        }
        self.entries.push(entry);
        Ok(())
    }

    /// Sort by the ORDER BY keys, join, and check the exact length. Ties on
    /// every key fall back to the text, then the delimiter, so equal inputs give equal output
    /// whatever order the planner delivered the rows in.
    fn finish(mut self, order_by: &[(Expression, OrderDir)]) -> Result<Value> {
        if self.entries.is_empty() {
            return Ok(Value::Null);
        }
        if !order_by.is_empty() {
            self.entries.sort_by(|a, b| {
                for (i, (_, dir)) in order_by.iter().enumerate() {
                    let ord = compare_keys_nulls_largest(&a.keys[i], &b.keys[i]);
                    let ord = if *dir == OrderDir::Desc {
                        ord.reverse()
                    } else {
                        ord
                    };
                    if ord != std::cmp::Ordering::Equal {
                        return ord;
                    }
                }
                a.text
                    .cmp(&b.text)
                    .then_with(|| a.delimiter.cmp(&b.delimiter))
            });
        }
        let mut out = String::new();
        for (i, entry) in self.entries.iter().enumerate() {
            if i > 0 {
                out.push_str(&entry.delimiter);
            }
            out.push_str(&entry.text);
        }
        if out.len() > STRING_CHARS_MAX && out.chars().count() > STRING_CHARS_MAX {
            return Err(string_agg_too_long());
        }
        Ok(Value::Varchar(out))
    }
}

/// Postgres' ORDER BY default: NULL sorts after every value ascending (so a
/// DESC key puts NULL first).
fn compare_keys_nulls_largest(a: &Value, b: &Value) -> std::cmp::Ordering {
    match (matches!(a, Value::Null), matches!(b, Value::Null)) {
        (true, true) => std::cmp::Ordering::Equal,
        (true, false) => std::cmp::Ordering::Greater,
        (false, true) => std::cmp::Ordering::Less,
        (false, false) => a.compare_sql(b).unwrap_or(std::cmp::Ordering::Equal),
    }
}

impl AggState {
    pub(crate) fn new_for(agg: &AggregateFn, input_schema: &Schema) -> Result<Self> {
        match agg {
            AggregateFn::CountStar | AggregateFn::Count(_) => Ok(AggState::Count(0)),
            AggregateFn::CountDistinct(_) => Ok(AggState::DistinctSet(HashSet::new())),
            AggregateFn::Min(_) | AggregateFn::Max(_) => Ok(AggState::MinMaxValue(None)),
            AggregateFn::BoolAnd(_) | AggregateFn::BoolOr(_) => Ok(AggState::Bool(None)),
            AggregateFn::StringAgg { .. } => Ok(AggState::StringAgg(StringAggState::default())),
            // The numeric accumulator must match the argument's inferred
            // type, not a bare column type — the argument may be arithmetic.
            AggregateFn::Sum(_) => {
                match infer_arg_type(agg, input_schema)?.expect("Sum has an arg") {
                    ColumnType::Int32 | ColumnType::Int64 => Ok(AggState::SumInt(None)),
                    ColumnType::Decimal { .. } | ColumnType::Numeric => {
                        Ok(AggState::SumDecimal(None))
                    }
                    other => Err(Error::SqlParse(format!(
                        "SUM of non-numeric type {:?} not supported",
                        other
                    ))),
                }
            }
            AggregateFn::Avg(_) => {
                match infer_arg_type(agg, input_schema)?.expect("Avg has an arg") {
                    ColumnType::Int32 | ColumnType::Int64 => Ok(AggState::AvgInt {
                        sum: None,
                        count: 0,
                    }),
                    ColumnType::Decimal { .. } => Ok(AggState::AvgDecimal {
                        sum: None,
                        count: 0,
                    }),
                    other => Err(Error::SqlParse(format!(
                        "AVG of non-numeric type {:?} not supported",
                        other
                    ))),
                }
            }
        }
    }
}

/// Explicit bound on distinct groups (limit on everything): 2^20 groups
/// ≈ TPC-H SF1's largest GROUP BY with two orders of magnitude of head
/// room. Exceeding it is a workload we never promised to handle — the query
/// fails with `Error::GroupLimit` rather than growing without bound. Revisit
/// trigger recorded in docs/plan-tpch.md (sort-based grouping is the standard
/// fallback).
pub(crate) const MAX_GROUP_COUNT: usize = 1 << 20;

/// The error for a new group when `group_count` groups already exist.
pub(crate) fn check_group_limit(group_count: usize, group_limit: usize) -> Result<()> {
    if group_count >= group_limit {
        return Err(Error::GroupLimit { limit: group_limit });
    }
    Ok(())
}

pub struct HashAggregate {
    schema: Arc<Schema>,
    child: Box<dyn Executor>,
    group_by: Vec<usize>,
    aggregates: Vec<AggregateFn>,
    args: AggArgs,
    /// `None` until first `next()` computes; then the buffered output rows.
    output: Option<std::vec::IntoIter<Tuple>>,
    /// Most distinct groups held; `MAX_GROUP_COUNT` unless a test lowers it.
    group_limit: usize,
}

impl HashAggregate {
    pub fn new(
        child: Box<dyn Executor>,
        group_by: Vec<usize>,
        aggregates: Vec<AggregateFn>,
    ) -> Result<Self> {
        let schema = Arc::new(aggregate_schema(child.schema(), &group_by, &aggregates)?);
        let args = AggArgs::new(&aggregates);
        Ok(Self {
            schema,
            child,
            group_by,
            aggregates,
            args,
            output: None,
            group_limit: MAX_GROUP_COUNT,
        })
    }

    /// Test seam: lower the group limit so the limit error needs few rows.
    pub fn with_group_limit(mut self, group_limit: usize) -> Self {
        self.group_limit = group_limit;
        self
    }

    fn new_states(&self, input_schema: &Schema) -> Result<Vec<AggState>> {
        self.aggregates
            .iter()
            .map(|a| AggState::new_for(a, input_schema))
            .collect()
    }

    /// Whole-table path: one output row, even on empty input.
    fn compute_ungrouped(&mut self) -> Result<Vec<Tuple>> {
        let input_schema = self.child.schema().clone();
        let mut states = self.new_states(&input_schema)?;

        while let Some(row) = self.child.next()? {
            self.args.fold(&self.aggregates, &mut states, &row)?;
        }

        let mut output = Vec::with_capacity(states.len());
        for (agg, state) in self.aggregates.iter().zip(states.into_iter()) {
            output.push(finalize_state(agg, state)?);
        }
        Ok(vec![output])
    }

    /// GROUP BY path: one output row per distinct key (keys ++
    /// aggregates), zero rows on empty input, canonical key order.
    fn compute_grouped(&mut self) -> Result<Vec<Tuple>> {
        let input_schema = self.child.schema().clone();
        // Groups in the order they first appeared, with the first-seen key
        // values (the output's key columns); `index` finds a group by the
        // bytes of its key (`encode_group_part`, DB-92).
        let mut index = ByteMap::<usize>::default();
        let mut keyed: Vec<(Vec<Value>, Vec<AggState>)> = Vec::new();
        let mut key_bytes = Vec::new();

        while let Some(row) = self.child.next()? {
            key_bytes.clear();
            for &c in &self.group_by {
                encode_group_part(&row[c], &mut key_bytes);
            }
            let id = match index.get(key_bytes.as_slice()) {
                Some(&id) => id,
                None => {
                    check_group_limit(keyed.len(), self.group_limit)?;
                    let key: Vec<Value> = self.group_by.iter().map(|&c| row[c].clone()).collect();
                    keyed.push((key, self.new_states(&input_schema)?));
                    index.insert(key_bytes.clone(), keyed.len() - 1);
                    keyed.len() - 1
                }
            };
            self.args.fold(&self.aggregates, &mut keyed[id].1, &row)?;
        }
        assert_eq!(index.len(), keyed.len());

        // NOTE (DB-92): keys that compare equal but are not equal (Int32(5)
        // and Int64(5)) keep their first-appearance order; the `HashMap` this
        // replaces gave them a random order, so no run could rely on one.
        keyed.sort_by(|(a, _), (b, _)| compare_keys(a, b));

        let mut output = Vec::with_capacity(keyed.len());
        for (key, states) in keyed {
            let mut row = key;
            for (agg, state) in self.aggregates.iter().zip(states.into_iter()) {
                row.push(finalize_state(agg, state)?);
            }
            output.push(row);
        }
        Ok(output)
    }
}

impl Executor for HashAggregate {
    fn next(&mut self) -> Result<Option<Tuple>> {
        if self.output.is_none() {
            let rows = if self.group_by.is_empty() {
                self.compute_ungrouped()?
            } else {
                self.compute_grouped()?
            };
            self.output = Some(rows.into_iter());
        }
        Ok(self.output.as_mut().unwrap().next())
    }

    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn explain(&self, indent: usize) -> String {
        let pad = "  ".repeat(indent);
        let mut labels: Vec<String> = Vec::with_capacity(self.aggregates.len() + 1);
        if !self.group_by.is_empty() {
            // `c{i}` matches how aggregate args render their columns, so a
            // group key reads as a column reference, not an integer literal.
            let keys: Vec<String> = self.group_by.iter().map(|c| format!("c{c}")).collect();
            labels.push(format!("group=({})", keys.join(",")));
        }
        // Args render through `Expression::Display` (`Column(i) → c{i}`), so
        // a column-only arg reads as `SUM(c3)`, not the ambiguous `SUM(3)`.
        labels.extend(self.aggregates.iter().map(|a| match a {
            AggregateFn::CountStar => "COUNT(*)".to_string(),
            AggregateFn::Count(arg) => format!("COUNT({arg})"),
            AggregateFn::CountDistinct(arg) => format!("COUNT(DISTINCT {arg})"),
            AggregateFn::Sum(arg) => format!("SUM({arg})"),
            AggregateFn::Min(arg) => format!("MIN({arg})"),
            AggregateFn::Max(arg) => format!("MAX({arg})"),
            AggregateFn::Avg(arg) => format!("AVG({arg})"),
            AggregateFn::BoolAnd(_) | AggregateFn::BoolOr(_) | AggregateFn::StringAgg { .. } => {
                crate::sql::ir::physical::agg_label(&spec_of(a))
            }
        }));
        let mut out = format!("{}HashAggregate[{}]\n", pad, labels.join(", "));
        out.push_str(&self.child.explain(indent + 1));
        out
    }
}

/// The output schema of an aggregate operator over `input`, after the checks
/// every form of the operator makes (the row and the batch form).
pub(crate) fn aggregate_schema(
    input: &Schema,
    group_by: &[usize],
    aggregates: &[AggregateFn],
) -> Result<Schema> {
    if aggregates.is_empty() {
        return Err(Error::SqlParse(
            "HashAggregate requires at least one aggregate".into(),
        ));
    }
    // Planner/binder guarantee in-range group columns; a violation
    // here is a coordinate-remap bug, not user error.
    let input_width = input.columns.len();
    assert!(group_by.iter().all(|&c| c < input_width));
    build_aggregate_schema(input, group_by, aggregates)
}

/// Output schema: group-key columns (cloned from the input schema, in
/// `group_by` order) followed by one synthetic column per aggregate. The
/// column names and types come from the IR-level `aggregate_output_columns`
/// (single source for the type-promotion rules); a type that can't be
/// inferred or that the aggregate rejects (non-numeric SUM/AVG) errors
/// loudly rather than reaching the accumulator.
pub(crate) fn build_aggregate_schema(
    input: &Schema,
    group_by: &[usize],
    aggregates: &[AggregateFn],
) -> Result<Schema> {
    let specs: Vec<AggregateSpec> = aggregates.iter().map(spec_of).collect();
    let columns = crate::sql::ir::logical::aggregate_output_columns(input, group_by, &specs)?;
    Ok(Schema {
        name: "aggregate".into(),
        // Synthetic — not a real table.
        table_id: TableId(0),
        columns,
        primary_key: vec![],
    })
}

/// Total order over equal-length group keys: position by position, NULL
/// first (the Sort operator's NULL = −∞ convention), non-NULL pairs via
/// the canonical comparator.
pub(crate) fn compare_keys(a: &[Value], b: &[Value]) -> std::cmp::Ordering {
    debug_assert_eq!(a.len(), b.len());
    for (va, vb) in a.iter().zip(b.iter()) {
        let ord = match (matches!(va, Value::Null), matches!(vb, Value::Null)) {
            (true, true) => std::cmp::Ordering::Equal,
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            (false, false) => compare_values(va, vb),
        };
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    std::cmp::Ordering::Equal
}

/// Fold one input row into each aggregate's accumulator. `arg_value` is
/// the aggregate's argument evaluated against the row (`None` only for
/// `COUNT(*)`); the caller compiles and runs the argument closure.
pub(crate) fn update_state(
    agg: &AggregateFn,
    state: &mut AggState,
    arg_value: Option<Value>,
    extra: Vec<Value>,
) -> Result<()> {
    match (agg, state) {
        (AggregateFn::CountStar, AggState::Count(c)) => {
            *c += 1;
            Ok(())
        }
        (AggregateFn::Count(_), AggState::Count(c)) => {
            // COUNT(expr): count non-NULL evaluated values.
            if let Some(v) = &arg_value {
                if !matches!(v, Value::Null) {
                    *c += 1;
                }
            }
            Ok(())
        }
        (AggregateFn::CountDistinct(_), AggState::DistinctSet(set)) => {
            if let Some(v) = arg_value {
                if !matches!(v, Value::Null) {
                    set.insert(v);
                }
            }
            Ok(())
        }
        (AggregateFn::Sum(_), AggState::SumInt(acc)) => {
            // checked_add: a wrapped sum is a silently wrong answer — SQL
            // engines raise numeric overflow instead (E13).
            match arg_value {
                Some(Value::Int32(v)) => {
                    *acc = Some(checked_sum(acc.unwrap_or(0), v as i64, "SUM")?);
                }
                Some(Value::Int64(v)) => {
                    *acc = Some(checked_sum(acc.unwrap_or(0), v, "SUM")?);
                }
                Some(Value::Null) | None => {}
                Some(other) => {
                    return Err(Error::SqlParse(format!(
                        "SUM expected integer, got {:?}",
                        other
                    )));
                }
            }
            Ok(())
        }
        (AggregateFn::Sum(_), AggState::SumDecimal(acc)) => {
            match arg_value {
                Some(Value::Decimal(d)) => {
                    *acc = Some(match acc {
                        None => d,
                        // An unconstrained numeric's values differ in scale;
                        // the sum takes the larger, as Postgres (DB-04).
                        Some(prev) => align_scales(prev, &d)
                            .and_then(|(prev, d)| prev.add(&d))
                            .map_err(|e| Error::SqlParse(format!("SUM: {}", e)))?,
                    });
                }
                Some(Value::Null) | None => {}
                Some(other) => {
                    return Err(Error::SqlParse(format!("SUM(Decimal) got {:?}", other)));
                }
            }
            Ok(())
        }
        (AggregateFn::Min(_), AggState::MinMaxValue(acc))
        | (AggregateFn::Max(_), AggState::MinMaxValue(acc)) => {
            let v = match arg_value {
                Some(v) if !matches!(v, Value::Null) => v,
                // NULL argument (or COUNT(*), which never lands here): skip.
                _ => return Ok(()),
            };
            *acc = Some(match acc {
                None => v,
                Some(prev) => {
                    let ord = compare_values(prev, &v);
                    let want_smaller = matches!(agg, AggregateFn::Min(_));
                    if (want_smaller && ord == std::cmp::Ordering::Greater)
                        || (!want_smaller && ord == std::cmp::Ordering::Less)
                    {
                        v
                    } else {
                        prev.clone()
                    }
                }
            });
            Ok(())
        }
        (AggregateFn::Avg(_), AggState::AvgInt { sum, count }) => {
            match arg_value {
                Some(Value::Int32(v)) => {
                    *sum = Some(checked_sum(sum.unwrap_or(0), v as i64, "AVG")?);
                    *count += 1;
                }
                Some(Value::Int64(v)) => {
                    *sum = Some(checked_sum(sum.unwrap_or(0), v, "AVG")?);
                    *count += 1;
                }
                Some(Value::Null) | None => {}
                Some(other) => {
                    return Err(Error::SqlParse(format!(
                        "AVG expected integer, got {:?}",
                        other
                    )));
                }
            }
            Ok(())
        }
        (AggregateFn::Avg(_), AggState::AvgDecimal { sum, count }) => {
            match arg_value {
                Some(Value::Decimal(d)) => {
                    *sum = Some(match sum {
                        None => d,
                        Some(prev) => prev
                            .add(&d)
                            .map_err(|e| Error::SqlParse(format!("AVG: {}", e)))?,
                    });
                    *count += 1;
                }
                Some(Value::Null) | None => {}
                Some(other) => {
                    return Err(Error::SqlParse(format!("AVG(Decimal) got {:?}", other)));
                }
            }
            Ok(())
        }
        (AggregateFn::BoolAnd(_) | AggregateFn::BoolOr(_), AggState::Bool(acc)) => {
            match arg_value {
                Some(Value::Boolean(b)) => {
                    let is_and = matches!(agg, AggregateFn::BoolAnd(_));
                    *acc = Some(match *acc {
                        None => b,
                        Some(prev) if is_and => prev && b,
                        Some(prev) => prev || b,
                    });
                }
                Some(Value::Null) | None => {}
                Some(other) => {
                    return Err(Error::SqlParse(format!(
                        "{} expected boolean, got {:?}",
                        agg.label(),
                        other
                    )));
                }
            }
            Ok(())
        }
        (AggregateFn::StringAgg { .. }, AggState::StringAgg(acc)) => {
            let text = match arg_value {
                Some(Value::Varchar(t) | Value::Char(t)) => t,
                // A NULL value adds nothing, not even its delimiter.
                Some(Value::Null) | None => return Ok(()),
                Some(other) => {
                    return Err(Error::SqlParse(format!(
                        "string_agg expected text, got {:?}",
                        other
                    )));
                }
            };
            let mut extra = extra.into_iter();
            // A NULL delimiter joins with nothing, as in Postgres.
            let delimiter = match extra.next() {
                Some(Value::Varchar(d) | Value::Char(d)) => d,
                Some(Value::Null) => String::new(),
                other => {
                    return Err(Error::SqlParse(format!(
                        "string_agg delimiter expected text, got {:?}",
                        other
                    )));
                }
            };
            acc.push(StringAggEntry {
                keys: extra.collect(),
                delimiter,
                text,
            })
        }
        _ => unreachable!("agg/state mismatch — constructed in lockstep"),
    }
}

pub(crate) fn finalize_state(agg: &AggregateFn, state: AggState) -> Result<Value> {
    Ok(match (agg, state) {
        (AggregateFn::CountStar | AggregateFn::Count(_), AggState::Count(c)) => {
            Value::Int64(c as i64)
        }
        (AggregateFn::CountDistinct(_), AggState::DistinctSet(set)) => {
            Value::Int64(set.len() as i64)
        }
        (AggregateFn::Sum(_), AggState::SumInt(None)) => Value::Null,
        (AggregateFn::Sum(_), AggState::SumInt(Some(v))) => Value::Int64(v),
        (AggregateFn::Sum(_), AggState::SumDecimal(None)) => Value::Null,
        (AggregateFn::Sum(_), AggState::SumDecimal(Some(d))) => Value::Decimal(d),
        (AggregateFn::Min(_) | AggregateFn::Max(_), AggState::MinMaxValue(opt)) => {
            opt.unwrap_or(Value::Null)
        }
        (AggregateFn::Avg(_), AggState::AvgInt { sum: None, .. }) => Value::Null,
        (
            AggregateFn::Avg(_),
            AggState::AvgInt {
                sum: Some(s),
                count,
            },
        ) => {
            if count == 0 {
                Value::Null
            } else {
                // Promote to Decimal with scale 4 for fractional result.
                // mantissa = round(sum·10_000 / count), half away from zero
                // (E14 — SQL rounds: AVG([1,2,2]) = 1.6667, not the
                // truncated 1.6666). Computed in i128; the i64 narrowing
                // must be checked (a near-i64::MAX sum over few rows
                // overflows the scale-4 mantissa).
                let mantissa = crate::types::decimal::div_i128_round_half_away(
                    s as i128 * 10_000,
                    count as i128,
                );
                let mantissa = i64::try_from(mantissa).map_err(|_| {
                    crate::common::Error::NumericOverflow(format!(
                        "AVG result mantissa {} exceeds i64",
                        mantissa
                    ))
                })?;
                Value::Decimal(Decimal::from_i64_with_scale(mantissa, 4))
            }
        }
        (AggregateFn::Avg(_), AggState::AvgDecimal { sum: None, .. }) => Value::Null,
        (
            AggregateFn::Avg(_),
            AggState::AvgDecimal {
                sum: Some(d),
                count,
            },
        ) => {
            if count == 0 {
                Value::Null
            } else {
                // Decimal AVG: round(sum / count), half away from zero,
                // preserving the input scale (E14 — was truncating).
                // This rounding MUST match `Decimal::div`'s (both use the
                // shared `div_i128_round_half_away`): a user may write either
                // `AVG(x)` or the explicit `SUM(x) / COUNT(x)` — the latter now
                // routes through `Decimal::div` — and the two spellings must
                // yield the same value.
                // NOTE (plan deviation): reference engines also WIDEN the
                // result scale; we keep the column's scale — the rounding
                // fix lands now, scale-widening waits for a typed-AVG
                // output-schema story.
                let mantissa =
                    crate::types::decimal::div_i128_round_half_away(d.mantissa(), count as i128);
                // |round(m/c)| ≤ |m| for c ≥ 1, so the value stays valid.
                Value::Decimal(Decimal::from_i128_with_scale(mantissa, d.scale())?)
            }
        }
        (AggregateFn::BoolAnd(_) | AggregateFn::BoolOr(_), AggState::Bool(acc)) => {
            acc.map_or(Value::Null, Value::Boolean)
        }
        (AggregateFn::StringAgg { order_by, .. }, AggState::StringAgg(acc)) => {
            acc.finish(order_by)?
        }
        _ => unreachable!("finalize agg/state mismatch"),
    })
}

/// `acc + v` or a `NumericOverflow` error naming the aggregate — silent
/// wrapping would return a confidently wrong number (E13).
pub(crate) fn checked_sum(acc: i64, v: i64, agg_name: &str) -> Result<i64> {
    acc.checked_add(v).ok_or_else(|| {
        crate::common::Error::NumericOverflow(format!("{}: {} + {} exceeds i64", agg_name, acc, v))
    })
}

/// Type-aware ordering for MIN/MAX — the canonical `Value::compare_sql`
/// (same ordering as Sort and predicate evaluation). Callers skip NULLs
/// before reaching here, so an incomparable pair means mixed-type data
/// in one aggregated column — an upstream constraint bug. Crash in dev;
/// keep the current accumulator in release rather than mis-pick silently.
pub(crate) fn compare_values(a: &Value, b: &Value) -> std::cmp::Ordering {
    match a.compare_sql(b) {
        Some(ord) => ord,
        None => {
            debug_assert!(false, "MIN/MAX: incomparable values {:?} vs {:?}", a, b);
            std::cmp::Ordering::Equal
        }
    }
}

#[cfg(test)]
mod string_agg_tests {
    use super::*;

    fn entry(text: &str) -> StringAggEntry {
        StringAggEntry {
            keys: Vec::new(),
            delimiter: String::new(),
            text: text.into(),
        }
    }

    /// Empty values add no characters, so only the entry count bounds them:
    /// the group stops at STRING_CHARS_MAX entries with the length error.
    #[test]
    fn many_empty_values_stop_at_the_entry_limit() {
        let mut state = StringAggState::default();
        for _ in 0..STRING_CHARS_MAX {
            state.push(entry("")).unwrap();
        }
        let err = state.push(entry("")).unwrap_err();
        assert!(err.to_string().contains("longer than 65535 characters"));
    }

    /// The text of the entry that crosses the limit is refused, not stored.
    #[test]
    fn the_character_limit_is_checked_while_accumulating() {
        let mut state = StringAggState::default();
        state.push(entry(&"x".repeat(STRING_CHARS_MAX))).unwrap();
        assert!(state.push(entry("y")).is_err());
        assert_eq!(state.entries.len(), 1);
    }
}
