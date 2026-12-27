//
// tests.rs - Unit tests for ExecutionEngine
//

use super::*;

#[allow(dead_code)]
mod execution_engine_tests {
    use super::*;
    use crate::OpCode;

    #[test]
    fn test_execution_engine_creation() {
        let engine = ExecutionEngine::new(None);
        assert_eq!(engine.state(), VMState::BREAK);
        assert!(engine.invocation_stack().is_empty());
        assert!(engine.result_stack().is_empty());
        assert!(engine.uncaught_exception().is_none());
    }

    #[test]
    fn execution_timeout_is_typed_and_resets_with_the_engine() {
        let mut engine = ExecutionEngine::new(None);
        let script = Script::new_relaxed(vec![OpCode::PUSH1.byte()]);
        engine.load_script(script.clone(), -1, 0).unwrap();
        engine.set_execution_deadline(Some(std::time::Instant::now()));
        assert_eq!(engine.execute(), VMState::FAULT);
        assert!(engine.execution_timed_out());
        assert!(!engine.has_unhandled_vm_exception());

        engine.reset_for_reuse();
        assert!(!engine.execution_timed_out());
        assert!(engine.execution_deadline().is_none());
        engine.load_script(script, -1, 0).unwrap();
        assert_eq!(engine.execute(), VMState::HALT);

        engine.reset_for_reuse();
        let message = VmError::ExecutionTimeout { timeout_ms: 0 }.to_string();
        engine.set_uncaught_exception(Some(StackItem::from_byte_string(message.into_bytes())));
        assert!(!engine.execution_timed_out());
    }

    #[test]
    fn test_load_script() {
        let mut engine = ExecutionEngine::new(None);

        let script_bytes = vec![
            OpCode::PUSH1.byte(),
            OpCode::PUSH2.byte(),
            OpCode::ADD.byte(),
            OpCode::RET.byte(),
        ];
        let script = Script::new_relaxed(script_bytes);

        {
            let context = engine
                .load_script(script, -1, 0)
                .expect("VM operation should succeed");

            assert_eq!(context.instruction_pointer(), 0);
            assert_eq!(context.rvcount(), -1);
        }

        assert_eq!(engine.invocation_stack().len(), 1);
    }

    #[test]
    fn test_set_state() {
        let mut engine = ExecutionEngine::new(None);
        assert_eq!(engine.state(), VMState::BREAK);

        engine.set_state(VMState::NONE);
        assert_eq!(engine.state(), VMState::NONE);

        engine.set_state(VMState::HALT);
        assert_eq!(engine.state(), VMState::HALT);

        engine.set_state(VMState::FAULT);
        assert_eq!(engine.state(), VMState::FAULT);
    }

    #[test]
    fn test_jump_table_methods() {
        let mut engine = ExecutionEngine::new(None);

        // Test jump_table getter
        let _jump_table = engine.jump_table();

        // Test jump_table_mut getter
        let _jump_table_mut = engine.jump_table_mut();

        // Test set_jump_table
        let new_jump_table = JumpTable::new();
        engine.set_jump_table(new_jump_table);
    }

    #[test]
    fn test_stack_operations() {
        let mut engine = ExecutionEngine::new(None);

        // Create a script with a few instructions
        let script_bytes = vec![
            OpCode::PUSH1.byte(),
            OpCode::PUSH2.byte(),
            OpCode::ADD.byte(),
            OpCode::RET.byte(),
        ];
        let script = Script::new_relaxed(script_bytes);

        // Load the script
        engine
            .load_script(script, -1, 0)
            .expect("VM operation should succeed");

        // Push some items onto the stack
        engine
            .push(StackItem::from_int(1))
            .expect("VM operation should succeed");
        engine
            .push(StackItem::from_int(2))
            .expect("VM operation should succeed");
        engine
            .push(StackItem::from_int(3))
            .expect("VM operation should succeed");

        // Peek at the items
        assert_eq!(
            engine
                .peek(0)
                .expect("intermediate value should exist")
                .as_int()
                .expect("VM operation should succeed"),
            num_bigint::BigInt::from(3)
        );
        assert_eq!(
            engine
                .peek(1)
                .expect("intermediate value should exist")
                .as_int()
                .expect("VM operation should succeed"),
            num_bigint::BigInt::from(2)
        );
        assert_eq!(
            engine
                .peek(2)
                .expect("intermediate value should exist")
                .as_int()
                .expect("VM operation should succeed"),
            num_bigint::BigInt::from(1)
        );

        // Pop an item
        let item = engine.pop().unwrap();
        assert_eq!(
            item.as_int().expect("Operation failed"),
            num_bigint::BigInt::from(3)
        );

        // Peek again
        assert_eq!(
            engine
                .peek(0)
                .expect("intermediate value should exist")
                .as_int()
                .expect("Operation failed"),
            num_bigint::BigInt::from(2)
        );
        assert_eq!(
            engine
                .peek(1)
                .expect("intermediate value should exist")
                .as_int()
                .expect("Operation failed"),
            num_bigint::BigInt::from(1)
        );
    }

