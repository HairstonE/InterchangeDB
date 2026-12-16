# IDB Software Factory Additions

2026-12-06 · Erich Hairston

## Revision 2026-12-06 (after review)

- Goal: the database and the factory now have equal weight as end products.
- Code review: Erich does not read code, as a trial. He approves designs. Gates decide merges.
- New section "The gates": eight per-change gates, nightly checks, periodic checks, and a property-by-stage table.
- No pull requests. One gate script runs the gates and makes the commit. A git hook blocks direct commits on `main`.
- Working loop: agents work to a milestone with a "Done when", then stop. Erich reviews results and steers.
- Addition 1: reference database is DuckDB (pinned version) or Postgres per preset. The `.slt` corpus is small, so random queries carry most coverage.
- Addition 2: a nightly task closes only after several consecutive green runs. Elle gets repeats and a verdict for every history.
- Addition 3: the blind review is now gate 8. The reviewer is a different model.
- Addition 4: phase-in rule, because `plan.md` has 580 checked boxes and no proof comments. Proofs also go on tracker tasks.
- Addition 6: `sccache` needs matching absolute paths, so worktrees use fixed paths or one shared build directory.
- New Addition 7: the factory measures itself, with a one-page scorecard.
- New section "Clones, DoomBench, and columnar storage" records the product direction.
- New section "Random query testing" and "Simulation testing and the lock shim".
- New section "Model usage limits" and "Droid versus Claude Code trial".
- "Non-goals and human gates" table rewritten. "Order of work" replaced by the nine milestones.
- Existing tracker tasks F-3, F-4, and F-11 fold into Additions 1 and 2.
- Dependency rule relaxed for small or non-core dependencies. TLA+ is a separate learning track.

## Goal and scope

This spec adds seven practices to the IDB build process so agents produce more of the code and every change still arrives with evidence. The practices come from DB9's talk on building a Postgres-compatible database with agent teams.

IDB has two end products with equal weight:

1. The database. IDB runs ClickBench, TPC-H, and TPC-C with results comparable to Postgres and DuckDB. Every swappable config (storage engine, eviction policy, planner, execution model) produces the same answers.
2. The factory. It is the evidence that the database was built by a repeatable, checked process, with numbers that show how well the process works (Addition 7).

Out of scope: the LLM query harness (separate spec, `specs/02-mcp-query-harness.md`) and the dev box (`specs/03-cloud-dev-box.md`).

## What exists today

Each addition below extends one of these. Read the listed path before changing anything.

| Piece | Path | What it does |
| --- | --- | --- |
| Task forge | `scripts/factory/factory.py` | Claim and dependency checks for Forgejo issues (`**Claims**` paths, `status/ready`, `status/in-progress`) |
| Forge backup | `scripts/factory/backup/` | Forgejo dump export and verify, plus `forgejo-dump.timer` and its service |
| Forge CI | `.forgejo/workflows/runner-smoke.yml` | Runner smoke test |
| GitHub CI | `.github/workflows/ci.yml` | Main CI |
| Planted-bug corpus | `teeth/` (`run.sh`, `guards.tsv`, `patches/`) | Re-applies fixed bugs and checks that the guard test goes red |
| Fan-out workflow | `.claude/skills/fanout/SKILL.md` | Coordinator specs units, Sonnet implements, a different Sonnet reviews |
| TPC-H oracle | `scripts/tpch_oracle.sh` | Offline: DuckDB writes `tests/tpch/expected/qNN.csv` |
| SQL logic tests | `tests/slt/*.slt` | Statement-level expected results. The corpus is small (5 files). |
| Config matrix | `testkit/` | `for_each_policy!` and related macros run one test across every config |
| Isolation checker | `scripts/elle_check.sh` | Elle, an external isolation checker. Generates six histories and asserts verdicts on four. |

## Working loop

This replaces the pull-request loop. There are no pull requests.

1. Erich approves a design before work starts. For design-bearing decisions this uses the two-plan table (Addition 3).
2. Agents work toward a milestone. Each milestone has a "Done when" that someone else could check. Agents stop when it holds.
3. Each change goes through the gate script (next section). The script makes the commit itself, straight to local `main`.
4. Erich reviews the finished block as results: the scorecard, the gate records, the numbers. He steers the next milestone.
5. Only Erich pushes to GitHub.

