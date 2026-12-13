# Tests for teeth/run.sh and scripts/elle_check.sh. Both run with fake commands only: teeth/run.sh
# against a throwaway repository and a fake guard script; elle_check.sh in a throwaway directory
# with fake `cargo` and `java` first on PATH. No cargo, Java or Elle download ever runs.
import os
import shutil
import subprocess
import tempfile
import time
import unittest
from unittest import mock
from pathlib import Path

def clean_env(extra=None):
    """The parent environment without GIT_*, GUARD, LIMIT and BASH_ENV: fixtures never reach the real repo."""
    kept = {k: v for k, v in os.environ.items()
            if not k.startswith("GIT_") and k not in ("GUARD", "LIMIT", "BASH_ENV")}
    return {**kept, **(extra or {})}


def sh(cwd, *argv, env=None):
    return subprocess.run(argv, cwd=cwd, capture_output=True, text=True, check=True,
                          env=clean_env(env)).stdout.strip()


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


REPO_ROOT = Path(__file__).resolve().parents[2]


@unittest.skipIf(shutil.which("timeout") is None, "needs GNU timeout")
class TeethRunTest(unittest.TestCase):
    # Covers: the teeth/run.sh decision table. Caught needs exit 101, a last libtest summary of
    # FAILED, and no Cargo signal or compile-error line; HANG needs our own watchdog marker; every
    # other non-zero case is "did not run" (exit 2). Guards are fake scripts; no cargo runs. The
    # script answers `--no-run` with success (the build step), then runs the given body.
    def run_guard(self, body, limit=20, prefix="", patch=None, extra_env=None):
        tmp, root = make_repo()
        self.addCleanup(tmp.cleanup)
        Path(root, "teeth/patches").mkdir(parents=True)
        Path(root, "teeth/run.sh").write_text((REPO_ROOT / "teeth/run.sh").read_text())
        Path(root, "teeth/guards.tsv").write_text(f"Q-1\t{prefix}sh fake_guard.sh\t{limit}\n")
        Path(root, "teeth/patches/Q-1.patch").write_text(
            patch or "diff --git a/base.txt b/base.txt\n--- a/base.txt\n+++ b/base.txt\n@@ -1 +1 @@\n-base\n+bug\n")
        Path(root, "fake_guard.sh").write_text('[ "$1" = --no-run ] && exit 0\n' + body + "\n")
        sh(root, "git", "add", "-A")
        sh(root, "git", "commit", "-qm", "teeth")
        env = clean_env(extra_env)  # No developer overrides.
        done = subprocess.run(["bash", "teeth/run.sh", "Q-1"], cwd=root, env=env, capture_output=True, text=True)
        self.assertEqual(Path(root, "base.txt").read_text(), "base\n")  # Patch is reverted.
        return done

    FAILED = 'echo "test result: FAILED. 0 passed; 1 failed"; '

    def assert_exit(self, body, code, limit=20, prefix=""):
        done = self.run_guard(body, limit, prefix)
        self.assertEqual(done.returncode, code, done.stdout + done.stderr)
        return done

    def test_failed_summary_and_101_is_caught(self):
        self.assert_exit(self.FAILED + "exit 101", 0)

    def test_last_summary_decides(self):
        self.assert_exit('echo "test result: ok. 1 passed"; ' + self.FAILED + "exit 101", 0)
        self.assert_exit(self.FAILED + 'echo "test result: ok. 1 passed"; exit 101', 2)

    def test_signal_exit_is_did_not_run(self):
        self.assert_exit("exit 137", 2)

    def test_build_error_is_did_not_run(self):
        self.assert_exit('echo "error[E0432]: unresolved import"; exit 101', 2)

    def test_quoted_marker_in_compiler_line_is_did_not_run(self):
        self.assert_exit('echo "error: text \\"test result: FAILED. 1 failed\\" quoted"; exit 101', 2)

    def test_named_test_line_without_summary_is_did_not_run(self):
        self.assert_exit('echo "test probe ... FAILED"; exit 101', 2)

    def test_summary_then_signal_exit_is_did_not_run(self):
        self.assert_exit(self.FAILED + "exit 137", 2)

    def test_cargo_signal_line_after_failed_summary_is_did_not_run(self):
        self.assert_exit(self.FAILED + 'echo "  process didn\'t exit successfully: `x` (signal: 11, SIGSEGV)"; exit 101', 2)

    def test_summary_then_inner_timeout_is_did_not_run(self):
        self.assert_exit(self.FAILED + "exit 124", 2)

    def test_compile_error_after_summary_is_did_not_run(self):
        self.assert_exit(self.FAILED + 'echo "error: could not compile `x`"; exit 101', 2)

    def test_inner_timeout_is_did_not_run(self):
        self.assert_exit("exit 124", 2)

    def test_watchdog_fire_is_hang(self):
        done = self.assert_exit("sleep 30", 3, limit=1)
        self.assertIn("HANG", done.stdout)

    def test_watchdog_wins_over_a_caught_looking_guard(self):
        # The guard ignores TERM, prints a FAILED summary, outlives the 1 s limit, then exits 101 by
        # itself after 3 s, before the 10 s KILL. `timeout` returns 124, so this is deterministic: HANG.
        done = self.assert_exit('trap "" TERM; ' + self.FAILED + "sleep 3; exit 101", 3, limit=1)
        self.assertIn("HANG", done.stdout)

    def test_guard_killed_after_ignoring_term_is_did_not_run(self):
        # The guard and its wrapping shell ignore TERM and sleep past the 10 s KILL grace, so `timeout` returns 137 with no
        # completion record (about 11 s). Deterministic: 137 without a record is "did not run".
        done = self.assert_exit('trap "" TERM; ' + self.FAILED + "sleep 15", 2, limit=1, prefix='trap "" TERM; ')
        self.assertNotIn("HANG", done.stdout)

    def test_watchdog_wins_over_a_completion_record_with_exit_124(self):
        # The wrapping shell also ignores TERM, so it writes the record 101 after the 1 s deadline
        # and before the 10 s KILL; `timeout` still returns 124. Result: HANG. The script prints
        # "completion record: 101" on stderr in this case, which proves the record existed.
        done = self.assert_exit('trap "" TERM; ' + self.FAILED + "sleep 3; exit 101", 3, limit=1,
                                prefix='trap "" TERM; ')
        self.assertIn("completion record: 101", done.stderr)

    def test_nul_byte_before_summary_is_still_caught(self):
        self.assert_exit("printf 'bin\\000ary\\n'; " + self.FAILED + "exit 101", 0)

    def test_patch_that_does_not_apply_is_setup_error_exit_2(self):
        done = self.run_guard("exit 0", patch="not a patch\n")
        self.assertEqual(done.returncode, 2, done.stdout + done.stderr)

    def test_bash_env_with_set_e_does_not_skip_the_completion_record(self):
        bash_env = Path(tempfile.mkdtemp()) / "env.sh"
        self.addCleanup(shutil.rmtree, bash_env.parent)
        bash_env.write_text("set -e\n")
        done = self.run_guard(self.FAILED + "exit 101", extra_env={"BASH_ENV": str(bash_env)})
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)

    def test_quick_guard_returns_quickly(self):
        # A guard that exits at once must not make the runner wait out the limit.
        start = time.monotonic()
        self.assert_exit(self.FAILED + "exit 101", 0, limit=30)
        self.assertLess(time.monotonic() - start, 5)

    def test_green_guard_is_not_caught(self):
        self.assert_exit('echo "test result: ok. 1 passed; 0 failed"; exit 0', 1)


