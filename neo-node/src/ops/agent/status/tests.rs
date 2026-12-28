use super::*;
use crate::{config::NodeConfig, ops::role::RoleMonitor};
use neo_protocol::ProtocolSettings;

#[test]
fn tools_are_read_only_and_parameterless() {
    let entries = catalog();
    let names: Vec<_> = entries
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, [NODE, CONSENSUS, SYNC, COUNT]);
    for entry in entries {
        assert_eq!(entry["annotations"]["readOnlyHint"], true);
        assert_eq!(entry["inputSchema"]["properties"], json!({}));
        assert_eq!(entry["inputSchema"]["additionalProperties"], false);
    }
}

#[test]
fn only_fresh_samples_at_the_same_committed_height_are_usable() {
    let start = Instant::now();
    let mut state = HealthState::default();
    assert_eq!(sample_status(&state, 0, 0, start), ("unavailable", None));
    state.height_sampled_at = Some(start);
    let now = start + Duration::from_millis(5000);
    assert_eq!(sample_status(&state, 0, 0, now), ("fresh", Some(5000)));
    assert_eq!(
        sample_status(&state, 0, 0, now + Duration::from_millis(1)),
        ("stale", Some(5001))
    );
    assert_eq!(sample_status(&state, 0, 1, now).0, "height_changed");
    assert_eq!(sample_status(&state, 1, 1, now).0, "height_changed");
    state.fatal_error = true;
    assert_eq!(sampling_advice(&state, "stale").unwrap().0, "fatal_error");
}

#[test]
fn genesis_skew_or_unknown_interval_is_not_evidence_of_a_stalled_chain() {
    let mut tip = Tip {
        height: 0,
        timestamp: 1_000,
        interval: Some(20_000),
        hash: UInt256::default(),
        snapshot_history: None,
    };
    assert_eq!(tip.age_intervals(u64::MAX), None);
    assert_eq!(tip.count(), 1);
    tip.height = u32::MAX;
    assert_eq!(tip.count(), 4_294_967_296);
    assert_eq!(tip.age_intervals(999), None);
    assert_eq!(tip.age_intervals(20_999), Some(0));
    assert_eq!(tip.age_intervals(21_000), Some(1));
    tip.interval = Some(2_000);
    assert_eq!(tip.age_intervals(21_000), Some(10));
    tip.interval = Some(0);
    assert_eq!(tip.age_intervals(21_000), None);
    tip.interval = None;
    assert_eq!(tip.age_intervals(21_000), None);
}

#[tokio::test]
async fn transaction_worker_load_is_only_exposed_on_fresh_node_status() {
    let system = NeoSystem::new(ProtocolSettings::default_settings(), None, None).unwrap();
    let health = Arc::new(RwLock::new(HealthState::default()));
    let keys = ["witness_workers", "trial_workers"];
    for (status, age, height) in [
        ("unavailable", None, 0),
        ("stale", Some(10), 0),
        ("height_changed", Some(0), 1),
        ("fresh", Some(0), 0),
    ] {
        {
            let mut state = health.write().await;
            state.current_height = height;
            state.height_sampled_at = age.map(|s| Instant::now() - Duration::from_secs(s));
        }
        let out = call(&system, &health, NODE).await.unwrap();
        assert_eq!(out["sample_status"], status);
        for key in keys {
            if status != "fresh" {
                assert!(out.get(key).is_none());
                continue;
            }
            // Other tests may use the same process-wide pools concurrently.
            let sample = out[key].as_object().expect(key);
            assert_eq!(sample.len(), 5);
            let count = |field: &str| sample[field].as_u64().unwrap();
            assert!(count("overdue") <= count("in_flight"));
            assert!(count("in_flight") <= count("capacity"));
            assert!(sample["oldest_overdue_ms"].is_u64());
            assert!(sample["deferred_total"].is_u64());
        }
    }
    for tool in [CONSENSUS, SYNC, COUNT] {
        let out = call(&system, &health, tool).await.unwrap();
        assert!(keys.iter().all(|key| out.get(*key).is_none()));
    }
    let (_, ready) = crate::ops::health::readiness(
        &health,
        crate::ops::health::HealthThresholds::with_max_header_lag(5),
        false,
    )
    .await;
    assert!(keys.iter().all(|key| ready.get(*key).is_none()));
    system.shutdown().await.unwrap();
}

