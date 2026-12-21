//! DB-82, verification path 5 (crash recovery) for version cleanup
//! (`docs/plan-version-cleanup.md`, "Verification" item 5 and step 5).
//! Cleanup deletes are not logged (owner decision 3), so a crash keeps some
//! of them and loses the rest, and redo may put back versions that cleanup
//! had removed. The claim under test: whatever the crash keeps, recovery
//! never shows an older version behind a removed tombstone, and never loses
//! a committed write.
//!
//! ## Method
//!
//! A scripted workload runs once on a database whose engine records every
//! engine write (put or delete) and every flush, in order, in one event log.
//! The test adds a marker to the same log when a step appends a log record
//! (before the call: the record is appended before the engine writes of the
//! step), so the log holds the exact order of log records, engine writes and
//! flushes. A crash state is a pair:
//!
//! - the first `k` log records (every record boundary, from 0 to all), and
//! - an engine image: the first `j` engine writes, for every `j` from the
//!   flush of the last checkpoint among those `k` records up to the last
//!   engine write made before record `k + 1`.
//!
//! The image model is the one the engines give: the B+Tree page journal
//! holds the tree at its last flush, the LSM persists whole memtables in
//! order, and an image never holds a write whose log record is missing. All
//! the prefixes in between are taken, so a crash between the deletes of one
//! key is among the states.
//!
//! For each state, the engine image is rebuilt by replaying the `j` writes
//! into a fresh engine of the registry, the `k` records are written as the
//! log, and the database is opened (recovery runs). Every key must read what
//! the committed transactions among the `k` records wrote, in commit order
//! (the full-history oracle at the crash), and a full scan must return
//! exactly those rows. Then `gc` runs on the recovered database, and the
//! check repeats.
//!
//! The cases (design, path 5): a tombstone removed after a checkpoint (with
//! a re-insert after the removal), a tombstone that must stay because it is
//! above the checkpoint, a tombstone removed by the commit-time prune, the
//! tombstone of an aborted delete, and a tombstone held by a reader. Each
//! runs on every engine of the registry, at both isolation levels, with the
//! commit-time prune off and on.

use std::collections::BTreeMap;
use std::fs;
use std::ops::Bound;
use std::path::Path;
use std::sync::{Arc, Mutex};

use interchangedb::database::Database;
use interchangedb::storage::{ScanIterator, StorageEngine, StorageStatus};
use interchangedb::txn::isolation::IsolationPolicy;
use interchangedb::txn::{TxnId, TxnMode};
use interchangedb::wal::{LogPayload, LogRecord, SyncMode};
use interchangedb::Result;
use testkit::handles::Built;

/// One entry of the event log, in the order it happened.
#[derive(Clone, Debug)]
enum Event {
    Put(Vec<u8>, Vec<u8>),
    Delete(Vec<u8>),
    Flush,
    /// A log record; `checkpoint` marks a checkpoint record.
    Record {
        checkpoint: bool,
    },
}

type EventLog = Arc<Mutex<Vec<Event>>>;

/// An engine that appends each write and flush to the event log, then does
/// it on the engine it wraps.
struct Recording<E> {
    inner: E,
    events: EventLog,
}

impl<E: StorageEngine> StorageEngine for Recording<E> {
    fn name(&self) -> &'static str {
        self.inner.name()
    }

    fn check_entry_size(&self, key_len: usize, value_len: usize) -> Result<()> {
        self.inner.check_entry_size(key_len, value_len)
    }

    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.inner.get(key)
    }

    fn put(&self, key: &[u8], value: &[u8]) -> Result<()> {
        let event = Event::Put(key.to_vec(), value.to_vec());
        self.events.lock().unwrap().push(event);
        self.inner.put(key, value)
    }

    fn delete(&self, key: &[u8]) -> Result<()> {
        let event = Event::Delete(key.to_vec());
        self.events.lock().unwrap().push(event);
        self.inner.delete(key)
    }

    fn scan_range(&self, start: Bound<Vec<u8>>, end: Bound<Vec<u8>>) -> Box<dyn ScanIterator + '_> {
        self.inner.scan_range(start, end)
    }

    fn status(&self) -> StorageStatus {
        self.inner.status()
    }

    fn flush(&self) -> Result<()> {
        self.events.lock().unwrap().push(Event::Flush);
        self.inner.flush()
    }
}

