//! NeoFS storage-network client for the neo-rs full node.
//!
//! Ports the neofs helpers of neo-go (`pkg/services/helpers/neofs`) and the
//! essential neofs-sdk-go v1.0.0-rc.24 surface: `neofs:` URI addressing,
//! 32-byte container/object IDs with base58 validation, the RFC 6979
//! deterministic signer and Neo3 user IDs, the flat node pool with the
//! helper's timeout constants, and — behind the `grpc` feature — a signed
//! client for the `neo.fs.v2.object` service.

pub mod address;
pub mod error;
pub mod ids;
pub mod pool;
pub mod range;
pub mod retry;
pub mod signer;
pub mod uri;

#[cfg(feature = "grpc")]
pub mod grpc;

pub use address::ObjectAddress;
pub use error::{NeoFsError, NeoFsResult};
pub use ids::{ContainerId, ObjectId};
pub use pool::{Pool, PoolConfig};
pub use range::parse_range;
pub use signer::{NeoFsSigner, UserId};
pub use uri::{ParsedUri, UriCommand, parse_neofs_uri, resolve_command};
