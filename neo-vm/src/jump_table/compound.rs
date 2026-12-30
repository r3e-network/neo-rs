//! Compound operations for the Neo Virtual Machine.
//!
//! This module provides the compound operation handlers for the Neo VM.

use crate::Instruction;
use crate::OpCode;
use crate::error::VmError;
use crate::error::VmResult;
use crate::execution_engine::ExecutionEngine;
use crate::jump_table::{JumpTable, register_jump_handlers};
use crate::reference_counter::{add_raw_stack_references, remove_raw_stack_references};
use crate::run_stats::StackItemType;
use crate::stack_item::{Array, Map, StackItem, Struct};
use num_traits::ToPrimitive;

mod build;
mod items;

use build::{
    new_array, new_array_t, new_array0, new_map, new_struct, new_struct0, pack, pack_map,
    pack_struct, unpack,
};
pub(crate) use items::pick_item_with_host;
use items::{
    append, clear_items, has_key, keys, pick_item, pop_item, remove, reverse, size, values,
};

/// What the reference counter needs to know about `item`. A compound item
/// shares its storage with the clone; any other item only adds one to the
/// count, so its payload is not copied.
fn counted(item: &StackItem) -> StackItem {
    match item {
        StackItem::Array(_) | StackItem::Struct(_) | StackItem::Map(_) => item.clone(),
        _ => StackItem::Null,
    }
}

#[inline(never)]
fn ensure_pre_gorgon_int32_index(
    engine: &ExecutionEngine,
    index: &num_bigint::BigInt,
) -> VmResult<()> {
    if engine.limits().pre_gorgon_collection_semantics && index.to_i32().is_none() {
        return Err(VmError::invalid_operation_msg(
            "Arithmetic operation resulted in an overflow.",
        ));
    }
    Ok(())
}

fn collection_stack_item(value: Result<crate::StackValue, String>) -> VmResult<StackItem> {
    StackItem::try_from(value.map_err(VmError::invalid_operation_msg)?)
}

fn byte_sequence_key_value(key: &StackItem) -> VmResult<crate::StackValue> {
    let index = key
        .as_int()?
        .to_i32()
        .ok_or_else(|| VmError::invalid_operation_msg("Invalid index"))?;
    Ok(crate::StackValue::Integer(i64::from(index)))
}

fn byte_sequence_has_key(
    value: crate::StackValue,
    key: &StackItem,
    pre_gorgon: bool,
    max_item_size: u32,
) -> VmResult<bool> {
    let key = byte_sequence_key_value(key)?;
    let limit = (!pre_gorgon).then_some(max_item_size as usize);
    crate::semantics::collections::has_key_with_limit(&value, &key, limit)
        .map_err(VmError::invalid_operation_msg)
}

fn byte_sequence_has_key_fast(
    key: &StackItem,
    pre_gorgon: bool,
    max_item_size: u32,
) -> Option<VmResult<usize>> {
    let v = key.try_to_i64()?;
    let Ok(index) = i32::try_from(v) else {
        return Some(Err(VmError::invalid_operation_msg("Invalid index")));
    };
    if index < 0 {
        return Some(Err(VmError::invalid_operation_msg(
            "HASKEY: negative index",
        )));
    }
    if !pre_gorgon && i64::from(index) >= i64::from(max_item_size) {
        return Some(Err(VmError::invalid_operation_msg(
            "HASKEY: index exceeds MaxItemSize",
        )));
    }
    Some(Ok(index as usize))
}

