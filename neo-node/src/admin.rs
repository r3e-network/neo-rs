//! Admin console assembly: adapts the running node into `neo-admin` sources.
//!
//! The console itself is node-agnostic (`neo-admin`); this module is the
//! embedder that injects the live node: a one-second status pump feeding
//! [`neo_admin::NodeSnapshotStore`], the TOML profile with the node's own
//! loader as write validator, the wallet provider as read-only key source,
//! and the signer/TEE posture resolved at startup.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::ai_agent::AiAgentRuntime;
use crate::backup::{BackupController, network_name};
use crate::betterstack::{BetterStackStatus, BetterStackStatusReport};
use crate::cli::NodeCli;
use crate::config::{NodeConfig, SignerProviderKind};
use crate::signing_provider::NodeSignerRuntime;
use crate::startup::BackgroundTasks;
use crate::startup::ban_list_store::{configured_path, write_ban_list};
use crate::store_stat::StoreStatController;
use crate::wallet_provider::NodeWalletProvider;
use neo_admin::config_api::{ConfigChange, apply_config_changes, persist_document};
use neo_admin::{
    AccountInfo, AdminActions, AdminServerConfig, AdminSources, BanInfo, ConfigSource,
    ConfigValidator, DynamicStatus, JsonSource, JsonValue, KeySecurity, KeysReport, KeysSource,
    LogEntry, LogsReport, LogsSource, NodeSnapshot, NodeSnapshotStore, PeerInfo, PeerTable,
    PeerTableStore, PrincipalInfo, SignerProviderInfo, SignersReport, TeeReport, WalletInfo,
};
use neo_crypto::Hex;
use neo_p2p::p2p::{BanEntry, DEFAULT_BAN_DURATION};
use neo_primitives::time_provider::unix_secs;
use neo_protocol::ProtocolSettings;
use neo_system::NeoSystem;
use neo_wallets::signing::ALGORITHM_ECDSA_P256_SHA256;
use neo_wallets::{KeyPair, Nep6Wallet, Wallet as _, WalletProvider};
use serde_json::json;
use tokio_util::sync::CancellationToken;
use tracing::{error, info};
use zeroize::Zeroizing;

/// How often the status pump refreshes the console snapshot.
const SNAPSHOT_POLL: Duration = Duration::from_secs(1);

/// How often the pump re-samples the storage volume figures.
const DISK_SAMPLE_EVERY_TICKS: u32 = 30;

/// Account listing cap: the console never enumerates unbounded account sets.
const ACCOUNT_LISTING_CAP: usize = 50;

/// Log tail read budget: the console never pulls the whole log into memory.
const LOG_TAIL_BYTES: u64 = 256 * 1024;

/// Log tail entry cap.
const LOG_TAIL_ENTRIES: usize = 400;

/// Diagnostics audit trail read budget: the console never pulls the whole
/// durable JSONL audit log into memory.
const AUDIT_TAIL_BYTES: u64 = 256 * 1024;

/// Diagnostics audit trail entry cap.
const AUDIT_TAIL_ENTRIES: usize = 200;

/// Minimum wallet password length enforced by wallet creation through the
/// console. NEP-2 accepts anything, but a trivial password would defeat the
/// encrypted wallet file's purpose.
const MIN_WALLET_PASSWORD_LEN: usize = 8;

/// Default signer service journal location when the operator picks none.
const DEFAULT_SIGNER_STATE_PATH: &str = "./data/signer-state.jsonl";

/// Purposes the console may bind to a generated signer configuration.
const ALLOWED_SIGN_PURPOSES: [&str; 4] =
    ["transaction", "consensus", "oracle_response", "state_root"];

/// Startup facts the console cannot observe on its own (feature-gated state).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct AdminNodeFacts {
    /// A TEE runtime was initialized successfully.
    pub tee_runtime_active: bool,
    /// The TEE enclave verified its SGX evidence at startup (neither simulated
    /// nor a debug enclave).
    pub tee_hardware_attested: bool,
    /// The TEE-sealed wallet is the active signing backend.
    pub tee_wallet_enabled: bool,
    /// The HSM wallet is the active signing backend.
    pub hsm_wallet_enabled: bool,
    /// A NEP-6 wallet was opened.
    pub nep6_wallet_enabled: bool,
    /// The oracle service is running.
    pub oracle_enabled: bool,
    /// State-root verification is active.
    pub state_service_enabled: bool,
    /// dBFT consensus auto-started.
    pub consensus_enabled: bool,
    /// The RPC server is listening.
    pub rpc_live: bool,
    /// The signer service runtime is active.
    pub signer_live: bool,
    /// The AI diagnostics worker was enabled at startup.
    pub ai_agent_enabled: bool,
}

impl AdminNodeFacts {
    fn wallet_backend(&self) -> &'static str {
        if self.hsm_wallet_enabled {
            "hsm"
        } else if self.tee_wallet_enabled {
            "tee"
        } else if self.nep6_wallet_enabled {
            "nep6"
        } else {
            "none"
        }
    }

    fn security_level(&self) -> &'static str {
        if self.hsm_wallet_enabled {
            "hsm"
        } else if self.tee_wallet_enabled {
            if self.tee_hardware_attested {
                "hardware"
            } else {
                "host-sealed"
            }
        } else if self.nep6_wallet_enabled {
            "software"
        } else {
            "none"
        }
    }

    fn key_security_notes(&self) -> Vec<String> {
        let mut notes = Vec::new();
        if self.hsm_wallet_enabled {
            notes.push("HSM wallet: private keys never leave the device.".to_string());
        }
        if self.tee_wallet_enabled && self.tee_hardware_attested {
            notes.push(
                "TEE wallet: keys are sealed by an enclave whose SGX evidence was \
                 verified at startup; per-request attestation still needs the quote \
                 sidecar."
                    .to_string(),
            );
        } else if self.tee_wallet_enabled {
            notes.push(
                "TEE wallet: keys are sealed by the host TEE adapter; a malicious host \
                 administrator can still influence sealing."
                    .to_string(),
            );
        }
        if self.nep6_wallet_enabled {
            notes.push(
                "NEP-6 wallet: key material is decrypted in host memory while unlocked."
                    .to_string(),
            );
        }
        if self.wallet_backend() == "none" {
            notes.push("No signing wallet is active on this node.".to_string());
        }
        notes
    }
}

/// Starts the admin console when `--admin-port` / `NEO_ADMIN_PORT` is set.
///
/// Fail-closed: a non-loopback bind without a token, or an unparsable bind
/// address, disables the console instead of weakening it.
pub(crate) fn start_admin_console_if_enabled(
    tasks: &BackgroundTasks,
    cli: &NodeCli,
    node_config: &NodeConfig,
    protocol_settings: &ProtocolSettings,
    system: Arc<NeoSystem>,
    storage_path: Option<String>,
    backend_name: Option<String>,
    wallet_provider: Option<Arc<NodeWalletProvider>>,
    signer_runtime: Option<Arc<NodeSignerRuntime>>,
    ai_agent_runtime: Arc<AiAgentRuntime>,
    betterstack_status: Option<Arc<BetterStackStatus>>,
    facts: AdminNodeFacts,
) {
    let Some(port) = cli.admin_port else {
        return;
    };

    let bind: IpAddr = match cli.admin_bind.parse() {
        Ok(bind) => bind,
        Err(err) => {
            error!(
                target: "neo::admin",
                value = %cli.admin_bind,
                error = %err,
                "invalid admin bind address; admin console disabled"
            );
            return;
        }
    };
    if !bind.is_loopback() && cli.admin_token.is_none() {
        error!(
            target: "neo::admin",
            "non-loopback admin bind requires NEO_ADMIN_TOKEN; admin console disabled"
        );
        return;
    }

    let server_config = AdminServerConfig {
        bind,
        port,
        token: cli.admin_token.clone().map(Zeroizing::new),
        trusted_proxy: cli.admin_trusted_proxy,
    };

    let snapshot_store = NodeSnapshotStore::new(initial_snapshot(
        node_config,
        protocol_settings,
        &system,
        storage_path.as_deref(),
        backend_name.as_deref(),
        &facts,
    ));
    let peer_store = PeerTableStore::new();
    // Created before the storage path is handed to the profile validator: the
    // backup needs the path to carry the storage marker files along.
    let backup = Arc::new(BackupController::new(system.clone(), storage_path.clone()));
    let store_stat = Arc::new(StoreStatController::new(
        system.clone(),
        storage_path.clone(),
    ));

    spawn_status_pump(
        tasks,
        system.clone(),
        storage_path.clone(),
        snapshot_store.clone(),
        peer_store.clone(),
    );

    let validator = profile_validator(
        protocol_settings,
        storage_path,
        backend_name,
        cli.rpc_hardened,
    );

    let sources = AdminSources {
        snapshot: snapshot_store,
        config: ConfigSource {
            path: cli.config.clone(),
            validator: Some(validator.clone()),
        },
        keys: keys_source(wallet_provider, &facts),
        signers: signers_report(node_config, signer_runtime.as_deref(), &facts),
        tee: tee_report(node_config, &facts),
        peers: Some(peer_store),
        logs: logs_source(node_config),
        metrics: Some(Arc::new(|| {
            String::from_utf8_lossy(&crate::metrics::gather_prometheus()).into_owned()
        })),
        roles: Some(roles_source(&cli.config, protocol_settings.network, facts)),
        monitoring: Some(monitoring_source(&cli.config, betterstack_status)),
        ai_agent: Some(ai_agent_source(&cli.config, ai_agent_runtime.clone())),
        backup: Some({
            let backup = Arc::clone(&backup);
            Arc::new(move || backup.status())
        }),
        storage: Some({
            let store_stat = Arc::clone(&store_stat);
            Arc::new(move || store_stat.status())
        }),
        actions: admin_actions(
            cli,
            protocol_settings,
            validator,
            &ai_agent_runtime,
            backup,
            store_stat,
            &system,
            configured_path(node_config),
        ),
    };

    let shutdown = tasks.cancellation_token();
    tasks.spawn("admin console", async move {
        if let Err(err) = neo_admin::api::serve_admin(server_config, sources, async move {
            shutdown.cancelled().await;
        })
        .await
        {
            error!(target: "neo::admin", error = %err, "admin console failed");
        }
    });
    info!(target: "neo::admin", port, "admin console enabled");
}

