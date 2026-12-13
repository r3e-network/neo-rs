//! Neo `Message` implementation (mirrors the C# class) with optimized serialization.
//!
//! Optimizations:
//! - Pre-allocated buffer capacity estimation to reduce reallocations
//! - Efficient serialization path with minimal intermediate allocations
//! - Reusable buffer support for high-throughput scenarios

use crate::{MessageCommand, MessageFlags};
use neo_codec::{BinaryWriter, IoError, IoResult, MemoryReader, Serializable};
use neo_primitives::NetworkError;
use serde::{Deserialize, Serialize};

pub(super) use crate::message::PAYLOAD_MAX_SIZE;

/// Minimum size in bytes for data to be considered for compression.
const COMPRESSION_MIN_SIZE: usize = neo_codec::COMPRESSION_MIN_SIZE;
/// Threshold in bytes below which compression is skipped.
const COMPRESSION_THRESHOLD: usize = neo_codec::COMPRESSION_THRESHOLD;

/// Default buffer capacity for small messages (avoids reallocation for common cases).
const DEFAULT_MESSAGE_CAPACITY: usize = 256;

/// Neo network message (parity with `Neo.Network.P2P.Message`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    /// Message flags (e.g. compression bit).
    pub flags: MessageFlags,
    /// Message command discriminator.
    pub command: MessageCommand,
    /// Uncompressed payload bytes (matches `_payloadRaw` in C#).
    pub payload_raw: Vec<u8>,
    /// Wire-format payload bytes (matches `_payloadCompressed` in C#).
    pub payload_compressed: Vec<u8>,
}

type Result<T> = std::result::Result<T, NetworkError>;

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
                NetworkError::InvalidMessage(format!("Failed to serialize payload: {e}"))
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
            return Err(NetworkError::InvalidMessage(format!(
                "Payload exceeds maximum size ({} > {PAYLOAD_MAX_SIZE})",
                payload_bytes.len()
            )));
        }

        let mut message = Self {
            flags: MessageFlags::NONE,
            command,
            payload_raw: payload_bytes.clone(),
            payload_compressed: payload_bytes,
        };

        // C# uses strict > comparison for compression threshold
        // Match this exactly to ensure cross-implementation compatibility
        if enable_compression
            && command.allows_compression()
            && message.payload_compressed.len() > COMPRESSION_MIN_SIZE
            && let Ok(compressed) = neo_codec::compress_lz4(&message.payload_compressed)
            && compressed.len() + COMPRESSION_THRESHOLD < message.payload_compressed.len()
        {
            message.payload_compressed = compressed;
            message.flags = MessageFlags::COMPRESSED;
        }

        Ok(message)
    }

    /// Encodes `payload_bytes` directly into a wire frame without cloning `payload_bytes`
    /// into both `payload_raw` and `payload_compressed`.
    pub(crate) fn encode_wire_bytes(
        command: MessageCommand,
        payload_bytes: &[u8],
        enable_compression: bool,
    ) -> Result<Vec<u8>> {
        if payload_bytes.len() > PAYLOAD_MAX_SIZE {
            return Err(NetworkError::InvalidMessage(format!(
                "Payload exceeds maximum size ({} > {PAYLOAD_MAX_SIZE})",
                payload_bytes.len()
            )));
        }

        let mut flags = MessageFlags::NONE;
        let mut compressed_buf: Option<Vec<u8>> = None;
        if enable_compression
            && command.allows_compression()
            && payload_bytes.len() > COMPRESSION_MIN_SIZE
            && let Ok(compressed) = neo_codec::compress_lz4(payload_bytes)
            && compressed.len() + COMPRESSION_THRESHOLD < payload_bytes.len()
        {
            flags = MessageFlags::COMPRESSED;
            compressed_buf = Some(compressed);
        }

        let wire_payload = compressed_buf.as_deref().unwrap_or(payload_bytes);
        let mut out = Vec::with_capacity(Self::wire_len(wire_payload.len()));
        out.push(flags.to_byte());
        out.push(command.to_byte());
        neo_codec::var_int::write_var_bytes(wire_payload, &mut out);
        Ok(out)
    }

    /// Reconstructs a message using on-wire payload bytes.
    pub fn from_wire_parts(
        flags: MessageFlags,
        command: MessageCommand,
        wire_payload: &[u8],
    ) -> Result<Self> {
        let mut message = Self {
            flags,
            command,
            payload_raw: Vec::new(),
            payload_compressed: wire_payload.to_vec(),
        };
        message.decompress_payload()?;
        Ok(message)
    }

    /// Reconstructs a message from uncompressed payload bytes while preserving
    /// an explicit flag state supplied by a higher protocol layer.
    pub fn from_payload_with_flags(
        flags: MessageFlags,
        command: MessageCommand,
        payload_bytes: Vec<u8>,
    ) -> Self {
        let mut message = Self {
            flags,
            command,
            payload_raw: payload_bytes,
            payload_compressed: Vec::new(),
        };

        if message.is_compressed() {
            match neo_codec::compress_lz4(&message.payload_raw) {
                Ok(compressed) => message.payload_compressed = compressed,
                Err(err) => {
                    tracing::warn!(
                        target: "neo::p2p",
                        error = %err,
                        command = ?message.command,
                        "failed to recompress payload for message handlers"
                    );
                    message.flags = MessageFlags::NONE;
                    message.payload_compressed.clone_from(&message.payload_raw);
                }
            }
        } else {
            message.payload_compressed.clone_from(&message.payload_raw);
        }

        message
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
        &self.payload_compressed
    }

    /// Selects the wire payload: compressed bytes unless the caller forbids
    /// compression, in which case the raw payload is written with no flag.
    fn wire_parts(&self, enable_compression: bool) -> (MessageFlags, &[u8]) {
        if enable_compression || !self.is_compressed() {
            (self.flags, self.payload_compressed())
        } else {
            (MessageFlags::NONE, self.payload())
        }
    }

    /// Total wire size of a message carrying a `payload_len`-byte payload.
    fn wire_len(payload_len: usize) -> usize {
        1 + 1 + neo_codec::var_int::encoded_len(payload_len as u64) + payload_len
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
        neo_codec::var_int::write_var_bytes(payload, buffer);

        Ok(buffer.len() - start_len)
    }

    /// Decompress payload when needed (matches `DecompressPayload`).
    fn decompress_payload(&mut self) -> Result<()> {
        if self.payload_compressed.is_empty() {
            self.payload_raw.clear();
            return Ok(());
        }

        // C# checks the limit before inflating or deserializing: bound both
        // Transaction and small control/handshake commands so compressed frames
        // cannot trigger oversized allocations.
        let max_length =
            super::super::framed_codec::command_max_uncompressed_payload_size(self.command, true);

        if self.is_compressed() {
            let decompressed = neo_codec::decompress_lz4(&self.payload_compressed, max_length)
                .map_err(|err| {
                    NetworkError::InvalidMessage(format!("Failed to decompress payload: {err}"))
                })?;
            self.payload_raw = decompressed;
        } else {
            if self.payload_compressed.len() > max_length {
                return Err(NetworkError::InvalidMessage(format!(
                    "The {:?} payload size exceeds the maximum of {max_length} bytes.",
                    self.command
                )));
            }
            self.payload_raw.clone_from(&self.payload_compressed);
        }

        Ok(())
    }

    /// Get payload size (matches C# `Size` property).
    pub fn size(&self) -> usize {
        Self::wire_len(self.payload_compressed.len())
    }

    /// Attempts to deserialize the payload into a strongly typed representation.
    pub fn to_protocol_message(&self) -> Result<super::super::ProtocolMessage> {
        super::super::ProtocolMessage::from_bytes(self.command, &self.payload_raw)
            .map_err(|e| NetworkError::InvalidMessage(e.to_string()))
    }
}

