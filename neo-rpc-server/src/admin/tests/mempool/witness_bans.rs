use super::*;
use neo_system::mempool::tx_firewall::{WITNESS_BAN_TTL_MS, WitnessPhase};

fn assert_worker_summary(page: &Value) {
    // Other tests can use both process-wide pools concurrently. Assert the
    // public shape and relationships within one sample, not an idle process.
    for name in ["witness_workers", "trial_workers"] {
        let workers = &page[name];
        assert_eq!(workers.as_object().expect(name).len(), 5);
        let count = |field: &str| workers[field].as_u64().unwrap();
        assert!(count("in_flight") <= count("capacity"));
        assert!(count("overdue") <= count("in_flight"));
        let oldest = count("oldest_overdue_ms");
        if count("overdue") == 0 {
            assert_eq!(oldest, 0);
        }
        assert!(workers["deferred_total"].is_u64());
    }
}

#[tokio::test]
async fn block_vm_activity_is_opt_in_and_shared_by_pool_readers() {
    let system = test_system();
    let app = router(&system, None).await;
    #[cfg(feature = "mcp")]
    let agent = crate::admin::api::AgentPool::new(AdminMempool::new(Arc::clone(&system), None));
    let idle = json!({
        "tracked":0, "oldest_ms":0, "untracked_total":0, "slow_total":0,
        "oldest_block":null, "oldest_txid":null,
    });
    for enabled in [false, true] {
        if enabled {
            system.execution_stats().enable_block_vm_monitor();
        }
        let expected = enabled.then_some(&idle);
        for path in ["/api/mempool", "/api/mempool?status=witness_bans"] {
            let page = ok(read(path), &app).await;
            assert_eq!(page.get("block_vm_activity"), expected);
            assert_eq!(page["counts"]["witness_bans"], 0);
            assert_eq!(page["items"], json!([]));
        }
        #[cfg(feature = "mcp")]
        {
            use crate::admin::api::{AgentAccess, AgentScope};
            let access = AgentAccess::new(
                Default::default(),
                &"r".repeat(32),
                Some(&"c".repeat(32)),
                None,
            )
            .unwrap();
            for scope in [AgentScope::Read, AgentScope::Control] {
                let page = agent
                    .call(&access, scope, "neo_get_mempool", json!({}))
                    .await
                    .unwrap();
                assert_eq!(page.get("block_vm_activity"), expected);
            }
        }
    }
    system.shutdown().await.unwrap();
}

#[tokio::test]
async fn timeouts_have_a_separate_paged_metadata_view_and_watch() {
    let system = test_system();
    let key = fund(&system);
    let app = router(&system, None).await;
    let firewall = system.tx_firewall();
    let now = unix_millis();
    let mut leases = Vec::new();
    for (nonce, phase) in [
        (1, WitnessPhase::Admission),
        (2, WitnessPhase::Reverification),
        (3, WitnessPhase::Proposal),
    ] {
        let tx = build_signed_transaction(system.settings(), &key, nonce, 0);
        leases.push(
            firewall
                .record_witness_timeout(&tx, phase, now - 3 + u64::from(nonce))
                .unwrap(),
        );
    }
    let [first, second, third] = leases.as_slice() else {
        unreachable!()
    };
    let normal = ok(read("/api/mempool"), &app).await;
    assert_worker_summary(&normal);
    for name in ["total", "held", "quarantined"] {
        assert_eq!(normal["counts"][name], 0);
    }
    assert_eq!(normal["counts"]["witness_bans"], 3);
    assert_eq!(normal["items"], json!([]));
    assert!(normal.get("watched_ban").is_none());
    let page = |query: &str| read(&format!("/api/mempool?status=witness_bans&limit=1&{query}"));
    let latest = ok(page(&format!("watch_ban={}", first.id)), &app).await;
    assert_worker_summary(&latest);
    assert_eq!(latest["filtered"], 3);
    assert_eq!(
        latest["items"],
        json!([{
            "id":third.id.to_string(),"tx_hash":third.tx_hash.to_string(),
            "witness_digest":third.witness_digest,"stage":"proposal","hits":0,
            "created_at_ms":third.created_at_ms,"expires_at_ms":third.expires_at_ms,
        }])
    );
    assert_eq!(latest["watched_ban"]["id"], first.id.to_string());
    assert_eq!(latest["watched_ban"]["stage"], "admission");
    assert_eq!(
        ok(page("offset=1"), &app).await["items"][0]["id"],
        second.id.to_string()
    );
    assert_eq!(ok(page("offset=3"), &app).await["items"], json!([]));
    let query = format!(
        "stage=reverification&q={}&watch_ban={}",
        second.witness_digest.to_uppercase(),
        first.id
    );
    let filtered = ok(page(&query), &app).await;
    assert_eq!(filtered["filtered"], 1);
    assert_eq!(filtered["items"][0]["id"], second.id.to_string());
    assert_eq!(filtered["watched_ban"]["id"], first.id.to_string());
    assert_eq!(filtered["counts"]["witness_bans"], 3);
    let query = format!("q={}", first.tx_hash);
    assert_eq!(ok(page(&query), &app).await["filtered"], 1);
    assert_eq!(
        ok(page(&format!("{query}&stage=proposal")), &app).await["filtered"],
        0
    );
    for invalid in [
        page("stage=other"),
        page("watch_ban=notanid"),
        page("watch_ban=18446744073709551616"),
        read("/api/mempool?watch_ban=1"),
        read("/api/mempool?stage=admission"),
        read("/api/mempool?status=witness_bans&limit=101"),
    ] {
        assert_eq!(invalid.reply(&app).await.status(), 400);
    }
    system.shutdown().await.unwrap();
}

