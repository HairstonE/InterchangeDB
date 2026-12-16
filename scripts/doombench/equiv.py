#!/usr/bin/env python3
"""DB-28: Postgres equivalence harness for the upstream DOOMbench SQL.

Feeds the same statements, in the upstream driver's order and split, to IDB and to
a private Postgres 18 cluster, and compares results statement by statement and
table by table. Standard library plus psycopg 3 (imported lazily, so the pure
helpers can be unit tested without it). See README.md.
"""
import argparse, datetime, decimal, json, math, os, re, socket, subprocess, sys, threading, time
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SQL_DIR = REPO_ROOT / "tests" / "doombench_upstream" / "sql"
UPSTREAM_DIR = Path.home() / ".cache" / "idb-doombench" / "upstream"
PG_ROOT = Path.home() / ".cache" / "idb-doombench"
PG_PORT = 54329

# Driver order (benchmark.py prepare(), lines 563-569, then _fresh_start() lines 79-83).
STAGES = ["schema", "sprites", "renderer", "seeds", "frame", "tick"]
FILES_BY_STAGE = {
    "schema": ["schema.sql"],
    "sprites": ["sprites/player.sql", "sprites/slug.sql"],
    "renderer": ["renderer.sql"],
    "seeds": ["seeds/complex_map.sql", "seeds/static_players.sql"],
}
# bench_ticks / _fresh_start (benchmark.py:70-91, 172-203).
INPUTS_SQL = ("INSERT INTO inputs(player_id, action) SELECT id, 'w' FROM players "
              "ON CONFLICT (player_id) DO NOTHING")
TICK_PRE_SQL = "UPDATE inputs SET action = 'x'"
RENDER_SQL = "SELECT full_row FROM screen WHERE player_id = %s ORDER BY y"
VIEWERS = (1, 2, 3, 4)

# Columns whose values come from the wall clock (read from the SQL, see README).
# "tolerance": compared as numbers/timestamps within --clock-tolerance-s.
# "ignore": not compared; the reason is printed in the report.
CLOCK_COLUMNS = {
    ("inputs", "timestamp"): ("tolerance", "DEFAULT NOW() at insert (schema.sql:22)"),
    ("players", "last_ammo_refill"): ("tolerance", "DEFAULT EXTRACT(EPOCH FROM now()) (schema.sql:69), set by tick.sql refill"),
    ("players", "last_shot_time"): ("tolerance", "set to EXTRACT(EPOCH FROM now()) when a player fires (tick.sql:79)"),
    ("players", "ammo"): ("ignore", "tick.sql refill adds floor((now - last_ammo_refill)/2) bullets: wall-clock seconds"),
}
# Statements whose command tag depends on the wall clock (refill touches rows only when 2 s passed).
CLOCK_STATEMENT_MARKER = "last_ammo_refill"


# ── Driver logic, copied from upstream benchmark.py ───────────────────────────
def split_statements(sql):
    """Copy of benchmark.py::_split_statements (lines 47-50); also what _fresh_start does inline (80-83)."""
    no_comments = re.sub(r"--[^\n]*", "", sql)
    return [s.strip() for s in no_comments.split(";") if s.strip()]


def has_top_level_order_by(sql):
    """True if the statement has ORDER BY outside parentheses, strings and quoted names."""
    words, depth, i, n, word = [], 0, 0, len(sql), ""
    def flush():
        nonlocal word
        if word and depth == 0:
            words.append(word.lower())
        word = ""
    while i < n:
        c = sql[i]
        if c in "'\"":
            flush()
            j = i + 1
            while j < n:
                if sql[j] == c:
                    if j + 1 < n and sql[j + 1] == c:
                        j += 2
                        continue
                    break
                j += 1
            i = j + 1
            continue
        if c == "(":
            flush(); depth += 1
        elif c == ")":
            flush(); depth -= 1
        elif c.isalnum() or c == "_":
            word += c
        else:
            flush()
        i += 1
    flush()
    return any(words[k] == "order" and words[k + 1] == "by" for k in range(len(words) - 1))


