//! Q-74: a write-ahead page journal under the data file.
//!
//! `write_page` appends to `<data file>.journal` and does not touch the data
//! file. The data file changes only at `sync`, which is the commit point (the
//! engine flush). So after a process kill the data file equals the tree at the
//! last `sync`, never a mix of old and new pages.
//!
//! FORMAT 3 (little endian). One journal holds ONE batch: the page writes
//! between two `sync` calls. There is no chain of commit markers.
//! - Header at offset 0, exactly `HEADER_BYTES` (512, one sector):
//!   bytes 0..9 the ASCII magic `IDBPGJRNL`, byte 9 the format version (3),
//!   then the commit fields: byte 10 committed flag (1), bytes 11..15 record
//!   count, 15..19 page count of the data file after the batch, 19..23 base
//!   page count (the pages the data file held BEFORE the batch: `data_pages`
//!   of the manager, which is fixed from open or the last `sync` until the next
//!   `sync`, so it is the count at the time the journal was created), 23..27
//!   batch checksum, 27..31 header checksum (crc32 of bytes 0..27). The rest
//!   is zero.
//!   A new journal gets the header with the magic and EMPTY commit fields (all
//!   of bytes 10..512 zero).
//! - Then fixed-size records, `RECORD_BYTES` (4108) each: `seq u32` (its
//!   position in the batch, from 0), `page_id u32`, `PAGE_SIZE` page bytes,
//!   `crc u32` (crc32 of seq, page id and page bytes).
//! - Batch checksum: crc32 over the record count, then for each record in
//!   order its seq, page id and record crc (each u32). A swapped, reordered,
//!   dropped or substituted record fails its own seq check or this checksum.
//!
//! ASSUMPTION: the 512-byte header is written by one sector write that the
//! device does not tear. This covers both the creation of the journal (one
//! `write_all_at` of the whole empty header) and the commit rewrite. A torn
//! commit header would look like damage and open would refuse it
//! (`StorageCorrupted`), never apply it.
//!
//! `sync` (the only public commit): (1) fsync the records; (2) read back and
//! check EVERY record (seq, page id below the page count, crc) and the batch
//! checksum; a failure poisons the manager and leaves the data file and the
//! commit state untouched; (3) write the committed header, fsync; (4) copy the
//! records into the data file in seq order, fsync the data file; (5) truncate
//! the journal to zero, fsync. The copy re-reads each record and compares it
//! with the entry remembered at read-back (seq, page id, crc), so only a record
//! that passed the check is applied. A mismatch poisons and keeps the journal;
//! the data file may already hold some copied pages, which is safe: the journal
//! is committed, so the next open repeats the whole copy.
//!
//! Open (after the exclusive locks on the data file, then the journal file):
//! - length 0: nothing to do.
//! - only zero bytes and no longer than the header: a power loss can leave
//!   the new length durable before the bytes of the header write (the header
//!   is synced before the first record); uncommitted; truncate.
//! - non-empty and not our magic: error "not a page journal"; the file is not
//!   written or truncated (it may be someone else's file).
//! - non-empty but shorter than the header: never ours (creation is one
//!   sector write), so "not a page journal" and the file is left alone.
//! - magic and empty commit fields: uncommitted; truncate.
//! - committed flag set and header checksum valid: check every record and the
//!   batch checksum FIRST, and require that the data file holds at least the
//!   base page count (else "data file is shorter than the journal's base": the
//!   journal is incremental and needs the pages it does not carry); any failure
//!   is `StorageCorrupted` and nothing is applied, truncated or cleared. If
//!   `open_or_create` just created an empty data file, that new file stays.
//!   Else copy (each record compared with the verify pass, as in `sync`),
//!   fsync, truncate. A copy mismatch is `StorageCorrupted` and keeps the
//!   journal; some pages may already be copied and the next open repeats it.
//! - magic and commit fields neither empty nor valid: `StorageCorrupted`,
//!   nothing touched.
//!
//! The data file path must not be a symbolic link: `open_or_create` checks with
//! `symlink_metadata` before it opens or creates anything and refuses (the
//! journal path is `<given path>.journal`, so a link would pair the file with
//! another journal).
//!
//! What this does not defend against: the data directory belongs to one database
//! process. The journal defends against a crash at any point, damaged or foreign
//! bytes in its own files, and a second opener. It does not defend against
//! another process that renames, relinks or replaces files of the directory
//! while the database opens or runs (the log and the data file make the same
//! assumption). A hard link is a second name that cannot be detected.
//!
//! The manager remembers, per record of the batch, the page id and the record
//! crc it wrote (`entries`). A read of a journaled page and the read-back in
//! `sync` compare the record on disk with that memory (seq, page id, crc), so
//! an intact record of another batch or page that was put in its place is
//! `StorageCorrupted`. Cost: 8 bytes per record in `entries` plus about 16 in
//! `latest`, so at most 64K records is about 1.5 MiB beside the 256 MiB limit.
//! Every failed journal read poisons the manager (one helper, `read_journal`).
//!
//! Failure rule: a failed write, read-back check or fsync of the journal or
//! the data file inside a mutating call poisons the manager: every later call
//! returns an error that says a previous sync failed, and nothing is retried.
//! After a failed fsync the file state is unknown, so a retry could report
//! success for bytes that are not on disk (the same rule as the log). The
//! journal-full limit error does not poison: nothing was written.
//!
//! Recovery and the read-back check stream one record at a time; the journal
//! is never held in memory whole.
//!
//! The data file and the journal file are locked exclusively (advisory,
//! `File::try_lock`) from open to drop, before anything is read or truncated;
//! a second open fails with "is already open", as the data directory lock does.
//!
//! NOTE: landed as built (owner decision, task 127). Known open points, each its own task:
//! - task 148: a flush beside a writer is not atomic (the commit can capture a
//!   fuzzy snapshot of pages from different moments).
//! - task 149: the journal stops at `JOURNAL_BYTES_MAX` (256 MiB); `write_page`
//!   then returns an error and nothing forces a flush earlier.
//! - task 150: no directory sync for the journal file, so a power cut right
//!   after creation can lose the file itself. Power-cut ordering beyond fsync
//!   is untested.
//! - task 152: no production path uses the journal yet; a B+Tree constructor
//!   will build it.
//! - Index files: the file-backed index opener (`engines/mod.rs`) still uses
//!   `FileDiskManager`, so index files are NOT journaled. Not added here:
//!   Q-57 makes secondary indexes in-memory for file-backed presets.

