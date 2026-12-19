//! DoomBench phase 1 (tracker task 88): a text frame drawn by one SQL query.
//!
//! The rule under test: frames come from SQL only. The client sends
//! `FRAME_SQL`, reads rows `(r, col, ch)`, concatenates per screen row, and
//! prints. These tests pin the frame text, the shape of the rows, the ray
//! table, and the wall rule for movement.
//!
//! Goldens live in `tests/golden/`. To write or update them, run the tests
//! once with `DOOMBENCH_BLESS=1` and read the diff. Without that variable a
//! missing or different golden fails the test.

use std::path::PathBuf;

use interchangedb::doombench::{
    self, assemble_frame, cell_of, map_rows, ray_checksum, MAP_TEXT, SCREEN_COLUMNS, SCREEN_ROWS,
};
use interchangedb::preset::{open_scratch, AnySession, EngineKind, Preset};
use interchangedb::types::Value;
use interchangedb::wal::SyncMode;

use testkit::equivalence::assert_all_equal;

/// Ten keys: walk, turn right, walk, turn left, walk. Every key is a move or
/// a turn, so the 10 frames differ.
const TEN_STEPS: &str = "wwwdwwawwd";

fn golden_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name)
}

/// Compare `actual` with the checked-in golden `name`. With
/// `DOOMBENCH_BLESS=1` write the golden instead of comparing.
fn assert_golden(name: &str, actual: &str) {
    let path = golden_path(name);
    if std::env::var("DOOMBENCH_BLESS").as_deref() == Ok("1") {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create golden dir");
        std::fs::write(&path, actual).unwrap_or_else(|e| panic!("bless {name}: {e}"));
        return;
    }
    let expected = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!("golden {name} is missing ({e}); run with DOOMBENCH_BLESS=1 to write it")
    });
    assert_eq!(
        actual, expected,
        "golden {name} differs; DOOMBENCH_BLESS=1 rewrites it"
    );
}

fn loaded_session(
    preset: &'static Preset,
    angles: usize,
) -> (interchangedb::preset::OpenDb, AnySession) {
    let db = open_scratch(preset, SyncMode::NoSync)
        .unwrap_or_else(|e| panic!("{}: open: {e}", preset.name));
    let mut session = db.session();
    doombench::load(&mut session, angles).unwrap_or_else(|e| panic!("{}: load: {e}", preset.name));
    (db, session)
}

fn play(session: &mut AnySession, script: &str, config: &str) -> Vec<String> {
    eprintln!("doombench: playing {config}");
    let mut frames = vec![doombench::frame(session).unwrap_or_else(|e| panic!("{config}: {e}"))];
    for key in script.chars() {
        doombench::step_player(session, key).unwrap_or_else(|e| panic!("{config}: step: {e}"));
        frames.push(doombench::frame(session).unwrap_or_else(|e| panic!("{config}: {e}")));
    }
    frames
}

fn row(r: i32, col: i32, ch: &str) -> Vec<Value> {
    vec![
        Value::Int32(r),
        Value::Int32(col),
        Value::Varchar(ch.to_string()),
    ]
}

fn full_grid() -> Vec<Vec<Value>> {
    (0..SCREEN_ROWS as i32)
        .flat_map(|r| (0..SCREEN_COLUMNS as i32).map(move |c| row(r, c, "#")))
        .collect()
}

/// Path 3 (golden pins). Goal: the frame at the start position and after a
/// fixed 10-key script cannot change without a diff. Method: load the game
/// on the default preset, draw, compare with the checked-in text files.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "full-size load takes minutes in debug; runs under --release"
)]
fn frames_match_goldens() {
    let (_db, mut session) = loaded_session(
        Preset::by_name("default").expect("default preset"),
        doombench::ANGLES,
    );
    let frames = play(&mut session, TEN_STEPS, "default");
    assert_golden("doombench_frame0.txt", &frames[0]);
    assert_golden("doombench_frame10.txt", &frames[10]);
}

