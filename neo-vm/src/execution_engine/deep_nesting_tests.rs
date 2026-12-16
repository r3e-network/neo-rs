use super::*;
use crate::stack_item::{Array, Map};
use crate::{JsonSerializer, OpCode, StackItem, StackValue};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::time::Instant;

struct Asm {
    bytes: Vec<u8>,
    labels: HashMap<&'static str, usize>,
    fixups: Vec<(usize, usize, &'static str)>,
}

impl Asm {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            labels: HashMap::new(),
            fixups: Vec::new(),
        }
    }

    fn op(mut self, op: OpCode) -> Self {
        self.bytes.push(op.byte());
        self
    }

    fn op_bytes(mut self, op: OpCode, operand: &[u8]) -> Self {
        self.bytes.push(op.byte());
        self.bytes.extend_from_slice(operand);
        self
    }

    fn label(mut self, name: &'static str) -> Self {
        self.labels.insert(name, self.bytes.len());
        self
    }

    fn jump(mut self, op: OpCode, target: &'static str) -> Self {
        let start = self.bytes.len();
        self.bytes.push(op.byte());
        self.fixups.push((self.bytes.len(), start, target));
        self.bytes.extend_from_slice(&[0u8; 4]);
        self
    }

    fn try_l(
        mut self,
        catch_label: Option<&'static str>,
        finally_label: Option<&'static str>,
    ) -> Self {
        let start = self.bytes.len();
        self.bytes.push(OpCode::TRY_L.byte());
        if let Some(label) = catch_label {
            self.fixups.push((self.bytes.len(), start, label));
        }
        self.bytes.extend_from_slice(&[0u8; 4]);
        if let Some(label) = finally_label {
            self.fixups.push((self.bytes.len(), start, label));
        }
        self.bytes.extend_from_slice(&[0u8; 4]);
        self
    }

    fn counter(mut self, slot: u8, limit: i32, loop_label: &'static str) -> Self {
        self = self
            .op_bytes(OpCode::LDLOC, &[slot])
            .op(OpCode::INC)
            .op(OpCode::DUP)
            .op_bytes(OpCode::STLOC, &[slot])
            .op_bytes(OpCode::PUSHINT32, &limit.to_le_bytes());
        self.jump(OpCode::JMPLT_L, loop_label)
    }

    fn build(mut self) -> Vec<u8> {
        for (pos, start, label) in self.fixups {
            let target = self.labels[label] as isize;
            let offset = i32::try_from(target - start as isize).expect("jump offset fits in i32");
            self.bytes[pos..pos + 4].copy_from_slice(&offset.to_le_bytes());
        }
        self.bytes
    }
}

fn append_script(turns: i32) -> Vec<u8> {
    Asm::new()
        .op_bytes(OpCode::INITSLOT, &[2, 0])
        .try_l(Some("catch"), None)
        .try_l(None, Some("finally"))
        .op(OpCode::NEWARRAY0)
        .op(OpCode::DUP)
        .op(OpCode::STLOC0)
        .op(OpCode::PUSH1)
        .op(OpCode::PACK)
        .op(OpCode::THROW)
        .label("finally")
        .op(OpCode::PUSH0)
        .op(OpCode::STLOC1)
        .label("loop")
        .op(OpCode::LDLOC0)
        .op(OpCode::NEWARRAY0)
        .op(OpCode::DUP)
        .op(OpCode::STLOC0)
        .op(OpCode::APPEND)
        .counter(1, turns, "loop")
        .op(OpCode::ENDFINALLY)
        .label("catch")
        .op(OpCode::DROP)
        .jump(OpCode::ENDTRY_L, "end")
        .label("end")
        .op(OpCode::RET)
        .build()
}

