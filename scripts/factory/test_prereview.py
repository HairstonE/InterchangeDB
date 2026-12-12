# Tests for prereview.py. Droid is a fake; git runs for real in temporary repositories.
#
# test_pass / test_block        exit 0 and 1, the final line, the findings printed as the gate prints them.
# test_reviewer_unavailable     two bad droid runs give exit 2, not a block.
# test_merge_conflict           exit 2, conflicting paths printed, nothing left behind.
# test_missing_branch / test_no_changes   refused with exit 2 before any worktree or droid call.
# test_stale_worktree_removed   a leftover directory from a crashed run is replaced.
# test_wrapper_copied           the droid wrapper reaches the main checkout's results/droid/.
# test_worktree_removed_*       the temporary worktree is gone after pass, block, and error; --keep keeps it.
# test_patch_*                  a teeth patch that does not apply is exit 2 with no review call.
import contextlib
import io
import os
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import prereview  # noqa: E402
from test_gate import DROID_BLOCK, DROID_PASS, FakeRunner, make_repo, patched_review, sh  # noqa: E402
from test_gate import PATCH, gate  # noqa: E402


def commit_on_branch(root, branch, path, text):
    sh(root, "git", "checkout", "-q", "-b", branch)
    Path(root, path).parent.mkdir(parents=True, exist_ok=True)
    Path(root, path).write_text(text)
    sh(root, "git", "add", "-A")
    sh(root, "git", "commit", "-qm", "work")
    sh(root, "git", "checkout", "-q", "main")


