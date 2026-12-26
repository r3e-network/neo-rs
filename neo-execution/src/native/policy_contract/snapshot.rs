//!
//! snapshot.rs - Snapshot reading methods for PolicyContract
//!
//! Migrated from `neo-core/src/smart_contract/native/policy_contract/snapshot.rs`.
//!
//! Import adaptation:
//! - `crate::smart_contract::application_engine::FEE_FACTOR` → `crate::application_engine::FEE_FACTOR`
//! - `crate::persistence::seek_direction::SeekDirection` → `neo_storage::persistence::seek_direction::SeekDirection`
//! - `crate::persistence::PersistenceDataCache` → `neo_storage::persistence::PersistenceDataCache`
//! - `crate::smart_contract::native::ContractManagement` → `crate::native::ContractManagement`

use super::*;
use neo_storage::persistence::StoreSnapshot;

impl PolicyContract {
    fn rpc_policy_u32(
        snapshot: &dyn StoreSnapshot,
        key: StorageKey,
        default: u32,
        method: &str,
    ) -> Result<u32> {
        let value = key.with_serialized_bytes(|raw| {
            snapshot.with_raw_value(raw, super::helpers::decode_signed_le_u32)
        });
        match value {
            None => Ok(default),
            Some(Some(n)) => Ok(n),
            Some(None) => Err(Error::native_contract(format!(
                "Invalid Policy value for {method}"
            ))),
        }
    }

    /// The token tracker and its RPC queries need the pending view's interval.
    /// A missing record uses the configured default. A malformed record returns None.
    pub fn rpc_milliseconds_per_block_cache(
        snapshot: &neo_storage::persistence::PersistenceDataCache,
        settings: &ProtocolSettings,
    ) -> Option<u32> {
        snapshot
            .with_value_bytes(
                &Self::milliseconds_per_block_key(),
                super::helpers::decode_signed_le_u32,
            )
            .unwrap_or(Some(settings.milliseconds_per_block))
    }

    /// RPC simulation needs only the temporary transaction's validity increment
    /// and the dummy block interval. An unrelated traceability row is irrelevant.
    pub fn rpc_invocation_parameters_snapshot(
        snapshot: &dyn StoreSnapshot,
        settings: &ProtocolSettings,
    ) -> Result<(u32, u32)> {
        let read = |key, default| Self::rpc_policy_u32(snapshot, key, default, "invoke");
        Ok((
            read(
                Self::max_valid_until_block_increment_key(),
                settings.max_valid_until_block_increment,
            )?,
            read(
                Self::milliseconds_per_block_key(),
                settings.milliseconds_per_block,
            )?,
        ))
    }

    /// RPC-only projection for getversion. Like Neo v3.11.6 (#4815), read each
    /// value directly and use its configured default only when the row is absent.
    pub fn rpc_version_parameters_snapshot(
        snapshot: &dyn StoreSnapshot,
        settings: &ProtocolSettings,
    ) -> Result<(u32, u32, u32)> {
        let read = |key, default| Self::rpc_policy_u32(snapshot, key, default, "getversion");
        Ok((
            read(
                Self::milliseconds_per_block_key(),
                settings.milliseconds_per_block,
            )?,
            read(
                Self::max_traceable_blocks_key(),
                settings.max_traceable_blocks,
            )?,
            read(
                Self::max_valid_until_block_increment_key(),
                settings.max_valid_until_block_increment,
            )?,
        ))
    }