use std::collections::HashMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use crate::common::config::PAGE_SIZE;
use crate::common::{Error, PageId, Result};
use crate::storage::disk_manager::DiskManager;
use crate::storage::page::Page;

const MAGIC: &[u8; 10] = b"IDBPGJRNL\x03";
const HEADER_BYTES: usize = 512;
/// Start of the commit fields inside the header.
const COMMIT_FIELDS_AT: usize = MAGIC.len();
/// Header bytes covered by the header checksum.
const HEADER_CRC_AT: usize = 27;
const RECORD_BYTES: usize = 4 + 4 + PAGE_SIZE + 4;

/// NOTE: explicit limit. The journal grows with every eviction between two
/// flushes; past this size `write_page` returns an error instead of growing
/// without bound. 256 MiB is 64K page records.
pub const JOURNAL_BYTES_MAX: u64 = 256 * 1024 * 1024;

pub struct JournaledDiskManager {
    data: File,
    journal: File,
    /// Pages of the data file on disk.
    data_pages: u32,
    /// Allocated pages, including pages that exist only in the journal or
    /// only in memory (allocated, never written).
    page_count: u32,
    /// Page id -> sequence number of its latest record.
    latest: HashMap<u32, u32>,
    /// `(page id, record crc)` per record of the batch; the index is the seq.
    entries: Vec<(u32, u32)>,
    journal_len: u64,
    /// Set by the first failure that leaves the files and the in-memory state
    /// out of step; every later call returns an error.
    poisoned: bool,
    /// Largest journal length seen, for the spike measurement.
    journal_len_peak: u64,
    /// Test only: fail one step of the next `sync`.
    #[cfg(test)]
    fail_at: Option<FailPoint>,
    /// Test only: after the read-back of the next `sync`, overwrite the journal
    /// record at this seq with these bytes (the swap a copy pass must catch).
    #[cfg(test)]
    swap_after_read_back: Option<(u32, Vec<u8>)>,
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq)]
enum FailPoint {
    CommitHeaderSync,
    FinalJournalSync,
}

