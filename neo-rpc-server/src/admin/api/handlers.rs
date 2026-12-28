//! HTTP route handlers and JSON response formatting.

use super::*;

/// Use the node clock. A sample at the age threshold is still valid this second.
pub(super) fn snapshot_fresh_for_secs(sampled: u64, now: u64) -> u64 {
    if sampled == 0 || sampled > now {
        return 0;
    }
    (SNAPSHOT_STALE_AFTER_SECS + 1).saturating_sub(now - sampled)
}

pub(super) fn snapshot_is_stale(sampled: u64, now: u64) -> bool {
    snapshot_fresh_for_secs(sampled, now) == 0
}

pub(super) async fn get_overview(state: Arc<AdminState>) -> Response {
    let (snapshot, progress) = state.sources.snapshot.read_with_progress().await;
    let now = unix_now();
    let fresh_for_secs = snapshot_fresh_for_secs(snapshot.updated_at_unix, now);
    let actions = &state.sources.actions;
    let uptime_secs = now.saturating_sub(snapshot.started_at_unix);
    let vm_simulation = actions
        .mempool
        .as_ref()
        .is_some_and(|p| p.simulation_limit > 0);
    let mut overview = json!({
        "snapshot": snapshot,
        "role": state.sources.snapshot.role,
        "explorer_port": state.sources.snapshot.explorer_port,
        "capabilities":{
            "profile":!state.sources.config.path.as_os_str().is_empty(),
            "wallet":actions.create_wallet.is_some() && actions.open_wallet.is_some(),
            "attach":actions.attach_node_wallet.is_some(),
            "signers":actions.configure_signer_service.is_some(),
            "rotate":actions.rotate_rpc_credentials.is_some(),
            "sign":actions.transaction_signing.is_some(),
            "council":state.is_council() && actions.council.is_some(),
            "vm_simulation":vm_simulation,
            "council_inspection":state.is_council() && vm_simulation,
            "diagnostics":state.sources.ai_agent.is_some(),
            "transaction_advisor":actions.mempool.as_ref().is_some_and(|pool|pool.advisor.is_some()),
            "ban":actions.set_peer_ban.is_some(),
            "metrics":state.sources.metrics.is_some(),
            "logs":state.sources.logs.is_some(),
        },
        "stale": fresh_for_secs == 0,
        "fresh_for_secs": fresh_for_secs,
        "uptime_secs": uptime_secs,
        "server_time_unix": now,
    });
    if let Some(progress) = progress {
        overview["snapshot"]["sync_progress"] = progress;
    }
    json_ok(overview)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TimeRange {
    hours: u32,
}

pub(super) fn history(state: &AdminState, range: TimeRange) -> Response {
    let Some((bucket, samples)) = state.sources.snapshot.series(range.hours, unix_now()) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "hours must be 1, 6, 24 or 168".to_owned(),
        );
    };
    json_ok(json!({"bucket_seconds":bucket, "samples":samples}))
}

