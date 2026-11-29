#!/usr/bin/env python3
"""Claim and dependency checks for the InterchangeDB task forge (standard library only)."""
import argparse
import json
import re
import subprocess
import sys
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
