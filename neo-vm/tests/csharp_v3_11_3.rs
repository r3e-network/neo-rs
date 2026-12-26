//! Behaviour of the neo-vm v3.11.3 handlers that differs from v3.11.2:
//! `ASSERTMSG` / `ABORTMSG` read their message as C# `StackItem.GetString()`
//! does (neo-vm PR 620). The fault text is the engine-level one; the
//! application engine prefixes it with the opcode name.

use neo_vm::{ExecutionEngine, OpCode, Script, StackItem, VmState};

/// Runs `script` and returns the final state, the top of the result stack
/// when the script halted, and the uncaught exception text when it faulted.
fn run(script: Vec<u8>) -> (VmState, Option<StackItem>, Option<String>) {
    let mut engine = ExecutionEngine::new(None);
    engine
        .load_script(Script::new_relaxed(script), -1, 0)
        .expect("load script");
    let state = engine.execute();
    let top = if state == VmState::HALT {
        engine.result_stack().peek(0).ok().cloned()
    } else {
        None
    };
    let exception = engine
        .uncaught_exception()
        .and_then(|item| item.as_bytes().ok())
        .and_then(|bytes| String::from_utf8(bytes).ok());
    (state, top, exception)
}

/// `PUSH <condition> <message> ASSERTMSG PUSH 42`.
fn assert_script(condition: OpCode, message: &[u8]) -> Vec<u8> {
    let mut script = vec![condition.byte()];
    script.extend_from_slice(message);
    script.extend_from_slice(&[OpCode::ASSERTMSG.byte(), OpCode::PUSHINT8.byte(), 42]);
    script
}

/// `PUSHDATA1 <bytes>`.
fn byte_string(bytes: &[u8]) -> Vec<u8> {
    let mut script = vec![OpCode::PUSHDATA1.byte(), bytes.len() as u8];
    script.extend_from_slice(bytes);
    script
}

/// `PUSHDATA1 <bytes> CONVERT Buffer`.
fn buffer(bytes: &[u8]) -> Vec<u8> {
    let mut script = byte_string(bytes);
    script.extend_from_slice(&[OpCode::CONVERT.byte(), neo_vm::NEOVM_STACK_ITEM_TYPE_BUFFER]);
    script
}

/// `AssertMsg_NullMessage_ContinuesWithZeroLength`: a passing assert whose
/// message is `Null` no longer faults on the message's span.
#[test]
fn assertmsg_with_null_message_continues() {
    let (state, top, exception) = run(assert_script(OpCode::PUSH1, &[OpCode::PUSHNULL.byte()]));

    assert_eq!(state, VmState::HALT);
    assert_eq!(top, Some(StackItem::from_int(42)));
    assert_eq!(exception, None);
}

/// The message is read before the condition: a `Null` message fails a false
/// assert with an empty reason.
#[test]
fn assertmsg_with_null_message_and_false_condition_fails() {
    let (state, _, exception) = run(assert_script(OpCode::PUSH0, &[OpCode::PUSHNULL.byte()]));

    assert_eq!(state, VmState::FAULT);
    assert_eq!(
        exception.as_deref(),
        Some(
            "ASSERTMSG is executed with false result. Reason:  [ip=2 opcode=ASSERTMSG eval_depth=0]"
        )
    );
}

