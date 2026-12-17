# DOOMbench Postgres equivalence harness (DB-28)

`equiv.py` runs the upstream DOOMbench SQL (unmodified, from `tests/doombench_upstream/sql/`) on
IDB and on Postgres 18 and says, per statement and per table, whether IDB's answer equals
Postgres's. It replaces "ran without an error" with "gave the same result".

## Run

```
# Postgres against Postgres: proves the tool and the comparison rules
~/.cache/idb-doombench/venv/bin/python scripts/doombench/equiv.py --self-check

# IDB against Postgres
~/.cache/idb-doombench/venv/bin/python scripts/doombench/equiv.py \
    --idb-server /path/to/idb-pgserver --through tick --ticks 1 --frames 1 --json out.json
```

It starts the private Postgres cluster (`~/.cache/idb-doombench/pgdata`, port 54329) if it is
not running, makes a fresh database `equiv_<pid>`, drops it at the end, and stops the cluster
only if it started it. It starts `idb-pgserver` on a free port and stops it by process id.
At start it checks that the repo SQL is byte-equal to `~/.cache/idb-doombench/upstream/sql/`.

Options: `--through schema|sprites|renderer|seeds|frame|tick` (driver order, default `tick`),
`--scenario default|shots` (default),
`--ticks N` (3; 12 for `shots`), `--frames N` (players 1..N rendered, 4), `--tick-interval-s` (0.6),
`--clock-tolerance-s` (5), `--view-rows-max` (5000), `--timeout-s` (60), `--json PATH`.

Self-test (no database, no psycopg): `python3 -m unittest discover -s scripts/doombench -p 'test_*.py'`.

## What it does

Order and splitting follow upstream `benchmark.py`: `schema.sql`, `sprites/player.sql`,
`sprites/slug.sql`, `renderer.sql` (`prepare`), then `seeds/complex_map.sql`,
`seeds/static_players.sql`, the `inputs` insert (`_fresh_start`), the frame query for players
1..N, then per tick `UPDATE inputs SET action = 'x'` and the statements of `tick.sql` (what
`bench_ticks` does), then the frames again. Files are split with the driver's
`_split_statements` and sent one statement per message. (The driver sends the schema,
sprites and renderer files whole; we split them so each statement is scored.) Both sides use
`psycopg.ClientCursor` with autocommit on, so parameters are filled in on the client and both
sides see identical text. After an error inside `BEGIN`, the harness sends `ROLLBACK` and goes on.

## Reading the output

Statement table: id (`file#n`, `tickK:tick.sql#n`, `...:frame-pN`), first 60 characters, status
on each side (`ok <tag> (rows)` or `ERR <sqlstate>: message`), equal yes/no.
Equal means: both ok or both error; same command tag; same column names; same rows (ordered
if the statement has a top-level `ORDER BY`, else as multisets). Floats match within 1e-9
relative or absolute, numerics by value, text exact, NULL equals NULL. Differing column type
OIDs are noted in the JSON but do not fail a statement.

State table: after each file and each tick, every table and view that exists in Postgres
(`information_schema`, schema `public`) is fetched from both sides, sorted in Python and compared.
A line shows the row counts and, if different, the count of differing rows and the first 3.
Views with more than `--view-rows-max` rows are skipped and listed as skipped.

Last line: `equal: X of N statements; first divergence: <id>`. After that id, later
state differences may follow from it. Exit code 0 only if every statement and state check is equal.

## Wall-clock columns

`inputs.timestamp`, `players.last_ammo_refill` and `players.last_shot_time` are compared as
numbers/timestamps within `--clock-tolerance-s`. `players.ammo` is not compared: the refill
statement in `tick.sql` adds `floor((now - last_ammo_refill)/2)` bullets, which depends on
wall-clock seconds. The command tag of that refill statement is ignored for the same reason.
The shot cooldown (0.5 s) is kept out of the comparison by sleeping `--tick-interval-s`
(0.6) before each tick. All of this is printed in the report.

## Scenario `shots` (DB-58)

