//! Route-level tests exercising the console through `warp::test`.

use std::sync::Arc;

use crate::api::routes;
use crate::state::{
    AccountInfo, AdminServerConfig, AdminSources, ConfigSource, KeySecurity, KeysReport, LogEntry,
    LogsReport, PeerInfo, SignersReport, TeeReport, WalletInfo,
};
use zeroize::Zeroizing;

const TEST_TOKEN: &str = "test-token-0123456789abcdef";

async fn test_sources(dir: &std::path::Path) -> AdminSources {
    let profile = dir.join("neo_test.toml");
    std::fs::write(
        &profile,
        "[rpc]\nenabled = true\nport = 10332\nrpc_pass = \"hunter2\"\n",
    )
    .expect("write profile");

    build_test_sources(profile).await
}

async fn build_test_sources(profile: std::path::PathBuf) -> AdminSources {
    let keys: crate::state::KeysSource = Arc::new(|| KeysReport {
        wallet: Some(WalletInfo {
            kind: "nep6".to_string(),
            name: "console-test".to_string(),
            path: Some("wallet.json".to_string()),
            account_count: 1,
            accounts: vec![AccountInfo {
                address: "NUuJwXr7C4QE1TQcViSnDqRyNbCc6hoUa3".to_string(),
                label: Some("default".to_string()),
                is_default: true,
                is_locked: true,
                has_key: true,
            }],
        }),
        key_security: KeySecurity {
            security_level: "software".to_string(),
            notes: vec!["NEP-6 keys are decrypted in host memory".to_string()],
        },
    });

    let logs: crate::state::LogsSource = Arc::new(|| LogsReport {
        path: Some("logs/neo-node-test.log".to_string()),
        entries: vec![LogEntry {
            timestamp: Some("2026-11-23T08:00:00Z".to_string()),
            level: "INFO".to_string(),
            target: "neo::admin".to_string(),
            message: "console test entry".to_string(),
        }],
        truncated: false,
    });

    let peers = crate::state::PeerTableStore::new();
    let banned = crate::state::BanInfo {
        address: "203.0.113.7".to_string(),
        banned_at_unix: 1_700_000_000,
        expires_at_unix: 1_700_000_000 + 3600,
        reason: "banned by operator".to_string(),
    };
    peers
        .update(crate::state::PeerTable {
            peers: vec![PeerInfo {
                address: "10.0.0.9:10333".to_string(),
                listen_port: 10333,
                version: 3,
                services: 1,
                last_block_index: 42,
                last_seen_unix: 1,
            }],
            banned: vec![banned],
        })
        .await;

    AdminSources {
        snapshot: crate::api::snapshot_store_for_testing(),
        config: ConfigSource {
            path: profile,
            validator: None,
        },
        keys,
        signers: SignersReport {
            enabled: true,
            default_provider: "local-wallet".to_string(),
            policy_version: "policy-v1".to_string(),
            request_timeout_ms: 5000,
            security_level: "software".to_string(),
            backend: "nep6".to_string(),
            required_purposes: vec!["StateRoot".to_string()],
            providers: vec![],
            principals: vec![],
        },
        tee: TeeReport {
            available: true,
            mode: "simulation".to_string(),
            ..TeeReport::default()
        },
        peers: Some(peers),
        logs: Some(logs),
        metrics: None,
        roles: None,
        monitoring: None,
        ai_agent: None,
        backup: None,
        storage: None,
        actions: crate::state::AdminActions::default(),
    }
}

fn auth_header() -> String {
    format!("Bearer {TEST_TOKEN}")
}

#[tokio::test]
async fn wallet_actions_require_auth() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = test_state(dir.path()).await;
    let routes = routes(state);

    for path in [
        "/api/wallet/create",
        "/api/wallet/open",
        "/api/wallet/attach",
        "/api/security/rotate-rpc-credentials",
        "/api/signers/configure",
        "/api/roles/configure",
        "/api/telemetry/configure",
        "/api/ai-agent/diagnose",
        "/api/backup/start",
        "/api/storage/measure",
        "/api/peers/setban",
    ] {
        let response = warp::test::request()
            .method("POST")
            .path(path)
            .body("{}")
            .reply(&routes)
            .await;
        assert_eq!(response.status(), 401, "unauthenticated POST {path}");
    }
}

#[tokio::test]
async fn unavailable_action_answers_503() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = test_state(dir.path()).await;
    let routes = routes(state);

    let response = warp::test::request()
        .method("POST")
        .path("/api/security/rotate-rpc-credentials")
        .header("authorization", auth_header())
        .body("{}")
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 503);
    let body: serde_json::Value = serde_json::from_slice(response.body()).expect("json body");
    assert!(body["error"].as_str().unwrap().contains("not available"));
}

