//! Progress logging and JSON result serialization for `state-root-sweep`.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result};
use serde::Serialize;

use super::TOOL;
use super::sweep_core::{Mismatch, Observation};

/// Appends the resume side-car at the configured cadence.
pub(super) struct ProgressLog {
    file: std::fs::File,
    next_height: u64,
    every: u64,
    db: String,
    reference: String,
    start_height: u32,
    /// Compared heights recorded before this run segment, so a resume chain
    /// keeps one cumulative total across every interrupted attempt.
    prior_compared: u64,
    /// Matches recorded before this run segment.
    prior_matches: u64,
    /// Conflicting duplicate reference heights seen during index build.
    duplicate_conflicting: u64,
}

impl ProgressLog {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn open(
        path: &Path,
        next_height: u64,
        every: u64,
        db: String,
        reference: String,
        start_height: u32,
        prior_compared: u64,
        prior_matches: u64,
        duplicate_conflicting: u64,
    ) -> Result<Self> {
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("failed to open the progress side-car {}", path.display()))?;
        // A crash can leave the final line without its newline. Appending after
        // it would glue the next record onto the torn one and lose both at the
        // next resume, so terminate the tail first.
        let length = file
            .metadata()
            .with_context(|| format!("failed to stat the progress side-car {}", path.display()))?
            .len();
        if length > 0 {
            file.seek(SeekFrom::End(-1))
                .context("failed to seek to the progress side-car tail")?;
            let mut last = [0_u8; 1];
            file.read_exact(&mut last)
                .context("failed to read the progress side-car tail")?;
            if last[0] != b'\n' {
                file.write_all(b"\n")
                    .context("failed to terminate the progress side-car tail")?;
            }
        }
        Ok(Self {
            file,
            next_height,
            every,
            db,
            reference,
            start_height,
            prior_compared,
            prior_matches,
            duplicate_conflicting,
        })
    }

    /// Writes one record per line at the cadence boundary; every record is
    /// flushed so a crash keeps all completed records.
    pub(super) fn observe(&mut self, observation: &Observation) -> Result<()> {
        let height = u64::from(observation.height);
        if height < self.next_height {
            return Ok(());
        }
        let line = serde_json::json!({
            "tool": TOOL,
            "db": self.db,
            "reference": self.reference,
            "start_height": self.start_height,
            "height": observation.height,
            "compared": self.prior_compared + observation.processed,
            "matches": self.prior_matches + observation.matches,
            "mismatches": observation.mismatches,
            "missing_local": observation.missing_local,
            "missing_reference": observation.missing_reference,
            "decode_errors": observation.decode_errors,
            "duplicate_conflicting": self.duplicate_conflicting,
        });
        // One write per record, so the newline cannot be lost on its own.
        let mut record = line.to_string();
        record.push('\n');
        self.file
            .write_all(record.as_bytes())
            .context("failed to append a progress side-car record")?;
        self.file
            .flush()
            .context("failed to flush the progress side-car")?;
        self.next_height = height + self.every;
        Ok(())
    }
}

/// Windowed + cumulative rate reporter.
pub(super) struct Reporter {
    label: &'static str,
    every: u64,
    next: u64,
    last_count: u64,
    last_at: Instant,
    started: Instant,
}

impl Reporter {
    pub(super) fn new(label: &'static str, every: u64) -> Self {
        let now = Instant::now();
        Self {
            label,
            every: every.max(1),
            next: every.max(1),
            last_count: 0,
            last_at: now,
            started: now,
        }
    }

    pub(super) fn observe(&mut self, count: u64, height: Option<u32>) {
        if count < self.next {
            return;
        }
        let now = Instant::now();
        let window = now.duration_since(self.last_at).as_secs_f64().max(1e-9);
        let cumulative = now.duration_since(self.started).as_secs_f64().max(1e-9);
        let window_items = count - self.last_count;
        let height = height.map_or_else(|| "n/a".to_owned(), |h| h.to_string());
        println!(
            "[progress] {} count={count} height={height} window={window_items} in {window:.2}s \
             ({:.0}/s) cumulative={count} in {cumulative:.2}s ({:.0}/s)",
            self.label,
            window_items as f64 / window,
            count as f64 / cumulative,
        );
        self.last_count = count;
        self.last_at = now;
        self.next = count.saturating_add(self.every);
    }
}

