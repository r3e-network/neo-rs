#![allow(unused_imports)]

use super::super::*;
use super::*;
use crate::error::CoreResult;
use neo_protocol::signer::Signer;
use neo_vm::{RwKey, RwSetTracker, ScriptBuilder, VmState};

#[test]
fn local_put_pops_key_before_value() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut script = ScriptBuilder::new();
    // C# scripts push value first, then key; PutLocal pops key, then value.
    script.emit_push(b"value");
    script.emit_push(b"key");
    script
        .emit_syscall("System.Storage.Local.Put")
        .expect("Local.Put syscall");
    script.emit_opcode(OpCode::RET);
    let (mut engine, _) = contract_engine(Arc::clone(&snapshot), script.to_array());

    assert_eq!(engine.execute_allow_fault(), VmState::HALT);
    let stored = snapshot
        .get(&StorageKey::new(42, b"key".to_vec()))
        .expect("stored value");
    assert_eq!(stored.value_bytes().as_ref(), b"value");
    assert!(
        snapshot
            .get(&StorageKey::new(42, b"value".to_vec()))
            .is_none()
    );
}

#[test]
fn local_find_pops_prefix_before_options() {
    let snapshot = PersistenceDataCache::new(false);
    snapshot.add(
        StorageKey::new(42, b"ab1".to_vec()),
        StorageItem::from_bytes(b"one".to_vec()),
    );
    snapshot.add(
        StorageKey::new(42, b"ab2".to_vec()),
        StorageItem::from_bytes(b"two".to_vec()),
    );
    let snapshot = Arc::new(snapshot);
    let mut script = ScriptBuilder::new();
    // FindLocal pops prefix, then options, just like Find after its context.
    script.emit_push_int(0);
    script.emit_push(b"ab");
    script
        .emit_syscall("System.Storage.Local.Find")
        .expect("Local.Find syscall");
    script.emit_opcode(OpCode::DUP);
    script
        .emit_syscall("System.Iterator.Next")
        .expect("Iterator.Next syscall");
    script.emit_opcode(OpCode::DROP);
    script
        .emit_syscall("System.Iterator.Value")
        .expect("Iterator.Value syscall");
    script.emit_opcode(OpCode::RET);
    let (mut engine, _) = contract_engine(snapshot, script.to_array());

    assert_eq!(engine.execute_allow_fault(), VmState::HALT);
    let result = engine.result_stack().peek(0).expect("iterator result");
    let entry = result.as_array().expect("iterator entry");
    assert_eq!(entry[0].as_bytes().expect("entry key"), b"ab1");
    assert_eq!(entry[1].as_bytes().expect("entry value"), b"one");
}

#[test]
fn find_with_start_starts_at_inclusive_suffix() {
    let snapshot = PersistenceDataCache::new(false);
    seed_find_entries(&snapshot);
    let snapshot = Arc::new(snapshot);

    let mut script = ScriptBuilder::new();
    // FindWithStart(context, prefix, start, options) pops context, prefix,
    // start, options; the script pushes them in declaration order.
    script.emit_push_int(0); // FindOptions::None
    script.emit_push(b"1"); // start
    script.emit_push(b"ab"); // prefix
    emit_get_context(&mut script);
    script
        .emit_syscall("System.Storage.FindWithStart")
        .expect("FindWithStart syscall");
    emit_next_value(&mut script);
    // Round two starts from [entry1, iterator], so swap the iterator back
    // to the top before repeating the round.
    script.emit_opcode(OpCode::SWAP);
    emit_next_value(&mut script);
    script.emit_opcode(OpCode::RET);
    let (mut engine, _) = huyao_contract_engine(Arc::clone(&snapshot), script.to_array());

    assert_eq!(engine.execute_allow_fault(), VmState::HALT);
    // C# seeks from `prefixKey + start` inclusively, so `ab1` itself is
    // the first entry and the plain `Find` head `ab0` is skipped.
    let first = engine
        .result_stack()
        .peek(2)
        .expect("first entry")
        .as_array()
        .expect("iterator entry");
    assert_eq!(first[0].as_bytes().expect("first key"), b"ab1");
    assert_eq!(first[1].as_bytes().expect("first value"), b"one");
    let second = engine
        .result_stack()
        .peek(0)
        .expect("second entry")
        .as_array()
        .expect("iterator entry");
    assert_eq!(second[0].as_bytes().expect("second key"), b"ab2");
    assert_eq!(second[1].as_bytes().expect("second value"), b"two");
}

