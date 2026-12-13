//! WAL integration tests.
//!
//! Tests the Database<E> API with WAL enabled, verifying that:
//! - put/get/delete/scan work through the WAL path
//! - WAL segment files are created on disk
//! - WAL records are verifiable via the reader
//! - Crash recovery replays WAL records into a fresh engine
//! - Recovery is idempotent
//! - Checkpointing truncates old segments

use interchangedb::database::Database;
use interchangedb::engines::lsm::LsmEngine;
use interchangedb::wal::{LogPayload, LogRecord, Lsn, SyncMode, WalReader, WalWriter};
use tempfile::tempdir;

// ---------------------------------------------------------------------------
// Helper: create a WAL-enabled LSM database in a temp directory.
// ---------------------------------------------------------------------------

fn setup_wal_lsm() -> (Database<LsmEngine>, tempfile::TempDir) {
    let dir = tempdir().unwrap();
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let lsm_dir = data_dir.join("lsm");
    let engine = LsmEngine::new(&lsm_dir).unwrap();
    let db = Database::open(&data_dir, engine).unwrap();
    (db, dir)
}

// ---------------------------------------------------------------------------
// Basic operations through WAL
// ---------------------------------------------------------------------------

#[test]
fn wal_put_get() {
    let (db, _dir) = setup_wal_lsm();
    assert!(db.has_wal());

    db.put(b"hello", b"world").unwrap();
    db.put(b"foo", b"bar").unwrap();

    assert_eq!(db.get(b"hello").unwrap(), Some(b"world".to_vec()));
    assert_eq!(db.get(b"foo").unwrap(), Some(b"bar".to_vec()));
    assert_eq!(db.get(b"missing").unwrap(), None);

    assert_eq!(db.status().keys, 2);
}

#[test]
fn wal_delete() {
    let (db, _dir) = setup_wal_lsm();

    db.put(b"a", b"1").unwrap();
    db.put(b"b", b"2").unwrap();
    db.put(b"c", b"3").unwrap();

    db.delete(b"b").unwrap();
    assert_eq!(db.get(b"b").unwrap(), None);
    assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()));
    assert_eq!(db.get(b"c").unwrap(), Some(b"3".to_vec()));
}

#[test]
fn wal_scan() {
    let (db, _dir) = setup_wal_lsm();

    db.put(b"cherry", b"3").unwrap();
    db.put(b"apple", b"1").unwrap();
    db.put(b"banana", b"2").unwrap();

    let results: Vec<_> = db.scan(..).map(|r| r.unwrap()).collect();
    assert_eq!(results.len(), 3);
    assert_eq!(results[0].0, b"apple".to_vec());
    assert_eq!(results[1].0, b"banana".to_vec());
    assert_eq!(results[2].0, b"cherry".to_vec());
}

// ---------------------------------------------------------------------------
// WAL files exist on disk
// ---------------------------------------------------------------------------

#[test]
fn wal_files_on_disk() {
    let dir = tempdir().unwrap();
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let lsm_dir = data_dir.join("lsm");
    let engine = LsmEngine::new(&lsm_dir).unwrap();
    let db = Database::open(&data_dir, engine).unwrap();

    db.put(b"key", b"value").unwrap();

    // WAL directory should exist with at least one segment.
    let wal_dir = data_dir.join("wal");
    assert!(wal_dir.exists());

    let segments = interchangedb::wal::segment::list_segments(&wal_dir).unwrap();
    assert!(!segments.is_empty());
}

// ---------------------------------------------------------------------------
// WAL records verifiable via reader
// ---------------------------------------------------------------------------

#[test]
fn wal_records_verifiable() {
    let dir = tempdir().unwrap();
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let lsm_dir = data_dir.join("lsm");
    let engine = LsmEngine::new(&lsm_dir).unwrap();
    let db = Database::open(&data_dir, engine).unwrap();

    db.put(b"key1", b"val1").unwrap();
    db.put(b"key2", b"val2").unwrap();
    db.delete(b"key1").unwrap();

    // Read back WAL records.
    let wal_dir = data_dir.join("wal");
    let reader = WalReader::open(&wal_dir).unwrap();
    let records: Vec<_> = reader
        .scan_forward(Lsn::new(0))
        .map(|r| r.unwrap())
        .collect();

    // Under MVCC, each auto-commit op produces 3 WAL records: Begin, TxnPut, Commit.
    // 3 operations × 3 records = 9 total.
    assert_eq!(records.len(), 9);

    // Verify structure: [Begin, TxnPut, Commit] × 3.
    // Each triplet has sequential LSNs and matching txn_ids.
    for triplet in 0..3 {
        let base = triplet * 3;
        let txn_id = records[base].txn_id;
        assert!(txn_id > 0, "txn_id should be non-zero for explicit txns");

        match &records[base].payload {
            LogPayload::Begin => {}
            other => panic!("Record {} expected Begin, got {:?}", base, other),
        }
        match &records[base + 1].payload {
            LogPayload::TxnPut { .. } => {}
            other => panic!("Record {} expected TxnPut, got {:?}", base + 1, other),
        }
        match &records[base + 2].payload {
            LogPayload::Commit { .. } => {}
            other => panic!("Record {} expected Commit, got {:?}", base + 2, other),
        }
        // All three records in a triplet share the same txn_id.
        assert_eq!(records[base + 1].txn_id, txn_id);
        assert_eq!(records[base + 2].txn_id, txn_id);
    }
}

// ---------------------------------------------------------------------------
// Crash recovery: WAL records without engine flush
// ---------------------------------------------------------------------------

#[test]
fn crash_recovery() {
    let dir = tempdir().unwrap();
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let lsm_dir = data_dir.join("lsm");

    // Phase 1: Write data through the WAL-enabled database.
    {
        let engine = LsmEngine::new(&lsm_dir).unwrap();
        let db = Database::open(&data_dir, engine).unwrap();
        db.put(b"key1", b"val1").unwrap();
        db.put(b"key2", b"val2").unwrap();
        db.put(b"key3", b"val3").unwrap();
        db.delete(b"key2").unwrap();
        // Drop without flush — simulates crash.
    }

    // Phase 2: Reopen with a fresh engine — recovery should replay the WAL.
    {
        let engine = LsmEngine::new(&lsm_dir).unwrap();
        let db = Database::open(&data_dir, engine).unwrap();

        assert_eq!(db.get(b"key1").unwrap(), Some(b"val1".to_vec()));
        assert_eq!(db.get(b"key2").unwrap(), None); // Was deleted.
        assert_eq!(db.get(b"key3").unwrap(), Some(b"val3".to_vec()));
    }
}

// ---------------------------------------------------------------------------
// Clean shutdown + reopen
// ---------------------------------------------------------------------------

#[test]
fn clean_shutdown_reopen() {
    let dir = tempdir().unwrap();
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let lsm_dir = data_dir.join("lsm");

    // Phase 1: Write and flush.
    {
        let engine = LsmEngine::new(&lsm_dir).unwrap();
        let db = Database::open(&data_dir, engine).unwrap();
        db.put(b"a", b"1").unwrap();
        db.put(b"b", b"2").unwrap();
        db.flush().unwrap();
    }

    // Phase 2: Reopen — recovery replays (idempotent).
    {
        let engine = LsmEngine::new(&lsm_dir).unwrap();
        let db = Database::open(&data_dir, engine).unwrap();

        assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()));
        assert_eq!(db.get(b"b").unwrap(), Some(b"2".to_vec()));
    }
}

// ---------------------------------------------------------------------------
// Idempotent recovery: recover, drop, recover again
// ---------------------------------------------------------------------------

