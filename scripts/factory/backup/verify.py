#!/usr/bin/env python3
"""Compare an export file with the live tracker; exit non-zero and name every mismatch."""
import json
import sys

from export import fetch_issue_record, list_all

COUNT_NAMES = ["issues", "comments", "labels", "milestones", "dependencies", "attachments"]


def count_tracker(tracker):
    issues = tracker["issues"]
    return {
        "issues": len(issues),
        "comments": sum(len(i["comments"]) for i in issues),
        "labels": len(tracker["labels"]),
        "milestones": len(tracker["milestones"]),
        "dependencies": sum(len(i["blocked_by"]) for i in issues),
        "attachments": sum(len(i["attachments"]) for i in issues),
    }


def compare_counts(file_counts, live_counts):
    assert set(file_counts) == set(live_counts) == set(COUNT_NAMES)
    return [
        f"{name}: file has {file_counts[name]}, live has {live_counts[name]}"
        for name in COUNT_NAMES
        if file_counts[name] != live_counts[name]
    ]


def missing_numbers(file_numbers, highest_live, pull_numbers):
    """Every number from 1 to the highest live issue must be an exported issue or a pull request.

    Issues and pull requests share one number space, so a pull request number is a legitimate gap.
    """
    assert highest_live >= 0
    present = set(file_numbers) | set(pull_numbers)
    return [n for n in range(1, highest_live + 1) if n not in present]


def main():
    assert len(sys.argv) == 2, "usage: verify.py FILE"
    with open(sys.argv[1]) as handle:
        tracker = json.load(handle)

    # Reusing the export record builder keeps live and file counts defined the same way.
    live_records = [fetch_issue_record(issue) for issue in list_all("issues?state=all&type=issues")]
    live = {
        "issues": live_records,
        "labels": list_all("labels"),
        "milestones": list_all("milestones?state=all"),
    }
    live_counts = count_tracker(live)

    problems = compare_counts(count_tracker(tracker), live_counts)
    highest = max((r["number"] for r in live_records), default=0)
    problems += [
        f"issue #{n} is missing from the file"
        for n in missing_numbers(
            [i["number"] for i in tracker["issues"]],
            highest,
            [p["number"] for p in list_all("pulls?state=all")],
        )
    ]
    for problem in problems:
        print("MISMATCH", problem, file=sys.stderr)
    if problems:
        sys.exit(1)
    print("ok", live_counts)


if __name__ == "__main__":
    main()