fn initial_snapshot(
    node_config: &NodeConfig,
    protocol_settings: &ProtocolSettings,
    system: &NeoSystem,
    storage_path: Option<&str>,
    backend_name: Option<&str>,
    facts: &AdminNodeFacts,
) -> NodeSnapshot {
    let now = unix_secs();
    NodeSnapshot {
        version: env!("CARGO_PKG_VERSION").to_string(),
        network_name: network_name(protocol_settings.network).to_string(),
        network_magic: format!("0x{:08x}", protocol_settings.network),
        started_at_unix: now,
        updated_at_unix: now,
        block_height: 0,
        header_height: 0,
        header_lag: 0,
        peer_count: 0,
        mempool_verified: 0,
        mempool_unverified: 0,
        mempool_total: 0,
        is_syncing: false,
        fast_sync: false,
        execution_mode: format!("{:?}", system.execution_mode()),
        storage_path: storage_path.map(str::to_string),
        storage_backend: backend_name.unwrap_or("memory").to_string(),
        storage_read_only: node_config.storage.read_only.unwrap_or(false),
        rpc_enabled: node_config.rpc.enabled,
        consensus_enabled: facts.consensus_enabled,
        oracle_enabled: facts.oracle_enabled,
        state_service_enabled: facts.state_service_enabled,
        privacy_enabled: facts.tee_runtime_active
            && node_config.privacy.as_ref().is_some_and(|p| p.enabled),
        tee_enabled: facts.tee_runtime_active,
        peer_lag: 0,
        disk_free_gb: None,
        disk_total_gb: None,
    }
}

/// One-second pump mirroring the metrics pump's reads into the console
/// snapshot and peer table. Independent of the health endpoint: the console
/// works even when `--health-port` is unset.
fn spawn_status_pump(
    tasks: &BackgroundTasks,
    system: Arc<NeoSystem>,
    storage_path: Option<String>,
    store: NodeSnapshotStore,
    peers: PeerTableStore,
) {
    let shutdown = tasks.cancellation_token();
    tasks.spawn("admin status pump", async move {
        status_pump_loop(system, storage_path, store, peers, shutdown).await;
    });
}

async fn status_pump_loop(
    system: Arc<NeoSystem>,
    storage_path: Option<String>,
    store: NodeSnapshotStore,
    peers: PeerTableStore,
    shutdown: CancellationToken,
) {
    // Disk figures change far slower than the sync state; sample them on a
    // slower cadence and carry the last known values forward.
    let mut disk = (None, None);
    let mut tick: u32 = 0;
    loop {
        tokio::select! {
            () = tokio::time::sleep(SNAPSHOT_POLL) => {}
            () = shutdown.cancelled() => break,
        }

        let block_height = system.current_block_index();
        let header_height = system.ledger_context().highest_header_index();
        let peer_count = system.peer_count().await.unwrap_or(0);
        let (mempool_verified, mempool_unverified) = {
            // Bind the Arc before locking: the guard must not outlive the
            // temporary returned by `mempool()`.
            let pool = system.mempool();
            let pool = pool.lock();
            (pool.verified_count(), pool.unverified_count())
        };
        let fast_sync = system.context().is_fast_sync_mode();
        let is_syncing = fast_sync || header_height.saturating_sub(block_height) > 0;

        // The peer table doubles as the peer-height source: `peer_lag` is
        // derived from the same snapshots the console renders.
        let snapshots = system.remote_node_snapshots().await.unwrap_or_default();
        let banned = system
            .local_node_state()
            .await
            .map(|local_node| ban_infos(local_node.banned_entries()))
            .unwrap_or_default();
        let max_peer_height = snapshots
            .iter()
            .map(|snapshot| snapshot.last_block_index)
            .max()
            .unwrap_or(0);
        let peer_lag = max_peer_height.saturating_sub(block_height);
        peers
            .update(PeerTable {
                peers: snapshots
                    .into_iter()
                    .map(|snapshot| PeerInfo {
                        address: snapshot.remote_address.to_string(),
                        listen_port: snapshot.listen_tcp_port,
                        version: snapshot.version,
                        services: snapshot.services,
                        last_block_index: snapshot.last_block_index,
                        last_seen_unix: snapshot.timestamp,
                    })
                    .collect(),
                banned,
            })
            .await;

        if tick.is_multiple_of(DISK_SAMPLE_EVERY_TICKS) {
            disk = sample_storage_disk(storage_path.as_deref());
        }
        tick = tick.wrapping_add(1);

        store
            .update_dynamic(DynamicStatus {
                block_height,
                header_height,
                peer_count: peer_count as u32,
                mempool_verified: mempool_verified as u32,
                mempool_unverified: mempool_unverified as u32,
                is_syncing,
                fast_sync,
                peer_lag,
                disk_free_gb: disk.0,
                disk_total_gb: disk.1,
            })
            .await;
    }
}

/// Free/total space of the volume hosting the storage path, in GiB. The same
/// sysinfo read the metrics pump performs; `None` when the path is absent or
/// no mount matches.
fn sample_storage_disk(storage_path: Option<&str>) -> (Option<f64>, Option<f64>) {
    use sysinfo::{DiskExt, System, SystemExt};

    let Some(storage_path) = storage_path else {
        return (None, None);
    };
    let storage_path = std::fs::canonicalize(storage_path)
        .unwrap_or_else(|_| std::path::PathBuf::from(storage_path));
    let mut system = System::new();
    system.refresh_disks_list();
    let Some(disk) = system
        .disks()
        .iter()
        .filter(|disk| storage_path.starts_with(disk.mount_point()))
        .max_by_key(|disk| disk.mount_point().as_os_str().len())
    else {
        return (None, None);
    };
    const BYTES_PER_GB: f64 = 1024.0 * 1024.0 * 1024.0;
    (
        Some(disk.available_space() as f64 / BYTES_PER_GB),
        Some(disk.total_space() as f64 / BYTES_PER_GB),
    )
}

/// The write validator: the exact loader path the node itself uses at boot
/// (`NodeConfig` parse + `validate_node_config`), so the console can never
/// persist a profile the node would reject.
fn profile_validator(
    protocol_settings: &ProtocolSettings,
    storage_path: Option<String>,
    backend_name: Option<String>,
    rpc_hardened: bool,
) -> neo_admin::ConfigValidator {
    let settings = protocol_settings.clone();
    Arc::new(move |text: &str| {
        let config: NodeConfig =
            toml::from_str(text).map_err(|err| format!("TOML parse error: {err}"))?;
        crate::startup::validate_node_config(
            &config,
            storage_path.as_deref(),
            backend_name.as_deref(),
            &settings,
            rpc_hardened,
        )
        .map_err(|err| format!("{err}"))
    })
}

