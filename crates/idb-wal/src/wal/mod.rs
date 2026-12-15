//! Write-Ahead Logging — durability and crash recovery.
//!
//! The WAL enforces write-ahead discipline: every mutation is logged
//! before being applied to the storage engine. On crash, the log is
//! replayed to reach a consistent state.
//!
//! ## Modules
//!
//! - [`lsn`] — Log Sequence Number type
//! - [`record`] — Binary record format with CRC32 integrity
//! - [`segment`] — Segment file utilities
//! - [`writer`] — WAL writer (append + sync)
//! - [`reader`] — WAL reader (forward scan)

/// One-shot failure injection points (Q-54). Each fails the next matching
/// operation, then disarms.
#[doc(hidden)] // test support
#[derive(Clone, Copy, Debug)]
pub enum WalFailpoint {
    Sync,
    Append,
    RotationSync,
    DirSync,
}

pub mod lsn;
pub mod reader;
pub mod record;
pub mod recovery;
pub mod segment;
pub mod writer;

pub use lsn::Lsn;
pub use reader::WalReader;
pub use record::{LogPayload, LogRecord, LogRecordType};
pub use writer::{arm_open_dir_sync_failure, WalWriter};

use idb_core::sync::{AtomicBool, AtomicU64, Ordering};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use idb_core::sync::{Condvar, Mutex};

use crate::common::fs::{FileSystem, RealFs};
use crate::common::Result;

/// How the WAL treats the sync syscall when durability is requested.
///
/// `Durable` is the default everywhere. `NoSync` exists for tests and
/// throwaway environments whose subject is not crash durability: the
/// entire WAL code path still runs — record encoding, batching, segment
/// rotation, recovery on clean reopen — only the `sync_data` syscall is
/// skipped. With `NoSync`, recovery after a *process kill* is undefined
/// (OS-buffered bytes may be lost); recovery after clean shutdown is
/// unchanged. Passed explicitly at open — never an env var or global.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncMode {
    Durable,
    NoSync,
}

/// WAL facade — combines writer and reader with checkpoint tracking.
///
/// Supports group commit: multiple threads append records concurrently,
/// then a single fsync makes all pending records durable at once.
/// Waiting threads sleep on a Condvar until the sync leader wakes them.
pub struct Wal {
    /// The file system every segment operation goes through (T-3).
    fs: Arc<dyn FileSystem>,
    writer: Mutex<WalWriter>,
    wal_dir: PathBuf,
    last_checkpoint_lsn_raw: AtomicU64,
    /// Highest LSN that has been fsync'd to disk. Advanced with `fetch_max`
    /// so it never regresses (a concurrent checkpoint `sync` and a commit
    /// batch can publish out of order).
    synced_lsn: AtomicU64,
    /// INVARIANT (Q-54): every fsync of a log file (segment data or, later,
    /// its directory) happens while the caller holds this lock, and a failed
    /// fsync never releases it: the process aborts with the lock held.
    /// Therefore no thread can observe a successful fsync after a failed
    /// one. Lock order: this lock, then `writer`. Sites: `sync`, `sync_to`'s
    /// leader, and segment rotation inside `append` (which takes this lock
    /// before the writer lock when a rotation is due). Open-time sites run
    /// before the WAL is shared.
    ///
    /// Group-commit leadership token, *separate* from `writer`. Only its
    /// holder performs the fsync — and it flushes the buffer then releases
    /// the writer lock *before* fsyncing, so appends proceed during the
    /// fsync and accumulate into the next batch.
    sync_lock: Mutex<()>,
    /// Count of actual fsync syscalls. With group commit this is well below
    /// the commit count under concurrency; used to observe/verify batching.
    fsync_count: AtomicU64,
    /// Mutex + Condvar for sleeping followers. The Mutex holds no
    /// meaningful state — it pairs with the Condvar.
    sync_waiters: Mutex<()>,
    sync_notify: Condvar,
    /// See [`SyncMode`]. `NoSync` skips only the `sync_data` syscalls (and
    /// their `fsync_count` accounting); every other path is identical.
    sync_mode: SyncMode,
    /// Test failpoints (Q-54): one-shot, armed by tests, consumed by the
    /// next matching call. Two relaxed atomic swaps per sync/append; no
    /// effect unless armed.
    fail_next_sync: AtomicBool,
    fail_next_append: AtomicBool,
    /// Q-63: the data directory's exclusive lock file. It lives here, not in
    /// `Database`, because transaction handles share the `Arc<Wal>` and can
    /// append after the `Database` drops; the lock must outlive every holder
    /// that can write the log.
    directory_lock: Option<std::fs::File>,
}

