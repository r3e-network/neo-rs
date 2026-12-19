#![allow(dead_code, unused_imports)]

use super::super::*;
use super::*;
use crate::NeoSystem;
use crate::network::p2p::payloads::{block::Block as PayloadBlock, transaction::Transaction};
use neo_execution::ledger::{
    BlockCacheBudget, BlockCacheReservation, MAX_UNVERIFIED_CACHE_BYTES, MAX_UNVERIFIED_CACHE_SIZE,
    MAX_UNVERIFIED_CANDIDATES_PER_HEIGHT, RetainedBlock, execution_block_cache_cost,
};
use neo_protocol::witness::Witness;
use neo_vm::OpCode;
use std::collections::{BTreeMap, HashSet};

#[tokio::test]
async fn every_way_out_of_the_actor_caches_returns_the_bytes() {
    let block_cost = cost(&far_block(10));
    let budget = BlockCacheBudget::new(16 * block_cost);
    let ledger = Arc::new(LedgerContext::with_capacities_and_budget(
        64,
        8,
        Arc::clone(&budget),
    ));
    let blockchain = Blockchain::new(Arc::clone(&ledger));

    // Three candidates at one height, then a fourth that evicts the oldest.
    let candidates: Vec<Arc<Block>> = (0..4)
        .map(|extra| sized_block(10, FAR_SCRIPT_LEN + extra))
        .collect();
    for candidate in &candidates {
        blockchain.add_unverified_block(Arc::clone(candidate)).await;
        audit(&blockchain, 0);
    }
    assert_eq!(
        blockchain.cache.unverified_block_count(),
        MAX_UNVERIFIED_CANDIDATES_PER_HEIGHT
    );
    assert_eq!(
        budget.retained(),
        candidates[1..]
            .iter()
            .map(|block| cost(block))
            .sum::<usize>()
    );

    // A duplicate is not charged a second time.
    blockchain
        .add_unverified_block(Arc::clone(&candidates[3]))
        .await;
    assert_eq!(
        blockchain.cache.unverified_block_count(),
        MAX_UNVERIFIED_CANDIDATES_PER_HEIGHT
    );
    assert_eq!(
        budget.retained(),
        candidates[1..]
            .iter()
            .map(|block| cost(block))
            .sum::<usize>()
    );
    audit(&blockchain, 0);

    // Removal of a whole height.
    blockchain.add_unverified_block(far_block(20)).await;
    assert!(blockchain.cache.remove_unverified_index(10).is_some());
    audit(&blockchain, 0);
    assert_eq!(budget.retained(), block_cost);

    // A verified cache entry handed over to its taker, then dropped.
    let verified = far_block(30);
    let entry = blockchain
        .cache
        .retain(
            Arc::clone(&verified),
            verified.hash(),
            blockchain.ledger.as_ref(),
        )
        .expect("verified block fits");
    blockchain.cache.insert_verified(entry);
    audit(&blockchain, 0);
    assert!(blockchain.cache.take_verified_at_index(31).is_none());
    let taken = blockchain
        .cache
        .take_verified_at_index(30)
        .expect("block cached at height 30");
    assert!(blockchain.cache.verified_is_empty());
    assert_eq!(budget.retained(), 2 * block_cost);
    drop(taken);
    assert_eq!(budget.retained(), block_cost);

    // Dropping the actor returns what it still held; dropping the ledger
    // context returns the bodies.
    ledger
        .insert_block(sized_payload(1, FAR_SCRIPT_LEN))
        .expect("persisted body");
    assert_eq!(budget.retained(), 2 * block_cost);
    drop(blockchain);
    assert_eq!(budget.retained(), ledger.cached_block_bytes());
    assert_eq!(budget.retained(), block_cost);
    drop(ledger);
    assert_eq!(budget.retained(), 0);
}

