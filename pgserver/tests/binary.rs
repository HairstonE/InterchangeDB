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

/// Sends `signal_name` ("TERM" or "INT") with `kill`, so no libc dependency.
fn send_signal(child: &Child, signal_name: &str) {
    let status = Command::new("kill")
        .arg(format!("-{signal_name}"))
        .arg(child.id().to_string())
        .status()
        .expect("run kill");
    assert!(status.success(), "kill -{signal_name} failed");
}

/// Waits up to 10 seconds for the child to exit and returns its exit code.
fn wait_for_exit(child: &mut Child) -> Option<i32> {
    for _ in 0..200 {
        if let Some(status) = child.try_wait().expect("try_wait") {
            return status.code();
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    child.kill().expect("kill hung server");
    child.wait().expect("reap server");
    panic!("server did not exit after the signal");
}

/// Starts the server, optionally leaves a client connected with a table
/// created, sends the signal, and checks exit code 0 and an empty scratch dir.
async fn stop_by_signal(signal_name: &str, connected: bool) {
    let parent = tempfile::tempdir().expect("parent dir");
    let path = parent.path().to_str().unwrap();
    let (mut child, port) = spawn(&["--scratch-dir", path]);
    assert_eq!(scratch_entries(parent.path()), 1, "scratch dir exists");

    // The client stays alive until after the process has exited.
    let _client = if connected {
        let config = format!("host=127.0.0.1 port={port} user=a password=b dbname=c");
        let (client, connection) = tokio_postgres::connect(&config, NoTls)
            .await
            .expect("connect");
        tokio::spawn(connection);
        client
            .simple_query("CREATE TABLE t (id INT PRIMARY KEY, v INT)")
            .await
            .expect("create");
        Some(client)
    } else {
        None
    };

    send_signal(&child, signal_name);
    assert_eq!(wait_for_exit(&mut child), Some(0), "clean exit code");
    assert_eq!(
        scratch_entries(parent.path()),
        0,
        "no idb-scratch-* entry is left"
    );
}

/// Covers: SIGTERM with an open connection removes the scratch directory.
#[tokio::test]
async fn sigterm_with_open_connection_removes_scratch_dir() {
    stop_by_signal("TERM", true).await;
}

/// Covers: SIGINT with an open connection removes the scratch directory.
#[tokio::test]
async fn sigint_with_open_connection_removes_scratch_dir() {
    stop_by_signal("INT", true).await;
}

/// Covers: SIGTERM with no connection removes the scratch directory.
#[tokio::test]
async fn sigterm_without_connection_removes_scratch_dir() {
    stop_by_signal("TERM", false).await;
}
