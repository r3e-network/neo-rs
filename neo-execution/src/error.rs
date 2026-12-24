//! Error types for Neo smart-contract and service operations.
//!
//! This module provides comprehensive error handling for core Neo operations,
//! including type conversions, serialization, and system-level errors.
//!
//! ## Error Categories
//!
//! | Category | Description |
//! |----------|-------------|
//! | `validation` | Invalid format, data, or operation |
//! | `io` | I/O and network errors |
//! | `serialization` | Serialization/deserialization errors |
//! | `cryptography` | Cryptographic operation failures |
//! | `resource` | Gas, memory, or buffer limits exceeded |
//!
//! ## Example
//!
//! ```rust
//! use neo_execution::CoreError;
//!
//! // Create an error
//! let err = CoreError::invalid_format("invalid address");
//!
//! // Check error category
//! assert_eq!(err.category(), "validation");
//!
//! // Check if retryable
//! assert!(!err.is_retryable());
//! ```

use neo_primitives::PrimitiveError;
use thiserror::Error;

/// Core module errors
#[derive(Error, Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CoreError {
    /// Invalid format or data error
    #[error("Invalid: {message}")]
    Invalid {
        /// Error message describing the issue
        message: String,
    },

    /// I/O operation failed
    #[error("I/O error: {message}")]
    Io {
        /// Error message describing the I/O issue
        message: String,
    },

    /// Serialization or deserialization failed
    #[error("Codec error: {message}")]
    Codec {
        /// Error message describing the codec issue
        message: String,
    },

    /// Invalid operation attempted
    #[error("Invalid operation: {message}")]
    InvalidOperation {
        /// Error message describing the invalid operation
        message: String,
    },

    /// System-level error
    #[error("System error: {message}")]
    System {
        /// Error message describing the system issue
        message: String,
    },

    /// Insufficient gas for operation
    #[error("Insufficient gas: required {required}, available {available}")]
    InsufficientGas {
        /// Amount of gas required for the operation
        required: u64,
        /// Amount of gas available
        available: u64,
    },

    /// Cryptographic operation failed
    #[error("Cryptographic error: {message}")]
    Cryptographic {
        /// Error message describing the cryptographic issue
        message: String,
    },

    /// Base58 decoding failed
    #[error("Base58 decoding error: {message}")]
    Base58Decode {
        /// Error message describing the decoding issue
        message: String,
    },

    /// Buffer overflow or underflow
    #[error("Buffer overflow: attempted to read {requested} bytes, but only {available} available")]
    BufferOverflow {
        /// Amount of space requested
        requested: usize,
        /// Amount of space available
        available: usize,
    },

    /// Unexpected end of stream
    #[error("Unexpected end of stream")]
    EndOfStream,

    /// Configuration error
    #[error("Configuration error: {message}")]
    Configuration {
        /// Error message describing the configuration issue
        message: String,
    },

    /// Network-related error
    #[error("Network error: {message}")]
    Network {
        /// Error message describing the network issue
        message: String,
    },

    /// Timeout error
    #[error("Operation timed out after {duration_ms}ms")]
    Timeout {
        /// Duration in milliseconds before timeout
        duration_ms: u64,
    },

    /// Resource not found
    #[error("Resource not found: {resource}")]
    NotFound {
        /// Name of the resource that was not found
        resource: String,
    },

    /// Resource already exists
    #[error("Resource already exists: {resource}")]
    AlreadyExists {
        /// Name of the resource that already exists
        resource: String,
    },

    /// Validation failed
    #[error("Validation failed: {reason}")]
    ValidationFailed {
        /// Reason why validation failed
        reason: String,
    },

    /// Type conversion failed
    #[error("Type conversion failed: cannot convert {from} to {to}")]
    TypeConversion {
        /// Source type name
        from: String,
        /// Target type name
        to: String,
    },

    /// Execution error (native contract or runtime)
    #[error("Execution error: {message}")]
    Execution {
        /// Description of the execution failure
        message: String,
    },

    /// Compression/decompression error
    #[error("Compression error: {message}")]
    Compression {
        /// Error message describing the compression issue
        message: String,
    },

    /// Unknown hardfork name passed to `Policy.activateHardfork`
    /// (C# v3.11.2 `UnknownHardforkException`).
    #[error(
        "Unknown hardfork: {hardfork_name}. Update node software to the latest version to continue."
    )]
    UnknownHardfork {
        /// The unrecognized hardfork name
        hardfork_name: String,
    },
}