# ── Value comparison ──────────────────────────────────────────────────────────
def _is_number(v):
    return isinstance(v, (int, float, decimal.Decimal)) and not isinstance(v, bool)


def values_equal(a, b):
    """Typed equality: floats within 1e-9 rel/abs, numerics by value, everything else exact."""
    if a is None or b is None:
        return a is None and b is None
    if isinstance(a, bool) or isinstance(b, bool):
        return isinstance(a, bool) and isinstance(b, bool) and a == b
    if _is_number(a) and _is_number(b):
        if isinstance(a, float) or isinstance(b, float):
            fa, fb = float(a), float(b)
            if math.isnan(fa) or math.isnan(fb):
                return math.isnan(fa) and math.isnan(fb)
            return math.isclose(fa, fb, rel_tol=1e-9, abs_tol=1e-9)
        return a == b
    if isinstance(a, (list, tuple)) and isinstance(b, (list, tuple)):
        return len(a) == len(b) and all(values_equal(x, y) for x, y in zip(a, b))
    if isinstance(a, (bytes, memoryview)) and isinstance(b, (bytes, memoryview)):
        return bytes(a) == bytes(b)
    if type(a) is not type(b):
        return False
    return a == b


def clock_equal(a, b, tolerance_s):
    """Wall-clock values: numbers or timestamps within tolerance_s seconds."""
    if a is None or b is None:
        return a is None and b is None
    if isinstance(a, datetime.datetime) and isinstance(b, datetime.datetime):
        if (a.tzinfo is None) != (b.tzinfo is None):
            return False
        return abs((a - b).total_seconds()) <= tolerance_s
    if _is_number(a) and _is_number(b):
        return abs(float(a) - float(b)) <= tolerance_s
    return values_equal(a, b)


def sort_key(v):
    """Total order over values for sorting; floats rounded to 6 significant digits so that
    values equal within tolerance sort the same way on both sides."""
    if v is None:
        return (0, 0, "")
    if isinstance(v, bool):
        return (1, int(v), "")
    if _is_number(v):
        f = float(v)
        if math.isnan(f):
            return (2, math.inf, "nan")
        return (2, float(f"{f:.6g}"), "")
    if isinstance(v, str):
        return (3, 0, v)
    if isinstance(v, (bytes, memoryview)):
        return (4, 0, bytes(v).hex())
    if isinstance(v, (list, tuple)):
        return (6, 0, repr([sort_key(x) for x in v]))
    return (5, 0, str(v))


def row_sort_key(row, skip=()):
    return tuple(sort_key(v) for i, v in enumerate(row) if i not in skip)


def rows_equal(rows_a, rows_b, ordered, columns=None, table=None, clock_tolerance_s=5.0):
    """Compare two row lists. Returns (equal, differing_count, first_diffs).
    ordered=False compares as multisets (both sorted by a total order first).
    columns/table select CLOCK_COLUMNS handling for state comparisons."""
    modes = {}
    if table is not None and columns is not None:
        for i, name in enumerate(columns):
            if (table, name) in CLOCK_COLUMNS:
                modes[i] = CLOCK_COLUMNS[(table, name)][0]
    skip = tuple(modes)  # clock columns never take part in the sort key
    if not ordered:
        rows_a = sorted(rows_a, key=lambda r: row_sort_key(r, skip))
        rows_b = sorted(rows_b, key=lambda r: row_sort_key(r, skip))
    diffs = []
    count = abs(len(rows_a) - len(rows_b))
    for ra, rb in zip(rows_a, rows_b):
        ok = len(ra) == len(rb)
        for i, (x, y) in enumerate(zip(ra, rb) if ok else ()):
            mode = modes.get(i)
            if mode == "ignore":
                continue
            same = clock_equal(x, y, clock_tolerance_s) if mode == "tolerance" else values_equal(x, y)
            if not same:
                ok = False
                break
        if not ok:
            count += 1
            if len(diffs) < 3:
                diffs.append({"a": [str(v) for v in ra], "b": [str(v) for v in rb]})
    if len(rows_a) != len(rows_b) and len(diffs) < 3:
        longer, side = (rows_a, "a") if len(rows_a) > len(rows_b) else (rows_b, "b")
        for r in longer[min(len(rows_a), len(rows_b)):][: 3 - len(diffs)]:
            diffs.append({"only_in_" + side: [str(v) for v in r]})
    return count == 0, count, diffs


