use super::executor::interpret_with_stack_and_syscalls_at_internal;
use crate::{ExecutionResult, StackValue as AbiStackValue};
use alloc::{string::String, vec::Vec};

mod no_syscalls;

use no_syscalls::NoSyscalls;

/// Hardfork-dependent opcode semantics used by the lightweight interpreter.
///
/// The default matches current Neo N3 (post-Gorgon). Replay hosts select the
/// historical rules from their canonical engine limits without changing the
/// public interpreter entry points.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InterpreterSemantics {
    /// Whether SHL/SHR convert the operand to Integer when the shift is zero.
    pub zero_shift_converts_to_integer: bool,
    /// Whether HASKEY omits the post-Gorgon MaxItemSize index bound.
    pub pre_gorgon_collection_semantics: bool,
    /// Whether ROLL preserves pre-HF_Huyao Roll_Before575 single-zero semantics.
    pub pre_huyao_roll_semantics: bool,
    /// Whether SETITEM on Buffer rejects negative bytes (`-128..=-1`), matching pre-HF_Huyao SetItem_Before606.
    pub pre_huyao_set_item_buffer_unsigned: bool,
}

impl InterpreterSemantics {
    /// Current Neo N3 opcode semantics.
    pub const DEFAULT: Self = Self {
        zero_shift_converts_to_integer: true,
        pre_gorgon_collection_semantics: false,
        pre_huyao_roll_semantics: false,
        pre_huyao_set_item_buffer_unsigned: false,
    };
}

impl Default for InterpreterSemantics {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Interprets a script without host syscalls.
pub fn interpret(script: &[u8]) -> Result<ExecutionResult, String> {
    let mut host = NoSyscalls;
    interpret_with_stack_and_syscalls_at(script, Vec::new(), 0, &mut host)
}

/// Host callbacks used by the NeoVM interpreter.
pub trait SyscallProvider {
    /// Select hardfork-dependent opcode semantics for this execution.
    fn semantics(&self) -> InterpreterSemantics {
        InterpreterSemantics::DEFAULT
    }

    /// Whether errors returned by `syscall` / `callt` are uncatchable VM faults
    /// (`true` for `ApplicationEngine`, matching C# `ExecuteNext`).
    fn host_errors_are_fatal(&self) -> bool {
        false
    }

    /// Value equality override for opaque host interop handles.
    fn interop_equals(&self, left: u64, right: u64) -> bool {
        left == right
    }

    /// Whether `on_instruction` performs observable work (e.g. gas metering or tracing).
    /// Hosts that leave `on_instruction` as a no-op may return `false` to unlock
    /// contiguous `NOP` skipping and scalar idiom fusion.
    fn observes_instructions(&self) -> bool {
        true
    }

    /// Observe an instruction before execution.
    fn on_instruction(&mut self, _opcode: u8) -> Result<(), String> {
        Ok(())
    }

    /// Handle a syscall with its API identifier and current stack.
    fn syscall(
        &mut self,
        api: u32,
        ip: usize,
        stack: &mut Vec<AbiStackValue>,
    ) -> Result<(), String>;

    /// Whether this host needs the complete evaluation stack at syscall
    /// boundaries. Hosts that only consume their declared arguments keep the
    /// cheaper legacy conversion path.
    fn needs_full_stack(&self) -> bool {
        false
    }

    /// Handle a syscall with the complete bottom-to-top evaluation stack.
    /// `argument_count` identifies the tail consumed by this syscall.
    fn syscall_with_full_stack(
        &mut self,
        api: u32,
        ip: usize,
        stack: &mut Vec<AbiStackValue>,
        argument_count: usize,
    ) -> Result<(), String> {
        let keep = stack.len().saturating_sub(argument_count);
        let mut arguments = stack.split_off(keep);
        let result = self.syscall(api, ip, &mut arguments);
        stack.extend(arguments);
        result
    }

    /// Notify the host that static initialization completed.
    fn initializer_complete(&mut self, _ip: usize) -> Result<(), String> {
        Ok(())
    }

