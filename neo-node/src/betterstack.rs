//! Better Stack log forwarding.
//!
//! When `[telemetry.betterstack] enabled = true`, a second `fmt` layer (JSON,
//! no ANSI) feeds newline-delimited log events through a bounded channel into
//! a background forwarding task. The task batches lines and POSTs them to the
//! Better Stack ingestion endpoint with the source token from the environment
//! variable named by `source_token_env` — the token never lands in the
//! profile file.
//!
//! Failure handling is deliberately lossy-but-accounted: full channels drop
//! lines (counted as `dropped_lines`), and a batch that fails all send
//! attempts is dropped the same way. The shared [`BetterStackStatus`]
//! counters surface this in the admin console so operators can see when
//! forwarding is unhealthy.

use std::{
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Result, bail};
use neo_primitives::time_provider::unix_millis;
use serde::Serialize;
use tokio::sync::mpsc;
use tracing::{info, warn};
use zeroize::Zeroizing;

use crate::config::BetterStackSection;

/// Send attempts for one failing batch before it is dropped (counted).
const SEND_ATTEMPTS: u32 = 5;
/// Retry backoff bounds for a failing batch.
const RETRY_BACKOFF_MIN: Duration = Duration::from_secs(1);
const RETRY_BACKOFF_MAX: Duration = Duration::from_secs(30);
/// Lower bound for the batch flush interval so a misconfiguration cannot
/// degenerate into one HTTP request per line.
const MIN_FLUSH_INTERVAL: Duration = Duration::from_millis(100);

/// Shared forwarder health counters surfaced through the admin console.
///
/// Without the `admin` feature nothing reads the counters; the status
/// surface exists for the console and its tests only.
#[cfg_attr(not(feature = "admin"), allow(dead_code))]
#[derive(Debug)]
pub(crate) struct BetterStackStatus {
    enabled: bool,
    sent_lines: AtomicU64,
    dropped_lines: AtomicU64,
    send_errors: AtomicU64,
    batches: AtomicU64,
    last_success_unix_ms: AtomicU64,
    last_error: Mutex<Option<String>>,
}

impl BetterStackStatus {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            sent_lines: AtomicU64::new(0),
            dropped_lines: AtomicU64::new(0),
            send_errors: AtomicU64::new(0),
            batches: AtomicU64::new(0),
            last_success_unix_ms: AtomicU64::new(0),
            last_error: Mutex::new(None),
        }
    }

    /// Console-ready snapshot of the forwarding health.
    #[cfg_attr(not(feature = "admin"), allow(dead_code))]
    pub(crate) fn report(&self) -> BetterStackStatusReport {
        BetterStackStatusReport {
            enabled: self.enabled,
            sent_lines: self.sent_lines.load(Ordering::Relaxed),
            dropped_lines: self.dropped_lines.load(Ordering::Relaxed),
            send_errors: self.send_errors.load(Ordering::Relaxed),
            batches: self.batches.load(Ordering::Relaxed),
            last_success_unix_ms: self.last_success_unix_ms.load(Ordering::Relaxed),
            last_error: self.last_error.lock().ok().and_then(|slot| slot.clone()),
        }
    }

    fn note_success(&self, line_count: u64) {
        self.batches.fetch_add(1, Ordering::Relaxed);
        self.sent_lines.fetch_add(line_count, Ordering::Relaxed);
        self.last_success_unix_ms
            .store(unix_millis(), Ordering::Relaxed);
    }

    fn note_error(&self, message: String) {
        self.send_errors.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut slot) = self.last_error.lock() {
            // Keep only the most recent error; the count carries the rest.
            *slot = Some(message);
        }
    }

    fn note_dropped(&self, line_count: u64) {
        self.dropped_lines.fetch_add(line_count, Ordering::Relaxed);
    }
}

/// Serializable forwarding health snapshot for the admin console.
#[cfg_attr(not(feature = "admin"), allow(dead_code))]
#[derive(Debug, Clone, Serialize)]
pub(crate) struct BetterStackStatusReport {
    pub enabled: bool,
    pub sent_lines: u64,
    pub dropped_lines: u64,
    pub send_errors: u64,
    pub batches: u64,
    pub last_success_unix_ms: u64,
    pub last_error: Option<String>,
}

/// Cloneable handle the tracing layer writes completed lines through.
#[derive(Clone, Debug)]
pub(crate) struct BetterStackWriter {
    forward: Option<Arc<ForwardInner>>,
}

#[derive(Debug)]
struct ForwardInner {
    tx: mpsc::Sender<String>,
    status: Arc<BetterStackStatus>,
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for BetterStackWriter {
    type Writer = ForwardingLineWriter;

    fn make_writer(&'a self) -> Self::Writer {
        ForwardingLineWriter {
            forward: self.forward.clone(),
            buf: String::new(),
        }
    }
}

/// Per-event writer: splits the formatted event stream into complete lines
/// and enqueues each one. A full queue drops the line and counts it.
pub(crate) struct ForwardingLineWriter {
    forward: Option<Arc<ForwardInner>>,
    buf: String,
}

impl io::Write for ForwardingLineWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let Some(forward) = self.forward.as_ref() else {
            // Forwarding disabled: swallow the bytes so the layer is inert.
            return Ok(buf.len());
        };
        const MAX_LINE_BUFFER_BYTES: usize = 1024 * 1024;
        self.buf.push_str(&String::from_utf8_lossy(buf));
        while let Some(pos) = self.buf.find('\n') {
            let line: String = self.buf.drain(..=pos).collect();
            let line = line.trim_end();
            if !line.is_empty() {
                enqueue_line(forward, line);
            }
        }
        if self.buf.len() > MAX_LINE_BUFFER_BYTES {
            let overflow = std::mem::take(&mut self.buf);
            enqueue_line(forward, overflow.trim_end());
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(forward) = self.forward.as_ref()
            && !self.buf.trim().is_empty()
        {
            let line = std::mem::take(&mut self.buf);
            enqueue_line(forward, line.trim_end());
        }
        Ok(())
    }
}

