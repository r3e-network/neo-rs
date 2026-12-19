// Transaction construction, caches, accessors, and hashing.
use super::{Signer, Transaction, TransactionAttribute, TransactionInner, Witness};
use crate::payloads::encode_hash_data;
use neo_cryptography::Crypto;
use neo_primitives::codec::{IoResult, MemoryReader, Serializable};
use neo_primitives::{TransactionAttributeType, UInt160, UInt256, random};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

impl Transaction {
    /// Creates a transaction with a random little-endian nonce.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(TransactionInner {
                version: 0,
                nonce: random::random_u32(),
                system_fee: 0,
                network_fee: 0,
                valid_until_block: 0,
                signers: Vec::new(),
                attributes: Vec::new(),
                script: Vec::new(),
                witnesses: Vec::new(),
                _hash: OnceLock::new(),
                _wire_size: AtomicUsize::new(0),
            }),
            _size: AtomicUsize::new(0),
        }
    }
    #[inline]
    pub(super) fn inner_mut(&mut self) -> &mut TransactionInner {
        Arc::make_mut(&mut self.inner)
    }
    #[inline]
    pub(super) fn invalidate_size(&self) {
        self._size.store(0, Ordering::Relaxed);
        self.inner._wire_size.store(0, Ordering::Relaxed);
    }

    /// Gets the version.
    pub fn version(&self) -> u8 {
        self.inner.version
    }
    /// Sets the version and invalidates the hash.
    pub fn set_version(&mut self, version: u8) {
        let inner = self.inner_mut();
        inner.version = version;
        inner.invalidate_hash();
    }
    /// Gets the nonce.
    pub fn nonce(&self) -> u32 {
        self.inner.nonce
    }
    /// Sets the nonce and invalidates the hash.
    pub fn set_nonce(&mut self, nonce: u32) {
        let inner = self.inner_mut();
        inner.nonce = nonce;
        inner.invalidate_hash();
    }
    /// Gets the system fee.
    pub fn system_fee(&self) -> i64 {
        self.inner.system_fee
    }
    /// Sets the system fee and invalidates the hash.
    pub fn set_system_fee(&mut self, system_fee: i64) {
        let inner = self.inner_mut();
        inner.system_fee = system_fee;
        inner.invalidate_hash();
    }
    /// Gets the network fee.
    pub fn network_fee(&self) -> i64 {
        self.inner.network_fee
    }
    /// Sets the network fee and invalidates the hash.
    pub fn set_network_fee(&mut self, network_fee: i64) {
        let inner = self.inner_mut();
        inner.network_fee = network_fee;
        inner.invalidate_hash();
    }
    /// Gets the expiration height.
    pub fn valid_until_block(&self) -> u32 {
        self.inner.valid_until_block
    }
    /// Sets the expiration height and invalidates the hash.
    pub fn set_valid_until_block(&mut self, valid_until_block: u32) {
        let inner = self.inner_mut();
        inner.valid_until_block = valid_until_block;
        inner.invalidate_hash();
    }
    /// Gets signers in verification order.
    pub fn signers(&self) -> &[Signer] {
        &self.inner.signers
    }
    /// Replaces signers and invalidates both caches.
    pub fn set_signers(&mut self, signers: Vec<Signer>) {
        let inner = self.inner_mut();
        inner.signers = signers;
        inner.invalidate_hash();
        self.invalidate_size();
    }
    /// Adds a signer and invalidates both caches.
    pub fn add_signer(&mut self, signer: Signer) {
        let inner = self.inner_mut();
        inner.signers.push(signer);
        inner.invalidate_hash();
        self.invalidate_size();
    }
    /// Gets attributes.
    pub fn attributes(&self) -> &[TransactionAttribute] {
        &self.inner.attributes
    }
    /// Replaces attributes and invalidates both caches.
    pub fn set_attributes(&mut self, attributes: Vec<TransactionAttribute>) {
        let inner = self.inner_mut();
        inner.attributes = attributes;
        inner.invalidate_hash();
        self.invalidate_size();
    }
    /// Adds an attribute and invalidates both caches.
    pub fn add_attribute(&mut self, attribute: TransactionAttribute) {
        let inner = self.inner_mut();
        inner.attributes.push(attribute);
        inner.invalidate_hash();
        self.invalidate_size();
    }
    /// Gets the script.
    pub fn script(&self) -> &[u8] {
        &self.inner.script
    }
    /// Replaces the script and invalidates both caches.
    pub fn set_script(&mut self, script: Vec<u8>) {
        let inner = self.inner_mut();
        inner.script = script;
        inner.invalidate_hash();
        self.invalidate_size();
    }
    /// Gets witnesses.
    pub fn witnesses(&self) -> &[Witness] {
        &self.inner.witnesses
    }
    /// Replaces witnesses and invalidates only the size.
    pub fn set_witnesses(&mut self, witnesses: Vec<Witness>) {
        let inner = self.inner_mut();
        inner.witnesses = witnesses;
        self.invalidate_size();
    }
    /// Adds a witness and invalidates only the size.
    pub fn add_witness(&mut self, witness: Witness) {
        let inner = self.inner_mut();
        inner.witnesses.push(witness);
        self.invalidate_size();
    }
    /// Returns the transaction hash.
    pub fn get_hash(&self) -> UInt256 {
        self.hash()
    }
    /// Returns unsigned bytes, or the historical empty fallback on failure.
    pub fn hash_data(&self) -> Vec<u8> {
        encode_hash_data("transaction", |writer| {
            Self::serialize_unsigned(self, writer)
        })
    }
    /// Returns unsigned bytes, preserving low-level wire errors.
    pub fn try_get_hash_data(&self) -> IoResult<Vec<u8>> {
        let estimated = super::HEADER_SIZE
            + neo_primitives::codec::serializable::helper::get_var_size_serializable_slice(
                &self.inner.signers,
            )
            + neo_primitives::codec::serializable::helper::get_var_size_serializable_slice(
                &self.inner.attributes,
            )
            + neo_primitives::codec::serializable::helper::get_var_size_bytes(&self.inner.script);
        let mut writer = neo_primitives::codec::BinaryWriter::with_capacity(estimated);
        Self::serialize_unsigned(self, &mut writer)?;
        Ok(writer.into_bytes())
    }
    /// Returns serialized bytes, or the historical empty fallback on failure.
    pub fn to_bytes(&self) -> Vec<u8> {
        match self.try_to_bytes() {
            Ok(data) => data,
            Err(e) => {
                tracing::error!("Transaction serialization failed: {e:?}");
                Vec::new()
            }
        }
    }
    /// Returns serialized bytes, preserving low-level wire errors.
    pub fn try_to_bytes(&self) -> IoResult<Vec<u8>> {
        let mut out = Vec::with_capacity(Serializable::size(self));
        self.serialize_wire_into(&mut out)?;
        Ok(out)
    }
    /// Deserializes from bytes, retaining the legacy trailing-byte behavior.
    pub fn from_bytes(bytes: &[u8]) -> IoResult<Self> {
        <Self as Serializable>::deserialize(&mut MemoryReader::new(bytes))
    }
    /// Gets the hash, failing closed on invalid unsigned encoding.
    pub fn hash(&self) -> UInt256 {
        self.try_hash()
            .unwrap_or_else(|e| panic!("Transaction unsigned serialization failed: {e:?}"))
    }
    /// Gets the single-SHA256 hash; failures do not populate the cache.
    #[inline]
    pub fn try_hash(&self) -> IoResult<UInt256> {
        if let Some(&hash) = self.inner._hash.get() {
            return Ok(hash);
        }
        let hash_data = self.try_get_hash_data()?;
        let hash = UInt256::from(Crypto::sha256(&hash_data));
        let _ = self.inner._hash.set(hash);
        Ok(hash)
    }
    /// Gets signer accounts in verification order.
    pub fn signer_accounts(&self) -> Vec<UInt160> {
        self.inner.signers.iter().map(|s| s.account).collect()
    }
    /// Gets the first signer, who pays the fees.
    pub fn sender(&self) -> Option<UInt160> {
        self.inner.signers.first().map(|s| s.account)
    }
    /// Gets the integer fee per serialized byte.
    pub fn fee_per_byte(&self) -> i64 {
        let size = self.size();
        if size == 0 {
            0
        } else {
            self.inner.network_fee / size as i64
        }
    }
    /// Gets the first attribute of the specified type.
    pub fn get_attribute(
        &self,
        attr_type: TransactionAttributeType,
    ) -> Option<&TransactionAttribute> {
        self.inner
            .attributes
            .iter()
            .find(|attr| TransactionAttribute::type_id(attr) == attr_type)
    }
    /// Gets all attributes of the specified type.
    pub fn get_attributes(
        &self,
        attr_type: TransactionAttributeType,
    ) -> Vec<&TransactionAttribute> {
        self.inner
            .attributes
            .iter()
            .filter(|attr| TransactionAttribute::type_id(attr) == attr_type)
            .collect()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use neo_primitives::WitnessScope;
    fn transaction_with_script(script: Vec<u8>) -> Transaction {
        let mut tx = Transaction::new();
        tx.set_version(0);
        tx.set_nonce(0x0102_0304);
        tx.set_system_fee(1);
        tx.set_network_fee(1);
        tx.set_valid_until_block(42);
        tx.set_signers(vec![Signer::new(UInt160::zero(), WitnessScope::NONE)]);
        tx.set_attributes(Vec::new());
        tx.set_script(script);
        tx.set_witnesses(vec![Witness::empty()]);
        tx
    }
    #[test]
    fn try_get_hash_data_rejects_oversized_script() {
        let tx = transaction_with_script(vec![0x21; u16::MAX as usize + 1]);
        assert!(tx.try_get_hash_data().is_err());
    }
    #[test]
    fn deserialize_with_hash_matches_canonical_for_standard_and_non_canonical_varint() {
        let tx = transaction_with_script(vec![0x40]);
        let expected_hash = tx.try_hash().unwrap();
        let canonical_bytes = tx.try_to_bytes().unwrap();

        let mut reader = MemoryReader::new(&canonical_bytes);
        let (decoded, fast_hash) = Transaction::deserialize_with_hash(&mut reader).unwrap();
        assert_eq!(fast_hash, expected_hash);
        assert_eq!(decoded.try_hash().unwrap(), expected_hash);

        // Replace the 1-byte `0x00` attribute count with a non-canonical 3-byte varint `0xFD 0x00 0x00`.
        // Wire length no longer matches canonical length, so `deserialize_with_hash` must fall back
        // to canonical re-serialization and produce the exact same hash.
        let attr_offset = super::super::HEADER_SIZE + 1 + 21; // header + 1-byte signer count + (20B account + 1B scope)
        assert_eq!(canonical_bytes[attr_offset], 0x00);
        let mut non_canonical = Vec::with_capacity(canonical_bytes.len() + 2);
        non_canonical.extend_from_slice(&canonical_bytes[..attr_offset]);
        non_canonical.extend_from_slice(&[0xFD, 0x00, 0x00]);
        non_canonical.extend_from_slice(&canonical_bytes[attr_offset + 1..]);

        let mut reader = MemoryReader::new(&non_canonical);
        let (decoded_nc, fallback_hash) = Transaction::deserialize_with_hash(&mut reader).unwrap();
        assert_eq!(fallback_hash, expected_hash);
        assert_eq!(decoded_nc.try_hash().unwrap(), expected_hash);
    }
    #[test]
    fn try_to_bytes_rejects_oversized_script() {
        let tx = transaction_with_script(vec![0x21; u16::MAX as usize + 1]);
        assert!(tx.try_to_bytes().is_err());
    }
    #[test]
    fn try_hash_rejects_oversized_script_without_caching_zero_hash() {
        let tx = transaction_with_script(vec![0x21; u16::MAX as usize + 1]);
        assert!(tx.try_hash().is_err());
        assert!(!matches!(tx.inner._hash.get().copied(), Some(hash) if hash == UInt256::zero()));
        assert!(tx.inner._hash.get().is_none());
    }
    #[test]
    fn verifiable_hash_rejects_oversized_script() {
        let tx = transaction_with_script(vec![0x21; u16::MAX as usize + 1]);
        assert!(<Transaction as neo_primitives::Verifiable>::hash(&tx).is_err());
    }
    #[test]
    fn primitive_hash_error_keeps_legacy_codec_prefix() {
        let tx = transaction_with_script(vec![0x21; u16::MAX as usize + 1]);
        let low = tx.try_hash().unwrap_err();
        let actual = <Transaction as neo_primitives::Verifiable>::hash(&tx).unwrap_err();
        let expected = neo_primitives::PrimitiveError::invalid_data(format!("Codec error: {low}"));
        assert_eq!(actual.to_string(), expected.to_string());
    }

    fn warm_transaction() -> Transaction {
        let tx = transaction_with_script(vec![0x21, 0x00]);
        let _ = tx.try_hash().unwrap();
        let _ = neo_primitives::codec::Serializable::size(&tx);
        tx
    }

    fn warm_transaction_clone() -> Transaction {
        let tx = warm_transaction().clone();
        let _ = neo_primitives::codec::Serializable::size(&tx);
        tx
    }

    fn assert_variable_width_mutation_invalidates_both_caches(tx: &Transaction) {
        assert!(tx.inner._hash.get().is_none());
        assert_eq!(tx._size.load(Ordering::Relaxed), 0);
    }

    fn assert_fixed_width_mutation_invalidates_only_hash(tx: &Transaction) {
        assert!(tx.inner._hash.get().is_none());
        assert_ne!(tx._size.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn clone_preserves_warm_hash_and_recomputes_size() {
        let tx = warm_transaction();
        let cloned = tx.clone();
        let cloned_hash = cloned.inner._hash.get().copied();
        let original_hash = tx.inner._hash.get().copied();
        assert_eq!(cloned_hash, original_hash);
        assert_eq!(cloned._size.load(Ordering::Relaxed), 0);
        assert_eq!(cloned.try_hash().unwrap(), tx.try_hash().unwrap());
        assert_eq!(
            neo_primitives::codec::Serializable::size(&cloned),
            neo_primitives::codec::Serializable::size(&tx)
        );
        assert_ne!(cloned._size.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn every_unsigned_mutator_invalidates_cloned_caches() {
        let mut tx = warm_transaction_clone();
        tx.set_version(1);
        assert_fixed_width_mutation_invalidates_only_hash(&tx);

        let mut tx = warm_transaction_clone();
        tx.set_nonce(0x0506_0708);
        assert_fixed_width_mutation_invalidates_only_hash(&tx);

        let mut tx = warm_transaction_clone();
        tx.set_system_fee(2);
        assert_fixed_width_mutation_invalidates_only_hash(&tx);

        let mut tx = warm_transaction_clone();
        tx.set_network_fee(2);
        assert_fixed_width_mutation_invalidates_only_hash(&tx);

        let mut tx = warm_transaction_clone();
        tx.set_valid_until_block(43);
        assert_fixed_width_mutation_invalidates_only_hash(&tx);

        let mut tx = warm_transaction_clone();
        tx.set_signers(Vec::new());
        assert_variable_width_mutation_invalidates_both_caches(&tx);

        let mut tx = warm_transaction_clone();
        tx.set_attributes(Vec::new());
        assert_variable_width_mutation_invalidates_both_caches(&tx);

        let mut tx = warm_transaction_clone();
        tx.set_script(vec![0x21, 0x01]);
        assert_variable_width_mutation_invalidates_both_caches(&tx);
    }

    #[test]
    fn witness_mutation_invalidates_only_cloned_size_cache() {
        let mut tx = warm_transaction_clone();
        let hash = tx.try_hash().unwrap();
        tx.set_witnesses(vec![Witness::empty(), Witness::empty()]);
        assert_eq!(tx.inner._hash.get().copied(), Some(hash));
        assert_eq!(tx._size.load(Ordering::Relaxed), 0);
        assert_eq!(tx.try_hash().unwrap(), hash);
    }

    #[test]
    fn deserialize_caches_consumed_wire_size_for_uncompressed_group_key() {
        use neo_cryptography::{ECCurve, ECPoint};
        use neo_primitives::codec::{BinaryWriter, MemoryReader, Serializable};

        // NIST P-256 base point in uncompressed SEC1 form (65 bytes) vs compressed (33 bytes).
        let raw_uncompressed: [u8; 65] = [
            0x04, 0x6b, 0x17, 0xd1, 0xf2, 0xe1, 0x2c, 0x42, 0x47, 0xf8, 0xbc, 0xe6, 0xe5, 0x63,
            0xa4, 0x40, 0xf2, 0x77, 0x03, 0x7d, 0x81, 0x2d, 0xeb, 0x33, 0xa0, 0xf4, 0xa1, 0x39,
            0x45, 0xd8, 0x98, 0xc2, 0x96, 0x4f, 0xe3, 0x42, 0xe2, 0xfe, 0x1a, 0x7f, 0x9b, 0x8e,
            0xe7, 0xeb, 0x4a, 0x7c, 0x0f, 0x9e, 0x16, 0x2b, 0xce, 0x33, 0x57, 0x6b, 0x31, 0x5e,
            0xce, 0xcb, 0xb6, 0x40, 0x68, 0x37, 0xbf, 0x51, 0xf5,
        ];
        let uncompressed = ECPoint::from_bytes_with_curve(ECCurve::secp256r1(), &raw_uncompressed)
            .expect("valid P-256 point")
            .encode_point(false)
            .expect("uncompressed point");
        assert_eq!(uncompressed.len(), 65);

        let mut base = Transaction::new();
        base.set_signers(vec![Signer::new(
            UInt160::zero(),
            WitnessScope::CALLED_BY_ENTRY,
        )]);
        base.set_script(vec![0x40]);
        base.set_witnesses(vec![Witness::empty()]);

        let mut raw = BinaryWriter::new();
        raw.write_u8(base.version()).unwrap();
        raw.write_u32(base.nonce()).unwrap();
        raw.write_i64(base.system_fee()).unwrap();
        raw.write_i64(base.network_fee()).unwrap();
        raw.write_u32(base.valid_until_block()).unwrap();
        // 1 signer with CUSTOM_GROUPS (0x02) containing 1 uncompressed 65-byte ECPoint
        raw.write_var_int(1).unwrap();
        raw.write_serializable(&UInt160::zero()).unwrap();
        raw.write_u8(WitnessScope::CUSTOM_GROUPS.bits()).unwrap();
        raw.write_var_int(1).unwrap();
        raw.write_bytes(&uncompressed).unwrap();
        // 0 attributes, 1-byte script, 1 empty witness
        raw.write_var_int(0).unwrap();
        raw.write_var_bytes(base.script()).unwrap();
        raw.write_var_int(1).unwrap();
        raw.write_serializable(&Witness::empty()).unwrap();
        let bytes = raw.into_bytes();

        let mut reader = MemoryReader::new(&bytes);
        let tx = Transaction::deserialize(&mut reader).expect("deserialize");
        assert_eq!(tx.size(), bytes.len());
        let mut cloned = tx.clone();
        assert_eq!(cloned.size(), bytes.len());
        cloned.set_witnesses(vec![Witness::empty()]);
        assert_eq!(cloned.size() + 32, bytes.len());
    }
}
