//! Peer policy primitives: inbound rate limiting, reputation tracking, bans.
//!
//! Migrated from `neo-core::network::p2p` (task 199). These are transport-level
//! security-hardening utilities shared by the connection-accept path and the
//! local-node peer registry:
//!
//! * [`InboundRateLimiter`] — token-bucket limiter for inbound connections.
//! * [`PeerReputation`] / [`PeerReputationTracker`] — per-IP reputation scores.
//! * [`BanEntry`] / [`BanList`] — expiring IP bans.
//! * [`validate_peer_endpoint`] — pre-connection endpoint sanity checks.

use std::time::Duration;

mod ban_list;
mod rate_limiter;
mod reputation_state;
mod tracker;

pub use ban_list::{BanEntry, BanList};
pub(crate) use ban_list::{ban_key_ip, normalize_ip};
pub use rate_limiter::InboundRateLimiter;
pub use reputation_state::PeerReputation;
pub use tracker::{
    MAX_REPUTATION_ENTRIES, PeerReputationTracker, REPUTATION_ENTRY_MAX_AGE, validate_peer_endpoint,
};

/// Default maximum inbound connections per second (token bucket rate limiter).
pub const DEFAULT_INBOUND_CONNECTION_RATE: usize = 10;

/// Default burst size for inbound connection rate limiter.
pub const DEFAULT_INBOUND_CONNECTION_BURST: usize = 20;

/// Default reputation threshold below which a peer is considered misbehaving.
pub const DEFAULT_REPUTATION_THRESHOLD: i32 = -100;

/// Ban duration applied when a peer's reputation falls below the threshold.
///
/// Short on purpose: a misjudged peer is let back in within the hour, and a
/// repeat offence escalates (see [`BanList::ban`]).
pub const BASE_BAN_DURATION: Duration = Duration::from_secs(3600);

/// Longest term an escalated ban can reach (24 hours).
pub const DEFAULT_BAN_DURATION: Duration = Duration::from_secs(86400);

/// Reputation score changes for various peer behaviors.
pub mod reputation {
    use std::time::Duration;

    /// Reputation penalty for protocol violations.
    pub const PROTOCOL_VIOLATION: i32 = -50;
    /// Reputation penalty for sending invalid data.
    pub const INVALID_DATA: i32 = -30;
    /// Reputation penalty for relaying a block that fails verification.
    pub const INVALID_BLOCK: i32 = -50;
    /// Reputation penalty for relaying a clearly malformed/blacklisted transaction.
    pub const INVALID_TRANSACTION: i32 = -10;
    /// Reputation reward for successful handshake.
    pub const SUCCESSFUL_HANDSHAKE: i32 = 10;
    /// Minimum interval between handshake reputation credits for the same IP.
    pub const HANDSHAKE_CREDIT_COOLDOWN: Duration = Duration::from_secs(300);
    /// Reputation reward for valid block relay.
    pub const VALID_BLOCK_RELAY: i32 = 5;
    /// Reputation reward for valid transaction relay.
    pub const VALID_TRANSACTION_RELAY: i32 = 1;
    /// Highest score a well-behaved peer can bank against later faults.
    pub const MAX_SCORE: i32 = 100;
    /// Idle time after which a score moves one point back toward zero.
    pub const DECAY_INTERVAL: Duration = Duration::from_secs(600);
}

/// A fault that is attributable to the peer behind an address.
///
/// Only these lower a reputation score. Transport errors, timeouts and local
/// policy refusals say nothing about the peer's intent and are never scored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PeerFault {
    /// The peer broke a wire-level rule (message before handshake, wrong
    /// payload type).
    ProtocolViolation,
    /// The peer sent data that could not be decoded.
    InvalidMessage,
    /// The peer relayed a block that failed verification.
    InvalidBlock,
    /// The peer relayed a malformed or anomaly-blacklisted transaction.
    InvalidTransaction,
}

impl PeerFault {
    /// Score change applied for this fault.
    pub const fn penalty(self) -> i32 {
        match self {
            Self::ProtocolViolation => reputation::PROTOCOL_VIOLATION,
            Self::InvalidMessage => reputation::INVALID_DATA,
            Self::InvalidBlock => reputation::INVALID_BLOCK,
            Self::InvalidTransaction => reputation::INVALID_TRANSACTION,
        }
    }

    /// Short lowercase name used in ban reasons and logs.
    pub const fn label(self) -> &'static str {
        match self {
            Self::ProtocolViolation => "protocol violation",
            Self::InvalidMessage => "invalid message",
            Self::InvalidBlock => "invalid block",
            Self::InvalidTransaction => "invalid transaction",
        }
    }
}

/// A useful action by a peer that raises its reputation score.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PeerContribution {
    /// Completed the version/verack handshake.
    HandshakeSuccess,
    /// Relayed a block that passed verification.
    ValidBlock,
    /// Relayed a transaction that passed verification.
    ValidTransaction,
}

impl PeerContribution {
    /// Score change applied for this contribution.
    pub const fn reward(self) -> i32 {
        match self {
            Self::HandshakeSuccess => reputation::SUCCESSFUL_HANDSHAKE,
            Self::ValidBlock => reputation::VALID_BLOCK_RELAY,
            Self::ValidTransaction => reputation::VALID_TRANSACTION_RELAY,
        }
    }
}
