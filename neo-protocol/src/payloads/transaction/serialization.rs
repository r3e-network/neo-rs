// Transaction wire encoding and structural decoding.
use super::{
    HEADER_SIZE, MAX_TRANSACTION_ATTRIBUTES, MAX_TRANSACTION_SIZE, Signer, Transaction,
    TransactionAttribute,
};
use neo_codec::serializable::helper::{
    deserialize_array_with, deserialize_exact_array, get_var_size_bytes,
    get_var_size_serializable_slice, serialize_array,
};
use neo_codec::{BinaryWriter, IoError, IoResult, MemoryReader, Serializable};
use parking_lot::Mutex;
use std::collections::HashSet;

impl Transaction {
    /// Serializes everything except witnesses, in Neo N3 wire order.
    pub fn serialize_unsigned(&self, writer: &mut BinaryWriter) -> IoResult<()> {
        writer.write_u8(self.version)?;
        writer.write_u32(self.nonce)?;
        writer.write_i64(self.system_fee)?;
        writer.write_i64(self.network_fee)?;
        writer.write_u32(self.valid_until_block)?;
        serialize_array(&self.signers, writer)?;
        serialize_array(&self.attributes, writer)?;
        if self.script.len() > u16::MAX as usize {
            return Err(IoError::invalid_data(
                "Transaction script exceeds maximum length",
            ));
        }
        writer.write_var_bytes(&self.script)?;
        Ok(())
    }
    /// Deserializes unsigned data with the existing structural bounds.
    pub fn deserialize_unsigned(reader: &mut MemoryReader) -> IoResult<Self> {
        let version = reader.read_u8()?;
        if version > 0 {
            return Err(IoError::invalid_data("Invalid transaction version"));
        }
        let nonce = reader.read_u32()?;
        let system_fee = reader.read_i64()?;
        if system_fee < 0 {
            return Err(IoError::invalid_data("Invalid system fee"));
        }
        let network_fee = reader.read_i64()?;
        if network_fee < 0 {
            return Err(IoError::invalid_data("Invalid network fee"));
        }
        if system_fee.checked_add(network_fee).is_none() {
            return Err(IoError::invalid_data("Combined fee overflow"));
        }
        let valid_until_block = reader.read_u32()?;
        let signers = Self::deserialize_signers(reader, MAX_TRANSACTION_ATTRIBUTES)?;
        let attributes =
            Self::deserialize_attributes(reader, MAX_TRANSACTION_ATTRIBUTES - signers.len())?;
        let script = reader.read_var_bytes(u16::MAX as usize)?;
        if script.is_empty() {
            return Err(IoError::invalid_data("Script length cannot be zero"));
        }
        Ok(Self {
            version,
            nonce,
            system_fee,
            network_fee,
            valid_until_block,
            signers,
            attributes,
            script,
            witnesses: Vec::new(),
            _hash: Mutex::new(None),
            _size: Mutex::new(None),
            _wire_size: Mutex::new(None),
        })
    }

    /// Deserializes a transaction encoded solely with [`Self::serialize_unsigned`]
    /// (without trailing witness arrays), rejecting trailing bytes or oversized payloads.
    pub fn from_unsigned_bytes(bytes: &[u8]) -> IoResult<Self> {
        if bytes.len() > MAX_TRANSACTION_SIZE {
            return Err(IoError::invalid_data(format!(
                "Transaction size exceeds the maximum of {MAX_TRANSACTION_SIZE} bytes."
            )));
        }
        let mut reader = MemoryReader::new(bytes);
        let tx = Self::deserialize_unsigned(&mut reader)?;
        if reader.position() != bytes.len() {
            return Err(IoError::invalid_data(
                "trailing bytes after unsigned transaction",
            ));
        }
        Ok(tx)
    }
    fn deserialize_signers(reader: &mut MemoryReader, max_count: usize) -> IoResult<Vec<Signer>> {
        let mut hashset = HashSet::new();
        let signers = deserialize_array_with(reader, max_count, |reader| {
            let signer = <Signer as Serializable>::deserialize(reader)?;
            if !hashset.insert(signer.account) {
                return Err(IoError::invalid_data("Duplicate signer"));
            }
            Ok(signer)
        })?;
        if signers.is_empty() {
            return Err(IoError::invalid_data("Signer count cannot be zero"));
        }
        Ok(signers)
    }
    fn deserialize_attributes(
        reader: &mut MemoryReader,
        max_count: usize,
    ) -> IoResult<Vec<TransactionAttribute>> {
        let mut hashset = HashSet::new();
        deserialize_array_with(reader, max_count, |reader| {
            let attribute = <TransactionAttribute as Serializable>::deserialize(reader)?;
            if !attribute.allow_multiple() && !hashset.insert(attribute.type_id()) {
                return Err(IoError::invalid_data("Duplicate attribute"));
            }
            Ok(attribute)
        })
    }
}
impl Serializable for Transaction {
    fn size(&self) -> usize {
        let mut size_guard = self._size.lock();
        if let Some(size) = *size_guard {
            return size;
        }
        if let Some(wire_size) = *self._wire_size.lock() {
            *size_guard = Some(wire_size);
            return wire_size;
        }
        let size = HEADER_SIZE
            + get_var_size_serializable_slice(&self.signers)
            + get_var_size_serializable_slice(&self.attributes)
            + get_var_size_bytes(&self.script)
            + get_var_size_serializable_slice(&self.witnesses);
        *size_guard = Some(size);
        size
    }
    fn serialize(&self, writer: &mut BinaryWriter) -> IoResult<()> {
        self.serialize_unsigned(writer)?;
        serialize_array(&self.witnesses, writer)
    }
    fn deserialize(reader: &mut MemoryReader) -> IoResult<Self> {
        let start_position = reader.position();
        let mut tx = Self::deserialize_unsigned(reader)?;
        tx.witnesses = deserialize_exact_array(reader, tx.signers.len(), "Witness count mismatch")?;
        // C# `Transaction.Deserialize`: cache the exact consumed wire byte count rather
        // than recomputing from struct fields.
        let wire_size = reader.position().saturating_sub(start_position);
        *tx._size.lock() = Some(wire_size);
        *tx._wire_size.lock() = Some(wire_size);
        // v3.11.2 `Transaction.Deserialize`: reject transactions that exceed
        // the maximum size once the witnesses have been read.
        if wire_size > MAX_TRANSACTION_SIZE {
            return Err(IoError::invalid_data(format!(
                "Transaction size exceeds the maximum of {MAX_TRANSACTION_SIZE} bytes."
            )));
        }
        Ok(tx)
    }
}
