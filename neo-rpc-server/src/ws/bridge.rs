//! Event bridge for connecting chain events to WebSocket notifications
//!
//! This module provides utilities to bridge external event sources
//! (like blockchain events) to the WebSocket subscription system.

use super::events::WsEvent;
use neo_primitives::{UInt160, UInt256};
use parking_lot::RwLock;
use std::collections::VecDeque;
use std::sync::Arc;
use tokio::sync::broadcast;
use tracing::debug;

/// Default bounded ring-buffer length for `from_block` WebSocket reconnect replay.
pub const DEFAULT_WS_REPLAY_BUFFER_LEN: usize = 4_096;

#[derive(Debug, Default)]
struct ReplayRing {
    current_height: Option<u32>,
    entries: VecDeque<(Option<u32>, Arc<WsEvent>)>,
}

/// Event bridge that forwards chain events to WebSocket clients with bounded
/// `from_block` reconnect replay support.
#[derive(Debug)]
pub struct WsEventBridge {
    /// Sender for WebSocket events
    ws_sender: broadcast::Sender<WsEvent>,
    /// Bounded ring buffer of recent events tagged with block height.
    replay: RwLock<ReplayRing>,
    replay_cap: usize,
}

impl WsEventBridge {
    /// Create a new event bridge
    ///
    /// # Arguments
    /// * `capacity` - Buffer capacity for the WebSocket broadcast channel
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self::with_replay_capacity(capacity, DEFAULT_WS_REPLAY_BUFFER_LEN)
    }

    /// Creates a new event bridge with explicit `from_block` replay buffer capacity.
    #[must_use]
    pub fn with_replay_capacity(capacity: usize, replay_cap: usize) -> Self {
        let (ws_sender, _) = broadcast::channel(capacity);
        Self {
            ws_sender,
            replay: RwLock::new(ReplayRing::default()),
            replay_cap,
        }
    }

    fn record_event(&self, block_height: Option<u32>, event: &WsEvent) {
        if self.replay_cap == 0 {
            return;
        }
        let shared = Arc::new(event.clone());
        let mut ring = self.replay.write();
        if let Some(h) = block_height {
            ring.current_height = Some(ring.current_height.map_or(h, |cur| cur.max(h)));
        }
        let tagged_height = block_height.or(ring.current_height);
        if ring.entries.len() >= self.replay_cap {
            let _ = ring.entries.pop_front();
        }
        ring.entries.push_back((tagged_height, shared));
    }

    /// Returns buffered events recorded at or after `from_block` in emission order.
    #[must_use]
    pub fn events_since_block(&self, from_block: u32) -> Vec<WsEvent> {
        self.events_since_block_capped(from_block, usize::MAX)
    }

    /// Returns at most `max_events` most recent buffered events recorded at or
    /// after `from_block`, preserving emission order.
    #[must_use]
    pub fn events_since_block_capped(&self, from_block: u32, max_events: usize) -> Vec<WsEvent> {
        self.events_since_block_filtered(from_block, max_events, |_| true)
    }

    /// Returns at most `max_events` most recent buffered events recorded at or
    /// after `from_block` matching `predicate`, preserving emission order.
    ///
    /// Scans in reverse so `predicate` filters before the cap is applied and
    /// unsubscribed high-volume events never crowd out subscribed event types.
    #[must_use]
    pub fn events_since_block_filtered<F>(
        &self,
        from_block: u32,
        max_events: usize,
        predicate: F,
    ) -> Vec<WsEvent>
    where
        F: FnMut(&WsEvent) -> bool,
    {
        self.events_since_block_filtered_arc(from_block, max_events, predicate)
            .into_iter()
            .map(|ev| (*ev).clone())
            .collect()
    }

    /// Returns shared `Arc<WsEvent>` handles matching `predicate` at or after `from_block`.
    #[must_use]
    pub fn events_since_block_filtered_arc<F>(
        &self,
        from_block: u32,
        max_events: usize,
        mut predicate: F,
    ) -> Vec<Arc<WsEvent>>
    where
        F: FnMut(&WsEvent) -> bool,
    {
        if max_events == 0 {
            return Vec::new();
        }
        let ring = self.replay.read();
        let mut matched: Vec<Arc<WsEvent>> = Vec::with_capacity(max_events.min(ring.entries.len()));
        for (h, ev) in ring.entries.iter().rev() {
            if *h >= Some(from_block) && predicate(ev.as_ref()) {
                matched.push(Arc::clone(ev));
                if matched.len() >= max_events {
                    break;
                }
            }
        }
        matched.reverse();
        matched
    }

    /// Returns the number of events currently retained in the replay ring buffer.
    #[must_use]
    pub fn replay_buffer_len(&self) -> usize {
        self.replay.read().entries.len()
    }

    /// Returns `true` when at least one subscriber is connected or replay buffering is active.
    #[must_use]
    pub fn has_listeners(&self) -> bool {
        self.ws_sender.receiver_count() > 0 || self.replay_cap > 0
    }

    /// Get a receiver for WebSocket events
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<WsEvent> {
        self.ws_sender.subscribe()
    }

    /// Get the sender for direct event publishing
    #[must_use]
    pub fn sender(&self) -> broadcast::Sender<WsEvent> {
        self.ws_sender.clone()
    }

    /// Publish a block added event
    pub fn notify_block_added(&self, hash: &UInt256, height: u32) {
        let event = WsEvent::block_added(hash, height);
        self.record_event(Some(height), &event);
        if let Err(e) = self.ws_sender.send(event) {
            debug!("No WebSocket subscribers for block event: {e}");
        }
    }

    /// Publish a transaction added event
    pub fn notify_transaction_added(&self, hash: &UInt256) {
        let event = WsEvent::transaction_added(hash);
        self.record_event(None, &event);
        if let Err(e) = self.ws_sender.send(event) {
            debug!("No WebSocket subscribers for tx event: {e}");
        }
    }

    /// Publish a transaction removed event
    pub fn notify_transaction_removed(&self, hashes: &[UInt256], reason: &str) {
        let event = WsEvent::transaction_removed(hashes, reason);
        self.record_event(None, &event);
        if let Err(e) = self.ws_sender.send(event) {
            debug!("No WebSocket subscribers for tx removal event: {e}");
        }
    }

    /// Publish a contract notification event tagged with the current replay height.
    pub fn notify_contract_event(
        &self,
        contract: &UInt160,
        event_name: &str,
        state: serde_json::Value,
    ) {
        let event = WsEvent::notification(contract, event_name, state);
        self.record_event(None, &event);
        if let Err(e) = self.ws_sender.send(event) {
            debug!("No WebSocket subscribers for notification event: {e}");
        }
    }

    /// Publish a contract notification event explicitly tagged with `block_height`
    /// so `from_block` reconnect replay aligns precisely with the committing block.
    pub fn notify_contract_event_at_height(
        &self,
        block_height: u32,
        contract: &UInt160,
        event_name: &str,
        state: serde_json::Value,
    ) {
        let event = WsEvent::notification(contract, event_name, state);
        self.record_event(Some(block_height), &event);
        if let Err(e) = self.ws_sender.send(event) {
            debug!("No WebSocket subscribers for notification event: {e}");
        }
    }

    /// Publish a commit-correlated contract notification event carrying `tx_hash`,
    /// `block_hash`, `block_height`, and `notification_index` for idempotent deposit
    /// and event consumers.
    #[allow(clippy::too_many_arguments)]
    pub fn notify_contract_event_detailed(
        &self,
        block_height: u32,
        block_hash: Option<&UInt256>,
        tx_hash: Option<&UInt256>,
        notification_index: Option<u32>,
        contract: &UInt160,
        event_name: &str,
        state: serde_json::Value,
    ) {
        let event = WsEvent::notification_detailed(
            contract,
            event_name,
            state,
            tx_hash,
            block_hash,
            Some(block_height),
            notification_index,
        );
        self.record_event(Some(block_height), &event);
        if let Err(e) = self.ws_sender.send(event) {
            debug!("No WebSocket subscribers for notification event: {e}");
        }
    }

    /// Get the number of active WebSocket receivers
    #[must_use]
    pub fn receiver_count(&self) -> usize {
        self.ws_sender.receiver_count()
    }
}

