//! Q-43 probe: secondary-index writes have no lock coverage.
//!
//! `Table::put_index_entries` / `delete_index_entries` write/delete index
//! entries via `ix.engine.put`/`delete` with no `lock_for_write` at all —
//! unlike PK writes, which (post-Q-42) lock the exact row storage key.
//! ISSUES.md's Q-43 row flags three dangerous shapes to probe:
//!
//! (a) two txns inserting DIFFERENT rows with the SAME non-unique index
//!     value — do their entries collide, losing one?
//! (b) racing update-then-update of the SAME row's indexed column — lost
//!     index update, or a stale entry left pointing at the old value?
//! (c) a UNIQUE index's check-then-insert race: two txns inserting
//!     DIFFERENT rows with the SAME unique value.
//!
//! Finding (see the fix in `table/mod.rs`): an index entry's storage key is
//! `(indexed cols ++ pk cols)` — unique per row by construction
//! (`Table::build_index_key`). Two writers can only ever target the SAME
//! entry key if they're writing the SAME row, and every write path already
//! takes that row's PK lock (`row_lock_key`, Q-42) before touching any
//! index entry. So (a) and (b) are NOT exploitable — this file's first two
//! tests are expected to pass both before and after the fix; they stand as
//! permanent regression guards on that invariant (the PK-suffix disambig
//! + existing row lock), not evidence of a bug.
//!
//! (c) is different: two DIFFERENT rows (different PKs, so different row
//! locks) can both pass `check_unique_indexes`'s scan before either writes
//! its entry — a genuine TOCTOU that duplicates a value a UNIQUE index must
//! reject. `q43_unique_insert_race_no_duplicate_value` reproduces this
//! PRE-FIX (document the observed duplicate count below) and must read
//! clean post-fix.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use tempfile::{tempdir, TempDir};

use interchangedb::buffer::BufferPoolManager;
use interchangedb::catalog::{Catalog, ColumnDef, IndexBackend, IndexDef, Schema, TableId};
use interchangedb::common::{Error, Result};
use interchangedb::database::Database;
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::session::{QueryResult, Session};
use interchangedb::storage::MemoryDiskManager;
use interchangedb::types::{ColumnType, Value};
use interchangedb::wal::SyncMode;

struct Env {
    database: Arc<Database<BTreeEngine>>,
    catalog: Arc<Catalog<BTreeEngine>>,
    _dir: TempDir,
}

/// WAL-mode database + persistent catalog (so `CREATE INDEX`'s backing
/// engine is real, not a no-op) with one table `t(id INT PK, val
/// VARCHAR(20))`. `unique` picks whether `val`'s index enforces uniqueness
/// — the two race shapes under test need different enforcement.
fn setup(unique: bool) -> Env {
    let dir = tempdir().unwrap();
    let dm = MemoryDiskManager::new();
    let engine = BTreeEngine::new(BufferPoolManager::new(512, dm)).unwrap();
    let database =
        Arc::new(Database::open_with_sync_mode(dir.path(), engine, SyncMode::NoSync).unwrap());
    let catalog = Arc::new(
        Catalog::open_persistent(
            database.engine_arc().clone(),
            dir.path().join("indexes"),
            interchangedb::default_index_opener(),
        )
        .unwrap(),
    );

    let table_id = catalog
        .create_table(
            "t".into(),
            Schema {
                name: "t".into(),
                table_id: TableId(0),
                columns: vec![
                    ColumnDef {
                        name: "id".into(),
                        ty: ColumnType::Int32,
                        nullable: false,
                        default: None,
                    },
                    ColumnDef {
                        name: "val".into(),
                        ty: ColumnType::Varchar(20),
                        nullable: false,
                        default: None,
                    },
                ],
                primary_key: vec![0],
            },
        )
        .unwrap();
    catalog
        .create_index(IndexDef {
            name: "t_by_val".into(),
            table_id,
            columns: vec![1],
            unique,
            backend: IndexBackend::BTree,
        })
        .unwrap();

    Env {
        database,
        catalog,
        _dir: dir,
    }
}

fn session(env: &Env) -> Session<BTreeEngine> {
    Session::new(env.database.clone(), env.catalog.clone())
}

fn rows(r: QueryResult) -> Vec<Vec<Value>> {
    match r {
        QueryResult::Rows { rows, .. } => rows,
        other => panic!("expected Rows, got {:?}", other),
    }
}

