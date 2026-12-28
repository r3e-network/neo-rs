use super::sessions::{browser, sign_in};
use super::*;
use crate::admin::config_api::{load_config_view, persist_document};
use crate::admin::state::{DynamicStatus, unix_now};
use serde_json::{Value, json};

#[tokio::test]
async fn bootstrap_console_is_read_only_and_reuses_the_session_for_the_live_node() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let snapshots = state.sources.snapshot.clone();
    let status = DynamicStatus {
        block_height: 21,
        header_height: 24,
        ..Default::default()
    };
    let sampled = unix_now();
    snapshots
        .update_with_progress_at(
            status,
            sampled,
            Some(json!({"kind":"p2p","done":21,"total":24})),
        )
        .await;
    let boot = crate::admin::api::bootstrap_routes(
        Arc::clone(&state.auth),
        Arc::new(|| {
            json!({
                "bootstrap":true,
                "updated_at_unix":unix_now(),
                "snapshot":{"sync_progress":{"kind":"ncsp_v4"}}
            })
        }),
    );
    assert_eq!(test_req().path("/readyz").reply(&boot).await.status(), 503);
    assert_eq!(test_req().path("/livez").reply(&boot).await.status(), 200);
    assert_eq!(
        test_req().path("/api/overview").reply(&boot).await.status(),
        401
    );
    let (cookie, session) = sign_in(&boot).await;
    let request = |path, method| {
        browser(path, method)
            .header("cookie", &cookie)
            .header("x-neo-csrf", session["csrf"].as_str().unwrap())
    };
    for (path, method) in [
        ("/api/security/access", "GET"),
        ("/api/security/access", "PUT"),
        ("/api/config", "PUT"),
        ("/api/keys", "GET"),
        ("/api/mempool", "GET"),
        ("/api/signing/preview", "POST"),
        ("/api/signing/approve", "POST"),
        ("/api/council", "POST"),
    ] {
        assert_eq!(
            request(path, method).reply(&boot).await.status(),
            404,
            "{method} {path}"
        );
    }
    let full = routes(state);
    for (app, kind) in [(&boot, "ncsp_v4"), (&full, "p2p")] {
        let resp = request("/api/overview", "GET").reply(app).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers()["cache-control"], "no-store");
        let view: Value = serde_json::from_slice(resp.body()).unwrap();
        assert_eq!(view["snapshot"]["sync_progress"]["kind"], kind);
        assert_eq!(view["bootstrap"] == true, kind == "ncsp_v4");
        if kind == "p2p" {
            let live = &view["snapshot"];
            assert_eq!(live["updated_at_unix"], sampled);
            assert_eq!(live["block_height"], live["sync_progress"]["done"]);
            assert_eq!(live["header_height"], live["sync_progress"]["total"]);
        }
        assert_eq!(
            request("/api/session", "GET").reply(app).await.status(),
            200
        );
    }
    // Even if the next height arrives within the same second, an ordinary
    // update must not retain progress sampled at the previous height.
    snapshots
        .update_dynamic_at(
            DynamicStatus {
                block_height: 22,
                ..status
            },
            sampled,
        )
        .await;
    let resp = request("/api/overview", "GET").reply(&full).await;
    let live: Value = serde_json::from_slice(resp.body()).unwrap();
    assert_eq!(live["snapshot"]["block_height"], 22);
    assert!(live["snapshot"].get("sync_progress").is_none());
    assert_eq!(
        request("/api/session/logout", "POST")
            .reply(&boot)
            .await
            .status(),
        200
    );
    assert_eq!(
        request("/api/overview", "GET").reply(&full).await.status(),
        401
    );
}

#[tokio::test]
async fn storage_console_only_offers_authenticated_monitoring_and_access_controls() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    for (ready, age, code) in [(false, 0, 503), (true, 0, 200), (true, 60, 503)] {
        let app = crate::admin::api::storage_routes(
            Arc::clone(&state.auth),
            Arc::new(move || json!({"ready":ready,"updated_at_unix":unix_now()-age})),
        );
        assert_eq!(test_req().path("/readyz").reply(&app).await.status(), code);
        let home = test_req().path("/").reply(&app).await;
        assert!(
            std::str::from_utf8(home.body())
                .unwrap()
                .contains("data-neofs")
        );
        assert_eq!(
            test_req().path("/api/neofs").reply(&app).await.status(),
            401
        );
        for (path, expected) in [
            ("/api/neofs", 200),
            ("/api/network", 404),
            ("/api/overview", 404),
            ("/api/integrations", 404),
            ("/api/mempool", 404),
            ("/api/config", 404),
            ("/api/keys", 404),
        ] {
            let resp = test_req()
                .path(path)
                .header("authorization", auth_header())
                .reply(&app)
                .await;
            assert_eq!(resp.status(), expected, "{path}");
            if path == "/api/neofs" {
                let body: Value = serde_json::from_slice(resp.body()).unwrap();
                assert_eq!(body["ready"], code == 200);
                assert_eq!(body["stale"], age > 10);
                assert_eq!(body["fresh_for_secs"].as_u64().unwrap() > 0, age <= 10);
            }
        }
    }
}

