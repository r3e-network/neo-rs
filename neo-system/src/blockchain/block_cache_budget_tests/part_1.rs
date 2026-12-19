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

#[tokio::test(flavor = "multi_thread")]
async fn block_caches_stay_within_the_shared_budget_through_a_sync() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("neo system");
    let mut blockchain = Blockchain::new(system.ledger_context());
    blockchain.system_context = Some(system.context());
    let ledger = system.ledger_context();
    let budget = ledger.block_cache_budget();

    let chain = chain(8);
    announce_headers(&system.context(), &chain);
    let ballast = leave_headroom(
        &ledger,
        2 * cost(&far_block(50)) + 3 * cost(chain[0].as_ref()),
    );
    audit(&blockchain, ballast.bytes());

    // Blocks nobody can verify yet alternate with verified blocks arriving
    // from the highest height down, so all three caches fill up and compete.
    for (step, block) in chain.iter().skip(1).rev().enumerate() {
        let far = far_block(50 + u32::try_from(step).expect("step fits u32"));
        assert_eq!(
            blockchain.on_new_block(far, true).await,
            VerifyResult::UnableToVerify
        );
        audit(&blockchain, ballast.bytes());

        assert_eq!(
            blockchain.on_new_block(Arc::clone(block), true).await,
            VerifyResult::Succeed,
            "verified block {} must not be kept out by far-future blocks",
            block.index()
        );
        audit(&blockchain, ballast.bytes());
    }
    for block in &chain[1..] {
        assert!(blockchain.cache.contains_verified(&block.hash()));
    }

    assert_eq!(
        blockchain.on_new_block(Arc::clone(&chain[0]), true).await,
        VerifyResult::Succeed
    );
    assert_eq!(ledger.current_height(), 8);
    audit(&blockchain, ballast.bytes());
    assert!(
        ledger.cached_block_bytes() > 0,
        "persisted bodies are cached once pending blocks made room"
    );

    drop(ballast);
    clear_block_caches(&blockchain);
    audit(&blockchain, 0);
    assert_eq!(budget.retained(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn block_the_chain_needs_sooner_displaces_far_future_blocks() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("neo system");
    let mut blockchain = Blockchain::new(system.ledger_context());
    blockchain.system_context = Some(system.context());
    let ledger = system.ledger_context();
    let budget = ledger.block_cache_budget();

    let chain = chain(2);
    announce_headers(&system.context(), &chain);
    let chain_cost = cost(chain[0].as_ref());
    let ballast = leave_headroom(&ledger, 4 * cost(&far_block(100)) + chain_cost / 2);

    // A peer fills the budget with blocks far above any verified header.
    for height in 100..104 {
        assert_eq!(
            blockchain.on_new_block(far_block(height), true).await,
            VerifyResult::UnableToVerify
        );
    }
    assert_eq!(unverified_heights(&blockchain), [100, 101, 102, 103]);
    assert!(budget.available() < chain_cost);

    // Block 2 is verified but cannot be persisted before block 1. It is
    // admitted at the expense of the highest far-future block only.
    let retained_before = budget.retained();
    let block_two = Arc::clone(&chain[1]);
    assert_eq!(
        blockchain.on_new_block(Arc::clone(&block_two), true).await,
        VerifyResult::Succeed
    );
    assert!(blockchain.cache.contains_verified(&block_two.hash()));
    assert_eq!(unverified_heights(&blockchain), [2, 100, 101, 102]);
    // Held by both actor caches, charged once.
    assert_eq!(
        budget.retained(),
        retained_before - cost(&far_block(103)) + chain_cost
    );
    audit(&blockchain, ballast.bytes());

    assert_eq!(
        blockchain.on_new_block(Arc::clone(&chain[0]), true).await,
        VerifyResult::Succeed
    );
    assert_eq!(ledger.current_height(), 2);
    assert_eq!(unverified_heights(&blockchain), [100, 101, 102]);
    audit(&blockchain, ballast.bytes());
}

#[tokio::test(flavor = "multi_thread")]
async fn next_block_is_persisted_when_the_budget_has_no_room_for_it() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("neo system");
    let mut blockchain = Blockchain::new(system.ledger_context());
    blockchain.system_context = Some(system.context());
    let ledger = system.ledger_context();
    let budget = ledger.block_cache_budget();

    let chain = chain(1);
    announce_headers(&system.context(), &chain);
    let chain_cost = cost(chain[0].as_ref());
    let ballast = leave_headroom(&ledger, 2 * cost(&far_block(100)) + chain_cost / 2);
    for height in [100, 101] {
        assert_eq!(
            blockchain.on_new_block(far_block(height), true).await,
            VerifyResult::UnableToVerify
        );
    }
    assert!(budget.available() < chain_cost);
    let retained_before = budget.retained();

    let next = Arc::clone(&chain[0]);
    assert_eq!(
        blockchain.on_new_block(Arc::clone(&next), true).await,
        VerifyResult::Succeed
    );
    assert_eq!(ledger.current_height(), 1);

    // Persisted without being retained anywhere, and without anything having
    // been given up for it.
    assert!(!blockchain.cache.contains_verified(&next.hash()));
    assert_eq!(ledger.cached_block_bytes(), 0);
    assert_eq!(unverified_heights(&blockchain), [100, 101]);
    assert_eq!(budget.retained(), retained_before);
    audit(&blockchain, ballast.bytes());

    // The body the cache could not hold is still served from the store.
    assert!(ledger.get_block(&next.hash()).is_none());
    assert!(system.context().try_get_block(&next.hash()).is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn verified_block_without_room_is_out_of_memory_until_there_is_room() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("neo system");
    let mut blockchain = Blockchain::new(system.ledger_context());
    blockchain.system_context = Some(system.context());
    let ledger = system.ledger_context();
    let budget = ledger.block_cache_budget();

    let chain = chain(2);
    announce_headers(&system.context(), &chain);
    let block_two = Arc::clone(&chain[1]);
    let ballast = leave_headroom(&ledger, cost(block_two.as_ref()) - 1);
    let retained_before = budget.retained();

    // Nothing of lower priority is cached, so the block cannot be admitted.
    // The verdict is the same however often it is offered.
    for _ in 0..2 {
        assert_eq!(
            blockchain.on_new_block(Arc::clone(&block_two), true).await,
            VerifyResult::OutOfMemory
        );
        assert!(blockchain.cache.verified_is_empty());
        assert_eq!(blockchain.cache.unverified_block_count(), 0);
        assert_eq!(budget.retained(), retained_before);
    }

    drop(ballast);
    assert_eq!(
        blockchain.on_new_block(block_two, true).await,
        VerifyResult::Succeed
    );
    assert_eq!(
        blockchain.on_new_block(Arc::clone(&chain[0]), true).await,
        VerifyResult::Succeed
    );
    assert_eq!(ledger.current_height(), 2);
    audit(&blockchain, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn evicted_verified_block_is_accepted_again_and_persisted_the_same() {
    let chain = chain(3);
    let chain_cost = cost(chain[0].as_ref());

    // With room for a single block, block 3 is evicted when block 2 arrives
    // and has to come back after the chain reached height 2.
    let (verdicts, index, hash) =
        sync_three_blocks_out_of_order(&chain, Some(chain_cost + chain_cost / 2)).await;
    assert_eq!(verdicts, [VerifyResult::Succeed; 4]);

    // With the default budget nothing is evicted and the repeated block 3 is
    // already persisted.
    let (control_verdicts, control_index, control_hash) =
        sync_three_blocks_out_of_order(&chain, None).await;
    assert_eq!(
        control_verdicts,
        [
            VerifyResult::Succeed,
            VerifyResult::Succeed,
            VerifyResult::Succeed,
            VerifyResult::AlreadyExists
        ]
    );

    assert_eq!((index, hash), (3, chain[2].hash()));
    assert_eq!((index, hash), (control_index, control_hash));
}

#[tokio::test(flavor = "multi_thread")]
async fn evicted_unverified_block_gets_the_same_verdict_when_it_comes_back() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("neo system");
    let mut blockchain = Blockchain::new(system.ledger_context());
    blockchain.system_context = Some(system.context());
    let ledger = system.ledger_context();
    let ballast = leave_headroom(&ledger, 2 * cost(&far_block(60)) + 1);

    let evicted = far_block(70);
    for block in [far_block(60), Arc::clone(&evicted), far_block(50)] {
        assert_eq!(
            blockchain.on_new_block(block, true).await,
            VerifyResult::UnableToVerify
        );
    }
    // The lowest newcomer took the place of the highest block.
    assert_eq!(unverified_heights(&blockchain), [50, 60]);

    // Offered again while there is no room: same verdict, still not cached.
    assert_eq!(
        blockchain.on_new_block(Arc::clone(&evicted), true).await,
        VerifyResult::UnableToVerify
    );
    assert_eq!(unverified_heights(&blockchain), [50, 60]);
    audit(&blockchain, ballast.bytes());

    // Offered again once there is room: same verdict, cached.
    drop(ballast);
    assert_eq!(
        blockchain.on_new_block(Arc::clone(&evicted), true).await,
        VerifyResult::UnableToVerify
    );
    assert_eq!(unverified_heights(&blockchain), [50, 60, 70]);
    assert!(
        blockchain
            .cache
            .unverified_candidates(70)
            .expect("height cached")
            .iter()
            .any(|candidate| candidate.hash == evicted.hash())
    );
    audit(&blockchain, 0);
}

#[tokio::test]
async fn higher_blocks_never_displace_lower_ones() {
    let block_cost = cost(&far_block(10));
    let blockchain = actor_with_budget(3 * block_cost + block_cost / 2);

    for height in [10, 20, 30] {
        blockchain.add_unverified_block(far_block(height)).await;
    }
    assert_eq!(unverified_heights(&blockchain), [10, 20, 30]);

    // Above everything cached: refused, nothing is given up.
    blockchain.add_unverified_block(far_block(40)).await;
    assert_eq!(unverified_heights(&blockchain), [10, 20, 30]);

    // Below something cached: the highest block gives way, and only it.
    blockchain.add_unverified_block(far_block(15)).await;
    assert_eq!(unverified_heights(&blockchain), [10, 15, 20]);
    blockchain.add_unverified_block(far_block(5)).await;
    assert_eq!(unverified_heights(&blockchain), [5, 10, 15]);

    // A second candidate at a cached height does not displace that height.
    blockchain
        .add_unverified_block(sized_block(15, FAR_SCRIPT_LEN + 1))
        .await;
    assert_eq!(unverified_heights(&blockchain), [5, 10, 15]);
    assert_eq!(
        blockchain
            .cache
            .unverified_candidates(15)
            .expect("height cached")
            .len(),
        1
    );
    audit(&blockchain, 0);
}

#[tokio::test]
async fn full_unverified_cache_gives_up_higher_blocks_only() {
    let blockchain = actor_with_budget(neo_execution::ledger::DEFAULT_BLOCK_CACHE_BUDGET_BYTES);
    let empty_block = |index: u32| {
        let mut block = Block::new();
        block.header.set_index(index);
        block.header.witness = Witness::new();
        Arc::new(block)
    };
    let capacity = u32::try_from(MAX_UNVERIFIED_CACHE_SIZE).expect("capacity fits u32");
    let lowest = 1_000;
    let highest = lowest + capacity - 1;

    for index in lowest..=highest {
        blockchain.add_unverified_block(empty_block(index)).await;
    }
    assert_eq!(
        blockchain.cache.unverified_block_count(),
        MAX_UNVERIFIED_CACHE_SIZE
    );

    // Above every cached block: refused, nothing is given up.
    blockchain
        .add_unverified_block(empty_block(highest + 1))
        .await;
    assert!(!blockchain.cache.contains_unverified_height(highest + 1));
    assert!(blockchain.cache.contains_unverified_height(highest));

    // Below a cached block: the highest one gives way.
    blockchain
        .add_unverified_block(empty_block(lowest - 1))
        .await;
    assert!(blockchain.cache.contains_unverified_height(lowest - 1));
    assert!(!blockchain.cache.contains_unverified_height(highest));
    assert!(blockchain.cache.contains_unverified_height(highest - 1));
    assert_eq!(
        blockchain.cache.unverified_block_count(),
        MAX_UNVERIFIED_CACHE_SIZE
    );
    audit(&blockchain, 0);
}

#[tokio::test]
async fn stale_blocks_and_ledger_bodies_give_way_before_pending_blocks() {
    let block_cost = cost(&far_block(10));
    let blockchain = actor_with_budget(4 * block_cost + block_cost / 2);
    let ledger = Arc::clone(&blockchain.ledger);

    // Two persisted bodies in the ledger context, heights 1 and 2.
    let first_body = ledger
        .insert_block(sized_payload(1, FAR_SCRIPT_LEN))
        .expect("first body");
    let second_body = ledger
        .insert_block(sized_payload(2, FAR_SCRIPT_LEN))
        .expect("second body");
    for height in [10, 20] {
        blockchain.add_unverified_block(far_block(height)).await;
    }
    audit(&blockchain, 0);
    assert_eq!(blockchain.cache.budget().available(), block_cost / 2);

    // A block parked at a height that has been persisted since is of no use
    // and goes first, before any body.
    ledger.record_tip(10);
    blockchain.add_unverified_block(far_block(30)).await;
    assert_eq!(unverified_heights(&blockchain), [20, 30]);
    assert_eq!(ledger.cached_block_count(), 2);

    // Then the persisted bodies, oldest first, even for a block above every
    // pending one.
    blockchain.add_unverified_block(far_block(40)).await;
    assert_eq!(unverified_heights(&blockchain), [20, 30, 40]);
    assert!(ledger.get_block(&first_body).is_none());
    assert!(ledger.get_block(&second_body).is_some());

    blockchain.add_unverified_block(far_block(50)).await;
    assert_eq!(unverified_heights(&blockchain), [20, 30, 40, 50]);
    assert_eq!(ledger.cached_block_count(), 0);

    // Only now is there nothing left to give up for a higher block.
    blockchain.add_unverified_block(far_block(60)).await;
    assert_eq!(unverified_heights(&blockchain), [20, 30, 40, 50]);
    audit(&blockchain, 0);
}

#[tokio::test]
async fn block_larger_than_the_budget_is_never_retained_and_evicts_nothing() {
    let block_cost = cost(&far_block(10));
    let limit = 2 * block_cost + block_cost / 2;
    let blockchain = actor_with_budget(limit);
    let ledger = Arc::clone(&blockchain.ledger);
    let body = ledger
        .insert_block(sized_payload(1, 10))
        .expect("persisted body");
    for height in [10, 20] {
        blockchain.add_unverified_block(far_block(height)).await;
    }
    let retained_before = blockchain.cache.budget().retained();

    // Lower than everything pending, so it would outrank all of it, but no
    // amount of eviction can make it fit.
    let oversize = sized_block(5, 3 * FAR_SCRIPT_LEN);
    assert!(cost(&oversize) > limit);

    blockchain.add_unverified_block(Arc::clone(&oversize)).await;
    assert_eq!(unverified_heights(&blockchain), [10, 20]);

    // The admission step of a verified block refuses it the same way.
    assert!(
        blockchain
            .cache
            .retain(
                Arc::clone(&oversize),
                oversize.hash(),
                blockchain.ledger.as_ref(),
            )
            .is_none()
    );
    assert!(
        blockchain
            .cache
            .try_retain(Arc::clone(&oversize), oversize.hash())
            .is_none()
    );

    assert_eq!(unverified_heights(&blockchain), [10, 20]);
    assert!(ledger.get_block(&body).is_some());
    assert_eq!(blockchain.cache.budget().retained(), retained_before);
    audit(&blockchain, 0);
}
