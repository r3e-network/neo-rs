use super::*;
use neo_primitives::{UInt160, WitnessScope};
use neo_protocol::payloads::signer::Signer;
use neo_protocol::witness::Witness;
use neo_vm::OpCode;
use std::sync::atomic::Ordering;

fn transaction_with_script(script: Vec<u8>) -> Transaction {
    let mut tx = Transaction::new();
    tx.set_version(0);
    tx.set_nonce(0x0102_0304);
    tx.set_system_fee(1);
    tx.set_network_fee(1);
    tx.set_valid_until_block(42);
    tx.set_signers(vec![Signer::new(UInt160::zero(), WitnessScope::NONE)]);
    tx.set_attributes(Vec::new());
    tx.set_script(script);
    tx.set_witnesses(vec![Witness::empty()]);
    tx
}

fn block_with_index(index: u32) -> Block {
    let mut block = Block::new();
    let mut header = Header::new();
    header.set_index(index);
    header.set_timestamp(u64::from(index) + 1);
    block.header = header;
    block
}

/// A block whose serialized size is dominated by `script_len`.
fn block_with_body(index: u32, script_len: usize) -> Block {
    let mut block = block_with_index(index);
    block.transactions = vec![transaction_with_script(vec![
        OpCode::NOP.byte();
        script_len
    ])];
    block
}

fn context_with_budget(block_capacity: usize, limit: usize) -> LedgerContext {
    LedgerContext::with_capacities_and_budget(block_capacity, 4, BlockCacheBudget::new(limit))
}

fn extensible_with_data(data: u8) -> Extensible {
    let mut payload = Extensible::new();
    payload.category = "test".to_string();
    payload.valid_block_start = 0;
    payload.valid_block_end = u32::MAX;
    payload.data = vec![data];
    payload
}

#[test]
fn detects_future_headers() {
    let context = LedgerContext::default();
    assert!(!context.has_future_headers());

    {
        let mut headers = context.headers_by_index.write();
        let mut header = Header::new();
        header.set_index(2);
        headers.insert(2, Some(header));
    }

    context.best_header.store(2, Ordering::Relaxed);
    assert!(context.has_future_headers());
}

#[test]
fn insert_transaction_rejects_unserializable_hash_without_zero_cache() {
    let context = LedgerContext::default();
    let tx = transaction_with_script(vec![OpCode::NOP.byte(); u16::MAX as usize + 1]);

    assert!(context.insert_transaction(tx).is_err());
    assert!(context.transactions_by_hash.read().is_empty());
    assert!(context.get_transaction(&UInt256::zero()).is_none());
}

#[test]
fn insert_transaction_caches_valid_hash() {
    let context = LedgerContext::default();
    let tx = transaction_with_script(vec![OpCode::PUSH1.byte()]);
    let expected = tx.try_hash().expect("hash");

    let hash = context.insert_transaction(tx).expect("insert transaction");

    assert_eq!(hash, expected);
    assert!(context.get_transaction(&expected).is_some());
}

#[test]
fn block_window_evicts_oldest_heights_beyond_capacity() {
    let context = LedgerContext::with_capacities(4, 4);
    let mut hashes = Vec::new();
    for index in 0..6u32 {
        hashes.push(context.insert_block(block_with_index(index)).expect("hash"));
    }

    // Only the newest four heights stay addressable.
    assert_eq!(context.block_hash_at(5), Some(hashes[5]));
    assert_eq!(context.block_hash_at(2), Some(hashes[2]));
    assert!(context.block_hash_at(0).is_none());
    assert!(context.block_hash_at(1).is_none());

    // Bodies follow the same bound, so the cache cannot pin the whole chain.
    assert_eq!(context.cached_block_count(), 4);
    assert!(context.get_block(&hashes[0]).is_none());
    assert!(context.get_block(&hashes[5]).is_some());
    assert_eq!(context.current_height(), 5);
}

