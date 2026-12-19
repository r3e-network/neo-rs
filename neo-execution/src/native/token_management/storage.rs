//! TokenManagement storage codec and key layout.
//!
//! Migrated from `neo-core/src/smart_contract/native/token_management/storage.rs`.
//!
//! Import adaptation:
//! - `crate::UInt160` -> `neo_primitives::UInt160`
//! - `crate::error::{CoreError, CoreResult, ToNativeError}`
//!   -> `crate::error::{CoreError, CoreResult, ToNativeError}`
//! - `crate::persistence::read_only_store::ReadOnlyStoreGeneric`
//!   -> `neo_storage::persistence::read_only_store::ReadOnlyStoreGeneric`
//! - `crate::smart_contract::StorageKey` -> `neo_storage::StorageKey`
//! - `crate::smart_contract::application_engine::ApplicationEngine`
//!   -> `crate::application_engine::ApplicationEngine`
//! - `crate::smart_contract::binary_serializer::BinarySerializer`
//!   -> `neo_vm::BinarySerializer`
//! - `crate::smart_contract::native::helpers::serialize_stack_value_native`
//!   -> `crate::native::helpers::serialize_stack_value_native`
//! - `crate::smart_contract::storage_context::StorageContext`
//!   -> `crate::storage_context::StorageContext`

use super::{
    AccountState, ID, NFTState, PREFIX_ACCOUNT_STATE, PREFIX_NFT_STATE, PREFIX_TOKEN_STATE,
    TokenManagement, TokenState,
};
use crate::application_engine::ApplicationEngine;
use crate::error::{CoreError, CoreResult, ToNativeError};
use crate::native::helpers::serialize_stack_value_native;
use crate::storage_context::StorageContext;
use neo_primitives::UInt160;
use neo_storage::StorageKey;
use neo_storage::persistence::read_only_store::ReadOnlyStoreGeneric;
use neo_vm::BinarySerializer;
use neo_vm::ExecutionEngineLimits;
use neo_vm::StackValue;
use num_bigint::BigInt;
use num_traits::{Signed, Zero};

impl TokenManagement {
    pub(super) fn deserialize_storage_stack_value(data: &[u8]) -> Result<StackValue, String> {
        let limits = ExecutionEngineLimits::default();
        BinarySerializer::deserialize_stack_value_with_limits(
            data,
            limits.max_item_size as usize,
            limits.max_stack_size as usize,
        )
    }

    pub(super) fn serialize_storage_stack_value(value: &StackValue) -> Result<Vec<u8>, String> {
        BinarySerializer::serialize_stack_value(value, &ExecutionEngineLimits::default())
    }

    pub(super) fn token_state_key(asset_id: &UInt160) -> StorageKey {
        StorageKey::create_with_uint160(ID, PREFIX_TOKEN_STATE, asset_id)
    }

    #[inline]
    pub(super) fn token_state_key_suffix(
        asset_id: &UInt160,
    ) -> [u8; 1 + neo_primitives::UINT160_SIZE] {
        let mut buf = [0u8; 1 + neo_primitives::UINT160_SIZE];
        buf[0] = PREFIX_TOKEN_STATE;
        buf[1..].copy_from_slice(&asset_id.to_bytes());
        buf
    }

    #[inline]
    pub(super) fn account_state_key_suffix(
        account: &UInt160,
        asset_id: &UInt160,
    ) -> [u8; 1 + neo_primitives::UINT160_SIZE * 2] {
        let mut buf = [0u8; 1 + neo_primitives::UINT160_SIZE * 2];
        buf[0] = PREFIX_ACCOUNT_STATE;
        buf[1..1 + neo_primitives::UINT160_SIZE].copy_from_slice(&account.to_bytes());
        buf[1 + neo_primitives::UINT160_SIZE..].copy_from_slice(&asset_id.to_bytes());
        buf
    }

    pub(super) fn account_state_key(account: &UInt160, asset_id: &UInt160) -> StorageKey {
        StorageKey::from_slice(ID, &Self::account_state_key_suffix(account, asset_id))
    }

    #[inline]
    pub(super) fn nft_state_key_suffix(nft_id: &UInt160) -> [u8; 1 + neo_primitives::UINT160_SIZE] {
        let mut buf = [0u8; 1 + neo_primitives::UINT160_SIZE];
        buf[0] = PREFIX_NFT_STATE;
        buf[1..].copy_from_slice(&nft_id.to_bytes());
        buf
    }

    pub(super) fn put_token_state(
        &self,
        context: &StorageContext,
        engine: &mut ApplicationEngine,
        asset_id: &UInt160,
        state: &TokenState,
    ) -> CoreResult<()> {
        self.put_stack_value(
            context,
            engine,
            &Self::token_state_key_suffix(asset_id),
            &state.to_stack_value(),
        )
    }

