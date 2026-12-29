#![allow(unused_imports)]

use super::super::*;
use super::*;
use neo_execution::AccountState;
use neo_execution::fungible_token::PREFIX_ACCOUNT;
use neo_execution::gas_token::GasToken;
use neo_execution::ledger::validation::TransactionVerificationContext;
use neo_execution::native_contract::NativeContract;
use neo_primitives::{TransactionRemovalReason, UInt160, UInt256, VerifyResult, WitnessScope};
use neo_protocol::get_sign_data_vec;
use neo_protocol::payloads::block::Block;
use neo_protocol::payloads::conflicts::Conflicts;
use neo_protocol::payloads::signer::Signer;
use neo_protocol::payloads::transaction::Transaction;
use neo_protocol::payloads::transaction_attribute::TransactionAttribute;
use neo_protocol::payloads::witness::Witness;
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_storage::persistence::PersistenceDataCache;
use neo_storage::{StorageItem, StorageKey};
use neo_vm::BinarySerializer;
use neo_vm::ExecutionEngineLimits;
use neo_vm::OpCode;
use neo_wallets::KeyPair;
use num_bigint::BigInt;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

#[cfg(feature = "quarantine")]
#[test]
fn quarantine_episode_cap_is_two() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);
    let tx = signed_tx(&settings, 119, 3_0000_0000);
    let hash = tx.hash();
    add_succeed(&mut pool, tx, &snapshot, &settings);
    add_quarantine_support(&mut pool, &snapshot, &settings, 919);
    enable_quarantine(&mut pool, 4, 2_048);

    let mut first = quarantine_metadata(hash, 1_000);
    first.expires_at_unix_ms = 16_000;
    pool.quarantine_transaction(first, 1_000)
        .expect("first episode");
    let mut second = quarantine_metadata(hash, 16_000);
    second.expires_at_unix_ms = 31_000;
    pool.quarantine_transaction(second, 16_000)
        .expect("second episode");
    assert_eq!(
        pool.quarantine_transaction(quarantine_metadata(hash, 31_000), 31_000),
        Err(QuarantineError::LifetimeExhausted)
    );
}

#[cfg(feature = "quarantine")]
#[test]
fn quarantine_cumulative_lifetime_is_capped_at_sixty_seconds() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);
    let tx = signed_tx(&settings, 120, 3_0000_0000);
    let hash = tx.hash();
    add_succeed(&mut pool, tx, &snapshot, &settings);
    add_quarantine_support(&mut pool, &snapshot, &settings, 920);
    enable_quarantine(&mut pool, 4, 2_048);
    pool.quarantine_history.insert(
        hash,
        super::quarantine::QuarantineHistory {
            episodes: 1,
            cumulative_ms: 50_000,
        },
    );

    assert_eq!(
        pool.quarantine_transaction(quarantine_metadata(hash, 1_000), 1_000),
        Err(QuarantineError::LifetimeExhausted)
    );
}

#[cfg(feature = "quarantine")]
#[test]
fn context_and_rule_changes_do_not_reset_quarantine_history() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);
    let tx = signed_tx(&settings, 121, 3_0000_0000);
    let hash = tx.hash();
    add_succeed(&mut pool, tx, &snapshot, &settings);
    add_quarantine_support(&mut pool, &snapshot, &settings, 921);
    enable_quarantine(&mut pool, 4, 2_048);

    pool.quarantine_transaction(quarantine_metadata(hash, 1_000), 1_000)
        .expect("first episode");
    assert_eq!(pool.take_quarantine_expiry_reviews(31_000, 1).len(), 1);
    let mut second = quarantine_metadata(hash, 31_000);
    second.context = "changed context must not reset lifetime".to_string();
    second.rule_version = "restricted-probe-result-v2".to_string();
    pool.quarantine_transaction(second, 31_000)
        .expect("second episode");
    let metadata = pool
        .quarantine_metadata(&hash, 31_000)
        .expect("second label");
    assert_eq!(metadata.episode, 2);
    assert_eq!(metadata.cumulative_active_ms, 60_000);
}

#[cfg(feature = "quarantine")]
#[test]
fn expiry_restores_eligibility_and_schedules_bounded_review() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);
    let tx = signed_tx(&settings, 117, 3_0000_0000);
    let hash = tx.hash();
    add_succeed(&mut pool, tx, &snapshot, &settings);
    add_quarantine_support(&mut pool, &snapshot, &settings, 917);
    enable_quarantine(&mut pool, 4, 2_048);
    pool.quarantine_transaction(quarantine_metadata(hash, 1_000), 1_000)
        .expect("quarantine");

    assert!(
        !pool
            .local_proposal_transactions(2, 30_999)
            .iter()
            .any(|transaction| transaction.hash() == hash)
    );
    assert!(
        pool.local_proposal_transactions(2, 31_000)
            .iter()
            .any(|transaction| transaction.hash() == hash)
    );
    let reviews = pool.take_quarantine_expiry_reviews(31_000, 8);
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0].transaction_hash, hash);
    assert_eq!(reviews[0].expired_at_unix_ms, 31_000);
    assert!(pool.take_quarantine_expiry_reviews(31_000, 8).is_empty());
}

