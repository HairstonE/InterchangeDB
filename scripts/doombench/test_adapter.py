"""Unit tests for adapters/interchangedb.py and run_upstream.py, no database.

Run: python -m unittest scripts/doombench/test_adapter.py
They need the upstream checkout (for `adapters.base`) and skip without it.
psycopg is never imported here: the adapter imports it only when it connects.
"""
import os
import socket
import subprocess
import sys
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
UPSTREAM = Path(os.environ.get("DOOMBENCH_UPSTREAM", Path.home() / ".cache/idb-doombench/upstream"))


def load_adapter_module():
    sys.path.insert(0, str(UPSTREAM))
    import adapters

    if str(HERE / "adapters") not in adapters.__path__:
        adapters.__path__.append(str(HERE / "adapters"))
    import adapters.interchangedb as module

    return module


@unittest.skipUnless((UPSTREAM / "adapters" / "base.py").exists(), "upstream checkout not found")
class AdapterTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.module = load_adapter_module()

    def test_import_does_not_load_psycopg(self):
        self.assertNotIn("psycopg", sys.modules)

    def test_subclasses_the_upstream_interface(self):
        from adapters.base import DBAdapter

        self.assertTrue(issubclass(self.module.Adapter, DBAdapter))
        self.assertEqual(self.module.Adapter.NAME, "InterchangeDB")

    def test_server_command_names_port_and_preset(self):
        command = self.module.server_command("/x/idb-pgserver", 4242, "default")
        self.assertEqual(
            command,
            ["/x/idb-pgserver", "--listen", "127.0.0.1:4242", "--preset", "default"],
        )

    def test_server_command_without_binary_is_an_error(self):
        with self.assertRaises(RuntimeError):
            self.module.server_command("", 1, "default")

    def test_free_port_can_be_bound(self):
        port = self.module.free_port()
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", port))

    def test_stop_without_start_is_harmless_and_repeatable(self):
        adapter = self.module.Adapter()
        adapter.stop()
        adapter.stop()

    def test_stop_ends_the_process_by_pid(self):
        adapter = self.module.Adapter()
        adapter.process = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"])
        process = adapter.process
        adapter.stop()
        self.assertIsNotNone(process.poll())
        self.assertIsNone(adapter.process)

    def test_wait_ready_reports_a_dead_server(self):
        adapter = self.module.Adapter()
        adapter.process = subprocess.Popen([sys.executable, "-c", "raise SystemExit(3)"])
        adapter.process.wait()
        adapter.port = self.module.free_port()
        with self.assertRaisesRegex(RuntimeError, "exited with code 3"):
            adapter.wait_ready(timeout=5)

    def test_note_names_the_client_side_binding(self):
        self.assertIn("ClientCursor", self.module.CLIENT_SIDE_NOTE)


class LauncherTest(unittest.TestCase):
    def test_flags_parse(self):
        sys.path.insert(0, str(HERE))
        import run_upstream

        args = run_upstream.parse_arguments(["--duration", "2", "--viewers", "1"])
        self.assertEqual((args.duration, args.viewers, args.replay_only), (2, 1, False))

    def test_missing_server_path_exits(self):
        sys.path.insert(0, str(HERE))
        import run_upstream

        saved = os.environ.pop("IDB_PGSERVER", None)
        try:
            with self.assertRaises(SystemExit):
                run_upstream.main([])
        finally:
            if saved is not None:
                os.environ["IDB_PGSERVER"] = saved


if __name__ == "__main__":
    unittest.main()
