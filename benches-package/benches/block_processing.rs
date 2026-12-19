//! Benchmarks header/transaction serialization and hashing only.
//!
//! Scope note (review §4.3.5): this suite does NOT benchmark end-to-end block
//! processing (validation, execution, persistence). Results must not be
//! reported as block-processing throughput. Full-block benchmarks require a
//! replay harness with real state.

use criterion::{Criterion, black_box};
use neo_primitives::codec::{BinaryWriter, MemoryReader, Serializable};
use neo_protocol::payloads::header::Header;
use neo_protocol::payloads::transaction::Transaction;

/// Create a sample header with deterministic data for benchmarking.
fn make_sample_header() -> Header {
    let mut header = Header::new();
    header.set_version(0);
    header.set_timestamp(1_678_000_000);
    header.set_nonce(0xDEAD_BEEF);
    header.set_index(42);
    header.set_primary_index(0);
    header
}

/// Benchmark block header serialization.
fn bench_header_serialize(c: &mut Criterion) {
    let header = make_sample_header();

    c.bench_function("header_serialize", |b| {
        b.iter(|| {
            let mut writer = BinaryWriter::new();
            header.serialize(&mut writer).expect("serialize header");
            black_box(writer.into_bytes());
        });
    });
}

/// Benchmark block header deserialization.
fn bench_header_deserialize(c: &mut Criterion) {
    let header = make_sample_header();
    let mut writer = BinaryWriter::new();
    header.serialize(&mut writer).expect("serialize header");
    let bytes = writer.into_bytes();

    c.bench_function("header_deserialize", |b| {
        b.iter(|| {
            let mut reader = MemoryReader::new(black_box(&bytes));
            let h = Header::deserialize(&mut reader).expect("deserialize header");
            black_box(h);
        });
    });
}

/// Benchmark block header serialization + deserialization roundtrip.
fn bench_header_roundtrip(c: &mut Criterion) {
    let header = make_sample_header();

    c.bench_function("header_roundtrip", |b| {
        b.iter(|| {
            let mut writer = BinaryWriter::new();
            header.serialize(&mut writer).expect("serialize");
            let bytes = writer.into_bytes();
            let mut reader = MemoryReader::new(&bytes);
            let h = Header::deserialize(&mut reader).expect("deserialize");
            black_box(h);
        });
    });
}

/// Benchmark block header hash computation.
fn bench_header_hash(c: &mut Criterion) {
    let header = make_sample_header();

    c.bench_function("header_hash", |b| {
        b.iter(|| {
            // Clear cached hash to force recomputation each iteration.
            let h = header.clone();
            black_box(h.hash());
        });
    });
}

/// Benchmark transaction hash computation.
fn bench_transaction_hash(c: &mut Criterion) {
    let tx = Transaction::new();

    c.bench_function("transaction_hash", |b| {
        b.iter(|| {
            let t = tx.clone();
            black_box(t.hash());
        });
    });
}

/// Benchmark transaction serialization.
fn bench_transaction_serialize(c: &mut Criterion) {
    let tx = Transaction::new();

    c.bench_function("transaction_serialize", |b| {
        b.iter(|| {
            let mut writer = BinaryWriter::new();
            tx.serialize(&mut writer).expect("serialize tx");
            black_box(writer.into_bytes());
        });
    });
}

fn main() {
    let mut criterion = Criterion::default().configure_from_args();
    bench_header_serialize(&mut criterion);
    bench_header_deserialize(&mut criterion);
    bench_header_roundtrip(&mut criterion);
    bench_header_hash(&mut criterion);
    bench_transaction_hash(&mut criterion);
    bench_transaction_serialize(&mut criterion);
    criterion.final_summary();
}
