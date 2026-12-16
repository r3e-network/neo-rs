use super::*;
use crate::application_engine::{
    EngineNativeServices, NativeRegistry, NativeStateReader, TEST_MODE_GAS, WitnessHashResolver,
};
use neo_primitives::{TriggerType, UInt160};
use neo_protocol::ProtocolSettings;
use neo_vm::{MAX_COMPOUND_NESTING_DEPTH, OpCode, StackItem, SyscallProvider};

struct NoHost;
impl SyscallProvider for NoHost {
    fn syscall(
        &mut self,
        api: u32,
        _ip: usize,
        _stack: &mut Vec<neo_vm::StackValue>,
    ) -> Result<(), String> {
        Err(format!("unsupported syscall 0x{api:08x}"))
    }
}

/// `levels` compounds one inside another, cycling through the three kinds.
fn nested(levels: usize) -> StackItem {
    let mut item = StackItem::from_array(Vec::<StackItem>::new());
    for level in 1..levels {
        item = match level % 3 {
            0 => StackItem::from_array(vec![item]),
            1 => StackItem::from_struct(vec![item]),
            _ => {
                let mut map = neo_vm::VmOrderedDictionary::with_capacity(1);
                map.insert(StackItem::from_i64(0), item);
                StackItem::from_map(map)
            }
        };
    }
    item
}

fn interpreter_refuses(item: StackItem) -> bool {
    let value = neo_vm::StackValue::try_from(item).expect("convertible value");
    match neo_vm::interpret_with_stack_and_syscalls(&[OpCode::RET as u8], vec![value], &mut NoHost)
    {
        Ok(_) => false,
        Err(message) => {
            assert_eq!(message, neo_vm::NESTING_DEPTH_ERROR);
            true
        }
    }
}

#[test]
fn nesting_check_counts_compound_levels() {
    assert!(!canonical_nesting_exceeds(&StackItem::from_i64(1), 0));
    assert!(!canonical_nesting_exceeds(&StackItem::Null, 0));
    assert!(canonical_nesting_exceeds(&nested(1), 0));
    assert!(!canonical_nesting_exceeds(&nested(1), 1));
    assert!(canonical_nesting_exceeds(&nested(4), 3));
    assert!(!canonical_nesting_exceeds(&nested(4), 4));
    // The deepest child decides, wherever it sits.
    let wide = StackItem::from_array(vec![nested(1), nested(3), StackItem::from_i64(1)]);
    assert!(canonical_nesting_exceeds(&wide, 3));
    assert!(!canonical_nesting_exceeds(&wide, 4));
}

#[test]
fn nesting_check_refuses_exactly_what_the_interpreter_refuses() {
    for levels in [1, 2, 63, 64, 65, 66, 100] {
        let exceeds = canonical_nesting_exceeds(&nested(levels), MAX_COMPOUND_NESTING_DEPTH);
        assert_eq!(
            exceeds,
            levels > MAX_COMPOUND_NESTING_DEPTH,
            "{levels} levels"
        );
        assert_eq!(
            exceeds,
            interpreter_refuses(nested(levels)),
            "{levels} levels"
        );
    }
}

#[test]
fn nesting_check_ends_on_a_value_that_contains_itself() {
    let outer = StackItem::from_array(Vec::<StackItem>::new());
    let inner = StackItem::from_array(vec![outer.clone()]);
    let StackItem::Array(array) = &outer else {
        unreachable!()
    };
    array.push(inner.clone()).expect("push");
    assert!(canonical_nesting_exceeds(
        &outer,
        MAX_COMPOUND_NESTING_DEPTH
    ));
    assert!(canonical_nesting_exceeds(
        &inner,
        MAX_COMPOUND_NESTING_DEPTH
    ));
    let holder = StackItem::from_struct(vec![StackItem::from_i64(1), inner]);
    assert!(canonical_nesting_exceeds(
        &holder,
        MAX_COMPOUND_NESTING_DEPTH
    ));
    // Break the cycle so the two arrays are freed.
    array.clear().expect("clear");
}

