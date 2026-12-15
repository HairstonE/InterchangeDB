//! WAL reader — scans log records across segments for recovery.
//!
//! The reader lazily iterates through segment files, decoding records
//! one at a time. Truncated tails on the *last* segment are treated as
//! the crash boundary (not an error). Truncation on earlier segments
//! is corruption.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::common::fs::{FileSystem, RealFs};
use crate::common::{Error, Result};
use crate::wal::record::{HEADER_SIZE, MAX_RECORD_SIZE, MIN_RECORD_SIZE};
use crate::wal::segment;
use crate::wal::{LogRecord, Lsn};

/// Upper bound on records during recovery to prevent infinite loops.
const MAX_RECOVERY_RECORDS: u64 = 100_000_000;

/// Upper bound on bytes passed to the CRC while classifying a bad tail.
const TAIL_SCAN_CRC_BYTES_MAX: u64 = 4 * segment::DEFAULT_MAX_SEGMENT_SIZE;

/// What the bytes at the first invalid record of the last segment are.
enum TailKind {
    /// The write stopped inside the record, or nothing valid follows garbage.
    Torn,
    /// Damage to the log; the string says what was seen.
    Damaged(String),
}

/// Decide whether the invalid record at `bad_offset` in the last segment is a
/// torn tail (`Ok`) or damage in the log (`Err`).
///
/// NOTE (Q-55): the rule, in this order. When in doubt it refuses; a false
/// refusal loses no data (open fails, the log is left unchanged).
/// 1. Fewer bytes than one header (29) remain: torn tail, nothing can follow.
/// 2. The length field at `bad_offset` is in range and the whole extent lies
///    inside the file (the type byte is not looked at): a full-length record
///    that does not validate is damage; refuse at once, no scan. File systems
///    that order data before the size update (ext4 ordered, XFS) do not
///    expose a full-length record with unwritten blocks inside the file size.
/// 3. Otherwise scan the rest of the file, header-first, for a CRC-valid
///    record whose LSN is not `Lsn::INVALID` and is above `last_lsn` (any
///    valid LSN when there is no earlier valid record). Found: damage. There
///    is no upper bound on the LSN: failed appends consume LSNs and a pruned
///    log starts at a high LSN. The checksum work of the scan is bounded by
///    `TAIL_SCAN_CRC_BYTES_MAX`; reaching it refuses the tail as unclassified.
/// 4. Nothing found: torn tail.
///
/// Damage confined to the final record that makes it look incomplete is cut
/// as a torn tail, because the format has no header checksum (Q-62). One
/// process opens a data directory at a time (Q-63).
///
/// Accepted false refusals, all in the safe direction (the way out is the
/// operator override, Q-59): a torn record whose value holds a CRC-valid
/// record with a higher LSN, garbage whose length field happens to fit, and
/// a tail the scan cannot classify within its work bound.
///
/// The reader and the writer both call this, so one rule decides. The scan
/// costs segment size times a 13-byte header filter, plus a CRC per offset
/// whose header passes the filter, up to the work bound. Segment files only
/// grow by append (`File::create`, no preallocation or reuse) and a torn tail
/// is cut before new appends, so stale bytes past the logical end do not
/// exist.
pub(crate) fn check_torn_tail(
    data: &[u8],
    bad_offset: usize,
    last_lsn: Option<Lsn>,
    segment_id: u64,
) -> Result<()> {
    check_torn_tail_bounded(
        data,
        bad_offset,
        last_lsn,
        segment_id,
        TAIL_SCAN_CRC_BYTES_MAX,
    )
}

/// Largest valid segment file: the size limit plus one maximum record.
const SEGMENT_BYTES_MAX: u64 = segment::DEFAULT_MAX_SEGMENT_SIZE + MAX_RECORD_SIZE as u64;

fn oversized_segment_error(segment_id: u64, size: u64) -> Error {
    Error::StorageCorrupted(format!(
        "WAL segment {} is {} bytes, above the {} byte limit",
        segment_id, size, SEGMENT_BYTES_MAX
    ))
}