    #[test]
    fn test_unload_context() {
        let mut engine = ExecutionEngine::new(None);

        // Create a script with a few instructions
        let script_bytes = vec![
            OpCode::PUSH1.byte(),
            OpCode::PUSH2.byte(),
            OpCode::ADD.byte(),
            OpCode::RET.byte(),
        ];
        let script = Script::new_relaxed(script_bytes);

        // Load the script
        let _context = engine
            .load_script(script, -1, 0)
            .expect("VM operation should succeed");

        // Push some items onto the stack
        engine
            .push(StackItem::from_int(1))
            .expect("VM operation should succeed");
        engine
            .push(StackItem::from_int(2))
            .expect("VM operation should succeed");

        // Remove the context
        let _context = engine
            .remove_context(0)
            .expect("VM operation should succeed");

        // Check that the invocation stack is empty
        assert!(engine.invocation_stack().is_empty());

        // Check that the VM state is HALT
        assert_eq!(engine.state(), VMState::HALT);
    }

    #[test]
    fn test_gas_tracking_basic() {
        let mut engine = ExecutionEngine::new(None);

        // Initial gas consumed should be 0
        assert_eq!(engine.gas_consumed(), 0);

        // Default gas limit should be 20 GAS
        assert_eq!(engine.gas_limit(), DEFAULT_GAS_LIMIT);
        assert_eq!(engine.gas_limit(), 20_0000_0000);

        // Add some gas
        engine.add_gas_consumed(100).expect("Should add gas");
        assert_eq!(engine.gas_consumed(), 100);

        // Add more gas
        engine.add_gas_consumed(200).expect("Should add gas");
        assert_eq!(engine.gas_consumed(), 300);

        // Check gas remaining
        assert_eq!(engine.gas_remaining(), DEFAULT_GAS_LIMIT - 300);

        // Check not exhausted
        assert!(!engine.is_gas_exhausted());
    }

