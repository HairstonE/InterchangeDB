#!/usr/bin/env python3
"""The gate script: the only way to commit to main (standard library only).

It runs the gates on the staged change. If all pass, it writes a record, stages it, and commits.
"""
import argparse
import contextlib
import datetime
import fnmatch
import importlib.util
import json
import os
import re
import review
import signal
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))

PASS, FAIL, SKIPPED, NOT_BUILT = "pass", "fail", "skipped", "not_built"
TAIL_LINES = 40
FAILED_TESTS_MAX, PANIC_CHARS_MAX, PANIC_EXTRA_LINES, FAILED_TARGETS_MAX = 50, 1000, 5, 50
KILL_GRACE_S = 5  # Between SIGTERM and SIGKILL of a timed out command's process group.
TIMEOUT_FAST_S = 600  # fmt and clippy.
TIMEOUT_TEST_S = 3600
# One perf run measures 300 to 330 s (results/perf/aa-100-pairs3.json, slow10ms-100-pairs3.json).
# The limit allows two cold builds (perf.py's BUILD_TIMEOUT_S, 1200 s each) and one repeated attempt
# after a busy end (perf.py repeats up to three times), so a hung run is killed and a slow honest one is not.
TIMEOUT_PERF_S = 3600
PERF_SCRIPT = "scripts/factory/perf.py"
PERF_EXIT_BUSY = 3  # perf.py: the machine never became quiet. Nothing was measured.
# perf.py waits up to 600 s for a quiet machine by default. The gate waits 120 s, so a landing is not held
# for ten minutes while agents build; the nightly job can use the long wait.
PERF_WAIT_S = 120
PERF_PAIRS = 5  # The task requires at least five interleaved pairs.
PERF_PREFIXES = ("crates/", "src/")
# Owner decision 2026-12-15: the perf stage is paused until DOOMbench runs (tracker task 248). Set to False to restore.
PERF_PAUSED = True
PERF_PAUSED_DETAIL = {"verdict": "paused"}
TEETH_BUILD_S = 1800  # Added to the per-row limit: the patched rebuild runs outside run.sh's timeout.
TEETH_LIMIT_DEFAULT_S = 300  # Same default as teeth/run.sh.
SHUTTLE_PREFIXES = (
    "crates/idb-storage/src/buffer/",
    "crates/idb-storage/src/engines/btree/",
    "crates/idb-core/src/sync.rs",
    # The transaction layer and the log use the shim since T-4 (owner decision 2026-12-13).
    "crates/idb-txn/",
    "crates/idb-wal/",
    # The crash-recovery models drive `commit_txn` and `checkpoint`, which live here.
    "src/database.rs",
)
DOC_PATTERNS = ("*.md", "docs/*", "specs/*")  # fnmatch `*` crosses `/`, so these are recursive.
SCRIPT_PATTERNS = ("scripts/*", ".claude/*")


@dataclass
class RunResult:
    code: int
    output: str
    timed_out: bool = False


@dataclass
class GateResult:
    status: str
    seconds: float
    command: str
    output_tail: str
    detail: object = None  # Data for the record, such as the review result.
    failures: object = None  # On a failed stage: {"failed_tests": [...], "failed_targets": [...]}.


def default_runner(argv, timeout=None, cwd=None, env=None, new_session=True, stdin=None):
    """The one place that executes commands. Tests replace it.

    On a timeout the whole process group gets SIGTERM, then SIGKILL after KILL_GRACE_S, so no child
    survives. `new_session=False` keeps the child in the caller's group (perf.py uses it, so that the gate's
    kill of perf.py's group reaches cargo and doombench); a timeout then kills the child alone.
    `stdin` is text written to the child's standard input (the claude reviewer takes its prompt there).
    """
    merged = {**os.environ, **(env or {})}
    proc = subprocess.Popen(
        argv, cwd=cwd, env=merged, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        text=True, errors="replace", start_new_session=new_session,
        stdin=None if stdin is None else subprocess.PIPE,
    )
    try:
        output, _ = proc.communicate(input=stdin, timeout=timeout)
        return RunResult(proc.returncode, output)
    except subprocess.TimeoutExpired:
        send = (lambda number: os.killpg(proc.pid, number)) if new_session else proc.send_signal
        send(signal.SIGTERM)
        try:
            output, _ = proc.communicate(timeout=KILL_GRACE_S)
        except subprocess.TimeoutExpired:
            send(signal.SIGKILL)
            output, _ = proc.communicate()
        return RunResult(-1, output or "", timed_out=True)


# ---------------------------------------------------------------- tiers


def matches_any(path, patterns):
    return any(fnmatch.fnmatch(path, pattern) for pattern in patterns)


def is_docs_path(path):
    return matches_any(path, DOC_PATTERNS)


def is_script_path(path):
    return is_docs_path(path) or matches_any(path, SCRIPT_PATTERNS)


def tier_of(changed):
    assert changed, "a change has at least one path"
    if all(is_docs_path(p) for p in changed):
        return "docs"
    if all(is_script_path(p) for p in changed):
        return "scripts"
    return "code"