fn crc(bytes: &[u8]) -> u32 {
    crc32fast::hash(bytes)
}

fn journal_path(data_path: &Path) -> PathBuf {
    let mut name = data_path.as_os_str().to_owned();
    name.push(".journal");
    PathBuf::from(name)
}

fn corrupted(what: String) -> Error {
    Error::StorageCorrupted(what)
}

fn not_a_journal(path: &Path) -> Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("{} is not a page journal", path.display()),
    )
    .into()
}

fn record_offset(seq: u32) -> u64 {
    HEADER_BYTES as u64 + seq as u64 * RECORD_BYTES as u64
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

/// The batch checksum from `(page id, record crc)` per record, in order.
fn batch_checksum(entries: impl ExactSizeIterator<Item = (u32, u32)>) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&(entries.len() as u32).to_le_bytes());
    for (seq, (id, record_crc)) in entries.enumerate() {
        hasher.update(&(seq as u32).to_le_bytes());
        hasher.update(&id.to_le_bytes());
        hasher.update(&record_crc.to_le_bytes());
    }
    hasher.finalize()
}

/// The commit fields of a committed header.
#[derive(Clone, Copy)]
struct Commit {
    records: u32,
    page_count: u32,
    base_pages: u32,
    batch_crc: u32,
}

/// The header with the magic; `None` leaves the commit fields empty.
fn encode_header(commit: Option<Commit>) -> [u8; HEADER_BYTES] {
    let mut header = [0u8; HEADER_BYTES];
    header[..MAGIC.len()].copy_from_slice(MAGIC);
    if let Some(commit) = commit {
        header[10] = 1;
        header[11..15].copy_from_slice(&commit.records.to_le_bytes());
        header[15..19].copy_from_slice(&commit.page_count.to_le_bytes());
        header[19..23].copy_from_slice(&commit.base_pages.to_le_bytes());
        header[23..27].copy_from_slice(&commit.batch_crc.to_le_bytes());
        let header_crc = crc(&header[..HEADER_CRC_AT]);
        header[HEADER_CRC_AT..HEADER_CRC_AT + 4].copy_from_slice(&header_crc.to_le_bytes());
    }
    header
}

/// `Ok(None)`: empty commit fields. `Ok(Some)`: a valid commit. Anything else
/// is damage. The caller has checked the magic.
fn parse_header(header: &[u8; HEADER_BYTES]) -> Result<Option<Commit>> {
    if header[COMMIT_FIELDS_AT..].iter().all(|&byte| byte == 0) {
        return Ok(None);
    }
    let valid = header[10] == 1
        && crc(&header[..HEADER_CRC_AT]) == u32_at(header, HEADER_CRC_AT)
        && header[HEADER_CRC_AT + 4..].iter().all(|&byte| byte == 0);
    if !valid {
        return Err(corrupted("page journal header is damaged".to_string()));
    }
    Ok(Some(Commit {
        records: u32_at(header, 11),
        page_count: u32_at(header, 15),
        base_pages: u32_at(header, 19),
        batch_crc: u32_at(header, 23),
    }))
}

