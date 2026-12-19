//! Protocol constants and result types for the NeoFS Object API client.

use super::super::proto::neo::fs::v2::{container, object, refs};
use crate::state_service::oracle::neofs_client::ids::{ContainerId, ObjectId};

/// Meta-header API version reported to storage nodes: 2.17, the protocol
/// level of the vendored `neo.fs.v2` protos. Requests below 2.25 use the
/// three-signature verification matryoshka, and servers attach response
/// verification headers to `<= 2.17` requests.
pub const API_VERSION_MAJOR: u32 = 2;
/// Meta-header minor API version reported to NeoFS storage nodes (`2.17`).
pub const API_VERSION_MINOR: u32 = 17;

/// Request TTL: maximum number of intermediate nodes in the route (the SDK
/// default meta header value).
pub const REQUEST_TTL: u32 = 2;

/// Upper bound of one SearchV2 page (`SearchV2Request.Body.count`).
pub const SEARCH_PAGE_SIZE_MAX: u32 = 1_000;

/// Status code: request processed successfully.
pub const STATUS_OK: u32 = 0;
/// Status code: wrong NeoFS network magic (`CommonFail`, section 1).
pub const STATUS_WRONG_MAGIC_NUMBER: u32 = 1_025;
/// Status code: access denied by ACL (object section 2, code 0).
pub const STATUS_ACCESS_DENIED: u32 = 2_048;
/// Status code: object not found in container.
pub const STATUS_OBJECT_NOT_FOUND: u32 = 2_049;
/// Status code: object marked as deleted.
pub const STATUS_OBJECT_ALREADY_REMOVED: u32 = 2_052;
/// Status code: container not found (container section 3, code 0).
pub const STATUS_CONTAINER_NOT_FOUND: u32 = 3_072;

/// Full GET result: object metadata plus the assembled payload.
#[derive(Debug, Clone)]
pub struct NeoFsObject {
    /// Object ID reported by the server (SDK `object.Object.GetID`).
    pub object_id: Option<ObjectId>,
    /// Verified signature over the serialized object ID.
    pub signature: Option<refs::Signature>,
    /// Object header.
    pub header: Option<object::Header>,
    /// Payload bytes from all response chunks, in receiving order.
    pub payload: Vec<u8>,
}

/// One SearchV2 result row: object ID plus the values of the requested
/// attributes (SDK `client.SearchResultItem`).
#[derive(Debug, Clone)]
pub struct SearchResultItem {
    /// Matching object ID.
    pub id: ObjectId,
    /// Values of the attributes requested in `NeoFsClient::search`.
    pub attributes: Vec<String>,
}

/// CONTAINER GET result: the container definition with its user attributes
/// (SDK `container.Container`).
#[derive(Debug, Clone)]
pub struct NeoFsContainer {
    /// The requested container ID.
    pub container_id: ContainerId,
    /// Full protobuf container (attributes, placement policy, basic ACL).
    pub container: container::Container,
}

impl NeoFsContainer {
    /// The value of a user attribute, if present (SDK `Container.Attribute`).
    pub fn attribute(&self, key: &str) -> Option<&str> {
        self.container
            .attributes
            .iter()
            .find(|attribute| attribute.key == key)
            .map(|attribute| attribute.value.as_str())
    }
}
