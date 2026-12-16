//! RocksDB production-path block synchronization and persistence benchmarks.
//!
//! Requires `--features rocksdb`. Measures single-block vs group-commit batch
//! sync throughput across durable and catch-up WAL profiles, with and without
//! full-state MPT `StateService`, and compares serial vs parallel Block-STM.

mod common;

use common::{bench_chain_state, bench_runtime, empty_block};
use criterion::{Criterion, black_box};
use neo_native_contracts::native::NativeHelpers;
use neo_native_contracts::{GasToken, NativeContract};
use neo_primitives::{CallFlags, UInt160, WitnessScope};
use neo_protocol::ProtocolSettings;
use neo_protocol::execution::Block as ExecutionBlock;
use neo_protocol::payloads::{Signer, transaction::Transaction};
use neo_protocol::witness::Witness;
use neo_storage::persistence::providers::RocksDBStoreProvider;
use neo_storage::persistence::providers::rocksdb::BatchCommitConfig;
use neo_storage::persistence::storage::StorageConfig;
use neo_storage::persistence::store_provider::StoreProvider;
use neo_system::state_service::{StateServiceSettings, UnhandledExceptionPolicy};
use neo_system::{ExecutionMode, NeoSystem};
use neo_vm::{OpCode, ScriptBuilder};
use std::sync::Arc;

fn rocksdb_provider(dir: &tempfile::TempDir, config: BatchCommitConfig) -> Arc<dyn StoreProvider> {
    Arc::new(
        RocksDBStoreProvider::new(StorageConfig {
            path: dir.path().to_path_buf(),
            ..StorageConfig::default()
        })
        .with_batch_config(config),
    )
}

fn full_state_service_settings(settings: &ProtocolSettings) -> StateServiceSettings {
    StateServiceSettings {
        full_state: true,
        path: String::new(),
        network: settings.network,
        auto_verify: false,
        max_find_result_items: 100,
        exception_policy: UnhandledExceptionPolicy::StopPlugin,
    }
}

fn gas_transfer_tx(
    nonce: u32,
    height: u32,
    gas_hash: UInt160,
    from: UInt160,
    to: UInt160,
    amount: i64,
) -> Transaction {
    let mut builder = ScriptBuilder::new();
    builder.emit_opcode(OpCode::PUSHNULL);
    builder.emit_push_int(amount);
    builder.emit_push(&to.to_bytes());
    builder.emit_push(&from.to_bytes());
    builder.emit_push_int(4);
    builder.emit_opcode(OpCode::PACK);
    builder.emit_push_int(CallFlags::ALL.bits() as i64);
    builder.emit_push(b"transfer");
    builder.emit_push(&gas_hash.to_bytes());
    builder
        .emit_syscall("System.Contract.Call")
        .expect("syscall");
    builder.emit_opcode(OpCode::ASSERT);

    let mut tx = Transaction::new();
    tx.set_nonce(nonce);
    tx.set_system_fee(50_000_000);
    tx.set_network_fee(0);
    tx.set_valid_until_block(height.saturating_add(1_000));
    tx.set_signers(vec![Signer::new(from, WitnessScope::CALLED_BY_ENTRY)]);
    tx.set_witnesses(vec![Witness::new()]);
    tx.set_script(builder.to_array());
    tx
}

fn next_empty_blocks(
    count: usize,
    height: &mut u32,
    prev_hash: &mut neo_primitives::UInt256,
    timestamp: &mut u64,
) -> Vec<ExecutionBlock> {
    let mut batch = Vec::with_capacity(count);
    for _ in 0..count {
        *height = height.saturating_add(1);
        *timestamp = timestamp.saturating_add(15_000);
        let block = empty_block(*height, *prev_hash, *timestamp);
        *prev_hash = block.hash();
        batch.push(ExecutionBlock::from(&block));
    }
    batch
}

