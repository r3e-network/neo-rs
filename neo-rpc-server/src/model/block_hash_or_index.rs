use neo_primitives::UInt256;

use crate::rpc_error::RpcError;
use crate::rpc_helpers::trim_number_text;

/// Identifier referencing a block either by numeric height or by block hash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockHashOrIndex {
    /// Zero-based block height.
    Index(u32),
    /// Block hash.
    Hash(UInt256),
}

impl BlockHashOrIndex {
    /// Constructs a block identifier from a block height.
    #[must_use]
    pub const fn from_index(index: u32) -> Self {
        Self::Index(index)
    }

    /// Constructs a block identifier from a block hash.
    #[must_use]
    pub const fn from_hash(hash: UInt256) -> Self {
        Self::Hash(hash)
    }

    /// Returns `true` if this identifier holds a block index rather than a hash.
    #[must_use]
    pub const fn is_index(&self) -> bool {
        matches!(self, Self::Index(_))
    }

    /// Parses a string as either a `u32` block index or a hex [`UInt256`] hash.
    #[must_use]
    pub fn try_parse(value: &str) -> Option<Self> {
        // uint.TryParse accepts a negative sign only for zero. Keep the original
        // input for UInt256.TryParse, which does not trim numeric whitespace.
        let numeric = trim_number_text(value);
        if let Ok(index) = numeric.parse::<u32>() {
            return Some(Self::Index(index));
        }
        if let Some(digits) = numeric.strip_prefix('-')
            && !digits.is_empty()
            && digits.bytes().all(|digit| digit == b'0')
        {
            return Some(Self::Index(0));
        }

        let mut result = None;
        if UInt256::try_parse(value, &mut result)
            && let Some(hash) = result
        {
            return Some(Self::Hash(hash));
        }

        None
    }

    /// Extracts the block index, or returns an invalid-params [`RpcError`] if this is a hash.
    pub fn as_index(&self) -> Result<u32, RpcError> {
        match self {
            Self::Index(index) => Ok(*index),
            other => Err(RpcError::invalid_params()
                .with_data(format!("Value {other:?} is not a valid block index"))),
        }
    }

    /// Extracts the block hash, or returns an invalid-params [`RpcError`] if this is an index.
    pub fn as_hash(&self) -> Result<UInt256, RpcError> {
        match self {
            Self::Hash(hash) => Ok(*hash),
            other => Err(RpcError::invalid_params()
                .with_data(format!("Value {other:?} is not a valid block hash"))),
        }
    }
}
