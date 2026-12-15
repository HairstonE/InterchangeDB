//! `SimFs`: an in-memory file system that models power loss, for tests.
//!
//! This is a test double, but it is a normal public type (not `cfg(test)`)
//! because integration tests in the root crate use it.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;

use super::fs::{FileHandle, FileSystem, OpenFlags};

/// One file's bytes: what a read sees (`volatile`) and what survives power
/// loss (`durable`, set by `sync_data` / `sync_all`).
#[derive(Debug)]
struct SimFile {
    volatile: Vec<u8>,
    durable: Vec<u8>,
    /// Lowest offset changed since the last sync (`usize::MAX` when clean),
    /// so a sync copies only the changed suffix, not the whole file.
    dirty_from: usize,
}

impl SimFile {
    fn new() -> Self {
        Self {
            volatile: Vec::new(),
            durable: Vec::new(),
            dirty_from: usize::MAX,
        }
    }

    fn sync(&mut self) {
        if self.dirty_from == usize::MAX {
            return;
        }
        self.durable.truncate(self.dirty_from);
        self.durable
            .extend_from_slice(&self.volatile[self.durable.len()..]);
        self.dirty_from = usize::MAX;
        assert_eq!(self.durable.len(), self.volatile.len());
    }
}

/// `entries` and `dirs` are the namespace a running process sees; the
/// `*_durable` twins are what a directory fsync has made permanent.
#[derive(Debug)]
struct SimState {
    /// Bumped by every crash; a handle from an older epoch is dead.
    epoch: u64,
    /// Indexed by inode. Never shrinks, so an unlinked-but-open file works.
    files: Vec<SimFile>,
    entries: BTreeMap<PathBuf, usize>,
    entries_durable: BTreeMap<PathBuf, usize>,
    dirs: BTreeSet<PathBuf>,
    dirs_durable: BTreeSet<PathBuf>,
}

/// The one place paths are normalised: a relative path is taken under "/",
/// "." is dropped, and ".." pops one name (at the root it stays at the root).
/// Lexical resolution is exact because `SimFs` has no symlinks. Every `SimFs` operation calls this first,
/// so the state only ever holds absolute paths.
fn absolute(path: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::Normal(name) => out.push(name),
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
            Component::ParentDir => {
                out.pop();
            }
        }
    }
    out
}

/// The directory that holds `path`; the root has none.
fn sim_parent(path: &Path) -> Option<PathBuf> {
    path.parent().map(Path::to_path_buf)
}

/// True if every directory above `path` is in `dirs`, so `path` can be
/// reached by name. "/" is in every set.
fn reachable(dirs: &BTreeSet<PathBuf>, path: &Path) -> bool {
    path.ancestors()
        .skip(1)
        .all(|ancestor| dirs.contains(ancestor))
}

fn not_found(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("SimFs: {} not found", path.display()),
    )
}

impl SimState {
    fn check_parent(&self, path: &Path) -> io::Result<()> {
        match sim_parent(path) {
            Some(parent) if !self.dirs.contains(&parent) => Err(not_found(&parent)),
            _ => Ok(()),
        }
    }

    fn sync_directory(&mut self, dir: &Path) {
        let in_dir = |path: &Path| sim_parent(path).as_deref() == Some(dir);
        self.entries_durable.retain(|path, _| !in_dir(path));
        for (path, inode) in &self.entries {
            if in_dir(path) {
                self.entries_durable.insert(path.clone(), *inode);
            }
        }
        self.dirs_durable.retain(|path| !in_dir(path));
        for path in &self.dirs {
            if in_dir(path) {
                self.dirs_durable.insert(path.clone());
            }
        }
    }

