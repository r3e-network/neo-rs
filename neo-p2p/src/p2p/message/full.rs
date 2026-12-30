//! Neo `Message` implementation (mirrors the C# class) with optimized serialization.
//!
//! Optimizations:
//! - Pre-allocated buffer capacity estimation to reduce reallocations
//! - Efficient serialization path with minimal intermediate allocations
//! - Reusable buffer support for high-throughput scenarios

use crate::p2p::error::P2PError;
use crate::{MessageCommand, MessageFlags};
use neo_primitives::codec::{BinaryWriter, IoError, IoResult, MemoryReader, Serializable};
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

pub(super) use crate::message::PAYLOAD_MAX_SIZE;

/// Minimum size in bytes for data to be considered for compression.
const COMPRESSION_MIN_SIZE: usize = neo_primitives::codec::COMPRESSION_MIN_SIZE;
/// Threshold in bytes below which compression is skipped.
const COMPRESSION_THRESHOLD: usize = neo_primitives::codec::COMPRESSION_THRESHOLD;

/// Default buffer capacity for small messages (avoids reallocation for common cases).
const DEFAULT_MESSAGE_CAPACITY: usize = 256;

/// Neo network message (parity with `Neo.Network.P2P.Message`).
#[derive(Debug)]
pub struct Message {
    /// Message flags (e.g. compression bit).
    pub flags: MessageFlags,
    /// Message command discriminator.
    pub command: MessageCommand,
    /// Uncompressed payload bytes (matches `_payloadRaw` in C#).
    pub payload_raw: Vec<u8>,
    /// Wire-format compressed payload bytes (populated lazily when compressed and
    /// never duplicated for uncompressed frames).
    payload_compressed: OnceLock<Vec<u8>>,
    /// Exact on-wire compressed byte length when decoded from a compressed frame,
    /// allowing `size()` to match C# `Message.Size` in O(1) without re-compressing.
    wire_compressed_len: Option<usize>,
}

impl Clone for Message {
    fn clone(&self) -> Self {
        let payload_compressed = OnceLock::new();
        if let Some(bytes) = self.payload_compressed.get() {
            let _ = payload_compressed.set(bytes.clone());
        }
        Self {
            flags: self.flags,
            command: self.command,
            payload_raw: self.payload_raw.clone(),
            payload_compressed,
            wire_compressed_len: self.wire_compressed_len,
        }
    }
}

impl PartialEq for Message {
    fn eq(&self, other: &Self) -> bool {
        self.flags == other.flags
            && self.command == other.command
            && self.payload_raw == other.payload_raw
    }
}

impl Eq for Message {}

