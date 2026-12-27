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
fn try_add_rejects_unhashable_transaction() {
    let settings = ProtocolSettings::default();
    let mut pool = MemoryPool::new(&settings);
    let snapshot = PersistenceDataCache::new(false);
    let mut tx = Transaction::new();
    tx.set_script(vec![OpCode::NOP.byte(); u16::MAX as usize + 1]);

    assert_add_result(&mut pool, tx, &snapshot, &settings, VerifyResult::Invalid);
}

#[test]
fn new_transaction_event_can_cancel() {
    let settings = ProtocolSettings::default();
    let mut pool = MemoryPool::new(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let called = Arc::new(AtomicBool::new(false));
    let called_ref = called.clone();
    pool.new_transaction = Some(Box::new(move |_sender, args| {
        called_ref.store(true, AtomicOrdering::SeqCst);
        args.cancel = true;
    }));

    let tx = Transaction::new();
    assert_add_result(
        &mut pool,
        tx,
        &snapshot,
        &settings,
        VerifyResult::PolicyFail,
    );

    assert!(called.load(AtomicOrdering::SeqCst));
}

#[test]
fn transaction_added_event_is_emitted() {
    let settings = ProtocolSettings {
        memory_pool_max_transactions: 10,
        ..Default::default()
    };
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let called = Arc::new(AtomicBool::new(false));
    let captured = Arc::new(StdMutex::new(None::<UInt256>));
    let called_ref = called.clone();
    let captured_ref = captured.clone();
    pool.transaction_added = Some(Box::new(move |_sender, tx| {
        called_ref.store(true, AtomicOrdering::SeqCst);
        *captured_ref.lock().unwrap() = Some(tx.hash());
    }));

    let tx = signed_tx(&settings, 1, 1_0000_0000);
    let tx_hash = tx.hash();
    add_succeed(&mut pool, tx, &snapshot, &settings);

    assert!(called.load(AtomicOrdering::SeqCst));
    assert_eq!(captured.lock().unwrap().unwrap(), tx_hash);
}

#[test]
fn capacity_exceeded_emits_removed_event() {
    let settings = ProtocolSettings {
        memory_pool_max_transactions: 1,
        ..Default::default()
    };
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let removed = Arc::new(StdMutex::new(
        Vec::<(TransactionRemovalReason, Vec<UInt256>)>::new(),
    ));
    let removed_ref = removed.clone();
    pool.transaction_removed = Some(Box::new(move |_sender, args| {
        let hashes = args
            .transactions
            .iter()
            .map(Transaction::hash)
            .collect::<Vec<_>>();
        removed_ref.lock().unwrap().push((args.reason, hashes));
    }));

    let low_fee = signed_tx(&settings, 2, 1_0000_0000);
    let high_fee = signed_tx(&settings, 3, 3_0000_0000);

    add_succeed(&mut pool, low_fee.clone(), &snapshot, &settings);
    add_succeed(&mut pool, high_fee.clone(), &snapshot, &settings);

    assert!(!pool.contains_key(&low_fee.hash()));
    assert!(pool.contains_key(&high_fee.hash()));

    let captured = removed.lock().unwrap();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].0, TransactionRemovalReason::CapacityExceeded);
    assert_eq!(captured[0].1, vec![low_fee.hash()]);
}

#[test]
fn try_get_returns_unverified_transactions() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let tx = signed_tx(&settings, 4, 1_0000_0000);
    add_succeed(&mut pool, tx.clone(), &snapshot, &settings);

    pool.invalidate_verified_transactions();
    assert_eq!(pool.verified_count(), 0);
    assert_eq!(pool.unverified_count(), 1);

    let fetched = pool.try_get(&tx.hash()).expect("tx");
    assert_eq!(fetched.hash(), tx.hash());
    assert!(pool.contains_key(&tx.hash()));
}

#[test]
fn conflict_with_different_sender_is_rejected() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let base = signed_tx(&settings, 5, 1_0000_0000);
    add_succeed(&mut pool, base.clone(), &snapshot, &settings);

    let conflict = build_signed_transaction(
        &settings,
        [6u8; 32],
        2_0000_0000,
        0,
        vec![conflict_attribute(&base)],
    );
    assert_add_result(
        &mut pool,
        conflict,
        &snapshot,
        &settings,
        VerifyResult::HasConflicts,
    );
    assert!(pool.contains_key(&base.hash()));
    assert_eq!(pool.verified_count(), 1);
}