def touches_shuttle(changed):
    return any(
        p.startswith(SHUTTLE_PREFIXES) or fnmatch.fnmatch(p, "tests/it/*shuttle*") for p in changed
    )


def area_of(path):
    """`crates/<name>/` for crate paths, else the top-level directory (or file).

    NOTE: the storage crate is split by module (owner decision 2026-12-13): `src/engines/<engine>/`
    and `src/<module>/` are areas of their own, because most planted bugs live in that crate and a
    change to one engine ran every row of the others (1,818 s of teeth on task 121). A file that
    belongs to no module (`src/lib.rs`, `src/engines/mod.rs`, `Cargo.toml`) keeps the crate area,
    which `areas_touch` matches against every module. The nightly job runs every row.
    """
    parts = path.split("/")
    if parts[0] == "crates" and len(parts) > 2:
        if parts[1] == "idb-storage" and parts[2] == "src":
            depth = 5 if parts[3] == "engines" else 4
            if len(parts) > depth:
                return "/".join(parts[:depth]) + "/"
        return "/".join(parts[:2]) + "/"
    return parts[0] + ("/" if len(parts) > 1 else "")


def areas_touch(left, right):
    """True when an area of one set is, or contains, an area of the other."""
    return any(a.startswith(b) or b.startswith(a) for a in left for b in right)


def patch_files(patch_text):
    # Any one-letter prefix: git writes `i/` and `w/` (not `a/` and `b/`) when
    # diff.mnemonicPrefix is set, and 17 patches on main carry those. With the old `a/`, `b/`
    # match their rows had no files, so the area rule never selected them.
    return set(re.findall(r"^\+\+\+ [a-z]/(\S+)", patch_text, re.M)) | set(
        re.findall(r"^--- [a-z]/(\S+)", patch_text, re.M)
    )


def teeth_rows(root, changed):
    """Rows of guards.tsv to run: [(id, limit_s)].

    A row is chosen when its patch shares an area with a changed path, when its own patch file
    changed, or when its guards.tsv line is new or differs from the line in HEAD.
    """
    areas = {area_of(p) for p in changed}
    # A missing guards.tsv in HEAD gives an empty set, so every row counts as new.
    shown = subprocess.run(["git", "show", "HEAD:teeth/guards.tsv"], cwd=root, capture_output=True, text=True)
    old_lines = set(shown.stdout.splitlines()) if shown.returncode == 0 else set()
    rows = []
    for line in (Path(root) / "teeth/guards.tsv").read_text().splitlines():
        cols = line.split("\t")
        if len(cols) < 2 or not cols[0].strip():
            continue
        patch = Path(root) / "teeth/patches" / f"{cols[0]}.patch"
        if not patch.is_file():
            continue
        own_patch_changed = f"teeth/patches/{cols[0]}.patch" in changed
        if (
            own_patch_changed
            or line not in old_lines
            or areas_touch({area_of(f) for f in patch_files(patch.read_text())}, areas)
        ):
            limit = int(cols[2]) if len(cols) > 2 and cols[2].strip() else TEETH_LIMIT_DEFAULT_S
            rows.append((cols[0], limit))
    return rows


# ---------------------------------------------------------------- gates


class Context:
    def __init__(self, root, runner, changed, tier, clock=time.monotonic, task=None):
        self.root, self.runner, self.changed, self.tier, self.clock = root, runner, changed, tier, clock
        self.task = task


def tail_of(text):
    return "\n".join(text.splitlines()[-TAIL_LINES:])


FAILED_TEST_LINE = re.compile(r"^test (.+?) \.\.\. FAILED$")
FAILED_SECTION_LINE = re.compile(r"^---- (.+) stdout ----$")
FAILED_TARGET_LINE = re.compile(r"^\s+`(.+)`$")


def failures_of(output):
    """Failed test names with their panic text, and failed cargo targets, from a stage's FULL output.

    The tail alone loses a test that fails early in a long run (task 293). Everything is bounded.
    """
    lines = output.splitlines()
    names, panics = [], {}
    for i, line in enumerate(lines):
        failed = FAILED_TEST_LINE.match(line)
        if failed and failed.group(1) not in names:
            names.append(failed.group(1))
        section = FAILED_SECTION_LINE.match(line)
        if section and section.group(1) not in panics:
            for j in range(i + 1, len(lines)):
                if FAILED_SECTION_LINE.match(lines[j]) or lines[j] == "failures:":
                    break
                if "panicked at" in lines[j]:
                    text = "\n".join(lines[j:j + 1 + PANIC_EXTRA_LINES])
                    panics[section.group(1)] = text[:PANIC_CHARS_MAX]
                    break
    tests = [{"name": name, "panic": panics.get(name, "")} for name in names[:FAILED_TESTS_MAX]]
    targets = []
    for i, line in enumerate(lines):
        if re.match(r"^error: \d+ targets? failed:$", line):
            for later in lines[i + 1:]:
                target = FAILED_TARGET_LINE.match(later)
                if not target:
                    break
                targets.append(target.group(1)[:200])
        elif line.startswith("error: test failed, to rerun pass `"):
            targets.append(line.split("`")[1][:200])
    return {"failed_tests": tests, "failed_targets": targets[:FAILED_TARGETS_MAX]}


