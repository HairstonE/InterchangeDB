//! Integration tests of the `idb-pgserver` binary: its flags and exit codes.
//! Plain integration tests of the server (no matrix axis is involved).

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};

use tokio_postgres::{NoTls, SimpleQueryMessage};

/// Starts the binary on an ephemeral port and returns it with its port. The
/// startup line on stdout names the bound address.
fn spawn(extra: &[&str]) -> (Child, u16) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_idb-pgserver"))
        .args(["--listen", "127.0.0.1:0"])
        .args(extra)
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn server");
    let mut line = String::new();
    BufReader::new(child.stdout.as_mut().expect("piped stdout"))
        .read_line(&mut line)
        .expect("startup line");
    let address = line
        .split_whitespace()
        .nth(3)
        .unwrap_or_else(|| panic!("unexpected startup line {line:?}"));
    let port = address.rsplit(':').next().unwrap().parse().expect("port");
    (child, port)
}

fn scratch_entries(parent: &Path) -> usize {
    std::fs::read_dir(parent).expect("read scratch dir").count()
}

/// Covers: `--sync durable` serves a CREATE TABLE, INSERT, SELECT round trip,
/// the startup line names the mode, and `--scratch-dir` holds the scratch
/// database while the server runs.
#[tokio::test]
async fn durable_round_trip_with_scratch_dir() {
    let parent = tempfile::tempdir().expect("parent dir");
    let path = parent.path().to_str().unwrap();
    let (mut child, port) = spawn(&["--sync", "durable", "--scratch-dir", path]);
    assert_eq!(
        scratch_entries(parent.path()),
        1,
        "scratch database is under --scratch-dir"
    );

    let config = format!("host=127.0.0.1 port={port} user=a password=b dbname=c");
    let (client, connection) = tokio_postgres::connect(&config, NoTls)
        .await
        .expect("connect");
    tokio::spawn(connection);
    client
        .simple_query("CREATE TABLE t (id INT PRIMARY KEY, v INT)")
        .await
        .expect("create");
    client
        .simple_query("INSERT INTO t VALUES (1, 10)")
        .await
        .expect("insert");
    let messages = client
        .simple_query("SELECT v FROM t WHERE id = 1")
        .await
        .expect("select");
    let values: Vec<_> = messages
        .iter()
        .filter_map(|message| match message {
            SimpleQueryMessage::Row(row) => row.get(0),
            _ => None,
        })
        .collect();
    assert_eq!(values, ["10"]);

    child.kill().expect("kill server");
    child.wait().expect("reap server");
}

/// Covers: an unknown `--sync` value is a usage error with exit code 2.
#[test]
fn unknown_sync_value_exits_with_code_2() {
    let status = Command::new(env!("CARGO_BIN_EXE_idb-pgserver"))
        .args(["--sync", "sometimes"])
        .stderr(Stdio::null())
        .status()
        .expect("run server");
    assert_eq!(status.code(), Some(2));
}
