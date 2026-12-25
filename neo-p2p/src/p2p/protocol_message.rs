//! Strongly-typed protocol message vocabulary and network message framing.
//!
//! Mirrors `Neo.Network.P2P.Messages.ProtocolMessage` and `NetworkMessage`.
//! This module is the central dispatch type: every decoded inbound frame
//! becomes a [`ProtocolMessage`] variant, and every outbound response is
//! constructed from one.
//!
//! # Dependencies
//!
//! Only `neo-protocol` canonical payloads (`Block`, `Header`, `Transaction`,
//! `Extensible`), this crate's own payload types, `neo-codec`, and `neo-primitives`.

use super::message::Message;
use super::message_command::MessageCommand;
use super::message_flags::MessageFlags;
use super::payloads::headers_payload::HeadersPayload;
use super::payloads::merkle_block_payload::MerkleBlockPayload;
use super::payloads::{
    AddrPayload, FilterAddPayload, FilterLoadPayload, GetBlockByIndexPayload, GetBlocksPayload,
    InvPayload, PingPayload, VersionPayload,
};
use neo_primitives::codec::{BinaryWriter, MemoryReader, Serializable};
use neo_protocol::payloads::{Block, Extensible, Transaction};
use std::ops::Deref;
use std::sync::{Arc, OnceLock};

// ---------------------------------------------------------------------------
// MessageHeader
// ---------------------------------------------------------------------------

/// Header metadata attached to every P2P message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageHeader {
    /// Command opcode that identifies the payload type.
    pub command: MessageCommand,
}

// ---------------------------------------------------------------------------
// ProtocolMessage
// ---------------------------------------------------------------------------

/// Strongly-typed representation of every payload carried by the Neo P2P protocol.
#[derive(Debug, Clone)]
pub enum ProtocolMessage {
    /// Version handshake payload exchanged when a connection is established.
    Version(VersionPayload),
    /// Acknowledgement of a peer's version handshake.
    Verack,
    /// Request for the peer's known node addresses.
    GetAddr,
    /// Response carrying a batch of node addresses.
    Addr(AddrPayload),
    /// Latency probe sent to a connected peer.
    Ping(PingPayload),
    /// Reply to a `Ping` latency probe.
    Pong(PingPayload),
    /// Request for block headers starting at a given height.
    GetHeaders(GetBlockByIndexPayload),
    /// Response carrying a batch of block headers.
    Headers(HeadersPayload),
    /// Request for full blocks identified by hash.
    GetBlocks(GetBlocksPayload),
    /// Request for the contents of the peer's memory pool.
    Mempool,
    /// Inventory announcement of known blocks or transactions.
    Inv(InvPayload),
    /// Request for payloads advertised by an inventory message.
    GetData(InvPayload),
    /// Request for a single block identified by index.
    GetBlockByIndex(GetBlockByIndexPayload),
    /// Notice that one or more requested payloads are unavailable.
    NotFound(InvPayload),
    /// A transaction broadcast across the network.
    Transaction(Transaction),
    /// A consensus-approved block.
    Block(Block),
    /// Extensible payload carrying consensus or plugin data.
    Extensible(Extensible),
    /// Bloom filter configuration applied to a peer connection.
    FilterLoad(FilterLoadPayload),
    /// Entry added to the peer's bloom filter.
    FilterAdd(FilterAddPayload),
    /// Request to clear the peer's bloom filter.
    FilterClear,
    /// Filtered block containing only the matching transactions.
    MerkleBlock(MerkleBlockPayload),
    /// Deprecated administrative alert message (raw bytes).
    Alert(Vec<u8>),
    /// Deprecated rejection notice for refused messages (raw bytes).
    Reject(Vec<u8>),
    /// Unrecognized message preserved for diagnostics or forwarding.
    Unknown {
        /// Command observed on the wire.
        command: MessageCommand,
        /// Raw bytes of the unrecognized payload.
        bytes: Vec<u8>,
    },
}

impl ProtocolMessage {
    /// Returns the underlying command associated with this payload.
    pub fn command(&self) -> MessageCommand {
        match self {
            Self::Version(_) => MessageCommand::Version,
            Self::Verack => MessageCommand::Verack,
            Self::GetAddr => MessageCommand::GetAddr,
            Self::Addr(_) => MessageCommand::Addr,
            Self::Ping(_) => MessageCommand::Ping,
            Self::Pong(_) => MessageCommand::Pong,
            Self::GetHeaders(_) => MessageCommand::GetHeaders,
            Self::Headers(_) => MessageCommand::Headers,
            Self::GetBlocks(_) => MessageCommand::GetBlocks,
            Self::Mempool => MessageCommand::Mempool,
            Self::Inv(_) => MessageCommand::Inv,
            Self::GetData(_) => MessageCommand::GetData,
            Self::GetBlockByIndex(_) => MessageCommand::GetBlockByIndex,
            Self::NotFound(_) => MessageCommand::NotFound,
            Self::Transaction(_) => MessageCommand::Transaction,
            Self::Block(_) => MessageCommand::Block,
            Self::Extensible(_) => MessageCommand::Extensible,
            Self::FilterLoad(_) => MessageCommand::FilterLoad,
            Self::FilterAdd(_) => MessageCommand::FilterAdd,
            Self::FilterClear => MessageCommand::FilterClear,
            Self::MerkleBlock(_) => MessageCommand::MerkleBlock,
            Self::Alert(_) => MessageCommand::Alert,
            Self::Reject(_) => MessageCommand::Reject,
            Self::Unknown { command, .. } => *command,
        }
    }

