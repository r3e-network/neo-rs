//! Write batch buffer for optimized batch operations.
//!
//! This module provides a write batch buffer that accumulates write operations
//! and flushes them periodically based on size or time thresholds.

#[cfg(feature = "rocksdb")]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

#[cfg(feature = "rocksdb")]
use std::sync::Arc;
#[cfg(feature = "rocksdb")]
use std::time::{Duration, Instant};

#[cfg(feature = "rocksdb")]
use parking_lot::Mutex;
#[cfg(feature = "rocksdb")]
use tracing::{debug, error, trace};

#[cfg(feature = "rocksdb")]
use crate::error::{StorageError, StorageResult};

#[cfg(feature = "rocksdb")]
use rocksdb::{DB, WriteBatch, WriteOptions};

/// Statistics for write batch operations.
#[derive(Debug, Default)]
pub struct WriteBatchStats {
    /// Total number of batches flushed
    pub batches_flushed: AtomicU64,
    /// Total number of operations written
    pub operations_written: AtomicU64,
    /// Total bytes written
    pub bytes_written: AtomicU64,
    /// Total flush duration in milliseconds
    pub total_flush_duration_ms: AtomicU64,
    /// Number of flush timeouts
    pub flush_timeouts: AtomicU64,
    /// Current pending operations
    pub pending_operations: AtomicUsize,
    /// Current pending payload bytes
    pub pending_bytes: AtomicUsize,
}

impl WriteBatchStats {
    /// Creates new statistics.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a flush operation.
    pub fn record_flush(&self, operations: usize, bytes: usize, duration_ms: u64) {
        self.batches_flushed.fetch_add(1, Ordering::Relaxed);
        self.operations_written
            .fetch_add(operations as u64, Ordering::Relaxed);
        self.bytes_written
            .fetch_add(bytes as u64, Ordering::Relaxed);
        self.total_flush_duration_ms
            .fetch_add(duration_ms, Ordering::Relaxed);
    }

    /// Records a flush timeout.
    pub fn record_timeout(&self) {
        self.flush_timeouts.fetch_add(1, Ordering::Relaxed);
    }

    /// Updates pending operations count.
    pub fn set_pending(&self, count: usize) {
        self.pending_operations.store(count, Ordering::Relaxed);
    }

    /// Updates pending bytes count.
    ///
    /// Mirrors [`Self::set_pending`] so the two backlog gauges always describe
    /// the same staged queue.
    pub fn set_pending_bytes(&self, bytes: usize) {
        self.pending_bytes.store(bytes, Ordering::Relaxed);
    }

    /// Gets a snapshot of statistics.
    pub fn snapshot(&self) -> WriteBatchStatsSnapshot {
        WriteBatchStatsSnapshot {
            batches_flushed: self.batches_flushed.load(Ordering::Relaxed),
            operations_written: self.operations_written.load(Ordering::Relaxed),
            bytes_written: self.bytes_written.load(Ordering::Relaxed),
            total_flush_duration_ms: self.total_flush_duration_ms.load(Ordering::Relaxed),
            flush_timeouts: self.flush_timeouts.load(Ordering::Relaxed),
            pending_operations: self.pending_operations.load(Ordering::Relaxed),
            pending_bytes: self.pending_bytes.load(Ordering::Relaxed),
        }
    }
}

/// Snapshot of write batch statistics.
///
/// `Default` is the zero snapshot a caller uses when no write buffer is running.
#[derive(Debug, Clone, Copy, Default)]
pub struct WriteBatchStatsSnapshot {
    /// Total number of batches flushed so far.
    pub batches_flushed: u64,
    /// Total number of operations written across all flushes.
    pub operations_written: u64,
    /// Total bytes written across all flushes.
    pub bytes_written: u64,
    /// Cumulative flush duration in milliseconds.
    pub total_flush_duration_ms: u64,
    /// Number of flushes triggered by the delay timeout.
    pub flush_timeouts: u64,
    /// Operations currently buffered and not yet flushed.
    pub pending_operations: usize,
    /// Payload bytes currently buffered and not yet flushed.
    pub pending_bytes: usize,
}

