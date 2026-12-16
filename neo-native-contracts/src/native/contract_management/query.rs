//!
//! query.rs - Query methods for ContractManagement
//!
//! Migrated from `neo-core/src/smart_contract/native/contract_management/query.rs`.
//! `crate::persistence::*` → `neo_storage::persistence::*`,
//! `crate::smart_contract::StorageItem` → `neo_storage::StorageItem`,
//! `crate::smart_contract::find_options::FindOptions` → `neo_primitives::FindOptions`,
//! `crate::smart_contract::iterators::*` → `neo_smart_contract::iterators::*`.
//!

use super::*;
use neo_primitives::{ContractBasicMethod, ContractParameterType, FindOptions};
use neo_smart_contract::iterators::storage_iterator::StorageIterator;
use neo_smart_contract::manifest::contract_method_descriptor::ContractMethodDescriptor;
use neo_storage::persistence::{ReadOnlyStoreGeneric, SeekDirection};
use std::collections::HashMap;

impl ContractManagement {
    /// Gets a contract by hash
    pub fn get_contract(&self, hash: &UInt160) -> Result<Option<ContractState>> {
        let storage = self.storage.read();

        Ok(storage.contracts.get(hash).cloned())
    }

    /// Gets a contract by hash using the provided snapshot cache (matches C# snapshot lookup).
    pub fn get_contract_from_snapshot(
        snapshot: &PersistenceDataCache,
        hash: &UInt160,
    ) -> Result<Option<ContractState>> {
        let storage_key = StorageKey::new(Self::ID, Self::contract_storage_key(hash));
        let Some(item) = snapshot.get(&storage_key) else {
            return Ok(None);
        };

        let bytes = item.value_bytes();
        if bytes.is_empty() {
            return Ok(None);
        }

        let contract = Self::deserialize_contract_state(&bytes)?;
        Ok(Some(contract))
    }