#[cfg(feature = "quarantine")]
#[test]
fn expiry_review_queue_evicts_oldest_at_its_bound() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);
    let transactions = [
        signed_tx(&settings, 123, 3_0000_0000),
        signed_tx(&settings, 124, 2_0000_0000),
        signed_tx(&settings, 125, 1_0000_0000),
    ];
    let hashes = transactions.each_ref().map(Transaction::hash);
    for transaction in transactions {
        add_succeed(&mut pool, transaction, &snapshot, &settings);
    }
    enable_quarantine(&mut pool, 1, 2_048);

    pool.quarantine_transaction(quarantine_metadata(hashes[0], 1_000), 1_000)
        .expect("first episode");
    pool.quarantine_transaction(quarantine_metadata(hashes[1], 31_000), 31_000)
        .expect("second hash");
    pool.quarantine_transaction(quarantine_metadata(hashes[2], 61_000), 61_000)
        .expect("third hash");
    let reviews = pool.take_quarantine_expiry_reviews(91_000, usize::MAX);
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0].transaction_hash, hashes[2]);
}

#[cfg(feature = "quarantine")]
#[test]
fn small_pool_cannot_be_fully_quarantined() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);
    let tx = signed_tx(&settings, 122, 3_0000_0000);
    let hash = tx.hash();
    add_succeed(&mut pool, tx, &snapshot, &settings);
    enable_quarantine(&mut pool, 4, 2_048);

    assert_eq!(
        pool.quarantine_transaction(quarantine_metadata(hash, 1_000), 1_000),
        Err(QuarantineError::ImpactLimitReached)
    );
    assert_eq!(pool.local_proposal_transactions(1, 1_000)[0].hash(), hash);
}

#[cfg(feature = "quarantine")]
#[test]
fn quarantine_impact_is_limited_to_one_percent_of_pool() {
    let settings = ProtocolSettings {
        memory_pool_max_transactions: 128,
        ..ProtocolSettings::default()
    };
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);
    let mut hashes = Vec::new();
    for key in 200u16..301 {
        let tx = quarantine_tx(&settings, key, 100_000_000 + i64::from(key) * 100_000);
        set_gas_balance(
            &snapshot,
            tx.sender().expect("signed transaction sender"),
            5_000_000_000,
        );
        hashes.push(tx.hash());
        add_succeed(&mut pool, tx, &snapshot, &settings);
    }
    assert_eq!(pool.verified_count(), 101);
    enable_quarantine(&mut pool, 1_024, 2_048);
    pool.quarantine_transaction(quarantine_metadata(hashes[0], 1_000), 1_000)
        .expect("one percent allows one");
    assert_eq!(
        pool.quarantine_transaction(quarantine_metadata(hashes[1], 1_000), 1_000),
        Err(QuarantineError::ImpactLimitReached)
    );
}

#[cfg(feature = "quarantine")]
#[test]
fn quarantine_ttl_is_clamped_to_thirty_seconds() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);
    let tx = signed_tx(&settings, 118, 3_0000_0000);
    let hash = tx.hash();
    add_succeed(&mut pool, tx, &snapshot, &settings);
    add_quarantine_support(&mut pool, &snapshot, &settings, 918);
    enable_quarantine(&mut pool, 4, 2_048);
    let mut metadata = quarantine_metadata(hash, 1_000);
    metadata.expires_at_unix_ms = 91_000;
    pool.quarantine_transaction(metadata, 1_000)
        .expect("overlong request must be clamped");
    let stored = pool
        .quarantine_metadata(&hash, 1_000)
        .expect("active metadata");
    assert_eq!(stored.expires_at_unix_ms, 31_000);
    assert_eq!(stored.cumulative_active_ms, 30_000);
}

#[cfg(feature = "quarantine")]
#[test]
fn local_proposal_scan_is_strictly_budgeted_and_advances_by_inspected_count() {
    let settings = ProtocolSettings {
        memory_pool_max_transactions: 512,
        ..ProtocolSettings::default()
    };
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);
    for key in 120u16..420 {
        let tx = quarantine_tx(&settings, key, 100_000_000 + i64::from(key) * 100_000);
        set_gas_balance(
            &snapshot,
            tx.sender().expect("signed transaction sender"),
            5_000_000_000,
        );
        add_succeed(&mut pool, tx, &snapshot, &settings);
    }
    pool.configure_quarantine(
        QuarantineConfig {
            automatic_enabled: true,
            max_entries: 10,
            max_ttl_ms: super::quarantine::QUARANTINE_TTL_MS,
            selection_scan_budget: 3,
        },
        1_000,
    )
    .expect("config");
    let first_three = pool.get_sorted_verified_transactions(3);
    let expected_first_cursor = first_three[2].hash();
    for tx in &first_three {
        pool.quarantine_transaction(quarantine_metadata(tx.hash(), 1_000), 1_000)
            .expect("quarantine");
    }

    assert!(pool.local_proposal_transactions(5, 1_100).is_empty());
    assert_eq!(pool.proposal_last_scan_count, 3);
    assert_eq!(
        pool.proposal_scan_cursor.as_ref().map(|item| item.hash),
        Some(expected_first_cursor)
    );
    let next = pool.local_proposal_transactions(1, 1_100);
    assert_eq!(next.len(), 1);
    assert_eq!(pool.proposal_last_scan_count, 1);
    assert_eq!(
        pool.proposal_scan_cursor.as_ref().map(|item| item.hash),
        Some(next[0].hash())
    );
}

