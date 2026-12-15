# Tests for perf.py. Cargo, git and doombench are fakes.
# Every test here is a script unit test outside the eight verification paths.
#
# test_verdict_*          fail beyond the threshold, warn between band and threshold, pass inside the band.
# test_median_*           median of values; empty input is an error.
# test_interleave_order   base, head, base, head, ...
# test_args_limits        pairs 1..20, frames 1..300.
# test_load_*             a busy machine is waited for, then refused, unless --allow-busy.
# test_start_*            start waits and proceeds when the load drops; gives up after the bound.
# test_end_*              a busy end makes an attempt invalid and it is repeated; three give `busy` (exit 3).
# test_allow_busy_*       --allow-busy skips the waits and the end check.
# test_attempts_listed    the JSON lists every attempt and which one gave the verdict.
# test_runs_from_any_cwd  `perf.py --help` works from another working directory.
# test_build_failure_*    a failed or timed out build is exit 2 and no run starts.
# test_run_failure_*      a failed, timed out, or JSON-less run is exit 2.
# test_end_to_end_*       fake runner: runs alternate, medians, verdict exit codes, JSON content.
# test_workload_*        B is measured only when both binaries list --workload; judged like A; a missing JSON field is A.
# test_busy_during_workload_b   a busy B run discards the attempt (exit 3).
# test_out_never_overwritten   an existing result file is not replaced.
import contextlib
import io
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import perf  # noqa: E402
from perf import gate  # noqa: E402


SIDES = perf.SIDES


class FakeRunner:
    """git and cargo succeed. A doombench run writes its JSON with the next timing for its side."""

    def __init__(self, timings, build_code=0, build_timeout=False, run_code=0, run_timeout=False, write_json=True,
                 flag_sides=(), b_timings=None, workload_field=True):
        # `flag_sides`: the sides whose --help lists --workload. `b_timings`: like `timings`, for workload B.
        self.flag_sides, self.workload_field = set(flag_sides), workload_field
        self.timings_b = {side: list(values) for side, values in (b_timings or {}).items()}
        self.timings = {side: list(values) for side, values in timings.items()}
        self.build_code, self.build_timeout = build_code, build_timeout
        self.run_code, self.run_timeout, self.write_json = run_code, run_timeout, write_json
        self.calls, self.order = [], []

    def __call__(self, argv, timeout=None, cwd=None, env=None):
        self.calls.append((list(argv), timeout, cwd))
        if argv[0] == "git":
            return gate.RunResult(0, "abc123\n")
        if argv[0] == "cargo":
            return gate.RunResult(self.build_code, "build log", self.build_timeout)
        side = "base" if "/base/" in argv[0] else "head"
        if argv[1:] == ["--help"]:
            return gate.RunResult(0, "--frames N" + (" --workload W" if side in self.flag_sides else ""))
        workload = argv[argv.index("--workload") + 1] if "--workload" in argv else "a"
        self.order.append(side if workload == "a" else f"{side}:{workload}")
        if self.run_code or self.run_timeout:
            return gate.RunResult(self.run_code, "run log", self.run_timeout)
        if self.write_json:
            ms = (self.timings if workload == "a" else self.timings_b)[side].pop(0)
            rounds = [{"round": i + 1, "frame_ms_p50": ms, "frame_ms_p99": ms * 2,
                       "frames_per_second": 1000 / ms, "seconds": 5.0} for i in range(3)]
            Path(argv[argv.index("--json") + 1]).write_text(json.dumps({"measurements": rounds, **self.extra(workload)}))
        return gate.RunResult(0, "")


    def extra(self, workload):
        return {"workload": workload} if self.workload_field and (workload != "a" or self.flag_sides) else {}


class PerfTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)

    def go(self, runner, *extra, load=1.0, pairs=2):
        """`load` is one number, or a list of readings (the last one repeats). Sleeps are recorded, not taken."""
        readings = list(load) if isinstance(load, list) else [load]
        self.reads, self.sleeps = 0, []

        def load_reader():
            self.reads += 1
            return readings.pop(0) if len(readings) > 1 else readings[0]

        out = self.dir / "out" / "r.json"
        argv = ["--base", "main", "--head", "WORKTREE", "--pairs", str(pairs), "--out", str(out), *extra]
        stdout, stderr = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
            code = perf.main(argv, runner=runner, root=str(self.dir), cache=str(self.dir / "cache"),
                             load_reader=load_reader, sleeper=self.sleeps.append)
        return code, stdout.getvalue(), stderr.getvalue(), out

    def test_verdict_fail_beyond_threshold(self):
        self.assertEqual(perf.verdict(100, 111)[1], "fail")

    def test_verdict_warn_between_band_and_threshold(self):
        self.assertEqual(perf.verdict(100, 107)[1], "warn")

    def test_verdict_pass_inside_band_equal_and_faster(self):
        for head in (104, 100, 50):
            self.assertEqual(perf.verdict(100, head)[1], "pass")

    def test_verdict_edges_are_not_beyond(self):
        self.assertEqual(perf.verdict(100, 105)[1], "pass")
        self.assertEqual(perf.verdict(100, 110)[1], "warn")

    def test_thresholds_are_5_warn_and_10_fail(self):
        self.assertEqual((perf.BAND_PERCENT, perf.BAND_PERCENT * perf.FAIL_FACTOR), (5.0, 10.0))
        for head, expected in ((103, "pass"), (107, "warn"), (112, "fail"), (90, "pass")):
            self.assertEqual(perf.verdict(100, head)[1], expected, head)

    def test_verdict_zero_base_is_error(self):
        with self.assertRaises(perf.PerfError):
            perf.verdict(0, 5)

    def test_median_values_and_empty(self):
        self.assertEqual(perf.median([3, 1, 2]), 2)
        self.assertEqual(perf.median([1, 2, 3, 4]), 2.5)
        with self.assertRaises(perf.PerfError):
            perf.median([])

    def test_interleave_order(self):
        self.assertEqual(perf.interleave(3), ["base", "head"] * 3)

    def test_args_limits(self):
        for pairs, frames in ((0, 100), (21, 100), (5, 0), (5, 301)):
            with self.assertRaises(perf.PerfError):
                perf.check_args(pairs, frames)
        perf.check_args(1, 1)
        perf.check_args(20, 300)

    def test_load_busy_refused_and_override(self):
        no_sleep = lambda seconds: None  # noqa: E731
        with self.assertRaises(perf.BusyError):
            perf.wait_for_quiet(lambda: 3.5, no_sleep, False)
        self.assertEqual(perf.wait_for_quiet(lambda: 3.5, no_sleep, True), 3.5)
        self.assertEqual(perf.wait_for_quiet(lambda: 3.0, no_sleep, False), 3.0)
        runner = FakeRunner({"base": [40] * 2, "head": [40] * 2})
        code, _, err, out = self.go(runner, load=4.0)
        self.assertEqual(code, perf.EXIT_BUSY)
        self.assertIn("busy", err)
        self.assertEqual(sum(self.sleeps), perf.LOAD_WAIT_SECONDS_MAX)
        self.assertEqual(runner.calls, [])  # Refused before any git or cargo call.
        data = json.loads(out.read_text())  # A busy result file is written, with the load and the wait.
        self.assertEqual((data["verdict"], data["load"], data["waited_seconds"]), ("busy", 4.0, 600))
        out.unlink()
        code, *_ = self.go(runner, "--allow-busy", load=4.0)
        self.assertEqual(code, 0)

    def test_build_failure_is_error(self):
        for kwargs in ({"build_code": 101}, {"build_timeout": True}):
            runner = FakeRunner({"base": [], "head": []}, **kwargs)
            code, _, err, out = self.go(runner)
            self.assertEqual(code, 2)
            self.assertIn("build failed", err)
            self.assertEqual(runner.order, [])
            self.assertFalse(out.exists())

    def test_run_failure_is_error(self):
        for kwargs in ({"run_code": 1}, {"run_timeout": True}, {"write_json": False}):
            runner = FakeRunner({"base": [40], "head": [40]}, **kwargs)
            code, _, err, out = self.go(runner)
            self.assertEqual(code, 2)
            self.assertFalse(out.exists())

    def test_end_to_end_interleaved_and_passes(self):
        runner = FakeRunner({"base": [40, 42], "head": [41, 43]})
        code, text, _, out = self.go(runner)
        self.assertEqual(code, 0)
        self.assertEqual(runner.order, ["base", "head", "base", "head"])
        data = json.loads(out.read_text())
        self.assertEqual([r["side"] for r in data["runs"]], runner.order)
        self.assertEqual(data["summary"]["base"]["frame_ms_p50"]["median"], 41)
        self.assertEqual(data["summary"]["head"]["frame_ms_p50"]["run_median_max"], 43)
        self.assertEqual(data["verdict"], "pass")
        self.assertEqual((data["head"], data["load_start"], data["pairs"]), ("WORKTREE", 1.0, 2))
        self.assertIn("PASS", text)
        timeouts = {c[1] for c in runner.calls if c[0][0] == "cargo"}
        self.assertEqual(timeouts, {perf.BUILD_TIMEOUT_S})

    def test_end_to_end_warn_exits_zero_and_fail_exits_one(self):
        code, text, _, _ = self.go(FakeRunner({"base": [100] * 2, "head": [107] * 2}))
        self.assertEqual((code, "WARN" in text), (0, True))
        self.dir = Path(tempfile.mkdtemp(dir=self.dir))
        code, text, _, _ = self.go(FakeRunner({"base": [100] * 2, "head": [120] * 2}))
        self.assertEqual((code, "FAIL" in text), (1, True))

    def test_start_waits_then_proceeds(self):
        runner = FakeRunner({"base": [40] * 2, "head": [40] * 2})
        # Busy twice, then quiet for the pre-build check, the attempt start and the attempt end.
        code, _, _, out = self.go(runner, load=[5.0, 4.0, 1.0])
        self.assertEqual(code, 0)
        self.assertEqual(self.sleeps, [perf.LOAD_POLL_SECONDS] * 2)
        self.assertEqual(len(json.loads(out.read_text())["attempts"]), 1)

    def test_start_gives_up_after_bound(self):
        runner = FakeRunner({"base": [40] * 2, "head": [40] * 2})
        code, _, err, out = self.go(runner, load=9.0)
        self.assertEqual(code, perf.EXIT_BUSY)
        self.assertEqual(len(self.sleeps), perf.LOAD_WAIT_SECONDS_MAX // perf.LOAD_POLL_SECONDS)
        self.assertEqual(runner.order, [])
        self.assertEqual(json.loads(out.read_text())["verdict"], "busy")

    def test_wait_seconds_argument_shortens_the_wait(self):
        runner = FakeRunner({"base": [40] * 2, "head": [40] * 2})
        code, _, _, out = self.go(runner, "--wait-seconds", "120", load=9.0)
        self.assertEqual((code, sum(self.sleeps)), (perf.EXIT_BUSY, 120))
        self.assertEqual(json.loads(out.read_text())["waited_seconds"], 120)

    def test_end_busy_invalidates_and_repeats(self):
        # Loads read in order: pre-build, start 1, end 1 (busy), start 2, end 2.
        # Attempt 1 would say +20 percent (fail). Attempt 2 is clean and says pass.
        runner = FakeRunner({"base": [100, 100, 100, 100], "head": [120, 120, 100, 100]})
        code, _, _, out = self.go(runner, load=[1.0, 1.0, 1.0, 1.0, 1.0, 5.0, 1.0], pairs=2)
        self.assertEqual(code, 0)
        data = json.loads(out.read_text())
        self.assertEqual(data["verdict"], "pass")
        self.assertEqual(data["verdict_attempt"], 1)
        self.assertEqual([a["valid"] for a in data["attempts"]], [False, True])
        self.assertEqual(data["load_end"], 1.0)

    def test_end_busy_three_times_is_invalid(self):
        runner = FakeRunner({"base": [40] * 6, "head": [40] * 6})
        code, _, err, out = self.go(runner, load=[1.0] + [1.0, 1.0, 1.0, 1.0, 5.0] * 3)
        self.assertEqual(code, perf.EXIT_BUSY)
        self.assertIn("busy", err)
        data = json.loads(out.read_text())
        self.assertEqual((data["verdict"], data["verdict_attempt"]), ("busy", None))
        self.assertEqual(len(data["attempts"]), perf.ATTEMPTS_MAX)
        self.assertNotIn("summary", data)

    def test_busy_in_the_middle_discards_every_attempt(self):
        # Quiet at the start and at the end, busy after run 3 of 4: a burst. Each attempt is discarded.
        # The slow head would say +50 percent, which must never become a `fail`.
        runner = FakeRunner({"base": [40] * 6, "head": [60] * 6})
        load = [1.0] + [1.0, 1.0, 1.0, 5.0, 1.0] * 3  # Per attempt: start, then runs 1, 2 (quiet), 3 (busy), 4.
        code, _, err, out = self.go(runner, load=load, pairs=2)
        self.assertEqual(code, perf.EXIT_BUSY)
        data = json.loads(out.read_text())
        self.assertEqual((data["verdict"], data["verdict_attempt"]), ("busy", None))
        self.assertEqual(len(data["attempts"]), perf.ATTEMPTS_MAX)
        for attempt in data["attempts"]:
            self.assertEqual(attempt["load_samples"], [1.0, 1.0, 5.0, 1.0])
            self.assertEqual((attempt["load_end"], attempt["valid"]), (1.0, False))

    def test_busy_reports_highest_sample_and_says_so(self):
        # Samples 5.0 mid-run, quiet at the end of every attempt: the text must not say "ended busy".
        runner = FakeRunner({"base": [40] * 6, "head": [40] * 6})
        code, _, err, out = self.go(runner, load=[1.0] + [1.0, 1.0, 5.5, 1.0, 1.0] * 3, pairs=2)
        self.assertEqual(code, perf.EXIT_BUSY)
        self.assertEqual(json.loads(out.read_text())["load"], 5.5)
        self.assertIn("a load sample was above the limit", err)
        self.assertIn("highest 5.50", err)
        self.assertNotIn("ended busy", err)

    def test_stale_worktree_is_removed_and_made_again_once(self):
        cache = self.dir / "cache"
        (cache / "base").mkdir(parents=True)  # The first prepare is the base side.
        (cache / "base" / ".git").write_text("gitdir: stale")

        class StaleLock(FakeRunner):
            reads = 0

            def __call__(self, argv, timeout=None, cwd=None, env=None):
                if argv[:2] == ["git", "read-tree"]:
                    StaleLock.reads += 1
                    if StaleLock.reads == 1:
                        self.calls.append((list(argv), timeout, cwd))
                        return gate.RunResult(128, "fatal: Unable to create index.lock: File exists")
                return super().__call__(argv, timeout, cwd, env)

        runner = StaleLock({"base": [40] * 2, "head": [40] * 2})
        code, *_ = self.go(runner)
        self.assertEqual(code, 0)
        adds = [c[0] for c in runner.calls if c[0][:3] == ["git", "worktree", "add"]]
        self.assertTrue(any(str(cache / "base") in a for a in adds), adds)
        self.assertFalse((cache / "base" / ".git").exists())  # The stale directory was removed.

    def test_two_worktree_failures_are_the_normal_error(self):
        class AlwaysLocked(FakeRunner):
            def __call__(self, argv, timeout=None, cwd=None, env=None):
                if argv[:2] == ["git", "read-tree"]:
                    return gate.RunResult(128, "index.lock")
                return super().__call__(argv, timeout, cwd, env)

        runner = AlwaysLocked({"base": [], "head": []})
        code, _, err, _ = self.go(runner)
        self.assertEqual(code, perf.EXIT_ERROR)
        self.assertIn("read-tree failed", err)
        self.assertIn(f"the perf cache is disposable: remove {self.dir / 'cache'} and run again", err)
        self.assertEqual(runner.order, [])

    def test_busy_wait_reports_the_highest_sample_and_default_pairs_is_5(self):
        load = iter([4.0, 7.5, 3.5])
        with self.assertRaises(perf.BusyError) as caught:
            perf.wait_for_quiet(lambda: next(load, 3.5), lambda s: None, False, 40)
        self.assertEqual(caught.exception.load, 7.5)
        self.assertEqual(perf.PAIRS_DEFAULT, 5)

    def test_remove_refuses_paths_outside_the_cache(self):
        with self.assertRaises(AssertionError):
            perf.remove_cached_worktree(FakeRunner({}), str(self.dir), self.dir / "cache", "../x")

    def test_os_error_in_main_exits_2_with_one_line(self):
        blocker = self.dir / "file"
        blocker.write_text("x")
        stdout, stderr = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
            code = perf.main(["--base", "main", "--head", "WORKTREE", "--out", str(self.dir / "o.json")],
                             runner=FakeRunner({"base": [40], "head": [40]}), root=str(self.dir),
                             cache=str(blocker / "cache"), load_reader=lambda: 1.0, sleeper=lambda s: None)
        self.assertEqual(code, perf.EXIT_ERROR)
        self.assertEqual(len(stderr.getvalue().strip().splitlines()), 1)
        self.assertIn("perf: error:", stderr.getvalue())

    def test_allow_busy_skips_waits_and_end_check(self):
        runner = FakeRunner({"base": [40] * 2, "head": [40] * 2})
        code, _, _, out = self.go(runner, "--allow-busy", load=9.0)
        self.assertEqual(code, 0)
        self.assertEqual(self.sleeps, [])
        data = json.loads(out.read_text())
        self.assertEqual(len(data["attempts"]), 1)
        self.assertTrue(data["attempts"][0]["valid"])

    def test_attempts_listed(self):
        runner = FakeRunner({"base": [40] * 4, "head": [40] * 4})
        _, _, _, out = self.go(runner, load=[1.0, 1.0, 1.0, 1.0, 1.0, 5.0, 1.0])
        data = json.loads(out.read_text())
        for attempt in data["attempts"]:
            self.assertEqual(set(attempt), {"runs", "load_start", "load_samples", "load_end", "valid"})
            self.assertEqual(len(attempt["runs"]), 4)
        self.assertEqual(data["verdict_attempt"], 1)

    def test_runs_from_any_cwd(self):
        script = Path(perf.__file__).resolve()
        done = subprocess.run([sys.executable, str(script), "--help"], cwd=self.dir, capture_output=True, text=True)
        self.assertEqual(done.returncode, 0, done.stderr)

    def both(self, **kwargs):
        """Both sides have the flag; A runs 40 ms base and head, B runs the given timings."""
        return FakeRunner({"base": [40] * 2, "head": [40] * 2}, flag_sides=SIDES, **kwargs)

    def test_workload_b_not_measured_when_base_lacks_flag(self):
        runner = FakeRunner({"base": [40] * 2, "head": [41] * 2}, flag_sides={"head"})
        code, text, _, out = self.go(runner)
        self.assertEqual(code, 0)
        self.assertIn("PERF NOTE: workload b not measured: base does not support --workload", text)
        self.assertEqual(runner.order, ["base", "head"] * 2)  # No B run, and A has no --workload flag.
        runs = [c[0] for c in runner.calls if "--json" in c[0]]
        self.assertTrue(all("--workload" not in argv for argv in runs))
        b = json.loads(out.read_text())["workloads"]["b"]
        self.assertEqual((b["verdict"], b["reason"]), ("not_measured", "base does not support --workload"))

    def test_workload_b_not_measured_does_not_hide_an_a_regression(self):
        code, *_ = self.go(FakeRunner({"base": [100] * 2, "head": [120] * 2}))
        self.assertEqual(code, 1)

    def test_both_workloads_measured_and_pass(self):
        runner = self.both(b_timings={"base": [150] * 2, "head": [152] * 2})
        code, text, _, out = self.go(runner)
        self.assertEqual(code, 0)
        self.assertEqual(runner.order, ["base", "head"] * 2 + ["base:b", "head:b"] * 2)
        data = json.loads(out.read_text())
        self.assertEqual(set(data["workloads"]), {"a", "b"})
        self.assertEqual(data["workloads"]["b"]["verdict"], "pass")
        self.assertEqual(data["workloads"]["b"]["frames"], perf.FRAMES_DEFAULT // 2)
        self.assertEqual(data["verdict"], data["workloads"]["a"]["verdict"])  # Top level is workload A.
        self.assertIn("workload b", text)
        b_runs = [c[0] for c in runner.calls if "--workload" in c[0] and "--json" in c[0]]
        self.assertEqual(b_runs[0][b_runs[0].index("--frames") + 1], "50")

    def test_workload_b_regression_fails_with_a_fine(self):
        runner = self.both(b_timings={"base": [150] * 2, "head": [180] * 2})
        code, text, _, out = self.go(runner)
        self.assertEqual(code, 1)
        self.assertIn("fail (workload b)", text)
        data = json.loads(out.read_text())
        self.assertEqual((data["verdict"], data["workloads"]["b"]["verdict"]), ("pass", "fail"))

    def test_workload_b_warn_exits_zero_and_names_the_workload(self):
        runner = self.both(b_timings={"base": [100] * 2, "head": [107] * 2})
        code, text, _, out = self.go(runner)
        self.assertEqual(code, 0)
        self.assertIn("workload b", text)
        self.assertIn("WARN", text)
        self.assertEqual(json.loads(out.read_text())["workloads"]["b"]["verdict"], "warn")

    def test_busy_during_workload_b_is_exit_3(self):
        runner = FakeRunner({"base": [40] * 6, "head": [40] * 6}, flag_sides=SIDES,
                            b_timings={"base": [150] * 6, "head": [150] * 6})
        # Per attempt: start, 4 A runs, then B run 1 is busy. Three attempts are all discarded.
        load = [1.0] + [1.0, 1.0, 1.0, 1.0, 1.0, 5.0, 1.0, 1.0] * 3
        code, _, err, out = self.go(runner, load=load)
        self.assertEqual(code, perf.EXIT_BUSY)
        self.assertEqual(json.loads(out.read_text())["verdict"], "busy")

    def test_missing_workload_field_reads_as_a(self):
        runner = FakeRunner({"base": [40] * 2, "head": [40] * 2}, workload_field=False)
        self.assertEqual(self.go(runner)[0], 0)
        self.dir = Path(tempfile.mkdtemp(dir=self.dir))
        runner = self.both(b_timings={"base": [150] * 2, "head": [150] * 2}, workload_field=False)
        code, _, err, _ = self.go(runner)  # B asked for, but the JSON says nothing: it is read as A, so refused.
        self.assertEqual(code, perf.EXIT_ERROR)
        self.assertIn("asked for workload b, doombench reports a", err)

    def test_workloads_option_checked(self):
        for bad in ("b", "a,c", "a,a", ""):
            code, _, err, _ = self.go(FakeRunner({"base": [], "head": []}), "--workloads", bad)
            self.assertEqual(code, perf.EXIT_ERROR, bad)
        code, *_ = self.go(self.both(), "--workloads", "a")
        self.assertEqual(code, 0)

    def test_out_never_overwritten(self):
        out = self.dir / "out" / "r.json"
        out.parent.mkdir()
        out.write_text("keep")
        code, *_ = self.go(FakeRunner({"base": [40] * 2, "head": [40] * 2}))
        self.assertEqual(code, 2)
        self.assertEqual(out.read_text(), "keep")


if __name__ == "__main__":
    unittest.main()