impl Wal {
    /// Open or create a WAL in the given directory, fully durable.
    ///
    /// If the directory already contains segments, resumes from the last state.
    /// Scans for the last checkpoint LSN for recovery purposes.
    pub fn open(wal_dir: &Path) -> Result<Self> {
        Self::open_with_sync_mode(wal_dir, SyncMode::Durable)
    }

    /// Open or create a WAL with an explicit [`SyncMode`].
    pub fn open_with_sync_mode(wal_dir: &Path, sync_mode: SyncMode) -> Result<Self> {
        Self::open_in(Arc::new(RealFs), wal_dir, sync_mode)
    }

    /// [`Wal::open_with_sync_mode`] on an explicit file system.
    pub fn open_in(fs: Arc<dyn FileSystem>, wal_dir: &Path, sync_mode: SyncMode) -> Result<Self> {
        let writer = WalWriter::open_in(Arc::clone(&fs), wal_dir, sync_mode)?;

        // Scan for the last checkpoint LSN.
        let last_checkpoint_lsn = Self::find_last_checkpoint(&fs, wal_dir)?;

        Ok(Self {
            fs,
            writer: Mutex::new(writer),
            wal_dir: wal_dir.to_path_buf(),
            last_checkpoint_lsn_raw: AtomicU64::new(last_checkpoint_lsn.0),
            synced_lsn: AtomicU64::new(0),
            sync_lock: Mutex::new(()),
            fsync_count: AtomicU64::new(0),
            sync_waiters: Mutex::new(()),
            sync_notify: Condvar::new(),
            sync_mode,
            fail_next_sync: AtomicBool::new(false),
            fail_next_append: AtomicBool::new(false),
            directory_lock: None,
        })
    }

    /// Hand the data directory's lock file to the WAL, so it is released
    /// when the last `Arc<Wal>` drops. Called once, before the WAL is shared.
    pub fn hold_directory_lock(&mut self, lock: std::fs::File) {
        assert!(self.directory_lock.is_none(), "directory lock set twice");
        self.directory_lock = Some(lock);
    }

    /// Arm a one-shot failpoint (test support).
    pub fn arm_failpoint(&self, point: WalFailpoint) {
        match point {
            // The next fsync fails, after the buffer was flushed to the OS.
            // Models an fsync error where the bytes may or may not reach disk.
            WalFailpoint::Sync => self.fail_next_sync.store(true, Ordering::SeqCst),
            // The next `append` fails after the record is in the writer's
            // buffer (the record may still reach the file later).
            WalFailpoint::Append => self.fail_next_append.store(true, Ordering::SeqCst),
            // The next segment rotation's fsync fails.
            WalFailpoint::RotationSync => self.writer.lock().arm_rotation_sync_failure(),
            // The next rotation's directory fsync fails.
            WalFailpoint::DirSync => self.writer.lock().arm_dir_sync_failure(),
        }
    }

    fn injected_sync_failure(&self) -> Result<()> {
        if self.fail_next_sync.swap(false, Ordering::SeqCst) {
            return Err(std::io::Error::other("injected WAL fsync failure").into());
        }
        Ok(())
    }

    /// Stop the process after a failed log operation (Q-54). After a failed
    /// fsync the kernel may have dropped the dirty pages, so the durable
    /// state is unknown and a retry could report success for data that is
    /// not on disk. Callers invoke this while still holding the only lock
    /// that permits an fsync (the sync-leader lock), so no thread can fsync
    /// after the failure. The abort itself, with its guard against a blocked
    /// stderr, is `common::fatal::fatal_exit`.
    pub fn fatal_exit(context: &str, error: &dyn std::fmt::Display) -> ! {
        crate::common::fatal::fatal_exit(&format_args!("WAL {context} failed: {error}"))
    }