#[test]
fn find_with_start_backwards_is_inclusive_and_descending() {
    let snapshot = PersistenceDataCache::new(false);
    seed_find_entries(&snapshot);
    let snapshot = Arc::new(snapshot);

    let mut script = ScriptBuilder::new();
    script.emit_push_int(i64::from(FindOptions::Backwards.bits()));
    script.emit_push(b"1");
    script.emit_push(b"ab");
    emit_get_context(&mut script);
    script
        .emit_syscall("System.Storage.FindWithStart")
        .expect("FindWithStart syscall");
    emit_next_value(&mut script);
    script.emit_opcode(OpCode::SWAP);
    emit_next_value(&mut script);
    script.emit_opcode(OpCode::RET);
    let (mut engine, _) = huyao_contract_engine(Arc::clone(&snapshot), script.to_array());

    assert_eq!(engine.execute_allow_fault(), VmState::HALT);
    // Backwards seeks from `ab1` downward: the start entry is included and
    // the order descends (`ab1`, `ab0`); `ab2` and `ac1` are above it.
    let first = engine
        .result_stack()
        .peek(2)
        .expect("first entry")
        .as_array()
        .expect("iterator entry");
    assert_eq!(first[0].as_bytes().expect("first key"), b"ab1");
    let second = engine
        .result_stack()
        .peek(0)
        .expect("second entry")
        .as_array()
        .expect("iterator entry");
    assert_eq!(second[0].as_bytes().expect("second key"), b"ab0");
}

#[test]
fn find_with_start_strips_prefix_and_returns_keys_only() {
    let snapshot = PersistenceDataCache::new(false);
    seed_find_entries(&snapshot);
    let snapshot = Arc::new(snapshot);

    let mut script = ScriptBuilder::new();
    let options = (FindOptions::KeysOnly | FindOptions::RemovePrefix).bits();
    script.emit_push_int(i64::from(options));
    script.emit_push(b"1");
    script.emit_push(b"ab");
    emit_get_context(&mut script);
    script
        .emit_syscall("System.Storage.FindWithStart")
        .expect("FindWithStart syscall");
    emit_next_value(&mut script);
    script.emit_opcode(OpCode::RET);
    let (mut engine, _) = huyao_contract_engine(Arc::clone(&snapshot), script.to_array());

    assert_eq!(engine.execute_allow_fault(), VmState::HALT);
    // The iterator carries `prefix.Length` so RemovePrefix strips `ab`.
    let key = engine
        .result_stack()
        .peek(0)
        .expect("first key")
        .as_bytes()
        .expect("key bytes");
    assert_eq!(key, b"1");
}

#[test]
fn find_options_that_do_not_fit_one_byte_fault() {
    // An Integer beyond u8 used to be truncated, so 256 read as
    // FindOptions::None and 257 as KeysOnly.
    for options in [256_i64, 257, 0x1_0000_0000, -1, -129] {
        for (syscall, with_start) in [
            ("System.Storage.Local.Find", false),
            ("System.Storage.Local.FindWithStart", true),
        ] {
            let snapshot = Arc::new(PersistenceDataCache::new(false));
            let mut script = ScriptBuilder::new();
            script.emit_push_int(options);
            if with_start {
                script.emit_push(b"1");
            }
            script.emit_push(b"ab");
            script.emit_syscall(syscall).expect("find syscall");
            script.emit_opcode(OpCode::RET);
            let (mut engine, _) = huyao_contract_engine(Arc::clone(&snapshot), script.to_array());

            assert_eq!(
                engine.execute_allow_fault(),
                VmState::FAULT,
                "{syscall} with options {options}"
            );
        }
    }
}