/// Live read-only key metadata: wallet kind, path, and public account info.
/// Private key material never crosses this boundary.
fn keys_source(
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
            let accounts = wallet.get_accounts();
            let account_count = accounts.len();
            WalletInfo {
                kind: kind.clone(),
                name: wallet.name().to_string(),
                path: wallet.path().map(str::to_string),
                account_count,
                accounts: accounts
                    .into_iter()
                    .take(ACCOUNT_LISTING_CAP)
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

/// Log tail source: resolves the log file exactly the way `init_tracing`
/// does (file sink enabled + path either pointing at a file or a directory
/// holding the dated `neo-node-*.log`) and re-reads a bounded tail on every
/// request. A missing or unreadable file surfaces as an empty report, never
/// as a fabricated one.
fn logs_source(node_config: &NodeConfig) -> Option<LogsSource> {
    let logging = &node_config.logging;
    if !logging.active || !logging.file_enabled {
        return None;
    }
    let provided = logging
        .file_path
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("Logs");
    let provided = std::path::Path::new(provided);
    let file_path = if provided.is_file() || provided.extension().is_some() {
        provided.to_path_buf()
    } else {
        provided.join(format!(
            "neo-node-{}.log",
            chrono::Local::now().format("%Y-%m-%d")
        ))
    };
    let path = file_path.display().to_string();
    Some(Arc::new(move || read_log_tail(&path)))
}

/// Reads the last [`LOG_TAIL_BYTES`] bytes of the log file and parses every
/// complete line. JSON-formatted entries yield structured fields; other
/// formats surface the raw line as the message.
fn read_log_tail(path: &str) -> LogsReport {
    use std::io::{Read, Seek, SeekFrom};

    let Ok(mut file) = std::fs::File::open(path) else {
        return LogsReport {
            path: None,
            entries: Vec::new(),
            truncated: false,
        };
    };
    let len = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    let start = len.saturating_sub(LOG_TAIL_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return LogsReport {
            path: None,
            entries: Vec::new(),
            truncated: false,
        };
    }
    let mut text = String::new();
    if file.take(LOG_TAIL_BYTES).read_to_string(&mut text).is_err() {
        return LogsReport {
            path: None,
            entries: Vec::new(),
            truncated: false,
        };
    }

    // Drop the first partial line when the window starts mid-line.
    let lines: Vec<&str> = if start > 0 {
        match text.split_once('\n') {
            Some((_, rest)) => rest.lines().collect(),
            None => Vec::new(),
        }
    } else {
        text.lines().collect()
    };
    let skipped_by_cap = lines.len().saturating_sub(LOG_TAIL_ENTRIES);
    let entries: Vec<LogEntry> = lines[skipped_by_cap..]
        .iter()
        .map(|line| parse_log_line(line))
        .collect();
    LogsReport {
        path: Some(path.to_string()),
        entries,
        truncated: start > 0 || skipped_by_cap > 0,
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
        let message = value
            .pointer("/fields/message")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_default();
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

fn signers_report(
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
    let required_purposes = section
        .map(|section| {
            section
                .required_purposes
                .iter()
                .map(|purpose| format!("{purpose:?}"))
                .collect()
        })
        .unwrap_or_default();
    let providers = section
        .map(|section| {
            section
                .providers
                .iter()
                .map(|provider| SignerProviderInfo {
                    name: provider.id.clone(),
                    kind: provider_kind_label(provider.kind).to_string(),
                    endpoint: provider.endpoint.clone(),
                })
                .collect()
        })
        .unwrap_or_default();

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
        ],
    }
}

fn provider_kind_label(kind: SignerProviderKind) -> &'static str {
    match kind {
        SignerProviderKind::Nep6 => "local-nep6",
        SignerProviderKind::Hsm => "local-hsm",
        SignerProviderKind::HostSealedTee => "local-host-sealed-tee",
        SignerProviderKind::HardwareTee => "local-hardware-tee",
        SignerProviderKind::Remote => "mtls-remote",
        SignerProviderKind::RemoteTee => "mtls-remote-tee",
    }
}

fn tee_report(node_config: &NodeConfig, facts: &AdminNodeFacts) -> TeeReport {
    let privacy = node_config.privacy.as_ref();
    // `hardware-sgx` and a verified attestation are reported only for an enclave
    // that actually verified SGX evidence; a simulated or debug enclave, or a
    // build without `tee-sgx`, seals on the host.
    let mode = if facts.tee_hardware_attested {
        "hardware-sgx"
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
        encryption_mode: privacy
            .map(|privacy| privacy.encryption_mode.clone())
            .unwrap_or_default(),
        allow_simulation: neo_primitives::env::flag("NEO_TEE_ALLOW_SIMULATION", false),
        attestation_verified: facts.tee_hardware_attested,
        wallet_sealed: facts.tee_wallet_enabled,
        notes,
    }
}

/// Operator actions served by the console: NEP-6 wallet creation and
/// inspection, `[unlock_wallet]` wiring, RPC credential rotation, signer
/// service configuration, role/telemetry section writes, on-demand AI
/// diagnostics, storage backups, store measurements, and peer bans. Every profile write reuses the console's
/// validate/backup/atomic-replace path, so a failed action never leaves a
/// half-written profile behind.
fn admin_actions(
    cli: &NodeCli,
    protocol_settings: &ProtocolSettings,
    validator: ConfigValidator,
    ai_agent_runtime: &Arc<AiAgentRuntime>,
    backup: Arc<BackupController>,
    store_stat: Arc<StoreStatController>,
    system: &Arc<NeoSystem>,
    ban_list_path: Option<PathBuf>,
) -> AdminActions {
    let settings = Arc::new(protocol_settings.clone());
    let profile = cli.config.clone();
    let attach_validator = validator;
    let rotate_validator = attach_validator.clone();
    let signer_validator = rotate_validator.clone();
    let role_validator = signer_validator.clone();
    let telemetry_validator = role_validator.clone();
    AdminActions {
        create_wallet: Some(Arc::new({
            let settings = settings.clone();
            move |params: JsonValue| create_wallet_action(params, &settings)
        })),
        open_wallet: Some(Arc::new({
            let settings = settings.clone();
            move |params: JsonValue| open_wallet_action(params, &settings)
        })),
        attach_node_wallet: Some(Arc::new({
            let profile = profile.clone();
            move |params: JsonValue| attach_node_wallet_action(params, &profile, &attach_validator)
        })),
        rotate_rpc_credentials: Some(Arc::new({
            let profile = profile.clone();
            move |_params: JsonValue| rotate_rpc_credentials_action(&profile, &rotate_validator)
        })),
        configure_signer_service: Some(Arc::new({
            let settings = settings.clone();
            let profile = profile.clone();
            move |params: JsonValue| {
                configure_signer_service_action(params, &settings, &profile, &signer_validator)
            }
        })),
        configure_role: Some(Arc::new({
            let profile = profile.clone();
            move |params: JsonValue| configure_role_action(params, &profile, &role_validator)
        })),
        configure_telemetry: Some(Arc::new({
            let profile = profile.clone();
            move |params: JsonValue| {
                configure_telemetry_action(params, &profile, &telemetry_validator)
            }
        })),
        diagnose_ai_agent: Some(Arc::new({
            let runtime = ai_agent_runtime.clone();
            // Captured while `run` is inside the runtime: the action body
            // executes on the console's blocking dispatch thread.
            let handle = tokio::runtime::Handle::current();
            move |_params: JsonValue| {
                let report = handle
                    .block_on(runtime.diagnose_now())
                    .map_err(|err| format!("diagnosis failed: {err}"))?;
                serde_json::to_value(&report)
                    .map_err(|err| format!("failed to serialize the diagnosis report: {err}"))
            }
        })),
        start_backup: Some(Arc::new(move |params: JsonValue| {
            backup.start(&required_str(&params, "target")?)
        })),
        measure_storage: Some(Arc::new(move |_params: JsonValue| store_stat.start())),
        set_peer_ban: Some(Arc::new({
            let system = Arc::clone(system);
            move |params: JsonValue| set_peer_ban_action(params, &system, ban_list_path.as_deref())
        })),
    }
}

/// The bans in force, as the console lists them.
fn ban_infos(entries: Vec<BanEntry>) -> Vec<BanInfo> {
    entries
        .into_iter()
        .map(|entry| BanInfo {
            address: entry.ip.to_string(),
            banned_at_unix: entry.banned_at,
            expires_at_unix: entry.expires_at_unix(),
            reason: entry.reason,
        })
        .collect()
}

/// Bitcoin Core's `setban` for the console: adds or removes an operator ban
/// and returns the bans in force. An added ban also drops the address's live
/// sessions, and the ban list file is written at once, so the change survives
/// an unclean stop.
fn set_peer_ban_action(
    params: JsonValue,
    system: &NeoSystem,
    ban_list_path: Option<&Path>,
) -> Result<JsonValue, String> {
    let (ip, command) = parse_peer_ban(&params)?;
    let local_node = system
        .context()
        .local_node_service()
        .ok()
        .flatten()
        .ok_or_else(|| "the local node is unavailable".to_string())?;

    match command {
        PeerBan::Add { duration, reason } => {
            // The action body runs on the console's blocking dispatch thread.
            tokio::runtime::Handle::current()
                .block_on(system.local_node_handle().ban_peer(ip, duration, reason))
                .map_err(|err| err.to_string())?;
        }
        PeerBan::Remove => {
            local_node.unban_peer(&ip);
        }
    }

    let entries = local_node.banned_entries();
    if let Some(path) = ban_list_path {
        write_ban_list(path, &entries);
    }
    Ok(json!({ "banned": ban_infos(entries) }))
}

/// The two directions of Bitcoin Core's `setban`.
#[derive(Debug, PartialEq, Eq)]
enum PeerBan {
    /// Ban the address for a term.
    Add {
        /// How long the ban lasts.
        duration: Duration,
        /// Reason recorded with the ban.
        reason: String,
    },
    /// Lift the ban.
    Remove,
}

/// Reads `{ "ip", "command": "add" | "remove", "bantime"?, "reason"? }`.
/// `bantime` is a number of seconds, one day when left out.
fn parse_peer_ban(params: &JsonValue) -> Result<(IpAddr, PeerBan), String> {
    let ip: IpAddr = required_str(params, "ip")?
        .parse()
        .map_err(|_| "'ip' must be an IP address".to_string())?;
    let command = match required_str(params, "command")?.as_str() {
        "add" => {
            let seconds = match params.get("bantime") {
                None | Some(JsonValue::Null) => DEFAULT_BAN_DURATION.as_secs(),
                Some(value) => value
                    .as_u64()
                    .filter(|seconds| *seconds > 0)
                    .ok_or("'bantime' must be a positive number of seconds")?,
            };
            let reason = params
                .get("reason")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|reason| !reason.is_empty())
                .unwrap_or("banned by operator")
                .to_string();
            PeerBan::Add {
                duration: Duration::from_secs(seconds),
                reason,
            }
        }
        "remove" => PeerBan::Remove,
        _ => return Err("'command' must be 'add' or 'remove'".to_string()),
    };
    Ok((ip, command))
}

