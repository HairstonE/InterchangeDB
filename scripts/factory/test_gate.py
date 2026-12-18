# Tests for gate.py. All gate commands go through a fake runner; git is real, in temporary repos.
#
# test_tier_*             tier selection for docs, scripts, code, and mixed changes.
# test_shuttle_trigger    which changed paths switch the shuttle gate on.
# test_patch_files*       patch headers with any one-letter prefix (a/ b/ or i/ w/) give the patched files.
# test_teeth_rows*        guards.tsv rows are chosen by shared area (storage crate: by module), by a changed own patch, or by a new/changed line.
# test_stops_at_first_fail  the driver stops at the first failing gate, names it, exits 1, no commit, no record.
# test_not_built_*        a not_built gate does not block and is listed in the record.
# test_timeout            a timeout is a failure.
# test_record_*           the record has every pinned field and is inside the commit.
# test_refuse_*           nothing staged, and unstaged tracked changes, exit 2.
# test_hook_*             the pre-commit hook on main, with the variable, and on another branch.
# test_tracker_failure    a tracker error does not fail or undo the commit.
# test_dry_run            a dry run writes no record and makes no commit.
# test_docs_runs_no_cargo a docs change runs no commands besides git.
# test_batch_two_items    two items: two commits in plan order, batch blocks, review per item, other gates once.
# test_batch_review_block a review block on item 2 restores the start commit and names the task.
# test_batch_slow_gate_failure  a shared-gate failure restores the start commit.
# test_batch_conflict     a squash conflict on item 2 restores the start commit and names branch and task.
# test_batch_tree_differs a committed tree that differs from the tested tree exits 2 and restores.
# test_batch_refuse_*     bad plans, a staged change, and a dirty tree exit 2 and change nothing.
# test_batch_dry_run      a batch dry run runs the gates and commits nothing.
# test_batch_docs_item    a docs item beside a code item gets no review and no review entry.
# test_scope_*            the test gates run `cargo test -p ...` for the packages the change can reach (owner = longest
#                         directory prefix, plus dependents over normal, dev and build edges), and the whole workspace
#                         for workspace inputs, bad metadata, or when every package is reached; the record, the command
#                         and the summary name what was skipped; a batch scopes on the union.
# test_perf_*             the perf gate (fake perf.py runner, fake timings): +3% silent pass, +7% pass with a PERF WARNING
#                         line, +12% fail, faster pass, a build or run failure fails as "not a measurement", docs and
#                         scripts changes skip it, crates/ and src/ select it, the record holds the numbers, the perf
#                         line is first in the summary, a batch runs it once.
import contextlib
import io
import json
import os
import subprocess
import sys
import tempfile
import time
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).parent))
import gate  # noqa: E402

HOOK = Path(__file__).parent / "hooks" / "pre-commit"
GUARDS = "Q-1\tcargo test a\nQ-2\tcargo test b\t400\nQ-3\tcargo test c\n"
PATCH = "diff --git a/{p} b/{p}\n--- a/{p}\n+++ b/{p}\n@@ -1 +1 @@\n-x\n+y\n"


def sh(cwd, *argv, env=None):
    return subprocess.run(argv, cwd=cwd, capture_output=True, text=True, check=True,
                          env={**os.environ, **(env or {})}).stdout.strip()


class FakeRunner:
    """Git runs for real. Other commands are recorded and answered from `script` by prefix."""

    def __init__(self, script=None):
        self.script = script or {}
        self.calls = []

    def __call__(self, argv, timeout=None, cwd=None, env=None, stdin=None):
        if argv[0] == "git":
            return gate.default_runner(argv, timeout=timeout, cwd=cwd, env=env)
        self.calls.append((list(argv), timeout, cwd))
        for prefix, result in self.script.items():
            if " ".join(argv).startswith(prefix):
                return result
        return gate.RunResult(0, "ok")


def make_repo(branch="main"):
    tmp = tempfile.TemporaryDirectory()
    root = tmp.name
    sh(root, "git", "init", "-q", "-b", branch)
    sh(root, "git", "config", "user.email", "t@example.com")
    sh(root, "git", "config", "user.name", "t")
    sh(root, "git", "config", "commit.gpgsign", "false")
    Path(root, "base.txt").write_text("base\n")
    sh(root, "git", "add", "-A")
    sh(root, "git", "commit", "-qm", "init")
    return tmp, root


def stage(root, path, text="line\n"):
    Path(root, path).parent.mkdir(parents=True, exist_ok=True)
    Path(root, path).write_text(text)
    sh(root, "git", "add", path)


def run_main(argv, root, runner, gates=None, tracker=None):
    out, err = io.StringIO(), io.StringIO()
    with redirect_stdout(out), redirect_stderr(err):
        code = gate.main(argv, runner=runner, root=root, gates=gates,
                         tracker=tracker or (lambda task, body: None))
    return code, out.getvalue(), err.getvalue()


DROID_PASS = json.dumps({"type": "result", "is_error": False, "result": '{"verdict": "pass", "findings": []}',
                         "usage": {"factory_credits": 42}})
CLAUDE_PASS = json.dumps({"type": "result", "is_error": False, "total_cost_usd": 0.31,
                          "result": '{"verdict": "pass", "findings": []}',
                          "usage": {"input_tokens": 4, "output_tokens": 99}})
DROID_BLOCK = json.dumps({"type": "result", "is_error": False, "usage": {"factory_credits": 7}, "result": json.dumps(
    {"verdict": "block", "findings": [{"severity": "blocker", "file": "src/a.rs", "line": 1,
                                       "summary": "drops data", "failure_scenario": "crash after ack"}]})})


def patched_review():
    """No tracker and no model override: the review gate sees the same inputs in every test."""
    stack = contextlib.ExitStack()
    stack.enter_context(mock.patch.object(gate.review, "default_get", lambda task: {"title": "T", "body": "B"}))
    stack.enter_context(mock.patch.dict(os.environ, {"IDB_REVIEW_MODEL": ""}))
    stack.enter_context(mock.patch.object(gate.review, "REVIEW_BACKEND", "droid"))
    return stack


def result(status, command="cmd"):
    return gate.GateResult(status, 1.5, command, "tail line")


def data_gate(name, status, applies=True, calls=None):
    def run(ctx):
        if calls is not None:
            calls.append(name)
        return result(status)
    return gate.Gate(name, lambda changed, tier: applies, run)


class RealRunnerTimeoutTest(unittest.TestCase):
    def test_timeout_kills_the_whole_process_group(self):
        with tempfile.TemporaryDirectory() as tmp:
            pidfile = Path(tmp, "grandchild.pid")
            script = f"sleep 300 & echo $! > {pidfile}; wait"
            with mock.patch.object(gate, "KILL_GRACE_S", 1):
                done = gate.default_runner(["sh", "-c", script], timeout=1)
            self.assertTrue(done.timed_out)
            pid = int(pidfile.read_text())
            time.sleep(0.2)
            with self.assertRaises(ProcessLookupError):
                os.kill(pid, 0)

    def test_sigterm_ignoring_child_is_killed_after_the_grace(self):
        with mock.patch.object(gate, "KILL_GRACE_S", 1):
            done = gate.default_runner(["sh", "-c", "trap '' TERM; sleep 300 & wait"], timeout=1)
        self.assertTrue(done.timed_out)


class PerfRunner(FakeRunner):
    """Answers `perf.py` like the real one: writes its JSON file to --out and exits 0, 1 or 2."""

    def __init__(self, percent=0.0, code=None, write=True, base_ms=40.0, busy=False):
        super().__init__()
        self.percent, self.code, self.write, self.base_ms, self.busy = percent, code, write, base_ms, busy

    def __call__(self, argv, timeout=None, cwd=None, env=None):
        if "scripts/factory/perf.py" not in argv:
            return super().__call__(argv, timeout, cwd, env)
        self.calls.append((list(argv), timeout, cwd))
        verdict = "fail" if self.percent > 10 else "warn" if self.percent > 5 else "pass"
        if self.write:
            side = lambda ms: {"frame_ms_p50": {"median": ms}}  # noqa: E731
            data = {"summary": {"base": side(self.base_ms), "head": side(self.base_ms * (1 + self.percent / 100))},
                    "slowdown_percent": self.percent, "verdict": verdict, "pairs": 3,
                    "band_percent": 5.0, "fail_factor": 2.0}
            Path(argv[argv.index("--out") + 1]).write_text(json.dumps(data))
        code = self.code if self.code is not None else (1 if verdict == "fail" else 0)
        if self.busy:
            Path(argv[argv.index("--out") + 1]).write_text(
                json.dumps({"verdict": "busy", "load": 4.25, "waited_seconds": 120}))
            return gate.RunResult(3, "perf: busy\n")
        return gate.RunResult(code, "perf output\n" if code != 2 else "build failed in head (exit 101)\n")


