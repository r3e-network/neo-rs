// Copyright (C) 2015-2025 The Neo Project.
// Licensed under the MIT License.

//! Crash-safe file primitives shared by the durable stores.
//!
//! * [`crate::durable_fs::write_file_durable`] and [`crate::durable_fs::replace_file_durable`] swap a whole file
//!   for new content without ever leaving a torn one behind.
//! * [`crate::durable_fs::JsonlJournal`] appends records to a file line by line and replays them.
//!
//! Both synchronize what they write before returning, so an acknowledged
//! change survives a crash.

use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

mod journal;
mod lease;

pub use journal::{AppendError, JsonlJournal, OpenError, TailRepair};
pub use lease::{ExclusiveFileLock, JournalLease};

/// Creates the directory that will hold `path`, when it has one.
pub fn create_parent_dir(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => std::fs::create_dir_all(parent),
        _ => Ok(()),
    }
}

/// Flushes the directory entry of `path` to stable storage.
///
/// Windows commonly rejects `FlushFileBuffers` for directory handles even
/// with `FILE_FLAG_BACKUP_SEMANTICS`; the file itself has been synchronized
/// already in that case, so the refusal is accepted there.
pub fn sync_parent_directory(path: &Path) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    #[cfg(windows)]
    let directory = {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(parent)
    };
    #[cfg(not(windows))]
    let directory = File::open(parent);
    match directory.and_then(|directory| directory.sync_all()) {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Ok(()),
        Err(error) => Err(error),
    }
}

/// Replaces the content of `path` with `bytes` durably.
///
/// The new content is written to `path` + `".tmp"` in the target's directory,
/// synchronized, and swapped in through [`replace_file_durable`]. The
/// temporary file is removed when the swap fails.
pub fn write_file_durable(path: &Path, bytes: &[u8]) -> io::Result<()> {
    create_parent_dir(path)?;
    let mut temp = path.as_os_str().to_os_string();
    temp.push(".tmp");
    let temp_path = PathBuf::from(temp);
    let result = (|| -> io::Result<()> {
        {
            let mut file = File::create(&temp_path)?;
            file.write_all(bytes)?;
            file.sync_all()?;
        }
        replace_file_durable(&temp_path, path)
    })();
    if result.is_err() {
        // Best-effort cleanup; the next successful write overwrites it anyway.
        let _ = std::fs::remove_file(&temp_path);
    }
    result
}

/// Replaces `path` with `temp_path` durably.
///
/// `temp_path` must live in the same directory as the target so the swap is
/// atomic on both platforms.
///
/// * Unix: `rename` (atomic within a directory) followed by an `fsync` of the
///   parent directory so the new directory entry itself reaches storage.
/// * Windows: `MoveFileExW` with `MOVEFILE_REPLACE_EXISTING |
///   MOVEFILE_WRITE_THROUGH`, which performs the replace and flushes it in one
///   call.
pub fn replace_file_durable(
    temp_path: &std::path::Path,
    path: &std::path::Path,
) -> std::io::Result<()> {
    platform::replace(temp_path, path)
}

#[cfg(not(windows))]
#[allow(unsafe_code)]
mod platform {
    use std::fs;
    use std::path::Path;

    pub(super) fn replace(temp_path: &Path, path: &Path) -> std::io::Result<()> {
        fs::rename(temp_path, path)?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::File::open(parent)?.sync_all()?;
        }
        Ok(())
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod platform {
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(
            existing_file_name: *const u16,
            new_file_name: *const u16,
            flags: u32,
        ) -> i32;
    }

    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;

    pub(super) fn replace(temp_path: &Path, path: &Path) -> std::io::Result<()> {
        let source: Vec<u16> = temp_path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let target: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: both paths are valid, NUL-terminated UTF-16 buffers for the
        // duration of the call, and the final pointer is not retained.
        let replaced = unsafe {
            MoveFileExW(
                source.as_ptr(),
                target.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if replaced == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}

// Miri has no `fsync` for directories, which every swap here synchronizes, so
// these tests are not compiled for it.
#[cfg(all(test, not(miri)))]
mod tests {
    use super::{replace_file_durable, write_file_durable};
    use std::fs;

    #[test]
    fn replace_swaps_the_whole_file_and_consumes_the_temporary() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("state.bin");
        let temp_path = dir.path().join("state.bin.tmp");
        fs::write(&path, b"old").expect("seed target");

        fs::write(&temp_path, b"new content").expect("write temporary");
        replace_file_durable(&temp_path, &path).expect("replace");

        assert_eq!(fs::read(&path).unwrap(), b"new content");
        assert!(!temp_path.exists());
    }

    #[test]
    fn replace_creates_a_missing_target() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("fresh.bin");
        let temp_path = dir.path().join("fresh.bin.tmp");
        fs::write(&temp_path, b"payload").expect("write temporary");

        replace_file_durable(&temp_path, &path).expect("replace");

        assert_eq!(fs::read(&path).unwrap(), b"payload");
    }

    #[test]
    fn replace_reports_a_missing_temporary_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("target.bin");
        let temp_path = dir.path().join("absent.tmp");

        assert!(replace_file_durable(&temp_path, &path).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn write_replaces_the_content_and_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("fresh").join("state.bin");

        write_file_durable(&path, b"first").expect("create");
        write_file_durable(&path, b"second").expect("replace");

        assert_eq!(fs::read(&path).unwrap(), b"second");
        assert!(!dir.path().join("fresh").join("state.bin.tmp").exists());
    }

    #[test]
    fn write_removes_its_temporary_file_when_the_swap_fails() {
        let dir = tempfile::tempdir().expect("temp dir");
        // A directory in place of the target makes the swap fail.
        let path = dir.path().join("occupied");
        fs::create_dir(&path).expect("target directory");

        assert!(write_file_durable(&path, b"content").is_err());

        assert!(!dir.path().join("occupied.tmp").exists());
    }
}
