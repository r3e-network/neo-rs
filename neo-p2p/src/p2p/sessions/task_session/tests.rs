use super::*;

fn block_hash_at(index: u32) -> UInt256 {
    let mut bytes = [0u8; 32];
    bytes[..4].copy_from_slice(&index.to_le_bytes());
    UInt256::from(bytes)
}

#[test]
fn supplied_height_leaves_the_queued_requests() {
    let mut session = TaskSession::new(&VersionPayload::default());
    session.note_index_request(10, 3);
    session.note_index_request(20, 4);

    // The first height of a request moves its start, a middle height
    // splits it and the last height shortens it.
    session.note_height_supplied(10);
    session.note_height_supplied(22);
    assert_eq!(session.pending_index_request(), Some((11, 2)));
    assert_eq!(
        session.queued_request_count(),
        2,
        "split fragments share the same wire request ID"
    );
    session.note_height_supplied(23);
    assert_eq!(session.queued_request_count(), 2);
    assert_eq!(
        session.pending_index_request(),
        Some((11, 2)),
        "the request that ran empty leaves the queue"
    );

    // A height supplied at the end of the first request shortens it, the
    // first height removes it.
    session.note_height_supplied(12);
    assert_eq!(session.queued_request_count(), 2);
    assert_eq!(session.pending_index_request(), Some((11, 1)));
    session.note_height_supplied(11);
    assert_eq!(session.queued_request_count(), 1);
    assert_eq!(
        session.pending_index_request(),
        Some((20, 2)),
        "the request behind is waited for from its first height"
    );
    session.note_height_supplied(21);
    assert_eq!(session.pending_index_request(), Some((20, 1)));
}

#[test]
fn test_split_request_id_count() {
    let mut session = TaskSession::new(&VersionPayload::default());
    session.note_index_request(100, 10);
    session.note_height_supplied(105);
    assert_eq!(session.queued_request_count(), 1);
    session.note_block_arrived(101);
    assert_eq!(session.queued_request_count(), 0);
}

#[test]
fn received_block_budget_is_enforced_and_released() {
    let mut session = TaskSession::new(&VersionPayload::default());

    for index in 0..TaskSession::MAX_RECEIVED_BLOCKS as u32 {
        assert!(session.store_received_block(index, block_hash_at(index)));
    }
    assert_eq!(
        session.received_block.len(),
        TaskSession::MAX_RECEIVED_BLOCKS
    );
    assert!(
        !session.store_received_block(
            TaskSession::MAX_RECEIVED_BLOCKS as u32,
            block_hash_at(TaskSession::MAX_RECEIVED_BLOCKS as u32)
        ),
        "a full per-peer cache must reject new blocks"
    );

    let bytes_before = session.received_block_bytes();
    assert!(session.remove_received_block(0).is_some());
    assert!(session.received_block_bytes() < bytes_before);
    assert!(
        session.store_received_block(
            TaskSession::MAX_RECEIVED_BLOCKS as u32,
            block_hash_at(TaskSession::MAX_RECEIVED_BLOCKS as u32)
        ),
        "space freed by persistence/removal must be reusable"
    );
}

#[test]
fn full_received_block_cache_keeps_the_lower_index() {
    let mut session = TaskSession::new(&VersionPayload::default());
    let start = 1_000u32;
    for index in start..start + TaskSession::MAX_RECEIVED_BLOCKS as u32 {
        assert!(session.store_received_block(index, block_hash_at(index)));
    }

    let bytes_before = session.received_block_bytes();
    let incoming = start - 1;
    assert!(
        session.store_received_block(incoming, block_hash_at(incoming)),
        "a nearer block must displace the highest retained index"
    );
    let highest = start + TaskSession::MAX_RECEIVED_BLOCKS as u32 - 1;
    assert!(session.received_block.contains_key(&incoming));
    assert!(!session.received_block.contains_key(&highest));
    assert_eq!(
        session.received_block.len(),
        TaskSession::MAX_RECEIVED_BLOCKS
    );
    assert_eq!(session.received_block_bytes(), bytes_before);
    assert!(session.received_block_budget_exhausted());

    assert!(
        !session.store_received_block(highest, block_hash_at(highest)),
        "a higher block must not displace the persist frontier"
    );
    assert!(session.received_block.contains_key(&incoming));
    assert_eq!(session.received_block_bytes(), bytes_before);
}

#[test]
fn reserve_slot_drops_highest_block_above_the_needed_height() {
    let mut session = TaskSession::new(&VersionPayload::default());
    let start = 5_000u32;
    for index in start..start + TaskSession::MAX_RECEIVED_BLOCKS as u32 {
        assert!(session.store_received_block(index, block_hash_at(index)));
    }
    assert!(session.reserve_received_block_slot_for(501));
    assert!(session.received_block.is_empty());
    assert!(!session.received_block_budget_exhausted());
    assert_eq!(session.received_block_bytes(), 0);
}
