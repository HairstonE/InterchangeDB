//! Manifest file for tracking SSTable level assignments.
//!
//! The manifest is an append-only text file. Each line is one of:
//! - `ADD level sst_id first_key_hex last_key_hex file_size entry_count`
//! - `DEL sst_id`
//! - `SWAP rec;rec;...;END`, where each `rec` is a `DEL` or `ADD` body above.
//!   One compaction is one line, so a crash applies all of it or none: a torn
//!   line has no `END` and replay rejects it as corruption (Q-69).
//!
//! On startup, the manifest is replayed to reconstruct the `LevelState`.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::common::error::{Error, Result};
use crate::common::fatal::fatal_exit;
use crate::engines::lsm::config::MAX_LEVEL_COUNT;
use crate::engines::lsm::sstable::SSTableMeta;

/// Encode bytes as lowercase hex string.
fn hex_encode(data: &[u8]) -> String {
    let mut s = String::with_capacity(data.len() * 2);
    for byte in data {
        s.push_str(&format!("{byte:02x}"));
    }
    s
}

/// Decode a hex string to bytes. Only lowercase digits, as `hex_encode`
/// writes them: `from_str_radix` alone would also take a leading `+`.
fn hex_decode(s: &str) -> std::result::Result<Vec<u8>, String> {
    if !s
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err("not lowercase hex digits".into());
    }
    if s.len() % 2 != 0 {
        return Err("odd-length hex string".into());
    }
    let mut bytes = Vec::with_capacity(s.len() / 2);
    for i in (0..s.len()).step_by(2) {
        let byte = u8::from_str_radix(&s[i..i + 2], 16)
            .map_err(|e| format!("invalid hex at offset {i}: {e}"))?;
        bytes.push(byte);
    }
    Ok(bytes)
}

/// Parse an unsigned decimal as `Display` writes it: ASCII digits only
/// (`parse` alone would also take a leading `+`).
fn parse_decimal(token: &str) -> Option<u64> {
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    token.parse().ok()
}

/// Tracks which SSTables belong to which levels.
#[derive(Clone)]
pub struct LevelState {
    /// `levels[0]` = L0 SSTables, `levels[1]` = L1, etc.
    /// L0 may have overlapping key ranges; L1+ are non-overlapping.
    pub levels: Vec<Vec<SSTableMeta>>,
    /// Next SSTable ID to assign.
    pub next_sst_id: u64,
}

impl Default for LevelState {
    fn default() -> Self {
        Self::new()
    }
}

impl LevelState {
    /// Create an empty level state.
    pub fn new() -> Self {
        Self {
            levels: vec![Vec::new(); MAX_LEVEL_COUNT],
            next_sst_id: 1,
        }
    }

    /// Allocate the next SSTable ID.
    pub fn next_id(&mut self) -> u64 {
        let id = self.next_sst_id;
        self.next_sst_id += 1;
        id
    }

    /// Total disk size across all levels.
    pub fn total_disk_size(&self) -> u64 {
        self.levels
            .iter()
            .flat_map(|level| level.iter())
            .map(|meta| meta.file_size)
            .sum()
    }

    /// Size of a specific level in bytes.
    pub fn level_size(&self, level: usize) -> u64 {
        assert!(
            level < MAX_LEVEL_COUNT,
            "level {level} >= {MAX_LEVEL_COUNT}"
        );
        self.levels[level].iter().map(|m| m.file_size).sum()
    }
}

/// The L1+ invariant (Q-70), both rules in one place: each file has first key
/// <= last key, and within one level the files are in key order and their
/// ranges do not overlap. `get` binary-searches these levels, so a violation
/// makes committed keys read as absent. The writer side (compaction, before
/// its SWAP line) runs the same function as the reader side (open), so
/// nothing is written that open would refuse. A damaged manifest or table is
/// input, not a programmer error, so this returns `StorageCorrupted`.
pub(super) fn check_level_ordered(level: usize, files: &[SSTableMeta]) -> Result<()> {
    assert!(level >= 1, "L0 may overlap; only L1+ is checked");
    for file in files {
        if file.first_key > file.last_key {
            return Err(Error::StorageCorrupted(format!(
                "L{level} SSTable {} has first key above last key",
                file.path.display()
            )));
        }
    }
    for pair in files.windows(2) {
        if pair[0].last_key >= pair[1].first_key {
            return Err(Error::StorageCorrupted(format!(
                "L{level} SSTables {} and {} overlap or are out of key order",
                pair[0].path.display(),
                pair[1].path.display()
            )));
        }
    }
    Ok(())
}

/// Bytes read per step when `complete_line_end` scans backward for a newline.
const TAIL_SCAN_CHUNK_BYTES: u64 = 64 * 1024;

/// Longest `ADD` record the writer can emit, without a separator. Fields:
/// `"ADD "` (4), level (1 digit, below `MAX_LEVEL_COUNT`), id and file_size
/// and entry_count (up to 20 digits each, u64), two keys of up to `u16::MAX`
/// bytes each (the SSTable key length is a u16) at 2 hex digits per byte,
/// and 5 single spaces between the 6 arguments after the command.
const MANIFEST_ADD_RECORD_BYTES_MAX: usize = 4 + 1 + 3 * 20 + 2 * 2 * 65535 + 5;

/// Records one `SWAP` line is sized for: the derivation of the byte bound
/// below, NOT a limit, since nothing counts records. A compaction swaps out
/// at most the 4 L0 tables plus the L1 tables they overlap (L1 holds about
/// 10x L0, so about 40 tables of the 4 MiB target) and writes about as many;
/// 256 is more than twice that.
const MANIFEST_SWAP_RECORDS_MAX: usize = 256;

/// Longest complete manifest line, newline included: `"SWAP "` (5), the
/// records each followed by `;`, then `"END"` (3) and the newline. A longer
/// complete line cannot come from the writer, so it is corruption, and
/// replay never reads more than this for one line. The writer enforces the
/// same bound on bytes (`Manifest::log_swap`), so it never writes a line the
/// reader would refuse.
const MANIFEST_LINE_BYTES_MAX: usize =
    5 + MANIFEST_SWAP_RECORDS_MAX * (MANIFEST_ADD_RECORD_BYTES_MAX + 1) + 3 + 1;