impl Serializable for Message {
    fn deserialize(reader: &mut MemoryReader) -> neo_codec::IoResult<Self> {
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
        let payload_compressed = reader.read_bytes(payload_len)?;

        let mut message = Self {
            flags,
            command,
            payload_raw: Vec::new(),
            payload_compressed,
        };

        message
            .decompress_payload()
            .map_err(|err| IoError::invalid_data(err.to_string()))?;

        Ok(message)
    }

    fn serialize(&self, writer: &mut BinaryWriter) -> neo_codec::IoResult<()> {
        writer.write_u8(self.flags.to_byte())?;
        writer.write_u8(self.command.to_byte())?;
        writer.write_var_bytes(self.payload_compressed())?;
        Ok(())
    }

    fn size(&self) -> usize {
        self.size()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_codec::{BinaryWriter, MemoryReader, Serializable};

    #[derive(Default)]
    struct DummyPayload {
        bytes: Vec<u8>,
    }

    impl Serializable for DummyPayload {
        fn serialize(&self, writer: &mut BinaryWriter) -> neo_codec::IoResult<()> {
            writer.write_bytes(&self.bytes)
        }

        fn deserialize(reader: &mut MemoryReader) -> neo_codec::IoResult<Self> {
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
                neo_codec::compress_lz4(&oversized).expect("compress")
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
            neo_codec::var_int::write_var_bytes(&encoded, &mut bytes);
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
    fn uses_shared_var_int_size_calculation() {
        assert_eq!(neo_codec::var_int::encoded_len(0), 1);
        assert_eq!(neo_codec::var_int::encoded_len(0xFC), 1);
        assert_eq!(neo_codec::var_int::encoded_len(0xFD), 3);
        assert_eq!(neo_codec::var_int::encoded_len(0xFFFF), 3);
        assert_eq!(neo_codec::var_int::encoded_len(0x10000), 5);
        assert_eq!(neo_codec::var_int::encoded_len(0xFFFF_FFFF), 5);
        assert_eq!(neo_codec::var_int::encoded_len(0x1_0000_0000), 9);
    }
}
