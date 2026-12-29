use super::{LocalNode, LocalNodeCommand, RelayInventory, RemoteNodeSnapshot};
use crate::p2p::{ChannelResult, ChannelsConfig, PeerCommand};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

/// Typed envelope accepted by the `LocalNode` background loop.
#[derive(Debug)]
pub enum LocalNodeMsg {
    /// Peer lifecycle and connection-management commands.
    Peer(PeerCommand),
    /// Node query, relay, and network-event commands.
    Local(LocalNodeCommand),
    /// Immediate peer maintenance timer tick.
    Timer,
}

/// Typed facade for sending commands to the local node loop.
#[derive(Clone, Debug)]
pub struct LocalNodeHandle {
    tx: mpsc::Sender<LocalNodeMsg>,
}

impl LocalNodeHandle {
    /// Wraps a bounded command sender with the local node command boundary.
    pub fn new(tx: mpsc::Sender<LocalNodeMsg>) -> Self {
        Self { tx }
    }

    /// Returns a reference to the underlying channel sender.
    pub fn sender(&self) -> &mpsc::Sender<LocalNodeMsg> {
        &self.tx
    }

    /// Returns `true` once the local node loop has exited.
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    /// Enqueues a raw [`LocalNodeMsg`] without waiting for capacity.
    pub fn try_send(&self, msg: LocalNodeMsg) -> ChannelResult<()> {
        self.tx.try_send(msg).map_err(|e| e.to_string())
    }

    /// Enqueues a raw [`LocalNodeMsg`] with backpressure.
    pub async fn send(&self, msg: LocalNodeMsg) -> ChannelResult<()> {
        self.tx.send(msg).await.map_err(|e| e.to_string())
    }

    /// Sends a local node command without waiting for mailbox capacity.
    pub fn tell(&self, command: LocalNodeCommand) -> ChannelResult<()> {
        self.try_send(LocalNodeMsg::Local(command))
    }

    /// Sends a peer command without waiting for mailbox capacity.
    pub fn try_peer(&self, command: PeerCommand) -> ChannelResult<()> {
        self.try_send(LocalNodeMsg::Peer(command))
    }

    /// Sends a peer command asynchronously with backpressure.
    pub async fn send_peer(&self, command: PeerCommand) -> ChannelResult<()> {
        self.send(LocalNodeMsg::Peer(command)).await
    }

    /// Triggers an immediate peer maintenance timer tick.
    pub fn trigger_timer(&self) -> ChannelResult<()> {
        self.try_send(LocalNodeMsg::Timer)
    }

