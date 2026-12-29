use std::net::IpAddr;
use std::sync::Arc;

use neo_p2p::p2p::DEFAULT_BAN_DURATION;
use neo_protocol::ProtocolSettings;
use neo_rpc_server::admin::{ConfigValidator, JsonValue};
use neo_system::NeoSystem;
use serde_json::json;

use super::AdminNodeFacts;
use super::actions::{
    PeerBan, configure_role_action, configure_telemetry_action, parse_peer_ban,
    rpc_rotation_action, set_peer_ban_action,
};
#[cfg(feature = "ai-diagnostics")]
use super::reports::{AUDIT_TAIL_ENTRIES, read_audit_tail};
use super::reports::{roles_report, tee_report};
use crate::config::NodeConfig;

#[test]
fn only_the_explicit_web_switch_creates_an_admin_listener_plan() {
    use crate::cli::NodeCli;
    use clap::{CommandFactory, Parser};
    let config = NodeConfig::default();
    let command = NodeCli::command();
    let web = command
        .get_arguments()
        .find(|arg| arg.get_long() == Some("web"))
        .unwrap();
    assert!(web.get_env().is_none());
    for args in [
        vec!["neo-node"],
        vec![
            "neo-node",
            "run",
            "--role",
            "exchange",
            "--admin-port",
            "49341",
        ],
        vec![
            "neo-node",
            "--admin-bind",
            "invalid",
            "--admin-token-file",
            "no-such-token",
        ],
    ] {
        let cli = NodeCli::try_parse_from(args).unwrap();
        assert!(!cli.web);
        assert!(super::prepare_admin(&cli, &config, None).unwrap().is_none());
    }
    for (args, port) in [
        (vec!["neo-node", "--web"], 49340),
        (
            vec!["neo-node", "run", "--web", "--admin-port", "49341"],
            49341,
        ),
        (
            vec!["neo-node", "--web", "run", "--admin-port", "49342"],
            49342,
        ),
    ] {
        let mut cli = NodeCli::try_parse_from(args).unwrap();
        if port == 49340 {
            cli.admin_port = None;
        }
        let setup = super::prepare_admin(&cli, &config, None).unwrap().unwrap();
        assert_eq!(setup.server.port, port);
        assert!(setup.server.bind.is_loopback());
    }
    assert!(NodeCli::try_parse_from(["neo-node", "--admin-signing"]).is_err());
    let cli = NodeCli::try_parse_from(["neo-node", "--web", "--admin-port", "0"]).unwrap();
    assert!(super::prepare_admin(&cli, &config, None).is_err());
}

fn test_validator() -> ConfigValidator {
    Arc::new(|text: &str| {
        toml::from_str::<NodeConfig>(text)
            .map(|_| ())
            .map_err(|err| err.to_string())
    })
}

fn write_profile(dir: &std::path::Path, text: &str) -> std::path::PathBuf {
    let profile = dir.join("neo_test.toml");
    std::fs::write(&profile, text).expect("write profile");
    profile
}

/// Use the same deployment and shared validator as the running web console.
pub(super) fn console_validator(mut cli: crate::cli::NodeCli) -> ConfigValidator {
    use super::profile::{ConsoleFiles, deployment_options, profile_validator};
    let mut active = NodeConfig::load_deployment(
        cli.network.as_deref(),
        cli.config.as_deref(),
        cli.role,
        cli.network_magic,
    )
    .unwrap();
    crate::startup::cli::apply_deployment_overrides(&mut cli, &mut active).unwrap();
    profile_validator(
        &active.protocol_settings(),
        deployment_options(&cli, &active),
        crate::startup::cli_supplies_wallet(&cli),
        Arc::new(ConsoleFiles::new(&cli, None)),
    )
}

#[test]
fn web_profile_edits_check_ports_without_replaying_proxy_credentials() {
    use super::profile::deployment_options;
    use crate::cli::NodeCli;
    let temp = tempfile::tempdir().unwrap();
    let body = "role = 'dev'\n[p2p]\nlisten_port = 24400\n";
    let profile = write_profile(temp.path(), body);
    let config = NodeConfig::load_deployment(None, Some(&profile), None, None).unwrap();
    let cli = NodeCli {
        config: Some(profile),
        web: true,
        admin_bind: "0.0.0.0".into(),
        admin_port: Some(24401),
        admin_token_file: Some(temp.path().join("service-only.token")),
        admin_trusted_proxy: Some("127.0.0.1".parse().unwrap()),
        admin_public_origin: Some("https://example.test".into()),
        ..Default::default()
    };
    let replay = deployment_options(&cli, &config);
    assert!(replay.admin_token.is_none() && replay.admin_token_file.is_none());
    assert!(replay.admin_trusted_proxy.is_none() && replay.admin_public_origin.is_none());
    let validate = console_validator(cli);
    validate(body).unwrap();
    let err = validate(&body.replace("24400", "24401")).unwrap_err();
    assert!(
        err.contains("--web") && err.contains("p2p.listen_port"),
        "{err}"
    );
}

#[test]
fn disk_only_role_removal_cannot_change_identity_on_restart() {
    use crate::config::NodeRole;
    use neo_rpc_server::admin::config_api::{ConfigChange, apply_config_changes, backup_path};
    let temp = tempfile::tempdir().unwrap();
    let body = "[p2p]\nmax_connections=64\n";
    let original = format!("role='candidate'\n{body}");
    let profile = write_profile(temp.path(), &original);
    let validator = |role| {
        console_validator(crate::cli::NodeCli {
            role,
            config: Some(profile.clone()),
            web: true,
            admin_bind: "127.0.0.1".into(),
            ..Default::default()
        })
    };
    let from_profile = validator(None);
    let pinned = validator(Some(NodeRole::Candidate));
    from_profile(&original).unwrap();
    pinned(&original).unwrap();
    std::fs::write(&profile, body).unwrap();
    let backup = backup_path(&profile);
    std::fs::write(&backup, "earlier backup").unwrap();
    // A cold start without --role now uses the legacy, unnamed deployment.
    let load = |role| {
        NodeConfig::load_deployment(None, Some(&profile), role, None)
            .unwrap()
            .role
    };
    assert_eq!(load(None), None);
    assert_eq!(load(Some(NodeRole::Candidate)), Some(NodeRole::Candidate));
    pinned(body).unwrap();
    assert!(from_profile(body).unwrap_err().contains("identity changed"));
    let update = [ConfigChange {
        table: "p2p".into(),
        key: "max_connections".into(),
        value: json!(48),
    }];
    let err = apply_config_changes(&profile, &update, Some(&from_profile)).unwrap_err();
    assert!(err.error_message().contains("identity changed"));
    assert_eq!(std::fs::read_to_string(&profile).unwrap(), body);
    assert_eq!(std::fs::read_to_string(&backup).unwrap(), "earlier backup");
    assert!(
        apply_config_changes(&profile, &update, Some(&pinned))
            .unwrap()
            .restart_required
    );
    assert_eq!(std::fs::read_to_string(&backup).unwrap(), body);
}

#[test]
fn state_limit_preview_and_save_honor_effective_role_and_network() {
    use crate::config::NodeRole;
    use neo_rpc_server::admin::config_api::{ConfigChange, apply_config_changes, backup_path};
    for (role, network, magic) in [
        (NodeRole::Archive, Some("mainnet"), None),
        (NodeRole::Archive, Some("testnet"), None),
        (NodeRole::Dev, None, Some(99102612)),
    ] {
        let temp = tempfile::tempdir().unwrap();
        // The role enables the section implicitly. The storage override
        // supplies its effective path, even with an empty section path.
        let original = "[state_service]\npath = ''\nmax_find_result_items = 100\n";
        let profile = write_profile(temp.path(), original);
        let backup = backup_path(&profile);
        std::fs::write(&backup, "previous backup").unwrap();
        let validate = console_validator(crate::cli::NodeCli {
            config: Some(profile.clone()),
            role: Some(role),
            network: network.map(str::to_owned),
            network_magic: magic,
            storage: Some(temp.path().join("ledger")),
            web: true,
            admin_bind: "127.0.0.1".into(),
            ..Default::default()
        });
        let edit = |limit| {
            apply_config_changes(
                &profile,
                &[ConfigChange {
                    table: "state_service".into(),
                    key: "max_find_result_items".into(),
                    value: json!(limit),
                }],
                Some(&validate),
            )
        };
        validate(original).unwrap();
        validate(&original.replace("100", "1")).unwrap();
        let field = "max_find_result_items";
        assert!(
            validate(&original.replace("100", "0"))
                .unwrap_err()
                .contains(field)
        );
        assert!(edit(0).unwrap_err().error_message().contains(field));
        assert_eq!(std::fs::read_to_string(&profile).unwrap(), original);
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), "previous backup");
        assert!(edit(1).unwrap().restart_required);
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), original);
        let saved = std::fs::read_to_string(&profile).unwrap();
        assert_eq!(saved, original.replace("100", "1"));
        validate(&saved).unwrap();
    }
}