#[test]
fn nesting_check_stays_shallow_on_a_very_deep_value() {
    std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(|| {
            let mut item = StackItem::from_array(Vec::<StackItem>::new());
            for _ in 1..100_000 {
                item = StackItem::from_array(vec![item]);
            }
            assert!(canonical_nesting_exceeds(&item, MAX_COMPOUND_NESTING_DEPTH));
            // Dropping the chain would recurse once per level; take it
            // apart from the outside in instead.
            while let StackItem::Array(array) = &item {
                let Ok(child) = array.pop() else {
                    break;
                };
                item = child;
            }
        })
        .expect("spawn")
        .join()
        .expect("deep value must not overflow the native stack");
}

#[test]
fn interpreter_depth_guard_counts_executions_in_progress() {
    assert!(!external_vm_depth_exhausted());
    let mut guards: Vec<_> = (0..MAX_EXTERNAL_VM_DEPTH - 1)
        .map(|_| ExternalVmDepthGuard::enter())
        .collect();
    assert!(!external_vm_depth_exhausted());
    guards.push(ExternalVmDepthGuard::enter());
    assert!(external_vm_depth_exhausted());
    guards.pop();
    assert!(!external_vm_depth_exhausted());
    drop(guards);
    assert_eq!(EXTERNAL_VM_DEPTH.with(|depth| depth.get()), 0);
}

#[test]
fn static_slot_initialization_stays_on_canonical_engine() {
    assert!(script_uses_application_engine_host(&[
        OpCode::INITSSLOT as u8,
        1,
        OpCode::RET as u8,
    ]));
    assert!(!script_uses_application_engine_host(&[OpCode::RET as u8]));
}

#[test]
fn external_vm_rvcount_mismatch_faults_instead_of_truncating() {
    let script = vec![OpCode::PUSH1 as u8, OpCode::PUSH2 as u8, OpCode::RET as u8];
    let mut engine = contract_engine(script.clone());
    // Push a child context with rvcount = 1 while the script produces 2 stack items.
    let rvcount_one_script = neo_vm::Script::new(script.clone(), false).expect("script");
    engine
        .vm_engine
        .engine_mut()
        .load_script(rvcount_one_script, 1, 0)
        .expect("load rvcount 1");

    let execution = ExternalVmExecution {
        script,
        initial_stack: Vec::new(),
        initial_ip: 0,
        result_stack_limit: None,
        max_instructions: 1000,
        instructions_executed: 0,
    };

    let mut host = ExternalVmHost::new(&mut engine, &execution);
    let result = neo_vm::interpret_with_stack_and_syscalls(
        &execution.script,
        execution.initial_stack.clone(),
        &mut host,
    )
    .expect("interpret");
    assert_eq!(result.stack.len(), 2);
    host.replace_canonical_stack(&result.stack)
        .expect("replace canonical stack");
    let vm_state = engine.apply_external_vm_result(result, 3);
    assert_eq!(vm_state, VMState::FAULT);
}

