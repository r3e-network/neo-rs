use super::*;
use crate::{
    NEOVM_STACK_ITEM_TYPE_ANY, NEOVM_STACK_ITEM_TYPE_ARRAY, NEOVM_STACK_ITEM_TYPE_BOOLEAN,
    NEOVM_STACK_ITEM_TYPE_BUFFER, NEOVM_STACK_ITEM_TYPE_BYTESTRING, NEOVM_STACK_ITEM_TYPE_INTEGER,
    NEOVM_STACK_ITEM_TYPE_INTEROP_INTERFACE, NEOVM_STACK_ITEM_TYPE_MAP,
    NEOVM_STACK_ITEM_TYPE_POINTER, NEOVM_STACK_ITEM_TYPE_STRUCT, StackItemType,
    semantics::{
        collections as collection_rules, comparison as comparison_rules,
        conversion as conversion_rules, numeric,
    },
};

#[inline]
pub(crate) fn pop_item(stack: &mut Vec<StackValue>) -> Result<StackValue, String> {
    stack.pop().ok_or_else(|| "stack underflow".to_string())
}

#[inline]
pub(crate) fn pop_integer(stack: &mut Vec<StackValue>) -> Result<i64, String> {
    let value = pop_item(stack)?;
    stack_value_i64(&value, false)?.ok_or_else(|| "expected integer on stack".to_string())
}

pub(crate) fn pop_shift_count(stack: &mut Vec<StackValue>) -> Result<i64, String> {
    let value = pop_item(stack)?;
    if let Some(integer) = stack_value_i64(&value, false)? {
        return Ok(integer);
    }

    match value {
        StackValue::Null | StackValue::Buffer(_, _) => {
            Err("expected integer-compatible value".to_string())
        }
        _ => Err("expected integer-compatible shift count".to_string()),
    }
}

fn stack_value_i64(value: &StackValue, accept_buffer: bool) -> Result<Option<i64>, String> {
    match value {
        StackValue::Integer(value) => Ok(Some(*value)),
        StackValue::Boolean(value) => Ok(Some(i64::from(*value))),
        _ => {
            let bytes = match value {
                StackValue::ByteString(bytes) | StackValue::BigInteger(bytes) => {
                    Some(bytes.as_slice())
                }
                StackValue::Buffer(_, bytes) if accept_buffer => Some(bytes.as_slice()),
                _ => None,
            };
            bytes.map(numeric::decode_signed_le_bytes_i64).transpose()
        }
    }
}

#[inline]
pub(crate) fn integer_value_for_collection_index(value: &StackValue) -> Result<i64, String> {
    collection_rules::collection_index_value(&to_abi_value(value))
}

#[inline]
pub(crate) fn validate_map_key(key: &StackValue) -> Result<(), String> {
    collection_rules::validate_map_key_value(&to_abi_value(key))
}