#[cfg(feature = "quarantine")]
#[test]
fn large_pool_rotation_eventually_selects_every_interval() {
    let settings = ProtocolSettings {
        memory_pool_max_transactions: 128,
        ..ProtocolSettings::default()
    };
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);
    let mut expected = HashSet::new();
    for key in 1..=80 {
        let tx = signed_tx(&settings, key, 100_000_000 + i64::from(key) * 100_000);
        set_gas_balance(
            &snapshot,
            tx.sender().expect("signed transaction sender"),
            5_000_000_000,
        );
        expected.insert(tx.hash());
        add_succeed(&mut pool, tx, &snapshot, &settings);
    }
    assert_eq!(pool.verified_count(), expected.len());
    pool.configure_quarantine(
        QuarantineConfig {
            automatic_enabled: true,
            max_entries: 8,
            max_ttl_ms: super::quarantine::QUARANTINE_TTL_MS,
            selection_scan_budget: 7,
        },
        1_000,
    )
    .expect("config");

    let mut observed = HashSet::new();
    for _ in 0..expected.len() {
        let selected = pool.local_proposal_transactions(1, 1_100);
        assert_eq!(selected.len(), 1);
        assert!(pool.proposal_last_scan_count <= 7);
        observed.insert(selected[0].hash());
    }
    assert_eq!(
        observed, expected,
        "rotation must cover the entire real pool"
    );
}

#[test]
fn check_conflicts_step1_matches_any_common_signer() {
    // C# v3.11.2 `CheckConflicts` step 1 counts the conflicting fee of a pool
    // transaction that declared Conflicts against `tx` whenever the two share
    // ANY signer â€” not only when that pool tx involves `tx`'s payer.
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let payer_key = KeyPair::from_private_key(&[7u8; 32]).expect("keypair");
    let cosigner_key = KeyPair::from_private_key(&[8u8; 32]).expect("keypair");

    let mut target = Transaction::new();
    target.set_network_fee(1_0000_0000);
    target.set_system_fee(0);
    target.set_valid_until_block(1);
    target.set_script(vec![OpCode::PUSH1.byte()]);
    target.set_signers(vec![
        Signer::new(payer_key.get_script_hash(), WitnessScope::GLOBAL),
        Signer::new(cosigner_key.get_script_hash(), WitnessScope::GLOBAL),
    ]);
    let sign_data = get_sign_data_vec(&target, settings.network).expect("sign data");
    let mut witnesses = Vec::new();
    for keypair in [&payer_key, &cosigner_key] {
        let signature = keypair.sign(&sign_data).expect("sign");
        let mut invocation = Vec::with_capacity(signature.len() + 2);
        invocation.push(OpCode::PUSHDATA1.byte());
        invocation.push(signature.len() as u8);
        invocation.extend_from_slice(&signature);
        witnesses.push(Witness::new_with_scripts(
            invocation,
            keypair.get_verification_script(),
        ));
    }
    target.set_witnesses(witnesses);

    // A pool transaction signed only by the cosigner declares Conflicts
    // against `target`. Its signer list does not contain `target`'s payer, so
    // the pre-v3.11.2 payer-based fee match would have let `target` in.
    let attacker = build_signed_transaction(
        &settings,
        [8u8; 32],
        2_0000_0000,
        0,
        vec![conflict_attribute(&target)],
    );
    add_succeed(&mut pool, attacker, &snapshot, &settings);

    assert_add_result(
        &mut pool,
        target,
        &snapshot,
        &settings,
        VerifyResult::HasConflicts,
    );
}

#[test]
fn update_pool_for_block_persisted_evicts_unverified_conflicts() {
    // C# v3.11.2: the stale scan runs over verified AND unverified
    // transactions, so a demoted transaction whose Conflicts target was
    // persisted is evicted instead of lingering in the unverified cache.
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let persisted_tx = signed_tx(&settings, 9, 1_0000_0000);
    add_succeed(&mut pool, persisted_tx.clone(), &snapshot, &settings);

    // Same signer so the conflicts attribute passes the common-signer check.
    // Adding the higher-fee conflict replaces `persisted_tx` in the pool (C#
    // conflict replacement), so only the conflict transaction is demoted below.
    let unverified_conflict = build_signed_transaction(
        &settings,
        [9u8; 32],
        2_0000_0000,
        0,
        vec![conflict_attribute(&persisted_tx)],
    );
    add_succeed(&mut pool, unverified_conflict.clone(), &snapshot, &settings);

    pool.invalidate_verified_transactions();
    assert_eq!(pool.unverified_count(), 1);

    let mut block = Block::new();
    block.header.set_index(1);
    block.transactions = vec![persisted_tx.clone()];

    let removed = Arc::new(StdMutex::new(Vec::<UInt256>::new()));
    let removed_ref = removed.clone();
    pool.transaction_removed = Some(Box::new(move |_sender, args| {
        for tx in &args.transactions {
            removed_ref.lock().unwrap().push(tx.hash());
        }
    }));

    pool.update_pool_for_block_persisted(&block, &snapshot, &settings, false);

    assert!(!pool.contains_key(&persisted_tx.hash()));
    assert!(!pool.contains_key(&unverified_conflict.hash()));
    assert_eq!(pool.verified_count(), 0);
    assert_eq!(pool.unverified_count(), 0);
    assert!(
        removed
            .lock()
            .unwrap()
            .contains(&unverified_conflict.hash())
    );
}

