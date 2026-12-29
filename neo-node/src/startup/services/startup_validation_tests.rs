use super::*;
use crate::config::DbftSettings;
use crate::consensus::ensure_wallet_can_validate;
use crate::keystore::wallet_provider::NodeWalletProvider;
use neo_protocol::ProtocolSettings;
use neo_wallets::Wallet as CoreWallet;
use neo_wallets::{KeyPair, Nep6Wallet};

fn dbft_settings(root: &tempfile::TempDir, network: u32) -> Option<DbftSettings> {
    Some(DbftSettings {
        // The signer stores its durable watermark alongside the recovery
        // directory even when auto_start is false.
        recovery_logs: root.path().join("ConsensusState").display().to_string(),
        ignore_recovery_logs: false,
        auto_start: false,
        network,
        max_block_size: 65_536,
        max_block_system_fee: 150_000_000_000,
        exception_policy: neo_primitives::UnhandledExceptionPolicy::StopNode,
        role: None,
        remote_signer: None,
    })
}

fn validator_settings(private_key: &[u8; 32]) -> ProtocolSettings {
    let validator = KeyPair::from_private_key(private_key)
        .expect("validator key")
        .get_public_key_point()
        .expect("validator public key");
    ProtocolSettings {
        network: 42,
        validators_count: 1,
        standby_committee: vec![validator],
        ..Default::default()
    }
}

fn wallet(settings: &ProtocolSettings, private_key: &[u8; 32]) -> Arc<Nep6Wallet> {
    let wallet = Arc::new(Nep6Wallet::create(
        Some("dbft-startup-test".to_string()),
        None,
        Arc::new(settings.clone()),
    ));
    wallet.create_account(private_key).expect("wallet account");
    wallet
}

