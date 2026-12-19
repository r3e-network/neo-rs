// Copyright (C) 2015-2025 The Neo Project.
// Licensed under the MIT License. See LICENSE file for details.
use neo_primitives::UInt256;
use neo_primitives::codec::impl_serializable;
use serde::{Deserialize, Serialize};

/// A transaction conflict declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conflicts {
    /// The conflicting transaction hash.
    pub hash: UInt256,
}
impl Conflicts {
    /// Creates a conflict declaration.
    pub fn new(hash: UInt256) -> Self {
        Self { hash }
    }
}
impl_serializable! { struct Conflicts { hash: UInt256, } }
