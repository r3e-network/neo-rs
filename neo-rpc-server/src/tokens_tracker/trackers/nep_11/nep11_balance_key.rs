//! NEP-11 balance key.
//!
//! Storage key for NEP-11 (NFT) balances.

use neo_primitives::UInt160;
use neo_primitives::codec::impl_serializable;
use serde::{Deserialize, Serialize};

/// Storage key for NEP-11 balances: `[UserScriptHash, AssetScriptHash, TokenId]`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default)]
pub struct Nep11BalanceKey {
    /// User's script hash.
    pub user_script_hash: UInt160,
    /// NFT contract's script hash.
    pub asset_script_hash: UInt160,
    /// Token ID.
    pub token: Vec<u8>,
}

impl Nep11BalanceKey {
    /// Creates a new balance key.
    pub fn new(user_script_hash: UInt160, asset_script_hash: UInt160, token_id: Vec<u8>) -> Self {
        Self {
            user_script_hash,
            asset_script_hash,
            token: token_id,
        }
    }
}

impl_serializable! {
    struct Nep11BalanceKey {
        user_script_hash: UInt160,
        asset_script_hash: UInt160,
        token: var_bytes { max: usize::MAX },
    }
}