fn required_str(params: &JsonValue, key: &str) -> Result<String, String> {
    params
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("'{key}' is required"))
}

/// Creates a NEP-6 wallet file with a freshly generated key. The private key
/// exists only inside this action: it is NEP-2 encrypted before the file is
/// written and never returned, logged, or persisted anywhere else.
fn create_wallet_action(
    params: JsonValue,
    settings: &Arc<ProtocolSettings>,
) -> Result<JsonValue, String> {
    let path = required_str(&params, "path")?;
    let password = Zeroizing::new(required_str(&params, "password")?);
    if password.len() < MIN_WALLET_PASSWORD_LEN {
        return Err(format!(
            "password must be at least {MIN_WALLET_PASSWORD_LEN} characters"
        ));
    }
    let path_buf = Path::new(&path).to_path_buf();
    if path_buf.exists() {
        return Err(format!("wallet file already exists: {path}"));
    }
    if let Some(parent) = path_buf.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create wallet directory: {err}"))?;
    }
    let name = params
        .get("name")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| {
            path_buf
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_else(|| "wallet".to_string())
        });

    let wallet = Nep6Wallet::create(Some(name.clone()), Some(path.clone()), settings.clone());
    let key = KeyPair::generate().map_err(|err| format!("key generation failed: {err}"))?;
    let account = wallet
        .import_wif(&key.to_wif())
        .map_err(|err| format!("account creation failed: {err}"))?;
    wallet
        .set_default_account(&account.script_hash())
        .map_err(|err| format!("default account selection failed: {err}"))?;
    // Persist with NEP-2 encryption before reporting success: an unsaved
    // wallet holding raw key material would otherwise vanish on drop.
    wallet
        .export(&path, password.as_str())
        .map_err(|err| format!("failed to write wallet file: {err}"))?;

    info!(
        target: "neo::admin",
        wallet = %path,
        "admin console created a NEP-6 wallet"
    );
    Ok(json!({
        "path": path,
        "name": name,
        "accounts": [{
            "address": account.address(),
            "script_hash": account.script_hash().to_string(),
            "public_key_hex": Hex::encode(key.compressed_public_key()),
            "is_default": true,
        }],
        "note": "the private key was NEP-2 encrypted into the file and never displayed or logged",
    }))
}

/// Opens an existing NEP-6 wallet, verifying the password against every
/// encrypted account, and lists the public account metadata.
fn open_wallet_action(
    params: JsonValue,
    settings: &Arc<ProtocolSettings>,
) -> Result<JsonValue, String> {
    let path = required_str(&params, "path")?;
    let password = Zeroizing::new(required_str(&params, "password")?);
    let wallet = Nep6Wallet::open(&path, password.as_str(), settings.clone())
        .map_err(|err| format!("failed to open wallet: {err}"))?;
    let accounts: Vec<JsonValue> = wallet
        .get_accounts()
        .into_iter()
        .take(ACCOUNT_LISTING_CAP)
        .map(|account| {
            let public_key_hex = account
                .contract()
                .filter(|contract| contract.script.len() >= 35)
                .map(|contract| Hex::encode(&contract.script[2..35]));
            json!({
                "address": account.address(),
                "script_hash": account.script_hash().to_string(),
                "label": account.label(),
                "is_default": account.is_default(),
                "has_key": account.has_key(),
                "public_key_hex": public_key_hex,
            })
        })
        .collect();
    let count = accounts.len();
    Ok(json!({
        "path": path,
        "name": wallet.name().to_string(),
        "account_count": count,
        "accounts": accounts,
    }))
}

/// Points `[unlock_wallet]` in the profile at a wallet file. The wallet
/// password is deliberately never written: operators supply it at boot via
/// `NEO_WALLET_PASSWORD` / `--wallet-password`.
fn attach_node_wallet_action(
    params: JsonValue,
    profile: &Path,
    validator: &ConfigValidator,
) -> Result<JsonValue, String> {
    let path = required_str(&params, "path")?;
    if !Path::new(&path).exists() {
        return Err(format!("wallet file not found: {path}"));
    }
    let original = read_profile(profile)?;
    let mut document: toml_edit::DocumentMut = original
        .parse()
        .map_err(|err| format!("failed to parse profile: {err}"))?;
    let root = document.as_table_mut();
    if root.get("unlock_wallet").is_none() {
        root.insert(
            "unlock_wallet",
            toml_edit::Item::Table(toml_edit::Table::new()),
        );
    }
    let table = root
        .get_mut("unlock_wallet")
        .and_then(toml_edit::Item::as_table_mut)
        .ok_or_else(|| "'unlock_wallet' is not a table".to_string())?;
    table.insert("path", toml_edit::value(path.clone()));
    table.insert("is_active", toml_edit::value(true));

    let updated = document.to_string();
    let report = persist_document(profile, &original, &updated, Some(validator))?;
    Ok(json!({
        "applied": ["unlock_wallet.path", "unlock_wallet.is_active"],
        "backup": report.backup,
        "restart_required": true,
        "note": "the wallet password is not stored in the profile; provide it at boot via NEO_WALLET_PASSWORD or --wallet-password",
    }))
}