#[tokio::test]
async fn action_success_error_and_bad_body_dispatch() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sources = build_test_sources(dir.path().join("neo_test.toml")).await;
    let mut state = crate::api::AdminState::new_for_testing(TEST_TOKEN, sources);
    // The rotation action succeeds and echoes the generated credentials.
    state.sources.actions.rotate_rpc_credentials =
        Some(Arc::new(|params: crate::state::JsonValue| {
            Ok(serde_json::json!({ "user": params["echo"], "password": "generated" }))
        }));
    let routes = routes(Arc::new(state));

    let response = warp::test::request()
        .method("POST")
        .path("/api/security/rotate-rpc-credentials")
        .header("authorization", auth_header())
        .body("{ \"echo\": \"neo-op\" }")
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 200);
    let body: serde_json::Value = serde_json::from_slice(response.body()).expect("json body");
    assert_eq!(body["ok"], true);
    assert_eq!(body["data"]["user"], "neo-op");

    // An empty body is treated as `{}`.
    let response = warp::test::request()
        .method("POST")
        .path("/api/security/rotate-rpc-credentials")
        .header("authorization", auth_header())
        .body("")
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 200);

    // A malformed body is rejected before the action runs.
    let response = warp::test::request()
        .method("POST")
        .path("/api/security/rotate-rpc-credentials")
        .header("authorization", auth_header())
        .body("not-json")
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 400);

    // An action error renders as HTTP 400 with the embedder's message.
    let mut state = crate::api::AdminState::new_for_testing(
        TEST_TOKEN,
        build_test_sources(dir.path().join("neo_test.toml")).await,
    );
    state.sources.actions.rotate_rpc_credentials = Some(Arc::new(|_: crate::state::JsonValue| {
        Err("rotation refused: rpc section missing".to_string())
    }));
    let error_routes = crate::api::routes(Arc::new(state));
    let response = warp::test::request()
        .method("POST")
        .path("/api/security/rotate-rpc-credentials")
        .header("authorization", auth_header())
        .body("{}")
        .reply(&error_routes)
        .await;
    assert_eq!(response.status(), 400);
    let body: serde_json::Value = serde_json::from_slice(response.body()).expect("json body");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("rpc section missing")
    );
}

#[tokio::test]
async fn signers_configure_route_is_not_shadowed_by_report() {
    // Regression: `/api/signers` lacked `path::end()` and prefix-matched
    // `/api/signers/configure`, so the report handler swallowed the action.
    let dir = tempfile::tempdir().expect("tempdir");
    let mut state = crate::api::AdminState::new_for_testing(
        TEST_TOKEN,
        build_test_sources(dir.path().join("neo_test.toml")).await,
    );
    state.sources.actions.configure_signer_service =
        Some(Arc::new(|_: crate::state::JsonValue| {
            Ok(serde_json::json!({ "provider": "local-nep6", "account": {} }))
        }));
    let routes = routes(Arc::new(state));

    let response = warp::test::request()
        .method("POST")
        .path("/api/signers/configure")
        .header("authorization", auth_header())
        .body("{}")
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 200);
    let body: serde_json::Value = serde_json::from_slice(response.body()).expect("json body");
    assert_eq!(body["ok"], true);
    assert_eq!(body["data"]["provider"], "local-nep6");

    // The plain report route still answers with the SignersReport shape.
    let response = warp::test::request()
        .path("/api/signers")
        .header("authorization", auth_header())
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 200);
    let body: serde_json::Value = serde_json::from_slice(response.body()).expect("json body");
    assert_eq!(body["default_provider"], "local-wallet");
}

#[tokio::test]
async fn ui_is_served_publicly_with_csp() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = test_state(dir.path()).await;
    let routes = routes(state);

    let response = warp::test::request().path("/").reply(&routes).await;
    assert_eq!(response.status(), 200);
    let body = String::from_utf8_lossy(response.body()).to_string();
    assert!(body.contains("neo-rs"));
    assert!(response.headers().contains_key("content-security-policy"));
    assert!(!body.is_empty());
}

async fn test_state(dir: &std::path::Path) -> Arc<crate::api::AdminState> {
    // SAFETY of construction: the test state mirrors `serve_admin` without
    // the bind step.
    Arc::new(crate::api::AdminState::new_for_testing(
        TEST_TOKEN,
        test_sources(dir).await,
    ))
}

#[tokio::test]
async fn healthz_is_public() {
    let dir = tempfile::tempdir().expect("tempdir");
    let routes = routes(test_state(dir.path()).await);

    let response = warp::test::request().path("/healthz").reply(&routes).await;
    assert_eq!(response.status(), 200);
    assert!(String::from_utf8_lossy(response.body()).contains("\"ok\":true"));
}

#[tokio::test]
async fn api_requires_token() {
    let dir = tempfile::tempdir().expect("tempdir");
    let routes = routes(test_state(dir.path()).await);

    let response = warp::test::request()
        .path("/api/overview")
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 401);

    let response = warp::test::request()
        .path("/api/overview")
        .header("authorization", "Bearer wrong-token")
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 401);
}

#[tokio::test]
async fn overview_returns_snapshot_with_token() {
    let dir = tempfile::tempdir().expect("tempdir");
    let routes = routes(test_state(dir.path()).await);

    let response = warp::test::request()
        .path("/api/overview")
        .header("authorization", auth_header())
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 200);
    let body: serde_json::Value = serde_json::from_slice(response.body()).expect("overview json");
    assert_eq!(body["snapshot"]["version"], env!("CARGO_PKG_VERSION"));
    assert!(body["stale"].is_boolean());
    assert!(body["uptime_secs"].is_u64());
}

#[tokio::test]
async fn config_view_masks_secrets_over_http() {
    let dir = tempfile::tempdir().expect("tempdir");
    let routes = routes(test_state(dir.path()).await);

    let response = warp::test::request()
        .path("/api/config")
        .header("authorization", auth_header())
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 200);
    let text = String::from_utf8_lossy(response.body()).to_string();
    assert!(!text.contains("hunter2"));
    assert!(text.contains("********"));
}