def perf_gates(calls=None):
    """A gate before perf, to see that the perf line still comes first in the summary."""
    return [data_gate("fmt", gate.PASS, calls=calls), next(g for g in gate.GATES if g.name == "perf")]


class PerfGateTest(unittest.TestCase):
    def setUp(self):
        self.tmp, self.root = make_repo()
        self.addCleanup(self.tmp.cleanup)
        self.argv = ["commit", "--task", "7", "-m", "do it"]
        patch = mock.patch.object(gate, "PERF_PAUSED", False)  # The paused tests below turn it on.
        patch.start()
        self.addCleanup(patch.stop)

    def go(self, runner, path="crates/idb-core/src/a.rs", extra=()):
        stage(self.root, path)
        return run_main(self.argv + list(extra), self.root, runner, perf_gates())

    def perf_calls(self, runner):
        return [c for c in runner.calls if "scripts/factory/perf.py" in c[0]]

    def test_perf_plus_3_percent_passes_silently(self):
        runner = PerfRunner(3.0)
        code, out, _ = self.go(runner)
        self.assertEqual(code, 0, out)
        self.assertNotIn("PERF WARNING", out)
        self.assertIn("perf pass: base 40.00 ms, head 41.20 ms, +3.00% (3 pairs", out)
        command, timeout, cwd = self.perf_calls(runner)[0]
        self.assertEqual(command[:6], ["python3", "scripts/factory/perf.py", "--base", "HEAD", "--head", "WORKTREE"])
        self.assertEqual((timeout, cwd), (gate.TIMEOUT_PERF_S, self.root))

    def test_perf_plus_7_percent_passes_with_warning_line(self):
        code, out, _ = self.go(PerfRunner(7.0))
        self.assertEqual(code, 0, out)
        warnings = [line for line in out.splitlines() if line.startswith("PERF WARNING")]
        self.assertEqual(len(warnings), 1, out)
        self.assertIn("+7.00%", warnings[0])

    def test_perf_plus_12_percent_fails(self):
        before = sh(self.root, "git", "rev-parse", "HEAD")
        code, out, _ = self.go(PerfRunner(12.0))
        self.assertEqual(code, 1, out)
        self.assertIn("GATE FAILED: perf", out)
        self.assertIn("perf fail: base 40.00 ms, head 44.80 ms, +12.00%", out)
        self.assertEqual(sh(self.root, "git", "rev-parse", "HEAD"), before)

    def test_perf_faster_passes(self):
        code, out, _ = self.go(PerfRunner(-8.0))
        self.assertEqual(code, 0, out)
        self.assertIn("perf pass:", out)
        self.assertNotIn("PERF WARNING", out)

    def test_perf_busy_machine_skips_loudly_and_lands(self):
        runner = PerfRunner(busy=True)
        code, out, _ = self.go(runner)
        self.assertEqual(code, 0, out)
        first = out.splitlines()[0]
        self.assertTrue(first.startswith("PERF SKIPPED: machine busy"), out)
        self.assertIn("load 4.25", first)
        self.assertIn("waited 120 s", first)
        self.assertEqual(sum(line.startswith("PERF SKIPPED") for line in out.splitlines()), 1)
        command = self.perf_calls(runner)[0][0]
        self.assertEqual(command[command.index("--wait-seconds") + 1], "120")
        record = json.loads(next(Path(self.root, "results/gates").glob("*.json")).read_text())
        self.assertEqual([g["status"] for g in record["gates"] if g["name"] == "perf"], ["skipped"])
        self.assertEqual(record["perf"]["verdict"], "busy")
        self.assertEqual([record["perf"][k] for k in ("base_ms", "head_ms", "percent", "pairs")], [None] * 4)
        self.assertEqual(sh(self.root, "git", "log", "-1", "--format=%s"), "do it")

    def test_perf_passes_five_pairs(self):
        runner = PerfRunner(1.0)
        self.go(runner)
        command = self.perf_calls(runner)[0][0]
        self.assertEqual(command[command.index("--pairs") + 1], "5")

    def test_perf_os_error_is_a_fail_result_not_an_exception(self):
        import errno
        failure = OSError(errno.ENOSPC, "No space left on device")
        runner = PerfRunner()
        ctx = gate.Context(self.root, runner, ["src/a.rs"], "code")
        with mock.patch.object(gate.tempfile, "TemporaryDirectory", side_effect=failure):
            result = gate.run_perf(ctx)
        self.assertEqual(result.status, gate.FAIL)
        self.assertIn("PERF ERROR: this was not a measurement", result.output_tail)
        self.assertIn("No space left", result.output_tail)
        self.assertEqual(self.perf_calls(runner), [])

    def test_perf_build_failure_is_not_a_measurement(self):
        code, out, _ = self.go(PerfRunner(code=2, write=False))
        self.assertEqual(code, 1, out)
        self.assertIn("GATE FAILED: perf", out)
        self.assertIn("this was not a measurement", out)
        self.assertIn("perf: not a measurement", out.splitlines()[0])

    def test_perf_timeout_and_missing_file_are_not_a_measurement(self):
        class Slow(PerfRunner):
            def __call__(self, argv, timeout=None, cwd=None, env=None):
                if "scripts/factory/perf.py" in argv:
                    return gate.RunResult(-1, "", timed_out=True)
                return super().__call__(argv, timeout, cwd, env)

        code, out, _ = self.go(Slow())
        self.assertEqual(code, 1)
        self.assertIn("this was not a measurement (timed out", out)
        stage(self.root, "crates/idb-core/src/b.rs")
        code, out, _ = run_main(self.argv, self.root, PerfRunner(code=0, write=False), perf_gates())
        self.assertEqual(code, 1)
        self.assertIn("this was not a measurement (exit 0)", out)

    def test_perf_skipped_for_docs_and_scripts_changes(self):
        for path in ("docs/a.md", "scripts/factory/x.py"):
            runner = PerfRunner(50.0)
            code, out, _ = self.go(runner, path)
            self.assertEqual(code, 0, out)
            self.assertEqual(self.perf_calls(runner), [])
            self.assertNotIn("perf", out)
            sh(self.root, "git", "reset", "-q", "--hard")

    def test_perf_selected_by_crates_and_src_only(self):
        perf = next(g for g in gate.GATES if g.name == "perf")
        for path in ("crates/idb-wal/src/a.rs", "src/database.rs"):
            self.assertTrue(perf.applies([path], "code"), path)
        self.assertFalse(perf.applies(["tests/it/a.rs"], "code"))
        self.assertFalse(perf.applies(["crates/idb-wal/src/a.rs"], "scripts"))

    def test_perf_line_first_and_record_holds_numbers(self):
        code, out, _ = self.go(PerfRunner(7.0))
        self.assertEqual(code, 0, out)
        self.assertTrue(out.splitlines()[0].startswith("perf pass:"), out)
        self.assertTrue(out.splitlines()[1].startswith("PERF WARNING"), out)
        self.assertLess(out.index("perf pass:"), out.index("tier: code"))
        record = json.loads(next(Path(self.root, "results/gates").glob("*.json")).read_text())
        perf = record["perf"]
        self.assertEqual((perf["base_ms"], perf["pairs"], perf["verdict"]), (40.0, 3, "warn"))
        self.assertAlmostEqual(perf["head_ms"], 42.8)
        self.assertAlmostEqual(perf["percent"], 7.0)
        self.assertEqual([g["status"] for g in record["gates"] if g["name"] == "perf"], ["pass"])

    def test_perf_batch_runs_it_once(self):
        start = sh(self.root, "git", "rev-parse", "HEAD")
        for name, path in (("b1", "src/a.rs"), ("b2", "src/b.rs")):
            sh(self.root, "git", "checkout", "-q", "-b", name, start)
            stage(self.root, path)
            sh(self.root, "git", "commit", "-qm", name)
            sh(self.root, "git", "checkout", "-q", "main")
        plan = Path(self.root, ".git", "plan.json")
        plan.write_text(json.dumps([{"task": 1, "branch": "b1", "message": "one"},
                                    {"task": 2, "branch": "b2", "message": "two"}]))
        runner = PerfRunner(3.0)
        code, out, _ = run_main(["batch", "--plan", str(plan)], self.root, runner, perf_gates(),
                                tracker=lambda t, b: None)
        self.assertEqual(code, 0, out)
        self.assertEqual(len(self.perf_calls(runner)), 1)
        for record in Path(self.root, "results/gates").glob("*.json"):
            self.assertEqual(json.loads(record.read_text())["perf"]["pairs"], 3)

    PAUSED_LINE = ("PERF PAUSED: owner decision 2026-12-15, until DOOMbench runs; "
                   "this change was NOT measured against base")

    def test_paused_crates_change_never_starts_perf_and_lands(self):
        runner = PerfRunner(50.0)
        with mock.patch.object(gate, "PERF_PAUSED", True):
            code, out, _ = self.go(runner)
        self.assertEqual(code, 0, out)
        self.assertEqual(self.perf_calls(runner), [])
        self.assertEqual(out.splitlines()[0], self.PAUSED_LINE)
        self.assertLess(out.index("PERF PAUSED"), out.index("tier: code"))
        record = json.loads(next(Path(self.root, "results/gates").glob("*.json")).read_text())
        self.assertEqual(record["perf"], {"verdict": "paused"})
        self.assertEqual([g["status"] for g in record["gates"] if g["name"] == "perf"], ["skipped"])
        self.assertEqual(sh(self.root, "git", "log", "-1", "--format=%s"), "do it")

    def test_paused_docs_change_prints_no_perf_line(self):
        runner = PerfRunner(50.0)
        with mock.patch.object(gate, "PERF_PAUSED", True):
            code, out, _ = self.go(runner, "docs/a.md")
        self.assertEqual(code, 0, out)
        self.assertNotIn("PERF", out)
        self.assertEqual(self.perf_calls(runner), [])

    def test_paused_batch_prints_the_line_once(self):
        start = sh(self.root, "git", "rev-parse", "HEAD")
        for name, path in (("b1", "src/a.rs"), ("b2", "src/b.rs")):
            sh(self.root, "git", "checkout", "-q", "-b", name, start)
            stage(self.root, path)
            sh(self.root, "git", "commit", "-qm", name)
            sh(self.root, "git", "checkout", "-q", "main")
        plan = Path(self.root, ".git", "plan.json")
        plan.write_text(json.dumps([{"task": 1, "branch": "b1", "message": "one"},
                                    {"task": 2, "branch": "b2", "message": "two"}]))
        runner = PerfRunner(3.0)
        with mock.patch.object(gate, "PERF_PAUSED", True):
            code, out, _ = run_main(["batch", "--plan", str(plan)], self.root, runner, perf_gates(),
                                    tracker=lambda t, b: None)
        self.assertEqual(code, 0, out)
        self.assertEqual(self.perf_calls(runner), [])
        self.assertEqual(out.count("PERF PAUSED"), 1, out)
        for record in Path(self.root, "results/gates").glob("*.json"):
            self.assertEqual(json.loads(record.read_text())["perf"], {"verdict": "paused"})


