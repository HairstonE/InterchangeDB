# Tests for review.py. Droid is a fake; git runs for real in a temporary repository.
#
# test_pass / test_block_*      verdict handling: pass, block, and a blocker finding under a pass verdict.
# test_note_*, test_notes_*  notes never block; a block needs a blocker or major; notes print under their own heading.
# test_block_with_only_notes  invalid answer, one retry.
# test_fenced_json              a code fence around the answer is tolerated.
# test_retry_*                  one bad answer then a good one passes; two failures give "review unavailable".
# test_timeout_*                a timeout counts as a failed attempt.
# test_tracker_unreachable      the prompt says "task text unavailable" and the review still runs.
# test_model_*                  the default model and the IDB_REVIEW_MODEL override.
# test_command_line             the exact droid argv: read-only tools, working directory, timeout.
# test_wrapper_file             the saved wrapper has the fields that cost.py reads.
# test_prompt_blind             the prompt holds the task, the diff, and the fixed text.
import contextlib
import io
import json
import subprocess
import sys
import tempfile
import unittest
from unittest import mock
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import gate  # noqa: E402
import review  # noqa: E402


def droid_output(answer, credits=1000, is_error=False):
    text = answer if isinstance(answer, str) else json.dumps(answer)
    return json.dumps({"type": "result", "subtype": "success", "is_error": is_error, "duration_ms": 5,
                       "num_turns": 1, "result": text, "session_id": "s",
                       "usage": {"input_tokens": 4, "output_tokens": 4, "cache_read_input_tokens": 0,
                                 "cache_creation_input_tokens": 9, "factory_credits": credits}})


def good(verdict="pass", findings=()):
    return {"verdict": verdict, "findings": list(findings)}


def finding(severity="minor"):
    return {"severity": severity, "file": "a.py", "line": 3, "summary": "s", "failure_scenario": "x"}


class DroidFake:
    """Real git; each droid call takes the next scripted RunResult and records argv and the prompt."""

    def __init__(self, *outputs):
        self.outputs = list(outputs)
        self.calls = []
        self.prompts = []

    def __call__(self, argv, timeout=None, cwd=None, env=None):
        if argv[0] == "git":
            return gate.default_runner(argv, timeout=timeout, cwd=cwd, env=env)
        self.calls.append((list(argv), timeout, cwd))
        self.prompts.append(Path(argv[argv.index("-f") + 1]).read_text())
        item = self.outputs.pop(0)
        return item if isinstance(item, gate.RunResult) else gate.RunResult(0, item)


