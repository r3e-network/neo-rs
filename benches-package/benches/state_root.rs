//! Benchmark cryptographic hashing primitives (SHA-256, Hash256, Hash160).
//!
//! Scope note (review §4.3.5): despite the source file name, this suite does
//! NOT benchmark MPT state-root computation — no trie is involved. Results
//! must not be reported as state-root performance. MPT trie benchmarks live
//! in `mpt_state_root.rs`, which drives the trie with an in-memory snapshot
//! store for a stable, replayable baseline.

use criterion::{Criterion, black_box};
use neo_cryptography::Crypto;

/// Benchmark SHA-256 hashing with various input sizes.
fn bench_sha256(c: &mut Criterion) {
    let mut group = c.benchmark_group("sha256");

    for &size in &[32, 256, 1024, 4096, 65536] {
        let data = vec![0xABu8; size];
        group.bench_function(format!("{size}_bytes"), |b| {
            b.iter(|| {
                black_box(Crypto::sha256(black_box(&data)));
            });
        });
    }
    group.finish();
}

/// Benchmark Hash256 (double SHA-256) with various input sizes.
fn bench_hash256(c: &mut Criterion) {
    let mut group = c.benchmark_group("hash256");

    for &size in &[32, 256, 1024, 4096] {
        let data = vec![0xCDu8; size];
        group.bench_function(format!("{size}_bytes"), |b| {
            b.iter(|| {
                black_box(Crypto::hash256(black_box(&data)));
            });
        });
    }
    group.finish();
}

/// Benchmark Hash160 (SHA-256 + RIPEMD-160) with various input sizes.
fn bench_hash160(c: &mut Criterion) {
    let mut group = c.benchmark_group("hash160");

    for &size in &[32, 256, 1024, 4096] {
        let data = vec![0xEFu8; size];
        group.bench_function(format!("{size}_bytes"), |b| {
            b.iter(|| {
                black_box(Crypto::hash160(black_box(&data)));
            });
        });
    }
    group.finish();
}

// MPT trie insert/lookup benchmarks are covered by `mpt_state_root.rs`,
// which implements an in-memory `MptStoreSnapshot` for benchmarking.

fn main() {
    let mut criterion = Criterion::default().configure_from_args();
    bench_sha256(&mut criterion);
    bench_hash256(&mut criterion);
    bench_hash160(&mut criterion);
    criterion.final_summary();
}