Trial: Erich does not review code, for now. "We will see what happens." The trial can be revisited at any milestone. If the gate records show a bug that gates missed, the trial ends or the gates change. Addition 7 records those misses.

## The gates

One script, `scripts/factory/gate.sh`, runs the gates, makes the commit, and writes a record of what ran with results. A git hook blocks a direct `git commit` on `main`, so the script is the only way in. The gate script, `teeth/`, and `CLAUDE.md` are owned by a different Unix user than the agents (see the dev box spec). An agent cannot edit them. A needed change waits for Erich at the next milestone.

**Per change.** A change must pass all of these before it is committed:

1. `cargo fmt --check` and clippy with warnings as errors.
2. The full workspace suite in debug and in release.
3. `shuttle` models (deterministic thread-schedule checking), when the change touches the buffer pool or the B+Tree.
4. The planted-bug corpus `teeth/`: every planted bug is still caught.
5. The answer check against the reference database (Addition 1).
6. Mutation testing (`cargo-mutants`) on the changed module, with a minimum kill share. Run whole modules. Scoped runs create false survivors.
7. A performance check (built 2026-12-14, `scripts/factory/perf.py`): DoomBench frame time of the staged tree against its base commit, in interleaved pairs, after a wait for a quiet machine. It runs for the code tier when a path under `crates/` or `src/` changed, and once on the union in a batch. It measures two workloads (owner decision 2026-12-14): A, the default, keeps its history; B, a recursive ray walk (`--workload b`, half the frames of A), has its own baseline and is measured only when base and head both have the flag, otherwise a `PERF NOTE: workload b not measured` line says why and nothing else changes. Each workload is judged alone: it prints a `PERF WARNING` line when the change is slower by more than 5% and blocks when it is slower by more than 10%. The check fails if any workload fails, and every warning line names its workload. Its numbers print first in the summary and go into the gate record. A build or run error also blocks, and the message says it was not a measurement. A busy machine skips the check loudly (a `PERF SKIPPED: machine busy` line first in the summary, and `verdict: busy` in the record, after a 120 s wait); the nightly job measures on a quiet machine. The check is paused by owner decision of 2026-12-15 until DOOMbench runs (`PERF_PAUSED` in `gate.py`); a paused check prints `PERF PAUSED` first and records `verdict: paused`.
8. A blind review by a different model that sees only the task, the diff, and the test output (Addition 3).

Scoped test gates (changed 2026-12-15, owner decision): gate 2 runs `cargo test -p ...` for the workspace packages that the change can reach, not `--workspace`. A changed path belongs to the package with the longest directory that contains it (the root package owns `src/`, `tests/`, `benches/` and the rest); the reached set is those packages plus every package that depends on one of them, over normal, dev, and build edges, taken from `cargo metadata`. The whole workspace runs when a workspace-level input changes (root `Cargo.toml`, `Cargo.lock`, `rust-toolchain*`, `.cargo/`, root `build.rs`, `scripts/`, `teeth/`, `fuzz/`, `.github/`, `.forgejo/`), when `cargo metadata` fails, or when every package is reached. The shown command, the record, the tracker comment, and the summary name the packages that ran and the packages skipped as "the change cannot reach them". In a batch the rule applies to the union of all changes. Clippy still covers the whole workspace, and the nightly job (`scripts/factory/nightly.py`) does not use this rule and runs everything.

Order of the run (changed 2026-12-13): gate 1 first, then gate 8, then gates 2 to 7. The review reads the task and the diff. A block then costs minutes and not a full suite run. The numbers above are names, not the order.

Stand-in (owner decision 2026-12-16, task 253): while Droid is out of weekly quota, `review.py` runs the same review through `claude -p` with model `claude-opus-5-5` (`REVIEW_BACKEND`; set it to "droid" to restore), marks the record `second_review_owed: true`, and prints a REVIEW STAND-IN line; each such change needs a Droid review after the quota reset.

Batches (added 2026-12-13): `gate.py batch --plan FILE` runs the slow gates once for up to four independent changes. FILE is a JSON list of `{"task", "branch", "message"}` in landing order. The script squash-merges each branch in turn, reviews each code change on its own, and then runs every other gate once on the union. If all pass, it replays each branch from the start commit and commits it with its own record. A record has a `batch` block (all tasks, the tested tree, the position). The result must match the tested tree outside `results/`, or the script resets to the start commit. Any failure resets to the start commit and nothing lands. `--dry-run` runs the gates and commits nothing.

