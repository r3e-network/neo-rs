//!
//! query.rs - Query methods for ContractManagement
//!
//! Migrated from `neo-core/src/smart_contract/native/contract_management/query.rs`.
//! `crate::persistence::*` → `neo_storage::persistence::*`,
//! `crate::smart_contract::StorageItem` → `neo_storage::StorageItem`,
//! `crate::smart_contract::find_options::FindOptions` → `neo_primitives::FindOptions`,
//! `crate::smart_contract::iterators::*` → `crate::iterators::*`.
//!

use super::*;
use crate::iterators::storage_iterator::StorageIterator;
use crate::manifest::contract_method_descriptor::ContractMethodDescriptor;
use neo_primitives::{ContractBasicMethod, ContractParameterType, FindOptions};
use neo_storage::persistence::{ReadOnlyStoreGeneric, SeekDirection};
use std::collections::HashMap;

impl ContractManagement {
    /// Gets a contract by hash using the provided snapshot cache (matches C# snapshot lookup).
    pub fn get_contract_from_snapshot(
        snapshot: &PersistenceDataCache,
        hash: &UInt160,
    ) -> Result<Option<ContractState>> {
        let storage_key = Self::contract_key(hash);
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
        let storage_key = Self::contract_key(hash);
        let Some(item) = snapshot.get(&storage_key) else {
            return Ok(None);
        };
        let bytes = item.value_bytes();
        if bytes.is_empty() {
            return Ok(None);
        }
        if let Some((id, _)) = Self::decode_contract_id_and_counter_prefix(&bytes) {
            return Ok(Some(id));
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

    /// Extracts only the `id` from a raw serialized `ContractState` storage value
    /// without parsing NEF bytecode or JSON manifests.
    #[inline]
    pub fn decode_contract_id_from_state_bytes(bytes: &[u8]) -> Option<i32> {
        if bytes.is_empty() {
            return None;
        }
        if let Some((id, _)) = Self::decode_contract_id_and_counter_prefix(bytes) {
            return Some(id);
        }
        if let Ok(StackValue::Array(fields) | StackValue::Struct(fields)) =
            BinarySerializer::deserialize_stack_value(bytes)
            && fields.len() >= 5
            && let Some(id_field) = fields.first()
        {
            return id_field.to_bigint().and_then(|v| v.to_i32());
        }
        Self::deserialize_contract_state(bytes)
            .ok()
            .map(|contract| contract.id)
    }

    /// Reads `(id, update_counter)` from a NeoVM `BinarySerializer`-encoded
    /// `ContractState` struct (`0x41`/`0x40`, `count >= 5`, item0 = `id`,
    /// item1 = `update_counter`, item2 = 20-byte `hash`) without allocating or
    /// deserializing NEF/Manifest bytes.
    #[inline]
    fn decode_contract_id_and_counter_prefix(bytes: &[u8]) -> Option<(i32, u16)> {
        let (&tag, rest) = bytes.split_first()?;
        if tag != 0x41 && tag != 0x40 {
            return None;
        }
        let (&len_tag, rest) = rest.split_first()?;
        let (count, mut cursor) = match len_tag {
            0..=0xfc => (len_tag as usize, rest),
            0xfd if rest.len() >= 2 => {
                (u16::from_le_bytes([rest[0], rest[1]]) as usize, &rest[2..])
            }
            _ => return None,
        };
        if count < 5 {
            return None;
        }
        let read_small_int = |buf: &mut &[u8]| -> Option<i64> {
            let (&item_tag, tail) = buf.split_first()?;
            if item_tag != 0x21 {
                return None;
            }
            let (&int_len, tail) = tail.split_first()?;
            let len = int_len as usize;
            if len > 8 || tail.len() < len {
                return None;
            }
            let slice = &tail[..len];
            *buf = &tail[len..];
            if len == 0 {
                return Some(0);
            }
            let fill = if slice[len - 1] & 0x80 != 0 {
                0xff
            } else {
                0x00
            };
            let mut tmp = [fill; 8];
            tmp[..len].copy_from_slice(slice);
            Some(i64::from_le_bytes(tmp))
        };
        let id = i32::try_from(read_small_int(&mut cursor)?).ok()?;
        let counter = u16::try_from(read_small_int(&mut cursor)?).ok()?;
        // Verify field 2 (`hash`) starts with a 20-byte `ByteString` (`0x28, 20, <20 bytes>`)
        // followed by at least the remaining NEF + Manifest fields so truncated or
        // raw legacy `Serializable` payloads fall through to full decoding.
        if cursor.len() < 2 + 20 + 2 || cursor[0] != 0x28 || cursor[1] != 20 {
            return None;
        }
        Some((id, counter))
    }

    /// Gets the `(id, update_counter)` pair of a deployed contract record in a single read.
    pub fn get_contract_id_and_update_counter_from_snapshot(
        snapshot: &PersistenceDataCache,
        hash: &UInt160,
    ) -> Result<Option<(i32, u16)>> {
        let storage_key = Self::contract_key(hash);
        let Some(item) = snapshot.get(&storage_key) else {
            return Ok(None);
        };
        let bytes = item.value_bytes();
        if bytes.is_empty() {
            return Ok(None);
        }
        if let Some(pair) = Self::decode_contract_id_and_counter_prefix(&bytes) {
            return Ok(Some(pair));
        }
        if let Ok(StackValue::Array(fields) | StackValue::Struct(fields)) =
            BinarySerializer::deserialize_stack_value(&bytes)
            && let (Some(id), Some(counter)) = (
                fields
                    .first()
                    .and_then(neo_vm::StackValue::to_bigint)
                    .and_then(|v| v.to_i32()),
                fields
                    .get(1)
                    .and_then(neo_vm::StackValue::to_bigint)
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
        let storage_key = Self::contract_id_key(id);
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
        let storage_key = Self::contract_key(hash);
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

    fn get_contract_hash_by_id_from_store_cache(
        store_cache: &StoreCache,
        id: i32,
    ) -> Result<Option<UInt160>> {
        let storage_key = Self::contract_id_key(id);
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

    /// Registers a storage iterator over all deployed contract hashes with the engine
    /// and returns the iterator id (C# ContractManagement contract-hash iterator).
    pub fn get_contract_hashes_iterator(&self, engine: &mut ApplicationEngine) -> Result<u32> {
        let context = engine.get_native_storage_context(&self.hash)?;
        engine.promote_reads_for_storage_iterator();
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
        let key = Self::contract_key(hash);
        Ok(snapshot.contains(&key))
    }

    /// Lists all non-native contracts from the snapshot cache.
    pub fn list_contracts(snapshot: &PersistenceDataCache) -> Result<Vec<ContractState>> {
        let prefix = StorageKey::create(Self::ID, PREFIX_CONTRACT);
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

    /// Gets the minimum deployment fee from the provided snapshot cache,
    /// defaulting to `DEFAULT_MINIMUM_DEPLOYMENT_FEE` when uninitialized.
    ///
    /// Matches C# `(long)(BigInteger)snapshot[Prefix_MinimumDeploymentFee]`:
    /// faults when the persisted integer overflows `i64`.
    pub fn get_minimum_deployment_fee_from_snapshot(
        &self,
        snapshot: &PersistenceDataCache,
    ) -> Result<i64> {
        let key = StorageKey::create(Self::ID, PREFIX_MINIMUM_DEPLOYMENT_FEE);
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
        engine.put_storage_item(&context, &[PREFIX_MINIMUM_DEPLOYMENT_FEE], &min_fee_bytes)?;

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

#[cfg(test)]
mod prefix_decoder_tests {
    use super::*;

    #[test]
    fn decode_contract_id_and_counter_prefix_matches_binary_serializer() {
        for (id, counter) in [(0i32, 0u16), (1, 0), (42, 7), (123_456, 65_535), (-7, 3)] {
            let value = StackValue::Struct(vec![
                StackValue::Integer(i64::from(id)),
                StackValue::Integer(i64::from(counter)),
                StackValue::ByteString(vec![0xaa; 20]),
                StackValue::ByteString(vec![0xbb; 64]),
                StackValue::ByteString(vec![0xcc; 32]),
            ]);
            let encoded = BinarySerializer::serialize_stack_value(
                &value,
                &neo_vm::ExecutionEngineLimits::default(),
            )
            .expect("encode");
            assert_eq!(
                ContractManagement::decode_contract_id_and_counter_prefix(&encoded),
                Some((id, counter)),
                "id={id} counter={counter}"
            );
        }
    }
}
