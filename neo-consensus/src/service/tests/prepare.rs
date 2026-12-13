#![allow(dead_code, unused_imports)]
use super::helpers::{create_validators_with_keys, sign_commit, sign_payload};
use crate::messages::{
    CommitMessage, ConsensusPayload, PrepareRequestMessage, PrepareResponseMessage,
};
use crate::{ConsensusError, ConsensusMessageType};
use crate::{ConsensusEvent, ConsensusService};
use neo_cryptography::MerkleTree;
use neo_primitives::UInt256;
use tokio::sync::mpsc;

fn fire_initial_primary_timer(service: &mut ConsensusService) {
    let timeout_at = service.context().view_start_time + service.context().get_timeout() + 1;
    service
        .on_timer_tick(timeout_at)
        .expect("initial primary timer");
}

use super::super::helpers::{
    compute_header_hash, compute_merkle_root, compute_next_consensus_address,
};

fn broadcast_change_view_reason(
    rx: &mut mpsc::Receiver<ConsensusEvent>,
) -> Option<crate::ChangeViewReason> {
    std::iter::from_fn(|| rx.try_recv().ok()).find_map(|ev| {
        if let ConsensusEvent::BroadcastMessage(p) = ev
            && p.message_type == ConsensusMessageType::ChangeView
        {
            crate::messages::ChangeViewMessage::deserialize(
                &p.data,
                p.block_index,
                p.view_number,
                p.validator_index,
            )
            .ok()
            .map(|m| m.reason)
        } else {
            None
        }
    })
}

mod part_1;
mod part_2;