    /// Power loss. With `seed`, each file also keeps a seeded prefix of its
    /// unsynced appended bytes (a torn tail); without, none.
    fn crash(&mut self, seed: Option<u64>) {
        self.epoch += 1;
        for (inode, file) in self.files.iter_mut().enumerate() {
            let durable_len = file.durable.len();
            if let Some(seed) = seed {
                let extra = file.volatile.len().saturating_sub(durable_len);
                if extra > 0 && file.volatile.starts_with(&file.durable) {
                    let kept = (splitmix64(seed ^ (inode as u64).wrapping_mul(0x9E37_79B9))
                        % (extra as u64 + 1)) as usize;
                    file.durable = file.volatile[..durable_len + kept].to_vec();
                }
            }
            file.volatile = file.durable.clone();
            file.dirty_from = usize::MAX;
        }
        // A directory survives only if every directory above it did too, and
        // an entry only if the directory that holds it is still reachable.
        let durable_dirs = self.dirs_durable.clone();
        self.dirs_durable
            .retain(|dir| reachable(&durable_dirs, dir));
        let dirs = &self.dirs_durable;
        self.entries_durable.retain(|path, _| reachable(dirs, path));
        self.entries = self.entries_durable.clone();
        self.dirs = self.dirs_durable.clone();
    }
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// An in-memory file system that models power loss. Cheap to clone; clones
/// share state, so a test keeps one to call `crash` on.
#[derive(Clone)]
pub struct SimFs {
    state: Arc<Mutex<SimState>>,
}

impl std::fmt::Debug for SimFs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SimFs")
    }
}

impl Default for SimFs {
    fn default() -> Self {
        Self::new()
    }
}

impl SimFs {
    pub fn new() -> Self {
        let roots: BTreeSet<PathBuf> = [PathBuf::from("/")].into();
        Self {
            state: Arc::new(Mutex::new(SimState {
                epoch: 0,
                files: Vec::new(),
                entries: BTreeMap::new(),
                entries_durable: BTreeMap::new(),
                dirs: roots.clone(),
                dirs_durable: roots,
            })),
        }
    }

    /// Strict power loss: every unsynced byte and directory entry is gone.
    pub fn crash(&self) {
        self.state.lock().crash(None);
    }

    /// Power loss that keeps a seeded prefix of each file's unsynced
    /// appended bytes, modelling a torn tail.
    pub fn crash_seeded(&self, seed: u64) {
        self.state.lock().crash(Some(seed));
    }
}

impl FileSystem for SimFs {
    fn open(&self, path: &Path, flags: &OpenFlags) -> io::Result<Box<dyn FileHandle>> {
        let path = &absolute(path);
        let mut state = self.state.lock();
        state.check_parent(path)?;
        let existing = state.entries.get(path).copied();
        let inode = match existing {
            Some(_) if flags.create_new => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("SimFs: {} exists", path.display()),
                ))
            }
            Some(inode) => inode,
            None if flags.create || flags.create_new => {
                state.files.push(SimFile::new());
                let inode = state.files.len() - 1;
                state.entries.insert(path.to_path_buf(), inode);
                inode
            }
            None => return Err(not_found(path)),
        };
        if flags.truncate && flags.write {
            state.files[inode].volatile.clear();
            state.files[inode].dirty_from = 0;
        }
        Ok(Box::new(SimHandle {
            state: Arc::clone(&self.state),
            inode,
            epoch: state.epoch,
            writable: flags.write || flags.append,
            append: flags.append,
            cursor: Arc::new(AtomicU64::new(0)),
        }))
    }
    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        let path = &absolute(path);
        let state = self.state.lock();
        let inode = *state.entries.get(path).ok_or_else(|| not_found(path))?;
        Ok(state.files[inode].volatile.clone())
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        let path = &absolute(path);
        let mut state = self.state.lock();
        if state.entries.contains_key(path) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "SimFs: a file is in the way",
            ));
        }
        for ancestor in path.ancestors() {
            state.dirs.insert(ancestor.to_path_buf());
        }
        Ok(())
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        let path = &absolute(path);
        let state = self.state.lock();
        if !state.dirs.contains(path) {
            return Err(not_found(path));
        }
        let in_dir = |p: &&PathBuf| sim_parent(p).as_deref() == Some(path);
        let files = state.entries.keys().filter(in_dir);
        let dirs = state.dirs.iter().filter(in_dir);
        Ok(files.chain(dirs).cloned().collect())
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        let path = &absolute(path);
        let mut state = self.state.lock();
        state
            .entries
            .remove(path)
            .map(|_| ())
            .ok_or_else(|| not_found(path))
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let from = &absolute(from);
        let to = &absolute(to);
        let mut state = self.state.lock();
        state.check_parent(to)?;
        let inode = state.entries.remove(from).ok_or_else(|| not_found(from))?;
        state.entries.insert(to.to_path_buf(), inode);
        Ok(())
    }
    fn file_len(&self, path: &Path) -> io::Result<u64> {
        let path = &absolute(path);
        let state = self.state.lock();
        let inode = *state.entries.get(path).ok_or_else(|| not_found(path))?;
        Ok(state.files[inode].volatile.len() as u64)
    }
    fn exists(&self, path: &Path) -> bool {
        let path = &absolute(path);
        let state = self.state.lock();
        state.entries.contains_key(path) || state.dirs.contains(path)
    }
    fn is_file(&self, path: &Path) -> bool {
        let path = &absolute(path);
        self.state.lock().entries.contains_key(path)
    }
    fn sync_directory(&self, dir: &Path) -> io::Result<()> {
        let dir = &absolute(dir);
        let mut state = self.state.lock();
        if !state.dirs.contains(dir) {
            return Err(not_found(dir));
        }
        state.sync_directory(dir);
        Ok(())
    }
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        let path = &absolute(path);
        if self.exists(path) {
            Ok(path.clone())
        } else {
            Err(not_found(path))
        }
    }
}

