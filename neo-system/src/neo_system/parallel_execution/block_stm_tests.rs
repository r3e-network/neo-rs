use super::block_stm::BlockStmTransactionLoop;
use super::dag_partition::{DagPartition, TxFootprint};
use super::mv_memory::{MvMemory, MvReadOrigin, REPLAY_COMPONENT_ID};
use crate::neo_system::{ExecutionMode, NeoSystem};
use neo_execution::application_engine::{ApplicationEngine, NativeContract, TEST_MODE_GAS};
use neo_execution::ledger::ApplicationExecuted;
use neo_execution::{GasToken, NeoToken};
use neo_primitives::{CallFlags, TriggerType, UInt160, Verifiable, WitnessScope};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::{Block as PayloadBlock, Header, Signer, Transaction};
use neo_protocol::witness::Witness;
use neo_storage::StorageItem;
use neo_storage::persistence::SeekDirection;
use neo_storage::persistence::transaction::apply_tracked_items;
use neo_vm::{OpCode, RwKey, RwSetTracker, ScriptBuilder};
use std::sync::Arc;

fn account(seed: u8) -> UInt160 {
    UInt160::from_bytes(&[seed; 20]).expect("account")
}

fn token_transfer_script(contract: UInt160, from: UInt160, to: UInt160, amount: i64) -> Vec<u8> {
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
    builder.to_array()
}

fn make_tx(nonce: u32, signer: UInt160, script: Vec<u8>) -> Transaction {
    let mut tx = Transaction::new();
    tx.set_nonce(nonce);
    tx.set_system_fee(TEST_MODE_GAS);
    tx.set_network_fee(0);
    tx.set_valid_until_block(1_000);
    tx.set_signers(vec![Signer::new(signer, WitnessScope::CALLED_BY_ENTRY)]);
    tx.set_witnesses(vec![Witness::new()]);
    tx.set_script(script);
    tx
}

fn make_dynamic_gas_transfer_tx(
    nonce: u32,
    from: UInt160,
    to: UInt160,
    amount: i64,
) -> Transaction {
    // Prefix with a harmless computation so `parse_fast_path_candidate` classifies it
    // as `Dynamic` while still performing a real runtime `GasToken.transfer` at execution time!
    let mut script = vec![OpCode::PUSH1.byte(), OpCode::DROP.byte()];
    script.extend_from_slice(&token_transfer_script(
        GasToken::new().hash(),
        from,
        to,
        amount,
    ));
    make_tx(nonce, from, script)
}

fn mint_gas_amount(system: &NeoSystem, target: UInt160, amount: i64) {
    let mut store = system.context().store_snapshot_cache();
    let snapshot = Arc::new(store.data_cache().clone());
    let mut container = Transaction::new();
    container.set_signers(vec![Signer::new(target, WitnessScope::GLOBAL)]);
    container.add_witness(Witness::new());
    let script_container: Arc<dyn Verifiable> = Arc::new(container);
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(script_container),
        snapshot,
        None,
        system.settings().clone(),
        TEST_MODE_GAS,
        None,
        neo_execution::native::composition::default_native_services(),
    )
    .expect("mint engine");
    GasToken::new()
        .mint(
            &mut engine,
            &target,
            &num_bigint::BigInt::from(amount),
            false,
        )
        .expect("mint gas");
    apply_tracked_items(&mut store, engine.snapshot_cache().tracked_items());
    store.commit();
}

fn make_block(system: &NeoSystem, txs: Vec<Transaction>) -> PayloadBlock {
    let mut header = Header::new();
    header.set_index(1);
    header.set_prev_hash(system.genesis_block().hash());
    header.set_next_consensus(UInt160::zero());
    header.set_timestamp(1_000);
    header.witness = Witness::new();
    let mut block = PayloadBlock {
        header,
        transactions: txs,
    };
    block.rebuild_merkle_root();
    block
}

fn dump_store(system: &NeoSystem) -> Vec<(Vec<u8>, Vec<u8>)> {
    system
        .store_cache()
        .find(None, SeekDirection::Forward)
        .map(|(k, v)| (k.to_array(), v.value_bytes().into_owned()))
        .collect()
}

fn dump_obs(execs: &[ApplicationExecuted]) -> Vec<String> {
    execs
        .iter()
        .map(|e| {
            format!(
                "{:?}|{:?}|{}|{:?}|{:?}|{:?}|{:?}",
                e.trigger,
                e.vm_state,
                e.gas_consumed,
                e.exception,
                e.stack,
                e.notifications,
                e.logs
            )
        })
        .collect()
}

async fn run_with_strategy(
    settings: ProtocolSettings,
    mode: ExecutionMode,
    funds: &[(UInt160, i64)],
    txs: &[Transaction],
    use_block_stm: bool,
) -> (
    Vec<String>,
    Vec<(Vec<u8>, Vec<u8>)>,
    crate::ParallelExecutionSnapshot,
) {
    let system = NeoSystem::new(settings, None, None).expect("system");
    for &(acct, amt) in funds {
        mint_gas_amount(&system, acct, amt);
    }
    let payload = make_block(&system, txs.to_vec());
    let exec_block = payload.clone();

    if use_block_stm {
        system.set_block_stm_execution(true);
    }
    let executed = system
        .persist_block_with_receipts_and_execution_mode(exec_block, mode)
        .expect("persist");
    let res = (
        dump_obs(&executed),
        dump_store(&system),
        system.execution_stats().parallel_snapshot(),
    );
    system.shutdown().await.expect("shutdown");
    res
}