#[tokio::test]
async fn config_update_roundtrips_over_http() {
    let dir = tempfile::tempdir().expect("tempdir");
    let routes = routes(test_state(dir.path()).await);

    let response = warp::test::request()
        .method("PUT")
        .path("/api/config")
        .header("authorization", auth_header())
        .json(&serde_json::json!({
            "changes": [{"table": "rpc", "key": "port", "value": 20332}]
        }))
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 200);
    let body: serde_json::Value = serde_json::from_slice(response.body()).expect("report");
    assert_eq!(body["applied"][0], "rpc.port");
    assert_eq!(body["restart_required"], true);

    let text = std::fs::read_to_string(dir.path().join("neo_test.toml")).expect("reread");
    assert!(text.contains("port = 20332"));
}

#[tokio::test]
async fn config_update_rejects_bad_body_with_400() {
    let dir = tempfile::tempdir().expect("tempdir");
    let routes = routes(test_state(dir.path()).await);

    let response = warp::test::request()
        .method("PUT")
        .path("/api/config")
        .header("authorization", auth_header())
        .body("{\"changes\": ")
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 400);
}

#[tokio::test]
async fn keys_signers_tee_reports_served() {
    let dir = tempfile::tempdir().expect("tempdir");
    let routes = routes(test_state(dir.path()).await);

    for (path, needle) in [
        ("/api/keys", "console-test"),
        ("/api/signers", "local-wallet"),
        ("/api/tee", "simulation"),
    ] {
        let response = warp::test::request()
            .path(path)
            .header("authorization", auth_header())
            .reply(&routes)
            .await;
        assert_eq!(response.status(), 200, "{path}");
        assert!(String::from_utf8_lossy(response.body()).contains(needle));
    }
}

#[tokio::test]
async fn metrics_absent_reports_503() {
    let dir = tempfile::tempdir().expect("tempdir");
    let routes = routes(test_state(dir.path()).await);

    let response = warp::test::request()
        .path("/api/metrics")
        .header("authorization", auth_header())
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 503);
}

#[tokio::test]
async fn peers_table_served_with_auth() {
    let dir = tempfile::tempdir().expect("tempdir");
    let routes = routes(test_state(dir.path()).await);

    let response = warp::test::request()
        .path("/api/peers")
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 401);

    let response = warp::test::request()
        .path("/api/peers")
        .header("authorization", auth_header())
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 200);
    let body: serde_json::Value = serde_json::from_slice(response.body()).expect("peers json");
    assert_eq!(body["available"], true);
    assert_eq!(body["count"], 1);
    assert_eq!(body["peers"][0]["address"], "10.0.0.9:10333");
    assert_eq!(body["banned"][0]["address"], "203.0.113.7");
}

#[tokio::test]
async fn peers_setban_hands_the_request_to_the_action() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut state = crate::api::AdminState::new_for_testing(
        TEST_TOKEN,
        build_test_sources(dir.path().join("neo_test.toml")).await,
    );
    state.sources.actions.set_peer_ban = Some(Arc::new(|params: crate::state::JsonValue| {
        if params["ip"] != "203.0.113.7" || params["command"] != "remove" {
            return Err("unexpected request".to_string());
        }
        Ok(serde_json::json!({ "banned": [] }))
    }));
    let routes = routes(Arc::new(state));

    let response = warp::test::request()
        .method("POST")
        .path("/api/peers/setban")
        .header("authorization", auth_header())
        .body(r#"{ "ip": "203.0.113.7", "command": "remove" }"#)
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 200);
    let body: serde_json::Value = serde_json::from_slice(response.body()).expect("json body");
    assert_eq!(body["data"]["banned"], serde_json::json!([]));

    // The peer table is not shadowed by the action that lives below it.
    let response = warp::test::request()
        .path("/api/peers")
        .header("authorization", auth_header())
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 200);
}

#[tokio::test]
async fn logs_tail_served_with_auth() {
    let dir = tempfile::tempdir().expect("tempdir");
    let routes = routes(test_state(dir.path()).await);

    let response = warp::test::request().path("/api/logs").reply(&routes).await;
    assert_eq!(response.status(), 401);

    let response = warp::test::request()
        .path("/api/logs")
        .header("authorization", auth_header())
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 200);
    let body: serde_json::Value = serde_json::from_slice(response.body()).expect("logs json");
    assert_eq!(body["path"], "logs/neo-node-test.log");
    assert_eq!(body["entries"][0]["message"], "console test entry");
}

#[tokio::test]
async fn unknown_api_route_returns_404() {
    let dir = tempfile::tempdir().expect("tempdir");
    let routes = routes(test_state(dir.path()).await);

    let response = warp::test::request()
        .path("/api/definitely-not-a-route")
        .header("authorization", auth_header())
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 404);
}

