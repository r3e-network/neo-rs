//! Console role and telemetry configuration actions.

use super::*;

fn check_endpoint(text: &JsonValue) -> Result<(), String> {
    use neo_rpc_server::admin::config_api::{SECRET_MASK, display_endpoint};
    if text
        .as_str()
        .is_some_and(|s| !s.trim().is_empty() && display_endpoint(s) != SECRET_MASK)
    {
        Ok(())
    } else {
        Err("use a nonempty service address without a credential, query, fragment or mask".into())
    }
}

/// Disabled dBFT cannot retain a recovery policy, even an explicit false.
pub(super) fn clear_auto_recover(dbft: &mut toml_edit::Table, applied: &mut Vec<String>) {
    if dbft.remove("auto_recover").is_some() {
        applied.push("dbft.auto_recover".into());
    }
}

/// Writes a node-role TOML section from a whitelisted set of fields. Section
/// tables are created when missing, so a card can enable a role the profile
/// never mentioned; every write goes through the validate/backup/atomic
/// replace path and takes effect on the next restart.
pub(super) fn configure_role_action(
    params: JsonValue,
    profile: &Path,
    validator: &ConfigValidator,
    identity: &identity::Identity,
) -> Result<JsonValue, String> {
    let role = required_str(&params, "role")?;
    let original = read_for_change(profile, &params)?;
    let recovery = params.get("auto_recover");
    if recovery.is_some_and(|flag| role != "consensus" || !flag.is_boolean()) {
        return Err("dbft.auto_recover requires a boolean on the consensus service".into());
    }
    let mut document: toml_edit::DocumentMut = original
        .parse()
        .map_err(|_| "failed to parse profile".to_string())?;
    let root = document.as_table_mut();
    let mut applied: Vec<String> = Vec::new();

    match role.as_str() {
        "oracle" => {
            if let Some(nodes) = params.get("nodes") {
                for node in nodes.as_array().ok_or("expected a list of oracle nodes")? {
                    check_endpoint(node)?;
                }
            }
            let oracle = ensure_table(root, "oracle_service")?;
            apply_fields(
                oracle,
                &params,
                &[
                    "enabled",
                    "nodes",
                    "auto_start",
                    "max_task_timeout",
                    "max_oracle_timeout",
                ],
                "oracle_service",
                &mut applied,
            )?;
            if let Some(neofs) = params.get("neofs") {
                if let Some(endpoint) = neofs.get("endpoint") {
                    check_endpoint(endpoint)?;
                    if let Some(current) = load_profile_text(&original)?
                        .oracle_service
                        .and_then(|o| o.neofs)
                        && (current.bearer_token.is_some()
                            || current.bearer_signature.is_some()
                            || current.bearer_signature_key.is_some())
                        && current.endpoint.as_deref() != endpoint.as_str()
                    {
                        return Err(
                            "configure the NeoFS endpoint with its bearer credentials on the host"
                                .into(),
                        );
                    }
                }
                let name = if oracle.contains_key("NeoFS") {
                    "NeoFS"
                } else {
                    "neofs"
                };
                let neofs_table = ensure_table(oracle, name)?;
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
            // Named roles accept exactly one section. Migrate the legacy pair
            // in place when the operator needs dBFT-only settings. Only mirror
            // both sections in legacy profiles that already contain both.
            let dbft = root.contains_key("dbft")
                || params.get("min_sync_peers").is_some()
                || recovery.is_some()
                || params.get("dbft") == Some(&JsonValue::Bool(true));
            if dbft
                && !root.contains_key("dbft")
                && let Some(legacy) = root.remove("consensus")
            {
                root.insert("dbft", legacy);
            }
            if !dbft || root.contains_key("consensus") {
                apply_fields(
                    ensure_table(root, "consensus")?,
                    &params,
                    &["enabled", "auto_start"],
                    "consensus",
                    &mut applied,
                )?;
            }
            if dbft {
                let dbft = ensure_table(root, "dbft")?;
                apply_fields(
                    dbft,
                    &params,
                    &["enabled", "auto_start", "min_sync_peers", "auto_recover"],
                    "dbft",
                    &mut applied,
                )?;
                if params["enabled"] == false && recovery.is_none() {
                    clear_auto_recover(dbft, &mut applied);
                }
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
            apply_fields(
                table,
                &params,
                &[
                    "enabled",
                    "port",
                    "max_connections",
                    "max_batch_size",
                    "max_requests_per_second",
                    "rate_limit_burst",
                    "admission_requests_per_second",
                    "admission_burst",
                ],
                "rpc",
                &mut applied,
            )?;
        }
        "p2p" => {
            let table = ensure_table(root, "p2p")?;
            apply_fields(
                table,
                &params,
                &[
                    "listen_port",
                    "min_desired_connections",
                    "max_connections",
                    "max_connections_per_address",
                    "enable_compression",
                ],
                "p2p",
                &mut applied,
            )?;
        }
        "mempool" => {
            let table = ensure_table(root, "mempool")?;
            apply_fields(
                table,
                &params,
                &[
                    "max_transactions",
                    "max_transactions_per_sender",
                    "rebroadcast_interval_secs",
                ],
                "mempool",
                &mut applied,
            )?;
        }
        "signer_service" => {
            let table = ensure_table(root, "signer_service")?;
            apply_fields(table, &params, &["enabled"], "signer_service", &mut applied)?;
        }
        "ai_agent" => {
            let remove_provider = match params.get("remove_model_provider") {
                None => false,
                Some(JsonValue::Bool(remove)) => *remove,
                Some(_) => return Err("remove_model_provider must be a boolean".into()),
            };
            if remove_provider
                && (!params["revision"].is_string() || params.get("model_provider").is_some())
            {
                return Err("review the current profile before removing a provider. Do not combine removal and edits to that provider".into());
            }
            if let Some(endpoint) = params.pointer("/model_provider/endpoint") {
                check_endpoint(endpoint)?;
            }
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
            if remove_provider {
                let provider = diagnostics
                    .get("model_provider")
                    .and_then(toml_edit::Item::as_table_like)
                    .ok_or("no model provider is configured")?;
                if provider.contains_key("credential_env") {
                    return Err("remove credential-backed model providers on the host".into());
                }
                diagnostics.remove("model_provider");
                applied.push("diagnostics.model_provider".to_string());
            } else if let Some(model) = params.get("model_provider") {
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
                "unknown role '{role}'; allowed: oracle, consensus, state_service, rpc, p2p, mempool, signer_service, ai_agent"
            ));
        }
    }

    if applied.is_empty() {
        return Err("no supported fields were provided for this role".to_string());
    }
    let updated = document.to_string();
    // Re-parse with the node's loader so an invalid write never reaches the
    // profile; persist_document re-validates through the validator as well.
    let config = if let Some(flag) = recovery {
        // Resolve the CLI role and omitted enabled flag just as startup does.
        let config = NodeConfig::parse_deployment(&updated, None, identity.role)
            .map_err(|_| "invalid deployment profile for dbft.auto_recover".to_owned())?;
        if crate::admin::reports::dbft_auto_recover(&config) != flag.as_bool() {
            return Err(
                "dbft.auto_recover requires enabled dBFT with role consensus or candidate".into(),
            );
        }
        config
    } else {
        load_profile_text(&updated)?
    };
    if role == "signer_service" {
        identity.check_signer_toggle(&load_profile_text(&original)?, &config)?;
    }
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
    let original = read_for_change(profile, &params)?;
    let mut document: toml_edit::DocumentMut = original
        .parse()
        .map_err(|_| "failed to parse profile".to_string())?;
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
