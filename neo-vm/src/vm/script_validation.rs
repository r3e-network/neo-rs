//! Shared NeoVM script parsing and structural validation.

use alloc::{format, string::String, string::ToString, vec, vec::Vec};

use super::{Instruction, OpCode};
use crate::StackItemType;

/// Result type for script validation operations.
pub type ValidationResult<T> = Result<T, String>;

/// Validated NeoVM script metadata backed by a compact instruction-boundary bitset.
#[derive(Debug, Clone)]
pub struct ValidatedScript {
    len: usize,
    offset_bits: Vec<u64>,
}

impl ValidatedScript {
    #[inline]
    fn from_len(len: usize) -> Self {
        Self {
            len,
            offset_bits: vec![0u64; len.div_ceil(64)],
        }
    }

    #[inline]
    fn mark_instruction_at(&mut self, offset: usize) {
        self.offset_bits[offset >> 6] |= 1u64 << (offset & 63);
    }

    /// Returns true when the byte offset starts a parsed instruction.
    #[must_use]
    #[inline]
    pub fn has_instruction_at(&self, offset: usize) -> bool {
        if offset >= self.len {
            return false;
        }
        ((self.offset_bits[offset >> 6] >> (offset & 63)) & 1) != 0
    }
}

/// Decodes the opcode byte, operand byte range `(operand_start, operand_len)`,
/// and total instruction size at `position` without allocating.
#[inline]
pub(crate) fn decode_raw_instruction(
    script: &[u8],
    position: usize,
) -> ValidationResult<(OpCode, usize, usize, usize)> {
    if position >= script.len() {
        return Err("Position out of bounds".to_string());
    }

    let raw_opcode = script[position];
    let opcode =
        OpCode::try_from(raw_opcode).map_err(|_| format!("Invalid opcode: {raw_opcode}"))?;

    let (operand_start, operand_len) = match opcode {
        OpCode::PUSHDATA1 => {
            let prefix = position + 1;
            if prefix >= script.len() {
                return Err("PUSHDATA1 missing length byte".to_string());
            }
            let len = script[prefix] as usize;
            let data_start = prefix + 1;
            check_operand_bounds(script.len(), data_start, len, opcode)?;
            (data_start, len)
        }
        OpCode::PUSHDATA2 => {
            let prefix = position + 1;
            if script.len().saturating_sub(prefix) < 2 {
                return Err("PUSHDATA2 missing length bytes".to_string());
            }
            let len = u16::from_le_bytes([script[prefix], script[prefix + 1]]) as usize;
            let data_start = prefix + 2;
            check_operand_bounds(script.len(), data_start, len, opcode)?;
            (data_start, len)
        }
        OpCode::PUSHDATA4 => {
            let prefix = position + 1;
            if script.len().saturating_sub(prefix) < 4 {
                return Err("PUSHDATA4 missing length bytes".to_string());
            }
            let len = u32::from_le_bytes([
                script[prefix],
                script[prefix + 1],
                script[prefix + 2],
                script[prefix + 3],
            ]) as usize;
            let data_start = prefix + 4;
            check_operand_bounds(script.len(), data_start, len, opcode)?;
            (data_start, len)
        }
        _ => {
            let len = opcode.operand_size();
            let data_start = position + 1;
            let data_end = data_start
                .checked_add(len)
                .ok_or_else(|| "Operand size overflowed script bounds".to_string())?;
            if data_end > script.len() {
                return Err(format!(
                    "Operand size exceeds script bounds for opcode: {opcode:?}"
                ));
            }
            (data_start, len)
        }
    };

    let size = 1usize
        .checked_add(opcode.operand_prefix())
        .and_then(|v| v.checked_add(operand_len))
        .ok_or_else(|| "instruction position overflow".to_string())?;
    Ok((opcode, operand_start, operand_len, size))
}

#[inline]
fn check_operand_bounds(
    script_len: usize,
    data_start: usize,
    length: usize,
    opcode: OpCode,
) -> ValidationResult<()> {
    let data_end = data_start
        .checked_add(length)
        .ok_or_else(|| format!("{opcode:?} operand size overflowed script bounds"))?;
    if data_end > script_len {
        return Err(format!(
            "{opcode:?} operand size exceeds script bounds: {data_start} + {length} > {script_len}"
        ));
    }
    Ok(())
}

/// Parsed instruction metadata used by script disassembly and validation callers.
pub type ScriptInstruction = Instruction;

