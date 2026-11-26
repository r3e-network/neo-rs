use super::*;

use super::acceleration::*;
use super::enums::*;

use neo_storage::persistence::read_cache::ReadCacheStatsSnapshot;
use neo_storage::persistence::store::StoreAccelerationStats;
use neo_storage::persistence::write_batch_buffer::WriteBatchStatsSnapshot;
use neo_system::state_service::StateRootNodeCacheStats;
use neo_system::{
    ExecutionMode, ExecutionProfileSnapshot, FastPathStatsSnapshot, ParallelExecutionSnapshot,
};
use std::time::Duration;

/// Every label key the acceleration surface is allowed to emit.
const LABEL_SCHEMA: &[(&str, &[&str])] = &[
    ("outcome", &["halt", "fault"]),
    (
        "reason",
        &[
            "oversized",
            "budget",
            "engine_state",
            "native_unavailable",
            "participant_kind",
            "fixed_fee_whitelist",
            "instruction_budget",
        ],
    ),
    ("mode", &["canonical", "auto", "verify"]),
    ("component", &["read_cache", "write_buffer"]),
    (
        "phase",
        &["on_persist", "post_persist", "speculative", "serial"],
    ),
    (
        "stage",
        &[
            "update",
            "commit",
            "root_hash",
            "hash",
            "serialization",
            "hash256",
            "node_cache",
            "node_read",
            "node_deserialize",
            "node_encode",
            "node_write",
        ],
    ),
];

fn populated_snapshot() -> AccelerationSnapshot {
    let fast_path = FastPathStatsSnapshot {
        direct_attempts: 11,
        direct_halts: 9,
        direct_faults: 2,
        eligibility_declines: 4,
        decline_engine_state: 1,
        decline_native_unavailable: 0,
        decline_participant_kind: 2,
        decline_fixed_fee_whitelist: 1,
        decline_instruction_budget: 0,
        canonical_fallbacks: 3,
        verification_mismatches: 1,
    };
    let mut profile = ExecutionProfileSnapshot {
        enabled: true,
        mpt_update: Duration::from_millis(1500),
        mpt_hash: Duration::from_millis(250),
        mpt_hash256: Duration::from_micros(500),
        on_persist: Duration::from_millis(2000),
        post_persist: Duration::from_millis(500),
        ..ExecutionProfileSnapshot::default()
    };
    profile.empty_blocks.on_persist = Duration::from_millis(250);
    profile.empty_blocks.post_persist = Duration::from_millis(50);
    let acceleration = StoreAccelerationStats {
        read_cache: Some(ReadCacheStatsSnapshot {
            hits: 100,
            misses: 20,
            evictions: 7,
            prefetches: 30,
            prefetch_hits: 25,
            inserts: 90,
            current_entries: 42,
            current_bytes: 4096,
            rejected_oversized: 5,
            rejected_budget: 2,
            prefetch_stale_skips: 6,
            bloom_filter_checks: 40,
            bloom_filter_negatives: 12,
        }),
        write_buffer: Some(WriteBatchStatsSnapshot {
            batches_flushed: 8,
            operations_written: 800,
            bytes_written: 65536,
            total_flush_duration_ms: 4000,
            flush_timeouts: 1,
            pending_operations: 12,
            pending_bytes: 2048,
        }),
    };
    let state_root = StateRootNodeCacheStats {
        enabled: true,
        capacity: 65536,
        entries: 512,
        hits: 64,
        misses: 16,
        hit_rate_percent: 80.0,
        warm_root_nodes: 300,
        warm_root_estimated_bytes: 98304,
    };
    AccelerationSnapshot::capture(
        fast_path,
        ParallelExecutionSnapshot::default(),
        ExecutionMode::Auto,
        &profile,
        Some(&acceleration),
        Some(state_root),
    )
}

/// Collects `(metric_name, label_key, label_value)` for every labelled sample.
fn labelled_samples(text: &str) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    for line in text.lines() {
        if line.starts_with('#') || !line.contains('{') {
            continue;
        }
        let (name, rest) = line.split_once('{').expect("labelled sample");
        let (labels, _) = rest.split_once('}').expect("closed label set");
        for pair in labels.split(',') {
            let pair = pair.trim();
            if pair.is_empty() {
                continue;
            }
            let (key, value) = pair.split_once('=').expect("key=value label");
            found.push((
                name.to_string(),
                key.to_string(),
                value.trim_matches('"').to_string(),
            ));
        }
    }
    found
}

