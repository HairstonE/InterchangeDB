//! `idb-pgserver --listen 127.0.0.1:55432 --preset default --connections-max 32 --sync none`

use std::path::PathBuf;
use std::process::ExitCode;

use idb_pgserver::Server;
use interchangedb::preset::{open_scratch_in, Preset};
use interchangedb::wal::SyncMode;

const USAGE: &str = "usage: idb-pgserver [--listen <addr:port>] [--preset <name>] \
[--connections-max <n>] [--sync <none|durable>] [--scratch-dir <path>]";

struct Arguments {
    listen: String,
    preset: String,
    connections_max: usize,
    sync: SyncMode,
    scratch_dir: Option<PathBuf>,
}

fn parse_arguments() -> Result<Arguments, String> {
    let mut arguments = Arguments {
        listen: "127.0.0.1:55432".to_owned(),
        preset: "default".to_owned(),
        connections_max: 32,
        sync: SyncMode::NoSync,
        scratch_dir: None,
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
    // but table pages stay in memory and the scratch directory is removed at
    // exit, so the server still cannot reopen a database. `--scratch-dir`
    // puts the log on a chosen disk: the default temp directory is often tmpfs.
    let database = match open_scratch_in(preset, arguments.sync, arguments.scratch_dir.as_deref()) {
        Ok(database) => database,
        Err(error) => {
            eprintln!("open scratch database: {error}");
            return ExitCode::FAILURE;
        }
    };
    let server = match Server::bind(&arguments.listen, database, arguments.connections_max).await {
        Ok(server) => server,
        Err(error) => {
            eprintln!("bind {}: {error}", arguments.listen);
            return ExitCode::FAILURE;
        }
    };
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
    match server.run().await {}
}
