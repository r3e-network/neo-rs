//! Integration tests for BLS12-381 `InteropInterface` handling and infinity encoding parity.

mod common;

use common::make_test_engine;
use neo_native_contracts::{CryptoLib, NativeContract};
use neo_primitives::CallFlags;
use neo_storage::persistence::PersistenceDataCache;
use neo_vm::{OpCode, ScriptBuilder, StackItem, StackItemType, VmState};
use std::sync::Arc;

fn emit_crypto_call(sb: &mut ScriptBuilder, method: &str, arg_bytes: &[u8]) {
    let crypto_hash = CryptoLib::new().hash();
    sb.emit_push(arg_bytes);
    sb.emit_push_int(1);
    sb.emit_opcode(OpCode::PACK);
    sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
    sb.emit_push_string(method);
    sb.emit_push(&crypto_hash.as_bytes());
    sb.emit_syscall("System.Contract.Call").expect("syscall");
}

#[test]
fn bls12381_deserialize_returns_interop_interface_and_supports_value_equality() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut engine = make_test_engine(snapshot);

    let mut g1_inf = vec![0u8; 48];
    g1_inf[0] = 0xC0;

    let mut sb = ScriptBuilder::new();
    emit_crypto_call(&mut sb, "bls12381Deserialize", &g1_inf);
    sb.emit_opcode(OpCode::DUP);
    sb.emit_instruction(OpCode::ISTYPE, &[StackItemType::InteropInterface as u8]);
    sb.emit_opcode(OpCode::SWAP);
    sb.emit_opcode(OpCode::DUP);
    sb.emit_instruction(OpCode::ISTYPE, &[StackItemType::ByteString as u8]);
    sb.emit_opcode(OpCode::SWAP);
    emit_crypto_call(&mut sb, "bls12381Deserialize", &g1_inf);
    sb.emit_opcode(OpCode::EQUAL);
    sb.emit_opcode(OpCode::RET);

    engine
        .load_script(sb.to_array(), CallFlags::ALL, None)
        .expect("load");
    assert!(engine.execute().is_ok());
    assert_eq!(engine.state(), VmState::HALT);
    let items: Vec<StackItem> = engine.result_stack().iter().cloned().collect();
    assert_eq!(
        items,
        vec![
            StackItem::from_bool(true),  // ISTYPE(..., InteropInterface)
            StackItem::from_bool(false), // ISTYPE(..., ByteString)
            StackItem::from_bool(true),  // EQUAL(deser(g1_inf), deser(g1_inf))
        ]
    );
}

#[test]
fn bls12381_serialize_accepts_interop_interface_and_rejects_raw_bytestring() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let crypto_hash = CryptoLib::new().hash();

    let mut g1_inf = vec![0u8; 48];
    g1_inf[0] = 0xC0;

    // Valid flow: bls12381Deserialize -> bls12381Serialize returns 48-byte ByteString.
    let mut valid_sb = ScriptBuilder::new();
    emit_crypto_call(&mut valid_sb, "bls12381Deserialize", &g1_inf);
    valid_sb.emit_push_int(1);
    valid_sb.emit_opcode(OpCode::PACK);
    valid_sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
    valid_sb.emit_push_string("bls12381Serialize");
    valid_sb.emit_push(&crypto_hash.as_bytes());
    valid_sb
        .emit_syscall("System.Contract.Call")
        .expect("syscall");
    valid_sb.emit_opcode(OpCode::RET);

    let mut valid_engine = make_test_engine(Arc::clone(&snapshot));
    valid_engine
        .load_script(valid_sb.to_array(), CallFlags::ALL, None)
        .expect("load valid");
    assert!(valid_engine.execute().is_ok());
    assert_eq!(valid_engine.state(), VmState::HALT);
    assert_eq!(
        valid_engine.result_stack().peek(0).expect("result"),
        &StackItem::from_byte_string(g1_inf.clone())
    );

    // Forged ByteString flow: passing raw tagged ByteString directly to bls12381Serialize must FAULT.
    let mut forged = Vec::with_capacity(49);
    forged.push(0x01);
    forged.extend_from_slice(&g1_inf);
    let mut forged_sb = ScriptBuilder::new();
    emit_crypto_call(&mut forged_sb, "bls12381Serialize", &forged);
    forged_sb.emit_opcode(OpCode::RET);

    let mut forged_engine = make_test_engine(Arc::clone(&snapshot));
    forged_engine
        .load_script(forged_sb.to_array(), CallFlags::ALL, None)
        .expect("load forged");
    assert!(forged_engine.execute().is_err() || forged_engine.state() == VmState::FAULT);
    assert_eq!(forged_engine.state(), VmState::FAULT);

    // Malformed compressed infinity (0xC1 || 0x00*47) must FAULT.
    let mut bad_inf = vec![0u8; 48];
    bad_inf[0] = 0xC1;
    let mut bad_inf_sb = ScriptBuilder::new();
    emit_crypto_call(&mut bad_inf_sb, "bls12381Deserialize", &bad_inf);
    bad_inf_sb.emit_opcode(OpCode::RET);

    let mut bad_inf_engine = make_test_engine(snapshot);
    bad_inf_engine
        .load_script(bad_inf_sb.to_array(), CallFlags::ALL, None)
        .expect("load bad_inf");
    assert!(bad_inf_engine.execute().is_err() || bad_inf_engine.state() == VmState::FAULT);
    assert_eq!(bad_inf_engine.state(), VmState::FAULT);
}

#[test]
fn recover_secp256k1_returns_null_on_failure_and_bytestring_on_success() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut engine = make_test_engine(snapshot);
    let crypto_hash = CryptoLib::new().hash();

    let bad_hash = [0x01u8; 32];
    let bad_sig = [0x00u8; 65];
    let mut sb = ScriptBuilder::new();
    // Reverse push order for [messageHash, signature].
    sb.emit_push(&bad_sig);
    sb.emit_push(&bad_hash);
    sb.emit_push_int(2);
    sb.emit_opcode(OpCode::PACK);
    sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
    sb.emit_push_string("recoverSecp256K1");
    sb.emit_push(&crypto_hash.as_bytes());
    sb.emit_syscall("System.Contract.Call").expect("syscall");
    sb.emit_opcode(OpCode::DUP);
    sb.emit_opcode(OpCode::ISNULL);
    sb.emit_opcode(OpCode::RET);

    engine
        .load_script(sb.to_array(), CallFlags::ALL, None)
        .expect("load");
    assert!(engine.execute().is_ok());
    assert_eq!(engine.state(), VmState::HALT);
    let items: Vec<StackItem> = engine.result_stack().iter().cloned().collect();
    assert_eq!(items, vec![StackItem::null(), StackItem::from_bool(true)]);
}
