use super::network_fee::build_placeholder_verify_invocation;
use super::transfer::{find_paying_accounts, signing_accounts};
use super::*;
use neo_wallets::{Helper, KeyPair, WalletError, build_transfer_script};
use neo_execution::application_engine::FEE_FACTOR;
use neo_execution::helper::Helper as ContractHelper;
use neo_execution::{ContractManagement, NativeContract, PolicyContract};
use neo_primitives::{ContractParameterType, UInt160, WitnessScope};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Transaction;
use neo_protocol::signer::Signer;
use neo_storage::persistence::PersistenceDataCache;
use neo_vm::OpCode;
use num_bigint::BigInt;

#[test]
fn check_sig_hash_matches_known_interop_hash() {
    // System.Crypto.CheckSig => 0x27b3e756 (little-endian bytes).
    assert_eq!(Helper::check_sig_hash(), [0x56, 0xe7, 0xb3, 0x27]);
}

#[test]
fn signature_redeem_script_has_expected_layout() {
    let pubkey = [0x02u8; 33];
    let script = Helper::signature_redeem_script(&pubkey);
    assert_eq!(script.len(), 40);
    assert_eq!(script[0], OpCode::PUSHDATA1.byte());
    assert_eq!(script[1], 33);
    assert_eq!(&script[2..35], &pubkey[..]);
    assert_eq!(script[35], OpCode::SYSCALL.byte());
    assert_eq!(&script[36..40], &Helper::check_sig_hash());
}

#[test]
fn address_round_trip() {
    let script_hash = UInt160::from_script(&Helper::signature_redeem_script(&[0x03u8; 33]));
    let address = Helper::to_address(&script_hash, 0x35);
    let restored = Helper::to_script_hash(&address, 0x35).unwrap();
    assert_eq!(script_hash, restored);
}

#[test]
fn xor_requires_equal_lengths() {
    assert!(!Helper::xor(&[1, 2], &[3]).unwrap_err().is_empty());
    assert_eq!(
        Helper::xor(&[0xff, 0x0f], &[0x0f, 0xff]).unwrap(),
        vec![0xf0, 0xf0]
    );
}

#[test]
fn placeholder_verify_invocation_pushes_in_reverse_and_handles_map() {
    // Param 0: Boolean (pushed second, ends on top of stack)
    // Param 1: Map (pushed first via NEWMAP)
    let script = build_placeholder_verify_invocation([
        ContractParameterType::Boolean,
        ContractParameterType::Map,
    ]);
    assert_eq!(script, vec![OpCode::NEWMAP.byte(), OpCode::PUSHT.byte()]);
}

