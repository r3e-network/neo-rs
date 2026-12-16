//! Deterministic serial versus parallel mempool preverification benchmarks.

mod common;

use common::{bench_chain_state, bench_runtime, empty_block};
use criterion::{BatchSize, Criterion, black_box};
use neo_mempool::{MemoryPool, TransactionRouter};
use neo_native_contracts::native::NativeHelpers;
use neo_native_contracts::{GasToken, NativeContract};
use neo_primitives::{CallFlags, VerifyResult, WitnessScope};
use neo_protocol::execution::Block as ExecutionBlock;
use neo_protocol::get_sign_data_vec;
use neo_protocol::payloads::{Signer, Transaction};
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_protocol::witness::Witness;
use neo_system::NeoSystem;
use neo_vm::{OpCode, ScriptBuilder};
use neo_wallets::KeyPair;

fn signed_transaction(settings: &ProtocolSettings, nonce: u32) -> Transaction {
    let mut private_key = [0x42u8; 32];
    private_key[0] = nonce as u8;
    private_key[1] = (nonce >> 8) as u8;
    let keypair = KeyPair::from_private_key(&private_key).expect("benchmark keypair");
    let mut transaction = Transaction::new();
    transaction.set_nonce(nonce);
    transaction.set_valid_until_block(1_000_000);
    transaction.set_script(vec![OpCode::PUSH1.byte()]);
    transaction.set_signers(vec![Signer::new(
        keypair.get_script_hash(),
        WitnessScope::CALLED_BY_ENTRY,
    )]);
    let sign_data = get_sign_data_vec(&transaction, settings.network).expect("signing data");
    let signature = keypair.sign(&sign_data).expect("benchmark signature");
    let mut invocation = Vec::with_capacity(signature.len() + 2);
    invocation.push(OpCode::PUSHDATA1.byte());
    invocation.push(signature.len() as u8);
    invocation.extend_from_slice(&signature);
    transaction.set_witnesses(vec![Witness::new_with_scripts(
        invocation,
        keypair.get_verification_script(),
    )]);
    transaction
}

fn assert_all_succeed(results: &[neo_mempool::PreverifyCompleted]) {
    assert_eq!(results.len(), 64);
    assert!(
        results
            .iter()
            .all(|completed| completed.result == VerifyResult::Succeed)
    );
}

fn bench_preverify_batch(c: &mut Criterion) {
    let settings = ProtocolSettings::default();
    let router = TransactionRouter::new(settings.clone());
    let transactions = (0..64)
        .map(|nonce| (signed_transaction(&settings, nonce), true))
        .collect::<Vec<_>>();
    let mut group = c.benchmark_group("mempool_preverify_64_signed_transactions");

    group.bench_function("serial", |b| {
        b.iter_batched(
            || transactions.clone(),
            |batch| {
                let results = batch
                    .into_iter()
                    .map(|(transaction, relay)| router.preverify(transaction, relay))
                    .collect::<Vec<_>>();
                assert_all_succeed(&results);
                black_box(results);
            },
            BatchSize::SmallInput,
        );
    });

    group.bench_function("parallel_ordered", |b| {
        b.iter_batched(
            || transactions.clone(),
            |batch| {
                let results = router.preverify_batch(batch);
                assert_all_succeed(&results);
                black_box(results);
            },
            BatchSize::SmallInput,
        );
    });

    group.finish();
}