fn value_of(text: &str, sample_line: &str) -> f64 {
    text.lines()
        .find(|line| line.starts_with(sample_line))
        .unwrap_or_else(|| panic!("missing sample `{sample_line}`"))
        .rsplit_once(' ')
        .expect("sample has a value")
        .1
        .parse()
        .expect("numeric sample value")
}

#[test]
fn telemetry_is_accessible() {
    let _ = telemetry();
}

#[test]
fn update_metrics_exports_prometheus_format() {
    update_node_metrics(100, 100, 100, 50, 10, 5);
    let exported = gather_prometheus();
    let text = String::from_utf8(exported).unwrap();

    assert!(text.contains("neo_block_height"));
    assert!(text.contains("neo_mempool_verified"));
    assert!(text.contains("100"));
}

#[test]
fn storage_metrics_work() {
    const BYTES_PER_GB: u64 = 1024 * 1024 * 1024;
    update_storage_metrics(50 * BYTES_PER_GB, 100 * BYTES_PER_GB);
    let exported = gather_prometheus();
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
        "neo_storage_read_cache_hits_total",
        "neo_storage_read_cache_misses_total",
        "neo_storage_read_cache_evictions_total",
        "neo_storage_read_cache_admissions_total",
        "neo_storage_read_cache_rejected_total",
        "neo_storage_read_cache_prefetches_total",
        "neo_storage_read_cache_prefetch_hits_total",
        "neo_storage_read_cache_prefetch_stale_skips_total",
        "neo_storage_read_cache_bloom_checks_total",
        "neo_storage_read_cache_bloom_negatives_total",
        "neo_storage_read_cache_entries",
        "neo_storage_read_cache_bytes",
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

    assert_eq!(value_of(&text, "neo_storage_read_cache_hits_total"), 100.0);
    assert_eq!(value_of(&text, "neo_storage_read_cache_misses_total"), 20.0);
    assert_eq!(
        value_of(&text, "neo_storage_read_cache_evictions_total"),
        7.0
    );
    assert_eq!(
        value_of(&text, "neo_storage_read_cache_admissions_total"),
        90.0
    );
    assert_eq!(
        value_of(
            &text,
            "neo_storage_read_cache_rejected_total{reason=\"oversized\"}"
        ),
        5.0
    );
    assert_eq!(
        value_of(
            &text,
            "neo_storage_read_cache_rejected_total{reason=\"budget\"}"
        ),
        2.0
    );
    assert_eq!(
        value_of(&text, "neo_storage_read_cache_prefetch_stale_skips_total"),
        6.0
    );
    assert_eq!(
        value_of(&text, "neo_storage_read_cache_bloom_checks_total"),
        40.0
    );
    assert_eq!(
        value_of(&text, "neo_storage_read_cache_bloom_negatives_total"),
        12.0
    );
    assert_eq!(value_of(&text, "neo_storage_read_cache_entries"), 42.0);
    assert_eq!(value_of(&text, "neo_storage_read_cache_bytes"), 4096.0);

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

#[test]
fn parallel_counters_export_every_family() {
    let parallel = ParallelExecutionSnapshot {
        speculative_blocks: 3,
        speculative_transactions: 11,
        conflicts: 4,
        reexecutions: 4,
        serial_fallbacks: 2,
        parallel_nanos: 1_500_000_000,
        serial_nanos: 2_000_000_000,
    };
    let snapshot = AccelerationSnapshot::capture(
        FastPathStatsSnapshot::default(),
        parallel,
        ExecutionMode::Auto,
        &ExecutionProfileSnapshot::default(),
        None,
        None,
    );
    let text = snapshot.export_prometheus();

    assert_eq!(
        value_of(&text, "neo_parallel_speculative_blocks_total"),
        3.0
    );
    assert_eq!(
        value_of(&text, "neo_parallel_speculative_transactions_total"),
        11.0
    );
    assert_eq!(value_of(&text, "neo_parallel_conflicts_total"), 4.0);
    assert_eq!(value_of(&text, "neo_parallel_reexecutions_total"), 4.0);
    assert_eq!(value_of(&text, "neo_parallel_serial_fallbacks_total"), 2.0);
    assert_eq!(
        value_of(&text, "neo_parallel_seconds_total{phase=\"speculative\"}"),
        1.5
    );
    assert_eq!(
        value_of(&text, "neo_parallel_seconds_total{phase=\"serial\"}"),
        2.0
    );
}

#[test]
fn mode_family_is_one_hot() {
    let text = populated_snapshot().export_prometheus();
    let mut active = 0.0;
    for mode in ExecutionMode::ALL {
        let value = value_of(
            &text,
            &format!("neo_fast_path_mode{{mode=\"{}\"}}", mode.as_str()),
        );
        assert!(value == 0.0 || value == 1.0, "mode gauge is 0/1");
        active += value;
    }
    assert_eq!(active, 1.0);
    assert_eq!(
        value_of(&text, "neo_fast_path_mode{mode=\"auto\"}"),
        1.0,
        "auto is the configured mode"
    );
}

#[test]
fn absent_components_report_zero_and_disabled() {
    let snapshot = AccelerationSnapshot::capture(
        FastPathStatsSnapshot::default(),
        ParallelExecutionSnapshot::default(),
        ExecutionMode::Canonical,
        &ExecutionProfileSnapshot::default(),
        None,
        None,
    );
    let text = snapshot.export_prometheus();

    assert_eq!(
        value_of(
            &text,
            "neo_storage_acceleration_enabled{component=\"read_cache\"}"
        ),
        0.0
    );
    assert_eq!(
        value_of(
            &text,
            "neo_storage_acceleration_enabled{component=\"write_buffer\"}"
        ),
        0.0
    );
    assert_eq!(value_of(&text, "neo_state_root_node_cache_enabled"), 0.0);
    assert_eq!(value_of(&text, "neo_execution_profiling_enabled"), 0.0);
    assert_eq!(value_of(&text, "neo_storage_read_cache_hits_total"), 0.0);
    assert_eq!(
        value_of(&text, "neo_storage_write_buffer_flushes_total"),
        0.0
    );
    assert_eq!(
        value_of(&text, "neo_mpt_stage_seconds_total{stage=\"hash\"}"),
        0.0
    );
    assert_eq!(
        value_of(&text, "neo_native_hook_seconds_total{phase=\"on_persist\"}"),
        0.0
    );
    assert_eq!(
        value_of(
            &text,
            "neo_native_hook_empty_block_seconds_total{phase=\"post_persist\"}"
        ),
        0.0
    );
}

#[test]
fn present_components_report_enabled() {
    let text = populated_snapshot().export_prometheus();
    for component in ["read_cache", "write_buffer"] {
        assert_eq!(
            value_of(
                &text,
                &format!("neo_storage_acceleration_enabled{{component=\"{component}\"}}")
            ),
            1.0
        );
    }
    assert_eq!(value_of(&text, "neo_state_root_node_cache_enabled"), 1.0);
}

#[test]
fn gather_prometheus_includes_acceleration_families() {
    let _guard = TEST_LOCK.lock();
    update_acceleration_metrics(populated_snapshot());
    let text = String::from_utf8(gather_prometheus()).expect("utf-8 exposition");

    assert!(text.contains("neo_fast_path_direct_attempts_total"));
    assert!(text.contains("neo_block_height"), "node families are kept");
    assert_eq!(acceleration_snapshot().fast_path.direct_attempts, 11);

    update_acceleration_metrics(AccelerationSnapshot::default());
    let cleared = String::from_utf8(gather_prometheus()).expect("utf-8 exposition");
    assert_eq!(
        value_of(&cleared, "neo_fast_path_direct_attempts_total"),
        0.0
    );
}

static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

use std::fs;

// ---- Monitoring assets ------------------------------------------------------
//
// Nothing runs the dashboards and alert rules at build time: a panel that
// queries a metric the node never exports renders "No data" forever, which is
// indistinguishable from a healthy node. Every one of them queried such a
// metric before these guards existed.

const MONITORING_STACKS: &[(&str, &str)] = &[
    ("monitoring", "monitoring/docker-compose.yml"),
    (
        "deployment/mainnet/monitoring",
        "deployment/mainnet/docker-compose.yml",
    ),
];

fn workspace_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn read_workspace_file(relative: &str) -> String {
    fs::read_to_string(workspace_root().join(relative))
        .unwrap_or_else(|err| panic!("read {relative}: {err}"))
        .replace("\r\n", "\n")
}

/// Every file under a workspace directory, as `dir/sub/file.ext`.
fn workspace_files(dir: &str) -> Vec<String> {
    fn walk(root: &std::path::Path, dir: &std::path::Path, out: &mut Vec<String>) {
        let mut entries: Vec<std::path::PathBuf> = fs::read_dir(dir)
            .unwrap_or_else(|err| panic!("read {}: {err}", dir.display()))
            .map(|entry| entry.expect("directory entry").path())
            .collect();
        entries.sort();
        for entry in entries {
            if entry.is_dir() {
                walk(root, &entry, out);
            } else {
                out.push(
                    entry
                        .strip_prefix(root)
                        .expect("file under the workspace")
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
            }
        }
    }
    let root = workspace_root();
    let mut out = Vec::new();
    walk(&root, &root.join(dir), &mut out);
    assert!(!out.is_empty(), "no files under {dir}");
    out
}

/// The first `key: value` of a YAML document, read as text: the provisioning
/// files are tiny and flat, so a line scan is enough to keep them honest.
fn yaml_value(text: &str, key: &str) -> Option<String> {
    text.lines()
        .find_map(|line| {
            let line = line.trim();
            let line = line.strip_prefix("- ").unwrap_or(line);
            line.strip_prefix(key)
                .map(|rest| rest.trim())
                .filter(|rest| !rest.is_empty())
        })
        .map(|rest| rest.trim_matches(|c| c == '\'' || c == '"').to_string())
}

/// The datasource uid of every panel in a dashboard. Built-in entries such as
/// the annotation list point at Grafana's own store and carry no query.
fn datasource_references(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            if let Some(datasource) = map.get("datasource") {
                let uid = match datasource {
                    serde_json::Value::String(name) => Some(name.clone()),
                    serde_json::Value::Object(_) => datasource
                        .get("uid")
                        .and_then(|uid| uid.as_str())
                        .map(str::to_string),
                    serde_json::Value::Null => None,
                    other => panic!("unsupported datasource reference {other}"),
                };
                if let Some(uid) = uid.filter(|uid| uid != "-- Grafana --") {
                    out.push(uid);
                }
            }
            for child in map.values() {
                datasource_references(child, out);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                datasource_references(item, out);
            }
        }
        _ => {}
    }
}

