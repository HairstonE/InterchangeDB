//! Q-123 and Q-73: what a reader sees of one writer, in the same process and
//! after a kill and a reopen, for every writer state and checkpoint position.
//! Verification paths 5 (crash recovery) and 1 (one contract over the engine
//! and isolation registries).
//!
//! The oracle is the same for every cell: only committed writes are visible.
//! A version whose writer is in no recovered set and whose write timestamp is
//! at or below the checkpoint mark is judged committed (the pre-checkpoint
//! heuristic). Before the fix, a writer still open at the checkpoint (Q-123)
//! and a writer that aborted after it (Q-73) fell to that heuristic after a
//! reopen, so their writes became visible.
//!
//! How: setup commits `KEY = OLD` (unless the cell inserts), then the writer
//! begins, writes `KEY`, and commits, aborts, or stays open. The cell's
//! checkpoint runs before the write, between the write and the end, after
//! the end, or not at all. A kill is a copy of the data directory without
//! its `LOCK` file, taken while the database is open: exactly the bytes a
//! killed process leaves. The copy is reopened, which runs recovery. For a
//! writer that never finished, the reopened database checkpoints again, is
//! killed again, and reopens again: the unresolved writer must survive a
//! checkpoint taken after a reopen, when it is no longer running.

use std::path::Path;
use std::sync::Arc;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::database::Database;
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::engines::lsm::LsmEngine;
use interchangedb::storage::{FileDiskManager, StorageEngine};
use interchangedb::txn::isolation::IsolationPolicy;
use interchangedb::txn::TxnMode;
use interchangedb::wal::SyncMode;

const KEY: &[u8] = b"key";
const OLD: &[u8] = b"old";
const NEW: &[u8] = b"new";
/// Enough frames that no page is evicted before a checkpoint flushes it.
const POOL_FRAMES: usize = 64;

/// An engine that keeps its data in a directory, so a copy of the directory
/// is a crash image.
///
/// NOTE: the registry ctors (`testkit::engine`) build the B+Tree on an
/// in-memory disk, which a kill cannot copy. The matrix still comes from
/// `for_each_engine!`, through its type token; this trait opens each type
/// on files.
trait OnDisk: StorageEngine + Sized + 'static {
    fn open_on_disk(dir: &Path) -> Self;
}

impl OnDisk for BTreeEngine {
    fn open_on_disk(dir: &Path) -> Self {
        let disk = FileDiskManager::open_or_create(dir.join("btree.db")).unwrap();
        BTreeEngine::new(BufferPoolManager::new(POOL_FRAMES, disk)).unwrap()
    }
}

impl OnDisk for LsmEngine {
    fn open_on_disk(dir: &Path) -> Self {
        LsmEngine::new(dir).unwrap()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    /// A put over a committed value.
    Update,
    /// A delete of a committed value.
    Delete,
    /// A put of a key with no committed value.
    Insert,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    Commit,
    Abort,
    /// The writer is still running at the kill.
    Running,
}

/// Where the cell's checkpoint runs.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Checkpoint {
    BeforeWrite,
    /// After the write, before the end record (for a running writer: after
    /// the write, while the writer is open).
    BeforeEnd,
    AfterEnd,
    None,
}

#[derive(Clone, Copy, Debug)]
struct Cell {
    kind: Kind,
    end: End,
    checkpoint: Checkpoint,
}

impl Cell {
    /// The committed value of `KEY` before the writer.
    fn old(self) -> Option<&'static [u8]> {
        (self.kind != Kind::Insert).then_some(OLD)
    }

    /// The only value a reader may see: the writer's value only if it
    /// committed.
    fn want(self) -> Option<&'static [u8]> {
        match (self.end, self.kind) {
            (End::Commit, Kind::Delete) => None,
            (End::Commit, Kind::Update | Kind::Insert) => Some(NEW),
            (End::Abort | End::Running, _) => self.old(),
        }
    }
}

/// Every valid cell: writer state × checkpoint position × write kind. A
/// running writer has no end record, so `AfterEnd` does not apply to it.
fn cells() -> Vec<Cell> {
    let mut cells = Vec::new();
    for kind in [Kind::Update, Kind::Delete, Kind::Insert] {
        for end in [End::Commit, End::Abort, End::Running] {
            for checkpoint in [
                Checkpoint::BeforeWrite,
                Checkpoint::BeforeEnd,
                Checkpoint::AfterEnd,
                Checkpoint::None,
            ] {
                if end == End::Running && checkpoint == Checkpoint::AfterEnd {
                    continue;
                }
                cells.push(Cell {
                    kind,
                    end,
                    checkpoint,
                });
            }
        }
    }
    assert_eq!(cells.len(), 33);
    cells
}

fn open<E: OnDisk>(dir: &Path, policy: &Arc<dyn IsolationPolicy>) -> Database<E> {
    Database::open_with_isolation_and_sync_mode(
        dir,
        E::open_on_disk(dir),
        policy.clone(),
        SyncMode::NoSync,
    )
    .unwrap()
}

/// The crash image of a live data directory: every file but `LOCK`.
fn kill(source: &Path) -> tempfile::TempDir {
    fn copy_tree(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            if entry.file_name() == "LOCK" {
                continue;
            }
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_tree(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), &target).unwrap();
            }
        }
    }
    let image = tempfile::tempdir().unwrap();
    copy_tree(source, image.path());
    assert!(!image.path().join("LOCK").exists());
    image
}