pub(crate) fn primitive_key_equals(left: &StackValue, right: &StackValue) -> bool {
    collection_rules::primitive_key_equal(&to_abi_value(left), &to_abi_value(right))
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn vm_equal(left: &StackValue, right: &StackValue) -> Result<bool, String> {
    vm_equal_with(left, right, &|l, r| l == r)
}

pub(crate) fn vm_equal_with(
    left: &StackValue,
    right: &StackValue,
    interop_eq: &dyn Fn(u64, u64) -> bool,
) -> Result<bool, String> {
    // Keep the fast interpreter's structural equality bounded exactly like
    // the jump-table `StackItem::equals_with_limits` path. Without these
    // budgets a deeply nested Struct can exhaust the Rust stack or compare an
    // unbounded amount of data, while the C# reference throws.
    let mut remaining_stack = 2048usize;
    let mut remaining_comparable = 65536usize;
    vm_equal_with_budget(
        left,
        right,
        &mut remaining_stack,
        &mut remaining_comparable,
        interop_eq,
    )
}

pub(crate) fn canonical_bigint_bytes(bytes: &[u8]) -> &[u8] {
    let mut len = bytes.len();
    while len > 1 {
        let last = bytes[len - 1];
        let prev_sign = bytes[len - 2] & 0x80;
        if (last == 0x00 && prev_sign == 0) || (last == 0xFF && prev_sign != 0) {
            len -= 1;
        } else {
            break;
        }
    }
    if len == 1 && bytes[0] == 0 {
        &[]
    } else {
        &bytes[..len]
    }
}

fn canonical_bigint_eq(left: &[u8], right: &[u8]) -> bool {
    canonical_bigint_bytes(left) == canonical_bigint_bytes(right)
}

fn vm_equal_with_budget(
    left: &StackValue,
    right: &StackValue,
    remaining_stack: &mut usize,
    remaining_comparable: &mut usize,
    interop_eq: &dyn Fn(u64, u64) -> bool,
) -> Result<bool, String> {
    fn compare_byte_strings(
        l: &[u8],
        r: &[u8],
        remaining_comparable: &mut usize,
    ) -> Result<bool, String> {
        if *remaining_comparable == 0
            || l.len() > *remaining_comparable
            || r.len() > *remaining_comparable
        {
            return Err("The operand exceeds the maximum comparable size".to_string());
        }
        let compared = l.len().max(r.len()).max(1);
        *remaining_comparable -= compared;
        Ok(l == r)
    }

    // Fast path matching `StackItem::equals_with_budget_inner`: avoid Vec allocation
    // for all non-Struct pairs while preserving the ByteString size check.
    match (left, right) {
        (StackValue::Integer(l), StackValue::Integer(r)) => return Ok(l == r),
        (StackValue::Integer(l), StackValue::BigInteger(r))
        | (StackValue::BigInteger(r), StackValue::Integer(l)) => {
            return Ok(canonical_bigint_eq(&crate::abi::encode_integer(*l), r));
        }
        (StackValue::BigInteger(l), StackValue::BigInteger(r)) => {
            return Ok(canonical_bigint_eq(l, r));
        }
        (StackValue::ByteString(l), StackValue::ByteString(r)) => {
            return compare_byte_strings(l, r, remaining_comparable);
        }
        (StackValue::ByteString(l), _) => {
            if *remaining_comparable == 0 || l.len() > *remaining_comparable {
                return Err("The operand exceeds the maximum comparable size".to_string());
            }
            return Ok(false);
        }
        (StackValue::Boolean(l), StackValue::Boolean(r)) => return Ok(l == r),
        (StackValue::Pointer(l), StackValue::Pointer(r)) => return Ok(l == r),
        (StackValue::Null, StackValue::Null) => return Ok(true),
        (StackValue::Interop(l), StackValue::Interop(r)) => return Ok(interop_eq(*l, *r)),
        (StackValue::Iterator(l), StackValue::Iterator(r)) => return Ok(l == r),
        (StackValue::Array(left_id, _), StackValue::Array(right_id, _))
        | (StackValue::Map(left_id, _), StackValue::Map(right_id, _))
        | (StackValue::Buffer(left_id, _), StackValue::Buffer(right_id, _)) => {
            return Ok(left_id == right_id);
        }
        (StackValue::Struct(_, _), StackValue::Struct(_, _)) => {}
        _ => return Ok(false),
    }

    let mut stack = vec![(left, right)];

    while let Some((cur_left, cur_right)) = stack.pop() {
        if *remaining_stack == 0 {
            return Err("Too many struct items to compare in struct comparison".to_string());
        }
        *remaining_stack -= 1;

        if let StackValue::ByteString(l) = cur_left {
            match cur_right {
                StackValue::ByteString(r) => {
                    if !compare_byte_strings(l, r, remaining_comparable)? {
                        return Ok(false);
                    }
                }
                _ => {
                    if *remaining_comparable == 0 || l.len() > *remaining_comparable {
                        return Err("The operand exceeds the maximum comparable size".to_string());
                    }
                    return Ok(false);
                }
            }
            continue;
        }

        if *remaining_comparable == 0 {
            return Err(
                "The operand exceeds the maximum comparable size in struct comparison".to_string(),
            );
        }
        *remaining_comparable -= 1;

        match (cur_left, cur_right) {
            (StackValue::Null, StackValue::Null) => {}
            (StackValue::Integer(l), StackValue::Integer(r)) if l == r => {}
            (StackValue::Integer(l), StackValue::BigInteger(r))
            | (StackValue::BigInteger(r), StackValue::Integer(l))
                if canonical_bigint_eq(&crate::abi::encode_integer(*l), r) => {}
            (StackValue::BigInteger(l), StackValue::BigInteger(r)) if canonical_bigint_eq(l, r) => {
            }
            (StackValue::Boolean(l), StackValue::Boolean(r)) if l == r => {}
            (StackValue::Pointer(l), StackValue::Pointer(r)) if l == r => {}
            (StackValue::Interop(l), StackValue::Interop(r)) if interop_eq(*l, *r) => {}
            (StackValue::Iterator(l), StackValue::Iterator(r)) if l == r => {}
            (StackValue::Array(left_id, _), StackValue::Array(right_id, _))
            | (StackValue::Map(left_id, _), StackValue::Map(right_id, _))
            | (StackValue::Buffer(left_id, _), StackValue::Buffer(right_id, _))
                if left_id == right_id => {}
            (StackValue::Struct(left_id, _), StackValue::Struct(right_id, _))
                if left_id == right_id => {}
            (StackValue::Struct(_, left_items), StackValue::Struct(_, right_items)) => {
                if left_items.len() != right_items.len() {
                    return Ok(false);
                }
                for (left_child, right_child) in left_items.iter().zip(right_items.iter()) {
                    stack.push((left_child, right_child));
                }
            }
            _ => return Ok(false),
        }
    }

    Ok(true)
}

pub(crate) fn convert_value(
    kind: u8,
    mut value: StackValue,
    ids: &mut CompoundIds,
) -> Result<StackValue, String> {
    // Validate target type first, even for Null
    match kind {
        NEOVM_STACK_ITEM_TYPE_POINTER
        | NEOVM_STACK_ITEM_TYPE_BOOLEAN
        | NEOVM_STACK_ITEM_TYPE_INTEGER
        | NEOVM_STACK_ITEM_TYPE_BYTESTRING
        | NEOVM_STACK_ITEM_TYPE_BUFFER
        | NEOVM_STACK_ITEM_TYPE_ARRAY
        | NEOVM_STACK_ITEM_TYPE_STRUCT
        | NEOVM_STACK_ITEM_TYPE_MAP
        | NEOVM_STACK_ITEM_TYPE_INTEROP_INTERFACE => {}
        _ => return Err(format!("unsupported CONVERT target 0x{kind:02x}")),
    }

    if matches!(value, StackValue::Null) {
        return Ok(StackValue::Null);
    }

    match kind {
        NEOVM_STACK_ITEM_TYPE_POINTER => match &value {
            StackValue::Pointer(_) => Ok(value),
            other => Err(format!("unsupported CONVERT source for Pointer: {other:?}")),
        },
        NEOVM_STACK_ITEM_TYPE_BUFFER if matches!(value, StackValue::Buffer(_, _)) => Ok(value),
        NEOVM_STACK_ITEM_TYPE_BOOLEAN
        | NEOVM_STACK_ITEM_TYPE_INTEGER
        | NEOVM_STACK_ITEM_TYPE_BYTESTRING
        | NEOVM_STACK_ITEM_TYPE_BUFFER => {
            let converted = conversion_rules::convert_value(into_abi_value(value), kind)?;
            Ok(ids.import_abi(converted))
        }
        NEOVM_STACK_ITEM_TYPE_ARRAY => {
            let items = match &mut value {
                StackValue::Array(_, _) => None,
                StackValue::Struct(_, items) => Some(core::mem::take(items)),
                other => return Err(format!("unsupported CONVERT source for Array: {other:?}")),
            };
            Ok(match items {
                Some(items) => ids.array(items),
                None => value,
            })
        }
        NEOVM_STACK_ITEM_TYPE_STRUCT => {
            let items = match &mut value {
                StackValue::Struct(_, _) => None,
                StackValue::Array(_, items) => Some(core::mem::take(items)),
                other => return Err(format!("unsupported CONVERT source for Struct: {other:?}")),
            };
            Ok(match items {
                Some(items) => ids.r#struct(items),
                None => value,
            })
        }
        NEOVM_STACK_ITEM_TYPE_MAP => match &value {
            StackValue::Map(_, _) => Ok(value),
            other => Err(format!("unsupported CONVERT source for Map: {other:?}")),
        },
        NEOVM_STACK_ITEM_TYPE_INTEROP_INTERFACE => match &value {
            StackValue::Interop(_) | StackValue::Iterator(_) => Ok(value),
            other => Err(format!("unsupported CONVERT source for Interop: {other:?}")),
        },
        _ => Err(format!("unsupported CONVERT target 0x{kind:02x}")),
    }
}

pub(crate) fn is_type(kind: u8, value: &StackValue) -> Result<bool, String> {
    match StackItemType::from_byte(kind) {
        Some(StackItemType::Any) => Err(format!(
            "unsupported ISTYPE kind {NEOVM_STACK_ITEM_TYPE_ANY:#04x}"
        )),
        Some(_) => Ok(conversion_rules::is_type(&to_abi_value(value), kind)),
        None => Err(format!("unsupported ISTYPE kind 0x{kind:02x}")),
    }
}

#[inline]
pub(crate) fn is_null(value: &StackValue) -> bool {
    comparison_rules::is_null(&to_abi_value(value))
}

#[inline]
pub(crate) fn pop_boolean(stack: &mut Vec<StackValue>) -> Result<bool, String> {
    let value = stack.pop().ok_or_else(|| "stack underflow".to_string())?;
    comparison_rules::strict_boolean_value(&to_abi_value(&value))
}

pub(crate) fn pop_abort_or_assert_message(stack: &mut Vec<StackValue>) -> Result<String, String> {
    let value = stack.pop().ok_or_else(|| "stack underflow".to_string())?;
    match &value {
        StackValue::Null | StackValue::Integer(0) => Ok(String::new()),
        StackValue::Boolean(b) => Ok(if *b {
            "\u{01}".to_string()
        } else {
            "\0".to_string()
        }),
        StackValue::Integer(n) => String::from_utf8(crate::abi::encode_integer(*n))
            .map_err(|_| "Message bytes are not valid UTF-8".to_string()),
        StackValue::BigInteger(bytes) => {
            if bytes.is_empty() || bytes.as_slice() == [0] {
                Ok(String::new())
            } else {
                String::from_utf8(bytes.clone())
                    .map_err(|_| "Message bytes are not valid UTF-8".to_string())
            }
        }
        StackValue::ByteString(bytes) | StackValue::Buffer(_, bytes) => {
            String::from_utf8(bytes.clone())
                .map_err(|_| "Message bytes are not valid UTF-8".to_string())
        }
        _ => Err("Cannot convert stack item to a message string".to_string()),
    }
}

/// Read a jump/call offset from the script at `ip`: one byte for the short
/// form, four for the long one (`is_long`). Returns the signed offset and the
/// operand width. `name` is the base opcode name, without the `_L` suffix.
pub(crate) fn read_offset(
    script: &[u8],
    ip: usize,
    is_long: bool,
    name: &str,
) -> Result<(isize, usize), String> {
    if !is_long {
        if ip + 2 > script.len() {
            return Err(format!("truncated {name} operand"));
        }
        let offset = i8::from_le_bytes([script[ip + 1]]);
        Ok((offset as isize, 2))
    } else {
        if ip + 5 > script.len() {
            return Err(format!("truncated {name}_L operand"));
        }
        let offset = i32::from_le_bytes([
            script[ip + 1],
            script[ip + 2],
            script[ip + 3],
            script[ip + 4],
        ]);
        Ok((offset as isize, 5))
    }
}

/// Compute jump/call target from ip + offset with bounds checking.
pub(crate) fn compute_jump_target_offset(
    ip: usize,
    offset: isize,
    script_len: usize,
    name: &str,
) -> Result<usize, String> {
    let target = ip as isize + offset;
    if target < 0 || target as usize >= script_len {
        return Err(format!("{name} target out of bounds"));
    }
    Ok(target as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn struct_equality_is_bounded_like_the_jump_table() {
        let items = vec![StackValue::Integer(1); 2049];
        let left = StackValue::Struct(1, items.clone());
        let right = StackValue::Struct(2, items);
        assert!(
            vm_equal(&left, &right).is_err(),
            "struct comparison must fail once the MaxStackSize budget is exhausted"
        );
    }

    #[test]
    fn struct_equality_accepts_exactly_the_budget() {
        // Root pair consumes 1 slot, leaving 2047 child slots under MaxStackSize = 2048.
        let items = vec![StackValue::Integer(1); 2047];
        let left = StackValue::Struct(1, items.clone());
        let right = StackValue::Struct(2, items);
        assert_eq!(vm_equal(&left, &right), Ok(true));
    }

    #[test]
    fn byte_string_equality_respects_max_comparable_size() {
        let left = StackValue::ByteString(vec![0x11; 65_537]);
        let right = StackValue::ByteString(vec![0x11; 65_537]);
        assert!(vm_equal(&left, &right).is_err());

        // C# Struct.Equals charges ByteString left operand size even against non-ByteString.
        let s_left = StackValue::Struct(
            1,
            vec![
                StackValue::Integer(1),
                StackValue::ByteString(vec![0x11; 65_536]),
            ],
        );
        let s_right = StackValue::Struct(2, vec![StackValue::Integer(1), StackValue::Integer(2)]);
        assert!(vm_equal(&s_left, &s_right).is_err());
    }

    #[test]
    fn dfs_struct_equality_pops_last_child_first_matching_canonical_vm() {
        let bs40k = StackValue::ByteString(vec![0xab; 40_000]);
        let inner_left = StackValue::Struct(1, vec![bs40k.clone(), bs40k.clone()]);
        let inner_right = StackValue::Struct(2, vec![bs40k.clone(), bs40k]);
        let root_left = StackValue::Struct(3, vec![StackValue::Integer(1), inner_left]);
        let root_right = StackValue::Struct(4, vec![StackValue::Integer(2), inner_right]);
        assert!(vm_equal(&root_left, &root_right).is_err());

        let canonical_bs = crate::StackItem::from_byte_string(vec![0xab; 40_000]);
        let canonical_inner_left =
            crate::StackItem::from_struct(vec![canonical_bs.clone(), canonical_bs.clone()]);
        let canonical_inner_right =
            crate::StackItem::from_struct(vec![canonical_bs.clone(), canonical_bs]);
        let canonical_left = crate::StackItem::from_struct(vec![
            crate::StackItem::from_int(1),
            canonical_inner_left,
        ]);
        let canonical_right = crate::StackItem::from_struct(vec![
            crate::StackItem::from_int(2),
            canonical_inner_right,
        ]);
        assert!(
            canonical_left
                .equals_with_limits(&canonical_right, &crate::ExecutionEngineLimits::default())
                .is_err()
        );
    }

    #[test]
    fn non_minimal_bigint_equals_canonical_integer() {
        let non_minimal_one = StackValue::BigInteger(vec![0x01, 0x00]);
        let non_minimal_zero = StackValue::BigInteger(vec![0x00, 0x00]);
        assert_eq!(
            vm_equal(&StackValue::Integer(1), &non_minimal_one),
            Ok(true)
        );
        assert_eq!(
            vm_equal(&StackValue::Integer(0), &non_minimal_zero),
            Ok(true)
        );
        assert_eq!(
            vm_equal(&non_minimal_one, &StackValue::BigInteger(vec![0x01])),
            Ok(true)
        );
    }

    #[test]
    fn interpreter_pickitem_error_messages_and_single_frame_mutations_match_csharp() {
        use crate::{OpCode, ScriptBuilder, VmState, interpret};

        // 1. Catchable PICKITEM exception text matches C# v3.11.3
        let mut sb = ScriptBuilder::new();
        sb.emit_instruction(OpCode::TRY, &[8, 0]);
        sb.emit_opcode(OpCode::NEWARRAY0);
        sb.emit_opcode(OpCode::PUSH0);
        sb.emit_opcode(OpCode::PICKITEM);
        sb.emit_instruction(OpCode::ENDTRY, &[3]);
        sb.emit_opcode(OpCode::RET);
        sb.emit_opcode(OpCode::RET);
        let res = interpret(&sb.to_array()).expect("catchable PICKITEM");
        assert_eq!(res.state, VmState::HALT);
        assert_eq!(
            res.stack,
            vec![crate::StackValue::ByteString(
                b"The index of VMArray is out of range, 0/[0, 0).".to_vec()
            )]
        );

        // 2. Single-frame loop with >2048 temporary buffer mutations must HALT
        let mut loop_sb = ScriptBuilder::new();
        loop_sb.emit_instruction(OpCode::INITSLOT, &[1, 0]);
        loop_sb.emit_opcode(OpCode::PUSH0);
        loop_sb.emit_opcode(OpCode::STLOC0);
        let loop_start = loop_sb.to_array().len();
        loop_sb.emit_opcode(OpCode::PUSH1);
        loop_sb.emit_opcode(OpCode::NEWBUFFER);
        loop_sb.emit_opcode(OpCode::REVERSEITEMS);
        loop_sb.emit_opcode(OpCode::LDLOC0);
        loop_sb.emit_opcode(OpCode::INC);
        loop_sb.emit_opcode(OpCode::DUP);
        loop_sb.emit_opcode(OpCode::STLOC0);
        loop_sb.emit_instruction(OpCode::PUSHINT16, &2050u16.to_le_bytes());
        let jmplt_ip = loop_sb.to_array().len();
        let rel = i8::try_from(loop_start as isize - jmplt_ip as isize).unwrap();
        loop_sb.emit_instruction(OpCode::JMPLT, &[rel as u8]);
        loop_sb.emit_opcode(OpCode::RET);
        let loop_res = interpret(&loop_sb.to_array()).expect("2050 buffers");
        assert_eq!(loop_res.state, VmState::HALT);
    }
}
