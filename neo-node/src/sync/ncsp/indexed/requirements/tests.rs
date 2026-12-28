use super::*;
use neo_primitives::UInt256;
use serde_json::json;

fn requirements(role: NodeRole, profile: &str) -> Result<Requirements> {
    let config = NodeConfig::parse_deployment(profile, Some("testnet"), Some(role))?;
    Requirements::from_config(&config, &config.protocol_settings())
}

// Explicitly disable fallback plugin discovery in tests of chain-only roles.
const CHAIN_ONLY: &str = "[application_logs]\nenabled=false\n[tokens_tracker]\nenabled=false";

fn history() -> SnapshotHistory {
    serde_json::from_value(json!({
        "version": 4,
        "network": ProtocolSettings::testnet().network,
        "height": 10,
        "block_hash": UInt256::from([1; 32]).to_string(),
        "state_root": UInt256::from([2; 32]).to_string(),
        "ledger_from": 1,
        "full_state": true,
        "application_logs": {"retention_blocks": null},
        "tokens_tracker": {"nep11": true, "nep17": true, "transfers": true},
    }))
    .unwrap()
}

#[test]
fn role_defaults_check_history_without_signers_or_rpc_credentials() {
    use NodeRole::*;
    let mut h = history();
    for role in [Exchange, Archive] {
        requirements(role, "").unwrap().check(&h).unwrap();
    }
    h.full_state = false;
    h.compact_through = Some(h.height - 1);
    requirements(Exchange, "").unwrap().check(&h).unwrap();
    for (role, profile) in [(Archive, ""), (Dev, CHAIN_ONLY)] {
        let required = requirements(role, profile).unwrap();
        assert!(
            required
                .check(&h)
                .unwrap_err()
                .to_string()
                .contains("complete archive")
        );
    }
    h.application_logs = None;
    h.tokens_tracker = None;
    for role in [
        Full,
        Rpc,
        Consensus,
        Candidate,
        Council,
        Oracle,
        StateValidator,
    ] {
        let required = requirements(role, CHAIN_ONLY).unwrap();
        required.check(&h).unwrap();
        assert_eq!(
            serde_json::to_value(required).unwrap(),
            json!({
                "full_state": false, "application_logs": null, "tokens_tracker": null, "state_reads": null,
            })
        );
    }
    assert!(requirements(NeoFs, "").is_err());
}

#[test]
fn exchange_requires_only_selected_standards_but_exact_retention() {
    let profile = r#"
        [application_logs]
        retention_blocks = 0
        path = "local-log-path"
        [tokens_tracker]
        enabled_trackers = ["nep-17"]
        track_history = false
        retention_blocks = 7
        max_transfers_per_account = 12
    "#;
    let required = requirements(NodeRole::Exchange, profile).unwrap();
    assert_eq!(
        serde_json::to_value(&required).unwrap(),
        json!({
            "full_state": false,
            "application_logs": {"retention_blocks": null},
            "tokens_tracker": {
                "nep11": false, "nep17": true, "transfers": false,
                "retention_blocks": 7, "max_transfers_per_account": 12
            },
            "state_reads": null
        })
    );
    let mut h = history();
    let tokens = h.tokens_tracker.as_mut().unwrap();
    tokens.retention_blocks = Some(7);
    tokens.max_transfers_per_account = Some(12);
    required.check(&h).unwrap();
    h.tokens_tracker.as_mut().unwrap().nep11 = false;
    h.tokens_tracker.as_mut().unwrap().transfers = false;
    required.check(&h).unwrap();
    let mut wrong = h.clone();
    wrong
        .tokens_tracker
        .as_mut()
        .unwrap()
        .max_transfers_per_account = None;
    assert!(required.check(&wrong).is_err());
    h.tokens_tracker.as_mut().unwrap().retention_blocks = Some(6);
    assert!(required.check(&h).is_err());
    assert!(requirements(NodeRole::Archive, profile).is_err());
    assert!(requirements(NodeRole::Exchange, "[tokens_tracker]\nenabled_trackers=[]").is_err());
}

#[test]
fn required_logs_need_an_executed_tip_and_matching_policy() {
    let required = requirements(NodeRole::Exchange, "").unwrap();
    let mut h = history();
    h.full_state = false;
    h.compact_through = Some(h.height);
    assert!(
        required
            .check(&h)
            .unwrap_err()
            .to_string()
            .contains("unexecuted")
    );
    requirements(NodeRole::Full, CHAIN_ONLY)
        .unwrap()
        .check(&h)
        .unwrap();
    h.compact_through = Some(h.height - 1);
    required.check(&h).unwrap();
    h.application_logs.as_mut().unwrap().retention_blocks = Some(1);
    assert!(
        required
            .check(&h)
            .unwrap_err()
            .to_string()
            .contains("ApplicationLogs configuration")
    );
    h.application_logs = None;
    assert!(
        required
            .check(&h)
            .unwrap_err()
            .to_string()
            .contains("lacks required ApplicationLogs")
    );
}