class TierTest(unittest.TestCase):
    def test_tier_docs(self):
        self.assertEqual(gate.tier_of(["README.md", "docs/a/b.txt", "specs/x.md"]), "docs")

    def test_tier_scripts(self):
        self.assertEqual(gate.tier_of(["scripts/factory/gate.py", "docs/a.md"]), "scripts")
        self.assertEqual(gate.tier_of([".claude/skills/x/SKILL.md", "scripts/a.sh"]), "scripts")

    def test_tier_code(self):
        for path in ("crates/idb-core/src/lib.rs", "teeth/run.sh", "Cargo.lock", "tests/it/a.rs"):
            self.assertEqual(gate.tier_of([path]), "code", path)

    def test_tier_mixed(self):
        self.assertEqual(gate.tier_of(["docs/a.md", "scripts/x.py", "src/lib.rs"]), "code")

    def test_shuttle_trigger(self):
        yes = ["crates/idb-storage/src/buffer/pool.rs", "crates/idb-storage/src/engines/btree/tree.rs",
               "crates/idb-core/src/sync.rs", "tests/it/bpm_delete_shuttle.rs", "src/database.rs"]
        no = ["crates/idb-storage/src/engines/lsm/a.rs", "tests/it/other.rs", "crates/idb-core/src/lib.rs", "src/session.rs"]
        for path in yes:
            self.assertTrue(gate.touches_shuttle([path]), path)
        for path in no:
            self.assertFalse(gate.touches_shuttle([path]), path)

    def test_teeth_rows(self):
        tmp, root = make_repo()
        self.addCleanup(tmp.cleanup)
        Path(root, "teeth/patches").mkdir(parents=True)
        Path(root, "teeth/guards.tsv").write_text(GUARDS)
        Path(root, "teeth/patches/Q-1.patch").write_text(PATCH.format(p="crates/idb-storage/src/a.rs"))
        Path(root, "teeth/patches/Q-2.patch").write_text(PATCH.format(p="crates/idb-txn/src/b.rs"))
        # The rows are committed so that only the area rule selects them.
        sh(root, "git", "add", "-A")
        sh(root, "git", "commit", "-q", "-m", "teeth")
        # Q-3 has no patch file, so its row is ignored.
        rows = gate.teeth_rows(root, ["crates/idb-storage/src/other.rs"])
        self.assertEqual(rows, [("Q-1", 300)])
        rows = gate.teeth_rows(root, ["crates/idb-txn/x.rs", "docs/a.md"])
        self.assertEqual(rows, [("Q-2", 400)])
        self.assertEqual(gate.teeth_rows(root, ["crates/idb-sql/src/a.rs"]), [])
        self.assertEqual(gate.teeth_rows(root, ["Cargo.toml"]), [])
        # Outside crates/, the top-level directory is the area.
        Path(root, "teeth/patches/Q-3.patch").write_text(PATCH.format(p="src/engines/a.rs"))
        self.assertEqual(gate.teeth_rows(root, ["src/lib.rs"]), [("Q-3", 300)])

    def test_patch_files_any_prefix(self):
        # git writes i/ and w/ under diff.mnemonicPrefix; a row with such a patch must still be selected.
        mnemonic = "diff --git i/src/a.rs w/src/a.rs\n--- i/src/a.rs\n+++ w/src/a.rs\n@@ -1 +1 @@\n-x\n+y\n"
        self.assertEqual(gate.patch_files(mnemonic), {"src/a.rs"})
        self.assertEqual(gate.patch_files(PATCH.format(p="src/b.rs")), {"src/b.rs"})
        self.assertEqual(gate.patch_files("--- /dev/null\n+++ w/src/new.rs\n"), {"src/new.rs"})

    def test_teeth_rows_storage_modules(self):
        # The storage crate is split by module: an LSM change does not run a B+Tree or buffer row,
        # and a file outside every module (lib.rs, engines/mod.rs, Cargo.toml) runs them all.
        tmp, root = make_repo()
        self.addCleanup(tmp.cleanup)
        Path(root, "teeth/patches").mkdir(parents=True)
        Path(root, "teeth/guards.tsv").write_text(GUARDS)
        Path(root, "teeth/patches/Q-1.patch").write_text(PATCH.format(p="crates/idb-storage/src/engines/lsm/a.rs"))
        Path(root, "teeth/patches/Q-2.patch").write_text(PATCH.format(p="crates/idb-storage/src/engines/btree/b.rs"))
        Path(root, "teeth/patches/Q-3.patch").write_text(PATCH.format(p="crates/idb-storage/src/buffer/c.rs"))
        sh(root, "git", "add", "-A")
        sh(root, "git", "commit", "-q", "-m", "teeth")
        storage = "crates/idb-storage/"
        self.assertEqual(gate.teeth_rows(root, [storage + "src/engines/lsm/mod.rs"]), [("Q-1", 300)])
        self.assertEqual(gate.teeth_rows(root, [storage + "src/engines/btree/tree.rs"]), [("Q-2", 400)])
        self.assertEqual(gate.teeth_rows(root, [storage + "src/buffer/pool.rs"]), [("Q-3", 300)])
        self.assertEqual(gate.teeth_rows(root, [storage + "src/storage/disk.rs"]), [])
        everything = [("Q-1", 300), ("Q-2", 400), ("Q-3", 300)]
        for path in ("src/lib.rs", "src/engines/mod.rs", "Cargo.toml"):
            self.assertEqual(gate.teeth_rows(root, [storage + path]), everything, path)
        self.assertEqual(gate.area_of("crates/idb-txn/src/txn/mvcc.rs"), "crates/idb-txn/")


    def teeth_repo(self):
        """A repo whose HEAD holds the three-row guards file and Q-1, Q-2 patches in two areas."""
        tmp, root = make_repo()
        self.addCleanup(tmp.cleanup)
        Path(root, "teeth/patches").mkdir(parents=True)
        Path(root, "teeth/guards.tsv").write_text(GUARDS)
        Path(root, "teeth/patches/Q-1.patch").write_text(PATCH.format(p="crates/idb-storage/src/a.rs"))
        Path(root, "teeth/patches/Q-2.patch").write_text(PATCH.format(p="crates/idb-txn/src/b.rs"))
        sh(root, "git", "add", "-A")
        sh(root, "git", "commit", "-q", "-m", "teeth")
        return root

    def test_teeth_rows_patch_only_change(self):
        root = self.teeth_repo()
        # The patch file alone is a change in the teeth/ area, which no patch targets.
        self.assertEqual(gate.teeth_rows(root, ["teeth/patches/Q-2.patch"]), [("Q-2", 400)])

    def test_teeth_rows_changed_and_added_lines(self):
        root = self.teeth_repo()
        self.assertEqual(gate.teeth_rows(root, ["teeth/guards.tsv"]), [])  # Unchanged file, no rows.
        Path(root, "teeth/guards.tsv").write_text("Q-1\tcargo test a\nQ-2\tcargo test b2\t400\nQ-3\tcargo test c\n")
        self.assertEqual(gate.teeth_rows(root, ["teeth/guards.tsv"]), [("Q-2", 400)])
        Path(root, "teeth/patches/Q-4.patch").write_text(PATCH.format(p="crates/idb-sql/src/c.rs"))
        Path(root, "teeth/guards.tsv").write_text(
            "Q-1\tcargo test a\nQ-2\tcargo test b\t400\nQ-4\tcargo test d\t500\n")
        self.assertEqual(gate.teeth_rows(root, ["teeth/guards.tsv"]), [("Q-4", 500)])

    def test_teeth_rows_no_head_file_means_all_new(self):
        tmp, root = make_repo()
        self.addCleanup(tmp.cleanup)
        Path(root, "teeth/patches").mkdir(parents=True)
        Path(root, "teeth/guards.tsv").write_text(GUARDS)
        Path(root, "teeth/patches/Q-1.patch").write_text(PATCH.format(p="crates/idb-storage/src/a.rs"))
        self.assertEqual(gate.teeth_rows(root, ["docs/a.md"]), [("Q-1", 300)])


