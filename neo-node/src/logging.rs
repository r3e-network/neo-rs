//! Logging initialization for neo-node.
//!
//! The file sink keeps itself within bounds: when a log file reaches
//! `[logging] max_file_size` it is moved aside, and at most `max_files` files
//! are kept.

use crate::betterstack::BetterStackStatus;
use crate::config::{BetterStackSection, LoggingSection, TelemetrySection};
use anyhow::{Context, Result};
use chrono::Local;
#[cfg(feature = "admin")]
use std::sync::OnceLock;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tracing_appender::{non_blocking, non_blocking::WorkerGuard};
use tracing_subscriber::{EnvFilter, fmt};

/// Handles for logging resources that need to be kept alive.
pub(crate) struct LoggingHandles {
    pub guard: Option<WorkerGuard>,
    /// Better Stack forwarding health counters, surfaced through the admin
    /// console. `None` only when logging is inactive and forwarding disabled.
    pub betterstack: Option<Arc<BetterStackStatus>>,
}

/// Initializes the tracing/logging subsystem.
///
/// The main formatter (console and/or file) is installed as one layer; when
/// `[telemetry.betterstack]` is enabled a second JSON layer feeds the
/// forwarding writer. Both layers share the global `logging.level` filter,
/// intersected with the betterstack section's own `level` filter.
pub(crate) fn init_tracing(
    logging: &LoggingSection,
    telemetry: Option<&TelemetrySection>,
    daemon_mode: bool,
) -> Result<LoggingHandles> {
    use tracing_subscriber::fmt::writer::{BoxMakeWriter, MakeWriterExt};
    use tracing_subscriber::prelude::*;

    let betterstack_section = telemetry
        .and_then(|telemetry| telemetry.betterstack.clone())
        .unwrap_or_default();
    // Fail closed (missing token) before any subscriber is installed.
    let (betterstack_writer, betterstack_status) =
        crate::betterstack::start_forwarder(&betterstack_section)?;
    let betterstack_status = Some(betterstack_status);

    if !logging.active {
        if betterstack_section.enabled {
            // Logging off but forwarding on: install only the forwarding layer
            // so forwarded events still flow.
            let filter = betterstack_filter(&betterstack_section);
            let _ = tracing_subscriber::registry()
                .with(
                    fmt::layer()
                        .json()
                        .with_ansi(false)
                        .with_writer(betterstack_writer)
                        .with_filter(filter),
                )
                .try_init();
        }
        return Ok(LoggingHandles {
            guard: None,
            betterstack: betterstack_status,
        });
    }
    let level = logging.level.as_deref().unwrap_or("info");
    let filter_spec = format!("{level},neo={level}");
    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(filter_spec));

    let mut guard = None;

    let path_value = logging
        .file_path
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());

    let (file_requested, console_enabled) = log_sinks(logging, daemon_mode);
    let rotation = LogRotation::from_section(logging);
    let file_writer = if file_requested {
        let path = path_value.unwrap_or("Logs");
        let (writer, file_guard) = create_file_writer(path, rotation)?;
        guard = Some(file_guard);
        Some(writer)
    } else {
        None
    };

    let has_file = file_writer.is_some();

    let writer: BoxMakeWriter = match (file_writer, console_enabled) {
        (Some(file), true) => BoxMakeWriter::new(io::stderr.and(file)),
        (Some(file), false) => BoxMakeWriter::new(file),
        (None, true) => BoxMakeWriter::new(io::stderr),
        (None, false) => BoxMakeWriter::new(io::sink),
    };

    let normalized = logging
        .format
        .as_deref()
        .map_or_else(|| "text".to_string(), str::to_ascii_lowercase);

    let ansi = console_enabled && !has_file;
    let layer = main_layer(&normalized, writer, ansi);
    let subscriber = tracing_subscriber::registry().with(layer);

    if betterstack_section.enabled {
        let filter = betterstack_filter(&betterstack_section);
        let _ = subscriber
            .with(
                fmt::layer()
                    .json()
                    .with_ansi(false)
                    .with_writer(betterstack_writer)
                    .with_filter(filter),
            )
            .with(env_filter)
            .try_init();
    } else {
        let _ = subscriber.with(env_filter).try_init();
    }

    Ok(LoggingHandles {
        guard,
        betterstack: betterstack_status,
    })
}