#[test]
fn validate_admin_config_fails_closed() {
    use std::net::IpAddr;

    let remote = "192.168.1.10".parse::<IpAddr>().expect("ip");
    let config = AdminServerConfig {
        bind: remote,
        port: 4934,
        token: None,
        trusted_proxy: None,
    };
    assert!(crate::validate_admin_config(&config).is_err());

    let short_token = AdminServerConfig {
        bind: remote,
        port: 4934,
        token: Some(Zeroizing::new("short".to_string())),
        trusted_proxy: None,
    };
    assert!(crate::validate_admin_config(&short_token).is_err());

    let ok = AdminServerConfig {
        bind: remote,
        port: 4934,
        token: Some(Zeroizing::new(TEST_TOKEN.to_string())),
        trusted_proxy: None,
    };
    assert!(crate::validate_admin_config(&ok).is_ok());

    // A trusted proxy is a single address; an unspecified one would match
    // nobody or everybody depending on the stack, so it is refused.
    let wildcard_proxy = AdminServerConfig {
        trusted_proxy: Some("0.0.0.0".parse().expect("ip")),
        ..ok.clone()
    };
    assert!(crate::validate_admin_config(&wildcard_proxy).is_err());
    let proxied = AdminServerConfig {
        trusted_proxy: Some("127.0.0.1".parse().expect("ip")),
        ..ok.clone()
    };
    assert!(crate::validate_admin_config(&proxied).is_ok());
}

#[tokio::test]
async fn trusted_proxy_isolates_clients_and_refuses_direct_connections() {
    use std::net::SocketAddr;

    let dir = tempfile::tempdir().expect("tempdir");
    let state = Arc::new(crate::api::AdminState {
        auth: Arc::new(
            crate::auth::AdminAuth::new(TEST_TOKEN)
                .with_trusted_proxy("127.0.0.1".parse().expect("ip")),
        ),
        sources: test_sources(dir.path()).await,
    });
    let proxied = routes(state);
    let proxy: SocketAddr = "127.0.0.1:5000".parse().expect("proxy");
    let call = |client: &'static str, token: &'static str| {
        warp::test::request()
            .path("/api/overview")
            // The peer travels as a request extension, exactly as the
            // listener inserts it.
            .extension(proxy)
            .header("x-forwarded-for", client)
            .header("authorization", format!("Bearer {token}"))
    };

    // One client behind the proxy exhausts its grace and lands in backoff.
    for _ in 0..4 {
        call("198.51.100.7", "wrong").reply(&proxied).await;
    }
    let locked = call("198.51.100.7", TEST_TOKEN).reply(&proxied).await;
    assert_eq!(
        locked.status().as_u16(),
        429,
        "a throttled client stays throttled"
    );

    // Another client of the same proxy is keyed separately and gets in.
    let other = call("198.51.100.8", TEST_TOKEN).reply(&proxied).await;
    assert_eq!(other.status().as_u16(), 200, "{other:?}");

    // A forged leftmost hop does not move the attacker to a fresh identity.
    let forged = warp::test::request()
        .path("/api/overview")
        .extension(proxy)
        .header("x-forwarded-for", "198.51.100.9, 198.51.100.7")
        .header("authorization", format!("Bearer {TEST_TOKEN}"))
        .reply(&proxied)
        .await;
    assert_eq!(forged.status().as_u16(), 429, "the proxy's hop decides");

    // Anything that bypasses the proxy is refused before its token is read,
    // and so is a proxy that forgot the header.
    let direct = warp::test::request()
        .path("/api/overview")
        .extension("203.0.113.5:5000".parse::<SocketAddr>().expect("addr"))
        .header("x-forwarded-for", "198.51.100.8")
        .header("authorization", auth_header())
        .reply(&proxied)
        .await;
    assert_eq!(
        direct.status().as_u16(),
        403,
        "a connection that skipped the proxy"
    );
    let silent_proxy = warp::test::request()
        .path("/api/overview")
        .extension(proxy)
        .header("authorization", auth_header())
        .reply(&proxied)
        .await;
    assert_eq!(silent_proxy.status().as_u16(), 403);

    // Without a trusted proxy the header is just another header.
    let plain = routes(test_state(dir.path()).await);
    let spoofed = warp::test::request()
        .path("/api/overview")
        .header("x-forwarded-for", "198.51.100.7")
        .header("authorization", format!("Bearer {TEST_TOKEN}"))
        .reply(&plain)
        .await;
    assert_eq!(spoofed.status().as_u16(), 200);
}

#[tokio::test]
async fn roles_monitoring_ai_agent_backup_and_storage_reports_absent_answer_503() {
    let dir = tempfile::tempdir().expect("tempdir");
    let routes = routes(test_state(dir.path()).await);

    for path in [
        "/api/roles",
        "/api/monitoring",
        "/api/ai-agent",
        "/api/backup",
        "/api/storage",
    ] {
        let response = warp::test::request()
            .path(path)
            .header("authorization", auth_header())
            .reply(&routes)
            .await;
        assert_eq!(response.status(), 503, "{path}");
        let body: serde_json::Value = serde_json::from_slice(response.body()).expect("json body");
        assert!(body["error"].as_str().unwrap().contains("not available"));
    }
}