/// Generates fresh RPC credentials and writes them into `rpc.rpc_user` /
/// `rpc.rpc_pass`, enabling `rpc.auth_enabled`. The new credentials are
/// returned once; the previous profile is preserved as the `.bak` backup.
fn rotate_rpc_credentials_action(
    profile: &Path,
    validator: &ConfigValidator,
) -> Result<JsonValue, String> {
    let user_bytes = neo_primitives::random::random_array::<6>();
    let pass_bytes = neo_primitives::random::random_array::<24>();
    let user = format!("neo-{}", Hex::encode(user_bytes));
    let password = Zeroizing::new(Hex::encode(pass_bytes));

    let original = read_profile(profile)?;
    let document: toml_edit::DocumentMut = original
        .parse()
        .map_err(|err| format!("failed to parse profile: {err}"))?;
    let rpc = document
        .as_table()
        .get("rpc")
        .and_then(toml_edit::Item::as_table)
        .ok_or_else(|| "'rpc' section is missing from the profile".to_string())?;
    if !rpc.contains_key("rpc_user") || !rpc.contains_key("rpc_pass") {
        return Err(
            "rpc.rpc_user / rpc.rpc_pass must exist in the profile before rotation".to_string(),
        );
    }

    let mut changes = vec![
        ConfigChange {
            table: "rpc".to_string(),
            key: "rpc_user".to_string(),
            value: json!(user),
        },
        ConfigChange {
            table: "rpc".to_string(),
            key: "rpc_pass".to_string(),
            value: json!(password.as_str()),
        },
    ];
    if rpc.contains_key("auth_enabled") {
        changes.push(ConfigChange {
            table: "rpc".to_string(),
            key: "auth_enabled".to_string(),
            value: json!(true),
        });
    }
    let report = apply_config_changes(profile, &changes, Some(validator))?;

    info!(
        target: "neo::admin",
        "admin console rotated the RPC credentials"
    );
    Ok(json!({
        "user": user,
        "password": password.as_str(),
        "applied": report.applied,
        "backup": report.backup,
        "restart_required": true,
        "note": "credentials are shown here only; the previous profile is preserved in the .bak backup",
    }))
}

/// Generates a complete `[signer_service]` section bound to the wallet's
/// default key-backed account, validated with the node's own startup checks
/// before the profile is written. Refuses to run when the profile does not
/// unlock the wallet: an enabled signer service without a wallet would fail
/// the next boot.
fn configure_signer_service_action(
    params: JsonValue,
    settings: &Arc<ProtocolSettings>,
    profile: &Path,
    validator: &ConfigValidator,
) -> Result<JsonValue, String> {
    let path = required_str(&params, "path")?;
    let password = Zeroizing::new(required_str(&params, "password")?);
    let purposes = parse_purposes(&params)?;
    let state_path = params
        .get("state_path")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| DEFAULT_SIGNER_STATE_PATH.to_string());

    let wallet = Nep6Wallet::open(&path, password.as_str(), settings.clone())
        .map_err(|err| format!("failed to open wallet: {err}"))?;
    let account = wallet
        .get_default_account()
        .filter(|account| account.has_key())
        .or_else(|| {
            wallet
                .get_accounts()
                .into_iter()
                .find(|account| account.has_key())
        })
        .ok_or_else(|| "the wallet has no key-backed account to bind".to_string())?;
    let contract = account
        .contract()
        .ok_or_else(|| "the account carries no signature contract".to_string())?;
    if contract.script.len() < 35 {
        return Err("the account contract is not a standard signature contract".to_string());
    }
    let public_key_hex = Hex::encode(&contract.script[2..35]);
    let script_hash = account.script_hash().to_string();

    // The node unlocks its wallet before the signer service initializes, so
    // the profile must already point `[unlock_wallet]` at this wallet.
    let original = read_profile(profile)?;
    let probe: NodeConfig =
        toml::from_str(&original).map_err(|err| format!("failed to parse profile: {err}"))?;
    let attached = probe
        .unlock_wallet
        .path
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            "attach the node wallet first: [unlock_wallet] has no path in the profile".to_string()
        })?;
    if !wallet_paths_match(Path::new(&path), Path::new(attached)) {
        return Err(format!(
            "the profile unlocks '{attached}' but this action bound '{path}'; attach this wallet first"
        ));
    }

    let mut document: toml_edit::DocumentMut = original
        .parse()
        .map_err(|err| format!("failed to parse profile: {err}"))?;
    document.as_table_mut().remove("signer_service");

    let encoding = crate::signing_provider::NEO_SIGN_DATA_ENCODING.to_string();
    let algorithm = ALGORITHM_ECDSA_P256_SHA256.to_string();
    let mut section = toml_edit::Table::new();
    section.insert("enabled", toml_edit::value(true));
    section.insert("state_path", toml_edit::value(state_path.clone()));
    section.insert("policy_version", toml_edit::value("node-signing-v1"));
    section.insert("request_timeout_ms", toml_edit::value(5_000i64));
    section.insert("max_fee_units", toml_edit::value(1_000i64));
    section.insert("quota_limit_units", toml_edit::value(1_000i64));
    section.insert("quota_window_ms", toml_edit::value(60_000i64));
    section.insert("required_purposes", toml_str_array(&purposes));
    section.insert(
        "required_canonical_encodings",
        toml_str_array(std::slice::from_ref(&encoding)),
    );
    section.insert(
        "required_algorithms",
        toml_str_array(std::slice::from_ref(&algorithm)),
    );
    section.insert("required_security_level", toml_edit::value("software"));

    let mut provider = toml_edit::Table::new();
    provider.insert("id", toml_edit::value("local-nep6"));
    provider.insert("type", toml_edit::value("nep6"));
    provider.insert("enabled", toml_edit::value(true));
    provider.insert("default", toml_edit::value(true));
    provider.insert("security_level", toml_edit::value("software"));
    provider.insert("purposes", toml_str_array(&purposes));
    provider.insert("canonical_encodings", toml_str_array(&[encoding]));
    provider.insert("algorithms", toml_str_array(&[algorithm]));

    let mut key_table = toml_edit::Table::new();
    key_table.insert("key_id", toml_edit::value("wallet-default"));
    key_table.insert("version", toml_edit::value(1i64));
    key_table.insert("public_key_hex", toml_edit::value(public_key_hex.clone()));
    key_table.insert("account", toml_edit::value(script_hash.clone()));
    key_table.insert("purposes", toml_str_array(&purposes));
    let mut keys = toml_edit::ArrayOfTables::new();
    keys.push(key_table);
    provider.insert("keys", toml_edit::Item::ArrayOfTables(keys));

    let mut providers = toml_edit::ArrayOfTables::new();
    providers.push(provider);
    section.insert("providers", toml_edit::Item::ArrayOfTables(providers));
    document
        .as_table_mut()
        .insert("signer_service", toml_edit::Item::Table(section));

    let updated = document.to_string();
    // Re-parse with the node's loader and run the same startup validator the
    // boot path uses, so an invalid template can never reach the profile.
    let config: NodeConfig = toml::from_str(&updated)
        .map_err(|err| format!("generated signer section failed to parse: {err}"))?;
    let section = config
        .signer_service
        .as_ref()
        .ok_or_else(|| "generated signer section is missing".to_string())?;
    crate::signing_provider::validate_service_config(section)
        .map_err(|err| format!("generated signer configuration is invalid: {err}"))?;

    let report = persist_document(profile, &original, &updated, Some(validator))?;
    Ok(json!({
        "applied": ["signer_service"],
        "backup": report.backup,
        "restart_required": true,
        "provider": "local-nep6",
        "state_path": state_path,
        "purposes": purposes,
        "account": {
            "address": account.address(),
            "script_hash": script_hash,
            "public_key_hex": public_key_hex,
        },
        "note": "the signer service starts on the next boot with the node wallet unlocked via NEO_WALLET_PASSWORD",
    }))
}

