use std::net::IpAddr;
use std::sync::Arc;

use neo_p2p::p2p::DEFAULT_BAN_DURATION;
use neo_protocol::ProtocolSettings;
use neo_rpc_server::admin::{ConfigValidator, JsonValue};
use neo_system::NeoSystem;
use serde_json::json;

use super::AdminNodeFacts;
use super::actions::{
    PeerBan, configure_role_action, configure_telemetry_action, parse_peer_ban, set_peer_ban_action,
};
use super::reports::{AUDIT_TAIL_ENTRIES, read_audit_tail, roles_report, tee_report};
use crate::config::NodeConfig;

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
fn configure_telemetry_action_writes_metrics_and_betterstack() {
    let dir = tempfile::tempdir().expect("tempdir");
    let profile = write_profile(dir.path(), "[rpc]\nenabled = false\n");

    let result = configure_telemetry_action(
        json!({
            "metrics": { "enabled": true, "port": 4080, "bind_address": "127.0.0.1" },
            "betterstack": {
                "enabled": true,
                "source_token_env": "NEO_BS_TOKEN",
                "level": "debug",
                "batch_size": 128,
                "dashboard_url": "https://logs.betterstack.com",
            },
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
    let betterstack = telemetry.betterstack.expect("betterstack section");
    assert!(betterstack.enabled);
    assert_eq!(betterstack.source_token_env, "NEO_BS_TOKEN");
    assert_eq!(betterstack.level, "debug");
    assert_eq!(betterstack.batch_size, 128);
    // Non-secret default fields the action did not touch stay default.
    assert_eq!(betterstack.flush_interval_ms, 2_000);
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

    let report = roles_report(&config, "mainnet", facts);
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
    assert!(tail["chain_valid"].is_null());

    // Untruncated valid audit file reports chain_valid=true; tampered reports false.
    let valid_path = dir.path().join("valid-audit.jsonl");
    let _ = neo_node::probe::ai_agent::FileAuditLog::open(&valid_path).expect("open valid");
    let valid = read_audit_tail(&valid_path.to_string_lossy());
    assert_eq!(valid["chain_valid"], true);
    assert_eq!(valid["verified_events"], 0);

    std::fs::write(&valid_path, "{\"schema_version\":99}\n").expect("tamper");
    let tampered = read_audit_tail(&valid_path.to_string_lossy());
    assert_eq!(tampered["chain_valid"], false);
    assert!(tampered["chain_error"].is_string());
}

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
    assert_eq!(removed["banned"].as_array().expect("no bans").len(), 0);
    assert_eq!(
        std::fs::read_to_string(&file).expect("ban list rewritten"),
        ""
    );
}
