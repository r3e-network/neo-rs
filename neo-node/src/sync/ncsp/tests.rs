//! Unit, stateful parity and rejection tests for NCSP packages.

#[path = "tests/indexed.rs"]
pub(super) mod indexed_cases;
mod pending_oracle;
mod publication;

use super::*;
use neo_execution::LedgerContract;
use neo_execution::native::helpers::NativeHelpers;
use neo_execution::native::ledger_contract::HashOrIndex;
use neo_primitives::constants::TESTNET_MAGIC;
use neo_primitives::{UInt160, UInt256, WitnessScope};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::signer::Signer;
use neo_protocol::payloads::{Block, Header, Transaction};
use neo_protocol::signing_data::get_sign_data_vec;
use neo_protocol::witness::Witness;
use neo_storage::persistence::ReadOnlyStoreGeneric;
use neo_storage::persistence::providers::MemoryStoreProvider;
use neo_storage::persistence::{Store, StoreProvider};
use neo_system::NeoSystem;
use neo_system::state_service::StateServiceSettings;
use neo_system::state_service::commit_handlers::read_state_root_record;
use neo_vm::{OpCode, ScriptBuilder};
use neo_wallets::KeyPair;
use std::sync::Arc;

fn isolate_ncsp_trust_env() {
    // Operator pins from a live CDN import must not leak into mock-height tests.
    // SAFETY: these variables are process-local to the test binary.
    unsafe {
        std::env::remove_var("NEO_TRUSTED_STATE_ROOT");
        std::env::remove_var("NEO_NCSP_ML_DSA_PUBKEY");
        std::env::remove_var("NEO_NCSP_STATE_ROOT_RPC");
        std::env::remove_var("NEO_REFERENCE_ROOTS_RPC");
    }
}

pub(super) fn make_single_validator_settings() -> (ProtocolSettings, KeyPair, UInt160) {
    let mut secret_bytes = [0u8; 32];
    secret_bytes[31] = 7;
    let key_pair = KeyPair::from_private_key(&secret_bytes).expect("key pair");
    let pk = key_pair.get_public_key_point().expect("ecpoint");
    let bft_addr = NativeHelpers::get_bft_address(std::slice::from_ref(&pk));

    let mut settings = ProtocolSettings::testnet();
    settings.network = TESTNET_MAGIC;
    settings.validators_count = 1;
    settings.standby_committee = vec![pk];
    settings.hardforks.clear();
    (settings, key_pair, bft_addr)
}

fn sign_header_witness(header: &Header, network: u32, key_pair: &KeyPair) -> Witness {
    let pk = key_pair.get_public_key_point().expect("pk");
    let sign_data = get_sign_data_vec(header, network).expect("sign data");
    let sig_bytes = key_pair.sign(&sign_data).expect("sign");

    let mut inv_sb = ScriptBuilder::new();
    inv_sb.emit_push_byte_array(&sig_bytes);
    let ver_script = neo_execution::contract::Contract::create_multi_sig_redeem_script(1, &[pk]);
    Witness::new_with_scripts(inv_sb.to_array(), ver_script)
}

fn assert_live_root_indices(system: &NeoSystem, height: u32) {
    let view = system.try_read_snapshot().unwrap();
    let local = neo_system::state_service::commit_handlers::read_local_root_cursor(&view).unwrap();
    let signed = neo_system::state_service::read_validated_root_cursor(&view).unwrap();
    assert_eq!(local, Some(height));
    assert_eq!(
        system.state_store_typed().unwrap().unwrap().root_indices(),
        (local, signed),
        "getstateheight must match the durable cursors without a restart"
    );
}

fn make_test_system(settings: ProtocolSettings) -> Arc<NeoSystem> {
    test_system_with_history(settings, false)
}

fn test_system_with_history(settings: ProtocolSettings, full_state: bool) -> Arc<NeoSystem> {
    test_system_with_provider(settings, full_state, Arc::new(MemoryStoreProvider::new()))
}

fn test_system_with_provider(
    settings: ProtocolSettings,
    full_state: bool,
    provider: Arc<dyn StoreProvider>,
) -> Arc<NeoSystem> {
    let state_settings = StateServiceSettings {
        full_state,
        path: String::new(),
        network: settings.network,
        auto_verify: false,
        max_find_result_items: 100,
        exception_policy: neo_primitives::UnhandledExceptionPolicy::StopNode,
    };
    NeoSystem::new_with_state_service(settings, Some(provider), None, Some(state_settings))
        .expect("system")
}

fn make_empty_block(prev: UInt256, index: u32, ts: u64, next_cons: UInt160) -> Block {
    let header = Header::from_parts(
        0,
        prev,
        UInt256::zero(),
        ts,
        u64::from(index).wrapping_mul(0x9E37_79B9),
        index,
        0,
        next_cons,
        Witness::new(),
        None,
    );
    Block {
        header,
        transactions: Vec::new(),
    }
}

fn make_nop_tx_block(
    prev: UInt256,
    index: u32,
    ts: u64,
    next_cons: UInt160,
    sender: UInt160,
    network: u32,
    key_pair: &KeyPair,
) -> Block {
    let mut tx = Transaction::new();
    tx.set_version(0);
    tx.set_nonce(index.wrapping_add(100));
    tx.set_system_fee(100_000);
    tx.set_network_fee(1_000_000);
    tx.set_valid_until_block(index + 100);
    tx.set_script(vec![OpCode::RET.byte()]);
    tx.add_signer(Signer::new(sender, WitnessScope::CALLED_BY_ENTRY));
    let pk = key_pair.get_public_key_point().expect("pk");
    let sign_data = get_sign_data_vec(&tx, network).expect("tx sign data");
    let sig_bytes = key_pair.sign(&sign_data).expect("tx sign");
    let mut inv_sb = ScriptBuilder::new();
    inv_sb.emit_push_byte_array(&sig_bytes);
    let ver_script = neo_execution::contract::Contract::create_multi_sig_redeem_script(1, &[pk]);
    tx.add_witness(Witness::new_with_scripts(inv_sb.to_array(), ver_script));

    let merkle = neo_cryptography::MerkleTree::compute_root(&[tx.hash()]).expect("merkle");
    let header = Header::from_parts(
        0,
        prev,
        merkle,
        ts,
        u64::from(index).wrapping_add(999),
        index,
        0,
        next_cons,
        Witness::new(),
        None,
    );
    Block {
        header,
        transactions: vec![tx],
    }
}

fn build_hybrid_chain(
    settings: &ProtocolSettings,
    key_pair: &KeyPair,
    bft_addr: UInt160,
) -> (Arc<NeoSystem>, Vec<Block>) {
    let src = make_test_system(settings.clone());
    let genesis = src.genesis_block();
    let mut prev = genesis.hash();
    let mut ts = genesis.header.timestamp();
    let mut blocks = Vec::new();
    // 1..=60 with tx blocks at 10 and 48 (crossing ancient empty spans + traceable window 40..=60).
    for h in 1..=60u32 {
        ts += 15_000;
        let mut block = if h == 10 || h == 48 {
            make_nop_tx_block(prev, h, ts, bft_addr, bft_addr, settings.network, key_pair)
        } else {
            make_empty_block(prev, h, ts, bft_addr)
        };
        if h == 60 {
            block.header.witness = sign_header_witness(&block.header, settings.network, key_pair);
        }
        prev = block.hash();
        src.persist_block(block.clone())
            .expect("persist source block");
        blocks.push(block);
    }
    (src, blocks)
}

