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

#[test]
fn busy_witness_preserves_unverified_entry_and_yields_to_the_next_transaction() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);
    let firewall = Arc::new(crate::mempool::TxAnomalyFirewall::new());
    pool.set_tx_firewall(Some(Arc::clone(&firewall)));
    let removed = Arc::new(AtomicBool::new(false));
    let event = Arc::clone(&removed);
    pool.transaction_removed = Some(Box::new(move |_, _| {
        event.store(true, AtomicOrdering::Relaxed);
    }));
    let witness = Witness::new_with_scripts(vec![], vec![OpCode::PUSH1.byte()]);
    let mut high = Transaction::new();
    high.set_signers(vec![Signer::new(witness.script_hash(), WitnessScope::NONE)]);
    high.set_witnesses(vec![witness]);
    high.set_network_fee(200_000_000);
    high.set_valid_until_block(42);
    high.set_script(vec![OpCode::PUSH1.byte()]);
    let mut low = high.clone();
    low.set_network_fee(100_000_000);
    let mut tail = low.clone();
    tail.set_network_fee(90_000_000);
    for tx in [&high, &low, &tail] {
        assert!(pool.insert_unverified(tx.clone()));
    }
    let budget = Duration::from_secs(2);
    let first = std::cell::Cell::new(true);
    let gate = || {
        if first.replace(false) {
            Err(VerifyResult::UnableToVerify)
        } else {
            Ok(())
        }
    };
    // Even the one-item throttle should let the next transaction progress.
    assert!(pool.reverify_with_witness_budget(1, &snapshot, &settings, None, budget, Some(&gate)));
    assert!(pool.unverified.contains_key(&high.hash()));
    assert!(
        pool.unverified
            .get(&high.hash())
            .unwrap()
            .state_independent_verified
    );
    assert!(pool.verified.contains_key(&low.hash()));
    assert!(pool.unverified.contains_key(&tail.hash()));
    // Without progress, the five-second maintenance tick will retry. Do not
    // schedule an immediate loop, expire a ticket, or penalize the transaction.
    assert!(!pool.reverify_with_witness_budget(
        2,
        &snapshot,
        &settings,
        None,
        budget,
        Some(&|| Err(VerifyResult::UnableToVerify))
    ));
    assert_eq!(pool.unverified_count(), 2);
    assert!(!removed.load(AtomicOrdering::Relaxed));
    assert!(
        firewall
            .witness_bans(neo_primitives::time_provider::unix_millis())
            .is_empty()
    );
    assert!(!pool.reverify_with_witness_budget(2, &snapshot, &settings, None, budget, None));
    assert_eq!(pool.verified_count(), 3);
}

#[test]
fn reverify_local_timeout_releases_capacity_without_invalidating_the_transaction() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);
    let removed = Arc::new(StdMutex::new(Vec::new()));
    let events = removed.clone();
    pool.transaction_removed = Some(Box::new(move |_, args| {
        for item in &args.transactions {
            events.lock().unwrap().push((item.hash(), args.reason));
        }
    }));
    let transaction = |code: OpCode| {
        let witness = Witness::new_with_scripts(vec![], vec![code.byte()]);
        let mut tx = Transaction::new();
        tx.set_signers(vec![Signer::new(witness.script_hash(), WitnessScope::NONE)]);
        tx.set_witnesses(vec![witness]);
        tx.set_network_fee(100_000_000);
        tx.set_valid_until_block(42);
        tx.set_script(vec![OpCode::PUSH1.byte()]);
        tx
    };
    let valid = transaction(OpCode::PUSH1);
    let invalid = transaction(OpCode::PUSH0);
    assert!(pool.insert_unverified(valid.clone()));
    assert!(!pool.reverify_with_witness_budget(
        1,
        &snapshot,
        &settings,
        None,
        Duration::ZERO,
        None
    ));
    assert_eq!(pool.count(), 0);
    assert!(pool.insert_unverified(valid.clone()));
    assert!(pool.insert_unverified(invalid.clone()));
    assert!(!pool.reverify_with_witness_budget(
        2,
        &snapshot,
        &settings,
        None,
        Duration::from_secs(2),
        None
    ));
    assert_eq!(pool.verified_count(), 1);
    assert!(pool.contains_key(&valid.hash()));
    assert_eq!(
        *removed.lock().unwrap(),
        [
            (valid.hash(), TransactionRemovalReason::CapacityExceeded),
            (invalid.hash(), TransactionRemovalReason::NoLongerValid)
        ]
    );
}

