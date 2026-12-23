//
// context.rs - Context management (load, unload, remove, create)
//

use super::{ExecutionContext, ExecutionEngine, InteropHost, Script, VMState, VmError, VmResult};
use std::sync::Arc;

impl ExecutionEngine {
    /// Loads a context into the invocation stack without a scoped interop host.
    pub fn load_context(&mut self, context: ExecutionContext) -> VmResult<()> {
        self.load_context_with_host(context, None)
    }

    /// Loads a context into the invocation stack, notifying `host` if supplied.
    pub fn load_context_with_host<'h>(
        &mut self,
        context: ExecutionContext,
        host: Option<&mut (dyn InteropHost + 'h)>,
    ) -> VmResult<()> {
        if self.invocation_stack.len() >= self.limits.max_invocation_stack_size as usize {
            return Err(VmError::invalid_operation_msg(format!(
                "MaxInvocationStackSize exceed: {}",
                self.invocation_stack.len()
            )));
        }

        // Push the context onto the invocation stack
        self.invocation_stack.push(context);

        if let Some(h) = host {
            h.on_current_context_loaded(self)?;
        }

        Ok(())
    }

    /// Unloads a context from the invocation stack without a scoped interop host.
    pub fn unload_context(&mut self, context: &mut ExecutionContext) -> VmResult<()> {
        self.unload_context_with_host(context, None)
    }

    /// Unloads a context from the invocation stack, notifying `host` if supplied.
    pub fn unload_context_with_host<'h>(
        &mut self,
        context: &mut ExecutionContext,
        host: Option<&mut (dyn InteropHost + 'h)>,
    ) -> VmResult<()> {
        // Update current context
        if self.invocation_stack.is_empty() {
            // No more contexts
        } else {
            // Get the new current context
        }

        if context.has_static_fields() {
            let current_shares_static = self
                .current_context()
                .is_some_and(|current| context.shares_static_fields_with(current));
            if !current_shares_static {
                context.clear_static_fields_references();
            }
        }

        if let Some(local_variables) = context.local_variables_mut() {
            local_variables.clear_references();
        }

        if let Some(arguments) = context.arguments_mut() {
            arguments.clear_references();
        }

        // neo-vm v3.11.5 (PR #607): drain pending exceptions from unloaded try blocks.
        while let Some(mut try_context) = context.pop_try_context() {
            if let Some(pending) = try_context.take_exception() {
                // A nested catch clears the field while an enclosing handler still owns its
                // exception. Keep it visible so the host rolls the frame back on return.
                if self.uncaught_exception.is_none() {
                    self.uncaught_exception = Some(pending.clone());
                }
                // Keep the exception counted while caller frames continue executing;
                // otherwise release the handler's reference.
                if !self.invocation_stack.is_empty() && self.retained_exception.is_none() {
                    self.retained_exception = Some(pending);
                } else {
                    self.reference_counter.remove_stack_reference(&pending);
                }
            }
        }
        if self.invocation_stack.is_empty() {
            self.release_uncaught_exception();
        }

        if let Some(h) = host {
            h.on_context_unloaded(self, context)?;
        }

        Ok(())
    }

    /// Removes a context from the invocation stack.
    ///
    /// The removed context is returned to the caller and keeps its evaluation
    /// stack contents, so its backing allocation is not recycled here. Contexts
    /// that are disposed of instead (`RET`, `THROW`) do hand their allocation
    /// back to the engine's allocator.
    pub fn remove_context(&mut self, context_index: usize) -> VmResult<ExecutionContext> {
        // Get the context
        if context_index >= self.invocation_stack.len() {
            return Err(VmError::invalid_operation_msg("Context index out of range"));
        }

        // Remove the context
        let mut context = self.invocation_stack.remove(context_index);

        if self.invocation_stack.is_empty() {
            self.set_state(VMState::HALT);
        }

        // Unload the context
        self.unload_context(&mut context)?;

        Ok(context)
    }

    /// Creates a new context with the specified script.
    ///
    /// The new context starts on a recycled evaluation-stack allocation when
    /// the engine's [`StackAllocator`](crate::memory::StackAllocator) has one,
    /// and allocates otherwise.
    #[must_use]
    pub fn create_context(
        &self,
        script: Script,
        rvcount: i32,
        initial_position: usize,
    ) -> ExecutionContext {
        self.create_context_with_shared_script(Arc::new(script), rvcount, initial_position)
    }

    /// Creates a new context sharing an existing `Arc<Script>` reference.
    #[must_use]
    pub fn create_context_with_shared_script(
        &self,
        script: Arc<Script>,
        rvcount: i32,
        initial_position: usize,
    ) -> ExecutionContext {
        let stack_buffer = self.stack_allocator.acquire();
        let mut context = ExecutionContext::new_with_shared_script_and_stack_buffer(
            script,
            rvcount,
            &self.reference_counter,
            stack_buffer,
        );
        context.set_instruction_pointer(initial_position);
        context
    }

    /// Hands a dead context's evaluation-stack backing allocation back to the
    /// allocator when the context is its exclusive owner.
    ///
    /// Returns `true` when the allocation was retained for reuse. The context
    /// must be leaving the VM for good: its evaluation stack is left without
    /// storage, and the entries it held are released when the returned buffer
    /// is cleared, exactly as dropping the context would have released them.
    ///
    /// A context whose stack is still aliased - which is the case for every
    /// context created by `CALL`, because it shares the caller's stack - is left
    /// untouched, so a surviving alias can never observe a recycled allocation.
    pub(crate) fn recycle_context_stack(&self, context: &mut ExecutionContext) -> bool {
        let Some(buffer) = context.take_exclusive_evaluation_buffer() else {
            return false;
        };
        self.stack_allocator.recycle(buffer).is_ok()
    }

    /// Loads a script and creates a new context.
    pub fn load_script(
        &mut self,
        script: Script,
        rvcount: i32,
        initial_position: usize,
    ) -> VmResult<&ExecutionContext> {
        let context = self.create_context(script, rvcount, initial_position);
        self.load_context(context)?;

        self.current_context()
            .ok_or_else(|| VmError::InvalidOperation {
                operation: "load_script".into(),
                reason: "No current execution context after loading".into(),
            })
    }
}