#[test]
fn proposed_storage_path_is_used_when_previewing_an_edited_profile() {
    let temp = tempfile::tempdir().unwrap();
    let original = "[storage]\npath='active'\n[state_service]\nenabled=true\npath=''\n";
    let profile = write_profile(temp.path(), original);
    let console = |storage| {
        console_validator(crate::cli::NodeCli {
            config: Some(profile.clone()),
            storage,
            ..Default::default()
        })
    };
    let validate = console(None);
    let explicit = console(Some(temp.path().join("explicit")));
    validate(original).unwrap();
    // The operator has now removed the storage path on disk. Without a
    // CLI override, the old running path cannot repair this new profile.
    let pending = original.replace("path='active'", "");
    std::fs::write(&profile, &pending).unwrap();
    assert!(
        validate(&pending)
            .unwrap_err()
            .contains("State service path")
    );
    explicit(&pending).unwrap();
    assert_eq!(std::fs::read_to_string(&profile).unwrap(), pending);
    assert!(!neo_rpc_server::admin::config_api::backup_path(&profile).exists());
}

#[test]
fn enabling_an_empty_signer_service_cannot_replace_a_legacy_profile() {
    let temp = tempfile::tempdir().unwrap();
    let original = "[rpc]\nenabled = false\n";
    let profile = write_profile(temp.path(), original);
    let validate = console_validator(crate::cli::NodeCli {
        config: Some(profile.clone()),
        web: true,
        admin_bind: "127.0.0.1".into(),
        ..Default::default()
    });
    validate(original).unwrap();
    let error = configure_role_action(
        json!({"role":"signer_service", "enabled":true}),
        &profile,
        &validate,
    )
    .unwrap_err();
    assert!(error.contains("signer service"), "{error}");
    assert_eq!(std::fs::read_to_string(&profile).unwrap(), original);
    assert!(!neo_rpc_server::admin::config_api::backup_path(&profile).exists());
}

#[test]
fn rpc_rotation_needs_both_profile_fields_and_no_credential_override() {
    use crate::cli::NodeCli;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("neo_test.toml");
    let mut cli = NodeCli::default();
    let offered = |cli: &NodeCli| rpc_rotation_action(cli, test_validator()).is_some();
    assert!(!offered(&cli));
    cli.config = Some(path.clone());
    assert!(!offered(&cli));
    for original in [
        "",
        "[rpc]\nenabled=false",
        "[rpc]\nrpc_user='operator'",
        "[rpc]\nrpc_pass='old'",
        "[rpc]\nrpc_user='operator'\nrpc_pass=42",
        "[rpc",
    ] {
        std::fs::write(&path, original).unwrap();
        assert!(!offered(&cli));
    }

    let original = "[rpc]\nrpc_user='operator'\nrpc_pass='old'\n";
    std::fs::write(&path, original).unwrap();
    assert!(offered(&cli));
    cli.rpc_user = Some("from-launch".into());
    assert!(!offered(&cli));
    cli.rpc_user = None;
    cli.rpc_pass = Some("from-launch".into());
    assert!(!offered(&cli));
    cli.rpc_pass = None;
    cli.rpc_pass_file = Some(dir.path().join("password-file"));
    assert!(!offered(&cli));
    assert_eq!(std::fs::read_to_string(path).unwrap(), original);
}

#[test]
fn rpc_rotation_rechecks_the_profile_and_preserves_existing_field_names() {
    use crate::cli::NodeCli;
    use neo_rpc_server::admin::config_api::{backup_path, profile_revision};
    let dir = tempfile::tempdir().unwrap();
    for original in [
        "[rpc]\nrpc_user='operator'\nrpc_pass='old'\n",
        "[rpc]\nRpcUser='operator'\nRpcPass='old'\nAuthEnabled=false # keep\n",
    ] {
        let path = write_profile(dir.path(), original);
        let cli = NodeCli {
            config: Some(path.clone()),
            ..Default::default()
        };
        let rotate = rpc_rotation_action(&cli, test_validator()).expect("file-based credentials");
        let request = json!({"revision":profile_revision(original)});
        let changed = format!("{original}# changed on the host\n");
        std::fs::write(&path, &changed).unwrap();
        assert!(rotate(request.clone()).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), changed);
        std::fs::write(&path, "[rpc]\n").unwrap();
        assert!(rotate(json!({})).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[rpc]\n");

        std::fs::write(&path, original).unwrap();
        let reply = rotate(request).unwrap();
        let updated = std::fs::read_to_string(&path).unwrap();
        let config: NodeConfig = toml::from_str(&updated).expect("reload rotated profile");
        assert!(config.rpc_auth_effectively_enabled());
        assert_eq!(reply["restart_required"], true);
        assert_eq!(
            std::fs::read_to_string(backup_path(&path)).unwrap(),
            original
        );
        assert!(reply["user"].as_str() == Some(config.rpc.rpc_user.unwrap().as_str()));
        assert!(reply["password"].as_str() == Some(config.rpc.rpc_pass.unwrap().as_str()));
        if original.contains("AuthEnabled") {
            assert!(config.rpc.auth_enabled);
            assert!(updated.contains("RpcUser"));
            assert!(updated.contains("RpcPass"));
            assert!(updated.contains("AuthEnabled"));
            assert!(updated.contains("# keep"));
        }
    }
}

#[test]
fn reports_keep_endpoint_credentials_out_of_web_views() {
    let config: NodeConfig = toml::from_str(
        r#"
[oracle_service]
nodes=["https://example.org","https://example.org/?token=private-data"]
[oracle_service.NeoFS]
EndPoint="user:private-data@127.0.0.1:8080"
[[signer_service.providers]]
endpoint="https://example.org/path?secret=private-data"
"#,
    )
    .unwrap();
    let facts = AdminNodeFacts::default();
    let roles = roles_report(&config, "private", facts, false);
    assert!(!roles.to_string().contains("private-data"));
    assert_eq!(
        roles["roles"][0]["config"]["nodes"][0],
        "https://example.org"
    );
    let signers = super::reports::signers_report(&config, None, &facts);
    assert!(
        !serde_json::to_string(&signers)
            .unwrap()
            .contains("private-data")
    );
}

#[test]
fn console_rejects_masked_or_credential_bearing_service_addresses() {
    let dir = tempfile::tempdir().unwrap();
    let original = "[rpc]\nenabled=false\n";
    let profile = write_profile(dir.path(), original);
    for addr in [
        "********",
        "https://user:test@example.org",
        "https://example.org/?key=test",
        "user:test@localhost:123",
    ] {
        for body in [
            json!({"role":"oracle","nodes":[addr]}),
            json!({"role":"oracle","neofs":{"endpoint":addr}}),
            json!({"role":"ai_agent","model_provider":{"kind":"ollama","endpoint":addr,"model":"local-test"}}),
        ] {
            assert!(configure_role_action(body, &profile, &test_validator()).is_err());
            assert_eq!(std::fs::read_to_string(&profile).unwrap(), original);
        }
    }
}

#[test]
fn admin_policy_never_reuses_the_profile_backup_or_the_wallet_path() {
    let temp = tempfile::tempdir().unwrap();
    let profile = write_profile(temp.path(), "");
    let wallet = temp.path().join("keys.json");
    let mut cli = crate::cli::NodeCli {
        web: true,
        admin_bind: "127.0.0.1".into(),
        config: Some(profile),
        wallet: Some(wallet),
        ..Default::default()
    };
    assert!(
        super::prepare_admin(&cli, &NodeConfig::default(), None)
            .unwrap()
            .is_some()
    );
    for name in ["neo_test.toml.bak", "keys.json"] {
        cli.admin_policy_file = Some(temp.path().join(".").join(name));
        assert!(super::prepare_admin(&cli, &NodeConfig::default(), None).is_err());
    }
}

