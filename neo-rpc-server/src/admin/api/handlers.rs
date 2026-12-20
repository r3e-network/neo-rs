//! HTTP route handlers and JSON response formatting.

use super::*;

pub(super) async fn get_overview(state: Arc<AdminState>) -> Response {
    let snapshot = state.sources.snapshot.read().await;
    let now = unix_now();
    let stale = now.saturating_sub(snapshot.updated_at_unix) > SNAPSHOT_STALE_AFTER_SECS;
    let uptime_secs = now.saturating_sub(snapshot.started_at_unix);
    json_ok(json!({
        "snapshot": snapshot,
        "stale": stale,
        "uptime_secs": uptime_secs,
        "server_time_unix": now,
    }))
}

pub(super) async fn get_config(state: Arc<AdminState>) -> Response {
    let path = state.sources.config.path.clone();
    let path_display = path.display().to_string();
    match tokio::task::spawn_blocking(move || config_api::load_config_view(&path)).await {
        Ok(Ok(view)) => json_ok(json!({
            "path": path_display,
            "tree": view.tree,
            "raw_masked": view.raw_masked,
        })),
        Ok(Err(err)) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("config read task failed: {error}"),
        ),
    }
}

pub(super) async fn put_config(state: Arc<AdminState>, request: ConfigPatchRequest) -> Response {
    let path = state.sources.config.path.clone();
    let validator = state.sources.config.validator.clone();
    match tokio::task::spawn_blocking(move || {
        config_api::apply_config_changes(&path, &request.changes, validator.as_ref())
    })
    .await
    {
        Ok(Ok(report)) => json_report(&report),
        Ok(Err(err)) => json_error(StatusCode::BAD_REQUEST, err.to_string()),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("config update task failed: {error}"),
        ),
    }
}

pub(super) async fn get_keys(state: Arc<AdminState>) -> Response {
    let keys = Arc::clone(&state.sources.keys);
    spawn_json_report(move || keys()).await
}

    #[allow(clippy::unused_async)]
    pub(super) async fn get_signers(state: Arc<AdminState>) -> Response {
        json_report(&state.sources.signers)
    }

    #[allow(clippy::unused_async)]
    pub(super) async fn get_tee(state: Arc<AdminState>) -> Response {
        json_report(&state.sources.tee)
    }