class DriverTest(unittest.TestCase):
    def setUp(self):
        self.tmp, self.root = make_repo()
        self.addCleanup(self.tmp.cleanup)
        self.argv = ["commit", "--task", "7", "-m", "do it"]

    def head(self):
        return sh(self.root, "git", "rev-parse", "HEAD")

    def test_stops_at_first_fail(self):
        stage(self.root, "src/a.rs")
        before, calls = self.head(), []
        gates = [data_gate("one", gate.PASS, calls=calls), data_gate("two", gate.FAIL, calls=calls),
                 data_gate("three", gate.PASS, calls=calls)]
        code, out, _ = run_main(self.argv, self.root, FakeRunner(), gates)
        self.assertEqual(code, 1)
        self.assertEqual(calls, ["one", "two"])
        self.assertIn("GATE FAILED: two", out)
        self.assertIn("tail line", out)
        self.assertEqual(self.head(), before)
        self.assertFalse(Path(self.root, "results").exists())

    def test_not_built_does_not_block(self):
        stage(self.root, "src/a.rs")
        gates = [data_gate("one", gate.PASS), data_gate("slot", gate.NOT_BUILT)]
        code, out, _ = run_main(self.argv, self.root, FakeRunner(), gates)
        self.assertEqual(code, 0)
        self.assertIn("not built (do not block): slot", out)
        record = self.read_record()
        self.assertEqual([g["status"] for g in record["gates"]], ["pass", "not_built"])

    def test_timeout(self):
        stage(self.root, "src/a.rs")
        timed_out = gate.RunResult(-1, "partial output", timed_out=True)
        runner = FakeRunner({"cargo fmt": timed_out})
        code, out, _ = run_main(self.argv, self.root, runner)
        self.assertEqual(code, 1)
        self.assertIn("GATE FAILED: fmt", out)
        self.assertIn("TIMEOUT", out)
        self.assertEqual(runner.calls[0][1], gate.TIMEOUT_FAST_S)

    def test_real_runner_timeout(self):
        # Covers the default runner itself: a sleeping child is killed and reported as timed out.
        outcome = gate.default_runner(["sleep", "30"], timeout=0.3)
        self.assertTrue(outcome.timed_out)

    def test_command_failure_uses_exit_code(self):
        stage(self.root, "src/a.rs")
        # The review runs before the test gates, so it must pass for the run to reach them.
        runner = FakeRunner({"cargo test --workspace --no-fail-fast": gate.RunResult(101, "boom"),
                             "droid": gate.RunResult(0, DROID_PASS)})
        with patched_review():
            code, out, _ = run_main(self.argv, self.root, runner)
        self.assertEqual(code, 1)
        self.assertIn("GATE FAILED: test-debug", out)
        names = [" ".join(c[0][:2]) for c in runner.calls]
        self.assertNotIn("cargo test --release", " ".join(" ".join(c[0]) for c in runner.calls))
        self.assertEqual(names[:3], ["cargo fmt", "cargo clippy", "cargo clippy"])

    def read_record(self):
        files = sorted(Path(self.root, "results/gates").glob("*-task7.json"))
        self.assertEqual(len(files), 1)
        return json.loads(files[0].read_text())

    def test_record_fields_and_in_commit(self):
        stage(self.root, "docs/a.md", "a\nb\n")
        parent = self.head()
        code, out, _ = run_main(self.argv, self.root, FakeRunner())
        self.assertEqual(code, 0, out)
        record = self.read_record()
        self.assertEqual(set(record), {"task", "message", "parent", "tier", "changed_paths", "gates",
                                       "seconds_total", "started_at", "finished_at", "diff_stat",
                                       "cost", "review", "perf"})
        self.assertEqual((record["task"], record["message"], record["parent"], record["tier"]),
                         (7, "do it", parent, "docs"))
        self.assertEqual(record["changed_paths"], ["docs/a.md"])
        self.assertEqual(record["diff_stat"], {"files": 1, "insertions": 2, "deletions": 0})
        self.assertIsNone(record["cost"])
        self.assertIsNone(record["review"])
        self.assertEqual(record["gates"], [])  # A docs change runs no gates.
        committed = sh(self.root, "git", "show", "--name-only", "--format=", "HEAD").splitlines()
        self.assertIn(f"results/gates/{Path(self.read_record_path()).name}", committed)
        self.assertIn("docs/a.md", committed)
        self.assertEqual(sh(self.root, "git", "log", "-1", "--format=%B"), "do it")
        self.assertEqual(sh(self.root, "git", "status", "--porcelain"), "")

    def read_record_path(self):
        return str(next(Path(self.root, "results/gates").glob("*-task7.json")))

    def test_docs_runs_no_cargo(self):
        stage(self.root, "docs/a.md")
        runner = FakeRunner()
        code, _, _ = run_main(self.argv + ["--dry-run"], self.root, runner)
        self.assertEqual((code, runner.calls), (0, []))

    def test_scripts_runs_only_pyunit(self):
        stage(self.root, "scripts/x.py")
        runner = FakeRunner()
        code, _, _ = run_main(self.argv + ["--dry-run"], self.root, runner)
        self.assertEqual(code, 0)
        self.assertEqual([c[0][:3] for c in runner.calls], [["python3", "-m", "unittest"]] * 2)

    def test_pyunit_runs_factory_and_doombench_tests(self):
        # The stage must list both test directories, so a failure in either one fails the stage.
        stage(self.root, "scripts/x.py")
        runner = FakeRunner()
        run_main(self.argv + ["--dry-run"], self.root, runner)
        directories = [c[0][c[0].index("-s") + 1] for c in runner.calls]
        self.assertEqual(directories, ["scripts/factory", "scripts/doombench"])

    def test_code_gate_order_and_slots(self):
        Path(self.root, "teeth").mkdir()
        Path(self.root, "teeth/guards.tsv").write_text("")
        sh(self.root, "git", "add", "-A")
        sh(self.root, "git", "commit", "-qm", "teeth")
        stage(self.root, "crates/idb-core/src/sync.rs")
        runner = PerfRunner()
        runner.script = {"droid": gate.RunResult(0, DROID_PASS)}
        with patched_review(), mock.patch.object(gate, "PERF_PAUSED", False):
            code, out, _ = run_main(self.argv, self.root, runner)
        self.assertEqual(code, 0, out)
        names = [g["name"] for g in self.read_record()["gates"]]
        self.assertEqual(names, ["pyunit", "fmt", "clippy", "review", "test-debug", "test-release",
                                 "shuttle", "teeth", "answers", "mutants", "perf"])
        by_name = {g["name"]: g["status"] for g in self.read_record()["gates"]}
        self.assertEqual(by_name["pyunit"], "skipped")
        self.assertEqual(by_name["shuttle"], "pass")
        self.assertEqual(by_name["teeth"], "skipped")  # No guards.tsv rows match: none exist here.
        self.assertEqual(by_name["review"], "pass")
        self.assertEqual(by_name["perf"], "pass")
        self.assertIn(["cargo", "test", "--release", "--features", "shuttle", "--test", "it", "shuttle", "-j", "2"],
                      [c[0] for c in runner.calls])

    def test_refuse_nothing_staged(self):
        code, _, err = run_main(self.argv, self.root, FakeRunner())
        self.assertEqual(code, 2)
        self.assertIn("nothing is staged", err)

    def test_refuse_unstaged_changes(self):
        stage(self.root, "src/a.rs")
        Path(self.root, "base.txt").write_text("changed\n")
        runner = FakeRunner()
        code, _, err = run_main(self.argv, self.root, runner)
        self.assertEqual((code, runner.calls), (2, []))
        self.assertIn("unstaged", err)

    def test_refuse_untracked_files(self):
        # A forgotten `git add` on a new file must not pass the gates and then break main.
        stage(self.root, "src/a.rs")
        Path(self.root, "scratch.txt").write_text("x")
        runner = FakeRunner()
        code, _, err = run_main(self.argv + ["--dry-run"], self.root, runner)
        self.assertEqual((code, runner.calls), (2, []))
        self.assertIn("untracked", err)

    def test_tracker_failure(self):
        stage(self.root, "docs/a.md")
        before = self.head()

        def broken(task, body):
            raise OSError("forge down")

        code, _, err = run_main(self.argv, self.root, FakeRunner(), tracker=broken)
        self.assertEqual(code, 0)
        self.assertIn("warning", err)
        self.assertNotEqual(self.head(), before)

    def test_tracker_comment_content(self):
        stage(self.root, "docs/a.md")
        seen = []
        run_main(self.argv, self.root, FakeRunner(), tracker=lambda t, b: seen.append((t, b)))
        self.assertEqual(seen[0][0], 7)
        self.assertIn(self.head(), seen[0][1])
        self.assertIn("Tier: docs", seen[0][1])
        self.assertIn("Total:", seen[0][1])

    def test_dry_run(self):
        stage(self.root, "docs/a.md")
        before = self.head()
        code, out, _ = run_main(self.argv + ["--dry-run"], self.root, FakeRunner())
        self.assertEqual(code, 0)
        self.assertEqual(self.head(), before)
        self.assertFalse(Path(self.root, "results").exists())
        self.assertIn("tier: docs", out)

    def test_cost_error_does_not_fail(self):
        stage(self.root, "docs/a.md")
        cost = Path(self.root, "scripts/factory/cost.py")
        cost.parent.mkdir(parents=True)
        cost.write_text("def cost_block(a, b):\n    raise RuntimeError('no data')\n")
        sh(self.root, "git", "add", "scripts/factory/cost.py")
        code, _, _ = run_main(self.argv, self.root, FakeRunner(), gates=[])
        self.assertEqual(code, 0)
        self.assertEqual(self.read_record()["cost"], {"error": "RuntimeError: no data"})

    def test_teeth_gate_runs_rows_in_clean_worktree(self):
        # Covers: matching rows run teeth/run.sh in a detached worktree holding the staged tree; exit
        # code 0 passes, non-zero fails and names the row.
        Path(self.root, "teeth/patches").mkdir(parents=True)
        Path(self.root, "teeth/guards.tsv").write_text("Q-1\tcargo test a\n")
        Path(self.root, "teeth/patches/Q-1.patch").write_text(PATCH.format(p="crates/idb-storage/src/a.rs"))
        sh(self.root, "git", "add", "-A")
        sh(self.root, "git", "commit", "-qm", "teeth")
        stage(self.root, "crates/idb-storage/src/b.rs")
        runner = FakeRunner()
        ctx = gate.Context(self.root, runner, ["crates/idb-storage/src/b.rs"], "code")
        outcome = gate.run_teeth(ctx)
        self.assertEqual(outcome.status, gate.PASS)
        argv, timeout, cwd = runner.calls[0]
        self.assertEqual((argv, timeout), (["teeth/run.sh", "Q-1"], 300 + gate.TEETH_BUILD_S))
        self.assertNotEqual(cwd, self.root)
        self.assertFalse(Path(cwd).exists())  # The worktree is removed afterwards.
        runner = FakeRunner({"teeth/run.sh": gate.RunResult(1, "NOT caught")})
        outcome = gate.run_teeth(gate.Context(self.root, runner, ["crates/idb-storage/src/b.rs"], "code"))
        self.assertEqual(outcome.status, gate.FAIL)
        self.assertIn("Q-1: exit 1", outcome.output_tail)