#[test]
fn monitoring_reports_role_defaults_and_rejects_invalid_saved_profiles() {
    use super::reports::monitoring_source;
    use crate::config::NodeRole;
    use neo_rpc_server::admin::config_api::profile_revision;
    let temp = tempfile::tempdir().unwrap();
    let original = "role = 'exchange'\n";
    let profile = write_profile(temp.path(), original);
    let config = NodeConfig::parse_deployment(original, None, None).unwrap();
    let cli = Arc::new(crate::cli::NodeCli {
        role: Some(NodeRole::Exchange),
        ..Default::default()
    });
    let read = monitoring_source(&profile, &config, Arc::clone(&cli));
    let startup = monitoring_source(std::path::Path::new(""), &config, cli);
    assert_eq!(startup()["metrics"]["enabled"], true);
    assert_eq!(startup()["editable"], false);
    let first = read();
    assert_eq!(first["metrics"], startup()["metrics"]);
    assert_eq!(first["revision"], profile_revision(original));
    let updated = format!("{original}[telemetry.metrics]\nenabled=false\nport=7777\n");
    std::fs::write(&profile, &updated).unwrap();
    let next = read();
    assert_eq!(next["metrics"]["enabled"], false);
    assert_eq!(next["metrics"]["port"], 7777);
    assert_eq!(next["revision"], profile_revision(&updated));
    std::fs::write(&profile, "invalid syntax").unwrap();
    let invalid = read();
    assert_eq!(invalid["editable"], false);
    assert!(invalid["error"].is_string() && invalid.get("metrics").is_none());
    assert_eq!(startup()["metrics"]["enabled"], true);
}