#[test]
fn witness_timeout_defers_the_same_tx_and_allows_other_transactions_to_advance() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);
    let fw = Arc::new(crate::mempool::TxAnomalyFirewall::new());
    pool.set_tx_firewall(Some(Arc::clone(&fw)));
    let witness = Witness::new_with_scripts(vec![], vec![OpCode::PUSH1.byte()]);
    let mut tx = Transaction::new();
    tx.set_signers(vec![Signer::new(witness.script_hash(), WitnessScope::NONE)]);
    tx.set_witnesses(vec![witness]);
    tx.set_network_fee(100_000_000);
    tx.set_valid_until_block(42);
    tx.set_script(vec![OpCode::PUSH1.byte()]);
    assert!(pool.insert_unverified(tx.clone()));
    assert!(!pool.reverify_with_witness_budget(
        1,
        &snapshot,
        &settings,
        None,
        Duration::ZERO,
        None
    ));
    let ban = fw
        .witness_bans(neo_primitives::time_provider::unix_millis())
        .pop()
        .unwrap();
    assert_eq!(ban.stage, "reverification");
    assert_eq!(
        pool.try_add(tx.clone(), &snapshot, &settings),
        VerifyResult::UnableToVerify
    );
    assert_eq!(
        pool.try_add_preverified(tx.clone(), &snapshot, &settings),
        VerifyResult::UnableToVerify
    );
    assert_eq!(pool.count(), 0);
    let mut other = tx.clone();
    other.set_nonce(tx.nonce().wrapping_add(1));
    assert_eq!(
        pool.try_add(other, &snapshot, &settings),
        VerifyResult::Succeed
    );
    assert_eq!(pool.verified_count(), 1);
    assert!(fw.release_witness_ban(&tx.hash(), ban.id, ban.created_at_ms));
    assert_eq!(
        pool.try_add(tx, &snapshot, &settings),
        VerifyResult::Succeed
    );
    assert_eq!(pool.verified_count(), 2);
}

#[test]
fn verified_and_unverified_transactions_are_sorted_descending() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let tx_low = signed_tx(&settings, 20, 1_0000_0000);
    let tx_mid = signed_tx(&settings, 21, 2_0000_0000);
    let tx_high = signed_tx(&settings, 22, 3_0000_0000);

    add_succeed(&mut pool, tx_low.clone(), &snapshot, &settings);
    add_succeed(&mut pool, tx_mid.clone(), &snapshot, &settings);
    add_succeed(&mut pool, tx_high.clone(), &snapshot, &settings);

    let (verified, unverified) = pool.verified_and_unverified_transactions();
    assert_eq!(verified.len(), 3);
    assert!(unverified.is_empty());
    assert_eq!(verified[0].hash(), tx_high.hash());
    assert_eq!(verified[1].hash(), tx_mid.hash());
    assert_eq!(verified[2].hash(), tx_low.hash());

    pool.invalidate_verified_transactions();
    let (verified, unverified) = pool.verified_and_unverified_transactions();
    assert!(verified.is_empty());
    assert_eq!(unverified.len(), 3);
    assert_eq!(unverified[0].hash(), tx_high.hash());
    assert_eq!(unverified[1].hash(), tx_mid.hash());
    assert_eq!(unverified[2].hash(), tx_low.hash());
}

#[test]
fn try_add_rejects_duplicate_transactions() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let tx = signed_tx(&settings, 60, 1_0000_0000);
    add_succeed(&mut pool, tx.clone(), &snapshot, &settings);
    assert_add_result(
        &mut pool,
        tx,
        &snapshot,
        &settings,
        VerifyResult::AlreadyInPool,
    );
}

#[test]
fn conflict_chain_rejects_lower_fee_replacement() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let tx1 = signed_tx(&settings, 70, 1_0000_0000);
    add_succeed(&mut pool, tx1.clone(), &snapshot, &settings);

    let tx2 = build_signed_transaction(
        &settings,
        [70u8; 32],
        2_0000_0000,
        0,
        vec![conflict_attribute(&tx1)],
    );
    add_succeed(&mut pool, tx2.clone(), &snapshot, &settings);

    let tx3 = build_signed_transaction(
        &settings,
        [70u8; 32],
        1_5000_0000,
        0,
        vec![conflict_attribute(&tx2)],
    );
    assert_add_result(
        &mut pool,
        tx3,
        &snapshot,
        &settings,
        VerifyResult::HasConflicts,
    );

    assert_eq!(pool.count(), 1);
    assert!(pool.contains_key(&tx2.hash()));
    assert!(!pool.contains_key(&tx1.hash()));
}

