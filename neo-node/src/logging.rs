//! Logging initialization for neo-node.

use crate::betterstack::BetterStackStatus;
use crate::config::{BetterStackSection, LoggingSection, TelemetrySection};
use anyhow::{Context, Result};
use chrono::Local;
use std::{
    fs::{self, OpenOptions},
    io,
    path::Path,
    sync::Arc,
};
use tracing_appender::{non_blocking, non_blocking::WorkerGuard};
use tracing_subscriber::{EnvFilter, fmt};

/// Handles for logging resources that need to be kept alive.
pub struct LoggingHandles {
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
pub fn init_tracing(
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
    let file_writer = if file_requested {
        let path = path_value.unwrap_or("Logs");
        let (writer, file_guard) = create_file_writer(path)?;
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

fn create_file_writer(path: &str) -> Result<(non_blocking::NonBlocking, WorkerGuard)> {
    let provided = Path::new(path);
    let file_path = if provided.is_file() || provided.extension().is_some() {
        provided.to_path_buf()
    } else {
        fs::create_dir_all(provided)
            .with_context(|| format!("failed to create log directory {}", provided.display()))?;
        provided.join(default_log_name())
    };

    if let Some(parent) = file_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create log directory {}", parent.display()))?;
    }

    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file_path)
        .with_context(|| format!("failed to open log file {}", file_path.display()))?;
    Ok(non_blocking(file))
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
}
