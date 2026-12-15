#!/usr/bin/env python3
"""Compare DoomBench frame time between two commits, interleaved (standard library only).

Each side is built in its own persistent git worktree under ~/.cache/idb-perf/ (base/ and head/),
so the second use is an incremental build. The two binaries then run alternately, base, head,
base, head, so that machine drift hits both sides alike.

NOTE: worktree, not `git archive`. An archive extract rewrites every file's mtime and cargo would
rebuild everything. `git read-tree -u --reset <tree>` in a worktree touches only files that changed.
Exit codes: 0 pass or WARN, 1 slower than the fail threshold, 2 could not measure (build or run failure),
3 the machine never became quiet (the load wait ran out, or every attempt ended busy and was discarded);
the JSON then has verdict `busy`. Nothing was measured, so the gate skips loudly.
"""
import argparse
import functools
import json
import shutil
import statistics
import sys
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import gate  # noqa: E402

# Measured 2026-12-13, 4-core laptop, no build running: 10 back-to-back runs of
# `doombench --preset default --planner rule-based --exec-model volcano --frames 300`.
# Per-run median of frame_ms_p50: min 41.41, median 42.29, max 43.55 ms, spread 5.1%, CV 1.3%.
# Measured 2026-12-13, main against main, 3 pairs x 100 frames (about 3.5 minutes per comparison):
# five clean runs gave slowdowns of +2.09, +1.87, -0.71, -0.62, -2.70 percent (load at end 1.5 to 2.3).
# Two disturbed runs gave -5.12 and -7.40 percent (load at end 6.0 and 4.4). A run whose load rose
# is not evidence, so it is discarded and repeated.
# Owner decision 2026-12-14: warn above BAND_PERCENT (5%), fail above BAND_PERCENT * FAIL_FACTOR (10%).
# gate.py reads both from the result file; this is the one place that sets them.
BAND_PERCENT = 5.0
FAIL_FACTOR = 2.0
LOAD_MAX = 3.0  # Measured quiet 1-minute load: 1.5 to 2.2.
PAIRS_MIN, PAIRS_MAX, PAIRS_DEFAULT = 1, 20, 5
FRAMES_MIN, FRAMES_MAX, FRAMES_DEFAULT = 1, 300, 100
LOAD_POLL_SECONDS = 20
LOAD_WAIT_SECONDS_MAX = 600
ATTEMPTS_MAX = 3
BUILD_TIMEOUT_S = 1200
RUN_TIMEOUT_S = 600
BUILD_JOBS = "2"
CACHE_DEFAULT = Path.home() / ".cache" / "idb-perf"
SIDES = ("base", "head")
WORKTREE = "WORKTREE"


EXIT_ERROR, EXIT_BUSY = 2, 3


class PerfError(Exception):
    """The measurement could not be made. Maps to exit 2, never to a pass."""


class BusyError(PerfError):
    """The machine never became quiet. Maps to exit 3 and a `busy` result file."""

    def __init__(self, message, load, waited_seconds):
        super().__init__(message)
        self.load, self.waited_seconds = load, waited_seconds


def median(values):
    if not values:
        raise PerfError("no timings to take a median of")
    return statistics.median(values)


def verdict(base_ms, head_ms, band=BAND_PERCENT, factor=FAIL_FACTOR):
    """Returns (slowdown_percent, 'pass' | 'warn' | 'fail')."""
    if not base_ms > 0 or head_ms < 0:
        raise PerfError(f"bad timings: base {base_ms}, head {head_ms}")
    slowdown = (head_ms - base_ms) / base_ms * 100
    if slowdown > band * factor:
        return slowdown, "fail"
    if slowdown > band:
        return slowdown, "warn"
    return slowdown, "pass"


def interleave(pairs):
    assert PAIRS_MIN <= pairs <= PAIRS_MAX
    return [side for _ in range(pairs) for side in SIDES]


def read_load(path="/proc/loadavg"):
    return float(Path(path).read_text().split()[0])