#[tokio::test]
async fn roles_monitoring_ai_agent_and_backup_reports_served_with_auth() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut state = crate::api::AdminState::new_for_testing(
        TEST_TOKEN,
        build_test_sources(dir.path().join("neo_test.toml")).await,
    );
    state.sources.roles = Some(Arc::new(|| {
        serde_json::json!({
            "roles": {
                "oracle": { "configured": true, "live": true },
                "consensus": { "configured": false, "live": false },
            }
        })
    }));
    state.sources.monitoring = Some(Arc::new(|| {
        serde_json::json!({
            "metrics": { "enabled": true },
            "betterstack": { "enabled": false, "sent_lines": 0 },
        })
    }));
    state.sources.ai_agent = Some(Arc::new(|| {
        serde_json::json!({
            "status": { "enabled": false, "observe_only": true },
            "config": {},
            "audit": { "entries": [] },
        })
    }));
    state.sources.backup = Some(Arc::new(|| {
        serde_json::json!({
            "state": "idle",
            "storage_path": "/var/neo/data",
            "stores": [],
        })
    }));
    let routes = routes(Arc::new(state));

    // Reports require the token.
    let response = warp::test::request()
        .path("/api/roles")
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 401);

    for (path, needle) in [
        ("/api/roles", "\"oracle\""),
        ("/api/monitoring", "betterstack"),
        ("/api/ai-agent", "\"observe_only\":true"),
        ("/api/backup", "\"state\":\"idle\""),
    ] {
        let response = warp::test::request()
            .path(path)
            .header("authorization", auth_header())
            .reply(&routes)
            .await;
        assert_eq!(response.status(), 200, "{path}");
        let text = String::from_utf8_lossy(response.body()).to_string();
        assert!(text.contains(needle), "{path} missing {needle} in {text}");
    }
}

#[tokio::test]
async fn roles_configure_route_is_not_shadowed_by_report() {
    // Same regression class as `/api/signers/configure`: the GET report
    // route must never prefix-match the deeper POST action route.
    let dir = tempfile::tempdir().expect("tempdir");
    let mut state = crate::api::AdminState::new_for_testing(
        TEST_TOKEN,
        build_test_sources(dir.path().join("neo_test.toml")).await,
    );
    state.sources.roles = Some(Arc::new(
        || serde_json::json!({ "roles": { "oracle": { "configured": true } } }),
    ));
    state.sources.actions.configure_role = Some(Arc::new(|params: crate::state::JsonValue| {
        Ok(serde_json::json!({
            "role": params["role"],
            "applied": ["oracle_service.enabled"],
            "restart_required": true,
        }))
    }));
    let routes = routes(Arc::new(state));

    let response = warp::test::request()
        .method("POST")
        .path("/api/roles/configure")
        .header("authorization", auth_header())
        .body("{ \"role\": \"oracle\" }")
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 200);
    let body: serde_json::Value = serde_json::from_slice(response.body()).expect("json body");
    assert_eq!(body["ok"], true);
    assert_eq!(body["data"]["role"], "oracle");

    // The plain report route still answers.
    let response = warp::test::request()
        .path("/api/roles")
        .header("authorization", auth_header())
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 200);
    let body: serde_json::Value = serde_json::from_slice(response.body()).expect("json body");
    assert!(body["roles"]["oracle"]["configured"].as_bool().unwrap());
}

#[tokio::test]
async fn telemetry_configure_and_ai_agent_diagnose_dispatch_actions() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut state = crate::api::AdminState::new_for_testing(
        TEST_TOKEN,
        build_test_sources(dir.path().join("neo_test.toml")).await,
    );
    state.sources.actions.configure_telemetry = Some(Arc::new(|_: crate::state::JsonValue| {
        Ok(serde_json::json!({ "applied": ["telemetry.metrics.port"], "restart_required": true }))
    }));
    state.sources.actions.diagnose_ai_agent = Some(Arc::new(|_: crate::state::JsonValue| {
        Err("diagnostics is disabled on this node".to_string())
    }));
    let routes = routes(Arc::new(state));

    let response = warp::test::request()
        .method("POST")
        .path("/api/telemetry/configure")
        .header("authorization", auth_header())
        .body("{}")
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 200);
    let body: serde_json::Value = serde_json::from_slice(response.body()).expect("json body");
    assert_eq!(body["data"]["applied"][0], "telemetry.metrics.port");

    // An action error (e.g. disabled diagnostics) renders as HTTP 400.
    let response = warp::test::request()
        .method("POST")
        .path("/api/ai-agent/diagnose")
        .header("authorization", auth_header())
        .body("{}")
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 400);
    let body: serde_json::Value = serde_json::from_slice(response.body()).expect("json body");
    assert!(body["error"].as_str().unwrap().contains("disabled"));
}

#[tokio::test]
async fn backup_start_hands_the_target_to_the_action() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut state = crate::api::AdminState::new_for_testing(
        TEST_TOKEN,
        build_test_sources(dir.path().join("neo_test.toml")).await,
    );
    state.sources.actions.start_backup = Some(Arc::new(|params: crate::state::JsonValue| {
        let target = params["target"].as_str().unwrap_or_default();
        if target.is_empty() {
            return Err("target is required".to_string());
        }
        Ok(serde_json::json!({ "state": "running", "target": target }))
    }));
    let routes = routes(Arc::new(state));

    let response = warp::test::request()
        .method("POST")
        .path("/api/backup/start")
        .header("authorization", auth_header())
        .body(r#"{ "target": "/backups/nightly" }"#)
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 200);
    let body: serde_json::Value = serde_json::from_slice(response.body()).expect("json body");
    assert_eq!(body["ok"], true);
    assert_eq!(body["data"]["state"], "running");
    assert_eq!(body["data"]["target"], "/backups/nightly");

    // The report route is not shadowed by the action that lives below it.
    let response = warp::test::request()
        .path("/api/backup")
        .header("authorization", auth_header())
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 503, "no backup source was installed");

    // An action error (here: a refused target) renders as HTTP 400.
    let response = warp::test::request()
        .method("POST")
        .path("/api/backup/start")
        .header("authorization", auth_header())
        .body("{}")
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 400);
    let body: serde_json::Value = serde_json::from_slice(response.body()).expect("json body");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("target is required")
    );
}

