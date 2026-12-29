//! P2P connection management and state with optimized I/O.
//!
//! This module implements connection management exactly matching C# Neo's Peer and Connection classes.
//! Optimizations include:
//! - Write buffering for small messages
//! - Vectored I/O for multi-buffer writes
//! - Reduced allocations in message serialization

use super::{
    channels_config::ChannelsConfig,
    framed::{
        FrameConfig, FrameReadStep, FrameReader, WriteBuffer, flush_write_buffer,
        write_all_with_timeout, write_frame, write_frame_vectored,
    },
};
use crate::p2p::{
    error::{P2PError as NetworkError, P2PResult as NetworkResult},
    protocol_message::NetworkMessage,
};
use std::net::SocketAddr;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::{
    io::AsyncWriteExt,
    net::{
        TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
};

fn should_offload_decode(message_bytes: &[u8]) -> bool {
    message_bytes.len() > 64 * 1024
        || message_bytes
            .first()
            .is_some_and(|&flag| crate::MessageFlags::from_byte(flag).is_compressed())
}

/// Result of one stepwise receive attempt (see [`PeerConnection::receive_message_step`]).
// `Message` carries the full decoded frame while the other variants are
// dataless states; boxing `NetworkMessage` would add an indirection on the
// P2P receive hot path for no runtime benefit, so the lint is consciously
// suppressed here.
#[derive(Debug)]
pub enum ReceiveStep {
    /// A complete message was decoded.
    Message(NetworkMessage),
    /// No complete message yet; call again.
    Pending,
    /// The step deadline elapsed without data; the overall read deadline has
    /// not been exceeded yet.
    Idle,
}

/// Connection state (matches C# Neo RemoteNode state exactly)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionState {
    /// Initial connection establishing
    Connecting,

    /// TCP connection established
    Connected,

    /// Performing protocol handshake
    Handshaking,

    /// Fully connected and ready for communication
    Ready,

    /// Connection being closed
    Disconnecting,

    /// Connection closed
    Disconnected,
}

impl ConnectionState {
    /// Checks if the connection is active (can send/receive messages)
    pub fn is_active(&self) -> bool {
        matches!(
            self,
            ConnectionState::Connected | ConnectionState::Handshaking | ConnectionState::Ready
        )
    }

    /// Checks if the connection is ready for normal operations
    pub fn is_ready(&self) -> bool {
        matches!(self, ConnectionState::Ready)
    }

    /// Checks if the connection is being established
    pub fn is_connecting(&self) -> bool {
        matches!(
            self,
            ConnectionState::Connecting | ConnectionState::Handshaking
        )
    }

    /// Checks if the connection is closed or closing
    pub fn is_closed(&self) -> bool {
        matches!(
            self,
            ConnectionState::Disconnecting | ConnectionState::Disconnected
        )
    }
}

impl std::fmt::Display for ConnectionState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConnectionState::Connecting => write!(f, "Connecting"),
            ConnectionState::Connected => write!(f, "Connected"),
            ConnectionState::Handshaking => write!(f, "Handshaking"),
            ConnectionState::Ready => write!(f, "Ready"),
            ConnectionState::Disconnecting => write!(f, "Disconnecting"),
            ConnectionState::Disconnected => write!(f, "Disconnected"),
        }
    }
}

/// Peer connection (matches C# Neo RemoteNode exactly)
///
/// Optimizations:
/// - Write buffering for small messages to reduce syscall overhead
/// - Efficient message serialization with minimal allocations
#[derive(Debug)]
pub struct PeerConnection {
    /// Connection state
    pub state: ConnectionState,

    /// Framing and timeout configuration for this connection.
    pub frame_config: FrameConfig,

    /// TCP stream
    pub stream: TcpStream,

    /// Peer address
    pub address: SocketAddr,

    /// Whether we have received and processed peer handshake metadata
    pub node_info_set: bool,

    /// Whether this is an inbound connection
    pub inbound: bool,

    /// Whether the peer negotiated compression support.
    pub compression_allowed: bool,

    /// Last activity timestamp
    pub last_activity: std::time::Instant,

