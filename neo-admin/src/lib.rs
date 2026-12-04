//! Web-based admin console for the Neo N3 node daemon.
//!
//! `neo-admin` serves a single-file web UI plus a JSON API covering the
//! operational surface of a neo-rs node: status dashboard, TOML profile
//! viewing and safe validated editing, read-only wallet/key posture, signer
//! service topology, and TEE attestation posture.
//!
//! # Architecture
//!
//! The crate is node-agnostic on purpose: it sits *below* `neo-node` in the
//! dependency graph and receives every node-specific value through
//! [`AdminSources`] closures and reports. This keeps the HTTP surface from
//! linking against node internals in the wrong direction.
//!
//! # Security model
//!
//! - The server binds to loopback by default; non-loopback binds require an
//!   operator-provided token ([`state::validate_admin_config`] fails closed).
//! - Every `/api/*` route requires `Authorization: Bearer <token>`, compared
//!   in constant time over SHA-256 digests.
//! - The listener speaks HTTP/1 only, closes a connection whose request head
//!   does not arrive within 15 seconds, and serves at most 64 connections at
//!   once (`api::serve_http1`).
//! - The UI is one self-contained document served with a restrictive CSP;
//!   it makes same-origin `fetch` calls only.
//! - Secret values in the TOML profile are masked in every API response and
//!   the mask placeholder is refused as a write value.
//! - Profile writes are validated with the embedder's loader, backed up to
//!   `<profile>.bak`, and applied atomically. Every write is
//!   restart-required: the node has no hot reload.
//!
//! # Fail-closed policy
//!
//! The console never fabricates data: reports the embedder does not supply
//! surface as absent (`wallet: null`, `signers.enabled: false`, ...), and
//! the dynamic snapshot reports `stale: true` when the status pump stops.

pub mod api;
pub mod auth;
pub mod config_api;
pub mod state;

pub use state::{
    AccountInfo, AdminAction, AdminActions, AdminServerConfig, AdminSources, BanInfo, ConfigSource,
    ConfigValidator, DynamicStatus, JsonSource, JsonValue, KeySecurity, KeysReport, KeysSource,
    LogEntry, LogsReport, LogsSource, MIN_STATIC_TOKEN_LEN, MetricsSource, NodeSnapshot,
    NodeSnapshotStore, PeerInfo, PeerTable, PeerTableStore, PrincipalInfo, SignerProviderInfo,
    SignersReport, TeeReport, WalletInfo, validate_admin_config,
};

/// Console-level errors.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AdminError {
    /// The configuration violates the fail-closed policy.
    #[error("insecure admin configuration: {0}")]
    InsecureConfiguration(String),
    /// The listener could not be bound.
    #[error("admin console listener: {0}")]
    Bind(#[from] std::io::Error),
}

#[cfg(test)]
mod tests;