/// [`check_torn_tail`] with the checksum work bound as a parameter, so a test
/// can lower it. The bound is hit when the running total of checksummed bytes
/// REACHES it (equal counts), and a hit refuses.
fn check_torn_tail_bounded(
    data: &[u8],
    bad_offset: usize,
    last_lsn: Option<Lsn>,
    segment_id: u64,
    crc_bytes_max: u64,
) -> Result<()> {
    assert!(bad_offset < data.len());
    if data.len() as u64 > SEGMENT_BYTES_MAX {
        return Err(oversized_segment_error(segment_id, data.len() as u64));
    }
    match classify_tail(data, bad_offset, last_lsn, crc_bytes_max) {
        TailKind::Torn => Ok(()),
        TailKind::Damaged(detail) => Err(Error::StorageCorrupted(format!(
            "WAL corruption in segment {} at byte {} (last valid LSN {}): {}. The log is left \
             unchanged; an operator override is not built yet (Q-59)",
            segment_id,
            bad_offset,
            last_lsn.map_or("none".to_string(), |lsn| lsn.0.to_string()),
            detail
        ))),
    }
}

fn classify_tail(
    data: &[u8],
    bad_offset: usize,
    last_lsn: Option<Lsn>,
    crc_bytes_max: u64,
) -> TailKind {
    let tail = &data[bad_offset..];
    if tail.len() < HEADER_SIZE {
        return TailKind::Torn;
    }
    let length = u32::from_le_bytes(tail[0..4].try_into().unwrap()) as usize;
    if (MIN_RECORD_SIZE..=MAX_RECORD_SIZE as usize).contains(&length) && length <= tail.len() {
        return TailKind::Damaged(format!(
            "a complete record of {} bytes fails its check",
            length
        ));
    }
    match find_later_record(data, bad_offset, last_lsn, crc_bytes_max) {
        LaterRecord::Found(lsn) => TailKind::Damaged(format!(
            "a valid record with LSN {} follows the invalid one",
            lsn.0
        )),
        LaterRecord::OverBudget => TailKind::Damaged(format!(
            "the tail could not be classified within the work bound of {} checksum bytes",
            crc_bytes_max
        )),
        LaterRecord::None => TailKind::Torn,
    }
}

/// True when the CRC trailer of `record` (the whole claimed extent) matches.
fn crc_matches(record: &[u8]) -> bool {
    let (body, trailer) = record.split_at(record.len() - 4);
    crc32fast::hash(body) == u32::from_le_bytes(trailer.try_into().unwrap())
}

enum LaterRecord {
    Found(Lsn),
    None,
    OverBudget,
}

/// First CRC-valid record after `bad_offset` with a usable LSN. Returns
/// `OverBudget` as soon as the running total of checksummed bytes reaches
/// `crc_bytes_max` (equal counts as a hit; the candidate that reaches it is
/// not checked, which only refuses more).
fn find_later_record(
    data: &[u8],
    bad_offset: usize,
    last_lsn: Option<Lsn>,
    crc_bytes_max: u64,
) -> LaterRecord {
    let mut crc_bytes: u64 = 0;
    for offset in bad_offset + 1..data.len() {
        // Cheap header filter before the CRC: length field in range with the
        // extent inside the file, and a usable LSN (bytes 5..13). The type
        // byte is NOT looked at: a record with a type this version does not
        // know (written by a newer one) still counts when its checksum holds.
        // Without the filter, every offset would cost a CRC; the work bound
        // limits what the filter lets through.
        let Some(header) = data.get(offset..offset + 13) else {
            break;
        };
        let lsn = Lsn::new(u64::from_le_bytes(header[5..13].try_into().unwrap()));
        if !lsn.is_valid() || last_lsn.is_some_and(|last| lsn <= last) {
            continue;
        }
        // A record counts on header plus checksum alone: the payload need
        // not decode.
        let length = u32::from_le_bytes(header[0..4].try_into().unwrap()) as usize;
        if !(MIN_RECORD_SIZE..=MAX_RECORD_SIZE as usize).contains(&length)
            || length > data.len() - offset
        {
            continue;
        }
        crc_bytes += length as u64;
        if crc_bytes >= crc_bytes_max {
            return LaterRecord::OverBudget;
        }
        if crc_matches(&data[offset..offset + length]) {
            return LaterRecord::Found(lsn);
        }
    }
    LaterRecord::None
}