#[test]
fn update_pool_for_block_persisted_short_circuits_when_empty() {
    let settings = ProtocolSettings::default();
    let snapshot = PersistenceDataCache::new(false);
    let mut pool = MemoryPool::new(&settings);

    let mut block = Block::new();
    block.header.set_index(1);
    block.transactions = vec![Transaction::new()];

    pool.update_pool_for_block_persisted(&block, &snapshot, &settings, false);
    assert_eq!(pool.count(), 0);
    assert_eq!(pool.verified_count(), 0);
    assert_eq!(pool.unverified_count(), 0);
}

#[test]
fn full_pool_low_fee_tx_rejects_with_out_of_memory_before_state_dependent_check() {
    let settings = ProtocolSettings {
        memory_pool_max_transactions: 2,
        ..Default::default()
    };
    let snapshot = PersistenceDataCache::new(false);
    let mut pool = test_balance_pool(&settings);

    let removals = Arc::new(StdMutex::new(Vec::new()));
    let removals_ref = removals.clone();
    pool.transaction_removed = Some(Box::new(move |_sender, args| {
        removals_ref
            .lock()
            .expect("removals lock")
            .extend(args.transactions.iter().map(|_| args.reason));
    }));

    add_succeed(
        &mut pool,
        signed_tx(&settings, 1, 50_000_000),
        &snapshot,
        &settings,
    );
    add_succeed(
        &mut pool,
        signed_tx(&settings, 2, 50_000_000),
        &snapshot,
        &settings,
    );

    // System fee exceeds the mock 50 GAS balance. Match C# v3.11.3 and NeoGo v0.124.0
    // by running O(1) non-VM state-dependent validation before returning `OutOfMemory`.
    let low_fee_unpayable = build_signed_transaction(
        &settings,
        [3u8; 32],
        1_000_000,
        100_0000_0000i64,
        Vec::new(),
    );
    assert_add_result(
        &mut pool,
        low_fee_unpayable,
        &snapshot,
        &settings,
        VerifyResult::InsufficientFunds,
    );
    // A payable low-fee tx that cannot beat the pool floor still returns `OutOfMemory`.
    let low_fee_payable = signed_tx(&settings, 4, 1_000_000);
    assert_add_result(
        &mut pool,
        low_fee_payable,
        &snapshot,
        &settings,
        VerifyResult::OutOfMemory,
    );
    assert_eq!(pool.count(), 2);
    assert!(removals.lock().expect("removals lock").is_empty());
}

#[test]
fn full_pool_expired_low_fee_tx_returns_expired_instead_of_out_of_memory() {
    let settings = ProtocolSettings {
        memory_pool_max_transactions: 2,
        ..Default::default()
    };
    let snapshot = PersistenceDataCache::new(false);
    let mut pool = test_balance_pool(&settings);

    // Seed current ledger height = 10 using NeoVM-serialized HashIndexState Struct(hash, index).
    let mut idx_bytes = vec![0x41, 0x02, 0x28, 0x20];
    idx_bytes.extend_from_slice(&[0u8; 32]);
    idx_bytes.extend_from_slice(&[0x21, 0x01, 10]);
    snapshot.add(
        neo_storage::StorageKey::new(neo_execution::LedgerContract::ID, vec![12]),
        neo_storage::StorageItem::from_bytes(idx_bytes),
    );

    let tx1 = build_signed_transaction_with_valid_until(
        &settings,
        [1u8; 32],
        50_000_000,
        0,
        Vec::new(),
        50,
    );
    add_succeed(&mut pool, tx1, &snapshot, &settings);
    let tx2 = build_signed_transaction_with_valid_until(
        &settings,
        [2u8; 32],
        50_000_000,
        0,
        Vec::new(),
        50,
    );
    add_succeed(&mut pool, tx2, &snapshot, &settings);

    let expired_low_fee = build_signed_transaction_with_valid_until(
        &settings,
        [3u8; 32],
        1_000_000,
        100_000,
        Vec::new(),
        10,
    );
    assert_add_result(
        &mut pool,
        expired_low_fee,
        &snapshot,
        &settings,
        VerifyResult::Expired,
    );
    assert_eq!(pool.count(), 2);
}

