"""Tests for nightly.py and the nightly tracker functions in factory.py. Fakes only: no test calls
the live tracker, runs cargo, or runs a real suite (one test runs `sleep` to prove the timeout).

Each test says what it covers in its first comment line.
"""
import contextlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).parent))
import factory  # noqa: E402
import nightly  # noqa: E402

CARGO_OUTPUT = """running 5 tests
test txn::a_ok ... ok
test bpm::swap_race ... FAILED
test lsm::other ... FAILED
test lsm::other ... FAILED
test long::one ... ignored

failures:
    bpm::swap_race
test result: FAILED. 3 passed; 2 failed
"""


class FakeTracker:
    """Stands in for factory.request; records every call and serves a label list."""

    def __init__(self, labels=None):
        self.calls = []
        self.labels = labels if labels is not None else [
            {"name": "status/triage", "id": 2}, {"name": "source/nightly", "id": 1}]

    def __call__(self, method, url, payload=None):
        self.calls.append((method, url.replace(factory.API, ""), payload))
        if method == "GET" and url.endswith("/labels"):
            return self.labels
        if method == "POST" and url.endswith("/labels"):
            return {"id": 9, "name": payload["name"]}
        if method == "POST" and url.endswith("/issues"):
            return {"number": 100}
        return {}

    def writes(self):
        return [c for c in self.calls if c[0] != "GET"]


def nightly_task(number, key, state="open"):
    return {"number": number, "title": "[nightly] " + key, "state": state, "labels": []}


def write_night(root, date, suite, results):
    directory = Path(root) / date
    directory.mkdir(parents=True, exist_ok=True)
    (directory / f"{suite}.json").write_text(json.dumps(results))


def res(key, status):
    return {"key": key, "status": status}


class ParsingTest(unittest.TestCase):
    def test_failed_test_names(self):
        # Covers: key parsing from sample cargo output. Only `... FAILED` lines count, duplicates collapse,
        # and ok/ignored lines and the `failures:` list are not read as failures.
        self.assertEqual(nightly.parse_failed_tests(CARGO_OUTPUT), ["bpm::swap_race", "lsm::other"])
        self.assertEqual(nightly.parse_failed_tests("test result: ok"), [])

    def test_cargo_suite_keys(self):
        # Covers: a red cargo suite yields one `suite::test` result per failed test; exit 0 yields the suite key;
        # a non-zero exit with nothing parsable (a compile error) yields the suite key as red.
        with mock.patch.object(nightly, "run_command", return_value=(101, CARGO_OUTPUT, 5.0, False)):
            keys = [r["key"] for r in nightly.run_cargo_suite("soak-it", ["x"], 10)]
        self.assertEqual(keys, ["soak-it::bpm::swap_race", "soak-it::lsm::other"])
        with mock.patch.object(nightly, "run_command", return_value=(0, "ok", 1.0, False)):
            self.assertEqual([(r["key"], r["status"]) for r in nightly.run_cargo_suite("soak-it", ["x"], 10)],
                             [("soak-it", "green")])
        with mock.patch.object(nightly, "run_command", return_value=(101, "error[E0432]", 1.0, False)):
            only = nightly.run_cargo_suite("soak-it", ["x"], 10)
        self.assertEqual([(r["key"], r["status"]) for r in only], [("soak-it", "red")])

    def test_evidence_tail_and_seeds(self):
        # Covers: evidence is the last 60 lines of output, with lines mentioning a seed lifted to the top.
        output = "seed=77 first\n" + "\n".join(f"line {i}" for i in range(100))
        evidence = nightly.evidence_of(output)
        self.assertIn("seed=77 first", evidence)
        self.assertIn("line 99", evidence)
        self.assertNotIn("line 10\n", evidence)
        self.assertLessEqual(evidence.count("\n"), nightly.EVIDENCE_LINES + 4)