/// The PromQL of a monitoring asset: `"expr"` members in dashboards and
/// `expr:` lines in Prometheus rule files.
fn promql_expressions(relative: &str, text: &str) -> Vec<String> {
    let mut out = Vec::new();
    if relative.ends_with(".json") {
        fn collect(value: &serde_json::Value, out: &mut Vec<String>) {
            match value {
                serde_json::Value::Object(map) => {
                    if let Some(serde_json::Value::String(expr)) = map.get("expr") {
                        out.push(expr.clone());
                    }
                    for child in map.values() {
                        collect(child, out);
                    }
                }
                serde_json::Value::Array(items) => {
                    for item in items {
                        collect(item, out);
                    }
                }
                _ => {}
            }
        }
        let document = serde_json::from_str(text)
            .unwrap_or_else(|err| panic!("{relative} is not valid JSON: {err}"));
        collect(&document, &mut out);
    } else {
        out.extend(yaml_scalars(text, "expr:"));
    }
    out
}

#[test]
fn monitoring_assets_only_reference_exported_metrics() {
    let _guard = TEST_LOCK.lock();
    let exposition = String::from_utf8(gather_prometheus()).expect("utf-8 exposition");
    let families: std::collections::BTreeSet<&str> = exposition
        .lines()
        .filter_map(|line| line.strip_prefix("# TYPE "))
        .map(|rest| rest.split(' ').next().expect("# TYPE <name> <kind>"))
        .collect();

    for (dir, _) in MONITORING_STACKS {
        let assets: Vec<String> = workspace_files(dir)
            .into_iter()
            .filter(|path| {
                [".json", ".yml", ".yaml"]
                    .iter()
                    .any(|ext| path.ends_with(ext))
            })
            .collect();
        let expressions: Vec<(String, String)> = assets
            .iter()
            .flat_map(|path| {
                promql_expressions(path, &read_workspace_file(path))
                    .into_iter()
                    .map(|expr| (path.clone(), expr))
            })
            .collect();
        assert!(
            expressions.len() >= 8,
            "{dir}: only {} PromQL expressions found",
            expressions.len()
        );

        for (path, expr) in &expressions {
            for identifier in expr
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .filter(|token| token.starts_with("neo_"))
            {
                assert!(
                    families.contains(identifier),
                    "{path}: `{expr}` queries {identifier}, which the node never exports"
                );
            }
        }
    }
}