/// WAL reader — opens a WAL directory and iterates records.
pub struct WalReader {
    fs: Arc<dyn FileSystem>,
    segments: Vec<(u64, PathBuf)>,
}

impl WalReader {
    /// Open a WAL directory for reading.
    pub fn open(wal_dir: &Path) -> Result<Self> {
        Self::open_in(Arc::new(RealFs), wal_dir)
    }

    /// [`WalReader::open`] on an explicit file system.
    pub fn open_in(fs: Arc<dyn FileSystem>, wal_dir: &Path) -> Result<Self> {
        let segments = segment::list_segments_in(fs.as_ref(), wal_dir)?;
        Ok(Self { fs, segments })
    }

    /// Return true if there are no segments (empty WAL).
    pub fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }

    /// Iterate records forward from `start_lsn`.
    ///
    /// Records with LSN < start_lsn are skipped. Pass `Lsn::new(0)` to
    /// scan from the beginning.
    pub fn scan_forward(&self, start_lsn: Lsn) -> WalForwardIter<'_> {
        self.scan_with_record_limit(start_lsn, MAX_RECOVERY_RECORDS)
    }

    /// Read-only validation pass over the whole log (Q-55). No record-count
    /// limit: the loop is bounded by the bytes in the segment files (every
    /// record consumes at least `MIN_RECORD_SIZE` bytes, every other step
    /// advances to the next segment or ends the scan), and records are
    /// dropped as they are read, so memory does not grow.
    pub(crate) fn scan_for_validation(&self) -> WalForwardIter<'_> {
        self.scan_with_record_limit(Lsn::new(0), u64::MAX)
    }

    fn scan_with_record_limit(&self, start_lsn: Lsn, record_limit: u64) -> WalForwardIter<'_> {
        WalForwardIter {
            record_limit,
            fs: self.fs.as_ref(),
            segments: &self.segments,
            segment_index: 0,
            segment_data: Vec::new(),
            offset: 0,
            segment_loaded: false,
            start_lsn,
            records_yielded: 0,
            done: false,
            last_lsn: None,
        }
    }
}

/// Forward iterator over WAL records, reading segments lazily.
pub struct WalForwardIter<'a> {
    fs: &'a dyn FileSystem,
    segments: &'a [(u64, PathBuf)],
    segment_index: usize,
    segment_data: Vec<u8>,
    offset: usize,
    segment_loaded: bool,
    start_lsn: Lsn,
    records_yielded: u64,
    record_limit: u64,
    done: bool,
    /// LSN of the last valid record decoded, across segments.
    last_lsn: Option<Lsn>,
}

impl<'a> Iterator for WalForwardIter<'a> {
    type Item = Result<LogRecord>;

