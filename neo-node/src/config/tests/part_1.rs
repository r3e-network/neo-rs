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
    assert_eq!(default.execution.mode, "auto");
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
    assert_eq!(canonical.execution.mode, "auto");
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
        rebroadcast_interval_secs: None,
    });

    let settings = config.protocol_settings();
    assert_eq!(settings.memory_pool_max_transactions, 12_345);
}

#[test]
fn builds_rpc_config_in_memory_without_writing_secrets_to_disk() {
    let _guard = ENV_LOCK.lock().expect("env lock");
    let tmp = TempDir::new().expect("temp dir");
    set_env_var("NEO_PLUGINS_DIR", tmp.path());

    let mut config = NodeConfig::default();
    config.rpc.enabled = true;
    config.rpc.port = Some(12345);
    config.rpc.auth_enabled = true;
    config.rpc.rpc_user = Some("neo".to_string().into());
    config.rpc.rpc_pass = Some("super-secret-rpc-pass".to_string().into());

    let settings = ProtocolSettings::mainnet();
    let value = config
        .build_rpc_server_plugin_config_value(&settings)
        .expect("build rpc config")
        .expect("value returned");

    assert!(
        value.pointer("/PluginConfiguration/Servers/0").is_some(),
        "config should contain Servers array"
    );
    assert!(
        !tmp.path().join("RpcServer.json").exists(),
        "plaintext RpcServer.json must never be written to disk"
    );
    let debug_out = format!("{:?}", config.rpc);
    assert!(
        !debug_out.contains("super-secret-rpc-pass"),
        "RpcSection Debug leaked rpc_pass: {debug_out}"
    );
    assert!(debug_out.contains("[REDACTED]"), "{debug_out}");

    remove_env_var("NEO_PLUGINS_DIR");
}

#[test]
fn rpc_wallet_directory_defaults_under_storage_path() {
    let tmp = TempDir::new().expect("temp dir");
    let storage = tmp.path().join("chain-data");
    std::fs::create_dir_all(&storage).expect("mkdir storage");

    let mut config = NodeConfig::default();
    config.rpc.enabled = true;
    config.storage.path = Some(storage.to_string_lossy().into_owned());

    let value = config
        .build_rpc_server_plugin_config_value(&ProtocolSettings::mainnet())
        .expect("build rpc config")
        .expect("value returned");
    let wallet_dir = value
        .pointer("/PluginConfiguration/Servers/0/wallet_directory")
        .and_then(|v| v.as_str())
        .expect("wallet_directory forwarded");
    let expected = storage.join("wallets");
    assert_eq!(wallet_dir, expected.to_string_lossy());
    assert!(
        !expected.exists(),
        "building settings must keep storage empty"
    );

    config.rpc.wallet_directory = Some(tmp.path().join("custom-wallets").display().to_string());
    let value = config
        .build_rpc_server_plugin_config_value(&ProtocolSettings::mainnet())
        .expect("build rpc config")
        .expect("value returned");
    let wallet_dir = value
        .pointer("/PluginConfiguration/Servers/0/wallet_directory")
        .and_then(|v| v.as_str())
        .expect("explicit wallet_directory");
    assert!(wallet_dir.ends_with("custom-wallets"));
    assert!(!std::path::Path::new(wallet_dir).exists());

    config.rpc.wallet_directory = Some("  ".to_owned());
    let value = config
        .build_rpc_server_plugin_config_value(&ProtocolSettings::mainnet())
        .unwrap()
        .unwrap();
    assert!(
        value
            .pointer("/PluginConfiguration/Servers/0/wallet_directory")
            .is_none()
    );
    assert!(!expected.exists());
}

