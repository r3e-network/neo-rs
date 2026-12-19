//! TokenManagement NFT secondary indexes (owner -> NFT, asset -> NFT).
//!
//! Migrated from `neo-core/src/smart_contract/native/token_management/indexes.rs`.
//!
//! Import adaptation:
//! - `crate::UInt160` -> `neo_primitives::UInt160`
//! - `crate::error::CoreResult` -> `crate::error::CoreResult`
//! - `crate::smart_contract::StorageKey` -> `neo_storage::StorageKey`
//! - `crate::smart_contract::application_engine::ApplicationEngine`
//!   -> `crate::application_engine::ApplicationEngine`
//! - `crate::smart_contract::storage_context::StorageContext`
//!   -> `crate::storage_context::StorageContext`

use super::{NFT_INDEX_KEY_SIZE, TokenManagement};
use crate::application_engine::ApplicationEngine;
use crate::error::CoreResult;
use crate::storage_context::StorageContext;
use neo_primitives::UInt160;

impl TokenManagement {
    /// Adds (`indexed`) or removes the entry that lists `nft_id` under `address`
    /// in the secondary index selected by `prefix`.
    pub(super) fn set_nft_index(
        &self,
        context: &StorageContext,
        engine: &mut ApplicationEngine,
        prefix: u8,
        address: &UInt160,
        nft_id: &UInt160,
        indexed: bool,
    ) -> CoreResult<()> {
        let mut index_key = [0u8; NFT_INDEX_KEY_SIZE];
        index_key[0] = prefix;
        index_key[1..1 + neo_primitives::UINT160_SIZE].copy_from_slice(&address.as_bytes());
        index_key[1 + neo_primitives::UINT160_SIZE..].copy_from_slice(&nft_id.as_bytes());
        if indexed {
            engine.put_storage_item(context, &index_key, &[0])?;
        } else {
            engine.delete_storage_item(context, &index_key)?;
        }
        Ok(())
    }
}
