//! CLI argument parsing, validation, and `--resume` side-car loading for `state-root-sweep`.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, ValueEnum};

use super::TOOL;
use super::report::provenance;

/// How the database handle is obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(super) enum OpenMode {
    /// `DB::open_for_read_only` — the primary directory is opened without any
    /// write permission path in RocksDB.
    ReadOnly,
    /// `DB::open_as_secondary` — RocksDB tails the primary through a
    /// caller-supplied scratch directory; nothing is written to the primary.
    Secondary,
}

impl OpenMode {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::Secondary => "secondary",
        }
    }

    pub(super) fn open_api(self) -> &'static str {
        match self {
            Self::ReadOnly => "DB::open_for_read_only(error_if_log_file_exist=false)",
            Self::Secondary => "DB::open_as_secondary + try_catch_up_with_primary",
        }
    }
}

#[derive(Debug, Clone, Parser)]
#[command(
    name = "state-root-sweep",
    about = "Compare persisted state roots against a reference JSONL without mutating the database",
    long_about = None,
    after_long_help = "The tool is strictly read-only: the database is opened with \
DB::open_for_read_only (or DB::open_as_secondary) and no compaction, flush, repair, WAL replay, \
checkpoint, migration or schema change is ever requested. There is no --write or any other \
mutation option.\n\nExit codes: 0 = every requested height compared and matched, \
1 = mismatch/missing height/decode failure/corrupt reference/incomplete sweep, 2 = usage error, \
3 = operational error (database, reference or output unreadable/unwritable)."
)]
pub(super) struct Args {
    /// RocksDB directory holding the chain and state service records.
    #[arg(long)]
    pub(super) db: PathBuf,
    /// Reference JSONL with one {"height", "roothash"} object per line.
    #[arg(long)]
    pub(super) reference: PathBuf,
    /// First height compared (inclusive).
    #[arg(long, default_value_t = 0)]
    pub(super) start_height: u32,
    /// Last height compared (inclusive). Defaults to the local state-root
    /// cursor, then to the highest height present in the reference.
    #[arg(long)]
    pub(super) end_height: Option<u32>,
    /// Path of the machine-readable JSON result.
    #[arg(long)]
    pub(super) output: PathBuf,
    /// Database open mode.
    #[arg(long, value_enum, default_value_t = OpenMode::ReadOnly)]
    pub(super) mode: OpenMode,
    /// Scratch directory for --mode secondary (required there, refused otherwise).
    #[arg(long)]
    pub(super) secondary_path: Option<PathBuf>,
    /// Stop at the first hash mismatch instead of collecting every mismatch.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    pub(super) stop_on_first_mismatch: bool,
    /// Report progress every N heights (also used for reference rows).
    #[arg(long, default_value_t = 100_000)]
    pub(super) progress_every: u64,
    /// Directory for the temporary height index (defaults to the output parent).
    #[arg(long)]
    pub(super) temp_dir: Option<PathBuf>,
    /// Keep the temporary height index instead of deleting it.
    #[arg(long)]
    pub(super) keep_temp: bool,
    /// Resume an interrupted sweep from the progress side-car next to the
    /// output; the side-car is removed when the sweep completes cleanly.
    #[arg(long)]
    pub(super) resume: bool,
}

impl Args {
    pub(super) fn validate(&self) -> Result<()> {
        if self.db.as_os_str().is_empty() {
            bail!("--db must not be empty");
        }
        if !self.db.is_dir() {
            bail!(
                "--db {} is not a readable database directory",
                self.db.display()
            );
        }
        if self.reference.as_os_str().is_empty() || !self.reference.is_file() {
            bail!(
                "--reference {} is not a readable file",
                self.reference.display()
            );
        }
        if self.output.as_os_str().is_empty() {
            bail!("--output must not be empty");
        }
        if self.progress_every == 0 {
            bail!("--progress-every must be greater than zero");
        }
        match (self.mode, &self.secondary_path) {
            (OpenMode::Secondary, None) => {
                bail!("--mode secondary requires --secondary-path (a scratch directory)")
            }
            (OpenMode::ReadOnly, Some(path)) => {
                bail!(
                    "--secondary-path {} is only valid with --mode secondary",
                    path.display()
                )
            }
            (OpenMode::Secondary, Some(secondary)) => {
                let db = std::path::absolute(&self.db).unwrap_or_else(|_| self.db.clone());
                let secondary =
                    std::path::absolute(secondary).unwrap_or_else(|_| secondary.clone());
                if secondary == db || secondary.starts_with(&db) {
                    bail!(
                        "--secondary-path {} must be outside --db {}: RocksDB writes its \
                         secondary copies there and the primary must stay untouched",
                        secondary.display(),
                        db.display()
                    );
                }
            }
            (OpenMode::ReadOnly, None) => {}
        }
        // Refuse a side-car that cannot continue this run before any database
        // is opened, so the refusal is a usage error like the other refusals.
        let resume_point = self.load_resume_point()?;
        if let (Some(point), Some(end)) = (&resume_point, self.end_height) {
            self.ensure_resume_within(point, end)?;
        }
        Ok(())
    }

    /// Path of the resume side-car: `--output` plus a suffix. Replacing the
    /// extension instead would make `report` and `report.json` share one file.
    pub(super) fn progress_path(&self) -> PathBuf {
        let mut path = self.output.as_os_str().to_owned();
        path.push(".progress.jsonl");
        PathBuf::from(path)
    }

    /// Refuses a side-car that already verified heights above `end`: the report
    /// would otherwise carry a compared count its own requested range cannot hold.
    pub(super) fn ensure_resume_within(&self, point: &ResumePoint, end: u32) -> Result<()> {
        if point.height > end {
            bail!(
                "resume side-car {} already verified height {}, above the resolved end height {}; \
                 rerun with the original --end-height or drop --resume",
                self.progress_path().display(),
                point.height,
                end
            );
        }
        Ok(())
    }

