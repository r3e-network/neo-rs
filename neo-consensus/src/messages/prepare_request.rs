//! `PrepareRequest` message - sent by the primary to propose a block.

use crate::{ConsensusMessageType, ConsensusResult};
use neo_primitives::UInt256;
use neo_primitives::codec::{BinaryWriter, MemoryReader, Serializable};
use serde::{Deserialize, Serialize};

/// `PrepareRequest` message sent by the primary (speaker) to propose a new block.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrepareRequestMessage {
    /// Block index being proposed
    pub block_index: u32,
    /// View number
    pub view_number: u8,
    /// Validator index (should be primary)
    pub validator_index: u8,
    /// Block version (must be 0 for Neo N3)
    pub version: u32,
    /// Previous block hash
    pub prev_hash: UInt256,
    /// Proposed block timestamp
    pub timestamp: u64,
    /// Nonce for the block
    pub nonce: u64,
    /// Transaction hashes to include in the block
    pub transaction_hashes: Vec<UInt256>,
}

/// C# enforces distinct transaction hashes in a `PrepareRequest`.
fn ensure_distinct_transaction_hashes(hashes: &[UInt256]) -> ConsensusResult<()> {
    let mut seen = std::collections::HashSet::with_capacity(hashes.len());
    for hash in hashes {
        if !seen.insert(*hash) {
            return Err(crate::ConsensusError::invalid_proposal(
                "PrepareRequest transaction hashes are duplicate",
            ));
        }
    }
    Ok(())
}

impl PrepareRequestMessage {
    /// Creates a new `PrepareRequest` message
    #[must_use]
    pub const fn new(
        block_index: u32,
        view_number: u8,
        validator_index: u8,
        version: u32,
        prev_hash: UInt256,
        timestamp: u64,
        nonce: u64,
        transaction_hashes: Vec<UInt256>,
    ) -> Self {
        Self {
            block_index,
            view_number,
            validator_index,
            version,
            prev_hash,
            timestamp,
            nonce,
            transaction_hashes,
        }
    }

    /// Returns the message type
    #[must_use]
    pub const fn message_type(&self) -> ConsensusMessageType {
        ConsensusMessageType::PrepareRequest
    }

    /// Serializes the message to bytes
    #[must_use]
    pub fn serialize(&self) -> Vec<u8> {
        // Matches C# DBFTPlugin PrepareRequest.Serialize (after the common message header):
        // `Version:u32, PrevHash:UInt256, Timestamp:u64, Nonce:u64, TransactionHashes: UInt256[] (varint count)`.
        let mut writer = BinaryWriter::new();
        writer
            .write_u32(self.version)
            .expect("infallible: in-memory write");
        writer
            .write_serializable(&self.prev_hash)
            .expect("infallible: in-memory write");
        writer
            .write_u64(self.timestamp)
            .expect("infallible: in-memory write");
        writer
            .write_u64(self.nonce)
            .expect("infallible: in-memory write");
        writer
            .write_serializable_vec(&self.transaction_hashes)
            .expect("infallible: in-memory write");
        writer.into_bytes()
    }

    /// Deserializes the message body while enforcing `max_tx_count` BEFORE reading
    /// or hashing up to 65,535 transaction hashes.
    ///
    /// Returns `Ok(Ok(msg))` on success, `Ok(Err(()))` when the encoded tx count
    /// exceeds `max_tx_count`, and `Err(...)` when malformed.
    pub fn deserialize_body_bounded(
        data: &[u8],
        block_index: u32,
        view_number: u8,
        validator_index: u8,
        max_tx_count: usize,
    ) -> ConsensusResult<std::result::Result<Self, ()>> {
        let mut reader = MemoryReader::new(data);
        let msg = Self::read_body_with_limit(
            &mut reader,
            block_index,
            view_number,
            validator_index,
            max_tx_count,
        )?;
        match msg {
            // C# `ConsensusMessage.DeserializeFrom` ignores bytes after the body.
            Ok(parsed) => Ok(Ok(parsed)),
            Err(()) => Ok(Err(())),
        }
    }

    /// Deserializes the message body (excluding the common header) from bytes.
    pub fn deserialize_body(
        data: &[u8],
        block_index: u32,
        view_number: u8,
        validator_index: u8,
    ) -> ConsensusResult<Self> {
        let mut reader = MemoryReader::new(data);
        // C# `ConsensusMessage.DeserializeFrom` ignores bytes after the body.
        Self::read_body(&mut reader, block_index, view_number, validator_index)
    }

    /// Reads the message body (everything after the common header) from `reader`.
    fn read_body(
        reader: &mut MemoryReader,
        block_index: u32,
        view_number: u8,
        validator_index: u8,
    ) -> ConsensusResult<Self> {
        match Self::read_body_with_limit(
            reader,
            block_index,
            view_number,
            validator_index,
            u16::MAX as usize,
        )? {
            Ok(msg) => Ok(msg),
            Err(()) => Err(crate::ConsensusError::invalid_proposal(
                "PrepareRequest tx hashes",
            )),
        }
    }