#[test]
fn idempotent_recovery() {
    let dir = tempdir().unwrap();
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let lsm_dir = data_dir.join("lsm");

    // Phase 1: Write data.
    {
        let engine = LsmEngine::new(&lsm_dir).unwrap();
        let db = Database::open(&data_dir, engine).unwrap();
        db.put(b"x", b"10").unwrap();
        db.put(b"y", b"20").unwrap();
    }

    // Phase 2: Recover once.
    {
        let engine = LsmEngine::new(&lsm_dir).unwrap();
        let db = Database::open(&data_dir, engine).unwrap();
        assert_eq!(db.get(b"x").unwrap(), Some(b"10".to_vec()));
        assert_eq!(db.get(b"y").unwrap(), Some(b"20".to_vec()));
    }

    // Phase 3: Recover again — same result (idempotent).
    {
        let engine = LsmEngine::new(&lsm_dir).unwrap();
        let db = Database::open(&data_dir, engine).unwrap();
        assert_eq!(db.get(b"x").unwrap(), Some(b"10".to_vec()));
        assert_eq!(db.get(b"y").unwrap(), Some(b"20".to_vec()));
        assert_eq!(db.status().keys, 2);
    }
}

// ---------------------------------------------------------------------------
// Truncated tail recovery
// ---------------------------------------------------------------------------

#[test]
fn truncated_tail_recovery() {
    let dir = tempdir().unwrap();
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let lsm_dir = data_dir.join("lsm");

    // Phase 1: Write data.
    {
        let engine = LsmEngine::new(&lsm_dir).unwrap();
        let db = Database::open(&data_dir, engine).unwrap();
        db.put(b"a", b"1").unwrap();
        db.put(b"b", b"2").unwrap();
        db.put(b"c", b"3").unwrap();
    }

    // Corrupt: truncate the last WAL segment to simulate partial write.
    let wal_dir = data_dir.join("wal");
    let segments = interchangedb::wal::segment::list_segments(&wal_dir).unwrap();
    let (_, ref path) = segments.last().unwrap();
    let data = std::fs::read(path).unwrap();
    // Remove last 10 bytes — truncates the last record.
    let truncated = &data[..data.len() - 10];
    std::fs::write(path, truncated).unwrap();

    // Phase 2: Recover — should get at least 2 complete records.
    {
        let engine = LsmEngine::new(&lsm_dir).unwrap();
        let db = Database::open(&data_dir, engine).unwrap();
        assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()));
        assert_eq!(db.get(b"b").unwrap(), Some(b"2".to_vec()));
        // "c" may or may not be recovered depending on record boundaries.
    }
}

// ---------------------------------------------------------------------------
// Torn tail, then a new commit (Q-55)
// ---------------------------------------------------------------------------

/// Claim under test: after a torn record at the WAL tail, reopen skips it but
/// leaves it in the file, a fresh write appends after it, and the next
/// reopen's reader stops at the torn record and never replays the fresh
/// write. Method: write "a", close, append a partial record (a prefix of a
/// real record) to the last segment by hand, reopen, write "b", close,
/// reopen, and require both keys. Path 5 (crash recovery).
#[test]
fn torn_tail_then_new_commit_survives_second_reopen() {
    let dir = tempdir().unwrap();
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let lsm_dir = data_dir.join("lsm");
    let open = || Database::open(&data_dir, LsmEngine::new(&lsm_dir).unwrap()).unwrap();

    {
        let db = open();
        db.put(b"a", b"1").unwrap();
    }

    // Tear the tail: append the first 10 bytes of a valid record's encoding.
    let wal_dir = data_dir.join("wal");
    let segments = interchangedb::wal::segment::list_segments(&wal_dir).unwrap();
    let (_, ref path) = segments.last().unwrap();
    let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    let mut record = interchangedb::wal::LogRecord::commit(99, Lsn::INVALID, 99);
    record.lsn = Lsn::new(1000);
    std::io::Write::write_all(&mut file, &record.encode()[..10]).unwrap();
    drop(file);

    {
        let db = open();
        assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()));
        db.put(b"b", b"2").unwrap();
    }

    let db = open();
    assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()), "txn 1 lost");
    assert_eq!(db.get(b"b").unwrap(), Some(b"2".to_vec()), "txn 2 lost");
}

// ---------------------------------------------------------------------------
// Q-55 torn-tail matrix (verification path 5, crash recovery)
// ---------------------------------------------------------------------------

type Db = Database<LsmEngine>;

fn open_at(data_dir: &std::path::Path) -> Db {
    Database::open(data_dir, LsmEngine::new(&data_dir.join("lsm")).unwrap()).unwrap()
}

fn new_data_dir() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    (dir, data_dir)
}

fn last_segment(data_dir: &std::path::Path) -> std::path::PathBuf {
    let segments = interchangedb::wal::segment::list_segments(&data_dir.join("wal")).unwrap();
    segments.last().unwrap().1.clone()
}

/// Append raw bytes to the last WAL segment, as a crash mid-append would.
fn append_tail(data_dir: &std::path::Path, tail: &[u8]) {
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(last_segment(data_dir))
        .unwrap();
    std::io::Write::write_all(&mut file, tail).unwrap();
}

/// Encoding of a valid Put record, for cutting into torn shapes.
fn sample_record_bytes() -> Vec<u8> {
    let mut record = interchangedb::wal::LogRecord::put(b"torn".to_vec(), b"tail-value".to_vec());
    record.lsn = Lsn::new(1000);
    record.encode()
}

/// Shared method for the shape tests: commit "a", close, append `tail`,
/// reopen, commit "b", close, reopen; every acknowledged commit must be
/// there. The cases that call this are torn tails by the Q-55 rule.
fn assert_tail_shape_survives(tail: &[u8]) {
    let (_dir, data_dir) = new_data_dir();
    {
        open_at(&data_dir).put(b"a", b"1").unwrap();
    }
    append_tail(&data_dir, tail);
    {
        let db = open_at(&data_dir);
        assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()));
        db.put(b"b", b"2").unwrap();
    }
    let db = open_at(&data_dir);
    assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()), "txn 1 lost");
    assert_eq!(db.get(b"b").unwrap(), Some(b"2".to_vec()), "txn 2 lost");
}

/// Goal: a tail of one stray byte (not even a length field) must not hide
/// later commits. Method: `assert_tail_shape_survives` with `[0x01]`.
#[test]
fn torn_tail_shape_one_byte() {
    assert_tail_shape_survives(&[0x01]);
}

/// Goal: a tail that cuts the record inside its header. Method: first 10
/// bytes of a valid record (length field complete, header incomplete).
#[test]
fn torn_tail_shape_partial_header() {
    assert_tail_shape_survives(&sample_record_bytes()[..10]);
}

/// Goal: a tail with a full header and a cut payload. Method: first 32
/// bytes of a valid record (29-byte header plus 3 payload bytes).
#[test]
fn torn_tail_shape_partial_payload() {
    let bytes = sample_record_bytes();
    assert!(bytes.len() > 33);
    assert_tail_shape_survives(&bytes[..32]);
}

/// Q-55 rule 3. Goal: a whole record on disk whose CRC does not match, with
/// nothing valid behind it, is damage, not a stopped write: open refuses and
/// touches nothing. Method: commit a; append a valid record with its last
/// byte flipped; open must fail and the file stay unchanged.
#[test]
fn torn_tail_shape_wrong_crc() {
    let (_dir, data_dir) = new_data_dir();
    {
        open_at(&data_dir).put(b"a", b"1").unwrap();
    }
    let mut bytes = sample_record_bytes();
    *bytes.last_mut().unwrap() ^= 0xFF;
    append_tail(&data_dir, &bytes);
    let path = last_segment(&data_dir);
    let before = std::fs::read(&path).unwrap();
    let error = try_open_at(&data_dir).err().expect("must refuse");
    assert!(error.contains("Q-59"), "error: {error}");
    assert_eq!(std::fs::read(&path).unwrap(), before, "bytes changed");
}

