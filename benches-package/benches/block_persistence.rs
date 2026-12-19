//! End-to-end empty-block persistence benchmark.
//!
//! Measures the production `NeoSystem::persist_block` path (native OnPersist,
//! ledger state, write batch/commit) on a fresh in-memory system. Transactions
//! are intentionally excluded; this isolates the block pipeline overhead that
//! every block pays before transaction execution.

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
use neo_system::{ExecutionMode, NeoSystem};
use neo_vm::{OpCode, ScriptBuilder};

fn ret_transaction(height: u32, committee: UInt160) -> Transaction {
    let mut tx = Transaction::new();
    tx.set_nonce(height);
    tx.set_system_fee(0);
    tx.set_network_fee(0);
    tx.set_valid_until_block(height.saturating_add(1_000));
    tx.set_signers(vec![Signer::new(committee, WitnessScope::NONE)]);
    tx.set_witnesses(vec![Witness::new()]);
    tx.set_script(vec![0x40]); // RET
    tx
}

fn bench_persist_empty_block(c: &mut Criterion) {
    let runtime = bench_runtime();
    let _guard = runtime.enter();

    let system = NeoSystem::new(ProtocolSettings::testnet(), None, None).expect("neo system");
    let (mut height, mut prev_hash, mut timestamp) = bench_chain_state(&system);

    c.bench_function("persist_empty_block", |b| {
        b.iter(|| {
            height = height.saturating_add(1);
            timestamp = timestamp.saturating_add(15_000);
            let block = empty_block(height, prev_hash, timestamp);
            prev_hash = block.hash();
            // `NeoSystem::persist_block` consumes the execution representation.
            let block = block;
            system.persist_block(block).expect("persist block");
            black_box(());
        });
    });
}

fn bench_persist_one_ret_transaction(c: &mut Criterion) {
    let runtime = bench_runtime();
    let _guard = runtime.enter();

    let settings = ProtocolSettings::testnet();
    let committee = NativeHelpers::committee_address(&settings, None);
    let system = NeoSystem::new(settings, None, None).expect("neo system");
    let (mut height, mut prev_hash, mut timestamp) = bench_chain_state(&system);

    c.bench_function("persist_block_one_ret_tx", |b| {
        b.iter(|| {
            height = height.saturating_add(1);
            timestamp = timestamp.saturating_add(15_000);
            let mut block = empty_block(height, prev_hash, timestamp);
            block.transactions = vec![ret_transaction(height, committee)];
            block.rebuild_merkle_root();
            prev_hash = block.hash();
            // `NeoSystem::persist_block` consumes the execution representation.
            let block = block;
            system.persist_block(block).expect("persist block");
            black_box(());
        });
    });
}

fn bench_persist_ten_ret_transactions(c: &mut Criterion) {
    let runtime = bench_runtime();
    let _guard = runtime.enter();

    let settings = ProtocolSettings::testnet();
    let committee = NativeHelpers::committee_address(&settings, None);
    let system = NeoSystem::new(settings, None, None).expect("neo system");
    let (mut height, mut prev_hash, mut timestamp) = bench_chain_state(&system);

    c.bench_function("persist_block_ten_ret_txs", |b| {
        b.iter(|| {
            height = height.saturating_add(1);
            timestamp = timestamp.saturating_add(15_000);
            let mut block = empty_block(height, prev_hash, timestamp);
            block.transactions = (0..10)
                .map(|offset| ret_transaction(height.saturating_add(offset), committee))
                .collect();
            block.rebuild_merkle_root();
            prev_hash = block.hash();
            // `NeoSystem::persist_block` consumes the execution representation.
            let block = block;
            system.persist_block(block).expect("persist block");
            black_box(());
        });
    });
}

fn bench_persist_consecutive_empty_blocks(c: &mut Criterion) {
    let runtime = bench_runtime();
    let _guard = runtime.enter();

    let system = NeoSystem::new(ProtocolSettings::testnet(), None, None).expect("neo system");
    let (mut height, mut prev_hash, mut timestamp) = bench_chain_state(&system);

    c.bench_function("persist_consecutive_empty_blocks_32", |b| {
        b.iter(|| {
            // Measure an explicit run of consecutive empty blocks. Every block
            // still executes all native hooks and commits in height order.
            for _ in 0..32 {
                height = height.saturating_add(1);
                timestamp = timestamp.saturating_add(15_000);
                let block = empty_block(height, prev_hash, timestamp);
                prev_hash = block.hash();
                system.persist_block(block).expect("persist empty block");
            }
            black_box(());
        });
    });
}

