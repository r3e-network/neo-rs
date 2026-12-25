//! Error types for the Oracle service.

use thiserror::Error;

/// Errors raised while processing oracle requests and responses.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum OracleServiceError {
    /// The service is disabled by configuration.
    #[error("oracle service disabled")]
    Disabled,
    /// The request was already responded to and retired.
    #[error("oracle request already finished")]
    RequestFinished,
    /// No active oracle request matches the given id.
    #[error("oracle request not found")]
    RequestNotFound,
    /// This node is not among the designated responders for the request.
    #[error("oracle not designated: {0}")]
    NotDesignated(String),
    /// A submitted signature failed verification.
    #[error("invalid signature: {0}")]
    InvalidSignature(String),
    /// The request transaction is absent from the ledger.
    #[error("oracle request transaction not found")]
    RequestTransactionNotFound,
    /// Building the response transaction failed.
    #[error("oracle response build failed: {0}")]
    BuildFailed(String),
    /// An internal processing step failed.
    #[error("oracle processing error: {0}")]
    Processing(String),
    /// The filtered oracle response exceeded the consensus `MAX_RESULT_SIZE` limit.
    #[error("oracle response too large: {0}")]
    ResponseTooLarge(String),
    /// The request URL was rejected by the SSRF/whitelist policy.
    #[error("URL blocked by security policy")]
    UrlBlocked,
    /// Oracle settings violate a hard security policy (e.g. MainNet private hosts).
    #[error("invalid oracle settings: {0}")]
    InvalidSettings(String),
}