    /// Convenience constructor for pong replies.
    pub fn pong(nonce: u32) -> Self {
        Self::pong_with_block_index(0, nonce)
    }

    /// Creates a pong reply with a specific block index and nonce.
    pub fn pong_with_block_index(block_index: u32, nonce: u32) -> Self {
        Self::Pong(PingPayload::create_with_nonce(block_index, nonce))
    }

    /// Whether this payload should attempt compression when serialized.
    pub fn should_try_compress(&self) -> bool {
        !matches!(self, Self::Unknown { .. }) && self.command().allows_compression()
    }

    /// Returns the exact payload length this message writes when uncompressed.
    ///
    /// The outbound batcher charges this value against its 64 KiB budget
    /// instead of serializing eagerly, so a queued message costs one `size()`
    /// walk rather than a temporary payload buffer. Compression can only shrink
    /// a payload, so the value is also an upper bound for the compressed frame.
    pub fn wire_payload_size(&self) -> usize {
        match self {
            Self::Version(p) => p.size(),
            Self::Addr(p) => p.size(),
            Self::Ping(p) => p.size(),
            Self::Pong(p) => p.size(),
            Self::GetHeaders(p) => p.size(),
            Self::Headers(p) => p.size(),
            Self::GetBlocks(p) => p.size(),
            Self::Inv(p) => p.size(),
            Self::GetData(p) => p.size(),
            Self::GetBlockByIndex(p) => p.size(),
            Self::NotFound(p) => p.size(),
            Self::Transaction(p) => p.size(),
            Self::Block(p) => p.size(),
            Self::Extensible(p) => p.size(),
            Self::FilterLoad(p) => p.size(),
            Self::FilterAdd(p) => p.size(),
            Self::MerkleBlock(p) => p.size(),
            Self::Verack | Self::GetAddr | Self::Mempool | Self::FilterClear => 0,
            Self::Alert(bytes) | Self::Reject(bytes) => bytes.len(),
            Self::Unknown { bytes, .. } => bytes.len(),
        }
    }

    /// Serializes the payload into its binary representation.
    pub fn to_bytes(&self) -> P2PResult<Vec<u8>> {
        self.serialize_payload()
    }

    /// Reconstructs the payload from its binary form and command discriminator.
    pub fn from_bytes(command: MessageCommand, data: &[u8]) -> P2PResult<Self> {
        Self::deserialize_payload(command, data)
    }

    fn serialize_payload_into(&self, writer: &mut BinaryWriter) -> P2PResult<()> {
        match self {
            Self::Version(p) => p.serialize(writer),
            Self::Addr(p) => p.serialize(writer),
            Self::Ping(p) => p.serialize(writer),
            Self::Pong(p) => p.serialize(writer),
            Self::GetHeaders(p) => p.serialize(writer),
            Self::Headers(p) => p.serialize(writer),
            Self::GetBlocks(p) => p.serialize(writer),
            Self::Inv(p) => p.serialize(writer),
            Self::GetData(p) => p.serialize(writer),
            Self::GetBlockByIndex(p) => p.serialize(writer),
            Self::NotFound(p) => p.serialize(writer),
            Self::Transaction(p) => p.serialize(writer),
            Self::Block(p) => p.serialize(writer),
            Self::Extensible(p) => p.serialize(writer),
            Self::FilterLoad(p) => p.serialize(writer),
            Self::FilterAdd(p) => p.serialize(writer),
            Self::MerkleBlock(p) => p.serialize(writer),
            Self::Verack | Self::GetAddr | Self::Mempool | Self::FilterClear => Ok(()),
            Self::Alert(bytes) | Self::Reject(bytes) => writer.write_bytes(bytes),
            Self::Unknown { bytes, .. } => writer.write_bytes(bytes),
        }
        .map_err(|e| P2PMessageError::Io(e.to_string()))
    }