#[test]
fn max_transactions_per_sender_limit_is_enforced() {
    let settings = ProtocolSettings {
        memory_pool_max_transactions: 10,
        ..Default::default()
    };
    let mut pool = test_balance_pool(&settings);
    pool.set_max_transactions_per_sender(Some(1));
    let snapshot = PersistenceDataCache::new(false);

    let tx1 = signed_tx(&settings, 101, 1_0000_0000);
    let tx2 = signed_tx(&settings, 101, 2_0000_0000);
    let sender = tx1.sender().expect("sender");

    add_succeed(&mut pool, tx1.clone(), &snapshot, &settings);
    assert_add_result(
        &mut pool,
        tx2,
        &snapshot,
        &settings,
        VerifyResult::PolicyFail,
    );
    assert_eq!(pool.sender_transaction_count(&sender), 1);
    assert_eq!(pool.max_transactions_per_sender(), Some(1));
}

#[test]
fn notary_assisted_transactions_account_against_payer_and_isolate_payers() {
    use neo_execution::{NativeContract as _, Notary, Role, RoleManagement, notary::Deposit};
    use neo_protocol::hardfork::Hardfork;
    use neo_protocol::payloads::NotaryAssisted;
    use neo_vm::StackValue;

    let mut settings = ProtocolSettings {
        memory_pool_max_transactions: 10,
        ..Default::default()
    };
    settings.hardforks.insert(Hardfork::HfEchidna, 0);
    let mut pool = test_balance_pool(&settings);
    pool.set_max_transactions_per_sender(Some(1));
    let snapshot = PersistenceDataCache::new(false);

    // Seed Policy prefix-25 hardfork heights for synthetic snapshots without genesis
    // when HfHuyao (LastConfigManagedHardfork) is already active in ProtocolSettings::default().
    let policy = neo_execution::PolicyContract::new();
    for (&hf, &height) in &settings.hardforks {
        let mut suffix = vec![25u8];
        suffix.extend_from_slice(hf.raw_name().as_bytes());
        let value = if height == 0 {
            Vec::new()
        } else {
            BigInt::from(height).to_signed_bytes_le()
        };
        snapshot.update(
            StorageKey::new(policy.id(), suffix),
            StorageItem::from_bytes(value),
        );
    }

    let notary = Notary::new();
    let notary_hash = notary.hash();
    let notary_state = notary
        .contract_state(&settings, 0)
        .expect("notary contract state");
    let notary_key = StorageKey::create_with_uint160(-1, 8, &notary_hash);
    let notary_bytes = BinarySerializer::serialize_stack_value(
        &notary_state.to_stack_value(),
        &ExecutionEngineLimits::default(),
    )
    .expect("serialize notary contract state");
    snapshot.update(notary_key, StorageItem::from_bytes(notary_bytes));

    let notary_node_key = KeyPair::from_private_key(&[13u8; 32]).expect("notary key");
    let role_management = RoleManagement::new();
    let designated = StackValue::Array(vec![StackValue::ByteString(notary_node_key.public_key())]);
    let designated_bytes =
        BinarySerializer::serialize_stack_value(&designated, &ExecutionEngineLimits::default())
            .expect("serialize notary nodes");
    let mut role_suffix = vec![Role::P2PNotary as u8];
    role_suffix.extend_from_slice(&1u32.to_be_bytes());
    snapshot.update(
        StorageKey::new(role_management.id(), role_suffix),
        StorageItem::from_bytes(designated_bytes),
    );

    let payer_a_key = KeyPair::from_private_key(&[11u8; 32]).expect("key a");
    let payer_b_key = KeyPair::from_private_key(&[12u8; 32]).expect("key b");
    let payer_a = payer_a_key.get_script_hash();
    let payer_b = payer_b_key.get_script_hash();
    Notary::new().set_deposit(
        &snapshot,
        &payer_a,
        &Deposit::new(BigInt::from(10_0000_0000i64), 100),
    );
    Notary::new().set_deposit(
        &snapshot,
        &payer_b,
        &Deposit::new(BigInt::from(10_0000_0000i64), 100),
    );

    let build_notary_tx = |payer_key: &KeyPair, nonce: u32| {
        let mut tx = Transaction::new();
        tx.set_nonce(nonce);
        tx.set_network_fee(50_000_000);
        tx.set_system_fee(0);
        tx.set_valid_until_block(1);
        tx.set_script(vec![OpCode::PUSH1.byte()]);
        tx.set_signers(vec![
            Signer::new(notary_hash, WitnessScope::NONE),
            Signer::new(payer_key.get_script_hash(), WitnessScope::GLOBAL),
        ]);
        tx.set_attributes(vec![TransactionAttribute::NotaryAssisted(
            NotaryAssisted::new(1),
        )]);
        let sign_data = get_sign_data_vec(&tx, settings.network).expect("sign data");
        let notary_sig = notary_node_key.sign(&sign_data).expect("notary sign");
        let mut notary_invoc = Vec::with_capacity(notary_sig.len() + 2);
        notary_invoc.push(OpCode::PUSHDATA1.byte());
        notary_invoc.push(notary_sig.len() as u8);
        notary_invoc.extend_from_slice(&notary_sig);
        let sig = payer_key.sign(&sign_data).expect("sign");
        let mut invoc = Vec::with_capacity(sig.len() + 2);
        invoc.push(OpCode::PUSHDATA1.byte());
        invoc.push(sig.len() as u8);
        invoc.extend_from_slice(&sig);
        tx.set_witnesses(vec![
            Witness::new_with_scripts(notary_invoc, Vec::new()),
            Witness::new_with_scripts(invoc, payer_key.get_verification_script()),
        ]);
        tx
    };

    let tx_a1 = build_notary_tx(&payer_a_key, 1);
    let tx_a2 = build_notary_tx(&payer_a_key, 2);
    let tx_b1 = build_notary_tx(&payer_b_key, 3);

    // The native Notary witness runs under a local VM deadline. A timeout
    // must leave both payer buckets unchanged before the same input retries.
    let admit = |pool: &mut MemoryPool, tx: Transaction| {
        let counts = |pool: &MemoryPool| {
            (
                pool.count(),
                pool.sender_transaction_count(&payer_a),
                pool.sender_transaction_count(&payer_b),
                pool.sender_transaction_count(&notary_hash),
            )
        };
        let before = counts(pool);
        for _ in 0..3 {
            let verdict = pool.try_add_preverified(tx.clone(), &snapshot, &settings);
            if verdict != VerifyResult::LocalFailure {
                return verdict;
            }
            assert!(!pool.contains_key(&tx.hash()));
            assert_eq!(counts(pool), before);
        }
        panic!("Notary witness exceeded the local deadline three times");
    };
    assert_eq!(admit(&mut pool, tx_a1), VerifyResult::Succeed);
    assert_eq!(pool.sender_transaction_count(&notary_hash), 0);
    assert_eq!(pool.sender_transaction_count(&payer_a), 1);

    // Same Notary payer must hit the per-sender cap instead of bypassing it via signer[0].
    assert_eq!(admit(&mut pool, tx_a2), VerifyResult::PolicyFail);

    // A distinct payer must remain isolated rather than sharing Notary's signer[0] bucket.
    assert_eq!(admit(&mut pool, tx_b1), VerifyResult::Succeed);
    assert_eq!(pool.sender_transaction_count(&payer_b), 1);
}

