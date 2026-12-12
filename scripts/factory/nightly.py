#!/usr/bin/env python3
"""Nightly job: run the slow suites, store results, keep `[nightly]` tracker tasks in step.

Uses no AI model. Standard library only. Exit 0 when the job ran (whatever the results), 2 on a
setup error.
"""
import argparse
import datetime
import json
import os
import re
import signal
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import factory  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
RESULTS_DIR = ROOT / "results" / "nightly"
# NOTE: this checkout is owned by the job alone. It is reset and cleaned on every run, so nothing
# in it may be kept. The job never runs in the owner's working checkout.
CACHE_DIR = Path.home() / ".cache" / "idb-nightly"
CHECKOUT_DIR = CACHE_DIR / "checkout"
TARGET_DIR = CACHE_DIR / "target"
GIT_TIMEOUT_SECONDS = 300
EVIDENCE_LINES = 60
SEED_LINES_MAX = 10
SUITE_TIMEOUT_SECONDS = 4 * 3600
ELLE_TIMEOUT_SECONDS = 3600
TEETH_TIMEOUT_SECONDS = 3600
ELLE_REPEATS_MAX = 50  # Bounds the repeat loop against a typo.
NIGHTS_MAX = 60  # History scan bound; far above any streak setting.
TEETH_MEANING = {0: "caught (guard went red)", 1: "NOT caught (guard stayed green)",
                 2: "setup error (patch missing, dirty tree, or patch does not compile)",
                 3: "HANG (guard exceeded its limit)"}

# NOTE: `soak-it` skips the Elle generators (the `elle` suite runs them and checks their verdicts)
# and `q37_shrink_protocol` (an investigation protocol that prints a table and asserts nothing).
# That leaves `dst_crash_at_every_lsn_soak` as the only ignored `it` test that runs here, so
# there is no separate `crash-sweep` key: it would run the same test twice.
# `soak-stress` skips nothing: every ignored stress test is a pass/fail soak (Q-40 is fixed).
# `shuttle-long` skips `shuttle_q35_replay`, a debugging replay of a pre-fix schedule that is
# documented to diverge on current code.
CARGO = ["cargo", "test", "--release"]
SUITE_COMMANDS = {
    "soak-it": CARGO + ["--test", "it", "-j", "2", "--", "--ignored",
                        "--skip", "elle_generate_", "--skip", "q37_shrink_protocol"],
    "soak-stress": CARGO + ["--test", "stress", "-j", "2", "--", "--ignored"],
    "shuttle-long": CARGO + ["--features", "shuttle", "--test", "it", "shuttle", "-j", "2", "--",
                             "--include-ignored", "--skip", "shuttle_q35_replay"],
}
SUITES = ["elle", "soak-it", "soak-stress", "shuttle-long", "teeth"]
FAILED_TEST = re.compile(r"^test (\S+) \.\.\. FAILED\s*$", re.MULTILINE)
SEED_LINE = re.compile(r"seed", re.IGNORECASE)


class SetupError(Exception):
    pass


def run_git(arguments):
    """Run git; return (exit_code, output)."""
    done = subprocess.run(["git", *arguments], capture_output=True, text=True,
                          timeout=GIT_TIMEOUT_SECONDS)
    return done.returncode, done.stdout + done.stderr


def prepare_checkout(repo, checkout):
    """Create or refresh the job's own checkout at `main`; return the commit sha it holds."""
    checkout = Path(checkout)
    if checkout.exists():
        steps = [["-C", str(checkout), "reset", "--hard"],
                 ["-C", str(checkout), "clean", "-fd"],
                 ["-C", str(checkout), "checkout", "--detach", "main"]]
    else:
        checkout.parent.mkdir(parents=True, exist_ok=True)
        steps = [["-C", str(repo), "worktree", "add", "--detach", str(checkout), "main"]]
    for step in steps:
        code, output = run_git(step)
        if code != 0:
            raise SetupError(f"git {' '.join(step)} failed: {output.strip()}")
    code, output = run_git(["-C", str(checkout), "rev-parse", "HEAD"])
    sha = output.strip()
    if code != 0 or not re.fullmatch(r"[0-9a-f]{40}", sha):
        raise SetupError(f"cannot read the checkout commit: {output.strip()}")
    return sha


def run_command(command, timeout):
    """Run a command in the job's checkout; return (exit_code, output, seconds, timed_out)."""
    assert timeout > 0
    env = dict(os.environ, CARGO_BUILD_JOBS="2", CARGO_TARGET_DIR=str(TARGET_DIR))
    start = datetime.datetime.now()
    process = subprocess.Popen(command, cwd=CHECKOUT_DIR, env=env, text=True, errors="replace",
                               stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                               start_new_session=True)
    timed_out = False
    try:
        output, _ = process.communicate(timeout=timeout)
    except subprocess.TimeoutExpired:
        timed_out = True
        os.killpg(process.pid, signal.SIGKILL)
        output, _ = process.communicate()
    seconds = (datetime.datetime.now() - start).total_seconds()
    return process.returncode, output or "", seconds, timed_out


