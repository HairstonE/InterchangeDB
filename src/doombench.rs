//! DoomBench phase 1: a text frame of a 3D map, drawn by ONE SQL query.
//!
//! THE RULE: frames come from SQL only. At frame time the client may do four
//! things: send SQL, read the returned rows, concatenate the characters of
//! each screen row in column order, and print. There is no ray math, no map
//! lookup and no wall test in Rust at frame time. [`frame_rows`] sends
//! [`FRAME_SQL`] and [`assemble_frame`] checks that the rows have the shape
//! `(r, col, ch)` before it concatenates them.
//!
//! The loader ([`load`]) may precompute the `rays` table once. Movement
//! ([`step_player`]) is client logic between frames, not part of a frame: it
//! reads the player and the forward step vector from SQL, then sends one
//! UPDATE with literals (a subquery in UPDATE WHERE is not supported).
//!
//! Units: 1 tile = 1024 units. A ray advances `STEP_UNITS` per step.
//!
//! ## The ray table formula (integer only, same on every machine)
//!
//! Angles are whole numbers in 1/1024 of a turn ("units of turn"). A view
//! angle `a` (0..64) is `a * 16` units of turn. Screen column `c` (0..80)
//! looks `(c - 40) * 2` units of turn away from the view angle (80 columns *
//! 2 = 160 units = 56 degrees of view). The sine uses the Bhaskara I
//! approximation in integers, so no `f64` function (whose last bit may differ
//! between libm versions) is involved:
//!
//! ```text
//! half turn = 512 units; for x in 0..=512: p = x * (512 - x)
//! sin_1024(x) = 4 * p * 1024 / (327680 - p)          (327680 = 1.25 * 512^2)
//! for x in 512..1024: sin_1024(x) = -sin_1024(x - 512)
//! cos_1024(x) = sin_1024(x + 256)
//! ```
//!
//! Ray `(angle, col)` at step `i` (1..=64): `ox = i * STEP_UNITS * cos / 1024`,
//! `oy = i * STEP_UNITS * sin / 1024` (i64, division truncates toward zero),
//! `dist = i * STEP_UNITS * cos(column offset) / 1024`. The `dist` is the
//! perpendicular distance, which removes the fisheye look. Max error of the
//! sine is about 0.2 percent, which is invisible in a text frame.

use std::ffi::OsString;
use std::path::PathBuf;

use crate::execution::ExecModel;
use crate::preset::{AnySession, Preset};
use crate::session::QueryResult;
use crate::sql::{Planner, RuleBasedPlanner, SelingerPlanner, VolcanoPlanner};
use crate::types::Value;

pub const MAP_WIDTH: usize = 16;
pub const SCREEN_COLUMNS: usize = 80;
pub const SCREEN_ROWS: usize = 25;
pub const ANGLES: usize = 64;
pub const STEPS: usize = 64;
pub const STEP_UNITS: i64 = 320;
pub const TILE_UNITS: i32 = 1024;
pub const START_X: i32 = 2560;
pub const START_Y: i32 = 2560;
pub const START_ANGLE: i32 = 0;
/// Rows per INSERT statement. A row is about 40 bytes of SQL text, so a
/// statement is about 20 KB.
const INSERT_BATCH_ROWS: usize = 512;
/// Row count of the `rays` table: 64 angles * 80 columns * 64 steps.
pub const RAY_ROWS: usize = ANGLES * SCREEN_COLUMNS * STEPS;

/// The map: `#` is a wall, `.` is open floor. Border walls close the map, so
/// every ray from inside hits a wall within 20 tiles (64 steps * 320 units).
pub const MAP_TEXT: [&str; MAP_WIDTH] = [
    "################",
    "#..............#",
    "#..............#",
    "#....##........#",
    "#....##....#...#",
    "#..........#...#",
    "#..............#",
    "#......###.....#",
    "#..............#",
    "#..#...........#",
    "#..#.......##..#",
    "#..............#",
    "#.....#........#",
    "#..............#",
    "#..............#",
    "################",
];

/// The frame query. Result: 25 * 80 rows `(r, col, ch)` ordered by `(r, col)`.
/// SQL features it needs: derived tables with arithmetic output columns, a
/// hash join on a derived plain column, MIN, division after an aggregate,
/// CASE with string literals, and a cross join.
pub const FRAME_SQL: &str = "\
SELECT sc.r, h.col, \
CASE WHEN sc.r < 12 - h.lh THEN ' ' \
WHEN sc.r >= 12 + h.lh THEN '.' \
WHEN h.dist < 3072 THEN '#' \
WHEN h.dist < 6144 THEN '=' \
ELSE '-' END \
FROM (SELECT x.col AS col, x.dist AS dist, 32768 / x.dist AS lh FROM (SELECT g.col AS col, MIN(g.dist) AS dist \
FROM (SELECT ry.col AS col, ry.dist AS dist, \
(pl.x + ry.ox) / 1024 + ((pl.y + ry.oy) / 1024) * 16 AS cell \
FROM rays ry, player pl WHERE pl.id = 1 \
AND ry.angle = (SELECT pa.angle FROM player pa WHERE pa.id = 1)) g \
JOIN map mp ON mp.cell = g.cell \
WHERE mp.wall = 1 \
GROUP BY g.col) x) h, \
rows sc \
ORDER BY sc.r, h.col";