/// Parses the purposes requested for a generated signer configuration,
/// restricting them to the known single-sig wallet purposes.
fn parse_purposes(params: &JsonValue) -> Result<Vec<String>, String> {
    let requested: Vec<String> = params
        .get("purposes")
        .and_then(serde_json::Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_else(|| vec!["transaction".to_string()]);
    if requested.is_empty() {
        return Err("at least one signing purpose is required".to_string());
    }
    for purpose in &requested {
        if !ALLOWED_SIGN_PURPOSES.contains(&purpose.as_str()) {
            return Err(format!(
                "purpose '{purpose}' is not supported here; allowed: {ALLOWED_SIGN_PURPOSES:?}"
            ));
        }
    }
    Ok(requested)
}

fn read_profile(profile: &Path) -> Result<String, String> {
    std::fs::read_to_string(profile)
        .map_err(|err| format!("failed to read {}: {err}", profile.display()))
}

/// Builds a TOML string-array item (toml_edit has no `From<Vec<String>>`).
fn toml_str_array(values: &[String]) -> toml_edit::Item {
    let mut array = toml_edit::Array::new();
    for value in values {
        array.push(value.as_str());
    }
    toml_edit::Item::Value(toml_edit::Value::Array(array))
}

/// Compares two wallet path references the way an operator would: canonical
/// when both exist, normalized text otherwise.
fn wallet_paths_match(left: &Path, right: &Path) -> bool {
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => {
            let normalize = |path: &Path| {
                path.to_string_lossy()
                    .replace('\\', "/")
                    .trim_start_matches("./")
                    .to_lowercase()
            };
            normalize(left) == normalize(right)
        }
    }
}

/// Roles report source: one card per node role with the profile section
/// values plus the startup facts of what is actually running. The profile is
/// re-parsed on every request, so a saved-but-not-yet-restarted change shows
/// up as config drift rather than being hidden.
fn roles_source(profile: &Path, network: u32, facts: AdminNodeFacts) -> JsonSource {
    let profile = profile.to_path_buf();
    let network = network_name(network).to_string();
    Arc::new(move || match load_profile(&profile) {
        Ok(config) => roles_report(&config, &network, facts),
        Err(message) => json!({ "error": message }),
    })
}

fn roles_report(config: &NodeConfig, network: &str, facts: AdminNodeFacts) -> JsonValue {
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

/// Monitoring report source: telemetry metrics configuration plus the
/// Better Stack forwarding configuration and live health counters. Only the
/// name of the environment variable holding the token is ever exposed.
fn monitoring_source(
    profile: &Path,
    betterstack_status: Option<Arc<BetterStackStatus>>,
) -> JsonSource {
    let profile = profile.to_path_buf();
    Arc::new(move || {
        let telemetry = load_profile(&profile)
            .ok()
            .and_then(|config| config.telemetry)
            .unwrap_or_default();
        let metrics = telemetry.metrics.clone().unwrap_or_default();
        let betterstack = telemetry.betterstack.clone().unwrap_or_default();
        let status = betterstack_status
            .as_ref()
            .map(|status| status.report())
            .unwrap_or(BetterStackStatusReport {
                enabled: false,
                sent_lines: 0,
                dropped_lines: 0,
                send_errors: 0,
                batches: 0,
                last_success_unix_ms: 0,
                last_error: None,
            });
        json!({
            "metrics": {
                "enabled": metrics.enabled,
                "port": metrics.port,
                "bind_address": metrics.bind_address,
            },
            "betterstack": {
                "config": {
                    "enabled": betterstack.enabled,
                    "source_token_env": betterstack.source_token_env,
                    "endpoint": betterstack.endpoint,
                    "level": betterstack.level,
                    "batch_size": betterstack.batch_size,
                    "flush_interval_ms": betterstack.flush_interval_ms,
                    "max_queue": betterstack.max_queue,
                    "dashboard_url": betterstack.dashboard_url,
                },
                "status": serde_json::to_value(status).unwrap_or_default(),
            },
        })
    })
}

/// AI agent report source: live worker status, the `[diagnostics]`
/// configuration re-parsed per request, and a bounded tail of the durable
/// audit trail.
fn ai_agent_source(profile: &Path, runtime: Arc<AiAgentRuntime>) -> JsonSource {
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
                    .map(|credential| credential.name()),
            })
        });
        json!({
            "status": serde_json::to_value(runtime.status()).unwrap_or_default(),
            "config": {
                "enabled": diagnostics.enabled,
                "observe_only": diagnostics.observe_only,
                "kill_switch": diagnostics.kill_switch,
                "audit_enabled": diagnostics.audit_enabled,
                "audit_path": diagnostics.audit_path,
                "sampling_interval_ms": diagnostics.sampling_interval_ms,
                "model_provider": model_provider,
            },
            "audit": read_audit_tail(&diagnostics.audit_path),
        })
    })
}

/// Reads the last [`AUDIT_TAIL_BYTES`] of the durable diagnostics audit
/// JSONL, returning at most [`AUDIT_TAIL_ENTRIES`] parsed events. A missing
/// or unreadable file surfaces as an empty tail, never as a fabricated one.
fn read_audit_tail(path: &str) -> JsonValue {
    use std::io::{Read, Seek, SeekFrom};

    let empty = || json!({ "path": path, "entries": [], "truncated": false });
    let Ok(mut file) = std::fs::File::open(path) else {
        return empty();
    };
    let len = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    let start = len.saturating_sub(AUDIT_TAIL_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return empty();
    }
    let mut text = String::new();
    if file
        .take(AUDIT_TAIL_BYTES)
        .read_to_string(&mut text)
        .is_err()
    {
        return empty();
    }

    // Drop the first partial line when the window starts mid-line.
    let lines: Vec<&str> = if start > 0 {
        match text.split_once('\n') {
            Some((_, rest)) => rest.lines().collect(),
            None => Vec::new(),
        }
    } else {
        text.lines().collect()
    };
    let skipped_by_cap = lines.len().saturating_sub(AUDIT_TAIL_ENTRIES);
    let entries: Vec<JsonValue> = lines[skipped_by_cap..]
        .iter()
        .map(|line| {
            serde_json::from_str::<JsonValue>(line.trim())
                .unwrap_or_else(|_| json!({ "raw": line.trim() }))
        })
        .collect();
    json!({
        "path": path,
        "entries": entries,
        "truncated": start > 0 || skipped_by_cap > 0,
    })
}

/// Parses the profile with the node's own loader; report sources call this
/// per request so saved changes are reflected without a restart.
fn load_profile(profile: &Path) -> Result<NodeConfig, String> {
    let text = read_profile(profile)?;
    toml::from_str(&text).map_err(|err| format!("failed to parse profile: {err}"))
}

/// Writes a node-role TOML section from a whitelisted set of fields. Section
/// tables are created when missing, so a card can enable a role the profile
/// never mentioned; every write goes through the validate/backup/atomic
/// replace path and takes effect on the next restart.
fn configure_role_action(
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
                            .map(|value| !value.trim().is_empty())
                            .unwrap_or(false);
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
                apply_fields(
                    provider_table,
                    model,
                    &["kind", "endpoint", "model", "credential_env"],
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
    let report = persist_document(profile, &original, &updated, Some(validator))?;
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

/// Writes `[telemetry.metrics]` and the non-secret `[telemetry.betterstack]`
/// fields. The ingestion token is deliberately not writable here: it lives
/// only in the environment variable named by `source_token_env`.
fn configure_telemetry_action(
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
        apply_fields(
            metrics_table,
            metrics,
            &["enabled", "port", "bind_address"],
            "telemetry.metrics",
            &mut applied,
        )?;
    }
    if let Some(betterstack) = params.get("betterstack") {
        let telemetry = ensure_table(root, "telemetry")?;
        let betterstack_table = ensure_table(telemetry, "betterstack")?;
        apply_fields(
            betterstack_table,
            betterstack,
            &[
                "enabled",
                "source_token_env",
                "endpoint",
                "level",
                "batch_size",
                "flush_interval_ms",
                "max_queue",
                "dashboard_url",
            ],
            "telemetry.betterstack",
            &mut applied,
        )?;
    }
    if applied.is_empty() {
        return Err(
            "no supported telemetry fields were provided; expected 'metrics' and/or 'betterstack' objects"
                .to_string(),
        );
    }

    let updated = document.to_string();
    load_profile_text(&updated)?;
    let report = persist_document(profile, &original, &updated, Some(validator))?;
    info!(target: "neo::admin", "admin console updated the telemetry sections");
    Ok(json!({
        "applied": applied,
        "backup": report.backup,
        "restart_required": true,
        "note": "the Better Stack source token stays in the environment variable named by source_token_env; it is never written to the profile",
    }))
}

/// Parses updated profile text with the node's loader.
fn load_profile_text(updated: &str) -> Result<NodeConfig, String> {
    toml::from_str(updated).map_err(|err| format!("updated profile failed to parse: {err}"))
}

/// Returns the named sub-table, creating it when the profile does not carry
/// the section yet (a role card can enable a section the profile omitted).
fn ensure_table<'a>(
    parent: &'a mut toml_edit::Table,
    name: &str,
) -> Result<&'a mut toml_edit::Table, String> {
    if parent.get(name).is_none() {
        parent.insert(name, toml_edit::Item::Table(toml_edit::Table::new()));
    }
    parent
        .get_mut(name)
        .and_then(toml_edit::Item::as_table_mut)
        .ok_or_else(|| format!("'{name}' is not a table"))
}

