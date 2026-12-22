//! Expression and Predicate IR + closure compilation.
//!
//! Step 2 (types): `Expression`, `Predicate`, and their operator enums.
//! Step 3 (compile): consume the IR to produce closures that operators
//! drive per-tuple.
//!
//! Step 4's binder produces these from sqlparser's AST.
//!
//! ## Why columns are positional, not named
//!
//! After catalog resolution, every column reference is an index into the
//! source tuple. Storing names here would force the executor to do
//! per-tuple name lookups (slow) or carry a schema with each tuple
//! (memory). Indices are resolved once at plan time.
//!
//! ## NULL semantics
//!
//! - `BinaryOp` with any NULL operand → `Value::Null`.
//! - Predicates evaluate in Kleene three-valued logic: a comparison with a
//!   NULL operand (or an incomparable type pair) is UNKNOWN; `AND`/`OR`/
//!   `NOT` combine UNKNOWN per Kleene; the compiled `WHERE` closure keeps
//!   only TRUE rows. Collapsing UNKNOWN→false at the leaf would be wrong
//!   under `NOT`: `NOT (x = 5)` with `x` NULL must drop the row
//!   (`NOT UNKNOWN = UNKNOWN`), not keep it.
//! - Type mismatch → `Value::Null` for arithmetic, UNKNOWN for compare.
//! - Division by zero → `Value::Null`.

use std::collections::HashSet;
use std::sync::Arc;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::common::{Error, Result};
use crate::sql::ir::cast::{cast_value, record_cast_fault, type_untyped, Context};
use crate::sql::ir::function::{self, division_by_zero, out_of_range, FunctionId};
use crate::types::decimal::align_scales;
use crate::types::Tuple;
use crate::types::{ColumnType, Decimal, Value};

/// An expression that evaluates to a `Value` against an input tuple.
/// `PartialEq`/`Eq` so the binder can match ORDER BY / HAVING aggregate
/// expressions against the SELECT list's specs (and so `AggregateSpec`,
/// which now carries expressions, keeps its derived `Eq`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Expression {
    /// A constant value embedded in the plan (e.g., `42`, `'alice'`).
    Literal(Value),
    /// Index into the input tuple (column position in the child's schema).
    Column(usize),
    /// A parameter placeholder — `?` in SQL. The `usize` is the
    /// positional index (0-based) into the parameter array passed to
    /// `PreparedStatement::execute`. Must be substituted with a
    /// `Literal` before `compile()` is called.
    Parameter(usize),
    /// Binary arithmetic on two sub-expressions.
    BinaryOp {
        op: BinaryOp,
        left: Box<Expression>,
        right: Box<Expression>,
    },
    /// `EXTRACT(YEAR FROM <date-expr>)` — the calendar year of a `Date`
    /// argument, as an `Int32`. The binder proves the argument infers `Date`
    /// before constructing this, so the runtime path is total by design.
    ExtractYear(Box<Expression>),
    /// Searched `CASE WHEN <pred> THEN <expr> [WHEN …] [ELSE <expr>] END`.
    /// Branches evaluate in order under 3VL: the first predicate that is
    /// `Some(true)` selects its result; `Some(false)` and UNKNOWN fall
    /// through. No branch matches → `else_expr`, or `Null` when absent.
    ///
    /// `Expression` now contains `Predicate` (the branch conditions) — the
    /// two IR types were already mutually recursive through `Box`, so this
    /// closes the cycle without introducing any new indirection. Appended
    /// after the original variants for bincode discriminant stability; the
    /// append-only invariant now lives on `SubqueryResult`, the true last
    /// variant (plans round-trip through the workload log).
    Case {
        branches: Vec<(Predicate, Expression)>,
        else_expr: Option<Box<Expression>>,
    },
    /// A scalar-subquery result slot. The `usize` indexes the statement's
    /// `scalar_subqueries` list; the session runs each uncorrelated inner
    /// query ONCE and splices `Literal(value)` here via
    /// `substitute_subquery_results` BEFORE `compile()`.
    ///
    /// A SEPARATE namespace from `Parameter`, and that separation is the point:
    /// a prepared statement's user `$N` values and its scalar-subquery slots
    /// both once shared `Parameter`'s 0-based space, so `execute_prepared`'s
    /// user-parameter substitution clobbered a colliding subquery slot (`WHERE
    /// a = $1 AND b = (SELECT …)` substituted the user value into BOTH, then
    /// silently discarded the subquery result). Distinct variants keep the two
    /// substitution passes from ever touching each other's slots. Appended LAST
    /// so bincode discriminants for the pre-existing variants stay stable.
    SubqueryResult(usize),
    /// A reference to a column of an ENCLOSING query, inside a correlated
    /// subquery's inner plan (H4c). `k` is a POSITIONAL index into the
    /// correlating outer form's `outer_cols` list — NOT a tuple index. The
    /// indirection is deliberate: the inner plan (a `correlated_subqueries`
    /// template) carries only positional `OuterRef(k)`, while the OUTER
    /// tuple-global indices live in `outer_cols` on the outer `CorrelatedScalar`
    /// / `CorrelatedExists`, so outer join-reorder remapping rewrites only
    /// `outer_cols` and never walks an inner plan. Per outer row the correlated
    /// evaluator substitutes `OuterRef(k)` → `Literal(v[k])` via
    /// `substitute_outer_refs` before planning the inner. `ty` is the outer
    /// column's type, known where the binder resolves the reference, so the
    /// inner query types `o.amount + 1` or `o.flag = 'true'` like a local
    /// column. Appended after `SubqueryResult` for bincode discriminant stability.
    OuterRef { slot: usize, ty: ColumnType },
    /// A correlated scalar subquery used as a compare operand (H4c — Q2's
    /// `MIN`, Q17's `AVG`, Q20's inner `SUM`). `subquery` indexes the enclosing
    /// `Select`'s `correlated_subqueries` list (the inner template, carrying
    /// `OuterRef` placeholders); `outer_cols` are the OUTER tuple-global column
    /// indices this subquery correlates on, positionally aligned with the
    /// template's `OuterRef(k)`. The build path turns the template into a
    /// per-row evaluator; the compiled compare reduces its rows to a single
    /// value (0 → NULL, 1 → the value, >1 → a loud runtime fault). Supported
    /// only as a DIRECT compare operand (like the uncorrelated `SubqueryResult`
    /// — see `bind_compare_operand`) or, anywhere else an expression binds,
    /// under a `Cast` to its output type. Appended LAST for bincode stability.
    CorrelatedScalar {
        subquery: usize,
        outer_cols: Vec<usize>,
    },
    /// `SUBSTRING(<input> FROM <start> FOR <length>)` (H4d — Q22's
    /// `SUBSTRING(c_phone FROM 1 FOR 2)`). `start` is 1-based per SQL (the
    /// binder asserts `start >= 1` and rejects a non-literal / non-integer
    /// FROM-or-FOR before constructing this); `length` is the MAX character
    /// count of the result (a short tail underfills it). The binder proves
    /// `input` infers `Varchar`/`Char`, so the runtime handles only the string
    /// domain (NULL → NULL). Char-correct by construction: it slices by
    /// `chars()`, never bytes (the LIKE lesson), so multi-byte input is honest.
    /// Appended LAST for bincode discriminant stability.
    Substring {
        input: Box<Expression>,
        start: usize,
        length: usize,
    },
    /// `CAST(<input> AS <to>)` / `<input>::<to>`. The binder rejects a pair
    /// `cast_supported` refuses, so only value-dependent failures (overflow,
    /// bad text) remain at run time — see `ir::cast` for the rules and the
    /// fault channel. The result type is exactly `to`. Appended LAST for
    /// bincode discriminant stability.
    Cast {
        input: Box<Expression>,
        to: ColumnType,
    },
    /// A call of a registry function (`ir::function`): the id and its
    /// arguments. The binder checked the count and types. Appended LAST for
    /// bincode discriminant stability.
    Function {
        id: FunctionId,
        args: Vec<Expression>,
    },
    /// A boolean-valued expression used as a VALUE (`SELECT a > 1`,
    /// `bool_and(k > 1)`, `CAST(a > 1 AS INT)`): the wrapped predicate is
    /// evaluated by the one predicate evaluator (`compile_3vl`), TRUE and
    /// FALSE become `Value::Boolean`, UNKNOWN becomes `Value::Null`. May hold
    /// an IN / EXISTS subquery form (`SELECT EXISTS (...)`), compiled through
    /// `Expression::compile_value`. Appended LAST for bincode
    /// discriminant stability.
    Predicate(Box<Predicate>),
    /// A parameter beside an operand of type `to` (`amount = $1`, `a + $1`, an
    /// INSERT value). Not a user cast: `substitute_params` gives the value its
    /// type through `cast::type_untyped` with this `context`, and returns that
    /// function's error at once (Postgres converts a parameter when it is
    /// bound, before anything runs). Appended LAST for bincode discriminant
    /// stability.
    TypedParameter {
        index: usize,
        to: ColumnType,
        context: Context,
    },
}

/// Arithmetic operator for `Expression::BinaryOp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
}

/// A boolean predicate that evaluates against an input tuple.
///
/// `PartialEq`/`Eq` because `Expression::Case` embeds a `Predicate` and
/// `Expression` derives `Eq` (used for aggregate/SELECT-list dedup); the
/// derive is only sound if `Predicate` is `Eq` too. Every field is already
/// `Eq` (`Expression`, `String`, `CompareOp`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Predicate {
    /// Comparison between two expressions.
    Compare {
        op: CompareOp,
        left: Expression,
        right: Expression,
    },
    /// Conjunction.
    And(Box<Predicate>, Box<Predicate>),
    /// Disjunction.
    Or(Box<Predicate>, Box<Predicate>),
    /// Logical negation.
    Not(Box<Predicate>),
    /// `<expr> LIKE '<pattern>'` — SQL glob match: `%` matches any run of
    /// characters (including empty), `_` matches exactly one. `NOT LIKE`
    /// binds as `Not(Like)`. The pattern is a bind-time string literal,
    /// compiled once into a matcher. A NULL input evaluates to UNKNOWN.
    /// Appended (with `IsNull`) after the original variants for bincode
    /// discriminant stability; the append-only invariant now lives on
    /// `InSubquery`, the true last variant.
    Like { expr: Expression, pattern: String },
    /// `<expr> IS NULL` — always evaluates to `Some(bool)`, never UNKNOWN
    /// (that totality is the point of the predicate). `IS NOT NULL` binds
    /// as `Not(IsNull)`.
    IsNull(Expression),
    /// An uncorrelated subquery filter (H4b): `<expr> [NOT] IN (subquery)`
    /// (`expr` = `Some`) or `[NOT] EXISTS (subquery)` (`expr` = `None`).
    /// `subquery` indexes the statement's subquery list — the session
    /// materializes each referenced subquery ONCE into an `InSubquerySet`
    /// (a value set + `has_null` + `nonempty` flags) and hands the slice to
    /// `compile_with_subqueries`, so the compiled closure captures the set.
    /// Because the subquery is uncorrelated its result is a statement
    /// constant — no new join operator is introduced. Appended LAST so
    /// bincode discriminants for the pre-existing variants stay stable.
    InSubquery {
        expr: Option<Expression>,
        subquery: usize,
        negated: bool,
    },
    /// A correlated `[NOT] EXISTS (subquery)` (H4c — Q4, Q21, Q22). `subquery`
    /// indexes the enclosing `Select`'s `correlated_subqueries` list (the inner
    /// template, carrying `OuterRef` placeholders); `outer_cols` are the OUTER
    /// tuple-global columns it correlates on, positionally aligned with the
    /// template's `OuterRef(k)`. Unlike the uncorrelated `InSubquery` EXISTS — a
    /// statement constant materialized once — this re-runs the inner per outer
    /// row (the template is capped at `LIMIT 1`): true iff the inner yields a
    /// row, `negated` flips it. Appended LAST for bincode discriminant stability.
    CorrelatedExists {
        subquery: usize,
        outer_cols: Vec<usize>,
        negated: bool,
    },
}

/// The materialized result of one uncorrelated subquery referenced by a
/// `Predicate::InSubquery`. Built once per statement at executor-build time
/// (the session runs the inner query through the SAME engine handle), then
/// captured by the compiled predicate closure.
///
/// - `values`: the subquery's first-column values, each `join_key_normalized`
///   so `IN` matching agrees exactly with `=` (5 matches 5.00). NULLs are
///   excluded from the set and recorded in `has_null` instead — 3VL needs to
///   distinguish "absent" from "a NULL was present".
/// - `has_null`: whether any probed row's first column was NULL.
/// - `nonempty`: whether the subquery produced at least one row (drives
///   `EXISTS`; the inner plan carries a `LIMIT 1` so this early-exits).
///
/// `Arc` around the set keeps the closure capture cheap (the set is shared,
/// never cloned per row).
#[derive(Clone, Default)]
pub struct InSubquerySet {
    pub values: Arc<HashSet<Value>>,
    pub has_null: bool,
    pub nonempty: bool,
}

/// Comparison operator for `Predicate::Compare`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompareOp {
    Eq,
    Neq,
    Lt,
    Lte,
    Gt,
    Gte,
}

/// A compiled three-valued predicate: `None` is SQL UNKNOWN.
type Predicate3VL = Box<dyn Fn(&Tuple) -> Option<bool> + Send>;

/// A compiled expression: evaluates to a `Value` against an input tuple.
/// The return type of `Expression::compile`; named so composite closures
/// (a CASE's per-branch results) don't spell the `dyn Fn` out inline.
type ExpressionFn = Box<dyn Fn(&Tuple) -> Value + Send>;

/// A correlated subquery, ready to run per outer row (H4c). Given the outer
/// row's values at the correlating form's `outer_cols` (extracted by the
/// compiled closure), it substitutes the inner template's `OuterRef`
/// placeholders, plans, and executes through the SAME engine handle, returning
/// the raw output rows. Built once per statement at build time — the session
/// captures the engine handle, catalog, and execution model into it; `Arc` so
/// it is shared across the plan tree and cheap to clone into each closure.
/// `Send + Sync` so the `Send` executor tree can hold it.
pub type CorrelatedEvaluator = Arc<dyn Fn(&[Value]) -> Result<Vec<Tuple>> + Send + Sync>;

/// The error channel for correlated evaluation (H4c). The compiled predicate /
/// expression closures are infallible (`-> bool` / `-> Value`), so a correlated
/// evaluation that faults — an inner execution error, or a scalar subquery
/// returning more than one row — records its error here and returns a sentinel
/// (EXISTS → drop, scalar → NULL); the hosting `Filter` / `FilterSink` takes
/// the cell after each predicate call and surfaces the error loudly. One shared
/// cell per statement, cloned into every correlated closure and the operators
/// that run them.
pub type CorrelatedFault = Arc<Mutex<Option<Error>>>;

/// A fresh, empty fault cell — for the non-correlated compile paths (which
/// never fault) and as the shared cell the correlated build path threads.
pub fn new_correlated_fault() -> CorrelatedFault {
    Arc::new(Mutex::new(None))
}

/// Record the FIRST correlated fault (later rows may pile on; the first is the
/// honest cause). The operator surfaces it and aborts.
fn record_correlated_fault(fault: &CorrelatedFault, err: Error) {
    let mut slot = fault.lock();
    if slot.is_none() {
        *slot = Some(err);
    }
}

/// Postgres' wording for a scalar subquery that yields more than one row
/// (SQLSTATE 21000, cardinality violation). Shared by the session's
/// uncorrelated path and the per-row correlated path, so both fail alike.
pub const MORE_THAN_ONE_ROW: &str =
    "more than one row returned by a subquery used as an expression";

/// Reduce a correlated scalar subquery's rows to one `Value`: 0 rows → NULL,
/// 1 row → its sole column value, >1 → a loud error (the binder guarantees
/// exactly one output column). Mirrors the session's uncorrelated
/// `scalar_value_of`.
fn reduce_correlated_scalar(rows: Vec<Tuple>) -> Result<Value> {
    match rows.len() {
        0 => Ok(Value::Null),
        1 => Ok(rows
            .into_iter()
            .next()
            .unwrap()
            .into_iter()
            .next()
            .unwrap_or(Value::Null)),
        n => Err(Error::SqlParse(format!(
            "{MORE_THAN_ONE_ROW} (correlated scalar subquery returned {n} rows)"
        ))),
    }
}