def print_failures(result):
    for test in (result.failures or {}).get("failed_tests", []):
        print(f"FAILED TEST: {test['name']}")
        if test["panic"]:
            print("    " + test["panic"].replace("\n", "\n    "))
    for target in (result.failures or {}).get("failed_targets", []):
        print(f"FAILED TARGET: {target}")


def run_commands(ctx, commands, timeout_s, cwd=None, env=None):
    """Run commands in order; stop at the first failure. A timeout is a failure."""
    assert commands and timeout_s > 0
    start = ctx.clock()
    shown = " && ".join(" ".join(c) for c in commands)
    for command in commands:
        result = ctx.runner(command, timeout=timeout_s, cwd=cwd or ctx.root, env=env)
        if result.timed_out or result.code != 0:
            note = f"\nTIMEOUT: killed after {timeout_s} s" if result.timed_out else ""
            return GateResult(FAIL, ctx.clock() - start, shown, tail_of(result.output + note),
                              failures=failures_of(result.output))
    return GateResult(PASS, ctx.clock() - start, shown, "")


class Gate:
    """A gate is data: a name, when it applies, and how it runs. A later unit replaces a slot."""

    def __init__(self, name, applies, run):
        self.name, self.applies, self.run = name, applies, run


def command_gate(name, commands, timeout_s, applies=None):
    return Gate(
        name,
        applies or (lambda changed, tier: tier == "code"),
        lambda ctx: run_commands(ctx, commands, timeout_s),
    )


# Paths that every package can see. A change here runs the whole workspace.
WORKSPACE_INPUTS = ("Cargo.toml", "Cargo.lock", "build.rs")
WORKSPACE_INPUT_PREFIXES = ("rust-toolchain", ".cargo/", "scripts/", "teeth/", "fuzz/", ".github/", ".forgejo/")


def workspace_graph(ctx):
    """({member: directory relative to the root, "" for the root package}, {member: set of members it
    depends on, of any kind}) from `cargo metadata`, or None if the metadata is not understood."""
    done = ctx.runner(["cargo", "metadata", "--format-version", "1"], timeout=TIMEOUT_FAST_S, cwd=ctx.root)
    if done.code != 0 or done.timed_out:
        return None
    try:
        metadata = json.loads(done.output)
        member_ids = set(metadata["workspace_members"])
        members = [p for p in metadata["packages"] if p["id"] in member_ids]
        root = Path(ctx.root).resolve()
        directories = {p["name"]: Path(p["manifest_path"]).resolve().parent.relative_to(root).as_posix()
                       for p in members}
        dependencies = {p["name"]: {d["name"] for d in p["dependencies"]} & directories.keys() for p in members}
    except (ValueError, KeyError, TypeError):  # Not JSON, a missing key, or a member outside the root.
        return None
    assert members and len(directories) == len(members), "member names are unique"
    return {n: ("" if d == "." else d) for n, d in directories.items()}, dependencies


def affected_packages(ctx):
    """(packages to test, packages skipped). Packages to test is None when the whole workspace runs.

    A package can behave differently only if it is, or depends on, a package that owns a changed path.
    Owner of a path: the member with the longest directory that contains it; the root package owns the rest.
    """
    if any(p in WORKSPACE_INPUTS or p.startswith(WORKSPACE_INPUT_PREFIXES) for p in ctx.changed):
        return None, []
    graph = workspace_graph(ctx)
    if graph is None:
        return None, []
    directories, dependencies = graph
    assert "" in directories.values(), "the root package is a member"
    owners = set()
    for path in ctx.changed:
        inside = [n for n, d in directories.items() if d == "" or path == d or path.startswith(d + "/")]
        assert inside, f"no member owns {path}"
        owners.add(max(inside, key=lambda n: len(directories[n])))
    affected, frontier = set(owners), list(owners)
    while frontier:  # Reverse dependency closure; it ends because each member joins once.
        reached = frontier.pop()
        for name, needs in dependencies.items():
            if reached in needs and name not in affected:
                affected.add(name)
                frontier.append(name)
    if affected == directories.keys():
        return None, []
    return sorted(affected), sorted(directories.keys() - affected)


def test_gate(name, flags):
    """`cargo test` on the packages the change can reach, with the same other flags as the workspace run."""
    def run(ctx):
        ran, skipped = affected_packages(ctx)
        scope = ["--workspace"] if ran is None else [a for package in ran for a in ("-p", package)]
        result = run_commands(ctx, [["cargo", "test", *scope, *flags]], TIMEOUT_TEST_S)
        result.detail = {"ran": "workspace" if ran is None else ran, "skipped": skipped}
        if skipped:  # Loud: the record and the summary name every skipped package.
            result.command += f"  # skipped, the change cannot reach them: {', '.join(skipped)}"
        return result
    return Gate(name, lambda changed, tier: tier == "code", run)


def package_note(name, result):
    """A summary suffix for a test gate that skipped packages, else an empty string."""
    detail = result.detail if name.startswith("test-") else None
    if not detail or not detail["skipped"]:
        return ""
    total = len(detail["ran"]) + len(detail["skipped"])
    return f" ({len(detail['ran'])} of {total} packages; skipped: {', '.join(detail['skipped'])})"