    /// Handle a CALLT token through the syscall channel.
    /// Handle CALLT opcode. The default encodes the token with a distinctive
    /// marker so the host can distinguish CALLT from regular SYSCALL.
    fn callt(
        &mut self,
        token: u16,
        ip: usize,
        stack: &mut Vec<AbiStackValue>,
    ) -> Result<(), String> {
        // Encode: CALLT_MARKER_HI in upper 16 bits + token in low 16 bits.
        // Host checks (api >> 16) == CALLT_MARKER_HI to detect CALLT calls.
        self.syscall(CALLT_MARKER | token as u32, ip, stack)
    }
}

/// Marker for CALLT tokens sent through the syscall channel.
/// Upper 16 bits = 0x4354 ("CT"), lower 16 bits = token_id.
/// This pattern is checked via (api >> 16) == 0x4354.
/// High-word marker used to identify CALLT tokens.
pub const CALLT_MARKER: u32 = 0x4354_0000;
/// High-word value contained in [`CALLT_MARKER`].
pub const CALLT_MARKER_HI: u16 = 0x4354;
/// Marker emitted when static initialization completes.
pub const INITIALIZER_COMPLETE_MARKER: u32 = 0x494e_4954;

/// Interprets a script with the given syscall provider.
pub fn interpret_with_syscalls<H: SyscallProvider>(
    script: &[u8],
    host: &mut H,
) -> Result<ExecutionResult, String> {
    interpret_with_stack_and_syscalls_at(script, Vec::new(), 0, host)
}

/// Interprets a script from an initial stack with the given syscall provider.
pub fn interpret_with_stack_and_syscalls<H: SyscallProvider>(
    script: &[u8],
    initial_stack: Vec<AbiStackValue>,
    host: &mut H,
) -> Result<ExecutionResult, String> {
    interpret_with_stack_and_syscalls_at(script, initial_stack, 0, host)
}

/// Interprets a script from an initial stack and instruction pointer.
pub fn interpret_with_stack_and_syscalls_at<H: SyscallProvider>(
    script: &[u8],
    initial_stack: Vec<AbiStackValue>,
    initial_ip: usize,
    host: &mut H,
) -> Result<ExecutionResult, String> {
    interpret_with_stack_and_syscalls_at_internal(
        script,
        initial_stack,
        initial_ip,
        None,
        None,
        host,
    )
}

/// Interprets a script with a cap on the result stack size.
pub fn interpret_with_stack_and_syscalls_at_with_result_limit<H: SyscallProvider>(
    script: &[u8],
    initial_stack: Vec<AbiStackValue>,
    initial_ip: usize,
    result_stack_limit: usize,
    host: &mut H,
) -> Result<ExecutionResult, String> {
    interpret_with_stack_and_syscalls_at_internal(
        script,
        initial_stack,
        initial_ip,
        None,
        Some(result_stack_limit),
        host,
    )
}

/// Interprets a script, notifying the host when static initialization completes.
pub fn interpret_with_stack_and_syscalls_at_with_initializer<H: SyscallProvider>(
    script: &[u8],
    initial_stack: Vec<AbiStackValue>,
    initial_ip: usize,
    initializer_ip: usize,
    host: &mut H,
) -> Result<ExecutionResult, String> {
    interpret_with_stack_and_syscalls_at_internal(
        script,
        initial_stack,
        initial_ip,
        Some(initializer_ip),
        None,
        host,
    )
}

/// Interprets a script with an initializer callback and a result stack cap.
pub fn interpret_with_stack_and_syscalls_at_with_initializer_and_result_limit<
    H: SyscallProvider,
>(
    script: &[u8],
    initial_stack: Vec<AbiStackValue>,
    initial_ip: usize,
    initializer_ip: usize,
    result_stack_limit: usize,
    host: &mut H,
) -> Result<ExecutionResult, String> {
    interpret_with_stack_and_syscalls_at_internal(
        script,
        initial_stack,
        initial_ip,
        Some(initializer_ip),
        Some(result_stack_limit),
        host,
    )
}

#[cfg(test)]
mod try_catch_tests {
    use super::*;
    use crate::StackValue;
    use alloc::vec;

    mod error_syscall;
    use error_syscall::ErrorSyscall;

    #[test]
    fn test_try_catch_syscall_exception() {
        let script: Vec<u8> = vec![
            0x3b, 0x0a, 0x00, // TRY catch_offset=10, finally_offset=0
            0x41, 0xde, 0xad, 0xde, 0xad, // SYSCALL
            0x3d, 0x05, // ENDTRY offset=5
            0x11, // PUSH1
            0x3d, 0x02, // ENDTRY offset=2
            0x12, // PUSH2
        ];
        let mut provider = ErrorSyscall { fatal: false };
        let result =
            interpret_with_stack_and_syscalls_at(&script, Vec::new(), 0, &mut provider).unwrap();
        assert_eq!(result.state, crate::VmState::Halt);
        assert_eq!(result.stack.len(), 3);

        let mut fatal_provider = ErrorSyscall { fatal: true };
        assert!(
            interpret_with_stack_and_syscalls_at(&script, Vec::new(), 0, &mut fatal_provider)
                .is_err()
        );
    }

    #[test]
    fn test_throw_inside_catch_runs_finally_before_unwinding() {
        let script: Vec<u8> = vec![
            0x3b, 0x07, 0x0c, // 0: TRY catch=7, finally=12
            0x0c, 0x01, 0x61, // 3: PUSHDATA1 "a"
            0x3a, // 6: THROW
            0x45, // 7: DROP
            0x0c, 0x01, 0x62, // 8: PUSHDATA1 "b"
            0x3a, // 11: THROW
            0x11, // 12: PUSH1 (finally side effect)
            0x3f, // 13: ENDFINALLY -> rethrows "b"
        ];
        let mut provider = ErrorSyscall { fatal: false };
        let err = interpret_with_stack_and_syscalls_at(&script, Vec::new(), 0, &mut provider)
            .expect_err("rethrow from finally must fault");
        assert!(err.contains("98"), "unexpected error: {err}");
    }
}