    /// Connection established timestamp
    pub connected_at: std::time::Instant,

    /// Write buffer for batching small writes.
    write_buffer: WriteBuffer,

    /// Persistent frame reader so buffered TCP bytes remain available across receive calls.
    frame_reader: FrameReader,

    /// Last time a stepwise read made progress (data or frame). Used to
    /// enforce the active read timeout across short read steps.
    read_progress: std::time::Instant,

    /// When the currently buffered partial frame started arriving, used to
    /// enforce a bounded per-frame deadline against Slowloris trickle attacks.
    frame_started_at: Option<std::time::Instant>,

    /// Statistics for monitoring I/O performance.
    stats: ConnectionStats,
}

/// Connection statistics for monitoring performance.
#[derive(Debug, Clone, Copy, Default)]
pub struct ConnectionStats {
    /// Number of messages sent.
    pub messages_sent: u64,
    /// Number of messages received.
    pub messages_received: u64,
    /// Total bytes sent (including protocol overhead).
    pub bytes_sent: u64,
    /// Total bytes received (including protocol overhead).
    pub bytes_received: u64,
    /// Number of buffered writes performed.
    pub buffered_writes: u64,
    /// Number of direct writes performed.
    pub direct_writes: u64,
}

impl PeerConnection {
    /// Creates a new peer connection
    pub fn new(
        stream: TcpStream,
        address: SocketAddr,
        inbound: bool,
        frame_config: FrameConfig,
    ) -> Self {
        let now = std::time::Instant::now();

        Self {
            state: ConnectionState::Connected,
            frame_config,
            stream,
            address,
            node_info_set: false,
            inbound,
            compression_allowed: false,
            last_activity: now,
            connected_at: now,
            write_buffer: WriteBuffer::default(),
            frame_reader: FrameReader::new(),
            read_progress: now,
            frame_started_at: None,
            stats: ConnectionStats::default(),
        }
    }

    /// Convenience constructor that derives `FrameConfig` from a channel configuration.
    pub fn from_channels_config(
        stream: TcpStream,
        address: SocketAddr,
        inbound: bool,
        config: &ChannelsConfig,
    ) -> Self {
        Self::new(stream, address, inbound, FrameConfig::from(config))
    }

    /// Updates the last activity timestamp
    pub fn update_activity(&mut self) {
        self.last_activity = std::time::Instant::now();
    }

    /// Gets the connection duration
    pub fn connection_duration(&self) -> std::time::Duration {
        std::time::Instant::now().duration_since(self.connected_at)
    }

    /// Gets the time since last activity
    pub fn idle_duration(&self) -> std::time::Duration {
        std::time::Instant::now().duration_since(self.last_activity)
    }

    /// Sets the connection state
    pub fn set_state(&mut self, state: ConnectionState) {
        self.state = state;
        self.update_activity();
    }

    /// Marks peer metadata as available (after handshake)
    pub fn set_node_info(&mut self) {
        self.node_info_set = true;
        self.update_activity();
    }

    /// Gets a copy of the connection statistics.
    pub fn stats(&self) -> ConnectionStats {
        self.stats
    }

    /// Rejects operations on a connection that can no longer send or receive.
    fn ensure_active(&self) -> NetworkResult<()> {
        if self.state.is_active() {
            Ok(())
        } else {
            Err(NetworkError::ConnectionError(
                "Connection not active".to_string(),
            ))
        }
    }

