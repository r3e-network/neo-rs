//! Diagnostic trait for ApplicationEngine.

use neo_primitives::UInt160;
use neo_vm::ExecutionContext;
use neo_vm::ExecutionEngine;
use neo_vm::Instruction;
use neo_vm::StackItem;

/// Diagnostic interface for ApplicationEngine.
pub trait Diagnostic: std::fmt::Debug + Send {
    /// Called when ApplicationEngine is initialized
    fn initialized(&mut self, engine: &mut crate::application_engine::ApplicationEngine);

    /// Called when ApplicationEngine is disposed
    fn disposed(&mut self);

    /// Called when an ExecutionContext is loaded
    fn context_loaded(&mut self, context: &ExecutionContext);

    /// Called when an ExecutionContext is unloaded
    fn context_unloaded(&mut self, context: &ExecutionContext);

    /// Called before executing an instruction
    fn pre_execute_instruction(&mut self, instruction: &Instruction);

    /// Called before executing an instruction with access to the VM engine.
    fn pre_execute_instruction_with_engine(
        &mut self,
        _engine: &ExecutionEngine,
        instruction: &Instruction,
    ) {
        self.pre_execute_instruction(instruction);
    }

    /// Called after executing an instruction
    fn post_execute_instruction(&mut self, instruction: &Instruction);

    /// Called after executing an instruction with access to the VM engine.
    fn post_execute_instruction_with_engine(
        &mut self,
        _engine: &ExecutionEngine,
        instruction: &Instruction,
    ) {
        self.post_execute_instruction(instruction);
    }

    /// Called when a native contract dynamically calls another contract method.
    fn call_from_native(&mut self, _hash: &UInt160, _method: &str, _args: &[StackItem]) {}
}