#[test]
fn configure_role_action_creates_missing_sections() {
    let dir = tempfile::tempdir().expect("tempdir");
    let profile = write_profile(dir.path(), "[rpc]\nenabled = false\n");

    let result = configure_role_action(
        json!({
            "role": "oracle",
            "enabled": true,
            "nodes": ["https://neo.org"],
            "neofs": {
                "endpoint": "http://localhost:8080",
                "timeout": 30,
                "auto_sign_bearer": true,
            },
        }),
        &profile,
        &test_validator(),
    )
    .expect("configure oracle role");

    assert_eq!(result["restart_required"], true);
    let applied: Vec<&str> = result["applied"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect();
    assert!(applied.contains(&"oracle_service.enabled"));
    assert!(applied.contains(&"oracle_service.neofs.endpoint"));

    let text = std::fs::read_to_string(&profile).expect("reread");
    let config: NodeConfig = toml::from_str(&text).expect("reparsed profile");
    let oracle = config.oracle_service.expect("oracle section");
    assert!(oracle.enabled);
    assert_eq!(oracle.nodes, vec!["https://neo.org".to_string()]);
    let neofs = oracle.neofs.expect("neofs section");
    assert_eq!(neofs.endpoint.as_deref(), Some("http://localhost:8080"));
    assert_eq!(neofs.timeout, Some(30));
    assert_eq!(neofs.auto_sign_bearer, Some(true));
}

#[test]
fn service_editor_rejects_ports_reserved_by_active_cli_listeners() {
    use neo_rpc_server::admin::config_api::backup_path;
    let dir = tempfile::tempdir().unwrap();
    let original = "[p2p]\nlisten_address='127.0.0.1'\nlisten_port=49441\nseed_nodes=[]\n";
    let profile = write_profile(dir.path(), original);
    let backup = backup_path(&profile);
    let validate = console_validator(crate::cli::NodeCli {
        config: Some(profile.clone()),
        role: Some(crate::config::NodeRole::Dev),
        network_magic: Some(99102612),
        web: true,
        admin_bind: "127.0.0.1".into(),
        #[cfg(feature = "mcp")]
        agent: true,
        #[cfg(feature = "mcp")]
        agent_port: Some(49442),
        state_sync_sidecar_bind: Some("127.0.0.1:49443".into()),
        explorer_port: Some(49444),
        ..Default::default()
    });
    let edit = |port: u16| {
        configure_role_action(
            json!({"role":"p2p","listen_port":port}),
            &profile,
            &validate,
        )
    };
    validate(original).unwrap();
    let assert_reserved = |port, option: &str| {
        let error = edit(port).unwrap_err();
        assert!(
            error.contains(option) && error.contains("p2p.listen_port"),
            "{error}"
        );
        assert_eq!(std::fs::read_to_string(&profile).unwrap(), original);
        assert!(!backup.exists());
    };
    assert_reserved(49443, "--state-sync-sidecar-bind");
    #[cfg(feature = "mcp")]
    assert_reserved(49442, "--agent");
    // An explorer port alone does not reserve a listener.
    assert_eq!(edit(49444).unwrap()["restart_required"], true);
    assert_eq!(std::fs::read_to_string(&backup).unwrap(), original);
    validate(&std::fs::read_to_string(&profile).unwrap()).unwrap();
}

#[test]
fn service_editor_reuses_p2p_and_rpc_aliases_and_retains_comments() {
    let dir = tempfile::tempdir().unwrap();
    for alias in ["Port", "port", "listen_port"] {
        let original = format!(
            "[p2p]\n# local listener\n{alias}=10333 # incoming\nmax_connections = 32\n[rpc]\nPort = 10332\n# capacity\nMaxConcurrentConnections=64 # clients\n"
        );
        let path = write_profile(dir.path(), &original);
        for request in [
            json!({"role":"p2p","listen_port":20333}),
            json!({"role":"rpc","max_connections":128}),
        ] {
            configure_role_action(request, &path, &test_validator()).unwrap();
        }
        let updated = std::fs::read_to_string(path).unwrap();
        assert_eq!(
            updated,
            original.replace("10333", "20333").replace("64 #", "128 #")
        );
        let config: NodeConfig = toml::from_str(&updated).unwrap();
        assert_eq!(config.p2p.listen_port, Some(20333));
        assert_eq!(config.rpc.max_connections, Some(128));
        assert_eq!(config.p2p.max_connections, Some(32));
        assert_eq!(config.rpc.port, Some(10332));
    }
}

#[test]
fn consensus_edits_keep_one_section_for_named_deployments() {
    let temp = tempfile::tempdir().unwrap();
    let loader: ConfigValidator = Arc::new(|text| {
        NodeConfig::parse_deployment(text, None, None)
            .map(|_| ())
            .map_err(|err| err.to_string())
    });
    for section in [
        "[dbft]\nenabled = true\nauto_start = true\nrecovery_logs = 'rounds'",
        "[consensus]\nenabled = true\nauto_start = true",
        "",
    ] {
        let original = format!("role = 'consensus'\n{section}\n");
        let path = write_profile(temp.path(), &original);
        configure_role_action(
            json!({"role":"consensus","dbft":true,"min_sync_peers":6}),
            &path,
            &loader,
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let parsed = NodeConfig::parse_deployment(&text, None, None).unwrap();
        let service = parsed.dbft.unwrap();
        assert!(service.enabled);
        assert_eq!(service.auto_start, Some(true));
        assert_eq!(service.min_sync_peers, Some(6));
        assert_eq!(service.auto_recover, None);
        if original.contains("recovery_logs") {
            assert_eq!(service.recovery_logs.as_deref(), Some("rounds"));
        }
        assert_eq!(
            std::fs::read_to_string(path.with_extension("toml.bak")).unwrap(),
            original
        );
    }
}

fn reported_auto_recover(text: &str) -> JsonValue {
    let parsed = NodeConfig::parse_deployment(text, None, None).unwrap();
    let report = roles_report(&parsed, "private", AdminNodeFacts::default(), false);
    let service = report["roles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|role| role["id"] == "consensus")
        .unwrap();
    service["config"]["dbft"]
        .get("auto_recover")
        .unwrap()
        .clone()
}

#[test]
fn dbft_auto_recover_editor_tracks_effective_defaults_and_preserves_explicit_false() {
    for original in [
        "role = 'consensus'\n",
        "role = 'candidate'\n[consensus]\nenabled = true\nauto_start = true\n",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let path = write_profile(temp.path(), original);
        assert_eq!(reported_auto_recover(original), true);
        for enabled in [false, true] {
            let before = std::fs::read_to_string(&path).unwrap();
            let change = configure_role_action(
                json!({"role":"consensus", "auto_recover":enabled}),
                &path,
                &test_validator(),
            )
            .unwrap();
            assert_eq!(change["restart_required"], true);
            assert_eq!(change["applied"], json!(["dbft.auto_recover"]));
            assert_eq!(
                std::fs::read_to_string(path.with_extension("toml.bak")).unwrap(),
                before
            );
            let text = std::fs::read_to_string(&path).unwrap();
            assert_eq!(reported_auto_recover(&text), enabled);
            let raw: NodeConfig = toml::from_str(&text).unwrap();
            assert!(raw.consensus.is_none());
            assert_eq!(raw.dbft.unwrap().auto_recover, Some(enabled));
            configure_role_action(
                json!({"role":"consensus","min_sync_peers":3}),
                &path,
                &test_validator(),
            )
            .unwrap();
            assert_eq!(
                reported_auto_recover(&std::fs::read_to_string(&path).unwrap()),
                enabled
            );
        }
        let disabled = configure_role_action(
            json!({"role":"consensus","enabled":false,"auto_start":false}),
            &path,
            &test_validator(),
        )
        .unwrap();
        assert!(
            disabled["applied"]
                .as_array()
                .unwrap()
                .iter()
                .any(|field| field == "dbft.auto_recover")
        );
        let text = std::fs::read_to_string(path).unwrap();
        assert!(reported_auto_recover(&text).is_null());
        assert!(!text.contains("auto_recover"));
    }
}

#[test]
fn dbft_auto_recover_editor_refuses_disabled_unnamed_or_unrelated_profiles() {
    for original in [
        "role='candidate'\n",
        "role='consensus'\n[dbft]\nEnabled=false\n",
        "role='dev'\n[dbft]\nenabled=true\n",
        "[dbft]\nenabled=true\n",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let path = write_profile(temp.path(), original);
        assert!(reported_auto_recover(original).is_null());
        for value in [true, false] {
            let result = configure_role_action(
                json!({"role":"consensus","min_sync_peers":4,"auto_recover":value}),
                &path,
                &test_validator(),
            );
            assert!(result.unwrap_err().contains("auto_recover"));
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert!(!path.with_extension("toml.bak").exists());
    }
    let temp = tempfile::tempdir().unwrap();
    let original = "role='consensus'\n[dbft]\nenabled=true\n";
    let path = write_profile(temp.path(), original);
    for invalid in [
        json!({"role":"consensus","enabled":false,"auto_recover":false}),
        json!({"role":"consensus","auto_recover":"false"}),
        json!({"role":"consensus","auto_recover":null}),
        json!({"role":"rpc","enabled":true,"auto_recover":true}),
    ] {
        assert!(configure_role_action(invalid, &path, &test_validator()).is_err());
    }
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    assert!(!path.with_extension("toml.bak").exists());
}

#[test]
fn configure_role_action_mirrors_dbft_when_present() {
    let dir = tempfile::tempdir().expect("tempdir");
    let profile = write_profile(
        dir.path(),
        "[consensus]\nenabled = true\n\n[dbft]\nenabled = false\nauto_start = false\n",
    );

    configure_role_action(
        json!({ "role": "consensus", "enabled": false, "auto_start": true }),
        &profile,
        &test_validator(),
    )
    .expect("configure consensus role");

    let text = std::fs::read_to_string(&profile).expect("reread");
    let config: NodeConfig = toml::from_str(&text).expect("reparsed profile");
    assert!(!config.consensus.expect("consensus section").enabled);
    let dbft = config.dbft.expect("dbft section");
    assert!(!dbft.enabled);
    assert_eq!(dbft.auto_start, Some(true));
}

#[test]
fn configure_role_action_rejects_unknown_role_and_empty_body() {
    let dir = tempfile::tempdir().expect("tempdir");
    let profile = write_profile(dir.path(), "[rpc]\nenabled = false\n");
    let validator = test_validator();

    let error = configure_role_action(json!({ "role": "neofs" }), &profile, &validator)
        .expect_err("unknown role");
    assert!(error.contains("unknown role"));

    let error = configure_role_action(json!({ "role": "rpc" }), &profile, &validator)
        .expect_err("no fields");
    assert!(error.contains("no supported fields"));
}

#[test]
fn configure_role_action_rejects_unsupported_value_shapes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let profile = write_profile(dir.path(), "[rpc]\nenabled = false\n");

    let error = configure_role_action(
        json!({ "role": "rpc", "enabled": { "nested": true } }),
        &profile,
        &test_validator(),
    )
    .expect_err("unsupported type");
    assert!(error.contains("unsupported value type"));
}

fn diagnostics_validator(profile: &std::path::Path, autopilot: bool) -> ConfigValidator {
    console_validator(crate::cli::NodeCli {
        config: Some(profile.to_owned()),
        role: Some(crate::config::NodeRole::Dev),
        network_magic: Some(99102612),
        web: true,
        admin_bind: "127.0.0.1".into(),
        autopilot,
        ..Default::default()
    })
}

#[cfg(feature = "ai-diagnostics")]
#[test]
fn diagnostics_preflight_preserves_profile_and_backup_when_audit_is_disabled() {
    use neo_rpc_server::admin::config_api::backup_path;
    for autopilot in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let original = "[diagnostics]\nenabled = false\naudit_enabled = true\n";
        let profile = write_profile(dir.path(), original);
        let backup = backup_path(&profile);
        std::fs::write(&backup, "previous backup").unwrap();
        let validate = diagnostics_validator(&profile, autopilot);
        validate(original).unwrap();
        // An existing --autopilot takes precedence over the saved enabled flag.
        let error = configure_role_action(
            json!({"role":"ai_agent", "enabled":!autopilot, "audit_enabled":false}),
            &profile,
            &validate,
        )
        .unwrap_err();
        assert!(error.contains("audit"), "{error}");
        assert_eq!(std::fs::read_to_string(&profile).unwrap(), original);
        assert_eq!(std::fs::read_to_string(backup).unwrap(), "previous backup");
    }
}

#[cfg(feature = "ai-diagnostics")]
#[test]
fn diagnostics_preflight_validates_the_effective_worker_before_opening_files() {
    let dir = tempfile::tempdir().unwrap();
    let profile = write_profile(dir.path(), "[diagnostics]\nenabled = false\n");
    let validate = diagnostics_validator(&profile, false);
    let audit = dir.path().join("pending.jsonl");
    let base = format!(
        "[diagnostics]\nenabled = true\naudit_path = '{}'\nevidence_queue_capacity = 1\n",
        audit.display()
    );
    validate(&base).unwrap();
    for (text, field) in [
        (base.replace("capacity = 1", "capacity = 0"), "queue"),
        (base.replace(audit.to_str().unwrap(), "  "), "audit"),
    ] {
        let error = validate(&text).unwrap_err();
        assert!(error.contains(field), "{error}");
        validate(&text.replace("enabled = true", "enabled = false")).unwrap();
    }
    assert!(!audit.exists());
}

#[cfg(feature = "ai-diagnostics")]
#[test]
fn diagnostics_preflight_validates_provider_settings_without_resolving_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let original = "[diagnostics]\nenabled = false\n";
    let profile = write_profile(dir.path(), original);
    let validate = diagnostics_validator(&profile, false);
    let error = configure_role_action(
        json!({"role":"ai_agent", "enabled":true, "model_provider":{
            "kind":"open_ai_compatible", "model":"test", "endpoint":"http://127.0.0.1:11434"
        }}),
        &profile,
        &validate,
    )
    .unwrap_err();
    assert!(error.contains("credential_env"), "{error}");
    assert_eq!(std::fs::read_to_string(&profile).unwrap(), original);
    let provider = "[diagnostics]\nenabled = true\n[diagnostics.model_provider]\n\
        kind = 'open_ai_compatible'\nendpoint = 'http://127.0.0.1:11434'\nmodel = 'test'\n\
        credential_env = 'NEO_UNUSED_PREFLIGHT_REFERENCE'\n[diagnostics.model_provider.limits]\n";
    validate(&format!("{provider}max_retries = 5")).unwrap();
    let error = validate(&format!("{provider}max_retries = 6")).unwrap_err();
    assert!(error.contains("max_retries"), "{error}");

    // A local Ollama deployment can still be created from a blank profile.
    configure_role_action(
        json!({"role":"ai_agent", "enabled":true, "model_provider":{
            "kind":"ollama", "model":"test", "endpoint":"http://127.0.0.1:11434/api/chat"
        }}),
        &profile,
        &validate,
    )
    .unwrap();
    validate(&std::fs::read_to_string(&profile).unwrap()).unwrap();
}

#[cfg(feature = "ai-diagnostics")]
#[test]
fn diagnostics_preflight_checks_quarantine_even_when_auto_actions_are_off() {
    let dir = tempfile::tempdir().unwrap();
    let profile = write_profile(dir.path(), "[diagnostics]\nenabled = false\n");
    let validate = diagnostics_validator(&profile, false);
    for enabled in [false, true] {
        let base = format!("[diagnostics]\nenabled = {enabled}\nobserve_only = true\n");
        // TTL is clamped when the pool applies it. Values above 30s remain valid.
        validate(&format!(
            "{base}quarantine_max_entries = 1024\nquarantine_ttl_ms = 30001\nproposal_scan_budget = 2048"
        ))
        .unwrap();
        for invalid in [
            "quarantine_max_entries = 0",
            "quarantine_max_entries = 1025",
            "quarantine_ttl_ms = 0",
            "proposal_scan_budget = 0",
            "proposal_scan_budget = 2049",
        ] {
            let error = validate(&format!("{base}{invalid}")).unwrap_err();
            assert!(error.contains("quarantine"), "{invalid}: {error}");
        }
    }
}

#[cfg(feature = "ai-diagnostics")]
#[tokio::test]
async fn diagnostics_preflight_keeps_autopilot_and_live_audit_separate_from_saved_settings() {
    use crate::ai_agent::{AiAgentRuntime, AiAgentRuntimeNodeExt, MemoryAuditLog};
    let dir = tempfile::tempdir().unwrap();
    let audit = dir.path().join("active.jsonl");
    let text = format!(
        "[diagnostics]\nenabled = false\nobserve_only = true\naudit_path = '{}'\n",
        audit.display()
    );
    let profile = write_profile(dir.path(), &text);
    let cli = crate::cli::NodeCli {
        config: Some(profile.clone()),
        role: Some(crate::config::NodeRole::Dev),
        network_magic: Some(99102612),
        autopilot: true,
        ..Default::default()
    };
    let active = super::profile::deployed(&text, &cli).unwrap();
    let options = super::profile::deployment_options(&cli, &active);
    let settings = active.protocol_settings();
    let mut section = crate::startup::validate_node_config_with_wallet(
        &active,
        active.storage.path.as_deref(),
        active.storage_backend(),
        &settings,
        false,
        false,
        Some(&options),
    )
    .unwrap()
    .diagnostics;
    assert!(section.enabled && !section.observe_only && section.allow_autonomous_tuning);
    assert!(!section.allow_consensus_restart);
    assert!(!section.quarantine_config().automatic_enabled);
    assert!(!active.diagnostics.as_ref().unwrap().enabled);

    let system = NeoSystem::new(settings, None, None).unwrap();
    let roles = super::reports::roles_source(
        &profile,
        None,
        AdminNodeFacts::default(),
        &active,
        options.clone(),
        &system,
    )
    .unwrap();
    let report = roles();
    let agent = report["roles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "ai_agent")
        .unwrap();
    assert_eq!(agent["config"]["enabled"], true);
    drop(roles);
    let runtime = AiAgentRuntime::with_audit(
        &section,
        system.clone(),
        Arc::new(MemoryAuditLog::default()),
    )
    .unwrap();
    let report = super::reports::ai_agent_source(&profile, &active, options, Arc::new(runtime));
    std::fs::write(&profile, text.replace("active.jsonl", "pending.jsonl")).unwrap();
    let result = report();
    assert_eq!(result["autopilot"], true);
    assert_eq!(result["config"]["enabled"], false);
    assert_eq!(result["config"]["observe_only"], true);
    assert_eq!(result["status"]["observe_only"], false);
    assert_eq!(result["audit"]["path"], audit.to_str().unwrap());
    assert_eq!(
        result["config"]["audit_path"],
        dir.path().join("pending.jsonl").to_str().unwrap()
    );
    drop(report);
    system.shutdown().await.unwrap();

    section.allow_transaction_quarantine = true;
    assert!(section.quarantine_config().automatic_enabled);
    section.kill_switch = true;
    assert!(!section.quarantine_config().automatic_enabled);
}

#[cfg(not(feature = "ai-diagnostics"))]
#[test]
fn diagnostics_preflight_allows_dormant_settings_in_builds_without_ai() {
    let dir = tempfile::tempdir().unwrap();
    let original = "[diagnostics]\nenabled = false\naudit_enabled = false\n";
    let profile = write_profile(dir.path(), original);
    let validate = diagnostics_validator(&profile, false);
    validate(original).unwrap();
    let error = configure_role_action(
        json!({"role":"ai_agent", "enabled":true}),
        &profile,
        &validate,
    )
    .unwrap_err();
    assert!(error.contains("ai-diagnostics"), "{error}");
    let error = diagnostics_validator(&profile, true)(original).unwrap_err();
    assert!(error.contains("ai-diagnostics"), "{error}");
    assert_eq!(std::fs::read_to_string(&profile).unwrap(), original);
}

#[cfg(feature = "ai-diagnostics")]
#[test]
fn configure_role_action_ai_agent_creates_model_provider_with_limits() {
    let dir = tempfile::tempdir().expect("tempdir");
    let profile = write_profile(dir.path(), "[rpc]\nenabled = false\n");

    configure_role_action(
        json!({
            "role": "ai_agent",
            "enabled": true,
            "observe_only": false,
            "sampling_interval_ms": 2000,
            "model_provider": {
                "kind": "ollama",
                "endpoint": "http://localhost:11434",
                "model": "llama3",
                "credential_env": "NEO_TEST_DIAGNOSTICS_TOKEN",
            },
        }),
        &profile,
        &test_validator(),
    )
    .expect("configure ai agent role");

    let text = std::fs::read_to_string(&profile).expect("reread");
    let config: NodeConfig = toml::from_str(&text).expect("reparsed profile");
    let diagnostics = config.diagnostics.expect("diagnostics section");
    assert!(diagnostics.enabled);
    assert!(!diagnostics.observe_only);
    assert_eq!(diagnostics.sampling_interval_ms, 2000);
    let provider = diagnostics.model_provider.expect("model provider");
    assert_eq!(format!("{:?}", provider.kind), "Ollama");
    assert_eq!(provider.endpoint.as_str(), "http://localhost:11434/");
    assert_eq!(provider.model, "llama3");
    assert_eq!(provider.limits.request_timeout_ms, 15_000);
}

#[test]
fn service_editor_removes_only_explicitly_selected_local_providers() {
    use neo_rpc_server::admin::config_api::profile_revision;
    let dir = tempfile::tempdir().unwrap();
    let original = "[diagnostics]\nenabled = true\nobserve_only = true\n[diagnostics.model_provider]\nkind = 'ollama'\nmodel = 'local'\nendpoint = 'http://127.0.0.1:11434/'\n[diagnostics.model_provider.limits]\n";
    let path = write_profile(dir.path(), original);
    let edit = |request| configure_role_action(request, &path, &test_validator());
    let remove = json!({"role":"ai_agent","remove_model_provider":true,"revision":profile_revision(original)});
    let mut expired = remove.clone();
    expired["revision"] = json!("expired");
    let mut conflicting = remove.clone();
    conflicting["model_provider"] = json!({"model":"other"});
    for invalid in [
        json!({"role":"ai_agent", "remove_model_provider":true}),
        expired,
        conflicting,
    ] {
        assert!(edit(invalid).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }
    let result = edit(remove).unwrap();
    assert_eq!(result["applied"], json!(["diagnostics.model_provider"]));
    assert_eq!(
        std::fs::read_to_string(path.with_extension("toml.bak")).unwrap(),
        original
    );
    let updated = std::fs::read_to_string(&path).unwrap();
    let config: toml::Table = toml::from_str(&updated).unwrap();
    let diagnostics = config["diagnostics"].as_table().unwrap();
    assert_eq!(diagnostics["enabled"].as_bool(), Some(true));
    assert_eq!(diagnostics["observe_only"].as_bool(), Some(true));
    assert!(!diagnostics.contains_key("model_provider"));
    for protected in [
        updated,
        original.replace("kind =", "credential_env = 'LOCAL_HOST_REFERENCE'\nkind ="),
    ] {
        std::fs::write(&path, &protected).unwrap();
        let request = json!({
            "role":"ai_agent", "enabled":false, "remove_model_provider":true,
            "revision":profile_revision(&protected)
        });
        assert!(edit(request).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), protected);
    }
}

#[test]
fn configure_role_action_ai_agent_model_provider_requires_core_fields() {
    let dir = tempfile::tempdir().expect("tempdir");
    let profile = write_profile(dir.path(), "[rpc]\nenabled = false\n");

    let error = configure_role_action(
        json!({
            "role": "ai_agent",
            "enabled": true,
            "model_provider": { "model": "llama3" },
        }),
        &profile,
        &test_validator(),
    )
    .expect_err("missing kind");
    assert!(error.contains("diagnostics.model_provider.kind"));
}

#[test]
fn configure_telemetry_action_writes_metrics() {
    let dir = tempfile::tempdir().expect("tempdir");
    let profile = write_profile(dir.path(), "[rpc]\nenabled = false\n");

    let result = configure_telemetry_action(
        json!({
            "metrics": { "enabled": true, "port": 4080, "bind_address": "127.0.0.1" },
        }),
        &profile,
        &test_validator(),
    )
    .expect("configure telemetry");

    assert_eq!(result["restart_required"], true);
    let text = std::fs::read_to_string(&profile).expect("reread");
    let config: NodeConfig = toml::from_str(&text).expect("reparsed profile");
    let telemetry = config.telemetry.expect("telemetry section");
    let metrics = telemetry.metrics.expect("metrics section");
    assert!(metrics.enabled);
    assert_eq!(metrics.port, Some(4080));
}

#[test]
fn configure_telemetry_action_rejects_empty_body() {
    let dir = tempfile::tempdir().expect("tempdir");
    let profile = write_profile(dir.path(), "[rpc]\nenabled = false\n");

    let error =
        configure_telemetry_action(json!({}), &profile, &test_validator()).expect_err("empty body");
    assert!(error.contains("no supported telemetry fields"));
}

#[test]
fn service_report_tracks_live_wallet_open_replace_and_close_without_retaining_keys() {
    use crate::keystore::wallet_provider::NodeWalletProvider;
    use neo_wallets::Nep6Wallet;
    let provider = Arc::new(NodeWalletProvider::new());
    let empty = super::reports::keys_source(Some(provider.clone()), &AdminNodeFacts::default());
    assert!(empty().wallet.is_none());
    let wallet = || {
        Arc::new(Nep6Wallet::create(
            None,
            None,
            Arc::new(ProtocolSettings::default()),
        ))
    };
    let first = wallet();
    let lifetime = Arc::downgrade(&first);
    provider.set_wallet(Some(first));
    assert_eq!(empty().wallet.unwrap().kind, "nep6");
    assert_eq!(empty().key_security.security_level, "software");
    // Simulate a different backend at startup. Its description must not
    // remain attached to a subsequent RPC-opened NEP-6 wallet.
    let read = super::reports::keys_source(
        Some(provider.clone()),
        &AdminNodeFacts {
            hsm_wallet_enabled: true,
            ..Default::default()
        },
    );
    assert_eq!(read().wallet.unwrap().kind, "hsm");
    provider.set_wallet(Some(wallet()));
    assert!(lifetime.upgrade().is_none());
    let changed = read();
    assert_eq!(changed.wallet.unwrap().kind, "nep6");
    assert_eq!(changed.key_security.security_level, "software");
    assert!(!changed.key_security.notes.iter().any(|s| s.contains("HSM")));
    provider.set_wallet(None);
    assert!(read().wallet.is_none());
    assert_eq!(read().key_security.security_level, "none");
}

#[test]
fn tee_posture_reports_hardware_only_for_an_attested_enclave() {
    let config: NodeConfig = toml::from_str("[rpc]\nenabled = true\n").expect("profile");
    let host_sealed = AdminNodeFacts {
        tee_runtime_active: true,
        tee_wallet_enabled: true,
        ..AdminNodeFacts::default()
    };
    assert_eq!(host_sealed.security_level(), "host-sealed");
    let report = tee_report(&config, &host_sealed);
    assert_eq!(report.mode, "host-sealed");
    assert!(!report.attestation_verified);

    let attested = AdminNodeFacts {
        tee_hardware_attested: true,
        ..host_sealed
    };
    assert_eq!(attested.security_level(), "hardware");
    let report = tee_report(&config, &attested);
    assert_eq!(report.mode, "hardware-sgx");
    assert!(report.attestation_verified);
}

#[test]
fn roles_report_reflects_profile_and_facts() {
    let config: NodeConfig = toml::from_str(
        "[rpc]\nenabled = true\n\n[oracle_service]\nenabled = true\nnodes = [\"https://neo.org\"]\n\n[diagnostics]\nenabled = true\n",
    )
    .expect("profile");
    let facts = AdminNodeFacts {
        oracle_enabled: true,
        consensus_enabled: false,
        rpc_live: true,
        ..AdminNodeFacts::default()
    };

    let report = roles_report(&config, "mainnet", facts, false);
    assert_eq!(report["network"], "mainnet");
    let roles = report["roles"].as_array().expect("roles array");
    let find = |id: &str| {
        roles
            .iter()
            .find(|role| role["id"] == id)
            .unwrap_or_else(|| panic!("missing role {id}"))
    };
    assert_eq!(find("oracle")["running"], true);
    assert_eq!(find("oracle")["config"]["enabled"], true);
    assert_eq!(
        find("oracle")["config"]["neofs"]["endpoint"],
        serde_json::json!(null)
    );
    assert_eq!(find("consensus")["running"], false);
    assert_eq!(find("rpc")["running"], true);
    assert_eq!(find("rpc")["config"]["enabled"], true);
    assert_eq!(find("ai_agent")["config"]["enabled"], true);
    // Signer service absent from the profile: config disabled, not running.
    assert_eq!(find("signer_service")["config"]["enabled"], false);
}

#[test]
fn running_wallet_bindings_are_bounded_and_never_report_other_provider_selectors() {
    use super::reports::local_signer_bindings;
    use crate::config::{SignerProviderKind, SignerProviderSection};
    use neo_keystore::signing::{KeyRef, SignPurpose, SigningKeyBinding, SigningKeyResolver};
    use neo_primitives::UInt160;

    let mut config = NodeConfig::default();
    let section = config.signer_service.get_or_insert_default();
    section.enabled = true;
    for (id, kind, enabled) in [
        ("local", SignerProviderKind::Nep6, true),
        ("off", SignerProviderKind::Nep6, false),
        ("remote", SignerProviderKind::Remote, true),
    ] {
        section.providers.push(SignerProviderSection {
            id: id.into(),
            kind,
            enabled,
            ..Default::default()
        });
    }
    let binding = |id: &str, index: u8, purpose: SignPurpose| SigningKeyBinding {
        account: UInt160::from([index; 20]).to_string(),
        purpose,
        key_ref: KeyRef::new(id, "nonpublic-test-key", 1),
        public_key: vec![2; 33],
    };
    let resolver = SigningKeyResolver::new(
        (1..=51)
            .map(|i| binding("local", i, SignPurpose::Transaction))
            .chain([
                binding("off", 0, SignPurpose::OracleResponse),
                binding("remote", 0, SignPurpose::Consensus),
                binding("local", 0, SignPurpose::Custom("private-label".into())),
            ]),
    )
    .unwrap();
    let version = 53;
    let report = local_signer_bindings(&config, Some(&resolver), version);
    assert_eq!(report["total"], 52);
    assert_eq!(report["items"].as_array().unwrap().len(), 50);
    let first = UInt160::from([0; 20]);
    assert_eq!(
        report["items"][0],
        json!({"purpose":"custom","script_hash":first.to_string(),
            "address":first.to_address_with_version(version)})
    );
    assert_eq!(report["items"][1]["purpose"], "transaction");
    assert!(!report.to_string().contains("nonpublic-test-key"));
    assert!(!report.to_string().contains("private-label"));
    assert_eq!(
        local_signer_bindings(&config, None, version),
        json!({"total":0,"items":[]})
    );
}

#[cfg(feature = "mcp")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn snapshot_history_reaches_roles_and_agent_without_claiming_live_coverage() {
    use crate::cli::NodeCli;
    use crate::ops::agent::{Server, Tools};
    use crate::ops::health::HealthState;
    use crate::ops::integrations::Integrations;
    use neo_rpc_server::admin::api::{AgentAccess, AgentScope};
    use neo_system::snapshot_history::SnapshotHistory;
    use tokio::sync::RwLock;

    let mut settings = ProtocolSettings::testnet();
    settings.seed_list.clear();
    let system = NeoSystem::new(settings, None, None).unwrap();
    let config = NodeConfig::default();
    let cli = Arc::new(NodeCli::parse_service_args(&[]).unwrap());
    let roles = || {
        let read = super::reports::roles_source(
            std::path::Path::new(""),
            None,
            AdminNodeFacts::default(),
            &config,
            Arc::clone(&cli),
            &system,
        )
        .unwrap();
        read()["snapshot_history"].clone()
    };
    let agent = Server::new(
        AgentAccess::new(Default::default(), &"a".repeat(32), None, None).unwrap(),
        neo_rpc_server::admin::AdminMempool::new(system.clone(), None),
        Arc::new(RwLock::new(HealthState::default())),
        None,
        &cli,
        &config,
        false,
        Integrations::new(&cli, &config, None, false, &[], None),
    );
    let node = || agent.call(AgentScope::Read, "neo_get_node_status", json!({}));
    assert!(roles().is_null());
    assert!(node().await.unwrap()["snapshot_history"].is_null());

    // Seed an in-memory ledger view. Its tip is readable even when the
    // independent health sampler has not published any index observations.
    let mut header = neo_protocol::payloads::Header::new();
    header.set_index(1);
    header.set_prev_hash(system.genesis_block().hash());
    let hash = header.try_hash().unwrap();
    let mut view = system.context().store_snapshot_cache();
    neo_execution::LedgerContract::new()
        .persist_empty_block_fast(view.data_cache(), &header, &hash)
        .unwrap();
    view.try_commit().unwrap();
    drop(view);
    let history = json!({
        "version":3, "network":system.settings().network, "height":1,
        "block_hash":hash.to_string(), "state_root":neo_primitives::UInt256::from([7;32]).to_string(),
        "ledger_from":1, "compact_through":1, "full_state":false,
        "application_logs":{"retention_blocks":100,"verified_from":null,
            "block_logs":null,"transaction_logs":null},
        "tokens_tracker":null, "state_reads":null
    });
    let save = |data: &JsonValue| {
        let mut cache = system.context().store_snapshot_cache();
        cache
            .try_update(
                SnapshotHistory::key(),
                neo_storage::StorageItem::from_bytes(serde_json::to_vec(data).unwrap()),
            )
            .unwrap();
        cache.try_commit().unwrap();
    };
    let mut foreign = history.clone();
    foreign["network"] = json!(system.settings().network ^ 1);
    for invalid in [json!({}), foreign] {
        save(&invalid);
        assert!(roles().is_null());
        assert!(node().await.unwrap()["snapshot_history"].is_null());
    }
    save(&history);
    assert_eq!(roles(), history);
    use crate::sync::progress::SyncProgress;
    let progress = SyncProgress::node(system.settings().network);
    system
        .add_service::<SyncProgress, _>(progress.clone())
        .unwrap();
    // Current peer reports do not change a receipt's imported height.
    progress.peers(1, 2, 4, Some(2));
    for tool in ["neo_get_node_status", "neo_get_sync_status"] {
        let result = agent.call(AgentScope::Read, tool, json!({})).await.unwrap();
        assert_eq!(result["snapshot_history"], history);
        assert_eq!(result["sync_progress"]["kind"], "p2p");
        assert_eq!(result["sync_progress"]["phase"], "catching_up");
        assert_eq!(
            result["sync_progress"]["network"],
            system.settings().network
        );
        assert_eq!(result["sync_progress"]["done"], 1);
        assert_eq!(result["sync_progress"]["target_height"], 4);
        assert_eq!(result["sync_progress"]["percent"], 25.0);
        assert!(result["indexers"].is_null());
    }
    for tool in ["neo_get_consensus_status", "neo_get_block_count"] {
        let result = agent.call(AgentScope::Read, tool, json!({})).await.unwrap();
        assert!(result.get("snapshot_history").is_none());
        assert!(result.get("sync_progress").is_none());
    }

    // Use the durable source record even without a live health sample. A bad
    // receipt must never be presented as successful verification on either API.
    let mut indexed = history.clone();
    indexed["version"] = json!(4);
    indexed["compact_through"] = JsonValue::Null;
    indexed["application_logs"] = JsonValue::Null;
    indexed["source"] = json!({
        "snapshot_id":"01".repeat(32), "package_sha256":"02".repeat(32),
        "operator_key_sha256":"03".repeat(32), "contract_state_sha256":"04".repeat(32),
        "contract_state_rows":59,
        "indexes":{"application_logs":{"rows":3,"sha256":"05".repeat(32)}},
        "assurance":{
            "root_authority":"pinned_checkpoint","rpc_origins":2,
            "state_validator_witness":false,"matched_indexes":["application_logs"],
            "proof":{"scope":"contract_state_only","mode":"single","proven_rows":59,
                     "vkey":format!("0x{}", "06".repeat(32)),"verifier_sha256":"07".repeat(32)}
        }
    });
    save(&indexed);
    assert_eq!(roles(), indexed);
    assert_eq!(node().await.unwrap()["snapshot_history"], indexed);
    indexed["source"]["assurance"]["proof"]["proven_rows"] = json!(58);
    save(&indexed);
    assert!(roles().is_null());
    assert!(node().await.unwrap()["snapshot_history"].is_null());
    system.shutdown().await.unwrap();
}

#[tokio::test]
async fn configured_services_are_not_necessarily_running_or_authorized_to_sign() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).unwrap();
    let config = NodeConfig::default();
    let facts = AdminNodeFacts {
        oracle_enabled: true,
        consensus_enabled: true,
        state_service_enabled: true,
        transaction_signing: true,
        rpc_live: true,
        ..Default::default()
    };
    let read = super::reports::roles_source(
        std::path::Path::new(""),
        None,
        facts,
        &config,
        Arc::new(crate::cli::NodeCli::default()),
        &system,
    )
    .unwrap();
    let data = read();
    assert_eq!(data["local_signer_bindings"], json!({"total":0,"items":[]}));
    for (name, expected) in [
        ("consensus", false),
        ("oracle", false),
        ("state_service", true),
        ("rpc", true),
    ] {
        let service = data["roles"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == name)
            .unwrap();
        assert_eq!(service["running"], expected, "{name}");
    }
    let report = super::reports::signers_report(&config, None, &facts);
    assert!(!report.enabled);
    assert!(report.principals.iter().all(|p| !p.enabled));
    system.shutdown().await.unwrap();
}

