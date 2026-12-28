#![allow(dead_code, unused_imports)]

use super::super::*;
use super::*;
use crate::application_engine::ApplicationEngine;
use crate::native::native_contract::NativeContract;
use neo_primitives::{ContractParameterType, TriggerType, UInt160};
use neo_protocol::Hardfork;
use neo_protocol::ProtocolSettings;
use neo_storage::persistence::PersistenceDataCache;
use neo_vm::BinarySerializer;
use num_bigint::BigInt;
use std::collections::HashSet;
use std::sync::Arc;

#[test]
fn str_len_huyao_counts_codepoints() {
    let stdlib = create_stdlib();
    let mut settings = ProtocolSettings::default();
    // Huyao at height 1: the engine's persisting index over an empty
    // snapshot is 1, so the hardfork resolves through ProtocolSettings
    // without consulting the (empty) on-chain Policy table.
    settings.hardforks.insert(Hardfork::HfHuyao, 1);
    let engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        Arc::new(PersistenceDataCache::new(false)),
        None,
        settings,
        400_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("huyao engine");

    let read = |input: &str| {
        let result = stdlib
            .str_len(&engine, &[input.as_bytes().to_vec()])
            .unwrap();
        i32::from_le_bytes([result[0], result[1], result[2], result[3]])
    };

    // C# v3.11.2 `StrLen` since HF_Huyao: `str.EnumerateRunes().Count()`.
    assert_eq!(read("hello"), 5);
    // The flag is two regional-indicator codepoints, not one grapheme.
    assert_eq!(read("\u{1F1FA}\u{1F1F8}"), 2);
    // The decomposed character is two codepoints, not one grapheme.
    assert_eq!(read("a\u{0303}"), 2);
    // The emoji is a single codepoint on both paths.
    assert_eq!(read("\u{1F986}"), 1);
}

#[test]
fn atoi_itoa() {
    let stdlib = create_stdlib();

    // Test itoa
    let number = 12345i64.to_le_bytes().to_vec();
    let result = stdlib.itoa(&[number]).unwrap();
    let string = String::from_utf8(result).unwrap();
    assert_eq!(string, "12345");

    // Test atoi
    let string = "12345".as_bytes().to_vec();
    let result = stdlib.atoi(&[string]).unwrap();
    let number = BigInt::from_signed_bytes_le(&result);
    assert_eq!(number, BigInt::from(12345));

    // Test negative number
    let number = (-12345i64).to_le_bytes().to_vec();
    let result = stdlib.itoa(&[number]).unwrap();
    let string = String::from_utf8(result).unwrap();
    assert_eq!(string, "-12345");

    // Hex negative formatting/parsing parity with C#
    let number = (-1i64).to_le_bytes().to_vec();
    let base = 16i64.to_le_bytes().to_vec();
    let result = stdlib.itoa(&[number, base.clone()]).unwrap();
    let string = String::from_utf8(result).unwrap();
    assert_eq!(string, "f");

    let string = "ff".as_bytes().to_vec();
    let result = stdlib.atoi(&[string, base.clone()]).unwrap();
    let number = BigInt::from_signed_bytes_le(&result);
    assert_eq!(number, BigInt::from(-1));

    // Positive values with sign bit set should include a leading 0 nibble.
    let number = 255i64.to_le_bytes().to_vec();
    let result = stdlib.itoa(&[number, base]).unwrap();
    let string = String::from_utf8(result).unwrap();
    assert_eq!(string, "0ff");
}

#[test]
fn base64_encode_decode() {
    let stdlib = create_stdlib();

    let data = b"Hello, World!".to_vec();

    // Encode
    let encoded = stdlib.base64_encode(std::slice::from_ref(&data)).unwrap();
    let encoded_str = String::from_utf8(encoded.clone()).unwrap();
    assert_eq!(encoded_str, "SGVsbG8sIFdvcmxkIQ==");

    // Decode
    let decoded = stdlib.base64_decode(&[encoded]).unwrap();
    assert_eq!(decoded, data);
}