#[test]
fn sender_counts_and_try_get_with_verified_stay_consistent() {
    let settings = ProtocolSettings {
        memory_pool_max_transactions: 2,
        ..Default::default()
    };
    let snapshot = PersistenceDataCache::new(false);
    let mut pool = test_balance_pool(&settings);

    let sender1 = KeyPair::from_private_key(&[1u8; 32])
        .expect("k1")
        .get_script_hash();
    let sender2 = KeyPair::from_private_key(&[2u8; 32])
        .expect("k2")
        .get_script_hash();

    let tx1a = signed_tx(&settings, 1, 20_000_000);
    let tx1b = build_signed_transaction_with_valid_until(
        &settings,
        [1u8; 32],
        30_000_000,
        0,
        Vec::new(),
        2,
    );
    let tx2 = signed_tx(&settings, 2, 40_000_000);

    add_succeed(&mut pool, tx1a.clone(), &snapshot, &settings);
    add_succeed(&mut pool, tx1b.clone(), &snapshot, &settings);
    assert_eq!(pool.sender_transaction_count(&sender1), 2);
    assert!(pool.sender_transaction_count_reaches(&sender1, 2));
    assert!(!pool.sender_transaction_count_reaches(&sender1, 3));

    // Adding a higher-fee transaction evicts `tx1a` and updates `sender_counts`.
    add_succeed(&mut pool, tx2.clone(), &snapshot, &settings);
    assert_eq!(pool.sender_transaction_count(&sender1), 1);
    assert_eq!(pool.sender_transaction_count(&sender2), 1);
    assert!(pool.try_get_with_verified(&tx1a.hash()).is_none());
    assert!(matches!(
        pool.try_get_with_verified(&tx1b.hash()),
        Some((_, true))
    ));

    // Fast O(1) swap moves all verified items to unverified while keeping `sender_counts`.
    pool.invalidate_verified_transactions();
    assert_eq!(pool.verified_count(), 0);
    assert_eq!(pool.unverified_count(), 2);
    assert_eq!(pool.sender_transaction_count(&sender1), 1);
    assert_eq!(pool.sender_transaction_count(&sender2), 1);
    assert!(matches!(
        pool.try_get_with_verified(&tx1b.hash()),
        Some((_, false))
    ));
    assert!(matches!(
        pool.try_get_with_verified(&tx2.hash()),
        Some((_, false))
    ));

    // Persisting a block that contains a transaction conflicting with `tx1b` drops `tx1b`.
    let conflicting_persisted = build_signed_transaction(
        &settings,
        [4u8; 32],
        10_000_000,
        0,
        vec![conflict_attribute(&tx1b)],
    );
    let mut block = Block::new();
    block.header.set_index(1);
    block.transactions = vec![conflicting_persisted, tx2.clone()];

    pool.update_pool_for_block_persisted(&block, &snapshot, &settings, false);
    assert_eq!(pool.count(), 0);
    assert_eq!(pool.sender_transaction_count(&sender1), 0);
    assert_eq!(pool.sender_transaction_count(&sender2), 0);
}

#[test]
fn persisted_batch_without_snapshot_removes_both_conflict_directions_and_retires_tickets() {
    let settings = ProtocolSettings::default();
    let snapshot = PersistenceDataCache::new(false);
    let mut pool = test_balance_pool(&settings);
    let committed = signed_tx(&settings, 1, 25_000_000);
    let survivor = signed_tx(&settings, 2, 25_000_000);
    let target = signed_tx(&settings, 3, 25_000_000);
    let pending_conflict = build_signed_transaction(
        &settings,
        [1; 32],
        25_000_000,
        0,
        vec![conflict_attribute(&committed)],
    );
    for tx in [&committed, &survivor, &target] {
        assert_eq!(
            pool.try_add(tx.clone(), &snapshot, &settings),
            VerifyResult::Succeed
        );
    }
    assert!(pool.insert_unverified(pending_conflict));
    let epoch = pool.witness_tickets().current_epoch();
    assert!(
        pool.lookup_witness_ticket(&survivor.hash(), epoch, 0)
            .is_some()
    );

    let mut first = Block::new();
    first.header.set_index(1);
    first.transactions = vec![committed];
    let mut last = Block::new();
    last.header.set_index(2);
    last.transactions = vec![build_signed_transaction(
        &settings,
        [3; 32],
        25_000_000,
        0,
        vec![conflict_attribute(&target)],
    )];
    assert!(!pool.update_pool_after_persist(
        &[Arc::new(first), Arc::new(last)],
        None,
        &settings,
        false,
    ));
    assert_eq!(pool.count(), 1);
    assert!(matches!(
        pool.try_get_with_verified(&survivor.hash()),
        Some((_, false))
    ));
    assert!(pool.witness_tickets().current_epoch() > epoch);
    assert!(
        pool.lookup_witness_ticket(&survivor.hash(), epoch, 0)
            .is_none()
    );
}

#[test]
fn try_add_preverified_admits_valid_tx_and_rejects_tampered_witness() {
    let settings = ProtocolSettings::default();
    let snapshot = PersistenceDataCache::new(false);
    let mut pool = test_balance_pool(&settings);

    let tx = signed_tx(&settings, 7, 25_000_000);
    let tx_hash = tx.hash();
    assert_eq!(
        pool.try_add_preverified(tx.clone(), &snapshot, &settings),
        VerifyResult::Succeed
    );
    assert!(matches!(
        pool.try_get_with_verified(&tx_hash),
        Some((_, true))
    ));
    let epoch = pool.witness_tickets().current_epoch();
    assert!(pool.lookup_witness_ticket(&tx_hash, epoch, 0).is_some());
    assert!(
        pool.lookup_witness_ticket(&tx_hash, epoch + 1, 0).is_none(),
        "mismatched policy epoch must miss"
    );
    pool.invalidate_verified_transactions();
    assert!(
        pool.witness_tickets().current_epoch() > epoch,
        "demoting verified transactions must advance ticket epoch in O(1)"
    );
    assert!(pool.lookup_witness_ticket(&tx_hash, epoch, 0).is_none());
    assert!(
        pool.lookup_witness_ticket(&tx_hash, epoch + 1, 0).is_none(),
        "invalidated tx ticket must be cleared"
    );

    // Corrupting the signature on a second transaction must still fail when not preverified.
    let mut tampered = signed_tx(&settings, 8, 25_000_000);
    let keypair = KeyPair::from_private_key(&[8u8; 32]).expect("keypair");
    let mut bad_invoc = Vec::with_capacity(66);
    bad_invoc.push(OpCode::PUSHDATA1.byte());
    bad_invoc.push(64);
    bad_invoc.extend_from_slice(&[0xffu8; 64]);
    tampered.set_witnesses(vec![Witness::new_with_scripts(
        bad_invoc,
        keypair.get_verification_script(),
    )]);
    let result = pool.try_add(tampered, &snapshot, &settings);
    assert_ne!(result, VerifyResult::Succeed);
}

