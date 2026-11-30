use super::*;
use crate::test_support::{read_workspace_file, workspace_root};
use neo_protocol::ProtocolSettings;
use std::sync::Mutex;
use std::{env, fs};
use tempfile::TempDir;

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn set_env_var<K: AsRef<std::ffi::OsStr>, V: AsRef<std::ffi::OsStr>>(key: K, value: V) {
    // SAFETY: Tests serialize access around this process-global variable and
    // restore it before releasing the lock.
    #[allow(unused_unsafe)]
    unsafe {
        env::set_var(key, value);
    }
}

fn remove_env_var<K: AsRef<std::ffi::OsStr>>(key: K) {
    // SAFETY: Tests serialize access around this process-global variable and
    // restore it before releasing the lock.
    #[allow(unused_unsafe)]
    unsafe {
        env::remove_var(key);
    }
}

#[test]
fn rejects_unknown_fields_in_known_table() {
    let contents = r#"
        [network]
        network_type = "MainNet"
        unexpected = 1
    "#;
    let err = toml::from_str::<NodeConfig>(contents).expect_err("should reject unknown field");
    let msg = err.to_string().to_ascii_lowercase();
    assert!(
        msg.contains("unknown field") || msg.contains("unknown"),
        "unexpected error message: {msg}"
    );
}

#[test]
fn rejects_unknown_tables() {
    let contents = r#"
        [network]
        network_type = "MainNet"

        [extra]
        foo = "bar"
    "#;
    let err = toml::from_str::<NodeConfig>(contents).expect_err("should reject unknown table");
    let msg = err.to_string().to_ascii_lowercase();
    assert!(
        msg.contains("unknown field") || msg.contains("extra"),
        "unexpected error message: {msg}"
    );
}

#[test]
fn execution_profiling_is_opt_in_and_matches_the_legacy_alias() {
    let default = NodeConfig::default();
    assert_eq!(default.execution.mode, "canonical");
    assert!(!default.execution.profiling);

    let parsed = toml::from_str::<NodeConfig>(
        r#"
        [execution]
        Mode = "verify"
        Profiling = true
    "#,
    )
    .expect("profiling alias parses");
    assert_eq!(parsed.execution.mode, "verify");
    assert!(parsed.execution.profiling);

    let canonical = toml::from_str::<NodeConfig>(
        r#"
        [execution]
        profiling = true
    "#,
    )
    .expect("lowercase key parses");
    assert!(canonical.execution.profiling);
    assert_eq!(canonical.execution.mode, "canonical");
}

#[test]
fn parallel_execution_is_off_by_default_and_matches_the_legacy_alias() {
    let default = NodeConfig::default();
    assert!(!default.execution.parallel_enabled);

    let alias = toml::from_str::<NodeConfig>(
        r#"
        [execution]
        ParallelEnabled = true
    "#,
    )
    .expect("parallel alias parses");
    assert!(alias.execution.parallel_enabled);

    let canonical = toml::from_str::<NodeConfig>(
        r#"
        [execution]
        parallel_enabled = true
    "#,
    )
    .expect("lowercase key parses");
    assert!(canonical.execution.parallel_enabled);
    assert!(!canonical.execution.profiling);
}

#[test]
fn blockchain_block_time_is_milliseconds() {
    let mut config = NodeConfig::default();
    config.blockchain.block_time = Some(15_000);

    let settings = config.protocol_settings();
    assert_eq!(settings.milliseconds_per_block, 15_000);
}

#[test]
fn blockchain_max_transactions_override_applies_to_protocol_settings() {
    let mut config = NodeConfig::default();
    config.network.network_type = Some("TestNet".to_string());
    config.blockchain.max_transactions_per_block = Some(5_000);

    let settings = config.protocol_settings();
    assert_eq!(settings.max_transactions_per_block, 5_000);
}

#[test]
fn mempool_max_transactions_override_applies_to_protocol_settings() {
    let mut config = NodeConfig::default();
    config.network.network_type = Some("MainNet".to_string());
    config.mempool = Some(MempoolSection {
        max_transactions: Some(12_345),
        max_transactions_per_sender: None,
        persistence_path: None,
    });

    let settings = config.protocol_settings();
    assert_eq!(settings.memory_pool_max_transactions, 12_345);
}

