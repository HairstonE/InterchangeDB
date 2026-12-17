//! Q-56, verification path 5 (crash recovery): catalog changes made with SQL
//! (CREATE and DROP TABLE, CREATE INDEX, CREATE and DROP VIEW, ANALYZE) must
//! survive a restart that has no checkpoint, and each statement must be all
//! or nothing wherever the log ends.
//!
//! ## Method
//!
//! A file-backed database is opened in `SyncMode::Durable` over a data
//! directory (table engine files under it, log in `wal/`, index files in
//! `indexes/`), the way the README quick start opens one. A session runs the
//! statements. Then either every handle is dropped with NO `checkpoint()`
//! call, or (most tests) the statements run in a child process (this test
//! binary re-run with `Q56_CHILD_DIR` set) that calls `std::process::abort()`
//! after the last statement returned: nothing is flushed. The parent asserts
//! death by SIGABRT, reopens the directory, and checks what survived.
//!
//! The sweeps copy the child's directory once per cut of the log (after each
//! record and one byte short of it, from the last checkpoint on), reopen
//! each copy, and record every catalog row. All or nothing means the rows
//! take exactly two values over the cuts: the state before the statement,
//! then the state after it.
//!
//! NOTE: no registry of reopenable file-backed SQL presets exists
//! (`open_scratch` is scratch-only, see `src/preset.rs`). The body is written
//! once and looped over both engine kinds (B+Tree and LSM, every
//! `EngineKind`); a failure names the engine.

use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use tempfile::tempdir;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::catalog::ids::IndexBackend;
use interchangedb::catalog::system_tables;
use interchangedb::catalog::{Catalog, IndexDef, FIRST_USER_TABLE_ID};
use interchangedb::database::Database;
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::engines::lsm::LsmEngine;
use interchangedb::layout::{DataLayout, LayoutCtx, RowLayout};
use interchangedb::session::{QueryResult, Session};
use interchangedb::storage::{FileDiskManager, StorageEngine};
use interchangedb::types::Value;
use interchangedb::wal::{LogPayload, LogRecord};

const DIR_VAR: &str = "Q56_CHILD_DIR";
const ENGINE_VAR: &str = "Q56_CHILD_ENGINE";
const SCENARIO_VAR: &str = "Q56_CHILD_SCENARIO";
const SIGABRT: i32 = 6;
const ENGINES: [&str; 2] = ["btree", "lsm"];

type Execute<'a> = &'a mut dyn FnMut(&str) -> Result<QueryResult, String>;

fn open_btree(dir: &Path) -> BTreeEngine {
    let disk = FileDiskManager::open_or_create(dir.join("data.db")).unwrap();
    BTreeEngine::new(BufferPoolManager::new(64, disk)).unwrap()
}

fn open_lsm(dir: &Path) -> LsmEngine {
    LsmEngine::new(&dir.join("lsm")).unwrap()
}

/// The catalog of a file-backed database, as the README opens it.
fn open_catalog<E: StorageEngine + 'static>(
    database: &Arc<Database<E>>,
    dir: &Path,
) -> Arc<Catalog<E>> {
    Arc::new(
        Catalog::open_logged(
            database.engine_arc().clone(),
            database.clone(),
            dir.join("indexes"),
            interchangedb::default_index_opener(),
        )
        .unwrap(),
    )
}

/// Every row of every system table, one line per row. Two catalogs with the
/// same text hold the same rows.
fn catalog_rows<E: StorageEngine>(catalog: &Catalog<E>) -> String {
    let mut text = String::new();
    for schema in [
        system_tables::sys_tables_schema(),
        system_tables::sys_columns_schema(),
        system_tables::sys_indexes_schema(),
        system_tables::sys_table_stats_schema(),
        system_tables::sys_column_stats_schema(),
        system_tables::sys_views_schema(),
    ] {
        let column_types = schema.column_types();
        let ctx = LayoutCtx {
            column_types: &column_types,
            table_id: schema.table_id,
        };
        for row in RowLayout.scan_table(&**catalog.engine(), ctx) {
            let (_, values) = row.unwrap();
            text.push_str(&format!("{}: {values:?}\n", schema.name));
        }
    }
    text
}

