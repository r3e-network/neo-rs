// Copyright (c) 2024 R3E Network
// Licensed under the MIT License. See LICENSE file for details.

//! Engine-agnostic chain persistence and inventory relay event structs shared
//! between `neo-execution`, `neo-p2p`, and `neo-system`.

use crate::payloads::Block;
use neo_primitives::{InventoryType, UInt256, VerifyResult};
use std::sync::Arc;

/// Outcome of relaying one inventory item.
///
/// Mirrors C# `RelayResult`. Delivered back directly to the submitting peer or
/// RPC caller, and published on the system event bus.
#[derive(Debug, Clone)]
pub struct RelayOutcome {
    /// Type of inventory that was relayed.
    pub inventory_type: InventoryType,
    /// Hash of the relayed inventory.
    pub hash: UInt256,
    /// Optional block index context.
    pub block_index: Option<u32>,
    /// Verification result of the relay.
    pub result: VerifyResult,
}

/// Event emitted after a block has been persisted successfully.
#[derive(Debug, Clone)]
pub struct PersistCompleted {
    /// Block that was committed.
    pub block: Arc<Block>,
}

/// Event emitted when block persistence fails.
#[derive(Debug, Clone)]
pub struct PersistFailed {
    /// Block whose persistence failed.
    pub block: Arc<Block>,
    /// Error message describing the persistence failure.
    pub error: String,
}