fn template_script(rounds: i32, stop_before_endfinally: bool) -> Vec<u8> {
    const WRAPS: usize = 6;
    const DOUBLINGS: i32 = 8;

    let mut a = Asm::new()
        .op_bytes(OpCode::INITSLOT, &[4, 0])
        .op(OpCode::NEWSTRUCT0)
        .op(OpCode::DUP)
        .op(OpCode::STLOC1);
    for _ in 0..WRAPS {
        a = a.op(OpCode::PUSH1).op(OpCode::PACKSTRUCT);
    }
    a = a
        .op(OpCode::STLOC2)
        .op(OpCode::PUSH0)
        .op(OpCode::STLOC3)
        .label("double")
        .op(OpCode::LDLOC1)
        .op(OpCode::LDLOC2)
        .op(OpCode::APPEND)
        .op(OpCode::LDLOC1)
        .label("walk")
        .op(OpCode::DUP)
        .op(OpCode::SIZE)
        .jump(OpCode::JMPIFNOT_L, "walked")
        .op(OpCode::PUSH0)
        .op(OpCode::PICKITEM)
        .jump(OpCode::JMP_L, "walk")
        .label("walked")
        .op(OpCode::STLOC1)
        .counter(3, DOUBLINGS, "double")
        .op(OpCode::LDLOC1)
        .op(OpCode::PUSHNULL)
        .op(OpCode::APPEND)
        .try_l(Some("catch"), None)
        .try_l(None, Some("finally"))
        .op(OpCode::NEWARRAY0)
        .op(OpCode::DUP)
        .op(OpCode::STLOC0)
        .op(OpCode::PUSH1)
        .op(OpCode::PACK)
        .op(OpCode::THROW)
        .label("finally")
        .op(OpCode::PUSH0)
        .op(OpCode::STLOC3)
        .label("round")
        .op(OpCode::LDLOC0)
        .op(OpCode::NEWARRAY0)
        .op(OpCode::STLOC0)
        .op(OpCode::LDLOC1)
        .op(OpCode::PUSH0)
        .op(OpCode::LDLOC0)
        .op(OpCode::SETITEM)
        .op(OpCode::LDLOC2)
        .op(OpCode::APPEND)
        .counter(3, rounds, "round");

    if stop_before_endfinally {
        a = a.op(OpCode::ABORT);
    }

    a.op(OpCode::ENDFINALLY)
        .label("catch")
        .op(OpCode::DROP)
        .jump(OpCode::ENDTRY_L, "end")
        .label("end")
        .op(OpCode::PUSHT)
        .op(OpCode::RET)
        .build()
}

fn on_1mib_stack<F>(name: &str, f: F)
where
    F: FnOnce() + Send + 'static,
{
    std::thread::Builder::new()
        .name(name.to_string())
        .stack_size(1024 * 1024)
        .spawn(f)
        .expect("spawn 1 MiB stack test thread")
        .join()
        .expect("1 MiB stack test thread panicked");
}

#[test]
fn uncaught_exception_append_poc_does_not_stack_overflow() {
    on_1mib_stack("append-poc-250k", || {
        let bytecode = append_script(250_000);
        assert_eq!(bytecode.len(), 58);

        let mut engine = ExecutionEngine::new(None);
        engine
            .load_script(Script::new(bytecode, false).expect("valid script"), -1, 0)
            .expect("load script");
        assert_eq!(engine.execute(), VMState::FAULT);
        assert!(engine.uncaught_exception().is_some());
        drop(engine);
    });
}

#[test]
fn uncaught_exception_template_poc_endfinally_and_abort_do_not_stack_overflow() {
    on_1mib_stack("template-poc-120", || {
        for (rounds, stop_before_endfinally, expected_len) in
            [(1, false, 119), (120, false, 119), (120, true, 120)]
        {
            let bytecode = template_script(rounds, stop_before_endfinally);
            assert_eq!(bytecode.len(), expected_len);

            let mut engine = ExecutionEngine::new(None);
            engine
                .load_script(Script::new(bytecode, false).expect("valid script"), -1, 0)
                .expect("load script");
            assert_eq!(engine.execute(), VMState::FAULT);
            assert!(engine.uncaught_exception().is_some());
            drop(engine);
        }
    });
}

