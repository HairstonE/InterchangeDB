import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import factory  # noqa: E402

BODY = """Blocked by F-2 (the corpus) and F-3.

**Claims**
- `teeth/`
- `scripts/factory/catch_matrix/`

**Done when**
The nightly run writes a catch matrix.

**Tier:** 2
"""


def task(number, state="open", labels=(), claims=(), blocked_by=()):
    return {"number": number, "title": f"t{number}", "state": state,
            "labels": list(labels), "claims": list(claims), "blocked_by": list(blocked_by)}


class FactoryTest(unittest.TestCase):
    def test_parse_claims(self):
        # Covers: the real body shape. Prose before the section and the Done-when section after it must not leak in.
        self.assertEqual(factory.parse_claims(BODY), ["teeth/", "scripts/factory/catch_matrix/"])
        self.assertEqual(factory.parse_claims("no claims here"), [])

    def test_overlap(self):
        # Covers: equal paths, directory prefix in both argument orders, and the near-miss `teethx/`
        # that a naive string prefix check would wrongly flag.
        self.assertTrue(factory.claims_overlap("a/b.rs", "a/b.rs"))
        self.assertTrue(factory.claims_overlap("teeth/", "teeth/x/y.rs"))
        self.assertTrue(factory.claims_overlap("teeth/x/y.rs", "teeth/"))
        self.assertFalse(factory.claims_overlap("teeth/", "teethx/a"))
        self.assertFalse(factory.claims_overlap("a/b.rs", "a/c.rs"))

    def test_ready_blocked_task(self):
        # Covers: the live case. Task 4 overlaps task 2 and is blocked by it; it must wait while 2 is open
        # and become ready once 2 closes (nothing is in progress, so only the dependency orders them).
        tasks = [task(2, claims=["teeth/"]), task(4, claims=["teeth/"], blocked_by=[2])]
        self.assertEqual([t["number"] for t in factory.ready_tasks(tasks)], [2])
        tasks[0]["state"] = "closed"
        self.assertEqual([t["number"] for t in factory.ready_tasks(tasks)], [4])

    def test_ready_claim_overlap(self):
        # Covers: a task whose claims overlap an in-progress task is withheld, and the in-progress task itself is not offered.
        tasks = [
            task(1, labels=["status/in-progress"], claims=["src/"]),
            task(2, claims=["src/a.rs"]),
            task(3, claims=["docs/x.md"]),
        ]
        self.assertEqual([t["number"] for t in factory.ready_tasks(tasks)], [3])
        other, pairs = factory.claim_conflicts(tasks[1], tasks)[0]
        self.assertEqual((other["number"], pairs), (1, [("src/a.rs", "src/")]))

    def test_cycles(self):
        # Covers: a planted 1 -> 2 -> 3 -> 1 cycle is found; a diamond DAG (shared descendant) is not a false positive.
        cyclic = [task(1, blocked_by=[2]), task(2, blocked_by=[3]), task(3, blocked_by=[1])]
        self.assertEqual(factory.find_cycle(cyclic), [1, 2, 3, 1])
        diamond = [task(1, blocked_by=[2, 3]), task(2, blocked_by=[4]), task(3, blocked_by=[4]), task(4)]
        self.assertIsNone(factory.find_cycle(diamond))

    def test_check_diff(self):
        # Covers: files under a directory claim and exact file claims pass; everything else is listed.
        claims = ["scripts/factory/", "docs/a.md"]
        changed = ["scripts/factory/x.py", "docs/a.md", "docs/b.md", "src/lib.rs", "scripts/factoryx/y"]
        self.assertEqual(factory.files_outside_claims(changed, claims),
                         ["docs/b.md", "src/lib.rs", "scripts/factoryx/y"])


if __name__ == "__main__":
    unittest.main()