def run_shuttle(ctx):
    return run_commands(
        ctx, [["cargo", "test", "--release", "--features", "shuttle", "--test", "it", "shuttle", "-j", "2"]],
        TIMEOUT_TEST_S,
    )


class SnapshotError(Exception):
    pass


@contextlib.contextmanager
def staged_snapshot(ctx):
    """A throwaway detached worktree of the staged tree (committed as a detached object).

    Tools that refuse a tree with staged changes, and readers that must see exactly what will be
    committed, run there. Raises SnapshotError with the git output when the worktree cannot be made.
    """

    def git(*args):
        return ctx.runner(["git", *args], timeout=120, cwd=ctx.root)

    tree = git("write-tree").output.strip()
    commit = git("commit-tree", tree, "-p", "HEAD", "-m", "gate snapshot").output.strip()
    tmp = tempfile.mkdtemp(prefix="idb-gate-")
    work = str(Path(tmp) / "tree")
    added = git("worktree", "add", "--detach", work, commit)
    try:
        if added.code != 0:
            raise SnapshotError(tail_of(added.output))
        yield work
    finally:
        if added.code == 0:
            git("worktree", "remove", "--force", work)
        try:
            os.rmdir(tmp)
        except OSError:
            pass


def run_teeth(ctx):
    # NOTE: the per-change gate runs only the rows in the same area as the change; the nightly
    # job runs every row. teeth/run.sh refuses a tree with staged changes, so the rows run in a
    # snapshot worktree and share the main target directory.
    rows = teeth_rows(ctx.root, ctx.changed)
    if not rows:
        return GateResult(SKIPPED, 0.0, "", "no teeth row shares an area with the change")
    start = ctx.clock()
    env = {"CARGO_TARGET_DIR": os.environ.get("CARGO_TARGET_DIR") or str(Path(ctx.root) / "target")}
    shown = "; ".join(f"teeth/run.sh {row}" for row, _ in rows)
    try:
        with staged_snapshot(ctx) as work:
            for row, limit in rows:
                result = ctx.runner(
                    ["teeth/run.sh", row], timeout=limit + TEETH_BUILD_S, cwd=work, env=env
                )
                if result.timed_out or result.code != 0:
                    note = f"\nTIMEOUT: {row} killed" if result.timed_out else f"\n{row}: exit {result.code}"
                    return GateResult(FAIL, ctx.clock() - start, shown, tail_of(result.output + note),
                                      failures=failures_of(result.output))
            return GateResult(PASS, ctx.clock() - start, shown, "")
    except SnapshotError as error:
        return GateResult(FAIL, ctx.clock() - start, "git worktree add", str(error))


def run_review(ctx):
    start = ctx.clock()
    try:
        with staged_snapshot(ctx) as work:
            outcome = review.review_change(ctx.runner, ctx.root, ctx.task, work)
    except SnapshotError as error:
        return GateResult(FAIL, ctx.clock() - start, "git worktree add", str(error))
    return GateResult(outcome["status"], ctx.clock() - start, review.command_label(),
                      outcome["output_tail"], outcome["detail"])


def run_perf(ctx):
    """DoomBench, the staged tree against HEAD (its base), interleaved. Exit 0 pass or warn, 1 slower than the
    fail threshold, 3 busy machine (SKIPPED loudly, nothing measured), anything else is an error: the run is
    not a measurement, and it fails the gate."""
    start = ctx.clock()
    if PERF_PAUSED:
        return GateResult(SKIPPED, ctx.clock() - start, "paused", "", dict(PERF_PAUSED_DETAIL))
    command = ["python3", PERF_SCRIPT, "--base", "HEAD", "--head", "WORKTREE"]
    shown = " ".join(command)
    try:  # An OS error here is not a measurement either, and must not escape (a batch would skip its cleanup).
        with tempfile.TemporaryDirectory(prefix="idb-perf-") as tmp:
            return run_perf_in(ctx, command, shown, tmp, start)
    except OSError as error:
        note = f"PERF ERROR: this was not a measurement (OS error: {error}); the change was not compared with its base."
        return GateResult(FAIL, ctx.clock() - start, shown, note)


def run_perf_in(ctx, command, shown, tmp, start):
    out = str(Path(tmp) / "perf.json")
    done = ctx.runner(command + ["--pairs", str(PERF_PAIRS), "--wait-seconds", str(PERF_WAIT_S), "--out", out],
                      timeout=TIMEOUT_PERF_S, cwd=ctx.root)
    try:
        data = json.loads(Path(out).read_text())
        if done.code == PERF_EXIT_BUSY and data["verdict"] == "busy":
            detail = {"base_ms": None, "head_ms": None, "percent": None, "pairs": None, "verdict": "busy",
                      "load": data["load"], "waited_seconds": data.get("waited_seconds")}
            return GateResult(SKIPPED, ctx.clock() - start, shown, "", detail)
        detail = {"base_ms": data["summary"]["base"]["frame_ms_p50"]["median"],
                  "head_ms": data["summary"]["head"]["frame_ms_p50"]["median"],
                  "percent": data["slowdown_percent"], "pairs": data["pairs"], "verdict": data["verdict"],
                  "warn_percent": data["band_percent"], "workloads": data.get("workloads", {}),
                  "fail_percent": data["band_percent"] * data["fail_factor"]}
    except (OSError, ValueError, KeyError, TypeError):
        detail = None
    if done.timed_out or done.code not in (0, 1) or detail is None:
        why = f"timed out after {TIMEOUT_PERF_S} s" if done.timed_out else f"exit {done.code}"
        note = f"PERF ERROR: this was not a measurement ({why}); the change was not compared with its base."
        return GateResult(FAIL, ctx.clock() - start, shown, tail_of(done.output + "\n" + note))
    status = FAIL if done.code == 1 else PASS
    return GateResult(status, ctx.clock() - start, shown, tail_of(done.output) if status == FAIL else "", detail)


