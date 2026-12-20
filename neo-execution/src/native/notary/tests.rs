use super::*;
use neo_cryptography::signature::{ECC, ECDsa};
use neo_cryptography::{ECCurve, ECPoint};
use neo_primitives::trigger_type::TriggerType;
use neo_primitives::{UInt256, Verifiable};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::{Conflicts, NotaryAssisted, Signer, TransactionAttribute, Witness};
use neo_vm::StackValue;

#[test]
fn notary_creation() {
    let notary = Notary::new();
    assert_eq!(notary.id(), Notary::ID);
    assert_eq!(notary.name(), "Notary");
}

/// Writes a P2PNotary designation valid from index 1 into the snapshot.
fn designate_notary(snapshot: &PersistenceDataCache, point: &ECPoint) {
    let role_management = RoleManagement::new();
    let value = StackValue::Array(vec![StackValue::ByteString(point.as_bytes().to_vec())]);
    let serialized =
        BinarySerializer::serialize_stack_value(&value, &ExecutionEngineLimits::default())
            .expect("serialize public keys");
    let mut suffix = vec![Role::P2PNotary as u8];
    suffix.extend_from_slice(&1u32.to_be_bytes());
    snapshot.add(
        StorageKey::new(role_management.id(), suffix),
        StorageItem::from_bytes(serialized),
    );
}

/// Builds a NotaryRequest fallback transaction: payer first (the sender),
/// notary contract second with `NONE` scope.
fn notary_request_tx(notary_hash: UInt160, with_conflicts: bool) -> Transaction {
    let mut attributes = vec![TransactionAttribute::NotaryAssisted(NotaryAssisted::new(1))];
    if with_conflicts {
        attributes.push(TransactionAttribute::Conflicts(Conflicts::new(
            UInt256::zero(),
        )));
    }

    let mut tx = Transaction::new();
    tx.set_attributes(attributes);
    tx.set_signers(vec![
        Signer::new(UInt160::zero(), WitnessScope::GLOBAL),
        Signer::new(notary_hash, WitnessScope::NONE),
    ]);
    tx.set_witnesses(vec![Witness::empty(), Witness::empty()]);
    tx.set_script(vec![0x61]); // RET
    tx
}