/// Which log sinks `init_tracing` opens: `(file, console)`.
///
/// A daemon has no console, so a profile that only asked for console output
/// would otherwise run silently: the console log is redirected to the file
/// instead of being discarded.
fn log_sinks(logging: &LoggingSection, daemon_mode: bool) -> (bool, bool) {
    let console = logging.console_output && !daemon_mode;
    (
        logging.file_enabled || (daemon_mode && logging.console_output),
        console,
    )
}

/// Builds the main formatter layer, boxed so the json/pretty/text variants
/// share one subscriber assembly.
fn main_layer(
    normalized: &str,
    writer: tracing_subscriber::fmt::writer::BoxMakeWriter,
    ansi: bool,
) -> Box<dyn tracing_subscriber::Layer<tracing_subscriber::Registry> + Send + Sync> {
    use tracing_subscriber::Layer as _;
    let base = fmt::layer().with_writer(writer).with_ansi(ansi);
    match normalized {
        "json" => base.json().boxed(),
        "pretty" => base.pretty().boxed(),
        _ => base.boxed(),
    }
}

/// Per-layer filter for the Better Stack forwarding layer.
fn betterstack_filter(section: &BetterStackSection) -> EnvFilter {
    let level = section.level.trim();
    let level = if level.is_empty() { "info" } else { level };
    EnvFilter::new(format!("{level},neo={level}"))
}

// How the file sink is kept within bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LogRotation {
    /// Bytes a log file may reach before it is moved aside. `None`: no limit.
    pub max_bytes: Option<u64>,
    /// Log files kept besides the current one. `0`: any number.
    pub keep_files: u32,
}

impl LogRotation {
    /// Size of one log file when `[logging] max_file_size` is unset.
    pub(crate) const DEFAULT_MAX_BYTES: u64 = 50 * 1024 * 1024;
    /// Files kept when `[logging] max_files` is unset.
    pub(crate) const DEFAULT_KEEP_FILES: u32 = 5;

    /// Reads `max_file_size` and `max_files` of `[logging]`. A size of `0`
    /// switches the size limit off. A value that is not a size falls back on
    /// the default; the startup checks report it.
    #[must_use]
    pub(crate) fn from_section(logging: &LoggingSection) -> Self {
        Self {
            max_bytes: match logging.max_file_size.as_deref().map(str::trim) {
                None | Some("") => Some(Self::DEFAULT_MAX_BYTES),
                Some(value) => match parse_log_size(value) {
                    // 0 switches the limit off.
                    Some(0) => None,
                    size => size.or(Some(Self::DEFAULT_MAX_BYTES)),
                },
            },
            keep_files: logging.max_files.unwrap_or(Self::DEFAULT_KEEP_FILES),
        }
    }
}

/// Parses a size as a profile states it: a number and an optional unit, `B`
/// (the default), `KB`, `MB`, `GB` or `TB`, in any letter case, with or without
/// a space. A size below one byte is one byte. Returns `None` when `value` is
/// not a size.
#[must_use]
pub(crate) fn parse_log_size(value: &str) -> Option<u64> {
    let text = value.trim();
    let digits_end = text
        .find(|ch: char| !ch.is_ascii_digit() && ch != '.')
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(digits_end);
    let number: f64 = number.parse().ok()?;
    let multiplier: u64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" => 1 << 10,
        "m" | "mb" => 1 << 20,
        "g" | "gb" => 1 << 30,
        "t" | "tb" => 1 << 40,
        _ => return None,
    };
    let bytes = (number * multiplier as f64).ceil();
    (bytes.is_finite() && bytes < u64::MAX as f64).then_some(bytes as u64)
}

fn create_file_writer(
    path: &str,
    rotation: LogRotation,
) -> Result<(non_blocking::NonBlocking, WorkerGuard)> {
    let file_path = log_file_path(path);

    if let Some(parent) = file_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create log directory {}", parent.display()))?;
    }

    let file = RotatingLogFile::open(&file_path, rotation)
        .with_context(|| format!("failed to open log file {}", file_path.display()))?;
    #[cfg(feature = "admin")]
    let _ = LOG_FILE.set(file_path);
    Ok(non_blocking(file))
}