impl WriteBatchStatsSnapshot {
    /// Calculates average flush duration in milliseconds.
    pub fn avg_flush_duration_ms(&self) -> f64 {
        if self.batches_flushed == 0 {
            0.0
        } else {
            self.total_flush_duration_ms as f64 / self.batches_flushed as f64
        }
    }

    /// Calculates average bytes per flush.
    pub fn avg_bytes_per_flush(&self) -> f64 {
        if self.batches_flushed == 0 {
            0.0
        } else {
            self.bytes_written as f64 / self.batches_flushed as f64
        }
    }

    /// Calculates average operations per flush.
    pub fn avg_ops_per_flush(&self) -> f64 {
        if self.batches_flushed == 0 {
            0.0
        } else {
            self.operations_written as f64 / self.batches_flushed as f64
        }
    }
}

/// Configuration for write batch buffering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteBatchConfig {
    /// Maximum number of operations before flush
    pub max_batch_size: usize,
    /// Maximum time before flush (milliseconds)
    pub max_delay_ms: u64,
    /// Minimum operations to trigger time-based flush
    pub min_operations: usize,
    /// Maximum bytes in batch before flush
    pub max_batch_bytes: usize,
    /// Whether to sync on flush
    pub sync_on_flush: bool,
    /// Whether to disable WAL for better performance
    pub disable_wal: bool,
}

impl Default for WriteBatchConfig {
    fn default() -> Self {
        Self {
            max_batch_size: 1000,
            max_delay_ms: 100,
            min_operations: 10,
            max_batch_bytes: 4 * 1024 * 1024, // 4MB
            sync_on_flush: false,
            disable_wal: false,
        }
    }
}

impl WriteBatchConfig {
    /// Creates configuration for high-throughput scenarios.
    pub fn high_throughput() -> Self {
        Self {
            max_batch_size: 5000,
            max_delay_ms: 50,
            min_operations: 50,
            max_batch_bytes: 16 * 1024 * 1024, // 16MB
            sync_on_flush: false,
            disable_wal: true,
        }
    }

    /// Creates the catch-up configuration: the batching of
    /// [`Self::high_throughput`] without fsync, but with the WAL kept on.
    ///
    /// Blocks persisted by a catching-up node only have to survive a crash of
    /// the node process; an unsynced tail lost to a power failure is fetched
    /// from the network again. With the WAL off they live in the memtable
    /// alone, so a killed process loses every block since the last flush.
    pub fn catch_up() -> Self {
        Self {
            disable_wal: false,
            ..Self::high_throughput()
        }
    }

    /// Creates configuration for durability-focused scenarios.
    pub fn durable() -> Self {
        Self {
            max_batch_size: 100,
            max_delay_ms: 10,
            min_operations: 1,
            max_batch_bytes: 1024 * 1024, // 1MB
            sync_on_flush: true,
            disable_wal: false,
        }
    }

    /// Creates configuration for balanced scenarios.
    pub fn balanced() -> Self {
        Self {
            max_batch_size: 500,
            max_delay_ms: 50,
            min_operations: 20,
            max_batch_bytes: 4 * 1024 * 1024, // 4MB
            sync_on_flush: false,
            disable_wal: false,
        }
    }
}

/// A staged write operation that has not been written to RocksDB yet.
///
/// Operations are kept as plain values (instead of a `WriteBatch`) so a failed
/// flush can leave them buffered for a retry. Dropping them on error would
/// silently discard acknowledged writes.
#[cfg(feature = "rocksdb")]
#[derive(Debug, Clone)]
enum BatchOp {
    Put(Vec<u8>, Vec<u8>),
    Delete(Vec<u8>),
}

#[cfg(feature = "rocksdb")]
impl BatchOp {
    /// Number of payload bytes this operation contributes to the buffer.
    fn staged_bytes(&self) -> usize {
        match self {
            Self::Put(key, value) => key.len() + value.len(),
            Self::Delete(key) => key.len(),
        }
    }
}

/// Buffered write batch for RocksDB.
#[cfg(feature = "rocksdb")]
pub struct WriteBatchBuffer {
    config: WriteBatchConfig,
    stats: Arc<WriteBatchStats>,
    db: Arc<DB>,
    ops: Mutex<Vec<BatchOp>>,
    pending_count: AtomicUsize,
    pending_bytes: AtomicUsize,
    last_flush: Mutex<Instant>,
    last_flush_time_ms: AtomicU64,
}

