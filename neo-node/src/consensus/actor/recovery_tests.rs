use super::*;
use crate::config::{NodeConfig, NodeRole};
use neo_protocol::ProtocolSettings;
use neo_wallets::{KeyPair, Nep6Wallet};
use std::time::Instant;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stalled_current_validator_requests_data_without_changing_view_or_votes() {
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
        seed_list: vec![],
        ..Default::default()
    };
    let mut config = NodeConfig::parse_deployment(
        "[dbft]\nenabled=true\nauto_start=true\nmin_sync_peers=2",
        None,
        Some(NodeRole::Consensus),
    )
    .unwrap();
    config.role_public_key = Some(neo_cryptography::Hex::encode(
        settings.standby_committee[0].as_bytes(),
    ));
    let dir = tempfile::tempdir().unwrap();
    let mut dbft = config.dbft_settings(&settings).unwrap().unwrap();
    dbft.recovery_logs = dir.path().join("log").display().to_string();
    let wallet = Arc::new(Nep6Wallet::create(None, None, Arc::new(settings.clone())));
    wallet.create_account(&[1; 32]).unwrap();
    let system = neo_system::NeoSystem::new(settings, None, None).unwrap();
    let mut actor = ConsensusActor::new(Arc::clone(&system), dbft, wallet);
    let watch = Arc::new(watchdog::Watchdog::new(true, 2));
    actor.watchdog = Some(Arc::clone(&watch));
    let then = Instant::now() - Duration::from_secs(120);
    watch.begin(then, false);
    actor.start_from_chain();
    let mut rx = actor.event_rx.take().unwrap();
    while rx.try_recv().is_ok() {} // startup recovery has its own protocol rules
    let snapshot = |actor: &ConsensusActor| {
        let ctx = actor.service.as_ref().unwrap().context();
        (
            ctx.block_index,
            ctx.view_number,
            ctx.view_start_time,
            ctx.commits.clone(),
            ctx.prepare_responses.clone(),
            ctx.change_views.clone(),
        )
    };
    let before = snapshot(&actor);
    watch.heartbeat(0, true, then);
    actor.heartbeat();
    watch.sample_peers(Some(1), Instant::now());
    actor.recover_stalled_round();
    assert!(rx.try_recv().is_err());
    watch.sample_peers(Some(2), Instant::now());
    system.context().enable_fast_sync_mode();
    actor.recover_stalled_round();
    assert!(rx.try_recv().is_err());
    system.context().disable_fast_sync_mode();
    system.set_draining(true);
    actor.recover_stalled_round();
    assert!(rx.try_recv().is_err());
    system.set_draining(false);
    actor.recover_stalled_round();
    let ConsensusEvent::BroadcastMessage(payload) = rx.try_recv().expect("RecoveryRequest") else {
        panic!("unexpected event")
    };
    assert_eq!(payload.message_type, ConsensusMessageType::RecoveryRequest);
    assert_eq!(payload.block_index, before.0);
    assert_eq!(payload.view_number, before.1);
    assert_eq!(Some(payload.validator_index), actor.my_index);
    assert!(!actor.should_drop_broadcast_message(&payload));
    actor.recover_stalled_round();
    assert!(rx.try_recv().is_err());
    assert_eq!(watch.snapshot(Instant::now()).recovery_requests, 1);
    assert_eq!(before, snapshot(&actor));
    actor.stopping.cancel();
    assert!(actor.should_drop_broadcast_message(&payload));
    drop(actor);
    system.shutdown().await.unwrap();
}