// ===========================================================================
// Compilation: IR → closures
// ===========================================================================

impl Expression {
    /// Consume this expression, returning a closure that evaluates it
    /// against an input tuple. Boxing happens here so call sites pass a
    /// uniform type to operators. No subquery sets or correlated evaluators:
    /// an expression carrying an `InSubquery` or a correlated form must go
    /// through `compile_value` (or a predicate's `compile_correlated`).
    pub fn compile(self) -> Box<dyn Fn(&Tuple) -> Value + Send> {
        self.compile_with(&[], &[], &new_correlated_fault())
    }

    /// Compile a value-position expression (a `Compute` column, an UPDATE SET)
    /// with the statement's materialized `InSubquery` sets and correlated
    /// evaluators, so an `IN` / `EXISTS` / scalar subquery anywhere inside it
    /// evaluates. A correlated fault (an inner execution error, a scalar
    /// returning more than one row) is forwarded to the cast fault channel,
    /// which every execution model and every DML write phase already raises:
    /// the operators need no fault cell of their own.
    pub fn compile_value(
        self,
        subqueries: &[InSubquerySet],
        correlated: &[CorrelatedEvaluator],
    ) -> ExpressionFn {
        if correlated.is_empty() || !expr_contains_correlated(&self) {
            return self.compile_with(subqueries, &[], &new_correlated_fault());
        }
        let fault = new_correlated_fault();
        let f = self.compile_with(subqueries, correlated, &fault);
        Box::new(move |t| {
            let value = f(t);
            if let Some(err) = fault.lock().take() {
                record_cast_fault(err);
            }
            value
        })
    }

    /// The one expression compiler. `subqueries` are the statement's
    /// materialized `InSubquery` sets, `correlated` its per-row correlated
    /// evaluators, `fault` the cell a correlated evaluation records into (all
    /// empty / unused for a plain expression). Every nested expression and
    /// predicate compiles with the same three, so a subquery form is legal at
    /// any depth.
    fn compile_with(
        self,
        subqueries: &[InSubquerySet],
        correlated: &[CorrelatedEvaluator],
        fault: &CorrelatedFault,
    ) -> ExpressionFn {
        let sub = |e: Expression| e.compile_with(subqueries, correlated, fault);
        match self {
            Expression::Literal(v) => Box::new(move |_t| v.clone()),
            Expression::Column(i) => Box::new(move |t| t[i].clone()),
            Expression::Parameter(i) | Expression::TypedParameter { index: i, .. } => {
                // Should have been substituted by PreparedStatement::execute
                // before reaching compile. Treat as NULL at runtime — keeps
                // closures total — but emit a debug_assert to surface the
                // bug during development.
                debug_assert!(false, "unsubstituted Parameter({}) reached compile()", i);
                Box::new(move |_t| Value::Null)
            }
            Expression::SubqueryResult(i) => {
                // Should have been substituted by the session's
                // substitute_subquery_results (after running the scalar
                // subquery) before reaching compile — same total-closure
                // contract as the Parameter arm above.
                debug_assert!(
                    false,
                    "unsubstituted SubqueryResult({}) reached compile()",
                    i
                );
                Box::new(move |_t| Value::Null)
            }
            Expression::OuterRef { slot: k, .. } => {
                // Binder-established invariant: the correlated evaluator's
                // `substitute_outer_refs` replaces every `OuterRef(k)` with a
                // `Literal` before an inner template is planned + compiled.
                // Reaching compile means an `OuterRef` leaked into a
                // non-correlated plan — corruption, not user input. Crash rather
                // than silently NULL every row in release (CLAUDE.md: crash on
                // corruption).
                unreachable!(
                    "unsubstituted OuterRef({k}) reached Expression::compile() — \
                     substitute_outer_refs must run on every inner template before compilation"
                )
            }
            Expression::CorrelatedScalar {
                subquery,
                outer_cols,
            } => {
                // Binder invariant: every CorrelatedScalar slot has an evaluator
                // threaded wherever it is compiled. A miss is a programmer error
                // — crash at build time (the exact analog of CorrelatedExists'
                // rule), never silently NULL rows.
                let eval = correlated.get(subquery).cloned().unwrap_or_else(|| {
                    unreachable!("CorrelatedScalar slot {} has no evaluator", subquery)
                });
                let fault = fault.clone();
                Box::new(move |t| {
                    // Extract the outer row's values at the correlated columns,
                    // positionally aligned with the template's `OuterRef(k)`.
                    let values: Vec<Value> = outer_cols.iter().map(|&c| t[c].clone()).collect();
                    match eval(&values).and_then(reduce_correlated_scalar) {
                        Ok(v) => v,
                        Err(e) => {
                            record_correlated_fault(&fault, e);
                            Value::Null
                        }
                    }
                })
            }
            Expression::BinaryOp { op, left, right } => {
                let l = sub(*left);
                let r = sub(*right);
                Box::new(move |t| eval_binary_op(op, l(t), r(t)))
            }
            Expression::ExtractYear(arg) => {
                let a = sub(*arg);
                Box::new(move |t| match a(t) {
                    Value::Date(days) => Value::Int32(crate::types::civil::ymd_from_days(days).0),
                    // NULL in, NULL out.
                    Value::Null => Value::Null,
                    // Unreachable given the binder's Date-typing check, but the
                    // closure stays total: any non-Date value yields NULL.
                    _ => Value::Null,
                })
            }
            Expression::Substring {
                input,
                start,
                length,
            } => {
                let i = sub(*input);
                Box::new(move |t| match i(t) {
                    // Char and Varchar are one string domain (see `compare_sql`);
                    // the result is always a Varchar (its length is dynamic).
                    Value::Varchar(s) | Value::Char(s) => {
                        Value::Varchar(substring_chars(&s, start, length))
                    }
                    // NULL in → NULL out.
                    Value::Null => Value::Null,
                    // The binder proves the input is Varchar/Char, so this is
                    // unreachable; stay total as NULL rather than mis-slice a
                    // non-string value.
                    _ => Value::Null,
                })
            }
            Expression::Cast { input, to } => {
                let i = sub(*input);
                Box::new(move |t| match cast_value(i(t), &to) {
                    Ok(v) => v,
                    // The closure is infallible: park the error for
                    // `ExecModel::execute` to raise, and yield NULL meanwhile.
                    Err(e) => {
                        record_cast_fault(e);
                        Value::Null
                    }
                })
            }
            Expression::Function { id, args } => {
                let def = function::def_of(id);
                let compiled: Vec<ExpressionFn> = args.into_iter().map(sub).collect();
                if id == FunctionId::Coalesce {
                    // Lazy, as in Postgres (and CASE): stop at the first
                    // non-NULL, so a later argument that would fail never
                    // runs and records no fault. GREATEST, LEAST and CONCAT
                    // evaluate every argument in Postgres, and so do we.
                    return Box::new(move |t| {
                        compiled
                            .iter()
                            .map(|f| f(t))
                            .find(|v| !matches!(v, Value::Null))
                            .unwrap_or(Value::Null)
                    });
                }
                Box::new(move |t| {
                    let values: Vec<Value> = compiled.iter().map(|f| f(t)).collect();
                    match function::call(def, &values) {
                        Ok(v) => v,
                        // Same fault channel as CAST.
                        Err(e) => {
                            record_cast_fault(e);
                            Value::Null
                        }
                    }
                })
            }
            Expression::Predicate(pred) => {
                // The one predicate evaluator, with the same subquery context.
                let compiled = pred.compile_3vl(subqueries, correlated, fault);
                Box::new(move |t| match compiled(t) {
                    Some(b) => Value::Boolean(b),
                    None => Value::Null,
                })
            }
            Expression::Case {
                branches,
                else_expr,
            } => {
                // Compile every branch predicate and result once, plus the
                // optional ELSE, so evaluation is closure calls with no
                // per-row IR walking.
                let compiled: Vec<(Predicate3VL, ExpressionFn)> = branches
                    .into_iter()
                    // A branch condition or result may hold a subquery form
                    // (`CASE WHEN EXISTS (...)`): same context throughout.
                    .map(|(pred, result)| {
                        (pred.compile_3vl(subqueries, correlated, fault), sub(result))
                    })
                    .collect();
                let else_f = else_expr.map(|e| sub(*e));
                Box::new(move |t| {
                    // First branch whose predicate is TRUE wins; UNKNOWN and
                    // FALSE fall through (SQL searched-CASE semantics).
                    for (pred, result) in &compiled {
                        if pred(t) == Some(true) {
                            return result(t);
                        }
                    }
                    match &else_f {
                        Some(f) => f(t),
                        None => Value::Null,
                    }
                })
            }
        }
    }

    /// Recursively substitute `Parameter(i)` with `Literal(params[i])`.
    /// Returns an error if any parameter index is out of bounds, which is
    /// how `Session::execute` (no values) refuses an unbound `$n`. A prepared
    /// execution does not substitute: it binds again with the values
    /// (`Binder::bind_with_params`), so it types like the inlined statement.
    pub fn substitute_params(self, params: &[Value]) -> crate::common::Result<Expression> {
        match self {
            Expression::Parameter(i) => lookup_parameter(i, params).map(Expression::Literal),
            // A scalar-subquery slot is NOT a user parameter — leave it for
            // substitute_subquery_results. Keeping the two namespaces separate
            // is the whole point: user-parameter binding must not clobber a
            // subquery slot (nor vice versa). `OuterRef` / `CorrelatedScalar`
            // (H4c) are resolved per outer row by the correlated evaluator, not
            // by user-parameter binding — pass through untouched.
            Expression::Literal(_)
            | Expression::Column(_)
            | Expression::SubqueryResult(_)
            | Expression::OuterRef { .. }
            | Expression::CorrelatedScalar { .. } => Ok(self),
            Expression::BinaryOp { op, left, right } => Ok(Expression::BinaryOp {
                op,
                left: Box::new(left.substitute_params(params)?),
                right: Box::new(right.substitute_params(params)?),
            }),
            Expression::TypedParameter { index, to, context } => {
                let value = lookup_parameter(index, params)?;
                if matches!(value, Value::Null) {
                    // A NULL keeps the type the binder gave it.
                    return Ok(Expression::Cast {
                        input: Box::new(Expression::Literal(Value::Null)),
                        to,
                    });
                }
                type_untyped(value, to, context).map(Expression::Literal)
            }
            Expression::ExtractYear(arg) => Ok(Expression::ExtractYear(Box::new(
                arg.substitute_params(params)?,
            ))),
            Expression::Substring {
                input,
                start,
                length,
            } => Ok(Expression::Substring {
                input: Box::new(input.substitute_params(params)?),
                start,
                length,
            }),
            // A user-written cast stays lazy, as it always was: an error shows
            // only if the expression is evaluated.
            Expression::Cast { input, to } => Ok(Expression::Cast {
                input: Box::new(input.substitute_params(params)?),
                to,
            }),
            Expression::Function { id, args } => Ok(Expression::Function {
                id,
                args: args
                    .into_iter()
                    .map(|a| a.substitute_params(params))
                    .collect::<crate::common::Result<Vec<_>>>()?,
            }),
            Expression::Predicate(pred) => Ok(Expression::Predicate(Box::new(
                pred.substitute_params(params)?,
            ))),
            Expression::Case {
                branches,
                else_expr,
            } => {
                // Substitute in BOTH branch predicates and branch results.
                let branches = branches
                    .into_iter()
                    .map(|(pred, result)| {
                        Ok((
                            pred.substitute_params(params)?,
                            result.substitute_params(params)?,
                        ))
                    })
                    .collect::<crate::common::Result<Vec<_>>>()?;
                let else_expr = match else_expr {
                    Some(e) => Some(Box::new(e.substitute_params(params)?)),
                    None => None,
                };
                Ok(Expression::Case {
                    branches,
                    else_expr,
                })
            }
        }
    }

    /// Recursively substitute `SubqueryResult(i)` with `Literal(values[i])`.
    /// Used by the session AFTER it has run each uncorrelated scalar subquery,
    /// to splice the subquery's single value in. The mirror of
    /// `substitute_params`, but on the SEPARATE subquery-result namespace:
    /// `Parameter` slots pass through untouched (the session bound them first),
    /// so the two passes never interfere. An out-of-range slot is an internal
    /// invariant break — the binder emits exactly `scalar_subqueries.len()`
    /// slots and the session resolves exactly that many.
    pub fn substitute_subquery_results(
        self,
        values: &[Value],
    ) -> crate::common::Result<Expression> {
        match self {
            Expression::SubqueryResult(i) => values
                .get(i)
                .cloned()
                .map(Expression::Literal)
                .ok_or_else(|| {
                    crate::common::Error::Internal(format!(
                        "scalar-subquery slot {} has no resolved value (only {} resolved)",
                        i,
                        values.len()
                    ))
                }),
            // `OuterRef` / `CorrelatedScalar` (H4c) are resolved per outer row by
            // the correlated evaluator, not by this scalar-splice pass.
            Expression::Literal(_)
            | Expression::Column(_)
            | Expression::Parameter(_)
            | Expression::TypedParameter { .. }
            | Expression::OuterRef { .. }
            | Expression::CorrelatedScalar { .. } => Ok(self),
            Expression::BinaryOp { op, left, right } => Ok(Expression::BinaryOp {
                op,
                left: Box::new(left.substitute_subquery_results(values)?),
                right: Box::new(right.substitute_subquery_results(values)?),
            }),
            Expression::ExtractYear(arg) => Ok(Expression::ExtractYear(Box::new(
                arg.substitute_subquery_results(values)?,
            ))),
            Expression::Substring {
                input,
                start,
                length,
            } => Ok(Expression::Substring {
                input: Box::new(input.substitute_subquery_results(values)?),
                start,
                length,
            }),
            Expression::Cast { input, to } => Ok(Expression::Cast {
                input: Box::new(input.substitute_subquery_results(values)?),
                to,
            }),
            Expression::Function { id, args } => Ok(Expression::Function {
                id,
                args: args
                    .into_iter()
                    .map(|a| a.substitute_subquery_results(values))
                    .collect::<crate::common::Result<Vec<_>>>()?,
            }),
            Expression::Predicate(pred) => Ok(Expression::Predicate(Box::new(
                pred.substitute_subquery_results(values)?,
            ))),
            Expression::Case {
                branches,
                else_expr,
            } => {
                let branches = branches
                    .into_iter()
                    .map(|(pred, result)| {
                        Ok((
                            pred.substitute_subquery_results(values)?,
                            result.substitute_subquery_results(values)?,
                        ))
                    })
                    .collect::<crate::common::Result<Vec<_>>>()?;
                let else_expr = match else_expr {
                    Some(e) => Some(Box::new(e.substitute_subquery_results(values)?)),
                    None => None,
                };
                Ok(Expression::Case {
                    branches,
                    else_expr,
                })
            }
        }
    }