#[test]
fn writes_rpc_config_with_restricted_permissions() {
    let _guard = ENV_LOCK.lock().expect("env lock");
    let tmp = TempDir::new().expect("temp dir");
    set_env_var("NEO_PLUGINS_DIR", tmp.path());

    let mut config = NodeConfig::default();
    config.rpc.enabled = true;
    config.rpc.port = Some(12345);

    let settings = ProtocolSettings::mainnet();
    let path = config
        .write_rpc_server_plugin_config(&settings)
        .expect("write rpc config")
        .expect("path returned");

    assert!(
        path.starts_with(tmp.path()),
        "rpc config should be written under NEO_PLUGINS_DIR"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = fs::metadata(&path).expect("metadata");
        assert_eq!(metadata.mode() & 0o777, 0o600);
    }

    let contents = fs::read_to_string(&path).expect("contents");
    assert!(
        contents.contains("\"Servers\""),
        "config should contain Servers array"
    );

    remove_env_var("NEO_PLUGINS_DIR");
}

/// Every profile shipped in the repository must load, and must either pass
/// startup validation or fail it only for the credential placeholder it
/// deliberately ships: the node rejects unknown keys, so one stale table makes a
/// documented deployment path (`deployment/mainnet/scripts/install.sh` uses
/// `mainnet-production.toml`) unusable.
#[test]
fn shipped_profiles_load_and_validate() {
    let root = workspace_root();

    let mut profiles = Vec::new();
    for dir in ["config", "deployment/mainnet/config"] {
        let mut found: Vec<std::path::PathBuf> = fs::read_dir(root.join(dir))
            .unwrap_or_else(|err| panic!("read {dir}: {err}"))
            .map(|entry| entry.expect("directory entry").path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "toml"))
            .collect();
        found.sort();
        assert!(!found.is_empty(), "no profiles found in {dir}");
        profiles.extend(found);
    }
    profiles.extend(
        [
            "neo_mainnet_node.toml",
            "neo_production_node.toml",
            "neo_testnet_node.toml",
        ]
        .map(|name| root.join(name)),
    );
    assert!(
        profiles.len() >= 15,
        "only {} profiles found",
        profiles.len()
    );

    // Deployment templates that deliberately ship the credential placeholder.
    // They must load and fail validation with exactly that one problem, so the
    // node never starts an authenticated RPC server under a known login.
    let credential_templates = [
        "deployment/mainnet/config/mainnet-production.toml",
        "deployment/mainnet/config/mainnet-docker.toml",
    ];

    for path in &profiles {
        let name = path
            .strip_prefix(&root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let cfg = NodeConfig::load(path).unwrap_or_else(|err| panic!("{name} must load: {err:#}"));
        let validated = crate::startup::validate_node_config(
            &cfg,
            cfg.storage_path().as_deref(),
            cfg.storage_backend(),
            &cfg.protocol_settings(),
            false,
        );
        if credential_templates.contains(&name.as_str()) {
            let err =
                validated.expect_err(&format!("{name} ships CHANGE_ME and must not validate"));
            assert!(
                format!("{err:#}").contains("placeholder CHANGE_ME"),
                "{name}: unexpected error: {err:#}"
            );
            continue;
        }
        validated.unwrap_or_else(|err| panic!("{name} must validate: {err:#}"));
    }
}

/// A zero P2P limit is "no limit" to the peer supervisor, and a minimum
/// above the maximum can never be met; both are refused before the node starts.
#[test]
fn p2p_limits_are_validated() {
    let settings = ProtocolSettings::default();
    let problem = |config: &NodeConfig| {
        crate::startup::validate_node_config(config, None, None, &settings, false)
            .map_err(|err| format!("{err:#}"))
    };
    assert!(problem(&NodeConfig::default()).is_ok());

    let mut config = NodeConfig::default();
    config.p2p.max_connections = Some(0);
    assert!(
        problem(&config)
            .unwrap_err()
            .contains("p2p.max_connections must be greater than 0")
    );

    config.p2p.max_connections = Some(10);
    config.p2p.max_connections_per_address = Some(0);
    assert!(
        problem(&config)
            .unwrap_err()
            .contains("p2p.max_connections_per_address must be greater than 0")
    );

    config.p2p.max_connections_per_address = Some(3);
    config.p2p.min_desired_connections = Some(11);
    assert!(
        problem(&config)
            .unwrap_err()
            .contains("p2p.min_desired_connections (11) is greater than")
    );

    // No minimum at all is a deliberate choice of the offline profiles.
    config.p2p.min_desired_connections = Some(0);
    assert!(problem(&config).is_ok());
}

