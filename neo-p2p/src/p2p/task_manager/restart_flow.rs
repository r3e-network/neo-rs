use super::TaskManager;
use crate::p2p::payloads::{InventoryType, inv_payload::InvPayload};
use crate::p2p::{PeerId, PeerRef};
use neo_primitives::UInt256;
use tracing::trace;

impl TaskManager {
    pub(super) fn restart_tasks_for_session(
        &mut self,
        peer_id: PeerId,
        inventory_type: InventoryType,
        hashes: &[UInt256],
    ) {
        self.with_session_mut(peer_id, move |entry, this| {
            let peer_ref = entry.peer.clone();
            this.schedule_inv_requests(
                entry,
                &peer_ref,
                hashes,
                inventory_type,
                "failed to restart inventory fetch from peer",
            );
        });
    }

    pub(super) fn on_restart_tasks(&mut self, peer: &PeerRef, payload: InvPayload) {
        let inventory_type = payload.inventory_type;
        let hashes: Vec<UInt256> = payload.hashes.clone();
        let peer_id = peer.id();

        if !self.sessions.contains_key(&peer_id) {
            trace!(
                target: "neo",
                peer = %peer_id,
                "ignoring RestartTasks from unknown session"
            );
            return;
        }

        let mut owned_hashes = Vec::new();
        let mut restart_allowed = false;
        let now = std::time::Instant::now();
        self.with_session_mut(peer_id, |entry, this| {
            for hash in &hashes {
                if entry.session.complete_inv_task(hash) {
                    this.decrement_inv_task(hash);
                    owned_hashes.push(*hash);
                }
            }
            if !owned_hashes.is_empty() {
                restart_allowed = entry
                    .session
                    .allow_not_found_restart(owned_hashes.len(), now);
            }
        });
        for hash in &owned_hashes {
            self.forget_hash(hash);
        }
        if !owned_hashes.is_empty() && restart_allowed {
            let max_headroom =
                crate::p2p::sessions::task_session::TaskSession::MAX_PENDING_TASKS / 2;
            let other_ids: Vec<PeerId> = self
                .sessions
                .iter()
                .filter(|(other, entry)| {
                    **other != peer_id && entry.session.inv_tasks.len() < max_headroom
                })
                .map(|(other, _)| *other)
                .take(super::MAX_CONCURRENT_TASKS as usize)
                .collect();
            for other in other_ids {
                self.restart_tasks_for_session(other, inventory_type, &owned_hashes);
            }
        }
        self.request_tasks_for_peer(peer_id);
    }

    pub(super) fn broadcast_restart_tasks(&mut self, payload: InvPayload) {
        let inventory_type = payload.inventory_type;
        let hashes: Vec<UInt256> = payload.hashes.clone();

        for hash in &hashes {
            self.forget_hash(hash);
            for entry in self.sessions.values_mut() {
                entry.session.complete_inv_task(hash);
            }
            while self.global_inv_tasks.is_tracked(hash) {
                self.decrement_inv_task(hash);
            }
        }

        let session_ids: Vec<PeerId> = self.sessions.keys().copied().collect();
        for peer_id in session_ids {
            self.restart_tasks_for_session(peer_id, inventory_type, &hashes);
        }
    }
}