    /// Recursively substitute `OuterRef(k)` with `Literal(values[k])` (H4c) —
    /// the per-outer-row step the correlated evaluator runs on an inner template
    /// before planning it (the mirror of `substitute_subquery_results`, on the
    /// `OuterRef` namespace). Every other leaf passes through. An out-of-range
    /// `k` is an internal invariant break: the binder emits exactly
    /// `outer_cols.len()` distinct `OuterRef` indices and the evaluator supplies
    /// exactly that many values.
    pub fn substitute_outer_refs(self, values: &[Value]) -> crate::common::Result<Expression> {
        match self {
            Expression::OuterRef { slot: k, .. } => values
                .get(k)
                .cloned()
                .map(Expression::Literal)
                .ok_or_else(|| {
                    crate::common::Error::Internal(format!(
                        "OuterRef slot {} has no value (only {} supplied)",
                        k,
                        values.len()
                    ))
                }),
            // A nested `CorrelatedScalar` inside a correlated template would be a
            // SECOND correlation level — the binder rejects multi-level, so this
            // is unreachable; pass it through rather than mis-substituting.
            Expression::Literal(_)
            | Expression::Column(_)
            | Expression::Parameter(_)
            | Expression::TypedParameter { .. }
            | Expression::SubqueryResult(_)
            | Expression::CorrelatedScalar { .. } => Ok(self),
            Expression::BinaryOp { op, left, right } => Ok(Expression::BinaryOp {
                op,
                left: Box::new(left.substitute_outer_refs(values)?),
                right: Box::new(right.substitute_outer_refs(values)?),
            }),
            Expression::ExtractYear(arg) => Ok(Expression::ExtractYear(Box::new(
                arg.substitute_outer_refs(values)?,
            ))),
            Expression::Substring {
                input,
                start,
                length,
            } => Ok(Expression::Substring {
                input: Box::new(input.substitute_outer_refs(values)?),
                start,
                length,
            }),
            Expression::Cast { input, to } => Ok(Expression::Cast {
                input: Box::new(input.substitute_outer_refs(values)?),
                to,
            }),
            Expression::Function { id, args } => Ok(Expression::Function {
                id,
                args: args
                    .into_iter()
                    .map(|a| a.substitute_outer_refs(values))
                    .collect::<crate::common::Result<Vec<_>>>()?,
            }),
            Expression::Predicate(pred) => Ok(Expression::Predicate(Box::new(
                pred.substitute_outer_refs(values)?,
            ))),
            Expression::Case {
                branches,
                else_expr,
            } => {
                let branches = branches
                    .into_iter()
                    .map(|(pred, result)| {
                        Ok((
                            pred.substitute_outer_refs(values)?,
                            result.substitute_outer_refs(values)?,
                        ))
                    })
                    .collect::<crate::common::Result<Vec<_>>>()?;
                let else_expr = match else_expr {
                    Some(e) => Some(Box::new(e.substitute_outer_refs(values)?)),
                    None => None,
                };
                Ok(Expression::Case {
                    branches,
                    else_expr,
                })
            }
        }
    }

    /// Static result type of this expression over a row of
    /// `column_types` — MUST mirror `eval_binary_op` exactly, or the
    /// aggregate accumulator (picked from this type) diverges from the
    /// values the closure produces at runtime. `None` = not statically
    /// inferable (NULL literal, unsubstituted parameter, or a type
    /// combination `eval_binary_op` resolves to NULL).
    pub fn column_type(&self, column_types: &[ColumnType]) -> Option<ColumnType> {
        match self {
            // `Null` literal → None (it has no intrinsic type).
            Expression::Literal(v) => v.type_of(),
            Expression::Column(i) => column_types.get(*i).copied(),
            // Neither is statically typed: both are resolved to a `Literal`
            // (user binding / subquery result) before the plan is typed.
            // `CorrelatedScalar` (never a typed output — only a direct compare
            // operand, where narrowing tolerates `None`) joins them.
            Expression::Parameter(_)
            | Expression::SubqueryResult(_)
            | Expression::CorrelatedScalar { .. } => None,
            // The binder recorded the outer column's type.
            Expression::OuterRef { ty, .. } => Some(*ty),
            // The binder typed it from the operand beside it.
            Expression::TypedParameter { to, .. } => Some(*to),
            Expression::BinaryOp { op, left, right } => {
                // None propagates: a NULL-typed sub-expression makes the
                // whole result NULL, exactly as `eval_binary_op` does.
                let l = left.column_type(column_types)?;
                let r = right.column_type(column_types)?;
                infer_binary_op_type(*op, l, r)
            }
            // EXTRACT(YEAR FROM Date) is Int32; anything but a Date argument is
            // uninferable (`None`) — the binder turns that into a loud error at
            // its build sites, so this never silently mistypes an aggregate.
            Expression::ExtractYear(arg) => match arg.column_type(column_types) {
                Some(ColumnType::Date) => Some(ColumnType::Int32),
                _ => None,
            },
            // SUBSTRING over a Varchar/Char is a `Varchar` of AT MOST `length`
            // characters — the honest upper bound is `Varchar(length)` (a
            // shorter tail simply underfills it; the length is otherwise dynamic
            // and a `Value` can't recover it). Over anything else it is
            // uninferable (`None`), which the binder turns into a loud error at
            // bind, so a non-string SUBSTRING never silently mistypes an
            // aggregate / derived-column downstream.
            Expression::Substring { input, length, .. } => {
                match input.column_type(column_types) {
                    Some(ColumnType::Varchar(_)) | Some(ColumnType::Char(_)) => Some(
                        // Column lengths are `u16`; clamp the honest upper bound.
                        ColumnType::Varchar((*length).min(u16::MAX as usize) as u16),
                    ),
                    _ => None,
                }
            }
            // A cast's type is its target, whatever the input infers to.
            Expression::Cast { to, .. } => Some(*to),
            Expression::Function { id, args } => {
                let types: Vec<Option<ColumnType>> =
                    args.iter().map(|a| a.column_type(column_types)).collect();
                function::result_type(function::def_of(*id), &types)
                    .ok()
                    .flatten()
            }
            // A CASE has a single well-defined type only if the result
            // branches that CARRY a type (and the ELSE, when present) agree on
            // the SAME type — that type is the CASE's type. A bare NULL-literal
            // branch (`THEN NULL` / `ELSE NULL`) carries no type and is
            // SKIPPED, exactly like an implicit missing ELSE, so `… END` and
            // the semantically-identical `… ELSE NULL END` infer the same
            // type. Disagreement, an uninferable non-NULL branch (a parameter
            // result), or an all-NULL / no-typed-branch CASE is `None`.
            // The binder pre-coerces bare integer-literal branches toward the
            // non-literal branches' Decimal/Int32 type (see
            // `coerce_case_literal_branches`), so TPC-H's
            // `THEN price ELSE 0` unifies here rather than erroring. Predicate
            // conditions do not contribute to the result type.
            Expression::Predicate(_) => Some(ColumnType::Boolean),
            Expression::Case {
                branches,
                else_expr,
            } => {
                let mut result_ty: Option<ColumnType> = None;
                let results = branches
                    .iter()
                    .map(|(_, result)| result)
                    .chain(else_expr.as_deref());
                for result in results {
                    // RULE: a bare NULL literal contributes no type. Skipping
                    // it (rather than letting its `None` collapse the whole
                    // CASE through `?`) is what makes an explicit `ELSE NULL`
                    // type identically to an omitted ELSE. At least one
                    // non-NULL-literal branch is needed to type from; all-NULL
                    // leaves `result_ty` at `None`.
                    if matches!(result, Expression::Literal(Value::Null)) {
                        continue;
                    }
                    let ty = result.column_type(column_types)?;
                    match result_ty {
                        None => result_ty = Some(ty),
                        Some(existing) => result_ty = Some(unify_case_type(existing, ty)?),
                    }
                }
                result_ty
            }
        }
    }
}

/// Unify two CASE result-branch types into the CASE's type, or `None` when
/// they're incompatible.
///
/// NOTE (deviation from the "SAME type" spec, forced by Decimal reality):
/// two Decimals unify on SCALE alone, carrying the wider precision. A
/// `Value`'s precision is unknowable at runtime — `Value::type_of` reports
/// `MAX_COLUMN_PRECISION` — so the TPC-H `THEN price ELSE 0` shape mixes a column's
/// declared `Decimal{12,2}` with a literal's `Decimal{MAX_COLUMN_PRECISION,2}`.
/// Requiring precision equality would make every Decimal CASE-with-literal
/// uninferable. This mirrors `infer_binary_op_type`, which also unifies
/// Decimals by scale and ignores the peer's precision. Every other type
/// unifies by strict equality, except two Varchars (DB-22): they take the
/// longer length, as Postgres types such a CASE as `text`; a value of either
/// branch fits. Char keeps its length (a CASE over Chars of different
/// lengths, or a Char beside a Varchar, stays a recorded limitation).
fn unify_case_type(a: ColumnType, b: ColumnType) -> Option<ColumnType> {
    match (a, b) {
        (
            ColumnType::Decimal {
                precision: p1,
                scale: s1,
            },
            ColumnType::Decimal {
                precision: p2,
                scale: s2,
            },
        ) if s1 == s2 => Some(ColumnType::Decimal {
            precision: p1.max(p2),
            scale: s1,
        }),
        // An unconstrained numeric holds a decimal of any scale as it is
        // (DB-04), so a constrained branch's value needs no cast.
        (ColumnType::Numeric, ColumnType::Decimal { .. })
        | (ColumnType::Decimal { .. }, ColumnType::Numeric) => Some(ColumnType::Numeric),
        (ColumnType::Varchar(a), ColumnType::Varchar(b)) => Some(ColumnType::Varchar(a.max(b))),
        (x, y) if x == y => Some(x),
        _ => None,
    }
}

/// The mirror of `eval_binary_op`'s type resolution: the static result
/// type of `l op r`, or `None` for any operand pair `eval_binary_op`
/// resolves to `Value::Null` (scale-mismatched Decimal Add/Sub, or an
/// unsupported type combination).
fn infer_binary_op_type(op: BinaryOp, l: ColumnType, r: ColumnType) -> Option<ColumnType> {
    use ColumnType::*;
    match (l, r) {
        (Int32, Int32) => Some(Int32),
        (Int64, Int64) => Some(Int64),
        (
            Decimal {
                precision,
                scale: s1,
            },
            Decimal { scale: s2, .. },
        ) => decimal_op_type(op, precision, s1, s2),
        // Int promotes to a scale-0 Decimal at the decimal side's
        // precision (see `eval_binary_op`'s Int×Decimal arms).
        (Int32 | Int64, Decimal { precision, scale }) => decimal_op_type(op, precision, 0, scale),
        (Decimal { precision, scale }, Int32 | Int64) => decimal_op_type(op, precision, scale, 0),
        // float8 with any number is float8 (`eval_binary_op`'s float arms).
        (Float8, Int32 | Int64 | Decimal { .. } | Float8 | Numeric)
        | (Int32 | Int64 | Decimal { .. } | Numeric, Float8) => Some(Float8),
        // An unconstrained numeric with an integer or numeric stays one
        // (DB-04): each result value carries the scale its operation gives.
        (Numeric, Int32 | Int64 | Decimal { .. } | Numeric)
        | (Int32 | Int64 | Decimal { .. }, Numeric) => Some(Numeric),
        // Every other pair is NULL in `eval_binary_op`.
        _ => None,
    }
}

/// Decimal-op scale algebra (`s1` = left scale, `s2` = right scale,
/// `precision` from the left operand), an exact mirror of the runtime
/// `Decimal` methods:
/// - Add/Sub take the larger scale (DB-04: the runtime aligns the operands,
///   as Postgres; typed operands already share a scale after binding).
/// - Mul promotes, summing the operand scales. A sum past what a declared
///   column holds (`MAX_COLUMN_PRECISION`) types as a bare `Numeric`.
/// - Div is a bare `Numeric` (DB-46): Postgres' `select_div_scale` picks
///   the scale from the values, so no one column scale describes it.
fn decimal_op_type(op: BinaryOp, precision: u8, s1: u8, s2: u8) -> Option<ColumnType> {
    let scale = match op {
        BinaryOp::Add | BinaryOp::Sub => s1.max(s2),
        BinaryOp::Mul if s1 + s2 <= Decimal::MAX_COLUMN_PRECISION => s1 + s2,
        BinaryOp::Mul | BinaryOp::Div => return Some(ColumnType::Numeric),
    };
    Some(ColumnType::Decimal { precision, scale })
}

impl std::fmt::Display for Expression {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            // `c{i}` so a column reference can't be read as an integer
            // literal — `(c2 + 3)` distinguishes column 2 from the value 3.
            Expression::Column(i) => write!(f, "c{}", i),
            Expression::Literal(Value::Int32(n)) => write!(f, "{}", n),
            Expression::Literal(Value::Int64(n)) => write!(f, "{}", n),
            Expression::Literal(Value::Null) => write!(f, "NULL"),
            // Render a folded date as its source literal (`DATE 'YYYY-MM-DD'`)
            // so EXPLAIN over a bind-time-folded date is readable and pins the
            // exact folded day — the folding-proof the H3.2 slt gate asserts.
            Expression::Literal(Value::Date(days)) => {
                let (y, m, d) = crate::types::civil::ymd_from_days(*days);
                write!(f, "DATE '{y:04}-{m:02}-{d:02}'")
            }
            // `Value` has no `Display`; Debug is the honest fallback.
            Expression::Literal(v) => write!(f, "{:?}", v),
            // 1-based to match SQL's `$1` placeholder syntax.
            Expression::Parameter(i) | Expression::TypedParameter { index: i, .. } => {
                write!(f, "${}", i + 1)
            }
            // A scalar-subquery result slot: `subq{i}`, distinct from `$N` so
            // an EXPLAIN can tell a user parameter from a subquery placeholder.
            Expression::SubqueryResult(i) => write!(f, "subq{}", i),
            // A correlated outer-column reference (H4c): `outer{k}` (positional
            // into the outer form's `outer_cols`); a correlated scalar subquery:
            // `correlated{i}` (its `correlated_subqueries` slot).
            Expression::OuterRef { slot, .. } => write!(f, "outer{}", slot),
            Expression::CorrelatedScalar { subquery, .. } => write!(f, "correlated{}", subquery),
            Expression::BinaryOp { op, left, right } => {
                let symbol = match op {
                    BinaryOp::Add => '+',
                    BinaryOp::Sub => '-',
                    BinaryOp::Mul => '*',
                    BinaryOp::Div => '/',
                };
                write!(f, "({} {} {})", left, symbol, right)
            }
            Expression::ExtractYear(arg) => write!(f, "EXTRACT(YEAR FROM {})", arg),
            Expression::Substring {
                input,
                start,
                length,
            } => write!(f, "SUBSTRING({} FROM {} FOR {})", input, start, length),
            Expression::Cast { input, to } => write!(f, "CAST({} AS {:?})", input, to),
            Expression::Function { id, args } => {
                if let (FunctionId::ConcatOp, [l, r]) = (id, args.as_slice()) {
                    return write!(f, "({} || {})", l, r);
                }
                write!(f, "{}(", function::def_of(*id).name())?;
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{}", a)?;
                }
                write!(f, ")")
            }
            Expression::Predicate(_) => write!(f, "BOOLEAN(predicate)"),
            // `Predicate` has no `Display`, so we render a compact,
            // deterministic summary rather than the full WHEN/THEN tree:
            // the branch count plus an `, else` marker when an ELSE is
            // present — enough to identify the CASE in an EXPLAIN label.
            Expression::Case {
                branches,
                else_expr,
            } => {
                let else_marker = if else_expr.is_some() { ", else" } else { "" };
                write!(f, "CASE({} branches{})", branches.len(), else_marker)
            }
        }
    }
}

impl Predicate {
    /// Recursively substitute parameters in nested expressions.
    pub fn substitute_params(self, params: &[Value]) -> crate::common::Result<Predicate> {
        match self {
            Predicate::Compare { op, left, right } => Ok(Predicate::Compare {
                op,
                left: left.substitute_params(params)?,
                right: right.substitute_params(params)?,
            }),
            Predicate::And(a, b) => Ok(Predicate::And(
                Box::new(a.substitute_params(params)?),
                Box::new(b.substitute_params(params)?),
            )),
            Predicate::Or(a, b) => Ok(Predicate::Or(
                Box::new(a.substitute_params(params)?),
                Box::new(b.substitute_params(params)?),
            )),
            Predicate::Not(p) => Ok(Predicate::Not(Box::new(p.substitute_params(params)?))),
            Predicate::Like { expr, pattern } => Ok(Predicate::Like {
                expr: expr.substitute_params(params)?,
                pattern,
            }),
            Predicate::IsNull(expr) => Ok(Predicate::IsNull(expr.substitute_params(params)?)),
            // The probe expression may carry parameters (an uncorrelated
            // subquery is a statement constant, but its LHS can be `$1 IN
            // (…)`); the `subquery` index and the inner plan are untouched —
            // the inner query is a separate statement, substituted when it
            // is itself executed.
            Predicate::InSubquery {
                expr,
                subquery,
                negated,
            } => Ok(Predicate::InSubquery {
                expr: match expr {
                    Some(e) => Some(e.substitute_params(params)?),
                    None => None,
                },
                subquery,
                negated,
            }),
            // A correlated EXISTS (H4c) carries no user-parameter operand — the
            // subquery index, outer columns, and inner template are resolved per
            // outer row by the correlated evaluator; carry it through untouched.
            Predicate::CorrelatedExists {
                subquery,
                outer_cols,
                negated,
            } => Ok(Predicate::CorrelatedExists {
                subquery,
                outer_cols,
                negated,
            }),
        }
    }

