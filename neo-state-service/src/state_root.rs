//! State Root Implementation
//!
//! Restored from neo-state-service after consolidation.
//! Matches C# Neo.Plugins.StateService.Network.StateRoot.

use neo_codec::{BinaryWriter, IoError, IoResult, MemoryReader, Serializable};
use neo_cryptography::Crypto;
use neo_native_contracts::native::{
    Role, ledger_contract::LedgerContract, role_management::RoleManagement,
};
use neo_primitives::consensus::required_signatures;
use neo_primitives::error::PrimitiveResult;
use neo_primitives::{UInt256, Verifiable};
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_protocol::witness::Witness;
use neo_smart_contract::contract::Contract;
use neo_smart_contract::helper::Helper;
use neo_storage::persistence::PersistenceDataCache;
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

/// State service category for extensible payloads.
/// Matches C# Neo.Plugins.StateService category string.
pub const STATE_SERVICE_CATEGORY: &str = "StateService";

/// Current version of state root format.
pub(crate) const CURRENT_VERSION: u8 = 0x00;

/// Represents a state root for block state verification.
/// This matches the C# StateRoot class exactly.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateRoot {
    /// Version of the state root format.
    pub version: u8,
    /// Block index this state root corresponds to.
    pub index: u32,
    /// Root hash of the state Merkle trie.
    pub root_hash: UInt256,
    /// Witness for verification (optional until validated).
    #[serde(skip)]
    pub witness: Option<Witness>,
    /// Cached hash of the state root.
    #[serde(skip)]
    cached_hash: Option<CachedHash>,
}

/// Digest of the signed payload together with the exact signed field values it
/// was derived from.
///
/// `version`, `index` and `root_hash` are public and mutable, so a bare
/// `Option<UInt256>` cache would keep returning the digest of a payload that no
/// longer exists after a mutation — making `hash()` and `get_unsigned_data()`
/// disagree. Storing the inputs lets `hash()` detect an out-of-date entry.
#[derive(Debug, Clone)]
struct CachedHash {
    version: u8,
    index: u32,
    root_hash: UInt256,
    digest: UInt256,
}

impl StateRoot {
    /// Creates a new state root.
    pub fn new(version: u8, index: u32, root_hash: UInt256) -> Self {
        Self {
            version,
            index,
            root_hash,
            witness: None,
            cached_hash: None,
        }
    }

    /// Creates a new state root with current version.
    pub fn new_current(index: u32, root_hash: UInt256) -> Self {
        Self::new(CURRENT_VERSION, index, root_hash)
    }

    /// Gets the hash of this state root (excluding witness).
    ///
    /// A single SHA-256 of the unsigned data, where a block is hashed twice.
    /// The state validators sign `network ++ hash`.
    pub fn hash(&mut self) -> UInt256 {
        if let Some(cached) = &self.cached_hash
            && cached.version == self.version
            && cached.index == self.index
            && cached.root_hash == self.root_hash
        {
            return cached.digest;
        }

        let unsigned_data = self.get_unsigned_data();
        let digest = UInt256::from(Crypto::sha256(&unsigned_data));
        self.cached_hash = Some(CachedHash {
            version: self.version,
            index: self.index,
            root_hash: self.root_hash,
            digest,
        });
        digest
    }

    /// Gets the unsigned serialized data (for hashing).
    pub fn get_unsigned_data(&self) -> Vec<u8> {
        let mut writer = BinaryWriter::new();
        if let Err(err) = self.serialize_unsigned(&mut writer) {
            warn!("StateRoot unsigned serialization failed: {err}");
            return Vec::new();
        }
        writer.into_bytes()
    }

    /// Serializes the unsigned portion of the state root.
    pub fn serialize_unsigned(&self, writer: &mut BinaryWriter) -> IoResult<()> {
        writer.write_byte(self.version)?;
        writer.write_u32(self.index)?;
        writer.write_serializable(&self.root_hash)?;
        Ok(())
    }

