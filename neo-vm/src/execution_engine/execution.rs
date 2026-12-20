//
// execution.rs - Main execution loop and instruction execution
//

use super::{ExecutionEngine, InteropHost, RunStats, VMState, VmError, VmResult};
use crate::{Instruction, OpCode};

impl ExecutionEngine {
    #[inline]
    fn execute_cached_step<'h>(
        &mut self,
        host: Option<&mut (dyn InteropHost + 'h)>,
    ) -> VmResult<()> {
        let Some(context) = self.invocation_stack.last() else {
            self.set_state(VMState::HALT);
            return Ok(());
        };
        let ip = context.instruction_pointer();
        let script = context.script();

        if ip >= script.len() {
            self.is_jumping = false;
            return self.execute_instruction(&Instruction::ret(), None, None, host);
        }

        self.execute_next_with_host(host)
    }

    /// Attempts to execute a single self-contained pure-primitive entry script
    /// (straight-line or structured branches/loops) through
    /// [`crate::register_ir::RegisterIrProgram`] and the attached background W^X
    /// Cranelift JIT compiler when `feature = "jit"` is active.
    ///
    /// For host-attached executions (such as `ApplicationEngine`), runs only
    /// when `host.prepare_fast_gas()` provides a static per-opcode femtoGAS plan
    /// covering every reachable opcode in the script, enforcing exact gas and
    /// instruction budgets and firing `commit_fast_gas` + `on_context_unloaded`
    /// identically to the canonical interpreter.
    #[cfg(feature = "jit")]
    fn try_execute_register_ir_entry<'h>(
        &mut self,
        mut host: Option<&mut (dyn InteropHost + 'h)>,
    ) -> bool {
        if self.jit_compiler.is_none()
            || self.execution_deadline.is_some()
            || self.invocation_stack.len() != 1
            || self.instructions_executed != 0
            || !self.result_stack.is_empty()
            || self.reference_counter.count() != 0
            || self.is_jumping
        {
            return false;
        }
        let script_sha256 = {
            let Some(context) = self.invocation_stack.first() else {
                return false;
            };
            if context.rvcount() != -1
                || context.instruction_pointer() != 0
                || !context.evaluation_stack().is_empty()
                || context.local_variables().is_some()
                || context.arguments().is_some()
                || context.has_static_fields()
                || context.script().is_empty()
            {
                return false;
            }
            context.script().sha256()
        };
        let key = crate::jit::JitCacheKey {
            script_hash: script_sha256,
            hardfork_mask: 0,
            limits_digest: (u64::from(self.limits.max_stack_size) << 32)
                | u64::from(self.limits.max_shift.cast_unsigned()),
        };
        let step_budget = self.limits.max_instructions;

        // Warm JIT cache hit: execute finalized W^X native code directly without
        // re-lowering NeoVM bytecode to RegisterIR.
        let warm_compiled = self.jit_compiler.as_ref().and_then(|jit| jit.get(&key));
        let (out_stack, insn_count, spent_gas) = if let Some(compiled) = warm_compiled {
            if !compiled.matches_entry_limits(step_budget, self.limits.max_stack_size as usize) {
                return false;
            }
            let (opcode_femto, gas_budget) = match host.as_deref_mut() {
                Some(h) => {
                    let Some(plan) = h.prepare_fast_gas(self) else {
                        return false;
                    };
                    if !compiled.all_opcodes_fast_priced(plan.opcode_femto) {
                        return false;
                    }
                    (plan.opcode_femto, plan.budget_femto)
                }
                None => (&crate::register_ir::ZERO_GAS_TABLE, u64::MAX),
            };
            let mut buf = Vec::with_capacity(compiled.output_len());
            let Some((count, gas)) = compiled.execute_into_with_budget_and_gas(
                &[],
                &[],
                step_budget,
                opcode_femto,
                gas_budget,
                &mut buf,
            ) else {
                return false;
            };
            (buf, count, gas)
        } else {
            let Some(ir) = self
                .invocation_stack
                .first()
                .and_then(|context| context.script().cached_register_ir())
                .cloned()
            else {
                return false;
            };
            if ir.min_locals != 0
                || ir.min_args != 0
                || (!ir.has_branches && ir.neovm_instruction_count > step_budget)
                || ir.init_locals.saturating_add(ir.reg_count) > self.limits.max_stack_size as usize
            {
                return false;
            }
            let (opcode_femto, gas_budget) = match host.as_deref_mut() {
                Some(h) => {
                    let Some(plan) = h.prepare_fast_gas(self) else {
                        return false;
                    };
                    if !ir.all_opcodes_fast_priced(plan.opcode_femto) {
                        return false;
                    }
                    (plan.opcode_femto, plan.budget_femto)
                }
                None => (&crate::register_ir::ZERO_GAS_TABLE, u64::MAX),
            };
            if let Some(jit) = self.jit_compiler.as_ref() {
                let mut buf = Vec::with_capacity(ir.live_stack.len());
                let Some((count, gas)) = jit.execute_into_with_jit_or_ir_and_gas(
                    key,
                    &ir,
                    &mut [],
                    &mut [],
                    step_budget,
                    opcode_femto,
                    gas_budget,
                    &mut buf,
                ) else {
                    return false;
                };
                (buf, count, gas)
            } else {
                let Some((res, gas)) = ir.execute_with_budget_and_gas(
                    &mut [],
                    &mut [],
                    step_budget,
                    opcode_femto,
                    gas_budget,
                ) else {
                    return false;
                };
                (res.stack, res.neovm_instruction_count, gas)
            }
        };

        // Commit stack items, exact instruction count, and exact femtoGAS atomically.
        let Some(mut ctx) = self.invocation_stack.pop() else {
            return false;
        };
        for val in out_stack {
            let item = match val {
                crate::register_ir::RegVal::Int(v) => crate::StackItem::from_int(v),
                crate::register_ir::RegVal::Bool(b) => crate::StackItem::from_bool(b),
            };
            let _ = self.result_stack.push(item);
        }
        self.instructions_executed = insn_count;
        if let Some(h) = host {
            h.commit_fast_gas(spent_gas);
            if let Err(err) = h.on_context_unloaded(self, &ctx) {
                self.recycle_context_stack(&mut ctx);
                self.on_fault(err);
                return true;
            }
        }
        self.recycle_context_stack(&mut ctx);
        self.set_state(VMState::HALT);
        true
    }