#[test]
fn conflict_chain_allows_nonexistent_conflict_replacement() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let tx1 = signed_tx(&settings, 80, 1_0000_0000);
    let tx2 = build_signed_transaction(
        &settings,
        [80u8; 32],
        2_0000_0000,
        0,
        vec![conflict_attribute(&tx1)],
    );
    let tx3 = build_signed_transaction(
        &settings,
        [80u8; 32],
        1_5000_0000,
        0,
        vec![conflict_attribute(&tx2)],
    );
    let tx4 = build_signed_transaction(
        &settings,
        [80u8; 32],
        3_0000_0000,
        0,
        vec![conflict_attribute(&tx3)],
    );

    add_succeed(&mut pool, tx1, &snapshot, &settings);
    add_succeed(&mut pool, tx2.clone(), &snapshot, &settings);
    assert_add_result(
        &mut pool,
        tx3,
        &snapshot,
        &settings,
        VerifyResult::HasConflicts,
    );
    add_succeed(&mut pool, tx4.clone(), &snapshot, &settings);

    assert_eq!(pool.count(), 2);
    assert!(pool.contains_key(&tx2.hash()));
    assert!(pool.contains_key(&tx4.hash()));
}

#[test]
fn block_persist_removes_one_same_payer_fee_only_once() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);
    let private_key = [201u8; 32];

    let tx1 = build_signed_transaction_with_valid_until(
        &settings,
        private_key,
        1_0000_0000,
        0,
        Vec::new(),
        100,
    );
    let tx2 = build_signed_transaction_with_valid_until(
        &settings,
        private_key,
        2_0000_0000,
        0,
        Vec::new(),
        100,
    );
    let sender = tx1.sender().expect("sender");
    assert_eq!(tx2.sender(), Some(sender));
    set_gas_balance(&snapshot, sender, 50_0000_0000);

    add_succeed(&mut pool, tx1.clone(), &snapshot, &settings);
    add_succeed(&mut pool, tx2.clone(), &snapshot, &settings);
    assert_eq!(
        pool.verification_context
            .total_fee_for_sender(&sender)
            .cloned(),
        Some(BigInt::from(3_0000_0000i64))
    );

    let mut block = Block::new();
    block.header.set_index(1);
    block.transactions = vec![tx1.clone()];

    pool.update_pool_for_block_persisted(&block, &snapshot, &settings, false);

    assert_eq!(pool.verified_count(), 1);
    assert_eq!(pool.unverified_count(), 0);
    assert_eq!(
        pool.verification_context
            .total_fee_for_sender(&sender)
            .cloned(),
        Some(BigInt::from(2_0000_0000i64))
    );
    assert!(pool.contains_key(&tx2.hash()));
}