/// One step of a scripted workload. One writer transaction is open at a time;
/// one read-only reader can be held beside it.
#[derive(Clone, Copy, Debug)]
enum Step {
    Begin,
    Put(&'static str, &'static str),
    Delete(&'static str),
    Commit,
    Abort,
    Checkpoint,
    Gc,
    HoldReader,
    ReleaseReader,
}

use Step::*;

/// Path 5 case 1: a tombstone removed after a checkpoint. With the
/// commit-time prune off, one `gc` deletes `v1`, `v2` and the tombstone of
/// `a`, in that order, so the sweep crashes between each of them. Then `a`
/// is written again after its removal, deleted, and removed again.
const REMOVED_BELOW_CHECKPOINT: &[Step] = &[
    Begin,
    Put("a", "v1"),
    Commit,
    Begin,
    Put("a", "v2"),
    Put("b", "v1"),
    Commit,
    Begin,
    Delete("a"),
    Commit,
    Checkpoint,
    Gc,
    Begin,
    Put("a", "v3"),
    Commit,
    Begin,
    Delete("a"),
    Delete("b"),
    Commit,
    Checkpoint,
    Gc,
];

/// Path 5 case 2: a tombstone that must stay because it is above the last
/// checkpoint. The values below it go; the tombstone and its log record stay.
const KEPT_ABOVE_CHECKPOINT: &[Step] = &[
    Begin,
    Put("a", "v1"),
    Put("b", "v1"),
    Commit,
    Checkpoint,
    Begin,
    Put("a", "v2"),
    Commit,
    Begin,
    Delete("a"),
    Commit,
    Gc,
    Begin,
    Put("b", "v2"),
    Commit,
    Gc,
];

/// Path 5: the commit-time prune removes the tombstone. A checkpoint falls
/// between the delete and its commit, so the tombstone is below the
/// checkpoint when the committing thread prunes `a`.
const REMOVED_AT_COMMIT: &[Step] = &[
    Begin,
    Put("a", "v1"),
    Commit,
    Begin,
    Put("a", "v2"),
    Commit,
    Begin,
    Delete("a"),
    Checkpoint,
    Commit,
    Gc,
    Begin,
    Put("a", "v3"),
    Commit,
];

/// Path 5: the tombstone of an aborted delete. Above the checkpoint it stays
/// (and the abort prune keeps it); below it, the abort prune or `gc` removes
/// it. The committed value under it must survive every crash.
const ABORTED_TOMBSTONE: &[Step] = &[
    Begin,
    Put("a", "v1"),
    Commit,
    Begin,
    Delete("a"),
    Abort,
    Gc,
    Checkpoint,
    Gc,
    Begin,
    Delete("a"),
    Checkpoint,
    Abort,
    Gc,
];

/// Path 5: a reader holds the tombstone. While it is live, `gc` keeps `v1`
/// (which it reads) and so the tombstone; after it ends, `gc` removes both.
const HELD_BY_READER: &[Step] = &[
    Begin,
    Put("a", "v1"),
    Commit,
    HoldReader,
    Begin,
    Delete("a"),
    Commit,
    Checkpoint,
    Gc,
    ReleaseReader,
    Gc,
];

const CASES: [(&str, &[Step]); 5] = [
    ("removed_below_checkpoint", REMOVED_BELOW_CHECKPOINT),
    ("kept_above_checkpoint", KEPT_ABOVE_CHECKPOINT),
    ("removed_at_commit", REMOVED_AT_COMMIT),
    ("aborted_tombstone", ABORTED_TOMBSTONE),
    ("held_by_reader", HELD_BY_READER),
];

type State = BTreeMap<Vec<u8>, Vec<u8>>;
/// One write: a key and its value, `None` for a delete.
type Write = (Vec<u8>, Option<Vec<u8>>);

/// What a run of a workload left: the event log, the log bytes, and for each
/// committed transaction the index of its commit record and its writes.
struct Golden {
    events: Vec<Event>,
    log: Vec<u8>,
    commits: Vec<(usize, Vec<Write>)>,
}

fn open_db<E: StorageEngine>(
    dir: &Path,
    engine: E,
    policy: Arc<dyn IsolationPolicy>,
) -> Database<E> {
    Database::open_with_isolation_and_sync_mode(dir, engine, policy, SyncMode::NoSync).unwrap()
}

/// Run `steps` once on a recording engine. The database is dropped before
/// the log is read, so the log file holds every record.
fn run_golden<E: StorageEngine>(
    built: Built<E>,
    policy: Arc<dyn IsolationPolicy>,
    commit_prune: bool,
    steps: &[Step],
) -> Golden {
    let (engine, _engine_dir) = built.into_parts();
    let events: EventLog = Arc::default();
    let dir = tempfile::tempdir().unwrap();
    let db = open_db(
        dir.path(),
        Recording {
            inner: engine,
            events: events.clone(),
        },
        policy,
    );
    db.set_commit_prune(commit_prune);
    let record = |checkpoint: bool| events.lock().unwrap().push(Event::Record { checkpoint });
    let records_so_far = || {
        let events = events.lock().unwrap();
        events
            .iter()
            .filter(|event| matches!(event, Event::Record { .. }))
            .count()
    };
    let mut writer: Option<(TxnId, Vec<Write>)> = None;
    let mut reader: Option<TxnId> = None;
    let mut commits = Vec::new();
    for step in steps {
        match *step {
            Begin => {
                record(false);
                writer = Some((db.begin_txn(TxnMode::ReadWrite).unwrap(), Vec::new()));
            }
            Put(key, value) => {
                let (txn, writes) = writer.as_mut().unwrap();
                record(false);
                db.txn_put(*txn, key.as_bytes(), value.as_bytes()).unwrap();
                writes.push((key.as_bytes().to_vec(), Some(value.as_bytes().to_vec())));
            }
            Delete(key) => {
                let (txn, writes) = writer.as_mut().unwrap();
                record(false);
                db.txn_delete(*txn, key.as_bytes()).unwrap();
                writes.push((key.as_bytes().to_vec(), None));
            }
            Commit => {
                let (txn, writes) = writer.take().unwrap();
                commits.push((records_so_far(), writes));
                record(false);
                db.commit_txn(txn).unwrap();
            }
            Abort => {
                let (txn, _) = writer.take().unwrap();
                record(false);
                db.txn_abort(txn).unwrap();
            }
            Checkpoint => {
                db.checkpoint().unwrap();
                record(true);
            }
            Gc => {
                db.gc().unwrap();
            }
            HoldReader => reader = Some(db.begin_txn(TxnMode::ReadOnly).unwrap()),
            ReleaseReader => db.commit_txn(reader.take().unwrap()).unwrap(),
        }
    }
    assert!(writer.is_none() && reader.is_none(), "a workload ends idle");
    drop(db);

    let log = read_one_segment(&dir.path().join("wal"));
    let events = events.lock().unwrap().clone();
    Golden {
        events,
        log,
        commits,
    }
}

fn read_one_segment(wal_dir: &Path) -> Vec<u8> {
    let segments: Vec<_> = fs::read_dir(wal_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "wal"))
        .collect();
    assert_eq!(segments.len(), 1, "the workload fits one log segment");
    fs::read(&segments[0]).unwrap()
}