/// Open database + catalog + two sessions on `dir` in Durable mode and run
/// `body` with an `execute` function; everything is dropped when `body`
/// returns, with no checkpoint. Besides SQL for session A, `execute` takes:
/// `@b <sql>` (session B), `@checkpoint`, `@catalog_rows`, `@table_id <t>`,
/// `@index_count <t>`, `@stats <t>` (the last four answer with
/// `QueryResult::Explain(text)`), and `@create_index_then_die <name> <table>
/// <column>`, which registers an index and aborts the process inside its
/// fill, the point where `CREATE INDEX` backfills.
fn with_session<E: StorageEngine + 'static, R>(
    dir: &Path,
    engine: E,
    body: impl FnOnce(Execute) -> R,
) -> R {
    let database = Arc::new(Database::open(dir, engine).unwrap());
    let catalog = open_catalog(&database, dir);
    let mut a = Session::new(database.clone(), catalog.clone());
    let mut b = Session::new(database.clone(), catalog.clone());
    let text = |s: String| Ok(QueryResult::Explain(s));
    body(&mut |command| {
        let err = |e: interchangedb::Error| e.to_string();
        let mut words = command.split(' ');
        match words.next().unwrap() {
            "@b" => b.execute(&command[3..]).map_err(err),
            "@checkpoint" => database.checkpoint().map(|_| QueryResult::Ack).map_err(err),
            "@catalog_rows" => text(catalog_rows(&catalog)),
            "@table_id" => {
                let schema = catalog.get_table(words.next().unwrap()).map_err(err)?;
                text(schema.table_id.0.to_string())
            }
            "@index_count" => {
                let schema = catalog.get_table(words.next().unwrap()).map_err(err)?;
                let handles = catalog
                    .indexes_for_table(schema.table_id, &schema)
                    .map_err(err)?;
                text(handles.len().to_string())
            }
            "@stats" => {
                let schema = catalog.get_table(words.next().unwrap()).map_err(err)?;
                let table = catalog.get_table_stats(schema.table_id).map_err(err)?;
                let column = catalog.get_column_stats(schema.table_id, 1).map_err(err)?;
                text(format!(
                    "rows={:?} v_ndv={:?}",
                    table.map(|s| s.row_count),
                    column.map(|s| s.ndv)
                ))
            }
            "@create_index_then_die" => {
                let (name, table) = (words.next().unwrap(), words.next().unwrap());
                let schema = catalog.get_table(table).map_err(err)?;
                let def = IndexDef {
                    name: name.to_string(),
                    table_id: schema.table_id,
                    columns: vec![words.next().unwrap().parse().unwrap()],
                    unique: false,
                    backend: IndexBackend::BTree,
                };
                catalog
                    .create_index_filled(def, |_| std::process::abort())
                    .map_err(err)?;
                unreachable!("the fill aborts the process")
            }
            _ => a.execute(command).map_err(err),
        }
    })
}

fn with_engine<R>(name: &str, dir: &Path, body: impl FnOnce(Execute) -> R) -> R {
    match name {
        "btree" => with_session(dir, open_btree(dir), body),
        "lsm" => with_session(dir, open_lsm(dir), body),
        other => panic!("unknown engine {other}"),
    }
}

fn run(name: &str, execute: Execute, sql: &str) {
    execute(sql).unwrap_or_else(|e| panic!("{name}: {sql}: {e}"));
}

fn text_of(name: &str, execute: Execute, command: &str) -> String {
    match execute(command) {
        Ok(QueryResult::Explain(text)) => text,
        other => panic!("{name}: {command}: {other:?}"),
    }
}

fn rows_of(execute: Execute, sql: &str) -> Result<Vec<Vec<Value>>, String> {
    match execute(sql)? {
        QueryResult::Rows { rows, .. } => Ok(rows),
        other => Err(format!("{sql}: not rows: {other:?}")),
    }
}