#[test]
fn small_capacity_pool_clamps_rebroadcast_threshold_without_div_by_zero() {
    let settings = ProtocolSettings::default();
    let snapshot = PersistenceDataCache::new(false);
    let mut pool = test_balance_pool(&settings);
    pool.capacity = 5;
    assert_eq!(pool.rebroadcast_multiplier_threshold(), 1);

    // Ensure reverify_unverified_transactions runs cleanly when capacity < 10.
    let tx = signed_tx(&settings, 9, 25_000_000);
    assert_eq!(
        pool.try_add(tx, &snapshot, &settings),
        VerifyResult::Succeed
    );
    let mut next_block = Block::new();
    next_block.header.set_index(1);
    pool.update_pool_for_block_persisted(&next_block, &snapshot, &settings, false);
    assert!(!pool.reverify_unverified_transactions(10, &snapshot, &settings, None));
}

#[test]
fn reverify_top_returns_false_with_header_backlog_and_throttles_above_max_block_txs() {
    let settings = ProtocolSettings {
        memory_pool_max_transactions: 1000,
        max_transactions_per_block: 2,
        ..Default::default()
    };
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    // Populate 3 unverified transactions and verify header backlog pauses and returns false.
    let mut unverified_txs = Vec::new();
    for i in 0..3u8 {
        let tx = signed_tx(&settings, 50 + i, 1_0000_0000 + i64::from(i) * 10_000);
        unverified_txs.push(tx);
    }
    for tx in &unverified_txs {
        add_succeed(&mut pool, tx.clone(), &snapshot, &settings);
    }
    pool.invalidate_verified_transactions();
    pool.verification_context =
        TransactionVerificationContext::with_balance_provider(|_, _| BigInt::from(50_0000_0000i64));
    assert_eq!(pool.unverified_count(), 3);
    assert!(
        !pool.reverify_top_unverified_transactions(10, &snapshot, &settings, true),
        "header backlog must short-circuit and return false"
    );
    assert_eq!(pool.unverified_count(), 3);
    assert_eq!(pool.verified_count(), 0);

    // Add 3 verified transactions so verified_count() (3) > max_transactions_per_block (2).
    for i in 0..3u8 {
        let tx = signed_tx(&settings, 70 + i, 1_0000_0000 + i64::from(i) * 10_000);
        add_succeed(&mut pool, tx, &snapshot, &settings);
    }
    assert_eq!(pool.verified_count(), 3);

    // Request up to 10 reverifications; C# throttles to 1 when verified > MaxTransactionsPerBlock.
    let still_pending = pool.reverify_top_unverified_transactions(10, &snapshot, &settings, false);
    assert!(still_pending);
    assert_eq!(pool.verified_count(), 4);
    assert_eq!(pool.unverified_count(), 2);
}

#[test]
fn snapshot_validation_cache_matches_mixed_reverify_outcomes() {
    use neo_execution::LedgerContract;

    let settings = ProtocolSettings {
        memory_pool_max_transactions: 1000,
        max_transactions_per_block: 512,
        ..Default::default()
    };
    let snapshot = PersistenceDataCache::new(false);
    let ledger = LedgerContract::new();
    ledger
        .set_current_block_state(&snapshot, &UInt256::from([0x11; 32]), 5)
        .expect("set block height");

    let mut pool = MemoryPool::new(&settings);
    let alice = KeyPair::from_private_key(&[0x21u8; 32])
        .unwrap()
        .get_script_hash();
    let bob = KeyPair::from_private_key(&[0x22u8; 32])
        .unwrap()
        .get_script_hash();
    let blocked = KeyPair::from_private_key(&[0x23u8; 32])
        .unwrap()
        .get_script_hash();
    set_gas_balance(&snapshot, alice, 300_000_000);
    set_gas_balance(&snapshot, bob, 200_000_000);
    set_gas_balance(&snapshot, blocked, 500_000_000);

    // Block `blocked` via PolicyContract storage layout (prefix 15 + account).
    let policy_id = PolicyContract::new().id();
    snapshot.update(
        StorageKey::create_with_uint160(policy_id, 15, &blocked),
        StorageItem::from_bytes(vec![]),
    );

    // 1. Two valid transactions from the same sender (Alice): together fit in 3.0 GAS.
    let valid_1 = build_signed_transaction_with_valid_until(
        &settings,
        [0x21u8; 32],
        100_000_000,
        0,
        Vec::new(),
        20,
    );
    let mut valid_2 = build_signed_transaction_with_valid_until(
        &settings,
        [0x21u8; 32],
        110_000_000,
        0,
        Vec::new(),
        20,
    );
    valid_2.set_nonce(2);
    // Re-sign valid_2 after changing nonce.
    let valid_2 = {
        let kp = KeyPair::from_private_key(&[0x21u8; 32]).unwrap();
        let mut tx = valid_2;
        let sd = get_sign_data_vec(&tx, settings.network).unwrap();
        let sig = kp.sign(&sd).unwrap();
        let mut inv = vec![OpCode::PUSHDATA1.byte(), sig.len() as u8];
        inv.extend_from_slice(&sig);
        tx.set_witnesses(vec![Witness::new_with_scripts(
            inv,
            kp.get_verification_script(),
        )]);
        tx
    };
    // 2. Third Alice tx exceeds remaining GAS balance (cumulative > 3.0 GAS -> insufficient funds).
    let over_budget = build_signed_transaction_with_valid_until(
        &settings,
        [0x21u8; 32],
        95_000_000,
        0,
        Vec::new(),
        21,
    );
    // 3. Expired at height 5 (valid_until_block = 5).
    let expired = build_signed_transaction_with_valid_until(
        &settings,
        [0x22u8; 32],
        100_000_000,
        0,
        Vec::new(),
        5,
    );
    // 4. Blocked sender.
    let blocked_tx = build_signed_transaction_with_valid_until(
        &settings,
        [0x23u8; 32],
        150_000_000,
        0,
        Vec::new(),
        20,
    );

    for tx in [
        valid_1.clone(),
        valid_2.clone(),
        over_budget.clone(),
        expired,
        blocked_tx,
    ] {
        assert!(pool.insert_unverified(tx));
    }

    assert!(!pool.reverify_unverified_transactions(10, &snapshot, &settings, None));
    assert_eq!(pool.verified_count(), 2);
    assert_eq!(pool.unverified_count(), 0);
    assert!(pool.contains_key(&valid_1.hash()));
    assert!(pool.contains_key(&valid_2.hash()));
    assert!(!pool.contains_key(&over_budget.hash()));
}