#[test]
fn dag_partition_groups_chains_and_separates_tokens_and_dynamic() {
    let gas = GasToken::new().hash();
    let neo = NeoToken::new().hash();
    let a = account(0x01);
    let b = account(0x02);
    let c = account(0x03);
    let d = account(0x04);
    let e = account(0x05);

    let txs = vec![
        make_tx(1, a, token_transfer_script(gas, a, b, 10)),
        make_tx(2, b, token_transfer_script(gas, b, c, 5)),
        make_tx(3, d, token_transfer_script(gas, d, e, 7)),
        make_tx(4, a, vec![OpCode::RET.byte()]),
        make_tx(5, a, token_transfer_script(neo, a, b, 1)),
        make_dynamic_gas_transfer_tx(6, c, e, 2),
    ];

    let part = DagPartition::analyze(&txs);
    // `NeoToken.transfer(a, b)` claims GAS rewards for `a`/`b`, so it joins `[0, 1]`.
    assert_eq!(part.components.len(), 4);
    assert_eq!(part.components[0], vec![0, 1, 4]);
    assert_eq!(part.components[1], vec![2]);
    assert_eq!(part.components[2], vec![3]);
    assert_eq!(part.components[3], vec![5]);
    assert_eq!(part.predecessor[1], Some(0));
    assert_eq!(part.dynamic_indices, vec![5]);
    assert!(part.has_dynamic);
    assert!(!part.all_fast_eligible);
    assert_eq!(part.max_chain_len, 3);
    assert!(matches!(
        part.footprints[0],
        TxFootprint::TokenTransfer { token_id, .. } if token_id == GasToken::ID
    ));
    assert!(matches!(part.footprints[3], TxFootprint::Pure));
    assert!(matches!(part.footprints[5], TxFootprint::Dynamic));
}

#[test]
fn dag_partition_groups_hot_dynamic_contract_calls_and_separates_disjoint_contracts() {
    let dex_a = UInt160::from_bytes(&[0xA1; 20]).expect("dex_a");
    let dex_b = UInt160::from_bytes(&[0xB2; 20]).expect("dex_b");
    let nft_c = UInt160::from_bytes(&[0xC3; 20]).expect("nft_c");
    let sender = account(0x10);

    let call_script = |target: UInt160| {
        let mut sb = ScriptBuilder::new();
        sb.emit_opcode(OpCode::NEWARRAY0);
        sb.emit_push_int(0x0F);
        sb.emit_push(b"swap");
        sb.emit_push(&target.to_bytes());
        sb.emit_syscall("System.Contract.Call").expect("syscall");
        sb.emit_opcode(OpCode::RET);
        sb.to_array()
    };

    let txs = vec![
        make_tx(10, sender, call_script(dex_a)),
        make_tx(11, sender, call_script(dex_b)),
        make_tx(12, sender, call_script(dex_a)),
        make_tx(13, sender, call_script(nft_c)),
        make_tx(14, sender, call_script(dex_a)),
    ];

    let part = DagPartition::analyze(&txs);
    assert_eq!(part.components.len(), 3);
    assert_eq!(part.components[0], vec![0, 2, 4]);
    assert_eq!(part.components[1], vec![1]);
    assert_eq!(part.components[2], vec![3]);
    assert_eq!(part.predecessor[2], Some(0));
    assert_eq!(part.predecessor[4], Some(2));
    assert_eq!(part.max_chain_len, 3);
    assert!(part.has_dynamic);
    assert!(!part.all_fast_eligible);
}

#[test]
fn dag_partition_splits_disjoint_user_token_transfers_and_groups_conflicting_accounts() {
    let user_token = UInt160::from_bytes(&[0xD4; 20]).expect("user_token");
    let neo = NeoToken::new().hash();
    let a = account(0x11);
    let b = account(0x12);
    let c = account(0x13);
    let d = account(0x14);

    let txs = vec![
        make_tx(1, a, token_transfer_script(user_token, a, b, 10)),
        make_tx(2, c, token_transfer_script(user_token, c, d, 20)),
        make_tx(3, b, token_transfer_script(user_token, b, d, 5)),
        make_tx(4, a, token_transfer_script(neo, a, b, 1)),
    ];

    let part = DagPartition::analyze(&txs);
    assert_eq!(part.components.len(), 2);
    assert_eq!(part.components[0], vec![0, 1, 2]);
    assert_eq!(part.components[1], vec![3]);
    assert_eq!(part.non_fast_count, 4);

    let user_token_b = UInt160::from_bytes(&[0xBB; 20]).expect("user_token_b");
    let disjoint = vec![
        make_tx(1, a, token_transfer_script(user_token, a, b, 10)),
        make_tx(2, c, token_transfer_script(user_token, c, d, 20)),
    ];
    let disjoint_part = DagPartition::analyze(&disjoint);
    // Same user NEP-17 contract groups into 1 ordered component to prevent
    // contract-global rollback storms (`totalSupply`, fee collectors, etc.).
    assert_eq!(disjoint_part.components.len(), 1);
    assert_eq!(disjoint_part.components[0], vec![0, 1]);
    assert_eq!(disjoint_part.non_fast_count, 2);

    let cross_contract = vec![
        make_tx(1, a, token_transfer_script(user_token, a, b, 10)),
        make_tx(2, c, token_transfer_script(user_token_b, c, d, 20)),
    ];
    let cross_part = DagPartition::analyze(&cross_contract);
    assert_eq!(cross_part.components.len(), 2);
    assert_eq!(cross_part.components[0], vec![0]);
    assert_eq!(cross_part.components[1], vec![1]);
    assert_eq!(cross_part.non_fast_count, 2);
}

