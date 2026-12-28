use super::*;
use neo_execution::application_engine::NativeStateReader;
use neo_execution::native::composition::StandardNativeStateReader;
use neo_execution::native::oracle_request::OracleRequestStackProjection;
use neo_execution::{NativeContract, OracleContract};
use neo_protocol::OracleRequest;
use neo_storage::persistence::StoreCache;
use neo_storage::{StorageItem, StorageKey};
use neo_vm::{ExecutionEngineLimits, binary_serializer::BinarySerializer};

#[tokio::test]
async fn pending_oracle_preserves_original_signers_beyond_traceable_window() {
    isolate_ncsp_trust_env();
    let (mut settings, key, bft) = make_single_validator_settings();
    settings.max_traceable_blocks = 16;
    let (src, blocks) = build_hybrid_chain(&settings, &key, bft);
    let original = &blocks[9].transactions[0];
    let hash = original.hash();
    assert!(!original.signers().is_empty());

    // At H60 the usual window starts at H45. A pending callback still needs
    // the H10 transaction for the VM's original signer lookup.
    let id = 1u64;
    let oracle = OracleContract::new();
    let request = OracleRequest::new(
        hash,
        10_000_000,
        "https://example.invalid".into(),
        None,
        UInt160::from([1; 20]),
        "callback".into(),
        vec![0],
    );
    let bytes = BinarySerializer::serialize_stack_value(
        &request.to_stack_value(),
        &ExecutionEngineLimits::default(),
    )
    .expect("serialize pending request");
    {
        let mut cache = StoreCache::new_from_store(src.store(), false);
        cache.update(
            StorageKey::create_with_bytes(oracle.id(), 0x07, &id.to_be_bytes()),
            StorageItem::from_bytes(bytes),
        );
        let mut root_key = vec![0xf0];
        root_key.extend_from_slice(&60u32.to_be_bytes());
        cache.delete(StorageKey::new(i32::MIN, root_key));
        cache.try_commit().expect("commit pending request");
    }
    let handlers = src.state_commit_handlers().expect("state handlers");
    neo_system::state_service::snap_sync::rebuild_mpt_from_plain_state(
        &src.store(),
        60,
        handlers.is_full_state(),
    )
    .expect("rebuild cutoff root");
    handlers.recover_from_storage().expect("reload cutoff root");
    let reader = StandardNativeStateReader;
    assert_eq!(
        reader
            .oracle_original_signers(src.store_cache().data_cache(), id)
            .expect("source signer lookup")
            .as_deref(),
        Some(original.signers())
    );

    let tmp = tempfile::tempdir().expect("tempdir");
    let pkg = tmp.path().join("pending-oracle.ncsp");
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
    .expect("export with pending request");
    let dst = make_test_system(settings);
    let summary = import_ncsp_file(&dst, &pkg).expect("import with pending request");
    assert_eq!(summary.final_height, 60);
    let cache = dst.store_cache();
    let restored = oracle
        .get_request(cache.data_cache(), id)
        .expect("read restored request")
        .expect("pending request");
    assert_eq!(restored.original_tx_id, hash);
    let ledger = LedgerContract::new();
    assert!(
        ledger
            .contains_transaction(&cache, &hash)
            .expect("original hash")
    );
    let state = ledger
        .get_transaction_state(&cache, &hash)
        .expect("original transaction");
    let signers = reader
        .oracle_original_signers(cache.data_cache(), id)
        .expect("restored signer lookup");
    assert_eq!(
        signers.as_deref(),
        Some(original.signers()),
        "missing original signers with window starting at H{}",
        summary.traceable_window_start
    );
    let state = state.expect("original transaction body");
    assert_eq!(state.block_index(), 10);
    assert_eq!(state.transaction().hash(), hash);
    assert_eq!(summary.traceable_window_start, 10);
    drop(cache);
    dst.shutdown().await.unwrap();
    src.shutdown().await.unwrap();
}