impl Serialize for Message {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Wire<'a> {
            flags: MessageFlags,
            command: MessageCommand,
            payload_raw: &'a [u8],
            payload_compressed: &'a [u8],
        }
        Wire {
            flags: self.flags,
            command: self.command,
            payload_raw: &self.payload_raw,
            payload_compressed: self.payload_compressed(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Message {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Wire {
            flags: MessageFlags,
            command: MessageCommand,
            payload_raw: Vec<u8>,
            #[serde(default)]
            payload_compressed: Vec<u8>,
        }
        let wire = Wire::deserialize(deserializer)?;
        let payload_compressed = OnceLock::new();
        let wire_compressed_len =
            if wire.flags.is_compressed() && !wire.payload_compressed.is_empty() {
                let len = wire.payload_compressed.len();
                let _ = payload_compressed.set(wire.payload_compressed);
                Some(len)
            } else {
                None
            };
        Ok(Self {
            flags: wire.flags,
            command: wire.command,
            payload_raw: wire.payload_raw,
            payload_compressed,
            wire_compressed_len,
        })
    }
}

type Result<T> = std::result::Result<T, P2PError>;

fn write_var_int_at(value: u64, dst: &mut [u8]) {
    use neo_primitives::codec::var_int::{
        VAR_INT_U16_MARKER, VAR_INT_U32_MARKER, VAR_INT_U64_MARKER,
    };
    if value < u64::from(VAR_INT_U16_MARKER) {
        dst[0] = value as u8;
    } else if value <= 0xFFFF {
        dst[0] = VAR_INT_U16_MARKER;
        dst[1..3].copy_from_slice(&(value as u16).to_le_bytes());
    } else if value <= 0xFFFF_FFFF {
        dst[0] = VAR_INT_U32_MARKER;
        dst[1..5].copy_from_slice(&(value as u32).to_le_bytes());
    } else {
        dst[0] = VAR_INT_U64_MARKER;
        dst[1..9].copy_from_slice(&value.to_le_bytes());
    }
}

impl Message {
    /// Creates a new message with optional compression.
    ///
    /// `enable_compression` mirrors the C# behaviour of only attempting
    /// compression when the caller explicitly allows it (e.g. when peers
    /// negotiated compression support).
    ///
    /// Optimizations:
    /// - Estimates buffer capacity upfront to minimize reallocations
    /// - Avoids intermediate Vec copies where possible
    pub fn create<T>(
        command: MessageCommand,
        payload: Option<&T>,
        enable_compression: bool,
    ) -> Result<Self>
    where
        T: Serializable,
    {
        // Estimate capacity for the BinaryWriter to avoid reallocations
        let estimated_capacity = payload.map_or(0, |p| p.size().max(DEFAULT_MESSAGE_CAPACITY));

        let payload_bytes = if let Some(payload) = payload {
            let mut writer = BinaryWriter::with_capacity(estimated_capacity);
            payload.serialize(&mut writer).map_err(|e| {
                P2PError::invalid_message(format!("Failed to serialize payload: {e}"))
            })?;
            writer.into_bytes()
        } else {
            Vec::new()
        };

        Self::create_from_payload_bytes(command, payload_bytes, enable_compression)
    }

    /// Creates a new message from already serialized payload bytes.
    pub(crate) fn create_from_payload_bytes(
        command: MessageCommand,
        payload_bytes: Vec<u8>,
        enable_compression: bool,
    ) -> Result<Self> {
        if payload_bytes.len() > PAYLOAD_MAX_SIZE {
            return Err(P2PError::invalid_message(format!(
                "Payload exceeds maximum size ({} > {PAYLOAD_MAX_SIZE})",
                payload_bytes.len()
            )));
        }

        let mut flags = MessageFlags::NONE;
        let payload_compressed = OnceLock::new();
        let mut wire_compressed_len = None;

        // C# uses strict > comparison for compression threshold
        // Match this exactly to ensure cross-implementation compatibility
        if enable_compression
            && command.allows_compression()
            && payload_bytes.len() > COMPRESSION_MIN_SIZE
            && let Ok(compressed) = neo_primitives::codec::compress_lz4(&payload_bytes)
            && compressed.len() + COMPRESSION_THRESHOLD < payload_bytes.len()
        {
            wire_compressed_len = Some(compressed.len());
            let _ = payload_compressed.set(compressed);
            flags = MessageFlags::COMPRESSED;
        }

        Ok(Self {
            flags,
            command,
            payload_raw: payload_bytes,
            payload_compressed,
            wire_compressed_len,
        })
    }

    /// Encodes `payload_bytes` directly into a wire frame without cloning `payload_bytes`
    /// into both `payload_raw` and `payload_compressed`.
    pub(crate) fn encode_wire_bytes(
        command: MessageCommand,
        payload_bytes: &[u8],
        enable_compression: bool,
    ) -> Result<Vec<u8>> {
        if payload_bytes.len() > PAYLOAD_MAX_SIZE {
            return Err(P2PError::invalid_message(format!(
                "Payload exceeds maximum size ({} > {PAYLOAD_MAX_SIZE})",
                payload_bytes.len()
            )));
        }

        if enable_compression
            && command.allows_compression()
            && payload_bytes.len() > COMPRESSION_MIN_SIZE
        {
            let pred_vlen = neo_primitives::codec::var_int::encoded_len(
                payload_bytes
                    .len()
                    .saturating_sub(COMPRESSION_THRESHOLD + 1) as u64,
            );
            let prefix = 2 + pred_vlen;
            let max_comp = neo_primitives::codec::lz4_max_output_size(payload_bytes.len());
            let mut out = vec![0u8; prefix + max_comp];
            if let Ok(comp_len) =
                neo_primitives::codec::compress_lz4_into(payload_bytes, &mut out[prefix..])
                && comp_len + COMPRESSION_THRESHOLD < payload_bytes.len()
            {
                let actual_vlen = neo_primitives::codec::var_int::encoded_len(comp_len as u64);
                let actual_prefix = 2 + actual_vlen;
                if actual_prefix != prefix {
                    out.copy_within(prefix..prefix + comp_len, actual_prefix);
                }
                out[0] = MessageFlags::COMPRESSED.to_byte();
                out[1] = command.to_byte();
                write_var_int_at(comp_len as u64, &mut out[2..actual_prefix]);
                out.truncate(actual_prefix + comp_len);
                return Ok(out);
            }
            out.clear();
            let needed = Self::wire_len(payload_bytes.len());
            if out.capacity() < needed {
                out.reserve(needed);
            }
            out.push(MessageFlags::NONE.to_byte());
            out.push(command.to_byte());
            neo_primitives::codec::var_int::write_var_bytes(payload_bytes, &mut out);
            return Ok(out);
        }

        let mut out = Vec::with_capacity(Self::wire_len(payload_bytes.len()));
        out.push(MessageFlags::NONE.to_byte());
        out.push(command.to_byte());
        neo_primitives::codec::var_int::write_var_bytes(payload_bytes, &mut out);
        Ok(out)
    }

    /// Reconstructs a message using on-wire payload bytes.
    pub fn from_wire_parts(
        flags: MessageFlags,
        command: MessageCommand,
        wire_payload: &[u8],
    ) -> Result<Self> {
        let payload_raw = Self::decode_wire_payload(flags, command, wire_payload)?;
        Ok(Self {
            flags,
            command,
            payload_raw,
            payload_compressed: OnceLock::new(),
            wire_compressed_len: (flags.is_compressed() && !wire_payload.is_empty())
                .then_some(wire_payload.len()),
        })
    }

    /// Reconstructs a message from uncompressed payload bytes while preserving
    /// an explicit flag state supplied by a higher protocol layer.
    pub fn from_payload_with_flags(
        mut flags: MessageFlags,
        command: MessageCommand,
        payload_bytes: Vec<u8>,
    ) -> Self {
        let payload_compressed = OnceLock::new();
        let mut wire_compressed_len = None;
        if flags.is_compressed() {
            match neo_primitives::codec::compress_lz4(&payload_bytes) {
                Ok(compressed) => {
                    wire_compressed_len = Some(compressed.len());
                    let _ = payload_compressed.set(compressed);
                }
                Err(err) => {
                    tracing::warn!(
                        target: "neo::p2p",
                        error = %err,
                        command = ?command,
                        "failed to recompress payload for message handlers"
                    );
                    flags = MessageFlags::NONE;
                }
            }
        }

        Self {
            flags,
            command,
            payload_raw: payload_bytes,
            payload_compressed,
            wire_compressed_len,
        }
    }

    /// Returns `true` when the payload is currently compressed.
    pub fn is_compressed(&self) -> bool {
        self.flags.is_compressed()
    }

    /// Returns the raw (uncompressed) payload bytes.
    pub fn payload(&self) -> &[u8] {
        &self.payload_raw
    }

    /// Returns the payload as it will be written on the wire.
    pub fn payload_compressed(&self) -> &[u8] {
        self.try_payload_compressed().unwrap_or(&self.payload_raw)
    }

    fn try_payload_compressed(&self) -> Option<&[u8]> {
        if !self.is_compressed() || self.payload_raw.is_empty() {
            return Some(&self.payload_raw);
        }
        if let Some(bytes) = self.payload_compressed.get() {
            return Some(bytes.as_slice());
        }
        let compressed = neo_primitives::codec::compress_lz4(&self.payload_raw).ok()?;
        Some(
            self.payload_compressed
                .get_or_init(|| compressed)
                .as_slice(),
        )
    }

    /// Selects the wire payload: compressed bytes unless the caller forbids
    /// compression (or lazy re-compression fails), in which case the raw
    /// payload is written with the compression bit cleared.
    fn wire_parts(&self, enable_compression: bool) -> (MessageFlags, &[u8]) {
        if enable_compression && self.is_compressed() {
            if let Some(compressed) = self.try_payload_compressed() {
                (self.flags, compressed)
            } else {
                (
                    MessageFlags::from_byte(
                        self.flags.to_byte() & !MessageFlags::COMPRESSED.to_byte(),
                    ),
                    self.payload(),
                )
            }
        } else if !self.is_compressed() {
            (self.flags, self.payload())
        } else {
            (MessageFlags::NONE, self.payload())
        }
    }

    /// Total wire size of a message carrying a `payload_len`-byte payload.
    fn wire_len(payload_len: usize) -> usize {
        1 + 1 + neo_primitives::codec::var_int::encoded_len(payload_len as u64) + payload_len
    }

    /// Serialises the message to bytes, optionally forcing decompression.
    ///
    /// Optimizations:
    /// - Pre-calculates required capacity to avoid buffer growth
    /// - Uses single allocation for the output buffer
    pub fn to_bytes(&self, enable_compression: bool) -> IoResult<Vec<u8>> {
        let (flags, payload) = self.wire_parts(enable_compression);

        // Calculate exact size needed to avoid reallocations
        let mut writer = BinaryWriter::with_capacity(Self::wire_len(payload.len()));

        writer.write_u8(flags.to_byte())?;
        writer.write_u8(self.command.to_byte())?;
        writer.write_var_bytes(payload)?;
        Ok(writer.into_bytes())
    }

    /// Serializes the message into an existing buffer (for buffer reuse).
    ///
    /// This is useful for high-throughput scenarios where buffer reuse
    /// is desired to reduce allocation overhead.
    ///
    /// Returns the number of bytes written.
    pub fn serialize_into(
        &self,
        buffer: &mut Vec<u8>,
        enable_compression: bool,
    ) -> IoResult<usize> {
        let start_len = buffer.len();
        let (flags, payload) = self.wire_parts(enable_compression);

        // Reserve capacity to avoid reallocations
        buffer.reserve(Self::wire_len(payload.len()));

        buffer.push(flags.to_byte());
        buffer.push(self.command.to_byte());
        neo_primitives::codec::var_int::write_var_bytes(payload, buffer);

        Ok(buffer.len() - start_len)
    }

    /// Decodes a borrowed on-wire payload slice directly into `payload_raw` without
    /// allocating an intermediate compressed copy.
    fn decode_wire_payload(
        flags: MessageFlags,
        command: MessageCommand,
        wire_payload: &[u8],
    ) -> Result<Vec<u8>> {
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
        if is_payloadless && (!wire_payload.is_empty() || flags.is_compressed()) {
            return Err(P2PError::invalid_message(format!(
                "Command {command:?} must not carry a payload or Compressed flag"
            )));
        }

        if wire_payload.is_empty() {
            if flags.is_compressed() {
                return Err(P2PError::invalid_message(
                    "Compressed P2P payload cannot be empty",
                ));
            }
            return Ok(Vec::new());
        }

        // C# checks the limit before inflating or deserializing: bound both
        // Transaction and small control/handshake commands so compressed frames
        // cannot trigger oversized allocations.
        let max_length =
            super::super::framed_codec::command_max_uncompressed_payload_size(command, true);

        if flags.is_compressed() {
            let decompressed = neo_primitives::codec::decompress_lz4(wire_payload, max_length)
                .map_err(|err| {
                    P2PError::invalid_message(format!("Failed to decompress payload: {err}"))
                })?;
            if decompressed.is_empty() {
                return Err(P2PError::invalid_message(
                    "Decompressed P2P payload cannot be empty",
                ));
            }
            Ok(decompressed)
        } else {
            if wire_payload.len() > max_length {
                return Err(P2PError::invalid_message(format!(
                    "The {command:?} payload size exceeds the maximum of {max_length} bytes."
                )));
            }
            Ok(wire_payload.to_vec())
        }
    }

    /// Get payload size (matches C# `Size` property).
    pub fn size(&self) -> usize {
        let payload_len = if self.is_compressed() {
            self.wire_compressed_len
                .unwrap_or_else(|| self.payload_compressed().len())
        } else {
            self.payload_raw.len()
        };
        Self::wire_len(payload_len)
    }

    /// Attempts to deserialize the payload into a strongly typed representation.
    pub fn to_protocol_message(&self) -> Result<super::super::ProtocolMessage> {
        super::super::ProtocolMessage::from_bytes(self.command, &self.payload_raw)
            .map_err(|e| P2PError::invalid_message(e.to_string()))
    }
}

impl Serializable for Message {
    fn deserialize(reader: &mut MemoryReader) -> neo_primitives::codec::IoResult<Self> {
        let flags = MessageFlags::from_byte(reader.read_u8()?);
        let command = MessageCommand::from_byte(reader.read_u8()?).map_err(|_| {
            IoError::invalid_data_with_context("Message::deserialize", "invalid command value")
        })?;

        // Bound wire-buffer allocation for `Transaction` messages before reading
        // all bytes so an attacker cannot force a `PAYLOAD_MAX_SIZE` allocation.
        let payload_len = usize::try_from(reader.read_var_int(PAYLOAD_MAX_SIZE as u64)?)
            .map_err(|_| IoError::Format)?;
        let max_tx = neo_protocol::payloads::transaction::MAX_TRANSACTION_SIZE;
        let max_wire_length = if command == MessageCommand::Transaction {
            if flags.is_compressed() {
                max_tx + (max_tx / 255) + 64
            } else {
                max_tx
            }
        } else {
            PAYLOAD_MAX_SIZE
        };
        if payload_len > max_wire_length {
            return Err(IoError::invalid_data(format!(
                "The {command:?} payload size exceeds the maximum of {max_tx} bytes."
            )));
        }
        let pos = reader.position();
        let end = pos.checked_add(payload_len).ok_or(IoError::Format)?;
        let wire_slice = reader.as_slice().get(pos..end).ok_or(IoError::Format)?;
        let payload_raw = Self::decode_wire_payload(flags, command, wire_slice)
            .map_err(|err| IoError::invalid_data(err.to_string()))?;
        reader.set_position(end)?;

        Ok(Self {
            flags,
            command,
            payload_raw,
            payload_compressed: OnceLock::new(),
            wire_compressed_len: (flags.is_compressed() && !wire_slice.is_empty())
                .then_some(wire_slice.len()),
        })
    }

    fn serialize(&self, writer: &mut BinaryWriter) -> neo_primitives::codec::IoResult<()> {
        let (flags, payload) = self.wire_parts(true);
        writer.write_u8(flags.to_byte())?;
        writer.write_u8(self.command.to_byte())?;
        writer.write_var_bytes(payload)?;
        Ok(())
    }

    fn size(&self) -> usize {
        self.size()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_primitives::codec::{BinaryWriter, MemoryReader, Serializable};

    #[derive(Default)]
    struct DummyPayload {
        bytes: Vec<u8>,
    }

    impl Serializable for DummyPayload {
        fn serialize(&self, writer: &mut BinaryWriter) -> neo_primitives::codec::IoResult<()> {
            writer.write_bytes(&self.bytes)
        }

        fn deserialize(reader: &mut MemoryReader) -> neo_primitives::codec::IoResult<Self> {
            // Consume the remaining buffer as the payload for test round-trips.
            let remaining = reader.read_to_end()?.to_vec();
            Ok(Self { bytes: remaining })
        }

        fn size(&self) -> usize {
            self.bytes.len()
        }
    }

    #[test]
    fn compresses_only_whitelisted_commands() {
        let data = vec![0xAB; COMPRESSION_MIN_SIZE + 32];
        let payload = DummyPayload {
            bytes: data.clone(),
        };
        let block_msg = Message::create(MessageCommand::Block, Some(&payload), true).unwrap();
        assert!(block_msg.is_compressed());
        assert_eq!(block_msg.payload(), data.as_slice());
        assert!(block_msg.payload_compressed().len() < data.len());

        let ping_msg = Message::create(MessageCommand::Ping, Some(&payload), true).unwrap();
        assert!(!ping_msg.is_compressed());
        assert_eq!(ping_msg.payload(), data.as_slice());
        assert_eq!(ping_msg.payload_compressed(), data.as_slice());
    }

    #[test]
    fn create_uses_strict_compression_min_size_threshold() {
        let data = vec![0xAB; COMPRESSION_MIN_SIZE];
        let payload = DummyPayload {
            bytes: data.clone(),
        };

        let message = Message::create(MessageCommand::Block, Some(&payload), true).unwrap();

        assert!(!message.is_compressed());
        assert_eq!(message.payload(), data.as_slice());
        assert_eq!(message.payload_compressed(), data.as_slice());
    }

    #[test]
    fn to_bytes_respects_compression_flag() {
        let data = vec![0xCD; COMPRESSION_MIN_SIZE + 64];
        let payload = DummyPayload {
            bytes: data.clone(),
        };
        let message = Message::create(MessageCommand::Headers, Some(&payload), true).unwrap();
        assert!(message.is_compressed());

        let compressed = message.to_bytes(true).unwrap();
        assert_eq!(compressed[0], MessageFlags::COMPRESSED.to_byte());

        let uncompressed = message.to_bytes(false).unwrap();
        assert_eq!(uncompressed[0], MessageFlags::NONE.to_byte());

        let mut reader = MemoryReader::new(&compressed);
        let decoded = <Message as Serializable>::deserialize(&mut reader).unwrap();
        assert_eq!(decoded.payload(), data.as_slice());
    }

    #[test]
    fn from_payload_with_flags_forces_existing_compression_flag() {
        let data = vec![0xCD; COMPRESSION_MIN_SIZE + 64];

        let message = Message::from_payload_with_flags(
            MessageFlags::COMPRESSED,
            MessageCommand::Block,
            data.clone(),
        );

        assert!(message.is_compressed());
        assert_eq!(message.payload(), data.as_slice());
        assert_ne!(message.payload_compressed(), data.as_slice());

        let bytes = message.to_bytes(true).unwrap();
        let mut reader = MemoryReader::new(&bytes);
        let decoded = <Message as Serializable>::deserialize(&mut reader).unwrap();
        assert_eq!(decoded.command, MessageCommand::Block);
        assert_eq!(decoded.payload(), data.as_slice());
    }

    #[test]
    fn from_payload_with_flags_compresses_small_payload_when_flagged() {
        let data = b"tiny".to_vec();

        let message = Message::from_payload_with_flags(
            MessageFlags::COMPRESSED,
            MessageCommand::Ping,
            data.clone(),
        );

        assert!(message.is_compressed());
        assert_eq!(message.payload(), data.as_slice());
        assert_ne!(message.payload_compressed(), data.as_slice());
    }

    #[test]
    fn from_payload_with_flags_keeps_uncompressed_payload_raw() {
        let data = b"plain".to_vec();

        let message = Message::from_payload_with_flags(
            MessageFlags::NONE,
            MessageCommand::Ping,
            data.clone(),
        );

        assert!(!message.is_compressed());
        assert_eq!(message.payload(), data.as_slice());
        assert_eq!(message.payload_compressed(), data.as_slice());
        assert_eq!(
            message.to_bytes(true).unwrap()[0],
            MessageFlags::NONE.to_byte()
        );
    }

    #[test]
    fn from_payload_with_flags_preserves_unknown_compressed_bits() {
        let data = b"flagged".to_vec();
        let flags = MessageFlags::from_byte(0x81);

        let message = Message::from_payload_with_flags(flags, MessageCommand::Ping, data.clone());

        assert_eq!(message.flags.to_byte(), 0x81);
        assert!(message.is_compressed());

        let bytes = message.to_bytes(true).unwrap();
        assert_eq!(bytes[0], 0x81);

        let mut reader = MemoryReader::new(&bytes);
        let decoded = <Message as Serializable>::deserialize(&mut reader).unwrap();
        assert_eq!(decoded.flags.to_byte(), 0x81);
        assert_eq!(decoded.payload(), data.as_slice());
    }

    #[test]
    fn serialize_into_reuses_buffer() {
        let data = vec![0xAB; 100];
        let payload = DummyPayload { bytes: data };
        let message = Message::create(MessageCommand::Block, Some(&payload), false).unwrap();

        let mut buffer = Vec::with_capacity(1024);
        let len1 = message.serialize_into(&mut buffer, false).unwrap();
        let len2 = message.serialize_into(&mut buffer, false).unwrap();

        assert_eq!(len1, len2);
        assert_eq!(buffer.len(), len1 + len2);

        // Verify both messages can be deserialized correctly using MemoryReader
        let mut reader1 = MemoryReader::new(&buffer[..len1]);
        let msg1 = <Message as Serializable>::deserialize(&mut reader1).unwrap();

        let mut reader2 = MemoryReader::new(&buffer[len1..]);
        let msg2 = <Message as Serializable>::deserialize(&mut reader2).unwrap();

        assert_eq!(msg1.command, MessageCommand::Block);
        assert_eq!(msg2.command, MessageCommand::Block);
    }

    /// C# v3.11.3 `OversizedTransactionPayload_IsRejectedBeforeDeserialization`.
    #[test]
    fn oversized_transaction_payload_is_rejected_before_deserialization() {
        let oversized = vec![0u8; neo_protocol::payloads::transaction::MAX_TRANSACTION_SIZE + 1];
        for compressed in [false, true] {
            let encoded = if compressed {
                neo_primitives::codec::compress_lz4(&oversized).expect("compress")
            } else {
                oversized.clone()
            };
            let mut bytes = Vec::new();
            bytes.push(if compressed {
                MessageFlags::COMPRESSED.to_byte()
            } else {
                MessageFlags::NONE.to_byte()
            });
            bytes.push(MessageCommand::Transaction.to_byte());
            neo_primitives::codec::var_int::write_var_bytes(&encoded, &mut bytes);
            bytes.extend_from_slice(&encoded);

            let mut reader = MemoryReader::new(&bytes);
            let error = <Message as Serializable>::deserialize(&mut reader)
                .expect_err("oversized transaction payload");
            let message = error.to_string();
            assert!(
                if compressed {
                    message.contains("decompress")
                } else {
                    message.contains("payload size exceeds the maximum")
                },
                "{message}"
            );
        }
    }

    /// The tighter limit applies to `Transaction` only: other commands keep the
    /// payload maximum.
    #[test]
    fn block_payload_above_transaction_limit_is_accepted() {
        let oversized = vec![0u8; neo_protocol::payloads::transaction::MAX_TRANSACTION_SIZE + 1];

        let message =
            Message::from_wire_parts(MessageFlags::NONE, MessageCommand::Block, &oversized)
                .expect("block payload within the payload maximum");

        assert_eq!(message.payload().len(), oversized.len());
    }

    #[test]
    fn encode_wire_bytes_matches_from_payload_across_varint_boundaries() {
        let sizes = [0usize, 128, 129, 250, 300, 1000, 70_000, 200_000];
        for size in sizes {
            let zeros = vec![0u8; size];
            let expected =
                Message::create_from_payload_bytes(MessageCommand::Block, zeros.clone(), true)
                    .unwrap()
                    .to_bytes(true)
                    .unwrap();
            let actual = Message::encode_wire_bytes(MessageCommand::Block, &zeros, true).unwrap();
            assert_eq!(actual, expected, "compressible size={size}");

            let mut state = 0x9e37_79b9_7f4a_7c15u64;
            let noise: Vec<u8> = (0..size)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    state as u8
                })
                .collect();
            let expected_noise =
                Message::create_from_payload_bytes(MessageCommand::Block, noise.clone(), true)
                    .unwrap()
                    .to_bytes(true)
                    .unwrap();
            let actual_noise =
                Message::encode_wire_bytes(MessageCommand::Block, &noise, true).unwrap();
            assert_eq!(actual_noise, expected_noise, "incompressible size={size}");
        }
    }

    #[test]
    fn uses_shared_var_int_size_calculation() {
        assert_eq!(neo_primitives::codec::var_int::encoded_len(0), 1);
        assert_eq!(neo_primitives::codec::var_int::encoded_len(0xFC), 1);
        assert_eq!(neo_primitives::codec::var_int::encoded_len(0xFD), 3);
        assert_eq!(neo_primitives::codec::var_int::encoded_len(0xFFFF), 3);
        assert_eq!(neo_primitives::codec::var_int::encoded_len(0x10000), 5);
        assert_eq!(neo_primitives::codec::var_int::encoded_len(0xFFFF_FFFF), 5);
        assert_eq!(
            neo_primitives::codec::var_int::encoded_len(0x1_0000_0000),
            9
        );
    }
}