#[test]
fn far_future_height_is_refused_instead_of_allocated() {
    let context = LedgerContext::with_capacities(4, 4);
    let genesis_hash = context
        .insert_block(block_with_index(0))
        .expect("genesis hash");

    // A peer claiming a height far beyond the window must not resize the
    // index vector nor evict the retained window.
    let far_future = block_with_index(1_000_000);
    let far_future_hash = context.insert_block(far_future).expect("hash");

    assert!(context.block_hash_at(1_000_000).is_none());
    assert_eq!(context.block_hash_at(0), Some(genesis_hash));
    assert_eq!(context.current_height(), 0);
    // The body is still reachable by hash, only the index entry was refused.
    assert!(context.get_block(&far_future_hash).is_some());
}

#[test]
fn extensible_cache_evicts_least_recently_used_payload() {
    let context = LedgerContext::with_capacities(4, 2);
    let first = context
        .insert_extensible(extensible_with_data(1))
        .expect("hash");
    let second = context
        .insert_extensible(extensible_with_data(2))
        .expect("hash");

    // Promote `first` so `second` becomes the least recently used entry.
    assert!(context.get_extensible(&first).is_some());
    let third = context
        .insert_extensible(extensible_with_data(3))
        .expect("hash");

    assert!(context.get_extensible(&first).is_some());
    assert!(context.get_extensible(&third).is_some());
    assert!(context.get_extensible(&second).is_none());
}

#[test]
fn headers_past_the_window_are_not_served() {
    let context = LedgerContext::with_capacities(4, 4);
    for index in 0..6u32 {
        context.insert_block(block_with_index(index)).expect("hash");
    }

    assert!(context.headers_from_index(0, 8).is_empty());
    let headers = context.headers_from_index(4, 8);
    assert_eq!(headers.len(), 2);
    assert_eq!(headers[0].index(), 4);
    assert_eq!(headers[1].index(), 5);
}

#[test]
fn cached_bodies_are_charged_to_the_budget_and_count_eviction_returns_them() {
    let context = context_with_budget(2, 1 << 20);
    let budget = context.block_cache_budget();
    let costs: Vec<usize> = (0..3u32)
        .map(|index| payload_block_cache_cost(&block_with_body(index, 100 * (index as usize + 1))))
        .collect();

    context.insert_block(block_with_body(0, 100)).expect("hash");
    assert_eq!(budget.retained(), costs[0]);
    context.insert_block(block_with_body(1, 200)).expect("hash");
    assert_eq!(budget.retained(), costs[0] + costs[1]);

    // The entry-count bound evicts block 0; its bytes must come back.
    context.insert_block(block_with_body(2, 300)).expect("hash");
    assert_eq!(context.cached_block_count(), 2);
    assert_eq!(budget.retained(), costs[1] + costs[2]);
    assert_eq!(context.cached_block_bytes(), budget.retained());
}

#[test]
fn oldest_bodies_make_room_for_a_newer_body() {
    let cost = payload_block_cache_cost(&block_with_body(0, 500));
    // Room for two bodies and a bit, far below the entry-count bound.
    let context = context_with_budget(64, cost * 2 + cost / 2);
    let budget = context.block_cache_budget();

    let mut hashes = Vec::new();
    for index in 0..5u32 {
        hashes.push(
            context
                .insert_block(block_with_body(index, 500))
                .expect("hash"),
        );
        assert!(budget.retained() <= budget.limit());
    }

    assert_eq!(context.cached_block_count(), 2);
    assert_eq!(budget.retained(), cost * 2);
    assert!(context.get_block(&hashes[2]).is_none());
    assert!(context.get_block(&hashes[3]).is_some());
    assert!(context.get_block(&hashes[4]).is_some());
    // Eviction is a memory decision only: every height is still indexed.
    assert_eq!(context.block_hash_at(0), Some(hashes[0]));
    assert_eq!(context.current_height(), 4);
}

#[test]
fn body_larger_than_the_budget_is_indexed_but_not_cached() {
    let small = block_with_body(0, 100);
    let small_cost = payload_block_cache_cost(&small);
    let context = context_with_budget(64, small_cost * 2);
    let budget = context.block_cache_budget();
    let small_hash = context.insert_block(small).expect("hash");

    let oversize = block_with_body(1, 4_000);
    assert!(payload_block_cache_cost(&oversize) > budget.limit());
    let oversize_hash = context.insert_block(oversize).expect("hash");

    // The ledger still advanced; only the body was left out.
    assert_eq!(context.block_hash_at(1), Some(oversize_hash));
    assert_eq!(context.headers_from_index(1, 1).len(), 1);
    assert_eq!(context.current_height(), 1);
    assert!(context.get_block(&oversize_hash).is_none());
    // Nothing was evicted for a body that could never fit.
    assert!(context.get_block(&small_hash).is_some());
    assert_eq!(budget.retained(), small_cost);
}

