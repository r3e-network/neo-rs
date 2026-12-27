#![allow(dead_code, unused_imports)]

use super::super::acceleration::*;
use super::super::enums::*;
use super::super::*;
use super::*;
use crate::test_support::{read_workspace_file, workspace_root};
use neo_primitives::codec::CacheCountersSnapshot;
use neo_storage::persistence::store::{StoreAccelerationStats, WriteBatchStatsSnapshot};
use neo_system::state_service::StateRootNodeCacheStats;
use neo_system::{
    ExecutionMode, ExecutionProfileSnapshot, FastPathStatsSnapshot, ParallelExecutionSnapshot,
};
use std::fs;
use std::sync::Weak;
use std::time::Duration;

#[test]
fn telemetry_is_accessible() {
    let _ = telemetry();
}

#[test]
fn update_metrics_exports_prometheus_format() {
    let mut sample = NodeMetrics {
        block_height: 100,
        header_height: 100,
        verified_height: 100,
        mempool_counts: Some((50, 10)),
        connection_count: 5,
        local_root_index: Some(99),
        validated_root_index: Some(98),
        deferred_pending: Some(9),
        application_logs_height: None,
        application_logs_errors: None,
        tokens_tracker_height: None,
        tokens_tracker_errors: None,
        tracked_local_txs: 0,
        admission_witness_timeouts: 0,
        witness_bans: Default::default(),
    };
    update_node_metrics(sample);
    let exported = gather_prometheus(&Weak::new());
    let text = String::from_utf8(exported).unwrap();

    assert!(text.contains("neo_block_height"));
    assert!(text.contains("neo_mempool_verified"));
    assert!(text.contains("100"));
    sample.block_height = 101;
    sample.header_height = 102;
    sample.mempool_counts = None;
    sample.connection_count = 6;
    sample.local_root_index = None;
    sample.validated_root_index = None;
    sample.deferred_pending = None;
    update_node_metrics(sample);
    let busy = String::from_utf8(gather_prometheus(&Weak::new())).unwrap();
    assert!(busy.contains("\nneo_block_height 101\n"));
    assert!(busy.contains("\nneo_header_height 102\n"));
    assert!(busy.contains("\nneo_connections 6\n"));
    assert!(!busy.contains("\nneo_state_local_root_index "));
    assert!(!busy.contains("\nneo_deferred_relay_pending "));
    assert!(busy.contains("\nneo_mempool_verified 50\n"));
    assert!(busy.contains("\nneo_mempool_unverified 10\n"));
    sample.mempool_counts = Some((0, 0));
    update_node_metrics(sample);
    let recovered = String::from_utf8(gather_prometheus(&Weak::new())).unwrap();
    assert!(recovered.contains("\nneo_mempool_verified 0\n"));
    assert!(recovered.contains("\nneo_mempool_unverified 0\n"));
}

#[test]
fn storage_metrics_work() {
    const BYTES_PER_GB: u64 = 1024 * 1024 * 1024;
    update_storage_metrics(50 * BYTES_PER_GB, 100 * BYTES_PER_GB);
    let exported = gather_prometheus(&Weak::new());
    let text = String::from_utf8(exported).unwrap();

    // Base unit bytes, as Prometheus expects: no unit in the name.
    assert!(text.contains("\nneo_storage_free_bytes 53687091200\n"));
    assert!(text.contains("\nneo_storage_total_bytes 107374182400\n"));
    assert!(!text.contains("_gb"));
}

#[test]
fn mpt_stage_table_covers_every_exported_stage() {
    assert_eq!(MptStage::ALL.len(), MPT_STAGE_COUNT);
    let mut labels: Vec<&str> = MptStage::ALL.iter().map(|stage| stage.label()).collect();
    labels.sort_unstable();
    labels.dedup();
    assert_eq!(labels.len(), MPT_STAGE_COUNT, "stage labels are unique");
}

