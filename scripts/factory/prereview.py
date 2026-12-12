#!/usr/bin/env python3
"""Run the blind review on a branch before it enters the full gate (standard library only).

A block here costs about 2 minutes and no build. The review is advisory: the full gate runs its
own review on the exact staged tree. The branch is squash-merged onto the base in a temporary
worktree, and gate.py runs `commit --dry-run --only review` there.

NOTE: this imports gate.main and calls it with a worktree root, instead of shelling out. The
verdict, findings, and notes then print exactly as the gate prints them, and the same runner is
used, so tests can fake droid the same way test_gate.py does.
Exit codes: 0 review passed, 1 review blocked, 2 could not run.
"""
import argparse
import contextlib
import io
import re
import shutil
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import gate  # noqa: E402

CACHE_DEFAULT = Path.home() / ".cache" / "idb-prereview"
UNAVAILABLE = "review unavailable"


def git(runner, cwd, *args):
    return runner(["git", *args], timeout=300, cwd=cwd)


def safe_name(branch):
    return re.sub(r"[^A-Za-z0-9._-]", "-", branch)


def remove_worktree(runner, root, work):
    git(runner, root, "worktree", "remove", "--force", str(work))
    shutil.rmtree(work, ignore_errors=True)  # A crashed run can leave a directory git forgot.
    git(runner, root, "worktree", "prune")


def check_patches(runner, work):
    """Output of the first teeth patch the change adds or modifies that does not apply, or None."""
    names = git(runner, work, "diff", "--cached", "--name-only", "--diff-filter=AM").output.split()
    for name in names:
        if re.fullmatch(r"teeth/patches/[^/]+\.patch", name):
            done = git(runner, work, "apply", "--check", name)
            if done.code != 0:
                return f"{name} does not apply:\n{gate.tail_of(done.output)}"
    return None


def copy_wrappers(runner, work, root):
    """Copy the new droid wrapper files (the cost record) into the main checkout."""
    new = git(runner, work, "ls-files", "--others", "--exclude-standard", "results/droid").output.split()
    for relative in new:
        target = Path(root) / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(Path(work) / relative, target)


def run_review(runner, root, work, task):
    out, err = io.StringIO(), io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        code = gate.main(["commit", "--task", str(task), "-m", "prereview", "--dry-run", "--only", "review"],
                         runner=runner, root=str(work))
    text = out.getvalue() + err.getvalue()
    print(text, end="" if text.endswith("\n") or not text else "\n")
    if code == 0:
        return "pass"
    if code == 1 and UNAVAILABLE not in text:
        return "block"
    return "error"


def prepare(runner, root, branch, base, work):
    """Create the worktree and squash-merge. Returns an error text, or None when ready."""
    if git(runner, root, "rev-parse", "--verify", "-q", f"refs/heads/{branch}").code != 0:
        return f"branch {branch} does not exist"
    if git(runner, root, "rev-parse", "--verify", "-q", f"refs/heads/{base}").code != 0:
        return f"base {base} does not exist"
    if git(runner, root, "diff", "--quiet", f"{base}...{branch}").code == 0:
        return f"branch {branch} has no changes against {base}"
    if work.exists():
        remove_worktree(runner, root, work)
    work.parent.mkdir(parents=True, exist_ok=True)
    added = git(runner, root, "worktree", "add", "--detach", str(work), base)
    if added.code != 0:
        return "git worktree add failed:\n" + gate.tail_of(added.output)
    merged = git(runner, work, "merge", "--squash", branch)
    if merged.code != 0:
        paths = git(runner, work, "diff", "--name-only", "--diff-filter=U").output.split()
        if paths:
            return "merge conflict in:\n" + "\n".join(f"  {p}" for p in paths)
        return "git merge --squash failed:\n" + gate.tail_of(merged.output)
    return None


def prereview(task, branch, base="main", keep=False, runner=gate.default_runner, root=None, cache=None):
    began = time.monotonic()
    if root is None:
        code, out = gate.git_out(runner, ".", "rev-parse", "--show-toplevel")
        if code != 0:
            print("not inside a git repository", file=sys.stderr)
            return 2
        root = out.strip()
    work = Path(cache or CACHE_DEFAULT) / safe_name(branch)
    outcome = "error"
    try:
        problem = prepare(runner, root, branch, base, work) or check_patches(runner, work)
        if problem:
            print(problem, file=sys.stderr)
        else:
            outcome = run_review(runner, root, work, task)
            copy_wrappers(runner, work, root)
    finally:
        if keep:
            print(f"kept worktree: {work}")
        else:
            remove_worktree(runner, root, work)
    print(f"prereview: {outcome} in {time.monotonic() - began:.0f}s")
    return {"pass": 0, "block": 1}.get(outcome, 2)


def main(argv=None, **kwargs):
    parser = argparse.ArgumentParser(prog="prereview.py", description=__doc__.split("\n")[0])
    parser.add_argument("--task", type=int, required=True)
    parser.add_argument("--branch", required=True)
    parser.add_argument("--base", default="main")
    parser.add_argument("--keep", action="store_true", help="keep the temporary worktree")
    try:
        args = parser.parse_args(argv)
    except SystemExit as exit_:
        return 2 if exit_.code else 0
    return prereview(args.task, args.branch, args.base, args.keep, **kwargs)


if __name__ == "__main__":
    sys.exit(main())
