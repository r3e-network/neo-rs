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
    peers
        .update(vec![PeerInfo {
            address: "10.0.0.9:10333".to_string(),
            listen_port: 10333,
            version: 3,
            services: 1,
            last_block_index: 42,
            last_seen_unix: 1,
        }])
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
    }
}

fn auth_header() -> String {
    format!("Bearer {TEST_TOKEN}")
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
    assert_eq!(body["snapshot"]["version"], "0.22.0");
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
    };
    assert!(crate::validate_admin_config(&config).is_err());

    let short_token = AdminServerConfig {
        bind: remote,
        port: 4934,
        token: Some(Zeroizing::new("short".to_string())),
    };
    assert!(crate::validate_admin_config(&short_token).is_err());

    let ok = AdminServerConfig {
        bind: remote,
        port: 4934,
        token: Some(Zeroizing::new(TEST_TOKEN.to_string())),
    };
    assert!(crate::validate_admin_config(&ok).is_ok());
}