/// Path 2 (equivalence), full size. Goal: the same 11 frames, byte for byte,
/// under every B+Tree preset, planner and execution model. Method: load once
/// per preset, then switch the session's planner and model for each of the 6
/// combinations.
///
/// NOTE (Q-65): `lsm-rows` is left out here because loading the full `rays`
/// table on it takes about 14 minutes. It is covered at reduced scale, always
/// on, by `doombench_equivalence_every_preset_small`.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "full-size load takes minutes in debug; runs under --release"
)]
fn frames_are_identical_under_every_configuration() {
    let mut named: Vec<(String, Vec<String>)> = Vec::new();
    for preset in Preset::all() {
        if preset.engine == EngineKind::Lsm {
            continue;
        }
        let (_db, mut session) = loaded_session(preset, doombench::ANGLES);
        for planner_name in doombench::PLANNER_NAMES {
            for model_name in doombench::EXEC_MODEL_NAMES {
                session.set_planner(doombench::planner_by_name(planner_name).expect("planner"));
                session
                    .set_execution_model(doombench::exec_model_by_name(model_name).expect("model"));
                doombench::reset_player(&mut session).expect("reset");
                let config = format!("{}/{planner_name}/{model_name}", preset.name);
                let frames = play(&mut session, TEN_STEPS, &config);
                named.push((config, frames));
            }
        }
    }
    let borrowed: Vec<(&str, Vec<String>)> = named
        .iter()
        .map(|(name, frames)| (name.as_str(), frames.clone()))
        .collect();
    assert_all_equal(&borrowed);
}

/// Movement. Goal: the player never stands in a wall cell, even when the
/// script keeps walking into walls. Method: walk 40 steps forward (into the
/// east wall), turn, walk 40 back and forth; after every key check the cell
/// against the map text, and check the player did move at all.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "full-size load takes minutes in debug; runs under --release"
)]
fn player_never_enters_a_wall() {
    let (_db, mut session) = loaded_session(
        Preset::by_name("default").expect("default preset"),
        doombench::ANGLES,
    );
    let script = format!(
        "{}{}{}{}",
        "w".repeat(40),
        "dd",
        "w".repeat(40),
        "s".repeat(60)
    );
    let (start_x, _, _) = doombench::player(&mut session).expect("player");
    let mut moved = false;
    let mut blocked = 0;
    for key in script.chars() {
        let before = doombench::player(&mut session).expect("player");
        doombench::step_player(&mut session, key).expect("step");
        let (x, y, angle) = doombench::player(&mut session).expect("player");
        let tile = MAP_TEXT[(y / 1024) as usize].as_bytes()[(x / 1024) as usize];
        assert_eq!(
            tile, b'.',
            "key {key:?} put the player in a wall at {x},{y}"
        );
        assert_eq!(cell_of(x, y), (y / 1024) * 16 + x / 1024);
        assert!((0..64).contains(&angle), "angle {angle} out of range");
        moved |= x != start_x;
        blocked += usize::from((x, y, angle) == before && (key == 'w' || key == 's'));
    }
    assert!(moved, "the player never moved");
    assert!(
        blocked > 0,
        "the script never hit a wall, so it tested nothing"
    );
}

/// Path 3 (golden pin) for the loader. Goal: the `rays` table is the same on
/// every machine and every run. Method: checksum all 327,680 rows (FNV-1a)
/// and compare with a checked-in value; also check the row count.
#[test]
fn ray_table_is_deterministic() {
    assert_eq!(doombench::RAY_ROWS, 327_680); // `ray_rows` asserts its own length
    let first = ray_checksum();
    assert_eq!(first, ray_checksum(), "two runs gave different checksums");
    assert_golden("doombench_rays_checksum.txt", &format!("{first:016x}\n"));
    assert_eq!(
        map_rows().iter().filter(|(_, wall)| *wall == 1).count(),
        MAP_TEXT
            .iter()
            .map(|line| line.matches('#').count())
            .sum::<usize>()
    );
}

/// Goal: the client contract. The frame rows must be exactly
/// `(r, col, ch)`, complete and in order; anything else is rejected, never
/// repaired. Method: feed `assemble_frame` a good grid and then rows with
/// the wrong width, a swapped order, a multi-character cell and a short grid.
#[test]
fn frame_rows_have_the_required_shape() {
    let good = full_grid();
    let text = assemble_frame(&good).expect("good grid");
    assert_eq!(text.lines().count(), SCREEN_ROWS);
    assert!(text.lines().all(|line| line == "#".repeat(SCREEN_COLUMNS)));

    let mut wide = good.clone();
    wide[5].push(Value::Int32(0));
    assert!(assemble_frame(&wide).is_err(), "4 columns must be rejected");

    let mut swapped = good.clone();
    swapped.swap(3, 4);
    assert!(
        assemble_frame(&swapped).is_err(),
        "out of order must be rejected"
    );

    let mut long_cell = good.clone();
    long_cell[7] = row(0, 7, "##");
    assert!(
        assemble_frame(&long_cell).is_err(),
        "two characters must be rejected"
    );

    assert!(
        assemble_frame(&good[1..]).is_err(),
        "a short grid must be rejected"
    );
}

/// Loaded view angles for the small equivalence test.
const SMALL_ANGLES: usize = 4;
/// Walk, turn right (only through angles 0..4), walk, step back.
const SMALL_SCRIPT: &str = "wwdwwdwsdww";