fn assert_all_ok(failures: Vec<String>) {
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The statements each child runs before it aborts. A child runs only one.
fn scenario(name: &str, scenario: &str, execute: Execute) {
    let script: &[&str] = match scenario {
        "create_and_fill" => &[
            "CREATE TABLE t (id INT PRIMARY KEY, v INT)",
            "INSERT INTO t VALUES (1, 10)",
        ],
        "checkpoint_then_create_and_fill" => &[
            "@checkpoint",
            "CREATE TABLE t (id INT PRIMARY KEY, v INT)",
            "INSERT INTO t VALUES (1, 10)",
        ],
        "open_transaction" => &[
            "CREATE TABLE t (id INT PRIMARY KEY, v INT)",
            "INSERT INTO t VALUES (1, 10)",
            "BEGIN",
            "INSERT INTO t VALUES (2, 20)",
            "@b CREATE TABLE u (id INT PRIMARY KEY)",
        ],
        "index_and_analyze" => &[
            "CREATE TABLE t (id INT PRIMARY KEY, v INT)",
            "INSERT INTO t VALUES (1, 10)",
            "CREATE INDEX t_by_v ON t (v)",
            "ANALYZE TABLE t",
        ],
        "views" => &[
            "CREATE TABLE t (id INT PRIMARY KEY, v INT)",
            "CREATE VIEW v1 AS SELECT id FROM t",
            "CREATE VIEW v2 AS SELECT v FROM t",
            "DROP VIEW v2",
        ],
        "drop_after_checkpoint" => &[
            "CREATE TABLE t (id INT PRIMARY KEY, v INT)",
            "INSERT INTO t VALUES (1, 10)",
            "@checkpoint",
            "DROP TABLE t",
        ],
        "index_fill_dies" => &[
            "CREATE TABLE t (id INT PRIMARY KEY, v INT)",
            "INSERT INTO t VALUES (1, 10)",
            "@checkpoint",
            "@create_index_then_die t_by_v t 1",
        ],
        "sweep_create" => &[
            "@checkpoint",
            "CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT)",
        ],
        "sweep_drop" => &[
            "CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT)",
            "INSERT INTO t VALUES (1, 10, 100)",
            "CREATE INDEX t_by_a ON t (a)",
            "@checkpoint",
            "DROP TABLE t",
        ],
        "sweep_analyze" => &[
            "CREATE TABLE t (id INT PRIMARY KEY, v INT)",
            "INSERT INTO t VALUES (1, 10)",
            "ANALYZE TABLE t",
            "INSERT INTO t VALUES (2, 20)",
            "@checkpoint",
            "ANALYZE TABLE t",
        ],
        "sweep_views" => &[
            "CREATE TABLE t (id INT PRIMARY KEY, v INT)",
            "CREATE VIEW v1 AS SELECT id FROM t",
            "CREATE VIEW v2 AS SELECT v FROM t",
            "@checkpoint",
            "DROP VIEW v1, v2",
        ],
        other => panic!("unknown scenario {other}"),
    };
    for sql in script {
        run(name, execute, sql);
    }
}

#[test]
#[ignore = "child of q56_ parent tests; runs only with Q56_CHILD_DIR set"]
fn child_q56() {
    let Some(dir) = std::env::var_os(DIR_VAR) else {
        return;
    };
    let name = std::env::var(ENGINE_VAR).unwrap();
    let chosen = std::env::var(SCENARIO_VAR).unwrap();
    with_engine(&name, Path::new(&dir), |execute| {
        scenario(&name, &chosen, execute);
        std::process::abort()
    })
}

/// Run `chosen` in a child on `dir` with engine `name`; the child must die
/// by SIGABRT (a panic in the child is a failure here).
fn run_child(name: &str, chosen: &str, dir: &Path) {
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "ddl_durability_test::child_q56", "--ignored"])
        .env(DIR_VAR, dir)
        .env(ENGINE_VAR, name)
        .env(SCENARIO_VAR, chosen)
        .status()
        .unwrap();
    assert_eq!(
        status.signal(),
        Some(SIGABRT),
        "{name}: child {chosen} must abort, got {status:?}"
    );
}

fn check_row_present(name: &str, execute: Execute) -> Result<(), String> {
    let rows = rows_of(execute, "SELECT id, v FROM t").map_err(|e| format!("{name}: {e}"))?;
    if rows == vec![vec![Value::Int32(1), Value::Int32(10)]] {
        Ok(())
    } else {
        Err(format!("{name}: rows of t after reopen: {rows:?}"))
    }
}

