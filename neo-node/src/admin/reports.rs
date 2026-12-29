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
#[cfg(feature = "ai-diagnostics")]
use crate::ai_agent::AiAgentRuntime;
use crate::config::{NodeConfig, NodeRole, SignerProviderKind};
use crate::keystore::signing_provider::{
    CONSENSUS_SIGNING_PRINCIPAL, NodeSignerRuntime, ORACLE_SIGNING_PRINCIPAL,
    RPC_SIGNING_PRINCIPAL, STATE_SIGNING_PRINCIPAL,
};
use crate::keystore::wallet_provider::NodeWalletProvider;
use crate::sync::backup::network_name;
use neo_keystore::signing::{SignPurpose, SigningKeyResolver};
use neo_rpc_server::admin::config_api::display_endpoint;
use neo_wallets::WalletProvider;

mod boot;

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
    let startup = *facts;
    // Retain no wallet after an RPC close or replacement. The RPC openwallet
    // handler supports NEP-6 only, irrespective of the previous backend.
    let initial = provider
        .as_ref()
        .and_then(|p| p.get_wallet())
        .map(|wallet| Arc::downgrade(&wallet));
    Arc::new(move || {
        let wallet = provider.as_ref().and_then(|provider| provider.get_wallet());
        let mut facts = startup;
        if !matches!((&wallet, &initial), (Some(now), Some(first)) if first.ptr_eq(&Arc::downgrade(now)))
        {
            facts.hsm_wallet_enabled = false;
            facts.tee_wallet_enabled = false;
            facts.nep6_wallet_enabled = wallet.is_some();
        }
        let wallet = wallet.map(|wallet| {
            let (accounts, account_count) = wallet.get_accounts_bounded(ACCOUNT_LISTING_CAP);
            WalletInfo {
                kind: facts.wallet_backend().to_owned(),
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
                security_level: facts.security_level().to_owned(),
                notes: facts.key_security_notes(),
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
                endpoint: provider
                    .endpoint
                    .as_deref()
                    .map(|text| display_endpoint(text).to_owned()),
            })
            .collect()
    });

    let authorized = |purpose| signer_runtime.is_some_and(|runtime| runtime.has_purpose(&purpose));
    SignersReport {
        enabled,
        default_provider,
        policy_version,
        request_timeout_ms,
        security_level: facts.security_level().to_string(),
        backend: facts.wallet_backend().to_string(),
        required_purposes,
        providers,
        principals: signing_principals(node_config, facts, authorized),
    }
}