/// Path 2 (equivalence), reduced scale, always on. Goal: every preset in
/// `Preset::all()`, `lsm-rows` included, under every planner and execution
/// model (3 x 3 x 3 = 27 configurations), gives byte-identical frames. The
/// full-size table is too slow on LSM (Q-65), so this loads 4 view angles
/// (20,480 rays rows) and plays 12 frames (the start plus 11 keys, turning
/// only through the loaded angles). Method: one load per preset, switch
/// planner and model on the session, reset the player, and compare all 18
/// runs with the first; print each preset's time.
#[test]
fn doombench_equivalence_every_preset_small() {
    let mut named: Vec<(String, Vec<String>)> = Vec::new();
    for preset in Preset::all() {
        let start = std::time::Instant::now();
        let (_db, mut session) = loaded_session(preset, SMALL_ANGLES);
        for planner_name in doombench::PLANNER_NAMES {
            for model_name in doombench::EXEC_MODEL_NAMES {
                session.set_planner(doombench::planner_by_name(planner_name).expect("planner"));
                session
                    .set_execution_model(doombench::exec_model_by_name(model_name).expect("model"));
                doombench::reset_player(&mut session).expect("reset");
                let config = format!("{}/{planner_name}/{model_name}", preset.name);
                let frames = play(&mut session, SMALL_SCRIPT, &config);
                named.push((config, frames));
            }
        }
        eprintln!(
            "doombench small: {} took {:.1}s",
            preset.name,
            start.elapsed().as_secs_f64()
        );
    }
    assert_eq!(
        named.len(),
        Preset::all().len() * doombench::PLANNER_NAMES.len() * doombench::EXEC_MODEL_NAMES.len(),
        "every configuration"
    );
    let borrowed: Vec<(&str, Vec<String>)> = named
        .iter()
        .map(|(name, frames)| (name.as_str(), frames.clone()))
        .collect();
    assert_all_equal(&borrowed);
}

/// Goal: percentiles use the nearest-rank rule. Method: 99 values of 10 and
/// one of 6000 (p50 and p99 are 10, the slow frame is the p100); then 1..=100
/// (p50 is 50, p99 is 99).
#[test]
fn percentiles_use_nearest_rank() {
    use interchangedb::doombench::nearest_rank;
    let mut spike = vec![10.0; 99];
    spike.push(6000.0);
    assert_eq!(nearest_rank(&spike, 50), 10.0);
    assert_eq!(nearest_rank(&spike, 99), 10.0);
    assert_eq!(nearest_rank(&spike, 100), 6000.0);
    let ramp: Vec<f64> = (1..=100).map(f64::from).collect();
    assert_eq!(nearest_rank(&ramp, 50), 50.0);
    assert_eq!(nearest_rank(&ramp, 99), 99.0);
    assert_eq!(nearest_rank(&[7.0], 99), 7.0);
}

/// Goal: the bench never overwrites and never leaves a half-started run.
/// `open_new_outputs` opens every output as a new file. Method (temp
/// directory): the same name twice fails and leaves the first file, empty; an
/// existing file fails and keeps its content, and a new file opened before it
/// stays, empty, and is named in the error;
/// on unix a hard link to an existing file fails and the content is kept.
#[test]
fn output_files_must_be_new() {
    use interchangedb::doombench::open_new_outputs;
    let dir = tempfile::tempdir().expect("tempdir");
    let fresh = dir.path().join("sub").join("frames.txt");
    let files = open_new_outputs(&[fresh.as_path()]).expect("a new name opens");
    assert_eq!(files.len(), 1);
    std::fs::remove_file(&fresh).expect("remove");

    let error = open_new_outputs(&[fresh.as_path(), fresh.as_path()]).expect_err("same name twice");
    assert!(
        error.contains("frames.txt"),
        "the error names the file: {error}"
    );
    assert_eq!(
        std::fs::read_to_string(&fresh).expect("left behind"),
        "",
        "kept, empty"
    );

    let existing = dir.path().join("old.json");
    std::fs::write(&existing, "keep me").expect("write");
    let other = dir.path().join("new.txt");
    let error = open_new_outputs(&[other.as_path(), existing.as_path()]).expect_err("existing");
    assert!(
        error.contains("new.txt"),
        "the error names the file left behind: {error}"
    );
    assert_eq!(std::fs::read_to_string(&existing).expect("read"), "keep me");
    assert_eq!(std::fs::read_to_string(&other).expect("left behind"), "");

    #[cfg(unix)]
    {
        let link = dir.path().join("link.json");
        std::fs::hard_link(&existing, &link).expect("hard link");
        assert!(open_new_outputs(&[link.as_path()]).is_err());
        assert_eq!(std::fs::read_to_string(&existing).expect("read"), "keep me");
    }
}

