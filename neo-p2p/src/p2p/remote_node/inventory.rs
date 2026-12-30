//! Inventory handling (inv announcements, getdata, mempool, blocks) for `RemoteNode`.
use super::RemoteNode;
use crate::p2p::messages::{NetworkMessage, ProtocolMessage};
use crate::p2p::payloads::InventoryType;
use crate::p2p::payloads::get_block_by_index_payload::GetBlockByIndexPayload;
use crate::p2p::payloads::get_blocks_payload::GetBlocksPayload;
use crate::p2p::payloads::inv_payload::{InvPayload, MAX_HASHES_COUNT};
use crate::p2p::payloads::merkle_block_payload::MerkleBlockPayload;
use crate::p2p::payloads::transaction::{MAX_TRANSACTION_SIZE, Transaction};
use crate::p2p::payloads::{block::Block, extensible_payload::ExtensiblePayload};
use crate::p2p::peer_policy::PeerFault;
use crate::p2p::task_manager::BLOCK_INDEX_LOOKAHEAD;
use crate::p2p::{ChannelResult, PeerRef};
use neo_primitives::ContainsTransactionType;
use neo_primitives::UInt160;
use neo_primitives::UInt256;
use neo_primitives::VerifyResult;
use neo_primitives::codec::{HashSetCache, Serializable};
use std::collections::HashSet;
use std::sync::Arc;
use tracing::{trace, warn};

fn collect_extensible_get_data<F>(
    sent_hashes: &HashSetCache<UInt256>,
    hashes: &[UInt256],
    mut lookup: F,
) -> Vec<(UInt256, ExtensiblePayload)>
where
    F: FnMut(&UInt256) -> Option<ExtensiblePayload>,
{
    let mut seen = HashSet::with_capacity(hashes.len());
    let mut replies = Vec::new();
    for hash in hashes.iter().copied() {
        if !seen.insert(hash) || sent_hashes.contains(&hash) {
            continue;
        }
        if let Some(extensible) = lookup(&hash) {
            replies.push((hash, extensible));
        }
    }
    replies
}

pub(super) fn record_block_request(
    ranges: &mut std::collections::VecDeque<(u32, u32)>,
    hashes: &mut HashSetCache<UInt256>,
    current_height: u32,
    payload: &ProtocolMessage,
) {
    const MAX_TRACKED_RANGES: usize = 64;
    match payload {
        ProtocolMessage::GetBlockByIndex(req) => {
            let count = RemoteNode::normalize_request(req.count, MAX_HASHES_COUNT) as u32;
            if count == 0 {
                return;
            }
            ranges.retain(|&(start, len)| start.saturating_add(len) > current_height);
            if ranges.len() >= MAX_TRACKED_RANGES {
                ranges.pop_front();
            }
            ranges.push_back((req.index_start, count));
        }
        ProtocolMessage::GetData(inv) if inv.inventory_type == InventoryType::Block => {
            for &hash in &inv.hashes {
                hashes.try_add(hash);
            }
        }
        _ => {}
    }
}

fn should_reprocess_known_block(block_index: u32, current_height: u32) -> bool {
    // A previous attempt at exactly this height may have failed local commit
    // after the payload was accepted. Other known blocks remain deduplicated.
    block_index == current_height.saturating_add(1)
}