/// Check one record read back from the journal: seq and crc. Returns its page id.
fn check_record(record: &[u8], seq: u32) -> Result<u32> {
    assert_eq!(record.len(), RECORD_BYTES);
    let body = RECORD_BYTES - 4;
    if u32_at(record, 0) != seq || crc(&record[..body]) != u32_at(record, body) {
        return Err(corrupted(format!("journal record {seq} is damaged")));
    }
    Ok(u32_at(record, 4))
}

/// Tries of `lock_exclusive`, 2 ms apart: about 100 ms before "already open".
const LOCK_TRIES: u32 = 50;

/// The lock belongs to the open file, and a child process holds a copy of
/// every open file from its fork until its exec. So a lock that this process
/// released a moment ago can still look taken while another thread starts a
/// child. A real second opener holds the lock far longer than the wait here.
fn lock_exclusive(file: &File, path: &Path) -> Result<()> {
    for _ in 0..LOCK_TRIES {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(2))
            }
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::WouldBlock,
        format!("page journal file {} is already open", path.display()),
    )
    .into())
}

impl JournaledDiskManager {
    /// Open or create the data file and its journal, then recover the journal.
    pub fn open_or_create<P: AsRef<Path>>(path: P) -> Result<Self> {
        let open = |p: &Path| {
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(p)
        };
        // Before anything is opened or created: a link would pair this file
        // with the journal of whatever the link names.
        if std::fs::symlink_metadata(path.as_ref()).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "page journal data file {} is a symbolic link",
                    path.as_ref().display()
                ),
            )
            .into());
        }
        // Both locks come before anything is read or truncated: a second
        // opener must not touch the first one's files.
        let data = open(path.as_ref())?;
        lock_exclusive(&data, path.as_ref())?;
        let journal_file_path = journal_path(path.as_ref());
        let journal = open(&journal_file_path)?;
        lock_exclusive(&journal, &journal_file_path)?;
        let data_pages = (data.metadata()?.len() / PAGE_SIZE as u64) as u32;
        let mut manager = Self {
            data,
            journal,
            data_pages,
            page_count: data_pages,
            latest: HashMap::new(),
            entries: Vec::new(),
            journal_len: 0,
            poisoned: false,
            journal_len_peak: 0,
            #[cfg(test)]
            fail_at: None,
            #[cfg(test)]
            swap_after_read_back: None,
        };
        manager.recover(&journal_file_path)?;
        Ok(manager)
    }

    /// Largest journal size seen since open, in bytes.
    pub fn journal_len_peak(&self) -> u64 {
        self.journal_len_peak
    }

    /// Finish a committed journal, drop an uncommitted one, refuse anything
    /// else without changing a byte.
    fn recover(&mut self, journal_path: &Path) -> Result<()> {
        let journal_bytes = self.journal.metadata()?.len();
        if journal_bytes == 0 {
            return Ok(());
        }
        let mut header = [0u8; HEADER_BYTES];
        let prefix_bytes = journal_bytes.min(HEADER_BYTES as u64) as usize;
        self.journal.read_exact_at(&mut header[..prefix_bytes], 0)?;
        // The header is written and synced before the first record (see
        // `ensure_header`), so a power loss can leave only one journal without
        // its magic: the header write whose new length became durable before
        // its bytes. That file is zeros and no longer than the header. A
        // longer file that starts with zeros is someone else's file.
        if journal_bytes <= HEADER_BYTES as u64
            && header[..prefix_bytes].iter().all(|&byte| byte == 0)
        {
            return self.empty_journal();
        }
        if journal_bytes < HEADER_BYTES as u64 {
            return Err(not_a_journal(journal_path));
        }
        if header[..MAGIC.len()] != MAGIC[..] {
            return Err(not_a_journal(journal_path));
        }
        let Some(commit) = parse_header(&header)? else {
            return self.empty_journal();
        };
        let expected_len = record_offset(commit.records);
        if journal_bytes != expected_len {
            return Err(corrupted(format!(
                "committed journal is {journal_bytes} bytes, its header says {expected_len}"
            )));
        }
        let seen = self.read_back(commit.records, commit.page_count)?;
        if batch_checksum(seen.iter().copied()) != commit.batch_crc {
            return Err(corrupted(
                "journal batch checksum does not match".to_string(),
            ));
        }
        if commit.base_pages > commit.page_count || self.data_pages < commit.base_pages {
            return Err(corrupted(format!(
                "data file is shorter than the journal's base ({} pages, base {}, committed {})",
                self.data_pages, commit.base_pages, commit.page_count
            )));
        }
        // The copy pass compares each record with this list, as `sync` does
        // with the entries it wrote. `empty_journal` clears it.
        self.entries = seen;
        // Make the journal durable before the first data page is overwritten.
        // The process that wrote the committed header can have died before its
        // fsync, so the header just read can exist only in the page cache; a
        // power loss during the copy would then leave an uncommitted journal
        // beside a half-copied data file.
        // The header is written again first: after a failed fsync the kernel
        // can keep the new header in its cache marked clean, and a sync alone
        // would then write nothing.
        // NOTE: no test fails without these lines. They need the power-loss
        // disk layer of T-3 (task 136), which is not built.
        self.journal.write_all_at(&header, 0)?;
        self.journal.sync_all()?;
        self.copy_records(commit.records, commit.page_count, commit.base_pages)?;
        self.data_pages = commit.page_count;
        self.page_count = commit.page_count;
        self.empty_journal()
    }

    /// Truncate the journal to zero and reset the batch state.
    fn empty_journal(&mut self) -> Result<()> {
        self.journal.set_len(0)?;
        #[cfg(test)]
        if self.fail_at == Some(FailPoint::FinalJournalSync) {
            self.fail_at = None;
            return Err(Error::Io(std::io::Error::other(
                "injected journal fsync failure",
            )));
        }
        self.journal.sync_all()?;
        self.latest.clear();
        self.entries.clear();
        self.journal_len = 0;
        Ok(())
    }

    /// The one way to read the journal: any error, also a short read, poisons,
    /// because the bytes cannot be validated and the files may be out of step.
    fn read_journal(&mut self, buf: &mut [u8], offset: u64) -> Result<()> {
        self.journal
            .read_exact_at(buf, offset)
            .inspect_err(|_| self.poisoned = true)?;
        Ok(())
    }

    /// `check_record`, and the record must be the one remembered at `seq` (page
    /// id and crc): what this manager appended, or what recovery's verify pass
    /// saw. The verify pass itself has nothing remembered yet and skips that.
    fn check_remembered(&self, record: &[u8], seq: u32) -> Result<u32> {
        let id = check_record(record, seq)?;
        if let Some(&(want_id, want_crc)) = self.entries.get(seq as usize) {
            if id != want_id || u32_at(record, RECORD_BYTES - 4) != want_crc {
                return Err(corrupted(format!(
                    "journal record {seq} is not the record that was written"
                )));
            }
        }
        Ok(id)
    }

    fn check_usable(&self) -> Result<()> {
        if self.poisoned {
            return Err(Error::Io(std::io::Error::other(
                "page journal: a previous sync failed; this disk manager accepts no more calls",
            )));
        }
        Ok(())
    }

    /// Stream the records one at a time: check each (seq, page id below
    /// `page_count`, crc) and return `(page id, crc)` of what is on disk.
    fn read_back(&mut self, records: u32, page_count: u32) -> Result<Vec<(u32, u32)>> {
        let mut record = vec![0u8; RECORD_BYTES];
        let mut seen = Vec::with_capacity(records as usize);
        for seq in 0..records {
            self.read_journal(&mut record, record_offset(seq))?;
            let id = self.check_remembered(&record, seq)?;
            if id >= page_count {
                return Err(corrupted(format!(
                    "journal record {seq}: page {id} is beyond the page count {page_count}"
                )));
            }
            seen.push((id, u32_at(&record, RECORD_BYTES - 4)));
        }
        Ok(seen)
    }

    /// Step 4 of the commit: the data file takes the committed page count, then
    /// every record in seq order, then an fsync. `self.entries` holds what the
    /// verify pass saw; a record that differs is not applied.
    fn copy_records(&mut self, records: u32, page_count: u32, base_pages: u32) -> Result<()> {
        assert!(page_count >= self.data_pages, "the data file never shrinks");
        assert_eq!(records as usize, self.entries.len());
        assert!(
            self.data.metadata()?.len() >= base_pages as u64 * PAGE_SIZE as u64,
            "the data file is shorter than the journal's base"
        );
        self.data.set_len(page_count as u64 * PAGE_SIZE as u64)?;
        let mut record = vec![0u8; RECORD_BYTES];
        for seq in 0..records {
            self.read_journal(&mut record, record_offset(seq))?;
            let id = self.check_remembered(&record, seq)?;
            assert!(id < page_count, "page id past the committed page count");
            self.data
                .write_all_at(&record[8..8 + PAGE_SIZE], id as u64 * PAGE_SIZE as u64)?;
        }
        self.data.sync_all()?;
        Ok(())
    }

    /// The journal header is written once, when the first record goes in.
    fn ensure_header(&mut self) -> Result<()> {
        if self.journal_len == 0 {
            self.journal.write_all_at(&encode_header(None), 0)?;
            // Synced before the first record, so that after a power loss a
            // journal that holds record bytes also holds its header. Recovery
            // can then tell its own uncommitted journal from a foreign file.
            // Cost: one more fsync per batch (per flush, not per commit).
            self.journal.sync_all()?;
            self.journal_len = HEADER_BYTES as u64;
        }
        Ok(())
    }

    /// Steps 1-3 of the commit: fsync the records, check them all, then make
    /// the batch durable with the committed header.
    fn commit_batch(&mut self) -> Result<()> {
        self.ensure_header()?;
        self.journal.sync_all()?;
        let records = self.entries.len() as u32;
        let expected = batch_checksum(self.entries.iter().copied());
        let found = batch_checksum(self.read_back(records, self.page_count)?.into_iter());
        if found != expected {
            return Err(corrupted(
                "journal batch checksum does not match".to_string(),
            ));
        }
        let header = encode_header(Some(Commit {
            records,
            page_count: self.page_count,
            // Fixed from open or the last `sync` until the next `sync`.
            base_pages: self.data_pages,
            batch_crc: expected,
        }));
        self.journal.write_all_at(&header, 0)?;
        #[cfg(test)]
        if self.fail_at == Some(FailPoint::CommitHeaderSync) {
            self.fail_at = None;
            return Err(Error::Io(std::io::Error::other(
                "injected commit fsync failure",
            )));
        }
        self.journal.sync_all()?;
        Ok(())
    }

    /// Test only: commit the batch and stop before the copy, which is what a
    /// kill between the commit and the copy leaves. Drop the manager after it.
    #[doc(hidden)]
    pub fn crash_point_commit_without_copy(&mut self) -> Result<()> {
        self.check_usable()?;
        self.commit_batch().inspect_err(|_| self.poisoned = true)
    }

    /// The steps of `sync` after the early return; any error poisons.
    fn sync_steps(&mut self) -> Result<()> {
        self.commit_batch()?;
        #[cfg(test)]
        if let Some((seq, bytes)) = self.swap_after_read_back.take() {
            self.journal.write_all_at(&bytes, record_offset(seq))?;
        }
        let records = self.entries.len() as u32;
        self.copy_records(records, self.page_count, self.data_pages)?;
        self.data_pages = self.page_count;
        self.empty_journal()
    }
}

