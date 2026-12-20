//! Oracle service engine for Neo N3 nodes (parity with
//! `Neo.Plugins.OracleService`).
//!
//! This crate owns the host-agnostic Oracle service engine, protocol clients
//! (HTTPS with SSRF protection, NeoFS REST/gRPC), JSONPath filtering, request
//! deduplication, pending-response journal, and response-transaction domain
//! rules expressed over the narrow port traits in [`ports`].
//!
//! Host nodes (such as `neo-system`) supply concrete adapters for the ledger,
//! wallet, signer, transaction builder, relay, and signature verifier.

#![forbid(unsafe_code)]

pub mod dedup;
pub mod error;
pub mod filter;
pub mod host;
mod host_adapters;
pub mod https;
mod jpath;
pub mod neofs;
pub mod ports;
pub mod request;
pub mod response_tx;
pub mod security;
pub mod service;
pub mod settings;

pub use dedup::{
    DEDUP_CACHE_TTL, ExpiringSet, ExpiryBoundary, FINISHED_CACHE_TTL, OracleDedupState,
};
pub use error::OracleServiceError;
pub use filter::{FILTER_MAX_NEST, filter_json};
pub use host::OracleService;
pub use https::OracleHttpsProtocol;
pub use neofs::OracleNeoFsProtocol;
pub use ports::{
    OracleSigner, OracleSnapshot, OracleWallet, ResponseTxBuilder, ResponseTxHost,
    SignatureVerifier, SnapshotFactory, TxRelay, VerificationOutcome,
};
pub use request::OracleRequest;
pub use response_tx::{HEADER_SIZE, create_response_tx};
pub use security::{
    SsrfBlockedError, SsrfGuardDnsResolver, ValidatedHostAddresses, is_internal_ip,
    is_localhost_name, is_ssrf_blocked_error, validate_url_for_ssrf,
    validated_external_addresses,
};
pub use service::{
    MAX_PENDING_QUEUE_SIZE, MAX_TASK_PENDING_TIME, OracleService as OracleEngine, OracleStatus,
};
pub use settings::{
    DEFAULT_ORACLE_REQUEST_TIMEOUT, MAX_ORACLE_RESPONSE_SIZE, OracleServiceSettings,
};