/// Q-55 rule 2. Goal: a torn record whose payload holds a valid WAL record
/// with `Lsn::INVALID` (the default LSN of a record that was never appended)
/// is still a torn tail. Method: a Put whose value is the encoding of such a
/// record, cut 2 bytes short of its own end; the shape helper cuts it.
#[test]
fn torn_tail_shape_payload_holds_valid_record() {
    let inner = interchangedb::wal::LogRecord::commit(7, Lsn::INVALID, 7).encode();
    let outer = interchangedb::wal::LogRecord::put(b"k".to_vec(), inner).encode();
    assert_tail_shape_survives(&outer[..outer.len() - 2]);
}

/// Q-55 accepted false refusal. Goal: document that a torn record whose value
/// holds a CRC-valid record with a higher LSN makes open refuse, leaving the
/// file unchanged (the safe direction; the way out is Q-59). Method: as
/// above with the inner record at LSN 1000.
#[test]
fn torn_tail_payload_holds_higher_lsn_record_refuses() {
    let (_dir, data_dir) = new_data_dir();
    {
        open_at(&data_dir).put(b"a", b"1").unwrap();
    }
    let outer = interchangedb::wal::LogRecord::put(b"k".to_vec(), sample_record_bytes()).encode();
    append_tail(&data_dir, &outer[..outer.len() - 2]);
    let path = last_segment(&data_dir);
    let before = std::fs::read(&path).unwrap();
    assert!(try_open_at(&data_dir).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before, "bytes changed");
}

/// Encoding of a commit record with an explicit LSN, for hand-built logs.
fn commit_bytes(lsn: u64) -> Vec<u8> {
    let mut record = interchangedb::wal::LogRecord::commit(7, Lsn::INVALID, 7);
    record.lsn = Lsn::new(lsn);
    record.encode()
}

/// Opens the WAL in `wal_dir` at the writer level and returns whether it
/// failed; the hand-built logs below have no engine behind them.
fn writer_open_fails(wal_dir: &std::path::Path) -> bool {
    interchangedb::wal::WalWriter::open(wal_dir).is_err()
}

/// Q-55 rule 2, no upper bound on the LSN. Goal: a log that starts at a high
/// LSN (a pruned log) with a damaged first record and a valid commit behind
/// it is refused. Method: hand-built single segment: commit LSN 5000 with
/// its length field flipped to run past the end of the file, then a valid
/// commit LSN 5001; the writer-level open must fail and the file stay
/// unchanged.
#[test]
fn torn_tail_high_lsn_start_length_flip_is_damage() {
    let dir = tempdir().unwrap();
    let wal_dir = dir.path().join("wal");
    std::fs::create_dir_all(&wal_dir).unwrap();
    let mut first = commit_bytes(5000);
    first[2] ^= 0x01;
    let mut data = first;
    data.extend_from_slice(&commit_bytes(5001));
    let path = wal_dir.join("00000000.wal");
    std::fs::write(&path, &data).unwrap();
    assert!(writer_open_fails(&wal_dir));
    assert_eq!(std::fs::read(&path).unwrap(), data, "bytes changed");
}

/// Q-55 rule 2, gaps. Goal: a gap in LSNs (failed appends consume LSNs)
/// before a valid later record does not hide the damage, and only the scan
/// can refuse it. Method: failed appends are hard to produce here, so the
/// segment is hand-built with the lowest-level encoder: valid LSN 0 and 1, a
/// record LSN 2 whose length field runs past the end of the file (so the
/// complete-length rule cannot fire), then a valid record at LSN 10; open
/// must fail and the file stay unchanged.
#[test]
fn torn_tail_lsn_gap_before_valid_record_is_damage() {
    let dir = tempdir().unwrap();
    let wal_dir = dir.path().join("wal");
    std::fs::create_dir_all(&wal_dir).unwrap();
    let mut data = commit_bytes(0);
    data.extend_from_slice(&commit_bytes(1));
    let mut bad = commit_bytes(2);
    bad[2] ^= 0x01;
    data.extend_from_slice(&bad);
    data.extend_from_slice(&commit_bytes(10));
    let path = wal_dir.join("00000000.wal");
    std::fs::write(&path, &data).unwrap();
    assert!(writer_open_fails(&wal_dir));
    assert_eq!(std::fs::read(&path).unwrap(), data, "bytes changed");
}

/// Q-55 order. Goal: open must not modify the log and then refuse. Method:
/// hand-built two segments: the first has a complete record with a bad CRC
/// in the middle, the second ends in a torn tail (which the open would cut);
/// open must fail and BOTH files be byte-identical afterwards.
#[test]
fn torn_tail_earlier_segment_damage_refuses_before_any_cut() {
    let dir = tempdir().unwrap();
    let wal_dir = dir.path().join("wal");
    std::fs::create_dir_all(&wal_dir).unwrap();
    let mut first = commit_bytes(0);
    let mut bad = commit_bytes(1);
    *bad.last_mut().unwrap() ^= 0xFF;
    first.extend_from_slice(&bad);
    first.extend_from_slice(&commit_bytes(2));
    let mut second = commit_bytes(3);
    second.extend_from_slice(&commit_bytes(4)[..10]);
    let first_path = wal_dir.join("00000000.wal");
    let second_path = wal_dir.join("00000001.wal");
    std::fs::write(&first_path, &first).unwrap();
    std::fs::write(&second_path, &second).unwrap();
    assert!(writer_open_fails(&wal_dir));
    assert_eq!(std::fs::read(&first_path).unwrap(), first, "first changed");
    assert_eq!(std::fs::read(&second_path).unwrap(), second, "second cut");
}

/// A last segment of `prefix` followed by the reviewer's pattern `01 01 80 00`
/// repeated up to the segment limit; the writer-level open is timed.
fn open_pattern_segment(prefix: &[u8]) -> (std::time::Duration, Result<(), String>) {
    let dir = tempdir().unwrap();
    let wal_dir = dir.path().join("wal");
    std::fs::create_dir_all(&wal_dir).unwrap();
    let limit = interchangedb::wal::segment::DEFAULT_MAX_SEGMENT_SIZE as usize;
    let mut data = prefix.to_vec();
    while data.len() < limit {
        data.extend_from_slice(&[0x01, 0x01, 0x80, 0x00]);
    }
    let path = wal_dir.join("00000000.wal");
    std::fs::write(&path, &data).unwrap();
    let started = std::time::Instant::now();
    let result = interchangedb::wal::WalWriter::open(&wal_dir)
        .map(|_| ())
        .map_err(|e| e.to_string());
    let elapsed = started.elapsed();
    assert_eq!(std::fs::read(&path).unwrap(), data, "bytes changed");
    (elapsed, result)
}

/// Q-55 cost. Goal: the pattern `01 01 80 00` (every offset looks like a
/// record of 8 MB with a valid type and a huge LSN) must not make the open
/// slow. Method: a segment filled with the pattern from byte 0; the length
/// field at byte 0 is in range and the extent is inside the file, so the open
/// refuses at once without the scan, in well under 5 s, file unchanged.
#[test]
fn torn_tail_pattern_segment_refuses_fast() {
    let (elapsed, result) = open_pattern_segment(&[]);
    eprintln!("pattern segment open took {elapsed:?}");
    assert!(result.is_err());
    assert!(elapsed.as_secs() < 5, "took {elapsed:?}");
}

