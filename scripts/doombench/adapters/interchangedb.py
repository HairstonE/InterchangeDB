"""DOOMbench adapter for InterchangeDB (IDB), over its Postgres wire server.

Copy or symlink this file into the upstream checkout's `adapters/` directory,
or run it through `scripts/doombench/run_upstream.py`, which needs no copy.
`benchmark.py` and `sql/` stay as upstream ships them.

Environment:
  IDB_PGSERVER  path to the `idb-pgserver` binary (required).
  IDB_PRESET    engine preset name (default `default`, in memory: the server
                opens scratch databases only, so every start is a clean one).
  IDB_SYNC      `none` (default) or `durable`. With `durable`, every commit
                syncs the log, as Postgres does by default.
  IDB_SCRATCH_DIR  directory for the server's scratch files (the log). The
                default is the system temp directory, often tmpfs, where a
                sync costs nothing: set this to a real disk for `durable`.

Two facts that a reader of the numbers must know:

* Parameters are filled in on the client. IDB's extended query protocol
  (Parse/Bind/Execute) is not built, so every connection uses
  `psycopg.ClientCursor`: `%s` values are put into the SQL text by psycopg and
  the server sees plain simple-protocol queries. The owner approved this for
  the first score. It is also what the upstream OLAP connections already do.
* IDB has no time zones: `now()` is UTC, and the session TimeZone is UTC.
  DOOMbench only uses `now()` through `EXTRACT(EPOCH FROM now())`, which does
  not depend on the zone.
"""
import os
import socket
import subprocess
import time

from .base import DBAdapter

PGSERVER = os.environ.get("IDB_PGSERVER", "")
PRESET = os.environ.get("IDB_PRESET", "default")
SYNC = os.environ.get("IDB_SYNC", "none")
SCRATCH_DIR = os.environ.get("IDB_SCRATCH_DIR", "")

CLIENT_SIDE_NOTE = (
    "[interchangedb] parameters are bound on the client (psycopg.ClientCursor): "
    "the extended query protocol is not built yet"
)
_note_printed = False


def free_port():
    """A local TCP port that is free now. Another process could take it before
    the server binds; the server then exits and `wait_ready` reports it."""
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def server_command(binary, port, preset, sync="none", scratch_dir=""):
    """The argument list that starts the server on `port`. The sync and
    scratch flags are added only when they differ from the server defaults."""
    if not binary:
        raise RuntimeError("IDB_PGSERVER is not set: give the path of the idb-pgserver binary")
    command = [binary, "--listen", f"127.0.0.1:{port}", "--preset", preset]
    if sync != "none":
        command += ["--sync", sync]
    if scratch_dir:
        command += ["--scratch-dir", scratch_dir]
    return command


class Adapter(DBAdapter):
    NAME = "InterchangeDB"
    OVERRIDES = None  # reuse reference SQL

    def __init__(self):
        self.process = None
        self.port = None

    def start(self):
        global _note_printed
        if not _note_printed:
            print(CLIENT_SIDE_NOTE, flush=True)
            _note_printed = True
        self.stop()
        self.port = free_port()
        self.process = subprocess.Popen(
            server_command(PGSERVER, self.port, PRESET, SYNC, SCRATCH_DIR),
            stdout=subprocess.DEVNULL,
        )

    def wait_ready(self, timeout=60):
        # A server that died at startup (bad path, port taken) is reported at
        # once, not after the timeout.
        deadline = time.time() + timeout
        while time.time() < deadline:
            if self.process.poll() is not None:
                raise RuntimeError(
                    f"{self.NAME}: server exited with code {self.process.returncode}"
                )
            try:
                with socket.create_connection(("127.0.0.1", self.port), timeout=1):
                    break
            except OSError:
                time.sleep(0.1)
        super().wait_ready(timeout=max(1, int(deadline - time.time())))

    def stop(self):
        process, self.process = self.process, None
        if process is None:
            return
        if process.poll() is None:
            process.terminate()  # by process id; never a name-based kill
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()

    def new_connection(self):
        import psycopg  # not at module level: unit tests run without it

        conn = psycopg.connect(
            dbname="postgres", user="postgres", password="postgres",
            host="127.0.0.1", port=self.port,
            cursor_factory=psycopg.ClientCursor,
        )
        conn.autocommit = True
        return conn, conn.cursor()
