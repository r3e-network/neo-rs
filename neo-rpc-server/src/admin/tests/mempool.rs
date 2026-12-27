use super::sessions::{browser, sign_in};
use super::*;
use crate::admin::{AdminAction, AdminMempool, api::AdminState};
use crate::test_support::{build_signed_transaction, mint_gas, test_system};
use neo_primitives::time_provider::unix_millis;
use neo_system::{
    NeoSystem,
    mempool::{BlacklistDimension, QuarantineConfig, QuarantineMetadata},
};
use neo_wallets::KeyPair;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};

mod governance_methods;
mod outcome;
mod pending_council;
mod witness_bans;

async fn router(system: &Arc<NeoSystem>, model: Option<AdminAction>) -> Router {
    let temp = tempfile::tempdir().unwrap();
    let mut sources = test_sources(temp.path()).await;
    sources.actions.mempool = Some(AdminMempool::new(Arc::clone(system), model));
    routes(Arc::new(AdminState::new_for_testing(TEST_TOKEN, sources)))
}

fn read(path: &str) -> TestRequestBuilder {
    test_req()
        .path(path)
        .header("authorization", auth_header())
        .extension("127.0.0.1:45000".parse().unwrap())
}

fn review(hash: &str, decision: Value) -> TestRequestBuilder {
    read("/api/mempool/review")
        .method("POST")
        .json(&json!({"hash":hash,"reason":"local review","decision":decision}))
}

fn simulate(hash: &str) -> TestRequestBuilder {
    read("/api/mempool/simulate")
        .method("POST")
        .json(&json!({"hash":hash}))
}

#[tokio::test]
async fn sender_limit_tracks_live_admission_policy_and_reverts_on_clear() {
    let system = test_system();
    let app = router(&system, None).await;
    let key = fund(&system);
    let tx = |nonce| build_signed_transaction(system.settings(), &key, nonce, 0);
    let pool = system.mempool();
    assert!(pool.lock().insert_unverified(tx(1)));
    let next = tx(2);
    // The node maps a configured zero to None. A dynamic zero clamps to one.
    for (configured, dynamic, expected) in [
        (None, None, None),
        (None, Some(32), Some(32)),
        (Some(100), Some(32), Some(32)),
        (Some(20), Some(32), Some(20)),
        (Some(1), Some(32), Some(1)),
        (Some(100), Some(0), Some(1)),
        (Some(100), None, Some(100)),
        (None, None, None),
    ] {
        {
            let mut pool = pool.lock();
            pool.set_max_transactions_per_sender(configured);
            if dynamic.is_some() {
                pool.set_ai_anti_churn_policy(1000, dynamic);
            } else {
                pool.clear_ai_anti_churn_policy();
            }
            assert_eq!(pool.max_transactions_per_sender(), configured);
            assert_eq!(
                pool.prepare_preflight(&next).err(),
                (expected == Some(1)).then_some(neo_primitives::VerifyResult::PolicyFail)
            );
        }
        let page = ok(read("/api/mempool"), &app).await;
        assert_eq!(page["sender_limit"], json!(expected));
    }
    system.shutdown().await.unwrap();
}

#[tokio::test]
async fn stale_operator_requests_preserve_replaced_witnesses_and_the_active_hold() {
    let system = test_system();
    let app = router(&system, None).await;
    let key = fund(&system);
    let tx = build_signed_transaction(system.settings(), &key, 17, 1_000_000);
    let hash = tx.hash();
    let handle = system.mempool();
    assert!(handle.lock().insert_unverified(tx.clone()));
    let current = || read(&format!("/api/mempool/transaction/{hash}"));
    let first = ok(current(), &app).await;
    let mut other = tx;
    other.set_witnesses(vec![neo_protocol::payloads::witness::Witness::new()]);
    assert_eq!(other.hash(), hash);
    {
        let mut pool = handle.lock();
        assert!(pool.evict_transaction(
            &hash,
            neo_primitives::TransactionRemovalReason::NoLongerValid,
        ));
        assert!(pool.insert_unverified(other));
    }
    let replaced = ok(current(), &app).await;
    assert_ne!(first["review_revision"], replaced["review_revision"]);
    let post = |decision: Value, sample: &Value| {
        read("/api/mempool/review").method("POST").json(&json!({
            "hash":hash.to_string(), "reason":"review", "decision":decision,
            "review_revision":sample["review_revision"],
        }))
    };
    let hold = json!({"action":"hold","seconds":120});
    for action in [
        hold.clone(),
        json!({"action":"hold_until_expiry"}),
        json!({"action":"recheck"}),
    ] {
        assert_eq!(post(action, &first).reply(&app).await.status(), 409);
        let unchanged = ok(current(), &app).await;
        assert_eq!(unchanged["review_revision"], replaced["review_revision"]);
        assert_eq!(handle.lock().unverified_count(), 1);
    }
    let held = ok(post(hold, &replaced), &app).await;
    let release = json!({"action":"release","id":held["id"]});
    assert_eq!(post(release, &replaced).reply(&app).await.status(), 409);
    let active = ok(current(), &app).await;
    assert_eq!(active["hold"]["id"], held["id"]);
    assert_eq!(handle.lock().unverified_count(), 0);
    system.shutdown().await.unwrap();
}

