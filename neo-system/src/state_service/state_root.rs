//! State Root Implementation
//!
//! Restored from neo-state-service after consolidation.
//! Matches C# Neo.Plugins.StateService.Network.StateRoot.

use neo_cryptography::Crypto;
use neo_execution::application_engine::{ApplicationEngine, FEE_FACTOR, WitnessHashResolver};
use neo_execution::composition::standard_native_services;
use neo_execution::contract::Contract;
use neo_execution::helper::Helper;
use neo_execution::native::{
    Role, ledger_contract::LedgerContract, policy_contract::PolicyContract,
    role_management::RoleManagement,
};
use neo_primitives::codec::{BinaryWriter, IoError, IoResult, MemoryReader, Serializable};
use neo_primitives::consensus::required_signatures;
use neo_primitives::error::PrimitiveResult;
use neo_primitives::{CallFlags, TriggerType, UInt160, UInt256, Verifiable};
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_protocol::witness::Witness;
use neo_storage::persistence::PersistenceDataCache;
use neo_vm::VmState;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tracing::{debug, warn};

/// Verification GAS budget matching C# `StateRoot.Verify` (`VerifyWitnesses(..., 2_00000000L, capGas: false)`).
pub(crate) const STATE_ROOT_VERIFICATION_GAS: i64 = 2_0000_0000;

struct StateRootWitnessHashResolver;