#[test]
fn mv_memory_tracks_versions_estimates_and_foreign_prefix_conflicts() {
    let mv = MvMemory::new();
    let key_a = RwKey::from_contract_and_suffix(-6, &[20, 1, 2, 3]);
    let key_b = RwKey::from_contract_and_suffix(-6, &[20, 9, 9, 9]);
    let prefix = RwKey::from_contract_and_suffix(-6, &[20]);

    assert!(matches!(
        mv.read_before(1, &key_a).origin,
        MvReadOrigin::Base
    ));
    mv.write_speculative(
        0,
        10,
        [(key_a.clone(), Some(StorageItem::from_bytes(vec![42])))],
    );
    let res = mv.read_before(2, &key_a);
    assert!(matches!(
        res.origin,
        MvReadOrigin::Tx {
            writer_tx: 0,
            component_id: 10
        }
    ));
    assert_eq!(
        res.value.and_then(|v| v.map(StorageItem::into_bytes)),
        Some(vec![42])
    );
    // Reader strictly before writer sees Base.
    assert!(matches!(
        mv.read_before(0, &key_a).origin,
        MvReadOrigin::Base
    ));

    // Estimate marker blocks downstream readers.
    mv.mark_estimate(0, 10, std::slice::from_ref(&key_a));
    assert!(matches!(
        mv.read_before(2, &key_a).origin,
        MvReadOrigin::Estimate { writer_tx: 0 }
    ));

    // Committed write conflict checks distinguish owning component vs foreign vs replay.
    let mut writer_rw = RwSetTracker::new_conflict_only(0);
    writer_rw.record_write(key_a.clone());
    mv.commit_rw_set(1, 10, &writer_rw);

    let mut reader_exact = RwSetTracker::new_conflict_only(0);
    reader_exact.record_read(key_a.clone());
    assert!(!mv.has_foreign_conflict(3, 10, &reader_exact));
    assert!(mv.has_foreign_conflict(3, 11, &reader_exact));
    assert!(!mv.has_foreign_conflict(1, 11, &reader_exact));

    let mut reader_prefix = RwSetTracker::new_conflict_only(0);
    reader_prefix.record_read_prefix(prefix);
    assert!(!mv.has_foreign_conflict(3, 10, &reader_prefix));
    assert!(mv.has_foreign_conflict(3, 11, &reader_prefix));

    let mut replay_rw = RwSetTracker::new_conflict_only(0);
    replay_rw.record_write(key_b.clone());
    mv.commit_rw_set(2, REPLAY_COMPONENT_ID, &replay_rw);
    let mut reader_b = RwSetTracker::new_conflict_only(0);
    reader_b.record_read(key_b);
    assert!(mv.has_foreign_conflict(5, 10, &reader_b));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn block_stm_executes_chains_with_zero_aborts_and_catches_dynamic_cross_conflicts() {
    let settings = ProtocolSettings::testnet();
    let gas = GasToken::new().hash();
    let a = account(0x11);
    let b = account(0x22);
    let c = account(0x33);
    let d = account(0x44);
    let e = account(0x55);
    let f = account(0x66);
    let x = account(0x77);
    let y = account(0x88);
    let mut fund = vec![
        (a, 500_000_000_000),
        (b, TEST_MODE_GAS + 100), // needs tx 0 to fund tx 1!
        (c, 200_000_000_000),
        (d, 200_000_000_000),
        (e, 200_000_000_000),
        (x, 200_000_000_000),
    ];

    // Pad with 43 disjoint pure RET txs + 1 harmless dynamic NOP;RET script so the
    // block has 52 txs (> INLINE_FAST_OP_THRESHOLD) and stays a mixed block in `Auto`,
    // exercising the full multi-threaded DAG + MvMemory path in both modes.
    let mut chain_txs = vec![
        make_tx(1, a, token_transfer_script(gas, a, b, 50_000_000_000)),
        make_tx(2, b, token_transfer_script(gas, b, c, 40_000_000_000)),
        make_tx(3, c, token_transfer_script(gas, c, d, 30_000_000_000)),
        make_tx(4, d, token_transfer_script(gas, d, e, 20_000_000_000)),
        make_tx(5, e, token_transfer_script(gas, e, f, 10_000_000_000)),
        make_tx(6, a, token_transfer_script(gas, a, f, 1_000_000)),
        make_tx(7, x, token_transfer_script(gas, x, y, 5_000_000)),
        make_tx(
            8,
            x,
            vec![
                OpCode::PUSH1.byte(),
                OpCode::PUSH2.byte(),
                OpCode::ADD.byte(),
                OpCode::DROP.byte(),
                OpCode::RET.byte(),
            ],
        ),
    ];
    for i in 0..44u32 {
        chain_txs.push(make_tx(100 + i, x, vec![OpCode::RET.byte()]));
    }
    // Give `x` plenty of GAS for 45 tx system fees in `OnPersist`.
    fund[5].1 = 50_i64 * TEST_MODE_GAS + 100_000_000;

    for mode in [ExecutionMode::Canonical, ExecutionMode::Auto] {
        let (s_obs, s_store, _) =
            run_with_strategy(settings.clone(), mode, &fund, &chain_txs, false).await;
        let (p_obs, p_store, p_stats) =
            run_with_strategy(settings.clone(), mode, &fund, &chain_txs, true).await;
        assert_eq!(p_obs, s_obs, "chain obs mismatch in {mode:?}");
        assert_eq!(p_store, s_store, "chain store mismatch in {mode:?}");
        assert_eq!(p_stats.speculative_blocks, 1);
        assert_eq!(
            p_stats.conflicts, 0,
            "DAG-partitioned chain must execute with 0 conflicts in {mode:?}"
        );
        assert_eq!(
            p_stats.reexecutions, 0,
            "DAG-partitioned chain must execute with 0 reexecutions in {mode:?}"
        );
    }

    // 2) Cross-component dynamic conflict + FAULT inside chain:
    //    tx 1 is disguised with PUSH1;DROP (Dynamic) and writes to `b`; tx 2 (chain touching `b`)
    //    must detect the foreign conflict, replay, and match serial byte-for-byte!
    //    Include 3 dynamic txs so the block exceeds the fast-op inline gate.
    let mut conflict_fund = fund.clone();
    conflict_fund[1].1 = 2 * TEST_MODE_GAS + 100; // b pays OnPersist fees for tx 12 + tx 13
    let mut mixed_conflict_txs = vec![
        make_tx(10, a, token_transfer_script(gas, a, b, 10_000_000_000)),
        make_dynamic_gas_transfer_tx(11, x, b, 5_000_000_000), // foreign write to `b`!
        make_tx(12, b, token_transfer_script(gas, b, c, 12_000_000_000)), // depends on tx 10 + 11!
        make_tx(13, b, token_transfer_script(gas, b, f, i64::MAX)), // FAULT inside chain!
        make_tx(14, c, token_transfer_script(gas, c, f, 1_000_000)),
        make_dynamic_gas_transfer_tx(15, d, f, 500_000),
        make_dynamic_gas_transfer_tx(16, e, f, 500_000),
    ];
    for i in 0..5u32 {
        mixed_conflict_txs.push(make_tx(200 + i, x, vec![OpCode::RET.byte()]));
    }
    for mode in [ExecutionMode::Canonical, ExecutionMode::Auto] {
        let (s_obs, s_store, _) = run_with_strategy(
            settings.clone(),
            mode,
            &conflict_fund,
            &mixed_conflict_txs,
            false,
        )
        .await;
        let (p_obs, p_store, p_stats) = run_with_strategy(
            settings.clone(),
            mode,
            &conflict_fund,
            &mixed_conflict_txs,
            true,
        )
        .await;
        assert_eq!(p_obs, s_obs, "dynamic-conflict obs mismatch in {mode:?}");
        assert_eq!(
            p_store, s_store,
            "dynamic-conflict store mismatch in {mode:?}"
        );
        assert!(
            p_stats.conflicts >= 1,
            "dynamic foreign write to chain key must trigger conflict validation in {mode:?}"
        );
    }

    // 3) Small block inline fast-op path check via NeoSystem::set_block_stm_execution(true).
    let small_txs = chain_txs[..8].to_vec();
    let (s_obs, s_store, _) = run_with_strategy(
        settings.clone(),
        ExecutionMode::Auto,
        &fund,
        &small_txs,
        false,
    )
    .await;
    let (b_obs, b_store, _) =
        run_with_strategy(settings, ExecutionMode::Auto, &fund, &small_txs, true).await;
    assert_eq!(b_obs, s_obs);
    assert_eq!(b_store, s_store);
    let _ = BlockStmTransactionLoop::new(Arc::new(crate::ExecutionStats::default()));
}

#[test]
fn mv_memory_checks_write_write_conflicts_preserves_values_and_guards_estimates() {
    let mv = MvMemory::new();
    let k1 = RwKey::from_contract_and_suffix(10, &[1, 2, 3]);
    let k2 = RwKey::from_contract_and_suffix(
        neo_execution::LedgerContract::ID,
        &[neo_execution::ledger_contract::PREFIX_TRANSACTION, 0xAA],
    );

    // 1) Write-write conflict (blind Put / Delete with zero reads recorded).
    let mut w0 = RwSetTracker::new_conflict_only(0);
    w0.record_write(k1.clone());
    mv.commit_rw_set(0, 1, &w0);

    let mut blind_w1 = RwSetTracker::new_conflict_only(0);
    blind_w1.record_write(k1.clone());
    assert!(
        mv.has_foreign_conflict(2, 2, &blind_w1),
        "blind write from another component must conflict"
    );
    assert!(
        !mv.has_foreign_conflict(2, 1, &blind_w1),
        "write within same component must not self-conflict"
    );

    // 2) commit_rw_set & commit_single_key preserve speculative value (never clobber to None).
    let k3 = RwKey::from_contract_and_suffix(10, &[9]);
    mv.write_speculative(
        3,
        5,
        [(k3.clone(), Some(StorageItem::from_bytes(vec![77])))],
    );
    let mut w3 = RwSetTracker::new_conflict_only(0);
    w3.record_write(k3.clone());
    mv.commit_rw_set(3, 5, &w3);
    assert_eq!(
        mv.read_before(4, &k3)
            .value
            .and_then(|v| v.map(StorageItem::into_bytes)),
        Some(vec![77]),
        "commit_rw_set must preserve speculative value"
    );

    let k4 = RwKey::from_contract_and_suffix(10, &[10]);
    mv.write_speculative(
        4,
        5,
        [(k4.clone(), Some(StorageItem::from_bytes(vec![88])))],
    );
    mv.commit_single_key(4, 5, k4.clone());
    assert_eq!(
        mv.read_before(5, &k4)
            .value
            .and_then(|v| v.map(StorageItem::into_bytes)),
        Some(vec![88]),
        "commit_single_key must preserve speculative value"
    );

    // 3) mark_estimate inserts when missing, refuses to overwrite committed or foreign slot.
    let k_missing = RwKey::from_contract_and_suffix(10, &[55]);
    mv.mark_estimate(2, 5, std::slice::from_ref(&k_missing));
    assert!(matches!(
        mv.read_before(3, &k_missing).origin,
        MvReadOrigin::Estimate { writer_tx: 2 }
    ));
    // Committed slot at tx 3 must NOT be overwritten by mark_estimate.
    mv.mark_estimate(3, 5, std::slice::from_ref(&k3));
    assert!(matches!(
        mv.read_before(4, &k3).origin,
        MvReadOrigin::Tx {
            writer_tx: 3,
            component_id: 5
        }
    ));
    // Uncommitted slot owned by component 5 must NOT be overwritten by component 6.
    let k_uncommitted = RwKey::from_contract_and_suffix(10, &[66]);
    mv.write_speculative(
        1,
        5,
        [(
            k_uncommitted.clone(),
            Some(StorageItem::from_bytes(vec![99])),
        )],
    );
    mv.mark_estimate(1, 6, std::slice::from_ref(&k_uncommitted));
    assert!(matches!(
        mv.read_before(2, &k_uncommitted).origin,
        MvReadOrigin::Tx {
            writer_tx: 1,
            component_id: 5
        }
    ));
    mv.mark_estimate(1, 5, std::slice::from_ref(&k_uncommitted));
    assert!(matches!(
        mv.read_before(2, &k_uncommitted).origin,
        MvReadOrigin::Estimate { writer_tx: 1 }
    ));

    // 4) HF_Huyao tx-VMState write committed under REPLAY_COMPONENT_ID conflicts even
    //    with a later tx in the same component (comp_state never receives those writes).
    mv.commit_single_key(0, REPLAY_COMPONENT_ID, k2.clone());
    let mut reader_same_comp = RwSetTracker::new_conflict_only(0);
    reader_same_comp.record_read(k2);
    assert!(mv.has_foreign_conflict(1, 5, &reader_same_comp));
    let mut scan_same_comp = RwSetTracker::new_conflict_only(0);
    scan_same_comp.record_read_prefix(RwKey::from_contract_and_suffix(
        neo_execution::LedgerContract::ID,
        &[neo_execution::ledger_contract::PREFIX_TRANSACTION],
    ));
    assert!(mv.has_foreign_conflict(1, 5, &scan_same_comp));

    // 5) Commutative i128 delta accumulator tracks sums and fails closed on overflow.
    let supply_key = RwKey::from_contract_and_suffix(-6, &[11]);
    assert_eq!(mv.commutative_total(&supply_key), 0);
    assert_eq!(mv.add_commutative_delta(supply_key.clone(), -50), Some(-50));
    assert_eq!(mv.add_commutative_delta(supply_key.clone(), 20), Some(-30));
    assert_eq!(mv.commutative_total(&supply_key), -30);
    assert_eq!(
        mv.add_commutative_delta(supply_key.clone(), i128::MIN),
        None
    );
    let drained = mv.drain_commutative_deltas();
    assert_eq!(drained, vec![(supply_key.clone(), -30)]);
    assert_eq!(mv.commutative_total(&supply_key), 0);
}

fn call_native_script(
    contract: UInt160,
    method: &str,
    call_flags: CallFlags,
    push_args: impl FnOnce(&mut ScriptBuilder),
    arg_count: i64,
) -> Vec<u8> {
    let mut b = ScriptBuilder::new();
    push_args(&mut b);
    b.emit_push_int(arg_count);
    b.emit_opcode(OpCode::PACK);
    b.emit_push_int(call_flags.bits() as i64);
    b.emit_push(method.as_bytes());
    b.emit_push(&contract.to_bytes());
    b.emit_syscall("System.Contract.Call").expect("syscall");
    b.to_array()
}

fn build_deploy_script(name: &str, script: Vec<u8>) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let nef = neo_execution::contract_state::NefFile::new("stm-test".to_string(), script);
    let nef_bytes = nef.to_bytes();
    let mut manifest = neo_execution::manifest::ContractManifest::new(name.to_string());
    let main_method = neo_execution::manifest::ContractMethodDescriptor::new(
        "main".to_string(),
        Vec::new(),
        neo_primitives::ContractParameterType::Void,
        0,
        false,
    )
    .expect("main method");
    manifest.abi = neo_execution::manifest::ContractAbi::new(vec![main_method], Vec::new());
    let manifest_bytes = serde_json::to_vec(&manifest.to_json().expect("json")).expect("vec");
    let deploy_script = call_native_script(
        neo_execution::ContractManagement::new().hash(),
        "deploy",
        CallFlags::ALL,
        |b| {
            b.emit_push(&manifest_bytes);
            b.emit_push(&nef_bytes);
        },
        2,
    );
    (deploy_script, nef_bytes, manifest_bytes)
}