#[tokio::test]
async fn storage_measure_dispatches_and_the_report_is_not_shadowed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut state = crate::api::AdminState::new_for_testing(
        TEST_TOKEN,
        build_test_sources(dir.path().join("neo_test.toml")).await,
    );
    state.sources.storage = Some(Arc::new(|| {
        serde_json::json!({
            "state": "done",
            "elapsed_ms": 12,
            "stores": [{
                "name": "Data",
                "path": "/var/neo/Data",
                "disk_bytes": 4096,
                "entries": 2,
                "bytes": 3000,
                "tables": [{ "name": "LedgerContract.Blocks", "prefix": "fcffffff05",
                             "entries": 1, "bytes": 2000 }],
            }],
        })
    }));
    state.sources.actions.measure_storage = Some(Arc::new(|_: crate::state::JsonValue| {
        Ok(serde_json::json!({ "state": "running" }))
    }));
    let routes = routes(Arc::new(state));

    // The action takes no parameters: an empty body starts the scan.
    let response = warp::test::request()
        .method("POST")
        .path("/api/storage/measure")
        .header("authorization", auth_header())
        .body("")
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 200);
    let body: serde_json::Value = serde_json::from_slice(response.body()).expect("json body");
    assert_eq!(body["ok"], true);
    assert_eq!(body["data"]["state"], "running");

    // The report route is not shadowed by the action that lives below it.
    let response = warp::test::request()
        .path("/api/storage")
        .header("authorization", auth_header())
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 200);
    let body: serde_json::Value = serde_json::from_slice(response.body()).expect("json body");
    assert_eq!(body["state"], "done");
    assert_eq!(
        body["stores"][0]["tables"][0]["name"],
        "LedgerContract.Blocks"
    );
}

#[tokio::test]
async fn auth_failures_engage_throttle_with_429() {
    let dir = tempfile::tempdir().expect("tempdir");
    let routes = routes(test_state(dir.path()).await);

    // Three failures stay inside the grace period and answer 401.
    for attempt in 0..3 {
        let response = warp::test::request()
            .path("/api/overview")
            .header("authorization", "Bearer wrong-token")
            .reply(&routes)
            .await;
        assert_eq!(response.status(), 401, "attempt {attempt}");
    }

    // The fourth failure enters the backoff window: 429 plus Retry-After.
    let response = warp::test::request()
        .path("/api/overview")
        .header("authorization", "Bearer wrong-token")
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 429);
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(!retry_after.is_empty(), "429 must carry retry-after");
    let retry_after: u64 = retry_after.parse().expect("numeric retry-after");
    assert!(retry_after >= 1, "retry-after is ceilinged to seconds");

    // While the window is open even the correct token is refused.
    let response = warp::test::request()
        .path("/api/overview")
        .header("authorization", auth_header())
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 429);
}

#[tokio::test]
async fn auth_flood_locks_the_console_globally() {
    let dir = tempfile::tempdir().expect("tempdir");
    let routes = routes(test_state(dir.path()).await);

    // A sustained guessing flood trips the global circuit breaker.
    for _ in 0..60 {
        let response = warp::test::request()
            .path("/api/overview")
            .header("authorization", "Bearer wrong-token")
            .reply(&routes)
            .await;
        assert!(matches!(response.status().as_u16(), 401 | 429));
    }

    // Even the correct token is refused while the global lock holds.
    let response = warp::test::request()
        .path("/api/overview")
        .header("authorization", auth_header())
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 429);
    assert!(response.headers().contains_key("retry-after"));
}

#[tokio::test]
async fn action_and_report_routes_enforce_methods() {
    let dir = tempfile::tempdir().expect("tempdir");
    let routes = routes(test_state(dir.path()).await);

    // Actions are POST-only: a GET with a valid token cannot trigger them.
    for path in [
        "/api/wallet/create",
        "/api/security/rotate-rpc-credentials",
        "/api/roles/configure",
        "/api/ai-agent/diagnose",
        "/api/backup/start",
        "/api/storage/measure",
        "/api/peers/setban",
    ] {
        let response = warp::test::request()
            .path(path)
            .header("authorization", auth_header())
            .reply(&routes)
            .await;
        assert_eq!(response.status(), 405, "GET {path}");
    }

    // Reports are GET-only: POST cannot reach the handlers.
    for path in [
        "/api/overview",
        "/api/keys",
        "/api/roles",
        "/api/ai-agent",
        "/api/backup",
        "/api/storage",
    ] {
        let response = warp::test::request()
            .method("POST")
            .path(path)
            .header("authorization", auth_header())
            .body("{}")
            .reply(&routes)
            .await;
        assert_eq!(response.status(), 405, "POST {path}");
    }
}

#[tokio::test]
async fn oversized_bodies_are_refused_with_413() {
    let dir = tempfile::tempdir().expect("tempdir");
    let routes = routes(test_state(dir.path()).await);

    // Declared over the cap on an action route: rejected with 413 before
    // the action source is ever consulted.
    let oversized = "a".repeat(65 * 1024);
    let response = warp::test::request()
        .method("POST")
        .path("/api/security/rotate-rpc-credentials")
        .header("authorization", auth_header())
        .body(oversized.as_str())
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 413);
    let body: serde_json::Value = serde_json::from_slice(response.body()).expect("json body");
    assert!(body["error"].as_str().unwrap().contains("exceeds"));

    // Same cap on the config PUT route.
    let response = warp::test::request()
        .method("PUT")
        .path("/api/config")
        .header("authorization", auth_header())
        .body(oversized)
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 413);
}