/// Record boundaries of the log (byte offset after each record), and
/// whether each record is a checkpoint.
fn record_boundaries(log: &[u8]) -> Vec<(usize, bool)> {
    let mut boundaries = Vec::new();
    let mut offset = 0;
    while offset < log.len() {
        let (record, consumed) = LogRecord::decode(&log[offset..]).expect("the log decodes");
        offset += consumed;
        let checkpoint = matches!(record.payload, LogPayload::Checkpoint { .. });
        boundaries.push((offset, checkpoint));
    }
    boundaries
}

/// The committed state after the first `records` log records: the writes of
/// every transaction whose commit record is among them, in commit order.
fn oracle(golden: &Golden, records: usize) -> State {
    let mut state = State::new();
    for (commit_record, writes) in &golden.commits {
        if *commit_record >= records {
            continue;
        }
        for (key, value) in writes {
            match value {
                Some(value) => state.insert(key.clone(), value.clone()),
                None => state.remove(key),
            };
        }
    }
    state
}

/// For every prefix of `k` records: the lowest and highest engine image `j`
/// (count of engine writes) a crash can leave with it.
fn image_ranges(events: &[Event]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut writes = 0;
    let mut flushed_at = 0;
    let mut floor = 0;
    for event in events {
        match event {
            Event::Put(..) | Event::Delete(_) => writes += 1,
            Event::Flush => flushed_at = writes,
            Event::Record { checkpoint } => {
                // The prefix without this record ends here.
                ranges.push((floor, writes));
                if *checkpoint {
                    floor = flushed_at;
                }
            }
        }
    }
    ranges.push((floor, writes));
    ranges
}