impl CoreError {
    /// Create a new invalid format error
    pub fn invalid_format<S: Into<String>>(message: S) -> Self {
        Self::Invalid {
            message: message.into(),
        }
    }

    /// Create a new invalid data error
    pub fn invalid_data<S: Into<String>>(message: S) -> Self {
        Self::Invalid {
            message: message.into(),
        }
    }

    /// Create a new I/O error
    pub fn io<S: Into<String>>(message: S) -> Self {
        Self::Io {
            message: message.into(),
        }
    }

    /// Create a new serialization error
    pub fn serialization<S: Into<String>>(message: S) -> Self {
        Self::Codec {
            message: message.into(),
        }
    }

    /// Create a new invalid operation error
    pub fn invalid_operation<S: Into<String>>(message: S) -> Self {
        Self::InvalidOperation {
            message: message.into(),
        }
    }

    /// Create a new invalid argument error (maps to invalid internally)
    pub fn invalid_argument<S: Into<String>>(message: S) -> Self {
        Self::Invalid {
            message: message.into(),
        }
    }

    /// Create a new system error
    pub fn system<S: Into<String>>(message: S) -> Self {
        Self::System {
            message: message.into(),
        }
    }

    /// Create a new insufficient gas error
    pub fn insufficient_gas(required: u64, available: u64) -> Self {
        Self::InsufficientGas {
            required,
            available,
        }
    }

    /// Create a new cryptographic error
    pub fn cryptographic<S: Into<String>>(message: S) -> Self {
        Self::Cryptographic {
            message: message.into(),
        }
    }

    /// Create a new buffer overflow error
    pub fn buffer_overflow(requested: usize, available: usize) -> Self {
        Self::BufferOverflow {
            requested,
            available,
        }
    }

    /// Create a new configuration error
    pub fn configuration<S: Into<String>>(message: S) -> Self {
        Self::Configuration {
            message: message.into(),
        }
    }

    /// Create a new network error
    pub fn network<S: Into<String>>(message: S) -> Self {
        Self::Network {
            message: message.into(),
        }
    }

    /// Create a new timeout error
    pub fn timeout(duration_ms: u64) -> Self {
        Self::Timeout { duration_ms }
    }

    /// Create a new not found error
    pub fn not_found<S: Into<String>>(resource: S) -> Self {
        Self::NotFound {
            resource: resource.into(),
        }
    }

    /// Create a new already exists error
    pub fn already_exists<S: Into<String>>(resource: S) -> Self {
        Self::AlreadyExists {
            resource: resource.into(),
        }
    }

    /// Create a new execution error (native contract or runtime)
    pub fn native_contract<S: Into<String>>(message: S) -> Self {
        Self::Execution {
            message: message.into(),
        }
    }

    /// Create a new validation failure error
    pub fn validation_failed<S: Into<String>>(reason: S) -> Self {
        Self::ValidationFailed {
            reason: reason.into(),
        }
    }

    /// Create a new type conversion error
    pub fn type_conversion<S: Into<String>>(from: S, to: S) -> Self {
        Self::TypeConversion {
            from: from.into(),
            to: to.into(),
        }
    }

    /// Create a new compression error
    pub fn compression<S: Into<String>>(message: S) -> Self {
        Self::Compression {
            message: message.into(),
        }
    }

    /// Create an unknown-hardfork error raised by `Policy.activateHardfork`
    /// (C# v3.11.2 `UnknownHardforkException`)
    pub fn unknown_hardfork<S: Into<String>>(hardfork_name: S) -> Self {
        Self::UnknownHardfork {
            hardfork_name: hardfork_name.into(),
        }
    }