    fn serialize_payload(&self) -> P2PResult<Vec<u8>> {
        match self {
            Self::Version(p) => serialize_typed(p),
            Self::Addr(p) => serialize_typed(p),
            Self::Ping(p) => serialize_typed(p),
            Self::Pong(p) => serialize_typed(p),
            Self::GetHeaders(p) => serialize_typed(p),
            Self::Headers(p) => serialize_typed(p),
            Self::GetBlocks(p) => serialize_typed(p),
            Self::Inv(p) => serialize_typed(p),
            Self::GetData(p) => serialize_typed(p),
            Self::GetBlockByIndex(p) => serialize_typed(p),
            Self::NotFound(p) => serialize_typed(p),
            Self::Transaction(p) => serialize_typed(p),
            Self::Block(p) => serialize_typed(p),
            Self::Extensible(p) => serialize_typed(p),
            Self::FilterLoad(p) => serialize_typed(p),
            Self::FilterAdd(p) => serialize_typed(p),
            Self::MerkleBlock(p) => serialize_typed(p),
            Self::Verack | Self::GetAddr | Self::Mempool | Self::FilterClear => Ok(Vec::new()),
            Self::Alert(bytes) | Self::Reject(bytes) => Ok(bytes.clone()),
            Self::Unknown { bytes, .. } => Ok(bytes.clone()),
        }
    }

    fn deserialize_payload(command: MessageCommand, data: &[u8]) -> P2PResult<Self> {
        let message = match command {
            MessageCommand::Version => Self::Version(deserialize_typed(data)?),
            MessageCommand::Addr => Self::Addr(deserialize_typed(data)?),
            MessageCommand::Ping => Self::Ping(deserialize_typed(data)?),
            MessageCommand::Pong => Self::Pong(deserialize_typed(data)?),
            MessageCommand::GetHeaders => Self::GetHeaders(deserialize_typed(data)?),
            MessageCommand::Headers => Self::Headers(deserialize_typed(data)?),
            MessageCommand::GetBlocks => Self::GetBlocks(deserialize_typed(data)?),
            MessageCommand::Inv => Self::Inv(deserialize_typed(data)?),
            MessageCommand::GetData => Self::GetData(deserialize_typed(data)?),
            MessageCommand::GetBlockByIndex => Self::GetBlockByIndex(deserialize_typed(data)?),
            MessageCommand::NotFound => Self::NotFound(deserialize_typed(data)?),
            MessageCommand::Transaction => Self::Transaction(deserialize_typed(data)?),
            MessageCommand::Block => Self::Block(deserialize_typed(data)?),
            MessageCommand::Extensible => Self::Extensible(deserialize_typed(data)?),
            MessageCommand::FilterLoad => Self::FilterLoad(deserialize_typed(data)?),
            MessageCommand::FilterAdd => Self::FilterAdd(deserialize_typed(data)?),
            MessageCommand::MerkleBlock => Self::MerkleBlock(deserialize_typed(data)?),
            MessageCommand::Verack => {
                ensure_empty(command, data)?;
                Self::Verack
            }
            MessageCommand::GetAddr => {
                ensure_empty(command, data)?;
                Self::GetAddr
            }
            MessageCommand::Mempool => {
                ensure_empty(command, data)?;
                Self::Mempool
            }
            MessageCommand::FilterClear => {
                ensure_empty(command, data)?;
                Self::FilterClear
            }
            MessageCommand::Alert => {
                ensure_empty(command, data)?;
                Self::Alert(Vec::new())
            }
            MessageCommand::Reject => {
                ensure_empty(command, data)?;
                Self::Reject(Vec::new())
            }
            MessageCommand::Unknown(value) => Self::Unknown {
                command: MessageCommand::Unknown(value),
                bytes: data.to_vec(),
            },
        };
        Ok(message)
    }
}

// ---------------------------------------------------------------------------
// NetworkMessage
// ---------------------------------------------------------------------------

/// Encoded P2P wire frame returned by [`NetworkMessage::to_wire_frame`].
///
/// Uncached single-peer messages stay [`Self::Owned`] without extra atomic
/// allocation; fanout messages created via
/// [`NetworkMessage::with_shared_wire_cache`] share a single [`Arc`] buffer
/// across every recipient peer.
#[derive(Debug, Clone)]
pub enum EncodedWireFrame {
    /// Freshly serialized wire bytes for an uncached message.
    Owned(Vec<u8>),
    /// Reference-counted wire bytes shared across all clones of a fanout message.
    Shared(Arc<[u8]>),
}

impl EncodedWireFrame {
    /// Borrows the encoded wire bytes.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        match self {
            Self::Owned(bytes) => bytes.as_slice(),
            Self::Shared(bytes) => bytes.as_ref(),
        }
    }

    /// Copies or unwraps into an owned `Vec<u8>`.
    #[inline]
    #[must_use]
    pub fn into_vec(self) -> Vec<u8> {
        match self {
            Self::Owned(bytes) => bytes,
            Self::Shared(bytes) => bytes.to_vec(),
        }
    }
}

