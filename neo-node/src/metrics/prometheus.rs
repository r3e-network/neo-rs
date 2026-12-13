use std::fmt::Display;
use std::fmt::Write as _;

use neo_system::ExecutionMode;
use prometheus::Encoder as _;

use super::acceleration::{AccelerationSnapshot, acceleration_snapshot};
use super::enums::{
    FastPathDeclineReason, FastPathOutcome, MptStage, NativeHookPhase, RejectedInsert,
};
use super::telemetry;

impl AccelerationSnapshot {
    /// Renders the acceleration families as Prometheus exposition text.
    pub(crate) fn export_prometheus(&self) -> String {
        let mut out = String::with_capacity(4 * 1024);
        self.write_prometheus(&mut out);
        out
    }

    fn write_prometheus(&self, out: &mut String) {
        self.write_fast_path(out);
        self.write_parallel(out);
        self.write_read_cache(out);
        self.write_write_buffer(out);
        self.write_state_root(out);
        self.write_mpt(out);
        self.write_native_hooks(out);
    }

    /// Renders the speculative scheduler families.
    ///
    /// All values are counters the scheduler maintained while persisting blocks;
    /// they describe work already decided and never feed back into execution.
    fn write_parallel(&self, out: &mut String) {
        metric(
            out,
            "neo_parallel_speculative_blocks_total",
            "counter",
            "Blocks whose transactions were executed speculatively before validation",
            self.parallel.speculative_blocks,
        );

        metric(
            out,
            "neo_parallel_speculative_transactions_total",
            "counter",
            "Transactions executed speculatively, including runs later discarded",
            self.parallel.speculative_transactions,
        );

        metric(
            out,
            "neo_parallel_conflicts_total",
            "counter",
            "Speculative runs rejected by ordered validation",
            self.parallel.conflicts,
        );

        metric(
            out,
            "neo_parallel_reexecutions_total",
            "counter",
            "Transactions re-executed serially after a detected conflict",
            self.parallel.reexecutions,
        );

        metric(
            out,
            "neo_parallel_serial_fallbacks_total",
            "counter",
            "Blocks routed to the serial loop while parallel execution was enabled",
            self.parallel.serial_fallbacks,
        );

        header(
            out,
            "neo_parallel_seconds_total",
            "counter",
            "Wall-clock seconds spent in the speculative scheduler by phase",
        );
        sample(
            out,
            "neo_parallel_seconds_total",
            "{phase=\"speculative\"}",
            nanos_to_seconds(self.parallel.parallel_nanos),
        );
        sample(
            out,
            "neo_parallel_seconds_total",
            "{phase=\"serial\"}",
            nanos_to_seconds(self.parallel.serial_nanos),
        );
    }

    fn write_fast_path(&self, out: &mut String) {
        metric(
            out,
            "neo_fast_path_direct_attempts_total",
            "counter",
            "Direct native NEP-17 dispatches that ran, including faulted ones",
            self.fast_path.direct_attempts,
        );

        metric_series(
            out,
            "neo_fast_path_direct_outcomes_total",
            "counter",
            "Direct native NEP-17 dispatches by final VM state",
            "outcome",
            &FastPathOutcome::ALL,
            |outcome| outcome.label(),
            |outcome| self.direct_outcome(outcome),
        );

        metric(
            out,
            "neo_fast_path_eligibility_declines_total",
            "counter",
            "Parsed transfers rejected by the engine-side eligibility checks",
            self.fast_path.eligibility_declines,
        );

        metric_series(
            out,
            "neo_fast_path_eligibility_decline_reasons_total",
            "counter",
            "Parsed transfers rejected by each engine-side eligibility check",
            "reason",
            &FastPathDeclineReason::ALL,
            |reason| reason.label(),
            |reason| reason.count(&self.fast_path),
        );

        metric(
            out,
            "neo_fast_path_canonical_fallbacks_total",
            "counter",
            "Verify-mode executions that fell back to the canonical interpreter",
            self.fast_path.canonical_fallbacks,
        );

        metric(
            out,
            "neo_fast_path_verification_mismatches_total",
            "counter",
            "Dual executions whose direct and canonical fingerprints diverged",
            self.fast_path.verification_mismatches,
        );

        header(
            out,
            "neo_fast_path_mode",
            "gauge",
            "Selected execution mode, one-hot: 1 for the active mode",
        );
        let active = self.execution_mode.as_str();
        for mode in ExecutionMode::ALL {
            let value = u8::from(mode.as_str() == active);
            sample(
                out,
                "neo_fast_path_mode",
                &format!("{{mode=\"{}\"}}", mode.as_str()),
                value,
            );
        }
    }