#[test]
fn consensus_principal_only_yields_to_an_enabled_remote_signer() {
    use crate::config::DbftRemoteSignerSection;
    use neo_keystore::signing::SignPurpose;
    let mut config = NodeConfig::default();
    for (remote, unified) in [(None, true), (Some(false), true), (Some(true), false)] {
        config.dbft.get_or_insert_default().remote_signer =
            remote.map(|enabled| DbftRemoteSignerSection {
                enabled,
                ..Default::default()
            });
        for (running, authorized) in [(true, true), (true, false), (false, true)] {
            let facts = AdminNodeFacts {
                consensus_enabled: running,
                ..Default::default()
            };
            let principals = super::reports::signing_principals(&config, &facts, |purpose| {
                authorized && purpose == SignPurpose::Consensus
            });
            let consensus = principals
                .iter()
                .find(|p| p.scope == "sign:consensus")
                .unwrap();
            assert_eq!(
                consensus.enabled,
                running && authorized && unified,
                "remote={remote:?}"
            );
        }
    }
}

#[cfg(feature = "ai-diagnostics")]
#[test]
fn read_audit_tail_parses_jsonl_and_caps_entries() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("audit.jsonl");
    let mut text = String::new();
    for index in 0..(AUDIT_TAIL_ENTRIES + 20) {
        text.push_str(&format!("{{\"seq\":{index},\"kind\":\"worker_event\"}}\n"));
    }
    std::fs::write(&path, text).expect("write audit log");

    let tail = read_audit_tail(&path.to_string_lossy());
    assert_eq!(tail["path"], path.to_string_lossy().to_string());
    assert_eq!(tail["truncated"], true);
    let entries = tail["entries"].as_array().expect("entries");
    assert_eq!(entries.len(), AUDIT_TAIL_ENTRIES);
    assert_eq!(entries[0]["seq"], 20);
    assert_eq!(entries[0]["kind"], "worker_event");
    // Truncated tails are now cryptographically verified internally, so
    // non-AuditEvent lines fail closed instead of returning null.
    assert_eq!(tail["chain_valid"], false);
    assert!(tail["chain_error"].is_string());

    // Untruncated valid audit file reports chain_valid=true; tampered reports false.
    let valid_path = dir.path().join("valid-audit.jsonl");
    let _ = neo_probe::ai_agent::FileAuditLog::open(&valid_path).expect("open valid");
    let valid = read_audit_tail(&valid_path.to_string_lossy());
    assert_eq!(valid["chain_valid"], true);
    assert_eq!(valid["verified_events"], 0);

    std::fs::write(&valid_path, "{\"schema_version\":99}\n").expect("tamper");
    let tampered = read_audit_tail(&valid_path.to_string_lossy());
    assert_eq!(tampered["chain_valid"], false);
    assert!(tampered["chain_error"].is_string());
}

