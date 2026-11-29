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

    def test_ready_order_by_priority(self):
        # Covers: the ready queue is the order of work, so a factory task (P1) comes before a spec
        # (P2) and a bug (P3) whatever their numbers, and ties go to the older task.
        tasks = [
            task(1, labels=["priority/P3"]),
            task(2, labels=["priority/P1"]),
            task(3),
            task(4, labels=["priority/P2"]),
            task(5, labels=["priority/P1"]),
        ]
        self.assertEqual([t["number"] for t in factory.ready_tasks(tasks)], [2, 5, 4, 1, 3])

    def test_closed_task_holds_no_claims(self):
        # Covers: a closed task that still carries the in-progress label must not block others. This
        # happened on the live forge: task 2 closed with the label left on, and it hid two ready tasks.
        tasks = [
            task(1, state="closed", labels=["status/in-progress"], claims=["src/"]),
            task(2, claims=["src/a.rs"]),
        ]
        self.assertEqual(factory.claim_conflicts(tasks[1], tasks), [])
        self.assertEqual([t["number"] for t in factory.ready_tasks(tasks)], [2])

    def test_race_two_overlapping(self):
        # Covers: the state after two starts race and both set the label. Both must see a conflict and
        # back off, because the caller retries and this is the only rule that cannot let both keep.
        tasks = [task(3, labels=["status/in-progress"], claims=["src/"]),
                 task(5, labels=["status/in-progress"], claims=["src/a.rs"])]
        self.assertEqual([factory.claim_conflicts(t, tasks)[0][0]["number"] for t in tasks], [5, 3])

    def test_race_three_overlapping(self):
        # Covers: with three racers all of them back off, since each sees at least one other.
        tasks = [task(n, labels=["status/in-progress"], claims=["src/"]) for n in (7, 2, 4)]
        self.assertTrue(all(len(factory.claim_conflicts(t, tasks)) == 2 for t in tasks))

    def test_race_disjoint(self):
        # Covers: in-progress tasks with disjoint claims do not interfere, so nobody backs off.
        tasks = [task(1, labels=["status/in-progress"], claims=["a/"]),
                 task(2, labels=["status/in-progress"], claims=["b/"])]
        self.assertTrue(all(factory.claim_conflicts(t, tasks) == [] for t in tasks))

    def test_race_late_lower_number(self):
        # Covers: the counterexample to a lower-number-wins rule. Task 5 sets first and sees no
        # conflict, so it keeps. Task 3 then sets, sees 5 and must back off even though 3 is lower;
        # otherwise both would hold the claim.
        five = task(5, labels=["status/in-progress"], claims=["src/"])
        self.assertEqual(factory.claim_conflicts(five, [five]), [])
        three = task(3, labels=["status/in-progress"], claims=["src/"])
        self.assertEqual(factory.claim_conflicts(three, [three, five])[0][0]["number"], 5)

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