    /// Starts execution of the VM without an interop host.
    pub fn execute(&mut self) -> VMState {
        if self.state == VMState::BREAK {
            self.set_state(VMState::NONE);
        }

        #[cfg(feature = "jit")]
        if self.try_execute_register_ir_entry(None) {
            return self.state;
        }

        self.execute_loop(None)
    }

    /// Starts execution of the VM with an explicit scoped [`InteropHost`].
    ///
    /// Passing `host` as an explicit mutable reference removes all self-referential
    /// raw pointers and aliasing `&mut` hazards.
    pub fn execute_with_host<'h>(&mut self, host: &mut (dyn InteropHost + 'h)) -> VMState {
        if self.state == VMState::BREAK {
            self.set_state(VMState::NONE);
        }

        let prev_post = self.host_needs_post_execute;
        self.host_needs_post_execute = host.needs_post_execute();
        #[cfg(feature = "jit")]
        let state = if self.try_execute_register_ir_entry(Some(&mut *host)) {
            self.state
        } else {
            self.execute_loop(Some(host))
        };
        #[cfg(not(feature = "jit"))]
        let state = self.execute_loop(Some(host));
        self.host_needs_post_execute = prev_post;
        state
    }

    fn execute_loop<'h>(&mut self, mut host: Option<&mut (dyn InteropHost + 'h)>) -> VMState {
        // Execute until HALT or FAULT
        while self.state != VMState::HALT && self.state != VMState::FAULT {
            if self.invocation_stack.is_empty() {
                self.set_state(VMState::HALT);
                break;
            }
            self.run_fast_burst(host.as_deref_mut());
            if let Err(err) = self.check_execution_deadline() {
                self.on_fault(err);
                break;
            }
            if self.invocation_stack.is_empty() {
                self.set_state(VMState::HALT);
                break;
            }
            if let Err(err) = self.execute_cached_step(host.as_deref_mut()) {
                self.on_fault(err);
            }
        }

        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                final_state = ?self.state,
                instructions_executed = self.instructions_executed,
                gas_consumed = self.gas_consumed,
                "VM execution completed"
            );
        }

        self.state
    }

    /// Executes instructions until `HALT`, `FAULT`,
    /// or `invocation_stack().len() <= target_depth`.
    pub fn execute_until_invocation_stack_depth(&mut self, target_depth: usize) -> VMState {
        self.execute_until_depth_loop(target_depth, None)
    }

    /// Executes instructions with a scoped [`InteropHost`] until `HALT`, `FAULT`,
    /// or `invocation_stack().len() <= target_depth`.
    pub fn execute_until_invocation_stack_depth_with_host<'h>(
        &mut self,
        host: &mut (dyn InteropHost + 'h),
        target_depth: usize,
    ) -> VMState {
        let prev_post = self.host_needs_post_execute;
        self.host_needs_post_execute = host.needs_post_execute();
        let state = self.execute_until_depth_loop(target_depth, Some(host));
        self.host_needs_post_execute = prev_post;
        state
    }

    fn execute_until_depth_loop<'h>(
        &mut self,
        target_depth: usize,
        mut host: Option<&mut (dyn InteropHost + 'h)>,
    ) -> VMState {
        while self.state != VMState::HALT
            && self.state != VMState::FAULT
            && self.invocation_stack.len() > target_depth
        {
            self.run_fast_burst(host.as_deref_mut());
            if let Err(err) = self.check_execution_deadline() {
                self.on_fault(err);
                return VMState::FAULT;
            }
            if self.invocation_stack.len() <= target_depth
                || self.state == VMState::HALT
                || self.state == VMState::FAULT
            {
                break;
            }
            if let Err(err) = self.execute_cached_step(host.as_deref_mut()) {
                self.on_fault(err);
                return VMState::FAULT;
            }
        }

        self.state
    }

    /// Executes the next instruction without an interop host.
    pub fn execute_next(&mut self) -> VmResult<()> {
        self.execute_next_with_host(None)
    }

    /// Executes the next instruction with an explicit scoped [`InteropHost`].
    pub fn execute_next_with_host<'h>(
        &mut self,
        host: Option<&mut (dyn InteropHost + 'h)>,
    ) -> VmResult<()> {
        if self.state == VMState::HALT || self.state == VMState::FAULT {
            return Ok(());
        }

        if self.invocation_stack.is_empty() {
            self.set_state(VMState::HALT);
            return Ok(());
        }

        self.is_jumping = false;

        // Get the current context
        let context = self
            .current_context()
            .ok_or_else(|| VmError::invalid_operation_msg("No current context"))?;

        if context.instruction_pointer() >= context.script().len() {
            // neo-vm v3.11.2 `ExecuteNext` substitutes `Instruction.RET` when
            // the instruction pointer is past the end of the script and runs
            // it through the same pre/post instruction hooks as any other
            // instruction, without moving the instruction pointer. The post
            // hook receives `null` as the current instruction so the host
            // charges nothing for it.
            return self.execute_instruction(&Instruction::ret(), None, None, host);
        }

        self.execute_next_internal(host)
    }

    /// Executes the next instruction - C# API compatibility
    /// This matches the C# `ExecutionEngine.ExecuteNextInstruction()` method exactly
    pub fn execute_next_instruction(&mut self) -> VmResult<()> {
        self.execute_next()
    }

    /// Executes the next instruction in step mode (for debugging/testing).
    /// This matches C# `ExecuteNext` behavior for step-by-step execution.
    pub fn step_next(&mut self) -> VMState {
        if self.invocation_stack.is_empty() {
            self.set_state(VMState::HALT);
            return self.state;
        }

        // Try to execute the next instruction
        match self.execute_next() {
            Ok(()) => {
                // unless we're already in HALT or FAULT state
                if self.state != VMState::HALT && self.state != VMState::FAULT {
                    self.set_state(VMState::BREAK);
                }
                self.state
            }
            Err(err) => {
                self.on_fault(err);
                self.state
            }
        }
    }

    /// Internal implementation of `execute_next`.
    #[inline(always)]
    fn execute_next_internal<'h>(
        &mut self,
        host: Option<&mut (dyn InteropHost + 'h)>,
    ) -> VmResult<()> {
        // Check instruction limit before executing
        let max_instructions = self.limits.max_instructions;
        if self.instructions_executed >= max_instructions {
            return Err(VmError::instruction_limit_exceeded(
                self.instructions_executed,
                max_instructions,
            ));
        }
        self.instructions_executed += 1;

        let context_index = self.invocation_stack.len() - 1;

        // Decode directly onto the stack to bypass the `RwLock<HashMap>` + `Arc<Instruction>` cache.
        let instruction = {
            let context = self
                .invocation_stack
                .get(context_index)
                .ok_or_else(|| VmError::invalid_operation_msg("No current context"))?;
            context
                .script()
                .decode_instruction_stack(context.instruction_pointer())?
        };

        self.execute_instruction(&instruction, Some(&instruction), Some(context_index), host)
    }

    /// Runs one instruction through the pre hook, its handler and the post
    /// hook, matching the body of neo-vm v3.11.2 `ExecutionEngine.ExecuteNext`:
    ///
    /// ```text
    /// RunStats runStats = default;
    /// PreExecuteInstruction(instruction);
    /// try { JumpTable[instruction.OpCode](this, instruction, ref runStats); }
    /// finally { PostExecuteInstruction(currentInstruction, runStats); }
    /// ```
    ///
    /// `current_instruction` is `None` only for the implicit `RET` at the end of
    /// a script, and `context_index` is the context whose instruction pointer is
    /// advanced when the instruction did not jump.
    #[inline(always)]
    fn execute_instruction<'h>(
        &mut self,
        instruction: &Instruction,
        current_instruction: Option<&Instruction>,
        context_index: Option<usize>,
        mut host: Option<&mut (dyn InteropHost + 'h)>,
    ) -> VmResult<()> {
        self.run_stats = RunStats::default();
        self.pre_execute_instruction(instruction)?;

        if let Some(h) = host.as_deref_mut() {
            h.pre_execute_instruction(self, instruction)?;
        }

        // Execute the instruction - direct array access for optimal dispatch.
        // When a scoped host is active, host-observable opcodes receive `host`
        // directly (preserving hardfork-specific handler variants).
        let opcode = instruction.opcode();
        if self.execution_deadline.is_some() && opcode == OpCode::SYSCALL {
            self.check_execution_deadline()?;
        }
        let handler = self.jump_table.get_handler_by_u8(opcode.byte());
        let result = match handler {
            Some(h) => {
                if let Some(active_host) = host.as_deref_mut() {
                    match opcode {
                        OpCode::SYSCALL => {
                            self.on_syscall_with_host(instruction.token_u32(), Some(active_host))
                        }
                        OpCode::CALLT => {
                            self.invoke_callt_with_host(instruction.token_u16(), Some(active_host))
                        }
                        OpCode::RET => {
                            crate::jump_table::control::ret_with_host(self, Some(active_host))
                        }
                        OpCode::CALL => crate::jump_table::control::call_with_host(
                            self,
                            instruction,
                            Some(active_host),
                        ),
                        OpCode::CALL_L => crate::jump_table::control::call_l_with_host(
                            self,
                            instruction,
                            Some(active_host),
                        ),
                        OpCode::CALLA => {
                            let pre_huyao = std::ptr::fn_addr_eq(
                                h,
                                crate::jump_table::control::calla_before_huyao
                                    as crate::jump_table::InstructionHandler,
                            );
                            if pre_huyao {
                                crate::jump_table::control::calla_before_huyao_with_host(
                                    self,
                                    Some(active_host),
                                )
                            } else {
                                crate::jump_table::control::calla_with_host(self, Some(active_host))
                            }
                        }
                        OpCode::THROW => {
                            crate::jump_table::control::throw_with_host(self, Some(active_host))
                        }
                        OpCode::ENDFINALLY => self.execute_end_finally_with_host(Some(active_host)),
                        OpCode::PICKITEM => crate::jump_table::compound::pick_item_with_host(
                            self,
                            Some(active_host),
                        ),
                        OpCode::SETITEM => {
                            let before_606 = std::ptr::fn_addr_eq(
                                h,
                                crate::jump_table::compound::set_item_before_606
                                    as crate::jump_table::InstructionHandler,
                            );
                            if before_606 {
                                crate::jump_table::compound::set_item_before_606_with_host(
                                    self,
                                    instruction,
                                    Some(active_host),
                                )
                            } else {
                                crate::jump_table::compound::set_item_with_host(
                                    self,
                                    instruction,
                                    Some(active_host),
                                )
                            }
                        }
                        _ => h(self, instruction),
                    }
                } else {
                    h(self, instruction)
                }
            }
            None => Err(VmError::unsupported_operation(format!(
                "Unsupported opcode: {opcode:?}"
            ))),
        };

        // C# runs this in a `finally`, so it executes even when the handler
        // faulted; an error raised here replaces the handler's error, exactly
        // like an exception thrown from a `finally` block.
        let run_stats = self.run_stats;
        self.post_execute_instruction(current_instruction, &run_stats, host)?;

        // neo-vm v3.11.2 runs the post hook in a `finally` block and no longer
        // catches `CatchableException` in `ExecuteNext`: every handler error
        // faults the engine, and script-visible exceptions are only raised via
        // `ExecuteThrow` inside the handlers themselves (THROW, PICKITEM,
        // SETITEM, ENDFINALLY).
        result?;

        if !self.is_jumping
            && let Some(context_index) = context_index
            && let Some(context) = self.invocation_stack.get_mut(context_index)
        {
            context.advance_ip(instruction.size());
        }
        self.is_jumping = false;

        Ok(())
    }

    /// Called before executing an instruction.
    ///
    /// Note: C# Neo VM does NOT have a pre-execution stack check.
    /// Only the post-execution check exists. Keeping this minimal for
    /// protocol compatibility.
    #[inline(always)]
    fn pre_execute_instruction(&mut self, _instruction: &Instruction) -> VmResult<()> {
        Ok(())
    }

    /// Called after executing an instruction.
    ///
    /// Matches neo-vm v3.11.2 `ExecutionEngine.PostExecuteInstruction`: the
    /// first check is `ReferenceCounter.PostExecuteInstruction`, which faults
    /// when the reference count is above `MaxStackSize`; the host then gets a
    /// chance to charge the instruction price and notify its diagnostic.
    #[inline(always)]
    fn post_execute_instruction<'h>(
        &mut self,
        instruction: Option<&Instruction>,
        run_stats: &RunStats,
        host: Option<&mut (dyn InteropHost + 'h)>,
    ) -> VmResult<()> {
        self.reference_counter
            .post_execute_instruction(self.limits.max_stack_size)?;

        if self.host_needs_post_execute
            && let Some(h) = host
        {
            h.post_execute_instruction(self, instruction, run_stats)?;
        }

        Ok(())
    }
}
