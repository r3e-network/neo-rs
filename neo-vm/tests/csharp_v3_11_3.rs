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
        Some("ASSERT is executed with false result:  [ip=2 opcode=ASSERTMSG eval_depth=0]")
    );
}

/// `GetString()` throws an `InvalidCastException` on every type but byte
/// strings, buffers and `Null`; the fault does not depend on the condition.
#[test]
fn assertmsg_with_non_string_message_faults() {
    for message in [
        vec![OpCode::PUSH1.byte()],
        vec![OpCode::PUSHINT8.byte(), 1],
        vec![OpCode::PUSH1.byte(), OpCode::NEWARRAY.byte()],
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
                .is_some_and(|text| text.contains(&format!("false result: {REASON} [ip="))),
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
            .is_some_and(|text| text.starts_with("ABORT is executed: boom [ip=")),
        "{exception:?}"
    );

    let (state, _, exception) = run(vec![OpCode::PUSHNULL.byte(), OpCode::ABORTMSG.byte()]);
    assert_eq!(state, VmState::FAULT);
    assert!(
        exception
            .as_deref()
            .is_some_and(|text| text.starts_with("ABORT is executed:  [ip=")),
        "{exception:?}"
    );

    let (state, _, _) = run(vec![OpCode::PUSH1.byte(), OpCode::ABORTMSG.byte()]);
    assert_eq!(state, VmState::FAULT, "an integer is not a message");
}
