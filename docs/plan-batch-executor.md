# Design: a batch execution model

Status: the owner decided on 2026-12-18 that the batch executor is built
with Apache Arrow arrays and kernels. The Arrow dependency in the core
crate `idb-sql` on `main` is accepted. This document splits the build into
small steps that each land through the gate.

## Goal

The DOOMbench frame query must reach 30 frames per second on a Mac mini M2
Pro. On the development laptop this is about 0.08 seconds per repeated
frame. A repeated frame is the same frame query run 20 times in a row on
one server, and the table below reports the median wall time of those
runs.

| Executor | Repeated frame, median wall seconds, laptop |
|---|---|
| Row executor (`Volcano`) on `main` | 0.262 / 0.264 / 0.263 |
| Target | about 0.08 |

The earlier goal in this document was 0.2 seconds for the first frame. The
repeated frame is the new measure. The first run of a repeated series is
slower (0.40 s in the row-executor timer run).

## The seam

This design touches one seam: `ExecutionModel` in
`crates/idb-sql/src/execution/model.rs`. A model receives a `PhysOp` plan
and returns rows. Two models exist: `Volcano` (one row per call, pull) and
`Push` (one row per call, push). The session holds the choice in the enum
`ExecModel`. This design adds a third model, `Batch`. The planner, the
binder, the storage engines, and the stored format do not change.

A batch is a group of up to 1024 rows that moves through the plan as one
unit. A batch holds one array per column, not one array per row.

## Why the row models are slow on this query

Each row pays these costs in every operator it passes:

- one call through a `Box<dyn Executor>`;
- one new `Vec<Value>` for the row, and often a copy of the old one;
- one boxed closure call per expression node, with a type test on each
  `Value`.

The frame query moves a few hundred thousand intermediate rows through
about ten operators. The stored tables are small. The cost is in the
intermediate rows.

## Spike results

Two spikes built the batch model on branches. Neither is for landing.

- Spike 1 (`spike-batch-hand`): column arrays written by hand.
- Spike 2 (`spike-batch-arrow`): Arrow arrays and kernels.

The coordinator compared both with the row executor on 2026-12-18 on the
laptop. The run used 3 interleaved passes of 20 repeated frames each. The
raw output is in the scratchpad file `quiet5/summary.txt`.

| Executor | Pass 1 | Pass 2 | Pass 3 | Speedup over row |
|---|---|---|---|---|
| Row executor | 0.262 | 0.264 | 0.263 | 1.00 times |
| Spike 1, by hand | 0.137 | 0.138 | 0.138 | 1.91 times |
| Spike 2, Arrow | 0.118 | 0.117 | 0.116 | 2.25 times |

Spike 2 is 1.45 times short of the 0.08 second target (0.116 against
0.08). The steps below must find the rest.

### Where the time goes

The spikes print a timer per operator. The sum of the exclusive times for
one frame, with the timers on, was 667.9 ms for the row executor, 329.1 ms
for spike 1, and 200.1 ms for spike 2. The timers add cost of their own, so
these sums are larger than the wall times above.

In spike 2 the remaining time is:

| Part | Share of the 200.1 ms |
|---|---|
| Hash aggregate | 26% |
| Hash join | 16% |
| Expression kernels | 15% |
| Row operators behind the bridge | 13% |
| Scan building | 10% |
| Recursive union | 5% |
| Sort | 4% |

The shares do not add to 100%. The rest is spread over small items such as
the plan analysis (9.1 ms) and teardown (1.6 ms).

The table shows the exclusive time of the costs that the batch model
changed most:

| Cost | Row executor | Spike 2 |
|---|---|---|
| Hash join, exclusive | 210.8 ms | 28.2 ms (plus 4.0 ms build) |
| Computed columns, exclusive | 116.1 ms | 0.8 ms |
| Hash aggregate, exclusive | 77.8 ms | 8.7 ms (plus 40.1 ms in key, update, and finalize) |
| Building the plan tree, `SeqScan` | 63.4 ms | 19.5 ms |
| Nested loop join | 32.7 ms | 1.4 ms |

About 6% of the gain of both spikes comes from keeping base table scans
between recursion rounds. The row executor could also do that. It is not a
batch feature, and step 6 names it as a task that can land for both
models.

### What the spikes left per row

Spike 2 still runs these per row, behind the bridge or in fallback code:

- functions with more than one argument;
- Decimal casts and Decimal arithmetic;
- comparisons between mixed types;
- every aggregate state update, including `string_agg`;
- `TableFunctionScan`, `RowNumber`, `SeqScan`, `PkLookup`, `OneRow`.

### Shortcuts a real build cannot keep

- On any fault the spike falls back to rows for the whole batch. The
  engine must report the exact error of the exact row (see the rules
  below).
- An environment variable switched the model. The real switch is a
  session setting.