    /// Sends a message to the peer (matches C# RemoteNode.SendMessage exactly)
    ///
    /// Optimizations:
    /// - Uses write buffering for small messages
    /// - Minimizes allocations in serialization path
    /// - Efficient timeout handling
    #[tracing::instrument(name = "p2p_send_message", skip(self, message), fields(remote = %self.address, command = ?message.command()))]
    pub async fn send_message(&mut self, message: &NetworkMessage) -> NetworkResult<()> {
        self.ensure_active()?;

        let command = message.command();
        let bytes = message.to_wire_frame(self.compression_allowed)?;

        tracing::debug!(
            "Sending message to {}: {} bytes, command: {command:?}",
            self.address,
            bytes.len()
        );
        tracing::debug!("First bytes: {:02x?}", &bytes[..24.min(bytes.len())]);

        write_frame(
            &mut self.stream,
            &self.frame_config,
            &bytes,
            &mut self.write_buffer,
        )
        .await?;

        // Update statistics
        self.stats.messages_sent += 1;
        if bytes.len() < self.write_buffer.threshold {
            self.stats.buffered_writes += 1;
        } else {
            self.stats.direct_writes += 1;
        }
        self.stats.bytes_sent += bytes.len() as u64;

        // Update activity timestamp
        self.update_activity();

        Ok(())
    }

    /// Sends multiple messages efficiently using vectored I/O.
    ///
    /// This is more efficient than sending messages individually when
    /// multiple messages are ready to be sent at once.
    pub async fn send_messages_batch(&mut self, messages: &[NetworkMessage]) -> NetworkResult<()> {
        self.ensure_active()?;

        if messages.is_empty() {
            return Ok(());
        }

        self.flush().await?;

        // Serialize all messages
        let mut buffers: Vec<Vec<u8>> = Vec::with_capacity(messages.len());
        let mut total_bytes = 0;

        for message in messages {
            let bytes = message.to_bytes(self.compression_allowed)?;
            total_bytes += bytes.len();
            buffers.push(bytes);
        }

        let buffer_refs: Vec<&[u8]> = buffers.iter().map(Vec::as_slice).collect();
        write_frame_vectored(&mut self.stream, &self.frame_config, &buffer_refs).await?;

        // Update statistics
        self.stats.messages_sent += messages.len() as u64;
        self.stats.direct_writes += 1;
        self.stats.bytes_sent += total_bytes as u64;

        self.update_activity();

        Ok(())
    }

    /// Flushes any pending buffered writes.
    pub async fn flush(&mut self) -> NetworkResult<()> {
        flush_write_buffer(&mut self.stream, &self.frame_config, &mut self.write_buffer).await
    }

    /// Receives a message from the peer (matches C# RemoteNode.ReceiveMessage exactly)
    ///
    /// Optimizations:
    /// - Pre-allocated buffer with exact capacity
    /// - Minimal allocations during parsing
    #[tracing::instrument(name = "p2p_receive_message", skip(self), fields(remote = %self.address))]
    pub async fn receive_message(
        &mut self,
        handshake_complete: bool,
    ) -> NetworkResult<NetworkMessage> {
        self.ensure_active()?;

        let message_bytes = self
            .frame_reader
            .read_from_stream(&mut self.stream, &self.frame_config, handshake_complete)
            .await?;

        let message_len = message_bytes.len();
        let message = if should_offload_decode(&message_bytes) {
            let owned = message_bytes.to_vec();
            tokio::task::spawn_blocking(move || {
                NetworkMessage::from_bytes_with_handshake(&owned, handshake_complete)
            })
            .await
            .map_err(|err| NetworkError::ProtocolError {
                message: format!("message decode task failed: {err}"),
            })??
        } else {
            NetworkMessage::from_bytes_with_handshake(&message_bytes, handshake_complete)?
        };

        // Update statistics
        self.stats.messages_received += 1;
        self.stats.bytes_received += message_len as u64;

        self.update_activity();

        tracing::debug!(
            "Received message from {}: {} bytes, command: {:?}",
            self.address,
            message_bytes.len(),
            message.command()
        );
        tracing::debug!(
            "First bytes: {:02x?}",
            &message_bytes[..24.min(message_bytes.len())]
        );

        Ok(message)
    }