fn deploy_oracle_caller_contract(system: &NeoSystem, sender: UInt160) -> UInt160 {
    use neo_execution::manifest::{
        ContractAbi, ContractManifest, ContractMethodDescriptor, ContractPermission,
    };
    use neo_primitives::ContractParameterType;

    let oracle_hash = neo_execution::OracleContract::new().hash();
    // ask(): invokes Oracle.request("https://example.test/data", null, "cb", null, 10_000_000)
    let ask_body = call_native_script(
        oracle_hash,
        "request",
        CallFlags::ALL,
        |b| {
            b.emit_push_int(10_000_000);
            b.emit_opcode(OpCode::PUSHNULL);
            b.emit_push(b"cb");
            b.emit_opcode(OpCode::PUSHNULL);
            b.emit_push(b"https://example.test/data");
        },
        5,
    );
    let mut contract_script = ask_body;
    contract_script.push(OpCode::DROP.byte());
    contract_script.push(OpCode::RET.byte());

    let nef =
        neo_execution::contract_state::NefFile::new("oracle-caller".to_string(), contract_script);
    let mut manifest = ContractManifest::new("OracleCaller".to_string());
    let ask = ContractMethodDescriptor::new(
        "ask".to_string(),
        Vec::new(),
        ContractParameterType::Void,
        0,
        false,
    )
    .expect("ask method");
    let cb = ContractMethodDescriptor::new(
        "cb".to_string(),
        Vec::new(),
        ContractParameterType::Void,
        0,
        false,
    )
    .expect("cb method");
    manifest.abi = ContractAbi::new(vec![ask, cb], Vec::new());
    manifest.permissions = vec![ContractPermission::default_wildcard()];
    let manifest_bytes = serde_json::to_vec(&manifest.to_json().expect("json")).expect("vec");

    let mut store = system.context().store_snapshot_cache();
    let snapshot = Arc::new(store.data_cache().clone());
    let mut tx = Transaction::new();
    tx.set_signers(vec![Signer::new(sender, WitnessScope::GLOBAL)]);
    tx.add_witness(Witness::new());
    let container: Arc<dyn Verifiable> = Arc::new(tx);
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(container),
        snapshot,
        None,
        system.settings().clone(),
        100_000_000_000,
        None,
        neo_execution::native::composition::default_native_services(),
    )
    .expect("deploy engine");
    let deployed = neo_execution::ContractManagement::new()
        .deploy(&mut engine, nef.to_bytes(), manifest_bytes, Vec::new())
        .expect("deploy oracle caller");
    apply_tracked_items(&mut store, engine.snapshot_cache().tracked_items());
    store.commit();
    deployed.hash
}