fn bench_rocksdb_persist_empty_block(c: &mut Criterion) {
    let runtime = bench_runtime();
    let _guard = runtime.enter();

    let dir = tempfile::tempdir().expect("tempdir");
    let system = NeoSystem::new(
        ProtocolSettings::testnet(),
        Some(rocksdb_provider(&dir, BatchCommitConfig::durable())),
        None,
    )
    .expect("neo system with rocksdb");
    let (mut height, mut prev_hash, mut timestamp) = bench_chain_state(&system);

    c.bench_function("rocksdb_persist_empty_block", |b| {
        b.iter(|| {
            height = height.saturating_add(1);
            timestamp = timestamp.saturating_add(15_000);
            let block = empty_block(height, prev_hash, timestamp);
            prev_hash = block.hash();
            system
                .persist_block(ExecutionBlock::from(&block))
                .expect("persist block");
            black_box(());
        });
    });
}

fn bench_rocksdb_persist_empty_batches(c: &mut Criterion) {
    let runtime = bench_runtime();
    let _guard = runtime.enter();

    {
        let dir = tempfile::tempdir().expect("tempdir");
        let system = NeoSystem::new(
            ProtocolSettings::testnet(),
            Some(rocksdb_provider(&dir, BatchCommitConfig::durable())),
            None,
        )
        .expect("neo system with rocksdb");
        let (mut height, mut prev_hash, mut timestamp) = bench_chain_state(&system);

        c.bench_function("rocksdb_persist_64_empty_blocks_single", |b| {
            b.iter(|| {
                for block in next_empty_blocks(64, &mut height, &mut prev_hash, &mut timestamp) {
                    system.persist_block(block).expect("persist block");
                }
                black_box(());
            });
        });
    }

    {
        let dir = tempfile::tempdir().expect("tempdir");
        let system = NeoSystem::new(
            ProtocolSettings::testnet(),
            Some(rocksdb_provider(&dir, BatchCommitConfig::durable())),
            None,
        )
        .expect("neo system with rocksdb");
        let (mut height, mut prev_hash, mut timestamp) = bench_chain_state(&system);

        c.bench_function("rocksdb_persist_64_empty_blocks_batch", |b| {
            b.iter(|| {
                let batch = next_empty_blocks(64, &mut height, &mut prev_hash, &mut timestamp);
                system.persist_block_batch(batch).expect("persist batch");
                black_box(());
            });
        });
    }

    {
        let dir = tempfile::tempdir().expect("tempdir");
        let system = NeoSystem::new(
            ProtocolSettings::testnet(),
            Some(rocksdb_provider(&dir, BatchCommitConfig::durable())),
            None,
        )
        .expect("neo system with rocksdb");
        let (mut height, mut prev_hash, mut timestamp) = bench_chain_state(&system);

        c.bench_function("rocksdb_persist_256_empty_blocks_batch", |b| {
            b.iter(|| {
                let batch = next_empty_blocks(256, &mut height, &mut prev_hash, &mut timestamp);
                system.persist_block_batch(batch).expect("persist batch");
                black_box(());
            });
        });
    }

    {
        let dir = tempfile::tempdir().expect("tempdir");
        let system = NeoSystem::new(
            ProtocolSettings::testnet(),
            Some(rocksdb_provider(&dir, BatchCommitConfig::catch_up())),
            None,
        )
        .expect("neo system with rocksdb catch_up");
        let (mut height, mut prev_hash, mut timestamp) = bench_chain_state(&system);

        c.bench_function("rocksdb_persist_256_empty_blocks_batch_catch_up", |b| {
            b.iter(|| {
                let batch = next_empty_blocks(256, &mut height, &mut prev_hash, &mut timestamp);
                system.persist_block_batch(batch).expect("persist batch");
                black_box(());
            });
        });
    }

    for (label, config) in [
        (
            "rocksdb_persist_512_empty_blocks_batch",
            BatchCommitConfig::durable(),
        ),
        (
            "rocksdb_persist_512_empty_blocks_batch_catch_up",
            BatchCommitConfig::catch_up(),
        ),
        (
            "rocksdb_persist_512_empty_blocks_batch_fast_sync",
            BatchCommitConfig::high_throughput(),
        ),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        let system = NeoSystem::new(
            ProtocolSettings::testnet(),
            Some(rocksdb_provider(&dir, config)),
            None,
        )
        .expect("neo system with rocksdb");
        let (mut height, mut prev_hash, mut timestamp) = bench_chain_state(&system);

        c.bench_function(label, |b| {
            b.iter(|| {
                let batch = next_empty_blocks(512, &mut height, &mut prev_hash, &mut timestamp);
                system.persist_block_batch(batch).expect("persist batch");
                black_box(());
            });
        });
    }
}