    /// Performs one bounded read step toward a complete message.
    ///
    /// Unlike [`Self::receive_message`], a call spans at most one short read
    /// step (`FrameConfig::read_step_timeout`), so callers can release the
    /// connection lock between steps and let writers proceed while a peer is
    /// silent (R11). The active read timeout is still enforced across steps
    /// via the last-progress timestamp.
    pub async fn receive_message_step(
        &mut self,
        handshake_complete: bool,
    ) -> NetworkResult<ReceiveStep> {
        self.ensure_active()?;

        match self
            .frame_reader
            .read_step(&mut self.stream, &self.frame_config, handshake_complete)
            .await?
        {
            FrameReadStep::Frame(bytes) => {
                let bytes_len = bytes.len();
                let message = if should_offload_decode(&bytes) {
                    tokio::task::spawn_blocking(move || {
                        NetworkMessage::from_bytes_with_handshake(&bytes, handshake_complete)
                    })
                    .await
                    .map_err(|err| NetworkError::ProtocolError {
                        message: format!("message decode task failed: {err}"),
                    })??
                } else {
                    NetworkMessage::from_bytes_with_handshake(&bytes, handshake_complete)?
                };
                self.stats.messages_received += 1;
                self.stats.bytes_received += bytes_len as u64;
                self.update_activity();
                let now = std::time::Instant::now();
                self.read_progress = now;
                self.frame_started_at = (!self.frame_reader.is_buffer_empty()).then_some(now);
                Ok(ReceiveStep::Message(message))
            }
            FrameReadStep::Pending => {
                let now = std::time::Instant::now();
                self.read_progress = now;
                let started = *self.frame_started_at.get_or_insert(now);
                let active_timeout = if handshake_complete {
                    self.frame_config.read_timeout_active
                } else {
                    self.frame_config.read_timeout_handshake
                };
                let max_frame_duration =
                    active_timeout.saturating_mul(crate::p2p::framed::MAX_FRAME_TIMEOUT_MULTIPLIER);
                if now.saturating_duration_since(started) >= max_frame_duration {
                    Err(NetworkError::Timeout {
                        operation: "frame read".to_string(),
                    })
                } else {
                    Ok(ReceiveStep::Pending)
                }
            }
            FrameReadStep::Idle => {
                let active_timeout = if handshake_complete {
                    self.frame_config.read_timeout_active
                } else {
                    self.frame_config.read_timeout_handshake
                };
                let max_frame_duration =
                    active_timeout.saturating_mul(crate::p2p::framed::MAX_FRAME_TIMEOUT_MULTIPLIER);
                if self.read_progress.elapsed() >= active_timeout
                    || self
                        .frame_started_at
                        .is_some_and(|started| started.elapsed() >= max_frame_duration)
                {
                    Err(NetworkError::Timeout {
                        operation: "frame read".to_string(),
                    })
                } else {
                    Ok(ReceiveStep::Idle)
                }
            }
            FrameReadStep::Closed => Err(NetworkError::ConnectionError(
                "Connection closed while reading frame".to_string(),
            )),
        }
    }

    /// Closes the connection gracefully
    pub async fn close(&mut self) -> NetworkResult<()> {
        self.state = ConnectionState::Disconnecting;

        // Flush any pending writes before closing
        if let Err(e) = self.flush().await {
            tracing::warn!(
                target: "neo",
                error = %e,
                "failed to flush pending writes before shutdown"
            );
        }

        // Shutdown the TCP stream
        match tokio::time::timeout(self.frame_config.shutdown_timeout, self.stream.shutdown()).await
        {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                tracing::warn!(
                    target: "neo",
                    error = %e,
                    "failed to shutdown connection to {}",
                    self.address
                );
            }
            Err(err) => {
                tracing::warn!(
                    target: "neo",
                    error = %err,
                    "timed out shutting down connection to {}",
                    self.address
                );
            }
        }

