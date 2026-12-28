//! Exercise both sides of the retained LedgerContract window on the signed
//! six-block fixture. Even heights contain transfers, odd heights are empty.
use super::super::{export, format, *};
use super::{Package, restore};
use crate::sync::ncsp::{self, detached_signature, download_fixture};
use neo_execution::native::ledger_contract::HashOrIndex;
use neo_protocol::signing_data::get_sign_data_vec;
use neo_storage::{StorageItem, StorageKey};
use neo_vm::{ScriptBuilder, VmState};
use neo_wallets::KeyPair;
use std::io::{BufWriter, Write};

fn chain_only(system: &NeoSystem) -> Stores {
    Stores {
        primary: system.store(),
        logs: None,
        tracker: None,
        reads: None,
        full: false,
    }
}

// Write the fixture's chain section directly so a corrected exporter cannot
// hide a regression in the receiving node's independent check.
fn write_chain(source: &Stores, mut manifest: format::Manifest, path: &Path) -> Result<()> {
    manifest.history.application_logs = None;
    manifest.history.tokens_tracker = None;
    manifest.history.state_reads = None;
    let mut rows = Vec::new();
    source
        .primary
        .try_snapshot()?
        .try_visit_logical_entries(&mut |k, v| {
            if !records::skip_export(k, false) {
                rows.push((k.to_vec(), v.to_vec()));
            }
            Ok(())
        })?;
    let mut out = BufWriter::new(File::create(path)?);
    manifest.write_header(&mut out)?;
    format::write_rows(&mut out, format::Section::Chain, &rows, 1)?;
    out.write_all(&[ncsp::format::TAG_EOF])?;
    format::write_counts(&mut out, [rows.len() as u64, 0, 0, 0])?;
    out.flush()?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsigned_checkpoint_rederives_progress_from_the_latest_verified_older_record() {
    use neo_system::state_service::{
        commit_handlers::{read_local_root_cursor, stage_validated_state_root_record},
        read_validated_root_cursor,
        record_schema::{local_root_cursor_key, validated_state_root_record_key},
    };
    let (source, target, key, path, dir) = download_fixture();
    let manifest = Package::open(&path, &path.with_extension("ncsp.sig"), key.public_key())
        .unwrap()
        .manifest;
    let tip = manifest.history.height;
    let (_, signer, _) = ncsp::tests::make_single_validator_settings();
    let signed = ncsp::tests::seed_state_validator_and_sign_root(
        &source,
        tip - 1,
        source.settings().network,
        &signer,
    );
    // Simulate a pre-cursor peer with a stale validated marker and an
    // unsigned tip. Exercise rollback and retry against the same store.
    let mut cache = StoreCache::new_from_store(source.store(), false);
    cache
        .try_delete(validated_state_root_record_key(tip))
        .unwrap();
    cache.try_delete(local_root_cursor_key()).unwrap();
    cache.try_commit().unwrap();
    drop(cache);
    let input = dir.path().join("previous.ncsp");
    let sig = input.with_extension("ncsp.sig");
    for case in ["wrong signature", "wrong root", "valid"] {
        let mut record = signed.clone();
        match case {
            "wrong signature" => record
                .witness
                .as_mut()
                .unwrap()
                .set_invocation_script(vec![0]),
            "wrong root" => record.root_hash = UInt256::from([7; 32]),
            _ => {}
        }
        let mut cache = StoreCache::new_from_store(source.store(), false);
        stage_validated_state_root_record(&cache, &record).unwrap();
        cache.try_commit().unwrap();
        drop(cache);
        write_chain(&chain_only(&source), manifest.clone(), &input).unwrap();
        detached_signature::sign_ncsp_file(&input, &sig, &key).unwrap();
        let package = Package::open(&input, &sig, key.public_key()).unwrap();
        let policy = serde_json::from_value(serde_json::json!({
            "schema": "neo-rs.ncsp.policy.v1", "root_authority": "pinned_checkpoint",
            "network": manifest.history.network, "genesis": manifest.genesis, "height": tip,
            "block_hash": manifest.history.block_hash, "state_root": manifest.history.state_root,
            "package_sha256": neo_cryptography::Hex::encode(package.digest),
            "operator_key_sha256": package.key_sha256, "expected_indexes": {}
        }))
        .unwrap();
        let evidence = super::Evidence {
            policy,
            rpc_origins: 2,
            proof: None,
        };
        use crate::sync::progress::{Phase, SyncKind, SyncProgress, Unit};
        let progress = SyncProgress::recording();
        progress.begin(SyncKind::NcspV4, Phase::VerifyingSignature);
        progress.target_height(tip);
        target
            .add_service::<SyncProgress, _>(progress.clone())
            .unwrap();
        let input_rows = package.counts[format::Section::Chain.index()];
        let result = restore(
            &target,
            &chain_only(&target),
            package,
            &[],
            Some(evidence),
            None,
        );
        let events = progress.events();
        assert!(events.iter().any(|e| {
            e.phase == Phase::RestoringLedger
                && e.unit == Some(Unit::Rows)
                && e.done == input_rows
                && e.total == Some(input_rows)
        }));
        assert!(events.iter().any(|e| {
            e.phase == Phase::CheckingLedger
                && e.unit == Some(Unit::Blocks)
                && e.done == u64::from(tip) + 1
                && e.total == Some(e.done)
                && e.target_height == Some(tip)
        }));
        assert_eq!(
            events.iter().any(|e| e.phase == Phase::Flushing),
            case == "valid"
        );
        if case != "valid" {
            let error = result.expect_err(case);
            assert!(
                format!("{error:#}").contains("previous StateRoot"),
                "{error:#}"
            );
            assert_eq!(target.current_block_index(), 0);
            assert!(!has_incomplete_ncsp_import(&target.store()));
            continue;
        }
        let (history, verified) = result.unwrap();
        assert!(!verified);
        assert!(
            !history
                .source
                .unwrap()
                .assurance
                .unwrap()
                .state_validator_witness
        );
        let cache = target.store_cache();
        assert_eq!(read_local_root_cursor(&cache).unwrap(), Some(tip));
        assert_eq!(read_validated_root_cursor(&cache).unwrap(), Some(tip - 1));
        assert_eq!(
            target.state_store_typed().unwrap().unwrap().root_indices(),
            (Some(tip), Some(tip - 1))
        );
    }
    for system in [source, target] {
        system.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreferenced_retained_transaction_fails_export_and_restore() {
    let (source, target, key, path, dir) = download_fixture();
    let ledger = LedgerContract::new();
    let stores = chain_only(&source);
    let mut cache = StoreCache::new_from_store(source.store(), false);
    let mut tx = ledger
        .get_block(&cache, HashOrIndex::Index(2))
        .unwrap()
        .unwrap()
        .transactions
        .remove(0);
    tx.set_nonce(tx.nonce() ^ u32::MAX);
    // Correct key, height and encoding, but the retained block at H1 is empty.
    let (k, v) = ledger
        .encode_transaction_entry(&tx, &tx.hash(), 1, VmState::NONE)
        .unwrap();
    cache.try_add(k, v).unwrap();
    cache.try_commit().unwrap();
    drop(cache);
    let out = dir.path().join("extra.ncsp");
    let exported = export::export_stores(&stores, source.settings(), &out, 1);
    let manifest = Package::open(&path, &path.with_extension("ncsp.sig"), key.public_key())
        .unwrap()
        .manifest;
    let input = dir.path().join("separate.ncsp");
    let sig = input.with_extension("ncsp.sig");
    write_chain(&stores, manifest, &input).unwrap();
    detached_signature::sign_ncsp_file(&input, &sig, &key).unwrap();
    let report = inspect(
        &input,
        &sig,
        key.public_key(),
        &Default::default(),
        None,
        None,
        &Default::default(),
    )
    .unwrap();
    assert_eq!(report["checks"]["ledger_checked"], false);
    let package = Package::open(&input, &sig, key.public_key()).unwrap();
    let restored = restore(
        &target,
        &Stores::attached(&target).unwrap(),
        package,
        &[],
        None,
        None,
    );
    assert!(
        exported.is_err() && restored.is_err(),
        "export={exported:?} restore={restored:?}"
    );
    for err in [exported.unwrap_err(), restored.unwrap_err()] {
        assert!(
            format!("{err:#}").contains("transaction body count"),
            "{err:#}"
        );
    }
    assert!(!out.exists());
    assert_eq!(target.current_block_index(), 0);
    assert!(
        !ledger
            .contains_transaction(&target.store_cache(), &tx.hash())
            .unwrap()
    );
    for system in [source, target] {
        system.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_transaction_reference_fails_even_with_matching_merkle_root() {
    let (source, target, _, _, dir) = download_fixture();
    let ledger = LedgerContract::new();
    let mut cache = StoreCache::new_from_store(source.store(), false);
    let old_hash = ledger.current_hash(&cache).unwrap();
    let block = ledger
        .get_trimmed_block(&cache, &old_hash)
        .unwrap()
        .unwrap();
    let mut header = block.header;
    cache.delete(
        ledger
            .encode_trimmed_block_entry(&header, &old_hash, &block.hashes)
            .unwrap()
            .0,
    );
    let hashes = [block.hashes[0]; 2];
    header.set_merkle_root(neo_cryptography::MerkleTree::compute_root(&hashes).unwrap());
    // Reuse the single-validator test identity in make_single_validator_settings.
    let mut seed = [0; 32];
    seed[31] = 7;
    let signer = KeyPair::from_private_key(&seed).unwrap();
    let data = get_sign_data_vec(&header, source.settings().network).unwrap();
    let mut script = ScriptBuilder::new();
    script.emit_push_byte_array(&signer.sign(&data).unwrap());
    header.witness.set_invocation_script(script.to_array());
    let hash = header.hash();
    let ((index, pointer), (key, body)) = ledger
        .encode_block_entries(&header, &hash, &hashes)
        .unwrap();
    cache.try_update(index, pointer).unwrap();
    cache.try_add(key, body).unwrap();
    ledger
        .set_current_block_state(cache.data_cache(), &hash, header.index())
        .unwrap();
    cache.try_commit().unwrap();
    drop(cache);
    let out = dir.path().join("repeated.ncsp");
    let err = export::export_stores(&chain_only(&source), source.settings(), &out, 1).unwrap_err();
    assert!(
        format!("{err:#}").contains("duplicate transaction"),
        "{err:#}"
    );
    assert!(!out.exists());
    for system in [source, target] {
        system.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clipped_window_excludes_older_bodies_historical_hashes_and_conflict_stubs() {
    let (source, target, key, path, dir) = download_fixture();
    let ledger = LedgerContract::new();
    let mut settings = source.settings().clone();
    settings.max_traceable_blocks = 3;
    let mut history = Package::open(&path, &path.with_extension("ncsp.sig"), key.public_key())
        .unwrap()
        .manifest
        .history;
    history.ledger_from = 4;
    history.compact_through = Some(4);
    let mut cache = StoreCache::new_from_store(source.store(), false);
    let predecessor = ledger.get_block_hash_by_index(&cache, 3).unwrap().unwrap();
    // Clip old block bodies while retaining H2's full transaction and H3's index.
    for height in 1..4 {
        let hash = ledger
            .get_block_hash_by_index(&cache, height)
            .unwrap()
            .unwrap();
        let block = ledger.get_trimmed_block(&cache, &hash).unwrap().unwrap();
        let ((index, _), (key, _)) = ledger
            .encode_block_entries(&block.header, &hash, &block.hashes)
            .unwrap();
        if height < 3 {
            cache.delete(index);
        }
        cache.delete(key);
    }
    let (k, v) = ledger
        .encode_transaction_hash_only_entry(&UInt256::from([0x77; 32]), 1)
        .unwrap();
    cache.try_add(k, v).unwrap();
    let stub = ledger.transaction_storage_key(&UInt256::from([0x33; 32]));
    let mut signer = stub.to_array();
    signer.extend_from_slice(&[0x44; 20]);
    for key in [stub, StorageKey::from_bytes(&signer)] {
        // Canonical conflict stub is a one-integer struct containing the height.
        cache
            .try_add(key, StorageItem::from_bytes(vec![0x41, 1, 0x21, 1, 5]))
            .unwrap();
    }
    cache
        .try_add(
            SnapshotHistory::key(),
            StorageItem::from_bytes(serde_json::to_vec(&history).unwrap()),
        )
        .unwrap();
    cache.try_commit().unwrap();
    drop(cache);
    source.set_traceable_ledger_floor(4, predecessor).unwrap();
    let out = dir.path().join("clipped.ncsp");
    export::export_stores(&chain_only(&source), &settings, &out, 1).unwrap();
    let progress = crate::sync::progress::SyncProgress::recording();
    let mut file = std::fs::File::open(&out).unwrap();
    let (manifest, _) = format::Manifest::read_header(&mut file).unwrap();
    chain::check(&source.store_cache(), &settings, &manifest, None, &progress).unwrap();
    let event = progress.snapshot().unwrap();
    // Check genesis and H4..=6. The omitted H1..=3 were never verified.
    assert_eq!((event.done, event.total), (4, Some(4)));
    for system in [source, target] {
        system.shutdown().await.unwrap();
    }
}
