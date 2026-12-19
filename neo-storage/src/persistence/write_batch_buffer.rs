//! Write batch statistics types shared across storage and metrics.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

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
