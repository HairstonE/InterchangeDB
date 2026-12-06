#!/usr/bin/env python3
"""API-equivalent cost of agent token usage, per time window (standard library only).

Privacy: this reads only timestamps, model ids, message ids, and token counts from the
Claude Code session logs. It never touches message text.

Claude Code de-duplication: one API response is written as several log lines (one per
content block, while streaming). Evidence from the real logs: all lines sharing a
`message.id` carry identical input, cache_creation, and cache_read counts; their
`output_tokens` never decrease and the last line holds the maximum; the id never spans two
files and always has a single requestId. So each `message.id` counts once: input and
cache fields from the first line, `output_tokens` as the maximum, timestamp of the first line.
Without a message id the line's requestId (else uuid) is the key.
Subagent logs (`<session>/subagents/agent-*.jsonl`) hold the same line format and are read too.
"""
import argparse
import glob
import json
import os
import re
import sys
from datetime import datetime, timedelta, timezone

LOG_DIR = os.path.expanduser("~/.claude/projects/-home-h-Projects-interchangedb")
DROID_DIR = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "results", "droid")
PRICE_FILE = os.path.join(os.path.dirname(os.path.abspath(__file__)), "prices.json")

TOKEN_FIELDS = ("input", "output", "cache_write_5m", "cache_write_1h", "cache_read")
IGNORED_MODELS = {"<synthetic>"}  # Client-side placeholder lines; no API call behind them.
DATED_SUFFIX = re.compile(r"^(-\d{8}|@\d{8})$")


def parse_time(text):
    """ISO 8601 to an aware UTC datetime. Naive input counts as UTC."""
    moment = datetime.fromisoformat(text.strip().replace("Z", "+00:00"))
    if moment.tzinfo is None:
        moment = moment.replace(tzinfo=timezone.utc)
    return moment.astimezone(timezone.utc)


def load_prices():
    with open(PRICE_FILE) as handle:
        return json.load(handle)


def price_for(model, prices):
    """Exact id, or a known id plus a dated suffix. Unknown ids return None (unpriced)."""
    table = prices["models"]
    if model in table:
        return table[model]
    for key in sorted(table, key=len, reverse=True):
        if model.startswith(key) and DATED_SUFFIX.match(model[len(key):]):
            return table[key]
    return None


def usd_for(tokens, price):
    return sum(tokens[field] * price[field] for field in TOKEN_FIELDS) / 1_000_000


def empty_tokens():
    return {field: 0 for field in TOKEN_FIELDS}


def as_count(value):
    return value if isinstance(value, int) and not isinstance(value, bool) and value >= 0 else 0


def cache_split(usage):
    """(5m, 1h) cache write tokens. Without the split object, all writes count as 5m
    (the cheaper TTL, and the API default). A total larger than the split goes to 5m."""
    total = as_count(usage.get("cache_creation_input_tokens"))
    split = usage.get("cache_creation")
    if not isinstance(split, dict):
        return total, 0
    five = as_count(split.get("ephemeral_5m_input_tokens"))
    hour = as_count(split.get("ephemeral_1h_input_tokens"))
    return five + max(0, total - five - hour), hour


def claude_responses(log_dir):
    """Return ({key: response}, skipped_line_count) over every session and subagent log."""
    paths = glob.glob(os.path.join(log_dir, "*.jsonl")) + glob.glob(os.path.join(log_dir, "*", "subagents", "*.jsonl"))
    responses = {}
    skipped = 0
    for path in sorted(paths):
        try:
            handle = open(path, encoding="utf-8", errors="replace")
        except OSError:
            skipped += 1
            continue
        with handle:
            for line in handle:
                if not line.strip():
                    continue
                try:
                    entry = json.loads(line)
                    if entry.get("type") != "assistant":
                        continue
                    message = entry["message"]
                    usage = message["usage"]
                    when = parse_time(entry["timestamp"])
                    model = message["model"]
                    key = message.get("id") or entry.get("requestId") or entry["uuid"]
                    five, hour = cache_split(usage)
                    tokens = {
                        "input": as_count(usage.get("input_tokens")),
                        "output": as_count(usage.get("output_tokens")),
                        "cache_write_5m": five,
                        "cache_write_1h": hour,
                        "cache_read": as_count(usage.get("cache_read_input_tokens")),
                    }
                    if not isinstance(model, str):
                        raise ValueError("model")
                except (ValueError, KeyError, TypeError, AttributeError):
                    skipped += 1
                    continue
                seen = responses.get(key)
                if seen is None:
                    responses[key] = {"when": when, "model": model, "tokens": tokens}
                else:
                    seen["tokens"]["output"] = max(seen["tokens"]["output"], tokens["output"])
                    seen["when"] = min(seen["when"], when)
    return responses, skipped