/// Copies the whitelisted fields from a JSON object into a TOML table.
/// Supported shapes: booleans, integers, strings, and string arrays (the only
/// array shape any role or telemetry section uses).
fn apply_fields(
    table: &mut toml_edit::Table,
    fields: &JsonValue,
    allowed: &[&str],
    prefix: &str,
    applied: &mut Vec<String>,
) -> Result<(), String> {
    let object = fields
        .as_object()
        .ok_or_else(|| format!("'{prefix}' fields must be a JSON object"))?;
    for key in allowed {
        let Some(value) = object.get(*key) else {
            continue;
        };
        let item = json_to_toml_item(value)
            .ok_or_else(|| format!("'{prefix}.{key}' has an unsupported value type"))?;
        table.insert(key, item);
        applied.push(format!("{prefix}.{key}"));
    }
    Ok(())
}

/// Converts one console JSON value into a TOML item, rejecting shapes the
/// role and telemetry sections cannot hold (floats, nested objects,
/// mixed-type arrays).
fn json_to_toml_item(value: &JsonValue) -> Option<toml_edit::Item> {
    match value {
        JsonValue::Bool(flag) => Some(toml_edit::value(*flag)),
        JsonValue::String(text) => Some(toml_edit::value(text.as_str())),
        JsonValue::Number(number) => number.as_i64().map(toml_edit::value),
        JsonValue::Array(values) => {
            let mut array = toml_edit::Array::new();
            for value in values {
                array.push(value.as_str()?);
            }
            Some(toml_edit::Item::Value(toml_edit::Value::Array(array)))
        }
        _ => None,
    }
}