/// Q-55 cost bound. Goal: when the scan itself meets many large candidates,
/// the checksum work bound stops it and the open refuses as unclassified.
/// Method: a 29-byte zero header (implausible, so the cheap rule does not
/// apply and the scan runs) followed by the same pattern; every candidate
/// is a CRC over 8 MB, so the 64 MB bound is hit after about 8 of them. The
/// error must say so, quickly, with the file unchanged.
#[test]
fn torn_tail_scan_work_bound_refuses_unclassified() {
    let (elapsed, result) = open_pattern_segment(&[0u8; 29]);
    eprintln!("bounded scan open took {elapsed:?}");
    let error = result.expect_err("must refuse");
    assert!(error.contains("work bound"), "error: {error}");
    assert!(elapsed.as_secs() < 5, "took {elapsed:?}");
}

/// Q-55 invalid LSN. Goal: a checksum-valid record carrying `Lsn::INVALID`
/// (a written log never holds one) must not become the "last valid LSN" and
/// hide a valid later commit. Method: hand-built segment: commit LSN 0, a
/// checksum-valid commit with `Lsn::INVALID`, 29 zero bytes, commit LSN 1;
/// open must fail and the file stay unchanged.
#[test]
fn torn_tail_invalid_lsn_record_is_not_last_valid() {
    let dir = tempdir().unwrap();
    let wal_dir = dir.path().join("wal");
    std::fs::create_dir_all(&wal_dir).unwrap();
    let mut data = commit_bytes(0);
    data.extend_from_slice(&interchangedb::wal::LogRecord::commit(7, Lsn::INVALID, 7).encode());
    data.extend_from_slice(&[0u8; 29]);
    data.extend_from_slice(&commit_bytes(1));
    let path = wal_dir.join("00000000.wal");
    std::fs::write(&path, &data).unwrap();
    assert!(writer_open_fails(&wal_dir));
    assert_eq!(std::fs::read(&path).unwrap(), data, "bytes changed");
}

/// Q-55 header plus checksum. Goal: a later record counts on header and CRC
/// alone; its payload need not decode. Method: hand-built segment: commit
/// LSN 0, a 29-byte zero gap, then a record with a valid header (type
/// Commit, LSN 5), a 3-byte garbage payload (a Commit needs 8) and a correct
/// CRC; open must fail and the file stay unchanged.
#[test]
fn torn_tail_later_record_counts_without_decoding_payload() {
    let dir = tempdir().unwrap();
    let wal_dir = dir.path().join("wal");
    std::fs::create_dir_all(&wal_dir).unwrap();
    let mut later = Vec::new();
    later.extend_from_slice(&(29u32 + 3 + 4).to_le_bytes());
    later.push(4); // Commit
    later.extend_from_slice(&5u64.to_le_bytes()); // lsn
    later.extend_from_slice(&7u64.to_le_bytes()); // txn id
    later.extend_from_slice(&u64::MAX.to_le_bytes()); // prev lsn
    later.extend_from_slice(&[0xEE; 3]);
    let crc = crc32fast::hash(&later);
    later.extend_from_slice(&crc.to_le_bytes());
    assert!(interchangedb::wal::LogRecord::decode(&later).is_err());
    let mut data = commit_bytes(0);
    data.extend_from_slice(&[0u8; 29]);
    data.extend_from_slice(&later);
    let path = wal_dir.join("00000000.wal");
    std::fs::write(&path, &data).unwrap();
    assert!(writer_open_fails(&wal_dir));
    assert_eq!(std::fs::read(&path).unwrap(), data, "bytes changed");
}

/// Q-55 `WalWriter::open`. Goal: the public writer open validates the whole
/// log on every open, not only when it has a tail to cut, so a direct caller
/// cannot append behind damage in an earlier segment. Method: hand-built
/// segment 0 with a full-length bad-CRC record, a clean segment 1 (nothing
/// to cut); `WalWriter::open` must return an error and both files stay
/// unchanged.
#[test]
fn torn_tail_writer_open_refuses_earlier_segment_damage() {
    let dir = tempdir().unwrap();
    let wal_dir = dir.path().join("wal");
    std::fs::create_dir_all(&wal_dir).unwrap();
    let mut first = commit_bytes(0);
    let mut bad = commit_bytes(1);
    *bad.last_mut().unwrap() ^= 0xFF;
    first.extend_from_slice(&bad);
    first.extend_from_slice(&commit_bytes(2));
    let mut second = commit_bytes(3);
    second.extend_from_slice(&commit_bytes(4));
    let first_path = wal_dir.join("00000000.wal");
    let second_path = wal_dir.join("00000001.wal");
    std::fs::write(&first_path, &first).unwrap();
    std::fs::write(&second_path, &second).unwrap();
    assert!(writer_open_fails(&wal_dir));
    assert_eq!(std::fs::read(&first_path).unwrap(), first, "first changed");
    assert_eq!(
        std::fs::read(&second_path).unwrap(),
        second,
        "second changed"
    );
}

/// Q-55 `Wal::open`. Goal: damage in an earlier segment fails `Wal::open`
/// itself (checkpoint discovery used to swallow the scan error, so the log
/// opened for appending and recovery later stopped before the new records).
/// Method: hand-built segment 0 with a full-length bad-CRC record, a clean
/// segment 1; `Wal::open` must return an error and both files stay unchanged.
#[test]
fn torn_tail_wal_open_refuses_earlier_segment_damage() {
    let dir = tempdir().unwrap();
    let wal_dir = dir.path().join("wal");
    std::fs::create_dir_all(&wal_dir).unwrap();
    let mut first = commit_bytes(0);
    let mut bad = commit_bytes(1);
    *bad.last_mut().unwrap() ^= 0xFF;
    first.extend_from_slice(&bad);
    first.extend_from_slice(&commit_bytes(2));
    let mut second = commit_bytes(3);
    second.extend_from_slice(&commit_bytes(4));
    let first_path = wal_dir.join("00000000.wal");
    let second_path = wal_dir.join("00000001.wal");
    std::fs::write(&first_path, &first).unwrap();
    std::fs::write(&second_path, &second).unwrap();
    assert!(interchangedb::wal::Wal::open(&wal_dir).is_err());
    assert_eq!(std::fs::read(&first_path).unwrap(), first, "first changed");
    assert_eq!(
        std::fs::read(&second_path).unwrap(),
        second,
        "second changed"
    );
}

/// Q-55 LSN order across segments. Goal: a segment that repeats an LSN of the
/// previous segment is damage. Method: hand-built segment 0 with LSN 0 to
/// 10, segment 1 with LSN 10 and 11 (both CRC-valid); `Wal::open` must
/// return an error and both files stay unchanged.
#[test]
fn torn_tail_duplicate_lsn_across_segments_refuses() {
    let dir = tempdir().unwrap();
    let wal_dir = dir.path().join("wal");
    std::fs::create_dir_all(&wal_dir).unwrap();
    let first: Vec<u8> = (0..=10u64).flat_map(commit_bytes).collect();
    let mut second = commit_bytes(10);
    second.extend_from_slice(&commit_bytes(11));
    let first_path = wal_dir.join("00000000.wal");
    let second_path = wal_dir.join("00000001.wal");
    std::fs::write(&first_path, &first).unwrap();
    std::fs::write(&second_path, &second).unwrap();
    assert!(interchangedb::wal::Wal::open(&wal_dir).is_err());
    assert_eq!(std::fs::read(&first_path).unwrap(), first, "first changed");
    assert_eq!(
        std::fs::read(&second_path).unwrap(),
        second,
        "second changed"
    );
}

