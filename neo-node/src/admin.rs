//! Admin console assembly: adapts the running node into `neo-admin` sources.
//!
//! The console itself is node-agnostic (`neo-admin`); this module is the
//! embedder that injects the live node: a one-second status pump feeding
//! [`neo_rpc_server::admin::NodeSnapshotStore`], the TOML profile with the node's own
//! loader as write validator, the wallet provider as read-only key source,
//! and the signer/TEE posture resolved at startup.

use std::sync::Arc;

use neo_protocol::ProtocolSettings;
use neo_rpc_server::admin::{
    AdminServerConfig, AdminSources, ConfigSource, NodeSnapshotStore, PeerTableStore,
};
use neo_system::NeoSystem;
use zeroize::Zeroizing;

#[cfg(feature = "ai-diagnostics")]
use crate::ai_agent::AiAgentRuntime;
use crate::cli::NodeCli;
use crate::config::NodeConfig;
use crate::keystore::signing_provider::NodeSignerRuntime;
use crate::keystore::wallet_provider::NodeWalletProvider;
use crate::ops::store_stat::StoreStatController;
use crate::startup::BackgroundTasks;
use crate::sync::backup::BackupController;

mod actions;
mod bootstrap;
mod council;
mod neo3scan;
mod profile;
mod reports;
mod signing;
mod snapshot;
use signing::{manual_signer, validate_signing_profile};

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
    /// The startup wallet path takes precedence over the TOML binding.
    pub wallet_pinned: bool,
    /// Active unified signer backend label (covers walletless TPM2/Remote/TEE/TSS).
    pub signer_backend_label: Option<&'static str>,
    /// Active unified signer security level label (`"hsm"`, `"hardware"`, `"host-sealed"`, `"software"`).
    pub signer_security_level: Option<&'static str>,
    /// OracleService was installed. Its active status follows designation.
    pub oracle_enabled: bool,
    /// StateService is enabled, including non-signing nodes.
    pub state_service_enabled: bool,
    /// A state-root signer was bound during startup.
    pub state_signing: bool,
    /// Transaction signing is installed on RPC or the dedicated console.
    pub transaction_signing: bool,
    /// A dBFT controller was installed.
    pub consensus_enabled: bool,
    /// The RPC server is listening.
    pub rpc_live: bool,
    /// Effective RPC VM work limit, when RPC is running.
    pub rpc_max_gas_invoke: Option<i64>,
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

pub(crate) struct AdminSetup {
    pub(crate) server: AdminServerConfig,
    pub(crate) access: neo_rpc_server::admin::AdminAccessOptions,
    backup_root: Option<std::path::PathBuf>,
}

pub(crate) struct BoundAdmin {
    listener: neo_rpc_server::admin::api::AdminListener,
    policy_file: Option<std::path::PathBuf>,
    backup_root: Option<std::path::PathBuf>,
}

/// NeoFS uses a native profile and wallet outside the N3 configuration.
/// Neither a shared policy nor an Agent credential can be one of those files.
pub(crate) fn check_neofs_paths(
    cli: &NodeCli,
    config: &NodeConfig,
    paths: &[std::path::PathBuf],
) -> anyhow::Result<()> {
    let conflicts = |file: &std::path::Path| {
        paths
            .iter()
            .any(|native| profile::wallet_paths_match(file, native))
    };
    anyhow::ensure!(
        !conflicts(&policy_path(cli, config, None)),
        "use an admin policy file separate from the NeoFS profile, wallet and storage"
    );
    #[cfg(feature = "mcp")]
    if cli.agent {
        for token in [&cli.agent_token_file, &cli.agent_control_token_file]
            .into_iter()
            .flatten()
        {
            anyhow::ensure!(
                !conflicts(token),
                "use Agent credentials separate from the NeoFS profile, wallet and storage"
            );
        }
    }
    Ok(())
}

impl AdminSetup {
    pub(crate) async fn bind(self) -> anyhow::Result<BoundAdmin> {
        let policy_file = self.access.policy_file.clone();
        let listener =
            neo_rpc_server::admin::api::AdminListener::bind(self.server, self.access).await?;
        Ok(BoundAdmin {
            listener,
            policy_file,
            backup_root: self.backup_root,
        })
    }
}

fn persistent_storage(config: &NodeConfig) -> bool {
    !crate::config::uses_memory(config.storage_backend())
}

fn policy_path(cli: &NodeCli, config: &NodeConfig, storage: Option<&str>) -> std::path::PathBuf {
    cli.admin_policy_file
        .clone()
        .or_else(|| cli.config.as_ref().map(|p| p.with_extension("admin.json")))
        .or_else(|| {
            storage
                .filter(|_| persistent_storage(config))
                .map(|dir| std::path::Path::new(dir).join("admin-access.json"))
        })
        .unwrap_or_else(|| {
            std::path::PathBuf::from(format!(
                "neo-admin-{}.json",
                cli.admin_port.unwrap_or(49340)
            ))
        })
}

