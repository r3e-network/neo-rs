use super::super::api::InterpreterSemantics;
use super::super::helpers::*;
use super::super::opcodes::*;
use super::super::runtime_types::{
    CompoundIds, NESTING_DEPTH_ERROR, StackValue, contains_compound_id, ensure_nestable,
};
use super::super::state::{MAX_STACK_SIZE, PendingException, TryStack, commit_collection_update};
use super::control::Dispatch;
use crate::{
    new_array_default_value_for_neovm_type_tag, semantics::collections as collection_rules,
};
use alloc::{
    format,
    string::{String, ToString},
    vec,
    vec::Vec,
};

/// An `Array` or `Struct` taken out of its stack slot. Both variants carry the
/// same fields; `structure` remembers which one to rebuild.
struct Sequence {
    id: u64,
    items: Vec<StackValue>,
    structure: bool,
}

impl Sequence {
    /// Takes the elements of `value`, leaving it empty. `None` for any other variant.
    fn take(value: &mut StackValue) -> Option<Self> {
        match value {
            StackValue::Array(id, items) => Some(Self {
                id: *id,
                items: core::mem::take(items),
                structure: false,
            }),
            StackValue::Struct(id, items) => Some(Self {
                id: *id,
                items: core::mem::take(items),
                structure: true,
            }),
            _ => None,
        }
    }

    /// Rebuilds the same variant around the elements.
    fn rebuild(self) -> StackValue {
        if self.structure {
            StackValue::Struct(self.id, self.items)
        } else {
            StackValue::Array(self.id, self.items)
        }
    }

    /// The variant name, for error messages.
    fn kind(&self) -> &'static str {
        if self.structure { "struct" } else { "array" }
    }
}

/// Rejects a PACK-family operand run when wrapping it in one more compound
/// would nest past the limit. Runs before anything is popped, so the value
/// that would be too deep is never built.
fn ensure_operands_nestable(operands: &[StackValue]) -> Result<(), String> {
    if operands
        .iter()
        .any(|operand| ensure_nestable(operand).is_err())
    {
        return Err(NESTING_DEPTH_ERROR.to_string());
    }
    Ok(())
}

/// Pops the count operand of `opcode` and bounds it by [`MAX_STACK_SIZE`].
fn pop_bounded_count(stack: &mut Vec<StackValue>, opcode: &'static str) -> Result<usize, String> {
    let count = collection_rules::non_negative_count(
        pop_integer(stack)?,
        format!("negative count for {opcode}"),
    )?;
    if count > MAX_STACK_SIZE {
        return Err(format!("{opcode} count exceeds maximum stack size"));
    }
    Ok(count)
}

/// Pops the operands of a PACK-family `opcode`: its count operand, then
/// `per_item` stack values per element, checked for nesting before anything is
/// popped. They come back in stack order, i.e. key, value, ... for a map.
fn pop_pack_operands(
    stack: &mut Vec<StackValue>,
    opcode: &'static str,
    per_item: usize,
) -> Result<Vec<StackValue>, String> {
    let count = collection_rules::non_negative_count(
        pop_integer(stack)?,
        format!("negative count for {opcode}"),
    )?;
    let operand_count = count.saturating_mul(per_item);
    if stack.len() < operand_count {
        return Err(format!("stack underflow for {opcode}"));
    }
    ensure_operands_nestable(&stack[stack.len() - operand_count..])?;
    (0..operand_count)
        .map(|_| pop_item(stack))
        .collect::<Result<Vec<_>, String>>()
}

