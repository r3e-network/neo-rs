#![allow(dead_code, unused_imports)]

use super::super::*;
use super::*;
use crate::test_support::{read_workspace_file, workspace_root};
use neo_protocol::ProtocolSettings;
use std::sync::Mutex;
use std::{env, fs};
use tempfile::TempDir;

/// Explicitly disabling the section behaves exactly like leaving it out.
#[test]
fn storage_prefetch_explicitly_disabled_is_inert() {
    let cfg: NodeConfig = toml::from_str(
        r#"
        [storage]
        path = "Data_Test"

        [storage.prefetch]
        enabled = false
        count = 16
        confidence_threshold = 90
        "#,
    )
    .expect("disabled prefetch table should parse");

    let prefetch = cfg.storage_prefetch();
    assert!(!prefetch.enabled);
    assert!(!prefetch.is_active());
    // The tuning values are still readable so an operator can stage a rollout.
    assert_eq!(prefetch.count, 16);
    assert_eq!(prefetch.confidence_threshold, 90);
}

/// The production opt-in form parses into the storage configuration verbatim.
#[test]
fn storage_prefetch_section_parses_production_values() {
    let cfg: NodeConfig = toml::from_str(
        r#"
        [storage]
        path = "Data_Test"

        [storage.prefetch]
        enabled = true
        count = 12
        confidence_threshold = 75
        min_observations = 6

        [storage.prefetch.limits]
        max_scan_keys = 96
        max_admit_keys = 10
        max_admit_bytes = 131072
        "#,
    )
    .expect("opt-in prefetch table should parse");

    let prefetch = cfg.storage_prefetch();
    assert!(prefetch.enabled);
    assert!(prefetch.is_active());
    assert!(cfg.storage_prefetch_is_effective());
    assert_eq!(prefetch.count, 12);
    assert_eq!(prefetch.confidence_threshold, 75);
    assert_eq!(prefetch.min_observations, 6);
    assert_eq!(prefetch.limits.max_scan_keys, 96);
    assert_eq!(prefetch.limits.max_admit_keys, 10);
    assert_eq!(prefetch.limits.max_admit_bytes, 131_072);
}

/// Unset keys inside an enabled section fall back to the documented defaults.
#[test]
fn storage_prefetch_enabled_without_tuning_uses_defaults() {
    let cfg: NodeConfig = toml::from_str(
        r#"
        [storage.prefetch]
        enabled = true
        "#,
    )
    .expect("minimal prefetch table should parse");

    let prefetch = cfg.storage_prefetch();
    let defaults = neo_storage::persistence::data_cache::PrefetchConfig::default();
    assert!(prefetch.enabled);
    assert!(prefetch.is_active());
    assert_eq!(prefetch.count, defaults.count);
    assert_eq!(prefetch.confidence_threshold, defaults.confidence_threshold);
    assert_eq!(prefetch.min_observations, defaults.min_observations);
    assert_eq!(prefetch.limits, defaults.limits);
}

/// Operator ceilings are clamped into the storage crate's hard bounds.
#[test]
fn storage_prefetch_limits_are_clamped() {
    use neo_storage::persistence::data_cache::PrefetchLimits;

    let cfg: NodeConfig = toml::from_str(
        r#"
        [storage.prefetch]
        enabled = true

        [storage.prefetch.limits]
        max_scan_keys = 1000000
        max_admit_keys = 1000000
        max_admit_bytes = 1000000000
        "#,
    )
    .expect("oversized prefetch limits should still parse");

    let prefetch = cfg.storage_prefetch();
    assert_eq!(
        prefetch.limits.max_scan_keys,
        PrefetchLimits::CEILING_SCAN_KEYS
    );
    assert_eq!(
        prefetch.limits.max_admit_keys,
        PrefetchLimits::CEILING_ADMIT_KEYS
    );
    assert_eq!(
        prefetch.limits.max_admit_bytes,
        PrefetchLimits::CEILING_ADMIT_BYTES
    );
}

/// A zero ceiling switches the feature off instead of enabling an empty scan.
#[test]
fn storage_prefetch_zero_ceiling_is_not_active() {
    let cfg: NodeConfig = toml::from_str(
        r#"
        [storage.prefetch]
        enabled = true
        count = 0
        "#,
    )
    .expect("zero count should parse");

    assert!(cfg.storage_prefetch().enabled);
    assert!(!cfg.storage_prefetch_is_effective());
}

