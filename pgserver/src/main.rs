//! `idb-pgserver --listen 127.0.0.1:55432 --preset default --connections-max 32 --sync none
//! --exec-model batch`

use std::path::PathBuf;
use std::process::ExitCode;

use idb_pgserver::{open_server_database, Server};
use interchangedb::doombench::exec_model_by_name;
use interchangedb::execution::ExecModel;
use interchangedb::preset::Preset;
use interchangedb::wal::SyncMode;
use tokio::signal::unix::{signal, SignalKind};

const USAGE: &str = "usage: idb-pgserver [--listen <addr:port>] [--preset <name>] \
[--connections-max <n>] [--sync <none|durable>] [--scratch-dir <path>] \
[--exec-model <volcano|push|batch>]";

struct Arguments {
    listen: String,
    preset: String,
    connections_max: usize,
    sync: SyncMode,
    scratch_dir: Option<PathBuf>,
    /// `None` keeps the preset's model.
    exec_model: Option<ExecModel>,
}

fn parse_arguments() -> Result<Arguments, String> {
    let mut arguments = Arguments {
        listen: "127.0.0.1:55432".to_owned(),
        preset: "default".to_owned(),
        connections_max: 32,
        sync: SyncMode::NoSync,
        scratch_dir: None,
        exec_model: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--listen" => arguments.listen = value()?,
            "--preset" => arguments.preset = value()?,
            "--connections-max" => {
                arguments.connections_max = value()?
                    .parse()
                    .ok()
                    .filter(|count| *count > 0)
                    .ok_or("--connections-max must be a positive number")?;
            }
            "--sync" => {
                arguments.sync = match value()?.as_str() {
                    "none" => SyncMode::NoSync,
                    "durable" => SyncMode::Durable,
                    other => return Err(format!("unknown sync mode {other:?}")),
                };
            }
            "--scratch-dir" => arguments.scratch_dir = Some(PathBuf::from(value()?)),
            "--exec-model" => {
                let name = value()?;
                arguments.exec_model =
                    Some(exec_model_by_name(&name).ok_or(format!("unknown exec model {name:?}"))?);
            }
            _ => return Err(format!("unknown argument {flag}")),
        }
    }
    Ok(arguments)
}

#[tokio::main]
async fn main() -> ExitCode {
    let arguments = match parse_arguments() {
        Ok(arguments) => arguments,
        Err(message) => {
            eprintln!("{message}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let Some(preset) = Preset::by_name(&arguments.preset) else {
        eprintln!("unknown preset {:?}\n{USAGE}", arguments.preset);
        return ExitCode::from(2);
    };
    // NOTE: presets open scratch databases only (no --data-dir): file-backed
    // open waits on tracker tasks Q-56 and Q-57. The default is NoSync, as the
    // doombench binary does. With `--sync durable`, every commit syncs the log,
    // but table pages stay in memory and the scratch directory is removed on a
    // clean stop, so the server still cannot reopen a database. `--scratch-dir`
    // puts the log on a chosen disk: the default temp directory is often tmpfs.
    // NOTE: the directory is removed on a clean stop (SIGTERM or SIGINT), not
    // on SIGKILL, which no process can handle: a killed server leaks its
    // `idb-scratch-*` directory.
    let mut database =
        match open_server_database(preset, arguments.sync, arguments.scratch_dir.as_deref()) {
            Ok(database) => database,
            Err(error) => {
                eprintln!("open scratch database: {error}");
                return ExitCode::FAILURE;
            }
        };
    if let Some(model) = arguments.exec_model {
        database.set_execution_model(model);
    }
    let server = match Server::bind(&arguments.listen, database, arguments.connections_max).await {
        Ok(server) => server,
        Err(error) => {
            eprintln!("bind {}: {error}", arguments.listen);
            return ExitCode::FAILURE;
        }
    };
    // Either signal ends `run`. Returning from main then drops the runtime,
    // which drops every open connection task (and its database handle), so
    // the last `Arc` to the scratch directory goes and the directory is
    // removed even while a client is connected. No grace wait: a client
    // that is mid-statement is cut off, which is fine for a scratch server.
    let (mut terminate, mut interrupt) = match (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) {
        (Ok(terminate), Ok(interrupt)) => (terminate, interrupt),
        (Err(error), _) | (_, Err(error)) => {
            eprintln!("install signal handlers: {error}");
            return ExitCode::FAILURE;
        }
    };
    // The handlers are installed before the "listening" line, because a
    // caller may send a signal as soon as it reads that line.
    println!(
        "idb-pgserver listening on {} (preset {}, sync {}, up to {} connections)",
        server.local_addr().expect("bound socket has an address"),
        arguments.preset,
        match arguments.sync {
            SyncMode::NoSync => "none",
            SyncMode::Durable => "durable",
        },
        arguments.connections_max
    );
    tokio::select! {
        never = server.run() => match never {},
        _ = terminate.recv() => {}
        _ = interrupt.recv() => {}
    }
    ExitCode::SUCCESS
}