/// The canonical shipped example configuration and built-in zero-config
/// network profiles must load and pass startup validation with no errors.
#[test]
fn shipped_profiles_load_and_validate() {
    let root = workspace_root();
    let example = root.join("config/config.example.toml");
    let cfg = NodeConfig::load_deployment(None, Some(&example), None, None)
        .unwrap_or_else(|err| panic!("config/config.example.toml must load: {err:#}"));
    crate::startup::validate_node_config(
        &cfg,
        cfg.storage_path().as_deref(),
        cfg.storage_backend(),
        &cfg.protocol_settings(),
        false,
    )
    .unwrap_or_else(|err| panic!("config/config.example.toml must validate: {err:#}"));

    for network in ["mainnet", "testnet"] {
        let profile = NodeConfig::built_in_profile(network)
            .unwrap_or_else(|err| panic!("built-in profile {network} must build: {err:#}"));
        crate::startup::validate_node_config(
            &profile,
            profile.storage_path().as_deref(),
            profile.storage_backend(),
            &profile.protocol_settings(),
            false,
        )
        .unwrap_or_else(|err| panic!("built-in profile {network} must validate: {err:#}"));
        assert_eq!(profile.rpc.bind_address.as_deref(), Some("127.0.0.1"));
        assert_eq!(profile.rpc.max_gas_invoke, Some(50.0));
        assert!(!profile.storage_prefetch_deprecated_enabled());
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
            .build_rpc_server_plugin_config_value(&settings)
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

    // Real credentials are accepted whether or not auth_enabled was flipped.
    let accepted = config("neo", "s3cret")
        .build_rpc_server_plugin_config_value(&settings)
        .expect("real credentials are accepted")
        .expect("value returned");
    assert_eq!(
        accepted["PluginConfiguration"]["Servers"][0]["rpc_user"],
        "neo"
    );

    // Credentials alone enable auth: a leftover CHANGE_ME is never harmless.
    let mut disabled = config("neo", "CHANGE_ME");
    disabled.rpc.auth_enabled = false;
    let err = crate::startup::validate_node_config(&disabled, None, None, &settings, false)
        .expect_err("credentials alone enable auth, so CHANGE_ME must still be refused");
    assert!(format!("{err:#}").contains("placeholder CHANGE_ME"));

    // Partial credentials fail closed even with auth_enabled left false.
    for toml in [
        r#"[rpc]
        enabled = true
        auth_enabled = false
        rpc_user = "neo"
        "#,
        r#"[rpc]
        enabled = true
        auth_enabled = false
        rpc_pass = "s3cret"
        "#,
    ] {
        let partial: NodeConfig = toml::from_str(toml).expect("partial config should parse");
        let err = crate::startup::validate_node_config(&partial, None, None, &settings, false)
            .expect_err("one of rpc_user/rpc_pass alone must fail");
        assert!(
            format!("{err:#}").contains("both"),
            "unexpected error: {err:#}"
        );
    }

    // auth_enabled = false with both credentials set still forwards them.
    let mut auto = config("neo", "s3cret");
    auto.rpc.auth_enabled = false;
    let entry = auto
        .build_rpc_server_plugin_config_value(&settings)
        .expect("credentials alone enable auth")
        .expect("value returned");
    assert_eq!(
        entry["PluginConfiguration"]["Servers"][0]["rpc_user"],
        "neo"
    );
    assert_eq!(
        entry["PluginConfiguration"]["Servers"][0]["rpc_pass"],
        "s3cret"
    );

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

    let root = cfg
        .build_rpc_server_plugin_config_value(&ProtocolSettings::mainnet())
        .expect("config should build")
        .expect("rpc enabled returns value");
    let server_val = root
        .pointer("/PluginConfiguration/Servers/0")
        .expect("server object present")
        .clone();
    let server: neo_rpc_server::RpcServerConfig =
        serde_json::from_value(server_val).expect("deserialize RpcServerConfig");
    assert_eq!(server.max_gas_invoke, 150_000_000);
    assert_eq!(server.max_fee, 5_000_000);

    remove_env_var("NEO_PLUGINS_DIR");
}

#[test]
fn rpc_invoke_limits_reach_server_config() {
    let server = |input: &str| {
        let config: NodeConfig =
            toml::from_str(&format!("[rpc]\nenabled = true\n{input}")).unwrap();
        let value = config
            .build_rpc_server_plugin_config_value(&ProtocolSettings::mainnet())
            .unwrap()
            .unwrap();
        value["PluginConfiguration"]["Servers"][0].clone()
    };
    let defaults = server("");
    for key in [
        "max_item_response_size",
        "max_result_stack_size",
        "max_notifications_size",
        "max_sessions",
    ] {
        assert!(defaults.get(key).is_none());
    }
    for input in [
        "max_stack_size=1\nmax_item_response_size=58\nmax_result_stack_size=0\nmax_notifications_size=85\nmax_sessions=32",
        "MaxStackSize=1\nMaxItemResponseSize=58\nMaxResultStackSize=0\nMaxNotificationsSize=85\nMaxSessions=32",
    ] {
        let entry = server(input);
        assert_eq!(entry["max_stack_size"], 1);
        assert_eq!(entry["max_item_response_size"], 58);
        assert_eq!(entry["max_result_stack_size"], 0);
        assert_eq!(entry["max_notifications_size"], 85);
        assert_eq!(entry["max_sessions"], 32);
    }
    assert_eq!(server("max_sessions=0")["max_sessions"], 0);
    assert!(toml::from_str::<NodeConfig>("[rpc]\nmax_sessions=2147483648").is_err());
}

/// The `[rpc]` rate-limit keys are forwarded to the RPC server plugin config
/// exactly as written, including `0` (which disables a limiter).
#[test]
fn rpc_rate_limits_reach_the_server_config() {
    let _guard = ENV_LOCK.lock().expect("env lock");
    let tmp = TempDir::new().expect("temp dir");
    set_env_var("NEO_PLUGINS_DIR", tmp.path());

    let server_entry = |config: &NodeConfig| {
        let json = config
            .build_rpc_server_plugin_config_value(&ProtocolSettings::mainnet())
            .expect("build rpc config")
            .expect("value returned");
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
fn built_in_mainnet_and_testnet_profiles_match_network_defaults() {
    let main = NodeConfig::built_in_profile("mainnet").expect("mainnet profile");
    assert_eq!(main.network.network_type.as_deref(), Some("MainNet"));
    assert_eq!(main.protocol_settings().max_transactions_per_block, 200);
    let test = NodeConfig::built_in_profile("testnet").expect("testnet profile");
    assert_eq!(test.network.network_type.as_deref(), Some("TestNet"));
    assert_eq!(test.protocol_settings().max_transactions_per_block, 5_000);
}

#[test]
fn example_config_parses() {
    let cfg: NodeConfig = toml::from_str(include_str!("../../../../config/config.example.toml"))
        .expect("config/config.example.toml should parse");
    assert_eq!(cfg.storage.backend.as_deref(), Some("mdbx"));
    assert_eq!(cfg.execution.mode, "auto");
    assert_eq!(cfg.rpc.max_gas_invoke, Some(50.0));
    assert_eq!(
        cfg.state_service.as_ref().and_then(|s| s.full_state),
        Some(false)
    );
}

// --- [storage.prefetch] (deprecated warn-and-ignore) ----------------------

/// A node config with no `[storage.prefetch]` table does not trigger the deprecation warning.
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

    assert!(!cfg.storage_prefetch_deprecated_enabled());
}