impl Default for WsEventBridge {
    fn default() -> Self {
        Self::new(1024)
    }
}

/// Converts a `StackItem` into a bounded JSON representation suitable for
/// WebSocket/Webhook `notification` payloads without risking unbounded allocation.
#[must_use]
pub fn stack_item_to_ws_json(item: &neo_vm::StackItem, max_bytes: usize) -> serde_json::Value {
    crate::serialization::stack_item_json::stack_item_rpc_json(item, Some(max_bytes))
        .unwrap_or_else(|err| serde_json::Value::String(format!("error: {err}")))
}

/// Shared event bridge wrapped in Arc
pub type SharedWsEventBridge = Arc<WsEventBridge>;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_bridge_block_notification() {
        let bridge = WsEventBridge::new(16);
        let mut rx = bridge.subscribe();

        let hash = UInt256::from([0xABu8; 32]);
        bridge.notify_block_added(&hash, 12345);

        let event = rx.recv().await.expect("should receive block notification");
        match event {
            WsEvent::BlockAdded { height, .. } => {
                assert_eq!(height, 12345);
            }
            _ => panic!("Expected BlockAdded event"),
        }
    }

    #[tokio::test]
    async fn test_bridge_transaction_notification() {
        let bridge = WsEventBridge::new(16);
        let mut rx = bridge.subscribe();

        let hash = UInt256::from([0xCDu8; 32]);
        bridge.notify_transaction_added(&hash);

        let event = rx
            .recv()
            .await
            .expect("should receive transaction notification");
        assert!(matches!(event, WsEvent::TransactionAdded { .. }));
    }

    #[test]
    fn test_bridge_receiver_count() {
        let bridge = WsEventBridge::new(16);
        assert_eq!(bridge.receiver_count(), 0);

        let _rx1 = bridge.subscribe();
        assert_eq!(bridge.receiver_count(), 1);

        let _rx2 = bridge.subscribe();
        assert_eq!(bridge.receiver_count(), 2);
    }

    #[test]
    fn test_bridge_replay_ring_buffer_filters_from_block_and_evicts_oldest() {
        let bridge = WsEventBridge::with_replay_capacity(16, 4);
        for h in 10..=14u32 {
            bridge.notify_block_added(&UInt256::from([h as u8; 32]), h);
        }
        assert_eq!(bridge.replay_buffer_len(), 4);
        let since_12 = bridge.events_since_block(12);
        assert_eq!(since_12.len(), 3);
        let shared = bridge.events_since_block_filtered_arc(12, 10, |_| true);
        let shared_again = bridge.events_since_block_filtered_arc(12, 10, |_| true);
        assert_eq!(shared.len(), 3);
        assert!(Arc::ptr_eq(&shared[0], &shared_again[0]));
        assert!(bridge.events_since_block(99).is_empty());
    }
}