/// Path 3 (golden pin) for the loader, by read-back. Goal: the rows the loader
/// INSERTS are the rows `ray_rows` and `move_rows` generate (the checksum test
/// pins the generated tuples only). Method: load 4 angles on the default
/// preset, read `rays` and `moves` back with SQL ordered by primary key, and
/// compare every column of every row.
#[test]
fn loader_inserts_exactly_the_generated_rows() {
    let start = std::time::Instant::now();
    let (_db, mut session) = loaded_session(
        Preset::by_name("default").expect("default preset"),
        SMALL_ANGLES,
    );
    let read = |session: &mut AnySession, sql: &str| -> Vec<Vec<i32>> {
        match session.execute(sql).expect("select") {
            interchangedb::session::QueryResult::Rows { rows, .. } => rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|value| match value {
                            Value::Int32(v) => *v,
                            other => panic!("expected Int32, got {other:?}"),
                        })
                        .collect()
                })
                .collect(),
            other => panic!("expected rows, got {other:?}"),
        }
    };
    let rays = read(
        &mut session,
        "SELECT angle, col, i, ox, oy, dist FROM rays ORDER BY angle, col, i",
    );
    let want: Vec<Vec<i32>> = doombench::ray_rows(SMALL_ANGLES)
        .iter()
        .map(|row| row.to_vec())
        .collect();
    assert_eq!(rays.len(), want.len(), "rays row count");
    for (index, (got, expected)) in rays.iter().zip(&want).enumerate() {
        assert_eq!(got, expected, "rays row {index}");
    }
    let moves = read(
        &mut session,
        "SELECT angle, dx, dy FROM moves ORDER BY angle",
    );
    let want: Vec<Vec<i32>> = doombench::move_rows()
        .iter()
        .map(|row| row.to_vec())
        .collect();
    assert_eq!(moves, want, "moves rows");
    // The forward steps equal the centre column, step 1 of the loaded rays.
    for ray in doombench::ray_rows(SMALL_ANGLES)
        .iter()
        .filter(|row| row[1] == 40 && row[2] == 1)
    {
        assert_eq!(moves[ray[0] as usize], vec![ray[0], ray[3], ray[4]]);
    }
    eprintln!(
        "doombench readback took {:.1}s",
        start.elapsed().as_secs_f64()
    );
}

/// Reset the player, walk `script`, and return the position before and after
/// the last key, checking on the way that the player is never inside tile
/// (5, 3).
fn walk_and_check(session: &mut AnySession, script: &str) -> ((i32, i32, i32), (i32, i32, i32)) {
    doombench::reset_player(session).expect("reset");
    let mut before = doombench::player(session).expect("player");
    let mut last = (before, before);
    for (index, key) in script.chars().enumerate() {
        doombench::step_player(session, key).expect("step");
        let now = doombench::player(session).expect("player");
        assert_ne!(
            (now.0 / 1024, now.1 / 1024),
            (5, 3),
            "inside the wall at key {index}"
        );
        last = (before, now);
        before = now;
    }
    last
}

/// Goal: a step cannot cut through a wall corner. The map has walls at tiles
/// (5, 3) and (6, 3). Method: play the reviewer's scripts from the start; the
/// player is never in tile (5, 3), and the last step leaves the position
/// unchanged. Case 1 (`wdddwwwwwwaaaaww`) isolates the destination / x-side
/// check; case 2 (`wddwwwwwwwwaaas`, a backward step from (5384, 3056) toward
/// (5066, 3087)) has an open destination and an open x-side tile, and only the
/// y-side tile (5, 3) is a wall, so it isolates the y-side check. Case 3
/// (`dwdwwwwwwww`, from (5069, 3025) toward (5382, 3087)) has both axis
/// neighbours open and the destination in wall tile (5, 3), so it isolates the
/// destination check. Movement
/// reads only the `moves` table, which always has all 64 angles, so one load
/// at reduced scale (4 view angles in `rays`) gives the full-size positions.
#[test]
fn a_step_cannot_cut_a_wall_corner() {
    let (_db, mut session) = loaded_session(
        Preset::by_name("default").expect("default preset"),
        SMALL_ANGLES,
    );
    let (before, after) = walk_and_check(&mut session, "wdddwwwwwwaaaaww");
    assert_eq!(after, before, "case 1: the last step must be refused");
    let (before, after) = walk_and_check(&mut session, "wddwwwwwwwwaaas");
    assert_eq!(
        (before.0, before.1),
        (5384, 3056),
        "case 2: position before the last step"
    );
    assert_eq!(after, before, "case 2: the y-side step must be refused");
    let (before, after) = walk_and_check(&mut session, "dwdwwwwwwww");
    assert_eq!(
        (before.0, before.1),
        (5069, 3025),
        "case 3: position before the last step"
    );
    assert_eq!(
        after, before,
        "case 3: the destination step must be refused"
    );
}