fn transfer_tx(
    nonce: u32,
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
    tx.set_system_fee(50_000_000);
    tx.set_network_fee(0);
    tx.set_valid_until_block(1_000_000);
    tx.set_signers(vec![Signer::new(from, WitnessScope::CALLED_BY_ENTRY)]);
    tx.set_witnesses(vec![Witness::new()]);
    tx.set_script(builder.to_array());
    tx
}

fn bench_block_32_transfers(c: &mut Criterion) {
    let gas_hash = GasToken::new().hash();
    for (label, parallel, mode) in [
        ("serial", false, ExecutionMode::Canonical),
        ("parallel", true, ExecutionMode::Canonical),
        ("auto_serial", false, ExecutionMode::Auto),
        ("auto_parallel", true, ExecutionMode::Auto),
    ] {
        let runtime = bench_runtime();
        let _guard = runtime.enter();

        let settings = ProtocolSettings::testnet();
        let bft = NativeHelpers::get_bft_address(&settings.standby_validators());
        let system = NeoSystem::new(settings, None, None).expect("neo system");
        system.set_parallel_execution(parallel);
        let (mut height, mut prev_hash, mut timestamp) = bench_chain_state(&system);

        let senders: Vec<UInt160> = (0u8..32)
            .map(|i| UInt160::from_bytes(&[i.wrapping_add(10); 20]).unwrap())
            .collect();
        let recipients: Vec<UInt160> = (0u8..32)
            .map(|i| UInt160::from_bytes(&[i.wrapping_add(100); 20]).unwrap())
            .collect();

        // Seed all 32 disjoint senders once from the genesis-funded BFT account (1,000,000 GAS each).
        height = height.saturating_add(1);
        timestamp = timestamp.saturating_add(15_000);
        let mut setup = empty_block(height, prev_hash, timestamp);
        setup.transactions = senders
            .iter()
            .enumerate()
            .map(|(i, s)| transfer_tx(i as u32 + 1, gas_hash, bft, *s, 100_000_000_000_000))
            .collect();
        setup.rebuild_merkle_root();
        prev_hash = setup.hash();
        system
            .persist_block_with_execution_mode(setup, mode)
            .expect("seed 32 senders");

        let mut nonce = 100u32;
        c.bench_function(&format!("persist_block_32_transfers/{label}"), |b| {
            b.iter(|| {
                height = height.saturating_add(1);
                timestamp = timestamp.saturating_add(15_000);
                let mut block = empty_block(height, prev_hash, timestamp);
                block.transactions = senders
                    .iter()
                    .zip(&recipients)
                    .map(|(from, to)| {
                        nonce = nonce.wrapping_add(1);
                        transfer_tx(nonce, gas_hash, *from, *to, 1)
                    })
                    .collect();
                block.rebuild_merkle_root();
                prev_hash = block.hash();
                system
                    .persist_block_with_execution_mode(block, mode)
                    .expect("persist 32 transfers");
                black_box(());
            });
        });
    }
}

fn bench_persist_ten_ret_transactions_auto(c: &mut Criterion) {
    let runtime = bench_runtime();
    let _guard = runtime.enter();

    let settings = ProtocolSettings::testnet();
    let committee = NativeHelpers::committee_address(&settings, None);
    let system = NeoSystem::new(settings, None, None).expect("neo system");
    let (mut height, mut prev_hash, mut timestamp) = bench_chain_state(&system);

    c.bench_function("persist_block_ten_ret_txs_auto", |b| {
        b.iter(|| {
            height = height.saturating_add(1);
            timestamp = timestamp.saturating_add(15_000);
            let mut block = empty_block(height, prev_hash, timestamp);
            block.transactions = (0..10)
                .map(|offset| ret_transaction(height.saturating_add(offset), committee))
                .collect();
            block.rebuild_merkle_root();
            prev_hash = block.hash();
            let block = block;
            system
                .persist_block_with_execution_mode(block, ExecutionMode::Auto)
                .expect("persist block");
            black_box(());
        });
    });
}