/// The profile `docs/DEPLOYMENT.md` shows under "Configuration Sections" must
/// load and pass startup validation: the node rejects unknown keys, and a
/// reader who copies the sample could not start the node.
#[test]
fn deployment_guide_sample_profile_validates() {
    let root = workspace_root();
    let guide =
        fs::read_to_string(root.join("docs/DEPLOYMENT.md")).expect("read docs/DEPLOYMENT.md");

    let sample = guide
        .split("```toml")
        .skip(1)
        .map(|block| block.split("```").next().unwrap_or(""))
        .find(|block| block.contains("[storage]") && block.contains("[rpc]"))
        .expect("docs/DEPLOYMENT.md no longer shows a complete profile");

    let cfg: NodeConfig = toml::from_str(sample).unwrap_or_else(|err| {
        panic!("the sample profile of docs/DEPLOYMENT.md must load: {err:#}")
    });
    crate::startup::validate_node_config(
        &cfg,
        cfg.storage_path().as_deref(),
        cfg.storage_backend(),
        &cfg.protocol_settings(),
        false,
    )
    .unwrap_or_else(|err| {
        panic!("the sample profile of docs/DEPLOYMENT.md must validate: {err:#}")
    });
}

#[test]
fn rpc_auth_rejects_blank_and_template_credentials() {
    let _guard = ENV_LOCK.lock().expect("env lock");
    let tmp = TempDir::new().expect("temp dir");
    set_env_var("NEO_PLUGINS_DIR", tmp.path());

    let config = |user: &str, pass: &str| {
        toml::from_str::<NodeConfig>(&format!(
            r#"
            [rpc]
            enabled = true
            auth_enabled = true
            rpc_user = "{user}"
            rpc_pass = "{pass}"
            "#
        ))
        .expect("config should parse")
    };
    let settings = ProtocolSettings::mainnet();

    for (user, pass, expected) in [
        ("neo", "", "non-blank"),
        ("", "secret", "non-blank"),
        ("neo", "CHANGE_ME", "placeholder CHANGE_ME"),
        ("neo", " change_me ", "placeholder CHANGE_ME"),
    ] {
        let err = config(user, pass)
            .write_rpc_server_plugin_config(&settings)
            .expect_err("unusable credentials must be refused");
        assert!(
            format!("{err:#}").contains(expected),
            "{user}/{pass:?}: unexpected error: {err:#}"
        );
        let err =
            crate::startup::validate_node_config(&config(user, pass), None, None, &settings, false)
                .expect_err("--check-config must report the same problem");
        assert!(format!("{err:#}").contains(expected));
    }

    // A real credential, and auth switched off with the placeholder still in
    // the file, are both fine.
    config("neo", "s3cret")
        .write_rpc_server_plugin_config(&settings)
        .expect("real credentials are accepted")
        .expect("path returned");
    let mut disabled = config("neo", "CHANGE_ME");
    disabled.rpc.auth_enabled = false;
    crate::startup::validate_node_config(&disabled, None, None, &settings, false)
        .expect("auth off makes the placeholder harmless");

    remove_env_var("NEO_PLUGINS_DIR");
}

/// The `[rpc]` rate-limit keys are forwarded to the RPC server plugin config
/// exactly as written, including `0` (which disables a limiter).
#[test]
fn rpc_rate_limits_reach_the_server_config() {
    let _guard = ENV_LOCK.lock().expect("env lock");
    let tmp = TempDir::new().expect("temp dir");
    set_env_var("NEO_PLUGINS_DIR", tmp.path());

    let server_entry = |config: &NodeConfig| {
        let path = config
            .write_rpc_server_plugin_config(&ProtocolSettings::mainnet())
            .expect("write rpc config")
            .expect("path returned");
        let json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).expect("contents"))
                .expect("valid json");
        json["PluginConfiguration"]["Servers"][0].clone()
    };

    let cfg: NodeConfig = toml::from_str(
        r#"
        [rpc]
        enabled = true
        max_requests_per_second = 0
        rate_limit_burst = 500
        admission_requests_per_second = 40
        admission_burst = 80
        "#,
    )
    .expect("rate limit keys should parse");
    let entry = server_entry(&cfg);
    assert_eq!(entry["max_requests_per_second"], 0);
    assert_eq!(entry["rate_limit_burst"], 500);
    assert_eq!(entry["admission_requests_per_second"], 40);
    assert_eq!(entry["admission_burst"], 80);

    // Unset keys are left out so the RPC server keeps its own defaults.
    let mut defaults = NodeConfig::default();
    defaults.rpc.enabled = true;
    let entry = server_entry(&defaults);
    assert_eq!(entry["enable_cors"], false);
    for key in [
        "max_requests_per_second",
        "rate_limit_burst",
        "admission_requests_per_second",
        "admission_burst",
    ] {
        assert!(entry.get(key).is_none(), "{key} must stay unset");
    }

    remove_env_var("NEO_PLUGINS_DIR");
}