class RunTest(unittest.TestCase):
    def test_teeth_exit_codes(self):
        # Covers: teeth exit mapping. 0 is green; 1, 2, 3 are red and the evidence names the meaning.
        outcomes = {"Q-1": 0, "Q-2": 1, "Q-3": 2, "Q-4": 3}
        fake = lambda cmd, timeout: (outcomes[cmd[1]], "out", 1.0, False)  # noqa: E731
        with mock.patch.object(nightly, "run_command", side_effect=fake):
            results = {r["key"]: r for r in nightly.run_teeth(list(outcomes))}
        self.assertEqual(results["teeth:Q-1"]["status"], "green")
        for key, word in (("teeth:Q-2", "NOT caught"), ("teeth:Q-3", "setup error"), ("teeth:Q-4", "HANG")):
            self.assertEqual(results[key]["status"], "red")
            self.assertIn(word, results[key]["evidence"])

    def test_guards_rows(self):
        # Covers: one teeth result per row of the real guards.tsv (read only).
        ids = nightly.read_guards(nightly.ROOT / "teeth" / "guards.tsv")
        self.assertIn("Q-46", ids)
        self.assertEqual(len(ids), len(set(ids)))

    def test_one_suite_failing_does_not_stop_others(self):
        # Covers: a suite that raises leaves the later suites running and shows up as a red result.
        def fake(suite, repeats):
            if suite == "elle":
                raise RuntimeError("boom")
            return [nightly.result(suite, "green", 1, ["x"])]
        with mock.patch.object(nightly, "run_suite", side_effect=fake):
            by_suite = nightly.run_suites(["elle", "soak-it", "teeth"], 3)
        self.assertEqual(list(by_suite), ["elle", "soak-it", "teeth"])
        self.assertEqual(by_suite["elle"][0]["status"], "red")
        self.assertIn("boom", by_suite["elle"][0]["evidence"])
        self.assertEqual(by_suite["teeth"][0]["status"], "green")

    def test_timeout_kills_and_marks_red(self):
        # Covers: a real `sleep 30` with a 1 s limit is killed and reported as timed out; a timed-out run is red.
        with mock.patch.object(nightly, "CHECKOUT_DIR", Path(tempfile.gettempdir())):
            _, _, seconds, timed_out = nightly.run_command(["sleep", "30"], 1)
        self.assertTrue(timed_out)
        self.assertLess(seconds, 10)
        with mock.patch.object(nightly, "run_command", return_value=(-9, "partial", 1.0, True)):
            results = nightly.run_elle(2)
        self.assertEqual([r["status"] for r in results], ["red", "red"])
        self.assertIn("TIMEOUT", results[0]["evidence"])

    def test_elle_repeats(self):
        # Covers: N repeats give N results keyed elle#1..N; a non-zero exit fails only that repeat.
        codes = iter([0, 1, 0])
        with mock.patch.object(nightly, "run_command", side_effect=lambda c, t: (next(codes), "o", 1.0, False)):
            results = nightly.run_elle(3)
        self.assertEqual([(r["key"], r["status"]) for r in results],
                         [("elle#1", "green"), ("elle#2", "red"), ("elle#3", "green")])

    def test_result_file_shape(self):
        # Covers: <date>/<suite>.json holds key, status, seconds, command, evidence per result, plus summary.json.
        by_suite = {"elle": [nightly.result("elle#1", "red", 2.345, ["scripts/elle_check.sh"], "bad"),
                             nightly.result("elle#2", "green", 1, ["scripts/elle_check.sh"])]}
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp) / "2026-12-06"
            summary = nightly.write_results(directory, "2026-12-06", by_suite, "a" * 40)
            stored = json.loads((directory / "elle.json").read_text())
            self.assertEqual(set(stored[0]), {"key", "status", "seconds", "command", "evidence"})
            self.assertEqual(stored[0]["seconds"], 2.3)
            self.assertEqual(stored[1]["evidence"], "")
            self.assertEqual(json.loads((directory / "summary.json").read_text()), summary)
            self.assertEqual(summary["red_keys"], ["elle#1"])

    def test_setup_errors_exit_2(self):
        # Covers: an unknown suite or a bad date is a setup error (exit 2) and runs nothing.
        with mock.patch.object(nightly, "run_suites") as runner, contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(nightly.main(["--suites", "nope"]), 2)
            self.assertEqual(nightly.main(["--date", "yesterday"]), 2)
        runner.assert_not_called()

    def test_no_tracker_makes_no_calls(self):
        # Covers: --no-tracker never reaches factory.request; without it the tracker is used, and the task body
        # carries the job's --date, not the wall clock. Output is captured so the test is silent.
        fake = FakeTracker()
        by_suite = {"elle": [nightly.result("elle#1", "red", 1, ["x"], "bad")]}
        with tempfile.TemporaryDirectory() as tmp, \
                mock.patch.object(nightly, "RESULTS_DIR", Path(tmp)), \
                mock.patch.object(nightly, "CHECKOUT_DIR", Path(tmp)), \
                mock.patch.object(nightly, "prepare_checkout", return_value="b" * 40), \
                mock.patch.object(nightly, "run_suites", return_value=by_suite), \
                mock.patch.object(factory, "request", fake), \
                contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(nightly.main(["--suites", "elle", "--no-tracker", "--date", "2020-01-02"]), 0)
            self.assertEqual(fake.calls, [])
            self.assertEqual(nightly.main(["--suites", "elle", "--date", "2020-01-02"]), 0)
            created = [c for c in fake.writes() if c[1] == "/issues"]
            self.assertIn("2020-01-02", created[0][2]["body"])
            summary = json.loads((Path(tmp) / "2020-01-02" / "summary.json").read_text())
            self.assertEqual(summary["commit"], "b" * 40)

    def test_prepare_checkout_create_path(self):
        # Covers: with no checkout directory, the job adds a detached worktree of main in the main repo and
        # returns the sha it reads back.
        calls = []

        def fake(arguments):
            calls.append(arguments)
            return (0, "c" * 40 + "\n") if "rev-parse" in arguments else (0, "")
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(nightly, "run_git", side_effect=fake):
            checkout = Path(tmp) / "cache" / "checkout"
            self.assertEqual(nightly.prepare_checkout("/repo", checkout), "c" * 40)
        self.assertEqual(calls[0], ["-C", "/repo", "worktree", "add", "--detach", str(checkout), "main"])

    def test_prepare_checkout_refresh_path(self):
        # Covers: with an existing checkout, the job resets, cleans, then checks out main detached, in that order.
        calls = []

        def fake(arguments):
            calls.append(arguments[2:])
            return (0, "d" * 40) if "rev-parse" in arguments else (0, "")
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(nightly, "run_git", side_effect=fake):
            nightly.prepare_checkout("/repo", tmp)
        self.assertEqual(calls[:3], [["reset", "--hard"], ["clean", "-fd"], ["checkout", "--detach", "main"]])

    def test_prepare_checkout_failure_exits_2(self):
        # Covers: a failing git step raises SetupError, and main turns it into exit 2 without running any suite.
        with tempfile.TemporaryDirectory() as tmp, \
                mock.patch.object(nightly, "run_git", return_value=(128, "fatal: no main")):
            with self.assertRaises(nightly.SetupError):
                nightly.prepare_checkout("/repo", tmp)
            with mock.patch.object(nightly, "run_suites") as runner, \
                    mock.patch.object(nightly, "CHECKOUT_DIR", Path(tmp)), \
                    contextlib.redirect_stderr(io.StringIO()):
                self.assertEqual(nightly.main(["--suites", "elle", "--checkout", tmp]), 2)
            runner.assert_not_called()

    def test_suites_get_checkout_cwd_and_target_env(self):
        # Covers: run_command starts the process with cwd = the job's checkout and CARGO_TARGET_DIR and
        # CARGO_BUILD_JOBS set; it never uses the repository root.
        with tempfile.TemporaryDirectory() as tmp, \
                mock.patch.object(nightly, "CHECKOUT_DIR", Path(tmp)), \
                mock.patch.object(nightly, "TARGET_DIR", Path(tmp) / "target"):
            code, output, _, _ = nightly.run_command(["sh", "-c", "pwd; echo $CARGO_TARGET_DIR $CARGO_BUILD_JOBS"], 20)
            self.assertEqual(code, 0)
            lines = output.split("\n")
            self.assertEqual(Path(lines[0]).resolve(), Path(tmp).resolve())
            self.assertEqual(lines[1], f"{tmp}/target 2")