    /// Recursively substitute scalar-subquery result slots in nested
    /// expressions (see `Expression::substitute_subquery_results`). The probe
    /// of an `InSubquery` may itself carry a `SubqueryResult`; the subquery
    /// index and inner plan are untouched.
    pub fn substitute_subquery_results(self, values: &[Value]) -> crate::common::Result<Predicate> {
        match self {
            Predicate::Compare { op, left, right } => Ok(Predicate::Compare {
                op,
                left: left.substitute_subquery_results(values)?,
                right: right.substitute_subquery_results(values)?,
            }),
            Predicate::And(a, b) => Ok(Predicate::And(
                Box::new(a.substitute_subquery_results(values)?),
                Box::new(b.substitute_subquery_results(values)?),
            )),
            Predicate::Or(a, b) => Ok(Predicate::Or(
                Box::new(a.substitute_subquery_results(values)?),
                Box::new(b.substitute_subquery_results(values)?),
            )),
            Predicate::Not(p) => Ok(Predicate::Not(Box::new(
                p.substitute_subquery_results(values)?,
            ))),
            Predicate::Like { expr, pattern } => Ok(Predicate::Like {
                expr: expr.substitute_subquery_results(values)?,
                pattern,
            }),
            Predicate::IsNull(expr) => {
                Ok(Predicate::IsNull(expr.substitute_subquery_results(values)?))
            }
            Predicate::InSubquery {
                expr,
                subquery,
                negated,
            } => Ok(Predicate::InSubquery {
                expr: match expr {
                    Some(e) => Some(e.substitute_subquery_results(values)?),
                    None => None,
                },
                subquery,
                negated,
            }),
            // Correlated EXISTS (H4c) carries no scalar-subquery slot; untouched.
            Predicate::CorrelatedExists {
                subquery,
                outer_cols,
                negated,
            } => Ok(Predicate::CorrelatedExists {
                subquery,
                outer_cols,
                negated,
            }),
        }
    }

    /// Recursively substitute `OuterRef(k)` with `Literal(values[k])` (H4c) in
    /// nested expressions — the per-outer-row step the correlated evaluator runs
    /// on an inner template's predicates before planning. A nested
    /// `CorrelatedExists` would be a second correlation level (binder-rejected),
    /// so it is carried through, not descended into.
    pub fn substitute_outer_refs(self, values: &[Value]) -> crate::common::Result<Predicate> {
        match self {
            Predicate::Compare { op, left, right } => Ok(Predicate::Compare {
                op,
                left: left.substitute_outer_refs(values)?,
                right: right.substitute_outer_refs(values)?,
            }),
            Predicate::And(a, b) => Ok(Predicate::And(
                Box::new(a.substitute_outer_refs(values)?),
                Box::new(b.substitute_outer_refs(values)?),
            )),
            Predicate::Or(a, b) => Ok(Predicate::Or(
                Box::new(a.substitute_outer_refs(values)?),
                Box::new(b.substitute_outer_refs(values)?),
            )),
            Predicate::Not(p) => Ok(Predicate::Not(Box::new(p.substitute_outer_refs(values)?))),
            Predicate::Like { expr, pattern } => Ok(Predicate::Like {
                expr: expr.substitute_outer_refs(values)?,
                pattern,
            }),
            Predicate::IsNull(expr) => Ok(Predicate::IsNull(expr.substitute_outer_refs(values)?)),
            Predicate::InSubquery {
                expr,
                subquery,
                negated,
            } => Ok(Predicate::InSubquery {
                expr: match expr {
                    Some(e) => Some(e.substitute_outer_refs(values)?),
                    None => None,
                },
                subquery,
                negated,
            }),
            Predicate::CorrelatedExists {
                subquery,
                outer_cols,
                negated,
            } => Ok(Predicate::CorrelatedExists {
                subquery,
                outer_cols,
                negated,
            }),
        }
    }
}

/// The statement-global slice a runtime subquery slot indexes: the IN/EXISTS
/// sets (`Predicate::InSubquery`) or the correlated evaluators
/// (`Predicate::CorrelatedExists`, `Expression::CorrelatedScalar`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubquerySlice {
    InSets,
    Correlated,
}

impl Expression {
    /// Call `f` on every `Column(i)` read in this expression, so a caller can
    /// list the columns it reads and renumber them (DB-93). It does NOT visit
    /// the `outer_cols` of a correlated form: those index the tuple too, so
    /// a caller must refuse an expression for which `expr_contains_correlated`
    /// holds.
    pub fn for_each_column(&mut self, f: &mut dyn FnMut(&mut usize)) {
        match self {
            Expression::Column(index) => f(index),
            Expression::Literal(_)
            | Expression::Parameter(_)
            | Expression::TypedParameter { .. }
            | Expression::SubqueryResult(_)
            | Expression::OuterRef { .. }
            | Expression::CorrelatedScalar { .. } => {}
            Expression::BinaryOp { left, right, .. } => {
                left.for_each_column(f);
                right.for_each_column(f);
            }
            Expression::ExtractYear(input)
            | Expression::Substring { input, .. }
            | Expression::Cast { input, .. } => input.for_each_column(f),
            Expression::Function { args, .. } => args.iter_mut().for_each(|a| a.for_each_column(f)),
            Expression::Predicate(p) => p.for_each_column(f),
            Expression::Case {
                branches,
                else_expr,
            } => {
                for (condition, result) in branches {
                    condition.for_each_column(f);
                    result.for_each_column(f);
                }
                if let Some(e) = else_expr {
                    e.for_each_column(f);
                }
            }
        }
    }

    /// Call `f` on every runtime subquery slot in this expression, so the
    /// session can renumber a derived plan's slots into the statement-global
    /// slices. Scalar slots (`SubqueryResult`) are per-Select and baked to
    /// literals before this runs, so they are not visited.
    pub fn for_each_subquery_slot(&mut self, f: &mut dyn FnMut(SubquerySlice, &mut usize)) {
        match self {
            Expression::CorrelatedScalar { subquery, .. } => f(SubquerySlice::Correlated, subquery),
            Expression::Literal(_)
            | Expression::Column(_)
            | Expression::Parameter(_)
            | Expression::TypedParameter { .. }
            | Expression::SubqueryResult(_)
            | Expression::OuterRef { .. } => {}
            Expression::BinaryOp { left, right, .. } => {
                left.for_each_subquery_slot(f);
                right.for_each_subquery_slot(f);
            }
            Expression::ExtractYear(input)
            | Expression::Substring { input, .. }
            | Expression::Cast { input, .. } => input.for_each_subquery_slot(f),
            Expression::Function { args, .. } => {
                args.iter_mut().for_each(|a| a.for_each_subquery_slot(f))
            }
            Expression::Predicate(p) => p.for_each_subquery_slot(f),
            Expression::Case {
                branches,
                else_expr,
            } => {
                for (condition, result) in branches {
                    condition.for_each_subquery_slot(f);
                    result.for_each_subquery_slot(f);
                }
                if let Some(e) = else_expr {
                    e.for_each_subquery_slot(f);
                }
            }
        }
    }
}

impl Predicate {
    /// Call `f` on every `Column(i)` read in this predicate; see
    /// `Expression::for_each_column`.
    pub fn for_each_column(&mut self, f: &mut dyn FnMut(&mut usize)) {
        match self {
            Predicate::Compare { left, right, .. } => {
                left.for_each_column(f);
                right.for_each_column(f);
            }
            Predicate::And(a, b) | Predicate::Or(a, b) => {
                a.for_each_column(f);
                b.for_each_column(f);
            }
            Predicate::Not(p) => p.for_each_column(f),
            Predicate::Like { expr, .. } | Predicate::IsNull(expr) => expr.for_each_column(f),
            Predicate::InSubquery { expr, .. } => {
                if let Some(e) = expr {
                    e.for_each_column(f);
                }
            }
            Predicate::CorrelatedExists { .. } => {}
        }
    }

    /// Call `f` on every runtime subquery slot in this predicate; see
    /// `Expression::for_each_subquery_slot`.
    pub fn for_each_subquery_slot(&mut self, f: &mut dyn FnMut(SubquerySlice, &mut usize)) {
        match self {
            Predicate::Compare { left, right, .. } => {
                left.for_each_subquery_slot(f);
                right.for_each_subquery_slot(f);
            }
            Predicate::And(a, b) | Predicate::Or(a, b) => {
                a.for_each_subquery_slot(f);
                b.for_each_subquery_slot(f);
            }
            Predicate::Not(p) => p.for_each_subquery_slot(f),
            Predicate::Like { expr, .. } | Predicate::IsNull(expr) => {
                expr.for_each_subquery_slot(f)
            }
            Predicate::InSubquery { expr, subquery, .. } => {
                if let Some(e) = expr {
                    e.for_each_subquery_slot(f);
                }
                f(SubquerySlice::InSets, subquery);
            }
            Predicate::CorrelatedExists { subquery, .. } => f(SubquerySlice::Correlated, subquery),
        }
    }
}

/// Does `predicate` carry a correlated form (H4c) — a `CorrelatedExists`, or a
/// `CorrelatedScalar` operand nested anywhere within it (including inside a CASE
/// arm of a compare operand)? Drives per-`Filter` compile routing in the
/// executor builders: a plain predicate in a correlated statement compiles the
/// faultless plain path instead of locking a never-written fault mutex per row.
/// Full recursion over BOTH the predicate tree and its expression operands.
pub(crate) fn contains_correlated(predicate: &Predicate) -> bool {
    match predicate {
        Predicate::CorrelatedExists { .. } => true,
        Predicate::Compare { left, right, .. } => {
            expr_contains_correlated(left) || expr_contains_correlated(right)
        }
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            contains_correlated(a) || contains_correlated(b)
        }
        Predicate::Not(p) => contains_correlated(p),
        Predicate::Like { expr, .. } => expr_contains_correlated(expr),
        Predicate::IsNull(expr) => expr_contains_correlated(expr),
        // An uncorrelated IN/EXISTS is not itself a correlated form; its probe
        // expression could still hide a correlated scalar, so recurse into it.
        Predicate::InSubquery { expr, .. } => expr.as_ref().is_some_and(expr_contains_correlated),
    }
}

/// Does `expr` carry a `CorrelatedScalar` anywhere within it (H4c)? Recurses
/// through arithmetic, EXTRACT, and BOTH the branch predicates and results of a
/// CASE — the exhaustive walk `contains_correlated` needs on compare operands.
pub(crate) fn expr_contains_correlated(expr: &Expression) -> bool {
    match expr {
        Expression::CorrelatedScalar { .. } => true,
        Expression::Literal(_)
        | Expression::Column(_)
        | Expression::Parameter(_)
        | Expression::TypedParameter { .. }
        | Expression::SubqueryResult(_)
        | Expression::OuterRef { .. } => false,
        Expression::BinaryOp { left, right, .. } => {
            expr_contains_correlated(left) || expr_contains_correlated(right)
        }
        Expression::ExtractYear(arg) => expr_contains_correlated(arg),
        Expression::Cast { input, .. } => expr_contains_correlated(input),
        Expression::Function { args, .. } => args.iter().any(expr_contains_correlated),
        Expression::Predicate(pred) => contains_correlated(pred),
        Expression::Substring { input, .. } => expr_contains_correlated(input),
        Expression::Case {
            branches,
            else_expr,
        } => {
            branches
                .iter()
                .any(|(pred, result)| contains_correlated(pred) || expr_contains_correlated(result))
                || else_expr.as_deref().is_some_and(expr_contains_correlated)
        }
    }
}

/// Char-correct SQL `SUBSTRING(s FROM start FOR length)`: `start` is 1-based
/// (the binder guarantees `start >= 1`); take up to `length` characters from
/// there. A `start` past the end yields the empty string, and a `length`
/// running past the end is clamped by `take` (a short tail is fine). Slices by
/// `chars()`, never bytes, so multi-byte input is honest (the LIKE lesson).
fn substring_chars(s: &str, start: usize, length: usize) -> String {
    // Hard assert (not debug): `start - 1` below would wrap silently in release
    // on a corrupt `start == 0`. This runs per row, but `start` is a
    // compile-time-constant `usize` captured by the closure (a literal the
    // binder proved `>= 1`), so it is a cheap constant check — crash-on-
    // corruption is the right call at this cost profile.
    assert!(start >= 1, "SUBSTRING start is 1-based (binder-guaranteed)");
    // 1-based → 0-based character offset.
    let begin = start - 1;
    s.chars().skip(begin).take(length).collect()
}

impl Predicate {
    /// Compile to a `WHERE`-semantics closure: the row passes only when
    /// the predicate evaluates to TRUE — UNKNOWN and FALSE both drop it.
    /// No subquery sets — used by the many call sites (and tests) whose
    /// predicates carry no `InSubquery`. A predicate that DOES carry one
    /// must go through `compile_with_subqueries`.
    pub fn compile(self) -> Box<dyn Fn(&Tuple) -> bool + Send> {
        self.compile_with_subqueries(&[])
    }

    /// Like `compile`, but with the statement's materialized subquery sets
    /// available so an `InSubquery` leaf can capture its set. The executor
    /// builders (Volcano + Push) call this for every `Filter` whose statement
    /// carries no correlated subquery. A fresh (unused) fault cell is threaded —
    /// the non-correlated arms never touch it.
    pub fn compile_with_subqueries(
        self,
        subqueries: &[InSubquerySet],
    ) -> Box<dyn Fn(&Tuple) -> bool + Send> {
        let fault = new_correlated_fault();
        let f = self.compile_3vl(subqueries, &[], &fault);
        Box::new(move |t| f(t) == Some(true))
    }

    /// Like `compile_with_subqueries`, but with the statement's correlated
    /// evaluators and a shared fault cell threaded (H4c). The `Filter` build
    /// site uses this whenever the statement carries correlated subqueries; the
    /// same `fault` cell is handed to the operator, which surfaces any recorded
    /// fault loudly after each predicate call.
    pub fn compile_correlated(
        self,
        subqueries: &[InSubquerySet],
        correlated: &[CorrelatedEvaluator],
        fault: &CorrelatedFault,
    ) -> Box<dyn Fn(&Tuple) -> bool + Send> {
        let f = self.compile_3vl(subqueries, correlated, fault);
        Box::new(move |t| f(t) == Some(true))
    }

