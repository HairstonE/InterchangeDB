#!/usr/bin/env python3
"""Claim and dependency checks for the InterchangeDB task forge (standard library only)."""
import argparse
import json
import re
import subprocess
import sys
import datetime
import urllib.request
from pathlib import Path

API = "http://127.0.0.1:3000/api/v1/repos/erich/interchangedb"
TOKEN_PATH = Path.home() / ".config/interchangedb-factory/token"
IN_PROGRESS = "status/in-progress"
READY = "status/ready"
PAGE_SIZE = 50
PAGES_MAX = 100  # Bounds the fetch loop; 5000 issues is far beyond this repo.


def parse_claims(body):
    """Return the bullet paths under the `**Claims**` line of an issue body."""
    lines = body.splitlines()
    claims = []
    inside = False
    for index, line in enumerate(lines):
        if line.strip() == "**Claims**":
            inside = True
        elif inside:
            # A blank line followed by a bold heading ends the section.
            if line.strip() == "" and index + 1 < len(lines) and lines[index + 1].startswith("**"):
                break
            match = re.match(r"^\s*-\s+`([^`]+)`\s*$", line)
            if match:
                claims.append(match.group(1))
    return claims


def claims_overlap(first, second):
    """Equal paths overlap; a directory claim (trailing slash) overlaps everything beneath it."""
    assert first and second
    if first == second:
        return True
    return (first.endswith("/") and second.startswith(first)) or (
        second.endswith("/") and first.startswith(second)
    )


def is_blocked(task, tasks):
    by_number = {t["number"]: t for t in tasks}
    # A blocker missing from the list counts as open: refuse to start on unknown state.
    return any(by_number.get(n, {"state": "open"})["state"] != "closed" for n in task["blocked_by"])


def claim_conflicts(task, tasks):
    """Return (other_task, pairs) for every in-progress task whose claims overlap this task's."""
    assert isinstance(task["claims"], list) and task in tasks
    conflicts = []
    for other in tasks:
        # A closed task holds no claims, even if its in-progress label was never removed.
        if other["number"] == task["number"] or other["state"] != "open" or IN_PROGRESS not in other["labels"]:
            continue
        pairs = [(a, b) for a in task["claims"] for b in other["claims"] if claims_overlap(a, b)]
        if pairs:
            conflicts.append((other, pairs))
    return conflicts


def priority_rank(task):
    """P0 sorts first; a task with no priority label sorts last."""
    ranks = [int(label[-1]) for label in task["labels"] if re.fullmatch(r"priority/P\d", label)]
    assert len(ranks) <= 1, "the priority label group is exclusive"
    return ranks[0] if ranks else 9


def ready_tasks(tasks):
    """Ready tasks in the order an agent takes them: by priority, then oldest first."""
    ready = [
        t
        for t in tasks
        if t["state"] == "open"
        and IN_PROGRESS not in t["labels"]
        and not is_blocked(t, tasks)
        and not claim_conflicts(t, tasks)
    ]
    return sorted(ready, key=lambda t: (priority_rank(t), t["number"]))


def find_cycle(tasks):
    """Iterative DFS over blocked_by edges; return one cycle as a list of numbers, or None."""
    graph = {t["number"]: t["blocked_by"] for t in tasks}
    assert len(graph) == len(tasks), "duplicate task numbers"
    # Each edge is stepped once and each node popped once, so this bounds the loop.
    steps_max = len(graph) + sum(len(edges) for edges in graph.values()) + 1
    steps = 0
    done = set()
    for root in graph:
        if root in done:
            continue
        path = [root]
        stack = [iter(graph[root])]
        while stack:
            steps += 1
            assert steps <= steps_max, "DFS exceeded its edge bound"
            child = next(stack[-1], None)
            if child is None:
                done.add(path.pop())
                stack.pop()
            elif child in path:
                return path[path.index(child):] + [child]
            elif child not in done and child in graph:
                path.append(child)
                stack.append(iter(graph[child]))
    return None


def files_outside_claims(changed, claims):
    """A changed file is allowed when it equals a file claim or sits under a directory claim."""
    return [f for f in changed if not any(claims_overlap(f, c) for c in claims)]


def request(method, url, payload=None):
    token = TOKEN_PATH.read_text().strip()
    data = json.dumps(payload).encode() if payload is not None else None
    req = urllib.request.Request(url, data=data, method=method)
    req.add_header("Authorization", f"token {token}")
    req.add_header("Content-Type", "application/json")
    with urllib.request.urlopen(req, timeout=15) as response:
        return json.load(response)


NIGHTLY_PREFIX = "[nightly] "
NIGHTLY_SOURCE_LABEL = "source/nightly"
NIGHTLY_TRIAGE_LABEL = "status/triage"
GREEN_STREAK_DEFAULT = 3


def fetch_nightly_tasks():
    """Open tasks whose title starts with `[nightly] `, as {number, title, state, labels}."""
    tasks = []
    for page in range(1, PAGES_MAX + 1):
        batch = request("GET", f"{API}/issues?state=open&type=issues&limit={PAGE_SIZE}&page={page}")
        tasks += [
            {"number": i["number"], "title": i["title"], "state": i["state"],
             "labels": [label["name"] for label in i["labels"]]}
            for i in batch
            if i["title"].startswith(NIGHTLY_PREFIX)
        ]
        if len(batch) < PAGE_SIZE:
            break
    return tasks


def find_open_nightly_task(key, tasks):
    """Match on the exact title only, so a task without the prefix is never touched."""
    title = NIGHTLY_PREFIX + key
    matches = [t for t in tasks if t["title"] == title and t["state"] == "open"]
    assert len(matches) <= 1, f"duplicate open nightly tasks for {key}"
    return matches[0] if matches else None


