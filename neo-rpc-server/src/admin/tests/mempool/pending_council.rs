//! Pending Council reviews must refer to one verified, eligible local witness set.
use super::*;
use neo_execution::Contract;
use neo_primitives::{TransactionRemovalReason, UInt256, VerifyResult};
use neo_protocol::{
    ProtocolSettings, get_sign_data_vec, payloads::transaction::Transaction, witness::Witness,
};

const INSPECT: &str = "/api/council/inspect-pending";

// Two valid 3-of-4 witness sets for the same unsigned transaction.
fn variants() -> (Arc<NeoSystem>, Transaction, Transaction) {
    let mut keys: Vec<_> = (0..4).map(|_| KeyPair::generate().unwrap()).collect();
    keys.sort_by_key(|key| key.get_public_key_point().unwrap());
    let settings = ProtocolSettings {
        validators_count: 4,
        standby_committee: keys
            .iter()
            .map(|k| k.get_public_key_point().unwrap())
            .collect(),
        network: 99102612,
        seed_list: Vec::new(),
        ..ProtocolSettings::default_settings()
    };
    let contract = Contract::try_create_multi_sig_contract(3, &settings.standby_committee).unwrap();
    let tx = council_transaction(contract.script_hash());
    let data = get_sign_data_vec(&tx, settings.network).unwrap();
    let signed = |last: usize| {
        let mut invocation = Vec::new();
        for index in [0, 1, last] {
            invocation.extend_from_slice(&[0x0c, 0x40]);
            invocation.extend_from_slice(&keys[index].sign(&data).unwrap());
        }
        let mut tx = tx.clone();
        tx.set_witnesses(vec![Witness::new_with_scripts(
            invocation,
            contract.script.clone(),
        )]);
        tx
    };
    (
        crate::test_support::test_system_with(settings),
        signed(2),
        signed(3),
    )
}

fn admit(system: &NeoSystem, tx: Transaction) -> UInt256 {
    let hash = tx.hash();
    let snapshot = system.try_read_snapshot().unwrap();
    assert_eq!(
        system
            .mempool()
            .lock()
            .try_add(tx, snapshot.data_cache(), system.settings()),
        VerifyResult::Succeed
    );
    hash
}

async fn detail(app: &Router, hash: UInt256) -> Value {
    ok(read(&format!("/api/mempool/transaction/{hash}")), app).await
}

fn request(item: &Value) -> Value {
    json!({"hash":item["hash"], "review_revision":item["review_revision"]})
}

