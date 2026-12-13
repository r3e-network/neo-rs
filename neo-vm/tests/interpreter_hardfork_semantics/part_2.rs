#![allow(dead_code, unused_imports)]

use super::*;
use neo_vm::{
    ExecutionEngine, ExecutionEngineLimits, InterpreterSemantics, OpCode, Script, StackValue,
    SyscallProvider, VmState, interpret_with_stack_and_syscalls,
};

#[test]
fn interpreter_matches_canonical_across_round17_parity_fixes() {
    // 1. Canonical zero for PUSHINT128(0) & PUSHINT256(0).
    let mut pushint128_eq = vec![OpCode::PUSHINT128.byte()];
    pushint128_eq.extend_from_slice(&[0u8; 16]);
    pushint128_eq.extend([
        OpCode::PUSH0.byte(),
        OpCode::EQUAL.byte(),
        OpCode::RET.byte(),
    ]);
    assert_eq!(
        assert_engines_match(&pushint128_eq, false),
        (VmState::Halt, vec![StackValue::Boolean(true)])
    );

    let mut pushint256_size = vec![OpCode::PUSHINT256.byte()];
    pushint256_size.extend_from_slice(&[0u8; 32]);
    pushint256_size.extend([OpCode::SIZE.byte(), OpCode::RET.byte()]);
    assert_eq!(
        assert_engines_match(&pushint256_size, false),
        (VmState::Halt, vec![StackValue::Integer(0)])
    );

    let mut pushint128_convert = vec![OpCode::PUSHINT128.byte()];
    pushint128_convert.extend_from_slice(&[0u8; 16]);
    pushint128_convert.extend([OpCode::CONVERT.byte(), 0x28, OpCode::RET.byte()]);
    assert_eq!(
        assert_engines_match(&pushint128_convert, false),
        (VmState::Halt, vec![StackValue::ByteString(Vec::new())])
    );

    let mut pushint128_pick = vec![OpCode::PUSHINT128.byte()];
    pushint128_pick.extend_from_slice(&[0u8; 16]);
    pushint128_pick.extend([
        OpCode::PUSH0.byte(),
        OpCode::PICKITEM.byte(),
        OpCode::RET.byte(),
    ]);
    assert_eq!(
        assert_engines_match(&pushint128_pick, false).0,
        VmState::Fault
    );

    // 2. Implicit RET when execution falls past end of script inside CALL.
    let implicit_ret_call = vec![
        OpCode::CALL.byte(),
        4, // -> 4 (PUSH1)
        OpCode::PUSH9.byte(),
        OpCode::RET.byte(),
        OpCode::PUSH1.byte(),
    ];
    assert_eq!(
        assert_engines_match(&implicit_ret_call, false),
        (
            VmState::Halt,
            vec![StackValue::Integer(1), StackValue::Integer(9)]
        )
    );

    // 3. Interleaved parent/child alias mutation across RET when consumed before returning.
    // main: INITSLOT 1,0 | NEWARRAY0 STLOC0 | NEWARRAY0 (inner) | LDLOC0 SWAP APPEND | DROP?
    // Build outer = [inner] in loc0, pass outer to callee, callee drops both after interleaved mutations:
    //   inner.append(42); outer.append(99); inner.append(77); drop both; RET
    // main reads outer[0].size + outer.size*10 => 2 + 20 = 22 (Wait: pack both sizes on stack!).
    let interleaved_alias = vec![
        // 0: INITSLOT 1,0 (3B)
        OpCode::INITSLOT.byte(),
        1,
        0,
        // 3: NEWARRAY0, DUP (outer, outer)
        OpCode::NEWARRAY0.byte(),
        OpCode::DUP.byte(),
        // 5: NEWARRAY0 (outer, outer, inner)
        OpCode::NEWARRAY0.byte(),
        // 6: APPEND (outer[inner])
        OpCode::APPEND.byte(),
        // 7: DUP, STLOC0 (loc0 = outer, stack = [outer])
        OpCode::DUP.byte(),
        OpCode::STLOC0.byte(),
        // 9: CALL +8 -> 17 (2B)
        OpCode::CALL.byte(),
        8,
        // 11: LDLOC0 DUP SIZE SWAP PUSH0 PICKITEM SIZE ADD RET (6B -> total 17)
        OpCode::LDLOC0.byte(),
        OpCode::DUP.byte(),
        OpCode::SIZE.byte(),
        OpCode::SWAP.byte(),
        OpCode::PUSH0.byte(),
        OpCode::PICKITEM.byte(),
        OpCode::SIZE.byte(),
        OpCode::MUL.byte(), // wait check exact value below!
    ];
    let _ = interleaved_alias; // Build exact offset version via push/extend:
    let mut alias_script = vec![
        OpCode::INITSLOT.byte(),
        1,
        0, // 0..3
        OpCode::NEWARRAY0.byte(),
        OpCode::DUP.byte(),
        OpCode::NEWARRAY0.byte(),
        OpCode::APPEND.byte(), // 3..7
        OpCode::DUP.byte(),
        OpCode::STLOC0.byte(), // 7..9: stack=[outer]
        OpCode::CALL.byte(),
        8, // 9..11 -> 17
        OpCode::LDLOC0.byte(),
        OpCode::SIZE.byte(), // 11..13
        OpCode::LDLOC0.byte(),
        OpCode::PUSH0.byte(),
        OpCode::PICKITEM.byte(),
        OpCode::SIZE.byte(), // 13..17
        OpCode::RET.byte(),  // 17 -> WAIT call target offset!
    ];
    let call_target = alias_script.len();
    alias_script[10] = (call_target - 9) as u8;
    alias_script.extend([
        // callee(outer): stack = [outer]
        OpCode::DUP.byte(),
        OpCode::PUSH0.byte(),
        OpCode::PICKITEM.byte(), // [outer, inner]
        OpCode::DUP.byte(),
        OpCode::PUSH1.byte(),
        OpCode::APPEND.byte(), // inner.append(1)
        OpCode::SWAP.byte(),
        OpCode::DUP.byte(),
        OpCode::PUSH2.byte(),
        OpCode::APPEND.byte(), // [inner, outer]; outer.append(2)
        OpCode::SWAP.byte(),
        OpCode::PUSH3.byte(),
        OpCode::APPEND.byte(), // [outer]; inner.append(3)
        OpCode::DROP.byte(),   // [] -> both outer and inner are dropped before RET!
        OpCode::RET.byte(),
    ]);
    assert_eq!(
        assert_engines_match(&alias_script, false),
        (
            VmState::Halt,
            vec![StackValue::Integer(2), StackValue::Integer(2)]
        )
    );

    // 4. Cyclic self-referential APPEND & SETITEM must fail closed instead of returning stale SIZE 0.
    let cyclic_append = vec![
        OpCode::NEWARRAY0.byte(),
        OpCode::DUP.byte(),
        OpCode::DUP.byte(),
        OpCode::APPEND.byte(),
        OpCode::PUSH0.byte(),
        OpCode::PICKITEM.byte(),
        OpCode::SIZE.byte(),
        OpCode::RET.byte(),
    ];
    assert!(neo_vm::interpret(&cyclic_append).is_err());

    let cyclic_setitem = vec![
        OpCode::NEWMAP.byte(),
        OpCode::DUP.byte(),
        OpCode::PUSH0.byte(),
        OpCode::OVER.byte(),
        OpCode::SETITEM.byte(),
        OpCode::PUSH0.byte(),
        OpCode::PICKITEM.byte(),
        OpCode::SIZE.byte(),
        OpCode::RET.byte(),
    ];
    assert!(neo_vm::interpret(&cyclic_setitem).is_err());

    // 5. Strict < script.len() for JMP*, <= script.len() (implicit RET) for CALL* and CALLA.
    assert_eq!(
        assert_engines_match(&[OpCode::JMP.byte(), 2], false).0,
        VmState::Fault
    );
    assert_eq!(
        assert_engines_match(&[OpCode::CALL.byte(), 2], false),
        (VmState::Halt, Vec::new())
    );
    let calla_end = vec![
        OpCode::PUSHA.byte(),
        7,
        0,
        0,
        0,
        OpCode::CALLA.byte(),
        OpCode::RET.byte(),
    ];
    assert_eq!(
        assert_engines_match(&calla_end, false),
        (VmState::Halt, Vec::new())
    );
    let calla_past_end = vec![
        OpCode::PUSHA.byte(),
        8,
        0,
        0,
        0,
        OpCode::CALLA.byte(),
        OpCode::RET.byte(),
    ];
    assert_eq!(
        assert_engines_match(&calla_past_end, false).0,
        VmState::Fault
    );

    // 6. Pre-HF_Huyao ROLL single-zero succeeds vs default/HF_Huyao faults.
    let push0_roll = vec![
        OpCode::PUSH0.byte(),
        OpCode::ROLL.byte(),
        OpCode::RET.byte(),
    ];
    assert_eq!(assert_engines_match(&push0_roll, false).0, VmState::Fault);
    let mut pre_huyao_host = SemanticsHost(InterpreterSemantics {
        pre_huyao_roll_semantics: true,
        ..InterpreterSemantics::DEFAULT
    });
    let pre_res =
        interpret_with_stack_and_syscalls(&push0_roll, Vec::new(), &mut pre_huyao_host).unwrap();
    assert_eq!(pre_res.state, VmState::Halt);
    assert!(pre_res.stack.is_empty());

    // 7. Call depth > 64 (70 calls) and per-context TRY nesting (16 in caller + 16 in callee) match canonical.
    let mut rec_calls = vec![
        OpCode::PUSHINT8.byte(),
        70, // 0..2
        OpCode::CALL.byte(),
        2,                  // 2..4 -> 4
        OpCode::RET.byte(), // 4
    ];
    // wait, let's build helper at index 5:
    rec_calls[3] = 3; // 2 + 3 = 5
    rec_calls.extend([
        // 5: DUP | JMPIF +3 (6+3=9) | DROP RET? Keep counter on stack:
        // Wait: PUSH0; DUP; JMPIF +4 -> 10; DROP RET; | 10: DEC; CALL -5; RET
        OpCode::DUP.byte(), // 5
        OpCode::JMPIF.byte(),
        3,                  // 6..8 -> 9
        OpCode::RET.byte(), // 8 (returns 0 on stack)
        OpCode::DEC.byte(), // 9
        OpCode::CALL.byte(),
        (-4i8) as u8,       // 10..12: 10 - 4 = 6? Wait: 10 - 5 = 5!
        OpCode::RET.byte(), // 12
    ]);
    rec_calls[11] = (-5i8) as u8;
    assert_eq!(
        assert_engines_match(&rec_calls, false),
        (VmState::Halt, vec![StackValue::Integer(0)])
    );

    // 8. Per-context TRY nesting: 16 TRYs in caller + CALL into callee with 16 TRYs.
    let mut try_script = Vec::new();
    // Emit 16 nested TRYs in main, then CALL +3 (to RET + callee), 16 ENDTRYs, RET.
    // Simpler: use TRY_L with 0 catch and fixed end:
    // Actually each TRY(0, +end) in caller just tries calling callee when at depth 16:
    // Layout: [16x TRY(catch=0, finally=...)? Wait: TRY(0,0) is rejected!]
    // Emit catch offset = 3*(16 - i) + 2 (past CALL(2)+ENDTRY/RET?), wait even simpler:
    // Every TRY has catch at `caller_catch` (right before main RET):
    // i in 0..16: at offset 3*i, TRY(catch = caller_catch - 3*i, finally = 0).
    let caller_catch = 16 * 3 + 4; // 16 TRYs (48B) + CALL(2B) + ENDTRY(+4->caller_end)(2B)
    for i in 0..16 {
        let off = (caller_catch - i * 3) as i8 as u8;
        try_script.extend([OpCode::TRY.byte(), off, 0]);
    }
    let callee_start = caller_catch + 3; // after caller ENDTRY(+3) + catch DROP ENDTRY(+2)? Wait build clean offsets!
    try_script.extend([OpCode::CALL.byte(), 0]); // placeholder at index 48..50 -> target patched below
    try_script.extend([OpCode::ENDTRY.byte(), 4]); // 50..52 -> 54? Wait let's use exact indices!
    // Recompute:
    let _ = (caller_catch, callee_start);
    let mut per_ctx_try = Vec::new();
    // Each frame i in 0..16: 3 bytes at 3*i.
    // Total 48 bytes (0..48).
    // 48..50: CALL(call_target - 48)
    // 50..52: ENDTRY(52 + 2 = 54? if catch is 2 bytes, wait: if 16 nested TRYs exit at ENDTRY, ENDTRY ONLY pops 1 TRY frame! Wait: ENDTRY exits current frame!)
    // Actually each TRY only needs ENDTRY if entered! If no THROW, 16 TRYs need 16 ENDTRYs OR inner TRY in catch/call exits via caller RET! Wait: if NO exception, each TRY needs ENDTRY!
    // So inside main: [TRY(+catch_i, 0)]*16 + CALL(callee) + [ENDTRY(+2)]*16 + RET;
    // Wait: why exit via RET? Even simpler: callee does THROW? No, after 16 TRYs in caller, CALL callee -> callee enters 16 TRYs + THROW "ok" -> caught inside callee #16! Then callee pops its own 16 TRYs cleanly via ENDTRY or returns cleanly, and caller pops its 16 TRYs via ENDTRY(to next ENDTRY? No: ENDTRY +2 jumps over catch, or CALL jumps into caller? No, just 16 sequential `ENDTRY(+2)` doesn't jump over a shared catch, each jumps +2 after the last!).
    // Even cleaner: [16 TRYs with catch pointing to caller_end - 2 (WAIT: all 16 TRYs point catch to shared handler `caller_catch`) -> after CALL(callee), emit 16 `ENDTRY(2 + 2*(15 - i))`! Wait: ENDTRY(+2) from index X jumps to X+2 = NEXT byte! So 16 back-to-back `[ENDTRY, 2]` executes every single ENDTRY in sequence (popping 16..1)! After the 16th ENDTRY at index 50+32 = 82, IP is 82 (main RET)! And `caller_catch` sits AFTER main RET at index 83 (unreachable unless faulted)!]
    let main_call_ip = 48usize;
    let endtry_start = 50usize;
    let main_ret_ip = endtry_start + 16 * 2; // 82
    let catch_ip = main_ret_ip + 1; // 83
    let callee_ip = catch_ip + 3; // 86 (after DROP + ENDTRY(+2) ->? RET)
    for i in 0..16 {
        let rel = (catch_ip - i * 3) as u8;
        per_ctx_try.extend([OpCode::TRY.byte(), rel, 0]);
    }
    assert_eq!(per_ctx_try.len(), main_call_ip);
    per_ctx_try.extend([OpCode::CALL.byte(), (callee_ip - main_call_ip) as u8]);
    assert_eq!(per_ctx_try.len(), endtry_start);
    for _ in 0..16 {
        per_ctx_try.extend([OpCode::ENDTRY.byte(), 2]);
    }
    assert_eq!(per_ctx_try.len(), main_ret_ip);
    per_ctx_try.push(OpCode::RET.byte());
    assert_eq!(per_ctx_try.len(), catch_ip);
    per_ctx_try.extend([OpCode::DROP.byte(), OpCode::ENDTRY.byte(), (-3i8) as u8]); // unreachable
    assert_eq!(per_ctx_try.len(), callee_ip);
    // Callee: 16 TRYs (16*3 = 48B), PUSH9, 16 ENDTRY(2), RET, catch: DROP RET
    let c_endtry_start = callee_ip + 48 + 1;
    let c_ret_ip = c_endtry_start + 16 * 2;
    let c_catch_ip = c_ret_ip + 1;
    for i in 0..16 {
        let rel = (c_catch_ip - (callee_ip + i * 3)) as u8;
        per_ctx_try.extend([OpCode::TRY.byte(), rel, 0]);
    }
    per_ctx_try.push(OpCode::PUSH9.byte());
    assert_eq!(per_ctx_try.len(), c_endtry_start);
    for _ in 0..16 {
        per_ctx_try.extend([OpCode::ENDTRY.byte(), 2]);
    }
    assert_eq!(per_ctx_try.len(), c_ret_ip);
    per_ctx_try.push(OpCode::RET.byte());
    assert_eq!(per_ctx_try.len(), c_catch_ip);
    per_ctx_try.extend([OpCode::DROP.byte(), OpCode::RET.byte()]);
    assert_eq!(
        assert_engines_match(&per_ctx_try, false),
        (VmState::Halt, vec![StackValue::Integer(9)])
    );
}

