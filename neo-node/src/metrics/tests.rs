#![allow(dead_code, unused_imports)]
use super::*;

use super::acceleration::*;
use super::enums::*;

use crate::test_support::{read_workspace_file, workspace_root};
use neo_primitives::codec::CacheCountersSnapshot;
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
            counters: CacheCountersSnapshot {
                hits: 100,
                misses: 20,
                evictions: 7,
            },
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

mod part_1;
mod part_2;