#[test]
fn external_vm_host_interop_equals_uses_value_equals() {
    #[derive(Debug, PartialEq, Eq)]
    struct ValuePoint(u64);
    impl neo_vm::stack_item::InteropInterface for ValuePoint {
        fn interface_type(&self) -> &'static str {
            "ValuePoint"
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn value_equals(&self, other: &dyn neo_vm::stack_item::InteropInterface) -> Option<bool> {
            other.as_any().downcast_ref::<Self>().map(|rhs| self == rhs)
        }
    }

    let script = vec![OpCode::EQUAL as u8, OpCode::RET as u8];
    let mut engine = contract_engine(script.clone());
    let execution = ExternalVmExecution {
        script: script.clone(),
        initial_stack: Vec::new(),
        initial_ip: 0,
        result_stack_limit: None,
        max_instructions: 1000,
        instructions_executed: 0,
    };
    let mut host = ExternalVmHost::new(&mut engine, &execution);

    let a = Arc::new(ValuePoint(42)) as Arc<dyn neo_vm::stack_item::InteropInterface>;
    let b = Arc::new(ValuePoint(42)) as Arc<dyn neo_vm::stack_item::InteropInterface>;
    let c = Arc::new(ValuePoint(99)) as Arc<dyn neo_vm::stack_item::InteropInterface>;
    let h_a = Arc::as_ptr(&a).cast::<()>() as usize as u64;
    let h_b = Arc::as_ptr(&b).cast::<()>() as usize as u64;
    let h_c = Arc::as_ptr(&c).cast::<()>() as usize as u64;
    assert_ne!(h_a, h_b);
    host.runtime_items
        .insert(h_a, StackItem::InteropInterface(a));
    host.runtime_items
        .insert(h_b, StackItem::InteropInterface(b));
    host.runtime_items
        .insert(h_c, StackItem::InteropInterface(c));

    let res = neo_vm::interpret_with_stack_and_syscalls(
        &script,
        vec![VmStackValue::Interop(h_a), VmStackValue::Interop(h_b)],
        &mut host,
    )
    .unwrap();
    assert_eq!(res.stack, vec![VmStackValue::Boolean(true)]);

    let res_diff = neo_vm::interpret_with_stack_and_syscalls(
        &script,
        vec![VmStackValue::Interop(h_a), VmStackValue::Interop(h_c)],
        &mut host,
    )
    .unwrap();
    assert_eq!(res_diff.stack, vec![VmStackValue::Boolean(false)]);
}

/// The nesting bound the interpreter and the canonical engine share.
const BOUND: usize = MAX_COMPOUND_NESTING_DEPTH;
/// The deepest mixed value whose item count still fits the bound.
const BOUND_MIXED: usize = BOUND / 4 * 3;

struct NoopStateReader;
impl NativeStateReader for NoopStateReader {
    fn contract(
        &self,
        _snapshot: &PersistenceDataCache,
        _hash: &UInt160,
    ) -> crate::error::CoreResult<Option<ContractState>> {
        Ok(None)
    }
    fn current_index(&self, _snapshot: &PersistenceDataCache) -> crate::error::CoreResult<u32> {
        Ok(0)
    }
    fn is_blocked(
        &self,
        _snapshot: &PersistenceDataCache,
        _hash: &UInt160,
    ) -> crate::error::CoreResult<bool> {
        Ok(false)
    }
    fn whitelisted_fee(
        &self,
        _snapshot: &PersistenceDataCache,
        _hash: &UInt160,
        _method: &str,
        _param_count: u32,
    ) -> crate::error::CoreResult<Option<i64>> {
        Ok(None)
    }
    fn oracle_original_signers(
        &self,
        _snapshot: &PersistenceDataCache,
        _id: u64,
    ) -> crate::error::CoreResult<Option<Vec<neo_protocol::signer::Signer>>> {
        Ok(None)
    }
}

struct NoopResolver;
impl WitnessHashResolver for NoopResolver {
    fn resolve(
        &self,
        _verifiable: &dyn neo_primitives::Verifiable,
        _snapshot: &PersistenceDataCache,
    ) -> Vec<UInt160> {
        Vec::new()
    }
}

/// An engine running `script`, built the way the node builds one.
fn contract_engine(script: Vec<u8>) -> ApplicationEngine {
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        Arc::new(PersistenceDataCache::new(false)),
        None,
        ProtocolSettings::default(),
        TEST_MODE_GAS,
        None,
        EngineNativeServices {
            registry: NativeRegistry::empty(),
            state_reader: Arc::new(NoopStateReader),
            witness_hash_resolver: Arc::new(NoopResolver),
            policy_hash: UInt160::zero(),
            default_exec_fee_factor: 30,
            default_storage_price: 100_000,
        },
    )
    .expect("application engine");
    engine
        .load_script(script, CallFlags::ALL, None)
        .expect("load script");
    engine
}

