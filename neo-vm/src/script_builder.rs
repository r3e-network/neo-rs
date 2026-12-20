//! Script builder module for the Neo Virtual Machine.
//!
//! This module provides a way to programmatically construct scripts for the Neo VM.

use crate::OpCode;
use crate::StackValue;
use crate::error::{VmError, VmResult};
use num_bigint::{BigInt, Sign};
use num_traits::ToPrimitive;

/// Helps construct VM scripts programmatically.
#[derive(Debug)]
pub struct ScriptBuilder {
    /// The script being built
    script: Vec<u8>,
}

impl ScriptBuilder {
    /// Creates a new script builder.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { script: Vec::new() }
    }

    /// Creates a new script builder with preallocated byte capacity.
    #[inline]
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            script: Vec::with_capacity(capacity),
        }
    }

    /// Emits a single byte to the script.
    #[inline(always)]
    pub fn emit(&mut self, op: u8) -> &mut Self {
        self.script.push(op);
        self
    }

    /// Emits an opcode to the script.
    #[inline(always)]
    pub fn emit_opcode(&mut self, op: OpCode) -> &mut Self {
        self.script.push(op.byte());
        self
    }

    /// Emits raw bytes to the script.
    #[inline(always)]
    pub fn emit_bytes(&mut self, bytes: &[u8]) -> &mut Self {
        self.script.extend_from_slice(bytes);
        self
    }

    /// Emits raw bytes without interpretation (utility for parity helpers).
    #[inline(always)]
    pub fn emit_raw(&mut self, bytes: &[u8]) -> &mut Self {
        self.emit_bytes(bytes)
    }

    /// Emits an opcode followed by the provided operand bytes.
    #[inline(always)]
    pub fn emit_instruction(&mut self, opcode: OpCode, operand: &[u8]) -> &mut Self {
        self.script.reserve(1 + operand.len());
        self.script.push(opcode.byte());
        self.script.extend_from_slice(operand);
        self
    }

    /// Emits a push operation with the given data.
    #[inline]
    pub fn emit_push(&mut self, data: &[u8]) -> &mut Self {
        let len = data.len();

        if len <= 0xFF {
            // Always use PUSHDATA1 for small payloads to mirror C# implementation
            self.script.reserve(2 + len);
            self.script.push(OpCode::PUSHDATA1.byte());
            self.script.push(len as u8);
            self.script.extend_from_slice(data);
        } else if len <= 0xFFFF {
            // PUSHDATA2
            self.script.reserve(3 + len);
            self.script.push(OpCode::PUSHDATA2.byte());
            self.script.extend_from_slice(&(len as u16).to_le_bytes());
            self.script.extend_from_slice(data);
        } else {
            // PUSHDATA4
            self.script.reserve(5 + len);
            self.script.push(OpCode::PUSHDATA4.byte());
            self.script.extend_from_slice(&(len as u32).to_le_bytes());
            self.script.extend_from_slice(data);
        }

        self
    }

    /// Emits a push operation for an integer (zero heap allocations, exact C# parity).
    #[inline(always)]
    pub fn emit_push_int(&mut self, value: i64) -> &mut Self {
        if value == -1 {
            self.script.push(OpCode::PUSHM1.byte());
            return self;
        }
        if (0..=16).contains(&value) {
            self.script.push(OpCode::PUSH0.byte() + (value as u8));
            return self;
        }

        // Match C# Neo.VM.ScriptBuilder.EmitPush(BigInteger) using the crate's
        // canonical zero-allocation two's-complement integer encoder.
        let (b, len) = crate::encode_integer_fixed(value);
        match len {
            0 | 1 => self
                .script
                .extend_from_slice(&[OpCode::PUSHINT8.byte(), b[0]]),
            2 => self
                .script
                .extend_from_slice(&[OpCode::PUSHINT16.byte(), b[0], b[1]]),
            3 | 4 => {
                self.script
                    .extend_from_slice(&[OpCode::PUSHINT32.byte(), b[0], b[1], b[2], b[3]]);
            }
            _ => self.script.extend_from_slice(&[
                OpCode::PUSHINT64.byte(),
                b[0],
                b[1],
                b[2],
                b[3],
                b[4],
                b[5],
                b[6],
                b[7],
            ]),
        }
        self
    }

    /// Emits a push operation for a boolean.
    #[inline]
    pub fn emit_push_bool(&mut self, value: bool) -> &mut Self {
        if value {
            self.emit_opcode(OpCode::PUSHT)
        } else {
            self.emit_opcode(OpCode::PUSHF)
        }
    }

    /// Emits a push operation for a byte array.
    #[inline]
    pub fn emit_push_byte_array(&mut self, data: &[u8]) -> &mut Self {
        self.emit_push(data)
    }

    /// Emits a push operation for a string.
    #[inline]
    pub fn emit_push_string(&mut self, value: &str) -> &mut Self {
        self.emit_push(value.as_bytes())
    }

    /// Emits a push operation for raw bytes.
    #[inline]
    pub fn emit_push_bytes(&mut self, data: &[u8]) -> &mut Self {
        self.emit_push(data)
    }

    /// Emits a push operation for an arbitrary precision integer (C# parity).
    pub fn emit_push_bigint(&mut self, value: BigInt) -> VmResult<&mut Self> {
        if value >= BigInt::from(-1)
            && value <= BigInt::from(16)
            && let Some(v) = value.to_i64()
        {
            if v == -1 {
                self.emit_opcode(OpCode::PUSHM1);
            } else {
                self.emit(OpCode::PUSH0.byte().wrapping_add(v as u8));
            }
            return Ok(self);
        }

        let mut bytes = value
            .to_i64()
            .map_or_else(|| value.to_signed_bytes_le(), crate::encode_integer);
        if bytes.is_empty() {
            bytes.push(0);
        }

        let negative = matches!(value.sign(), Sign::Minus);
        let target_len = if bytes.len() <= 1 {
            1
        } else if bytes.len() <= 2 {
            2
        } else if bytes.len() <= 4 {
            4
        } else if bytes.len() <= 8 {
            8
        } else if bytes.len() <= 16 {
            16
        } else if bytes.len() <= 32 {
            32
        } else {
            return Err(VmError::invalid_operation_msg(
                "BigInteger value exceeds PUSHINT256 capacity",
            ));
        };

        let padded = pad_signed(&bytes, target_len, negative);
        let opcode = match target_len {
            1 => OpCode::PUSHINT8,
            2 => OpCode::PUSHINT16,
            4 => OpCode::PUSHINT32,
            8 => OpCode::PUSHINT64,
            16 => OpCode::PUSHINT128,
            32 => OpCode::PUSHINT256,
            _ => {
                return Err(VmError::invalid_operation_msg(format!(
                    "Invalid integer size for push: {target_len}"
                )));
            }
        };

        self.emit_instruction(opcode, &padded);
        Ok(self)
    }

    /// Emits a push operation for a `neo-vm-rs` stack value iteratively (stack-safe).
    pub fn emit_push_stack_value(&mut self, item: &StackValue) -> VmResult<&mut Self> {
        enum EmitStep<'a> {
            Value(&'a StackValue),
            PackCount(i64),
            PackMapCount(i64),
        }

        let mut stack = vec![EmitStep::Value(item)];
        while let Some(step) = stack.pop() {
            match step {
                EmitStep::PackCount(len) => {
                    self.emit_push_int(len);
                    self.emit_pack();
                }
                EmitStep::PackMapCount(len) => {
                    self.emit_push_int(len);
                    self.emit_opcode(OpCode::PACKMAP);
                }
                EmitStep::Value(value) => match value {
                    StackValue::Null => {
                        self.emit_opcode(OpCode::PUSHNULL);
                    }
                    StackValue::Boolean(v) => {
                        self.emit_push_bool(*v);
                    }
                    StackValue::Integer(v) => {
                        self.emit_push_int(*v);
                    }
                    StackValue::BigInteger(bytes) => {
                        self.emit_push_bigint(BigInt::from_signed_bytes_le(bytes))?;
                    }
                    StackValue::ByteString(bytes) | StackValue::Buffer(bytes) => {
                        self.emit_push(bytes);
                    }
                    StackValue::Array(items) | StackValue::Struct(items) => {
                        stack.push(EmitStep::PackCount(items.len() as i64));
                        for child in items {
                            stack.push(EmitStep::Value(child));
                        }
                    }
                    StackValue::Map(entries) => {
                        if entries.is_empty() {
                            self.emit_opcode(OpCode::NEWMAP);
                        } else {
                            // Matches C# `ScriptBuilderExtensions.CreateMap`:
                            // push (value, key) for entries in reverse order, then count + PACKMAP.
                            stack.push(EmitStep::PackMapCount(entries.len() as i64));
                            for (key, entry_value) in entries {
                                stack.push(EmitStep::Value(key));
                                stack.push(EmitStep::Value(entry_value));
                            }
                        }
                    }
                    StackValue::Pointer(_) => {
                        return Err(VmError::invalid_operation_msg(
                            "Cannot serialize Pointer to script".to_string(),
                        ));
                    }
                    StackValue::Interop(_) | StackValue::Iterator(_) => {
                        return Err(VmError::invalid_operation_msg(
                            "Cannot serialize InteropInterface to script".to_string(),
                        ));
                    }
                },
            }
        }

        Ok(self)
    }

    /// Emits a jump operation, automatically upgrading to the long form when needed.
    pub fn emit_jump(&mut self, mut opcode: OpCode, offset: i32) -> VmResult<&mut Self> {
        let opcode_value = opcode.byte();
        if opcode_value < OpCode::JMP.byte() || opcode_value > OpCode::JMPLE_L.byte() {
            return Err(VmError::invalid_operation_msg(format!(
                "Invalid jump operation: {opcode:?}"
            )));
        }

        let is_short = opcode_value.is_multiple_of(2);
        if is_short {
            if offset < i32::from(i8::MIN) || offset > i32::from(i8::MAX) {
                opcode = OpCode::try_from(opcode_value + 1)
                    .map_err(|_| VmError::invalid_operation_msg("Invalid long jump opcode"))?;
                self.emit_instruction(opcode, &offset.to_le_bytes());
            } else {
                let short = (offset as i8) as u8;
                self.emit_instruction(opcode, &[short]);
            }
        } else {
            self.emit_instruction(opcode, &offset.to_le_bytes());
        }

        Ok(self)
    }

    /// Emits a call operation.
    pub fn emit_call(&mut self, offset: i32) -> VmResult<&mut Self> {
        if offset < i32::from(i8::MIN) || offset > i32::from(i8::MAX) {
            self.emit_instruction(OpCode::CALL_L, &offset.to_le_bytes());
        } else {
            let short = (offset as i8) as u8;
            self.emit_instruction(OpCode::CALL, &[short]);
        }
        Ok(self)
    }

    /// Emits a syscall operation.
    pub fn emit_syscall(&mut self, api: &str) -> VmResult<&mut Self> {
        if api.len() > 252 {
            return Err(VmError::invalid_operation_msg(format!(
                "Syscall API too long: {} bytes (max 252)",
                api.len()
            )));
        }

        Ok(self.emit_syscall_hash(crate::interop_hash(api)))
    }

    /// Emits a syscall using a precomputed hash.
    pub fn emit_syscall_hash(&mut self, hash: u32) -> &mut Self {
        self.emit_instruction(OpCode::SYSCALL, &hash.to_le_bytes())
    }

    /// Emits an append operation.
    #[inline]
    pub fn emit_append(&mut self) -> &mut Self {
        self.emit_opcode(OpCode::APPEND)
    }

    /// Emits a pack operation.
    #[inline]
    pub fn emit_pack(&mut self) -> &mut Self {
        self.emit_opcode(OpCode::PACK)
    }

    /// Converts the builder to a byte array.
    #[inline]
    #[must_use]
    pub fn to_array(&self) -> Vec<u8> {
        self.script.clone()
    }

    /// Consumes the builder and returns the backing script bytes without cloning.
    #[inline]
    #[must_use]
    pub fn into_array(self) -> Vec<u8> {
        self.script
    }

    /// Returns the current script length.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.script.len()
    }

    /// Returns true when no opcodes have been emitted.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.script.is_empty()
    }
}