async fn run_with_setup_and_strategy(
    settings: ProtocolSettings,
    mode: ExecutionMode,
    funds: &[(UInt160, i64)],
    setup: impl FnOnce(&NeoSystem) -> Vec<Transaction>,
    use_block_stm: bool,
) -> (
    Vec<String>,
    Vec<(Vec<u8>, Vec<u8>)>,
    crate::ParallelExecutionSnapshot,
) {
    let system = NeoSystem::new(settings, None, None).expect("system");
    for &(acct, amt) in funds {
        mint_gas_amount(&system, acct, amt);
    }
    let txs = setup(&system);
    let payload = make_block(&system, txs);
    let exec_block = payload.clone();

    if use_block_stm {
        system.set_block_stm_execution(true);
    }
    let executed = system
        .persist_block_with_receipts_and_execution_mode(exec_block, mode)
        .expect("persist");
    let res = (
        dump_obs(&executed),
        dump_store(&system),
        system.execution_stats().parallel_snapshot(),
    );
    system.shutdown().await.expect("shutdown");
    res
}

fn strip_vm_item_ids(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find(", id: ") {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 6..];
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        rest = &after[digits..];
    }
    out.push_str(rest);
    out
}

fn normalize_obs(obs: &[String]) -> Vec<String> {
    obs.iter().map(|s| strip_vm_item_ids(s)).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn block_stm_isolates_policy_deploy_and_oracle_side_effects() {
    let settings = ProtocolSettings::testnet();
    let gas = GasToken::new().hash();
    let policy = neo_execution::PolicyContract::new().hash();
    let committee = neo_execution::NativeHelpers::committee_address(&settings, None);
    let a = account(0x11);
    let b = account(0x22);
    let c = account(0x33);

    // 1) PolicyContract.setExecFeeFactor(60) in tx 0 followed by GasToken.transfer fast-ops
    //    and dynamic calls — every concurrent reader must detect Policy write and replay.
    let fee_script = call_native_script(
        policy,
        "setExecFeeFactor",
        CallFlags::ALL,
        |bld| {
            bld.emit_push_int(60);
        },
        1,
    );
    let mut policy_txs = vec![
        make_tx(1, committee, fee_script),
        make_tx(2, a, token_transfer_script(gas, a, b, 10_000_000)),
        make_tx(3, b, token_transfer_script(gas, b, c, 5_000_000)),
        make_dynamic_gas_transfer_tx(4, a, c, 1_000_000),
        make_dynamic_gas_transfer_tx(5, c, b, 500_000),
    ];
    // Pad to >= 12 transactions so Block-STM engages past the small-block inline gate.
    for i in 0..7u32 {
        policy_txs.push(make_tx(50 + i, c, vec![OpCode::RET.byte()]));
    }
    let policy_funds = [
        (committee, 10 * TEST_MODE_GAS),
        (a, 10 * TEST_MODE_GAS),
        (b, 10 * TEST_MODE_GAS),
        (c, 10 * TEST_MODE_GAS),
    ];
    for mode in [ExecutionMode::Canonical, ExecutionMode::Auto] {
        let (s_obs, s_store, _) =
            run_with_strategy(settings.clone(), mode, &policy_funds, &policy_txs, false).await;
        let (p_obs, p_store, p_stats) =
            run_with_strategy(settings.clone(), mode, &policy_funds, &policy_txs, true).await;
        assert_eq!(p_obs, s_obs, "policy mutation obs mismatch in {mode:?}");
        assert_eq!(
            p_store, s_store,
            "policy mutation store mismatch in {mode:?}"
        );
        assert!(
            p_stats.conflicts >= 1,
            "policy mutation must trigger conflict validation in {mode:?}"
        );
        assert!(
            s_obs[1].contains("APPLICATION") && s_obs[1].contains("Halt"),
            "setExecFeeFactor must HALT, got {}",
            s_obs[1]
        );
    }

    // 2) Concurrent ContractManagement.deploy (sharing NextAvailableId) + Oracle.request
    //    (sharing global requestId and same-URL pending list) in one block.
    let (deploy1, _, _) = build_deploy_script("StmOne", vec![OpCode::RET.byte()]);
    let (deploy2, _, _) = build_deploy_script(
        "StmTwo",
        vec![
            OpCode::PUSH1.byte(),
            OpCode::DROP.byte(),
            OpCode::RET.byte(),
        ],
    );
    let deploy_funds = [
        (a, 200 * TEST_MODE_GAS),
        (b, 200 * TEST_MODE_GAS),
        (c, 200 * TEST_MODE_GAS),
    ];
    for mode in [ExecutionMode::Canonical, ExecutionMode::Auto] {
        let (s_obs, s_store, _) = run_with_setup_and_strategy(
            settings.clone(),
            mode,
            &deploy_funds,
            |system| {
                let caller = deploy_oracle_caller_contract(system, a);
                let ask1 = call_native_script(caller, "ask", CallFlags::ALL, |_| {}, 0);
                let ask2 = call_native_script(caller, "ask", CallFlags::ALL, |_| {}, 0);
                vec![
                    make_tx(10, a, deploy1.clone()),
                    make_tx(11, b, deploy2.clone()),
                    make_tx(12, a, ask1),
                    make_tx(13, c, ask2),
                    make_tx(14, b, token_transfer_script(gas, b, c, 1_000_000)),
                ]
            },
            false,
        )
        .await;
        let (p_obs, p_store, p_stats) = run_with_setup_and_strategy(
            settings.clone(),
            mode,
            &deploy_funds,
            |system| {
                let caller = deploy_oracle_caller_contract(system, a);
                let ask1 = call_native_script(caller, "ask", CallFlags::ALL, |_| {}, 0);
                let ask2 = call_native_script(caller, "ask", CallFlags::ALL, |_| {}, 0);
                vec![
                    make_tx(10, a, deploy1.clone()),
                    make_tx(11, b, deploy2.clone()),
                    make_tx(12, a, ask1),
                    make_tx(13, c, ask2),
                    make_tx(14, b, token_transfer_script(gas, b, c, 1_000_000)),
                ]
            },
            true,
        )
        .await;
        assert_eq!(
            normalize_obs(&p_obs),
            normalize_obs(&s_obs),
            "deploy+oracle obs mismatch in {mode:?}"
        );
        assert_eq!(p_store, s_store, "deploy+oracle store mismatch in {mode:?}");
        // Static target grouping in DagPartition merges same-contract deploy calls
        // and same-contract oracle caller calls into ordered components, eliminating
        // wasted speculative conflict replays while preserving exact state parity.
        assert_eq!(
            p_stats.conflicts, 0,
            "DagPartition static contract grouping should prevent wasted deploy+oracle replays in {mode:?}"
        );
        for (idx, obs) in s_obs[1..=5].iter().enumerate() {
            assert!(
                obs.contains("APPLICATION") && obs.contains("Halt"),
                "tx {idx} in deploy+oracle block must HALT, got {obs}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn block_stm_engages_for_small_multi_dynamic_block() {
    let settings = ProtocolSettings::testnet();
    let accounts = [
        account(0x31),
        account(0x32),
        account(0x33),
        account(0x34),
        account(0x35),
        account(0x36),
        account(0x37),
        account(0x38),
        account(0x39),
        account(0x3A),
        account(0x3B),
        account(0x3C),
    ];
    let funds: Vec<(UInt160, i64)> = accounts.iter().map(|&a| (a, 200_000_000_000)).collect();
    let dynamic_script = vec![
        OpCode::PUSH1.byte(),
        OpCode::PUSH2.byte(),
        OpCode::ADD.byte(),
        OpCode::DROP.byte(),
        OpCode::RET.byte(),
    ];
    let txs: Vec<Transaction> = accounts
        .iter()
        .enumerate()
        .map(|(i, &a)| make_tx(50 + i as u32, a, dynamic_script.clone()))
        .collect();

    let (s_obs, s_store, _) =
        run_with_strategy(settings.clone(), ExecutionMode::Auto, &funds, &txs, false).await;
    let (p_obs, p_store, p_stats) =
        run_with_strategy(settings.clone(), ExecutionMode::Auto, &funds, &txs, true).await;
    assert_eq!(p_obs, s_obs);
    assert_eq!(p_store, s_store);
    assert_eq!(
        p_stats.speculative_blocks, 1,
        "12-tx dynamic block should engage Block-STM"
    );
    assert_eq!(p_stats.conflicts, 0);

    let (tiny_obs, tiny_store, tiny_stats) =
        run_with_strategy(settings, ExecutionMode::Auto, &funds[..8], &txs[..8], true).await;
    assert_eq!(tiny_stats.speculative_blocks, 0);
    assert_eq!(tiny_obs.len(), 10);
    assert!(!tiny_store.is_empty());
}

#[test]
fn dag_partition_groups_slot_staged_router_calls_without_merging_signers() {
    let router = account(0x9A);
    let other_contract = account(0x9B);
    let signer_a = account(0xA1);
    let signer_b = account(0xA2);
    let signer_c = account(0xA3);
    let call_hash = neo_protocol::contract_scripts::contract_call_hash();

    let make_slot_router_tx = |nonce: u32, signer: UInt160, target: UInt160| {
        let mut script = vec![
            OpCode::INITSLOT.byte(),
            1, // 1 local
            0, // 0 args
            // PUSHDATA1(20B) signer (must be ignored as signer literal)
            OpCode::PUSHDATA1.byte(),
            20,
        ];
        script.extend_from_slice(&signer.as_bytes());
        script.push(OpCode::DROP.byte());
        // PUSHDATA1(20B) target -> STLOC0 ... LDLOC0 -> SYSCALL(System.Contract.Call)
        script.push(OpCode::PUSHDATA1.byte());
        script.push(20);
        script.extend_from_slice(&target.as_bytes());
        script.push(OpCode::STLOC0.byte());
        script.push(OpCode::LDLOC0.byte());
        script.push(OpCode::SYSCALL.byte());
        script.extend_from_slice(&call_hash);
        script.push(OpCode::RET.byte());
        make_tx(nonce, signer, script)
    };

    let txs = vec![
        make_slot_router_tx(1, signer_a, router),
        make_slot_router_tx(2, signer_b, router),
        make_slot_router_tx(3, signer_c, other_contract),
    ];
    let partition = super::dag_partition::DagPartition::analyze(&txs);
    assert_eq!(
        partition.tx_component[0], partition.tx_component[1],
        "slot-staged router calls targeting the same contract must share one component"
    );
    assert_ne!(
        partition.tx_component[0], partition.tx_component[2],
        "slot-staged router calls targeting distinct contracts must remain disjoint"
    );
}