#[test]
fn max_transactions_per_sender_allows_conflict_replacement() {
    let settings = ProtocolSettings {
        memory_pool_max_transactions: 10,
        ..Default::default()
    };
    let mut pool = test_balance_pool(&settings);
    pool.set_max_transactions_per_sender(Some(1));
    let snapshot = PersistenceDataCache::new(false);

    let tx1 = signed_tx(&settings, 102, 1_0000_0000);
    let tx2 = build_signed_transaction(
        &settings,
        [102u8; 32],
        2_0000_0000,
        0,
        vec![conflict_attribute(&tx1)],
    );
    let sender = tx1.sender().expect("sender");

    add_succeed(&mut pool, tx1.clone(), &snapshot, &settings);
    add_succeed(&mut pool, tx2.clone(), &snapshot, &settings);

    assert!(!pool.contains_key(&tx1.hash()));
    assert!(pool.contains_key(&tx2.hash()));
    assert_eq!(pool.sender_transaction_count(&sender), 1);
}

/// The per-sender cap is on unless an embedder opts out: one account must not
/// be able to fill the pool and evict everyone else's transactions.
#[test]
fn default_per_sender_cap_keeps_one_account_from_filling_the_pool() {
    let settings = ProtocolSettings {
        memory_pool_max_transactions: 50,
        ..Default::default()
    };
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);
    let cap = crate::mempool::memory_pool::DEFAULT_MAX_TRANSACTIONS_PER_SENDER;
    assert_eq!(pool.max_transactions_per_sender(), None);
    pool.set_max_transactions_per_sender(Some(cap));
    assert_eq!(pool.max_transactions_per_sender(), Some(cap));
    assert!(cap < settings.memory_pool_max_transactions as usize);

    let (feeder, other) = (7u8, 8u8);
    // Distinct, small fees keep every transaction unique and within the
    // test balance while the verification context sums them per sender.
    let fee_unit = 1_0000_0000i64 / 100;
    for fee in 1..=cap as i64 {
        add_succeed(
            &mut pool,
            signed_tx(&settings, feeder, fee * fee_unit),
            &snapshot,
            &settings,
        );
    }
    let feeder_sender = signed_tx(&settings, feeder, fee_unit)
        .sender()
        .expect("sender");
    assert_eq!(pool.sender_transaction_count(&feeder_sender), cap);

    // One past the cap is a policy failure, not a pool-full condition.
    assert_add_result(
        &mut pool,
        signed_tx(&settings, feeder, 1_000 * fee_unit),
        &snapshot,
        &settings,
        VerifyResult::PolicyFail,
    );
    assert_eq!(pool.count(), cap);

    // Other accounts are unaffected by the feeder's quota.
    add_succeed(
        &mut pool,
        signed_tx(&settings, other, fee_unit),
        &snapshot,
        &settings,
    );
    assert_eq!(pool.count(), cap + 1);

    // The early-exit predicate agrees with the exact count at every boundary.
    for threshold in 0..=cap + 2 {
        assert_eq!(
            pool.sender_transaction_count_reaches(&feeder_sender, threshold),
            pool.sender_transaction_count(&feeder_sender) >= threshold,
            "threshold {threshold}"
        );
    }

    // An operator can still lift the cap explicitly.
    pool.set_max_transactions_per_sender(None);
    add_succeed(
        &mut pool,
        signed_tx(&settings, feeder, 2_000 * fee_unit),
        &snapshot,
        &settings,
    );
    assert_eq!(pool.sender_transaction_count(&feeder_sender), cap + 1);
}