class BatchTest(unittest.TestCase):
    def setUp(self):
        self.tmp, self.root = make_repo()
        self.addCleanup(self.tmp.cleanup)
        self.start = self.head()
        self.plan_path = str(Path(self.root, ".git", "plan.json"))
        self.calls = []

    def head(self):
        return sh(self.root, "git", "rev-parse", "HEAD")

    def branch(self, name, path, text="x\n"):
        sh(self.root, "git", "checkout", "-q", "-b", name, self.start)
        Path(self.root, path).parent.mkdir(parents=True, exist_ok=True)
        Path(self.root, path).write_text(text)
        sh(self.root, "git", "add", path)
        sh(self.root, "git", "commit", "-qm", name)
        sh(self.root, "git", "checkout", "-q", "main")

    def plan(self, items):
        Path(self.plan_path).write_text(json.dumps(items))

    def item(self, task, branch, message=None):
        return {"task": task, "branch": branch, "message": message or f"land {task}"}

    def gates(self, review_fails_for=None, slow=gate.PASS):
        def review(ctx):
            self.calls.append(("review", ctx.task))
            return result(gate.FAIL if ctx.task == review_fails_for else gate.PASS)

        def slow_run(ctx):
            self.calls.append(("test-debug", ctx.task))
            return result(slow)

        return [data_gate("fmt", gate.PASS, calls=self.calls),
                gate.Gate("review", lambda changed, tier: tier == "code", review),
                gate.Gate("test-debug", lambda changed, tier: tier == "code", slow_run)]

    def names(self):
        return [c if isinstance(c, str) else c[0] for c in self.calls]

    def run_batch(self, extra=None, runner=None, **kw):
        seen = []
        out = run_main(["batch", "--plan", self.plan_path] + (extra or []), self.root, runner or FakeRunner(),
                       self.gates(**kw), tracker=lambda t, b: seen.append((t, b)))
        return out + (seen,)

    def assert_restored(self):
        self.assertEqual(self.head(), self.start)
        self.assertEqual(sh(self.root, "git", "status", "--porcelain"), "")

    def two_branches(self):
        self.branch("b1", "src/a.rs")
        self.branch("b2", "src/b.rs")
        self.plan([self.item(1, "b1"), self.item(2, "b2")])

    def test_batch_two_items(self):
        self.two_branches()
        code, out, err, seen = self.run_batch()
        self.assertEqual((code, err), (0, ""), out)
        self.assertEqual(sh(self.root, "git", "log", "--format=%s", f"{self.start}..HEAD").splitlines(),
                         ["land 2", "land 1"])
        self.assertEqual(out.count("committed "), 2)
        self.assertEqual(self.calls.count(("review", 1)), 1)
        self.assertEqual(self.calls.count(("review", 2)), 1)
        self.assertEqual(sorted(self.names()), ["fmt", "review", "review", "test-debug"])
        records = [json.loads(p.read_text()) for p in sorted(Path(self.root, "results/gates").glob("*.json"))]
        by_task = {r["task"]: r for r in records}
        self.assertEqual(sorted(by_task), [1, 2])
        self.assertEqual(by_task[1]["changed_paths"], ["src/a.rs"])
        self.assertEqual(by_task[2]["changed_paths"], ["src/b.rs"])
        self.assertEqual([by_task[t]["batch"]["position"] for t in (1, 2)], [1, 2])
        self.assertEqual(by_task[1]["batch"]["tasks"], [1, 2])
        self.assertEqual(by_task[1]["batch"]["tested_tree"], by_task[2]["batch"]["tested_tree"])
        self.assertEqual([g["name"] for g in by_task[1]["gates"]], ["review", "fmt", "test-debug"])
        self.assertEqual(sorted(t for t, _ in seen), [1, 2])
        self.assertIn("Batch: tasks [1, 2], position 2", dict(seen)[2])
        self.assertEqual(sh(self.root, "git", "status", "--porcelain"), "")

    def test_batch_prints_stand_in_line_once_per_batch(self):
        # Chosen: once per batch, not once per task; the line says the same for every task in it.
        self.two_branches()
        Path(self.root, "results/droid").mkdir(parents=True)
        Path(self.root, "results/droid/x.json").write_text("{}\n")
        standin = gate.GateResult(gate.PASS, 1.0, "claude", "", {"second_review_owed": True, "findings": [], "droid_file": "results/droid/x.json"})
        gates = [g if g.name != "review" else gate.Gate("review", g.applies, lambda ctx: standin)
                 for g in self.gates()]
        code, out, err = run_main(["batch", "--plan", self.plan_path], self.root, FakeRunner(), gates)
        self.assertEqual((code, err), (0, ""), out)
        self.assertEqual(out.count("REVIEW STAND-IN"), 1)
        self.assertLess(out.index("REVIEW STAND-IN"), out.index("tier: code"))

    def test_batch_review_block(self):
        self.two_branches()
        code, out, _, _ = self.run_batch(review_fails_for=2)
        self.assertEqual(code, 1)
        self.assertIn("BATCH FAILED: review (task 2)", out)
        self.assert_restored()
        self.assertFalse(Path(self.root, "results").exists())

    def test_batch_slow_gate_failure(self):
        self.two_branches()
        code, out, _, _ = self.run_batch(slow=gate.FAIL)
        self.assertEqual(code, 1)
        self.assertIn("BATCH FAILED: test-debug", out)
        self.assert_restored()

    def test_batch_conflict(self):
        self.branch("b1", "base.txt", "one\n")
        self.branch("b2", "base.txt", "two\n")
        self.plan([self.item(1, "b1"), self.item(2, "b2")])
        code, out, _, _ = self.run_batch()
        self.assertEqual(code, 1)
        self.assertIn("BATCH FAILED: merge of b2 (task 2)", out)
        self.assert_restored()

    def test_batch_tree_differs(self):
        # A runner that stages one more file just before item 2 commits, so the landed tree
        # differs from the tested one. No seam in gate.py is needed.
        root = self.root

        class Sneaky(FakeRunner):
            def __call__(self, argv, timeout=None, cwd=None, env=None):
                if argv[:4] == ["git", "commit", "-m", "land 2"]:
                    stage(root, "src/sneak.rs")
                return super().__call__(argv, timeout, cwd, env)

        self.two_branches()
        code, _, err, _ = self.run_batch(runner=Sneaky())
        self.assertEqual(code, 2)
        self.assertIn("the committed tree differs from the tested tree", err)
        self.assert_restored()

    def refused(self, expect):
        code, out, err, _ = self.run_batch()
        self.assertEqual(code, 2, out)
        self.assertIn(expect, err)
        self.assertEqual(self.head(), self.start)
        self.assertEqual(self.calls, [])

    def test_batch_refuse_bad_plans(self):
        for name in "bcdef":
            self.branch(name, f"src/{name}.rs")
        self.plan([self.item(i, n) for i, n in enumerate("bcdef")])
        self.refused("at most 4")
        self.plan([self.item(1, "b"), self.item(1, "c")])
        self.refused("twice")
        self.plan([self.item(1, "b"), self.item(2, "b")])
        self.refused("twice")
        self.plan([self.item(1, "b", "a\nb")])
        self.refused("one line")
        self.plan([])
        self.refused("list of")
        Path(self.plan_path).write_text("{")
        self.refused("cannot read")
        Path(self.plan_path).unlink()
        self.refused("cannot read")

    def test_batch_refuse_dirty_tree(self):
        self.branch("b1", "src/a.rs")
        self.plan([self.item(1, "b1")])
        stage(self.root, "src/staged.rs")
        self.refused("staged")
        sh(self.root, "git", "reset", "-q")
        Path(self.root, "src/staged.rs").unlink()
        Path(self.root, "base.txt").write_text("changed\n")
        self.refused("unstaged")
        sh(self.root, "git", "checkout", "base.txt")
        Path(self.root, "loose.txt").write_text("x")
        self.refused("untracked")

    def test_batch_dry_run(self):
        self.two_branches()
        code, out, _, seen = self.run_batch(["--dry-run"])
        self.assertEqual(code, 0, out)
        self.assertEqual(sorted(self.names()), ["fmt", "review", "review", "test-debug"])
        self.assert_restored()
        self.assertEqual((seen, Path(self.root, "results").exists()), ([], False))

    def test_batch_docs_item(self):
        self.branch("b1", "docs/a.md")
        self.branch("b2", "src/b.rs")
        self.plan([self.item(1, "b1"), self.item(2, "b2")])
        code, out, _, _ = self.run_batch()
        self.assertEqual(code, 0, out)
        self.assertEqual(self.calls.count(("review", 1)), 0)
        self.assertEqual(self.calls.count(("review", 2)), 1)
        records = {json.loads(p.read_text())["task"]: json.loads(p.read_text())
                   for p in Path(self.root, "results/gates").glob("*.json")}
        self.assertEqual(records[1]["tier"], "docs")
        self.assertNotIn("review", [g["name"] for g in records[1]["gates"]])
        self.assertIn("review", [g["name"] for g in records[2]["gates"]])