/// Unknown keys inside the prefetch table are rejected, like every other section.
#[test]
fn storage_prefetch_rejects_unknown_fields() {
    let err = toml::from_str::<NodeConfig>(
        r#"
        [storage.prefetch]
        enabled = true
        magic = 1
        "#,
    )
    .expect_err("unknown prefetch field should be rejected");
    let msg = err.to_string().to_ascii_lowercase();
    assert!(msg.contains("unknown"), "unexpected error message: {msg}");
}

/// The bundled templates must keep parsing and must not switch prefetch on.
#[test]
fn bundled_configs_keep_prefetch_disabled() {
    for (name, contents) in [
        ("mainnet", include_str!("../../../../neo_mainnet_node.toml")),
        ("testnet", include_str!("../../../../neo_testnet_node.toml")),
        (
            "production",
            include_str!("../../../../neo_production_node.toml"),
        ),
    ] {
        let cfg: NodeConfig = toml::from_str(contents)
            .unwrap_or_else(|err| panic!("{name} config should parse: {err}"));
        assert!(
            !cfg.storage_prefetch().enabled,
            "{name} template must ship with prefetch disabled"
        );
    }
}

/// An unset `row_cache_size` keeps deriving the row cache from the block cache.
#[test]
fn storage_row_cache_absent_keeps_derived_default() {
    let cfg: NodeConfig = toml::from_str(
        r#"
        [storage]
        path = "Data_Test"
        cache_size = 1024
        "#,
    )
    .expect("storage table without row_cache_size should parse");

    let storage = cfg.storage_config();
    assert_eq!(storage.cache_size, Some(1024 * MIB));
    assert_eq!(
        storage.row_cache_size_bytes, None,
        "an absent knob must keep the derived row cache"
    );
}

/// `row_cache_size = 0` is the documented way to disable the row cache.
#[test]
fn storage_row_cache_zero_disables_the_cache() {
    let cfg: NodeConfig = toml::from_str(
        r#"
        [storage]
        row_cache_size = 0
        "#,
    )
    .expect("a zero row cache should parse");

    assert_eq!(cfg.storage_config().row_cache_size_bytes, Some(0));
}

/// An explicit size is converted from MiB and forwarded verbatim.
#[test]
fn storage_row_cache_explicit_size_is_forwarded_in_bytes() {
    let cfg: NodeConfig = toml::from_str(
        r#"
        [storage]
        row_cache_size = 256
        "#,
    )
    .expect("an explicit row cache should parse");

    assert_eq!(cfg.storage_config().row_cache_size_bytes, Some(256 * MIB));
}

/// The Neo CLI spelling is accepted as an alias, like every other storage key.
#[test]
fn storage_row_cache_accepts_pascal_case_alias() {
    let cfg: NodeConfig = toml::from_str(
        r#"
        [storage]
        RowCacheSize = 384
        "#,
    )
    .expect("the PascalCase alias should parse");

    assert_eq!(cfg.storage_config().row_cache_size_bytes, Some(384 * MIB));
}

/// A misspelled key must still fail closed instead of being silently ignored.
#[test]
fn storage_rejects_unknown_row_cache_field() {
    let err = toml::from_str::<NodeConfig>(
        r#"
        [storage]
        row_cache_sizes = 256
        "#,
    )
    .expect_err("a misspelled row cache key should be rejected");
    let msg = err.to_string().to_ascii_lowercase();
    assert!(msg.contains("unknown"), "unexpected error message: {msg}");
}

/// Better Stack forwarding defaults are safe: off, standard endpoint, and
/// no secret field exists in the schema.
#[test]
fn betterstack_section_defaults_are_safe() {
    let default = BetterStackSection::default();
    assert!(!default.enabled);
    assert_eq!(default.source_token_env, "NEO_BETTERSTACK_TOKEN");
    assert_eq!(default.endpoint, "https://in.logbetterstack.com/");
    assert_eq!(default.level, "info");
    assert_eq!(default.batch_size, 256);
    assert_eq!(default.flush_interval_ms, 2_000);
    assert_eq!(default.max_queue, 10_000);
    assert!(default.dashboard_url.is_none());
}

