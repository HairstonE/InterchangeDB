//! WAL writer — appends log records to segment files with fsync durability.
//!
//! The writer manages segment rotation: when the active segment exceeds
//! `max_segment_size`, it is closed and a new segment is opened.
//! LSNs are assigned monotonically starting from 0.

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::PathBuf;

use crate::common::{Error, Result};
use crate::wal::segment::{self, DEFAULT_MAX_SEGMENT_SIZE, MAX_SEGMENTS};
use crate::wal::{LogRecord, Lsn};

/// WAL writer — appends records to the active segment file.
pub struct WalWriter {
    wal_dir: PathBuf,
    active_writer: BufWriter<File>,
    active_segment_id: u64,
    active_segment_size: u64,
    next_lsn: Lsn,
    max_segment_size: u64,
    /// Failpoint (Q-54): the next rotation fsync reports failure instead of
    /// its real result. One-shot.
    fail_next_rotation_sync: bool,
}

impl WalWriter {
    /// Create a new WAL from scratch in an empty directory.
    ///
    /// The directory is created if it does not exist. Panics if the directory
    /// already contains segment files.
    pub fn create(wal_dir: &std::path::Path) -> Result<Self> {
        std::fs::create_dir_all(wal_dir)?;

        let existing = segment::list_segments(wal_dir)?;
        assert!(
            existing.is_empty(),
            "WalWriter::create called on non-empty WAL directory"
        );

        let segment_id = 0u64;
        let path = wal_dir.join(segment::segment_filename(segment_id));
        let file = File::create(&path)?;
        let writer = BufWriter::new(file);

        Ok(Self {
            wal_dir: wal_dir.to_path_buf(),
            active_writer: writer,
            active_segment_id: segment_id,
            active_segment_size: 0,
            next_lsn: Lsn::new(0),
            max_segment_size: DEFAULT_MAX_SEGMENT_SIZE,
            fail_next_rotation_sync: false,
        })
    }

    /// Resume an existing WAL from disk.
    ///
    /// Scans the last segment to find the highest LSN so that new records
    /// continue the sequence. If no segments exist, creates a fresh WAL.
    pub fn open(wal_dir: &std::path::Path) -> Result<Self> {
        std::fs::create_dir_all(wal_dir)?;

        let segments = segment::list_segments(wal_dir)?;
        if segments.is_empty() {
            return Self::create(wal_dir);
        }

        // NOTE (Q-55): validate the whole log, read-only, before anything
        // else, on every open, so a direct caller cannot append behind damage
        // in an earlier segment. The pass goes through the reader: it refuses
        // (error, nothing changed) on damage in an earlier segment, on LSN
        // disorder across segments, and, through `check_torn_tail`, on damage
        // in the last segment that is not a torn tail. It has no record-count
        // limit (a long retained log must still open); it is bounded by the
        // bytes in the segment files. Cost: one sequential read of the log,
        // measured at 2.8 ms for a small clean log and about 110 ms per 64 MB.
        // `Wal::open` then reads the log a second time in checkpoint
        // discovery. Follow-up, not built: share one pass between the two.
        for record in crate::wal::WalReader::open(wal_dir)?.scan_for_validation() {
            record?;
        }

        // NOTE (Q-55): the last segment is read ONCE, here. Every decision
        // below (is there a torn tail, where to cut, the next LSN) comes from
        // this one buffer, and the buffer is classified by `check_torn_tail`
        // before anything is cut. The validation pass above reads the files
        // itself and only refuses; nothing the writer acts on comes from it.
        let (last_id, last_path) = segments.last().unwrap();
        let last_data = std::fs::read(last_path)?;
        let (offset, next_lsn) =
            match decide_last_segment(&last_data, *last_id, || highest_lsn_before_last(&segments))?
            {
                LastSegment::Clean { next_lsn } => (last_data.len(), next_lsn),
                LastSegment::Cut { offset, next_lsn } => (offset, next_lsn),
            };

        // NOTE (Q-55): cut a torn tail off before appending. Otherwise new
        // commits land behind the torn bytes and the reader never replays
        // them. The cut is the only write open ever makes to the log; the
        // read-only validation pass above has already refused anything that
        // is not a torn tail.
        if offset < last_data.len() {
            // Recovery is never silent about discarded bytes.
            let _ = writeln!(
                std::io::stderr(),
                "WAL recovery: segment {} cut at byte {}, {} bytes discarded",
                last_id,
                offset,
                last_data.len() - offset
            );
            let file = OpenOptions::new().write(true).open(last_path)?;
            file.set_len(offset as u64)?;
            file.sync_all()?;
            // Truncating changes no directory entry, so no directory fsync.
        }
        let segment_size = offset as u64;
        assert_eq!(segment_size, std::fs::metadata(last_path)?.len());

        // Open the last segment for append.
        let file = OpenOptions::new().append(true).open(last_path)?;
        let writer = BufWriter::new(file);

        Ok(Self {
            wal_dir: wal_dir.to_path_buf(),
            active_writer: writer,
            active_segment_id: *last_id,
            active_segment_size: segment_size,
            next_lsn,
            max_segment_size: DEFAULT_MAX_SEGMENT_SIZE,
            fail_next_rotation_sync: false,
        })
    }