def label_ids(names):
    """Map label names to ids; create `source/nightly` when missing. Never creates status labels."""
    labels = {label["name"]: label["id"] for label in request("GET", f"{API}/labels")}
    if NIGHTLY_SOURCE_LABEL not in labels:
        created = request("POST", f"{API}/labels", {"name": NIGHTLY_SOURCE_LABEL, "color": "#6a737d"})
        labels[NIGHTLY_SOURCE_LABEL] = created["id"]
    return [labels[name] for name in names]


def open_or_update_issue(key, evidence, tasks, date=None):
    """Open `[nightly] <key>` (source/nightly, status/triage), or comment on the open one."""
    assert key and evidence is not None
    date = date or datetime.date.today().isoformat()
    body = f"Nightly {date}\n\n```\n{evidence}\n```"
    existing = find_open_nightly_task(key, tasks)
    if existing:
        request("POST", f"{API}/issues/{existing['number']}/comments", {"body": body})
        return "commented"
    ids = label_ids([NIGHTLY_SOURCE_LABEL, NIGHTLY_TRIAGE_LABEL])
    created = request("POST", f"{API}/issues", {"title": NIGHTLY_PREFIX + key, "body": body, "labels": ids})
    tasks.append({"number": created["number"], "title": NIGHTLY_PREFIX + key, "state": "open",
                  "labels": [NIGHTLY_SOURCE_LABEL, NIGHTLY_TRIAGE_LABEL]})
    return "opened"


def close_if_green(key, history, tasks, streak=GREEN_STREAK_DEFAULT):
    """Close the open task after `streak` consecutive green nights; `history` is newest first."""
    assert streak >= 1
    existing = find_open_nightly_task(key, tasks)
    if not existing or len(history) < streak or any(h != "green" for h in history[:streak]):
        return "kept"
    request("POST", f"{API}/issues/{existing['number']}/comments", {"body": (
        f"Closing after {streak} consecutive green nights. One green run proves little: "
        "a real bug, Q-51, failed only about 1 run in 6.")})
    request("PATCH", f"{API}/issues/{existing['number']}", {"state": "closed"})
    existing["state"] = "closed"
    return "closed"


def fetch_tasks():
    issues = []
    for page in range(1, PAGES_MAX + 1):
        batch = request("GET", f"{API}/issues?state=all&type=issues&limit={PAGE_SIZE}&page={page}")
        issues += batch
        if len(batch) < PAGE_SIZE:
            break
    return [
        {
            "number": issue["number"],
            "title": issue["title"],
            "state": issue["state"],
            "labels": [label["name"] for label in issue["labels"]],
            "claims": parse_claims(issue["body"] or ""),
            "blocked_by": [d["number"] for d in request("GET", f"{API}/issues/{issue['number']}/dependencies")],
        }
        for issue in issues
    ]


def get_task(tasks, number):
    matches = [t for t in tasks if t["number"] == number]
    if not matches:
        sys.exit(f"task {number} not found")
    return matches[0]


def main():
    parser = argparse.ArgumentParser()
    sub = parser.add_subparsers(dest="command", required=True)
    sub.add_parser("ready")
    sub.add_parser("cycles")
    start = sub.add_parser("start")
    start.add_argument("number", type=int)
    check = sub.add_parser("check-diff")
    check.add_argument("number", type=int)
    check.add_argument("base")
    args = parser.parse_args()

    tasks = fetch_tasks()
    if args.command == "ready":
        for task in ready_tasks(tasks):
            print(f"P{priority_rank(task)}", task["number"], task["title"])
    elif args.command == "cycles":
        cycle = find_cycle(tasks)
        if cycle:
            sys.exit("cycle: " + " -> ".join(map(str, cycle)))
    elif args.command == "start":
        task = get_task(tasks, args.number)
        if is_blocked(task, tasks):
            sys.exit(f"task {task['number']} is blocked by {task['blocked_by']}")
        for other, pairs in claim_conflicts(task, tasks):
            sys.exit(f"task {task['number']} overlaps in-progress task {other['number']}: {pairs}")
        labels = {label["name"]: label["id"] for label in request("GET", f"{API}/labels")}
        request("POST", f"{API}/issues/{task['number']}/labels", {"labels": [labels[IN_PROGRESS]]})
        # Fetch again and back off on ANY overlapping in-progress task, whatever its number. A
        # lower-number-wins rule is unsafe: if 5 sets and checks before 3 sets, 5 keeps, and then 3
        # sees 5 but wins the tie-break, so both keep. With back-off on any conflict, each racer
        # checks after its own set, so both keeping would need each check to precede the other's
        # set, a cycle in time. Exact-simultaneous starts may both back off; the caller retries.
        tasks = fetch_tasks()
        conflicts = claim_conflicts(get_task(tasks, task["number"]), tasks)
        if conflicts:
            other, pairs = conflicts[0]
            # The status label group is exclusive on the server, so this replaces in-progress.
            request("POST", f"{API}/issues/{task['number']}/labels", {"labels": [labels[READY]]})
            sys.exit(f"task {task['number']} backed off: overlaps in-progress task {other['number']} over {pairs}")
    else:
        task = get_task(tasks, args.number)
        changed = subprocess.run(
            ["git", "diff", "--name-only", f"{args.base}...HEAD"],
            capture_output=True, text=True, check=True, timeout=60,
        ).stdout.split()
        outside = files_outside_claims(changed, task["claims"])
        if outside:
            sys.exit(f"outside the claims of task {task['number']}:\n" + "\n".join(outside))


if __name__ == "__main__":
    main()