impl Deref for EncodedWireFrame {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl AsRef<[u8]> for EncodedWireFrame {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

#[derive(Debug, Default)]
struct EncodedWireCache {
    uncompressed: OnceLock<Arc<[u8]>>,
    compressed: OnceLock<Arc<[u8]>>,
}

/// Fully decoded network message combining header metadata and typed payload.
#[derive(Debug, Clone)]
pub struct NetworkMessage {
    /// Header metadata.
    pub header: MessageHeader,
    /// Message flags (e.g. compression state).
    pub flags: MessageFlags,
    /// Strongly typed payload.
    pub payload: ProtocolMessage,
    /// Raw payload bytes as sent on the wire (populated only when retained explicitly).
    wire_payload: Option<Vec<u8>>,
    /// Original wire-payload byte length captured on decode without copying the payload.
    wire_payload_len: usize,
    /// Lazily populated shared wire-frame cache enabled for fanout broadcasts.
    encoded_cache: Option<Arc<EncodedWireCache>>,
}

impl NetworkMessage {
    /// Creates a new network message from the supplied payload.
    pub fn new(payload: ProtocolMessage) -> Self {
        let command = payload.command();
        Self {
            header: MessageHeader { command },
            flags: MessageFlags::NONE,
            payload,
            wire_payload: None,
            wire_payload_len: 0,
            encoded_cache: None,
        }
    }

    /// Enables lazy single-encode wire-frame sharing across clones of this message.
    ///
    /// Call once before fanning out a broadcast message so every peer reuses the
    /// exact same serialized (and optionally LZ4-compressed) frame buffer.
    #[must_use]
    pub fn with_shared_wire_cache(mut self) -> Self {
        if self.encoded_cache.is_none() {
            self.encoded_cache = Some(Arc::new(EncodedWireCache::default()));
        }
        self
    }

    /// Convenience accessor for the command associated with the payload.
    pub fn command(&self) -> MessageCommand {
        self.header.command
    }

    /// Returns the original wire-format payload if available.
    pub fn wire_payload(&self) -> Option<&[u8]> {
        self.wire_payload.as_deref()
    }

    /// Returns the original wire-format payload byte length captured during decode.
    #[inline]
    pub fn wire_payload_len(&self) -> usize {
        self.wire_payload
            .as_ref()
            .map_or(self.wire_payload_len, Vec::len)
    }

    /// Returns an upper bound, in bytes, for this message as written on the wire.
    ///
    /// The value covers the flags byte, the command byte, the var-length prefix
    /// and the uncompressed payload. Negotiated compression can only shrink the
    /// payload, so this is safe to use as a memory/write-budget charge.
    pub fn wire_size(&self) -> usize {
        let payload = self.payload.wire_payload_size();
        2 + neo_primitives::codec::var_int::encoded_len(payload as u64) + payload
    }

    /// Returns the message encoded as wire bytes, reusing the shared fanout cache
    /// when enabled via [`Self::with_shared_wire_cache`].
    pub fn to_wire_frame(&self, allow_compression: bool) -> P2PResult<EncodedWireFrame> {
        let Some(cache) = &self.encoded_cache else {
            return self
                .to_bytes(allow_compression)
                .map(EncodedWireFrame::Owned);
        };
        let may_compress = allow_compression
            && self.payload.should_try_compress()
            && self.payload.wire_payload_size() > neo_primitives::codec::COMPRESSION_MIN_SIZE;
        if !may_compress {
            if let Some(cached) = cache.uncompressed.get() {
                return Ok(EncodedWireFrame::Shared(Arc::clone(cached)));
            }
            let encoded: Arc<[u8]> = Arc::from(self.to_bytes(false)?);
            let _ = cache.uncompressed.set(Arc::clone(&encoded));
            return Ok(EncodedWireFrame::Shared(encoded));
        }
        if let Some(cached) = cache.compressed.get() {
            return Ok(EncodedWireFrame::Shared(Arc::clone(cached)));
        }
        let encoded: Arc<[u8]> = Arc::from(self.to_bytes(true)?);
        if encoded.first() == Some(&MessageFlags::NONE.to_byte()) {
            // Compression did not shrink the frame, so uncompressed peers share it too.
            let _ = cache.uncompressed.set(Arc::clone(&encoded));
        }
        let _ = cache.compressed.set(Arc::clone(&encoded));
        Ok(EncodedWireFrame::Shared(encoded))
    }

