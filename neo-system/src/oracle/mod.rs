//! Host-node Oracle service binding (`NeoSystem` adapters over `neo-oracle`).
//!
//! The generic Oracle service engine, protocol clients, JSONPath filter, SSRF
//! resolver, and port traits live in the `neo-oracle` crate. This module owns
//! only the concrete [`OracleService`] runtime wired to `NeoSystem` and its
//! host-node port adapters.

pub mod host;
mod host_adapters;

pub use host::OracleService;
pub use neo_oracle::{OracleServiceError, OracleServiceSettings};
