//! `LogicalPlan` — our internal, catalog-resolved query representation.
//!
//! Sits between sqlparser's AST (generic SQL) and the executor tree (our
//! `Box<dyn Executor>`). The AST → LogicalPlan conversion (Step 4)
//! resolves table & column names against the `Catalog`, validates types,
//! and produces this IR. The planner (Step 5) lowers each variant into a
//! `Box<dyn Executor>`.
//!
//! ## Why a separate IR
//!
//! - **Resolution happens once.** Names become indices; type checks run
//!   at bind time, not per-tuple.
//! - **Decouples from sqlparser.** If we ever swap parser libraries,
//!   only the binder changes — the planner is unaffected.
//! - **Optimizer-ready.** Phase 14 (Selinger) and Phase 17/18 (Cascades)
//!   operate on `LogicalPlan`, not on parser AST. The shape is ours to
//!   evolve as the optimizer needs.

use serde::{Deserialize, Serialize};

use crate::catalog::{ColumnDef, IndexBackend, Schema, ViewDef};
use crate::common::{Error, Result};
use crate::sql::ir::expr::{Expression, Predicate, SubquerySlice};
use crate::sql::ir::function::STRING_CHARS_MAX;
use crate::types::{ColumnType, Value};

/// One catalog-resolved SQL statement.
// NOTE (plan deviation, H4a): `Select` is inherently the fat variant of this
// flat query-block IR (a documented design choice — docs/plan-tpch.md
// deviation #1). Adding the `derived` field tipped the `large_enum_variant`
// size gap just past clippy's 200-byte threshold. Boxing individual `Select`
// fields to shave bytes would add indirection to the hottest IR node for no
// runtime benefit; we allow the lint on the whole IR instead.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum LogicalPlan {
    // --- DDL (catalog-only; not executed by operator tree) -----------------
    CreateTable {
        name: String,
        columns: Vec<ColumnDef>,
        /// Column indices that compose the primary key.
        primary_key: Vec<usize>,
        /// `IF NOT EXISTS`: an existing table of this name is success, unchanged.
        if_not_exists: bool,
    },

    /// `CREATE TABLE` whose columns carry `UNIQUE`: the table, then one unique
    /// index per such column. `table` is a `CreateTable`, `indexes` are
    /// `CreateIndex`. Session-handled DDL.
    CreateTableWithIndexes {
        table: Box<LogicalPlan>,
        indexes: Vec<LogicalPlan>,
    },

    /// `DROP TABLE [IF EXISTS] name [, name ...]`. Session-handled DDL.
    DropTable {
        names: Vec<String>,
        if_exists: bool,
    },

    /// `CREATE [OR REPLACE] VIEW` (DB-22), its query already bound once to
    /// check it and to fix `view.columns`. Session-handled DDL.
    CreateView {
        view: ViewDef,
        or_replace: bool,
    },

    /// `DROP VIEW [IF EXISTS] name [, name ...]`. Session-handled DDL.
    DropView {
        names: Vec<String>,
        if_exists: bool,
    },

    /// `CREATE [UNIQUE] INDEX name ON table [USING backend] (columns)`.
    /// Catalog-only like `CreateTable`; the session additionally backfills
    /// entries for rows that existed before the index.
    CreateIndex {
        name: String,
        table: String,
        /// Column indices in the target table's schema.
        columns: Vec<usize>,
        unique: bool,
        backend: IndexBackend,
    },

    // --- DML (run through executor tree) ----------------------------------
    /// `SELECT [projection|aggregates] FROM table [JOIN …]* [WHERE filter] [LIMIT limit]`.
    ///
    /// `joins` is empty for a single-table SELECT (today's common case).
    /// Column indices in `projection` and `filter` are tuple-global: they
    /// index into the concatenated `table || joins[0] || joins[1] || …`
    /// row produced by the operator tree.
    ///
    /// Projection/aggregates combinations:
    /// - `projection` non-empty, `aggregates` empty: column-projection (or
    ///   `SELECT *` when both are empty).
    /// - `aggregates` non-empty, `projection` empty: whole-table
    ///   aggregation (no GROUP BY).
    /// - Both non-empty: GROUP BY — `projection` holds the group-key
    ///   columns (the binder enforces that the GROUP BY clause and the
    ///   projected plain columns coincide). The aggregate output row is
    ///   keys in projection order, then aggregates in `aggregates` order.
    ///   H2b lifts H1's keys-before-aggregates ordering: display order is
    ///   free (`SELECT COUNT(*), region`), carried by `select_list`.
    ///
    /// Coordinate rule: when `aggregates` is non-empty, `order_by`,
    /// `having`, and `select_list` index the aggregate OUTPUT row (keys ++
    /// aggregates), not the input tuple — the input scope no longer exists
    /// above the aggregate. When `aggregates` is empty they index the input
    /// tuple like `filter` does.
    ///
    /// `select_list` is H2b's display layer — the final output row as a
    /// list of `Expression`s (`SELECT a + b`, `SELECT 100.00 * SUM(x) /
    /// SUM(y)`, or a mere reordering `SELECT COUNT(*), region`). It is
    /// EMPTY for every query whose display is the identity over its space
    /// (bare projection, or keys-then-aggregates in order) — the zero-churn
    /// invariant: an empty `select_list` reproduces exactly the pre-H2b
    /// plan shape. When non-empty, the spine lowers it to a `Compute`
    /// (above Sort, below Limit) that replaces the bare Projection.
    Select {
        table: String,
        joins: Vec<JoinClause>,
        /// FROM-subqueries (H4a). Each entry is an uncorrelated derived table
        /// bound to an alias; `table` / `joins[i].right_table` may name one of
        /// these aliases instead of a catalog table (a derived alias shadows a
        /// catalog name within the statement). EMPTY for every query without a
        /// derived table — the zero-churn invariant: existing plans are byte
        /// identical. The binder computes each derived table's output `schema`
        /// so WHERE / GROUP BY / aggregates over its columns resolve like any
        /// catalog table's.
        derived: Vec<DerivedTable>,
        /// Uncorrelated scalar subqueries (H4b), slot-indexed. Each entry is
        /// the already-bound inner query for one `Expression::SubqueryResult(slot)`
        /// the binder emitted in a scalar position (a compare operand, a
        /// HAVING operand). The session runs each through the SAME engine
        /// handle BEFORE planning, reduces it to a single `Value` (0 rows →
        /// NULL, 1 row → the value, >1 → loud error), and substitutes the
        /// literal via `substitute_subquery_results` — so every planner sees a
        /// literal and this list is vestigial by plan time. EMPTY for every
        /// query without a scalar subquery. The planner ignores it; EXPLAIN
        /// renders each entry's plan.
        scalar_subqueries: Vec<LogicalPlan>,
        /// Uncorrelated `IN` / `EXISTS` subqueries (H4b), indexed by
        /// `Predicate::InSubquery.subquery`. Each entry is the already-bound
        /// inner query; the session materializes each into an `InSubquerySet`
        /// (a value set + `has_null`/`nonempty` flags) ONCE per statement and
        /// hands the slice to the executor builder, which the compiled
        /// `InSubquery` predicate closure captures. EMPTY for every query
        /// without one. Uncorrelated by construction — bound in a fresh scope.
        in_subqueries: Vec<LogicalPlan>,
        /// Correlated subquery templates (H4c), indexed by the `subquery` field
        /// of a `Predicate::CorrelatedExists` / `Expression::CorrelatedScalar`
        /// in this SELECT's `filter`. Each is the already-bound inner query
        /// carrying `Expression::OuterRef(k)` placeholders for the outer columns
        /// it correlates on (the outer indices live in the correlating form's
        /// `outer_cols`, never here — the indirection rule). The session
        /// captures these before planning and turns each into a per-outer-row
        /// evaluator (substitute `OuterRef` → plan → execute through the same
        /// engine handle). EMPTY for every query without a correlated subquery;
        /// the planner drops it (vestigial by plan time, like the two lists
        /// above), EXPLAIN renders it via the `Explain` arm.
        correlated_subqueries: Vec<LogicalPlan>,
        /// Column indices in the requested output order. Empty = `SELECT *`
        /// (when aggregates is also empty) or whole-table aggregation (when
        /// aggregates is non-empty). H1 meaning unchanged: bare column
        /// projection (ungrouped) or the group keys in first-appearance
        /// order (grouped). Empty in the ungrouped-computed case (`Compute`
        /// replaces the Projection).
        projection: Vec<usize>,
        /// Aggregate functions to compute over the rows. Empty means no
        /// aggregation.
        aggregates: Vec<AggregateSpec>,
        /// H2b computed projections — the display row. EMPTY = identity
        /// display (see the type-level coordinate rule). Non-empty =
        /// per-column output `Expression`s; when `aggregates` is empty they
        /// index the input tuple (like `filter`), otherwise the aggregate
        /// output row (like `order_by` / `having`).
        select_list: Vec<Expression>,
        filter: Option<Predicate>,
        /// `ORDER BY (col, dir)+`. Column indices are tuple-global (same
        /// scope as `projection` / `filter`) — except under GROUP BY; see
        /// the coordinate rule above. Empty means unsorted.
        order_by: Vec<(usize, OrderDir)>,
        /// `HAVING` predicate over the aggregate output row (coordinate
        /// rule above). `None` when absent; the binder only produces
        /// `Some` alongside non-empty `aggregates`.
        having: Option<Predicate>,
        limit: Option<usize>,
    },

    /// `INSERT INTO table VALUES (row1), (row2), …`.
    ///
    /// Each row is a vector of *expressions* in schema order. Most are
    /// literals; `Expression::Parameter(i)` slots support prepared
    /// statements. Computed inserts (`INSERT … SELECT`) are Phase 14.
    Insert {
        table: String,
        rows: Vec<Vec<Expression>>,
    },

    /// `INSERT INTO table [(columns)] SELECT ...` (DB-45). `source` is a
    /// SELECT whose rows are full-width rows of `table` (the target columns
    /// by the assignment rule, defaults and generated keys for the rest). The
    /// session runs it to completion before the first write, then inserts its
    /// rows as VALUES rows. `conflict_key` is `ON CONFLICT (columns) DO
    /// NOTHING`: the sorted columns of a unique key; a row whose key is
    /// already in the table, or in an earlier row of the statement, is skipped.
    InsertSelect {
        table: String,
        source: Box<LogicalPlan>,
        conflict_key: Option<Vec<usize>>,
    },

    /// `UPDATE table SET ... FROM items` and `DELETE FROM table USING items`
    /// (DB-30). `source` is a SELECT over `table` joined to the items under
    /// the WHERE; each output row is a full-width row of `table` as it is to
    /// be written (the SET columns hold their new values; DELETE leaves the
    /// row as read). The session runs it to completion before the first
    /// write, keeps one row per target row, and writes the `set_columns` of
    /// each (UPDATE) or deletes each (`None`: DELETE).
    JoinedWrite {
        table: String,
        source: Box<LogicalPlan>,
        set_columns: Option<Vec<usize>>,
    },

    /// `UPDATE table SET col = expr, … [WHERE filter]`.
    Update {
        table: String,
        /// `(column_index, value_expression)` pairs. Indices into the
        /// target table's schema.
        set_clauses: Vec<(usize, Expression)>,
        filter: Option<Predicate>,
        /// The subqueries of the SET values and the WHERE, slot-indexed as in
        /// `Select`. The session resolves the uncorrelated ones and builds the
        /// correlated evaluators before the statement's first write, so every
        /// subquery reads the state from before the statement.
        subqueries: SubqueryPlans,
    },

    /// `DELETE FROM table [WHERE filter]`.
    Delete {
        table: String,
        filter: Option<Predicate>,
        /// The WHERE's subqueries; see `Update::subqueries`.
        subqueries: SubqueryPlans,
    },

    // --- Catalog admin ----------------------------------------------------
    /// `ANALYZE TABLE t` (P14.2) — scan `t` once, compute row count,
    /// per-column NDV, and per-column equi-width histogram, persist into
    /// `__sys_table_stats` and `__sys_column_stats`.
    Analyze {
        table: String,
    },

    // --- Transaction control ----------------------------------------------
    BeginTxn,
    CommitTxn,
    AbortTxn,

    // --- Plan introspection -----------------------------------------------
    /// `EXPLAIN <stmt>` — wraps any other plan; planner returns the
    /// child's executor-tree explain string instead of executing it.
    Explain(Box<LogicalPlan>),

    // --- Recursive queries (SQL-6) -----------------------------------------
    /// `start UNION ALL step` of a `WITH RECURSIVE` name. Appears only as the
    /// `plan` of a `DerivedTable` (the use of the name in a FROM list). Both
    /// sides are SELECTs; `step` reads the previous round's rows through a
    /// derived table whose plan is `WorkTable`.
    RecursiveUnion {
        start: Box<LogicalPlan>,
        step: Box<LogicalPlan>,
    },

    /// The previous round's rows of the enclosing `RecursiveUnion`. Appears
    /// only as the `plan` of a `DerivedTable` inside the `step`.
    WorkTable,

    // --- Table functions (DB-45) -------------------------------------------
    /// A table function in FROM. `input` is every FROM item to the left of
    /// the function, as `SELECT *` (a SELECT with no FROM when there is none);
    /// for each input row the function's rows are appended to it. The call's
    /// arguments index the input row, which is how a function reads the items
    /// to its left (Postgres: a function in FROM is always LATERAL). Appears
    /// only as the `plan` of a `DerivedTable`.
    TableFunction {
        input: Box<LogicalPlan>,
        call: TableFunctionCall,
    },

    // --- Window functions (DB-53) ------------------------------------------
    /// `row_number() OVER ([PARTITION BY p] ORDER BY o)`: each `input` row
    /// with its 1-based position (Int64) appended. `input` is a SELECT whose
    /// ORDER BY is the partition columns, then the window's order; the number
    /// restarts at 1 where the `partition` columns of the input row change.
    /// Appears only as the `plan` of a `DerivedTable`.
    RowNumber {
        input: Box<LogicalPlan>,
        partition: Vec<usize>,
    },

    // --- Set operations (DB-53) --------------------------------------------
    /// `b0 UNION ALL b1 UNION ALL ...`: the rows of every branch (each a
    /// query plan), in branch order. `casts[b]` converts a row of branch `b`
    /// to the union's column types (one expression per column over that
    /// row), or is empty when the branch has them already. Appears only as
    /// the `plan` of a `DerivedTable`.
    UnionAll {
        branches: Vec<LogicalPlan>,
        casts: Vec<Vec<Expression>>,
    },
}