    /// Append a record to the WAL, assigning it the next LSN.
    ///
    /// The record's `lsn` field is set by this method. Returns the assigned LSN.
    /// The record is buffered — call `sync()` to ensure durability.
    pub fn append(&mut self, record: &mut LogRecord) -> Result<Lsn> {
        // Assign LSN. NOTE (Q-55): `Lsn::INVALID` (u64::MAX) is reserved and
        // the reader rejects a record that carries it, so the last usable LSN
        // is u64::MAX - 1. Refuse before anything is written or changed.
        self.check_lsn_available()?;
        let lsn = self.next_lsn;
        record.lsn = lsn;
        self.next_lsn = Lsn::new(lsn.0 + 1);

        let encoded = record.encode();
        let record_size = encoded.len() as u64;

        if self.needs_rotation(record_size) {
            self.rotate_segment()?;
        }

        self.active_writer.write_all(&encoded)?;
        self.active_segment_size += record_size;

        Ok(lsn)
    }

    /// Refusal before any write: the reserved `Lsn::INVALID` is never assigned.
    /// `Wal::append` calls this first so the refusal stays a returned error
    /// while every failure after it is fatal.
    pub fn check_lsn_available(&self) -> Result<()> {
        if !self.next_lsn.is_valid() {
            return Err(Error::Io(std::io::Error::other(
                "log sequence numbers are exhausted",
            )));
        }
        Ok(())
    }

    /// Whether appending `record_size` bytes would rotate the segment. Always
    /// allows at least one record per segment.
    pub fn needs_rotation(&self, record_size: u64) -> bool {
        self.active_segment_size > 0
            && self.active_segment_size + record_size > self.max_segment_size
    }

    /// Failpoint (Q-54): make the next rotation fsync fail.
    pub fn arm_rotation_sync_failure(&mut self) {
        self.fail_next_rotation_sync = true;
    }

    /// Flush the buffer and fsync the active segment to disk.
    pub fn sync(&mut self) -> Result<()> {
        self.active_writer.flush()?;
        // `sync_data` (fdatasync on Linux) over `sync_all` (fsync): the WAL
        // only needs the appended bytes durable, not file mtime/atime.
        // POSIX fdatasync still flushes the size metadata required to read
        // the new bytes back, so durability is preserved. ~2x cheaper on
        // Linux ext4/NVMe; no worse elsewhere.
        self.active_writer.get_ref().sync_data()?;
        Ok(())
    }

    /// Push the in-memory buffer to the OS file *without* fsync. Pairs with
    /// a later `sync_data` on a cloned handle (see `active_file_clone`) so
    /// the fsync can run without the writer lock held — the basis of group
    /// commit. Returns once the bytes are in the OS page cache.
    pub fn flush_buffer(&mut self) -> Result<()> {
        self.active_writer.flush()?;
        Ok(())
    }

    /// Dup the active segment's file handle for an unlocked fsync. Called
    /// per-sync so it always targets the *current* segment across rotation.
    /// The clone is used only for `sync_data` (never written through), so
    /// it sharing the file offset with the writer is harmless.
    pub fn active_file_clone(&self) -> Result<File> {
        Ok(self.active_writer.get_ref().try_clone()?)
    }

