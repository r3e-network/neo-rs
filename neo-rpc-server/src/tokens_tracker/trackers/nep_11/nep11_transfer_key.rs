//! NEP-11 transfer history key.
//!
//! Storage key for NEP-11 (NFT) transfer records.

use super::super::token_transfer_key::TokenTransferKey;
use neo_primitives::UInt160;
use neo_primitives::codec::impl_serializable;
use serde::{Deserialize, Serialize};

/// Storage key for NEP-11 transfers.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default)]
pub struct Nep11TransferKey {
    /// Base transfer key.
    pub base: TokenTransferKey,
    /// Token ID.
    pub token: Vec<u8>,
}

impl Nep11TransferKey {
    /// Creates a new transfer key.
    pub fn new(
        user_script_hash: UInt160,
        timestamp_ms: u64,
        asset_script_hash: UInt160,
        token_id: Vec<u8>,
        xfer_index: u32,
    ) -> Self {
        Self {
            base: TokenTransferKey::new(
                user_script_hash,
                timestamp_ms,
                asset_script_hash,
                xfer_index,
            ),
            token: token_id,
        }
    }
}

impl_serializable! {
    struct Nep11TransferKey {
        base: TokenTransferKey,
        token: var_bytes { max: usize::MAX },
    }
}

super::super::impl_token_transfer_key_as_ref!(Nep11TransferKey, base);