#[test]
fn bundled_mainnet_config_parses() {
    let cfg: NodeConfig = toml::from_str(include_str!("../../../neo_mainnet_node.toml"))
        .expect("mainnet config should parse");
    assert_eq!(cfg.network.network_type.as_deref(), Some("MainNet"));
}

#[test]
fn bundled_testnet_config_parses() {
    let cfg: NodeConfig = toml::from_str(include_str!("../../../neo_testnet_node.toml"))
        .expect("testnet config should parse");
    assert_eq!(cfg.network.network_type.as_deref(), Some("TestNet"));
}

#[test]
fn bundled_production_config_parses() {
    toml::from_str::<NodeConfig>(include_str!("../../../neo_production_node.toml"))
        .expect("production template should parse");
}

// --- [storage.prefetch] ---------------------------------------------------

/// A node config with no `[storage.prefetch]` table must keep prefetching off.
#[test]
fn storage_prefetch_absent_is_disabled() {
    let cfg: NodeConfig = toml::from_str(
        r#"
        [network]
        network_type = "MainNet"

        [storage]
        path = "Data_Test"
        "#,
    )
    .expect("config without a prefetch table should parse");

    let prefetch = cfg.storage_prefetch();
    assert!(!prefetch.enabled, "prefetch must default to off");
    assert!(!prefetch.is_active(), "disabled prefetch must be inert");
    assert!(
        !cfg.storage_prefetch_is_effective(),
        "absent section must not report an effective configuration"
    );
    assert_eq!(
        prefetch,
        neo_storage::persistence::data_cache::PrefetchConfig::default()
    );
}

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
        ("mainnet", include_str!("../../../neo_mainnet_node.toml")),
        ("testnet", include_str!("../../../neo_testnet_node.toml")),
        (
            "production",
            include_str!("../../../neo_production_node.toml"),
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

// --- [storage] row cache --------------------------------------------------

const MIB: usize = 1024 * 1024;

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

// ---- Container images ------------------------------------------------------
//
// The images are only built by the release workflow, so nothing else notices
// when they stop tracking the workspace: the root Dockerfile listed three
// crates that no longer exist and missed thirteen that do.

/// Workspace members as written in Cargo.toml (`tools/validation-diff`, ...).
fn workspace_members() -> Vec<String> {
    let manifest = read_workspace_file("Cargo.toml");
    let mut members = Vec::new();
    let mut in_members = false;
    for line in manifest.lines() {
        let line = line.trim();
        if !in_members {
            in_members = line.starts_with("members") && line.ends_with('[');
            continue;
        }
        if line.starts_with(']') {
            break;
        }
        if let Some(member) = line
            .strip_prefix('"')
            .and_then(|rest| rest.split('"').next())
            .filter(|member| !member.is_empty())
        {
            members.push(member.replace('\\', "/"));
        }
    }
    assert!(members.len() >= 25, "parsed {} members", members.len());
    members
}

/// Directories a Dockerfile copies into the build (`COPY neo-node/ neo-node/`).
/// The last token of a `COPY` line is the destination and is skipped.
fn copied_directories(dockerfile: &str) -> std::collections::BTreeSet<String> {
    dockerfile
        .lines()
        .filter_map(|line| line.trim().strip_prefix("COPY "))
        .filter_map(|line| {
            let tokens: Vec<&str> = line.split_whitespace().collect();
            tokens.split_last().map(|(_, sources)| sources.to_vec())
        })
        .flatten()
        .filter(|token| token.ends_with('/') && !token.starts_with("--"))
        .map(|dir| dir.trim_end_matches('/').to_string())
        .collect()
}

/// The builder stage: from the base image up to and including the compile.
fn builder_stage(dockerfile: &str) -> Vec<&str> {
    let end = dockerfile
        .lines()
        .position(|line| line.starts_with("RUN cargo build"))
        .unwrap_or_else(|| panic!("no cargo build in:\n{dockerfile}"));
    let start = dockerfile
        .lines()
        .position(|line| line.starts_with("FROM "))
        .unwrap_or_else(|| panic!("no FROM in:\n{dockerfile}"));
    dockerfile
        .lines()
        .skip(start)
        .take(end + 1 - start)
        .collect()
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

/// Every leaf of a TOML document as `table.key = value` entries.
fn flatten_toml(
    value: &toml::Value,
    prefix: &str,
    out: &mut std::collections::BTreeMap<String, String>,
) {
    match value {
        toml::Value::Table(table) => {
            for (key, child) in table {
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                flatten_toml(child, &path, out);
            }
        }
        leaf => {
            out.insert(prefix.to_string(), leaf.to_string());
        }
    }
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