#[test]
fn json_serialize_deserialize() {
    let stdlib = create_stdlib();
    let mut engine = make_engine();

    let data = "test string".as_bytes().to_vec();

    // Serialize
    let serialized = stdlib
        .json_serialize(&engine, std::slice::from_ref(&data))
        .unwrap();
    let json_str = String::from_utf8(serialized.clone()).unwrap();
    assert!(json_str.contains("test string"));

    // Deserialize
    let deserialized = stdlib.json_deserialize(&mut engine, &[serialized]).unwrap();
    let decoded = BinarySerializer::deserialize(&deserialized, engine.execution_limits(), None)
        .expect("deserialize");
    assert_eq!(decoded.as_bytes().unwrap(), data);
}

#[test]
fn json_deserialize_accepts_input_over_max_input_length() {
    let stdlib = create_stdlib();
    let mut engine = make_engine();
    let data = "x".repeat(3_334);
    let json = format!("\"{data}\"").into_bytes();

    let deserialized = stdlib.json_deserialize(&mut engine, &[json]).unwrap();
    let decoded = BinarySerializer::deserialize(&deserialized, engine.execution_limits(), None)
        .expect("deserialize");
    assert_eq!(decoded.as_bytes().unwrap(), data.as_bytes());
}

#[test]
fn atoi_rejects_underscores_and_oversized_integers() {
    let stdlib = create_stdlib();
    assert!(stdlib.atoi(&[b"1_000".to_vec()]).is_err());
    assert!(
        stdlib
            .atoi(&[b"ff_ff".to_vec(), 16i64.to_le_bytes().to_vec()])
            .is_err()
    );
    // 2^255 requires 33 signed bytes in two's complement, exceeding the 32-byte VM bound.
    let overflow_val: BigInt = BigInt::from(1u8) << 255usize;
    assert!(
        stdlib
            .atoi(&[overflow_val.to_string().into_bytes()])
            .is_err()
    );
    let max_pos: BigInt = (BigInt::from(1u8) << 255usize) - 1u8;
    assert!(stdlib.atoi(&[max_pos.to_string().into_bytes()]).is_ok());
}

#[test]
fn json_deserialize_sets_stack_override_near_max_item_size() {
    let stdlib = create_stdlib();
    let mut engine = make_engine();
    // 131_066 chars + 2 quotes = 131_068 <= MAX_ITEM_SIZE (131_070), while BinarySerializer adds 6B.
    let s = "a".repeat(131_066);
    let json = format!("\"{s}\"").into_bytes();
    let item = stdlib
        .try_invoke_stack_items(
            &mut engine,
            "jsonDeserialize",
            &[neo_vm::StackItem::from_byte_string(json)],
            true,
        )
        .expect("jsonDeserialize must use direct StackItem dispatch")
        .expect("valid near-max string must not fail on framing bytes");
    assert_eq!(item.as_bytes().expect("bytes"), s.as_bytes());
}

#[test]
fn itoa_pads_odd_hex_high_nibble_and_atoi_matches_dotnet_whitespace_rules() {
    let stdlib = create_stdlib();
    for (num, expected_hex) in [(8i64, "08"), (15, "0f"), (2048, "0800")] {
        let hex = stdlib
            .itoa(&[
                BigInt::from(num).to_signed_bytes_le(),
                16i64.to_le_bytes().to_vec(),
            ])
            .expect("itoa hex");
        assert_eq!(String::from_utf8(hex).unwrap(), expected_hex);
        let parsed = stdlib
            .atoi(&[
                expected_hex.as_bytes().to_vec(),
                16i64.to_le_bytes().to_vec(),
            ])
            .expect("atoi roundtrip");
        assert_eq!(BigInt::from_signed_bytes_le(&parsed), BigInt::from(num));
    }

    // Both base 10 (AllowLeadingSign) and base 16 (AllowHexSpecifier) reject whitespace.
    assert!(
        stdlib.atoi(&[b" 42".to_vec()]).is_err(),
        "base-10 must reject leading whitespace"
    );
    assert!(
        stdlib.atoi(&[b"42 ".to_vec()]).is_err(),
        "base-10 must reject trailing whitespace"
    );
    assert!(
        stdlib
            .atoi(&[b" ff ".to_vec(), 16i64.to_le_bytes().to_vec()])
            .is_err(),
        "base-16 AllowHexSpecifier rejects surrounding whitespace"
    );
}