#[test]
fn interpreter_try_unused_oob_and_calla_at_end_match_canonical() {
    // 1. Untaken out-of-bounds catch offset on TRY must HALT with 1 like canonical VM.
    let try_oob = [
        OpCode::TRY.byte(),
        0x7f,
        0x00,
        OpCode::PUSH1.byte(),
        OpCode::ENDTRY.byte(),
        0x02,
        OpCode::RET.byte(),
    ];
    let (state, stack) = assert_engines_match(&try_oob, false);
    assert_eq!(state, VmState::Halt);
    assert_eq!(stack, vec![StackValue::Integer(1)]);

    // 2. PUSHA(script.len()) + CALLA must enter implicit RET cleanly like canonical VM.
    let calla_end = [
        OpCode::PUSHA.byte(),
        0x07,
        0x00,
        0x00,
        0x00,
        OpCode::CALLA.byte(),
        OpCode::RET.byte(),
    ];
    let (state, stack) = assert_engines_match(&calla_end, false);
    assert_eq!(state, VmState::Halt);
    assert!(stack.is_empty());
}

#[test]
fn interpreter_round30_parity_fixes_match_canonical() {
    // 1. Pre-HF_Huyao SETITEM on Buffer rejects negative byte (-1), matching SetItem_Before606.
    let neg_buf = [
        OpCode::PUSH1.byte(),
        OpCode::NEWBUFFER.byte(),
        OpCode::DUP.byte(),
        OpCode::PUSH0.byte(),
        OpCode::PUSHM1.byte(),
        OpCode::SETITEM.byte(),
        OpCode::RET.byte(),
    ];
    let mut pre_huyao_host = SemanticsHost(InterpreterSemantics {
        pre_huyao_set_item_buffer_unsigned: true,
        ..InterpreterSemantics::DEFAULT
    });
    let pre_res = interpret_with_stack_and_syscalls(&neg_buf, Vec::new(), &mut pre_huyao_host);
    assert!(pre_res.is_err());
    let mut post_huyao_host = SemanticsHost(InterpreterSemantics::DEFAULT);
    let post_res =
        interpret_with_stack_and_syscalls(&neg_buf, Vec::new(), &mut post_huyao_host).unwrap();
    assert_eq!(post_res.state, VmState::Halt);

    // 2. Pre-HF_Gorgon SHL/SHR with shift == 0 on 1-element stack halts empty without underflow.
    for opcode in [OpCode::SHL.byte(), OpCode::SHR.byte()] {
        let zero_shift = [OpCode::PUSH0.byte(), opcode, OpCode::RET.byte()];
        let (state, stack) = assert_engines_match(&zero_shift, true);
        assert_eq!(state, VmState::Halt);
        assert!(stack.is_empty());
    }

    // 3. Pre-HF_Gorgon PICKITEM/SETITEM with i32-overflow index faults uncaught even inside TRY.
    for op in [OpCode::PICKITEM.byte(), OpCode::SETITEM.byte()] {
        let mut script = Vec::new();
        script.push(OpCode::TRY.byte());
        let catch_placeholder_idx = script.len();
        script.push(0);
        script.push(0);
        script.push(OpCode::PUSH1.byte());
        script.push(OpCode::NEWARRAY.byte());
        script.push(OpCode::PUSHINT64.byte());
        script.extend_from_slice(&(1i64 << 40).to_le_bytes());
        if op == OpCode::SETITEM.byte() {
            script.push(OpCode::PUSH1.byte());
        }
        script.push(op);
        script.extend([OpCode::ENDTRY.byte(), 4]);
        let catch_rel = script.len() as u8;
        script[catch_placeholder_idx] = catch_rel;
        script.extend([
            OpCode::DROP.byte(),
            OpCode::PUSH1.byte(),
            OpCode::ENDTRY.byte(),
            2,
        ]);
        script.push(OpCode::RET.byte());

        let fast = run_fast(&script, true);
        let mut canonical_engine = ExecutionEngine::new(Some(neo_vm::JumpTable::not_huyao()));
        canonical_engine.set_limits(limits(true));
        canonical_engine
            .load_script(Script::new_relaxed(script.clone()), -1, 0)
            .expect("load script");
        assert_eq!(canonical_engine.execute(), VmState::Fault);
        assert_eq!(fast.0, VmState::Fault);
    }

    // 4. ENDFINALLY inside inner TRY frame with pending uncaught exception rethrows to outer CATCH.
    let nested_try_finally = [
        OpCode::TRY.byte(),
        21, // outer catch at ip=21
        0,
        OpCode::TRY.byte(),
        0,
        6, // middle finally at ip=9
        OpCode::PUSH1.byte(),
        OpCode::THROW.byte(),
        OpCode::NOP.byte(),
        // ip=9: middle finally
        OpCode::TRY.byte(),
        6, // inner try dummy
        0,
        OpCode::ENDFINALLY.byte(), // ip=12: pops inner Try frame while pending exception active
        OpCode::NOP.byte(),
        OpCode::ENDFINALLY.byte(),
        // ip=15..20 padding
        OpCode::NOP.byte(),
        OpCode::NOP.byte(),
        OpCode::NOP.byte(),
        OpCode::NOP.byte(),
        OpCode::ENDTRY.byte(),
        4,
        // ip=21: outer catch
        OpCode::DROP.byte(),
        OpCode::PUSH7.byte(),
        OpCode::ENDTRY.byte(),
        2,
        OpCode::RET.byte(),
    ];
    let (state, stack) = assert_engines_match(&nested_try_finally, false);
    assert_eq!(state, VmState::Halt);
    assert_eq!(stack, vec![StackValue::Integer(7)]);
}