# ── Connections ───────────────────────────────────────────────────────────────
class Result:
    def __init__(self):
        self.ok = True
        self.error_class = self.error_message = self.sqlstate = None
        self.tag = None
        self.rowcount = None
        self.columns = []   # [(name, type_oid)]
        self.rows = None
        self.truncated = False
        self.seconds = 0.0

    def status(self):
        if not self.ok:
            return f"ERR {self.sqlstate or self.error_class}: {(self.error_message or '').splitlines()[0][:50] if self.error_message else ''}"
        return f"ok {self.tag}" + (f" ({len(self.rows)} rows)" if self.rows is not None else "")

    def to_json(self, rows_max=200):
        d = {k: getattr(self, k) for k in ("ok", "error_class", "error_message", "sqlstate", "tag", "rowcount", "columns", "truncated", "seconds")}
        if self.rows is not None:
            d["row_count"] = len(self.rows)
            d["rows"] = [[v for v in r] for r in self.rows[:rows_max]]
        return d


class Side:
    """One database connection, as the upstream Postgres adapter makes it: autocommit on,
    a ClientCursor (client-side parameter filling)."""

    def __init__(self, label, host, port, dbname, user="postgres", timeout_s=60.0):
        self.label, self.host, self.port, self.dbname, self.user = label, host, port, dbname, user
        self.timeout_s = timeout_s
        self.conn = self.cur = None
        self.connect()

    def connect(self):
        import psycopg
        self.conn = psycopg.connect(host=self.host, port=self.port, dbname=self.dbname, user=self.user,
                                    autocommit=True, connect_timeout=10, cursor_factory=psycopg.ClientCursor)
        self.cur = self.conn.cursor()

    def close(self):
        try:
            self.conn.close()
        except Exception:
            pass

    def _do(self, sql, params, fetch_limit):
        import psycopg
        r = Result()
        t0 = time.perf_counter()
        try:
            self.cur.execute(sql, params) if params is not None else self.cur.execute(sql)
            r.tag, r.rowcount = self.cur.statusmessage, self.cur.rowcount
            if self.cur.description is not None:
                r.columns = [(c.name, c.type_code) for c in self.cur.description]
                if fetch_limit is None:
                    r.rows = self.cur.fetchall()
                else:
                    r.rows = self.cur.fetchmany(fetch_limit + 1)
                    if len(r.rows) > fetch_limit:
                        r.truncated, r.rows = True, r.rows[:fetch_limit]
        except psycopg.Error as e:
            r.ok, r.error_class, r.error_message, r.sqlstate = False, type(e).__name__, str(e), getattr(e, "sqlstate", None)
        r.seconds = time.perf_counter() - t0
        return r

    def run(self, sql, params=None, fetch_limit=None):
        """Execute with a client-side timeout; never raises."""
        if self.conn.closed or self.conn.broken:
            try:
                self.connect()
            except Exception as e:
                r = Result(); r.ok, r.error_class, r.error_message = False, type(e).__name__, f"reconnect failed: {e}"
                return r
        box = {}
        def work():
            try:
                box["r"] = self._do(sql, params, fetch_limit)
            except BaseException as e:  # a non-psycopg failure must not kill the run
                r = Result(); r.ok, r.error_class, r.error_message = False, type(e).__name__, str(e)
                box["r"] = r
        t = threading.Thread(target=work, daemon=True)
        t.start()
        t.join(self.timeout_s)
        if t.is_alive():
            try:
                self.conn.cancel()
            except Exception:
                pass
            t.join(5)
            r = Result(); r.ok, r.error_class = False, "Timeout"
            r.error_message = f"no answer after {self.timeout_s}s"
            if t.is_alive():  # abandon the stuck connection
                try:
                    self.connect()
                except Exception:
                    pass
            return r
        r = box["r"]
        if not r.ok:
            self._recover()
        return r

    def _recover(self):
        """After an error inside BEGIN..COMMIT, roll back so later statements are not poisoned
        (the real driver would have stopped; we want to keep going)."""
        try:
            import psycopg
            if self.conn.info.transaction_status == psycopg.pq.TransactionStatus.INERROR:
                self.cur.execute("ROLLBACK")
        except Exception:
            pass