    fn write_read_cache(&self, out: &mut String) {
        header(
            out,
            "neo_storage_acceleration_enabled",
            "gauge",
            "Whether the active store runs the named acceleration component and it is producing telemetry",
        );
        sample(
            out,
            "neo_storage_acceleration_enabled",
            "{component=\"read_cache\"}",
            u8::from(self.read_cache.is_some()),
        );
        sample(
            out,
            "neo_storage_acceleration_enabled",
            "{component=\"write_buffer\"}",
            u8::from(self.write_buffer.is_some()),
        );

        let cache = self.read_cache_or_default();

        metric(
            out,
            "neo_storage_read_cache_hits_total",
            "counter",
            "Read cache lookups served from resident entries",
            cache.counters.hits,
        );

        metric(
            out,
            "neo_storage_read_cache_misses_total",
            "counter",
            "Read cache lookups that found no resident entry",
            cache.counters.misses,
        );

        metric(
            out,
            "neo_storage_read_cache_evictions_total",
            "counter",
            "Read cache entries removed by LRU or TTL expiry",
            cache.counters.evictions,
        );

        metric(
            out,
            "neo_storage_read_cache_admissions_total",
            "counter",
            "Read cache entries accepted by the admission checks",
            cache.inserts,
        );

        metric_series(
            out,
            "neo_storage_read_cache_rejected_total",
            "counter",
            "Read cache inserts rejected by the admission checks",
            "reason",
            &RejectedInsert::ALL,
            |reason| reason.label(),
            |reason| self.rejected_insert(reason),
        );

        metric(
            out,
            "neo_storage_read_cache_prefetches_total",
            "counter",
            "Speculative values offered to the read cache by prefetch",
            cache.prefetches,
        );

        metric(
            out,
            "neo_storage_read_cache_prefetch_hits_total",
            "counter",
            "Read cache hits served by a prefetched entry",
            cache.prefetch_hits,
        );

        metric(
            out,
            "neo_storage_read_cache_prefetch_stale_skips_total",
            "counter",
            "Prefetched values dropped because a fresher entry was resident",
            cache.prefetch_stale_skips,
        );

        metric(
            out,
            "neo_storage_read_cache_bloom_checks_total",
            "counter",
            "Read cache lookups that probed the bloom filter",
            cache.bloom_filter_checks,
        );

        metric(
            out,
            "neo_storage_read_cache_bloom_negatives_total",
            "counter",
            "Bloom filter probes that proved the key absent without a lookup",
            cache.bloom_filter_negatives,
        );

        metric(
            out,
            "neo_storage_read_cache_entries",
            "gauge",
            "Resident read cache entries",
            cache.current_entries,
        );

        metric(
            out,
            "neo_storage_read_cache_bytes",
            "gauge",
            "Resident read cache payload bytes",
            cache.current_bytes,
        );
    }

    fn write_write_buffer(&self, out: &mut String) {
        let buffer = self.write_buffer_or_default();

        metric(
            out,
            "neo_storage_write_buffer_flushes_total",
            "counter",
            "Write-batch buffer flushes completed",
            buffer.batches_flushed,
        );

        metric(
            out,
            "neo_storage_write_buffer_operations_written_total",
            "counter",
            "Store operations written by buffer flushes",
            buffer.operations_written,
        );

        metric(
            out,
            "neo_storage_write_buffer_bytes_written_total",
            "counter",
            "Bytes written by buffer flushes",
            buffer.bytes_written,
        );

        metric(
            out,
            "neo_storage_write_buffer_flush_seconds_total",
            "counter",
            "Cumulative buffer flush wall-clock time in seconds",
            buffer.total_flush_duration_ms as f64 / 1000.0,
        );

        metric(
            out,
            "neo_storage_write_buffer_flush_timeouts_total",
            "counter",
            "Buffer flushes triggered by the delay timeout",
            buffer.flush_timeouts,
        );

        metric(
            out,
            "neo_storage_write_buffer_pending_operations",
            "gauge",
            "Operations buffered and not yet flushed",
            buffer.pending_operations,
        );

        metric(
            out,
            "neo_storage_write_buffer_pending_bytes",
            "gauge",
            "Payload bytes buffered and not yet flushed",
            buffer.pending_bytes,
        );
    }

