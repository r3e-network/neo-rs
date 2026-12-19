//! NeoFS object addressing: a container/object ID pair (SDK `oid.Address`).

use crate::state_service::oracle::neofs_client::error::NeoFsError;
use crate::state_service::oracle::neofs_client::ids::{ContainerId, ObjectId, impl_base58_fmt};

/// A NeoFS object address: container ID plus object ID.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct ObjectAddress {
    /// Container that holds the object.
    pub container: ContainerId,
    /// Object within the container.
    pub object: ObjectId,
}

impl ObjectAddress {
    /// Decodes the SDK string form `"<container>/<object>"`.
    pub fn from_base58(value: &str) -> Result<Self, NeoFsError> {
        let (container, object) = value.split_once('/').ok_or(NeoFsError::MissingObject)?;
        Ok(Self {
            container: ContainerId::from_base58(container)?,
            object: ObjectId::from_base58(object)?,
        })
    }

    /// Encodes the SDK string form `"<container>/<object>"`.
    pub fn to_base58(&self) -> String {
        format!("{}/{}", self.container.to_base58(), self.object.to_base58())
    }
}

impl_base58_fmt!(ObjectAddress);
