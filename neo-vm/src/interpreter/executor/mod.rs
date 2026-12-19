#![allow(unsafe_code)]
use super::api::SyscallProvider;
mod byte_ops;
mod compound_ops;
mod control;
mod fast_ops;
mod numeric_ops;
mod push_ops;
mod result_ops;
mod slot_ops;
mod stack_ops;
use super::helpers::*;
use super::opcodes::*;
use super::runtime_types::{
    CompoundIds, ITEM_COUNT_ERROR, StackValue, counted_items, ensure_abi_nesting, to_abi_value,
};
use super::state::*;
use crate::{
    ExecutionResult, StackValue as AbiStackValue, semantics::comparison as comparison_rules,
};
use alloc::{
    format,
    string::{String, ToString},
    vec::Vec,
};
#[cfg(target_arch = "riscv32")]
use core::sync::atomic::Ordering;

/// Whether `opcode` can add more than one item to the count the canonical
/// reference counter keeps. Every other opcode adds at most one, which lets
/// the main loop recount only when the last count leaves no headroom.
///
/// APPEND and SETITEM are here because the canonical engine clones a struct
/// that is stored into a collection, and the clone brings the structs nested
/// in it with it: one instruction can add a whole tree of references.
fn may_add_several_items(opcode: u8) -> bool {
    matches!(
        opcode,
        SYSCALL
            | CALLT
            | RET
            | INITSSLOT
            | INITSLOT
            | PACKMAP
            | PACKSTRUCT
            | PACK
            | UNPACK
            | NEWARRAY
            | NEWARRAY_T
            | NEWSTRUCT
            | KEYS
            | VALUES
            | CONVERT
            | APPEND
            | SETITEM
    )
}

