//! End-to-end persistent `MDBX + StaticFiles + PathTrie` batch persistence benchmarks.
//!
//! Replaces the retired `rocksdb_persistence` benchmark suite now that
//! `MDBX + StaticFiles` is the sole persistent storage backend.

#![allow(missing_docs)]

mod common;

use common::{bench_chain_state, bench_runtime, empty_block};
use criterion::{Criterion, black_box};
use neo_execution::native::NativeHelpers;
use neo_execution::{GasToken, NativeContract};
use neo_primitives::{CallFlags, UInt160, WitnessScope};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Signer;
use neo_protocol::payloads::transaction::Transaction;
use neo_protocol::witness::Witness;
use neo_storage::persistence::StoreProvider;
use neo_storage::persistence::providers::mdbx::{
    MdbxConfig, MdbxStoreProvider, MdbxSyncProfile, TieringPolicy,
};
use neo_storage::persistence::storage::StorageConfig;
use neo_system::state_service::{StateServiceSettings, UnhandledExceptionPolicy};
use neo_system::{ExecutionMode, NeoSystem};
use neo_vm::{OpCode, ScriptBuilder};
use std::sync::Arc;
use std::time::Duration;

fn transfer_tx(
    nonce: u32,
    valid_until: u32,
    contract: UInt160,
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
    builder.emit_push(&contract.to_bytes());
    builder
        .emit_syscall("System.Contract.Call")
        .expect("syscall");
    builder.emit_opcode(OpCode::ASSERT);

    let mut tx = Transaction::new();
    tx.set_nonce(nonce);
    tx.set_system_fee(10_000_000);
    tx.set_network_fee(0);
    tx.set_valid_until_block(valid_until);
    tx.set_signers(vec![Signer::new(from, WitnessScope::CALLED_BY_ENTRY)]);
    tx.set_witnesses(vec![Witness::new()]);
    tx.set_script(builder.to_array());
    tx
}

fn open_mdbx_provider(path: &std::path::Path, profile: MdbxSyncProfile) -> Arc<dyn StoreProvider> {
    let cfg = MdbxConfig::from_storage_config(StorageConfig {
        path: path.to_path_buf(),
        read_only: false,
        ..Default::default()
    })
    .with_sync_profile(profile)
    .with_tiering(TieringPolicy::ColdLedgerOnly {
        cold_ledger_min_bytes: 512,
    });
    Arc::new(MdbxStoreProvider::new(cfg))
}

fn bench_mdbx_256_empty_blocks_batch(c: &mut Criterion) {
    for (label, profile) in [
        ("catch_up", MdbxSyncProfile::CatchUp),
        ("fast_sync", MdbxSyncProfile::FastSync),
    ] {
        let runtime = bench_runtime();
        let _guard = runtime.enter();
        let dir = tempfile::tempdir().expect("tempdir");
        let provider = open_mdbx_provider(dir.path(), profile);
        let system = NeoSystem::new(
            ProtocolSettings::testnet(),
            Some(provider),
            Some(dir.path().to_string_lossy().into_owned()),
        )
        .expect("neo system");
        let (mut height, mut prev_hash, mut timestamp) = bench_chain_state(&system);

        let mut group = c.benchmark_group("mdbx_empty_batch");
        group.sample_size(20);
        group.measurement_time(Duration::from_secs(3));
        group.bench_function(
            format!("mdbx_persist_256_empty_blocks_batch_{label}"),
            |b| {
                b.iter(|| {
                    let mut batch = Vec::with_capacity(256);
                    for _ in 0..256 {
                        height = height.saturating_add(1);
                        timestamp = timestamp.saturating_add(15_000);
                        let block = empty_block(height, prev_hash, timestamp);
                        prev_hash = block.hash();
                        batch.push(block);
                    }
                    system.persist_block_batch(batch).expect("persist batch");
                    black_box(());
                });
            },
        );
        group.finish();
    }
}

