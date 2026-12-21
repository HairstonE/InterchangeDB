//! Q-125: a file-backed B+Tree keeps its header across a reopen.
//! Verification path 5 (crash recovery).
//!
//! The bug: a kill before the first checkpoint left a data file whose pages
//! were allocated (written as zeros) but never flushed, so page 0, the
//! header, was zero. The reopen saw pages, found page 0 empty, and built a
//! new tree with its header on a new page. The next checkpoint flushed that
//! page and truncated the log; the reopen after a second kill read page 0
//! again, found it still empty, and built an empty tree. A committed value
//! was lost.
//!
//! How: put one key, kill (a copy of the data directory without its `LOCK`
//! file, taken while the database is open), reopen the copy, checkpoint,
//! kill again, reopen again, and read the key. The test runs on each file
//! disk manager: the plain file, and the page journal of Q-74.

use std::path::Path;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::database::Database;
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::storage::{DiskManager, FileDiskManager, JournaledDiskManager};
use interchangedb::wal::SyncMode;

/// Enough frames that no page is evicted: only a flush writes the data file.
const POOL_FRAMES: usize = 64;

fn open<D: DiskManager + 'static>(dir: &Path, open_disk: fn(&Path) -> D) -> Database<BTreeEngine> {
    let disk = open_disk(&dir.join("btree.db"));
    let engine = BTreeEngine::new(BufferPoolManager::new(POOL_FRAMES, disk)).unwrap();
    Database::open_with_sync_mode(dir, engine, SyncMode::NoSync).unwrap()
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

fn put_survives_reopen_checkpoint_reopen<D: DiskManager + 'static>(
    disk: &str,
    open_disk: fn(&Path) -> D,
) {
    let live = tempfile::tempdir().unwrap();
    let db = open(live.path(), open_disk);
    db.put(b"a", b"v1").unwrap();
    let first_image = kill(live.path());
    drop(db);

    let reopened = open(first_image.path(), open_disk);
    assert_eq!(
        reopened.get(b"a").unwrap().as_deref(),
        Some(&b"v1"[..]),
        "{disk}: after the first reopen"
    );
    reopened.checkpoint().unwrap();
    let second_image = kill(first_image.path());
    drop(reopened);

    let again = open(second_image.path(), open_disk);
    assert_eq!(
        again.get(b"a").unwrap().as_deref(),
        Some(&b"v1"[..]),
        "{disk}: a committed put is lost after reopen, checkpoint, reopen"
    );
}

#[test]
fn q125_btree_put_survives_reopen_checkpoint_reopen() {
    put_survives_reopen_checkpoint_reopen("file", |path| {
        FileDiskManager::open_or_create(path).unwrap()
    });
    put_survives_reopen_checkpoint_reopen("journaled", |path| {
        JournaledDiskManager::open_or_create(path).unwrap()
    });
}