pub(super) async fn get_config(state: Arc<AdminState>) -> Response {
    let path = state.sources.config.path.clone();
    let path_display = path.display().to_string();
    match tokio::task::spawn_blocking(move || config_api::load_config_view(&path)).await {
        Ok(Ok(view)) => json_ok(json!({
            "configured": true,
            "revision":view.revision,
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

pub(super) async fn put_config(
    state: Arc<AdminState>,
    request: ConfigPatchRequest,
    preview: bool,
) -> Response {
    let path = state.sources.config.path.clone();
    let validator = state.sources.config.validator.clone();
    match tokio::task::spawn_blocking(move || {
        config_api::edit_config(
            &path,
            &request.changes,
            validator.as_ref(),
            request.revision.as_deref(),
            preview,
        )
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
    now: u64,
) -> serde_json::Value {
    let stale = snapshot_is_stale(snapshot.updated_at_unix, now);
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
    // Local and validated roots can agree while both trail the persisted tip.
    let tip_lag = snapshot
        .state_local_root_index
        .filter(|_| snapshot.state_service_enabled)
        .and_then(|index| snapshot.block_height.checked_sub(index));
    let state_lag = snapshot.state_lag.max(tip_lag);
    let state_unknown = snapshot.state_service_enabled
        && (tip_lag.is_none()
            || snapshot.state_lag.is_none()
            || snapshot.state_validated_root_index.is_none());
    let (sync_pts, sync_status, sync_hint) = if stale {
        (0u32, "warn", Some("waiting for a fresh sync sample"))
    } else if snapshot.header_lag > 50 || state_lag.is_some_and(|lag| lag > 50) {
        (
            0,
            "fail",
            Some("chain or StateRoot lag exceeds 50 blocks; check peers and disk I/O"),
        )
    } else if state_unknown {
        (
            10,
            "warn",
            Some("waiting for consistent local and validated StateService roots"),
        )
    } else if snapshot.peer_count == 0 {
        (
            10,
            "warn",
            Some("no peers available to confirm chain progress"),
        )
    } else if !snapshot.is_syncing
        && !snapshot.fast_sync
        && snapshot.peer_lag == 0
        && snapshot.header_lag <= 2
        && state_lag.is_none_or(|lag| lag <= 4)
    {
        (20, "ok", None)
    } else {
        (
            10,
            "warn",
            Some("node is still catching up to tip/state root"),
        )
    };
    total += sync_pts;
    checks.push(json!({
        "name": "chain_sync_and_state",
        "score": sync_pts,
        "max_score": 20,
        "status": sync_status,
        "detail": format!(
            "syncing={} header_lag={} state_lag={:?} state_tip_lag={tip_lag:?}",
            snapshot.is_syncing, snapshot.header_lag, snapshot.state_lag
        ),
        "hint": sync_hint,
    }));

    // 5) P2P peer diversity (20 pts).
    let (peer_pts, peer_status, peer_hint) = if stale {
        (0u32, "warn", Some("waiting for a fresh peer sample"))
    } else if snapshot.peer_count >= 5 {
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
    let body = compute_security_scorecard(
        &snapshot,
        &state.sources.signers,
        &state.sources.tee,
        unix_now(),
    );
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

pub(super) async fn get_integrations(source: Option<JsonSource>) -> Response {
    spawn_optional_report(source.as_ref(), "system integration report").await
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
            version: "1.0.0".to_string(),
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

    #[tokio::test]
    async fn snapshot_keeps_inverted_indices_but_has_no_lag() {
        use crate::admin::state::{DynamicStatus, NodeSnapshotStore};
        let store = NodeSnapshotStore::new(base_snapshot());
        for (local, validated, lag) in [(97, 99, None), (100, 100, Some(0)), (100, 98, Some(2))] {
            store
                .update_dynamic(DynamicStatus {
                    block_height: 100,
                    header_height: 100,
                    state_local_root_index: Some(local),
                    state_validated_root_index: Some(validated),
                    ..Default::default()
                })
                .await;
            let sample = store.read().await;
            assert_eq!(sample.state_local_root_index, Some(local));
            assert_eq!(sample.state_validated_root_index, Some(validated));
            assert_eq!(sample.state_lag, lag);
        }
    }

    #[test]
    fn scorecard_does_not_credit_stale_or_missing_sync_evidence() {
        let mut snapshot = base_snapshot();
        let score = |sample: &NodeSnapshot| {
            compute_security_scorecard(
                sample,
                &SignersReport::default(),
                &TeeReport::default(),
                100,
            )
        };
        let expired = score(&snapshot);
        snapshot.updated_at_unix = 100;
        snapshot.state_lag = None;
        snapshot.state_validated_root_index = None;
        let missing = score(&snapshot);
        assert_ne!(expired["checks"][3]["status"], "ok");
        assert_ne!(expired["checks"][4]["status"], "ok");
        assert_ne!(missing["checks"][3]["status"], "ok");
        snapshot.state_service_enabled = false;
        assert_eq!(score(&snapshot)["checks"][3]["score"], 20);
    }

    #[tokio::test]
    async fn scorecard_uses_sample_start_and_both_state_root_gaps() {
        use crate::admin::state::{DynamicStatus, NodeSnapshotStore};
        let store = NodeSnapshotStore::new(base_snapshot());
        let score = |snapshot: &NodeSnapshot| {
            compute_security_scorecard(
                snapshot,
                &SignersReport::default(),
                &TeeReport::default(),
                100,
            )
        };
        for (sampled, remaining) in [(0, 0), (89, 0), (90, 1), (100, 11), (101, 0)] {
            let stale = remaining == 0;
            let mut snapshot = base_snapshot();
            snapshot.updated_at_unix = sampled;
            assert_eq!(snapshot_fresh_for_secs(sampled, 100), remaining);
            assert_eq!(snapshot_is_stale(sampled, 100), stale);
            assert_eq!(score(&snapshot)["checks"][3]["status"] == "ok", !stale);
        }
        for (gap, expected) in [(0, 20), (4, 20), (5, 10), (50, 10), (51, 0), (1000, 0)] {
            for local in [1000, 1000 - gap] {
                store
                    .update_dynamic_at(
                        DynamicStatus {
                            block_height: 1000,
                            header_height: 1000,
                            peer_count: 8,
                            state_local_root_index: Some(local),
                            state_validated_root_index: Some(1000 - gap),
                            ..Default::default()
                        },
                        90,
                    )
                    .await;
                let snapshot = store.read().await;
                assert_eq!(snapshot.updated_at_unix, 90);
                assert_eq!(score(&snapshot)["checks"][3]["score"], expected);
            }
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
        let a = compute_security_scorecard(&base_snapshot(), &strong_signers, &strong_tee, 2);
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
        let f = compute_security_scorecard(&weak_snap, &SignersReport::default(), &weak_tee, 2);
        assert_eq!(f["score"], 0);
        assert_eq!(f["grade"], "F");
        assert_eq!(f["checks"].as_array().unwrap().len(), 5);
    }
}