fn bench_block_32_mixed_transfers_and_vm(c: &mut Criterion) {
    let gas_hash = GasToken::new().hash();
    let mut vm_script_builder = ScriptBuilder::new();
    vm_script_builder
        .emit_push_int(7)
        .emit_push_int(11)
        .emit_opcode(OpCode::ADD)
        .emit_opcode(OpCode::DROP)
        .emit_opcode(OpCode::RET);
    let vm_script = vm_script_builder.to_array();

    for (label, parallel, block_stm, mode) in [
        ("canonical_serial", false, false, ExecutionMode::Canonical),
        ("auto_serial", false, false, ExecutionMode::Auto),
        ("auto_parallel", true, false, ExecutionMode::Auto),
        ("auto_block_stm", false, true, ExecutionMode::Auto),
    ] {
        let runtime = bench_runtime();
        let _guard = runtime.enter();

        let settings = ProtocolSettings::testnet();
        let bft = NativeHelpers::get_bft_address(&settings.standby_validators());
        let system = NeoSystem::new(settings, None, None).expect("neo system");
        system.set_parallel_execution(parallel);
        system.set_block_stm_execution(block_stm);
        let (mut height, mut prev_hash, mut timestamp) = bench_chain_state(&system);

        let senders: Vec<UInt160> = (0u8..32)
            .map(|i| UInt160::from_bytes(&[i.wrapping_add(10); 20]).unwrap())
            .collect();
        let recipients: Vec<UInt160> = (0u8..32)
            .map(|i| UInt160::from_bytes(&[i.wrapping_add(100); 20]).unwrap())
            .collect();

        height = height.saturating_add(1);
        timestamp = timestamp.saturating_add(15_000);
        let mut setup = empty_block(height, prev_hash, timestamp);
        setup.transactions = senders
            .iter()
            .enumerate()
            .map(|(i, s)| transfer_tx(i as u32 + 1, gas_hash, bft, *s, 100_000_000_000_000))
            .collect();
        setup.rebuild_merkle_root();
        prev_hash = setup.hash();
        system
            .persist_block_with_execution_mode(setup, mode)
            .expect("seed 32 senders");

        let mut nonce = 100u32;
        c.bench_function(&format!("persist_block_32_mixed/{label}"), |b| {
            b.iter(|| {
                height = height.saturating_add(1);
                timestamp = timestamp.saturating_add(15_000);
                let mut block = empty_block(height, prev_hash, timestamp);
                block.transactions = senders
                    .iter()
                    .zip(&recipients)
                    .enumerate()
                    .map(|(idx, (from, to))| {
                        nonce = nonce.wrapping_add(1);
                        if idx == 15 || idx == 31 {
                            let mut tx = Transaction::new();
                            tx.set_nonce(nonce);
                            tx.set_system_fee(10_000_000);
                            tx.set_network_fee(0);
                            tx.set_valid_until_block(height.saturating_add(1_000));
                            tx.set_signers(vec![Signer::new(*from, WitnessScope::CALLED_BY_ENTRY)]);
                            tx.set_witnesses(vec![Witness::new()]);
                            tx.set_script(vm_script.clone());
                            tx
                        } else {
                            transfer_tx(nonce, gas_hash, *from, *to, 1)
                        }
                    })
                    .collect();
                block.rebuild_merkle_root();
                prev_hash = block.hash();
                system
                    .persist_block_with_execution_mode(block, mode)
                    .expect("persist 32 mixed txs");
                black_box(());
            });
        });
    }
}