#[test]
fn find_local_with_start_uses_current_contract() {
    let snapshot = PersistenceDataCache::new(false);
    seed_find_entries(&snapshot);
    let snapshot = Arc::new(snapshot);
    let mut script = ScriptBuilder::new();
    // FindLocalWithStart(prefix, start, options) pops prefix, start,
    // options, so the script pushes options first and prefix last.
    script.emit_push_int(0);
    script.emit_push(b"1");
    script.emit_push(b"ab");
    script
        .emit_syscall("System.Storage.Local.FindWithStart")
        .expect("Local.FindWithStart syscall");
    emit_next_value(&mut script);
    script.emit_opcode(OpCode::RET);
    let (mut engine, _) = huyao_contract_engine(Arc::clone(&snapshot), script.to_array());

    assert_eq!(engine.execute_allow_fault(), VmState::HALT);
    let entry = engine
        .result_stack()
        .peek(0)
        .expect("iterator result")
        .as_array()
        .expect("iterator entry");
    assert_eq!(entry[0].as_bytes().expect("entry key"), b"ab1");
    assert_eq!(entry[1].as_bytes().expect("entry value"), b"one");
}

#[test]
fn find_with_start_faults_before_huyao() {
    let snapshot = PersistenceDataCache::new(false);
    seed_find_entries(&snapshot);
    let snapshot = Arc::new(snapshot);

    let mut script = ScriptBuilder::new();
    script.emit_push_int(0);
    script.emit_push(b"1");
    script.emit_push(b"ab");
    emit_get_context(&mut script);
    script
        .emit_syscall("System.Storage.FindWithStart")
        .expect("FindWithStart syscall");
    script.emit_opcode(OpCode::RET);
    // `contract_engine` keeps `HF_Huyao` at height 1_000_000, so the
    // descriptor is absent and the unknown syscall must fault (C# fails
    // with an unregistered-method error before `HF_Huyao`).
    let (mut engine, _) = contract_engine(Arc::clone(&snapshot), script.to_array());

    assert_eq!(engine.execute_allow_fault(), VmState::FAULT);
}

#[test]
fn a_context_assembled_by_the_script_is_refused() {
    // The NEO token's storage and a contract of the script's choosing.
    for contract_id in [-1, 7] {
        let bytes_form = {
            let mut script = ScriptBuilder::new();
            script.emit_push(b"stolen");
            script.emit_push(b"key");
            script.emit_push(&forged_context(contract_id));
            script
                .emit_syscall("System.Storage.Put")
                .expect("Put syscall");
            script.emit_opcode(OpCode::RET);
            script.to_array()
        };
        // The same id inside an array: `[id]`.
        let array_form = {
            let mut script = ScriptBuilder::new();
            script.emit_push(b"stolen");
            script.emit_push(b"key");
            script.emit_opcode(OpCode::NEWARRAY0);
            script.emit_opcode(OpCode::DUP);
            script.emit_push(&forged_context(contract_id));
            script.emit_opcode(OpCode::APPEND);
            script
                .emit_syscall("System.Storage.Put")
                .expect("Put syscall");
            script.emit_opcode(OpCode::RET);
            script.to_array()
        };
        for (form, script) in [("bytes", bytes_form), ("array", array_form)] {
            let snapshot = Arc::new(PersistenceDataCache::new(false));
            let (mut engine, _) = contract_engine(Arc::clone(&snapshot), script);
            assert_eq!(
                engine.execute_allow_fault(),
                VmState::FAULT,
                "a {form} context for contract {contract_id} must be refused"
            );
            assert!(
                snapshot
                    .get(&StorageKey::new(contract_id, b"key".to_vec()))
                    .is_none(),
                "nothing may be written through a {form} context"
            );
        }
    }
}

