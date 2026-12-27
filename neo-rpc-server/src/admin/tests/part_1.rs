#![allow(dead_code, unused_imports)]

use super::super::*;
use super::*;
use crate::admin::api::routes;
use crate::admin::state::{
    AccountInfo, AdminServerConfig, AdminSources, ConfigSource, KeySecurity, KeysReport, LogEntry,
    LogsReport, PeerInfo, SignersReport, TeeReport, WalletInfo,
};
use std::sync::Arc;
use zeroize::Zeroizing;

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
        let response = test_req()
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

    let response = test_req()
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
    let mut state = crate::admin::api::AdminState::new_for_testing(TEST_TOKEN, sources);
    // The rotation action succeeds and echoes the generated credentials.
    state.sources.actions.rotate_rpc_credentials =
        Some(Arc::new(|params: crate::admin::state::JsonValue| {
            Ok(serde_json::json!({ "user": params["echo"], "password": "generated" }))
        }));
    let routes = routes(Arc::new(state));

    let response = test_req()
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
    let response = test_req()
        .method("POST")
        .path("/api/security/rotate-rpc-credentials")
        .header("authorization", auth_header())
        .body("")
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 200);

    // A malformed body is rejected before the action runs.
    let response = test_req()
        .method("POST")
        .path("/api/security/rotate-rpc-credentials")
        .header("authorization", auth_header())
        .body("not-json")
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 400);

    // An action error renders as HTTP 400 with the embedder's message.
    let mut state = crate::admin::api::AdminState::new_for_testing(
        TEST_TOKEN,
        build_test_sources(dir.path().join("neo_test.toml")).await,
    );
    state.sources.actions.rotate_rpc_credentials =
        Some(Arc::new(|_: crate::admin::state::JsonValue| {
            Err("rotation refused: rpc section missing".to_string())
        }));
    let error_routes = crate::admin::api::routes(Arc::new(state));
    let response = test_req()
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
    let mut state = crate::admin::api::AdminState::new_for_testing(
        TEST_TOKEN,
        build_test_sources(dir.path().join("neo_test.toml")).await,
    );
    state.sources.actions.configure_signer_service =
        Some(Arc::new(|_: crate::admin::state::JsonValue| {
            Ok(serde_json::json!({ "provider": "local-nep6", "account": {} }))
        }));
    let routes = routes(Arc::new(state));

    let response = test_req()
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
    let response = test_req()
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

    let response = test_req().path("/").reply(&routes).await;
    assert_eq!(response.status(), 200);
    let body = String::from_utf8_lossy(response.body()).to_string();
    assert!(body.contains("neo-rs"));
    assert!(response.headers().contains_key("content-security-policy"));
    assert!(!body.is_empty());
}

#[tokio::test]
async fn healthz_is_public() {
    let dir = tempfile::tempdir().expect("tempdir");
    let routes = routes(test_state(dir.path()).await);

    let response = test_req().path("/healthz").reply(&routes).await;
    assert_eq!(response.status(), 200);
    assert!(String::from_utf8_lossy(response.body()).contains("\"ok\":true"));
}