/// Validates NeoVM bytecode and rejects invalid control-flow/type operands.
pub fn validate_strict_script(script: &[u8]) -> ValidationResult<()> {
    // Fast path for scripts without control-flow instructions: decode the whole
    // script while validating type operands inline (recording the first error so
    // later decode errors still take precedence), avoiding the instruction
    // boundary bitset allocation and a second decode pass.
    let mut position = 0usize;
    let mut has_control_flow = false;
    let mut first_type_error: Option<String> = None;
    while position < script.len() {
        let (opcode, operand_start, operand_len, size) = decode_raw_instruction(script, position)?;
        if is_type_validation_opcode(opcode) {
            if first_type_error.is_none() {
                let operand = &script[operand_start..operand_start + operand_len];
                if let Err(error) = validate_type_instruction(position, opcode, operand) {
                    first_type_error = Some(error);
                }
            }
        } else if needs_boundary_validation(opcode) {
            has_control_flow = true;
        }
        position = position
            .checked_add(size)
            .ok_or_else(|| "instruction position overflow".to_string())?;
    }

    if has_control_flow {
        return validate_script(script, true).map(|_| ());
    }
    if let Some(error) = first_type_error {
        return Err(error);
    }
    Ok(())
}

#[inline]
fn is_type_validation_opcode(opcode: OpCode) -> bool {
    matches!(
        opcode,
        OpCode::NEWARRAY_T | OpCode::ISTYPE | OpCode::CONVERT
    )
}

#[inline]
fn needs_boundary_validation(opcode: OpCode) -> bool {
    jump_operand_size(opcode).is_some() || matches!(opcode, OpCode::TRY | OpCode::TRY_L)
}

fn validate_type_instruction(
    position: usize,
    opcode: OpCode,
    operand: &[u8],
) -> ValidationResult<()> {
    let type_byte = read_slice_u8(operand, 0, opcode)?;
    if !is_valid_stack_item_type(type_byte) {
        return Err(format!(
            "invalid stack item type {type_byte:#04x} at position {position} for {opcode:?}"
        ));
    }
    if opcode != OpCode::NEWARRAY_T && type_byte == StackItemType::Any.to_byte() {
        return Err(format!(
            "invalid Any stack item type at position {position} for {opcode:?}"
        ));
    }
    Ok(())
}

/// Validates NeoVM bytecode and returns instruction offsets for ABI checks.
pub fn validate_script(script: &[u8], strict: bool) -> ValidationResult<ValidatedScript> {
    let mut validated = ValidatedScript::from_len(script.len());
    let mut position = 0usize;
    let mut has_control_flow = false;
    let mut first_type_error: Option<String> = None;
    while position < script.len() {
        let (opcode, operand_start, operand_len, size) = decode_raw_instruction(script, position)?;
        validated.mark_instruction_at(position);
        if strict {
            if is_type_validation_opcode(opcode) {
                if first_type_error.is_none() {
                    let operand = &script[operand_start..operand_start + operand_len];
                    if let Err(error) = validate_type_instruction(position, opcode, operand) {
                        first_type_error = Some(error);
                    }
                }
            } else if needs_boundary_validation(opcode) {
                has_control_flow = true;
            }
        }
        position = position
            .checked_add(size)
            .ok_or_else(|| "instruction position overflow".to_string())?;
    }

    if strict {
        if has_control_flow {
            let mut position = 0usize;
            while position < script.len() {
                let (opcode, operand_start, operand_len, size) =
                    decode_raw_instruction(script, position)?;
                validate_raw_instruction(
                    script,
                    position,
                    opcode,
                    operand_start,
                    operand_len,
                    &validated,
                )?;
                position += size;
            }
        } else if let Some(error) = first_type_error {
            return Err(error);
        }
    }

    Ok(validated)
}

/// Parses all instructions in a NeoVM bytecode script.
pub fn parse_script_instructions(script: &[u8]) -> ValidationResult<Vec<ScriptInstruction>> {
    let mut position = 0;
    let mut instructions = Vec::new();

    while position < script.len() {
        let instruction =
            Instruction::parse(script, position).map_err(|error| error.to_string())?;
        position = position
            .checked_add(instruction.size())
            .ok_or_else(|| "instruction position overflow".to_string())?;
        instructions.push(instruction);
    }

    Ok(instructions)
}