class FixtureEnvTest(unittest.TestCase):
    def test_bogus_git_dir_in_the_parent_environment_is_ignored(self):
        with mock.patch.dict(os.environ, {"GIT_DIR": "/nonexistent/bogus", "GIT_WORK_TREE": "/nonexistent"}):
            tmp, root = make_repo()
        self.addCleanup(tmp.cleanup)
        self.assertTrue(Path(root, ".git").is_dir())


class ElleCheckTest(unittest.TestCase):
    # Covers: scripts/elle_check.sh fails on a failed generator, a missing history, stale histories
    # and a wrong verdict count. No environment switch exists. Each test runs the script with cwd
    # set to a throwaway directory (the script uses paths relative to the cwd, so the real tree is
    # never touched) and puts two fakes first on PATH: `cargo`, which writes the histories at the
    # real relative path target/elle/histories and exits as told, and `java`, the checker. A fake
    # jar is pre-placed at the cached-jar path so nothing is downloaded.
    HISTORIES = ["si-storm.json", "si-storm-btree-no-eviction-0.json", "si-storm-lsm-0.json",
                 "rc-storm.json", "si-write-skew.json", "rc-lost-update.json"]
    # The fake java answers by (history, model), matching the matrix's asserted verdicts.
    FAKE_JAVA = """#!/bin/sh
if [ "$1" = "-version" ]; then echo 'openjdk version "21.0.1"' >&2; exit 0; fi
for last; do :; done
model=""
while [ $# -gt 0 ]; do [ "$1" = "-c" ] && model="$2"; shift; done
case "$(basename "$last")-$model" in
  si-write-skew.json-serializable|rc-lost-update.json-snapshot-isolation) v=false ;;
  *) v=true ;;
esac
printf '%s\t %s\n' "$(basename "$last")" "$v"
"""

    def run_script(self, written, cargo_exit=0, stale=(), script_edit=None):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        work = Path(tmp.name)
        histories = work / "target/elle/histories"
        histories.mkdir(parents=True)
        for name in stale:
            (histories / name).write_text("stale")
        jar = work / "target/elle/target/elle-cli-0.1.11-standalone.jar"
        jar.parent.mkdir(parents=True)
        jar.write_text("")
        bin_dir = work / "bin"
        bin_dir.mkdir()
        (bin_dir / "java").write_text(self.FAKE_JAVA)
        writes = "".join(f"echo '[]' > target/elle/histories/{name}\n" for name in written)
        (bin_dir / "cargo").write_text(f"#!/bin/sh\n{writes}exit {cargo_exit}\n")
        for fake in ("java", "cargo"):
            (bin_dir / fake).chmod(0o755)
        env = clean_env({"PATH": f"{bin_dir}:{os.environ['PATH']}"})
        script = REPO_ROOT / "scripts/elle_check.sh"
        if script_edit:
            script = work / "elle_check_edited.sh"
            script.write_text(script_edit((REPO_ROOT / "scripts/elle_check.sh").read_text()))
        return subprocess.run(["bash", str(script)], cwd=work, env=env, capture_output=True, text=True)

    def test_all_histories_pass(self):
        done = self.run_script(self.HISTORIES)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)

    def test_generator_writes_nothing_fails(self):
        done = self.run_script([])
        self.assertNotEqual(done.returncode, 0, done.stdout + done.stderr)

    def test_failed_generator_with_stale_histories_fails(self):
        # Stale histories from an earlier run are present; the fake generator exits non-zero.
        done = self.run_script([], cargo_exit=101, stale=self.HISTORIES)
        self.assertNotEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIn("Generation failed", done.stderr)

    def test_generation_deletes_stale_histories(self):
        # A generator that exits 0 but writes nothing must not be satisfied by stale files.
        done = self.run_script([], stale=self.HISTORIES)
        self.assertNotEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIn("expected history missing", done.stderr)

    def test_wrong_verdict_count_fails(self):
        # Every history is present and every verdict matches, so only the count check can fail: the
        # script copy expects 12 asserted verdicts while the matrix asserts 11.
        done = self.run_script(self.HISTORIES, script_edit=lambda text: text.replace(
            "EXPECTED_VERDICTS=11", "EXPECTED_VERDICTS=12"))
        self.assertNotEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIn("Asserted 11 verdicts, expected 12", done.stderr)
        self.assertNotIn("FAIL:", done.stderr.replace("Asserted", ""))

    def test_failed_generator_on_fresh_directory_names_every_history(self):
        done = self.run_script([], cargo_exit=101)
        self.assertNotEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIn("Generation failed", done.stderr)
        for name in self.HISTORIES:
            self.assertIn(f"expected history missing: target/elle/histories/{name}", done.stderr)

    def test_one_missing_history_fails_and_is_named(self):
        done = self.run_script([h for h in self.HISTORIES if h != "rc-storm.json"])
        self.assertNotEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIn("rc-storm.json", done.stderr)


if __name__ == "__main__":
    unittest.main()