#[tokio::test]
async fn ncsp_v3_failed_tail_export_preserves_the_last_package() {
    let (settings, key, address) = make_single_validator_settings();
    let cutoff = make_test_system(settings.clone());
    let tip = make_test_system(settings.clone());
    let fork = make_test_system(settings.clone());
    let genesis = cutoff.genesis_block();
    let time = genesis.header.timestamp() + 15_000;
    let signed = |prev, height, timestamp| {
        let mut block = make_empty_block(prev, height, timestamp, address);
        block.header.witness = sign_header_witness(&block.header, settings.network, &key);
        block
    };
    let first = signed(genesis.hash(), 1, time);
    let second = signed(first.hash(), 2, time + 15_000);
    fork.persist_block(signed(genesis.hash(), 1, time + 1))
        .unwrap();
    cutoff.persist_block(first.clone()).unwrap();
    tip.persist_block(first).unwrap();
    tip.persist_block(second).unwrap();

    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("latest.ncsp");
    let export = |src: &NeoSystem, height| {
        export_ncsp_v3(
            src.store().as_ref(),
            tip.store().as_ref(),
            None,
            &settings,
            ExportNcspV3Options {
                cutoff_height: 1,
                tip_height: height,
                traceable_window: None,
                zstd_level: 3,
                token_holder_hints: Vec::new(),
            },
            &out,
        )
    };
    export(&cutoff, 1).expect("publish the first checkpoint");
    let original = std::fs::read(&out).unwrap();
    // A different cutoff is only detected while writing the final section.
    let err = export(&fork, 2).expect_err("mismatched tail");
    assert!(err.to_string().contains("tail hash chain broken"), "{err}");
    assert_eq!(std::fs::read(&out).expect("prior snapshot"), original);
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
    let report = export(&cutoff, 2).expect("replace with a valid checkpoint");
    assert_eq!(report.tail_blocks, 1);
    let mut file = std::fs::File::open(&out).unwrap();
    let (_, manifest) = format::read_v3_manifest(&mut file).unwrap();
    assert_eq!(manifest.tip_height, 2);
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn ncsp_v3_rejects_legacy_v1_and_v2_version_headers() {
    isolate_ncsp_trust_env();
    let (settings, signing_key, bft_addr) = make_single_validator_settings();
    let (src, _) = build_hybrid_chain(&settings, &signing_key, bft_addr);
    let tmp = tempfile::tempdir().expect("tempdir");
    let pkg = tmp.path().join("valid.v3.ncsp");
    export_ncsp_v3(
        src.store().as_ref(),
        src.store().as_ref(),
        None,
        &settings,
        ExportNcspV3Options {
            cutoff_height: 60,
            tip_height: 60,
            traceable_window: None,
            zstd_level: 3,
            token_holder_hints: Vec::new(),
        },
        &pkg,
    )
    .expect("export single-store v3");

    let original = std::fs::read(&pkg).expect("read v3 pkg");
    for legacy_ver in [1u8, 2u8] {
        let mut raw = original.clone();
        raw[4] = legacy_ver;
        let legacy_path = tmp.path().join(format!("legacy_v{legacy_ver}.ncsp"));
        std::fs::write(&legacy_path, &raw).expect("write legacy header");
        let dst = make_test_system(settings.clone());
        let err =
            import_ncsp_file(&dst, &legacy_path).expect_err("legacy v1/v2 header must be rejected");
        assert!(
            err.to_string().contains("unsupported NCSP version"),
            "unexpected error for v{legacy_ver}: {err}"
        );
        assert!(verify_ncsp_file_header(&legacy_path).is_err());
        dst.shutdown().await.expect("shutdown dst");
    }

    src.shutdown().await.expect("shutdown src");
}

#[test]
fn ncsp_v3_anchor_window_includes_tip_without_wrapping() {
    use super::state_snapshot::bootstrap::anchor_window_start;
    for tip in [1, 2, 3, u32::MAX - 1, u32::MAX] {
        assert_eq!(anchor_window_start(tip, 1, None).unwrap(), tip);
        assert_eq!(
            anchor_window_start(tip, 2, None).unwrap(),
            tip.saturating_sub(1).max(1)
        );
        assert!(anchor_window_start(tip, 2, Some(1)).is_err());
    }
}

#[test]
fn ncsp_v3_window_vm_states_follow_configured_huyao_at_each_height() {
    use super::format::{CutoffManifest, EpochRootAnchor};
    use super::state_snapshot::bootstrap::verify_window;
    use neo_protocol::Hardfork;
    use neo_vm::VmState;

    let (mut settings, key, bft) = make_single_validator_settings();
    settings.hardforks.insert(Hardfork::HfHuyao, 2);
    let genesis = make_empty_block(UInt256::zero(), 0, 123, bft);
    for height in 1..=3 {
        let tip = make_nop_tx_block(
            genesis.hash(),
            height,
            124,
            bft,
            bft,
            settings.network,
            &key,
        );
        let manifest = CutoffManifest {
            genesis_hash: genesis.hash(),
            cutoff_height: height,
            cutoff_header: tip.header.clone(),
            state_root: EpochRootAnchor {
                height,
                root_hash: UInt256::zero(),
                witness: None,
            },
            anchor_window_start: height,
            window_prev_hash: genesis.hash(),
        };
        for byte in [0, 1, 2, 3, 4, 255] {
            let blocks = [(genesis.clone(), vec![]), (tip.clone(), vec![byte])];
            let valid = if height == 1 {
                byte == VmState::NONE.to_byte()
            } else {
                matches!(byte, 1 | 2)
            };
            assert_eq!(
                verify_window(&manifest, &blocks, &settings).is_ok(),
                valid,
                "height {height} VM state {byte}"
            );
        }
    }
}

#[test]
fn ncsp_v3_anchor_headers_follow_the_live_unsigned_rules() {
    use super::format::{CutoffManifest, EpochRootAnchor};
    use super::state_snapshot::bootstrap::verify_window;
    let (settings, _, bft) = make_single_validator_settings();
    let genesis = make_empty_block(UInt256::zero(), 0, 123, bft);
    let mut first = make_empty_block(genesis.hash(), 1, 124, bft);
    first.header.set_version(1);
    let check = |height, ts, version, primary| {
        let mut tip = make_empty_block(first.hash(), height, ts, bft);
        tip.header.set_version(version);
        tip.header.set_primary_index(primary);
        let manifest = CutoffManifest {
            genesis_hash: genesis.hash(),
            cutoff_height: height,
            cutoff_header: tip.header.clone(),
            state_root: EpochRootAnchor {
                height,
                root_hash: UInt256::zero(),
                witness: None,
            },
            anchor_window_start: 1,
            window_prev_hash: genesis.hash(),
        };
        let blocks = [
            (genesis.clone(), vec![]),
            (first.clone(), vec![]),
            (tip, vec![]),
        ];
        verify_window(&manifest, &blocks, &settings)
    };
    check(2, 125, 1, 0).unwrap();
    assert!(check(2, 125, 0, 0).is_err(), "version rollback");
    assert!(check(2, 125, 2, 0).is_err(), "unknown version");
    assert!(check(3, 125, 1, 0).is_err(), "height gap");
    assert!(check(2, 124, 1, 0).is_err(), "equal timestamp");
    assert!(
        check(2, 125, 1, 1).is_err(),
        "primary outside validator set"
    );
}

#[tokio::test]
async fn ncsp_v3_restores_script_omission_and_resumes_v1_header_verification() {
    use neo_execution::ledger::{HEADER_VERIFY_GAS, verify_header_witness_v1};

    isolate_ncsp_trust_env();
    let (mut settings, key, bft) = make_single_validator_settings();
    settings.max_traceable_blocks = 6;
    let previous_key = KeyPair::from_private_key(&[0x22; 32]).expect("previous key");
    let previous_bft =
        NativeHelpers::get_bft_address(&[previous_key.get_public_key_point().unwrap()]);
    for rotate in [false, true] {
        let src = make_test_system(settings.clone());
        let genesis = src.genesis_block();
        let mut prev = genesis.hash();
        let make_next = |height, prev| {
            let timestamp = genesis.header.timestamp() + u64::from(height) * 15_000;
            // In the rotation case the outgoing set signs 2..=4. The post-state
            // at 4 already contains the incoming set, which signs from 5.
            let next = if rotate && height < 4 {
                previous_bft
            } else {
                bft
            };
            let signer = if rotate && (2..=4).contains(&height) {
                &previous_key
            } else {
                &key
            };
            let mut block = make_empty_block(prev, height, timestamp, next);
            if height >= 2 {
                block.header.set_version(1);
            }
            block.header.witness = sign_header_witness(&block.header, settings.network, signer);
            if height > 2 && !(rotate && height == 5) {
                block.header.witness.set_verification_script(Vec::new());
            }
            block
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("v1.ncsp");
        let ledger = LedgerContract::new();
        for h in 1..=9 {
            let block = make_next(h, prev);
            prev = block.hash();
            src.persist_block(block.clone()).expect("persist block");
            let check = if rotate {
                matches!(h, 4..=6)
            } else {
                matches!(h, 2 | 3 | 6 | 9)
            };
            if !check {
                continue;
            }
            export_ncsp_v3(
                src.store().as_ref(),
                src.store().as_ref(),
                None,
                &settings,
                ExportNcspV3Options {
                    cutoff_height: h,
                    tip_height: h,
                    traceable_window: None,
                    zstd_level: 3,
                    token_holder_hints: Vec::new(),
                },
                &path,
            )
            .expect("export v1 cutoff");
            let dst = make_test_system(settings.clone());
            import_ncsp_file(&dst, &path).expect("import v1 cutoff");
            let cache = dst.store_cache();
            let restored = ledger.get_trimmed_block(&cache, &prev).unwrap().unwrap();
            let scripted = ledger.get_last_header_with_script(&cache).unwrap().unwrap();
            // At 9 the first three blocks are clipped. The signer of block 4
            // is unknown, so the verified script can only be placed back to 5.
            let carrier = if h == 9 || (rotate && h >= 5) { 5 } else { 2 };
            let signer = if rotate && h == 4 {
                &previous_key
            } else {
                &key
            };
            let expected = sign_header_witness(&block.header, settings.network, signer);
            assert_eq!(
                scripted.witness.verification_script(),
                expected.verification_script()
            );
            assert_eq!(
                scripted.index(),
                carrier,
                "last scripted height at cutoff {h}"
            );
            assert_eq!(restored.header.witness, block.header.witness, "cutoff {h}");
            let verifies = |header| {
                verify_header_witness_v1(
                    header,
                    &settings,
                    cache.data_cache(),
                    None,
                    HEADER_VERIFY_GAS,
                )
            };
            assert!(verifies(&restored.header), "restored cutoff {h}");
            assert!(verifies(&make_next(h + 1, prev).header), "after cutoff {h}");
            dst.shutdown().await.expect("shutdown imported system");
        }
        src.shutdown().await.expect("shutdown source");
    }
}

#[tokio::test]
async fn ncsp_v3_single_store_roundtrip_keeps_traceable_ledger_and_rejects_tampering() {
    isolate_ncsp_trust_env();
    let (mut settings, signing_key, bft_addr) = make_single_validator_settings();
    settings.max_traceable_blocks = 16;
    let (src, blocks) = build_hybrid_chain(&settings, &signing_key, bft_addr);
    let tmp = tempfile::tempdir().expect("tempdir");
    let pkg = tmp.path().join("chain.v3.ncsp");

    let short = export_ncsp_v3(
        src.store().as_ref(),
        src.store().as_ref(),
        None,
        &settings,
        ExportNcspV3Options {
            cutoff_height: 60,
            tip_height: 60,
            traceable_window: Some(1),
            zstd_level: 3,
            token_holder_hints: Vec::new(),
        },
        &pkg,
    );
    assert!(
        short.is_err(),
        "window below MaxTraceableBlocks must be rejected"
    );

    let report = export_ncsp_v3(
        src.store().as_ref(),
        src.store().as_ref(),
        None,
        &settings,
        ExportNcspV3Options {
            cutoff_height: 60,
            tip_height: 60,
            traceable_window: None,
            zstd_level: 3,
            token_holder_hints: Vec::new(),
        },
        &pkg,
    )
    .expect("export single-store v3");
    assert_eq!(report.cutoff_height, 60);
    assert_eq!(report.tip_height, 60);
    assert_eq!(report.tail_blocks, 0);
    assert_eq!(report.anchor_window_start, 45);
    assert!(report.cutoff_ledger_records >= 2);
    assert!(is_ncsp_file(&pkg).expect("is_ncsp"));
    assert_eq!(
        peek_ncsp_version(&pkg).expect("peek"),
        Some(format::NCSP_VERSION_V3)
    );
    verify_ncsp_file_header(&pkg).expect("verify header");

    let expected_root_record = read_state_root_record(&src.store_cache(), 60)
        .expect("read src root")
        .expect("root 60");
    let expected_root = expected_root_record.root_hash;
    let tx10 = blocks[9].transactions[0].hash();

    let dst = make_test_system(settings.clone());
    let progress = v3::progress_tests::record(&dst);
    let summary = import_ncsp_file(&dst, &pkg).expect("import single-store v3");
    v3::progress_tests::check(&progress, &report, 17); // Genesis and H45..=60.
    assert_live_root_indices(&dst, 60);
    assert!(
        !summary.tip_witness_verified,
        "the block header alone is not a StateRoot witness"
    );
    assert_eq!(summary.final_height, 60);
    assert_eq!(summary.traceable_window_start, 45);
    let actual_root = read_state_root_record(&dst.store_cache(), 60)
        .expect("read dst root")
        .expect("root 60")
        .root_hash;
    assert_eq!(actual_root, expected_root);
    if expected_root_record.witness.is_some() {
        super::verify::verify_tip_state_root_witness(
            &dst,
            &super::format::EpochRootAnchor {
                height: 60,
                root_hash: expected_root,
                witness: expected_root_record.witness.clone(),
            },
            &settings,
        )
        .expect("imported StateValidator witness");
        let mut bad = expected_root_record.witness.clone().expect("witness");
        let mut inv = bad.invocation_script().to_vec();
        if let Some(byte) = inv.first_mut() {
            *byte ^= 0x01;
        }
        bad = Witness::new_with_scripts(inv, bad.verification_script().to_vec());
        assert!(
            super::verify::verify_tip_state_root_witness(
                &dst,
                &super::format::EpochRootAnchor {
                    height: 60,
                    root_hash: expected_root,
                    witness: Some(bad),
                },
                &settings,
            )
            .is_err(),
            "mutated state-root witness must fail"
        );
    }

    let ledger = LedgerContract::new();
    let dcache = dst.store_cache();
    assert!(
        ledger
            .contains_transaction(&dcache, &tx10)
            .expect("tx 10 contains"),
        "historical transaction hashes must survive v3 import"
    );
    assert!(
        ledger
            .get_transaction_state(&dcache, &tx10)
            .expect("tx 10")
            .is_none(),
        "transactions below the traceable window are stored as hashes"
    );
    assert!(
        ledger
            .get_block(&dcache, HashOrIndex::Index(20))
            .expect("block 20")
            .is_none(),
        "block bodies below the traceable window are omitted"
    );
    assert!(
        ledger
            .get_block(&dcache, HashOrIndex::Index(45))
            .expect("block 45")
            .is_some()
    );

    // Hash-only ledger rows must survive a second export and answer height
    // and status queries even though block 10 and the full payload were pruned.
    let reexport = tmp.path().join("second-generation.ncsp");
    let second_report = export_ncsp_v3(
        dst.store().as_ref(),
        dst.store().as_ref(),
        None,
        &settings,
        ExportNcspV3Options {
            cutoff_height: 60,
            tip_height: 60,
            traceable_window: None,
            zstd_level: 3,
            token_holder_hints: Vec::new(),
        },
        &reexport,
    )
    .expect("re-export compact ledger");
    let second = make_test_system(settings.clone());
    import_ncsp_file(&second, &reexport).expect("import second generation");
    let retained = ledger
        .contains_transaction(&second.store_cache(), &tx10)
        .unwrap();
    {
        use neo_rpc_server::{RpcHandler, RpcServer, RpcServerBlockchain};
        use serde_json::json;
        let rpc = RpcServer::new(dst.clone(), Default::default());
        let handlers = RpcServerBlockchain::register_handlers();
        let query = |method| {
            RpcHandler::find(&handlers, method).unwrap().callback()(
                &rpc,
                &[json!(tx10.to_string())],
            )
        };
        let height = query("gettransactionheight").ok();
        let status = query("experimental_gettransactionstatus").unwrap();
        assert_eq!(
            (retained, height, &status["status"]),
            (true, Some(json!(10)), &json!("confirmed"))
        );
        assert_eq!(status["blockindex"], 10);
        assert_eq!(status["confirmations"], 51);
        assert_eq!(status["transaction_available"], false);
        for field in [
            "sender",
            "valid_until_block",
            "system_fee",
            "network_fee",
            "vmstate",
        ] {
            assert!(status.get(field).is_some_and(serde_json::Value::is_null));
        }
    }
    assert_eq!(
        second_report.cutoff_ledger_records,
        report.cutoff_ledger_records
    );
    second.shutdown().await.expect("shutdown second generation");

    let ledger_ctx = Arc::new(neo_execution::ledger::LedgerContext::new());
    let header_cache = Arc::new(neo_execution::ledger::HeaderCache::new());
    neo_execution::ledger::hydrate_ledger_trailing_window(&dcache, &ledger_ctx, &header_cache)
        .expect("trailing hydration");
    let ledger_ctx2 = Arc::new(neo_execution::ledger::LedgerContext::new());
    let header_cache2 = Arc::new(neo_execution::ledger::HeaderCache::new());
    neo_execution::ledger::hydrate_ledger(&dcache, &ledger_ctx2, &header_cache2)
        .expect("full hydration with floor");

    let mut prev = blocks.last().unwrap().hash();
    let mut ts = blocks.last().unwrap().header.timestamp();
    for h in 61..=65u32 {
        ts += 15_000;
        let block = make_empty_block(prev, h, ts, bft_addr);
        prev = block.hash();
        src.persist_block(block.clone()).expect("src continue");
        dst.persist_block(block).expect("dst continue");
        let src_root = read_state_root_record(&src.store_cache(), h)
            .expect("src root")
            .expect("src root present")
            .root_hash;
        let dst_root = read_state_root_record(&dst.store_cache(), h)
            .expect("dst root")
            .expect("dst root present")
            .root_hash;
        assert_eq!(src_root, dst_root, "state root diverged at height {h}");
    }

    let mut bytes = std::fs::read(&pkg).expect("read pkg");
    let flip_at = bytes.len() / 2;
    bytes[flip_at] ^= 0x5a;
    let bad = tmp.path().join("tampered.ncsp");
    std::fs::write(&bad, bytes).expect("write tampered");
    let dst_bad = make_test_system(settings.clone());
    assert!(import_ncsp_file(&dst_bad, &bad).is_err());

    src.shutdown().await.expect("shutdown src");
    dst.shutdown().await.expect("shutdown dst");
    dst_bad.shutdown().await.expect("shutdown dst bad");
}

fn plain_state(system: &NeoSystem) -> Vec<(Vec<u8>, Vec<u8>)> {
    let cache = system.store_cache();
    let mut entries = Vec::new();
    for (key, item) in cache.find(None, neo_storage::persistence::SeekDirection::Forward) {
        if key.id == -4 || key.id == i32::MIN {
            continue;
        }
        entries.push((key.to_array(), item.value_bytes().into_owned()));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
}

fn assert_imported_matches_source(src: &NeoSystem, dst: &NeoSystem, blocks: &[Block], tip: u32) {
    assert_eq!(
        plain_state(src),
        plain_state(dst),
        "plain contract state diverged"
    );
    let src_root = read_state_root_record(&src.store_cache(), tip)
        .expect("src root")
        .expect("src root present")
        .root_hash;
    let dst_root = read_state_root_record(&dst.store_cache(), tip)
        .expect("dst root")
        .expect("dst root present")
        .root_hash;
    assert_eq!(src_root, dst_root, "state root diverged");

    let ledger = LedgerContract::new();
    let src_cache = src.store_cache();
    let dst_cache = dst.store_cache();
    assert_eq!(
        ledger.current_index(&dst_cache).expect("dst tip"),
        tip,
        "imported tip height"
    );
    for block in blocks {
        for tx in &block.transactions {
            let hash = tx.hash();
            let src_has = ledger
                .contains_transaction(&src_cache, &hash)
                .expect("src contains");
            let dst_has = ledger
                .contains_transaction(&dst_cache, &hash)
                .expect("dst contains");
            assert_eq!(src_has, dst_has, "ContainsTransaction diverged for {hash}");
            assert!(
                dst_has,
                "historical transaction {hash} missing after import"
            );
        }
    }
    let window_start = tip.saturating_add(1).saturating_sub(16).max(1);
    for height in window_start..=tip {
        let src_block = ledger
            .get_block(&src_cache, HashOrIndex::Index(height))
            .expect("src block")
            .expect("src block present");
        let dst_block = ledger
            .get_block(&dst_cache, HashOrIndex::Index(height))
            .expect("dst block")
            .expect("dst block present");
        assert_eq!(src_block.hash(), dst_block.hash(), "block {height} hash");
        assert_eq!(
            src_block.transactions.len(),
            dst_block.transactions.len(),
            "block {height} tx count"
        );
    }
}

async fn import_without_panic(
    settings: &ProtocolSettings,
    path: &std::path::Path,
) -> Result<Arc<NeoSystem>, String> {
    let system = make_test_system(settings.clone());
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        import_ncsp_file(&system, path)
    }));
    match outcome {
        Ok(Ok(_)) => Ok(system),
        Ok(Err(err)) => {
            system.shutdown().await.expect("shutdown rejected import");
            Err(err.to_string())
        }
        Err(_) => panic!("NCSP v3 import panicked on {}", path.display()),
    }
}