/// Run `sql` to completion, retrying only on contention noise (deadlock /
/// lock timeout / SI first-committer-wins) — never on the errors under
/// test (`UniqueViolation`). `WriteConflict` is expected and orthogonal to
/// Q-43 here: scenario (b) deliberately races several writers on the SAME
/// row, and under Snapshot Isolation the loser of that race aborts via
/// first-committer-wins regardless of any index-locking fix — each retry
/// gets a fresh auto-commit txn (fresh begin_ts) so it eventually lands.
/// Bounded per the "put a limit on everything" rule; this box also runs
/// another unit's concurrent load, so timeouts/deadlocks are expected noise.
fn execute_retrying(s: &mut Session<BTreeEngine>, sql: &str) -> Result<QueryResult> {
    const MAX_RETRIES: u32 = 200;
    for _ in 0..MAX_RETRIES {
        match s.execute(sql) {
            Err(Error::Deadlock(_))
            | Err(Error::LockTimeout)
            | Err(Error::WriteConflict { .. }) => continue,
            other => return other,
        }
    }
    s.execute(sql)
}

/// Guard: the query under test must actually route through the index — a
/// plan regression to SeqScan+Filter would silently vacate these probes.
fn assert_uses_index_scan(s: &mut Session<BTreeEngine>, sql: &str) {
    let explained = match s.execute(&format!("EXPLAIN {}", sql)).unwrap() {
        QueryResult::Explain(text) => text,
        other => panic!("expected Explain, got {:?}", other),
    };
    assert!(
        explained.contains("IndexScan"),
        "test premise broken — plan must use IndexScan:\n{}",
        explained
    );
}

// ---------------------------------------------------------------------------
// (a) Non-unique index: concurrent inserts sharing one value must all be
//     findable afterward — no entry lost to a collision.
// ---------------------------------------------------------------------------