impl RemoteNode {
    pub(super) fn on_inv(&mut self, payload: &InvPayload, self_ref: &PeerRef) {
        if payload.is_empty() {
            return;
        }

        if matches!(
            payload.inventory_type,
            InventoryType::Consensus | InventoryType::Extensible
        ) && self.system.is_fast_sync_mode()
        {
            // During fast sync, consensus/extensible inventories can arrive at high frequency
            // and starve block download bandwidth. Once synced, process extensible inventories
            // (dBFT messages, StateService votes/roots, etc.) normally.
            trace!(
                target: "neo",
                endpoint = %self.endpoint,
                inventory_type = ?payload.inventory_type,
                count = payload.hashes.len(),
                "ignoring consensus/extensible inv announcement during fast sync"
            );
            return;
        }

        // Validate inventory count to prevent DoS (matches C# MaxHashesCount)
        if payload.hashes.len() > MAX_HASHES_COUNT {
            warn!(
                target: "neo",
                endpoint = %self.endpoint,
                count = payload.hashes.len(),
                max = MAX_HASHES_COUNT,
                "inventory payload exceeds maximum hash count, ignoring"
            );
            return;
        }

        if payload.inventory_type == InventoryType::Transaction && self.system.is_deep_catchup() {
            trace!(
                target: "neo",
                endpoint = %self.endpoint,
                count = payload.hashes.len(),
                "ignoring tx inv announcement during deep catch-up"
            );
            return;
        }

        let now = std::time::Instant::now();
        let mut hashes = Vec::with_capacity(payload.hashes.len());
        let mut seen = HashSet::with_capacity(payload.hashes.len());

        for hash in payload.hashes.iter().copied() {
            if !seen.insert(hash) {
                continue;
            }
            if self.should_skip_inventory(&hash) {
                continue;
            }
            let known = match payload.inventory_type {
                InventoryType::Block => self.system.contains_block(&hash),
                InventoryType::Transaction => {
                    self.system.contains_ledger_transaction(&hash)
                        || self.system.is_recently_rejected(&hash)
                        || self.system.is_transaction_hash_blacklisted(&hash)
                        || self.system.contains_transaction(&hash)
                            != ContainsTransactionType::NotExist
                }
                _ => false,
            };
            if known {
                continue;
            }
            hashes.push(hash);
        }

        if hashes.is_empty() {
            return;
        }

        for hash in &hashes {
            self.pending_known_hashes.try_add(*hash, now);
        }

        if let Err(err) = self.system.task_manager().new_tasks(
            self_ref.clone(),
            InvPayload::new(payload.inventory_type, hashes),
        ) {
            warn!(
                target: "neo",
                error = %err,
                "failed to forward inventory announcement to task manager"
            );
        }
    }

    pub(super) fn notify_inventory_completed(
        &self,
        hash: UInt256,
        block: Option<Arc<Block>>,
        block_index: Option<u32>,
        self_ref: &PeerRef,
    ) {
        if let Err(err) = self.system.task_manager().inventory_completed(
            self_ref.clone(),
            hash,
            block,
            block_index,
        ) {
            warn!(
                target: "neo",
                error = %err,
                "failed to notify task manager about inventory completion"
            );
        }
    }

    pub(super) fn notify_inventory_duplicate(
        &self,
        hash: UInt256,
        block_index: u32,
        self_ref: &PeerRef,
    ) {
        if let Err(err) =
            self.system
                .task_manager()
                .inventory_duplicate(self_ref.clone(), hash, block_index)
        {
            warn!(
                target: "neo",
                error = %err,
                "failed to notify task manager about duplicate inventory drop"
            );
        }
    }

    /// Admits a received payload by the `hash` it computed, provided this
    /// session is the first to see it: a hash failure is logged and the payload
    /// rejected, an already admitted hash is dropped, and otherwise the
    /// inventory task waiting on the payload is released.
    fn admit_received_hash(
        &mut self,
        hash: neo_primitives::codec::IoResult<UInt256>,
        what: &str,
        self_ref: &PeerRef,
    ) -> Option<UInt256> {
        let hash = match hash {
            Ok(hash) => hash,
            Err(error) => {
                warn!(
                    target: "neo",
                    endpoint = %self.endpoint,
                    error = %error,
                    "{what} hash computation failed, rejecting"
                );
                return None;
            }
        };
        if !self.known_hashes.try_add(hash) {
            return None;
        }
        self.pending_known_hashes.remove(&hash);
        self.notify_inventory_completed(hash, None, None, self_ref);
        Some(hash)
    }

    /// Sends `block` to the peer, filtered through its bloom filter when one is
    /// registered and in full otherwise; a filter payload that cannot be built
    /// is logged and the block skipped.
    async fn send_block(&mut self, block: Block, hash: UInt256) -> ChannelResult<bool> {
        let message = match self.bloom_filter_flags(&block) {
            Some(flags) => match MerkleBlockPayload::try_create(&block, flags) {
                Ok(payload) => ProtocolMessage::MerkleBlock(payload),
                Err(error) => {
                    warn!(
                        target: "neo",
                        hash = %hash,
                        error = %error,
                        "failed to build merkle block payload"
                    );
                    return Ok(false);
                }
            },
            None => ProtocolMessage::Block(block),
        };
        self.try_enqueue_immediate(NetworkMessage::new(message))
            .await
    }

    /// Undo receipt deduplication when there will be no relay outcome to do so.
    /// The pool, ledger, and sent-inventory history remain authoritative.
    fn forget_unaccepted_transaction(&mut self, hash: UInt256) {
        self.known_hashes.remove(&hash);
        if let Err(error) = self.system.task_manager().forget_hash(hash) {
            warn!(
                target: "neo",
                %hash,
                %error,
                "failed to release transaction hash after local ingress failure"
            );
        }
    }