/// Post-Gorgon HASKEY rejects indices at/above `MaxItemSize`; pre-Gorgon only
/// rejects negative values (Neo PR #543). Arrays/structs must follow the same
/// rule as ByteString/Buffer.
fn has_key_collection_index(
    key: &StackItem,
    pre_gorgon: bool,
    max_item_size: u32,
    type_name: &str,
) -> VmResult<usize> {
    let index = match key.try_to_i64() {
        Some(v) => i32::try_from(v)
            .map_err(|_| VmError::invalid_operation_msg(format!("Invalid {type_name} index")))?,
        None => key
            .as_int()?
            .to_i32()
            .ok_or_else(|| VmError::invalid_operation_msg(format!("Invalid {type_name} index")))?,
    };
    if index < 0 {
        return Err(VmError::invalid_operation_msg(format!(
            "HASKEY: negative {type_name} index"
        )));
    }
    if !pre_gorgon && i64::from(index) >= i64::from(max_item_size) {
        return Err(VmError::invalid_operation_msg(
            "HASKEY: index exceeds MaxItemSize",
        ));
    }
    usize::try_from(index)
        .map_err(|_| VmError::invalid_operation_msg(format!("Invalid {type_name} index")))
}

fn pick_byte_sequence_item(value: crate::StackValue, index: usize) -> VmResult<StackItem> {
    let key = crate::StackValue::Integer(
        i64::try_from(index).map_err(|_| VmError::invalid_operation_msg("Invalid index"))?,
    );
    StackItem::try_from(
        crate::semantics::collections::pick_item(&value, &key)
            .map_err(VmError::invalid_operation_msg)?,
    )
}

/// Formats a map key for a not-found diagnostic, matching C# `ByteString.ToString()`,
/// `Boolean.ToString()`, and `Integer.ToString()`.
fn key_text(key: &StackItem) -> String {
    match key {
        StackItem::Integer(integer) => integer.to_string(),
        StackItem::Boolean(boolean) => if *boolean { "True" } else { "False" }.to_string(),
        StackItem::ByteString(bytes) => match std::str::from_utf8(bytes) {
            Ok(s) => format!("\"{s}\""),
            Err(_) => format!("\"Base64: {}\"", neo_cryptography::Base64::encode(bytes)),
        },
        _ => format!("{key:?}"),
    }
}

/// Turns a handler failure into a throw while keeping the instruction's
/// `RunStats` complete.
///
/// C# v3.11.2 `PICKITEM`/`SETITEM` call `ExecuteThrow(engine, message, out int
/// refsDelta)` inside the handler and add the unwind's reference delta to the
/// snapshots they already collected, so the post-instruction hook prices the
/// opcode with that delta included. `refs_before_throw` is the handler-side
/// portion of the opcode's reference delta: `r1 - r3` for PICKITEM and
/// `(r1 - r2) + (r3 - r2) + (r3 - r4)` for SETITEM. v3.11.2 always raises the
/// script-visible exception this way (no `CatchEngineExceptions` gate); when
/// no catch block exists, `ExecuteThrow` faults the engine with
/// `VMUnhandledException`.
fn throw_counted(
    engine: &mut ExecutionEngine,
    refs_before_throw: i64,
    message: String,
    host: Option<&mut dyn crate::interop_service::InteropHost>,
) -> VmResult<()> {
    // neo-vm v3.11.5 ExecuteThrowNewItem: add 1 stack reference to the newly
    // created exception, transfer it into ExecuteThrow, and account for +1 in
    // refsDelta.
    let exception = StackItem::from_byte_string(message.into_bytes());
    match engine.execute_throw_new_item_counted_with_host(exception, host) {
        Ok(refs_delta) => {
            engine.collect_ref_delta(refs_before_throw + refs_delta);
            Ok(())
        }
        Err(err) => Err(err),
    }
}

/// Registers the compound operation handlers.
pub fn register_handlers(jump_table: &mut JumpTable) {
    register_jump_handlers![
        jump_table;
        OpCode::NEWARRAY0 => new_array0,
        OpCode::NEWARRAY => new_array,
        OpCode::NEWARRAY_T => new_array_t,
        OpCode::NEWSTRUCT0 => new_struct0,
        OpCode::NEWSTRUCT => new_struct,
        OpCode::NEWMAP => new_map,
        OpCode::APPEND => append,
        OpCode::REVERSEITEMS => reverse,
        OpCode::REMOVE => remove,
        OpCode::CLEARITEMS => clear_items,
        OpCode::POPITEM => pop_item,
        OpCode::HASKEY => has_key,
        OpCode::KEYS => keys,
        OpCode::VALUES => values,
        OpCode::PACKMAP => pack_map,
        OpCode::PACKSTRUCT => pack_struct,
        OpCode::PACK => pack,
        OpCode::UNPACK => unpack,
        OpCode::PICKITEM => pick_item,
        OpCode::SETITEM => set_item,
        OpCode::SIZE => size,
    ];
}

