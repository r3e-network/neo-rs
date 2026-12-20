//! Read-only admin console report sources (keys, logs, signers, TEE, roles, monitoring, AI agent).

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;

use neo_rpc_server::admin::{
    AccountInfo, JsonSource, JsonValue, KeySecurity, KeysReport, KeysSource, LogEntry, LogsReport,
    LogsSource, PrincipalInfo, SignerProviderInfo, SignersReport, TeeReport, WalletInfo,
};
use serde_json::json;

use super::AdminNodeFacts;
use super::profile::load_profile;
#[cfg(feature = "ai-diagnostics")]
use crate::ai_agent::AiAgentRuntime;
use crate::config::{NodeConfig, SignerProviderKind};
use crate::keystore::signing_provider::NodeSignerRuntime;
use crate::keystore::wallet_provider::NodeWalletProvider;
use crate::sync::backup::network_name;
use neo_wallets::WalletProvider;

/// Account listing cap: the console never enumerates unbounded account sets.
pub(super) const ACCOUNT_LISTING_CAP: usize = 50;

/// Log tail read budget: the console never pulls the whole log into memory.
const LOG_TAIL_BYTES: u64 = 256 * 1024;

/// Log tail entry cap.
const LOG_TAIL_ENTRIES: usize = 400;

/// Diagnostics audit trail read budget: the console never pulls the whole
/// durable JSONL audit log into memory.
#[cfg(feature = "ai-diagnostics")]
const AUDIT_TAIL_BYTES: u64 = 256 * 1024;

/// Diagnostics audit trail entry cap.
#[cfg(feature = "ai-diagnostics")]
pub(super) const AUDIT_TAIL_ENTRIES: usize = 200;

/// Reads up to the last `max_bytes` of `path` and returns at most `max_entries`
/// complete trailing lines along with whether earlier lines were omitted.
fn read_bounded_tail(
    path: &str,
    max_bytes: u64,
    max_entries: usize,
) -> Option<(Vec<String>, bool)> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().map_or(0, |meta| meta.len());
    let start = len.saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.take(max_bytes).read_to_end(&mut bytes).ok()?;

    // Drop the first partial line when the window starts mid-line (and before
    // lossy UTF-8 conversion so a split code point on the boundary only affects
    // that discarded prefix).
    let tail_bytes = if start > 0 {
        match bytes.iter().position(|&b| b == b'\n') {
            Some(pos) => &bytes[pos + 1..],
            None => &[],
        }
    } else {
        &bytes[..]
    };
    let text = String::from_utf8_lossy(tail_bytes);
    let lines: Vec<&str> = text.lines().collect();
    let skipped_by_cap = lines.len().saturating_sub(max_entries);
    let kept = lines[skipped_by_cap..]
        .iter()
        .map(|line| (*line).to_string())
        .collect();
    Some((kept, start > 0 || skipped_by_cap > 0))
}

/// Live read-only key metadata: wallet kind, path, and public account info.
/// Private key material never crosses this boundary.
pub(super) fn keys_source(
    wallet_provider: Option<Arc<NodeWalletProvider>>,
    facts: &AdminNodeFacts,
) -> KeysSource {
    let provider = wallet_provider;
    let kind = facts.wallet_backend().to_string();
    let security_level = facts.security_level().to_string();
    let notes = facts.key_security_notes();
    Arc::new(move || {
        let wallet = provider.as_ref().and_then(|provider| provider.get_wallet());
        let wallet = wallet.map(|wallet| {
            let (accounts, account_count) = wallet.get_accounts_bounded(ACCOUNT_LISTING_CAP);
            WalletInfo {
                kind: kind.clone(),
                name: wallet.name().to_string(),
                path: wallet.path().map(str::to_string),
                account_count,
                accounts: accounts
                    .into_iter()
                    .map(|account| AccountInfo {
                        address: account.address(),
                        label: account.label().map(str::to_string),
                        is_default: account.is_default(),
                        is_locked: account.is_locked(),
                        has_key: account.has_key(),
                    })
                    .collect(),
            }
        });
        KeysReport {
            wallet,
            key_security: KeySecurity {
                security_level: security_level.clone(),
                notes: notes.clone(),
            },
        }
    })
}

/// Log tail source: the file the log sink was opened on, read again for a
/// bounded tail on every request. `None` while the node writes no file log. A
/// missing or unreadable file surfaces as an empty report, never as a
/// fabricated one.
pub(super) fn logs_source() -> Option<LogsSource> {
    // The path the sink was opened on, not one worked out from the profile:
    // the default name carries the date the node started.
    let path = crate::ops::logging::log_file()?.display().to_string();
    Some(Arc::new(move || read_log_tail(&path)))
}