- The spike copies Utf8 columns when a row operator reads them.
- Decimal, Char, and date values have no Arrow form. They stay as
  `Value`-based columns.
- The spike has no property tests of the kernels.

## Decision: Apache Arrow

The owner chose Arrow on 2026-12-18 and accepts the dependency in
`idb-sql` on `main`.

Spike 2 added these crates at version 60.2.0: `arrow-array`,
`arrow-buffer`, `arrow-schema`, `arrow-arith`, `arrow-ord`, `arrow-cast`
(default features off), and `arrow-select`. They bring 16 transitive
crates. The costs measured in spike 2:

- A clean release build of `idb-pgserver` takes about 2.6 times the CPU
  time. The clean build log shows 15 minutes 3 seconds wall and 20 minutes
  10 seconds user time.
- The binary grows from 15.8 MB to 29.3 MB.

Arrow gives 2.25 times over the row executor. Hand-written columns give
1.91 times. The batch model needs the hand-written loops anyway where the
engine and Arrow differ (next section).

## Options

### Option A: batches of rows

Operators pass `Vec<Tuple>` in place of one `Tuple`. Expressions still run
per row on `Value`. Not measured. Not chosen.

### Option B: column batches for every operator

Every operator and every expression gets a column form. This copies all of
expression evaluation (`sql/ir/expr.rs` has about 3000 lines) and risks
differences in every NULL and error case. Not chosen.

### Option C: column batches for the hot operators, a bridge for the rest (chosen)

The batch model has its own form of the operators that the frame query and
TPC-H spend time in. Every other operator runs as the existing `Executor`
behind a bridge that turns rows into batches. `Push` already uses the same
method (`ExecutorSource`). A second bridge turns batches back into rows for
the parts of the plan that stay row based.

The owner chose option C on 2026-12-17. Both spikes built it.

## Design of option C

### Types

A `Batch` holds up to `BATCH_ROW_COUNT_MAX` (1024) rows. Each column is an
Arrow `ArrayRef`. Arrow arrays carry their own validity bits, so no
separate NULL type is needed.

```rust
pub struct Batch {
    columns: Vec<ArrayRef>,
    row_count: usize,
}

pub trait BatchOperator: Send {
    fn next_batch(&mut self) -> Result<Option<Batch>>;
    fn schema(&self) -> &Schema;
}
```

Types with no Arrow form (Decimal, Char, dates) use a column that holds a
list of the engine's `Value` type (owner decision 8). A selection vector is not part of the
first design. Step 8 adds it only if a measurement supports it.

### Bridges

- `RowToBatch` wraps an `Executor` and collects up to 1024 rows into a
  `Batch`.
- `BatchToRow` wraps a `BatchOperator` and is an `Executor`.

With these two, every operator can run in the batch model on day one. Each
later step replaces a bridged operator with its batch form.

### Rules that keep the answers equal

- NULL: results follow the rules `Value` uses today.
- Errors: a row that a filter removed must not raise an error. When the
  batch run of a plan ends in any error, the plan runs again under
  `Volcano`, and the caller gets the row model's answer: its error, or its
  rows if the row model succeeds (owner decision 10). A batch evaluates
  rows in another order than the row model, and it reads ahead of a
  consumer that stops early, so its own error may differ from the row
  model's (Q-124) or may come from a row the row model never reads. A
  batch operator must give the row model's rows when no error comes, and
  an error whenever its row operator gives one.
- The rerun is valid only if the failed run had no visible effect. The
  model returns all rows of a plan at its end, so no row leaves before the
  error. A run that entered a write phase (the write operators mark it
  before their first write) is not run again: its error is returned as
  is. The rerun reads through the same engine handle, so it sees the
  snapshot the failed run saw.
- A rerun may call `nextval` a second time. The counter then has a gap,
  never a duplicate, as Postgres allows (owner decision 11).
- A failing CAST uses the same error cell as today (`take_cast_fault`).
- Row order: an operator keeps the order of its input, as the row form
  does, so that results without ORDER BY stay equal across models.
- Limits: every hash table and every materialized side keeps the bound it
  has today (`MAX_GROUP_COUNT`, the 2^20 row bound of the work table).

### Recursive union

The step plan is built once per statement. Each round resets the step and
points its work table scan at the new rows. The hash tables of joins whose
inner side does not read the work table stay built across rounds (DB-60
does this today for semi and anti joins only). Base table scans that do not
depend on the work table also stay built between rounds.

### Scans

Storage stays row based. Until step 7, a scan runs through `RowToBatch`.
Step 7 adds a decoder that writes stored rows straight into column arrays,
1024 rows at a time. No stored format changes.

## Rules where Arrow differs from the engine

The engine semantics always win. Spike 2 found seven places where an Arrow
kernel gives a different answer from the row evaluator. For each, this is
the rule the build must follow. Every rule gets a property test that
compares the batch result with the row evaluator on random columns with
NULLs, including the edge values named in the rule.

