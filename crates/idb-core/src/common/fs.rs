//! File-system helpers shared by the crates that create durable files.

use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub use super::sim_fs::SimFs;

use super::{Error, Result};

/// Fsync a directory so entries created or renamed in it survive power loss.
///
/// A file's own fsync does not make its directory entry durable on POSIX;
/// without this call a new file can vanish after a crash even though its
/// contents were synced.
///
/// NOTE (Q-53): `File::open` on a directory fails on Windows, which offers no
/// directory fsync through this API, so there it is a no-op that returns
/// `Ok`. This project is tested on Linux and macOS only; no Windows-specific
/// code is added.
#[cfg(unix)]
pub fn sync_directory(dir: &Path) -> Result<()> {
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

/// See the Unix version: no directory fsync is available here.
#[cfg(not(unix))]
pub fn sync_directory(_dir: &Path) -> Result<()> {
    Ok(())
}

/// The directory that holds `path`; a bare file name lives in `.`, because
/// `Path::parent` gives it an empty parent that cannot be opened (Q-69).
pub fn parent_directory(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

// The `FileSystem` seam: a trait object threaded through constructors, so a
// test can swap `RealFs` for `SimFs` (in `sim_fs.rs`), which loses every byte
// and directory entry that was not fsynced when it crashes.

/// How to open a file; the fields mirror `std::fs::OpenOptions`.
#[derive(Clone, Copy, Debug, Default)]
pub struct OpenFlags {
    pub read: bool,
    pub write: bool,
    pub append: bool,
    pub create: bool,
    pub create_new: bool,
    pub truncate: bool,
}

/// The file operations a durable component needs. Errors are `io::Error`
/// so the real implementation is a plain delegation to `std::fs`.
pub trait FileSystem: Send + Sync + std::fmt::Debug {
    fn open(&self, path: &Path, options: &OpenFlags) -> io::Result<Box<dyn FileHandle>>;
    /// The whole file.
    fn read(&self, path: &Path) -> io::Result<Vec<u8>>;
    fn create_dir_all(&self, path: &Path) -> io::Result<()>;
    /// Full paths, any order.
    fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>>;
    fn remove_file(&self, path: &Path) -> io::Result<()>;
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn file_len(&self, path: &Path) -> io::Result<u64>;
    fn exists(&self, path: &Path) -> bool;
    fn is_file(&self, path: &Path) -> bool;
    fn sync_directory(&self, dir: &Path) -> io::Result<()>;
    /// NOTE (T-3 adjustment): not in the pinned contract. The WAL
    /// canonicalizes the parent of its directory to pick which directories to
    /// fsync; `SimFs` has no links, so it returns the path unchanged.
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf>;
}

/// An open file. Reads, writes and seeks share one cursor.
// `len` is fallible (a handle can be stale), so an `is_empty` would be a lie.
#[allow(clippy::len_without_is_empty)]
pub trait FileHandle: Read + Write + Seek + Send + Sync + std::fmt::Debug {
    fn sync_data(&self) -> io::Result<()>;
    fn sync_all(&self) -> io::Result<()>;
    fn set_len(&self, len: u64) -> io::Result<()>;
    fn len(&self) -> io::Result<u64>;
    /// A second handle on the same file that shares the cursor (like `dup`).
    fn try_clone(&self) -> io::Result<Box<dyn FileHandle>>;
}

/// The real file system: every call is the `std::fs` call.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealFs;

#[derive(Debug)]
struct RealFile(std::fs::File);

impl FileSystem for RealFs {
    fn open(&self, path: &Path, flags: &OpenFlags) -> io::Result<Box<dyn FileHandle>> {
        let file = std::fs::OpenOptions::new()
            .read(flags.read)
            .write(flags.write)
            .append(flags.append)
            .create(flags.create)
            .create_new(flags.create_new)
            .truncate(flags.truncate)
            .open(path)?;
        Ok(Box::new(RealFile(file)))
    }
    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        std::fs::read(path)
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        std::fs::create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        std::fs::read_dir(path)?
            .map(|entry| entry.map(|e| e.path()))
            .collect()
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        std::fs::remove_file(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }
    fn file_len(&self, path: &Path) -> io::Result<u64> {
        Ok(std::fs::metadata(path)?.len())
    }
    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }
    fn is_file(&self, path: &Path) -> bool {
        path.is_file()
    }
    fn sync_directory(&self, dir: &Path) -> io::Result<()> {
        sync_directory(dir).map_err(|error| match error {
            Error::Io(error) => error,
            other => io::Error::other(other.to_string()),
        })
    }
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        std::fs::canonicalize(path)
    }
}

impl Read for RealFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}
impl Write for RealFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}
impl Seek for RealFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.0.seek(pos)
    }
}
impl FileHandle for RealFile {
    fn sync_data(&self) -> io::Result<()> {
        self.0.sync_data()
    }
    fn sync_all(&self) -> io::Result<()> {
        self.0.sync_all()
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.0.set_len(len)
    }
    fn len(&self) -> io::Result<u64> {
        Ok(self.0.metadata()?.len())
    }
    fn try_clone(&self) -> io::Result<Box<dyn FileHandle>> {
        Ok(Box::new(RealFile(self.0.try_clone()?)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_file_name_has_dot_as_parent_directory() {
        assert_eq!(parent_directory(Path::new("MANIFEST")), Path::new("."));
        assert_eq!(parent_directory(Path::new("d/MANIFEST")), Path::new("d"));
    }
}