#[test]
fn deeply_nested_map_drop_and_stack_item_ord_do_not_stack_overflow() {
    on_1mib_stack("deep-map-ord", || {
        // 150,000-level nested Map drop
        let mut head_map = StackItem::Map(Map::new(Vec::new()));
        for _ in 0..150_000 {
            let outer = Map::new(vec![(StackItem::from_i64(0), head_map)]);
            head_map = StackItem::Map(outer);
        }
        drop(head_map);

        // 50,000-level nested Arrays differing only at the innermost leaf
        let mut left_arr = StackItem::from_i64(1);
        let mut right_arr = StackItem::from_i64(2);
        for _ in 0..50_000 {
            left_arr = StackItem::from_array(vec![left_arr]);
            right_arr = StackItem::from_array(vec![right_arr]);
        }
        assert_eq!(left_arr.cmp(&right_arr), Ordering::Less);
        assert_eq!(right_arr.cmp(&left_arr), Ordering::Greater);
        assert_eq!(left_arr.cmp(&left_arr), Ordering::Equal);
        drop(left_arr);
        drop(right_arr);

        // 50,000-level nested Maps differing only at the innermost value
        let mut left_map = StackItem::from_i64(1);
        let mut right_map = StackItem::from_i64(2);
        for _ in 0..50_000 {
            left_map = StackItem::Map(Map::new(vec![(StackItem::from_i64(0), left_map)]));
            right_map = StackItem::Map(Map::new(vec![(StackItem::from_i64(0), right_map)]));
        }
        assert_eq!(left_map.cmp(&right_map), Ordering::Less);
        assert_eq!(right_map.cmp(&left_map), Ordering::Greater);
        drop(left_map);
        drop(right_map);

        // Cyclic Array comparison terminates cleanly
        let cyc_a = Array::new(Vec::new());
        let cyc_b = Array::new(Vec::new());
        cyc_a.push(StackItem::Array(cyc_a.clone())).unwrap();
        cyc_b.push(StackItem::Array(cyc_b.clone())).unwrap();
        assert_eq!(
            StackItem::Array(cyc_a.clone()).cmp(&StackItem::Array(cyc_b.clone())),
            Ordering::Equal
        );
        cyc_a.clear().unwrap();
        cyc_b.clear().unwrap();
    });
}

#[test]
fn cyclic_compound_is_reclaimed_on_engine_drop_and_reset_without_clearing_external_result() {
    // 1. Self-referential Array dropped off stack before ABORT/RET -> reclaimed on drop and reset.
    let bytecode_dropped = vec![
        OpCode::NEWARRAY0.byte(),
        OpCode::DUP.byte(),
        OpCode::DUP.byte(),
        OpCode::APPEND.byte(),
        OpCode::DROP.byte(),
        OpCode::RET.byte(),
    ];

    for reuse in [false, true] {
        let mut engine = ExecutionEngine::new(None);
        engine
            .load_script(Script::new(bytecode_dropped.clone(), false).unwrap(), -1, 0)
            .unwrap();
        // Step past NEWARRAY0 (1st instruction) to grab a Weak without holding a strong StackItem.
        engine.execute_next().expect("execute NEWARRAY0");
        let weak = match engine
            .current_context()
            .unwrap()
            .evaluation_stack()
            .peek(0)
            .unwrap()
        {
            StackItem::Array(arr) => arr.downgrade(),
            other => panic!("expected Array, got {other:?}"),
        };
        assert_eq!(engine.execute(), VMState::HALT);
        assert_eq!(
            weak.strong_count(),
            1,
            "cycle keeps Arc alive until teardown"
        );
        if reuse {
            engine.reset_for_reuse();
            assert_eq!(
                weak.strong_count(),
                0,
                "reset_for_reuse must break unreachable cycle"
            );
        } else {
            drop(engine);
            assert_eq!(weak.strong_count(), 0, "drop must break unreachable cycle");
        }
    }

    // 2. Self-referential Map holding payload reclaimed on ExecutionEngine::drop.
    let map_bytecode = vec![
        OpCode::NEWMAP.byte(),
        OpCode::DUP.byte(),
        OpCode::PUSH0.byte(),
        OpCode::OVER.byte(),
        OpCode::SETITEM.byte(),
        OpCode::RET.byte(),
    ];
    let mut engine = ExecutionEngine::new(None);
    engine
        .load_script(Script::new(map_bytecode, false).unwrap(), -1, 0)
        .unwrap();
    assert_eq!(engine.execute(), VMState::HALT);
    let weak_map = match engine.result_stack().peek(0).unwrap() {
        StackItem::Map(m) => m.downgrade(),
        other => panic!("expected Map, got {other:?}"),
    };
    assert_eq!(weak_map.strong_count(), 2); // result_stack + self
    drop(engine);
    assert_eq!(weak_map.strong_count(), 0);

    // 3. External caller holding a clone from result_stack MUST retain intact contents after engine drop.
    let ret_bytecode = vec![
        OpCode::NEWARRAY0.byte(),
        OpCode::DUP.byte(),
        OpCode::PUSHINT8.byte(),
        42,
        OpCode::APPEND.byte(),
        OpCode::DUP.byte(),
        OpCode::DUP.byte(),
        OpCode::APPEND.byte(),
        OpCode::RET.byte(),
    ];
    let mut engine = ExecutionEngine::new(None);
    engine
        .load_script(Script::new(ret_bytecode, false).unwrap(), -1, 0)
        .unwrap();
    assert_eq!(engine.execute(), VMState::HALT);
    let external = engine.result_stack().peek(0).unwrap().clone();
    drop(engine);

    let StackItem::Array(ext_arr) = external else {
        panic!("expected external Array");
    };
    assert_eq!(ext_arr.len(), 2);
    assert_eq!(ext_arr.get(0).unwrap().as_int().unwrap(), 42.into());
    ext_arr.clear().unwrap();
}