/// The offset just after the last `\n` in the first `file_length` bytes of
/// `file`; 0 when there is none (empty file, or the whole file is a torn
/// tail). Scans backward in fixed chunks, so it never holds more than one
/// chunk, however long the torn tail is. The cursor is
/// left wherever the scan ends (the handle appends, so writes still go to
/// the end).
fn complete_line_end(mut file: &File, file_length: u64) -> Result<u64> {
    let mut chunk = vec![0u8; TAIL_SCAN_CHUNK_BYTES as usize];
    let mut end = file_length;
    // The loop bound is the chunk count for this length.
    for _ in 0..file_length.div_ceil(TAIL_SCAN_CHUNK_BYTES) {
        let start = end.saturating_sub(TAIL_SCAN_CHUNK_BYTES);
        let window = &mut chunk[..(end - start) as usize];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(window)?;
        // `contains` is std's optimized byte search; the slower `rposition`
        // runs only on the one chunk that has a newline.
        if window.contains(&b'\n') {
            let position = window.iter().rposition(|&b| b == b'\n').expect("contains");
            return Ok(start + position as u64 + 1);
        }
        end = start;
    }
    assert_eq!(end, 0, "the scan covers the whole file");
    Ok(0)
}

/// Append-only manifest file.
pub struct Manifest {
    path: PathBuf,
    file: File,
    /// One-shot failpoint (test support): after this many more appends, the
    /// next append writes half its line, then fails.
    appends_before_failure: Option<u32>,
    /// Bytes of torn tail cut at open; 0 when the manifest was intact.
    torn_tail_bytes_cut: u64,
    /// The longest line `log_swap` writes; `MANIFEST_LINE_BYTES_MAX` outside
    /// tests, which lower it to reach the refusal cheaply.
    line_bytes_max: usize,
}

/// A sync inside `Manifest::open` that a test can make fail (Q-69).
#[doc(hidden)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OpenSyncFailpoint {
    /// The file sync, which runs on every open.
    File,
    /// The directory sync that makes the MANIFEST entry durable.
    Directory,
}

impl Manifest {
    /// Create or open a manifest file. If the file exists, replay it to
    /// reconstruct state. If not, create a new empty manifest. A failed sync
    /// here is FATAL, like every manifest write: a returned error would let
    /// the caller go on from a state a power cut can undo.
    // NOTE: unit tests only. It skips the reader check that `LsmTree::open`
    // makes between `plan` and `apply`, which is fine for parser unit tests.
    #[cfg(test)]
    fn open(path: &Path, sst_dir: &Path) -> Result<(Self, LevelState)> {
        Self::plan(path, sst_dir)?.apply(None)
    }

