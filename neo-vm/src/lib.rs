// Copyright (c) 2024 R3E Network
// This file is part of the neo-rs project
// Licensed under the MIT License
// See LICENSE file for details

#![deny(unsafe_code)]
#![warn(missing_docs)]
//! # Neo Virtual Machine (`NeoVM`)
//!
//! Embedded Neo N3 virtual machine runtime used by `neo-execution`.
//!
//! This crate is self-contained and exposes the canonical [`ExecutionEngine`],
//! [`JumpTable`], [`ExecutionContext`], [`EvaluationStack`], [`StackItem`],
//! [`ReferenceCounter`], [`RwSetTracker`], opcode metadata, ABI value types,
//! and shared opcode semantics.
//!
//! ## Layer Position
//!
//! ```text
//! neo-execution (ApplicationEngine, native contracts, gas pricing)
//!        │
//!        ▼
//! neo-vm (ExecutionEngine, JumpTable, StackItem, OpCode)
//!        │
//!        ▼
//! neo-cryptography, neo-primitives
//! ```
//!
//! ## Key Components
//!
//! | Component | Purpose | Key Type |
//! |-----------|---------|----------|
//! | [`ExecutionEngine`] | Core VM execution loop | `ExecutionEngine` |
//! | [`EvaluationStack`] | Operand stack | `EvaluationStack` |
//! | [`ExecutionContext`] | Script execution context | `ExecutionContext` |
//! | [`JumpTable`] | Opcode dispatch handlers | `JumpTable` |
//! | [`StackItem`] | VM value types | `StackItem` |
//! | [`RwSetTracker`] | Read/write-set tracking for parallel execution | `RwSetTracker` |
//!
//! ## Gas Metering
//!
//! `neo-vm` itself is gas-table-agnostic: it exposes execution hooks and
//! [`run_stats::RunStats`], while `neo-execution` owns the protocol femtoGAS
//! tables and hardfork-gated pricing (`HF_Huyao` dynamic pricing and legacy
//! static opcode fees).
//!
//! ## Quick Start
//!
//! ```rust,ignore
//! use neo_vm::{ExecutionEngine, OpCode, Script, VmResult, VmState};
//!
//! # fn example() -> VmResult<()> {
//! let script = Script::new(
//!     vec![
//!         OpCode::PUSH1.byte(),
//!         OpCode::PUSH2.byte(),
//!         OpCode::ADD.byte(),
//!         OpCode::RET.byte(),
//!     ],
//!     false,
//! )?;
//!
//! let mut engine = ExecutionEngine::new(None);
//! engine.load_script(script, -1, 0)?;
//! assert_eq!(engine.execute(), VmState::Halt);
//! assert_eq!(engine.result_stack().peek(0)?.as_int()?, 3.into());
//! # Ok(())
//! # }
//! ```

// Keep public API documentation warnings visible to maintainers.
#![warn(rustdoc::missing_crate_level_docs)]

// Vendored modules use `alloc::` paths; make the crate nameable crate-wide.
extern crate alloc;

// ============================================================================
// Core VM Modules
// ============================================================================

/// Binary serialization for VM stack items.
pub mod binary_serializer;

/// VM error types and result handling.
pub mod error;

/// Type-safe evaluation stack implementation.
///
/// The [`EvaluationStack`] is the primary operand stack for VM operations.
/// It provides type-safe operations and automatic reference counting.
pub mod evaluation_stack;

/// Script execution context with local variables.
///
/// Each [`ExecutionContext`] represents a call frame with:
/// - Instruction pointer
/// - Evaluation stack
/// - Local variables
/// - Static fields
pub mod execution_context;

/// Core VM execution engine.
///
/// The [`ExecutionEngine`] is the main VM that:
/// - Executes scripts
/// - Manages the context stack
/// - Handles the instruction cycle
/// - Tracks gas consumption
pub mod execution_engine;

/// JSON serialization for VM stack items.
pub mod json_serializer;

/// Interoperable trait for smart contract state round-tripping.
pub mod interoperable;

/// NotifyEventArgs for smart contract event notifications.
pub mod notify_event_args;

/// Interop service registry.
///
/// [`InteropService`] manages native contract methods accessible via SYSCALL.
pub mod interop_service;

/// Stateful opcode dispatch adapters.
///
/// The [`JumpTable`] handles neo-rs execution state and delegates shared opcode
/// metadata and ABI-level behavior to the vendored VM core wherever possible.
pub mod jump_table;

/// Reference counting for garbage collection.
pub mod reference_counter;

/// Per-instruction runtime statistics used to price opcodes dynamically.
///
/// Mirrors `Neo.VM.RunStats` at neo-vm v3.11.2: the jump table fills one in while
/// an instruction executes and the host reads it from the post-instruction hook
/// to price the opcode since `HF_Huyao`.
pub mod run_stats;

/// Script validation and execution utilities.
pub mod script;

/// Script builder for programmatically constructing VM scripts.
pub mod script_builder;

/// Slot storage for locals, arguments, and static fields.
pub mod slot;

/// Native VM stack item engine.
///
/// [`StackItem`] is this crate's own enum with inherent constructors and
/// conversion helpers (e.g. `true_value`, `from_i64`, `as_int`).
pub mod stack_item;

/// Witness-rule stack projection (`ToStackItem` / `ToStackValue` for
/// `neo-primitives`'s `WitnessCondition` / `WitnessRule`).
pub mod stack_projection;

// ============================================================================
// Vendored VM Modules (formerly the external the vendored VM core crate)
//
// These modules were vendored into `neo-vm` so the crate is fully
// self-contained. They expose the canonical opcode metadata, ABI-level stack
// value semantics, interpreter, and shared host/runtime helpers. The public
// surface below mirrors the previous the vendored VM core API so downstream code keeps
// working via `neo_vm::*`.
// ============================================================================