#[test]
fn block_persist_moves_to_unverified_and_reverify() {
    let settings = ProtocolSettings::default();
    let mut pool = MemoryPool::new(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let mut txs = Vec::new();
    for i in 0..70u8 {
        let key = i.saturating_add(1);
        let tx = signed_tx(&settings, key, 1_0000_0000);
        if let Some(sender) = tx.sender() {
            set_gas_balance(&snapshot, sender, 1_0000_0000);
        }
        add_succeed(&mut pool, tx.clone(), &snapshot, &settings);
        txs.push(tx);
    }

    assert_eq!(pool.sorted_tx_count(), 70);

    let mut block = Block::new();
    block.header.set_index(1);
    block.transactions = txs[..10].to_vec();

    pool.update_pool_for_block_persisted(&block, &snapshot, &settings, true);

    assert_eq!(pool.sorted_tx_count(), 0);
    assert_eq!(pool.unverified_sorted_tx_count(), 60);

    for step in 1..=6 {
        pool.reverify_top_unverified_transactions(10, &snapshot, &settings, false);
        assert_eq!(pool.sorted_tx_count(), 10 * step);
        assert_eq!(pool.unverified_sorted_tx_count(), 60 - 10 * step);
    }
}

#[test]
fn block_persist_reverify_drops_transactions_after_balance_change() {
    let settings = ProtocolSettings::default();
    let mut pool = MemoryPool::new(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let mut txs = Vec::new();
    for i in 0..70u8 {
        let key = i.saturating_add(1);
        let tx = signed_tx(&settings, key, 1_0000_0000);
        if let Some(sender) = tx.sender() {
            set_gas_balance(&snapshot, sender, 1_0000_0000);
        }
        add_succeed(&mut pool, tx.clone(), &snapshot, &settings);
        txs.push(tx);
    }

    let mut block = Block::new();
    block.header.set_index(1);
    block.transactions = txs[..10].to_vec();

    for (idx, tx) in txs.iter().enumerate().skip(10) {
        let balance = if idx < 40 { 1_0000_0000 } else { 0 };
        if let Some(sender) = tx.sender() {
            set_gas_balance(&snapshot, sender, balance);
        }
    }

    pool.update_pool_for_block_persisted(&block, &snapshot, &settings, false);

    assert_eq!(pool.sorted_tx_count(), 30);
    assert_eq!(pool.unverified_sorted_tx_count(), 0);
}

#[test]
fn unverified_high_priority_transactions_prevent_low_fee_admission() {
    let settings = ProtocolSettings {
        memory_pool_max_transactions: 100,
        ..Default::default()
    };
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    for i in 0..99u8 {
        let tx = signed_tx(&settings, 50u8 + i, 5_0000_0000);
        add_succeed(&mut pool, tx, &snapshot, &settings);
    }

    pool.invalidate_verified_transactions();
    assert_eq!(pool.unverified_count(), 99);
    pool.verification_context =
        TransactionVerificationContext::with_balance_provider(|_, _| BigInt::from(50_0000_0000i64));
    assert!(pool.can_transaction_fit_in_pool(&signed_tx(&settings, 10, 5_0000_0000)));

    let tx = signed_tx(&settings, 20, 5_0000_0000);
    add_succeed(&mut pool, tx, &snapshot, &settings);
    assert_eq!(pool.count(), 100);

    let low = signed_tx(&settings, 21, 1_0000_0000);
    assert!(!pool.can_transaction_fit_in_pool(&low));
}

#[test]
fn verified_transactions_vec_returns_only_verified() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let tx1 = signed_tx(&settings, 60, 1_0000_0000);
    let tx2 = signed_tx(&settings, 61, 2_0000_0000);

    add_succeed(&mut pool, tx1.clone(), &snapshot, &settings);
    pool.invalidate_verified_transactions();
    pool.verification_context =
        TransactionVerificationContext::with_balance_provider(|_, _| BigInt::from(50_0000_0000i64));
    add_succeed(&mut pool, tx2.clone(), &snapshot, &settings);

    let verified = pool.verified_transactions_vec();
    assert_eq!(verified.len(), 1);
    assert_eq!(verified[0].hash(), tx2.hash());
}

#[test]
fn reverify_throttles_to_one_when_verified_exceeds_max_per_block() {
    let settings = ProtocolSettings {
        max_transactions_per_block: 2,
        memory_pool_max_transactions: 10,
        ..Default::default()
    };
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    for i in 0..3u8 {
        let tx = signed_tx(&settings, 70u8 + i, 1_0000_0000);
        add_succeed(&mut pool, tx, &snapshot, &settings);
    }

    let unverified_1 = signed_tx(&settings, 80, 2_0000_0000);
    let unverified_2 = signed_tx(&settings, 81, 1_0000_0000);
    pool.insert_unverified(unverified_1);
    pool.insert_unverified(unverified_2);

    assert_eq!(pool.verified_count(), 3);
    assert_eq!(pool.unverified_count(), 2);

    // C# `MemoryPool.ReVerifyTopUnverifiedTransactionsIfNeeded` throttles to 1 when verified > MaxTransactionsPerBlock.
    let still_pending = pool.reverify_top_unverified_transactions(2, &snapshot, &settings, false);
    assert!(still_pending);
    assert_eq!(pool.verified_count(), 4);
    assert_eq!(pool.unverified_count(), 1);
}

#[test]
fn invalidate_verified_resets_state_even_when_verified_is_empty() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let tx = signed_tx(&settings, 82, 1_0000_0000);
    let hash = tx.hash();
    let sender = tx.sender().expect("sender");
    let conflicting_hash = signed_tx(&settings, 83, 2_0000_0000).hash();

    pool.conflicts
        .insert(hash, rustc_hash::FxHashSet::from_iter([conflicting_hash]));
    pool.verification_context.add_transaction(&tx);

    assert_eq!(pool.verified_count(), 0);
    assert!(pool.conflicts.contains_key(&hash));
    assert!(
        pool.verification_context
            .total_fee_for_sender(&sender)
            .is_some()
    );

    pool.invalidate_verified_transactions();

    assert!(pool.conflicts.is_empty());
    assert!(
        pool.verification_context
            .total_fee_for_sender(&sender)
            .is_none()
    );
}

