# DoomBench

DoomBench draws a 3D view of a small map as text, 80 columns by 25 rows.
One SQL query draws each frame. The game state is in tables. The bench
measures how fast each preset answers that query.

## The rule: frames come from SQL only

The client may do four things at frame time:

1. send SQL,
2. read rows of shape `(r, col, ch)`,
3. join the characters of each screen row in column order,
4. print.

The client does no ray math, no map lookup and no wall test at frame time.
`interchangedb::doombench::assemble_frame` rejects rows that are not exactly
`(r, col, ch)` for every cell, in order. The test
`frame_rows_have_the_required_shape` enforces this.

Two things are allowed outside a frame:

- The loader builds the `rays` table once, with a fixed integer formula
  (see the top of `src/doombench.rs`). It uses no floating point, so the table
  is the same on every machine. A test pins its checksum.
- Movement runs between frames. It reads the player and the forward step from
  SQL, then sends one UPDATE with literal numbers. A step into a wall is
  dropped. (A subquery in UPDATE WHERE is not supported yet.)

## Tables

| Table | Columns | Rows |
|-------|---------|------|
| `map` | `cell`, `wall` | 256 (16 by 16) |
| `player` | `id`, `x`, `y`, `angle` | 1 |
| `rows` | `r` | 25 |
| `moves` | `angle`, `dx`, `dy` | 64 |
| `rays` | `angle`, `col`, `i`, `ox`, `oy`, `dist` | 327,680 |

One tile is 1024 units. There are 64 view angles, 80 columns and 64 steps per
ray. `rays` has an index on `angle`.

## How to run

```
cargo run --release --bin doombench -- --preset all
cargo run --release --bin doombench -- --preset default --frames 5 --script wwd --print
cargo test --release --test it -j 2 doombench
```