Where the spike fell back to rows for the whole batch on any fault, the
build must report the exact error of the exact row. The fallback may stay
as the way to find that row, but the result must be the error the row
model reports. Rows that an earlier filter removed must not raise.

1. Float arithmetic errors. The engine raises an error on division by
   zero, overflow, and underflow of floats. Arrow returns infinity or NaN.
   Rule: run the kernel, then post-check the result and the divisor. If a
   row fails, re-evaluate that batch row by row with the row evaluator and
   return its error. Where the post-check is not exact, use a custom loop
   over the Arrow buffers.
2. Integer checked arithmetic. The engine uses checked integer arithmetic
   and raises an error on overflow. Rule: use only the checked Arrow
   kernels, never the wrapping ones. Map a failure to the engine error by
   re-evaluating the failing batch row by row.
3. Float comparison of -0.0 and NaN. The engine and the Arrow comparison
   kernels order these values differently. Rule: for float columns, use a
   custom loop over the Arrow buffers that calls the engine comparator
   (the canonical comparator). Test with -0.0, 0.0, NaN, and infinities.
4. Float to integer cast. The engine rounds half to even. Arrow truncates.
   Rule: use a custom loop that applies the engine rounding and the engine
   range check, and records a failure in `take_cast_fault`.
5. No Arrow kernel for `cos`, `sin`, and `floor`. Rule: a custom loop over
   the Arrow buffers that calls the same Rust function as the row
   evaluator. Any other function without a kernel follows this rule.
6. Sort. Arrow orders floats by total order and its sort is not stable. The
   engine sort is stable and uses the engine comparator. Rule: sort an
   index array with a stable sort and the engine comparator, then gather
   the rows with an Arrow `take`. Do not call the Arrow sort kernels.
7. AND and OR. The Arrow Kleene kernels take two finished arrays. The
   engine evaluates the right side only on the rows the left side does not
   decide, so the right side cannot raise an error on a decided row.
   Rule: evaluate the left side, select the undecided rows, evaluate the
   right side on that subset only, scatter the result back, then combine
   with the Kleene kernel. CASE follows the same rule per branch.

## Verification

All eight paths in `CLAUDE.md` apply. The row models stay. They are the
reference that the batch model is compared with in every test.

| # | Path | What covers the batch model |
|---|------|------------------------------|
| 1 | Conformance contracts | The batch model needs no new storage contract. A `BatchOperator` contract test runs every batch operator against its row operator on the same input, through one registry list. |
| 2 | Equivalence differentials | `ExecModel::Batch` joins the list of models in the existing equivalence tests (one registry line, no copied tests). Every test that runs 3 planners and 2 models runs under 3 models. |
| 3 | Golden pins | EXPLAIN output does not change because all models share `PhysOp`. The sqllogictest corpus (`tests/slt/`) runs under the batch model and must match the same golden files. |
| 4 | Property-based workloads | One property test per kernel and per difference rule: random columns with NULLs, compared with the row evaluator. Operator streams compare batch and row output on random inputs. |
| 5 | Crash-recovery sweep | The batch model does not change the write path. All writes run behind the bridge. The sweep runs once with the session set to `Batch` to prove this. |
| 6 | `shuttle` model checking | The batch model adds no shared mutable state across threads. Step 6 (kept scans and reset steps) adds a check that a reused step plan holds no state from the earlier statement. |
| 7 | Fuzzing | No new decode surface until step 7. The scan decoder in step 7 is a decode surface and gets a proptest or fuzz target that compares it with the row decoder. |
| 8 | Isolation checking | Reads under `Batch` see the same snapshot as the row models. Hermitage runs under `Batch`. The Elle script is unchanged because writes stay row based. |

Further checks for every step:

- `cargo-mutants` on the kernel module and on each new operator module,
  whole modules, with N of N killed or the survivors recorded.
- The DOOMbench comparison tool (`scripts/doombench/equiv.py`) on the frame
  and on the 12-tick scenario with shots, with the server set to the batch
  model.
- `tpch --validate` under the batch model, 22 of 22.
- The repeated-frame measurement: 3 interleaved passes of 20 runs, median
  wall seconds, row model as the control on the same build.

## Plan in steps

Each step lands through the gate on its own, as one task. The batch model
stays behind the `ExecModel` seam and a session switch. The default stays
the row model until step 9, so every step is safe to land.

The order follows the suggested order. One change: the bridge and the test
matrix come first, so that every later step is checked against the row
model from the first line of batch code.