#[test]
fn call_native_forwards_dag_any_arg_to_json_serialize_and_allows_pointer_any_arg() {
    use crate::native::GasToken;
    use neo_primitives::{CallFlags, WitnessScope};
    use neo_protocol::payloads::{Signer, Transaction};
    use neo_vm::{OpCode, ScriptBuilder, VmState};

    let gas_hash = GasToken::new().hash();
    let stdlib_hash = StdLib::new().hash();
    let from = UInt160::from([0x51; 20]);
    let to = UInt160::from([0x52; 20]);

    let mut sb = ScriptBuilder::new();
    // Script calls:
    //   1) StdLib.jsonSerialize(b) where a = [1]; b = [a, a]
    //   2) GasToken.transfer(from, to, 0, pointer(0))
    // Both exercise `Contract.CallNative` with `ContractParameterType::Any`.
    sb.emit_push_int(1);
    sb.emit_push_int(1);
    sb.emit_opcode(OpCode::PACK); // a
    sb.emit_opcode(OpCode::DUP); // a, a
    sb.emit_push_int(2);
    sb.emit_opcode(OpCode::PACK); // b = [a, a]
    sb.emit_push_int(1);
    sb.emit_opcode(OpCode::PACK); // args = [b]
    sb.emit_push_int(CallFlags::ALL.bits() as i64);
    sb.emit_push_string("jsonSerialize");
    sb.emit_push_byte_array(&stdlib_hash.to_bytes());
    sb.emit_syscall("System.Contract.Call")
        .expect("call syscall");

    // Push a non-serializable Pointer onto stack as `Any` data to GasToken.transfer:
    sb.emit_instruction(OpCode::PUSHA, &0i32.to_le_bytes());
    sb.emit_push_int(0);
    sb.emit_push_byte_array(&to.to_bytes());
    sb.emit_push_byte_array(&from.to_bytes());
    sb.emit_push_int(4);
    sb.emit_opcode(OpCode::PACK); // args = [from, to, amount, pointer]
    sb.emit_push_int(CallFlags::ALL.bits() as i64);
    sb.emit_push_string("transfer");
    sb.emit_push_byte_array(&gas_hash.to_bytes());
    sb.emit_syscall("System.Contract.Call")
        .expect("call syscall");
    sb.emit_opcode(OpCode::RET);

    let mut tx = Transaction::new();
    tx.set_signers(vec![Signer::new(from, WitnessScope::GLOBAL)]);
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(tx)),
        Arc::new(PersistenceDataCache::new(false)),
        None,
        ProtocolSettings::default(),
        400_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine");
    engine
        .load_script(sb.to_array(), CallFlags::ALL, None)
        .expect("load script");
    engine.execute().expect("execute");
    assert_eq!(
        engine.state(),
        VmState::HALT,
        "{:?}",
        engine.fault_exception()
    );
    let transfer_ok = engine.result_stack().peek(0).expect("transfer result");
    assert!(transfer_ok.as_bool().expect("bool"));
    let json_item = engine.result_stack().peek(1).expect("jsonSerialize result");
    assert_eq!(
        json_item.as_bytes().expect("bytes"),
        b"[[1],[1]]",
        "StdLib.jsonSerialize must serialize DAG structures passed via CallNative"
    );
}