class ReviewGateTest(unittest.TestCase):
    def setUp(self):
        self.tmp, self.root = make_repo()
        self.addCleanup(self.tmp.cleanup)
        self.argv = ["commit", "--task", "7", "-m", "do it"]
        self.gates = [g for g in gate.GATES if g.name == "review"]

    def droid_calls(self, runner):
        return [c for c in runner.calls if c[0][0] == "droid"]

    def test_review_runs_after_clippy_and_in_snapshot(self):
        stage(self.root, "src/a.rs")
        order = []
        first = gate.Gate("fmt", lambda changed, tier: True,
                          lambda ctx: order.append("fmt") or result(gate.PASS))

        class Spy(FakeRunner):
            def __call__(self, argv, timeout=None, cwd=None, env=None):
                if argv[0] == "droid":
                    order.append("review")
                return super().__call__(argv, timeout, cwd, env)

        runner = Spy({"droid": gate.RunResult(0, DROID_PASS)})
        with patched_review():
            code, _, _ = run_main(self.argv + ["--dry-run"], self.root, runner, [first] + self.gates)
        self.assertEqual((code, order), (0, ["fmt", "review"]))
        work = self.droid_calls(runner)[0][2]
        self.assertNotEqual(work, self.root)  # Ran in the snapshot worktree.
        self.assertFalse(Path(work).exists())  # And it is removed again.
        names = [g.name for g in gate.GATES]
        self.assertEqual(names.index("review"), names.index("clippy") + 1)  # Before every test gate.

    def test_review_skipped_outside_code_tier(self):
        stage(self.root, "scripts/x.py")
        runner = FakeRunner()
        code, _, _ = run_main(self.argv + ["--dry-run"], self.root, runner)
        self.assertEqual((code, self.droid_calls(runner)), (0, []))

    def test_record_review_field_and_staged_droid_file(self):
        stage(self.root, "src/a.rs")
        runner = FakeRunner({"droid": gate.RunResult(0, DROID_PASS)})
        with patched_review():
            code, out, _ = run_main(self.argv, self.root, runner, self.gates)
        self.assertEqual(code, 0, out)
        record = json.loads(next(Path(self.root, "results/gates").glob("*-task7.json")).read_text())
        field = record["review"]
        self.assertEqual(set(field), {"model", "verdict", "findings", "droid_file", "factory_credits"})
        self.assertEqual((field["model"], field["verdict"], field["factory_credits"]), ("gpt-6.2-sol", "pass", 42))
        committed = sh(self.root, "git", "show", "--name-only", "--format=", "HEAD").splitlines()
        self.assertIn(field["droid_file"], committed)
        self.assertEqual(json.loads(Path(self.root, field["droid_file"]).read_text())["kind"], "review")
        self.assertEqual(sh(self.root, "git", "status", "--porcelain"), "")

    def claude_patch(self):
        stack = contextlib.ExitStack()
        stack.enter_context(patched_review())
        stack.enter_context(mock.patch.object(gate.review, "REVIEW_BACKEND", "claude"))
        return stack

    def test_claude_record_and_printed_line(self):
        stage(self.root, "src/a.rs")
        runner = FakeRunner({"claude": gate.RunResult(0, CLAUDE_PASS)})
        with self.claude_patch():
            code, out, _ = run_main(self.argv, self.root, runner, self.gates)
        self.assertEqual(code, 0, out)
        self.assertEqual(out.count("REVIEW STAND-IN: Claude Opus reviewed this change; "
                                   "a Droid review is owed after the quota reset"), 1)
        self.assertLess(out.index("REVIEW STAND-IN"), out.index("tier: code"))
        field = json.loads(next(Path(self.root, "results/gates").glob("*-task7.json")).read_text())["review"]
        self.assertEqual((field["model"], field["backend"], field["second_review_owed"], field["usd"]),
                         ("claude-opus-5-5", "claude", True, 0.31))
        self.assertEqual(runner.calls[0][0][0], "claude")

    def test_claude_unavailable_does_not_land(self):
        stage(self.root, "src/a.rs")
        head = sh(self.root, "git", "rev-parse", "HEAD")
        runner = FakeRunner({"claude": gate.RunResult(1, "login required")})
        with self.claude_patch():
            code, out, _ = run_main(self.argv, self.root, runner, self.gates)
        self.assertEqual(code, 1)
        self.assertIn("review unavailable", out)
        self.assertEqual(sh(self.root, "git", "rev-parse", "HEAD"), head)

    def test_model_override_by_environment(self):
        stage(self.root, "src/a.rs")
        runner = FakeRunner({"droid": gate.RunResult(0, DROID_PASS)})
        with patched_review():
            os.environ["IDB_REVIEW_MODEL"] = "other-model"
            run_main(self.argv + ["--dry-run"], self.root, runner, self.gates)
        argv = self.droid_calls(runner)[0][0]
        self.assertEqual(argv[argv.index("-m") + 1], "other-model")

    def test_failed_review_prints_findings_and_keeps_file_unstaged(self):
        stage(self.root, "src/a.rs")
        before = sh(self.root, "git", "rev-parse", "HEAD")
        runner = FakeRunner({"droid": gate.RunResult(0, DROID_BLOCK)})
        with patched_review():
            code, out, _ = run_main(self.argv, self.root, runner, self.gates)
            self.assertEqual(code, 1)
            self.assertIn("GATE FAILED: review", out)
            self.assertIn("drops data", out)
            self.assertIn("crash after ack", out)
            self.assertEqual(sh(self.root, "git", "rev-parse", "HEAD"), before)
            files = list(Path(self.root, "results/droid").glob("*-task7-review.json"))
            self.assertEqual(len(files), 1)  # Kept for cost accounting.
            self.assertEqual(sh(self.root, "git", "diff", "--cached", "--name-only"), "src/a.rs")
            # The leftover file must not make the next gate run refuse with "untracked files".
            again = FakeRunner({"droid": gate.RunResult(0, DROID_PASS)})
            code, _, err = run_main(self.argv + ["--dry-run"], self.root, again, self.gates)
            self.assertEqual((code, err), (0, ""))

    def test_review_unavailable_fails(self):
        stage(self.root, "src/a.rs")
        runner = FakeRunner({"droid": gate.RunResult(-1, "", timed_out=True)})
        with patched_review():
            code, out, _ = run_main(self.argv, self.root, runner, self.gates)
        self.assertEqual(code, 1)
        self.assertIn("review unavailable", out)
        self.assertEqual(len(self.droid_calls(runner)), 2)