/// The table functions FROM supports (DB-45). Each argument is an expression
/// over the input row of its `LogicalPlan::TableFunction`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TableFunctionCall {
    /// `generate_series(start, stop[, step])` over integers: one column of
    /// type `ty` (Int32, or Int64 when an argument is Int64).
    Series {
        start: Expression,
        stop: Expression,
        step: Expression,
        ty: ColumnType,
    },
    /// `unnest(ARRAY[v, ...]) WITH ORDINALITY`: two columns, each element (of
    /// type `ty`) and its 1-based position as Int64. Only an ARRAY literal is
    /// supported (there is no array type), so the elements are the arguments.
    Unnest {
        elements: Vec<Expression>,
        ty: ColumnType,
    },
    /// `(VALUES (...), ...)` in FROM: one row per list, column `j` of type
    /// `types[j]`. Every row has `types.len()` expressions.
    Values {
        rows: Vec<Vec<Expression>>,
        types: Vec<ColumnType>,
    },
}

impl TableFunctionCall {
    /// The expressions the call evaluates per input row.
    pub fn arguments(&self) -> Vec<&Expression> {
        match self {
            TableFunctionCall::Series {
                start, stop, step, ..
            } => vec![start, stop, step],
            TableFunctionCall::Unnest { elements, .. } => elements.iter().collect(),
            TableFunctionCall::Values { rows, .. } => rows.iter().flatten().collect(),
        }
    }