/// Goal: a repeated `--record` or `--json` is an error, not a silent
/// replacement. Method: feed the reviewer's line `--record a --json a
/// --record b` through `set_once`.
#[test]
fn a_repeated_output_flag_is_refused() {
    use interchangedb::doombench::set_once;
    let (mut record, mut json) = (None, None);
    assert!(set_once(&mut record, "--record", "a".into()).is_ok());
    assert!(set_once(&mut json, "--json", "a".into()).is_ok());
    assert_eq!(
        set_once(&mut record, "--record", "b".into()),
        Err("--record given twice".to_string())
    );
    assert_eq!(record, Some(PathBuf::from("a")), "the first value stays");
}

/// Goal: the stored EXPLAIN is the plan the frame really runs: it reaches
/// `rays` through the angle index, not a sequential scan. Method: for every
/// preset, planner and execution model (reduced scale, 4 angles), read
/// `explain_frame` (the frame query with the angle literal) and check it
/// contains an index access on `rays_angle` and no `SeqScan(rays)`.
#[test]
fn explain_uses_the_angle_index_in_every_configuration() {
    for preset in Preset::all() {
        let (_db, mut session) = loaded_session(preset, SMALL_ANGLES);
        for planner_name in doombench::PLANNER_NAMES {
            session.set_planner(doombench::planner_by_name(planner_name).expect("planner"));
            let plan = doombench::explain_frame(&mut session).expect("explain");
            let config = format!("{}/{planner_name}", preset.name);
            assert!(
                plan.contains("rays_angle"),
                "{config}: no index access on rays:\n{plan}"
            );
            assert!(
                !plan.contains("SeqScan(rays)"),
                "{config}: sequential scan of rays:\n{plan}"
            );
        }
    }
}

/// The parser's result with `--help` turned into an error, for the rows that
/// only care about runs.
fn parse_bench_args(
    args: Vec<std::ffi::OsString>,
) -> Result<interchangedb::doombench::BenchConfig, String> {
    match interchangedb::doombench::parse_bench_args(args)? {
        interchangedb::doombench::Parsed::Run(config) => Ok(config),
        interchangedb::doombench::Parsed::Help => Err("help".to_string()),
    }
}

fn os(args: &[&str]) -> Vec<std::ffi::OsString> {
    args.iter().map(std::ffi::OsString::from).collect()
}

/// Goal: the command line parser never panics and keeps path bytes. Method:
/// parse lines as pure data. A non-UTF-8 `--json` path is accepted unchanged
/// (unix); a non-UTF-8 flag value or flag name is a clean error naming the
/// flag; equal output paths are refused before anything is opened.
#[test]
fn the_command_line_parser_is_total() {
    let ok = parse_bench_args(os(&["--preset", "default", "--frames", "3"])).expect("ok");
    assert_eq!(ok.frames, 3);
    assert_eq!(ok.presets.len(), 1);

    #[cfg(unix)]
    {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let bytes = std::ffi::OsString::from_vec(vec![b'o', 0xff, 0xfe, b'.', b'j']);
        let args = vec![std::ffi::OsString::from("--json"), bytes.clone()];
        let config = parse_bench_args(args).expect("a non-UTF-8 path is a valid path");
        assert_eq!(
            config.json.expect("json").as_os_str().as_bytes(),
            bytes.as_bytes()
        );
        let bad_value = vec![std::ffi::OsString::from("--script"), bytes.clone()];
        let error = parse_bench_args(bad_value).err().expect("non-UTF-8 script");
        assert!(error.contains("--script"), "{error}");
        let bad_flag = vec![bytes];
        assert!(parse_bench_args(bad_flag).is_err());
    }

    assert!(parse_bench_args(os(&["--frames"]))
        .err()
        .expect("missing")
        .contains("--frames"));
    let error = parse_bench_args(os(&["--record", "x", "--json", "x"]))
        .err()
        .expect("same path");
    assert_eq!(error, "--record and --json must name different files");
    let error = parse_bench_args(os(&["--record", "a", "--json", "a", "--record", "b"]))
        .err()
        .expect("repeated");
    assert_eq!(error, "--record given twice");
    for (frames, accepted) in [("0", false), ("1", true), ("300", true), ("301", false)] {
        let result = parse_bench_args(os(&["--frames", frames]));
        assert_eq!(result.is_ok(), accepted, "--frames {frames}");
    }
    assert!(parse_bench_args(os(&["--planner", "nope"])).is_err());
    assert!(parse_bench_args(os(&["--bogus"])).is_err());
    // `--help` is a flag name only: after `--record` it is the file name.
    let config = parse_bench_args(os(&["--record", "--help", "--json", "x"])).expect("file");
    assert_eq!(config.record, Some(PathBuf::from("--help")));
    assert!(matches!(
        interchangedb::doombench::parse_bench_args(os(&["--help"])),
        Ok(interchangedb::doombench::Parsed::Help)
    ));
}

