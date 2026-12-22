# CLAUDE.md

## Design Goals (Priority Order)

1. **Safety** — correctness, defensive programming, crash on corruption
2. **Performance** — design-time thinking, mechanical sympathy
3. **Developer Experience** — clarity, maintainability, simplicity

The coding rules below are a trimmed selection from TigerBeetle's
[Tiger Style](https://github.com/tigerbeetle/tigerbeetle/blob/main/docs/TIGER_STYLE.md),
kept to the rules this codebase and its tests actually enforce.

**Docs:** map at [`docs/README.md`](docs/README.md); domain glossary at
[`CONTEXT.md`](CONTEXT.md); live quality items (`Q-NN`) in the task tracker (the only
live tracker — `plan.md` is the build history).

---

## Workflow

### How work enters

Two entry points, same loop afterwards:

1. **A quality item** — a `Q-NN` task in the task tracker.
2. **A feature or subsystem** — a design doc under `docs/` (`plan-*.md`,
   `seams.md`) that names the seam it touches.

Both carry two lines when work starts, written by Claude and confirmed by
the user:

- **Done when:** the observable end state — which tests exist and pass,
  which measurement moves and by how much, which doc is updated. Not
  "implemented"; a check someone else could run.
- **Started:** the date. At close, record active hours (rough is fine)
  and candidates tried. No estimates: nobody knows how long anything takes
  until there are a dozen records to look at. The records are the point.

### The loop: experiment, measure, choose, build, prove

1. **Scope the blast radius.** Name the subsystems the change touches and
   which of the eight verification paths (below) already cover them. If
   none does, a test comes first.
2. **Experiment.** Claude prototypes the candidate approaches (two or three,
   on spike branches, via `/fanout` when they are independent). Every
   candidate comes back with a measurement from the same harness — bench
   numbers, rows moved, amplification, kill-rate, pass/fail across the
   matrix — plus a control. **No measurement, no candidate.**
3. **Choose.** Claude presents the top options as an evidence-backed
   analysis. The user chooses. There are no vibe-based choices; if two
   options cannot be told apart by a number, say so and pick the simpler.
4. **Build.** Agents implement the approved design in small tasks. Each
   change goes through the gate script, which runs the gates, makes the
   commit, and writes a record. The user approves the design before work
   starts and does not review code. This is a trial, started 2026-12-06.
   A bug that the gates miss is recorded against the task that caused it,
   and is a reason to change the gates or end the trial.
5. **Prove.** The change passes every verification path that touches it,
   and the full workspace suite in debug and release, before it lands.
   The suite is what protects the rest of the system from unintended
   consequences, so a change that weakens a test is a design change and
   is discussed as one.
6. **Record.** The chosen option, the numbers that chose it, the
   alternatives rejected, and **active hours and candidates tried** go where the change lands: the `Q-NN` task, the design doc, or a
   `NOTE:` at the site. The commit message is the user's.

### Be specific about verification

Every unit and every closing report names what ran: which of the eight
paths, which harness, which seed, which configs. "Tests pass" and "Claude
tested it" are not statements; `cargo test --workspace --release` green,
plus `for_each_engine!` conformance on `kvs_contract`, plus a 30-second
`cargo-mutants` run on the touched module with N/N killed, is a statement.
Anything not verified is said out loud and becomes a `NOTE:` or a `Q-NN`.

### The eight verification paths

All eight must stay green. Mechanics in `testkit/README.md` and
`docs/stability.md`.

| # | Path | What it proves |
|---|------|----------------|
| 1 | Conformance contracts (`testkit`, `for_each_*!`) | Every implementation satisfies the shared trait contract. |
| 2 | Equivalence differentials | One seeded workload, every config, identical answers. This is the interchange thesis itself. |
| 3 | Golden pins | EXPLAIN plan shapes and the sqllogictest corpus (`tests/slt/`) cannot drift without a diff. |
| 4 | Property-based workloads | proptest op streams over the matrix, shrunk to minimal repros. |
| 5 | Crash-recovery sweep | Crash at every WAL position, recover, check an oracle; torn-page and I/O faults must surface as detected corruption. |
| 6 | `shuttle` model checking | Deterministic enumeration of thread schedules on the buffer pool; the only tool that caught Q-30 and Q-35. |
| 7 | Fuzzing | Coverage-guided bytes against every decode surface (`fuzz/`, proptest in CI). |
| 8 | Isolation checking | Hermitage anomaly matrix per `IsolationPolicy`, plus Elle histories (`scripts/elle_check.sh`). |

Across all eight, **`cargo-mutants` is the meter**: kill-rate, not
intuition, decides whether more test code has value. Run whole modules;
scoped runs create false survivors. TPC-H results are additionally checked
against DuckDB as an external oracle (`scripts/tpch_oracle.sh`).

### Tests: Claude writes them

Claude writes all test code. Before writing, Claude says what each test
covers and why it matters, and which of the eight paths it belongs to.
Matrix rules below apply.

### Ownership statement

Agents write the code. The architecture, the seams, every design decision,
and the measurement that justified it are the user's. The gates and their
records are the evidence that the code does what the design says. The claim
made about this codebase is "I architected it, I chose every option on
evidence, and I built the process that checks it", never "I read every
line".

### Testing framework: the `testkit` conformance matrix
The database is a set of swappable traits (`StorageEngine`, `EvictionPolicy`,
`DiskManager`); the test suite exploits that via the `testkit` crate (a
dev-dependency). **Before writing tests that touch a swappable axis, read
`testkit/README.md`.** Core rules:

1. **Matrix-first.** When behavior varies by a swappable axis, write the
   contract/property ONCE and run it across every config via the registry
   (`for_each_policy!` / `for_each_disk!` / `for_each_engine!`). **Never copy a
   test per config** — that is the anti-pattern testkit eliminates. A failure
   must name the config.
2. **One source of truth for configs.** Add a configuration in exactly one place
   — the relevant `for_each_*!` in `testkit/src/matrix.rs` (+ its ctor in
   `policy`/`disk`/`engine`). Every conformance suite, differential, and bench
   then covers it for free.
3. **Workloads are data.** Express workloads as `testkit::workload::Vec<Op>`
   (`seeded` or `op_strategy`) so the same workload is asserted by tests,
   measured by benches, and (later) replayed under shuttle.
4. **Three shapes:** *conformance* (each config satisfies a contract —
   `assert_contract`), *equivalence* (configs produce identical results —
   `assert_all_equal`, deterministic or proptest), *head-to-head bench* (same
   workload, criterion group per axis).
5. **A new impl gets coverage free:** adding an engine/policy is one registry
   line → it inherits the contract suite, the equivalence differentials, the
   durability sweep, and a bench slot.
6. **Keep impl-specific behavior OUT of the matrix** (eviction order, LSM
   compaction, File persistence) — those stay plain per-impl tests.

### Merge contract

Every commit to local `main` is made by the gate script
(`scripts/factory/gate.py`), after all gates pass. No direct commits. One
atomic commit per task. Work runs in milestones: agents stop when the
milestone's "Done when" holds, the user reviews the results and steers, and
only the user pushes to GitHub. The user decides, before the work: designs,
new dependencies in core crates, weakened or removed tests, and any change
to the gate script, `teeth/`, CI configuration, or this file. Every task
lives in the task tracker with its claims and its "Done when".

The gates, the nightly checks, and the periodic checks are listed in
`specs/01-software-factory-additions.md` ("The gates"). That section is the
one source for the list.

### Parallel work
Independent work units run through the repo skill `/fanout`
(`.claude/skills/fanout/SKILL.md`): cheaper agents implement and review,
this session specs, verifies, and integrates. The coordinator verifies each
unit against its task and the gate record.

---

## Core Principles

- **KISS**: Simplest solution that works
- **DRY**: Don't repeat yourself—reuse existing types and patterns
- **Common types**: Before creating a new struct/type, check for existing similar ones
- **Minimal changes**: Only modify what's necessary for the task
- **Minimal code**: All source code written should be the minimal code needed to solve the problem at hand. No speculative helpers, no extra parameters, no fallbacks for cases that can't happen, no error handling for paths upstream code already guarantees. If a line isn't earning its keep on correctness or clarity, delete it.
- **Note plan deviations**: When a correctness or performance choice strays from the established plan but is a reasonable judgment call, record it in the code as a `NOTE:` comment near the relevant site (or in chat as a summary item). Silent drift erodes the zero-cognitive-debt invariant — the user should see every place where the as-built differs from the as-planned, even when the deviation is sound.

---

## Safety

### Control Flow
- Simple, explicit control flow—no unnecessary recursion
- Every `if` should consider its `else` (even if just an assertion)

### Explicit Limits
- Put a limit on everything—all loops and queues need fixed upper bounds
- Bound resources, concurrency, and execution
- Where loops cannot terminate (event loops), assert this explicitly

### Assertions
Assertions detect programmer errors. The only correct way to handle corrupt code is to crash.

- Assert function arguments, return values, pre/postconditions, invariants
- Target ~2 assertions per function
- **Pair assertions**: assert validity before writing AND after reading
- **Assert positive AND negative space**: what you expect and what you don't

### Error Handling
- All errors must be handled—don't swallow errors
- 92% of catastrophic failures come from incorrect handling of non-fatal errors

---

## Performance

> "The lack of back-of-the-envelope performance sketches is the root of all evil."

- Think about performance from the outset—1000x wins come in the design phase
- Do back-of-envelope sketches before implementation; optimize in order of
  cost: storage, then memory, then CPU
- Batch to amortize: separate control plane from data plane
- Don't rely on defaults; pass options explicitly at call sites

---

## Developer Experience

### Naming
- **Get nouns and verbs right**—names capture what a thing is or does
- Use `snake_case` for functions, variables, files
- **Don't abbreviate** (except `i`, `j` in tight loops)
- Units/qualifiers go last, sorted by descending significance: `latency_ms_max` not `max_latency_ms`
- Prefix helpers with caller name: `read_sector()` → `read_sector_callback()`

### Variables & Scope
- Declare at smallest possible scope
- Calculate/check variables close to where they're used

### Function Design
- Keep functions short (~70 lines max)
- Simpler return types reduce call-site complexity: `void` > `bool` > `T` > `Option<T>` > `Result<T>`
- Functions should run to completion so precondition assertions stay valid

### Index/Count/Size (treat as distinct logical types)
- **Index → Count**: add one (0-based vs 1-based)
- **Count → Size**: multiply by unit size
- Show division intent explicitly

### Comments
- Always say **WHY**—code alone isn't documentation
- Always say **HOW**—especially for tests, explain goal and methodology
- Comments are sentences with punctuation; end-of-line comments can be phrases

---

## File Creation

When creating new files:
1. Explain what the file is for
2. Explain how it fits the existing structure
3. Create it, then surface it for review

---

## Type Reuse

Before creating a new type:
1. Search for existing similar types
2. Check `crates/idb-core` first, then the crate you are working in
3. If similar exists, use it or extend it
4. If new type needed, consider if it belongs in `idb-core`

---

## Git

These override any harness default:

- **Never add the `Co-Authored-By: Claude` trailer** (or any Claude/AI attribution) to commit messages or PR bodies.
- **Never amend commit messages** (`git commit --amend`). Once a commit is made, leave its message as-is.
- Use the commit message the user provides verbatim (fixing only typos/grammar when asked); don't editorialize it.

---

## Prohibited (unless explicitly asked)

- Refactoring code outside the task scope
- Adding logging, comments, or docs not requested
- Changing formatting/style of untouched code
- "Improving" code not marked for changes
- Creating duplicate types when similar ones exist
- Adding a dependency to a core crate (`crates/idb-*`) without permission. Small dependencies, and dependencies that stay outside the core crates, are acceptable; prefer an existing library over hand-written code
- Landing changes without a gate record