#[test]
fn calculate_network_fee_tracks_remaining_execution_cost_for_signature_and_multisig() {
    let snapshot = PersistenceDataCache::new(false);
    let settings = ProtocolSettings::default();
    let policy = PolicyContract::new();
    let exec_fee_factor = policy
        .get_exec_fee_factor_with_decimals_snapshot(&snapshot, &settings, 0)
        .unwrap_or((PolicyContract::DEFAULT_EXEC_FEE_FACTOR * FEE_FACTOR as u32) as i64);

    // Single-signature witness cost boundary.
    let key1 = KeyPair::from_private_key(&[0x11u8; 32]).unwrap();
    let sig_contract =
        neo_execution::Contract::create_signature_contract(key1.get_public_key_point().unwrap());
    let mut sig_tx = Transaction::new();
    sig_tx.set_script(vec![OpCode::RET.byte()]);
    sig_tx.set_signers(vec![Signer::new(
        sig_contract.script_hash(),
        WitnessScope::CALLED_BY_ENTRY,
    )]);
    sig_tx.set_witnesses(vec![neo_protocol::witness::Witness::new_with_scripts(
        Vec::new(),
        sig_contract.script.clone(),
    )]);

    let sig_cost = ContractHelper::signature_contract_cost(&settings, 1, exec_fee_factor);
    let at_sig_budget =
        calculate_network_fee(&sig_tx, &snapshot, &settings, None, sig_cost).unwrap();
    let below_sig_budget =
        calculate_network_fee(&sig_tx, &snapshot, &settings, None, sig_cost - 1).unwrap();
    assert_eq!(below_sig_budget, at_sig_budget);

    // 2-of-3 multi-signature witness cost does not consume execution-gas budget.
    let key2 = KeyPair::from_private_key(&[0x22u8; 32]).unwrap();
    let key3 = KeyPair::from_private_key(&[0x33u8; 32]).unwrap();
    let points = vec![
        key1.get_public_key_point().unwrap(),
        key2.get_public_key_point().unwrap(),
        key3.get_public_key_point().unwrap(),
    ];
    let multi_contract = neo_execution::Contract::create_multi_sig_contract(2, &points);
    let (parameters, _) =
        ContractHelper::parse_multi_sig_contract_full(&multi_contract.script).unwrap();
    let multisig_cost =
        ContractHelper::multi_signature_contract_cost(&settings, 1, exec_fee_factor, &parameters);

    let mut multi_tx = Transaction::new();
    multi_tx.set_script(vec![OpCode::RET.byte()]);
    multi_tx.set_signers(vec![Signer::new(
        multi_contract.script_hash(),
        WitnessScope::CALLED_BY_ENTRY,
    )]);
    multi_tx.set_witnesses(vec![neo_protocol::witness::Witness::new_with_scripts(
        Vec::new(),
        multi_contract.script.clone(),
    )]);

    let at_multi_budget =
        calculate_network_fee(&multi_tx, &snapshot, &settings, None, multisig_cost)
            .unwrap();
    let below_multi_budget =
        calculate_network_fee(&multi_tx, &snapshot, &settings, None, multisig_cost - 1)
            .unwrap();
    assert_eq!(below_multi_budget, at_multi_budget);
}

#[test]
fn calculate_network_fee_empty_wallet_script_falls_back_to_witness() {
    let snapshot = PersistenceDataCache::new(false);
    let settings = ProtocolSettings::default();
    let key = KeyPair::from_private_key(&[0x44u8; 32]).unwrap();
    let contract = neo_execution::Contract::create_signature_contract(key.get_public_key_point().unwrap());

    let mut tx = Transaction::new();
    tx.set_script(vec![OpCode::RET.byte()]);
    tx.set_signers(vec![Signer::new(
        contract.script_hash(),
        WitnessScope::CALLED_BY_ENTRY,
    )]);
    tx.set_witnesses(vec![neo_protocol::witness::Witness::new_with_scripts(
        Vec::new(),
        contract.script,
    )]);

    let fee_without_resolver =
        calculate_network_fee(&tx, &snapshot, &settings, None, i64::MAX).unwrap();
    let empty_resolver: Box<AccountScriptResolver<'_>> = Box::new(|_| Some(Vec::new()));
    let fee_with_empty_script =
        calculate_network_fee(&tx, &snapshot, &settings, Some(empty_resolver), i64::MAX)
            .unwrap();

    assert_eq!(fee_with_empty_script, fee_without_resolver);
}