/// Pure deterministic security-posture scorecard computed from live node state.
pub(super) fn compute_security_scorecard(
    snapshot: &crate::admin::state::NodeSnapshot,
    signers: &crate::admin::state::SignersReport,
    tee: &crate::admin::state::TeeReport,
) -> serde_json::Value {
    let mut checks = Vec::with_capacity(5);
    let mut total: u32 = 0;

    // 1) Signer isolation (25 pts).
    let (signer_pts, signer_status, signer_hint) = if signers.enabled {
        let lvl = signers.security_level.as_str();
        if matches!(lvl, "hsm" | "hardware" | "host-sealed") {
            (25u32, "ok", None)
        } else {
            (
                15,
                "warn",
                Some("upgrade signer backend from software to HSM or verified TEE"),
            )
        }
    } else if !snapshot.consensus_enabled {
        (20, "ok", None)
    } else {
        (
            0,
            "fail",
            Some("enable unified signer service for consensus validator signing"),
        )
    };
    total += signer_pts;
    checks.push(json!({
        "name": "signer_isolation",
        "score": signer_pts,
        "max_score": 25,
        "status": signer_status,
        "detail": format!("enabled={} level={}", signers.enabled, signers.security_level),
        "hint": signer_hint,
    }));

    // 2) TEE attestation posture (15 pts).
    let (tee_pts, tee_status, tee_hint) = if tee.attestation_verified {
        (15u32, "ok", None)
    } else if !snapshot.consensus_enabled {
        (10, "ok", None)
    } else if tee.mode == "host-sealed" && !tee.allow_simulation {
        (
            10,
            "warn",
            Some("enable hardware SGX/TDX attestation evidence for validators"),
        )
    } else if tee.allow_simulation {
        (
            0,
            "fail",
            Some("disable allow_simulation on production consensus validators"),
        )
    } else {
        (
            5,
            "warn",
            Some("consider TEE-sealed signing keys for validator defense-in-depth"),
        )
    };
    total += tee_pts;
    checks.push(json!({
        "name": "tee_attestation",
        "score": tee_pts,
        "max_score": 15,
        "status": tee_status,
        "detail": format!("mode={} verified={} simulation={}", tee.mode, tee.attestation_verified, tee.allow_simulation),
        "hint": tee_hint,
    }));

    // 3) Storage durability & free space (20 pts).
    let persistent = !snapshot.storage_backend.eq_ignore_ascii_case("memory");
    let (storage_pts, storage_status, storage_hint) = if !persistent {
        (
            0u32,
            "fail",
            Some("switch from ephemeral memory store to mdbx"),
        )
    } else {
        match snapshot.disk_free_gb {
            Some(free) if free < 1.0 => (
                0,
                "fail",
                Some("free disk space immediately or run `neo-node prune-history`"),
            ),
            Some(free) if free < 10.0 => (
                10,
                "warn",
                Some("expand volume or enable cold tier pruning (`NEO_PRUNE_KEEP_BLOCKS`)"),
            ),
            Some(_) => (20, "ok", None),
            None => (15, "ok", None),
        }
    };
    total += storage_pts;
    checks.push(json!({
        "name": "storage_durability",
        "score": storage_pts,
        "max_score": 20,
        "status": storage_status,
        "detail": format!("backend={} disk_free_gb={:?}", snapshot.storage_backend, snapshot.disk_free_gb),
        "hint": storage_hint,
    }));

    // 4) Chain sync & StateRoot lag (20 pts).
    let state_lag = snapshot.state_lag.unwrap_or(0);
    let (sync_pts, sync_status, sync_hint) =
        if !snapshot.is_syncing && snapshot.header_lag <= 2 && state_lag <= 4 {
            (20u32, "ok", None)
        } else if snapshot.header_lag <= 50 && state_lag <= 50 {
            (
                10,
                "warn",
                Some("node is still catching up to tip/state root"),
            )
        } else {
            (
                0,
                "fail",
                Some("chain or StateRoot lag exceeds 50 blocks; check peers and disk I/O"),
            )
        };
    total += sync_pts;
    checks.push(json!({
        "name": "chain_sync_and_state",
        "score": sync_pts,
        "max_score": 20,
        "status": sync_status,
        "detail": format!(
            "syncing={} header_lag={} state_lag={:?}",
            snapshot.is_syncing, snapshot.header_lag, snapshot.state_lag
        ),
        "hint": sync_hint,
    }));

    // 5) P2P peer diversity (20 pts).
    let (peer_pts, peer_status, peer_hint) = if snapshot.peer_count >= 5 {
        (20u32, "ok", None)
    } else if snapshot.peer_count >= 1 {
        (
            10,
            "warn",
            Some("fewer than 5 connected peers; check NAT/firewall and seed reachability"),
        )
    } else {
        (
            0,
            "fail",
            Some("no connected peers; node is isolated from the Neo N3 network"),
        )
    };
    total += peer_pts;
    checks.push(json!({
        "name": "peer_diversity",
        "score": peer_pts,
        "max_score": 20,
        "status": peer_status,
        "detail": format!("peer_count={}", snapshot.peer_count),
        "hint": peer_hint,
    }));

    let grade = match total {
        90..=100 => "A",
        80..=89 => "B",
        70..=79 => "C",
        60..=69 => "D",
        _ => "F",
    };
    json!({
        "score": total,
        "max_score": 100,
        "grade": grade,
        "checks": checks,
    })
}

pub(super) async fn get_security_scorecard(state: Arc<AdminState>) -> Response {
    let snapshot = state.sources.snapshot.read().await;
    let body = compute_security_scorecard(&snapshot, &state.sources.signers, &state.sources.tee);
    json_ok(body)
}

pub(super) async fn get_peers(state: Arc<AdminState>) -> Response {
    match state.sources.peers.as_ref() {
        Some(store) => {
            let table = store.read().await;
            json_ok(json!({
                "available": true,
                "count": table.peers.len(),
                "peers": table.peers,
                "banned": table.banned,
            }))
        }
        None => json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "peer table is not available on this node".to_string(),
        ),
    }
}

pub(super) async fn get_logs(state: Arc<AdminState>) -> Response {
    match state.sources.logs.as_ref() {
        Some(logs) => {
            let logs = Arc::clone(logs);
            spawn_json_report(move || logs()).await
        }
        None => json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "log tail is not available on this node".to_string(),
        ),
    }
}

pub(super) async fn get_metrics(state: Arc<AdminState>) -> Response {
    match state.sources.metrics.as_ref() {
        Some(metrics) => {
            let metrics = Arc::clone(metrics);
            match tokio::task::spawn_blocking(move || metrics()).await {
                Ok(text) => {
                    let mut resp = Response::new(Body::from(text));
                    resp.headers_mut().insert(
                        axum::http::header::CONTENT_TYPE,
                        HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
                    );
                    resp
                }
                Err(error) => json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("metrics collection failed: {error}"),
                ),
            }
        }
        None => json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "metrics collection is not enabled on this node".to_string(),
        ),
    }
}

pub(super) async fn get_roles(state: Arc<AdminState>) -> Response {
    spawn_optional_report(state.sources.roles.as_ref(), "roles report").await
}

pub(super) async fn get_monitoring(state: Arc<AdminState>) -> Response {
    spawn_optional_report(state.sources.monitoring.as_ref(), "monitoring report").await
}

pub(super) async fn get_ai_agent(state: Arc<AdminState>) -> Response {
    spawn_optional_report(state.sources.ai_agent.as_ref(), "AI agent report").await
}

