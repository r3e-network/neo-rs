#![allow(dead_code, unused_imports)]

use super::*;
use neo_vm::{
    ExecutionEngine, ExecutionEngineLimits, InterpreterSemantics, OpCode, Script, StackValue,
    SyscallProvider, VmState, interpret_with_stack_and_syscalls,
};

#[test]
fn zero_shift_matches_canonical_and_preserves_pre_gorgon_types() {
    let valid_inputs = [(
        vec![OpCode::PUSHDATA1.byte(), 1, 1],
        StackValue::ByteString(vec![1]),
        StackValue::Integer(1),
    )];

    for opcode in [OpCode::SHL, OpCode::SHR] {
        for (prefix, pre_gorgon_value, post_gorgon_value) in &valid_inputs {
            let mut script = prefix.clone();
            script.extend([OpCode::PUSH0.byte(), opcode.byte(), OpCode::RET.byte()]);

            let (state, stack) = assert_engines_match(&script, true);
            assert_eq!(state, VmState::Halt);
            assert_eq!(stack, vec![pre_gorgon_value.clone()]);

            let (state, stack) = assert_engines_match(&script, false);
            assert_eq!(state, VmState::Halt);
            assert_eq!(stack, vec![post_gorgon_value.clone()]);
        }

        // Pre-Gorgon returns before GetInteger(), preserving Buffer; post-Gorgon
        // faults with InvalidCastException (verified against live C# seed1.neo.org).
        let buf_script = vec![
            OpCode::PUSH1.byte(),
            OpCode::NEWBUFFER.byte(),
            OpCode::PUSH0.byte(),
            opcode.byte(),
            OpCode::RET.byte(),
        ];
        let (state, stack) = assert_engines_match(&buf_script, true);
        assert_eq!(state, VmState::Halt);
        assert_eq!(stack, vec![StackValue::Buffer(vec![0])]);

        let (state, _) = assert_engines_match(&buf_script, false);
        assert_eq!(state, VmState::Fault);
    }
}

#[test]
fn haskey_max_item_size_boundary_matches_canonical_for_every_collection() {
    let collections = [
        vec![OpCode::PUSHDATA1.byte(), 1, 0xaa],
        vec![OpCode::PUSH1.byte(), OpCode::NEWBUFFER.byte()],
        vec![OpCode::PUSH1.byte(), OpCode::NEWARRAY.byte()],
        vec![OpCode::PUSH1.byte(), OpCode::NEWSTRUCT.byte()],
    ];

    for prefix in collections {
        let mut boundary = prefix.clone();
        boundary.extend(push_i32(neo_vm::MAX_ITEM_SIZE as i32));
        boundary.extend([OpCode::HASKEY.byte(), OpCode::RET.byte()]);

        let (state, stack) = assert_engines_match(&boundary, true);
        assert_eq!(state, VmState::Halt);
        assert_eq!(stack, vec![StackValue::Boolean(false)]);
        assert_eq!(assert_engines_match(&boundary, false).0, VmState::Fault);

        let mut in_bounds = prefix;
        in_bounds.extend([
            OpCode::PUSH0.byte(),
            OpCode::HASKEY.byte(),
            OpCode::RET.byte(),
        ]);
        for pre_gorgon in [true, false] {
            let (state, stack) = assert_engines_match(&in_bounds, pre_gorgon);
            assert_eq!(state, VmState::Halt);
            assert_eq!(stack, vec![StackValue::Boolean(true)]);
        }
    }
}

#[test]
fn haskey_out_of_i32_range_faults_across_engines() {
    let collections = [
        vec![OpCode::PUSHDATA1.byte(), 1, 0xaa],
        vec![OpCode::PUSH1.byte(), OpCode::NEWBUFFER.byte()],
        vec![OpCode::PUSH1.byte(), OpCode::NEWARRAY.byte()],
        vec![OpCode::PUSH1.byte(), OpCode::NEWSTRUCT.byte()],
    ];

    for prefix in collections {
        let mut script = prefix;
        script.push(OpCode::PUSHINT64.byte());
        script.extend((i32::MAX as i64 + 1).to_le_bytes());
        script.extend([OpCode::HASKEY.byte(), OpCode::RET.byte()]);

        for pre_gorgon in [true, false] {
            assert_eq!(assert_engines_match(&script, pre_gorgon).0, VmState::Fault);
        }
    }
}

