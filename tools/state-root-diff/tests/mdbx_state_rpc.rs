//! Compare the state RPC shortcuts with the same committed MDBX view.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use neo_execution::{NativeContract, PolicyContract};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::{Block, Header, Witness};
use neo_rpc_server::{RpcHandler, RpcServer, RpcServerState};
use neo_storage::StorageKey;
use neo_storage::persistence::providers::mdbx::{MdbxConfig, MdbxStoreProvider};
use neo_storage::persistence::storage::StorageConfig;
use neo_system::NeoSystem;
use neo_system::state_service::commit_handlers::{
    read_state_root_from_snapshot, stage_validated_state_root_record,
};
use neo_system::state_service::{StateServiceSettings, UnhandledExceptionPolicy};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mdbx_state_rpc_reads_and_proofs_match_the_pinned_snapshot() {
    for full_state in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let settings = ProtocolSettings::mainnet();
        let state_settings = StateServiceSettings {
            full_state,
            path: dir.path().join("state").to_string_lossy().into_owned(),
            network: settings.network,
            auto_verify: false,
            max_find_result_items: 100,
            exception_policy: UnhandledExceptionPolicy::StopNode,
        };
        let config = MdbxConfig::from_storage_config(StorageConfig {
            path: dir.path().to_path_buf(),
            ..Default::default()
        })
        .with_max_map_size(128 * 1024 * 1024);
        let system = NeoSystem::new_with_state_service(
            settings,
            Some(Arc::new(MdbxStoreProvider::new(config))),
            Some(dir.path().to_string_lossy().into_owned()),
            Some(state_settings),
        )
        .unwrap();
        let server = RpcServer::new(Arc::clone(&system), Default::default());
        let store = system.store();
        let snapshot = store.try_snapshot().unwrap();
        let key = StorageKey::create(PolicyContract::ID, PolicyContract::PREFIX_STORAGE_PRICE);
        let expected = snapshot.try_get_bytes(&key.to_array()).unwrap();
        let root = read_state_root_from_snapshot(snapshot.as_ref(), 0)
            .unwrap()
            .unwrap();
        let root_hash = json!(root.root_hash.to_string());
        let params = [
            root_hash.clone(),
            json!(PolicyContract::new().hash().to_string()),
            json!(STANDARD.encode(key.suffix())),
        ];
        let snapshots = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&snapshots);
        store.on_new_snapshot(Box::new(move |_, _| {
            observed.fetch_add(1, Ordering::Relaxed);
        }));
        let handlers = RpcServerState::register_handlers();
        let call = |method, args: &[Value]| {
            let handler = RpcHandler::find(&handlers, method).unwrap();
            let result = handler.callback()(&server, args).unwrap();
            let raw = handler.raw_callback().unwrap()(&server, args).unwrap();
            assert_eq!(raw, serde_json::to_vec(&result).unwrap(), "{method}");
            result
        };
        assert_eq!(call("getstateroot", &[json!(0)])["roothash"], root_hash);
        let value = call("getstate", &params);
        assert_eq!(value, STANDARD.encode(expected));
        let proof = call("getproof", &params);
        assert_eq!(call("verifyproof", &[root_hash.clone(), proof]), value);
        assert_eq!(
            snapshots.load(Ordering::Relaxed),
            0,
            "full_state={full_state}"
        );
        let genesis = system.genesis_block();
        let mut header = Header::new();
        header.set_prev_hash(genesis.hash());
        header.set_next_consensus(*genesis.header.next_consensus());
        header.set_index(1);
        header.set_timestamp(genesis.header.timestamp() + 15_000);
        system
            .persist_block(Block::from_parts(header, Vec::new()))
            .unwrap();
        let next = store.try_snapshot().unwrap();
        let mut local = read_state_root_from_snapshot(next.as_ref(), 1)
            .unwrap()
            .unwrap();
        assert_ne!(local.root_hash, root.root_hash);
        let tip = json!(local.root_hash.to_string());
        let mut latest = params.clone();
        latest[0] = tip.clone();
        snapshots.store(0, Ordering::Relaxed);
        let served = call("getstateroot", &[json!(1)]);
        assert_eq!(served["roothash"], tip);
        assert_eq!(served["witnesses"], json!([]));
        let proof = call("getproof", &latest);
        assert_eq!(call("getstate", &latest), value);
        assert_eq!(call("verifyproof", &[tip.clone(), proof]), value);
        assert_eq!(snapshots.load(Ordering::Relaxed), 0);

        // The signed record is committed separately. A warmed local-root
        // response must expire even though the chain height did not change.
        local.witness = Some(Witness::new_with_scripts(vec![1], vec![2]));
        let mut cache = system.store_cache();
        stage_validated_state_root_record(&cache, &local).unwrap();
        cache.try_commit().unwrap();
        snapshots.store(0, Ordering::Relaxed);
        let served = call("getstateroot", &[json!(1)]);
        assert_eq!(served["roothash"], tip);
        assert_eq!(
            served["witnesses"],
            json!([{"invocation": "AQ==", "verification": "Ag=="}])
        );
        assert_eq!(snapshots.load(Ordering::Relaxed), 0);
        assert!(
            read_state_root_from_snapshot(snapshot.as_ref(), 1)
                .unwrap()
                .is_none()
        );
        assert!(
            read_state_root_from_snapshot(next.as_ref(), 1)
                .unwrap()
                .unwrap()
                .witness
                .is_none()
        );
        let historical = call("getproof", &params);
        assert_eq!(call("verifyproof", &[root_hash, historical]), value);
        assert_eq!(call("getstate", &params), value);
        drop((snapshot, next, cache));
        system.shutdown().await.unwrap();
    }
}