/// Every `key: value` scalar of a YAML document, as text. A block scalar
/// (`key: |`) continues over the more-indented lines that follow.
fn yaml_scalars(text: &str, key: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        let Some(value) = yaml_value(line, key) else {
            continue;
        };
        if value != "|" && value != ">" {
            out.push(value);
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        let mut buffer = Vec::new();
        while let Some(next) = lines
            .next_if(|next| next.trim().is_empty() || next.len() - next.trim_start().len() > indent)
        {
            buffer.push(next.trim().to_string());
        }
        out.push(buffer.join(" "));
    }
    out
}

/// Bind mounts of a compose file as `(source relative to the compose file,
/// container path)`; only the `./path:/container/path:ro` form is used.
fn compose_mounts(compose: &str) -> Vec<(String, String)> {
    compose
        .lines()
        .filter_map(|line| line.trim().strip_prefix("- "))
        .filter_map(|binding| {
            let (source, target) = binding.split_once(':')?;
            let source = source.strip_prefix("./")?;
            let target = target.split(':').next().unwrap_or("");
            Some((source.replace('\\', "/"), target.to_string()))
        })
        .collect()
}

#[test]
fn monitoring_stacks_are_wired_together() {
    for (dir, compose_path) in MONITORING_STACKS {
        let compose = read_workspace_file(compose_path);
        let compose_dir = compose_path
            .rsplit_once('/')
            .map_or(String::new(), |(dir, _)| format!("{dir}/"));
        let mounts = compose_mounts(&compose);
        assert!(mounts.len() >= 4, "{compose_path}: no bind mounts found");
        // A `./source` that does not exist is an empty directory in the container.
        for (source, target) in &mounts {
            let path = workspace_root().join(format!("{compose_dir}{source}"));
            assert!(
                path.exists(),
                "{compose_path}: mounts {source}, which does not exist, at {target}"
            );
        }
        let mounted = |path: &str| {
            mounts
                .iter()
                .any(|(source, _)| path == source || path.starts_with(&format!("{source}/")))
        };

        // Every asset must reach its container.
        for path in workspace_files(dir).into_iter().filter(|path| {
            path != compose_path
                && [".yml", ".yaml", ".json"]
                    .iter()
                    .any(|ext| path.ends_with(ext))
        }) {
            let relative = path
                .strip_prefix(compose_dir.as_str())
                .unwrap_or(path.as_str());
            assert!(mounted(relative), "{compose_path} never mounts {path}");
        }

        // Dashboards reference the provisioned datasource by uid, and a provider
        // with a mounted path serves them.
        let datasources = workspace_files(dir)
            .into_iter()
            .find(|path| read_workspace_file(path).contains("datasources:"))
            .unwrap_or_else(|| panic!("{dir}: no Grafana datasource provisioning"));
        let uid = yaml_value(&read_workspace_file(&datasources), "uid:")
            .unwrap_or_else(|| panic!("{datasources}: the datasource needs a stable uid"));
        assert_eq!(
            uid, "prometheus",
            "{datasources}: the dashboards reference uid `prometheus`"
        );

        let dashboards: Vec<String> = workspace_files(dir)
            .into_iter()
            .filter(|path| path.ends_with(".json"))
            .collect();
        assert!(!dashboards.is_empty(), "{dir}: no dashboards");
        let mut references = Vec::new();
        for path in &dashboards {
            let document: serde_json::Value = serde_json::from_str(&read_workspace_file(path))
                .unwrap_or_else(|err| panic!("{path}: {err}"));
            datasource_references(&document, &mut references);
        }
        assert!(
            references.len() >= 8,
            "{dir}: only {} panels reference a datasource",
            references.len()
        );
        assert!(
            references.iter().all(|reference| *reference == uid),
            "{dir}: every panel must use the `{uid}` datasource, found {references:?}"
        );

        let provider = workspace_files(dir)
            .into_iter()
            .find(|path| read_workspace_file(path).contains("providers:"))
            .unwrap_or_else(|| panic!("{dir}: no Grafana dashboard provider"));
        let served_from = yaml_value(&read_workspace_file(&provider), "path:")
            .unwrap_or_else(|| panic!("{provider}: no path:"))
            .to_string();
        let serves_dashboards = mounts.iter().any(|(source, target)| {
            if *target != served_from && !target.starts_with(&format!("{served_from}/")) {
                return false;
            }
            let source = format!("{compose_dir}{source}");
            dashboards
                .iter()
                .any(|path| *path == source || path.starts_with(&format!("{source}/")))
        });
        assert!(
            serves_dashboards,
            "{compose_path}: nothing mounts the dashboards at {served_from} (see {provider})"
        );

        // The Prometheus container cannot reach the node through its own
        // loopback interface, and Prometheus 3 removed the web console flags.
        let prometheus_config: Vec<String> = workspace_files(dir)
            .into_iter()
            .filter(|path| read_workspace_file(path).contains("scrape_configs:"))
            .collect();
        assert_eq!(prometheus_config.len(), 1, "{dir}: one Prometheus config");
        let node_job = read_workspace_file(&prometheus_config[0])
            .split("job_name:")
            .find(|section| section.contains("neo-node"))
            .map(str::to_string)
            .unwrap_or_else(|| panic!("{}: no neo-node job", prometheus_config[0]));
        assert!(
            !node_job.contains("localhost"),
            "{}: the neo-node job scrapes localhost inside the Prometheus container",
            prometheus_config[0]
        );
        assert!(
            !compose.contains("--web.console"),
            "{compose_path}: --web.console.* was removed in Prometheus 3"
        );
        for line in compose
            .lines()
            .filter(|line| line.contains("GF_SECURITY_ADMIN_PASSWORD="))
        {
            assert!(
                line.contains(":?"),
                "{compose_path}: the Grafana password must come from the environment: {line}"
            );
        }
    }
}

