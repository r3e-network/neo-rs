// Copyright (C) 2015-2025 The Neo Project.
// Licensed under the MIT License.

//! Durable JSON-lines journal shared by the append-only stores.
//!
//! One line is one record. [`JsonlJournal::append`] writes the JSON encoding of
//! a record and its line break, and synchronizes both before returning, so an
//! acknowledged record survives a crash and a torn one is never complete.
//!
//! Opening replays every terminated record in file order and repairs the tail a
//! crash left behind. Only the last line may be damaged: a record that was cut
//! off is truncated away, and a complete record that lacks only its line break
//! is kept and terminated. Anything unreadable before the tail is corruption
//! and fails the open.

use serde::Serialize;
use serde::de::DeserializeOwned;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use super::{create_parent_dir, sync_parent_directory};

/// Append handle on a JSON-lines file.
#[derive(Debug)]
pub struct JsonlJournal {
    path: PathBuf,
    /// `None` between [`Self::close`] and [`Self::reopen`].
    file: Option<File>,
    /// Repair the last open performed on the file.
    repaired: TailRepair,
    /// Set if a partial write could not be rolled back cleanly.
    poisoned: bool,
}

/// Repair an open performed on the end of the journal file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TailRepair {
    /// The file ended with a complete record (or did not exist).
    None,
    /// The last record was complete but lacked its line break; the break was written.
    Terminated,
    /// A cut-off trailing record was truncated away.
    Truncated,
}

/// Failure of [`JsonlJournal::open`].
#[non_exhaustive]
pub enum OpenError<E> {
    /// A file operation failed.
    Io(io::Error),
    /// A record before the tail could not be read.
    Corrupt {
        /// The journal file.
        path: PathBuf,
        /// Position of the unreadable record in the file.
        offset: usize,
        /// Why the record could not be decoded.
        source: serde_json::Error,
    },
    /// The replay of a verified record failed.
    Replay(E),
}

impl<E> fmt::Debug for OpenError<E>
where
    E: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => f.debug_tuple("Io").field(error).finish(),
            Self::Corrupt {
                path,
                offset,
                source,
            } => f
                .debug_struct("Corrupt")
                .field("path", path)
                .field("offset", offset)
                .field("source", source)
                .finish(),
            Self::Replay(error) => f.debug_tuple("Replay").field(error).finish(),
        }
    }
}

impl<E> fmt::Display for OpenError<E>
where
    E: fmt::Display,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "journal I/O failed: {error}"),
            Self::Corrupt {
                path,
                offset,
                source,
            } => {
                write!(
                    f,
                    "the journal {} is corrupted at byte {offset}: {source}",
                    path.display()
                )
            }
            Self::Replay(error) => write!(f, "{error}"),
        }
    }
}

impl<E> std::error::Error for OpenError<E>
where
    E: fmt::Debug + fmt::Display,
{
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Corrupt { source, .. } => Some(source),
            Self::Replay(_) => None,
        }
    }
}