#[tokio::test]
async fn ncsp_v3_state_matches_source_and_mutated_packages_fail_closed() {
    isolate_ncsp_trust_env();
    let (mut settings, signing_key, bft_addr) = make_single_validator_settings();
    settings.max_traceable_blocks = 16;
    let (src, blocks) = build_hybrid_chain(&settings, &signing_key, bft_addr);
    let tmp = tempfile::tempdir().expect("tempdir");
    let pkg = tmp.path().join("valid.ncsp");
    export_ncsp_v3(
        src.store().as_ref(),
        src.store().as_ref(),
        None,
        &settings,
        ExportNcspV3Options {
            cutoff_height: 60,
            tip_height: 60,
            traceable_window: None,
            zstd_level: 3,
            token_holder_hints: Vec::new(),
        },
        &pkg,
    )
    .expect("export v3");

    let dst = make_test_system(settings.clone());
    import_ncsp_file(&dst, &pkg).expect("import valid v3");
    assert_imported_matches_source(&src, &dst, &blocks, 60);

    let original = std::fs::read(&pkg).expect("read package");
    let mut cases: Vec<(String, Vec<u8>)> = vec![
        ("empty".into(), Vec::new()),
        ("magic-only".into(), b"NCSP".to_vec()),
        (
            "truncated-header".into(),
            original[..12.min(original.len())].to_vec(),
        ),
        (
            "truncated-half".into(),
            original[..original.len() / 2].to_vec(),
        ),
        (
            "random".into(),
            (0..512).map(|i| (i * 37 + 11) as u8).collect(),
        ),
    ];
    let mut seed = 0xC0FFEE_u64;
    for i in 0..96 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let mut mutated = original.clone();
        let idx = (seed as usize) % mutated.len();
        mutated[idx] ^= ((seed >> 17) as u8) | 1;
        if i % 7 == 0 && mutated.len() > 32 {
            let cut = 24 + ((seed >> 8) as usize % (mutated.len() - 24));
            mutated.truncate(cut);
        }
        cases.push((format!("mutate-{i}"), mutated));
    }

    let mut rejected = 0usize;
    let mut accepted_equivalent = 0usize;
    for (name, bytes) in cases {
        let path = tmp.path().join(format!("{name}.ncsp"));
        std::fs::write(&path, &bytes).expect("write case");
        match import_without_panic(&settings, &path).await {
            Err(_) => rejected += 1,
            Ok(imported) => {
                assert_imported_matches_source(&src, &imported, &blocks, 60);
                accepted_equivalent += 1;
                imported.shutdown().await.expect("shutdown imported");
            }
        }
    }
    assert_eq!(rejected + accepted_equivalent, 101);
    assert!(
        rejected >= 90,
        "mutation corpus was too weak: rejected={rejected} accepted_equivalent={accepted_equivalent}"
    );
    println!(
        "ncsp v3 mutation corpus: rejected={rejected} accepted_equivalent={accepted_equivalent}"
    );

    src.shutdown().await.expect("shutdown src");
    dst.shutdown().await.expect("shutdown dst");
}