#[test]
fn a_context_the_engine_issued_still_writes() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut script = ScriptBuilder::new();
    emit_get_context(&mut script);
    // A context may be duplicated and handed on: both copies are the grant.
    script.emit_opcode(OpCode::DUP);
    script.emit_push(b"first");
    script.emit_push(b"a");
    script.emit_opcode(OpCode::ROT);
    script
        .emit_syscall("System.Storage.Put")
        .expect("Put syscall");
    script.emit_push(b"second");
    script.emit_push(b"b");
    script.emit_opcode(OpCode::ROT);
    script
        .emit_syscall("System.Storage.Put")
        .expect("Put syscall");
    script.emit_opcode(OpCode::RET);
    let (mut engine, _) = contract_engine(Arc::clone(&snapshot), script.to_array());

    assert_eq!(engine.execute_allow_fault(), VmState::HALT);
    assert_eq!(
        snapshot
            .get(&StorageKey::new(CONTRACT_ID, b"a".to_vec()))
            .expect("first write")
            .value_bytes()
            .as_ref(),
        b"first"
    );
    assert!(
        snapshot
            .get(&StorageKey::new(CONTRACT_ID, b"b".to_vec()))
            .is_some()
    );
}

#[test]
fn multisig_accounts_sort_their_keys() {
    let (g, two_g) = (point(1), point(2));
    assert!(g < two_g, "the fixture hands the keys over unsorted");
    let script = multisig_account_script(1, &[two_g.to_bytes(), g.to_bytes()]);
    let (mut engine, _) = contract_engine(Arc::new(PersistenceDataCache::new(false)), script);

    assert_eq!(engine.execute_allow_fault(), VmState::HALT);
    // C# `Contract.CreateMultisigAccount` orders the keys before hashing.
    let sorted = crate::contract::Contract::try_create_multi_sig_redeem_script(1, &[g, two_g])
        .expect("sorted redeem script");
    let expected = Crypto::hash160(&sorted);
    let account = engine
        .result_stack()
        .peek(0)
        .expect("account")
        .as_bytes()
        .expect("account bytes");
    assert_eq!(account, expected.as_slice());
}

#[test]
fn multisig_accounts_refuse_keys_that_are_not_points() {
    // 33-byte strings of the right length that are not curve points.
    for key in [
        // x above the field prime
        std::array::from_fn::<u8, 33, _>(|i| if i == 0 { 0x02 } else { 0xFF }),
        [0x07; 33],
        [0x00; 33],
    ] {
        for keys in [vec![key.to_vec()], vec![point(1).to_bytes(), key.to_vec()]] {
            let script = multisig_account_script(1, &keys);
            let (mut engine, _) =
                contract_engine(Arc::new(PersistenceDataCache::new(false)), script);
            // Before the keys were decoded here this call panicked.
            assert_eq!(
                engine.execute_allow_fault(),
                VmState::FAULT,
                "a key starting {:02x} is refused",
                key[0]
            );
        }
    }
}

#[test]
fn rw_set_tracking_is_off_by_default() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let script = read_then_write_script(b"missing", b"stored", b"value");
    let (mut engine, _) = contract_engine(Arc::clone(&snapshot), script);

    assert!(!engine.is_rw_set_tracking_enabled());
    assert_eq!(engine.execute_allow_fault(), VmState::HALT);
    assert!(engine.rw_set().is_none());
    assert!(engine.take_rw_set().is_none());
    // Disabled instrumentation must not change execution.
    assert!(
        snapshot
            .get(&StorageKey::new(CONTRACT_ID, b"stored".to_vec()))
            .is_some()
    );
}

#[test]
fn rw_set_records_reads_absent_reads_and_writes() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let script = read_then_write_script(b"missing", b"stored", b"value");
    let set = run_script(&snapshot, script);

    assert_eq!(set.read_set().len(), 1);
    assert!(set.read(&rw_key(CONTRACT_ID, b"missing")));
    assert!(
        set.absent_read_set()
            .contains(&rw_key(CONTRACT_ID, b"missing"))
    );
    assert_eq!(set.write_set().len(), 1);
    assert!(set.wrote(&rw_key(CONTRACT_ID, b"stored")));
    assert!(!set.has_read_prefixes());
    assert!(!set.has_events());
    assert_eq!(set.generation(), 0);
}

