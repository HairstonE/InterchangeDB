"""Self-test for equiv.py. No database, no psycopg needed.
Run: python3 -m unittest discover -s scripts/doombench -p 'test_*.py'
"""
import ast, datetime, decimal, io, re, sys, unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import equiv  # noqa: E402

UPSTREAM = equiv.UPSTREAM_DIR


def driver_split_function():
    """Load benchmark.py::_split_statements without importing benchmark.py (which imports video)."""
    src = (UPSTREAM / "benchmark.py").read_text(encoding="utf8")
    for node in ast.parse(src).body:
        if isinstance(node, ast.FunctionDef) and node.name == "_split_statements":
            ns = {"re": re}
            exec(compile(ast.Module([node], []), "benchmark.py", "exec"), ns)
            return ns["_split_statements"]
    raise AssertionError("_split_statements not found")


class ValueRules(unittest.TestCase):
    def test_floats_within_tolerance(self):
        self.assertTrue(equiv.values_equal(1.0, 1.0 + 1e-12))
        self.assertTrue(equiv.values_equal(1e9, 1e9 * (1 + 1e-10)))
        self.assertFalse(equiv.values_equal(1.0, 1.0 + 1e-6))
        self.assertTrue(equiv.values_equal(float("nan"), float("nan")))

    def test_numeric_by_value(self):
        D = decimal.Decimal
        self.assertTrue(equiv.values_equal(D("0.30"), D("0.3")))
        self.assertTrue(equiv.values_equal(D("2"), 2))
        self.assertFalse(equiv.values_equal(D("0.3"), D("0.31")))

    def test_text_exact_and_nulls(self):
        self.assertFalse(equiv.values_equal("a", "a "))
        self.assertTrue(equiv.values_equal(None, None))
        self.assertFalse(equiv.values_equal(None, ""))
        self.assertFalse(equiv.values_equal(None, 0))

    def test_types_matter(self):
        self.assertFalse(equiv.values_equal("1", 1))
        self.assertFalse(equiv.values_equal(True, 1))


class RowRules(unittest.TestCase):
    def test_ordered_vs_multiset(self):
        a, b = [(1, "x"), (2, "y")], [(2, "y"), (1, "x")]
        self.assertTrue(equiv.rows_equal(a, b, ordered=False)[0])
        self.assertFalse(equiv.rows_equal(a, b, ordered=True)[0])

    def test_multiset_counts_duplicates(self):
        ok, count, _ = equiv.rows_equal([(1,), (1,), (2,)], [(1,), (2,), (2,)], ordered=False)
        self.assertFalse(ok)
        self.assertGreaterEqual(count, 1)

    def test_length_difference(self):
        ok, count, diffs = equiv.rows_equal([(1,), (2,)], [(1,)], ordered=False)
        self.assertFalse(ok)
        self.assertEqual(count, 1)
        self.assertEqual(diffs, [{"only_in_a": ["2"]}])

    def test_tolerant_float_sort_alignment(self):
        a = [(1.0000000001, "a"), (1.0000000002, "b")]
        b = [(1.0000000002, "b"), (1.0000000001, "a")]
        self.assertTrue(equiv.rows_equal(a, b, ordered=False)[0])

    def test_top_level_order_by(self):
        f = equiv.has_top_level_order_by
        self.assertTrue(f("SELECT full_row FROM screen WHERE player_id = 1 ORDER BY y"))
        self.assertTrue(f("select 1 order\n by 1"))
        self.assertFalse(f("SELECT row_number() OVER (ORDER BY y) FROM t"))
        self.assertFalse(f("SELECT 'order by' FROM t"))
        self.assertFalse(f("SELECT * FROM (SELECT 1 ORDER BY 1) s"))
        self.assertTrue(f("WITH a AS (SELECT 1) SELECT * FROM a ORDER BY 1"))


