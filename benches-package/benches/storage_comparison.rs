//! Head-to-head Criterion benchmark suite comparing `RocksDBStoreProvider`
//! against the hybrid tiered `MdbxStoreProvider` (`MDBX` + `StaticFileStore`).

mod common;

use common::{bench_chain_state, bench_runtime, empty_block};
use criterion::{BenchmarkId, Criterion, Throughput, black_box};
use neo_native_contracts::native::NativeHelpers;
use neo_native_contracts::{GasToken, NativeContract};
use neo_primitives::{CallFlags, UInt160, UInt256, WitnessScope};
use neo_protocol::ProtocolSettings;
use neo_protocol::execution::Block as ExecutionBlock;
use neo_protocol::payloads::{Signer, transaction::Transaction};
use neo_protocol::witness::Witness;
use neo_storage::persistence::providers::rocksdb::BatchCommitConfig;
use neo_storage::persistence::providers::{
    MdbxConfig, MdbxStoreProvider, MdbxSyncProfile, RocksDBStoreProvider,
};
use neo_storage::persistence::read_only_store::ReadOnlyStore;
use neo_storage::persistence::seek_direction::SeekDirection;
use neo_storage::persistence::storage::StorageConfig;
use neo_storage::persistence::store_provider::StoreProvider;
use neo_storage::types::StorageKey;
use neo_system::NeoSystem;
use neo_system::state_service::{StateServiceSettings, UnhandledExceptionPolicy};
use neo_vm::{OpCode, ScriptBuilder};
use std::path::Path;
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

