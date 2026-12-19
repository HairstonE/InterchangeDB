# DOOMbench results

This file records measured runs of CedarDB's DOOMbench
(<https://github.com/cedardb/DOOMbench>, MIT license) on InterchangeDB (IDB),
Postgres, and DuckDB. The newest run is first.

## Second score: 2026-12-19

### Result

Each cell is pass 1 / pass 2 / pass 3, interleaved as in the first score.

| System | DoomScore | Static FPS | Static frame p50 (ms) | Ticks per second | Lag p50 (ms) | Mixed FPS | Mixed ticks per second |
|---|---|---|---|---|---|---|---|
| IDB, no log sync | 2.1 / 1.9 / 2.1 | 5.9 / 6.1 / 6.0 | 557 / 542 / 534 | 36.6 / 35.8 / 33.6 | 225 / 222 / 224 | 4.7 / 4.4 / 4.7 | 15.7 / 15.3 / 15.5 |
| IDB, log sync at every commit | 1.0 / 1.1 / 1.2 | 6.0 / 6.0 / 6.1 | 549 / 536 / 549 | 11.2 / 11.3 / 11.4 | 293 / 283 / 283 | 4.2 / 4.4 / 4.7 | 8.5 / 8.8 / 8.7 |
| Postgres 18 | 0.0 / 0.0 / 0.0 | 0.4 / 0.4 / 0.4 | 10791 / 10731 / 10688 | 3.8 / 3.9 / 4.0 | 5813 / 5895 / 5835 | 0.3 / 0.3 / 0.3 | 4.6 / 4.9 / 5.0 |
| pg_duckdb | 0.1 / 0.1 / 0.1 | 0.3 / 0.3 / 0.3 | 12549 / 12600 / 12640 | 15.5 / 15.7 / 15.1 | 6841 / 6857 / 6974 | 0.2 / 0.2 / 0.2 | 14.1 / 14.0 / 13.8 |
| Postgres to DuckDB pipeline | 0.4 / 0.4 / 0.4 | 8.9 / 9.0 / 9.2 | 432 / 431 / 416 | 4.1 / 4.1 / 4.3 | 1064 / 1052 / 1047 | 5.2 / 5.4 / 5.3 | 2.5 / 2.5 / 2.6 |

No run had a lag timeout. The replay part drew 42 to 47 frames in 10 seconds
on IDB without log sync, 58 to 60 on IDB with log sync, 2 on Postgres and on
pg_duckdb, and 51 to 53 on the pipeline.

IDB has the highest DoomScore on this machine, about 5 times the score of
the Postgres to DuckDB pipeline. Against the first score, IDB without log
sync went from 0.3 to about 2.1. The static frame rate about doubled, the
mixed frame rate rose from about 1.2 to about 4.6, and the mixed tick rate
rose from about 8.3 to about 15.5. The pipeline still draws a static frame
faster (about 425 ms against about 545 ms), but it runs about 2.5 ticks per
second in the mixed part, and the score multiplies the two.

### What changed in IDB since the first score

- Filters are pushed into derived tables, joins, and recursive walks.
- Sharing keys of derived tables are computed once.
- A plan cache keyed by statement text and schema version.
- Base table scans inside a recursive step are read once per statement.
- Version cleanup: a registry of live snapshots, the interval prune rule,
  and a prune of old row versions at commit (on for B+Tree presets in the
  server).

The repeated frame on one connection, measured alone on the quiet machine,
went from 0.49 s at the first score to 0.24 s.

### What makes this score valid

- The driver and the SQL are the same unmodified upstream files as in the
  first score (driver commit `1dd927c`).
- The comparison tool ran the upstream statements with 12 ticks and shots on
  the measured build (`main` at `39b69f4`) and on Postgres 18, directly
  before the measured runs. All 314 statements gave equal results, and 225
  of 225 state checks were equal.

Limits of that comparison:

- 42 state checks of three large views (`game_view`, `render_3d_frame`,
  `screen`) were skipped, because Postgres did not return them within 60
  seconds. The frame that the driver reads was compared in full.
- The relaxed rule for bullet ids from the first score applies.

### Method

Same machine, sizes, launchers, and images as the first score, with these
differences:

- IDB: release build of `idb-pgserver` from `main` at `39b69f4`.
- The load average was 0.45 before the comparison and 0.89 before the first
  measured run. Each later run started 20 seconds after the run before it,
  with a one-minute load average of 1.9 to 3.1 left over from that run.
- All 15 runs ended with exit code 0.

### Known limits

- The limits of the first score apply, except the one about old row
  versions: the server now removes them at commit on B+Tree presets. Rows
  that are deleted still leave a marker (tombstone removal is not built).
- With log sync, the tick rate is bound by the disk sync time of this
  laptop.

## First valid score: 2026-12-17

### Result

Each cell is pass 1 / pass 2 / pass 3. The passes are interleaved: one pass
runs all five systems in the order of the table, then the next pass starts.

| System | DoomScore | Static FPS | Static frame p50 (ms) | Ticks per second | Lag p50 (ms) | Mixed FPS | Mixed ticks per second |
|---|---|---|---|---|---|---|---|
| IDB, no log sync | 0.3 / 0.3 / 0.3 | 2.9 / 2.8 / 2.8 | 1126 / 1134 / 1124 | 20.7 / 19.2 / 20.5 | 486 / 474 / 471 | 1.3 / 1.2 / 1.2 | 8.4 / 8.1 / 8.5 |
| IDB, log sync at every commit | 0.2 / 0.3 / 0.2 | 2.7 / 2.8 / 2.8 | 1096 / 1119 / 1160 | 8.4 / 8.8 / 8.7 | 532 / 542 / 530 | 1.1 / 1.4 / 1.3 | 6.2 / 6.4 / 6.1 |
| Postgres 18 | 0.0 / 0.0 / 0.0 | 0.4 / 0.4 / 0.4 | 10496 / 10353 / 10287 | 3.8 / 4.0 / 3.9 | 5755 / 5785 / 5795 | 0.3 / 0.3 / 0.3 | 4.1 / 4.6 / 4.6 |
| pg_duckdb | 0.1 / 0.1 / 0.1 | 0.3 / 0.3 / 0.3 | 12169 / 12116 / 12349 | 14.6 / 14.3 / 14.4 | 6781 / 6737 / 6737 | 0.3 / 0.3 / 0.3 | 13.2 / 14.4 / 13.5 |
| Postgres to DuckDB pipeline | 0.4 / 0.4 / 0.4 | 9.3 / 9.1 / 9.3 | 415 / 419 / 412 | 4.1 / 4.2 / 4.2 | 1038 / 1066 / 1065 | 5.4 / 5.4 / 5.5 | 2.6 / 2.4 / 2.4 |

The columns are the fields that the upstream driver writes:

- DoomScore is `doom_score`. The driver computes it as the mixed FPS times
  the smaller of 1 and (mixed ticks per second / 35).
- Static FPS is frames per second with four viewers and no game ticks.
- Ticks per second is the tick rate with no viewers.
- Lag is the time from an input to the frame that shows it.
- Mixed FPS and mixed ticks per second come from the part where viewers and
  ticks run at the same time.

No run had a lag timeout. The replay part drew 19 to 26 frames in 10 seconds
on IDB, 2 on Postgres and on pg_duckdb, and 51 to 54 on the pipeline.

The Postgres to DuckDB pipeline has the highest DoomScore on this machine,
because DuckDB draws a frame about 2.7 times faster than IDB. IDB has the
highest tick rate and the shortest lag. IDB draws a frame about 9 times
faster than Postgres.

### What makes this score valid

- The driver is upstream `benchmark.py` at commit `1dd927c`, not modified.
  The SQL is the upstream reference `sql/` directory, not modified. IDB is
  reached over the Postgres wire protocol through `idb-pgserver`.
- All 56 upstream statements run on IDB.
- The comparison tool `scripts/doombench/equiv.py` ran the upstream
  statements with 12 ticks and shots on IDB and on Postgres 18. All 314
  statements gave equal results, and the frame for player 1 was equal byte
  for byte after the seeds and after tick 12.

Limits of that comparison:

- It ran on `main` at `56e0e50`. The measured server is `main` at `0fd2491`.
  The commits between them change server flags and shutdown only, not the
  engine.
- The raw `render_3d_frame` view was not compared at the state checks,
  because it has more than 5000 rows. The frame that the driver reads was
  compared in full.
- One relaxed rule was used on 45 rows: bullet ids are compared as names,
  because the two systems give out different id numbers.
- During the comparison, another job deleted the temporary log directory of
  the IDB server by mistake. The server kept its open files, its pages are in
  memory, and no statement failed. A second comparison on a later build was
  also equal (314 of 314 statements, 253 of 253 state checks).

### Method

- Machine: laptop, Intel i7-5557U (2 cores, 4 threads), 15 GB RAM, Linux
  7.2.15, btrfs.
- Sizes: upstream defaults. 60 seconds per part, 4 viewers, 10 seconds of
  replay, tick target 35 per second in the mixed part.
- IDB: release build of `idb-pgserver` from `main` at `0fd2491`, preset
  `default`, started by `scripts/doombench/run_upstream.py`.
  - "No log sync" is `--sync none`.
  - "Log sync at every commit" is `--sync durable` with `--scratch-dir` on
    the btrfs disk.
- Postgres, pg_duckdb, and the pipeline: the upstream adapters and their
  Docker setups with default configuration, started by
  `scripts/doombench/run_rivals.py`. Images: `postgres:18` and
  `pgduckdb/pgduckdb:17-v1.1.1`. Docker 29.9.2.
- Quiet machine: no other job of this project ran. The load average was 0.34
  before the first run. Each later run started 20 seconds after the run
  before it, with a one-minute load average of 2.0 to 3.6 left over from
  that run.
- All 15 runs ended with exit code 0.

### Known limits

- IDB keeps table pages in memory in this server. Only the log goes to disk,
  and the server cannot open a database again after it stops. The IDB rows
  are not a fair durability comparison with Postgres.
- The pg_duckdb image is pinned to `17-v1.1.1`, which runs on Postgres 17.
- IDB does not remove old row versions yet (tracker task 274). The mixed
  part and the replay slow down as ticks add versions.
- A known IDB defect in index maintenance (Q-57) is open.
- The machine has 2 cores. The driver runs 4 viewers and a tick loop, so all
  systems compete for CPU in the mixed part. CedarDB published its numbers on
  a machine with 16 virtual CPUs, so the numbers here do not compare with
  that table.
- CedarDB itself was not measured here.