class ClockRules(unittest.TestCase):
    def test_clock_equal(self):
        t = datetime.datetime(2026, 1, 1, 12, 0, 0)
        self.assertTrue(equiv.clock_equal(t, t + datetime.timedelta(seconds=4), 5))
        self.assertFalse(equiv.clock_equal(t, t + datetime.timedelta(seconds=6), 5))
        self.assertTrue(equiv.clock_equal(1_700_000_000, 1_700_000_003, 5))
        self.assertFalse(equiv.clock_equal(0.0, 1_700_000_000.0, 5))
        self.assertTrue(equiv.clock_equal(None, None, 5))

    def test_state_masks(self):
        cols = ["id", "ammo", "last_ammo_refill", "last_shot_time"]
        a = [(1, 9, 1_700_000_000, 1_700_000_001.5)]
        b = [(1, 10, 1_700_000_002, 1_700_000_002.0)]
        self.assertTrue(equiv.rows_equal(a, b, False, cols, "players", 5)[0])
        self.assertFalse(equiv.rows_equal(a, b, False, cols, "players", 0.1)[0])
        # Same data in a table without clock columns is not masked.
        self.assertFalse(equiv.rows_equal(a, b, False, cols, "other", 5)[0])
        # A non-clock column still differs.
        c = [(2, 10, 1_700_000_002, 1_700_000_002.0)]
        self.assertFalse(equiv.rows_equal(a, c, False, cols, "players", 5)[0])


class BulletIdsAndTies(unittest.TestCase):
    """DB-56: bullet ids compared as names; minimap tie order accepted."""
    MOBS = ["id", "kind", "owner", "x"]
    COLL = ["bullet_id", "bullet_owner", "player_id"]

    def state(self, mobs_a, coll_a, mobs_b, coll_b, mapping=None):
        """Run the compare_state steps on in-memory rows; returns (all equal, mapping, stats)."""
        mapping, stats = {} if mapping is None else mapping, {}
        err = equiv.update_bullet_map(mapping, mobs_a, mobs_b, self.MOBS)
        ok = err is None
        for table, cols, ra, rb in (("mobs", self.MOBS, mobs_a, mobs_b), ("collisions", self.COLL, coll_a, coll_b)):
            ra = equiv.rename_bullet_ids(ra, cols, table, mapping, stats)
            ok = equiv.rows_equal(ra, rb, False, cols, table, 5.0, stats)[0] and ok
        return ok, mapping, stats

    def test_renaming_equal_passes(self):
        # Two players fire: IDB ids 5,6 are Postgres ids 6,5.
        mobs_a = [(1, "player", None, 1.0), (5, "bullet", 1, 2.0), (6, "bullet", 2, 3.0)]
        mobs_b = [(1, "player", None, 1.0), (6, "bullet", 1, 2.0), (5, "bullet", 2, 3.0)]
        ok, mapping, stats = self.state(mobs_a, [(5, 1, 2)], mobs_b, [(6, 1, 2)])
        self.assertTrue(ok)
        self.assertEqual(mapping, {5: 6, 6: 5})
        self.assertEqual(stats["bullet_id_renaming"], 3)  # 2 mobs rows and 1 collisions row

    def test_inconsistent_renaming_fails(self):
        mobs_a = [(5, "bullet", 1, 2.0), (6, "bullet", 2, 3.0)]
        mobs_b = [(6, "bullet", 1, 2.0), (5, "bullet", 2, 3.0)]
        # Same mapping 5->6 from mobs, but collisions names the other bullet on one side.
        ok, _, _ = self.state(mobs_a, [(5, 1, 9)], mobs_b, [(5, 1, 9)])
        self.assertFalse(ok)

    def test_mapping_kept_across_checks(self):
        ok, mapping, _ = self.state([(5, "bullet", 1, 2.0)], [], [(6, "bullet", 1, 2.0)], [])
        self.assertTrue(ok)
        # Next tick: the bullet moved on both sides; a new bullet 7/7 appears. 5 stays 6.
        ok, mapping, _ = self.state([(5, "bullet", 1, 2.5), (7, "bullet", 2, 1.0)], [],
                                    [(6, "bullet", 1, 2.5), (7, "bullet", 2, 1.0)], [], mapping)
        self.assertTrue(ok)
        # Next tick: Postgres deleted it, IDB did not: divergence.
        ok, _, _ = self.state([(5, "bullet", 1, 3.0)], [], [], [], mapping)
        self.assertFalse(ok)

    def test_non_bullet_id_difference_fails(self):
        ok, _, _ = self.state([(1, "player", None, 1.0)], [], [(2, "player", None, 1.0)], [])
        self.assertFalse(ok)

    def test_bullet_content_difference_fails(self):
        ok, _, _ = self.state([(5, "bullet", 1, 2.0)], [], [(6, "bullet", 1, 2.5)], [])
        self.assertFalse(ok)

    def test_tie_swap_passes(self):
        self.assertTrue(equiv.tie_equal("#  1*  #", "#  *1  #"))
        self.assertTrue(equiv.tie_equal("..1**..", "..**1.."))
        stats = {}
        cols = ["player_id", "y", "row"]
        ok = equiv.rows_equal([(1, 0, "#1*#")], [(1, 0, "#*1#")], False, cols, "minimap", 5.0, stats)[0]
        self.assertTrue(ok)
        self.assertEqual(stats, {"minimap_tie_order": 1})

    def test_tie_other_differences_fail(self):
        self.assertFalse(equiv.tie_equal("#1*#", "#1+#"))      # a different character
        self.assertFalse(equiv.tie_equal("#1*#", "#1*"))       # a different length
        self.assertFalse(equiv.tie_equal("#.#", "##."))        # wall/floor swap is not a mob tie
        self.assertFalse(equiv.tie_equal("1**2*", "*2**1"))    # span longer than TIE_RUN_MAX
        self.assertFalse(equiv.tie_equal("1*x", "*1y"))
        # Other tables get no tie rule.
        self.assertFalse(equiv.rows_equal([(1, "1*")], [(1, "*1")], False, ["a", "row"], "other")[0])

    def test_report_prints_counts(self):
        report = equiv.Report("IDB", "PG")
        out = io.StringIO()
        equiv.print_report(report, out)
        self.assertIn("relaxed rule bullet_id_renaming: used on 0 rows", out.getvalue())
        self.assertIn("relaxed rule minimap_tie_order: used on 0 rows", out.getvalue())
        report.relaxed.update(bullet_id_renaming=4, minimap_tie_order=2)
        out = io.StringIO()
        equiv.print_report(report, out)
        self.assertIn("bullet_id_renaming: used on 4 rows", out.getvalue())
        self.assertIn("minimap_tie_order: used on 2 rows", out.getvalue())