/// Reads the last `LOG_TAIL_BYTES` bytes of the log file and parses every
/// complete line. JSON-formatted entries yield structured fields; other
/// formats surface the raw line as the message.
fn read_log_tail(path: &str) -> LogsReport {
    let Some((lines, truncated)) = read_bounded_tail(path, LOG_TAIL_BYTES, LOG_TAIL_ENTRIES) else {
        return LogsReport {
            path: None,
            entries: Vec::new(),
            truncated: false,
        };
    };
    let entries: Vec<LogEntry> = lines.iter().map(|line| parse_log_line(line)).collect();
    LogsReport {
        path: Some(path.to_string()),
        entries,
        truncated,
    }
}

/// One log line: structured when it parses as the crate's JSON log format,
/// raw otherwise.
fn parse_log_line(line: &str) -> LogEntry {
    let trimmed = line.trim();
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
        let timestamp = value
            .get("timestamp")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        let level = value
            .get("level")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        let target = value
            .get("target")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        let message = format_log_fields(&value);
        if !level.is_empty() {
            return LogEntry {
                timestamp,
                level,
                target,
                message,
            };
        }
    }
    LogEntry {
        timestamp: None,
        level: String::new(),
        target: String::new(),
        message: trimmed.to_string(),
    }
}

pub(super) fn signers_report(
    node_config: &NodeConfig,
    signer_runtime: Option<&NodeSignerRuntime>,
    facts: &AdminNodeFacts,
) -> SignersReport {
    let (enabled, default_provider, policy_version, request_timeout_ms) = match signer_runtime {
        Some(runtime) => (
            true,
            runtime.default_provider().to_string(),
            runtime.policy_version().to_string(),
            runtime.request_timeout().as_millis() as u64,
        ),
        None => (false, "none".to_string(), "none".to_string(), 0),
    };

    let section = node_config.signer_service.as_ref();
    let required_purposes = section.map_or_default(|section| {
        section
            .required_purposes
            .iter()
            .map(|purpose| format!("{purpose:?}"))
            .collect()
    });
    let providers = section.map_or_default(|section| {
        section
            .providers
            .iter()
            .map(|provider| SignerProviderInfo {
                name: provider.id.clone(),
                kind: provider_kind_label(provider.kind).to_string(),
                endpoint: provider.endpoint.clone(),
            })
            .collect()
    });

    SignersReport {
        enabled,
        default_provider,
        policy_version,
        request_timeout_ms,
        security_level: facts.security_level().to_string(),
        backend: facts.wallet_backend().to_string(),
        required_purposes,
        providers,
        principals: vec![
            PrincipalInfo {
                name: "neo-rpc-wallet".to_string(),
                scope: "sign:transaction".to_string(),
                enabled: node_config.rpc.enabled,
            },
            PrincipalInfo {
                name: "neo-state-service".to_string(),
                scope: "sign:state-root".to_string(),
                enabled: facts.state_service_enabled,
            },
            PrincipalInfo {
                name: "neo-oracle-service".to_string(),
                scope: "sign:oracle-response".to_string(),
                enabled: facts.oracle_enabled,
            },
            PrincipalInfo {
                name: "neo-consensus-service".to_string(),
                scope: "sign:consensus".to_string(),
                enabled: facts.consensus_enabled,
            },
        ],
    }
}

fn provider_kind_label(kind: SignerProviderKind) -> &'static str {
    match kind {
        SignerProviderKind::Nep6 => "local-nep6",
        SignerProviderKind::Hsm => "local-hsm",
        SignerProviderKind::Tpm2Cng => "local-tpm2-cng",
        SignerProviderKind::HostSealedTee => "local-host-sealed-tee",
        SignerProviderKind::HardwareTee => "local-hardware-tee",
        SignerProviderKind::Remote => "mtls-remote",
        SignerProviderKind::RemoteTee => "mtls-remote-tee",
        SignerProviderKind::RemoteTss => "mtls-remote-tss",
    }
}