class TrackerTest(unittest.TestCase):
    def test_open_on_first_red(self):
        # Covers: a first red opens `[nightly] <key>` with labels source/nightly + status/triage, evidence and date in
        # the body, and never the ready label.
        fake, tasks = FakeTracker(), []
        with mock.patch.object(factory, "request", fake):
            self.assertEqual(factory.open_or_update_issue("elle#1", "anomaly G2", tasks, date="2026-12-06"), "opened")
        method, url, payload = fake.writes()[0]
        self.assertEqual((method, url, payload["title"]), ("POST", "/issues", "[nightly] elle#1"))
        self.assertEqual(payload["labels"], [1, 2])
        self.assertIn("anomaly G2", payload["body"])
        self.assertIn("2026-12-06", payload["body"])

    def test_missing_source_label_is_created(self):
        # Covers: when source/nightly is missing it is created through the API; no other label is created.
        fake = FakeTracker(labels=[{"name": "status/triage", "id": 2}])
        with mock.patch.object(factory, "request", fake):
            factory.open_or_update_issue("k", "e", [])
        created = [c for c in fake.writes() if c[1] == "/labels"]
        self.assertEqual([c[2]["name"] for c in created], ["source/nightly"])

    def test_second_red_comments_without_duplicate(self):
        # Covers: a second red with the same key adds a comment to the open task and opens nothing new.
        fake, tasks = FakeTracker(), []
        with mock.patch.object(factory, "request", fake):
            factory.open_or_update_issue("elle#1", "first", tasks)
            fake.calls.clear()
            self.assertEqual(factory.open_or_update_issue("elle#1", "second", tasks), "commented")
        self.assertEqual([(c[0], c[1]) for c in fake.writes()], [("POST", "/issues/100/comments")])
        self.assertIn("second", fake.writes()[0][2]["body"])

    def test_no_close_before_k_greens(self):
        # Covers: with fewer than K green nights, or a red among the latest K, nothing is added and the task stays open.
        tasks = [nightly_task(7, "elle#1")]
        fake = FakeTracker()
        with mock.patch.object(factory, "request", fake):
            self.assertEqual(factory.close_if_green("elle#1", ["green", "green"], tasks, streak=3), "kept")
            self.assertEqual(factory.close_if_green("elle#1", ["green", "red", "green"], tasks, streak=3), "kept")
        self.assertEqual(fake.calls, [])

    def test_close_at_k_greens(self):
        # Covers: K consecutive greens close the task, after a comment that says why (Q-51, 1 run in 6).
        tasks = [nightly_task(7, "elle#1")]
        fake = FakeTracker()
        with mock.patch.object(factory, "request", fake):
            self.assertEqual(factory.close_if_green("elle#1", ["green"] * 3 + ["red"], tasks, streak=3), "closed")
        self.assertIn("Q-51", fake.writes()[0][2]["body"])
        self.assertEqual(fake.writes()[1], ("PATCH", "/issues/7", {"state": "closed"}))

    def test_red_night_resets_streak(self):
        # Covers: the streak is counted from stored nights; a red night among the latest K blocks the close, and
        # the task closes only once three greens stand in a row after it.
        with tempfile.TemporaryDirectory() as tmp:
            for date, status in (("2026-12-01", "green"), ("2026-12-02", "red"),
                                 ("2026-12-03", "green"), ("2026-12-04", "green")):
                write_night(tmp, date, "elle", [res("elle#1", status)])
            self.assertEqual(nightly.key_history(tmp, "elle#1"), ["green", "green", "red", "green"])
            tasks = [nightly_task(7, "elle#1")]
            fake = FakeTracker()
            with mock.patch.object(factory, "request", fake):
                self.assertEqual(factory.close_if_green("elle#1", nightly.key_history(tmp, "elle#1"), tasks), "kept")
                write_night(tmp, "2026-12-05", "elle", [res("elle#1", "green")])
                self.assertEqual(factory.close_if_green("elle#1", nightly.key_history(tmp, "elle#1"), tasks), "closed")

    def test_rerun_cannot_turn_red_night_green(self):
        # Covers: red night 1 opens the task, nights 2 and 3 are green, night 4 is red, then night 4 is rerun and is
        # green. The task must stay open: the stored night 4 stays red, so the last three nights are not all green.
        # Per-test keys (absent when passed) and plain keys are both checked, through write_results and sync_tracker.
        red = nightly.result("elle#1", "red", 1, ["x"], "bad")
        green = nightly.result("elle#1", "green", 1, ["x"])
        red_test = nightly.result("soak-it::t", "red", 1, ["x"], "bad")
        green_suite = nightly.result("soak-it", "green", 1, ["x"])
        tasks = [nightly_task(7, "elle#1"), nightly_task(8, "soak-it::t")]
        fake = FakeTracker()
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(factory, "request", fake):
            root = Path(tmp)
            nights = (("2026-12-01", [red], [red_test]), ("2026-12-02", [green], [green_suite]),
                      ("2026-12-03", [green], [green_suite]), ("2026-12-04", [red], [red_test]),
                      ("2026-12-04", [green], [green_suite]))  # The last row is the rerun.
            for date, elle, soak in nights:
                by_suite = {"elle": elle, "soak-it": soak}
                nightly.write_results(root / date, date, by_suite, "a" * 40)
                actions = nightly.sync_tracker(by_suite, root, tasks, 3, date)
            self.assertEqual(nightly.key_history(root, "elle#1"), ["red", "green", "green", "red"])
            self.assertEqual(nightly.key_history(root, "soak-it::t"), ["red", "green", "green", "red"])
            self.assertEqual(actions, [("elle#1", "kept"), ("soak-it::t", "kept")])
            self.assertEqual([t["state"] for t in tasks], ["open", "open"])

    def test_per_test_key_absent_counts_green(self):
        # Covers: a per-test key is absent on a night it passed, so it is green when the suite did not fail as a
        # whole; a suite-level red (compile error) makes the night red-or-unknown. A plain key absent is unknown.
        with tempfile.TemporaryDirectory() as tmp:
            write_night(tmp, "2026-12-01", "soak-it", [res("soak-it::t", "red")])
            write_night(tmp, "2026-12-02", "soak-it", [res("soak-it", "green")])
            write_night(tmp, "2026-12-03", "soak-it", [res("soak-it", "red")])
            self.assertEqual(nightly.key_history(tmp, "soak-it::t"), ["unknown", "green", "red"])
            write_night(tmp, "2026-12-04", "elle", [res("elle#1", "green")])
            self.assertEqual(nightly.key_history(tmp, "elle#2")[0], "unknown")

    def test_tasks_without_prefix_never_touched(self):
        # Covers: a task whose title lacks `[nightly] `, or only contains the key, is never commented on or closed,
        # in sync_tracker as well as in the two functions; a closed task is not reused.
        tasks = [{"number": 1, "title": "elle#1 is flaky", "state": "open", "labels": []},
                 {"number": 2, "title": "nightly elle#1", "state": "open", "labels": []},
                 nightly_task(3, "elle#1", state="closed")]
        fake = FakeTracker()
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(factory, "request", fake):
            for night in ("2026-12-01", "2026-12-02", "2026-12-03"):
                write_night(tmp, night, "elle", [res("elle#1", "green")])
            by_suite = {"elle": [nightly.result("elle#1", "green", 1, ["x"])]}
            self.assertEqual(nightly.sync_tracker(by_suite, Path(tmp), tasks, 3, "2026-12-06"), [])
            self.assertEqual(factory.close_if_green("elle#1", ["green"] * 3, tasks), "kept")
        self.assertEqual(fake.writes(), [])

    def test_sync_opens_and_closes(self):
        # Covers: one sync run opens a task for a red key and closes a different open task that has 3 green nights.
        tasks = [nightly_task(5, "teeth:Q-46")]
        by_suite = {"teeth": [nightly.result("teeth:Q-46", "green", 1, ["x"])],
                    "elle": [nightly.result("elle#1", "red", 1, ["x"], "bad")]}
        fake = FakeTracker()
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(factory, "request", fake):
            for night in ("2026-12-01", "2026-12-02", "2026-12-03"):
                write_night(tmp, night, "teeth", [res("teeth:Q-46", "green")])
            actions = nightly.sync_tracker(by_suite, Path(tmp), tasks, 3, "2026-12-06")
        self.assertEqual(actions, [("elle#1", "opened"), ("teeth:Q-46", "closed")])


if __name__ == "__main__":
    unittest.main()