#[tokio::test(flavor = "multi_thread")]
async fn dbft_startup_rejects_missing_provider_wallet_and_network_mismatch() {
    let settings = ProtocolSettings::default();
    let system = NeoSystem::new(settings.clone(), None, None).expect("neo system");
    let root = tempfile::tempdir().unwrap();
    let configured = dbft_settings(&root, settings.network);

    let error = maybe_enable_dbft_consensus(&configured, &settings, &system, None, None)
        .expect_err("missing provider must fail");
    assert!(error.to_string().contains("requires a wallet provider"));

    let provider = Arc::new(NodeWalletProvider::new());
    let error = maybe_enable_dbft_consensus(&configured, &settings, &system, Some(&provider), None)
        .expect_err("missing wallet must fail");
    assert!(error.to_string().contains("requires a loaded wallet"));

    let mismatched = dbft_settings(&root, settings.network.wrapping_add(1));
    let error = maybe_enable_dbft_consensus(&mismatched, &settings, &system, None, None)
        .expect_err("network mismatch must fail before provider setup");
    assert!(error.to_string().contains("network mismatch"));

    system.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread")]
async fn dbft_startup_rejects_a_wallet_without_the_next_validator_key() {
    let settings = validator_settings(&[0x41; 32]);
    let system = NeoSystem::new(settings.clone(), None, None).expect("neo system");
    let provider = Arc::new(NodeWalletProvider::new());
    provider.set_wallet(Some(wallet(&settings, &[0x42; 32])));

    let root = tempfile::tempdir().unwrap();
    let error = maybe_enable_dbft_consensus(
        &dbft_settings(&root, settings.network),
        &settings,
        &system,
        Some(&provider),
        None,
    )
    .expect_err("a non-validator key must not start dBFT");
    assert!(
        error
            .to_string()
            .contains("requires an unlocked validator key")
    );

    system.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread")]
async fn dbft_startup_accepts_the_next_validator_key_even_without_auto_start() {
    let settings = validator_settings(&[0x43; 32]);
    let system = NeoSystem::new(settings.clone(), None, None).expect("neo system");
    let wallet: Arc<dyn CoreWallet> = wallet(&settings, &[0x43; 32]);
    ensure_wallet_can_validate(&system, &wallet).expect("shared validator preflight");
    let provider = Arc::new(NodeWalletProvider::new());
    provider.set_wallet(Some(wallet));

    let root = tempfile::tempdir().unwrap();
    maybe_enable_dbft_consensus(
        &dbft_settings(&root, settings.network),
        &settings,
        &system,
        Some(&provider),
        None,
    )
    .expect("manual-start validator mode still requires and accepts signing authority");

    let watermark = root.path().join(format!(
        "consensus-watermark-{:08x}.jsonl",
        settings.network
    ));
    assert!(watermark.is_file());
    assert!(watermark.with_extension("jsonl.lease").is_file());

    system.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_standby_admits_only_the_configured_account_before_election() {
    use crate::config::{NodeConfig, NodeRole};
    use crate::consensus::build_consensus_signer;
    use neo_execution::Contract;
    let settings = validator_settings(&[0x41; 32]);
    let current = settings.standby_committee[0].clone();
    let candidate = validator_settings(&[0x42; 32]).standby_committee[0].clone();
    let system = NeoSystem::new(settings.clone(), None, None).unwrap();
    let provider = Arc::new(NodeWalletProvider::new());
    let signer_wallet = wallet(&settings, &[0x42; 32]);
    provider.set_wallet(Some(signer_wallet.clone()));
    let root = tempfile::tempdir().unwrap();
    let mut config = NodeConfig::parse_deployment(
        "[dbft]\nenabled = true\nauto_start = true",
        None,
        Some(NodeRole::Candidate),
    )
    .unwrap();
    config.role_public_key = Some(neo_cryptography::Hex::encode(candidate.as_bytes()));
    let mut dbft = config.dbft_settings(&settings).unwrap().unwrap();
    dbft.recovery_logs = root.path().join("recovery").display().to_string();
    let signer = build_consensus_signer(&system, &dbft, None, Some(&provider))
        .expect("an authorized candidate can wait off the validator set");
    let account = |key| Contract::create_signature_contract(key).script_hash();
    assert!(signer.can_sign(&account(candidate.clone())));
    signer_wallet.create_account(&[0x41; 32]).unwrap();
    assert!(!signer.can_sign(&account(current)));
    drop(signer);
    provider.set_wallet(Some(wallet(&settings, &[0x41; 32])));
    let error = build_consensus_signer(&system, &dbft, None, Some(&provider))
        .err()
        .unwrap();
    assert!(error.to_string().contains("role_public_key"), "{error}");
    system.shutdown().await.unwrap();
}

async fn wait_for_round_status(
    monitor: &crate::ops::role::RoleMonitor,
    system: &NeoSystem,
    expected: &str,
) {
    use std::time::Duration;
    let result = tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            monitor.update(system, None, None);
            if monitor.status().state == expected {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        result.is_ok(),
        "expected {expected}, got {:?}",
        monitor.status()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn devnet_health_sees_a_round_that_started_after_the_election_sample() {
    check_round_change(crate::config::NodeRole::Consensus, true, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn devnet_health_stops_counting_a_signer_between_samples() {
    check_round_change(crate::config::NodeRole::Consensus, true, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_health_sees_round_changes_without_publishing_votes() {
    use crate::config::NodeRole;
    for role in [NodeRole::Candidate, NodeRole::Consensus] {
        for stop in [true, false] {
            check_round_change(role, false, stop).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn newer_election_sample_drops_a_stopped_consensus_worker() {
    check_newer_election(crate::config::NodeRole::Consensus, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn newer_election_sample_drops_a_stopped_candidate_worker() {
    check_newer_election(crate::config::NodeRole::Candidate, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn newer_election_sample_keeps_observer_candidate_readiness() {
    check_newer_election(crate::config::NodeRole::Candidate, false).await;
}

async fn check_newer_election(node_role: crate::config::NodeRole, signing: bool) {
    use crate::config::NodeConfig;
    use crate::consensus::DbftConsensusController;
    use crate::ops::health::{HealthState, HealthThresholds, readiness};
    use crate::ops::role::RoleMonitor;
    use neo_protocol::{Hardfork, contract_scripts::Contract, get_sign_data, payloads::Block};
    use neo_wallets::MultiSigWitnessBuilder;
    use std::time::{Duration, Instant};
    use tokio::sync::RwLock;

    let key = [0x41; 32];
    let mut settings = validator_settings(&key);
    settings.seed_list.clear();
    let system = NeoSystem::new(settings.clone(), None, None).unwrap();
    let mut config = NodeConfig::parse_deployment(
        if signing {
            "[dbft]\nenabled=true\nauto_start=true\nmin_sync_peers=0"
        } else {
            ""
        },
        None,
        Some(node_role),
    )
    .unwrap();
    config.role_public_key = Some(neo_cryptography::Hex::encode(
        settings.standby_committee[0].as_bytes(),
    ));
    let monitor = RoleMonitor::install(&system, &config).unwrap().unwrap();
    let root = tempfile::tempdir().unwrap();
    if signing {
        let mut dbft = config.dbft_settings(&settings).unwrap().unwrap();
        dbft.recovery_logs = root.path().join("recovery").display().to_string();
        let provider = Arc::new(NodeWalletProvider::new());
        provider.set_wallet(Some(wallet(&settings, &key)));
        maybe_enable_dbft_consensus(&Some(dbft), &settings, &system, Some(&provider), None)
            .unwrap();
        wait_for_round_status(&monitor, &system, "validating").await;
    }

    // The metrics pump publishes H0 before observing the election. Commit
    // H1 in between, keeping both observations fresh and the chain at H1.
    let state = Arc::new(RwLock::new(HealthState {
        devnet_member: node_role == crate::config::NodeRole::Candidate,
        role: Some(monitor.clone()),
        height_sampled_at: Some(Instant::now()),
        ..Default::default()
    }));
    let genesis = system.genesis_block();
    let mut block = Block::new();
    block.header.set_index(1);
    block.header.set_prev_hash(genesis.hash());
    block
        .header
        .set_timestamp(genesis.header.timestamp() + u64::from(settings.milliseconds_per_block));
    block
        .header
        .set_version(u32::from(settings.is_hardfork_enabled(Hardfork::HfIara, 1)));
    block
        .header
        .set_next_consensus(*genesis.header.next_consensus());
    block.rebuild_merkle_root();
    let contract = Contract::create_multi_sig_contract(1, &settings.standby_committee);
    let mut witness = MultiSigWitnessBuilder::from_contract(&contract).unwrap();
    let data = get_sign_data(&block.header, settings.network).unwrap();
    assert!(
        witness
            .sign_with(&KeyPair::from_private_key(&key).unwrap(), &data)
            .unwrap()
    );
    block.header.witness = witness.build_witness().unwrap();
    system.persist_block(block).unwrap();
    let expected = if signing {
        "validating"
    } else {
        "elected_observer"
    };
    wait_for_round_status(&monitor, &system, expected).await;
    assert_eq!(monitor.status().observed_height, Some(1));
    let limits = HealthThresholds::with_max_header_lag(0);
    let (status, live) = readiness(&state, limits, false).await;
    assert_eq!(status, 200, "{live}");
    assert_eq!(live["current_height"], 0);
    assert_eq!(live["role_sample_current"], false);
    assert_eq!(live["role_status"]["state"], expected);
    assert!(live.get("consensus").is_none());
    if signing {
        assert_eq!(live["role_status"]["signing_height"], 2);
        let controller = system
            .get_service::<DbftConsensusController>()
            .unwrap()
            .unwrap();
        assert!(controller.stop_async(Duration::from_secs(2)).await);
    }
    let (status, body) = readiness(&state, limits, false).await;
    let metrics = scrape_member_metrics(state, limits).await;
    assert!(
        monitor.status().ready,
        "readers must not replace the cached election"
    );
    system.shutdown().await.unwrap();
    assert_eq!(body["sample_status"], "fresh");
    assert_eq!(body["role_sample_current"], false);
    assert_eq!(body["role_status"]["observed_height"], 1);
    assert!(body.get("consensus").is_none());
    assert_eq!(status.as_u16(), if signing { 503 } else { 200 }, "{body}");
    let role = &body["role_status"];
    assert_eq!(role["state"], if signing { "stopped" } else { expected });
    assert_eq!(role["ready"], !signing);
    assert_eq!(role["dbft_running"], false);
    assert!(role["signing_height"].is_null());
    for (name, value) in [("sample_current", 0), ("ready", u8::from(!signing))] {
        let line = format!("neo_node_role_{name}{{role=\"{node_role}\"}} {value}");
        assert!(metrics.lines().any(|m| m == line), "{line}");
    }
}

async fn scrape_member_metrics(
    state: Arc<tokio::sync::RwLock<crate::ops::health::HealthState>>,
    limits: crate::ops::health::HealthThresholds,
) -> String {
    use crate::ops::health::{DEFAULT_BIND, serve_health_with_thresholds};
    use tokio_util::sync::CancellationToken;

    let listener = tokio::net::TcpListener::bind((DEFAULT_BIND, 0))
        .await
        .unwrap();
    let url = format!("http://{}/metrics", listener.local_addr().unwrap());
    let stop = CancellationToken::new();
    let shutdown = stop.clone().cancelled_owned();
    let server = serve_health_with_thresholds(listener, limits, false, state, shutdown);
    let scrape = async {
        let metrics = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(3))
            .build()
            .unwrap()
            .get(url)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap();
        stop.cancel();
        metrics
    };
    let (result, metrics) = tokio::join!(server, scrape);
    result.unwrap();
    metrics
}

async fn check_round_change(
    node_role: crate::config::NodeRole,
    devnet_member: bool,
    stop_actor: bool,
) {
    use crate::config::NodeConfig;
    use crate::consensus::{DbftConsensusController, DbftRound};
    use crate::ops::health::{HealthState, HealthThresholds, readiness};
    use crate::ops::role::RoleMonitor;
    use std::time::{Duration, Instant};
    use tokio::sync::RwLock;

    let key = [0x41; 32];
    let settings = validator_settings(&key);
    let system = NeoSystem::new(settings.clone(), None, None).unwrap();
    let mut config = NodeConfig::parse_deployment(
        "[dbft]\nenabled=true\nauto_start=true",
        None,
        Some(node_role),
    )
    .unwrap();
    config.role_public_key = Some(neo_cryptography::Hex::encode(
        settings.standby_committee[0].as_bytes(),
    ));
    config.dbft.as_mut().unwrap().min_sync_peers = Some(0);
    let monitor = RoleMonitor::install(&system, &config).unwrap().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut configured = config.dbft_settings(&settings).unwrap().unwrap();
    configured.recovery_logs = root.path().join("recovery").display().to_string();
    let provider = Arc::new(NodeWalletProvider::new());
    provider.set_wallet(Some(wallet(&settings, &key)));
    maybe_enable_dbft_consensus(&Some(configured), &settings, &system, Some(&provider), None)
        .unwrap();
    let controller = system
        .get_service::<DbftConsensusController>()
        .unwrap()
        .unwrap();
    wait_for_round_status(&monitor, &system, "validating").await;
    let state = Arc::new(RwLock::new(HealthState {
        devnet_member,
        role: Some(monitor.clone()),
        height_sampled_at: Some(Instant::now()),
        ..Default::default()
    }));
    let limits = HealthThresholds::with_max_header_lag(0);
    if stop_actor {
        assert!(controller.stop_async(Duration::from_secs(2)).await);
        assert!(monitor.status().ready); // the previous sample still said validating
    } else {
        // Freeze the election sample while the signer is waiting. Let the
        // actor catch up without running the periodic sampler a second time.
        system.context().enable_fast_sync_mode();
        monitor.update(&system, None, None);
        assert_eq!(monitor.status().state, "waiting_for_round");
        system.context().disable_fast_sync_mode();
        tokio::time::timeout(Duration::from_secs(3), async {
            while !matches!(
                controller.round_at(0),
                Some(DbftRound::Validating { height: 1, .. })
            ) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(!monitor.status().ready);
    }

    let (code, body) = readiness(&state, limits, false).await;
    let metrics = scrape_member_metrics(state.clone(), limits).await;
    let before = monitor.status();
    if !stop_actor {
        state.write().await.height_sampled_at = Some(Instant::now() - Duration::from_secs(10));
        let (stale, report) = readiness(&state, limits, false).await;
        assert_eq!(stale, 503);
        assert_eq!(report["role_sample_current"], false);
        assert!(report.get("consensus").is_none());
        assert!(controller.stop_async(Duration::from_secs(2)).await);
    }
    system.shutdown().await.unwrap();

    assert_eq!(body["role_sample_current"], true);
    assert_eq!(code.as_u16(), if stop_actor { 503 } else { 200 }, "{body}");
    if !devnet_member {
        assert!(body.get("consensus").is_none());
    }
    let role = &body["role_status"];
    assert_eq!(role["ready"], !stop_actor);
    assert_eq!(role["dbft_running"], !stop_actor);
    assert_eq!(role["signing_height"].as_u64(), (!stop_actor).then_some(1));
    // Both observations concern the same election. The ready gauge follows
    // the live signer, independent of unrelated endpoint readiness checks.
    let role_ready = u8::from(role["ready"].as_bool().unwrap());
    for (name, expected) in [("sample_current", 1), ("ready", role_ready)] {
        let gauge = format!("neo_node_role_{name}{{role=\"{node_role}\"}}");
        let observed = metrics.lines().find(|line| line.starts_with(&gauge));
        let expected = format!("{gauge} {expected}");
        assert_eq!(observed, Some(expected.as_str()));
    }
    assert_eq!(
        before.ready, stop_actor,
        "probing must not modify the cached role"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_health_distinguishes_observation_standby_and_a_live_round() {
    use crate::config::{NodeConfig, NodeRole};
    use crate::consensus::DbftConsensusController;
    use crate::ops::role::RoleMonitor;
    use std::time::Duration;

    let settings = validator_settings(&[0x41; 32]);
    use NodeRole::{Candidate, Consensus};
    for (role, key, sign, min_peers, expected, ready) in [
        (Candidate, 0x41, false, 0, "elected_observer", true),
        (Candidate, 0x42, false, 0, "observer", true),
        (Candidate, 0x42, true, 1, "waiting_for_round", false),
        (Candidate, 0x42, true, 0, "standby", true),
        (Candidate, 0x41, true, 0, "validating", true),
        (Consensus, 0x42, true, 0, "standby", false),
        (Consensus, 0x41, true, 0, "validating", true),
    ] {
        let system = NeoSystem::new(settings.clone(), None, None).unwrap();
        let identity = validator_settings(&[key; 32]).standby_committee[0].clone();
        let mut config = NodeConfig::parse_deployment(
            if sign {
                "[dbft]\nenabled=true\nauto_start=true"
            } else {
                ""
            },
            None,
            Some(role),
        )
        .unwrap();
        config.role_public_key = Some(neo_cryptography::Hex::encode(identity.as_bytes()));
        config.dbft.as_mut().unwrap().min_sync_peers = Some(min_peers);
        let monitor = RoleMonitor::install(&system, &config).unwrap().unwrap();
        let root = tempfile::tempdir().unwrap();
        let mut configured = config.dbft_settings(&settings).unwrap();
        if let Some(dbft) = configured.as_mut() {
            dbft.recovery_logs = root.path().join("recovery").display().to_string();
        }
        let provider = Arc::new(NodeWalletProvider::new());
        let loaded = wallet(&settings, &[key; 32]);
        provider.set_wallet(Some(loaded.clone()));
        if role == Consensus && key == 0x42 {
            let mut unpinned = configured.clone().unwrap();
            unpinned.role.as_mut().unwrap().account = None;
            assert!(
                crate::consensus::build_consensus_signer(&system, &unpinned, None, Some(&provider))
                    .is_err()
            );
        }
        maybe_enable_dbft_consensus(&configured, &settings, &system, Some(&provider), None)
            .unwrap();
        let controller = system.get_service::<DbftConsensusController>().unwrap();
        // Spawning the task alone cannot make standby ready. Wait for a
        // completed election check when the initial peer gate is open.
        wait_for_round_status(&monitor, &system, expected).await;
        let status = serde_json::to_value(monitor.status()).unwrap();
        assert_eq!(status["state"], expected, "{status}");
        assert_eq!(status["ready"], ready);
        assert_eq!(status["validator_for_next_block"], key == 0x41);
        assert_eq!(status["committee"], key == 0x41);
        assert_eq!(status["dbft_running"], sign);
        assert_eq!(
            status["signing_height"].as_u64(),
            (sign && key == 0x41).then_some(1)
        );
        assert!(
            !status
                .to_string()
                .contains(config.role_public_key.as_ref().unwrap())
        );
        if let Some(controller) = controller {
            if expected == "standby" {
                let password = "temporary-test-wallet";
                assert!(loaded.unlock(password).unwrap());
                loaded.lock();
                wait_for_round_status(&monitor, &system, "signer_unavailable").await;
                assert!(!monitor.status().ready);
                let locked = serde_json::to_value(monitor.status()).unwrap();
                assert!(locked["signing_height"].is_null());
                assert_eq!(locked["validator_for_next_block"], false);
                // Restarting the actor must not inherit a ready standby round.
                assert!(controller.stop_async(Duration::from_secs(2)).await);
                monitor.update(&system, None, None);
                assert_eq!(monitor.status().state, "stopped");
                assert!(controller.start());
                wait_for_round_status(&monitor, &system, "signer_unavailable").await;
                assert!(loaded.unlock(password).unwrap());
                wait_for_round_status(&monitor, &system, expected).await;
                assert_eq!(monitor.status().ready, ready);
            }
            if min_peers == 0 {
                system.context().enable_fast_sync_mode();
                // Do not run the metrics pump. A console read between two
                // samples must already revoke the old signing decision.
                #[cfg(feature = "admin")]
                {
                    let (live, progress) = monitor.live_status();
                    assert_eq!(live.state, "waiting_for_round");
                    assert!(!live.ready);
                    assert!(progress.is_none());
                    let live = serde_json::to_value(live).unwrap();
                    assert_eq!(live["dbft_running"], true);
                    assert!(live["signing_height"].is_null());
                    let health = monitor.status();
                    assert_eq!(health.state, "waiting_for_round");
                    assert!(!health.ready);
                    assert!(serde_json::to_value(health).unwrap()["signing_height"].is_null());
                }
                monitor.update(&system, None, None);
                assert!(!monitor.status().ready);
                assert_eq!(monitor.status().state, "waiting_for_round");
                system.context().disable_fast_sync_mode();
                wait_for_round_status(&monitor, &system, expected).await;
                assert_eq!(monitor.status().ready, ready);
                let mut ahead = neo_protocol::payloads::Header::new();
                ahead.set_index(1);
                system.context().header_cache().reset_to_tip(Some(ahead));
                assert!(!monitor.status().ready);
                monitor.update(&system, None, None);
                assert_eq!(monitor.status().state, "waiting_for_round");
                assert!(!monitor.status().ready);
                system.context().header_cache().reset_to_tip(None);
                wait_for_round_status(&monitor, &system, expected).await;
                assert_eq!(monitor.status().ready, ready);
            }
            assert!(controller.stop_async(Duration::from_secs(2)).await);
            #[cfg(feature = "admin")]
            {
                let (live, progress) = monitor.live_status();
                assert_eq!(live.state, "stopped");
                assert!(!live.ready);
                assert!(progress.is_none());
                let live = serde_json::to_value(live).unwrap();
                assert_eq!(live["dbft_running"], false);
                assert!(live["signing_height"].is_null());
            }
            monitor.update(&system, None, None);
            assert!(!monitor.status().ready);
        }
        system.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_checks_the_bound_wallet_and_recovers_without_a_new_block() {
    use crate::config::{NodeConfig, NodeRole, SignerProviderKind};
    use crate::consensus::{DbftConsensusController, build_consensus_signer};
    use crate::keystore::signing_provider::{ActiveSignerBackend, initialize_signer_service};
    use crate::ops::role::RoleMonitor;
    use neo_keystore::signing::SecurityLevel;
    use std::time::Duration;

    // No other validators are running, so a locked signer must recover at h+1
    // even if no new block can arrive.
    let mut settings = validator_settings(&[0x41; 32]);
    for key in [0x43, 0x44, 0x45] {
        settings
            .standby_committee
            .push(validator_settings(&[key; 32]).standby_committee.remove(0));
    }
    settings.validators_count = 4;
    let system = NeoSystem::new(settings.clone(), None, None).unwrap();
    let root = tempfile::tempdir().unwrap();
    let key = KeyPair::from_private_key(&[0x41; 32]).unwrap();
    let public = neo_cryptography::Hex::encode(key.compressed_public_key());
    let mut config = NodeConfig::parse_deployment(
        &format!(
            r#"
role_public_key = "{public}"
[dbft]
enabled = true
auto_start = true
min_sync_peers = 0
[signer_service]
enabled = true
quota_limit_units = 100
[[signer_service.providers]]
enabled = true
default = true
id = "local"
type = "nep6"
security_level = "software"
purposes = ["consensus"]
canonical_encodings = ["neo-n3-sign-data-v1"]
algorithms = ["ecdsa-p256-sha256"]
[[signer_service.providers.keys]]
key_id = "candidate"
version = 1
account = "{}"
public_key_hex = "{public}"
purposes = ["consensus"]
"#,
            key.get_script_hash()
        ),
        None,
        Some(NodeRole::Candidate),
    )
    .unwrap();
    config.signer_service.as_mut().unwrap().state_path =
        root.path().join("signer").display().to_string();
    let mut dbft = config.dbft_settings(&settings).unwrap().unwrap();
    dbft.recovery_logs = root.path().join("recovery").display().to_string();
    let loaded = wallet(&settings, &[0x42; 32]);
    let provider = Arc::new(NodeWalletProvider::new());
    provider.set_wallet(Some(loaded.clone()));
    let runtime = initialize_signer_service(
        config.signer_service.as_ref(),
        settings.network,
        Some(&provider),
        Some(ActiveSignerBackend {
            kind: SignerProviderKind::Nep6,
            security_level: SecurityLevel::Software,
            hardware_attested: false,
        }),
    )
    .unwrap()
    .unwrap();
    // An unrelated unlocked wallet key cannot satisfy this provider binding.
    let error = build_consensus_signer(&system, &dbft, Some(&runtime), Some(&provider))
        .err()
        .expect("missing bound account");
    assert!(error.to_string().contains("role_public_key"), "{error}");
    loaded.create_account(&[0x41; 32]).unwrap();
    let password = "temporary-test-wallet";
    assert!(loaded.unlock(password).unwrap());
    let monitor = RoleMonitor::install(&system, &config).unwrap().unwrap();
    maybe_enable_dbft_consensus(
        &Some(dbft),
        &settings,
        &system,
        Some(&provider),
        Some(&runtime),
    )
    .unwrap();
    let controller = system
        .get_service::<DbftConsensusController>()
        .unwrap()
        .unwrap();
    wait_for_round_status(&monitor, &system, "validating").await;
    loaded.lock();
    wait_for_round_status(&monitor, &system, "signer_unavailable").await;
    assert!(!monitor.status().ready);
    // Allow one failed readmission before the account becomes available.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(loaded.unlock(password).unwrap());
    wait_for_round_status(&monitor, &system, "validating").await;
    assert!(monitor.status().ready);
    assert_eq!(monitor.status().observed_height, Some(0));
    assert!(controller.stop_async(Duration::from_secs(2)).await);
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn contract_management_integrity_validates_the_native_snapshot() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("neo system");
    validate_contract_management_integrity(&system).expect("native snapshot integrity");
    system.shutdown().await.expect("shutdown");
}

#[test]
fn rpc_transport_legacy_json_uses_the_selected_server_and_loaded_tls() {
    let servers = serde_json::json!({"Servers": [
        {"Network":1,"BindAddress":"0.0.0.0","RpcUser":"fixture","RpcPass":"fixture-pass","SslCert":"server.pem"},
        {"Network":2,"BindAddress":"[::1]","RpcUser":"fixture","RpcPass":"fixture-pass"}
    ]});
    for source in [
        servers.clone(),
        serde_json::json!({"PluginConfiguration":servers}),
    ] {
        let remote = parse_rpc_server_config(Some(source.clone()), 1).unwrap();
        assert_eq!(remote.ssl_cert, "server.pem");
        let err = RpcServer::validate_auth_transport(remote.bind_address, &remote.rpc_user, false)
            .expect_err("a configured path cannot substitute for loaded TLS on a live listener");
        assert_eq!(err.code(), -32603);
        RpcServer::validate_auth_transport(remote.bind_address, &remote.rpc_user, true).unwrap();
        let local = parse_rpc_server_config(Some(source), 2).unwrap();
        RpcServer::validate_auth_transport(local.bind_address, &local.rpc_user, false).unwrap();
    }
}

#[tokio::test]
async fn only_live_rpc_prepares_its_selected_wallet_directory() {
    let temp = tempfile::tempdir().unwrap();
    let storage = temp.path().join("ledger");
    let custom = temp.path().join("custom");
    let mut cfg = NodeConfig::built_in_profile("testnet").unwrap();
    cfg.storage.path = Some(storage.display().to_string());
    let protocol = cfg.protocol_settings();
    for (directory, expected) in [
        (Some(String::new()), None),
        (Some(custom.display().to_string()), Some(custom)),
        (None, Some(storage.join("wallets"))),
    ] {
        cfg.rpc.wallet_directory = directory;
        preflight_rpc_tls(&cfg, &protocol).await.unwrap();
        let plugin = cfg.build_rpc_server_plugin_config_value(&protocol).unwrap();
        let settings = parse_rpc_server_config(plugin, protocol.network).unwrap();
        assert!(!storage.exists());
        if let Some(path) = &expected {
            assert!(!path.exists());
        }
        prepare_rpc_wallet_directory(&settings);
        if let Some(path) = expected {
            assert!(path.is_dir());
        } else {
            assert!(settings.wallet_directory.is_empty());
            assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
        }
    }
}

#[tokio::test]
async fn rpc_transport_preflight_loads_pem_only_for_enabled_rpc() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("server.pem");
    let mut cfg = NodeConfig::default();
    cfg.rpc.tls_cert_file = Some(format!("  {}  ", path.display()));
    let wallet_directory = dir.path().join("missing-wallets");
    cfg.rpc.wallet_directory = Some(wallet_directory.display().to_string());
    let settings = ProtocolSettings::testnet();
    preflight_rpc_tls(&cfg, &settings).await.unwrap();

    cfg.rpc.enabled = true;
    cfg.rpc.bind_address = Some("0.0.0.0".into());
    cfg.rpc.rpc_user = Some("fixture-user".to_string().into());
    cfg.rpc.rpc_pass = Some("fixture-pass".to_string().into());
    for (body, expected) in [
        (None, "failed to read TLS certificate"),
        (Some(""), "no PEM TLS certificates"),
        (Some("not a certificate"), "no PEM TLS certificates"),
    ] {
        if let Some(body) = body {
            std::fs::write(&path, body).unwrap();
        }
        crate::startup::validate_node_config(&cfg, None, None, &settings, false)
            .expect("preview only checks for configured TLS");
        let err = preflight_rpc_tls(&cfg, &settings)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("RPC TLS configuration error") && err.contains(expected),
            "{err}"
        );
        assert!(!err.contains("fixture-"));
        assert!(!wallet_directory.exists());
    }
    cfg.rpc.tls_cert_file = None;
    cfg.rpc.bind_address = Some("[::1]".into());
    preflight_rpc_tls(&cfg, &settings).await.unwrap();
}

#[test]
fn rpc_session_limit_is_checked_only_for_the_selected_network() {
    for enabled in [true, false] {
        for limit in [serde_json::json!(0), serde_json::json!("-1")] {
            let input = serde_json::json!({"Servers":[
                {"Network":1,"SessionEnabled":enabled,"MaxSessions":limit},
                {"Network":2,"SessionEnabled":enabled,"MaxSessions":32}
            ]});
            let settings = RpcServerSettings::parse(Some(&input)).unwrap();
            let err = resolve_server_config_for_startup(&settings, 1, None).unwrap_err();
            assert!(err.to_string().contains("MaxSessions"));
            let selected = resolve_server_config_for_startup(&settings, 2, None).unwrap();
            assert_eq!(selected.max_sessions, 32);
        }
    }
}

#[test]
fn explicit_rpc_config_missing_network_fails_closed() {
    let json = serde_json::json!({
        "PluginConfiguration": {
            "Servers": [
                {
                    "Network": 111111,
                    "BindAddress": "127.0.0.1",
                    "Port": 10332
                }
            ]
        }
    });
    let parsed = RpcServerSettings::parse(Some(&json)).expect("load valid rpc config");

    let err = resolve_server_config_for_startup(&parsed, 999_999, Some("custom-rpc.json"))
        .expect_err("explicit rpc config without matching network must fail closed");
    assert!(err.to_string().contains("999999"));
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mdbx_rpc_reads_fail_cleanly_and_recover_after_reader_exhaustion() {
    use neo_execution::{NeoToken, native::LedgerContract};
    use neo_primitives::{UInt160, UInt256, WitnessScope};
    use neo_protocol::{
        payloads::{Signer, Transaction},
        witness::Witness,
    };
    use neo_rpc_server::{RpcHandler, RpcServerConfig};
    use neo_storage::persistence::providers::{MdbxConfig, MdbxStoreProvider, TieringPolicy};
    use neo_system::state_service::{StateServiceSettings, UnhandledExceptionPolicy};
    use serde_json::json;

    // A private, throwaway environment. No listeners or block processing.
    let temp = tempfile::tempdir().unwrap();
    let mut config = MdbxConfig::default();
    config.storage.path = temp.path().to_owned();
    config.max_map_size = 256 * 1024 * 1024;
    config.growth_step = 16 * 1024 * 1024;
    config.max_readers = 8;
    config.tiering = TieringPolicy::InlineOnly;
    let mut settings = ProtocolSettings::testnet();
    settings.seed_list.clear();
    let state_settings = StateServiceSettings {
        full_state: true,
        path: temp.path().join("state").to_string_lossy().into_owned(),
        network: settings.network,
        auto_verify: false,
        max_find_result_items: 100,
        exception_policy: UnhandledExceptionPolicy::StopPlugin,
    };
    let system = NeoSystem::new_with_state_service(
        settings,
        Some(Arc::new(MdbxStoreProvider::new(config))),
        Some(temp.path().to_string_lossy().into_owned()),
        Some(state_settings),
    )
    .unwrap();
    let rpc = RpcServer::new(system.clone(), RpcServerConfig::default());
    let mut handlers = RpcServerBlockchain::register_handlers();
    handlers.extend(RpcServerSmartContract::register_handlers());
    handlers.extend(RpcServerState::register_handlers());
    let store = system.store();
    let genesis = system.context().genesis_block().hash();
    let absent = json!(UInt256::zero().to_string());
    let mut tx = Transaction::new();
    tx.set_nonce(12);
    tx.set_script(vec![0x11]);
    tx.set_valid_until_block(2);
    tx.set_signers(vec![Signer::new(UInt160::zero(), WitnessScope::GLOBAL)]);
    tx.set_witnesses(vec![Witness::empty()]);
    let in_pool = json!(tx.hash().to_string());
    assert!(system.mempool().lock().insert_unverified(tx));

    let limit = store.mdbx_stats().unwrap().readers_max;
    let mut holders = Vec::new();
    for _ in 0..limit {
        let Ok(view) = store.try_snapshot() else {
            break;
        };
        holders.push(view);
    }
    let held = holders.len();
    assert!(held > 0 && store.try_snapshot().is_err());
    let high = store.mdbx_stats().unwrap().readers_used;
    eprintln!("configured=8 actual={limit} held={held} high={high}");
    let call = |name: &str, args: &[Value]| {
        let handler = RpcHandler::find(&handlers, name).unwrap();
        match handler.raw_callback() {
            Some(raw) => raw(&rpc, args).map(|_| ()),
            None => (handler.callback())(&rpc, args).map(|_| ()),
        }
        .map_err(|e| e.code())
    };
    let account = json!(UInt160::zero().to_string());
    let state_args = vec![
        json!(UInt256::from([0x77; 32]).to_string()),
        account.clone(),
        json!("DA=="),
    ];
    let cases = [
        ("getunclaimedgas", vec![account.clone()], None),
        ("getstateroot", vec![json!(9999)], Some(-106)),
        ("getproof", state_args.clone(), Some(-106)),
        ("getstate", state_args.clone(), Some(-106)),
        ("findstates", state_args, Some(-106)),
        (
            "experimental_getstoragewithproof",
            vec![account, json!("DA=="), json!(9999)],
            Some(-106),
        ),
        (
            "findstorage",
            vec![json!(LedgerContract::ID), json!("DA==")],
            None,
        ),
        (
            "getstorage",
            vec![json!(LedgerContract::ID), json!("DA==")],
            None,
        ),
        (
            "getstorage",
            vec![json!(NeoToken::contract_hash().to_string()), json!("FA==")],
            Some(-104),
        ),
        ("getcommittee", vec![], None),
        ("getnextblockvalidators", vec![], None),
        ("getcandidates", vec![], None),
        ("getnativecontracts", vec![], None),
        ("getblockcount", vec![], None),
        ("getblockheadercount", vec![], None),
        ("getbestblockhash", vec![], None),
        ("getblockhash", vec![json!(0)], None),
        (
            "getblockheader",
            vec![json!(genesis.to_string()), json!(false)],
            None,
        ),
        (
            "getrawtransaction",
            vec![absent.clone(), json!(false)],
            Some(-103),
        ),
        ("gettransactionheight", vec![absent], Some(-103)),
        ("getrawmempool", vec![json!(true)], None),
        ("getcontractstate", vec![json!(42)], Some(-102)),
        (
            "getcontractstate",
            vec![json!(UInt160::zero().to_string())],
            Some(-102),
        ),
    ];
    // These reads require no database slot.
    assert!(call("getstateheight", &[]).is_ok());
    assert!(call("getrawmempool", &[]).is_ok());
    assert!(call("getrawtransaction", &[in_pool, json!(false)]).is_ok());
    assert_eq!(
        call("getcontractstate", &[json!("InvalidContractName")]),
        Err(-32602)
    );
    for name in [
        "getunclaimedgas",
        "getstateroot",
        "getproof",
        "getstate",
        "findstates",
        "experimental_getstoragewithproof",
    ] {
        assert_eq!(call(name, &[]), Err(-32602), "{name}");
    }
    for name in ["getstorage", "findstorage"] {
        assert_eq!(
            call(name, &[json!("InvalidContractName"), json!("DA==")]),
            Err(-32602)
        );
        assert_eq!(
            call(name, &[json!(LedgerContract::ID), json!("!")]),
            Err(-32602)
        );
    }
    assert_eq!(
        call(
            "findstorage",
            &[json!(LedgerContract::ID), json!("DA=="), json!("FA==")]
        ),
        Err(-32602)
    );
    for (name, args, _) in &cases {
        assert_eq!(call(name, args), Err(-32603), "{name}");
    }
    // One free slot must suffice even for multi-key reads and proof lookups.
    drop(holders.pop());
    for (name, args, expected) in &cases {
        assert_eq!(call(name, args).err(), *expected, "recovered {name}");
    }
    holders.clear();
    assert_eq!(store.mdbx_stats().unwrap().readers_used, high);
    for _ in 0..held {
        holders.push(store.try_snapshot().unwrap());
    }
    holders.clear();
    drop(rpc);
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn register_node_rpc_handlers_hides_experimental_methods_by_default() {
    let default_system =
        NeoSystem::new(ProtocolSettings::default(), None, None).expect("neo system");
    let mut default_server = RpcServer::new(
        Arc::clone(&default_system),
        neo_rpc_server::RpcServerConfig::default(),
    );
    register_node_rpc_handlers(
        &mut default_server,
        RpcServerSmartContract::register_handlers(),
        false,
    );
    register_node_rpc_handlers(
        &mut default_server,
        RpcServerWallet::register_handlers(),
        false,
    );
    assert!(default_server.is_method_registered("invokefunction"));
    assert!(default_server.is_method_registered("calculatenetworkfee"));
    for experimental in [
        "experimental_debugtracescript",
        "experimental_agentsimulatetransaction",
        "experimental_agentpolicyregister",
        "experimental_agentpolicyrevoke",
        "experimental_agentpolicyevaluate",
        "experimental_agentpolicyaudit",
    ] {
        assert!(
            !default_server.is_method_registered(experimental),
            "default node must not expose {experimental}"
        );
    }

    let opt_in_system =
        NeoSystem::new(ProtocolSettings::default(), None, None).expect("neo system");
    let mut opt_in_server = RpcServer::new(
        Arc::clone(&opt_in_system),
        neo_rpc_server::RpcServerConfig::default(),
    );
    register_node_rpc_handlers(
        &mut opt_in_server,
        RpcServerSmartContract::register_handlers(),
        true,
    );
    assert!(opt_in_server.is_method_registered("experimental_debugtracescript"));

    default_system.shutdown().await.expect("shutdown");
    opt_in_system.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread")]
async fn temporary_state_root_handler_disable_propagates_to_clones() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("neo system");
    let handlers = neo_system::state_service::StateServiceCommitHandlers::new_with_full_state(
        Arc::new(system.store_cache()),
        true,
        false,
    )
    .expect("state commit handlers");
    let clone = handlers.clone();
    assert!(handlers.is_state_root_enabled());
    assert!(clone.is_state_root_enabled());

    handlers.set_state_root_enabled(false);
    assert!(!handlers.is_state_root_enabled());
    assert!(!clone.is_state_root_enabled());

    system.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread")]
async fn dbft_recovery_writer_lock_blocks_alias_and_external_writer() {
    let root = tempfile::tempdir().expect("tempdir");
    let ledger_dir = root.path().join("ledger");
    let recovery_dir = root.path().join("recovery");
    let settings = validator_settings(&[1; 32]);
    let provider = Arc::new(NodeWalletProvider::new());
    provider.set_wallet(Some(wallet(&settings, &[1; 32])));
    let system = NeoSystem::new(settings.clone(), None, None).expect("neo system");
    let writers = crate::startup::writers::StorageWriters::default();
    writers.acquire(&ledger_dir, "ledger").expect("lock ledger");
    system
        .add_service::<crate::startup::writers::StorageWriters, _>(writers)
        .expect("add writers");

    let mut aliased = dbft_settings(&root, 42).expect("dbft");
    aliased.recovery_logs = ledger_dir.display().to_string();
    let err =
        maybe_enable_dbft_consensus(&Some(aliased), &settings, &system, Some(&provider), None)
            .expect_err("aliased recovery path must be rejected");
    assert!(err.to_string().contains("already in use"), "{err:#}");

    let mut owned = dbft_settings(&root, 42).expect("dbft");
    owned.recovery_logs = recovery_dir.display().to_string();
    maybe_enable_dbft_consensus(&Some(owned), &settings, &system, Some(&provider), None)
        .expect("separate recovery dir acquires lock");

    let held = system
        .get_service::<crate::startup::writers::StorageWriters>()
        .expect("get writers")
        .expect("writers present");
    held.ensure_acquired(&recovery_dir, "dBFT recovery")
        .expect("owning feature may reopen");
    assert!(
        held.ensure_acquired(&ledger_dir, "dBFT recovery").is_err(),
        "different owner must not bypass ledger lock"
    );

    let external = crate::startup::writers::StorageWriters::default();
    assert!(
        external.acquire(&recovery_dir, "restore").is_err(),
        "external writer must be blocked while recovery lock is held"
    );

    system.shutdown().await.expect("shutdown");
}