/// Q-55 size check before the read. Goal: an oversized EARLIER segment is
/// refused from its file length alone, without reading it into memory.
/// Method: a sparse 3 GiB segment 0 (`set_len`, no data written) and a clean
/// segment 1; the writer-level open must return an error in under 2 s.
#[test]
fn torn_tail_oversized_earlier_segment_refuses_without_reading() {
    let dir = tempdir().unwrap();
    let wal_dir = dir.path().join("wal");
    std::fs::create_dir_all(&wal_dir).unwrap();
    let file = std::fs::File::create(wal_dir.join("00000000.wal")).unwrap();
    file.set_len(3 * 1024 * 1024 * 1024).unwrap();
    std::fs::write(wal_dir.join("00000001.wal"), commit_bytes(0)).unwrap();
    let started = std::time::Instant::now();
    assert!(writer_open_fails(&wal_dir));
    assert!(
        started.elapsed().as_secs() < 2,
        "took {:?}",
        started.elapsed()
    );
}

/// Q-55 unknown record type. Goal: a later record counts on length, LSN and
/// checksum alone, so a record with a type this version does not know (as a
/// newer version could write) is still found and the open refuses. Method:
/// hand-built segment: commit LSN 0, 29 zero bytes, then a 41-byte record at
/// LSN 1 with type byte 9 and a correct CRC; open must fail and the file
/// stay unchanged.
#[test]
fn torn_tail_later_record_with_unknown_type_counts() {
    let dir = tempdir().unwrap();
    let wal_dir = dir.path().join("wal");
    std::fs::create_dir_all(&wal_dir).unwrap();
    let mut later = commit_bytes(1);
    assert_eq!(later.len(), 41);
    later[4] = 9;
    let body = later.len() - 4;
    let crc = crc32fast::hash(&later[..body]);
    later[body..].copy_from_slice(&crc.to_le_bytes());
    assert!(interchangedb::wal::LogRecord::decode(&later).is_err());
    let mut data = commit_bytes(0);
    data.extend_from_slice(&[0u8; 29]);
    data.extend_from_slice(&later);
    let path = wal_dir.join("00000000.wal");
    std::fs::write(&path, &data).unwrap();
    assert!(writer_open_fails(&wal_dir));
    assert_eq!(std::fs::read(&path).unwrap(), data, "bytes changed");
}

/// Q-55 oversized segment. Goal: a last segment larger than the segment
/// limit plus one record is reported as corruption, not a panic. Method: a
/// sparse zero file one byte over the limit (zeros are an invalid record at
/// byte 0); the open must return an error.
#[test]
fn torn_tail_oversized_segment_errors() {
    let dir = tempdir().unwrap();
    let wal_dir = dir.path().join("wal");
    std::fs::create_dir_all(&wal_dir).unwrap();
    let file = std::fs::File::create(wal_dir.join("00000000.wal")).unwrap();
    file.set_len(interchangedb::wal::segment::DEFAULT_MAX_SEGMENT_SIZE + 64 * 1024 * 1024 + 1)
        .unwrap();
    assert!(writer_open_fails(&wal_dir));
}

/// Q-55 rule 3. Goal: the final commit record of the log with one flipped bit
/// is damage, not a torn tail: open refuses and leaves the bytes. Method:
/// commit a and b; flip one bit inside the last record; open must fail and
/// the file stay unchanged. A second case flips the type byte (0x04 to 0x84)
/// of that record: the length is complete, so it is damage whatever the type
/// byte says.
#[test]
fn torn_tail_final_record_bit_flip_is_damage() {
    let (_dir, data_dir) = new_data_dir();
    {
        let db = open_at(&data_dir);
        db.put(b"a", b"1").unwrap();
        db.put(b"b", b"2").unwrap();
    }
    let path = last_segment(&data_dir);
    let offsets = record_offsets(&path);
    let mut data = std::fs::read(&path).unwrap();
    data[*offsets.last().unwrap() + 10] ^= 0x01;
    std::fs::write(&path, &data).unwrap();
    assert!(try_open_at(&data_dir).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), data, "bytes changed");

    data[*offsets.last().unwrap() + 10] ^= 0x01; // undo the first flip
    assert_eq!(data[*offsets.last().unwrap() + 4], 0x04, "last is a Commit");
    data[*offsets.last().unwrap() + 4] = 0x84;
    std::fs::write(&path, &data).unwrap();
    assert!(try_open_at(&data_dir).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), data, "bytes changed");
}

/// Q-55 rule 2. Goal: a flipped bit in a length field makes the claimed
/// extent run past the end of the file; with valid records behind it that is
/// damage, not a torn tail, and open must not cut b and c. Method: commit a,
/// b, c; flip the lowest bit of byte 2 of the length field of b's first
/// record (length grows by 65536); open must fail and the file stay
/// unchanged.
#[test]
fn torn_tail_length_field_bit_flip_is_damage() {
    let (_dir, data_dir) = new_data_dir();
    {
        let db = open_at(&data_dir);
        db.put(b"a", b"1").unwrap();
        db.put(b"b", b"2").unwrap();
        db.put(b"c", b"3").unwrap();
    }
    let path = last_segment(&data_dir);
    let offsets = record_offsets(&path);
    let mut data = std::fs::read(&path).unwrap();
    data[offsets[offsets.len() / 3 + 1] + 2] ^= 0x01;
    std::fs::write(&path, &data).unwrap();
    let error = try_open_at(&data_dir).err().expect("must refuse");
    assert!(error.contains("valid record"), "error: {error}");
    assert_eq!(std::fs::read(&path).unwrap(), data, "bytes changed");
}

/// Q-55 rule 2. Goal: a hole (zeros the size of a record) followed by a valid
/// record with a plausible LSN is refused. Method: commit a; append zeros,
/// then a valid record whose LSN is the next one plus 1; open must fail and
/// the file stay unchanged.
#[test]
fn torn_tail_hole_then_valid_record_is_damage() {
    let (_dir, data_dir) = new_data_dir();
    {
        open_at(&data_dir).put(b"a", b"1").unwrap();
    }
    let path = last_segment(&data_dir);
    let last = record_offsets(&path)
        .last()
        .map(|&at| {
            interchangedb::wal::LogRecord::decode(&std::fs::read(&path).unwrap()[at..])
                .unwrap()
                .0
                .lsn
        })
        .unwrap();
    let mut record = interchangedb::wal::LogRecord::put(b"torn".to_vec(), b"tail-value".to_vec());
    record.lsn = Lsn::new(last.0 + 2);
    let mut tail = vec![0u8; record.encode().len() + 8];
    tail.extend_from_slice(&record.encode());
    append_tail(&data_dir, &tail);
    let before = std::fs::read(&path).unwrap();
    assert!(try_open_at(&data_dir).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before, "bytes changed");
}

/// Goal: a tail of zero bytes, as left by a file extended but not written.
/// Method: 64 zero bytes (a zero length field is below the minimum size).
#[test]
fn torn_tail_shape_zero_block() {
    assert_tail_shape_survives(&[0u8; 64]);
}

