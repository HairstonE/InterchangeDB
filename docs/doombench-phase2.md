# DoomBench phase 2: the ray walk in SQL (workload B)

DoomBench has two workloads now.

- **A** is the phase 1 query. It reads a table of precomputed ray steps
  (`rays`, 327,680 rows) and takes the first wall cell of each ray.
- **B** computes the wall distance inside SQL. It reads only the ray
  directions (`raydirs`, 64 angles x 80 columns = 5,120 rows) and walks each
  ray through the map with `WITH RECURSIVE`.

Both end in the same render step. B returns the frame as 25 rows
`(r, line)`. Each `line` has 80 characters, made by
`string_agg(ch, '' ORDER BY col)`. The client only puts the 25 lines in order.

Run it: `doombench --workload b --print` (`--workload a` is the default and
prints what it always printed).

## The walk rule

All numbers are integers. One tile is 1024 units. A step is 320 units.

1. Rust fills `raydirs` once, at setup. For each angle and screen column it
   stores `cx`, `sy` and `dc`: the cosine and the sine of the ray, and the
   cosine of the column offset, in 1/1024 units. These are the same factors
   that fill `rays` in workload A.
2. Round `i` (1, 2, 3, ...) looks at the cell at
   `(x + i*320*cx/1024, y + i*320*sy/1024)`. SQL joins that cell to `map`.
3. If the cell is a wall, the ray stops. Its distance is
   `i*320*dc/1024`. If it is open floor, the ray goes on to round `i+1`.
4. The render step is the one of workload A (wall height `32768 / dist`,
   shades `#`, `=`, `-`).

This is the same rule as A. A takes, for each ray, the smallest distance over
all steps that are in a wall cell. That is the first wall step. B stops at the
first wall step. The formulas are the same, so the pictures are equal. This is
tested (see below). No cell differs.

## The bound

A ray stops at its wall. The map has border walls, so every ray from inside
the map meets a wall. The step also has `w.i < 64`. So there are at most 64
rounds and at most 80 x 64 = 5,120 walk rows, even if the map has no wall at
all. A test opens every map cell and checks that the query ends. The row cap
of the engine (16,777,216) is never near.

## The query

```sql
WITH RECURSIVE walk(col, i, cx, sy, dc, wall) AS (
  SELECT rd.col, CAST(1 AS INT), rd.cx, rd.sy, rd.dc, m.wall
  FROM raydirs rd JOIN player pl ON pl.angle = rd.angle
  JOIN map m ON m.cell = (pl.x + 320 * rd.cx / 1024) / 1024
                       + ((pl.y + 320 * rd.sy / 1024) / 1024) * 16
  WHERE pl.id = 1
  UNION ALL
  SELECT w.col, w.i + 1, w.cx, w.sy, w.dc, m.wall
  FROM walk w JOIN player pl ON pl.id = 1
  JOIN map m ON m.cell = (pl.x + (w.i + 1) * 320 * w.cx / 1024) / 1024
                       + ((pl.y + (w.i + 1) * 320 * w.sy / 1024) / 1024) * 16
  WHERE w.wall = 0 AND w.i < 64)
SELECT sc.r, string_agg(CASE WHEN sc.r < 12 - h.lh THEN ' '
                             WHEN sc.r >= 12 + h.lh THEN '.'
                             WHEN h.dist < 3072 THEN '#'
                             WHEN h.dist < 6144 THEN '='
                             ELSE '-' END, '' ORDER BY h.col) AS line
FROM (SELECT x.col AS col, x.dist AS dist, 32768 / x.dist AS lh
      FROM (SELECT w.col AS col, w.i * 320 * w.dc / 1024 AS dist
            FROM walk w WHERE w.wall = 1) x) h,
     rows sc
GROUP BY sc.r ORDER BY sc.r
```

Notes on the spelling:

- `CAST(1 AS INT)` is needed. A bare `1` is a 64-bit integer. Then `i` is
  64-bit, the map join key is 64-bit, `map.cell` is 32-bit, and the join finds
  no match (the walk stops after round 1). The cast keeps `i` 32-bit.
- The step has no subquery, aggregate, `DISTINCT`, `ORDER BY` or `LIMIT`, as
  the engine requires. The map lookup is a join.

## Tests

All in `tests/it/doombench_test.rs`.

- Path 2 (equivalence), small scene, on every preset: B equals a plain Rust
  reference and equals A, for the 4 loaded angles at 4 positions, under 3
  planners x 2 execution models.
- Path 2, default scene (64 angles of `rays`), B+Tree presets: the same
  equality for 8 angles at 4 positions.
- Path 2, B alone: B equals the reference at all 64 angles, default preset,
  all 6 planner and model pairs.
- Round bound: a map with no walls ends, under all 6 pairs.

## First record of frames per second

This is a first record, not a quiet measurement. The machine was busy: other
builds and test runs were running. Load average (`/proc/loadavg`, 1, 5 and 15
minutes) was `4.55 3.47 4.16` before the run of A and `4.28 3.57 4.14` before
the run of B. The numbers move by a factor of two between rounds. Do not
compare them to a quiet run.

Command: `doombench --workload <a|b> --preset all --planner memo
--exec-model volcano --frames 5` (release, `--preset lsm-rows` added for B).
It makes 3 rounds of 5 timed frames per preset. The table gives each round.

| preset | A, rounds 1 / 2 / 3 (frames/s) | B, rounds 1 / 2 / 3 (frames/s) |
|---|---|---|
| default | 12.4 / 11.7 / 22.1 | 3.0 / 6.7 / 6.1 |
| postgres-like | 13.1 / 22.9 / 12.7 | 3.3 / 6.4 / 4.1 |
| lsm-rows | not measured | 1.0 / 0.8 / 0.7 |

A quieter run of B on the default preset (5 frames, every planner and model,
3 rounds) gave 6.4 to 6.8 frames per second for rounds 2 and 3, about 150 ms
per frame. A runs at about 70 to 80 ms per frame when the machine is quiet. So
B is roughly twice as slow as A. That is a guess from noisy data.

Load time: A needs about 30 s per preset (327,680 `rays` rows). B needs under
1 s.

## What is not measured

- A quiet machine. All numbers above were taken on a busy one.
- A on `lsm-rows`. Loading `rays` there takes about 14 minutes (Q-65).
- More than one run per preset and workload (3 rounds of 5 frames).
- Planners and execution models other than `memo` / `volcano` in the table.
- The perf gate. It still measures workload A only.
- B at other maps. The map is the fixed 16 x 16 map.
