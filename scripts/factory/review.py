#!/usr/bin/env python3
"""The blind review gate: a model from a different vendor reads the staged change (standard library only).

The reviewer sees the staged diff, the task title and body, and a read-only snapshot of the staged
tree. It does not see the author's reasoning, the commit message, or any other gate result.
This module has no import of gate.py: gate.py passes in the runner and the snapshot path.
"""
import datetime
import json
import os
import re
import shutil
import tempfile
from pathlib import Path

# The authors are Claude models. A different vendor's model gives a more independent read.
REVIEW_MODEL_DEFAULT = "gpt-6.2-sol"
MODEL_ENV = "IDB_REVIEW_MODEL"  # Droid backend only; the claude backend ignores it.
# NOTE: owner decision 2026-12-16, tracker task 253: when Droid is out of weekly quota, set this to
# "claude" and the claude program stands in; every claude review is marked second_review_owed.
# Restored to "droid" on 2026-12-16 (owner approval, task 253); Droid ran out again after two
# reviews the same day (HTTP 402), so the stand-in is back, as the owner approved for that case.
REVIEW_BACKEND = "claude"
CLAUDE_REVIEW_MODEL = "claude-opus-5-5"
STAND_IN_LINE = "REVIEW STAND-IN: Claude Opus reviewed this change; a Droid review is owed after the quota reset"
TIMEOUT_S = 900
ATTEMPTS_MAX = 2  # One try and one retry.
DIFF_BYTES_MAX = 400_000  # Past this the diff is cut and the reviewer is told to read the files.
# Read and search tools only. The `droid exec` default autonomy is read-only as well.
TOOLS = "Read,Grep,Glob,LS"
CLAUDE_TOOLS = "Read,Grep,Glob"
PROMPT_PATH = Path(__file__).with_name("review_prompt.md")
SEVERITIES = ("blocker", "major", "minor", "note")  # A note is a defect outside the change.
TASK_UNAVAILABLE = "task text unavailable"


def review_model(env=None):
    if REVIEW_BACKEND == "claude":
        return CLAUDE_REVIEW_MODEL  # IDB_REVIEW_MODEL is ignored here: the stand-in model is fixed.
    return (env if env is not None else os.environ).get(MODEL_ENV) or REVIEW_MODEL_DEFAULT


def command_label():
    return "claude -p (blind review)" if REVIEW_BACKEND == "claude" else "droid exec (blind review)"


def default_get(task):
    import factory

    return factory.request("GET", f"{factory.API}/issues/{task}")


def task_text(task, get=None):
    """Title and body of the tracker task, or a fixed note when the tracker cannot answer."""
    try:
        issue = (get or default_get)(task)
        return f"# {issue['title']}\n\n{issue.get('body') or ''}"
    except Exception:  # noqa: BLE001 - an unreachable tracker must not block the review.
        return TASK_UNAVAILABLE


def build_prompt(task_body, diff):
    note = ""
    if len(diff) > DIFF_BYTES_MAX:
        diff = diff[:DIFF_BYTES_MAX]
        note = "\n[diff cut here: read the changed files in the snapshot for the rest]\n"
    return f"{PROMPT_PATH.read_text()}\n---\nTASK\n\n{task_body}\n\n---\nDIFF\n\n{diff}{note}"


def parse_droid(output):
    """The wrapper object printed by `droid exec -o json`. Tolerates noise before or after it."""
    for text in [output] + output.strip().splitlines()[::-1]:
        try:
            value = json.loads(text)
        except ValueError:
            continue
        if isinstance(value, dict) and "result" in value:
            return value
    raise ValueError("no droid result object in the output")


def parse_answer(text):
    """The verdict object inside the model's answer, with a fenced code block tolerated."""
    fenced = re.search(r"```(?:json)?\s*(\{.*\})\s*```", text, re.S)
    body = fenced.group(1) if fenced else text[text.find("{"): text.rfind("}") + 1]
    answer = json.loads(body)
    if answer.get("verdict") not in ("pass", "block") or not isinstance(answer.get("findings"), list):
        raise ValueError("answer lacks a verdict or a findings list")
    for finding in answer["findings"]:
        if not isinstance(finding, dict) or finding.get("severity") not in SEVERITIES:
            raise ValueError("finding has no valid severity")
    # A note never justifies a block, so a block needs a finding that is in the change.
    if answer["verdict"] == "block" and not any(
        f["severity"] in ("blocker", "major") for f in answer["findings"]
    ):
        raise ValueError("block verdict without a blocker or major finding")
    return answer


def parse_claude(output):
    """The wrapper object printed by `claude -p --output-format json`. Tolerates noise around it."""
    wrapper = parse_droid(output)
    if wrapper.get("type") != "result":
        raise ValueError("no claude result object in the output")
    return wrapper


def format_finding(f):
    lines = [f"- [{f['severity']}] {f.get('file')}:{f.get('line')} {f.get('summary')}"]
    if f.get("failure_scenario"):
        lines.append(f"    scenario: {f['failure_scenario']}")
    return lines


def format_findings(answer):
    lines = [f"review verdict: {answer['verdict']}"]
    for f in answer["findings"]:
        if f["severity"] != "note":
            lines += format_finding(f)
    return "\n".join(lines)