    /// Close the active segment and open the next one.
    fn rotate_segment(&mut self) -> Result<()> {
        // Flush current segment.
        self.active_writer.flush()?;
        // fdatasync over fsync — see `sync()`. The failpoint replaces the
        // real call's result.
        let synced = self.active_writer.get_ref().sync_data();
        if std::mem::take(&mut self.fail_next_rotation_sync) {
            return Err(std::io::Error::other("injected WAL rotation fsync failure").into());
        }
        synced?;

        // Open next segment.
        let next_id = self.active_segment_id + 1;
        assert!(
            next_id < MAX_SEGMENTS,
            "WAL segment ID {} exceeds MAX_SEGMENTS {}",
            next_id,
            MAX_SEGMENTS
        );

        let path = self.wal_dir.join(segment::segment_filename(next_id));
        let file = File::create(&path)?;
        let writer = BufWriter::new(file);

        self.active_writer = writer;
        self.active_segment_id = next_id;
        self.active_segment_size = 0;

        Ok(())
    }

    /// The next LSN that will be assigned.
    pub fn next_lsn(&self) -> Lsn {
        self.next_lsn
    }

    /// The WAL directory path.
    pub fn wal_dir(&self) -> &std::path::Path {
        &self.wal_dir
    }

    /// Set the maximum segment size (for testing).
    #[cfg(test)]
    pub fn set_max_segment_size(&mut self, size: u64) {
        self.max_segment_size = size;
    }
}

/// What to do with the last segment, decided from one buffer.
#[derive(Debug, PartialEq, Eq)]
enum LastSegment {
    /// Every byte is a valid record; append after them.
    Clean { next_lsn: Lsn },
    /// A torn tail starts at `offset`; cut there, then append.
    Cut { offset: usize, next_lsn: Lsn },
}

/// Decode `data` (the whole last segment) forward, then classify the first
/// invalid record with `check_torn_tail` on the SAME buffer: torn tail gives
/// `Cut`, damage gives an error. `earlier_lsn` is only called when the buffer
/// holds no valid record. A record with `Lsn::INVALID` or an LSN that does
/// not increase is invalid at its offset, as in the reader.
fn decide_last_segment(
    data: &[u8],
    segment_id: u64,
    earlier_lsn: impl FnOnce() -> Result<Option<Lsn>>,
) -> Result<LastSegment> {
    let mut highest_lsn: Option<Lsn> = None;
    let mut offset = 0;
    while offset < data.len() {
        match LogRecord::decode(&data[offset..]) {
            Ok((record, consumed))
                if record.lsn.is_valid() && highest_lsn.is_none_or(|h| record.lsn > h) =>
            {
                highest_lsn = Some(record.lsn);
                offset += consumed;
            }
            _ => break,
        }
    }
    let last_lsn = match highest_lsn {
        Some(lsn) => Some(lsn),
        None => earlier_lsn()?,
    };
    let next_lsn = last_lsn.map_or(Lsn::new(0), |lsn| Lsn::new(lsn.0 + 1));
    if offset == data.len() {
        return Ok(LastSegment::Clean { next_lsn });
    }
    crate::wal::reader::check_torn_tail(data, offset, last_lsn, segment_id)?;
    Ok(LastSegment::Cut { offset, next_lsn })
}