fn signed_pool_transaction(
    settings: &ProtocolSettings,
    keypair: &KeyPair,
    nonce: u32,
    valid_until_block: u32,
) -> Transaction {
    let mut transaction = Transaction::new();
    transaction.set_nonce(nonce);
    transaction.set_network_fee(10_000_000);
    transaction.set_system_fee(0);
    transaction.set_valid_until_block(valid_until_block);
    transaction.set_script(vec![OpCode::PUSH1.byte()]);
    transaction.set_signers(vec![Signer::new(
        keypair.get_script_hash(),
        WitnessScope::CALLED_BY_ENTRY,
    )]);
    let sign_data = get_sign_data_vec(&transaction, settings.network).expect("signing data");
    let signature = keypair.sign(&sign_data).expect("benchmark signature");
    let mut invocation = Vec::with_capacity(signature.len() + 2);
    invocation.push(OpCode::PUSHDATA1.byte());
    invocation.push(signature.len() as u8);
    invocation.extend_from_slice(&signature);
    transaction.set_witnesses(vec![Witness::new_with_scripts(
        invocation,
        keypair.get_verification_script(),
    )]);
    transaction
}

fn bench_mempool_reverify(c: &mut Criterion) {
    let runtime = bench_runtime();
    let _guard = runtime.enter();

    let settings = ProtocolSettings::testnet();
    let system = NeoSystem::new(settings.clone(), None, None).expect("neo system");
    let bft = NativeHelpers::get_bft_address(&settings.standby_validators());
    let gas_hash = GasToken::new().hash();

    let keypairs: Vec<KeyPair> = (0u8..16)
        .map(|i| {
            let mut key = [0x31u8; 32];
            key[0] = i.wrapping_add(1);
            KeyPair::from_private_key(&key).expect("keypair")
        })
        .collect();

    // Fund 16 senders from BFT in block 1 so real GasToken storage reads occur.
    let (height, prev_hash, timestamp) = bench_chain_state(&system);
    let mut setup_block = empty_block(height.saturating_add(1), prev_hash, timestamp + 15_000);
    setup_block.transactions = keypairs
        .iter()
        .enumerate()
        .map(|(idx, kp)| {
            let mut builder = ScriptBuilder::new();
            builder.emit_opcode(OpCode::PUSHNULL);
            builder.emit_push_int(500_000_000_000);
            builder.emit_push(&kp.get_script_hash().to_bytes());
            builder.emit_push(&bft.to_bytes());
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
            tx.set_nonce(idx as u32 + 1);
            tx.set_system_fee(50_000_000);
            tx.set_network_fee(0);
            tx.set_valid_until_block(1_000_000);
            tx.set_signers(vec![Signer::new(bft, WitnessScope::CALLED_BY_ENTRY)]);
            tx.set_witnesses(vec![Witness::new()]);
            tx.set_script(builder.to_array());
            tx
        })
        .collect();
    setup_block.rebuild_merkle_root();
    let next_prev = setup_block.hash();
    system
        .persist_block(ExecutionBlock::from(&setup_block))
        .expect("seed 16 mempool senders");

    let store_cache = system.store_cache();
    let snapshot = store_cache.data_cache();
    let mut base_pool = MemoryPool::new_with_time_per_block(&settings, std::time::Duration::ZERO);
    let valid_until_block = height.saturating_add(1_000);
    for round in 0..16u32 {
        for (sender_idx, kp) in keypairs.iter().enumerate() {
            let tx = signed_pool_transaction(
                &settings,
                kp,
                round * 32 + sender_idx as u32 + 1,
                valid_until_block,
            );
            assert_eq!(
                base_pool.try_add(tx, snapshot, &settings),
                VerifyResult::Succeed
            );
        }
    }
    let next_empty_block = empty_block(height.saturating_add(2), next_prev, timestamp + 30_000);

    c.bench_function("mempool_reverify_256_transactions", |b| {
        b.iter(|| {
            base_pool.update_pool_for_block_persisted(
                &next_empty_block,
                snapshot,
                &settings,
                false,
            );
            assert_eq!(base_pool.verified_count(), 256);
            black_box(base_pool.verified_count());
        });
    });
}

fn main() {
    let mut criterion = Criterion::default().configure_from_args();
    bench_preverify_batch(&mut criterion);
    bench_mempool_reverify(&mut criterion);
    criterion.final_summary();
}