#[test]
fn conflict_replacement_emits_conflict_reason() {
    let settings = ProtocolSettings {
        memory_pool_max_transactions: 10,
        ..Default::default()
    };
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);
    let removed = Arc::new(StdMutex::new(Vec::new()));
    let removed_ref = Arc::clone(&removed);
    pool.transaction_removed = Some(Box::new(move |_sender, args| {
        removed_ref.lock().unwrap().push((
            args.reason,
            args.transactions
                .iter()
                .map(Transaction::hash)
                .collect::<Vec<_>>(),
        ));
    }));

    let original = signed_tx(&settings, 103, 1_0000_0000);
    let replacement = build_signed_transaction(
        &settings,
        [103u8; 32],
        2_0000_0000,
        0,
        vec![conflict_attribute(&original)],
    );
    add_succeed(&mut pool, original.clone(), &snapshot, &settings);
    add_succeed(&mut pool, replacement, &snapshot, &settings);

    let removed = removed.lock().unwrap();
    assert_eq!(removed.len(), 1);
    // Conflict replacement evicts the displaced transaction because it
    // conflicts, not because the pool is over capacity (audit D-04,
    // 2026-09-08: `CapacityExceeded` here was an incidental drift from the
    // v0.15.0 baseline; the genuine capacity path asserts its own reason).
    assert_eq!(removed[0].0, TransactionRemovalReason::Conflict);
    assert_eq!(removed[0].1, vec![original.hash()]);
}