/// The walk of workload B: `WITH RECURSIVE` over the ray directions. Round `i`
/// (1..=`STEPS`) looks at the map cell that ray `(angle, col)` reaches after `i`
/// steps, with the same integer formula as the `rays` table. A ray with a wall
/// under it stops (`wall = 0` in the step). `i < 64` is the round bound: a map
/// without border walls ends after 64 rounds, at most 80 * 64 = 5,120 rows.
/// The distance of the first wall cell is `i * STEP_UNITS * dc / 1024`.
macro_rules! walk_sql {
    () => {
        "WITH RECURSIVE walk(col, i, cx, sy, dc, wall) AS (\
SELECT rd.col, CAST(1 AS INT), rd.cx, rd.sy, rd.dc, m.wall \
FROM raydirs rd JOIN player pl ON pl.angle = rd.angle \
JOIN map m ON m.cell = (pl.x + 320 * rd.cx / 1024) / 1024 + ((pl.y + 320 * rd.sy / 1024) / 1024) * 16 \
WHERE pl.id = 1 \
UNION ALL \
SELECT w.col, w.i + 1, w.cx, w.sy, w.dc, m.wall \
FROM walk w JOIN player pl ON pl.id = 1 \
JOIN map m ON m.cell = (pl.x + (w.i + 1) * 320 * w.cx / 1024) / 1024 \
+ ((pl.y + (w.i + 1) * 320 * w.sy / 1024) / 1024) * 16 \
WHERE w.wall = 0 AND w.i < 64) "
    };
}

/// The walk alone, for tests that look at its rows.
pub const WALK_SQL: &str = walk_sql!();

/// The frame query of workload B. Result: 25 rows `(r, line)`, `line` is 80
/// characters, joined with `string_agg(.. ORDER BY col)`. The render step is
/// the one of `FRAME_SQL`.
pub const FRAME_SQL_B: &str = concat!(
    walk_sql!(),
    "\
SELECT sc.r, string_agg(CASE WHEN sc.r < 12 - h.lh THEN ' ' \
WHEN sc.r >= 12 + h.lh THEN '.' \
WHEN h.dist < 3072 THEN '#' \
WHEN h.dist < 6144 THEN '=' \
ELSE '-' END, '' ORDER BY h.col) AS line \
FROM (SELECT x.col AS col, x.dist AS dist, 32768 / x.dist AS lh \
FROM (SELECT w.col AS col, w.i * 320 * w.dc / 1024 AS dist FROM walk w WHERE w.wall = 1) x) h, \
rows sc \
GROUP BY sc.r ORDER BY sc.r"
);

/// Which frame query a run uses: A reads the precomputed `rays`, B walks in SQL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Workload {
    A,
    B,
}

impl Workload {
    pub fn name(self) -> &'static str {
        match self {
            Workload::A => "a",
            Workload::B => "b",
        }
    }
}

// ---------------------------------------------------------------------------
// Pure parts: tables built from fixed integer formulas.
// ---------------------------------------------------------------------------

/// Sine in 1/1024 fixed point for an angle in 1/1024 turn. See the module
/// comment for the formula.
pub fn sin_1024(turn_units: i64) -> i64 {
    let x = turn_units.rem_euclid(1024);
    let (half, sign) = if x < 512 { (x, 1) } else { (x - 512, -1) };
    let p = half * (512 - half);
    assert!(
        (0..=65536).contains(&p),
        "p {p} is outside 0..=65536 for x {x}"
    );
    sign * (4 * p * 1024 / (327_680 - p))
}

pub fn cos_1024(turn_units: i64) -> i64 {
    sin_1024(turn_units + 256)
}

/// The `map` table rows `(cell, wall)`, 256 rows, `cell = y * 16 + x`.
pub fn map_rows() -> Vec<(i32, i32)> {
    let mut rows = Vec::with_capacity(MAP_WIDTH * MAP_WIDTH);
    for (y, line) in MAP_TEXT.iter().enumerate() {
        assert_eq!(line.len(), MAP_WIDTH, "map line {y} has the wrong width");
        for (x, tile) in line.bytes().enumerate() {
            assert!(tile == b'#' || tile == b'.', "bad map tile at {x},{y}");
            rows.push(((y * MAP_WIDTH + x) as i32, i32::from(tile == b'#')));
        }
    }
    assert_eq!(rows.len(), MAP_WIDTH * MAP_WIDTH);
    rows
}

/// The `map` cell number that holds the position `(x, y)` in units.
pub fn cell_of(x: i32, y: i32) -> i32 {
    assert!(x >= 0 && y >= 0, "position {x},{y} is outside the map");
    (y / TILE_UNITS) * MAP_WIDTH as i32 + x / TILE_UNITS
}

/// The `rays` table rows `(angle, col, i, ox, oy, dist)`, in loading order.
/// `angles` is how many view angles to build (1..=ANGLES); the full game uses
/// `ANGLES`. A smaller table gives the same rows for those angles.
pub fn ray_rows(angles: usize) -> Vec<[i32; 6]> {
    assert!(
        (1..=ANGLES).contains(&angles),
        "angles {angles} out of range"
    );
    let mut rows = Vec::with_capacity(angles * SCREEN_COLUMNS * STEPS);
    for angle in 0..angles {
        for col in 0..SCREEN_COLUMNS {
            let offset = (col as i64 - 40) * 2;
            let view = angle as i64 * 16 + offset;
            for i in 1..=STEPS as i64 {
                let length = i * STEP_UNITS;
                let ox = length * cos_1024(view) / 1024;
                let oy = length * sin_1024(view) / 1024;
                let dist = length * cos_1024(offset) / 1024;
                assert!(dist > 0, "ray distance must be positive");
                rows.push([
                    angle as i32,
                    col as i32,
                    i as i32,
                    ox as i32,
                    oy as i32,
                    dist as i32,
                ]);
            }
        }
    }
    assert_eq!(rows.len(), angles * SCREEN_COLUMNS * STEPS);
    rows
}