/// Compound / non-primitive stack items throw `InvalidCastException` on `GetString()`
/// regardless of condition; `Integer` and `Boolean` are `PrimitiveType`s and succeed.
#[test]
fn assertmsg_with_non_string_message_faults() {
    for message in [
        vec![OpCode::PUSH1.byte(), OpCode::NEWARRAY.byte()],
        vec![OpCode::PUSH1.byte(), OpCode::NEWSTRUCT.byte()],
        vec![OpCode::NEWMAP.byte()],
    ] {
        for condition in [OpCode::PUSH1, OpCode::PUSH0] {
            let (state, _, _) = run(assert_script(condition, &message));
            assert_eq!(
                state,
                VmState::FAULT,
                "message {message:?} must not read as a string"
            );
        }
    }

    // Verified against live C# Neo N3 (seed1.neo.org): Integer(65) -> "A", Boolean(true) -> "\u{01}".
    let (state, top, _) = run(assert_script(OpCode::PUSH1, &[OpCode::PUSHINT8.byte(), 65]));
    assert_eq!(state, VmState::HALT);
    assert_eq!(top, Some(StackItem::from_int(42)));

    let (state, _, exc) = run(assert_script(OpCode::PUSH0, &[OpCode::PUSHINT8.byte(), 65]));
    assert_eq!(state, VmState::FAULT);
    assert!(
        exc.as_deref()
            .is_some_and(|s| s.contains("false result. Reason: A [ip="))
    );

    let (state, top, _) = run(assert_script(OpCode::PUSH1, &[OpCode::PUSH1.byte()]));
    assert_eq!(state, VmState::HALT);
    assert_eq!(top, Some(StackItem::from_int(42)));

    // Verified against live C# Neo N3 (seed1.neo.org): Integer(0) -> empty "" (not "\0").
    let (state, _, exc) = run(assert_script(OpCode::PUSH0, &[OpCode::PUSH0.byte()]));
    assert_eq!(state, VmState::FAULT);
    assert!(
        exc.as_deref()
            .is_some_and(|s| s.contains("false result. Reason:  [ip=")),
        "Integer(0) reason must be empty string, got {exc:?}"
    );
}

/// Strict UTF-8: bytes that are not valid UTF-8 fault instead of being
/// replaced by a lossy sequence.
#[test]
fn assertmsg_with_invalid_utf8_message_faults() {
    let (state, _, _) = run(assert_script(OpCode::PUSH1, &byte_string(&[0xFF, 0xFE])));

    assert_eq!(state, VmState::FAULT);
}

/// A byte string and a buffer keep their UTF-8 text as the failure reason.
#[test]
fn assertmsg_message_text_is_kept() {
    const REASON: &str = "r\u{e9}ason";
    for message in [byte_string(REASON.as_bytes()), buffer(REASON.as_bytes())] {
        let (state, _, exception) = run(assert_script(OpCode::PUSH0, &message));

        assert_eq!(state, VmState::FAULT);
        assert!(
            exception
                .as_deref()
                .is_some_and(|text| text.contains(&format!("false result. Reason: {REASON} [ip="))),
            "{exception:?} must carry the reason {REASON}"
        );
    }

    let (state, top, _) = run(assert_script(OpCode::PUSH1, &byte_string(b"ok")));
    assert_eq!(state, VmState::HALT);
    assert_eq!(top, Some(StackItem::from_int(42)));
}

/// `ABORTMSG` reads its message the same way.
#[test]
fn abortmsg_reads_the_message_like_get_string() {
    let mut script = byte_string(b"boom");
    script.push(OpCode::ABORTMSG.byte());
    let (state, _, exception) = run(script);
    assert_eq!(state, VmState::FAULT);
    assert!(
        exception
            .as_deref()
            .is_some_and(|text| text.starts_with("ABORTMSG is executed. Reason: boom [ip=")),
        "{exception:?}"
    );

    let (state, _, exception) = run(vec![OpCode::PUSHNULL.byte(), OpCode::ABORTMSG.byte()]);
    assert_eq!(state, VmState::FAULT);
    assert!(
        exception
            .as_deref()
            .is_some_and(|text| text.starts_with("ABORTMSG is executed. Reason:  [ip=")),
        "{exception:?}"
    );

    let (state, _, _) = run(vec![OpCode::PUSH1.byte(), OpCode::ABORTMSG.byte()]);
    assert_eq!(state, VmState::FAULT, "an integer is not a message");
}

#[test]
fn newarray_t_boolean_initializes_false_elements() {
    let script = vec![
        OpCode::PUSH2.byte(),
        OpCode::NEWARRAY_T.byte(),
        neo_vm::StackItemType::Boolean as u8,
        OpCode::RET.byte(),
    ];
    let (state, top, exc) = run(script);
    assert_eq!(state, VmState::HALT, "unexpected fault: {exc:?}");
    let StackItem::Array(items) = top.expect("array on stack") else {
        panic!("expected Array");
    };
    assert_eq!(
        items.items(),
        vec![StackItem::Boolean(false), StackItem::Boolean(false)]
    );
}