#[test]
fn call_native_marshals_typed_arguments_strictly_like_csharp() {
    use crate::native::{CryptoLib, GasToken};
    use neo_primitives::CallFlags;
    use neo_vm::{OpCode, ScriptBuilder, VmState};

    let stdlib_hash = StdLib::new().hash();
    let crypto_hash = CryptoLib::new().hash();
    let gas_hash = GasToken::new().hash();

    let run_call = |hash: UInt160, method: &str, emit_args: &dyn Fn(&mut ScriptBuilder)| {
        let mut sb = ScriptBuilder::new();
        emit_args(&mut sb);
        sb.emit_push_int(CallFlags::ALL.bits() as i64);
        sb.emit_push_string(method);
        sb.emit_push_byte_array(&hash.to_bytes());
        sb.emit_syscall("System.Contract.Call")
            .expect("call syscall");
        sb.emit_opcode(OpCode::RET);

        let mut engine = ApplicationEngine::new(
            TriggerType::Application,
            None,
            Arc::new(PersistenceDataCache::new(false)),
            None,
            ProtocolSettings::default(),
            400_000_000,
            None,
            crate::native::composition::default_native_services(),
        )
        .expect("engine");
        engine
            .load_script(sb.to_array(), CallFlags::ALL, None)
            .expect("load script");
        let state = engine.execute_allow_fault();
        (state, engine)
    };

    // 1. StdLib.itoa(Null, 10) -> FAULT
    let (state, _) = run_call(stdlib_hash, "itoa", &|sb| {
        sb.emit_push_int(10);
        sb.emit_opcode(OpCode::PUSHNULL);
        sb.emit_push_int(2);
        sb.emit_opcode(OpCode::PACK);
    });
    assert_eq!(state, VmState::FAULT);

    // 2. StdLib.itoa([], 10) -> FAULT
    let (state, _) = run_call(stdlib_hash, "itoa", &|sb| {
        sb.emit_push_int(10);
        sb.emit_opcode(OpCode::NEWARRAY0);
        sb.emit_push_int(2);
        sb.emit_opcode(OpCode::PACK);
    });
    assert_eq!(state, VmState::FAULT);

    // 3. StdLib.itoa(Buffer(1), 10) -> FAULT
    let (state, _) = run_call(stdlib_hash, "itoa", &|sb| {
        sb.emit_push_int(10);
        sb.emit_push_int(1);
        sb.emit_opcode(OpCode::NEWBUFFER);
        sb.emit_push_int(2);
        sb.emit_opcode(OpCode::PACK);
    });
    assert_eq!(state, VmState::FAULT);

    // 4. StdLib.itoa(ByteString([0xFF; 33]), 10) -> FAULT (> 32-byte Integer max)
    let (state, _) = run_call(stdlib_hash, "itoa", &|sb| {
        sb.emit_push_int(10);
        sb.emit_push_byte_array(&[0xFF; 33]);
        sb.emit_push_int(2);
        sb.emit_opcode(OpCode::PACK);
    });
    assert_eq!(state, VmState::FAULT);

    // 5. CryptoLib.sha256(Null) -> FAULT
    let (state, _) = run_call(crypto_hash, "sha256", &|sb| {
        sb.emit_opcode(OpCode::PUSHNULL);
        sb.emit_push_int(1);
        sb.emit_opcode(OpCode::PACK);
    });
    assert_eq!(state, VmState::FAULT);

    // 6. GasToken.balanceOf(b"bad") -> FAULT (invalid UInt160 length)
    let (state, _) = run_call(gas_hash, "balanceOf", &|sb| {
        sb.emit_push_byte_array(b"bad");
        sb.emit_push_int(1);
        sb.emit_opcode(OpCode::PACK);
    });
    assert_eq!(state, VmState::FAULT);

    // 7. Valid StdLib.itoa(42, 10) -> HALT with b"42"
    let (state, engine) = run_call(stdlib_hash, "itoa", &|sb| {
        sb.emit_push_int(10);
        sb.emit_push_int(42);
        sb.emit_push_int(2);
        sb.emit_opcode(OpCode::PACK);
    });
    assert_eq!(state, VmState::HALT, "{:?}", engine.fault_exception());
    assert_eq!(
        engine.result_stack().peek(0).unwrap().as_bytes().unwrap(),
        b"42"
    );
}