# ── The run ───────────────────────────────────────────────────────────────────
class Report:
    def __init__(self, label_a, label_b):
        self.label_a, self.label_b = label_a, label_b
        self.statements, self.states, self.notes = [], [], []
        self.first_divergence = None
        self.slow_views = set()

    def all_equal(self):
        return all(s["equal"] for s in self.statements) and all(s["equal"] for s in self.states if not s.get("skipped"))


def compare_statement(sql, ra, rb, args):
    """Returns (equal, notes)."""
    notes = []
    if ra.ok != rb.ok:
        return False, ["one side errored"]
    if not ra.ok:
        if ra.sqlstate != rb.sqlstate:
            notes.append(f"both error, SQLSTATE differs: {ra.sqlstate} vs {rb.sqlstate}")
        return True, notes
    equal = True
    if CLOCK_STATEMENT_MARKER in sql:
        notes.append("command tag ignored: refill touches rows only after wall-clock seconds pass")
    elif ra.tag != rb.tag:
        equal = False
        notes.append(f"command tag differs: {ra.tag!r} vs {rb.tag!r}")
    if (ra.rows is None) != (rb.rows is None):
        return False, notes + ["only one side returned rows"]
    if ra.rows is not None:
        if [c[0] for c in ra.columns] != [c[0] for c in rb.columns]:
            return False, notes + [f"columns differ: {[c[0] for c in ra.columns]} vs {[c[0] for c in rb.columns]}"]
        if [c[1] for c in ra.columns] != [c[1] for c in rb.columns]:
            notes.append("column type OIDs differ (not counted)")
        ok, count, diffs = rows_equal(ra.rows, rb.rows, has_top_level_order_by(sql))
        if not ok:
            equal = False
            notes.append(f"{count} differing rows ({len(ra.rows)} vs {len(rb.rows)}); first: {diffs[:3]}")
    return equal, notes


def step(report, sid, sql, side_a, side_b, args, params=None):
    ra = side_a.run(sql, params)
    rb = side_b.run(sql, params)
    equal, notes = compare_statement(sql, ra, rb, args)
    if not equal and report.first_divergence is None:
        report.first_divergence = sid
    report.statements.append({"id": sid, "sql": sql if params is None else sql % params if "%s" in sql else sql,
                              "a": ra, "b": rb, "equal": equal, "notes": notes})
    return ra, rb


def list_relations(side_b):
    r = side_b.run("SELECT table_name, table_type FROM information_schema.tables "
                   "WHERE table_schema = 'public' ORDER BY table_type, table_name")
    assert r.ok, r.error_message
    return [(n, t) for n, t in r.rows]