    fn write_state_root(&self, out: &mut String) {
        let cache = self.state_root_node_cache.unwrap_or_default();

        metric(
            out,
            "neo_state_root_node_cache_enabled",
            "gauge",
            "Whether the state-root node cache is active",
            u8::from(self.state_root_enabled()),
        );

        metric(
            out,
            "neo_state_root_node_cache_hits_total",
            "counter",
            "State-root MPT node lookups served from the shared node cache",
            cache.hits,
        );

        metric(
            out,
            "neo_state_root_node_cache_misses_total",
            "counter",
            "State-root MPT node lookups that missed the shared node cache",
            cache.misses,
        );

        metric(
            out,
            "neo_state_root_node_cache_entries",
            "gauge",
            "Resident state-root node cache entries",
            cache.entries,
        );

        metric(
            out,
            "neo_state_root_node_cache_capacity",
            "gauge",
            "Configured state-root node cache capacity in entries",
            cache.capacity,
        );

        metric(
            out,
            "neo_state_root_warm_root_nodes",
            "gauge",
            "Resolved nodes retained for the warm state root, excluding hash stubs",
            cache.warm_root_nodes,
        );

        metric(
            out,
            "neo_state_root_warm_root_bytes",
            "gauge",
            "Estimated bytes retained for the warm state root",
            cache.warm_root_estimated_bytes,
        );
    }

    fn write_mpt(&self, out: &mut String) {
        metric(
            out,
            "neo_execution_profiling_enabled",
            "gauge",
            "Whether persistence profiling is accumulating MPT timings",
            u8::from(self.profiling_enabled),
        );

        metric_series(
            out,
            "neo_mpt_stage_seconds_total",
            "counter",
            "Cumulative MPT persistence stage wall-clock time in seconds",
            "stage",
            &MptStage::ALL,
            |stage| stage.label(),
            |stage| self.mpt_stage_seconds(stage),
        );
    }

    fn write_native_hooks(&self, out: &mut String) {
        metric_series(
            out,
            "neo_native_hook_seconds_total",
            "counter",
            "Cumulative native OnPersist and PostPersist wall-clock time in seconds",
            "phase",
            &NativeHookPhase::ALL,
            |phase| phase.label(),
            |phase| self.native_hook_seconds(phase),
        );

        metric_series(
            out,
            "neo_native_hook_empty_block_seconds_total",
            "counter",
            "The empty-block subset of neo_native_hook_seconds_total",
            "phase",
            &NativeHookPhase::ALL,
            |phase| phase.label(),
            |phase| self.native_hook_empty_block_seconds(phase),
        );
    }
}

/// Declares the unlabeled metric `name` and writes its current `value`.
fn metric(out: &mut String, name: &str, kind: &str, help: &str, value: impl Display) {
    header(out, name, kind, help);
    sample(out, name, "", value);
}

/// Declares the metric `name` and writes one sample per item of `series`,
/// each tagged `{label}="<tag>"` and valued by `value`.
fn metric_series<T: Copy, V: Display>(
    out: &mut String,
    name: &str,
    kind: &str,
    help: &str,
    label: &str,
    series: &[T],
    tag: impl Fn(T) -> &'static str,
    value: impl Fn(T) -> V,
) {
    header(out, name, kind, help);
    for item in series {
        sample(
            out,
            name,
            &format!("{{{label}=\"{}\"}}", tag(*item)),
            value(*item),
        );
    }
}

fn header(out: &mut String, name: &str, kind: &str, help: &str) {
    let _ = writeln!(out, "# HELP {name} {help}");
    let _ = writeln!(out, "# TYPE {name} {kind}");
}

fn sample(out: &mut String, name: &str, labels: &str, value: impl Display) {
    let _ = writeln!(out, "{name}{labels} {value}");
}

/// Converts accumulated nanoseconds into the seconds a Prometheus counter expects.
fn nanos_to_seconds(nanos: u64) -> f64 {
    nanos as f64 / 1_000_000_000.0
}

/// Gathers Prometheus metrics
pub(crate) fn gather_prometheus() -> Vec<u8> {
    neo_rpc::server::RpcServer::ensure_prometheus_metrics_registered();
    let mut text = telemetry().export_prometheus();
    text.push_str(&acceleration_snapshot().export_prometheus());
    let families = prometheus::gather();
    if !families.is_empty() {
        let mut encoded = Vec::new();
        if prometheus::TextEncoder::new()
            .encode(&families, &mut encoded)
            .is_ok()
            && let Ok(extra) = String::from_utf8(encoded)
        {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&extra);
        }
    }
    text.into_bytes()
}