fn mdbx_provider(dir: &tempfile::TempDir, sync_profile: MdbxSyncProfile) -> Arc<dyn StoreProvider> {
    Arc::new(MdbxStoreProvider::new(
        MdbxConfig::from_storage_config(StorageConfig {
            path: dir.path().to_path_buf(),
            ..StorageConfig::default()
        })
        .with_sync_profile(sync_profile),
    ))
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

fn next_empty_blocks(
    count: usize,
    height: &mut u32,
    prev_hash: &mut UInt256,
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

fn dir_size_bytes(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            total = total.saturating_add(dir_size_bytes(&p));
        } else if let Ok(meta) = entry.metadata() {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

fn bench_sync_comparison(c: &mut Criterion) {
    let runtime = bench_runtime();
    let _guard = runtime.enter();
    let settings = ProtocolSettings::testnet();
    let state_settings = full_state_service_settings(&settings);

    // 1. 64 empty blocks — single durable
    {
        let mut group = c.benchmark_group("sync_64_empty_single_durable");
        group.throughput(Throughput::Elements(64));

        for (name, provider_fn) in [
            (
                "rocksdb",
                Box::new(|d: &tempfile::TempDir| rocksdb_provider(d, BatchCommitConfig::durable()))
                    as Box<dyn Fn(&tempfile::TempDir) -> Arc<dyn StoreProvider>>,
            ),
            (
                "mdbx_hybrid",
                Box::new(|d: &tempfile::TempDir| mdbx_provider(d, MdbxSyncProfile::Durable)),
            ),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let system = NeoSystem::new(settings.clone(), Some(provider_fn(&dir)), None)
                .expect("neo system");
            let (mut height, mut prev_hash, mut timestamp) = bench_chain_state(&system);
            group.bench_function(BenchmarkId::from_parameter(name), |b| {
                b.iter(|| {
                    for block in next_empty_blocks(64, &mut height, &mut prev_hash, &mut timestamp)
                    {
                        system.persist_block(block).expect("persist block");
                    }
                    black_box(());
                });
            });
        }
        group.finish();
    }

    // 2. 64 empty blocks — batch durable
    {
        let mut group = c.benchmark_group("sync_64_empty_batch_durable");
        group.throughput(Throughput::Elements(64));

        for (name, use_mdbx) in [("rocksdb", false), ("mdbx_hybrid", true)] {
            let dir = tempfile::tempdir().expect("tempdir");
            let provider = if use_mdbx {
                mdbx_provider(&dir, MdbxSyncProfile::Durable)
            } else {
                rocksdb_provider(&dir, BatchCommitConfig::durable())
            };
            let system = NeoSystem::new(settings.clone(), Some(provider), None).expect("system");
            let (mut height, mut prev_hash, mut timestamp) = bench_chain_state(&system);
            group.bench_function(BenchmarkId::from_parameter(name), |b| {
                b.iter(|| {
                    let batch = next_empty_blocks(64, &mut height, &mut prev_hash, &mut timestamp);
                    system.persist_block_batch(batch).expect("persist batch");
                    black_box(());
                });
            });
        }
        group.finish();
    }

    // 3. 256 empty blocks — batch catch_up
    {
        let mut group = c.benchmark_group("sync_256_empty_batch_catch_up");
        group.throughput(Throughput::Elements(256));

        for (name, use_mdbx) in [("rocksdb", false), ("mdbx_hybrid", true)] {
            let dir = tempfile::tempdir().expect("tempdir");
            let provider = if use_mdbx {
                mdbx_provider(&dir, MdbxSyncProfile::CatchUp)
            } else {
                rocksdb_provider(&dir, BatchCommitConfig::catch_up())
            };
            let system = NeoSystem::new(settings.clone(), Some(provider), None).expect("system");
            let (mut height, mut prev_hash, mut timestamp) = bench_chain_state(&system);
            group.bench_function(BenchmarkId::from_parameter(name), |b| {
                b.iter(|| {
                    let batch = next_empty_blocks(256, &mut height, &mut prev_hash, &mut timestamp);
                    system.persist_block_batch(batch).expect("persist batch");
                    black_box(());
                });
            });
        }
        group.finish();
    }

    // 4. 512 empty blocks — batch fast_sync
    {
        let mut group = c.benchmark_group("sync_512_empty_batch_fast_sync");
        group.throughput(Throughput::Elements(512));

        for (name, use_mdbx) in [("rocksdb", false), ("mdbx_hybrid", true)] {
            let dir = tempfile::tempdir().expect("tempdir");
            let provider = if use_mdbx {
                mdbx_provider(&dir, MdbxSyncProfile::FastSync)
            } else {
                rocksdb_provider(&dir, BatchCommitConfig::high_throughput())
            };
            let system = NeoSystem::new(settings.clone(), Some(provider), None).expect("system");
            let (mut height, mut prev_hash, mut timestamp) = bench_chain_state(&system);
            group.bench_function(BenchmarkId::from_parameter(name), |b| {
                b.iter(|| {
                    let batch = next_empty_blocks(512, &mut height, &mut prev_hash, &mut timestamp);
                    system.persist_block_batch(batch).expect("persist batch");
                    black_box(());
                });
            });
        }
        group.finish();
    }

    // 5. 64 empty blocks + full-state MPT StateService (batch durable)
    {
        let mut group = c.benchmark_group("sync_64_empty_state_service_batch");
        group.throughput(Throughput::Elements(64));

        for (name, use_mdbx) in [("rocksdb", false), ("mdbx_hybrid", true)] {
            let dir = tempfile::tempdir().expect("tempdir");
            let provider = if use_mdbx {
                mdbx_provider(&dir, MdbxSyncProfile::Durable)
            } else {
                rocksdb_provider(&dir, BatchCommitConfig::durable())
            };
            let system = NeoSystem::new_with_state_service(
                settings.clone(),
                Some(provider),
                None,
                Some(state_settings.clone()),
            )
            .expect("system with state service");
            let (mut height, mut prev_hash, mut timestamp) = bench_chain_state(&system);
            group.bench_function(BenchmarkId::from_parameter(name), |b| {
                b.iter(|| {
                    let batch = next_empty_blocks(64, &mut height, &mut prev_hash, &mut timestamp);
                    system.persist_block_batch(batch).expect("persist batch");
                    black_box(());
                });
            });
        }
        group.finish();
    }

    // 6. 32 GAS transfer blocks — batch durable
    {
        let mut group = c.benchmark_group("sync_32_transfer_blocks_batch_durable");
        group.throughput(Throughput::Elements(32));
        let bft = NativeHelpers::get_bft_address(&settings.standby_validators());
        let recipient = UInt160::from_bytes(&[0x77; 20]).unwrap();
        let gas_hash = GasToken::new().hash();

        for (name, use_mdbx) in [("rocksdb", false), ("mdbx_hybrid", true)] {
            let dir = tempfile::tempdir().expect("tempdir");
            let provider = if use_mdbx {
                mdbx_provider(&dir, MdbxSyncProfile::Durable)
            } else {
                rocksdb_provider(&dir, BatchCommitConfig::durable())
            };
            let system = NeoSystem::new(settings.clone(), Some(provider), None).expect("system");
            let (mut height, mut prev_hash, mut timestamp) = bench_chain_state(&system);
            let mut nonce = 1u32;

            group.bench_function(BenchmarkId::from_parameter(name), |b| {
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
                    system.persist_block_batch(batch).expect("persist batch");
                    black_box(());
                });
            });
        }
        group.finish();
    }
}

fn bench_raw_storage_comparison(c: &mut Criterion) {
    const HOT_KEYS: usize = 10_000;
    const COLD_BLOBS: usize = 1_000;

    let hot_keys: Vec<StorageKey> = (0..HOT_KEYS as u32)
        .map(|i| {
            let mut suffix = vec![0x20u8];
            suffix.extend_from_slice(&i.to_be_bytes());
            suffix.extend_from_slice(&[0xAA; 16]);
            StorageKey::new(1, suffix)
        })
        .collect();
    let hot_val = vec![0x5Au8; 64];

    // Ledger block keys (contract_id = -4, PREFIX_BLOCK = 0x05, 32B hash) with 4 KiB payloads
    let cold_keys: Vec<StorageKey> = (0..COLD_BLOBS as u32)
        .map(|i| {
            let mut key = vec![0x05u8; 33];
            key[1..5].copy_from_slice(&i.to_be_bytes());
            StorageKey::new(-4, key)
        })
        .collect();
    let cold_val = vec![0x3Cu8; 4096];

    let rocks_dir = tempfile::tempdir().expect("rocks raw dir");
    let mdbx_dir = tempfile::tempdir().expect("mdbx raw dir");

    let rocks_prov = rocksdb_provider(&rocks_dir, BatchCommitConfig::durable());
    let mdbx_prov = mdbx_provider(&mdbx_dir, MdbxSyncProfile::Durable);
    let rocks_store = rocks_prov.get_store("").expect("rocks store");
    let mdbx_store = mdbx_prov.get_store("").expect("mdbx store");

    // Seed both stores identically
    {
        for store in [&rocks_store, &mdbx_store] {
            let mut entries: Vec<(&StorageKey, Option<&[u8]>)> =
                Vec::with_capacity(HOT_KEYS + COLD_BLOBS);
            for k in &hot_keys {
                entries.push((k, Some(hot_val.as_slice())));
            }
            for k in &cold_keys {
                entries.push((k, Some(cold_val.as_slice())));
            }
            store
                .commit_tracked_entries(&mut entries, None)
                .expect("supported")
                .expect("seed");
            store.try_flush_durable().expect("flush durable");
        }
        rocks_store.compact_all();
    }

    println!(
        "\n[storage_comparison] Seeded footprint ({} hot 64B + {} cold 4KiB): RocksDB={} bytes, Hybrid MDBX={} bytes\n",
        HOT_KEYS,
        COLD_BLOBS,
        dir_size_bytes(rocks_dir.path()),
        dir_size_bytes(mdbx_dir.path())
    );

    // 1. 1,000 hot point reads
    {
        let mut group = c.benchmark_group("raw_point_read_hot_1000");
        group.throughput(Throughput::Elements(1000));
        let query_keys: Vec<Vec<u8>> = (0..1000)
            .map(|i| hot_keys[(i * 7919) % HOT_KEYS].to_array())
            .collect();
        for (name, store) in [("rocksdb", &rocks_store), ("mdbx_hybrid", &mdbx_store)] {
            let snap = store.snapshot();
            group.bench_function(BenchmarkId::from_parameter(name), |b| {
                b.iter(|| {
                    for key in &query_keys {
                        black_box(snap.try_get_bytes(key).expect("hit"));
                    }
                });
            });
        }
        group.finish();
    }

    // 2. 256 hot multi-get batch
    {
        let mut group = c.benchmark_group("raw_multi_get_hot_256");
        group.throughput(Throughput::Elements(256));
        let batch_owned: Vec<Vec<u8>> = (0..256)
            .map(|i| hot_keys[(i * 37) % HOT_KEYS].to_array())
            .collect();
        let batch_refs: Vec<&[u8]> = batch_owned.iter().map(Vec::as_slice).collect();
        for (name, store) in [("rocksdb", &rocks_store), ("mdbx_hybrid", &mdbx_store)] {
            let snap = store.snapshot();
            group.bench_function(BenchmarkId::from_parameter(name), |b| {
                b.iter(|| {
                    black_box(snap.try_multi_get_bytes(&batch_refs));
                });
            });
        }
        group.finish();
    }

    // 3. 256 cold 4 KiB block reads
    {
        let mut group = c.benchmark_group("raw_point_read_cold_4kb_256");
        group.throughput(Throughput::Elements(256));
        let query_keys: Vec<Vec<u8>> = (0..256)
            .map(|i| cold_keys[(i * 31) % COLD_BLOBS].to_array())
            .collect();
        for (name, store) in [("rocksdb", &rocks_store), ("mdbx_hybrid", &mdbx_store)] {
            let snap = store.snapshot();
            group.bench_function(BenchmarkId::from_parameter(name), |b| {
                b.iter(|| {
                    for key in &query_keys {
                        black_box(snap.try_get_bytes(key).expect("cold hit"));
                    }
                });
            });
        }
        group.finish();
    }

    // 4. Prefix scan forward & backward (500 items)
    {
        let prefix = StorageKey::new(1, vec![0x20u8]).to_array();
        let mut group_fwd = c.benchmark_group("raw_prefix_scan_forward_500");
        group_fwd.throughput(Throughput::Elements(500));
        for (name, store) in [("rocksdb", &rocks_store), ("mdbx_hybrid", &mdbx_store)] {
            let snap = store.snapshot();
            group_fwd.bench_function(BenchmarkId::from_parameter(name), |b| {
                b.iter(|| {
                    let rows: Vec<_> = snap
                        .find(Some(&prefix), SeekDirection::Forward)
                        .take(500)
                        .collect();
                    black_box(rows);
                });
            });
        }
        group_fwd.finish();

        let mut group_bwd = c.benchmark_group("raw_prefix_scan_backward_500");
        group_bwd.throughput(Throughput::Elements(500));
        for (name, store) in [("rocksdb", &rocks_store), ("mdbx_hybrid", &mdbx_store)] {
            let snap = store.snapshot();
            group_bwd.bench_function(BenchmarkId::from_parameter(name), |b| {
                b.iter(|| {
                    let rows: Vec<_> = snap
                        .find(Some(&prefix), SeekDirection::Backward)
                        .take(500)
                        .collect();
                    black_box(rows);
                });
            });
        }
        group_bwd.finish();
    }

    // 5. seek_limited 64 rows
    {
        let prefix = StorageKey::new(1, vec![0x20u8]);
        let start = hot_keys[4_000].clone();
        let mut group = c.benchmark_group("raw_seek_limited_64");
        group.throughput(Throughput::Elements(64));
        for (name, store) in [("rocksdb", &rocks_store), ("mdbx_hybrid", &mdbx_store)] {
            group.bench_function(BenchmarkId::from_parameter(name), |b| {
                b.iter(|| {
                    black_box(ReadOnlyStore::seek_limited(
                        store.as_ref(),
                        Some(&prefix),
                        Some(&start),
                        SeekDirection::Forward,
                        64,
                    ));
                });
            });
        }
        group.finish();
    }

    // 6. Durable mixed batch write (200 hot 64B + 10 cold 4 KiB blocks)
    {
        let mut group = c.benchmark_group("raw_write_batch_mixed_durable");
        group.throughput(Throughput::Elements(210));
        let mut seq = 1_000_000u32;
        for (name, store) in [("rocksdb", &rocks_store), ("mdbx_hybrid", &mdbx_store)] {
            group.bench_function(BenchmarkId::from_parameter(name), |b| {
                b.iter(|| {
                    seq = seq.wrapping_add(1);
                    let mut snap = store.snapshot();
                    let snap_mut = Arc::get_mut(&mut snap).expect("exclusive");
                    for i in 0..200usize {
                        let k = hot_keys[(i + seq as usize) % HOT_KEYS].to_array();
                        snap_mut.put(k, hot_val.clone()).expect("put hot");
                    }
                    for i in 0..10u32 {
                        let mut key = vec![0x05u8; 33];
                        key[1..5].copy_from_slice(&(seq + i).to_be_bytes());
                        let k = StorageKey::new(-4, key).to_array();
                        snap_mut.put(k, cold_val.clone()).expect("put cold");
                    }
                    snap_mut.try_commit_durable().expect("commit durable");
                    black_box(());
                });
            });
        }
        group.finish();
    }
}

fn main() {
    let mut criterion = Criterion::default().configure_from_args();
    bench_sync_comparison(&mut criterion);
    bench_raw_storage_comparison(&mut criterion);
    criterion.final_summary();
}