def wait_for_quiet(load_reader, sleeper, allow_busy, wait_seconds_max=LOAD_WAIT_SECONDS_MAX):
    """Wait until the load is at most LOAD_MAX, polling, for at most `wait_seconds_max`. Returns the load."""
    waited = 0
    load = highest = load_reader()
    while load > LOAD_MAX and not allow_busy:
        if waited >= wait_seconds_max:
            raise BusyError(f"machine is busy: highest 1-minute load {highest:.2f} is above {LOAD_MAX} after waiting "
                            f"{waited} s; use --allow-busy to override", highest, waited)
        sleeper(LOAD_POLL_SECONDS)
        waited += LOAD_POLL_SECONDS
        load = load_reader()
        highest = max(highest, load)
    return load


def check_args(pairs, frames):
    if not PAIRS_MIN <= pairs <= PAIRS_MAX:
        raise PerfError(f"--pairs must be {PAIRS_MIN} to {PAIRS_MAX}")
    if not FRAMES_MIN <= frames <= FRAMES_MAX:
        raise PerfError(f"--frames must be {FRAMES_MIN} to {FRAMES_MAX}")


def git(runner, cwd, *args):
    return runner(["git", *args], timeout=300, cwd=cwd)


def resolve_tree(runner, root, rev):
    """Returns (commit id or 'WORKTREE', tree id)."""
    if rev == WORKTREE:
        done = git(runner, root, "write-tree")
        label = WORKTREE
    else:
        done = git(runner, root, "rev-parse", "--verify", f"{rev}^{{tree}}")
        label = None
    if done.code != 0:
        raise PerfError(f"cannot resolve {rev}:\n{gate.tail_of(done.output)}")
    if label is None:
        commit = git(runner, root, "rev-parse", "--verify", f"{rev}^{{commit}}")
        label = commit.output.strip()
    return label, done.output.strip()


def remove_cached_worktree(runner, root, cache, side):
    """Delete one cached worktree. Only `<cache>/base` or `<cache>/head` is ever removed."""
    work = Path(cache) / side
    assert side in SIDES and work.parent == Path(cache) and work.name == side, f"refusing to remove {work}"
    shutil.rmtree(work, ignore_errors=True)
    git(runner, root, "worktree", "prune")


def build(runner, root, cache, side, tree):
    """Put `tree` in the persistent worktree `<cache>/<side>` and build doombench there. Returns the binary.

    A cached worktree that cannot be prepared (a stale index.lock after a power loss, say) is removed and
    made again once. A second failure is the normal error.
    """
    work = Path(cache) / side
    try:
        prepare_worktree(runner, root, work, tree)
    except PerfError:
        remove_cached_worktree(runner, root, cache, side)
        try:
            prepare_worktree(runner, root, work, tree)
        except PerfError as error:
            raise PerfError(f"{error}\nthe perf cache is disposable: remove {cache} and run again") from error
    return build_binary(runner, work)


def prepare_worktree(runner, root, work, tree):
    if not (work / ".git").exists():
        work.parent.mkdir(parents=True, exist_ok=True)
        git(runner, root, "worktree", "prune")
        added = git(runner, root, "worktree", "add", "--detach", "--force", str(work), "HEAD")
        if added.code != 0:
            raise PerfError(f"git worktree add failed:\n{gate.tail_of(added.output)}")
    read = git(runner, work, "read-tree", "-u", "--reset", tree)
    if read.code != 0:
        raise PerfError(f"git read-tree failed in {work}:\n{gate.tail_of(read.output)}")


def build_binary(runner, work):
    command = ["cargo", "build", "--release", "--bin", "doombench", "-j", BUILD_JOBS]
    done = runner(command, timeout=BUILD_TIMEOUT_S, cwd=str(work))
    if done.timed_out or done.code != 0:
        why = f"timed out after {BUILD_TIMEOUT_S} s" if done.timed_out else f"exit {done.code}"
        raise PerfError(f"build failed in {work} ({why}):\n{gate.tail_of(done.output)}")
    return work / "target" / "release" / "doombench"


