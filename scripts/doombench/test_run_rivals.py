"""Unit tests for run_rivals.py `--dry-run`, no Docker and no upstream checkout.

Run: python3 -m unittest discover -s scripts/doombench -p 'test_run_rivals.py'
"""
import os
import subprocess
import sys
import unittest
from pathlib import Path

LAUNCHER = Path(__file__).resolve().parent / "run_rivals.py"
EXPECTED_IMAGE = {
    "postgres": "postgres:18",
    "pg_duckdb": "pgduckdb/pgduckdb:17-v1.1.1",
    "pg_to_duckdb_etl": "postgres:18",
}
EXPECTED_PORT = {"postgres": "25432", "pg_duckdb": "45432", "pg_to_duckdb_etl": "55432"}


def dry_run(adapter, *extra, environment=None):
    env = {k: v for k, v in os.environ.items() if not k.endswith("_IMAGE")}
    env.update(environment or {})
    done = subprocess.run(
        [sys.executable, str(LAUNCHER), adapter, "--dry-run", *extra],
        capture_output=True, text=True, env=env, check=True,
    )
    return done.stdout


class DryRunTest(unittest.TestCase):
    def test_each_adapter_prints_image_port_and_results_path(self):
        for adapter in EXPECTED_IMAGE:
            with self.subTest(adapter=adapter):
                out = dry_run(adapter)
                self.assertIn(f"adapter: {adapter}", out)
                self.assertIn(f"docker image: {EXPECTED_IMAGE[adapter]}", out)
                self.assertIn(f"-p {EXPECTED_PORT[adapter]}:5432", out)
                self.assertIn(f"results/{adapter}.json", out)
                self.assertIn("benchmark.py " + adapter, out)  # unmodified upstream driver
                self.assertNotIn("POSTGRES_PASSWORD=postgres", out)  # no secret printed
                self.assertNotIn("/run/postgresql", out)

    def test_only_pg_duckdb_sets_the_environment(self):
        self.assertIn("PG_DUCKDB_IMAGE=pgduckdb/pgduckdb:17-v1.1.1", dry_run("pg_duckdb"))
        for adapter in ("postgres", "pg_to_duckdb_etl"):
            self.assertIn("environment set: (none)", dry_run(adapter))

    def test_user_image_overrides_the_pin(self):
        out = dry_run("pg_duckdb", environment={"PG_DUCKDB_IMAGE": "example/custom:1"})
        self.assertIn("docker image: example/custom:1", out)
        self.assertIn("environment set: (none)", out)

    def test_size_flags_show_in_the_driver_line(self):
        out = dry_run("postgres", "--duration", "20", "--viewers", "1", "--replay-duration", "5")
        self.assertIn("DURATION=20 VIEWERS=1 REPLAY_DURATION=5", out)

    def test_unknown_adapter_is_refused(self):
        done = subprocess.run([sys.executable, str(LAUNCHER), "mysql", "--dry-run"], capture_output=True)
        self.assertNotEqual(done.returncode, 0)


if __name__ == "__main__":
    unittest.main()
