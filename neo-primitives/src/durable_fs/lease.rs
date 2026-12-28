// Copyright (C) 2015-2025 The Neo Project.
// Licensed under the MIT License.

use super::create_parent_dir;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

const INITIALIZED: &[u8] = b"neo-rs journal lease v1\n";

/// A nonblocking exclusive lock on a newly opened file.
///
/// The acquiring process releases it at the end of the guard's lifetime,
/// even if another thread is starting a subprocess at the same time.
#[derive(Debug)]
#[must_use = "dropping the guard releases the file lock"]
pub struct ExclusiveFileLock {
    file: File,
    owner_pid: u32,
}

impl ExclusiveFileLock {
    /// Take ownership of an unlocked file. Keep the guard until all writers
    /// that rely on this lock have closed.
    ///
    /// # Errors
    ///
    /// Returns [`TryLockError::WouldBlock`] on contention and the underlying
    /// I/O error if the operating system cannot lock this file.
    pub fn try_acquire(file: File) -> Result<Self, TryLockError> {
        file.try_lock()?;
        Ok(Self {
            file,
            owner_pid: std::process::id(),
        })
    }
}

impl Drop for ExclusiveFileLock {
    fn drop(&mut self) {
        // Close alone can leave the lock held until a concurrently spawned
        // child reaches exec. Never explicitly unlock the parent's copy from
        // a forked child. The OS still releases locks on the last close.
        if self.owner_pid == std::process::id() {
            let _ = self.file.unlock();
        }
    }
}

/// Exclusive local ownership of a journal, including while compaction replaces it.
///
/// Never unlink the sidecar. Another process could then lock a different
/// inode while this one is in use.
#[derive(Debug)]
pub struct JournalLease {
    path: PathBuf,
    lock: ExclusiveFileLock,
    initialized: bool,
}

impl JournalLease {
    /// Checks the reserved extension and derives the sidecar without touching disk.
    pub fn checked_path(journal: &Path) -> io::Result<PathBuf> {
        if journal.file_name().is_none()
            || journal.extension().is_some_and(|ext| {
                let ext = ext.as_encoded_bytes();
                ext.eq_ignore_ascii_case(b"lease") || ext.eq_ignore_ascii_case(b"lock")
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "journal must name a file outside the reserved .lease and .lock namespaces",
            ));
        }
        Ok(journal.with_added_extension("lease"))
    }

    /// Takes the kernel lock before any replay or torn-tail repair. Fails immediately
    /// on contention or unsupported filesystems, even if no marker was recorded.
    pub fn acquire(journal: &Path) -> io::Result<Self> {
        let path = Self::checked_path(journal)?;
        create_parent_dir(&path)?;
        // A linked journal would have more than one possible companion and
        // compaction would replace the link. Directory aliases are fine.
        for entry in [journal, path.as_path()] {
            match entry.symlink_metadata() {
                Ok(meta) if meta.is_file() => {}
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "journal and lease must be regular files",
                    ));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        let existed = path.exists();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        if !existed {
            super::sync_parent_directory(&path)?;
        }
        let mut lock = ExclusiveFileLock::try_acquire(file)?;
        let file = &mut lock.file;
        let len = file.metadata()?.len();
        let initialized = len != 0;
        if initialized {
            let mut bytes = [0; INITIALIZED.len()];
            file.read_exact(&mut bytes)?;
            if len != bytes.len() as u64 || bytes.as_slice() != INITIALIZED {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unrecognized journal lease",
                ));
            }
            if !journal.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "previously opened journal is missing",
                ));
            }
        }
        Ok(Self {
            path,
            lock,
            initialized,
        })
    }

    /// Whether this sidecar records an earlier successful journal open.
    pub fn initialized(&self) -> bool {
        self.initialized
    }

    /// Call after replay succeeds, before returning a usable writer. A later
    /// restart must not silently replace a missing journal with an empty one.
    pub fn mark_initialized(&mut self) -> io::Result<()> {
        if !self.initialized {
            self.lock.file.write_all(INITIALIZED)?;
            self.lock.file.sync_all()?;
            super::sync_parent_directory(&self.path)?;
            self.initialized = true;
        }
        Ok(())
    }
}

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use super::*;

    #[test]
    fn dropping_an_inherited_guard_cannot_unlock_its_owner() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.jsonl");
        let owner = JournalLease::acquire(&path).unwrap();
        // Model the child's view of a guard created under a different PID.
        drop(ExclusiveFileLock {
            file: owner.lock.file.try_clone().unwrap(),
            owner_pid: std::process::id().wrapping_add(1),
        });
        assert_eq!(
            JournalLease::acquire(&path).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(owner);
        assert!(!JournalLease::acquire(&path).unwrap().initialized());
    }

    #[test]
    fn journal_lock_ends_with_the_owner_even_while_a_duplicate_handle_exists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.jsonl");
        File::create_new(&path).unwrap();
        let mut owner = JournalLease::acquire(&path).unwrap();
        owner.mark_initialized().unwrap();

        // Model a descriptor temporarily inherited while another thread spawns
        // a subprocess. It has no journal writer and must not extend ownership.
        let inherited = owner.lock.file.try_clone().unwrap();
        assert!(JournalLease::acquire(&path).is_err());
        drop(owner);
        let next = JournalLease::acquire(&path).unwrap();
        assert!(next.initialized());
        drop(inherited);
        assert!(JournalLease::acquire(&path).is_err());
        drop(next);
        assert!(JournalLease::acquire(&path).unwrap().initialized());
    }
}
