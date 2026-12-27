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

use crate::error::VmError;
use crate::error::VmResult;
use crate::evaluation_stack::EvaluationStack;
use crate::execution_context::ExecutionContext;
use crate::interop_service::{InteropHost, InteropService};
use crate::jump_table::JumpTable;
use crate::memory::{StackAllocator, StackAllocatorLimits, StackAllocatorStats};
use crate::reference_counter::ReferenceCounter;
use crate::run_stats::RunStats;
use crate::script::Script;
use crate::stack_item::StackItem;
use neo_primitives::CallFlags;

use std::borrow::Cow;
use std::convert::TryFrom;

/// Default gas limit for execution (20 GAS)
/// This is a reasonable default to prevent infinite loops and resource exhaustion
/// Value is in fractional GAS units where 1 GAS = 100_000_000 (10^8)
pub const DEFAULT_GAS_LIMIT: u64 = 20_0000_0000; // 20 GAS

use crate::{ExecutionEngineLimits, VmState as VMState};

// Keep terminal causes needed by the host separate from exception text.
// A contract controls the text of a THROW, never this classification.
enum FaultKind {
    Other,
    UnhandledException,
    ExecutionTimeout,
}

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

    /// Cached result of [`InteropHost::needs_post_execute`] for the active scoped host.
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

    /// Exception reference retained on `uncaught_exception` after an inner frame
    /// exited a pending `finally` block via `RET` (`neo-vm` v3.11.5 PR #607).
    pub(crate) retained_exception: Option<StackItem>,

    fault_kind: FaultKind,

    /// Number of instructions executed during this execution session.
    pub instructions_executed: u64,

    /// Total gas consumed during execution (in fractional GAS units, 1 GAS = 10^8)
    pub(crate) gas_consumed: u64,

    /// Maximum gas allowed for this execution (in fractional GAS units)
    pub(crate) gas_limit: u64,

    /// Optional wall-clock execution deadline for non-replay entry paths (RPC, MemPool).
    /// Must remain `None` during deterministic block execution and replay.
    pub(crate) execution_deadline: Option<std::time::Instant>,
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
#[cfg(target_arch = "x86_64")]
pub(crate) mod jit_loop;
mod stack;

#[cfg(test)]
mod deep_nesting_tests;
#[cfg(test)]
mod stack_reuse_tests;
#[cfg(test)]
mod tests;