def perf_line(result):
    d = result.detail
    if d and d["verdict"] == "paused":
        return "PERF PAUSED: owner decision 2026-12-15, until DOOMbench runs; this change was NOT measured against base"
    if d and d["verdict"] == "busy":
        waited = (f"1-minute load {d['load']:.2f}, waited {d['waited_seconds']} s"
                  if d["waited_seconds"] is not None
                  else f"a load sample was above the limit in every attempt, highest {d['load']:.2f}")
        return (f"PERF SKIPPED: machine busy ({waited}); "
                "this change was NOT measured against base")
    if d is None:
        return "perf: not a measurement (see the error below)"
    return (f"perf {result.status}: base {d['base_ms']:.2f} ms, head {d['head_ms']:.2f} ms, "
            f"{d['percent']:+.2f}% ({d['pairs']} pairs, DoomBench p50 frame time)")


def plugin_slot(name):
    """A gate that is not built yet. Replace this entry in GATES to fill the slot."""
    return Gate(name, lambda changed, tier: tier == "code",
                lambda ctx: GateResult(NOT_BUILT, 0.0, "", ""))


GATES = [
    command_gate(
        "pyunit",
        [
            ["python3", "-m", "unittest", "discover", "-s", "scripts/factory", "-p", "test_*.py"],
            ["python3", "-m", "unittest", "discover", "-s", "scripts/doombench", "-p", "test_*.py"],
        ],
        TIMEOUT_FAST_S,
        applies=lambda changed, tier: tier == "scripts"
        or (tier == "code" and any(p.startswith("scripts/") for p in changed)),
    ),
    command_gate("fmt", [["cargo", "fmt", "--all", "--check"]], TIMEOUT_FAST_S),
    command_gate(
        "clippy",
        [
            ["cargo", "clippy", "--workspace", "--all-targets", "-j", "2", "--", "-D", "warnings"],
            ["cargo", "clippy", "--features", "shuttle", "--all-targets", "-j", "2", "--", "-D", "warnings"],
        ],
        TIMEOUT_FAST_S,
    ),
    # NOTE: the review runs before the test gates (owner decision 2026-12-13). It reads only the
    # task and the diff, and a block here costs two minutes, not a whole suite run. It still
    # runs after fmt and clippy, so no credits go to a change that does not compile.
    Gate("review", lambda changed, tier: tier == "code", run_review),
    test_gate("test-debug", ["--no-fail-fast", "-j", "2"]),
    test_gate("test-release", ["--release", "--no-fail-fast", "-j", "2"]),
    Gate("shuttle", lambda changed, tier: tier == "code" and touches_shuttle(changed), run_shuttle),
    Gate("teeth", lambda changed, tier: tier == "code", run_teeth),
    plugin_slot("answers"),
    plugin_slot("mutants"),
    Gate("perf", lambda changed, tier: tier == "code" and any(p.startswith(PERF_PREFIXES) for p in changed),
         run_perf),
]


# ---------------------------------------------------------------- driver


def utc_now():
    return datetime.datetime.now(datetime.timezone.utc)


def iso(moment):
    return moment.strftime("%Y-%m-%dT%H:%M:%SZ")


def git_out(runner, root, *args):
    result = runner(["git", *args], timeout=120, cwd=root)
    return result.code, result.output


def diff_stat(runner, root):
    _, text = git_out(runner, root, "diff", "--cached", "--numstat")
    files = insertions = deletions = 0
    for line in text.splitlines():
        added, removed, _ = line.split("\t", 2)
        files += 1
        insertions += int(added) if added.isdigit() else 0  # Binary files show "-".
        deletions += int(removed) if removed.isdigit() else 0
    return {"files": files, "insertions": insertions, "deletions": deletions}


def parent_time(runner, root):
    """Committer time of HEAD as an ISO 8601 UTC string."""
    seconds = int(git_out(runner, root, "log", "-1", "--format=%ct", "HEAD")[1].strip())
    return iso(datetime.datetime.fromtimestamp(seconds, datetime.timezone.utc))


def cost_block(root, started_at, finished_at):
    """Call cost.cost_block if scripts/factory/cost.py exists. Any error is stored, never raised."""
    path = Path(root) / "scripts/factory/cost.py"
    if not path.is_file():
        return None
    try:
        spec = importlib.util.spec_from_file_location("factory_cost", path)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        return module.cost_block(started_at, finished_at)
    except Exception as error:  # noqa: BLE001 - the cost block must never fail the gate.
        return {"error": f"{type(error).__name__}: {error}"}