/// The `moves` table rows `(angle, dx, dy)`: the centre column's step 1 ray
/// (the same values as the `rays` rows with `col = 40` and `i = 1`). It always
/// has all `ANGLES` angles, even when `rays` is loaded at reduced scale, so
/// movement works the same at any scale.
pub fn move_rows() -> Vec<[i32; 3]> {
    (0..ANGLES as i64)
        .map(|angle| {
            let view = angle * 16;
            [
                angle as i32,
                (STEP_UNITS * cos_1024(view) / 1024) as i32,
                (STEP_UNITS * sin_1024(view) / 1024) as i32,
            ]
        })
        .collect()
}

/// FNV-1a over every field of every ray row, in order. A pinned value proves
/// the loader builds the same table on every machine.
pub fn ray_checksum() -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for row in ray_rows(ANGLES) {
        for field in row {
            for byte in field.to_le_bytes() {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
    }
    hash
}

/// One INSERT statement per batch of `INSERT_BATCH_ROWS` tuples.
fn insert_statements(table: &str, tuples: Vec<String>) -> Vec<String> {
    tuples
        .chunks(INSERT_BATCH_ROWS)
        .map(|chunk| format!("INSERT INTO {table} VALUES {}", chunk.join(", ")))
        .collect()
}

/// Every statement that builds the game: tables, rows, index. One statement
/// per `execute`. NOTE: `rays` has a composite PRIMARY KEY because every IDB
/// table must declare a primary key; the index on `angle` serves the frame.
pub fn load_statements(angles: usize) -> Vec<String> {
    let mut statements = vec![
        "CREATE TABLE map (cell INT PRIMARY KEY, wall INT)".to_string(),
        "CREATE TABLE player (id INT PRIMARY KEY, x INT, y INT, angle INT)".to_string(),
        "CREATE TABLE rows (r INT PRIMARY KEY)".to_string(),
        "CREATE TABLE moves (angle INT PRIMARY KEY, dx INT, dy INT)".to_string(),
        "CREATE TABLE rays (angle INT, col INT, i INT, ox INT, oy INT, dist INT, \
         PRIMARY KEY (angle, col, i))"
            .to_string(),
    ];
    let map = map_rows()
        .iter()
        .map(|(cell, wall)| format!("({cell}, {wall})"))
        .collect();
    statements.extend(insert_statements("map", map));
    statements.push(format!(
        "INSERT INTO player VALUES (1, {START_X}, {START_Y}, {START_ANGLE})"
    ));
    // NOTE: the index is created BEFORE the load. A backfill is one table scan,
    // and a B+Tree scan stops after 10,000 leaf pages (MAX_SCAN_PAGES in
    // idb-storage), which 327,680 rows exceed.
    statements.insert(5, "CREATE INDEX rays_angle ON rays (angle)".to_string());
    // NOTE: forward steps live in their own 64-row table. The memo planner
    // answers `rays WHERE angle = a AND col = 40 AND i = 1` with a full scan,
    // which stops at 10,000 pages.
    let moves = move_rows()
        .iter()
        .map(|[a, dx, dy]| format!("({a}, {dx}, {dy})"))
        .collect();
    statements.extend(insert_statements("moves", moves));
    let screen = (0..SCREEN_ROWS).map(|r| format!("({r})")).collect();
    statements.extend(insert_statements("rows", screen));
    let rays = ray_rows(angles)
        .iter()
        .map(|[a, c, i, ox, oy, d]| format!("({a}, {c}, {i}, {ox}, {oy}, {d})"))
        .collect();
    statements.extend(insert_statements("rays", rays));
    statements
}

/// Build the game in an empty session.
/// Build the game with `angles` view angles (`ANGLES` for the full game). With
/// fewer angles the player must only turn through the loaded ones.
pub fn load(session: &mut AnySession, angles: usize) -> crate::Result<()> {
    for statement in load_statements(angles) {
        session.execute(&statement)?;
    }
    Ok(())
}

/// The `raydirs` table rows `(angle, col, cx, sy, dc)` for workload B: the
/// cosine and sine of the ray's view and the cosine of the column offset, all
/// in 1/1024 fixed point, for all `ANGLES` angles. These are the factors of the
/// `rays` formula; the walk itself is SQL.
pub fn raydir_rows() -> Vec<[i32; 5]> {
    let mut rows = Vec::with_capacity(ANGLES * SCREEN_COLUMNS);
    for angle in 0..ANGLES as i64 {
        for col in 0..SCREEN_COLUMNS as i64 {
            let offset = (col - 40) * 2;
            let view = angle * 16 + offset;
            rows.push([
                angle as i32,
                col as i32,
                cos_1024(view) as i32,
                sin_1024(view) as i32,
                cos_1024(offset) as i32,
            ]);
        }
    }
    rows
}

/// The statements that add workload B's table to a loaded game.
pub fn load_walk_statements() -> Vec<String> {
    let mut statements = vec![
        "CREATE TABLE raydirs (angle INT, col INT, cx INT, sy INT, dc INT, \
         PRIMARY KEY (angle, col))"
            .to_string(),
    ];
    let tuples = raydir_rows()
        .iter()
        .map(|[a, c, cx, sy, dc]| format!("({a}, {c}, {cx}, {sy}, {dc})"))
        .collect();
    statements.extend(insert_statements("raydirs", tuples));
    statements
}

/// Add the `raydirs` table to a game loaded with `load`. Workload B needs
/// nothing else; `load(session, 1)` gives it the tables around the walk
/// without the 327,680 `rays` rows.
pub fn load_walk(session: &mut AnySession) -> crate::Result<()> {
    for statement in load_walk_statements() {
        session.execute(&statement)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Frame time: SQL in, rows out, concatenate, print.
// ---------------------------------------------------------------------------

fn as_integer(value: &Value) -> Result<i64, String> {
    match value {
        Value::Int32(v) => Ok(i64::from(*v)),
        Value::Int64(v) => Ok(*v),
        other => Err(format!("expected an integer, got {other:?}")),
    }
}

fn as_character(value: &Value) -> Result<char, String> {
    match value {
        Value::Varchar(text) | Value::Char(text) if text.chars().count() == 1 => {
            Ok(text.chars().next().expect("one character"))
        }
        other => Err(format!("expected a one-character string, got {other:?}")),
    }
}

/// Concatenate the characters of each screen row in column order. The rows
/// must be exactly `(r, col, ch)` for every `(r, col)` once, in order; a
/// missing, repeated or reordered row is an error, not something to repair.
pub fn assemble_frame(rows: &[Vec<Value>]) -> Result<String, String> {
    if rows.len() != SCREEN_ROWS * SCREEN_COLUMNS {
        return Err(format!(
            "frame has {} rows, want {}",
            rows.len(),
            SCREEN_ROWS * SCREEN_COLUMNS
        ));
    }
    let mut text = String::with_capacity(SCREEN_ROWS * (SCREEN_COLUMNS + 1));
    for (index, row) in rows.iter().enumerate() {
        if row.len() != 3 {
            return Err(format!("row {index} has {} columns, want 3", row.len()));
        }
        let (r, col) = (as_integer(&row[0])?, as_integer(&row[1])?);
        let want = (
            (index / SCREEN_COLUMNS) as i64,
            (index % SCREEN_COLUMNS) as i64,
        );
        if (r, col) != want {
            return Err(format!("row {index} is ({r}, {col}), want {want:?}"));
        }
        text.push(as_character(&row[2])?);
        if col as usize == SCREEN_COLUMNS - 1 {
            text.push('\n');
        }
    }
    Ok(text)
}

fn query_rows(session: &mut AnySession, sql: &str) -> crate::Result<Vec<Vec<Value>>> {
    match session.execute(sql)? {
        QueryResult::Rows { rows, .. } => Ok(rows),
        other => panic!("expected rows from `{sql}`, got {other:?}"),
    }
}

/// Send the frame query and return the rows (`(r, col, ch)`).
pub fn frame_rows(session: &mut AnySession) -> crate::Result<Vec<Vec<Value>>> {
    query_rows(session, FRAME_SQL)
}

/// One frame as text: 25 lines of 80 characters, each ending in a newline.
pub fn frame(session: &mut AnySession) -> crate::Result<String> {
    let rows = frame_rows(session)?;
    Ok(assemble_frame(&rows).unwrap_or_else(|error| panic!("frame shape: {error}")))
}

/// Join the `(r, line)` rows of workload B into the same text `frame` gives:
/// 25 lines of 80 characters, each ending in a newline. A wrong row count,
/// row number or line width is an error.
pub fn assemble_lines(rows: &[Vec<Value>]) -> Result<String, String> {
    if rows.len() != SCREEN_ROWS {
        return Err(format!("frame has {} rows, want {SCREEN_ROWS}", rows.len()));
    }
    let mut text = String::with_capacity(SCREEN_ROWS * (SCREEN_COLUMNS + 1));
    for (index, row) in rows.iter().enumerate() {
        let (r, line) = match row.as_slice() {
            [r, Value::Varchar(line) | Value::Char(line)] => (as_integer(r)?, line),
            other => return Err(format!("row {index} is {other:?}, want (r, line)")),
        };
        if r != index as i64 || line.chars().count() != SCREEN_COLUMNS {
            return Err(format!(
                "row {index} is r {r} with {} characters",
                line.chars().count()
            ));
        }
        text.push_str(line);
        text.push('\n');
    }
    Ok(text)
}

/// One frame of workload B as text (the same shape as `frame`).
pub fn frame_b(session: &mut AnySession) -> crate::Result<String> {
    let rows = query_rows(session, FRAME_SQL_B)?;
    Ok(assemble_lines(&rows).unwrap_or_else(|error| panic!("frame shape: {error}")))
}

/// One frame of `workload`.
pub fn frame_of(workload: Workload, session: &mut AnySession) -> crate::Result<String> {
    match workload {
        Workload::A => frame(session),
        Workload::B => frame_b(session),
    }
}

/// Plain `EXPLAIN` of `FRAME_SQL` exactly as written (Q-67: it does not show
/// the plan that runs, see `explain_frame`).
pub fn explain_frame_as_written(session: &mut AnySession) -> crate::Result<String> {
    match session.execute(&format!("EXPLAIN {FRAME_SQL}"))? {
        QueryResult::Explain(text) => Ok(text),
        other => panic!("expected an EXPLAIN result, got {other:?}"),
    }
}

/// `EXPLAIN` of workload B's query. It has no scalar subquery, so this is also
/// the plan that runs.
pub fn explain_frame_b(session: &mut AnySession) -> crate::Result<String> {
    match session.execute(&format!("EXPLAIN {FRAME_SQL_B}"))? {
        QueryResult::Explain(text) => Ok(text),
        other => panic!("expected an EXPLAIN result, got {other:?}"),
    }
}

/// Store `value` in `slot`, once. A second value for the same flag is an
/// error, so a repeated `--record` or `--json` cannot silently replace the
/// first.
pub fn set_once(slot: &mut Option<PathBuf>, flag: &str, value: OsString) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("{flag} given twice"));
    }
    *slot = Some(PathBuf::from(value));
    Ok(())
}