#[test]
fn native_hook_phase_table_is_bounded() {
    assert_eq!(NativeHookPhase::ALL.len(), NATIVE_HOOK_PHASE_COUNT);
    let mut labels: Vec<&str> = NativeHookPhase::ALL
        .iter()
        .map(|phase| phase.label())
        .collect();
    labels.sort_unstable();
    labels.dedup();
    assert_eq!(
        labels.len(),
        NATIVE_HOOK_PHASE_COUNT,
        "phase labels are unique"
    );
    let mut indexes: Vec<usize> = NativeHookPhase::ALL
        .iter()
        .map(|phase| phase.index())
        .collect();
    indexes.sort_unstable();
    assert_eq!(indexes, (0..NATIVE_HOOK_PHASE_COUNT).collect::<Vec<_>>());
}

#[test]
fn fast_path_decline_reason_table_is_bounded() {
    assert_eq!(
        FastPathDeclineReason::ALL.len(),
        FAST_PATH_DECLINE_REASON_COUNT
    );
    let mut labels: Vec<&str> = FastPathDeclineReason::ALL
        .iter()
        .map(|reason| reason.label())
        .collect();
    labels.sort_unstable();
    labels.dedup();
    assert_eq!(
        labels.len(),
        FAST_PATH_DECLINE_REASON_COUNT,
        "decline reason labels are unique"
    );
}

#[test]
fn acceleration_metric_names_are_stable() {
    let text = populated_snapshot().export_prometheus();
    for name in [
        "neo_fast_path_direct_attempts_total",
        "neo_fast_path_direct_outcomes_total",
        "neo_fast_path_eligibility_declines_total",
        "neo_fast_path_eligibility_decline_reasons_total",
        "neo_fast_path_canonical_fallbacks_total",
        "neo_fast_path_verification_mismatches_total",
        "neo_fast_path_mode",
        "neo_parallel_speculative_blocks_total",
        "neo_parallel_speculative_transactions_total",
        "neo_parallel_conflicts_total",
        "neo_parallel_reexecutions_total",
        "neo_parallel_serial_fallbacks_total",
        "neo_parallel_seconds_total",
        "neo_storage_acceleration_enabled",
        "neo_storage_write_buffer_flushes_total",
        "neo_storage_write_buffer_operations_written_total",
        "neo_storage_write_buffer_bytes_written_total",
        "neo_storage_write_buffer_flush_seconds_total",
        "neo_storage_write_buffer_flush_timeouts_total",
        "neo_storage_write_buffer_pending_operations",
        "neo_storage_write_buffer_pending_bytes",
        "neo_state_root_node_cache_enabled",
        "neo_state_root_node_cache_hits_total",
        "neo_state_root_node_cache_misses_total",
        "neo_state_root_node_cache_entries",
        "neo_state_root_node_cache_capacity",
        "neo_state_root_warm_root_nodes",
        "neo_state_root_warm_root_bytes",
        "neo_execution_profiling_enabled",
        "neo_mpt_stage_seconds_total",
        "neo_native_hook_seconds_total",
        "neo_native_hook_empty_block_seconds_total",
    ] {
        assert!(
            text.contains(&format!("# TYPE {name} ")),
            "missing HELP/TYPE metadata for {name}"
        );
    }
}

#[test]
fn acceleration_labels_are_bounded() {
    let text = populated_snapshot().export_prometheus();
    let samples = labelled_samples(&text);
    assert!(!samples.is_empty(), "expected labelled samples");

    for (name, key, value) in samples {
        let Some((_, allowed)) = LABEL_SCHEMA.iter().find(|(known, _)| *known == key) else {
            panic!("unbounded label key `{key}` on `{name}`");
        };
        assert!(
            allowed.contains(&value.as_str()),
            "label `{key}=\"{value}\"` on `{name}` is outside the bounded set"
        );
    }
}

#[test]
fn acceleration_families_have_no_label_collisions() {
    let text = populated_snapshot().export_prometheus();
    let mut seen = std::collections::BTreeSet::new();
    for line in text.lines() {
        if line.starts_with('#') {
            continue;
        }
        let series = line.rsplit_once(' ').expect("sample line").0;
        assert!(seen.insert(series.to_string()), "duplicate series {series}");
    }
}