fn notary_verify_engine(tx: Transaction, snapshot: Arc<PersistenceDataCache>) -> ApplicationEngine {
    let container: Arc<dyn Verifiable> = Arc::new(tx);
    ApplicationEngine::new(
        TriggerType::Application,
        Some(container),
        snapshot,
        None,
        ProtocolSettings::default(),
        400_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine")
}

#[test]
fn verify_accepts_valid_notary_signature_without_conflicts() {
    let notary = Notary::new();
    let private_key: [u8; 32] = [0x2a; 32];
    let point = ECC::generate_public_key(&private_key, ECCurve::Secp256r1).expect("public key");

    let tx = notary_request_tx(notary.hash(), false);
    let sign_data = neo_protocol::get_sign_data_vec(&tx, ProtocolSettings::default().network)
        .expect("sign data");
    let signature = ECDsa::sign(&sign_data, &private_key, ECCurve::Secp256r1).expect("signature");
    assert!(Crypto::verify_signature_bytes(
        &sign_data,
        &signature,
        point.as_bytes()
    ));

    let snapshot = Arc::new(PersistenceDataCache::new(false));
    designate_notary(&snapshot, &point);
    let mut engine = notary_verify_engine(tx, snapshot);

    let result = notary
        .verify(&mut engine, &[signature.to_vec()])
        .expect("verify");
    assert_eq!(result, vec![1]);
}

#[test]
fn verify_rejects_conflicts_attribute_on_payer_signed_transactions() {
    // C# v3.11.2: Main transaction of NotaryRequest is not allowed to have
    // Conflicts attribute — even with a valid designated-notary signature.
    let notary = Notary::new();
    let private_key: [u8; 32] = [0x2a; 32];
    let point = ECC::generate_public_key(&private_key, ECCurve::Secp256r1).expect("public key");

    let tx = notary_request_tx(notary.hash(), true);
    let sign_data = neo_protocol::get_sign_data_vec(&tx, ProtocolSettings::default().network)
        .expect("sign data");
    let signature = ECDsa::sign(&sign_data, &private_key, ECCurve::Secp256r1).expect("signature");

    let snapshot = Arc::new(PersistenceDataCache::new(false));
    designate_notary(&snapshot, &point);
    let mut engine = notary_verify_engine(tx, snapshot);

    let result = notary
        .verify(&mut engine, &[signature.to_vec()])
        .expect("verify");
    assert_eq!(result, vec![0]);
}

#[test]
fn withdraw_treats_null_arg_and_null_mask_as_self_withdrawal() {
    let notary = Notary::new();
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let account = UInt160::from([0x31; 20]);
    notary.set_deposit(&snapshot, &account, &Deposit::new(BigInt::from(100), 1));
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        snapshot,
        None,
        ProtocolSettings::default(),
        400_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine");

    let mut vm = neo_vm::ExecutionEngine::new(None);
    let account_item = StackItem::from_byte_string(account.as_byte_slice().as_slice());
    // Without witness for `account`, withdraw(from, Null) returns false after cleanly parsing `to = from`.
    let result = notary
        .try_invoke_stack_items_with_vm(
            &mut engine,
            &mut vm,
            "withdraw",
            &[account_item, StackItem::Null],
            true,
        )
        .expect("withdraw must dispatch via StackItem")
        .expect("withdraw(from, null) must succeed");
    assert_eq!(result, StackItem::Boolean(false));
}

#[test]
fn withdraw_bills_gas_transfer_via_native_contract_call() {
    let notary = Notary::new();
    let gas = GasToken::new();
    let account = UInt160::from([0x32; 20]);
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    notary.set_deposit(&snapshot, &account, &Deposit::new(BigInt::from(500), 0));

    // Seed Notary's GAS balance so internal transfer succeeds.
    let mut seed_engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        Arc::clone(&snapshot),
        None,
        ProtocolSettings::default(),
        400_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("seed engine");
    gas.mint(&mut seed_engine, &notary.hash(), &BigInt::from(500), false)
        .expect("mint gas to notary");

    let mut tx = Transaction::new();
    tx.set_signers(vec![neo_protocol::payloads::Signer::new(
        account,
        WitnessScope::GLOBAL,
    )]);
    let tx_arc: Arc<dyn neo_primitives::Verifiable> = Arc::new(tx);
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(tx_arc),
        snapshot.clone(),
        None,
        ProtocolSettings::default(),
        400_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine");
    engine
        .load_script(
            vec![neo_vm::OpCode::RET.byte()],
            neo_primitives::CallFlags::ALL,
            None,
        )
        .expect("script");

    let before = engine.fee_consumed();
    let result = notary
        .withdraw(&mut engine, &[account.to_bytes(), account.to_bytes()])
        .expect("withdraw");
    assert_eq!(result, vec![1]);
    let fee_delta = engine.fee_consumed() - before;
    // C# Notary.Withdraw awaits CallFromNativeContractAsync<bool>(Hash, GAS.Hash, "transfer", ...),
    // which bills GAS.transfer cpu_fee (1<<17) + storage_fee (50 * 100_000) + NEF execution.
    assert!(
        fee_delta >= 5_000_000,
        "Notary::withdraw must bill CallFromNativeContractAsync GAS.transfer fees: {fee_delta}"
    );
    assert_eq!(
        gas.balance_of_snapshot(engine.snapshot_cache().as_ref(), &account),
        BigInt::from(500)
    );
}

#[test]
fn on_nep17_payment_accepts_struct_rejects_double_serialized_and_checks_till_before_override() {
    let notary = Notary::new();
    let gas = GasToken::new();
    let sender = UInt160::from([0x41; 20]);
    let recipient = UInt160::from([0x42; 20]);
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let min_deposit = BigInt::from(20_000_000); // 2 * default NotaryAssisted fee (10_000_000)

    let mut tx = Transaction::new();
    tx.set_signers(vec![Signer::new(sender, WitnessScope::GLOBAL)]);
    let tx_arc: Arc<dyn neo_primitives::Verifiable> = Arc::new(tx);
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(tx_arc),
        Arc::clone(&snapshot),
        None,
        ProtocolSettings::default(),
        400_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine");

    let mut gas_contract = crate::ContractState::default();
    gas_contract.hash = gas.hash();
    let gas_arc = Arc::new(gas_contract);
    engine
        .load_script_with_state(vec![neo_vm::OpCode::RET.byte()], -1, 0, move |state| {
            state.call_flags = neo_primitives::CallFlags::ALL;
            state.script_hash = Some(gas_arc.hash);
            state.native_calling_script_hash = Some(gas_arc.hash);
        })
        .expect("gas caller context");
    engine.refresh_context_tracking().expect("refresh context");

    // 1. Double-serialized ByteString([owner, till]) must be rejected.
    let inner_payload = BinarySerializer::serialize(
        &StackItem::from_array(vec![
            StackItem::from_byte_string(recipient.to_bytes()),
            StackItem::from_int(100),
        ]),
        &ExecutionEngineLimits::default(),
    )
    .expect("serialize inner");
    let double_serialized = BinarySerializer::serialize(
        &StackItem::from_byte_string(inner_payload),
        &ExecutionEngineLimits::default(),
    )
    .expect("serialize outer");
    assert!(
        notary
            .on_nep17_payment(
                &mut engine,
                &[
                    sender.to_bytes(),
                    min_deposit.to_signed_bytes_le(),
                    double_serialized,
                ],
            )
            .is_err(),
        "double-serialized ByteString metadata must be rejected"
    );

    // 2. Third-party (`sender != recipient`) passing `till = 0` must fail because C# validates
    // `till < currentHeight + 2` before `!allowedChangeTill` overrides `till`.
    let zero_till_metadata = StackItem::from_struct(vec![
        StackItem::from_byte_string(recipient.to_bytes()),
        StackItem::from_int(0),
    ]);
    engine.set_native_any_args(vec![None, None, Some(zero_till_metadata)]);
    assert!(
        notary
            .on_nep17_payment(
                &mut engine,
                &[
                    sender.to_bytes(),
                    min_deposit.to_signed_bytes_le(),
                    Vec::new()
                ],
            )
            .is_err(),
        "third-party initial deposit with till=0 must fail currentHeight + 2 validation"
    );

    // 3. Third-party (`sender != recipient`) passing valid `till = 10` overrides initial
    // deposit `till` to `DEFAULT_DEPOSIT_DELTA_TILL` and preserves it on top-up.
    let struct_metadata = StackItem::from_struct(vec![
        StackItem::from_byte_string(recipient.to_bytes()),
        StackItem::from_int(10),
    ]);
    engine.set_native_any_args(vec![None, None, Some(struct_metadata.clone())]);
    let result = notary
        .on_nep17_payment(
            &mut engine,
            &[
                sender.to_bytes(),
                min_deposit.to_signed_bytes_le(),
                Vec::new(),
            ],
        )
        .expect("third-party initial deposit with valid till must override till");
    assert_eq!(result, vec![1]);
    let stored = deserialize_deposit(
        &engine
            .snapshot_cache()
            .try_get(&Notary::deposit_key(&recipient))
            .expect("stored deposit")
            .value_bytes(),
    )
    .expect("deserialize deposit");
    assert_eq!(stored.till, DEFAULT_DEPOSIT_DELTA_TILL);
    assert_eq!(stored.amount, min_deposit);

    // 4. Third-party top-up with valid `till = 10` (< DEFAULT_DEPOSIT_DELTA_TILL)
    // must fail C# `till < deposit.Till` check even when `!allowedChangeTill`.
    let extra = BigInt::from(5_000_000);
    engine.set_native_any_args(vec![None, None, Some(struct_metadata)]);
    assert!(
        notary
            .on_nep17_payment(
                &mut engine,
                &[sender.to_bytes(), extra.to_signed_bytes_le(), Vec::new()],
            )
            .is_err(),
        "top-up with till < deposit.till must fail"
    );

    let valid_topup_meta = StackItem::from_struct(vec![
        StackItem::from_byte_string(recipient.to_bytes()),
        StackItem::from_int(i64::from(DEFAULT_DEPOSIT_DELTA_TILL) + 50),
    ]);
    engine.set_native_any_args(vec![None, None, Some(valid_topup_meta)]);
    let topup = notary
        .on_nep17_payment(
            &mut engine,
            &[sender.to_bytes(), extra.to_signed_bytes_le(), Vec::new()],
        )
        .expect("third-party top-up with valid till must preserve existing till");
    assert_eq!(topup, vec![1]);
    engine.take_native_any_args();

    let updated = deserialize_deposit(
        &engine
            .snapshot_cache()
            .try_get(&Notary::deposit_key(&recipient))
            .expect("updated deposit")
            .value_bytes(),
    )
    .expect("deserialize deposit");
    assert_eq!(updated.till, DEFAULT_DEPOSIT_DELTA_TILL);
    assert_eq!(updated.amount, min_deposit.clone() + extra);

    // 5. lockDepositUntil accepts keeping equal till (`till == deposit.till`) -> true,
    // and pre-Huyao parse_deposit_metadata accepts >20-byte owner taking first 20 bytes.
    notary.set_deposit(
        &engine.snapshot_cache(),
        &sender,
        &Deposit::new(min_deposit.clone(), 50),
    );
    let lock_res = notary
        .lock_deposit_until(
            &mut engine,
            &[sender.to_bytes(), 50u32.to_le_bytes().to_vec()],
        )
        .expect("lockDepositUntil equal till");
    assert_eq!(lock_res, vec![1]);

    let mut long_addr = sender.to_bytes();
    long_addr.extend_from_slice(&[0xDE, 0xAD]);
    let long_meta = StackItem::from_struct(vec![
        StackItem::from_byte_string(long_addr),
        StackItem::from_int(10),
    ]);
    assert!(Notary::parse_deposit_metadata(Some(&long_meta), None, &sender, true).is_ok());
    assert!(Notary::parse_deposit_metadata(Some(&long_meta), None, &sender, false).is_err());
}

#[test]
fn withdraw_respects_native_arg_null_mask_over_empty_or_zero_bytestring() {
    let notary = Notary::new();
    let account = UInt160::from([0x51; 20]);
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut tx = Transaction::new();
    tx.set_signers(vec![Signer::new(account, WitnessScope::GLOBAL)]);
    let tx_arc: Arc<dyn neo_primitives::Verifiable> = Arc::new(tx);

    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(tx_arc),
        snapshot,
        None,
        ProtocolSettings::default(),
        400_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine");

    let mut vm = neo_vm::ExecutionEngine::new(None);
    let account_item = StackItem::from_byte_string(account.as_byte_slice().as_slice());

    // Non-null empty or [0x00] `receive` must fail UInt160 decode on the real CallNative path.
    for bad in [
        StackItem::from_byte_string(Vec::new()),
        StackItem::from_byte_string(vec![0x00]),
    ] {
        assert!(
            notary
                .try_invoke_stack_items_with_vm(
                    &mut engine,
                    &mut vm,
                    "withdraw",
                    &[account_item.clone(), bad],
                    true,
                )
                .expect("withdraw must dispatch via StackItem")
                .is_err()
        );
    }

    // StackItem::Null defaults to `from` and returns false cleanly (no deposit).
    let res = notary
        .try_invoke_stack_items_with_vm(
            &mut engine,
            &mut vm,
            "withdraw",
            &[account_item, StackItem::Null],
            true,
        )
        .expect("withdraw must dispatch via StackItem")
        .expect("null receive");
    assert_eq!(res, StackItem::Boolean(false));
}

#[test]
fn on_persist_faults_on_missing_or_overdrawn_deposit_and_persist_deposit_keeps_zero() {
    let notary = Notary::new();
    let payer = UInt160::from([0x61; 20]);
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let key = Notary::deposit_key(&payer);

    // persist_deposit must retain zero-amount deposit entries (PutDepositFor parity).
    let zero_deposit = Deposit::new(BigInt::from(0), 20);
    Notary::persist_deposit(&snapshot, key.clone(), false, &zero_deposit);
    assert!(snapshot.try_get(&key).is_some());

    let settings = ProtocolSettings::default();
    let make_block_with_tx = |signers: Vec<Signer>, system_fee: i64, network_fee: i64| {
        let mut tx = Transaction::new();
        tx.set_signers(signers);
        tx.set_system_fee(system_fee);
        tx.set_network_fee(network_fee);
        tx.add_attribute(TransactionAttribute::NotaryAssisted(
            neo_protocol::payloads::NotaryAssisted { nkeys: 1 },
        ));
        let mut block = neo_protocol::payloads::Block::new();
        block.transactions.push(tx);
        block
    };

    // 1. Missing second signer faults on_persist when tx.sender() == Notary.hash().
    let block_missing_signer = make_block_with_tx(
        vec![Signer::new(notary.hash(), WitnessScope::NONE)],
        100,
        100,
    );
    let mut engine_1 = ApplicationEngine::new(
        TriggerType::OnPersist,
        None,
        Arc::clone(&snapshot),
        Some(block_missing_signer),
        settings.clone(),
        400_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine 1");
    assert!(notary.on_persist(&mut engine_1).is_err());

    // 2. Overdrawn deposit faults on_persist.
    let block_overdrawn = make_block_with_tx(
        vec![
            Signer::new(notary.hash(), WitnessScope::NONE),
            Signer::new(payer, WitnessScope::NONE),
        ],
        100,
        100,
    );
    let mut engine_2 = ApplicationEngine::new(
        TriggerType::OnPersist,
        None,
        Arc::clone(&snapshot),
        Some(block_overdrawn.clone()),
        settings.clone(),
        400_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine 2");
    assert!(notary.on_persist(&mut engine_2).is_err());

    // 3. Missing deposit faults on_persist.
    snapshot.delete(&key);
    let mut engine_3 = ApplicationEngine::new(
        TriggerType::OnPersist,
        None,
        Arc::clone(&snapshot),
        Some(block_overdrawn),
        settings,
        400_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine 3");
    assert!(notary.on_persist(&mut engine_3).is_err());
}