impl WitnessHashResolver for StateRootWitnessHashResolver {
    fn resolve(&self, container: &dyn Verifiable, snapshot: &PersistenceDataCache) -> Vec<UInt160> {
        let Some(state_root) = container.as_any().downcast_ref::<StateRoot>() else {
            return Vec::new();
        };
        let Ok(validators) = RoleManagement::new().get_designated_by_role_at(
            snapshot,
            Role::StateValidator,
            state_root.index,
        ) else {
            return Vec::new();
        };
        let threshold = required_signatures(validators.len());
        if threshold == 0 {
            return Vec::new();
        }
        let redeem = Contract::create_multi_sig_redeem_script(threshold, &validators);
        vec![UInt160::from_script(&redeem)]
    }
}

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
        let expected_hash = UInt160::from_script(&expected_script);
        // C# `StateRoot.Verify` calls `VerifyWitnesses` -> `ApplicationEngine.Create(Verification)`,
        // which evaluates `GetExecPicoFeeFactor` at `persistingIndex = CurrentIndex + 1`.
        let verify_height = current_index.saturating_add(1);
        let exec_fee_factor = PolicyContract::new()
            .get_exec_fee_factor_with_decimals_snapshot(snapshot, settings, verify_height)
            .unwrap_or((PolicyContract::DEFAULT_EXEC_FEE_FACTOR * FEE_FACTOR as u32) as i64);

        // Fast path for standard canonical BFT multi-signature witnesses:
        // enforce the exact C# `VerifyWitnesses(..., 2_00000000L, capGas: false)` cost budget
        // before running direct signature verification.
        if witness.verification_script() == expected_script.as_slice()
            && let Some((parameters, _)) =
                Helper::parse_multi_sig_contract_full(witness.verification_script())
            && !((parameters.m >= 128 && parameters.m_opcode == neo_vm::OpCode::PUSHINT8.byte())
                || (parameters.n >= 128 && parameters.n_opcode == neo_vm::OpCode::PUSHINT8.byte()))
            && let Some(signatures) =
                Helper::parse_multi_sig_invocation(witness.invocation_script(), threshold)
        {
            let cost = Helper::multi_signature_contract_cost(
                settings,
                verify_height,
                exec_fee_factor,
                &parameters,
            );
            if cost > STATE_ROOT_VERIFICATION_GAS {
                debug!(
                    target: "neo",
                    index = self.index,
                    cost,
                    budget = STATE_ROOT_VERIFICATION_GAS,
                    "state root verification aborted: multi-sig cost exceeds 2 GAS budget"
                );
                return false;
            }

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

            return sig_index == m;
        }

        // VM fallback matching C# `StateRoot.Verify`:
        // `this.VerifyWitnesses(settings, snapshot, 2_00000000L, capGas: false)`
        if witness.verification_script().is_empty()
            || witness.script_hash() != expected_hash
            || neo_vm::validate_strict_script(witness.invocation_script()).is_err()
            || neo_vm::validate_strict_script(witness.verification_script()).is_err()
        {
            return false;
        }

        let container: Arc<dyn Verifiable> = Arc::new(self.clone());
        let snapshot_arc = Arc::new(snapshot.clone());
        let Ok(mut engine) = ApplicationEngine::new(
            TriggerType::Verification,
            Some(container),
            snapshot_arc,
            None,
            settings.clone(),
            STATE_ROOT_VERIFICATION_GAS,
            None,
            standard_native_services(Arc::new(StateRootWitnessHashResolver)),
        ) else {
            return false;
        };

        if engine
            .load_script_with_state(witness.verification_script().to_vec(), -1, 0, |state| {
                state.call_flags = CallFlags::READ_ONLY;
                state.script_hash = Some(expected_hash);
            })
            .is_err()
        {
            return false;
        }
        if engine
            .load_script_with_state(witness.invocation_script().to_vec(), -1, 0, |state| {
                state.call_flags = CallFlags::NONE;
            })
            .is_err()
        {
            return false;
        }

        if engine.execute().is_err() || engine.state() != VmState::Halt {
            return false;
        }
        let stack = engine.result_stack();
        if stack.len() != 1 {
            return false;
        }
        stack.peek(0).ok().and_then(|item| item.as_bool().ok()) == Some(true)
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
        use neo_execution::Contract;
        use neo_execution::{NativeContract, Role, role_management::RoleManagement};
        use neo_storage::persistence::PersistenceDataCache;
        use neo_storage::types::{StorageItem, StorageKey};
        use neo_vm::OpCode;

        let settings = ProtocolSettings {
            network: 0x42_4242,
            ..Default::default()
        };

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

        let role_bytes =
            crate::state_service::test_support::serialize_role_public_keys(&validators);

        let cache = PersistenceDataCache::new(false);
        let mut current_block_payload = vec![0u8; 36];
        current_block_payload[32..36].copy_from_slice(&4u32.to_le_bytes());
        cache
            .try_add(
                StorageKey::new(
                    LedgerContract::new().id(),
                    vec![neo_execution::native::ledger_contract::PREFIX_CURRENT_BLOCK],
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
        use neo_execution::NativeContract;
        use neo_primitives::codec::{BinaryWriter, MemoryReader, Serializable};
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
        let role_bytes = crate::state_service::test_support::serialize_role_public_keys(&[pt]);

        let cache = PersistenceDataCache::new(false);
        let mut current_block_payload = vec![0u8; 36];
        current_block_payload[32..36].copy_from_slice(&4u32.to_le_bytes());
        cache
            .try_add(
                StorageKey::new(
                    LedgerContract::new().id(),
                    vec![neo_execution::native::ledger_contract::PREFIX_CURRENT_BLOCK],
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
        use neo_execution::Contract;
        use neo_execution::{
            NativeContract, Role, ledger_contract::PREFIX_CURRENT_BLOCK,
            role_management::RoleManagement,
        };
        use neo_storage::persistence::PersistenceDataCache;
        use neo_storage::types::{StorageItem, StorageKey};
        use neo_vm::OpCode;

        let settings = ProtocolSettings {
            network: 0x42_4242,
            ..Default::default()
        };
        let kp = neo_wallets::KeyPair::generate().expect("kp");
        let pt = kp.get_public_key_point().expect("pt");
        let redeem = Contract::create_multi_sig_redeem_script(1, std::slice::from_ref(&pt));
        let role_bytes = crate::state_service::test_support::serialize_role_public_keys(&[pt]);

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

    #[test]
    fn verify_honors_two_gas_budget_without_1_5_gas_cap_and_vm_fallback() {
        use neo_execution::Contract;
        use neo_execution::{
            NativeContract, Role, ledger_contract::PREFIX_CURRENT_BLOCK,
            policy_contract::PolicyContract, role_management::RoleManagement,
        };
        use neo_storage::persistence::PersistenceDataCache;
        use neo_storage::types::{StorageItem, StorageKey};
        use neo_vm::OpCode;

        let settings = ProtocolSettings {
            network: 0x51_5151,
            ..Default::default()
        };
        let kp = neo_wallets::KeyPair::generate().expect("kp");
        let pt = kp.get_public_key_point().expect("pt");
        let redeem = Contract::create_multi_sig_redeem_script(1, std::slice::from_ref(&pt));
        let role_bytes = crate::state_service::test_support::serialize_role_public_keys(&[pt]);

        let seed_cache = |exec_fee_factor_with_decimals: Option<u32>| -> PersistenceDataCache {
            let cache = PersistenceDataCache::new(false);
            let mut current_block_payload = vec![0u8; 36];
            current_block_payload[32..36].copy_from_slice(&3u32.to_le_bytes());
            cache
                .try_add(
                    StorageKey::new(LedgerContract::new().id(), vec![PREFIX_CURRENT_BLOCK]),
                    StorageItem::from_bytes(current_block_payload),
                )
                .expect("seed current block");
            let mut role_key = vec![Role::StateValidator as u8];
            role_key.extend_from_slice(&0u32.to_be_bytes());
            cache
                .try_add(
                    StorageKey::new(RoleManagement::new().id(), role_key),
                    StorageItem::from_bytes(role_bytes.clone()),
                )
                .expect("seed validator");
            if let Some(factor) = exec_fee_factor_with_decimals {
                // Prefix 18 = PolicyContract PREFIX_EXEC_FEE_FACTOR (stored with FEE_FACTOR
                // decimals once HF_Faun is active at height 0 in ProtocolSettings::default()).
                let mut factor_bytes = factor.to_le_bytes().to_vec();
                while factor_bytes.len() > 1 && factor_bytes.last() == Some(&0) {
                    factor_bytes.pop();
                }
                if factor_bytes.last().is_some_and(|b| b & 0x80 != 0) {
                    factor_bytes.push(0);
                }
                cache
                    .try_add(
                        StorageKey::new(PolicyContract::new().id(), vec![18]),
                        StorageItem::from_bytes(factor_bytes),
                    )
                    .expect("seed exec fee factor");
            }
            cache
        };

        let mut root = StateRoot::new_current(4, root_one());
        let hash = StateRoot::hash(&mut root);
        let mut sign_data = Vec::with_capacity(4 + 32);
        sign_data.extend_from_slice(&settings.network.to_le_bytes());
        sign_data.extend_from_slice(&hash.to_array());
        let sig = kp.sign(&sign_data).expect("sign");

        // 1. Non-canonical invocation script (leading NOP) succeeds via VM fallback.
        let mut nop_inv = vec![
            OpCode::NOP.byte(),
            OpCode::PUSHDATA1.byte(),
            sig.len() as u8,
        ];
        nop_inv.extend_from_slice(&sig);
        root.witness = Some(Witness::new_with_scripts(nop_inv, redeem.clone()));
        assert!(
            root.verify(&settings, &seed_cache(None)),
            "VM fallback must verify valid non-canonical invocation scripts within 2 GAS"
        );

        // 2. Canonical invocation script with exec_fee_factor pushing 1-of-1 multi-sig
        //    cost above 1.5 GAS (MaxVerificationGas) yet <= 2.0 GAS must SUCCEED
        //    (C# PR #1147 `capGas: false`).
        let mut inv = vec![OpCode::PUSHDATA1.byte(), sig.len() as u8];
        inv.extend_from_slice(&sig);
        root.witness = Some(Witness::new_with_scripts(inv, redeem));

        // Compute the cost at 1x raw exec_fee_factor (scaled by FEE_FACTOR decimals
        // as returned by `get_exec_fee_factor_with_decimals_snapshot`), then pick two
        // policy factors: one landing strictly in (1.5 GAS, 2.0 GAS] (valid under
        // C# PR #1147 `capGas: false`) and one strictly above 2.0 GAS (must reject).
        let (params, _) = Helper::parse_multi_sig_contract_full(
            root.witness.as_ref().unwrap().verification_script(),
        )
        .expect("multi-sig params");
        let cost_per_factor =
            Helper::multi_signature_contract_cost(&settings, 4, FEE_FACTOR, &params);
        let factor_between_1_5_and_2 =
            (((1_7500_0000i64 / cost_per_factor).max(1)) * FEE_FACTOR) as u32;
        let factor_over_2 = (((2_1000_0000i64 / cost_per_factor) + 1) * FEE_FACTOR) as u32;
        let cost_between = Helper::multi_signature_contract_cost(
            &settings,
            4,
            i64::from(factor_between_1_5_and_2),
            &params,
        );
        let cost_over =
            Helper::multi_signature_contract_cost(&settings, 4, i64::from(factor_over_2), &params);
        assert!(cost_between > 1_5000_0000 && cost_between <= STATE_ROOT_VERIFICATION_GAS);
        assert!(cost_over > STATE_ROOT_VERIFICATION_GAS);

        assert!(
            root.verify(&settings, &seed_cache(Some(factor_between_1_5_and_2))),
            "StateRoot.Verify must honor full 2 GAS budget (capGas: false)"
        );
        assert!(
            !root.verify(&settings, &seed_cache(Some(factor_over_2))),
            "StateRoot.Verify must reject witnesses exceeding 2 GAS"
        );
    }
}
