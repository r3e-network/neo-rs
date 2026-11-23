//! Admin console assembly: adapts the running node into `neo-admin` sources.
//!
//! The console itself is node-agnostic (`neo-admin`); this module is the
//! embedder that injects the live node: a one-second status pump feeding
//! [`neo_admin::NodeSnapshotStore`], the TOML profile with the node's own
//! loader as write validator, the wallet provider as read-only key source,
//! and the signer/TEE posture resolved at startup.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use crate::cli::NodeCli;
use crate::config::{NodeConfig, SignerProviderKind};
use crate::signing_provider::NodeSignerRuntime;
use crate::startup::BackgroundTasks;
use crate::wallet_provider::NodeWalletProvider;
use neo_admin::{
    AccountInfo, AdminServerConfig, AdminSources, ConfigSource, KeySecurity, KeysReport,
    KeysSource, NodeSnapshot, NodeSnapshotStore, PrincipalInfo, SignerProviderInfo, SignersReport,
    TeeReport, WalletInfo,
};
use neo_primitives::constants::{MAINNET_MAGIC, TESTNET_MAGIC};
use neo_protocol::ProtocolSettings;
use neo_system::NeoSystem;
use neo_wallets::WalletProvider;
use tokio_util::sync::CancellationToken;
use tracing::{error, info};
use zeroize::Zeroizing;

/// How often the status pump refreshes the console snapshot.
const SNAPSHOT_POLL: Duration = Duration::from_secs(1);

/// Account listing cap: the console never enumerates unbounded account sets.
const ACCOUNT_LISTING_CAP: usize = 50;

/// Startup facts the console cannot observe on its own (feature-gated state).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct AdminNodeFacts {
    /// A TEE runtime was initialized successfully.
    pub tee_runtime_active: bool,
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
            "host-sealed"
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
        if self.tee_wallet_enabled {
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
#[allow(clippy::too_many_arguments)]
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
    };

    let snapshot_store = NodeSnapshotStore::new(initial_snapshot(
        node_config,
        protocol_settings,
        &system,
        storage_path.as_deref(),
        backend_name.as_deref(),
        &facts,
    ));

    spawn_status_pump(tasks, system.clone(), snapshot_store.clone());

    let sources = AdminSources {
        snapshot: snapshot_store,
        config: ConfigSource {
            path: cli.config.clone(),
            validator: Some(profile_validator(
                protocol_settings,
                storage_path,
                backend_name,
                cli.rpc_hardened,
            )),
        },
        keys: keys_source(wallet_provider, &facts),
        signers: signers_report(node_config, signer_runtime.as_deref(), &facts),
        tee: tee_report(node_config, &facts),
        metrics: Some(Arc::new(|| {
            String::from_utf8_lossy(&crate::metrics::gather_prometheus()).into_owned()
        })),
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
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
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
    }
}

fn network_name(magic: u32) -> &'static str {
    match magic {
        MAINNET_MAGIC => "mainnet",
        TESTNET_MAGIC => "testnet",
        _ => "privatenet",
    }
}

/// One-second pump mirroring the metrics pump's reads into the console
/// snapshot. Independent of the health endpoint: the console works even when
/// `--health-port` is unset.
fn spawn_status_pump(tasks: &BackgroundTasks, system: Arc<NeoSystem>, store: NodeSnapshotStore) {
    let shutdown = tasks.cancellation_token();
    tasks.spawn("admin status pump", async move {
        status_pump_loop(system, store, shutdown).await;
    });
}

async fn status_pump_loop(
    system: Arc<NeoSystem>,
    store: NodeSnapshotStore,
    shutdown: CancellationToken,
) {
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

        store
            .update_dynamic(
                block_height,
                header_height,
                peer_count as u32,
                mempool_verified as u32,
                mempool_unverified as u32,
                is_syncing,
                fast_sync,
            )
            .await;
    }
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
    let mode = if facts.tee_runtime_active {
        if cfg!(feature = "tee-sgx") {
            "hardware-sgx"
        } else {
            "host-sealed"
        }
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
        allow_simulation: std::env::var("NEO_TEE_ALLOW_SIMULATION").is_ok_and(|value| {
            value == "1" || value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("yes")
        }),
        // Strict mode fails closed at init, so a live runtime implies the
        // startup attestation verified.
        attestation_verified: facts.tee_runtime_active,
        wallet_sealed: facts.tee_wallet_enabled,
        notes,
    }
}
