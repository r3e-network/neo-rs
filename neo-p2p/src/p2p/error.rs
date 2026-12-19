//! Error types for P2P operations.

use std::net::SocketAddr;
use thiserror::Error;

use crate::p2p::peer_policy::PeerFault;

/// Errors that can occur during P2P operations.
#[derive(Error, Debug, Clone)]
#[non_exhaustive]
pub enum P2PError {
    /// Connection failed.
    #[error("Connection failed: {message}")]
    ConnectionFailed {
        /// Error message.
        message: String,
    },

    /// Connection error.
    #[error("Connection error: {0}")]
    ConnectionError(String),

    /// Peer disconnected.
    #[error("Peer disconnected: {peer_id}")]
    PeerDisconnected {
        /// Peer identifier.
        peer_id: String,
    },

    /// Invalid message.
    #[error("Invalid message: {message}")]
    InvalidMessage {
        /// Error message.
        message: String,
    },

    /// Protocol error.
    #[error("Protocol error: {message}")]
    ProtocolError {
        /// Error message.
        message: String,
    },

    /// Protocol violation by a peer.
    #[error("Protocol violation from {peer}: {violation}")]
    ProtocolViolation {
        /// The peer that violated the protocol.
        peer: SocketAddr,
        /// Description of the violation.
        violation: String,
    },

    /// Timeout.
    #[error("Timeout: {operation}")]
    Timeout {
        /// Operation that timed out.
        operation: String,
    },

    /// IO error.
    #[error("IO error: {message}")]
    Io {
        /// Error message.
        message: String,
    },

    /// Other network error.
    #[error("Network error: {message}")]
    Other {
        /// Error message.
        message: String,
    },
}

impl P2PError {
    /// Create a connection failed error.
    pub fn connection_failed<S: Into<String>>(message: S) -> Self {
        Self::ConnectionFailed {
            message: message.into(),
        }
    }

    /// Create an invalid message error.
    pub fn invalid_message<S: Into<String>>(message: S) -> Self {
        Self::InvalidMessage {
            message: message.into(),
        }
    }

    /// Create a protocol error.
    pub fn protocol_error<S: Into<String>>(message: S) -> Self {
        Self::ProtocolError {
            message: message.into(),
        }
    }

    /// Create a protocol violation error.
    pub fn protocol_violation<S: Into<String>>(peer: SocketAddr, violation: S) -> Self {
        Self::ProtocolViolation {
            peer,
            violation: violation.into(),
        }
    }

    /// Create a timeout error.
    pub fn timeout<S: Into<String>>(operation: S) -> Self {
        Self::Timeout {
            operation: operation.into(),
        }
    }

    /// Create an IO error.
    pub fn io<S: Into<String>>(message: S) -> Self {
        Self::Io {
            message: message.into(),
        }
    }

    /// Returns true when the error represents a timeout condition.
    pub fn is_timeout(&self) -> bool {
        matches!(self, P2PError::Timeout { .. })
    }

    /// Returns the fault the peer committed, when the error is evidence of one.
    ///
    /// Transport errors, timeouts, local policy refusals and dropped channels
    /// return `None`: they say nothing about the peer's intent, so the peer
    /// must not be scored for them.
    pub fn peer_fault(&self) -> Option<PeerFault> {
        match self {
            P2PError::ProtocolViolation { .. } => Some(PeerFault::ProtocolViolation),
            // On the inbound path `Io` is a payload that could not be decoded
            // (`deserialize_typed` reports it as `Io`); socket errors are
            // reported as `ConnectionError` instead.
            P2PError::InvalidMessage { .. }
            | P2PError::ProtocolError { .. }
            | P2PError::Io { .. } => Some(PeerFault::InvalidMessage),
            P2PError::ConnectionFailed { .. }
            | P2PError::ConnectionError(_)
            | P2PError::PeerDisconnected { .. }
            | P2PError::Timeout { .. }
            | P2PError::Other { .. } => None,
        }
    }
}