#[test]
fn required_trackers_cannot_lose_standards_or_transfers() {
    let required = requirements(NodeRole::Exchange, "").unwrap();
    for (field, name) in [
        ("nep17", "NEP-17"),
        ("nep11", "NEP-11"),
        ("transfers", "transfer"),
    ] {
        let mut h = serde_json::to_value(history()).unwrap();
        h["tokens_tracker"][field] = json!(false);
        let problem = required
            .check(&serde_json::from_value(h).unwrap())
            .unwrap_err();
        assert!(problem.to_string().contains(name), "{problem}");
    }
    let mut h = history();
    h.tokens_tracker = None;
    assert!(
        required
            .check(&h)
            .unwrap_err()
            .to_string()
            .contains("lacks required TokensTracker")
    );
}

#[test]
fn state_reads_require_persistence_matching_network_and_retention() {
    let profile = format!("{CHAIN_ONLY}\n[state_reads]\nenabled=true\nretention_blocks=3");
    let required = requirements(NodeRole::Full, &profile).unwrap();
    assert_eq!(
        serde_json::to_value(&required).unwrap()["state_reads"],
        json!({
            "persistent":true, "retention_blocks":3
        })
    );
    let mut h = history();
    assert!(required.check(&h).is_err());
    h.state_reads = Some(
        serde_json::from_value(json!({
            "persistent":true, "retention_blocks":3
        }))
        .unwrap(),
    );
    required.check(&h).unwrap();
    h.state_reads.as_mut().unwrap().retention_blocks = None;
    assert!(required.check(&h).is_err());
    for extra in ["persist=false", "network=1"] {
        assert!(requirements(NodeRole::Full, &format!("{profile}\n{extra}")).is_err());
    }
}