#[test]
fn treasury_payment_null_from_follows_huyao_hardfork_and_json_deserialize_bounds_items() {
    use crate::native::TreasuryContract;
    use neo_primitives::CallFlags;
    use neo_protocol::Hardfork;
    use neo_vm::{OpCode, ScriptBuilder, VmState};

    let treasury_hash = TreasuryContract::new().hash();
    let stdlib_hash = StdLib::new().hash();

    let run_with_settings = |settings: ProtocolSettings,
                             hash: UInt160,
                             method: &str,
                             emit_args: &dyn Fn(&mut ScriptBuilder)| {
        let mut sb = ScriptBuilder::new();
        emit_args(&mut sb);
        sb.emit_push_int(CallFlags::ALL.bits() as i64);
        sb.emit_push_string(method);
        sb.emit_push_byte_array(&hash.to_bytes());
        sb.emit_syscall("System.Contract.Call")
            .expect("call syscall");
        sb.emit_opcode(OpCode::RET);

        let genesis = crate::genesis::create_genesis_block(&settings);
        let mut engine = ApplicationEngine::new(
            TriggerType::Application,
            None,
            Arc::new(PersistenceDataCache::new(false)),
            Some(genesis),
            settings,
            400_000_000,
            None,
            crate::native::composition::default_native_services(),
        )
        .expect("engine");
        engine
            .load_script(sb.to_array(), CallFlags::ALL, None)
            .expect("load script");
        let state = engine.execute_allow_fault();
        (state, engine)
    };

    let emit_nep17_null_from = |sb: &mut ScriptBuilder| {
        // Parameters: (from = Null, amount = 1, data = Null)
        sb.emit_opcode(OpCode::PUSHNULL);
        sb.emit_push_int(1);
        sb.emit_opcode(OpCode::PUSHNULL);
        sb.emit_push_int(3);
        sb.emit_opcode(OpCode::PACK);
    };
    let emit_nep11_null_from = |sb: &mut ScriptBuilder| {
        // Parameters: (from = Null, amount = 1, tokenId = b"token", data = Null)
        sb.emit_opcode(OpCode::PUSHNULL);
        sb.emit_push_byte_array(b"token");
        sb.emit_push_int(1);
        sb.emit_opcode(OpCode::PUSHNULL);
        sb.emit_push_int(4);
        sb.emit_opcode(OpCode::PACK);
    };
    let emit_nep11_null_token_id = |sb: &mut ScriptBuilder| {
        // Parameters: (from = Null, amount = 1, tokenId = Null, data = Null)
        sb.emit_opcode(OpCode::PUSHNULL);
        sb.emit_opcode(OpCode::PUSHNULL);
        sb.emit_push_int(1);
        sb.emit_opcode(OpCode::PUSHNULL);
        sb.emit_push_int(4);
        sb.emit_opcode(OpCode::PACK);
    };

    // Pre-Huyao (with Faun active): Treasury rejects null `from` on both payment handlers.
    let mut pre_huyao = ProtocolSettings::default();
    pre_huyao.hardforks.insert(Hardfork::HfFaun, 0);
    pre_huyao.hardforks.remove(&Hardfork::HfHuyao);

    let (state, _) = run_with_settings(
        pre_huyao.clone(),
        treasury_hash,
        "onNEP17Payment",
        &emit_nep17_null_from,
    );
    assert_eq!(state, VmState::FAULT);

    let (state, _) = run_with_settings(
        pre_huyao,
        treasury_hash,
        "onNEP11Payment",
        &emit_nep11_null_from,
    );
    assert_eq!(state, VmState::FAULT);

    // Post-Huyao: Treasury allows null `from` for both NEP-17 and NEP-11, while `tokenId` stays non-null.
    let mut post_huyao = ProtocolSettings::default();
    post_huyao.hardforks.insert(Hardfork::HfFaun, 0);
    post_huyao.hardforks.insert(Hardfork::HfHuyao, 0);

    let (state, engine) = run_with_settings(
        post_huyao.clone(),
        treasury_hash,
        "onNEP17Payment",
        &emit_nep17_null_from,
    );
    assert_eq!(state, VmState::HALT, "{:?}", engine.fault_exception());

    let (state, engine) = run_with_settings(
        post_huyao.clone(),
        treasury_hash,
        "onNEP11Payment",
        &emit_nep11_null_from,
    );
    assert_eq!(state, VmState::HALT, "{:?}", engine.fault_exception());

    let (state, _) = run_with_settings(
        post_huyao.clone(),
        treasury_hash,
        "onNEP11Payment",
        &emit_nep11_null_token_id,
    );
    assert_eq!(state, VmState::FAULT);

    // StdLib.jsonDeserialize aborts before allocating > max_stack_size items (default 2048).
    let oversized_json = format!(
        "[{}]",
        std::iter::repeat_n("1", 2049).collect::<Vec<_>>().join(",")
    );
    let (state, engine) = run_with_settings(post_huyao, stdlib_hash, "jsonDeserialize", &|sb| {
        sb.emit_push_byte_array(oversized_json.as_bytes());
        sb.emit_push_int(1);
        sb.emit_opcode(OpCode::PACK);
    });
    assert_eq!(state, VmState::FAULT);
    assert!(
        engine
            .fault_exception()
            .is_some_and(|msg| msg.to_ascii_lowercase().contains("maximum stack size")),
        "unexpected exception: {:?}",
        engine.fault_exception()
    );
}

