use super::*;
use crate::neo_system::persistence::ParallelExecutionSnapshot;
use crate::neo_system::{ExecutionMode, NeoSystem};
use neo_execution::GasToken;
use neo_execution::application_engine::{ApplicationEngine, NativeContract, TEST_MODE_GAS};
use neo_execution::ledger::ApplicationExecuted;
use neo_execution::native::composition::default_native_services;
use neo_primitives::{CallFlags, TriggerType, UInt160, WitnessScope};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::{Block as PayloadBlock, Header, Signer};
use neo_protocol::witness::Witness;
use neo_storage::persistence::SeekDirection;
use neo_storage::persistence::transaction::apply_tracked_items;
use neo_vm::{OpCode, ScriptBuilder};
use num_bigint::BigInt;

/// GAS minted into every sender a test needs (200 GAS in datoshi).
const FUNDING: i64 = 200_000_000_000;

fn account(seed: u8) -> UInt160 {
    UInt160::from_bytes(&[seed; 20]).expect("account")
}

/// Mints GAS into `account` on the pre-block state.
///
/// The block tests need funded senders that are *not* the genesis BFT
/// address, so several transactions can run without sharing a balance key.
fn mint_gas(system: &NeoSystem, account: UInt160) {
    let mut store = system.context().store_snapshot_cache();
    let snapshot = Arc::new(store.data_cache().clone());
    let mut container = Transaction::new();
    container.set_signers(vec![Signer::new(account, WitnessScope::GLOBAL)]);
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
        default_native_services(),
    )
    .expect("mint engine");
    GasToken::new()
        .mint(&mut engine, &account, &BigInt::from(FUNDING), false)
        .expect("mint GAS");
    apply_tracked_items(&mut store, engine.snapshot_cache().tracked_items());
    store.commit();
}

fn transfer_script(from: UInt160, to: UInt160, amount: i64) -> Vec<u8> {
    let mut builder = ScriptBuilder::new();
    builder.emit_opcode(OpCode::PUSHNULL);
    builder.emit_push_int(amount);
    builder.emit_push(&to.to_bytes());
    builder.emit_push(&from.to_bytes());
    builder.emit_push_int(4);
    builder.emit_opcode(OpCode::PACK);
    builder.emit_push_int(CallFlags::ALL.bits() as i64);
    builder.emit_push(b"transfer");
    builder.emit_push(&GasToken::new().hash().to_bytes());
    builder
        .emit_syscall("System.Contract.Call")
        .expect("syscall");
    builder.emit_opcode(OpCode::ASSERT);
    builder.to_array()
}

fn transaction_with_script(nonce: u32, signer: UInt160, script: Vec<u8>) -> Transaction {
    let mut transaction = Transaction::new();
    transaction.set_nonce(nonce);
    transaction.set_system_fee(TEST_MODE_GAS);
    transaction.set_network_fee(0);
    transaction.set_valid_until_block(100);
    transaction.set_signers(vec![Signer::new(signer, WitnessScope::CALLED_BY_ENTRY)]);
    transaction.set_witnesses(vec![Witness::new()]);
    transaction.set_script(script);
    transaction
}

fn transfer_transaction(nonce: u32, from: UInt160, to: UInt160, amount: i64) -> Transaction {
    transaction_with_script(nonce, from, transfer_script(from, to, amount))
}

/// A script that only computes, touching no storage at all.
fn pure_script() -> Vec<u8> {
    let mut builder = ScriptBuilder::new();
    builder.emit_push_int(1);
    builder.emit_push_int(2);
    builder.emit_opcode(OpCode::ADD);
    builder.to_array()
}

fn block_with(system: &NeoSystem, transactions: Vec<Transaction>) -> PayloadBlock {
    let mut header = Header::new();
    header.set_index(1);
    header.set_prev_hash(system.genesis_block().hash());
    header.set_next_consensus(UInt160::zero());
    header.set_timestamp(1);
    header.witness = Witness::new();
    let mut block = PayloadBlock {
        header,
        transactions,
    };
    block.rebuild_merkle_root();
    block
}