        self.state = ConnectionState::Disconnected;
        Ok(())
    }

    /// Splits this connection into independent read and write halves for lock-free full-duplex I/O.
    pub fn into_split(self) -> (PeerReader, PeerWriter) {
        let active = Arc::new(AtomicBool::new(self.state.is_active()));
        let (reader, writer) = self.stream.into_split();
        let peer_reader = PeerReader {
            reader,
            address: self.address,
            frame_config: self.frame_config,
            frame_reader: self.frame_reader,
            active: Arc::clone(&active),
        };
        let peer_writer = PeerWriter {
            writer,
            address: self.address,
            state: self.state,
            frame_config: self.frame_config,
            compression_allowed: self.compression_allowed,
            node_info_set: self.node_info_set,
            last_activity: self.last_activity,
            connected_at: self.connected_at,
            write_buffer: self.write_buffer,
            active,
            stats: self.stats,
        };
        (peer_reader, peer_writer)
    }

    /// Checks if the connection should be considered stale
    pub fn is_stale(&self, timeout: std::time::Duration) -> bool {
        self.idle_duration() > timeout
    }

    /// Gets connection information for debugging
    pub fn connection_info(&self) -> ConnectionInfo {
        ConnectionInfo {
            address: self.address,
            state: self.state,
            inbound: self.inbound,
            connected_at: self.connected_at,
            last_activity: self.last_activity,
            node_info_set: self.node_info_set,
            stats: self.stats,
        }
    }
}

/// Connection information for debugging and monitoring
#[derive(Debug, Clone)]
pub struct ConnectionInfo {
    /// Peer address
    pub address: SocketAddr,

    /// Connection state
    pub state: ConnectionState,

    /// Whether this is an inbound connection
    pub inbound: bool,

    /// When the connection was established
    pub connected_at: std::time::Instant,

    /// Last activity timestamp
    pub last_activity: std::time::Instant,

    /// Whether node information (handshake) has been received
    pub node_info_set: bool,

    /// Connection statistics
    pub stats: ConnectionStats,
}

impl ConnectionInfo {
    /// Gets the connection duration
    pub fn duration(&self) -> std::time::Duration {
        std::time::Instant::now().duration_since(self.connected_at)
    }

    /// Gets the idle duration
    pub fn idle_time(&self) -> std::time::Duration {
        std::time::Instant::now().duration_since(self.last_activity)
    }

    /// Gets the connection direction as string
    pub fn direction(&self) -> &'static str {
        if self.inbound { "Inbound" } else { "Outbound" }
    }
}

/// Independent read half returned by [`PeerConnection::into_split`].
#[derive(Debug)]
pub struct PeerReader {
    reader: OwnedReadHalf,
    address: SocketAddr,
    frame_config: FrameConfig,
    frame_reader: FrameReader,
    active: Arc<AtomicBool>,
}

impl PeerReader {
    /// Receives one complete P2P message from the read half without locking outbound writes.
    #[tracing::instrument(name = "p2p_receive_message", skip(self), fields(remote = %self.address))]
    pub async fn receive_message(
        &mut self,
        handshake_complete: bool,
    ) -> NetworkResult<NetworkMessage> {
        if !self.active.load(Ordering::Acquire) {
            return Err(NetworkError::ConnectionError(
                "Connection not active".to_string(),
            ));
        }

        let message_bytes = self
            .frame_reader
            .read_from_stream(&mut self.reader, &self.frame_config, handshake_complete)
            .await?;

        let frame_len = message_bytes.len();
        let message = if should_offload_decode(&message_bytes) {
            tokio::task::spawn_blocking(move || {
                NetworkMessage::from_bytes_with_handshake(&message_bytes, handshake_complete)
            })
            .await
            .map_err(|err| NetworkError::ProtocolError {
                message: format!("message decode task failed: {err}"),
            })??
        } else {
            NetworkMessage::from_bytes_with_handshake(&message_bytes, handshake_complete)?
        };
        tracing::debug!(
            "Received message from {}: {} bytes, command: {:?}",
            self.address,
            frame_len,
            message.command()
        );
        Ok(message)
    }
}

/// Independent write half returned by [`PeerConnection::into_split`].
#[derive(Debug)]
pub struct PeerWriter {
    writer: OwnedWriteHalf,
    address: SocketAddr,
    state: ConnectionState,
    frame_config: FrameConfig,
    /// Whether negotiated compression may be applied to outbound messages.
    pub compression_allowed: bool,
    node_info_set: bool,
    last_activity: std::time::Instant,
    connected_at: std::time::Instant,
    write_buffer: WriteBuffer,
    active: Arc<AtomicBool>,
    stats: ConnectionStats,
}