#[tokio::test]
async fn block_vm_activity_requires_an_enabled_monitor_and_fresh_node_status() {
    let system = NeoSystem::new(ProtocolSettings::default_settings(), None, None).unwrap();
    let health = Arc::new(RwLock::new(HealthState {
        height_sampled_at: Some(Instant::now()),
        ..Default::default()
    }));
    let disabled = call(&system, &health, NODE).await.unwrap();
    assert_eq!(disabled["sample_status"], "fresh");
    assert!(disabled.get("block_vm_activity").is_none());

    system.execution_stats().enable_block_vm_monitor();
    let enabled = call(&system, &health, NODE).await.unwrap();
    assert_eq!(
        enabled["block_vm_activity"],
        json!({"tracked":0,"oldest_ms":0,"untracked_total":0,"slow_total":0,
               "oldest_block":null,"oldest_txid":null})
    );
    assert_eq!(enabled["reason"], disabled["reason"]);
    for tool in [CONSENSUS, SYNC, COUNT] {
        let out = call(&system, &health, tool).await.unwrap();
        assert!(out.get("block_vm_activity").is_none());
    }
    let (_, ready) = crate::ops::health::readiness(
        &health,
        crate::ops::health::HealthThresholds::with_max_header_lag(5),
        false,
    )
    .await;
    assert!(ready.get("block_vm_activity").is_none());
    health.write().await.height_sampled_at = Some(Instant::now() - Duration::from_secs(10));
    let stale = call(&system, &health, NODE).await.unwrap();
    assert_eq!(stale["sample_status"], "stale");
    assert!(stale.get("block_vm_activity").is_none());
    system.shutdown().await.unwrap();
}

#[test]
fn proposals_and_commit_records_stay_local_to_the_signing_round() {
    let mut p = DbftProgress {
        sample_age_ms: Some(0),
        height: 8,
        view: 1,
        primary: 3,
        seat: Some(0),
        observed_seats: 2,
        quorum: 3,
        preparations: 1,
        commits: 0,
        height_commits: 1,
        change_view_votes: Some(1),
        requested_view: None,
        waiting_for_view: false,
        proposal_received: false,
        proposal_rejected: false,
        missing_transactions: None,
        block_assembled: false,
    };
    assert!(usable_round(&p, 7, Some(8)));
    assert!(!usable_round(&p, 8, Some(8)));
    assert!(!usable_round(&p, 7, Some(9)));
    assert!(!usable_round(&p, 7, None));
    assert!(!usable_round(&p, u32::MAX, Some(8)));
    assert_eq!(round_advice(&p).0, "waiting_for_proposal");
    p.waiting_for_view = true;
    assert_eq!(round_advice(&p).0, "view_change_with_commits");
    p.change_view_votes = Some(3);
    assert_eq!(round_advice(&p).0, "waiting_for_view");
    p.change_view_votes = None;
    assert_eq!(round_advice(&p).0, "waiting_for_view");
    p.waiting_for_view = false;
    p.proposal_received = true;
    p.missing_transactions = Some(1);
    assert_eq!(round_advice(&p).0, "missing_transactions");
    p.missing_transactions = Some(0);
    assert_eq!(round_advice(&p).0, "prepare");
    p.commits = 1;
    assert_eq!(round_advice(&p).0, "commit");
    p.block_assembled = true;
    assert_eq!(round_advice(&p).0, "block_assembled");
    assert_eq!(consensus_advice("validating", None).0, "round_unavailable");
    assert_eq!(consensus_advice("standby", None).0, "standby");
}

