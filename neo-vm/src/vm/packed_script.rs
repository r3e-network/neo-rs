//! Compact flat packed instruction representation for zero-allocation script caching.
//!
//! Each byte offset in a [`Script`] holds one 8-byte [`PackedInsn`] slot indexed
//! directly by instruction pointer. Non-boundary offsets carry `opcode == PACKED_INVALID`.

use crate::OpCode;
use crate::StackItemType;
use crate::vm::script_validation::{ValidationResult, decode_raw_instruction, jump_operand_size};
use std::sync::Arc;

/// Sentinel opcode value marking a non-instruction-boundary byte offset.
///
/// Neo N3 opcodes stop at `0xE1` (`ASSERTMSG`), so `0xFF` is unambiguous.
pub(crate) const PACKED_INVALID: u8 = 0xFF;

/// Flag set on [`PackedInsn::flags`] when `imm` holds a validated in-bounds target IP.
pub(crate) const FLAG_TARGET_IN_BOUNDS: u8 = 1 << 0;

/// 8-byte pre-decoded instruction slot indexed by byte offset.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PackedInsn {
    /// Raw NeoVM opcode byte (`PACKED_INVALID` if not an instruction start).
    pub opcode: u8,
    /// Instruction byte length when `1..=255`, or `0` when `>= 256` bytes.
    pub size: u8,
    /// Secondary immediate byte (e.g. `INITSLOT` arg count).
    pub aux: u8,
    /// Pre-decoded metadata flags (`FLAG_*`).
    pub flags: u8,
    /// Pre-decoded 32-bit immediate (push int, absolute jump target, slot index, syscall/token).
    pub imm: i32,
}

const _: () = assert!(std::mem::size_of::<PackedInsn>() == 8);

impl PackedInsn {
    pub(crate) const INVALID: Self = Self {
        opcode: PACKED_INVALID,
        size: 0,
        aux: 0,
        flags: 0,
        imm: 0,
    };

    #[inline(always)]
    pub(crate) const fn is_valid(self) -> bool {
        self.opcode != PACKED_INVALID
    }

    #[inline(always)]
    pub(crate) const fn jump_target(self) -> Option<usize> {
        if (self.flags & FLAG_TARGET_IN_BOUNDS) != 0 && self.imm >= 0 {
            Some(self.imm as usize)
        } else {
            None
        }
    }
}

/// Parses and optionally strict-validates `script` into a compact `Arc<[PackedInsn]>`
/// without allocating per-instruction `Arc<Instruction>` or operand `Vec<u8>` buffers.
pub(crate) fn build_packed_table(
    script: &[u8],
    strict: bool,
) -> ValidationResult<Arc<[PackedInsn]>> {
    let mut table = vec![PackedInsn::INVALID; script.len()];
    let mut position = 0usize;

    while position < script.len() {
        let (opcode, op_start, op_len, size) = decode_raw_instruction(script, position)?;
        let operand = &script[op_start..op_start + op_len];
        let mut aux = 0u8;
        let mut flags = 0u8;
        let mut imm = 0i32;

        match opcode {
            OpCode::PUSHINT8 => {
                imm = i32::from(operand[0] as i8);
            }
            OpCode::PUSHINT16 => {
                imm = i32::from(i16::from_le_bytes([operand[0], operand[1]]));
            }
            OpCode::PUSHINT32 => {
                imm = i32::from_le_bytes([operand[0], operand[1], operand[2], operand[3]]);
            }
            OpCode::LDSFLD
            | OpCode::STSFLD
            | OpCode::LDLOC
            | OpCode::STLOC
            | OpCode::LDARG
            | OpCode::STARG
            | OpCode::INITSSLOT
            | OpCode::NEWARRAY_T
            | OpCode::ISTYPE
            | OpCode::CONVERT => {
                imm = i32::from(operand[0]);
            }
            OpCode::INITSLOT => {
                imm = i32::from(operand[0]);
                aux = operand[1];
            }
            OpCode::CALLT => {
                imm = i32::from(u16::from_le_bytes([operand[0], operand[1]]));
            }
            OpCode::SYSCALL => {
                imm = i32::from_le_bytes([operand[0], operand[1], operand[2], operand[3]]);
            }
            _ => {
                if let Some(jump_size) = jump_operand_size(opcode) {
                    let rel = match jump_size {
                        1 => i64::from(operand[0] as i8),
                        4 => i64::from(i32::from_le_bytes([
                            operand[0], operand[1], operand[2], operand[3],
                        ])),
                        _ => unreachable!(),
                    };
                    if let Some(target) = (position as i64).checked_add(rel)
                        && target >= 0
                        && (target as usize) < script.len()
                        && let Ok(target_i32) = i32::try_from(target)
                    {
                        imm = target_i32;
                        flags |= FLAG_TARGET_IN_BOUNDS;
                    } else if strict {
                        return Err(format!(
                            "invalid jump target at position {position}: {opcode:?}"
                        ));
                    }
                }
            }
        }

        table[position] = PackedInsn {
            opcode: opcode.byte(),
            size: u8::try_from(size).unwrap_or(0),
            aux,
            flags,
            imm,
        };

        position = position
            .checked_add(size)
            .ok_or_else(|| "instruction position overflow".to_string())?;
    }

    if strict {
        validate_packed_strict(script, &table)?;
    }

    Ok(Arc::from(table))
}

