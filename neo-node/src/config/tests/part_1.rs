#![allow(dead_code, unused_imports)]

use super::super::*;
use super::*;
use crate::test_support::{read_workspace_file, workspace_root};
use neo_protocol::ProtocolSettings;
use std::sync::Mutex;
use std::{env, fs};
use tempfile::TempDir;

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
        "neo_mainnet_node.toml",
        "neo_production_node.toml",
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
        (
            "neo",
            "change-me-mainnet-rpc-password",
            "placeholder CHANGE_ME",
        ),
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

#[test]
fn rpc_fractional_gas_settings_preserve_datoshi_precision() {
    let _guard = ENV_LOCK.lock().expect("env lock");
    let plugins_dir = tempfile::tempdir().expect("tempdir");
    set_env_var("NEO_PLUGINS_DIR", plugins_dir.path().display().to_string());

    let cfg: NodeConfig = toml::from_str(
        r#"
        [rpc]
        enabled = true
        max_gas_invoke = 1.5
        max_fee = 0.05
        "#,
    )
    .expect("config should parse");

    let settings_path = cfg
        .write_rpc_server_plugin_config(&ProtocolSettings::mainnet())
        .expect("config should write")
        .expect("rpc enabled returns path");
    let json = fs::read_to_string(settings_path).expect("read RpcServer config");
    let root: serde_json::Value = serde_json::from_str(&json).expect("parse RpcServer JSON");
    let server_val = root
        .pointer("/PluginConfiguration/Servers/0")
        .expect("server object present")
        .clone();
    let server: neo_rpc::server::RpcServerConfig =
        serde_json::from_value(server_val).expect("deserialize RpcServerConfig");
    assert_eq!(server.max_gas_invoke, 150_000_000);
    assert_eq!(server.max_fee, 5_000_000);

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
    let cfg: NodeConfig = toml::from_str(include_str!("../../../../neo_mainnet_node.toml"))
        .expect("mainnet config should parse");
    assert_eq!(cfg.network.network_type.as_deref(), Some("MainNet"));
}

#[test]
fn bundled_testnet_config_parses() {
    let cfg: NodeConfig = toml::from_str(include_str!("../../../../neo_testnet_node.toml"))
        .expect("testnet config should parse");
    assert_eq!(cfg.network.network_type.as_deref(), Some("TestNet"));
}

#[test]
fn bundled_production_config_parses() {
    toml::from_str::<NodeConfig>(include_str!("../../../../neo_production_node.toml"))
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