/// Goal: a table and its row, then a normal close with no checkpoint, are
/// both there after reopen.
#[test]
fn q56_table_created_and_filled_survives_a_close_without_checkpoint() {
    let mut failures = Vec::new();
    for name in ENGINES {
        let dir = tempdir().unwrap();
        with_engine(name, dir.path(), |execute| {
            scenario(name, "create_and_fill", execute)
        });
        let checked = with_engine(name, dir.path(), |execute| check_row_present(name, execute));
        failures.extend(checked.err());
    }
    assert_all_ok(failures);
}

/// Goal: the statements returned, then the process dies; the table and its
/// row are there after reopen.
#[test]
fn q56_table_survives_a_process_abort_after_the_statement_returned() {
    let mut failures = Vec::new();
    for name in ENGINES {
        let dir = tempdir().unwrap();
        run_child(name, "create_and_fill", dir.path());
        let checked = with_engine(name, dir.path(), |execute| check_row_present(name, execute));
        failures.extend(checked.err());
    }
    assert_all_ok(failures);
}

/// Control. Goal: with a checkpoint (which flushes the engine) the table and
/// row are there after reopen, on main as well.
#[test]
fn q56_table_survives_a_checkpoint_then_reopen() {
    let mut failures = Vec::new();
    for name in ENGINES {
        let dir = tempdir().unwrap();
        with_engine(name, dir.path(), |execute| {
            scenario(name, "create_and_fill", execute);
            run(name, execute, "@checkpoint");
        });
        let checked = with_engine(name, dir.path(), |execute| check_row_present(name, execute));
        failures.extend(checked.err());
    }
    assert_all_ok(failures);
}

/// Done-when case of the task (highest table id). Goal: checkpoint, CREATE
/// TABLE t, INSERT, abort; after reopen a new table u gets a new id and
/// holds no row, and t keeps its row.
#[test]
fn q56_new_table_after_a_crash_gets_a_new_id_and_no_rows() {
    let mut failures = Vec::new();
    for name in ENGINES {
        let dir = tempdir().unwrap();
        run_child(name, "checkpoint_then_create_and_fill", dir.path());
        with_engine(name, dir.path(), |execute| {
            failures.extend(check_row_present(name, execute).err());
            run(name, execute, "CREATE TABLE u (id INT PRIMARY KEY, v INT)");
            // The child's t is the first table of a fresh catalog.
            let u_id = text_of(name, execute, "@table_id u");
            if u_id == FIRST_USER_TABLE_ID.to_string() {
                failures.push(format!("{name}: u got the id of t ({u_id})"));
            }
            match rows_of(execute, "SELECT id, v FROM u") {
                Ok(rows) if rows.is_empty() => {}
                other => failures.push(format!("{name}: rows of new table u: {other:?}")),
            }
        });
    }
    assert_all_ok(failures);
}

/// Review round 1, finding 5. Goal: a DROP TABLE that returned stays dropped
/// after a crash, and a table created after reopen gets a new id (not the
/// dropped table's) and none of its rows.
#[test]
fn q56_dropped_table_stays_dropped_and_its_id_is_not_reused() {
    let mut failures = Vec::new();
    for name in ENGINES {
        let dir = tempdir().unwrap();
        run_child(name, "drop_after_checkpoint", dir.path());
        with_engine(name, dir.path(), |execute| {
            if execute("SELECT id FROM t").is_ok() {
                failures.push(format!("{name}: dropped table t exists after reopen"));
            }
            run(name, execute, "CREATE TABLE u (id INT PRIMARY KEY, v INT)");
            let u_id = text_of(name, execute, "@table_id u");
            if u_id == FIRST_USER_TABLE_ID.to_string() {
                failures.push(format!("{name}: u reuses the id of dropped t ({u_id})"));
            }
            match rows_of(execute, "SELECT id, v FROM u") {
                Ok(rows) if rows.is_empty() => {}
                other => failures.push(format!("{name}: rows of new table u: {other:?}")),
            }
        });
    }
    assert_all_ok(failures);
}

