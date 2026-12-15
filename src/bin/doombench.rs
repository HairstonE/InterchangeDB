//! DoomBench phase 1: draw a text frame of a 3D map with one SQL query, and
//! time it under every preset.
//!
//! THE RULE: frames come from SQL only. This client sends SQL, reads rows of
//! shape `(r, col, ch)`, concatenates the characters of each screen row in
//! column order, and prints. It does no ray math. (The rule is kept by
//! `interchangedb::doombench`, which has the frame query, and is tested in
//! `tests/it/doombench_test.rs`.)
//!
//! Measurement: for each preset, load the game once. A configuration is one
//! (preset, planner, execution model). The session switches planner and model
//! with `set_planner` / `set_execution_model`, so one load serves every
//! configuration of a preset. A round runs every configuration once, in a
//! fixed order (presets, then planners, then models), and there are 3 rounds,
//! so a slow patch of the machine hits every configuration. Each run resets
//! the player, draws 20 warm-up frames, then times N frames along a fixed key
//! script. A frame is timed from sending the SQL to the finished text. Moving
//! the player is not timed.
//!
//! Run:
//!   cargo run --release --bin doombench -- --preset all --frames 100
//!   cargo run --release --bin doombench -- --preset default --frames 5 --print

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use interchangedb::doombench::{
    self, BenchConfig as Config, Configuration, Measurement, Parsed, RoundStats, Workload, ROUNDS,
    SCREEN_ROWS, WARMUP_FRAMES,
};
use interchangedb::preset::{open_scratch, AnySession, OpenDb};
use interchangedb::types::civil;
use interchangedb::wal::SyncMode;

/// Receives the frame number and the frame text.
type FrameSink<'a> = &'a mut dyn FnMut(usize, &str) -> std::io::Result<()>;

/// Every player update the bench makes goes through these two helpers, which
/// count it; `run` checks the count against `player_updates_per_preset`.
fn reset(session: &mut AnySession, updates: &mut usize) -> interchangedb::Result<()> {
    *updates += 1;
    doombench::reset_player(session)
}

fn step(session: &mut AnySession, key: char, updates: &mut usize) -> interchangedb::Result<()> {
    *updates += 1;
    doombench::step_player(session, key)
}

/// Run `frames` timed frames (after warm-up) along the script. Frames of the
/// timed part go to `sink` when it is present (for `--print` and `--record`).
fn run_frames(
    session: &mut AnySession,
    config: &Config,
    updates: &mut usize,
    mut sink: Option<FrameSink>,
) -> interchangedb::Result<RoundStats> {
    reset(session, updates)?;
    let keys: Vec<char> = config.script.chars().collect();
    for n in 0..WARMUP_FRAMES {
        doombench::frame_of(config.workload, session)?;
        step(session, keys[n % keys.len()], updates)?;
    }
    reset(session, updates)?;
    let mut frame_ms = Vec::with_capacity(config.frames);
    for n in 0..config.frames {
        let start = Instant::now();
        let text = doombench::frame_of(config.workload, session)?;
        frame_ms.push(start.elapsed().as_secs_f64() * 1000.0);
        if let Some(sink) = sink.as_mut() {
            sink(n, &text)?;
        }
        step(session, keys[n % keys.len()], updates)?;
    }
    Ok(RoundStats::from_frame_ms(frame_ms))
}

fn memory_total_kib() -> u64 {
    let text = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    text.lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))
        .and_then(|rest| rest.trim().trim_end_matches("kB").trim().parse().ok())
        .unwrap_or(0)
}