    /// Gets only the `id` of a deployed contract record.
    ///
    /// Mirrors C# v3.11.2 `ContractManagement.GetContractId`, which exists so
    /// callers that only need the ID (e.g. the `TemporaryStorage` contract) do
    /// not pay for NEF checksum verification and manifest parsing.
    pub fn get_contract_id(snapshot: &PersistenceDataCache, hash: &UInt160) -> Result<Option<i32>> {
        let storage_key = StorageKey::new(Self::ID, Self::contract_storage_key(hash));
        let Some(item) = snapshot.get(&storage_key) else {
            return Ok(None);
        };
        let bytes = item.value_bytes();
        if bytes.is_empty() {
            return Ok(None);
        }
        if let Ok(StackValue::Array(fields) | StackValue::Struct(fields)) =
            BinarySerializer::deserialize_stack_value(&bytes)
            && let Some(id_field) = fields.first()
        {
            return Ok(id_field.to_bigint().and_then(|v| v.to_i32()));
        }
        if bytes.len() < 4 {
            return Ok(None);
        }
        Ok(Some(i32::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3],
        ])))
    }

    /// Gets the `(id, update_counter)` pair of a deployed contract record in a single read.
    pub fn get_contract_id_and_update_counter_from_snapshot(
        snapshot: &PersistenceDataCache,
        hash: &UInt160,
    ) -> Result<Option<(i32, u16)>> {
        let storage_key = StorageKey::new(Self::ID, Self::contract_storage_key(hash));
        let Some(item) = snapshot.get(&storage_key) else {
            return Ok(None);
        };
        let bytes = item.value_bytes();
        if bytes.is_empty() {
            return Ok(None);
        }
        if let Ok(StackValue::Array(fields) | StackValue::Struct(fields)) =
            BinarySerializer::deserialize_stack_value(&bytes)
            && let (Some(id), Some(counter)) = (
                fields
                    .first()
                    .and_then(|v| v.to_bigint())
                    .and_then(|v| v.to_i32()),
                fields
                    .get(1)
                    .and_then(|v| v.to_bigint())
                    .and_then(|v| v.to_u16()),
            )
        {
            return Ok(Some((id, counter)));
        }
        if bytes.len() < 6 {
            return Ok(None);
        }
        Ok(Some((
            i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            u16::from_le_bytes([bytes[4], bytes[5]]),
        )))
    }

    /// Gets only the `update_counter` of a deployed contract record.
    ///
    /// Canonical Neo N3 records store `ContractState` via `BinarySerializer`
    /// (`Struct[id, update_counter, hash, nef, manifest]`); legacy test
    /// snapshots may also store raw `Serializable` bytes (`id: i32` +
    /// `update_counter: u16` at bytes 4..6). Decodes `BinarySerializer` first
    /// to avoid parsing NEF checksums or manifests, falling back to raw bytes
    /// only when the payload is not a serialized stack `Struct`.
    pub fn get_contract_update_counter_from_snapshot(
        snapshot: &PersistenceDataCache,
        hash: &UInt160,
    ) -> Result<Option<u16>> {
        Ok(
            Self::get_contract_id_and_update_counter_from_snapshot(snapshot, hash)?
                .map(|(_, counter)| counter),
        )
    }

    /// Gets a contract by ID directly from the snapshot (single key lookup).
    pub fn get_contract_by_id_from_snapshot(
        snapshot: &PersistenceDataCache,
        id: i32,
    ) -> Result<Option<ContractState>> {
        let storage_key = StorageKey::new(Self::ID, Self::contract_id_storage_key(id));
        let Some(item) = snapshot.get(&storage_key) else {
            return Ok(None);
        };
        let hash = UInt160::from_bytes(&item.value_bytes())
            .map_err(|e| Error::invalid_data(format!("Invalid contract hash by id: {e}")))?;
        Self::get_contract_from_snapshot(snapshot, &hash)
    }

    /// Gets the contract from the provided store cache (including persisted storage).
    pub fn get_contract_from_store_cache(
        store_cache: &StoreCache,
        hash: &UInt160,
    ) -> Result<Option<ContractState>> {
        let storage_key = StorageKey::new(Self::ID, Self::contract_storage_key(hash));
        let Some(item) = store_cache.get(&storage_key) else {
            return Ok(None);
        };

        let bytes = item.value_bytes();
        if bytes.is_empty() {
            return Ok(None);
        }

        let contract = Self::deserialize_contract_state(&bytes)?;
        Ok(Some(contract))
    }

    /// Gets a contract by ID from the provided store cache.
    pub fn get_contract_by_id_from_store_cache(
        store_cache: &StoreCache,
        id: i32,
    ) -> Result<Option<ContractState>> {
        let Some(hash) = Self::get_contract_hash_by_id_from_store_cache(store_cache, id)? else {
            return Ok(None);
        };
        Self::get_contract_from_store_cache(store_cache, &hash)
    }

    /// Gets a contract by ID
    pub fn get_contract_by_id(&self, id: i32) -> Result<Option<ContractState>> {
        let storage = self.storage.read();

        if let Some(hash) = storage.contract_ids.get(&id) {
            Ok(storage.contracts.get(hash).cloned())
        } else {
            Ok(None)
        }
    }

    fn get_contract_hash_by_id_from_store_cache(
        store_cache: &StoreCache,
        id: i32,
    ) -> Result<Option<UInt160>> {
        let storage_key = StorageKey::new(Self::ID, Self::contract_id_storage_key(id));
        let Some(item) = store_cache.get(&storage_key) else {
            return Ok(None);
        };

        let bytes = item.value_bytes();
        if bytes.is_empty() {
            return Ok(None);
        }

        let hash = UInt160::from_bytes(&bytes)
            .map_err(|e| Error::invalid_data(format!("Invalid contract hash bytes: {e}")))?;
        Ok(Some(hash))
    }

    /// Checks if a contract has a specific method
    pub fn has_method(&self, hash: &UInt160, method: &str, parameter_count: i32) -> Result<bool> {
        let storage = self.storage.read();

        if let Some(contract) = storage.contracts.get(hash) {
            if parameter_count < -1 || parameter_count > u16::MAX as i32 {
                return Err(Error::invalid_argument(
                    "Parameter count is out of range".to_string(),
                ));
            }
            let mut abi = contract.manifest.abi.clone();
            Ok(abi.get_method(method, parameter_count).is_some())
        } else {
            Ok(false)
        }
    }

    /// Checks if a contract has a specific method using the provided snapshot cache.
    pub fn has_method_from_snapshot(
        &self,
        snapshot: &PersistenceDataCache,
        hash: &UInt160,
        method: &str,
        parameter_count: i32,
    ) -> Result<bool> {
        let Some(contract) = Self::get_contract_from_snapshot(snapshot, hash)? else {
            return Ok(false);
        };
        if parameter_count < -1 || parameter_count > u16::MAX as i32 {
            return Err(Error::invalid_argument(
                "Parameter count is out of range".to_string(),
            ));
        }
        Ok(contract.manifest.abi.has_method(method, parameter_count))
    }

    /// Gets all contract hashes
    pub fn get_contract_hashes(&self) -> Result<Vec<UInt160>> {
        let storage = self.storage.read();
        let mut ids: Vec<_> = storage
            .contract_ids
            .iter()
            .filter_map(|(id, hash)| (*id >= 0).then_some((*id, *hash)))
            .collect();
        ids.sort_by_key(|(id, _)| *id);
        Ok(ids.into_iter().map(|(_, hash)| hash).collect())
    }

    /// Registers a storage iterator over all deployed contract hashes with the engine
    /// and returns the iterator id (C# ContractManagement contract-hash iterator).
    pub fn get_contract_hashes_iterator(&self, engine: &mut ApplicationEngine) -> Result<u32> {
        let context = engine.get_native_storage_context(&self.hash)?;
        let iterator = StorageIterator::new_lazy_mapped(
            engine.snapshot_cache().clone(),
            context.id,
            vec![PREFIX_CONTRACT_HASH],
            1,
            SeekDirection::Forward,
            FindOptions::RemovePrefix,
            |key, item| {
                let suffix = key.suffix();
                if suffix.len() < 1 + 4 {
                    return Ok(None);
                }
                let mut id_bytes = [0u8; 4];
                id_bytes.copy_from_slice(&suffix[1..5]);
                if i32::from_be_bytes(id_bytes) >= 0 {
                    Ok(Some((key, item)))
                } else {
                    Ok(None)
                }
            },
        );
        let iterator_id = engine.store_storage_iterator(iterator).native_err()?;
        Ok(iterator_id)
    }

    /// Checks whether a contract exists in the provided snapshot cache.
    pub fn is_contract(snapshot: &PersistenceDataCache, hash: &UInt160) -> Result<bool> {
        let key = StorageKey::new(Self::ID, Self::contract_storage_key(hash));
        Ok(snapshot.contains(&key))
    }

    /// Lists all non-native contracts from the snapshot cache.
    pub fn list_contracts(snapshot: &PersistenceDataCache) -> Result<Vec<ContractState>> {
        let prefix = StorageKey::new(Self::ID, vec![PREFIX_CONTRACT]);
        let mut contracts = Vec::<ContractState>::new();
        for (_, item) in snapshot.find(Some(&prefix), SeekDirection::Forward) {
            let bytes = item.value_bytes();
            let contract = Self::deserialize_contract_state(&bytes)?;
            if contract.id >= 0 {
                contracts.push(contract);
            }
        }
        contracts.sort_by_key(|contract| contract.id);
        Ok(contracts)
    }

    /// Validates persisted non-native contract metadata loaded from snapshot storage.
    ///
    /// This fails fast when storage is corrupted (for example, duplicate non-native IDs
    /// mapped to different contract hashes), preventing late runtime faults during block sync.
    pub fn validate_snapshot_integrity(snapshot: &PersistenceDataCache) -> Result<()> {
        let contracts = Self::list_contracts(snapshot)?;
        let mut ids = HashMap::<i32, UInt160>::with_capacity(contracts.len());

        for contract in contracts {
            if let Some(existing) = ids.insert(contract.id, contract.hash)
                && existing != contract.hash
            {
                return Err(Error::invalid_data(format!(
                    "corrupted ContractManagement state: duplicate non-native contract id {} for hashes {} and {}",
                    contract.id,
                    existing.to_hex_string(),
                    contract.hash.to_hex_string()
                )));
            }
        }

        Ok(())
    }

    /// Gets the minimum deployment fee
    pub fn get_minimum_deployment_fee(&self) -> Result<i64> {
        let storage = self.storage.read();

        Ok(storage.minimum_deployment_fee)
    }

    /// Gets the minimum deployment fee from the provided snapshot cache,
    /// defaulting to `DEFAULT_MINIMUM_DEPLOYMENT_FEE` when uninitialized.
    ///
    /// Matches C# `(long)(BigInteger)snapshot[Prefix_MinimumDeploymentFee]`:
    /// faults when the persisted integer overflows `i64`.
    pub fn get_minimum_deployment_fee_from_snapshot(
        &self,
        snapshot: &PersistenceDataCache,
    ) -> Result<i64> {
        let key = StorageKey::new(Self::ID, Self::minimum_deployment_fee_key());
        if let Some(item) = snapshot.get(&key) {
            let value = item.value_bytes();
            let fee = BigInt::from_signed_bytes_le(&value);
            return fee.to_i64().ok_or_else(|| {
                Error::invalid_operation("Minimum deployment fee overflow".to_string())
            });
        }
        Ok(DEFAULT_MINIMUM_DEPLOYMENT_FEE)
    }

    /// Sets the minimum deployment fee (committee only), accepting arbitrary
    /// non-negative `BigInt` values matching C# `SetMinimumDeploymentFee(BigInteger)`.
    pub fn set_minimum_deployment_fee_bigint(
        &self,
        engine: &mut ApplicationEngine,
        value: &BigInt,
    ) -> Result<()> {
        if value.sign() == num_bigint::Sign::Minus {
            return Err(Error::invalid_argument(
                "Deployment fee cannot be negative".to_string(),
            ));
        }

        // Check committee permission
        if !engine.check_committee_witness()? {
            return Err(Error::invalid_operation(
                "Committee witness required".to_string(),
            ));
        }

        let min_fee_bytes = encode_bigint(value);
        let context = engine.get_native_storage_context(&self.hash)?;
        engine.put_storage_item(
            &context,
            &Self::minimum_deployment_fee_key(),
            &min_fee_bytes,
        )?;

        Ok(())
    }

    /// Sets the minimum deployment fee (committee only)
    pub fn set_minimum_deployment_fee(
        &self,
        engine: &mut ApplicationEngine,
        value: i64,
    ) -> Result<()> {
        self.set_minimum_deployment_fee_bigint(engine, &BigInt::from(value))
    }
}