Scope of the review (changed 2026-12-13, owner decision): a finding blocks only if the change adds the defect or makes it worse. A defect that the code already had before the change is a note, and the coordinator files each note as a tracker task of its own. The reason is the record of task 120 (Q-69): 16 review rounds for one landing, because every old defect near the change blocked it.

Normal use bar (owner decision 2026-12-14): "All fixes and tests should be only slightly beyond the realm of normal use or heavy use or agentic heavy use. Guarding against any possibility in extreme tail cases is too much." A finding blocks, a fix is built, and a test is written only for a scenario made of: use through the public entry points at any load, also by many automated agents at once; a crash or a power loss at any moment; an I/O error or a full disk. Any other scenario is a note and becomes a tracker task. When the same question returns in review, the coordinator asks "does this occur in normal use, also heavy use?" and, if not, logs it and lands the change.

Review round cap (owner decision 2026-12-14). The coordinator writes `Review round: N` into the task text before each review. From round 4 on, a finding blocks only if it loses or corrupts data, or gives a wrong answer, in normal use or after a crash. Other findings become tracker tasks. A task can state what its component does not defend against; findings that need what the task excludes are notes in every round.

**Nightly.** Elle with several repeats (its random histories differ per run), long soak tests, and long random-query runs (Additions 1 and 2). The nightly job uses no model.

**Periodic.** An audit for tests that no longer catch anything. A test that kills no mutant is a candidate for removal. Removing a test is a design decision and goes to Erich.

**Every property has a named check before merge**

| Property | Per change | Nightly | Periodic |
| --- | --- | --- | --- |
| Code quality | Gate 1 (fmt, clippy), gate 8 (blind review) | Not needed | Dead-test audit |
| Correctness | Gates 2, 3, 4, 5, 6, short fixed-seed random queries | Elle with repeats, soaks, long random queries, runs against DuckDB or Postgres | Dead-test audit, review of `DIVERGENCES.md` |
| Performance | Gate 7 (fixed benchmark set against `main`) | TPC-H and TPC-C per-query times against the last 7 runs | Full benchmark runs on the quiet box, with hardware disclosed |

Existing tracker tasks F-3 (nightly path), F-4 (nightly catch matrix), and F-11 (verification pipeline per stage) overlap Additions 1 and 2. This spec is the source of truth. Those tasks fold into the additions and close when the additions land.

The project instructions call `plan.md` the build history and the tracker the live record. Gate records and proofs therefore go on tracker tasks, not in `docs/`.

## Addition 1: differential oracle on every change

Every change runs the same SQL on IDB and on a reference database and fails on any unexplained difference in rows or in accept/reject. Today the DuckDB oracle runs once, offline, for TPC-H only.

The reference depends on the preset. The DuckDB-like preset uses DuckDB. The Postgres-like preset uses Postgres. Pin the DuckDB version in `scripts/oracle/` and record it in every result, because answers can change between versions. Postgres arrives with milestone 6.

The current `tests/slt/` corpus is small (5 files). Random queries carry most of the coverage (see "Random query testing").

**Parts**

1. `scripts/oracle/run_duckdb.sh`: run one `.slt` file's statements through DuckDB and write the results in the same format IDB produces. A Postgres twin follows at milestone 6.
2. `tests/oracle/main.rs` (new test binary in `Cargo.toml` `[[test]]`): for each `tests/slt/*.slt`, compare IDB's rows against the reference results. Sort both sides when the query has no `ORDER BY`.
3. Compare outcome class as well as rows: `ok`, `parse_error`, `bind_error`, `runtime_error`. A query that IDB rejects and the reference accepts is a divergence.
4. `tests/oracle/DIVERGENCES.md`: one row per allowed difference with the query, the reason, and a class: `unsupported` (IDB does not implement it yet), `semantic` (deliberate difference), `bug` (open issue number). The test reads this file and skips listed cases.
5. Random query generator over the TPC-H schema (see "Random query testing"). Per change it runs a short fixed-seed set. Nightly it runs long and diffed against the reference.

**Rules**

