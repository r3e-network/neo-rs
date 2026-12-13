use neo_primitives::UInt160;

use crate::rpc_error::RpcError;

/// Identifier referencing a smart contract by numeric ID, script hash, or name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContractNameOrHashOrId {
    /// Numeric contract ID assigned on deployment (or negative for native contracts).
    Id(i32),
    /// Contract script hash.
    Hash(UInt160),
    /// Contract name (such as a native contract name).
    Name(String),
}

impl ContractNameOrHashOrId {
    /// Constructs a contract identifier from a numeric contract ID.
    #[must_use]
    pub const fn from_id(id: i32) -> Self {
        Self::Id(id)
    }

    /// Constructs a contract identifier from a script hash.
    #[must_use]
    pub const fn from_hash(hash: UInt160) -> Self {
        Self::Hash(hash)
    }

    /// Constructs a contract identifier from a contract name.
    pub fn from_name(name: impl Into<String>) -> Self {
        Self::Name(name.into())
    }

    /// Returns `true` if this identifier holds a numeric contract ID.
    #[must_use]
    pub const fn is_id(&self) -> bool {
        matches!(self, Self::Id(_))
    }

    /// Returns `true` if this identifier holds a script hash.
    #[must_use]
    pub const fn is_hash(&self) -> bool {
        matches!(self, Self::Hash(_))
    }

    /// Returns `true` if this identifier holds a contract name.
    #[must_use]
    pub const fn is_name(&self) -> bool {
        matches!(self, Self::Name(_))
    }

    /// Parses a string as a contract ID, a [`UInt160`] script hash, or a non-empty contract name.
    #[must_use]
    pub fn try_parse(value: &str) -> Option<Self> {
        if let Ok(id) = value.parse::<i32>() {
            return Some(Self::Id(id));
        }

        let mut result = None;
        if UInt160::try_parse(value, &mut result)
            && let Some(hash) = result
        {
            return Some(Self::Hash(hash));
        }

        if !value.is_empty() {
            return Some(Self::Name(value.to_string()));
        }

        None
    }

    /// Extracts the numeric contract ID, or returns an invalid-params [`RpcError`].
    pub fn as_id(&self) -> Result<i32, RpcError> {
        match self {
            Self::Id(id) => Ok(*id),
            other => Err(RpcError::invalid_params()
                .with_data(format!("Value {other:?} is not a valid contract id"))),
        }
    }

    /// Extracts the script hash, or returns an invalid-params [`RpcError`].
    pub fn as_hash(&self) -> Result<UInt160, RpcError> {
        match self {
            Self::Hash(hash) => Ok(*hash),
            other => Err(RpcError::invalid_params()
                .with_data(format!("Value {other:?} is not a valid contract hash"))),
        }
    }

    /// Extracts the contract name, or returns an invalid-params [`RpcError`].
    pub fn as_name(&self) -> Result<&str, RpcError> {
        match self {
            Self::Name(name) => Ok(name.as_str()),
            other => Err(RpcError::invalid_params()
                .with_data(format!("Value {other:?} is not a valid contract name"))),
        }
    }
}
