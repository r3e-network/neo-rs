//! NeoFS storage-network client for the neo-rs full node.
//!
//! Ports the neofs helpers of neo-go (`pkg/services/helpers/neofs`) and the
//! essential neofs-sdk-go v1.0.0-rc.24 surface: `neofs:` URI addressing,
//! 32-byte container/object IDs with base58 validation, the RFC 6979
//! deterministic signer and Neo3 user IDs, the flat node pool with the
//! helper's timeout constants, and — behind the `neofs-grpc` feature — a signed
//! client for the `neo.fs.v2.object` and `neo.fs.v2.container` services.

#![forbid(unsafe_code)]

pub mod address;
pub mod error;
pub mod ids;
pub mod pool;
pub mod range;
pub mod retry;
pub mod signer;
pub mod uri;

#[cfg(feature = "neofs-grpc")]
pub mod grpc;

pub use address::ObjectAddress;
pub use error::NeoFsError;
pub use ids::{ContainerId, ObjectId};
pub use pool::Pool;
pub use signer::NeoFsSigner;
pub use uri::{UriCommand, parse_neofs_uri, resolve_command};