/// Runs `body` on a thread the size of the node's main thread. The ABI value
/// the bridge hands back derives one native frame set per nesting level, so
/// a value at the bound needs the room the node really gives it.
fn on_a_node_sized_thread(body: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(1024 * 1024)
        .spawn(body)
        .expect("spawn node-sized thread")
        .join()
        .expect("the bridge fits the node's main thread stack");
}

/// One ABI value around both bridge conversions: in through
/// `replace_canonical_stack`, out through `export_canonical_stack`.
fn round_trip(value: VmStackValue) -> (Vec<StackItem>, Vec<VmStackValue>) {
    let script = vec![OpCode::RET as u8];
    let mut engine = contract_engine(script.clone());
    let execution = ExternalVmExecution {
        script,
        initial_stack: Vec::new(),
        initial_ip: 0,
        result_stack_limit: None,
        max_instructions: u64::MAX,
        instructions_executed: 0,
    };
    let mut host = ExternalVmHost::new(&mut engine, &execution);
    host.replace_canonical_stack(std::slice::from_ref(&value))
        .expect("the bridge takes the value in");
    let canonical = host
        .engine
        .vm_engine
        .engine()
        .current_context()
        .expect("context")
        .evaluation_stack()
        .to_vec();
    assert_eq!(canonical.len(), 1, "the bridge keeps one entry");
    let mut exported = Vec::new();
    host.export_canonical_stack(&mut exported)
        .expect("the bridge hands the value back");
    (canonical, exported)
}

/// An array nested `levels` levels around an empty array: one item a level,
/// which is the shape that reaches the bound itself.
fn nested_arrays(levels: usize) -> StackItem {
    let mut item = StackItem::from_array(Vec::<StackItem>::new());
    for _ in 1..levels {
        item = StackItem::from_array(vec![item]);
    }
    item
}

#[test]
fn bridge_round_trips_values_up_to_the_nesting_bound() {
    on_a_node_sized_thread(|| {
        for levels in [1, 2, 3, 64, 512, BOUND_MIXED] {
            let canonical = nested(levels);
            let external = VmStackValue::try_from(canonical.clone()).expect("initial stack value");
            let (replaced, exported) = round_trip(external.clone());
            assert_eq!(replaced, vec![canonical], "{levels} levels");
            assert_eq!(exported, vec![external], "{levels} levels");
        }
        // The bound itself, in the shape that costs one item a level.
        let canonical = nested_arrays(BOUND);
        let external = VmStackValue::try_from(canonical.clone()).expect("initial stack value");
        let (replaced, exported) = round_trip(external.clone());
        assert_eq!(replaced, vec![canonical]);
        assert_eq!(exported, vec![external]);
    });
}

/// The nesting depth of an ABI value, walked on an explicit stack.
fn external_depth(value: &VmStackValue) -> usize {
    let mut deepest = 0;
    let mut pending = vec![(value, 1)];
    while let Some((value, depth)) = pending.pop() {
        deepest = deepest.max(depth);
        match value {
            VmStackValue::Array(items) | VmStackValue::Struct(items) => {
                pending.extend(items.iter().map(|child| (child, depth + 1)));
            }
            VmStackValue::Map(entries) => {
                pending.extend(entries.iter().map(|(_, child)| (child, depth + 1)));
            }
            _ => {}
        }
    }
    deepest
}

/// Four executions are the most the depth guard allows in one call chain,
/// so four interpreter runs share this native stack; the innermost one
/// carries a value at the nesting bound through both conversions.
#[test]
fn four_bridge_layers_carry_a_value_at_the_bound() {
    on_a_node_sized_thread(|| {
        fn descend(remaining: usize) {
            if remaining == 0 {
                let value =
                    VmStackValue::try_from(nested_arrays(BOUND)).expect("initial stack value");
                let (replaced, exported) = round_trip(value.clone());
                assert_eq!(replaced.len(), 1);
                assert_eq!(external_depth(&exported[0]), BOUND);
                assert_eq!(exported, vec![value]);
                return;
            }
            let _layer = ExternalVmDepthGuard::enter();
            assert_eq!(
                external_vm_depth_exhausted(),
                remaining == 1,
                "{remaining} layers left"
            );
            descend(remaining - 1);
        }
        descend(MAX_EXTERNAL_VM_DEPTH);
        assert!(!external_vm_depth_exhausted());
    });
}