    /// Deserializes the unsigned portion of the state root.
    pub fn deserialize_unsigned(reader: &mut MemoryReader) -> IoResult<Self> {
        let version = reader.read_byte()?;
        if version != CURRENT_VERSION {
            return Err(IoError::invalid_data(format!(
                "Unsupported StateRoot version: {version}"
            )));
        }
        let index = reader.read_u32()?;
        let root_hash = <UInt256 as Serializable>::deserialize(reader)?;

        Ok(Self {
            version,
            index,
            root_hash,
            witness: None,
            cached_hash: None,
        })
    }

    /// Verifies the witness attached to this state root against the designated state validators.
    /// Mirrors C# `StateRoot.Verify` logic and enforces:
    /// - witness is present
    /// - verification script matches the expected BFT multi-sig contract
    /// - signatures satisfy the required threshold and are valid over `network || hash`
    pub fn verify(&self, settings: &ProtocolSettings, snapshot: &PersistenceDataCache) -> bool {
        if self.version != CURRENT_VERSION {
            return false;
        }
        let Some(witness) = &self.witness else {
            return false;
        };
        let current_index = LedgerContract::new().current_index(snapshot).unwrap_or(0);
        if self.index > current_index.saturating_add(1) {
            debug!(
                target: "neo",
                index = self.index,
                current_index,
                "state root verification aborted: index exceeds current_index + 1"
            );
            return false;
        }

        // Resolve the validator set at the given index (Role.StateValidator).
        let mut validators = match RoleManagement::new().get_designated_by_role_at(
            snapshot,
            Role::StateValidator,
            self.index,
        ) {
            Ok(list) if !list.is_empty() => list,
            Ok(_) => {
                debug!(
                    target: "neo",
                    index = self.index,
                    "state root verification aborted: no designated state validators"
                );
                return false;
            }
            Err(error) => {
                debug!(
                    target: "neo",
                    %error,
                    index = self.index,
                    "state root verification aborted: failed to load designated state validators"
                );
                return false;
            }
        };

        let threshold = required_signatures(validators.len());
        if threshold == 0 {
            warn!(target: "neo", index = self.index, "state root verification aborted: invalid quorum");
            return false;
        }

        // Build the canonical multi-sig script (keys are sorted internally).
        let expected_script = Contract::create_multi_sig_redeem_script(threshold, &validators);
        if witness.verification_script() != expected_script.as_slice() {
            debug!(
                target: "neo",
                index = self.index,
                "state root verification script mismatch"
            );
            return false;
        }

        let Some(signatures) =
            Helper::parse_multi_sig_invocation(witness.invocation_script(), threshold)
        else {
            return false;
        };

        // Sort validators to match the redeem script order.
        validators.sort();
        let mut encoded_keys = Vec::with_capacity(validators.len());
        for key in validators {
            match key.encode_point(true) {
                Ok(bytes) => encoded_keys.push(bytes),
                Err(_) => return false,
            }
        }

        // Sign data: network magic (LE) + state root hash
        let mut hash_clone = self.clone();
        let hash = StateRoot::hash(&mut hash_clone);
        let mut sign_data = Vec::with_capacity(4 + hash.to_bytes().len());
        sign_data.extend_from_slice(&settings.network.to_le_bytes());
        sign_data.extend_from_slice(&hash.to_array());

        // Verify signatures monotonically across sorted committee public keys (M-of-N).
        let m = signatures.len();
        let n = encoded_keys.len();
        let mut sig_index = 0usize;
        let mut key_index = 0usize;
        while sig_index < m && key_index < n {
            if Crypto::verify_signature(
                &sign_data,
                &signatures[sig_index],
                &encoded_keys[key_index],
            ) {
                sig_index += 1;
            }
            key_index += 1;
            if m.saturating_sub(sig_index) > n.saturating_sub(key_index) {
                return false;
            }
        }

        sig_index == m
    }
}

impl Serializable for StateRoot {
    fn size(&self) -> usize {
        1 + // version
        4 + // index
        32 + // root_hash
        match &self.witness {
            Some(w) => 1 + w.size(), // array prefix + witness
            None => 1, // empty array
        }
    }

    fn serialize(&self, writer: &mut BinaryWriter) -> IoResult<()> {
        self.serialize_unsigned(writer)?;
        match &self.witness {
            Some(w) => {
                writer.write_var_uint(1)?;
                <Witness as Serializable>::serialize(w, writer)?;
            }
            None => {
                writer.write_var_uint(0)?;
            }
        }
        Ok(())
    }