/// The size in bytes of the offset operand of a jump-like instruction: 1 for the
/// short forms, 4 for `_L` forms and `PUSHA`, `None` for every other opcode.
pub(crate) fn jump_operand_size(opcode: OpCode) -> Option<usize> {
    match opcode {
        OpCode::JMP
        | OpCode::JMPIF
        | OpCode::JMPIFNOT
        | OpCode::JMPEQ
        | OpCode::JMPNE
        | OpCode::JMPGT
        | OpCode::JMPGE
        | OpCode::JMPLT
        | OpCode::JMPLE
        | OpCode::CALL
        | OpCode::ENDTRY => Some(1),
        OpCode::PUSHA
        | OpCode::JMP_L
        | OpCode::JMPIF_L
        | OpCode::JMPIFNOT_L
        | OpCode::JMPEQ_L
        | OpCode::JMPNE_L
        | OpCode::JMPGT_L
        | OpCode::JMPGE_L
        | OpCode::JMPLT_L
        | OpCode::JMPLE_L
        | OpCode::CALL_L
        | OpCode::ENDTRY_L => Some(4),
        _ => None,
    }
}

/// Calculates the absolute target for a jump-like instruction.
pub fn instruction_jump_target(instruction: &Instruction) -> ValidationResult<usize> {
    let offset = match jump_operand_size(instruction.opcode()) {
        Some(1) => i64::from(read_i8(instruction, 0)?),
        Some(4) => i64::from(read_i32(instruction, 0)?),
        _ => {
            return Err(format!(
                "not a jump instruction: {:?}",
                instruction.opcode()
            ));
        }
    };

    jump_target(instruction, offset)
}

/// Calculates the absolute catch/finally targets for a TRY instruction.
pub fn instruction_try_targets(instruction: &Instruction) -> ValidationResult<(usize, usize)> {
    let (catch_offset, finally_offset) = match instruction.opcode() {
        OpCode::TRY => (
            i64::from(read_i8(instruction, 0)?),
            i64::from(read_i8(instruction, 1)?),
        ),
        OpCode::TRY_L => (
            i64::from(read_i32(instruction, 0)?),
            i64::from(read_i32(instruction, 4)?),
        ),
        opcode => {
            return Err(format!("not a TRY instruction: {opcode:?}"));
        }
    };

    Ok((
        jump_target(instruction, catch_offset)?,
        jump_target(instruction, finally_offset)?,
    ))
}

fn validate_raw_instruction(
    script: &[u8],
    position: usize,
    opcode: OpCode,
    operand_start: usize,
    operand_len: usize,
    validated: &ValidatedScript,
) -> ValidationResult<()> {
    let operand = &script[operand_start..operand_start + operand_len];
    if let Some(jump_size) = jump_operand_size(opcode) {
        let offset = match jump_size {
            1 => i64::from(read_slice_i8(operand, 0, opcode)?),
            4 => i64::from(read_slice_i32(operand, 0, opcode)?),
            _ => return Err(format!("not a jump instruction: {opcode:?}")),
        };
        let target = jump_target_from_pos(position, opcode, offset)?;
        if !validated.has_instruction_at(target) {
            return Err(format!(
                "invalid jump target at position {position}: {opcode:?}"
            ));
        }
    }
    match opcode {
        OpCode::TRY | OpCode::TRY_L => {
            let (catch_offset, finally_offset) = match opcode {
                OpCode::TRY => (
                    i64::from(read_slice_i8(operand, 0, opcode)?),
                    i64::from(read_slice_i8(operand, 1, opcode)?),
                ),
                OpCode::TRY_L => (
                    i64::from(read_slice_i32(operand, 0, opcode)?),
                    i64::from(read_slice_i32(operand, 4, opcode)?),
                ),
                _ => unreachable!(),
            };
            let catch_target = jump_target_from_pos(position, opcode, catch_offset)?;
            if !validated.has_instruction_at(catch_target) {
                return Err(format!(
                    "invalid catch target at position {position}: {opcode:?}"
                ));
            }
            let finally_target = jump_target_from_pos(position, opcode, finally_offset)?;
            if !validated.has_instruction_at(finally_target) {
                return Err(format!(
                    "invalid finally target at position {position}: {opcode:?}"
                ));
            }
        }
        OpCode::NEWARRAY_T | OpCode::ISTYPE | OpCode::CONVERT => {
            validate_type_instruction(position, opcode, operand)?;
        }
        _ => {}
    }

    Ok(())
}

#[inline]
fn jump_target_from_pos(position: usize, opcode: OpCode, offset: i64) -> ValidationResult<usize> {
    // NeoVM relative offsets are based on the current instruction pointer, not
    // the pointer of the following instruction (Script.cs: ip + TokenI8/I32).
    let target = (position as i64).checked_add(offset);
    match target {
        Some(target) if target >= 0 => Ok(target as usize),
        _ => Err(format!(
            "invalid jump target at position {position}: {opcode:?}"
        )),
    }
}

fn jump_target(instruction: &ScriptInstruction, offset: i64) -> ValidationResult<usize> {
    jump_target_from_pos(instruction.pointer(), instruction.opcode(), offset)
}