/// The byte a `SETITEM` value denotes, or the C# fault for a non-byte value.
///
/// Pre-`HF_Huyao` (`SetItem_Before606`), .NET's `(byte)(BigInteger)` checked cast
/// faulted on negative values (`-128..=-1`). Post-`HF_Huyao` (Neo.VM PR #606),
/// `-128..=255` are accepted via `(byte)(sbyte)`.
fn set_item_byte(value: &StackItem, opcode: OpCode, allow_signed: bool) -> VmResult<u8> {
    let not_primitive = || {
        VmError::invalid_operation_msg(format!(
            "Only primitive type values can be set in Buffer in {opcode:?}."
        ))
    };
    let byte = if let Some(v) = value.try_to_i64() {
        i32::try_from(v).map_err(|_| not_primitive())?
    } else {
        value
            .as_integer()
            .map_err(|_| not_primitive())?
            .to_i32()
            .ok_or_else(not_primitive)?
    };
    let min = if allow_signed { i32::from(i8::MIN) } else { 0 };
    if !(min..=i32::from(u8::MAX)).contains(&byte) {
        return Err(VmError::invalid_operation_msg(format!(
            "Overflow in {opcode:?}, {byte} is not a byte type."
        )));
    }
    Ok(byte as u8)
}

/// Implements the SETITEM operation.
fn set_item(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    set_item_with_host(engine, instruction, None)
}