def default_tracker(task, body):
    import factory

    return factory.request("POST", f"{factory.API}/issues/{task}/comments", {"body": body})


def print_other_workloads(workloads):
    """Workload A has its own lines above. The others (B) are named in every line, and a skipped B says why."""
    for name, entry in workloads.items():
        if name == "a":
            continue
        if entry["verdict"] == "not_measured":
            print(f"PERF NOTE: workload {name} not measured: {entry['reason']}")
        elif entry["verdict"] == "warn":
            print(f"PERF WARNING: workload {name}: head is slower than base by {entry['slowdown_percent']:+.2f}%")


def print_stand_in(results):
    """One line, before the stage table, when a claude stand-in reviewed any change in `results`."""
    if any(n == "review" and r.detail and r.detail.get("second_review_owed") for n, r in results):
        print(review.STAND_IN_LINE)


def print_summary(results, tier):
    print_stand_in(results)
    for name, result in results:
        if name == "perf" and (result.status != SKIPPED or result.detail):  # The numbers come first.
            print(perf_line(result))
            if result.detail and result.detail["verdict"] == "warn":
                print(f"PERF WARNING: head is slower than base by {result.detail['percent']:+.2f}% "
                      f"(warn above {result.detail['warn_percent']:.0f}%, fail above "
                      f"{result.detail['fail_percent']:.0f}%)")
            print_other_workloads(result.detail.get("workloads", {}) if result.detail else {})
    print(f"tier: {tier}")
    for name, result in results:
        print(f"  {name:<13}{result.status:<10}{result.seconds:8.1f}s{package_note(name, result)}")
    not_built = [name for name, r in results if r.status == NOT_BUILT]
    if not_built:
        print("not built (do not block): " + ", ".join(not_built))
    for name, result in results:
        notes = review.format_notes(result.detail["findings"]) if name == "review" and result.detail else ""
        if notes:
            print(notes)


def run_gates(ctx, gates, results):
    """Run gates in order, stopping at the first failure. Returns the failing (name, result) or None."""
    for gate in gates:
        if not gate.applies(ctx.changed, ctx.tier):
            if ctx.tier == "code":
                results.append((gate.name, GateResult(SKIPPED, 0.0, "", "")))
            continue
        result = gate.run(ctx)
        results.append((gate.name, result))
        if result.status == FAIL:
            return gate.name, result
    return None


def tree_problem(runner, root):
    """Why the working tree is not fit for the gates, or None. Shared by `commit` and `batch`."""
    if git_out(runner, root, "diff", "--name-only")[1].split():
        return "tracked files have unstaged changes; stage or discard them (the gates test what is committed)"
    # An untracked file is in the tree that the gates test but not in the commit, so a change
    # that forgets `git add` on a new file would pass here and break after it lands.
    # A saved Droid result (results/droid/) is exempt: a failed review leaves one on disk for cost
    # accounting, and it is staged only by a passing gate.
    untracked = [p for p in git_out(runner, root, "ls-files", "--others", "--exclude-standard")[1].split()
                 if not p.startswith("results/droid/")]
    if untracked:
        return f"untracked files; add or ignore them: {untracked[:5]}"
    return None


def commit_command(args, root, runner, gates=None, tracker=default_tracker, clock=time.monotonic):
    gates = GATES if gates is None else gates
    only = set(args.only.split(",")) if args.only else None
    if only is not None:
        unknown = only - {g.name for g in gates}
        if unknown or not args.dry_run:
            print(f"--only needs --dry-run and known gate names (unknown: {sorted(unknown)})", file=sys.stderr)
            return 2
        gates = [g for g in gates if g.name in only]
    code, staged = git_out(runner, root, "diff", "--cached", "--name-only")
    changed = staged.split()
    if code != 0 or not changed:
        print("nothing is staged", file=sys.stderr)
        return 2
    problem = tree_problem(runner, root)
    if problem:
        print(problem, file=sys.stderr)
        return 2
    tier = tier_of(changed)
    started = utc_now()
    began = clock()
    ctx = Context(root, runner, changed, tier, clock, args.task)
    results = []
    failed = run_gates(ctx, gates, results)
    print_summary(results, tier)
    if failed:
        print(f"GATE FAILED: {failed[0]}")
        print_failures(failed[1])
        print(failed[1].output_tail)
        return 1
    if args.dry_run:
        return 0
    return record_and_commit(args, root, runner, tracker, tier, changed, results, started, clock() - began)


