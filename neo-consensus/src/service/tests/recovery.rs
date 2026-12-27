#![allow(dead_code, unused_imports)]

use super::super::helpers::{
    compute_header_hash, compute_merkle_root, compute_next_consensus_address,
};
use super::helpers::{create_validators_with_keys, sign_commit, sign_payload};
use crate::ConsensusMessageType;
use crate::messages::{
    ChangeViewMessage, ChangeViewPayloadCompact, CommitMessage, CommitPayloadCompact,
    ConsensusPayload, PreparationPayloadCompact, PrepareRequestMessage, PrepareResponseMessage,
    RecoveryMessage, RecoveryRequestMessage,
};
use crate::{ChangeViewReason, ConsensusEvent, ConsensusService};
use neo_primitives::UInt256;
use neo_vm::ScriptBuilder;
use tokio::sync::mpsc;

mod part_1;
mod part_2;
mod rejoin;

pub(super) fn invocation_script(signature: &[u8]) -> Vec<u8> {
    let mut builder = ScriptBuilder::new();
    builder.emit_push(signature);
    builder.to_array()
}