/// EXPLAIN of the frame query as it is really executed. NOTE: `EXPLAIN` does
/// not resolve scalar subqueries (the session resolves them only when it
/// executes a SELECT, `src/session.rs`), so `EXPLAIN FRAME_SQL` shows the
/// angle subquery unresolved and a rule-based `SeqScan(rays)`, while execution
/// splices the angle in as a literal and uses the `rays_angle` index. The
/// session does not expose the executed plan, so this makes the same
/// substitution by hand: it reads the angle from `player` and explains the
/// frame query with that literal.
pub fn explain_frame(session: &mut AnySession) -> crate::Result<String> {
    const ANGLE_SUBQUERY: &str = "(SELECT pa.angle FROM player pa WHERE pa.id = 1)";
    assert!(FRAME_SQL.contains(ANGLE_SUBQUERY), "frame query changed");
    let (_, _, angle) = player(session)?;
    let sql = FRAME_SQL.replace(ANGLE_SUBQUERY, &angle.to_string());
    match session.execute(&format!("EXPLAIN {sql}"))? {
        QueryResult::Explain(text) => Ok(text),
        other => panic!("expected an EXPLAIN result, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Movement (between frames).
// ---------------------------------------------------------------------------

/// The player as `(x, y, angle)`.
pub fn player(session: &mut AnySession) -> crate::Result<(i32, i32, i32)> {
    let rows = query_rows(session, "SELECT x, y, angle FROM player WHERE id = 1")?;
    assert_eq!(rows.len(), 1, "exactly one player row");
    let value = |i: usize| as_integer(&rows[0][i]).expect("integer") as i32;
    Ok((value(0), value(1), value(2)))
}

/// Run an UPDATE of the player row and check that it changed exactly one row.
fn update_player(session: &mut AnySession, sql: &str) -> crate::Result<()> {
    match session.execute(sql)? {
        QueryResult::Affected(1) => Ok(()),
        QueryResult::Affected(rows) => Err(crate::Error::Internal(format!(
            "`{sql}` changed {rows} rows, expected exactly 1"
        ))),
        other => Err(crate::Error::Internal(format!(
            "`{sql}` returned {other:?}, expected an affected-row count"
        ))),
    }
}

/// Put the player back at the start.
pub fn reset_player(session: &mut AnySession) -> crate::Result<()> {
    update_player(
        session,
        &format!(
            "UPDATE player SET x = {START_X}, y = {START_Y}, angle = {START_ANGLE} WHERE id = 1"
        ),
    )
}

/// Apply one key: `w` forward, `s` back, `a` turn left, `d` turn right.
/// Forward and back never enter a wall cell: the target cell is read from
/// `map` and the move is dropped when it is a wall. The forward vector comes
/// from the `rays` table (the centre column at step 1), not from Rust math.
pub fn step_player(session: &mut AnySession, key: char) -> crate::Result<()> {
    let (x, y, angle) = player(session)?;
    let turn = |delta: i32| (angle + delta).rem_euclid(ANGLES as i32);
    let (new_x, new_y, new_angle) = match key {
        'a' => (x, y, turn(-1)),
        'd' => (x, y, turn(1)),
        'w' | 's' => {
            let sql = format!("SELECT dx, dy FROM moves WHERE angle = {angle}");
            let vector = query_rows(session, &sql)?;
            assert_eq!(vector.len(), 1, "one forward vector per angle");
            let sign = if key == 'w' { 1 } else { -1 };
            let ox = as_integer(&vector[0][0]).expect("integer") as i32;
            let oy = as_integer(&vector[0][1]).expect("integer") as i32;
            let (nx, ny) = (x + sign * ox, y + sign * oy);
            // A step is allowed only if the destination tile and both
            // axis-aligned tiles on the way are open, so a diagonal step
            // cannot cut through a wall corner.
            let open = |session: &mut AnySession, px: i32, py: i32| -> crate::Result<bool> {
                let sql = format!("SELECT wall FROM map WHERE cell = {}", cell_of(px, py));
                let wall = query_rows(session, &sql)?;
                assert_eq!(wall.len(), 1, "target cell must exist");
                Ok(as_integer(&wall[0][0]).expect("integer") == 0)
            };
            if open(session, nx, ny)? && open(session, nx, y)? && open(session, x, ny)? {
                (nx, ny, angle)
            } else {
                (x, y, angle)
            }
        }
        other => panic!("unknown key {other:?}, want one of w a s d"),
    };
    update_player(
        session,
        &format!("UPDATE player SET x = {new_x}, y = {new_y}, angle = {new_angle} WHERE id = 1"),
    )
}

// ---------------------------------------------------------------------------
// The configuration matrix and the result document (shared by the bench
// binary and its tests).
// ---------------------------------------------------------------------------

/// Planner names in the fixed order of the matrix.
pub const PLANNER_NAMES: [&str; 3] = ["rule-based", "selinger", "memo"];
/// Execution model names in the fixed order of the matrix: every model the
/// tests compare, and the names `--exec-model` accepts.
pub const EXEC_MODEL_NAMES: [&str; 3] = ["volcano", "push", "batch"];
/// The models the bench runs by default and for `--exec-model all`.
/// NOTE (DB-79): `batch` is left out until the owner makes it a default
/// (design step 9), and the `--frames` limit is proven for these two models
/// only (`player_updates_per_preset_max`, Q-66).
pub const BENCH_EXEC_MODEL_NAMES: [&str; 2] = ["volcano", "push"];

/// A fresh planner by name; `None` for an unknown name.
pub fn planner_by_name(name: &str) -> Option<Planner> {
    match name {
        "rule-based" => Some(Planner::RuleBased(RuleBasedPlanner)),
        "selinger" => Some(Planner::Selinger(SelingerPlanner::default())),
        "memo" => Some(Planner::VolcanoMemo(VolcanoPlanner::default())),
        _ => None,
    }
}

/// An execution model by name; `None` for an unknown name.
pub fn exec_model_by_name(name: &str) -> Option<ExecModel> {
    match name {
        "volcano" => Some(ExecModel::Volcano),
        "push" => Some(ExecModel::Push),
        "batch" => Some(ExecModel::Batch),
        _ => None,
    }
}

/// Timing of one run of timed frames.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RoundStats {
    pub seconds: f64,
    pub frames_per_second: f64,
    pub frame_ms_p50: f64,
    pub frame_ms_p99: f64,
    pub frame_ms_max: f64,
}

/// Percentile by the nearest-rank rule: rank = ceil(percent * n / 100)
/// (1-based), value = `sorted[rank - 1]`. `sorted` must be ascending and not
/// empty, and `percent` in 1..=100.
pub fn nearest_rank(sorted: &[f64], percent: usize) -> f64 {
    assert!(!sorted.is_empty(), "no values");
    assert!(
        (1..=100).contains(&percent),
        "percent {percent} out of range"
    );
    let rank = (percent * sorted.len()).div_ceil(100);
    assert!((1..=sorted.len()).contains(&rank));
    sorted[rank - 1]
}

/// Open every output file as a NEW file (`create_new`), in order, creating
/// parent directories first. If an open fails (the name exists in any form,
/// or the same name was given twice), the error names the path and the files
/// this call already created. Those stay (empty): another process may have
/// put a file at one of those names since, so deleting is not safe.
pub fn open_new_outputs(paths: &[&std::path::Path]) -> Result<Vec<std::fs::File>, String> {
    let mut files = Vec::with_capacity(paths.len());
    for (index, path) in paths.iter().enumerate() {
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
        let opened = match parent {
            Some(parent) => std::fs::create_dir_all(parent),
            None => Ok(()),
        }
        .and_then(|()| {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
        });
        match opened {
            Ok(file) => files.push(file),
            Err(error) => {
                let left: Vec<String> = paths[..index]
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect();
                return Err(format!(
                    "cannot create output file {} (output names must be new): {error}; \
                     files created before the failure and left empty: [{}]",
                    path.display(),
                    left.join(", ")
                ));
            }
        }
    }
    Ok(files)
}

impl RoundStats {
    /// Statistics of one run from the time of each frame in milliseconds.
    pub fn from_frame_ms(mut frame_ms: Vec<f64>) -> RoundStats {
        assert!(!frame_ms.is_empty(), "no frames were timed");
        let seconds: f64 = frame_ms.iter().sum::<f64>() / 1000.0;
        frame_ms.sort_by(|a, b| a.partial_cmp(b).expect("no NaN"));
        let count = frame_ms.len();
        RoundStats {
            seconds,
            frames_per_second: count as f64 / seconds,
            frame_ms_p50: nearest_rank(&frame_ms, 50),
            frame_ms_p99: nearest_rank(&frame_ms, 99),
            frame_ms_max: frame_ms[count - 1],
        }
    }
}

/// One (preset, planner, execution model) cell of the matrix.
#[derive(Clone, Debug, PartialEq)]
pub struct Configuration {
    pub preset: String,
    pub engine: String,
    pub planner: String,
    pub execution_model: String,
    /// EXPLAIN text of the frame query with the player's angle spliced in as a
    /// literal (see `explain_frame`).
    pub explain_with_angle_literal: String,
    /// Plain `EXPLAIN` of `FRAME_SQL` as written (the angle subquery shows).
    pub explain: String,
}

/// One timed run of one configuration in one round (rounds count from 1).
#[derive(Clone, Debug, PartialEq)]
pub struct Measurement {
    pub configuration: usize,
    pub round: usize,
    pub stats: RoundStats,
}

/// The result document. `configurations` has one entry per cell (with its
/// plan once); `measurements` has one entry per (cell, round); `skipped`
/// lists `(preset, reason)` for presets that `--preset all` left out.
pub fn results_json(
    facts: serde_json::Value,
    configurations: &[Configuration],
    measurements: &[Measurement],
    skipped: &[(&str, &str)],
    recorded: Option<(usize, usize)>,
) -> serde_json::Value {
    let configuration_entries: Vec<serde_json::Value> = configurations
        .iter()
        .map(|c| {
            serde_json::json!({
                "preset": c.preset,
                "engine": c.engine,
                "planner": c.planner,
                "execution_model": c.execution_model,
                "explain": c.explain,
                "explain_with_angle_literal": c.explain_with_angle_literal,
            })
        })
        .collect();
    let measurement_entries: Vec<serde_json::Value> = measurements
        .iter()
        .map(|m| {
            let c = &configurations[m.configuration];
            serde_json::json!({
                "preset": c.preset,
                "planner": c.planner,
                "execution_model": c.execution_model,
                "round": m.round,
                "seconds": m.stats.seconds,
                "frames_per_second": m.stats.frames_per_second,
                "frame_ms_p50": m.stats.frame_ms_p50,
                "frame_ms_p99": m.stats.frame_ms_p99,
                "frame_ms_max": m.stats.frame_ms_max,
            })
        })
        .collect();
    let skipped_entries: Vec<serde_json::Value> = skipped
        .iter()
        .map(|(preset, reason)| serde_json::json!({"preset": preset, "reason": reason}))
        .collect();
    let mut document = facts;
    let object = document.as_object_mut().expect("facts is a JSON object");
    object.insert("configurations".into(), configuration_entries.into());
    object.insert("measurements".into(), measurement_entries.into());
    object.insert("skipped".into(), skipped_entries.into());
    // The frames kept by --record and --print: the timed frames of one
    // configuration in one round (the first configuration, round 1).
    let recorded_entry = recorded.map_or(serde_json::Value::Null, |(cell, round)| {
        let c = &configurations[cell];
        serde_json::json!({
            "preset": c.preset,
            "planner": c.planner,
            "execution_model": c.execution_model,
            "round": round,
        })
    });
    object.insert("recorded".into(), recorded_entry);
    document
}

// ---------------------------------------------------------------------------
// The bench command line, as a pure function (tested in doombench_test.rs).
// ---------------------------------------------------------------------------

/// 2 presets x 3 planners x 2 models = 12 configurations, 3 rounds, 120 frames
/// (20 warm-up) at about 70 ms: roughly 5 to 6 minutes of frames, so a full
/// default run with loading and key steps finishes in about 15 minutes.
pub const DEFAULT_FRAMES: usize = 100;
/// Rounds of one bench run (every configuration runs once per round).
pub const ROUNDS: usize = 3;
/// Warm-up frames before the timed frames of one run (one key step each).
pub const WARMUP_FRAMES: usize = 20;
/// `reset_player` calls per run: one before the warm-up, one after it.
pub const RESETS_PER_RUN: usize = 2;

/// Player-row updates one preset's database gets in a bench run with
/// `frames` timed frames and `configurations` (planner, execution model) cells:
/// every cell runs once per round, and each run does `WARMUP_FRAMES` warm-up
/// steps, `frames` timed steps and `RESETS_PER_RUN` resets. The bench counts
/// its own updates and checks that count against this figure, so the
/// constants cannot drift apart from the loop.
pub fn player_updates_per_preset(frames: usize, configurations: usize) -> usize {
    configurations * ROUNDS * (WARMUP_FRAMES + frames + RESETS_PER_RUN)
}

/// The most updates one preset's database gets: the `--frames` limit with all
/// 3 planners x 2 models = 6 configurations, 3 rounds, 20 + 300 + 2 updates
/// per run, which is 6 x 3 x 322 = 5,796.
pub fn player_updates_per_preset_max() -> usize {
    player_updates_per_preset(
        FRAMES_MAX,
        PLANNER_NAMES.len() * BENCH_EXEC_MODEL_NAMES.len(),
    )
}

/// Upper limit of `--frames`. Every key step updates the player row and adds
/// a version of it; versions pile up during a run (one database per preset is
/// reused), and a scan over more than 10,000 pages fails (Q-66). The proven
/// safe size is `player_updates_per_preset_max()`
/// (`a_long_run_of_player_updates_still_renders`).
pub const FRAMES_MAX: usize = 300;
/// The fixed key script for the measurement: walk, turn, walk, turn back.
pub const DEFAULT_SCRIPT: &str = "wwwdwwwdwwaaawwwsd";
pub const SCRIPT_LENGTH_MAX: usize = 100_000;

/// Presets that `--preset all` leaves out: (preset name, reason with task).
/// Naming one with `--preset <name>` still runs it.
pub const PRESETS_TOO_SLOW: &[(&str, &str)] = &[(
    "lsm-rows",
    "Q-65: loading the rays table takes about 14 minutes and a frame over 30 seconds",
)];

/// What the command line asked for.
pub enum Parsed {
    /// `--help` where a flag name is expected.
    Help,
    Run(BenchConfig),
}

/// The parsed bench command line.
pub struct BenchConfig {
    pub presets: Vec<&'static Preset>,
    pub planners: Vec<&'static str>,
    pub exec_models: Vec<&'static str>,
    pub skipped: Vec<(&'static str, &'static str)>,
    pub workload: Workload,
    pub frames: usize,
    pub script: String,
    pub print: bool,
    pub record: Option<PathBuf>,
    pub json: Option<PathBuf>,
}

/// Add `name` (or every name for `all`) to `chosen`, once each, in matrix order.
fn push_named(
    chosen: &mut Vec<&'static str>,
    name: &str,
    known: &[&'static str],
    all: &[&'static str],
    what: &str,
) -> Result<(), String> {
    if name == "all" {
        chosen.extend(all);
    } else {
        let known_name = known
            .iter()
            .find(|candidate| **candidate == name)
            .ok_or_else(|| format!("unknown {what} '{name}' (or 'all')"))?;
        chosen.push(known_name);
    }
    // Matrix order, no duplicates, so the order of one round is fixed.
    chosen.sort_by_key(|n| known.iter().position(|k| k == n));
    chosen.dedup();
    Ok(())
}

/// Parse the bench arguments (without the program name). Never panics. Flag names and the
/// values of `--frames`, `--preset`, `--planner`, `--exec-model` and
/// `--script` must be UTF-8; `--record` and `--json` take any bytes unchanged.
/// Every problem is an `Err` with a message, never a panic.
pub fn parse_bench_args(args: Vec<OsString>) -> Result<Parsed, String> {
    let mut config = BenchConfig {
        presets: Vec::new(),
        planners: Vec::new(),
        exec_models: Vec::new(),
        skipped: Vec::new(),
        workload: Workload::A,
        frames: DEFAULT_FRAMES,
        script: DEFAULT_SCRIPT.to_string(),
        print: false,
        record: None,
        json: None,
    };
    let mut args = args.into_iter();
    while let Some(raw_flag) = args.next() {
        let flag = raw_flag
            .into_string()
            .map_err(|_| "a flag name is not valid UTF-8".to_string())?;
        let mut raw_value = || args.next().ok_or_else(|| format!("{flag} needs a value"));
        let mut text_value = || -> Result<String, String> {
            raw_value()?
                .into_string()
                .map_err(|_| format!("the value of {flag} is not valid UTF-8"))
        };
        match flag.as_str() {
            "--preset" => {
                let name = text_value()?;
                if name == "all" {
                    for preset in Preset::all() {
                        match PRESETS_TOO_SLOW
                            .iter()
                            .find(|(slow, _)| *slow == preset.name)
                        {
                            Some(&(slow, reason)) => config.skipped.push((slow, reason)),
                            None => config.presets.push(preset),
                        }
                    }
                } else {
                    let preset = Preset::by_name(&name)
                        .ok_or_else(|| format!("unknown preset '{name}' (or 'all')"))?;
                    config.presets.push(preset);
                }
            }
            "--planner" => {
                let name = text_value()?;
                push_named(
                    &mut config.planners,
                    &name,
                    &PLANNER_NAMES,
                    &PLANNER_NAMES,
                    "planner",
                )?;
            }
            "--exec-model" => {
                let name = text_value()?;
                push_named(
                    &mut config.exec_models,
                    &name,
                    &EXEC_MODEL_NAMES,
                    &BENCH_EXEC_MODEL_NAMES,
                    "exec model",
                )?;
            }
            "--workload" => {
                config.workload = match text_value()?.as_str() {
                    "a" => Workload::A,
                    "b" => Workload::B,
                    other => return Err(format!("unknown workload '{other}' (a or b)")),
                };
            }
            "--frames" => {
                config.frames = text_value()?
                    .parse()
                    .map_err(|_| "--frames wants an integer".to_string())?;
            }
            "--script" => config.script = text_value()?,
            "--print" => config.print = true,
            // Help is only a flag NAME; a value-taking flag consumes the next
            // argument whatever it is (so `--record --help` names a file).
            "--help" | "-h" => return Ok(Parsed::Help),
            "--record" => {
                let path = raw_value()?;
                set_once(&mut config.record, "--record", path)?;
            }
            "--json" => {
                let path = raw_value()?;
                set_once(&mut config.json, "--json", path)?;
            }
            other => return Err(format!("unknown flag: {other}")),
        }
    }
    finish_bench_config(config).map(Parsed::Run)
}

/// Defaults and checks after all flags are read.
fn finish_bench_config(mut config: BenchConfig) -> Result<BenchConfig, String> {
    if config.presets.is_empty() {
        config
            .presets
            .push(Preset::by_name("default").expect("default preset"));
    }
    if config.planners.is_empty() {
        config.planners.extend(PLANNER_NAMES);
    }
    if config.exec_models.is_empty() {
        config.exec_models.extend(BENCH_EXEC_MODEL_NAMES);
    }
    // Keep the first of each preset, in the order given; a preset that runs is
    // not also reported as skipped.
    let mut seen = Vec::new();
    config.presets.retain(|preset| {
        let first = !seen.contains(&preset.name);
        seen.push(preset.name);
        first
    });
    let running = &config.presets;
    config
        .skipped
        .retain(|(name, _)| !running.iter().any(|p| p.name == *name));
    config.skipped.dedup();
    if let (Some(record), Some(json)) = (&config.record, &config.json) {
        if record == json {
            return Err("--record and --json must name different files".to_string());
        }
    }
    if !(1..=FRAMES_MAX).contains(&config.frames) {
        return Err(format!("--frames must be 1..={FRAMES_MAX}"));
    }
    if !(1..=SCRIPT_LENGTH_MAX).contains(&config.script.len())
        || !config.script.chars().all(|key| "wasd".contains(key))
    {
        return Err(format!(
            "--script must be 1..={SCRIPT_LENGTH_MAX} keys from w a s d"
        ));
    }
    Ok(config)
}

/// `--help` text.
pub const USAGE: &str = "\
doombench: draw a text frame of a 3D map with one SQL query and time it.

  --preset <name|all>    preset to run (repeatable); `all` skips slow presets
  --planner <name|all>   rule-based, selinger, memo (default all)
  --exec-model <name|all>  volcano, push, batch (default all: volcano, push)
  --workload <a|b>       a: precomputed rays (default); b: the ray walk in SQL
  --frames N             timed frames per run, 1 to 300 (default 100)
  --script <keys>        keys w a s d for the run (default fixed script)
  --print                print the recorded frames
  --record <file>        write the recorded frames (a NEW file)
  --json <file>          write the results (a NEW file; default under results/doombench/)
  --help                 this text

--print and --record keep the TIMED frames of the FIRST configuration's FIRST
round only (first preset, first planner, first execution model, round 1). The
JSON field `recorded` names that configuration and round.
";