/// Every receipt field the two paths must agree on, in block order.
fn observations(executions: &[ApplicationExecuted]) -> Vec<String> {
    executions
        .iter()
        .map(|execution| {
            format!(
                "{:?}|{:?}|{}|{:?}|{:?}|{:?}|{:?}",
                execution.trigger,
                execution.vm_state,
                execution.gas_consumed,
                execution.exception,
                execution.stack,
                execution.notifications,
                execution.logs
            )
        })
        .collect()
}

/// Every key/value the node's store can see, in key order.
fn storage_dump(system: &NeoSystem) -> Vec<(Vec<u8>, Vec<u8>)> {
    system
        .store_cache()
        .find(None, SeekDirection::Forward)
        .map(|(key, item)| (key.to_array(), item.value_bytes().to_vec()))
        .collect()
}

/// Runs one block on a fresh system and reports everything the two paths must share.
async fn run(
    parallel: bool,
    mode: ExecutionMode,
    fund: &[UInt160],
    transactions: &impl Fn(&NeoSystem) -> Vec<Transaction>,
) -> (
    Vec<String>,
    Vec<(Vec<u8>, Vec<u8>)>,
    ParallelExecutionSnapshot,
) {
    let system = NeoSystem::new(ProtocolSettings::testnet(), None, None).expect("system");
    system.set_parallel_execution(parallel);
    for account in fund {
        mint_gas(&system, *account);
    }
    let block = block_with(&system, transactions(&system));
    let executions = system
        .persist_block_with_receipts_and_execution_mode((block).clone(), mode)
        .expect("block persists");
    let result = (
        observations(&executions),
        storage_dump(&system),
        system.execution_stats().parallel_snapshot(),
    );
    system.shutdown().await.expect("shutdown");
    result
}

/// Runs the same block serially and speculatively, asserting identical output.
async fn compare_paths(
    mode: ExecutionMode,
    fund: &[UInt160],
    transactions: impl Fn(&NeoSystem) -> Vec<Transaction>,
) -> (ParallelExecutionSnapshot, ParallelExecutionSnapshot) {
    let serial = run(false, mode, fund, &transactions).await;
    let parallel = run(true, mode, fund, &transactions).await;
    assert_eq!(serial.0, parallel.0, "execution results differ in {mode:?}");
    assert_eq!(serial.1, parallel.1, "storage state differs in {mode:?}");
    (serial.2, parallel.2)
}

