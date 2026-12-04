//! Error types for fast path execution.

use std::fmt;

/// Result type for fast path operations.
pub type FastPathResult<T> = Result<T, FastPathError>;

/// Errors that can occur while decoding fast-path scripts.
///
/// The strict parser and the bytecode cursor both report through this type;
/// any decoding failure makes the caller fall back to the canonical VM.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum FastPathError {
    /// Failed to parse script parameters.
    ParseError(String),
}

impl fmt::Display for FastPathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ParseError(msg) => write!(f, "Parse error: {msg}"),
        }
    }
}

impl std::error::Error for FastPathError {}