pub(super) fn tee_report(node_config: &NodeConfig, facts: &AdminNodeFacts) -> TeeReport {
    let privacy = node_config.privacy.as_ref();
    // `hardware-sgx` and a verified attestation are reported only for an enclave
    // that actually verified SGX evidence; a simulated or debug enclave, or a
    // build without `tee-sgx`, seals on the host.
    let mode = if facts.tee_hardware_attested {
        match facts.tee_backend_name {
            Some("intel-tdx") => "hardware-tdx",
            Some("amd-sev-snp") => "hardware-sev-snp",
            Some("aws-nitro") => "hardware-nitro",
            Some("azure-confidential") => "hardware-azure-cvm",
            Some("gcp-confidential") => "hardware-gcp-cvm",
            Some("arm-cca") => "hardware-arm-cca",
            _ => "hardware-sgx",
        }
    } else if facts.tee_backend_name == Some("software") && facts.tee_runtime_active {
        "software"
    } else if facts.tee_runtime_active {
        "host-sealed"
    } else {
        "disabled"
    };

    let mut notes = Vec::new();
    if cfg!(feature = "tee") && !facts.tee_runtime_active {
        notes.push(
            "TEE support is compiled in but no runtime was initialized on this boot.".to_string(),
        );
    }
    if !cfg!(feature = "tee") {
        notes.push(
            "Build with --features tee (or tee-sgx for SGX hardware) to enable TEE.".to_string(),
        );
    }
    if facts.tee_runtime_active && !facts.tee_hardware_attested {
        notes.push(
            "The TEE runtime is simulated or a debug enclave: no SGX evidence was \
             verified, so keys are host-sealed."
                .to_string(),
        );
    }
    if facts.tee_wallet_enabled {
        notes.push(
            "Signing keys are sealed by the TEE wallet adapter; per-request fresh \
             attestation requires the SGX quote sidecar (docs/tee-sgx-quote-service.md)."
                .to_string(),
        );
    }

    TeeReport {
        available: cfg!(feature = "tee"),
        mode: mode.to_string(),
        privacy_enabled: privacy.is_some_and(|privacy| privacy.enabled),
        encryption_mode: privacy.map_or_default(|privacy| privacy.encryption_mode.clone()),
        allow_simulation: crate::env::flag("NEO_TEE_ALLOW_SIMULATION", false),
        attestation_verified: facts.tee_hardware_attested,
        wallet_sealed: facts.tee_wallet_enabled,
        notes,
    }
}

/// Roles report source: one card per node role with the profile section
/// values plus the startup facts of what is actually running. The profile is
/// re-parsed on every request, so a saved-but-not-yet-restarted change shows
/// up as config drift rather than being hidden.
pub(super) fn roles_source(profile: &Path, network: u32, facts: AdminNodeFacts) -> JsonSource {
    let profile = profile.to_path_buf();
    let network = network_name(network).to_string();
    Arc::new(move || match load_profile(&profile) {
        Ok(config) => roles_report(&config, &network, facts),
        Err(message) => json!({ "error": message }),
    })
}

pub(super) fn roles_report(config: &NodeConfig, network: &str, facts: AdminNodeFacts) -> JsonValue {
    let oracle = config.oracle_service.clone().unwrap_or_default();
    let neofs = oracle.neofs.clone().unwrap_or_default();
    let consensus = config.consensus.clone().unwrap_or_default();
    let dbft = config.dbft.clone().unwrap_or_default();
    let state_service = config.state_service.clone().unwrap_or_default();
    let diagnostics = config.diagnostics.clone().unwrap_or_default();
    json!({
        "network": network,
        "roles": [
            {
                "id": "oracle",
                "running": facts.oracle_enabled,
                "config": {
                    "enabled": oracle.enabled,
                    "nodes": oracle.nodes,
                    "neofs": {
                        "endpoint": neofs.endpoint,
                        "timeout": neofs.timeout,
                        "auto_sign_bearer": neofs.auto_sign_bearer,
                    },
                },
            },
            {
                "id": "consensus",
                "running": facts.consensus_enabled,
                "config": {
                    "enabled": consensus.enabled,
                    "auto_start": consensus.auto_start,
                    // [dbft] takes precedence over [consensus] at boot; both
                    // are surfaced so the card can keep them consistent.
                    "dbft": {
                        "present": config.dbft.is_some(),
                        "enabled": dbft.enabled,
                        "auto_start": dbft.auto_start,
                    },
                },
            },
            {
                "id": "state_service",
                "running": facts.state_service_enabled,
                "config": {
                    "enabled": state_service.enabled,
                    "full_state": state_service.full_state,
                    "auto_verify": state_service.auto_verify,
                },
            },
            {
                "id": "rpc",
                "running": facts.rpc_live,
                "config": { "enabled": config.rpc.enabled },
            },
            {
                "id": "signer_service",
                "running": facts.signer_live,
                "config": {
                    "enabled": config
                        .signer_service
                        .as_ref()
                        .is_some_and(|section| section.enabled),
                },
            },
            {
                "id": "ai_agent",
                "running": facts.ai_agent_enabled,
                "config": { "enabled": diagnostics.enabled },
            },
        ],
    })
}

