import sys
import unittest
from pathlib import Path

# The module-path form of `python3 -m unittest` does not put this directory on sys.path.
sys.path.insert(0, str(Path(__file__).resolve().parent))

import export  # noqa: E402
import verify  # noqa: E402


def api_issue(**overrides):
    issue = {
        "number": 7, "title": "T", "body": None, "state": "closed",
        "labels": [{"name": "kind/x"}, {"name": "area/y"}],
        "milestone": {"title": "M1"}, "created_at": "2026-01-01T00:00:00Z",
        "closed_at": "2026-01-02T00:00:00Z", "pull_request": None,
    }
    issue.update(overrides)
    return issue


class BuildIssueRecord(unittest.TestCase):
    def test_full_record(self):
        record = export.build_issue_record(
            api_issue(),
            [{"user": {"login": "erich"}, "created_at": "c", "body": "hi"}],
            [{"number": 3}, {"number": 4}],
            [{"name": "a.txt", "size": 2, "created_at": "d", "bytes": b"ab", "id": 9}],
        )
        self.assertEqual(record["body"], "")
        self.assertEqual(record["labels"], ["kind/x", "area/y"])
        self.assertEqual(record["milestone"], "M1")
        self.assertEqual(record["blocked_by"], [3, 4])
        self.assertEqual(record["comments"], [{"author": "erich", "created_at": "c", "body": "hi"}])
        self.assertEqual(record["attachments"][0]["data_base64"], "YWI=")

    def test_no_milestone(self):
        record = export.build_issue_record(api_issue(milestone=None), [], [], [])
        self.assertIsNone(record["milestone"])

    def test_pull_request_refused(self):
        with self.assertRaises(AssertionError):
            export.build_issue_record(api_issue(pull_request={"merged": False}), [], [], [])


class FilesToDelete(unittest.TestCase):
    def test_keeps_newest(self):
        names = [f"tracker-2026010{d}-000000.json" for d in range(1, 6)] + ["other.txt"]
        self.assertEqual(export.files_to_delete(names, 3), names[:2])

    def test_under_limit(self):
        self.assertEqual(export.files_to_delete(["tracker-20260101-000000.json"], 30), [])


class Verify(unittest.TestCase):
    def counts(self, **overrides):
        counts = dict.fromkeys(verify.COUNT_NAMES, 1)
        counts.update(overrides)
        return counts

    def test_equal(self):
        self.assertEqual(verify.compare_counts(self.counts(), self.counts()), [])

    def test_mismatch_named(self):
        problems = verify.compare_counts(self.counts(comments=2), self.counts())
        self.assertEqual(problems, ["comments: file has 2, live has 1"])

    def test_missing_numbers(self):
        self.assertEqual(verify.missing_numbers([1, 2, 4], 4, []), [3])
        self.assertEqual(verify.missing_numbers([1, 2], 2, []), [])

    def test_pull_request_number_is_not_a_gap(self):
        self.assertEqual(verify.missing_numbers([1, 3], 3, [2]), [])


if __name__ == "__main__":
    unittest.main()
