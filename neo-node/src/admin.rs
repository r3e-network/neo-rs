//! Admin console assembly: adapts the running node into `neo-admin` sources.
//!
//! The console itself is node-agnostic (`neo-admin`); this module is the
//! embedder that injects the live node: a one-second status pump feeding
//! [`neo_rpc_server::admin::NodeSnapshotStore`], the TOML profile with the node's own
//! loader as write validator, the wallet provider as read-only key source,
//! and the signer/TEE posture resolved at startup.

use std::net::IpAddr;
use std::sync::Arc;

use neo_protocol::ProtocolSettings;
use neo_rpc_server::admin::{
    AdminServerConfig, AdminSources, ConfigSource, NodeSnapshotStore, PeerTableStore,
};
use neo_system::NeoSystem;
use tracing::{error, info};
use zeroize::Zeroizing;

#[cfg(feature = "ai-diagnostics")]
use crate::ai_agent::AiAgentRuntime;
use crate::sync::backup::BackupController;
use crate::cli::NodeCli;
use crate::config::NodeConfig;
use crate::keystore::signing_provider::NodeSignerRuntime;
use crate::startup::BackgroundTasks;
use crate::startup::ban_list_store::configured_path;
use crate::ops::store_stat::StoreStatController;
use crate::keystore::wallet_provider::NodeWalletProvider;

mod actions;
mod profile;
mod reports;
mod snapshot;

#[cfg(test)]
mod tests;

/// Startup facts the console cannot observe on its own (feature-gated state).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct AdminNodeFacts {
    /// A TEE runtime was initialized successfully.
    pub tee_runtime_active: bool,
    /// Active TEE backend label (e.g. `"intel-sgx"`, `"intel-tdx"`, `"amd-sev-snp"`,
    /// `"aws-nitro"`, `"software"`).
    pub tee_backend_name: Option<&'static str>,
    /// The TEE enclave verified its hardware evidence at startup (neither simulated
    /// nor a debug enclave).
    pub tee_hardware_attested: bool,
    /// The TEE-sealed wallet is the active signing backend.
    pub tee_wallet_enabled: bool,
    /// The HSM wallet is the active signing backend.
    pub hsm_wallet_enabled: bool,
    /// A NEP-6 wallet was opened.
    pub nep6_wallet_enabled: bool,
    /// Active unified signer backend label (covers walletless TPM2/Remote/TEE/TSS).
    pub signer_backend_label: Option<&'static str>,
    /// Active unified signer security level label (`"hsm"`, `"hardware"`, `"host-sealed"`, `"software"`).
    pub signer_security_level: Option<&'static str>,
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
    pub(super) fn wallet_backend(&self) -> &'static str {
        if self.hsm_wallet_enabled {
            "hsm"
        } else if self.tee_wallet_enabled {
            "tee"
        } else if self.nep6_wallet_enabled {
            "nep6"
        } else if let Some(label) = self.signer_backend_label {
            label
        } else {
            "none"
        }
    }

    pub(super) fn security_level(&self) -> &'static str {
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
        } else if let Some(level) = self.signer_security_level {
            level
        } else {
            "none"
        }
    }

    pub(super) fn key_security_notes(&self) -> Vec<String> {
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
    #[cfg(feature = "ai-diagnostics")]
    ai_agent_runtime: Arc<AiAgentRuntime>,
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

    let snapshot_store = NodeSnapshotStore::new(snapshot::initial_snapshot(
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

    snapshot::spawn_status_pump(
        tasks,
        system.clone(),
        storage_path.clone(),
        snapshot_store.clone(),
        peer_store.clone(),
    );

    let validator = profile::profile_validator(
        protocol_settings,
        storage_path,
        backend_name,
        cli.rpc_hardened,
        crate::startup::cli_supplies_wallet(cli),
    );

    let config_path = cli
        .config
        .clone()
        .unwrap_or_else(|| std::path::PathBuf::from("neo-node.toml"));
    let sources = AdminSources {
        snapshot: snapshot_store,
        config: ConfigSource {
            path: config_path.clone(),
            validator: Some(validator.clone()),
        },
        keys: reports::keys_source(wallet_provider, &facts),
        signers: reports::signers_report(node_config, signer_runtime.as_deref(), &facts),
        tee: reports::tee_report(node_config, &facts),
        peers: Some(peer_store),
        logs: reports::logs_source(),
        metrics: Some(Arc::new(|| {
            String::from_utf8_lossy(&crate::ops::metrics::gather_prometheus()).into_owned()
        })),
        roles: Some(reports::roles_source(
            &config_path,
            protocol_settings.network,
            facts,
        )),
        monitoring: Some(reports::monitoring_source(&config_path)),
        #[cfg(feature = "ai-diagnostics")]
        ai_agent: Some(reports::ai_agent_source(
            &config_path,
            ai_agent_runtime.clone(),
        )),
        #[cfg(not(feature = "ai-diagnostics"))]
        ai_agent: None,
        backup: Some({
            let backup = Arc::clone(&backup);
            Arc::new(move || backup.status())
        }),
        storage: Some({
            let store_stat = Arc::clone(&store_stat);
            Arc::new(move || store_stat.status())
        }),
        actions: actions::admin_actions(
            cli,
            protocol_settings,
            validator,
            #[cfg(feature = "ai-diagnostics")]
            &ai_agent_runtime,
            backup,
            store_stat,
            &system,
            configured_path(node_config),
        ),
    };

    let shutdown = tasks.cancellation_token();
    tasks.spawn("admin console", async move {
        if let Err(err) =
            neo_rpc_server::admin::api::serve_admin(server_config, sources, async move {
                shutdown.cancelled().await;
            })
            .await
        {
            error!(target: "neo::admin", error = %err, "admin console failed");
        }
    });
    info!(target: "neo::admin", port, "admin console enabled");
}
