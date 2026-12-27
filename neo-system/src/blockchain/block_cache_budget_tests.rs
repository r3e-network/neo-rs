#![allow(dead_code, unused_imports)]
//
// block_cache_budget_tests.rs - Shared block cache budget in the Blockchain actor
//

use super::*;
use crate::NeoSystem;
use neo_execution::fungible_token::{PREFIX_ACCOUNT, PREFIX_TOTAL_SUPPLY};
use neo_execution::gas_token::GasToken;
use neo_execution::ledger::{
    BlockCacheBudget, BlockCacheReservation, MAX_UNVERIFIED_CACHE_BYTES, MAX_UNVERIFIED_CACHE_SIZE,
    MAX_UNVERIFIED_CANDIDATES_PER_HEIGHT, RetainedBlock, execution_block_cache_cost,
};
use neo_execution::{AccountState, NativeContract};
use neo_p2p::p2p::get_sign_data_vec;
use neo_p2p::p2p::payloads::{block::Block as PayloadBlock, transaction::Transaction};
use neo_primitives::WitnessScope;
use neo_protocol::payloads::signer::Signer;
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_protocol::witness::Witness;
use neo_storage::persistence::StoreCache;
use neo_storage::{StorageItem, StorageKey};
use neo_vm::BinarySerializer;
use neo_vm::ExecutionEngineLimits;
use neo_vm::OpCode;
use neo_wallets::KeyPair;
use num_bigint::BigInt;
use std::collections::{BTreeMap, HashSet};

/// Script length that makes a [`sized_block`] several times the cost of an
/// empty [`chain`] block.
const FAR_SCRIPT_LEN: usize = 2_000;

fn sized_payload(index: u32, script_len: usize) -> PayloadBlock {
    let mut tx = Transaction::new();
    tx.set_script(vec![OpCode::NOP.byte(); script_len]);
    let mut payload = PayloadBlock::new();
    payload.header.set_index(index);
    payload.header.witness = Witness::new();
    payload.transactions = vec![tx];
    payload.rebuild_merkle_root();
    payload
}

/// A block at `index` that passes the body integrity check and whose cost
/// grows with `script_len`. Its header is not part of any chain.
fn sized_block(index: u32, script_len: usize) -> Arc<Block> {
    Arc::new(sized_payload(index, script_len))
}

fn far_block(index: u32) -> Arc<Block> {
    sized_block(index, FAR_SCRIPT_LEN)
}

/// A block like [`sized_block`] whose budget cost is exactly `target`.
fn block_costing(index: u32, target: usize) -> Arc<Block> {
    let overhead = cost(&far_block(index)) - FAR_SCRIPT_LEN;
    let block = sized_block(index, target - overhead);
    assert_eq!(cost(&block), target);
    block
}

/// Empty blocks `1..=length`, each naming its predecessor, that a node with
/// default settings persists.
fn chain(length: u32) -> Vec<Arc<Block>> {
    let mut previous_hash = UInt256::zero();
    (1..=length)
        .map(|index| {
            let mut block = Block::new();
            block.header.set_index(index);
            block.header.set_prev_hash(previous_hash);
            block.header.set_merkle_root(UInt256::zero());
            block.header.set_next_consensus(UInt160::zero());
            block.header.set_timestamp(u64::from(index));
            block.header.witness = Witness::new();
            previous_hash = block.hash();
            Arc::new(block)
        })
        .collect()
}

/// Makes the headers of `chain` known, as header sync does, so that its
/// blocks are verified against them when they arrive.
fn announce_headers(context: &NeoSystemContext, chain: &[Arc<Block>]) {
    let header_cache = context.header_cache();
    for block in chain {
        assert!(header_cache.add(block.header.clone()));
    }
}

fn cost(block: &Block) -> usize {
    execution_block_cache_cost(block)
}