/// A `SimFs` file handle. Every call fails once the file system has crashed
/// since the handle was opened.
struct SimHandle {
    state: Arc<Mutex<SimState>>,
    inode: usize,
    epoch: u64,
    writable: bool,
    append: bool,
    /// Shared with clones, like a duplicated file descriptor's offset.
    cursor: Arc<AtomicU64>,
}

impl std::fmt::Debug for SimHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SimHandle(inode {})", self.inode)
    }
}

impl SimHandle {
    /// Run `op` on this handle's file under the lock, or fail if stale.
    fn with_file<T>(&self, op: impl FnOnce(&mut SimFile) -> io::Result<T>) -> io::Result<T> {
        let mut state = self.state.lock();
        if state.epoch != self.epoch {
            return Err(io::Error::other("SimFs: handle is stale after a crash"));
        }
        op(&mut state.files[self.inode])
    }
}

impl Read for SimHandle {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.with_file(|file| {
            let at = (self.cursor.load(Ordering::Relaxed) as usize).min(file.volatile.len());
            let n = buf.len().min(file.volatile.len() - at);
            buf[..n].copy_from_slice(&file.volatile[at..at + n]);
            self.cursor.store((at + n) as u64, Ordering::Relaxed);
            Ok(n)
        })
    }
}

impl Write for SimHandle {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if !self.writable {
            return Err(io::Error::other("SimFs: handle not open for writing"));
        }
        self.with_file(|file| {
            let at = if self.append {
                file.volatile.len()
            } else {
                self.cursor.load(Ordering::Relaxed) as usize
            };
            if file.volatile.len() < at + buf.len() {
                file.volatile.resize(at + buf.len(), 0);
            }
            file.volatile[at..at + buf.len()].copy_from_slice(buf);
            file.dirty_from = file.dirty_from.min(at);
            self.cursor
                .store((at + buf.len()) as u64, Ordering::Relaxed);
            Ok(buf.len())
        })
    }
    fn flush(&mut self) -> io::Result<()> {
        // Nothing is buffered here, but a stale handle must still fail.
        self.with_file(|_| Ok(()))
    }
}

impl Seek for SimHandle {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.with_file(|file| {
            let base = match pos {
                SeekFrom::Start(n) => n as i128,
                SeekFrom::Current(n) => self.cursor.load(Ordering::Relaxed) as i128 + n as i128,
                SeekFrom::End(n) => file.volatile.len() as i128 + n as i128,
            };
            let target = u64::try_from(base)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "seek before start"))?;
            self.cursor.store(target, Ordering::Relaxed);
            Ok(target)
        })
    }
}