#[test]
fn rw_set_marks_present_reads_as_non_absent() {
    let snapshot = PersistenceDataCache::new(false);
    snapshot.add(
        StorageKey::new(CONTRACT_ID, b"present".to_vec()),
        StorageItem::from_bytes(b"value".to_vec()),
    );
    let snapshot = Arc::new(snapshot);
    let script = read_then_write_script(b"present", b"stored", b"value");
    let set = run_script(&snapshot, script);

    assert!(set.read(&rw_key(CONTRACT_ID, b"present")));
    assert!(!set.has_absent_reads());
}

#[test]
fn rw_sets_of_two_transactions_detect_conflicts() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let set_a = run_script(
        &snapshot,
        read_then_write_script(b"shared", b"a-only", b"1"),
    );
    let set_b = run_script(
        &snapshot,
        read_then_write_script(b"shared", b"b-only", b"2"),
    );

    // Both read `shared`, but neither writes it: they may run in parallel.
    assert!(set_a.read(&rw_key(CONTRACT_ID, b"shared")));
    assert!(set_b.read(&rw_key(CONTRACT_ID, b"shared")));
    assert!(!set_a.has_conflict(&set_b));
    assert!(!set_b.has_conflict(&set_a));

    // A third transaction writing the shared key invalidates both reads.
    let set_c = run_script(
        &snapshot,
        read_then_write_script(b"never-read", b"shared", b"3"),
    );
    assert!(set_a.has_conflict(&set_c));
    assert!(set_b.has_conflict(&set_c));
    assert!(set_c.has_conflict(&set_a));

    // Ordered validation: `c` committed after `a` read, so `a` is stale.
    let mut committed = RwSetTracker::new();
    committed.merge_committed(&set_c);
    assert_eq!(
        set_a.stale_read_keys(&committed),
        vec![rw_key(CONTRACT_ID, b"shared")]
    );
    assert!(set_a.has_stale_reads(&committed));
}

#[test]
fn rw_sets_detect_write_write_conflicts() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let first = run_script(&snapshot, read_then_write_script(b"k1", b"same", b"1"));
    let second = run_script(&snapshot, read_then_write_script(b"k2", b"same", b"2"));

    assert!(first.has_conflict(&second));
    assert!(second.has_conflict(&first));
}

#[test]
fn rw_set_records_find_scans_as_prefix_reads() {
    let snapshot = PersistenceDataCache::new(false);
    snapshot.add(
        StorageKey::new(CONTRACT_ID, b"p/x".to_vec()),
        StorageItem::from_bytes(b"1".to_vec()),
    );
    snapshot.add(
        StorageKey::new(CONTRACT_ID, b"p/y".to_vec()),
        StorageItem::from_bytes(b"2".to_vec()),
    );
    let snapshot = Arc::new(snapshot);

    // 1. Calling Storage.Find without System.Iterator.Next does not materialize the scan.
    let mut lazy_script = ScriptBuilder::new();
    lazy_script.emit_push_int(0);
    lazy_script.emit_push(b"p/");
    emit_get_context(&mut lazy_script);
    lazy_script
        .emit_syscall("System.Storage.Find")
        .expect("Find syscall");
    lazy_script.emit_opcode(OpCode::DROP);
    lazy_script.emit_opcode(OpCode::RET);
    let lazy_set = run_script(&snapshot, lazy_script.to_array());
    assert!(!lazy_set.has_read_prefixes());
    assert!(!lazy_set.has_writes());

    // 2. Materializing with System.Iterator.Next records prefix and exact entry reads.
    let mut script = ScriptBuilder::new();
    // System.Storage.Find(context, prefix, options) pops context, prefix, options.
    script.emit_push_int(0);
    script.emit_push(b"p/");
    emit_get_context(&mut script);
    script
        .emit_syscall("System.Storage.Find")
        .expect("Find syscall");
    script
        .emit_syscall("System.Iterator.Next")
        .expect("Next syscall");
    script.emit_opcode(OpCode::DROP);
    script.emit_opcode(OpCode::RET);

    let set = run_script(&snapshot, script.to_array());

    assert!(set.has_read_prefixes());
    assert!(set.read(&rw_key(CONTRACT_ID, b"p/x")));
    assert!(set.read(&rw_key(CONTRACT_ID, b"p/y")));
    assert!(!set.has_writes());

    // A key created inside the scanned range afterwards conflicts.
    let mut later = RwSetTracker::new();
    later.record_write(rw_key(CONTRACT_ID, b"p/z"));
    assert!(set.has_conflict(&later));

    // A write outside the range does not.
    let mut unrelated = RwSetTracker::new();
    unrelated.record_write(rw_key(CONTRACT_ID, b"q/z"));
    assert!(!set.has_conflict(&unrelated));
}