/// Goal: the torn tail sits in the last segment while an earlier segment
/// exists. Method: the segment size is settable only inside the wal crate's
/// own unit tests, so there is no cheap way to force a rotation from here.
/// Instead the second segment is created by hand as an empty file, which is
/// the state right after a rotation. Commit "a" (segment 0), add the empty
/// segment 1, commit "b" (lands in segment 1), tear segment 1, reopen,
/// commit "c", reopen.
#[test]
fn torn_tail_in_last_segment_with_earlier_segment() {
    let (_dir, data_dir) = new_data_dir();
    {
        open_at(&data_dir).put(b"a", b"1").unwrap();
    }
    std::fs::write(data_dir.join("wal").join("00000001.wal"), b"").unwrap();
    {
        open_at(&data_dir).put(b"b", b"2").unwrap();
    }
    assert!(std::fs::metadata(last_segment(&data_dir)).unwrap().len() > 0);
    append_tail(&data_dir, &sample_record_bytes()[..10]);
    {
        let db = open_at(&data_dir);
        assert_eq!(db.get(b"b").unwrap(), Some(b"2".to_vec()));
        db.put(b"c", b"3").unwrap();
    }
    let db = open_at(&data_dir);
    for (key, value) in [(b"a", b"1"), (b"b", b"2"), (b"c", b"3")] {
        assert_eq!(
            db.get(key).unwrap(),
            Some(value.to_vec()),
            "commit {} lost",
            String::from_utf8_lossy(key)
        );
    }
}

/// Goal: repeated tears. Method: commit a; tear; reopen; commit b; tear
/// again; reopen; commit c; reopen. All three must be visible.
#[test]
fn torn_tail_two_rounds() {
    let (_dir, data_dir) = new_data_dir();
    {
        open_at(&data_dir).put(b"a", b"1").unwrap();
    }
    append_tail(&data_dir, &sample_record_bytes()[..10]);
    {
        open_at(&data_dir).put(b"b", b"2").unwrap();
    }
    append_tail(&data_dir, &[0u8; 7]);
    {
        open_at(&data_dir).put(b"c", b"3").unwrap();
    }
    let db = open_at(&data_dir);
    for (key, value) in [(b"a", b"1"), (b"b", b"2"), (b"c", b"3")] {
        assert_eq!(
            db.get(key).unwrap(),
            Some(value.to_vec()),
            "commit {} lost",
            String::from_utf8_lossy(key)
        );
    }
}

/// Byte offset of the start of every record in `path`.
fn record_offsets(path: &std::path::Path) -> Vec<usize> {
    let data = std::fs::read(path).unwrap();
    let mut offsets = Vec::new();
    let mut at = 0;
    while at < data.len() {
        let (_, consumed) = interchangedb::wal::LogRecord::decode(&data[at..]).unwrap();
        offsets.push(at);
        at += consumed;
    }
    offsets
}

/// Build a last segment holding commits a, b, c with the first record of
/// the middle commit corrupted. Returns the path and the corrupted bytes.
fn corrupt_middle_of_last_segment(data_dir: &std::path::Path) -> (std::path::PathBuf, Vec<u8>) {
    {
        let db = open_at(data_dir);
        db.put(b"a", b"1").unwrap();
        db.put(b"b", b"2").unwrap();
        db.put(b"c", b"3").unwrap();
    }
    let path = last_segment(data_dir);
    let offsets = record_offsets(&path);
    let mut data = std::fs::read(&path).unwrap();
    data[offsets[offsets.len() / 3 + 1] + 6] ^= 0xFF; // inside record, past length field
    std::fs::write(&path, &data).unwrap();
    (path, data)
}

fn try_open_at(data_dir: &std::path::Path) -> Result<Db, String> {
    Database::open(data_dir, LsmEngine::new(&data_dir.join("lsm")).unwrap())
        .map_err(|e| e.to_string())
}

/// Negative space. Goal: corruption in the MIDDLE of the last segment, with
/// valid records behind it, is not a torn tail: open must fail loudly.
/// Method: commit a, b, c; corrupt b's first record; reopen. Q-55 contract
/// (owner-approved): open returns the corruption error, which says the log
/// is unchanged and that no override exists yet (Q-59). Valid records follow
/// the bad one, so it is refused. Before Q-55 open succeeded
/// and b and c vanished silently.
#[test]
fn torn_tail_midlog_corruption_last_segment_errors() {
    let (_dir, data_dir) = new_data_dir();
    corrupt_middle_of_last_segment(&data_dir);
    let error = try_open_at(&data_dir)
        .err()
        .expect("corrupt middle must not open");
    assert!(error.contains("Q-59"), "unexpected error: {error}");
}

/// Negative space. Goal: the failed open above must not repair anything: the
/// valid records behind the corruption stay on disk. Method: same setup;
/// attempt to open; the segment file must be byte-identical afterwards.
#[test]
fn torn_tail_midlog_corruption_keeps_bytes() {
    let (_dir, data_dir) = new_data_dir();
    let (path, data) = corrupt_middle_of_last_segment(&data_dir);
    assert!(try_open_at(&data_dir).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), data, "segment bytes changed");
}

/// Negative space. Goal: corruption in the middle PLUS a torn tail is still
/// corruption: the tear must not make the open truncate valid records.
/// Method: corrupt b as above, then append a torn partial record; open must
/// fail and the file stay byte-identical.
#[test]
fn torn_tail_midlog_corruption_then_torn_tail_errors() {
    let (_dir, data_dir) = new_data_dir();
    let (path, _) = corrupt_middle_of_last_segment(&data_dir);
    append_tail(&data_dir, &sample_record_bytes()[..10]);
    let data = std::fs::read(&path).unwrap();
    assert!(try_open_at(&data_dir).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), data, "segment bytes changed");
}

/// Goal: a torn tail whose garbage holds a byte-for-byte copy of an OLDER
/// valid record (LSN not above the last valid one) is still a torn tail and
/// is truncated, not reported as corruption. Method: commit a, b; append 5
/// bytes of 0xAB (invalid length field) then a copy of the first record in
/// the file; reopen, commit c, reopen; a, b, c visible.
#[test]
fn torn_tail_garbage_with_older_record_copy_truncates() {
    let (_dir, data_dir) = new_data_dir();
    {
        let db = open_at(&data_dir);
        db.put(b"a", b"1").unwrap();
        db.put(b"b", b"2").unwrap();
    }
    let path = last_segment(&data_dir);
    let data = std::fs::read(&path).unwrap();
    let (_, first_len) = interchangedb::wal::LogRecord::decode(&data).unwrap();
    let mut tail = vec![0xABu8; 5];
    tail.extend_from_slice(&data[..first_len]);
    append_tail(&data_dir, &tail);
    {
        open_at(&data_dir).put(b"c", b"3").unwrap();
    }
    let db = open_at(&data_dir);
    for (key, value) in [(b"a", b"1"), (b"b", b"2"), (b"c", b"3")] {
        assert_eq!(db.get(key).unwrap(), Some(value.to_vec()));
    }
}

/// Negative space. Goal: corruption in a NON-last segment is an error, not a
/// silent skip. Method: commit a; add segment 1 holding commit b; flip a byte
/// in segment 0; open must return Err. PINNED CURRENT BEHAVIOR
/// (reader.rs: non-last segment invalid record yields StorageCorrupted).
#[test]
fn torn_tail_midlog_corruption_earlier_segment_errors() {
    let (_dir, data_dir) = new_data_dir();
    {
        open_at(&data_dir).put(b"a", b"1").unwrap();
    }
    std::fs::write(data_dir.join("wal").join("00000001.wal"), b"").unwrap();
    {
        open_at(&data_dir).put(b"b", b"2").unwrap();
    }
    let first = data_dir.join("wal").join("00000000.wal");
    let mut data = std::fs::read(&first).unwrap();
    data[6] ^= 0xFF;
    std::fs::write(&first, &data).unwrap();

    let result = Database::open(&data_dir, LsmEngine::new(&data_dir.join("lsm")).unwrap());
    assert!(result.is_err(), "corrupt earlier segment must not open");
}

// ---------------------------------------------------------------------------
// Multi-op crash recovery
// ---------------------------------------------------------------------------