#[test]
fn higher_fee_conflict_replaces_multiple_transactions() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let tx1 = signed_tx(&settings, 7, 1_0000_0000);
    let tx2 = signed_tx(&settings, 7, 1_0000_0000);
    add_succeed(&mut pool, tx1.clone(), &snapshot, &settings);
    add_succeed(&mut pool, tx2.clone(), &snapshot, &settings);

    let replacement = build_signed_transaction(
        &settings,
        [7u8; 32],
        2_0000_0000 + 1,
        0,
        vec![conflict_attribute(&tx1), conflict_attribute(&tx2)],
    );
    add_succeed(&mut pool, replacement.clone(), &snapshot, &settings);

    assert!(pool.contains_key(&replacement.hash()));
    assert!(!pool.contains_key(&tx1.hash()));
    assert!(!pool.contains_key(&tx2.hash()));
    assert_eq!(pool.verified_count(), 1);
}

#[test]
fn update_pool_for_block_persisted_keeps_conflict_without_shared_signer() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let pool_tx = signed_tx(&settings, 8, 1_0000_0000);
    add_succeed(&mut pool, pool_tx.clone(), &snapshot, &settings);

    let block_tx = build_signed_transaction(
        &settings,
        [9u8; 32],
        2_0000_0000,
        0,
        vec![conflict_attribute(&pool_tx)],
    );

    let mut block = Block::new();
    block.header.set_index(1);
    block.transactions = vec![block_tx];

    pool.update_pool_for_block_persisted(&block, &snapshot, &settings, true);

    assert!(pool.contains_key(&pool_tx.hash()));
    assert_eq!(pool.verified_count(), 0);
    assert_eq!(pool.unverified_count(), 1);
}

#[test]
fn capacity_enforces_high_fee_eviction() {
    let settings = ProtocolSettings {
        memory_pool_max_transactions: 2,
        ..Default::default()
    };
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let tx_low = signed_tx(&settings, 20, 1_0000_0000);
    let tx_mid = signed_tx(&settings, 21, 2_0000_0000);
    let tx_high = signed_tx(&settings, 22, 3_0000_0000);

    add_succeed(&mut pool, tx_low.clone(), &snapshot, &settings);
    add_succeed(&mut pool, tx_mid.clone(), &snapshot, &settings);
    add_succeed(&mut pool, tx_high.clone(), &snapshot, &settings);

    assert_eq!(pool.count(), 2);
    assert!(!pool.contains_key(&tx_low.hash()));
    assert!(pool.contains_key(&tx_mid.hash()));
    assert!(pool.contains_key(&tx_high.hash()));
}

#[test]
fn sorted_verified_transactions_respects_limit_and_order() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let tx_low = signed_tx(&settings, 10, 1_0000_0000);
    let tx_mid = signed_tx(&settings, 11, 2_0000_0000);
    let tx_high = signed_tx(&settings, 12, 3_0000_0000);

    add_succeed(&mut pool, tx_low, &snapshot, &settings);
    add_succeed(&mut pool, tx_mid.clone(), &snapshot, &settings);
    add_succeed(&mut pool, tx_high.clone(), &snapshot, &settings);

    let top_two = pool.get_sorted_verified_transactions(2);
    assert_eq!(top_two.len(), 2);
    assert_eq!(top_two[0].hash(), tx_high.hash());
    assert_eq!(top_two[1].hash(), tx_mid.hash());
}

#[test]
fn sorted_verified_transactions_subset_is_consistent() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let tx_low = signed_tx(&settings, 40, 1_0000_0000);
    let tx_mid = signed_tx(&settings, 41, 2_0000_0000);
    let tx_high = signed_tx(&settings, 42, 3_0000_0000);
    let tx_top = signed_tx(&settings, 43, 4_0000_0000);

    add_succeed(&mut pool, tx_low.clone(), &snapshot, &settings);
    add_succeed(&mut pool, tx_mid.clone(), &snapshot, &settings);
    add_succeed(&mut pool, tx_high.clone(), &snapshot, &settings);
    add_succeed(&mut pool, tx_top.clone(), &snapshot, &settings);

    let top_two = pool.get_sorted_verified_transactions(2);
    let top_four = pool.get_sorted_verified_transactions(4);
    assert_eq!(top_two.len(), 2);
    assert_eq!(top_four.len(), 4);
    assert_eq!(top_two[0].hash(), top_four[0].hash());
    assert_eq!(top_two[1].hash(), top_four[1].hash());
    assert_eq!(top_four[0].hash(), tx_top.hash());
    assert_eq!(top_four[1].hash(), tx_high.hash());
    assert_eq!(top_four[2].hash(), tx_mid.hash());
    assert_eq!(top_four[3].hash(), tx_low.hash());
}

