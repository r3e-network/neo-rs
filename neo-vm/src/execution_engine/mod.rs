//! Execution engine module for the Neo Virtual Machine.
//!
//! This module provides the core execution engine implementation for the Neo VM,
//! a stack-based virtual machine designed for smart contract execution.
//!
//! # Architecture
//!
//! ```text
//! ┌─────────────────────────────────────────────────────────────┐
//! │                    ExecutionEngine                           │
//! │  ┌─────────────────────────────────────────────────────────┐│
//! │  │                  Invocation Stack                        ││
//! │  │  ┌──────────────────────────────────────────────────┐   ││
//! │  │  │ ExecutionContext (current)                        │   ││
//! │  │  │  ┌────────────┐  ┌────────────┐  ┌────────────┐  │   ││
//! │  │  │  │ Script     │  │ EvalStack  │  │ AltStack   │  │   ││
//! │  │  │  │ (bytecode) │  │ (operands) │  │ (temp)     │  │   ││
//! │  │  │  └────────────┘  └────────────┘  └────────────┘  │   ││
//! │  │  └──────────────────────────────────────────────────┘   ││
//! │  │  ┌──────────────────────────────────────────────────┐   ││
//! │  │  │ ExecutionContext (caller)                         │   ││
//! │  │  └──────────────────────────────────────────────────┘   ││
//! │  │  ... (more contexts)                                     ││
//! │  └─────────────────────────────────────────────────────────┘│
//! │  ┌──────────────┐  ┌──────────────┐  ┌──────────────────┐  │
//! │  │ JumpTable    │  │ RefCounter   │  │ InteropService   │  │
//! │  │ (opcodes)    │  │ (GC)         │  │ (syscalls)       │  │
//! │  └──────────────┘  └──────────────┘  └──────────────────┘  │
//! └─────────────────────────────────────────────────────────────┘
//! ```
//!
//! # Key Components
//!
//! - [`ExecutionEngine`]: Main VM execution loop and state management
//! - [`ExecutionContext`]: Script execution state (instruction pointer, stacks)
//! - [`EvaluationStack`]: Operand stack for instruction execution
//! - [`JumpTable`]: Opcode dispatch table for instruction execution
//! - [`ReferenceCounter`]: Garbage collection for compound stack items
//!
//! # VM States
//!
//! - `NONE`: Initial state before execution
//! - `HALT`: Successful completion
//! - `FAULT`: Execution error (invalid operation, stack underflow, etc.)
//! - `BREAK`: Breakpoint hit (debugging)
//!
//! # Execution Model
//!
//! 1. Load script into new execution context
//! 2. Push context onto invocation stack
//! 3. Fetch instruction at current instruction pointer
//! 4. Execute instruction via jump table
//! 5. Update instruction pointer
//! 6. Repeat until HALT, FAULT, or context stack empty
//!
//! # Stack Items
//!
//! The VM supports these stack item types:
//! - `Boolean`, `Integer`, `ByteString`, `Buffer`
//! - `Array`, `Struct`, `Map` (compound types)
//! - `Pointer`, `InteropInterface` (special types)

use crate::Instruction;
use crate::error::VmError;
use crate::error::VmResult;
use crate::evaluation_stack::EvaluationStack;
use crate::execution_context::ExecutionContext;
use crate::interop_service::{FastGasPlan, InteropHost, InteropService};
use crate::jump_table::JumpTable;
use crate::memory::{StackAllocator, StackAllocatorLimits, StackAllocatorStats};
use crate::reference_counter::ReferenceCounter;
use crate::run_stats::RunStats;
use crate::script::Script;
use crate::stack_item::StackItem;
use neo_primitives::CallFlags;

use std::borrow::Cow;
use std::convert::TryFrom;