fn sweep<E: StorageEngine>(
    config: &str,
    make: fn() -> Built<E>,
    policy: &Arc<dyn IsolationPolicy>,
    commit_prune: bool,
    steps: &[Step],
) {
    let golden = run_golden(make(), policy.clone(), commit_prune, steps);
    let boundaries = record_boundaries(&golden.log);
    let markers: Vec<bool> = golden
        .events
        .iter()
        .filter_map(|event| match event {
            Event::Record { checkpoint } => Some(*checkpoint),
            _ => None,
        })
        .collect();
    let logged: Vec<bool> = boundaries
        .iter()
        .map(|(_, checkpoint)| *checkpoint)
        .collect();
    assert_eq!(
        markers, logged,
        "{config}: the markers match the log records"
    );
    let writes: Vec<&Event> = golden
        .events
        .iter()
        .filter(|event| matches!(event, Event::Put(..) | Event::Delete(_)))
        .collect();
    let ranges = image_ranges(&golden.events);
    assert_eq!(ranges.len(), boundaries.len() + 1);

    for (records, (floor, ceiling)) in ranges.into_iter().enumerate() {
        let log_bytes = if records == 0 {
            0
        } else {
            boundaries[records - 1].0
        };
        let want = oracle(&golden, records);
        for image in floor..=ceiling {
            let state =
                format!("{config}: crash after {records} records, engine image of {image} writes");
            let (engine, _engine_dir) = make().into_parts();
            for write in &writes[..image] {
                match write {
                    Event::Put(key, value) => engine.put(key, value).unwrap(),
                    Event::Delete(key) => engine.delete(key).unwrap(),
                    _ => unreachable!("only writes"),
                }
            }
            let dir = tempfile::tempdir().unwrap();
            let wal_dir = dir.path().join("wal");
            fs::create_dir_all(&wal_dir).unwrap();
            fs::write(wal_dir.join("00000000.wal"), &golden.log[..log_bytes]).unwrap();
            let db = open_db(dir.path(), engine, policy.clone());
            assert_state(&db, &want, &format!("{state}, after recovery"));
            db.gc().unwrap();
            assert_state(&db, &want, &format!("{state}, after gc"));
        }
    }
}

fn assert_state<E: StorageEngine>(db: &Database<E>, want: &State, state: &str) {
    for key in [&b"a"[..], b"b"] {
        assert_eq!(
            db.get(key).unwrap().as_ref(),
            want.get(key),
            "{state}: key {}",
            String::from_utf8_lossy(key)
        );
    }
    let rows: State = db.scan(..).map(|row| row.unwrap()).collect();
    assert_eq!(&rows, want, "{state}: scan");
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

macro_rules! engine_tests {
    ($engine:ident, $ty:ty, $ctor:path) => {
        mod $engine {
            use super::*;

            #[test]
            fn gc_tombstone_crash_at_every_log_position() {
                for (case, steps) in CASES {
                    for (level, policy) in isolation_levels() {
                        for commit_prune in [false, true] {
                            let config = format!(
                                "{}/{level}/commit_prune={commit_prune}/{case}",
                                stringify!($engine)
                            );
                            sweep(&config, $ctor, &policy, commit_prune, steps);
                        }
                    }
                }
            }
        }
    };
}

testkit::for_each_engine!(engine_tests);