fn bench_mdbx_32_transfer_blocks_batch(c: &mut Criterion) {
    let gas_hash = GasToken::new().hash();
    for (label, profile, block_stm) in [
        ("catch_up_serial", MdbxSyncProfile::CatchUp, false),
        ("fast_sync_serial", MdbxSyncProfile::FastSync, false),
        ("fast_sync_block_stm", MdbxSyncProfile::FastSync, true),
    ] {
        let runtime = bench_runtime();
        let _guard = runtime.enter();
        let dir = tempfile::tempdir().expect("tempdir");
        let provider = open_mdbx_provider(dir.path(), profile);
        let settings = ProtocolSettings::testnet();
        let sender = NativeHelpers::get_bft_address(&settings.standby_validators());
        let recipient = UInt160::from_bytes(&[0x55; 20]).expect("recipient");
        let system = NeoSystem::new(
            settings,
            Some(provider),
            Some(dir.path().to_string_lossy().into_owned()),
        )
        .expect("neo system");
        system.set_execution_mode(ExecutionMode::Auto);
        system.set_block_stm_execution(block_stm);
        let (mut height, mut prev_hash, mut timestamp) = bench_chain_state(&system);
        let mut nonce = 1u32;

        let mut group = c.benchmark_group("mdbx_transfer_batch");
        group.sample_size(20);
        group.measurement_time(Duration::from_secs(3));
        group.bench_function(
            format!("mdbx_persist_32_transfer_blocks_batch_{label}"),
            |b| {
                b.iter(|| {
                    let mut batch = Vec::with_capacity(32);
                    for _ in 0..32 {
                        height = height.saturating_add(1);
                        timestamp = timestamp.saturating_add(15_000);
                        nonce = nonce.wrapping_add(1);
                        let mut block = empty_block(height, prev_hash, timestamp);
                        block.transactions = vec![transfer_tx(
                            nonce,
                            height.saturating_add(1_000),
                            gas_hash,
                            sender,
                            recipient,
                            1,
                        )];
                        block.rebuild_merkle_root();
                        prev_hash = block.hash();
                        batch.push(block);
                    }
                    system.persist_block_batch(batch).expect("persist batch");
                    black_box(());
                });
            },
        );
        group.finish();
    }
}

fn bench_mdbx_256_empty_blocks_path_trie_state_service(c: &mut Criterion) {
    let runtime = bench_runtime();
    let _guard = runtime.enter();
    let dir = tempfile::tempdir().expect("tempdir");
    let provider = open_mdbx_provider(dir.path(), MdbxSyncProfile::FastSync);
    let settings = ProtocolSettings::testnet();
    let state_settings = StateServiceSettings {
        full_state: false,
        path: dir.path().join("state").to_string_lossy().into_owned(),
        network: settings.network,
        auto_verify: false,
        max_find_result_items: 100,
        exception_policy: UnhandledExceptionPolicy::StopPlugin,
    };
    let system = NeoSystem::new_with_state_service(
        settings,
        Some(provider),
        Some(dir.path().to_string_lossy().into_owned()),
        Some(state_settings),
    )
    .expect("neo system");
    let (mut height, mut prev_hash, mut timestamp) = bench_chain_state(&system);

    let mut group = c.benchmark_group("mdbx_state_service_batch");
    group.sample_size(15);
    group.measurement_time(Duration::from_secs(3));
    group.bench_function(
        "mdbx_persist_256_empty_blocks_path_trie_state_service_batch",
        |b| {
            b.iter(|| {
                let mut batch = Vec::with_capacity(256);
                for _ in 0..256 {
                    height = height.saturating_add(1);
                    timestamp = timestamp.saturating_add(15_000);
                    let block = empty_block(height, prev_hash, timestamp);
                    prev_hash = block.hash();
                    batch.push(block);
                }
                system
                    .persist_block_batch(batch)
                    .expect("persist state batch");
                black_box(());
            });
        },
    );
    group.finish();
}

criterion::criterion_group!(
    benches,
    bench_mdbx_256_empty_blocks_batch,
    bench_mdbx_32_transfer_blocks_batch,
    bench_mdbx_256_empty_blocks_path_trie_state_service,
);
criterion::criterion_main!(benches);