#[test]
fn interpreter_pickitem_setitem_and_bool_match_canonical_vm() {
    // 1. PICKITEM on Array with Null faults, while ByteString([1]) picks element 1.
    let mut null_pick = Vec::new();
    null_pick.extend([OpCode::PUSH2.byte(), OpCode::NEWARRAY.byte()]);
    null_pick.extend([
        OpCode::PUSHNULL.byte(),
        OpCode::PICKITEM.byte(),
        OpCode::RET.byte(),
    ]);
    assert_eq!(assert_engines_match(&null_pick, false).0, VmState::Fault);

    let mut bs_pick = Vec::new();
    bs_pick.extend([
        OpCode::PUSH4.byte(),
        OpCode::PUSH7.byte(),
        OpCode::PUSH2.byte(),
        OpCode::PACK.byte(),
    ]);
    bs_pick.extend([
        OpCode::PUSHDATA1.byte(),
        1,
        1,
        OpCode::PICKITEM.byte(),
        OpCode::RET.byte(),
    ]);
    // PACK packs top-first: [PUSH4, PUSH7] -> Array[7, 4], index 1 -> 4
    let (state, stack) = assert_engines_match(&bs_pick, false);
    assert_eq!(state, VmState::Halt);
    assert_eq!(stack, vec![StackValue::Integer(4)]);

    // 2. SETITEM on Buffer with Boolean(true) and empty ByteString, and TRY/CATCH out-of-range.
    let mut buf_set = Vec::new();
    buf_set.extend([OpCode::PUSH2.byte(), OpCode::NEWBUFFER.byte()]);
    buf_set.extend([
        OpCode::DUP.byte(),
        OpCode::PUSH0.byte(),
        OpCode::PUSHT.byte(),
        OpCode::SETITEM.byte(),
    ]);
    buf_set.extend([
        OpCode::DUP.byte(),
        OpCode::PUSH1.byte(),
        OpCode::PUSHDATA1.byte(),
        0,
        OpCode::SETITEM.byte(),
    ]);
    buf_set.extend([OpCode::RET.byte()]);
    let (state, stack) = assert_engines_match(&buf_set, false);
    assert_eq!(state, VmState::Halt);
    assert_eq!(stack, vec![StackValue::Buffer(vec![1, 0])]);

    // TRY (catch_offset = +11, finally = 0):
    //   TRY [0..3]
    //   PUSH1 [3], NEWBUFFER [4], PUSH5 [5], PUSH1 [6], SETITEM [7], DROP [8], ENDTRY +3 [9..11]
    //   catch [11]: DROP [11], PUSH9 [12], ENDTRY +2 [13..15]
    //   RET [15]
    let try_set = vec![
        OpCode::TRY.byte(),
        8, // catch at ip 0 + 8 = 8
        0,
        OpCode::PUSH1.byte(),     // 3
        OpCode::NEWBUFFER.byte(), // 4
        OpCode::PUSH5.byte(),     // 5
        OpCode::PUSH1.byte(),     // 6
        OpCode::SETITEM.byte(),   // 7 -> throws into catch @ 8
        OpCode::DROP.byte(),      // 8 (catch target: drop exception)
        OpCode::PUSH9.byte(),     // 9
        OpCode::ENDTRY.byte(),    // 10
        2,                        // 10 + 2 = 12
        OpCode::RET.byte(),       // 12
    ];
    let (state, stack) = assert_engines_match(&try_set, false);
    assert_eq!(state, VmState::Halt);
    assert_eq!(stack, vec![StackValue::Integer(9)]);

    // 3. BOOLAND / BOOLOR on 33-byte ByteString must fault on both engines.
    for op in [OpCode::BOOLAND, OpCode::BOOLOR] {
        let mut script = vec![OpCode::PUSHDATA1.byte(), 33];
        script.extend([0u8; 33]);
        script.push(OpCode::PUSHT.byte());
        script.push(op.byte());
        script.push(OpCode::RET.byte());
        assert_eq!(assert_engines_match(&script, false).0, VmState::Fault);
    }
}