    pub(super) async fn on_transaction(
        &mut self,
        transaction: Transaction,
        self_ref: &PeerRef,
    ) -> ChannelResult<()> {
        // Validate transaction size before processing (matches C# MAX_TRANSACTION_SIZE)
        let tx_size = transaction.size();
        if tx_size > MAX_TRANSACTION_SIZE {
            warn!(
                target: "neo",
                endpoint = %self.endpoint,
                tx_size,
                max_size = MAX_TRANSACTION_SIZE,
                "transaction exceeds maximum size, rejecting"
            );
            return Ok(());
        }

        let Some(hash) = self.admit_received_hash(transaction.try_hash(), "transaction", self_ref)
        else {
            return Ok(());
        };

        // Refused since the last block: the refusal still holds, so the
        // verification is not repeated for another peer.
        if self.system.is_recently_rejected(&hash) {
            trace!(
                target: "neo",
                hash = %hash,
                "transaction skipped because it was recently refused"
            );
            return Ok(());
        }

        let contains = self.system.contains_transaction(&hash);
        if contains != ContainsTransactionType::NotExist {
            trace!(
                target: "neo",
                hash = %hash,
                contains = ?contains,
                "transaction skipped because it is already known"
            );
            return Ok(());
        }

        let signer_accounts: Vec<UInt160> = transaction
            .signers()
            .iter()
            .map(|signer| signer.account)
            .collect();
        if !signer_accounts.is_empty()
            && self.system.contains_conflict_hash(&hash, &signer_accounts)
        {
            trace!(
                target: "neo",
                hash = %hash,
                "transaction skipped because it conflicts on-chain"
            );
            return Ok(());
        }

        if let Some(verdict) = self.system.precheck_transaction_ingress(&transaction) {
            trace!(
                target: "neo",
                endpoint = %self.endpoint,
                hash = %hash,
                verdict = ?verdict,
                "transaction dropped at P2P ingress before preverification"
            );
            match verdict {
                // A witness cooldown covers only one encoding. The same ID
                // can arrive with a different witness, or after a release.
                VerifyResult::UnableToVerify | VerifyResult::LocalFailure => {
                    self.forget_unaccepted_transaction(hash);
                }
                VerifyResult::PolicyFail => self.record_fault(PeerFault::InvalidTransaction).await,
                _ => {}
            }
            return Ok(());
        }

        if let Err(err) = self
            .system
            .enqueue_preverify(transaction, true, Some(self_ref.relay_reply()))
            .await
        {
            self.forget_unaccepted_transaction(hash);
            warn!(
                target: "neo",
                %hash,
                error = %err,
                "failed to enqueue transaction for preverification"
            );
        }

        Ok(())
    }

    pub(super) async fn on_block(&mut self, block: Block, self_ref: &PeerRef) -> ChannelResult<()> {
        let block_idx = block.index();
        let hash = match block.try_hash() {
            Ok(hash) => hash,
            Err(error) => {
                warn!(
                    target: "neo",
                    endpoint = %self.endpoint,
                    block_index = block_idx,
                    error = %error,
                    "block hash computation failed, rejecting"
                );
                return Ok(());
            }
        };
        let current_height = self.system.current_block_index();

        // Already persisted. Release the in-flight index task; do not forward again.
        if block_idx <= current_height {
            self.known_hashes.try_add(hash);
            self.notify_inventory_completed(hash, None, Some(block_idx), self_ref);
            return Ok(());
        }

        let header_height = self
            .system
            .header_tip_index()
            .unwrap_or(0)
            .max(self.system.highest_header_index())
            .max(current_height);
        let solicited = self.was_block_solicited(block_idx, &hash);
        if block_idx > header_height.saturating_add(1) && !solicited {
            trace!(
                target: "neo",
                endpoint = %self.endpoint,
                block_idx,
                header_height,
                %hash,
                "dropping unsolicited future block beyond header_height + 1"
            );
            return Ok(());
        }
        if solicited {
            self.requested_block_hashes.remove(&hash);
        }

        // Limit how far ahead we forward to the blockchain actor.
        // Must match TaskManager's global window so blocks requested by
        // multiple sessions are never silently filtered here.
        // DON'T consume known_hashes so the block can be re-processed later
        // when current_height advances and the block falls within the window.
        let max_ahead = BLOCK_INDEX_LOOKAHEAD;
        if block_idx > current_height.saturating_add(max_ahead) {
            // Do not notify task completion or record known_hashes for blocks
            // outside the lookahead window: the payload was discarded, so other
            // peers' active requests must remain untouched and the hash must
            // remain fetchable once height catches up.
            return Ok(());
        }

        if !self.known_hashes.try_add(hash) && !self.expected_repeats.remove(&hash) {
            let contiguous_frontier = self.reprocess_frontier > current_height
                && should_reprocess_known_block(block_idx, self.reprocess_frontier);
            if !should_reprocess_known_block(block_idx, current_height) && !contiguous_frontier {
                // The payload was already forwarded by this session. Release only
                // this peer's local task so it can keep requesting, without
                // cancelling other sessions' active requests for this height.
                self.notify_inventory_duplicate(hash, block.index(), self_ref);
                return Ok(());
            }
            self.reprocess_frontier = block_idx;
        }
        self.pending_known_hashes.remove(&hash);
        self.update_last_block_index(block.index(), self_ref);
        let block = Arc::new(block);
        self.notify_inventory_completed(
            hash,
            Some(Arc::clone(&block)),
            Some(block.index()),
            self_ref,
        );

        if let Err(err) = self
            .system
            .submit_inventory_block(
                block,
                false,
                Some(self_ref.id().0),
                Some(self_ref.relay_reply()),
            )
            .await
        {
            warn!(
                target: "neo",
                hash = %hash,
                error = %err,
                "failed to forward block to blockchain actor"
            );
        }
        Ok(())
    }