    /// Kleene three-valued compilation: `None` is UNKNOWN. The collapse
    /// to two values happens once, at the `WHERE` boundary in `compile` —
    /// never inside the tree, where `NOT` would invert a premature
    /// collapse into a wrong answer. `subqueries` are the statement's
    /// materialized `InSubquery` sets; `correlated` its per-row correlated
    /// evaluators; `fault` the shared cell a correlated evaluation records into
    /// (all empty / unused for a plain predicate).
    fn compile_3vl(
        self,
        subqueries: &[InSubquerySet],
        correlated: &[CorrelatedEvaluator],
        fault: &CorrelatedFault,
    ) -> Predicate3VL {
        match self {
            Predicate::Compare { op, left, right } => {
                // Operands may hold a `CorrelatedScalar` (H4c) at any depth.
                let l = left.compile_with(subqueries, correlated, fault);
                let r = right.compile_with(subqueries, correlated, fault);
                Box::new(move |t| eval_compare(op, &l(t), &r(t)))
            }
            Predicate::And(a, b) => {
                let a = a.compile_3vl(subqueries, correlated, fault);
                let b = b.compile_3vl(subqueries, correlated, fault);
                // Kleene AND: FALSE dominates (short-circuit), UNKNOWN
                // contaminates everything except FALSE.
                Box::new(move |t| {
                    let av = a(t);
                    if av == Some(false) {
                        return Some(false);
                    }
                    match (av, b(t)) {
                        (_, Some(false)) => Some(false),
                        (Some(true), Some(true)) => Some(true),
                        _ => None,
                    }
                })
            }
            Predicate::Or(a, b) => {
                let a = a.compile_3vl(subqueries, correlated, fault);
                let b = b.compile_3vl(subqueries, correlated, fault);
                // Kleene OR: TRUE dominates (short-circuit), UNKNOWN
                // contaminates everything except TRUE.
                Box::new(move |t| {
                    let av = a(t);
                    if av == Some(true) {
                        return Some(true);
                    }
                    match (av, b(t)) {
                        (_, Some(true)) => Some(true),
                        (Some(false), Some(false)) => Some(false),
                        _ => None,
                    }
                })
            }
            Predicate::Not(p) => {
                let p = p.compile_3vl(subqueries, correlated, fault);
                // NOT UNKNOWN = UNKNOWN — the case that forces real 3VL.
                Box::new(move |t| p(t).map(|b| !b))
            }
            Predicate::Like { expr, pattern } => {
                let e = expr.compile_with(subqueries, correlated, fault);
                // Compile the glob pattern ONCE into segments; matching is
                // then a bounded scan per row (no per-row pattern parsing,
                // no exponential backtracking — see `like_match`).
                let segments = compile_like_pattern(&pattern);
                Box::new(move |t| match e(t) {
                    // Char and Varchar are one string domain (see `compare_sql`).
                    Value::Varchar(s) | Value::Char(s) => Some(like_match(&segments, &s)),
                    // NULL LIKE anything is UNKNOWN.
                    Value::Null => None,
                    // The binder proves the operand is Varchar/Char, so this
                    // is unreachable; keep the closure total as UNKNOWN rather
                    // than silently matching a non-string value.
                    _ => None,
                })
            }
            Predicate::IsNull(expr) => {
                let e = expr.compile_with(subqueries, correlated, fault);
                // ALWAYS Some(bool): IS NULL is the one predicate that turns a
                // NULL into a definite truth value instead of UNKNOWN.
                Box::new(move |t| Some(matches!(e(t), Value::Null)))
            }
            Predicate::InSubquery {
                expr,
                subquery,
                negated,
            } => {
                // Capture this leaf's materialized set at build time.
                // Binder-established invariant: the statement's `InSubquery`
                // sets are threaded whenever an `InSubquery` leaf is present, so
                // `subqueries[subquery]` MUST resolve. A missing slot is
                // corruption (a stray `InSubquery` reached the zero-arg
                // `compile`) — crash rather than silently treat it as an empty
                // set and drop every row in release (mirrors the
                // `CorrelatedExists` arm below).
                let set = subqueries.get(subquery).cloned().unwrap_or_else(|| {
                    unreachable!("InSubquery slot {subquery} has no materialized set")
                });
                match expr {
                    // `[NOT] EXISTS`: a statement constant — true iff the
                    // subquery produced a row. `negated` flips it; never
                    // UNKNOWN.
                    None => {
                        let result = Some(set.nonempty != negated);
                        Box::new(move |_t| result)
                    }
                    // `[NOT] IN`: NULL-aware 3VL per row (see `eval_in`).
                    Some(e) => {
                        let e = e.compile_with(subqueries, correlated, fault);
                        Box::new(move |t| eval_in(&e(t), &set, negated))
                    }
                }
            }
            Predicate::CorrelatedExists {
                subquery,
                outer_cols,
                negated,
            } => {
                // Per outer row: extract the correlated columns, run the inner
                // template (capped at LIMIT 1 by the binder), and test nonempty.
                // Binder-established invariant: the statement's correlated
                // evaluators are threaded whenever a `CorrelatedExists` is present,
                // so `correlated[subquery]` MUST resolve. A missing evaluator is
                // corruption (a stray `CorrelatedExists` reached a plain compile) —
                // crash rather than silently drop every row in release.
                let eval = correlated.get(subquery).cloned().unwrap_or_else(|| {
                    unreachable!(
                        "CorrelatedExists slot {subquery} has no evaluator — the correlated \
                         evaluators must be threaded to compile a correlated predicate"
                    )
                });
                let fault = fault.clone();
                Box::new(move |t| {
                    let values: Vec<Value> = outer_cols.iter().map(|&c| t[c].clone()).collect();
                    match eval(&values) {
                        // Nonempty == "a row exists"; `negated` flips it. Never
                        // UNKNOWN — EXISTS is always determinate (mirrors the
                        // uncorrelated `set.nonempty != negated`).
                        Ok(rows) => {
                            let nonempty = !rows.is_empty();
                            Some(nonempty != negated)
                        }
                        // Fault recorded; the operator surfaces it. Drop the row
                        // meanwhile (the sentinel never reaches output).
                        Err(e) => {
                            record_correlated_fault(&fault, e);
                            None
                        }
                    }
                })
            }
        }
    }
}

/// NULL-aware `IN` / `NOT IN` under Kleene 3VL. Let `p = probe`:
/// - set is EMPTY (no rows at all) → FALSE, vacuously, for EVERY `p` —
///   a NULL `p` included. There is nothing `p` could equal, so membership is
///   a determinate FALSE (and `NOT IN` a determinate TRUE), never UNKNOWN.
///   This arm MUST precede the NULL-probe check: SQL makes `x IN (empty)`
///   FALSE and `x NOT IN (empty)` TRUE even when `x` is NULL (vacuous truth;
///   Postgres agrees). Falling into the NULL-probe arm first would wrongly
///   report UNKNOWN and drop a NULL row from a `NOT IN (empty)`.
/// - `p` is NULL → UNKNOWN (a NULL never equals or not-equals anything).
/// - `p` ∈ set → TRUE.
/// - `p` ∉ set → UNKNOWN when the set held a NULL (`p` MIGHT equal that
///   unknown value), else FALSE.
///
/// `NOT IN` is the Kleene negation of that (`Some(b)` → `Some(!b)`, UNKNOWN
/// stays UNKNOWN). Two pinned consequences fall straight out: `x NOT IN
/// (subquery yielding a NULL)` is UNKNOWN for every `x` → zero rows, and
/// `NOT IN` over an EMPTY set is TRUE for every `x` (NULL included) → all rows.
fn eval_in(probe: &Value, set: &InSubquerySet, negated: bool) -> Option<bool> {
    let raw = if !set.nonempty {
        // Vacuous truth: empty-set membership is a determinate FALSE for every
        // probe (see the doc comment) — checked before the NULL-probe arm on
        // purpose, so a NULL probe over an empty set is FALSE, not UNKNOWN.
        Some(false)
    } else if matches!(probe, Value::Null) {
        None
    } else if set.values.contains(&probe.join_key_normalized()) {
        Some(true)
    } else if set.has_null {
        None
    } else {
        Some(false)
    };
    if negated {
        raw.map(|b| !b)
    } else {
        raw
    }
}

// ===========================================================================
// LIKE pattern matching
// ===========================================================================

/// One position of a compiled LIKE segment: a literal character to match
/// exactly, or `_` (matches any single character).
#[derive(Debug, Clone, Copy)]
enum PatChar {
    Lit(char),
    AnyOne,
}

/// Split a LIKE pattern on `%` into fixed-width segments, translating each
/// `_` to `AnyOne` and every other character to a literal. The number of
/// segments is `(count of '%') + 1`, so `%abc%` → `["", "abc", ""]` and a
/// pattern with no `%` yields a single segment. `%` runs collapse naturally
/// (an empty segment between two `%`s matches trivially).
fn compile_like_pattern(pattern: &str) -> Vec<Vec<PatChar>> {
    let mut segments = Vec::new();
    let mut current = Vec::new();
    for ch in pattern.chars() {
        match ch {
            '%' => segments.push(std::mem::take(&mut current)),
            '_' => current.push(PatChar::AnyOne),
            other => current.push(PatChar::Lit(other)),
        }
    }
    segments.push(current);
    segments
}

/// Does `text` match the compiled LIKE `segments`?
///
/// Algorithm (bounded, no backtracking): a pattern `s0 % s1 % … % sk` means
/// "starts with `s0`, ends with `sk`, and contains `s1 … s_{k-1}` in order,
/// with any characters (including none) between them". With `n = segments`:
///
/// - `n == 1` (no `%`): the whole text must equal the single fixed-width
///   segment (same length, char-by-char with `_` wildcards).
/// - `n >= 2`: the first segment is anchored at the start and the last at
///   the end; each middle segment is found at its LEFTMOST occurrence at or
///   after the running cursor. Leftmost-greedy is correct here because the
///   segments are order-preserving and non-overlapping — taking the earliest
///   match for an earlier segment only leaves MORE room for later ones, so
///   it never rejects a matchable string. Each `find` scans the text once,
///   giving O(pattern_len · text_len) worst case with a fixed upper bound.
fn like_match(segments: &[Vec<PatChar>], text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let n = segments.len();
    debug_assert!(n >= 1, "compile_like_pattern always yields >= 1 segment");

    // No `%`: the pattern is a single fixed-width template for the whole text.
    if n == 1 {
        return segments[0].len() == chars.len() && segment_matches_at(&segments[0], &chars, 0);
    }

    // Prefix (segment 0) anchored at the start.
    let prefix = &segments[0];
    if !segment_matches_at(prefix, &chars, 0) {
        return false;
    }
    let mut cursor = prefix.len();

    // Suffix (last segment) anchored at the end. `checked_sub` fails when the
    // suffix is longer than the text; the prefix/suffix must not overlap.
    let suffix = &segments[n - 1];
    let suffix_start = match chars.len().checked_sub(suffix.len()) {
        Some(start) => start,
        None => return false,
    };
    if suffix_start < cursor {
        return false;
    }
    if !segment_matches_at(suffix, &chars, suffix_start) {
        return false;
    }

    // Middle segments float between the cursor and the suffix, matched in
    // order at their leftmost feasible position.
    for seg in &segments[1..n - 1] {
        match find_segment(seg, &chars, cursor, suffix_start) {
            Some(pos) => cursor = pos + seg.len(),
            None => return false,
        }
    }
    true
}

/// Does `seg` match `chars[start..start + seg.len()]` exactly (with `_`
/// wildcards)? False when the segment would run past the end of `chars`.
fn segment_matches_at(seg: &[PatChar], chars: &[char], start: usize) -> bool {
    if start + seg.len() > chars.len() {
        return false;
    }
    seg.iter().enumerate().all(|(i, pat)| match pat {
        PatChar::Lit(c) => chars[start + i] == *c,
        PatChar::AnyOne => true,
    })
}

/// Leftmost start position in `[from, end_bound]` where `seg` fully matches
/// without running past `end_bound`. An empty segment matches at `from`.
fn find_segment(seg: &[PatChar], chars: &[char], from: usize, end_bound: usize) -> Option<usize> {
    // The last position the segment can start at and still end by `end_bound`.
    let last_start = end_bound.checked_sub(seg.len())?;
    let mut start = from;
    while start <= last_start {
        if segment_matches_at(seg, chars, start) {
            return Some(start);
        }
        start += 1;
    }
    None
}

fn lookup_parameter(index: usize, params: &[Value]) -> crate::common::Result<Value> {
    params.get(index).cloned().ok_or_else(|| {
        Error::SqlParse(format!(
            "prepared statement: parameter ${} not bound (only {} provided)",
            index + 1,
            params.len()
        ))
    })
}

/// NULL-propagating arithmetic on `Value`. A NULL operand gives NULL. Every
/// other failure (integer overflow, division by zero, decimal overflow, an
/// operand pair the binder should have made equal) is an ERROR, parked with
/// `record_cast_fault` like a failing CAST (closures are infallible; the model
/// raises the fault after the statement), as Postgres does. The closure then
/// yields NULL, which the statement never returns.
///
/// The number type rule (DB-01b) makes the binder cast both operands to one
/// type, so the only pairs that reach here are the equal integer widths and
/// the Decimal / Int pairs `infer_binary_op_type` lists.
fn eval_binary_op(op: BinaryOp, l: Value, r: Value) -> Value {
    if matches!(l, Value::Null) || matches!(r, Value::Null) {
        return Value::Null;
    }
    let result = match (l, r) {
        (Value::Int32(a), Value::Int32(b)) => int_op(op, i64::from(a), i64::from(b), "integer")
            .and_then(|n| i32::try_from(n).map_err(|_| out_of_range("integer")))
            .map(Value::Int32),
        (Value::Int64(a), Value::Int64(b)) => int_op(op, a, b, "bigint").map(Value::Int64),
        // Decimal × Decimal — uses the type's checked arithmetic.
        (Value::Decimal(a), Value::Decimal(b)) => apply_decimal_op(op, &a, &b),
        // Int * Decimal (and symmetric) — TPC-C NewOrder needs this for
        // `ol_amount = ol_quantity * i_price`. The Int promotes to a scale-0
        // Decimal so MUL produces the right sum-of-scales result; the binder
        // casts the Int to the Decimal's scale for ADD/SUB (equal scales).
        (Value::Int32(a), Value::Decimal(b)) => {
            apply_decimal_op(op, &Decimal::from_i64_with_scale(i64::from(a), 0), &b)
        }
        (Value::Int64(a), Value::Decimal(b)) => {
            apply_decimal_op(op, &Decimal::from_i64_with_scale(a, 0), &b)
        }
        (Value::Decimal(a), Value::Int32(b)) => {
            apply_decimal_op(op, &a, &Decimal::from_i64_with_scale(i64::from(b), 0))
        }
        (Value::Decimal(a), Value::Int64(b)) => {
            apply_decimal_op(op, &a, &Decimal::from_i64_with_scale(b, 0))
        }
        (Value::Float8(a), Value::Float8(b)) => float8_op(op, a.0, b.0),
        // A float beside an integer or numeric whose type was known only at
        // run time (a subquery result): Postgres converts it to float8.
        (Value::Float8(a), other @ (Value::Int32(_) | Value::Int64(_) | Value::Decimal(_))) => {
            float8_op(op, a.0, other.as_f64().expect("a number"))
        }
        (other @ (Value::Int32(_) | Value::Int64(_) | Value::Decimal(_)), Value::Float8(b)) => {
            float8_op(op, other.as_f64().expect("a number"), b.0)
        }
        (l, r) => Err(Error::Internal(format!(
            "arithmetic on {:?} and {:?}: the binder must give both operands one type",
            l.type_of(),
            r.type_of()
        ))),
    };
    result.unwrap_or_else(|err| {
        record_cast_fault(err);
        Value::Null
    })
}

/// IEEE float8 arithmetic with Postgres' checks (`float.c`): dividing by zero
/// is an error unless the dividend is NaN; a result that becomes infinite
/// from finite operands is `value out of range: overflow`; a `*` or `/`
/// result of zero from nonzero (and, for `/`, finite-divisor) operands is
/// `value out of range: underflow`. Infinities and NaN otherwise propagate.
pub(crate) fn float8_op(op: BinaryOp, a: f64, b: f64) -> Result<Value> {
    if op == BinaryOp::Div && b == 0.0 && !a.is_nan() {
        return Err(division_by_zero());
    }
    let result = match op {
        BinaryOp::Add => a + b,
        BinaryOp::Sub => a - b,
        BinaryOp::Mul => a * b,
        BinaryOp::Div => a / b,
    };
    let finite_operands = match op {
        BinaryOp::Div => !a.is_infinite(),
        _ => !a.is_infinite() && !b.is_infinite(),
    };
    if result.is_infinite() && finite_operands {
        return Err(Error::NumericOverflow(
            "value out of range: overflow".into(),
        ));
    }
    let underflow = match op {
        BinaryOp::Mul => result == 0.0 && a != 0.0 && b != 0.0,
        BinaryOp::Div => result == 0.0 && a != 0.0 && !b.is_infinite(),
        BinaryOp::Add | BinaryOp::Sub => false,
    };
    if underflow {
        return Err(Error::NumericOverflow(
            "value out of range: underflow".into(),
        ));
    }
    Ok(Value::Float8(crate::types::Float8(result)))
}

