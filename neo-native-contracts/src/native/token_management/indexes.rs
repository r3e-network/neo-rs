//! TokenManagement NFT secondary indexes (owner -> NFT, asset -> NFT).
//!
//! Migrated from `neo-core/src/smart_contract/native/token_management/indexes.rs`.
//!
//! Import adaptation:
//! - `crate::UInt160` -> `neo_primitives::UInt160`
//! - `crate::error::CoreResult` -> `neo_smart_contract::error::CoreResult`
//! - `crate::smart_contract::StorageKey` -> `neo_storage::StorageKey`
//! - `crate::smart_contract::application_engine::ApplicationEngine`
//!   -> `neo_smart_contract::application_engine::ApplicationEngine`
//! - `crate::smart_contract::storage_context::StorageContext`
//!   -> `neo_smart_contract::storage_context::StorageContext`

use super::{ID, NFT_INDEX_KEY_SIZE, TokenManagement};
use neo_primitives::UInt160;
use neo_smart_contract::application_engine::ApplicationEngine;
use neo_smart_contract::error::CoreResult;
use neo_smart_contract::storage_context::StorageContext;
use neo_storage::StorageKey;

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
        let mut index_key = Vec::with_capacity(NFT_INDEX_KEY_SIZE);
        index_key.push(prefix);
        index_key.extend_from_slice(&address.as_bytes());
        index_key.extend_from_slice(&nft_id.as_bytes());
        let index_key = StorageKey::new(ID, index_key);
        if indexed {
            engine.put_storage_item(context, index_key.suffix(), &[0])?;
        } else {
            engine.delete_storage_item(context, index_key.suffix())?;
        }
        Ok(())
    }
}
