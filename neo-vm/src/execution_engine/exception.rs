//
// exception.rs - Exception handling (try, catch, finally, throw)
//

use super::{ExecutionEngine, StackItem, TryFrom, VMState, VmError, VmResult};

impl ExecutionEngine {
    /// Executes a try block
    pub fn execute_try(&mut self, catch_offset: i32, finally_offset: i32) -> VmResult<()> {
        use crate::ExceptionHandlingContext;

        if catch_offset == 0 && finally_offset == 0 {
            return Err(VmError::invalid_operation_msg(
                "Both catch and finally offsets cannot be 0",
            ));
        }

        let max_try_nesting = self.limits.max_try_nesting_depth as usize;

        let context = self
            .current_context_mut()
            .ok_or_else(|| VmError::invalid_operation_msg("No current context"))?;

        if context.try_stack_len() >= max_try_nesting {
            return Err(VmError::MaxTryNestingDepthExceeded);
        }

        let base_ip = i32::try_from(context.instruction_pointer()).map_err(|_| {
            VmError::invalid_operation_msg("Instruction pointer exceeds 32-bit range")
        })?;

        let catch_pointer = if catch_offset == 0 {
            -1
        } else {
            base_ip
                .checked_add(catch_offset)
                .ok_or_else(|| VmError::InvalidJump(catch_offset))?
        };

        let finally_pointer = if finally_offset == 0 {
            -1
        } else {
            base_ip
                .checked_add(finally_offset)
                .ok_or_else(|| VmError::InvalidJump(finally_offset))?
        };

        context.push_try_context(ExceptionHandlingContext::new(
            catch_pointer,
            finally_pointer,
        ));

        Ok(())
    }

    /// Executes an end try operation
    pub fn execute_end_try(&mut self, end_offset: i32) -> VmResult<()> {
        use crate::ExceptionHandlingState;

        let context = self
            .current_context_mut()
            .ok_or_else(|| VmError::invalid_operation_msg("No current context"))?;

        if !context.has_try_context() {
            return Err(VmError::invalid_operation_msg("No try context"));
        }

        let current_try_snapshot = context
            .try_stack_last()
            .cloned()
            .expect("try stack should not be empty");

        let base_ip = i32::try_from(context.instruction_pointer()).map_err(|_| {
            VmError::invalid_operation_msg("Instruction pointer exceeds 32-bit range")
        })?;

        if current_try_snapshot.state() == ExceptionHandlingState::Finally {
            // C# ExecuteEndTry: ENDTRY is illegal inside a FINALLY block.
            return Err(VmError::invalid_operation_msg(
                "The opcode ENDTRY can't be executed in a FINALLY block",
            ));
        } else if current_try_snapshot.has_finally() {
            let finally_pointer = current_try_snapshot.finally_pointer();
            let finally_position = usize::try_from(finally_pointer)
                .map_err(|_| VmError::InvalidJump(finally_pointer))?;
            if finally_position > context.script().len() {
                return Err(VmError::InvalidJump(finally_pointer));
            }
            let try_entry = context
                .try_stack_last_mut()
                .expect("try stack should not be empty");
            try_entry.set_state(ExceptionHandlingState::Finally);

            let end_pointer = base_ip
                .checked_add(end_offset)
                .ok_or_else(|| VmError::InvalidJump(end_offset))?;
            try_entry.set_end_pointer(end_pointer);

            context.set_instruction_pointer(finally_position);
        } else {
            let end_pointer = base_ip
                .checked_add(end_offset)
                .ok_or_else(|| VmError::InvalidJump(end_offset))?;
            let end_position =
                usize::try_from(end_pointer).map_err(|_| VmError::InvalidJump(end_pointer))?;
            if end_position > context.script().len() {
                return Err(VmError::InvalidJump(end_pointer));
            }
            context.pop_try_context();
            context.set_instruction_pointer(end_position);
        }

        self.is_jumping = true;

        Ok(())
    }

    /// Executes an end finally operation without a scoped interop host.
    pub fn execute_end_finally(&mut self) -> VmResult<()> {
        self.execute_end_finally_with_host(None)
    }

    /// Executes an end finally operation, notifying `host` on any unwound contexts.
    pub fn execute_end_finally_with_host<'h>(
        &mut self,
        host: Option<&mut (dyn crate::interop_service::InteropHost + 'h)>,
    ) -> VmResult<()> {
        let end_pointer = {
            let context = self
                .current_context_mut()
                .ok_or_else(|| VmError::invalid_operation_msg("No current context"))?;

            if !context.has_try_context() {
                return Err(VmError::invalid_operation_msg("No try stack"));
            }

            let current_try_snapshot = context
                .try_stack_last()
                .expect("try stack should not be empty");

            let end_pointer = current_try_snapshot.end_pointer();
            context.pop_try_context();
            end_pointer
        };

        if self.uncaught_exception.is_some() {
            let exception = self.uncaught_exception.take();
            let refs_delta = self.execute_throw_counted_with_host(exception, host)?;
            self.collect_ref_delta(refs_delta);
        } else {
            let end_position =
                usize::try_from(end_pointer).map_err(|_| VmError::InvalidJump(end_pointer))?;
            let context = self
                .current_context_mut()
                .ok_or_else(|| VmError::invalid_operation_msg("No current context"))?;
            if end_position > context.script().len() {
                return Err(VmError::InvalidJump(end_pointer));
            }
            context.set_instruction_pointer(end_position);
            self.is_jumping = true;
        }

        Ok(())
    }