    /// Returns the message encoded as wire bytes (flags + command + payload).
    ///
    /// `allow_compression` mirrors the C# `Message.ToArray(bool)` behaviour.
    pub fn to_bytes(&self, allow_compression: bool) -> P2PResult<Vec<u8>> {
        let try_compress = allow_compression && self.payload.should_try_compress();
        let payload_size = self.payload.wire_payload_size();
        if payload_size > super::message::PAYLOAD_MAX_SIZE {
            return Err(P2PMessageError::InvalidMessage(format!(
                "Payload exceeds maximum size ({payload_size} > {})",
                super::message::PAYLOAD_MAX_SIZE
            )));
        }
        if !try_compress || payload_size <= neo_primitives::codec::COMPRESSION_MIN_SIZE {
            let header_len = 2 + neo_primitives::codec::var_int::encoded_len(payload_size as u64);
            let mut writer = BinaryWriter::with_capacity(header_len + payload_size);
            writer
                .write_u8(MessageFlags::NONE.to_byte())
                .map_err(|e| P2PMessageError::Io(e.to_string()))?;
            writer
                .write_u8(self.header.command.to_byte())
                .map_err(|e| P2PMessageError::Io(e.to_string()))?;
            writer
                .write_var_int(payload_size as u64)
                .map_err(|e| P2PMessageError::Io(e.to_string()))?;
            self.payload.serialize_payload_into(&mut writer)?;
            let bytes = writer.into_bytes();
            if bytes.len() - header_len == payload_size {
                return Ok(bytes);
            }
            return Message::encode_wire_bytes(self.header.command, &bytes[header_len..], false)
                .map_err(|e| P2PMessageError::InvalidMessage(e.to_string()));
        }
        let payload_bytes = self.payload.to_bytes()?;
        Message::encode_wire_bytes(self.header.command, &payload_bytes, true)
            .map_err(|e| P2PMessageError::InvalidMessage(e.to_string()))
    }

    /// Decodes a message from raw wire bytes (flags + command + var payload).
    pub fn from_bytes(bytes: &[u8]) -> P2PResult<Self> {
        Self::from_bytes_with_handshake(bytes, true)
    }

    /// Decodes a message from raw wire bytes while enforcing pre-/post-handshake
    /// per-command uncompressed payload budgets before LZ4 decompression.
    pub fn from_bytes_with_handshake(bytes: &[u8], handshake_complete: bool) -> P2PResult<Self> {
        let mut reader = MemoryReader::new(bytes);
        let flags = MessageFlags::from_byte(
            reader
                .read_u8()
                .map_err(|e| P2PMessageError::InvalidMessage(e.to_string()))?,
        );
        let command_byte = reader
            .read_u8()
            .map_err(|e| P2PMessageError::InvalidMessage(e.to_string()))?;
        let command = MessageCommand::from_byte(command_byte)
            .map_err(|e| P2PMessageError::InvalidMessage(e.to_string()))?;

        let payload_len = usize::try_from(
            reader
                .read_var_int(super::message::PAYLOAD_MAX_SIZE as u64)
                .map_err(|e| P2PMessageError::InvalidMessage(e.to_string()))?,
        )
        .map_err(|_| P2PMessageError::InvalidMessage("payload length overflow".into()))?;
        let max_tx = neo_protocol::payloads::transaction::MAX_TRANSACTION_SIZE;
        let max_wire_length = if command == MessageCommand::Transaction {
            if flags.is_compressed() {
                max_tx + (max_tx / 255) + 64
            } else {
                max_tx
            }
        } else {
            super::message::PAYLOAD_MAX_SIZE
        };
        if payload_len > max_wire_length {
            return Err(P2PMessageError::InvalidMessage(format!(
                "The {command:?} payload size exceeds the maximum of {max_wire_length} bytes."
            )));
        }

        let payload_start = bytes.len().saturating_sub(reader.remaining());
        let payload_end = payload_start
            .checked_add(payload_len)
            .ok_or_else(|| P2PMessageError::InvalidMessage("payload end overflow".into()))?;
        if payload_end > bytes.len() {
            return Err(P2PMessageError::InvalidMessage(
                "unexpected EOF reading payload".into(),
            ));
        }
        if payload_end != bytes.len() {
            return Err(P2PMessageError::InvalidMessage(
                "trailing data after message".into(),
            ));
        }
        let wire_slice = &bytes[payload_start..payload_end];

        // Neo v3.11.6 (`Message.TryDeserialize`, PR #4947): payload-less commands must not
        // carry a payload or set the Compressed flag, and compressed payloads cannot be empty.
        let is_payloadless = matches!(
            command,
            MessageCommand::Verack
                | MessageCommand::GetAddr
                | MessageCommand::Mempool
                | MessageCommand::FilterClear
                | MessageCommand::Reject
                | MessageCommand::Alert
        );
        if is_payloadless && (!wire_slice.is_empty() || flags.is_compressed()) {
            return Err(P2PMessageError::InvalidMessage(format!(
                "Command {command:?} must not carry a payload or Compressed flag"
            )));
        }

        let decompressed_owned;
        let payload_raw: &[u8] = if flags.is_compressed() {
            if wire_slice.is_empty() {
                return Err(P2PMessageError::InvalidMessage(
                    "Compressed P2P payload cannot be empty".into(),
                ));
            }
            let max_uncompressed = super::framed_codec::command_max_uncompressed_payload_size(
                command,
                handshake_complete,
            );
            decompressed_owned = neo_primitives::codec::decompress_lz4(
                wire_slice,
                max_uncompressed,
            )
            .map_err(|e| {
                P2PMessageError::InvalidMessage(format!("Failed to decompress payload: {e}"))
            })?;
            if decompressed_owned.is_empty() {
                return Err(P2PMessageError::InvalidMessage(
                    "Decompressed P2P payload cannot be empty".into(),
                ));
            }
            &decompressed_owned
        } else {
            wire_slice
        };

        let payload = ProtocolMessage::from_bytes(command, payload_raw)?;

        Ok(Self {
            header: MessageHeader { command },
            flags,
            payload,
            wire_payload: None,
            wire_payload_len: wire_slice.len(),
            encoded_cache: None,
        })
    }
}

// ---------------------------------------------------------------------------
// Error type for protocol message operations
// ---------------------------------------------------------------------------

/// Error type for protocol message serialization/deserialization.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum P2PMessageError {
    /// The message bytes are structurally invalid.
    InvalidMessage(String),
    /// An I/O error during serialization.
    Io(String),
}

impl std::fmt::Display for P2PMessageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidMessage(msg) => write!(f, "invalid message: {msg}"),
            Self::Io(msg) => write!(f, "io error: {msg}"),
        }
    }
}