impl DiskManager for JournaledDiskManager {
    fn read_page(&mut self, page_id: PageId) -> Result<Page> {
        self.check_usable()?;
        if page_id.0 >= self.page_count {
            return Err(Error::PageNotFound(page_id.0));
        }
        let mut page = Page::new();
        if let Some(&seq) = self.latest.get(&page_id.0) {
            let mut record = vec![0u8; RECORD_BYTES];
            self.read_journal(&mut record, record_offset(seq))?;
            let id = self
                .check_remembered(&record, seq)
                .inspect_err(|_| self.poisoned = true)?;
            assert_eq!(id, page_id.0, "the index points at another page's record");
            page.as_mut_slice()
                .copy_from_slice(&record[8..8 + PAGE_SIZE]);
        } else if page_id.0 < self.data_pages {
            self.data
                .read_exact_at(page.as_mut_slice(), page_id.0 as u64 * PAGE_SIZE as u64)?;
        }
        // Else: allocated and never written, so zeros, as `FileDiskManager` returns.
        Ok(page)
    }

    fn write_page(&mut self, page_id: PageId, page: &Page) -> Result<()> {
        self.check_usable()?;
        if page_id.0 >= self.page_count {
            return Err(Error::PageNotFound(page_id.0));
        }
        let header_bytes = if self.journal_len == 0 {
            HEADER_BYTES
        } else {
            0
        };
        if self.journal_len + (header_bytes + RECORD_BYTES) as u64 > JOURNAL_BYTES_MAX {
            return Err(corrupted(format!(
                "page journal full ({JOURNAL_BYTES_MAX} bytes); flush the engine"
            )));
        }
        let seq = self.entries.len() as u32;
        let mut record = Vec::with_capacity(RECORD_BYTES);
        record.extend_from_slice(&seq.to_le_bytes());
        record.extend_from_slice(&page_id.0.to_le_bytes());
        record.extend_from_slice(page.as_slice());
        let record_crc = crc(&record);
        record.extend_from_slice(&record_crc.to_le_bytes());
        assert_eq!(record.len(), RECORD_BYTES);
        // An I/O error may have written part of the record, so it poisons.
        let appended = self
            .ensure_header()
            .and_then(|()| Ok(self.journal.write_all_at(&record, record_offset(seq))?));
        appended.inspect_err(|_| self.poisoned = true)?;
        self.journal_len = record_offset(seq + 1);
        self.journal_len_peak = self.journal_len_peak.max(self.journal_len);
        self.latest.insert(page_id.0, seq);
        self.entries.push((page_id.0, record_crc));
        Ok(())
    }