#[cfg(feature = "mcp")]
pub(crate) fn prepare_agent_access(
    cli: &NodeCli,
    config: &NodeConfig,
    storage: Option<&str>,
    web: Option<&AdminSetup>,
) -> anyhow::Result<Option<neo_rpc_server::admin::api::AgentAccess>> {
    use crate::startup::services::read_labeled_secret_file;
    let Some(_) = cli.agent_listener() else {
        return Ok(None);
    };
    let path = policy_path(cli, config, storage);
    profile::ConsoleFiles::new(cli, Some(&path))
        .validate(config)
        .map_err(anyhow::Error::msg)?;
    let read = read_labeled_secret_file(
        cli.agent_token_file
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("--agent requires --agent-token-file"))?,
        "agent token",
    )?;
    let control = cli
        .agent_control_token_file
        .as_deref()
        .map(|file| read_labeled_secret_file(file, "agent control token"))
        .transpose()?;
    let access = neo_rpc_server::admin::api::AgentAccess::new(
        neo_rpc_server::admin::AdminAccessOptions {
            policy_file: Some(path),
            ..Default::default()
        },
        read.as_str(),
        control.as_ref().map(|value| value.as_str()),
        web.and_then(|s| s.server.token.as_ref())
            .map(|value| value.as_str()),
    )?;
    Ok(Some(access))
}

#[cfg(feature = "mcp")]
impl BoundAdmin {
    pub(crate) fn share_agent_policy(&self, access: &mut neo_rpc_server::admin::api::AgentAccess) {
        access.share_policy(&self.listener);
    }
}

/// Service planning can verify the effective role and RPC mode without
/// accessing the wallet, token or policy owned by the service account.
pub(crate) fn plan_web_listener(
    cli: &NodeCli,
    config: &NodeConfig,
) -> anyhow::Result<Option<std::net::SocketAddr>> {
    use crate::config::NodeRole;
    let Some(address) = cli.web_listener()? else {
        return Ok(None);
    };
    if cli.admin_signing {
        anyhow::ensure!(
            !cli.rpc_hardened
                && !cli.rpc_exchange
                && matches!(
                    config.role,
                    None | Some(NodeRole::Full | NodeRole::Dev | NodeRole::Council)
                ),
            "--admin-signing requires a dedicated transaction wallet on a full, dev or Council node without --rpc-hardened or --rpc-exchange"
        );
    }
    Ok(Some(address))
}

/// Resolve credentials and check the access policy before any node service opens.
pub(crate) fn prepare_admin(
    cli: &NodeCli,
    config: &NodeConfig,
    storage: Option<&str>,
) -> anyhow::Result<Option<AdminSetup>> {
    use crate::config::NodeRole;
    use anyhow::ensure;
    let Some(address) = plan_web_listener(cli, config)? else {
        return Ok(None);
    };
    let port = address.port();
    let bind = address.ip();
    let backup_root = cli
        .admin_backup_root
        .as_deref()
        .map(|root| {
            ensure!(
                root.is_dir(),
                "--admin-backup-root must be an existing directory"
            );
            let root = std::fs::canonicalize(root)?;
            ensure!(
                root.parent().is_some(),
                "--admin-backup-root must not be a filesystem root"
            );
            Ok::<_, anyhow::Error>(root)
        })
        .transpose()?;
    let token = if let Some(path) = cli.admin_token_file.as_deref() {
        Some(crate::startup::services::read_labeled_secret_file(
            path,
            "admin token",
        )?)
    } else {
        cli.admin_token.clone().map(Zeroizing::new)
    };
    let server = AdminServerConfig {
        bind,
        port,
        token,
        trusted_proxy: cli.admin_trusted_proxy,
    };
    let policy_file = policy_path(cli, config, storage);
    profile::ConsoleFiles::new(cli, Some(&policy_file))
        .validate(config)
        .map_err(anyhow::Error::msg)?;
    let access = neo_rpc_server::admin::AdminAccessOptions {
        policy_file: Some(policy_file),
        public_origin: cli.admin_public_origin.clone(),
        manual_signing: cli.admin_signing,
    };
    access.validate(&server)?;
    if cli.admin_signing {
        let path = if config.role == Some(NodeRole::Council) {
            crate::startup::services::council_wallet_path(cli, config)?
        } else {
            crate::startup::services::resolve_wallet_config(cli, config)?.map(|(p, _)| p)
        };
        let Some(path) = path else {
            anyhow::bail!("--admin-signing requires a configured NEP-6 wallet");
        };
        ensure!(
            path.is_file()
                && !path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("db3")),
            "--admin-signing requires a readable NEP-6 wallet file"
        );
        validate_signing_profile(config, Some(&path))?;
    }
    Ok(Some(AdminSetup {
        server,
        access,
        backup_root,
    }))
}