#[test]
fn can_transaction_fit_in_pool_checks_lowest_fee() {
    let settings = ProtocolSettings {
        memory_pool_max_transactions: 3,
        ..Default::default()
    };
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let low = signed_tx(&settings, 30, 1_0000_0000);
    let mid = signed_tx(&settings, 31, 2_0000_0000);
    let high = signed_tx(&settings, 32, 3_0000_0000);

    add_succeed(&mut pool, low, &snapshot, &settings);
    add_succeed(&mut pool, mid, &snapshot, &settings);
    add_succeed(&mut pool, high, &snapshot, &settings);

    let lower = signed_tx(&settings, 33, 1_0000_0000 - 1);
    assert!(!pool.can_transaction_fit_in_pool(&lower));

    let higher = signed_tx(&settings, 34, 1_0000_0000 + 1);
    assert!(pool.can_transaction_fit_in_pool(&higher));
}

#[test]
fn reverify_promotes_highest_fee_first() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let tx_low = signed_tx(&settings, 13, 1_0000_0000);
    let tx_mid = signed_tx(&settings, 14, 2_0000_0000);
    let tx_high = signed_tx(&settings, 15, 3_0000_0000);

    add_succeed(&mut pool, tx_low.clone(), &snapshot, &settings);
    add_succeed(&mut pool, tx_mid.clone(), &snapshot, &settings);
    add_succeed(&mut pool, tx_high.clone(), &snapshot, &settings);

    pool.invalidate_verified_transactions();
    assert_eq!(pool.verified_count(), 0);
    assert_eq!(pool.unverified_count(), 3);
    pool.verification_context =
        TransactionVerificationContext::with_balance_provider(|_, _| BigInt::from(50_0000_0000i64));

    let still_pending = pool.reverify_top_unverified_transactions(1, &snapshot, &settings, false);
    assert!(still_pending);
    assert_eq!(pool.verified_count(), 1);

    let verified = pool.get_sorted_verified_transactions(1);
    assert_eq!(verified.len(), 1);
    assert_eq!(verified[0].hash(), tx_high.hash());
}

#[test]
fn reverify_batches_progress_without_exhausting_pool() {
    let settings = ProtocolSettings {
        memory_pool_max_transactions: 1000,
        ..Default::default()
    };
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    for i in 0..100u8 {
        let fee = 1_0000_0000 + (i as i64) * 10_000;
        let key = 40u8.wrapping_add(i);
        let tx = signed_tx(&settings, key, fee);
        add_succeed(&mut pool, tx, &snapshot, &settings);
    }

    pool.invalidate_verified_transactions();
    pool._max_milliseconds_to_reverify_tx_per_idle = 0.0;
    pool.verification_context =
        TransactionVerificationContext::with_balance_provider(|_, _| BigInt::from(50_0000_0000i64));

    assert_eq!(pool.verified_count(), 0);
    assert_eq!(pool.unverified_count(), 100);

    let still_pending = pool.reverify_top_unverified_transactions(20, &snapshot, &settings, false);
    assert!(still_pending);
    assert_eq!(pool.verified_count(), 20);
    assert_eq!(pool.unverified_count(), 80);

    let still_pending = pool.reverify_top_unverified_transactions(30, &snapshot, &settings, false);
    assert!(still_pending);
    assert_eq!(pool.verified_count(), 50);
    assert_eq!(pool.unverified_count(), 50);

    let verified = pool.get_sorted_verified_transactions(50);
    for pair in verified.windows(2) {
        assert!(pair[0].fee_per_byte() >= pair[1].fee_per_byte());
    }
}

