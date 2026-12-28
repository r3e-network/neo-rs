//! Inspect the node's own transaction outcome without changing exchange tracking.
use super::*;
use neo_execution::native::ledger_contract::LedgerContract;
use neo_primitives::UInt256;
use neo_vm::VmState;

#[tokio::test]
async fn outcome_requires_login_and_one_well_formed_hash() {
    let system = test_system();
    let app = router(&system, None).await;
    let id = UInt256::from([2; 32]).to_string();
    let path = format!("/api/transactions/{id}");
    assert_eq!(test_req().path(&path).reply(&app).await.status(), 401);
    for invalid in ["abc", &id[..65], &format!("{id}0"), &"g".repeat(64)] {
        assert_eq!(
            read(&format!("/api/transactions/{invalid}"))
                .reply(&app)
                .await
                .status(),
            400
        );
    }
    let unknown = ok(read(&path), &app).await;
    assert_eq!(unknown["network_magic"], system.settings().network);
    assert_eq!(unknown["txid"], id);
    assert_eq!(unknown["status"], "not_found");
    assert_eq!(unknown["current_height"], 0);
    assert_eq!(unknown["tip_hash"].as_str().unwrap().len(), 66);
    assert!(unknown["vmstate"].is_null());
    assert_eq!(system.tracked_local_tx_count(), 0);
}

#[tokio::test]
async fn outcome_respects_disabled_methods_and_the_shared_read_budget() {
    let system = test_system();
    let dir = tempfile::tempdir().unwrap();
    let path = format!("/api/transactions/{}", UInt256::from([2; 32]));
    for (disabled, expected) in [(true, 403), (false, 429)] {
        let mut sources = test_sources(dir.path()).await;
        let config = crate::RpcServerConfig {
            disabled_methods: if disabled {
                vec!["Experimental_GetTransactionStatus".into()]
            } else {
                vec![]
            },
            ..Default::default()
        };
        let pool = AdminMempool::new(Arc::clone(&system), None).with_rpc_policy(&config);
        let _permits = pool.view_slots.clone().try_acquire_many_owned(2).unwrap();
        sources.actions.mempool = Some(pool);
        let app = routes(Arc::new(AdminState::new_for_testing(TEST_TOKEN, sources)));
        assert_eq!(read(&path).reply(&app).await.status(), expected);
    }
}

#[tokio::test]
async fn outcome_tracks_pending_to_confirmation_and_never_retires_local_registrations() {
    let tip = UInt256::from([7; 32]);
    for state in [VmState::HALT, VmState::FAULT, VmState::NONE] {
        // Each signed fixture expires at height 1. Observe it at genesis,
        // then query its block-1 receipt from height 2.
        let system = test_system();
        let app = router(&system, None).await;
        let key = fund(&system);
        let tx =
            build_signed_transaction(system.settings(), &key, u32::from(state.to_byte()), 1000);
        let hash = tx.hash();
        let path = format!("/api/transactions/{hash}");
        assert!(system.mempool().lock().insert_unverified(tx.clone()));
        system.track_local_transaction(hash, tx.valid_until_block());
        let pending = ok(read(&path), &app).await;
        assert_eq!(pending["status"], "mempool_unverified");
        assert_eq!(pending["tracked_for_rebroadcast"], true);
        assert!(pending.get("sender").is_none());
        let ledger = LedgerContract::new();
        let (k, v) = ledger
            .encode_transaction_entry(&tx, &hash, 1, state)
            .unwrap();
        let mut store = system.context().store_snapshot_cache();
        ledger
            .set_current_block_state(store.data_cache(), &tip, 2)
            .unwrap();
        store.add(k, v);
        store.try_commit().unwrap();
        drop(store);
        // A delayed pool cleanup must not take precedence over the ledger.
        let confirmed = ok(read(&path), &app).await;
        assert_eq!(confirmed["txid"], hash.to_string());
        assert_eq!(confirmed["tip_hash"], tip.to_string());
        assert_eq!(confirmed["status"], "confirmed");
        assert_eq!(confirmed["confirmations"], 2);
        assert_eq!(confirmed["current_height"], 2);
        assert_eq!(confirmed["blockindex"], 1);
        assert_eq!(confirmed["vmstate"], json!(state.final_name()));
        if state.is_final() {
            assert_eq!(confirmed["execution_evidence"], "ledger_only");
        }
        for hidden in ["sender", "exception", "script", "witnesses", "local_policy"] {
            assert!(confirmed.get(hidden).is_none());
        }
        for field in ["compact_history", "witnesses_may_be_incomplete"] {
            assert_eq!(confirmed.get(field), Some(&Value::Null));
        }
        // A retained body in the compact range can have reconstructed witnesses.
        // The import marker changes neither inclusion nor execution evidence.
        let mut store = system.context().store_snapshot_cache();
        ledger.stage_block_hash_index(store.data_cache(), 2, &tip);
        let history = json!({
            "version":3, "network":system.settings().network, "height":2,
            "block_hash":tip.to_string(), "state_root":UInt256::from([3;32]).to_string(),
            "ledger_from":1, "compact_through":2, "full_state":false
        });
        store.add(
            neo_system::snapshot_history::SnapshotHistory::key(),
            neo_storage::StorageItem::from_bytes(serde_json::to_vec(&history).unwrap()),
        );
        store.try_commit().unwrap();
        drop(store);
        let compact = ok(read(&path), &app).await;
        assert_eq!(compact["compact_history"], true);
        assert_eq!(compact["witnesses_may_be_incomplete"], true);
        for field in ["status", "vmstate", "execution_evidence", "confirmations"] {
            assert_eq!(compact[field], confirmed[field]);
        }
        assert!(compact.get("witnesses").is_none());
        assert!(system.is_local_transaction_tracked(&hash));
        system.shutdown().await.unwrap();
    }
}