#[test]
fn q43_non_unique_concurrent_insert_no_lost_entries() {
    let env = setup(/* unique */ false);
    const THREADS: i32 = 6;
    const ITERS: i32 = 15;

    for iter in 0..ITERS {
        let val = format!("same_{iter}");
        let barrier = Arc::new(Barrier::new(THREADS as usize));
        let handles: Vec<_> = (0..THREADS)
            .map(|t| {
                let database = env.database.clone();
                let catalog = env.catalog.clone();
                let barrier = barrier.clone();
                let val = val.clone();
                let id = iter * 1000 + t;
                thread::spawn(move || {
                    let mut s = Session::new(database, catalog);
                    barrier.wait();
                    execute_retrying(&mut s, &format!("INSERT INTO t VALUES ({id}, '{val}')"))
                        .unwrap();
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        let mut checker = session(&env);
        let query = format!("SELECT id FROM t WHERE val = '{val}'");
        assert_uses_index_scan(&mut checker, &query);
        let mut got: Vec<i32> = rows(checker.execute(&query).unwrap())
            .into_iter()
            .map(|r| match r[0] {
                Value::Int32(n) => n,
                _ => panic!(),
            })
            .collect();
        got.sort_unstable();
        let expected: Vec<i32> = (0..THREADS).map(|t| iter * 1000 + t).collect();
        assert_eq!(
            got, expected,
            "iter {iter}: lost or duplicated index entry under concurrent insert"
        );
    }
}

// ---------------------------------------------------------------------------
// (b) Racing UPDATE of the same row's indexed column: the live value must
//     be reachable via the index, and no stale value must still point at
//     the row.
// ---------------------------------------------------------------------------

#[test]
fn q43_concurrent_update_same_row_index_stays_consistent() {
    let env = setup(/* unique */ false);
    const THREADS: i32 = 6;
    const ITERS: i32 = 15;
    const ROW_ID: i32 = 1;

    affected_insert(&env, ROW_ID, "v_init");

    for iter in 0..ITERS {
        let candidates: Vec<String> = (0..THREADS).map(|t| format!("v_{iter}_{t}")).collect();
        let barrier = Arc::new(Barrier::new(THREADS as usize));
        let handles: Vec<_> = candidates
            .iter()
            .cloned()
            .map(|new_val| {
                let database = env.database.clone();
                let catalog = env.catalog.clone();
                let barrier = barrier.clone();
                thread::spawn(move || {
                    let mut s = Session::new(database, catalog);
                    barrier.wait();
                    execute_retrying(
                        &mut s,
                        &format!("UPDATE t SET val = '{new_val}' WHERE id = {ROW_ID}"),
                    )
                    .unwrap();
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        let mut checker = session(&env);
        let current = rows(
            checker
                .execute(&format!("SELECT val FROM t WHERE id = {ROW_ID}"))
                .unwrap(),
        );
        let current_val = match &current[0][0] {
            Value::Varchar(s) => s.clone(),
            other => panic!("unexpected: {:?}", other),
        };
        assert!(
            candidates.contains(&current_val.to_string()),
            "iter {iter}: row's value {current_val:?} isn't one of this round's writes"
        );

        // The live value must resolve back to this row through the index.
        let live_query = format!("SELECT id FROM t WHERE val = '{current_val}'");
        assert_uses_index_scan(&mut checker, &live_query);
        let found = rows(checker.execute(&live_query).unwrap());
        assert_eq!(
            found,
            vec![vec![Value::Int32(ROW_ID)]],
            "iter {iter}: lost index update — live value {current_val:?} doesn't find the row"
        );

        // Every OTHER candidate this round must now be a dead end (the old
        // entry was deleted, not left dangling).
        for stale in candidates.iter().filter(|v| **v != current_val) {
            let stale_query = format!("SELECT id FROM t WHERE val = '{stale}'");
            let found = rows(checker.execute(&stale_query).unwrap());
            assert!(
                found.is_empty(),
                "iter {iter}: stale index entry for {stale:?} still points at a row"
            );
        }
    }
}

fn affected_insert(env: &Env, id: i32, val: &str) {
    let mut s = session(env);
    match s
        .execute(&format!("INSERT INTO t VALUES ({id}, '{val}')"))
        .unwrap()
    {
        QueryResult::Affected(1) => {}
        other => panic!("expected 1 row inserted, got {:?}", other),
    }
}

// ---------------------------------------------------------------------------
// (c) UNIQUE index: concurrent inserts of DIFFERENT rows racing the SAME
//     value — check-then-insert TOCTOU. Exactly one must win.
// ---------------------------------------------------------------------------

#[test]
fn q43_unique_insert_race_no_duplicate_value() {
    let env = setup(/* unique */ true);
    const THREADS: i32 = 6;
    const ITERS: i32 = 15;

    let total_ok = AtomicU64::new(0);
    let total_unique_violation = AtomicU64::new(0);

    for iter in 0..ITERS {
        let val = format!("race_{iter}");
        let barrier = Arc::new(Barrier::new(THREADS as usize));
        let handles: Vec<_> = (0..THREADS)
            .map(|t| {
                let database = env.database.clone();
                let catalog = env.catalog.clone();
                let barrier = barrier.clone();
                let val = val.clone();
                let id = iter * 1000 + t;
                thread::spawn(move || {
                    let mut s = Session::new(database, catalog);
                    barrier.wait();
                    let mut outcome = None;
                    for _ in 0..200u32 {
                        match s.execute(&format!("INSERT INTO t VALUES ({id}, '{val}')")) {
                            Err(Error::Deadlock(_))
                            | Err(Error::LockTimeout)
                            | Err(Error::WriteConflict { .. }) => continue,
                            other => {
                                outcome = Some(other);
                                break;
                            }
                        }
                    }
                    outcome.expect("retry budget exhausted")
                })
            })
            .collect();

        for h in handles {
            match h.join().unwrap() {
                Ok(QueryResult::Affected(1)) => {
                    total_ok.fetch_add(1, Ordering::Relaxed);
                }
                Err(Error::UniqueViolation { .. }) => {
                    total_unique_violation.fetch_add(1, Ordering::Relaxed);
                }
                other => panic!("iter {iter}: unexpected outcome: {:?}", other),
            }
        }

        // The uniqueness invariant: no matter how many threads raced, the
        // value shows up at most once in the live table.
        let mut checker = session(&env);
        let query = format!("SELECT id FROM t WHERE val = '{val}'");
        let found = rows(checker.execute(&query).unwrap());
        assert_eq!(
            found.len(),
            1,
            "iter {iter}: UNIQUE index let {} rows share value {val:?} (check-then-insert TOCTOU, Q-43c)",
            found.len()
        );
    }

    let ok = total_ok.load(Ordering::Relaxed);
    let violations = total_unique_violation.load(Ordering::Relaxed);
    assert_eq!(
        ok + violations,
        (THREADS * ITERS) as u64,
        "every attempt must resolve to exactly one of: inserted, or UniqueViolation"
    );
    assert_eq!(
        ok, ITERS as u64,
        "expected exactly one winner per iteration ({ITERS} iters), got {ok} total successes \
         ({violations} rejected) — a winner-less or multi-winner iteration means the race above \
         already caught the corruption, but this cross-check pins the exact shape"
    );
}
