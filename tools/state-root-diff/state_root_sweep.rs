//! Strictly read-only state-root sweep for an already completed replay.
//!
//! Task 59: Task 52 needs to verify a finished MainNet replay from outside the
//! node, without any possibility of touching the database that produced it.
//!
//! # Safety contract
//!
//! * The database is opened with `DB::open_for_read_only` (default) or
//!   `DB::open_as_secondary`; the read-write `RocksDbStore::open` path is never
//!   used and is not reachable from this binary.
//! * No compaction, flush, repair, WAL replay/write, checkpoint, migration or
//!   schema change is requested. There is no `--write` flag and no mutation
//!   option at all, so an operator cannot opt out of read-only behaviour.
//! * All reads go through one bounded forward iterator over the state-root key
//!   range plus point lookups of the two progress cursors.
//! * `--resume` records progress in a side-car file next to the output
//!   (`<output>.progress.jsonl`); the database is never written in any mode.
//! * The reference file is streamed into a disk-backed height index, so memory
//!   stays bounded even though the reference holds 13.15M rows in unordered
//!   order (see `sweep/reference_index.rs`).
//!
//! # Exit codes
//!
//! * `0` — every requested height was compared and matched.
//! * `1` — verification failure: mismatch, missing local/reference height,
//!   undecodable record, corrupt reference, or an incomplete sweep.
//! * `2` — usage error: clap rejected the arguments, or the arguments were
//!   refused by this tool (empty paths, secondary mode without an external
//!   scratch path, a mutation-like combination).
//! * `3` — operational error: the database or reference could not be opened or
//!   read, or the result file could not be written.

#[path = "sweep/cli.rs"]
mod cli;
#[path = "sweep/reference.rs"]
mod reference;
#[path = "sweep/reference_index.rs"]
mod reference_index;
#[path = "sweep/report.rs"]
mod report;
#[path = "sweep/sweep.rs"]
mod sweep_core;
#[cfg(test)]
#[path = "sweep/tests.rs"]
mod tests;

use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use clap::Parser;
use rocksdb::{DB, Options};

use neo_state_service::record_schema;

use crate::cli::{Args, OpenMode};
use crate::reference_index::HeightHashIndex;
use crate::report::{
    ComparisonReport, CursorReport, DbReport, ProgressLog, ReferenceReport, Report, Reporter,
    RequestedRange, ResumeReport, TempIndexReport, TimingReport, mismatch_report, provenance,
};
use crate::sweep_core::{Observation, SweepConfig, SweepOutcome};

const TOOL: &str = "state-root-sweep";
/// Every requested height matched.
const EXIT_OK: i32 = 0;
/// Mismatch, missing height, decode failure, corrupt reference or partial sweep.
const EXIT_VERIFICATION_FAILED: i32 = 1;
/// Arguments were refused before any database was opened.
const EXIT_USAGE: i32 = 2;
/// The database/reference/output could not be read or written.
const EXIT_OPERATIONAL_ERROR: i32 = 3;

/// An opened, read-only database handle plus the facts reported in the result.
struct Database {
    db: DB,
    open_mode: &'static str,
    open_api: &'static str,
}

fn open_database(args: &Args) -> Result<Database> {
    let mut options = Options::default();
    // Never create, never overwrite, never repair: a missing database or a
    // damaged manifest must fail instead of being "fixed" behind the operator's
    // back.
    options.create_if_missing(false);
    options.set_error_if_exists(false);
    options.set_paranoid_checks(true);
    // Belt and braces: even if a caller later reuses these options for a
    // writable handle, background compaction and WAL writes stay disabled.
    // Read-only handles cannot write at all.
    options.set_disable_auto_compactions(true);
    options.set_max_open_files(1_024);

    match args.mode {
        OpenMode::ReadOnly => {
            // `error_if_log_file_exist=false`: a database stopped after an
            // unclean shutdown still carries WAL `*.log` files. Read-only open
            // never performs WAL recovery, so tolerating them cannot replay or
            // write anything, while refusing them would block exactly the
            // post-crash databases QA must inspect.
            let db = DB::open_for_read_only(&options, &args.db, false)
                .with_context(|| format!("failed to open {} read-only", args.db.display()))?;
            Ok(Database {
                db,
                open_mode: OpenMode::ReadOnly.as_str(),
                open_api: OpenMode::ReadOnly.open_api(),
            })
        }
        OpenMode::Secondary => {
            let secondary = args
                .secondary_path
                .as_ref()
                .context("--mode secondary requires --secondary-path")?;
            std::fs::create_dir_all(secondary).with_context(|| {
                format!("failed to create secondary path {}", secondary.display())
            })?;
            let db = DB::open_as_secondary(&options, &args.db, secondary).with_context(|| {
                format!(
                    "failed to open {} as a secondary through {}",
                    args.db.display(),
                    secondary.display()
                )
            })?;
            db.try_catch_up_with_primary()
                .context("secondary failed to catch up with the primary")?;
            Ok(Database {
                db,
                open_mode: OpenMode::Secondary.as_str(),
                open_api: OpenMode::Secondary.open_api(),
            })
        }
    }
}