/// The file the node's log goes to, set once the file sink is open. Read by
/// the admin console's log viewer.
#[cfg(feature = "admin")]
static LOG_FILE: OnceLock<PathBuf> = OnceLock::new();

/// Path of the log the node writes, `None` while no file sink is open. The
/// path is fixed when the sink opens, so it is the same for as long as the
/// node runs, whatever the date.
#[cfg(feature = "admin")]
#[must_use]
pub(crate) fn log_file() -> Option<&'static Path> {
    LOG_FILE.get().map(PathBuf::as_path)
}

/// The log file `configured` names: a directory holds the dated default name.
fn log_file_path(configured: &str) -> PathBuf {
    let provided = Path::new(configured);
    if provided.is_file() || provided.extension().is_some() {
        provided.to_path_buf()
    } else {
        provided.join(default_log_name())
    }
}

/// The log file, kept within the bounds of [`LogRotation`].
///
/// When the file reaches `max_bytes` it is moved aside as `<name>.1`, the one
/// there to `.2` and so on, and the files beyond `keep_files` are deleted. The
/// newest log is always at the configured path.
///
/// A rotation that fails (a reader holds the file on Windows, a full disk)
/// loses no line: the log goes on being written to the current file, and the
/// rotation is tried again a minute later.
#[derive(Debug)]
struct RotatingLogFile {
    path: PathBuf,
    rotation: LogRotation,
    /// `None` between a failed rotation and the next write.
    file: Option<File>,
    /// Bytes in the file, including what earlier runs left in it.
    written: u64,
    /// When a failed rotation is tried again.
    retry_at: Option<Instant>,
}

/// How long a failed rotation waits before it is tried again.
const ROTATION_RETRY_DELAY: Duration = Duration::from_secs(60);

impl RotatingLogFile {
    fn open(path: &Path, rotation: LogRotation) -> io::Result<Self> {
        let (file, written) = append_to(path)?;
        Ok(Self {
            path: path.to_path_buf(),
            rotation,
            file: Some(file),
            written,
            retry_at: None,
        })
    }

    /// Whether the next `incoming` bytes belong in a new file. An empty file
    /// takes what comes, whatever its size.
    fn is_due(&self, incoming: usize) -> bool {
        self.written > 0
            && self
                .rotation
                .max_bytes
                .is_some_and(|max| self.written.saturating_add(incoming as u64) > max)
            && self.retry_at.is_none_or(|at| Instant::now() >= at)
    }

    fn rotate(&mut self) -> io::Result<()> {
        // Closed before it is renamed.
        self.file.take();
        move_aside(&self.path, self.rotation.keep_files)?;
        let (file, _) = append_to(&self.path)?;
        self.file = Some(file);
        self.written = 0;
        self.retry_at = None;
        Ok(())
    }
}

impl Write for RotatingLogFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.is_due(buf.len())
            && let Err(error) = self.rotate()
        {
            self.retry_at = Some(Instant::now() + ROTATION_RETRY_DELAY);
            // Not a log line: that would come back through this writer.
            eprintln!(
                "log file {} not rotated: {error}; tried again in a minute",
                self.path.display()
            );
        }
        // A failed rotation, or one that failed to open the new file.
        if self.file.is_none() {
            let (file, written) = append_to(&self.path)?;
            self.file = Some(file);
            self.written = written;
        }
        let written = self.file.as_mut().expect("log file is open").write(buf)?;
        self.written += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.as_mut().map_or(Ok(()), File::flush)
    }
}

/// Opens `path` for appending and returns the bytes it already holds.
fn append_to(path: &Path) -> io::Result<(File, u64)> {
    let file = OpenOptions::new().create(true).append(true).open(path)?;
    let written = file.metadata()?.len();
    Ok((file, written))
}

