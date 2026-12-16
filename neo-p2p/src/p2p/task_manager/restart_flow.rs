use super::TaskManager;
use crate::p2p::payloads::{InventoryType, inv_payload::InvPayload};
use neo_actors::ActorRef;
use neo_primitives::UInt256;
use tracing::trace;

impl TaskManager {
    pub(super) fn restart_tasks_for_session(
        &mut self,
        path: &str,
        inventory_type: InventoryType,
        hashes: &[UInt256],
    ) {
        self.with_session_mut(path, move |entry, this| {
            let actor_ref = entry.actor.clone();
            this.schedule_inv_requests(
                entry,
                &actor_ref,
                hashes,
                inventory_type,
                "failed to restart inventory fetch from peer",
            );
        });
    }

    pub(super) fn on_restart_tasks(&mut self, actor: &ActorRef, payload: InvPayload) {
        let inventory_type = payload.inventory_type;
        let hashes: Vec<UInt256> = payload.hashes.clone();
        let path = actor.path().to_string();

        if !self.sessions.contains_key(&path) {
            trace!(
                target: "neo",
                actor = %path,
                "ignoring RestartTasks from unknown session"
            );
            return;
        }

        // Only release counts this session actually owns. `NotFound` is
        // peer-controlled and may name a hash tracked by another session;
        // decrementing unconditionally stole that session's task slot and let
        // more than MAX_CONCURRENT_TASKS peers request the same inventory.
        let mut owned_hashes = Vec::new();
        let mut restart_allowed = false;
        let now = std::time::Instant::now();
        self.with_session_mut(&path, |entry, this| {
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
            let other_paths: Vec<String> = self
                .sessions
                .iter()
                .filter(|(other, entry)| {
                    other.as_str() != path.as_str() && entry.session.inv_tasks.len() < max_headroom
                })
                .map(|(other, _)| other.clone())
                .take(super::MAX_CONCURRENT_TASKS as usize)
                .collect();
            for other in other_paths {
                self.restart_tasks_for_session(&other, inventory_type, &owned_hashes);
            }
        }
        self.request_tasks_for_path(&path);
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

        let session_paths: Vec<String> = self.sessions.keys().cloned().collect();
        for path in session_paths {
            self.restart_tasks_for_session(&path, inventory_type, &hashes);
        }
    }
}