def evidence_of(output, note=""):
    """Last 60 lines, preceded by any lines that show seeds."""
    lines = output.splitlines()
    seeds = [line for line in lines if SEED_LINE.search(line)][-SEED_LINES_MAX:]
    parts = ([note] if note else []) + (["seeds:"] + seeds if seeds else []) + ["output tail:"]
    return "\n".join(parts + lines[-EVIDENCE_LINES:])


def result(key, status, seconds, command, evidence=""):
    assert status in ("green", "red")
    return {"key": key, "status": status, "seconds": round(seconds, 1),
            "command": " ".join(command), "evidence": evidence if status == "red" else ""}


def parse_failed_tests(output):
    """Names printed by cargo as `test <name> ... FAILED`, in order, without duplicates."""
    return list(dict.fromkeys(FAILED_TEST.findall(output)))


def run_cargo_suite(suite, command, timeout):
    code, output, seconds, timed_out = run_command(command, timeout)
    if timed_out:
        return [result(suite, "red", seconds, command, evidence_of(output, f"TIMEOUT after {timeout}s"))]
    if code == 0:
        return [result(suite, "green", seconds, command)]
    failed = parse_failed_tests(output)
    if not failed:
        return [result(suite, "red", seconds, command, evidence_of(output, f"exit code {code}, no failed test parsed"))]
    return [result(f"{suite}::{name}", "red", seconds, command, evidence_of(output)) for name in failed]


def run_elle(repeats, timeout=ELLE_TIMEOUT_SECONDS):
    command = ["scripts/elle_check.sh"]
    results = []
    for repeat in range(1, repeats + 1):
        code, output, seconds, timed_out = run_command(command, timeout)
        key = f"elle#{repeat}"
        if timed_out:
            results.append(result(key, "red", seconds, command, evidence_of(output, f"TIMEOUT after {timeout}s")))
        elif code != 0:
            results.append(result(key, "red", seconds, command, evidence_of(output, f"exit code {code}")))
        else:
            results.append(result(key, "green", seconds, command))
    return results


def read_guards(path):
    """Q-NN ids of every row of guards.tsv."""
    ids = [line.split("\t")[0] for line in Path(path).read_text().splitlines() if line.strip()]
    assert ids, f"{path} has no rows"
    return ids


def run_teeth(guard_ids, timeout=TEETH_TIMEOUT_SECONDS):
    results = []
    for guard_id in guard_ids:
        command = ["teeth/run.sh", guard_id]
        code, output, seconds, timed_out = run_command(command, timeout)
        key = f"teeth:{guard_id}"
        if timed_out:
            results.append(result(key, "red", seconds, command, evidence_of(output, f"TIMEOUT after {timeout}s")))
        elif code == 0:
            results.append(result(key, "green", seconds, command))
        else:
            meaning = TEETH_MEANING.get(code, f"unexpected exit code {code}")
            results.append(result(key, "red", seconds, command, evidence_of(output, f"teeth exit {code}: {meaning}")))
    return results


def run_suite(suite, elle_repeats):
    if suite == "elle":
        return run_elle(elle_repeats)
    if suite == "teeth":
        return run_teeth(read_guards(CHECKOUT_DIR / "teeth" / "guards.tsv"))
    return run_cargo_suite(suite, SUITE_COMMANDS[suite], SUITE_TIMEOUT_SECONDS)


def run_suites(suites, elle_repeats):
    """Run each suite; one suite raising or failing never stops the others."""
    by_suite = {}
    for suite in suites:
        try:
            by_suite[suite] = run_suite(suite, elle_repeats)
        except Exception as error:  # noqa: BLE001 - the job must go on to the next suite.
            by_suite[suite] = [result(suite, "red", 0, [suite], f"runner error: {error!r}")]
    return by_suite


def with_earlier_reds(path, results):
    """`results` plus every red result a rerun of the same date would otherwise erase.

    NOTE: a night that was ever red for a key stays red in the stored file. Without this, a green
    rerun of a red night would overwrite it, and close_if_green could count greens from before
    that red. The rerun's own status still drives the tracker through `by_suite`.
    """
    if not path.exists():
        return results
    now_red = {r["key"] for r in results if r["status"] == "red"}
    kept = [r for r in json.loads(path.read_text()) if r["status"] == "red" and r["key"] not in now_red]
    kept_keys = {r["key"] for r in kept}
    return [r for r in results if r["key"] not in kept_keys] + kept


