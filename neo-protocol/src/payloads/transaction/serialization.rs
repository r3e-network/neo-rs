// Transaction wire encoding and structural decoding.
use super::{
    HEADER_SIZE, MAX_TRANSACTION_ATTRIBUTES, MAX_TRANSACTION_SIZE, Signer, Transaction,
    TransactionAttribute, TransactionInner,
};
use neo_cryptography::Crypto;
use neo_primitives::codec::serializable::helper::{
    deserialize_exact_array, get_var_size_bytes, get_var_size_serializable_slice, serialize_array,
};
use neo_primitives::codec::{BinaryWriter, IoError, IoResult, MemoryReader, Serializable};
use neo_primitives::{UInt256, WitnessScope};
use std::sync::Arc;

impl Transaction {
    /// Serializes everything except witnesses, in Neo N3 wire order.
    pub fn serialize_unsigned(&self, writer: &mut BinaryWriter) -> IoResult<()> {
        let inner = &self.inner;
        writer.write_u8(inner.version)?;
        writer.write_u32(inner.nonce)?;
        writer.write_i64(inner.system_fee)?;
        writer.write_i64(inner.network_fee)?;
        writer.write_u32(inner.valid_until_block)?;
        serialize_array(&inner.signers, writer)?;
        serialize_array(&inner.attributes, writer)?;
        if inner.script.len() > u16::MAX as usize {
            return Err(IoError::invalid_data(
                "Transaction script exceeds maximum length",
            ));
        }
        writer.write_var_bytes(&inner.script)?;
        Ok(())
    }
    /// Appends the canonical wire encoding to `out` without an intermediate
    /// `BinaryWriter`. Falls back to the canonical serializer when attributes
    /// are present or a signer carries custom scope payloads.
    pub fn serialize_wire_into(&self, out: &mut Vec<u8>) -> IoResult<()> {
        let inner = &self.inner;
        let fast_path = inner.attributes.is_empty()
            && inner.signers.iter().all(|signer| {
                !signer.scopes.intersects(
                    WitnessScope::CUSTOM_CONTRACTS
                        | WitnessScope::CUSTOM_GROUPS
                        | WitnessScope::WITNESS_RULES,
                )
            });
        if !fast_path {
            let mut writer = BinaryWriter::with_capacity(Serializable::size(self));
            <Self as Serializable>::serialize(self, &mut writer)?;
            out.extend_from_slice(writer.as_bytes());
            return Ok(());
        }
        if inner.script.len() > u16::MAX as usize {
            return Err(IoError::invalid_data(
                "Transaction script exceeds maximum length",
            ));
        }
        out.push(inner.version);
        out.extend_from_slice(&inner.nonce.to_le_bytes());
        out.extend_from_slice(&inner.system_fee.to_le_bytes());
        out.extend_from_slice(&inner.network_fee.to_le_bytes());
        out.extend_from_slice(&inner.valid_until_block.to_le_bytes());
        neo_primitives::codec::var_int::write_var_int(inner.signers.len() as u64, out);
        for signer in &inner.signers {
            out.extend_from_slice(&signer.account.to_array());
            out.push(signer.scopes.bits());
        }
        // Attributes are empty on the fast path.
        out.push(0);
        neo_primitives::codec::var_int::write_var_bytes(&inner.script, out);
        neo_primitives::codec::var_int::write_var_int(inner.witnesses.len() as u64, out);
        for witness in &inner.witnesses {
            neo_primitives::codec::var_int::write_var_bytes(witness.invocation_script(), out);
            neo_primitives::codec::var_int::write_var_bytes(witness.verification_script(), out);
        }
        Ok(())
    }
    fn deserialize_unsigned_inner(reader: &mut MemoryReader) -> IoResult<TransactionInner> {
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
        Ok(TransactionInner {
            version,
            nonce,
            system_fee,
            network_fee,
            valid_until_block,
            signers,
            attributes,
            script,
            witnesses: Vec::new(),
            _hash: std::sync::OnceLock::new(),
            _wire_size: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    /// Deserializes unsigned data with the existing structural bounds.
    pub fn deserialize_unsigned(reader: &mut MemoryReader) -> IoResult<Self> {
        let inner = Self::deserialize_unsigned_inner(reader)?;
        Ok(Self {
            inner: Arc::new(inner),
            _size: std::sync::atomic::AtomicUsize::new(0),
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
        let count = usize::try_from(reader.read_var_int(max_count as u64)?)
            .map_err(|_| IoError::invalid_data("array length overflows usize"))?;
        if count == 0 {
            return Err(IoError::invalid_data("Signer count cannot be zero"));
        }
        if count == 1 {
            return Ok(vec![<Signer as Serializable>::deserialize(reader)?]);
        }
        // `max_count <= MAX_TRANSACTION_ATTRIBUTES (16)`: linear duplicate check on the
        // already-parsed slice avoids allocating a `HashSet` per transaction.
        let mut signers = Vec::with_capacity(count);
        for _ in 0..count {
            let signer = <Signer as Serializable>::deserialize(reader)?;
            if signers
                .iter()
                .any(|existing: &Signer| existing.account == signer.account)
            {
                return Err(IoError::invalid_data("Duplicate signer"));
            }
            signers.push(signer);
        }
        Ok(signers)
    }
    fn deserialize_attributes(
        reader: &mut MemoryReader,
        max_count: usize,
    ) -> IoResult<Vec<TransactionAttribute>> {
        let count = usize::try_from(reader.read_var_int(max_count as u64)?)
            .map_err(|_| IoError::invalid_data("array length overflows usize"))?;
        if count == 0 {
            return Ok(Vec::new());
        }
        // Track seen singleton attribute type bytes (0..=255) in a stack bitset to avoid
        // per-transaction `HashSet` initialization and heap allocations.
        let mut seen = [0u64; 4];
        let mut attributes = Vec::with_capacity(count);
        for _ in 0..count {
            let attribute = <TransactionAttribute as Serializable>::deserialize(reader)?;
            if !attribute.allow_multiple() {
                let byte = attribute.type_id().to_byte() as usize;
                let word = &mut seen[byte >> 6];
                let mask = 1u64 << (byte & 63);
                if (*word & mask) != 0 {
                    return Err(IoError::invalid_data("Duplicate attribute"));
                }
                *word |= mask;
            }
            attributes.push(attribute);
        }
        Ok(attributes)
    }

    /// Deserializes a transaction and returns its canonical hash, hashing the
    /// unsigned wire slice directly whenever the wire encoding is provably canonical.
    pub(crate) fn deserialize_with_hash(reader: &mut MemoryReader) -> IoResult<(Self, UInt256)> {
        let start_position = reader.position();
        let mut inner = Self::deserialize_unsigned_inner(reader)?;
        let unsigned_end = reader.position();
        let witness_count = inner.signers.len();
        inner.witnesses = deserialize_exact_array(reader, witness_count, "Witness count mismatch")?;
        let wire_size = reader.position().saturating_sub(start_position);
        if wire_size > MAX_TRANSACTION_SIZE {
            return Err(IoError::invalid_data(format!(
                "Transaction size exceeds the maximum of {MAX_TRANSACTION_SIZE} bytes."
            )));
        }
        inner
            ._wire_size
            .store(wire_size, std::sync::atomic::Ordering::Relaxed);
        let tx = Self {
            inner: Arc::new(inner),
            _size: std::sync::atomic::AtomicUsize::new(wire_size),
        };

        // When there are no attributes and no signer scopes that can normalize ECPoints on
        // deserialize, every field in the unsigned section has a unique encoding of its
        // canonical byte length. Matching lengths therefore proves byte-for-byte identity
        // with `serialize_unsigned`, letting us hash the wire slice directly without
        // allocating a `BinaryWriter` or re-serializing.
        let unsigned_wire_len = unsigned_end.saturating_sub(start_position);
        let wire_is_canonical = tx.inner.attributes.is_empty()
            && tx.inner.signers.iter().all(|s| {
                !s.scopes
                    .intersects(WitnessScope::CUSTOM_GROUPS | WitnessScope::WITNESS_RULES)
            })
            && HEADER_SIZE
                + get_var_size_serializable_slice(&tx.inner.signers)
                + 1
                + get_var_size_bytes(&tx.inner.script)
                == unsigned_wire_len;

        let hash = if wire_is_canonical {
            let hash = UInt256::from(Crypto::sha256(
                &reader.as_slice()[start_position..unsigned_end],
            ));
            let _ = tx.inner._hash.set(hash);
            hash
        } else {
            tx.try_hash()?
        };
        Ok((tx, hash))
    }
}
impl Serializable for Transaction {
    fn size(&self) -> usize {
        let cached = self._size.load(std::sync::atomic::Ordering::Relaxed);
        if cached != 0 {
            return cached;
        }
        let wire_size = self
            .inner
            ._wire_size
            .load(std::sync::atomic::Ordering::Relaxed);
        if wire_size != 0 {
            self._size
                .store(wire_size, std::sync::atomic::Ordering::Relaxed);
            return wire_size;
        }
        let size = HEADER_SIZE
            + get_var_size_serializable_slice(&self.inner.signers)
            + get_var_size_serializable_slice(&self.inner.attributes)
            + get_var_size_bytes(&self.inner.script)
            + get_var_size_serializable_slice(&self.inner.witnesses);
        self._size.store(size, std::sync::atomic::Ordering::Relaxed);
        size
    }
    fn serialize(&self, writer: &mut BinaryWriter) -> IoResult<()> {
        self.serialize_unsigned(writer)?;
        serialize_array(&self.inner.witnesses, writer)
    }
    fn deserialize(reader: &mut MemoryReader) -> IoResult<Self> {
        let start_position = reader.position();
        let mut tx = Self::deserialize_unsigned(reader)?;
        let witness_count = tx.inner.signers.len();
        {
            let inner = Arc::make_mut(&mut tx.inner);
            inner.witnesses =
                deserialize_exact_array(reader, witness_count, "Witness count mismatch")?;
        }
        // C# `Transaction.Deserialize`: cache the exact consumed wire byte count rather
        // than recomputing from struct fields.
        let wire_size = reader.position().saturating_sub(start_position);
        tx._size
            .store(wire_size, std::sync::atomic::Ordering::Relaxed);
        tx.inner
            ._wire_size
            .store(wire_size, std::sync::atomic::Ordering::Relaxed);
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
