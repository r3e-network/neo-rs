//! Per-second cost report of the block pipeline.
//!
//! Initial block sync is bounded by the one thread that verifies and persists
//! blocks. These counters say where its time goes while blocks arrive in bulk:
//! the whole message handler, header verification, the store commit and the
//! post-commit work.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

fn millis_since_start() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

#[derive(Default)]
pub(super) struct PipelinePerf {
    handler_ns: AtomicU64,
    headers_ns: AtomicU64,
    persist_ns: AtomicU64,
    completed_ns: AtomicU64,
    blocks: AtomicU64,
    /// Process millisecond of the last report; zero until the first one.
    reported_at_ms: AtomicU64,
}

impl PipelinePerf {
    fn add(counter: &AtomicU64, elapsed: Duration) {
        counter.fetch_add(elapsed.as_nanos() as u64, Ordering::Relaxed);
    }

    fn millis(counter: &AtomicU64) -> u64 {
        counter.swap(0, Ordering::Relaxed) / 1_000_000
    }

    /// Time spent in the actor for one message.
    pub(super) fn handled(&self, elapsed: Duration) {
        Self::add(&self.handler_ns, elapsed);
    }

    /// Time the actor thread spent on a batch of headers.
    pub(super) fn headers(&self, elapsed: Duration) {
        Self::add(&self.headers_ns, elapsed);
    }

    /// Time spent committing one block to the store.
    pub(super) fn persisted(&self, elapsed: Duration) {
        Self::add(&self.persist_ns, elapsed);
        self.blocks.fetch_add(1, Ordering::Relaxed);
    }

    /// Time spent on the work that follows a commit.
    pub(super) fn completed(&self, elapsed: Duration) {
        Self::add(&self.completed_ns, elapsed);
    }

    /// Reports and resets the counters at most once per second.
    pub(super) fn report_due(&self, index: u32) {
        let now = millis_since_start();
        let last = self.reported_at_ms.load(Ordering::Relaxed);
        if now.saturating_sub(last) < 1_000
            || self
                .reported_at_ms
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_err()
        {
            return;
        }
        let blocks = self.blocks.swap(0, Ordering::Relaxed);
        let handler_ms = Self::millis(&self.handler_ns);
        let headers_ms = Self::millis(&self.headers_ns);
        // Seconds without a commit still carry header work, which is what the
        // actor thread does while the header chain is being fetched.
        if blocks == 0 && headers_ms == 0 {
            return;
        }
        tracing::info!(
            target: "neo",
            index,
            blocks,
            handler_ms,
            headers_ms,
            persist_ms = Self::millis(&self.persist_ns),
            completed_ms = Self::millis(&self.completed_ns),
            "block pipeline"
        );
    }
}