#[test]
fn index_cursor_ahead_of_the_ledger_is_not_current() {
    let mut index = IndexerHealth {
        disabled: false,
        indexed_height: Some(9),
        error_count: 0,
    };
    assert!(indexer(None, 9).is_none());
    assert_eq!(indexer(Some(index), 8).unwrap()["current"], false);
    assert!(indexer(Some(index), 8).unwrap()["lag"].is_null());
    assert_eq!(indexer(Some(index), 9).unwrap()["current"], true);
    assert_eq!(indexer(Some(index), 10).unwrap()["lag"], 1);
    index.error_count = 1;
    assert_eq!(indexer(Some(index), 9).unwrap()["current"], false);
}

#[test]
fn worker_evidence_keeps_counter_width_and_never_forwards_rejection_text() {
    let mut worker = DesignatedWorker {
        worker_running: true,
        service_active: true,
        required_signatures: 3,
        oracle: Some(neo_oracle::service::OracleProgress {
            peer_acks: u64::MAX,
            pending: 2,
            relay_queued: 4,
            unconfirmed: 1,
            last_rejection: Some("local diagnostic only"),
            ..Default::default()
        }),
        voting: None,
    };
    let mut out = json!({});
    project_worker(&mut out, &worker);
    assert_eq!(out["oracle"]["peer_acks"], u64::MAX);
    assert_eq!(out["oracle"]["pending"], 2);
    assert_eq!(out["oracle"]["relay_queued"], 4);
    assert_eq!(out["oracle"]["unconfirmed"], 1);
    assert_eq!(out["oracle"]["admitted"], 0);
    assert_eq!(out["required_signatures"], 3);
    assert!(out.get("voting").is_none());
    assert!(out["oracle"].get("last_rejection").is_none());
    assert!(!out.to_string().contains("local diagnostic"));

    worker.service_active = false;
    worker.oracle = None;
    worker.voting = Some(crate::state_validator::Progress {
        last_vote: Some(u32::MAX),
        pending: 1,
        ..Default::default()
    });
    let mut paused = json!({});
    project_worker(&mut paused, &worker);
    assert_eq!(paused["worker_running"], true);
    assert_eq!(paused["service_active"], false);
    assert_eq!(paused["voting"]["last_vote"], u32::MAX);
    assert_eq!(paused["voting"]["pending"], 1);
    assert_eq!(paused["voting"]["active"], false);
    assert!(paused["voting"]["local_root"].is_null());
    assert!(paused.get("oracle").is_none());
}