#[test]
fn snapshot_maps_counters_to_samples() {
    let text = populated_snapshot().export_prometheus();

    assert_eq!(value_of(&text, "neo_fast_path_direct_attempts_total"), 11.0);
    assert_eq!(
        value_of(
            &text,
            "neo_fast_path_direct_outcomes_total{outcome=\"halt\"}"
        ),
        9.0
    );
    assert_eq!(
        value_of(
            &text,
            "neo_fast_path_direct_outcomes_total{outcome=\"fault\"}"
        ),
        2.0
    );
    assert_eq!(
        value_of(&text, "neo_fast_path_eligibility_declines_total"),
        4.0
    );
    assert_eq!(
        value_of(
            &text,
            "neo_fast_path_eligibility_decline_reasons_total{reason=\"engine_state\"}"
        ),
        1.0
    );
    assert_eq!(
        value_of(
            &text,
            "neo_fast_path_eligibility_decline_reasons_total{reason=\"participant_kind\"}"
        ),
        2.0
    );
    assert_eq!(
        value_of(
            &text,
            "neo_fast_path_eligibility_decline_reasons_total{reason=\"fixed_fee_whitelist\"}"
        ),
        1.0
    );
    assert_eq!(
        value_of(
            &text,
            "neo_fast_path_eligibility_decline_reasons_total{reason=\"instruction_budget\"}"
        ),
        0.0
    );
    assert_eq!(
        value_of(&text, "neo_fast_path_canonical_fallbacks_total"),
        3.0
    );
    assert_eq!(
        value_of(&text, "neo_fast_path_verification_mismatches_total"),
        1.0
    );

    assert_eq!(
        value_of(&text, "neo_storage_write_buffer_flushes_total"),
        8.0
    );
    assert_eq!(
        value_of(&text, "neo_storage_write_buffer_pending_operations"),
        12.0
    );
    assert_eq!(
        value_of(&text, "neo_storage_write_buffer_pending_bytes"),
        2048.0
    );
    assert_eq!(
        value_of(&text, "neo_storage_write_buffer_bytes_written_total"),
        65536.0
    );

    assert_eq!(
        value_of(&text, "neo_state_root_node_cache_hits_total"),
        64.0
    );
    assert_eq!(
        value_of(&text, "neo_state_root_node_cache_misses_total"),
        16.0
    );
    assert_eq!(value_of(&text, "neo_state_root_warm_root_nodes"), 300.0);
    assert_eq!(value_of(&text, "neo_state_root_warm_root_bytes"), 98304.0);

    assert_eq!(
        value_of(&text, "neo_native_hook_seconds_total{phase=\"on_persist\"}"),
        2.0
    );
    assert_eq!(
        value_of(
            &text,
            "neo_native_hook_seconds_total{phase=\"post_persist\"}"
        ),
        0.5
    );
    assert_eq!(
        value_of(
            &text,
            "neo_native_hook_empty_block_seconds_total{phase=\"on_persist\"}"
        ),
        0.25
    );
    assert_eq!(
        value_of(
            &text,
            "neo_native_hook_empty_block_seconds_total{phase=\"post_persist\"}"
        ),
        0.05
    );
}

#[test]
fn snapshot_converts_durations_to_seconds() {
    let snapshot = populated_snapshot();
    assert!((snapshot.mpt_stage_seconds(MptStage::Update) - 1.5).abs() < 1e-9);
    assert!((snapshot.mpt_stage_seconds(MptStage::Hash) - 0.25).abs() < 1e-9);
    assert!((snapshot.mpt_stage_seconds(MptStage::Hash256) - 0.0005).abs() < 1e-9);
    assert_eq!(snapshot.mpt_stage_seconds(MptStage::Commit), 0.0);
    assert!((snapshot.native_hook_seconds(NativeHookPhase::OnPersist) - 2.0).abs() < 1e-9);
    assert!((snapshot.native_hook_seconds(NativeHookPhase::PostPersist) - 0.5).abs() < 1e-9);
    assert!(
        (snapshot.native_hook_empty_block_seconds(NativeHookPhase::OnPersist) - 0.25).abs() < 1e-9
    );

    let text = snapshot.export_prometheus();
    assert!((value_of(&text, "neo_mpt_stage_seconds_total{stage=\"update\"}") - 1.5).abs() < 1e-9);
    assert!((value_of(&text, "neo_storage_write_buffer_flush_seconds_total") - 4.0).abs() < 1e-9);
    assert_eq!(value_of(&text, "neo_execution_profiling_enabled"), 1.0);
}