def run_once(runner, binary, frames, json_path):
    """One doombench run. Returns its measurements (one per round)."""
    command = [str(binary), "--preset", "default", "--planner", "rule-based", "--exec-model", "volcano",
               "--frames", str(frames), "--json", str(json_path)]
    done = runner(command, timeout=RUN_TIMEOUT_S)
    if done.timed_out or done.code != 0:
        why = f"timed out after {RUN_TIMEOUT_S} s" if done.timed_out else f"exit {done.code}"
        raise PerfError(f"doombench failed ({why}):\n{gate.tail_of(done.output)}")
    try:
        measurements = json.loads(Path(json_path).read_text())["measurements"]
        rounds = [{key: m[key] for key in ("round", "frame_ms_p50", "frame_ms_p99", "frames_per_second", "seconds")}
                  for m in measurements]
    except (OSError, ValueError, KeyError, TypeError) as error:
        raise PerfError(f"doombench wrote no usable JSON: {error}") from error
    if not rounds:
        raise PerfError("doombench JSON has no measurements")
    return rounds


def summarize(runs, key):
    """Median of all rounds of all runs, and min and max of the per-run medians."""
    per_run = [median([r[key] for r in run["rounds"]]) for run in runs]
    return {"median": median([r[key] for run in runs for r in run["rounds"]]),
            "run_median_min": min(per_run), "run_median_max": max(per_run)}


def report(result):
    lines = [f"{'':6} {'p50 ms':>8} {'run-median min':>15} {'max':>8} {'fps':>7}"]
    for side in SIDES:
        s = result["summary"][side]
        lines.append(f"{side:6} {s['frame_ms_p50']['median']:8.2f} {s['frame_ms_p50']['run_median_min']:15.2f} "
                     f"{s['frame_ms_p50']['run_median_max']:8.2f} {s['frames_per_second']['median']:7.2f}")
    lines.append(f"slowdown {result['slowdown_percent']:+.2f}%  band {result['band_percent']:.1f}%  "
                 f"threshold {result['band_percent'] * result['fail_factor']:.1f}%  "
                 f"verdict {result['verdict'].upper()}" + ("  WARN" if result["verdict"] == "warn" else ""))
    return "\n".join(lines)


def write_new(path, result):
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    with open(path, "x") as handle:  # "x": never overwrite a result.
        json.dump(result, handle, indent=2)
        handle.write("\n")


def attempt_once(runner, binaries, pairs, frames, allow_busy, load_reader, sleeper, wait_seconds_max):
    """One whole interleaved comparison. Valid only if the load after every single run is at most LOAD_MAX.

    A burst in the middle would make a false regression, so the load is sampled after each run, and the
    last sample is the load at the end.
    """
    load_start = wait_for_quiet(load_reader, sleeper, allow_busy, wait_seconds_max)
    runs, load_samples = [], []
    with tempfile.TemporaryDirectory() as scratch:
        for index, side in enumerate(interleave(pairs)):
            rounds = run_once(runner, binaries[side], frames, Path(scratch) / f"run{index}.json")
            runs.append({"side": side, "rounds": rounds})
            load_samples.append(load_reader())
    return {"runs": runs, "load_start": load_start, "load_samples": load_samples, "load_end": load_samples[-1],
            "valid": allow_busy or max(load_samples) <= LOAD_MAX}


def measure(base, head, pairs, frames, out, allow_busy, runner, root, cache, load_reader, clock, sleeper,
            wait_seconds_max=LOAD_WAIT_SECONDS_MAX):
    """Raises BusyError after writing a `busy` result file; the gate searches those later."""
    try:
        return measure_once(base, head, pairs, frames, out, allow_busy, runner, root, cache, load_reader, clock,
                            sleeper, wait_seconds_max)
    except BusyError as error:
        if not Path(out).exists():  # The wait ran out before any attempt wrote a file.
            write_new(out, {"base": base, "head": head, "verdict": "busy", "load": error.load,
                            "waited_seconds": error.waited_seconds})
        raise