    pub(super) fn put_nft_state(
        &self,
        context: &StorageContext,
        engine: &mut ApplicationEngine,
        nft_id: &UInt160,
        state: &NFTState,
    ) -> CoreResult<()> {
        self.put_stack_value(
            context,
            engine,
            &Self::nft_state_key_suffix(nft_id),
            &state.to_stack_value(),
        )
    }

    fn put_stack_value(
        &self,
        context: &StorageContext,
        engine: &mut ApplicationEngine,
        key_suffix: &[u8],
        value: &StackValue,
    ) -> CoreResult<()> {
        let bytes = serialize_stack_value_native(value)?;
        engine.put_storage_item(context, key_suffix, &bytes)
    }

    pub(super) fn get_token_state(
        &self,
        engine: &ApplicationEngine,
        asset_id: &UInt160,
    ) -> CoreResult<Option<TokenState>> {
        let snapshot = engine.snapshot_cache();
        let key = Self::token_state_key(asset_id);
        let Some(item) = snapshot.as_ref().try_get(&key) else {
            return Ok(None);
        };
        let bytes = item.value_bytes();
        if bytes.is_empty() {
            return Ok(None);
        }
        let stack_value = Self::deserialize_storage_stack_value(&bytes).native_err()?;
        let mut token_state = TokenState::default();
        token_state.from_stack_value(stack_value)?;
        Ok(Some(token_state))
    }

    pub(super) fn get_account_state(
        &self,
        engine: &ApplicationEngine,
        asset_id: &UInt160,
        account: &UInt160,
    ) -> CoreResult<Option<AccountState>> {
        let snapshot = engine.snapshot_cache();
        let key = Self::account_state_key(account, asset_id);
        let Some(item) = snapshot.as_ref().try_get(&key) else {
            return Ok(None);
        };
        let bytes = item.value_bytes();
        if bytes.is_empty() {
            return Ok(None);
        }
        let stack_value = Self::deserialize_storage_stack_value(&bytes).native_err()?;
        let mut account_state = AccountState::default();
        account_state.from_stack_value(stack_value)?;
        Ok(Some(account_state))
    }

    pub(super) fn write_account_state(
        &self,
        context: &StorageContext,
        engine: &mut ApplicationEngine,
        account: &UInt160,
        asset_id: &UInt160,
        state: &AccountState,
    ) -> CoreResult<()> {
        let key = Self::account_state_key(account, asset_id);
        if state.balance.is_zero() {
            engine.delete_storage_item(context, key.suffix())?;
        } else {
            self.put_stack_value(context, engine, key.suffix(), &state.to_stack_value())?;
        }
        Ok(())
    }

    pub(super) fn update_account_balance(
        &self,
        context: &StorageContext,
        engine: &mut ApplicationEngine,
        account: &UInt160,
        asset_id: &UInt160,
        delta: i32,
    ) -> CoreResult<()> {
        let account_key = Self::account_state_key_suffix(account, asset_id);

        let mut balance = BigInt::from(0);
        if let Some(account_data) = engine.get_storage_item(context, &account_key)
            && let Some(state) = Self::deserialize_account_state(&account_data)
        {
            balance = state.balance;
        }

        balance = balance.clone() + delta;
        if balance.is_zero() {
            engine.delete_storage_item(context, &account_key)?;
        } else if balance.is_negative() {
            return Err(CoreError::native_contract(
                "TokenManagement: account balance cannot be negative",
            ));
        } else {
            let account_state = AccountState::with_balance(balance);
            self.write_account_state(context, engine, account, asset_id, &account_state)?;
        }
        Ok(())
    }

    pub(super) fn deserialize_token_state(data: &[u8]) -> Option<TokenState> {
        match Self::deserialize_storage_stack_value(data) {
            Ok(stack_value) => {
                let mut state = TokenState::default();
                state.from_stack_value(stack_value).ok()?;
                Some(state)
            }
            Err(_) => None,
        }
    }

    pub(super) fn deserialize_account_state(data: &[u8]) -> Option<AccountState> {
        match Self::deserialize_storage_stack_value(data) {
            Ok(stack_value) => {
                let mut state = AccountState::default();
                state.from_stack_value(stack_value).ok()?;
                Some(state)
            }
            Err(_) => None,
        }
    }

    pub(super) fn deserialize_nft_state(data: &[u8]) -> Option<NFTState> {
        match Self::deserialize_storage_stack_value(data) {
            Ok(stack_value) => {
                let mut state = NFTState::default();
                state.from_stack_value(stack_value).ok()?;
                Some(state)
            }
            Err(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_state_key_suffix_matches_exact_41_byte_layout() {
        let account = UInt160::from([0x11; 20]);
        let asset = UInt160::from([0x22; 20]);
        let suffix = TokenManagement::account_state_key_suffix(&account, &asset);
        assert_eq!(suffix.len(), 41);
        assert_eq!(suffix[0], PREFIX_ACCOUNT_STATE);
        assert_eq!(&suffix[1..21], &account.to_bytes());
        assert_eq!(&suffix[21..41], &asset.to_bytes());
    }
}