    /// The call with every argument rewritten by `f`.
    pub fn map_arguments(
        self,
        mut f: impl FnMut(Expression) -> Result<Expression>,
    ) -> Result<TableFunctionCall> {
        Ok(match self {
            TableFunctionCall::Series {
                start,
                stop,
                step,
                ty,
            } => TableFunctionCall::Series {
                start: f(start)?,
                stop: f(stop)?,
                step: f(step)?,
                ty,
            },
            TableFunctionCall::Unnest { elements, ty } => TableFunctionCall::Unnest {
                elements: elements.into_iter().map(f).collect::<Result<_>>()?,
                ty,
            },
            TableFunctionCall::Values { rows, types } => TableFunctionCall::Values {
                rows: rows
                    .into_iter()
                    .map(|row| row.into_iter().map(&mut f).collect::<Result<Vec<_>>>())
                    .collect::<Result<_>>()?,
                types,
            },
        })
    }
}

/// Whether a join preserves unmatched rows of its left input (H3b). `Inner`
/// keeps only matched pairs; `LeftOuter` additionally pads every left row
/// that matched nothing with a right side of NULLs. Derives mirror
/// `OrderDir` (a small copy enum carried in the serde-clean physical IR) so
/// the same value threads the logical `JoinClause` and `PhysOp` alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum JoinKind {
    Inner,
    LeftOuter,
    /// A correlated `EXISTS` on equality keys (DB-60): each left row once if
    /// any right row matches. The output is the left columns only. A join of
    /// this kind (or `Anti`) is put by the binder after every other join of
    /// its SELECT, and its ON reads the right table at the offset where the
    /// left tuple ends, as an inner join's would.
    Semi,
    /// A correlated `NOT EXISTS` on equality keys (DB-60): each left row once
    /// if no right row matches, a left row with a NULL key included. Left
    /// columns only, placed and keyed as `Semi`.
    Anti,
}

/// One JOIN clause attached to a SELECT. The right side is always a
/// single table at this stage (3+-way joins compose by repeating). The
/// `on` predicate is `None` for implicit `FROM a, b` (cross product) and
/// `Some(p)` for explicit `JOIN b ON p`. WHERE filters are kept separate
/// — Phase 14's cost-based planner will revisit predicate pushdown.
///
/// `kind` distinguishes an inner join from a `LEFT OUTER JOIN` (H3b). For
/// `LeftOuter` the binder guarantees `on` is `Some` (an outer join without
/// an ON is meaningless — a cross product can never leave a row unmatched).
#[derive(Debug, Clone)]
pub struct JoinClause {
    pub right_table: String,
    pub right_alias: Option<String>,
    pub on: Option<Predicate>,
    pub kind: JoinKind,
}

/// One FROM-subquery (H4a, uncorrelated). `alias` is the name the outer
/// statement refers to it by (and the name that shadows any catalog table);
/// `plan` is the already-bound inner query; `schema` is its output columns,
/// computed by the binder (`select_output_schema` + captured output names /
/// the optional column-list alias) so the outer scope treats the derived
/// table exactly like a catalog table. Uncorrelated by construction — the
/// inner query is bound in a fresh scope with no reference to outer columns.
#[derive(Debug, Clone)]
pub struct DerivedTable {
    pub alias: String,
    pub plan: Box<LogicalPlan>,
    pub schema: Vec<ColumnDef>,
}

/// SQL-level aggregate function spec. The planner translates each
/// variant into the corresponding `execution::AggregateFn`. Each payload
/// is an `Expression` (H2a: aggregates over arithmetic, e.g. Q1's
/// `SUM(l_extendedprice * (1 - l_discount))`); any column references
/// inside are tuple-global indices (same convention as `Predicate`).
/// `PartialEq`/`Eq` so the binder can match an ORDER BY / HAVING
/// aggregate expression against the SELECT list's specs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AggregateSpec {
    CountStar,
    Count {
        arg: Expression,
        distinct: bool,
    },
    Sum(Expression),
    Min(Expression),
    Max(Expression),
    Avg(Expression),
    /// `string_agg(arg, delimiter [ORDER BY keys])`. Appended LAST (SQL-5),
    /// with `BoolAnd` / `BoolOr`, for bincode discriminant stability.
    StringAgg {
        arg: Expression,
        delimiter: Expression,
        order_by: Vec<(Expression, OrderDir)>,
    },
    BoolAnd(Expression),
    BoolOr(Expression),
}