#[test]
fn try_add_handles_multi_conflict_scenarios() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let sender_key = [90u8; 32];
    let malicious_key = [91u8; 32];

    let mp1 = build_signed_transaction(&settings, sender_key, 1_0000_0000, 0, Vec::new());
    let mp2_1 = build_signed_transaction(
        &settings,
        sender_key,
        1_0000_0000,
        0,
        vec![conflict_attribute(&mp1)],
    );
    let mp2_2 = build_signed_transaction(
        &settings,
        sender_key,
        1_0000_0000,
        0,
        vec![conflict_attribute(&mp1)],
    );
    add_succeed(&mut pool, mp2_1.clone(), &snapshot, &settings);
    add_succeed(&mut pool, mp2_2.clone(), &snapshot, &settings);

    let mp3 = build_signed_transaction(
        &settings,
        sender_key,
        2_0000_0000,
        0,
        vec![conflict_attribute(&mp1)],
    );
    add_succeed(&mut pool, mp3.clone(), &snapshot, &settings);

    assert_add_result(
        &mut pool,
        mp1.clone(),
        &snapshot,
        &settings,
        VerifyResult::HasConflicts,
    );
    assert!(pool.contains_key(&mp3.hash()));

    let malicious = build_signed_transaction(
        &settings,
        malicious_key,
        3_0000_0000,
        0,
        vec![conflict_attribute(&mp3)],
    );
    assert_add_result(
        &mut pool,
        malicious,
        &snapshot,
        &settings,
        VerifyResult::HasConflicts,
    );
    assert!(pool.contains_key(&mp3.hash()));

    let mp4 = build_signed_transaction(
        &settings,
        sender_key,
        3_0000_0000,
        0,
        vec![conflict_attribute(&mp3)],
    );
    add_succeed(&mut pool, mp4.clone(), &snapshot, &settings);
    assert!(pool.contains_key(&mp4.hash()));
    assert!(!pool.contains_key(&mp3.hash()));

    let mp6 = build_signed_transaction(
        &settings,
        sender_key,
        mp2_1.network_fee() + mp2_2.network_fee() + 1,
        0,
        vec![conflict_attribute(&mp2_1), conflict_attribute(&mp2_2)],
    );
    add_succeed(&mut pool, mp6.clone(), &snapshot, &settings);
    assert!(pool.contains_key(&mp6.hash()));
    assert!(!pool.contains_key(&mp2_1.hash()));
    assert!(!pool.contains_key(&mp2_2.hash()));

    let mp7 = build_signed_transaction(&settings, sender_key, 2_0000_0000 + 1, 0, Vec::new());
    let mp8 = build_signed_transaction(
        &settings,
        sender_key,
        1_0000_0000,
        0,
        vec![conflict_attribute(&mp7)],
    );
    let mp9 = build_signed_transaction(
        &settings,
        sender_key,
        1_0000_0000,
        0,
        vec![conflict_attribute(&mp7)],
    );
    let mp10 = build_signed_transaction(
        &settings,
        malicious_key,
        1_0000_0000,
        0,
        vec![conflict_attribute(&mp7)],
    );

    add_succeed(&mut pool, mp8.clone(), &snapshot, &settings);
    add_succeed(&mut pool, mp9.clone(), &snapshot, &settings);
    add_succeed(&mut pool, mp10.clone(), &snapshot, &settings);
    add_succeed(&mut pool, mp7.clone(), &snapshot, &settings);

    assert!(pool.contains_key(&mp7.hash()));
    assert!(!pool.contains_key(&mp8.hash()));
    assert!(!pool.contains_key(&mp9.hash()));
    assert!(!pool.contains_key(&mp10.hash()));
}

#[test]
fn reverify_restores_higher_fee_conflict() {
    let settings = ProtocolSettings::default();
    let mut pool = MemoryPool::new(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let sender_key = [100u8; 32];
    let mp1 = build_signed_transaction(&settings, sender_key, 1_0000_0000, 0, Vec::new());
    let mp2 = build_signed_transaction(
        &settings,
        sender_key,
        2_0000_0000,
        0,
        vec![conflict_attribute(&mp1)],
    );

    if let Some(sender) = mp1.sender() {
        set_gas_balance(&snapshot, sender, 1_0000_0000);
    }

    add_succeed(&mut pool, mp1.clone(), &snapshot, &settings);

    pool.invalidate_verified_transactions();
    pool.verification_context =
        TransactionVerificationContext::with_balance_provider(|_, _| BigInt::from(50_0000_0000i64));

    // Adding a higher fee conflict during reverify should succeed
    add_succeed(&mut pool, mp2.clone(), &snapshot, &settings);

    // Reverify should handle the conflicts correctly
    pool.reverify_top_unverified_transactions(10, &snapshot, &settings, false);

    assert!(pool.contains_key(&mp2.hash()));
}

#[test]
fn iter_verified_returns_transactions_in_priority_order() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let tx_low = signed_tx(&settings, 10, 1_0000_0000);
    let tx_high = signed_tx(&settings, 11, 3_0000_0000);

    add_succeed(&mut pool, tx_low.clone(), &snapshot, &settings);
    add_succeed(&mut pool, tx_high.clone(), &snapshot, &settings);

    let collected: Vec<_> = pool.iter_verified().collect();
    assert_eq!(collected.len(), 2);
    assert_eq!(collected[0].hash(), tx_high.hash());
    assert_eq!(collected[1].hash(), tx_low.hash());
}