/// A wrapper around a raw host pointer that centralizes all unsafe access.
///
/// # Safety
///
/// This type exists to encapsulate the raw `*mut dyn InteropHost` pointer that the
/// execution engine uses to call back into the host environment (e.g. `ApplicationEngine`).
///
/// The following invariants **must** be upheld by the caller who creates a `HostPtr`:
///
/// 1. **Lifetime**: The pointed-to `InteropHost` must live at that address for as long
///    as the pointer can be dereferenced. A raw pointer does not follow the host when
///    it moves, and returning a host such as `ApplicationEngine` from a constructor
///    moves it -- so a pointer stored before such a move is dangling. Callers must
///    re-assign the pointer after any move and before the next dereference;
///    `ApplicationEngine` does that at every VM entry point.
/// 2. **Exclusive access**: While the `ExecutionEngine` holds this pointer, no other code
///    should hold a mutable reference to the same `InteropHost`.
/// 3. **Single-thread access**: The `ExecutionEngine` is not shared across threads
///    concurrently. `HostPtr` implements `Send` so the engine can be *moved* between
///    threads, but it is deliberately `!Sync` because the raw pointer must not be
///    dereferenced from multiple threads simultaneously. Moving across threads has the
///    same effect as any other move: the pointer is stale until re-assigned.
/// 4. **Validity**: The pointer must not be dangling. The `Option` wrapper on the engine
///    field handles the null/absent case, and `ApplicationEngine` leaves it absent until
///    the first execution entry point so that a moved engine never carries a stale one.
///
/// `HostPtr` is `Copy` because it wraps a raw pointer -- this is required so that it can
/// be extracted from `&self` before passing `&mut self` to the host callback methods
/// (mirroring the original `Option<*mut dyn InteropHost>` which was also `Copy`).
#[derive(Clone, Copy)]
pub(crate) struct HostPtr(
    *mut dyn InteropHost,
    /// Marker to make `HostPtr` `!Send` and `!Sync` by default so that the
    /// manual `Send` impl below is the only path to thread-safety.
    std::marker::PhantomData<*const ()>,
);

// SAFETY: `HostPtr` is `!Sync`, so the pointer is never dereferenced from two
// threads at once, and all mutation goes through `&mut ExecutionEngine`. Sending
// the engine to another thread is a move like any other: the pointer stays valid
// only if the host moved with it *and* is re-attached, which the host type is
// responsible for (see invariant 1). `ApplicationEngine` re-attaches at every VM
// entry point, so no dereference can happen against a stale address.
unsafe impl Send for HostPtr {}

impl HostPtr {
    /// Creates a new `HostPtr` from a raw pointer.
    ///
    /// # Safety
    ///
    /// The caller must guarantee that `ptr` is valid for the lifetime of this `HostPtr`
    /// and that no aliasing `&mut` references exist during method calls.
    pub(crate) unsafe fn new(ptr: *mut dyn InteropHost) -> Self {
        Self(ptr, std::marker::PhantomData)
    }

    /// Returns the underlying raw pointer (for API compatibility with callers that
    /// need to pass it onward).
    #[inline]
    pub(crate) fn as_raw(&self) -> *mut dyn InteropHost {
        self.0
    }

    /// Calls [`InteropHost::on_current_context_loaded`] on the wrapped host.
    #[inline]
    pub(crate) fn on_current_context_loaded(&self, engine: &mut ExecutionEngine) -> VmResult<()> {
        unsafe { (*self.0).on_current_context_loaded(engine) }
    }

    /// Calls [`InteropHost::prepare_fast_gas`] on the wrapped host.
    #[inline]
    pub(crate) fn prepare_fast_gas(&self, engine: &ExecutionEngine) -> Option<FastGasPlan> {
        unsafe { (*self.0).prepare_fast_gas(engine) }
    }

    /// Calls [`InteropHost::commit_fast_gas`] on the wrapped host.
    #[inline]
    pub(crate) fn commit_fast_gas(&self, spent_femto: u64) {
        unsafe { (*self.0).commit_fast_gas(spent_femto) }
    }

    /// Calls [`InteropHost::on_context_unloaded`] on the wrapped host.
    #[inline]
    pub(crate) fn on_context_unloaded(
        &self,
        engine: &mut ExecutionEngine,
        context: &ExecutionContext,
    ) -> VmResult<()> {
        unsafe { (*self.0).on_context_unloaded(engine, context) }
    }

    /// Calls [`InteropHost::pre_execute_instruction`] on the wrapped host.
    #[inline]
    pub(crate) fn pre_execute_instruction(
        &self,
        engine: &mut ExecutionEngine,
        instruction: &Instruction,
    ) -> VmResult<()> {
        unsafe { (*self.0).pre_execute_instruction(engine, instruction) }
    }

    /// Returns whether [`InteropHost::post_execute_instruction`] must be called after each opcode.
    #[inline]
    pub(crate) fn needs_post_execute(&self) -> bool {
        unsafe { (*self.0).needs_post_execute() }
    }

    /// Calls [`InteropHost::post_execute_instruction`] on the wrapped host.
    ///
    /// `instruction` is `None` for the implicit `RET` that neo-vm substitutes
    /// once the instruction pointer reaches the end of the script; the host then
    /// charges nothing for it (neo-vm v3.11.2 `PostExecuteInstruction`).
    #[inline]
    pub(crate) fn post_execute_instruction(
        &self,
        engine: &mut ExecutionEngine,
        instruction: Option<&Instruction>,
        run_stats: &RunStats,
    ) -> VmResult<()> {
        unsafe { (*self.0).post_execute_instruction(engine, instruction, run_stats) }
    }