fn bench_rocksdb_state_service_empty_batches(c: &mut Criterion) {
    let runtime = bench_runtime();
    let _guard = runtime.enter();
    let settings = ProtocolSettings::testnet();
    let state_settings = full_state_service_settings(&settings);

    {
        let dir = tempfile::tempdir().expect("tempdir");
        let system = NeoSystem::new_with_state_service(
            settings.clone(),
            Some(rocksdb_provider(&dir, BatchCommitConfig::durable())),
            None,
            Some(state_settings.clone()),
        )
        .expect("neo system with rocksdb + state service");
        let (mut height, mut prev_hash, mut timestamp) = bench_chain_state(&system);

        c.bench_function(
            "rocksdb_persist_64_empty_blocks_state_service_single",
            |b| {
                b.iter(|| {
                    for block in next_empty_blocks(64, &mut height, &mut prev_hash, &mut timestamp)
                    {
                        system.persist_block(block).expect("persist block");
                    }
                    black_box(());
                });
            },
        );
    }

    {
        let dir = tempfile::tempdir().expect("tempdir");
        let system = NeoSystem::new_with_state_service(
            settings.clone(),
            Some(rocksdb_provider(&dir, BatchCommitConfig::durable())),
            None,
            Some(state_settings.clone()),
        )
        .expect("neo system with rocksdb + state service");
        let (mut height, mut prev_hash, mut timestamp) = bench_chain_state(&system);

        c.bench_function("rocksdb_persist_64_empty_blocks_state_service_batch", |b| {
            b.iter(|| {
                let batch = next_empty_blocks(64, &mut height, &mut prev_hash, &mut timestamp);
                system.persist_block_batch(batch).expect("persist batch");
                black_box(());
            });
        });
    }

    {
        let dir = tempfile::tempdir().expect("tempdir");
        let system = NeoSystem::new_with_state_service(
            settings,
            Some(rocksdb_provider(&dir, BatchCommitConfig::durable())),
            None,
            Some(state_settings),
        )
        .expect("neo system with rocksdb + state service");
        let (mut height, mut prev_hash, mut timestamp) = bench_chain_state(&system);

        c.bench_function(
            "rocksdb_persist_256_empty_blocks_state_service_batch",
            |b| {
                b.iter(|| {
                    let batch = next_empty_blocks(256, &mut height, &mut prev_hash, &mut timestamp);
                    system.persist_block_batch(batch).expect("persist batch");
                    black_box(());
                });
            },
        );
    }
}