    /// Reads the MaxTraceableBlocks value directly from storage.
    pub fn get_max_traceable_blocks_snapshot<S>(snapshot: &S) -> Option<u32>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let key = Self::max_traceable_blocks_key();
        snapshot
            .try_get(&key)
            .and_then(|item| super::helpers::decode_signed_le_u32(&item.value_bytes()))
    }

    /// Reads the MillisecondsPerBlock value directly from storage.
    pub fn get_milliseconds_per_block_snapshot<S>(snapshot: &S) -> Option<u32>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let key = Self::milliseconds_per_block_key();
        snapshot
            .try_get(&key)
            .and_then(|item| super::helpers::decode_signed_le_u32(&item.value_bytes()))
    }

    /// Reads FeePerByte from a snapshot, falling back to defaults if not configured.
    pub fn get_fee_per_byte_snapshot<S>(&self, snapshot: &S) -> Result<i64>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let key = Self::fee_per_byte_key();
        match snapshot.try_get(&key) {
            Some(item) => super::helpers::decode_signed_le_i64(&item.value_bytes())
                .ok_or_else(|| Error::native_contract("FeePerByte exceeds i64 capacity")),
            None => Ok(Self::DEFAULT_FEE_PER_BYTE as i64),
        }
    }

    /// Reads ExecFeeFactor from a snapshot, falling back to defaults if not configured.
    pub fn get_exec_fee_factor_snapshot<S>(
        &self,
        snapshot: &S,
        settings: &ProtocolSettings,
        block_height: u32,
    ) -> Result<u32>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let key = Self::exec_fee_factor_key();
        match snapshot.try_get(&key) {
            Some(item) => {
                let value = super::helpers::decode_signed_le_u64(&item.value_bytes())
                    .ok_or_else(|| Error::native_contract("ExecFeeFactor exceeds u64 capacity"))?;
                let unscaled = if settings.is_hardfork_enabled(Hardfork::HfFaun, block_height) {
                    value / (crate::application_engine::FEE_FACTOR as u64)
                } else {
                    value
                };
                u32::try_from(unscaled)
                    .map_err(|_| Error::native_contract("ExecFeeFactor exceeds u32 capacity"))
            }
            None => Ok(Self::DEFAULT_EXEC_FEE_FACTOR),
        }
    }

    /// Reads ExecFeeFactor with the full decimals applied
    /// (C# `Policy.GetExecFeeFactorWithDecimals`, v3.11.2).
    ///
    /// Rust stores the policy factor pre-multiplied by `FEE_FACTOR` once Faun
    /// is active, so the raw getter always returns the human-readable value;
    /// multiplying by `FEE_FACTOR` restores the engine decimal form at every
    /// hardfork height.
    pub fn get_exec_fee_factor_with_decimals_snapshot<S>(
        &self,
        snapshot: &S,
        settings: &ProtocolSettings,
        block_height: u32,
    ) -> Result<i64>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let fee_factor = crate::application_engine::FEE_FACTOR;
        let key = Self::exec_fee_factor_key();
        match snapshot.try_get(&key) {
            Some(item) => {
                let value = super::helpers::decode_signed_le_u64(&item.value_bytes())
                    .and_then(|v| i64::try_from(v).ok())
                    .ok_or_else(|| Error::native_contract("ExecFeeFactor exceeds i64 capacity"))?;
                if settings.is_hardfork_enabled(Hardfork::HfFaun, block_height) {
                    Ok(value)
                } else {
                    value
                        .checked_mul(fee_factor)
                        .ok_or_else(|| Error::native_contract("Scaled ExecFeeFactor overflow"))
                }
            }
            None => Ok(i64::from(Self::DEFAULT_EXEC_FEE_FACTOR) * fee_factor),
        }
    }

    /// Reads the attribute fee for the given attribute type from the snapshot.
    pub fn get_attribute_fee_snapshot<S>(
        &self,
        snapshot: &S,
        attribute_type: TransactionAttributeType,
    ) -> Result<i64>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        self.get_attribute_fee_for_type(snapshot, attribute_type as u8)
    }

    /// Reads the attribute fee for the given attribute type (byte) from the snapshot.
    pub fn get_attribute_fee_for_type<S>(&self, snapshot: &S, attribute_type: u8) -> Result<i64>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let _ = TransactionAttributeType::from_byte(attribute_type).ok_or_else(|| {
            Error::invalid_operation(format!("Attribute type {attribute_type} is not supported."))
        })?;

        let key = Self::attribute_fee_key(attribute_type);
        match snapshot.try_get(&key) {
            Some(item) => super::helpers::decode_signed_le_i64(&item.value_bytes())
                .ok_or_else(|| Error::native_contract("AttributeFee exceeds i64 capacity")),
            None => Ok(Self::DEFAULT_ATTRIBUTE_FEE as i64),
        }
    }

    /// Reads MaxValidUntilBlockIncrement from storage, defaulting to protocol settings.
    pub fn get_max_valid_until_block_increment_snapshot<S>(
        &self,
        snapshot: &S,
        settings: &ProtocolSettings,
    ) -> Result<u32>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let key = Self::max_valid_until_block_increment_key();
        match snapshot.try_get(&key) {
            Some(item) => {
                super::helpers::decode_signed_le_u32(&item.value_bytes()).ok_or_else(|| {
                    Error::native_contract(
                        "MaxValidUntilBlockIncrement exceeds u32 capacity".to_string(),
                    )
                })
            }
            None => Ok(settings.max_valid_until_block_increment),
        }
    }

    /// Checks whether the provided account hash is blocked in the snapshot.
    pub fn is_blocked_snapshot<S>(&self, snapshot: &S, account: &UInt160) -> Result<bool>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        Ok(snapshot
            .try_get(&Self::blocked_account_key(account))
            .is_some())
    }

    /// Returns all blocked accounts in the current snapshot.
    pub fn blocked_accounts_snapshot<S>(&self, snapshot: &S) -> std::collections::HashSet<UInt160>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let mut blocked = std::collections::HashSet::new();
        let prefix = StorageKey::create(Self::ID, Self::PREFIX_BLOCKED_ACCOUNT);
        for (key, _) in snapshot.find(Some(&prefix), neo_storage::types::SeekDirection::Forward) {
            if key.id != Self::ID {
                continue;
            }
            let suffix = key.suffix();
            if suffix.first().copied() != Some(Self::PREFIX_BLOCKED_ACCOUNT) {
                continue;
            }
            if suffix.len() != 1 + ADDRESS_SIZE {
                continue;
            }
            if let Ok(account) = UInt160::from_bytes(&suffix[1..]) {
                blocked.insert(account);
            }
        }
        blocked
    }

    /// Loads the blocked accounts for candidate/committee scans with optional
    /// persistence profiling: returns `(blocked_accounts, blocked_ms, scan_started)`.
    pub fn blocked_accounts_profiled<S>(
        snapshot: &S,
    ) -> (
        std::collections::HashSet<UInt160>,
        f64,
        Option<std::time::Instant>,
    )
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let profiling = crate::env_flags::persist_profile_enabled();
        let blocked_started = profiling.then(std::time::Instant::now);
        let blocked_accounts = Self::new().blocked_accounts_snapshot(snapshot);
        let blocked_ms =
            blocked_started.map_or(0.0, |started| started.elapsed().as_secs_f64() * 1_000.0);
        (
            blocked_accounts,
            blocked_ms,
            profiling.then(std::time::Instant::now),
        )
    }

    /// Gets the fixed fee for a whitelisted contract method, if it exists.
    pub fn get_whitelisted_fee(
        &self,
        snapshot: &neo_storage::persistence::PersistenceDataCache,
        contract_hash: &UInt160,
        method: &str,
        arg_count: u32,
    ) -> Result<Option<i64>> {
        use crate::native::ContractManagement;

        // Retrieve the contract state
        let contract = ContractManagement::get_contract_from_snapshot(snapshot, contract_hash)?;

        if let Some(contract) = contract {
            // Find method descriptor
            let method_descriptor = contract
                .manifest
                .abi
                .get_method_ref(method, arg_count as usize);

            if let Some(descriptor) = method_descriptor {
                let key = Self::whitelist_fee_contract_key(contract_hash, descriptor.offset);

                // Check storage
                if let Some(item) = snapshot.try_get(&key) {
                    let bytes = item.value_bytes();
                    if bytes.is_empty() {
                        return Ok(None);
                    }

                    let whitelist = Self::deserialize_whitelisted_contract(&bytes)?;
                    return Ok(Some(whitelist.fixed_fee));
                }
            }
        }
        Ok(None)
    }

    /// Reads `(exec_fee_factor, storage_price)` from `snapshot` using the exact
    /// rules of `ApplicationEngine::refresh_policy_settings` when `height` is not
    /// the `HF_Faun` activation transition block. Returns `None` if a custom stored
    /// `exec_fee_factor` is zero or corrupt so callers can fall back canonically.
    pub fn get_fee_settings_snapshot<S>(
        &self,
        snapshot: &S,
        faun_enabled: bool,
    ) -> Option<(i64, u32)>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let fee_factor = crate::application_engine::FEE_FACTOR;
        let stored_exec = match snapshot.try_get(&Self::exec_fee_factor_key()) {
            Some(item) => Some(
                i64::try_from(super::helpers::decode_signed_le_u64(&item.value_bytes())?).ok()?,
            ),
            None => None,
        };
        let exec_fee_factor = if faun_enabled {
            match stored_exec {
                Some(0) => return None,
                Some(value) => value,
                None => i64::from(Self::DEFAULT_EXEC_FEE_FACTOR).checked_mul(fee_factor)?,
            }
        } else {
            match stored_exec {
                Some(0) => return None,
                Some(value) => value.checked_mul(fee_factor)?,
                None => i64::from(Self::DEFAULT_EXEC_FEE_FACTOR).checked_mul(fee_factor)?,
            }
        };
        let storage_price = match snapshot.try_get(&Self::storage_price_key()) {
            Some(item) => {
                let value = super::helpers::decode_signed_le_u32(&item.value_bytes())?;
                if value == 0 {
                    return None;
                }
                value
            }
            None => Self::DEFAULT_STORAGE_PRICE,
        };
        Some((exec_fee_factor, storage_price))
    }

    /// Returns `true` if `contract_hash` has any `PREFIX_WHITELISTED_FEE_CONTRACTS`
    /// storage entry in `snapshot`.
    pub fn is_contract_whitelisted_any_snapshot<S>(
        &self,
        snapshot: &S,
        contract_hash: &UInt160,
    ) -> bool
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let prefix = Self::whitelist_fee_contract_prefix_key(contract_hash);
        snapshot
            .find(Some(&prefix), neo_storage::types::SeekDirection::Forward)
            .next()
            .is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_storage::persistence::PersistenceDataCache;
    use std::collections::HashMap;

    #[test]
    fn get_exec_fee_factor_with_decimals_preserves_post_faun_pico_values() {
        let mut settings = ProtocolSettings::default_settings();
        settings.hardforks = HashMap::from([(Hardfork::HfFaun, 10)]);
        let policy = PolicyContract::new();

        for (stored, expected) in [(5_000u32, 5_000i64), (15_000u32, 15_000i64)] {
            let cache = PersistenceDataCache::new(false);
            cache.add(
                PolicyContract::exec_fee_factor_key(),
                StorageItem::from_bytes(BigInt::from(stored).to_signed_bytes_le()),
            );
            let decimals = policy
                .get_exec_fee_factor_with_decimals_snapshot(&cache, &settings, 10)
                .expect("post-Faun exec fee factor with decimals");
            assert_eq!(decimals, expected);
        }
    }
}