def compare_state(report, label, side_a, side_b, args):
    """Compare every Postgres table and view; IDB is just asked for SELECT * FROM each."""
    for name, ttype in list_relations(side_b):
        is_view = ttype == "VIEW"
        limit = args.view_rows_max if is_view else None
        sql = f'SELECT * FROM "{name}"'
        entry = {"id": f"state:{label}:{name}", "relation": name, "kind": ttype.lower(), "equal": True, "skipped": False, "detail": ""}
        if name in report.slow_views:
            ra = rb = Result()
            entry["skipped"] = True
            entry["detail"] = "skipped: timed out on Postgres at an earlier checkpoint (--timeout-s)"
        else:
            rb = side_b.run(sql, fetch_limit=limit)  # Postgres first: a view slow there is skipped on both
            ra = Result() if rb.error_class == "Timeout" else side_a.run(sql, fetch_limit=limit)
            if rb.error_class == "Timeout":
                report.slow_views.add(name)
                entry["skipped"] = True
                entry["detail"] = f"skipped: Postgres timed out after {args.timeout_s}s (view too expensive to read whole)"
        if entry["skipped"]:
            pass
        elif not ra.ok or not rb.ok:
            entry["equal"] = ra.ok == rb.ok and not ra.ok
            entry["detail"] = f"{report.label_a}: {ra.status()}; {report.label_b}: {rb.status()}"
        elif ra.truncated or rb.truncated:
            entry["skipped"] = True
            entry["detail"] = f"view has more than --view-rows-max={args.view_rows_max} rows; not compared"
        else:
            if [c[0] for c in ra.columns] != [c[0] for c in rb.columns]:
                entry["equal"] = False
                entry["detail"] = f"columns differ: {[c[0] for c in ra.columns]} vs {[c[0] for c in rb.columns]}"
            else:
                ok, count, diffs = rows_equal(ra.rows, rb.rows, False, [c[0] for c in rb.columns], name, args.clock_tolerance_s)
                entry["equal"] = ok
                entry["detail"] = "" if ok else f"{count} differing rows ({len(ra.rows)} vs {len(rb.rows)}); first 3: {diffs}"
        if not entry["equal"] and report.first_divergence is None:
            report.first_divergence = entry["id"]
        entry["rows_a"] = len(ra.rows) if ra.rows is not None else None
        entry["rows_b"] = len(rb.rows) if rb.rows is not None else None
        report.states.append(entry)


def check_inputs_unmodified():
    """Assert the repo copy of the SQL equals the upstream checkout byte for byte."""
    up, mine = UPSTREAM_DIR / "sql", SQL_DIR
    files = sorted(p.relative_to(up) for p in up.rglob("*") if p.is_file())
    mine_files = sorted(p.relative_to(mine) for p in mine.rglob("*") if p.is_file())
    if files != mine_files:
        raise SystemExit(f"SQL file lists differ: upstream {files} vs repo {mine_files}")
    for f in files:
        if (up / f).read_bytes() != (mine / f).read_bytes():
            raise SystemExit(f"{f} differs from the upstream checkout")
    return len(files)


def run_equivalence(side_a, side_b, args):
    report = Report(args.label_a, args.label_b)
    through = STAGES.index(args.through)
    for stage in STAGES[:4]:
        if STAGES.index(stage) > through:
            break
        for fname in FILES_BY_STAGE[stage]:
            for n, stmt in enumerate(split_statements((SQL_DIR / fname).read_text(encoding="utf8")), 1):
                step(report, f"{fname}#{n}", stmt, side_a, side_b, args)
            compare_state(report, f"after {fname}", side_a, side_b, args)
        if stage == "seeds":
            step(report, "fresh_start#inputs", INPUTS_SQL, side_a, side_b, args)
            compare_state(report, "after inputs", side_a, side_b, args)
    def frames(label):
        for pid in VIEWERS[: args.frames]:
            sid = f"{label}:frame-p{pid}"
            step(report, sid, RENDER_SQL, side_a, side_b, args, params=(pid,))
    if through >= STAGES.index("frame") and args.frames:
        frames("seeds")
    if through >= STAGES.index("tick"):
        tick_stmts = split_statements((SQL_DIR / "tick.sql").read_text(encoding="utf8"))
        for k in range(1, args.ticks + 1):
            time.sleep(args.tick_interval_s)  # keep the 0.5 s shot cooldown out of the comparison
            step(report, f"tick{k}:inputs", TICK_PRE_SQL, side_a, side_b, args)
            for n, stmt in enumerate(tick_stmts, 1):
                step(report, f"tick{k}:tick.sql#{n}", stmt, side_a, side_b, args)
            compare_state(report, f"after tick {k}", side_a, side_b, args)
        if args.frames:
            frames(f"tick{args.ticks}")
    return report