#[tokio::test]
async fn refused_block_leaves_every_cache_as_it_was() {
    let (blockchain, block_cost) = actor_with_every_tier_occupied().await;
    let budget = Arc::clone(blockchain.cache.budget());
    let before = cache_contents(&blockchain);

    // A block at height 25 may displace the stale block, the body and the
    // block at height 30, but not the blocks at heights 10 and 20. It is one
    // byte larger than all it may displace and the free room together.
    let newcomer = block_costing(25, budget.available() + 3 * block_cost + 1);
    assert!(cost(&newcomer) <= budget.limit());

    blockchain.add_unverified_block(Arc::clone(&newcomer)).await;
    assert_eq!(cache_contents(&blockchain), before);

    // The admission step of a verified block refuses it the same way.
    assert!(
        blockchain
            .cache
            .retain(
                Arc::clone(&newcomer),
                newcomer.hash(),
                blockchain.ledger.as_ref(),
            )
            .is_none()
    );
    assert_eq!(cache_contents(&blockchain), before);
    audit(&blockchain, 0);
}

#[tokio::test]
async fn block_that_fits_only_by_combining_tiers_is_admitted() {
    // A block at height 15 may displace the stale block, the body and the
    // blocks at heights 20 and 30. This one fits exactly when the first two
    // and the highest block go, so the block at height 20 stays.
    let (blockchain, block_cost) = actor_with_every_tier_occupied().await;
    let budget = Arc::clone(blockchain.cache.budget());
    let newcomer = block_costing(15, budget.available() + 3 * block_cost);
    blockchain.add_unverified_block(Arc::clone(&newcomer)).await;
    assert_eq!(unverified_heights(&blockchain), [10, 15, 20]);
    assert!(blockchain.cache.verified_is_empty());
    assert_eq!(blockchain.ledger.cached_block_count(), 0);
    assert_eq!(budget.available(), 0);
    audit(&blockchain, 0);

    // This one fits exactly when everything it may displace goes.
    let (blockchain, block_cost) = actor_with_every_tier_occupied().await;
    let budget = Arc::clone(blockchain.cache.budget());
    let newcomer = block_costing(15, budget.available() + 4 * block_cost);
    blockchain.add_unverified_block(Arc::clone(&newcomer)).await;
    assert_eq!(unverified_heights(&blockchain), [10, 15]);
    assert!(blockchain.cache.verified_is_empty());
    assert_eq!(blockchain.ledger.cached_block_count(), 0);
    assert_eq!(budget.available(), 0);
    audit(&blockchain, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn verified_block_is_refused_before_anything_is_given_up_for_it() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("neo system");
    let mut blockchain = Blockchain::new(system.ledger_context());
    blockchain.system_context = Some(system.context());
    let ledger = system.ledger_context();
    let budget = ledger.block_cache_budget();

    let chain = chain_with_large_second_block();
    announce_headers(&system.context(), &chain);
    let (second, third) = (Arc::clone(&chain[1]), Arc::clone(&chain[2]));

    // Block 3 is cached first, in both actor caches under one reservation.
    // What is left of the budget and block 3 together are exactly the room
    // block 2 needs.
    let ballast = leave_headroom(&ledger, cost(&second));
    assert_eq!(
        blockchain.on_new_block(Arc::clone(&third), true).await,
        VerifyResult::Succeed
    );
    assert!(blockchain.cache.contains_verified(&third.hash()));
    assert_eq!(unverified_heights(&blockchain), [3]);

    // With one byte of that room taken, giving up block 3 would not be
    // enough, so block 3 stays.
    let taken = budget.try_reserve(1).expect("one byte fits");
    let before = cache_contents(&blockchain);
    assert_eq!(
        blockchain.on_new_block(Arc::clone(&second), true).await,
        VerifyResult::OutOfMemory
    );
    assert_eq!(cache_contents(&blockchain), before);
    audit(&blockchain, ballast.bytes() + taken.bytes());

    drop(taken);
    assert_eq!(
        blockchain.on_new_block(Arc::clone(&second), true).await,
        VerifyResult::Succeed
    );
    assert!(blockchain.cache.contains_verified(&second.hash()));
    assert!(!blockchain.cache.contains_verified(&third.hash()));
    assert_eq!(unverified_heights(&blockchain), [2]);
    assert_eq!(budget.available(), 0);
    audit(&blockchain, ballast.bytes());
}

#[tokio::test]
async fn refused_block_does_not_displace_a_candidate_at_its_own_height() {
    let block_cost = cost(&far_block(10));
    let candidates: Vec<Arc<Block>> = (0..MAX_UNVERIFIED_CANDIDATES_PER_HEIGHT)
        .map(|extra| sized_block(10, FAR_SCRIPT_LEN + extra))
        .collect();
    let candidates_cost: usize = candidates.iter().map(|block| cost(block)).sum();
    let blockchain = actor_with_budget(2 * block_cost + candidates_cost + block_cost / 2);
    let budget = Arc::clone(blockchain.cache.budget());

    // Height 10 holds as many candidates as a height may, beside a lower and
    // a higher block.
    blockchain.add_unverified_block(far_block(5)).await;
    for candidate in &candidates {
        blockchain.add_unverified_block(Arc::clone(candidate)).await;
    }
    blockchain.add_unverified_block(far_block(20)).await;
    assert_eq!(budget.available(), block_cost / 2);
    let before = cache_contents(&blockchain);

    // Another block for height 10 would take the place of the oldest
    // candidate and may displace the block at height 20. One byte more than
    // those two and the free room together: nothing is touched.
    let room = budget.available() + cost(&candidates[0]) + block_cost;
    blockchain
        .add_unverified_block(block_costing(10, room + 1))
        .await;
    assert_eq!(cache_contents(&blockchain), before);

    // Exactly that much: the oldest candidate and the higher block go.
    let newcomer = block_costing(10, room);
    blockchain.add_unverified_block(Arc::clone(&newcomer)).await;
    assert_eq!(unverified_heights(&blockchain), [5, 10]);
    let cached: Vec<UInt256> = blockchain
        .cache
        .unverified_candidates(10)
        .expect("height cached")
        .iter()
        .map(|candidate| candidate.hash)
        .collect();
    assert_eq!(
        cached,
        [candidates[1].hash(), candidates[2].hash(), newcomer.hash()]
    );
    assert_eq!(budget.available(), 0);
    audit(&blockchain, 0);
}

#[tokio::test]
async fn block_the_unverified_byte_cap_cannot_take_evicts_nothing() {
    let blockchain = actor_with_budget(neo_execution::ledger::DEFAULT_BLOCK_CACHE_BUDGET_BYTES);
    let block_cost = cost(&far_block(20));

    // The unverified cache holds a block above height 20 and, below it, all
    // the bytes it may hold less the cost of one block.
    park_stand_in(&blockchain, 10, MAX_UNVERIFIED_CACHE_BYTES - block_cost);
    blockchain
        .add_unverified_block(sized_block(30, FAR_SCRIPT_LEN / 2))
        .await;
    assert_eq!(unverified_heights(&blockchain), [10, 30]);
    let before = cache_contents(&blockchain);

    // One byte too large for the cap even without the block above it.
    blockchain
        .add_unverified_block(block_costing(20, block_cost + 1))
        .await;
    assert_eq!(cache_contents(&blockchain), before);

    // A block the cap can take once the block above it is gone.
    blockchain.add_unverified_block(far_block(20)).await;
    assert_eq!(unverified_heights(&blockchain), [10, 20]);
    assert_eq!(
        blockchain.cache.unverified_bytes(),
        MAX_UNVERIFIED_CACHE_BYTES
    );
    audit(&blockchain, 0);
}

#[tokio::test]
async fn unverified_byte_cap_is_measured_without_the_candidate_a_block_replaces() {
    let blockchain = actor_with_budget(neo_execution::ledger::DEFAULT_BLOCK_CACHE_BUDGET_BYTES);

    // Height 10 holds as many candidates as a height may and, with them,
    // every byte the unverified cache may hold.
    let oldest = sized_block(10, FAR_SCRIPT_LEN + 1);
    let newest = sized_block(10, FAR_SCRIPT_LEN + 5);
    blockchain.add_unverified_block(Arc::clone(&oldest)).await;
    park_stand_in(
        &blockchain,
        10,
        MAX_UNVERIFIED_CACHE_BYTES - cost(&oldest) - cost(&newest),
    );
    blockchain.add_unverified_block(Arc::clone(&newest)).await;
    assert_eq!(
        blockchain.cache.unverified_bytes(),
        MAX_UNVERIFIED_CACHE_BYTES
    );
    let before = cache_contents(&blockchain);

    // One byte more than the oldest candidate, whose place it would take:
    // the cap cannot take it, and the oldest candidate stays.
    let too_large = block_costing(10, cost(&oldest) + 1);
    assert!(
        before.unverified[&10]
            .iter()
            .all(|(hash, _, _)| *hash != too_large.hash().to_string()),
        "a block already cached would be skipped as a duplicate"
    );
    blockchain.add_unverified_block(too_large).await;
    assert_eq!(cache_contents(&blockchain), before);

    // A smaller block takes that place.
    let newcomer = sized_block(10, FAR_SCRIPT_LEN - 1);
    blockchain.add_unverified_block(Arc::clone(&newcomer)).await;
    let cached: Vec<UInt256> = blockchain
        .cache
        .unverified_candidates(10)
        .expect("height cached")
        .iter()
        .map(|candidate| candidate.hash)
        .collect();
    assert_eq!(cached.len(), MAX_UNVERIFIED_CANDIDATES_PER_HEIGHT);
    assert!(!cached.contains(&oldest.hash()));
    assert_eq!(cached.last(), Some(&newcomer.hash()));
    assert_eq!(
        blockchain.cache.unverified_bytes(),
        MAX_UNVERIFIED_CACHE_BYTES - cost(&oldest) + cost(&newcomer)
    );
    audit(&blockchain, 0);
}

#[tokio::test]
async fn stream_of_large_blocks_at_one_height_displaces_no_more_than_it_brings() {
    const SMALL_SCRIPT_LEN: usize = 300;
    let small_cost = cost(&sized_block(20, SMALL_SCRIPT_LEN));
    let large_cost = 4 * small_cost;
    let small_heights: Vec<u32> = std::iter::once(5).chain(20..40).collect();
    let blockchain = actor_with_budget(small_heights.len() * small_cost + small_cost / 2);
    for height in &small_heights {
        blockchain
            .add_unverified_block(sized_block(*height, SMALL_SCRIPT_LEN))
            .await;
    }
    assert_eq!(unverified_heights(&blockchain), small_heights);

    // A peer sends one large block after another for height 10, each
    // different from the last.
    let mut heights_after = Vec::new();
    for round in 0..8 {
        let large = block_costing(10, large_cost + round);
        blockchain.add_unverified_block(Arc::clone(&large)).await;

        let (candidates, large_bytes, newest) = {
            let cached = blockchain
                .cache
                .unverified_candidates(10)
                .expect("height cached");
            (
                cached.len(),
                cached.iter().map(|candidate| candidate.cost).sum::<usize>(),
                cached.last().map(|candidate| candidate.hash),
            )
        };
        assert_eq!(newest, Some(large.hash()));
        assert!(candidates <= MAX_UNVERIFIED_CANDIDATES_PER_HEIGHT);

        // What gave way are the highest blocks, and no more bytes of them
        // than the blocks of the peer now hold.
        let heights = unverified_heights(&blockchain);
        let kept = heights.len() - 1;
        assert_eq!(heights[..2], [5, 10]);
        assert_eq!(heights[2..], small_heights[1..kept]);
        assert!((small_heights.len() - kept) * small_cost <= large_bytes);
        audit(&blockchain, 0);
        heights_after.push(heights);
    }

    // Once the height holds as many candidates as it may, a further block
    // replaces the oldest of them and displaces nothing else.
    let full = MAX_UNVERIFIED_CANDIDATES_PER_HEIGHT - 1;
    assert!(heights_after[full].len() < heights_after[full - 1].len());
    for heights in &heights_after[full..] {
        assert_eq!(heights, &heights_after[full]);
    }
}