    /// Append a record and return its assigned LSN.
    ///
    /// Any I/O failure inside the writer (buffer write, flush, rotation fsync)
    /// is fatal here, with the lock(s) held: a partial record may be on
    /// disk and a failed fsync leaves the durable state unknown. So this
    /// never returns an error for an I/O failure.
    ///
    /// A rotation fsyncs the old segment, so it must run under the
    /// sync-leader lock (lock order: leader, then writer). The writer lock
    /// is dropped, the leader lock taken, the writer lock retaken, and the
    /// writer re-checks whether rotation is still due. Cost: once per
    /// segment (16 MB), one extra lock round trip, and the rotating append
    /// waits out any fsync in progress.
    pub fn append(&self, record: &mut LogRecord) -> Result<Lsn> {
        let record_size = record.encoded_len();
        let mut writer = self.writer.lock();
        let _leader = if writer.needs_rotation(record_size) {
            drop(writer);
            let leader = self.sync_lock.lock();
            writer = self.writer.lock();
            Some(leader)
        } else {
            None
        };
        // A refusal before any write (exhausted LSNs, Q-55) is returned, not
        // fatal. Checked under the final lock hold, so it cannot change
        // before `append` below.
        writer.check_lsn_available()?;
        let lsn = writer
            .append(record)
            .unwrap_or_else(|e| Self::fatal_exit("append", &e));
        if self.fail_next_append.swap(false, Ordering::SeqCst) {
            Self::fatal_exit("append", &"injected WAL append failure");
        }
        Ok(lsn)
    }

    /// Flush + fsync the WAL to disk. Syncs all buffered records. Used by
    /// the single-threaded paths (checkpoint, `Database` shutdown); commit
    /// durability goes through `sync_to`'s group commit.
    ///
    /// A failed flush or fsync aborts the process (see `fatal_exit`),
    /// so this never returns an error for a failed sync.
    pub fn sync(&self) -> Result<()> {
        // Lock order everywhere: sync-leader lock, then writer lock. `append`
        // and `next_lsn` take the writer lock alone and never the leader
        // lock, so there is no inversion. Taking the leader lock here means
        // every fsync of the log is serialized with `sync_to`'s leader, so a
        // failed fsync aborts before any other thread can fsync the same
        // file and see a success.
        // NOTE (Q-54): no honest test of this exclusion exists without a
        // blocking failpoint in the leader section, so none was written.
        let _leader = self.sync_lock.lock();
        let mut writer = self.writer.lock();
        if self.sync_mode == SyncMode::Durable {
            self.injected_sync_failure()
                .and_then(|()| writer.sync())
                .unwrap_or_else(|e| Self::fatal_exit("sync", &e));
            self.fsync_count.fetch_add(1, Ordering::Relaxed);
        } else {
            // NoSync: push the buffer to the OS (clean-shutdown reopen
            // still sees every byte) but skip the sync syscall.
            self.injected_sync_failure()
                .and_then(|()| writer.flush_buffer())
                .unwrap_or_else(|e| Self::fatal_exit("flush", &e));
        }
        // Cover everything written so far. `fetch_max` so a concurrent
        // group-commit batch can't be clobbered backwards.
        let new_synced = writer.next_lsn().0.saturating_sub(1);
        self.synced_lsn.fetch_max(new_synced, Ordering::AcqRel);
        drop(writer);
        // Wake all threads waiting for durability.
        self.sync_notify.notify_all();
        Ok(())
    }

    /// Group commit: return once `target_lsn` is durable on disk.
    ///
    /// A committer either (a) finds its LSN already durable, (b) becomes
    /// the sync leader for a batch, or (c) sleeps briefly while another
    /// leader fsyncs and then re-checks / leads the next batch.
    ///
    /// The batching happens because the leader **releases the writer lock
    /// before fsyncing** (flush under the lock, fsync on a cloned handle
    /// without it). So while a leader fsyncs, other committers append their
    /// records into the buffer; the next leader's single flush+fsync makes
    /// all of them durable at once.
    pub fn sync_to(&self, target_lsn: Lsn) -> Result<()> {
        loop {
            // (a) Already durable.
            if self.synced_lsn.load(Ordering::Acquire) >= target_lsn.0 {
                return Ok(());
            }

            // (b) Try to lead a sync batch. Leadership is a dedicated lock,
            // distinct from the writer lock.
            if let Some(_leader) = self.sync_lock.try_lock() {
                // A prior batch may have just covered us.
                if self.synced_lsn.load(Ordering::Acquire) >= target_lsn.0 {
                    return Ok(());
                }
                // Flush under the writer lock, capturing what we'll fsync,
                // then drop the writer lock so appends resume during fsync.
                let (flushed_lsn, file) = {
                    let mut writer = self.writer.lock();
                    let file = writer
                        .flush_buffer()
                        .and_then(|()| writer.active_file_clone())
                        .unwrap_or_else(|e| Self::fatal_exit("flush", &e));
                    (writer.next_lsn().0.saturating_sub(1), file)
                };
                // fsync — no writer lock held. We appended `target_lsn`
                // before calling sync_to, so `flushed_lsn >= target_lsn`:
                // leading always makes our own commit durable.
                // A failure aborts here, while `_leader` is still held.
                if self.sync_mode == SyncMode::Durable {
                    self.injected_sync_failure()
                        .and_then(|()| file.sync_data().map_err(Into::into))
                        .unwrap_or_else(|e| Self::fatal_exit("fsync", &e));
                    self.fsync_count.fetch_add(1, Ordering::Relaxed);
                } else {
                    // NoSync: the buffer was flushed to the OS under the
                    // writer lock above; `synced_lsn` still advances so
                    // committers never spin waiting for durability that
                    // this mode deliberately does not provide.
                    let _ = file; // handle unused without the syscall
                }
                self.synced_lsn.fetch_max(flushed_lsn, Ordering::AcqRel);
                self.sync_notify.notify_all();
                return Ok(());
            }

            // (c) A leader is mid-fsync. Sleep briefly, then loop to
            // re-check or lead the next batch. The short timeout guarantees
            // liveness even if a wake-up is missed (a lone late committer
            // re-checks and leads its own batch rather than stalling).
            let mut guard = self.sync_waiters.lock();
            if self.synced_lsn.load(Ordering::Acquire) < target_lsn.0 {
                let _ = self
                    .sync_notify
                    .wait_for(&mut guard, std::time::Duration::from_millis(1));
            }
        }
    }

