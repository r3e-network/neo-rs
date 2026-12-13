//! RocksDB production-path empty-block persistence benchmark.
//!
//! Requires `--features rocksdb`. Measures `NeoSystem::persist_block` with the
//! durable RocksDB provider (WAL + write batch), including native OnPersist,
//! ledger updates, and commit.

mod common;

use common::{bench_chain_state, bench_runtime, empty_block};
use criterion::{Criterion, black_box};
use neo_protocol::ProtocolSettings;
use neo_protocol::execution::Block as ExecutionBlock;
use neo_storage::persistence::providers::RocksDBStoreProvider;
use neo_storage::persistence::storage::StorageConfig;
use neo_storage::persistence::store_provider::StoreProvider;
use neo_system::NeoSystem;
use std::sync::Arc;

fn bench_rocksdb_persist_empty_block(c: &mut Criterion) {
    let runtime = bench_runtime();
    let _guard = runtime.enter();

    let dir = tempfile::tempdir().expect("tempdir");
    let provider: Arc<dyn StoreProvider> = Arc::new(RocksDBStoreProvider::new(StorageConfig {
        path: dir.path().to_path_buf(),
        ..StorageConfig::default()
    }));
    let system = NeoSystem::new(ProtocolSettings::testnet(), Some(provider), None)
        .expect("neo system with rocksdb");

    let (mut height, mut prev_hash, mut timestamp) = bench_chain_state(&system);

    c.bench_function("rocksdb_persist_empty_block", |b| {
        b.iter(|| {
            height = height.saturating_add(1);
            timestamp = timestamp.saturating_add(15_000);
            let mut block = empty_block(height, prev_hash, timestamp);
            prev_hash = block.hash();
            // `NeoSystem::persist_block` consumes the execution representation.
            system
                .persist_block(ExecutionBlock::from(&block))
                .expect("persist block");
            black_box(());
        });
    });
}

fn main() {
    let mut criterion = Criterion::default().configure_from_args();
    bench_rocksdb_persist_empty_block(&mut criterion);
    criterion.final_summary();
}
