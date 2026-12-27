use super::*;
use neo_p2p::p2p::{
    InventoryType, PeerRef, ProtocolMessage, RemoteNodeCommand, allocate_peer_id,
    payloads::{VersionPayload, inv_payload::MAX_HASHES_COUNT},
};
use neo_system::mempool::BlacklistDimension;

// Recover the actual local Commit, but without the transaction bodies.
fn stopped(dir: &tempfile::TempDir, hashes: Vec<UInt256>) -> ConsensusActor {
    let (mut actor, event, blocker) = blocked_finalization_with_hashes(dir, hashes);
    let ConsensusEvent::BlockCommitted { block_data, .. } = event else {
        unreachable!()
    };
    blocker.close().unwrap();
    actor.authorize_block_commit(&block_data).unwrap();
    actor.deactivate(DbftRound::Waiting);
    actor
}

fn attach_peer(actor: &ConsensusActor) -> mpsc::Receiver<RemoteNodeCommand> {
    let (tx, rx) = mpsc::channel(32);
    let peer = PeerRef::new(allocate_peer_id(), tx, mpsc::channel(1).0);
    actor
        .system
        .task_manager_handle()
        .register_peer(peer, VersionPayload::default())
        .unwrap();
    rx
}

async fn requested(rx: &mut mpsc::Receiver<RemoteNodeCommand>) -> Vec<UInt256> {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let RemoteNodeCommand::Send(message) = rx.recv().await.expect("active session")
                && let ProtocolMessage::GetData(data) = message.payload
                && data.inventory_type == InventoryType::Transaction
            {
                return data.hashes;
            }
        }
    })
    .await
    .expect("missing transaction GetData")
}

// These current-thread tests never yield while counting mailbox commands.
fn poll(actor: &mut ConsensusActor) -> usize {
    let tasks = actor.system.task_manager_handle();
    let before = tasks.sender().capacity();
    actor.try_prepare_response(ConsensusActor::current_time_ms());
    before - tasks.sender().capacity()
}