/// The parameterless `verify` method of a deployed contract, resolved for
/// witness verification (the empty-verification-script path).
#[derive(Debug)]
pub struct ContractVerifyMethod {
    /// The deployed contract state.
    pub contract: ContractState,
    /// The `verify` method descriptor.
    pub method: ContractMethodDescriptor,
}

/// Why a contract's parameterless `verify` method could not be resolved.
#[derive(Debug)]
#[non_exhaustive]
pub enum VerifyMethodError {
    /// The persisted contract record could not be read.
    Lookup(Error),
    /// No contract is deployed at the hash.
    ContractNotFound(UInt160),
    /// The deployed contract has no parameterless `verify` method.
    NoVerifyMethod(UInt160),
    /// The `verify` method does not return `Boolean`.
    NotBoolean(UInt160, ContractParameterType),
}

impl std::fmt::Display for VerifyMethodError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Lookup(error) => write!(f, "contract lookup failed: {error}"),
            Self::ContractNotFound(hash) => write!(f, "no contract is deployed at {hash}"),
            Self::NoVerifyMethod(hash) => {
                write!(f, "contract {hash} has no parameterless verify method")
            }
            Self::NotBoolean(hash, return_type) => {
                write!(
                    f,
                    "verify method of contract {hash} returns {return_type:?}, not Boolean"
                )
            }
        }
    }
}