    fn allocate_page(&mut self) -> Result<PageId> {
        self.check_usable()?;
        // The largest u32 is the invalid page id; a count of u32::MAX means
        // that every valid id is in use.
        if self.page_count == u32::MAX {
            return Err(Error::Io(std::io::Error::other(
                "page journal data file is at the page id limit",
            )));
        }
        let page_id = PageId::new(self.page_count);
        self.page_count += 1;
        Ok(page_id)
    }

    fn page_count(&self) -> u32 {
        self.page_count
    }

    fn file_size(&self) -> u64 {
        self.page_count as u64 * PAGE_SIZE as u64
    }

    fn sync(&mut self) -> Result<()> {
        self.check_usable()?;
        if self.entries.is_empty() && self.page_count == self.data_pages {
            return Ok(());
        }
        self.sync_steps().inspect_err(|_| self.poisoned = true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page_filled(byte: u8) -> Page {
        let mut page = Page::new();
        page.as_mut_slice().fill(byte);
        page
    }

    /// Q-74 ruling 2. The final journal fsync of a `sync` fails after the
    /// journal was truncated. The manager is poisoned: a retry, a read and a
    /// write all fail, and the data file still holds the page that the failed
    /// sync had copied (not zeros, which the old retry wrote from a hole).
    #[test]
    fn failed_sync_poisons_and_a_retry_cannot_write_zeros() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.db");
        let mut dm = JournaledDiskManager::open_or_create(&path).unwrap();
        let id = dm.allocate_page().unwrap();
        dm.write_page(id, &page_filled(0x11)).unwrap();
        dm.sync().unwrap();
        dm.write_page(id, &page_filled(0x22)).unwrap();
        dm.fail_at = Some(FailPoint::FinalJournalSync);

        assert!(dm.sync().is_err(), "the injected failure surfaces");
        for error in [
            dm.sync().unwrap_err(),
            dm.read_page(id).err().unwrap(),
            dm.write_page(id, &page_filled(0x33)).unwrap_err(),
        ] {
            assert!(
                error.to_string().contains("a previous sync failed"),
                "{error}"
            );
        }
        let data = std::fs::read(&path).unwrap();
        assert_eq!(data.len(), PAGE_SIZE);
        assert!(
            data.iter().all(|&byte| byte == 0x22),
            "last good page, not zeros"
        );
    }

    /// Q-74 review 2, blocker 3. The commit step (the committed header's fsync)
    /// fails. The manager is poisoned: every later call is refused, including
    /// the crash-point function, and so is a manager that failed some other way.
    #[test]
    fn failed_commit_poisons_and_refuses_every_later_call() {
        let dir = tempfile::tempdir().unwrap();
        let mut dm = JournaledDiskManager::open_or_create(dir.path().join("data.db")).unwrap();
        let id = dm.allocate_page().unwrap();
        dm.write_page(id, &page_filled(0x11)).unwrap();
        dm.fail_at = Some(FailPoint::CommitHeaderSync);
        assert!(dm.sync().unwrap_err().to_string().contains("injected"));
        for error in [
            dm.sync().unwrap_err(),
            dm.read_page(id).err().unwrap(),
            dm.write_page(id, &page_filled(0x33)).unwrap_err(),
            dm.allocate_page().unwrap_err(),
            dm.crash_point_commit_without_copy().unwrap_err(),
        ] {
            assert!(
                error.to_string().contains("a previous sync failed"),
                "{error}"
            );
        }
    }

    /// The crash-point function obeys the poison rule on its own failure too.
    #[test]
    fn failed_crash_point_commit_poisons() {
        let dir = tempfile::tempdir().unwrap();
        let mut dm = JournaledDiskManager::open_or_create(dir.path().join("data.db")).unwrap();
        let id = dm.allocate_page().unwrap();
        dm.write_page(id, &page_filled(0x11)).unwrap();
        dm.fail_at = Some(FailPoint::CommitHeaderSync);
        assert!(dm.crash_point_commit_without_copy().is_err());
        assert!(dm
            .sync()
            .unwrap_err()
            .to_string()
            .contains("previous sync failed"));
    }

    /// Q-74 review 4, blocker 2. After the read-back passed, the record on disk
    /// is replaced by an intact record of an older batch with the same seq and
    /// page id. The copy pass must refuse it: `StorageCorrupted`, the journal
    /// keeps its committed header, and the manager is poisoned.
    #[test]
    fn copy_pass_refuses_a_record_swapped_after_the_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let journal_file = dir.path().join("data.db.journal");
        let mut dm = JournaledDiskManager::open_or_create(dir.path().join("data.db")).unwrap();
        let id = dm.allocate_page().unwrap();
        dm.write_page(id, &page_filled(0x11)).unwrap();
        let old_record =
            std::fs::read(&journal_file).unwrap()[record_offset(0) as usize..].to_vec();
        assert_eq!(old_record.len(), RECORD_BYTES);
        dm.sync().unwrap();
        dm.write_page(id, &page_filled(0x22)).unwrap();
        dm.swap_after_read_back = Some((0, old_record));

        let error = dm.sync().unwrap_err();
        assert!(matches!(error, Error::StorageCorrupted(_)), "{error}");
        let journal = std::fs::read(&journal_file).unwrap();
        assert_eq!(journal[10], 1, "the committed header is kept");
        assert!(dm
            .sync()
            .unwrap_err()
            .to_string()
            .contains("a previous sync failed"));
    }
}