impl PeerWriter {
    /// Updates connection lifecycle state and shared activity flag.
    pub fn set_state(&mut self, state: ConnectionState) {
        self.state = state;
        self.active.store(state.is_active(), Ordering::Release);
        self.update_activity();
    }

    /// Marks peer metadata as available after receiving `version`.
    pub fn set_node_info(&mut self) {
        self.node_info_set = true;
        self.update_activity();
    }

    /// Updates last outbound activity timestamp.
    pub fn update_activity(&mut self) {
        self.last_activity = std::time::Instant::now();
    }

    /// Gets a copy of outbound connection statistics.
    pub fn stats(&self) -> ConnectionStats {
        self.stats
    }

    /// Returns when this connection was created.
    pub fn connected_at(&self) -> std::time::Instant {
        self.connected_at
    }

    fn ensure_active(&self) -> NetworkResult<()> {
        if self.state.is_active() {
            Ok(())
        } else {
            Err(NetworkError::ConnectionError(
                "Connection not active".to_string(),
            ))
        }
    }

    /// Serializes and writes an immediate message directly to the TCP write half.
    #[tracing::instrument(name = "p2p_send_message_immediate", skip(self, message), fields(remote = %self.address, command = ?message.command()))]
    pub async fn send_message_immediate(&mut self, message: &NetworkMessage) -> NetworkResult<()> {
        self.ensure_active()?;
        if !self.write_buffer.is_empty() {
            flush_write_buffer(&mut self.writer, &self.frame_config, &mut self.write_buffer)
                .await?;
        }

        let bytes = message.to_wire_frame(self.compression_allowed)?;
        write_all_with_timeout(&mut self.writer, self.frame_config.write_timeout, &bytes).await?;

        self.stats.messages_sent += 1;
        self.stats.direct_writes += 1;
        self.stats.bytes_sent += bytes.len() as u64;
        self.update_activity();
        Ok(())
    }

    /// Sends multiple messages in a single vectored write.
    pub async fn send_messages_batch(&mut self, messages: &[NetworkMessage]) -> NetworkResult<()> {
        self.ensure_active()?;
        if messages.is_empty() {
            return Ok(());
        }

        if !self.write_buffer.is_empty() {
            self.flush().await?;
        }

        let mut buffers = Vec::with_capacity(messages.len());
        let mut total_bytes = 0;
        for message in messages {
            let bytes = message.to_wire_frame(self.compression_allowed)?;
            total_bytes += bytes.len();
            buffers.push(bytes);
        }

        let buffer_refs: Vec<&[u8]> = buffers
            .iter()
            .map(super::protocol_message::EncodedWireFrame::as_slice)
            .collect();
        write_frame_vectored(&mut self.writer, &self.frame_config, &buffer_refs).await?;

        self.stats.messages_sent += messages.len() as u64;
        self.stats.direct_writes += 1;
        self.stats.bytes_sent += total_bytes as u64;
        self.update_activity();
        Ok(())
    }

    /// Flushes any pending buffered writes.
    pub async fn flush(&mut self) -> NetworkResult<()> {
        flush_write_buffer(&mut self.writer, &self.frame_config, &mut self.write_buffer).await
    }

    /// Flushes and shuts down the write half cleanly.
    pub async fn close(&mut self) -> NetworkResult<()> {
        self.state = ConnectionState::Disconnecting;
        self.active.store(false, Ordering::Release);

        if let Err(e) = self.flush().await {
            tracing::warn!(
                target: "neo",
                error = %e,
                "failed to flush pending writes before shutdown"
            );
        }

        match tokio::time::timeout(self.frame_config.shutdown_timeout, self.writer.shutdown()).await
        {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                tracing::warn!(
                    target: "neo",
                    error = %e,
                    "failed to shutdown connection to {}",
                    self.address
                );
            }
            Err(err) => {
                tracing::warn!(
                    target: "neo",
                    error = %err,
                    "timed out shutting down connection to {}",
                    self.address
                );
            }
        }

        self.state = ConnectionState::Disconnected;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
