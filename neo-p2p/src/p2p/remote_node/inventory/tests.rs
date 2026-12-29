use super::{collect_extensible_get_data, should_reprocess_known_block};
use crate::p2p::payloads::extensible_payload::ExtensiblePayload;
use neo_primitives::UInt256;
use neo_primitives::codec::HashSetCache;

#[test]
fn known_block_retry_is_limited_to_the_persistence_frontier() {
    assert!(should_reprocess_known_block(8, 7));
    assert!(!should_reprocess_known_block(9, 7));
    assert!(!should_reprocess_known_block(7, 7));
    assert!(!should_reprocess_known_block(0, u32::MAX));
}

#[test]
fn extensible_get_data_miss_does_not_poison_sent_hashes() {
    let mut sent_hashes = HashSetCache::new(16);
    let hash = UInt256::from([0xAA; 32]);

    // Initial GetData miss: must return nothing AND must not add `hash` to `sent_hashes`.
    let first = collect_extensible_get_data(&sent_hashes, &[hash, hash], |_| None);
    assert!(first.is_empty());
    assert!(!sent_hashes.contains(&hash));

    // Subsequent GetData once payload arrives: must serve once and record in `sent_hashes`.
    let second = collect_extensible_get_data(&sent_hashes, &[hash, hash], |_| {
        Some(ExtensiblePayload::default())
    });
    assert_eq!(second.len(), 1);
    for (served_hash, _) in second {
        sent_hashes.try_add(served_hash);
    }
    assert!(sent_hashes.contains(&hash));

    // Follow-up GetData after it was served must be suppressed by `sent_hashes`.
    let third =
        collect_extensible_get_data(
            &sent_hashes,
            &[hash],
            |_| Some(ExtensiblePayload::default()),
        );
    assert!(third.is_empty());
}

mod remote_node_backpressure_and_dedup {
    use super::super::super::outbound_queue::DrainStep;
    use super::super::RemoteNode;
    use crate::TaskManagerHandle;
    use crate::p2p::connection::PeerConnection;
    use crate::p2p::framed::FrameConfig;
    use crate::p2p::messages::ProtocolMessage;
    use crate::p2p::payloads::get_block_by_index_payload::GetBlockByIndexPayload;
    use crate::p2p::payloads::inv_payload::InvPayload;
    use crate::p2p::payloads::transaction::Transaction;
    use crate::p2p::payloads::{
        VersionPayload, block::Block, extensible_payload::ExtensiblePayload,
    };
    use crate::p2p::ports::{PersistCompleted, PersistFailed, RelayReply};
    use crate::p2p::{
        ChannelsConfig, ContainsTransactionType, InventoryType, LocalNode, P2PContext, PeerRef,
        TaskManagerCommand, allocate_peer_id,
    };
    use async_trait::async_trait;
    use neo_primitives::{UInt160, UInt256, VerifyResult, WitnessScope};
    use neo_protocol::payloads::{Signer, Witness};
    use neo_protocol::protocol_settings::ProtocolSettings;
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::mpsc;

    #[derive(Debug, Default)]
    struct StubP2PContext {
        blocks_by_hash: HashMap<UInt256, Block>,
        blocks_by_index: HashMap<u32, UInt256>,
        mempool_txs: HashMap<UInt256, Transaction>,
        ledger_hash: Option<UInt256>,
        tasks: Option<TaskManagerHandle>,
        ingress: Option<(Transaction, VerifyResult)>,
        submitted: AtomicUsize,
    }