class PrereviewTest(unittest.TestCase):
    def setUp(self):
        tmp, self.root = make_repo()
        cache = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.addCleanup(cache.cleanup)
        self.cache = cache.name
        self.work = Path(self.cache) / "unit-x"
        stack = patched_review()
        stack.__enter__()
        self.addCleanup(stack.__exit__, None, None, None)

    def run_pre(self, *droid, keep=False, branch="unit-x"):
        results = [gate.RunResult(0, d) for d in droid]
        runner = FakeRunner()
        original = runner.__call__

        def scripted(argv, timeout=None, cwd=None, env=None):
            if argv[0] == "droid":
                runner.calls.append((list(argv), timeout, cwd))
                return results.pop(0)
            return original(argv, timeout=timeout, cwd=cwd, env=env)

        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = prereview.prereview(7, branch, "main", keep, scripted, self.root, self.cache)
        return code, out.getvalue(), err.getvalue(), runner

    def droid_calls(self, runner):
        return [c for c in runner.calls if c[0][0] == "droid"]

    def wrappers(self):
        folder = Path(self.root, "results/droid")
        return sorted(folder.glob("*.json")) if folder.is_dir() else []

    def test_pass(self):
        commit_on_branch(self.root, "unit-x", "crates/a.rs", "fn a() {}\n")
        code, out, _, runner = self.run_pre(DROID_PASS)
        self.assertEqual(code, 0)
        self.assertRegex(out.splitlines()[-1], r"^prereview: pass in \d+s$")
        self.assertEqual(len(self.droid_calls(runner)), 1)
        self.assertEqual(sh(self.root, "git", "rev-parse", "--abbrev-ref", "HEAD"), "main")

    def test_block(self):
        commit_on_branch(self.root, "unit-x", "crates/a.rs", "fn a() {}\n")
        code, out, _, _ = self.run_pre(DROID_BLOCK)
        self.assertEqual(code, 1)
        self.assertIn("[blocker] src/a.rs:1 drops data", out)
        self.assertRegex(out.splitlines()[-1], r"^prereview: block in \d+s$")

    def test_reviewer_unavailable(self):
        commit_on_branch(self.root, "unit-x", "crates/a.rs", "fn a() {}\n")
        code, out, _, _ = self.run_pre("garbage", "garbage")
        self.assertEqual(code, 2)
        self.assertRegex(out.splitlines()[-1], r"^prereview: error in \d+s$")
        self.assertFalse(self.work.exists())

    def test_merge_conflict(self):
        commit_on_branch(self.root, "unit-x", "base.txt", "branch\n")
        Path(self.root, "base.txt").write_text("main\n")
        sh(self.root, "git", "commit", "-qam", "main edit")
        code, out, err, runner = self.run_pre()
        self.assertEqual(code, 2)
        self.assertIn("base.txt", err)
        self.assertEqual(self.droid_calls(runner), [])
        self.assertFalse(self.work.exists())
        self.assertNotIn(str(self.work), sh(self.root, "git", "worktree", "list"))

    def test_missing_branch(self):
        code, out, err, runner = self.run_pre(branch="nope")
        self.assertEqual(code, 2)
        self.assertIn("does not exist", err)
        self.assertEqual(self.droid_calls(runner), [])

    def test_no_changes(self):
        sh(self.root, "git", "branch", "unit-x")
        code, _, err, runner = self.run_pre()
        self.assertEqual(code, 2)
        self.assertIn("no changes", err)
        self.assertEqual(self.droid_calls(runner), [])

    def test_stale_worktree_removed(self):
        commit_on_branch(self.root, "unit-x", "crates/a.rs", "fn a() {}\n")
        self.work.mkdir(parents=True)
        (self.work / "junk").write_text("old\n")
        code, _, _, _ = self.run_pre(DROID_PASS)
        self.assertEqual(code, 0)
        self.assertFalse(self.work.exists())

    def test_wrapper_copied(self):
        commit_on_branch(self.root, "unit-x", "crates/a.rs", "fn a() {}\n")
        self.assertEqual(self.wrappers(), [])
        self.run_pre(DROID_BLOCK)
        self.assertEqual(len(self.wrappers()), 1)
        self.assertIn("task7-review", self.wrappers()[0].name)
        self.assertIn("factory_credits", self.wrappers()[0].read_text())

    def test_worktree_removed_on_every_path_and_keep(self):
        commit_on_branch(self.root, "unit-x", "crates/a.rs", "fn a() {}\n")
        for droid in (DROID_PASS, DROID_BLOCK):
            self.run_pre(droid)
            self.assertFalse(self.work.exists())
        self.run_pre(DROID_PASS, keep=True)
        self.assertTrue(self.work.exists())
        self.run_pre(DROID_PASS)  # A stale kept tree is replaced, then removed.
        self.assertFalse(self.work.exists())

    def test_patch_does_not_apply(self):
        sh(self.root, "git", "checkout", "-q", "-b", "unit-x")
        Path(self.root, "teeth/patches").mkdir(parents=True)
        Path(self.root, "teeth/patches/Q-1.patch").write_text(PATCH.format(p="missing.rs"))
        sh(self.root, "git", "add", "-A")
        sh(self.root, "git", "commit", "-qm", "patch")
        sh(self.root, "git", "checkout", "-q", "main")
        code, _, err, runner = self.run_pre()
        self.assertEqual(code, 2)
        self.assertIn("Q-1.patch does not apply", err)
        self.assertEqual(self.droid_calls(runner), [])
        self.assertFalse(self.work.exists())

    def test_patch_that_applies(self):
        sh(self.root, "git", "checkout", "-q", "-b", "unit-x")
        Path(self.root, "t.rs").write_text("x\n")
        Path(self.root, "teeth/patches").mkdir(parents=True)
        Path(self.root, "teeth/patches/Q-1.patch").write_text(PATCH.format(p="t.rs"))
        sh(self.root, "git", "add", "-A")
        sh(self.root, "git", "commit", "-qm", "patch")
        sh(self.root, "git", "checkout", "-q", "main")
        code, _, _, _ = self.run_pre(DROID_PASS)
        self.assertEqual(code, 0)

    def test_safe_name(self):
        self.assertEqual(prereview.safe_name("a/b c;d"), "a-b-c-d")


if __name__ == "__main__":
    unittest.main()