/// A fully-specified `[telemetry.betterstack]` table parses, and the section
/// stays optional (absent telemetry keeps the defaults).
#[test]
fn betterstack_section_parses_and_is_optional() {
    let cfg: NodeConfig = toml::from_str(
        r#"
        [telemetry.betterstack]
        enabled = true
        source_token_env = "NEO_MY_BS_TOKEN"
        endpoint = "https://in.logbetterstack.example/"
        level = "warn"
        batch_size = 64
        flush_interval_ms = 500
        max_queue = 128
        dashboard_url = "https://app.betterstack.example/team/1/logs"
        "#,
    )
    .expect("betterstack section should parse");

    let section = cfg
        .telemetry
        .and_then(|telemetry| telemetry.betterstack)
        .expect("betterstack section present");
    assert!(section.enabled);
    assert_eq!(section.source_token_env, "NEO_MY_BS_TOKEN");
    assert_eq!(section.level, "warn");
    assert_eq!(section.batch_size, 64);
    assert_eq!(
        section.dashboard_url.as_deref(),
        Some("https://app.betterstack.example/team/1/logs")
    );

    let without_telemetry: NodeConfig = toml::from_str(
        r#"[network]
network_type = "TestNet""#,
    )
    .expect("config without telemetry parses");
    assert!(without_telemetry.telemetry.is_none());
}

/// A secret-looking field must fail closed: the token only ever comes from
/// the environment.
#[test]
fn betterstack_rejects_unknown_fields() {
    let err = toml::from_str::<NodeConfig>(
        r#"
        [telemetry.betterstack]
        source_token = "leaked-secret"
        "#,
    )
    .expect_err("a secret field must not exist in the schema");
    let msg = err.to_string().to_ascii_lowercase();
    assert!(msg.contains("unknown"), "unexpected error message: {msg}");
}

#[test]
fn dockerfiles_copy_every_workspace_member() {
    // `scripts/` holds the container entrypoint, not a crate.
    let mut expected: std::collections::BTreeSet<String> = workspace_members()
        .iter()
        .map(|member| member.split('/').next().unwrap_or(member).to_string())
        .collect();
    expected.insert("scripts".to_string());

    for dockerfile in ["Dockerfile", "deployment/mainnet/Dockerfile"] {
        let copied = copied_directories(&read_workspace_file(dockerfile));
        assert_eq!(
            copied, expected,
            "{dockerfile}: copied directories must match the workspace members"
        );
        for dir in &copied {
            assert!(
                workspace_root().join(dir).is_dir(),
                "{dockerfile} copies {dir}/, which does not exist"
            );
        }
    }
}

#[test]
fn dockerfiles_match_the_pinned_toolchain() {
    let channel = read_workspace_file("rust-toolchain.toml")
        .lines()
        .filter_map(|line| line.trim().strip_prefix("channel = "))
        .next()
        .unwrap_or_else(|| panic!("no channel in rust-toolchain.toml"))
        .trim_matches('"')
        .to_string();
    assert!(
        channel.split('.').count() == 3,
        "rust-toolchain.toml must pin an exact version, found {channel}"
    );

    for dockerfile in ["Dockerfile", "deployment/mainnet/Dockerfile"] {
        let text = read_workspace_file(dockerfile);
        let bases: Vec<&str> = text
            .lines()
            .filter(|line| line.trim_start().starts_with("FROM "))
            .map(|line| line.split_whitespace().nth(1).expect("FROM <image>"))
            .collect();
        assert!(bases.len() >= 2, "{dockerfile}: builder and runtime stages");
        assert_eq!(
            bases[0],
            format!("rust:{channel}-bookworm"),
            "{dockerfile}: the builder must use the pinned toolchain"
        );
        let distro = bases[0].rsplit('-').next().expect("builder distro");
        assert!(
            bases[1..]
                .iter()
                .any(|base| *base == format!("debian:{distro}-slim")),
            "{dockerfile}: the runtime must run on the builder's distro ({distro}), found {}",
            bases[1..].join(", ")
        );
    }
}

#[test]
fn deployment_image_shares_the_root_build() {
    // deployment/mainnet/Dockerfile documents that its builder stage is
    // instruction-for-instruction the root one, so one cached compile serves
    // both images.
    assert_eq!(
        builder_stage(&read_workspace_file("Dockerfile")),
        builder_stage(&read_workspace_file("deployment/mainnet/Dockerfile")),
        "builder stages drifted apart"
    );
}