#[test]
fn endtry_endfinally_and_throw_out_of_bounds_fault() {
    // Live C# `[0x3b, 0x7f, 0x00, 0x11, 0x3d, 0x7f]` -> FAULT (Out of script bounds).
    let (state, _, _) = run(vec![
        OpCode::TRY.byte(),
        0x7f,
        0x00,
        OpCode::PUSH1.byte(),
        OpCode::ENDTRY.byte(),
        0x7f,
    ]);
    assert_eq!(state, VmState::FAULT);

    // ENDFINALLY after ENDTRY jumping into out-of-bounds offset also faults cleanly.
    let (state, _, _) = run(vec![
        OpCode::TRY.byte(),
        0x00,
        0x05,
        OpCode::ENDTRY.byte(),
        0x7f,
        OpCode::ENDFINALLY.byte(),
        OpCode::RET.byte(),
    ]);
    assert_eq!(state, VmState::FAULT);

    // THROW unwinding into a catch offset past script bounds faults cleanly.
    let (state, _, _) = run(vec![
        OpCode::TRY.byte(),
        0x7f,
        0x00,
        OpCode::PUSH1.byte(),
        OpCode::THROW.byte(),
    ]);
    assert_eq!(state, VmState::FAULT);
}

#[test]
fn haskey_collection_index_beyond_i32_faults() {
    // HASKEY `[1]` with key `2_147_483_648` (`i32::MAX as i64 + 1`) faults on live C#.
    let mut script = vec![
        OpCode::PUSH1.byte(),
        OpCode::NEWARRAY.byte(),
        OpCode::PUSHINT64.byte(),
    ];
    script.extend_from_slice(&(i64::from(i32::MAX) + 1).to_le_bytes());
    script.extend_from_slice(&[OpCode::HASKEY.byte(), OpCode::RET.byte()]);
    let (state, _, _) = run(script);
    assert_eq!(state, VmState::FAULT);
}

#[test]
fn reset_for_reuse_clears_retained_exception_and_breaks_cyclic_refs() {
    // Caller: CALL +3 (IP 3); ABORT (IP 2)
    // Callee (IP 3): TRY(catch=0, finally=+8 -> IP 11) { A = []; A.push(A); THROW A; } FINALLY { RET; }
    // Returning from callee's finally while caller is still on the invocation stack
    // populates `retained_exception`, and caller's ABORT exits in FAULT with
    // `retained_exception` still holding the cyclic array.
    let script = vec![
        OpCode::CALL.byte(),
        0x03,
        OpCode::ABORT.byte(),
        OpCode::TRY.byte(),
        0x00,
        0x08,
        OpCode::NEWARRAY0.byte(),
        OpCode::DUP.byte(),
        OpCode::DUP.byte(),
        OpCode::APPEND.byte(),
        OpCode::THROW.byte(),
        OpCode::RET.byte(),
    ];
    let mut engine = ExecutionEngine::new(None);
    engine
        .load_script(Script::new_relaxed(script), -1, 0)
        .expect("load cyclic throw script");
    let state = engine.execute();
    assert_eq!(state, VmState::FAULT);

    engine.reset_for_reuse();
    assert_eq!(
        engine.reference_counter().count(),
        0,
        "reset_for_reuse must drop retained_exception and release cyclic compound refs"
    );
    assert!(engine.uncaught_exception().is_none());

    // Subsequent execution on the reused engine starts clean and HALTs normally.
    engine
        .load_script(
            Script::new_relaxed(vec![OpCode::PUSH1.byte(), OpCode::RET.byte()]),
            -1,
            0,
        )
        .expect("load follow-up script");
    assert_eq!(engine.execute(), VmState::HALT);
    assert_eq!(
        engine.result_stack().peek(0).ok(),
        Some(&StackItem::from_int(1))
    );
}
