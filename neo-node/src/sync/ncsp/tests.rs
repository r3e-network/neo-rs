//! Unit and tamper-rejection tests for `NCSP v1` (`.ncsp`).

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
use neo_storage::persistence::StoreProvider;
use neo_storage::persistence::providers::MemoryStoreProvider;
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

fn make_single_validator_settings() -> (ProtocolSettings, KeyPair, UInt160) {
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

fn make_test_system(settings: ProtocolSettings) -> Arc<NeoSystem> {
    let provider: Arc<dyn StoreProvider> = Arc::new(MemoryStoreProvider::new());
    let state_settings = StateServiceSettings {
        full_state: false,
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
async fn ncsp_hybrid_roundtrip_verifies_state_roots_witness_and_restart_hydration() {
    let (settings, signing_key, bft_addr) = make_single_validator_settings();
    let (src, blocks) = build_hybrid_chain(&settings, &signing_key, bft_addr);
    let tmp = tempfile::tempdir().expect("tempdir");
    let pkg = tmp.path().join("chain.0-60.ncsp");

    let report = export_ncsp_range(
        src.store().as_ref(),
        &settings,
        ExportNcspOptions {
            start: 0,
            end: 60,
            traceable_window: Some(21), // 0..=39 ancient, 40..=60 traceable
            epoch_interval: 20,
            zstd_level: 3,
        },
        &pkg,
    )
    .expect("export ncsp");
    assert_eq!(report.traceable_window_start, 40);
    assert!(report.ancient_empty_blocks_folded >= 30);
    assert_eq!(report.ancient_tx_blocks, 1);
    assert_eq!(report.traceable_blocks, 21);
    assert_eq!(report.traceable_tx_blocks, 1);
    assert!(is_ncsp_file(&pkg).expect("is_ncsp"));
    verify_ncsp_file_header(&pkg).expect("verify header");

    let expected_root_60 = read_state_root_record(&src.store_cache(), 60)
        .expect("read src root")
        .expect("root 60")
        .root_hash;
    let expected_hash_60 = blocks.last().unwrap().hash();

    let dst = make_test_system(settings.clone());
    let summary = import_ncsp_file(&dst, &pkg).expect("import ncsp");
    assert_eq!(summary.final_height, 60);
    assert!(summary.tip_witness_verified);
    assert!(summary.epoch_roots_verified >= 3);

    let actual_root_60 = read_state_root_record(&dst.store_cache(), 60)
        .expect("read dst root")
        .expect("root 60")
        .root_hash;
    assert_eq!(actual_root_60, expected_root_60);

    let ledger = LedgerContract::new();
    let dcache = dst.store_cache();
    assert_eq!(ledger.current_index(&dcache).expect("idx"), 60);
    assert_eq!(
        ledger.current_hash(&dcache).expect("hash"),
        expected_hash_60
    );
    assert!(
        ledger
            .get_block(&dcache, HashOrIndex::Index(45))
            .expect("get 45")
            .is_some()
    );
    assert!(
        ledger
            .get_block(&dcache, HashOrIndex::Index(60))
            .expect("get 60")
            .is_some()
    );

    // Verify floor-aware trailing-window AND full hydration both succeed cleanly!
    let ledger_ctx = Arc::new(neo_execution::ledger::LedgerContext::new());
    let header_cache = Arc::new(neo_execution::ledger::HeaderCache::new());
    neo_execution::ledger::hydrate_ledger_trailing_window(&dcache, &ledger_ctx, &header_cache)
        .expect("trailing hydration");
    let ledger_ctx2 = Arc::new(neo_execution::ledger::LedgerContext::new());
    let header_cache2 = Arc::new(neo_execution::ledger::HeaderCache::new());
    neo_execution::ledger::hydrate_ledger(&dcache, &ledger_ctx2, &header_cache2)
        .expect("full hydration with floor");

    src.shutdown().await.expect("shutdown src");
    dst.shutdown().await.expect("shutdown dst");
}

#[tokio::test]
async fn ncsp_rejects_tampered_nonce_and_tampered_state_root_and_bad_witness() {
    let (settings, signing_key, bft_addr) = make_single_validator_settings();
    let (src, _blocks) = build_hybrid_chain(&settings, &signing_key, bft_addr);
    let tmp = tempfile::tempdir().expect("tempdir");
    let pkg = tmp.path().join("clean.ncsp");

    export_ncsp_range(
        src.store().as_ref(),
        &settings,
        ExportNcspOptions {
            start: 0,
            end: 60,
            traceable_window: Some(21),
            epoch_interval: 20,
            zstd_level: 3,
        },
        &pkg,
    )
    .expect("export clean");

    // 1) Flip 1 byte in Section 3 nonce region (near tail of file) -> digest/chain must reject.
    let mut raw = std::fs::read(&pkg).expect("read pkg");
    let tag_pos = raw
        .windows(1)
        .enumerate()
        .skip(format::NCSP_HEADER_SIZE)
        .find_map(|(i, w)| (w[0] == format::TAG_SECTION3_FRAME && i + 50 < raw.len()).then_some(i))
        .expect("find section 3 tag");
    let mut bad_nonce = raw.clone();
    bad_nonce[tag_pos + 45] ^= 0x01;
    let bad_nonce_path = tmp.path().join("bad_nonce.ncsp");
    std::fs::write(&bad_nonce_path, &bad_nonce).expect("write bad nonce");
    let dst1 = make_test_system(settings.clone());
    assert!(import_ncsp_file(&dst1, &bad_nonce_path).is_err());
    dst1.shutdown().await.expect("shutdown dst1");

    // 2) Flip 1 byte inside compressed manifest -> manifest SHA-256 tag must reject.
    raw[format::NCSP_HEADER_SIZE + 2] ^= 0x80;
    let bad_manifest_path = tmp.path().join("bad_manifest.ncsp");
    std::fs::write(&bad_manifest_path, &raw).expect("write bad manifest");
    let dst2 = make_test_system(settings.clone());
    assert!(import_ncsp_file(&dst2, &bad_manifest_path).is_err());
    dst2.shutdown().await.expect("shutdown dst2");

    // 3) Re-export with corrupted EpochRootAnchor root_hash -> fail closed on anchor check.
    let bad_root_path = tmp.path().join("bad_root.ncsp");
    let mut f = std::fs::File::open(&pkg).expect("open clean");
    let (_h, mut manifest) = format::read_manifest(&mut f).expect("read manifest");
    manifest.epoch_roots[0].root_hash = UInt256::from([0xAA; 32]);
    let mut rest = Vec::new();
    std::io::Read::read_to_end(&mut f, &mut rest).expect("read rest");
    let mut out = std::fs::File::create(&bad_root_path).expect("create bad root");
    format::write_manifest(
        &mut out,
        &manifest,
        format::FLAG_HAS_ANCIENT_SECTION | format::FLAG_HAS_TRACEABLE_SECTION,
        3,
    )
    .expect("write bad manifest");
    std::io::Write::write_all(&mut out, &rest).expect("write rest");
    drop(out);
    let dst3 = make_test_system(settings.clone());
    let err = import_ncsp_file(&dst3, &bad_root_path).expect_err("bad anchor must fail");
    assert!(
        err.to_string().contains("StateRoot mismatch"),
        "unexpected err: {err}"
    );
    dst3.shutdown().await.expect("shutdown dst3");

    // 4) Re-export with flipped tip_header witness -> fail closed on BFT multi-sig verification.
    let bad_sig_path = tmp.path().join("bad_sig.ncsp");
    let mut f = std::fs::File::open(&pkg).expect("open clean");
    let (_h, mut manifest) = format::read_manifest(&mut f).expect("read manifest");
    let mut inv = manifest.tip_header.witness.invocation_script().to_vec();
    let ver = manifest.tip_header.witness.verification_script().to_vec();
    *inv.last_mut().expect("non-empty sig") ^= 0x01;
    manifest.tip_header.witness = Witness::new_with_scripts(inv, ver);
    let mut rest = Vec::new();
    std::io::Read::read_to_end(&mut f, &mut rest).expect("read rest");
    let mut out = std::fs::File::create(&bad_sig_path).expect("create bad sig");
    format::write_manifest(
        &mut out,
        &manifest,
        format::FLAG_HAS_ANCIENT_SECTION | format::FLAG_HAS_TRACEABLE_SECTION,
        3,
    )
    .expect("write bad sig manifest");
    std::io::Write::write_all(&mut out, &rest).expect("write rest");
    drop(out);
    let dst4 = make_test_system(settings.clone());
    let err = import_ncsp_file(&dst4, &bad_sig_path).expect_err("bad witness must fail");
    assert!(err.to_string().contains("witness"), "unexpected err: {err}");
    dst4.shutdown().await.expect("shutdown dst4");

    src.shutdown().await.expect("shutdown src");
}

#[tokio::test]
async fn ncsp_v2_roundtrip_keeps_traceable_ledger_and_rejects_tampering() {
    isolate_ncsp_trust_env();
    let (mut settings, signing_key, bft_addr) = make_single_validator_settings();
    settings.max_traceable_blocks = 16;
    let (src, blocks) = build_hybrid_chain(&settings, &signing_key, bft_addr);
    let tmp = tempfile::tempdir().expect("tempdir");
    let pkg = tmp.path().join("chain.v2.ncsp");

    let short = export_ncsp_v2(
        src.store().as_ref(),
        &settings,
        ExportNcspV2Options {
            tip: 60,
            traceable_window: Some(1),
            zstd_level: 3,
        },
        &pkg,
    );
    assert!(
        short.is_err(),
        "window below MaxTraceableBlocks must be rejected"
    );

    let report = export_ncsp_v2(
        src.store().as_ref(),
        &settings,
        ExportNcspV2Options {
            tip: 60,
            traceable_window: None,
            zstd_level: 3,
        },
        &pkg,
    )
    .expect("export v2");
    assert_eq!(report.tip_height, 60);
    assert_eq!(report.anchor_window_start, 45);
    assert!(report.ledger_records >= 2);

    let expected_root_record = read_state_root_record(&src.store_cache(), 60)
        .expect("read src root")
        .expect("root 60");
    let expected_root = expected_root_record.root_hash;
    let tx10 = blocks[9].transactions[0].hash();

    let dst = make_test_system(settings.clone());
    let summary = import_ncsp_file(&dst, &pkg).expect("import v2");
    assert_eq!(summary.final_height, 60);
    assert_eq!(summary.traceable_window_start, 45);
    let actual_root = read_state_root_record(&dst.store_cache(), 60)
        .expect("read dst root")
        .expect("root 60")
        .root_hash;
    assert_eq!(actual_root, expected_root);
    if expected_root_record.witness.is_some() {
        super::import::verify_tip_state_root_witness(
            &dst,
            &super::format::EpochRootAnchor {
                height: 60,
                root_hash: expected_root,
                witness: expected_root_record.witness.clone(),
            },
            &settings,
        )
        .expect("imported committee state-root witness");
        let mut bad = expected_root_record.witness.clone().expect("witness");
        let mut inv = bad.invocation_script().to_vec();
        if let Some(byte) = inv.first_mut() {
            *byte ^= 0x01;
        }
        bad = Witness::new_with_scripts(inv, bad.verification_script().to_vec());
        assert!(
            super::import::verify_tip_state_root_witness(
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
        "historical transaction hashes must survive v2 import"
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
        Err(_) => panic!("NCSP v2 import panicked on {}", path.display()),
    }
}

#[tokio::test]
async fn ncsp_v2_state_matches_source_and_mutated_packages_fail_closed() {
    isolate_ncsp_trust_env();
    let (mut settings, signing_key, bft_addr) = make_single_validator_settings();
    settings.max_traceable_blocks = 16;
    let (src, blocks) = build_hybrid_chain(&settings, &signing_key, bft_addr);
    let tmp = tempfile::tempdir().expect("tempdir");
    let pkg = tmp.path().join("valid.ncsp");
    export_ncsp_v2(
        src.store().as_ref(),
        &settings,
        ExportNcspV2Options {
            tip: 60,
            traceable_window: None,
            zstd_level: 3,
        },
        &pkg,
    )
    .expect("export v2");

    let dst = make_test_system(settings.clone());
    import_ncsp_file(&dst, &pkg).expect("import valid v2");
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
        "ncsp v2 mutation corpus: rejected={rejected} accepted_equivalent={accepted_equivalent}"
    );

    src.shutdown().await.expect("shutdown src");
    dst.shutdown().await.expect("shutdown dst");
}

#[tokio::test]
async fn ncsp_v2_refuses_to_wipe_non_empty_lagging_chain() {
    isolate_ncsp_trust_env();
    let (mut settings, signing_key, bft_addr) = make_single_validator_settings();
    settings.max_traceable_blocks = 16;
    let (src, blocks) = build_hybrid_chain(&settings, &signing_key, bft_addr);
    let tmp = tempfile::tempdir().expect("tempdir");
    let pkg = tmp.path().join("valid.ncsp");
    export_ncsp_v2(
        src.store().as_ref(),
        &settings,
        ExportNcspV2Options {
            tip: 60,
            traceable_window: None,
            zstd_level: 3,
        },
        &pkg,
    )
    .expect("export v2");

    // Advance destination chain to height 3 so it represents a lagging non-empty store.
    let dst = make_test_system(settings.clone());
    for block in blocks.iter().take(3) {
        dst.persist_block(block.clone()).expect("persist block");
    }
    assert_eq!(dst.current_block_index(), 3);
    let height_3_hash = blocks[2].hash();

    let err = import_ncsp_file(&dst, &pkg)
        .expect_err("NCSP v2 import must refuse to wipe a non-empty lagging chain");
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
async fn ncsp_v2_rejects_bad_tip_witness_without_wiping_store() {
    isolate_ncsp_trust_env();
    let (mut settings, signing_key, bft_addr) = make_single_validator_settings();
    settings.max_traceable_blocks = 16;
    let (src, _blocks) = build_hybrid_chain(&settings, &signing_key, bft_addr);
    let tmp = tempfile::tempdir().expect("tempdir");
    let pkg = tmp.path().join("valid.ncsp");
    export_ncsp_v2(
        src.store().as_ref(),
        &settings,
        ExportNcspV2Options {
            tip: 60,
            traceable_window: None,
            zstd_level: 3,
        },
        &pkg,
    )
    .expect("export v2");

    // Rewrite manifest with a corrupted tip_header BFT witness.
    let bad_witness_pkg = tmp.path().join("bad_tip_witness.ncsp");
    let mut f = std::fs::File::open(&pkg).expect("open valid");
    let (_hdr, mut manifest) = format::read_v2_manifest(&mut f).expect("read v2 manifest");
    let mut inv = manifest.tip_header.witness.invocation_script().to_vec();
    let ver = manifest.tip_header.witness.verification_script().to_vec();
    *inv.last_mut().expect("non-empty tip witness") ^= 0xFF;
    manifest.tip_header.witness = Witness::new_with_scripts(inv, ver);
    let mut rest = Vec::new();
    std::io::Read::read_to_end(&mut f, &mut rest).expect("read frames");
    let mut out = std::fs::File::create(&bad_witness_pkg).expect("create bad pkg");
    format::write_v2_manifest(&mut out, &manifest, 3).expect("write v2 manifest");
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
        "invalid NCSP v2 package must fail before wiping the store"
    );

    src.shutdown().await.expect("shutdown src");
    dst.shutdown().await.expect("shutdown dst");
}

#[tokio::test]
async fn ncsp_v2_rejects_trailing_bytes_after_eof() {
    isolate_ncsp_trust_env();
    let (mut settings, signing_key, bft_addr) = make_single_validator_settings();
    settings.max_traceable_blocks = 16;
    let (src, _) = build_hybrid_chain(&settings, &signing_key, bft_addr);
    let tmp = tempfile::tempdir().expect("tempdir");
    let pkg = tmp.path().join("valid.ncsp");
    export_ncsp_v2(
        src.store().as_ref(),
        &settings,
        ExportNcspV2Options {
            tip: 60,
            traceable_window: None,
            zstd_level: 3,
        },
        &pkg,
    )
    .expect("export v2");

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