    pub(super) async fn on_extensible(
        &mut self,
        mut payload: ExtensiblePayload,
        self_ref: &PeerRef,
    ) -> ChannelResult<()> {
        let Some(hash) =
            self.admit_received_hash(payload.try_hash(), "extensible payload", self_ref)
        else {
            return Ok(());
        };
        trace!(target: "neo", hash = %hash, "extensible payload received");
        if let Err(err) = self
            .system
            .submit_inventory_extensible(payload, true, Some(self_ref.relay_reply()))
            .await
        {
            warn!(
                target: "neo",
                hash = %hash,
                error = %err,
                "failed to forward extensible payload to blockchain actor"
            );
        }
        Ok(())
    }

    pub(super) async fn on_mempool(&mut self) -> ChannelResult<()> {
        const MEMPOOL_QUERY_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(5);
        if let Some(last) = self.last_mempool_reply
            && last.elapsed() < MEMPOOL_QUERY_COOLDOWN
        {
            return Ok(());
        }
        if !self.allow_peer_query() {
            return Ok(());
        }
        self.last_mempool_reply = Some(std::time::Instant::now());
        let hashes = self.system.mempool_transaction_hashes();
        if hashes.is_empty() {
            return Ok(());
        }

        for group in InvPayload::create_group(InventoryType::Transaction, hashes) {
            if !self
                .try_enqueue_immediate(NetworkMessage::new(ProtocolMessage::Inv(group)))
                .await?
            {
                break;
            }
        }

        Ok(())
    }

    pub(super) async fn on_get_data(&mut self, payload: &InvPayload) -> ChannelResult<()> {
        if payload.is_empty()
            || !self.allow_peer_query_weighted(1.0 + (payload.hashes.len() as f64 / 32.0))
        {
            return Ok(());
        }

        let mut not_found = Vec::with_capacity(payload.hashes.len());
        let mut seen = HashSet::with_capacity(payload.hashes.len());

        match payload.inventory_type {
            InventoryType::Transaction => {
                for hash in payload.hashes.iter().copied() {
                    if !seen.insert(hash) || self.sent_hashes.contains(&hash) {
                        continue;
                    }
                    if let Some(transaction) = self.system.try_get_transaction_from_mempool(&hash) {
                        // `getdata` reply: the peer is waiting on it, so it must
                        // not wait behind a pending batch.
                        if !self
                            .try_enqueue_immediate(NetworkMessage::new(
                                ProtocolMessage::Transaction(transaction),
                            ))
                            .await?
                        {
                            break;
                        }
                        self.sent_hashes.try_add(hash);
                    } else {
                        not_found.push(hash);
                    }
                }
            }
            InventoryType::Block => {
                for hash in payload.hashes.iter().copied() {
                    if !seen.insert(hash) || self.sent_hashes.contains(&hash) {
                        continue;
                    }
                    if let Some(block) = self.system.try_get_block(&hash) {
                        if !self.send_block(block, hash).await? {
                            break;
                        }
                        self.sent_hashes.try_add(hash);
                    } else {
                        not_found.push(hash);
                    }
                }
            }
            InventoryType::Consensus | InventoryType::Extensible => {
                let replies =
                    collect_extensible_get_data(&self.sent_hashes, &payload.hashes, |hash| {
                        self.system
                            .try_get_relay_extensible(hash)
                            .or_else(|| self.system.try_get_extensible(hash))
                    });
                for (hash, extensible) in replies {
                    if !self
                        .try_enqueue_immediate(NetworkMessage::new(ProtocolMessage::Extensible(
                            extensible,
                        )))
                        .await?
                    {
                        break;
                    }
                    self.sent_hashes.try_add(hash);
                }
            }
        }

        if !not_found.is_empty() {
            for group in InvPayload::create_group(payload.inventory_type, not_found) {
                let group_hashes = group.hashes.clone();
                if !self
                    .try_enqueue_message(NetworkMessage::new(ProtocolMessage::NotFound(group)))
                    .await?
                {
                    break;
                }
                for hash in group_hashes {
                    self.sent_hashes.try_add(hash);
                }
            }
        }

        Ok(())
    }

