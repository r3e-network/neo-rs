//! Unsigned Neo N3 block-header fields, in wire order.
//!
//! The list-witness execution header and single-witness payload header remain
//! distinct representations. This is their shared block-hash preimage layout.
use neo_primitives::codec::{BinaryWriter, IoResult, MemoryReader, Serializable};
use neo_primitives::{UInt160, UInt256};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnsignedHeader {
    pub version: u32,
    pub previous_hash: UInt256,
    pub merkle_root: UInt256,
    pub timestamp: u64,
    pub nonce: u64,
    pub index: u32,
    pub primary_index: u8,
    pub next_consensus: UInt160,
}
impl UnsignedHeader {
    pub(crate) const WIRE_SIZE: usize =
        4 + UInt256::LENGTH + UInt256::LENGTH + 8 + 8 + 4 + 1 + UInt160::LENGTH;

    /// Encodes the fixed-width unsigned block header into a stack array without heap allocation.
    #[inline]
    pub(crate) fn to_bytes(&self) -> [u8; Self::WIRE_SIZE] {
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

    /// Computes the single-SHA256 header hash directly from the stack-encoded unsigned layout.
    #[inline]
    pub(crate) fn hash(&self) -> UInt256 {
        UInt256::from(neo_cryptography::Crypto::sha256(&self.to_bytes()))
    }

    pub(crate) fn write(&self, writer: &mut BinaryWriter) -> IoResult<()> {
        writer.write_bytes(&self.to_bytes())
    }
    pub(crate) fn read(reader: &mut MemoryReader) -> IoResult<Self> {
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