#[cfg(feature = "rocksdb")]
impl std::fmt::Debug for WriteBatchBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WriteBatchBuffer")
            .field("path", &self.db.path())
            .field("config", &self.config)
            .field("stats", &self.stats)
            .field("pending_count", &self.pending_count.load(Ordering::Relaxed))
            .field("pending_bytes", &self.pending_bytes.load(Ordering::Relaxed))
            .field(
                "last_flush_time_ms",
                &self.last_flush_time_ms.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "rocksdb")]
impl WriteBatchBuffer {
    /// Creates a new write batch buffer.
    pub fn new(db: Arc<DB>, config: WriteBatchConfig) -> Self {
        let stats = Arc::new(WriteBatchStats::new());
        Self {
            config,
            stats,
            db,
            ops: Mutex::new(Vec::new()),
            pending_count: AtomicUsize::new(0),
            pending_bytes: AtomicUsize::new(0),
            last_flush: Mutex::new(Instant::now()),
            last_flush_time_ms: AtomicU64::new(0),
        }
    }

    /// Creates a new write batch buffer with default configuration.
    pub fn with_defaults(db: Arc<DB>) -> Self {
        Self::new(db, WriteBatchConfig::default())
    }

    /// Gets the statistics.
    pub fn stats(&self) -> Arc<WriteBatchStats> {
        Arc::clone(&self.stats)
    }

    /// Gets a snapshot of statistics.
    pub fn stats_snapshot(&self) -> WriteBatchStatsSnapshot {
        self.stats.snapshot()
    }

    /// Gets the configuration.
    pub fn config(&self) -> &WriteBatchConfig {
        &self.config
    }

    /// Adds a put operation to the batch.
    ///
    /// Returns the auto-flush error when the batch size or age threshold was
    /// crossed: the caller must learn that the write is not durably staged
    /// instead of assuming it succeeded.
    pub fn put(&self, key: &[u8], value: &[u8]) -> StorageResult<()> {
        let op_bytes = key.len() + value.len();
        self.push(BatchOp::Put(key.to_vec(), value.to_vec()), op_bytes)
    }

    /// Adds a delete operation to the batch.
    ///
    /// Returns the auto-flush error for the same reason as [`Self::put`].
    pub fn delete(&self, key: &[u8]) -> StorageResult<()> {
        let op_bytes = key.len();
        self.push(BatchOp::Delete(key.to_vec()), op_bytes)
    }

    fn push(&self, op: BatchOp, op_bytes: usize) -> StorageResult<()> {
        let max_queued_ops = self.config.max_batch_size.saturating_mul(64).max(8192);
        // The queue mutation and the counter updates share one critical section.
        // Updating the counters outside of it would let a concurrent flush reset
        // a counter that already accounts for an operation the flush cannot see.
        let (new_count, new_bytes) = {
            let mut ops = self.ops.lock();
            if ops.len() >= max_queued_ops {
                return Err(StorageError::Io {
                    message: format!(
                        "write batch queue full ({} pending ops; flush blocked)",
                        ops.len()
                    ),
                });
            }
            ops.push(op);

            let new_count = ops.len();
            let new_bytes = self.pending_bytes.fetch_add(op_bytes, Ordering::Relaxed) + op_bytes;
            self.pending_count.store(new_count, Ordering::Relaxed);
            self.stats.set_pending(new_count);
            self.stats.set_pending_bytes(new_bytes);

            debug_assert_eq!(
                self.pending_bytes.load(Ordering::Relaxed),
                ops.iter().map(BatchOp::staged_bytes).sum::<usize>(),
                "pending bytes must always match the staged queue"
            );

            (new_count, new_bytes)
        };

        trace!(
            target: "neo",
            op_bytes,
            pending_ops = new_count,
            pending_bytes = new_bytes,
            "write batch staged"
        );

        // Check if we should flush
        if self.should_flush(new_count, new_bytes) {
            self.flush()?;
        }
        Ok(())
    }