#[test]
fn multi_op_crash_recovery() {
    let dir = tempdir().unwrap();
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let lsm_dir = data_dir.join("lsm");

    // Phase 1: Many operations.
    {
        let engine = LsmEngine::new(&lsm_dir).unwrap();
        let db = Database::open(&data_dir, engine).unwrap();

        for i in 0u16..100 {
            db.put(&i.to_be_bytes(), &(i * 10).to_be_bytes()).unwrap();
        }
        // Delete even keys.
        for i in (0u16..100).step_by(2) {
            db.delete(&i.to_be_bytes()).unwrap();
        }
        // No flush — simulate crash.
    }

    // Phase 2: Recover and verify.
    {
        let engine = LsmEngine::new(&lsm_dir).unwrap();
        let db = Database::open(&data_dir, engine).unwrap();

        // Odd keys should be present.
        for i in (1u16..100).step_by(2) {
            let val = db.get(&i.to_be_bytes()).unwrap();
            assert_eq!(
                val,
                Some((i * 10).to_be_bytes().to_vec()),
                "key {} missing",
                i
            );
        }

        // Even keys should be deleted.
        for i in (0u16..100).step_by(2) {
            let val = db.get(&i.to_be_bytes()).unwrap();
            assert_eq!(val, None, "key {} should be deleted", i);
        }
    }
}

// ===========================================================================
// Checkpointing tests
// ===========================================================================

#[test]
fn checkpoint_and_crash_recovery() {
    let dir = tempdir().unwrap();
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let lsm_dir = data_dir.join("lsm");

    // Phase 1: Write data, checkpoint, write more data.
    {
        let engine = LsmEngine::new(&lsm_dir).unwrap();
        let db = Database::open(&data_dir, engine).unwrap();

        db.put(b"pre1", b"a").unwrap();
        db.put(b"pre2", b"b").unwrap();

        db.checkpoint().unwrap();

        db.put(b"post1", b"c").unwrap();
        db.put(b"post2", b"d").unwrap();
        // No flush — simulate crash.
    }

    // Phase 2: Recover — all data should be present.
    // Recovery replays from the checkpoint, which is after pre1/pre2 were flushed.
    // post1/post2 are in the WAL after the checkpoint and will be replayed.
    {
        let engine = LsmEngine::new(&lsm_dir).unwrap();
        let db = Database::open(&data_dir, engine).unwrap();

        assert_eq!(db.get(b"pre1").unwrap(), Some(b"a".to_vec()));
        assert_eq!(db.get(b"pre2").unwrap(), Some(b"b".to_vec()));
        assert_eq!(db.get(b"post1").unwrap(), Some(b"c".to_vec()));
        assert_eq!(db.get(b"post2").unwrap(), Some(b"d".to_vec()));
    }
}

#[test]
fn checkpoint_deletes_old_segments() {
    let dir = tempdir().unwrap();
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let lsm_dir = data_dir.join("lsm");
    let wal_dir = data_dir.join("wal");

    {
        let engine = LsmEngine::new(&lsm_dir).unwrap();
        let db = Database::open(&data_dir, engine).unwrap();

        // Write enough data to create multiple segments.
        // We'll write many records to ensure the WAL has content.
        for i in 0..50 {
            let key = format!("key{:04}", i);
            let val = format!("val{:04}", i);
            db.put(key.as_bytes(), val.as_bytes()).unwrap();
        }

        let segments_before = interchangedb::wal::segment::list_segments(&wal_dir).unwrap();
        let segment_count_before = segments_before.len();

        db.checkpoint().unwrap();

        let segments_after = interchangedb::wal::segment::list_segments(&wal_dir).unwrap();

        // After checkpoint, we should have at most the same number of segments
        // (likely fewer if some were truncated, but at minimum the active segment).
        assert!(
            !segments_after.is_empty(),
            "Should have at least the active segment"
        );
        assert!(
            segments_after.len() <= segment_count_before,
            "Segments should not increase after checkpoint"
        );
    }
}

#[test]
fn multiple_checkpoints() {
    let dir = tempdir().unwrap();
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let lsm_dir = data_dir.join("lsm");

    {
        let engine = LsmEngine::new(&lsm_dir).unwrap();
        let db = Database::open(&data_dir, engine).unwrap();

        db.put(b"k1", b"v1").unwrap();
        db.checkpoint().unwrap();

        db.put(b"k2", b"v2").unwrap();
        db.checkpoint().unwrap();

        db.put(b"k3", b"v3").unwrap();
        // No checkpoint for k3 — simulate crash.
    }

    // Recover — all data should be present.
    {
        let engine = LsmEngine::new(&lsm_dir).unwrap();
        let db = Database::open(&data_dir, engine).unwrap();

        assert_eq!(db.get(b"k1").unwrap(), Some(b"v1".to_vec()));
        assert_eq!(db.get(b"k2").unwrap(), Some(b"v2".to_vec()));
        assert_eq!(db.get(b"k3").unwrap(), Some(b"v3".to_vec()));
    }
}

#[test]
fn checkpoint_with_no_prior_ops() {
    let dir = tempdir().unwrap();
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let lsm_dir = data_dir.join("lsm");

    let engine = LsmEngine::new(&lsm_dir).unwrap();
    let db = Database::open(&data_dir, engine).unwrap();

    // Checkpoint on empty database — should not error.
    db.checkpoint().unwrap();

    assert_eq!(db.status().keys, 0);
}

#[test]
fn recovery_without_checkpoint_full_replay() {
    let dir = tempdir().unwrap();
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let lsm_dir = data_dir.join("lsm");

    // Phase 1: Write without any checkpoint.
    {
        let engine = LsmEngine::new(&lsm_dir).unwrap();
        let db = Database::open(&data_dir, engine).unwrap();
        db.put(b"a", b"1").unwrap();
        db.put(b"b", b"2").unwrap();
        db.put(b"c", b"3").unwrap();
    }

    // Phase 2: Recover — should do full replay from LSN 0.
    {
        let engine = LsmEngine::new(&lsm_dir).unwrap();
        let db = Database::open(&data_dir, engine).unwrap();
        assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()));
        assert_eq!(db.get(b"b").unwrap(), Some(b"2".to_vec()));
        assert_eq!(db.get(b"c").unwrap(), Some(b"3".to_vec()));
    }
}

// ---------------------------------------------------------------------------
// SyncMode seam (test tiers T2). HOW: the seam's contract is that `NoSync`
// changes exactly one thing — whether the sync syscall is issued — so we
// assert both sides of it: the syscall count diverges (positive vs zero)
// while results and clean-shutdown recovery are identical.
// ---------------------------------------------------------------------------

#[test]
fn sync_mode_durable_counts_fsyncs_nosync_counts_zero() {
    let run = |mode: SyncMode| {
        let dir = tempdir().unwrap();
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let engine = LsmEngine::new(&data_dir.join("lsm")).unwrap();
        let db = Database::open_with_sync_mode(&data_dir, engine, mode).unwrap();
        for i in 0..20u8 {
            db.put(&[i], &[i, i]).unwrap();
        }
        let reads: Vec<_> = (0..20u8).map(|i| db.get(&[i]).unwrap()).collect();
        (db.wal_fsync_count(), reads)
    };

    let (durable_fsyncs, durable_reads) = run(SyncMode::Durable);
    let (nosync_fsyncs, nosync_reads) = run(SyncMode::NoSync);

    assert!(
        durable_fsyncs >= 1,
        "Durable must issue sync syscalls (got {durable_fsyncs})"
    );
    assert_eq!(nosync_fsyncs, 0, "NoSync must never issue the syscall");
    assert_eq!(
        durable_reads, nosync_reads,
        "results must be mode-independent"
    );
}