def record_and_commit(args, root, runner, tracker, tier, changed, results, started, seconds_total, extra=None):
    stat = diff_stat(runner, root)  # Before the record is staged.
    parent = git_out(runner, root, "rev-parse", "HEAD")[1].strip()
    finished = utc_now()
    record = {
        "task": args.task,
        "message": args.message,
        "parent": parent,
        "tier": tier,
        "changed_paths": changed,
        "gates": [
            {"name": n, "status": r.status, "seconds": round(r.seconds, 1), "command": r.command,
             **({"packages": r.detail} if n.startswith("test-") and r.detail else {}),
             **(r.failures or {})}
            for n, r in results
        ],
        "seconds_total": round(seconds_total, 1),
        "started_at": iso(started),
        "finished_at": iso(finished),
        "diff_stat": stat,
        # NOTE: the cost window runs from the parent commit to now, not over the gate run alone,
        # because the agent work for a task happens before the gate starts. Every dollar lands
        # in exactly one record; work that ran in parallel for another task is counted here too.
        "cost": cost_block(root, parent_time(runner, root), iso(finished)),
        "review": next((r.detail for n, r in results if n == "review" and r.detail), None),
        "perf": next((r.detail for n, r in results if n == "perf" and r.detail), None),
    }
    record.update(extra or {})
    relative = f"results/gates/{started.strftime('%Y%m%dT%H%M%SZ')}-task{args.task}.json"
    path = Path(root) / relative
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(record, indent=2) + "\n")
    droid_files = [r.detail["droid_file"] for n, r in results if n == "review" and r.detail]
    runner(["git", "add", relative, *droid_files], timeout=120, cwd=root)
    done = runner(["git", "commit", "-m", args.message], timeout=300, cwd=root, env={"IDB_GATE_COMMIT": "1"})
    if done.code != 0:
        runner(["git", "rm", "--cached", "-q", "-f", relative, *droid_files], timeout=120, cwd=root)
        path.unlink()
        print("git commit failed:\n" + tail_of(done.output), file=sys.stderr)
        return 2
    sha = git_out(runner, root, "rev-parse", "HEAD")[1].strip()
    print(f"committed {sha} ({relative})")
    lines = [f"Commit {sha}", f"Tier: {tier}"]
    lines += [f"- {n}: {r.status} ({r.seconds:.1f} s){package_note(n, r)}" for n, r in results]
    lines.append(f"Total: {seconds_total:.1f} s")
    if "batch" in record:
        lines.append(f"Batch: tasks {record['batch']['tasks']}, position {record['batch']['position']}")
    try:
        tracker(args.task, "\n".join(lines))
    except Exception as error:  # noqa: BLE001 - a tracker failure must not undo the commit.
        print(f"warning: tracker comment on task {args.task} failed: {error}", file=sys.stderr)
    return 0


BATCH_MAX = 4
BATCH_KEYS = {"task", "branch", "message"}


def load_plan(path):
    """The plan as a list of items, or (None, reason). Refuses a bad shape before git is touched."""
    try:
        plan = json.loads(Path(path).read_text())
    except (OSError, ValueError) as error:
        return None, f"cannot read the plan {path}: {error}"
    shaped = (
        isinstance(plan, list)
        and all(isinstance(i, dict) and set(i) == BATCH_KEYS for i in plan)
        and all(type(i["task"]) is int and isinstance(i["branch"], str) and isinstance(i["message"], str)
                for i in plan)
    )
    if not shaped or not plan:
        return None, 'the plan is a list of {"task": int, "branch": str, "message": str}'
    if len(plan) > BATCH_MAX:
        return None, f"a batch holds at most {BATCH_MAX} changes"
    if any("\n" in i["message"] for i in plan):
        return None, "each message must be one line"
    if len({i["task"] for i in plan}) < len(plan) or len({i["branch"] for i in plan}) < len(plan):
        return None, "a task or branch appears twice"
    return plan, None


def restore(runner, root, start):
    """Back to the start commit with a clean index. Untracked results/droid files may remain."""
    runner(["git", "reset", "--hard", start], timeout=120, cwd=root)


def staged_paths(runner, root):
    return git_out(runner, root, "diff", "--cached", "--name-only")[1].split()


def batch_rehearse(root, runner, gates, plan, start):
    """Phase 1: squash each branch onto the one before it, review it, and commit it provisionally.

    Returns ([(changed, tier, review_result_or_None)], exit_code). The exit code is None on success.
    """
    review_gate = next((g for g in gates if g.name == "review"), None)
    items = []
    for item in plan:
        task, branch = item["task"], item["branch"]
        merged = runner(["git", "merge", "--squash", branch], timeout=300, cwd=root)
        if merged.code != 0:
            restore(runner, root, start)
            print(f"BATCH FAILED: merge of {branch} (task {task})")
            print(tail_of(merged.output))
            return items, 1
        changed = staged_paths(runner, root)
        if not changed:
            restore(runner, root, start)
            print(f"nothing is staged after the merge of {branch} (task {task})", file=sys.stderr)
            return items, 2
        tier, reviewed = tier_of(changed), None
        if review_gate and tier == "code" and review_gate.applies(changed, tier):
            reviewed = review_gate.run(Context(root, runner, changed, tier, task=task))
            if reviewed.status == FAIL:
                restore(runner, root, start)
                print(f"BATCH FAILED: review (task {task})")
                print(reviewed.output_tail)
                return items, 1
        done = runner(["git", "commit", "-m", f"batch rehearsal: task {task}"], timeout=300, cwd=root,
                      env={"IDB_GATE_COMMIT": "1"})
        if done.code != 0:
            restore(runner, root, start)
            print(f"git commit failed (task {task}):\n" + tail_of(done.output), file=sys.stderr)
            return items, 2
        items.append((changed, tier, reviewed))
    return items, None


