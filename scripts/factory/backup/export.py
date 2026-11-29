#!/usr/bin/env python3
"""Export the whole task tracker through the Forgejo API into one JSON file (standard library only)."""
import base64
import json
import os
import sys
import urllib.request
from datetime import datetime
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
from factory import API, PAGE_SIZE, PAGES_MAX, TOKEN_PATH, request  # noqa: E402

KEEP_NEWEST = 30
FILE_PREFIX = "tracker-"
FILE_SUFFIX = ".json"


def list_all(path):
    """Page through a list endpoint with a bounded loop."""
    separator = "&" if "?" in path else "?"
    items = []
    for page in range(1, PAGES_MAX + 1):
        batch = request("GET", f"{API}/{path}{separator}limit={PAGE_SIZE}&page={page}")
        items += batch
        if len(batch) < PAGE_SIZE:
            return items
    raise AssertionError(f"{path} exceeded {PAGES_MAX} pages")


def download(url):
    # The token header is needed because attachments of a private repo are not public.
    req = urllib.request.Request(url, headers={"Authorization": f"token {TOKEN_PATH.read_text().strip()}"})
    with urllib.request.urlopen(req, timeout=60) as response:
        return response.read()


def build_issue_record(issue, comments, blocked_by, assets):
    """Build one record from API-shaped input; each asset is its metadata plus a `bytes` entry."""
    assert not issue.get("pull_request"), "pull requests are not exported"
    assert all("bytes" in asset for asset in assets)
    return {
        "number": issue["number"],
        "title": issue["title"],
        "body": issue["body"] or "",
        "state": issue["state"],
        "labels": [label["name"] for label in issue["labels"]],
        "milestone": issue["milestone"]["title"] if issue.get("milestone") else None,
        "created_at": issue["created_at"],
        "closed_at": issue["closed_at"],
        "comments": [
            {"author": c["user"]["login"], "created_at": c["created_at"], "body": c["body"]}
            for c in comments
        ],
        "blocked_by": [d["number"] for d in blocked_by],
        "attachments": [
            {
                "name": a["name"],
                "size": a["size"],
                "created_at": a["created_at"],
                "data_base64": base64.b64encode(a["bytes"]).decode(),
            }
            for a in assets
        ],
    }


def files_to_delete(names, keep):
    """Return the oldest tracker files beyond `keep`; the timestamp in the name sorts by age."""
    assert keep > 0
    tracker = sorted(n for n in names if n.startswith(FILE_PREFIX) and n.endswith(FILE_SUFFIX))
    return tracker[:-keep] if len(tracker) > keep else []


def fetch_issue_record(issue):
    number = issue["number"]
    assets = [
        {**asset, "bytes": download(asset["browser_download_url"])}
        for asset in request("GET", f"{API}/issues/{number}/assets")
    ]
    return build_issue_record(
        issue,
        list_all(f"issues/{number}/comments"),
        list_all(f"issues/{number}/dependencies"),
        assets,
    )


def main():
    assert len(sys.argv) == 2, "usage: export.py OUTPUT_DIR"
    output_dir = Path(sys.argv[1])
    output_dir.mkdir(mode=0o700, parents=True, exist_ok=True)

    records = [fetch_issue_record(issue) for issue in list_all("issues?state=all&type=issues")]
    tracker = {
        "exported_at": datetime.now().isoformat(timespec="seconds"),
        "labels": [
            {"name": l["name"], "color": l["color"], "description": l["description"]}
            for l in list_all("labels")
        ],
        "milestones": [
            {"title": m["title"], "description": m["description"], "state": m["state"], "due_on": m["due_on"]}
            for m in list_all("milestones?state=all")
        ],
        "issues": records,
    }
    path = output_dir / f"{FILE_PREFIX}{datetime.now():%Y%m%d-%H%M%S}{FILE_SUFFIX}"
    # O_EXCL refuses to overwrite; mode 600 because bodies and attachments may be sensitive.
    with os.fdopen(os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as handle:
        json.dump(tracker, handle)

    for name in files_to_delete(os.listdir(output_dir), KEEP_NEWEST):
        (output_dir / name).unlink()
    print(path)
    print(
        f"issues={len(records)} comments={sum(len(r['comments']) for r in records)} "
        f"labels={len(tracker['labels'])} milestones={len(tracker['milestones'])} "
        f"dependencies={sum(len(r['blocked_by']) for r in records)} "
        f"attachments={sum(len(r['attachments']) for r in records)}"
    )


if __name__ == "__main__":
    main()
