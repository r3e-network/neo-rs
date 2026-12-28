//! gRPC access to NeoFS storage nodes (the `neo.fs.v2` API).
//!
//! Enabled by the crate's `neofs-grpc` feature. [`client::NeoFsClient`] speaks
//! the `neo.fs.v2.object` service. [`local_membership`] reads the loopback
//! node's netmap status. [`proto`] re-exports the generated protobuf types
//! so callers can build filters or inspect headers.

/// Generated `neo.fs.v2` protobuf types (tonic/prost include shim, mirroring
/// the neo-oracle NEP stack layout).
#[allow(
    clippy::doc_overindented_list_items,
    clippy::doc_lazy_continuation,
    clippy::large_enum_variant,
    clippy::enum_variant_names,
    clippy::module_inception,
    clippy::result_large_err,
    dead_code
)]
pub mod proto {
    /// Shared references, identifiers, and signature types.
    pub mod neo {
        /// NeoFS API v2.
        pub mod fs {
            /// NeoFS API v2 packages.
            pub mod v2 {
                /// Object service (GET/PUT/HEAD/SEARCH and object types).
                pub mod object {
                    tonic::include_proto!("neo.fs.v2.object");
                }
                /// Container service (GET/LIST and container attributes).
                pub mod container {
                    tonic::include_proto!("neo.fs.v2.container");
                }
                /// Netmap types referenced by container placement policies.
                pub mod netmap {
                    tonic::include_proto!("neo.fs.v2.netmap");
                }
                /// Shared references and signature types.
                pub mod refs {
                    tonic::include_proto!("neo.fs.v2.refs");
                }
                /// Session tokens and request/response headers.
                pub mod session {
                    tonic::include_proto!("neo.fs.v2.session");
                }
                /// Access-control types (bearer tokens).
                pub mod acl {
                    tonic::include_proto!("neo.fs.v2.acl");
                }
                /// Status codes.
                pub mod status {
                    tonic::include_proto!("neo.fs.v2.status");
                }
            }
        }
    }
}

pub mod client;
mod membership;

pub use client::{
    NeoFsClient, NeoFsContainer, NeoFsObject, SearchResultItem, get_from_pool, number_ge_filter,
    string_eq_filter, verify_object_identity_and_signature,
};
pub use membership::{LocalMembership, MembershipSnapshot, local_membership};
