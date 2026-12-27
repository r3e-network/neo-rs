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
            "neo_storage_acceleration_enabled{component=\"write_buffer\"}"
        ),
        0.0
    );
    assert_eq!(value_of(&text, "neo_state_root_node_cache_enabled"), 0.0);
    assert_eq!(value_of(&text, "neo_execution_profiling_enabled"), 0.0);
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
    assert_eq!(
        value_of(
            &text,
            "neo_storage_acceleration_enabled{component=\"write_buffer\"}"
        ),
        1.0
    );
    assert_eq!(value_of(&text, "neo_state_root_node_cache_enabled"), 1.0);
}

#[test]
fn gather_prometheus_includes_acceleration_families() {
    let _guard = TEST_LOCK.lock();
    update_acceleration_metrics(populated_snapshot());
    let text = String::from_utf8(gather_prometheus(&Weak::new())).expect("utf-8 exposition");

    assert!(text.contains("neo_fast_path_direct_attempts_total"));
    assert!(text.contains("neo_block_height"), "node families are kept");
    assert_eq!(acceleration_snapshot().fast_path.direct_attempts, 11);

    update_acceleration_metrics(AccelerationSnapshot::default());
    let cleared = String::from_utf8(gather_prometheus(&Weak::new())).expect("utf-8 exposition");
    assert_eq!(
        value_of(&cleared, "neo_fast_path_direct_attempts_total"),
        0.0
    );
}

#[test]
fn witness_worker_metrics_are_unlabelled_and_keep_millisecond_precision() {
    use neo_execution::ledger::validation::transaction_workers::WorkerStatus;

    let busy = WorkerStatus {
        capacity: 4,
        in_flight: 3,
        overdue: 2,
        oldest_overdue_ms: 30_001,
        deferred_total: 17,
    };
    let recovered = WorkerStatus {
        capacity: 4,
        deferred_total: 17,
        ..Default::default()
    };
    let fields = [
        ("capacity", "gauge"),
        ("in_flight", "gauge"),
        ("overdue", "gauge"),
        ("oldest_overdue_seconds", "gauge"),
        ("deferred_total", "counter"),
    ];
    let active = ["4", "3", "2", "30.001", "17"];
    let idle = ["4", "0", "0", "0", "17"];
    let empty = WorkerStatus::default();
    let families = ["neo_witness_worker", "neo_trial_worker"];
    for (witness, trial, expected) in [
        (empty, empty, [["0"; 5]; 2]),
        (busy, empty, [active, ["0"; 5]]),
        (recovered, busy, [idle, active]),
        (recovered, recovered, [idle, idle]),
    ] {
        let mut text = String::new();
        super::super::prometheus::write_worker_metrics(&mut text, &witness, &trial);
        assert!(!text.contains('{'));
        assert_eq!(
            text.lines().filter(|line| !line.starts_with('#')).count(),
            fields.len() * families.len()
        );
        for (family, values) in families.into_iter().zip(expected) {
            for ((field, kind), value) in fields.into_iter().zip(values) {
                let name = format!("{family}_{field}");
                assert!(text.contains(&format!("# TYPE {name} {kind}\n{name} {value}\n")));
            }
        }
    }

    let text = String::from_utf8(gather_prometheus(&Weak::new())).unwrap();
    for family in families {
        for (field, _) in fields {
            let prefix = format!("{family}_{field} ");
            assert_eq!(
                text.lines()
                    .filter(|line| line.starts_with(&prefix))
                    .count(),
                1
            );
        }
    }
}

#[test]
fn block_vm_metrics_expose_only_unlabelled_activity_and_preserve_milliseconds() {
    for (oldest_ms, seconds) in [(29_999, "29.999"), (30_000, "30"), (30_001, "30.001")] {
        let activity = neo_system::BlockVmActivity {
            tracked: 2,
            oldest_ms,
            untracked_total: u64::MAX,
            slow_total: 17,
            oldest_block: (oldest_ms >= 30_000).then_some(987_654),
            oldest_txid: (oldest_ms >= 30_000).then(|| "tx-must-remain-private".into()),
        };
        let mut text = String::new();
        super::super::prometheus::write_block_vm_metrics(&mut text, &activity);
        assert!(!text.contains(['{', '}']));
        assert!(!text.contains("987654") && !text.contains("tx-must-remain-private"));
        assert_eq!(
            text.lines().filter(|line| !line.starts_with('#')).count(),
            4
        );
        for (field, kind, value) in [
            ("tracked", "gauge", "2"),
            ("oldest_seconds", "gauge", seconds),
            ("untracked_total", "counter", "18446744073709551615"),
            ("slow_total", "counter", "17"),
        ] {
            let name = format!("neo_block_vm_{field}");
            assert!(text.contains(&format!("# TYPE {name} {kind}\n{name} {value}\n")));
        }
    }
}

fn monitored_exposition() -> String {
    let stats = Arc::new(neo_system::ExecutionStats::default());
    stats.enable_block_vm_monitor();
    String::from_utf8(gather_prometheus(&Arc::downgrade(&stats))).expect("utf-8 exposition")
}

#[test]
fn monitoring_assets_only_reference_exported_metrics() {
    let _guard = TEST_LOCK.lock();
    let mut exposition = monitored_exposition();
    exposition.push_str(&crate::ops::health::recovery_tests::recovery_exposition());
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
            .clone();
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
            .map_or_else(
                || panic!("{}: no neo-node job", prometheus_config[0]),
                str::to_string,
            );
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

#[test]
fn metrics_documentation_matches_the_exposition() {
    let _guard = TEST_LOCK.lock();
    // Combine the unconditional global exposition with a local Telemetry
    // instance that activates optional MDBX, StateService, and deferred-relay
    // gauges so documentation is checked against every exportable family
    // without mutating process-global state for sibling tests.
    let mut exposition = monitored_exposition();
    let full_tel = Telemetry::new("neo-node", "1.0.0");
    full_tel.update_mdbx_stats(4096, 1024, 112, 87);
    let sample = NodeMetrics {
        block_height: 100,
        local_root_index: Some(100),
        validated_root_index: Some(99),
        deferred_pending: Some(0),
        application_logs_height: Some(100),
        application_logs_errors: Some(0),
        tokens_tracker_height: Some(100),
        tokens_tracker_errors: Some(0),
        tracked_local_txs: 0,
        ..NodeMetrics::default()
    };
    full_tel.publish(sample);
    exposition.push_str(&full_tel.export_prometheus());
    // Role gauges belong to a listener, so exercise the same writer the
    // health handler uses instead of registering synthetic global series.
    let mut role = Vec::new();
    write_role_metrics(
        &mut role,
        crate::config::NodeRole::Oracle,
        true,
        true,
        Some(crate::ops::role::DesignatedWorker {
            worker_running: true,
            service_active: true,
            required_signatures: 1,
            oracle: Some(Default::default()),
            ..Default::default()
        }),
    );
    exposition.push_str(std::str::from_utf8(&role).unwrap());
    exposition.push_str(&crate::ops::health::recovery_tests::recovery_exposition());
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
        documented.len() >= 40,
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