#[test]
fn rw_set_records_notifications_and_logs() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let script_hash = UInt160::from_bytes(&[0x42; 20]).expect("contract hash");
    let mut script = ScriptBuilder::new();
    script.emit_push(b"payload");
    script
        .emit_syscall("System.Runtime.Log")
        .expect("Log syscall");
    script.emit_opcode(OpCode::RET);

    // Logging requires a script container, as on chain.
    let container: Arc<dyn Verifiable> = Arc::new(Transaction::new());
    let mut engine = tracked_engine_with_container(&snapshot, script.to_array(), Some(container));
    assert_eq!(engine.execute_allow_fault(), VmState::HALT);
    // Native contracts emit notifications through the host helper; dynamic
    // scripts may not, because they have no deployed contract context.
    engine
        .emit_notification(&script_hash, "Transfer", &[])
        .expect("notification");

    let set = engine.take_rw_set().expect("recorded read-write set");
    assert!(set.has_events());
    assert_eq!(set.log_events.len(), 1);
    assert_eq!(set.notify_events.len(), 1);
    // Events are ordering barriers, not conflict keys.
    assert!(!set.has_reads() && !set.has_writes());
}

#[test]
fn disabling_rw_set_tracking_drops_recorded_data() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let script = read_then_write_script(b"missing", b"stored", b"value");
    let (mut engine, _) = contract_engine(Arc::clone(&snapshot), script);

    engine.enable_rw_set_tracking();
    assert_eq!(engine.execute_allow_fault(), VmState::HALT);
    assert!(engine.rw_set().is_some());

    engine.disable_rw_set_tracking();
    assert!(!engine.is_rw_set_tracking_enabled());
    assert!(engine.rw_set().is_none());
    assert!(engine.take_rw_set().is_none());
}

#[test]
fn gas_left_and_add_gas_use_datoshi_units() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        snapshot,
        None,
        ProtocolSettings::default(),
        10_000_000,
        None,
        test_services(),
    )
    .expect("application engine");

    assert_eq!(engine.gas_left(), 10_000_000);
    engine.add_gas(1_000).expect("add 1000 datoshi");
    assert_eq!(engine.gas_consumed(), 1_000);
    assert_eq!(engine.gas_left(), 9_999_000);
}

#[test]
fn load_script_pops_script_then_flags_then_args_and_iterator_next_rejects_int() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let callee = vec![OpCode::ADD.byte(), OpCode::RET.byte()];
    let mut script = ScriptBuilder::new();
    // Push args array `[2, 3]`, then callFlags (`CallFlags::READ_STATES`), then `script` on top.
    script.emit_push_int(3);
    script.emit_push_int(2);
    script.emit_push_int(2);
    script.emit_opcode(OpCode::PACK);
    script.emit_push_int(i64::from(CallFlags::READ_STATES.bits()));
    script.emit_push(&callee);
    script
        .emit_syscall("System.Runtime.LoadScript")
        .expect("LoadScript syscall");
    script.emit_opcode(OpCode::RET);

    let (mut engine, _) = contract_engine(Arc::clone(&snapshot), script.to_array());
    assert_eq!(engine.execute_allow_fault(), VmState::HALT);
    assert_eq!(
        engine.result_stack().peek(0).unwrap().as_integer().unwrap(),
        5.into()
    );

    // Passing a raw integer instead of an Iterator InteropInterface must FAULT.
    let mut bad_iter_script = ScriptBuilder::new();
    bad_iter_script.emit_push_int(1);
    bad_iter_script
        .emit_syscall("System.Iterator.Next")
        .expect("Iterator.Next syscall");
    let (mut bad_engine, _) = contract_engine(snapshot, bad_iter_script.to_array());
    assert_eq!(bad_engine.execute_allow_fault(), VmState::FAULT);
}