/// Transaction-scoped bump/region arena for steady-state zero-allocation VM execution.
pub mod arena;

/// Object pools and pooled containers for high-performance VM execution.
pub mod memory;

/// ABI encoding and stack value types.
pub mod abi;
mod host;
mod rw_set_tracker;
pub mod semantics;
mod tree_convert;
mod vm;

// Public re-export surface.
pub use abi::{
    COMPACT_TAG_ARRAY, COMPACT_TAG_BIG_INTEGER, COMPACT_TAG_BOOLEAN, COMPACT_TAG_BUFFER,
    COMPACT_TAG_BYTESTRING, COMPACT_TAG_INTEGER, COMPACT_TAG_INTEROP, COMPACT_TAG_ITERATOR,
    COMPACT_TAG_MAP, COMPACT_TAG_NULL, COMPACT_TAG_POINTER, COMPACT_TAG_STRUCT,
    NEOVM_STACK_ITEM_TYPE_ANY, NEOVM_STACK_ITEM_TYPE_ARRAY, NEOVM_STACK_ITEM_TYPE_BOOLEAN,
    NEOVM_STACK_ITEM_TYPE_BUFFER, NEOVM_STACK_ITEM_TYPE_BYTESTRING, NEOVM_STACK_ITEM_TYPE_INTEGER,
    NEOVM_STACK_ITEM_TYPE_INTEROP_INTERFACE, NEOVM_STACK_ITEM_TYPE_MAP,
    NEOVM_STACK_ITEM_TYPE_POINTER, NEOVM_STACK_ITEM_TYPE_STRUCT, STACK_VALUE_CODEC_TAG_ARRAY,
    STACK_VALUE_CODEC_TAG_BIG_INTEGER, STACK_VALUE_CODEC_TAG_BOOLEAN, STACK_VALUE_CODEC_TAG_BUFFER,
    STACK_VALUE_CODEC_TAG_BYTESTRING, STACK_VALUE_CODEC_TAG_INTEGER, STACK_VALUE_CODEC_TAG_INTEROP,
    STACK_VALUE_CODEC_TAG_ITERATOR, STACK_VALUE_CODEC_TAG_MAP, STACK_VALUE_CODEC_TAG_NULL,
    STACK_VALUE_CODEC_TAG_POINTER, STACK_VALUE_CODEC_TAG_STRUCT, StackItemType, StackValue,
    VmState, byte_sequence_bytes, byte_sequence_len, concat_splice_values,
    default_value_for_type_tag, encode_integer, encode_integer_fixed,
    new_array_default_value_for_neovm_type_tag, new_array_default_value_for_type_tag,
    normalize_stack_item_type_tag, pop_byte_arg, slice_splice_value, stack_value_as_bool,
    stack_value_as_bytes, stack_value_as_fixed_bytes, stack_value_as_i64, stack_value_as_string,
    stack_value_as_u8, stack_value_as_u32, stack_value_into_items, stack_value_span_bytes,
};
pub use host::{interop_hash, syscall_arg_count};
pub use rw_set_tracker::{
    RwKey, RwKeyHashBuilder, RwKeyHasher, RwKeySet, RwKeyVersionMap, RwSetTracker,
};
pub use vm::{
    DEFAULT_MAX_INVOCATION_DEPTH, DEFAULT_MAX_STACK_DEPTH, ExceptionHandlingContext,
    ExceptionHandlingState, ExecutionEngineLimits, FromOperand, Instruction, InstructionError,
    InstructionErrorKind, InstructionResult, MAX_COMPOUND_NESTING_DEPTH, MAX_ITEM_SIZE,
    MAX_SCRIPT_SIZE, OpCode, ScriptInstruction, ValidatedScript, ValidationResult,
    VmOrderedDictionary,
};
pub use vm::{
    instruction_jump_target, instruction_try_targets, next_stack_item_id,
    parse_script_instructions, validate_script, validate_strict_script,
};

// ============================================================================
// Public Re-exports from neo-vm (stateful host types)
// ============================================================================

pub use binary_serializer::BinarySerializer;
pub use error::{VmError, VmResult};
pub use evaluation_stack::EvaluationStack;
pub use execution_context::ExecutionContext;
pub use execution_engine::ExecutionEngine;
pub use interop_service::{FAST_GAS_SLOW_OPCODE, FastGasPlan, InteropService};

pub use interoperable::Interoperable;
pub use json_serializer::JsonSerializer;
pub use jump_table::JumpTable;
pub use notify_event_args::NotifyEventArgs;
pub use reference_counter::ReferenceCounter;
pub use script::Script;
pub use script_builder::ScriptBuilder;
pub use slot::Slot;
pub use stack_item::{StackItem, StackItemExt};
pub use stack_projection::{
    ToStackItem, ToStackValue, witness_condition_to_stack_item, witness_condition_to_stack_value,
    witness_rule_to_stack_item, witness_rule_to_stack_value,
};

// ============================================================================
// I/O Abstraction
// ============================================================================

/// Production I/O implementation.
pub use neo_primitives::codec as io;

// ============================================================================
// Fast Path Execution Vocabulary
// ============================================================================

/// Fast path execution vocabulary shared with the application engine.
///
/// The VM owns the fast-path error type and a generic, semantics-free bytecode
/// cursor. Application-level fast-path routing (NEP-17 transfer parsing,
/// transaction classification, block-script recognition) lives in
/// `neo-smart-contract`, together with `StorageContext` and the JSON-RPC stack
/// envelope, because those are application-host and RPC concerns rather than
/// VM concerns. The VM declares no dependency on those crates, so no re-export
/// shim exists here.
pub mod fast_path;
