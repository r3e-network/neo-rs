//! Deterministic complexity-slope linearity benchmark suite (`gas_linearity`).
//!
//! White-box parameter sweep over $N \in \{32, 1024, 16384, 65536\}$ bytes
//! (bounded by Neo N3 `MAX_ITEM_SIZE = 131_070`) across variable-size NeoVM
//! splice/serialization operations to catch accidental $O(N^2)$ regressions
//! before merge without relying on black-box exploit search.
#![allow(missing_docs)]

use criterion::{BenchmarkId, Criterion, Throughput, black_box};
use neo_vm::binary_serializer::BinarySerializer;
use neo_vm::{ExecutionEngine, ExecutionEngineLimits, OpCode, Script, StackItem, VmState};

const SIZES: [usize; 4] = [32, 1024, 16_384, 65_536];

fn push_bytes(script: &mut Vec<u8>, bytes: &[u8]) {
    if bytes.len() <= u8::MAX as usize {
        script.push(OpCode::PUSHDATA1.byte());
        script.push(bytes.len() as u8);
    } else if bytes.len() <= u16::MAX as usize {
        script.push(OpCode::PUSHDATA2.byte());
        script.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
    } else {
        script.push(OpCode::PUSHDATA4.byte());
        script.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    }
    script.extend_from_slice(bytes);
}

fn push_u32(script: &mut Vec<u8>, value: u32) {
    script.push(OpCode::PUSHINT32.byte());
    script.extend_from_slice(&value.to_le_bytes());
}

fn bench_newbuffer_linearity(c: &mut Criterion) {
    let mut group = c.benchmark_group("gas_linearity/newbuffer");
    for size in SIZES {
        let mut script_bytes = Vec::with_capacity(8);
        push_u32(&mut script_bytes, size as u32);
        script_bytes.push(OpCode::NEWBUFFER.byte());
        script_bytes.push(OpCode::RET.byte());
        let script = Script::new(script_bytes, false).expect("valid NEWBUFFER script");

        group.throughput(Throughput::Bytes(size as u64));
        group.bench_with_input(BenchmarkId::from_parameter(size), &size, |b, _| {
            b.iter(|| {
                let mut engine = ExecutionEngine::new(None);
                engine
                    .load_script(script.clone(), -1, 0)
                    .expect("load script");
                assert_eq!(engine.execute(), VmState::Halt);
                black_box(engine.result_stack());
            });
        });
    }
    group.finish();
}

fn bench_cat_linearity(c: &mut Criterion) {
    let mut group = c.benchmark_group("gas_linearity/cat");
    for size in SIZES {
        let half = size / 2;
        let payload = vec![0xA5u8; half];
        let mut script_bytes = Vec::with_capacity(size + 16);
        push_bytes(&mut script_bytes, &payload);
        push_bytes(&mut script_bytes, &payload);
        script_bytes.push(OpCode::CAT.byte());
        script_bytes.push(OpCode::RET.byte());
        let script = Script::new(script_bytes, false).expect("valid CAT script");

        group.throughput(Throughput::Bytes(size as u64));
        group.bench_with_input(BenchmarkId::from_parameter(size), &size, |b, _| {
            b.iter(|| {
                let mut engine = ExecutionEngine::new(None);
                engine
                    .load_script(script.clone(), -1, 0)
                    .expect("load script");
                assert_eq!(engine.execute(), VmState::Halt);
                black_box(engine.result_stack());
            });
        });
    }
    group.finish();
}

fn bench_memcpy_linearity(c: &mut Criterion) {
    let mut group = c.benchmark_group("gas_linearity/memcpy");
    for size in SIZES {
        let src = vec![0x5Au8; size];
        let mut script_bytes = Vec::with_capacity(size + 32);
        push_u32(&mut script_bytes, size as u32);
        script_bytes.push(OpCode::NEWBUFFER.byte());
        push_u32(&mut script_bytes, 0);
        push_bytes(&mut script_bytes, &src);
        push_u32(&mut script_bytes, 0);
        push_u32(&mut script_bytes, size as u32);
        script_bytes.push(OpCode::MEMCPY.byte());
        script_bytes.push(OpCode::RET.byte());
        let script = Script::new(script_bytes, false).expect("valid MEMCPY script");

        group.throughput(Throughput::Bytes(size as u64));
        group.bench_with_input(BenchmarkId::from_parameter(size), &size, |b, _| {
            b.iter(|| {
                let mut engine = ExecutionEngine::new(None);
                engine
                    .load_script(script.clone(), -1, 0)
                    .expect("load script");
                assert_eq!(engine.execute(), VmState::Halt);
                black_box(engine.result_stack());
            });
        });
    }
    group.finish();
}

fn bench_binary_serializer_linearity(c: &mut Criterion) {
    let mut group = c.benchmark_group("gas_linearity/binary_serializer_roundtrip");
    let limits = ExecutionEngineLimits::DEFAULT;
    for size in SIZES {
        let item = StackItem::from_byte_string(vec![0x3Cu8; size]);
        let encoded = BinarySerializer::serialize(&item, &limits).expect("serialize");

        group.throughput(Throughput::Bytes(size as u64));
        group.bench_with_input(BenchmarkId::from_parameter(size), &encoded, |b, buf| {
            b.iter(|| {
                let decoded =
                    BinarySerializer::deserialize(black_box(buf), &limits, None).expect("decode");
                black_box(decoded);
            });
        });
    }
    group.finish();
}

criterion::criterion_group!(
    benches,
    bench_newbuffer_linearity,
    bench_cat_linearity,
    bench_memcpy_linearity,
    bench_binary_serializer_linearity,
);
criterion::criterion_main!(benches);
