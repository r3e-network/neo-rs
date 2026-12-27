//! Unsigned Neo N3 block-header fields, in wire order.
//!
//! The list-witness execution header and single-witness payload header remain
//! distinct representations. This is their shared block-hash preimage layout.
use neo_primitives::codec::{BinaryWriter, IoResult, MemoryReader, Serializable};
use neo_primitives::{UInt160, UInt256};

/// Fixed-width unsigned Neo N3 block-header fields (`109` bytes) in wire order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsignedHeader {
    /// N3 block format version. The transition from `0` to `1` is one-way.
    pub version: u32,
    /// Hash of the immediately preceding block (`UInt256::zero()` for genesis).
    pub previous_hash: UInt256,
    /// Merkle root of the block's transaction hashes (`UInt256::zero()` for empty blocks).
    pub merkle_root: UInt256,
    /// Block timestamp in milliseconds since Unix epoch.
    pub timestamp: u64,
    /// Consensus random nonce.
    pub nonce: u64,
    /// Block height.
    pub index: u32,
    /// Index of the primary consensus node in the active validator list.
    pub primary_index: u8,
    /// Multi-signature script hash for the next block's consensus validators.
    pub next_consensus: UInt160,
}
impl UnsignedHeader {
    /// Fixed serialized wire width in bytes (`109`).
    pub const WIRE_SIZE: usize =
        4 + UInt256::LENGTH + UInt256::LENGTH + 8 + 8 + 4 + 1 + UInt160::LENGTH;

    /// Encodes the fixed-width unsigned block header into a stack array without heap allocation.
    #[inline]
    pub fn to_bytes(&self) -> [u8; Self::WIRE_SIZE] {
        let mut buf = [0u8; Self::WIRE_SIZE];
        buf[0..4].copy_from_slice(&self.version.to_le_bytes());
        buf[4..36].copy_from_slice(&self.previous_hash.to_array());
        buf[36..68].copy_from_slice(&self.merkle_root.to_array());
        buf[68..76].copy_from_slice(&self.timestamp.to_le_bytes());
        buf[76..84].copy_from_slice(&self.nonce.to_le_bytes());
        buf[84..88].copy_from_slice(&self.index.to_le_bytes());
        buf[88] = self.primary_index;
        buf[89..109].copy_from_slice(&self.next_consensus.to_array());
        buf
    }

    /// Decodes a fixed-width 109-byte unsigned block header from wire bytes.
    #[inline]
    pub fn from_bytes(bytes: &[u8; Self::WIRE_SIZE]) -> Self {
        let version = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let mut prev = [0u8; UInt256::LENGTH];
        prev.copy_from_slice(&bytes[4..36]);
        let mut merkle = [0u8; UInt256::LENGTH];
        merkle.copy_from_slice(&bytes[36..68]);
        let timestamp = u64::from_le_bytes([
            bytes[68], bytes[69], bytes[70], bytes[71], bytes[72], bytes[73], bytes[74], bytes[75],
        ]);
        let nonce = u64::from_le_bytes([
            bytes[76], bytes[77], bytes[78], bytes[79], bytes[80], bytes[81], bytes[82], bytes[83],
        ]);
        let index = u32::from_le_bytes([bytes[84], bytes[85], bytes[86], bytes[87]]);
        let primary_index = bytes[88];
        let mut next = [0u8; UInt160::LENGTH];
        next.copy_from_slice(&bytes[89..109]);
        Self {
            version,
            previous_hash: UInt256::from(prev),
            merkle_root: UInt256::from(merkle),
            timestamp,
            nonce,
            index,
            primary_index,
            next_consensus: UInt160::from(next),
        }
    }

    /// Computes the single-SHA256 header hash directly from the stack-encoded unsigned layout.
    #[inline]
    pub fn hash(&self) -> UInt256 {
        UInt256::from(neo_cryptography::Crypto::sha256(&self.to_bytes()))
    }

    /// Writes the fixed-width unsigned header to `writer`.
    pub fn write(&self, writer: &mut BinaryWriter) -> IoResult<()> {
        writer.write_bytes(&self.to_bytes())
    }

    /// Reads a fixed-width unsigned header from `reader`.
    pub fn read(reader: &mut MemoryReader) -> IoResult<Self> {
        Ok(Self {
            version: reader.read_u32()?,
            previous_hash: <UInt256 as Serializable>::deserialize(reader)?,
            merkle_root: <UInt256 as Serializable>::deserialize(reader)?,
            timestamp: reader.read_u64()?,
            nonce: reader.read_u64()?,
            index: reader.read_u32()?,
            primary_index: reader.read_u8()?,
            next_consensus: <UInt160 as Serializable>::deserialize(reader)?,
        })
    }
}