#[tokio::test]
async fn simulation_honors_browser_consent_concurrency_and_effective_rpc_budget() {
    let system = test_system();
    let key = fund(&system);
    let tx = build_signed_transaction(system.settings(), &key, 8, 1_000_000);
    let hash = tx.hash().to_string();
    assert!(system.mempool().lock().insert_unverified(tx));
    for cap in [0, 1, 1_000_000] {
        let temp = tempfile::tempdir().unwrap();
        let mut sources = test_sources(temp.path()).await;
        let controller = AdminMempool::new(Arc::clone(&system), None).with_rpc_limit(Some(cap));
        let permit = controller
            .simulation_slot
            .clone()
            .try_acquire_owned()
            .unwrap();
        sources.actions.mempool = Some(controller);
        let app = routes(Arc::new(AdminState::new_for_testing(TEST_TOKEN, sources)));
        let (cookie, info) = sign_in(&app).await;
        let post = || {
            browser("/api/mempool/simulate", "POST")
                .header("cookie", &cookie)
                .json(&json!({"hash":hash}))
        };
        let authorized = || post().header("x-neo-csrf", info["csrf"].as_str().unwrap());
        assert_eq!(post().reply(&app).await.status(), 403);
        assert_eq!(authorized().reply(&app).await.status(), 429);
        drop(permit);
        if cap == 0 {
            assert_eq!(authorized().reply(&app).await.status(), 409);
        } else {
            let result = ok(authorized(), &app).await;
            assert_eq!(result["work_limit"], cap.to_string());
            assert_eq!(result["simulation"]["rpc_gas_capped"], cap < 1_000_000);
            assert_eq!(result["simulation"]["timed_out"], false);
            assert_eq!(
                result["simulation"]["vmstate"],
                if cap == 1 { "FAULT" } else { "HALT" }
            );
        }
    }
    assert_eq!(system.mempool().lock().unverified_count(), 1);
    system.shutdown().await.unwrap();
}

#[tokio::test]
async fn simulation_is_bound_to_a_current_local_entry_and_never_admits_it() {
    let system = test_system();
    let key = fund(&system);
    let app = router(&system, None).await;
    let pool = system.mempool();
    let base_height = system.current_block_index();
    let trial = build_signed_transaction(system.settings(), &key, 1, 1_000_000);
    let hash = trial.hash().to_string();
    assert_eq!(simulate(&hash).reply(&app).await.status(), 404);
    assert!(pool.lock().insert_unverified(trial));
    assert_eq!(
        test_req()
            .method("POST")
            .path("/api/mempool/simulate")
            .json(&json!({"hash":hash}))
            .reply(&app)
            .await
            .status(),
        401
    );
    assert_eq!(simulate("short").reply(&app).await.status(), 400);
    assert_eq!(
        read("/api/mempool/simulate")
            .method("POST")
            .json(&json!({"hash":hash,"script":"00"}))
            .reply(&app)
            .await
            .status(),
        400
    );
    for (nonce, fee, expected, capped) in [
        (1, 1_000_000, "HALT", false),
        (2, 0, "FAULT", false),
        (3, 100_000_001, "HALT", true),
    ] {
        let tx = build_signed_transaction(system.settings(), &key, nonce, fee);
        let id = tx.hash().to_string();
        if nonce != 1 {
            assert!(pool.lock().insert_unverified(tx));
        }
        let result = ok(simulate(&id), &app).await;
        assert_eq!(result["hash"], id);
        assert_eq!(result["read_only"], true);
        assert_eq!(result["height"], base_height);
        assert_eq!(result["verified"], false);
        assert_eq!(result["simulation"]["vmstate"], expected, "{result}");
        assert_eq!(result["simulation"]["rpc_gas_capped"], capped);
        assert!(result["simulation"]["gasconsumed"].is_string());
    }
    assert_eq!(pool.lock().verified_count(), 0);
    assert_eq!(pool.lock().unverified_count(), 3);
    assert_eq!(system.current_block_index(), base_height);
    let held = ok(review(&hash, json!({"action":"hold","seconds":60})), &app).await;
    assert_eq!(simulate(&hash).reply(&app).await.status(), 409);
    let detail = ok(read(&format!("/api/mempool/transaction/{hash}")), &app).await;
    assert_eq!(detail["hold"]["id"], held["id"]);
    assert_eq!(detail["hold"]["hits"], 0);
    system.shutdown().await.unwrap();
}

async fn ok(req: TestRequestBuilder, app: &Router) -> Value {
    let reply = req.reply(app).await;
    assert_eq!(
        reply.status(),
        200,
        "{}",
        String::from_utf8_lossy(reply.body())
    );
    serde_json::from_slice(reply.body()).unwrap()
}