#[test]
fn calculate_network_fee_generates_placeholder_verify_args_for_empty_witness() {
    use neo_execution::contract_state::{ContractState, NefFile};
    use neo_execution::manifest::{
        ContractAbi, ContractManifest, ContractMethodDescriptor, ContractParameterDefinition,
    };
    use neo_storage::{StorageItem, StorageKey};
    use neo_vm::{BinarySerializer, ExecutionEngineLimits};

    let contract_hash = UInt160::from([0x77u8; 20]);
    let nef = NefFile::new("test".to_string(), vec![OpCode::RET.byte()]);
    let verify_param =
        ContractParameterDefinition::new("flag".to_string(), ContractParameterType::Boolean)
            .unwrap();
    let verify_method = ContractMethodDescriptor::new(
        "verify".to_string(),
        vec![verify_param],
        ContractParameterType::Boolean,
        0,
        true,
    )
    .unwrap();
    let mut manifest = ContractManifest::new("VerifyWithArg".to_string());
    manifest.abi = ContractAbi::new(vec![verify_method], Vec::new());

    let state = ContractState::new(1, contract_hash, nef, manifest);
    let serialized = BinarySerializer::serialize_stack_value(
        &state.to_stack_value(),
        &ExecutionEngineLimits::default(),
    )
    .expect("serialize ContractState");

    let snapshot = PersistenceDataCache::new(false);
    let mut storage_key_bytes = Vec::with_capacity(1 + UInt160::LENGTH);
    storage_key_bytes.push(8u8); // ContractManagement PREFIX_CONTRACT
    storage_key_bytes.extend_from_slice(&contract_hash.to_bytes());
    snapshot
        .try_add(
            StorageKey::new(ContractManagement::new().id(), storage_key_bytes),
            StorageItem::from_bytes(serialized),
        )
        .expect("seed deployed contract");

    let settings = ProtocolSettings::default();
    let mut tx = Transaction::new();
    tx.set_script(vec![OpCode::RET.byte()]);
    tx.set_signers(vec![Signer::new(
        contract_hash,
        WitnessScope::CALLED_BY_ENTRY,
    )]);
    // Deserialized unsigned tx carries an empty Witness placeholder per signer.
    tx.set_witnesses(vec![neo_protocol::witness::Witness::new_with_scripts(
        Vec::new(),
        Vec::new(),
    )]);

    let fee = calculate_network_fee(&tx, &snapshot, &settings, None, i64::MAX)
        .expect("empty witness must trigger placeholder verify arguments");
    assert!(fee > 0);
}

#[test]
fn calculate_network_fee_accepts_contract_verify_returning_false_or_faulting() {
    use neo_execution::contract_state::{ContractState, NefFile};
    use neo_execution::manifest::{
        ContractAbi, ContractManifest, ContractMethodDescriptor, ContractParameterDefinition,
    };
    use neo_storage::{StorageItem, StorageKey};
    use neo_vm::{BinarySerializer, ExecutionEngineLimits};

    let seed_contract = |snapshot: &PersistenceDataCache,
                         hash: UInt160,
                         id: i32,
                         code: Vec<u8>,
                         params: Vec<ContractParameterDefinition>| {
        let nef = NefFile::new("test".to_string(), code);
        let verify_method = ContractMethodDescriptor::new(
            "verify".to_string(),
            params,
            ContractParameterType::Boolean,
            0,
            true,
        )
        .unwrap();
        let mut manifest = ContractManifest::new(format!("Verify{id}"));
        manifest.abi = ContractAbi::new(vec![verify_method], Vec::new());
        let state = ContractState::new(id, hash, nef, manifest);
        let serialized = BinarySerializer::serialize_stack_value(
            &state.to_stack_value(),
            &ExecutionEngineLimits::default(),
        )
        .unwrap();
        let mut key = Vec::with_capacity(1 + UInt160::LENGTH);
        key.push(8u8);
        key.extend_from_slice(&hash.to_bytes());
        snapshot
            .try_add(
                StorageKey::new(ContractManagement::new().id(), key),
                StorageItem::from_bytes(serialized),
            )
            .unwrap();
    };

    let snapshot = PersistenceDataCache::new(false);
    let settings = ProtocolSettings::default();

    // Case 1: verify(sig) returns `false` on placeholder input.
    let false_hash = UInt160::from([0x78u8; 20]);
    seed_contract(
        &snapshot,
        false_hash,
        2,
        vec![
            OpCode::INITSLOT.byte(),
            0,
            1,
            OpCode::PUSHF.byte(),
            OpCode::RET.byte(),
        ],
        vec![
            ContractParameterDefinition::new("sig".to_string(), ContractParameterType::Signature)
                .unwrap(),
        ],
    );
    let mut tx_false = Transaction::new();
    tx_false.set_script(vec![OpCode::RET.byte()]);
    tx_false.set_signers(vec![Signer::new(false_hash, WitnessScope::CALLED_BY_ENTRY)]);
    tx_false.set_witnesses(vec![neo_protocol::witness::Witness::empty()]);
    let fee_false = calculate_network_fee(&tx_false, &snapshot, &settings, None, i64::MAX)
        .expect("verify() returning false must still calculate network fee");
    assert!(fee_false > 0);

    // Case 2: verify() faults (ASSERT false) on placeholder input.
    let fault_hash = UInt160::from([0x79u8; 20]);
    seed_contract(
        &snapshot,
        fault_hash,
        3,
        vec![
            OpCode::PUSHF.byte(),
            OpCode::ASSERT.byte(),
            OpCode::PUSHT.byte(),
            OpCode::RET.byte(),
        ],
        Vec::new(),
    );
    let mut tx_fault = Transaction::new();
    tx_fault.set_script(vec![OpCode::RET.byte()]);
    tx_fault.set_signers(vec![Signer::new(fault_hash, WitnessScope::CALLED_BY_ENTRY)]);
    tx_fault.set_witnesses(vec![neo_protocol::witness::Witness::empty()]);
    let fee_fault = calculate_network_fee(&tx_fault, &snapshot, &settings, None, i64::MAX)
        .expect("faulting verify() must still charge fee consumed matching C#");
    assert!(fee_fault > 0);
}