#[test]
fn external_vm_treats_host_errors_as_fatal_and_skips_dynamic_pricing() {
    let mut engine = contract_engine(vec![OpCode::RET as u8]);
    engine.use_dynamic_pricing = true;
    assert!(
        engine.prepare_external_vm_execution().is_none(),
        "HF_Huyao dynamic pricing must stay on canonical engine"
    );

    let mut burn_script = vec![
        OpCode::TRY as u8,
        9,
        0,
        OpCode::PUSHM1 as u8,
        OpCode::SYSCALL as u8,
    ];
    burn_script.extend(neo_vm::interop_hash("System.Runtime.BurnGas").to_le_bytes());
    burn_script.extend([
        OpCode::ENDTRY as u8,
        4,
        OpCode::DROP as u8,
        OpCode::PUSH1 as u8,
        OpCode::ENDTRY as u8,
        2,
        OpCode::RET as u8,
    ]);

    let mut host_app = contract_engine(burn_script.clone());
    let mut host = ExternalVmHost::new(
        &mut host_app,
        &ExternalVmExecution {
            script: burn_script.clone(),
            initial_stack: Vec::new(),
            initial_ip: 0,
            result_stack_limit: None,
            max_instructions: 1000,
            instructions_executed: 0,
        },
    );
    assert!(host.host_errors_are_fatal());
    assert!(
        neo_vm::interpret_with_stack_and_syscalls(&burn_script, Vec::new(), &mut host).is_err(),
        "BurnGas(-1) inside TRY must remain fatal under ExternalVmHost"
    );
}

#[test]
fn external_vm_stays_canonical_when_try_wraps_host_call_or_caller_try_stack() {
    let mut try_syscall_script = vec![
        OpCode::TRY as u8,
        8,
        0,
        OpCode::PUSHM1 as u8,
        OpCode::SYSCALL as u8,
    ];
    try_syscall_script.extend(neo_vm::interop_hash("System.Runtime.BurnGas").to_le_bytes());
    assert!(
        script_uses_application_engine_host(&try_syscall_script),
        "TRY + SYSCALL must stay on canonical engine"
    );

    let try_callt_script = vec![
        OpCode::TRY as u8,
        6,
        0,
        OpCode::CALLT as u8,
        0,
        0,
        OpCode::RET as u8,
    ];
    assert!(
        script_uses_application_engine_host(&try_callt_script),
        "TRY + CALLT must stay on canonical engine"
    );

    let caller_with_try = vec![
        OpCode::TRY as u8,
        5,
        0,
        OpCode::PUSH1 as u8,
        OpCode::ENDTRY as u8,
        2,
        OpCode::RET as u8,
    ];
    let mut engine = contract_engine(caller_with_try);
    // Enter the TRY block cleanly on the canonical engine (offset 3), then push a child context.
    engine
        .vm_engine
        .engine_mut()
        .execute_next()
        .expect("execute TRY");
    assert_eq!(
        engine
            .vm_engine
            .engine()
            .current_context()
            .unwrap()
            .try_stack_len(),
        1
    );
    engine
        .load_script(
            vec![OpCode::PUSH1 as u8, OpCode::RET as u8],
            CallFlags::ALL,
            None,
        )
        .expect("push child frame");
    // Even if NEO_RS_ENABLE_EXTERNAL_VM were enabled, an ancestor active TRY block must keep
    // child execution on the canonical engine so thrown exceptions unwind cleanly.
    assert!(
        engine
            .vm_engine
            .engine()
            .invocation_stack()
            .iter()
            .any(|ctx| ctx.try_stack_len() > 0)
    );
    assert!(engine.prepare_external_vm_execution().is_none());
}

