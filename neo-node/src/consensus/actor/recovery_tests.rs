use super::*;
use crate::config::{NodeConfig, NodeRole};
use neo_protocol::ProtocolSettings;
use neo_wallets::{KeyPair, Nep6Wallet};
use std::time::Instant;

mod missing;

// Produce the actual H1 event from a one-seat private round, without delivering
// the earlier broadcasts. An ordinary file in place of the destination's parent
// makes the durable commit fail on both Windows and Unix, including under root.
fn blocked_finalization(
    dir: &tempfile::TempDir,
) -> (ConsensusActor, ConsensusEvent, tempfile::NamedTempFile) {
    blocked_finalization_with_hashes(dir, Vec::new())
}

fn blocked_finalization_with_hashes(
    dir: &tempfile::TempDir,
    hashes: Vec<UInt256>,
) -> (ConsensusActor, ConsensusEvent, tempfile::NamedTempFile) {
    let settings = ProtocolSettings {
        network: 42,
        validators_count: 1,
        standby_committee: vec![
            KeyPair::from_private_key(&[1; 32])
                .unwrap()
                .get_public_key_point()
                .unwrap(),
        ],
        seed_list: vec![],
        ..Default::default()
    };
    let config = NodeConfig::parse_deployment(
        "[dbft]\nenabled=true\nauto_start=true\nmin_sync_peers=0",
        None,
        Some(NodeRole::Consensus),
    )
    .unwrap();
    let blocker = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
    let mut dbft = config.dbft_settings(&settings).unwrap().unwrap();
    dbft.recovery_logs = blocker
        .path()
        .join("consensus.context")
        .display()
        .to_string();
    let wallet = Arc::new(Nep6Wallet::create(None, None, Arc::new(settings.clone())));
    wallet.create_account(&[1; 32]).unwrap();
    let system = neo_system::NeoSystem::new(settings, None, None).unwrap();
    let mut actor = ConsensusActor::new(system, dbft, wallet);
    actor.recovery_store = None;
    actor.start_from_chain();
    let service = actor.service.as_mut().unwrap();
    service.on_timer_tick(u64::MAX).unwrap();
    service.on_transactions_received(hashes).unwrap();
    assert!(!service.is_running());
    let rx = actor.event_rx.as_mut().unwrap();
    let event = loop {
        let event = rx.try_recv().expect("single-validator final block");
        if matches!(event, ConsensusEvent::BlockCommitted { .. }) {
            break event;
        }
    };
    (actor, event, blocker)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn final_block_authorization_retries_the_original_event_after_temporary_io_failure() {
    let dir = tempfile::tempdir().unwrap();
    let (mut actor, event, blocker) = blocked_finalization(&dir);
    let ConsensusEvent::BlockCommitted {
        block_hash,
        ref block_data,
        ..
    } = event
    else {
        unreachable!()
    };
    let expected = block_data
        .commit_persistence
        .as_ref()
        .unwrap()
        .recovery_state
        .clone();
    let path = actor.recovery_path.clone();
    let system = Arc::clone(&actor.system);
    let mut persisted = system.event_bus().subscribe_persist_completed();
    actor.on_service_event(event).await;
    assert!(!path.exists());
    assert!(actor.pending_block.is_none());
    assert_eq!(system.current_block_index(), 0);
    assert!(persisted.try_recv().is_err());
    blocker.close().unwrap();

    // The dBFT service has already delivered the event and stopped. Only the
    // actor can retry the handoff, without another vote or a fresh proposal.
    let cancel = CancellationToken::new();
    let worker = tokio::spawn(actor.run(cancel.clone(), false));
    let result = tokio::time::timeout(Duration::from_secs(6), persisted.recv()).await;
    cancel.cancel();
    worker.await.unwrap();
    system.shutdown().await.unwrap();
    assert_eq!(
        std::fs::read(&path).expect("durable recovery record"),
        expected
    );
    let block = result.expect("block publication retried").unwrap().block;
    assert_eq!(block.index(), 1);
    assert_eq!(block.hash(), block_hash);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn final_block_authorization_retries_storage_only_with_bounded_backoff() {
    let dir = tempfile::tempdir().unwrap();
    let (mut actor, event, blocker) = blocked_finalization(&dir);
    let mut missing_permit = event.clone();
    let ConsensusEvent::BlockCommitted { block_data, .. } = &mut missing_permit else {
        unreachable!()
    };
    block_data.commit_persistence = None;
    actor.on_service_event(missing_permit).await;
    assert!(actor.pending_authorization.is_none());
    assert!(actor.pending_block.is_none());

    actor.on_service_event(event).await;
    let due = actor.pending_authorization.as_ref().unwrap().due;
    actor
        .retry_final_block(due - Duration::from_millis(1))
        .await;
    assert_eq!(actor.pending_authorization.as_ref().unwrap().due, due);
    for seconds in [1, 2, 4, 8, 16, 30, 30] {
        let retry = actor.pending_authorization.as_ref().unwrap();
        assert_eq!(retry.delay, Duration::from_secs(seconds));
        let due = retry.due;
        actor.retry_final_block(due).await;
        assert!(actor.pending_block.is_none());
        assert!(actor.event_rx.as_mut().unwrap().try_recv().is_err());
    }
    let due = actor.pending_authorization.as_ref().unwrap().due;
    blocker.close().unwrap();
    actor.shadow_canary = Err("test canary unavailable".to_owned());
    actor.retry_final_block(due).await;
    assert!(actor.pending_authorization.is_none());
    assert!(actor.pending_block.is_none());
    assert!(!actor.recovery_path.exists());
    actor.system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn final_block_authorization_drops_stale_or_cancelled_retries() {
    let transitions: [fn(&mut ConsensusActor); 4] = [
        |actor| actor.current_block_index = Some(2),
        |actor| actor.apply_view(1, 1),
        |actor| {
            actor.deactivate(DbftRound::Waiting);
            actor.start_from_chain();
            assert_eq!(actor.current_block_index, Some(1));
        },
        |actor| actor.stopping.cancel(),
    ];
    for transition in transitions {
        let dir = tempfile::tempdir().unwrap();
        let (mut actor, event, blocker) = blocked_finalization(&dir);
        actor.on_service_event(event).await;
        let due = actor.pending_authorization.as_ref().unwrap().due;
        blocker.close().unwrap();
        transition(&mut actor);
        actor.retry_final_block(due).await;
        assert!(actor.pending_authorization.is_none());
        assert!(actor.pending_block.is_none());
        assert!(!actor.recovery_path.exists());
        assert_eq!(actor.system.current_block_index(), 0);
        actor.system.shutdown().await.unwrap();
    }
}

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