/// Review round 1, findings 4 and 8. Goal: CREATE INDEX metadata and ANALYZE
/// statistics are there after a process abort. Nothing flushes the catalog
/// engine on this path, so only the log can keep them.
#[test]
fn q56_index_metadata_and_statistics_survive_a_process_abort() {
    let mut failures = Vec::new();
    for name in ENGINES {
        let dir = tempdir().unwrap();
        run_child(name, "index_and_analyze", dir.path());
        with_engine(name, dir.path(), |execute| {
            match execute("@index_count t") {
                Ok(QueryResult::Explain(count)) if count == "1" => {}
                other => failures.push(format!("{name}: index count after reopen: {other:?}")),
            }
            match execute("@stats t") {
                Ok(QueryResult::Explain(stats)) if stats == "rows=Some(1) v_ndv=Some(1)" => {}
                other => failures.push(format!("{name}: statistics after reopen: {other:?}")),
            }
        });
    }
    assert_all_ok(failures);
}

/// Goal: CREATE VIEW and DROP VIEW that returned survive a process abort.
#[test]
fn q56_views_survive_a_process_abort() {
    let mut failures = Vec::new();
    for name in ENGINES {
        let dir = tempdir().unwrap();
        run_child(name, "views", dir.path());
        with_engine(name, dir.path(), |execute| {
            if let Err(e) = execute("SELECT id FROM v1") {
                failures.push(format!("{name}: view v1 lost: {e}"));
            }
            if execute("SELECT v FROM v2").is_ok() {
                failures.push(format!("{name}: dropped view v2 is back"));
            }
        });
    }
    assert_all_ok(failures);
}

/// Q-64 interaction. Goal: a CREATE TABLE issued while another session has an
/// uncommitted row does not make that row committed. After an abort and
/// reopen the new table exists and the uncommitted row is absent.
#[test]
fn q56_create_table_beside_an_open_transaction_keeps_the_row_uncommitted() {
    let mut failures = Vec::new();
    for name in ENGINES {
        let dir = tempdir().unwrap();
        run_child(name, "open_transaction", dir.path());
        with_engine(name, dir.path(), |execute| {
            if let Err(e) = execute("SELECT id FROM u") {
                failures.push(format!("{name}: table u missing after reopen: {e}"));
            }
            match rows_of(execute, "SELECT id FROM t ORDER BY id") {
                Ok(rows) if rows == vec![vec![Value::Int32(1)]] => {}
                other => failures.push(format!("{name}: rows of t after reopen: {other:?}")),
            }
        });
    }
    assert_all_ok(failures);
}