impl AggregateSpec {
    /// The argument expression, or `None` for `COUNT(*)`. Mirrors the
    /// executor's `AggregateFn::arg`.
    pub fn arg(&self) -> Option<&Expression> {
        match self {
            AggregateSpec::CountStar => None,
            AggregateSpec::Count { arg, .. }
            | AggregateSpec::Sum(arg)
            | AggregateSpec::Min(arg)
            | AggregateSpec::Max(arg)
            | AggregateSpec::Avg(arg)
            | AggregateSpec::BoolAnd(arg)
            | AggregateSpec::BoolOr(arg)
            | AggregateSpec::StringAgg { arg, .. } => Some(arg),
        }
    }

    /// Output column type over a row of `input_types`. This is the single
    /// source of the aggregate type-promotion rules (the executor's
    /// `build_aggregate_schema` and the binder's `select_output_schema` both
    /// route through here): `COUNT`→`Int64`; `SUM(Int32/Int64)` promotes to
    /// `Int64` (overflow head room), `SUM(Decimal)` keeps its type;
    /// `MIN`/`MAX` preserve the argument type; `AVG` is `Decimal{18,4}` for
    /// integer inputs (a fractional result) and the input scale for Decimal.
    /// An argument whose type can't be inferred, or a non-numeric SUM/AVG,
    /// errors loudly rather than mistyping the output.
    pub fn output_type(&self, input_types: &[ColumnType]) -> Result<ColumnType> {
        match self {
            // COUNT is always Int64, but the argument must still be a typed
            // expression — matches the pre-refactor infer-then-type guard
            // (COUNT of an uninferable expression is a bad plan).
            AggregateSpec::CountStar => Ok(ColumnType::Int64),
            AggregateSpec::Count { arg, distinct } => {
                let label = if *distinct {
                    "COUNT(DISTINCT)"
                } else {
                    "COUNT"
                };
                let ty = require_arg_type(arg, input_types, label)?;
                if *distinct {
                    refuse_unconstrained_numeric(ty, "COUNT(DISTINCT ...)")?;
                }
                Ok(ColumnType::Int64)
            }
            AggregateSpec::Sum(arg) => match require_arg_type(arg, input_types, "SUM")? {
                ColumnType::Int32 | ColumnType::Int64 => Ok(ColumnType::Int64),
                // An unconstrained numeric sums at the larger scale (DB-04).
                ty @ (ColumnType::Decimal { .. } | ColumnType::Numeric) => Ok(ty),
                // NOTE (DB-01a): DOOMbench uses only MIN / MAX / COUNT on floats.
                ColumnType::Float8 => Err(Error::SqlParse(
                    "SUM of double precision is not supported".into(),
                )),
                other => Err(Error::SqlParse(format!(
                    "SUM of non-numeric type {:?} not supported",
                    other
                ))),
            },
            AggregateSpec::Min(arg) => require_arg_type(arg, input_types, "MIN"),
            AggregateSpec::Max(arg) => require_arg_type(arg, input_types, "MAX"),
            AggregateSpec::Avg(arg) => match require_arg_type(arg, input_types, "AVG")? {
                ColumnType::Int32 | ColumnType::Int64 => Ok(ColumnType::Decimal {
                    precision: 18,
                    scale: 4,
                }),
                ty @ ColumnType::Decimal { .. } => Ok(ty),
                ColumnType::Float8 => Err(Error::SqlParse(
                    "AVG of double precision is not supported".into(),
                )),
                // NOTE (DB-04): Postgres gives an unconstrained numeric's AVG
                // at least 16 fraction digits; this engine's AVG keeps the
                // input scale, which such a column does not have. DOOMbench
                // does not average one.
                ColumnType::Numeric => Err(Error::SqlParse(
                    "AVG of an unconstrained numeric is not supported; cast it to NUMERIC(p, s)"
                        .into(),
                )),
                other => Err(Error::SqlParse(format!(
                    "AVG of non-numeric type {:?} not supported",
                    other
                ))),
            },
            AggregateSpec::BoolAnd(arg) | AggregateSpec::BoolOr(arg) => {
                let label = if matches!(self, AggregateSpec::BoolAnd(_)) {
                    "bool_and"
                } else {
                    "bool_or"
                };
                match require_arg_type(arg, input_types, label)? {
                    ColumnType::Boolean => Ok(ColumnType::Boolean),
                    other => Err(Error::SqlParse(format!(
                        "{label} needs a boolean argument, got {other:?}"
                    ))),
                }
            }
            AggregateSpec::StringAgg {
                arg,
                delimiter,
                order_by,
            } => {
                for (what, expr) in [("argument", arg), ("delimiter", delimiter)] {
                    match require_arg_type(expr, input_types, "string_agg")? {
                        ColumnType::Varchar(_) | ColumnType::Char(_) => {}
                        other => {
                            return Err(Error::SqlParse(format!(
                                "string_agg {what} must be text, got {other:?}"
                            )))
                        }
                    }
                }
                for (key, _) in order_by {
                    require_arg_type(key, input_types, "string_agg ORDER BY")?;
                }
                // The result is at most STRING_CHARS_MAX characters, the
                // longest VARCHAR.
                Ok(ColumnType::Varchar(STRING_CHARS_MAX as u16))
            }
        }
    }

    /// Column name for the synthetic schema entry this aggregate emits. A
    /// bare-column argument keeps the "{fn}_{column}" naming (schema
    /// stability); any richer expression is "{fn}_expr".
    pub fn output_name(&self, input_columns: &[ColumnDef]) -> String {
        let prefix = match self {
            AggregateSpec::CountStar => return "count_star".to_string(),
            AggregateSpec::Count {
                distinct: false, ..
            } => "count",
            AggregateSpec::Count { distinct: true, .. } => "count_distinct",
            AggregateSpec::Sum(_) => "sum",
            AggregateSpec::Min(_) => "min",
            AggregateSpec::Max(_) => "max",
            AggregateSpec::Avg(_) => "avg",
            AggregateSpec::StringAgg { .. } => "string_agg",
            AggregateSpec::BoolAnd(_) => "bool_and",
            AggregateSpec::BoolOr(_) => "bool_or",
        };
        match self.arg() {
            Some(Expression::Column(i)) => format!("{}_{}", prefix, input_columns[*i].name),
            _ => format!("{}_expr", prefix),
        }
    }
}