Flags: `--preset <name|all>` (repeatable), `--frames N` (1 to 300),
`--planner <rule-based|selinger|memo|all>` and `--exec-model <volcano|push|batch|all>` (both default to `all`; the models' `all` is volcano and push), `--script <keys of w a s d>`, `--print`, `--record <file>`, `--json <file>`.
Without `--json`, the result goes to `results/doombench/<UTC stamp>.json`.

Measurement: a configuration is one (preset, planner, execution model). With
the defaults that is 2 presets x 3 planners x 2 models = 12 configurations
(`lsm-rows` is skipped by `all`, see below). One round runs every
configuration once, in this fixed order: presets in registry order, then
planners (rule-based, selinger, memo), then models (volcano, push). There are
3 rounds. Each preset is loaded once; the session switches planner and model
with `set_planner` and `set_execution_model`, so no reload is needed. A run
draws 20 warm-up frames, then N timed frames along a fixed key script.

`--frames` accepts 1 to 300. Each key step updates the player row and adds a
version of it, one database per preset is reused for the whole run, and a scan
over more than 10,000 pages fails (Q-66). At the limit a preset gets
6 configurations x 3 rounds x (20 warm-up + 300 timed + 2 resets) = 5,796
updates (`player_updates_per_preset_max()`, from the bench's own constants),
which the test `a_long_run_of_player_updates_still_renders` proves safe.

`--print` and `--record` keep the timed frames of the first configuration's
first round only (first preset, first planner, first execution model, round
1). The result file's `recorded` field names that preset, planner, execution
model and round (it is `null` when neither flag is used). `--help` says the
same.

Default `--frames` is 100. At about 70 ms per frame, 12 configurations x 3
rounds x 120 frames is about 5 to 6 minutes of frames; with the load of two
presets (about 30 s each) and the key steps between frames, the default run
should take about 15 minutes at most. 100 timed frames are enough for a p50;
the nearest-rank p99 of 100 frames is the 99th of the 100 sorted times, so
the slowest frame is not in it; the result file also has `frame_ms_max`.

The commit id in the result file is the checkout's HEAD when the run started
(it is read once, before loading). Output paths may be any bytes; flag names
and the other values must be UTF-8.

The result file has `configurations` (one entry per cell, with the EXPLAIN
text of the frame query once), `measurements` (one entry per cell and round:
frames per second, p50, p99, max), `skipped`, and machine facts (cores, RAM,
commit). Output files must be new: the bench opens `--record` and `--json` (or the
default result name) with "create new" before it loads anything, and it never
overwrites. A name that exists in any form (a file, a directory, a hard link
or a symbolic link), or the same new name given twice, stops the run with a
message and a non-zero exit. A file the bench had just created stays
(empty) and the message names it; remove it by hand.

To write or update the golden files in `tests/golden/`, run the tests with
`DOOMBENCH_BLESS=1`.

## SQL limits that shaped the query

These are limits of this database today. The query is written around them.

- No `WITH`, so no recursive grid walk: the rays are precomputed as rows.
- No window functions, no `string_agg`: the client joins the characters.
- No float type and no trig: the loader fills `rays` with integers.
- No subquery in `UPDATE ... WHERE`: movement is two reads and one UPDATE.

## Every change from the drafts

The drafts are `setup.sql`, `frame_a.sql` and `move.sql` in
`~/.cache/idb-prep/doombench/`. They were never run against the binder. The
final query differs in these ways.

Tables and loader
- `map(cell, x, y, wall)` became `map(cell, wall)`: x and y are not needed.
- `rays` has the composite key `PRIMARY KEY (angle, col, i)`, because every
  table needs a primary key.
- The index on `rays(angle)` is created before the load, not after (scan
  limit, limit 1 below).
- New table `moves(angle, dx, dy)`, 64 rows: the forward step for each angle
  (the centre column, step 1). The draft read it from a `turn` table or from
  `rays`.
- The `dirs` table and `frame_b.sql` (the grid walk) are not used: no `WITH`.
- The ray step is 320 units (0.31 tile), so a ray of 64 steps reaches 20
  tiles and always meets a border wall.
- The player starts at tile (2, 2) facing east. Turning and walking use
  literals in an UPDATE; the draft's `CASE` in `SET` is not used.

Frame query
- Wall height numerator: 8192 became 32768. With 8192, a wall 8 tiles away
  had height 1 and most of the room was blank. With 32768, a wall 1 tile away
  fills the screen and a wall 10 tiles away is still 3 rows tall.
- Shading cutoffs: 2048 and 4096 became 3072 and 6144 (3 and 6 tiles), so the
  three shades `#`, `=` and `-` all show in a normal room.
- One more derived table (`x`) so that `32768 / x.dist` divides a plain
  column, not an aggregate (limit 4).
- The angle comes from a scalar subquery in WHERE,
  `ry.angle = (SELECT pa.angle FROM player pa WHERE pa.id = 1)`, instead of
  `rays r, player p WHERE r.angle = p.angle` (limit 2). `player` is still
  cross joined (`pl.id = 1`) for x and y (limit 3).
- Table aliases changed (`ry`, `pl`, `mp`, `sc`, `g`, `x`, `h`) so that no alias
  equals a column name.

## The EXPLAIN gap

`EXPLAIN` does not resolve scalar subqueries, so `EXPLAIN` of the frame query
shows the angle subquery unresolved and, under the rule-based planner,
`SeqScan(rays)`, while a real run resolves the angle first and reads `rays`
through the `rays_angle` index. This gap is filed as Q-67 (tracker task 117).
The session does not expose the executed plan, so the result file stores two
plans per configuration:

- `explain` is the plain `EXPLAIN` of the frame query as written. It shows the
  angle subquery and is not the plan that runs.
- `explain_with_angle_literal` is the `EXPLAIN` of the frame query with the
  player's angle spliced in as a literal, the same substitution execution
  makes. It is the plan that runs.

## SQL limits hit in phase 1

Each limit below forced a change to the query or the table design. No
planner, binder, executor or engine code was changed.

1. `Storage corrupted: Scan exceeded 10000 pages`. A B+Tree scan stops after
   10,000 leaf pages (`MAX_SCAN_PAGES`, `crates/idb-storage`). The 327,680-row
   `rays` table is bigger than that, so any full scan of it fails. This broke
   `CREATE INDEX ... ` after the load (a backfill is one scan). Change: the
   index is created before the load.
2. `FROM rays ry, player pl WHERE ry.angle = pl.angle` plans a hash join with
   `SeqScan(rays)`, which hits limit 1. `FROM player pl JOIN rays ry ON ...`
   plans an index nested loop join, but the Selinger planner still picks the
   scan. Change: the frame query selects rays with
   `ry.angle = (SELECT pa.angle FROM player pa WHERE pa.id = 1)`, which all
   three planners answer from the index.
3. `binder: expression shape unsupported: Subquery(...)`: a scalar subquery
   inside a SELECT-list or arithmetic expression. It works only in a WHERE
   comparison. Change: `player` is cross joined (`pl.id = 1`) to read x and y.
4. `cannot infer type of expression (8192 / c1)`: arithmetic on the result of
   an aggregate in the same SELECT (`8192 / MIN(dist)`). Change: one more
   derived table, so the division reads a plain column.
5. `rays WHERE angle = a AND col = 40 AND i = 1` is a full scan under the memo
   planner (limit 1). Change: the forward steps are a separate 64-row table
   `moves`, filled from the same formula.
6. Every table needs a primary key. `rays` uses `PRIMARY KEY (angle, col, i)`.

## First numbers

Run file: `results/doombench/20261213T041403Z.json` (the recorded frames, see `recorded` in the JSON, are in the
`.txt` beside it). Commit `bd06ba05` (HEAD when the run started),
date 20261213 (UTC). 4 cores, 15 GiB RAM laptop,
release build, 100 timed frames per round after 20 warm-up frames, 3 rounds,
key script `wwwdwwwdwwaaawwwsd`. Total run time 323 seconds (5.4 minutes, loading
included). Another agent's builds may have been running on the machine, so
the numbers are rough. Median, min and max frames per second are over the
three rounds; p50, p99 and max (ms) are from the median round.

| Preset | Planner | Model | Median fps | Min fps | Max fps | p50 ms | p99 ms | max ms |
|---|---|---|---|---|---|---|---|---|
| default | rule-based | volcano | 21.7 | 12.2 | 22.0 | 41.4 | 68.3 | 79.5 |
| default | rule-based | push | 20.5 | 11.4 | 21.1 | 42.1 | 83.7 | 84.6 |
| default | selinger | volcano | 21.1 | 14.6 | 21.8 | 41.7 | 85.3 | 86.2 |
| default | selinger | push | 13.0 | 11.6 | 19.8 | 76.0 | 107.9 | 120.1 |
| default | volcano-memo | volcano | 13.2 | 12.1 | 21.7 | 75.1 | 125.1 | 128.7 |
| default | volcano-memo | push | 12.3 | 12.3 | 20.4 | 81.2 | 122.8 | 150.2 |
| postgres-like | rule-based | volcano | 13.8 | 11.8 | 22.6 | 75.2 | 112.2 | 120.4 |
| postgres-like | rule-based | push | 21.2 | 13.7 | 21.7 | 42.0 | 86.1 | 87.4 |
| postgres-like | selinger | volcano | 18.7 | 12.8 | 21.9 | 48.4 | 89.9 | 95.7 |
| postgres-like | selinger | push | 12.7 | 12.6 | 21.6 | 80.3 | 114.9 | 115.7 |
| postgres-like | volcano-memo | volcano | 14.9 | 14.6 | 21.0 | 71.3 | 107.7 | 131.6 |
| postgres-like | volcano-memo | push | 17.7 | 11.9 | 21.6 | 50.0 | 104.1 | 105.7 |

The fastest configuration (default, rule-based, volcano, 21.7 frames per second) is 1.8 times the slowest (default, volcano-memo, push, 12.3); the largest spread across rounds of one configuration (postgres-like, rule-based, volcano: 11.8 to 22.6) is about as large as or larger than that gap, so the table does not rank the configurations reliably.

Numbers in this table, once measured, are rough if another build is running; they are retaken on a quiet machine.

`lsm-rows` is not in this table (task Q-65). On the same laptop its load of
the 327,680 `rays` rows took 824 seconds (the B+Tree presets take about 30
seconds), and a frame then took more than 30 seconds: 20 warm-up frames did
not finish in 11 minutes. `--preset all` skips it (the constant
`PRESETS_TOO_SLOW` in `src/bin/doombench.rs`; the JSON lists it under
`skipped` with the reason). `--preset lsm-rows` still runs it. At small scale
(4 view angles, 20,480 rows) it loads in about 1.4 seconds and gives the same
frames as the other presets (test `doombench_equivalence_every_preset_small`).

The scan limit (task Q-66): a B+Tree scan stops after 10,000 leaf pages, so
any full scan of the full `rays` table fails. See limit 1 above.

## What phase 2 needs

- `WITH` and `WITH RECURSIVE`
- window functions
- `CAST`
- a float type
- scalar functions (`sin`, `cos`, `abs`, `floor`, `round`)
- `string_agg`
- `generate_series`
- `SELECT` without `FROM`
- `GROUP BY` and `ORDER BY` on expressions
- a subquery in `UPDATE ... WHERE`