    async fn ask<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<T>) -> LocalNodeCommand,
    ) -> ChannelResult<T>
    where
        T: Send + 'static,
    {
        let (reply, response) = oneshot::channel();
        self.tell(build(reply))?;
        response
            .await
            .map_err(|_| "local node loop dropped response".to_string())
    }

    /// Starts or reconfigures local node networking.
    ///
    /// When `config.tcp` is set, the listener socket is bound synchronously so
    /// bind errors (`EADDRINUSE`, `EACCES`) fail fast instead of terminating
    /// the background actor loop silently.
    pub fn configure(&self, mut config: ChannelsConfig) -> ChannelResult<()> {
        let prebound_listener = if let Some(endpoint) = config.tcp {
            let listener = super::actor::bind_p2p_listener(endpoint)
                .map_err(|err| format!("failed to bind P2P TCP listener on {endpoint}: {err}"))?;
            listener
                .set_nonblocking(true)
                .map_err(|err| format!("failed to set P2P listener non-blocking: {err}"))?;
            if let Ok(local_addr) = listener.local_addr() {
                config.tcp = Some(local_addr);
            }
            Some(listener)
        } else {
            None
        };
        self.try_peer(PeerCommand::Configure {
            config,
            prebound_listener,
        })
    }

    /// Records a connected peer snapshot.
    pub fn add_peer(
        &self,
        remote_address: SocketAddr,
        listener_tcp_port: Option<u16>,
        version: u32,
        services: u64,
        last_block_index: u32,
    ) -> ChannelResult<()> {
        self.tell(LocalNodeCommand::AddPeer {
            remote_address,
            listener_tcp_port,
            version,
            services,
            last_block_index,
        })
    }

    /// Adds endpoints to the unconnected peer queue.
    pub fn add_unconnected_peers(&self, endpoints: Vec<SocketAddr>) -> ChannelResult<()> {
        self.tell(LocalNodeCommand::AddUnconnectedPeers { endpoints })
    }

    /// Updates the last reported block height for a peer.
    pub fn update_peer_height(
        &self,
        remote_address: SocketAddr,
        last_block_index: u32,
    ) -> ChannelResult<()> {
        self.tell(LocalNodeCommand::UpdatePeerHeight {
            remote_address,
            last_block_index,
        })
    }

    /// Removes a connected peer.
    pub async fn remove_peer(&self, remote_address: SocketAddr) -> ChannelResult<bool> {
        self.ask(|reply| LocalNodeCommand::RemovePeer {
            remote_address,
            reply,
        })
        .await
    }

    /// Bans an address for `duration` and disconnects its live sessions.
    /// Resolves once both are done.
    pub async fn ban_peer(
        &self,
        ip: IpAddr,
        duration: Duration,
        reason: impl Into<String>,
    ) -> ChannelResult<()> {
        self.ask(|reply| LocalNodeCommand::BanPeer {
            ip,
            duration,
            reason: reason.into(),
            reply,
        })
        .await
    }

    /// Disconnects live sessions from `ip` without adding an IP ban.
    pub fn disconnect_ip(&self, ip: IpAddr, reason: impl Into<String>) -> ChannelResult<()> {
        self.tx
            .try_send(LocalNodeMsg::Local(LocalNodeCommand::DisconnectIp {
                ip,
                reason: reason.into(),
            }))
            .map_err(|e| e.to_string())
    }

    /// Forces seed DNS resolution and dials fresh outbound endpoints even when
    /// peers are already connected.
    pub fn rebootstrap_seeds(&self) -> ChannelResult<()> {
        self.tx
            .try_send(LocalNodeMsg::Local(LocalNodeCommand::RebootstrapSeeds))
            .map_err(|e| e.to_string())
    }

    /// Returns the connected peer count.
    pub async fn peer_count(&self) -> ChannelResult<usize> {
        self.ask(|reply| LocalNodeCommand::PeerCount { reply })
            .await
    }

    /// Returns the queued unconnected peer count.
    pub async fn unconnected_count(&self) -> ChannelResult<usize> {
        self.ask(|reply| LocalNodeCommand::UnconnectedCount { reply })
            .await
    }

    /// Returns queued unconnected peer endpoints.
    pub async fn unconnected_peers(&self) -> ChannelResult<Vec<SocketAddr>> {
        self.ask(|reply| LocalNodeCommand::GetUnconnectedPeers { reply })
            .await
    }

    /// Returns connected peer endpoints.
    pub async fn peers(&self) -> ChannelResult<Vec<SocketAddr>> {
        self.ask(|reply| LocalNodeCommand::GetPeers { reply }).await
    }

    /// Returns connected outbound peer endpoints only.
    pub async fn outbound_peers(&self) -> ChannelResult<Vec<SocketAddr>> {
        self.ask(|reply| LocalNodeCommand::GetOutboundPeers { reply })
            .await
    }

    /// Returns detailed connected peer snapshots.
    pub async fn remote_node_snapshots(&self) -> ChannelResult<Vec<RemoteNodeSnapshot>> {
        self.ask(|reply| LocalNodeCommand::GetRemoteNodes { reply })
            .await
    }

    /// Fetches the shared local node state.
    pub async fn local_node_state(&self) -> ChannelResult<Arc<LocalNode>> {
        self.ask(|reply| LocalNodeCommand::GetInstance { reply })
            .await
    }

    /// Relays inventory to peers.
    pub fn relay_directly(
        &self,
        inventory: RelayInventory,
        block_index: Option<u32>,
    ) -> ChannelResult<()> {
        self.tell(LocalNodeCommand::RelayDirectly {
            inventory,
            block_index,
        })
    }

    /// Sends inventory directly to peers.
    pub fn send_directly(
        &self,
        inventory: RelayInventory,
        block_index: Option<u32>,
    ) -> ChannelResult<()> {
        self.tell(LocalNodeCommand::SendDirectly {
            inventory,
            block_index,
        })
    }

    /// Broadcasts `Inv` payloads (grouped via `InvPayload::create_group`) to connected peers.
    pub fn broadcast_inv(
        &self,
        inventory_type: crate::p2p::payloads::InventoryType,
        hashes: Vec<neo_primitives::UInt256>,
    ) -> ChannelResult<()> {
        if hashes.is_empty() {
            return Ok(());
        }
        self.tell(LocalNodeCommand::BroadcastInv {
            inventory_type,
            hashes,
        })
    }
}