#[derive(Debug, Serialize)]
pub(super) struct Report {
    pub(super) tool: &'static str,
    pub(super) version: &'static str,
    pub(super) verdict: &'static str,
    pub(super) exit_code: i32,
    pub(super) requested: RequestedRange,
    pub(super) db: DbReport,
    pub(super) reference: ReferenceReport,
    pub(super) comparison: ComparisonReport,
    pub(super) local_cursor: CursorReport,
    pub(super) timing: TimingReport,
    pub(super) temp_index: TempIndexReport,
    pub(super) resume: Option<ResumeReport>,
}

/// Resume accounting, present only when a side-car resume point was loaded.
#[derive(Debug, Serialize)]
pub(super) struct ResumeReport {
    /// First height this run compared (`None` when the recorded range was
    /// already complete).
    pub(super) resumed_from: Option<u32>,
    /// Side-car path.
    pub(super) progress_file: String,
    /// Last height recorded by the interrupted run.
    pub(super) prior_height: Option<u32>,
    /// Heights the interrupted run had compared.
    pub(super) prior_compared: u64,
    /// Whether the side-car was removed after the clean completion.
    pub(super) removed: bool,
}

#[derive(Debug, Serialize)]
pub(super) struct RequestedRange {
    pub(super) start_height: u32,
    pub(super) end_height: u32,
    pub(super) end_height_source: &'static str,
    pub(super) total_heights: u64,
}

#[derive(Debug, Serialize)]
pub(super) struct DbReport {
    pub(super) path: String,
    pub(super) open_mode: &'static str,
    pub(super) open_api: &'static str,
    pub(super) secondary_path: Option<String>,
    pub(super) key_schema: &'static str,
}

#[derive(Debug, Serialize)]
pub(super) struct ReferenceReport {
    pub(super) path: String,
    pub(super) provenance: String,
    pub(super) rows_read: u64,
    pub(super) rows_indexed: u64,
    pub(super) rows_below_start: u64,
    pub(super) rows_above_end: u64,
    pub(super) observed_ascending: bool,
    pub(super) duplicate_identical_heights: u64,
    pub(super) duplicate_conflicting_heights: u64,
    pub(super) first_conflict_height: Option<u32>,
}

#[derive(Debug, Serialize)]
pub(super) struct ComparisonReport {
    pub(super) compared_heights: u64,
    pub(super) matches: u64,
    pub(super) mismatches: u64,
    pub(super) missing_local: u64,
    pub(super) missing_reference: u64,
    pub(super) decode_errors: u64,
    pub(super) first_mismatch: Option<MismatchReport>,
    pub(super) first_missing_local_height: Option<u32>,
    pub(super) first_missing_reference_height: Option<u32>,
    pub(super) first_local_height: Option<u32>,
    pub(super) last_local_height: Option<u32>,
    pub(super) sweep_complete: bool,
}

#[derive(Debug, Serialize)]
pub(super) struct MismatchReport {
    pub(super) height: u32,
    pub(super) local: String,
    pub(super) reference: String,
}

#[derive(Debug, Serialize)]
pub(super) struct CursorReport {
    pub(super) key_hex: String,
    pub(super) local_root_index: Option<u32>,
    pub(super) validated_root_index: Option<u32>,
}

#[derive(Debug, Serialize)]
pub(super) struct TimingReport {
    pub(super) elapsed_seconds: f64,
    pub(super) reference_scan_seconds: f64,
    pub(super) comparison_seconds: f64,
    pub(super) heights_per_second: f64,
}

#[derive(Debug, Serialize)]
pub(super) struct TempIndexReport {
    pub(super) path: String,
    pub(super) bytes: u64,
    pub(super) removed: bool,
}

pub(super) fn provenance(path: &Path) -> Result<String> {
    let metadata = std::fs::metadata(path)
        .with_context(|| format!("failed to stat reference {}", path.display()))?;
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or_else(|| "unknown".to_owned(), |delta| delta.as_secs().to_string());
    Ok(format!(
        "file={} bytes={} modified_unix={modified}",
        canonical.display(),
        metadata.len()
    ))
}

pub(super) fn mismatch_report(mismatch: &Mismatch) -> MismatchReport {
    MismatchReport {
        height: mismatch.height,
        local: mismatch.local_hex(),
        reference: mismatch.reference_hex(),
    }
}