1. Foundation. Add the Arrow dependency to `idb-sql`. Add `Batch`,
   `BatchOperator`, `RowToBatch`, `BatchToRow`, and `ExecModel::Batch`
   routing with every operator bridged. Add a session switch for the model.
   Add the model to the equivalence matrix, the sqllogictest corpus runs,
   `tpch --validate`, `--exec-model` of the DOOMbench tool, and the
   DOOMbench comparison tool.
   Done when: the equivalence tests, the sqllogictest corpus, and
   `tpch --validate` (22 of 22) pass under `Batch`. The workspace suite
   passes in debug and release. The repeated frame under `Batch` is
   measured against the row model and the bridge cost is recorded.
2. Expression kernels. Column forms of arithmetic, comparison, AND, OR,
   NOT, CASE, CAST, COALESCE, and single-argument functions. Add one
   difference rule at a time, each with its property test (rules 1 to 5
   and 7).
   Done when: one property test per rule passes against the row evaluator,
   `cargo-mutants` on the kernel module kills all mutants or lists the
   survivors, and the repeated frame is measured. The kernels are not yet
   used by operators, so the frame time may not move.
3. Filter, projection, compute, derived scan, union all. These use the
   kernels from step 2.
   Done when: the contract test for each operator passes, the equivalence
   tests and `tpch --validate` pass under `Batch`, and the repeated frame
   is measured.
4. Hash join (inner, left outer, semi, anti) with typed keys and the
   engine NULL rules. Key encoding keeps the normalization of the row
   model.
   Done when: the join equivalence tests (`join_strategy_equivalence_test`)
   pass under `Batch`, a property test compares the join output with the
   row join on random inputs with NULL keys, and the repeated frame is
   measured. Spike 2 spent 16% of its time here.
   As built (DB-85): `BatchHashJoin` in `execution/batch_join.rs`. It
   uses the row join's key encoding (`normalized_key`) and its table type,
   so the kept table of a recursive step serves both forms. The build side
   holds rows, as in the row join. The join evaluates every key part of a
   batch, where the row join stops at a row's first NULL part. A failing
   key part after a NULL part then fails only the batch run, and the rerun
   (decision 10) gives the row join's answer.
4b. Nested loop join in batch form (DB-88, decision 130). Inner and
   LEFT OUTER joins, and the cross product (no ON), in batch form. Spike 2
   ran this operator in 1.4 ms against 32.7 ms in row form.
   Done when: `join_strategy_equivalence_test` passes under `Batch`, a
   property test compares the join output with the row nested loop join on
   random inputs (both kinds, NULLs, a failing ON, 1025 and 2049 rows on a
   side), a test covers one outer row with more matches than one batch, and
   the repeated frame is measured.
   As built (DB-88): `BatchNestedLoopJoin` in
   `execution/batch_nested_loop_join.rs`. It drains the inner side on its
   first call, before it takes an outer batch, as the row join does at
   build. It keeps the inner rows as one set of columns. Pairs are taken in
   the row join's order, at most 1024 per chunk (a row with no inner row
   counts one), the whole ON is evaluated on that candidate batch with the
   step 2 kernels, and the kept pairs and LEFT OUTER pads are output in
   order. Both kinds the row join has are covered (a semi or anti join is
   planned as a hash join); nothing stays in row form. The ON is
   evaluated on exactly the pairs the row join evaluates, so no failure
   happens in the batch run alone; the rerun (decision 123) is the only
   error mechanism. `cargo-mutants` on the module: 63 mutants, 48 caught,
   7 unviable, 8 not caught by the first run; the follow-up added a bound
   assertion on the pairs of a chunk and a test of an empty upstream batch,
   which kill 3 of them (the 2 timeouts and the empty-batch guard). The 5
   left change only how the output is cut into chunks or take a fast path
   whose slow path gives the same rows (equivalent mutants).
5. Hash aggregate with typed state for COUNT, SUM, AVG, MIN, MAX, and
   `string_agg`. The state update runs on columns and not per row. Rule 2
   applies to SUM.
   Done when: the aggregate equivalence tests pass under `Batch`, a
   property test compares group results with the row aggregate, the
   `MAX_GROUP_COUNT` bound has a test, and the repeated frame is measured.
   Spike 2 spent 26% of its time here.
   As built (DB-86): `BatchHashAggregate` in `execution/batch_aggregate.rs`.
   It keeps the row aggregate's groups (a map on the key values) and its
   state type `AggState`, whose variants are typed, so results, NULL rules
   and the group bound are the row form's. Arguments are evaluated once per
   batch. COUNT(*), COUNT, and SUM, AVG, MIN and MAX of integers update the
   state from the Arrow arrays. The other forms (float and text MIN and MAX,
   Decimal SUM and AVG, COUNT DISTINCT, `bool_and`, `bool_or`, and
   `string_agg`) use the row update value by value. Integer sums add in row
   order with the checked add (rule 2). Groups with keys that compare equal
   but differ (Int32 5 and Int64 5) keep the order they first appeared in.
   The row form gives them in random hash order.