#[tokio::test]
async fn ncsp_v3_refuses_to_wipe_non_empty_lagging_chain() {
    isolate_ncsp_trust_env();
    let (mut settings, signing_key, bft_addr) = make_single_validator_settings();
    settings.max_traceable_blocks = 16;
    let (src, blocks) = build_hybrid_chain(&settings, &signing_key, bft_addr);
    let tmp = tempfile::tempdir().expect("tempdir");
    let pkg = tmp.path().join("valid.ncsp");
    export_ncsp_v3(
        src.store().as_ref(),
        src.store().as_ref(),
        None,
        &settings,
        ExportNcspV3Options {
            cutoff_height: 60,
            tip_height: 60,
            traceable_window: None,
            zstd_level: 3,
            token_holder_hints: Vec::new(),
        },
        &pkg,
    )
    .expect("export v3");

    // Advance destination chain to height 3 so it represents a lagging non-empty store.
    let dst = make_test_system(settings.clone());
    for block in blocks.iter().take(3) {
        dst.persist_block(block.clone()).expect("persist block");
    }
    assert_eq!(dst.current_block_index(), 3);
    let height_3_hash = blocks[2].hash();

    let err = import_ncsp_file(&dst, &pkg)
        .expect_err("NCSP v3 import must refuse to wipe a non-empty lagging chain");
    assert!(
        err.to_string().contains("non-empty chain"),
        "unexpected error: {err}"
    );
    // Existing store data must remain completely intact.
    assert_eq!(dst.current_block_index(), 3);
    let ledger = LedgerContract::new();
    assert_eq!(
        ledger.current_hash(&dst.store_cache()).expect("hash"),
        height_3_hash
    );

    src.shutdown().await.expect("shutdown src");
    dst.shutdown().await.expect("shutdown dst");
}

#[tokio::test]
async fn ncsp_v3_rejects_bad_tip_witness_without_wiping_store() {
    isolate_ncsp_trust_env();
    let (mut settings, signing_key, bft_addr) = make_single_validator_settings();
    settings.max_traceable_blocks = 16;
    let (src, _blocks) = build_hybrid_chain(&settings, &signing_key, bft_addr);
    let tmp = tempfile::tempdir().expect("tempdir");
    let pkg = tmp.path().join("valid.ncsp");
    export_ncsp_v3(
        src.store().as_ref(),
        src.store().as_ref(),
        None,
        &settings,
        ExportNcspV3Options {
            cutoff_height: 60,
            tip_height: 60,
            traceable_window: None,
            zstd_level: 3,
            token_holder_hints: Vec::new(),
        },
        &pkg,
    )
    .expect("export v3");

    // Rewrite manifest with a corrupted tip_header BFT witness.
    let bad_witness_pkg = tmp.path().join("bad_tip_witness.ncsp");
    let mut f = std::fs::File::open(&pkg).expect("open valid");
    let (_hdr, mut manifest) = format::read_v3_manifest(&mut f).expect("read v3 manifest");
    let mut inv = manifest.tip_header.witness.invocation_script().to_vec();
    let ver = manifest.tip_header.witness.verification_script().to_vec();
    *inv.last_mut().expect("non-empty tip witness") ^= 0xFF;
    let bad_witness = Witness::new_with_scripts(inv, ver);
    manifest.tip_header.witness = bad_witness.clone();
    manifest.cutoff_header.witness = bad_witness;
    let mut rest = Vec::new();
    std::io::Read::read_to_end(&mut f, &mut rest).expect("read frames");
    let mut out = std::fs::File::create(&bad_witness_pkg).expect("create bad pkg");
    format::write_v3_manifest(&mut out, &manifest, 3).expect("write v3 manifest");
    std::io::Write::write_all(&mut out, &rest).expect("write frames");
    drop(out);

    let dst = make_test_system(settings.clone());
    // Plant a sentinel key in the fresh store; if preflight rejects before wipe_store,
    // the sentinel and genesis state remain untouched.
    let sentinel_key = neo_storage::StorageKey::from_slice(999, b"pre-wipe-sentinel");
    {
        let mut cache = neo_storage::persistence::StoreCache::new_from_store(dst.store(), false);
        cache.update(
            sentinel_key.clone(),
            neo_storage::StorageItem::from_bytes(b"intact".to_vec()),
        );
        cache.try_commit().expect("commit sentinel");
    }

    let err = import_ncsp_file(&dst, &bad_witness_pkg)
        .expect_err("corrupted tip witness must fail closed");
    assert!(
        err.to_string().contains("witness"),
        "unexpected error: {err}"
    );
    assert!(
        dst.store_cache().try_get(&sentinel_key).is_some(),
        "invalid NCSP v3 package must fail before wiping the store"
    );

    src.shutdown().await.expect("shutdown src");
    dst.shutdown().await.expect("shutdown dst");
}

#[tokio::test]
async fn ncsp_v3_rejects_trailing_bytes_after_eof() {
    isolate_ncsp_trust_env();
    let (mut settings, signing_key, bft_addr) = make_single_validator_settings();
    settings.max_traceable_blocks = 16;
    let (src, _) = build_hybrid_chain(&settings, &signing_key, bft_addr);
    let tmp = tempfile::tempdir().expect("tempdir");
    let pkg = tmp.path().join("valid.ncsp");
    export_ncsp_v3(
        src.store().as_ref(),
        src.store().as_ref(),
        None,
        &settings,
        ExportNcspV3Options {
            cutoff_height: 60,
            tip_height: 60,
            traceable_window: None,
            zstd_level: 3,
            token_holder_hints: Vec::new(),
        },
        &pkg,
    )
    .expect("export v3");

    let mut bytes = std::fs::read(&pkg).expect("read package");
    bytes.extend_from_slice(b"trail");
    let trailed = tmp.path().join("trailed.ncsp");
    std::fs::write(&trailed, bytes).expect("write trailed package");

    let err = import_without_panic(&settings, &trailed)
        .await
        .expect_err("trailing bytes must fail closed");
    assert!(err.contains("trailing bytes"), "unexpected error: {err}");

    src.shutdown().await.expect("shutdown src");
}