#[test]
fn nosync_data_survives_clean_reopen() {
    let dir = tempdir().unwrap();
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let lsm_dir = data_dir.join("lsm");

    // Phase 1: write under NoSync, then clean shutdown (drop flushes the
    // buffered WAL bytes to the OS; no sync syscall ever runs).
    {
        let engine = LsmEngine::new(&lsm_dir).unwrap();
        let db = Database::open_with_sync_mode(&data_dir, engine, SyncMode::NoSync).unwrap();
        db.put(b"k1", b"v1").unwrap();
        db.put(b"k2", b"v2").unwrap();
        db.delete(b"k1").unwrap();
        assert_eq!(db.wal_fsync_count(), 0);
    }

    // Phase 2: reopen fully Durable — recovery must replay the NoSync-era
    // records identically (the WAL content is mode-independent).
    {
        let engine = LsmEngine::new(&lsm_dir).unwrap();
        let db = Database::open(&data_dir, engine).unwrap();
        assert_eq!(db.get(b"k1").unwrap(), None);
        assert_eq!(db.get(b"k2").unwrap(), Some(b"v2".to_vec()));
    }
}

// ---------------------------------------------------------------------------
// Q-53, verification path 5 (crash recovery). A new segment's directory entry
// is lost on power cut unless the WAL directory is fsynced. There is no
// file-system seam to drop unsynced entries, so HOW: we count directory
// fsyncs on the writer. This proves the call happens (one per segment
// creation, one per rotation, none under NoSync), not the crash behavior.
// Rotation is driven by real 60 KB records across the 16 MB segment limit;
// no record is ever synced, so the only fsyncs are the directory ones.
// ---------------------------------------------------------------------------

fn append_until_segments(writer: &mut WalWriter, wal_dir: &std::path::Path, want: usize) {
    let value = vec![7u8; 60_000];
    // 16 MB / ~60 KB is ~280 records per segment; bound the loop at 3x that.
    for i in 0..(want * 840) {
        let mut record = LogRecord::put(i.to_le_bytes().to_vec(), value.clone());
        writer.append(&mut record).unwrap();
        if std::fs::read_dir(wal_dir).unwrap().count() >= want {
            return;
        }
    }
    panic!("never reached {want} segments");
}

/// The open-time syncs are a multiset: their order is not part of the
/// contract. `synced` must start with `open_time` in any order, then continue
/// with exactly `after`, in order.
fn assert_syncs(
    synced: &[std::path::PathBuf],
    open_time: &[&std::path::PathBuf],
    after: &[&std::path::PathBuf],
) {
    assert_eq!(synced.len(), open_time.len() + after.len(), "{synced:?}");
    let mut actual: Vec<_> = synced[..open_time.len()].iter().collect();
    let mut expected = open_time.to_vec();
    actual.sort();
    expected.sort();
    assert_eq!(actual, expected, "open-time syncs");
    let rest: Vec<_> = synced[open_time.len()..].iter().collect();
    assert_eq!(rest, after, "syncs after open");
}

#[test]
fn q53_wal_directory_is_synced_on_segment_creation_and_rotation() {
    let dir = tempdir().unwrap();
    // The WAL sits at `<data directory>/wal`: the data directory `t` and its
    // parent `g` are named by canonical path; the WAL directory `w` is named
    // exactly as the caller gave it.
    let t = dir.path().canonicalize().unwrap();
    let g = t.parent().unwrap().to_path_buf();
    let w = dir.path().join("wal");

    // Fresh create: the data directory's parent, the data directory, the WAL
    // directory, and the first segment's entry (the WAL directory again).
    let mut writer = WalWriter::create(&w).unwrap();
    assert_syncs(writer.dir_sync_paths(), &[&g, &t, &w, &w], &[]);

    // Each rotation syncs the WAL directory once, after creating the segment.
    append_until_segments(&mut writer, &w, 3);
    assert_syncs(writer.dir_sync_paths(), &[&g, &t, &w, &w], &[&w, &w]);
    drop(writer);

    // Every Durable open syncs all three, even when it created nothing (a
    // crash may have lost an earlier sync).
    let reopened = WalWriter::open(&w).unwrap();
    assert_syncs(reopened.dir_sync_paths(), &[&g, &t, &w], &[]);

    // Opening an empty WAL creates the first segment: the returned writer
    // reports every sync of that open, not only the segment's. The path goes
    // through `..`: the holder directory is canonical (`t`), the WAL directory
    // is as given.
    let fresh = t.join("elsewhere").join("..").join("fresh");
    let fresh_open = WalWriter::open(&fresh).unwrap();
    assert_syncs(fresh_open.dir_sync_paths(), &[&g, &t, &fresh, &fresh], &[]);
}

/// A WAL directory that is a symbolic link: the directory holding the link
/// (`t`) and its parent are synced, not the link target's parent.
#[cfg(unix)]
#[test]
fn q53_symlinked_wal_directory_syncs_the_directory_holding_the_link() {
    let dir = tempdir().unwrap();
    let t = dir.path().canonicalize().unwrap();
    let g = t.parent().unwrap().to_path_buf();
    let target = t.join("other").join("target");
    std::fs::create_dir_all(&target).unwrap();
    let link = t.join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    let writer = WalWriter::create(&link).unwrap();
    assert_syncs(writer.dir_sync_paths(), &[&g, &t, &link, &link], &[]);
    assert!(
        !writer.dir_sync_paths().contains(&t.join("other")),
        "the link target's parent is not ours to sync"
    );
    // The segment is in the target: the link was used as given.
    assert!(target.join("00000000.wal").exists());
}

/// `create` on a WAL directory that already holds a segment returns an error
/// naming it, and leaves the existing segment's bytes unchanged.
#[test]
fn q53_create_on_an_existing_wal_returns_an_error_and_keeps_the_segment() {
    let dir = tempdir().unwrap();
    let wal_dir = dir.path().join("wal");
    let mut writer = WalWriter::create(&wal_dir).unwrap();
    writer
        .append(&mut LogRecord::put(b"k".to_vec(), b"v".to_vec()))
        .unwrap();
    writer.sync().unwrap();
    drop(writer);
    let segment = wal_dir.join("00000000.wal");
    let before = std::fs::read(&segment).unwrap();
    assert!(!before.is_empty());

    let error = WalWriter::create_with_sync_mode(&wal_dir, SyncMode::NoSync)
        .err()
        .expect("create must fail");
    assert!(
        error.to_string().contains("00000000.wal"),
        "the error must name the path: {error}"
    );
    assert_eq!(std::fs::read(&segment).unwrap(), before);
}

/// A dangling symbolic link at the first segment's name: discovery skips it,
/// so the open tries to create the segment. Creation must fail with an error
/// and must not create anything at the link's target.
#[cfg(unix)]
#[test]
fn q53_open_refuses_a_dangling_link_at_the_segment_name() {
    let dir = tempdir().unwrap();
    let wal_dir = dir.path().join("wal");
    std::fs::create_dir_all(&wal_dir).unwrap();
    let target = dir.path().join("nowhere");
    let link = wal_dir.join("00000000.wal");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    let error = WalWriter::open(&wal_dir).err().expect("open must fail");
    assert!(
        error.to_string().contains("00000000.wal"),
        "the error must name the path: {error}"
    );
    assert!(!target.exists(), "creation followed the link");
}

#[test]
fn q53_nosync_wal_never_syncs_the_directory() {
    let dir = tempdir().unwrap();
    let wal_dir = dir.path().join("wal");

    let mut writer = WalWriter::create_with_sync_mode(&wal_dir, SyncMode::NoSync).unwrap();
    append_until_segments(&mut writer, &wal_dir, 2);
    assert!(
        writer.dir_sync_paths().is_empty(),
        "NoSync must issue no sync syscall"
    );
}