/// The static type an aggregate argument produces over `input_types`, or a
/// loud error naming the aggregate when it can't be inferred (mirrors
/// `eval_binary_op` — the accumulator and output type are picked from this
/// and MUST match the runtime values).
/// NOTE (DB-04): grouping and DISTINCT hash `Value`s, whose decimal
/// equality is per scale, so 1.5 and 1.50 of an unconstrained numeric would
/// make two groups where Postgres makes one. Refused until a grouping key
/// compares numerics by value; DOOMbench groups none.
fn refuse_unconstrained_numeric(ty: ColumnType, clause: &str) -> Result<()> {
    if ty == ColumnType::Numeric {
        return Err(Error::SqlParse(format!(
            "{clause} over an unconstrained numeric is not supported; cast it to NUMERIC(p, s)"
        )));
    }
    Ok(())
}

fn require_arg_type(
    arg: &Expression,
    input_types: &[ColumnType],
    label: &str,
) -> Result<ColumnType> {
    arg.column_type(input_types)
        .ok_or_else(|| Error::SqlParse(format!("{}: cannot infer argument type", label)))
}

/// SQL-level sort direction. Separate from `execution::SortDir` so the
/// SQL IR has no executor dependency; the planner translates between
/// them. `Hash` because the memo keys winners by order requirement
/// (17-B), and `OrderDir` is part of that key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OrderDir {
    Asc,
    Desc,
}

/// The subquery plans a DML statement carries: the same three slot-indexed
/// lists as `LogicalPlan::Select` (scalar → `SubqueryResult`, IN/EXISTS →
/// `InSubquery`, correlated → `CorrelatedScalar` / `CorrelatedExists`). Empty
/// for a statement without a subquery.
#[derive(Debug, Clone, Default)]
pub struct SubqueryPlans {
    pub scalar: Vec<LogicalPlan>,
    pub in_sets: Vec<LogicalPlan>,
    pub correlated: Vec<LogicalPlan>,
}

impl SubqueryPlans {
    fn substitute_params(self, params: &[Value]) -> Result<SubqueryPlans> {
        let each = |plans: Vec<LogicalPlan>| {
            plans
                .into_iter()
                .map(|p| p.substitute_params(params))
                .collect::<Result<Vec<_>>>()
        };
        Ok(SubqueryPlans {
            scalar: each(self.scalar)?,
            in_sets: each(self.in_sets)?,
            correlated: each(self.correlated)?,
        })
    }
}

impl LogicalPlan {
    /// The three subquery lists of a statement that carries them (`Select`,
    /// `Update`, `Delete`) as `(scalar, in_sets, correlated)`; `None` for
    /// every other shape.
    pub fn subquery_lists(&self) -> Option<(&[LogicalPlan], &[LogicalPlan], &[LogicalPlan])> {
        match self {
            LogicalPlan::Select {
                scalar_subqueries,
                in_subqueries,
                correlated_subqueries,
                ..
            } => Some((scalar_subqueries, in_subqueries, correlated_subqueries)),
            LogicalPlan::Update { subqueries, .. } | LogicalPlan::Delete { subqueries, .. } => {
                Some((
                    &subqueries.scalar,
                    &subqueries.in_sets,
                    &subqueries.correlated,
                ))
            }
            _ => None,
        }
    }

    /// Walk the plan tree and substitute every `Expression::Parameter(i)`
    /// with `Expression::Literal(params[i])`. Used by
    /// `PreparedStatement::execute` to bind parameters before planning.
    pub fn substitute_params(self, params: &[Value]) -> crate::common::Result<LogicalPlan> {
        match self {
            LogicalPlan::Select {
                table,
                joins,
                derived,
                scalar_subqueries,
                in_subqueries,
                correlated_subqueries,
                projection,
                aggregates,
                select_list,
                filter,
                order_by,
                having,
                limit,
            } => {
                // Parameters can appear inside a derived table's inner query
                // (e.g. `WHERE col = ?`), so substitute recursively there too.
                let derived = derived
                    .into_iter()
                    .map(|d| {
                        Ok::<DerivedTable, crate::common::Error>(DerivedTable {
                            alias: d.alias,
                            plan: Box::new(d.plan.substitute_params(params)?),
                            schema: d.schema,
                        })
                    })
                    .collect::<crate::common::Result<Vec<_>>>()?;
                let joins = joins
                    .into_iter()
                    .map(|j| {
                        Ok::<JoinClause, crate::common::Error>(JoinClause {
                            right_table: j.right_table,
                            right_alias: j.right_alias,
                            on: match j.on {
                                Some(p) => Some(p.substitute_params(params)?),
                                None => None,
                            },
                            kind: j.kind,
                        })
                    })
                    .collect::<crate::common::Result<Vec<_>>>()?;
                let filter = match filter {
                    Some(p) => Some(p.substitute_params(params)?),
                    None => None,
                };
                let having = match having {
                    Some(p) => Some(p.substitute_params(params)?),
                    None => None,
                };
                let select_list = select_list
                    .into_iter()
                    .map(|e| e.substitute_params(params))
                    .collect::<crate::common::Result<Vec<_>>>()?;
                // An aggregate argument can hold a parameter too, for example
                // `COUNT(CAST($1 AS INT))`.
                let aggregates = aggregates
                    .into_iter()
                    .map(|a| a.substitute_params(params))
                    .collect::<crate::common::Result<Vec<_>>>()?;
                Ok(LogicalPlan::Select {
                    table,
                    joins,
                    derived,
                    // A subquery's inner plan may hold the statement's `$n`
                    // too (`id = (SELECT MAX(id) FROM t WHERE id < $1)`), so
                    // all three lists are substituted. Its subquery SLOTS stay
                    // its own: only `Parameter` is replaced.
                    scalar_subqueries: scalar_subqueries
                        .into_iter()
                        .map(|p| p.substitute_params(params))
                        .collect::<crate::common::Result<Vec<_>>>()?,
                    in_subqueries: in_subqueries
                        .into_iter()
                        .map(|p| p.substitute_params(params))
                        .collect::<crate::common::Result<Vec<_>>>()?,
                    correlated_subqueries: correlated_subqueries
                        .into_iter()
                        .map(|p| p.substitute_params(params))
                        .collect::<crate::common::Result<Vec<_>>>()?,
                    projection,
                    aggregates,
                    select_list,
                    filter,
                    order_by,
                    having,
                    limit,
                })
            }
            LogicalPlan::Insert { table, rows } => {
                let rows = rows
                    .into_iter()
                    .map(|row| {
                        row.into_iter()
                            .map(|e| e.substitute_params(params))
                            .collect::<crate::common::Result<Vec<_>>>()
                    })
                    .collect::<crate::common::Result<Vec<_>>>()?;
                Ok(LogicalPlan::Insert { table, rows })
            }
            LogicalPlan::InsertSelect {
                table,
                source,
                conflict_key,
            } => Ok(LogicalPlan::InsertSelect {
                table,
                source: Box::new(source.substitute_params(params)?),
                conflict_key,
            }),
            LogicalPlan::JoinedWrite {
                table,
                source,
                set_columns,
            } => Ok(LogicalPlan::JoinedWrite {
                table,
                source: Box::new(source.substitute_params(params)?),
                set_columns,
            }),
            LogicalPlan::Update {
                table,
                set_clauses,
                filter,
                subqueries,
            } => {
                let set_clauses = set_clauses
                    .into_iter()
                    .map(|(idx, expr)| {
                        Ok::<_, crate::common::Error>((idx, expr.substitute_params(params)?))
                    })
                    .collect::<crate::common::Result<Vec<_>>>()?;
                let filter = match filter {
                    Some(p) => Some(p.substitute_params(params)?),
                    None => None,
                };
                Ok(LogicalPlan::Update {
                    table,
                    set_clauses,
                    filter,
                    subqueries: subqueries.substitute_params(params)?,
                })
            }
            LogicalPlan::Delete {
                table,
                filter,
                subqueries,
            } => {
                let filter = match filter {
                    Some(p) => Some(p.substitute_params(params)?),
                    None => None,
                };
                Ok(LogicalPlan::Delete {
                    table,
                    filter,
                    subqueries: subqueries.substitute_params(params)?,
                })
            }
            // Parameters may sit in the start and in the step.
            LogicalPlan::RecursiveUnion { start, step } => Ok(LogicalPlan::RecursiveUnion {
                start: Box::new(start.substitute_params(params)?),
                step: Box::new(step.substitute_params(params)?),
            }),
            // Parameters may sit in the arguments and in the input.
            LogicalPlan::TableFunction { input, call } => Ok(LogicalPlan::TableFunction {
                input: Box::new(input.substitute_params(params)?),
                call: call.map_arguments(|e| e.substitute_params(params))?,
            }),
            LogicalPlan::RowNumber { input, partition } => Ok(LogicalPlan::RowNumber {
                input: Box::new(input.substitute_params(params)?),
                partition,
            }),
            // The casts read only columns.
            LogicalPlan::UnionAll { branches, casts } => Ok(LogicalPlan::UnionAll {
                branches: branches
                    .into_iter()
                    .map(|b| b.substitute_params(params))
                    .collect::<Result<_>>()?,
                casts,
            }),
            // EXPLAIN plans the inner statement, so its parameters must be
            // bound (or refused) like any other statement's.
            LogicalPlan::Explain(inner) => Ok(LogicalPlan::Explain(Box::new(
                inner.substitute_params(params)?,
            ))),
            // No parameters in DDL, transaction control, ANALYZE or the work table.
            plan @ (LogicalPlan::CreateTable { .. }
            | LogicalPlan::CreateTableWithIndexes { .. }
            | LogicalPlan::DropTable { .. }
            | LogicalPlan::CreateView { .. }
            | LogicalPlan::DropView { .. }
            | LogicalPlan::CreateIndex { .. }
            | LogicalPlan::Analyze { .. }
            | LogicalPlan::BeginTxn
            | LogicalPlan::CommitTxn
            | LogicalPlan::AbortTxn
            | LogicalPlan::WorkTable) => Ok(plan),
        }
    }