/// Starts the admin console only after preflight and signer initialization.
#[allow(clippy::too_many_arguments)]
pub(crate) fn start_admin_console(
    tasks: &BackgroundTasks,
    setup: BoundAdmin,
    integrations: neo_rpc_server::admin::JsonSource,
    cli: &NodeCli,
    node_config: &NodeConfig,
    protocol_settings: &ProtocolSettings,
    operator_pool: neo_rpc_server::admin::AdminMempool,
    storage_path: Option<String>,
    backend_name: Option<String>,
    wallet_provider: Option<Arc<NodeWalletProvider>>,
    signer_runtime: Option<Arc<NodeSignerRuntime>>,
    #[cfg(feature = "ai-diagnostics")] ai_agent_runtime: Arc<AiAgentRuntime>,
    facts: AdminNodeFacts,
) -> anyhow::Result<()> {
    let system = Arc::clone(operator_pool.system());
    let BoundAdmin {
        listener,
        policy_file,
        backup_root,
    } = setup;
    let council = if node_config.role == Some(crate::config::NodeRole::Council) {
        Some(council::CouncilBridge::new(
            node_config.role_key()?,
            facts.rpc_max_gas_invoke,
        ))
    } else {
        None
    };
    let transaction_signing = cli.admin_signing.then(|| {
        manual_signer(
            Arc::clone(&system),
            wallet_provider.clone(),
            signer_runtime.as_deref(),
            node_config
                .signer_service
                .as_ref()
                .map_or(0, |s| s.max_fee_units),
            council.clone(),
        )
    });

    let sync_progress = crate::sync::progress::SyncProgress::of(&system);
    let snapshot_store = NodeSnapshotStore::new(snapshot::initial_snapshot(
        node_config,
        protocol_settings,
        &system,
        storage_path.as_deref(),
        backend_name.as_deref(),
        &facts,
    ))
    .with_role(node_config.role.map(|role| role.to_string()))
    .with_sync_progress(Arc::new(move || {
        serde_json::json!(sync_progress.snapshot())
    }))
    .with_explorer_port(cli.explorer_listener());
    let peer_store = PeerTableStore::new();
    // Backups, disk statistics and the status pump follow the running store.
    // The profile validator resolves next boot's path independently.
    let backup = Arc::new(BackupController::new(system.clone(), storage_path.clone()));
    let store_stat = Arc::new(StoreStatController::new(
        system.clone(),
        storage_path.clone(),
    ));

    snapshot::spawn_status_pump(
        tasks,
        system.clone(),
        storage_path,
        snapshot_store.clone(),
        peer_store.clone(),
    );

    let overrides = profile::deployment_options(cli, node_config);
    let files = Arc::new(profile::ConsoleFiles::new(cli, policy_file.as_deref()));
    let validator = profile::profile_validator(
        protocol_settings,
        Arc::clone(&overrides),
        crate::startup::cli_supplies_wallet(cli),
        Arc::clone(&files),
    );

    // Built-in profiles have no backing file. Never assume an unrelated
    // neo-node.toml in the process working directory is the active profile.
    let config_path = cli.config.clone().unwrap_or_default();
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
        metrics: Some({
            let execution_stats = Arc::downgrade(&system.execution_stats());
            Arc::new(move || {
                String::from_utf8_lossy(&crate::ops::metrics::gather_prometheus(&execution_stats))
                    .into_owned()
            })
        }),
        roles: Some(reports::roles_source(
            &config_path,
            signer_runtime.as_deref(),
            facts,
            node_config,
            Arc::clone(&overrides),
            &system,
        )?),
        monitoring: Some(reports::monitoring_source(
            &config_path,
            node_config,
            Arc::clone(&overrides),
        )),
        #[cfg(feature = "ai-diagnostics")]
        ai_agent: Some(reports::ai_agent_source(
            &config_path,
            node_config,
            overrides,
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
            files,
            council.and_then(|bridge| {
                bridge.site_action(protocol_settings.network, transaction_signing.clone())
            }),
            transaction_signing,
            protocol_settings,
            operator_pool,
            validator,
            #[cfg(feature = "ai-diagnostics")]
            &ai_agent_runtime,
            backup,
            store_stat,
            actions::ActionPaths::new(&config_path, node_config, backup_root),
        ),
    };

    let shutdown = tasks.cancellation_token();
    let serving =
        listener.serve_with_integrations(sources, Some(integrations), shutdown.cancelled_owned());
    tasks.spawn("admin console", serving);
    Ok(())
}