def measure_once(base, head, pairs, frames, out, allow_busy, runner, root, cache, load_reader, clock, sleeper,
                 wait_seconds_max):
    check_args(pairs, frames)
    if Path(out).exists():  # Fail before the minutes of measuring, not after.
        raise PerfError(f"{out} already exists; results are never overwritten")
    began = clock()
    wait_for_quiet(load_reader, sleeper, allow_busy, wait_seconds_max)
    ids, binaries = {}, {}
    for side, rev in zip(SIDES, (base, head)):
        ids[side], tree = resolve_tree(runner, root, rev)
        binaries[side] = build(runner, root, cache, side, tree)
    attempts, chosen = [], None
    for _ in range(ATTEMPTS_MAX):
        attempts.append(attempt_once(runner, binaries, pairs, frames, allow_busy, load_reader, sleeper, wait_seconds_max))
        if attempts[-1]["valid"]:
            chosen = len(attempts) - 1
            break
    result = {"base": ids["base"], "head": ids["head"], "pairs": pairs, "frames": frames,
              "band_percent": BAND_PERCENT, "fail_factor": FAIL_FACTOR, "attempts": attempts,
              "verdict_attempt": chosen, "total_seconds": clock() - began,
              "stamp_utc": datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")}
    if chosen is None:
        highest = max(sample for attempt in attempts for sample in attempt["load_samples"])
        result.update(verdict="busy", load=highest, load_start=attempts[0]["load_start"],
                      load_end=attempts[-1]["load_end"])
        write_new(out, result)
        raise BusyError(f"busy: a load sample was above the limit {LOAD_MAX} in all {ATTEMPTS_MAX} attempts "
                        f"(highest {highest:.2f}); wrote {out}", highest, 0)
    runs = attempts[chosen]["runs"]
    summary = {side: {key: summarize([r for r in runs if r["side"] == side], key)
                      for key in ("frame_ms_p50", "frames_per_second")} for side in SIDES}
    slowdown, status = verdict(summary["base"]["frame_ms_p50"]["median"], summary["head"]["frame_ms_p50"]["median"])
    result.update(runs=runs, summary=summary, slowdown_percent=slowdown, verdict=status,
                  load_start=attempts[chosen]["load_start"], load_end=attempts[chosen]["load_end"])
    write_new(out, result)
    print(report(result))
    print(f"perf: {status} in {result['total_seconds']:.0f}s (attempt {chosen + 1} of {len(attempts)}), wrote {out}")
    return 1 if status == "fail" else 0


# Children stay in perf.py's process group, so the gate's kill on a timeout reaches cargo and doombench.
CHILD_RUNNER = functools.partial(gate.default_runner, new_session=False)


def main(argv=None, runner=CHILD_RUNNER, root=None, cache=None, load_reader=read_load, clock=time.monotonic,
         sleeper=time.sleep):
    parser = argparse.ArgumentParser(prog="perf.py", description=__doc__.split("\n")[0])
    parser.add_argument("--base", required=True)
    parser.add_argument("--head", required=True, help=f"commit-ish or {WORKTREE} (the staged tree)")
    parser.add_argument("--pairs", type=int, default=PAIRS_DEFAULT)
    parser.add_argument("--frames", type=int, default=FRAMES_DEFAULT)
    parser.add_argument("--out")
    parser.add_argument("--allow-busy", action="store_true")
    parser.add_argument("--wait-seconds", type=int, default=LOAD_WAIT_SECONDS_MAX,
                        help="longest wait for a quiet machine (the gate passes a short one)")
    try:
        args = parser.parse_args(argv)
    except SystemExit as exit_:
        return 2 if exit_.code else 0
    try:
        if root is None:
            done = runner(["git", "rev-parse", "--show-toplevel"], timeout=60)
            if done.code != 0:
                raise PerfError("not inside a git repository")
            root = done.output.strip()
        out = args.out or str(Path(root) / "results" / "perf" /
                              (datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ") + ".json"))
        return measure(args.base, args.head, args.pairs, args.frames, out, args.allow_busy,
                       runner, root, cache or CACHE_DEFAULT, load_reader, clock, sleeper, args.wait_seconds)
    except BusyError as error:
        print(f"perf: busy: {error}", file=sys.stderr)
        return EXIT_BUSY
    except (PerfError, OSError) as error:  # OSError: exit 2, never a traceback with exit 1 (a regression).
        print(f"perf: error: {error}", file=sys.stderr)
        return EXIT_ERROR


if __name__ == "__main__":
    sys.exit(main())
