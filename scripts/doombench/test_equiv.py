"""Self-test for equiv.py. No database, no psycopg needed.
Run: python3 -m unittest discover -s scripts/doombench -p 'test_*.py'
"""
import ast, datetime, decimal, re, sys, unittest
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