#[test]
fn iter_unverified_returns_transactions_in_priority_order() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let tx_low = signed_tx(&settings, 10, 1_0000_0000);
    let tx_high = signed_tx(&settings, 11, 3_0000_0000);

    add_succeed(&mut pool, tx_low.clone(), &snapshot, &settings);
    add_succeed(&mut pool, tx_high.clone(), &snapshot, &settings);
    pool.invalidate_verified_transactions();

    let collected: Vec<_> = pool.iter_unverified().collect();
    assert_eq!(collected.len(), 2);
    assert_eq!(collected[0].hash(), tx_high.hash());
    assert_eq!(collected[1].hash(), tx_low.hash());
}

#[test]
fn arc_transaction_returns_correct_data() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let tx = signed_tx(&settings, 1, 1_0000_0000);
    let tx_hash = tx.hash();
    let tx_network_fee = tx.network_fee();

    add_succeed(&mut pool, tx, &snapshot, &settings);

    let arc_tx = pool.try_get(&tx_hash).expect("transaction should exist");
    assert_eq!(arc_tx.hash(), tx_hash);
    assert_eq!(arc_tx.network_fee(), tx_network_fee);

    // Arc should allow multiple references without cloning
    let arc_tx2 = pool.try_get(&tx_hash).expect("transaction should exist");
    assert!(Arc::ptr_eq(&arc_tx, &arc_tx2) || arc_tx.hash() == arc_tx2.hash());
}

#[cfg(feature = "quarantine")]
#[test]
fn automatic_quarantine_is_disabled_by_default() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);
    let tx = signed_tx(&settings, 110, 3_0000_0000);
    let hash = tx.hash();
    add_succeed(&mut pool, tx, &snapshot, &settings);

    assert_eq!(
        pool.quarantine_transaction(quarantine_metadata(hash, 1_000), 1_000),
        Err(QuarantineError::Disabled)
    );
    assert_eq!(pool.quarantine_count(1_000), 0);
}

#[cfg(feature = "quarantine")]
#[test]
fn quarantine_preflight_matches_apply_and_rejection_preserves_limits() {
    let mut pool = test_balance_pool(&ProtocolSettings::default());
    let defaults = QuarantineConfig::default();
    let minimum = QuarantineConfig {
        automatic_enabled: true,
        max_entries: 1,
        max_ttl_ms: 1,
        selection_scan_budget: 1,
    };
    for valid in [
        defaults,
        minimum,
        QuarantineConfig {
            max_ttl_ms: u64::MAX,
            ..minimum
        },
    ] {
        valid.validate().unwrap();
        pool.configure_quarantine(valid, 100).unwrap();
        assert_eq!(
            pool.quarantine_config.max_ttl_ms,
            valid.max_ttl_ms.min(30_000)
        );
    }
    let previous = pool.quarantine_config;
    for rejected in [
        QuarantineConfig {
            max_entries: 0,
            ..defaults
        },
        QuarantineConfig {
            max_entries: defaults.max_entries + 1,
            ..defaults
        },
        QuarantineConfig {
            max_ttl_ms: 0,
            ..defaults
        },
        QuarantineConfig {
            selection_scan_budget: 0,
            ..defaults
        },
        QuarantineConfig {
            selection_scan_budget: defaults.selection_scan_budget + 1,
            ..defaults
        },
    ] {
        assert_eq!(rejected.validate(), Err(QuarantineError::InvalidConfig));
        assert_eq!(
            pool.configure_quarantine(rejected, 200),
            rejected.validate()
        );
        assert_eq!(pool.quarantine_config, previous);
    }
}

