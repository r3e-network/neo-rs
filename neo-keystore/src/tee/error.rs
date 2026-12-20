//! TEE Error types

use neo_cryptography::Hex;
use thiserror::Error;

/// Result type for TEE operations
pub type TeeResult<T> = std::result::Result<T, TeeError>;

/// Enclave initialization error details
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum EnclaveInitError {
    /// Enclave is already initialized
    #[error("enclave already initialized")]
    AlreadyInitialized,
    /// Sealed data directory cannot be created
    #[error("failed to create sealed data directory")]
    DirectoryCreationFailed,
    /// Failed to derive sealing key
    #[error("failed to derive sealing key")]
    SealingKeyDerivationFailed,
    /// Failed to load monotonic counter
    #[error("failed to load monotonic counter")]
    CounterLoadFailed,
    /// The rollback floor witness (T43) is corrupt, missing, or inconsistent
    /// with the persisted monotonic-counter history
    #[error("rollback floor witness is corrupt or inconsistent")]
    RollbackFloorInvalid,
    /// Invalid configuration
    #[error("invalid enclave configuration")]
    InvalidConfiguration,
    /// Hardware TEE not available
    #[error("hardware TEE not available")]
    HardwareUnavailable,
    /// Debug mode not allowed in production
    #[error("debug mode not allowed in production")]
    DebugNotAllowed,
}

/// TEE-specific errors
#[derive(Error, Debug)]
pub enum TeeError {
    /// Enclave has not been initialized before use
    #[error("Enclave not initialized")]
    EnclaveNotInitialized,

    /// Enclave initialization failed with the given error message
    #[error("Enclave initialization failed: {0}")]
    EnclaveInitFailed(String),

    /// Enclave initialization error with detailed context
    #[error("Enclave initialization error: {error}. context: {context}")]
    EnclaveInitError {
        /// The specific initialization error
        error: EnclaveInitError,
        /// Additional context
        context: String,
    },

    /// Failed to seal data into the enclave
    #[error("Sealing failed: {0}")]
    SealingFailed(String),

    /// Failed to unseal data from the enclave
    #[error("Unsealing failed: {0}")]
    UnsealingFailed(String),

    /// Sealed-blob rollback protection (external floor witness) rejected the
    /// operation — the persisted state was rolled back, the floor file is
    /// corrupt/missing, or the blob is not covered by the floor history.
    /// Callers MUST fail closed on this error.
    #[error("Rollback protection: {0}")]
    RollbackProtection(String),

    /// Remote attestation process failed
    #[error("Attestation failed: {0}")]
    AttestationFailed(String),

    /// Attestation report format or content is invalid
    #[error("Invalid attestation report: {0}")]
    InvalidAttestationReport(String),

    /// Quote validation failed during attestation
    #[error("Quote validation failed: {0}")]
    QuoteValidationFailed(String),

    /// MRENCLAVE measurement does not match expected value
    #[error("MRENCLAVE verification failed: expected {expected}, got {actual}")]
    MrEnclaveMismatch {
        /// Expected MRENCLAVE value
        expected: String,
        /// Actual MRENCLAVE value
        actual: String,
    },

    /// MRSIGNER measurement does not match expected value
    #[error("MRSIGNER verification failed: expected {expected}, got {actual}")]
    MrSignerMismatch {
        /// Expected MRSIGNER value
        expected: String,
        /// Actual MRSIGNER value
        actual: String,
    },

    /// A cryptographic operation failed
    #[error("Cryptographic error: {0}")]
    CryptoError(String),

    /// Failed to derive a cryptographic key
    #[error("Key derivation failed: {0}")]
    KeyDerivationFailed(String),

    /// Requested key was not found in storage
    #[error("Key not found: {0}")]
    KeyNotFound(String),

    /// Key data is in an invalid or unrecognized format
    #[error("Invalid key format")]
    InvalidKeyFormat,

    /// Transaction ordering constraint was violated
    #[error("Transaction ordering error: {0}")]
    OrderingError(String),

    /// Mempool has reached its capacity limit
    #[error("Mempool capacity exceeded")]
    MempoolFull,

    /// SGX hardware is not available on this system
    #[error("SGX hardware not available")]
    SgxNotAvailable,

    /// A required feature is not enabled
    #[error("Feature not enabled: {0}")]
    FeatureNotEnabled(String),

    /// Failed to serialize or deserialize data
    #[error("Serialization error: {0}")]
    SerializationError(String),

    /// An I/O operation failed
    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),

    /// An unspecified error occurred
    #[error("Other error: {0}")]
    Other(String),
}

impl TeeError {
    /// Create a new enclave initialization error with context
    pub fn enclave_init_error(error: EnclaveInitError, context: impl Into<String>) -> Self {
        TeeError::EnclaveInitError {
            error,
            context: context.into(),
        }
    }

    /// Create a MRENCLAVE mismatch error
    pub fn mrenclave_mismatch(expected: &[u8; 32], actual: &[u8; 32]) -> Self {
        TeeError::MrEnclaveMismatch {
            expected: Hex::encode(expected),
            actual: Hex::encode(actual),
        }
    }

    /// Create a MRSIGNER mismatch error
    pub fn mrsigner_mismatch(expected: &[u8; 32], actual: &[u8; 32]) -> Self {
        TeeError::MrSignerMismatch {
            expected: Hex::encode(expected),
            actual: Hex::encode(actual),
        }
    }
}

impl From<serde_json::Error> for TeeError {
    fn from(e: serde_json::Error) -> Self {
        TeeError::SerializationError(e.to_string())
    }
}

impl From<neo_cryptography::FromHexError> for TeeError {
    fn from(_e: neo_cryptography::FromHexError) -> Self {
        TeeError::InvalidKeyFormat
    }
}

// EnclaveInitError is defined above and re-exported from enclave module