6. Recursive union with the step built once and reset, and base scans kept
   between rounds. The kept-scan part is also a task for the row models,
   because it is not a batch feature. It lands first for the row models if
   the owner agrees, so that its gain can be measured alone.
   Done when: the recursive CTE equivalence tests pass under `Batch`, the
   2^20 row bound of the work table has a test, a `shuttle` or reuse test
   shows no state carries over between statements, and the repeated frame
   is measured. Spike 2 spent 5% of its time in this operator and 6% of
   its gain came from kept scans.
   As built (DB-94): `BatchRecursiveUnion` and `BatchWorkTableScan` in
   `execution/batch_recursive_union.rs`. The step is not built once and
   reset: it is rebuilt every round from its plan, exactly as the row form
   rebuilds it (`recursive_step` in `build.rs` serves both forms), so no
   operator state of one round reaches the next. The rounds keep what the
   row rounds keep, through the same `ReplaySource`: the resolved tables,
   the base table scans (DB-76) and the semi or anti join tables (DB-60).
   The work slot holds rows or batches (`WorkTable`), as the union that
   filled it gives them; a scan of the other form converts, because a step
   of one form can hold a scan of the other under a LIMIT. The caps and
   their errors are the row form's; a batch that holds the row past a cap
   is refused whole, so the batch form can emit fewer rows before the
   error, and the rerun (decision 123) gives the row answer. The 2^20 cap
   has a test at its real value (batches that share one array). The
   derived scan store keeps a batch producer's result as flat batches
   (`StoredResult`), so a batch reader takes them with no conversion and a
   row reader converts once for itself; a row producer still stores rows.
   The stored batches are flattened because a pick holds its whole base,
   which the store's row bound does not count.
7. Sort (rule 6), limit, row number, table function scan, and the batch
   decoder for scans. Until this step the input of a LIMIT is built in row
   form, because a batch reads ahead of the rows a LIMIT takes. The rerun
   (owner decision 10) makes a batch LIMIT possible: a fault in a row the
   LIMIT never takes then fails only the batch run, and the rerun answers.
   Done when: the sort property test (stability, float order, NULL order)
   passes, the decoder test compares output with the row decoder on random
   rows, the decoder has a fuzz or proptest target, and the repeated frame
   is measured. Spike 2 spent 4% of its time in sort and 10% in scan
   building.
   As built (DB-95, without the scan decoder): `BatchSort`, `BatchLimit` and
   `BatchRowNumber` in `execution/batch_sort.rs`, `BatchTableFunctionScan` in
   `execution/batch_table_function.rs`. The sort drains its input, joins each
   column with `Column::concat`, orders row numbers with a stable sort and
   the row sort's own comparator (`compare_key`, not copied), and gives the
   rows as picks of the joined columns, 1024 per batch. It holds the key
   columns as `Value` lists for the comparison, as the row sort holds rows.
   The limit cuts the batch that crosses it as a pick and does not pull its
   input once the budget is spent (`LIMIT 0` pulls nothing); the row limit has
   no OFFSET. `build_batch` now builds the input of a LIMIT in batch form
   (the NOTE in `build_operator` serves the row models only). The row number
   keeps the row form's previous key and counter across batches. The table
   function shares the row form's call logic (`start_call`,
   `Rows::advance`, the row cap); it evaluates the arguments of a batch with
   the kernels, and an output batch holds the rows of one input batch only,
   so it may hold fewer than 1024 rows where an input batch ends. NOTE: a
   call still makes one small `Vec<Value>` per output row (`Rows::advance`),
   a later lever if the profile asks. The scan decoder of this step is not
   built: it is a decode surface and lands as its own task.
8. Selection vectors, only if a measurement supports them. Measure first
   how many rows filters drop and how much time the copy after a filter
   costs.
   Done when: the measurement is recorded and the owner has chosen. If
   chosen, the property tests of steps 2 and 3 run with random selections,
   and the repeated frame is measured.
   As built (DB-91): a profile showed the batch frame spent about 25% of
   its time copying values between forms (`into_rows`, `column_values`,
   `from_refs`, `from_values`), against 7% in the prototype. `Column` has
   a third form, `Picked`: a flat base shared by `Arc` and row numbers,
   `PICKED_NULL` a NULL pad. A pick of a pick composes its row numbers, so
   every pick is one level deep. The filter, both joins and the semi or
   anti join give picks. An inner or LEFT OUTER hash join now holds its
   inner side as one set of columns (`BuildSide`), not as rows; the semi
   and anti joins keep the row join's table. A consumer that needs a flat
   column flattens once (one `take`, or one gather of a list); a kernel
   flattens only the columns it reads. The contract tests and the kernel
   tests read their inputs in random picked forms (`picked_forms`).