fn post(path: &str, cookie: &str, info: &Value, body: &Value) -> TestRequestBuilder {
    browser(path, "POST")
        .header("cookie", cookie)
        .header("x-neo-csrf", info["csrf"].as_str().unwrap())
        .json(body)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_review_checks_verification_quarantine_and_expiry_with_fresh_revisions() {
    let (system, tx, _) = variants();
    let app = router(&system, None).await;
    let (cookie, info) = sign_in(&app).await;
    let inspect = |item: &Value| post(INSPECT, &cookie, &info, &request(item));
    let pool = system.mempool();
    let hash = tx.hash();
    let expiry = tx.valid_until_block();
    assert!(pool.lock().insert_unverified(tx));
    let before = detail(&app, hash).await;
    assert_eq!(before["status"], "unverified");
    assert_eq!(inspect(&before).reply(&app).await.status(), 409);
    assert_eq!(pool.lock().unverified_count(), 1);

    let result = ok(review(&hash.to_string(), json!({"action":"recheck"})), &app).await;
    assert_eq!(result["outcome"], "admitted", "{result}");
    let verified = detail(&app, hash).await;
    assert_ne!(before["review_revision"], verified["review_revision"]);
    assert_eq!(verified["status"], "verified");
    assert_eq!(verified["council_candidate"], true);
    system.context().enable_fast_sync_mode();
    assert_eq!(inspect(&verified).reply(&app).await.status(), 503);
    system.context().disable_fast_sync_mode();

    // A second verified transaction makes one quarantine fit the impact budget.
    let key = fund(&system);
    let ordinary = build_signed_transaction(system.settings(), &key, 91, 1_000_000);
    let other = detail(&app, admit(&system, ordinary)).await;
    assert_eq!(other["status"], "verified");
    assert_eq!(other["council_candidate"], false);
    assert_eq!(inspect(&other).reply(&app).await.status(), 400);

    quarantine(&system, hash);
    let isolated = detail(&app, hash).await;
    assert_eq!(isolated["status"], "quarantined");
    assert_eq!(inspect(&isolated).reply(&app).await.status(), 409);
    assert!(pool.lock().release_quarantine(&hash));

    // Simulate the instant when the ledger tip advances before pool cleanup.
    system.ledger_context().record_tip(expiry);
    let expired = detail(&app, hash).await;
    assert_eq!(expired["height"], expiry);
    assert_eq!(inspect(&expired).reply(&app).await.status(), 409);
    assert_eq!(pool.lock().verified_count(), 2);
    system.shutdown().await.unwrap();
}

#[tokio::test]
async fn pending_review_requires_a_browser_session_and_enabled_simulation() {
    let (system, tx, _) = variants();
    let hash = admit(&system, tx);
    let tmp = tempfile::tempdir().unwrap();
    let mut sources = test_sources(tmp.path()).await;
    let pool = AdminMempool::new(Arc::clone(&system), None).with_rpc_limit(Some(0));
    let permit = pool.simulation_slot.clone().try_acquire_owned().unwrap();
    sources.actions.mempool = Some(pool);
    let app = routes(Arc::new(AdminState::new_for_testing(TEST_TOKEN, sources)));
    let (cookie, info) = sign_in(&app).await;
    let body = request(&detail(&app, hash).await);
    let bare = || browser(INSPECT, "POST").json(&body);
    let authorized = || post(INSPECT, &cookie, &info, &body);
    assert_eq!(
        bare()
            .header("authorization", auth_header())
            .reply(&app)
            .await
            .status(),
        401
    );
    assert_eq!(
        bare().header("cookie", &cookie).reply(&app).await.status(),
        403
    );
    let mut mixed = body.clone();
    mixed["payload"] = json!("manual");
    assert_eq!(
        post(INSPECT, &cookie, &info, &mixed)
            .reply(&app)
            .await
            .status(),
        400
    );
    assert_eq!(authorized().reply(&app).await.status(), 429);
    drop(permit);
    let disabled = authorized().reply(&app).await;
    assert_eq!(disabled.status(), 409);
    assert!(
        std::str::from_utf8(disabled.body())
            .unwrap()
            .contains("local VM simulation is disabled")
    );
    assert_eq!(system.mempool().lock().verified_count(), 1);
    system.shutdown().await.unwrap();
}

#[tokio::test]
async fn pending_advice_discards_replaced_witnesses_and_removed_entries() {
    let (system, first, replacement) = variants();
    let hash = admit(&system, first);
    let calls = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&calls);
    let live = Arc::clone(&system);
    let advisor: AdminAction = Arc::new(move |input| {
        assert_eq!(input["council"]["verified"], 3);
        assert_eq!(input["council"]["threshold"], 3);
        // Change the real pool between the two freshness checks, without sleeps.
        assert!(
            live.mempool()
                .lock()
                .evict_transaction(&hash, TransactionRemovalReason::NoLongerValid)
        );
        if count.fetch_add(1, Ordering::SeqCst) == 0 {
            assert_eq!(admit(&live, replacement.clone()), hash);
        }
        Ok(json!({"checks":["fees"]}))
    });
    let app = router(&system, Some(advisor)).await;
    let (cookie, info) = sign_in(&app).await;
    let inspect = |item: &Value| post(INSPECT, &cookie, &info, &request(item));
    let advise = |review: &Value| {
        post(
            "/api/council/advise",
            &cookie,
            &info,
            &json!({"review_id":review["review_id"]}),
        )
    };
    let original = detail(&app, hash).await;
    let disabled = ok(inspect(&original), &app).await;
    assert_eq!(advise(&disabled).reply(&app).await.status(), 403);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    allow_model(&app, &cookie, &info).await;
    for expected in 1..=2 {
        let current = detail(&app, hash).await;
        assert_eq!(current["status"], "verified");
        if expected == 2 {
            assert_ne!(original["review_revision"], current["review_revision"]);
        }
        let report = ok(inspect(&current), &app).await;
        let stale = advise(&report).reply(&app).await;
        assert_eq!(stale.status(), 409);
        assert!(
            serde_json::from_slice::<Value>(stale.body())
                .unwrap()
                .get("advice")
                .is_none()
        );
        // Retrying the same stale ID must not invoke the provider again.
        assert_eq!(advise(&report).reply(&app).await.status(), 409);
        assert_eq!(calls.load(Ordering::SeqCst), expected);
    }
    assert_eq!(system.mempool().lock().count(), 0);
    system.shutdown().await.unwrap();
}