pub(crate) fn set_item_with_host(
    engine: &mut ExecutionEngine,
    instruction: &Instruction,
    host: Option<&mut dyn crate::interop_service::InteropHost>,
) -> VmResult<()> {
    let limits = *engine.limits();
    let r1 = engine.reference_count();

    // C# v3.11.2 pops the value without releasing its reference; for a struct
    // that reference moves onto the clone instead.
    let value = engine.pop_no_ref()?;
    let mut cloned_items = 0i64;
    let mut r2 = r1;
    let item = if let StackItem::Struct(structure) = &value {
        engine.reference_counter().remove_stack_reference(&value);
        r2 = engine.reference_count();
        let (clone, cloned) = structure.clone_with_limits_counted(&limits)?;
        cloned_items = cloned;
        let clone = StackItem::Struct(clone);
        engine.reference_counter().add_stack_reference(&clone, 1);
        clone
    } else {
        value
    };
    let r3 = engine.reference_count();
    let key = engine.pop()?;
    let collection = engine.pop()?;

    match collection {
        StackItem::Array(array) => {
            let idx_opt = match key.try_to_i64() {
                Some(v) => usize::try_from(v).ok(),
                None => key.as_integer()?.to_usize(),
            };
            let inserts_compound = matches!(
                item,
                StackItem::Array(_) | StackItem::Struct(_) | StackItem::Map(_)
            );
            let outcome = match idx_opt {
                Some(idx) => array.replace_at_with_ref_status(idx, item, inserts_compound)?,
                None => crate::stack_item::compound::ReplaceOutcome::OutOfRange {
                    item,
                    len: array.len(),
                },
            };
            match outcome {
                crate::stack_item::compound::ReplaceOutcome::Replaced {
                    stack_referenced,
                    replaced,
                    item_ref,
                } => {
                    if stack_referenced {
                        engine.reference_counter().remove_stack_reference(&replaced);
                    } else {
                        engine.reference_counter().remove_stack_reference(&item_ref);
                    }
                    if inserts_compound {
                        engine
                            .reference_counter()
                            .track_compound(&StackItem::Array(array.clone()));
                    }
                }
                crate::stack_item::compound::ReplaceOutcome::DeferredCompound {
                    displaced,
                    item,
                } => {
                    let idx = idx_opt.expect("deferred compound has valid index");
                    engine
                        .reference_counter()
                        .remove_stack_reference(&displaced);
                    array.set(idx, item)?;
                    if inserts_compound {
                        engine
                            .reference_counter()
                            .track_compound(&StackItem::Array(array.clone()));
                    }
                }
                crate::stack_item::compound::ReplaceOutcome::OutOfRange { item, len } => {
                    engine.reference_counter().remove_stack_reference(&item);
                    let r4 = engine.reference_count();
                    let message = if engine.limits().exception_message_format
                        == crate::ExceptionMessageFormat::Debug
                    {
                        let index = key.as_integer()?;
                        format!("The index of VMArray is out of range, {index}/[0, {len}).")
                    } else {
                        "The index of array is out of range.".to_string()
                    };
                    throw_counted(engine, (r1 - r2) + (r3 - r2) + (r3 - r4), message, host)?;
                    engine.collect_cloned_items(cloned_items);
                    return Ok(());
                }
            }
        }
        StackItem::Struct(structure) => {
            let idx_opt = match key.try_to_i64() {
                Some(v) => usize::try_from(v).ok(),
                None => key.as_integer()?.to_usize(),
            };
            let inserts_compound = matches!(
                item,
                StackItem::Array(_) | StackItem::Struct(_) | StackItem::Map(_)
            );
            let outcome = match idx_opt {
                Some(idx) => structure.replace_at_with_ref_status(idx, item, inserts_compound)?,
                None => crate::stack_item::compound::ReplaceOutcome::OutOfRange {
                    item,
                    len: structure.len(),
                },
            };
            match outcome {
                crate::stack_item::compound::ReplaceOutcome::Replaced {
                    stack_referenced,
                    replaced,
                    item_ref,
                } => {
                    if stack_referenced {
                        engine.reference_counter().remove_stack_reference(&replaced);
                    } else {
                        engine.reference_counter().remove_stack_reference(&item_ref);
                    }
                    if inserts_compound {
                        engine
                            .reference_counter()
                            .track_compound(&StackItem::Struct(structure.clone()));
                    }
                }
                crate::stack_item::compound::ReplaceOutcome::DeferredCompound {
                    displaced,
                    item,
                } => {
                    let idx = idx_opt.expect("deferred compound has valid index");
                    engine
                        .reference_counter()
                        .remove_stack_reference(&displaced);
                    structure.set(idx, item)?;
                    if inserts_compound {
                        engine
                            .reference_counter()
                            .track_compound(&StackItem::Struct(structure.clone()));
                    }
                }
                crate::stack_item::compound::ReplaceOutcome::OutOfRange { item, len } => {
                    engine.reference_counter().remove_stack_reference(&item);
                    let r4 = engine.reference_count();
                    let message = if engine.limits().exception_message_format
                        == crate::ExceptionMessageFormat::Debug
                    {
                        let index = key.as_integer()?;
                        format!("The index of VMArray is out of range, {index}/[0, {len}).")
                    } else {
                        "The index of array is out of range.".to_string()
                    };
                    throw_counted(engine, (r1 - r2) + (r3 - r2) + (r3 - r4), message, host)?;
                    engine.collect_cloned_items(cloned_items);
                    return Ok(());
                }
            }
        }
        StackItem::Map(map) => {
            let inserts_compound = matches!(
                item,
                StackItem::Array(_) | StackItem::Struct(_) | StackItem::Map(_)
            );
            match map.set_with_ref_status(key, item, inserts_compound)? {
                crate::stack_item::map::MapSetOutcome::Updated {
                    stack_referenced,
                    replaced,
                    item_ref,
                } => {
                    if stack_referenced {
                        let reference_counter = engine.reference_counter();
                        match replaced {
                            Some(prev) => reference_counter.remove_stack_reference(&prev),
                            // Map keys are always primitives, so adding one stack reference is a pure count increment.
                            None => reference_counter.add_stack_reference(&StackItem::Null, 1),
                        }
                    } else {
                        engine.reference_counter().remove_stack_reference(&item_ref);
                    }
                }
                crate::stack_item::map::MapSetOutcome::DeferredCompound {
                    key,
                    value,
                    displaced,
                } => {
                    engine
                        .reference_counter()
                        .remove_stack_reference(&displaced);
                    map.set(key, value)?;
                }
            }
            if inserts_compound {
                engine
                    .reference_counter()
                    .track_compound(&StackItem::Map(map.clone()));
            }
        }
        StackItem::Buffer(buffer) => {
            // The value's reference is released before the range check.
            engine.reference_counter().remove_stack_reference(&item);
            let idx_opt = match key.try_to_i64() {
                Some(v) => usize::try_from(v).ok(),
                None => key.as_integer()?.to_usize(),
            };
            match idx_opt {
                Some(idx) if idx < buffer.len() => {
                    buffer.set(idx, set_item_byte(&item, instruction.opcode(), true)?)?;
                }
                _ => {
                    let r4 = engine.reference_count();
                    let message = if engine.limits().exception_message_format
                        == crate::ExceptionMessageFormat::Debug
                    {
                        let index = key.as_integer()?;
                        format!(
                            "The index of Buffer is out of range, {index}/[0, {count}).",
                            count = buffer.len()
                        )
                    } else {
                        "The index of buffer is out of range.".to_string()
                    };
                    throw_counted(engine, (r1 - r2) + (r3 - r2) + (r3 - r4), message, host)?;
                    engine.collect_cloned_items(cloned_items);
                    return Ok(());
                }
            }
        }
        _ => {
            return Err(VmError::invalid_type_simple(
                "Expected Array, Struct, Map, or Buffer",
            ));
        }
    }

    engine.collect_ref_delta((r1 - r2) + (r3 - r2) + (r3 - engine.reference_count()));
    engine.collect_cloned_items(cloned_items);

    Ok(())
}