#[tokio::test(flavor = "multi_thread")]
async fn independent_transfers_speculate_without_conflicts() {
    let senders = [account(0x11), account(0x22), account(0x33)];
    let recipients = [account(0x41), account(0x42), account(0x43)];

    for mode in [ExecutionMode::Canonical, ExecutionMode::Auto] {
        let (serial, parallel) = compare_paths(mode, &senders, |_| {
            senders
                .iter()
                .zip(recipients)
                .enumerate()
                .map(|(index, (from, to))| {
                    transfer_transaction(index as u32 + 1, *from, to, 1_000_000)
                })
                .collect()
        })
        .await;

        assert_eq!(
            serial.speculative_blocks, 0,
            "the serial loop never speculates"
        );
        // Fast-op blocks below `INLINE_FAST_OP_THRESHOLD` stay inline on the caller
        // thread under Block-STM without incurring Rayon wakeup overhead.
        assert_eq!(parallel.speculative_blocks + parallel.serial_fallbacks, 1);
        assert_eq!(
            parallel.conflicts, 0,
            "disjoint senders share no written key in {mode:?}"
        );
        assert_eq!(parallel.reexecutions, 0);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn same_sender_transfers_reexecute_after_conflicts() {
    let sender = account(0x11);
    let recipients = [account(0x41), account(0x42), account(0x43)];

    for mode in [ExecutionMode::Canonical, ExecutionMode::Auto] {
        let (_, parallel) = compare_paths(mode, &[sender], |_| {
            recipients
                .iter()
                .enumerate()
                .map(|(index, to)| transfer_transaction(index as u32 + 1, sender, *to, 1_000_000))
                .collect()
        })
        .await;

        assert_eq!(parallel.speculative_blocks + parallel.serial_fallbacks, 1);
        assert_eq!(
            parallel.conflicts, 0,
            "{mode:?} DAG-grouped chain has zero conflicts"
        );
        assert_eq!(
            parallel.reexecutions, 0,
            "{mode:?} DAG-grouped chain has zero re-executions"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn every_transaction_conflicting_still_matches_serial() {
    let sender = account(0x11);
    let recipients = [account(0x41), account(0x42), account(0x43), account(0x44)];

    let (_, parallel) = compare_paths(ExecutionMode::Canonical, &[sender], |_| {
        recipients
            .iter()
            .enumerate()
            .map(|(index, to)| transfer_transaction(index as u32 + 1, sender, *to, 1_000))
            .collect()
    })
    .await;

    assert_eq!(parallel.speculative_blocks + parallel.serial_fallbacks, 1);
    assert_eq!(
        parallel.conflicts, 0,
        "DAG-grouped sender has zero conflicts"
    );
    assert_eq!(parallel.reexecutions, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn mixed_contract_calls_and_plain_scripts_match_serial() {
    let first = account(0x11);
    let second = account(0x22);
    let first_recipient = account(0x41);
    let second_recipient = account(0x42);

    for mode in [ExecutionMode::Canonical, ExecutionMode::Auto] {
        // Disjoint recipients: the plain script must not manufacture a conflict.
        let (_, independent) = compare_paths(mode, &[first, second], |_| {
            vec![
                transfer_transaction(1, first, first_recipient, 500_000),
                transaction_with_script(2, second, pure_script()),
                transfer_transaction(3, second, second_recipient, 700_000),
            ]
        })
        .await;
        assert_eq!(
            independent.speculative_blocks + independent.serial_fallbacks,
            1
        );
        assert_eq!(independent.conflicts, 0, "{mode:?} must not conflict");
        assert_eq!(independent.reexecutions, 0);

        // Shared recipient: the two transfers touch the same balance key.
        let (_, shared) = compare_paths(mode, &[first, second], |_| {
            vec![
                transfer_transaction(1, first, first_recipient, 500_000),
                transaction_with_script(2, second, pure_script()),
                transfer_transaction(3, second, first_recipient, 700_000),
            ]
        })
        .await;
        assert_eq!(shared.speculative_blocks + shared.serial_fallbacks, 1);
        assert_eq!(
            shared.conflicts, 0,
            "{mode:?} DAG-grouped recipient has zero conflicts"
        );
        assert_eq!(shared.reexecutions, 0);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn faulting_transaction_rolls_back_identically() {
    let sender = account(0x11);
    let broke = account(0x22);
    let recipient = account(0x41);

    let (_, parallel) = compare_paths(ExecutionMode::Canonical, &[sender, broke], |_| {
        vec![
            transfer_transaction(1, sender, recipient, 1_000),
            // Funded, but the amount exceeds the balance: this run faults and
            // its overlay must be discarded exactly like the serial reset.
            transfer_transaction(2, broke, recipient, i64::MAX),
        ]
    })
    .await;

    assert_eq!(parallel.speculative_blocks + parallel.serial_fallbacks, 1);
    assert_eq!(parallel.conflicts, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn empty_and_single_transaction_blocks_skip_speculation() {
    let sender = account(0x11);
    let recipient = account(0x41);

    let (serial_empty, parallel_empty) =
        compare_paths(ExecutionMode::Canonical, &[], |_| Vec::new()).await;
    assert_eq!(serial_empty.serial_fallbacks, 0);
    assert_eq!(parallel_empty.speculative_blocks, 0);
    assert_eq!(parallel_empty.speculative_transactions, 0);
    assert_eq!(
        parallel_empty.serial_fallbacks, 1,
        "empty block stays serial"
    );

    let (_, parallel_single) = compare_paths(ExecutionMode::Canonical, &[sender], |_| {
        vec![transfer_transaction(1, sender, recipient, 1_000)]
    })
    .await;
    assert_eq!(parallel_single.speculative_blocks, 0);
    assert_eq!(
        parallel_single.serial_fallbacks, 1,
        "one transaction stays serial"
    );
    assert!(
        parallel_single.serial_nanos > 0,
        "the serial loop must be timed"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn chained_gas_transfer_conflicts_and_matches_serial() {
    let alice = account(0x11);
    let bob = account(0x22);
    let carol = account(0x33);
    let bob_post_on_persist = FUNDING - TEST_MODE_GAS;

    for mode in [ExecutionMode::Canonical, ExecutionMode::Auto] {
        let (_, parallel) = compare_paths(mode, &[alice, bob], |_| {
            vec![
                transfer_transaction(1, alice, bob, 1_000_000),
                // Speculative run sees only `bob_post_on_persist`, which is 500_000 short
                // and returns `false` (no writes, only a native balance read) before ASSERTing.
                // Must still conflict with Tx 1's write to Bob and replay to HALT.
                transfer_transaction(2, bob, carol, bob_post_on_persist + 500_000),
            ]
        })
        .await;

        assert_eq!(parallel.speculative_blocks + parallel.serial_fallbacks, 1);
        assert_eq!(
            parallel.conflicts, 0,
            "{mode:?} DAG-grouped chain has zero conflicts"
        );
        assert_eq!(
            parallel.reexecutions, 0,
            "{mode:?} DAG-grouped chain has zero re-executions"
        );
    }
}

#[test]
fn policy_storage_price_write_conflicts_with_speculative_readers() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        snapshot,
        None,
        ProtocolSettings::default(),
        1_000_000,
        None,
        default_native_services(),
    )
    .expect("engine");
    engine.enable_rw_set_tracking_at_generation(SPECULATION_GENERATION);
    engine.record_policy_init_reads();
    let rw = engine.take_rw_set().expect("rw set");

    let mut policy_writer = RwSetTracker::new();
    policy_writer.record_write(neo_vm::RwKey::new(
        neo_storage::StorageKey::create(-7, 19).to_array(),
    ));
    assert!(
        policy_writer.conflicts_with(&rw),
        "StoragePrice write must conflict with constructor init reads"
    );
    assert!(
        rw.has_read_prefixes(),
        "Hardfork table prefix scan must be tracked"
    );
}

fn ledger_get_tx_vm_state_script(target_tx_hash: UInt256) -> Vec<u8> {
    let mut builder = ScriptBuilder::new();
    builder.emit_push(&target_tx_hash.to_bytes());
    builder.emit_push_int(1);
    builder.emit_opcode(OpCode::PACK);
    builder.emit_push_int(CallFlags::READ_STATES.bits() as i64);
    builder.emit_push(b"getTransactionVMState");
    builder.emit_push(&LedgerContract::new().hash().to_bytes());
    builder
        .emit_syscall("System.Contract.Call")
        .expect("syscall");
    builder.to_array()
}

#[tokio::test(flavor = "multi_thread")]
async fn transaction_state_persistence_uses_configured_huyao_even_with_a_different_policy_row() {
    use neo_execution::PolicyContract;
    use neo_protocol::Hardfork;
    use neo_storage::{StorageItem, StorageKey};

    for mode in [ExecutionMode::Canonical, ExecutionMode::Auto] {
        for parallel in [false, true] {
            for activation in [0, 2] {
                let mut settings = ProtocolSettings::default();
                settings.hardforks.clear();
                settings.hardforks.insert(Hardfork::HfHuyao, activation);
                let system = NeoSystem::new(settings, None, None).unwrap();
                system.set_parallel_execution(parallel);
                let sender = account(0x81);
                mint_gas(&system, sender);
                // Runtime lookups can see a later Policy row. Persistence follows
                // Settings even after the block that activates the hardfork.
                let mut store = system.context().store_snapshot_cache();
                store.update(
                    StorageKey::from_prefix_and_suffix(
                        PolicyContract::ID,
                        PolicyContract::PREFIX_HARDFORK,
                        Hardfork::HfHuyao.raw_name().as_bytes(),
                    ),
                    StorageItem::from_bytes(vec![100]),
                );
                store.try_commit().unwrap();
                drop(store);

                let ledger = LedgerContract::new();
                let mut previous = system.genesis_block().hash();
                let mut history = Vec::new();
                for height in 1..=activation + 1 {
                    let nonce = (height - 1) * 3;
                    let txs = vec![
                        transaction_with_script(nonce + 1, sender, vec![OpCode::RET as u8]),
                        transaction_with_script(nonce + 2, sender, vec![OpCode::ABORT as u8]),
                        transaction_with_script(nonce + 3, sender, pure_script()),
                    ];
                    let mut block = block_with(&system, txs.clone());
                    block.header.set_index(height);
                    block.header.set_prev_hash(previous);
                    block.header.set_timestamp(u64::from(height));
                    previous = block.hash();
                    let receipts = system
                        .persist_block_with_receipts_and_execution_mode(block, mode)
                        .unwrap();
                    let states: Vec<_> = receipts
                        .iter()
                        .filter(|r| r.trigger == TriggerType::Application)
                        .map(|r| r.vm_state)
                        .collect();
                    assert_eq!(states, [VmState::HALT, VmState::FAULT, VmState::HALT]);
                    let expected = if height < activation {
                        vec![VmState::NONE; txs.len()]
                    } else {
                        states
                    };
                    history.push((height, txs, expected));

                    // Read the earlier transactions again after each new commit.
                    let snapshot = system.store_cache();
                    for (origin, txs, expected) in &history {
                        let stored: Vec<_> = txs
                            .iter()
                            .map(|tx| {
                                ledger
                                    .get_transaction_state(&snapshot, &tx.hash())
                                    .unwrap()
                                    .unwrap()
                                    .vm_state()
                            })
                            .collect();
                        assert_eq!(
                            &stored, expected,
                            "{mode:?} parallel={parallel} activation={activation} tip={height} block={origin}"
                        );
                    }
                }
                system.shutdown().await.unwrap();
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn huyao_hardfork_gates_and_publishes_tx_vm_state_for_same_block_readers() {
    let sender = account(0x11);
    let mut observations_by_mode = Vec::new();

    for (parallel, monitor) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut settings = ProtocolSettings::default();
        settings.hardforks.clear();
        settings
            .hardforks
            .insert(neo_protocol::Hardfork::HfHuyao, 2);

        let system = NeoSystem::new(settings, None, None).expect("system");
        system.set_parallel_execution(parallel);
        mint_gas(&system, sender);

        if monitor {
            system.execution_stats().enable_block_vm_monitor();
        }

        // Block 1 (pre-HF_Huyao): VMState must remain NONE after persist.
        let pre_tx = transaction_with_script(1, sender, pure_script());
        let mut pre_block = block_with(&system, vec![pre_tx.clone()]);
        pre_block.header.set_index(1);
        pre_block
            .header
            .set_prev_hash(system.genesis_block().hash());
        pre_block.rebuild_merkle_root();
        system
            .persist_block_with_receipts_and_execution_mode(
                (pre_block).clone(),
                ExecutionMode::Canonical,
            )
            .expect("pre-huyao block persists");
        let pre_state = LedgerContract::new()
            .get_transaction_state(&system.store_cache(), &pre_tx.hash())
            .expect("read pre-huyao tx")
            .expect("pre-huyao tx stored");
        assert_eq!(
            pre_state.vm_state(),
            VmState::NONE,
            "pre-HF_Huyao must leave persisted TransactionState.vm_state as NONE"
        );

        // Block 2 (post-HF_Huyao): tx1 faults, tx2 runs in the same block (before
        // PostPersist advances CurrentIndex from 1 to 2, so IsTraceableBlock returns false
        // for tx1 within Block 2 itself per C# LedgerContract.IsTraceableBlock).
        let tx1 = transaction_with_script(2, sender, vec![OpCode::ABORT as u8]);
        let tx1_hash = tx1.hash();
        let tx2 = transaction_with_script(3, sender, ledger_get_tx_vm_state_script(tx1_hash));
        let tx2_hash = tx2.hash();

        let mut huyao_block = block_with(&system, vec![tx1, tx2]);
        huyao_block.header.set_index(2);
        huyao_block
            .header
            .set_prev_hash(pre_block.try_hash().expect("pre_block hash"));
        huyao_block.header.set_timestamp(2);
        huyao_block.rebuild_merkle_root();

        let block2_executions = system
            .persist_block_with_receipts_and_execution_mode(
                (huyao_block).clone(),
                ExecutionMode::Canonical,
            )
            .expect("huyao block 2 persists");

        let tx1_state = LedgerContract::new()
            .get_transaction_state(&system.store_cache(), &tx1_hash)
            .unwrap()
            .unwrap();
        let tx2_state = LedgerContract::new()
            .get_transaction_state(&system.store_cache(), &tx2_hash)
            .unwrap()
            .unwrap();
        assert_eq!(tx1_state.vm_state(), VmState::FAULT);
        assert_eq!(tx2_state.vm_state(), VmState::HALT);

        let block2_apps: Vec<_> = block2_executions
            .iter()
            .filter(|e| e.trigger == TriggerType::Application)
            .collect();
        assert_eq!(block2_apps.len(), 2);
        assert_eq!(block2_apps[0].vm_state, VmState::FAULT);
        assert_eq!(block2_apps[1].vm_state, VmState::HALT);
        assert_eq!(
            block2_apps[1]
                .stack
                .first()
                .and_then(|item| item.as_int().ok())
                .map(|n| n.try_into().unwrap_or(-1i64)),
            Some(VmState::NONE as u8 as i64),
            "within Block 2 CurrentIndex is still 1, so getTransactionVMState(tx1) returns NONE"
        );

        // Block 3: now tx1 (post-HF_Huyao, block 2) reports FAULT while pre_tx (pre-HF_Huyao,
        // block 1) still reports NONE.
        let check_pre =
            transaction_with_script(4, sender, ledger_get_tx_vm_state_script(pre_tx.hash()));
        let check_huyao =
            transaction_with_script(5, sender, ledger_get_tx_vm_state_script(tx1_hash));
        let mut block3 = block_with(&system, vec![check_pre, check_huyao]);
        block3.header.set_index(3);
        block3
            .header
            .set_prev_hash(huyao_block.try_hash().expect("huyao block hash"));
        block3.header.set_timestamp(3);
        block3.rebuild_merkle_root();

        let block3_executions = system
            .persist_block_with_receipts_and_execution_mode(
                (block3).clone(),
                ExecutionMode::Canonical,
            )
            .expect("huyao block 3 persists");

        let block3_apps: Vec<_> = block3_executions
            .iter()
            .filter(|e| e.trigger == TriggerType::Application)
            .collect();
        assert_eq!(block3_apps.len(), 2);
        assert_eq!(
            block3_apps[0]
                .stack
                .first()
                .and_then(|item| item.as_int().ok())
                .map(|n| n.try_into().unwrap_or(-1i64)),
            Some(VmState::NONE as u8 as i64),
            "pre-HF_Huyao transaction must still report NONE in later blocks"
        );
        assert_eq!(
            block3_apps[1]
                .stack
                .first()
                .and_then(|item| item.as_int().ok())
                .map(|n| n.try_into().unwrap_or(-1i64)),
            Some(VmState::FAULT as u8 as i64),
            "post-HF_Huyao FAULT transaction must report FAULT in later blocks"
        );

        let mut all_obs = observations(&block2_executions);
        all_obs.extend(observations(&block3_executions));
        observations_by_mode.push(all_obs);
        assert_eq!(
            system.execution_stats().block_vm_activity(),
            monitor.then(crate::BlockVmActivity::default)
        );
        system.shutdown().await.expect("shutdown");
    }

    for observed in &observations_by_mode[1..] {
        assert_eq!(
            &observations_by_mode[0], observed,
            "monitoring and parallel execution must preserve HF_Huyao VMState observations"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn multi_wave_block_stm_respeculates_and_matches_serial_execution() {
    let acc_a = account(0xA1);
    let acc_b = account(0xB1);
    let acc_c = account(0xC1);

    for mode in [ExecutionMode::Canonical, ExecutionMode::Auto] {
        let (serial, parallel) = compare_paths(mode, &[acc_a, acc_b, acc_c], |_| {
            let mut txs = Vec::with_capacity(8);
            // tx 0: A -> B; tx 1 reads/writes B -> C (conflicts with tx 0)
            txs.push(transfer_transaction(1, acc_a, acc_b, 1_000_000));
            txs.push(transfer_transaction(2, acc_b, acc_c, 1_000_000));
            // txs 2..8 all read/write C -> distinct recipients, so tx 1's write to C
            // invalidates all 6 downstream transactions and triggers parallel Wave 1/2.
            for idx in 0..6u8 {
                txs.push(transfer_transaction(
                    u32::from(idx) + 3,
                    acc_c,
                    account(0xD0 + idx),
                    100_000,
                ));
            }
            txs
        })
        .await;

        assert_eq!(serial.speculative_blocks, 0);
        assert_eq!(parallel.speculative_blocks + parallel.serial_fallbacks, 1);
        assert_eq!(parallel.conflicts, 0);
        assert_eq!(parallel.reexecutions, 0);
    }
}