#[test]
fn anti_churn_hysteresis_blocks_penny_bump_rbf_and_restores_csharp_baseline() {
    let settings = ProtocolSettings {
        memory_pool_max_transactions: 100,
        ..Default::default()
    };
    let snapshot = PersistenceDataCache::new(false);
    let mut pool = test_balance_pool(&settings);
    let priv_key = [0x44u8; 32];

    // Seed original tx with fee 500_000.
    let base =
        build_signed_transaction_with_valid_until(&settings, priv_key, 500_000, 0, vec![], 20);
    let base_hash = base.hash();
    add_succeed(&mut pool, base, &snapshot, &settings);

    // Enable +10% (1000 bps) anti-churn hysteresis.
    pool.set_ai_anti_churn_policy(1_000, Some(32));
    assert_eq!(pool.ai_anti_churn_bump_bps(), 1_000);

    // +1 datoshi RBF conflict replacement must be rejected immediately with PolicyFail.
    let penny = build_signed_transaction_with_valid_until(
        &settings,
        priv_key,
        500_001,
        0,
        vec![TransactionAttribute::Conflicts(
            neo_protocol::payloads::conflicts::Conflicts::new(base_hash),
        )],
        20,
    );
    assert_eq!(
        pool.try_add(penny.clone(), &snapshot, &settings),
        VerifyResult::PolicyFail
    );

    // +15% replacement (575_000) succeeds.
    let genuine = build_signed_transaction_with_valid_until(
        &settings,
        priv_key,
        575_000,
        0,
        vec![TransactionAttribute::Conflicts(
            neo_protocol::payloads::conflicts::Conflicts::new(base_hash),
        )],
        20,
    );
    let genuine_hash = genuine.hash();
    add_succeed(&mut pool, genuine, &snapshot, &settings);
    assert!(pool.contains_key(&genuine_hash));

    // Clearing restores exact C# v3.11.3 +1 datoshi replacement parity.
    pool.clear_ai_anti_churn_policy();
    assert_eq!(pool.ai_anti_churn_bump_bps(), 0);
    let penny_after_clear = build_signed_transaction_with_valid_until(
        &settings,
        priv_key,
        575_001,
        0,
        vec![TransactionAttribute::Conflicts(
            neo_protocol::payloads::conflicts::Conflicts::new(genuine_hash),
        )],
        20,
    );
    add_succeed(&mut pool, penny_after_clear, &snapshot, &settings);
}

#[test]
fn invalidate_verified_small_into_large_preserves_counts_and_conflicts() {
    let settings = ProtocolSettings {
        memory_pool_max_transactions: 100,
        ..Default::default()
    };
    let snapshot = PersistenceDataCache::new(false);
    let mut pool = test_balance_pool(&settings);
    let target_hash = UInt256::from([0x77; 32]);

    // 5 verified txs (larger set) including one declaring a Conflicts attribute.
    for i in 0..5u8 {
        let attrs = if i == 0 {
            vec![TransactionAttribute::Conflicts(
                neo_protocol::payloads::conflicts::Conflicts::new(target_hash),
            )]
        } else {
            vec![]
        };
        let tx = build_signed_transaction_with_valid_until(
            &settings,
            [0x50 + i; 32],
            500_000 + i64::from(i) * 10_000,
            0,
            attrs,
            50,
        );
        add_succeed(&mut pool, tx, &snapshot, &settings);
    }
    // 2 unverified txs (smaller set).
    for i in 0..2u8 {
        let tx = build_signed_transaction_with_valid_until(
            &settings,
            [0x60 + i; 32],
            600_000 + i64::from(i) * 10_000,
            0,
            vec![TransactionAttribute::Conflicts(
                neo_protocol::payloads::conflicts::Conflicts::new(target_hash),
            )],
            50,
        );
        assert!(pool.insert_unverified(tx));
    }
    assert_eq!(pool.verified_count(), 5);
    assert_eq!(pool.unverified_count(), 2);

    pool.invalidate_verified_transactions();

    assert_eq!(pool.verified_count(), 0);
    assert_eq!(pool.unverified_count(), 7);
    assert_eq!(pool.unverified_sorted_tx_count(), 7);
    assert!(pool.conflicts.is_empty());
    assert_eq!(
        pool.unverified_conflicts
            .get(&target_hash)
            .map(std::collections::HashSet::len),
        Some(3)
    );
}