def metadata_json(root):
    """Workspace: app (root) -> core, sql; sql -> core; testkit -> app (dev); tool alone; core/sub nested in core."""
    layout = {"app": (".", ["core", "sql", "serde"]), "core": ("crates/core", []), "sql": ("crates/sql", ["core"]),
              "sub": ("crates/core/sub", []), "testkit": ("testkit", ["app"]), "tool": ("tools/tool", [])}
    packages = [{"name": n, "id": f"{n} 0.1.0", "manifest_path": str(Path(root, d, "Cargo.toml")).replace("/./", "/"),
                 "dependencies": [{"name": x} for x in deps]} for n, (d, deps) in layout.items()]
    packages.append({"name": "serde", "id": "serde 1.0", "manifest_path": "/registry/serde/Cargo.toml",
                     "dependencies": []})
    return json.dumps({"packages": packages, "workspace_members": [f"{n} 0.1.0" for n in layout]})


class ScopeTest(unittest.TestCase):
    ALL = ["app", "core", "sql", "sub", "testkit", "tool"]

    def setUp(self):
        self.tmp, self.root = make_repo()
        self.addCleanup(self.tmp.cleanup)
        self.metadata = gate.RunResult(0, metadata_json(self.root))

    def runner(self):
        return FakeRunner({"cargo metadata": self.metadata, "droid": gate.RunResult(0, DROID_PASS)})

    def affected(self, changed):
        ctx = gate.Context(self.root, self.runner(), changed, "code")
        return gate.affected_packages(ctx)

    def test_scope_leaf_runs_only_itself(self):
        self.assertEqual(self.affected(["tools/tool/src/lib.rs"]), (["tool"], [p for p in self.ALL if p != "tool"]))

    def test_scope_dependents_are_transitive_with_dev_edge(self):
        ran, skipped = self.affected(["crates/core/src/a.rs"])
        self.assertEqual(ran, ["app", "core", "sql", "testkit"])  # sql by a normal edge, testkit by app's dev edge.
        self.assertEqual(skipped, ["sub", "tool"])

    def test_scope_longest_prefix_owns_the_path(self):
        self.assertEqual(self.affected(["crates/core/sub/src/a.rs"])[0], ["sub"])

    def test_scope_root_files_belong_to_the_root_package(self):
        for path in ("tests/it/a.rs", "src/lib.rs", "benches/b.rs", "README.md"):
            self.assertEqual(self.affected([path])[0], ["app", "testkit"], path)

    def test_scope_workspace_inputs_run_everything(self):
        for path in ("Cargo.toml", "Cargo.lock", "rust-toolchain.toml", ".cargo/config.toml", "build.rs",
                     "scripts/x.py", "teeth/run.sh", "fuzz/a.rs", ".github/w.yml", ".forgejo/w.yml"):
            self.assertEqual(self.affected([path, "tools/tool/src/lib.rs"]), (None, []), path)
        self.assertEqual(self.affected(["crates/core/Cargo.toml"])[0], ["app", "core", "sql", "testkit"])

    def test_scope_bad_metadata_runs_everything(self):
        for bad in (gate.RunResult(1, "error"), gate.RunResult(0, "warning: x\n{"), gate.RunResult(0, "{}"),
                    gate.RunResult(-1, "", timed_out=True)):
            self.metadata = bad
            self.assertEqual(self.affected(["tools/tool/src/lib.rs"]), (None, []))

    def test_scope_all_members_reached_uses_the_workspace_command(self):
        stage(self.root, "src/a.rs")
        runner = self.runner()
        run_main(["commit", "--task", "7", "-m", "m", "--dry-run"], self.root, runner,
                 [gate.test_gate("test-debug", ["--no-fail-fast", "-j", "2"])])
        tests = [c[0] for c in runner.calls if c[0][:2] == ["cargo", "test"]]
        self.assertEqual(tests, [["cargo", "test", "-p", "app", "-p", "testkit", "--no-fail-fast", "-j", "2"]])
        self.metadata = gate.RunResult(0, "nope")
        runner = self.runner()
        run_main(["commit", "--task", "7", "-m", "m", "--dry-run"], self.root, runner,
                 [gate.test_gate("test-release", ["--release", "--no-fail-fast", "-j", "2"])])
        tests = [c[0] for c in runner.calls if c[0][:2] == ["cargo", "test"]]
        self.assertEqual(tests, [["cargo", "test", "--workspace", "--release", "--no-fail-fast", "-j", "2"]])

    def test_scope_everything_reached_by_closure_is_the_workspace(self):
        self.assertEqual(self.affected(["crates/core/src/a.rs", "tools/tool/src/a.rs", "crates/core/sub/a.rs"]),
                         (None, []))

    def test_scope_record_summary_and_tracker_name_ran_and_skipped(self):
        stage(self.root, "tools/tool/src/lib.rs")
        seen = []
        with patched_review():
            code, out, _ = run_main(["commit", "--task", "7", "-m", "m"], self.root, self.runner(),
                                    [gate.test_gate("test-release", ["--release", "--no-fail-fast", "-j", "2"])],
                                    tracker=lambda t, b: seen.append(b))
        self.assertEqual(code, 0, out)
        self.assertIn("(1 of 6 packages; skipped: app, core, sql, sub, testkit)", out)
        self.assertIn("(1 of 6 packages; skipped: app, core, sql, sub, testkit)", seen[0])
        record = json.loads(next(Path(self.root, "results/gates").glob("*-task7.json")).read_text())
        entry = record["gates"][0]
        self.assertEqual(entry["packages"], {"ran": ["tool"], "skipped": ["app", "core", "sql", "sub", "testkit"]})
        self.assertIn("cargo test -p tool --release", entry["command"])
        self.assertIn("skipped, the change cannot reach them: app, core, sql, sub, testkit", entry["command"])

    def test_scope_batch_uses_the_union(self):
        start = sh(self.root, "git", "rev-parse", "HEAD")
        for name, path in (("b1", "tools/tool/src/a.rs"), ("b2", "crates/sql/src/b.rs")):
            sh(self.root, "git", "checkout", "-q", "-b", name, start)
            stage(self.root, path)
            sh(self.root, "git", "commit", "-qm", name)
            sh(self.root, "git", "checkout", "-q", "main")
        plan = Path(self.root, ".git", "plan.json")
        plan.write_text(json.dumps([{"task": 1, "branch": "b1", "message": "one"},
                                    {"task": 2, "branch": "b2", "message": "two"}]))
        runner = self.runner()
        code, out, err = run_main(["batch", "--plan", str(plan), "--dry-run"], self.root, runner,
                                  [gate.test_gate("test-debug", ["--no-fail-fast", "-j", "2"])])
        self.assertEqual(code, 0, out + err)
        tests = [c[0] for c in runner.calls if c[0][:2] == ["cargo", "test"]]
        self.assertEqual(tests, [["cargo", "test", "-p", "app", "-p", "sql", "-p", "testkit", "-p", "tool",
                                  "--no-fail-fast", "-j", "2"]])
        self.assertIn("(4 of 6 packages; skipped: core, sub)", out)