#[test]
fn interpreter_matches_canonical_across_round15_divergences() {
    use neo_vm::StackItemType;

    // 1. #4: JMPEQ/JMPNE coercions & Null/Array faults + JMPGT..JMPLE Null faults.
    let jmpeq_coerced = vec![
        OpCode::PUSH0.byte(),
        OpCode::PUSHDATA1.byte(),
        0,
        OpCode::JMPEQ.byte(),
        4,
        OpCode::PUSH0.byte(),
        OpCode::RET.byte(),
        OpCode::PUSH1.byte(),
        OpCode::RET.byte(),
    ];
    let (state, stack) = assert_engines_match(&jmpeq_coerced, false);
    assert_eq!(state, VmState::Halt);
    assert_eq!(stack, vec![StackValue::Integer(1)]);

    let jmpne_bool_int = vec![
        OpCode::PUSHT.byte(),
        OpCode::PUSH1.byte(),
        OpCode::JMPNE.byte(),
        4,
        OpCode::PUSH2.byte(),
        OpCode::RET.byte(),
        OpCode::PUSH9.byte(),
        OpCode::RET.byte(),
    ];
    let (state, stack) = assert_engines_match(&jmpne_bool_int, false);
    assert_eq!(state, VmState::Halt);
    assert_eq!(stack, vec![StackValue::Integer(2)]);

    for op in [
        OpCode::JMPEQ,
        OpCode::JMPNE,
        OpCode::JMPGT,
        OpCode::JMPGE,
        OpCode::JMPLT,
        OpCode::JMPLE,
    ] {
        let null_jmp = vec![
            OpCode::PUSHNULL.byte(),
            OpCode::PUSH0.byte(),
            op.byte(),
            3,
            OpCode::RET.byte(),
        ];
        assert_eq!(assert_engines_match(&null_jmp, false).0, VmState::Fault);
    }

    // 2. #5: PACKMAP duplicate key deduplication + invalid/oversized key fault.
    let packmap_dup = vec![
        OpCode::PUSH9.byte(), // v2 = 9 (second pair popped -> overwrites v1 -> 9)
        OpCode::PUSH1.byte(), // k2 = 1
        OpCode::PUSH2.byte(), // v1 = 2
        OpCode::PUSH1.byte(), // k1 = 1
        OpCode::PUSH2.byte(), // count = 2
        OpCode::PACKMAP.byte(),
        OpCode::DUP.byte(),
        OpCode::SIZE.byte(),
        OpCode::SWAP.byte(),
        OpCode::PUSH1.byte(),
        OpCode::PICKITEM.byte(),
        OpCode::RET.byte(),
    ];
    let (state, stack) = assert_engines_match(&packmap_dup, false);
    assert_eq!(state, VmState::Halt);
    assert_eq!(stack, vec![StackValue::Integer(1), StackValue::Integer(9)]);

    let packmap_bad_key = vec![
        OpCode::PUSH1.byte(),    // value
        OpCode::PUSHNULL.byte(), // invalid key
        OpCode::PUSH1.byte(),    // count
        OpCode::PACKMAP.byte(),
        OpCode::RET.byte(),
    ];
    assert_eq!(
        assert_engines_match(&packmap_bad_key, false).0,
        VmState::Fault
    );

    let mut packmap_long_key = vec![OpCode::PUSH1.byte(), OpCode::PUSHDATA1.byte(), 65];
    packmap_long_key.extend([0x41u8; 65]);
    packmap_long_key.extend([
        OpCode::PUSH1.byte(),
        OpCode::PACKMAP.byte(),
        OpCode::RET.byte(),
    ]);
    assert_eq!(
        assert_engines_match(&packmap_long_key, false).0,
        VmState::Fault
    );

    // 3. #6: CLEARITEMS(Buffer) and POPITEM(Map/Buffer) fault.
    let clear_buf = vec![
        OpCode::PUSH1.byte(),
        OpCode::NEWBUFFER.byte(),
        OpCode::CLEARITEMS.byte(),
        OpCode::RET.byte(),
    ];
    assert_eq!(assert_engines_match(&clear_buf, false).0, VmState::Fault);

    let pop_buf = vec![
        OpCode::PUSH1.byte(),
        OpCode::NEWBUFFER.byte(),
        OpCode::POPITEM.byte(),
        OpCode::RET.byte(),
    ];
    assert_eq!(assert_engines_match(&pop_buf, false).0, VmState::Fault);

    let pop_map = vec![
        OpCode::NEWMAP.byte(),
        OpCode::DUP.byte(),
        OpCode::PUSH1.byte(),
        OpCode::PUSH2.byte(),
        OpCode::SETITEM.byte(),
        OpCode::POPITEM.byte(),
        OpCode::RET.byte(),
    ];
    assert_eq!(assert_engines_match(&pop_map, false).0, VmState::Fault);

    // 4. #7: CONVERT Pointer, Buffer identity, and >32B ByteString -> Boolean fault.
    let conv_null_ptr = vec![
        OpCode::PUSHNULL.byte(),
        OpCode::CONVERT.byte(),
        StackItemType::Pointer as u8,
        OpCode::ISNULL.byte(),
        OpCode::RET.byte(),
    ];
    let (state, stack) = assert_engines_match(&conv_null_ptr, false);
    assert_eq!(state, VmState::Halt);
    assert_eq!(stack, vec![StackValue::Boolean(true)]);

    let conv_ptr = vec![
        OpCode::PUSHA.byte(),
        6,
        0,
        0,
        0,
        OpCode::CONVERT.byte(),
        StackItemType::Pointer as u8,
        OpCode::ISTYPE.byte(),
        StackItemType::Pointer as u8,
        OpCode::RET.byte(),
    ];
    let (state, stack) = assert_engines_match(&conv_ptr, false);
    assert_eq!(state, VmState::Halt);
    assert_eq!(stack, vec![StackValue::Boolean(true)]);

    let conv_buf_id = vec![
        OpCode::PUSH1.byte(),
        OpCode::NEWBUFFER.byte(),
        OpCode::DUP.byte(),
        OpCode::CONVERT.byte(),
        StackItemType::Buffer as u8,
        OpCode::EQUAL.byte(),
        OpCode::RET.byte(),
    ];
    let (state, stack) = assert_engines_match(&conv_buf_id, false);
    assert_eq!(state, VmState::Halt);
    assert_eq!(stack, vec![StackValue::Boolean(true)]);

    let mut conv_big_bs_bool = vec![OpCode::PUSHDATA1.byte(), 33];
    conv_big_bs_bool.extend([1u8; 33]);
    conv_big_bs_bool.extend([
        OpCode::CONVERT.byte(),
        StackItemType::Boolean as u8,
        OpCode::RET.byte(),
    ]);
    assert_eq!(
        assert_engines_match(&conv_big_bs_bool, false).0,
        VmState::Fault
    );

    // 5. #8: JMPIF(>32B ByteString) faults; NEWBUFFER(Buffer) faults.
    let mut jmpif_big = vec![OpCode::PUSHDATA1.byte(), 33];
    jmpif_big.extend([1u8; 33]);
    jmpif_big.extend([OpCode::JMPIF.byte(), 3, OpCode::RET.byte()]);
    assert_eq!(assert_engines_match(&jmpif_big, false).0, VmState::Fault);

    let newbuf_buf = vec![
        OpCode::PUSH1.byte(),
        OpCode::NEWBUFFER.byte(),
        OpCode::NEWBUFFER.byte(),
        OpCode::RET.byte(),
    ];
    assert_eq!(assert_engines_match(&newbuf_buf, false).0, VmState::Fault);

    // 6. #9: ASSERTMSG(true, invalid UTF-8) faults; ABORTMSG(Null) faults.
    let assert_bad_utf8 = vec![
        OpCode::PUSHT.byte(),
        OpCode::PUSHDATA1.byte(),
        2,
        0xff,
        0xfe,
        OpCode::ASSERTMSG.byte(),
        OpCode::RET.byte(),
    ];
    assert_eq!(
        assert_engines_match(&assert_bad_utf8, false).0,
        VmState::Fault
    );

    let abort_null = vec![OpCode::PUSHNULL.byte(), OpCode::ABORTMSG.byte()];
    assert_eq!(assert_engines_match(&abort_null, false).0, VmState::Fault);

    // 7. #2 & #10: NEWARRAY_T(Boolean) -> [false, false]; NEWARRAY_T(0xFF) faults; PUSHDATA4 > MAX_ITEM_SIZE faults.
    let newarray_bool = vec![
        OpCode::PUSH2.byte(),
        OpCode::NEWARRAY_T.byte(),
        StackItemType::Boolean as u8,
        OpCode::RET.byte(),
    ];
    let (state, stack) = assert_engines_match(&newarray_bool, false);
    assert_eq!(state, VmState::Halt);
    assert_eq!(
        stack,
        vec![StackValue::Array(vec![
            StackValue::Boolean(false),
            StackValue::Boolean(false)
        ])]
    );

    let newarray_bad_tag = vec![
        OpCode::PUSH1.byte(),
        OpCode::NEWARRAY_T.byte(),
        0xff,
        OpCode::RET.byte(),
    ];
    assert_eq!(
        assert_engines_match(&newarray_bad_tag, false).0,
        VmState::Fault
    );

    let mut oversized_pushdata4 = vec![OpCode::PUSHDATA4.byte()];
    let over_len = (neo_vm::MAX_ITEM_SIZE as u32) + 1;
    oversized_pushdata4.extend(over_len.to_le_bytes());
    oversized_pushdata4.extend(vec![0u8; over_len as usize]);
    oversized_pushdata4.push(OpCode::RET.byte());
    assert_eq!(
        assert_engines_match(&oversized_pushdata4, false).0,
        VmState::Fault
    );
}