    /// Checks if the batch should be flushed.
    fn should_flush(&self, pending_count: usize, pending_bytes: usize) -> bool {
        // Check size-based flush
        if pending_count >= self.config.max_batch_size {
            return true;
        }

        // Check bytes-based flush
        if pending_bytes >= self.config.max_batch_bytes {
            return true;
        }

        // Check time-based flush (only if we have minimum operations)
        if pending_count >= self.config.min_operations {
            let last_flush = self.last_flush.lock();
            let elapsed = last_flush.elapsed();
            drop(last_flush);

            if elapsed.as_millis() as u64 >= self.config.max_delay_ms {
                return true;
            }
        }

        false
    }

    /// Flushes the batch to the database.
    ///
    /// The staged operations are only released after RocksDB accepted the write.
    /// On failure they stay buffered so the caller can retry instead of losing
    /// data that was already reported as staged.
    pub fn flush(&self) -> StorageResult<()> {
        let mut ops = self.ops.lock();

        if ops.is_empty() {
            // Nothing staged, so the accounting must describe an empty backlog.
            // Resetting under the guard keeps it consistent with the queue.
            self.pending_count.store(0, Ordering::Relaxed);
            self.pending_bytes.store(0, Ordering::Relaxed);
            self.stats.set_pending(0);
            self.stats.set_pending_bytes(0);
            return Ok(());
        }

        // Derive the accounting from the queue while holding the guard so the
        // numbers reported for this flush describe exactly what is written.
        let count = ops.len();
        let bytes: usize = ops.iter().map(BatchOp::staged_bytes).sum();
        self.pending_count.store(count, Ordering::Relaxed);
        self.pending_bytes.store(bytes, Ordering::Relaxed);
        self.stats.set_pending(count);
        self.stats.set_pending_bytes(bytes);

        let start = Instant::now();

        // Build write options
        let mut write_opts = WriteOptions::default();
        write_opts.set_sync(self.config.sync_on_flush);
        if self.config.disable_wal {
            write_opts.disable_wal(true);
        }

        // Build the RocksDB batch from the staged operations without consuming
        // them, so a failed write can be retried from the same buffer.
        let mut batch = WriteBatch::default();
        for op in ops.iter() {
            match op {
                BatchOp::Put(key, value) => batch.put(key, value),
                BatchOp::Delete(key) => batch.delete(key),
            }
        }

        // Write the batch
        match self.db.write_opt(batch, &write_opts) {
            Ok(()) => {
                ops.clear();
                let duration_ms = start.elapsed().as_millis() as u64;

                // Reset counters under the same guard that cleared the queue.
                self.pending_count.store(0, Ordering::Relaxed);
                self.pending_bytes.store(0, Ordering::Relaxed);

                // Update last flush time
                *self.last_flush.lock() = Instant::now();
                self.last_flush_time_ms
                    .store(duration_ms, Ordering::Relaxed);

                // Update statistics
                self.stats.record_flush(count, bytes, duration_ms);

                self.stats.set_pending(0);
                self.stats.set_pending_bytes(0);

                debug!(
                    target: "neo",
                    operations = count,
                    bytes,
                    duration_ms,
                    "write batch flushed"
                );

                Ok(())
            }
            Err(e) => {
                // Keep the staged operations for a retry and leave the pending
                // counters untouched so they still describe the real backlog.
                error!(
                    target: "neo",
                    error = %e,
                    pending_ops = count,
                    "write batch flush failed; operations retained for retry"
                );
                Err(StorageError::Io {
                    message: format!("RocksDB write batch flush failed: {e}"),
                })
            }
        }
    }

    /// Forces a flush regardless of batch size or time.
    pub fn force_flush(&self) -> StorageResult<()> {
        debug!(target: "neo", "force flushing write batch");
        self.flush()
    }

    /// Returns the number of pending operations.
    pub fn pending_count(&self) -> usize {
        self.pending_count.load(Ordering::Relaxed)
    }

    /// Returns the number of pending bytes.
    pub fn pending_bytes(&self) -> usize {
        self.pending_bytes.load(Ordering::Relaxed)
    }