/// Failure of [`JsonlJournal::append`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AppendError {
    /// A file operation failed.
    #[error("journal I/O failed: {0}")]
    Io(#[from] io::Error),
    /// The record could not be encoded as JSON.
    #[error("journal record could not be encoded: {0}")]
    Encode(#[from] serde_json::Error),
}

impl JsonlJournal {
    /// Opens (or creates) the journal and replays every record through
    /// `replay`, in file order, before repairing the tail.
    ///
    /// A replay error stops the open and leaves the file untouched.
    pub fn open<R, E>(
        path: &Path,
        mut replay: impl FnMut(R) -> Result<(), E>,
    ) -> Result<Self, OpenError<E>>
    where
        R: DeserializeOwned,
    {
        let io = OpenError::<E>::Io;
        create_parent_dir(path).map_err(io)?;
        let data = match std::fs::read(path) {
            Ok(data) => data,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(OpenError::Io(error)),
        };
        let mut offset = 0;
        let mut repaired = TailRepair::None;
        while offset < data.len() {
            let rest = &data[offset..];
            let Some(end) = rest.iter().position(|byte| *byte == b'\n') else {
                // The trailing line has no line break.
                repaired = match serde_json::from_slice::<R>(rest) {
                    Ok(record) => {
                        replay(record).map_err(OpenError::Replay)?;
                        TailRepair::Terminated
                    }
                    Err(_) => {
                        truncate_tail(path, offset as u64, data.len() as u64).map_err(io)?;
                        TailRepair::Truncated
                    }
                };
                break;
            };
            let line = &rest[..end];
            let start = offset;
            offset += end + 1;
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            match serde_json::from_slice::<R>(line) {
                Ok(record) => replay(record).map_err(OpenError::Replay)?,
                Err(source) => {
                    return Err(OpenError::Corrupt {
                        path: path.to_path_buf(),
                        offset: start,
                        source,
                    });
                }
            }
        }
        let existed = path.exists();
        let mut journal = Self {
            path: path.to_path_buf(),
            file: Some(open_append(path).map_err(io)?),
            repaired,
            poisoned: false,
        };
        if !existed {
            super::sync_parent_directory(path).map_err(io)?;
        }
        if repaired == TailRepair::Terminated {
            // Without the terminator the next append would share a line with
            // this record and both would be unreadable on the next open.
            let file = journal.handle().map_err(io)?;
            file.write_all(b"\n").map_err(io)?;
            file.sync_data().map_err(io)?;
        }
        Ok(journal)
    }

    /// Opens (or creates) the journal for appending without replaying it.
    ///
    /// A trailing line that lacks its line break is truncated away, complete
    /// or not: its record type is unknown here, so it cannot be kept.
    pub fn create(path: &Path) -> io::Result<Self> {
        create_parent_dir(path)?;
        let mut repaired = TailRepair::None;
        // A journal of nothing but a torn record is emptied: no line of it is known to be complete.
        let data = match std::fs::read(path) {
            Ok(data) => data,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        if !data.is_empty() && !data.ends_with(b"\n") {
            let valid_length = data
                .iter()
                .rposition(|byte| *byte == b'\n')
                .map_or(0, |position| position + 1);
            truncate_tail(path, valid_length as u64, data.len() as u64)?;
            repaired = TailRepair::Truncated;
        }
        let existed = path.exists();
        let file = open_append(path)?;
        if !existed {
            super::sync_parent_directory(path)?;
        }
        Ok(Self {
            path: path.to_path_buf(),
            file: Some(file),
            repaired,
            poisoned: false,
        })
    }

    /// Location of the journal file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Repair the last open performed on the file.
    pub fn repaired(&self) -> TailRepair {
        self.repaired
    }

    /// Encodes `record`, appends its line and synchronizes it to stable storage.
    ///
    /// Returns the number of bytes written, line break included.
    pub fn append(&mut self, record: &impl Serialize) -> Result<usize, AppendError> {
        if self.poisoned {
            return Err(AppendError::Io(io::Error::other(
                "journal poisoned after partial write",
            )));
        }
        let mut line = serde_json::to_vec(record)?;
        line.push(b'\n');
        let start_len = self.handle()?.metadata()?.len();
        if let Err(err) = self.handle()?.write_all(&line) {
            self.rollback_partial_write(start_len);
            return Err(AppendError::Io(err));
        }
        self.handle()?.sync_data()?;
        Ok(line.len())
    }

    fn rollback_partial_write(&mut self, start_len: u64) {
        // Release the append handle first: on Windows it blocks or lacks rights for set_len.
        self.file = None;
        let rolled_back = OpenOptions::new()
            .write(true)
            .open(&self.path)
            .and_then(|file| {
                file.set_len(start_len)?;
                file.sync_all()
            });
        if rolled_back.is_err() {
            self.poisoned = true;
        }
    }

    /// Synchronizes the file and its metadata to stable storage.
    pub fn sync(&mut self) -> io::Result<()> {
        self.handle()?.sync_all()
    }

    /// Releases the file handle so the file can be renamed or replaced.
    pub fn close(&mut self) {
        self.file = None;
    }

    /// Opens the handle again after [`Self::close`].
    pub fn reopen(&mut self) -> io::Result<()> {
        self.file = Some(open_append(&self.path)?);
        Ok(())
    }

    fn handle(&mut self) -> io::Result<&mut File> {
        if self.file.is_none() {
            self.reopen()?;
        }
        Ok(self.file.as_mut().expect("handle reopened"))
    }
}

fn open_append(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

/// Cuts everything from `valid_length` on off the journal.
///
/// `valid_length` is the start of the damaged record, so every byte that is
/// kept belongs to a complete, terminated record. The cut is refused when the
/// file no longer has the `replayed_length` bytes that were read from it: the
/// cut would then remove a record another writer appended meanwhile.
fn truncate_tail(path: &Path, valid_length: u64, replayed_length: u64) -> io::Result<()> {
    {
        // The append handle cannot do this: on Windows `append` grants no right to
        // change the file length.
        let file = OpenOptions::new().write(true).open(path)?;
        let current_length = file.metadata()?.len();
        if current_length != replayed_length {
            return Err(io::Error::other(format!(
                "the journal {} changed while it was being replayed; refusing to truncate it",
                path.display()
            )));
        }
        file.set_len(valid_length)?;
        file.sync_all()?;
    }
    sync_parent_directory(path)
}

// Miri has no `fsync` for directories, which the tail repairs synchronize, so
// these tests are not compiled for it.
#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct Record {
        id: u32,
    }

    fn journal(name: &str, contents: &[u8]) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(name);
        std::fs::write(&path, contents).expect("seed journal");
        (dir, path)
    }

    fn records(path: &Path) -> Vec<u32> {
        std::fs::read_to_string(path)
            .expect("read journal")
            .lines()
            .map(|line| serde_json::from_str::<Record>(line).expect("record").id)
            .collect()
    }

    #[test]
    fn open_replays_in_file_order_and_appends_a_complete_line() {
        let (dir, path) = journal("plain.jsonl", b"{\"id\":2}\n{\"id\":1}\n");
        let mut journal =
            JsonlJournal::open::<Record, _>(&path, |_| Ok::<(), std::convert::Infallible>(()))
                .expect("open");
        assert_eq!(journal.repaired(), TailRepair::None);
        journal.append(&Record { id: 3 }).expect("append");
        drop(journal);
        assert_eq!(records(&path), [2, 1, 3]);
        drop(dir);
    }

    #[test]
    fn a_cut_off_trailing_record_is_truncated() {
        let (dir, path) = journal("torn.jsonl", b"{\"id\":1}\n{\"id\":2");
        let journal = JsonlJournal::create(&path).expect("create");
        assert_eq!(journal.repaired(), TailRepair::Truncated);
        drop(journal);
        assert_eq!(records(&path), [1]);
        drop(dir);
    }

    #[test]
    fn a_journal_of_one_torn_record_is_emptied() {
        let (dir, path) = journal("torn-only.jsonl", b"{\"id\":");
        let mut journal = JsonlJournal::create(&path).expect("create");
        assert_eq!(journal.repaired(), TailRepair::Truncated);
        // The append must not fuse with the torn record.
        journal.append(&Record { id: 4 }).expect("append");
        drop(journal);
        assert_eq!(records(&path), [4]);
        drop(dir);
    }

    #[test]
    fn a_journal_appended_to_while_replayed_is_not_truncated() {
        let (dir, path) = journal("raced.jsonl", b"{\"id\":1}\n{\"id\":");
        // The writer the open refuses to cut: the file grows after it was read.
        let error = JsonlJournal::open::<Record, _>(&path, |_: Record| {
            std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .expect("racing writer")
                .write_all(b"2}\n{\"id\":3}\n")
                .expect("racing append");
            Ok::<(), std::convert::Infallible>(())
        })
        .expect_err("the tail must not be cut");
        assert!(
            error
                .to_string()
                .contains("changed while it was being replayed"),
            "{error}"
        );
        assert_eq!(records(&path), [1, 2, 3]);
        drop(dir);
    }

    #[test]
    fn a_complete_record_without_its_line_break_is_kept_and_terminated() {
        let (dir, path) = journal("unterminated.jsonl", b"{\"id\":1}\n{\"id\":2}");
        let mut journal =
            JsonlJournal::open::<Record, _>(&path, |_| Ok::<(), std::convert::Infallible>(()))
                .expect("open");
        assert_eq!(journal.repaired(), TailRepair::Terminated);
        // The next append must not share a line with the terminated record.
        journal.append(&Record { id: 3 }).expect("append");
        drop(journal);
        assert_eq!(records(&path), [1, 2, 3]);
        drop(dir);
    }

    #[test]
    fn a_replay_error_leaves_the_file_untouched() {
        let (dir, path) = journal("rejected.jsonl", b"{\"id\":1}\n{\"id\":2}\n");
        let error = JsonlJournal::open::<Record, _>(&path, |record| {
            (record.id != 2).then_some(()).ok_or("rejected")
        })
        .expect_err("the replay must stop");
        assert!(matches!(error, OpenError::Replay("rejected")));
        assert_eq!(
            std::fs::read(&path).expect("read journal"),
            b"{\"id\":1}\n{\"id\":2}\n"
        );
        drop(dir);
    }

    #[test]
    fn an_unreadable_record_before_the_tail_fails_the_open() {
        let (dir, path) = journal("corrupt.jsonl", b"{\"id\":1}\n{\"broken\n{\"id\":3}\n");
        let error =
            JsonlJournal::open::<Record, _>(&path, |_| Ok::<(), std::convert::Infallible>(()))
                .expect_err("a corrupt journal must not open");
        assert!(matches!(error, OpenError::Corrupt { offset: 9, .. }));
        assert!(error.to_string().contains("corrupted at byte 9"));
        assert_eq!(
            std::fs::read(&path).expect("read journal"),
            b"{\"id\":1}\n{\"broken\n{\"id\":3}\n"
        );
        drop(dir);
    }

    #[test]
    fn a_missing_journal_is_created_on_first_append() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("fresh").join("new.jsonl");
        let mut journal =
            JsonlJournal::open::<Record, _>(&path, |_| Ok::<(), std::convert::Infallible>(()))
                .expect("open");
        journal.append(&Record { id: 1 }).expect("append");
        drop(journal);
        assert_eq!(records(&path), [1]);
        drop(dir);
    }

    #[test]
    fn test_journal_append_reopens_after_close() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("reopen.jsonl");
        let mut journal =
            JsonlJournal::open::<Record, _>(&path, |_| Ok::<(), std::convert::Infallible>(()))
                .expect("open");
        journal.close();
        journal.sync().expect("sync reopens");
        journal.close();
        journal.append(&Record { id: 7 }).expect("append reopens");
        drop(journal);
        assert_eq!(records(&path), [7]);
    }

    #[test]
    fn create_propagates_non_not_found_errors() {
        let dir = tempfile::tempdir().expect("temp dir");
        assert!(JsonlJournal::create(dir.path()).is_err());
    }

    #[test]
    fn rollback_partial_write_prevents_fusing_next_record() {
        let (dir, path) = journal("partial.jsonl", b"{\"id\":1}\n");
        let mut journal =
            JsonlJournal::open::<Record, _>(&path, |_| Ok::<(), std::convert::Infallible>(()))
                .expect("open");
        let start_len = std::fs::metadata(&path).expect("len").len();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("append")
            .write_all(b"{\"id\":2")
            .expect("torn write");
        journal.rollback_partial_write(start_len);
        journal
            .append(&Record { id: 3 })
            .expect("append after rollback");
        drop(journal);
        assert_eq!(records(&path), [1, 3]);
        drop(dir);
    }

    #[test]
    fn failed_rollback_poisons_journal_against_future_appends() {
        let (dir, path) = journal("poison.jsonl", b"{\"id\":1}\n");
        let mut journal =
            JsonlJournal::open::<Record, _>(&path, |_| Ok::<(), std::convert::Infallible>(()))
                .expect("open");
        journal.path = dir.path().join("missing-dir").join("gone.jsonl");
        journal.rollback_partial_write(0);
        assert!(journal.poisoned);
        let err = journal
            .append(&Record { id: 2 })
            .expect_err("must stay poisoned");
        assert!(err.to_string().contains("poisoned"), "{err}");
        drop(dir);
    }
}