    pub(super) async fn on_get_blocks(&mut self, payload: GetBlocksPayload) -> ChannelResult<()> {
        if !self.allow_peer_query() {
            return Ok(());
        }
        // Validate that the start hash exists in the ledger (matches C# behavior)
        if !self.system.contains_block(&payload.hash_start) {
            return Ok(());
        }

        let count = Self::normalize_request(payload.count, MAX_HASHES_COUNT);
        let hashes = self.system.block_hashes_from(&payload.hash_start, count);

        if hashes.is_empty() {
            return Ok(());
        }

        for group in InvPayload::create_group(InventoryType::Block, hashes) {
            // `getblocks` reply: request answers stay immediate.
            self.enqueue_immediate(NetworkMessage::new(ProtocolMessage::Inv(group)))
                .await?;
        }

        Ok(())
    }

    pub(super) async fn on_get_block_by_index(
        &mut self,
        payload: GetBlockByIndexPayload,
    ) -> ChannelResult<()> {
        let count = Self::normalize_request(payload.count, MAX_HASHES_COUNT);
        if count == 0 || !self.allow_peer_query_weighted(1.0 + (count as f64 / 32.0)) {
            return Ok(());
        }

        // Matches C# `RemoteNode.OnGetBlockByIndexMessageReceived`: serve up to
        // `MAX_HASHES_COUNT` (500) blocks per request without suppressing retries
        // via `sent_hashes`; outbound channel backpressure, weighted query tokens,
        // and a per-command wall-time budget keep the actor responsive.
        let started = std::time::Instant::now();
        for offset in 0..count {
            if self.stop_requested || started.elapsed() >= std::time::Duration::from_secs(5) {
                break;
            }
            let index = payload.index_start.saturating_add(offset as u32);

            let Some(hash) = self.system.block_hash_at(index) else {
                break;
            };
            let Some(block) = self.system.try_get_block(&hash) else {
                break;
            };
            if !self.send_block(block, hash).await? {
                return Ok(());
            }
            if offset > 0 && offset % 16 == 0 {
                tokio::task::yield_now().await;
            }
        }

        Ok(())
    }

    #[cfg(test)]
    pub(super) fn record_outbound_block_request(&mut self, payload: &ProtocolMessage) {
        let current_height = self.system.current_block_index();
        record_block_request(
            &mut self.requested_block_ranges,
            &mut self.requested_block_hashes,
            current_height,
            payload,
        );
    }

    fn was_block_solicited(&self, block_idx: u32, hash: &UInt256) -> bool {
        self.pending_known_hashes.contains(hash)
            || self.requested_block_hashes.contains(hash)
            || self
                .requested_block_ranges
                .iter()
                .any(|&(start, len)| block_idx >= start && block_idx < start.saturating_add(len))
    }

    pub(super) fn on_not_found(&mut self, payload: InvPayload, self_ref: &PeerRef) {
        for hash in &payload.hashes {
            self.pending_known_hashes.remove(hash);
        }

        if let Err(err) = self
            .system
            .task_manager()
            .restart_tasks(self_ref.clone(), payload)
        {
            warn!(
                target: "neo",
                error = %err,
                "failed to notify task manager about inventory restart"
            );
        }
    }
}

#[cfg(test)]
mod tests;