#[cfg(feature = "ai-diagnostics")]
#[tokio::test]
async fn read_audit_tail_verifies_rotated_checkpoint_active_file() {
    use neo_probe::ai_agent::AuditLog;
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("rotated-tail.jsonl");
    let opts = neo_probe::ai_agent::FileAuditLogOptions {
        rotate_max_bytes: u64::MAX,
        rotate_max_events: 3,
        generations: 2,
        memory_window: 50,
    };
    let log = neo_probe::ai_agent::FileAuditLog::open_with_options(&path, opts).expect("open");
    for i in 0..8u64 {
        log.append(neo_probe::ai_agent::AuditInput {
            timestamp_unix_ms: i + 1,
            kind: neo_probe::ai_agent::AuditEventKind::DetectionCompleted,
            observed_height: 1,
            evidence_refs: vec!["det".to_owned()],
            evidence_hashes: vec!["bb".repeat(32)],
            action: None,
            target_hash: None,
            rule_version: None,
            outcome_code: format!("ev-{i}"),
        })
        .await
        .expect("append");
    }
    drop(log);
    let tail = read_audit_tail(&path.to_string_lossy());
    assert_eq!(tail["truncated"], false);
    assert_eq!(tail["chain_valid"], true);
    assert_eq!(tail["entries"][0]["kind"], "rotation_checkpoint");

    let tampered = std::fs::read_to_string(&path)
        .expect("read active")
        .replace("rotation_checkpoint", "tampered_checkpoint");
    std::fs::write(&path, tampered).expect("write tampered");
    let bad = read_audit_tail(&path.to_string_lossy());
    assert_eq!(bad["chain_valid"], false);
    assert!(bad["chain_error"].is_string());
}