fn run(args: &Args) -> Result<Report> {
    args.validate()?;
    let started = Instant::now();

    let provenance = provenance(&args.reference)?;
    let resume_point = args.load_resume_point()?;

    // Startup line: names the open mode, the exact API, the namespace schema and
    // the fact that no mutation path exists before anything is read.
    println!(
        "[startup] mode={} api=\"{}\" db=\"{}\" reference=\"{}\" schema=\"{}\" \
         mutation_options=none resume={}",
        args.mode.as_str(),
        args.mode.open_api(),
        args.db.display(),
        args.reference.display(),
        record_schema::KEY_LAYOUT,
        args.resume,
    );
    if let Some(point) = &resume_point {
        println!(
            "[resume] prior_height={} prior_compared={} file=\"{}\"",
            point.height,
            point.compared,
            args.progress_path().display()
        );
    }
    if args.mode == OpenMode::Secondary {
        println!(
            "[startup] secondary scratch path=\"{}\"",
            args.secondary_path
                .as_ref()
                .map_or_else(String::new, |path| path.display().to_string())
        );
    }

    let database = open_database(args)?;
    let (local_cursor, validated_cursor) = sweep_core::read_cursors(&database.db)
        .context("failed to read the local state-root cursors")?;

    // Resolve the end height before the reference pass when possible. Without
    // an explicit flag and without a cursor, the reference pass runs open-ended
    // and the highest indexed height becomes the end.
    let (planned_end, planned_source) = match args.end_height {
        Some(end) => (Some(end), "cli"),
        None => (local_cursor, "local_cursor"),
    };
    if args.start_height > planned_end.unwrap_or(u32::MAX) {
        bail!(
            "--start-height {} is above the resolved end height {}",
            args.start_height,
            planned_end.unwrap_or(u32::MAX)
        );
    }

    let temp_dir = args.temp_dir.clone().unwrap_or_else(|| {
        args.output
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
    });
    let mut index = HeightHashIndex::create(&temp_dir, args.keep_temp).with_context(|| {
        format!(
            "failed to create the temporary height index in {}",
            temp_dir.display()
        )
    })?;

    let effective_start = match &resume_point {
        None => args.start_height,
        Some(point) => point
            .height
            .checked_add(1)
            .context("resume height exceeds u32::MAX")?,
    };
    let scan_started = Instant::now();
    let mut reference_progress = Reporter::new("reference", args.progress_every);
    let scan = reference::build(
        &args.reference,
        effective_start,
        planned_end,
        &mut index,
        |rows| reference_progress.observe(rows, None),
    )?;
    index
        .seal()
        .context("failed to finalize the temporary height index")?;
    let reference_scan_seconds = scan_started.elapsed().as_secs_f64();

    let (end, end_source) = match planned_end {
        Some(end) => (end, planned_source),
        None => match scan.max_indexed {
            Some(max) => (max, "reference_max"),
            // The reference is byte-identical to the one the interrupted run
            // read (its provenance was checked), so no row above the recorded
            // height means that height is the reference's last one.
            None => match resume_point {
                Some(point) => (point.height, "resume_point"),
                None => bail!(
                    "no --end-height was given and neither the local cursor nor the reference \
                     provides a height at or above --start-height {}",
                    args.start_height
                ),
            },
        },
    };
    if let Some(point) = &resume_point {
        args.ensure_resume_within(point, end)?;
    }

    println!(
        "[reference] rows={} indexed={} below_start={} above_end={} ascending={} max_indexed={:?}",
        scan.rows_read,
        scan.rows_indexed,
        scan.rows_below_start,
        scan.rows_above_end,
        scan.observed_ascending,
        scan.max_indexed,
    );

    let config = SweepConfig {
        start: effective_start,
        end,
        stop_on_first_mismatch: args.stop_on_first_mismatch,
    };
    let this_run_total = if effective_start <= end {
        u64::from(end) - u64::from(effective_start) + 1
    } else {
        0
    };
    let mut sweep_progress = Reporter::new("sweep", args.progress_every);
    let mut progress_log = if args.resume {
        let next_height = resume_point.as_ref().map_or_else(
            || u64::from(effective_start) + args.progress_every,
            |point| u64::from(point.height) + args.progress_every,
        );
        let prior = resume_point.as_ref();
        Some(
            ProgressLog::open(
                &args.progress_path(),
                next_height,
                args.progress_every,
                std::path::absolute(&args.db)
                    .unwrap_or_else(|_| args.db.clone())
                    .display()
                    .to_string(),
                provenance.clone(),
                args.start_height,
                prior.map_or(0, |point| point.compared),
                prior.map_or(0, |point| point.matches),
            )
            .context("failed to prepare the resume progress side-car")?,
        )
    } else {
        None
    };
    let mut progress_error: Option<anyhow::Error> = None;
    let outcome = if this_run_total == 0 {
        // The recorded range already covers the whole request: report a clean
        // pass without touching the database again.
        SweepOutcome {
            sweep_complete: true,
            ..SweepOutcome::default()
        }
    } else {
        let result = sweep_core::sweep(
            &database.db,
            &mut index,
            &config,
            |observation: Observation| {
                sweep_progress.observe(observation.processed, Some(observation.height));
                if let Some(log) = progress_log.as_mut()
                    && let Err(error) = log.observe(&observation)
                {
                    progress_error.get_or_insert(error);
                }
            },
        );
        // A broken side-car must fail the run before the report claims a
        // pass: the resume chain would silently end at the last flush.
        if let Some(error) = progress_error {
            return Err(error);
        }
        result?
    };

    let index_stats = index.stats().clone();
    let index_bytes = index.allocated_bytes();
    let index_path = index.path().display().to_string();
    drop(index);

    // The requested range is the operator's original request — `--start-height`
    // through `end` — even when `--resume` skips an already verified prefix.
    let total_heights = u64::from(end) - u64::from(args.start_height) + 1;
    let range_clean = if this_run_total == 0 {
        outcome.sweep_complete
    } else {
        outcome.is_clean()
    };
    let clean =
        range_clean && outcome.compared == this_run_total && index_stats.duplicate_conflicting == 0;
    let exit_code = if clean {
        EXIT_OK
    } else {
        EXIT_VERIFICATION_FAILED
    };
    let elapsed = started.elapsed().as_secs_f64();

    let mut progress_removed = false;
    if args.resume && clean {
        match std::fs::remove_file(args.progress_path()) {
            Ok(()) => progress_removed = true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                progress_removed = true;
            }
            Err(_) => {}
        }
    }
    let prior = resume_point.as_ref();

    let report = Report {
        tool: TOOL,
        version: env!("CARGO_PKG_VERSION"),
        verdict: if clean { "pass" } else { "fail" },
        exit_code,
        requested: RequestedRange {
            start_height: args.start_height,
            end_height: end,
            end_height_source: end_source,
            total_heights,
        },
        db: DbReport {
            path: args.db.display().to_string(),
            open_mode: database.open_mode,
            open_api: database.open_api,
            secondary_path: args
                .secondary_path
                .as_ref()
                .map(|path| path.display().to_string()),
            key_schema: record_schema::KEY_LAYOUT,
        },
        reference: ReferenceReport {
            path: args.reference.display().to_string(),
            provenance,
            rows_read: scan.rows_read,
            rows_indexed: scan.rows_indexed,
            rows_below_start: scan.rows_below_start,
            rows_above_end: scan.rows_above_end,
            observed_ascending: scan.observed_ascending,
            duplicate_identical_heights: index_stats.duplicate_identical,
            duplicate_conflicting_heights: index_stats.duplicate_conflicting,
            first_conflict_height: index_stats.first_conflict_height,
        },
        comparison: ComparisonReport {
            compared_heights: outcome.compared + prior.map_or(0, |point| point.compared),
            matches: outcome.matches + prior.map_or(0, |point| point.matches),
            mismatches: outcome.mismatches,
            missing_local: outcome.missing_local,
            missing_reference: outcome.missing_reference,
            decode_errors: outcome.decode_errors,
            first_mismatch: outcome.first_mismatch.as_ref().map(mismatch_report),
            first_missing_local_height: outcome.first_missing_local,
            first_missing_reference_height: outcome.first_missing_reference,
            first_local_height: outcome.first_local_height,
            last_local_height: outcome.last_local_height,
            sweep_complete: outcome.sweep_complete,
        },
        local_cursor: CursorReport {
            key_hex: to_hex(&record_schema::local_root_cursor_key().to_array()),
            local_root_index: local_cursor,
            validated_root_index: validated_cursor,
        },
        timing: TimingReport {
            elapsed_seconds: elapsed,
            reference_scan_seconds,
            comparison_seconds: outcome.elapsed.as_secs_f64(),
            heights_per_second: if outcome.elapsed.as_secs_f64() > 0.0 {
                outcome.compared as f64 / outcome.elapsed.as_secs_f64()
            } else {
                0.0
            },
        },
        temp_index: TempIndexReport {
            path: index_path,
            bytes: index_bytes,
            removed: !args.keep_temp,
        },
        resume: prior.map(|point| ResumeReport {
            resumed_from: (this_run_total > 0).then_some(effective_start),
            progress_file: args.progress_path().display().to_string(),
            prior_height: Some(point.height),
            prior_compared: point.compared,
            removed: progress_removed,
        }),
    };

    write_report(&args.output, &report)?;

    println!(
        "[result] verdict={} compared={} matches={} mismatches={} missing_local={} \
         missing_reference={} decode_errors={} sweep_complete={}",
        report.verdict,
        report.comparison.compared_heights,
        report.comparison.matches,
        report.comparison.mismatches,
        report.comparison.missing_local,
        report.comparison.missing_reference,
        report.comparison.decode_errors,
        report.comparison.sweep_complete,
    );
    if let Some(mismatch) = &report.comparison.first_mismatch {
        println!(
            "[result] first_mismatch height={} local={} reference={}",
            mismatch.height, mismatch.local, mismatch.reference
        );
    }
    if let Some(height) = report.comparison.first_missing_local_height {
        println!("[result] first_missing_local height={height}");
    }
    if let Some(height) = report.comparison.first_missing_reference_height {
        println!("[result] first_missing_reference height={height}");
    }
    println!(
        "[result] cursor_key={} local_root_index={:?} validated_root_index={:?}",
        report.local_cursor.key_hex,
        report.local_cursor.local_root_index,
        report.local_cursor.validated_root_index
    );
    println!(
        "[result] elapsed={:.2}s reference_scan={:.2}s comparison={:.2}s temp_index_bytes={}",
        elapsed, reference_scan_seconds, report.timing.comparison_seconds, index_bytes
    );
    if let Some(section) = &report.resume {
        println!(
            "[result] resume prior_height={:?} resumed_from={:?} prior_compared={} progress_removed={}",
            section.prior_height, section.resumed_from, section.prior_compared, section.removed
        );
    }
    println!("[result] wrote {}", args.output.display());

    Ok(report)
}