class ReviewTest(unittest.TestCase):
    backend = "droid"

    def setUp(self):
        patch = mock.patch.object(review, "REVIEW_BACKEND", self.backend)
        patch.start()
        self.addCleanup(patch.stop)
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = tmp.name
        for argv in (["init", "-q", "-b", "work"], ["config", "user.email", "t@e.com"],
                     ["config", "user.name", "t"], ["config", "commit.gpgsign", "false"]):
            subprocess.run(["git", *argv], cwd=self.root, check=True)
        Path(self.root, "a.py").write_text("print(1)\n")
        subprocess.run(["git", "add", "a.py"], cwd=self.root, check=True)
        self.work = self.root  # The snapshot path only has to exist for these tests.

    def run_review(self, *outputs, get=None, env=None):
        fake = DroidFake(*outputs)
        outcome = review.review_change(fake, self.root, 7, self.work,
                                       get=get or (lambda task: {"title": "T", "body": "Done when X"}),
                                       env=env if env is not None else {})
        return outcome, fake

    def droid_files(self):
        folder = Path(self.root, "results/droid")
        return sorted(p.name for p in folder.glob("*.json")) if folder.is_dir() else []

    def test_pass(self):
        outcome, fake = self.run_review(droid_output(good(findings=[finding("minor")]), credits=77))
        self.assertEqual(outcome["status"], "pass")
        self.assertEqual(outcome["detail"]["verdict"], "pass")
        self.assertEqual(outcome["detail"]["factory_credits"], 77)
        self.assertEqual(len(fake.calls), 1)

    def test_block_verdict(self):
        outcome, _ = self.run_review(droid_output(good("block", [finding("major")])))
        self.assertEqual(outcome["status"], "fail")
        self.assertIn("[major] a.py:3", outcome["output_tail"])
        self.assertIn("scenario: x", outcome["output_tail"])

    def test_block_blocker_with_pass_verdict(self):
        outcome, _ = self.run_review(droid_output(good("pass", [finding("blocker")])))
        self.assertEqual(outcome["status"], "fail")

    def test_note_does_not_block(self):
        outcome, _ = self.run_review(droid_output(good("pass", [finding("note")])))
        self.assertEqual(outcome["status"], "pass")
        self.assertEqual(outcome["detail"]["findings"][0]["severity"], "note")

    def test_block_with_note_and_blocker_ignores_note_in_tail(self):
        outcome, _ = self.run_review(droid_output(good("block", [finding("note"), finding("blocker")])))
        self.assertEqual(outcome["status"], "fail")
        self.assertIn("[blocker]", outcome["output_tail"])
        self.assertNotIn("[note]", outcome["output_tail"])

    def test_block_with_only_notes_is_invalid_then_retried(self):
        bad = droid_output(good("block", [finding("note"), finding("minor")]))
        outcome, fake = self.run_review(bad, droid_output(good()))
        self.assertEqual((outcome["status"], len(fake.calls)), ("pass", 2))
        outcome, fake = self.run_review(bad, bad)
        self.assertEqual((outcome["status"], outcome["output_tail"]), ("fail", "review unavailable"))

    def test_notes_heading(self):
        text = review.format_notes([finding("note"), finding("major")])
        self.assertTrue(text.startswith("notes (outside the change, not blocking):\n- [note] a.py:3"))
        self.assertNotIn("[major]", text)
        self.assertEqual(review.format_notes([finding("major")]), "")

    def test_gate_summary_prints_notes(self):
        result = gate.GateResult(gate.PASS, 1.0, "droid", "", {"findings": [finding("note")]})
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            gate.print_summary([("review", result)], "code")
        self.assertIn("notes (outside the change, not blocking):", out.getvalue())

    def test_fenced_json(self):
        fenced = "Here is my answer:\n```json\n" + json.dumps(good()) + "\n```\n"
        outcome, _ = self.run_review(droid_output(fenced))
        self.assertEqual(outcome["status"], "pass")

    def test_retry_after_unparsable(self):
        outcome, fake = self.run_review(droid_output("I think it is fine."), droid_output(good()))
        self.assertEqual(outcome["status"], "pass")
        self.assertEqual(len(fake.calls), 2)
        # Both attempts cost credits, so both are saved; the second is the one to stage.
        self.assertEqual(len(self.droid_files()), 2)
        self.assertTrue(outcome["droid_file"].endswith("-task7-review-2.json"))

    def test_retry_after_droid_error(self):
        outcome, fake = self.run_review(gate.RunResult(1, "boom"), droid_output(good()))
        self.assertEqual((outcome["status"], len(fake.calls)), ("pass", 2))

    def test_retry_after_is_error(self):
        outcome, fake = self.run_review(droid_output("x", is_error=True), droid_output(good()))
        self.assertEqual((outcome["status"], len(fake.calls)), ("pass", 2))

    def test_two_failures_are_unavailable(self):
        outcome, fake = self.run_review(droid_output("nope"), droid_output("still nope"))
        self.assertEqual(outcome["status"], "fail")
        self.assertEqual(outcome["output_tail"], "review unavailable")
        self.assertIsNone(outcome["detail"])
        self.assertEqual(len(fake.calls), 2)

    def test_timeout_twice_is_unavailable(self):
        timeout = gate.RunResult(-1, "", timed_out=True)
        outcome, fake = self.run_review(timeout, timeout)
        self.assertEqual((outcome["status"], outcome["output_tail"]), ("fail", "review unavailable"))
        self.assertEqual([c[1] for c in fake.calls], [900, 900])
        self.assertEqual(self.droid_files(), [])  # No result object, nothing to save.

    def test_timeout_then_good(self):
        outcome, _ = self.run_review(gate.RunResult(-1, "", timed_out=True), droid_output(good()))
        self.assertEqual(outcome["status"], "pass")

    def test_tracker_unreachable(self):
        def down(task):
            raise OSError("forge down")

        outcome, fake = self.run_review(droid_output(good()), get=down)
        self.assertEqual(outcome["status"], "pass")
        self.assertIn("task text unavailable", fake.prompts[0])

    def test_model_default_and_override(self):
        _, fake = self.run_review(droid_output(good()))
        argv = fake.calls[0][0]
        self.assertEqual(argv[argv.index("-m") + 1], "gpt-6.2-sol")
        outcome, fake = self.run_review(droid_output(good()), env={"IDB_REVIEW_MODEL": "other-model"})
        argv = fake.calls[0][0]
        self.assertEqual(argv[argv.index("-m") + 1], "other-model")
        self.assertEqual(outcome["detail"]["model"], "other-model")

    def test_command_line(self):
        _, fake = self.run_review(droid_output(good()))
        argv, timeout, cwd = fake.calls[0]
        self.assertEqual(argv[:4], ["droid", "exec", "-o", "json"])
        self.assertEqual(argv[argv.index("--only-tools") + 1], "Read,Grep,Glob,LS")
        self.assertEqual(argv[argv.index("--cwd") + 1], self.work)
        self.assertNotIn("--auto", argv)
        self.assertNotIn("--skip-permissions-unsafe", argv)
        self.assertEqual((timeout, cwd), (900, self.work))

    def test_wrapper_file(self):
        outcome, _ = self.run_review(droid_output(good(), credits=5))
        wrapper = json.loads(Path(self.root, outcome["droid_file"]).read_text())
        self.assertEqual(set(wrapper), {"started_at", "finished_at", "model", "task", "kind", "droid"})
        self.assertEqual((wrapper["kind"], wrapper["task"], wrapper["model"]), ("review", 7, "gpt-6.2-sol"))
        self.assertEqual(wrapper["droid"]["usage"]["factory_credits"], 5)
        self.assertRegex(outcome["droid_file"], r"^results/droid/\d{8}T\d{6}Z-task7-review\.json$")

    def test_prompt_blind(self):
        _, fake = self.run_review(droid_output(good()))
        prompt = fake.prompts[0]
        self.assertIn("Done when X", prompt)
        self.assertIn("+print(1)", prompt)  # The staged diff.
        self.assertIn("weakened", prompt)  # The fixed instruction text.

    def test_diff_cut(self):
        text = review.build_prompt("t", "x" * (review.DIFF_BYTES_MAX + 10))
        self.assertIn("diff cut here", text)

    def test_parse_rejects_bad_answers(self):
        for bad in ("no json", '{"verdict": "maybe", "findings": []}', '{"verdict": "pass"}',
                    '{"verdict": "pass", "findings": [{"severity": "huge"}]}'):
            with self.assertRaises(ValueError):
                review.parse_answer(bad)

    def test_parse_droid_tolerates_noise(self):
        line = droid_output(good())
        self.assertEqual(review.parse_droid("warning: x\n" + line + "\n")["type"], "result")
        with self.assertRaises(ValueError):
            review.parse_droid("garbage")