# ── Output ────────────────────────────────────────────────────────────────────
def print_report(report, out=sys.stdout):
    la, lb = report.label_a, report.label_b
    w = 28
    print(f"{'statement':<{w}} {'first 60 chars':<60} {la:<26} {lb:<26} equal", file=out)
    for s in report.statements:
        text = re.sub(r"\s+", " ", s["sql"])[:60]
        print(f"{s['id']:<{w}} {text:<60} {s['a'].status()[:26]:<26} {s['b'].status()[:26]:<26} {'yes' if s['equal'] else 'NO'}", file=out)
    print("\nstate comparisons (every table and view of the Postgres side):", file=out)
    for s in report.states:
        flag = "skipped" if s["skipped"] else ("yes" if s["equal"] else "NO")
        print(f"{s['id']:<50} rows {s['rows_a']}/{s['rows_b']}  equal: {flag}  {s['detail'][:300]}", file=out)
    n = len(report.statements)
    eq = sum(1 for s in report.statements if s["equal"])
    se = sum(1 for s in report.states if s["equal"] and not s["skipped"])
    st = sum(1 for s in report.states if not s["skipped"])
    print(f"\nstate checks equal: {se} of {st}; skipped views: {sum(1 for s in report.states if s['skipped'])}", file=out)
    print("clock-dependent columns: " + "; ".join(f"{t}.{c} [{m}: {why}]" for (t, c), (m, why) in CLOCK_COLUMNS.items()), file=out)
    print(f"equal: {eq} of {n} statements; first divergence: {report.first_divergence or 'none'}", file=out)


def report_json(report, args, extra):
    return {
        "labels": [report.label_a, report.label_b], "args": {k: str(v) for k, v in vars(args).items()},
        "first_divergence": report.first_divergence, "all_equal": report.all_equal(), "info": extra,
        "clock_columns": {f"{t}.{c}": {"mode": m, "reason": why} for (t, c), (m, why) in CLOCK_COLUMNS.items()},
        "statements": [{"id": s["id"], "sql": s["sql"], "equal": s["equal"], "notes": s["notes"],
                        report.label_a: s["a"].to_json(), report.label_b: s["b"].to_json()} for s in report.statements],
        "states": report.states,
    }


# ── Process management ────────────────────────────────────────────────────────
def pg_ctl(*a):
    return subprocess.run(["pg_ctl", "-D", str(PG_ROOT / "pgdata"), *a], capture_output=True, text=True)


def start_postgres():
    """Returns True if this call started the cluster (so the caller stops it)."""
    if pg_ctl("status").returncode == 0:
        return False
    opts = f"-p {PG_PORT} -c listen_addresses=localhost -c unix_socket_directories={PG_ROOT / 'sock'}"
    r = pg_ctl("start", "-w", "-l", str(PG_ROOT / "pg.log"), "-o", opts)
    if r.returncode != 0:
        raise SystemExit(f"pg_ctl start failed: {r.stderr}")
    return True


