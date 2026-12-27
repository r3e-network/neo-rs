//! Web-based admin console for the Neo N3 node daemon.
//!
//! `neo-node --web` serves the embedded UI and management API. A standalone
//! node exposes status, profile edits, wallet and signer management, local
//! mempool review and optional transfer approval. A devnet supervisor exposes
//! only network controls and the shared access functions. The read-only block
//! explorer has its own `--explorer` listener.
//!
//! # Architecture
//!
//! The `admin` feature of `neo-rpc-server` provides the HTTP surface.
//! [`AdminSources`] supplies reports and actions for one node.
//! [`api::bind_devnet`] takes separate status and control callbacks.
//!
//! # Security model
//!
//! - The node defaults to loopback. For remote access it requires a static
//!   token, trusted proxy and public HTTPS origin.
//! - Browser login exchanges the token and any enrolled second factor for
//!   an IP-bound HttpOnly session. Writes check the origin and CSRF token.
//!   Bearer automation is policy-controlled and disabled by MFA enrollment.
//! - The listener speaks HTTP/1 only, closes a connection whose request head
//!   does not arrive within 15 seconds, and serves at most 64 connections at
//!   once (`api::serve_http1`).
//! - The UI loads embedded scripts and styles from the same origin. Public
//!   probes return small liveness or readiness reports.
//! - The TOML view omits comments and masks recognized secrets. The general
//!   editor accepts existing, editable settings only.
//! - Profile writes are validated with the embedder's loader, backed up to
//!   `<profile>.bak`, and applied atomically. Profile changes take effect
//!   at restart. Console access policy changes take effect immediately.
//!
//! # Fail-closed policy
//!
//! The console never fabricates data: reports the embedder does not supply
//! surface as absent (`wallet: null`, `signers.enabled: false`, ...), and
//! the dynamic snapshot reports `stale: true` when the status pump stops.

mod access;
mod council_analysis;
pub use access::AdminAccessOptions;
pub mod api;
pub mod auth;
pub mod config_api;
mod pool;
pub use pool::AdminMempool;
pub mod state;

pub use state::{
    AccountInfo, AdminAction, AdminActions, AdminServerConfig, AdminSigning, AdminSources, BanInfo,
    ConfigSource, ConfigValidator, DynamicStatus, JsonSource, JsonValue, KeySecurity, KeysReport,
    KeysSource, LogEntry, LogsReport, LogsSource, MIN_STATIC_TOKEN_LEN, MetricsSource,
    NodeSnapshot, NodeSnapshotStore, PeerInfo, PeerTable, PeerTableStore, PrincipalInfo,
    SignerProviderInfo, SignersReport, SigningStage, TeeReport, WalletInfo, validate_admin_config,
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
    /// An ephemeral local credential could not be delivered to the operator.
    #[error("cannot deliver the console token, configure --admin-token-file: {0}")]
    Credential(#[source] std::io::Error),
}

#[cfg(test)]
mod tests;