    #[async_trait]
    impl P2PContext for StubP2PContext {
        fn highest_header_index(&self) -> u32 {
            0
        }
        fn header_tip_index(&self) -> Option<u32> {
            None
        }
        fn contains_block(&self, hash: &UInt256) -> bool {
            self.blocks_by_hash.contains_key(hash)
        }
        fn contains_ledger_transaction(&self, hash: &UInt256) -> bool {
            self.ledger_hash.as_ref() == Some(hash)
        }
        fn subscribe_persist_completed(
            &self,
        ) -> tokio::sync::broadcast::Receiver<PersistCompleted> {
            unimplemented!()
        }
        fn subscribe_persist_failed(&self) -> tokio::sync::broadcast::Receiver<PersistFailed> {
            unimplemented!()
        }
        async fn submit_inventory_block(
            &self,
            _block: Arc<Block>,
            _relay: bool,
            _sender_id: Option<u64>,
            _reply: Option<RelayReply>,
        ) -> Result<(), String> {
            unimplemented!()
        }
        async fn submit_inventory_extensible(
            &self,
            _payload: ExtensiblePayload,
            _relay: bool,
            _reply: Option<RelayReply>,
        ) -> Result<(), String> {
            unimplemented!()
        }
        async fn submit_headers(
            &self,
            _headers: Vec<crate::p2p::payloads::header::Header>,
            _peer: Option<PeerRef>,
        ) -> Result<(), String> {
            unimplemented!()
        }
        fn task_manager(&self) -> TaskManagerHandle {
            self.tasks.clone().expect("task manager fixture")
        }
        fn mempool_capacity(&self) -> usize {
            100
        }
        fn is_fast_sync_mode(&self) -> bool {
            false
        }
        fn current_block_index(&self) -> u32 {
            0
        }
        fn try_get_block(&self, hash: &UInt256) -> Option<Block> {
            self.blocks_by_hash.get(hash).cloned()
        }
        fn try_get_extensible(&self, _hash: &UInt256) -> Option<ExtensiblePayload> {
            None
        }
        fn try_get_relay_extensible(&self, _hash: &UInt256) -> Option<ExtensiblePayload> {
            None
        }
        fn block_hashes_from(&self, _hash_start: &UInt256, _count: usize) -> Vec<UInt256> {
            Vec::new()
        }
        fn block_hash_at(&self, index: u32) -> Option<UInt256> {
            self.blocks_by_index.get(&index).copied()
        }
        fn headers_from_index(
            &self,
            _index_start: u32,
            _count: usize,
        ) -> Vec<crate::p2p::payloads::header::Header> {
            Vec::new()
        }
        fn try_get_transaction_from_mempool(&self, hash: &UInt256) -> Option<Transaction> {
            self.mempool_txs.get(hash).cloned()
        }
        fn contains_transaction(&self, hash: &UInt256) -> ContainsTransactionType {
            if self.mempool_txs.contains_key(hash) {
                ContainsTransactionType::ExistsInPool
            } else if self.contains_ledger_transaction(hash) {
                ContainsTransactionType::ExistsInLedger
            } else {
                ContainsTransactionType::NotExist
            }
        }
        fn contains_conflict_hash(&self, _hash: &UInt256, _signers: &[UInt160]) -> bool {
            false
        }
        fn is_recently_rejected(&self, _hash: &UInt256) -> bool {
            false
        }
        fn precheck_transaction_ingress(&self, tx: &Transaction) -> Option<VerifyResult> {
            let (blocked, verdict) = self.ingress.as_ref()?;
            (blocked.hash() == tx.hash() && blocked.witnesses() == tx.witnesses())
                .then_some(*verdict)
        }
        fn mempool_transaction_hashes(&self) -> Vec<UInt256> {
            self.mempool_txs.keys().copied().collect()
        }
        async fn enqueue_preverify(
            &self,
            _transaction: Transaction,
            _relay: bool,
            _reply: Option<RelayReply>,
        ) -> Result<(), String> {
            self.submitted.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    async fn build_test_remote_node(
        system: Arc<dyn P2PContext>,
    ) -> Option<(RemoteNode, TcpStream)> {
        let listener = TcpListener::bind("127.0.0.1:0").await.ok()?;
        let addr = listener.local_addr().ok()?;
        let (client_res, server_res) = tokio::join!(TcpStream::connect(addr), listener.accept());
        let client = client_res.ok()?;
        let (peer, _) = server_res.ok()?;
        let settings = Arc::new(ProtocolSettings::default());
        let local_node = Arc::new(LocalNode::new(settings.clone(), 0, "/test".to_string()));
        let version = VersionPayload::create(settings.network, 1, "/test".to_string(), Vec::new());
        let conn = PeerConnection::new(client, addr, false, FrameConfig::default());
        let node = RemoteNode::new(
            system,
            local_node,
            conn,
            addr,
            SocketAddr::from(([127, 0, 0, 1], 0)),
            version,
            settings,
            ChannelsConfig::default(),
            false,
            false,
        );
        Some((node, peer))
    }

    #[tokio::test]
    async fn local_ingress_timeout_releases_both_hash_records_for_a_new_witness() {
        for verdict in [VerifyResult::UnableToVerify, VerifyResult::LocalFailure] {
            let mut held = Transaction::new();
            held.set_valid_until_block(42);
            held.set_signers(vec![Signer::new(UInt160::zero(), WitnessScope::NONE)]);
            held.set_script(vec![0x11]);
            held.set_witnesses(vec![Witness::empty()]);
            let mut replacement = held.clone();
            replacement.set_witnesses(vec![Witness::new_with_scripts(vec![0x11], vec![0x11])]);
            let hash = held.hash();
            assert_eq!(replacement.hash(), hash);
            let (commands, mut rx) = mpsc::channel(8);
            let ctx = Arc::new(StubP2PContext {
                tasks: Some(TaskManagerHandle::new(commands)),
                ingress: Some((held.clone(), verdict)),
                ..Default::default()
            });
            let (mut node, _socket) = build_test_remote_node(ctx.clone()).await.expect("loopback");
            let peer = PeerRef::new(allocate_peer_id(), mpsc::channel(1).0, mpsc::channel(1).0);
            let ip = node.endpoint.ip();
            let tracker = node.local_node.reputation_tracker();
            let before = tracker.get_reputation(ip).await.score;
            let inv = InvPayload::create(InventoryType::Transaction, &[hash]);
            node.on_inv(&inv, &peer);
            assert!(matches!(
                rx.try_recv(),
                Ok(TaskManagerCommand::NewTasks { .. })
            ));
            node.on_transaction(held, &peer).await.unwrap();
            assert!(
                matches!(rx.try_recv(), Ok(TaskManagerCommand::InventoryCompleted { hash: h, .. }) if h == hash)
            );
            assert_eq!(ctx.submitted.load(Ordering::Relaxed), 0);
            assert_eq!(tracker.get_reputation(ip).await.score, before);
            assert!(!node.stop_requested);
            assert!(
                !node.should_skip_inventory(&hash),
                "{verdict:?} blocked another witness on the same connection"
            );
            assert!(
                matches!(rx.try_recv(), Ok(TaskManagerCommand::ForgetHash { hash: h }) if h == hash)
            );

            node.on_inv(&inv, &peer);
            assert!(matches!(
                rx.try_recv(),
                Ok(TaskManagerCommand::NewTasks { .. })
            ));
            node.on_transaction(replacement.clone(), &peer)
                .await
                .unwrap();
            node.on_transaction(replacement, &peer).await.unwrap();
            assert_eq!(ctx.submitted.load(Ordering::Relaxed), 1);
            assert!(node.should_skip_inventory(&hash));
            assert!(
                matches!(rx.try_recv(), Ok(TaskManagerCommand::InventoryCompleted { hash: h, .. }) if h == hash)
            );
            assert!(rx.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn local_ingress_timeout_keeps_known_pool_ledger_and_policy_records() {
        for known in [
            ContainsTransactionType::ExistsInPool,
            ContainsTransactionType::ExistsInLedger,
            ContainsTransactionType::NotExist,
        ] {
            let tx = Transaction::new();
            let hash = tx.hash();
            let (commands, mut rx) = mpsc::channel(4);
            let verdict = if known == ContainsTransactionType::NotExist {
                VerifyResult::PolicyFail
            } else {
                VerifyResult::UnableToVerify
            };
            let mut ctx = StubP2PContext {
                tasks: Some(TaskManagerHandle::new(commands)),
                ingress: Some((tx.clone(), verdict)),
                ..Default::default()
            };
            if known == ContainsTransactionType::ExistsInPool {
                ctx.mempool_txs.insert(hash, tx.clone());
            } else if known == ContainsTransactionType::ExistsInLedger {
                ctx.ledger_hash = Some(hash);
            }
            let ctx = Arc::new(ctx);
            let (mut node, _socket) = build_test_remote_node(ctx.clone()).await.expect("loopback");
            let peer = PeerRef::new(allocate_peer_id(), mpsc::channel(1).0, mpsc::channel(1).0);
            let ip = node.endpoint.ip();
            let tracker = node.local_node.reputation_tracker();
            let before = tracker.get_reputation(ip).await.score;
            node.on_transaction(tx, &peer).await.unwrap();
            assert!(node.should_skip_inventory(&hash));
            assert_eq!(ctx.submitted.load(Ordering::Relaxed), 0);
            assert_eq!(
                tracker.get_reputation(ip).await.score < before,
                verdict == VerifyResult::PolicyFail
            );
            assert!(
                matches!(rx.try_recv(), Ok(TaskManagerCommand::InventoryCompleted { hash: h, .. }) if h == hash)
            );
            assert!(rx.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn witness_eviction_clears_receipt_and_sent_history_but_keeps_live_work() {
        use crate::p2p::{LocalNodeHandle, RemoteNodeCommand};

        let evicted = UInt256::from([1; 32]);
        let ledger = UInt256::from([2; 32]);
        let other = UInt256::from([3; 32]);
        let replacement = Transaction::new();
        let pooled = replacement.hash();
        let ctx = StubP2PContext {
            ledger_hash: Some(ledger),
            mempool_txs: HashMap::from([(pooled, replacement)]),
            ..Default::default()
        };
        let (mut node, _socket) = build_test_remote_node(Arc::new(ctx))
            .await
            .expect("loopback");
        let peer = PeerRef::new(allocate_peer_id(), mpsc::channel(1).0, mpsc::channel(1).0);
        let parent = LocalNodeHandle::new(mpsc::channel(1).0);
        for hash in [evicted, pooled, ledger, other] {
            node.known_hashes.try_add(hash);
            node.sent_hashes.try_add(hash);
        }
        node.pending_known_hashes.try_add(evicted, Instant::now());
        for hash in [evicted, pooled, ledger] {
            node.handle_command(
                RemoteNodeCommand::ForgetTimedOutTransactionHash { hash },
                &peer,
                &parent,
            )
            .await
            .unwrap();
        }
        assert!(!node.known_hashes.contains(&evicted));
        assert!(!node.sent_hashes.contains(&evicted));
        assert!(node.pending_known_hashes.contains(&evicted));
        for hash in [pooled, ledger, other] {
            assert!(node.known_hashes.contains(&hash));
            assert!(node.sent_hashes.contains(&hash));
        }
        assert!(matches!(
            node.message_queues.next_drain_step(Instant::now()),
            DrainStep::Idle
        ));
    }

    #[tokio::test]
    async fn get_data_deduplicates_repeated_block_and_tx_hashes() {
        let mut ctx = StubP2PContext::default();
        let block = Block::default();
        let block_hash = block.hash();
        ctx.blocks_by_hash.insert(block_hash, block);

        let tx = Transaction::new();
        let tx_hash = tx.hash();
        ctx.mempool_txs.insert(tx_hash, tx);

        let Some((mut node, _peer)) = build_test_remote_node(Arc::new(ctx)).await else {
            return;
        };

        // Repeated Block hash in single GetData sends only once (and misses enqueue once).
        let missing_hash = UInt256::from([0x99; 32]);
        let block_inv = InvPayload::create(
            InventoryType::Block,
            &[block_hash, block_hash, missing_hash, missing_hash],
        );
        node.on_get_data(&block_inv).await.expect("get_data block");

        // Repeated Transaction hash in single GetData sends only once.
        let tx_inv = InvPayload::create(InventoryType::Transaction, &[tx_hash, tx_hash]);
        node.on_get_data(&tx_inv).await.expect("get_data tx");

        let mut block_msgs = 0usize;
        let mut tx_msgs = 0usize;
        let mut not_found_hashes = Vec::new();
        let mut now = Instant::now();
        loop {
            match node.message_queues.next_drain_step(now) {
                DrainStep::Idle => break,
                DrainStep::Defer => {
                    now += std::time::Duration::from_secs(1);
                }
                DrainStep::SendImmediate(q) => match q.message.payload {
                    ProtocolMessage::Block(_) => block_msgs += 1,
                    ProtocolMessage::Transaction(_) => tx_msgs += 1,
                    ProtocolMessage::NotFound(inv) => {
                        not_found_hashes.extend(inv.hashes);
                    }
                    _ => {}
                },
                DrainStep::SendBatch(b) => {
                    for msg in b.messages {
                        if let ProtocolMessage::NotFound(inv) = msg.payload {
                            not_found_hashes.extend(inv.hashes);
                        }
                    }
                }
            }
        }
        assert_eq!(block_msgs, 1);
        assert_eq!(tx_msgs, 1);
        assert_eq!(not_found_hashes, vec![missing_hash]);
    }

    #[tokio::test]
    async fn only_a_fresh_local_tx_announcement_permits_one_more_delivery() {
        let mut ctx = StubP2PContext::default();
        let tx = Transaction::new();
        let hash = tx.hash();
        ctx.mempool_txs.insert(hash, tx);
        let (mut node, _peer) = build_test_remote_node(Arc::new(ctx))
            .await
            .expect("loopback");
        let inv = InvPayload::create(InventoryType::Transaction, &[hash, hash]);
        let other = UInt256::from([0xef; 32]);
        node.sent_hashes.try_add(other);
        node.on_get_data(&inv).await.unwrap();
        node.on_get_data(&inv).await.unwrap();
        node.on_mempool().await.unwrap();
        assert!(node.sent_hashes.contains(&hash));
        node.on_get_data(&inv).await.unwrap();

        // A verified transaction is re-announced by the pool after a delay.
        node.relay_inv_hash(InventoryType::Transaction, hash)
            .await
            .unwrap();
        assert!(!node.sent_hashes.contains(&hash));
        assert!(node.sent_hashes.contains(&other));
        node.on_get_data(&inv).await.unwrap();
        node.on_get_data(&inv).await.unwrap();
        assert!(node.sent_hashes.contains(&hash));

        // The local transaction tracker also sends grouped announcements.
        node.enqueue_message(crate::p2p::NetworkMessage::new(ProtocolMessage::Inv(
            inv.clone(),
        )))
        .await
        .unwrap();
        assert!(!node.sent_hashes.contains(&hash));
        assert!(node.sent_hashes.contains(&other));
        node.on_get_data(&inv).await.unwrap();
        node.on_get_data(&inv).await.unwrap();
        assert!(node.sent_hashes.contains(&hash));
        // Quietly suppress an echo to a peer that sent the transaction.
        node.known_hashes.try_add(hash);
        node.relay_inv_hash(InventoryType::Transaction, hash)
            .await
            .unwrap();
        assert!(node.sent_hashes.contains(&hash));

        let mut sent = 0;
        let mut now = Instant::now();
        loop {
            match node.message_queues.next_drain_step(now) {
                DrainStep::Idle => break,
                DrainStep::Defer => now += std::time::Duration::from_secs(1),
                DrainStep::SendImmediate(q) => {
                    if let ProtocolMessage::Transaction(tx) = q.message.payload {
                        assert_eq!(tx.hash(), hash);
                        sent += 1;
                    }
                }
                DrainStep::SendBatch(_) => {}
            }
        }
        assert_eq!(sent, 3);
    }

    #[tokio::test]
    async fn reannouncement_does_not_reset_unsent_or_non_transaction_replies() {
        let (mut node, _peer) = build_test_remote_node(Arc::new(StubP2PContext::default()))
            .await
            .expect("loopback");
        let hash = UInt256::from([0x55; 32]);
        node.sent_hashes.try_add(hash);
        for kind in [InventoryType::Block, InventoryType::Extensible] {
            let inv = InvPayload::create(kind, &[hash]);
            node.enqueue_message(crate::p2p::NetworkMessage::new(ProtocolMessage::Inv(inv)))
                .await
                .unwrap();
            assert!(node.sent_hashes.contains(&hash));
        }
        for _ in 0..RemoteNode::MAX_QUEUE_SIZE {
            let inv = InvPayload::create(InventoryType::Block, &[hash]);
            if !node
                .try_enqueue_immediate(crate::p2p::NetworkMessage::new(ProtocolMessage::Inv(inv)))
                .await
                .unwrap()
            {
                break;
            }
        }
        node.relay_inv_hash(InventoryType::Transaction, hash)
            .await
            .unwrap();
        assert!(node.sent_hashes.contains(&hash));
    }

    #[tokio::test]
    async fn get_block_by_index_stops_when_outbound_queue_is_full() {
        let mut ctx = StubP2PContext::default();
        let mut b1 = Block::default();
        b1.header.set_index(1);
        let h1 = b1.hash();
        let mut b2 = Block::default();
        b2.header.set_index(2);
        let h2 = b2.hash();
        ctx.blocks_by_hash.insert(h1, b1);
        ctx.blocks_by_hash.insert(h2, b2);
        ctx.blocks_by_index.insert(1, h1);
        ctx.blocks_by_index.insert(2, h2);

        let Some((mut node, _peer)) = build_test_remote_node(Arc::new(ctx)).await else {
            return;
        };

        // Pre-fill the low-priority outbound lane to MAX_QUEUE_SIZE - 1 so only 1 block fits.
        for index in 0..(RemoteNode::MAX_QUEUE_SIZE - 1) {
            let mut bytes = [0u8; 32];
            bytes[..8].copy_from_slice(&(index as u64).to_le_bytes());
            let inv = crate::p2p::messages::NetworkMessage::new(ProtocolMessage::Inv(
                InvPayload::create(InventoryType::Block, &[UInt256::from(bytes)]),
            ));
            assert!(node.try_enqueue_immediate(inv).await.unwrap());
        }

        let req = GetBlockByIndexPayload::create(1, 2);
        node.on_get_block_by_index(req)
            .await
            .expect("backpressure should return Ok(()) early");

        let queued_blocks = {
            let mut count = 0usize;
            let mut now = Instant::now();
            loop {
                match node.message_queues.next_drain_step(now) {
                    DrainStep::Idle => break,
                    DrainStep::Defer => {
                        now += std::time::Duration::from_secs(1);
                    }
                    DrainStep::SendImmediate(q) => {
                        if matches!(q.message.payload, ProtocolMessage::Block(_)) {
                            count += 1;
                        }
                    }
                    DrainStep::SendBatch(b) => {
                        for m in b.messages {
                            if matches!(m.payload, ProtocolMessage::Block(_)) {
                                count += 1;
                            }
                        }
                    }
                }
            }
            count
        };
        assert_eq!(queued_blocks, 1);
    }

    #[tokio::test]
    async fn test_unsolicited_future_block_dropped() {
        let mut ctx = StubP2PContext::default();
        let (tm_tx, _tm_rx) = mpsc::channel(8);
        ctx.tasks = Some(TaskManagerHandle::new(tm_tx));
        let Some((mut node, _socket)) = build_test_remote_node(Arc::new(ctx)).await else {
            return;
        };
        let peer = PeerRef::new(allocate_peer_id(), mpsc::channel(1).0, mpsc::channel(1).0);

        let mut future = Block::default();
        future.header.set_index(10);
        let future_hash = future.hash();
        node.on_block(future.clone(), &peer).await.unwrap();
        assert!(
            !node.known_hashes.contains(&future_hash),
            "unsolicited future block must not enter known_hashes"
        );

        node.record_outbound_block_request(&ProtocolMessage::GetBlockByIndex(
            GetBlockByIndexPayload::create(10, 1),
        ));
        assert!(node.was_block_solicited(10, &future_hash));
    }
}