#[cfg(feature = "ai-diagnostics")]
#[test]
fn read_audit_tail_missing_file_is_empty_not_fabricated() {
    let tail = read_audit_tail("definitely-missing-audit-file.jsonl");
    assert_eq!(tail["entries"].as_array().unwrap().len(), 0);
    assert_eq!(tail["truncated"], false);
}

#[test]
fn peer_ban_request_defaults_to_a_day_and_an_operator_reason() {
    let (ip, command) =
        parse_peer_ban(&json!({ "ip": "203.0.113.7", "command": "add", "reason": "  " }))
            .expect("default add request");

    assert_eq!(ip, IpAddr::V4(std::net::Ipv4Addr::new(203, 0, 113, 7)));
    assert_eq!(
        command,
        PeerBan::Add {
            duration: DEFAULT_BAN_DURATION,
            reason: "banned by operator".to_string(),
        }
    );
    assert_eq!(
        parse_peer_ban(&json!({ "ip": "2001:db8::1", "command": "remove" }))
            .expect("remove request"),
        ("2001:db8::1".parse().expect("ipv6"), PeerBan::Remove)
    );
}

#[test]
fn peer_ban_request_refuses_what_it_cannot_enforce() {
    for params in [
        json!({ "command": "add" }),
        json!({ "ip": "203.0.113.7" }),
        json!({ "ip": "node.example", "command": "add" }),
        json!({ "ip": "203.0.113.7", "command": "add", "bantime": 0 }),
        json!({ "ip": "203.0.113.7", "command": "add", "bantime": "1h" }),
        json!({ "ip": "203.0.113.7", "command": "lift" }),
    ] {
        assert!(parse_peer_ban(&params).is_err(), "{params}");
    }
}