/// Implements the SETITEM operation before neo-vm PR #606, the jump table
/// every height below `HF_Huyao` runs (C# `SetItem_Before606`).
///
/// The pre-606 behaviour releases the popped value's stack reference through
/// the regular pop, clones structs without touching the reference counter,
/// only adjusts references when the target collection is itself stack
/// referenced, and never feeds `RunStats` (the unwind's reference delta is
/// discarded). Pre-Gorgon heights ran the semantically equivalent
/// `SetItem_Before543`, so one variant covers every pre-Huyao height.
pub(crate) fn set_item_before_606(
    engine: &mut ExecutionEngine,
    instruction: &Instruction,
) -> VmResult<()> {
    set_item_before_606_with_host(engine, instruction, None)
}

pub(crate) fn set_item_before_606_with_host(
    engine: &mut ExecutionEngine,
    instruction: &Instruction,
    host: Option<&mut dyn crate::interop_service::InteropHost>,
) -> VmResult<()> {
    let limits = *engine.limits();

    let popped = engine.pop()?;
    let value = if let StackItem::Struct(structure) = &popped {
        StackItem::Struct(structure.clone_with_limits(&limits)?)
    } else {
        popped
    };
    let key = engine.pop()?;
    let collection = engine.pop()?;

    match collection {
        StackItem::Array(array) => {
            let index = key.as_integer()?;
            match index.to_usize() {
                Some(idx) if idx < array.len() => {
                    if array.is_stack_referenced() {
                        let replaced = array
                            .get(idx)
                            .ok_or_else(|| VmError::invalid_operation_msg("Index out of range"))?;
                        engine.reference_counter().remove_stack_reference(&replaced);
                    }
                    if matches!(
                        value,
                        StackItem::Array(_) | StackItem::Struct(_) | StackItem::Map(_)
                    ) {
                        engine
                            .reference_counter()
                            .track_compound(&StackItem::Array(array.clone()));
                    }
                    array.set(idx, value)?;
                    // C# re-evaluates `IsStackReferenced` after storing: the
                    // removal above drops the array's own last stack
                    // reference when it replaced itself.
                    if array.is_stack_referenced() {
                        let stored = array
                            .get(idx)
                            .ok_or_else(|| VmError::invalid_operation_msg("Index out of range"))?;
                        engine.reference_counter().add_stack_reference(&stored, 1);
                    }
                }
                _ => {
                    ensure_pre_gorgon_int32_index(engine, &index)?;
                    let exception = StackItem::from_byte_string(
                        format!(
                            "The index of VMArray is out of range, {index}/[0, {count}).",
                            count = array.len()
                        )
                        .into_bytes(),
                    );
                    // C# discards the unwind's reference delta (`out int _`).
                    return engine
                        .execute_throw_new_item_counted_with_host(exception, host)
                        .map(|_| ());
                }
            }
        }
        StackItem::Struct(structure) => {
            let index = key.as_integer()?;
            match index.to_usize() {
                Some(idx) if idx < structure.len() => {
                    if structure.is_stack_referenced() {
                        let replaced = structure.get(idx)?;
                        engine.reference_counter().remove_stack_reference(&replaced);
                    }
                    if matches!(
                        value,
                        StackItem::Array(_) | StackItem::Struct(_) | StackItem::Map(_)
                    ) {
                        engine
                            .reference_counter()
                            .track_compound(&StackItem::Struct(structure.clone()));
                    }
                    structure.set(idx, value)?;
                    if structure.is_stack_referenced() {
                        let stored = structure.get(idx)?;
                        engine.reference_counter().add_stack_reference(&stored, 1);
                    }
                }
                _ => {
                    ensure_pre_gorgon_int32_index(engine, &index)?;
                    let exception = StackItem::from_byte_string(
                        format!(
                            "The index of VMArray is out of range, {index}/[0, {count}).",
                            count = structure.len()
                        )
                        .into_bytes(),
                    );
                    return engine
                        .execute_throw_new_item_counted_with_host(exception, host)
                        .map(|_| ());
                }
            }
        }
        StackItem::Map(map) => {
            if map.is_stack_referenced() {
                let reference_counter = engine.reference_counter();
                match map.try_get(&key)? {
                    Some(replaced) => reference_counter.remove_stack_reference(&replaced),
                    None => reference_counter.add_stack_reference(&key, 1),
                }
                reference_counter.add_stack_reference(&value, 1);
            }
            if matches!(
                value,
                StackItem::Array(_) | StackItem::Struct(_) | StackItem::Map(_)
            ) {
                engine
                    .reference_counter()
                    .track_compound(&StackItem::Map(map.clone()));
            }
            map.set(key, value)?;
        }
        StackItem::Buffer(buffer) => {
            let index = key.as_integer()?;
            match index.to_usize() {
                Some(idx) if idx < buffer.len() => {
                    let allow_signed = engine.limits().pre_gorgon_collection_semantics;
                    buffer.set(
                        idx,
                        set_item_byte(&value, instruction.opcode(), allow_signed)?,
                    )?;
                }
                _ => {
                    ensure_pre_gorgon_int32_index(engine, &index)?;
                    let exception = StackItem::from_byte_string(
                        format!(
                            "The index of Buffer is out of range, {index}/[0, {count}).",
                            count = buffer.len()
                        )
                        .into_bytes(),
                    );
                    return engine
                        .execute_throw_new_item_counted_with_host(exception, host)
                        .map(|_| ());
                }
            }
        }
        _ => {
            return Err(VmError::invalid_type_simple(
                "Expected Array, Struct, Map, or Buffer",
            ));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::script::Script;
    use crate::script_builder::ScriptBuilder;
    use crate::{ExecutionEngineLimits, VmState};
    use num_bigint::BigInt;

    #[test]
    fn pre_gorgon_pickitem_and_setitem_fault_uncatchably_on_int32_overflow() {
        fn build_pickitem_try_script() -> Vec<u8> {
            // TRY -> catch(+9) -> finally(0) ; PUSH array[1] ; PUSH 2^40 ; PICKITEM ; ENDTRY(+7) ; CATCH: DROP ; PUSH 99 ; ENDTRY(+2) ; RET
            let mut sb = ScriptBuilder::new();
            let mut body = ScriptBuilder::new();
            body.emit_push_int(1);
            body.emit_push_int(1);
            body.emit_opcode(OpCode::PACK);
            body.emit_push_bigint(BigInt::from(1i64 << 40)).unwrap();
            body.emit_opcode(OpCode::PICKITEM);
            let body_bytes = body.to_array();

            let catch_body = vec![OpCode::DROP.byte(), OpCode::PUSH1.byte()];
            // TRY offset layout: catch at body + 2 (ENDTRY) + 2, finally = 0
            let catch_offset = (3 + body_bytes.len() + 2) as i8;
            let end_offset = (2 + catch_body.len() + 2) as i8;
            sb.emit_raw(&[OpCode::TRY.byte(), catch_offset as u8, 0]);
            sb.emit_raw(&body_bytes);
            sb.emit_raw(&[OpCode::ENDTRY.byte(), end_offset as u8]);
            sb.emit_raw(&catch_body);
            sb.emit_raw(&[OpCode::ENDTRY.byte(), 2]);
            sb.emit_opcode(OpCode::RET);
            sb.to_array()
        }

        fn build_setitem_try_script() -> Vec<u8> {
            let mut sb = ScriptBuilder::new();
            let mut body = ScriptBuilder::new();
            body.emit_push_int(1);
            body.emit_push_int(1);
            body.emit_opcode(OpCode::PACK);
            body.emit_push_bigint(BigInt::from(1i64 << 40)).unwrap();
            body.emit_push_int(2);
            body.emit_opcode(OpCode::SETITEM);
            let body_bytes = body.to_array();

            let catch_body = vec![OpCode::DROP.byte(), OpCode::PUSH1.byte()];
            let catch_offset = (3 + body_bytes.len() + 2) as i8;
            let end_offset = (2 + catch_body.len() + 2) as i8;
            sb.emit_raw(&[OpCode::TRY.byte(), catch_offset as u8, 0]);
            sb.emit_raw(&body_bytes);
            sb.emit_raw(&[OpCode::ENDTRY.byte(), end_offset as u8]);
            sb.emit_raw(&catch_body);
            sb.emit_raw(&[OpCode::ENDTRY.byte(), 2]);
            sb.emit_opcode(OpCode::RET);
            sb.to_array()
        }

        for script_bytes in [build_pickitem_try_script(), build_setitem_try_script()] {
            // Pre-Gorgon: uncaught OverflowException -> FAULT.
            let pre_limits = ExecutionEngineLimits {
                pre_gorgon_collection_semantics: true,
                ..ExecutionEngineLimits::default()
            };
            let mut pre_engine = ExecutionEngine::new_with_limits(
                Some(JumpTable::not_huyao()),
                crate::ReferenceCounter::new(),
                pre_limits,
            );
            pre_engine
                .load_script(Script::new_relaxed(script_bytes.clone()), -1, 0)
                .unwrap();
            assert_eq!(pre_engine.execute(), VmState::FAULT);

            // Post-Gorgon: caught by TRY/CATCH -> HALT.
            let post_limits = ExecutionEngineLimits {
                pre_gorgon_collection_semantics: false,
                ..ExecutionEngineLimits::default()
            };
            let mut post_engine = ExecutionEngine::new_with_limits(
                Some(JumpTable::default()),
                crate::ReferenceCounter::new(),
                post_limits,
            );
            post_engine
                .load_script(Script::new_relaxed(script_bytes), -1, 0)
                .unwrap();
            assert_eq!(post_engine.execute(), VmState::HALT);
        }
    }

    #[test]
    fn cyclic_setitem_matches_v3115_refcount() {
        // Array: A=[A]; A[0]=9 -> RC=1, RefDelta=3
        let mut arr_script = ScriptBuilder::new();
        arr_script
            .emit_push_int(1)
            .emit_opcode(OpCode::NEWARRAY)
            .emit_opcode(OpCode::DUP)
            .emit_push_int(0)
            .emit_opcode(OpCode::OVER)
            .emit_opcode(OpCode::SETITEM)
            .emit_push_int(0)
            .emit_push_int(9)
            .emit_opcode(OpCode::SETITEM)
            .emit_opcode(OpCode::RET);
        let mut eng = ExecutionEngine::new(None);
        eng.load_script(Script::new_relaxed(arr_script.to_array()), -1, 0)
            .unwrap();
        assert_eq!(eng.execute(), VmState::HALT);
        assert_eq!(eng.reference_count(), 1);

        // Map: M={0:M}; M[0]=9 -> RC=1, RefDelta=4
        let mut map_script = ScriptBuilder::new();
        map_script
            .emit_opcode(OpCode::NEWMAP)
            .emit_opcode(OpCode::DUP)
            .emit_push_int(0)
            .emit_opcode(OpCode::OVER)
            .emit_opcode(OpCode::SETITEM)
            .emit_push_int(0)
            .emit_push_int(9)
            .emit_opcode(OpCode::SETITEM)
            .emit_opcode(OpCode::RET);
        let mut eng = ExecutionEngine::new(None);
        eng.load_script(Script::new_relaxed(map_script.to_array()), -1, 0)
            .unwrap();
        assert_eq!(eng.execute(), VmState::HALT);
        assert_eq!(eng.reference_count(), 1);

        // Indirect Struct cycle: A=[S'], S'=[A] where S' is a clone of S=[A]; S'[0]=9 -> RC=1
        let mut st_script = ScriptBuilder::new();
        st_script
            .emit_push_int(1)
            .emit_opcode(OpCode::NEWARRAY) // [A]
            .emit_push_int(1)
            .emit_opcode(OpCode::NEWSTRUCT) // [A, S]
            .emit_opcode(OpCode::DUP) // [A, S, S]
            .emit_push_int(0) // [A, S, S, 0]
            .emit_push_int(3)
            .emit_opcode(OpCode::PICK) // [A, S, S, 0, A]
            .emit_opcode(OpCode::SETITEM) // [A, S]  (S=[A])
            .emit_opcode(OpCode::OVER) // [A, S, A]
            .emit_push_int(0) // [A, S, A, 0]
            .emit_push_int(2)
            .emit_opcode(OpCode::PICK) // [A, S, A, 0, S]
            .emit_opcode(OpCode::SETITEM) // [A, S]  (A=[S'], S'=[A])
            .emit_opcode(OpCode::DROP) // [A]
            .emit_push_int(0)
            .emit_opcode(OpCode::PICKITEM) // [S']
            .emit_push_int(0)
            .emit_push_int(9)
            .emit_opcode(OpCode::SETITEM)
            .emit_opcode(OpCode::RET);
        let mut eng = ExecutionEngine::new(None);
        eng.load_script(Script::new_relaxed(st_script.to_array()), -1, 0)
            .unwrap();
        assert_eq!(eng.execute(), VmState::HALT);
        assert_eq!(eng.reference_count(), 1);

        // Repeated cyclic Array overwrite with 1000-element arrays must exceed MaxStackSize (2048).
        let mut fault_script = ScriptBuilder::new();
        fault_script.emit_push_int(1).emit_opcode(OpCode::NEWARRAY);
        for _ in 0..3 {
            fault_script
                .emit_opcode(OpCode::DUP)
                .emit_push_int(0)
                .emit_opcode(OpCode::OVER)
                .emit_opcode(OpCode::SETITEM)
                .emit_push_int(0)
                .emit_push_int(1000)
                .emit_opcode(OpCode::NEWARRAY)
                .emit_opcode(OpCode::SETITEM);
        }
        fault_script.emit_opcode(OpCode::RET);
        let mut eng = ExecutionEngine::new(None);
        eng.load_script(Script::new_relaxed(fault_script.to_array()), -1, 0)
            .unwrap();
        assert_eq!(eng.execute(), VmState::FAULT);
    }
}