    fn next(&mut self) -> Option<Result<LogRecord>> {
        if self.done {
            return None;
        }

        // Bound check.
        if self.records_yielded >= self.record_limit {
            self.done = true;
            return Some(Err(Error::StorageCorrupted(format!(
                "WAL recovery exceeded {} records",
                self.record_limit
            ))));
        }

        loop {
            // Load the next segment if needed.
            if !self.segment_loaded {
                if self.segment_index >= self.segments.len() {
                    self.done = true;
                    return None;
                }

                let (segment_id, ref path) = self.segments[self.segment_index];
                // Check the file size before reading it into memory (Q-55).
                match self.fs.file_len(path) {
                    Ok(len) if len > SEGMENT_BYTES_MAX => {
                        self.done = true;
                        return Some(Err(oversized_segment_error(segment_id, len)));
                    }
                    Err(e) => {
                        self.done = true;
                        return Some(Err(Error::Io(e)));
                    }
                    Ok(_) => {}
                }
                match self.fs.read(path) {
                    Ok(data) => {
                        self.segment_data = data;
                        self.offset = 0;
                        self.segment_loaded = true;
                    }
                    Err(e) => {
                        self.done = true;
                        return Some(Err(Error::Io(e)));
                    }
                }
            }

            // Try to decode a record from the current segment.
            if self.offset < self.segment_data.len() {
                let is_last_segment = self.segment_index == self.segments.len() - 1;

                // NOTE (Q-55): a written log never holds `Lsn::INVALID` and its
                // LSNs strictly increase, so a CRC-valid record that breaks
                // either is invalid at this offset, not the new "last valid
                // LSN" (which would hide every later record).
                let last_lsn = self.last_lsn;
                let decoded = match LogRecord::decode(&self.segment_data[self.offset..]) {
                    Ok((record, _))
                        if !record.lsn.is_valid() || last_lsn.is_some_and(|l| record.lsn <= l) =>
                    {
                        Err(Error::StorageCorrupted(format!(
                            "WAL record LSN {} is invalid or not above {:?}",
                            record.lsn.0, last_lsn
                        )))
                    }
                    other => other,
                };
                match decoded {
                    Ok((record, consumed)) => {
                        self.offset += consumed;
                        self.last_lsn = Some(record.lsn);

                        // Skip records below start_lsn.
                        if record.lsn < self.start_lsn {
                            continue;
                        }

                        self.records_yielded += 1;
                        return Some(Ok(record));
                    }
                    Err(e) => {
                        if is_last_segment {
                            // Torn tail on last segment = crash boundary;
                            // a valid record behind it is corruption.
                            self.done = true;
                            return check_torn_tail(
                                &self.segment_data,
                                self.offset,
                                self.last_lsn,
                                self.segments[self.segment_index].0,
                            )
                            .err()
                            .map(Err);
                        } else {
                            // Corruption in a non-last segment.
                            self.done = true;
                            return Some(Err(Error::StorageCorrupted(format!(
                                "WAL corruption in segment {}: {}",
                                self.segments[self.segment_index].0, e
                            ))));
                        }
                    }
                }
            }

            // Current segment exhausted — advance to the next.
            self.segment_index += 1;
            self.segment_loaded = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Q-55 bound. Goal: reaching the checksum work bound exactly is a hit
    /// (refuse), not a torn tail. Method: 29 zero bytes (implausible header,
    /// so the scan runs) then a 41-byte commit record with a bad CRC, the only
    /// candidate; with the bound at 41 the total reaches it and the tail is
    /// refused, with the bound at 42 the scan completes and finds nothing.
    #[test]
    fn tail_scan_bound_equal_counts_as_hit() {
        let mut record = LogRecord::commit(7, Lsn::INVALID, 7);
        record.lsn = Lsn::new(0);
        let mut bytes = record.encode();
        assert_eq!(bytes.len(), 41);
        *bytes.last_mut().unwrap() ^= 0xFF;
        let mut data = vec![0u8; 29];
        data.extend_from_slice(&bytes);
        assert!(check_torn_tail_bounded(&data, 0, None, 0, 41).is_err());
        assert!(check_torn_tail_bounded(&data, 0, None, 0, 42).is_ok());
    }

    use crate::wal::record::LogPayload;
    use crate::wal::writer::WalWriter;

    /// Helper: write N put records, sync, return the wal_dir path.
    fn write_records(dir: &Path, count: usize) -> PathBuf {
        let wal_dir = dir.join("wal");
        let mut writer = WalWriter::create(&wal_dir).unwrap();
        for i in 0..count {
            let mut record = LogRecord::put(
                format!("key{:04}", i).into_bytes(),
                format!("val{:04}", i).into_bytes(),
            );
            writer.append(&mut record).unwrap();
        }
        writer.sync().unwrap();
        wal_dir
    }

    #[test]
    fn forward_scan_all() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = write_records(dir.path(), 10);

        let reader = WalReader::open(&wal_dir).unwrap();
        assert!(!reader.is_empty());

        let records: Vec<_> = reader
            .scan_forward(Lsn::new(0))
            .collect::<Result<Vec<_>>>()
            .unwrap();

        assert_eq!(records.len(), 10);
        for (i, record) in records.iter().enumerate() {
            assert_eq!(record.lsn, Lsn::new(i as u64));
        }
    }

    #[test]
    fn skip_by_start_lsn() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = write_records(dir.path(), 10);

        let reader = WalReader::open(&wal_dir).unwrap();
        let records: Vec<_> = reader
            .scan_forward(Lsn::new(5))
            .collect::<Result<Vec<_>>>()
            .unwrap();

        assert_eq!(records.len(), 5);
        assert_eq!(records[0].lsn, Lsn::new(5));
        assert_eq!(records[4].lsn, Lsn::new(9));
    }