/// Goal: the `--frames` limit is safe. At the limit one preset's database
/// gets `player_updates_per_preset_max()` player updates (configurations x
/// rounds x (warm-up + timed + resets), computed from the bench's own
/// constants), and every update adds a version of the player row. Method (the
/// default preset only: all three passed at 5,400 updates, taking 20 s, 26 s
/// and 82 s in release, too slow to keep; reduced scale): perform that many
/// `step_player` calls (the keys `wdas` repeated, so the position changes and
/// the angle returns to 0), then render one frame.
#[cfg_attr(
    debug_assertions,
    ignore = "thousands of steps per preset are slow in debug; runs under --release"
)]
#[test]
fn a_long_run_of_player_updates_still_renders() {
    let updates = doombench::player_updates_per_preset_max();
    assert_eq!(updates, doombench::player_updates_per_preset(300, 6));
    assert_eq!(updates, 6 * 3 * (20 + 300 + 2), "the figure's terms");
    assert!(updates > 5_400, "more than the first estimate");
    {
        let preset = Preset::by_name("default").expect("default preset");
        let start = std::time::Instant::now();
        let (_db, mut session) = loaded_session(preset, SMALL_ANGLES);
        for key in "wdas".chars().cycle().take(updates) {
            doombench::step_player(&mut session, key)
                .unwrap_or_else(|e| panic!("{}: step failed: {e}", preset.name));
        }
        doombench::frame(&mut session)
            .unwrap_or_else(|e| panic!("{}: frame after {updates} updates: {e}", preset.name));
        eprintln!(
            "doombench long run: {} took {:.1}s",
            preset.name,
            start.elapsed().as_secs_f64()
        );
    }
}

/// Goal: the result file has the shape the doc promises: one entry per
/// (preset, planner, execution model, round), both plans once per
/// configuration, the `skipped` list, and the `recorded` field naming the
/// configuration and round whose frames `--record` kept. Method: build a
/// document with `results_json` (a pure function) and read it back.
#[test]
fn result_json_has_one_entry_per_cell_and_round() {
    use interchangedb::doombench::{results_json, Configuration, Measurement, RoundStats};
    let cell = |planner: &str| Configuration {
        preset: "default".into(),
        engine: "btree".into(),
        planner: planner.into(),
        execution_model: "volcano".into(),
        explain_with_angle_literal: format!("plan of {planner}"),
        explain: format!("as written {planner}"),
    };
    let configurations = [cell("rule-based"), cell("memo")];
    let stats = RoundStats::from_frame_ms(vec![10.0, 20.0, 30.0, 40.0]);
    assert_eq!(stats.frame_ms_p50, 20.0); // nearest rank: ceil(0.5 * 4) = 2
    assert_eq!(stats.frame_ms_p99, 40.0);
    assert_eq!(stats.frame_ms_max, 40.0);
    assert!((stats.frames_per_second - 40.0).abs() < 1e-9);
    let measurements: Vec<Measurement> = (1..=2)
        .flat_map(|round| (0..2).map(move |configuration| (round, configuration)))
        .map(|(round, configuration)| Measurement {
            configuration,
            round,
            stats,
        })
        .collect();
    let skipped = [("lsm-rows", "Q-65: too slow")];
    let document = results_json(
        serde_json::json!({"frames": 4}),
        &configurations,
        &measurements,
        &skipped,
        Some((0, 1)),
    );
    assert_eq!(document["frames"], 4);
    assert_eq!(
        document["configurations"].as_array().expect("array").len(),
        2
    );
    assert_eq!(
        document["configurations"][1]["explain_with_angle_literal"],
        "plan of memo"
    );
    assert_eq!(document["configurations"][1]["explain"], "as written memo");
    let entries = document["measurements"].as_array().expect("array");
    assert_eq!(entries.len(), 4);
    assert_eq!(entries[3]["planner"], "memo");
    assert_eq!(entries[3]["round"], 2);
    assert_eq!(entries[0]["frame_ms_max"], 40.0);
    assert!(entries[0].get("explain").is_none(), "plans are stored once");
    assert_eq!(document["skipped"][0]["preset"], "lsm-rows");
    assert_eq!(document["recorded"]["planner"], "rule-based");
    assert_eq!(document["recorded"]["round"], 1);
    let none = results_json(serde_json::json!({}), &configurations, &[], &[], None);
    assert!(none["recorded"].is_null());
}