fn fund(system: &Arc<NeoSystem>) -> KeyPair {
    let key = KeyPair::from_private_key(&[0x44; 32]).unwrap();
    let mut store = system.context().store_snapshot_cache();
    mint_gas(
        &mut store,
        system.settings(),
        key.get_script_hash(),
        50_0000_0000_i64.into(),
    );
    store.commit();
    key
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_releases_only_the_reviewed_lease_and_uses_ordinary_admission() {
    let system = test_system();
    let key = fund(&system);
    let app = router(&system, None).await;
    let tx = build_signed_transaction(system.settings(), &key, 1, 0);
    let hash = tx.hash().to_string();
    let pool = system.mempool();
    assert!(pool.lock().insert_unverified(tx.clone()));
    assert_eq!(
        test_req().path("/api/mempool").reply(&app).await.status(),
        401
    );
    let page = ok(read("/api/mempool?status=unverified&limit=1"), &app).await;
    assert_eq!(page["items"][0]["hash"], hash);
    assert_eq!(page["items"][0]["network_fee"], "100000000");
    assert_eq!(page["counts"]["total"], 1);
    assert_eq!(page["witness_timeouts_total"], 0);
    // The inspector can stay open while a filter or a page hides its row.
    // Its revision follows this entry, regardless of pagination.
    let watch = || {
        read(&format!(
            "/api/mempool?status=verified&offset=2&watch={hash}"
        ))
    };
    let initial = ok(watch(), &app).await;
    assert_eq!(initial["items"], json!([]));
    assert_eq!(initial["filtered"], 0);
    assert!(initial["watched_revision"].is_string());
    assert_eq!(
        initial["watched_revision"],
        ok(read(&format!("/api/mempool/transaction/{hash}")), &app).await["review_revision"]
    );
    assert_eq!(
        read("/api/mempool?watch=incomplete")
            .reply(&app)
            .await
            .status(),
        400
    );
    let missing = ok(
        read(&format!("/api/mempool?watch={}", "0".repeat(64))),
        &app,
    )
    .await;
    assert_eq!(missing["watched_revision"], Value::Null);
    assert_eq!(
        read("/api/mempool?limit=101").reply(&app).await.status(),
        400
    );
    assert_eq!(read("/api/mempool?limit=0").reply(&app).await.status(), 400);
    assert_eq!(
        ok(read("/api/mempool?offset=1"), &app).await["items"],
        json!([])
    );
    let hold = |seconds: u32| review(&hash, json!({"action":"hold","seconds":seconds}));
    assert_eq!(hold(4).reply(&app).await.status(), 400);
    assert_eq!(hold(901).reply(&app).await.status(), 400);
    assert!(pool.lock().contains_key(&tx.hash()));
    let check = ok(review(&hash, json!({"action":"recheck"})), &app).await;
    assert_eq!(check["outcome"], "admitted", "{check}");
    let admitted = ok(watch(), &app).await;
    assert_ne!(initial["watched_revision"], admitted["watched_revision"]);
    let viewed_hold = |revision: &Value| {
        read("/api/mempool/review").method("POST").json(&json!({
            "hash":hash, "reason":"review",
            "review_revision":revision, "decision":{"action":"hold","seconds":900}
        }))
    };
    assert_eq!(
        viewed_hold(&initial["watched_revision"])
            .reply(&app)
            .await
            .status(),
        409
    );
    let viewed_trial = |revision: &Value| {
        read("/api/mempool/simulate")
            .method("POST")
            .json(&json!({"hash":hash, "review_revision":revision}))
    };
    assert_eq!(
        viewed_trial(&initial["watched_revision"])
            .reply(&app)
            .await
            .status(),
        409
    );
    assert_eq!(
        viewed_trial(&admitted["watched_revision"])
            .reply(&app)
            .await
            .status(),
        200
    );
    assert_eq!(
        review(&hash, json!({"action":"recheck"}))
            .reply(&app)
            .await
            .status(),
        409
    );
    assert_eq!(pool.lock().verified_count(), 1);
    let held = ok(viewed_hold(&admitted["watched_revision"]), &app).await;
    assert_eq!(held["outcome"], "held");
    assert_eq!(pool.lock().count(), 0);
    let detail = ok(read(&format!("/api/mempool/transaction/{hash}")), &app).await;
    assert_eq!(detail["status"], "held");
    assert_eq!(
        detail["review_revision"],
        ok(watch(), &app).await["watched_revision"]
    );
    assert_ne!(detail["review_revision"], admitted["watched_revision"]);
    assert_eq!(detail["hold"]["reason"], "review");
    let receipt_path = format!("/api/transactions/{hash}");
    let local = ok(read(&receipt_path), &app).await;
    assert_eq!(local["status"], "held");
    assert!(!local.to_string().contains("review"));
    assert!(
        system
            .tx_firewall()
            .check_transaction(&tx, unix_millis())
            .is_some()
    );
    let release = |id: &Value| review(&hash, json!({"action":"release","id":id}));
    assert_eq!(release(&json!("99999")).reply(&app).await.status(), 409);
    let passed = ok(release(&held["id"]), &app).await;
    assert_eq!(passed["outcome"], "admitted", "{passed}");
    assert_eq!(
        ok(read(&receipt_path), &app).await["status"],
        "mempool_verified"
    );
    assert_eq!(pool.lock().verified_count(), 1);
    assert_eq!(release(&held["id"]).reply(&app).await.status(), 409);
    for invalid in [
        json!({"action":"hold_until_expiry","seconds":30}),
        json!({"action":"hold_until_expiry","expires_at_block":u32::MAX}),
    ] {
        assert_eq!(review(&hash, invalid).reply(&app).await.status(), 400);
        assert_eq!(pool.lock().verified_count(), 1);
    }
    let by_height = ok(review(&hash, json!({"action":"hold_until_expiry"})), &app).await;
    assert_eq!(by_height["expires_at_block"], tx.valid_until_block());
    assert!(by_height["expires_at_ms"].is_null());
    let rows = ok(read("/api/mempool?status=held"), &app).await;
    assert_eq!(rows["items"][0]["expires_at_block"], tx.valid_until_block());
    assert!(rows["items"][0]["expires_at_ms"].is_null());
    let detail = ok(read(&format!("/api/mempool/transaction/{hash}")), &app).await;
    assert_eq!(detail["hold"]["expires_at_block"], tx.valid_until_block());
    assert!(detail["hold"]["expires_at_ms"].is_null());
    assert_eq!(release(&held["id"]).reply(&app).await.status(), 409);
    assert_eq!(
        ok(release(&by_height["id"]), &app).await["outcome"],
        "admitted"
    );
    let again = ok(hold(5), &app).await;
    assert_eq!(release(&held["id"]).reply(&app).await.status(), 409);
    let dim = BlacklistDimension::TxHash(tx.hash());
    system
        .tx_firewall()
        .blacklist(dim, 5000, "other policy", "automatic", false, unix_millis());
    let blocked = ok(release(&again["id"]), &app).await;
    assert_eq!(blocked["outcome"], "not_admitted");
    assert_eq!(blocked["admission"], "PolicyFail");
    assert!(system.tx_firewall().unblacklist(&dim));
    assert_eq!(pool.lock().count(), 0);
    assert!(!system.is_recently_rejected(&tx.hash()));
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reading_an_expired_quarantine_leaves_cleanup_to_the_pool() {
    let system = test_system();
    let key = fund(&system);
    let app = router(&system, None).await;
    let pool = system.mempool();
    // The impact budget permits holding one of two verified transactions.
    let mut hashes = Vec::new();
    for nonce in [41, 42] {
        let tx = build_signed_transaction(system.settings(), &key, nonce, 0);
        let hash = tx.hash();
        assert!(pool.lock().insert_unverified(tx));
        let result = ok(review(&hash.to_string(), json!({"action":"recheck"})), &app).await;
        assert_eq!(result["outcome"], "admitted");
        hashes.push(hash);
    }
    let hash = hashes[0];
    let start = 1_000;
    {
        let mut locked = pool.lock();
        locked
            .configure_quarantine(
                QuarantineConfig {
                    automatic_enabled: true,
                    ..Default::default()
                },
                start,
            )
            .unwrap();
        locked
            .quarantine_transaction(
                QuarantineMetadata {
                    transaction_hash: hash,
                    context: "review".into(),
                    rule_version: "test".into(),
                    episode: 0,
                    cumulative_active_ms: 0,
                    created_at_unix_ms: start,
                    expires_at_unix_ms: start + 5_000,
                    evidence_refs: vec!["test".into()],
                },
                start,
            )
            .unwrap();
    }
    let detail = ok(read(&format!("/api/mempool/transaction/{hash}")), &app).await;
    assert!(detail["quarantine"].is_null());
    // At the original observation time a read can still see the record.
    // Cleanup and the expiry review belong to the maintenance path.
    {
        let mut locked = pool.lock();
        assert_eq!(locked.live_quarantines(start).len(), 1);
        assert!(locked.take_quarantine_expiry_reviews(start, 1).is_empty());
        assert_eq!(
            locked
                .take_quarantine_expiry_reviews(start + 5_000, 1)
                .len(),
            1
        );
        assert_eq!(locked.verified_count(), 2);
    }
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn release_cannot_promote_an_invalid_witness_or_clear_an_unseen_quarantine() {
    let system = test_system();
    let key = fund(&system);
    let app = router(&system, None).await;
    let pool = system.mempool();
    let mut tx = build_signed_transaction(system.settings(), &key, 17, 0);
    tx.set_nonce(18);
    let hash = tx.hash().to_string();
    assert!(pool.lock().insert_unverified(tx));
    let held = ok(review(&hash, json!({"action":"hold","seconds":60})), &app).await;
    let result = ok(
        review(&hash, json!({"action":"release","id":held["id"]})),
        &app,
    )
    .await;
    assert_eq!(result["outcome"], "not_admitted", "{result}");
    assert_eq!(pool.lock().count(), 0);
    let mut target = None;
    for nonce in 1..=2 {
        let tx = build_signed_transaction(system.settings(), &key, nonce, 0);
        let hash = tx.hash();
        assert!(pool.lock().insert_unverified(tx));
        let result = ok(review(&hash.to_string(), json!({"action":"recheck"})), &app).await;
        assert_eq!(result["outcome"], "admitted");
        target = Some(hash);
    }
    let hash = target.unwrap();
    let now = quarantine(&system, hash);
    let list = ok(read("/api/mempool?status=quarantined"), &app).await;
    assert_eq!(list["filtered"], 1);
    assert_eq!(simulate(&hash.to_string()).reply(&app).await.status(), 409);
    let clear = |episode| {
        review(
            &hash.to_string(),
            json!({"action":"clear_quarantine","created_at_ms":now,"episode":episode}),
        )
    };
    for decision in [
        json!({"action":"hold_until_expiry"}),
        json!({"action":"hold","seconds":60}),
    ] {
        let held = ok(review(&hash.to_string(), decision), &app).await;
        let detail = ok(read(&format!("/api/mempool/transaction/{hash}")), &app).await;
        assert_eq!(detail["hold"]["id"], held["id"]);
        assert_eq!(detail["quarantine"]["episode"], 1);
        assert_eq!(detail["quarantine"]["created_at_ms"], now);
        let listing = ok(read("/api/mempool?status=quarantined"), &app).await;
        assert_eq!(listing["filtered"], 1);
        assert_eq!(listing["counts"]["quarantined"], 1);
        assert_eq!(listing["items"][0]["status"], "held");
        assert_eq!(clear(1).reply(&app).await.status(), 409);
        let result = ok(
            review(
                &hash.to_string(),
                json!({"action":"release","id":held["id"]}),
            ),
            &app,
        )
        .await;
        assert_eq!(result["outcome"], "admitted", "{result}");
        assert!(pool.lock().is_quarantined(&hash, unix_millis()));
        assert_eq!(pool.lock().verified_count(), 2);
    }
    assert_eq!(clear(2).reply(&app).await.status(), 409);
    assert!(pool.lock().is_quarantined(&hash, unix_millis()));
    assert_eq!(ok(clear(1), &app).await["outcome"], "quarantine_cleared");
    assert_eq!(pool.lock().verified_count(), 2);
    system.shutdown().await.unwrap();
}

#[tokio::test]
async fn advice_uses_exact_local_screening_before_rounding_script_size() {
    let system = test_system();
    let key = fund(&system);
    let pool = AdminMempool::new(Arc::clone(&system), None);
    for (nonce, bytes, vub) in [
        (1, 32 * 1024 - 1, 3),
        (2, 32 * 1024, 2),
        (3, 32 * 1024, 1),
        (4, 32 * 1024, 0),
    ] {
        let mut tx = build_signed_transaction(system.settings(), &key, nonce, 0);
        tx.set_script(vec![0x21; bytes]);
        tx.set_valid_until_block(vub);
        let hash = tx.hash();
        assert!(system.mempool().lock().insert_unverified(tx));
        let input = pool.review_sample(&hash).unwrap().features;
        assert_eq!(input["script_kib"], 32);
        assert_eq!(input["remaining_blocks"], vub);
        assert_eq!(input["near_expiry"], matches!(vub, 1 | 2), "vub={vub}");
        assert_eq!(input["large_script"], bytes >= 32 * 1024);
        assert_eq!(input["sender_cluster"], false);
    }
    system.shutdown().await.unwrap();
}

fn quarantine(system: &NeoSystem, hash: neo_primitives::UInt256) -> u64 {
    let pool = system.mempool();
    let now = unix_millis();
    pool.lock()
        .configure_quarantine(
            QuarantineConfig {
                automatic_enabled: true,
                ..Default::default()
            },
            now,
        )
        .unwrap();
    pool.lock()
        .quarantine_transaction(
            QuarantineMetadata {
                transaction_hash: hash,
                context: "review".into(),
                rule_version: "test".into(),
                episode: 0,
                cumulative_active_ms: 0,
                created_at_unix_ms: now,
                expires_at_unix_ms: now + 60_000,
                evidence_refs: vec!["test".into()],
            },
            now,
        )
        .unwrap();
    now
}

fn council_transaction(
    committee: neo_primitives::UInt160,
) -> neo_protocol::payloads::transaction::Transaction {
    use neo_primitives::WitnessScope;
    use neo_protocol::payloads::{Signer, transaction::Transaction};

    let mut tx = Transaction::new();
    tx.set_valid_until_block(200);
    tx.set_system_fee(2_000_000);
    tx.set_network_fee(10_000_000);
    tx.set_signers(vec![Signer::new(committee, WitnessScope::CALLED_BY_ENTRY)]);
    // A canonical setGasPerBlock(1 GAS) call with the committee as payer.
    tx.set_script(
        hex::decode(concat!(
            "0200e1f50511c01f0c0e736574476173506572426c6f636b",
            "0c14f563ea40bc283d4d0e05c48ea305b3f2a07340ef41627d5b52"
        ))
        .unwrap(),
    );
    tx
}

fn council_draft() -> (Arc<NeoSystem>, Value) {
    use neo_execution::Contract;
    use neo_protocol::ProtocolSettings;

    let settings = ProtocolSettings {
        network: 99102612,
        validators_count: 4,
        standby_committee: ProtocolSettings::mainnet().standby_committee[..4].to_vec(),
        ..ProtocolSettings::default_settings()
    };
    let committee = Contract::try_create_multi_sig_contract(3, &settings.standby_committee)
        .unwrap()
        .script_hash();
    let tx = council_transaction(committee);
    let request =
        json!({"kind":"council", "source":"manual", "payload":tx.to_json(&settings).to_string()});
    (crate::test_support::test_system_with(settings), request)
}

#[cfg(feature = "mcp")]
#[tokio::test]
async fn council_agent_review_is_manual_read_only_and_shares_the_simulation_slot() {
    use crate::admin::api::{AgentAccess, AgentPool, AgentScope};
    const TOOL: &str = "neo_review_council_transaction";
    let (system, draft) = council_draft();
    let access = AgentAccess::new(
        Default::default(),
        &"r".repeat(32),
        Some(&"c".repeat(32)),
        None,
    )
    .unwrap();
    let advisor: AdminAction = Arc::new(|_| panic!("Agent review must never call the model"));
    let pool = AdminMempool::new(Arc::clone(&system), Some(advisor));
    let args = json!({"payload": draft["payload"]});
    let read = AgentScope::Read;
    for hidden in [
        AgentPool::new(pool.clone()),
        AgentPool::new(pool.clone().with_rpc_limit(Some(0))).with_council_review(true),
    ] {
        assert!(hidden.resolve_enabled(read, TOOL).is_none());
        assert!(hidden.enabled_tools(read).iter().all(|t| t["name"] != TOOL));
        assert!(
            hidden
                .call(&access, read, TOOL, args.clone())
                .await
                .is_err()
        );
    }
    let agent = AgentPool::new(pool.clone()).with_council_review(true);
    for scope in [read, AgentScope::Control] {
        assert_eq!(agent.resolve_enabled(scope, TOOL), Some(TOOL));
        let list = agent.enabled_tools(scope);
        let tool = list.iter().find(|t| t["name"] == TOOL).unwrap();
        assert_eq!(tool["annotations"]["readOnlyHint"], true);
        assert_eq!(tool["inputSchema"]["required"], json!(["payload"]));
        assert_eq!(tool["inputSchema"]["additionalProperties"], false);
    }
    let busy = pool.simulation_slot.try_acquire().unwrap();
    assert!(
        agent
            .call(&access, read, TOOL, args.clone())
            .await
            .unwrap_err()
            .contains("in progress")
    );
    drop(busy);
    let capped = AgentPool::new(pool.clone().with_rpc_limit(Some(1))).with_council_review(true);
    assert!(
        capped
            .call(&access, read, TOOL, args.clone())
            .await
            .is_err()
    );
    let report = agent.call(&access, read, TOOL, args).await.unwrap();
    assert_eq!(report["read_only"], true);
    assert_eq!(report["network_magic"], 99102612);
    assert_eq!(report["block_height"], 0);
    assert_eq!(report["member_count"], 4);
    assert_eq!(report["threshold"], 3);
    assert_eq!(report["signature_count"], 0);
    assert_eq!(report["total_fees"], "12000000");
    assert_eq!(report["work_limit"], "100000000");
    assert_eq!(report["simulation"]["vmstate"], "HALT");
    assert_eq!(report["calls"][0]["method"], "setGasPerBlock");
    assert_eq!(report["calls"][0]["current"], "500000000");
    assert_eq!(report["calls"][0]["arguments"], json!(["100000000"]));
    assert_eq!(report["issuance"]["direction"], "decrease");
    assert_eq!(report["issuance"]["daily_datoshi"], "2880000000000");
    assert_eq!(report["issuance"]["proposed_daily_datoshi"], "576000000000");
    let preview = crate::RpcServerWallet::inspect_council(&system, &draft, 100_000_000).unwrap();
    assert_eq!(report["hash"], preview["hash"]);
    assert_eq!(report["block_hash"], preview["block_hash"]);
    assert_eq!(report["calls"], preview["calls"]);
    let manual = json!({"payload":preview["unsigned_tx"]});
    assert_eq!(
        agent.call(&access, read, TOOL, manual).await.unwrap(),
        report
    );
    let context = json!({
        "type":"Neo.Network.P2P.Payloads.Transaction","network":99102612,
        "data":neo_cryptography::Base64::encode(hex::decode(preview["unsigned_tx"].as_str().unwrap()).unwrap()),
        "items":{}
    });
    let handoff = json!({"payload":context.to_string()});
    assert_eq!(
        agent.call(&access, read, TOOL, handoff).await.unwrap(),
        report
    );
    assert!(agent.call(&access, read, TOOL, draft).await.is_err());
    assert!(pool.simulation_slot.try_acquire().is_ok());
    system.shutdown().await.unwrap();
}

#[tokio::test]
async fn council_observer_requires_an_interactive_session_role_and_vm_budget() {
    let (system, draft) = council_draft();
    let tmp = tempfile::tempdir().unwrap();
    for (role, status) in [("full", 404), ("council", 400)] {
        let mut sources = test_sources(tmp.path()).await;
        sources.snapshot = sources.snapshot.with_role(Some(role.into()));
        sources.actions.mempool =
            Some(AdminMempool::new(Arc::clone(&system), None).with_rpc_limit(Some(0)));
        let app = routes(Arc::new(AdminState::new_for_testing(TEST_TOKEN, sources)));
        let (cookie, info) = sign_in(&app).await;
        let inspect = || browser("/api/council/inspect", "POST").json(&draft);
        if role == "council" {
            assert_eq!(
                inspect()
                    .header("authorization", auth_header())
                    .reply(&app)
                    .await
                    .status(),
                401
            );
            assert_eq!(
                inspect()
                    .header("cookie", &cookie)
                    .reply(&app)
                    .await
                    .status(),
                403
            );
        }
        let response = inspect()
            .header("cookie", &cookie)
            .header("x-neo-csrf", info["csrf"].as_str().unwrap())
            .reply(&app)
            .await;
        assert_eq!(
            response.status(),
            status,
            "{}",
            String::from_utf8_lossy(response.body())
        );
        if role == "council" {
            assert!(String::from_utf8_lossy(response.body()).contains("VM simulation is disabled"));
        }
    }
    system.shutdown().await.unwrap();
}

async fn allow_model(app: &Router, cookie: &str, info: &Value) {
    let access = ok(
        browser("/api/security/access", "GET").header("cookie", cookie),
        app,
    )
    .await;
    let mut policy = access["policy"].clone();
    policy["allow_model_analysis"] = json!(true);
    ok(
        browser("/api/security/access", "PUT")
            .header("cookie", cookie)
            .header("x-neo-csrf", info["csrf"].as_str().unwrap())
            .header("x-neo-confirm", TEST_TOKEN)
            .json(&json!({"action":"set","policy":policy})),
        app,
    )
    .await;
}

#[tokio::test]
async fn council_observer_uses_one_shared_model_lane_and_discards_replaced_reviews() {
    let (system, draft) = council_draft();
    let tmp = tempfile::tempdir().unwrap();
    let mut sources = test_sources(tmp.path()).await;
    sources.snapshot = sources.snapshot.with_role(Some("council".into()));
    let calls = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&calls);
    let (started, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let (complete, replies) = std::sync::mpsc::channel();
    let replies = std::sync::Mutex::new(replies);
    sources.actions.mempool = Some(AdminMempool::new(
        Arc::clone(&system),
        Some(Arc::new(move |input| {
            assert_eq!(input.as_object().unwrap().len(), 1);
            let features = &input["council"];
            assert_eq!(
                features["changes"],
                json!([{"topic":"issuance","delta_band":-2,"targets":0}])
            );
            assert_eq!(features["near_fee_limit"], Value::Null);
            assert_eq!(features["members"], 4);
            assert_eq!(features["verified"], 0);
            if count.fetch_add(1, Ordering::SeqCst) > 0 {
                started.send(()).unwrap();
                replies
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap();
            }
            Ok(json!({"checks":["expiry"]}))
        })),
    ));
    let app = routes(Arc::new(AdminState::new_for_testing(TEST_TOKEN, sources)));
    let (cookie, info) = sign_in(&app).await;
    let post = |path, body: &Value| {
        browser(path, "POST")
            .header("cookie", &cookie)
            .header("x-neo-csrf", info["csrf"].as_str().unwrap())
            .json(body)
    };
    let inspect = || post("/api/council/inspect", &draft);
    let disabled = ok(inspect(), &app).await;
    assert!(disabled.get("challenge").is_none());
    assert!(disabled.get("ticket").is_none());
    assert_eq!(disabled["transaction"]["simulation"]["vmstate"], "HALT");
    assert_eq!(disabled["transaction"]["calls"][0]["current"], "500000000");
    assert_eq!(
        disabled["transaction"]["issuance"]["daily_datoshi"],
        "2880000000000"
    );
    let advise = |review: &Value| {
        post(
            "/api/council/advise",
            &json!({"review_id":review["review_id"]}),
        )
    };
    assert_eq!(advise(&disabled).reply(&app).await.status(), 403);
    allow_model(&app, &cookie, &info).await;
    let review = ok(inspect(), &app).await;
    let id = &review["review_id"];
    assert!(id.is_string());
    let forged = post("/api/council/advise", &json!({"review_id":id,"changes":[]}));
    assert_eq!(forged.reply(&app).await.status(), 400);
    assert_eq!(
        post(
            "/api/signing/approve",
            &json!({"challenge":id,"wallet_password":"not-used"})
        )
        .reply(&app)
        .await
        .status(),
        403
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let advice = ok(advise(&review), &app).await;
    assert_eq!(advice["hash"], review["transaction"]["hash"]);
    assert_eq!(advice["block_hash"], review["transaction"]["block_hash"]);
    assert_eq!(advice["advisory_only"], true);
    assert_eq!(advice["observations_changed"], false);
    let (invalidated, _) = tokio::join!(advise(&review).reply(&app), async {
        tokio::time::timeout(std::time::Duration::from_secs(10), requests.recv())
            .await
            .unwrap()
            .unwrap();
        let concurrent = post("/api/mempool/advise", &json!({"hash":advice["hash"]}));
        assert_eq!(concurrent.reply(&app).await.status(), 429);
        let replacement = ok(inspect(), &app).await;
        assert_ne!(replacement["review_id"], *id);
        complete.send(()).unwrap();
    });
    assert_eq!(invalidated.status(), 400);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(system.mempool().lock().unverified_count(), 0);
    system.shutdown().await.unwrap();
}

#[tokio::test]
async fn advisory_is_explicit_redacted_and_has_no_action_authority() {
    let system = test_system();
    let key = fund(&system);
    let tx = build_signed_transaction(system.settings(), &key, 7, 0);
    let hash = tx.hash().to_string();
    let calls = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&calls);
    let (started, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let (complete, replies) = std::sync::mpsc::channel();
    let replies = std::sync::Mutex::new(replies);
    let app = router(
        &system,
        Some(Arc::new(move |features| {
            if count.fetch_add(1, Ordering::SeqCst) > 0 {
                started.send(()).unwrap();
                replies
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
            }
            assert!(
                features
                    .as_object()
                    .unwrap()
                    .values()
                    .all(|v| v.is_number() || v.is_boolean())
            );
            Ok(json!({"checks":["fees"]}))
        })),
    )
    .await;
    assert!(system.mempool().lock().insert_unverified(tx.clone()));
    let (cookie, info) = sign_in(&app).await;
    let post = || {
        browser("/api/mempool/advise", "POST")
            .header("cookie", &cookie)
            .header("x-neo-csrf", info["csrf"].as_str().unwrap())
            .json(&json!({"hash":hash}))
    };
    assert_eq!(post().reply(&app).await.status(), 403);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    allow_model(&app, &cookie, &info).await;
    let response = ok(post(), &app).await;
    assert_eq!(response["advisory_only"], true);
    assert_eq!(response["observations_changed"], false);
    assert_eq!(response["advice"], json!({"checks":["fees"]}));
    let stale = browser("/api/mempool/advise", "POST")
        .header("cookie", &cookie)
        .header("x-neo-csrf", info["csrf"].as_str().unwrap())
        .json(&json!({"hash":hash,"review_revision":"earlier"}));
    assert_eq!(stale.reply(&app).await.status(), 409);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(system.mempool().lock().unverified_count(), 1);
    // A transaction ID does not identify its witnesses. The signed payload
    // can be replaced with a different witness while the advice is pending.
    let (advice, _) = tokio::join!(post().reply(&app), async {
        tokio::time::timeout(std::time::Duration::from_secs(5), requests.recv())
            .await
            .unwrap()
            .unwrap();
        let mut other = tx.clone();
        other.set_witnesses(vec![neo_protocol::payloads::witness::Witness::new()]);
        assert_eq!(other.hash(), tx.hash());
        assert_eq!(other.witnesses().len(), tx.witnesses().len());
        let pool = system.mempool();
        let mut pool = pool.lock();
        assert!(pool.evict_transaction(
            &tx.hash(),
            neo_primitives::TransactionRemovalReason::NoLongerValid,
        ));
        assert!(pool.insert_unverified(other));
        complete.send(()).unwrap();
    });
    assert_eq!(advice.status(), 409);
    // A second operator can change the disposition while a review is running.
    // The request must not hold a pool lock or display recommendations for
    // the previous state.
    let (advice, _) = tokio::join!(post().reply(&app), async {
        tokio::time::timeout(std::time::Duration::from_secs(5), requests.recv())
            .await
            .unwrap()
            .unwrap();
        let result = ok(review(&hash, json!({"action":"hold","seconds":60})), &app).await;
        assert_eq!(result["outcome"], "held");
        complete.send(()).unwrap();
    });
    assert_eq!(advice.status(), 409);
    assert_eq!(system.mempool().lock().unverified_count(), 0);
    system.shutdown().await.unwrap();
}