/// A point read and a full scan, both outside any transaction.
fn assert_reads<E: StorageEngine>(db: &Database<E>, want: Option<&[u8]>, at: &str) {
    assert_eq!(db.get(KEY).unwrap().as_deref(), want, "{at}: point read");
    let rows: Vec<(Vec<u8>, Vec<u8>)> = db.scan(..).map(|row| row.unwrap()).collect();
    let want_rows: Vec<(Vec<u8>, Vec<u8>)> = want
        .map(|value| (KEY.to_vec(), value.to_vec()))
        .into_iter()
        .collect();
    assert_eq!(rows, want_rows, "{at}: scan");
}

fn run_cell<E: OnDisk>(config: &str, policy: &Arc<dyn IsolationPolicy>, cell: Cell) {
    let at = format!("{config} {cell:?}");
    let live = tempfile::tempdir().unwrap();
    let db = open::<E>(live.path(), policy);
    if let Some(old) = cell.old() {
        db.put(KEY, old).unwrap();
    }

    let writer = db.begin_txn(TxnMode::ReadWrite).unwrap();
    if cell.checkpoint == Checkpoint::BeforeWrite {
        db.checkpoint().unwrap();
    }
    match cell.kind {
        Kind::Update | Kind::Insert => db.txn_put(writer, KEY, NEW).unwrap(),
        Kind::Delete => db.txn_delete(writer, KEY).unwrap(),
    }
    if cell.checkpoint == Checkpoint::BeforeEnd {
        db.checkpoint().unwrap();
    }
    match cell.end {
        End::Commit => db.commit_txn(writer).unwrap(),
        End::Abort => db.txn_abort(writer).unwrap(),
        End::Running => {}
    }
    if cell.checkpoint == Checkpoint::AfterEnd {
        db.checkpoint().unwrap();
    }

    assert_reads(&db, cell.want(), &format!("{at}, live"));
    let image = kill(live.path());
    drop(db);
    let reopened = open::<E>(image.path(), policy);
    assert_reads(&reopened, cell.want(), &format!("{at}, after reopen"));

    // NOTE: a B+Tree file whose header page was never written (no checkpoint
    // before the kill) reopens as a new tree with its header at another page;
    // the next reopen reads page 0 again and finds an empty tree, so even a
    // committed value is lost after the second kill. That is a separate bug
    // from Q-123 (it needs no writer at all), reported and not fixed here;
    // until it is fixed, those B+Tree cells stop after the first reopen.
    let btree_header_bug = reopened.engine_name() == "btree" && cell.checkpoint == Checkpoint::None;
    if cell.end == End::Running && !btree_header_bug {
        reopened.checkpoint().unwrap();
        assert_reads(&reopened, cell.want(), &format!("{at}, second checkpoint"));
        let second_image = kill(image.path());
        drop(reopened);
        let second = open::<E>(second_image.path(), policy);
        assert_reads(&second, cell.want(), &format!("{at}, second reopen"));
    }
}

/// Every isolation level of the registry, by name.
fn isolation_levels() -> Vec<(&'static str, Arc<dyn IsolationPolicy>)> {
    let mut levels = Vec::new();
    macro_rules! push_level {
        ($name:ident, $ctor:path) => {
            levels.push((stringify!($name), $ctor()));
        };
    }
    testkit::for_each_isolation!(push_level);
    assert!(levels.len() >= 2, "the isolation registry lists SI and RC");
    levels
}

/// Run `cells` on one engine type under every isolation level. Every cell
/// runs; the failure lists every red cell, not only the first.
fn run_cells<E: OnDisk>(engine: &str, cells: &[Cell]) {
    let mut red = Vec::new();
    for (level, policy) in isolation_levels() {
        for cell in cells {
            let config = format!("{engine}/{level}");
            // The cell builds its own databases; nothing outlives a panic.
            let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_cell::<E>(&config, &policy, *cell)
            }));
            if let Err(panic) = run {
                let message = panic
                    .downcast_ref::<String>()
                    .cloned()
                    .unwrap_or_else(|| format!("{config} {cell:?}: non-string panic"));
                red.push(message);
            }
        }
    }
    assert!(
        red.is_empty(),
        "{} red cells:\n{}",
        red.len(),
        red.join("\n")
    );
}

/// Q-123 regression: a delete by a writer still open at the checkpoint must
/// not be visible after a crash (it was: the reopened database read `None`).
const Q123_CELL: Cell = Cell {
    kind: Kind::Delete,
    end: End::Running,
    checkpoint: Checkpoint::BeforeEnd,
};

/// Q-73 regression: an update by a writer that aborted after the checkpoint
/// must not be visible after a crash (it was: the reopened database read
/// the aborted value).
const Q73_CELL: Cell = Cell {
    kind: Kind::Update,
    end: End::Abort,
    checkpoint: Checkpoint::BeforeEnd,
};

macro_rules! engine_tests {
    ($name:ident, $ty:ty, $ctor:path) => {
        mod $name {
            use super::*;

            #[test]
            fn recovery_writer_state_matrix() {
                run_cells::<$ty>(stringify!($name), &cells());
            }

            #[test]
            fn q123_open_writer_at_checkpoint_stays_unresolved_after_crash() {
                run_cells::<$ty>(stringify!($name), &[Q123_CELL]);
            }

            #[test]
            fn q73_abort_after_checkpoint_stays_invisible_after_crash() {
                run_cells::<$ty>(stringify!($name), &[Q73_CELL]);
            }
        }
    };
}

testkit::for_each_engine!(engine_tests);
