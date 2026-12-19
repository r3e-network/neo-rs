//! `ChangeView` message - request to change the current view.

use crate::{ChangeViewReason, ConsensusMessageType, ConsensusResult};
use neo_primitives::UInt256;
use neo_primitives::codec::{BinaryWriter, MemoryReader};
use serde::{Deserialize, Serialize};

/// `ChangeView` message sent when a validator wants to change the view.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangeViewMessage {
    /// Block index
    pub block_index: u32,
    /// Current view number
    pub view_number: u8,
    /// Validator index
    pub validator_index: u8,
    /// Timestamp of the request
    pub timestamp: u64,
    /// Reason for the view change
    pub reason: ChangeViewReason,
    /// Transactions this validator rejected while forming the new view.
    ///
    /// Neo v3.10.1 serializes this array only for `TxInvalid` and
    /// `TxRejectedByPolicy` (see DBFTPlugin `ChangeView.cs`). Omitting it made
    /// those messages undecodable by the reference node.
    #[serde(default)]
    pub rejected_hashes: Vec<UInt256>,
    /// Raw reason byte when it is not a defined `ChangeViewReason`.
    ///
    /// C# casts the wire byte to the enum without validation and re-serializes
    /// it verbatim; such a reason carries no `RejectedHashes`. `reason` is then
    /// `Timeout` for processing purposes.
    #[serde(default)]
    pub raw_reason: Option<u8>,
}

impl ChangeViewMessage {
    /// Creates a new `ChangeView` message
    #[must_use]
    pub const fn new(
        block_index: u32,
        view_number: u8,
        validator_index: u8,
        timestamp: u64,
        reason: ChangeViewReason,
    ) -> Self {
        Self {
            block_index,
            view_number,
            validator_index,
            timestamp,
            reason,
            rejected_hashes: Vec::new(),
            raw_reason: None,
        }
    }

    /// Creates a `ChangeView` carrying the transactions this validator rejected.
    #[must_use]
    pub fn with_rejected_hashes(mut self, hashes: Vec<UInt256>) -> Self {
        self.rejected_hashes = hashes;
        self
    }

    /// `NewViewNumber` is always `ViewNumber + 1` (matches C# `DBFTPlugin`).
    pub fn new_view_number(&self) -> ConsensusResult<u8> {
        crate::context::next_view_number(self.view_number)
    }

    /// Returns the message type
    #[must_use]
    pub const fn message_type(&self) -> ConsensusMessageType {
        ConsensusMessageType::ChangeView
    }

    /// Serializes the message to bytes.
    ///
    /// Neo N3 v3.10.1 format: `timestamp (8) + reason (1)`, followed by a
    /// varint-prefixed `UInt256[]` for `TxInvalid` and `TxRejectedByPolicy`.
    #[must_use]
    pub fn serialize(&self) -> Vec<u8> {
        let mut writer = BinaryWriter::new();
        writer
            .write_u64(self.timestamp)
            .expect("infallible: in-memory write");
        writer
            .write_u8(self.raw_reason.unwrap_or_else(|| self.reason.to_byte()))
            .expect("infallible: in-memory write");
        if self.raw_reason.is_none()
            && matches!(
                self.reason,
                ChangeViewReason::TxInvalid | ChangeViewReason::TxRejectedByPolicy
            )
        {
            writer
                .write_serializable_vec(&self.rejected_hashes)
                .expect("infallible: in-memory write");
        }
        writer.into_bytes()
    }

    /// Deserializes a `ChangeView` message from bytes.
    pub fn deserialize(
        data: &[u8],
        block_index: u32,
        view_number: u8,
        validator_index: u8,
    ) -> ConsensusResult<Self> {
        if data.len() < 9 {
            return Err(crate::ConsensusError::invalid_proposal(
                "ChangeView message too short",
            ));
        }

        let timestamp = u64::from_le_bytes(data[0..8].try_into().unwrap_or([0u8; 8]));
        // C# `(ChangeViewReason)reader.ReadByte()` accepts any byte; bytes after the
        // body are ignored (`ConsensusMessage.DeserializeFrom` does not require the
        // buffer to be fully consumed).
        let (reason, raw_reason) = match ChangeViewReason::from_byte(data[8]) {
            Some(reason) => (reason, None),
            None => (ChangeViewReason::Timeout, Some(data[8])),
        };

        let rejected_hashes = if raw_reason.is_none()
            && matches!(
                reason,
                ChangeViewReason::TxInvalid | ChangeViewReason::TxRejectedByPolicy
            ) {
            use neo_primitives::codec::serializable::helper::deserialize_array;
            let mut reader = MemoryReader::new(&data[9..]);
            deserialize_array::<UInt256>(&mut reader, u16::MAX as usize).map_err(|_| {
                crate::ConsensusError::invalid_proposal("ChangeView rejected hashes")
            })?
        } else {
            Vec::new()
        };

        Ok(Self {
            block_index,
            view_number,
            validator_index,
            timestamp,
            reason,
            rejected_hashes,
            raw_reason,
        })
    }