def write_results(directory, date, by_suite, commit):
    directory.mkdir(parents=True, exist_ok=True)
    for suite, results in by_suite.items():
        path = directory / f"{suite}.json"
        path.write_text(json.dumps(with_earlier_reds(path, results), indent=2) + "\n")
    summary = {"date": date, "commit": commit,
               "suites": {s: {"green": sum(r["status"] == "green" for r in rs),
                              "red": sum(r["status"] == "red" for r in rs)} for s, rs in by_suite.items()},
               "red_keys": [r["key"] for rs in by_suite.values() for r in rs if r["status"] == "red"]}
    (directory / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    return summary


def suite_of(key):
    match = re.match(r"[a-z][a-z-]*", key)
    assert match, key
    return match.group(0)


def key_history(results_dir, key):
    """Status of `key` per stored night, newest first. A night is "green", "red" or "unknown".

    A per-test key (`suite::test`) is absent on a night when the test passed, so it counts green
    when that night's suite file exists and the suite itself did not go red as a whole.
    """
    nights = sorted((d for d in Path(results_dir).iterdir() if re.fullmatch(r"\d{4}-\d{2}-\d{2}", d.name)),
                    reverse=True)[:NIGHTS_MAX]
    suite_file = f"{suite_of(key)}.json"
    history = []
    for night in nights:
        path = night / suite_file
        if not path.exists():
            history.append("unknown")
            continue
        results = {r["key"]: r["status"] for r in json.loads(path.read_text())}
        if key in results:
            history.append(results[key])
        elif "::" in key and results.get(suite_of(key)) != "red":
            history.append("green")
        else:
            history.append("unknown")
    return history


def sync_tracker(by_suite, results_dir, tasks, streak, date):
    """Open or update a task per red result; close tasks whose key has been green long enough."""
    actions = []
    red = {r["key"]: r for rs in by_suite.values() for r in rs if r["status"] == "red"}
    for key, res in red.items():
        actions.append((key, factory.open_or_update_issue(key, res["evidence"], tasks, date=date)))
    for task in list(tasks):
        if task["state"] != "open" or not task["title"].startswith(factory.NIGHTLY_PREFIX):
            continue
        key = task["title"][len(factory.NIGHTLY_PREFIX):]
        if key in red or suite_of(key) not in by_suite:
            continue
        actions.append((key, factory.close_if_green(key, key_history(results_dir, key), tasks, streak)))
    return actions


def parse_args(argv):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--suites", default=",".join(SUITES))
    parser.add_argument("--elle-repeats", type=int, default=3)
    parser.add_argument("--no-tracker", action="store_true")
    parser.add_argument("--green-streak", type=int, default=factory.GREEN_STREAK_DEFAULT)
    parser.add_argument("--checkout", default=str(CHECKOUT_DIR))
    parser.add_argument("--date", default=datetime.date.today().isoformat())
    return parser.parse_args(argv)


def main(argv=None):
    args = parse_args(sys.argv[1:] if argv is None else argv)
    suites = [s for s in args.suites.split(",") if s]
    problems = [f"unknown suite {s}" for s in suites if s not in SUITES]
    if not re.fullmatch(r"\d{4}-\d{2}-\d{2}", args.date):
        problems.append(f"bad date {args.date}")
    if not 1 <= args.elle_repeats <= ELLE_REPEATS_MAX:
        problems.append("--elle-repeats out of range")
    if args.green_streak < 1:
        problems.append("--green-streak must be at least 1")
    if not suites:
        problems.append("no suites")
    if problems:
        print("setup error: " + "; ".join(problems), file=sys.stderr)
        return 2
    global CHECKOUT_DIR
    CHECKOUT_DIR = Path(args.checkout)
    try:
        commit = prepare_checkout(ROOT, CHECKOUT_DIR)
    except (SetupError, OSError, subprocess.SubprocessError) as error:
        print(f"setup error: {error}", file=sys.stderr)
        return 2
    by_suite = run_suites(suites, args.elle_repeats)
    summary = write_results(RESULTS_DIR / args.date, args.date, by_suite, commit)
    print(json.dumps(summary, indent=2))
    if not args.no_tracker:
        try:
            tasks = factory.fetch_nightly_tasks()
            for key, action in sync_tracker(by_suite, RESULTS_DIR, tasks, args.green_streak, args.date):
                print(f"tracker: {key}: {action}")
        except Exception as error:  # noqa: BLE001 - results are already stored; report and go on.
            print(f"tracker sync failed: {error!r}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