// ---------------------------------------------------------------------------
// Workload B (D-2): the ray walk in SQL.
// ---------------------------------------------------------------------------

/// Player positions for the workload B tests: all in open map cells, away
/// from each other, so rays meet walls at different distances.
const WALK_POSITIONS: [(i32, i32); 4] = [(2560, 2560), (5000, 1500), (9000, 10000), (13000, 13500)];

/// Plain Rust reference of workload B: the same integer walk rule, with no
/// `rays` table and no SQL. Ray `(angle, col)` takes steps `i = 1..=64`, reads
/// the cell at `(x + i*320*cos/1024, y + i*320*sin/1024)` and stops at the
/// first wall; the distance is `i*320*cos(offset)/1024`. The picture is drawn
/// with the same rules as the render step of the query.
fn reference_frame(x: i32, y: i32, angle: i32) -> String {
    let mut dists = Vec::with_capacity(SCREEN_COLUMNS);
    for col in 0..SCREEN_COLUMNS as i64 {
        let offset = (col - 40) * 2;
        let view = i64::from(angle) * 16 + offset;
        let dist = (1..=64i64)
            .find_map(|i| {
                let length = i * 320;
                let cell_x = (i64::from(x) + length * doombench::cos_1024(view) / 1024) / 1024;
                let cell_y = (i64::from(y) + length * doombench::sin_1024(view) / 1024) / 1024;
                (MAP_TEXT[cell_y as usize].as_bytes()[cell_x as usize] == b'#')
                    .then(|| length * doombench::cos_1024(offset) / 1024)
            })
            .expect("a ray meets a wall within 64 steps");
        dists.push(dist);
    }
    let mut text = String::new();
    for r in 0..SCREEN_ROWS as i64 {
        for dist in &dists {
            let lh = 32768 / dist;
            text.push(if r < 12 - lh {
                ' '
            } else if r >= 12 + lh {
                '.'
            } else if *dist < 3072 {
                '#'
            } else if *dist < 6144 {
                '='
            } else {
                '-'
            });
        }
        text.push('\n');
    }
    text
}

fn place_player(session: &mut AnySession, x: i32, y: i32, angle: i32) {
    session
        .execute(&format!(
            "UPDATE player SET x = {x}, y = {y}, angle = {angle} WHERE id = 1"
        ))
        .expect("place player");
}

/// Under every planner and execution model, B (and A where `angles_a` lists
/// the angle) must equal the reference for each position and angle.
fn check_walk_matrix(session: &mut AnySession, preset: &str, angles: &[i32], compare_a: bool) {
    for planner_name in doombench::PLANNER_NAMES {
        for model_name in doombench::EXEC_MODEL_NAMES {
            session.set_planner(doombench::planner_by_name(planner_name).expect("planner"));
            session.set_execution_model(doombench::exec_model_by_name(model_name).expect("model"));
            for (x, y) in WALK_POSITIONS {
                for &angle in angles {
                    let config =
                        format!("{preset}/{planner_name}/{model_name} at {x},{y} angle {angle}");
                    place_player(session, x, y, angle);
                    let want = reference_frame(x, y, angle);
                    let got =
                        doombench::frame_b(session).unwrap_or_else(|e| panic!("{config}: {e}"));
                    assert_eq!(got, want, "{config}: B differs from the reference");
                    if compare_a {
                        let a =
                            doombench::frame(session).unwrap_or_else(|e| panic!("{config}: {e}"));
                        assert_eq!(a, want, "{config}: A differs from the reference");
                    }
                }
            }
        }
    }
}

/// Path 2 (equivalence), reduced scale, always on. Goal: B draws the same
/// frame as its plain Rust reference AND as A, for every loaded angle of the
/// small scene at 4 positions, under 3 planners x 2 execution models on every
/// preset. Method: one load per preset (4 angles of `rays` plus `raydirs`),
/// move the player with an UPDATE, compare the three texts; a failure names
/// the preset, planner, model, position and angle.
#[test]
fn walk_frames_equal_the_reference_and_workload_a_small() {
    for preset in Preset::all() {
        let (_db, mut session) = loaded_session(preset, SMALL_ANGLES);
        doombench::load_walk(&mut session).expect("load walk");
        let angles: Vec<i32> = (0..SMALL_ANGLES as i32).collect();
        check_walk_matrix(&mut session, preset.name, &angles, true);
    }
}