def batch_land(args, root, runner, tracker, plan, items, shared, started, shared_seconds, tested_tree, start):
    """Phase 3: replay each branch from the start commit and commit it with its own record."""
    tasks = [i["task"] for i in plan]
    for position, (item, (changed, tier, reviewed)) in enumerate(zip(plan, items), start=1):
        task, branch = item["task"], item["branch"]
        merged = runner(["git", "merge", "--squash", branch], timeout=300, cwd=root)
        if merged.code != 0 or staged_paths(runner, root) != changed:
            print(f"BATCH FAILED: replay of {branch} (task {task}) did not match the rehearsal", file=sys.stderr)
            return 2
        mine = argparse.Namespace(task=task, message=item["message"])
        results = ([("review", reviewed)] if reviewed else []) + shared
        seconds = (reviewed.seconds if reviewed else 0.0) + shared_seconds
        batch = {"tasks": tasks, "tested_tree": tested_tree, "position": position}
        code = record_and_commit(mine, root, runner, tracker, tier, changed, results, started, seconds,
                                 extra={"batch": batch})
        if code != 0:
            print(f"BATCH FAILED: commit of {branch} (task {task})", file=sys.stderr)
            return 2
    return 0


def batch_command(args, root, runner, gates=None, tracker=default_tracker, clock=time.monotonic):
    """Run the slow gates once for up to four independent changes; each lands as its own commit.

    NOTE: the cost window of every item after the first starts at its parent commit, which is
    seconds old, so the batch's cost lands mostly in the first record.
    """
    gates = GATES if gates is None else gates
    plan, problem = load_plan(args.plan)
    problem = problem or ("something is staged; a batch starts from a clean index"
                          if staged_paths(runner, root) else tree_problem(runner, root))
    if problem:
        print(problem, file=sys.stderr)
        return 2
    start = git_out(runner, root, "rev-parse", "HEAD")[1].strip()
    started = utc_now()
    items, code = batch_rehearse(root, runner, gates, plan, start)
    if code:
        return code
    # One staged change for the shared gates, as if the whole batch were a single change.
    runner(["git", "reset", "--soft", start], timeout=120, cwd=root)
    changed = staged_paths(runner, root)
    if not changed:
        restore(runner, root, start)
        print("the batch changes nothing", file=sys.stderr)
        return 2
    tier, results, began = tier_of(changed), [], clock()
    failed = run_gates(Context(root, runner, changed, tier, clock, None),
                       [g for g in gates if g.name != "review"], results)
    print_stand_in([("review", reviewed) for _, _, reviewed in items if reviewed])  # Once per batch.
    print_summary(results, tier)
    if failed:
        restore(runner, root, start)
        print(f"BATCH FAILED: {failed[0]}")
        print_failures(failed[1])
        print(failed[1].output_tail)
        return 1
    shared_seconds = clock() - began
    if args.dry_run:
        restore(runner, root, start)
        return 0
    tested_tree = git_out(runner, root, "write-tree")[1].strip()
    runner(["git", "reset", "--hard", start], timeout=120, cwd=root)
    code = batch_land(args, root, runner, tracker, plan, items, results, started, shared_seconds,
                      tested_tree, start)
    # Records live under results/, which the tested tree never had.
    same = runner(["git", "diff", "--quiet", tested_tree, "HEAD", "--", ".", ":(exclude)results"],
                  timeout=120, cwd=root).code == 0
    if code == 0 and not same:
        print("BATCH FAILED: the committed tree differs from the tested tree", file=sys.stderr)
        code = 2
    if code != 0:
        restore(runner, root, start)
    return code


def main(argv=None, runner=default_runner, root=None, gates=None, tracker=default_tracker):
    parser = argparse.ArgumentParser(prog="gate.py")
    sub = parser.add_subparsers(dest="command", required=True)
    commit = sub.add_parser("commit")
    commit.add_argument("--task", type=int, required=True)
    commit.add_argument("-m", "--message", required=True)
    commit.add_argument("--dry-run", action="store_true")
    commit.add_argument("--only")
    batch = sub.add_parser("batch")
    batch.add_argument("--plan", required=True)
    batch.add_argument("--dry-run", action="store_true")
    sub.add_parser("install-hook")
    try:
        args = parser.parse_args(argv)
    except SystemExit as exit_:
        return 2 if exit_.code else 0
    if root is None:
        code, out = git_out(runner, os.getcwd(), "rev-parse", "--show-toplevel")
        if code != 0:
            print("not inside a git repository", file=sys.stderr)
            return 2
        root = out.strip()
    if args.command == "install-hook":
        done = runner(["git", "config", "core.hooksPath", "scripts/factory/hooks"], timeout=60, cwd=root)
        return 0 if done.code == 0 else 2
    if args.command == "batch":
        return batch_command(args, root, runner, gates, tracker)
    if "\n" in args.message:
        print("the message must be one line", file=sys.stderr)
        return 2
    return commit_command(args, root, runner, gates, tracker)


if __name__ == "__main__":
    sys.exit(main())