    /// Number of fsync syscalls issued so far. Under group commit this
    /// sits well below the commit count when commits overlap.
    pub fn fsync_count(&self) -> u64 {
        self.fsync_count.load(Ordering::Relaxed)
    }

    /// Create a reader for this WAL's segments.
    pub fn reader(&self) -> Result<WalReader> {
        WalReader::open_in(Arc::clone(&self.fs), &self.wal_dir)
    }

    /// The next LSN that will be assigned.
    pub fn next_lsn(&self) -> Lsn {
        self.writer.lock().next_lsn()
    }

    /// The LSN of the last checkpoint record, or `Lsn::INVALID` if none.
    pub fn last_checkpoint_lsn(&self) -> Lsn {
        Lsn::new(self.last_checkpoint_lsn_raw.load(Ordering::Relaxed))
    }

    /// Update the cached checkpoint LSN (called after checkpoint writes).
    pub fn set_last_checkpoint_lsn(&self, lsn: Lsn) {
        self.last_checkpoint_lsn_raw.store(lsn.0, Ordering::Relaxed);
    }

    /// Delete segments whose records all have LSN < the given threshold.
    ///
    /// Never deletes the active (last) segment. Returns the number of
    /// deleted segments.
    pub fn truncate_before(&self, lsn: Lsn) -> Result<u64> {
        let segments = segment::list_segments_in(self.fs.as_ref(), &self.wal_dir)?;
        if segments.len() <= 1 {
            return Ok(0);
        }

        let mut deleted: u64 = 0;

        // Never delete the last segment (it's the active one).
        for (_, ref path) in &segments[..segments.len() - 1] {
            // Scan the segment to find its highest LSN.
            let data = self.fs.read(path)?;
            let mut highest_lsn = Lsn::INVALID;
            let mut offset = 0;
            while offset < data.len() {
                match LogRecord::decode(&data[offset..]) {
                    Ok((record, consumed)) => {
                        highest_lsn = record.lsn;
                        offset += consumed;
                    }
                    Err(_) => break,
                }
            }

            // If all records in this segment are before the checkpoint, delete it.
            if highest_lsn.is_valid() && highest_lsn < lsn {
                self.fs.remove_file(path)?;
                deleted += 1;
            }
        }

        Ok(deleted)
    }

    /// Scan all segments to find the last checkpoint LSN.
    fn find_last_checkpoint(fs: &Arc<dyn FileSystem>, wal_dir: &Path) -> Result<Lsn> {
        let reader = WalReader::open_in(Arc::clone(fs), wal_dir)?;
        if reader.is_empty() {
            return Ok(Lsn::INVALID);
        }

        let mut last_checkpoint = Lsn::INVALID;
        // NOTE (Q-55): a scan error is damage and fails the open. It used to
        // be swallowed ("truncated tail"), from the time the reader returned
        // an error for a torn tail; the reader now ends the log quietly at a
        // torn tail and returns `Err` only for damage. This scan reads every
        // segment, so it is also the read-only validation of the whole log
        // (including LSN order across segment boundaries). It uses the
        // validation scan: no record-count limit, bounded by segment bytes.
        for result in reader.scan_for_validation() {
            let record = result?;
            if record.record_type() == LogRecordType::Checkpoint {
                last_checkpoint = record.lsn;
            }
        }

        Ok(last_checkpoint)
    }
}