fn bench_block_128_mixed_with_chains(c: &mut Criterion) {
    let gas_hash = GasToken::new().hash();
    let mut vm_script_builder = ScriptBuilder::new();
    for _ in 0..8 {
        vm_script_builder
            .emit_push_int(7)
            .emit_push_int(11)
            .emit_opcode(OpCode::ADD)
            .emit_opcode(OpCode::DROP);
    }
    vm_script_builder.emit_opcode(OpCode::RET);
    let vm_script = vm_script_builder.to_array();

    for (label, parallel, block_stm, mode) in [
        ("canonical_serial", false, false, ExecutionMode::Canonical),
        ("auto_serial", false, false, ExecutionMode::Auto),
        ("auto_parallel", true, false, ExecutionMode::Auto),
        ("auto_block_stm", false, true, ExecutionMode::Auto),
    ] {
        let runtime = bench_runtime();
        let _guard = runtime.enter();

        let settings = ProtocolSettings::testnet();
        let bft = NativeHelpers::get_bft_address(&settings.standby_validators());
        let system = NeoSystem::new(settings, None, None).expect("neo system");
        system.set_parallel_execution(parallel);
        system.set_block_stm_execution(block_stm);
        let (mut height, mut prev_hash, mut timestamp) = bench_chain_state(&system);

        let accounts: Vec<UInt160> = (0u8..128)
            .map(|i| {
                let mut raw = [0u8; 20];
                raw[0] = 0x5A;
                raw[1] = i;
                raw[19] = i.wrapping_mul(31);
                UInt160::from_bytes(&raw).unwrap()
            })
            .collect();

        height = height.saturating_add(1);
        timestamp = timestamp.saturating_add(15_000);
        let mut setup = empty_block(height, prev_hash, timestamp);
        setup.transactions = accounts
            .iter()
            .enumerate()
            .map(|(i, s)| transfer_tx(i as u32 + 1, gas_hash, bft, *s, 20_000_000_000_000))
            .collect();
        setup.rebuild_merkle_root();
        prev_hash = setup.hash();
        system
            .persist_block_with_execution_mode(setup, mode)
            .expect("seed 128 accounts");

        let mut nonce = 500u32;
        c.bench_function(&format!("persist_block_128_mixed_chains/{label}"), |b| {
            b.iter(|| {
                height = height.saturating_add(1);
                timestamp = timestamp.saturating_add(15_000);
                let mut block = empty_block(height, prev_hash, timestamp);
                // 4 chains of 8 dependent transfers (32) + 88 disjoint transfers + 8 VM scripts = 128 txs.
                let mut txs = Vec::with_capacity(128);
                for chain in 0..4usize {
                    let base = chain * 8;
                    for step in 0..8usize {
                        nonce = nonce.wrapping_add(1);
                        let from = accounts[base + step];
                        let to = accounts[base + ((step + 1) % 8)];
                        txs.push(transfer_tx(nonce, gas_hash, from, to, 1));
                    }
                }
                for i in 32..120usize {
                    nonce = nonce.wrapping_add(1);
                    let from = accounts[i];
                    let to = accounts[(i + 1) % 128];
                    if i >= 112 {
                        let mut tx = Transaction::new();
                        tx.set_nonce(nonce);
                        tx.set_system_fee(10_000_000);
                        tx.set_network_fee(0);
                        tx.set_valid_until_block(height.saturating_add(1_000));
                        tx.set_signers(vec![Signer::new(from, WitnessScope::CALLED_BY_ENTRY)]);
                        tx.set_witnesses(vec![Witness::new()]);
                        tx.set_script(vm_script.clone());
                        txs.push(tx);
                    } else {
                        txs.push(transfer_tx(nonce, gas_hash, from, to, 1));
                    }
                }
                for &signer in accounts.iter().take(128).skip(120) {
                    nonce = nonce.wrapping_add(1);
                    let mut tx = Transaction::new();
                    tx.set_nonce(nonce);
                    tx.set_system_fee(10_000_000);
                    tx.set_network_fee(0);
                    tx.set_valid_until_block(height.saturating_add(1_000));
                    tx.set_signers(vec![Signer::new(signer, WitnessScope::CALLED_BY_ENTRY)]);
                    tx.set_witnesses(vec![Witness::new()]);
                    tx.set_script(vm_script.clone());
                    txs.push(tx);
                }
                block.transactions = txs;
                block.rebuild_merkle_root();
                prev_hash = block.hash();
                system
                    .persist_block_with_execution_mode(block, mode)
                    .expect("persist 128 mixed chains");
                black_box(());
            });
        });
    }
}

fn main() {
    let mut criterion = Criterion::default().configure_from_args();
    bench_persist_empty_block(&mut criterion);
    bench_persist_consecutive_empty_blocks(&mut criterion);
    bench_persist_one_ret_transaction(&mut criterion);
    bench_persist_ten_ret_transactions(&mut criterion);
    bench_persist_ten_ret_transactions_auto(&mut criterion);
    bench_block_32_transfers(&mut criterion);
    bench_block_32_mixed_transfers_and_vm(&mut criterion);
    bench_block_128_mixed_with_chains(&mut criterion);
    criterion.final_summary();
}