class Scenario(unittest.TestCase):
    def test_shots_table_properties(self):
        table = equiv.SHOTS_SCENARIO
        self.assertEqual(len(table), 12)
        for actions in table:
            self.assertEqual(len(actions), 4)
            self.assertTrue(set(actions) <= set("wasdx "), actions)
        self.assertGreaterEqual(sum(a.count("x") >= 2 for a in table), 2)
        for ch in "wsadx":
            self.assertTrue(any(ch in a for a in table), ch)

    def test_shots_statements_use_driver_form(self):
        stmts = equiv.tick_input_statements("shots", 3)
        self.assertEqual([i for i, _ in stmts], [f"tick3:inputs-p{p}" for p in (1, 2, 3, 4)])
        self.assertEqual(stmts[0][1], "UPDATE inputs SET action = 'x' WHERE player_id = 1")
        self.assertEqual(stmts[3][1], "UPDATE inputs SET action = ' ' WHERE player_id = 4")

    def test_default_statements_unchanged(self):
        self.assertEqual(equiv.tick_input_statements("default", 2), [("tick2:inputs", "UPDATE inputs SET action = 'x'")])

    def test_ticks_default_and_report_name(self):
        out = io.StringIO()
        report = equiv.Report("IDB", "PG")
        report.scenario = "shots"
        equiv.print_report(report, out)
        self.assertIn("scenario: shots", out.getvalue())


class Splitter(unittest.TestCase):
    def test_matches_driver_on_every_upstream_sql_file(self):
        if not (UPSTREAM / "benchmark.py").exists():
            self.skipTest("upstream checkout not present")
        driver = driver_split_function()
        files = sorted((UPSTREAM / "sql").rglob("*.sql"))
        self.assertGreater(len(files), 5)
        for f in files:
            text = f.read_text(encoding="utf8")
            self.assertEqual(equiv.split_statements(text), driver(text), f.name)

    def test_basic(self):
        self.assertEqual(equiv.split_statements("a -- c;\n;b;; c"), ["a", "b", "c"])

    def test_repo_sql_equals_upstream(self):
        if not (UPSTREAM / "sql").exists():
            self.skipTest("upstream checkout not present")
        self.assertGreater(equiv.check_inputs_unmodified(), 5)


if __name__ == "__main__":
    unittest.main()