#[tokio::test]
async fn integrations_are_read_only_and_refreshed_on_the_node_console_only() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let count = Arc::new(AtomicUsize::new(0));
    let reads = Arc::clone(&count);
    let app = crate::admin::api::node_routes(
        Arc::clone(&state),
        Some(Arc::new(move || {
            json!({
                "runtime":{"supervised":true},
                "services":[{"id":"health","state":"configured","port":9090}],
                "readiness":{"healthy":false,"current_height":reads.fetch_add(1, Ordering::Relaxed)},
                "upgrade":null
            })
        })),
    );
    let read = || test_req().path("/api/integrations");
    assert_eq!(read().reply(&app).await.status(), 401);
    let authorized = || read().header("authorization", auth_header());
    assert_eq!(authorized().method("POST").reply(&app).await.status(), 405);
    assert_eq!(count.load(Ordering::Relaxed), 0);
    for height in [0, 1] {
        let response = authorized().reply(&app).await;
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["cache-control"], "no-store");
        let report: Value = serde_json::from_slice(response.body()).unwrap();
        assert_eq!(report["readiness"]["current_height"], height);
        assert_eq!(report["readiness"]["healthy"], false);
        assert_eq!(report["services"][0]["state"], "configured");
    }
    let devnet = crate::admin::api::network_routes(
        Arc::clone(&state.auth),
        Arc::new(|| json!({})),
        Arc::new(Ok),
    );
    assert_eq!(authorized().reply(&devnet).await.status(), 404);
    assert_eq!(authorized().reply(&routes(state)).await.status(), 503);
}

#[tokio::test]
async fn guest_sees_no_session_data_and_static_modules_use_restricted_csp() {
    let dir = tempfile::tempdir().unwrap();
    let app = routes(test_state(dir.path()).await);
    let guest = browser("/api/session", "GET").reply(&app).await;
    assert_eq!(guest.status(), 200);
    assert_eq!(
        serde_json::from_slice::<Value>(guest.body()).unwrap(),
        json!({"authenticated":false})
    );
    let home = test_req().path("/").reply(&app).await;
    let policy = home.headers()["content-security-policy"].to_str().unwrap();
    assert!(!policy.contains("unsafe-inline") && !policy.contains("unsafe-eval"));
    assert!(policy.contains("script-src 'self'"));
    for (path, text) in crate::admin::api::UI_FILES {
        let response = test_req().path(path).reply(&app).await;
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");
        let mime = response.headers()["content-type"].to_str().unwrap();
        assert!(mime.starts_with(if path.ends_with(".js") {
            "text/javascript"
        } else {
            "text/css"
        }));
        assert_eq!(response.body(), text.as_bytes());
    }
    assert_eq!(
        test_req().path("/ui/unknown.js").reply(&app).await.status(),
        404
    );
}

#[tokio::test]
async fn readiness_and_overview_agree_for_missing_fresh_expired_and_future_data() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let store = state.sources.snapshot.clone();
    let app = routes(state);
    for (stamp, status) in [
        (0, 503_u16),
        (unix_now(), 200),
        (unix_now() - 11, 503),
        (unix_now() + 60, 503),
    ] {
        store.update_dynamic_at(Default::default(), stamp).await;
        assert_eq!(
            test_req().path("/readyz").reply(&app).await.status(),
            status
        );
        let overview = test_req()
            .path("/api/overview")
            .header("authorization", auth_header())
            .reply(&app)
            .await;
        let body: Value = serde_json::from_slice(overview.body()).unwrap();
        assert_eq!(body["stale"], status != 200);
        assert_eq!(body["fresh_for_secs"].as_u64().unwrap() > 0, status == 200);
        assert_eq!(test_req().path("/livez").reply(&app).await.status(), 200);
    }
}