fn bench_rocksdb_persist_32_transfer_blocks(c: &mut Criterion) {
    let runtime = bench_runtime();
    let _guard = runtime.enter();
    let settings = ProtocolSettings::testnet();
    let bft = NativeHelpers::get_bft_address(&settings.standby_validators());
    let recipient = UInt160::from_bytes(&[0x77; 20]).unwrap();
    let gas_hash = GasToken::new().hash();

    for (label, use_batch, mode) in [
        (
            "rocksdb_persist_32_transfer_blocks_single",
            false,
            ExecutionMode::Canonical,
        ),
        (
            "rocksdb_persist_32_transfer_blocks_batch",
            true,
            ExecutionMode::Canonical,
        ),
        (
            "rocksdb_persist_32_transfer_blocks_batch_auto",
            true,
            ExecutionMode::Auto,
        ),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        let system = NeoSystem::new(
            settings.clone(),
            Some(rocksdb_provider(&dir, BatchCommitConfig::durable())),
            None,
        )
        .expect("neo system with rocksdb");
        system.set_execution_mode(mode);
        let (mut height, mut prev_hash, mut timestamp) = bench_chain_state(&system);
        let mut nonce = 1u32;

        c.bench_function(label, |b| {
            b.iter(|| {
                let mut batch = Vec::with_capacity(32);
                for _ in 0..32 {
                    height = height.saturating_add(1);
                    timestamp = timestamp.saturating_add(15_000);
                    nonce = nonce.wrapping_add(1);
                    let mut block = empty_block(height, prev_hash, timestamp);
                    block.transactions =
                        vec![gas_transfer_tx(nonce, height, gas_hash, bft, recipient, 1)];
                    block.rebuild_merkle_root();
                    prev_hash = block.hash();
                    batch.push(ExecutionBlock::from(&block));
                }
                if use_batch {
                    system.persist_block_batch(batch).expect("persist batch");
                } else {
                    for block in batch {
                        system.persist_block(block).expect("persist block");
                    }
                }
                black_box(());
            });
        });
    }
}

fn bench_rocksdb_block_32_transfers(c: &mut Criterion) {
    let runtime = bench_runtime();
    let _guard = runtime.enter();
    let settings = ProtocolSettings::testnet();
    let bft = NativeHelpers::get_bft_address(&settings.standby_validators());
    let gas_hash = GasToken::new().hash();
    let senders: Vec<UInt160> = (0u8..32)
        .map(|i| UInt160::from_bytes(&[i.wrapping_add(10); 20]).unwrap())
        .collect();
    let recipients: Vec<UInt160> = (0u8..32)
        .map(|i| UInt160::from_bytes(&[i.wrapping_add(100); 20]).unwrap())
        .collect();

    for (label, parallel) in [
        ("rocksdb_persist_block_32_transfers/serial", false),
        ("rocksdb_persist_block_32_transfers/parallel", true),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        let system = NeoSystem::new(
            settings.clone(),
            Some(rocksdb_provider(&dir, BatchCommitConfig::durable())),
            None,
        )
        .expect("neo system with rocksdb");
        system.set_parallel_execution(parallel);
        let (mut height, mut prev_hash, mut timestamp) = bench_chain_state(&system);

        height = height.saturating_add(1);
        timestamp = timestamp.saturating_add(15_000);
        let mut setup = empty_block(height, prev_hash, timestamp);
        setup.transactions = senders
            .iter()
            .enumerate()
            .map(|(i, s)| {
                gas_transfer_tx(i as u32 + 1, height, gas_hash, bft, *s, 1_000_000_000_000)
            })
            .collect();
        setup.rebuild_merkle_root();
        prev_hash = setup.hash();
        system
            .persist_block(ExecutionBlock::from(&setup))
            .expect("seed 32 senders");

        let mut nonce = 100u32;
        c.bench_function(label, |b| {
            b.iter(|| {
                height = height.saturating_add(1);
                timestamp = timestamp.saturating_add(15_000);
                let mut block = empty_block(height, prev_hash, timestamp);
                block.transactions = senders
                    .iter()
                    .zip(&recipients)
                    .map(|(from, to)| {
                        nonce = nonce.wrapping_add(1);
                        gas_transfer_tx(nonce, height, gas_hash, *from, *to, 1)
                    })
                    .collect();
                block.rebuild_merkle_root();
                prev_hash = block.hash();
                system
                    .persist_block(ExecutionBlock::from(&block))
                    .expect("persist 32 transfers");
                black_box(());
            });
        });
    }
}

fn main() {
    let mut criterion = Criterion::default().configure_from_args();
    bench_rocksdb_persist_empty_block(&mut criterion);
    bench_rocksdb_persist_empty_batches(&mut criterion);
    bench_rocksdb_state_service_empty_batches(&mut criterion);
    bench_rocksdb_persist_32_transfer_blocks(&mut criterion);
    bench_rocksdb_block_32_transfers(&mut criterion);
    criterion.final_summary();
}
