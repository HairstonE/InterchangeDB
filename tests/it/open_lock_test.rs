//! Q-63: two opens of one data directory must not both succeed.
//!
//! Path 1 (conformance): each test body is generic over the engine and runs
//! once per file-backed engine (B+Tree on a `FileDiskManager`, LSM). The two
//! engines of a pair get their own engine directories, so the only thing
//! shared is the data directory that holds the WAL; the lock must live there.

use std::path::Path;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::database::Database;
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::engines::lsm::LsmEngine;
use interchangedb::storage::{FileDiskManager, StorageEngine};
use interchangedb::txn::TxnMode;
use tempfile::tempdir;

fn btree_engine(engine_dir: &Path) -> BTreeEngine {
    let dm = FileDiskManager::create(engine_dir.join("test.db")).unwrap();
    BTreeEngine::new(BufferPoolManager::new(64, dm)).unwrap()
}

fn lsm_engine(engine_dir: &Path) -> LsmEngine {
    LsmEngine::new(engine_dir).unwrap()
}

/// Returns the failure instead of panicking, so one engine's failure does
/// not hide the other's.
fn second_open_fails<E: StorageEngine + 'static>(
    name: &str,
    make: impl Fn(&Path) -> E,
) -> Result<(), String> {
    let data = tempdir().unwrap();
    let engines = tempdir().unwrap();
    let (dir_a, dir_b) = (engines.path().join("a"), engines.path().join("b"));
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();
    let first = Database::open(data.path(), make(&dir_a))
        .map_err(|e| format!("{name}: first open: {e}"))?;
    let error = match Database::open(data.path(), make(&dir_b)) {
        Ok(_) => return Err(format!("{name}: second open of a live directory succeeded")),
        Err(e) => e.to_string(),
    };
    let shown = data.path().display().to_string();
    if !error.contains(&shown) {
        return Err(format!("{name}: error must name {shown}: {error}"));
    }
    drop(first);
    Ok(())
}

fn reopen_after_drop<E: StorageEngine + 'static>(
    name: &str,
    make: impl Fn(&Path) -> E,
) -> Result<(), String> {
    let data = tempdir().unwrap();
    let engines = tempdir().unwrap();
    for round in 0..2 {
        let dir = engines.path().join(round.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        let db = Database::open(data.path(), make(&dir))
            .map_err(|e| format!("{name}: open #{round}: {e}"))?;
        drop(db);
    }
    Ok(())
}

/// Assert after every engine ran, so the output names every failing engine.
fn assert_all_ok(results: Vec<Result<(), String>>) {
    let failures: Vec<String> = results.into_iter().filter_map(Result::err).collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Covers: a live `Database` holds its directory; a second open fails with an
/// error that names the directory, instead of two writers sharing one WAL.
#[test]
fn q63_second_open_of_the_same_directory_fails_while_the_first_is_alive() {
    assert_all_ok(vec![
        second_open_fails("btree", btree_engine),
        second_open_fails("lsm", lsm_engine),
    ]);
}

/// Covers: the lock dies with the `Database`, so a clean reopen still works.
#[test]
fn q63_open_succeeds_again_after_the_first_database_is_dropped() {
    assert_all_ok(vec![
        reopen_after_drop("btree", btree_engine),
        reopen_after_drop("lsm", lsm_engine),
    ]);
}

// ---------------------------------------------------------------------------
// Two processes: a killed process must not leave a stale lock.
// ---------------------------------------------------------------------------

const DIR_VAR: &str = "Q63_CHILD_DIR";
const ENGINE_DIR_VAR: &str = "Q63_CHILD_ENGINE_DIR";
const READY_LINE: &str = "Q63_CHILD_READY";
/// The parent always kills the child; this bound only stops an orphan if the
/// parent dies first. The child must not release the lock by itself while
/// the parent is still testing.
const CHILD_SLEEP_SECONDS_MAX: u64 = 300;

/// Child side. Opens the directory, prints the ready line, and holds the lock
/// until killed (bounded by `CHILD_SLEEP_SECONDS_MAX`). Returns at once unless
/// the parent set `Q63_CHILD_DIR`, so the nightly `--ignored` run is harmless.
#[cfg(unix)]
#[test]
#[ignore = "child of the q63_ two-process test; runs only with Q63_CHILD_DIR set"]
fn child_q63_holds_the_lock() {
    let Some(dir) = std::env::var_os(DIR_VAR) else {
        return;
    };
    // The parent created both directories and removes them; the child creates nothing.
    let engine_dir = std::env::var_os(ENGINE_DIR_VAR).expect("parent sets the engine directory");
    let _db = Database::open(Path::new(&dir), btree_engine(Path::new(&engine_dir))).unwrap();
    println!("{READY_LINE}");
    std::thread::sleep(std::time::Duration::from_secs(CHILD_SLEEP_SECONDS_MAX));
}

/// Covers: a lock held by another process blocks an open with an error that
/// names the directory, and killing that process (no clean shutdown) leaves
/// no stale lock, because the kernel drops it with the process.
#[cfg(unix)]
#[test]
fn q63_lock_held_by_another_process_blocks_open_and_dies_with_it() {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    let root = tempdir().unwrap();
    let make_dir = |name: &str| {
        let dir = root.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    };
    let data = make_dir("data");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "open_lock_test::child_q63_holds_the_lock",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(DIR_VAR, &data)
        .env(ENGINE_DIR_VAR, make_dir("child_engine"))
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let ready = lines.any(|line| line.map(|l| l.contains(READY_LINE)).unwrap_or(false));
    if !ready {
        let _ = child.kill();
        let _ = child.wait();
        panic!("child exited before printing {READY_LINE}");
    }

    let blocked = Database::open(&data, btree_engine(&make_dir("blocked_engine")));
    let shown = data.display().to_string();
    let outcome = match blocked {
        Ok(_) => Err("open succeeded while another process held the directory".to_string()),
        Err(e) if e.to_string().contains(&shown) => Ok(()),
        Err(e) => Err(format!("error must name {shown}: {e}")),
    };

    child.kill().unwrap();
    child.wait().unwrap();
    outcome.unwrap();

    Database::open(&data, btree_engine(&make_dir("reopen_engine")))
        .unwrap_or_else(|e| panic!("open after the holder was killed: {e}"));
}

/// Covers: the lock lives as long as anything that can write the log. A
/// transaction handle shares the WAL with the `Database`, so it keeps the
/// directory locked after the `Database` itself is gone.
#[test]
fn q63_lock_is_held_while_a_transaction_handle_outlives_the_database() {
    let data = tempdir().unwrap();
    let engines = tempdir().unwrap();
    let engine_dir = |name: &str| {
        let dir = engines.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    };
    let first = Database::open(data.path(), btree_engine(&engine_dir("a"))).expect("first open");
    let txn = first.begin_txn(TxnMode::ReadWrite).unwrap();
    let handle = first.txn_engine_handle(txn).unwrap();
    drop(first);

    let second = Database::open(data.path(), btree_engine(&engine_dir("b")));
    assert!(second.is_err(), "open succeeded while a handle was alive");

    drop(handle);
    Database::open(data.path(), btree_engine(&engine_dir("c")))
        .unwrap_or_else(|e| panic!("open after the handle dropped: {e}"));
}