#[test]
fn find_paying_accounts_breaks_descending_loop_and_removes_exact_remainder() {
    let a1 = UInt160::from([0x01u8; 20]);
    let a2 = UInt160::from([0x02u8; 20]);
    let a3 = UInt160::from([0x03u8; 20]);

    // Descending loop must break when top account exceeds remaining:
    // [10, 30, 50] for 65 => take 50 (rem=15), stop before 10 because 30 > 15,
    // then ascending loop takes 15 from 30 => [10, 15] remains (not [30-5]).
    let mut accounts = vec![
        (a1, BigInt::from(10)),
        (a2, BigInt::from(30)),
        (a3, BigInt::from(50)),
    ];
    let paid = find_paying_accounts(&mut accounts, &BigInt::from(65));
    assert_eq!(paid, vec![(a3, BigInt::from(50)), (a2, BigInt::from(15))]);
    assert_eq!(
        accounts,
        vec![(a1, BigInt::from(10)), (a2, BigInt::from(15))]
    );

    // Exact match in the ascending fallback loop removes the depleted account cleanly.
    let mut unordered = vec![
        (a1, BigInt::from(15)),
        (a2, BigInt::from(30)),
        (a3, BigInt::from(25)),
    ];
    let paid2 = find_paying_accounts(&mut unordered, &BigInt::from(40));
    assert_eq!(paid2, vec![(a3, BigInt::from(25)), (a1, BigInt::from(15))]);
    assert_eq!(unordered, vec![(a2, BigInt::from(30))]);
}

#[test]
fn signing_accounts_includes_unlocked_multisig_contract_accounts() {
    use neo_wallets::{KeyPair, Nep6Wallet, Wallet};
    use neo_execution::Contract;
    use std::sync::Arc;

    let settings = Arc::new(ProtocolSettings::default());
    let pk1 = KeyPair::from_private_key(&[0x11; 32])
        .unwrap()
        .get_public_key_point()
        .unwrap();
    let pk2 = KeyPair::from_private_key(&[0x22; 32])
        .unwrap()
        .get_public_key_point()
        .unwrap();
    let multi_sig = Contract::create_multi_sig_contract(2, &[pk1, pk2]);
    let pure_watch_hash = UInt160::from([0x99u8; 20]);

    let wallet = Nep6Wallet::create(None, None, Arc::clone(&settings));
    let single = wallet.create_account(&[0x11; 32]).unwrap();
    let multi = wallet
        .create_account_with_contract(multi_sig, None)
        .unwrap();
    wallet.create_account_watch_only(pure_watch_hash).unwrap();

    let h_single = single.script_hash();
    let h_multi = multi.script_hash();
    let mut selected = signing_accounts(&wallet, None).expect("signing accounts");
    selected.sort();
    let mut expected = vec![h_single, h_multi];
    expected.sort();
    assert_eq!(selected, expected);

    // Locked accounts (with a NEP-2 passphrase) are excluded.
    let locked_wallet = Nep6Wallet::create(None, Some("secret".to_string()), settings);
    locked_wallet.create_account(&[0x33; 32]).unwrap();
    locked_wallet.lock();
    assert!(matches!(
        signing_accounts(&locked_wallet, None),
        Err(WalletError::InsufficientFunds)
    ));
}