#[test]
fn oog_storage_put_records_fee_sizing_read_dependency() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut script = ScriptBuilder::new();
    script.emit_push(b"large-payload-value");
    script.emit_push(b"target-key");
    emit_get_context(&mut script);
    script
        .emit_syscall("System.Storage.Put")
        .expect("Put syscall");
    script.emit_opcode(OpCode::RET);

    let hash = UInt160::from_bytes(&[0x33; 20]).unwrap();
    let contract = ContractState {
        id: CONTRACT_ID,
        hash,
        ..Default::default()
    };
    // Budget covers opcodes + GetContext + Put syscall fee (~1M), not the dynamic byte fee (29 * 100_000).
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        snapshot,
        None,
        ProtocolSettings::default(),
        1_500_000,
        None,
        test_services(),
    )
    .expect("engine");
    engine.put_contract_cache(hash, contract);
    engine.enable_rw_set_tracking();
    engine
        .load_script(script.to_array(), CallFlags::ALL, Some(hash))
        .expect("load script");

    assert_eq!(engine.execute_allow_fault(), VmState::FAULT);
    let set = engine.take_rw_set().expect("rw set");
    assert!(
        set.read(&rw_key(CONTRACT_ID, b"target-key")),
        "OOG Put must record its existence check as a read dependency"
    );
    assert!(!set.wrote(&rw_key(CONTRACT_ID, b"target-key")));
}

#[test]
fn cross_contract_exception_unwind_clears_uncommitted_engine_caches() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let caller = ContractState {
        id: 1,
        hash: UInt160::from_bytes(&[0x11; 20]).unwrap(),
        ..Default::default()
    };
    let callee = ContractState {
        id: 2,
        hash: UInt160::from_bytes(&[0x22; 20]).unwrap(),
        ..Default::default()
    };
    let ghost = ContractState {
        id: 3,
        hash: UInt160::from_bytes(&[0x33; 20]).unwrap(),
        ..Default::default()
    };

    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        snapshot.clone(),
        None,
        ProtocolSettings::default(),
        TEST_MODE_GAS,
        None,
        test_services(),
    )
    .expect("engine");
    engine.put_contract_cache(caller.hash, caller.clone());
    engine.put_contract_cache(callee.hash, callee.clone());
    engine
        .load_script(vec![OpCode::RET.byte()], CallFlags::ALL, Some(caller.hash))
        .expect("caller");

    let callee_snapshot = Arc::new(snapshot.clone_cache());
    engine
        .load_script_with_state(vec![OpCode::RET.byte()], -1, 0, move |state| {
            state.script_hash = Some(callee.hash);
            state.calling_script_hash = Some(caller.hash);
            state.snapshot_cache = Some(callee_snapshot.clone());
            state.is_dynamic_call = true;
        })
        .expect("callee");

    // Simulate uncommitted callee mutations/queries before unwinding an exception.
    engine.put_contract_cache(ghost.hash, ghost.clone());
    engine.cache_contract_query_result(ghost.hash, Some(vec![0xAA]));
    engine.native_blocked_accounts.insert(ghost.hash, true);
    engine
        .native_fee_whitelist
        .entry((callee.hash, 0))
        .or_default()
        .insert("foo".to_string(), Some(10));

    let callee_ctx = engine.current_context().cloned().expect("callee context");
    let mut temp_vm = neo_vm::ExecutionEngine::new(None);
    let caller_script = neo_vm::Script::new(vec![OpCode::RET.byte()], false).expect("script");
    temp_vm
        .load_script(caller_script, -1, 0)
        .expect("caller vm");
    temp_vm.set_uncaught_exception(Some(StackItem::from_byte_string(b"boom".to_vec())));

    InteropHost::on_context_unloaded(&mut engine, &mut temp_vm, &callee_ctx)
        .expect("unwind callee cleanly");

    assert!(!engine.contracts.contains_key(&ghost.hash));
    assert!(engine.contract_query_results.is_empty());
    assert!(engine.native_fee_whitelist.is_empty());
    assert!(engine.native_blocked_accounts.is_empty());
}