#[test]
fn update_pool_with_header_backlog_moves_to_unverified() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let tx1 = signed_tx(&settings, 30, 1_0000_0000);
    let tx2 = signed_tx(&settings, 31, 1_1000_0000);
    let tx3 = signed_tx(&settings, 32, 1_2000_0000);

    add_succeed(&mut pool, tx1.clone(), &snapshot, &settings);
    add_succeed(&mut pool, tx2.clone(), &snapshot, &settings);
    add_succeed(&mut pool, tx3.clone(), &snapshot, &settings);

    let mut block = Block::new();
    block.header.set_index(1);
    block.transactions = vec![tx1.clone()];

    pool.update_pool_for_block_persisted(&block, &snapshot, &settings, true);

    assert_eq!(pool.verified_count(), 0);
    assert_eq!(pool.unverified_count(), 2);
    assert!(!pool.contains_key(&tx1.hash()));
    assert!(pool.contains_key(&tx2.hash()));
    assert!(pool.contains_key(&tx3.hash()));
}

#[test]
fn invalidate_all_clears_pool() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let tx1 = signed_tx(&settings, 40, 1_0000_0000);
    let tx2 = signed_tx(&settings, 41, 1_1000_0000);

    add_succeed(&mut pool, tx1.clone(), &snapshot, &settings);
    add_succeed(&mut pool, tx2.clone(), &snapshot, &settings);
    #[cfg(feature = "quarantine")]
    {
        enable_quarantine(&mut pool, 4, 2_048);
        pool.quarantine_transaction(quarantine_metadata(tx1.hash(), 1_000), 1_000)
            .expect("quarantine");
    }

    pool.invalidate_all_transactions();
    assert_eq!(pool.verified_count(), 0);
    assert_eq!(pool.unverified_count(), 2);
    assert!(pool.contains_key(&tx1.hash()));
    assert!(pool.contains_key(&tx2.hash()));
    #[cfg(feature = "quarantine")]
    {
        assert!(pool.quarantine.is_empty());
        assert!(pool.quarantine_history.is_empty());
        assert!(pool.quarantine_expiry_reviews.is_empty());
        assert!(pool.proposal_scan_cursor.is_none());
    }
}

#[test]
fn contains_key_tracks_verified_and_unverified() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let tx = signed_tx(&settings, 50, 1_0000_0000);
    add_succeed(&mut pool, tx.clone(), &snapshot, &settings);
    assert!(pool.contains_key(&tx.hash()));

    pool.invalidate_verified_transactions();
    assert_eq!(pool.verified_count(), 0);
    assert_eq!(pool.unverified_count(), 1);
    assert!(pool.contains_key(&tx.hash()));
}

#[test]
fn iterator_returns_verified_and_unverified_transactions() {
    let settings = ProtocolSettings::default();
    let mut pool = test_balance_pool(&settings);
    let snapshot = PersistenceDataCache::new(false);

    let tx1 = signed_tx(&settings, 10, 1_0000_0000);
    let tx2 = signed_tx(&settings, 11, 2_0000_0000);
    let tx3 = signed_tx(&settings, 12, 3_0000_0000);

    add_succeed(&mut pool, tx1.clone(), &snapshot, &settings);
    add_succeed(&mut pool, tx2.clone(), &snapshot, &settings);

    pool.invalidate_verified_transactions();
    pool.verification_context =
        TransactionVerificationContext::with_balance_provider(|_, _| BigInt::from(50_0000_0000i64));

    add_succeed(&mut pool, tx3.clone(), &snapshot, &settings);

    let all = pool.all_transactions_vec();
    assert_eq!(all.len(), 3);
    let hashes: HashSet<UInt256> = all.iter().map(|tx| tx.hash()).collect();
    assert!(hashes.contains(&tx1.hash()));
    assert!(hashes.contains(&tx2.hash()));
    assert!(hashes.contains(&tx3.hash()));

    let iter_hashes: HashSet<UInt256> = (&pool).into_iter().map(|tx| tx.hash()).collect();
    assert_eq!(iter_hashes.len(), 3);
    assert!(iter_hashes.contains(&tx1.hash()));
    assert!(iter_hashes.contains(&tx2.hash()));
    assert!(iter_hashes.contains(&tx3.hash()));
}
