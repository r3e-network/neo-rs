//! MDBX serializes transactions. An NCSP restore spans many transactions
//! across multiple databases, so both a running node and a restorer also
//! need exclusive ownership of each writable directory for their lifetime.

use anyhow::{Context, Result, ensure};
use neo_primitives::durable_fs::ExclusiveFileLock;
use parking_lot::Mutex;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};

pub(crate) const LOCK_NAME: &str = ".neo-rs-writer.lock";

#[derive(Default)]
pub(crate) struct StorageWriters {
    files: Mutex<Vec<(PathBuf, String, ExclusiveFileLock)>>,
}

impl StorageWriters {
    pub(crate) fn acquire(&self, path: &Path, feature: &str) -> Result<()> {
        fs::create_dir_all(path)
            .with_context(|| format!("failed to create {feature} directory {}", path.display()))?;
        let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let lock = path.join(LOCK_NAME);
        // Never truncate or unlink a lock file. Other processes might have
        // the old inode open. The OS releases the lock even on abrupt exit.
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock)
            .with_context(|| format!("cannot open {feature} writer lock {}", lock.display()))?;
        ensure!(
            file.metadata()?.is_file(),
            "expected a regular {feature} lock file"
        );
        let guard = match ExclusiveFileLock::try_acquire(file) {
            Ok(guard) => guard,
            Err(std::fs::TryLockError::WouldBlock) => anyhow::bail!(
                "{feature} database is already in use at {}. Stop its writer and use separate directories for the ledger and each index",
                path.display()
            ),
            Err(std::fs::TryLockError::Error(err)) => {
                return Err(err).with_context(|| {
                    format!("cannot lock {feature} database at {}", path.display())
                });
            }
        };
        self.files
            .lock()
            .push((canonical, feature.to_owned(), guard));
        Ok(())
    }

    pub(crate) fn ensure_acquired(&self, path: &Path, feature: &str) -> Result<()> {
        if let Ok(canonical) = fs::canonicalize(path)
            && self
                .files
                .lock()
                .iter()
                .any(|(held, held_feature, _)| held == &canonical && held_feature == feature)
        {
            return Ok(());
        }
        self.acquire(path, feature)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ncsp_writer_excludes_aliases_and_releases_without_removing_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("ledger");
        let logs = dir.path().join("logs");
        let owner = StorageWriters::default();
        owner.acquire(&ledger, "ledger").unwrap();
        owner.acquire(&logs, "ApplicationLogs").unwrap();
        let alias = logs.join("..").join("ledger");
        let err = owner.acquire(&alias, "TokensTracker").unwrap_err();
        assert!(err.to_string().contains("already in use"), "{err:#}");
        let next = StorageWriters::default();
        assert!(next.acquire(&logs, "ApplicationLogs").is_err());
        drop(owner);
        assert!(logs.join(LOCK_NAME).exists());
        next.acquire(&logs, "ApplicationLogs").unwrap();
        next.acquire(&ledger, "ledger").unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn ncsp_writer_rejects_symbolic_aliases_to_an_open_store() {
        let parent = tempfile::tempdir().unwrap();
        let path = parent.path().join("ledger");
        let alias = parent.path().join("receipts");
        let owner = StorageWriters::default();
        owner.acquire(&path, "ledger").unwrap();
        std::os::unix::fs::symlink(&path, &alias).unwrap();
        assert!(owner.acquire(&alias, "ApplicationLogs").is_err());
    }
}