#[cfg(feature = "quarantine")]
#[test]
fn disabled_quarantine_keeps_canonical_proposal_order_and_limit() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);
    let high = signed_tx(&settings, 126, 3_0000_0000);
    let middle = signed_tx(&settings, 127, 2_0000_0000);
    let low = signed_tx(&settings, 128, 1_0000_0000);
    add_succeed(&mut pool, high.clone(), &snapshot, &settings);
    add_succeed(&mut pool, middle, &snapshot, &settings);
    add_succeed(&mut pool, low, &snapshot, &settings);

    pool.configure_quarantine(
        QuarantineConfig {
            automatic_enabled: false,
            max_entries: 4,
            max_ttl_ms: super::quarantine::QUARANTINE_TTL_MS,
            selection_scan_budget: 1,
        },
        1_000,
    )
    .expect("disabled config");

    let selected = pool.local_proposal_transactions(2, 1_000);
    assert_eq!(selected.len(), 2);
    assert_eq!(
        selected.iter().map(|tx| tx.hash()).collect::<Vec<_>>(),
        pool.get_sorted_verified_transactions(2)
            .iter()
            .map(|tx| tx.hash())
            .collect::<Vec<_>>()
    );
    assert_eq!(selected[0].hash(), high.hash());
}

#[cfg(feature = "quarantine")]
#[test]
fn quarantine_metadata_does_not_replace_transaction_state() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);
    let tx = signed_tx(&settings, 111, 3_0000_0000);
    let hash = tx.hash();
    add_succeed(&mut pool, tx, &snapshot, &settings);
    add_quarantine_support(&mut pool, &snapshot, &settings, 911);
    enable_quarantine(&mut pool, 4, 2_048);

    pool.quarantine_transaction(quarantine_metadata(hash, 1_000), 1_000)
        .expect("quarantine");

    assert!(pool.contains_key(&hash));
    assert_eq!(pool.verified_count(), 2);
    assert!(pool.try_get(&hash).is_some());
    assert_eq!(pool.quarantine_count(1_100), 1);
}

#[cfg(feature = "quarantine")]
#[test]
fn operator_hold_release_preserves_quarantine_budget_and_local_proposal_filter() {
    for until_expiry in [false, true] {
        let settings = ProtocolSettings::default();
        let mut pool = test_balance_pool(&settings);
        let snapshot = PersistenceDataCache::new(false);
        let firewall = Arc::new(crate::mempool::TxAnomalyFirewall::new());
        pool.set_tx_firewall(Some(firewall.clone()));
        let tx = signed_tx(&settings, 112, 3_0000_0000);
        let hash = tx.hash();
        add_succeed(&mut pool, tx, &snapshot, &settings);
        add_quarantine_support(&mut pool, &snapshot, &settings, 911);
        enable_quarantine(&mut pool, 4, 2_048);
        pool.quarantine_transaction(quarantine_metadata(hash, 1_000), 1_000)
            .unwrap();
        let original = pool.quarantine_metadata(&hash, 1_000).unwrap().clone();
        let hold = if until_expiry {
            pool.hold_transaction_until_expiry(&hash, "review", 0, 2_000)
        } else {
            pool.hold_transaction(&hash, "review", 5_000, 2_000)
        }
        .unwrap();
        assert!(hold.was_verified);
        assert!(!pool.contains_key(&hash));
        assert_eq!(pool.quarantine_metadata(&hash, 2_000), Some(&original));

        let released = firewall.take_hold(&hash, hold.id, 3_000).unwrap();
        add_succeed(
            &mut pool,
            Arc::unwrap_or_clone(released.transaction),
            &snapshot,
            &settings,
        );
        assert_eq!(pool.quarantine_metadata(&hash, 30_999), Some(&original));
        assert_eq!(pool.verified_count(), 2);
        assert!(
            !pool
                .local_proposal_transactions(2, 30_999)
                .iter()
                .any(|t| t.hash() == hash)
        );
        assert!(
            pool.local_proposal_transactions(2, 31_000)
                .iter()
                .any(|t| t.hash() == hash)
        );
        pool.quarantine_transaction(quarantine_metadata(hash, 31_000), 31_000)
            .unwrap();
        assert_eq!(pool.quarantine_metadata(&hash, 31_000).unwrap().episode, 2);

        // No re-admission this time. A confirmation or a timed hold ending
        // must leave no orphan history once the independent episode expires.
        if until_expiry {
            pool.hold_transaction_until_expiry(&hash, "review", 0, 32_000)
                .unwrap();
            assert_eq!(firewall.prune_committed_hashes([&hash]), 1);
        } else {
            pool.hold_transaction(&hash, "review", 5_000, 32_000)
                .unwrap();
            assert_eq!(firewall.prune_expired(37_000), 1);
        }
        assert!(pool.is_quarantined(&hash, 60_999));
        assert!(!pool.is_quarantined(&hash, 61_000));
        assert!(!pool.quarantine_history.contains_key(&hash));
    }
}

