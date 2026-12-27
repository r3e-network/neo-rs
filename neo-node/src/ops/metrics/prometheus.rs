use std::fmt::Display;
use std::fmt::Write as _;
use std::sync::Weak;

use neo_execution::ledger::validation::transaction_workers::{
    WorkerStatus, trial_worker_status, witness_worker_status,
};
use neo_system::{BlockVmActivity, ExecutionMode, ExecutionStats};
use prometheus::Encoder as _;

use super::acceleration::{AccelerationSnapshot, acceleration_snapshot};
use super::enums::{FastPathDeclineReason, FastPathOutcome, MptStage, NativeHookPhase};
use super::telemetry;

/// Render the role sample attached to this health listener. The global
/// registry can be shared by listeners with different readiness policies.
pub(in crate::ops) fn write_role_metrics(
    body: &mut Vec<u8>,
    role: crate::config::NodeRole,
    ready: bool,
    current: bool,
    worker: Option<crate::ops::role::DesignatedWorker>,
) {
    use std::io::Write as _;
    let mut gauge = |name: &str, help: &str, value: usize| {
        // The only label is a closed NodeRole variant, never operator data.
        writeln!(body, "# HELP neo_node_role_{name} {help}\n# TYPE neo_node_role_{name} gauge\nneo_node_role_{name}{{role=\"{role}\"}} {value}")
            .expect("writing into a Vec cannot fail");
    };
    gauge(
        "ready",
        "Whether the role passes the role-specific readiness checks.",
        usize::from(ready),
    );
    gauge(
        "sample_current",
        "Fresh role observation at the sampled chain height.",
        usize::from(current),
    );
    if current && let Some(worker) = worker {
        gauge(
            "worker_running",
            "Whether the designated service worker is running.",
            usize::from(worker.worker_running),
        );
        gauge(
            "required_signatures",
            "Signatures required by the sampled designation.",
            worker.required_signatures,
        );
        if let Some(pending) = worker
            .oracle
            .map(|o| o.pending)
            .or_else(|| worker.voting.map(|v| v.pending))
        {
            gauge(
                "pending",
                "Pending Oracle responses or state roots on this node.",
                pending,
            );
        }
    }
}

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
            super::enums::FastPathOutcome::label,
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
            super::enums::FastPathDeclineReason::label,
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

    fn write_write_buffer(&self, out: &mut String) {
        header(
            out,
            "neo_storage_acceleration_enabled",
            "gauge",
            "Whether the active store runs the named acceleration component and it is producing telemetry",
        );
        sample(
            out,
            "neo_storage_acceleration_enabled",
            "{component=\"write_buffer\"}",
            u8::from(self.write_buffer.is_some()),
        );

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
            super::enums::MptStage::label,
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
            super::enums::NativeHookPhase::label,
            |phase| self.native_hook_seconds(phase),
        );

        metric_series(
            out,
            "neo_native_hook_empty_block_seconds_total",
            "counter",
            "The empty-block subset of neo_native_hook_seconds_total",
            "phase",
            &NativeHookPhase::ALL,
            super::enums::NativeHookPhase::label,
            |phase| self.native_hook_empty_block_seconds(phase),
        );
    }
}

/// Independent process-wide worker pools. Scraping starts neither pool.
pub(super) fn write_worker_metrics(out: &mut String, witness: &WorkerStatus, trial: &WorkerStatus) {
    for (prefix, task, status) in [
        ("neo_witness_worker", "custom witness verification", witness),
        ("neo_trial_worker", "application simulation", trial),
    ] {
        metric(
            out,
            &format!("{prefix}_capacity"),
            "gauge",
            &format!("Local threads initialized for {task}, including busy threads"),
            status.capacity,
        );
        metric(
            out,
            &format!("{prefix}_in_flight"),
            "gauge",
            &format!("Reserved {task} slots including work still running after its deadline"),
            status.in_flight,
        );
        metric(
            out,
            &format!("{prefix}_overdue"),
            "gauge",
            &format!("Outstanding {task} jobs whose caller deadline has elapsed"),
            status.overdue,
        );
        metric(
            out,
            &format!("{prefix}_oldest_overdue_seconds"),
            "gauge",
            &format!("Seconds past the oldest {task} deadline, zero if none is overdue"),
            std::time::Duration::from_millis(status.oldest_overdue_ms).as_secs_f64(),
        );
        metric(
            out,
            &format!("{prefix}_deferred_total"),
            "counter",
            &format!("Local {task} jobs deferred without a verdict, including duplicates"),
            status.deferred_total,
        );
    }
}

/// Only aggregates belong on an unauthenticated listener. In particular,
/// never export the block or transaction associated with the oldest attempt.
pub(super) fn write_block_vm_metrics(out: &mut String, activity: &BlockVmActivity) {
    metric(
        out,
        "neo_block_vm_tracked",
        "gauge",
        "Tracked block application VM attempts still running",
        activity.tracked,
    );
    metric(
        out,
        "neo_block_vm_oldest_seconds",
        "gauge",
        "Elapsed seconds of the oldest running tracked block application VM attempt, zero if idle",
        std::time::Duration::from_millis(activity.oldest_ms).as_secs_f64(),
    );
    metric(
        out,
        "neo_block_vm_untracked_total",
        "counter",
        "Block application VM attempts without a tracking slot",
        activity.untracked_total,
    );
    metric(
        out,
        "neo_block_vm_slow_total",
        "counter",
        "Completed tracked block application VM attempts lasting at least 30 seconds",
        activity.slow_total,
    );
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

/// Read live VM activity at scrape time, even if a block has not yet finished
/// and the ledger sampler has not published another height.
pub(crate) fn gather_prometheus(execution_stats: &Weak<ExecutionStats>) -> Vec<u8> {
    neo_rpc_server::RpcServer::ensure_prometheus_metrics_registered();
    let mut text = telemetry().export_prometheus();
    write_worker_metrics(&mut text, &witness_worker_status(), &trial_worker_status());
    if let Some(activity) = execution_stats
        .upgrade()
        .and_then(|stats| stats.block_vm_activity())
    {
        write_block_vm_metrics(&mut text, &activity);
    }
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
