use crate::p2p::PeerFault;
use crate::p2p::error::HashComputationError;
use crate::p2p::payloads::block::Block;
use neo_primitives::UInt256;

#[derive(Debug, Clone)]
pub(super) enum IncomingBlockOutcome {
    Store {
        index: u32,
        hash: UInt256,
    },
    KeepExisting,
    Disconnect {
        index: u32,
        reason: IncomingBlockDisconnect,
        hash_error: Option<HashComputationError>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IncomingBlockDisconnect {
    InvalidIncomingHash,
    ConflictingBlock,
}

impl IncomingBlockDisconnect {
    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::InvalidIncomingHash => "invalid block hash",
            Self::ConflictingBlock => "conflicting block received",
        }
    }

    /// The fault the sending peer committed, when the verdict is about the
    /// block it sent rather than about the copy held on our side.
    pub(super) fn fault(self) -> Option<PeerFault> {
        match self {
            // It arrived, so it was not unserializable garbage; it conflicts
            // with another copy of the same height.
            Self::ConflictingBlock => Some(PeerFault::InvalidBlock),
            Self::InvalidIncomingHash => Some(PeerFault::InvalidMessage),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PersistedBlockMatch {
    Matches,
    Mismatch,
}

pub(super) fn validate_incoming_block(
    block: &Block,
    existing_hash: Option<&UInt256>,
) -> IncomingBlockOutcome {
    let index = block.index();
    let incoming_hash = match block.try_hash() {
        Ok(hash) => hash,
        Err(error) => {
            return IncomingBlockOutcome::Disconnect {
                index,
                reason: IncomingBlockDisconnect::InvalidIncomingHash,
                hash_error: Some(error.into()),
            };
        }
    };

    let Some(&existing_hash) = existing_hash else {
        return IncomingBlockOutcome::Store {
            index,
            hash: incoming_hash,
        };
    };

    if existing_hash == incoming_hash {
        IncomingBlockOutcome::KeepExisting
    } else {
        IncomingBlockOutcome::Disconnect {
            index,
            reason: IncomingBlockDisconnect::ConflictingBlock,
            hash_error: None,
        }
    }
}

pub(super) fn persisted_block_hash(block: &Block) -> Result<UInt256, HashComputationError> {
    block.computed_hash().map_err(HashComputationError::from)
}

pub(super) fn match_persisted_block(
    stored_hash: UInt256,
    persisted_hash: &UInt256,
) -> PersistedBlockMatch {
    if stored_hash == *persisted_hash {
        PersistedBlockMatch::Matches
    } else {
        PersistedBlockMatch::Mismatch
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{block_hash, block_with_index_and_nonce};
    use super::*;

    #[test]
    fn incoming_block_without_cached_copy_is_stored() {
        let block = block_with_index_and_nonce(7, 1);
        let expected_hash = block_hash(&block);

        let outcome = validate_incoming_block(&block, None);

        assert!(matches!(
            outcome,
            IncomingBlockOutcome::Store { index: 7, hash } if hash == expected_hash
        ));
    }

    #[test]
    fn incoming_block_matching_cached_copy_is_kept() {
        let block = block_with_index_and_nonce(7, 1);
        let cached_hash = block_hash(&block);

        let outcome = validate_incoming_block(&block, Some(&cached_hash));

        assert!(matches!(outcome, IncomingBlockOutcome::KeepExisting));
    }

    #[test]
    fn incoming_block_conflicting_with_cached_copy_disconnects() {
        let block = block_with_index_and_nonce(7, 1);
        let cached_hash = block_hash(&block_with_index_and_nonce(7, 2));

        let outcome = validate_incoming_block(&block, Some(&cached_hash));

        assert!(matches!(
            outcome,
            IncomingBlockOutcome::Disconnect {
                index: 7,
                reason: IncomingBlockDisconnect::ConflictingBlock,
                hash_error: None,
            }
        ));
    }

    #[test]
    fn persisted_block_match_compares_hashes() {
        let block = block_with_index_and_nonce(7, 1);
        let hash = block_hash(&block);
        let conflicting_hash = block_hash(&block_with_index_and_nonce(7, 2));

        assert_eq!(
            match_persisted_block(hash, &hash),
            PersistedBlockMatch::Matches
        );
        assert_eq!(
            match_persisted_block(hash, &conflicting_hash),
            PersistedBlockMatch::Mismatch
        );
    }

    #[test]
    fn disconnect_fault_blames_the_peer_only_for_its_own_block() {
        assert_eq!(
            IncomingBlockDisconnect::ConflictingBlock.fault(),
            Some(PeerFault::InvalidBlock)
        );
        assert_eq!(
            IncomingBlockDisconnect::InvalidIncomingHash.fault(),
            Some(PeerFault::InvalidMessage)
        );
    }
}