#[tokio::test]
async fn ncsp_v3_preserves_and_persists_validated_state_root_witness() {
    isolate_ncsp_trust_env();
    let (mut settings, signing_key, bft_addr) = make_single_validator_settings();
    settings.max_traceable_blocks = 16;

    // Seed Role::StateValidator at height 0 BEFORE rebuilding height-0 MPT so
    // the on-chain plain state and StateRoot(60) both include the designated
    // state validator, matching MainNet/TestNet.
    let src = make_test_system(settings.clone());
    let pk = signing_key.get_public_key_point().expect("pk");
    {
        use neo_execution::NativeContract;
        use neo_vm::{BinarySerializer, ExecutionEngineLimits, StackItem};
        let role_item =
            StackItem::from_array(vec![StackItem::from_byte_string(pk.as_bytes().to_vec())]);
        let role_bytes = BinarySerializer::serialize(&role_item, &ExecutionEngineLimits::default())
            .expect("serialize role keys");
        let mut role_key = vec![neo_execution::native::Role::StateValidator as u8];
        role_key.extend_from_slice(&0u32.to_be_bytes());
        let mut cache = neo_storage::persistence::StoreCache::new_from_store(src.store(), false);
        cache.update(
            neo_storage::StorageKey::new(
                neo_execution::native::RoleManagement::new().id(),
                role_key,
            ),
            neo_storage::StorageItem::from_bytes(role_bytes),
        );
        let mut sr0_key = vec![0xf0u8];
        sr0_key.extend_from_slice(&0u32.to_be_bytes());
        cache.delete(neo_storage::StorageKey::new(i32::MIN, sr0_key));
        cache.try_commit().expect("commit state validator role");
    }
    neo_system::state_service::snap_sync::rebuild_mpt_from_plain_state(&src.store(), 0, false)
        .expect("rebuild genesis mpt");
    src.state_commit_handlers()
        .expect("handlers")
        .recover_from_storage()
        .expect("recover handlers");

    let genesis = src.genesis_block();
    let mut prev = genesis.hash();
    let mut ts = genesis.header.timestamp();
    for h in 1..=60u32 {
        ts += 15_000;
        let mut block = if h == 10 || h == 48 {
            make_nop_tx_block(
                prev,
                h,
                ts,
                bft_addr,
                bft_addr,
                settings.network,
                &signing_key,
            )
        } else {
            make_empty_block(prev, h, ts, bft_addr)
        };
        if h == 60 {
            block.header.witness =
                sign_header_witness(&block.header, settings.network, &signing_key);
        }
        prev = block.hash();
        src.persist_block(block).expect("persist source block");
    }

    // Sign tip StateRoot(60) with the designated StateValidator and persist it
    // under PREFIX_VALIDATED_STATE_ROOT (while PREFIX_STATE_ROOT stays unsigned).
    let local_root = read_state_root_record(&src.store_cache(), 60)
        .expect("read local root")
        .expect("root 60");
    assert!(local_root.witness.is_none());
    let mut signed_root = local_root.clone();
    let sr_hash = signed_root.hash();
    let mut sr_sign_data = Vec::with_capacity(4 + 32);
    sr_sign_data.extend_from_slice(&settings.network.to_le_bytes());
    sr_sign_data.extend_from_slice(&sr_hash.to_array());
    let sig = signing_key.sign(&sr_sign_data).expect("sign state root");
    let mut inv_sb = ScriptBuilder::new();
    inv_sb.emit_push_byte_array(&sig);
    let ver_script = neo_execution::contract::Contract::create_multi_sig_redeem_script(1, &[pk]);
    signed_root.witness = Some(Witness::new_with_scripts(inv_sb.to_array(), ver_script));

    {
        let mut cache = neo_storage::persistence::StoreCache::new_from_store(src.store(), false);
        neo_system::state_service::commit_handlers::stage_validated_state_root_record(
            &cache,
            &signed_root,
        )
        .expect("stage validated root");
        cache.try_commit().expect("commit validated root");
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let pkg = tmp.path().join("witnessed.ncsp");
    export_ncsp_v3(
        src.store().as_ref(),
        src.store().as_ref(),
        None,
        &settings,
        ExportNcspV3Options {
            cutoff_height: 60,
            tip_height: 60,
            traceable_window: None,
            zstd_level: 3,
            token_holder_hints: Vec::new(),
        },
        &pkg,
    )
    .expect("export witnessed v3");

    let mut f = std::fs::File::open(&pkg).expect("open pkg");
    let (_hdr, manifest) = format::read_v3_manifest(&mut f).expect("read v3 manifest");
    assert!(
        manifest.tip_state_root.witness.is_some(),
        "export_ncsp_v3 must embed validated StateRoot witness from PREFIX_VALIDATED_STATE_ROOT"
    );
    assert_eq!(manifest.tip_state_root.root_hash, signed_root.root_hash);

    let dst = make_test_system(settings.clone());
    let (logs, tracker, logs_store, _) = attach_stateful_plugins(&dst, None, None);
    import_ncsp_file(&dst, &pkg).expect("import witnessed v3");
    assert!(
        tracker
            .try_persisted_checkpoint()
            .unwrap()
            .unwrap()
            .verifies(settings.network, 60, prev)
    );
    // No blocks were replayed. A restart can recognize this verified boundary
    // without attributing any execution or a new log cursor to the cutoff.
    let reopened = neo_rpc_server::application_logs::ApplicationLogsService::try_new(
        logs.settings().clone(),
        logs_store,
    )
    .unwrap();
    let anchor = reopened.inspect_tip(60, &prev, &[]).unwrap();
    assert!(anchor.unexecuted_anchor);
    assert!(anchor.watermark.is_none());
    assert!(reopened.get_block_log(&prev).is_none());
    assert!(reopened.last_indexed_height().is_none());
    crate::keystore::watermark_reconcile::check_required_indexes(
        &dst,
        Some(crate::config::NodeRole::Exchange),
    )
    .expect("a zero-tail snapshot can continue at the next executed block");
    let dst_validated =
        neo_system::state_service::commit_handlers::read_validated_state_root_record(
            &dst.store_cache(),
            60,
        )
        .expect("read dst validated root")
        .expect("dst validated root must be persisted");
    assert_eq!(dst_validated.root_hash, signed_root.root_hash);
    assert!(
        dst_validated.witness.is_some(),
        "import_ncsp_v3 must persist verified StateRoot witness into PREFIX_VALIDATED_STATE_ROOT"
    );

    src.shutdown().await.expect("shutdown src");
    dst.shutdown().await.expect("shutdown dst");
}

fn attach_stateful_plugins(
    system: &Arc<NeoSystem>,
    retention_blocks: Option<u32>,
    max_transfers_per_account: Option<u32>,
) -> (
    Arc<neo_rpc_server::application_logs::ApplicationLogsService>,
    Arc<neo_rpc_server::tokens_tracker::TokensTrackerService>,
    Arc<neo_storage::persistence::providers::MemoryStore>,
    Arc<neo_storage::persistence::providers::MemoryStore>,
) {
    let network = system.settings().network;
    let logs_store = Arc::new(neo_storage::persistence::providers::MemoryStore::new());
    let logs_settings = neo_rpc_server::application_logs::ApplicationLogsSettings {
        enabled: true,
        path: String::new(),
        network,
        max_stack_size: 65_536,
        debug: false,
        exception_policy: neo_primitives::UnhandledExceptionPolicy::StopNode,
        retention_blocks,
    };
    let logs_service = Arc::new(
        neo_rpc_server::application_logs::ApplicationLogsService::new(
            logs_settings,
            Arc::clone(&logs_store) as Arc<dyn neo_storage::persistence::Store>,
        ),
    );
    system
        .register_committing_handler(logs_service.clone())
        .expect("register logs committing");
    system
        .register_committed_handler(logs_service.clone())
        .expect("register logs committed");
    system
        .add_service::<neo_rpc_server::application_logs::ApplicationLogsService, _>(Arc::clone(
            &logs_service,
        ))
        .expect("register ApplicationLogsService");

    let tracker_store = Arc::new(neo_storage::persistence::providers::MemoryStore::new());
    let tracker_settings = neo_rpc_server::tokens_tracker::TokensTrackerSettings {
        db_path: String::new(),
        track_history: true,
        max_results: 1000,
        network,
        enabled_trackers: vec!["NEP-17".to_string()],
        exception_policy: neo_primitives::UnhandledExceptionPolicy::StopNode,
        retention_blocks,
        max_transfers_per_account,
    };
    let tracker_runtime = Arc::new(neo_rpc_server::tokens_tracker::TokensTracker::new(
        tracker_settings.clone(),
        Arc::clone(&tracker_store) as Arc<dyn neo_storage::persistence::Store>,
        Arc::clone(system),
    ));
    system
        .register_committing_handler(tracker_runtime.clone())
        .expect("register tracker committing");
    system
        .register_committed_handler(tracker_runtime.clone())
        .expect("register tracker committed");
    let tracker_service = Arc::new(
        neo_rpc_server::tokens_tracker::TokensTrackerService::with_runtime(
            tracker_settings,
            Arc::clone(&tracker_store) as Arc<dyn neo_storage::persistence::Store>,
            tracker_runtime,
        ),
    );
    system
        .add_service::<neo_rpc_server::tokens_tracker::TokensTrackerService, _>(Arc::clone(
            &tracker_service,
        ))
        .expect("register TokensTrackerService");

    (logs_service, tracker_service, logs_store, tracker_store)
}

fn reconcile_balance(system: &Arc<NeoSystem>, account: UInt160) -> serde_json::Value {
    use neo_rpc_server::{RpcHandler, RpcServer, RpcServerTokensTracker};
    let rpc = RpcServer::new(system.clone(), Default::default());
    let handlers = RpcServerTokensTracker::register_handlers();
    RpcHandler::find(&handlers, "experimental_getbatchnep17balances")
        .unwrap()
        .callback()(&rpc, &[serde_json::json!([account.to_string()])])
    .unwrap()
}

fn make_gas_transfer_block(
    prev: UInt256,
    index: u32,
    ts: u64,
    next_cons: UInt160,
    from: UInt160,
    to: UInt160,
    amount: i64,
    network: u32,
    key_pair: &KeyPair,
) -> Block {
    let mut sb = ScriptBuilder::new();
    // GAS.transfer(from, to, amount, null)
    sb.emit_opcode(OpCode::PUSHNULL);
    sb.emit_push_int(amount);
    sb.emit_push_byte_array(to.as_byte_slice());
    sb.emit_push_byte_array(from.as_byte_slice());
    sb.emit_push_int(4);
    sb.emit_opcode(OpCode::PACK);
    sb.emit_push_int(i64::from(neo_primitives::CallFlags::ALL.bits()));
    sb.emit_push_byte_array(b"transfer");
    sb.emit_push_byte_array(neo_execution::GasToken::contract_hash().as_byte_slice());
    sb.emit_syscall("System.Contract.Call").expect("syscall");
    sb.emit_opcode(OpCode::DROP);

    let mut tx = Transaction::new();
    tx.set_version(0);
    tx.set_nonce(index.wrapping_mul(17) + 9);
    tx.set_system_fee(50_000_000);
    tx.set_network_fee(10_000_000);
    tx.set_valid_until_block(index + 100);
    tx.set_signers(vec![Signer::new(from, WitnessScope::CALLED_BY_ENTRY)]);
    tx.set_script(sb.to_array());

    let pk = key_pair.get_public_key_point().expect("pk");
    let sign_data = get_sign_data_vec(&tx, network).expect("tx sign data");
    let sig = key_pair.sign(&sign_data).expect("sign tx");
    let mut inv = ScriptBuilder::new();
    inv.emit_push_byte_array(&sig);
    let ver = neo_execution::contract::Contract::create_multi_sig_redeem_script(1, &[pk]);
    tx.set_witnesses(vec![Witness::new_with_scripts(inv.to_array(), ver)]);

    let tx_hash = tx.hash();
    let merkle = neo_cryptography::MerkleTree::compute_root(&[tx_hash]).expect("merkle");
    let mut header = Header::from_parts(
        0,
        prev,
        merkle,
        ts,
        u64::from(index).wrapping_mul(0x517C_C1B7),
        index,
        0,
        next_cons,
        Witness::new(),
        None,
    );
    header.witness = sign_header_witness(&header, network, key_pair);
    Block {
        header,
        transactions: vec![tx],
    }
}

pub(super) fn seed_state_validator_and_sign_root(
    sys: &Arc<NeoSystem>,
    height: u32,
    network: u32,
    signing_key: &KeyPair,
) -> neo_system::state_service::StateRoot {
    let pk = signing_key.get_public_key_point().expect("pk");
    let local_root = read_state_root_record(&sys.store_cache(), height)
        .expect("read local root")
        .expect("local root present");
    let mut signed = local_root;
    let sr_hash = signed.hash();
    let mut sign_data = Vec::with_capacity(4 + 32);
    sign_data.extend_from_slice(&network.to_le_bytes());
    sign_data.extend_from_slice(&sr_hash.to_array());
    let sig = signing_key.sign(&sign_data).expect("sign state root");
    let mut inv_sb = ScriptBuilder::new();
    inv_sb.emit_push_byte_array(&sig);
    let ver_script = neo_execution::contract::Contract::create_multi_sig_redeem_script(1, &[pk]);
    signed.witness = Some(Witness::new_with_scripts(inv_sb.to_array(), ver_script));

    let mut cache = neo_storage::persistence::StoreCache::new_from_store(sys.store(), false);
    neo_system::state_service::commit_handlers::stage_validated_state_root_record(&cache, &signed)
        .expect("stage validated root");
    cache.try_commit().expect("commit validated root");
    signed
}

fn seed_genesis_state_validator(sys: &Arc<NeoSystem>, signing_key: &KeyPair) {
    use neo_execution::NativeContract;
    let pk = signing_key.get_public_key_point().expect("pk");
    let mut role_key_suffix = vec![neo_execution::native::Role::StateValidator as u8];
    role_key_suffix.extend_from_slice(&0u32.to_be_bytes());
    let node_list_item = neo_vm::StackItem::from_array(vec![neo_vm::StackItem::from_byte_string(
        pk.as_bytes().to_vec(),
    )]);
    let role_bytes = neo_vm::binary_serializer::BinarySerializer::serialize(
        &node_list_item,
        &neo_vm::ExecutionEngineLimits::default(),
    )
    .expect("serialize role list");
    {
        let mut cache = neo_storage::persistence::StoreCache::new_from_store(sys.store(), false);
        cache.update(
            neo_storage::StorageKey::new(
                neo_execution::native::RoleManagement::new().id(),
                role_key_suffix,
            ),
            neo_storage::StorageItem::from_bytes(role_bytes),
        );
        let mut sr0_key = vec![0xf0u8];
        sr0_key.extend_from_slice(&0u32.to_be_bytes());
        cache.delete(neo_storage::StorageKey::new(i32::MIN, sr0_key));
        cache.try_commit().expect("commit role");
    }
    let full = sys
        .state_commit_handlers()
        .expect("handlers")
        .is_full_state();
    neo_system::state_service::snap_sync::rebuild_mpt_from_plain_state(&sys.store(), 0, full)
        .expect("rebuild genesis mpt");
    sys.state_commit_handlers()
        .expect("handlers")
        .recover_from_storage()
        .expect("recover handlers");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ncsp_v3_stateful_fast_sync_matches_full_replay_for_logs_tracker_and_state_root() {
    isolate_ncsp_trust_env();
    let (settings, signing_key, bft_addr) = make_single_validator_settings();
    let recipient = UInt160::from([0x77; 20]);

    let cutoff_sys = make_test_system(settings.clone());
    let tip_sys = make_test_system(settings.clone());
    seed_genesis_state_validator(&cutoff_sys, &signing_key);
    seed_genesis_state_validator(&tip_sys, &signing_key);

    let (_tip_logs_svc, tip_tracker_svc, tip_logs_store, tip_tracker_store) =
        attach_stateful_plugins(&tip_sys, Some(15), Some(5));
    // Seed genesis block-0 native balances (NEO/GAS mint) on tip_sys since
    // `make_test_system` already persisted genesis before attaching plugins.
    tip_tracker_svc
        .bootstrap_native_balances_from_snapshot(tip_sys.store_cache().data_cache(), 0)
        .expect("bootstrap genesis balances on tip_sys");

    // Build 30 blocks: cutoff = 15, tip = 30.
    // Transfers both pre-cutoff (h = 4, 8, 12) and post-cutoff (h = 18, 20, 22, 24, 26, 28, 30).
    let genesis = tip_sys.genesis_block();
    let mut prev = genesis.hash();
    let mut ts = genesis.header.timestamp();
    let mut blocks = Vec::with_capacity(30);
    for h in 1..=30u32 {
        ts += 15_000;
        let is_tx = matches!(h, 4 | 8 | 12 | 18 | 20 | 22 | 24 | 26 | 28 | 30);
        let mut block = if is_tx {
            make_gas_transfer_block(
                prev,
                h,
                ts,
                bft_addr,
                bft_addr,
                recipient,
                1_000_000,
                settings.network,
                &signing_key,
            )
        } else {
            make_empty_block(prev, h, ts, bft_addr)
        };
        if h == 15 || h == 30 {
            block.header.witness =
                sign_header_witness(&block.header, settings.network, &signing_key);
        }
        prev = block.hash();
        blocks.push(block);
    }

    for block in &blocks {
        if block.index() <= 15 {
            cutoff_sys
                .persist_block(block.clone())
                .expect("persist cutoff block");
        }
        tip_sys
            .persist_block(block.clone())
            .expect("persist tip block");
    }

    let signed_cutoff =
        seed_state_validator_and_sign_root(&cutoff_sys, 15, settings.network, &signing_key);
    let signed_tip =
        seed_state_validator_and_sign_root(&tip_sys, 30, settings.network, &signing_key);

    // Export NCSP v3 with an untrusted fake Section 6 hint (must be discarded by zero-trust verifier).
    let tmp = tempfile::tempdir().expect("tempdir");
    let pkg = tmp.path().join("stateful.v3.ncsp");
    let report = export_ncsp_v3(
        cutoff_sys.store().as_ref(),
        tip_sys.store().as_ref(),
        None,
        &settings,
        ExportNcspV3Options {
            cutoff_height: 15,
            tip_height: 30,
            traceable_window: None,
            zstd_level: 3,
            token_holder_hints: vec![TokenHolderHint {
                standard: TokenHintStandard::Nep17,
                asset: UInt160::from([0xde; 20]),
                account: recipient,
                token_id: Vec::new(),
            }],
        },
        &pkg,
    )
    .expect("export NCSP v3");
    assert_eq!(report.cutoff_height, 15);
    assert_eq!(report.tip_height, 30);
    assert_eq!(report.tail_blocks, 15);
    assert_eq!(report.token_holder_hints, 1);
    assert_eq!(
        peek_ncsp_version(&pkg).unwrap(),
        Some(format::NCSP_VERSION_V3)
    );
    verify_ncsp_file_header(&pkg).expect("verify v3 header");

    // Import into a fresh stateful node with ApplicationLogs (window=15) + TokensTracker (cap=5/acct).
    let dst = make_test_system(settings.clone());
    seed_genesis_state_validator(&dst, &signing_key);
    let (dst_logs_svc, dst_tracker_svc, dst_logs_store, dst_tracker_store) =
        attach_stateful_plugins(&dst, Some(15), Some(5));

    let progress = v3::progress_tests::record(&dst);
    let summary = import_ncsp_file(&dst, &pkg).expect("import NCSP v3");
    v3::progress_tests::check(&progress, &report, 16); // Genesis and H1..=15.
    assert_live_root_indices(&dst, 30);
    assert_eq!(summary.final_height, 30);
    assert_eq!(summary.epoch_roots_verified, 2);
    assert!(summary.tip_witness_verified);
    assert_eq!(summary.traceable_tx_blocks, 7);
    assert_eq!(summary.traceable_empty_blocks_folded, 8);
    let read_history = || {
        let cache = neo_storage::persistence::StoreCache::new_from_snapshot(dst.store().snapshot());
        neo_system::snapshot_history::SnapshotHistory::read(&cache)
            .unwrap()
            .unwrap()
    };
    let history = read_history();
    assert_eq!(
        (history.version, history.compact_through, history.height),
        (3, Some(15), 30)
    );
    assert_eq!(history.block_hash, blocks[29].hash().to_string());
    assert_eq!(history.application_logs.unwrap().verified_from, Some(16));
    let tokens = history.tokens_tracker.unwrap();
    assert!(tokens.nep17 && tokens.transfers);
    assert_eq!(tokens.seed.unwrap().holder_hints, 1);
    let cutoff_hash = blocks[14].hash();
    assert_eq!(
        reconcile_balance(&dst, recipient)["ncsp_balance_seed"],
        serde_json::json!({
            "cutoff_height": 15, "cutoff_hash": cutoff_hash.to_string(),
            "holder_hints": 1, "nep17_verified_rows": 0,
        })
    );
    assert!(
        dst_tracker_svc
            .try_persisted_checkpoint()
            .unwrap()
            .unwrap()
            .verifies(settings.network, 30, blocks[29].hash())
    );
    assert!(
        !dst_logs_svc
            .inspect_tip(15, &cutoff_hash, &[])
            .unwrap()
            .unexecuted_anchor
    );
    crate::keystore::watermark_reconcile::check_required_indexes(
        &dst,
        Some(crate::config::NodeRole::Archive),
    )
    .expect("the replayed NCSP tail must include the ledger tip");

    // 1. StateRoot(30) & validated witness parity.
    let dst_root = read_state_root_record(&dst.store_cache(), 30)
        .expect("read dst root 30")
        .expect("dst root 30 present");
    assert_eq!(dst_root.root_hash, signed_tip.root_hash);
    assert_ne!(signed_cutoff.root_hash, signed_tip.root_hash);
    let dst_validated =
        neo_system::state_service::commit_handlers::read_validated_state_root_record(
            &dst.store_cache(),
            30,
        )
        .expect("read dst validated root")
        .expect("dst validated root present");
    assert_eq!(dst_validated.root_hash, signed_tip.root_hash);
    assert!(dst_validated.witness.is_some());

    // 2. ApplicationLogs bit-exact parity for every block and tx in the tail window 16..=30.
    let tip_logs_snap = tip_logs_store.snapshot();
    let dst_logs_snap = dst_logs_store.snapshot();
    for block in blocks.iter().filter(|b| b.index() >= 16) {
        let mut bkey = Vec::with_capacity(33);
        bkey.push(0x40);
        bkey.extend_from_slice(&block.hash().to_array());
        assert_eq!(
            dst_logs_snap.try_get_bytes(&bkey),
            tip_logs_snap.try_get_bytes(&bkey),
            "ApplicationLog mismatch for tail block {}",
            block.index()
        );
        for tx in &block.transactions {
            let mut tkey = Vec::with_capacity(33);
            tkey.push(0x41);
            tkey.extend_from_slice(&tx.hash().to_array());
            assert_eq!(
                dst_logs_snap.try_get_bytes(&tkey),
                tip_logs_snap.try_get_bytes(&tkey),
                "ApplicationLog mismatch for tail tx in block {}",
                block.index()
            );
        }
    }

    // 3. TokensTracker live balance parity + fake hint rejection + bounded transfer cap (<= 5).
    let tip_t_snap = tip_tracker_store.snapshot();
    let dst_t_snap = dst_tracker_store.snapshot();
    let bal_prefix = [neo_rpc_server::tokens_tracker::Nep17Tracker::rpc_prefixes().0];
    let tip_bals = tip_t_snap.seek_limited_bytes(
        Some(&bal_prefix),
        None,
        neo_storage::persistence::SeekDirection::Forward,
        64,
    );
    let dst_bals = dst_t_snap.seek_limited_bytes(
        Some(&bal_prefix),
        None,
        neo_storage::persistence::SeekDirection::Forward,
        64,
    );
    // Exact same live accounts and exact same balance amounts (fake 0xde..de asset NOT present).
    assert_eq!(dst_bals.len(), tip_bals.len());
    for ((dk, dv), (tk, tv)) in dst_bals.iter().zip(tip_bals.iter()) {
        assert_eq!(dk, tk, "balance key mismatch");
        let db = <neo_rpc_server::tokens_tracker::TokenBalance as neo_primitives::codec::Serializable>::deserialize(
            &mut neo_primitives::codec::MemoryReader::new(dv),
        )
        .unwrap();
        let tb = <neo_rpc_server::tokens_tracker::TokenBalance as neo_primitives::codec::Serializable>::deserialize(
            &mut neo_primitives::codec::MemoryReader::new(tv),
        )
        .unwrap();
        assert_eq!(db.balance, tb.balance, "live token balance mismatch");
    }

    // Per-account transfer cap = 5 must match canonical replay on recipient received history!
    let recv_prefix = neo_rpc_server::tokens_tracker::Nep17Tracker::rpc_prefixes().2;
    let mut rec_p = vec![recv_prefix];
    rec_p.extend_from_slice(recipient.as_byte_slice());
    let tip_rec_xfers = tip_t_snap.seek_limited_bytes(
        Some(&rec_p),
        None,
        neo_storage::persistence::SeekDirection::Forward,
        32,
    );
    let dst_rec_xfers = dst_t_snap.seek_limited_bytes(
        Some(&rec_p),
        None,
        neo_storage::persistence::SeekDirection::Forward,
        32,
    );
    assert_eq!(dst_rec_xfers.len(), 5);
    assert_eq!(dst_rec_xfers, tip_rec_xfers);

    // A crash after tail replay but before clearing the sentinel may be retried
    // with just the original cutoff. No logs or transfers from that tail survive.
    drop((dst_logs_snap, dst_t_snap));
    let tx = blocks.last().unwrap().transactions[0].hash();
    assert!(dst_logs_svc.get_transaction_log(&tx).is_some());
    assert_eq!(dst_tracker_svc.last_indexed_height(), Some(30));
    let retry = tmp.path().join("cutoff-only.ncsp");
    export_ncsp_v3(
        cutoff_sys.store().as_ref(),
        cutoff_sys.store().as_ref(),
        None,
        &settings,
        ExportNcspV3Options {
            cutoff_height: 15,
            tip_height: 15,
            traceable_window: None,
            zstd_level: 3,
            token_holder_hints: Vec::new(),
        },
        &retry,
    )
    .expect("export cutoff-only retry");
    super::mark_test_import_interrupted(&dst);
    import_ncsp_file(&dst, &retry).expect("retry interrupted import");
    let history = read_history();
    assert_eq!(history.height, 15);
    assert_eq!(history.application_logs.unwrap().verified_from, None);
    assert_eq!(
        history.tokens_tracker.unwrap().seed.unwrap().holder_hints,
        0
    );
    assert!(!has_incomplete_ncsp_import(&dst.store()));
    assert_eq!(dst.current_block_index(), 15);
    assert!(dst_logs_svc.get_transaction_log(&tx).is_none());
    assert_eq!(dst_logs_svc.last_indexed_height(), None);
    assert_eq!(dst_tracker_svc.last_indexed_height(), Some(15));
    assert_eq!(
        reconcile_balance(&dst, recipient)["ncsp_balance_seed"],
        serde_json::json!({
            "cutoff_height": 15, "cutoff_hash": cutoff_hash.to_string(),
            "holder_hints": 0, "nep17_verified_rows": 0,
        })
    );
    assert!(
        dst_tracker_store
            .snapshot()
            .seek_limited_bytes(
                Some(&rec_p),
                None,
                neo_storage::persistence::SeekDirection::Forward,
                1,
            )
            .is_empty()
    );

    cutoff_sys.shutdown().await.expect("shutdown cutoff");
    tip_sys.shutdown().await.expect("shutdown tip");
    dst.shutdown().await.expect("shutdown dst");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ncsp_v3_section6_zero_trust_neovm_verifies_custom_nep17_and_discards_fake_hints() {
    isolate_ncsp_trust_env();
    let (settings, signing_key, bft_addr) = make_single_validator_settings();
    let alice = UInt160::from([0x11; 20]);
    let fake_holder = UInt160::from([0x22; 20]);

    // Build a real custom NEP-17 contract:
    // - balanceOf(account): returns 777 when account == alice, else 0.
    // - totalSupply(): returns 777.
    let mut balance_of_sb = ScriptBuilder::new();
    // INITSLOT 0 locals, 1 arg
    balance_of_sb.emit_opcode(OpCode::INITSLOT);
    balance_of_sb.emit_raw(&[0u8, 1u8]);
    balance_of_sb.emit_opcode(OpCode::LDARG0);
    balance_of_sb.emit_push_byte_array(alice.as_byte_slice());
    balance_of_sb.emit_opcode(OpCode::EQUAL);
    let jump_false_pos = balance_of_sb.len();
    balance_of_sb
        .emit_jump(OpCode::JMPIFNOT, 0)
        .expect("emit jump");
    balance_of_sb.emit_push_int(777);
    balance_of_sb.emit_opcode(OpCode::RET);
    let false_target = balance_of_sb.len();
    balance_of_sb.emit_push_int(0);
    balance_of_sb.emit_opcode(OpCode::RET);
    let mut script = balance_of_sb.to_array();
    // Patch JMPIFNOT 1-byte signed relative offset from opcode position.
    script[jump_false_pos + 1] = (false_target - jump_false_pos) as u8;
    let total_supply_offset = script.len() as i32;
    let mut ts_sb = ScriptBuilder::new();
    ts_sb.emit_push_int(777);
    ts_sb.emit_opcode(OpCode::RET);
    script.extend_from_slice(&ts_sb.to_array());

    let nef = neo_execution::contract_state::NefFile::new("test-ncsp-v3".to_string(), script);
    let manifest_json = serde_json::json!({
        "name": "MockNep17",
        "groups": [],
        "features": {},
        "supportedstandards": ["NEP-17"],
        "abi": {
            "methods": [
                {
                    "name": "balanceOf",
                    "parameters": [{ "name": "account", "type": "Hash160" }],
                    "returntype": "Integer",
                    "offset": 0,
                    "safe": true
                },
                {
                    "name": "totalSupply",
                    "parameters": [],
                    "returntype": "Integer",
                    "offset": total_supply_offset,
                    "safe": true
                }
            ],
            "events": []
        },
        "permissions": [{ "contract": "*", "methods": "*" }],
        "trusts": "*",
        "extra": null
    })
    .to_string();

    let deploy_tx = {
        let mut sb = ScriptBuilder::new();
        sb.emit_push_byte_array(manifest_json.as_bytes());
        sb.emit_push_byte_array(
            &neo_primitives::codec::SerializableExtensions::to_array(&nef).expect("nef bytes"),
        );
        sb.emit_push_int(2);
        sb.emit_opcode(OpCode::PACK);
        sb.emit_push_int(i64::from(neo_primitives::CallFlags::ALL.bits()));
        sb.emit_push_byte_array(b"deploy");
        sb.emit_push_byte_array(
            neo_execution::native::ContractManagement::contract_hash().as_byte_slice(),
        );
        sb.emit_syscall("System.Contract.Call").expect("syscall");
        sb.emit_opcode(OpCode::DROP);

        let mut tx = Transaction::new();
        tx.set_version(0);
        tx.set_nonce(4242);
        tx.set_system_fee(1_200_000_000);
        tx.set_network_fee(50_000_000);
        tx.set_valid_until_block(50);
        tx.set_signers(vec![Signer::new(bft_addr, WitnessScope::CALLED_BY_ENTRY)]);
        tx.set_script(sb.to_array());
        let pk = signing_key.get_public_key_point().expect("pk");
        let sign_data = get_sign_data_vec(&tx, settings.network).expect("tx sign data");
        let sig = signing_key.sign(&sign_data).expect("sign tx");
        let mut inv = ScriptBuilder::new();
        inv.emit_push_byte_array(&sig);
        let ver = neo_execution::contract::Contract::create_multi_sig_redeem_script(1, &[pk]);
        tx.set_witnesses(vec![Witness::new_with_scripts(inv.to_array(), ver)]);
        tx
    };
    let custom_asset =
        neo_execution::Helper::get_contract_hash(&bft_addr, nef.checksum, "MockNep17");

    let cutoff_sys = make_test_system(settings.clone());
    let tip_sys = make_test_system(settings.clone());
    seed_genesis_state_validator(&cutoff_sys, &signing_key);
    seed_genesis_state_validator(&tip_sys, &signing_key);

    let genesis = tip_sys.genesis_block();
    let mut prev = genesis.hash();
    let mut ts = genesis.header.timestamp();
    for h in 1..=6u32 {
        ts += 15_000;
        let mut block = if h == 2 {
            let tx_hash = deploy_tx.hash();
            let merkle = neo_cryptography::MerkleTree::compute_root(&[tx_hash]).expect("merkle");
            let header = Header::from_parts(
                0,
                prev,
                merkle,
                ts,
                999,
                h,
                0,
                bft_addr,
                Witness::new(),
                None,
            );
            Block {
                header,
                transactions: vec![deploy_tx.clone()],
            }
        } else {
            make_empty_block(prev, h, ts, bft_addr)
        };
        if h == 3 || h == 6 {
            block.header.witness =
                sign_header_witness(&block.header, settings.network, &signing_key);
        }
        prev = block.hash();
        if h <= 3 {
            cutoff_sys
                .persist_block(block.clone())
                .expect("persist cutoff");
        }
        tip_sys.persist_block(block).expect("persist tip");
    }
    seed_state_validator_and_sign_root(&cutoff_sys, 3, settings.network, &signing_key);
    seed_state_validator_and_sign_root(&tip_sys, 6, settings.network, &signing_key);

    // Sanity check contract is deployed at cutoff.
    assert!(
        neo_execution::native::ContractManagement::get_contract_from_snapshot(
            cutoff_sys.store_cache().data_cache(),
            &custom_asset,
        )
        .expect("read deployed")
        .is_some(),
        "custom NEP-17 contract must be deployed at cutoff height 3"
    );

    let tmp = tempfile::tempdir().expect("tempdir");
    let pkg = tmp.path().join("custom_nep17.v3.ncsp");
    export_ncsp_v3(
        cutoff_sys.store().as_ref(),
        tip_sys.store().as_ref(),
        None,
        &settings,
        ExportNcspV3Options {
            cutoff_height: 3,
            tip_height: 6,
            traceable_window: None,
            zstd_level: 3,
            token_holder_hints: vec![
                TokenHolderHint {
                    standard: TokenHintStandard::Nep17,
                    asset: custom_asset,
                    account: alice,
                    token_id: Vec::new(),
                },
                TokenHolderHint {
                    standard: TokenHintStandard::Nep17,
                    asset: custom_asset,
                    account: fake_holder,
                    token_id: Vec::new(),
                },
            ],
        },
        &pkg,
    )
    .expect("export custom nep17 v3");

    let dst = make_test_system(settings.clone());
    seed_genesis_state_validator(&dst, &signing_key);
    let (_logs, _tracker, _logs_store, dst_tracker_store) =
        attach_stateful_plugins(&dst, None, Some(10));

    import_ncsp_file(&dst, &pkg).expect("import custom nep17 v3");

    let snap = dst_tracker_store.snapshot();
    let prefix = neo_rpc_server::tokens_tracker::Nep17Tracker::rpc_prefixes().0;
    let alice_key = {
        let k = neo_rpc_server::tokens_tracker::Nep17BalanceKey::new(alice, custom_asset);
        let mut bw = neo_primitives::codec::BinaryWriter::new();
        bw.write_u8(prefix).unwrap();
        neo_primitives::codec::Serializable::serialize(&k, &mut bw).unwrap();
        bw.into_bytes()
    };
    let fake_key = {
        let k = neo_rpc_server::tokens_tracker::Nep17BalanceKey::new(fake_holder, custom_asset);
        let mut bw = neo_primitives::codec::BinaryWriter::new();
        bw.write_u8(prefix).unwrap();
        neo_primitives::codec::Serializable::serialize(&k, &mut bw).unwrap();
        bw.into_bytes()
    };

    let raw_alice = snap
        .try_get_bytes(&alice_key)
        .expect("verified custom NEP-17 holder alice must be seeded");
    let parsed_alice =
        <neo_rpc_server::tokens_tracker::TokenBalance as neo_primitives::codec::Serializable>::deserialize(
            &mut neo_primitives::codec::MemoryReader::new(&raw_alice),
        )
        .expect("decode alice balance");
    assert_eq!(parsed_alice.balance, num_bigint::BigInt::from(777));
    assert_eq!(parsed_alice.last_updated_block, 3);
    assert!(
        snap.try_get_bytes(&fake_key).is_none(),
        "fake zero-balance holder hint must be discarded by zero-trust NeoVM verification"
    );
    drop(snap);
    let seeded = reconcile_balance(&dst, alice);
    assert_eq!(seeded["ncsp_balance_seed"]["holder_hints"], 2);
    assert_eq!(seeded["ncsp_balance_seed"]["nep17_verified_rows"], 1);

    // The same authenticated blocks without hints still leave Alice's 777
    // tokens outside this index. A complete row scan cannot detect that gap.
    let no_hints = tmp.path().join("without_hints.v3.ncsp");
    export_ncsp_v3(
        cutoff_sys.store().as_ref(),
        tip_sys.store().as_ref(),
        None,
        &settings,
        ExportNcspV3Options {
            cutoff_height: 3,
            tip_height: 6,
            traceable_window: None,
            zstd_level: 3,
            token_holder_hints: Vec::new(),
        },
        &no_hints,
    )
    .unwrap();
    let sparse = make_test_system(settings.clone());
    seed_genesis_state_validator(&sparse, &signing_key);
    attach_stateful_plugins(&sparse, None, Some(10));
    import_ncsp_file(&sparse, &no_hints).unwrap();
    let missing = reconcile_balance(&sparse, alice);
    assert_eq!(missing["blockhash"], seeded["blockhash"]);
    assert_eq!(missing["height_consistent"], true);
    assert_eq!(missing["tracker_binding_verified"], true);
    assert_eq!(missing["accounts"][0]["balances_complete"], true);
    assert_eq!(missing["accounts"][0]["balance"], serde_json::json!([]));
    assert_eq!(missing["ncsp_balance_seed"]["holder_hints"], 0);
    assert_eq!(missing["ncsp_balance_seed"]["nep17_verified_rows"], 0);
    sparse.shutdown().await.unwrap();

    cutoff_sys.shutdown().await.expect("shutdown cutoff");
    tip_sys.shutdown().await.expect("shutdown tip");
    dst.shutdown().await.expect("shutdown dst");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ncsp_v3_rejects_tampered_tip_state_root_and_tampered_tail_block() {
    isolate_ncsp_trust_env();
    let (settings, signing_key, bft_addr) = make_single_validator_settings();
    let cutoff_sys = make_test_system(settings.clone());
    let tip_sys = make_test_system(settings.clone());
    seed_genesis_state_validator(&cutoff_sys, &signing_key);
    seed_genesis_state_validator(&tip_sys, &signing_key);

    let genesis = tip_sys.genesis_block();
    let mut prev = genesis.hash();
    let mut ts = genesis.header.timestamp();
    for h in 1..=8u32 {
        ts += 15_000;
        let mut block = make_empty_block(prev, h, ts, bft_addr);
        if h == 4 || h == 8 {
            block.header.witness =
                sign_header_witness(&block.header, settings.network, &signing_key);
        }
        prev = block.hash();
        if h <= 4 {
            cutoff_sys
                .persist_block(block.clone())
                .expect("persist cutoff");
        }
        tip_sys.persist_block(block).expect("persist tip");
    }
    seed_state_validator_and_sign_root(&cutoff_sys, 4, settings.network, &signing_key);
    seed_state_validator_and_sign_root(&tip_sys, 8, settings.network, &signing_key);

    let tmp = tempfile::tempdir().expect("tempdir");
    let pkg = tmp.path().join("valid.v3.ncsp");
    export_ncsp_v3(
        cutoff_sys.store().as_ref(),
        tip_sys.store().as_ref(),
        None,
        &settings,
        ExportNcspV3Options {
            cutoff_height: 4,
            tip_height: 8,
            traceable_window: None,
            zstd_level: 3,
            token_holder_hints: Vec::new(),
        },
        &pkg,
    )
    .expect("export valid v3");

    // 1. Corrupt tip_state_root inside manifest -> Phase 4 post-replay StateRoot check MUST reject!
    let bad_root_pkg = tmp.path().join("bad_tip_root.v3.ncsp");
    {
        let mut src_f = std::fs::File::open(&pkg).expect("open valid");
        let (_hdr, mut manifest) = format::read_v3_manifest(&mut src_f).expect("read manifest");
        let mut rest = Vec::new();
        std::io::Read::read_to_end(&mut src_f, &mut rest).expect("read rest");
        manifest.tip_state_root.root_hash = UInt256::from([0xaa; 32]);
        let mut out = std::fs::File::create(&bad_root_pkg).expect("create bad_root");
        format::write_v3_manifest(&mut out, &manifest, 3).expect("write manifest");
        std::io::Write::write_all(&mut out, &rest).expect("write rest");
    }
    let dst1 = make_test_system(settings.clone());
    seed_genesis_state_validator(&dst1, &signing_key);
    let (_, tracker, _, _) = attach_stateful_plugins(&dst1, None, None);
    let err1 =
        import_ncsp_file(&dst1, &bad_root_pkg).expect_err("tampered tip_state_root must fail");
    assert!(
        err1.to_string()
            .contains("does not match manifest tip_state_root"),
        "unexpected error for tampered tip_state_root: {err1}"
    );
    assert_eq!(
        dst1.current_block_index(),
        0,
        "rejected Phase 4 NCSP v3 import must roll back unverified tail blocks"
    );
    assert!(
        !has_incomplete_ncsp_import(&dst1.store()),
        "rollback after Phase 4 rejection must clear the in-progress sentinel once wiped"
    );
    // Rollback clears both markers and then executes genesis through the
    // normal callbacks. Only the freshly committed genesis can remain.
    let restored = tracker.try_persisted_checkpoint().unwrap().unwrap();
    assert!(restored.verifies(settings.network, 0, dst1.genesis_block().hash()));
    assert_eq!(tracker.last_indexed_height(), Some(0));
    assert!(reconcile_balance(&dst1, UInt160::zero())["ncsp_balance_seed"].is_null());

    // 2. Flip a byte near the end inside a Section 7 tail frame -> SHA-256 tag / hash chain MUST reject!
    let bad_tail_pkg = tmp.path().join("bad_tail.v3.ncsp");
    let mut raw = std::fs::read(&pkg).expect("read pkg");
    let len = raw.len();
    raw[len - 10] ^= 0x55;
    std::fs::write(&bad_tail_pkg, &raw).expect("write bad tail");
    let dst2 = make_test_system(settings.clone());
    seed_genesis_state_validator(&dst2, &signing_key);
    assert!(
        import_ncsp_file(&dst2, &bad_tail_pkg).is_err(),
        "corrupted Section 7 tail frame must fail closed"
    );

    // 3. Refuse import into non-empty chain, and verify the existing store is NOT wiped.
    let err3 = import_ncsp_file(&cutoff_sys, &pkg).expect_err("non-empty store must be refused");
    assert!(
        err3.to_string()
            .contains("refuses to wipe a non-empty chain"),
        "unexpected error for non-empty chain: {err3}"
    );
    assert_eq!(
        cutoff_sys.current_block_index(),
        4,
        "preflight refusal must not wipe an existing healthy store"
    );

    // 4. Exporting tip_height < tip_store_height without a persisted StateRoot at tip_height must fail closed.
    let tip_no_sr =
        NeoSystem::new(settings.clone(), None, None).expect("tip without state service");
    {
        let mut p = tip_no_sr.genesis_block().hash();
        let mut t = tip_no_sr.genesis_block().header.timestamp();
        for h in 1..=8u32 {
            t += 15_000;
            let mut b = make_empty_block(p, h, t, bft_addr);
            if h == 4 || h == 8 {
                b.header.witness = sign_header_witness(&b.header, settings.network, &signing_key);
            }
            p = b.hash();
            tip_no_sr.persist_block(b).expect("persist no-sr block");
        }
    }
    let bad_export = tmp.path().join("missing_tip_sr.v3.ncsp");
    let err4 = export_ncsp_v3(
        cutoff_sys.store().as_ref(),
        tip_no_sr.store().as_ref(),
        None,
        &settings,
        ExportNcspV3Options {
            cutoff_height: 4,
            tip_height: 6,
            traceable_window: None,
            zstd_level: 3,
            token_holder_hints: Vec::new(),
        },
        &bad_export,
    )
    .expect_err("export at tip_height < tip_store_height without persisted StateRoot must fail");
    assert!(
        err4.to_string().contains("no persisted StateRoot record"),
        "unexpected error for missing historical tip StateRoot: {err4}"
    );

    cutoff_sys.shutdown().await.expect("shutdown cutoff");
    tip_sys.shutdown().await.expect("shutdown tip");
    tip_no_sr.shutdown().await.expect("shutdown tip_no_sr");
    dst1.shutdown().await.expect("shutdown dst1");
    dst2.shutdown().await.expect("shutdown dst2");
}