9. Evaluation. Run the repeated frame on a quiet laptop against the 0.08
   second target, 3 interleaved passes of 20 runs, row model as control.
   Run the full gate under `Batch` as the default in a trial branch.
   Done when: the numbers are recorded in tracker task 268 and the owner
   has decided whether `Batch` becomes the default. If yes, the default
   changes in a separate commit with the full suite in debug and release.

Steps 3 to 7 can run in parallel after step 2, because each touches its own
operator module. Step 1 and step 2 do not overlap.

## Next fixes after step 7 (design note, 2026-12-22, for owner approval)

Nothing in this section is built. Each item needs the owner's approval
before a build starts.

Owner decisions of 2026-12-22 (149 to 151 on tracker task 194): item 1 is
approved in form A. Item 2 is approved. Items 3, 4, 5 and 7 are not
approved now. Item 6 is accepted: Decimal and date columns move to the
TPC-H work.

### Measured state

Repeated frame on the quiet laptop, median of 20 runs, three passes:

| Build | Batch | Row executor |
|---|---|---|
| `e84bd72` (before DB-91) | 0.267 s | 0.243 s |
| `6a1683a` (DB-91 to DB-94) | 0.173 s | 0.229 s |

Profile of `6a1683a` under batch, shares of the samples:

| Share | Where |
|---|---|
| 9.5% | the planner, run again for every execution |
| 3.1% | the analysis of shared sub-plans, run again for every execution |
| 4.6% | building operators from the plan |
| 5.6% | `SeqScan::new`, which reads and decodes every row of a table |
| 8.6% | hash aggregate |
| 5.8% | hash join key step |
| about 12% | row sort, row number, table function scan and their bridges (step 7, DB-95, removes them) |

A count of one frame (spike branch `spike-values-census`, never merged)
gives the rows that become one `Value` each although their column is an
Arrow array:

| Rows per frame | Place |
|---|---|
| 409,434 | casts and one-argument functions inside a kernel (`per_row`) |
| 339,845 | hash join keys, all Int32 or Int64 |
| 254,088 | group keys: Int32 209,653, Char 39,812, Float64 4,623 |
| 209,998 | batches given to row operators |
| 91,234 | aggregate state updates: MIN and MAX on Float64 36,880, `string_agg` 16,577 (with its second argument 33,154), MIN on Char 4,623 |

The `per_row` rows by operation: cast Float64 to Int32 221,272, cast Int32
to Float8 64,410, `cos` 69,875, `sin` 35,202, `floor` 10,582, cast text to
`VARCHAR(65535)` 7,919. No input was NULL.

The same count shows what does not occur in a frame. No Decimal column,
no date column and no timestamp column flows through a batch. The only
Decimal values are 8 literals, each of which makes its expression decline
(5,925 rows). Char is the only list type in use: 137 columns with 70,875
rows, and 52,627 of the 73,510 declined rows decline because they read a
Char column.

### Item 1: reuse the kept plan when the scalar values did not change

Fact. The plan cache (DB-70) keeps the bound plan and the physical plan
of a statement. It does not keep the physical plan when a scalar subquery
is in the statement, because the value of the subquery is written into
the plan as a literal. The frame views hold 5 scalar subqueries and the
tick statements hold 8. So the render statement and most tick statements
are planned again on every execution. All 13 read values that change
rarely: a sprite id by name, a speed in `config`, the size of the map.

Options:

- A. Keep the literal values next to the kept physical plan. On every
  execution run the scalar subqueries as today, under the new snapshot.
  If every value is exactly equal to the kept one (same variant, same
  bits), use the kept plan. If not, plan again and replace the kept plan.
- B. Give a scalar subquery a slot in the plan and fill the slot at
  execution. The planner then sees an unknown value, so plans can change
  (index bounds, constant folding, LIMIT).
- C. No change.

Recommendation: A. The answers cannot differ from today's, because the
subqueries run on every execution and a changed value plans again. B
changes plans and is a larger design.

The result of the shared sub-plan analysis depends only on the physical
plan. It is kept with the plan.

Rules: the schema version check stays as it is. An error of a scalar
subquery (more than one row) is raised as today, because the subquery
runs. A statement under `LIMIT 0` does not run its subqueries today and
its plan is not kept.

Tests (path 2 and path 4): a property test runs a random sequence of
statements and of updates to the tables the scalar subqueries read, in a
session with the plan cache and in a session without it; the answers
must be equal. A counter test shows that the second execution with equal
values does not call the planner, and that a changed value does.

Done when: the planner share of the frame profile is under 1%, the quiet
frame is measured for both models, and the tick rate is measured.

Expected gain, from the profile shares: 10% to 13% of the frame for both
models, and more for the tick statements, which are small.

### Item 2: keys from arrays

`BatchHashJoin::keys` and `group_ids` turn every key column into a
`Vec<Value>` and then encode each value to bytes. The encoders
(`encode_key_part`, `encode_group_part`) get a second entry that reads an
Arrow array (Int32, Int64, Float64, Utf8, Boolean) and writes the same
bytes with no `Value`. A list column keeps today's path.