def droid_runs(droid_dir, task):
    """Return ([run], skipped_file_count) from the wrapper files `results/droid/*.json`."""
    runs = []
    skipped = 0
    for path in sorted(glob.glob(os.path.join(droid_dir, "*.json"))):
        try:
            with open(path) as handle:
                wrapper = json.load(handle)
            usage = wrapper["droid"]["usage"]
            run = {
                "when": parse_time(wrapper["started_at"]),
                "model": wrapper["model"],
                "task": wrapper.get("task"),
                "tokens": {
                    "input": as_count(usage.get("input_tokens")),
                    "output": as_count(usage.get("output_tokens")),
                    # Droid does not report the cache TTL; count writes as 5m.
                    "cache_write_5m": as_count(usage.get("cache_creation_input_tokens")),
                    "cache_write_1h": 0,
                    "cache_read": as_count(usage.get("cache_read_input_tokens")),
                },
                "credits": as_count(usage.get("factory_credits")),
            }
            if not isinstance(run["model"], str):
                raise ValueError("model")
        except (OSError, ValueError, KeyError, TypeError, AttributeError):
            skipped += 1
            continue
        if task is None or run["task"] == task:
            runs.append(run)
    return runs, skipped


def cost_block(started_at, finished_at, task=None):
    """Window is [started_at, finished_at): start inclusive, end exclusive.
    `task` filters Droid runs only; Claude Code logs carry no task label, so they are
    selected by the window alone."""
    start, end = parse_time(started_at), parse_time(finished_at)
    prices = load_prices()
    unpriced = set()

    def settle(by_model):
        total = 0.0
        for model, row in by_model.items():
            price = price_for(model, prices)
            if price is None:
                row["usd"] = None
                unpriced.add(model)
            else:
                row["usd"] = usd_for(row, price)
                total += row["usd"]
        return total

    claude = {}
    responses, skipped = claude_responses(LOG_DIR)
    for item in responses.values():
        if item["model"] in IGNORED_MODELS or not start <= item["when"] < end:
            continue
        row = claude.setdefault(item["model"], {**empty_tokens(), "responses": 0})
        row["responses"] += 1
        for field in TOKEN_FIELDS:
            row[field] += item["tokens"][field]
    claude_usd = settle(claude)

    droid = {}
    runs, droid_skipped = droid_runs(DROID_DIR, task)
    kept = [run for run in runs if start <= run["when"] < end]
    for run in kept:
        row = droid.setdefault(run["model"], {**empty_tokens(), "runs": 0, "factory_credits": 0})
        row["runs"] += 1
        row["factory_credits"] += run["credits"]
        for field in TOKEN_FIELDS:
            row[field] += run["tokens"][field]
    droid_usd = settle(droid)

    return {
        "window": {"from": start.isoformat(), "to": end.isoformat(), "task": task},
        "claude_code": {"by_model": claude, "usd": claude_usd},
        "droid": {
            "runs": len(kept),
            "by_model": droid,
            "usd": droid_usd,
            "factory_credits": sum(row["factory_credits"] for row in droid.values()),
        },
        "unpriced": sorted(unpriced),
        "usd_api_equivalent": claude_usd + droid_usd,
        "prices_retrieved": prices["retrieved"],
        "skipped_lines": skipped + droid_skipped,
    }


def format_table(block):
    lines = [f"window {block['window']['from']} .. {block['window']['to']}  (prices {block['prices_retrieved']})"]
    for system, label in (("claude_code", "Claude Code"), ("droid", "Droid")):
        lines.append(f"{label}:")
        for model, row in sorted(block[system]["by_model"].items()):
            count = row.get("responses", row.get("runs"))
            usd = "unpriced" if row["usd"] is None else f"${row['usd']:.4f}"
            lines.append(
                f"  {model:<28} n={count:<6} in={row['input']:<10} out={row['output']:<9} "
                f"w5m={row['cache_write_5m']:<10} w1h={row['cache_write_1h']:<10} r={row['cache_read']:<11} {usd}"
            )
        lines.append(f"  subtotal ${block[system]['usd']:.4f}")
    lines.append(f"API-equivalent total ${block['usd_api_equivalent']:.4f}; skipped lines {block['skipped_lines']}")
    if block["unpriced"]:
        lines.append("unpriced: " + ", ".join(block["unpriced"]))
    return "\n".join(lines)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--from", dest="start")
    parser.add_argument("--to", dest="end")
    parser.add_argument("--day", help="YYYY-MM-DD, UTC; shortcut for a 24-hour window")
    parser.add_argument("--task", type=int)
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args(argv)
    if args.day:
        first = datetime.fromisoformat(args.day).replace(tzinfo=timezone.utc)
        args.start, args.end = first.isoformat(), (first + timedelta(days=1)).isoformat()
    if not (args.start and args.end):
        parser.error("give --day, or both --from and --to")
    block = cost_block(args.start, args.end, args.task)
    print(json.dumps(block, indent=2) if args.json else format_table(block))
    return 0


if __name__ == "__main__":
    sys.exit(main())