    #[test]
    fn test_gas_tracking_limit_exceeded() {
        let mut engine = ExecutionEngine::new(None);

        // Set a low gas limit for testing
        engine.set_gas_limit(1000);
        assert_eq!(engine.gas_limit(), 1000);

        // Add gas within limit
        engine.add_gas_consumed(500).expect("Should add gas");
        assert_eq!(engine.gas_consumed(), 500);

        // Add more gas to reach limit
        engine.add_gas_consumed(500).expect("Should add gas");
        assert_eq!(engine.gas_consumed(), 1000);
        assert!(engine.is_gas_exhausted());

        // Adding more gas should fail
        let result = engine.add_gas_consumed(1);
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), VmError::GasExhausted { .. }));
    }

    #[test]
    fn test_gas_tracking_refund() {
        let mut engine = ExecutionEngine::new(None);

        // Add some gas
        engine.add_gas_consumed(500).expect("Should add gas");
        assert_eq!(engine.gas_consumed(), 500);

        // Refund (negative) gas
        engine.add_gas_consumed(-200).expect("Should refund gas");
        assert_eq!(engine.gas_consumed(), 300);

        // Refund more than consumed - should clamp to 0
        engine.add_gas_consumed(-1000).expect("Should clamp to 0");
        assert_eq!(engine.gas_consumed(), 0);
    }

    #[test]
    fn test_gas_tracking_reset() {
        let mut engine = ExecutionEngine::new(None);

        // Add some gas
        engine.add_gas_consumed(500).expect("Should add gas");
        assert_eq!(engine.gas_consumed(), 500);

        // Reset gas consumed
        engine.reset_gas_consumed();
        assert_eq!(engine.gas_consumed(), 0);
    }

    #[test]
    fn test_gas_tracking_edge_cases() {
        let mut engine = ExecutionEngine::new(None);

        // Test adding 0 gas
        engine.add_gas_consumed(0).expect("Should handle 0");
        assert_eq!(engine.gas_consumed(), 0);

        // Test gas remaining when no gas consumed
        assert_eq!(engine.gas_remaining(), engine.gas_limit());

        // Test with exactly at limit
        engine.set_gas_limit(100);
        let result = engine.add_gas_consumed(100);
        assert!(result.is_ok());
        assert_eq!(engine.gas_consumed(), 100);
        assert!(engine.is_gas_exhausted());

        // Test gas remaining at 0
        assert_eq!(engine.gas_remaining(), 0);
    }

    #[test]
    fn max_stack_size_is_enforced_after_execution() {
        let mut engine = ExecutionEngine::new(None);
        // 2049 pushes exceed the default MaxStackSize (2048). C# FAULTs after
        // the instruction that crosses the limit.
        let script_bytes = vec![OpCode::PUSH1.byte(); 2049];
        engine
            .load_script(Script::new_relaxed(script_bytes), -1, 0)
            .expect("load script");
        assert_eq!(engine.execute(), VMState::FAULT);
    }

    #[test]
    fn nested_syscall_reaches_the_inner_handler() {
        struct Host {
            outer: u32,
            inner: u32,
            inner_calls: u32,
        }
        impl InteropHost for Host {
            fn invoke_syscall(&mut self, engine: &mut ExecutionEngine, hash: u32) -> VmResult<()> {
                if hash == self.outer {
                    engine.on_syscall_with_host(self.inner, Some(self))
                } else if hash == self.inner {
                    self.inner_calls = self.inner_calls.saturating_add(1);
                    Ok(())
                } else {
                    Err(VmError::invalid_operation_msg(format!(
                        "unexpected syscall {hash}"
                    )))
                }
            }
        }

        let mut engine = ExecutionEngine::new(None);
        let outer = engine
            .interop_service_mut()
            .expect("interop service")
            .register_host_descriptor("Test.Outer", 0, CallFlags::NONE)
            .expect("register outer");
        let inner = engine
            .interop_service_mut()
            .expect("interop service")
            .register_host_descriptor("Test.Inner", 0, CallFlags::NONE)
            .expect("register inner");
        let mut host = Host {
            outer,
            inner,
            inner_calls: 0,
        };
        let mut script_bytes = vec![OpCode::SYSCALL.byte()];
        script_bytes.extend_from_slice(&outer.to_le_bytes());
        script_bytes.push(OpCode::RET.byte());
        engine
            .load_script(Script::new_relaxed(script_bytes), -1, 0)
            .expect("load script");
        assert_eq!(engine.execute_with_host(&mut host), VMState::HALT);
        assert_eq!(host.inner_calls, 1);
    }

    #[test]
    fn uncaught_throw_preserves_the_exception_object() {
        let mut engine = ExecutionEngine::new(None);
        let exception = StackItem::from_byte_string(b"BidToken NEP17 Transfer failed".to_vec());

        let result = engine.execute_throw(Some(exception.clone()));

        assert_eq!(result, Err(VmError::UnhandledException(exception.clone())));
        assert_eq!(engine.state(), VMState::FAULT);
        assert_eq!(engine.uncaught_exception(), Some(&exception));
    }

    #[test]
    fn eager_dispatch_loop_matches_lazy_and_step_execution_across_calls() {
        // Main script: PUSH2, CALL(+4 -> 6), ADD, (implicit RET at end)
        // Target offset 6: PUSH3, PUSH4, MUL, RET
        let script_bytes = vec![
            OpCode::PUSH2.byte(),
            OpCode::CALL.byte(),
            4,
            OpCode::ADD.byte(),
            OpCode::RET.byte(),
            OpCode::NOP.byte(),
            OpCode::PUSH3.byte(),
            OpCode::PUSH4.byte(),
            OpCode::MUL.byte(),
            // Deliberately omit explicit RET at end to also exercise implicit RET.
        ];

        let mut eager_engine = ExecutionEngine::new(None);
        eager_engine
            .load_script(Script::new(script_bytes.clone(), false).unwrap(), -1, 0)
            .unwrap();
        assert_eq!(eager_engine.execute(), VMState::HALT);

        let mut lazy_engine = ExecutionEngine::new(None);
        lazy_engine
            .load_script(Script::new_relaxed(script_bytes.clone()), -1, 0)
            .unwrap();
        assert_eq!(lazy_engine.execute(), VMState::HALT);

        let mut step_engine = ExecutionEngine::new(None);
        step_engine
            .load_script(Script::new(script_bytes, false).unwrap(), -1, 0)
            .unwrap();
        while step_engine.state() != VMState::HALT && step_engine.state() != VMState::FAULT {
            if let Err(err) = step_engine.execute_next() {
                step_engine.on_fault(err);
            }
        }

        let eager_top = eager_engine
            .result_stack()
            .peek(0)
            .unwrap()
            .as_integer()
            .unwrap();
        let lazy_top = lazy_engine
            .result_stack()
            .peek(0)
            .unwrap()
            .as_integer()
            .unwrap();
        let step_top = step_engine
            .result_stack()
            .peek(0)
            .unwrap()
            .as_integer()
            .unwrap();
        assert_eq!(eager_top, 14.into());
        assert_eq!(eager_top, lazy_top);
        assert_eq!(eager_top, step_top);
        assert_eq!(
            eager_engine.instructions_executed,
            step_engine.instructions_executed
        );

        // Also exercise implicit RET when control reaches the end of the script without RET.
        let implicit_script = vec![
            OpCode::PUSH2.byte(),
            OpCode::PUSH3.byte(),
            OpCode::ADD.byte(),
        ];
        let mut implicit_eager = ExecutionEngine::new(None);
        implicit_eager
            .load_script(Script::new(implicit_script.clone(), false).unwrap(), -1, 0)
            .unwrap();
        assert_eq!(implicit_eager.execute(), VMState::HALT);
        assert_eq!(
            implicit_eager
                .result_stack()
                .peek(0)
                .unwrap()
                .as_integer()
                .unwrap(),
            5.into()
        );
    }

    #[test]
    fn needs_post_execute_false_skips_host_hook_while_refresh_re_enables_it() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct CountingHost {
            needs_post: Arc<AtomicBool>,
            pre_calls: usize,
            post_calls: Arc<AtomicUsize>,
        }

        impl InteropHost for CountingHost {
            fn invoke_syscall(
                &mut self,
                _engine: &mut ExecutionEngine,
                _hash: u32,
            ) -> VmResult<()> {
                Ok(())
            }

            fn pre_execute_instruction(
                &mut self,
                _engine: &mut ExecutionEngine,
                _instruction: &crate::Instruction,
            ) -> VmResult<()> {
                self.pre_calls += 1;
                Ok(())
            }

            fn needs_post_execute(&self) -> bool {
                self.needs_post.load(Ordering::Relaxed)
            }

            fn post_execute_instruction(
                &mut self,
                _engine: &mut ExecutionEngine,
                _instruction: Option<&crate::Instruction>,
                _run_stats: &crate::run_stats::RunStats,
            ) -> VmResult<()> {
                self.post_calls.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
        }

        let needs_post = Arc::new(AtomicBool::new(false));
        let post_calls = Arc::new(AtomicUsize::new(0));
        let mut host = CountingHost {
            needs_post: Arc::clone(&needs_post),
            pre_calls: 0,
            post_calls: Arc::clone(&post_calls),
        };
        let script_bytes = vec![
            OpCode::PUSH1.byte(),
            OpCode::PUSH2.byte(),
            OpCode::ADD.byte(),
            OpCode::RET.byte(),
        ];
        let mut engine = ExecutionEngine::new(None);
        engine
            .load_script(Script::new(script_bytes, false).unwrap(), -1, 0)
            .unwrap();
        assert_eq!(engine.execute_with_host(&mut host), VMState::HALT);
        assert_eq!(host.pre_calls, 4);
        assert_eq!(post_calls.load(Ordering::Relaxed), 0);

        // Re-enabling dynamic post hook queries `needs_post_execute` at execution entry.
        needs_post.store(true, Ordering::Relaxed);
        let second_script = vec![OpCode::PUSH4.byte(), OpCode::RET.byte()];
        let mut engine2 = ExecutionEngine::new(None);
        engine2
            .load_script(Script::new(second_script, false).unwrap(), -1, 0)
            .unwrap();
        assert_eq!(engine2.execute_with_host(&mut host), VMState::HALT);
        assert_eq!(post_calls.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn execute_until_invocation_stack_depth_stops_at_caller_frame_and_records_faults() {
        let caller = Script::new(vec![OpCode::PUSH1.byte(), OpCode::RET.byte()], false).unwrap();
        let callee = Script::new(
            vec![
                OpCode::PUSH2.byte(),
                OpCode::PUSH3.byte(),
                OpCode::ADD.byte(),
                OpCode::RET.byte(),
            ],
            false,
        )
        .unwrap();

        let mut engine = ExecutionEngine::new(None);
        engine.load_script(caller, -1, 0).unwrap();
        engine.load_script(callee, 1, 0).unwrap();

        let state = engine.execute_until_invocation_stack_depth(1);
        assert_ne!(state, VMState::FAULT);
        assert_eq!(engine.invocation_stack().len(), 1);
        assert_eq!(
            engine
                .current_context()
                .unwrap()
                .evaluation_stack()
                .peek(0)
                .unwrap()
                .as_integer()
                .unwrap(),
            5.into()
        );

        let abort_callee = Script::new(vec![OpCode::ABORT.byte()], false).unwrap();
        engine.load_script(abort_callee, 0, 0).unwrap();
        assert_eq!(
            engine.execute_until_invocation_stack_depth(1),
            VMState::FAULT
        );
        assert!(engine.uncaught_exception().is_some());
    }

    #[test]
    fn struct_equality_handles_null_fields_and_exhausts_on_distinct_cycles() {
        let a = StackItem::from_struct(vec![StackItem::null(), StackItem::from_i64(7)]);
        let b = StackItem::from_struct(vec![StackItem::null(), StackItem::from_i64(7)]);
        let limits = ExecutionEngineLimits::default();
        assert_eq!(a.equals_with_limits(&b, &limits), Ok(true));

        let c1 = crate::stack_item::Struct::new(vec![StackItem::null()]);
        c1.set(0, StackItem::Struct(c1.clone())).expect("set self");
        let c2 = crate::stack_item::Struct::new(vec![StackItem::null()]);
        c2.set(0, StackItem::Struct(c2.clone())).expect("set self");
        assert!(
            StackItem::Struct(c1)
                .equals_with_limits(&StackItem::Struct(c2), &limits)
                .is_err()
        );
    }

    #[test]
    fn struct_equality_dfs_short_circuit_and_root_budget_match_csharp() {
        let limits = ExecutionEngineLimits::default();
        let big = StackItem::from_byte_string(vec![0xAA; limits.max_comparable_size as usize + 1]);

        // LIFO DFS compares the last element first, so trailing 1 != 2 short-circuits before big.
        let s1 = StackItem::from_struct(vec![big.clone(), StackItem::from_i64(1)]);
        let s2 = StackItem::from_struct(vec![big.clone(), StackItem::from_i64(2)]);
        assert_eq!(s1.equals_with_limits(&s2, &limits), Ok(false));

        // Reversed order compares big first and faults on MaxComparableSize.
        let r1 = StackItem::from_struct(vec![StackItem::from_i64(1), big.clone()]);
        let r2 = StackItem::from_struct(vec![StackItem::from_i64(2), big]);
        assert!(r1.equals_with_limits(&r2, &limits).is_err());

        // Root Struct consumes 1 unit of MaxStackSize.
        let tight = ExecutionEngineLimits {
            max_stack_size: 2,
            ..ExecutionEngineLimits::default()
        };
        let one_a = StackItem::from_struct(vec![StackItem::from_i64(1)]);
        let one_b = StackItem::from_struct(vec![StackItem::from_i64(1)]);
        assert_eq!(one_a.equals_with_limits(&one_b, &tight), Ok(true));

        let two_a = StackItem::from_struct(vec![StackItem::from_i64(1), StackItem::from_i64(2)]);
        let two_b = StackItem::from_struct(vec![StackItem::from_i64(1), StackItem::from_i64(2)]);
        assert!(two_a.equals_with_limits(&two_b, &tight).is_err());

        // Top-level ByteString vs non-ByteString: left ByteString enforces MaxComparableSize,
        // right ByteString does not because C# calls x1.Equals(x2) (ByteString.Equals vs StackItem.Equals).
        let big_top = StackItem::from_byte_string(vec![1u8; 32]);
        let tight_cmp = ExecutionEngineLimits {
            max_comparable_size: 16,
            ..ExecutionEngineLimits::default()
        };
        assert!(
            big_top
                .equals_with_limits(&StackItem::from_i64(0), &tight_cmp)
                .is_err()
        );
        assert_eq!(
            StackItem::from_i64(0).equals_with_limits(&big_top, &tight_cmp),
            Ok(false)
        );
    }

    #[test]
    fn pickitem_missing_key_formats_bytestring_and_boolean_like_csharp() {
        let run_pick = |push_key: &[u8], format: crate::ExceptionMessageFormat| -> Vec<u8> {
            let mut bytes = vec![OpCode::TRY.byte(), 0, 0];
            let try_pos = 0usize;
            let body_start = bytes.len();
            bytes.push(OpCode::NEWMAP.byte());
            bytes.extend_from_slice(push_key);
            bytes.push(OpCode::PICKITEM.byte());
            let endtry_pos = bytes.len();
            bytes.extend_from_slice(&[OpCode::ENDTRY.byte(), 0]);
            let catch_pos = bytes.len();
            bytes.extend_from_slice(&[OpCode::ENDTRY.byte(), 2]);
            let ret_pos = bytes.len();
            bytes.push(OpCode::RET.byte());

            bytes[try_pos + 1] = (catch_pos - try_pos) as u8;
            bytes[endtry_pos + 1] = (ret_pos - endtry_pos) as u8;
            let _ = body_start;

            let mut limits = crate::ExecutionEngineLimits::DEFAULT;
            limits.exception_message_format = format;
            let mut engine =
                ExecutionEngine::new_with_limits(None, crate::ReferenceCounter::new(), limits);
            engine
                .load_script(Script::new_relaxed(bytes), -1, 0)
                .unwrap();
            assert_eq!(engine.execute(), VMState::HALT);
            engine.result_stack().peek(0).unwrap().as_bytes().unwrap()
        };

        // Pre-Iara (Debug) includes the formatted key value.
        assert_eq!(
            run_pick(
                &[OpCode::PUSHDATA1.byte(), 3, b'f', b'o', b'o'],
                crate::ExceptionMessageFormat::Debug
            ),
            br#"Key "foo" not found in Map."#
        );
        assert_eq!(
            run_pick(
                &[OpCode::PUSHDATA1.byte(), 2, 0xff, 0xfe],
                crate::ExceptionMessageFormat::Debug
            ),
            br#"Key "Base64: //4=" not found in Map."#
        );
        assert_eq!(
            run_pick(
                &[OpCode::PUSHT.byte()],
                crate::ExceptionMessageFormat::Debug
            ),
            b"Key True not found in Map."
        );
        // HF_Iara+ (Release, default) emits fixed message without stack item values.
        assert_eq!(
            run_pick(
                &[OpCode::PUSHDATA1.byte(), 3, b'f', b'o', b'o'],
                crate::ExceptionMessageFormat::Release
            ),
            b"Key not found in map."
        );
    }

    #[test]
    fn throw_and_endfinally_collect_positive_push_ref_delta_on_catch() {
        // Outer TRY (catch -> ip 10) wraps an inner TRY (finally -> ip 9)
        // throwing a 3-element compound array. Pushing the caught array onto
        // the catch stack produces a positive push_delta (+1) in both THROW
        // (if directly catching) and ENDFINALLY (re-throwing into outer catch).
        let mut engine = ExecutionEngine::new(None);
        let script = Script::new_relaxed(vec![
            OpCode::TRY.byte(),
            10, // outer catch -> ip 10
            0,
            OpCode::TRY.byte(),
            0,
            6, // inner finally -> ip 3 + 6 = 9
            OpCode::PUSH3.byte(),
            OpCode::NEWARRAY.byte(),
            OpCode::THROW.byte(),
            OpCode::ENDFINALLY.byte(),
            OpCode::DROP.byte(),
            OpCode::PUSH1.byte(),
            OpCode::RET.byte(),
        ]);
        engine.load_script(script, -1, 0).expect("load script");

        // Step to THROW (ip 8): enters inner finally, holding the array's 4 stack refs.
        while engine
            .current_context()
            .and_then(|ctx| ctx.current_instruction().ok().map(|i| i.opcode()))
            != Some(OpCode::THROW)
        {
            assert_ne!(engine.step_next(), VMState::FAULT);
        }
        let r1 = engine.reference_count();
        assert_eq!(
            r1, 4,
            "3-element array should hold 4 stack refs before THROW"
        );
        assert_ne!(engine.step_next(), VMState::FAULT); // execute THROW
        assert_eq!(
            engine.reference_count(),
            4,
            "v3.11.5 #607: finally handler keeps pending exception's 4 stack refs"
        );
        assert_eq!(engine.run_stats().refs_delta(), 0);

        // Next instruction is ENDFINALLY -> transfers pending exception's refs into outer catch
        // without removing/re-adding (refs_delta == 0 in neo-vm v3.11.5 PR #607).
        assert_ne!(engine.step_next(), VMState::FAULT); // execute ENDFINALLY
        assert_eq!(engine.reference_count(), 4);
        assert_eq!(engine.run_stats().refs_delta(), 0);

        // Direct THROW into CATCH in a fresh engine also transfers refs cleanly (refs_delta == 0).
        let mut direct = ExecutionEngine::new(None);
        let direct_script = Script::new_relaxed(vec![
            OpCode::TRY.byte(),
            6, // catch -> ip 6
            0,
            OpCode::PUSH3.byte(),
            OpCode::NEWARRAY.byte(),
            OpCode::THROW.byte(),
            OpCode::DROP.byte(),
            OpCode::PUSH1.byte(),
            OpCode::RET.byte(),
        ]);
        direct
            .load_script(direct_script, -1, 0)
            .expect("load script");
        while direct
            .current_context()
            .and_then(|ctx| ctx.current_instruction().ok().map(|i| i.opcode()))
            != Some(OpCode::THROW)
        {
            assert_ne!(direct.step_next(), VMState::FAULT);
        }
        assert_ne!(direct.step_next(), VMState::FAULT); // execute THROW
        assert_eq!(direct.reference_count(), 4);
        assert_eq!(direct.run_stats().refs_delta(), 0);
    }

    #[test]
    fn endfinally_rethrow_completes_catch_and_halts() {
        // Inner TRY pushes a 14-element array and THROWs it while unwinding
        // through an empty FINALLY block (`ENDFINALLY`) into an outer CATCH.
        let mut engine = ExecutionEngine::new(None);
        let script = Script::new_relaxed(vec![
            OpCode::TRY.byte(),
            10, // outer catch -> ip 10
            0,
            OpCode::TRY.byte(),
            0,
            6, // inner finally -> ip 3 + 6 = 9
            OpCode::PUSH14.byte(),
            OpCode::NEWARRAY.byte(),
            OpCode::THROW.byte(),
            OpCode::ENDFINALLY.byte(),
            OpCode::DROP.byte(),
            OpCode::PUSH1.byte(),
            OpCode::RET.byte(),
        ]);
        engine.load_script(script, -1, 0).expect("load script");
        assert_eq!(engine.execute(), VMState::HALT);
        assert_eq!(
            engine.result_stack().peek(0).unwrap().as_integer().unwrap(),
            1.into()
        );
    }

    #[test]
    fn execute_until_invocation_stack_depth_preserves_unhandled_vm_exception() {
        let caller = Script::new(vec![OpCode::PUSH1.byte(), OpCode::RET.byte()], false).unwrap();
        let callee = Script::new(vec![OpCode::PUSH7.byte(), OpCode::THROW.byte()], false).unwrap();
        let mut engine = ExecutionEngine::new(None);
        engine.load_script(caller, -1, 0).unwrap();
        engine.load_script(callee, 0, 0).unwrap();

        assert_eq!(
            engine.execute_until_invocation_stack_depth(1),
            VMState::FAULT
        );
        assert!(engine.has_unhandled_vm_exception());
        assert_eq!(
            engine.uncaught_exception().unwrap().as_integer().unwrap(),
            7.into()
        );
    }

    #[test]
    fn uncaught_throw_preserves_invocation_stack_frames() {
        let caller = Script::new(vec![OpCode::RET.byte()], false).unwrap();
        let callee = Script::new(vec![OpCode::PUSH7.byte(), OpCode::THROW.byte()], false).unwrap();
        let mut engine = ExecutionEngine::new(None);
        engine.load_script(caller, -1, 0).unwrap();
        engine.load_script(callee, 0, 0).unwrap();

        assert_eq!(engine.execute(), VMState::FAULT);
        // C# JumpTable.ExecuteThrow throws VMUnhandledException without unloading frames.
        assert_eq!(engine.invocation_stack().len(), 2);
        assert_eq!(
            engine.uncaught_exception().unwrap().as_integer().unwrap(),
            7.into()
        );
    }

    #[test]
    fn cyclic_compound_operands_fault_without_hanging_on_numeric_or_splice_ops() {
        for trailing in [
            vec![OpCode::INC.byte()],
            vec![
                OpCode::PUSH0.byte(),
                OpCode::PUSH0.byte(),
                OpCode::SUBSTR.byte(),
            ],
            vec![OpCode::DUP.byte(), OpCode::CAT.byte()],
        ] {
            let mut bytecode = vec![
                OpCode::NEWARRAY0.byte(),
                OpCode::DUP.byte(),
                OpCode::DUP.byte(),
                OpCode::APPEND.byte(),
            ];
            bytecode.extend(trailing);
            let script = Script::new(bytecode, false).unwrap();
            let mut engine = ExecutionEngine::new(None);
            engine.load_script(script, -1, 0).unwrap();
            assert_eq!(engine.execute(), VMState::FAULT);
        }

        let arr = crate::stack_item::Array::new(Vec::new());
        arr.push(StackItem::Array(arr.clone())).unwrap();
        assert!(crate::StackValue::try_from(StackItem::Array(arr)).is_err());
    }

    #[test]
    fn set_item_buffer_negative_byte_honors_pre_gorgon_vs_gorgon_before_huyao() {
        // NEWBUFFER(1), DUP, PUSH0, PUSHM1, SETITEM, RET
        let bytecode = vec![
            OpCode::PUSH1.byte(),
            OpCode::NEWBUFFER.byte(),
            OpCode::DUP.byte(),
            OpCode::PUSH0.byte(),
            OpCode::PUSHM1.byte(),
            OpCode::SETITEM.byte(),
            OpCode::RET.byte(),
        ];

        // < HF_Gorgon: signed bytes (-128..=-1) are accepted via unchecked (byte)(int)b.
        let mut pre_gorgon_limits = ExecutionEngineLimits::DEFAULT;
        pre_gorgon_limits.pre_gorgon_collection_semantics = true;
        let mut pre_gorgon = ExecutionEngine::new_with_limits(
            Some(crate::JumpTable::not_huyao()),
            ReferenceCounter::new(),
            pre_gorgon_limits,
        );
        pre_gorgon
            .load_script(Script::new(bytecode.clone(), false).unwrap(), -1, 0)
            .unwrap();
        assert_eq!(pre_gorgon.execute(), VMState::HALT);
        assert_eq!(
            pre_gorgon
                .result_stack()
                .peek(0)
                .unwrap()
                .as_bytes()
                .unwrap(),
            vec![0xFF]
        );

        // [HF_Gorgon, HF_Huyao): unsigned byte conversion rejects negative values.
        let mut gorgon_limits = ExecutionEngineLimits::DEFAULT;
        gorgon_limits.pre_gorgon_collection_semantics = false;
        let mut gorgon = ExecutionEngine::new_with_limits(
            Some(crate::JumpTable::not_huyao()),
            ReferenceCounter::new(),
            gorgon_limits,
        );
        gorgon
            .load_script(Script::new(bytecode, false).unwrap(), -1, 0)
            .unwrap();
        assert_eq!(gorgon.execute(), VMState::FAULT);
    }

    #[test]
    fn fast_loop_enforces_entry_max_stack_and_max_shift_and_step_next_implicit_ret() {
        // 1. Entry ref_count > max_stack_size must fault immediately even on DROP + RET.
        let mut limits = ExecutionEngineLimits::DEFAULT;
        limits.max_stack_size = 2;
        let mut engine = ExecutionEngine::new_with_limits(
            Some(crate::JumpTable::default()),
            ReferenceCounter::new(),
            limits,
        );
        engine
            .load_script(
                Script::new(
                    vec![
                        OpCode::PUSH1.byte(),
                        OpCode::PUSH2.byte(),
                        OpCode::PUSH3.byte(),
                        OpCode::DROP.byte(),
                        OpCode::RET.byte(),
                    ],
                    false,
                )
                .unwrap(),
                -1,
                0,
            )
            .unwrap();
        // Push 3 items onto the stack directly before executing so entry ref_count (3) > 2.
        let _ = engine.push(StackItem::from_int(1));
        let _ = engine.push(StackItem::from_int(2));
        let _ = engine.push(StackItem::from_int(3));
        assert_eq!(engine.execute(), VMState::FAULT);

        // 2. Custom max_shift < 63 must be enforced by fast-loop SHL/SHR.
        let mut shift_limits = ExecutionEngineLimits::DEFAULT;
        shift_limits.max_shift = 4;
        for op in [OpCode::SHL, OpCode::SHR] {
            let mut shift_engine = ExecutionEngine::new_with_limits(
                Some(crate::JumpTable::default()),
                ReferenceCounter::new(),
                shift_limits,
            );
            shift_engine
                .load_script(
                    Script::new(
                        vec![
                            OpCode::PUSH8.byte(),
                            OpCode::PUSH5.byte(),
                            op.byte(),
                            OpCode::RET.byte(),
                        ],
                        false,
                    )
                    .unwrap(),
                    -1,
                    0,
                )
                .unwrap();
            assert_eq!(shift_engine.execute(), VMState::FAULT);
        }

        // 3. step_next past script end triggers implicit RET cleanly and halts.
        let mut step_engine = ExecutionEngine::new(None);
        step_engine
            .load_script(
                Script::new(vec![OpCode::PUSH1.byte()], false).unwrap(),
                -1,
                0,
            )
            .unwrap();
        assert_eq!(step_engine.step_next(), VMState::BREAK);
        assert_eq!(step_engine.step_next(), VMState::HALT);
        assert_eq!(
            step_engine
                .result_stack()
                .peek(0)
                .unwrap()
                .as_int()
                .unwrap(),
            num_bigint::BigInt::from(1)
        );
    }

    #[test]
    fn execution_deadline_aborts_tight_loop_and_none_remains_unbounded() {
        // Infinite self-jump: `JMP 0` (opcode 0x22, offset 0x00).
        let infinite_loop = vec![OpCode::JMP.byte(), 0x00];
        let mut engine = ExecutionEngine::new(None);
        engine.set_execution_deadline(Some(
            std::time::Instant::now() + std::time::Duration::from_millis(5),
        ));
        engine
            .load_script(Script::new(infinite_loop, false).unwrap(), -1, 0)
            .unwrap();
        assert_eq!(engine.execute(), VMState::FAULT);
        assert!(engine.instructions_executed >= 1);

        // Pooling reset must clear `execution_deadline` and arena so subsequent
        // deterministic runs never inherit a stale timeout fault.
        engine.reset_for_reuse();
        assert!(engine.execution_deadline().is_none());
        engine
            .load_script(
                Script::new(vec![OpCode::PUSH1.byte(), OpCode::RET.byte()], false).unwrap(),
                -1,
                0,
            )
            .unwrap();
        assert_eq!(engine.execute(), VMState::HALT);
    }
}