impl std::error::Error for P2PMessageError {}

/// Result alias for protocol message operations.
pub type P2PResult<T> = Result<T, P2PMessageError>;

// ---------------------------------------------------------------------------
// Serialization helpers
// ---------------------------------------------------------------------------

fn serialize_typed<T: Serializable>(payload: &T) -> P2PResult<Vec<u8>> {
    let mut writer = BinaryWriter::with_capacity(payload.size());
    payload
        .serialize(&mut writer)
        .map_err(|e| P2PMessageError::Io(e.to_string()))?;
    Ok(writer.into_bytes())
}

fn deserialize_typed<T: Serializable>(bytes: &[u8]) -> P2PResult<T> {
    let mut reader = MemoryReader::new(bytes);
    let payload = T::deserialize(&mut reader).map_err(|e| P2PMessageError::Io(e.to_string()))?;
    if reader.remaining() != 0 {
        return Err(P2PMessageError::InvalidMessage(
            "trailing bytes present after payload deserialization".into(),
        ));
    }
    Ok(payload)
}

fn ensure_empty(command: MessageCommand, bytes: &[u8]) -> P2PResult<()> {
    if bytes.is_empty() {
        Ok(())
    } else {
        Err(P2PMessageError::InvalidMessage(format!(
            "command {command:?} does not carry a payload but {} byte(s) were provided",
            bytes.len()
        )))
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::p2p::payloads::InventoryType;
    use neo_primitives::UInt256;

    #[test]
    fn protocol_message_command_mapping_is_complete() {
        let cases: Vec<(ProtocolMessage, MessageCommand)> = vec![
            (ProtocolMessage::Verack, MessageCommand::Verack),
            (ProtocolMessage::GetAddr, MessageCommand::GetAddr),
            (ProtocolMessage::Mempool, MessageCommand::Mempool),
            (ProtocolMessage::FilterClear, MessageCommand::FilterClear),
            (ProtocolMessage::Alert(vec![1, 2]), MessageCommand::Alert),
            (ProtocolMessage::Reject(vec![3]), MessageCommand::Reject),
        ];
        for (msg, expected_cmd) in cases {
            assert_eq!(msg.command(), expected_cmd);
        }
    }

    #[test]
    fn empty_payload_serializes_to_empty_vec() {
        for msg in [
            ProtocolMessage::Verack,
            ProtocolMessage::GetAddr,
            ProtocolMessage::Mempool,
            ProtocolMessage::FilterClear,
        ] {
            assert!(msg.to_bytes().unwrap().is_empty());
        }
    }

    #[test]
    fn payloadless_alert_and_reject_forbid_non_empty_bytes() {
        let alert_bytes = vec![0xA1, 0xA2, 0xA3];
        assert!(ProtocolMessage::from_bytes(MessageCommand::Alert, &alert_bytes).is_err());
        assert!(ProtocolMessage::from_bytes(MessageCommand::Reject, &alert_bytes).is_err());
        assert!(ProtocolMessage::from_bytes(MessageCommand::Verack, &alert_bytes).is_err());
        assert!(ProtocolMessage::from_bytes(MessageCommand::Alert, &[]).is_ok());
        assert!(ProtocolMessage::from_bytes(MessageCommand::Reject, &[]).is_ok());
    }

    #[test]
    fn unknown_command_preserves_bytes() {
        let data = vec![0xBB, 0xCC];
        let decoded = ProtocolMessage::from_bytes(MessageCommand::Unknown(0xFE), &data).unwrap();
        match decoded {
            ProtocolMessage::Unknown { command, bytes } => {
                assert_eq!(command, MessageCommand::Unknown(0xFE));
                assert_eq!(bytes, data);
            }
            other => panic!("expected Unknown, got {other:?}"),
        }
    }

    #[test]
    fn ensure_empty_rejects_non_empty_payload() {
        let err = ProtocolMessage::from_bytes(MessageCommand::FilterClear, &[0x01]).unwrap_err();
        assert!(
            matches!(err, P2PMessageError::InvalidMessage(msg) if msg.contains("does not carry a payload"))
        );
    }

    #[test]
    fn ping_payload_roundtrips() {
        let ping = PingPayload::create_with_nonce(42, 7);
        let msg = ProtocolMessage::Ping(ping);
        let bytes = msg.to_bytes().unwrap();

        let decoded = ProtocolMessage::from_bytes(MessageCommand::Ping, &bytes).unwrap();
        match decoded {
            ProtocolMessage::Ping(p) => {
                assert_eq!(p.last_block_index, 42);
                assert_eq!(p.nonce, 7);
            }
            other => panic!("expected Ping, got {other:?}"),
        }
    }

    #[test]
    fn network_message_roundtrips_empty_payload() {
        let original = NetworkMessage::new(ProtocolMessage::Verack);
        let bytes = original.to_bytes(true).unwrap();
        let decoded = NetworkMessage::from_bytes(&bytes).unwrap();

        assert_eq!(decoded.command(), MessageCommand::Verack);
        assert!(matches!(decoded.payload, ProtocolMessage::Verack));
    }

    #[test]
    fn network_message_from_bytes_rejects_short_input() {
        let err = NetworkMessage::from_bytes(&[0x00]).unwrap_err();
        assert!(matches!(err, P2PMessageError::InvalidMessage(_)));
    }

    #[test]
    fn pong_convenience_constructor() {
        let pong = ProtocolMessage::pong_with_block_index(100, 55);
        match pong {
            ProtocolMessage::Pong(p) => {
                assert_eq!(p.last_block_index, 100);
                assert_eq!(p.nonce, 55);
            }
            _ => panic!("expected Pong"),
        }
    }

    #[test]
    fn should_try_compress_respects_unknown_variant() {
        let unknown = ProtocolMessage::Unknown {
            command: MessageCommand::Block,
            bytes: vec![0; 1024],
        };
        assert!(!unknown.should_try_compress());

        let block = ProtocolMessage::Block(Block::new());
        assert!(block.should_try_compress());
    }

    #[test]
    fn wire_size_matches_the_serialized_frame_without_compression() {
        let inv = InvPayload::create(InventoryType::Transaction, &[UInt256::from([3u8; 32])]);
        let messages = [
            NetworkMessage::new(ProtocolMessage::Verack),
            NetworkMessage::new(ProtocolMessage::Mempool),
            NetworkMessage::new(ProtocolMessage::Ping(PingPayload::create_with_nonce(7, 77))),
            NetworkMessage::new(ProtocolMessage::Inv(inv)),
            NetworkMessage::new(ProtocolMessage::Alert(vec![1, 2, 3])),
            NetworkMessage::new(ProtocolMessage::Unknown {
                command: MessageCommand::Unknown(0x99),
                bytes: vec![9; 300],
            }),
        ];

        for message in messages {
            let serialized = message
                .to_bytes(false)
                .expect("serializes without compression");
            assert_eq!(message.wire_size(), serialized.len(), "{message:?}");
        }
    }

    #[test]
    fn compressed_ping_exceeding_command_cap_is_rejected_before_allocating() {
        // Compress 1 KiB of zeros as a Ping message (command uncompressed limit is 64 bytes).
        let huge = vec![0u8; 1024];
        let compressed = neo_primitives::codec::compress_lz4(&huge).expect("compress");
        let mut wire = Vec::new();
        wire.push(MessageFlags::COMPRESSED.to_byte());
        wire.push(MessageCommand::Ping.to_byte());
        neo_primitives::codec::var_int::write_var_bytes(&compressed, &mut wire);

        let err = NetworkMessage::from_bytes_with_handshake(&wire, false)
            .expect_err("oversized compressed Ping must be rejected");
        assert!(matches!(err, P2PMessageError::InvalidMessage(_)));

        // Pre-handshake Block payload larger than 16 KiB must also be rejected before decompression.
        let large_block = vec![0u8; 32 * 1024];
        let compressed_block =
            neo_primitives::codec::compress_lz4(&large_block).expect("compress block");
        let mut block_wire = Vec::new();
        block_wire.push(MessageFlags::COMPRESSED.to_byte());
        block_wire.push(MessageCommand::Block.to_byte());
        neo_primitives::codec::var_int::write_var_bytes(&compressed_block, &mut block_wire);

        let pre_err = NetworkMessage::from_bytes_with_handshake(&block_wire, false)
            .expect_err("oversized pre-handshake Block must be rejected");
        assert!(matches!(pre_err, P2PMessageError::InvalidMessage(_)));

        // Compressed payloads whose uncompressed size exceeds the command cap are rejected
        // before allocation (C# v3.11.3 and NeoGo both accept small inbound compressed frames
        // while enforcing uncompressed caps).
        let over_4k = vec![0u8; 8 * 1024];
        let compressed_over_4k =
            neo_primitives::codec::compress_lz4(&over_4k).expect("compress 8 KiB");
        for cmd in [
            MessageCommand::Unknown(0x99),
            MessageCommand::Alert,
            MessageCommand::Reject,
        ] {
            let mut wire = Vec::new();
            wire.push(MessageFlags::COMPRESSED.to_byte());
            wire.push(cmd.to_byte());
            neo_primitives::codec::var_int::write_var_bytes(&compressed_over_4k, &mut wire);
            let err = NetworkMessage::from_bytes_with_handshake(&wire, false)
                .expect_err("oversized pre-handshake compressed command must be rejected");
            assert!(matches!(err, P2PMessageError::InvalidMessage(_)));
        }

        // Reject / Alert / Unknown budget post-handshake is 4 KiB (reject 8 KiB).
        let mut raw_alert = Vec::new();
        raw_alert.push(MessageFlags::NONE.to_byte());
        raw_alert.push(MessageCommand::Alert.to_byte());
        neo_primitives::codec::var_int::write_var_bytes(&over_4k, &mut raw_alert);
        // Neo v3.11.6 (PR #4947): Alert / Reject are strictly payload-less (0 bytes),
        // while Unknown post-handshake remains capped at 4 KiB.
        assert_eq!(
            crate::p2p::framed_codec::command_max_uncompressed_payload_size(
                MessageCommand::Alert,
                true
            ),
            0
        );
        assert_eq!(
            crate::p2p::framed_codec::command_max_uncompressed_payload_size(
                MessageCommand::Reject,
                true
            ),
            0
        );
        assert_eq!(
            crate::p2p::framed_codec::command_max_uncompressed_payload_size(
                MessageCommand::Unknown(0x99),
                true
            ),
            4 * 1024
        );
        let _ = raw_alert;
    }

    #[test]
    fn shared_wire_cache_reuses_single_encoded_buffer_across_clones() {
        let uncached = NetworkMessage::new(ProtocolMessage::GetAddr);
        assert!(matches!(
            uncached.to_wire_frame(false).expect("encode uncached"),
            EncodedWireFrame::Owned(_)
        ));

        let hashes = vec![neo_primitives::UInt256::from([0x11; 32]); 16];
        let inv = InvPayload::new(crate::p2p::payloads::InventoryType::Transaction, hashes);
        let msg = NetworkMessage::new(ProtocolMessage::Inv(inv)).with_shared_wire_cache();
        let peer_a = msg.clone();
        let peer_b = msg.clone();

        let expected_raw = msg.to_bytes(false).expect("expected raw");
        let expected_cmp = msg.to_bytes(true).expect("expected compressed");
        let frame_a = peer_a.to_wire_frame(false).expect("frame a");
        let frame_b = peer_b.to_wire_frame(false).expect("frame b");
        assert_eq!(frame_a.as_slice(), expected_raw.as_slice());
        match (frame_a, frame_b) {
            (EncodedWireFrame::Shared(a), EncodedWireFrame::Shared(b)) => {
                assert!(Arc::ptr_eq(&a, &b), "uncompressed fanout must share Arc");
            }
            _ => panic!("expected Shared wire frames"),
        }

        let cmp_a = peer_a.to_wire_frame(true).expect("cmp a");
        let cmp_b = peer_b.to_wire_frame(true).expect("cmp b");
        assert_eq!(cmp_a.as_slice(), expected_cmp.as_slice());
        match (cmp_a, cmp_b) {
            (EncodedWireFrame::Shared(a), EncodedWireFrame::Shared(b)) => {
                assert!(Arc::ptr_eq(&a, &b), "compressed fanout must share Arc");
            }
            _ => panic!("expected Shared compressed frames"),
        }
    }
}