- DuckDB and Postgres stay test-time tools. Neither is a runtime dependency of any `idb-*` crate.
- Every divergence an agent adds to `DIVERGENCES.md` needs a reason. A `bug` row needs an issue link.
- The `unsupported` rows are the backlog for SQL coverage and for the LLM harness's error messages.

**Done when**: the gate script runs the oracle on every change, and a planted wrong-answer patch in `teeth/` turns it red.

## Random query testing

This does not exist yet. It uses the SQLancer style: TLP (ternary logic partitioning) and NoREC, which check a query against a rewritten form of itself. A bug shows up when the two forms disagree, with no outside database needed.

- Per change: a short run with a fixed seed set, about one minute, no outside database.
- Nightly: long runs with fresh seeds, and runs compared against DuckDB or Postgres.
- A failing seed goes into the tracker with the minimal query.

## Addition 2: nightly runner that files its own issues

A nightly job runs the slow suites, opens a Forgejo issue for each new failure with the evidence attached, and closes the issue after several consecutive green runs (part 6). You hand the issue to an agent; the agent does not pick its own work. The nightly job uses no model, so a usage limit never stops it.

**Suites**

| Suite | Command source | Evidence attached |
| --- | --- | --- |
| Long proptest | `PROPTEST_CASES` raised | Seed and the shrunk input |
| Stress and soak | `cargo test --test stress`, long soaks | Test name, seed, log tail |
| Catch matrix | `teeth/run.sh` for every row in `guards.tsv` | Patch name and caught / NOT caught / HANG |
| Random-query oracle | Addition 1, part 5 | The minimal query and both result sets |
| TPC-H and TPC-C | `src/bin/tpch.rs`, `src/bin/tpcc.rs` | Per-query time against the last 7 runs |
| Elle | `scripts/elle_check.sh`, several repeats | Anomaly report |

**Parts**

1. `scripts/factory/nightly.py`: run each suite, write `results/<date>/<suite>.json`.
2. Add `open_or_update_issue()` and `close_if_green()` to `factory.py`. Match issues by a stable key in the title, for example `[nightly] stress::q37_minimal_repro`, so a repeat failure updates one issue.
3. Label new issues `source/nightly` and `status/triage`. Do not label them `status/ready`.
4. Performance: open an issue only when a query is slower than the 7-run median by more than its 95% CI. One noisy run does not count.
5. A systemd timer next to the existing `forgejo-dump.timer` under `scripts/factory/backup/`.
6. Auto-close needs several consecutive green runs, not one. A real bug, Q-51, failed only about 1 run in 6, so one green run proves little. Set the count from the failure rate of each suite.
7. Elle: `scripts/elle_check.sh` generates six histories and asserts verdicts on four. Every generated history needs an asserted verdict or a written reason why it has none. Run it several times per night, because the random histories differ per run.

**Done when**: a planted failure opens one issue, a second failure updates it, and several consecutive green runs close it. Unit tests for the matcher go in `test_factory.py`.

## Addition 3: blind reviewer and two-model planning

The reviewer gets the diff, the spec, and the test output, and nothing else. An agent that reads the implementer's reasoning tends to agree with it. This is gate 8.

**Review (change to `.claude/skills/fanout/SKILL.md`)**

- The reviewer is a different model from the implementer.
- The reviewer prompt contains: the task, `git diff`, and the output of `cargo fmt --check`, `cargo clippy`, `cargo test`. It does not contain the implementer's report or the coordinator's notes.
- The reviewer answers three questions: does the diff do what the task says, which test proves it, and what case is not tested.
- At most two review rounds. After two, the unit waits for Erich at the next milestone.

**Planning (design-bearing decisions only)**

1. Two models write a plan for the same decision. Neither sees the other's plan. Use a different model family for the second plan where available (Droid can run non-Anthropic models).
2. The lead compares them item by item and writes a table: item, plan A, plan B, taken from, reason.
3. Erich decides. The table goes into the tracker task.

**Done when**: the fanout skill's reviewer prompt template has no field for implementer reasoning.

## Addition 4: evidence-linked checkboxes

A checked item names the test that proves it, and the check fails if that test does not exist. This closes the plan-vs-code drift where items were checked with no code behind them.

**Format**

```markdown
- [x] Secondary index backfill <!-- proof: it::create_index_backfill_test -->
```