    /// Whether MANIFEST exists. It must be a regular file: a symlink or
    /// directory would send the cut and the appends somewhere else. Only
    /// NotFound means "no manifest"; any other error must surface (Q-69).
    /// Changes nothing.
    fn refuse_irregular(path: &Path) -> Result<bool> {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_file() => Ok(true),
            Ok(_) => Err(Error::StorageCorrupted(format!(
                "MANIFEST {} is not a regular file",
                path.display()
            ))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Phase 1 of an open: every check that can refuse. READ ONLY: it changes
    /// nothing on disk, so an error here leaves the disk byte-identical. The
    /// caller may check more (`LsmTree` opens the real SSTable readers) before
    /// it calls `ManifestPlan::apply`, which is phase 2.
    ///
    /// The rule: every check that can refuse runs before the first change to
    /// the disk, and after the first change nothing returns an error (a
    /// failure aborts through `fatal_exit`).
    pub(super) fn plan(path: &Path, sst_dir: &Path) -> Result<ManifestPlan> {
        // ---- Phase 1: read only. May return errors; changes nothing. ----
        let manifest_exists = Self::refuse_irregular(path)?;
        // An existing tree needs its `sst` directory, listable. A new tree
        // may have none yet (it is created in phase 2); if one is there it
        // must be listable and hold no tables (they would be orphaned).
        // `symlink_metadata` so a dangling symlink counts as present.
        let sst_dir_present = manifest_exists
            || match std::fs::symlink_metadata(sst_dir) {
                Ok(_) => true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => return Err(e.into()),
            };
        let sst_files = if sst_dir_present {
            list_directory(sst_dir)?
        } else {
            Vec::new()
        };
        if !manifest_exists
            && sst_files
                .iter()
                .any(|file| file.extension().and_then(|s| s.to_str()) == Some("sst"))
        {
            // Opening an empty tree here would orphan every table.
            return Err(Error::StorageCorrupted(format!(
                "MANIFEST is missing but SSTable files exist in {}",
                sst_dir.display()
            )));
        }

        let mut state = LevelState::new();
        let mut complete_end: u64 = 0;
        let mut torn_tail_bytes_cut: u64 = 0;
        // The ONE handle: used for the replay, the cut, the sync and every
        // later append. Appends use O_APPEND, so they land at the end of the
        // file whatever the cut did to the cursor.
        let file = if manifest_exists {
            // Trust assumption: no other process changes the data directory
            // during an open, so MANIFEST stays the regular file checked above.
            let file = OpenOptions::new().read(true).append(true).open(path)?;
            // The torn tail (Q-69): bytes after the last newline. It may
            // hold any bytes, so it is never read: its length is plain
            // arithmetic. It is not replayed and is cut away before any
            // append. Only the complete lines `[0, complete_end)` are replayed.
            let file_length = file.metadata()?.len();
            complete_end = complete_line_end(&file, file_length)?;
            (&file).seek(SeekFrom::Start(0))?;
            torn_tail_bytes_cut = file_length - complete_end;
            let mut reader = BufReader::new((&file).take(complete_end));
            let mut line = Vec::new();
            let mut line_number: u64 = 0;
            loop {
                line.clear();
                // One more byte than the bound, so a line over it is seen.
                let bytes_read = (&mut reader)
                    .take(MANIFEST_LINE_BYTES_MAX as u64 + 1)
                    .read_until(b'\n', &mut line)?;
                if bytes_read == 0 {
                    break;
                }
                line_number += 1;
                if bytes_read > MANIFEST_LINE_BYTES_MAX {
                    return Err(Error::StorageCorrupted(format!(
                        "manifest line {line_number} is longer than {MANIFEST_LINE_BYTES_MAX} bytes"
                    )));
                }
                // The region ends at a newline, so a short line ends in one.
                assert_eq!(line.last(), Some(&b'\n'));
                // The grammar (see `replay_line`) is printable ASCII; check
                // that ONCE per line, before any tokenizing. The closing
                // newline is the only control byte allowed.
                let text = &line[..line.len() - 1];
                if !text.iter().all(|b| (0x20..0x7f).contains(b)) {
                    return Err(Error::StorageCorrupted(format!(
                        "manifest line {line_number} is not printable ASCII"
                    )));
                }
                let text = std::str::from_utf8(text).expect("printable ASCII is UTF-8");
                // Name the line (1-based) in every corruption error.
                replay_line(text, &mut state, sst_dir).map_err(|e| match e {
                    Error::StorageCorrupted(message) => {
                        Error::StorageCorrupted(format!("manifest line {line_number}: {message}"))
                    }
                    other => other,
                })?;
            }
            Some(file)
        } else {
            None
        };

        // Replay appends in log order, but L1+ must be in key order (Q-70).
        // Sorted here so the readers and `apply` see the final layout, then
        // checked: overlap is refused with nothing changed on disk.
        for (level, files) in state.levels.iter_mut().enumerate().skip(1) {
            files.sort_by(|a, b| a.first_key.cmp(&b.first_key));
            check_level_ordered(level, files)?;
        }

        // A listed table must be a regular file: a symlink could point at a
        // `.tmp` that the sweep in `apply` deletes. NotFound is "missing" (the
        // manifest is the source of truth, so the keys are lost). Checked
        // here, not by the caller, so every opener refuses before `apply`. A
        // damaged table is found by the caller's real reader open (the full
        // scan of data blocks is an accepted limit).
        for meta in state.levels.iter().flatten() {
            match std::fs::symlink_metadata(&meta.path) {
                Ok(metadata) if metadata.is_file() => {}
                Ok(_) => {
                    return Err(Error::StorageCorrupted(format!(
                        "manifest lists SSTable {} but it is not a regular file",
                        meta.path.display()
                    )));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(Error::StorageCorrupted(format!(
                        "manifest lists SSTable {} but the file is missing",
                        meta.path.display()
                    )));
                }
                Err(e) => return Err(e.into()),
            }
        }

        Ok(ManifestPlan {
            path: path.to_path_buf(),
            sst_dir: sst_dir.to_path_buf(),
            file,
            state,
            complete_end,
            torn_tail_bytes_cut,
            sst_files,
        })
    }
}

/// The result of `Manifest::plan`: the one MANIFEST handle (`None` for a new
/// tree), the replayed state and what phase 2 must do. Nothing here has
/// changed the disk.
pub struct ManifestPlan {
    path: PathBuf,
    sst_dir: PathBuf,
    file: Option<File>,
    state: LevelState,
    complete_end: u64,
    torn_tail_bytes_cut: u64,
    sst_files: Vec<PathBuf>,
}

impl ManifestPlan {
    /// The live tables the manifest lists.
    pub(super) fn state(&self) -> &LevelState {
        &self.state
    }

    /// Phase 2: the changes. Only a new tree's creation can return an error
    /// (nothing durable exists yet); from the ABORT LINE on, every failure
    /// aborts.
    pub(super) fn apply(
        self,
        failpoint: Option<OpenSyncFailpoint>,
    ) -> Result<(Manifest, LevelState)> {
        let Self {
            path,
            sst_dir,
            file,
            state,
            complete_end,
            torn_tail_bytes_cut,
            sst_files,
        } = self;
        let path = path.as_path();
        // ---- Phase 2: changes. ----
        // A NEW tree creates its directories and file first. Nothing durable
        // exists yet, so these failures return an error.
        let file = match file {
            Some(file) => file,
            None => {
                std::fs::create_dir_all(crate::common::fs::parent_directory(path))?;
                std::fs::create_dir_all(&sst_dir)?;
                OpenOptions::new().create(true).append(true).open(path)?
            }
        };
        // ABORT LINE: from here to the end of the open, nothing returns an
        // error. Every failure is `fatal_exit`, so an error can never follow
        // a cut that is not yet durable. Everything that can refuse, the real
        // SSTable readers included, ran before this point (`plan` and the
        // caller), so a refused open changes nothing, whatever is wrong with
        // a table.
        //
        // The cut: bytes cut = length - complete_end (0 when the manifest was
        // intact).
        if torn_tail_bytes_cut > 0 {
            // A failed cut leaves the tail in place; stop rather than append
            // after it. Nothing is printed: stderr may be a full pipe.
            file.set_len(complete_end).unwrap_or_else(|e| {
                fatal_exit(&format_args!(
                    "LSM manifest {} torn-tail cut failed: {e}",
                    path.display()
                ))
            });
        }
        // ALWAYS sync the file once, after the optional cut: whether the tail
        // was torn, intact or the file is new. A cut by an opener that died
        // before its sync is invisible to this one (the tail looks intact),
        // so only an unconditional sync makes the file's length durable
        // before anything appends. A failure is FATAL.
        let file_synced = if failpoint == Some(OpenSyncFailpoint::File) {
            Err(std::io::Error::other("injected file fsync failure"))
        } else {
            file.sync_all()
        };
        file_synced.unwrap_or_else(|e| {
            fatal_exit(&format_args!(
                "LSM manifest {} open sync failed: {e}",
                path.display()
            ))
        });
        // Q-69: make the manifest's own directory entry durable. Without it a
        // power cut can drop the file whose lines were each fsynced.
        let directory = crate::common::fs::parent_directory(path);
        let directory_synced = if failpoint == Some(OpenSyncFailpoint::Directory) {
            Err(std::io::Error::other("injected directory fsync failure").into())
        } else {
            crate::common::fs::sync_directory(directory)
        };
        directory_synced.unwrap_or_else(|e| {
            fatal_exit(&format_args!(
                "LSM manifest directory fsync of {} failed: {e}",
                directory.display()
            ))
        });

        // Sweep orphan `.sst.tmp` files left by a crash mid-flush. They have
        // no manifest entries, so they're unreferenced bytes. Best-effort:
        // a tmp we can't delete (permissions, locked file) is ignored, not
        // returned and not fatal; recovery correctness doesn't depend on
        // these being gone.
        for file in &sst_files {
            if file.extension().and_then(|s| s.to_str()) == Some("tmp") {
                let _ = std::fs::remove_file(file);
            }
        }

        Ok((
            Manifest {
                path: path.to_path_buf(),
                file,
                appends_before_failure: None,
                line_bytes_max: MANIFEST_LINE_BYTES_MAX,
                torn_tail_bytes_cut,
            },
            state,
        ))
    }
}

impl Manifest {
    /// Bytes of torn tail that `open` cut away; 0 when none. Recovery prints
    /// nothing (a full stderr pipe could block it), so tests read this.
    pub fn torn_tail_bytes_cut(&self) -> u64 {
        self.torn_tail_bytes_cut
    }

    /// Record that an SSTable was added to a level.
    pub fn log_add(&mut self, level: usize, meta: &SSTableMeta) {
        self.append_line(&format!("{}\n", add_record(level, meta)));
    }

    /// Record that an SSTable was deleted.
    pub fn log_del(&mut self, sst_id: u64) {
        self.append_line(&format!("DEL {sst_id}\n"));
    }

    /// Record a compaction: `deleted` leave and `added` join `level`, as one
    /// line with one fsync.
    /// A line over the bound is refused BEFORE any byte is written, with an
    /// ordinary error: the reader would call it corruption and the tree could
    /// never reopen, but nothing has changed yet, so the compaction fails
    /// cleanly.
    pub fn log_swap(&mut self, level: usize, deleted: &[u64], added: &[SSTableMeta]) -> Result<()> {
        let mut line = String::from("SWAP ");
        for id in deleted {
            line.push_str(&format!("DEL {id};"));
        }
        for meta in added {
            line.push_str(&add_record(level, meta));
            line.push(';');
        }
        line.push_str("END\n");
        if line.len() > self.line_bytes_max {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "manifest SWAP line is {} bytes, over the {} byte bound",
                    line.len(),
                    self.line_bytes_max
                ),
            )));
        }
        self.append_line(&line);
        Ok(())
    }

    /// Append one line and fsync so it is durable. The manifest is the source
    /// of truth for which SSTables exist; losing an entry orphans an SSTable
    /// file invisible to recovery (silent data loss). A failed write or sync
    /// is FATAL: a partial line may be on disk, and a later append would make
    /// the manifest unreopenable, so nothing writes after a failure (Q-69).
    fn append_line(&mut self, line: &str) {
        // Paired with the refusal in `log_swap`: no other line comes near it.
        assert!(line.len() <= MANIFEST_LINE_BYTES_MAX && line.ends_with('\n'));
        let inject_failure = match self.appends_before_failure {
            Some(0) => {
                self.appends_before_failure = None;
                true
            }
            Some(remaining) => {
                self.appends_before_failure = Some(remaining - 1);
                false
            }
            None => false,
        };
        let result = if inject_failure {
            let half = line.len() / 2;
            let _ = self.file.write_all(&line.as_bytes()[..half]);
            Err(std::io::Error::other("injected manifest write failure"))
        } else {
            self.file
                .write_all(line.as_bytes())
                .and_then(|()| self.file.flush())
                .and_then(|()| self.file.sync_all())
        };
        result.unwrap_or_else(|e| {
            fatal_exit(&format_args!(
                "LSM manifest {} append failed: {e}",
                self.path.display()
            ))
        });
    }

    /// Lower the longest line `log_swap` writes (test support).
    #[doc(hidden)]
    pub fn set_line_bytes_max(&mut self, bytes: usize) {
        self.line_bytes_max = bytes;
    }

    /// Let `appends_to_skip` appends succeed, then make the next one write
    /// half its line and fail (test support).
    #[doc(hidden)]
    pub fn arm_append_failure(&mut self, appends_to_skip: u32) {
        self.appends_before_failure = Some(appends_to_skip);
    }

    /// Path to the manifest file.
    #[allow(dead_code)]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Paths in `sst_dir`. Every listing error, including a missing directory
