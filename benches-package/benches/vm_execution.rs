//! NeoVM opcode dispatch benchmark suite.

use criterion::{Criterion, black_box};
use neo_vm::{
    ExecutionEngine, OpCode, Script, ScriptBuilder, StackValue, VmState, validate_strict_script,
};

/// Benchmark opcode dispatch: PUSH1+PUSH1+ADD+DROP repeated 1000 times.
fn bench_vm_add_loop(c: &mut Criterion) {
    let mut script_bytes = Vec::new();
    for _ in 0..1000 {
        script_bytes.push(OpCode::PUSH1.byte()); // push 1
        script_bytes.push(OpCode::PUSH1.byte()); // push 1
        script_bytes.push(OpCode::ADD.byte()); // add
        script_bytes.push(OpCode::DROP.byte()); // drop result
    }
    script_bytes.push(OpCode::RET.byte());

    validate_strict_script(&script_bytes).expect("valid script");

    let script = Script::new(script_bytes, false).expect("valid script");

    c.bench_function("vm_add_loop_1000", |b| {
        b.iter(|| {
            let mut engine = ExecutionEngine::new(None);
            engine
                .load_script(black_box(script.clone()), -1, 0)
                .expect("load script");
            assert_eq!(engine.execute(), VmState::Halt);
        });
    });
}

/// Benchmark opcode dispatch: NOP repeated N times (minimal per-instruction overhead).
fn bench_vm_nop_loop(c: &mut Criterion) {
    let mut script_bytes = Vec::with_capacity(5001);
    for _ in 0..5000 {
        script_bytes.push(OpCode::NOP.byte());
    }
    script_bytes.push(OpCode::RET.byte());

    validate_strict_script(&script_bytes).expect("valid script");

    let script = Script::new(script_bytes, false).expect("valid script");

    c.bench_function("vm_nop_5000", |b| {
        b.iter(|| {
            let mut engine = ExecutionEngine::new(None);
            engine
                .load_script(black_box(script.clone()), -1, 0)
                .expect("load script");
            assert_eq!(engine.execute(), VmState::Halt);
        });
    });
}

/// Benchmark `neo-vm-rs` stack value push/pop cycles.
fn bench_stack_push_pop(c: &mut Criterion) {
    c.bench_function("stack_push_pop_1000", |b| {
        b.iter(|| {
            let mut stack = Vec::with_capacity(1000);
            for i in 0..1000i64 {
                stack.push(StackValue::Integer(black_box(i)));
            }
            for _ in 0..1000 {
                let _ = black_box(stack.pop().expect("pop"));
            }
        });
    });
}

/// Benchmark stack peek operations.
fn bench_stack_peek(c: &mut Criterion) {
    let mut stack = Vec::with_capacity(100);
    for i in 0..100i64 {
        stack.push(StackValue::Integer(i));
    }

    c.bench_function("stack_peek_top_10000", |b| {
        b.iter(|| {
            for _ in 0..10_000 {
                let _ = black_box(stack.last().expect("peek"));
            }
        });
    });
}

/// Benchmark bytecode validation with various sizes.
fn bench_script_parse(c: &mut Criterion) {
    let mut group = c.benchmark_group("script_parse");

    for &size in &[100, 1000, 10_000] {
        // Build a script of the given size: fill with NOP, end with RET
        let mut bytes = vec![OpCode::NOP.byte(); size];
        if !bytes.is_empty() {
            *bytes.last_mut().unwrap() = OpCode::RET.byte();
        }

        group.bench_function(format!("{size}_bytes"), |b| {
            b.iter(|| {
                validate_strict_script(black_box(&bytes)).expect("valid script");
            });
        });
    }
    group.finish();
}

/// Benchmark ScriptBuilder emit throughput.
fn bench_script_builder(c: &mut Criterion) {
    c.bench_function("script_builder_1000_opcodes", |b| {
        b.iter(|| {
            let mut builder = ScriptBuilder::new();
            for _ in 0..1000 {
                builder.emit_opcode(OpCode::PUSH1);
                builder.emit_opcode(OpCode::DROP);
            }
            black_box(builder.to_array());
        });
    });
}

/// Benchmark ExecutionEngine fast burst loop on PUSH1+PUSH1+ADD+DROP repeated 1000 times.
fn bench_engine_add_loop(c: &mut Criterion) {
    let mut script_bytes = Vec::new();
    for _ in 0..1000 {
        script_bytes.push(OpCode::PUSH1.byte());
        script_bytes.push(OpCode::PUSH1.byte());
        script_bytes.push(OpCode::ADD.byte());
        script_bytes.push(OpCode::DROP.byte());
    }
    script_bytes.push(OpCode::RET.byte());

    let script = Script::new(script_bytes, true).expect("valid script");

    c.bench_function("engine_add_loop_1000", |b| {
        b.iter(|| {
            let mut engine = ExecutionEngine::new(None);
            engine
                .load_script(black_box(script.clone()), -1, 0)
                .expect("load script");
            assert_eq!(engine.execute(), VmState::Halt);
        });
    });
}

/// Benchmark ExecutionEngine fast burst loop on an in-VM 1000-iteration arithmetic loop.
fn bench_engine_arith_loop(c: &mut Criterion) {
    // INITSLOT (1 local, 0 args): i = 0; loop: i = i + 1; if i < 1000 goto loop; push i; RET
    let mut builder = ScriptBuilder::new();
    builder.emit_instruction(OpCode::INITSLOT, &[1, 0]);
    builder.emit_opcode(OpCode::PUSH0);
    builder.emit_opcode(OpCode::STLOC0);
    let loop_start = builder.len() as i32;
    builder.emit_opcode(OpCode::LDLOC0);
    builder.emit_opcode(OpCode::INC);
    builder.emit_opcode(OpCode::DUP);
    builder.emit_opcode(OpCode::STLOC0);
    builder.emit_push_int(1000);
    let jmp_pos = builder.len() as i32;
    builder
        .emit_jump(OpCode::JMPLT, loop_start - jmp_pos)
        .expect("emit jump");
    builder.emit_opcode(OpCode::LDLOC0);
    builder.emit_opcode(OpCode::RET);

    let script = Script::new(builder.to_array(), true).expect("valid script");

    c.bench_function("engine_arith_loop_1000", |b| {
        b.iter(|| {
            let mut engine = ExecutionEngine::new(None);
            engine
                .load_script(black_box(script.clone()), 1, 0)
                .expect("load script");
            assert_eq!(engine.execute(), VmState::Halt);
            let res = engine.result_stack().peek(0).unwrap().try_to_i64();
            assert_eq!(res, Some(1000));
        });
    });
}

fn main() {
    let mut criterion = Criterion::default().configure_from_args();
    bench_vm_add_loop(&mut criterion);
    bench_vm_nop_loop(&mut criterion);
    bench_engine_add_loop(&mut criterion);
    bench_engine_arith_loop(&mut criterion);
    bench_stack_push_pop(&mut criterion);
    bench_stack_peek(&mut criterion);
    bench_script_parse(&mut criterion);
    bench_script_builder(&mut criterion);
    criterion.final_summary();
}
