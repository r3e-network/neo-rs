//! System-wired adapter around [`neo_execution::stateless`].
//!
//! Supplies [`SystemEngineFactory`] so full nodes and existing tests can run
//! stateless block execution and minimal-witness trimming via a single call
//! while the core kernel lives cleanly in `neo-execution` (zero `neo-system`,
//! Tokio, networking, or MDBX coupling).

use std::sync::Arc;

use neo_execution::application_engine::NativeContractsCache;
use neo_execution::application_engine::execution_strategy::ExecutionMode;
use neo_execution::default_native_services;
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Block;
use parking_lot::Mutex;

pub use neo_execution::stateless::{
    BlockExecutionWitness, STATE_ROOT_STORAGE_ID, StatelessBlockOutput, StatelessError,
    execute_block_stateless_with_engines,
};

use super::engine_port::SystemEngineFactory;
use super::{ExecutionRecorder, ExecutionStats};

fn build_system_engines(settings: &ProtocolSettings) -> SystemEngineFactory {
    let recorder = Arc::new(ExecutionRecorder::default());
    recorder.set_materialize_executed(false);
    SystemEngineFactory {
        settings: Arc::new(settings.clone()),
        native_services: default_native_services(),
        native_method_cache: Arc::new(Mutex::new(NativeContractsCache::default())),
        native_engine_pool: None,
        tx_overlay_pool: None,
        recorder,
        execution_mode: ExecutionMode::Canonical,
        stats: Arc::new(ExecutionStats::default()),
        hybrid_fast_ctx: std::sync::OnceLock::new(),
        state_reads_collector: None,
    }
}

/// Trims witness to the minimal MPT node subset read while executing lock.
pub fn trim_witness_for_block(
    settings: &ProtocolSettings,
    block: Block,
    witness: &BlockExecutionWitness,
) -> Result<(BlockExecutionWitness, StatelessBlockOutput), StatelessError> {
    let engines = build_system_engines(settings);
    witness.trim_for_block_with_engines(block, &engines)
}