#[test]
fn body_is_not_cached_when_other_caches_hold_the_budget() {
    let cost = payload_block_cache_cost(&block_with_body(0, 300));
    let context = context_with_budget(64, cost * 3);
    let budget = context.block_cache_budget();
    let first = context.insert_block(block_with_body(0, 300)).expect("hash");

    // Another cache takes everything that is left.
    let other = budget.try_reserve(budget.available()).expect("rest");
    let second = context.insert_block(block_with_body(1, 300)).expect("hash");
    // One own body made room; the other cache was not touched.
    assert!(context.get_block(&first).is_none());
    assert!(context.get_block(&second).is_some());
    assert_eq!(budget.retained(), budget.limit());

    // A body twice the size cannot fit even with this cache emptied, so
    // the cached body is kept instead of being evicted for nothing.
    let third = context.insert_block(block_with_body(2, 700)).expect("hash");
    assert!(context.get_block(&third).is_none());
    assert!(context.get_block(&second).is_some());
    assert_eq!(context.current_height(), 2);
    assert_eq!(budget.retained(), budget.limit());

    drop(other);
    assert_eq!(budget.retained(), cost);
}

#[test]
fn reinserting_a_block_charges_it_once() {
    let context = context_with_budget(64, 1 << 20);
    let budget = context.block_cache_budget();
    let cost = payload_block_cache_cost(&block_with_body(0, 300));

    let hash = context.insert_block(block_with_body(0, 300)).expect("hash");
    let again = context.insert_block(block_with_body(0, 300)).expect("hash");
    assert_eq!(hash, again);
    assert_eq!(context.cached_block_count(), 1);
    assert_eq!(budget.retained(), cost);
}

#[test]
fn evict_block_bodies_returns_bytes_oldest_first() {
    let context = context_with_budget(64, 1 << 20);
    let budget = context.block_cache_budget();
    let cost = payload_block_cache_cost(&block_with_body(0, 300));
    let hashes: Vec<UInt256> = (0..4u32)
        .map(|index| {
            context
                .insert_block(block_with_body(index, 300))
                .expect("hash")
        })
        .collect();

    assert_eq!(context.evict_block_bodies(0), 0);
    assert_eq!(context.cached_block_count(), 4);

    // One byte more than a body: two bodies have to go.
    assert_eq!(context.evict_block_bodies(cost + 1), cost * 2);
    assert!(context.get_block(&hashes[0]).is_none());
    assert!(context.get_block(&hashes[1]).is_none());
    assert!(context.get_block(&hashes[2]).is_some());
    assert_eq!(budget.retained(), cost * 2);

    assert_eq!(context.evict_block_bodies(usize::MAX), cost * 2);
    assert_eq!(context.cached_block_count(), 0);
    assert_eq!(context.cached_block_bytes(), 0);
    assert_eq!(budget.retained(), 0);
    // The index is untouched: these heights are served from the store.
    assert_eq!(context.block_hash_at(3), Some(hashes[3]));
}

#[test]
fn dropping_the_context_returns_every_byte() {
    let budget = BlockCacheBudget::new(1 << 20);
    let context = LedgerContext::with_capacities_and_budget(64, 4, Arc::clone(&budget));
    for index in 0..8u32 {
        context
            .insert_block(block_with_body(index, 200))
            .expect("hash");
    }
    assert!(budget.retained() > 0);

    drop(context);
    assert_eq!(budget.retained(), 0);
}