    #[test]
    fn empty_wal() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("wal");
        // Don't create any files.

        let reader = WalReader::open(&wal_dir).unwrap();
        assert!(reader.is_empty());

        let records: Vec<_> = reader
            .scan_forward(Lsn::new(0))
            .collect::<Result<Vec<_>>>()
            .unwrap();
        assert!(records.is_empty());
    }

    #[test]
    fn truncated_tail_last_segment() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = write_records(dir.path(), 5);

        // Truncate the last segment: remove a few bytes from the end.
        let segments = segment::list_segments(&wal_dir).unwrap();
        let (_, path) = &segments[0];
        let data = std::fs::read(path).unwrap();
        let truncated = &data[..data.len() - 10];
        std::fs::write(path, truncated).unwrap();

        let reader = WalReader::open(&wal_dir).unwrap();
        let records: Vec<_> = reader
            .scan_forward(Lsn::new(0))
            .collect::<Result<Vec<_>>>()
            .unwrap();

        // Should get 4 complete records (the 5th is truncated).
        assert_eq!(records.len(), 4);
    }

    #[test]
    fn multi_segment_scan() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("wal");

        {
            let mut writer = WalWriter::create(&wal_dir).unwrap();
            writer.set_max_segment_size(100);

            for i in 0..20 {
                let mut record = LogRecord::put(format!("k{:04}", i).into_bytes(), b"v".to_vec());
                writer.append(&mut record).unwrap();
            }
            writer.sync().unwrap();
        }

        let segments = segment::list_segments(&wal_dir).unwrap();
        assert!(segments.len() > 1);

        let reader = WalReader::open(&wal_dir).unwrap();
        let records: Vec<_> = reader
            .scan_forward(Lsn::new(0))
            .collect::<Result<Vec<_>>>()
            .unwrap();

        assert_eq!(records.len(), 20);
        for (i, record) in records.iter().enumerate() {
            assert_eq!(record.lsn, Lsn::new(i as u64));
            if let LogPayload::Put { ref key, .. } = record.payload {
                assert_eq!(key, &format!("k{:04}", i).into_bytes());
            } else {
                panic!("Expected Put record");
            }
        }
    }

    #[test]
    fn multi_segment_skip_lsn() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("wal");

        {
            let mut writer = WalWriter::create(&wal_dir).unwrap();
            writer.set_max_segment_size(100);

            for i in 0..20 {
                let mut record = LogRecord::put(format!("k{:04}", i).into_bytes(), b"v".to_vec());
                writer.append(&mut record).unwrap();
            }
            writer.sync().unwrap();
        }

        let reader = WalReader::open(&wal_dir).unwrap();
        let records: Vec<_> = reader
            .scan_forward(Lsn::new(15))
            .collect::<Result<Vec<_>>>()
            .unwrap();

        assert_eq!(records.len(), 5);
        assert_eq!(records[0].lsn, Lsn::new(15));
    }
}
