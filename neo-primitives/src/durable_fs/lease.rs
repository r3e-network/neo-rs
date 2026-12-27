// Copyright (C) 2015-2025 The Neo Project.
// Licensed under the MIT License.

use super::create_parent_dir;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

const INITIALIZED: &[u8] = b"neo-rs journal lease v1\n";

/// Exclusive local ownership of a journal, including while compaction replaces it.
///
/// Only the open file handle owns the lock. Never unlink the sidecar: doing so
/// could let another process lock a different inode while this one is in use.
#[derive(Debug)]
pub struct JournalLease {
    file: File,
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
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        file.try_lock()?;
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
        Ok(Self { file, initialized })
    }

    /// Whether this sidecar records an earlier successful journal open.
    pub fn initialized(&self) -> bool {
        self.initialized
    }

    /// Call after replay succeeds, before returning a usable writer. A later
    /// restart must not silently replace a missing journal with an empty one.
    pub fn mark_initialized(&mut self) -> io::Result<()> {
        if !self.initialized {
            self.file.write_all(INITIALIZED)?;
            self.file.sync_all()?;
            self.initialized = true;
        }
        Ok(())
    }
}
