//! Typed Tokio channel handles replacing the retired `neo-actors` runtime in `neo-p2p`.

use crate::p2p::remote_node::RemoteNodeCommand;
use neo_execution::ledger::{RelayOutcome, RelayReply};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::mpsc;

/// Bounded command mailbox capacity for `LocalNode` and `TaskManager`.
pub(crate) const P2P_MAILBOX_CAPACITY: usize = 65_536;

/// Bounded command mailbox capacity for a single `RemoteNode` session loop.
pub(crate) const PEER_MAILBOX_CAPACITY: usize = 4_096;

/// Bounded reply channel capacity for `RelayOutcome` deliveries to a peer session.
pub(crate) const PEER_RELAY_CAPACITY: usize = 1_024;

static NEXT_PEER_ID: AtomicU64 = AtomicU64::new(1);

/// Error-returning result alias for typed P2P handle sends and queries.
pub type ChannelResult<T> = Result<T, String>;

/// Monotonic process-local identifier for a `RemoteNode` session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PeerId(pub u64);

impl fmt::Display for PeerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "peer-{}", self.0)
    }
}

/// Allocates a fresh unique [`PeerId`].
pub fn allocate_peer_id() -> PeerId {
    PeerId(NEXT_PEER_ID.fetch_add(1, Ordering::Relaxed))
}

/// Typed, clonable handle to a running `RemoteNode` session task.
///
/// Equality and hashing are based exclusively on [`PeerId`], so `PeerRef`
/// works cleanly as a map/set key in `LocalNode` and `TaskManager`.
#[derive(Clone, Debug)]
pub struct PeerRef {
    id: PeerId,
    tx: mpsc::Sender<RemoteNodeCommand>,
    relay_tx: mpsc::Sender<RelayOutcome>,
}

impl PeerRef {
    /// Creates a new peer handle for the given identifier and bounded channels.
    pub fn new(
        id: PeerId,
        tx: mpsc::Sender<RemoteNodeCommand>,
        relay_tx: mpsc::Sender<RelayOutcome>,
    ) -> Self {
        Self { id, tx, relay_tx }
    }

    /// Returns this session's unique identifier.
    pub const fn id(&self) -> PeerId {
        self.id
    }

    /// Returns a string path-style label suitable for structured logs.
    pub fn label(&self) -> String {
        self.id.to_string()
    }

    /// Returns `true` once the session command loop has exited.
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    /// Enqueues a [`RemoteNodeCommand`] without waiting for mailbox capacity.
    pub fn try_send(&self, cmd: RemoteNodeCommand) -> ChannelResult<()> {
        self.tx.try_send(cmd).map_err(|e| e.to_string())
    }

    /// Enqueues a [`RemoteNodeCommand`] with backpressure.
    pub async fn send(&self, cmd: RemoteNodeCommand) -> ChannelResult<()> {
        self.tx.send(cmd).await.map_err(|e| e.to_string())
    }

    /// Returns a clonable sender for delivering [`RelayOutcome`] replies.
    pub fn relay_sender(&self) -> mpsc::Sender<RelayOutcome> {
        self.relay_tx.clone()
    }

    /// Wraps this session's relay channel as a [`RelayReply`].
    pub fn relay_reply(&self) -> RelayReply {
        RelayReply::Channel(self.relay_tx.clone())
    }
}

impl PartialEq for PeerRef {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for PeerRef {}

impl Hash for PeerRef {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}