/// Checked integer arithmetic in `i64`. `type_name` names the Postgres result
/// type in the overflow error; an `integer` caller narrows the result itself.
/// Division truncates toward zero (Rust's `/`), as Postgres.
fn int_op(op: BinaryOp, a: i64, b: i64, type_name: &str) -> Result<i64> {
    let result = match op {
        BinaryOp::Add => a.checked_add(b),
        BinaryOp::Sub => a.checked_sub(b),
        BinaryOp::Mul => a.checked_mul(b),
        BinaryOp::Div if b == 0 => return Err(division_by_zero()),
        // i64::MIN / -1 is the one overflowing quotient.
        BinaryOp::Div => a.checked_div(b),
    };
    result.ok_or_else(|| out_of_range(type_name))
}

/// Dispatch the four arithmetic ops to `Decimal`'s checked methods. An error
/// (scale mismatch, overflow, division by zero) is returned for the caller to
/// park as a fault.
fn apply_decimal_op(op: BinaryOp, a: &Decimal, b: &Decimal) -> Result<Value> {
    // Postgres adds and subtracts at the larger scale. Two values of one
    // constrained type already share a scale (the binder aligns them), so
    // this widens only an unconstrained numeric's value (DB-04).
    let aligned = || align_scales(a, b);
    let result = match op {
        BinaryOp::Add => aligned().and_then(|(a, b)| a.add(&b)),
        BinaryOp::Sub => aligned().and_then(|(a, b)| a.sub(&b)),
        BinaryOp::Mul => a.mul(b),
        BinaryOp::Div => a.div(b),
    };
    result.map(Value::Decimal)
}