#[test]
fn reanchor_to_tip_slides_window_past_offline_import_jump() {
    let context = LedgerContext::with_capacities(4, 4);
    context.insert_block(block_with_index(0)).expect("genesis");
    assert_eq!(context.current_height(), 0);

    let jump_block = block_with_index(20_000);
    let jump_hash = context
        .reanchor_to_tip(jump_block)
        .expect("reanchor to jump tip");
    assert_eq!(context.current_height(), 20_000);
    assert_eq!(context.block_hash_at(20_000), Some(jump_hash));
    assert!(context.block_hash_at(0).is_none());

    let next_block = block_with_index(20_001);
    let next_hash = context.insert_block(next_block).expect("insert next block");
    assert_eq!(context.current_height(), 20_001);
    assert_eq!(context.block_hash_at(20_001), Some(next_hash));
}

#[test]
fn contexts_sharing_a_budget_stay_within_it_under_concurrent_inserts() {
    let cost = payload_block_cache_cost(&block_with_body(0, 400));
    let budget = BlockCacheBudget::new(cost * 5);
    let contexts: Vec<Arc<LedgerContext>> = (0..4)
        .map(|_| {
            Arc::new(LedgerContext::with_capacities_and_budget(
                64,
                4,
                Arc::clone(&budget),
            ))
        })
        .collect();

    let workers: Vec<_> = contexts
        .iter()
        .map(|context| {
            let context = Arc::clone(context);
            let budget = Arc::clone(&budget);
            std::thread::spawn(move || {
                for index in 0..400u32 {
                    context
                        .insert_block(block_with_body(index, 400))
                        .expect("hash");
                    assert!(budget.retained() <= budget.limit());
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().expect("worker");
    }

    let cached: usize = contexts
        .iter()
        .map(|context| context.cached_block_bytes())
        .sum();
    assert_eq!(budget.retained(), cached);
    assert!(cached <= budget.limit());

    drop(contexts);
    assert_eq!(budget.retained(), 0);
}

#[test]
fn insert_blocks_batch_matches_single_block_inserts() {
    let single = LedgerContext::with_capacities(16, 4);
    let batched = LedgerContext::with_capacities(16, 4);

    let mut batch = Vec::new();
    for index in 0..10u32 {
        let block = block_with_body(index, 128);
        let hash = block.try_hash().expect("block hash");
        single.insert_block(block.clone()).expect("single insert");
        batch.push((hash, block));
    }
    batched.insert_blocks_batch(batch);

    assert_eq!(batched.current_height(), single.current_height());
    for index in 0..10u32 {
        let hash = single.block_hash_at(index).expect("single hash");
        assert_eq!(batched.block_hash_at(index), Some(hash));
        assert!(batched.get_block(&hash).is_some());
    }
    assert_eq!(
        batched.headers_from_index(0, 10).len(),
        single.headers_from_index(0, 10).len()
    );
}

#[test]
fn rolling_window_eviction_across_three_capacities_preserves_recent_window() {
    let capacity = 16usize;
    let total = (capacity * 3) as u32;
    let context = LedgerContext::with_capacities(capacity, 4);

    let mut all_hashes = Vec::with_capacity(total as usize);
    let mut chunk = Vec::with_capacity(12);
    for index in 0..total {
        let block = block_with_body(index, 64);
        let hash = block.try_hash().expect("block hash");
        all_hashes.push(hash);
        chunk.push((hash, block));
        if chunk.len() == 12 || index + 1 == total {
            context.insert_blocks_batch(std::mem::take(&mut chunk));
        }
    }

    assert_eq!(context.current_height(), total - 1);
    assert_eq!(context.cached_block_count(), capacity);

    let window_start = total - capacity as u32;
    for index in 0..window_start {
        assert_eq!(context.block_hash_at(index), None);
        assert!(context.headers_from_index(index, 1).is_empty());
    }
    for index in window_start..total {
        assert_eq!(
            context.block_hash_at(index),
            Some(all_hashes[index as usize])
        );
    }
    let retained_headers = context.headers_from_index(window_start, capacity + 4);
    assert_eq!(retained_headers.len(), capacity);
    assert_eq!(retained_headers.first().unwrap().index(), window_start);
    assert_eq!(retained_headers.last().unwrap().index(), total - 1);

    let next_hashes = context.block_hashes_from(&all_hashes[window_start as usize], capacity);
    assert_eq!(next_hashes, all_hashes[(window_start as usize + 1)..]);
}
