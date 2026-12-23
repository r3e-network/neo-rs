// The common unsigned layout is owned by crate::header_wire.
use super::super::{encode_bytes, encode_hash_data};
use super::{Header, Witness};
use crate::header_wire::UnsignedHeader;
use neo_primitives::codec::serializable::helper::serialize_array;
use neo_primitives::codec::{BinaryWriter, IoError, IoResult, MemoryReader, Serializable};

impl Header {
    /// Returns unsigned bytes, or the historical empty fallback on failure.
    pub fn hash_data(&self) -> Vec<u8> {
        encode_hash_data("header", |writer| self.serialize_unsigned(writer))
    }
    /// Returns the unsigned hash preimage with low-level wire errors.
    pub fn try_get_hash_data(&self) -> IoResult<Vec<u8>> {
        encode_bytes(|writer| self.serialize_unsigned(writer))
    }
    pub(super) fn serialize_unsigned(&self, writer: &mut BinaryWriter) -> IoResult<()> {
        self.unsigned().write(writer)
    }
    pub(super) fn unsigned(&self) -> UnsignedHeader {
        UnsignedHeader {
            version: self.version,
            previous_hash: self.prev_hash,
            merkle_root: self.merkle_root,
            timestamp: self.timestamp,
            nonce: self.nonce,
            index: self.index,
            primary_index: self.primary_index,
            next_consensus: self.next_consensus,
        }
    }
}
impl Serializable for Header {
    fn size(&self) -> usize {
        UnsignedHeader::WIRE_SIZE
            + neo_primitives::codec::serializable::helper::get_var_size(1)
            + self.witness.size()
    }
    fn serialize(&self, writer: &mut BinaryWriter) -> IoResult<()> {
        self.serialize_unsigned(writer)?;
        serialize_array(std::slice::from_ref(&self.witness), writer)
    }
    fn deserialize(reader: &mut MemoryReader) -> IoResult<Self> {
        let fields = UnsignedHeader::read(reader)?;
        if fields.version > 1 {
            return Err(IoError::invalid_data(format!(
                "`version`({}) in Header must be 0 or 1",
                fields.version
            )));
        }
        let witness_count = reader.read_var_uint()?;
        if witness_count != 1 {
            return Err(IoError::invalid_data("Invalid witness count for header"));
        }
        let witness = <Witness as Serializable>::deserialize(reader)?;
        let cached_hash = std::sync::OnceLock::new();
        let _ = cached_hash.set(fields.hash());
        Ok(Self {
            version: fields.version,
            prev_hash: fields.previous_hash,
            merkle_root: fields.merkle_root,
            timestamp: fields.timestamp,
            nonce: fields.nonce,
            index: fields.index,
            primary_index: fields.primary_index,
            next_consensus: fields.next_consensus,
            witness,
            _hash: cached_hash,
        })
    }
}
