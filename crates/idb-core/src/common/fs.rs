//! File-system helpers shared by the crates that create durable files.

use std::path::Path;

use super::Result;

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