#[tokio::test]
async fn api_requires_token() {
    let dir = tempfile::tempdir().expect("tempdir");
    let routes = routes(test_state(dir.path()).await);

    let response = test_req().path("/api/overview").reply(&routes).await;
    assert_eq!(response.status(), 401);

    let response = test_req()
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

    let response = test_req()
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

    let response = test_req()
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

    let response = test_req()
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

    let response = test_req()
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
        let response = test_req()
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

    let response = test_req()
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

    let response = test_req().path("/api/peers").reply(&routes).await;
    assert_eq!(response.status(), 401);

    let response = test_req()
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
    let mut state = crate::admin::api::AdminState::new_for_testing(
        TEST_TOKEN,
        build_test_sources(dir.path().join("neo_test.toml")).await,
    );
    state.sources.actions.set_peer_ban =
        Some(Arc::new(|params: crate::admin::state::JsonValue| {
            if params["ip"] != "203.0.113.7" || params["command"] != "remove" {
                return Err("unexpected request".to_string());
            }
            Ok(serde_json::json!({ "banned": [] }))
        }));
    let routes = routes(Arc::new(state));

    let response = test_req()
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
    let response = test_req()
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

    let response = test_req().path("/api/logs").reply(&routes).await;
    assert_eq!(response.status(), 401);

    let response = test_req()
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

    let response = test_req()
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
    assert!(crate::admin::validate_admin_config(&config).is_err());

    let short_token = AdminServerConfig {
        bind: remote,
        port: 4934,
        token: Some(Zeroizing::new("short".to_string())),
        trusted_proxy: None,
    };
    assert!(crate::admin::validate_admin_config(&short_token).is_err());

    let ok = AdminServerConfig {
        bind: remote,
        port: 4934,
        token: Some(Zeroizing::new(TEST_TOKEN.to_string())),
        trusted_proxy: None,
    };
    assert!(crate::admin::validate_admin_config(&ok).is_ok());
    for (value, expected) in [
        ("a".repeat(16), true),
        ("a".repeat(4096), true),
        ("a".repeat(4097), false),
        (" ".repeat(24), false),
        ("a".repeat(24) + "\n", false),
        ("a".repeat(18) + "\tb", false),
    ] {
        let test = AdminServerConfig {
            token: Some(Zeroizing::new(value)),
            ..ok.clone()
        };
        assert_eq!(crate::admin::validate_admin_config(&test).is_ok(), expected);
    }

    // A trusted proxy is a single address; an unspecified one would match
    // nobody or everybody depending on the stack, so it is refused.
    let wildcard_proxy = AdminServerConfig {
        trusted_proxy: Some("0.0.0.0".parse().expect("ip")),
        ..ok.clone()
    };
    assert!(crate::admin::validate_admin_config(&wildcard_proxy).is_err());
    let proxied = AdminServerConfig {
        trusted_proxy: Some("127.0.0.1".parse().expect("ip")),
        ..ok.clone()
    };
    assert!(crate::admin::validate_admin_config(&proxied).is_ok());
}

#[tokio::test]
async fn trusted_proxy_isolates_clients_and_refuses_direct_connections() {
    use std::net::SocketAddr;

    let dir = tempfile::tempdir().expect("tempdir");
    let state = Arc::new(crate::admin::api::AdminState {
        auth: Arc::new(
            crate::admin::auth::AdminAuth::new(TEST_TOKEN)
                .with_trusted_proxy("127.0.0.1".parse().expect("ip")),
        ),
        sources: test_sources(dir.path()).await,
    });
    let proxied = routes(state);
    let proxy: SocketAddr = "127.0.0.1:5000".parse().expect("proxy");
    let call = |client: &'static str, token: &'static str| {
        test_req()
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
    let forged = test_req()
        .path("/api/overview")
        .extension(proxy)
        .header("x-forwarded-for", "198.51.100.9, 198.51.100.7")
        .header("authorization", format!("Bearer {TEST_TOKEN}"))
        .reply(&proxied)
        .await;
    assert_eq!(forged.status().as_u16(), 429, "the proxy's hop decides");

    // Anything that bypasses the proxy is refused before its token is read,
    // and so is a proxy that forgot the header.
    let direct = test_req()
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
    let silent_proxy = test_req()
        .path("/api/overview")
        .extension(proxy)
        .header("authorization", auth_header())
        .reply(&proxied)
        .await;
    assert_eq!(silent_proxy.status().as_u16(), 403);

    // Without a trusted proxy the header is just another header.
    let plain = routes(test_state(dir.path()).await);
    let spoofed = test_req()
        .path("/api/overview")
        .header("x-forwarded-for", "198.51.100.7")
        .header("authorization", format!("Bearer {TEST_TOKEN}"))
        .reply(&plain)
        .await;
    assert_eq!(spoofed.status().as_u16(), 200);
}