/// and one yielded while iterating, is returned, never read as "no SSTables":
/// a new tree with no directory yet is decided by the caller.
fn list_directory(sst_dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(sst_dir)? {
        files.push(entry?.path());
    }
    Ok(files)
}

/// The text of one `ADD` record, without a newline.
fn add_record(level: usize, meta: &SSTableMeta) -> String {
    format!(
        "ADD {} {} {} {} {} {}",
        level,
        meta.id,
        hex_encode(&meta.first_key),
        hex_encode(&meta.last_key),
        meta.file_size,
        meta.entry_count
    )
}

/// Replay one manifest line (without its newline) into the level state.
///
/// Grammar. The writer emits exactly this, so anything else is corruption:
/// ```text
/// line   = add | del | swap            printable ASCII, no other whitespace
/// add    = "ADD " level " " id " " first_hex " " last_hex " " size " " count
/// del    = "DEL " id
/// swap   = "SWAP " { (del | add) ";" } "END"
/// tokens are separated by exactly one space; numbers are ASCII digits;
/// hex is lowercase digits.
/// ```
fn replay_line(line: &str, state: &mut LevelState, sst_dir: &Path) -> Result<()> {
    // Lazy iterators only: a line is up to `MANIFEST_LINE_BYTES_MAX` bytes and
    // may be all separators, so nothing here collects its tokens. Memory is
    // the line plus one decoded record.
    let mut fields = line.split(' ');
    let wrong_fields = |command: &str, expected: usize| {
        Error::StorageCorrupted(format!(
            "manifest {command} line does not have {expected} fields: {line}"
        ))
    };

    match fields.next() {
        Some("SWAP") => {
            // The `END` marker proves the line was written whole.
            let body = line
                .strip_prefix("SWAP ")
                .and_then(|rest| rest.strip_suffix("END"))
                .ok_or_else(|| Error::StorageCorrupted(format!("torn manifest SWAP: {line}")))?;
            // Every record ends with `;`, so a non-empty body does too and
            // the split leaves one empty piece after the last `;`.
            if !body.is_empty() && !body.ends_with(';') {
                return Err(Error::StorageCorrupted(format!(
                    "manifest SWAP body does not end with ';': {line}"
                )));
            }
            for record in body.split_terminator(';') {
                // Only DEL and ADD parts: no nested SWAP, no other word.
                if !matches!(record.split(' ').next(), Some("DEL" | "ADD")) {
                    return Err(Error::StorageCorrupted(format!(
                        "manifest SWAP part is not DEL or ADD: {record}"
                    )));
                }
                replay_line(record, state, sst_dir)?;
            }
        }

        Some("ADD") => {
            let mut field = || fields.next().ok_or_else(|| wrong_fields("ADD", 7));
            let (level, sst_id, first_key, last_key, file_size, entry_count) =
                (field()?, field()?, field()?, field()?, field()?, field()?);
            if fields.next().is_some() {
                return Err(wrong_fields("ADD", 7));
            }
            let level = parse_decimal(level)
                .and_then(|level| usize::try_from(level).ok())
                .ok_or_else(|| Error::StorageCorrupted(format!("bad level: {level}")))?;
            let sst_id = parse_decimal(sst_id)
                .ok_or_else(|| Error::StorageCorrupted(format!("bad sst_id: {sst_id}")))?;
            let first_key = hex_decode(first_key)
                .map_err(|e| Error::StorageCorrupted(format!("bad first_key hex: {e}")))?;
            let last_key = hex_decode(last_key)
                .map_err(|e| Error::StorageCorrupted(format!("bad last_key hex: {e}")))?;
            let file_size = parse_decimal(file_size)
                .ok_or_else(|| Error::StorageCorrupted(format!("bad file_size: {file_size}")))?;
            let entry_count = parse_decimal(entry_count).ok_or_else(|| {
                Error::StorageCorrupted(format!("bad entry_count: {entry_count}"))
            })?;

            // A damaged manifest is input, not a programmer error.
            if level >= MAX_LEVEL_COUNT {
                return Err(Error::StorageCorrupted(format!(
                    "ADD level {level} is not below the maximum {MAX_LEVEL_COUNT}"
                )));
            }

            // Refused where the ADD is parsed: a later DEL of the entry must
            // not hide an inverted range from the level check (Q-70).
            if first_key > last_key {
                return Err(Error::StorageCorrupted(format!(
                    "first key above last key: {line}"
                )));
            }

            let path = sst_dir.join(format!("{sst_id:06}.sst"));
            let meta = SSTableMeta {
                id: sst_id,
                path,
                first_key,
                last_key,
                file_size,
                entry_count,
            };

            state.levels[level].push(meta);

            // Track the maximum SSTable ID seen.
            if sst_id >= state.next_sst_id {
                state.next_sst_id = sst_id
                    .checked_add(1)
                    .ok_or_else(|| Error::StorageCorrupted(format!("sst_id {sst_id} overflows")))?;
            }
        }

        Some("DEL") => {
            let sst_id = fields.next().ok_or_else(|| wrong_fields("DEL", 2))?;
            if fields.next().is_some() {
                return Err(wrong_fields("DEL", 2));
            }
            let sst_id = parse_decimal(sst_id)
                .ok_or_else(|| Error::StorageCorrupted(format!("bad sst_id: {sst_id}")))?;

            // Remove the SSTable from whichever level it's in.
            for level in &mut state.levels {
                level.retain(|m| m.id != sst_id);
            }
        }

        _ => {
            return Err(Error::StorageCorrupted(format!(
                "unknown manifest command: {line}"
            )));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// Every path under `dir` with its kind and length, sorted: equal before
    /// and after means a refused open changed nothing on disk.
    fn snapshot(dir: &Path) -> Vec<(PathBuf, String)> {
        fn walk(dir: &Path, out: &mut Vec<(PathBuf, String)>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let metadata = std::fs::symlink_metadata(&path).unwrap();
                let kind = if metadata.is_dir() { "dir" } else { "file" };
                out.push((path.clone(), format!("{kind} {}", metadata.len())));
                if metadata.is_dir() {
                    walk(&path, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(dir, &mut out);
        out.sort();
        out
    }

    fn setup() -> (TempDir, PathBuf, PathBuf) {
        let dir = TempDir::new().unwrap();
        let manifest_path = dir.path().join("MANIFEST");
        let sst_dir = dir.path().join("sst");
        std::fs::create_dir_all(&sst_dir).unwrap();
        (dir, manifest_path, sst_dir)
    }

    #[test]
    fn add_with_out_of_range_level_is_corruption_not_a_panic() {
        let (_dir, manifest_path, sst_dir) = setup();
        std::fs::write(&manifest_path, "ADD 99 1 61 62 100 1\n").unwrap();
        match Manifest::open(&manifest_path, &sst_dir) {
            Err(Error::StorageCorrupted(message)) => {
                assert!(message.contains("line 1"), "{message}")
            }
            _ => panic!("expected StorageCorrupted"),
        }
    }

    /// An SSTable path that cannot be listed (here a regular file, so
    /// `read_dir` fails with NotADirectory for any user, root included) is an
    /// error, never "no SSTables", and open changes nothing on disk.
    #[test]
    fn unlistable_sst_dir_is_an_error_and_creates_no_manifest() {
        let (dir, manifest_path, _sst_dir) = setup();
        let not_a_dir = dir.path().join("sst_is_a_file");
        std::fs::write(&not_a_dir, b"x").unwrap();
        let before = snapshot(dir.path());
        assert!(Manifest::open(&manifest_path, &not_a_dir).is_err());
        assert!(!manifest_path.exists(), "failed open created a MANIFEST");
        assert_eq!(snapshot(dir.path()), before);
    }

    /// Same failure with a MANIFEST that has a torn tail: its bytes must be
    /// unchanged (no cut) after the failed open.
    #[test]
    fn unlistable_sst_dir_leaves_a_torn_manifest_untouched() {
        let (dir, manifest_path, _sst_dir) = setup();
        let not_a_dir = dir.path().join("sst_is_a_file");
        std::fs::write(&not_a_dir, b"x").unwrap();
        let bytes = b"DEL 1\nDEL 2".to_vec();
        std::fs::write(&manifest_path, &bytes).unwrap();
        assert!(Manifest::open(&manifest_path, &not_a_dir).is_err());
        assert_eq!(std::fs::read(&manifest_path).unwrap(), bytes);
    }

    /// A SWAP inside a SWAP is corruption. The fixture is well formed except
    /// for the nesting, so only the explicit part check rejects it.
    #[test]
    fn nested_swap_is_corruption() {
        let (_dir, manifest_path, sst_dir) = setup();
        std::fs::write(&manifest_path, "SWAP SWAP END;END\n").unwrap();
        match Manifest::open(&manifest_path, &sst_dir) {
            Err(Error::StorageCorrupted(message)) => {
                assert!(message.contains("not DEL or ADD"), "{message}")
            }
            _ => panic!("expected StorageCorrupted"),
        }
    }

    /// A complete line with a non-ASCII hex key must be corruption, not a
    /// panic from slicing inside a character, bare or inside a SWAP.
    #[test]
    fn non_ascii_hex_is_corruption_not_a_panic() {
        for text in [
            "ADD 0 1 x\u{e9}z 61 100 1\n",
            "SWAP ADD 0 1 x\u{e9}z 61 100 1;END\n",
        ] {
            let (_dir, manifest_path, sst_dir) = setup();
            std::fs::write(&manifest_path, text).unwrap();
            match Manifest::open(&manifest_path, &sst_dir) {
                Err(Error::StorageCorrupted(_)) => {}
                _ => panic!("expected StorageCorrupted for {text:?}"),
            }
        }
    }

    /// A dangling symlink as the SSTable directory (an unmounted volume) is an
    /// error and creates no MANIFEST, directly and through the LSM open.
    #[cfg(unix)]
    #[test]
    fn dangling_symlink_sst_dir_is_an_error_and_creates_no_manifest() {
        let dir = TempDir::new().unwrap();
        let sst_link = dir.path().join("sst");
        std::os::unix::fs::symlink(dir.path().join("unmounted"), &sst_link).unwrap();
        let manifest_path = dir.path().join("MANIFEST");
        let before = snapshot(dir.path());
        assert!(Manifest::open(&manifest_path, &sst_link).is_err());
        assert!(!manifest_path.exists(), "failed open created a MANIFEST");
        assert!(crate::engines::lsm::LsmTree::open(dir.path()).is_err());
        assert!(
            !manifest_path.exists(),
            "failed LSM open created a MANIFEST"
        );
        assert_eq!(snapshot(dir.path()), before);
    }

    /// MANIFEST that is a symlink (dangling or to a valid manifest) or a
    /// directory is refused; nothing is created at a target and an existing
    /// target keeps its bytes.
    #[cfg(unix)]
    #[test]
    fn manifest_that_is_not_a_regular_file_is_refused() {
        let (dir, manifest_path, sst_dir) = setup();
        let target = dir.path().join("elsewhere");

        std::os::unix::fs::symlink(&target, &manifest_path).unwrap();
        let before = snapshot(dir.path());
        assert!(matches!(
            Manifest::open(&manifest_path, &sst_dir),
            Err(Error::StorageCorrupted(_))
        ));
        assert!(!target.exists(), "open created the symlink target");
        assert_eq!(snapshot(dir.path()), before);
        std::fs::remove_file(&manifest_path).unwrap();

        let valid = b"DEL 1\nDEL 2".to_vec();
        std::fs::write(&target, &valid).unwrap();
        std::os::unix::fs::symlink(&target, &manifest_path).unwrap();
        let before = snapshot(dir.path());
        assert!(matches!(
            Manifest::open(&manifest_path, &sst_dir),
            Err(Error::StorageCorrupted(_))
        ));
        assert_eq!(std::fs::read(&target).unwrap(), valid);
        assert_eq!(snapshot(dir.path()), before);
        std::fs::remove_file(&manifest_path).unwrap();

        std::fs::create_dir(&manifest_path).unwrap();
        let before = snapshot(dir.path());
        assert!(matches!(
            Manifest::open(&manifest_path, &sst_dir),
            Err(Error::StorageCorrupted(_))
        ));
        assert!(manifest_path.is_dir());
        assert_eq!(snapshot(dir.path()), before);
    }

    /// A refused `LsmTree::open` leaves the directory as it found it: with a
    /// MANIFEST symlink and no `sst`, no `sst` is created.
    #[cfg(unix)]
    #[test]
    fn refused_lsm_open_creates_no_sst_dir() {
        let dir = TempDir::new().unwrap();
        std::os::unix::fs::symlink(dir.path().join("elsewhere"), dir.path().join("MANIFEST"))
            .unwrap();
        let before = snapshot(dir.path());
        assert!(crate::engines::lsm::LsmTree::open(dir.path()).is_err());
        assert!(!dir.path().join("sst").exists());
        assert_eq!(snapshot(dir.path()), before);
    }

    /// The grammar is strict: each of these complete lines is corruption,
    /// bare and as a part of a SWAP (where the part form applies).
    #[test]
    fn lines_outside_the_grammar_are_corruption() {
        let lines = [
            "DEL\t1\n",
            "DEL  1\n",
            "DEL 1 \n",
            " DEL 1\n",
            "DEL 1\r\n",
            "DEL\x0b1\n",
            "DEL\x0c1\n",
            "DEL\u{a0}1\n",
            "DEL +1\n",
            "ADD 0 1 +f 61 100 1\n",
            "ADD 0 1 6A 6B 100 1\n",
            "\n",
            "SWAP DEL\u{a0}1;END\n",
            "SWAP DEL\t1;END\n",
            "SWAP DEL  1;END\n",
            "SWAP DEL 1;;END\n",
            "SWAP DEL 1END\n",
        ];
        for text in lines {
            let (_dir, manifest_path, sst_dir) = setup();
            // The table every fixture names exists, so only the grammar can
            // refuse the line, never a missing file.
            std::fs::write(sst_dir.join("000001.sst"), b"").unwrap();
            std::fs::write(&manifest_path, text).unwrap();
            match Manifest::open(&manifest_path, &sst_dir) {
                Err(Error::StorageCorrupted(message)) => {
                    assert!(message.contains("manifest line 1"), "{text:?}: {message}");
                    assert!(!message.contains("is missing"), "{text:?}: {message}");
                }
                _ => panic!("expected StorageCorrupted for {text:?}"),
            }
        }
        let (_dir, manifest_path, sst_dir) = setup();
        std::fs::write(
            &manifest_path,
            "ADD 0 1 61 62 100 1\nSWAP DEL 1;END\nSWAP END\n",
        )
        .unwrap();
        assert!(Manifest::open(&manifest_path, &sst_dir).is_ok());
    }

    /// Appends after a cut land right after the last complete line, and they
    /// go through the handle opened BEFORE the cut: after the open, MANIFEST
    /// is renamed away and an append still reaches the same (renamed) file. A
    /// second open by path would find nothing at MANIFEST.
    #[cfg(unix)]
    #[test]
    fn append_after_a_cut_lands_after_the_last_complete_line_through_one_handle() {
        let (dir, manifest_path, sst_dir) = setup();
        std::fs::write(&manifest_path, b"DEL 1\nDEL 2\nDEL 3").unwrap();
        let (mut manifest, _state) = Manifest::open(&manifest_path, &sst_dir).unwrap();
        assert_eq!(manifest.torn_tail_bytes_cut(), 5);
        assert_eq!(std::fs::read(&manifest_path).unwrap(), b"DEL 1\nDEL 2\n");

        let moved = dir.path().join("MANIFEST.moved");
        std::fs::rename(&manifest_path, &moved).unwrap();
        manifest.log_del(9);
        assert!(!manifest_path.exists(), "an append re-opened by path");
        assert_eq!(std::fs::read(&moved).unwrap(), b"DEL 1\nDEL 2\nDEL 9\n");
    }

    /// Q-69, path 3 (direct `Manifest::open`, not through `LsmTree`): a listed
    /// table that is gone plus a torn tail. The open must refuse naming the
    /// table, and must NOT cut the tail: MANIFEST bytes and the directory
    /// stay identical.
    #[test]
    fn open_refuses_a_missing_listed_table_before_cutting_the_tail() {
        let (_dir, manifest_path, sst_dir) = setup();
        std::fs::write(&manifest_path, "ADD 0 1 61 62 100 1\nADD 0 2 6").unwrap();
        let bytes_before = std::fs::read(&manifest_path).unwrap();
        let before = snapshot(_dir.path());
        match Manifest::open(&manifest_path, &sst_dir) {
            Err(Error::StorageCorrupted(message)) => {
                assert!(message.contains("000001.sst"), "{message}");
                assert!(message.contains("is missing"), "{message}");
            }
            _ => panic!("expected StorageCorrupted for a missing listed table"),
        }
        assert_eq!(std::fs::read(&manifest_path).unwrap(), bytes_before);
        assert_eq!(snapshot(_dir.path()), before);
    }

    #[test]
    fn create_new_manifest() {
        let (_dir, manifest_path, sst_dir) = setup();
        let (_manifest, state) = Manifest::open(&manifest_path, &sst_dir).unwrap();
        assert_eq!(state.next_sst_id, 1);
        for level in &state.levels {
            assert!(level.is_empty());
        }
    }

    #[test]
    fn add_and_replay() {
        let (_dir, manifest_path, sst_dir) = setup();

        // Write some entries.
        {
            let (mut manifest, _state) = Manifest::open(&manifest_path, &sst_dir).unwrap();
            let meta = SSTableMeta {
                id: 1,
                path: sst_dir.join("000001.sst"),
                first_key: b"alice".to_vec(),
                last_key: b"charlie".to_vec(),
                file_size: 4096,
                entry_count: 10,
            };
            manifest.log_add(0, &meta);

            let meta2 = SSTableMeta {
                id: 2,
                path: sst_dir.join("000002.sst"),
                first_key: b"dave".to_vec(),
                last_key: b"frank".to_vec(),
                file_size: 8192,
                entry_count: 20,
            };
            manifest.log_add(1, &meta2);
        }

        // Reopen and verify replay. Open refuses a listed table that is gone.
        std::fs::write(sst_dir.join("000001.sst"), b"").unwrap();
        std::fs::write(sst_dir.join("000002.sst"), b"").unwrap();
        let (_manifest, state) = Manifest::open(&manifest_path, &sst_dir).unwrap();
        assert_eq!(state.next_sst_id, 3);
        assert_eq!(state.levels[0].len(), 1);
        assert_eq!(state.levels[0][0].id, 1);
        assert_eq!(state.levels[1].len(), 1);
        assert_eq!(state.levels[1][0].id, 2);
    }

    #[test]
    fn add_and_delete() {
        let (_dir, manifest_path, sst_dir) = setup();

        {
            let (mut manifest, _state) = Manifest::open(&manifest_path, &sst_dir).unwrap();
            let meta = SSTableMeta {
                id: 1,
                path: sst_dir.join("000001.sst"),
                first_key: b"a".to_vec(),
                last_key: b"z".to_vec(),
                file_size: 4096,
                entry_count: 5,
            };
            manifest.log_add(0, &meta);
            manifest.log_del(1);
        }

        let (_manifest, state) = Manifest::open(&manifest_path, &sst_dir).unwrap();
        // SSTable 1 was added then deleted — should not appear.
        assert!(state.levels[0].is_empty());
        assert_eq!(state.next_sst_id, 2);
    }

    #[test]
    fn total_disk_size() {
        let state = LevelState {
            levels: vec![
                vec![SSTableMeta {
                    id: 1,
                    path: PathBuf::from("a.sst"),
                    first_key: vec![],
                    last_key: vec![],
                    file_size: 1000,
                    entry_count: 0,
                }],
                vec![SSTableMeta {
                    id: 2,
                    path: PathBuf::from("b.sst"),
                    first_key: vec![],
                    last_key: vec![],
                    file_size: 2000,
                    entry_count: 0,
                }],
            ],
            next_sst_id: 3,
        };
        assert_eq!(state.total_disk_size(), 3000);
    }

    /// Q-69, path 3: a valid manifest followed by a 1 GiB torn tail (a sparse
    /// hole, so it costs no disk). Replay must cut it without reading it
    /// into memory. Memory cannot be asserted directly, so this is the
    /// structural check: buffering 1 GiB of tail would take far longer than
    /// the seconds asserted here, even in a debug build (the backward scan
    /// reads 64 KiB at a time and finds the newline at the start of the tail).
    #[test]
    fn a_huge_torn_tail_is_cut_without_buffering_it() {
        let (_dir, manifest_path, sst_dir) = setup();
        let valid = b"DEL 1\nDEL 2\n";
        std::fs::write(&manifest_path, valid).unwrap();
        let file = OpenOptions::new()
            .append(true)
            .open(&manifest_path)
            .unwrap();
        // One non-newline byte, then a hole of zeros to 1 GiB in total.
        (&file).write_all(b"D").unwrap();
        let tail_bytes: u64 = 1 << 30;
        file.set_len(valid.len() as u64 + tail_bytes).unwrap();
        drop(file);

        let started = std::time::Instant::now();
        let (manifest, _state) = Manifest::open(&manifest_path, &sst_dir).unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "open took {:?}",
            started.elapsed()
        );
        assert_eq!(manifest.torn_tail_bytes_cut(), tail_bytes);
        assert_eq!(std::fs::read(&manifest_path).unwrap(), valid);
    }

    /// Q-69, path 3: a complete line over `MANIFEST_LINE_BYTES_MAX` is
    /// corruption, found by reading at most the bound plus one byte, and
    /// nothing on disk changes. The line is a sparse file (zeros) ending in a
    /// newline; the length check runs before the character check.
    #[test]
    fn a_complete_line_over_the_bound_is_corruption_and_changes_nothing() {
        let (dir, manifest_path, sst_dir) = setup();
        std::fs::write(&manifest_path, b"DEL 1\n").unwrap();
        let file = OpenOptions::new()
            .append(true)
            .open(&manifest_path)
            .unwrap();
        file.set_len(6 + MANIFEST_LINE_BYTES_MAX as u64).unwrap();
        (&file).write_all(b"\n").unwrap();
        drop(file);
        let before = snapshot(dir.path());
        match Manifest::open(&manifest_path, &sst_dir) {
            Err(Error::StorageCorrupted(message)) => {
                assert!(message.contains("line 2"), "{message}");
                assert!(message.contains("longer than"), "{message}");
            }
            _ => panic!("expected StorageCorrupted"),
        }
        assert_eq!(snapshot(dir.path()), before);
    }

    /// Q-69, path 3: a line of exactly the bound is not too long (the bound
    /// is inclusive of the newline); the first failure is the grammar.
    #[test]
    fn a_line_of_exactly_the_bound_is_read_whole() {
        let (_dir, manifest_path, sst_dir) = setup();
        let mut bytes = vec![b'x'; MANIFEST_LINE_BYTES_MAX - 1];
        bytes.push(b'\n');
        std::fs::write(&manifest_path, &bytes).unwrap();
        match Manifest::open(&manifest_path, &sst_dir) {
            Err(Error::StorageCorrupted(message)) => {
                assert!(message.contains("unknown manifest command"), "{message}")
            }
            _ => panic!("expected StorageCorrupted"),
        }
    }

    /// Q-69, path 3: no newline at all and a nonzero length: the whole file
    /// is a torn tail and is cut to 0.
    #[test]
    fn a_file_with_no_newline_is_all_torn_tail() {
        let (_dir, manifest_path, sst_dir) = setup();
        std::fs::write(&manifest_path, b"DEL 1").unwrap();
        let (manifest, _state) = Manifest::open(&manifest_path, &sst_dir).unwrap();
        assert_eq!(manifest.torn_tail_bytes_cut(), 5);
        assert_eq!(std::fs::metadata(&manifest_path).unwrap().len(), 0);
    }

    /// Q-69, path 3: the write side of the line bound. A SWAP line over the
    /// bound is refused before any byte is written, MANIFEST is unchanged, and
    /// a reopen works. The bound is lowered on the handle (a real one is
    /// 64 MiB), so the test is fast; the line is built by the real encoder.
    #[test]
    fn a_swap_line_over_the_bound_is_refused_before_any_write() {
        let (_dir, manifest_path, sst_dir) = setup();
        let (mut manifest, _state) = Manifest::open(&manifest_path, &sst_dir).unwrap();
        let meta = |id: u64| SSTableMeta {
            id,
            path: sst_dir.join(format!("{id:06}.sst")),
            // One distinct key per id: two L1 files may not overlap (Q-70).
            first_key: vec![b'a' + id as u8],
            last_key: vec![b'a' + id as u8],
            file_size: 1,
            entry_count: 1,
        };
        manifest.log_add(0, &meta(1));
        let bytes_before = std::fs::read(&manifest_path).unwrap();

        let added = [meta(2), meta(3)];
        manifest.line_bytes_max = 40;
        match manifest.log_swap(1, &[1], &added) {
            Err(Error::Io(e)) => assert!(e.to_string().contains("over the 40 byte bound"), "{e}"),
            _ => panic!("expected the line to be refused"),
        }
        assert_eq!(std::fs::read(&manifest_path).unwrap(), bytes_before);

        // The same swap under the real bound is written, and a reopen reads it.
        manifest.line_bytes_max = MANIFEST_LINE_BYTES_MAX;
        manifest.log_swap(1, &[], &added).unwrap();
        drop(manifest);
        for id in 1..=3 {
            std::fs::write(sst_dir.join(format!("{id:06}.sst")), b"x").unwrap();
        }
        let (_manifest, state) = Manifest::open(&manifest_path, &sst_dir).unwrap();
        assert_eq!(state.levels[0].len(), 1);
        assert_eq!(state.levels[1].len(), 2);
    }

    /// Q-69, path 3: replay does not collect the tokens of a line. A line of
    /// a million spaces, and a SWAP of a million `;`, are refused as
    /// corruption at once. Structural check: collecting slices per separator
    /// would allocate tens of MiB for these and, at the 64 MiB line bound,
    /// about 1 GiB; the lazy parse takes milliseconds, so a second in debug
    /// is a loose ceiling.
    #[test]
    fn separator_only_lines_are_refused_fast() {
        let n = 1_000_000;
        for text in [" ".repeat(n), format!("SWAP {};END", ";".repeat(n))] {
            let (_dir, manifest_path, sst_dir) = setup();
            std::fs::write(&manifest_path, format!("{text}\n")).unwrap();
            let started = std::time::Instant::now();
            match Manifest::open(&manifest_path, &sst_dir) {
                Err(Error::StorageCorrupted(message)) => {
                    assert!(message.contains("manifest line 1"), "{}", &message[..80])
                }
                _ => panic!("expected StorageCorrupted"),
            }
            assert!(started.elapsed() < std::time::Duration::from_secs(1));
        }
    }
}
