//! Crash-safe atomic file replacement, adapted from Hex's `src/durable.rs`
//! via the `hex-vrc` portable foundation.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(windows)]
use std::time::Duration;

const MAX_SYMLINK_HOPS: usize = 40;

/// Write `contents` to a sibling staging file, flush it to disk, and promote
/// it over `path` in one rename step. On failure, any staging file is removed
/// and the previous destination file is left untouched.
pub fn atomic_write(path: &Path, contents: &[u8]) -> io::Result<()> {
    let path = &symlink_target(path)?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let staging = staging_path(path);
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staging)?;
        file.write_all(contents)?;
        file.sync_all()?;
        rename_atomic(&staging, path)?;
        #[cfg(unix)]
        fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&staging);
    }
    result
}

/// Atomically replace `to` with `from`, retrying bounded Windows sharing errors.
///
/// Retries are bounded so a persistently locked destination fails instead of
/// blocking forever; the destination is always either the previous complete
/// file or the new complete file.
pub fn rename_atomic(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(not(windows))]
    {
        fs::rename(from, to)
    }
    #[cfg(windows)]
    {
        const ERROR_ACCESS_DENIED: i32 = 5;
        const ERROR_SHARING_VIOLATION: i32 = 32;
        const BACKOFFS_MS: [u64; 7] = [5, 10, 15, 20, 30, 40, 50];
        let mut attempt = 0;
        loop {
            match fs::rename(from, to) {
                Ok(()) => return Ok(()),
                Err(error)
                    if attempt < BACKOFFS_MS.len()
                        && matches!(
                            error.raw_os_error(),
                            Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION)
                        ) =>
                {
                    std::thread::sleep(Duration::from_millis(BACKOFFS_MS[attempt]));
                    attempt += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }
}

fn symlink_target(path: &Path) -> io::Result<PathBuf> {
    let mut current = path.to_path_buf();
    for _ in 0..MAX_SYMLINK_HOPS {
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                let link = fs::read_link(&current)?;
                current = match current.parent() {
                    Some(parent) if !parent.as_os_str().is_empty() => parent.join(link),
                    _ => link,
                };
            }
            Ok(_) => return Ok(current),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(current),
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other(format!(
        "more than {MAX_SYMLINK_HOPS} symlinks lead to {}",
        path.display()
    )))
}

fn staging_path(path: &Path) -> PathBuf {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.{sequence}.tmp", std::process::id()));
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use tempfile::tempdir;

    #[test]
    fn replacement_leaves_complete_contents_and_no_staging_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        atomic_write(&path, b"old").unwrap();
        atomic_write(&path, b"new").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn every_write_uses_a_distinct_staging_path() {
        let path = Path::new("settings.json");
        assert_ne!(staging_path(path), staging_path(path));
    }

    #[test]
    fn failed_write_preserves_existing_destination() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        atomic_write(&path, b"previous").unwrap();
        // A directory at the staging/destination path forces an OS error.
        let blocked_parent = dir.path().join("blocked.json");
        fs::create_dir(&blocked_parent).unwrap();
        fs::write(blocked_parent.join("child"), b"x").unwrap();
        assert!(atomic_write(&blocked_parent, b"replacement").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"previous");
        assert_eq!(
            fs::read_dir(dir.path())
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp"))
                .count(),
            0
        );
    }
}