`--scenario shots` replaces the single `UPDATE inputs SET action = 'x'` before each tick with
one `UPDATE inputs SET action = ... WHERE player_id = N` per player (the driver's form), from
the fixed table `SHOTS_SCENARIO` in `equiv.py`: 12 ticks of moves (`w`, `s`), turns (`a`, `d`),
idle (space) and shots (`x`). Ticks 3, 5, 7, 9 and 11 have two or more shooters in one tick, so
`bullet_id_renaming` is used in a live run. Ticks are 0.6 s apart, so the 0.5 s cooldown never
blocks a shot. The report prints the scenario name.

## Relaxed rules (DB-56)

Two differences are not wrong answers, so two rules relax the state comparison. Every report
prints one line per rule with the number of rows where it was used (0 when unused).

- `bullet_id_renaming`: `mobs.id` is an identity column; with two or more shots in one tick
  Postgres hands out ids in heap order and IDB in key order. Bullet ids (`mobs.id` where
  `kind = 'bullet'`, and `collisions.bullet_id`) are compared as names: IDB bullet ids are
  mapped one-to-one to Postgres ids, new bullets paired by their other columns, and the
  mapping is kept for the whole run, so a bullet must keep its pair on every later tick (a
  bullet gone on one side only is a divergence). The mapping is shared by all tables of a
  check. Ids of non-bullet mobs (`players.id`, `collisions.player_id`, player rows of `mobs`)
  must match exactly.
- `minimap_tie_order`: `minimap.row` is `string_agg(ch, '' ORDER BY x)` over one row per mob
  on a tile, so a player and its new bullet on one tile tie on `x` and print `1*` in
  Postgres and `*1` in IDB. For `minimap.row` and `screen.full_row` only, two strings are
  equal if they have the same length and the span from the first to the last differing
  index is at most 3 characters, is a permutation of the other side's span, and holds only
  mob icons (`1234*`). Any other difference still fails.

## Not covered

The replay scenario (`seeds/replay_players.sql` and its input cycle), concurrency, and the extended query protocol (client-side parameters only).

The fresh Postgres database runs with `timezone = 'UTC'` (`ALTER DATABASE ... SET
timezone`). IDB has no time zones and its `now()` is UTC, so a `TIMESTAMP DEFAULT
NOW()` column such as `inputs.timestamp` compares without a fixed offset.

## Measured runs of the rivals (DB-65)

`run_rivals.py ADAPTER` runs upstream `benchmark.py` unmodified against a rival in Docker, with
upstream's default setup. Adapters: `postgres` (Postgres 18), `pg_duckdb` (image pinned to
`pgduckdb/pgduckdb:17-v1.1.1`, because the upstream default `17-main` failed in
`sprites/player.sql`), `pg_to_duckdb_etl` (Postgres plus a DuckDB copy every second).
It never uses the system Postgres at `/run/postgresql`. Add `--dry-run` to see the commands.

```
V=~/.cache/idb-doombench/venv/bin/python
$V scripts/doombench/run_rivals.py postgres --out runs/pg-1                # upstream sizes
$V scripts/doombench/run_rivals.py pg_duckdb --out runs/duck-1
$V scripts/doombench/run_rivals.py pg_to_duckdb_etl --out runs/etl-1
$V scripts/doombench/run_upstream.py                                       # IDB (needs IDB_PGSERVER)
```

A smoke run adds `--duration 20 --viewers 1 --replay-duration 5`. If your shell is not in the
`docker` group and `sg` is missing, put the commands in a script and run `newgrp docker < script.sh`.

For a measured run: use a quiet machine and wait until `uptime` shows a load under 0.5. Do the
same run 3 times (3 passes) for each system, one system at a time, and interleave the systems
between passes. Run `uptime` before and after each pass and save the output next to the JSON
(`uptime > runs/pg-1/load.txt`). Do not run builds or other benchmarks at the same time.
Test: `python3 -m unittest discover -s scripts/doombench -p 'test_run_rivals.py'`. The gate
`pyunit` stage discovers only `scripts/factory`, so it does not run this test.