#[tokio::test]
async fn history_is_bounded_and_preserves_only_actual_samples() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let store = state.sources.snapshot.clone();
    let app = routes(state);
    let now = unix_now();
    for i in 0..=2000_u32 {
        let status = DynamicStatus {
            block_height: i,
            header_height: i + 2,
            peer_count: i % 10,
            ..Default::default()
        };
        store
            .update_dynamic_at(status, now - 1_000_000 + u64::from(i) * 500)
            .await;
    }
    assert_eq!(
        test_req()
            .path("/api/history?hours=1")
            .reply(&app)
            .await
            .status(),
        401
    );
    for hours in [0_u64, 1, 6, 24, 168, 169] {
        let response = test_req()
            .path(&format!("/api/history?hours={hours}"))
            .header("authorization", auth_header())
            .reply(&app)
            .await;
        if hours == 0 || hours == 169 {
            assert_eq!(response.status(), 400);
            continue;
        }
        assert_eq!(response.status(), 200);
        let body: Value = serde_json::from_slice(response.body()).unwrap();
        let samples = body["samples"].as_array().unwrap();
        assert!((7..=721).contains(&samples.len()));
        assert_eq!(samples.last().unwrap()["blocks"], 2000);
        for s in samples {
            let at = s["at"].as_u64().unwrap();
            assert!((now - hours * 3600..=now).contains(&at));
            assert_eq!((now - at) % 500, 0);
            assert_eq!(s["headers"], s["blocks"].as_u64().unwrap() + 2);
        }
    }
}

#[tokio::test]
async fn preview_is_read_only_and_browser_saves_are_versioned() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let profile = state.sources.config.path.clone();
    let app = routes(state);
    let (cookie, session) = sign_in(&app).await;
    let before = std::fs::read_to_string(&profile).unwrap();
    let backup = profile.with_extension("toml.bak");
    let edit = |path, method| {
        browser(path, method)
            .header("cookie", &cookie)
            .header("x-neo-csrf", session["csrf"].as_str().unwrap())
    };
    let mut body = json!({"changes":[{"table":"rpc","key":"port","value":12000}]});
    let write = || edit("/api/config", "PUT");
    assert_eq!(write().json(&body).reply(&app).await.status(), 428);
    body["revision"] = json!(load_config_view(&profile).unwrap().revision);
    let preview = edit("/api/config/preview", "POST")
        .json(&body)
        .reply(&app)
        .await;
    assert_eq!(preview.status(), 200);
    assert!(!backup.exists());
    assert_eq!(std::fs::read_to_string(&profile).unwrap(), before);
    assert_eq!(write().json(&body).reply(&app).await.status(), 200);
    assert_eq!(write().json(&body).reply(&app).await.status(), 400);
    assert_eq!(std::fs::read_to_string(&backup).unwrap(), before);
    assert!(
        std::fs::read_to_string(&profile)
            .unwrap()
            .contains("port = 12000")
    );
}

#[test]
fn simultaneous_profile_actions_do_not_overwrite_each_other() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("node.toml");
    let before = "[rpc]\nport = 10332\n";
    std::fs::write(&profile, before).unwrap();
    let barrier = std::sync::Barrier::new(4);
    let successes = std::thread::scope(|scope| {
        let results: Vec<_> = (1..=4)
            .map(|port| {
                let profile = &profile;
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    persist_document(profile, before, &format!("[rpc]\nport = {port}\n"), None)
                        .is_ok()
                })
            })
            .collect();
        results
            .into_iter()
            .map(|r| r.join().unwrap())
            .filter(|success| *success)
            .count()
    });
    assert_eq!(successes, 1);
    assert_eq!(
        std::fs::read_to_string(profile.with_extension("toml.bak")).unwrap(),
        before
    );
}

#[test]
fn masked_view_and_general_editor_keep_sensitive_fields_separate() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("node.toml");
    let original = "# retired-credential\n[rpc]\nrpc_pass = 'test-only' # old-value\n[plugins]\nenabled=true\n[unlock_wallet]\nis_active=false\n[diagnostics]\nendpoint='https://localhost/?private-text'\n";
    std::fs::write(&profile, original).unwrap();
    let view = load_config_view(&profile).unwrap();
    let rendered = serde_json::to_string(&view).unwrap();
    for secret in [
        "retired-credential",
        "test-only",
        "old-value",
        "private-text",
    ] {
        assert!(!rendered.contains(secret));
    }
    for (table, key, value) in [
        ("rpc", "rpc_pass", json!("new-value")),
        ("unlock_wallet", "is_active", json!(true)),
        ("plugins", "enabled", json!(false)),
    ] {
        assert_eq!(view.tree[table][key]["editable"], false);
        let change = crate::admin::config_api::ConfigChange {
            table: table.to_owned(),
            key: key.to_owned(),
            value,
        };
        assert!(crate::admin::config_api::apply_config_changes(&profile, &[change], None).is_err());
        assert_eq!(std::fs::read_to_string(&profile).unwrap(), original);
    }
}
