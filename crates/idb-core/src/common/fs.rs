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

/// The directory that holds `path`; a bare file name lives in `.`, because
/// `Path::parent` gives it an empty parent that cannot be opened (Q-69).
pub fn parent_directory(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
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
