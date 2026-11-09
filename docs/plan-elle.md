# Plan: Elle consistency checking

**Goal.** Validate the `IsolationPolicy` axis with Jepsen's Elle checker — an
independent, adversarial, industry-standard tool — instead of only our own
hand-picked Hermitage scenarios. Hermitage checks known anomaly *instances*;
Elle searches *all* dependency cycles in thousands of randomly generated
transactions and infers anomalies from observations alone.

**Dev-only boundary.** Nothing in this plan touches `src/` or `crates/`.
The recorder lives in `testkit` (a dev-dependency), the generator in
`tests/it/`, the checker driver in `scripts/`, and the elle-cli jar under
`target/elle/` (gitignored, fetched on demand, checksum-pinned). The only
way source changes is if Elle finds a real MVCC bug — which then becomes
the top-priority item on its own merits.

## How it works

Elle runs outside the database. We generate **histories** — concurrent
transactions recorded as invoke/complete events — and feed them to
[elle-cli](https://github.com/ligurio/elle-cli), a standalone jar wrapping
Elle. The workload is **list-append**: each key holds a list, a write
appends a globally unique integer, a read returns the whole list. List
prefixes reveal the exact version order, which makes list-append Elle's
strongest inference model.

## Verdict matrix (the deliverable)

One history per isolation level, each checked against three consistency
models. Every cell is asserted — the expected FAILs are the proof that the
checker has teeth.

| History generated under | `read-committed` | `snapshot-isolation` | `serializable` |
| ----------------------- | ---------------- | -------------------- | -------------- |
| SnapshotIsolation       | PASS             | **PASS**             | FAIL (write skew — expected) |
| ReadCommitted           | **PASS**         | FAIL (lost update — expected) | FAIL |

NOTE (as-built deviation, 2026-11-09): the driver asserts the PASS cells on
the *random storm* histories but owns every guaranteed-FAIL cell with the
*deterministic E3 scenarios* instead — a random storm cannot promise a
specific anomaly occurs, so its FAIL-side cells are print-only in
`scripts/elle_check.sh`.

## Steps

### E0 — Format spike (de-risks everything)
Hand-write two ~10-op histories: one clean, one with a deliberate lost
update. Run elle-cli on both. Locks three unknowns before any code:
the exact encoding of micro-ops (`[:append k v]` / `[:r k [..]]`) in
JSON vs EDN, the CLI flags per consistency model, and confirmation that
the bad history is flagged. Expected output format: JSON via `serde_json`
(already a dependency); hand-rolled EDN is the fallback (it is just text).

### E1 — History recorder (`testkit/src/elle.rs`)
Types: `MicroOp` (Append/Read), `Event` (invoke/ok/fail; process id +
monotonic index), `History` + writer in the format E0 locked.
Correctness-critical rules:
1. A global atomic sequencer assigns event indices — Elle's inference is
   unsound if real-time order lies.
2. `:fail` is recorded only for a definite abort (WriteConflict /
   LockTimeout → `txn_abort`). Ambiguous outcomes would need `:info`;
   in-process there are none, and the recorder asserts that.

### E2 — Workload runner (`tests/it/`, `#[ignore]`)
N worker threads (= Elle processes), seeded RNG, small hot keyspace
(~8 keys so conflicts happen). Each txn is 1–4 micro-ops through the
public API: `begin_txn(TxnMode::ReadWrite)` → `txn_get`/`txn_put`
(append = read, decode, push `(process << 32) | counter`, write back) →
`commit_txn`. Parameterized by level via `open_with_isolation`; one
history file per level. Memory engine + NoSync per test-tier convention
(durability is not under test). Target 10–20k ops per history.

### E3 — Targeted anomaly scenarios
The random storm proves the PASS cells; the FAIL cells must not depend on
luck. Two deterministic barrier-sequenced 2-txn scenarios (Hermitage
style): a **write-skew pair** under SI (T1 reads A appends B, T2 reads B
appends A, both commit) to fail `serializable` on cue; a **lost-update
pair** under RC (both read, both append, second clobbers) to fail
`snapshot-isolation` on cue. Emitted as small standalone histories
alongside the storm output.

### E4 — Checker driver (`scripts/elle_check.sh`)
Fetches the pinned elle-cli jar into `target/elle/` if missing
(checksum-verified), runs the generator, invokes `java -jar` per matrix
cell, asserts every expected verdict — including the expected FAILs
(harness-teeth check). Java is a dev-machine-only dependency, **off CI**
(same precedent as cargo-fuzz's nightly). A gated `workflow_dispatch` CI
job with `setup-java` is possible later; decision deferred.

### E5 — Showcase doc (`docs/elle.md`)
The verdict matrix with real output excerpts, two-command reproduction,
and one paragraph on what Elle proves that Hermitage cannot.

## Decisions (settled 2026-11-09)

1. Java as a dev-only tool dependency; jar fetched by script, never
   vendored, never on CI by default.
2. Recorder in `testkit`, generator as `#[ignore]` test — matches
   existing conventions.
3. List-append only for v1. rw-register is strictly weaker inference and
   adds no matrix cell.

## Risk

If Elle flags an *unexpected* anomaly in the SI history, that is not
presumed a harness bug — it is potentially a real MVCC bug and becomes
the top priority. The E0 teeth check (known-bad history must be flagged)
exists so a clean verdict is credible.

## E0 findings (2026-11-09)

Spike ran against elle-cli 0.1.11 (zip sha256
`9d3c72eaf3ccc4d0c7dc1da710264dee01f03af58c9fa177fec3f78ff5af1779`),
Java 23, on three hand-written histories. All format unknowns are locked:

- **Format: JSON works directly** — a single JSON array of op maps,
  `{"index": n, "process": p, "type": "invoke|ok|fail", "value": [...]}`;
  micro-ops encode as `["append", key, val]` and `["r", key, list]`
  (`null` for the list in invoke events). No EDN needed.
- **Invocation:** `java -jar elle-cli-<v>-standalone.jar -m list-append
  -f json -c <model> <file>`; output is `<file>\ttrue|false|unknown`.
  Models verified: `read-committed`, `snapshot-isolation`, `serializable`.
- **Verdicts: 9/9 cells matched prediction.** Clean history: true at all
  three models. Lost-update history (two txns read `[1]`, both append,
  final read `[1,2,3]`): true at read-committed, false at
  snapshot-isolation — the exact model-sensitivity the RC matrix row
  needs. Write-skew history (T1 reads k1 appends k2, T2 reads k2 appends
  k1): true at snapshot-isolation, false at serializable — the SI row's
  expected-FAIL cell.
- Java 21+ is required by the bundled Jepsen (documented in elle-cli's
  README); the driver script must check `java -version`.