pub(super) fn signing_principals(
    node_config: &NodeConfig,
    facts: &AdminNodeFacts,
    authorized: impl Fn(SignPurpose) -> bool,
) -> Vec<PrincipalInfo> {
    vec![
        PrincipalInfo {
            name: RPC_SIGNING_PRINCIPAL.to_string(),
            scope: "sign:transaction".to_string(),
            enabled: facts.transaction_signing && authorized(SignPurpose::Transaction),
        },
        PrincipalInfo {
            name: STATE_SIGNING_PRINCIPAL.to_string(),
            scope: "sign:state-root".to_string(),
            enabled: facts.state_signing && authorized(SignPurpose::StateRoot),
        },
        PrincipalInfo {
            name: ORACLE_SIGNING_PRINCIPAL.to_string(),
            scope: "sign:oracle-response".to_string(),
            enabled: facts.oracle_enabled && authorized(SignPurpose::OracleResponse),
        },
        PrincipalInfo {
            name: CONSENSUS_SIGNING_PRINCIPAL.to_string(),
            scope: "sign:consensus".to_string(),
            enabled: facts.consensus_enabled
                && authorized(SignPurpose::Consensus)
                && node_config
                    .dbft
                    .as_ref()
                    .and_then(|d| d.remote_signer.as_ref())
                    .is_none_or(|remote| !remote.enabled),
        },
    ]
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

/// Return the same effective settings as startup (including implicit role
/// defaults) together with the revision from the very same read. Built-in
/// profiles keep only a sanitized report, never the credential-bearing config.
fn profile_source(
    profile: &Path,
    active: &NodeConfig,
    cli: Arc<crate::cli::NodeCli>,
    render: impl Fn(&NodeConfig) -> JsonValue + Send + Sync + 'static,
) -> JsonSource {
    let profile = profile.to_path_buf();
    if profile.as_os_str().is_empty() {
        let mut initial = render(active);
        initial["editable"] = json!(false);
        return Arc::new(move || initial.clone());
    }
    Arc::new(move || {
        let read = super::profile::read_profile(&profile).and_then(|text| {
            let config = super::profile::deployed(&text, &cli)?;
            let mut next = render(&config);
            let revision = neo_rpc_server::admin::config_api::profile_revision(&text);
            if let Some(startup) = &cli.startup_profile_revision {
                next["profile_changed"] = json!(*startup != revision);
            }
            next["revision"] = json!(revision);
            next["editable"] = json!(true);
            Ok(next)
        });
        read.unwrap_or_else(|message| json!({"error":message,"editable":false}))
    })
}

/// Project only public account identifiers and purposes from the running
/// resolver. A profile saved for the next boot can name a different wallet.
pub(super) fn local_signer_bindings(
    active: &NodeConfig,
    resolver: Option<&SigningKeyResolver>,
    version: u8,
) -> JsonValue {
    let local: std::collections::HashSet<&str> = active
        .signer_service
        .iter()
        .filter(|s| s.enabled)
        .flat_map(|s| &s.providers)
        .filter(|p| p.enabled && p.kind == SignerProviderKind::Nep6)
        .map(|p| p.id.as_str())
        .collect();
    let mut items = Vec::new();
    let mut total = 0usize;
    for binding in resolver.into_iter().flat_map(SigningKeyResolver::bindings) {
        if !local.contains(binding.key_ref.provider.as_str()) {
            continue;
        }
        total += 1;
        if items.len() == ACCOUNT_LISTING_CAP {
            continue;
        }
        // Account selectors may be opaque for other providers. Never emit
        // an arbitrary selector, a key id, a custom label or public key here.
        let Ok(hash) = neo_primitives::UInt160::parse(&binding.account) else {
            continue;
        };
        let purpose = match &binding.purpose {
            SignPurpose::Custom(_) => json!("custom"),
            purpose => json!(purpose),
        };
        items.push(json!({
            "address": hash.to_address_with_version(version),
            "script_hash": hash.to_string(),
            "purpose": purpose,
        }));
    }
    json!({ "total": total, "items": items })
}

/// The deployment and running status stay separate from the next-boot settings.
pub(super) fn roles_source(
    profile: &Path,
    signer: Option<&NodeSignerRuntime>,
    facts: AdminNodeFacts,
    active: &NodeConfig,
    cli: Arc<crate::cli::NodeCli>,
    system: &Arc<neo_system::NeoSystem>,
) -> anyhow::Result<JsonSource> {
    let monitor = system.get_service::<crate::ops::role::RoleMonitor>()?;
    let oracle = system.get_service::<neo_oracle::OracleService>()?;
    let consensus = system.get_service::<crate::consensus::DbftConsensusController>()?;
    let network = network_name(system.settings().network).to_string();
    let bindings = local_signer_bindings(
        active,
        signer.map(NodeSignerRuntime::key_resolver).as_deref(),
        system.settings().address_version,
    );
    let deployment = active.role_preview();
    // Offline imports finish before the console starts. Keep only the facts,
    // never the read transaction or an inferred live index horizon.
    let history = system.try_read_snapshot().ok().and_then(|view| {
        let tip = neo_execution::LedgerContract::new()
            .current_index(&view)
            .ok()?;
        neo_system::snapshot_history::SnapshotHistory::read_bound(
            &view,
            system.settings().network,
            tip,
        )
        .ok()
        .flatten()
    });
    let history = json!(history);
    // Legacy profiles may enable a dBFT service independently of a role.
    // A named validator must always use the role monitor's election evidence.
    let independent = !matches!(active.role, Some(NodeRole::Consensus | NodeRole::Candidate));
    let owner = Arc::downgrade(system);
    let identity_locked = cli.role_public_key.is_some();
    let current = boot::service_settings(profile, active, cli, network, facts);
    Ok(Arc::new(move || {
        let mut report = current();
        if let Some(monitor) = &monitor {
            let (live, progress) = monitor.live_status();
            report["consensus"] = json!(progress);
            report["live"] = json!(live);
        } else {
            report["live"] = JsonValue::Null;
        }
        // This is a local process observation, not a new election or signing decision.
        if let Some(recovery) = consensus.as_ref().and_then(|c| c.recovery_status()) {
            report["consensus_recovery"] = json!(recovery);
        }
        if independent && let (Some(service), Some(node)) = (&consensus, owner.upgrade()) {
            let height = node.current_block_index();
            if let Some(progress) = service
                .round_at(height)
                .and_then(|r| r.progress(std::time::Instant::now()))
            {
                report["legacy_height"] = json!(height);
                report["legacy_round"] = json!(progress);
            }
        }
        // For a monitored validator, derive the service indicator from the
        // same actor observation as the signing height and view.
        let dbft_running = report["live"]["dbft_running"]
            .as_bool()
            .unwrap_or_else(|| consensus.as_ref().is_some_and(|s| s.is_running()));
        // Read task state on every poll, including for built-in profiles.
        // A configured service can be suspended or waiting for designation.
        if let Some(services) = report["roles"].as_array_mut() {
            for service in services {
                let running = match service["id"].as_str() {
                    Some("oracle") => oracle.as_ref().is_some_and(|s| s.is_running()),
                    Some("consensus") => dbft_running,
                    _ => continue,
                };
                service["running"] = json!(running);
            }
        }
        report["identity_locked"] = json!(identity_locked);
        report["local_signer_bindings"] = bindings.clone();
        report["deployment"] = deployment.clone();
        report["snapshot_history"] = history.clone();
        report
    }))
}

/// The watchdog belongs only to role-managed dBFT. An observer has no setting.
pub(super) fn dbft_auto_recover(config: &NodeConfig) -> Option<bool> {
    let dbft = config.dbft.as_ref()?;
    (dbft.enabled && matches!(config.role, Some(NodeRole::Consensus | NodeRole::Candidate)))
        .then_some(dbft.auto_recover.unwrap_or(true))
}

pub(super) fn roles_report(
    config: &NodeConfig,
    network: &str,
    facts: AdminNodeFacts,
    autopilot: bool,
) -> JsonValue {
    let oracle = config.oracle_service.clone().unwrap_or_default();
    let neofs = oracle.neofs.clone().unwrap_or_default();
    let consensus = config.consensus.clone().unwrap_or_default();
    let dbft = config.dbft.clone().unwrap_or_default();
    let state_service = config.state_service.clone().unwrap_or_default();
    let diagnostics = config.diagnostics.clone().unwrap_or_default();
    let mempool = config.mempool.clone().unwrap_or_default();
    json!({
        "network": network,
        "roles": [
            {
                "id": "oracle",
                "running": facts.oracle_enabled,
                "config": {
                    "enabled": oracle.enabled,
                    "nodes": oracle.nodes.iter().map(|value| display_endpoint(value)).collect::<Vec<_>>(),
                    "auto_start": oracle.auto_start,
                    "max_task_timeout": oracle.max_task_timeout,
                    "max_oracle_timeout": oracle.max_oracle_timeout,
                    "neofs": {
                        "endpoint": neofs.endpoint.as_deref().map(display_endpoint),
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
                        "auto_recover": dbft_auto_recover(config),
                        "min_sync_peers": dbft.min_sync_peers,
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
                "config": {
                    "enabled": config.rpc.enabled,
                    "port":config.rpc.port,
                    "max_connections":config.rpc.max_connections,
                    "max_batch_size":config.rpc.max_batch_size,
                    "max_requests_per_second":config.rpc.max_requests_per_second,
                    "rate_limit_burst":config.rpc.rate_limit_burst,
                    "admission_requests_per_second":config.rpc.admission_requests_per_second,
                    "admission_burst":config.rpc.admission_burst,
                },
            },
            {
                "id":"p2p",
                "config":{
                    "listen_port":config.p2p.listen_port,
                    "max_connections":config.p2p.max_connections,
                    "min_desired_connections":config.p2p.min_desired_connections,
                    "max_connections_per_address":config.p2p.max_connections_per_address,
                    "enable_compression":config.p2p.enable_compression,
                },
            },
            {
                "id":"mempool",
                "config":{
                    "max_transactions":mempool.max_transactions,
                    "max_transactions_per_sender":mempool.max_transactions_per_sender,
                    "rebroadcast_interval_secs":mempool.rebroadcast_interval_secs,
                },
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
                "config": { "enabled": autopilot || diagnostics.enabled },
            },
        ],
    })
}

/// Monitoring report source: telemetry metrics configuration.
pub(super) fn monitoring_source(
    profile: &Path,
    active: &NodeConfig,
    cli: Arc<crate::cli::NodeCli>,
) -> JsonSource {
    profile_source(profile, active, cli, |config| {
        let metrics = config
            .telemetry
            .as_ref()
            .and_then(|t| t.metrics.clone())
            .unwrap_or_default();
        json!({
            "metrics": {
                "enabled": metrics.enabled,
                "port": metrics.port.unwrap_or(crate::ops::health::DEFAULT_METRICS_PORT),
                "bind_address": metrics.bind_address.unwrap_or_else(||crate::ops::health::DEFAULT_BIND.to_string()),
            },
        })
    })
}

/// Report the saved diagnostics settings separately from live worker status.
/// Always read the audit trail opened by the active deployment.
#[cfg(feature = "ai-diagnostics")]
pub(super) fn ai_agent_source(
    profile: &Path,
    active: &NodeConfig,
    cli: Arc<crate::cli::NodeCli>,
    runtime: Arc<AiAgentRuntime>,
) -> JsonSource {
    // --autopilot can start the worker even without a [diagnostics] section.
    // Use the audit path from startup, independent of any pending edit.
    let audit_path = runtime
        .is_enabled()
        .then(|| active.diagnostics.clone().unwrap_or_default().audit_path);
    let autopilot = cli.autopilot;
    let current = profile_source(profile, active, cli, |config| {
        let diagnostics = config.diagnostics.clone().unwrap_or_default();
        let model_provider = diagnostics.model_provider.as_ref().map(|provider| {
            json!({
                "kind": serde_json::to_value(provider.kind).unwrap_or_default(),
                "endpoint": display_endpoint(provider.endpoint.as_str()),
                "model": provider.model,
                "credential_env": provider
                    .credential_env
                    .as_ref()
                    .map(neo_probe::ai_agent::CredentialEnv::name),
            })
        });
        json!({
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
        })
    });
    Arc::new(move || {
        let mut report = current();
        let live = json!({
            "constitution_version": neo_probe::ai_agent::CONSTITUTION_VERSION,
            "autopilot": autopilot,
            "status": serde_json::to_value(runtime.status()).unwrap_or_default(),
            "latest_perception": serde_json::to_value(runtime.latest_perception()).unwrap_or_default(),
            "active_defense_leases": serde_json::to_value(runtime.active_defense_leases()).unwrap_or_default(),
            "adaptive_thresholds": serde_json::to_value(runtime.adaptive_thresholds()).unwrap_or_default(),
            "episodic_stats": serde_json::to_value(runtime.episodic_stats()).unwrap_or_default(),
            "learned_skills": serde_json::to_value(runtime.list_learned_skills()).unwrap_or_default(),
            "self_heal": runtime.self_heal_status(),
            "audit": audit_path.as_deref().map(read_audit_tail),
        });
        if let (Some(report), JsonValue::Object(live)) = (report.as_object_mut(), live) {
            report.extend(live);
        }
        report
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
        } else if (truncated || !lines.is_empty()) && parsed.is_empty() {
            (
                json!(false),
                JsonValue::Null,
                json!("audit tail contains no verifiable events"),
            )
        } else if truncated && parsed.first().is_some_and(|ev| ev.sequence == 0) {
            (
                json!(false),
                JsonValue::Null,
                json!("truncated audit tail starts at sequence 0"),
            )
        } else if let Some(pos) = parsed
            .iter()
            .enumerate()
            .skip(usize::from(!truncated))
            .find_map(|(i, ev)| {
                (ev.kind == neo_probe::ai_agent::AuditEventKind::RotationCheckpoint).then_some(i)
            })
        {
            (
                json!(false),
                JsonValue::Null,
                json!(format!(
                    "unexpected mid-file rotation checkpoint at entry {}",
                    pos + 1
                )),
            )
        } else {
            let starts_with_checkpoint = parsed.first().is_some_and(|ev| {
                ev.kind == neo_probe::ai_agent::AuditEventKind::RotationCheckpoint
            });
            let check = if truncated || starts_with_checkpoint {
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

    #[cfg(feature = "ai-diagnostics")]
    #[tokio::test]
    async fn read_audit_tail_rejects_mid_file_rotation_checkpoint() {
        use neo_probe::ai_agent::{
            AuditEventKind, AuditInput, AuditLog, FileAuditLog, FileAuditLogOptions,
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        let log = FileAuditLog::open_with_options(
            &path,
            FileAuditLogOptions {
                rotate_max_bytes: 1024 * 1024,
                rotate_max_events: 1,
                generations: 2,
                memory_window: 10,
            },
        )
        .expect("open audit");
        for ts in [1u64, 2] {
            log.append(AuditInput {
                timestamp_unix_ms: ts,
                kind: AuditEventKind::DetectionCompleted,
                observed_height: 10 + ts as u32,
                evidence_refs: Vec::new(),
                evidence_hashes: Vec::new(),
                action: None,
                target_hash: None,
                rule_version: Some("v1".to_owned()),
                outcome_code: "ok".to_owned(),
            })
            .await
            .expect("append event");
        }
        let archive = std::fs::read_to_string(dir.path().join("audit.jsonl.1"))
            .expect("read rotated generation");
        let active = std::fs::read_to_string(&path).expect("read active generation");
        let combined_path = dir.path().join("combined.jsonl");
        std::fs::write(&combined_path, format!("{archive}{active}")).expect("write combined");
        let report = read_audit_tail(combined_path.to_str().expect("utf8 path"));
        assert_eq!(report["chain_valid"], json!(false));
        assert!(
            report["chain_error"]
                .as_str()
                .is_some_and(|s| s.contains("mid-file rotation checkpoint")),
            "unexpected report: {report}"
        );
    }

    #[cfg(feature = "ai-diagnostics")]
    #[tokio::test]
    async fn read_audit_tail_rejects_truncated_leading_mid_file_checkpoint() {
        use neo_probe::ai_agent::{
            AuditEventKind, AuditInput, AuditLog, FileAuditLog, FileAuditLogOptions,
        };
        let make_input = |ts: u64| AuditInput {
            timestamp_unix_ms: ts,
            kind: AuditEventKind::DetectionCompleted,
            observed_height: ts as u32,
            evidence_refs: Vec::new(),
            evidence_hashes: Vec::new(),
            action: None,
            target_hash: None,
            rule_version: Some("v1".to_owned()),
            outcome_code: "ok".to_owned(),
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        let rotate_opts = FileAuditLogOptions {
            rotate_max_bytes: 1024 * 1024,
            rotate_max_events: 1,
            generations: 2,
            memory_window: 10,
        };
        let log = FileAuditLog::open_with_options(&path, rotate_opts.clone()).expect("open");
        log.append(make_input(1)).await.expect("append 1");
        log.append(make_input(2)).await.expect("append 2");
        drop(log);
        let log = FileAuditLog::open_with_options(
            &path,
            FileAuditLogOptions {
                rotate_max_events: 1000,
                ..rotate_opts
            },
        )
        .expect("reopen");
        for ts in 3u64..=200 {
            log.append(make_input(ts)).await.expect("append rest");
        }
        drop(log);
        let archive = std::fs::read_to_string(dir.path().join("audit.jsonl.1")).unwrap();
        let active = std::fs::read_to_string(&path).unwrap();
        let combined = dir.path().join("combined201.jsonl");
        std::fs::write(&combined, format!("{archive}{active}")).unwrap();
        let report = read_audit_tail(combined.to_str().unwrap());
        assert_eq!(report["truncated"], json!(true), "{report}");
        assert_eq!(report["chain_valid"], json!(false), "{report}");
        assert!(
            report["chain_error"]
                .as_str()
                .is_some_and(|s| s.contains("mid-file rotation checkpoint")),
            "unexpected report: {report}"
        );
    }

    #[cfg(feature = "ai-diagnostics")]
    #[tokio::test]
    async fn read_audit_tail_fails_closed_on_empty_or_reset_tails() {
        let dir = tempfile::tempdir().expect("tempdir");

        // 0-byte file remains valid with zero verified events.
        let empty = dir.path().join("empty.jsonl");
        std::fs::write(&empty, "").unwrap();
        let rep = read_audit_tail(empty.to_str().unwrap());
        assert_eq!(rep["chain_valid"], json!(true), "{rep}");
        assert_eq!(rep["verified_events"], json!(0), "{rep}");

        // Blank/whitespace-only file fails closed.
        let blank = dir.path().join("blank.jsonl");
        std::fs::write(&blank, "   \n\n").unwrap();
        let rep = read_audit_tail(blank.to_str().unwrap());
        assert_eq!(rep["chain_valid"], json!(false), "{rep}");

        // Oversized single line (> AUDIT_TAIL_BYTES, no newline) fails closed.
        let huge = dir.path().join("huge.jsonl");
        std::fs::write(&huge, vec![b'a'; AUDIT_TAIL_BYTES as usize + 64]).unwrap();
        let rep = read_audit_tail(huge.to_str().unwrap());
        assert_eq!(rep["truncated"], json!(true), "{rep}");
        assert_eq!(rep["chain_valid"], json!(false), "{rep}");

        // Truncated file whose retained tail restarts at sequence 0 fails closed.
        let seed_path = dir.path().join("seed.jsonl");
        let log = neo_probe::ai_agent::FileAuditLog::open_with_options(
            &seed_path,
            neo_probe::ai_agent::FileAuditLogOptions {
                rotate_max_bytes: 1024 * 1024,
                rotate_max_events: 100,
                generations: 2,
                memory_window: 10,
            },
        )
        .expect("open audit");
        use neo_probe::ai_agent::AuditLog;
        log.append(neo_probe::ai_agent::AuditInput {
            timestamp_unix_ms: 1,
            kind: neo_probe::ai_agent::AuditEventKind::DetectionCompleted,
            observed_height: 1,
            evidence_refs: Vec::new(),
            evidence_hashes: Vec::new(),
            action: None,
            target_hash: None,
            rule_version: Some("v1".to_owned()),
            outcome_code: "ok".to_owned(),
        })
        .await
        .expect("append event");
        drop(log);
        let line = std::fs::read_to_string(&seed_path).unwrap();
        let pad = "p".repeat(AUDIT_TAIL_BYTES as usize + 64);
        let reset = dir.path().join("reset.jsonl");
        std::fs::write(&reset, format!("{pad}\n{line}")).unwrap();
        let rep = read_audit_tail(reset.to_str().unwrap());
        assert_eq!(rep["truncated"], json!(true), "{rep}");
        assert_eq!(rep["chain_valid"], json!(false), "{rep}");
    }
}