    /// Walk the plan tree and substitute every `Expression::SubqueryResult(i)`
    /// with `Expression::Literal(values[i])`. The session calls this AFTER it
    /// has run each uncorrelated scalar subquery, splicing each result in as a
    /// literal — a SEPARATE pass from `substitute_params` (user parameters), on
    /// a SEPARATE `Expression` namespace, so a prepared statement's `$N` values
    /// and its scalar-subquery slots never collide. SELECT, UPDATE and DELETE
    /// carry scalar subqueries; every other shape passes through unchanged.
    pub fn substitute_subquery_results(
        self,
        values: &[Value],
    ) -> crate::common::Result<LogicalPlan> {
        match self {
            LogicalPlan::Select {
                table,
                joins,
                derived,
                scalar_subqueries,
                in_subqueries,
                correlated_subqueries,
                projection,
                aggregates,
                select_list,
                filter,
                order_by,
                having,
                limit,
            } => {
                // H4d: `values` are THIS Select's OWN scalar-subquery results,
                // indexed by ITS OWN `SubqueryResult` slots — a per-Select
                // namespace. A derived table's inner Select has its OWN
                // `scalar_subqueries` list and its OWN slot numbering, resolved
                // separately (`Session::resolve_subqueries` recurses into
                // `derived` bottom-up, baking each derived plan against its own
                // values). So DO NOT recurse into `derived` here — substituting
                // this Select's values into a derived plan's identically-numbered
                // slots would splice the wrong subquery result (the namespace
                // collision). Carry `derived` through untouched.
                let joins = joins
                    .into_iter()
                    .map(|j| {
                        Ok::<JoinClause, crate::common::Error>(JoinClause {
                            right_table: j.right_table,
                            right_alias: j.right_alias,
                            on: match j.on {
                                Some(p) => Some(p.substitute_subquery_results(values)?),
                                None => None,
                            },
                            kind: j.kind,
                        })
                    })
                    .collect::<crate::common::Result<Vec<_>>>()?;
                let filter = match filter {
                    Some(p) => Some(p.substitute_subquery_results(values)?),
                    None => None,
                };
                let having = match having {
                    Some(p) => Some(p.substitute_subquery_results(values)?),
                    None => None,
                };
                let select_list = select_list
                    .into_iter()
                    .map(|e| e.substitute_subquery_results(values))
                    .collect::<crate::common::Result<Vec<_>>>()?;
                Ok(LogicalPlan::Select {
                    table,
                    joins,
                    derived,
                    // The inner plans are separate statements with their own
                    // slot spaces, resolved when the session runs each; carry
                    // all three lists through untouched.
                    scalar_subqueries,
                    in_subqueries,
                    correlated_subqueries,
                    projection,
                    aggregates,
                    select_list,
                    filter,
                    order_by,
                    having,
                    limit,
                })
            }
            // A DML statement's own slots, in its SET values and WHERE.
            LogicalPlan::Update {
                table,
                set_clauses,
                filter,
                subqueries,
            } => Ok(LogicalPlan::Update {
                table,
                set_clauses: set_clauses
                    .into_iter()
                    .map(|(idx, e)| Ok((idx, e.substitute_subquery_results(values)?)))
                    .collect::<crate::common::Result<Vec<_>>>()?,
                filter: match filter {
                    Some(p) => Some(p.substitute_subquery_results(values)?),
                    None => None,
                },
                subqueries,
            }),
            LogicalPlan::Delete {
                table,
                filter,
                subqueries,
            } => Ok(LogicalPlan::Delete {
                table,
                filter: match filter {
                    Some(p) => Some(p.substitute_subquery_results(values)?),
                    None => None,
                },
                subqueries,
            }),
            // No scalar subqueries reach substitution in any other shape.
            other => Ok(other),
        }
    }