**Phase-in rule.** `plan.md` has 580 checked boxes and zero proof comments, so a full check would be red on day one. The check applies only to lines added or changed after a start date. Set the date when the script lands. Old lines stay as history.

**Where proofs go.** The project instructions call `plan.md` history and the tracker the live record. The proof link therefore also goes on each tracker task's "Done when" line, and the check reads both places.

**Parts**

1. `scripts/factory/check_plan.py`: parse every `[x]` line changed after the start date. Fail if a line has no `proof:` comment.
2. For each proof, run `cargo test --test <binary> <name> -- --exact --list` and fail if the list is empty.
3. Gate step after the suite: the proof tests passed in that same run, so the script only checks existence.
4. Agent notes and raw results go in `results/` or the tracker, never in `docs/`. DB9's docs doubled in one week before they removed agent notes by hand.
5. Keep the agent guide short. It says where to check results and what evidence to show. Prune it after each model upgrade; agents add rules and do not remove them.

**Done when**: the gate fails on a new `[x]` line with a missing or misspelled proof, and passes on the old lines.

## Addition 5: the "what is N?" review question

For every loop or scan in a diff, the reviewer states what N is and whether N is the work due or everything that exists. DB9's recovery task scanned every tenant to find the few that had work; it was fine at 100 tenants and wrong at their target scale.

Add to the reviewer checklist in the fanout skill. IDB places to apply it first:

| Code | Path | Question |
| --- | --- | --- |
| MVCC GC | `crates/idb-txn/src/txn/mvcc.rs`, `src/database.rs` `gc()` | Does a GC pass visit all versions or only those below the watermark? |
| Catalog lookups | `crates/idb-sql/src/catalog/manager.rs` | How many catalog reads does one point lookup do? DB9 found most round trips per statement were metadata. |
| Lock manager | `crates/idb-txn/src/txn/lock_manager.rs` | Is deadlock detection O(waiters) or O(all locks)? |
| LSM compaction | `crates/idb-storage/src/engines/lsm/compaction.rs` | Does picking a compaction scan every SSTable? |

**Done when**: the checklist line is in the skill, and each row above has a measured answer in a tracker task.

## Addition 6: build resource budget

Each agent gets a fixed build budget, and parallel units share one compile cache. Agents assume unlimited CPU and RAM; DB9's parallel Rust builds froze their 16 GB machines with no error.

1. Set `CARGO_BUILD_JOBS` per agent: cores divided by the number of parallel units, minimum 2. `teeth/` already uses `-j 2`. On the 8-core dev box this means one or two parallel builds.
2. Use `sccache` as `RUSTC_WRAPPER`, with a caveat. From the tool's documented limits, `sccache` needs matching absolute paths for a cache hit. Each worktree has a different path, so the project's own crates would miss the cache, while dependency crates still hit. Two fixes: put worktrees at a fixed set of paths and reuse them, or use one shared build directory. This comes from documentation and must be measured here before it is trusted.
3. Long builds and the nightly suite run on the dev box, not the laptop.
4. Every test command in a spec carries a timeout (`timeout -k 10`, as in `teeth/run.sh`). A hang is a result, not a wait.

**Done when**: two fan-out units build in parallel without swap, and a measurement shows whether the second unit's build hits the cache for the project's own crates.

## Addition 7: the factory measures itself

The factory is an end product, so it needs numbers. A living one-page scorecard is updated at each milestone. A case study is assembled from it later.

**Scorecard contents**

- Our numbers (below).
- A table of practices: what DB9 does, what IDB does, and what differs on purpose.

**Recorded per task** by the gate script and the tracker:

- Time from ready to merged.
- Which gate failed, and how often.
- Model usage per agent system (Claude Code and Droid).
- API-equivalent cost in dollars: token counts from the session logs times published API prices. For Droid, an estimate if it reports only a percent of allowance. Mark it as an estimate.
- Lines changed and tests added.
- Bugs found later that a gate missed, traced to the task that caused them.
- Minutes of Erich's time per milestone.

**Done when**: the gate script writes one record per task with these fields, and the first scorecard page exists after milestone 3.

## Model usage limits

Claude Max 5x plan, with extra usage OFF, always. Droid (Factory) Pro plan, free for five months. Neither publishes exact limits. Both use a rolling 5-hour window and a weekly window.

When an agent hits a limit:

1. First switch the machine to work that needs no model: long test runs, benchmarks, mutation testing, the dead-test audit.
2. Then wait for the window to reset and resume.

Tasks must be small, and every result is committed or written to the tracker, so a stopped agent loses nothing. The nightly job uses no model.

## Droid versus Claude Code trial

Do not fix roles in advance. Run a measured trial first.

- A grid: the same real tasks under Claude Code and under Droid.
- Use the same model in both where possible, and also different models.
- Score each run on quality (gates passed first time, review findings), speed, and usage.
- Decide roles from the numbers. This replaces the earlier assumption of "Claude Code (lead), Droid (review)".

## Clones, DoomBench, and columnar storage

**Clones.** The main story is configuring IDB as a clone of Postgres, DuckDB, or ClickHouse through named presets, then comparing with the real system. A preset is a named set of config choices (engine, planner, execution model, and so on).

- Claim: same shape of behavior. The clone is fast and slow in the same places as the original.
- Gate: same answers.
- Ratchet: the speed ratio against the real system is tracked at every milestone and must not get worse. The aim is to match or beat the original over time.
- Order: Postgres clone first, DuckDB clone second. The Postgres wire protocol, the ClickHouse clone, and imported engines (fjall, redb) matter and come later.

**DoomBench.** The "database runs Doom" demo: game state in tables, frames drawn by SQL ray-casting queries. It is an early factory task on row storage. The missing SQL features become the work. Frames per second becomes a number compared across clones later.

**Columnar storage.** Needed for the DuckDB clone and ClickBench. It is a design-bearing decision: two-plan process, Erich's design review, then the build.

## Simulation testing and the lock shim

Full deterministic simulation testing (DST: one seed controls threads, disk, time, and faults) is future work. It is too large a shift now. Imported engines cannot run inside a full simulation.

Agreed order now:

1. Extend the lock shim and `shuttle` to the lock manager.
2. Then to the write-ahead log.
3. Then to the transaction layer.
4. Put write-ahead log and LSM file access behind the disk interface.
5. Build a seeded workload-plus-disk-faults test.

TLA+ is Erich's own parallel learning track. The factory does not wait for it.

## Dependencies

Erich is now less averse to dependencies when they are small or stay outside the core crates. The MCP harness is its own crate for this reason. A new dependency in a core crate (`crates/idb-*`) is still Erich's decision.

## Non-goals and human gates

IDB trials a process with no code review by Erich. DB9 merges product code with no human review, and their top committer could not explain his own code. IDB keeps a human gate on design instead, and the trial is open to change.

| Step | Who decides |
| --- | --- |
| What to build next, milestone and its "Done when" | Erich |
| Design-bearing decision (trait shape, seam, file format) | Erich, after the two-plan table |
| Implementation inside an approved design | Agent |
| Review | Gate 8, a blind review by a different model. Erich does not read code (trial). |
| Merge, including `crates/idb-*` | The gate script, when all gates pass |
| Changes to the gate script, `teeth/`, or `CLAUDE.md` | Erich, at the next milestone. A different Unix user owns these files. |
| New dependency in a core crate | Erich |
| Push to GitHub | Erich only |
| Benchmark numbers in README or `BENCHMARKS.md` | Erich, with hardware and run count disclosed |

`BENCHMARKS.md` does not exist yet. Create it before the first published number.

## Order of work

Build in this order. Each milestone has a "Done when" that Erich confirms before work starts.

1. Prepare the move: clean worktrees, tracker restore test, specs into the repository, task board.
2. The dev box (`specs/03-cloud-dev-box.md`).
3. The gate script, the recording (Addition 7), and the first nightly job: Elle with repeats, soaks, and the planted-bug corpus.
4. The agent trial (Claude Code versus Droid).
5. The MCP harness with presets (`specs/02-mcp-query-harness.md`).
6. The Postgres clone: preset, Postgres as reference, TPC-C at real scale, first speed ratio.
7. DoomBench on row storage.
8. Columnar storage.
9. The DuckDB clone, TPC-H at scale, ClickBench.

Correctness work runs through all nine as gate tasks: random queries, the answer check, the shuttle extension, the seeded fault test, and the dead-test audit.

After milestone 9: the Postgres wire protocol, the ClickHouse clone, imported engines, and full DST.