impl From<std::io::Error> for P2PError {
    fn from(error: std::io::Error) -> Self {
        Self::io(error.to_string())
    }
}

/// Failure to compute a consensus payload hash.
///
/// The payload hash helpers report `IoError`, which neither clones nor compares
/// and belongs to the serialization layer. P2P block outcomes need both, so the
/// failure is captured here as its rendered message and `neo-p2p` keeps no
/// dependency on the host runtime error vocabulary.
#[derive(Error, Debug, Clone, PartialEq, Eq)]
#[error("payload hash computation failed: {message}")]
pub struct HashComputationError {
    message: String,
}

impl HashComputationError {
    /// Creates the error from a rendered message.
    pub fn new<S: Into<String>>(message: S) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// Returns the rendered failure message.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl From<neo_primitives::codec::IoError> for HashComputationError {
    fn from(error: neo_primitives::codec::IoError) -> Self {
        Self::new(error.to_string())
    }
}

impl From<neo_primitives::codec::IoError> for P2PError {
    fn from(error: neo_primitives::codec::IoError) -> Self {
        Self::io(error.to_string())
    }
}

impl From<neo_primitives::NetworkError> for P2PError {
    fn from(error: neo_primitives::NetworkError) -> Self {
        match error {
            neo_primitives::NetworkError::ProtocolViolation { peer, violation } => {
                Self::ProtocolViolation { peer, violation }
            }
            neo_primitives::NetworkError::InvalidMessage(msg) => {
                Self::InvalidMessage { message: msg }
            }
            neo_primitives::NetworkError::ConnectionError(msg) => Self::ConnectionError(msg),
            neo_primitives::NetworkError::Timeout => Self::Timeout {
                operation: "network operation".to_string(),
            },
            neo_primitives::NetworkError::Other(msg) => Self::Other { message: msg },
            _ => Self::Other {
                message: "unknown network error".to_string(),
            },
        }
    }
}

impl From<crate::p2p::protocol_message::P2PMessageError> for P2PError {
    fn from(error: crate::p2p::protocol_message::P2PMessageError) -> Self {
        match error {
            crate::p2p::protocol_message::P2PMessageError::InvalidMessage(msg) => {
                Self::InvalidMessage { message: msg }
            }
            // `Io` here is a payload that failed to decode (see
            // `deserialize_typed`), which is the sender's fault.
            crate::p2p::protocol_message::P2PMessageError::Io(msg) => Self::Io { message: msg },
        }
    }
}

/// Result type for P2P operations.
pub type P2PResult<T> = std::result::Result<T, P2PError>;

#[cfg(test)]
mod tests {
    use super::{P2PError, PeerFault};
    use std::net::SocketAddr;

    fn peer() -> SocketAddr {
        "192.0.2.1:20333".parse().expect("peer address")
    }

    #[test]
    fn peer_fault_scores_only_peer_committed_errors() {
        let scored = [
            (
                P2PError::protocol_violation(peer(), "message before handshake"),
                PeerFault::ProtocolViolation,
            ),
            (
                P2PError::invalid_message("truncated payload"),
                PeerFault::InvalidMessage,
            ),
            (
                P2PError::protocol_error("unexpected command"),
                PeerFault::InvalidMessage,
            ),
            (
                P2PError::io("payload deserialization failed"),
                PeerFault::InvalidMessage,
            ),
        ];

        for (error, fault) in scored {
            assert_eq!(error.peer_fault(), Some(fault), "{error}");
        }
    }

    #[test]
    fn peer_fault_ignores_transport_and_local_conditions() {
        let unscored = [
            P2PError::connection_failed("dial refused"),
            P2PError::ConnectionError("connection reset by peer".to_string()),
            P2PError::PeerDisconnected {
                peer_id: "192.0.2.1".to_string(),
            },
            P2PError::timeout("handshake"),
            P2PError::Other {
                message: "unknown".to_string(),
            },
        ];

        for error in unscored {
            assert_eq!(error.peer_fault(), None, "{error}");
        }
    }
}