def format_notes(findings):
    """The notes under their own heading, or "" when there are none."""
    notes = [line for f in findings if f["severity"] == "note" for line in format_finding(f)]
    return "\n".join(["notes (outside the change, not blocking):"] + notes) if notes else ""


def blocks(answer):
    return answer["verdict"] == "block" or any(f["severity"] == "blocker" for f in answer["findings"])


def droid_argv(model, prompt_file, work):
    return ["droid", "exec", "-o", "json", "-m", model, "--only-tools", TOOLS,
            "-f", str(prompt_file), "--cwd", str(work)]


def claude_argv(model):
    """Read and search tools only; --tools removes the others, dontAsk denies anything unlisted.

    --safe-mode keeps the user's CLAUDE.md, memory, skills, hooks and MCP servers out of the
    review. (--bare would too, but it refuses the login and needs an API key.) The prompt goes in
    on stdin: it can be 400 kB, over the 128 kB limit of one argument.
    """
    return ["claude", "-p", "--model", model, "--output-format", "json", "--safe-mode",
            "--tools", CLAUDE_TOOLS, "--allowedTools", CLAUDE_TOOLS,
            "--permission-mode", "dontAsk", "--no-session-persistence"]


def utc_iso(moment):
    return moment.strftime("%Y-%m-%dT%H:%M:%SZ")


def attempt(runner, model, prompt_file, work):
    """One reviewer run. Returns (wrapper object or None, answer or None, started_at, finished_at)."""
    started = datetime.datetime.now(datetime.timezone.utc)
    if REVIEW_BACKEND == "claude":
        done = runner(claude_argv(model), timeout=TIMEOUT_S, cwd=work, stdin=Path(prompt_file).read_text())
        parse = parse_claude
    else:
        done = runner(droid_argv(model, prompt_file, work), timeout=TIMEOUT_S, cwd=work)
        parse = parse_droid
    finished = datetime.datetime.now(datetime.timezone.utc)
    if done.timed_out or done.code != 0:
        return None, None, started, finished
    try:
        droid = parse(done.output)
    except ValueError:
        return None, None, started, finished
    if droid.get("is_error"):
        return droid, None, started, finished
    try:
        return droid, parse_answer(str(droid["result"])), started, finished
    except ValueError:
        return droid, None, started, finished


def save_wrapper(root, relative, model, task, droid, started, finished):
    path = Path(root) / relative
    path.parent.mkdir(parents=True, exist_ok=True)
    # NOTE: a claude wrapper is stored under "droid" too: its usage block has the token fields
    # cost.py reads, so the cost summary needs no change (the credits count as 0).
    record = {"started_at": utc_iso(started), "finished_at": utc_iso(finished),
              "model": model, "task": task, "kind": "review", "droid": droid}
    if REVIEW_BACKEND == "claude":
        record.update(backend="claude", second_review_owed=True)
    path.write_text(json.dumps(record, indent=2) + "\n")


def review_change(runner, root, task, work, get=None, env=None):
    """Review the staged diff of `root` against the snapshot `work`.

    Returns {"status": "pass" | "fail", "output_tail": str, "detail": dict | None,
    "droid_file": relative path of the file to stage, or None}.
    """
    model = review_model(env)
    diff = runner(["git", "diff", "--cached"], timeout=120, cwd=root).output
    prompt_dir = tempfile.mkdtemp(prefix="idb-review-")
    prompt_file = Path(prompt_dir) / "prompt.md"
    prompt_file.write_text(build_prompt(task_text(task, get), diff))
    stamp = datetime.datetime.now(datetime.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    try:
        for number in range(1, ATTEMPTS_MAX + 1):
            droid, answer, started, finished = attempt(runner, model, prompt_file, work)
            relative = None
            if droid is not None:
                # NOTE: every attempt that returned a result is saved, a failed one too, because
                # it cost credits and cost.py reads this folder. Only the last file is staged,
                # and only when the gate passes; the others stay on disk, unstaged.
                suffix = "" if number == 1 else f"-{number}"
                relative = f"results/droid/{stamp}-task{task}-review{suffix}.json"
                save_wrapper(root, relative, model, task, droid, started, finished)
            if answer is not None:
                detail = {
                    "model": model, "verdict": answer["verdict"], "findings": answer["findings"],
                    "droid_file": relative,
                    "factory_credits": (droid.get("usage") or {}).get("factory_credits"),
                }
                if REVIEW_BACKEND == "claude":
                    usage = droid.get("usage") or {}
                    del detail["factory_credits"]
                    detail.update(backend="claude", second_review_owed=True,
                                  usd=droid.get("total_cost_usd"),
                                  input_tokens=usage.get("input_tokens"),
                                  output_tokens=usage.get("output_tokens"))
                failed = blocks(answer)
                return {"status": "fail" if failed else "pass",
                        "output_tail": format_findings(answer) if failed else "",
                        "detail": detail, "droid_file": relative}
        return {"status": "fail", "output_tail": "review unavailable", "detail": None, "droid_file": None}
    finally:
        shutil.rmtree(prompt_dir, ignore_errors=True)