#[test]
fn interpreter_matches_canonical_across_round16_exception_and_alias_fixes() {
    // 1. #3 Nested CALL/RET preserves consumed collection mutations in caller locals.
    // main:
    //   INITSLOT 1, 0     [0x57, 0x01, 0x00]
    //   NEWARRAY0         [0xc2]
    //   STLOC0            [0x70]
    //   LDLOC0            [0x68]
    //   CALL(+4 -> +7)    [0x34, 0x04]
    //   LDLOC0            [0x68]
    //   SIZE              [0xca]
    //   RET               [0x40]
    // f1 (ip=9): consumes arg0 after mutating & calling helper f2
    //   INITSLOT 0, 1     [0x57, 0x00, 0x01] -> stack empty, arg0 holds arr
    //   LDARG0            [0x78]
    //   PUSH7             [0x17]
    //   APPEND            [0xc8]
    //   CALL(+3 -> helper)[0x34, 0x03]
    //   RET               [0x40]
    // f2 (helper, ip=17):
    //   PUSH9, DROP, RET  [0x19, 0x45, 0x40]
    // Exact byte offsets:
    // 0: INITSLOT 1,0 (3B)
    // 3: NEWARRAY0 (1B)
    // 4: STLOC0 (1B)
    // 5: LDLOC0 (1B)
    // 6: CALL +5 -> 11 (2B)
    // 8: LDLOC0 (1B)
    // 9: SIZE (1B)
    // 10: RET (1B)
    // 11: f1 (consumes arg0 after mutating & calling helper f2)
    // 20: f2 (helper)
    let script_nested_call = vec![
        OpCode::INITSLOT.byte(),
        1,
        0,
        OpCode::NEWARRAY0.byte(),
        OpCode::STLOC0.byte(),
        OpCode::LDLOC0.byte(),
        OpCode::CALL.byte(),
        5, // 6 + 5 = 11
        OpCode::LDLOC0.byte(),
        OpCode::SIZE.byte(),
        OpCode::RET.byte(),
        // 11: f1
        OpCode::INITSLOT.byte(),
        0,
        1,
        OpCode::LDARG0.byte(),
        OpCode::PUSH7.byte(),
        OpCode::APPEND.byte(),
        OpCode::CALL.byte(),
        3, // 17 + 3 = 20
        OpCode::RET.byte(),
        // 20: f2
        OpCode::PUSH9.byte(),
        OpCode::DROP.byte(),
        OpCode::RET.byte(),
    ];
    let (state, stack) = assert_engines_match(&script_nested_call, false);
    assert_eq!(state, VmState::Halt);
    assert_eq!(stack, vec![StackValue::Integer(1)]);

    // 1b. #3 Multi-hop stack forwarding: frame0 local0 -> frame1 stack -> frame2 mutates & consumes -> returns to frame1 -> returns to frame0.
    // 0: INITSLOT 1,0 (3B)
    // 3: NEWARRAY0 (1B)
    // 4: STLOC0 (1B)
    // 5: LDLOC0 (1B)
    // 6: CALL +5 -> 11 (2B)
    // 8: LDLOC0 (1B)
    // 9: SIZE (1B)
    // 10: RET (1B)
    // 11: f1 (no slots, forwards top of stack to f2): CALL +3 -> 14 (2B), RET (1B)
    // 14: f2 (no slots): PUSH5, APPEND, RET
    let script_multi_hop = vec![
        OpCode::INITSLOT.byte(),
        1,
        0,
        OpCode::NEWARRAY0.byte(),
        OpCode::STLOC0.byte(),
        OpCode::LDLOC0.byte(),
        OpCode::CALL.byte(),
        5, // 6 + 5 = 11
        OpCode::LDLOC0.byte(),
        OpCode::SIZE.byte(),
        OpCode::RET.byte(),
        // 11: f1
        OpCode::CALL.byte(),
        3, // 11 + 3 = 14
        OpCode::RET.byte(),
        // 14: f2
        OpCode::PUSH5.byte(),
        OpCode::APPEND.byte(),
        OpCode::RET.byte(),
    ];
    let (state, stack) = assert_engines_match(&script_multi_hop, false);
    assert_eq!(state, VmState::Halt);
    assert_eq!(stack, vec![StackValue::Integer(1)]);

    // 2. #4 Exception state machine parity:
    // 2a. THROW inside CATCH runs FINALLY and rethrows to outer CATCH!
    // 0: TRY(+20, 0)         [3B -> catch at 20]
    // 3: TRY(+7, +12)        [3B -> inner catch at 10, finally at 15]
    // 6: PUSHDATA1 "a", THROW [3B + 1B -> ip 10]
    // 10: DROP, PUSHDATA1 "b", THROW [1B + 3B + 1B -> ip 15]
    // 15: PUSH3, DROP, ENDFINALLY [1B + 1B + 1B -> ip 18]
    // 18: ENDTRY(+6 -> 24)   [2B -> ip 20]
    // 20: ENDTRY(+4 -> 24)   [2B (outer catch receives "b", leaves on stack!) -> ip 22]
    // 22: PUSH9, RET         [adjust offsets carefully below]
    let script_catch_throw_finally = vec![
        OpCode::TRY.byte(),
        20,
        0, // 0: outer catch = 20
        OpCode::TRY.byte(),
        7,
        12, // 3: inner catch = 10, finally = 15
        OpCode::PUSHDATA1.byte(),
        1,
        b'a',                 // 6
        OpCode::THROW.byte(), // 9
        // 10: inner catch
        OpCode::DROP.byte(),
        OpCode::PUSHDATA1.byte(),
        1,
        b'b',                 // 11
        OpCode::THROW.byte(), // 14
        // 15: inner finally
        OpCode::PUSH3.byte(),      // 15: leaves 3 on stack to prove finally ran
        OpCode::ENDFINALLY.byte(), // 16
        // 17..20 padding
        OpCode::NOP.byte(),
        OpCode::NOP.byte(),
        OpCode::NOP.byte(),
        // 20: outer catch (receives "b")
        OpCode::ENDTRY.byte(),
        2, // 20 + 2 = 22
        OpCode::RET.byte(),
    ];
    let (state, stack) = assert_engines_match(&script_catch_throw_finally, false);
    assert_eq!(state, VmState::Halt);
    assert_eq!(
        stack,
        vec![StackValue::Integer(3), StackValue::ByteString(vec![b'b'])]
    );

    // 2b. TRY(0, 0), ENDTRY empty, ENDTRY inside finally, ENDTRY OOB -> all FAULT cleanly
    for bad in [
        vec![OpCode::TRY.byte(), 0, 0, OpCode::RET.byte()],
        vec![OpCode::ENDTRY.byte(), 1, OpCode::RET.byte()],
        vec![
            OpCode::TRY.byte(),
            0,
            5, // finally at 5
            OpCode::ENDTRY.byte(),
            4, // -> 7
            OpCode::ENDTRY.byte(),
            2, // ENDTRY inside FINALLY must fault!
            OpCode::RET.byte(),
        ],
        vec![
            OpCode::TRY.byte(),
            4,
            0,
            OpCode::ENDTRY.byte(),
            (-10i8) as u8, // OOB negative
            OpCode::RET.byte(),
        ],
    ] {
        assert_eq!(assert_engines_match(&bad, false).0, VmState::Fault);
    }

    let oob_pos_endtry = vec![
        OpCode::TRY.byte(),
        4,
        0,
        OpCode::ENDTRY.byte(),
        50, // OOB positive (> script.len())
        OpCode::RET.byte(),
    ];
    assert_eq!(run_fast(&oob_pos_endtry, false).0, VmState::Fault);
    // Strict script validation (`strict_mode = true`) also rejects out-of-bounds ENDTRY.
    assert!(Script::new(oob_pos_endtry, true).is_err());

    // 2c. ENDTRY jumping to exact script.len() HALTs matching C#.
    let endtry_at_end = vec![
        OpCode::TRY.byte(),
        5,
        0,
        OpCode::PUSH1.byte(),
        OpCode::ENDTRY.byte(),
        2, // 4 + 2 = 6 == script.len()
    ];
    let (state, stack) = assert_engines_match(&endtry_at_end, false);
    assert_eq!(state, VmState::Halt);
    assert_eq!(stack, vec![StackValue::Integer(1)]);

    // 3. #5 PICKITEM type fault stays uncaught vs SETITEM oversized BigInteger is caught.
    let pick_null_in_try = vec![
        OpCode::TRY.byte(),
        7,
        0,
        OpCode::PUSHNULL.byte(),
        OpCode::PUSH0.byte(),
        OpCode::PICKITEM.byte(), // type fault -> NOT catchable!
        OpCode::ENDTRY.byte(),
        4,
        OpCode::DROP.byte(),
        OpCode::PUSH9.byte(),
        OpCode::ENDTRY.byte(),
        2,
        OpCode::RET.byte(),
    ];
    assert_eq!(
        assert_engines_match(&pick_null_in_try, false).0,
        VmState::Fault
    );

    // SETITEM on empty array with oversized BigInteger (1 << 80) -> catchable exception!
    let mut big_idx_bytes = vec![0u8; 11];
    big_idx_bytes[10] = 1;
    let mut setitem_big_idx_in_try = vec![OpCode::TRY.byte(), 21, 0];
    setitem_big_idx_in_try.extend([OpCode::NEWARRAY0.byte(), OpCode::PUSHDATA1.byte(), 11]);
    setitem_big_idx_in_try.extend(&big_idx_bytes);
    setitem_big_idx_in_try.extend([
        OpCode::PUSH1.byte(),
        OpCode::SETITEM.byte(),
        OpCode::ENDTRY.byte(),
        6, // 19 + 6 = 25 (RET)
        // 21: catch
        OpCode::DROP.byte(),
        OpCode::PUSH7.byte(),
        OpCode::ENDTRY.byte(),
        2, // 23 + 2 = 25 -> RET
        OpCode::RET.byte(),
    ]);
    let (state, stack) = assert_engines_match(&setitem_big_idx_in_try, false);
    assert_eq!(state, VmState::Halt);
    assert_eq!(stack, vec![StackValue::Integer(7)]);
}