    /// Substitute every `Expression::OuterRef(k)` with `Literal(values[k])`
    /// (H4c) — the per-outer-row step the correlated evaluator runs on an inner
    /// template before planning it into a plain, uncorrelated query. `OuterRef`
    /// lives wherever the inner query's expressions do — its WHERE `filter`,
    /// join `ON`s, `HAVING`, aggregate arguments, and `select_list`. A correlated
    /// template's own subquery lists (`scalar_subqueries` / `in_subqueries` /
    /// `correlated_subqueries`) are EMPTY — the binder rejects a subquery nested
    /// inside a correlated one (`reject_nested_subqueries_in_correlated`), so the
    /// session's evaluator runs this template with empty sets. A `derived` table
    /// MAY be present, but the binder proves it is subquery-free
    /// (`plan_contains_any_subquery`) and bound in a fresh scope, so it carries no
    /// `OuterRef` — nothing to recurse into either. `projection` / `order_by` are
    /// plain indices with no `OuterRef`. A non-SELECT template is a binder bug —
    /// every correlated subquery binds to a SELECT.
    pub fn substitute_outer_refs(self, values: &[Value]) -> Result<LogicalPlan> {
        match self {
            LogicalPlan::Select {
                table,
                joins,
                derived,
                scalar_subqueries,
                in_subqueries,
                correlated_subqueries,
                projection,
                aggregates,
                select_list,
                filter,
                order_by,
                having,
                limit,
            } => {
                let joins = joins
                    .into_iter()
                    .map(|j| {
                        Ok::<JoinClause, Error>(JoinClause {
                            right_table: j.right_table,
                            right_alias: j.right_alias,
                            on: match j.on {
                                Some(p) => Some(p.substitute_outer_refs(values)?),
                                None => None,
                            },
                            kind: j.kind,
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                let aggregates = aggregates
                    .into_iter()
                    .map(|a| a.substitute_outer_refs(values))
                    .collect::<Result<Vec<_>>>()?;
                let select_list = select_list
                    .into_iter()
                    .map(|e| e.substitute_outer_refs(values))
                    .collect::<Result<Vec<_>>>()?;
                let filter = match filter {
                    Some(p) => Some(p.substitute_outer_refs(values)?),
                    None => None,
                };
                let having = match having {
                    Some(p) => Some(p.substitute_outer_refs(values)?),
                    None => None,
                };
                Ok(LogicalPlan::Select {
                    table,
                    joins,
                    // A template's own subquery lists are always empty
                    // (subqueries-in-templates are binder-rejected). `derived`
                    // MAY hold a plain derived table, but the binder proves it is
                    // subquery-free (`plan_contains_any_subquery`) and
                    // fresh-scoped, so it cannot carry an `OuterRef` — the
                    // pass-through is sound for that reason, not because the field
                    // is always empty.
                    derived,
                    scalar_subqueries,
                    in_subqueries,
                    correlated_subqueries,
                    projection,
                    aggregates,
                    select_list,
                    filter,
                    order_by,
                    having,
                    limit,
                })
            }
            other => Err(Error::Internal(format!(
                "substitute_outer_refs: correlated template is not a SELECT: {:?}",
                std::mem::discriminant(&other)
            ))),
        }
    }

    /// Call `f` on every runtime subquery slot of a query plan: a SELECT's
    /// filter, join ONs, HAVING, select list and aggregate arguments, and the
    /// same in every derived table, recursive start and step, and table
    /// function input below it. The session renumbers a derived plan's slots
    /// with this when it appends that plan's sets and evaluators to the
    /// statement-global slices. The three subquery lists are separate
    /// statements with their own slot spaces and are not visited. A table
    /// function's arguments are bound without a subquery context, so they
    /// hold no slot.
    pub fn for_each_subquery_slot(&mut self, f: &mut dyn FnMut(SubquerySlice, &mut usize)) {
        match self {
            // Every field named, so a new expression-holding field fails to
            // compile here instead of leaving its slots unshifted.
            LogicalPlan::Select {
                table: _,
                joins,
                derived,
                scalar_subqueries: _,
                in_subqueries: _,
                correlated_subqueries: _,
                projection: _,
                aggregates,
                select_list,
                filter,
                order_by: _,
                having,
                limit: _,
            } => {
                for p in joins.iter_mut().filter_map(|j| j.on.as_mut()) {
                    p.for_each_subquery_slot(f);
                }
                for p in filter.iter_mut().chain(having.iter_mut()) {
                    p.for_each_subquery_slot(f);
                }
                for e in select_list.iter_mut() {
                    e.for_each_subquery_slot(f);
                }
                for a in aggregates.iter_mut() {
                    a.for_each_subquery_slot(f);
                }
                for d in derived.iter_mut() {
                    d.plan.for_each_subquery_slot(f);
                }
            }
            LogicalPlan::RecursiveUnion { start, step } => {
                start.for_each_subquery_slot(f);
                step.for_each_subquery_slot(f);
            }
            LogicalPlan::TableFunction { input, .. } | LogicalPlan::RowNumber { input, .. } => {
                input.for_each_subquery_slot(f)
            }
            LogicalPlan::UnionAll { branches, casts: _ } => {
                for b in branches {
                    b.for_each_subquery_slot(f);
                }
            }
            LogicalPlan::WorkTable => {}
            other => unreachable!(
                "for_each_subquery_slot: not a query plan: {:?}",
                std::mem::discriminant(other)
            ),
        }
    }
}

impl AggregateSpec {
    /// Substitute prepared-statement parameters in this aggregate's argument.
    fn substitute_params(self, params: &[Value]) -> Result<AggregateSpec> {
        Ok(match self {
            AggregateSpec::CountStar => AggregateSpec::CountStar,
            AggregateSpec::Count { arg, distinct } => AggregateSpec::Count {
                arg: arg.substitute_params(params)?,
                distinct,
            },
            AggregateSpec::Sum(e) => AggregateSpec::Sum(e.substitute_params(params)?),
            AggregateSpec::Min(e) => AggregateSpec::Min(e.substitute_params(params)?),
            AggregateSpec::Max(e) => AggregateSpec::Max(e.substitute_params(params)?),
            AggregateSpec::Avg(e) => AggregateSpec::Avg(e.substitute_params(params)?),
            AggregateSpec::BoolAnd(e) => AggregateSpec::BoolAnd(e.substitute_params(params)?),
            AggregateSpec::BoolOr(e) => AggregateSpec::BoolOr(e.substitute_params(params)?),
            AggregateSpec::StringAgg {
                arg,
                delimiter,
                order_by,
            } => AggregateSpec::StringAgg {
                arg: arg.substitute_params(params)?,
                delimiter: delimiter.substitute_params(params)?,
                order_by: order_by
                    .into_iter()
                    .map(|(key, dir)| Ok((key.substitute_params(params)?, dir)))
                    .collect::<Result<Vec<_>>>()?,
            },
        })
    }

    /// Call `f` on every runtime subquery slot in this aggregate's
    /// expressions; see `LogicalPlan::for_each_subquery_slot`.
    pub(crate) fn for_each_subquery_slot(&mut self, f: &mut dyn FnMut(SubquerySlice, &mut usize)) {
        match self {
            AggregateSpec::CountStar => {}
            AggregateSpec::Count { arg, .. }
            | AggregateSpec::Sum(arg)
            | AggregateSpec::Min(arg)
            | AggregateSpec::Max(arg)
            | AggregateSpec::Avg(arg)
            | AggregateSpec::BoolAnd(arg)
            | AggregateSpec::BoolOr(arg) => arg.for_each_subquery_slot(f),
            AggregateSpec::StringAgg {
                arg,
                delimiter,
                order_by,
            } => {
                arg.for_each_subquery_slot(f);
                delimiter.for_each_subquery_slot(f);
                for (key, _) in order_by.iter_mut() {
                    key.for_each_subquery_slot(f);
                }
            }
        }
    }

    /// Substitute `OuterRef` in this aggregate's argument (H4c). `COUNT(*)` has
    /// no argument; every other variant carries one expression.
    pub(crate) fn substitute_outer_refs(self, values: &[Value]) -> Result<AggregateSpec> {
        Ok(match self {
            AggregateSpec::CountStar => AggregateSpec::CountStar,
            AggregateSpec::Count { arg, distinct } => AggregateSpec::Count {
                arg: arg.substitute_outer_refs(values)?,
                distinct,
            },
            AggregateSpec::Sum(e) => AggregateSpec::Sum(e.substitute_outer_refs(values)?),
            AggregateSpec::Min(e) => AggregateSpec::Min(e.substitute_outer_refs(values)?),
            AggregateSpec::Max(e) => AggregateSpec::Max(e.substitute_outer_refs(values)?),
            AggregateSpec::Avg(e) => AggregateSpec::Avg(e.substitute_outer_refs(values)?),
            AggregateSpec::BoolAnd(e) => AggregateSpec::BoolAnd(e.substitute_outer_refs(values)?),
            AggregateSpec::BoolOr(e) => AggregateSpec::BoolOr(e.substitute_outer_refs(values)?),
            AggregateSpec::StringAgg {
                arg,
                delimiter,
                order_by,
            } => AggregateSpec::StringAgg {
                arg: arg.substitute_outer_refs(values)?,
                delimiter: delimiter.substitute_outer_refs(values)?,
                order_by: order_by
                    .into_iter()
                    .map(|(key, dir)| Ok((key.substitute_outer_refs(values)?, dir)))
                    .collect::<Result<Vec<_>>>()?,
            },
        })
    }
}

/// Output columns of a grouped / whole-table aggregate: the group-key
/// columns (cloned from `input` at `group_by` indices, in that order) then
/// one synthetic column per aggregate, typed and named via `AggregateSpec`.
/// Aggregates unify as nullable (empty input → SUM/AVG/MIN/MAX NULL; COUNT
/// returns 0, but nullable keeps the schema simple and matches PostgreSQL).
/// One source of truth for aggregate output typing — the executor's
/// `build_aggregate_schema` and the binder's `select_output_schema` both
/// route through here.
pub fn aggregate_output_columns(
    input: &Schema,
    group_by: &[usize],
    aggregates: &[AggregateSpec],
) -> Result<Vec<ColumnDef>> {
    let input_types = input.column_types();
    for &c in group_by {
        refuse_unconstrained_numeric(input_types[c], "GROUP BY or DISTINCT")?;
    }
    let mut columns: Vec<ColumnDef> = group_by.iter().map(|&c| input.columns[c].clone()).collect();
    for agg in aggregates {
        columns.push(ColumnDef {
            name: agg.output_name(&input.columns),
            ty: agg.output_type(&input_types)?,
            nullable: true,
            default: None,
        });
    }
    Ok(columns)
}

/// Output columns of a row-level computed projection (H2b): one column per
/// expression, typed via `Expression::column_type` over `input`. A `None`
/// inference (e.g. `Varchar + Int`, or a scale-mismatched division) is a bad
/// plan and errors loudly. Nullability splits by arm: a bare `Column(i)` is a
/// passthrough and inherits the input column's flag; a computed column is
/// nullable (arithmetic can produce NULL even from non-nullable inputs). One
/// source of truth — the executor's `build_compute_schema` delegates here.
pub fn compute_output_columns(input: &Schema, exprs: &[Expression]) -> Result<Vec<ColumnDef>> {
    let types = input.column_types();
    let mut columns = Vec::with_capacity(exprs.len());
    for expr in exprs {
        let ty = expr.column_type(&types).ok_or_else(|| {
            Error::SqlParse(format!(
                "compute: cannot infer type of expression `{}`",
                expr
            ))
        })?;
        let (name, nullable) = match expr {
            Expression::Column(i) => (input.columns[*i].name.clone(), input.columns[*i].nullable),
            _ => ("expr".to_string(), true),
        };
        columns.push(ColumnDef {
            name,
            ty,
            nullable,
            default: None,
        });
    }
    Ok(columns)
}

/// Output columns of a bound `Select`, computed from the join-tuple `input`
/// schema (the FROM relations concatenated — the coordinate space the
/// binder resolves against). Mirrors the executor's final output shape
/// WITHOUT building an operator tree, so the binder can type a derived
/// table's schema:
///   - bare projection (aggregates + select_list empty): the selected input
///     columns (`SELECT *` = all input columns);
///   - ungrouped computed (select_list non-empty): a Compute over the input;
///   - aggregated: the aggregate output row (keys ++ aggregates), then a
///     Compute over that row when `select_list` carries a display.
pub fn select_output_schema(
    input: &Schema,
    projection: &[usize],
    aggregates: &[AggregateSpec],
    select_list: &[Expression],
) -> Result<Vec<ColumnDef>> {
    if aggregates.is_empty() {
        if select_list.is_empty() {
            // Bare projection; an empty projection is `SELECT *`.
            if projection.is_empty() {
                Ok(input.columns.clone())
            } else {
                Ok(projection
                    .iter()
                    .map(|&i| input.columns[i].clone())
                    .collect())
            }
        } else {
            // Ungrouped computed display: Compute over the input tuple.
            compute_output_columns(input, select_list)
        }
    } else {
        // The aggregate output row: group keys (in `projection`) ++ aggregates.
        let agg_columns = aggregate_output_columns(input, projection, aggregates)?;
        if select_list.is_empty() {
            Ok(agg_columns)
        } else {
            // Computed display sits above the aggregate, so it types against
            // the aggregate output row, not the input.
            let agg_schema = Schema {
                name: input.name.clone(),
                table_id: input.table_id,
                columns: agg_columns,
                primary_key: vec![],
            };
            compute_output_columns(&agg_schema, select_list)
        }
    }
}