#[test]
fn test_firewall_checked_once() {
    let settings = ProtocolSettings {
        memory_pool_max_transactions: 100,
        ..Default::default()
    };
    let snapshot = PersistenceDataCache::new(false);
    let mut pool = test_balance_pool(&settings);
    let fw = Arc::new(crate::mempool::TxAnomalyFirewall::new());
    pool.set_tx_firewall(Some(Arc::clone(&fw)));
    assert!(pool.shares_tx_firewall(&fw));
    let other_fw = Arc::new(crate::mempool::TxAnomalyFirewall::new());
    assert!(!pool.shares_tx_firewall(&other_fw));

    let tx =
        build_signed_transaction_with_valid_until(&settings, [0x77u8; 32], 500_000, 0, vec![], 50);
    let now = neo_primitives::time_provider::unix_millis();
    fw.blacklist(
        crate::mempool::BlacklistDimension::TxHash(tx.hash()),
        60_000,
        "test",
        "manual",
        false,
        now,
    );
    // When firewall_checked is false, try_add_admitted rejects and increments hits.
    assert_eq!(
        pool.try_add_admitted(tx.clone(), &snapshot, &settings, false, None, None, false)
            .0,
        VerifyResult::PolicyFail
    );
    // When firewall_checked is true, try_add_admitted skips the duplicate check.
    assert_eq!(
        pool.try_add_admitted(tx, &snapshot, &settings, false, None, None, true)
            .0,
        VerifyResult::Succeed
    );
}

#[test]
fn test_conflicts_cap_evicts_lower_priority_non_signer() {
    let settings = ProtocolSettings {
        memory_pool_max_transactions: 512,
        ..Default::default()
    };
    let snapshot = PersistenceDataCache::new(false);
    let mut pool = test_balance_pool(&settings);
    let target = UInt256::from([0x88; 32]);

    for i in 0..256u16 {
        let mut key = [0x10u8; 32];
        key[..2].copy_from_slice(&i.to_le_bytes());
        let tx = build_signed_transaction_with_valid_until(
            &settings,
            key,
            500_000,
            i64::from(i),
            vec![TransactionAttribute::Conflicts(
                neo_protocol::payloads::conflicts::Conflicts::new(target),
            )],
            50,
        );
        add_succeed(&mut pool, tx, &snapshot, &settings);
    }
    assert_eq!(pool.conflicts.get(&target).map(HashSet::len), Some(256));

    // A higher-fee tx from an unrelated signer must evict one low-fee conflict.
    let high_tx = build_signed_transaction_with_valid_until(
        &settings,
        [0xFEu8; 32],
        1_000_000,
        999,
        vec![TransactionAttribute::Conflicts(
            neo_protocol::payloads::conflicts::Conflicts::new(target),
        )],
        50,
    );
    let high_hash = high_tx.hash();
    add_succeed(&mut pool, high_tx, &snapshot, &settings);
    assert!(pool.verified.contains_key(&high_hash));
    assert_eq!(pool.conflicts.get(&target).map(HashSet::len), Some(256));
}

#[test]
fn test_conflicts_cap_evicts_lowest_priority_not_unrelated_signer() {
    let settings = ProtocolSettings {
        memory_pool_max_transactions: 512,
        ..Default::default()
    };
    let snapshot = PersistenceDataCache::new(false);
    let mut pool = test_balance_pool(&settings);
    let target = UInt256::from([0x99; 32]);

    // Alice has a higher-fee transaction referencing `target`.
    let alice_tx = build_signed_transaction_with_valid_until(
        &settings,
        [0xAAu8; 32],
        1_000_000,
        1,
        vec![TransactionAttribute::Conflicts(
            neo_protocol::payloads::conflicts::Conflicts::new(target),
        )],
        50,
    );
    let alice_hash = alice_tx.hash();
    add_succeed(&mut pool, alice_tx, &snapshot, &settings);

    // Bob fills the remaining 255 slots with cheaper spam referencing `target`.
    let bob_key = [0xBBu8; 32];
    for i in 0..255u32 {
        let tx = build_signed_transaction_with_valid_until(
            &settings,
            bob_key,
            500_000,
            i64::from(i + 1),
            vec![TransactionAttribute::Conflicts(
                neo_protocol::payloads::conflicts::Conflicts::new(target),
            )],
            50,
        );
        add_succeed(&mut pool, tx, &snapshot, &settings);
    }
    assert_eq!(pool.conflicts.get(&target).map(HashSet::len), Some(256));

    // Bob submits a higher-fee tx referencing `target`; Bob's spam must be evicted, not Alice.
    let bob_high = build_signed_transaction_with_valid_until(
        &settings,
        bob_key,
        2_000_000,
        999,
        vec![TransactionAttribute::Conflicts(
            neo_protocol::payloads::conflicts::Conflicts::new(target),
        )],
        50,
    );
    let bob_high_hash = bob_high.hash();
    add_succeed(&mut pool, bob_high, &snapshot, &settings);
    assert!(pool.verified.contains_key(&bob_high_hash));
    assert!(
        pool.verified.contains_key(&alice_hash),
        "Alice's higher-priority tx must not be evicted by Bob's cheaper spam"
    );
    assert_eq!(pool.conflicts.get(&target).map(HashSet::len), Some(256));
}
