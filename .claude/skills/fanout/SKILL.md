---
name: fanout
description: Coordinated parallel-agent build workflow for this repo. Use whenever the user asks to "fan out", "use agents in parallel", "parallelize this", "swarm this", invokes /fanout on a task or phase, or asks for implementation options with pros/cons backed by numbers. The main session acts as coordinator — it specs work units, launches cheaper background agents (Sonnet implements and reviews, Haiku scouts), polls them for regular progress updates, verifies and integrates the results, and presents every material design choice as an evidence-backed options analysis.
---

# Fanout: coordinated parallel build

The point of this workflow: the user's wall-clock time is the scarce
resource, so independent work units run in parallel on cheaper models —
but the user still reviews and owns every line (CLAUDE.md), so the
coordinator must stay the single accountable narrator: it specs precisely,
verifies independently, and explains everything that landed.

## Roles

- **Coordinator (this session)**: decompose, spec, launch, poll, verify,
  integrate, explain to the user. The coordinator does not bulk-implement;
  it may make trivial integration fixes (and says so).
- **Haiku agents**: recon, inventories, scripts, doc scaffolds — work
  where wrongness is cheap to spot.
- **Sonnet agents**: implementation units and independent diff review
  (always a different agent than the implementer).
- **Opus**: only when a unit fails twice on Sonnet; tell the user the
  escalation happened and why.
- Never spawn Fable-class subagents — the cost defeats the purpose.

## Protocol

1. **Pin shared contracts first.** Before launching, the coordinator
   writes the exact API/file contract any two units share (type
   signatures, paths, formats). Dependent units then parallelize safely;
   API drift between agents is the main failure mode this prevents.
2. **Spec each unit** with: exact file paths, the pinned contracts
   verbatim, the CLAUDE.md constraints that bind it (minimal code,
   assertions, no new dependencies without user sign-off, matrix-first
   tests where a swappable axis is touched), the options rule below, and
   the report format below.
3. **Launch all independent units in one message** so they run
   concurrently.
   Worktree units pay a cold full-workspace build each, and N of them
   compile concurrently — on this machine that's many minutes. Tell every
   build-running agent explicitly: run cargo FOREGROUND with a generous
   timeout (600000ms) and never end the turn to "wait" for a backgrounded
   build — a turn that ends waiting delivers no report and must be
   manually resumed (this stalled 3/3 units on 2026-11-09).
   The root mechanism: any command exceeding the 600s foreground ceiling
   is AUTO-BACKGROUNDED by the harness, and the agent then tends to end
   its turn waiting. So spec CHUNKING, not patience: split long work into
   sequential commands that each finish well under 600s (per-run test
   invocations instead of loops; `cargo build --release` as its own
   command before timed runs — if it times out, re-run it: incremental
   compilation resumes where it stopped; per-crate test splits when a
   whole-workspace run is near the ceiling).
4. **Poll, don't just wait.** For units running longer than a few
   minutes, send the agent a progress-check message at intervals
   (current step, done/remaining, blockers) and relay meaningful updates
   to the user as they arrive. Completion notifications are the backstop,
   not the only signal.
5. **Verify independently.** The coordinator runs the build and tests
   itself — an agent's claim of green is a claim, not evidence. A
   separate Sonnet reviewer reads each unit's diff. Failures go back to
   the owning agent with the failure output; the coordinator only
   hand-fixes trivia, and reports when it does.
6. **Explain.** After integration, walk the user through every change —
   what and why — per the repo's zero-cognitive-debt rule. Work the user
   hasn't had explained isn't done.

## The options rule (evidence-backed choices)

When a unit has more than one viable implementation:

- **Micro choices** (no user-visible consequence — a local encoding, a
  helper's shape): the agent picks one and records a `NOTE:` so the
  deviation is visible.
- **Material choices** (performance, API shape, dependencies,
  durability or correctness tradeoffs): the agent stops that fork and
  reports the options to the coordinator. The coordinator decides —
  recording the rationale — or escalates to the user with a comparison.

Every statement in an options comparison must be backed:

- **Performance claims** → measured numbers from this repo on this
  machine (criterion, test timings, hyperfine), with the methodology
  stated. No number, no claim.
- **Correctness claims** → a test or assertion that demonstrates it.
- **Behavior/API claims** → a `file:line` citation or a link to
  authoritative documentation.

An unmeasured expectation may be stated only if labeled a hypothesis
("untested: X should reduce allocations because Y"). "Probably faster"
presented as fact does not ship in any report the user sees.

## Agent report format (include in every unit's prompt)

Progress updates (on request): current step, done / remaining, blockers.

Final report:
1. Files changed, and for each change what it does and why.
2. Verification actually run (commands + results, including failures).
3. Deviations from the spec, each with its `NOTE:`.
4. Design forks encountered: the micro choices made, and any material
   choices awaiting a decision (with evidence per the options rule).

## Constraints carried into every spec

- CLAUDE.md governs everything: safety > performance > clarity, minimal
  code, ~2 assertions per function, no new dependencies without the
  user's sign-off, tests through the testkit matrix when a swappable
  axis is involved.
- Each unit must be small enough to review as one sitting; "done" means
  verified, not written.

## The normal use bar (owner rule, 2026-12-14)

Every brief carries this line: "Build fixes and tests only for normal use, heavy use, heavy use by many automated agents, and a crash, power loss, or I/O error during such use, plus a small margin. Do not build a guard or a test for an extreme tail case (a file edited by hand, another program in the data directory, sizes no setup reaches): report it, and the coordinator files a task."
