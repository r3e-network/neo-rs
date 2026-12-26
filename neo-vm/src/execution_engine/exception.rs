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
        let (end_pointer, pending) = {
            let context = self
                .current_context_mut()
                .ok_or_else(|| VmError::invalid_operation_msg("No current context"))?;

            let mut popped = context
                .pop_try_context()
                .ok_or_else(|| VmError::invalid_operation_msg("No try stack"))?;

            (popped.end_pointer(), popped.take_exception())
        };

        if let Some(exception) = pending {
            // neo-vm v3.11.5 (PR #607): the handler's pending exception moves to the
            // next handler together with its stack reference.
            let refs_delta = self.execute_throw_transferred_with_host(Some(exception), host)?;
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

    /// Releases any exception reference retained on `uncaught_exception` after an
    /// inner frame exited a pending `finally` block via `RET` (`neo-vm` v3.11.5 PR #607).
    pub(crate) fn release_uncaught_exception(&mut self) {
        if let Some(retained) = self.retained_exception.take() {
            self.reference_counter.remove_stack_reference(&retained);
        }
    }

    /// Executes a throw operation for a newly constructed (uncounted) exception item.
    pub fn execute_throw(&mut self, ex: Option<StackItem>) -> VmResult<()> {
        let result = match ex {
            Some(item) => self
                .execute_throw_new_item_counted_with_host(item, None)
                .map(|_| ()),
            None => self.execute_throw_inner(None, None).map(|_| ()),
        };
        if matches!(result, Err(VmError::UnhandledException(_))) {
            self.set_state(VMState::FAULT);
        }
        result
    }

    /// Executes a throw operation for a VM-created item (such as an out-of-range
    /// message) that was not popped from the evaluation stack (`ExecuteThrowNewItem`).
    ///
    /// Adds a stack reference before delegating to `execute_throw_inner`, and
    /// increments the returned reference delta by `1` to account for that reference.
    pub fn execute_throw_new_item_counted_with_host<'h>(
        &mut self,
        ex: StackItem,
        host: Option<&mut (dyn crate::interop_service::InteropHost + 'h)>,
    ) -> VmResult<i64> {
        self.reference_counter.add_stack_reference(&ex, 1);
        let refs_delta = self.execute_throw_inner(Some(ex), host)?;
        Ok(refs_delta + 1)
    }

    /// Executes a throw operation for a newly constructed (uncounted) exception item,
    /// reporting the reference-count delta it applied.
    pub fn execute_throw_counted(&mut self, ex: Option<StackItem>) -> VmResult<i64> {
        self.execute_throw_counted_with_host(ex, None)
    }

    /// Executes a throw operation for a newly constructed (uncounted) exception item
    /// with an explicit scoped interop host.
    pub fn execute_throw_counted_with_host<'h>(
        &mut self,
        ex: Option<StackItem>,
        host: Option<&mut (dyn crate::interop_service::InteropHost + 'h)>,
    ) -> VmResult<i64> {
        match ex {
            Some(item) => self.execute_throw_new_item_counted_with_host(item, host),
            None => self.execute_throw_inner(None, host),
        }
    }

    /// Executes a throw operation where the caller transfers ownership of `ex`'s
    /// existing stack reference (`THROW` via `pop_no_ref`, `ENDFINALLY` via
    /// `take_exception`).
    pub(crate) fn execute_throw_transferred_with_host<'h>(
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

        let refs_before = self.reference_count();
        self.release_uncaught_exception();
        self.uncaught_exception = ex;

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
                    // This handler cannot take the exception, so drop the one it was pending on.
                    if let Some(mut popped) = self.invocation_stack[frame_idx].pop_try_context() {
                        popped.discard_exception(&self.reference_counter);
                    }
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
                // No handler takes the exception, so the caller-transferred reference is dropped.
                // State transitions to FAULT in `on_fault` AFTER `post_execute_instruction`
                // (matching C# Neo.VM v3.11.5 `ExecutionEngine.ExecuteNext`).
                self.reference_counter.remove_stack_reference(&exception);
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

        let refs_delta = refs_before - self.reference_count();
        if is_catch {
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
            // The exception moves to the catch block together with its existing stack reference.
            if let Some(exception) = self.uncaught_exception.take() {
                context.push_item_counted(exception, 0);
            }
            context.set_instruction_pointer(target_position);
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
            // Hold the pending exception like a slot value so its reference stays counted.
            if let Some(exception) = self.uncaught_exception.clone() {
                try_context.hold_exception(exception);
            }
            context.set_instruction_pointer(target_position);
        }

        self.is_jumping = true;
        Ok(refs_delta)
    }
}