#[cfg(feature = "mcp")]
mod agent {
    use super::*;
    use crate::admin::api::{
        AgentAccess, AgentPool,
        AgentScope::{Control, Read},
    };

    const TOOL: &str = "neo_review_pending_council_transaction";
    const MANUAL: &str = "neo_review_council_transaction";

    fn access() -> AgentAccess {
        AgentAccess::new(
            Default::default(),
            &"r".repeat(32),
            Some(&"c".repeat(32)),
            None,
        )
        .unwrap()
    }

    async fn reference(agent: &AgentPool, access: &AgentAccess, hash: UInt256) -> Value {
        let tx = agent
            .call(
                access,
                Read,
                "neo_inspect_transaction",
                json!({"tx_hash":hash.to_string()}),
            )
            .await
            .unwrap();
        assert!(tx["review_revision"].is_string());
        json!({"tx_hash":tx["hash"],"review_revision":tx["review_revision"]})
    }

    #[tokio::test]
    async fn pending_agent_uses_the_shared_slot_and_only_accepts_a_local_reference() {
        let (system, tx, _) = variants();
        let payload = tx.to_json(system.settings()).to_string();
        let hash = admit(&system, tx);
        let access = access();
        let pool = AdminMempool::new(Arc::clone(&system), None);
        let agent = AgentPool::new(pool.clone());
        let disabled = AgentPool::new(pool.clone().with_rpc_limit(Some(0)));
        let args = reference(&agent, &access, hash).await;
        let page = agent
            .call(&access, Read, "neo_get_mempool", json!({ "limit": 1 }))
            .await
            .unwrap();
        assert_eq!(page["items"][0]["hash"], args["tx_hash"]);
        assert_eq!(page["items"][0]["council_candidate"], true);
        assert!(page["items"][0].get("review_revision").is_none());
        for scope in [Read, Control] {
            assert_eq!(agent.resolve_enabled(scope, TOOL), Some(TOOL));
            assert!(agent.resolve_enabled(scope, MANUAL).is_none());
            let list = agent.enabled_tools(scope);
            let tool = list.iter().find(|t| t["name"] == TOOL).unwrap();
            assert_eq!(tool["annotations"]["readOnlyHint"], true);
            assert_eq!(
                tool["inputSchema"]["required"],
                json!(["tx_hash", "review_revision"])
            );
            assert_eq!(tool["inputSchema"]["additionalProperties"], false);
            assert!(disabled.resolve_enabled(scope, TOOL).is_none());
            assert!(
                disabled
                    .enabled_tools(scope)
                    .iter()
                    .all(|t| t["name"] != TOOL)
            );
            assert!(
                disabled
                    .call(&access, scope, TOOL, args.clone())
                    .await
                    .is_err()
            );
        }
        let mut mixed = args.clone();
        mixed["payload"] = json!(payload);
        let mut extra = args.clone();
        extra["source"] = json!("mempool");
        for invalid in [
            json!({"payload":payload}),
            json!({"tx_hash":hash.to_string()}),
            mixed,
            extra,
        ] {
            assert!(agent.call(&access, Read, TOOL, invalid).await.is_err());
        }
        let busy = pool.simulation_slot.try_acquire().unwrap();
        assert!(
            agent
                .call(&access, Read, TOOL, args.clone())
                .await
                .unwrap_err()
                .contains("in progress")
        );
        drop(busy);
        let capped = AgentPool::new(pool.clone().with_rpc_limit(Some(1)));
        assert!(capped.call(&access, Read, TOOL, args).await.is_err());
        assert!(pool.simulation_slot.try_acquire().is_ok());

        // Reject both a perfectly valid non-Council entry and a current
        // Council revision that is ineligible under the local pool policy.
        let key = fund(&system);
        let other = build_signed_transaction(system.settings(), &key, 37, 1_000_000);
        let ordinary = reference(&agent, &access, admit(&system, other)).await;
        assert!(agent.call(&access, Read, TOOL, ordinary).await.is_err());
        quarantine(&system, hash);
        let isolated = reference(&agent, &access, hash).await;
        assert!(agent.call(&access, Read, TOOL, isolated).await.is_err());
        assert!(system.mempool().lock().release_quarantine(&hash));
        system.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn pending_agent_matches_manual_redaction_and_rechecks_witnesses_and_expiry() {
        let (system, tx, replacement) = variants();
        let expiry = tx.valid_until_block();
        let manual = json!({"payload":tx.to_json(system.settings()).to_string()});
        let hash = admit(&system, tx);
        let mut relays = system.event_bus().subscribe_relay_outcome();
        let access = access();
        let advisor: AdminAction = Arc::new(|_| panic!("Agent review must never invoke a model"));
        let pool = AdminMempool::new(Arc::clone(&system), Some(advisor));
        let agent = AgentPool::new(pool);
        let args = reference(&agent, &access, hash).await;
        let mut expected = agent
            .clone()
            .with_council_review(true)
            .call(&access, Read, MANUAL, manual)
            .await
            .unwrap();
        assert_eq!(expected["signature_count"], 3);
        assert_eq!(expected["signature_count"], expected["threshold"]);
        assert_eq!(expected["simulation"]["vmstate"], "HALT");
        expected["source"] = json!("mempool");
        expected["review_revision"] = args["review_revision"].clone();
        for scope in [Read, Control] {
            let report = agent
                .call(&access, scope, TOOL, args.clone())
                .await
                .unwrap();
            assert_eq!(report, expected);
        }
        assert_eq!(reference(&agent, &access, hash).await, args);
        assert_eq!(system.tracked_local_tx_count(), 0);

        let handle = system.mempool();
        assert!(
            handle
                .lock()
                .evict_transaction(&hash, TransactionRemovalReason::NoLongerValid)
        );
        assert!(agent.call(&access, Read, TOOL, args.clone()).await.is_err());
        assert_eq!(admit(&system, replacement), hash);
        let fresh = reference(&agent, &access, hash).await;
        assert_ne!(args["review_revision"], fresh["review_revision"]);
        assert!(agent.call(&access, Read, TOOL, args).await.is_err());
        let current = agent
            .call(&access, Read, TOOL, fresh.clone())
            .await
            .unwrap();
        assert_eq!(current["review_revision"], fresh["review_revision"]);
        system.ledger_context().record_tip(expiry);
        let expired = reference(&agent, &access, hash).await;
        assert!(agent.call(&access, Read, TOOL, expired).await.is_err());
        assert_eq!(handle.lock().verified_count(), 1);
        assert!(matches!(
            relays.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        system.shutdown().await.unwrap();
    }
}