#[tokio::test]
async fn api_responses_carry_security_headers() {
    let dir = tempfile::tempdir().expect("tempdir");
    let routes = routes(test_state(dir.path()).await);

    let response = warp::test::request()
        .path("/api/overview")
        .header("authorization", auth_header())
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 200);
    let headers = response.headers();
    assert_eq!(
        headers.get("x-content-type-options").unwrap(),
        "nosniff",
        "API responses must opt out of content sniffing"
    );
    assert_eq!(
        headers.get("cache-control").unwrap(),
        "no-store",
        "node data must not be cached by intermediaries"
    );
    assert_eq!(
        headers.get("referrer-policy").unwrap(),
        "no-referrer",
        "API responses must not leak the console URL"
    );
    assert_eq!(
        headers.get("x-frame-options").unwrap(),
        "DENY",
        "API responses must not be framed"
    );

    // Unauthenticated responses get the same treatment.
    let response = warp::test::request()
        .path("/api/overview")
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 401);
    assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
}

#[test]
fn ui_never_splices_server_data_into_inline_handlers() {
    // A value spliced into `onclick="...'${esc(x)}'..."` lands inside JS
    // source, where HTML entity escaping does not protect it. Server data
    // must travel in data-* attributes read by delegated listeners instead.
    let mut checked = 0;
    for (index, line) in crate::api::INDEX_HTML.lines().enumerate() {
        for attribute in [
            "onclick=\"",
            "oninput=\"",
            "onchange=\"",
            "onsubmit=\"",
            "onload=\"",
            "onerror=\"",
        ] {
            let Some(start) = line.find(attribute) else {
                continue;
            };
            let value = &line[start + attribute.len()..];
            let value = value.split('"').next().unwrap_or_default();
            assert!(
                !value.contains("${"),
                "line {} interpolates data into an inline handler: {line}",
                index + 1
            );
            checked += 1;
        }
    }
    assert!(
        checked > 0,
        "expected the remaining static handlers to be scanned"
    );

    // The delegated handlers and the data attributes they read are in place.
    for needle in [
        "document.addEventListener('click'",
        "document.addEventListener('input'",
        "document.addEventListener('change'",
        "data-copy=\"",
        "data-cfg-section=\"",
        "data-revert-section=\"",
    ] {
        assert!(
            crate::api::INDEX_HTML.contains(needle),
            "console UI lost `{needle}`"
        );
    }
    assert!(
        crate::api::INDEX_HTML.matches("data-copy=\"").count() >= 12,
        "copyable values must all be wired through data-copy"
    );
}

#[test]
fn ui_links_only_open_http_targets() {
    // Every `href="${...}"` must go through safeUrl so a `javascript:`
    // value stored in the profile cannot run in the console origin.
    let html = crate::api::INDEX_HTML;
    let mut hrefs = 0;
    let mut rest = html;
    while let Some(start) = rest.find("href=\"${") {
        let value = &rest[start + 6..];
        let value = value.split('\"').next().unwrap_or_default();
        assert!(
            value.contains("safeUrl("),
            "dynamic href bypasses safeUrl: {value}"
        );
        hrefs += 1;
        rest = &rest[start + 6..];
    }
    assert!(
        hrefs > 0,
        "expected at least one dynamic link to be scanned"
    );
    assert!(html.contains("p.protocol === 'http:' || p.protocol === 'https:'"));
}

/// Socket-level tests: the tests above drive the routes in-process, these dial
/// the real listener, which is where the client address comes from and where
/// the HTTP/1-only parser, the request-head deadline and the connection cap
/// live.
mod listener {
    use super::*;
    use std::net::SocketAddr;
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    /// Limits short enough to exercise in a test.
    const TEST_LIMITS: crate::api::Limits = crate::api::Limits {
        header_timeout: Duration::from_secs(1),
        max_connections: 2,
        shutdown_grace: Duration::from_secs(1),
    };

    /// A console on an ephemeral loopback port; [`Console::stop`] shuts it down.
    struct Console {
        address: SocketAddr,
        stop: Arc<tokio::sync::Notify>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Console {
        async fn start(state: Arc<crate::api::AdminState>, limits: crate::api::Limits) -> Self {
            let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .expect("bind console");
            let address = listener.local_addr().expect("console address");
            let stop = Arc::new(tokio::sync::Notify::new());
            let signal = Arc::clone(&stop);
            let routes = routes(state);
            let task = tokio::spawn(async move {
                crate::api::serve_http1(
                    listener,
                    routes,
                    async move {
                        signal.notified().await;
                    },
                    limits,
                )
                .await;
            });
            Self {
                address,
                stop,
                task,
            }
        }

        async fn stop(self) {
            self.stop.notify_one();
            tokio::time::timeout(Duration::from_secs(10), self.task)
                .await
                .expect("console stops once asked")
                .expect("console task");
        }
    }