/// Moves `path` to `<path>.1`, the file there to `<path>.2`, and so on.
///
/// `keep_files` is how many files besides `path` are kept: the move to
/// `<path>.<keep_files>` replaces the file of that name, which drops the
/// oldest log. `0` keeps any number, `1` keeps none: the log is deleted.
fn move_aside(path: &Path, keep_files: u32) -> io::Result<()> {
    let numbered = |index: u32| {
        let mut name = path.as_os_str().to_os_string();
        name.push(format!(".{index}"));
        PathBuf::from(name)
    };
    match keep_files {
        0 => {
            const MAX_UNLIMITED_ROTATIONS: u32 = 100_000;
            let mut index: u32 = 1;
            while index < MAX_UNLIMITED_ROTATIONS && numbered(index).exists() {
                let Some(next) = index.checked_add(1) else {
                    break;
                };
                index = next;
            }
            fs::rename(path, numbered(index))
        }
        1 => fs::remove_file(path),
        _ => {
            // Descending, so no file is moved onto one not moved yet.
            for index in (1..keep_files).rev() {
                if numbered(index).exists() {
                    fs::rename(numbered(index), numbered(index + 1))?;
                }
            }
            fs::rename(path, numbered(1))
        }
    }
}

fn default_log_name() -> String {
    format!("neo-node-{}.log", Local::now().format("%Y-%m-%d"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn logging(console_output: bool, file_enabled: bool) -> LoggingSection {
        LoggingSection {
            console_output,
            file_enabled,
            ..LoggingSection::default()
        }
    }

    #[test]
    fn log_sinks_follow_the_profile_in_the_foreground() {
        assert_eq!(log_sinks(&logging(true, false), false), (false, true));
        assert_eq!(log_sinks(&logging(true, true), false), (true, true));
        assert_eq!(log_sinks(&logging(false, true), false), (true, false));
    }

    #[test]
    fn daemon_mode_redirects_the_console_log_to_a_file() {
        // A daemon has no console; without the redirect this was (false, false),
        // a node that discards every log line.
        assert_eq!(log_sinks(&logging(true, false), true), (true, false));
        assert_eq!(log_sinks(&logging(false, true), true), (true, false));
        // A profile that asked for no log at all keeps that choice.
        assert_eq!(log_sinks(&logging(false, false), true), (false, false));
    }

    fn sized(max_file_size: Option<&str>, max_files: Option<u32>) -> LogRotation {
        LogRotation::from_section(&LoggingSection {
            max_file_size: max_file_size.map(str::to_string),
            max_files,
            ..LoggingSection::default()
        })
    }

    fn rotation(max_bytes: Option<u64>, keep_files: u32) -> LogRotation {
        LogRotation {
            max_bytes,
            keep_files,
        }
    }

    #[test]
    fn log_sizes_are_read_as_profiles_state_them() {
        assert_eq!(parse_log_size("100MB"), Some(100 << 20));
        assert_eq!(parse_log_size(" 50 mb "), Some(50 << 20));
        assert_eq!(parse_log_size("512KB"), Some(512 << 10));
        assert_eq!(parse_log_size("2GB"), Some(2 << 30));
        assert_eq!(parse_log_size("1.5MB"), Some(1_572_864));
        assert_eq!(parse_log_size("1048576"), Some(1 << 20));
        assert_eq!(parse_log_size("0"), Some(0));
        assert_eq!(parse_log_size("0MB"), Some(0));
        assert_eq!(parse_log_size("0.4"), Some(1));
        for value in ["", "abc", "-5MB", "MB", "100MB/s", "99999999999999999999TB"] {
            assert_eq!(parse_log_size(value), None, "{value:?}");
        }
    }

    #[test]
    fn rotation_follows_the_logging_section() {
        let default = rotation(Some(LogRotation::DEFAULT_MAX_BYTES), 5);
        assert_eq!(sized(None, None), default);
        assert_eq!(sized(Some("  "), None), default);
        // A value that is not a size falls back on the default.
        assert_eq!(sized(Some("soon"), None), default);
        assert_eq!(sized(Some("0"), None), rotation(None, 5));
        assert_eq!(sized(Some("10MB"), Some(0)), rotation(Some(10 << 20), 0));
    }

    fn line(index: usize) -> Vec<u8> {
        format!("line {index:02}\n").into_bytes()
    }

    fn contents(path: &Path) -> String {
        fs::read_to_string(path).unwrap_or_default()
    }

    /// An empty directory for logs under `root`.
    fn fresh_logs(root: &Path) -> PathBuf {
        let logs = root.join("logs");
        let _ = fs::remove_dir_all(&logs);
        fs::create_dir(&logs).expect("log directory");
        logs
    }

    /// The `index`-th log moved aside from `path`.
    fn numbered(path: &Path, index: u32) -> PathBuf {
        let mut name = path.as_os_str().to_os_string();
        name.push(format!(".{index}"));
        PathBuf::from(name)
    }

    /// Writes lines 0..`count` to a log of a 20-byte limit with a 3-file
    /// retention: every file takes two lines.
    fn write_lines(log: &mut RotatingLogFile, count: usize) {
        for index in 0..count {
            log.write_all(&line(index)).expect("line is written");
        }
    }

    #[test]
    fn a_full_log_file_is_moved_aside() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("node.log");
        let mut log = RotatingLogFile::open(&path, rotation(Some(20), 3)).expect("log opens");
        write_lines(&mut log, 10);

        // The newest log stays at the configured path; at most three are kept.
        assert_eq!(contents(&path), "line 08\nline 09\n");
        assert_eq!(contents(&numbered(&path, 1)), "line 06\nline 07\n");
        assert_eq!(contents(&numbered(&path, 3)), "line 02\nline 03\n");
        assert!(!numbered(&path, 4).exists());
    }

    #[test]
    fn retention_follows_max_files() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("node.log");

        // Any number of files.
        let mut log = RotatingLogFile::open(&path, rotation(Some(20), 0)).expect("log opens");
        write_lines(&mut log, 12);
        assert_eq!(contents(&path), "line 10\nline 11\n");
        // Numbered on, so that nothing kept is overwritten.
        assert_eq!(contents(&numbered(&path, 1)), "line 00\nline 01\n");
        assert_eq!(contents(&numbered(&path, 5)), "line 08\nline 09\n");
        assert!(!numbered(&path, 6).exists());

        // One file: the log is deleted, not kept.
        drop(log);
        let path = fresh_logs(dir.path()).join("node.log");
        let mut log = RotatingLogFile::open(&path, rotation(Some(20), 1)).expect("log opens");
        write_lines(&mut log, 3);
        assert_eq!(contents(&path), "line 02\n");
        assert!(!numbered(&path, 1).exists());

        // No size limit: nothing is ever moved aside.
        drop(log);
        let path = fresh_logs(dir.path()).join("node.log");
        let mut log = RotatingLogFile::open(&path, rotation(None, 3)).expect("log opens");
        write_lines(&mut log, 10);
        assert_eq!(contents(&path).lines().count(), 10);
        assert!(!numbered(&path, 1).exists());
    }

    #[test]
    fn what_earlier_runs_left_behind_counts() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("node.log");

        // A file the limit was passed under is rotated at the first line.
        fs::write(&path, "line 00\nline 01\n").expect("old log");
        let mut log = RotatingLogFile::open(&path, rotation(Some(20), 3)).expect("log opens");
        log.write_all(&line(2)).expect("line is written");
        assert_eq!(contents(&path), "line 02\n");
        assert_eq!(contents(&numbered(&path, 1)), "line 00\nline 01\n");

        // A line longer than the limit alone is not split, and in an empty
        // file it does not start another one.
        let path = fresh_logs(dir.path()).join("node.log");
        let mut log = RotatingLogFile::open(&path, rotation(Some(20), 3)).expect("log opens");
        let long = vec![b'x'; 30];
        log.write_all(&long).expect("long line is written");
        assert_eq!(contents(&path), "x".repeat(30));
        assert!(!numbered(&path, 1).exists());

        // In a file that already holds a line it goes whole into the next one.
        log.write_all(&line(0)).expect("line is written");
        assert_eq!(contents(&path), "line 00\n");
        assert_eq!(contents(&numbered(&path, 1)), "x".repeat(30));
    }

    /// Holds `path` the way a reader that is not the node does on Windows, so
    /// that the file cannot be renamed or deleted while it is open.
    #[cfg(windows)]
    fn hold_file(path: &Path) -> File {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_SHARE_READ | FILE_SHARE_WRITE, without FILE_SHARE_DELETE.
        OpenOptions::new()
            .read(true)
            .share_mode(0x1 | 0x2)
            .open(path)
            .expect("the reader opens the log")
    }

    /// Makes `dir` read-only, so that no file in it can be renamed or deleted.
    #[cfg(unix)]
    fn set_writable(dir: &Path, writable: bool) {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(dir)
            .expect("directory permissions")
            .permissions();
        permissions.set_mode(if writable { 0o755 } else { 0o555 });
        fs::set_permissions(dir, permissions).expect("directory permissions set");
    }

    #[test]
    fn a_failed_rotation_loses_no_line_and_is_tried_again() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("node.log");
        let mut log = RotatingLogFile::open(&path, rotation(Some(20), 3)).expect("log opens");
        write_lines(&mut log, 2);

        #[cfg(windows)]
        let reader = hold_file(&path);
        #[cfg(unix)]
        set_writable(dir.path(), false);

        // The full file cannot be moved aside: the line still lands in it.
        log.write_all(&line(2)).expect("line is written");
        assert_eq!(contents(&path), "line 00\nline 01\nline 02\n");
        assert!(log.retry_at.is_some(), "the rotation is pending");
        // Until the retry is due the lines go on to the same file.
        log.write_all(&line(3)).expect("line is written");
        assert_eq!(contents(&path).lines().count(), 4);

        #[cfg(windows)]
        drop(reader);
        #[cfg(unix)]
        set_writable(dir.path(), true);
        log.retry_at = Some(Instant::now() - Duration::from_secs(1));
        log.write_all(&line(4)).expect("line is written");
        assert_eq!(contents(&path), "line 04\n");
        assert_eq!(
            contents(&numbered(&path, 1)),
            "line 00\nline 01\nline 02\nline 03\n"
        );
        assert!(log.retry_at.is_none(), "the rotation succeeded");
    }

    #[test]
    fn the_log_path_names_a_file_or_the_dated_file_of_a_directory() {
        let dir = tempfile::tempdir().expect("temp dir");
        // A path with an extension is a file, made or not.
        let named = dir.path().join("logs").join("node.log");
        assert_eq!(log_file_path(&named.to_string_lossy()), named);
        // A directory, made or not, holds the dated default name.
        let logs = dir.path().join("logs");
        let dated = log_file_path(&logs.to_string_lossy());
        assert_eq!(dated.parent(), Some(logs.as_path()));
        assert!(
            dated
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("neo-node-"))
        );
        // A file without an extension is a file once it exists.
        fs::create_dir(&logs).expect("logs");
        let plain = logs.join("plain");
        fs::write(&plain, "").expect("plain log");
        assert_eq!(log_file_path(&plain.to_string_lossy()), plain);
    }

    /// The sink as the node opens it: behind the non-blocking writer, in a
    /// directory rather than a file path. Each queued line is one write.
    #[test]
    fn the_file_sink_keeps_the_directory_within_bounds() {
        let dir = tempfile::tempdir().expect("temp dir");
        let logs = fresh_logs(dir.path());
        let (mut writer, guard) =
            create_file_writer(&logs.to_string_lossy(), rotation(Some(200), 2)).expect("sink");
        for _ in 0..100 {
            writer.write_all(b"line 0000\n").expect("line is queued");
        }
        // Flushes what is queued and stops the writer thread.
        drop(guard);

        // The current file and two moved aside, twenty lines each: the forty
        // lines written first are gone, none of the others.
        let names: Vec<String> = fs::read_dir(&logs)
            .expect("log directory")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .to_string()
            })
            .collect();
        assert_eq!(names.len(), 3, "{names:?}");
        for name in &names {
            let log = contents(&logs.join(name));
            assert_eq!(log.len(), 200, "{name}");
            assert!(log.starts_with("line 0000\n"), "{name}");
        }
    }
}
