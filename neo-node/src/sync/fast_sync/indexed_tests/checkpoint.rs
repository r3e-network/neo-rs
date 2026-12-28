//! Accept an operator-signed package without a StateValidator witness only
//! under an explicit local checkpoint, never by inheriting the source cursor.
use super::*;
use axum::{Json, routing::post};
use neo_storage::persistence::StoreCache;
use neo_system::snapshot_history::{SnapshotIndex, SnapshotRootAuthority};
use neo_system::state_service::{
    commit_handlers::{read_state_root_record, read_validated_state_root_record},
    read_validated_root_cursor,
    record_schema::validated_state_root_record_key,
};
use serde_json::{Value, json};

const POLICY: &str = "checkpoint.json";

// Derive the expected section pin from the original logical index, before
// packaging. The v4 section digest covers the tag, encoded rows and count.
fn reads_pin(source: &NeoSystem) -> String {
    let store = source.state_reads().persistent_store().unwrap();
    let mut bytes = b"neo-rs:NCSP:section:v4\0\x0b".to_vec();
    let mut count = 0u64;
    store
        .try_snapshot()
        .unwrap()
        .try_visit_logical_entries(&mut |key, value| {
            for len in [key.len(), value.len()] {
                bytes.extend_from_slice(&u32::try_from(len).unwrap().to_le_bytes());
            }
            bytes.extend_from_slice(key);
            bytes.extend_from_slice(value);
            count += 1;
            Ok(())
        })
        .unwrap();
    assert!(count > 0);
    bytes.extend_from_slice(&count.to_le_bytes());
    Hex::encode(Crypto::sha256(&bytes))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn indexed_checkpoint_without_witness_keeps_validation_separate() {
    if std::env::var_os(CHILD).is_some() {
        receive().await;
        return;
    }
    let (source, unused, operator, _, dir) = ncsp::download_fixture();
    unused.shutdown().await.unwrap();
    let tip = source.current_block_index();
    let mut cache = StoreCache::new_from_store(source.store(), false);
    assert!(
        read_validated_state_root_record(&cache, tip)
            .unwrap()
            .is_some()
    );
    cache
        .try_delete(validated_state_root_record_key(tip))
        .unwrap();
    cache.try_commit().unwrap();
    drop(cache);
    let cache = source.store_cache();
    assert_eq!(read_validated_root_cursor(&cache).unwrap(), Some(tip));
    assert!(
        read_validated_state_root_record(&cache, tip)
            .unwrap()
            .is_none()
    );
    let root = read_state_root_record(&cache, tip).unwrap().unwrap();
    assert!(root.witness.is_none());
    let hash = neo_execution::LedgerContract::new()
        .current_hash(&cache)
        .unwrap();
    drop(cache);
    let reads = reads_pin(&source);
    let path = dir.path().join("tip.ncsp");
    let sig = path.with_extension("ncsp.sig");
    ncsp::indexed::export_attached(&source, &path, 1).unwrap();
    detached_signature::sign_ncsp_file(&path, &sig, &operator).unwrap();
    let bytes = fs::read(path).unwrap();
    let policy = json!({
        "schema":"neo-rs.ncsp.policy.v1", "root_authority":"pinned_checkpoint",
        "network":source.settings().network, "genesis":source.genesis_block().hash().to_string(),
        "height":tip, "block_hash":hash.to_string(), "state_root":root.root_hash.to_string(),
        "package_sha256":Hex::encode(Crypto::sha256(&bytes)),
        "operator_key_sha256":Hex::encode(Crypto::sha256(operator.public_key())),
        "expected_indexes":{"state_reads": reads},
    });
    fs::write(dir.path().join(POLICY), policy.to_string()).unwrap();
    source.shutdown().await.unwrap();

    let primary = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let other = TcpListener::bind("127.0.0.2:0").await.unwrap();
    let urls = format!(
        "http://{},http://{}",
        primary.local_addr().unwrap(),
        other.local_addr().unwrap()
    );
    let rpc = Router::new().route(
        "/",
        post(move |Json(request): Json<Value>| async move {
            assert_eq!(request["params"], json!([tip]));
            let result = match request["method"].as_str().unwrap() {
                "getblockhash" => json!(hash.to_string()),
                "getstateroot" => {
                    json!({"index":tip, "roothash":root.root_hash.to_string(), "witnesses":[]})
                }
                method => panic!("unexpected method {method}"),
            };
            Json(json!({"jsonrpc":"2.0", "id":request["id"], "result":result}))
        }),
    );
    let second = serve(other, rpc.clone());
    let mirror = file(rpc, "/tip.ncsp", bytes);
    let first = serve(
        primary,
        file(mirror, "/tip.ncsp.sig", fs::read(sig).unwrap()),
    );
    run_child(
        "checkpoint::indexed_checkpoint_without_witness_keeps_validation_separate",
        Some(&operator),
        dir.path(),
        Some(&urls),
    );
    first.abort();
    second.abort();
}

async fn receive() {
    let target = ncsp::download_target();
    target.persist_genesis_if_absent().unwrap();
    let reads = target.state_reads();
    reads.set_persistent_store(Arc::new(MemoryStore::new()));
    reads.set_enabled(true);
    let roots = target.state_store_typed().unwrap().unwrap();
    let before = roots.root_indices();
    let mut policy: Value = serde_json::from_slice(&fs::read(POLICY).unwrap()).unwrap();
    let tip = u32::try_from(policy["height"].as_u64().unwrap()).unwrap();
    let root = format!("{tip}:{}", policy["state_root"].as_str().unwrap());
    ncsp::set_trusted_state_root(&root);
    let urls = ncsp::external_roots::configured_rpc_endpoints().unwrap();
    let mut settings = FastSyncSection {
        url: Some(format!("{}/tip.ncsp", urls[0])),
        package_sha256: Some(
            crate::config::parse_ncsp_package_sha256(policy["package_sha256"].as_str().unwrap())
                .unwrap(),
        ),
        trusted_state_root: Some(root),
        ..profile()
    };
    rejects(
        &target,
        &settings,
        "no configured RPC returned a state-validator witness",
    )
    .await;
    assert_eq!(roots.root_indices(), before);
    assert!(reads.get_block(tip).is_none());

    settings.ncsp_policy = Some(POLICY.into());
    download(&target, &settings, true).await.unwrap();
    assert_eq!(target.current_block_index(), tip);
    assert!(reads.get_block(tip).is_some());
    let cache = target.store_cache();
    let history = SnapshotHistory::read_bound(&cache, TESTNET_MAGIC, tip)
        .unwrap()
        .unwrap();
    assert_eq!(history.state_root, policy["state_root"].as_str().unwrap());
    assert_eq!(history.block_hash, policy["block_hash"].as_str().unwrap());
    let evidence = history.source.unwrap().assurance.unwrap();
    assert_eq!(
        evidence.root_authority,
        SnapshotRootAuthority::PinnedCheckpoint
    );
    assert_eq!(evidence.rpc_origins, 2);
    assert_eq!(evidence.matched_indexes, [SnapshotIndex::StateReads]);
    assert!(!evidence.state_validator_witness);
    assert!(evidence.proof.is_none());
    assert!(
        read_validated_state_root_record(&cache, tip)
            .unwrap()
            .is_none()
    );
    assert_eq!(read_validated_root_cursor(&cache).unwrap(), None);
    drop(cache);
    assert_eq!(roots.root_indices(), (Some(tip), None));

    persist_next(&target);
    assert_eq!(target.current_block_index(), tip + 1);
    assert_eq!(roots.root_indices(), (Some(tip + 1), None));
    assert!(reads.get_block(tip + 1).is_some());
    // A regular restart checks the original evidence without the mirror.
    settings.url = Some(format!("{}/unused-catalog.json", urls[0]));
    download(&target, &settings, false).await.unwrap();
    policy["root_authority"] = json!("state_validator");
    fs::write(POLICY, policy.to_string()).unwrap();
    let err = download(&target, &settings, false).await.unwrap_err();
    assert!(err.to_string().contains("root authority"), "{err:#}");
    assert_eq!(target.current_block_index(), tip + 1);
    assert_eq!(roots.root_indices(), (Some(tip + 1), None));
    target.shutdown().await.unwrap();
}