def admin(sql):
    import psycopg
    with psycopg.connect(host="localhost", port=PG_PORT, dbname="postgres", user="postgres", autocommit=True) as c:
        c.execute(sql)


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def start_idb(binary):
    port = free_port()
    proc = subprocess.Popen([binary, "--listen", f"127.0.0.1:{port}"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    deadline = time.time() + 30
    while time.time() < deadline:
        if proc.poll() is not None:
            raise SystemExit(f"idb-pgserver exited with {proc.returncode}")
        try:
            socket.create_connection(("127.0.0.1", port), timeout=1).close()
            return proc, port
        except OSError:
            time.sleep(0.2)
    proc.kill()
    raise SystemExit("idb-pgserver did not listen within 30 s")


def stop_process(proc):
    proc.terminate()
    try:
        proc.wait(10)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("--idb-server", help="path to the idb-pgserver binary")
    p.add_argument("--self-check", action="store_true", help="Postgres against Postgres (two fresh databases)")
    p.add_argument("--through", choices=STAGES, default="tick")
    p.add_argument("--ticks", type=int, default=3)
    p.add_argument("--frames", type=int, default=4, help="players rendered (1..4) at each frame checkpoint")
    p.add_argument("--tick-interval-s", type=float, default=0.6, help="sleep before each tick (shot cooldown is 0.5 s)")
    p.add_argument("--clock-tolerance-s", type=float, default=5.0)
    p.add_argument("--view-rows-max", type=int, default=5000)
    p.add_argument("--timeout-s", type=float, default=60.0)
    p.add_argument("--json", help="write the full report here")
    args = p.parse_args(argv)
    if args.frames < 0 or args.frames > len(VIEWERS):
        p.error("--frames must be 0..4")
    if not args.self_check and not args.idb_server:
        p.error("give --idb-server PATH or --self-check")
    args.label_a = "PG-B" if args.self_check else "IDB"
    args.label_b = "PG"

    n_files = check_inputs_unmodified()
    print(f"input SQL: {n_files} files in {SQL_DIR} are byte-equal to {UPSTREAM_DIR / 'sql'}")
    print("cursor class: psycopg.ClientCursor on both sides (client-side parameter filling), autocommit on")
    # IDB has no time zones: its now() is UTC. The Postgres side runs at UTC too,
    # so a TIMESTAMP DEFAULT NOW() column compares without a fixed offset.
    print("time zone: the Postgres database is set to UTC (ALTER DATABASE ... SET timezone), as IDB's now() is UTC")

    info, proc, started_pg, dbs, sides = {}, None, False, [], []
    try:
        started_pg = start_postgres()
        db_b = f"equiv_{os.getpid()}"
        admin(f"CREATE DATABASE {db_b}"); dbs.append(db_b)
        admin(f"ALTER DATABASE {db_b} SET timezone = 'UTC'")
        side_b = Side(args.label_b, "localhost", PG_PORT, db_b, timeout_s=args.timeout_s); sides.append(side_b)
        if args.self_check:
            db_a = f"equiv_{os.getpid()}_b"
            admin(f"CREATE DATABASE {db_a}"); dbs.append(db_a)
            admin(f"ALTER DATABASE {db_a} SET timezone = 'UTC'")
            side_a = Side(args.label_a, "localhost", PG_PORT, db_a, timeout_s=args.timeout_s)
        else:
            mtime = time.strftime("%Y-%m-%d %H:%M:%S", time.localtime(os.path.getmtime(args.idb_server)))
            print(f"idb-pgserver: {args.idb_server} (mtime {mtime})")
            info["idb_server"], info["idb_server_mtime"] = args.idb_server, mtime
            proc, port = start_idb(args.idb_server)
            print(f"started idb-pgserver pid {proc.pid} on 127.0.0.1:{port}")
            side_a = Side(args.label_a, "127.0.0.1", port, "postgres", timeout_s=args.timeout_s)
        sides.append(side_a)
        report = run_equivalence(side_a, side_b, args)
    finally:
        for s in sides:
            s.close()
        if proc is not None:
            stop_process(proc)
        for db in dbs:
            try:
                admin(f"DROP DATABASE IF EXISTS {db} WITH (FORCE)")
            except Exception as e:
                print(f"could not drop {db}: {e}", file=sys.stderr)
        if started_pg:
            pg_ctl("stop", "-m", "fast", "-w")
    print_report(report)
    if args.json:
        Path(args.json).write_text(json.dumps(report_json(report, args, info), indent=1, default=str))
    return 0 if report.all_equal() else 1


if __name__ == "__main__":
    sys.exit(main())