pub(super) async fn get_backup(state: Arc<AdminState>) -> Response {
    spawn_optional_report(state.sources.backup.as_ref(), "storage backup").await
}

pub(super) async fn get_storage(state: Arc<AdminState>) -> Response {
    spawn_optional_report(state.sources.storage.as_ref(), "store sizes").await
}

/// Runs one operator action: an empty body counts as `{}`; the sync closure
/// executes on the blocking pool (NEP-2 scrypt and TOML writes are CPU/IO
/// bound); failures render as HTTP 400 with the embedder's message.
pub(super) async fn dispatch_action(action: Option<AdminAction>, body: bytes::Bytes) -> Response {
    if body.len() > MAX_BODY_BYTES as usize {
        return body_limit_error();
    }
    let Some(action) = action else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "action is not available on this node".to_string(),
        );
    };
    let params: serde_json::Value = if body.is_empty() {
        serde_json::json!({})
    } else {
        match serde_json::from_slice(&body) {
            Ok(params) => params,
            Err(error) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    format!("invalid request body: {error}"),
                );
            }
        }
    };
    let outcome = tokio::task::spawn_blocking(move || action(params)).await;
    match outcome {
        Ok(Ok(data)) => json_ok(json!({ "ok": true, "data": data })),
        Ok(Err(err)) => json_error(StatusCode::BAD_REQUEST, err.clone()),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("action failed: {error}"),
        ),
    }
}

pub(super) fn json_ok(value: serde_json::Value) -> Response {
    (StatusCode::OK, axum::Json(value)).into_response()
}

pub(super) fn json_error(status: StatusCode, message: String) -> Response {
    (status, axum::Json(json!({"error": message}))).into_response()
}

/// Serves one embedder-supplied JSON report on a blocking worker, or 503 when
/// not provided.
async fn spawn_optional_report(source: Option<&JsonSource>, label: &str) -> Response {
    match source {
        Some(source) => {
            let source = Arc::clone(source);
            match tokio::task::spawn_blocking(move || source()).await {
                Ok(value) => json_ok(value),
                Err(error) => json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("report task failed: {error}"),
                ),
            }
        }
        None => json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("{label} is not available on this node"),
        ),
    }
}

async fn spawn_json_report<T, F>(f: F) -> Response
where
    T: serde::Serialize + Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(report) => json_report(&report),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("report task failed: {error}"),
        ),
    }
}

/// Serializes a typed report into a JSON 200 response.
pub(super) fn json_report<T: serde::Serialize>(report: &T) -> Response {
    json_ok(serde_json::to_value(report).unwrap_or_default())
}

#[cfg(test)]
mod scorecard_tests {
    use super::*;
    use crate::admin::state::{NodeSnapshot, SignersReport, TeeReport};

    fn base_snapshot() -> NodeSnapshot {
        NodeSnapshot {
            version: "0.26.0".to_string(),
            network_name: "mainnet".to_string(),
            network_magic: "0x334f454e".to_string(),
            started_at_unix: 1,
            updated_at_unix: 2,
            block_height: 100,
            header_height: 100,
            header_lag: 0,
            peer_lag: 0,
            peer_count: 8,
            mempool_verified: 0,
            mempool_unverified: 0,
            mempool_total: 0,
            is_syncing: false,
            fast_sync: false,
            execution_mode: "auto".to_string(),
            storage_path: Some("/data".to_string()),
            storage_backend: "mdbx".to_string(),
            storage_read_only: false,
            rpc_enabled: true,
            consensus_enabled: true,
            oracle_enabled: false,
            state_service_enabled: true,
            state_local_root_index: Some(100),
            state_validated_root_index: Some(99),
            state_lag: Some(1),
            deferred_relay_count: Some(0),
            privacy_enabled: false,
            tee_enabled: true,
            disk_free_gb: Some(120.0),
            disk_total_gb: Some(500.0),
        }
    }

    #[test]
    fn scorecard_grades_hardened_and_degraded_validators_accurately() {
        let strong_signers = SignersReport {
            enabled: true,
            security_level: "hsm".to_string(),
            ..Default::default()
        };
        let strong_tee = TeeReport {
            available: true,
            mode: "hardware-sgx".to_string(),
            attestation_verified: true,
            ..Default::default()
        };
        let a = compute_security_scorecard(&base_snapshot(), &strong_signers, &strong_tee);
        assert_eq!(a["score"], 100);
        assert_eq!(a["grade"], "A");

        let mut weak_snap = base_snapshot();
        weak_snap.storage_backend = "memory".to_string();
        weak_snap.peer_count = 0;
        weak_snap.header_lag = 100;
        let weak_tee = TeeReport {
            allow_simulation: true,
            ..Default::default()
        };
        let f = compute_security_scorecard(&weak_snap, &SignersReport::default(), &weak_tee);
        assert_eq!(f["score"], 0);
        assert_eq!(f["grade"], "F");
        assert_eq!(f["checks"].as_array().unwrap().len(), 5);
    }
}
