//! Q-118: a read that takes the oracle peek as its `read_ts` must not see a
//! later commit. The peek is the next timestamp the oracle will issue, and
//! visibility is `commit_ts <= read_ts` (`crates/idb-txn/src/txn/mvcc.rs`
//! `is_visible`), so a commit that draws exactly the peek has
//! `commit_ts == read_ts`. The read is still safe because a scan clones the
//! committed set when it opens; a transaction that commits later is not in
//! that clone, so its versions are invisible.
//!
//! Covered here (path 4, a named regression; runs on every engine of
//! `testkit::for_each_engine!` and every level of `for_each_isolation!`):
//! the writer writes two later keys of the range first, the scan opens (its
//! `read_ts` is the peek), takes one row, the writer commits (its commit
//! draws the peek value), and the scan drains. It must return the old rows.
//! Two readers are checked: an auto-commit read, and a read committed or
//! snapshot isolation transaction. The keys have two lengths, so the scan
//! opens a second engine scan after the commit.
//!
//! Not covered: a commit that lands between the `read_ts` peek and the clone
//! of the committed set. Both happen inside one scan open, so only a thread
//! schedule can reach it (shuttle). It would add the whole commit, never part
//! of it.

use std::sync::Arc;

use tempfile::TempDir;

use interchangedb::database::Database;
use interchangedb::storage::StorageEngine;
use interchangedb::txn::isolation::IsolationPolicy;
use interchangedb::txn::{TxnId, TxnMode};
use interchangedb::wal::SyncMode;
use testkit::handles::Built;

type Rows = Vec<(Vec<u8>, Vec<u8>)>;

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

fn peek_scenario<E: StorageEngine>(
    config: &str,
    built: Built<E>,
    policy: Arc<dyn IsolationPolicy>,
    auto_commit_reader: bool,
) {
    let (engine, _engine_dir) = built.into_parts();
    let wal_dir: TempDir = tempfile::tempdir().unwrap();
    let db = Database::open_with_isolation_and_sync_mode(
        wal_dir.path(),
        engine,
        policy,
        SyncMode::NoSync,
    )
    .unwrap();
    let keys: [&[u8]; 4] = [b"a0", b"a1", b"bb0", b"bb1"];
    for key in keys {
        db.put(key, b"old").unwrap();
    }

    // The writer has written before the scan opens, so its commit is the next
    // oracle draw after the scan's peek.
    let writer = db.begin_txn(TxnMode::ReadWrite).unwrap();
    db.txn_put(writer, b"a1", b"new").unwrap();
    db.txn_put(writer, b"bb1", b"new").unwrap();

    let reader = if auto_commit_reader {
        TxnId::AUTO_COMMIT
    } else {
        db.begin_txn(TxnMode::ReadOnly).unwrap()
    };
    let handle = db.txn_engine_handle(reader).unwrap();
    let mut scan = handle.scan(..);
    let first = scan.next().expect("a first row").unwrap();
    assert_eq!(first, (b"a0".to_vec(), b"old".to_vec()), "{config}");

    db.commit_txn(writer).unwrap();

    let rest: Rows = scan.map(|row| row.unwrap()).collect();
    let expected: Rows = keys[1..]
        .iter()
        .map(|key| (key.to_vec(), b"old".to_vec()))
        .collect();
    assert_eq!(
        rest, expected,
        "{config} (auto_commit_reader={auto_commit_reader}): the scan saw a later commit"
    );
    drop(handle);
    if !auto_commit_reader {
        db.commit_txn(reader).unwrap();
    }
    // Positive space: the commit did land, a new read sees it.
    assert_eq!(
        db.get(b"a1").unwrap().as_deref(),
        Some(&b"new"[..]),
        "{config}"
    );
}

macro_rules! engine_tests {
    ($engine:ident, $ty:ty, $ctor:path) => {
        mod $engine {
            use super::*;

            #[test]
            fn read_at_oracle_peek_ignores_later_commit() {
                for (level, policy) in isolation_levels() {
                    for auto_commit_reader in [true, false] {
                        let config = format!("{}/{level}", stringify!($engine));
                        peek_scenario(&config, $ctor(), policy.clone(), auto_commit_reader);
                    }
                }
            }
        }
    };
}

testkit::for_each_engine!(engine_tests);