/// Holds all but `headroom` bytes of the budget `ledger` charges, the way
/// blocks cached elsewhere would, after emptying the body cache of `ledger`.
fn leave_headroom(ledger: &LedgerContext, headroom: usize) -> BlockCacheReservation {
    ledger.evict_block_bodies(usize::MAX);
    let budget = ledger.block_cache_budget();
    budget
        .try_reserve(budget.available() - headroom)
        .expect("ballast fits the budget")
}

/// An actor over a ledger context of its own whose budget is `limit` bytes.
fn actor_with_budget(limit: usize) -> Blockchain {
    Blockchain::new(Arc::new(LedgerContext::with_capacities_and_budget(
        64,
        8,
        BlockCacheBudget::new(limit),
    )))
}

/// Budget bytes held by the two actor caches. A block both of them hold
/// shares one reservation and is counted once.
fn actor_retained_bytes(blockchain: &Blockchain) -> usize {
    let mut seen = HashSet::new();
    let mut total = 0usize;
    let mut count = |entry: &RetainedBlock| {
        if seen.insert(entry.reservation_id()) {
            assert_eq!(entry.reserved_bytes(), entry.cost);
            total += entry.cost;
        }
    };
    for entry in blockchain.cache.verified_blocks() {
        count(&entry);
    }
    for (_, candidates) in blockchain.cache.unverified_entries() {
        candidates.iter().for_each(&mut count);
    }
    total
}

fn unverified_heights(blockchain: &Blockchain) -> Vec<u32> {
    let mut heights = blockchain.cache.unverified_heights();
    heights.sort_unstable();
    heights
}

/// Checks that the budget is within its limit and that every retained byte
/// is accounted for by a cache. `foreign` is what the test itself holds.
fn audit(blockchain: &Blockchain, foreign: usize) {
    let budget = blockchain.cache.budget();
    let retained = budget.retained();
    assert!(
        retained <= budget.limit(),
        "retained {retained} bytes with a limit of {}",
        budget.limit()
    );
    assert_eq!(
        retained,
        foreign + blockchain.ledger.cached_block_bytes() + actor_retained_bytes(blockchain),
        "every retained byte belongs to a cached block"
    );

    let (bytes, blocks) = blockchain.cache.unverified_entries().into_iter().fold(
        (0usize, 0usize),
        |(bytes, blocks), (_, list)| {
            (
                bytes + list.iter().map(|block| block.cost).sum::<usize>(),
                blocks + list.len(),
            )
        },
    );
    assert_eq!(blockchain.cache.unverified_bytes(), bytes);
    assert_eq!(blockchain.cache.unverified_block_count(), blocks);
}

/// One cached block: its hash, its cost, and which reservation it is charged
/// to.
type CachedEntry = (String, usize, usize);

/// Everything the three block caches hold. Two values compare equal only when
/// no entry was removed, added, replaced or reordered in between.
#[derive(Debug, PartialEq, Eq)]
struct CacheContents {
    verified: BTreeMap<u32, Vec<CachedEntry>>,
    unverified: BTreeMap<u32, Vec<CachedEntry>>,
    unverified_bytes: usize,
    unverified_blocks: usize,
    body_count: usize,
    body_bytes: usize,
    retained: usize,
}

fn cache_contents(blockchain: &Blockchain) -> CacheContents {
    let describe = |entry: &RetainedBlock| -> CachedEntry {
        (entry.hash.to_string(), entry.cost, entry.reservation_id())
    };
    let mut verified: BTreeMap<u32, Vec<CachedEntry>> = BTreeMap::new();
    for entry in blockchain.cache.verified_blocks() {
        assert!(
            blockchain.cache.contains_verified(&entry.hash),
            "a verified entry must be keyed by its own hash"
        );
        verified
            .entry(entry.block.index())
            .or_default()
            .push(describe(&entry));
    }
    for entries in verified.values_mut() {
        entries.sort();
    }
    CacheContents {
        verified,
        unverified: blockchain
            .cache
            .unverified_entries()
            .into_iter()
            .map(|(index, list)| (index, list.iter().map(describe).collect()))
            .collect(),
        unverified_bytes: blockchain.cache.unverified_bytes(),
        unverified_blocks: blockchain.cache.unverified_block_count(),
        body_count: blockchain.ledger.cached_block_count(),
        body_bytes: blockchain.ledger.cached_block_bytes(),
        retained: blockchain.cache.budget().retained(),
    }
}