/// Executes lock strictly against the cryptographically verified witness
/// using the canonical [SystemEngineFactory] without disk I/O or networking.
pub fn execute_block_stateless(
    settings: &ProtocolSettings,
    block: Block,
    witness: &BlockExecutionWitness,
) -> Result<StatelessBlockOutput, StatelessError> {
    let engines = build_system_engines(settings);
    execute_block_stateless_with_engines(block, witness, &engines)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::NeoSystem;
    use crate::state_service::{StateServiceSettings, UnhandledExceptionPolicy};
    use neo_primitives::UInt160;
    use neo_protocol::payloads::Header;
    use neo_protocol::witness::Witness;
    use neo_storage::persistence::SeekDirection;

    #[tokio::test(flavor = "multi_thread")]
    async fn stateless_executor_matches_full_node_and_rejects_tampered_or_missing_nodes() {
        let settings = ProtocolSettings::mainnet();
        let state_settings = StateServiceSettings {
            full_state: false,
            path: String::new(),
            network: settings.network,
            auto_verify: false,
            max_find_result_items: 100,
            exception_policy: UnhandledExceptionPolicy::StopPlugin,
        };
        let system =
            NeoSystem::new_with_state_service(settings.clone(), None, None, Some(state_settings))
                .expect("full node");
        let handlers = system.state_commit_handlers().expect("state handlers");
        let genesis = system.genesis_block();
        let root0 = handlers.get_state_root(0).expect("root 0").root_hash;

        // Snapshot full pre-state before block 1.
        let snapshot = system.store().snapshot();
        let all_pre: Vec<(Vec<u8>, Vec<u8>)> =
            snapshot.find(None, SeekDirection::Forward).collect();
        drop(snapshot);

        // Build block 1 (empty block with valid linkage).
        let mut header = Header::new();
        header.set_index(1);
        header.set_prev_hash(genesis.hash());
        header.set_next_consensus(UInt160::zero());
        header.set_timestamp(genesis.timestamp() + 15_000);
        header.witness = Witness::new();
        let block1 = Block {
            header,
            transactions: Vec::new(),
        };

        let full_witness = BlockExecutionWitness::from_pre_state_entries(all_pre, root0)
            .expect("build pre-state witness");
        let (minimal_witness, stateless_out) =
            trim_witness_for_block(&settings, block1.clone(), &full_witness).expect("trim witness");
        // Verify deterministic wire round-trip and strict rejection of bad frames.
        let encoded = minimal_witness.encode().expect("encode witness");
        let decoded = BlockExecutionWitness::decode(&encoded).expect("decode witness");
        assert_eq!(decoded, minimal_witness);
        let mut with_trailing = encoded.clone();
        with_trailing.push(0);
        assert!(BlockExecutionWitness::decode(&with_trailing).is_err());
        let mut bad_magic = encoded;
        bad_magic[0] ^= 0xFF;
        assert!(BlockExecutionWitness::decode(&bad_magic).is_err());
        assert!(
            !minimal_witness.nodes.is_empty(),
            "minimal witness must include touched MPT nodes"
        );
        assert!(
            minimal_witness.nodes.len() <= full_witness.nodes.len(),
            "trimmed witness must not grow"
        );

        // Re-execute strictly from the minimal witness (no extra nodes).
        let verified_out = execute_block_stateless(&settings, block1.clone(), &minimal_witness)
            .expect("execute from minimal witness");
        assert_eq!(verified_out.post_state_root, stateless_out.post_state_root);

        // Compare bit-for-bit against the real full node's PathTrie StateRoot.
        system
            .persist_block(block1.clone())
            .expect("full persist block 1");
        let expected_root1 = handlers.get_state_root(1).expect("root 1").root_hash;
        assert_eq!(
            verified_out.post_state_root, expected_root1,
            "stateless executor post-state root must match full node"
        );
        assert!(
            verified_out.receipts.len() >= 2,
            "OnPersist + PostPersist receipts"
        );

        // Tamper 1 bit in a node -> must fail closed.
        let mut tampered = minimal_witness.clone();
        tampered.nodes[0][0] ^= 0x01;
        assert!(execute_block_stateless(&settings, block1.clone(), &tampered).is_err());

        // Drop EVERY individual required node -> every omission must fail closed.
        for idx in 0..minimal_witness.nodes.len() {
            let mut dropped = minimal_witness.clone();
            dropped.nodes.swap_remove(idx);
            assert!(
                execute_block_stateless(&settings, block1.clone(), &dropped).is_err(),
                "dropping required node {idx} must fail closed"
            );
        }

        system.shutdown().await.expect("shutdown");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stateless_executor_matches_full_node_on_transaction_bearing_block() {
        use neo_primitives::WitnessScope;
        use neo_protocol::payloads::{Signer, Transaction};
        use neo_vm::{OpCode, VmState};

        let settings = ProtocolSettings::mainnet();
        let state_settings = StateServiceSettings {
            full_state: false,
            path: String::new(),
            network: settings.network,
            auto_verify: false,
            max_find_result_items: 100,
            exception_policy: UnhandledExceptionPolicy::StopPlugin,
        };
        let system =
            NeoSystem::new_with_state_service(settings.clone(), None, None, Some(state_settings))
                .expect("full node");
        let handlers = system.state_commit_handlers().expect("state handlers");
        let genesis = system.genesis_block();
        let root0 = handlers.get_state_root(0).expect("root 0").root_hash;

        // Build a real funded transaction from the genesis standby-validator BFT
        // multisig account executing `PUSH1; PUSH1; ADD; RET` inside ApplicationEngine,
        // exercising real OnPersist GAS fee deduction and post-state MPT updates.
        let bft_sender = neo_execution::native::helpers::NativeHelpers::get_bft_address(
            &settings.standby_validators(),
        );
        let mut tx = Transaction::new();
        tx.set_version(0);
        tx.set_nonce(42);
        tx.set_system_fee(1_000_000);
        tx.set_network_fee(100_000);
        tx.set_valid_until_block(100);
        tx.set_signers(vec![Signer::new(bft_sender, WitnessScope::NONE)]);
        tx.set_attributes(Vec::new());
        tx.set_script(vec![
            OpCode::PUSH1 as u8,
            OpCode::PUSH1 as u8,
            OpCode::ADD as u8,
            OpCode::RET as u8,
        ]);
        tx.set_witnesses(vec![Witness::empty()]);
        let tx_hash = tx.hash();

        let mut header = Header::new();
        header.set_index(1);
        header.set_prev_hash(genesis.hash());
        header.set_merkle_root(tx_hash);
        header.set_next_consensus(UInt160::zero());
        header.set_timestamp(genesis.timestamp() + 15_000);
        header.witness = Witness::new();
        let block1 = Block {
            header,
            transactions: vec![tx],
        };

        // Capture pre-state before block 1 executes.
        let snapshot = system.store().snapshot();
        let all_pre: Vec<(Vec<u8>, Vec<u8>)> =
            snapshot.find(None, SeekDirection::Forward).collect();
        drop(snapshot);

        let full_witness = BlockExecutionWitness::from_pre_state_entries(all_pre, root0)
            .expect("build pre-state witness");
        let (minimal_witness, stateless_out) =
            trim_witness_for_block(&settings, block1.clone(), &full_witness)
                .expect("trim witness for tx block");
        let replayed_out = execute_block_stateless(&settings, block1.clone(), &minimal_witness)
            .expect("replay tx block statelessly");
        assert_eq!(replayed_out.post_state_root, stateless_out.post_state_root);

        // Compare receipts and StateRoot bit-for-bit against the full node.
        let full_executed = system
            .persist_block_with_receipts_and_execution_mode(
                block1.clone(),
                ExecutionMode::Canonical,
            )
            .expect("full persist tx block");
        let expected_root1 = handlers.get_state_root(1).expect("root 1").root_hash;
        assert_eq!(
            replayed_out.post_state_root, expected_root1,
            "tx block post-state root must match full node"
        );
        assert_eq!(replayed_out.receipts.len(), 3);
        let app_stateless = &replayed_out.receipts[1];
        let app_full = full_executed
            .iter()
            .find(|e| e.trigger == neo_primitives::TriggerType::Application)
            .expect("full app receipt");
        assert_eq!(app_stateless.vm_state, VmState::HALT);
        assert_eq!(app_stateless.vm_state, app_full.vm_state);
        assert_eq!(app_stateless.gas_consumed, app_full.gas_consumed);
        assert!(
            !replayed_out.changeset.is_empty(),
            "fee-bearing tx block must emit real non-ledger storage changes"
        );

        let nzki = minimal_witness
            .encode_zk_guest_input(block1.hash(), &replayed_out.changeset)
            .expect("encode NZKI guest input");
        assert_eq!(&nzki[0..4], b"NZKI");
        assert_eq!(nzki[4], 1);
        if let Ok(path) = std::env::var("NEO_ZK_EXPORT_NZKI") {
            let meta = format!(
                "block_hash={} pre_root={} post_root={} mutations={} witness_nodes={}\n",
                hex_lower(block1.hash().as_ref()),
                hex_lower(replayed_out.pre_state_root.as_ref()),
                hex_lower(replayed_out.post_state_root.as_ref()),
                replayed_out.changeset.len(),
                minimal_witness.nodes.len(),
            );
            std::fs::write(&path, &nzki).expect("write NEO_ZK_EXPORT_NZKI");
            std::fs::write(format!("{path}.meta"), meta).expect("write NEO_ZK_EXPORT_NZKI.meta");
        }

        // Corrupting the node blob rejects execution cleanly.
        let mut bad = minimal_witness;
        bad.nodes[0].push(0xFF);
        assert!(execute_block_stateless(&settings, block1, &bad).is_err());

        system.shutdown().await.expect("shutdown");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stateless_exports_zk_v2_and_chained_nzkb_batch_matching_full_node() {
        use neo_execution::stateless::{ZkTxExecutionRecord, encode_zk_batch_frame};
        use neo_primitives::WitnessScope;
        use neo_protocol::payloads::{Signer, Transaction};
        use neo_vm::{OpCode, VmState};

        let settings = ProtocolSettings::mainnet();
        let state_settings = StateServiceSettings {
            full_state: false,
            path: String::new(),
            network: settings.network,
            auto_verify: false,
            max_find_result_items: 100,
            exception_policy: UnhandledExceptionPolicy::StopPlugin,
        };
        let system =
            NeoSystem::new_with_state_service(settings.clone(), None, None, Some(state_settings))
                .expect("full node");
        let handlers = system.state_commit_handlers().expect("state handlers");
        let genesis = system.genesis_block();
        let bft_sender = neo_execution::native::helpers::NativeHelpers::get_bft_address(
            &settings.standby_validators(),
        );

        let make_tx = |nonce: u32, script: Vec<u8>| {
            let mut tx = Transaction::new();
            tx.set_version(0);
            tx.set_nonce(nonce);
            tx.set_system_fee(1_000_000);
            tx.set_network_fee(100_000);
            tx.set_valid_until_block(100);
            tx.set_signers(vec![Signer::new(bft_sender, WitnessScope::NONE)]);
            tx.set_attributes(Vec::new());
            tx.set_script(script);
            tx.set_witnesses(vec![Witness::empty()]);
            tx
        };
        let make_block =
            |index: u32, prev_hash: neo_primitives::UInt256, ts: u64, tx: Transaction| {
                let mut header = Header::new();
                header.set_index(index);
                header.set_prev_hash(prev_hash);
                header.set_merkle_root(tx.hash());
                header.set_next_consensus(UInt160::zero());
                header.set_timestamp(ts);
                header.witness = Witness::new();
                Block {
                    header,
                    transactions: vec![tx],
                }
            };

        let script1 = vec![
            OpCode::PUSH1 as u8,
            OpCode::PUSH1 as u8,
            OpCode::ADD as u8,
            OpCode::RET as u8,
        ];
        // Loop summing 1..=5 then calling ADD(sum, 7) -> 22.
        let script2 = vec![
            0x57, 0x02, 0x00, // INITSLOT 2 locals, 0 args
            0x10, 0x70, // sum = 0
            0x11, 0x71, // i = 1
            0x68, 0x69, 0x9E, 0x70, // sum += i
            0x69, 0x9C, 0x71, // i += 1
            0x69, 0x15, 0x32, 0xF7, // while i <= 5
            0x68, 0x17, 0x34, 0x03, // PUSH sum; PUSH 7; CALL +3
            0x40, // RET
            0x9E, 0x40, // ADD; RET
        ];

        // Capture & execute Block 1.
        let tx1 = make_tx(101, script1.clone());
        let block1 = make_block(1, genesis.hash(), genesis.timestamp() + 15_000, tx1.clone());
        let root0 = handlers.get_state_root(0).expect("root 0").root_hash;
        let snap0 = system.store().snapshot();
        let pre0: Vec<(Vec<u8>, Vec<u8>)> = snap0.find(None, SeekDirection::Forward).collect();
        drop(snap0);
        let full_w1 = BlockExecutionWitness::from_pre_state_entries(pre0, root0).expect("w1");
        let (min_w1, out1) =
            trim_witness_for_block(&settings, block1.clone(), &full_w1).expect("trim b1");
        system
            .persist_block(block1.clone())
            .expect("persist block 1");
        let root1 = handlers.get_state_root(1).expect("root 1").root_hash;
        assert_eq!(out1.post_state_root, root1);

        // Capture & execute Block 2.
        let tx2 = make_tx(102, script2.clone());
        let block2 = make_block(2, block1.hash(), genesis.timestamp() + 30_000, tx2.clone());
        let snap1 = system.store().snapshot();
        let pre1: Vec<(Vec<u8>, Vec<u8>)> = snap1.find(None, SeekDirection::Forward).collect();
        drop(snap1);
        let full_w2 = BlockExecutionWitness::from_pre_state_entries(pre1, root1).expect("w2");
        let (min_w2, out2) =
            trim_witness_for_block(&settings, block2.clone(), &full_w2).expect("trim b2");
        system
            .persist_block(block2.clone())
            .expect("persist block 2");
        let root2 = handlers.get_state_root(2).expect("root 2").root_hash;
        assert_eq!(out2.post_state_root, root2);

        let app1 = &out1.receipts[1];
        let app2 = &out2.receipts[1];
        assert_eq!(app1.vm_state, VmState::HALT);
        assert_eq!(app2.vm_state, VmState::HALT);

        // Exact pre-Huyao femtoGAS for both scripts at ExecFeeFactor = 30.
        let exec_fee_factor = 30u32;
        let expected_gas1_femto = 300_000u128; // PUSH1(1)+PUSH1(1)+ADD(8)+RET(0) = 10 * 30 * 1000
        assert_eq!(
            (app1.gas_consumed as u128) * 1_000,
            expected_gas1_femto,
            "Block 1 gas must match ApplicationEngine bit-for-bit"
        );

        let nzki1 = min_w1
            .encode_zk_v2_guest_input(
                block1.hash(),
                exec_fee_factor,
                &[ZkTxExecutionRecord {
                    tx_hash: tx1.hash(),
                    gas_limit_datoshi: tx1.system_fee() as u64,
                    script: script1,
                    expected_vm_state: 1,
                    expected_gas_femto: expected_gas1_femto,
                }],
                &out1.changeset,
            )
            .expect("encode b1 v2");

        // Exact gas_femto for script2 straight from Neo N3 OPCODE_PRICE_TABLE:
        // INITSLOT(64)+PUSH0(1)+STLOC0(2)+PUSH1(1)+STLOC1(2) = 70
        // 5 * (LDLOC0(2)+LDLOC1(2)+ADD(8)+STLOC0(2)+LDLOC1(2)+INC(4)+STLOC1(2)+LDLOC1(2)+PUSH5(1)+JMPLE(2)) = 135
        // LDLOC0(2)+PUSH7(1)+CALL(512)+ADD(8)+RET(0)+RET(0) = 523
        // Total = 728 units * 30 * 1000 = 21_840_000 femtoGAS (21_840 picoGAS).
        let units2_iter = {
            let init = 64 + 1 + 2 + 1 + 2;
            let iter = (2 + 2 + 8 + 2) + (2 + 4 + 2) + (2 + 1 + 2);
            let tail = 2 + 1 + 512 + 8;
            (init + 5 * iter + tail) as u128
        };
        let expected_gas2_femto = units2_iter * u128::from(exec_fee_factor) * 1_000;
        assert_eq!(
            (app2.gas_consumed as u128) * 1_000,
            expected_gas2_femto,
            "Block 2 gas must match ApplicationEngine bit-for-bit"
        );
        let nzki2 = min_w2
            .encode_zk_v2_guest_input(
                block2.hash(),
                exec_fee_factor,
                &[ZkTxExecutionRecord {
                    tx_hash: tx2.hash(),
                    gas_limit_datoshi: tx2.system_fee() as u64,
                    script: script2,
                    expected_vm_state: 1,
                    expected_gas_femto: expected_gas2_femto,
                }],
                &out2.changeset,
            )
            .expect("encode b2 v2");
        let nzkb = encode_zk_batch_frame(&[nzki1.clone(), nzki2.clone()]).expect("encode nzkb");
        assert_eq!(&nzkb[0..4], b"NZKB");

        if let Ok(dir) = std::env::var("NEO_ZK_EXPORT_DIR") {
            let dir = std::path::Path::new(&dir);
            std::fs::create_dir_all(dir).expect("mkdir export dir");
            std::fs::write(dir.join("mainnet_block1_v2.nzki"), &nzki1).expect("write b1");
            std::fs::write(dir.join("mainnet_block2_v2.nzki"), &nzki2).expect("write b2");
            std::fs::write(dir.join("mainnet_blocks_1_2.nzkb"), &nzkb).expect("write nzkb");
            let meta = format!(
                "b1_hash={} root0={} root1={} root2={} gas1_raw={} gas2_raw={} gas1_femto={} gas2_femto={} b1_muts={} b2_muts={}\n",
                hex_lower(block1.hash().as_ref()),
                hex_lower(root0.as_ref()),
                hex_lower(root1.as_ref()),
                hex_lower(root2.as_ref()),
                app1.gas_consumed,
                app2.gas_consumed,
                expected_gas1_femto,
                expected_gas2_femto,
                out1.changeset.len(),
                out2.changeset.len(),
            );
            std::fs::write(dir.join("meta.txt"), meta).expect("write meta");
        }

        system.shutdown().await.expect("shutdown");
    }

    fn hex_lower(bytes: &[u8]) -> String {
        use std::fmt::Write;
        let mut out = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            let _ = write!(&mut out, "{b:02x}");
        }
        out
    }
}