fn write_report(path: &Path, report: &Report) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let payload =
        serde_json::to_string_pretty(report).context("failed to serialize the sweep result")?;
    std::fs::write(path, format!("{payload}\n"))
        .with_context(|| format!("failed to write {}", path.display()))
}

fn write_error_report(args: &Args, exit_code: i32, message: &str) {
    if args.output.as_os_str().is_empty() {
        return;
    }
    let payload = serde_json::json!({
        "tool": TOOL,
        "version": env!("CARGO_PKG_VERSION"),
        "verdict": "error",
        "exit_code": exit_code,
        "db": {
            "path": args.db.display().to_string(),
            "open_mode": args.mode.as_str(),
            "open_api": args.mode.open_api(),
        },
        "reference": {
            "path": args.reference.display().to_string(),
        },
        "error": message,
    });
    if let Some(parent) = args.output.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string_pretty(&payload) {
        let _ = std::fs::write(&args.output, format!("{text}\n"));
    }
}

fn to_hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

fn run_cli(args: Args) -> i32 {
    // Refused arguments never reach a database handle, so they are reported as
    // usage errors rather than operational ones.
    if let Err(error) = args.validate() {
        eprintln!("{TOOL}: usage error: {error:#}");
        write_error_report(&args, EXIT_USAGE, &format!("usage error: {error:#}"));
        return EXIT_USAGE;
    }
    match run(&args) {
        Ok(report) => report.exit_code,
        Err(error) => {
            eprintln!("{TOOL}: error: {error:#}");
            write_error_report(&args, EXIT_OPERATIONAL_ERROR, &format!("{error:#}"));
            EXIT_OPERATIONAL_ERROR
        }
    }
}

fn main() {
    let args = Args::parse();
    std::process::exit(run_cli(args));
}