    /// Sends `request` over a fresh connection and reads the reply to its end.
    async fn exchange(address: SocketAddr, request: &[u8]) -> Vec<u8> {
        let mut stream = TcpStream::connect(address).await.expect("connect");
        stream.write_all(request).await.expect("send");
        read_closed(&mut stream).await
    }

    /// Reads until the peer closes the connection. A close taken with data
    /// still unread arrives as a reset on some platforms; it counts the same.
    async fn read_closed(stream: &mut TcpStream) -> Vec<u8> {
        let mut reply = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(read) => reply.extend_from_slice(&chunk[..read]),
            }
        }
        reply
    }

    fn request(path: &str, headers: &str) -> Vec<u8> {
        format!("GET {path} HTTP/1.1\r\nHost: local\r\nConnection: close\r\n{headers}\r\n")
            .into_bytes()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_routes_see_the_peer_of_the_connection_they_arrive_on() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Only the proxy may call the API, and the proxy names its client.
        let state = Arc::new(crate::api::AdminState {
            auth: Arc::new(
                crate::auth::AdminAuth::new(TEST_TOKEN)
                    .with_trusted_proxy(std::net::Ipv4Addr::LOCALHOST.into()),
            ),
            sources: test_sources(dir.path()).await,
        });
        let console = Console::start(state, crate::api::Limits::DEFAULT).await;

        // The connection comes from the proxy's address: accepted, and the
        // client named by the header is the one the token is checked against.
        let proxied = format!(
            "x-forwarded-for: 198.51.100.7\r\nauthorization: {}\r\n",
            auth_header()
        );
        let reply = exchange(console.address, &request("/api/overview", &proxied)).await;
        let reply = String::from_utf8_lossy(&reply);
        assert!(
            reply.starts_with("HTTP/1.1 200"),
            "a request through the proxy is served: {reply}"
        );

        // A caller the listener did not recognise as the proxy would be
        // refused with 403 before the token is read.
        let wrong = "x-forwarded-for: 198.51.100.8\r\nauthorization: Bearer wrong\r\n".to_string();
        let reply = exchange(console.address, &request("/api/overview", &wrong)).await;
        let reply = String::from_utf8_lossy(&reply);
        assert!(
            reply.starts_with("HTTP/1.1 401"),
            "the proxy's client with a wrong token: {reply}"
        );

        // The proxy that forgot to name its client is refused outright.
        let reply = exchange(
            console.address,
            &request(
                "/api/overview",
                &format!("authorization: {}\r\n", auth_header()),
            ),
        )
        .await;
        let reply = String::from_utf8_lossy(&reply);
        assert!(
            reply.starts_with("HTTP/1.1 403"),
            "a proxied request without its client: {reply}"
        );

        console.stop().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stalled_request_head_is_closed_at_the_deadline() {
        let dir = tempfile::tempdir().expect("tempdir");
        let console = Console::start(test_state(dir.path()).await, TEST_LIMITS).await;

        let started = Instant::now();
        let mut stream = TcpStream::connect(console.address).await.expect("connect");
        stream
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: ")
            .await
            .expect("send part of a request head");
        let reply = read_closed(&mut stream).await;
        assert!(
            reply.is_empty(),
            "closed before any route saw it: {:?}",
            String::from_utf8_lossy(&reply)
        );
        assert!(
            started.elapsed() >= TEST_LIMITS.header_timeout,
            "held until the deadline, not closed on arrival ({:?})",
            started.elapsed()
        );

        console.stop().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn connections_over_the_cap_are_closed_without_being_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let console = Console::start(
            test_state(dir.path()).await,
            crate::api::Limits {
                // The stalled connections below must outlast the test.
                header_timeout: Duration::from_secs(60),
                ..TEST_LIMITS
            },
        )
        .await;

        // Two connections stall inside their request head: both slots are
        // taken for as long as they stay open.
        let mut stalled = Vec::new();
        for _ in 0..TEST_LIMITS.max_connections {
            let mut stream = TcpStream::connect(console.address).await.expect("connect");
            stream
                .write_all(b"GET /healthz HTTP/1.1\r\nHost: ")
                .await
                .expect("stall");
            stalled.push(stream);
        }
        tokio::task::yield_now().await;

        // A third one is closed at once instead of waiting for a slot.
        let over = tokio::time::timeout(
            Duration::from_secs(5),
            exchange(console.address, &request("/healthz", "")),
        )
        .await
        .expect("a connection over the cap is not left waiting");
        assert!(over.is_empty(), "closed without a reply: {over:?}");

        // The cap is released when a connection goes away.
        drop(stalled.pop());
        let served = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let reply = exchange(console.address, &request("/healthz", "")).await;
                if !reply.is_empty() {
                    break reply;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("a free slot is used");
        let served = String::from_utf8_lossy(&served);
        assert!(served.starts_with("HTTP/1.1 200"), "{served}");

        console.stop().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_http2_connection_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let console = Console::start(test_state(dir.path()).await, TEST_LIMITS).await;

        // The HTTP/2 connection preface, exactly as a client sends it.
        let reply = exchange(console.address, b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n").await;
        let reply = String::from_utf8_lossy(&reply);
        // The preface is either answered with an HTTP/1 error or met with a
        // close. An HTTP/2-capable listener would answer with a SETTINGS
        // frame, which is neither.
        assert!(
            reply.is_empty() || reply.starts_with("HTTP/1.1 4"),
            "no upgrade, no HTTP/2 frames: {}",
            reply.escape_debug()
        );

        console.stop().await;
    }
}
