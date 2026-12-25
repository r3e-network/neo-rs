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
async fn ncsp_v1_rejects_trailing_bytes_after_eof() {
    isolate_ncsp_trust_env();
    let (settings, signing_key, bft_addr) = make_single_validator_settings();
    let (src, _) = build_hybrid_chain(&settings, &signing_key, bft_addr);
    let tmp = tempfile::tempdir().expect("tempdir");
    let pkg = tmp.path().join("valid.ncsp");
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
    .expect("export v1");

    let mut bytes = std::fs::read(&pkg).expect("read package");
    bytes.extend_from_slice(b"trail");
    let trailed = tmp.path().join("trailed.ncsp");
    std::fs::write(&trailed, bytes).expect("write trailed package");

    let dst = make_test_system(settings.clone());
    let err = import_ncsp_file(&dst, &trailed).expect_err("trailing bytes must fail closed");
    assert!(
        err.to_string().contains("trailing bytes"),
        "unexpected error: {err}"
    );
    dst.shutdown().await.expect("shutdown dst");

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

#[tokio::test]
async fn ncsp_v2_preserves_and_persists_validated_state_root_witness() {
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
        // Clear old height-0 local state root (PREFIX_STATE_ROOT = 0xf0) so
        // rebuild_mpt_from_plain_state computes the new height-0 root including
        // the seeded validator role.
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
    .expect("export witnessed v2");

    let mut f = std::fs::File::open(&pkg).expect("open pkg");
    let (_hdr, manifest) = format::read_v2_manifest(&mut f).expect("read v2 manifest");
    assert!(
        manifest.state_root.witness.is_some(),
        "export_ncsp_v2 must embed validated StateRoot witness from PREFIX_VALIDATED_STATE_ROOT"
    );
    assert_eq!(manifest.state_root.root_hash, signed_root.root_hash);

    let dst = make_test_system(settings.clone());
    import_ncsp_file(&dst, &pkg).expect("import witnessed v2");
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
        "import_ncsp_v2 must persist verified StateRoot witness into PREFIX_VALIDATED_STATE_ROOT"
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

fn seed_state_validator_and_sign_root(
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
    neo_system::state_service::snap_sync::rebuild_mpt_from_plain_state(&sys.store(), 0, false)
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
    let (_dst_logs_svc, _dst_tracker_svc, dst_logs_store, dst_tracker_store) =
        attach_stateful_plugins(&dst, Some(15), Some(5));

    let summary = import_ncsp_file(&dst, &pkg).expect("import NCSP v3");
    assert_eq!(summary.final_height, 30);
    assert_eq!(summary.epoch_roots_verified, 2);
    assert!(summary.tip_witness_verified);
    assert_eq!(summary.traceable_tx_blocks, 7);
    assert_eq!(summary.traceable_empty_blocks_folded, 8);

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
    let err1 =
        import_ncsp_file(&dst1, &bad_root_pkg).expect_err("tampered tip_state_root must fail");
    assert!(
        err1.to_string()
            .contains("does not match manifest tip_state_root"),
        "unexpected error for tampered tip_state_root: {err1}"
    );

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

    // 3. Refuse import into non-empty chain.
    let err3 = import_ncsp_file(&cutoff_sys, &pkg).expect_err("non-empty store must be refused");
    assert!(
        err3.to_string()
            .contains("refuses to wipe a non-empty chain"),
        "unexpected error for non-empty chain: {err3}"
    );

    cutoff_sys.shutdown().await.expect("shutdown cutoff");
    tip_sys.shutdown().await.expect("shutdown tip");
    dst1.shutdown().await.expect("shutdown dst1");
    dst2.shutdown().await.expect("shutdown dst2");
}