#[test]
fn configured_policy_matches_the_attached_stores_before_restore() {
    use neo_rpc_server::{
        application_logs::ApplicationLogsService, tokens_tracker::TokensTrackerService,
    };
    use neo_storage::persistence::providers::MemoryStore;
    use neo_system::{StateReadsConfig, StateReadsService};
    use std::sync::Arc;

    let config = NodeConfig::parse_deployment(
        "[state_reads]\nenabled=true\nretention_blocks=3",
        Some("testnet"),
        Some(NodeRole::Exchange),
    )
    .unwrap();
    let settings = config.protocol_settings();
    let policy = Requirements::from_config(&config, &settings).unwrap();
    let reads = Arc::new(StateReadsService::new(StateReadsConfig {
        retention_blocks: Some(3),
        ..Default::default()
    }));
    let store = || Arc::new(MemoryStore::new());
    reads.set_persistent_store(store());
    reads.set_enabled(true);
    let stores = Stores {
        primary: store(),
        logs: Some(Arc::new(ApplicationLogsService::new(
            config
                .application_logs_settings(&settings)
                .unwrap()
                .unwrap(),
            store(),
        ))),
        tracker: Some(Arc::new(TokensTrackerService::new(
            config.tokens_tracker_settings(&settings).unwrap().unwrap(),
            store(),
        ))),
        reads: Some(reads),
        full: false,
    };
    assert_eq!(
        serde_json::to_value(&policy).unwrap(),
        serde_json::to_value(Requirements::from_stores(&stores)).unwrap()
    );
    let mut h = history();
    h.state_reads = Some(
        serde_json::from_value(json!({
            "persistent": true, "retention_blocks": 3
        }))
        .unwrap(),
    );
    let genesis = UInt256::from([3; 32]);
    policy.check(&h).unwrap();
    stores.check_destination(&h, genesis).unwrap();
    h.full_state = false;
    h.compact_through = Some(h.height);
    assert_eq!(
        policy.check(&h).unwrap_err().to_string(),
        stores
            .check_destination(&h, genesis)
            .unwrap_err()
            .to_string()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn indexed_plugins_export_skips_only_other_network_legacy_indexes() {
    use crate::sync::ncsp::{self, indexed};
    use std::fs;

    if !indexed::isolated_plugin_test(
        "sync::ncsp::indexed::requirements::tests::indexed_plugins_export_skips_only_other_network_legacy_indexes",
        |root| {
            for plugin in ["ApplicationLogs", "TokensTracker"] {
                let dir = root.join(plugin);
                fs::create_dir(&dir).unwrap();
                let config = json!({"PluginConfiguration": {
                    "Network": 1, "EnabledTrackers": ["NEP-17"]
                }});
                fs::write(dir.join(format!("{plugin}.json")), config.to_string()).unwrap();
            }
        },
    ) {
        return;
    }
    let (source, target, _key, _package, temp) = ncsp::download_fixture();
    let settings = source.settings();
    assert_ne!(settings.network, 1);
    let profile = |text: &str| {
        NodeConfig::parse_deployment(text, Some("testnet"), Some(NodeRole::Full)).unwrap()
    };
    let config = profile("");
    assert_eq!(
        config
            .application_logs_settings(settings)
            .unwrap()
            .unwrap()
            .network,
        1
    );
    assert_eq!(
        config
            .tokens_tracker_settings(settings)
            .unwrap()
            .unwrap()
            .network,
        1
    );
    let required = Requirements::from_config(&config, settings).unwrap();
    assert!(required.application_logs.is_none() && required.tokens_tracker.is_none());
    let path = temp.path().join("local.ncsp");
    let export = |config: &NodeConfig| {
        indexed::export(config, settings, source.store(), &path, 1, |_| {
            panic!("must not open a store on another network")
        })
    };
    for section in ["application_logs", "tokens_tracker"] {
        let wrong = profile(&format!("[{section}]\nenabled=true\nnetwork=1"));
        assert!(Requirements::from_config(&wrong, settings).is_err());
        assert!(export(&wrong).is_err());
        assert!(!path.exists());
    }
    export(&config).unwrap();
    let (manifest, _) =
        indexed::format::Manifest::read_header(&mut fs::File::open(&path).unwrap()).unwrap();
    assert!(
        manifest.history.application_logs.is_none() && manifest.history.tokens_tracker.is_none()
    );
    source.shutdown().await.unwrap();
    target.shutdown().await.unwrap();
}

#[test]
fn required_history_distinguishes_compact_logs_and_continuous_read_ranges() {
    use crate::config::RequiredHistory;
    use neo_system::{snapshot_history::ReadHistory, state_reads::StateReadsSnapshotCoverage};
    let mut h = history();
    h.full_state = false;
    h.ledger_from = 3;
    h.compact_through = Some(5);
    let logs = h.application_logs.as_mut().unwrap();
    logs.retention_blocks = Some(4);
    logs.verified_from = Some(7);
    h.state_reads = Some(ReadHistory {
        persistent: true,
        retention_blocks: None,
        coverage: Some(StateReadsSnapshotCoverage {
            continuous_from: 8,
            covered_blocks: 10,
            ranges: 2,
        }),
    });
    let req = RequiredHistory {
        ledger_from: Some(3),
        transactions_from: Some(6),
        application_logs_from: Some(7),
        state_reads_from: Some(8),
    };
    req.check_services(true, true).unwrap();
    req.check_manifest(&h).unwrap();
    req.check_installed(&h).unwrap();
    for (name, first) in [
        ("ledger_from", 3),
        ("transactions_from", 6),
        ("application_logs_from", 7),
        ("state_reads_from", 8),
    ] {
        for start in [
            first - 1,
            first,
            first + 1,
            h.height,
            h.height + 1,
            u32::MAX,
        ] {
            let one: RequiredHistory = serde_json::from_value(json!({(name):start})).unwrap();
            let result = one.check_installed(&h);
            assert_eq!(
                result.is_ok(),
                (first..=h.height).contains(&start),
                "{name} {start}: {result:?}"
            );
            if let Err(error) = result {
                assert!(error.to_string().contains(name));
            }
        }
    }
    assert!(req.check_services(false, true).is_err());
    assert!(req.check_services(true, false).is_err());
    h.state_reads.as_mut().unwrap().coverage = None;
    req.check_manifest(&h).unwrap();
    assert!(req.check_installed(&h).is_err());
    let logs_only = RequiredHistory {
        application_logs_from: Some(7),
        ..Default::default()
    };
    h.application_logs.as_mut().unwrap().verified_from = None;
    assert!(logs_only.check_installed(&h).is_err());
    h.application_logs.as_mut().unwrap().verified_from = Some(8);
    assert!(logs_only.check_installed(&h).is_err());
    h.compact_through = Some(10);
    assert!(logs_only.check_manifest(&h).is_err());
    h.height = u32::MAX;
    h.compact_through = Some(u32::MAX);
    assert!(req.check_manifest(&h).is_err());
}

#[test]
fn required_history_needs_pins_and_explicitly_enabled_local_services() {
    use crate::config::FastSyncSection;
    let digest = "ab".repeat(32);
    let profile = format!("trust_indexes=true\npackage_sha256='{digest}'\n[require_history]\n");
    let parse = |value: &str| toml::from_str::<FastSyncSection>(value).unwrap();
    for bad in [
        "",
        "ledger_from=0",
        "transactions_from=0",
        "application_logs_from=0",
    ] {
        assert!(
            parse(&format!("{profile}{bad}"))
                .validate_package_pin()
                .is_err()
        );
    }
    for bad in [
        "ledger_from=-1",
        "transactions_from=4294967296",
        "application_log_from=1",
    ] {
        assert!(toml::from_str::<FastSyncSection>(&format!("{profile}{bad}")).is_err());
    }
    let mut valid = parse(&format!("{profile}state_reads_from=0"));
    valid.validate_package_pin().unwrap();
    valid.package_sha256 = None;
    assert!(valid.validate_package_pin().is_err());
    let partial = format!("[fast_sync]\n{profile}application_logs_from=1")
        .replace("[require_history]", "[fast_sync.require_history]");
    requirements(NodeRole::Exchange, &partial).unwrap();
    let err = requirements(NodeRole::Consensus, &format!("{CHAIN_ONLY}\n{partial}")).unwrap_err();
    assert!(err.to_string().contains("application_logs_from"), "{err:#}");
}