#[tokio::test]
async fn set_peer_ban_action_lists_what_it_changes_and_keeps_the_file_current() {
    let system =
        Arc::new(NeoSystem::new(ProtocolSettings::default(), None, None).expect("neo system"));
    let directory = tempfile::tempdir().expect("tempdir");
    let file = directory.path().join("banlist.json");

    // The console runs action bodies on the blocking pool.
    let run = |params: JsonValue| {
        let system = Arc::clone(&system);
        let file = file.clone();
        tokio::task::spawn_blocking(move || set_peer_ban_action(params, &system, Some(&file)))
    };
    let added = run(
        json!({ "ip": "203.0.113.7", "command": "add", "bantime": 3600, "reason": "flooding" }),
    )
    .await
    .expect("blocking action")
    .expect("ban accepted");
    let written = std::fs::read_to_string(&file).expect("ban list written");
    let removed = run(json!({ "ip": "203.0.113.7", "command": "remove" }))
        .await
        .expect("blocking action")
        .expect("unban accepted");

    assert_eq!(added["banned"][0]["address"], "203.0.113.7");
    assert_eq!(added["banned"][0]["reason"], "flooding");
    assert_eq!(added["persistence"], "saved");
    assert_eq!(
        added["banned"][0]["expires_at_unix"].as_u64(),
        Some(
            added["banned"][0]["banned_at_unix"]
                .as_u64()
                .expect("issued")
                + 3600
        )
    );
    assert!(written.contains("203.0.113.7"));
    assert_eq!(removed["persistence"], "saved");
    assert_eq!(removed["banned"].as_array().expect("no bans").len(), 0);
    assert_eq!(
        std::fs::read_to_string(&file).expect("ban list rewritten"),
        ""
    );
}

#[tokio::test]
async fn peer_ban_reports_live_changes_even_when_the_list_cannot_be_saved() {
    let directory = tempfile::tempdir().expect("tempdir");
    // A regular file used as the parent fails even when tests run as root.
    let parent = directory.path().join("file");
    std::fs::write(&parent, b"unchanged").unwrap();
    let file = parent.join("banlist.json");
    let system =
        Arc::new(NeoSystem::new(ProtocolSettings::default(), None, None).expect("neo system"));
    let peer = "203.0.113.7";
    let (added, removed) = tokio::task::spawn_blocking(move || {
        let add = json!({"ip": peer, "command": "add"});
        let remove = json!({"ip": peer, "command": "remove"});
        let added = set_peer_ban_action(add, &system, Some(&file)).expect("live ban");
        let removed = set_peer_ban_action(remove, &system, None).expect("live unban");
        (added, removed)
    })
    .await
    .unwrap();

    assert_eq!(added["banned"][0]["address"], peer);
    assert_eq!(added["persistence"], "failed");
    assert_eq!(removed["banned"], json!([]));
    assert_eq!(removed["persistence"], "disabled");
    assert_eq!(std::fs::read(&parent).unwrap(), b"unchanged");
}