/// Monitoring report source: telemetry metrics configuration.
pub(super) fn monitoring_source(profile: &Path) -> JsonSource {
    let profile = profile.to_path_buf();
    Arc::new(move || {
        let telemetry = load_profile(&profile)
            .ok()
            .and_then(|config| config.telemetry)
            .unwrap_or_default();
        let metrics = telemetry.metrics.clone().unwrap_or_default();
        json!({
            "metrics": {
                "enabled": metrics.enabled,
                "port": metrics.port,
                "bind_address": metrics.bind_address,
            },
        })
    })
}

/// AI agent report source: live worker status, the `[diagnostics]`
/// configuration re-parsed per request, and a bounded tail of the durable
/// audit trail.
#[cfg(feature = "ai-diagnostics")]
pub(super) fn ai_agent_source(profile: &Path, runtime: Arc<AiAgentRuntime>) -> JsonSource {
    let profile = profile.to_path_buf();
    Arc::new(move || {
        let diagnostics = load_profile(&profile)
            .ok()
            .and_then(|config| config.diagnostics)
            .unwrap_or_default();
        let model_provider = diagnostics.model_provider.as_ref().map(|provider| {
            json!({
                "kind": serde_json::to_value(provider.kind).unwrap_or_default(),
                "endpoint": provider.endpoint.to_string(),
                "model": provider.model,
                "credential_env": provider
                    .credential_env
                    .as_ref()
                    .map(neo_probe::ai_agent::CredentialEnv::name),
            })
        });
        json!({
            "constitution_version": neo_probe::ai_agent::CONSTITUTION_VERSION,
            "status": serde_json::to_value(runtime.status()).unwrap_or_default(),
            "latest_perception": serde_json::to_value(runtime.latest_perception()).unwrap_or_default(),
            "active_defense_leases": serde_json::to_value(runtime.active_defense_leases()).unwrap_or_default(),
            "adaptive_thresholds": serde_json::to_value(runtime.adaptive_thresholds()).unwrap_or_default(),
            "episodic_stats": serde_json::to_value(runtime.episodic_stats()).unwrap_or_default(),
            "learned_skills": serde_json::to_value(runtime.list_learned_skills()).unwrap_or_default(),
            "self_heal": runtime.self_heal_status(),
            "config": {
                "enabled": diagnostics.enabled,
                "observe_only": diagnostics.observe_only,
                "kill_switch": diagnostics.kill_switch,
                "allow_peer_quarantine": diagnostics.allow_peer_quarantine,
                "allow_rpc_shield": diagnostics.allow_rpc_shield,
                "allow_mempool_fee_tuning": diagnostics.allow_mempool_fee_tuning,
                "allow_tx_blacklist": diagnostics.allow_tx_blacklist,
                "allow_self_healing_sre": diagnostics.allow_self_healing_sre,
                "allow_autonomous_tuning": diagnostics.allow_autonomous_tuning,
                "audit_enabled": diagnostics.audit_enabled,
                "audit_path": diagnostics.audit_path,
                "sampling_interval_ms": diagnostics.sampling_interval_ms,
                "model_provider": model_provider,
            },
            "audit": read_audit_tail(&diagnostics.audit_path),
        })
    })
}