pub(super) fn interpret_with_stack_and_syscalls_at_internal<H: SyscallProvider>(
    script: &[u8],
    initial_stack: Vec<AbiStackValue>,
    initial_ip: usize,
    initializer_ip: Option<usize>,
    result_stack_limit: Option<usize>,
    host: &mut H,
) -> Result<ExecutionResult, String> {
    #[cfg(target_arch = "riscv32")]
    {
        LAST_INTERPRETER_IP.store(u32::MAX, Ordering::Relaxed);
        LAST_RESULT_STAGE.store(0, Ordering::Relaxed);
        LAST_RESULT_STACK_LEN.store(0, Ordering::Relaxed);
        LAST_RESULT_LIMIT.store(u32::MAX, Ordering::Relaxed);
    }

    if initial_ip > script.len() {
        return Err("initial instruction pointer out of bounds".to_string());
    }
    if initializer_ip.is_some_and(|ip| ip > script.len()) {
        return Err("initializer instruction pointer out of bounds".to_string());
    }
    let mut ids = CompoundIds::default();
    if !initial_stack.is_empty()
        && let Err(error) = ensure_abi_nesting(&initial_stack)
    {
        discard_abi_values(initial_stack);
        return Err(error);
    }
    let mut method_initial_stack = if initial_stack.is_empty() {
        Vec::new()
    } else {
        initial_stack
            .into_iter()
            .map(|item| ids.import_abi(item))
            .collect::<Vec<_>>()
    };
    let mut running_initializer = initializer_ip.is_some();
    let retained_initializer_method_stack_len = if running_initializer {
        retain_initializer_method_stack(&method_initial_stack)?
    } else {
        None
    };
    // Defer heap allocation of `stack` when starting empty so fused scalar/NOP
    // scripts do not allocate a 1 KiB backing Vec they never push onto.
    let mut stack = if running_initializer {
        Vec::new()
    } else {
        core::mem::take(&mut method_initial_stack)
    };
    let mut ip = initializer_ip.unwrap_or(initial_ip);
    let mut locals: Vec<StackValue> = Vec::new();
    let mut args: Vec<StackValue> = Vec::new();
    let mut static_fields: Vec<StackValue> = Vec::new();
    let mut slots_initialized = false;
    let mut static_fields_initialized = false;
    let mut try_frames = TryStack::new();
    let mut call_stack = CallStack::new();
    let mut consumed_mutations: Vec<StackValue> = Vec::new();
    let mut pending_error: Option<PendingException> = None;
    let mut unwinding = false;
    let mut previous_opcode_was_callt = false;
    // Instructions that may still run before the items have to be recounted.
    let mut item_budget = if stack.is_empty() {
        MAX_STACK_SIZE
    } else {
        0usize
    };
    let semantics = host.semantics();
    let observes_instructions = host.observes_instructions();

    macro_rules! apply_dispatch {
        ($dispatch:expr) => {
            if let control::Dispatch::Continue = $dispatch {
                continue;
            }
        };
    }

    /// Suspends the current frame, to be resumed at `return_ip` by RET.
    macro_rules! enter_call {
        ($return_ip:expr) => {{
            let saved_init = slots_initialized;
            #[cfg(target_arch = "riscv32")]
            {
                call_stack.push_frame_refs($return_ip, &locals, &args, saved_init)?;
                // SAFETY: only compiled on the single-threaded riscv32 guest
                // after `push_frame_refs` copied the frame into
                // `RETAINED_CALL_STACK_BUF`; the guest allocator resets per run.
                unsafe {
                    core::ptr::write(&mut locals, Vec::new());
                    core::ptr::write(&mut args, Vec::new());
                }
            }
            #[cfg(not(target_arch = "riscv32"))]
            {
                let saved_locals = core::mem::take(&mut locals);
                let saved_args = core::mem::take(&mut args);
                call_stack.push_frame($return_ip, saved_locals, saved_args, saved_init)?;
            }
            slots_initialized = false;
        }};
    }

    /// Makes the slots of the caller's `frame` active again, with the aliases the
    /// callee changed folded into them. Evaluates to the address to resume at.
    macro_rules! restore_frame {
        ($frame:expr) => {{
            let (return_ip, mut saved_locals, mut saved_args, saved_init) = $frame;
            propagate_active_aliases_into_saved_frame(
                &mut saved_locals,
                &mut saved_args,
                &stack,
                &locals,
                &args,
                &static_fields,
                &consumed_mutations,
            )?;
            locals = saved_locals;
            args = saved_args;
            if call_stack.len() == 0 && !running_initializer {
                reset_consumed_mutations(&mut consumed_mutations);
            }
            slots_initialized = saved_init;
            return_ip
        }};
    }

    /// Reads the short or long form of jump `name` and jumps to its target when
    /// `condition` holds; otherwise continues past the operand. The long form is
    /// selected when `$opcode` is `$long`.
    macro_rules! jump_if {
        ($opcode:expr, $name:literal, $long:ident, $condition:expr) => {{
            let (offset, advance) = read_offset(script, ip, $opcode == $long, $name)?;
            if $condition {
                ip = compute_jump_target_offset(ip, offset, script.len(), $name)?;
            } else {
                ip += advance;
            }
            continue;
        }};
    }

    macro_rules! execute_ret {
        () => {{
            if let Some(frame) = call_stack.pop_and_restore()? {
                ip = restore_frame!(frame);
                while try_frames
                    .last_mut()
                    .is_some_and(|frame| frame.call_depth > call_stack.len())
                {
                    try_frames.pop();
                }
                true
            } else if running_initializer {
                restore_initializer_method_stack(
                    &mut method_initial_stack,
                    retained_initializer_method_stack_len,
                )?;
                complete_initializer_retaining_state(
                    host,
                    ip,
                    &mut method_initial_stack,
                    &mut static_fields,
                )?;
                stack = core::mem::take(&mut method_initial_stack);
                ip = initial_ip;
                locals = Vec::with_capacity(16);
                args = Vec::with_capacity(16);
                slots_initialized = false;
                try_frames = TryStack::new();
                call_stack = CallStack::new();
                pending_error = None;
                unwinding = false;
                previous_opcode_was_callt = false;
                running_initializer = false;
                item_budget = 0;
                reset_consumed_mutations(&mut consumed_mutations);
                true
            } else {
                false
            }
        }};
    }

    loop {
        if unwinding {
            unwinding = false;
            item_budget = 0;
            // Find the topmost frame capable of handling an uncaught exception.
            if let Some(frame_index) = try_frames.find_handler_index() {
                let frame_call_depth = try_frames
                    .get_mut(frame_index)
                    .map_or(call_stack.len(), |frame| frame.call_depth);
                while call_stack.len() > frame_call_depth {
                    if let Some(frame) = call_stack.pop_and_restore()? {
                        restore_frame!(frame);
                    }
                }
                while try_frames.len() > frame_index + 1 {
                    try_frames.pop();
                }
                let frame = try_frames
                    .get_mut(frame_index)
                    .ok_or_else(|| "missing try frame during exception unwind".to_string())?;
                match frame.state {
                    TryState::Try => {
                        if let Some(raw_catch_ip) = frame.catch_ip {
                            let catch_ip =
                                control::resolve_branch_target(raw_catch_ip, script.len(), "TRY")?;
                            frame.state = TryState::Catch;
                            let pending = pending_error.take().ok_or_else(|| {
                                "missing pending exception during exception unwind".to_string()
                            })?;
                            stack.push(pending.into_catch_item());
                            ip = catch_ip;
                            continue;
                        }
                        if let Some(raw_finally_ip) = frame.finally_ip {
                            let finally_ip = control::resolve_branch_target(
                                raw_finally_ip,
                                script.len(),
                                "TRY",
                            )?;
                            frame.state = TryState::Finally;
                            ip = finally_ip;
                            continue;
                        }
                        return Err("try frame has neither catch nor finally handler".to_string());
                    }
                    TryState::Catch => {
                        let raw_finally_ip = frame.finally_ip.ok_or_else(|| {
                            "selected catch frame without finally handler".to_string()
                        })?;
                        let finally_ip =
                            control::resolve_branch_target(raw_finally_ip, script.len(), "TRY")?;
                        frame.state = TryState::Finally;
                        ip = finally_ip;
                        continue;
                    }
                    TryState::Finally => {
                        return Err("cannot unwind directly into active finally frame".to_string());
                    }
                }
            } else {
                return Err(pending_error
                    .take()
                    .ok_or_else(|| "missing pending exception without try frame".to_string())?
                    .into_fault_message());
            }
        }

        // Stack overflow check: NeoVM faults when stack exceeds 2048 items.
        if stack.len() > MAX_STACK_SIZE {
            return Err("stack overflow".to_string());
        }
        // NeoVM also counts slot entries and the children of every compound
        // item towards that limit, including the slots of suspended call
        // frames. The recount walks every root on an explicit stack, so it is
        // exact at any nesting depth.
        //
        // Between two recounts the count can only grow by one item per
        // instruction, which is what `item_budget` tracks, so a count that
        // exceeds the limit is always caught before it can be hidden by
        // instructions that remove items. The last recount has to happen even
        // when the budget is left over: the script can end right after the
        // instruction that exceeds the limit.
        if item_budget == 0 || ip >= script.len() {
            let counted = if call_stack.len() == 0 {
                if stack.is_empty()
                    && locals.is_empty()
                    && args.is_empty()
                    && static_fields.is_empty()
                {
                    0
                } else {
                    counted_items(
                        [&stack[..], &locals[..], &args[..], &static_fields[..]],
                        MAX_STACK_SIZE,
                    )
                }
            } else {
                #[cfg(not(target_arch = "riscv32"))]
                let saved_frame_values: Vec<&[StackValue]> = call_stack.saved_values();
                #[cfg(target_arch = "riscv32")]
                let saved_frame_values: Vec<Vec<StackValue>> = call_stack.saved_values()?;
                let counted = counted_items(
                    [&stack[..], &locals[..], &args[..], &static_fields[..]]
                        .into_iter()
                        .chain(saved_frame_values.iter().map(|values| &values[..])),
                    MAX_STACK_SIZE,
                );
                #[cfg(target_arch = "riscv32")]
                for values in saved_frame_values {
                    release_values(values);
                }
                counted
            };
            if counted > MAX_STACK_SIZE {
                record_interpreter_ip(ip);
                return Err(ITEM_COUNT_ERROR.to_string());
            }
            item_budget = MAX_STACK_SIZE - counted;
        }

        if ip >= script.len() {
            if execute_ret!() {
                continue;
            }
            break;
        }

        let opcode = script[ip];
        if observes_instructions {
            if let Err(err) = host.on_instruction(opcode) {
                record_interpreter_ip(ip);
                return Err(err);
            }
            if opcode == NOP {
                previous_opcode_was_callt = false;
                ip += 1;
                continue;
            }
        } else {
            if opcode == NOP {
                previous_opcode_was_callt = false;
                let rest = &script[ip + 1..];
                let extra = rest.iter().take_while(|&&b| b == NOP).count();
                ip += 1 + extra;
                continue;
            }
            // Fused scalar idiom: `PUSH0..16 + PUSH0..16 + ADD + DROP` (0 net stack delta,
            // peak delta +2 <= item_budget and stack.len() + 2 <= MAX_STACK_SIZE, sum <= 32
            // never overflows i64).
            if (PUSH0..=PUSH16).contains(&opcode)
                && item_budget >= 2
                && stack.len() + 2 <= MAX_STACK_SIZE
            {
                let mut rest = &script[ip..];
                let mut consumed = 0usize;
                while let &[a, b, ADD, DROP, ..] = rest {
                    if (PUSH0..=PUSH16).contains(&a) && (PUSH0..=PUSH16).contains(&b) {
                        rest = &rest[4..];
                        consumed += 4;
                    } else {
                        break;
                    }
                }
                if consumed != 0 {
                    ip += consumed;
                    previous_opcode_was_callt = false;
                    continue;
                }
            }
        }
        item_budget = if may_add_several_items(opcode) {
            0
        } else {
            item_budget.saturating_sub(1)
        };
        let callt_result_pending_store = previous_opcode_was_callt;
        previous_opcode_was_callt = false;
        if let Some(advance) = fast_ops::try_fast_push(opcode, script, ip, &mut stack) {
            ip += advance;
            continue;
        }
        if fast_ops::try_fast_stack(opcode, &mut stack)
            || fast_ops::try_fast_numeric(opcode, &mut stack)
        {
            ip += 1;
            continue;
        }
        match opcode {
            PUSHINT8
            | PUSHINT16
            | PUSHINT32
            | PUSHINT64
            | PUSHINT128
            | PUSHINT256
            | PUSHT
            | PUSHF
            | PUSHNULL
            | PUSHDATA1
            | PUSHDATA2
            | PUSHDATA4
            | PUSHM1
            | PUSH0
            | PUSH1..=PUSH16
            | PUSHA => {
                apply_dispatch!(push_ops::execute(opcode, script, &mut ip, &mut stack)?);
            }
            // FLOW CONTROL OPCODES (0x21-0x40)
            JMP | JMP_L => jump_if!(opcode, "JMP", JMP_L, true),
            JMPIF | JMPIF_L => jump_if!(opcode, "JMPIF", JMPIF_L, pop_boolean(&mut stack)?),
            JMPEQ | JMPEQ_L => jump_if!(
                opcode,
                "JMPEQ",
                JMPEQ_L,
                pop_jump_comparison(&mut stack, comparison_rules::num_equal_values)?
            ),
            ABORT => {
                record_interpreter_ip(ip);
                // ABORT is uncatchable — always FAULT. Return via the Ok(Fault) channel
                // so we can attribute the faulting IP; the host converts this back to an
                // Err(String) at the FFI boundary (lib.rs fault-message override).
                return Ok(result_ops::fault_result(
                    &stack,
                    &locals,
                    ip,
                    "ABORT".to_string(),
                ));
            }
            ASSERT => {
                let value = pop_boolean(&mut stack)?;
                if !value {
                    record_interpreter_ip(ip);
                    // ASSERT is uncatchable — always FAULT. Same Ok(Fault) channel as ABORT
                    // so the faulting IP is preserved.
                    return Ok(result_ops::fault_result(
                        &stack,
                        &locals,
                        ip,
                        "ASSERT failed".to_string(),
                    ));
                }
            }
            SYSCALL => {
                record_interpreter_ip(ip);
                if ip + 5 > script.len() {
                    return Err("truncated SYSCALL operand".to_string());
                }

                let api = u32::from_le_bytes([
                    script[ip + 1],
                    script[ip + 2],
                    script[ip + 3],
                    script[ip + 4],
                ]);
                if let Err(e) = invoke_syscall(
                    host,
                    api,
                    ip,
                    &mut stack,
                    &mut args,
                    &mut locals,
                    &mut static_fields,
                    &mut consumed_mutations,
                    &mut ids,
                ) {
                    control::route_host_error(
                        e,
                        host.host_errors_are_fatal(),
                        &try_frames,
                        &mut pending_error,
                        &mut unwinding,
                    )?;
                    continue;
                }
                ip += 5;
                continue;
            }
            CALLT => {
                record_interpreter_ip(ip);
                if ip + 3 > script.len() {
                    return Err("truncated CALLT operand".to_string());
                }
                let token = u16::from_le_bytes([script[ip + 1], script[ip + 2]]);
                if let Err(e) = invoke_callt(
                    host,
                    token,
                    ip,
                    &mut stack,
                    &mut args,
                    &mut locals,
                    &mut static_fields,
                    &mut consumed_mutations,
                    &mut ids,
                ) {
                    control::route_host_error(
                        e,
                        host.host_errors_are_fatal(),
                        &try_frames,
                        &mut pending_error,
                        &mut unwinding,
                    )?;
                    continue;
                }
                previous_opcode_was_callt = true;
                ip += 3;
                continue;
            }
            NOP => {}
            DEPTH | DROP | DUP | SWAP | NIP | OVER | PICK | ROT | ROLL | REVERSE3 | REVERSE4
            | REVERSEN | TUCK | XDROP | CLEAR => {
                let dispatch = stack_ops::execute(opcode, &mut stack, semantics)?;
                if matches!(opcode, DUP | OVER | PICK | TUCK) {
                    item_budget = 0;
                }
                apply_dispatch!(dispatch);
            }
            // Slots: static fields, locals and arguments.
            INITSSLOT
            | INITSLOT
            | LDSFLD0..=LDSFLD6
            | LDSFLD
            | LDLOC0..=LDLOC6
            | LDLOC
            | STLOC0..=STLOC6
            | STSFLD0..=STSFLD6
            | STSFLD
            | STLOC
            | LDARG0..=LDARG6
            | LDARG
            | STARG0..=STARG6
            | STARG => {
                let dispatch = slot_ops::execute(
                    opcode,
                    script,
                    &mut ip,
                    &mut stack,
                    &mut locals,
                    &mut args,
                    &mut static_fields,
                    &mut slots_initialized,
                    &mut static_fields_initialized,
                    &mut ids,
                    callt_result_pending_store,
                )?;
                if matches!(
                    opcode,
                    LDSFLD0..=LDSFLD6 | LDSFLD | LDLOC0..=LDLOC6 | LDLOC | LDARG0..=LDARG6 | LDARG
                ) && stack.last().is_some_and(StackValue::is_compound)
                {
                    item_budget = 0;
                }
                apply_dispatch!(dispatch);
            }
            CAT | LEFT | NEWBUFFER | RIGHT | SUBSTR | MEMCPY => {
                apply_dispatch!(byte_ops::execute(
                    opcode,
                    &mut stack,
                    &mut ids,
                    &mut locals,
                    &mut args,
                    &mut static_fields,
                    &mut consumed_mutations,
                    call_stack.len() > 0,
                )?);
            }
            INVERT | AND | OR | XOR | NUMEQUAL | NUMNOTEQUAL | EQUAL | NOTEQUAL | LT | LE | GT
            | GE | SIGN | ABS | NEGATE | ADD | INC | SUB | POW | SQRT | MODMUL | MODPOW | SHL
            | SHR | NOT | MUL | DIV | MOD | DEC | BOOLAND | BOOLOR | NZ | MIN | MAX | WITHIN => {
                apply_dispatch!(numeric_ops::execute(
                    opcode,
                    &mut stack,
                    semantics,
                    &|left, right| host.interop_equals(left, right),
                )?);
            }
            PACKMAP | PACKSTRUCT | PACK | UNPACK | NEWARRAY0 | NEWARRAY | NEWARRAY_T
            | NEWSTRUCT0 | NEWSTRUCT | NEWMAP | SIZE | HASKEY | KEYS | VALUES | APPEND
            | PICKITEM | SETITEM | REMOVE | CLEARITEMS | POPITEM | CONVERT | REVERSEITEMS
            | ISTYPE | ISNULL => {
                apply_dispatch!(compound_ops::execute(
                    opcode,
                    script,
                    &mut ip,
                    &mut stack,
                    &mut ids,
                    &mut locals,
                    &mut args,
                    &mut static_fields,
                    &mut consumed_mutations,
                    call_stack.len() > 0,
                    &mut try_frames,
                    &mut pending_error,
                    &mut unwinding,
                    semantics,
                )?);
            }
            // EXCEPTION HANDLING OPCODES
            THROW => {
                record_interpreter_ip(ip);
                let msg = pop_item(&mut stack)?;
                let err_msg = match &msg {
                    StackValue::ByteString(bytes) | StackValue::Buffer(_, bytes) => {
                        match alloc::string::String::from_utf8(bytes.clone()) {
                            Ok(text) => format!("THROW: {text}"),
                            Err(_) => format!("THROW: {msg:?}"),
                        }
                    }
                    _ => format!("THROW: {msg:?}"),
                };
                if try_frames.is_empty() {
                    return Ok(result_ops::fault_result(&stack, &locals, ip, err_msg));
                }
                pending_error = Some(PendingException::thrown_value(msg));
                unwinding = true;
                continue;
            }
            CALL | CALL_L => {
                let (offset, advance) = read_offset(script, ip, opcode == CALL_L, "CALL")?;
                let target = ip as isize + offset;
                if target < 0 || target as usize > script.len() {
                    return Err("CALL target out of bounds".to_string());
                }
                let return_ip = ip + advance;
                enter_call!(return_ip);
                ip = target as usize;
                continue;
            }
            CALLA => {
                let item = pop_item(&mut stack)?;
                let StackValue::Pointer(offset) = item else {
                    return Err("CALLA expects a pointer".to_string());
                };
                if offset > script.len() {
                    return Err("CALLA target out of bounds".to_string());
                }
                let return_ip = ip + 1;
                enter_call!(return_ip);
                ip = offset;
                continue;
            }
            ABORTMSG => {
                record_interpreter_ip(ip);
                let msg_str = pop_abort_or_assert_message(&mut stack)?;
                let err_msg = format!("ABORTMSG is executed. Reason: {msg_str}");
                // ABORTMSG is uncatchable — always FAULT
                return Ok(result_ops::fault_result(&stack, &locals, ip, err_msg));
            }
            ASSERTMSG => {
                let msg_str = pop_abort_or_assert_message(&mut stack)?;
                let condition = pop_boolean(&mut stack)?;
                if !condition {
                    record_interpreter_ip(ip);
                    let err_msg =
                        format!("ASSERTMSG is executed with false result. Reason: {msg_str}");
                    // ASSERTMSG is uncatchable — always FAULT
                    return Ok(result_ops::fault_result(&stack, &locals, ip, err_msg));
                }
            }
            JMPIFNOT | JMPIFNOT_L => {
                jump_if!(opcode, "JMPIFNOT", JMPIFNOT_L, !pop_boolean(&mut stack)?)
            }
            JMPNE | JMPNE_L => jump_if!(
                opcode,
                "JMPNE",
                JMPNE_L,
                pop_jump_comparison(&mut stack, comparison_rules::num_not_equal_values)?
            ),
            JMPGT | JMPGT_L => jump_if!(
                opcode,
                "JMPGT",
                JMPGT_L,
                pop_jump_comparison(&mut stack, comparison_rules::strict_greater_than_values)?
            ),
            JMPGE | JMPGE_L => jump_if!(
                opcode,
                "JMPGE",
                JMPGE_L,
                pop_jump_comparison(&mut stack, comparison_rules::strict_greater_or_equal_values)?
            ),
            JMPLT | JMPLT_L => jump_if!(
                opcode,
                "JMPLT",
                JMPLT_L,
                pop_jump_comparison(&mut stack, comparison_rules::strict_less_than_values)?
            ),
            JMPLE | JMPLE_L => jump_if!(
                opcode,
                "JMPLE",
                JMPLE_L,
                pop_jump_comparison(&mut stack, comparison_rules::strict_less_or_equal_values)?
            ),
            RET => {
                if execute_ret!() {
                    continue;
                }
                break;
            }
            TRY => {
                ip = control::enter_try_short(script, ip, call_stack.len(), &mut try_frames)?;
                continue;
            }
            ENDTRY => {
                ip = control::end_try_short(script, ip, call_stack.len(), &mut try_frames)?;
                continue;
            }
            TRY_L => {
                ip = control::enter_try_long(script, ip, call_stack.len(), &mut try_frames)?;
                continue;
            }
            ENDTRY_L => {
                ip = control::end_try_long(script, ip, call_stack.len(), &mut try_frames)?;
                continue;
            }
            ENDFINALLY => {
                ip = control::end_finally(
                    script.len(),
                    ip,
                    call_stack.len(),
                    &mut try_frames,
                    &pending_error,
                    &mut unwinding,
                )?;
                continue;
            }
            other => {
                return Err(format!("unsupported opcode 0x{other:02x}"));
            }
        }
        ip += 1;
    }

    Ok(result_ops::finish_halt_result(
        stack,
        locals,
        args,
        static_fields,
        method_initial_stack,
        consumed_mutations,
        pending_error,
        result_stack_limit,
    ))
}

fn pop_jump_comparison(
    stack: &mut Vec<StackValue>,
    compare: fn(&AbiStackValue, &AbiStackValue) -> Result<bool, String>,
) -> Result<bool, String> {
    let right = pop_item(stack)?;
    let left = pop_item(stack)?;
    compare(&to_abi_value(&left), &to_abi_value(&right))
}
