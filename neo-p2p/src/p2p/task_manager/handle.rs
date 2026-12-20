use super::TaskManagerCommand;
use crate::p2p::payloads::{VersionPayload, block::Block, inv_payload::InvPayload};
use crate::p2p::{ChannelResult, P2PContext, PeerId, PeerRef};
use neo_primitives::UInt256;
use std::sync::Arc;
use tokio::sync::mpsc;

/// Typed handle for sending commands to the task manager loop.
#[derive(Clone, Debug)]
pub struct TaskManagerHandle {
    tx: mpsc::Sender<TaskManagerCommand>,
}

impl TaskManagerHandle {
    /// Wraps a bounded command sender with the task manager API.
    pub fn new(tx: mpsc::Sender<TaskManagerCommand>) -> Self {
        Self { tx }
    }

    /// Returns a reference to the underlying channel sender.
    pub fn sender(&self) -> &mpsc::Sender<TaskManagerCommand> {
        &self.tx
    }

    /// Enqueues a raw task manager command without blocking.
    pub fn tell(&self, command: TaskManagerCommand) -> ChannelResult<()> {
        self.tx.try_send(command).map_err(|e| e.to_string())
    }

    /// Enqueues a command asynchronously with backpressure.
    pub async fn send(&self, command: TaskManagerCommand) -> ChannelResult<()> {
        self.tx.send(command).await.map_err(|e| e.to_string())
    }

    /// Attaches the shared system context to the task manager.
    pub fn attach_system(&self, context: Arc<dyn P2PContext>) -> ChannelResult<()> {
        self.tell(TaskManagerCommand::AttachSystem { context })
    }

    /// Registers a peer session.
    pub fn register_peer(&self, peer: PeerRef, version: VersionPayload) -> ChannelResult<()> {
        self.tell(TaskManagerCommand::Register { peer, version })
    }

    /// Updates a peer's last advertised block index.
    pub fn update_peer(&self, peer: PeerRef, last_block_index: u32) -> ChannelResult<()> {
        self.tell(TaskManagerCommand::Update {
            peer,
            last_block_index,
        })
    }

    /// Announces new inventory tasks from a peer.
    pub fn new_tasks(&self, peer: PeerRef, payload: InvPayload) -> ChannelResult<()> {
        self.tell(TaskManagerCommand::NewTasks { peer, payload })
    }

    /// Restarts inventory tasks for a specific peer.
    pub fn restart_tasks(&self, peer: PeerRef, payload: InvPayload) -> ChannelResult<()> {
        self.tell(TaskManagerCommand::RestartTasks { peer, payload })
    }

    /// Broadcasts inventory restart requests across registered peer sessions.
    pub fn broadcast_restart_tasks(&self, payload: InvPayload) -> ChannelResult<()> {
        self.tell(TaskManagerCommand::BroadcastRestartTasks { payload })
    }

    /// Releases heights that the blockchain rejected or evicted from its
    /// unverified cache so `TaskManager` can re-request them immediately
    /// instead of waiting for `PERSISTENCE_FRONTIER_TIMEOUT`.
    pub fn release_block_heights(&self, heights: Vec<u32>) -> ChannelResult<()> {
        if heights.is_empty() {
            return Ok(());
        }
        self.tell(TaskManagerCommand::ReleaseBlockHeights { heights })
    }

    /// Triggers immediate persistence-frontier recovery and clears stale peer backoffs.
    pub fn recover_stalled_sync(&self) -> ChannelResult<()> {
        self.tell(TaskManagerCommand::RecoverStalledSync)
    }

    /// Marks a peer-delivered inventory item as completed.
    pub fn inventory_completed(
        &self,
        peer: PeerRef,
        hash: UInt256,
        block: Option<Arc<Block>>,
        block_index: Option<u32>,
    ) -> ChannelResult<()> {
        self.tell(TaskManagerCommand::InventoryCompleted {
            peer,
            hash,
            block,
            block_index,
        })
    }

    /// Releases only `peer`'s local block task after peer-local `known_hashes`
    /// deduplication without cancelling other peers' requests for `block_index`.
    pub fn inventory_duplicate(
        &self,
        peer: PeerRef,
        hash: UInt256,
        block_index: u32,
    ) -> ChannelResult<()> {
        self.tell(TaskManagerCommand::InventoryDuplicate {
            peer,
            hash,
            block_index,
        })
    }

    /// Records that a peer delivered headers.
    pub fn headers(&self, peer: PeerRef) -> ChannelResult<()> {
        self.tell(TaskManagerCommand::Headers { peer })
    }

    /// Forgets a hash whose inventory processing failed before acceptance.
    pub fn forget_hash(&self, hash: UInt256) -> ChannelResult<()> {
        self.tell(TaskManagerCommand::ForgetHash { hash })
    }

    /// Notifies the task manager that `peer_id`'s session task exited.
    pub fn try_peer_terminated(&self, peer_id: PeerId) -> ChannelResult<()> {
        self.tell(TaskManagerCommand::PeerTerminated { peer_id })
    }

    /// Asynchronously notifies the task manager that `peer_id`'s session task exited.
    pub async fn peer_terminated(&self, peer_id: PeerId) -> ChannelResult<()> {
        self.send(TaskManagerCommand::PeerTerminated { peer_id })
            .await
    }
}