/// Review round 1, finding 1. Goal: a CREATE TABLE whose catalog row the
/// engine refuses (a schema larger than a B+Tree leaf) fails without
/// logging that row, so the database opens again. LSM has no such limit
/// and keeps the table.
#[test]
fn q56_refused_catalog_row_leaves_the_database_openable() {
    let columns: Vec<String> = (0..80)
        .map(|i| format!("c{i:02}_{}", "x".repeat(58)))
        .collect();
    let sql = format!(
        "CREATE TABLE w (id INT PRIMARY KEY, {})",
        columns
            .iter()
            .map(|c| format!("{c} INT"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let mut failures = Vec::new();
    for name in ENGINES {
        let dir = tempdir().unwrap();
        let created = with_engine(name, dir.path(), |execute| execute(&sql));
        match (name, &created) {
            ("btree", Err(e)) if e.contains("too large") => {}
            ("lsm", Ok(_)) => {}
            _ => failures.push(format!("{name}: wide CREATE TABLE: {created:?}")),
        }
        let reopened = std::panic::catch_unwind(|| {
            with_engine(name, dir.path(), |execute| {
                execute("SELECT id FROM w").is_ok()
            })
        });
        match reopened {
            Ok(found) if found == created.is_ok() => {}
            other => failures.push(format!("{name}: reopen: {other:?}")),
        }
    }
    assert_all_ok(failures);
}

/// Review round 1, finding 3. Goal: a crash during the backfill of an index
/// leaves no index definition, so the planner cannot pick an empty index:
/// the lookup by `v` still finds the row.
#[test]
fn q56_crash_during_index_fill_leaves_no_index_definition() {
    let mut failures = Vec::new();
    for name in ENGINES {
        let dir = tempdir().unwrap();
        run_child(name, "index_fill_dies", dir.path());
        with_engine(name, dir.path(), |execute| {
            let count = text_of(name, execute, "@index_count t");
            if count != "0" {
                failures.push(format!("{name}: {count} index definitions after reopen"));
            }
            match rows_of(execute, "SELECT id FROM t WHERE v = 10") {
                Ok(rows) if rows == vec![vec![Value::Int32(1)]] => {}
                other => failures.push(format!("{name}: lookup by v after reopen: {other:?}")),
            }
        });
    }
    assert_all_ok(failures);
}

/// Review round 1, finding 2. Goal: a checkpoint that runs while a catalog
/// statement is between its log records cannot split it or skip it.
///
/// Method: one thread runs 20 CREATE TABLE statements while another runs
/// checkpoints in a loop; then every handle is dropped with no further
/// checkpoint. After reopen all 20 tables are there and every one has a
/// `__sys_columns` row per column. A checkpoint between a statement's
/// commit and its engine writes would lose the table; one between two of
/// its records would keep a part of it. Not deterministic: it catches the
/// race when the commit's log sync (milliseconds) overlaps a checkpoint.
#[test]
fn q56_catalog_statements_beside_concurrent_checkpoints_survive_a_reopen() {
    const TABLES: usize = 20;
    fn body<E: StorageEngine + 'static>(dir: &Path, engine: E) {
        let database = Arc::new(Database::open(dir, engine).unwrap());
        let catalog = open_catalog(&database, dir);
        let mut session = Session::new(database.clone(), catalog);
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    database.checkpoint().unwrap();
                }
            });
            for i in 0..TABLES {
                session
                    .execute(&format!(
                        "CREATE TABLE t{i} (id INT PRIMARY KEY, a INT, b INT)"
                    ))
                    .unwrap();
            }
            done.store(true, std::sync::atomic::Ordering::Relaxed);
        });
    }
    let mut failures = Vec::new();
    for name in ENGINES {
        let dir = tempdir().unwrap();
        match name {
            "btree" => body(dir.path(), open_btree(dir.path())),
            _ => body(dir.path(), open_lsm(dir.path())),
        }
        with_engine(name, dir.path(), |execute| {
            let rows = text_of(name, execute, "@catalog_rows");
            for i in 0..TABLES {
                if let Err(e) = execute(&format!("SELECT id, a, b FROM t{i}")) {
                    failures.push(format!("{name}: t{i} after reopen: {e}"));
                    continue;
                }
                let id = text_of(name, execute, &format!("@table_id t{i}"));
                let columns = rows
                    .lines()
                    .filter(|l| l.starts_with(&format!("__sys_columns: [Int64({id}), ")))
                    .count();
                if columns != 3 {
                    failures.push(format!("{name}: t{i} has {columns} column rows"));
                }
            }
        });
    }
    assert_all_ok(failures);
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// The one log segment in `wal_dir`, and the byte offsets just after each of
/// its records from the last checkpoint record on.
fn cuts_after_checkpoint(wal_dir: &Path) -> (PathBuf, Vec<usize>) {
    let segments: Vec<PathBuf> = std::fs::read_dir(wal_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "wal"))
        .collect();
    assert_eq!(segments.len(), 1, "one log segment: {segments:?}");
    let bytes = std::fs::read(&segments[0]).unwrap();
    let (mut ends, mut offset, mut checkpoint_end) = (Vec::new(), 0, None);
    while offset < bytes.len() {
        let (record, length) = LogRecord::decode(&bytes[offset..]).unwrap();
        offset += length;
        ends.push(offset);
        if matches!(record.payload, LogPayload::Checkpoint { .. }) {
            checkpoint_end = Some(offset);
        }
    }
    assert_eq!(offset, bytes.len(), "the segment ends on a record boundary");
    let checkpoint_end = checkpoint_end.expect("the scenario checkpoints");
    let mut cuts = Vec::new();
    for end in ends.into_iter().filter(|end| *end >= checkpoint_end) {
        if end > checkpoint_end {
            cuts.push(end - 1);
        }
        cuts.push(end);
    }
    (segments[0].clone(), cuts)
}