/// Puts `block` in the verified cache only, the way the tip is held.
fn cache_verified(blockchain: &Blockchain, block: Arc<Block>) {
    let hash = block.hash();
    let entry = blockchain
        .cache
        .retain(block, hash, blockchain.ledger.as_ref())
        .expect("verified block fits");
    blockchain.cache.insert_verified(entry);
}

#[test]
fn discarding_a_parked_candidate_preserves_an_independent_copy_of_the_same_header() {
    let actor = actor_with_budget(1_000_000);
    let block = sized_block(2, 1);
    let hash = block.hash();
    let original = actor.cache.try_retain(Arc::clone(&block), hash).unwrap();
    let replacement = actor.cache.try_retain(block, hash).unwrap();
    actor.cache.insert_verified(original.clone());
    actor.cache.insert_verified(replacement.clone());
    actor.cache.discard_verified_twin(&original);
    assert!(actor.cache.contains_verified(&hash));
    actor.cache.discard_verified_twin(&replacement);
    assert!(!actor.cache.contains_verified(&hash));
    drop((original, replacement));
    audit(&actor, 0);
}

/// Empties every block cache through the paths that normally remove entries.
fn clear_block_caches(blockchain: &Blockchain) {
    for height in unverified_heights(blockchain) {
        blockchain.cache.remove_unverified_index(height);
    }
    blockchain.cache.clear_verified();
    blockchain.ledger.evict_block_bodies(usize::MAX);
}

/// Offers blocks 3, 2, 1 of `chain` and then block 3 again, and returns the
/// verdicts together with the durable tip.
async fn sync_three_blocks_out_of_order(
    chain: &[Arc<Block>],
    headroom: Option<usize>,
) -> (Vec<VerifyResult>, u32, UInt256) {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("neo system");
    let mut blockchain = Blockchain::new(system.ledger_context());
    blockchain.system_context = Some(system.context());
    let ledger = system.ledger_context();
    announce_headers(&system.context(), chain);
    let ballast = headroom.map(|headroom| leave_headroom(&ledger, headroom));
    let foreign = ballast.as_ref().map_or(0, BlockCacheReservation::bytes);

    let mut verdicts = Vec::new();
    for index in [2usize, 1, 0, 2] {
        if headroom.is_some() && index == 0 {
            // Block 2 took the only room there is, so block 3 was given up.
            assert!(!blockchain.cache.contains_verified(&chain[2].hash()));
            assert_eq!(unverified_heights(&blockchain), [2]);
        }
        verdicts.push(
            blockchain
                .on_new_block(Arc::clone(&chain[index]), true)
                .await,
        );
        if headroom.is_some() {
            audit(&blockchain, foreign);
        }
    }

    let store_cache = system.context().store_cache();
    let ledger_contract = LedgerContract::new();
    (
        verdicts,
        ledger_contract
            .current_index(&store_cache)
            .expect("current index"),
        ledger_contract
            .current_hash(&store_cache)
            .expect("current hash"),
    )
}

/// An actor whose budget is full but for half a block, with something cached
/// in every tier: a block at the persisted height 5, a persisted body, and
/// pending blocks at heights 10, 20 and 30. Returns the cost of each of them.
fn actor_with_every_tier_occupied() -> (Blockchain, usize) {
    let block_cost = cost(&far_block(10));
    let blockchain = actor_with_budget(5 * block_cost + block_cost / 2);
    blockchain
        .ledger
        .insert_block(sized_payload(1, FAR_SCRIPT_LEN))
        .expect("persisted body");
    cache_verified(&blockchain, far_block(5));
    blockchain.add_unverified_block(far_block(10));
    blockchain.add_unverified_block(far_block(20));
    cache_verified(&blockchain, far_block(30));
    blockchain.ledger.record_tip(5);

    assert_eq!(blockchain.cache.budget().available(), block_cost / 2);
    audit(&blockchain, 0);
    (blockchain, block_cost)
}