class HookTest(unittest.TestCase):
    def setup_repo(self, branch):
        tmp, root = make_repo(branch)
        self.addCleanup(tmp.cleanup)
        hooks = Path(root, "hooks")
        hooks.mkdir()
        (hooks / "pre-commit").write_text(HOOK.read_text())
        (hooks / "pre-commit").chmod(0o755)
        sh(root, "git", "config", "core.hooksPath", "hooks")
        Path(root, "f.txt").write_text("f\n")
        sh(root, "git", "add", "f.txt")
        return root

    def commit(self, root, env=None):
        merged = {k: v for k, v in os.environ.items() if k != "IDB_GATE_COMMIT"}
        merged.update(env or {})
        return subprocess.run(["git", "commit", "-m", "x"], cwd=root, capture_output=True, text=True,
                              env=merged)

    def test_hook_blocks_main(self):
        root = self.setup_repo("main")
        done = self.commit(root)
        self.assertEqual(done.returncode, 1)
        self.assertIn("Direct commits to main are blocked", done.stderr)

    def test_hook_allows_with_variable(self):
        root = self.setup_repo("main")
        self.assertEqual(self.commit(root, {"IDB_GATE_COMMIT": "1"}).returncode, 0)

    def test_hook_ignores_other_branches(self):
        root = self.setup_repo("work")
        self.assertEqual(self.commit(root).returncode, 0)

    def test_install_hook(self):
        tmp, root = make_repo()
        self.addCleanup(tmp.cleanup)
        code, _, _ = run_main(["install-hook"], root, FakeRunner())
        self.assertEqual(code, 0)
        self.assertEqual(sh(root, "git", "config", "core.hooksPath"), "scripts/factory/hooks")

    def test_hook_file_is_executable(self):
        self.assertTrue(os.access(HOOK, os.X_OK))


class FailedTestsTest(unittest.TestCase):
    """Task 293 (F-23): a failed stage names its failed tests from the FULL output, not the tail."""

    PLANTED = (
        "running 3 tests\n"
        "test early::one ... FAILED\n"
        + "".join(f"test pass::t{i} ... ok\n" for i in range(gate.TAIL_LINES * 3))
        + "\nfailures:\n\n---- early::one stdout ----\n"
        "thread 'early::one' panicked at crates/x/src/lib.rs:10:5:\n"
        "assertion `left == right` failed\n  left: 1\n right: 2\n"
        + "".join(f"test pass::u{i} ... ok\n" for i in range(gate.TAIL_LINES * 3))
        + "error: 1 target failed:\n    `-p interchangedb --test it`\n"
    )

    def run_stage(self, output, timed_out=False):
        runner = FakeRunner({"cargo test": gate.RunResult(-1 if timed_out else 101, output, timed_out)})
        ctx = gate.Context("/", runner, ["src/a.rs"], "code")
        return gate.run_commands(ctx, [["cargo", "test"]], 60)

    def test_planted_failure_survives_the_tail(self):
        stage_result = self.run_stage(self.PLANTED)
        self.assertNotIn("early::one", stage_result.output_tail)  # The tail lost it.
        tests = stage_result.failures["failed_tests"]
        self.assertEqual([t["name"] for t in tests], ["early::one"])
        self.assertIn("panicked at crates/x/src/lib.rs:10:5", tests[0]["panic"])
        self.assertIn("left: 1", tests[0]["panic"])
        self.assertEqual(stage_result.failures["failed_targets"], ["-p interchangedb --test it"])
        # The record entry and the console both carry it.
        tmp, root = make_repo()
        self.addCleanup(tmp.cleanup)
        stage(root, "src/a.rs")
        failing = gate.Gate("test-debug", lambda changed, tier: True, lambda ctx: stage_result)
        code, out, _ = run_main(["commit", "--task", "7", "-m", "m"], root, FakeRunner(), gates=[failing])
        self.assertEqual(code, 1)
        self.assertLess(out.index("GATE FAILED: test-debug"), out.index("FAILED TEST: early::one"))
        self.assertIn("panicked at crates/x/src/lib.rs:10:5", out)
        gate.record_and_commit(mock.Mock(task=7, message="m"), root, FakeRunner(), lambda t, b: None,
                               "code", ["src/a.rs"], [("test-debug", stage_result)], gate.utc_now(), 1.0)
        record = json.loads(next(Path(root, "results/gates").glob("*.json")).read_text())
        self.assertEqual(record["gates"][0]["failed_tests"][0]["name"], "early::one")

    def test_timeout_without_failed_test(self):
        stage_result = self.run_stage("running 1 test\nTIMEOUT\n", timed_out=True)
        self.assertEqual(stage_result.failures, {"failed_tests": [], "failed_targets": []})

    def test_bounds(self):
        output = "".join(
            f"test t::n{i} ... FAILED\n" for i in range(200)
        ) + "failures:\n" + "".join(
            f"\n---- t::n{i} stdout ----\nthread 'x' panicked at f.rs:1:1:\n" + "z" * 5000 + "\n"
            for i in range(200)
        )
        failures = self.run_stage(output).failures
        self.assertEqual(len(failures["failed_tests"]), gate.FAILED_TESTS_MAX)
        self.assertTrue(all(0 < len(t["panic"]) <= gate.PANIC_CHARS_MAX for t in failures["failed_tests"]))

    def test_pass_has_no_failure_noise(self):
        self.assertIsNone(gate.GateResult(gate.PASS, 1.0, "c", "").failures)
        ctx = gate.Context("/", FakeRunner(), ["src/a.rs"], "code")
        passed = gate.run_commands(ctx, [["cargo", "test"]], 60)
        self.assertIsNone(passed.failures)
        tmp, root = make_repo()
        self.addCleanup(tmp.cleanup)
        stage(root, "src/a.rs")
        gate.record_and_commit(mock.Mock(task=7, message="m"), root, FakeRunner(), lambda t, b: None,
                               "code", ["src/a.rs"], [("test-debug", passed)], gate.utc_now(), 1.0)
        record = json.loads(next(Path(root, "results/gates").glob("*.json")).read_text())
        self.assertNotIn("failed_tests", record["gates"][0])
        self.assertNotIn("failed_targets", record["gates"][0])


if __name__ == "__main__":
    unittest.main()