impl std::error::Error for VerifyMethodError {}

impl ContractManagement {
    /// Resolves the deployed contract at `hash` and its parameterless
    /// `verify` method.
    ///
    /// One owner for the empty-verification-script witness path: the
    /// contract must be deployed and expose a `verify` method with
    /// [`ContractBasicMethod::VERIFY_P_COUNT`] parameters that returns
    /// [`ContractParameterType::Boolean`]. Callers map the typed failure
    /// onto their own error surface.
    pub fn resolve_verify_method(
        snapshot: &PersistenceDataCache,
        hash: &UInt160,
    ) -> std::result::Result<ContractVerifyMethod, VerifyMethodError> {
        let Some(mut contract) =
            Self::get_contract_from_snapshot(snapshot, hash).map_err(VerifyMethodError::Lookup)?
        else {
            return Err(VerifyMethodError::ContractNotFound(*hash));
        };
        let method = contract
            .manifest
            .abi
            .get_method(
                ContractBasicMethod::VERIFY,
                ContractBasicMethod::VERIFY_P_COUNT,
            )
            .cloned()
            .ok_or(VerifyMethodError::NoVerifyMethod(*hash))?;
        if method.return_type != ContractParameterType::Boolean {
            return Err(VerifyMethodError::NotBoolean(*hash, method.return_type));
        }
        Ok(ContractVerifyMethod { contract, method })
    }
}
