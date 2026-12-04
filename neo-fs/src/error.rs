//! NeoFS error taxonomy.
//!
//! Sentinel error wording mirrors neo-go's
//! `pkg/services/helpers/neofs` package (and the nspcc SDK errors it wraps),
//! so diagnostics match the reference implementation.

use thiserror::Error;

/// Result alias for NeoFS operations.
pub type NeoFsResult<T> = Result<T, NeoFsError>;

/// Errors returned by NeoFS client operations.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum NeoFsError {
    /// The URI scheme is not `neofs` (neo-go `ErrInvalidScheme`).
    #[error("invalid URI scheme")]
    InvalidScheme,

    /// The URI carries no object ID after the container ID
    /// (neo-go `ErrMissingObject`).
    #[error("object ID is missing from URI")]
    MissingObject,

    /// The container ID failed base58/length validation
    /// (neo-go wraps `ErrInvalidContainer` around the SDK decode error).
    #[error("container ID is invalid: {detail}")]
    InvalidContainer {
        /// Wrapped SDK decode error text.
        detail: String,
    },

    /// The object ID failed base58/length validation
    /// (neo-go wraps `ErrInvalidObject` around the SDK decode error).
    #[error("object ID is invalid: {detail}")]
    InvalidObject {
        /// Wrapped SDK decode error text.
        detail: String,
    },

    /// The URI could not be parsed at all (mirrors a Go `url.Parse` error).
    #[error("URL parse error: {0}")]
    Parse(String),

    /// A key/signature error.
    #[error("crypto error: {0}")]
    Crypto(String),

    /// Endpoint/connection configuration error.
    #[error("client error: {0}")]
    Client(String),

    /// The URI command segment is not one the helper recognizes
    /// (neo-go `ErrInvalidCommand`).
    #[error("invalid command")]
    InvalidCommand,

    /// The `Offset|Length` range carried no separator
    /// (neo-go `ErrInvalidRange`).
    #[error("object range is invalid (expected 'Offset|Length')")]
    InvalidRange,

    /// The range offset failed `strconv.ParseUint` validation
    /// (neo-go wraps `ErrInvalidRange`).
    #[error("object range is invalid (expected 'Offset|Length'): invalid offset")]
    InvalidRangeOffset,

    /// The range length failed `strconv.ParseUint` validation
    /// (neo-go wraps `ErrInvalidRange`).
    #[error("object range is invalid (expected 'Offset|Length'): invalid length")]
    InvalidRangeLength,
}

impl NeoFsError {
    /// Builds the container-ID validation error with the SDK decode detail.
    pub fn invalid_container(detail: impl Into<String>) -> Self {
        Self::InvalidContainer {
            detail: detail.into(),
        }
    }

    /// Builds the object-ID validation error with the SDK decode detail.
    pub fn invalid_object(detail: impl Into<String>) -> Self {
        Self::InvalidObject {
            detail: detail.into(),
        }
    }
}