    /// Returns true if there are pending operations.
    pub fn has_pending(&self) -> bool {
        self.pending_count.load(Ordering::Relaxed) > 0
    }

    /// Returns the time since last flush.
    pub fn time_since_flush(&self) -> Duration {
        self.last_flush.lock().elapsed()
    }

    /// Returns the duration of the last flush operation.
    pub fn last_flush_duration(&self) -> Duration {
        Duration::from_millis(self.last_flush_time_ms.load(Ordering::Relaxed))
    }

    /// Clears all pending operations without flushing.
    pub fn clear(&self) {
        // Queue and counters are cleared under one guard: a push racing this call
        // either lands fully before or fully after the reset.
        let mut ops = self.ops.lock();
        ops.clear();
        self.pending_count.store(0, Ordering::Relaxed);
        self.pending_bytes.store(0, Ordering::Relaxed);
        self.stats.set_pending(0);
        self.stats.set_pending_bytes(0);
        drop(ops);
        debug!(target: "neo", "write batch cleared");
    }

    /// Returns true when the pending counters describe the staged queue exactly.
    ///
    /// Both the counters and the queue are only mutated while the queue lock is
    /// held, so they must agree whenever this check observes the lock.
    #[cfg(test)]
    fn counters_match_queue(&self) -> bool {
        let ops = self.ops.lock();
        self.pending_count.load(Ordering::Relaxed) == ops.len()
            && self.pending_bytes.load(Ordering::Relaxed)
                == ops.iter().map(BatchOp::staged_bytes).sum::<usize>()
            && self.stats.pending_operations.load(Ordering::Relaxed) == ops.len()
    }
}

/// Auto-flushing write batch buffer with background timer.
#[cfg(feature = "rocksdb")]
#[derive(Debug)]
pub struct AutoFlushBatchBuffer {
    inner: Arc<WriteBatchBuffer>,
    stop: Arc<AtomicBool>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

#[cfg(feature = "rocksdb")]
impl AutoFlushBatchBuffer {
    /// Creates a new auto-flushing batch buffer.
    pub fn new(db: Arc<DB>, config: WriteBatchConfig) -> Self {
        let inner = Arc::new(WriteBatchBuffer::new(db, config));
        let stop = Arc::new(AtomicBool::new(false));

        // Start background flush task
        let inner_clone = Arc::clone(&inner);
        let stop_clone = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            Self::flush_loop(inner_clone, stop_clone, config.max_delay_ms);
        });

        Self {
            inner,
            stop,
            worker: Mutex::new(Some(handle)),
        }
    }

    /// Background flush loop.
    fn flush_loop(inner: Arc<WriteBatchBuffer>, stop: Arc<AtomicBool>, interval_ms: u64) {
        let interval = Duration::from_millis(interval_ms.max(1));
        let slice = Duration::from_millis(25);

        while !stop.load(Ordering::Acquire) {
            std::thread::sleep(interval.min(slice));
            if stop.load(Ordering::Acquire) {
                break;
            }

            // Check if we should flush based on time
            if inner.has_pending()
                && inner.time_since_flush() >= interval
                && let Err(e) = inner.flush()
            {
                error!(target: "neo", error = %e, "auto flush failed");
            }
        }
    }

    /// Gets the inner batch buffer.
    pub fn inner(&self) -> &WriteBatchBuffer {
        &self.inner
    }

    /// Shares the existing buffer with compatibility facades without copying its state.
    pub fn shared_inner(&self) -> Arc<WriteBatchBuffer> {
        Arc::clone(&self.inner)
    }

    /// Adds a put operation.
    pub fn put(&self, key: &[u8], value: &[u8]) -> StorageResult<()> {
        self.inner.put(key, value)
    }

    /// Adds a delete operation.
    pub fn delete(&self, key: &[u8]) -> StorageResult<()> {
        self.inner.delete(key)
    }

    /// Forces a flush.
    pub fn flush(&self) -> StorageResult<()> {
        self.inner.force_flush()
    }
}

#[cfg(feature = "rocksdb")]
impl Drop for AutoFlushBatchBuffer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.worker.lock().take() {
            let _ = handle.join();
        }
    }
}

#[cfg(all(test, feature = "rocksdb"))]
mod tests;