/// Fills a freshly created provider's `limits` sub-table with the crate
/// defaults. The section requires the table to exist; the values match the
/// defaults an omitted limit would produce.
fn insert_default_model_limits(provider: &mut toml_edit::Table) {
    let mut circuit_breaker = toml_edit::Table::new();
    circuit_breaker.insert("failure_threshold", toml_edit::value(3i64));
    circuit_breaker.insert("open_for_ms", toml_edit::value(30_000i64));
    let mut limits = toml_edit::Table::new();
    limits.insert("request_timeout_ms", toml_edit::value(15_000i64));
    limits.insert("max_concurrency", toml_edit::value(2i64));
    limits.insert("request_budget", toml_edit::value(100i64));
    limits.insert("token_budget", toml_edit::value(100_000i64));
    limits.insert("max_retries", toml_edit::value(2i64));
    limits.insert("retry_backoff_ms", toml_edit::value(100i64));
    limits.insert("circuit_breaker", toml_edit::Item::Table(circuit_breaker));
    provider.insert("limits", toml_edit::Item::Table(limits));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_validator() -> ConfigValidator {
        Arc::new(|text: &str| {
            toml::from_str::<NodeConfig>(text)
                .map(|_| ())
                .map_err(|err| err.to_string())
        })
    }

    fn write_profile(dir: &std::path::Path, text: &str) -> std::path::PathBuf {
        let profile = dir.join("neo_test.toml");
        std::fs::write(&profile, text).expect("write profile");
        profile
    }

    #[test]
    fn configure_role_action_creates_missing_sections() {
        let dir = tempfile::tempdir().expect("tempdir");
        let profile = write_profile(dir.path(), "[rpc]\nenabled = false\n");

        let result = configure_role_action(
            json!({
                "role": "oracle",
                "enabled": true,
                "nodes": ["https://neo.org"],
                "neofs": {
                    "endpoint": "http://localhost:8080",
                    "timeout": 30,
                    "auto_sign_bearer": true,
                },
            }),
            &profile,
            &test_validator(),
        )
        .expect("configure oracle role");

        assert_eq!(result["restart_required"], true);
        let applied: Vec<&str> = result["applied"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap())
            .collect();
        assert!(applied.contains(&"oracle_service.enabled"));
        assert!(applied.contains(&"oracle_service.neofs.endpoint"));

        let text = std::fs::read_to_string(&profile).expect("reread");
        let config: NodeConfig = toml::from_str(&text).expect("reparsed profile");
        let oracle = config.oracle_service.expect("oracle section");
        assert!(oracle.enabled);
        assert_eq!(oracle.nodes, vec!["https://neo.org".to_string()]);
        let neofs = oracle.neofs.expect("neofs section");
        assert_eq!(neofs.endpoint.as_deref(), Some("http://localhost:8080"));
        assert_eq!(neofs.timeout, Some(30));
        assert_eq!(neofs.auto_sign_bearer, Some(true));
    }

    #[test]
    fn configure_role_action_mirrors_dbft_when_present() {
        let dir = tempfile::tempdir().expect("tempdir");
        let profile = write_profile(
            dir.path(),
            "[consensus]\nenabled = true\n\n[dbft]\nenabled = false\nauto_start = false\n",
        );

        configure_role_action(
            json!({ "role": "consensus", "enabled": false, "auto_start": true }),
            &profile,
            &test_validator(),
        )
        .expect("configure consensus role");

        let text = std::fs::read_to_string(&profile).expect("reread");
        let config: NodeConfig = toml::from_str(&text).expect("reparsed profile");
        assert!(!config.consensus.expect("consensus section").enabled);
        let dbft = config.dbft.expect("dbft section");
        assert!(!dbft.enabled);
        assert_eq!(dbft.auto_start, Some(true));
    }

    #[test]
    fn configure_role_action_rejects_unknown_role_and_empty_body() {
        let dir = tempfile::tempdir().expect("tempdir");
        let profile = write_profile(dir.path(), "[rpc]\nenabled = false\n");
        let validator = test_validator();

        let error = configure_role_action(json!({ "role": "neofs" }), &profile, &validator)
            .expect_err("unknown role");
        assert!(error.contains("unknown role"));

        let error = configure_role_action(json!({ "role": "rpc" }), &profile, &validator)
            .expect_err("no fields");
        assert!(error.contains("no supported fields"));
    }

    #[test]
    fn configure_role_action_rejects_unsupported_value_shapes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let profile = write_profile(dir.path(), "[rpc]\nenabled = false\n");

        let error = configure_role_action(
            json!({ "role": "rpc", "enabled": { "nested": true } }),
            &profile,
            &test_validator(),
        )
        .expect_err("unsupported type");
        assert!(error.contains("unsupported value type"));
    }

    #[test]
    fn configure_role_action_ai_agent_creates_model_provider_with_limits() {
        let dir = tempfile::tempdir().expect("tempdir");
        let profile = write_profile(dir.path(), "[rpc]\nenabled = false\n");

        configure_role_action(
            json!({
                "role": "ai_agent",
                "enabled": true,
                "observe_only": false,
                "sampling_interval_ms": 2000,
                "model_provider": {
                    "kind": "ollama",
                    "endpoint": "http://localhost:11434",
                    "model": "llama3",
                    "credential_env": "NEO_TEST_DIAGNOSTICS_TOKEN",
                },
            }),
            &profile,
            &test_validator(),
        )
        .expect("configure ai agent role");

        let text = std::fs::read_to_string(&profile).expect("reread");
        let config: NodeConfig = toml::from_str(&text).expect("reparsed profile");
        let diagnostics = config.diagnostics.expect("diagnostics section");
        assert!(diagnostics.enabled);
        assert!(!diagnostics.observe_only);
        assert_eq!(diagnostics.sampling_interval_ms, 2000);
        let provider = diagnostics.model_provider.expect("model provider");
        assert_eq!(format!("{:?}", provider.kind), "Ollama");
        assert_eq!(provider.endpoint.as_str(), "http://localhost:11434/");
        assert_eq!(provider.model, "llama3");
        assert_eq!(provider.limits.request_timeout_ms, 15_000);
    }

    #[test]
    fn configure_role_action_ai_agent_model_provider_requires_core_fields() {
        let dir = tempfile::tempdir().expect("tempdir");
        let profile = write_profile(dir.path(), "[rpc]\nenabled = false\n");

        let error = configure_role_action(
            json!({
                "role": "ai_agent",
                "enabled": true,
                "model_provider": { "model": "llama3" },
            }),
            &profile,
            &test_validator(),
        )
        .expect_err("missing kind");
        assert!(error.contains("diagnostics.model_provider.kind"));
    }

    #[test]
    fn configure_telemetry_action_writes_metrics_and_betterstack() {
        let dir = tempfile::tempdir().expect("tempdir");
        let profile = write_profile(dir.path(), "[rpc]\nenabled = false\n");

        let result = configure_telemetry_action(
            json!({
                "metrics": { "enabled": true, "port": 4080, "bind_address": "127.0.0.1" },
                "betterstack": {
                    "enabled": true,
                    "source_token_env": "NEO_BS_TOKEN",
                    "level": "debug",
                    "batch_size": 128,
                    "dashboard_url": "https://logs.betterstack.com",
                },
            }),
            &profile,
            &test_validator(),
        )
        .expect("configure telemetry");

        assert_eq!(result["restart_required"], true);
        let text = std::fs::read_to_string(&profile).expect("reread");
        let config: NodeConfig = toml::from_str(&text).expect("reparsed profile");
        let telemetry = config.telemetry.expect("telemetry section");
        let metrics = telemetry.metrics.expect("metrics section");
        assert!(metrics.enabled);
        assert_eq!(metrics.port, Some(4080));
        let betterstack = telemetry.betterstack.expect("betterstack section");
        assert!(betterstack.enabled);
        assert_eq!(betterstack.source_token_env, "NEO_BS_TOKEN");
        assert_eq!(betterstack.level, "debug");
        assert_eq!(betterstack.batch_size, 128);
        // Non-secret default fields the action did not touch stay default.
        assert_eq!(betterstack.flush_interval_ms, 2_000);
    }

    #[test]
    fn configure_telemetry_action_rejects_empty_body() {
        let dir = tempfile::tempdir().expect("tempdir");
        let profile = write_profile(dir.path(), "[rpc]\nenabled = false\n");

        let error = configure_telemetry_action(json!({}), &profile, &test_validator())
            .expect_err("empty body");
        assert!(error.contains("no supported telemetry fields"));
    }

    #[test]
    fn tee_posture_reports_hardware_only_for_an_attested_enclave() {
        let config: NodeConfig = toml::from_str("[rpc]\nenabled = true\n").expect("profile");
        let host_sealed = AdminNodeFacts {
            tee_runtime_active: true,
            tee_wallet_enabled: true,
            ..AdminNodeFacts::default()
        };
        assert_eq!(host_sealed.security_level(), "host-sealed");
        let report = tee_report(&config, &host_sealed);
        assert_eq!(report.mode, "host-sealed");
        assert!(!report.attestation_verified);

        let attested = AdminNodeFacts {
            tee_hardware_attested: true,
            ..host_sealed
        };
        assert_eq!(attested.security_level(), "hardware");
        let report = tee_report(&config, &attested);
        assert_eq!(report.mode, "hardware-sgx");
        assert!(report.attestation_verified);
    }

    #[test]
    fn roles_report_reflects_profile_and_facts() {
        let config: NodeConfig = toml::from_str(
            "[rpc]\nenabled = true\n\n[oracle_service]\nenabled = true\nnodes = [\"https://neo.org\"]\n\n[diagnostics]\nenabled = true\n",
        )
        .expect("profile");
        let facts = AdminNodeFacts {
            oracle_enabled: true,
            consensus_enabled: false,
            rpc_live: true,
            ..AdminNodeFacts::default()
        };

        let report = roles_report(&config, "mainnet", facts);
        assert_eq!(report["network"], "mainnet");
        let roles = report["roles"].as_array().expect("roles array");
        let find = |id: &str| {
            roles
                .iter()
                .find(|role| role["id"] == id)
                .unwrap_or_else(|| panic!("missing role {id}"))
        };
        assert_eq!(find("oracle")["running"], true);
        assert_eq!(find("oracle")["config"]["enabled"], true);
        assert_eq!(
            find("oracle")["config"]["neofs"]["endpoint"],
            serde_json::json!(null)
        );
        assert_eq!(find("consensus")["running"], false);
        assert_eq!(find("rpc")["running"], true);
        assert_eq!(find("rpc")["config"]["enabled"], true);
        assert_eq!(find("ai_agent")["config"]["enabled"], true);
        // Signer service absent from the profile: config disabled, not running.
        assert_eq!(find("signer_service")["config"]["enabled"], false);
    }

    #[test]
    fn read_audit_tail_parses_jsonl_and_caps_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        let mut text = String::new();
        for index in 0..(AUDIT_TAIL_ENTRIES + 20) {
            text.push_str(&format!("{{\"seq\":{index},\"kind\":\"worker_event\"}}\n"));
        }
        std::fs::write(&path, text).expect("write audit log");

        let tail = read_audit_tail(&path.to_string_lossy());
        assert_eq!(tail["path"], path.to_string_lossy().to_string());
        assert_eq!(tail["truncated"], true);
        let entries = tail["entries"].as_array().expect("entries");
        assert_eq!(entries.len(), AUDIT_TAIL_ENTRIES);
        assert_eq!(entries[0]["seq"], 20);
        assert_eq!(entries[0]["kind"], "worker_event");
    }

    #[test]
    fn read_audit_tail_missing_file_is_empty_not_fabricated() {
        let tail = read_audit_tail("definitely-missing-audit-file.jsonl");
        assert_eq!(tail["entries"].as_array().unwrap().len(), 0);
        assert_eq!(tail["truncated"], false);
    }

    #[test]
    fn peer_ban_request_defaults_to_a_day_and_an_operator_reason() {
        let (ip, command) =
            parse_peer_ban(&json!({ "ip": "203.0.113.7", "command": "add", "reason": "  " }))
                .expect("default add request");

        assert_eq!(ip, IpAddr::V4(std::net::Ipv4Addr::new(203, 0, 113, 7)));
        assert_eq!(
            command,
            PeerBan::Add {
                duration: DEFAULT_BAN_DURATION,
                reason: "banned by operator".to_string(),
            }
        );
        assert_eq!(
            parse_peer_ban(&json!({ "ip": "2001:db8::1", "command": "remove" }))
                .expect("remove request"),
            ("2001:db8::1".parse().expect("ipv6"), PeerBan::Remove)
        );
    }

    #[test]
    fn peer_ban_request_refuses_what_it_cannot_enforce() {
        for params in [
            json!({ "command": "add" }),
            json!({ "ip": "203.0.113.7" }),
            json!({ "ip": "node.example", "command": "add" }),
            json!({ "ip": "203.0.113.7", "command": "add", "bantime": 0 }),
            json!({ "ip": "203.0.113.7", "command": "add", "bantime": "1h" }),
            json!({ "ip": "203.0.113.7", "command": "lift" }),
        ] {
            assert!(parse_peer_ban(&params).is_err(), "{params}");
        }
    }

    #[tokio::test]
    async fn set_peer_ban_action_lists_what_it_changes_and_keeps_the_file_current() {
        let system =
            Arc::new(NeoSystem::new(ProtocolSettings::default(), None, None).expect("neo system"));
        let directory = tempfile::tempdir().expect("tempdir");
        let file = directory.path().join("banlist.json");

        // The console runs action bodies on the blocking pool.
        let run = |params: JsonValue| {
            let system = Arc::clone(&system);
            let file = file.clone();
            tokio::task::spawn_blocking(move || set_peer_ban_action(params, &system, Some(&file)))
        };
        let added = run(
            json!({ "ip": "203.0.113.7", "command": "add", "bantime": 3600, "reason": "flooding" }),
        )
        .await
        .expect("blocking action")
        .expect("ban accepted");
        let written = std::fs::read_to_string(&file).expect("ban list written");
        let removed = run(json!({ "ip": "203.0.113.7", "command": "remove" }))
            .await
            .expect("blocking action")
            .expect("unban accepted");

        assert_eq!(added["banned"][0]["address"], "203.0.113.7");
        assert_eq!(added["banned"][0]["reason"], "flooding");
        assert_eq!(
            added["banned"][0]["expires_at_unix"].as_u64(),
            Some(
                added["banned"][0]["banned_at_unix"]
                    .as_u64()
                    .expect("issued")
                    + 3600
            )
        );
        assert!(written.contains("203.0.113.7"));
        assert_eq!(removed["banned"].as_array().expect("no bans").len(), 0);
        assert_eq!(
            std::fs::read_to_string(&file).expect("ban list rewritten"),
            ""
        );
    }
}