    /// Loads the last complete record of the resume side-car.
    ///
    /// `Ok(None)` when resume is disabled or no side-car exists. A side-car
    /// that disagrees with this run (database path, reference identity,
    /// requested start height) or that recorded any anomaly — mismatch,
    /// missing height, decode failure — is refused: the interrupted sweep
    /// found problems and must be rerun without `--resume` instead.
    pub(super) fn load_resume_point(&self) -> Result<Option<ResumePoint>> {
        if !self.resume {
            return Ok(None);
        }
        let path = self.progress_path();
        if !path.exists() {
            return Ok(None);
        }
        let text = {
            use std::io::{Read as _, Seek as _, SeekFrom};
            const MAX_PROGRESS_TAIL_BYTES: u64 = 1024 * 1024;
            let mut file = std::fs::File::open(&path)
                .with_context(|| format!("failed to open {}", path.display()))?;
            let len = file
                .metadata()
                .with_context(|| format!("failed to stat {}", path.display()))?
                .len();
            if len == 0 {
                return Ok(None);
            }
            let seek_from = len.saturating_sub(MAX_PROGRESS_TAIL_BYTES);
            file.seek(SeekFrom::Start(seek_from))?;
            let mut buf = Vec::new();
            file.take(MAX_PROGRESS_TAIL_BYTES + 1)
                .read_to_end(&mut buf)?;
            let slice = if seek_from > 0 {
                let start = buf.iter().position(|&b| b == b'\n').map_or(0, |p| p + 1);
                &buf[start..]
            } else {
                &buf[..]
            };
            String::from_utf8_lossy(slice).into_owned()
        };
        // A run that never reached a cadence boundary leaves the side-car it
        // created empty: nothing to continue from, so start from scratch.
        if text.is_empty() {
            return Ok(None);
        }
        // A crash can truncate the final line: only complete records count.
        let last = text
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .rfind(|record| {
                record.get("tool").and_then(|value| value.as_str()) == Some(TOOL)
                    && record
                        .get("height")
                        .and_then(serde_json::Value::as_u64)
                        .is_some()
            });
        let Some(record) = last else {
            bail!(
                "resume side-car {} holds no complete record; delete it or drop --resume",
                path.display()
            );
        };
        let field_str = |name: &str| {
            record
                .get(name)
                .and_then(|value| value.as_str())
                .map(str::to_owned)
        };
        let field_u64 = |name: &str| {
            record
                .get(name)
                .and_then(serde_json::Value::as_u64)
                .with_context(|| format!("resume side-car {} is missing '{name}'", path.display()))
        };
        let db = std::path::absolute(&self.db).unwrap_or_else(|_| self.db.clone());
        let stored_db = field_str("db").unwrap_or_default();
        if stored_db != db.display().to_string() {
            bail!(
                "resume side-car {} was written for database '{stored_db}', not '{}'; \
                 delete it or drop --resume",
                path.display(),
                db.display()
            );
        }
        let stored_reference = field_str("reference").unwrap_or_default();
        if stored_reference != provenance(&self.reference)? {
            bail!(
                "resume side-car {} was written for reference {stored_reference}, which no \
                 longer matches the current --reference; delete it or drop --resume",
                path.display()
            );
        }
        let stored_start = field_u64("start_height")?;
        if stored_start != u64::from(self.start_height) {
            bail!(
                "resume side-car {} was written for --start-height {stored_start}, not {}; \
                 delete it or drop --resume",
                path.display(),
                self.start_height
            );
        }
        let height = u32::try_from(field_u64("height")?).context("recorded height exceeds u32")?;
        if height < self.start_height {
            bail!(
                "resume side-car {} recorded height {height} below --start-height {}; \
                 delete it or drop --resume",
                path.display(),
                self.start_height
            );
        }
        for name in [
            "mismatches",
            "missing_local",
            "missing_reference",
            "decode_errors",
        ] {
            let value = field_u64(name)?;
            if value > 0 {
                bail!(
                    "resume side-car {} recorded {name}={value}; the interrupted sweep found \
                     problems and must be rerun without --resume",
                    path.display()
                );
            }
        }
        let dup_conflicting = record
            .get("duplicate_conflicting")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        if dup_conflicting > 0 {
            bail!(
                "resume side-car {} recorded duplicate_conflicting={dup_conflicting}; \
                 the interrupted sweep found conflicting reference heights and must be rerun \
                 without --resume",
                path.display()
            );
        }
        let compared = field_u64("compared")?;
        let matches = field_u64("matches")?;
        // An anomaly-free record has compared every height from `--start-height`
        // up to `height`, and all of them matched. Anything else is an edited or
        // corrupt side-car whose totals must not enter a "pass" report.
        let expected = u64::from(height) - u64::from(self.start_height) + 1;
        if compared != expected || matches != expected {
            bail!(
                "resume side-car {} is inconsistent (height {height}, compared {compared}, \
                 matches {matches}, expected {expected}); delete it or drop --resume",
                path.display()
            );
        }
        Ok(Some(ResumePoint {
            height,
            compared,
            matches,
        }))
    }
}

/// Last cleanly verified position recorded by a previous `--resume` run.
#[derive(Debug, Clone, Copy)]
pub(super) struct ResumePoint {
    /// Last height the interrupted sweep verified.
    pub(super) height: u32,
    /// Heights that run had compared.
    pub(super) compared: u64,
    /// Matches that run had found (the recorded segment is anomaly-free).
    pub(super) matches: u64,
}