fn git_commit() -> String {
    std::process::Command::new("git")
        .args(["-C", env!("CARGO_MANIFEST_DIR"), "rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

/// `YYYYMMDDTHHMMSSZ` in UTC.
fn utc_stamp() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    let (year, month, day) = civil::ymd_from_days((seconds / 86_400) as i32);
    let in_day = seconds % 86_400;
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        in_day / 3600,
        in_day % 3600 / 60,
        in_day % 60
    )
}

/// Every configuration of one round in the fixed order: presets, planners, models.
fn configuration_order(config: &Config) -> Vec<(usize, &'static str, &'static str)> {
    let mut order = Vec::new();
    for preset_index in 0..config.presets.len() {
        for planner in &config.planners {
            for model in &config.exec_models {
                order.push((preset_index, *planner, *model));
            }
        }
    }
    order
}

/// Usage errors (bad flags, output names that exist) return 2 before any
/// database is open; a failed run returns 1 after `run` has dropped its
/// databases, so their scratch directories are removed.
fn main() -> ExitCode {
    let arguments: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let config = match doombench::parse_bench_args(arguments) {
        Ok(Parsed::Help) => {
            print!("{}", doombench::USAGE);
            return ExitCode::SUCCESS;
        }
        Ok(Parsed::Run(config)) => config,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    // Open the output files first, as NEW files: a bad or repeated name fails
    // now, before the minutes of loading, and nothing is overwritten.
    let json_path = config.json.clone().unwrap_or_else(|| {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("results/doombench")
            .join(format!("{}.json", utc_stamp()))
    });
    let mut paths: Vec<&std::path::Path> = config.record.iter().map(|p| p.as_path()).collect();
    paths.push(&json_path);
    let mut files = match doombench::open_new_outputs(&paths) {
        Ok(files) => files,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    let json_file = files.pop().expect("json file");
    let record_file = files.pop();
    match run(&config, json_file, &json_path, record_file) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::from(1)
        }
    }
}

fn run(
    config: &Config,
    json_file: std::fs::File,
    json_path: &std::path::Path,
    record_file: Option<std::fs::File>,
) -> Result<(), String> {
    // The commit id is read once, before loading: it is the checkout's HEAD
    // when the run started.
    let commit = git_commit();
    let mut databases: Vec<(OpenDb, AnySession)> = Vec::new();
    for preset in &config.presets {
        let start = Instant::now();
        let db =
            open_scratch(preset, SyncMode::NoSync).map_err(|e| format!("open scratch: {e}"))?;
        let mut session = db.session();
        load_game(&mut session, config.workload).map_err(|e| format!("load game: {e}"))?;
        eprintln!(
            "{}: loaded in {:.1}s",
            preset.name,
            start.elapsed().as_secs_f64()
        );
        databases.push((db, session));
    }

    let order = configuration_order(config);
    let mut configurations: Vec<Configuration> = Vec::new();
    for &(preset_index, planner, model) in &order {
        let (db, session) = &mut databases[preset_index];
        select(session, planner, model);
        let explains = match config.workload {
            Workload::A => doombench::explain_frame_as_written(session)
                .and_then(|written| Ok((written, doombench::explain_frame(session)?))),
            Workload::B => doombench::explain_frame_b(session).map(|text| (text.clone(), text)),
        }
        .map_err(|e| format!("explain: {e}"))?;
        configurations.push(Configuration {
            preset: db.preset().name.to_string(),
            engine: db.engine_name().to_string(),
            planner: session.planner_name().to_string(),
            execution_model: session.execution_model_name().to_string(),
            explain: explains.0,
            explain_with_angle_literal: explains.1,
        });
    }

    let mut recorded = String::new();
    let mut measurements: Vec<Measurement> = Vec::new();
    let mut updates = vec![0usize; config.presets.len()];
    for round in 0..ROUNDS {
        for (cell, &(preset_index, planner, model)) in order.iter().enumerate() {
            let session = &mut databases[preset_index].1;
            select(session, planner, model);
            let show = cell == 0 && round == 0;
            let print = config.print && show;
            let record = config.record.is_some() && show;
            // A closed stdout (`--print | head`) is an error, not a panic.
            let mut sink = |n: usize, text: &str| -> std::io::Result<()> {
                if print {
                    writeln!(std::io::stdout().lock(), "frame {n}\n{text}")?;
                }
                if record {
                    recorded.push_str(&format!("frame {n}\n{text}"));
                }
                Ok(())
            };
            let sink: Option<FrameSink> = if print || record {
                Some(&mut sink)
            } else {
                None
            };
            let stats = run_frames(session, config, &mut updates[preset_index], sink)
                .map_err(|e| format!("run frames: {e}"))?;
            eprintln!(
                "round {} {:>14} {:>10} {:>7}: {:8.1} frames/s  p50 {:7.2} ms  p99 {:7.2} ms",
                round + 1,
                config.presets[preset_index].name,
                planner,
                model,
                stats.frames_per_second,
                stats.frame_ms_p50,
                stats.frame_ms_p99
            );
            measurements.push(Measurement {
                configuration: cell,
                round: round + 1,
                stats,
            });
        }
    }
    // The update count is fully determined by the constants and the flags, so
    // it must match exactly; a mismatch means the loop and the figure drifted.
    let expected = doombench::player_updates_per_preset(
        config.frames,
        config.planners.len() * config.exec_models.len(),
    );
    for (preset, count) in config.presets.iter().zip(&updates) {
        if *count != expected {
            return Err(format!(
                "{}: {count} player updates, expected {expected}",
                preset.name
            ));
        }
    }
    if let Some(mut file) = record_file {
        file.write_all(recorded.as_bytes())
            .and_then(|()| file.flush())
            .map_err(|e| format!("write --record file: {e}"))?;
    }
    write_json(
        config,
        &configurations,
        &measurements,
        json_file,
        json_path,
        &commit,
    )
}

/// Workload A loads the 327,680 `rays` rows. Workload B needs only the tables
/// around the walk, so it loads one angle of `rays` (5,120 rows, never read)
/// and then the `raydirs` table.
fn load_game(session: &mut AnySession, workload: Workload) -> interchangedb::Result<()> {
    match workload {
        Workload::A => doombench::load(session, doombench::ANGLES),
        Workload::B => {
            doombench::load(session, 1)?;
            doombench::load_walk(session)
        }
    }
}

/// Switch the session to one configuration (no reload needed).
fn select(session: &mut AnySession, planner: &str, model: &str) {
    session.set_planner(doombench::planner_by_name(planner).expect("known planner"));
    session.set_execution_model(doombench::exec_model_by_name(model).expect("known model"));
}

fn write_json(
    config: &Config,
    configurations: &[Configuration],
    measurements: &[Measurement],
    mut file: std::fs::File,
    path: &std::path::Path,
    commit: &str,
) -> Result<(), String> {
    let facts = serde_json::json!({
        "stamp_utc": utc_stamp(),
        "commit": commit,
        "cores": std::thread::available_parallelism().map(|n| n.get()).unwrap_or(0),
        "memory_total_kib": memory_total_kib(),
        "frames": config.frames,
        "warmup_frames": WARMUP_FRAMES,
        "rounds": ROUNDS,
        "script": config.script,
        "screen_rows": SCREEN_ROWS,
        "workload": config.workload.name(),
    });
    let document = doombench::results_json(
        facts,
        configurations,
        measurements,
        &config.skipped,
        (config.print || config.record.is_some()).then_some((0, 1)),
    );
    let text = serde_json::to_string_pretty(&document).map_err(|e| format!("serialize: {e}"))?;
    writeln!(file, "{text}")
        .and_then(|()| file.flush())
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    eprintln!("wrote {}", path.display());
    Ok(())
}