#[tokio::test]
async fn release_requires_the_current_exact_record_and_never_submits() {
    let system = test_system();
    let key = fund(&system);
    let app = router(&system, None).await;
    let tx = build_signed_transaction(system.settings(), &key, 1, 0);
    let hash = tx.hash().to_string();
    let record = |when| {
        system
            .tx_firewall()
            .record_witness_timeout(&tx, WitnessPhase::Admission, when)
            .unwrap()
    };
    let decision = |id: u64| json!({"action":"release_witness_ban","id":id.to_string()});
    let expired = record(unix_millis() - WITNESS_BAN_TTL_MS);
    assert_eq!(
        review(&hash, decision(expired.id))
            .reply(&app)
            .await
            .status(),
        409
    );
    let page = ok(
        read(&format!(
            "/api/mempool?status=witness_bans&watch_ban={}",
            expired.id
        )),
        &app,
    )
    .await;
    assert_eq!(page["counts"]["witness_bans"], 0);
    assert!(page["watched_ban"].is_null());
    let current = record(unix_millis());
    let other = build_signed_transaction(system.settings(), &key, 2, 0);
    assert_eq!(
        review(&other.hash().to_string(), decision(current.id))
            .reply(&app)
            .await
            .status(),
        409
    );
    for id in [
        json!(current.id),
        json!(""),
        json!("18446744073709551616"),
        json!("01"),
    ] {
        assert_eq!(
            review(&hash, json!({"action":"release_witness_ban","id":id}))
                .reply(&app)
                .await
                .status(),
            400
        );
    }
    let body = json!({"hash":hash,"reason":"local review","decision":decision(current.id)});
    for (name, value) in [
        ("reason", json!(" ")),
        ("review_revision", json!("1".repeat(64))),
    ] {
        let mut wrong = body.clone();
        wrong[name] = value;
        assert_eq!(
            read("/api/mempool/review")
                .method("POST")
                .json(&wrong)
                .reply(&app)
                .await
                .status(),
            400
        );
    }
    let (cookie, info) = sign_in(&app).await;
    let release = || {
        browser("/api/mempool/review", "POST")
            .header("cookie", &cookie)
            .json(&body)
    };
    assert_eq!(release().reply(&app).await.status(), 403);
    assert_eq!(system.tx_firewall().witness_ban_count(unix_millis()), 1);
    let result = ok(
        release().header("x-neo-csrf", info["csrf"].as_str().unwrap()),
        &app,
    )
    .await;
    assert_eq!(
        result,
        json!({
            "outcome":"witness_ban_released","id":current.id.to_string(),
            "action":"release_witness_ban","hash":hash,"local_only":true,
        })
    );
    assert_eq!(system.tx_firewall().witness_ban_count(unix_millis()), 0);
    assert_eq!(
        review(&hash, decision(current.id))
            .reply(&app)
            .await
            .status(),
        409
    );
    let replacement = record(unix_millis());
    assert_ne!(current.id, replacement.id);
    assert_eq!(
        review(&hash, decision(current.id))
            .reply(&app)
            .await
            .status(),
        409
    );
    assert_eq!(
        system.tx_firewall().witness_bans(unix_millis()),
        vec![replacement]
    );
    assert_eq!(system.mempool().lock().count(), 0);
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn witness_release_preserves_operator_hold_and_proposal_quarantine() {
    let system = test_system();
    let key = fund(&system);
    let app = router(&system, None).await;
    let tx = build_signed_transaction(system.settings(), &key, 1, 0);
    for item in [
        tx.clone(),
        build_signed_transaction(system.settings(), &key, 2, 0),
    ] {
        let hash = item.hash().to_string();
        assert!(system.mempool().lock().insert_unverified(item));
        assert_eq!(
            ok(review(&hash, json!({"action":"recheck"})), &app).await["outcome"],
            "admitted"
        );
    }
    let hash = tx.hash().to_string();
    let started = quarantine(&system, tx.hash());
    let held = ok(review(&hash, json!({"action":"hold","seconds":60})), &app).await;
    let ban = system
        .tx_firewall()
        .record_witness_timeout(&tx, WitnessPhase::Proposal, unix_millis())
        .unwrap();
    ok(
        review(
            &hash,
            json!({"action":"release_witness_ban","id":ban.id.to_string()}),
        ),
        &app,
    )
    .await;
    let detail = ok(read(&format!("/api/mempool/transaction/{hash}")), &app).await;
    assert_eq!(detail["hold"]["id"], held["id"]);
    assert_eq!(detail["quarantine"]["created_at_ms"], started);
    assert_eq!(system.mempool().lock().count(), 1);
    system.shutdown().await.unwrap();
}

#[tokio::test]
async fn witness_extension_requires_a_current_record_and_rotates_its_id_once() {
    let system = test_system();
    let key = fund(&system);
    let app = router(&system, None).await;
    let tx = build_signed_transaction(system.settings(), &key, 1, 0);
    let hash = tx.hash().to_string();
    let fw = system.tx_firewall();
    let record = |when| {
        fw.record_witness_timeout(&tx, WitnessPhase::Reverification, when)
            .unwrap()
    };
    let extend = |id: u64| json!({"action":"extend_witness_ban","id":id.to_string(),"seconds":900});
    let release = |id: u64| json!({"action":"release_witness_ban","id":id.to_string()});
    let expired = record(unix_millis() - WITNESS_BAN_TTL_MS);
    assert_eq!(
        review(&hash, extend(expired.id)).reply(&app).await.status(),
        409
    );
    let old = record(unix_millis());
    let other = build_signed_transaction(system.settings(), &key, 2, 0);
    assert_eq!(
        review(&other.hash().to_string(), extend(old.id))
            .reply(&app)
            .await
            .status(),
        409
    );
    for (field, value) in [
        ("seconds", json!(899)),
        ("seconds", json!(901)),
        ("seconds", json!(null)),
        ("id", json!(old.id)),
        ("id", json!("01")),
        ("force", json!(true)),
    ] {
        let mut bad = extend(old.id);
        bad[field] = value;
        assert_eq!(review(&hash, bad).reply(&app).await.status(), 400);
    }
    let mut body = json!({"hash":hash,"reason":"local review","decision":extend(old.id),"review_revision":"1".repeat(64)});
    assert_eq!(
        read("/api/mempool/review")
            .method("POST")
            .json(&body)
            .reply(&app)
            .await
            .status(),
        400
    );
    body.as_object_mut().unwrap().remove("review_revision");
    let (cookie, info) = sign_in(&app).await;
    let change = || {
        browser("/api/mempool/review", "POST")
            .header("cookie", &cookie)
            .json(&body)
    };
    assert_eq!(change().reply(&app).await.status(), 403);
    assert_eq!(fw.witness_bans(unix_millis()), vec![old.clone()]);
    assert!(fw.check_transaction(&tx, unix_millis()).is_some());
    let before = unix_millis();
    let result = ok(
        change().header("x-neo-csrf", info["csrf"].as_str().unwrap()),
        &app,
    )
    .await;
    let after = unix_millis();
    let current = fw.witness_bans(after).pop().unwrap();
    assert_ne!(current.id, old.id);
    assert!((before + 900_000..=after + 900_000).contains(&current.expires_at_ms));
    assert_eq!(
        result,
        json!({
            "outcome":"witness_ban_extended","id":old.id.to_string(),
            "action":"extend_witness_ban","hash":hash,"local_only":true,
            "record":{"id":current.id.to_string(),"tx_hash":hash,
                "witness_digest":old.witness_digest,"stage":"reverification","hits":1,
                "created_at_ms":old.created_at_ms,"expires_at_ms":current.expires_at_ms}
        })
    );
    for stale in [release(old.id), extend(old.id), extend(current.id)] {
        assert_eq!(review(&hash, stale).reply(&app).await.status(), 409);
    }
    assert_eq!(fw.witness_bans(unix_millis()), vec![current.clone()]);
    ok(review(&hash, release(current.id)), &app).await;
    assert_eq!(fw.witness_ban_count(unix_millis()), 0);
    assert_eq!(system.mempool().lock().count(), 0);
    system.shutdown().await.unwrap();
}

#[tokio::test]
async fn witness_extension_limit_leaves_the_original_record_releasable() {
    let system = test_system();
    let key = fund(&system);
    let app = router(&system, None).await;
    let fw = system.tx_firewall();
    let record = |nonce| {
        let tx = build_signed_transaction(system.settings(), &key, nonce, 0);
        fw.record_witness_timeout(&tx, WitnessPhase::Admission, unix_millis())
            .unwrap()
    };
    // Fill the extension quota without involving the HTTP rate limiter.
    for nonce in 1..=128 {
        let current = record(nonce);
        fw.extend_witness_ban(&current.tx_hash, current.id, unix_millis())
            .unwrap();
    }
    let original = record(129);
    let hash = original.tx_hash.to_string();
    let extend = || {
        review(
            &hash,
            json!({"action":"extend_witness_ban","id":original.id.to_string(),"seconds":900}),
        )
    };
    let full = extend().reply(&app).await;
    assert_eq!(full.status(), 409);
    let body: Value = serde_json::from_slice(full.body()).unwrap();
    assert_eq!(body["reason"], "witness_extension_limit");
    assert!(fw.witness_bans(unix_millis()).contains(&original));
    ok(
        review(
            &hash,
            json!({"action":"release_witness_ban","id":original.id.to_string()}),
        ),
        &app,
    )
    .await;
    assert_eq!(fw.witness_ban_count(unix_millis()), 128);
    // A stale ID still takes precedence when the quota remains full.
    let stale = extend().reply(&app).await;
    assert_eq!(stale.status(), 409);
    let body: Value = serde_json::from_slice(stale.body()).unwrap();
    assert!(body.get("reason").is_none());
    assert_eq!(system.mempool().lock().count(), 0);
    system.shutdown().await.unwrap();
}

#[cfg(feature = "mcp")]
#[tokio::test]
async fn agent_can_only_see_the_aggregate_timeout_count() {
    use crate::admin::api::{AgentAccess, AgentPool, AgentScope};
    let system = test_system();
    let key = fund(&system);
    let tx = build_signed_transaction(system.settings(), &key, 1, 0);
    let ban = system
        .tx_firewall()
        .record_witness_timeout(&tx, WitnessPhase::Proposal, unix_millis())
        .unwrap();
    let access = AgentAccess::new(
        Default::default(),
        &"r".repeat(32),
        Some(&"c".repeat(32)),
        None,
    )
    .unwrap();
    let agent = AgentPool::new(AdminMempool::new(Arc::clone(&system), None));
    for scope in [AgentScope::Read, AgentScope::Control] {
        let list = |args| agent.call(&access, scope, "neo_get_mempool", args);
        let summary = list(json!({})).await.unwrap();
        assert_worker_summary(&summary);
        assert_eq!(summary["counts"]["witness_bans"], 1);
        assert!(!summary.to_string().contains(&ban.witness_digest));
        for args in [
            json!({"status":"witness_bans"}),
            json!({"watch_ban":ban.id}),
            json!({"stage":"proposal"}),
        ] {
            assert!(list(args).await.is_err());
        }
        for method in ["neo_release_witness_ban", "neo_extend_witness_ban"] {
            assert!(agent.resolve_enabled(scope, method).is_none());
        }
    }
    assert_eq!(system.tx_firewall().witness_ban_count(unix_millis()), 1);
    system.shutdown().await.unwrap();
}