/// Highest LSN in the nearest earlier segment that holds a valid record.
fn highest_lsn_before_last(segments: &[(u64, PathBuf)]) -> Result<Option<Lsn>> {
    for (_, seg_path) in segments.iter().rev().skip(1) {
        let data = std::fs::read(seg_path)?;
        let mut found_lsn: Option<Lsn> = None;
        let mut off = 0;
        while off < data.len() {
            match LogRecord::decode(&data[off..]) {
                Ok((record, consumed))
                    if record.lsn.is_valid() && found_lsn.is_none_or(|l| record.lsn > l) =>
                {
                    found_lsn = Some(record.lsn);
                    off += consumed;
                }
                _ => break,
            }
        }
        if found_lsn.is_some() {
            return Ok(found_lsn);
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wal::record::LogPayload;

    fn commit_at(lsn: u64) -> Vec<u8> {
        let mut record = LogRecord::commit(7, Lsn::INVALID, 7);
        record.lsn = Lsn::new(lsn);
        record.encode()
    }

    /// Q-55. Goal: the writer never assigns the reserved `Lsn::INVALID`.
    /// Method: a hand-built segment whose last record has LSN u64::MAX - 2;
    /// open resumes at u64::MAX - 1, which is the last usable LSN and
    /// succeeds; the next append (next LSN u64::MAX) returns an error and the
    /// file does not change.
    #[test]
    fn append_refuses_the_reserved_lsn() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("wal");
        std::fs::create_dir_all(&wal_dir).unwrap();
        let path = wal_dir.join("00000000.wal");
        std::fs::write(&path, commit_at(u64::MAX - 2)).unwrap();

        let mut writer = WalWriter::open(&wal_dir).unwrap();
        assert_eq!(writer.next_lsn(), Lsn::new(u64::MAX - 1));
        let mut last = LogRecord::commit(7, Lsn::INVALID, 7);
        assert_eq!(writer.append(&mut last).unwrap(), Lsn::new(u64::MAX - 1));
        writer.sync().unwrap();
        let size = std::fs::metadata(&path).unwrap().len();

        let mut refused = LogRecord::commit(7, Lsn::INVALID, 7);
        assert!(writer.append(&mut refused).is_err());
        assert_eq!(refused.lsn, Lsn::INVALID, "record was assigned an LSN");
        writer.sync().unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), size);
    }

    /// Q-55. Goal: the cut decision is made from one buffer, with the torn
    /// tail classified on that buffer. Method: `decide_last_segment` on a
    /// clean buffer (Clean), a torn buffer (Cut at the end of the valid
    /// records), a full-length record with a wrong CRC (error), and an empty
    /// buffer (next LSN from the earlier-segment closure).
    #[test]
    fn decide_last_segment_clean_torn_damaged_empty() {
        let mut clean = commit_at(0);
        clean.extend_from_slice(&commit_at(1));
        assert_eq!(
            decide_last_segment(&clean, 0, || Ok(None)).unwrap(),
            LastSegment::Clean {
                next_lsn: Lsn::new(2)
            }
        );

        let mut torn = clean.clone();
        torn.extend_from_slice(&commit_at(2)[..10]);
        assert_eq!(
            decide_last_segment(&torn, 0, || Ok(None)).unwrap(),
            LastSegment::Cut {
                offset: clean.len(),
                next_lsn: Lsn::new(2)
            }
        );

        let mut damaged = clean.clone();
        let mut bad = commit_at(2);
        *bad.last_mut().unwrap() ^= 0xFF;
        damaged.extend_from_slice(&bad);
        assert!(decide_last_segment(&damaged, 0, || Ok(None)).is_err());

        assert_eq!(
            decide_last_segment(&[], 1, || Ok(Some(Lsn::new(41)))).unwrap(),
            LastSegment::Clean {
                next_lsn: Lsn::new(42)
            }
        );
    }

    #[test]
    fn create_and_append() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("wal");

        let mut writer = WalWriter::create(&wal_dir).unwrap();

        let mut r1 = LogRecord::put(b"key1".to_vec(), b"val1".to_vec());
        let lsn1 = writer.append(&mut r1).unwrap();
        assert_eq!(lsn1, Lsn::new(0));
        assert_eq!(r1.lsn, Lsn::new(0));

        let mut r2 = LogRecord::delete(b"key2".to_vec());
        let lsn2 = writer.append(&mut r2).unwrap();
        assert_eq!(lsn2, Lsn::new(1));

        writer.sync().unwrap();

        // Verify the segment file exists and has data.
        let segments = segment::list_segments(&wal_dir).unwrap();
        assert_eq!(segments.len(), 1);
        assert!(std::fs::metadata(&segments[0].1).unwrap().len() > 0);
    }

    #[test]
    fn lsn_monotonicity() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("wal");
        let mut writer = WalWriter::create(&wal_dir).unwrap();

        let mut prev_lsn = None;
        for i in 0..100 {
            let mut record = LogRecord::put(
                format!("key{}", i).into_bytes(),
                format!("val{}", i).into_bytes(),
            );
            let lsn = writer.append(&mut record).unwrap();

            if let Some(prev) = prev_lsn {
                assert!(lsn > prev, "LSN must be monotonically increasing");
            }
            prev_lsn = Some(lsn);
        }
        writer.sync().unwrap();
    }

    #[test]
    fn segment_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("wal");
        let mut writer = WalWriter::create(&wal_dir).unwrap();

        // Set a tiny segment size to force rotation.
        writer.set_max_segment_size(100);

        // Write enough records to cause multiple rotations.
        for i in 0..20 {
            let mut record = LogRecord::put(
                format!("key{:04}", i).into_bytes(),
                format!("value{:04}", i).into_bytes(),
            );
            writer.append(&mut record).unwrap();
        }
        writer.sync().unwrap();

        let segments = segment::list_segments(&wal_dir).unwrap();
        assert!(
            segments.len() > 1,
            "Expected multiple segments, got {}",
            segments.len()
        );

        // Segment IDs should be consecutive.
        for (i, (id, _)) in segments.iter().enumerate() {
            assert_eq!(*id, i as u64);
        }
    }

    #[test]
    fn reopen_continues_lsn() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("wal");

        // Write some records.
        {
            let mut writer = WalWriter::create(&wal_dir).unwrap();
            for _ in 0..5 {
                let mut record = LogRecord::put(b"k".to_vec(), b"v".to_vec());
                writer.append(&mut record).unwrap();
            }
            writer.sync().unwrap();
        }

        // Reopen and verify LSN continues.
        {
            let mut writer = WalWriter::open(&wal_dir).unwrap();
            assert_eq!(writer.next_lsn(), Lsn::new(5));

            let mut record = LogRecord::put(b"k2".to_vec(), b"v2".to_vec());
            let lsn = writer.append(&mut record).unwrap();
            assert_eq!(lsn, Lsn::new(5));
            writer.sync().unwrap();
        }
    }

    #[test]
    fn append_then_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("wal");

        let mut writer = WalWriter::create(&wal_dir).unwrap();

        let mut r1 = LogRecord::put(b"hello".to_vec(), b"world".to_vec());
        writer.append(&mut r1).unwrap();

        let mut r2 = LogRecord::delete(b"goodbye".to_vec());
        writer.append(&mut r2).unwrap();

        writer.sync().unwrap();

        // Read the segment file and decode records.
        let segments = segment::list_segments(&wal_dir).unwrap();
        let data = std::fs::read(&segments[0].1).unwrap();

        let (decoded1, consumed) = LogRecord::decode(&data).unwrap();
        assert_eq!(decoded1.lsn, Lsn::new(0));
        assert_eq!(
            decoded1.payload,
            LogPayload::Put {
                key: b"hello".to_vec(),
                value: b"world".to_vec(),
            }
        );

        let (decoded2, _) = LogRecord::decode(&data[consumed..]).unwrap();
        assert_eq!(decoded2.lsn, Lsn::new(1));
        assert_eq!(
            decoded2.payload,
            LogPayload::Delete {
                key: b"goodbye".to_vec(),
            }
        );
    }

    #[test]
    fn multi_segment_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("wal");

        // Write across multiple segments.
        {
            let mut writer = WalWriter::create(&wal_dir).unwrap();
            writer.set_max_segment_size(100);

            for i in 0..20 {
                let mut record = LogRecord::put(format!("key{:04}", i).into_bytes(), b"v".to_vec());
                writer.append(&mut record).unwrap();
            }
            writer.sync().unwrap();

            let segments = segment::list_segments(&wal_dir).unwrap();
            assert!(segments.len() > 1);
        }

        // Reopen and continue.
        {
            let mut writer = WalWriter::open(&wal_dir).unwrap();
            assert_eq!(writer.next_lsn(), Lsn::new(20));

            let mut record = LogRecord::put(b"new".to_vec(), b"v".to_vec());
            let lsn = writer.append(&mut record).unwrap();
            assert_eq!(lsn, Lsn::new(20));
            writer.sync().unwrap();
        }
    }
}