#[tokio::test]
async fn designated_roles_distinguish_the_observation_height_and_worker_readiness() {
    for (role, target) in [(NodeRole::Oracle, 1), (NodeRole::StateValidator, 0)] {
        let system = NeoSystem::new(ProtocolSettings::default_settings(), None, None).unwrap();
        let config = NodeConfig {
            role: Some(role),
            ..Default::default()
        };
        let monitor = RoleMonitor::install(&system, &config).unwrap().unwrap();
        monitor.update(&system, None, None);
        let health = Arc::new(RwLock::new(HealthState {
            role: Some(monitor),
            height_sampled_at: Some(Instant::now()),
            ..Default::default()
        }));
        let (code, readiness) = crate::ops::health::readiness_with_role(
            &health,
            crate::ops::health::HealthThresholds::with_max_header_lag(5),
            false,
            project_role,
        )
        .await;
        assert_eq!(code, 503);
        assert_eq!(readiness["role_sample_current"], true);
        for tool in [NODE, SYNC, CONSENSUS] {
            let out = call(&system, &health, tool).await.unwrap();
            let status = &out["role_status"];
            assert_eq!(*status, readiness["role_status"]);
            assert_eq!(status["designation_height"], target, "{out}");
            assert_eq!(status["designated_count"], 0);
            assert_eq!(status["required_signatures"], 0);
            assert_eq!(status["worker_running"], false);
            assert_eq!(status["service_active"], false);
            assert_eq!(status["ready"], false);
            assert!(status.get("oracle").is_none() && status.get("voting").is_none());
            if tool == NODE {
                assert_eq!(out["reason"], "waiting_for_designation");
            }
        }
        health.write().await.height_sampled_at = Some(Instant::now() - Duration::from_secs(10));
        let stale = call(&system, &health, NODE).await.unwrap();
        assert!(stale["role_status"].is_null());
        assert_eq!(stale["reason"], "sample_stale");
        system.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_initial_sync_peer_shortage_uses_the_live_gate_not_health_thresholds() {
    use crate::consensus::build_consensus_signer;
    use crate::keystore::wallet_provider::NodeWalletProvider;
    use neo_wallets::{KeyPair, Nep6Wallet, Wallet};

    let settings = ProtocolSettings {
        network: 42,
        validators_count: 4,
        standby_committee: (1..=4)
            .map(|n| {
                KeyPair::from_private_key(&[n; 32])
                    .unwrap()
                    .get_public_key_point()
                    .unwrap()
            })
            .collect(),
        seed_list: Vec::new(),
        ..Default::default()
    };
    let mut config = NodeConfig::parse_deployment(
        "[dbft]\nenabled=true\nauto_start=true\nmin_sync_peers=2",
        None,
        Some(NodeRole::Candidate),
    )
    .unwrap();
    config.role_public_key = Some(neo_cryptography::Hex::encode(
        settings.standby_committee[0].as_bytes(),
    ));
    let dir = tempfile::tempdir().unwrap();
    let mut dbft = config.dbft_settings(&settings).unwrap().unwrap();
    dbft.recovery_logs = dir.path().join("recovery").display().to_string();
    let wallet = Arc::new(Nep6Wallet::create(None, None, Arc::new(settings.clone())));
    wallet.create_account(&[1; 32]).unwrap();
    let provider = Arc::new(NodeWalletProvider::new());
    provider.set_wallet(Some(wallet));
    let system = NeoSystem::new(settings, None, None).unwrap();
    let monitor = RoleMonitor::install(&system, &config).unwrap().unwrap();
    let signer = build_consensus_signer(&system, &dbft, None, Some(&provider)).unwrap();
    let controller = Arc::new(DbftConsensusController::new_with_signer(
        system.clone(),
        dbft,
        signer,
    ));
    system
        .add_service::<DbftConsensusController, _>(controller.clone())
        .unwrap();
    monitor.update(&system, None, None);
    let health = Arc::new(RwLock::new(HealthState {
        role: Some(monitor),
        height_sampled_at: Some(Instant::now()),
        // Health metrics can precede the first consensus peer sample.
        peer_count: 3,
        ..Default::default()
    }));
    assert!(controller.start());
    let started = Instant::now();
    loop {
        let out = call(&system, &health, CONSENSUS).await.unwrap();
        if out["reason"] == "initial_sync_peers" {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(3), "{out}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    for name in [NODE, CONSENSUS] {
        let out = call(&system, &health, name).await.unwrap();
        let role = &out["role_status"];
        assert_eq!(out["dbft_state"], "waiting_for_round");
        assert_eq!(out["reason"], "initial_sync_peers");
        assert_eq!(role["initial_sync_peers"], 0);
        assert_eq!(role["min_sync_peers"], 2);
        assert_eq!(role["ready"], false);
        assert!(role["signing_height"].is_null());
        assert!(out["consensus"].is_null());
        let recovery = &out["consensus_recovery"];
        assert!(recovery["enabled"].is_boolean(), "{out}");
        assert!(recovery["state"].is_string());
        assert_eq!(recovery["restarts"], 0);
        assert!(recovery["peer_retries"].is_u64());
        assert!(recovery["recovery_requests"].is_u64());
        assert!(role.get("consensus_recovery").is_none());
    }
    let (_, readiness) = crate::ops::health::readiness(
        &health,
        crate::ops::health::HealthThresholds::with_max_header_lag(5),
        false,
    )
    .await;
    assert!(readiness.get("consensus_recovery").is_none());
    assert!(readiness["role_status"].get("consensus_recovery").is_none());
    health.write().await.height_sampled_at = Some(Instant::now() - Duration::from_secs(10));
    let stale = call(&system, &health, CONSENSUS).await.unwrap();
    assert_eq!(stale["reason"], "sample_stale");
    assert!(stale["role_status"].is_null());
    assert!(stale.get("consensus_recovery").is_none());
    health.write().await.height_sampled_at = Some(Instant::now());
    system.context().enable_fast_sync_mode();
    assert_eq!(
        call(&system, &health, CONSENSUS).await.unwrap()["reason"],
        "fast_sync"
    );
    system.context().disable_fast_sync_mode();
    assert!(controller.stop_async(Duration::from_secs(2)).await);
    let stopped = call(&system, &health, CONSENSUS).await.unwrap();
    assert_eq!(stopped["reason"], "stopped");
    assert!(stopped["role_status"].get("initial_sync_peers").is_none());
    assert!(stopped["role_status"].get("min_sync_peers").is_none());
    system.shutdown().await.unwrap();
}

#[tokio::test]
async fn elected_observer_reports_genesis_without_an_rpc_or_web_service() {
    let public = ProtocolSettings::mainnet().standby_committee[0].clone();
    let encoded = neo_cryptography::Hex::encode(public.as_bytes());
    let settings = ProtocolSettings {
        network: 0x123456,
        validators_count: 1,
        standby_committee: vec![public],
        ..ProtocolSettings::default_settings()
    };
    let system =
        NeoSystem::new_with_state_service_deferring_genesis(settings, None, None, None).unwrap();
    let health = Arc::new(RwLock::new(HealthState::default()));
    assert!(call(&system, &health, COUNT).await.is_err());
    system.persist_genesis_if_absent().unwrap();
    assert_eq!(
        call(&system, &health, COUNT).await.unwrap(),
        json!({"block_count":1})
    );
    assert!(call(&system, &health, "unknown").await.is_err());
    let config = NodeConfig {
        role: Some(NodeRole::Candidate),
        role_public_key: Some(encoded.clone()),
        dbft: None,
        ..Default::default()
    };
    let monitor = RoleMonitor::install(&system, &config).unwrap().unwrap();
    monitor.update(&system, None, None);
    {
        let mut s = health.write().await;
        s.role = Some(monitor);
        s.height_sampled_at = Some(Instant::now());
        s.latest_block_time_ms = Some(1);
    }
    for name in [NODE, CONSENSUS] {
        let out = call(&system, &health, name).await.unwrap();
        assert_eq!(out["tip_hash"], system.genesis_block().hash().to_string());
        assert_eq!(
            out["latest_block_time_ms"],
            system.genesis_block().header.timestamp()
        );
        assert_eq!(out["reason"], "elected_observer", "{out}");
        assert_eq!(out["role_status"]["registered"], false);
        assert_eq!(out["role_status"]["validator_for_next_block"], true);
        assert_eq!(out["role_status"]["dbft_running"], false);
        assert!(out["role_status"]["signing_height"].is_null());
        assert!(out["consensus"].is_null());
        assert!(out.get("consensus_recovery").is_none());
        assert!(!out.to_string().contains(&encoded));
    }
    let sync = call(&system, &health, SYNC).await.unwrap();
    assert_eq!(sync["header_lag"], 0);
    assert!(sync["max_peer_height"].is_null());
    health.write().await.height_sampled_at = Some(Instant::now() - Duration::from_secs(10));
    let stale = call(&system, &health, NODE).await.unwrap();
    assert_eq!(stale["reason"], "sample_stale");
    assert!(stale["role_status"].is_null());
    assert!(stale["indexers"].is_null());
    assert!(stale["peer_count"].is_null());
    system.shutdown().await.unwrap();
}