/// Three-valued comparison over the canonical `Value::compare_sql` —
/// the single comparator Sort, MIN/MAX, and join-key matching share, so
/// every execution strategy answers comparisons identically. `None` is
/// UNKNOWN: a NULL operand, or a type pair no value coercion can relate
/// (Int vs Varchar). Covers the full orderable matrix — Int32↔Int64,
/// Int↔Decimal, cross-scale Decimal, Varchar/Char/Bytes/Timestamp/Boolean.
pub(crate) fn eval_compare(op: CompareOp, l: &Value, r: &Value) -> Option<bool> {
    use std::cmp::Ordering::*;
    let ord = l.compare_sql(r)?;
    Some(match op {
        CompareOp::Eq => ord == Equal,
        CompareOp::Neq => ord != Equal,
        CompareOp::Lt => ord == Less,
        CompareOp::Lte => ord != Greater,
        CompareOp::Gt => ord == Greater,
        CompareOp::Gte => ord != Less,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::ir::cast::{clear_cast_fault, take_cast_fault};

    fn col(i: usize) -> Expression {
        Expression::Column(i)
    }
    fn lit(v: Value) -> Expression {
        Expression::Literal(v)
    }
    fn add(l: Expression, r: Expression) -> Expression {
        binop(BinaryOp::Add, l, r)
    }
    fn binop(op: BinaryOp, l: Expression, r: Expression) -> Expression {
        Expression::BinaryOp {
            op,
            left: Box::new(l),
            right: Box::new(r),
        }
    }

    // ---- Expression ----

    #[test]
    fn literal_returns_its_value() {
        let f = lit(Value::Int32(7)).compile();
        assert_eq!(f(&vec![]), Value::Int32(7));
    }

    #[test]
    fn column_reads_from_tuple_by_index() {
        let f = col(1).compile();
        assert_eq!(
            f(&vec![Value::Int32(10), Value::Int64(20)]),
            Value::Int64(20)
        );
    }

    #[test]
    fn binary_op_add_int32() {
        // col(0) + 5
        let f = add(col(0), lit(Value::Int32(5))).compile();
        assert_eq!(f(&vec![Value::Int32(3)]), Value::Int32(8));
    }

    /// Run `f`, returning its value and the fault it parked (the closure is
    /// infallible; the model raises the fault after the statement).
    fn eval_with_fault(f: &dyn Fn(&Tuple) -> Value) -> (Value, Option<String>) {
        clear_cast_fault();
        let value = f(&vec![]);
        (value, take_cast_fault().map(|e| e.to_string()))
    }

    fn div(l: Value, r: Value) -> Expression {
        binop(BinaryOp::Div, lit(l), lit(r))
    }

    #[test]
    fn binary_op_div_by_zero_is_an_error() {
        // Postgres: `SELECT 10 / 0` is ERROR: division by zero, for every
        // number type (checked against Postgres 18).
        for expr in [
            div(Value::Int32(10), Value::Int32(0)),
            div(Value::Int64(10), Value::Int64(0)),
            div(dec(1000, 2), dec(0, 2)),
        ] {
            let (value, fault) = eval_with_fault(&expr.compile());
            assert_eq!(value, Value::Null);
            assert!(fault.unwrap().contains("division by zero"));
        }
    }

    #[test]
    fn int_overflow_is_an_error_not_wrap_or_null() {
        // Postgres: int4 overflow is `integer out of range`, int8 overflow is
        // `bigint out of range` (checked against Postgres 18).
        let f = add(lit(Value::Int64(i64::MAX)), lit(Value::Int64(1))).compile();
        assert!(eval_with_fault(&f)
            .1
            .unwrap()
            .contains("bigint out of range"));
        let g = add(lit(Value::Int32(i32::MAX)), lit(Value::Int32(1))).compile();
        assert!(eval_with_fault(&g)
            .1
            .unwrap()
            .contains("integer out of range"));
        // i32::MIN / -1 overflows too, and is not a division by zero.
        let h = div(Value::Int32(i32::MIN), Value::Int32(-1)).compile();
        assert!(eval_with_fault(&h)
            .1
            .unwrap()
            .contains("integer out of range"));
        // The wider type holds what the narrower one cannot: no error.
        let ok = add(lit(Value::Int64(i64::from(i32::MAX))), lit(Value::Int64(1))).compile();
        assert_eq!(eval_with_fault(&ok), (Value::Int64(2_147_483_648), None));
    }

    #[test]
    fn binary_op_propagates_null() {
        let f = add(lit(Value::Null), lit(Value::Int32(5))).compile();
        assert_eq!(f(&vec![]), Value::Null);
    }

    #[test]
    fn binary_op_type_mismatch_is_an_error_not_null() {
        // The binder gives both operands one type; a pair that still differs
        // is a bug upstream and must not read as "no value".
        let f = add(lit(Value::Int32(1)), lit(Value::Varchar("x".into()))).compile();
        assert!(eval_with_fault(&f).1.is_some());
        let g = add(lit(Value::Int32(1)), lit(Value::Int64(1))).compile();
        assert!(eval_with_fault(&g).1.is_some());
    }

    // ---- column_type: static type inference (mirrors eval_binary_op) ----

    #[test]
    fn column_type_literal_column_parameter() {
        let types = [ColumnType::Int32, ColumnType::Int64];
        assert_eq!(
            lit(Value::Int32(1)).column_type(&types),
            Some(ColumnType::Int32)
        );
        assert_eq!(col(0).column_type(&types), Some(ColumnType::Int32));
        assert_eq!(col(1).column_type(&types), Some(ColumnType::Int64));
        // Out-of-range column index and unsubstituted parameter → None.
        assert_eq!(col(9).column_type(&types), None);
        assert_eq!(Expression::Parameter(0).column_type(&types), None);
    }

    #[test]
    fn column_type_null_literal_is_none() {
        // NULL has no intrinsic type — and None must propagate up a tree.
        assert_eq!(lit(Value::Null).column_type(&[]), None);
        assert_eq!(
            add(lit(Value::Null), lit(Value::Int32(1))).column_type(&[]),
            None
        );
    }

    #[test]
    fn column_type_int_arithmetic() {
        assert_eq!(
            add(lit(Value::Int32(1)), lit(Value::Int32(2))).column_type(&[]),
            Some(ColumnType::Int32)
        );
        assert_eq!(
            add(lit(Value::Int64(1)), lit(Value::Int64(2))).column_type(&[]),
            Some(ColumnType::Int64)
        );
        // Int32 + Int64 has no `eval_binary_op` arm → NULL → None.
        assert_eq!(
            add(lit(Value::Int32(1)), lit(Value::Int64(2))).column_type(&[]),
            None
        );
    }

    #[test]
    fn column_type_decimal_rules() {
        let types = [
            ColumnType::Decimal {
                precision: 12,
                scale: 2,
            },
            ColumnType::Decimal {
                precision: 12,
                scale: 4,
            },
        ];
        // Add same scale → keeps scale.
        assert_eq!(
            add(col(0), col(0)).column_type(&types),
            Some(ColumnType::Decimal {
                precision: 12,
                scale: 2
            })
        );
        // Add scale mismatch → the larger scale (DB-04: was None; the runtime
        // now aligns, Postgres 18: `1.50::numeric(12,2) + 1.5000::numeric(12,4)`
        // is 3.0000).
        assert_eq!(
            add(col(0), col(1)).column_type(&types),
            Some(ColumnType::Decimal {
                precision: 12,
                scale: 4
            })
        );
        // Mul sums scales: 2 + 4 = 6.
        assert_eq!(
            binop(BinaryOp::Mul, col(0), col(1)).column_type(&types),
            Some(ColumnType::Decimal {
                precision: 12,
                scale: 6
            })
        );
        // Div is a bare numeric (DB-46): Postgres 18 picks its scale from
        // the values (`pg_typeof(1.00 / 3.0000)` is `numeric`, value
        // 0.33333333333333333333 at scale 20).
        assert_eq!(
            binop(BinaryOp::Div, col(0), col(1)).column_type(&types),
            Some(ColumnType::Numeric)
        );
        assert_eq!(
            binop(BinaryOp::Div, col(0), col(0)).column_type(&types),
            Some(ColumnType::Numeric)
        );
    }

    #[test]
    fn column_type_int_times_decimal() {
        // Int × Decimal(12,2): int promotes to scale-0 Decimal, Mul sums
        // scales → Decimal(12, 0+2) = Decimal(12,2). This is the TPC-C
        // `ol_quantity * i_price` shape.
        let types = [ColumnType::Decimal {
            precision: 12,
            scale: 2,
        }];
        assert_eq!(
            binop(BinaryOp::Mul, lit(Value::Int64(1)), col(0)).column_type(&types),
            Some(ColumnType::Decimal {
                precision: 12,
                scale: 2
            })
        );
        // Int − Decimal is scale 0 vs 2 → the larger, 2 (DB-04: was None; the
        // runtime now aligns, Postgres 18: `1 - 0.25::numeric(12,2)` is 0.75).
        assert_eq!(
            binop(BinaryOp::Sub, lit(Value::Int64(1)), col(0)).column_type(&types),
            Some(ColumnType::Decimal {
                precision: 12,
                scale: 2
            })
        );
    }

    #[test]
    fn runtime_inference_parity_grid() {
        // PARITY PROPERTY: for every (op, left-type, right-type) in a
        // representative grid, the runtime `eval_binary_op` value's `type_of`
        // MUST equal the static `infer_binary_op_type` — Some vs Some agree on
        // type, and inference `None` ⇔ runtime `Value::Null`. This kills the
        // whole inference-divergence class the H2a review caught: the
        // aggregate accumulator is picked from `infer_binary_op_type`, so any
        // op/type pair where the closure produces a value the inference didn't
        // predict (or vice versa) silently corrupts aggregation.
        //
        // The representative values all share magnitude 6, so no op divides by
        // zero or overflows i64. Decimal `precision` is MAX_COLUMN_PRECISION because
        // `Value::type_of` reports exactly that (a bare value can't recover its
        // column's declared precision); the inference arms carry the left
        // operand's precision, so both sides read MAX_COLUMN_PRECISION and match.
        let dec_ty = |scale: u8| ColumnType::Decimal {
            precision: Decimal::MAX_COLUMN_PRECISION,
            scale,
        };
        // The scale-10 entry (still value 6.0, mantissa 6·10^10) exists so Mul
        // can pass `MAX_COLUMN_PRECISION`: scale10 × scale10 sums to scale 20,
        // which a declared column cannot hold, so it infers a bare Numeric
        // (DB-46). Division always infers a bare Numeric. A bare Numeric
        // inference holds when the runtime value is a Decimal of any scale.
        let grid: [(ColumnType, Value); 6] = [
            (ColumnType::Int32, Value::Int32(6)),
            (ColumnType::Int64, Value::Int64(6)),
            (dec_ty(0), dec(6, 0)),
            (dec_ty(2), dec(600, 2)),
            (dec_ty(4), dec(60000, 4)),
            (dec_ty(10), dec(60_000_000_000, 10)),
        ];
        for op in [BinaryOp::Add, BinaryOp::Sub, BinaryOp::Mul, BinaryOp::Div] {
            for (left_type, left_value) in &grid {
                for (right_type, right_value) in &grid {
                    let inferred = infer_binary_op_type(op, *left_type, *right_type);
                    let runtime = eval_binary_op(op, left_value.clone(), right_value.clone());
                    if inferred == Some(ColumnType::Numeric) {
                        assert!(
                            matches!(runtime, Value::Decimal(_)),
                            "{left_type:?} {op:?} {right_type:?}: runtime {runtime:?}"
                        );
                        continue;
                    }
                    assert_eq!(
                        runtime.type_of(),
                        inferred,
                        "parity mismatch for {:?} {:?} {:?}: runtime {:?} vs inferred {:?}",
                        left_type,
                        op,
                        right_type,
                        runtime,
                        inferred
                    );
                }
            }
        }
        // The mismatched pairs parked faults; this thread must not carry them.
        clear_cast_fault();
    }

    // ---- Display ----

    #[test]
    fn display_renders_columns_c_prefixed_and_nests_binops() {
        // Column → `c{i}`, which can't collide with an integer literal.
        assert_eq!(col(2).to_string(), "c2");
        assert_eq!(lit(Value::Int64(5)).to_string(), "5");
        assert_eq!(lit(Value::Null).to_string(), "NULL");
        assert_eq!(Expression::Parameter(0).to_string(), "$1");
        // (c2 * (1 - c3)) — bare `1` is the literal, `c3` the column.
        let inner = binop(BinaryOp::Sub, lit(Value::Int64(1)), col(3));
        let outer = binop(BinaryOp::Mul, col(2), inner);
        assert_eq!(outer.to_string(), "(c2 * (1 - c3))");
    }

    // ---- ExtractYear ----

    fn extract_year(arg: Expression) -> Expression {
        Expression::ExtractYear(Box::new(arg))
    }

    #[test]
    fn extract_year_compiles_over_date_and_null() {
        // 8766 = 1994-01-01, 10561 = 1998-12-01 — the year is the civil year.
        let f = extract_year(col(0)).compile();
        assert_eq!(f(&vec![Value::Date(8766)]), Value::Int32(1994));
        assert_eq!(f(&vec![Value::Date(10561)]), Value::Int32(1998));
        // Pre-epoch date: -1 = 1969-12-31.
        assert_eq!(f(&vec![Value::Date(-1)]), Value::Int32(1969));
        // NULL in → NULL out.
        assert_eq!(f(&vec![Value::Null]), Value::Null);
    }

    #[test]
    fn extract_year_type_is_int32_only_over_date() {
        // Arg infers Date → Int32; arg infers anything else → None (the binder
        // turns that None into a loud error, so it never mistypes downstream).
        assert_eq!(
            extract_year(col(0)).column_type(&[ColumnType::Date]),
            Some(ColumnType::Int32)
        );
        assert_eq!(extract_year(col(0)).column_type(&[ColumnType::Int64]), None);
        assert_eq!(extract_year(lit(Value::Null)).column_type(&[]), None);
    }

    #[test]
    fn extract_year_display() {
        assert_eq!(extract_year(col(3)).to_string(), "EXTRACT(YEAR FROM c3)");
        // A folded date literal renders as its source form (EXPLAIN readability).
        assert_eq!(lit(Value::Date(8766)).to_string(), "DATE '1994-01-01'");
        assert_eq!(lit(Value::Date(-1)).to_string(), "DATE '1969-12-31'");
    }

    // ---- Substring ----

    fn substring(input: Expression, start: usize, length: usize) -> Expression {
        Expression::Substring {
            input: Box::new(input),
            start,
            length,
        }
    }

    #[test]
    fn substring_is_char_correct_and_1_based() {
        // 'aébc' is 4 CHARACTERS / 5 BYTES; FROM 2 FOR 2 must take [é, b] = "éb"
        // (a byte slice at offset 2 would split é's two-byte encoding).
        let f = substring(col(0), 2, 2).compile();
        assert_eq!(
            f(&vec![Value::Varchar("aébc".into())]),
            Value::Varchar("éb".into())
        );
        // 1-based FROM: FROM 1 is the first char.
        let g = substring(col(0), 1, 3).compile();
        assert_eq!(
            g(&vec![Value::Varchar("apple".into())]),
            Value::Varchar("app".into())
        );
        // Char and Varchar are one domain — a Char input yields a Varchar.
        assert_eq!(
            g(&vec![Value::Char("apple".into())]),
            Value::Varchar("app".into())
        );
    }

    #[test]
    fn substring_edges_null_past_end_and_clamp() {
        // NULL in → NULL out.
        let f = substring(col(0), 1, 2).compile();
        assert_eq!(f(&vec![Value::Null]), Value::Null);
        // Start past the end → the empty string.
        let past = substring(col(0), 10, 2).compile();
        assert_eq!(
            past(&vec![Value::Varchar("apple".into())]),
            Value::Varchar(String::new())
        );
        // Length past the end clamps to the tail: 'apple' FROM 4 FOR 10 = "le".
        let clamp = substring(col(0), 4, 10).compile();
        assert_eq!(
            clamp(&vec![Value::Varchar("apple".into())]),
            Value::Varchar("le".into())
        );
        // FOR 0 → the empty string (a zero length takes no characters). Legal,
        // not an error — only start < 1 is rejected.
        let zero = substring(col(0), 1, 0).compile();
        assert_eq!(
            zero(&vec![Value::Varchar("apple".into())]),
            Value::Varchar(String::new())
        );
    }

    #[test]
    fn substring_type_is_varchar_over_strings_only() {
        // Over Varchar/Char → Varchar(length); over anything else → None (the
        // binder turns that into a loud error, so it never mistypes downstream).
        assert_eq!(
            substring(col(0), 1, 2).column_type(&[ColumnType::Varchar(15)]),
            Some(ColumnType::Varchar(2))
        );
        assert_eq!(
            substring(col(0), 1, 2).column_type(&[ColumnType::Char(15)]),
            Some(ColumnType::Varchar(2))
        );
        assert_eq!(
            substring(col(0), 1, 2).column_type(&[ColumnType::Int32]),
            None
        );
    }

    #[test]
    fn substring_display() {
        assert_eq!(
            substring(col(3), 1, 2).to_string(),
            "SUBSTRING(c3 FROM 1 FOR 2)"
        );
    }

    // ---- Predicate ----

    fn compare(op: CompareOp, l: Expression, r: Expression) -> Predicate {
        Predicate::Compare {
            op,
            left: l,
            right: r,
        }
    }

    #[test]
    fn compare_eq_true_and_false() {
        let f = compare(CompareOp::Eq, col(0), lit(Value::Int32(1))).compile();
        assert!(f(&vec![Value::Int32(1)]));
        assert!(!f(&vec![Value::Int32(2)]));
    }

    #[test]
    fn compare_orderings_int32() {
        let f_lt = compare(CompareOp::Lt, col(0), lit(Value::Int32(5))).compile();
        let f_lte = compare(CompareOp::Lte, col(0), lit(Value::Int32(5))).compile();
        let f_gt = compare(CompareOp::Gt, col(0), lit(Value::Int32(5))).compile();
        let f_gte = compare(CompareOp::Gte, col(0), lit(Value::Int32(5))).compile();
        let row5 = vec![Value::Int32(5)];
        let row4 = vec![Value::Int32(4)];
        let row6 = vec![Value::Int32(6)];

        assert!(f_lt(&row4) && !f_lt(&row5) && !f_lt(&row6));
        assert!(f_lte(&row4) && f_lte(&row5) && !f_lte(&row6));
        assert!(!f_gt(&row4) && !f_gt(&row5) && f_gt(&row6));
        assert!(!f_gte(&row4) && f_gte(&row5) && f_gte(&row6));
    }

    #[test]
    fn compare_null_yields_false() {
        let f = compare(CompareOp::Eq, col(0), lit(Value::Null)).compile();
        assert!(!f(&vec![Value::Int32(1)]));
        // NULL = NULL is also false in WHERE semantics.
        let f2 = compare(CompareOp::Eq, lit(Value::Null), lit(Value::Null)).compile();
        assert!(!f2(&vec![]));
    }

    // ---- Decimal arithmetic ----

    fn dec(mantissa: i64, scale: u8) -> Value {
        Value::Decimal(Decimal::from_i64_with_scale(mantissa, scale))
    }

    #[test]
    fn decimal_add_same_scale() {
        // 1.50 + 0.25 = 1.75 (Payment: c_balance -= amount)
        let f = add(lit(dec(150, 2)), lit(dec(25, 2))).compile();
        assert_eq!(f(&vec![]), dec(175, 2));
    }

    #[test]
    fn decimal_sub_same_scale() {
        let f = Expression::BinaryOp {
            op: BinaryOp::Sub,
            left: Box::new(lit(dec(1000, 2))), // 10.00
            right: Box::new(lit(dec(225, 2))), // 2.25
        }
        .compile();
        assert_eq!(f(&vec![]), dec(775, 2)); // 7.75
    }

    #[test]
    fn decimal_mul_scales_sum() {
        // 1.50 * 2.00 = 3.0000 (mul produces sum-of-scales)
        let f = Expression::BinaryOp {
            op: BinaryOp::Mul,
            left: Box::new(lit(dec(150, 2))),
            right: Box::new(lit(dec(200, 2))),
        }
        .compile();
        assert_eq!(f(&vec![]), dec(30000, 4));
    }

    #[test]
    fn decimal_div_is_true_decimal_division() {
        // `Decimal::div` follows Postgres' `select_div_scale` (DB-46). Postgres
        // 18: `10.00 / 4.00` is 2.5000000000000000 (scale 16).
        let f = Expression::BinaryOp {
            op: BinaryOp::Div,
            left: Box::new(lit(dec(1000, 2))),
            right: Box::new(lit(dec(400, 2))),
        }
        .compile();
        assert_eq!(f(&vec![]), dec(25_000_000_000_000_000, 16));
        // Mixed scale, Q14's shape: Postgres 18 `9000.0000 / 200.00` is
        // 45.0000000000000000 (scale 16).
        let g = Expression::BinaryOp {
            op: BinaryOp::Div,
            left: Box::new(lit(dec(90000000, 4))),
            right: Box::new(lit(dec(20000, 2))),
        }
        .compile();
        assert_eq!(g(&vec![]), dec(450_000_000_000_000_000, 16));
    }

    #[test]
    fn decimal_add_scale_mismatch_aligns_to_the_larger_scale() {
        // DB-04: was NULL. Postgres 18: `SELECT 1.50 + 1.5` is 3.00 and
        // `SELECT 1.5 - 1.50` is 0.00 (an unconstrained numeric's values
        // carry their own scales, so a mismatch reaches the runtime).
        let f = add(lit(dec(150, 2)), lit(dec(15, 1))).compile();
        assert_eq!(f(&vec![]), dec(300, 2));
        let g = binop(BinaryOp::Sub, lit(dec(15, 1)), lit(dec(150, 2))).compile();
        assert_eq!(g(&vec![]), dec(0, 2));
    }

    #[test]
    fn int_times_decimal_for_tpcc_ol_amount() {
        // TPC-C NewOrder: ol_amount = ol_quantity * i_price
        // ol_quantity is Int32 (=5), i_price is Decimal(5,2) (=12.34)
        // Expected: 61.70 stored as Decimal(_, 2) — but mul gives scale 0+2=2.
        let f = Expression::BinaryOp {
            op: BinaryOp::Mul,
            left: Box::new(lit(Value::Int32(5))),
            right: Box::new(lit(dec(1234, 2))),
        }
        .compile();
        assert_eq!(f(&vec![]), dec(6170, 2));
    }

    // ---- Decimal ordering ----

    fn cmp_op(op: CompareOp, l: Expression, r: Expression) -> Predicate {
        Predicate::Compare {
            op,
            left: l,
            right: r,
        }
    }

    #[test]
    fn decimal_lt_gt_same_scale() {
        // 5.00 < 10.00 ?
        let f_lt = cmp_op(CompareOp::Lt, lit(dec(500, 2)), lit(dec(1000, 2))).compile();
        let f_gt = cmp_op(CompareOp::Gt, lit(dec(500, 2)), lit(dec(1000, 2))).compile();
        assert!(f_lt(&vec![]));
        assert!(!f_gt(&vec![]));
    }

    #[test]
    fn decimal_cross_scale_compares_exactly() {
        // Cross-scale Decimals compare by mathematical value (via
        // compare_sql's i128 widening): 1.00 < 0.1 is false, 0.1 < 1.00
        // is true. The old comparator returned false for BOTH (silent
        // no-rows on any cross-scale predicate).
        let f = cmp_op(CompareOp::Lt, lit(dec(100, 2)), lit(dec(1, 1))).compile();
        assert!(!f(&vec![]));
        let g = cmp_op(CompareOp::Lt, lit(dec(1, 1)), lit(dec(100, 2))).compile();
        assert!(g(&vec![]));
    }

    #[test]
    fn int_decimal_ordering_works() {
        // O2 repro: `WHERE c_balance > 0` with a Decimal column and an
        // integer literal used to return no rows silently.
        let f = cmp_op(CompareOp::Gt, col(0), lit(Value::Int64(0))).compile();
        assert!(f(&vec![dec(1, 2)])); // 0.01 > 0
        assert!(!f(&vec![dec(-1, 2)])); // -0.01 > 0 is false
                                        // Equality across representations: 5 = 5.00.
        let g = cmp_op(CompareOp::Eq, col(0), lit(Value::Int64(5))).compile();
        assert!(g(&vec![dec(500, 2)]));
    }

    #[test]
    fn timestamp_ordering_works() {
        // O2 repro: Timestamp ordering used to return false for all rows.
        let f = cmp_op(CompareOp::Gt, col(0), lit(Value::Timestamp(100))).compile();
        assert!(f(&vec![Value::Timestamp(200)]));
        assert!(!f(&vec![Value::Timestamp(50)]));
    }

    // ---- three-valued logic (Kleene) ----

    #[test]
    fn not_over_null_comparison_drops_row() {
        // O1: `WHERE NOT (x = 5)` with x NULL. SQL: x = 5 is UNKNOWN,
        // NOT UNKNOWN is UNKNOWN, WHERE drops the row. The old 2VL
        // collapse (UNKNOWN→false at the leaf) kept it (`!false`).
        let inner = compare(CompareOp::Eq, col(0), lit(Value::Int32(5)));
        let f = Predicate::Not(Box::new(inner)).compile();
        assert!(!f(&vec![Value::Null]));
        // Non-NULL rows behave two-valued as before.
        assert!(f(&vec![Value::Int32(6)]));
        assert!(!f(&vec![Value::Int32(5)]));
    }

    #[test]
    fn kleene_and_or_with_unknown() {
        // UNKNOWN AND FALSE = FALSE, so NOT(...) = TRUE → row kept.
        // (col0 = 5) with col0 NULL → UNKNOWN; (col1 = 1) with col1=2 → FALSE.
        let a = compare(CompareOp::Eq, col(0), lit(Value::Int32(5)));
        let b = compare(CompareOp::Eq, col(1), lit(Value::Int32(1)));
        let not_and = Predicate::Not(Box::new(Predicate::And(Box::new(a), Box::new(b)))).compile();
        assert!(not_and(&vec![Value::Null, Value::Int32(2)]));
        // UNKNOWN AND TRUE = UNKNOWN → NOT → UNKNOWN → dropped.
        assert!(!not_and(&vec![Value::Null, Value::Int32(1)]));

        // UNKNOWN OR TRUE = TRUE → kept even under NOT-free WHERE.
        let c = compare(CompareOp::Eq, col(0), lit(Value::Int32(5)));
        let d = compare(CompareOp::Eq, col(1), lit(Value::Int32(1)));
        let or = Predicate::Or(Box::new(c), Box::new(d)).compile();
        assert!(or(&vec![Value::Null, Value::Int32(1)]));
        // UNKNOWN OR FALSE = UNKNOWN → dropped.
        assert!(!or(&vec![Value::Null, Value::Int32(2)]));
    }

    #[test]
    fn int32_int64_cross_type_compare() {
        // Critical for SQL: `WHERE w_id = 1` binds the literal as Int64
        // (unconstrained default), but w_id is typically Int32. Without
        // cross-promotion, the comparison silently returns false and no
        // rows match. TPC-C Payment/NewOrder break without this.
        let f_eq = cmp_op(CompareOp::Eq, col(0), lit(Value::Int64(5))).compile();
        assert!(f_eq(&vec![Value::Int32(5)]));
        assert!(!f_eq(&vec![Value::Int32(6)]));

        let f_lt = cmp_op(CompareOp::Lt, col(0), lit(Value::Int64(10))).compile();
        assert!(f_lt(&vec![Value::Int32(5)]));
        assert!(!f_lt(&vec![Value::Int32(15)]));

        // Symmetric: Int64 column vs Int32 literal.
        let f_eq2 = cmp_op(CompareOp::Eq, lit(Value::Int32(5)), col(0)).compile();
        assert!(f_eq2(&vec![Value::Int64(5)]));
    }

    #[test]
    fn predicate_and_or_not() {
        let a = compare(CompareOp::Eq, col(0), lit(Value::Int32(1)));
        let b = compare(CompareOp::Eq, col(1), lit(Value::Int32(2)));
        let and = Predicate::And(Box::new(a), Box::new(b)).compile();
        assert!(and(&vec![Value::Int32(1), Value::Int32(2)]));
        assert!(!and(&vec![Value::Int32(1), Value::Int32(3)]));
        assert!(!and(&vec![Value::Int32(0), Value::Int32(2)]));

        let c = compare(CompareOp::Eq, col(0), lit(Value::Int32(7)));
        let d = compare(CompareOp::Eq, col(0), lit(Value::Int32(9)));
        let or = Predicate::Or(Box::new(c), Box::new(d)).compile();
        assert!(or(&vec![Value::Int32(7)]));
        assert!(or(&vec![Value::Int32(9)]));
        assert!(!or(&vec![Value::Int32(5)]));

        let e = compare(CompareOp::Eq, col(0), lit(Value::Int32(1)));
        let not = Predicate::Not(Box::new(e)).compile();
        assert!(!not(&vec![Value::Int32(1)]));
        assert!(not(&vec![Value::Int32(2)]));
    }

    // ---- LIKE glob matcher ----

    /// Match `text` against `pattern` through the compiled segment matcher —
    /// the same path `Predicate::Like` compiles, isolated from tuple plumbing.
    fn like(pattern: &str, text: &str) -> bool {
        like_match(&compile_like_pattern(pattern), text)
    }

    #[test]
    fn like_prefix_contains_suffix_and_underscore() {
        // Exact (no wildcard): only the identical string matches.
        assert!(like("abc", "abc"));
        assert!(!like("abc", "abcd"));
        assert!(!like("abc", "ab"));
        // Prefix `abc%`: anchored at the start, any (or no) suffix.
        assert!(like("abc%", "abc"));
        assert!(like("abc%", "abcdef"));
        assert!(!like("abc%", "xabc"));
        // Suffix `%abc`: anchored at the end.
        assert!(like("%abc", "abc"));
        assert!(like("%abc", "xxabc"));
        assert!(!like("%abc", "abcx"));
        // Contains `%abc%`: anywhere, including the ends.
        assert!(like("%abc%", "abc"));
        assert!(like("%abc%", "xxabcyy"));
        assert!(!like("%abc%", "ab_c"));
        // `_` matches EXACTLY one character (never zero, never two).
        assert!(like("a_c", "abc"));
        assert!(like("a_c", "axc"));
        assert!(!like("a_c", "ac"));
        assert!(!like("a_c", "abbc"));
        // Combined `_` and `%`: `a_%z` = 'a', one char, anything, ending 'z'.
        assert!(like("a_%z", "abz"));
        assert!(like("a_%z", "abcdez"));
        assert!(!like("a_%z", "az")); // no char for the `_`
    }

    #[test]
    fn like_percent_edge_cases() {
        // A lone `%` matches everything, including the empty string.
        assert!(like("%", ""));
        assert!(like("%", "anything"));
        // `%%` collapses — still matches everything.
        assert!(like("%%", "xyz"));
        // The empty pattern matches ONLY the empty string.
        assert!(like("", ""));
        assert!(!like("", "x"));
        // Multiple floating segments in order: `%a%b%`.
        assert!(like("%a%b%", "xaxbx"));
        assert!(like("%a%b%", "ab"));
        assert!(!like("%a%b%", "ba")); // wrong order
    }

    #[test]
    fn like_predicate_null_input_is_unknown() {
        // NULL LIKE anything is UNKNOWN → dropped by WHERE, and NOT LIKE over
        // NULL is also UNKNOWN (not TRUE) → also dropped.
        let p = Predicate::Like {
            expr: col(0),
            pattern: "a%".into(),
        };
        let f = p.clone().compile();
        assert!(f(&vec![Value::Varchar("abc".into())]));
        assert!(!f(&vec![Value::Varchar("xbc".into())]));
        assert!(!f(&vec![Value::Null])); // UNKNOWN dropped
        let not = Predicate::Not(Box::new(p)).compile();
        assert!(!not(&vec![Value::Null])); // NOT UNKNOWN = UNKNOWN, dropped
        assert!(not(&vec![Value::Varchar("xbc".into())])); // NOT LIKE, TRUE
                                                           // Char and Varchar are one string domain, so a Char input matches too.
        assert!(f(&vec![Value::Char("abc".into())]));
    }

    // ---- IS NULL ----

    #[test]
    fn is_null_is_total_never_unknown() {
        // IS NULL turns a NULL into TRUE and anything else into FALSE — it is
        // the one predicate that never yields UNKNOWN.
        let f = Predicate::IsNull(col(0)).compile();
        assert!(f(&vec![Value::Null]));
        assert!(!f(&vec![Value::Int32(0)]));
        // IS NOT NULL is the NOT wrap: TRUE on a value, FALSE on NULL.
        let g = Predicate::Not(Box::new(Predicate::IsNull(col(0)))).compile();
        assert!(!g(&vec![Value::Null]));
        assert!(g(&vec![Value::Int32(0)]));
    }

    // ---- IN / EXISTS subquery (NULL-aware 3VL) ----

    /// A materialized set of `vals` (normalized), with the `has_null` flag.
    fn in_set(vals: &[Value], has_null: bool) -> InSubquerySet {
        InSubquerySet {
            values: Arc::new(vals.iter().map(|v| v.join_key_normalized()).collect()),
            has_null,
            nonempty: !vals.is_empty() || has_null,
        }
    }

    fn in_pred(negated: bool) -> Predicate {
        Predicate::InSubquery {
            expr: Some(col(0)),
            subquery: 0,
            negated,
        }
    }

    #[test]
    fn in_subquery_3vl_contained_absent_and_null_probe() {
        // x IN (2, 3): contained → TRUE, absent (no NULL in set) → FALSE,
        // probe NULL → UNKNOWN → dropped by WHERE.
        let f = in_pred(false)
            .compile_with_subqueries(&[in_set(&[Value::Int64(2), Value::Int64(3)], false)]);
        assert!(f(&vec![Value::Int64(2)]));
        assert!(!f(&vec![Value::Int64(5)]));
        assert!(!f(&vec![Value::Null]));
        // Cross-representation match: 2 IN (2.00) is TRUE (join_key_normalized,
        // so IN agrees exactly with `=`).
        let g = in_pred(false).compile_with_subqueries(&[in_set(&[dec(200, 2)], false)]);
        assert!(g(&vec![Value::Int64(2)]));
    }

    #[test]
    fn not_in_over_a_null_yields_zero_rows() {
        // x NOT IN (subquery yielding a NULL): UNKNOWN for EVERY x (contained →
        // NOT TRUE = FALSE dropped; absent → has_null → UNKNOWN dropped), so no
        // row ever survives — the classic SQL trap (Q16 relies on it NOT
        // firing, i.e. the subquery must exclude NULLs).
        let f = in_pred(true).compile_with_subqueries(&[in_set(&[Value::Int64(2)], true)]);
        assert!(!f(&vec![Value::Int64(2)])); // contained → FALSE
        assert!(!f(&vec![Value::Int64(5)])); // absent + has_null → UNKNOWN
        assert!(!f(&vec![Value::Null])); // probe NULL → UNKNOWN
    }

    #[test]
    fn not_in_over_empty_set_keeps_all_rows_including_null() {
        // NOT IN over an EMPTY set is TRUE for EVERY probe — a NULL probe
        // included. `IN (empty)` is vacuously FALSE (nothing to equal), so
        // `NOT IN (empty)` is TRUE regardless of the probe's nullness (SQL
        // vacuous truth; Postgres agrees). This pins the empty-set arm running
        // BEFORE the NULL-probe arm in `eval_in`.
        let f = in_pred(true).compile_with_subqueries(&[in_set(&[], false)]);
        assert!(f(&vec![Value::Int64(1)]));
        assert!(f(&vec![Value::Int64(2)]));
        assert!(f(&vec![Value::Null])); // vacuous truth — NULL row survives too
                                        // IN over the empty set is FALSE for every row (matches nothing),
                                        // a NULL probe included.
        let g = in_pred(false).compile_with_subqueries(&[in_set(&[], false)]);
        assert!(!g(&vec![Value::Int64(1)]));
        assert!(!g(&vec![Value::Null]));
    }

    #[test]
    fn exists_is_a_statement_constant() {
        let nonempty = InSubquerySet {
            values: Arc::new(HashSet::new()),
            has_null: false,
            nonempty: true,
        };
        let empty = InSubquerySet::default(); // nonempty = false
        let exists = Predicate::InSubquery {
            expr: None,
            subquery: 0,
            negated: false,
        };
        let not_exists = Predicate::InSubquery {
            expr: None,
            subquery: 0,
            negated: true,
        };
        let row = vec![Value::Int64(0)];
        let nonempty = std::slice::from_ref(&nonempty);
        let empty = std::slice::from_ref(&empty);
        assert!(exists.clone().compile_with_subqueries(nonempty)(&row));
        assert!(!exists.compile_with_subqueries(empty)(&row));
        assert!(!not_exists.clone().compile_with_subqueries(nonempty)(&row));
        assert!(not_exists.compile_with_subqueries(empty)(&row));
    }

    // ---- searched CASE ----

    fn case(branches: Vec<(Predicate, Expression)>, else_expr: Option<Expression>) -> Expression {
        Expression::Case {
            branches,
            else_expr: else_expr.map(Box::new),
        }
    }

    #[test]
    fn case_eval_order_first_true_wins_unknown_falls_through() {
        // CASE WHEN c0 > 5 THEN 1 WHEN c0 <= 5 THEN 2 ELSE 3 END.
        let e = case(
            vec![
                (
                    compare(CompareOp::Gt, col(0), lit(Value::Int32(5))),
                    lit(Value::Int32(1)),
                ),
                (
                    compare(CompareOp::Lte, col(0), lit(Value::Int32(5))),
                    lit(Value::Int32(2)),
                ),
            ],
            Some(lit(Value::Int32(3))),
        );
        let f = e.compile();
        // 10 > 5 → first branch wins → 1.
        assert_eq!(f(&vec![Value::Int32(10)]), Value::Int32(1));
        // 3 <= 5 (first FALSE, second TRUE) → 2.
        assert_eq!(f(&vec![Value::Int32(3)]), Value::Int32(2));
        // NULL: both comparisons UNKNOWN → fall through to ELSE → 3.
        assert_eq!(f(&vec![Value::Null]), Value::Int32(3));
    }

    #[test]
    fn case_no_else_falls_through_to_null() {
        // No ELSE, no branch TRUE → NULL.
        let e = case(
            vec![(
                compare(CompareOp::Eq, col(0), lit(Value::Int32(1))),
                lit(Value::Int32(9)),
            )],
            None,
        );
        let f = e.compile();
        assert_eq!(f(&vec![Value::Int32(1)]), Value::Int32(9));
        assert_eq!(f(&vec![Value::Int32(2)]), Value::Null);
    }

    #[test]
    fn case_column_type_unifies_or_is_none() {
        // Branches that agree on a type → that type. `_` predicate is a
        // placeholder true-ish comparison; only the RESULT types drive this.
        let cond = compare(CompareOp::Gt, col(0), lit(Value::Int32(0)));
        // Both results Int64 → Int64.
        let same = case(
            vec![(cond.clone(), lit(Value::Int64(1)))],
            Some(lit(Value::Int64(0))),
        );
        assert_eq!(
            same.column_type(&[ColumnType::Int32]),
            Some(ColumnType::Int64)
        );
        // Decimal THEN column + Decimal ELSE literal (same scale) → a Decimal
        // at that scale. This is the post-coercion Q14 shape: the binder turns
        // a bare `0` into `0.00`, whose `type_of` reports MAX_COLUMN_PRECISION (a
        // value can't recover a declared precision), so unification widens the
        // column's precision to MAX and keeps the shared scale 2. The point is
        // that it UNIFIES (scale-based) rather than erroring on precision.
        let dec_ty = ColumnType::Decimal {
            precision: 12,
            scale: 2,
        };
        let dec_case = case(vec![(cond.clone(), col(1))], Some(lit(dec(0, 2))));
        assert_eq!(
            dec_case.column_type(&[ColumnType::Int32, dec_ty]),
            Some(ColumnType::Decimal {
                precision: Decimal::MAX_COLUMN_PRECISION,
                scale: 2
            })
        );
        // Omitted ELSE vs explicit `ELSE NULL` MUST infer the same type: a
        // bare NULL branch carries no type and is skipped exactly like a
        // missing ELSE. Both `THEN c1 END` and `THEN c1 ELSE NULL END` should
        // report the typed branch's type (Int64), not collapse to None.
        let types = [ColumnType::Int32, ColumnType::Int64];
        let no_else = case(vec![(cond.clone(), col(1))], None);
        let else_null = case(vec![(cond.clone(), col(1))], Some(lit(Value::Null)));
        assert_eq!(no_else.column_type(&types), Some(ColumnType::Int64));
        assert_eq!(else_null.column_type(&types), no_else.column_type(&types));
        // A `THEN NULL` branch is skipped the same way, so a typed later branch
        // still drives the CASE's type instead of the NULL collapsing it.
        let then_null = case(
            vec![(cond.clone(), lit(Value::Null)), (cond.clone(), col(1))],
            None,
        );
        assert_eq!(then_null.column_type(&types), Some(ColumnType::Int64));
        // All branches NULL → still None (nothing to type from), as before.
        let all_null = case(
            vec![(cond.clone(), lit(Value::Null))],
            Some(lit(Value::Null)),
        );
        assert_eq!(all_null.column_type(&types), None);
        // Mismatched result types (Int64 vs Varchar) → None (the loud
        // "cannot infer" contract at build).
        let mismatch = case(
            vec![(cond, lit(Value::Int64(1)))],
            Some(lit(Value::Varchar("x".into()))),
        );
        assert_eq!(mismatch.column_type(&[ColumnType::Int32]), None);
    }

    #[test]
    fn case_display_is_deterministic_summary() {
        let with_else = case(
            vec![
                (
                    compare(CompareOp::Eq, col(0), lit(Value::Int32(1))),
                    lit(Value::Int32(1)),
                ),
                (
                    compare(CompareOp::Eq, col(0), lit(Value::Int32(2))),
                    lit(Value::Int32(2)),
                ),
            ],
            Some(lit(Value::Int32(0))),
        );
        assert_eq!(with_else.to_string(), "CASE(2 branches, else)");
        let no_else = case(
            vec![(
                compare(CompareOp::Eq, col(0), lit(Value::Int32(1))),
                lit(Value::Int32(1)),
            )],
            None,
        );
        assert_eq!(no_else.to_string(), "CASE(1 branches)");
    }

    // ---- contains_correlated (per-Filter compile routing) ----

    #[test]
    fn contains_correlated_recurses_into_case_arms() {
        // HOW: a `CorrelatedScalar` hidden in a CASE — first as a branch RESULT,
        // then as a branch-PREDICATE operand — must be found, proving the walk
        // descends expression operands and both CASE arms, not just the top-level
        // predicate shape. This is what lets the executor builders route a Filter
        // whose predicate hides a correlated form to the correlated compile path
        // (fault cell) while every plain per-relation Filter stays on the
        // faultless plain path.
        let correlated_scalar = Expression::CorrelatedScalar {
            subquery: 0,
            outer_cols: vec![3],
        };

        // CorrelatedScalar as a CASE branch RESULT, itself a compare operand.
        let case_result = Expression::Case {
            branches: vec![(
                compare(CompareOp::Gt, col(0), lit(Value::Int32(0))),
                correlated_scalar.clone(),
            )],
            else_expr: Some(Box::new(lit(Value::Int32(0)))),
        };
        let pred_result = compare(CompareOp::Eq, case_result, lit(Value::Int32(1)));
        assert!(contains_correlated(&pred_result));

        // CorrelatedScalar inside a CASE branch PREDICATE is found too.
        let case_branch_pred = Expression::Case {
            branches: vec![(
                compare(CompareOp::Eq, correlated_scalar, lit(Value::Int32(1))),
                lit(Value::Int32(9)),
            )],
            else_expr: None,
        };
        let pred_branch = compare(CompareOp::Eq, case_branch_pred, lit(Value::Int32(9)));
        assert!(contains_correlated(&pred_branch));

        // A plain predicate (no correlated form anywhere) is NOT correlated — the
        // gate routes it to the plain, mutex-free path.
        let plain = Predicate::And(
            Box::new(compare(CompareOp::Eq, col(0), lit(Value::Int32(1)))),
            Box::new(Predicate::Like {
                expr: col(1),
                pattern: "a%".into(),
            }),
        );
        assert!(!contains_correlated(&plain));
    }

    // ---- float8 arithmetic (DB-01a): Postgres float.c's checks ----

    fn fl(x: f64) -> Value {
        Value::Float8(crate::types::Float8(x))
    }

    /// Each case's value or error was read from Postgres 18 (psql).
    #[test]
    fn float8_arithmetic_follows_postgres_checks() {
        let run =
            |op, a: f64, b: f64| eval_with_fault(&binop(op, lit(fl(a)), lit(fl(b))).compile());
        use BinaryOp::*;
        assert_eq!(run(Add, 1.5, 2.0), (fl(3.5), None));
        assert_eq!(run(Div, f64::NAN, 0.0).0, fl(f64::NAN));
        assert_eq!(run(Mul, f64::INFINITY, 2.0), (fl(f64::INFINITY), None));
        assert_eq!(run(Sub, f64::INFINITY, f64::INFINITY).0, fl(f64::NAN));
        assert_eq!(run(Div, 1.0, f64::INFINITY), (fl(0.0), None));
        for (op, a, b, message) in [
            (Div, 1.0, 0.0, "division by zero"),
            (Div, 0.0, 0.0, "division by zero"),
            (Mul, 1e308, 10.0, "value out of range: overflow"),
            (Add, 1e308, 1e308, "value out of range: overflow"),
            (Div, 1e308, 1e-10, "value out of range: overflow"),
            (Mul, 1e-300, 1e-300, "value out of range: underflow"),
            (Div, 1e-300, 1e300, "value out of range: underflow"),
            (Div, 5e-324, 2.0, "value out of range: underflow"),
        ] {
            let (value, fault) = run(op, a, b);
            assert_eq!(value, Value::Null, "{a} {op:?} {b}");
            assert!(fault.unwrap().contains(message), "{a} {op:?} {b}");
        }
        // An int or numeric beside a float (typed only at run time) is float8.
        let (value, _) = eval_with_fault(&binop(Mul, lit(fl(0.5)), lit(dec(3, 1))).compile());
        assert_eq!(value, fl(0.15));
        assert_eq!(
            infer_binary_op_type(Mul, ColumnType::Int32, ColumnType::Float8),
            Some(ColumnType::Float8)
        );
    }
}