    /// Validates the message
    pub fn validate(&self) -> ConsensusResult<()> {
        // Ensure NewViewNumber is representable and strictly larger than ViewNumber.
        let new_view = self.new_view_number()?;
        if new_view <= self.view_number {
            return Err(crate::ConsensusError::invalid_proposal(
                "Invalid ChangeView new view number",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_change_view_new() {
        let msg = ChangeViewMessage::new(100, 0, 1, 1000, ChangeViewReason::Timeout);

        assert_eq!(msg.block_index, 100);
        assert_eq!(msg.view_number, 0);
        assert_eq!(msg.validator_index, 1);
        assert_eq!(msg.new_view_number().unwrap(), 1);
        assert_eq!(msg.reason, ChangeViewReason::Timeout);
    }

    #[test]
    fn test_change_view_serialize() {
        let msg = ChangeViewMessage::new(100, 0, 1, 1000, ChangeViewReason::Timeout);
        let data = msg.serialize();

        // 8 bytes timestamp + 1 byte reason
        assert_eq!(data.len(), 9);
    }

    #[test]
    fn test_change_view_tx_invalid_carries_rejected_hashes() {
        let rejected = UInt256::from([0x11u8; 32]);
        let msg = ChangeViewMessage::new(100, 0, 1, 1000, ChangeViewReason::TxInvalid)
            .with_rejected_hashes(vec![rejected]);

        let data = msg.serialize();
        assert_eq!(data.len(), 9 + 1 + 32);

        let parsed = ChangeViewMessage::deserialize(&data, 100, 0, 1).expect("parse");
        assert_eq!(parsed.reason, ChangeViewReason::TxInvalid);
        assert_eq!(parsed.rejected_hashes, vec![rejected]);
    }

    #[test]
    fn test_change_view_wire_format_bytes() {
        let timestamp = 0x0102_0304_0506_0708u64;
        let msg = ChangeViewMessage::new(100, 7, 1, timestamp, ChangeViewReason::TxNotFound);
        let data = msg.serialize();

        let mut expected = Vec::new();
        expected.extend_from_slice(&timestamp.to_le_bytes());
        expected.push(ChangeViewReason::TxNotFound.to_byte());
        assert_eq!(data, expected);
    }

    #[test]
    fn test_change_view_validate() {
        let valid = ChangeViewMessage::new(100, 0, 1, 1000, ChangeViewReason::Timeout);
        assert!(valid.validate().is_ok());

        // Overflow case cannot be constructed as valid.
        let overflow = ChangeViewMessage::new(100, u8::MAX, 1, 1000, ChangeViewReason::Timeout);
        assert!(overflow.validate().is_err());
    }

    #[test]
    fn test_change_view_serialize_deserialize_roundtrip() {
        let msg = ChangeViewMessage::new(100, 0, 1, 12345678, ChangeViewReason::TxNotFound);
        let data = msg.serialize();

        let parsed = ChangeViewMessage::deserialize(&data, 100, 0, 1).unwrap();

        assert_eq!(parsed.block_index, 100);
        assert_eq!(parsed.view_number, 0);
        assert_eq!(parsed.validator_index, 1);
        assert_eq!(parsed.new_view_number().unwrap(), 1);
        assert_eq!(parsed.timestamp, 12345678);
        assert_eq!(parsed.reason, ChangeViewReason::TxNotFound);
    }

    #[test]
    fn test_change_view_deserialize_too_short() {
        let data = vec![0u8; 5]; // Too short
        let result = ChangeViewMessage::deserialize(&data, 100, 0, 1);
        assert!(result.is_err());
    }

    #[test]
    fn test_change_view_deserialize_ignores_trailing_bytes_like_csharp() {
        let msg = ChangeViewMessage::new(100, 0, 1, 12345678, ChangeViewReason::Timeout);
        let mut data = msg.serialize();
        data.push(0x00);
        let parsed = ChangeViewMessage::deserialize(&data, 100, 0, 1).expect("trailing ignored");
        assert_eq!(parsed.serialize(), msg.serialize());

        let with_tx = ChangeViewMessage::new(100, 0, 1, 12345678, ChangeViewReason::TxInvalid)
            .with_rejected_hashes(vec![UInt256::from([1u8; 32])]);
        let mut tx_data = with_tx.serialize();
        tx_data.push(0x00);
        let parsed = ChangeViewMessage::deserialize(&tx_data, 100, 0, 1).expect("trailing ignored");
        assert_eq!(parsed.serialize(), with_tx.serialize());
    }

    #[test]
    fn test_change_view_unknown_reason_roundtrips_like_csharp() {
        let mut data = 7u64.to_le_bytes().to_vec();
        data.push(0x77);
        data.extend_from_slice(&[0xAA, 0xBB]);
        let parsed =
            ChangeViewMessage::deserialize(&data, 1, 0, 0).expect("unknown reason accepted");
        assert_eq!(parsed.raw_reason, Some(0x77));
        assert!(parsed.rejected_hashes.is_empty());
        assert_eq!(parsed.serialize(), data[..9].to_vec());
    }
}