/// The inline code spans of a Markdown document, fenced blocks excluded.
fn inline_code_spans(markdown: &str) -> Vec<String> {
    let mut prose = String::new();
    let mut fenced = false;
    for line in markdown.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if !fenced {
            prose.push_str(line);
            prose.push('\n');
        }
    }
    prose
        .split('`')
        .skip(1)
        .step_by(2)
        .map(str::to_string)
        .collect()
}

/// Every `neo_*` family `docs/METRICS.md` names, with a `{a,b}` group expanded
/// into one family per option. Label sets are documented in the table column,
/// never as a brace suffix, so every brace group is a family group.
fn documented_families(markdown: &str) -> std::collections::BTreeSet<String> {
    let mut names = std::collections::BTreeSet::new();
    for span in inline_code_spans(markdown) {
        let Some(rest) = span.strip_prefix("neo_") else {
            continue;
        };
        if !rest
            .chars()
            .all(|c| c.is_ascii_lowercase() || "_{},".contains(c))
        {
            continue;
        }
        let group = rest
            .split_once('{')
            .and_then(|(prefix, group)| Some((prefix, group.split_once('}')?)))
            .map(|(prefix, (options, suffix))| {
                options
                    .split(',')
                    .map(|option| format!("neo_{prefix}{option}{suffix}"))
                    .collect::<Vec<_>>()
            });
        match group {
            Some(expanded) => names.extend(expanded),
            None => {
                names.insert(format!("neo_{rest}"));
            }
        }
    }
    names
}

#[test]
fn metrics_documentation_matches_the_exposition() {
    let _guard = TEST_LOCK.lock();
    let exposition = String::from_utf8(gather_prometheus()).expect("utf-8 exposition");
    let families: std::collections::BTreeSet<String> = exposition
        .lines()
        .filter_map(|line| line.strip_prefix("# TYPE "))
        .map(|rest| {
            rest.split(' ')
                .next()
                .expect("# TYPE <name> <kind>")
                .to_string()
        })
        .collect();
    let documented = documented_families(&read_workspace_file("docs/METRICS.md"));
    assert!(
        documented.len() >= 50,
        "docs/METRICS.md names only {} families",
        documented.len()
    );

    for name in &documented {
        assert!(
            families.contains(name),
            "docs/METRICS.md documents `{name}`, which the node never exports"
        );
    }
    for name in &families {
        assert!(
            documented.contains(name),
            "docs/METRICS.md does not document `{name}`"
        );
    }
}