fn enqueue_line(forward: &ForwardInner, line: &str) {
    match forward.tx.try_send(line.to_string()) {
        Ok(()) => {}
        // Full or closed: drop the line, never block or panic the logger.
        Err(_) => forward.status.note_dropped(1),
    }
}

/// Starts the forwarder for the configured section.
///
/// Returns the writer to chain into a tracing `fmt` layer plus the shared
/// status counters (both present, inert, when the section is disabled).
/// Fails closed when forwarding is enabled but the token environment
/// variable is missing or blank.
///
/// Must be called from inside the Tokio runtime (the forwarding task is
/// spawned here).
pub(crate) fn start_forwarder(
    section: &BetterStackSection,
) -> Result<(BetterStackWriter, Arc<BetterStackStatus>)> {
    if !section.enabled {
        let status = Arc::new(BetterStackStatus::new(false));
        return Ok((BetterStackWriter { forward: None }, status));
    }

    let token = read_source_token(&section.source_token_env)?;
    let (tx, rx) = mpsc::channel::<String>(section.max_queue.clamp(1, 1_000_000));
    let status = Arc::new(BetterStackStatus::new(true));
    tokio::spawn(forward_loop(rx, section.clone(), token, status.clone()));
    info!(
        target: "neo::betterstack",
        endpoint = %section.endpoint,
        token_env = %section.source_token_env,
        "Better Stack log forwarding enabled"
    );
    Ok((
        BetterStackWriter {
            forward: Some(Arc::new(ForwardInner {
                tx,
                status: status.clone(),
            })),
        },
        status,
    ))
}

/// Reads (and trims) the ingestion token from the named env var.
fn read_source_token(env_name: &str) -> Result<Zeroizing<String>> {
    let raw = std::env::var(env_name).unwrap_or_default();
    let token = Zeroizing::new(raw.trim().to_string());
    if token.is_empty() {
        bail!(
            "telemetry.betterstack.enabled requires a non-empty source token in \
             the '{env_name}' environment variable (no secret is read from TOML)"
        );
    }
    Ok(token)
}

/// Batches received lines and POSTs them to the ingestion endpoint.
async fn forward_loop(
    mut rx: mpsc::Receiver<String>,
    section: BetterStackSection,
    token: Zeroizing<String>,
    status: Arc<BetterStackStatus>,
) {
    let flush_interval = Duration::from_millis(section.flush_interval_ms).max(MIN_FLUSH_INTERVAL);
    let batch_size = section.batch_size.clamp(1, 10_000);
    let client = match reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            status.note_error(format!("failed to build HTTP client: {error}"));
            return;
        }
    };

    let mut batch: Vec<String> = Vec::with_capacity(batch_size);
    loop {
        match rx.recv().await {
            Some(line) => batch.push(line),
            // All writer handles dropped (subscriber replaced/shutdown).
            None => break,
        }
        // Coalesce subsequent lines until the batch is full or the flush
        // interval expires.
        let deadline = tokio::time::Instant::now() + flush_interval;
        let closed = loop {
            if batch.len() >= batch_size {
                break false;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(line)) => batch.push(line),
                Ok(None) => break true,
                Err(_) => break false, // flush interval elapsed
            }
        };
        send_batch(&client, &section, &token, &status, &mut batch).await;
        if closed {
            break;
        }
    }
    if !batch.is_empty() {
        send_batch(&client, &section, &token, &status, &mut batch).await;
    }
}

/// Sends one batch with bounded retries; drops (and counts) the batch when
/// every attempt fails.
async fn send_batch(
    client: &reqwest::Client,
    section: &BetterStackSection,
    token: &Zeroizing<String>,
    status: &Arc<BetterStackStatus>,
    batch: &mut Vec<String>,
) {
    let line_count = batch.len() as u64;
    let body = batch.join("\n");
    let mut backoff = RETRY_BACKOFF_MIN;
    for attempt in 1..=SEND_ATTEMPTS {
        let request = client
            .post(&section.endpoint)
            .header("Authorization", format!("Bearer {}", token.as_str()))
            // Newline-delimited JSON lines: Better Stack parses each line as
            // one log event.
            .header(reqwest::header::CONTENT_TYPE, "text/plain")
            .body(body.clone());
        match request.send().await {
            Ok(response) if response.status().is_success() => {
                status.note_success(line_count);
                batch.clear();
                return;
            }
            Ok(response) => {
                status.note_error(format!("HTTP {}", response.status()));
            }
            Err(error) => {
                status.note_error(format!("send failed: {error}"));
            }
        }
        warn!(
            target: "neo::betterstack",
            attempt,
            total = SEND_ATTEMPTS,
            "Better Stack log batch send failed; retrying"
        );
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(RETRY_BACKOFF_MAX);
    }
    status.note_dropped(line_count);
    warn!(
        target: "neo::betterstack",
        lines = line_count,
        "Better Stack log batch dropped after all send attempts failed"
    );
    batch.clear();
}

#[cfg(test)]
mod tests;
