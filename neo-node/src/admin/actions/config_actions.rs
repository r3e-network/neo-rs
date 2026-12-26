//! Console role and telemetry configuration actions.

use super::*;

/// Writes a node-role TOML section from a whitelisted set of fields. Section
/// tables are created when missing, so a card can enable a role the profile
/// never mentioned; every write goes through the validate/backup/atomic
/// replace path and takes effect on the next restart.
pub(in super::super) fn configure_role_action(
    params: JsonValue,
    profile: &Path,
    validator: &ConfigValidator,
) -> Result<JsonValue, String> {
    let role = required_str(&params, "role")?;
    let original = read_profile(profile)?;
    let mut document: toml_edit::DocumentMut = original
        .parse()
        .map_err(|err| format!("failed to parse profile: {err}"))?;
    let root = document.as_table_mut();
    let mut applied: Vec<String> = Vec::new();

    match role.as_str() {
        "oracle" => {
            let oracle = ensure_table(root, "oracle_service")?;
            apply_fields(
                oracle,
                &params,
                &["enabled", "nodes"],
                "oracle_service",
                &mut applied,
            )?;
            if let Some(neofs) = params.get("neofs") {
                let oracle = ensure_table(root, "oracle_service")?;
                let neofs_table = ensure_table(oracle, "neofs")?;
                apply_fields(
                    neofs_table,
                    neofs,
                    &["endpoint", "timeout", "auto_sign_bearer"],
                    "oracle_service.neofs",
                    &mut applied,
                )?;
            }
        }
        "consensus" => {
            let consensus = ensure_table(root, "consensus")?;
            apply_fields(
                consensus,
                &params,
                &["enabled", "auto_start"],
                "consensus",
                &mut applied,
            )?;
            // [dbft] wins over [consensus] at boot: mirror the values there
            // whenever the profile carries the section, so the operator's
            // choice cannot be silently overridden by a stale [dbft].
            if root.get("dbft").is_some() {
                let dbft = ensure_table(root, "dbft")?;
                apply_fields(
                    dbft,
                    &params,
                    &["enabled", "auto_start"],
                    "dbft",
                    &mut applied,
                )?;
            }
        }
        "state_service" => {
            let table = ensure_table(root, "state_service")?;
            apply_fields(
                table,
                &params,
                &["enabled", "full_state", "auto_verify"],
                "state_service",
                &mut applied,
            )?;
        }
        "rpc" => {
            let table = ensure_table(root, "rpc")?;
            apply_fields(table, &params, &["enabled"], "rpc", &mut applied)?;
        }
        "signer_service" => {
            let table = ensure_table(root, "signer_service")?;
            apply_fields(table, &params, &["enabled"], "signer_service", &mut applied)?;
        }
        "ai_agent" => {
            // A fresh [diagnostics.model_provider] must carry the fields the
            // section cannot default; partial updates of an existing one are
            // fine.
            if let Some(model) = params.get("model_provider") {
                let provider_exists = root
                    .get("diagnostics")
                    .and_then(toml_edit::Item::as_table)
                    .is_some_and(|table| table.contains_key("model_provider"));
                if !provider_exists {
                    for key in ["kind", "endpoint", "model"] {
                        let present = model
                            .get(key)
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(|value| !value.trim().is_empty());
                        if !present {
                            return Err(format!(
                                "diagnostics.model_provider.{key} is required when creating the model provider"
                            ));
                        }
                    }
                }
            }
            let diagnostics = ensure_table(root, "diagnostics")?;
            apply_fields(
                diagnostics,
                &params,
                &[
                    "enabled",
                    "observe_only",
                    "kill_switch",
                    "audit_enabled",
                    "sampling_interval_ms",
                ],
                "diagnostics",
                &mut applied,
            )?;
            if let Some(model) = params.get("model_provider") {
                let diagnostics = ensure_table(root, "diagnostics")?;
                let creating = !diagnostics.contains_key("model_provider");
                let provider_table = ensure_table(diagnostics, "model_provider")?;
                let has_credential_env = provider_table.contains_key("credential_env");
                let allowed_fields: &[&str] = if has_credential_env {
                    // When `credential_env` is configured on the host, also forbid changing
                    // `endpoint` via web admin so the host Bearer token cannot be redirected
                    // to an attacker-controlled HTTPS server.
                    &["kind", "model"]
                } else {
                    &["kind", "endpoint", "model"]
                };
                apply_fields(
                    provider_table,
                    model,
                    // `credential_env` is a host-level secret boundary: never allow a
                    // web console caller to point the model client at arbitrary host env vars.
                    allowed_fields,
                    "diagnostics.model_provider",
                    &mut applied,
                )?;
                if creating {
                    insert_default_model_limits(provider_table);
                    applied.push("diagnostics.model_provider.limits".to_string());
                }
            }
        }
        _ => {
            return Err(format!(
                "unknown role '{role}'; allowed: oracle, consensus, state_service, rpc, signer_service, ai_agent"
            ));
        }
    }

    if applied.is_empty() {
        return Err("no supported fields were provided for this role".to_string());
    }
    let updated = document.to_string();
    // Re-parse with the node's loader so an invalid write never reaches the
    // profile; persist_document re-validates through the validator as well.
    load_profile_text(&updated)?;
    let report = persist_document(profile, &original, &updated, Some(validator))
        .map_err(|err| err.to_string())?;
    info!(
        target: "neo::admin",
        role = %role,
        "admin console updated a role section"
    );
    Ok(json!({
        "applied": applied,
        "backup": report.backup,
        "restart_required": true,
    }))
}

/// Writes `[telemetry.metrics]` fields into the node profile.
pub(in super::super) fn configure_telemetry_action(
    params: JsonValue,
    profile: &Path,
    validator: &ConfigValidator,
) -> Result<JsonValue, String> {
    let original = read_profile(profile)?;
    let mut document: toml_edit::DocumentMut = original
        .parse()
        .map_err(|err| format!("failed to parse profile: {err}"))?;
    let root = document.as_table_mut();
    let mut applied: Vec<String> = Vec::new();

    if let Some(metrics) = params.get("metrics") {
        let telemetry = ensure_table(root, "telemetry")?;
        let metrics_table = ensure_table(telemetry, "metrics")?;
        // `bind_address` is a host-level network boundary and must be edited on disk.
        apply_fields(
            metrics_table,
            metrics,
            &["enabled", "port"],
            "telemetry.metrics",
            &mut applied,
        )?;
    }
    if applied.is_empty() {
        return Err(
            "no supported telemetry fields were provided; expected a 'metrics' object".to_string(),
        );
    }

    let updated = document.to_string();
    load_profile_text(&updated)?;
    let report = persist_document(profile, &original, &updated, Some(validator))
        .map_err(|err| err.to_string())?;
    info!(target: "neo::admin", "admin console updated the telemetry section");
    Ok(json!({
        "applied": applied,
        "backup": report.backup,
        "restart_required": true,
    }))
}