#[test]
fn docker_profile_only_changes_container_settings() {
    let parse = |name: &str| {
        let mut flat = std::collections::BTreeMap::new();
        flatten_toml(
            &read_workspace_file(name)
                .parse::<toml::Value>()
                .unwrap_or_else(|err| panic!("{name}: {err}")),
            "",
            &mut flat,
        );
        flat
    };
    let production = parse("deployment/mainnet/config/mainnet-production.toml");
    let docker = parse("deployment/mainnet/config/mainnet-docker.toml");

    let mut changed: Vec<String> = production
        .keys()
        .chain(docker.keys())
        .filter(|key| production.get(*key) != docker.get(*key))
        .cloned()
        .collect();
    changed.sort();
    changed.dedup();

    assert_eq!(
        changed,
        [
            "logging.console_output",
            "logging.file_enabled",
            "logging.file_path",
            "logging.max_file_size",
            "logging.max_files",
            "rpc.bind_address",
            "telemetry.metrics.bind_address",
        ],
        "mainnet-docker.toml must stay a copy of mainnet-production.toml"
    );
    assert_eq!(docker["rpc.bind_address"], "\"0.0.0.0\"");
    assert_eq!(docker["telemetry.metrics.bind_address"], "\"0.0.0.0\"");
}

#[test]
fn validate_config_rejects_invalid_rpc_bind_address_and_accepts_bracketed_ipv6() {
    let settings = neo_protocol::ProtocolSettings::default();
    let mut cfg = NodeConfig::default();
    cfg.rpc.bind_address = Some("[::]".to_string());
    crate::startup::validate_node_config(&cfg, None, None, &settings, false)
        .expect("bracketed wildcard IPv6 should normalize and validate");

    cfg.rpc.bind_address = Some("not-an-ip".to_string());
    let err = crate::startup::validate_node_config(&cfg, None, None, &settings, false)
        .expect_err("invalid rpc.bind_address must fail validation");
    assert!(err.to_string().contains("Invalid rpc.bind_address"));
}

#[test]
fn validate_node_config_with_wallet_accepts_cli_wallet_for_consensus_autostart() {
    let settings = neo_protocol::ProtocolSettings::default();
    let cfg: NodeConfig =
        toml::from_str("[dbft]\nenabled = true\nauto_start = true").expect("parse dbft config");

    assert!(
        crate::startup::validate_node_config(&cfg, None, None, &settings, false).is_err(),
        "consensus auto-start without UnlockWallet path or CLI wallet flags must fail"
    );
    crate::startup::validate_node_config_with_wallet(&cfg, None, None, &settings, false, true)
        .expect("CLI --wallet / --hsm / --tee must satisfy consensus auto-start validation");
}

#[test]
fn disabled_dbft_or_oracle_autostart_passes_while_enabled_consensus_checks_wallet() {
    let settings = neo_protocol::ProtocolSettings::default();
    let disabled_cfg: NodeConfig = toml::from_str(
        "[dbft]\nenabled = false\nauto_start = true\n[oracle_service]\nenabled = false\nauto_start = true",
    )
    .expect("parse disabled sections");
    crate::startup::validate_node_config(&disabled_cfg, None, None, &settings, false)
        .expect("disabled dbft/oracle with auto_start=true must not require a wallet");

    let consensus_cfg: NodeConfig =
        toml::from_str("[consensus]\nenabled = true\nauto_start = true")
            .expect("parse consensus config");
    assert!(
        crate::startup::validate_node_config(&consensus_cfg, None, None, &settings, false).is_err(),
        "enabled consensus with auto_start=true must require a wallet"
    );
    crate::startup::validate_node_config_with_wallet(
        &consensus_cfg,
        None,
        None,
        &settings,
        false,
        true,
    )
    .expect("CLI wallet satisfies [consensus] auto_start");
}

#[test]
fn inactive_unlock_wallet_path_does_not_satisfy_consensus_autostart() {
    let settings = neo_protocol::ProtocolSettings::default();
    let cfg: NodeConfig = toml::from_str(
        "[dbft]\nenabled = true\nauto_start = true\n[unlock_wallet]\npath = \"wallet.json\"\nis_active = false",
    )
    .expect("parse inactive wallet config");
    assert!(
        crate::startup::validate_node_config(&cfg, None, None, &settings, false).is_err(),
        "inactive unlock_wallet with a non-empty path must not satisfy dbft auto_start"
    );
}