#[test]
fn calculate_network_fee_allows_non_standard_inline_scripts_and_skips_budget_cap_on_standard() {
    use neo_wallets::KeyPair;
    use neo_execution::Contract;
    use neo_protocol::payloads::{Transaction, Witness};
    use neo_storage::persistence::PersistenceDataCache;

    let settings = ProtocolSettings::default();
    let snapshot = PersistenceDataCache::new(false);
    let key = KeyPair::from_private_key(&[0x11; 32]).unwrap();
    let pk = key.get_public_key_point().unwrap();
    let sig_contract = Contract::create_signature_contract(pk);

    // Non-standard inline verification script (e.g. arbitrary opcodes `PUSH1 RET`) must NOT fail
    // with "Contract-based verification ... not yet supported".
    let custom_witness = Witness::new_with_scripts(vec![], vec![0x51, 0x40]);
    let custom_hash = custom_witness.script_hash();
    let mut tx_custom = Transaction::new();
    tx_custom.set_signers(vec![neo_protocol::payloads::Signer::new(
        custom_hash,
        neo_primitives::WitnessScope::CALLED_BY_ENTRY,
    )]);
    tx_custom.set_witnesses(vec![custom_witness]);
    let custom_fee =
        calculate_network_fee(&tx_custom, &snapshot, &settings, None, 2_000_000_000)
            .expect("non-standard inline script must not error");
    assert!(custom_fee > 0);

    // Even with a tiny `max_execution_cost` (below sig_cost), standard signature contracts
    // must not fail `calculate_network_fee` (matches C# Helper.cs skipping budget subtraction).
    let std_witness = Witness::new_with_scripts(vec![], sig_contract.script.clone());
    let mut tx_std = Transaction::new();
    tx_std.set_signers(vec![neo_protocol::payloads::Signer::new(
        sig_contract.script_hash(),
        neo_primitives::WitnessScope::CALLED_BY_ENTRY,
    )]);
    tx_std.set_witnesses(vec![std_witness]);
    let std_fee = calculate_network_fee(&tx_std, &snapshot, &settings, None, 1)
        .expect("signature contract fee should not fail against small max_execution_cost");
    assert!(std_fee > 0);
}

#[test]
fn pure_transfer_script_matches_script_builder_byte_for_byte() {
    use neo_primitives::CallFlags;
    use neo_vm::ScriptBuilder;

    let asset = UInt160::from([0x11; 20]);
    let from = UInt160::from([0x22; 20]);
    let to = UInt160::from([0x33; 20]);
    let amounts = [
        BigInt::from(-1),
        BigInt::from(0),
        BigInt::from(1),
        BigInt::from(16),
        BigInt::from(17),
        BigInt::from(127),
        BigInt::from(128),
        BigInt::from(-128),
        BigInt::from(-129),
        BigInt::from(i64::MAX),
        BigInt::from(i64::MIN),
        BigInt::from(i128::MAX),
        BigInt::from(1u8) << 200,
    ];
    for amount in amounts {
        let pure = build_transfer_script(&asset, &from, &to, &amount).expect("pure script");

        let mut builder = ScriptBuilder::new();
        builder.emit_opcode(OpCode::PUSHNULL);
        builder.emit_push_bigint(amount.clone()).expect("bigint");
        builder.emit_push(to.as_byte_slice());
        builder.emit_push(from.as_byte_slice());
        builder.emit_push_int(4);
        builder.emit_opcode(OpCode::PACK);
        builder.emit_push_int(CallFlags::ALL.bits() as i64);
        builder.emit_push(b"transfer");
        builder.emit_push(asset.as_byte_slice());
        builder.emit_syscall("System.Contract.Call").expect("syscall");
        builder.emit_opcode(OpCode::ASSERT);
        assert_eq!(pure, builder.to_array(), "mismatch for amount={amount}");
    }
}