impl Default for ScriptBuilder {
    fn default() -> Self {
        Self::new()
    }
}

fn pad_signed(bytes: &[u8], target_len: usize, negative: bool) -> Vec<u8> {
    let mut padded = Vec::with_capacity(target_len);
    padded.extend_from_slice(bytes);
    let fill = if negative { 0xFF } else { 0x00 };
    while padded.len() < target_len {
        padded.push(fill);
    }
    padded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_emit_opcode() {
        let mut builder = ScriptBuilder::new();
        builder.emit_opcode(OpCode::PUSH1);
        builder.emit_opcode(OpCode::PUSH2);
        builder.emit_opcode(OpCode::ADD);

        let script = builder.to_array();
        assert_eq!(
            script,
            vec![
                OpCode::PUSH1.byte(),
                OpCode::PUSH2.byte(),
                OpCode::ADD.byte()
            ]
        );
    }

    #[test]
    fn test_emit_push_int() {
        fn assert_push(value: i64, expected: &[u8]) {
            let mut builder = ScriptBuilder::new();
            builder.emit_push_int(value);
            assert_eq!(builder.to_array(), expected);
        }

        // Special cases (-1..=16)
        assert_push(-1, &[OpCode::PUSHM1.byte()]);
        assert_push(0, &[OpCode::PUSH0.byte()]);
        assert_push(10, &[OpCode::PUSH10.byte()]);
        assert_push(16, &[OpCode::PUSH16.byte()]);

        // PUSHINT8
        assert_push(100, &[OpCode::PUSHINT8.byte(), 0x64]);
        assert_push(-100, &[OpCode::PUSHINT8.byte(), 0x9C]);
        assert_push(127, &[OpCode::PUSHINT8.byte(), 0x7F]);
        assert_push(-128, &[OpCode::PUSHINT8.byte(), 0x80]);

        // Boundary cases that require sign-extension padding
        assert_push(128, &[OpCode::PUSHINT16.byte(), 0x80, 0x00]);
        assert_push(255, &[OpCode::PUSHINT16.byte(), 0xFF, 0x00]);
        assert_push(256, &[OpCode::PUSHINT16.byte(), 0x00, 0x01]);
        assert_push(300, &[OpCode::PUSHINT16.byte(), 0x2C, 0x01]);
        assert_push(-300, &[OpCode::PUSHINT16.byte(), 0xD4, 0xFE]);
        assert_push(-129, &[OpCode::PUSHINT16.byte(), 0x7F, 0xFF]);

        // PUSHINT32 (values that require 3 bytes)
        assert_push(32768, &[OpCode::PUSHINT32.byte(), 0x00, 0x80, 0x00, 0x00]);
    }

    #[test]
    fn test_emit_push_bigint_uses_minimal_integer_encoding() {
        fn assert_push(value: i64, expected: &[u8]) {
            let mut builder = ScriptBuilder::new();
            builder
                .emit_push_bigint(BigInt::from(value))
                .expect("emit bigint");
            assert_eq!(builder.to_array(), expected);
        }

        assert_push(-1, &[OpCode::PUSHM1.byte()]);
        assert_push(0, &[OpCode::PUSH0.byte()]);
        assert_push(16, &[OpCode::PUSH16.byte()]);
        assert_push(128, &[OpCode::PUSHINT16.byte(), 0x80, 0x00]);
        assert_push(-129, &[OpCode::PUSHINT16.byte(), 0x7F, 0xFF]);
        assert_push(32768, &[OpCode::PUSHINT32.byte(), 0x00, 0x80, 0x00, 0x00]);
    }

    #[test]
    fn test_emit_push_bool() {
        let mut builder = ScriptBuilder::new();
        builder.emit_push_bool(true);
        assert_eq!(builder.to_array(), vec![OpCode::PUSHT.byte()]);

        let mut builder = ScriptBuilder::new();
        builder.emit_push_bool(false);
        assert_eq!(builder.to_array(), vec![OpCode::PUSHF.byte()]);
    }

    #[test]
    fn test_emit_push_byte_array() {
        let mut builder = ScriptBuilder::new();

        // Small array
        let small_array = [1, 2, 3];
        builder.emit_push_byte_array(&small_array);

        let medium_array = [0; 200];
        builder.emit_push_byte_array(&medium_array);

        let large_array = [0; 65000];
        builder.emit_push_byte_array(&large_array);

        let script = builder.to_array();

        assert_eq!(script[0], OpCode::PUSHDATA1.byte());
        assert_eq!(script[1], small_array.len() as u8);
        assert_eq!(&script[2..5], &[1, 2, 3]);

        assert_eq!(script[5], OpCode::PUSHDATA1.byte());
        assert_eq!(script[6], 200); // Length as single byte

        let large_array_offset = 5 + 2 + 200;
        assert_eq!(script[large_array_offset], OpCode::PUSHDATA2.byte());
        assert_eq!(script[large_array_offset + 1], (65000 & 0xFF) as u8);
        assert_eq!(script[large_array_offset + 2], ((65000 >> 8) & 0xFF) as u8);
    }

    #[test]
    fn test_emit_jump() {
        let mut builder = ScriptBuilder::new();
        builder
            .emit_jump(OpCode::JMP, 10)
            .expect("emit_jump failed");

        let script = builder.to_array();
        assert_eq!(script, vec![OpCode::JMP.byte(), 10]);
    }

    #[test]
    fn test_emit_syscall() {
        let mut builder = ScriptBuilder::new();
        let api_name = "System.Runtime.Log";
        builder.emit_syscall(api_name).expect("emit_syscall failed");

        let script = builder.to_array();
        let expected_hash = crate::interop_hash(api_name);
        assert_eq!(script.len(), 5);
        assert_eq!(script[0], OpCode::SYSCALL.byte());
        assert_eq!(&script[1..5], &expected_hash.to_le_bytes());
    }

    #[test]
    fn test_emit_push_stack_value_map_matches_csharp_packmap() {
        let mut empty = ScriptBuilder::new();
        empty
            .emit_push_stack_value(&StackValue::Map(Vec::new()))
            .expect("empty map");
        assert_eq!(empty.to_array(), vec![OpCode::NEWMAP.byte()]);

        let mut non_empty = ScriptBuilder::new();
        non_empty
            .emit_push_stack_value(&StackValue::Map(vec![
                (
                    StackValue::ByteString(b"k".to_vec()),
                    StackValue::Integer(9),
                ),
                (
                    StackValue::ByteString(b"m".to_vec()),
                    StackValue::Integer(2),
                ),
            ]))
            .expect("non-empty map");
        assert_eq!(
            non_empty.to_array(),
            vec![
                OpCode::PUSH2.byte(),
                OpCode::PUSHDATA1.byte(),
                1,
                b'm',
                OpCode::PUSH9.byte(),
                OpCode::PUSHDATA1.byte(),
                1,
                b'k',
                OpCode::PUSH2.byte(),
                OpCode::PACKMAP.byte(),
            ]
        );
    }
}