#[inline]
pub(super) fn execute(
    opcode: u8,
    script: &[u8],
    ip_ref: &mut usize,
    stack: &mut Vec<StackValue>,
    ids: &mut CompoundIds,
    locals: &mut [StackValue],
    args: &mut [StackValue],
    static_fields: &mut [StackValue],
    consumed_mutations: &mut Vec<StackValue>,
    has_callers: bool,
    try_frames: &mut TryStack,
    pending_error: &mut Option<PendingException>,
    unwinding: &mut bool,
    semantics: InterpreterSemantics,
) -> Result<Dispatch, String> {
    let mut ip = *ip_ref;
    /// Publishes a changed collection to every alias of it in the active state.
    macro_rules! commit {
        ($updated:expr) => {
            commit_collection_update(
                &$updated,
                stack,
                locals,
                args,
                static_fields,
                consumed_mutations,
                has_callers,
            )?
        };
    }
    macro_rules! finish {
        ($dispatch:expr) => {{
            *ip_ref = ip;
            return Ok($dispatch);
        }};
    }

    match opcode {
        // COMPOUND TYPE OPERATIONS (0xbe-0xd3)
        // =============================================================================
        PACKMAP => {
            let pairs = crate::tree_convert::map_entries(pop_pack_operands(stack, "PACKMAP", 2)?);
            let mut entries = Vec::with_capacity(pairs.len());
            for (key, value) in pairs {
                if let Some(index) = collection_rules::map_entry_index_by(
                    &entries,
                    &key,
                    primitive_key_equals,
                    validate_map_key,
                )? {
                    entries[index].1 = value;
                } else {
                    entries.push((key, value));
                }
            }
            stack.push(ids.map(entries));
        }
        PACKSTRUCT => {
            let items = pop_pack_operands(stack, "PACKSTRUCT", 1)?;
            stack.push(ids.r#struct(items));
        }
        PACK => {
            let items = pop_pack_operands(stack, "PACK", 1)?;
            stack.push(ids.array(items));
        }
        UNPACK => {
            let mut item = pop_item(stack)?;
            match &mut item {
                StackValue::Array(_, items) | StackValue::Struct(_, items) => {
                    let items = core::mem::take(items);
                    let count = items.len() as i64;
                    for item in items.into_iter().rev() {
                        stack.push(item);
                    }
                    stack.push(StackValue::Integer(count));
                }
                StackValue::Map(_, items) => {
                    let items = core::mem::take(items);
                    let count = items.len() as i64;
                    for (key, value) in items.into_iter().rev() {
                        stack.push(value);
                        stack.push(key);
                    }
                    stack.push(StackValue::Integer(count));
                }
                _ => return Err("UNPACK expects an array, struct, or map".to_string()),
            }
        }
        NEWARRAY0 => {
            stack.push(ids.array(Vec::new()));
        }
        NEWARRAY => {
            let count = pop_bounded_count(stack, "NEWARRAY")?;
            stack.push(ids.array(vec![StackValue::Null; count]));
        }
        NEWARRAY_T => {
            if ip + 2 > script.len() {
                return Err("truncated NEWARRAY_T type".to_string());
            }
            let kind = script[ip + 1];
            crate::StackItemType::from_byte(kind)
                .ok_or_else(|| format!("invalid NEWARRAY_T type tag 0x{kind:02x}"))?;
            let count = pop_bounded_count(stack, "NEWARRAY_T")?;
            let default_value = ids.import_abi(new_array_default_value_for_neovm_type_tag(kind));
            stack.push(ids.array(vec![default_value; count]));
            ip += 2;
            finish!(Dispatch::Continue);
        }
        NEWSTRUCT0 => {
            stack.push(ids.r#struct(Vec::new()));
        }
        NEWSTRUCT => {
            let count = pop_bounded_count(stack, "NEWSTRUCT")?;
            stack.push(ids.r#struct(vec![StackValue::Null; count]));
        }
        NEWMAP => {
            stack.push(ids.map(Vec::new()));
        }
        SIZE => {
            let item = pop_item(stack)?;
            let size = collection_rules::size(&to_abi_value(&item))
                .map_err(|_| "SIZE expects a collection".to_string())?;
            stack.push(StackValue::Integer(size));
        }
        HASKEY => {
            let key = pop_item(stack)?;
            let item = pop_item(stack)?;
            let has_key = if semantics.pre_gorgon_collection_semantics {
                collection_rules::has_key_pre_gorgon(&to_abi_value(&item), &to_abi_value(&key))
            } else {
                collection_rules::has_key(&to_abi_value(&item), &to_abi_value(&key))
            }
            .map_err(|_| "HASKEY expects an array, buffer, or map".to_string())?;
            stack.push(StackValue::Boolean(has_key));
        }
        KEYS => {
            let mut item = pop_item(stack)?;
            match &mut item {
                StackValue::Map(_, items) => {
                    let items = core::mem::take(items);
                    let len = items.len();
                    let keys: Vec<_> = {
                        let mut v = Vec::with_capacity(len);
                        v.extend(items.into_iter().map(|(key, _)| key));
                        v
                    };
                    stack.push(ids.array(keys));
                }
                _ => return Err("KEYS expects a map".to_string()),
            }
        }
        VALUES => {
            let mut item = pop_item(stack)?;
            let values = match &mut item {
                StackValue::Map(_, items) => core::mem::take(items)
                    .into_iter()
                    .map(|(_, value)| value)
                    .collect::<Vec<_>>(),
                StackValue::Array(_, items) | StackValue::Struct(_, items) => {
                    core::mem::take(items)
                }
                _ => return Err("VALUES expects a map, array, or struct".to_string()),
            };
            // C# v3.10.1 clones the Struct values it collects, because they are
            // mutable value types; every other item is shared.
            let values = values
                .into_iter()
                .map(|value| ids.clone_struct_for_storage(&value))
                .collect::<Result<Vec<_>, _>>()?;
            stack.push(ids.array(values));
        }
        APPEND => {
            let value = pop_item(stack)?;
            let mut item = pop_item(stack)?;
            ensure_nestable(&value)?;
            let Some(mut sequence) = Sequence::take(&mut item) else {
                return Err("APPEND expects an array or struct".to_string());
            };
            if contains_compound_id(&value, sequence.id) {
                return Err("cyclic compound reference is not supported".to_string());
            }
            sequence.items.push(ids.clone_for_mutation(&value)?);
            commit!(sequence.rebuild());
        }
        PICKITEM => {
            let key_or_index = pop_item(stack)?;
            let mut item = pop_item(stack)?;
            match &mut item {
                StackValue::Map(_, items) => {
                    let index = collection_rules::map_entry_index_by(
                        &*items,
                        &key_or_index,
                        primitive_key_equals,
                        validate_map_key,
                    )?;
                    let Some(index) = index else {
                        return throw_catchable_or_fault(
                            format!(
                                "Key {} not found in Map.",
                                interpreter_key_text(&key_or_index)
                            ),
                            try_frames,
                            pending_error,
                            unwinding,
                        );
                    };
                    let picked = items[index].1.try_clone_bounded()?;
                    stack.push(picked);
                }
                StackValue::ByteString(_)
                | StackValue::Buffer(_, _)
                | StackValue::Integer(_)
                | StackValue::BigInteger(_)
                | StackValue::Boolean(_) => {
                    let is_buffer = matches!(item, StackValue::Buffer(_, _));
                    let len =
                        usize::try_from(collection_rules::size(&to_abi_value(&item)).unwrap_or(0))
                            .unwrap_or(0);
                    let Some(idx) = parse_collection_index_with_semantics(
                        &key_or_index,
                        semantics.pre_gorgon_collection_semantics,
                    )?
                    else {
                        return throw_catchable_or_fault(
                            out_of_range_message(is_buffer, false, &key_or_index, len),
                            try_frames,
                            pending_error,
                            unwinding,
                        );
                    };
                    let picked = i64::try_from(idx).ok().and_then(|signed| {
                        collection_rules::pick_item(
                            &to_abi_value(&item),
                            &crate::StackValue::Integer(signed),
                        )
                        .ok()
                    });
                    let Some(value) = picked else {
                        return throw_catchable_or_fault(
                            out_of_range_message(is_buffer, false, &key_or_index, len),
                            try_frames,
                            pending_error,
                            unwinding,
                        );
                    };
                    stack.push(ids.import_abi(value));
                }
                StackValue::Array(_, items) | StackValue::Struct(_, items) => {
                    let len = items.len();
                    let Some(idx) = parse_collection_index_with_semantics(
                        &key_or_index,
                        semantics.pre_gorgon_collection_semantics,
                    )?
                    .filter(|&i| i < len) else {
                        return throw_catchable_or_fault(
                            out_of_range_message(false, true, &key_or_index, len),
                            try_frames,
                            pending_error,
                            unwinding,
                        );
                    };
                    let value = items[idx].try_clone_bounded()?;
                    if cfg!(target_arch = "riscv32") {
                        core::mem::forget(core::mem::take(items));
                    }
                    stack.push(value);
                }
                _ => {
                    return Err(
                        "PICKITEM expects an array, map, byte string, or integer".to_string()
                    );
                }
            }
        }
        SETITEM => {
            let value = pop_item(stack)?;
            let key = pop_item(stack)?;
            let mut item = pop_item(stack)?;
            ensure_nestable(&value)?;
            match &mut item {
                StackValue::ByteString(_) => {
                    return Err(
                        "SETITEM expects a mutable buffer, array, struct, or map".to_string()
                    );
                }
                StackValue::Buffer(id, bytes) => {
                    let id = *id;
                    let len = bytes.len();
                    let Some(index) = parse_collection_index_with_semantics(
                        &key,
                        semantics.pre_gorgon_collection_semantics,
                    )?
                    .filter(|&i| i < len) else {
                        return throw_catchable_or_fault(
                            out_of_range_message(true, false, &key, len),
                            try_frames,
                            pending_error,
                            unwinding,
                        );
                    };
                    let byte_int = integer_value_for_collection_index(&value)
                        .map_err(|_| "SETITEM on buffer expects a byte value".to_string())?;
                    let min_byte = if semantics.pre_huyao_set_item_buffer_unsigned {
                        0
                    } else {
                        -128
                    };
                    if !(min_byte..=255).contains(&byte_int) {
                        return Err("SETITEM on buffer expects a byte value".to_string());
                    }
                    bytes[index] = byte_int as u8;
                    commit!(StackValue::Buffer(id, core::mem::take(bytes)));
                }
                StackValue::Map(id, entries) => {
                    let id = *id;
                    if contains_compound_id(&value, id) {
                        return Err("cyclic compound reference is not supported".to_string());
                    }
                    let mut entries = core::mem::take(entries);
                    if let Some(index) = collection_rules::map_entry_index_by(
                        &entries,
                        &key,
                        primitive_key_equals,
                        validate_map_key,
                    )? {
                        entries[index].1 = ids.clone_for_mutation(&value)?;
                    } else {
                        entries.push((key, ids.clone_for_mutation(&value)?));
                    }
                    commit!(StackValue::Map(id, entries));
                }
                _ => {
                    let mut sequence = Sequence::take(&mut item)
                        .ok_or_else(|| "SETITEM expects an array, buffer, or map".to_string())?;
                    if contains_compound_id(&value, sequence.id) {
                        return Err("cyclic compound reference is not supported".to_string());
                    }
                    let len = sequence.items.len();
                    let Some(index) = parse_collection_index_with_semantics(
                        &key,
                        semantics.pre_gorgon_collection_semantics,
                    )?
                    .filter(|&i| i < len) else {
                        return throw_catchable_or_fault(
                            out_of_range_message(false, true, &key, len),
                            try_frames,
                            pending_error,
                            unwinding,
                        );
                    };
                    sequence.items[index] = ids.clone_for_mutation(&value)?;
                    commit!(sequence.rebuild());
                }
            }
        }
        REMOVE => {
            let key = pop_item(stack)?;
            let mut item = pop_item(stack)?;
            match &mut item {
                StackValue::Map(id, entries) => {
                    let id = *id;
                    let mut entries = core::mem::take(entries);
                    if let Some(index) = collection_rules::map_entry_index_by(
                        &entries,
                        &key,
                        primitive_key_equals,
                        validate_map_key,
                    )? {
                        entries.remove(index);
                    }
                    commit!(StackValue::Map(id, entries));
                }
                _ => {
                    let mut sequence = Sequence::take(&mut item)
                        .ok_or_else(|| "REMOVE expects an array, struct, or map".to_string())?;
                    let index = integer_value_for_collection_index(&key)?;
                    let Ok(idx) = usize::try_from(index) else {
                        return Err("index out of range for REMOVE".to_string());
                    };
                    if idx >= sequence.items.len() {
                        return Err("index out of range for REMOVE".to_string());
                    }
                    sequence.items.remove(idx);
                    commit!(sequence.rebuild());
                }
            }
        }
        CLEARITEMS => {
            let mut item = pop_item(stack)?;
            let updated = match &mut item {
                StackValue::Array(id, _) => StackValue::Array(*id, Vec::new()),
                StackValue::Struct(id, _) => StackValue::Struct(*id, Vec::new()),
                StackValue::Map(id, _) => StackValue::Map(*id, Vec::new()),
                _ => return Err("CLEARITEMS expects an array, struct, or map".to_string()),
            };
            commit!(updated);
        }
        POPITEM => {
            let mut item = pop_item(stack)?;
            match &mut item {
                StackValue::Array(..) | StackValue::Struct(..) => {
                    let mut sequence =
                        Sequence::take(&mut item).expect("POPITEM input matched above");
                    let popped = sequence
                        .items
                        .pop()
                        .ok_or_else(|| format!("POPITEM on empty {}", sequence.kind()))?;
                    commit!(sequence.rebuild());
                    stack.push(popped);
                }
                _ => return Err("POPITEM expects an array or struct".to_string()),
            }
        }
        CONVERT => {
            if ip + 2 > script.len() {
                return Err("truncated CONVERT operand".to_string());
            }
            let kind = script[ip + 1];
            let value = pop_item(stack)?;
            let converted = convert_value(kind, value, ids)?;
            stack.push(converted);
            ip += 2;
            finish!(Dispatch::Continue);
        }
        REVERSEITEMS => {
            let mut item = pop_item(stack)?;
            if !matches!(
                item,
                StackValue::Array(..) | StackValue::Struct(..) | StackValue::Buffer(..)
            ) {
                return Err(format!(
                    "REVERSEITEMS expects an array, struct, or buffer at ip {ip}: {item:?}"
                ));
            }
            let updated = match &mut item {
                StackValue::Array(..) | StackValue::Struct(..) => {
                    let mut sequence =
                        Sequence::take(&mut item).expect("REVERSEITEMS input checked above");
                    sequence.items.reverse();
                    sequence.rebuild()
                }
                StackValue::Buffer(id, bytes) => {
                    bytes.reverse();
                    StackValue::Buffer(*id, core::mem::take(bytes))
                }
                _ => unreachable!("REVERSEITEMS input checked above"),
            };
            commit!(updated);
        }
        // =============================================================================
        // TYPE OPERATIONS (0xd9, 0xdb)
        // =============================================================================
        ISTYPE => {
            if ip + 2 > script.len() {
                return Err("truncated ISTYPE operand".to_string());
            }
            let kind = script[ip + 1];
            let item = pop_item(stack)?;
            let result = is_type(kind, &item)?;
            stack.push(StackValue::Boolean(result));
            ip += 2;
            finish!(Dispatch::Continue);
        }
        ISNULL => {
            let item = pop_item(stack)?;
            stack.push(StackValue::Boolean(is_null(&item)));
        }
        _ => unreachable!("opcode routed to compound_ops: 0x{opcode:02x}"),
    }
    *ip_ref = ip;
    Ok(Dispatch::Fallthrough)
}

fn interpreter_key_text(key: &StackValue) -> String {
    match key {
        StackValue::Integer(integer) => integer.to_string(),
        StackValue::BigInteger(bytes) => {
            num_bigint::BigInt::from_signed_bytes_le(bytes).to_string()
        }
        StackValue::Boolean(boolean) => if *boolean { "True" } else { "False" }.to_string(),
        StackValue::ByteString(bytes) => match core::str::from_utf8(bytes) {
            Ok(s) => format!("\"{s}\""),
            Err(_) => format!("\"Base64: {}\"", neo_cryptography::Base64::encode(bytes)),
        },
        _ => format!("{key:?}"),
    }
}

fn format_collection_index_display(key: &StackValue) -> String {
    match key {
        StackValue::Integer(v) => v.to_string(),
        StackValue::Boolean(b) => if *b { "1" } else { "0" }.to_string(),
        StackValue::BigInteger(bytes) | StackValue::ByteString(bytes) => {
            num_bigint::BigInt::from_signed_bytes_le(bytes).to_string()
        }
        _ => "0".to_string(),
    }
}

fn out_of_range_message(
    is_buffer: bool,
    is_vm_array: bool,
    key: &StackValue,
    len: usize,
) -> String {
    let kind = if is_buffer {
        "Buffer"
    } else if is_vm_array {
        "VMArray"
    } else {
        "PrimitiveType"
    };
    let index = format_collection_index_display(key);
    format!("The index of {kind} is out of range, {index}/[0, {len}).")
}

fn throw_catchable_or_fault(
    error: String,
    try_frames: &TryStack,
    pending_error: &mut Option<PendingException>,
    unwinding: &mut bool,
) -> Result<Dispatch, String> {
    if try_frames.is_empty() {
        return Err(error);
    }
    *pending_error = Some(PendingException::message(error));
    *unwinding = true;
    Ok(Dispatch::Continue)
}

fn parse_collection_index_with_semantics(
    key: &StackValue,
    pre_gorgon: bool,
) -> Result<Option<usize>, String> {
    match key {
        StackValue::Integer(value) => {
            if pre_gorgon && i32::try_from(*value).is_err() {
                return Err("Arithmetic operation resulted in an overflow.".to_string());
            }
            Ok(usize::try_from(*value).ok())
        }
        StackValue::Boolean(value) => Ok(Some(usize::from(*value))),
        StackValue::BigInteger(bytes) | StackValue::ByteString(bytes) => {
            if bytes.len() > crate::semantics::numeric::MAX_INTEGER_SIZE {
                return Err("expected integer-compatible collection index".to_string());
            }
            match collection_rules::collection_index_value(&to_abi_value(key)) {
                Ok(idx) => {
                    if pre_gorgon && i32::try_from(idx).is_err() {
                        return Err("Arithmetic operation resulted in an overflow.".to_string());
                    }
                    Ok(usize::try_from(idx).ok())
                }
                Err(_) if pre_gorgon => {
                    Err("Arithmetic operation resulted in an overflow.".to_string())
                }
                Err(_) => Ok(None),
            }
        }
        _ => Err("expected integer-compatible collection index".to_string()),
    }
}