#[test]
fn external_vm_host_syncs_instructions_executed_across_nested_calls() {
    let mut caller = contract_engine(vec![OpCode::RET as u8]);
    // Push a child frame with 4 NOPs + RET so nested execution advances instructions_executed by 5.
    let child_script = vec![
        OpCode::NOP as u8,
        OpCode::NOP as u8,
        OpCode::NOP as u8,
        OpCode::NOP as u8,
        OpCode::RET as u8,
    ];
    let mut host = ExternalVmHost::new(
        &mut caller,
        &ExternalVmExecution {
            script: vec![OpCode::RET as u8],
            initial_stack: Vec::new(),
            initial_ip: 0,
            result_stack_limit: None,
            max_instructions: 1000,
            instructions_executed: 42,
        },
    );
    host.engine
        .load_script(child_script, CallFlags::ALL, None)
        .expect("load child script");
    host.execute_nested_to_depth(1)
        .expect("nested execution succeeds");
    assert_eq!(
        host.instructions_executed, 47,
        "instructions executed in nested canonical frame must sync back into ExternalVmHost"
    );
}

#[test]
fn prepare_external_vm_execution_rejects_calla_pusha_compound_host_calls_and_stack_aliases() {
    // 1. CALLA always stays on the canonical engine.
    let calla = contract_engine(vec![OpCode::CALLA as u8, OpCode::RET as u8]);
    assert!(calla.prepare_external_vm_execution().is_none());

    // 2. PUSHA paired with any SYSCALL stays on the canonical engine.
    let mut pusha_sys = vec![OpCode::PUSHA as u8, 0, 0, 0, 0];
    let mut sb = neo_vm::ScriptBuilder::new();
    sb.emit_syscall("System.Runtime.GetNetwork")
        .expect("syscall");
    sb.emit_opcode(OpCode::RET);
    pusha_sys.extend_from_slice(&sb.to_array());
    assert!(
        contract_engine(pusha_sys)
            .prepare_external_vm_execution()
            .is_none()
    );

    // 3. Non-runtime SYSCALL paired with a compound opcode stays on the canonical engine.
    let mut sb2 = neo_vm::ScriptBuilder::new();
    sb2.emit_opcode(OpCode::NEWARRAY0);
    sb2.emit_syscall("System.Storage.GetContext")
        .expect("syscall");
    sb2.emit_opcode(OpCode::RET);
    assert!(
        contract_engine(sb2.to_array())
            .prepare_external_vm_execution()
            .is_none()
    );

    // 4. Initial stack containing a Pointer stays on the canonical engine.
    let mut ptr_engine = contract_engine(vec![OpCode::RET as u8]);
    let ptr_script = ptr_engine
        .vm_engine
        .engine()
        .current_context()
        .unwrap()
        .script_arc();
    ptr_engine
        .push(StackItem::from_pointer(ptr_script, 0))
        .expect("push ptr");
    assert!(ptr_engine.prepare_external_vm_execution().is_none());

    // 5. Initial stack containing aliased compound items stays on the canonical engine.
    let mut alias_engine = contract_engine(vec![OpCode::RET as u8]);
    let arr = StackItem::from_array(vec![StackItem::from_int(1)]);
    alias_engine.push(arr.clone()).expect("push 1");
    alias_engine.push(arr).expect("push 2");
    assert!(alias_engine.prepare_external_vm_execution().is_none());

    // 6. Initial stack containing a mutable compound when script has any SYSCALL/CALLT stays canonical.
    let mut mutable_host = contract_engine(sb.to_array());
    mutable_host
        .push(StackItem::from_buffer(vec![1, 2, 3]))
        .expect("push buffer");
    assert!(mutable_host.prepare_external_vm_execution().is_none());
}