#[test]
fn json_deserialize_respects_basilisk_hardfork_and_comments() {
    use neo_primitives::CallFlags;
    use neo_protocol::Hardfork;
    use neo_vm::{OpCode, ScriptBuilder, VmState};

    let stdlib_hash = StdLib::new().hash();
    let run_deserialize = |basilisk: bool, payload: &[u8]| {
        let mut settings = ProtocolSettings::default();
        if basilisk {
            settings.hardforks.insert(Hardfork::HfBasilisk, 0);
        } else {
            settings.hardforks.remove(&Hardfork::HfBasilisk);
        }
        let mut sb = ScriptBuilder::new();
        sb.emit_push_byte_array(payload);
        sb.emit_push_int(1);
        sb.emit_opcode(OpCode::PACK);
        sb.emit_push_int(CallFlags::ALL.bits() as i64);
        sb.emit_push_string("jsonDeserialize");
        sb.emit_push_byte_array(&stdlib_hash.to_bytes());
        sb.emit_syscall("System.Contract.Call").unwrap();
        sb.emit_opcode(OpCode::RET);

        let genesis = crate::genesis::create_genesis_block(&settings);
        let mut engine = ApplicationEngine::new(
            TriggerType::Application,
            None,
            Arc::new(PersistenceDataCache::new(false)),
            Some(genesis),
            settings,
            400_000_000,
            None,
            crate::native::composition::default_native_services(),
        )
        .unwrap();
        engine
            .load_script(sb.to_array(), CallFlags::ALL, None)
            .unwrap();
        let state = engine.execute_allow_fault();
        assert_eq!(state, VmState::HALT, "{:?}", engine.fault_exception());
        engine.result_stack().peek(0).unwrap().as_int().unwrap()
    };

    assert_eq!(
        run_deserialize(false, b"100000000000000000000000"),
        "99999999999999991611392"
            .parse::<num_bigint::BigInt>()
            .unwrap()
    );
    assert_eq!(
        run_deserialize(true, b"/* comment */ 100000000000000000000000"),
        "100000000000000000000000"
            .parse::<num_bigint::BigInt>()
            .unwrap()
    );
}

#[test]
fn base64_url_decode_replaces_invalid_utf8_like_csharp() {
    let stdlib = StdLib::new();
    // Base64URL("FF") -> "_w" -> 0xFF (invalid UTF-8, decoded via lossy U+FFFD replacement in C#).
    let decoded = stdlib
        .base64_url_decode(&[b"_w".to_vec()])
        .expect("base64_url_decode must not error on invalid UTF-8 bytes");
    assert_eq!(decoded, "\u{FFFD}".as_bytes());
}

#[test]
fn test_json_deser_buf() {
    use neo_vm::{ExecutionEngineLimits, StackItem, stack_item::Buffer};
    let mut json = b"[".to_vec();
    for i in 0..1_000 {
        if i > 0 {
            json.push(b',');
        }
        json.push(b'1');
    }
    json.push(b',');
    json.push(b'"');
    json.extend(std::iter::repeat_n(b'a', 129_000));
    json.push(b'"');
    json.push(b']');
    assert!(json.len() <= ExecutionEngineLimits::default().max_item_size as usize);

    let snapshot = std::sync::Arc::new(neo_storage::persistence::PersistenceDataCache::new(false));
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        snapshot,
        None,
        ProtocolSettings::default(),
        10_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine");
    let stdlib = StdLib::new();
    let arg = StackItem::Buffer(Buffer::new(json));
    let out = stdlib
        .try_invoke_stack_items(&mut engine, "jsonDeserialize", &[arg], true)
        .expect("fast path must handle Buffer")
        .expect("deserialize ok");
    assert!(matches!(out, StackItem::Array(_)));
}
