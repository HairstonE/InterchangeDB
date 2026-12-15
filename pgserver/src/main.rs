//! `idb-pgserver --listen 127.0.0.1:55432 --preset default --connections-max 32`

use std::process::ExitCode;

use idb_pgserver::Server;
use interchangedb::preset::{open_scratch, Preset};
use interchangedb::wal::SyncMode;

const USAGE: &str =
    "usage: idb-pgserver [--listen <addr:port>] [--preset <name>] [--connections-max <n>]";

struct Arguments {
    listen: String,
    preset: String,
    connections_max: usize,
}

fn parse_arguments() -> Result<Arguments, String> {
    let mut arguments = Arguments {
        listen: "127.0.0.1:55432".to_owned(),
        preset: "default".to_owned(),
        connections_max: 32,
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
    // open waits on tracker tasks Q-56 and Q-57. NoSync as the doombench
    // binary does; a scratch database has nothing to recover.
    let database = match open_scratch(preset, SyncMode::NoSync) {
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
        "idb-pgserver listening on {} (preset {}, up to {} connections)",
        server.local_addr().expect("bound socket has an address"),
        arguments.preset,
        arguments.connections_max
    );
    match server.run().await {}
}