#[inline]
fn read_slice_u8(operand: &[u8], offset: usize, opcode: OpCode) -> ValidationResult<u8> {
    operand
        .get(offset)
        .copied()
        .ok_or_else(|| format!("missing operand byte for {opcode:?}"))
}

#[inline]
fn read_slice_i8(operand: &[u8], offset: usize, opcode: OpCode) -> ValidationResult<i8> {
    Ok(read_slice_u8(operand, offset, opcode)? as i8)
}

#[inline]
fn read_slice_i32(operand: &[u8], offset: usize, opcode: OpCode) -> ValidationResult<i32> {
    let end = offset
        .checked_add(4)
        .ok_or_else(|| format!("operand offset overflow for {opcode:?}"))?;
    let bytes = operand
        .get(offset..end)
        .ok_or_else(|| format!("missing i32 operand for {opcode:?}"))?;
    Ok(i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn read_u8(instruction: &ScriptInstruction, offset: usize) -> ValidationResult<u8> {
    read_slice_u8(instruction.operand(), offset, instruction.opcode())
}

fn read_i8(instruction: &ScriptInstruction, offset: usize) -> ValidationResult<i8> {
    Ok(read_u8(instruction, offset)? as i8)
}

fn read_i32(instruction: &ScriptInstruction, offset: usize) -> ValidationResult<i32> {
    read_slice_i32(instruction.operand(), offset, instruction.opcode())
}

fn is_valid_stack_item_type(type_byte: u8) -> bool {
    StackItemType::from_byte(type_byte).is_some()
}

#[cfg(test)]
mod tests {
    use super::{
        OpCode, instruction_jump_target, parse_script_instructions, validate_script,
        validate_strict_script,
    };

    #[test]
    fn accepts_empty_and_simple_scripts() {
        assert!(validate_strict_script(&[]).is_ok());
        assert!(validate_strict_script(&[OpCode::PUSH1.byte(), OpCode::RET.byte()]).is_ok());
    }

    #[test]
    fn rejects_unknown_opcodes() {
        assert!(validate_strict_script(&[0xff]).is_err());
    }

    #[test]
    fn rejects_truncated_pushdata() {
        assert!(validate_strict_script(&[OpCode::PUSHDATA1.byte(), 2, 1]).is_err());
    }

    #[test]
    fn rejects_invalid_jump_targets() {
        assert!(validate_strict_script(&[OpCode::JMP.byte(), 10, OpCode::RET.byte()]).is_err());
    }

    #[test]
    fn strict_validation_resolves_jumps_from_the_current_instruction() {
        // MainNet block 4,125,644 deploys a contract whose CALL_L at offset
        // 247 has a +2215 displacement and lands at 2462, not 2467.
        let script = [
            OpCode::PUSH1.byte(),
            OpCode::CALL_L.byte(),
            5,
            0,
            0,
            0,
            OpCode::RET.byte(),
            OpCode::NOP.byte(),
        ];
        let validated = validate_script(&script, true).unwrap();
        assert!(validated.has_instruction_at(6));

        let instructions = parse_script_instructions(&script).unwrap();
        assert_eq!(instruction_jump_target(&instructions[1]).unwrap(), 6);
    }

    #[test]
    fn relaxed_validation_parses_offsets_without_strict_jump_checks() {
        let script = validate_script(&[OpCode::JMP.byte(), 10, OpCode::RET.byte()], false).unwrap();
        assert!(script.has_instruction_at(0));
        assert!(script.has_instruction_at(2));
        assert!(!script.has_instruction_at(1));
    }

    #[test]
    fn rejects_any_type_for_convert() {
        assert!(
            validate_strict_script(&[
                OpCode::CONVERT.byte(),
                crate::NEOVM_STACK_ITEM_TYPE_ANY,
                OpCode::RET.byte()
            ])
            .is_err()
        );
    }

    #[test]
    fn exposes_instruction_metadata_for_disassembly_tools() {
        let script = [
            OpCode::PUSHDATA1.byte(),
            3,
            b'n',
            b'e',
            b'o',
            OpCode::SYSCALL.byte(),
            1,
            2,
            3,
            4,
            OpCode::RET.byte(),
        ];

        let instructions = parse_script_instructions(&script).unwrap();
        assert_eq!(instructions.len(), 3);
        assert_eq!(instructions[0].pointer(), 0);
        assert_eq!(instructions[0].opcode(), OpCode::PUSHDATA1);
        assert_eq!(instructions[0].operand(), b"neo");
        assert_eq!(instructions[0].size(), 5);
        assert_eq!(instructions[1].token_u32(), 0x0403_0201);
    }
}