impl FileHandle for SimHandle {
    fn sync_data(&self) -> io::Result<()> {
        self.with_file(|file| {
            file.sync();
            Ok(())
        })
    }
    fn sync_all(&self) -> io::Result<()> {
        self.sync_data()
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        if !self.writable {
            return Err(io::Error::other("SimFs: handle not open for writing"));
        }
        self.with_file(|file| {
            let len = len as usize;
            file.dirty_from = file.dirty_from.min(len.min(file.volatile.len()));
            file.volatile.resize(len, 0);
            Ok(())
        })
    }
    fn len(&self) -> io::Result<u64> {
        self.with_file(|file| Ok(file.volatile.len() as u64))
    }
    fn try_clone(&self) -> io::Result<Box<dyn FileHandle>> {
        self.with_file(|_| Ok(()))?;
        Ok(Box::new(SimHandle {
            state: Arc::clone(&self.state),
            inode: self.inode,
            epoch: self.epoch,
            writable: self.writable,
            append: self.append,
            cursor: Arc::clone(&self.cursor),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIR: &str = "/d";

    /// A `SimFs` whose directory `/d` is durable, so tests isolate one rule.
    fn fs_with_durable_dir() -> SimFs {
        let fs = SimFs::new();
        fs.create_dir_all(Path::new(DIR)).unwrap();
        fs.sync_directory(Path::new("/")).unwrap();
        fs
    }

    fn path(name: &str) -> PathBuf {
        Path::new(DIR).join(name)
    }

    fn flags_create_new() -> OpenFlags {
        OpenFlags {
            write: true,
            create_new: true,
            ..OpenFlags::default()
        }
    }

    fn create(fs: &SimFs, name: &str) -> Box<dyn FileHandle> {
        let flags = OpenFlags {
            read: true,
            write: true,
            create_new: true,
            ..OpenFlags::default()
        };
        fs.open(&path(name), &flags).unwrap()
    }

    /// A file whose entry is durable, holding `bytes` that are durable too.
    fn create_synced(fs: &SimFs, name: &str, bytes: &[u8]) -> Box<dyn FileHandle> {
        let mut file = create(fs, name);
        file.write_all(bytes).unwrap();
        file.sync_data().unwrap();
        fs.sync_directory(Path::new(DIR)).unwrap();
        file
    }

    #[test]
    fn write_without_sync_is_lost_on_crash() {
        let fs = fs_with_durable_dir();
        let mut file = create_synced(&fs, "f", b"");
        file.write_all(b"volatile").unwrap();
        fs.crash();
        assert_eq!(fs.read(&path("f")).unwrap(), b"");
    }

    #[test]
    fn sync_data_keeps_the_write() {
        let fs = fs_with_durable_dir();
        let mut file = create_synced(&fs, "f", b"");
        file.write_all(b"kept").unwrap();
        file.sync_data().unwrap();
        fs.crash();
        assert_eq!(fs.read(&path("f")).unwrap(), b"kept");
    }

    #[test]
    fn created_file_without_directory_sync_disappears() {
        let fs = fs_with_durable_dir();
        let mut file = create(&fs, "f");
        file.write_all(b"synced bytes").unwrap();
        file.sync_data().unwrap();
        fs.crash();
        assert!(!fs.exists(&path("f")), "the entry was never made durable");
    }

    #[test]
    fn renamed_entry_returns_to_its_old_name() {
        let fs = fs_with_durable_dir();
        create_synced(&fs, "old", b"x");
        fs.rename(&path("old"), &path("new")).unwrap();
        assert!(fs.is_file(&path("new")) && !fs.is_file(&path("old")));
        fs.crash();
        assert!(fs.is_file(&path("old")) && !fs.is_file(&path("new")));
    }

    #[test]
    fn removed_entry_comes_back() {
        let fs = fs_with_durable_dir();
        create_synced(&fs, "f", b"x");
        fs.remove_file(&path("f")).unwrap();
        assert!(fs.read(&path("f")).is_err(), "gone before the crash");
        assert!(fs.read_dir(Path::new(DIR)).unwrap().is_empty());
        fs.crash();
        assert_eq!(fs.read(&path("f")).unwrap(), b"x");
    }

    #[test]
    fn set_len_without_sync_is_undone() {
        let fs = fs_with_durable_dir();
        let file = create_synced(&fs, "f", b"0123456789");
        file.set_len(4).unwrap();
        assert_eq!(fs.file_len(&path("f")).unwrap(), 4);
        fs.crash();
        assert_eq!(fs.read(&path("f")).unwrap(), b"0123456789");
    }

    #[test]
    fn handle_opened_before_a_crash_fails_after() {
        let fs = fs_with_durable_dir();
        let mut file = create_synced(&fs, "f", b"x");
        fs.crash();
        assert!(file.write(b"y").is_err());
        assert!(file.flush().is_err());
        assert!(file.read(&mut [0u8; 1]).is_err());
        assert!(file.seek(SeekFrom::Start(0)).is_err());
        assert!(file.sync_data().is_err());
        assert!(file.sync_all().is_err());
        assert!(file.set_len(0).is_err());
        assert!(file.len().is_err());
        assert!(file.try_clone().is_err());
    }

    #[test]
    fn try_clone_shares_the_cursor() {
        let fs = fs_with_durable_dir();
        let mut file = create_synced(&fs, "f", b"abcdef");
        let mut clone = file.try_clone().unwrap();
        file.seek(SeekFrom::Start(2)).unwrap();
        let mut byte = [0u8; 1];
        clone.read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"c", "the clone starts where the original is");
        file.read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"d", "the original continues after the clone");
    }

    #[test]
    fn crash_seeded_keeps_a_prefix_and_is_deterministic() {
        let tail = b"0123456789abcdef";
        let survivors = |seed: u64| {
            let fs = fs_with_durable_dir();
            let mut file = create_synced(&fs, "f", b"head");
            file.write_all(tail).unwrap();
            fs.crash_seeded(seed);
            fs.read(&path("f")).unwrap()
        };
        let mut kept_lengths = BTreeSet::new();
        let mut torn_seeds = Vec::new();
        for seed in 0..64 {
            let data = survivors(seed);
            assert!(data.starts_with(b"head"), "synced bytes are never cut");
            assert!(data[4..].len() <= tail.len() && tail.starts_with(&data[4..]));
            assert_eq!(data, survivors(seed), "seed {seed} must repeat");
            kept_lengths.insert(data.len());
            if data.len() > 4 && data.len() < 4 + tail.len() {
                torn_seeds.push(seed);
            }
        }
        assert!(kept_lengths.len() > 1, "the seed must change the prefix");
        // Seeds 0..64 must include a torn tail: strictly between nothing and
        // everything. Without one, crash_seeded would only model all-or-nothing.
        assert!(!torn_seeds.is_empty(), "no seed in 0..64 tore the tail");
    }

    #[test]
    fn read_dir_and_file_len_see_volatile_state() {
        let fs = fs_with_durable_dir();
        let mut file = create(&fs, "f");
        file.write_all(b"abc").unwrap();
        assert_eq!(fs.read_dir(Path::new(DIR)).unwrap(), vec![path("f")]);
        assert_eq!(fs.file_len(&path("f")).unwrap(), 3);
        fs.crash();
        assert!(fs.read_dir(Path::new(DIR)).unwrap().is_empty());
    }

    #[test]
    fn entry_under_a_vanished_directory_vanishes() {
        let fs = SimFs::new();
        // "/a" is never made durable: "/" is not synced. Everything below it
        // is synced all the way, yet must go with it.
        fs.create_dir_all(Path::new("/a/b/c")).unwrap();
        fs.sync_directory(Path::new("/a")).unwrap();
        fs.sync_directory(Path::new("/a/b")).unwrap();
        let mut file = fs.open(Path::new("/a/b/c/f"), &flags_create_new()).unwrap();
        file.write_all(b"x").unwrap();
        file.sync_data().unwrap();
        fs.sync_directory(Path::new("/a/b/c")).unwrap();
        fs.crash();
        assert!(!fs.exists(Path::new("/a")), "the entry /a was never synced");
        assert!(!fs.exists(Path::new("/a/b")));
        assert!(!fs.exists(Path::new("/a/b/c")));
        assert!(!fs.exists(Path::new("/a/b/c/f")));
        assert!(fs.exists(Path::new("/")), "the root always exists");
    }

    #[test]
    fn relative_paths_are_taken_under_the_root() {
        let fs = SimFs::new();
        fs.create_dir_all(Path::new("rel/dir")).unwrap();
        fs.open(Path::new("rel/dir/f"), &flags_create_new())
            .unwrap();
        assert!(fs.is_file(Path::new("/rel/dir/f")));
        assert_eq!(
            fs.canonicalize(Path::new("rel")).unwrap(),
            Path::new("/rel")
        );
        assert_eq!(
            fs.read_dir(Path::new("./rel/dir")).unwrap(),
            vec![PathBuf::from("/rel/dir/f")]
        );
    }

    #[test]
    fn dot_dot_paths_resolve_lexically() {
        let fs = SimFs::new();
        fs.create_dir_all(Path::new("/a")).unwrap();
        fs.open(Path::new("/a/f"), &flags_create_new()).unwrap();
        for spelling in ["/a/../a/f", "/a/./f", "a/../a/f", "/../a/f"] {
            assert!(fs.is_file(Path::new(spelling)), "{spelling}");
        }
        assert_eq!(fs.canonicalize(Path::new("/a/..")).unwrap(), Path::new("/"));
    }
}