    /// Calls [`InteropHost::invoke_syscall`] on the wrapped host.
    #[inline]
    pub(crate) fn invoke_syscall(&self, engine: &mut ExecutionEngine, hash: u32) -> VmResult<()> {
        unsafe { (*self.0).invoke_syscall(engine, hash) }
    }

    /// Calls [`InteropHost::try_invoke_fast_syscall`] on the wrapped host.
    #[inline]
    pub(crate) fn try_invoke_fast_syscall(
        &self,
        engine: &mut ExecutionEngine,
        hash: u32,
    ) -> Option<VmResult<()>> {
        unsafe { (*self.0).try_invoke_fast_syscall(engine, hash) }
    }

    /// Calls [`InteropHost::on_callt`] on the wrapped host.
    #[inline]
    pub(crate) fn on_callt(&self, engine: &mut ExecutionEngine, token_id: u16) -> VmResult<()> {
        unsafe { (*self.0).on_callt(engine, token_id) }
    }
}

/// Default gas limit for execution (20 GAS)
/// This is a reasonable default to prevent infinite loops and resource exhaustion
/// Value is in fractional GAS units where 1 GAS = 100_000_000 (10^8)
pub const DEFAULT_GAS_LIMIT: u64 = 20_0000_0000; // 20 GAS

use crate::{ExecutionEngineLimits, VmState as VMState};

/// The execution engine for the Neo VM.
pub struct ExecutionEngine {
    /// The current state of the VM
    pub(crate) state: VMState,

    /// Flag indicating if the engine is in the middle of a jump
    pub is_jumping: bool,

    /// The jump table used to execute instructions
    pub(crate) jump_table: Cow<'static, JumpTable>,

    /// Restrictions on the VM
    pub(crate) limits: ExecutionEngineLimits,

    /// Used for reference counting of objects in the VM
    pub(crate) reference_counter: ReferenceCounter,

    /// Statistics of the instruction currently being executed.
    ///
    /// Reset before every dispatch and filled in by the jump table handler, so
    /// the post-instruction hook can price the opcode from it (neo-vm v3.11.2
    /// `RunStats`). It is an engine field instead of a handler parameter so the
    /// `InstructionHandler` signature stays `Fn(&mut ExecutionEngine, &Instruction)`.
    pub(crate) run_stats: RunStats,

    /// Optional interop service used for handling syscalls
    pub(crate) interop_service: Option<InteropService>,

    /// Host responsible for advanced syscall execution (`ApplicationEngine`).
    ///
    /// All unsafe pointer access is encapsulated inside [`HostPtr`], which provides
    /// safe method wrappers for every `InteropHost` callback. See the `HostPtr` type
    /// documentation for the safety invariants that callers must uphold.
    pub(crate) interop_host: Option<HostPtr>,

    /// Cached result of [`InteropHost::needs_post_execute`] for the attached host.
    pub(crate) host_needs_post_execute: bool,

    /// Effective call flags for the current execution context
    pub(crate) call_flags: CallFlags,

    /// The invocation stack of the VM
    pub(crate) invocation_stack: Vec<ExecutionContext>,

    /// The stack to store the return values
    pub(crate) result_stack: EvaluationStack,

    /// Bounded pool of cleared evaluation-stack backing allocations.
    ///
    /// A context that leaves the invocation stack and exclusively owns its
    /// evaluation stack hands that stack's `Vec<StackItem>` back here, and
    /// `create_context` takes one before allocating a new one. See
    /// [`crate::memory::StackAllocator`] for the ownership rules and bounds.
    pub(crate) stack_allocator: StackAllocator,

    /// The VM object representing the uncaught exception
    pub(crate) uncaught_exception: Option<StackItem>,

    /// Whether the terminal fault was a VMUnhandledException rather than a host fault.
    pub(crate) unhandled_vm_exception: bool,

    /// Number of instructions executed during this execution session.
    pub instructions_executed: u64,

    /// Total gas consumed during execution (in fractional GAS units, 1 GAS = 10^8)
    pub(crate) gas_consumed: u64,

    /// Maximum gas allowed for this execution (in fractional GAS units)
    pub(crate) gas_limit: u64,
}

impl std::fmt::Debug for ExecutionEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecutionEngine")
            .field("state", &self.state)
            .field("is_jumping", &self.is_jumping)
            .field("invocation_depth", &self.invocation_stack.len())
            .field("instructions_executed", &self.instructions_executed)
            .field("gas_consumed", &self.gas_consumed)
            .field("gas_limit", &self.gas_limit)
            .finish_non_exhaustive()
    }
}

mod context;
mod control_flow;
mod core;
mod drop;
mod exception;
mod execution;
pub(crate) mod fast_loop;
mod interop;
mod stack;

#[cfg(test)]
mod deep_nesting_tests;
#[cfg(test)]
mod stack_reuse_tests;
#[cfg(test)]
mod tests;