    fn deserialize(reader: &mut MemoryReader) -> IoResult<Self> {
        let mut root = Self::deserialize_unsigned(reader)?;

        let witness_count = reader.read_var_int(1)?;
        root.witness = if witness_count == 0 {
            None
        } else if witness_count == 1 {
            Some(<Witness as Serializable>::deserialize(reader)?)
        } else {
            return Err(IoError::invalid_data(format!(
                "Expected 0 or 1 witness, got {witness_count}"
            )));
        };

        Ok(root)
    }
}

impl Verifiable for StateRoot {
    fn verify(&self) -> bool {
        true
    }

    fn hash(&self) -> PrimitiveResult<UInt256> {
        let mut clone = self.clone();
        Ok(StateRoot::hash(&mut clone))
    }

    fn hash_data(&self) -> Vec<u8> {
        self.get_unsigned_data()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root_one() -> UInt256 {
        UInt256::from([0x11u8; 32])
    }

    fn root_two() -> UInt256 {
        UInt256::from([0x22u8; 32])
    }

    #[test]
    fn repeated_hash_returns_cached_digest() {
        let mut root = StateRoot::new_current(7, root_one());
        let first = StateRoot::hash(&mut root);
        assert_eq!(first, StateRoot::hash(&mut root));
    }

    #[test]
    fn mutating_index_invalidates_the_cached_hash() {
        let mut root = StateRoot::new_current(7, root_one());
        let original = StateRoot::hash(&mut root);

        root.index = 8;

        let recomputed = StateRoot::hash(&mut root);
        assert_eq!(
            recomputed,
            UInt256::from(Crypto::sha256(&root.get_unsigned_data())),
            "hash() must follow the current unsigned payload"
        );
        assert_ne!(recomputed, original);
    }

    #[test]
    fn mutating_root_hash_invalidates_the_cached_hash() {
        let mut root = StateRoot::new_current(7, root_one());
        let original = StateRoot::hash(&mut root);

        root.root_hash = root_two();

        let recomputed = StateRoot::hash(&mut root);
        assert_eq!(
            recomputed,
            UInt256::from(Crypto::sha256(&root.get_unsigned_data()))
        );
        assert_ne!(recomputed, original);
    }

    #[test]
    fn mutating_version_invalidates_the_cached_hash() {
        let mut root = StateRoot::new_current(7, root_one());
        let original = StateRoot::hash(&mut root);

        root.version = CURRENT_VERSION + 1;

        let recomputed = StateRoot::hash(&mut root);
        assert_eq!(
            recomputed,
            UInt256::from(Crypto::sha256(&root.get_unsigned_data()))
        );
        assert_ne!(recomputed, original);
    }

    #[test]
    fn restoring_signed_fields_restores_the_cached_digest() {
        let mut root = StateRoot::new_current(7, root_one());
        let original = StateRoot::hash(&mut root);

        root.index = 99;
        let _ = StateRoot::hash(&mut root);
        root.index = 7;

        assert_eq!(StateRoot::hash(&mut root), original);
    }

    #[test]
    fn hash_matches_a_state_root_signed_on_mainnet() {
        // The state root of mainnet block 15243965 and the hash its designated
        // validators signed (printed with its bytes reversed, as UInt256 does):
        // a single SHA-256, not the double one of a block.
        let mut root = StateRoot::new(
            0,
            15243965,
            UInt256::parse("0x3b5a1bd65cb81c20b1a94ca33aea77bf0abd390c45e089e5d8f5c31fd883c871")
                .expect("root hash"),
        );

        assert_eq!(
            StateRoot::hash(&mut root),
            UInt256::parse("0xdd448665446525e7bf7a087d53e8767f90e1f45094ae84dfa8d016047a72c59d")
                .expect("hash")
        );
    }

    #[test]
    fn verify_accepts_non_contiguous_quorum_and_rejects_wrong_order() {
        use neo_native_contracts::{NativeContract, Role, role_management::RoleManagement};
        use neo_smart_contract::Contract;
        use neo_storage::persistence::PersistenceDataCache;
        use neo_storage::types::{StorageItem, StorageKey};
        use neo_vm::OpCode;

        let mut settings = ProtocolSettings::default();
        settings.network = 0x42_4242;

        // 4 validators: M = 4 - (4 - 1) / 3 = 3, so {1, 2, 3} skips index 0.
        let mut pairs: Vec<(neo_wallets::KeyPair, neo_cryptography::ECPoint)> = (0..4)
            .map(|_| {
                let kp = neo_wallets::KeyPair::generate().expect("kp");
                let pt = kp.get_public_key_point().expect("pt");
                (kp, pt)
            })
            .collect();
        pairs.sort_by(|(_, a), (_, b)| a.cmp(b));
        let validators: Vec<_> = pairs.iter().map(|(_, p)| p.clone()).collect();
        let redeem = Contract::create_multi_sig_redeem_script(3, &validators);

        let role_bytes = crate::test_support::serialize_role_public_keys(&validators);

        let cache = PersistenceDataCache::new(false);
        let mut current_block_payload = vec![0u8; 36];
        current_block_payload[32..36].copy_from_slice(&4u32.to_le_bytes());
        cache
            .try_add(
                StorageKey::new(
                    LedgerContract::new().id(),
                    vec![neo_native_contracts::native::ledger_contract::PREFIX_CURRENT_BLOCK],
                ),
                StorageItem::from_bytes(current_block_payload),
            )
            .expect("seed ledger current block");
        let mut role_key = vec![Role::StateValidator as u8];
        role_key.extend_from_slice(&5u32.to_be_bytes());
        cache
            .try_add(
                StorageKey::new(RoleManagement::new().id(), role_key),
                StorageItem::from_bytes(role_bytes),
            )
            .expect("seed validators");

        let mut root = StateRoot::new_current(5, root_one());
        let hash = StateRoot::hash(&mut root);
        let mut sign_data = Vec::with_capacity(4 + 32);
        sign_data.extend_from_slice(&settings.network.to_le_bytes());
        sign_data.extend_from_slice(&hash.to_array());

        let build_invocation = |indices: &[usize]| -> Vec<u8> {
            let mut script = Vec::new();
            for &idx in indices {
                let sig = pairs[idx].0.sign(&sign_data).expect("sign");
                script.push(OpCode::PUSHDATA1.byte());
                script.push(sig.len() as u8);
                script.extend_from_slice(&sig);
            }
            script
        };

        // Quorum {1, 2, 3} skips validator 0 — must verify true.
        root.witness = Some(Witness::new_with_scripts(
            build_invocation(&[1, 2, 3]),
            redeem.clone(),
        ));
        assert!(root.verify(&settings, &cache));

        // Quorum {0, 2, 3} skips validator 1 — must verify true.
        root.witness = Some(Witness::new_with_scripts(
            build_invocation(&[0, 2, 3]),
            redeem.clone(),
        ));
        assert!(root.verify(&settings, &cache));

        // Reversed signature order [3, 2, 1] violates sorted key order — must reject.
        root.witness = Some(Witness::new_with_scripts(
            build_invocation(&[3, 2, 1]),
            redeem,
        ));
        assert!(!root.verify(&settings, &cache));
    }

    #[test]
    fn rejects_unsupported_state_root_version_on_deserialize_and_verify() {
        use neo_codec::{BinaryWriter, MemoryReader, Serializable};
        use neo_native_contracts::NativeContract;
        use neo_storage::{StorageItem, StorageKey};
        use neo_vm::OpCode;

        let mut writer = BinaryWriter::new();
        writer.write_u8(1).unwrap();
        writer.write_u32(0).unwrap();
        writer.write_serializable(&UInt256::zero()).unwrap();
        writer.write_u8(1).unwrap();
        writer.write_var_bytes(&[]).unwrap();
        writer.write_var_bytes(&[]).unwrap();
        let bytes = writer.into_bytes();

        let mut reader = MemoryReader::new(&bytes);
        assert!(<StateRoot as Serializable>::deserialize(&mut reader).is_err());

        let settings = ProtocolSettings::default();
        let kp = neo_wallets::KeyPair::generate().expect("kp");
        let pt = kp.get_public_key_point().expect("pt");
        let redeem = Contract::create_multi_sig_redeem_script(1, std::slice::from_ref(&pt));
        let role_bytes = crate::test_support::serialize_role_public_keys(&[pt]);

        let cache = PersistenceDataCache::new(false);
        let mut current_block_payload = vec![0u8; 36];
        current_block_payload[32..36].copy_from_slice(&4u32.to_le_bytes());
        cache
            .try_add(
                StorageKey::new(
                    LedgerContract::new().id(),
                    vec![neo_native_contracts::native::ledger_contract::PREFIX_CURRENT_BLOCK],
                ),
                StorageItem::from_bytes(current_block_payload),
            )
            .expect("seed ledger current block");
        let mut role_key = vec![Role::StateValidator as u8];
        role_key.extend_from_slice(&0u32.to_be_bytes());
        cache
            .try_add(
                StorageKey::new(RoleManagement::new().id(), role_key),
                StorageItem::from_bytes(role_bytes),
            )
            .expect("seed validator");

        let mut bad_root = StateRoot {
            version: 1,
            index: 0,
            root_hash: root_one(),
            witness: None,
            cached_hash: None,
        };
        let hash = StateRoot::hash(&mut bad_root);
        let mut sign_data = Vec::with_capacity(4 + 32);
        sign_data.extend_from_slice(&settings.network.to_le_bytes());
        sign_data.extend_from_slice(&hash.to_array());
        let sig = kp.sign(&sign_data).expect("sign");
        let mut inv = Vec::new();
        inv.push(OpCode::PUSHDATA1.byte());
        inv.push(sig.len() as u8);
        inv.extend_from_slice(&sig);
        bad_root.witness = Some(Witness::new_with_scripts(inv, redeem));

        assert!(!bad_root.verify(&settings, &cache));
    }

    #[test]
    fn verify_rejects_future_index_beyond_current_plus_one() {
        use neo_native_contracts::{
            NativeContract, Role, ledger_contract::PREFIX_CURRENT_BLOCK,
            role_management::RoleManagement,
        };
        use neo_smart_contract::Contract;
        use neo_storage::persistence::PersistenceDataCache;
        use neo_storage::types::{StorageItem, StorageKey};
        use neo_vm::OpCode;

        let mut settings = ProtocolSettings::default();
        settings.network = 0x42_4242;
        let kp = neo_wallets::KeyPair::generate().expect("kp");
        let pt = kp.get_public_key_point().expect("pt");
        let redeem = Contract::create_multi_sig_redeem_script(1, std::slice::from_ref(&pt));
        let role_bytes = crate::test_support::serialize_role_public_keys(&[pt]);

        let cache = PersistenceDataCache::new(false);
        let mut current_block_payload = vec![0u8; 36];
        current_block_payload[32..36].copy_from_slice(&3u32.to_le_bytes());
        cache
            .try_add(
                StorageKey::new(LedgerContract::new().id(), vec![PREFIX_CURRENT_BLOCK]),
                StorageItem::from_bytes(current_block_payload),
            )
            .expect("seed current block");

        let mut role_key_valid = vec![Role::StateValidator as u8];
        role_key_valid.extend_from_slice(&4u32.to_be_bytes());
        cache
            .try_add(
                StorageKey::new(RoleManagement::new().id(), role_key_valid),
                StorageItem::from_bytes(role_bytes),
            )
            .expect("seed validator");

        let sign_root = |index: u32| -> StateRoot {
            let mut root = StateRoot::new_current(index, root_one());
            let hash = StateRoot::hash(&mut root);
            let mut sign_data = Vec::with_capacity(4 + 32);
            sign_data.extend_from_slice(&settings.network.to_le_bytes());
            sign_data.extend_from_slice(&hash.to_array());
            let sig = kp.sign(&sign_data).expect("sign");
            let mut inv = vec![OpCode::PUSHDATA1.byte(), sig.len() as u8];
            inv.extend_from_slice(&sig);
            root.witness = Some(Witness::new_with_scripts(inv, redeem.clone()));
            root
        };

        // index = 4 == current_index(3) + 1 -> allowed
        assert!(sign_root(4).verify(&settings, &cache));
        // index = 5 > current_index(3) + 1 -> rejected even if witness is valid
        assert!(!sign_root(5).verify(&settings, &cache));
    }
}
