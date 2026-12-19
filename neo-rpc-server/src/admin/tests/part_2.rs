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
        let response = test_req()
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
    let mut state = crate::admin::api::AdminState::new_for_testing(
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
    let response = test_req().path("/api/roles").reply(&routes).await;
    assert_eq!(response.status(), 401);

    for (path, needle) in [
        ("/api/roles", "\"oracle\""),
        ("/api/monitoring", "betterstack"),
        ("/api/ai-agent", "\"observe_only\":true"),
        ("/api/backup", "\"state\":\"idle\""),
    ] {
        let response = test_req()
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
    let mut state = crate::admin::api::AdminState::new_for_testing(
        TEST_TOKEN,
        build_test_sources(dir.path().join("neo_test.toml")).await,
    );
    state.sources.roles = Some(Arc::new(
        || serde_json::json!({ "roles": { "oracle": { "configured": true } } }),
    ));
    state.sources.actions.configure_role =
        Some(Arc::new(|params: crate::admin::state::JsonValue| {
            Ok(serde_json::json!({
                "role": params["role"],
                "applied": ["oracle_service.enabled"],
                "restart_required": true,
            }))
        }));
    let routes = routes(Arc::new(state));

    let response = test_req()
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
    let response = test_req()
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
    let mut state = crate::admin::api::AdminState::new_for_testing(
        TEST_TOKEN,
        build_test_sources(dir.path().join("neo_test.toml")).await,
    );
    state.sources.actions.configure_telemetry = Some(Arc::new(
        |_: crate::admin::state::JsonValue| {
            Ok(
                serde_json::json!({ "applied": ["telemetry.metrics.port"], "restart_required": true }),
            )
        },
    ));
    state.sources.actions.diagnose_ai_agent =
        Some(Arc::new(|_: crate::admin::state::JsonValue| {
            Err("diagnostics is disabled on this node".to_string())
        }));
    let routes = routes(Arc::new(state));

    let response = test_req()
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
    let response = test_req()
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
    let mut state = crate::admin::api::AdminState::new_for_testing(
        TEST_TOKEN,
        build_test_sources(dir.path().join("neo_test.toml")).await,
    );
    state.sources.actions.start_backup =
        Some(Arc::new(|params: crate::admin::state::JsonValue| {
            let target = params["target"].as_str().unwrap_or_default();
            if target.is_empty() {
                return Err("target is required".to_string());
            }
            Ok(serde_json::json!({ "state": "running", "target": target }))
        }));
    let routes = routes(Arc::new(state));

    let response = test_req()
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
    let response = test_req()
        .path("/api/backup")
        .header("authorization", auth_header())
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 503, "no backup source was installed");

    // An action error (here: a refused target) renders as HTTP 400.
    let response = test_req()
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
    let mut state = crate::admin::api::AdminState::new_for_testing(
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
    state.sources.actions.measure_storage = Some(Arc::new(|_: crate::admin::state::JsonValue| {
        Ok(serde_json::json!({ "state": "running" }))
    }));
    let routes = routes(Arc::new(state));

    // The action takes no parameters: an empty body starts the scan.
    let response = test_req()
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
    let response = test_req()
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
        let response = test_req()
            .path("/api/overview")
            .header("authorization", "Bearer wrong-token")
            .reply(&routes)
            .await;
        assert_eq!(response.status(), 401, "attempt {attempt}");
    }

    // The fourth failure enters the backoff window: 429 plus Retry-After.
    let response = test_req()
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
    let response = test_req()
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
        let response = test_req()
            .path("/api/overview")
            .header("authorization", "Bearer wrong-token")
            .reply(&routes)
            .await;
        assert!(matches!(response.status().as_u16(), 401 | 429));
    }

    // Even the correct token is refused while the global lock holds.
    let response = test_req()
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
        let response = test_req()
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
        let response = test_req()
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
    let response = test_req()
        .method("POST")
        .path("/api/security/rotate-rpc-credentials")
        .header("authorization", auth_header())
        .body(oversized.clone())
        .reply(&routes)
        .await;
    assert_eq!(response.status(), 413);
    let body: serde_json::Value = serde_json::from_slice(response.body()).expect("json body");
    assert!(body["error"].as_str().unwrap().contains("exceeds"));

    // Same cap on the config PUT route.
    let response = test_req()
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

    let response = test_req()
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
    let response = test_req().path("/api/overview").reply(&routes).await;
    assert_eq!(response.status(), 401);
    assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
}

#[test]
fn ui_never_splices_server_data_into_inline_handlers() {
    // A value spliced into `onclick="...'${esc(x)}'..."` lands inside JS
    // source, where HTML entity escaping does not protect it. Server data
    // must travel in data-* attributes read by delegated listeners instead.
    let mut checked = 0;
    for (index, line) in crate::admin::api::INDEX_HTML.lines().enumerate() {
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
            crate::admin::api::INDEX_HTML.contains(needle),
            "console UI lost `{needle}`"
        );
    }
    assert!(
        crate::admin::api::INDEX_HTML
            .matches("data-copy=\"")
            .count()
            >= 12,
        "copyable values must all be wired through data-copy"
    );
}

#[test]
fn ui_links_only_open_http_targets() {
    // Every `href="${...}"` must go through safeUrl so a `javascript:`
    // value stored in the profile cannot run in the console origin.
    let html = crate::admin::api::INDEX_HTML;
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

#[tokio::test]
async fn security_scorecard_requires_auth_and_returns_headers_and_grade() {
    let dir = tempfile::tempdir().expect("tempdir");
    let routes = routes(test_state(dir.path()).await);

    let unauth = test_req()
        .path("/api/security/scorecard")
        .reply(&routes)
        .await;
    assert_eq!(unauth.status(), 401);
    assert_eq!(unauth.headers().get("cache-control").unwrap(), "no-store");

    let ok = test_req()
        .path("/api/security/scorecard")
        .header("authorization", auth_header())
        .reply(&routes)
        .await;
    assert_eq!(ok.status(), 200);
    assert_eq!(
        ok.headers().get("x-content-type-options").unwrap(),
        "nosniff"
    );
    assert_eq!(ok.headers().get("cache-control").unwrap(), "no-store");
    assert_eq!(ok.headers().get("x-frame-options").unwrap(), "DENY");
    let body: serde_json::Value = serde_json::from_slice(ok.body()).expect("json body");
    let score = body["score"].as_u64().expect("score");
    let max_score = body["max_score"].as_u64().expect("max_score");
    assert_eq!(max_score, 100);
    assert!(score <= max_score);
    assert!(matches!(
        body["grade"].as_str(),
        Some("A" | "B" | "C" | "D" | "F")
    ));
    assert_eq!(body["checks"].as_array().expect("checks").len(), 5);
}