    /// Check if this error is retryable
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            CoreError::Io { .. }
                | CoreError::Network { .. }
                | CoreError::Timeout { .. }
                | CoreError::System { .. }
        )
    }

    /// Check if this error is a user error (vs system error)
    pub fn is_user_error(&self) -> bool {
        matches!(
            self,
            CoreError::Invalid { .. }
                | CoreError::InvalidOperation { .. }
                | CoreError::ValidationFailed { .. }
                | CoreError::TypeConversion { .. }
                | CoreError::InsufficientGas { .. }
                | CoreError::Base58Decode { .. }
                | CoreError::Cryptographic { .. }
        )
    }

    /// Check if this error is a system error
    pub fn is_system_error(&self) -> bool {
        !self.is_user_error()
    }

    /// Check if this error is the unknown-hardfork fault raised by
    /// `Policy.activateHardfork` (C# v3.11.2 `UnknownHardforkException`)
    pub const fn is_unknown_hardfork(&self) -> bool {
        matches!(self, CoreError::UnknownHardfork { .. })
    }

    /// Get error category for logging/metrics
    pub fn category(&self) -> &'static str {
        match self {
            CoreError::Invalid { .. } => "validation",
            CoreError::Io { .. } | CoreError::Network { .. } => "io",
            CoreError::Codec { .. } => "serialization",
            CoreError::InvalidOperation { .. } => "operation",
            CoreError::System { .. } => "system",
            CoreError::InsufficientGas { .. } => "resource",
            CoreError::Cryptographic { .. } => "cryptography",
            CoreError::Base58Decode { .. } => "serialization",
            CoreError::BufferOverflow { .. } | CoreError::EndOfStream => "buffer",
            CoreError::Configuration { .. } => "configuration",
            CoreError::Timeout { .. } => "timeout",
            CoreError::NotFound { .. } | CoreError::AlreadyExists { .. } => "resource",
            CoreError::ValidationFailed { .. } => "validation",
            CoreError::TypeConversion { .. } => "conversion",
            CoreError::Execution { .. } => "execution",
            CoreError::Compression { .. } => "compression",
            CoreError::UnknownHardfork { .. } => "operation",
        }
    }
}

/// Result type for core operations
pub type CoreResult<T> = std::result::Result<T, CoreError>;

/// Generic result alias mirroring `std::result::Result` but defaulting to `CoreError`.
pub type Result<T, E = CoreError> = std::result::Result<T, E>;

/// Extension trait to convert any `Result<T, E: ToString>` into a
/// `CoreResult<T>` via [`CoreError::native_contract`].
///
/// This eliminates the repetitive `.map_err(CoreError::native_contract)?`
/// pattern found throughout native contract implementations.
pub trait ToNativeError<T> {
    /// Converts this result into a `CoreResult`, mapping any error via
    /// [`CoreError::native_contract`].
    fn native_err(self) -> CoreResult<T>;
}

impl<T, E: ToString> ToNativeError<T> for Result<T, E> {
    fn native_err(self) -> CoreResult<T> {
        self.map_err(|e| CoreError::native_contract(e.to_string()))
    }
}

impl From<std::io::Error> for CoreError {
    fn from(error: std::io::Error) -> Self {
        CoreError::io(error.to_string())
    }
}

impl From<std::fmt::Error> for CoreError {
    fn from(error: std::fmt::Error) -> Self {
        CoreError::serialization(error.to_string())
    }
}

impl From<neo_primitives::codec::IoError> for CoreError {
    fn from(error: neo_primitives::codec::IoError) -> Self {
        CoreError::serialization(error.to_string())
    }
}

impl From<PrimitiveError> for CoreError {
    fn from(error: PrimitiveError) -> Self {
        match error {
            PrimitiveError::InvalidFormat { message } => CoreError::invalid_format(message),
            PrimitiveError::InvalidData { message } => CoreError::invalid_data(message),
            PrimitiveError::BufferOverflow {
                requested,
                available,
            } => CoreError::BufferOverflow {
                requested,
                available,
            },
            PrimitiveError::TypeConversion { from, to } => CoreError::type_conversion(from, to),
            _ => CoreError::invalid_data(format!("primitive error: {error}")),
        }
    }
}

impl From<neo_storage::StorageError> for CoreError {
    fn from(err: neo_storage::StorageError) -> Self {
        CoreError::InvalidOperation {
            message: err.to_string(),
        }
    }
}

impl From<neo_vm::VmError> for CoreError {
    fn from(err: neo_vm::VmError) -> Self {
        CoreError::InvalidOperation {
            message: err.to_string(),
        }
    }
}

// Type conversion errors (require custom handling)
impl From<std::num::ParseIntError> for CoreError {
    fn from(_error: std::num::ParseIntError) -> Self {
        CoreError::type_conversion("string", "integer")
    }
}

impl From<std::num::ParseFloatError> for CoreError {
    fn from(_error: std::num::ParseFloatError) -> Self {
        CoreError::type_conversion("string", "float")
    }
}

// UTF-8 errors (require custom message)
impl From<std::string::FromUtf8Error> for CoreError {
    fn from(_error: std::string::FromUtf8Error) -> Self {
        CoreError::invalid_data("invalid UTF-8 sequence")
    }
}

impl From<std::str::Utf8Error> for CoreError {
    fn from(_error: std::str::Utf8Error) -> Self {
        CoreError::invalid_data("invalid UTF-8 sequence")
    }
}

#[cfg(test)]
mod tests;
