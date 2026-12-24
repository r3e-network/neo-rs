//! Metrics for neo-node health and performance.
//!
//! Provides Prometheus-compatible metrics exposition.
//!
//! # Acceleration telemetry
//!
//! The acceleration structures below already compute their own statistics in
//! the crates that own them; this module only aggregates snapshots into the
//! exposition text and never derives a number that no counter produced:
//!
//! | Family prefix | Source |
//! | --- | --- |
//! | `neo_fast_path_*` | `FastPathStatsSnapshot` from `neo-system` |
//! | `neo_storage_write_buffer_*` | `StoreAccelerationStats` from `neo-storage` |
//! | `neo_state_root_*` | `StateRootNodeCacheStats` from `neo-state-service` |
//! | `neo_mpt_stage_seconds_total` | `ExecutionProfileSnapshot` from `neo-system` |
//! | `neo_native_hook_*` | `ExecutionProfileSnapshot` native hook phases from `neo-system` |
//!
//! Every family uses bounded labels (fixed value sets declared by the enums
//! below), and every unit is one of counts, bytes, or seconds. Capturing a
//! snapshot only reads atomics and short-lived locks, so telemetry can never
//! change an execution or consensus decision.

use std::sync::{Arc, LazyLock};

mod acceleration;
mod enums;
mod prometheus;
mod telemetry;

#[cfg(test)]
mod tests;

pub(crate) use acceleration::{AccelerationSnapshot, update_acceleration_metrics};
pub(crate) use prometheus::gather_prometheus;
pub(crate) use telemetry::Telemetry;

/// Global telemetry instance for the node
pub(crate) static TELEMETRY: LazyLock<Arc<Telemetry>> =
    LazyLock::new(|| Arc::new(Telemetry::new("neo-node", env!("CARGO_PKG_VERSION"))));

/// Returns the global telemetry instance
pub(crate) fn telemetry() -> &'static Arc<Telemetry> {
    &TELEMETRY
}

/// Updates all node metrics
pub(crate) fn update_node_metrics(
    block_height: u32,
    header_height: u32,
    verified_height: u32,
    mempool_verified: usize,
    mempool_unverified: usize,
    connection_count: usize,
) {
    let tel = telemetry();
    tel.update_heights(block_height, header_height, verified_height);
    tel.update_mempool(mempool_verified, mempool_unverified);
    tel.update_connections(connection_count);
}

/// Updates timeout metrics
pub(crate) fn update_timeout_metrics(_peer_count: usize, timeout_count: usize) {
    telemetry().update_timeouts(timeout_count as u64);
}

/// Updates the storage gauges of the volume holding the node's data directory
pub(crate) fn update_storage_metrics(free_bytes: u64, total_bytes: u64) {
    telemetry().update_storage(free_bytes, total_bytes);
}

/// Updates StateService root lag and DeferredRelay escrow gauges when enabled.
pub(crate) fn update_state_and_deferred_metrics(
    local_root_index: Option<u64>,
    validated_root_index: Option<u64>,
    deferred_pending: Option<u64>,
) {
    telemetry().update_state_and_deferred(local_root_index, validated_root_index, deferred_pending);
}

/// Updates MDBX geometry and reader-slot utilization gauges when available.
pub(crate) fn update_mdbx_metrics(stats: &neo_storage::persistence::MdbxEnvStats) {
    telemetry().update_mdbx_stats(
        stats.map_max_bytes,
        stats.map_used_bytes,
        u64::from(stats.readers_max),
        u64::from(stats.readers_used),
    );
}

/// Records a broadcast dBFT `Commit` message in Prometheus telemetry.
pub(crate) fn record_consensus_commit(block_index: u32, view: u8) {
    let now_secs = neo_primitives::time_provider::unix_millis() / 1_000;
    telemetry().record_consensus_commit(block_index, view, now_secs);
}

/// Records a broadcast dBFT `PrepareRequest` primary proposal in Prometheus telemetry.
pub(crate) fn record_consensus_primary_proposal(block_index: u32, view: u8) {
    telemetry().record_consensus_primary_proposal(block_index, view);
}

/// Records an observed dBFT view change in Prometheus telemetry.
pub(crate) fn record_consensus_view_change(block_index: u32, new_view: u8) {
    telemetry().record_consensus_view_change(block_index, new_view);
}

/// Records one SecureSign remote signing RPC attempt and its latency.
pub(crate) fn record_securesign_rpc(duration_ms: u64, ok: bool, slow: bool) {
    telemetry().record_securesign_rpc(duration_ms, ok, slow);
}

/// Records the outcome of a SecureSign readiness or HTTP/2 keepalive probe.
pub(crate) fn record_securesign_keepalive(ok: bool) {
    telemetry().record_securesign_keepalive(ok);
}