Tests (path 4): for random arrays in random picked forms, the bytes from
the array equal the bytes from the values, row for row, for both
encoders. The existing proof that byte equality is engine equality then
covers the new entry.

This is the small form of the hash join rewrite (owner decision 141). No
number supports the large form (a new hash table) today: the profile
shows the key step, not the table.

Expected gain: 5% to 8% of the frame.

As built (DB-97). `key_bytes.rs` has `KeySource`: an Arrow column, or a
pick of rows of an Arrow base, is read through `encoder(KeyMode)`, which
matches the array type once and returns a per-row closure (Int32, Int64,
Float64, Utf8, Boolean, Binary, all-NULL). Any other column (a `Values`
list, a pick of one) is flattened to `Vec<Value>` as before. The byte
layout of each part is one small function (`put_int`, `put_text`,
`group_int32`, ...) that both the value encoders and the array encoders
call, so they cannot drift. `group_ids` gets the first-seen `Value` of a
new group from `KeySource::value`. Proof: `array_encoders_match_value_encoders`
(path 4) against the value encoders, for both modes.

### Item 3: kernels for the hot casts and functions

Typed kernels for cast Float64 to Int32, cast Int32 to Float8, `cos`,
`sin` and `floor` on Float64, and a pass-through for a cast that cannot
change a value. Each kernel calls the same code as the row evaluator for
one element, in a loop over the array, so the bits are equal. If any row
gives an error, the kernel declines and the row path gives the exact
error, as every kernel does today.

Also small: `greatest` and `least` with two arguments (10,689 rows), and
a Decimal literal that is only cast to float (5,925 rows) is cast once.

Tests (path 4): each kernel against `cast_value` or `function::call` on
random arrays with NULLs, NaN, infinities, the values next to the Int32
limits and the halves that round.

Expected gain: 4% to 6% of the frame.

As built (DB-98): `per_element` runs `cast_value` or `function::call` on one
element at a time over the Arrow buffer, for cast Float64 to Int32, cast Int32
to Float8, and `cos`, `sin` and `floor` on Float64. A cast of Utf8 to
`VARCHAR(max)` passes the array through when no value is longer than `max`
bytes (bytes bound characters, so `fit_text` cannot truncate or fail), and
declines otherwise. `greatest` and `least` of two columns of one type (Int32,
Int64, Float64) call `function::call` per row; an all-NULL side gives the other
side. A cast of a literal runs once and is repeated. Any row that errors
declines the whole batch, as before. Proofs: the `db98_*` property tests in
`execution/kernel/tests.rs`, with the Int32 limits, halves and NaN payloads
added to the float generator.

### Item 4: Char as a typed column

A Char column becomes an Arrow text array with a mark that its values
are `Value::Char`. Kernels read it as text, which is how the engine
compares Char with Varchar. A column, CASE or COALESCE result keeps the
mark, so a batch gives back `Value::Char` where the row model does.
Group keys keep Char and Varchar apart, as today.

Two forms are measured before one is chosen: a new `Column` form, or the
mark carried beside `Column::Arrow`.

Tests: the round trip test of every `Value` variant, the kernel tests in
random column forms, and the contract tests get Char columns.

Expected gain: 3% to 5% of the frame.

### Item 5: MIN and MAX on Float64 without a value per row

The kernel path of the aggregate covers integers only. MIN and MAX on
Float64 get the same path with the engine's float order. Owner decision
135 put the bar for typed aggregate state at 5% of the frame: the
aggregate is 8.6%.

Expected gain: 1% to 2% of the frame. `string_agg` stays as it is.

### Item 6: Decimal, date and timestamp columns: not for DOOMbench

Owner decision 145 asked for Decimal, Char and date in one design and
build. The count shows no Decimal, date or timestamp column in a frame,
so a typed form for them gains nothing here. They are designed with the
TPC-H work, where Decimal columns hold the data, and where a declared
`NUMERIC(p,s)` column has one scale. This reverses decision 145 for
Decimal and date and needs the owner's answer.

### Item 7: scan decoder (task 325)

`SeqScan::new` is 5.6% of the frame, above the 5% bar of owner decision
136. The decoder of step 7 writes stored rows into arrays with no row in
between. It is a decode surface and needs its own proptest against the
row decoder.