/// Reads the last `AUDIT_TAIL_BYTES` of the durable diagnostics audit
/// JSONL, returning at most `AUDIT_TAIL_ENTRIES` parsed events. A missing
/// or unreadable file surfaces as an empty tail, never as a fabricated one.
#[cfg(feature = "ai-diagnostics")]
pub(super) fn read_audit_tail(path: &str) -> JsonValue {
    let Some((lines, truncated)) = read_bounded_tail(path, AUDIT_TAIL_BYTES, AUDIT_TAIL_ENTRIES)
    else {
        return json!({
            "path": path,
            "entries": [],
            "truncated": false,
            "chain_valid": JsonValue::Null,
            "verified_events": JsonValue::Null,
            "chain_error": JsonValue::Null,
        });
    };
    let entries: Vec<JsonValue> = lines
        .iter()
        .map(|line| {
            serde_json::from_str::<JsonValue>(line.trim())
                .unwrap_or_else(|_| json!({ "raw": line.trim() }))
        })
        .collect();
    let (chain_valid, verified_events, chain_error) = {
        let mut parsed = Vec::with_capacity(lines.len());
        let mut parse_err = None;
        for (idx, line) in lines.iter().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            match serde_json::from_str::<neo_probe::ai_agent::AuditEvent>(trimmed) {
                Ok(ev) => parsed.push(ev),
                Err(err) => {
                    parse_err = Some(format!("invalid audit event at entry {}: {err}", idx + 1));
                    break;
                }
            }
        }
        if let Some(err) = parse_err {
            (json!(false), JsonValue::Null, json!(err))
        } else {
            let check = if truncated {
                neo_probe::ai_agent::verify_audit_tail_chain(&parsed)
            } else {
                neo_probe::ai_agent::verify_audit_chain(&parsed)
            };
            match check {
                Ok(()) => (json!(true), json!(parsed.len()), JsonValue::Null),
                Err(err) => (json!(false), JsonValue::Null, json!(err.to_string())),
            }
        }
    };
    json!({
        "path": path,
        "entries": entries,
        "truncated": truncated,
        "chain_valid": chain_valid,
        "verified_events": verified_events,
        "chain_error": chain_error,
    })
}

fn format_log_fields(value: &serde_json::Value) -> String {
    let base_message = value
        .pointer("/fields/message")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let Some(fields) = value.get("fields").and_then(serde_json::Value::as_object) else {
        return base_message.to_string();
    };

    let mut extras: Vec<(&String, &serde_json::Value)> = fields
        .iter()
        .filter(|(key, _)| key.as_str() != "message")
        .collect();
    if extras.is_empty() {
        return base_message.to_string();
    }
    extras.sort_by_key(|(a, _)| *a);

    let formatted_extras: Vec<String> = extras
        .into_iter()
        .map(|(k, v)| {
            let lk = k.to_ascii_lowercase();
            let is_secret = lk.contains("password")
                || lk.contains("pass")
                || lk.contains("token")
                || lk.contains("secret")
                || lk.contains("private_key")
                || lk.contains("bearer")
                || lk == "wif"
                || lk == "pin"
                || lk == "seed";
            if is_secret {
                return format!("{k}=[REDACTED]");
            }
            match v {
                serde_json::Value::String(s)
                    if !s.is_empty() && !s.contains(char::is_whitespace) =>
                {
                    format!("{k}={s}")
                }
                _ => format!("{k}={v}"),
            }
        })
        .collect();
    let suffix = formatted_extras.join(" ");
    if base_message.is_empty() {
        suffix
    } else {
        format!("{base_message} {suffix}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_log_line_preserves_structured_json_fields() {
        let line = r#"{"timestamp":"2026-12-11T10:00:00Z","level":"INFO","target":"neo::sync","fields":{"message":"persisted block","height":123,"peer":"127.0.0.1"}}"#;
        let entry = parse_log_line(line);
        assert_eq!(entry.level, "INFO");
        assert_eq!(entry.target, "neo::sync");
        assert_eq!(entry.message, "persisted block height=123 peer=127.0.0.1");

        let fields_only = r#"{"timestamp":"2026-12-11T10:00:00Z","level":"WARN","target":"neo","fields":{"code":42,"reason":"timeout error"}}"#;
        let entry_only = parse_log_line(fields_only);
        assert_eq!(entry_only.message, r#"code=42 reason="timeout error""#);
    }

    #[test]
    fn read_bounded_tail_recovers_when_seek_lands_mid_utf8() {
        struct RemoveOnDrop(std::path::PathBuf);
        impl Drop for RemoveOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        let path =
            std::env::temp_dir().join(format!("neo_node_tail_utf8_{}.log", std::process::id()));
        let _guard = RemoveOnDrop(path.clone());
        // Prefix uses a 3-byte CJK code point ('中', E4 B8 AD) so seeking to
        // `len - max_bytes` splits inside the code point.
        let content = "AAAA中BBBB\nsecond line\nthird line\n";
        std::fs::write(&path, content.as_bytes()).expect("write log");

        let total = content.len() as u64;
        // 'BBBB\nsecond line\nthird line\n' is 28 bytes; + 2 puts `start` mid-'中'.
        let max_bytes = "BBBB\nsecond line\nthird line\n".len() as u64 + 2;
        assert!(total > max_bytes);

        let (lines, truncated) =
            read_bounded_tail(path.to_str().expect("utf8 path"), max_bytes, 10)
                .expect("tail must succeed across split UTF-8");
        assert!(truncated);
        assert_eq!(lines, vec!["second line", "third line"]);
    }
}