    fn read_body_with_limit(
        reader: &mut MemoryReader,
        block_index: u32,
        view_number: u8,
        validator_index: u8,
        max_tx_count: usize,
    ) -> ConsensusResult<std::result::Result<Self, ()>> {
        let version = reader
            .read_u32()
            .map_err(|_| crate::ConsensusError::invalid_proposal("PrepareRequest version"))?;

        let prev_hash = <UInt256 as Serializable>::deserialize(reader)
            .map_err(|_| crate::ConsensusError::invalid_proposal("PrepareRequest prev_hash"))?;
        let timestamp = reader
            .read_u64()
            .map_err(|_| crate::ConsensusError::invalid_proposal("PrepareRequest timestamp"))?;
        let nonce = reader
            .read_u64()
            .map_err(|_| crate::ConsensusError::invalid_proposal("PrepareRequest nonce"))?;

        let tx_count = reader
            .read_var_int(u16::MAX as u64)
            .map_err(|_| crate::ConsensusError::invalid_proposal("PrepareRequest tx hashes"))?
            as usize;
        if tx_count > max_tx_count {
            return Ok(Err(()));
        }
        let mut transaction_hashes = Vec::with_capacity(tx_count.min(1024));
        for _ in 0..tx_count {
            transaction_hashes.push(<UInt256 as Serializable>::deserialize(reader).map_err(
                |_| crate::ConsensusError::invalid_proposal("PrepareRequest tx hashes"),
            )?);
        }

        // C# checks for duplicates.
        ensure_distinct_transaction_hashes(&transaction_hashes)?;

        Ok(Ok(Self {
            block_index,
            view_number,
            validator_index,
            version,
            prev_hash,
            timestamp,
            nonce,
            transaction_hashes,
        }))
    }

    /// Deserializes a full `PrepareRequest` message from a `MemoryReader`, including the common header.
    ///
    /// This is used by `RecoveryMessage` which embeds an entire `PrepareRequest` message.
    pub fn deserialize_from_reader(reader: &mut MemoryReader) -> ConsensusResult<Self> {
        let ty = reader
            .read_u8()
            .map_err(|_| crate::ConsensusError::invalid_proposal("PrepareRequest type"))?;
        if ty != ConsensusMessageType::PrepareRequest.to_byte() {
            return Err(crate::ConsensusError::invalid_proposal(
                "Invalid embedded PrepareRequest type",
            ));
        }

        let block_index = reader
            .read_u32()
            .map_err(|_| crate::ConsensusError::invalid_proposal("PrepareRequest block_index"))?;
        let validator_index = reader.read_u8().map_err(|_| {
            crate::ConsensusError::invalid_proposal("PrepareRequest validator_index")
        })?;
        let view_number = reader
            .read_u8()
            .map_err(|_| crate::ConsensusError::invalid_proposal("PrepareRequest view_number"))?;

        // Remaining fields are the message body.
        Self::read_body(reader, block_index, view_number, validator_index)
    }

    /// Validates the message
    pub fn validate(&self, expected_primary: u8) -> ConsensusResult<()> {
        if self.validator_index != expected_primary {
            return Err(crate::ConsensusError::InvalidPrimary {
                expected: expected_primary,
                got: self.validator_index,
            });
        }

        // C# enforces distinct transaction hashes.
        ensure_distinct_transaction_hashes(&self.transaction_hashes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_prepare_request_new() {
        let msg = PrepareRequestMessage::new(
            100,
            0,
            0,
            0,
            UInt256::zero(),
            1234567890,
            42,
            vec![UInt256::zero()],
        );

        assert_eq!(msg.block_index, 100);
        assert_eq!(msg.view_number, 0);
        assert_eq!(msg.validator_index, 0);
        assert_eq!(msg.version, 0);
        assert_eq!(msg.prev_hash, UInt256::zero());
        assert_eq!(msg.timestamp, 1234567890);
        assert_eq!(msg.nonce, 42);
        assert_eq!(msg.transaction_hashes.len(), 1);
    }

    #[test]
    fn test_prepare_request_serialize() {
        let msg = PrepareRequestMessage::new(100, 0, 0, 0, UInt256::zero(), 1000, 1, vec![]);
        let data = msg.serialize();

        // version (4) + prev_hash (32) + timestamp (8) + nonce (8) + tx count (1)
        assert_eq!(data.len(), 53);
    }

    #[test]
    fn test_prepare_request_wire_format_bytes() {
        let prev_hash = UInt256::from([0xAAu8; 32]);
        let tx1 = UInt256::from([0x01u8; 32]);
        let tx2 = UInt256::from([0x02u8; 32]);
        let timestamp = 0x0A0B_0C0D_0102_0304u64;
        let nonce = 0x1122_3344_5566_7788u64;

        let msg =
            PrepareRequestMessage::new(100, 0, 0, 0, prev_hash, timestamp, nonce, vec![tx1, tx2]);
        let data = msg.serialize();

        let mut expected = Vec::new();
        expected.extend_from_slice(&0u32.to_le_bytes());
        expected.extend_from_slice(&prev_hash.to_array());
        expected.extend_from_slice(&timestamp.to_le_bytes());
        expected.extend_from_slice(&nonce.to_le_bytes());
        expected.push(0x02); // varint count
        expected.extend_from_slice(&tx1.to_array());
        expected.extend_from_slice(&tx2.to_array());

        assert_eq!(data, expected);
    }

    #[test]
    fn test_prepare_request_validate() {
        let msg = PrepareRequestMessage::new(100, 0, 0, 0, UInt256::zero(), 1000, 1, vec![]);

        assert!(msg.validate(0).is_ok());
        assert!(msg.validate(1).is_err());
    }

    #[test]
    fn test_prepare_request_deserialize_ignores_trailing_bytes_like_csharp() {
        let msg = PrepareRequestMessage::new(100, 0, 0, 0, UInt256::zero(), 1000, 1, vec![]);
        let mut data = msg.serialize();
        data.push(0x00);
        let parsed =
            PrepareRequestMessage::deserialize_body(&data, 100, 0, 0).expect("trailing ignored");
        assert_eq!(parsed.serialize(), msg.serialize());
    }
}