fn seed_gas_balance(store: &mut StoreCache, account: neo_primitives::UInt160, amount: i64) {
    let key = StorageKey::create_with_uint160(GasToken::new().id(), PREFIX_ACCOUNT, &account);
    let state = AccountState::with_balance(BigInt::from(amount));
    let bytes = BinarySerializer::serialize_stack_value(
        &state.to_stack_value(),
        &ExecutionEngineLimits::default(),
    )
    .expect("serialize account state");
    store
        .data_cache()
        .update(key, StorageItem::from_bytes(bytes));
    store.commit();
}

fn seed_gas_total_supply(store: &mut StoreCache, amount: u64) {
    let key = StorageKey::create(GasToken::new().id(), PREFIX_TOTAL_SUPPLY);
    let bytes = BigInt::from(amount).to_signed_bytes_le();
    store
        .data_cache()
        .update(key, StorageItem::from_bytes(bytes));
    store.commit();
}

/// Signed transaction whose script is `script_len` NOP bytes, large enough to
/// make a verified block expensive for the cache budget.
fn signed_large_transaction(
    settings: &ProtocolSettings,
    keypair: &KeyPair,
    script_len: usize,
) -> Transaction {
    let mut tx = Transaction::new();
    tx.set_network_fee(1_0000_0000);
    tx.set_system_fee(50_000_000);
    tx.set_valid_until_block(10);
    tx.set_script(vec![OpCode::NOP.byte(); script_len]);
    tx.set_signers(vec![Signer::new(
        keypair.get_script_hash(),
        WitnessScope::GLOBAL,
    )]);
    let sign_data = get_sign_data_vec(&tx, settings.network).expect("sign data");
    let signature = keypair.sign(&sign_data).expect("sign");
    let mut invocation = Vec::with_capacity(signature.len() + 2);
    invocation.push(OpCode::PUSHDATA1.byte());
    invocation.push(signature.len() as u8);
    invocation.extend_from_slice(&signature);
    tx.set_witnesses(vec![Witness::new_with_scripts(
        invocation,
        keypair.get_verification_script(),
    )]);
    tx
}

/// Blocks 1 to 3 of a chain whose second block costs as much as a
/// [`far_block`]. The second block carries a signed transaction so P2P
/// verification accepts it; the second and third are only cached, not persisted.
fn chain_with_large_second_block(system: &NeoSystem) -> Vec<Arc<Block>> {
    let settings = ProtocolSettings::default();
    let keypair = KeyPair::generate().expect("keypair");
    let mut store_cache = StoreCache::new_from_store(system.store(), false);
    seed_gas_balance(&mut store_cache, keypair.get_script_hash(), 50_0000_0000);
    seed_gas_total_supply(&mut store_cache, settings.initial_gas_distribution);

    let first = chain(1).remove(0);

    let mut second = PayloadBlock::new();
    second.header.set_index(2);
    second.header.witness = Witness::new();
    second.header.set_prev_hash(first.hash());
    second.transactions = vec![signed_large_transaction(
        &settings,
        &keypair,
        FAR_SCRIPT_LEN,
    )];
    second.rebuild_merkle_root();
    let second = Arc::new(second);

    let mut third = Block::new();
    third.header.set_index(3);
    third.header.set_prev_hash(second.hash());
    third.header.set_merkle_root(UInt256::zero());
    third.header.set_next_consensus(UInt160::zero());
    third.header.set_timestamp(3);
    third.header.witness = Witness::new();

    vec![first, second, Arc::new(third)]
}

/// Parks a stand-in for a block of `cost` bytes at `index`: a small block
/// charged and counted as `cost` bytes, so that the byte cap of the unverified
/// cache can be reached without allocating that much.
fn park_stand_in(blockchain: &Blockchain, index: u32, cost: usize) {
    assert!(
        blockchain
            .cache
            .park_unverified_costing(index, far_block(index), cost),
        "stand-in fits the budget"
    );
}

mod part_1;
mod part_2;