/// Path 2 (equivalence), full size. Goal: the same equality on the default
/// scene (64 angles of `rays`) at 4 positions for 8 angles spread over the
/// turn, on every B+Tree preset (`lsm-rows` is too slow to load, Q-65).
/// Method: as the small test.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "full-size load takes minutes in debug; runs under --release"
)]
fn walk_frames_equal_the_reference_and_workload_a_full() {
    for preset in Preset::all() {
        if preset.engine == EngineKind::Lsm {
            continue;
        }
        let (_db, mut session) = loaded_session(preset, doombench::ANGLES);
        doombench::load_walk(&mut session).expect("load walk");
        check_walk_matrix(
            &mut session,
            preset.name,
            &[0, 9, 18, 27, 36, 45, 54, 63],
            true,
        );
    }
}

/// Path 2 (equivalence) for the walk alone. Goal: B equals the reference at
/// every one of the 64 angles at the start position, on the default preset
/// under all 6 planner and model pairs, without loading `rays`.
#[test]
fn walk_frames_equal_the_reference_at_every_angle() {
    let preset = Preset::by_name("default").expect("default preset");
    let db = open_scratch(preset, SyncMode::NoSync).expect("open");
    let mut session = db.session();
    doombench::load(&mut session, 1).expect("load");
    doombench::load_walk(&mut session).expect("load walk");
    let angles: Vec<i32> = (0..doombench::ANGLES as i32).collect();
    for planner_name in doombench::PLANNER_NAMES {
        for model_name in doombench::EXEC_MODEL_NAMES {
            session.set_planner(doombench::planner_by_name(planner_name).expect("planner"));
            session.set_execution_model(doombench::exec_model_by_name(model_name).expect("model"));
            for &angle in &angles {
                let config = format!("{}/{planner_name}/{model_name} angle {angle}", preset.name);
                place_player(&mut session, 2560, 2560, angle);
                let got =
                    doombench::frame_b(&mut session).unwrap_or_else(|e| panic!("{config}: {e}"));
                assert_eq!(got, reference_frame(2560, 2560, angle), "{config}");
            }
        }
    }
}

/// Goal: the round bound holds. Method: open every map cell (no border
/// walls), so no ray ever meets a wall; the walk must stop at round 64 with
/// at most 80 columns x 64 rounds = 5,120 rows, and the frame query must return no
/// rows (every ray lacks a hit) instead of running to the row cap, under every
/// planner and execution model.
#[test]
fn the_walk_stops_at_the_round_bound_on_a_map_without_walls() {
    let db = open_scratch(
        Preset::by_name("default").expect("default"),
        SyncMode::NoSync,
    )
    .expect("open");
    let mut session = db.session();
    doombench::load(&mut session, 1).expect("load");
    doombench::load_walk(&mut session).expect("load walk");
    session
        .execute("UPDATE map SET wall = 0 WHERE cell >= 0")
        .expect("open the map");
    let count_sql = format!("{} SELECT COUNT(*), MAX(i) FROM walk", doombench::WALK_SQL);
    for planner_name in doombench::PLANNER_NAMES {
        for model_name in doombench::EXEC_MODEL_NAMES {
            session.set_planner(doombench::planner_by_name(planner_name).expect("planner"));
            session.set_execution_model(doombench::exec_model_by_name(model_name).expect("model"));
            let config = format!("{planner_name}/{model_name}");
            match session
                .execute(&count_sql)
                .unwrap_or_else(|e| panic!("{config}: {e}"))
            {
                interchangedb::session::QueryResult::Rows { rows, .. } => {
                    // Rays that leave the map find no cell and end earlier,
                    // so the count is at most 5,120; some rays reach round 64.
                    let [Value::Int64(count), Value::Int32(last)] = rows[0].as_slice() else {
                        panic!("{config}: unexpected row {:?}", rows[0]);
                    };
                    assert!((1..=5120).contains(count), "{config}: {count} walk rows");
                    assert_eq!(*last, 64, "{config}: last round");
                }
                other => panic!("{config}: expected rows, got {other:?}"),
            }
            match session
                .execute(doombench::FRAME_SQL_B)
                .unwrap_or_else(|e| panic!("{config}: {e}"))
            {
                interchangedb::session::QueryResult::Rows { rows, .. } => {
                    assert!(
                        rows.is_empty(),
                        "{config}: {} frame rows without any wall",
                        rows.len()
                    )
                }
                other => panic!("{config}: expected rows, got {other:?}"),
            }
        }
    }
}