    /// Executes a throw operation
    pub fn execute_throw(&mut self, ex: Option<StackItem>) -> VmResult<()> {
        self.execute_throw_counted(ex).map(|_| ())
    }

    /// Executes a throw operation, reporting the reference-count delta it applied.
    ///
    /// neo-vm v3.11.2 `JumpTable.ExecuteThrow(engine, ex, out int refsDelta)`
    /// reports `before - after` over the contexts the unwind unloads plus the
    /// exception it pushes into a catch block; the delta feeds
    /// `RunStats.CollectRefDelta` for dynamic pricing.
    pub fn execute_throw_counted(&mut self, ex: Option<StackItem>) -> VmResult<i64> {
        self.execute_throw_inner(ex, None)
    }

    /// Executes a throw operation with an explicit scoped interop host.
    pub fn execute_throw_counted_with_host<'h>(
        &mut self,
        ex: Option<StackItem>,
        host: Option<&mut (dyn crate::interop_service::InteropHost + 'h)>,
    ) -> VmResult<i64> {
        self.execute_throw_inner(ex, host)
    }

    fn execute_throw_inner<'h>(
        &mut self,
        ex: Option<StackItem>,
        mut host: Option<&mut (dyn crate::interop_service::InteropHost + 'h)>,
    ) -> VmResult<i64> {
        use crate::ExceptionHandlingState;

        self.uncaught_exception = ex;

        let refs_before = self.reference_count();
        let stack_len = self.invocation_stack.len();
        let mut pop = 0usize;
        let mut found_handler: Option<(bool, i32, usize)> = None;

        // Phase 1: Scan the invocation stack top-down WITHOUT popping or unloading
        // frames (C# JumpTable.ExecuteThrow). If no handler catches the exception,
        // the invocation stack and host state remain intact when FAULTing.
        for reverse_idx in 0..stack_len {
            let frame_idx = stack_len - 1 - reverse_idx;
            loop {
                let (state, has_finally, catch_pointer, finally_pointer) = {
                    let context = &self.invocation_stack[frame_idx];
                    if let Some(try_context) = context.try_stack_last() {
                        (
                            try_context.state(),
                            try_context.has_finally(),
                            try_context.catch_pointer(),
                            try_context.finally_pointer(),
                        )
                    } else {
                        break;
                    }
                };

                if state == ExceptionHandlingState::Finally
                    || (state == ExceptionHandlingState::Catch && !has_finally)
                {
                    self.invocation_stack[frame_idx].pop_try_context();
                    continue;
                }

                if state == ExceptionHandlingState::Try && catch_pointer >= 0 {
                    let catch_position = usize::try_from(catch_pointer)
                        .map_err(|_| VmError::InvalidJump(catch_pointer))?;
                    found_handler = Some((true, catch_pointer, catch_position));
                } else {
                    let finally_position = usize::try_from(finally_pointer)
                        .map_err(|_| VmError::InvalidJump(finally_pointer))?;
                    found_handler = Some((false, finally_pointer, finally_position));
                }
                break;
            }

            if found_handler.is_some() {
                break;
            }
            pop += 1;
        }

        let Some((is_catch, target_pointer, target_position)) = found_handler else {
            if let Some(exception) = self.uncaught_exception.clone() {
                self.set_state(VMState::FAULT);
                return Err(VmError::UnhandledException(exception));
            }
            return Ok(refs_before - self.reference_count());
        };

        // Phase 2: Handler located `pop` frames down — unload all inner frames first.
        for _ in 0..pop {
            if let Some(mut ctx) = self.invocation_stack.pop() {
                self.unload_context_with_host(&mut ctx, host.as_deref_mut())?;
                self.recycle_context_stack(&mut ctx);
            }
        }

        let mut refs_delta = refs_before - self.reference_count();
        if is_catch {
            let refs_before_push = self.reference_count();
            {
                let context = self
                    .invocation_stack
                    .last_mut()
                    .expect("context should exist");
                if target_position > context.script().len() {
                    return Err(VmError::InvalidJump(target_pointer));
                }
                let try_context = context
                    .try_stack_last_mut()
                    .expect("try context should exist");
                try_context.set_state(ExceptionHandlingState::Catch);
                if let Some(exception) = self.uncaught_exception.take() {
                    context.push(exception)?;
                }
                context.set_instruction_pointer(target_position);
            }
            refs_delta += self.reference_count() - refs_before_push;
        } else {
            let context = self
                .invocation_stack
                .last_mut()
                .expect("context should exist");
            if target_position > context.script().len() {
                return Err(VmError::InvalidJump(target_pointer));
            }
            let try_context = context
                .try_stack_last_mut()
                .expect("try context should exist");
            try_context.set_state(ExceptionHandlingState::Finally);
            context.set_instruction_pointer(target_position);
        }

        self.is_jumping = true;
        Ok(refs_delta)
    }
}