/// Crash sweep (review round 1, findings 4 and 7). Run `chosen` in a child;
/// for each cut of its log after the checkpoint, reopen a copy and read every
/// catalog row. Returns the failures: the rows must take exactly two values,
/// the first at the checkpoint and the second at the full log, and change
/// once. A third value is a partial statement.
fn sweep(name: &str, chosen: &str) -> Vec<String> {
    let dir = tempdir().unwrap();
    run_child(name, chosen, dir.path());
    let (segment, cuts) = cuts_after_checkpoint(&dir.path().join("wal"));
    let mut states: Vec<(usize, String)> = Vec::new();
    for cut in &cuts {
        let copy = tempdir().unwrap();
        copy_dir(dir.path(), copy.path());
        let copied = copy.path().join("wal").join(segment.file_name().unwrap());
        std::fs::OpenOptions::new()
            .write(true)
            .open(&copied)
            .unwrap()
            .set_len(*cut as u64)
            .unwrap();
        let rows = with_engine(name, copy.path(), |execute| {
            text_of(name, execute, "@catalog_rows")
        });
        if states.last().map(|(_, last)| last) != Some(&rows) {
            states.push((*cut, rows));
        }
    }
    let changes: Vec<usize> = states.iter().map(|(cut, _)| *cut).collect();
    if states.len() == 2 {
        Vec::new()
    } else {
        vec![format!(
            "{name} {chosen}: catalog rows changed at cuts {changes:?} of {:?}, want two states:\n{}",
            cuts,
            states
                .iter()
                .map(|(cut, rows)| format!("-- at {cut}:\n{rows}"))
                .collect::<String>()
        )]
    }
}

/// Goal: CREATE TABLE of three columns is all or nothing at every cut of the
/// log, counting its `__sys_columns` rows (finding 7), and the full log
/// holds the table.
#[test]
fn q56_create_table_is_all_or_nothing_at_every_log_cut() {
    let mut failures = Vec::new();
    for name in ENGINES {
        failures.extend(sweep(name, "sweep_create"));
    }
    assert_all_ok(failures);
}

/// Goal: DROP TABLE (its table, column, and index definition rows) is all or
/// nothing at every cut of the log.
#[test]
fn q56_drop_table_is_all_or_nothing_at_every_log_cut() {
    let mut failures = Vec::new();
    for name in ENGINES {
        failures.extend(sweep(name, "sweep_drop"));
    }
    assert_all_ok(failures);
}

/// Review round 1, finding 4. Goal: ANALYZE writes the row count and every
/// column's statistics as one unit: no cut shows the new count with old
/// column statistics.
#[test]
fn q56_analyze_is_all_or_nothing_at_every_log_cut() {
    let mut failures = Vec::new();
    for name in ENGINES {
        failures.extend(sweep(name, "sweep_analyze"));
    }
    assert_all_ok(failures);
}

/// Goal: DROP VIEW of two views is all or nothing at every cut of the log.
#[test]
fn q56_drop_views_is_all_or_nothing_at_every_log_cut() {
    let mut failures = Vec::new();
    for name in ENGINES {
        failures.extend(sweep(name, "sweep_views"));
    }
    assert_all_ok(failures);
}

/// Timing probe, no assertion: 20 `CREATE TABLE` statements per engine on a
/// file-backed Durable database, and on the scratch presets (which keep the
/// unlogged catalog). Prints the median ms per statement. Run with
/// `--ignored --nocapture q56_timing_probe`.
#[test]
#[ignore = "timing probe; prints the median ms per CREATE TABLE"]
fn q56_timing_probe() {
    fn median_ms(mut execute: impl FnMut(&str)) -> f64 {
        let mut times: Vec<f64> = (0..20)
            .map(|i| {
                let start = std::time::Instant::now();
                execute(&format!("CREATE TABLE t{i} (id INT PRIMARY KEY, v INT)"));
                start.elapsed().as_secs_f64() * 1000.0
            })
            .collect();
        times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        (times[9] + times[10]) / 2.0
    }
    for name in ENGINES {
        let dir = tempdir().unwrap();
        let ms = with_engine(name, dir.path(), |execute| {
            median_ms(|sql| run(name, execute, sql))
        });
        println!("Q56_TIMING file-backed {name} median_ms={ms:.3}");
    }
    for preset in ["default", "lsm-rows"] {
        let preset = interchangedb::preset::Preset::by_name(preset).unwrap();
        let db = interchangedb::preset::open_scratch(preset, interchangedb::wal::SyncMode::Durable)
            .unwrap();
        let mut session = db.session();
        let ms = median_ms(|sql| {
            session.execute(sql).unwrap();
        });
        println!("Q56_TIMING scratch {} median_ms={ms:.3}", preset.name);
    }
}