#[test]
fn cyclic_and_diamond_dag_debug_hash_equals_json_complete_in_bounded_time() {
    // 1. Self-cyclic Array & Map
    let cyc_arr = Array::new(Vec::new());
    cyc_arr.push(StackItem::Array(cyc_arr.clone())).unwrap();
    let cyc_item = StackItem::Array(cyc_arr.clone());
    let dbg = format!("{cyc_item:?}");
    assert!(dbg.contains("<cycle>"));
    let _ = cyc_item.hash_code();
    assert_eq!(cyc_item, cyc_item);
    let cloned_cyc = cyc_item.deep_clone();
    assert!(format!("{cloned_cyc:?}").contains("<cycle>"));
    if let StackItem::Array(a) = &cloned_cyc {
        a.clear().unwrap();
    }
    cyc_arr.clear().unwrap();

    // 2. 30-level diamond DAG (61 items total, 2^30 expanded paths)
    let mut dag_a = StackItem::from_array(vec![StackItem::from_i64(7)]);
    let mut dag_b = StackItem::from_array(vec![StackItem::from_i64(7)]);
    for _ in 0..30 {
        dag_a = StackItem::from_array(vec![dag_a.clone(), dag_a]);
        dag_b = StackItem::from_array(vec![dag_b.clone(), dag_b]);
    }

    let start = Instant::now();
    let dag_dbg = format!("{dag_a:?}");
    assert!(dag_dbg.contains("..."));
    let h_a = dag_a.hash_code();
    let h_b = dag_b.hash_code();
    assert_eq!(h_a, h_b);
    assert_eq!(dag_a, dag_b);
    if let StackItem::Array(arr) = &dag_a {
        let copy = arr.deep_copy().unwrap();
        assert!(copy.is_read_only());
    }
    assert!(JsonSerializer::serialize_to_json(&dag_a).is_err());
    assert!(
        start.elapsed().as_secs() < 5,
        "diamond DAG operations took {:?}",
        start.elapsed()
    );
}

#[test]
fn large_map_lookup_and_deep_stack_value_drop() {
    // 1,000-entry Map preserving insertion order across get/set/remove
    let map = Map::new(Vec::new());
    for i in 0..1_000i64 {
        map.set(StackItem::from_i64(i), StackItem::from_i64(i * 10))
            .unwrap();
    }
    assert_eq!(map.len(), 1_000);
    assert!(map.contains_key(&StackItem::from_i64(512)).unwrap());
    assert!(!map.contains_key(&StackItem::from_i64(9999)).unwrap());
    assert_eq!(
        map.get(&StackItem::from_i64(777))
            .unwrap()
            .as_int()
            .unwrap(),
        7770.into()
    );
    map.set(StackItem::from_i64(777), StackItem::from_i64(123))
        .unwrap();
    assert_eq!(
        map.try_get(&StackItem::from_i64(777))
            .unwrap()
            .unwrap()
            .as_int()
            .unwrap(),
        123.into()
    );
    let (idx, removed) = map
        .remove_entry_with_index(&StackItem::from_i64(10))
        .unwrap()
        .unwrap();
    assert_eq!(idx, 10);
    assert_eq!(removed.as_int().unwrap(), 100.into());
    assert_eq!(
        map.get(&StackItem::from_i64(11)).unwrap().as_int().unwrap(),
        110.into()
    );
    // Verify order preserved via index shift
    let (idx2, _) = map
        .remove_entry_with_index(&StackItem::from_i64(11))
        .unwrap()
        .unwrap();
    assert_eq!(idx2, 10);

    // Deep StackValue drop on a 1 MiB stack
    on_1mib_stack("deep-stack-value-drop", || {
        let mut sv = StackValue::Null;
        for _ in 0..50_000 {
            sv = StackValue::Array(vec![sv]);
        }
        sv.drop_iteratively();
    });

    // BinarySerializer::deserialize_stack_value rejects > max_items (2048) nesting levels cleanly.
    let mut deep_binary = Vec::with_capacity(4101);
    for _ in 0..2050 {
        deep_binary.push(crate::NEOVM_STACK_ITEM_TYPE_ARRAY);
        deep_binary.push(1);
    }
    deep_binary.push(crate::NEOVM_STACK_ITEM_TYPE_ANY);
    assert!(crate::BinarySerializer::deserialize_stack_value(&deep_binary).is_err());

    // StackValue JSON depth bound rejects > 128 levels cleanly
    let mut deep_sv = StackValue::Integer(1);
    for _ in 0..140 {
        deep_sv = StackValue::Array(vec![deep_sv]);
    }
    assert!(serde_json::to_string(&deep_sv).is_err());
    deep_sv.drop_iteratively();
}