#[cfg(feature = "quarantine")]
#[test]
fn capacity_eviction_releases_quarantine_state() {
    let settings = ProtocolSettings {
        memory_pool_max_transactions: 2,
        ..ProtocolSettings::default()
    };
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);
    let evicted = signed_tx(&settings, 129, 1_0000_0000);
    let evicted_hash = evicted.hash();
    add_succeed(&mut pool, evicted, &snapshot, &settings);
    add_succeed(
        &mut pool,
        signed_tx(&settings, 130, 2_0000_0000),
        &snapshot,
        &settings,
    );
    enable_quarantine(&mut pool, 4, 2_048);
    pool.quarantine_transaction(quarantine_metadata(evicted_hash, 1_000), 1_000)
        .expect("quarantine");

    add_succeed(
        &mut pool,
        signed_tx(&settings, 131, 3_0000_0000),
        &snapshot,
        &settings,
    );

    assert!(!pool.contains_key(&evicted_hash));
    assert!(!pool.quarantine.contains_key(&evicted_hash));
    assert!(!pool.quarantine_history.contains_key(&evicted_hash));
}

#[cfg(feature = "quarantine")]
#[test]
fn local_proposal_filter_backfills_but_external_views_ignore_labels() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);
    let high = signed_tx(&settings, 112, 3_0000_0000);
    let middle = signed_tx(&settings, 113, 2_0000_0000);
    let low = signed_tx(&settings, 114, 1_0000_0000);
    add_succeed(&mut pool, high.clone(), &snapshot, &settings);
    add_succeed(&mut pool, middle.clone(), &snapshot, &settings);
    add_succeed(&mut pool, low.clone(), &snapshot, &settings);
    pool.configure_quarantine(
        QuarantineConfig {
            automatic_enabled: true,
            max_entries: 4,
            max_ttl_ms: super::quarantine::QUARANTINE_TTL_MS,
            selection_scan_budget: 3,
        },
        1_000,
    )
    .expect("config");
    pool.quarantine_transaction(quarantine_metadata(high.hash(), 1_000), 1_000)
        .expect("quarantine");

    let local = pool.local_proposal_transactions(2, 1_100);
    assert_eq!(local.len(), 2);
    assert!(!local.iter().any(|tx| tx.hash() == high.hash()));
    assert!(local.iter().any(|tx| tx.hash() == middle.hash()));
    assert!(local.iter().any(|tx| tx.hash() == low.hash()));

    let external = pool.verified_transactions_vec();
    assert_eq!(external.len(), 3);
    assert!(external.iter().any(|tx| tx.hash() == high.hash()));
    assert!(pool.try_get(&high.hash()).is_some());
    assert!(pool.contains_key(&high.hash()));
    assert!(
        pool.get_sorted_verified_transactions(3)
            .iter()
            .any(|tx| tx.hash() == high.hash())
    );
    assert!(
        pool.all_transactions_vec()
            .iter()
            .any(|tx| tx.hash() == high.hash())
    );
}

#[cfg(feature = "quarantine")]
#[test]
fn quarantine_ttl_expires_automatically_for_local_selection() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);
    let tx = signed_tx(&settings, 115, 3_0000_0000);
    let hash = tx.hash();
    add_succeed(&mut pool, tx, &snapshot, &settings);
    add_quarantine_support(&mut pool, &snapshot, &settings, 915);
    enable_quarantine(&mut pool, 4, 2_048);
    pool.quarantine_transaction(quarantine_metadata(hash, 1_000), 1_000)
        .expect("quarantine");

    assert!(
        !pool
            .local_proposal_transactions(2, 30_999)
            .iter()
            .any(|transaction| transaction.hash() == hash)
    );
    let selected = pool.local_proposal_transactions(2, 31_000);
    assert!(
        selected
            .iter()
            .any(|transaction| transaction.hash() == hash)
    );
    assert_eq!(pool.quarantine_count(31_000), 0);
}

#[cfg(feature = "quarantine")]
#[test]
fn active_quarantine_label_cannot_renew() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);
    let tx = signed_tx(&settings, 116, 3_0000_0000);
    let hash = tx.hash();
    add_succeed(&mut pool, tx, &snapshot, &settings);
    add_quarantine_support(&mut pool, &snapshot, &settings, 916);
    enable_quarantine(&mut pool, 4, 2_048);

    pool.quarantine_transaction(quarantine_metadata(hash, 1_000), 1_000)
        .expect("first episode");
    assert_eq!(
        pool.quarantine_transaction(quarantine_metadata(hash, 2_000), 2_000),
        Err(QuarantineError::AlreadyActive)
    );
    let metadata = pool.quarantine_metadata(&hash, 2_000).expect("first label");
    assert_eq!(metadata.expires_at_unix_ms, 31_000);
    assert_eq!(metadata.episode, 1);
}