def claude_output(answer, is_error=False, cost=0.25):
    text = answer if isinstance(answer, str) else json.dumps(answer)
    return json.dumps({"type": "result", "subtype": "success", "is_error": is_error, "result": text,
                       "total_cost_usd": cost, "duration_ms": 5, "num_turns": 2, "session_id": "s",
                       "usage": {"input_tokens": 4, "output_tokens": 363, "cache_read_input_tokens": 8372,
                                 "cache_creation_input_tokens": 1842}})


class ClaudeFake:
    """Real git; each claude call takes the next scripted RunResult and records argv, cwd and stdin."""

    def __init__(self, *outputs):
        self.outputs = list(outputs)
        self.calls = []

    def __call__(self, argv, timeout=None, cwd=None, env=None, stdin=None):
        if argv[0] == "git":
            return gate.default_runner(argv, timeout=timeout, cwd=cwd, env=env)
        self.calls.append({"argv": list(argv), "timeout": timeout, "cwd": cwd, "stdin": stdin})
        item = self.outputs.pop(0)
        return item if isinstance(item, gate.RunResult) else gate.RunResult(0, item)


class ClaudeReviewTest(unittest.TestCase):
    """Same repository setup as ReviewTest (reused, not inherited, so its tests do not run twice)."""
    backend = "claude"
    setUp = ReviewTest.setUp

    def run_review(self, *outputs, get=None, env=None):
        fake = ClaudeFake(*outputs)
        outcome = review.review_change(fake, self.root, 7, self.work,
                                       get=get or (lambda task: {"title": "T", "body": "Done when X"}),
                                       env=env if env is not None else {})
        return outcome, fake

    def test_command_line(self):
        _, fake = self.run_review(claude_output(good()))
        call = fake.calls[0]
        self.assertEqual(call["argv"], [
            "claude", "-p", "--model", "claude-opus-5-5", "--output-format", "json", "--safe-mode",
            "--tools", "Read,Grep,Glob", "--allowedTools", "Read,Grep,Glob",
            "--permission-mode", "dontAsk", "--no-session-persistence"])
        self.assertEqual((call["timeout"], call["cwd"]), (900, self.work))
        self.assertIn("Done when X", call["stdin"])
        self.assertIn("+print(1)", call["stdin"])
        self.assertIn("weakened", call["stdin"])
        for banned in ("--dangerously-skip-permissions", "Bash", "Edit", "Write"):
            self.assertFalse(any(banned in a for a in call["argv"]), banned)

    def test_pass_record(self):
        outcome, _ = self.run_review(claude_output(good(findings=[finding("minor")]), cost=0.5))
        self.assertEqual(outcome["status"], "pass")
        detail = outcome["detail"]
        self.assertEqual((detail["model"], detail["backend"], detail["second_review_owed"]),
                         ("claude-opus-5-5", "claude", True))
        self.assertEqual((detail["usd"], detail["input_tokens"], detail["output_tokens"]), (0.5, 4, 363))
        self.assertNotIn("factory_credits", detail)

    def test_block(self):
        outcome, _ = self.run_review(claude_output(good("block", [finding("blocker")])))
        self.assertEqual(outcome["status"], "fail")
        self.assertIn("[blocker] a.py:3", outcome["output_tail"])
        self.assertTrue(outcome["detail"]["second_review_owed"])

    def assert_unavailable(self, first, second):
        outcome, fake = self.run_review(first, second)
        self.assertEqual((outcome["status"], outcome["output_tail"]), ("fail", "review unavailable"))
        self.assertEqual(len(fake.calls), 2)

    def test_each_failure_is_unavailable(self):
        bad_block = claude_output(good("block", [finding("note")]))
        for bad in (gate.RunResult(1, "login required"), gate.RunResult(-1, "", timed_out=True),
                    "not json at all", claude_output("I think it is fine."), claude_output("x", is_error=True),
                    bad_block, json.dumps({"type": "other", "result": "{}"})):
            with self.subTest(bad=str(bad)[:40]):
                self.assert_unavailable(bad, bad)

    def test_wrapper_file_and_cost(self):
        import cost
        outcome, _ = self.run_review(claude_output(good()))
        wrapper = json.loads(Path(self.root, outcome["droid_file"]).read_text())
        self.assertEqual((wrapper["backend"], wrapper["second_review_owed"], wrapper["model"]),
                         ("claude", True, "claude-opus-5-5"))
        runs, skipped = cost.droid_runs(str(Path(self.root, "results/droid")), 7)
        self.assertEqual((len(runs), skipped), (1, 0))
        self.assertEqual(runs[0]["tokens"]["output"], 363)

    def test_env_model_ignored(self):
        _, fake = self.run_review(claude_output(good()), env={"IDB_REVIEW_MODEL": "other-model"})
        self.assertNotIn("other-model", fake.calls[0]["argv"])

    def test_summary_line_before_the_table(self):
        detail = {"second_review_owed": True, "findings": []}
        results = [("review", gate.GateResult(gate.PASS, 1.0, "c", "", detail))]
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            gate.print_summary(results, "code")
        lines = out.getvalue().splitlines()
        self.assertEqual(lines[0], "REVIEW STAND-IN: Claude Opus reviewed this change; "
                                   "a Droid review is owed after the quota reset")
        self.assertEqual(lines[1], "tier: code")

    def test_no_line_for_droid_review(self):
        results = [("review", gate.GateResult(gate.PASS, 1.0, "c", "", {"findings": []}))]
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            gate.print_summary(results, "code")
        self.assertNotIn("STAND-IN", out.getvalue())

    def test_real_runner_passes_stdin(self):
        done = gate.default_runner(["cat"], timeout=10, stdin="x" * 300_000)
        self.assertEqual(len(done.output), 300_000)


if __name__ == "__main__":
    unittest.main()