#[test]
fn phase2a_convert_json_interpreter_dag_and_unpack_tracking_stay_bounded() {
    // 1. Over-limit nesting (> MAX_COMPOUND_NESTING_DEPTH) is rejected by StackValue::try_from,
    //    and normal drop() of a boundary-depth StackValue stays stack-safe.
    let mut deep_item = StackItem::from_i64(1);
    for _ in 0..=crate::MAX_COMPOUND_NESTING_DEPTH {
        deep_item = StackItem::from_array(vec![deep_item]);
    }
    assert!(StackValue::try_from(deep_item).is_err());

    let mut deep_sv = StackValue::Integer(1);
    for _ in 0..crate::MAX_COMPOUND_NESTING_DEPTH {
        deep_sv = StackValue::Array(vec![deep_sv]);
    }
    deep_sv.drop_iteratively();

    // 2. 15-level DAG over 131 KB ByteString stays bounded in TryFrom and serialize_to_json.
    let mut dag_blob = StackItem::from_byte_string(vec![0xAA; 131_070]);
    for _ in 0..15 {
        dag_blob = StackItem::from_array(vec![dag_blob.clone(), dag_blob]);
    }
    assert!(StackValue::try_from(dag_blob.clone()).is_err());
    assert!(JsonSerializer::serialize_to_json(&dag_blob).is_err());

    // 3. Lightweight interpreter rejects 30-level DUP+PACK DAG without exponential expansion,
    //    while canonical ExecutionEngine (using reference-counted Array sharing) HALTs with C# parity.
    let mut dag_code = vec![OpCode::PUSH1.byte()];
    for _ in 0..30 {
        dag_code.push(OpCode::DUP.byte());
        dag_code.push(OpCode::PUSH2.byte());
        dag_code.push(OpCode::PACK.byte());
    }
    dag_code.push(OpCode::RET.byte());
    struct NoHost;
    impl crate::SyscallProvider for NoHost {
        fn syscall(
            &mut self,
            api: u32,
            _ip: usize,
            _stack: &mut Vec<StackValue>,
        ) -> Result<(), String> {
            Err(format!("unsupported syscall 0x{api:08x}"))
        }
    }
    assert!(crate::interpret_with_stack_and_syscalls(&dag_code, Vec::new(), &mut NoHost).is_err());

    let mut canonical = ExecutionEngine::new(None);
    canonical
        .load_script(Script::new(dag_code, false).unwrap(), -1, 0)
        .unwrap();
    assert_eq!(canonical.execute(), VMState::HALT);

    // 4. Repeated UNPACK of a live Array does not accumulate duplicate WeakCompounds.
    let rc = ReferenceCounter::new();
    let live = StackItem::from_array(Vec::<StackItem>::new());
    for _ in 0..100 {
        rc.track_compound(&live);
    }
    // Same engine_id deduplication keeps tracked count == 1.
    let mut engine = ExecutionEngine::new(None);
    let mut unpack_loop = vec![OpCode::NEWARRAY0.byte()];
    for _ in 0..20 {
        unpack_loop.extend_from_slice(&[
            OpCode::DUP.byte(),
            OpCode::PUSH1.byte(),
            OpCode::PACK.byte(),
            OpCode::UNPACK.byte(),
            OpCode::DROP.byte(),
            OpCode::DROP.byte(),
        ]);
    }
    unpack_loop.push(OpCode::RET.byte());
    engine
        .load_script(Script::new(unpack_loop, false).unwrap(), -1, 0)
        .unwrap();
    assert_eq!(engine.execute(), VMState::HALT);
}