#[tokio::test(start_paused = true)]
async fn proposal_fetch_retries_a_full_mailbox_without_repeating_the_commit() {
    let dir = tempfile::tempdir().unwrap();
    let hash = UInt256::from([1; 32]);
    let mut actor = stopped(&dir, vec![hash]);
    let mut peer = attach_peer(&actor);
    let tasks = actor.system.task_manager_handle();
    let sender = tasks.sender();
    let full = sender.try_reserve_many(sender.capacity()).unwrap();
    actor.start_from_chain();
    let ctx = actor.service.as_ref().unwrap().context();
    assert!(ctx.has_sent_commit() && !ctx.transactions_available);
    let votes = ctx.commits.clone();
    assert!(actor.missing_transactions.as_ref().unwrap().contains(&hash));
    drop(full);
    assert_eq!(poll(&mut actor), 0);
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(poll(&mut actor), 1, "a failed enqueue must be retried");
    assert_eq!(poll(&mut actor), 0);
    assert_eq!(requested(&mut peer).await, vec![hash]);
    assert_eq!(actor.service.as_ref().unwrap().context().commits, votes);
    assert!(actor.event_rx.as_mut().unwrap().try_recv().is_err());
    actor.system.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn proposal_fetch_reaches_a_late_session_after_timeout_and_stops_at_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let hash = UInt256::from([2; 32]);
    let mut actor = stopped(&dir, vec![hash]);
    // The initial broadcast goes to the task manager before peer registration.
    actor.start_from_chain();
    let mut peer = attach_peer(&actor);
    for _ in 0..3 {
        tokio::time::advance(Duration::from_secs(60)).await;
        assert_eq!(poll(&mut actor), 0, "do not cancel in-flight requests");
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(poll(&mut actor), 1, "retry the still-missing hash");
        assert_eq!(requested(&mut peer).await, vec![hash]);
    }
    tokio::time::advance(Duration::from_secs(600)).await;
    assert_eq!(poll(&mut actor), 0, "the per-round budget is finite");
    assert!(!actor.proposal_rejected);
    assert!(actor.event_rx.as_mut().unwrap().try_recv().is_err());
    actor.system.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn proposal_fetch_splits_at_the_inventory_limit_and_retries_only_the_unsent_group() {
    let dir = tempfile::tempdir().unwrap();
    let hashes: Vec<_> = (0..=MAX_HASHES_COUNT)
        .map(|i| {
            let mut bytes = [0; 32];
            bytes[..4].copy_from_slice(&(i as u32).to_le_bytes());
            UInt256::from(bytes)
        })
        .collect();
    let mut actor = stopped(&dir, hashes.clone());
    let mut peer = attach_peer(&actor);
    let tasks = actor.system.task_manager_handle();
    let sender = tasks.sender();
    let space_for_one = sender.try_reserve_many(sender.capacity() - 1).unwrap();
    actor.start_from_chain();
    assert_eq!(sender.capacity(), 0);
    drop(space_for_one);
    let mut received = requested(&mut peer).await;
    assert_eq!(received.len(), MAX_HASHES_COUNT);
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(poll(&mut actor), 1);
    received.extend(requested(&mut peer).await);
    assert_eq!(received.len(), hashes.len());
    assert_eq!(
        received.into_iter().collect::<HashSet<_>>(),
        hashes.into_iter().collect::<HashSet<_>>()
    );
    actor.system.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn proposal_fetch_respects_local_hash_policy_and_stops_with_the_round() {
    let dir = tempfile::tempdir().unwrap();
    let blocked = UInt256::from([3; 32]);
    let allowed = UInt256::from([4; 32]);
    let mut actor = stopped(&dir, vec![blocked, allowed]);
    let mut peer = attach_peer(&actor);
    let rule = BlacklistDimension::TxHash(blocked);
    actor.system.tx_firewall().blacklist(
        rule,
        60_000,
        "test",
        "manual",
        false,
        ConsensusActor::current_time_ms(),
    );
    actor.start_from_chain();
    assert_eq!(requested(&mut peer).await, vec![allowed]);
    assert_eq!(actor.missing_transactions.as_ref().unwrap().len(), 2);
    assert!(actor.system.tx_firewall().unblacklist(&rule));
    assert_eq!(poll(&mut actor), 1);
    assert_eq!(requested(&mut peer).await, vec![blocked]);
    tokio::time::advance(Duration::from_secs(61)).await;
    actor.system.set_draining(true);
    assert_eq!(poll(&mut actor), 0);
    actor.system.set_draining(false);
    actor.system.context().enable_fast_sync_mode();
    assert_eq!(poll(&mut actor), 0);
    actor.system.context().disable_fast_sync_mode();
    actor.current_block_index = Some(2);
    assert_eq!(poll(&mut actor), 0);
    actor.current_block_index = Some(1);
    actor.current_view += 1;
    assert_eq!(poll(&mut actor), 0);
    actor.current_view -= 1;
    actor.my_index = None;
    assert_eq!(poll(&mut actor), 0);
    actor.my_index = Some(0);
    actor.proposal_rejected = true;
    assert_eq!(poll(&mut actor), 0);
    actor.proposal_rejected = false;
    assert_eq!(
        poll(&mut actor),
        1,
        "inactive checks must not consume retries"
    );
    actor.deactivate(DbftRound::Waiting);
    assert!(actor.missing_transactions.is_none());
    let tasks = actor.system.task_manager_handle();
    let before = tasks.sender().capacity();
    actor.start_from_chain();
    assert_eq!(
        tasks.sender().capacity(),
        before - 1,
        "new round, fresh budget"
    );
    tokio::time::advance(Duration::from_secs(61)).await;
    actor.stopping.cancel();
    assert_eq!(poll(&mut actor), 0);
    actor.system.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn proposal_fetch_partial_delivery_keeps_other_requests_and_finalizes_existing_votes() {
    use neo_execution::native::GasToken;
    use neo_primitives::{VerifyResult, WitnessScope};
    use neo_protocol::payloads::{Signer, Witness};
    use neo_vm::OpCode;

    let witness = Witness::new_with_scripts(vec![], vec![OpCode::PUSH1.byte()]);
    let sender = witness.script_hash();
    let mut first = Transaction::new();
    first.set_signers(vec![Signer::new(sender, WitnessScope::NONE)]);
    first.set_witnesses(vec![witness]);
    first.set_script(vec![OpCode::PUSH1.byte()]);
    first.set_valid_until_block(42);
    first.set_system_fee(1);
    first.set_network_fee(100_000_000);
    let mut second = first.clone();
    second.set_nonce(first.nonce().wrapping_add(1));
    let hashes = vec![first.hash(), second.hash()];
    let dir = tempfile::tempdir().unwrap();
    let mut actor = stopped(&dir, hashes.clone());
    let system = Arc::clone(&actor.system);
    let (key, value) = GasToken::encode_account_entry_i128(&sender, 500_000_000);
    let mut store = system.context().store_snapshot_cache();
    store.try_update(key, value).unwrap();
    store.try_commit().unwrap();
    drop(store);
    actor.start_from_chain();
    let votes = actor.service.as_ref().unwrap().context().commits.clone();
    let deliver = |tx| {
        assert_eq!(
            system.mempool().lock().try_add(
                tx,
                system.store_cache().data_cache(),
                system.settings()
            ),
            VerifyResult::Succeed
        );
    };
    deliver(first);
    assert_eq!(poll(&mut actor), 0, "the second hash is still in flight");
    assert_eq!(actor.missing_transactions.as_ref().unwrap().len(), 1);
    assert!(actor.event_rx.as_mut().unwrap().try_recv().is_err());
    deliver(second);
    assert_eq!(poll(&mut actor), 0);
    assert!(actor.missing_transactions.is_none());
    assert_eq!(actor.proposal_transactions.len(), 2);
    let rx = actor.event_rx.as_mut().unwrap();
    let ConsensusEvent::BlockCommitted { block_data, .. } = rx.try_recv().unwrap() else {
        panic!("expected the restored Commit to finalize without another vote")
    };
    assert_eq!(block_data.transaction_hashes, hashes);
    assert_eq!(block_data.signatures, vec![(0, votes[&0].clone())]);
    assert!(rx.try_recv().is_err());
    tokio::time::advance(Duration::from_secs(61)).await;
    assert_eq!(poll(&mut actor), 0);
    assert_eq!(actor.service.as_ref().unwrap().context().commits, votes);
    system.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn proposal_fetch_throttles_an_authorized_block_with_missing_cached_bodies() {
    let dir = tempfile::tempdir().unwrap();
    let hash = UInt256::from([5; 32]);
    let (mut actor, event, blocker) = blocked_finalization_with_hashes(&dir, vec![hash]);
    blocker.close().unwrap();
    let mut peer = attach_peer(&actor);
    // The service emitted its final decision. Publication still needs the
    // body if the actor's local assembly cache no longer contains it.
    actor.on_service_event(event).await;
    let pending = actor.pending_block.as_ref().unwrap();
    let permit = pending.commit_persistence.as_ref().unwrap();
    assert_eq!(
        std::fs::read(&actor.recovery_path).unwrap(),
        permit.recovery_state
    );
    assert_eq!(requested(&mut peer).await, vec![hash]);
    let tasks = actor.system.task_manager_handle();
    let poll_final = |actor: &mut ConsensusActor| {
        let before = tasks.sender().capacity();
        actor.try_finalize_pending_block(ConsensusActor::current_time_ms());
        before - tasks.sender().capacity()
    };
    assert_eq!(poll_final(&mut actor), 0);
    tokio::time::advance(Duration::from_secs(61)).await;
    assert_eq!(poll_final(&mut actor), 1);
    assert_eq!(requested(&mut peer).await, vec![hash]);
    assert_eq!(actor.system.current_block_index(), 0);
    actor.stopping.cancel();
    tokio::time::advance(Duration::from_secs(61)).await;
    assert_eq!(poll_final(&mut actor), 0);
    actor.deactivate(DbftRound::Waiting);
    assert!(actor.pending_block.is_none());
    actor.system.shutdown().await.unwrap();
}