As built (DB-87). `BatchScan` (`execution/batch_scan.rs`) is the batch form
of a base table scan. Every `SeqScan` plan node in a batch plan now builds
it, so no scan case keeps the `RowToBatch` bridge; `Table` over `RowLayout`
is the only layout the builder makes. It reads the whole table when it is
built, as `SeqScan::new` does, so a corrupt row fails at the same point and
a LIMIT above the scan cannot hide it. It decodes with
`tuple::decode_cells`, now the one decode loop: `tuple::decode` is the same
loop with a sink that collects `Value`s, so the checks and the error texts
cannot differ. Int32, Int64, Float8, Boolean, Varchar and Bytes go from the
tuple bytes into Arrow builders with no `Value` between; Decimal, Numeric,
Char, Date and Timestamp are built as `Value` lists, and an all-NULL column
is a `NullArray`, as `Batch::from_rows` gives. `KeptScans::scan_batches`
keeps the batches of a base table across the rounds of a recursive step,
under the same row limit and the same read count. Frame time (release, batch
model, load about 4.8, so noisy), median wall of 20 runs, three alternating
passes, `idb-pgserver-fd6aed6` against the DB-87 binary: 0.281 / 0.282 /
0.280 s against 0.254 / 0.247 / 0.257 s, about 10% less. Tests:
`tests/it/batch_scan_decoder_test.rs` (batch scan against the row scan on
both engines, snapshots under `TxnEngine`, corrupt bytes).

### What the items add up to

These are estimates from profile shares, not measurements. After DB-95
the batch frame is expected near 0.15 s. Items 1 to 5 and 7 together are
25% to 35% of that, which gives 0.10 s to 0.11 s. The target of 0.08 s
is not reached by this list alone.

## Risks

- Size. Option C is a second form of about 13 operators and of the common
  expressions. No time estimate is given. The task records give the
  first data.
- Semantic drift. Every kernel can differ from the row evaluator in a NULL,
  float, or error case. Spike 2 found seven such differences. The property
  tests, the equivalence matrix, and `cargo-mutants` are the defense.
- Build time. A clean release build of `idb-pgserver` takes about 2.6 times
  the CPU time with Arrow. A full gate already takes about 40 minutes per
  task on this laptop.
- Binary size. The binary grows from 15.8 MB to 29.3 MB.
- Dependency size. 7 Arrow crates and 16 transitive crates enter the core
  crate `idb-sql`. Arrow releases often. The version is pinned and updates
  are a decision of the owner.
- The target may need more than the spike. Spike 2 reached 0.116 seconds.
  The target is 0.08 seconds. Hash aggregate, hash join, and the row
  operators behind the bridge hold 55% of the remaining time.
- Real-build costs the spike skipped. The exact per-row errors, the
  Decimal, Char, and date columns, and the property tests add work and
  time that the spike numbers do not include.

## Decisions by the owner

2026-12-17:

1. Option C. The batch model must run every statement with the same
   answers as the other models. The bridge is allowed.
2. Column arrays: spike both, by hand and with the Apache Arrow crate.
3. Stop rule: build only if the spike is at least 2 times faster than the
   row executor on the repeated frame. (The first version of this rule was
   a spike frame under 1.0 second on the first frame.)
4. Steps 1 and 2 of the first plan ran before the spike.

2026-12-18:

5. Arrow chosen. Spike 2 met the stop rule at 2.25 times over the row
   executor. Spike 1 did not (1.91 times). The Arrow dependency in
   `idb-sql` on `main` is accepted.
6. Kept base scans between recursion rounds land first as a fix for the
   row models, so the gain is measured alone.
7. Checkpoint after step 5. The coordinator measures the repeated frame on
   a quiet machine. If it is not under 0.10 s, the owner decides whether
   steps 6 to 9 continue.
8. Decimal, Char, and date values stay as lists of the engine's `Value`
   type inside a batch. They get no Arrow form now.
9. The Arrow version is pinned at 60.2.0. A version change is the owner's
   decision.

2026-12-19:

10. (Decision 123.) When a statement run under the batch model ends with
    any error, it runs again under the row model, and the caller gets what
    the row model returns: its error, or its rows. Engine semantics win.
11. (Decision 124.) A rerun may advance a sequence twice (`nextval`). Gaps
    are acceptable, as in Postgres.

## Done when

- `ExecModel::Batch` exists and a session can select it.
- The equivalence matrix, the sqllogictest corpus, `tpch --validate`, the
  DOOMbench comparison tool, and the workspace suite (debug and release)
  pass under it.
- All seven difference rules have property tests that pass.
- The repeated frame is measured on a quiet machine under `Volcano` and
  `Batch`, 3 interleaved passes of 20 runs, and recorded in tracker task
  268 against the 0.08 second target.
- The owner has decided whether `Batch` becomes the default.

## Not verified

The spikes did not run any of these under the batch model:

- the sqllogictest corpus;
- TPC-H (`tpch --validate`);
- the shots scenario of the DOOMbench comparison tool;
- the workspace tests (`cargo test --workspace`).

The shares in the "Spike results" section come from one timer run per
spike. The timers add cost, so shares are close and not exact. Nothing was
run on the Mac mini M2 Pro. The 0.08 second target is converted from the
laptop and is an estimate.

Started: not started.
