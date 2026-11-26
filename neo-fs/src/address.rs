//! NeoFS object addressing: a container/object ID pair (SDK `oid.Address`).

use crate::error::NeoFsError;
use crate::ids::{ContainerId, ObjectId};

/// A NeoFS object address: container ID plus object ID.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct ObjectAddress {
    /// Container that holds the object.
    pub container: ContainerId,
    /// Object within the container.
    pub object: ObjectId,
}

impl ObjectAddress {
    /// Builds an address from its parts.
    pub fn new(container: ContainerId, object: ObjectId) -> Self {
        Self { container, object }
    }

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

impl std::fmt::Debug for ObjectAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ObjectAddress({})", self.to_base58())
    }
}

impl std::fmt::Display for ObjectAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.to_base58())
    }
}