fn validate_packed_strict(script: &[u8], table: &[PackedInsn]) -> ValidationResult<()> {
    let mut position = 0usize;
    while position < script.len() {
        let slot = table[position];
        let opcode = OpCode::try_from(slot.opcode)
            .map_err(|_| format!("Invalid opcode: {}", slot.opcode))?;
        if jump_operand_size(opcode).is_some() {
            let valid = slot
                .jump_target()
                .is_some_and(|target| table.get(target).is_some_and(|t| t.is_valid()));
            if !valid {
                return Err(format!(
                    "invalid jump target at position {position}: {opcode:?}"
                ));
            }
        }
        match opcode {
            OpCode::TRY => {
                let catch = (position as i64).checked_add(i64::from(script[position + 1] as i8));
                let finally = (position as i64).checked_add(i64::from(script[position + 2] as i8));
                check_try_target(table, position, opcode, catch, "catch")?;
                check_try_target(table, position, opcode, finally, "finally")?;
            }
            OpCode::TRY_L => {
                let catch_rel = i32::from_le_bytes([
                    script[position + 1],
                    script[position + 2],
                    script[position + 3],
                    script[position + 4],
                ]);
                let finally_rel = i32::from_le_bytes([
                    script[position + 5],
                    script[position + 6],
                    script[position + 7],
                    script[position + 8],
                ]);
                let catch = (position as i64).checked_add(i64::from(catch_rel));
                let finally = (position as i64).checked_add(i64::from(finally_rel));
                check_try_target(table, position, opcode, catch, "catch")?;
                check_try_target(table, position, opcode, finally, "finally")?;
            }
            OpCode::NEWARRAY_T | OpCode::ISTYPE | OpCode::CONVERT => {
                let type_byte = slot.imm as u8;
                if StackItemType::from_byte(type_byte).is_none() {
                    return Err(format!(
                        "invalid stack item type {type_byte:#04x} at position {position} for {opcode:?}"
                    ));
                }
                if opcode != OpCode::NEWARRAY_T && type_byte == StackItemType::Any.to_byte() {
                    return Err(format!(
                        "invalid Any stack item type at position {position} for {opcode:?}"
                    ));
                }
            }
            _ => {}
        }

        let step = if slot.size != 0 {
            usize::from(slot.size)
        } else {
            decode_raw_instruction(script, position)?.3
        };
        position += step;
    }
    Ok(())
}

#[inline]
fn check_try_target(
    table: &[PackedInsn],
    position: usize,
    opcode: OpCode,
    target: Option<i64>,
    kind: &str,
) -> ValidationResult<()> {
    let valid = target
        .and_then(|t| usize::try_from(t).ok())
        .and_then(|idx| table.get(idx))
        .is_some_and(|t| t.is_valid());
    if valid {
        Ok(())
    } else {
        Err(format!(
            "invalid {kind} target at position {position}: {opcode:?}"
        ))
    }
}