#[test]
fn runtime_load_script_requires_strict_script_validation() {
    let mut engine = contract_engine(vec![OpCode::RET as u8]);
    // 1. Unreachable out-of-bounds JMP target must fail strict Script validation.
    assert!(
        engine
            .runtime_load_script(
                vec![OpCode::RET as u8, OpCode::JMP as u8, 100],
                CallFlags::READ_ONLY,
                Vec::new(),
            )
            .is_err()
    );
    // 2. Unreachable invalid CONVERT type (Any = 0x00) must fail strict Script validation.
    assert!(
        engine
            .runtime_load_script(
                vec![
                    OpCode::PUSH1 as u8,
                    OpCode::JMPIF as u8,
                    4,
                    OpCode::CONVERT as u8,
                    0x00,
                    OpCode::RET as u8,
                ],
                CallFlags::READ_ONLY,
                Vec::new(),
            )
            .is_err()
    );
    // 3. Valid script passes strict Script validation and loads cleanly.
    assert!(
        engine
            .runtime_load_script(
                vec![OpCode::PUSH1 as u8, OpCode::RET as u8],
                CallFlags::READ_ONLY,
                Vec::new(),
            )
            .is_ok()
    );
}

#[test]
fn external_vm_host_captures_whitelisted_fee_state_on_instruction_and_syscall() {
    let script = vec![OpCode::PUSH1 as u8, OpCode::RET as u8];
    let mut engine = contract_engine(script.clone());
    let state_arc = engine
        .vm_engine
        .engine()
        .current_context()
        .expect("current context")
        .get_state_with_factory::<ExecutionContextState, _>(ExecutionContextState::new);

    // 1. Entering a whitelisted context while `engine.whitelisted` is stale false must charge 0 GAS.
    state_arc.lock().whitelisted = true;
    engine.invalidate_fee_whitelist();
    let execution = ExternalVmExecution {
        script,
        initial_stack: Vec::new(),
        initial_ip: 0,
        result_stack_limit: None,
        max_instructions: 1000,
        instructions_executed: 0,
    };
    let mut host = ExternalVmHost::new(&mut engine, &execution);
    host.on_instruction(OpCode::PUSH1 as u8)
        .expect("whitelisted instruction succeeds");
    assert_eq!(
        host.engine.fee_consumed(),
        0,
        "whitelisted frame must not pay opcode fee even after stale unwhitelisted state"
    );

    // 2. Leaving whitelist back to a non-whitelisted context must charge syscall fee on stale true.
    state_arc.lock().whitelisted = false;
    host.engine.invalidate_fee_whitelist();
    host.charge_syscall_fee(neo_vm::interop_hash("System.Runtime.GetNetwork"))
        .expect("syscall fee succeeds");
    assert!(
        host.engine.fee_consumed() > 0,
        "non-whitelisted frame must pay syscall fee instead of leaking whitelisted=true"
    );
}

#[test]
fn canonical_nesting_and_external_conversion_bound_diamond_dag() {
    let mut dag = StackItem::from_array(vec![StackItem::from_i64(7)]);
    for _ in 0..30 {
        dag = StackItem::from_array(vec![dag.clone(), dag]);
    }
    let started = std::time::Instant::now();
    assert!(
        !canonical_nesting_exceeds(&dag, MAX_COMPOUND_NESTING_DEPTH),
        "31-level DAG must stay within nesting depth bound and terminate via memo"
    );

    let mut app = contract_engine(vec![OpCode::RET as u8]);
    app.push(dag).expect("push diamond DAG");
    let execution = ExternalVmExecution {
        script: vec![OpCode::RET as u8],
        initial_stack: Vec::new(),
        initial_ip: 0,
        result_stack_limit: None,
        max_instructions: 1000,
        instructions_executed: 0,
    };
    let mut host = ExternalVmHost::new(&mut app, &execution);
    let mut exported = Vec::new();
    assert!(
        host.export_canonical_stack(&mut exported).is_err(),
        "2^30-path diamond DAG conversion must fail closed at node cap"
    );
    assert!(
        started.elapsed().as_secs() < 5,
        "diamond DAG checks took {:?}",
        started.elapsed()
    );
}
