use super::{SessionEntry, TaskManager};
use crate::p2p::payloads::VersionPayload;
use crate::p2p::sessions::task_session::TaskSession;
use crate::p2p::{PeerId, PeerRef};
use tracing::trace;

impl TaskManager {
    pub(super) fn register_session(&mut self, peer: PeerRef, version: VersionPayload) {
        let peer_id = peer.id();
        if self.sessions.contains_key(&peer_id) {
            trace!(target: "neo", peer = %peer_id, "task session already registered");
            return;
        }
        if peer.is_closed() {
            trace!(target: "neo", peer = %peer_id, "ignoring closed peer session");
            return;
        }

        let session = TaskSession::new(&version);
        self.sessions
            .insert(peer_id, SessionEntry { peer, session });
        trace!(target: "neo", peer = %peer_id, "task session registered successfully");
        self.request_tasks_for_peer(peer_id);
    }

    pub(super) fn update_session(&mut self, peer: &PeerRef, last_block_index: u32) {
        let peer_id = peer.id();
        if let Some(entry) = self.sessions.get_mut(&peer_id) {
            entry.session.update_last_block_index(last_block_index);
        }
        self.request_tasks_for_peer(peer_id);
    }

    pub(super) fn remove_session_by_id(&mut self, peer_id: PeerId) {
        if let Some(entry) = self.sessions.remove(&peer_id) {
            for hash in entry.session.inv_tasks.keys() {
                self.decrement_inv_task(hash);
            }
            for index in entry.session.index_tasks.keys() {
                self.decrement_index_task(*index);
            }
            let dropped: Vec<(u32, neo_primitives::UInt256)> = entry
                .session
                .received_block
                .into_iter()
                .filter(|(index, _)| *index > self.last_seen_persisted_index)
                .collect();
            self.forget_unheld_hashes(&dropped);
        }
        self.request_tasks_all();
    }
}
