//! Signer backend setup, service role wiring, and graceful node shutdown orchestration.

use super::super::anchor_store::persist_anchors_from_system;
use super::super::ban_list_store::persist_ban_list;
use super::super::mempool_store::persist_mempool;
#[cfg(feature = "tee")]
use super::super::services::maybe_enable_tee_wallet;
use super::super::services::{
    maybe_enable_dbft_consensus, maybe_enable_hsm_wallet, maybe_enable_state_service_verification,
    maybe_open_wallet, setup_wallet_provider,
};
use super::super::signal::{wait_for_live_stop_height, wait_for_shutdown_signal};
use super::super::tasks::{BackgroundTasks, DEFAULT_BACKGROUND_TASK_SHUTDOWN};
use crate::cli::NodeCli;
use crate::config::{DbftSettings, NodeConfig, NodeRole, SignerProviderKind};
use crate::consensus::rpc::RpcServerConsensus;
use crate::keystore::signing_provider::{
    ActiveSignerBackend, NodeSignerRuntime, ORACLE_SIGNING_PRINCIPAL, STATE_SIGNING_PRINCIPAL,
    initialize_signer_service,
};
use crate::keystore::wallet_provider::NodeWalletProvider;
use anyhow::{Context, Result};
use neo_keystore::signing::SecurityLevel;
use neo_oracle::OracleService;
use neo_protocol::ProtocolSettings;
use neo_rpc_server::RpcServer;
use neo_rpc_server::application_logs::ApplicationLogsService;
use neo_rpc_server::tokens_tracker::TokensTrackerService;
use neo_system::NeoSystem;
use neo_system::events::handlers::{CommittedHandler, CommittingHandler, WalletChangedHandler};
use neo_system::state_service::StateServiceSettings;
use parking_lot::RwLock as ParkingRwLock;
use std::sync::Arc;
#[cfg(feature = "tee")]
use tracing::error;
use tracing::{info, warn};

pub(super) struct RoleInitContext<'a> {
    pub(super) tasks: &'a BackgroundTasks,
    pub(super) cli: &'a NodeCli,
    pub(super) node_config: &'a NodeConfig,
    pub(super) protocol_settings: &'a ProtocolSettings,
    pub(super) rpc_server: &'a Option<Arc<ParkingRwLock<RpcServer>>>,
    pub(super) system: &'a Arc<NeoSystem>,
    pub(super) oracle_service: &'a Option<Arc<OracleService>>,
    pub(super) state_service_auto_verify: bool,
    pub(super) state_service_settings: &'a Option<StateServiceSettings>,
    pub(super) dbft_settings: &'a Option<DbftSettings>,
    pub(super) council_wallet: Option<Arc<neo_wallets::Nep6Wallet>>,
    #[cfg(feature = "tee")]
    pub(super) tee_runtime: Option<&'a Arc<crate::keystore::tee_integration::TeeRuntime>>,
}

#[cfg_attr(not(feature = "admin"), allow(dead_code))]
pub(super) struct SigningSetup {
    pub(super) wallet_provider: Option<Arc<NodeWalletProvider>>,
    #[allow(dead_code)]
    pub(super) signer_runtime: Option<Arc<NodeSignerRuntime>>,
    pub(super) hsm_wallet_enabled: bool,
    pub(super) tee_wallet_enabled: bool,
    pub(super) nep6_wallet_enabled: bool,
}

/// Council uses a private provider for Web metadata and explicit approvals
/// only. Never attach it to RPC or automatic signing services.
fn initialize_council(ctx: RoleInitContext<'_>) -> Result<SigningSetup> {
    anyhow::ensure!(
        ctx.dbft_settings.is_none()
            && ctx.oracle_service.is_none()
            && !ctx.state_service_auto_verify,
        "council cannot run automatic signing services"
    );
    #[cfg(feature = "admin")]
    let signer_runtime = if ctx.cli.admin_signing {
        anyhow::ensure!(
            ctx.cli.web,
            "council manual signing requires --web --admin-signing"
        );
        let wallet = ctx
            .council_wallet
            .as_ref()
            .context("council manual signing requires a locked NEP-6 wallet")?;
        Some(
            crate::keystore::signing_provider::initialize_council_signer(
                ctx.node_config,
                ctx.protocol_settings.network,
                wallet,
            )?,
        )
    } else {
        None
    };
    #[cfg(not(feature = "admin"))]
    let signer_runtime = None;
    let wallet_provider = ctx.council_wallet.map(|wallet| {
        let provider = Arc::new(NodeWalletProvider::new());
        provider.set_wallet(Some(wallet));
        provider
    });
    Ok(SigningSetup {
        nep6_wallet_enabled: wallet_provider.is_some(),
        wallet_provider,
        signer_runtime,
        hsm_wallet_enabled: false,
        tee_wallet_enabled: false,
    })
}

pub(super) async fn initialize_signing_and_roles(ctx: RoleInitContext<'_>) -> Result<SigningSetup> {
    if ctx.node_config.role == Some(NodeRole::Council) {
        return initialize_council(ctx);
    }
    let needs_wallet_provider = ctx.state_service_auto_verify
        || ctx.oracle_service.is_some()
        || ctx.dbft_settings.is_some()
        || ctx
            .node_config
            .signer_service
            .as_ref()
            .is_some_and(|settings| settings.enabled);
    let isolated = None;
    let wallet_rpc = if super::super::cli::rpc_wallet_disabled(ctx.cli) {
        &isolated
    } else {
        ctx.rpc_server
    };
    // Track the wallet already used by ordinary RPC and its change callback.
    // Web alone must never cause an otherwise unused wallet to be loaded.
    #[cfg(feature = "admin")]
    let needs_wallet_provider = needs_wallet_provider || (ctx.cli.web && wallet_rpc.is_some());
    let wallet_provider = needs_wallet_provider.then(|| Arc::new(NodeWalletProvider::new()));
    if let Some(server) = ctx.rpc_server.as_ref()
        && ctx
            .dbft_settings
            .as_ref()
            .is_some_and(|settings| settings.network == ctx.protocol_settings.network)
    {
        server
            .write()
            .register_handlers(RpcServerConsensus::register_handlers());
    }

    let hsm_wallet_enabled = maybe_enable_hsm_wallet(
        ctx.cli,
        ctx.node_config,
        ctx.rpc_server,
        wallet_provider.as_ref(),
        ctx.system,
    )
    .await?;

    #[cfg(feature = "tee")]
    let tee_wallet_enabled = maybe_enable_tee_wallet(
        ctx.cli,
        ctx.node_config,
        ctx.rpc_server,
        wallet_provider.as_ref(),
        ctx.system,
        ctx.tee_runtime,
        hsm_wallet_enabled,
    )
    .context("failed to initialize TEE wallet")?;

    #[cfg(not(feature = "tee"))]
    let tee_wallet_enabled = false;

    let nep6_wallet_enabled = if !hsm_wallet_enabled && !tee_wallet_enabled {
        maybe_open_wallet(
            ctx.cli,
            ctx.node_config,
            ctx.rpc_server,
            wallet_provider.as_ref(),
            ctx.system,
        )?
    } else {
        false
    };

    let mut active_signer_backend = None;
    #[cfg(feature = "hsm")]
    if hsm_wallet_enabled {
        active_signer_backend = Some(ActiveSignerBackend {
            kind: SignerProviderKind::Hsm,
            security_level: SecurityLevel::Hsm,
            hardware_attested: false,
        });
    }
    if tee_wallet_enabled {
        // The enclave wallet only carries the hardware TEE boundary when the
        // enclave evidence was verified; a simulated or debug enclave stays
        // host-sealed, so a `hardware_tee` provider is refused against it.
        #[cfg(feature = "tee")]
        let hardware_attested = ctx
            .tee_runtime
            .is_some_and(|runtime| runtime.hardware_attested());
        #[cfg(not(feature = "tee"))]
        let hardware_attested = false;
        active_signer_backend = Some(if hardware_attested {
            ActiveSignerBackend {
                kind: SignerProviderKind::HardwareTee,
                security_level: SecurityLevel::HardwareTee,
                hardware_attested,
            }
        } else {
            ActiveSignerBackend {
                kind: SignerProviderKind::HostSealedTee,
                security_level: SecurityLevel::HostSealed,
                hardware_attested,
            }
        });
    } else if nep6_wallet_enabled {
        active_signer_backend = Some(ActiveSignerBackend {
            kind: SignerProviderKind::Nep6,
            security_level: SecurityLevel::Software,
            hardware_attested: false,
        });
    }

    let signer_runtime = initialize_signer_service(
        ctx.node_config.signer_service.as_ref(),
        ctx.protocol_settings.network,
        wallet_provider.as_ref(),
        active_signer_backend,
    )
    .context("failed to initialize unified signer service")?;
    if matches!(
        ctx.node_config.role,
        Some(NodeRole::Oracle | NodeRole::StateValidator)
    ) {
        use neo_wallets::WalletProvider;
        let key = ctx
            .node_config
            .role_key()?
            .context("missing designated signing identity")?;
        let hash = neo_execution::Contract::create_signature_contract(key).script_hash();
        let account = wallet_provider
            .as_ref()
            .and_then(|provider| provider.get_wallet())
            .and_then(|wallet| wallet.get_account(&hash))
            .context("role signing account is absent from the active wallet")?;
        anyhow::ensure!(
            !account.is_locked() && account.has_key(),
            "role signing account is locked or watch-only"
        );
    }
    #[cfg(feature = "admin")]
    if ctx.cli.admin_signing {
        use neo_wallets::WalletProvider;
        anyhow::ensure!(
            nep6_wallet_enabled && signer_runtime.is_some(),
            "manual web signing requires a dedicated NEP-6 wallet and transaction signer"
        );
        // The service has finished checking its bindings. Revoke access
        // immediately, even if a later startup step fails.
        wallet_provider
            .as_ref()
            .and_then(|provider| provider.get_wallet())
            .context("manual signing wallet unavailable")?
            .lock();
    }
    if let Some(server) = ctx.rpc_server.as_ref()
        && !super::super::cli::rpc_wallet_disabled(ctx.cli)
    {
        server
            .write()
            .set_signer_runtime(
                signer_runtime
                    .as_ref()
                    .map(|runtime| runtime.transaction_runtime()),
            )
            .map_err(anyhow::Error::msg)
            .context("failed to install authenticated RPC signer runtime")?;
    }

    // Attachment replays the loaded wallet synchronously. Role handlers must
    // see it immediately, even if the wallet listener has not been scheduled.
    if let Some(provider) = &wallet_provider {
        setup_wallet_provider(wallet_rpc, ctx.system, provider)
            .context("failed to initialise wallet provider")?;
    }

    let state_signer = if ctx.state_service_auto_verify {
        let runtime = signer_runtime
            .as_ref()
            .context("state root verification requires the unified signer service")?;
        runtime.ensure_purpose(&neo_keystore::signing::SignPurpose::StateRoot)?;
        Some(
            runtime
                .trusted_client(
                    STATE_SIGNING_PRINCIPAL,
                    "node-local-state-service",
                    "sign:state-root",
                )
                .map_err(|error| anyhow::anyhow!(error.to_string()))?,
        )
    } else {
        None
    };
    maybe_enable_state_service_verification(
        ctx.system,
        ctx.state_service_settings,
        wallet_provider.as_ref(),
        state_signer.clone(),
    )
    .context("failed to initialise state service verification")?;
    if ctx.node_config.role == Some(NodeRole::StateValidator) {
        crate::state_validator::start(
            ctx.tasks,
            ctx.system,
            ctx.node_config
                .role_key()?
                .context("missing state signing identity")?,
            state_signer.context("missing state signing service")?,
        )?;
    }

    if let Some(oracle) = ctx.oracle_service.as_ref() {
        let runtime = signer_runtime
            .as_ref()
            .context("OracleService requires the unified signer service")?;
        runtime.ensure_purpose(&neo_keystore::signing::SignPurpose::OracleResponse)?;
        let client = runtime
            .trusted_client(
                ORACLE_SIGNING_PRINCIPAL,
                "node-local-oracle-service",
                "sign:oracle-response",
            )
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        oracle.set_signer_client(client);
        // Defer handler registration until the authenticated signer is installed so
        // `auto_start = true` or incoming committing blocks cannot start Oracle work
        // without a signer.
        ctx.system
            .register_committing_handler(
                Arc::clone(oracle) as Arc<dyn CommittingHandler + Send + Sync>
            )
            .map_err(|e| anyhow::anyhow!(e.to_string()))
            .context("failed to register OracleService committing handler")?;
        ctx.system
            .register_committed_handler(
                Arc::clone(oracle) as Arc<dyn CommittedHandler + Send + Sync>
            )
            .map_err(|e| anyhow::anyhow!(e.to_string()))
            .context("failed to register OracleService committed handler")?;
        ctx.system
            .register_wallet_changed_handler(
                Arc::clone(oracle) as Arc<dyn WalletChangedHandler + Send + Sync>
            )
            .map_err(|e| anyhow::anyhow!(e.to_string()))
            .context("failed to register OracleService wallet handler")?;
    }

    maybe_enable_dbft_consensus(
        ctx.dbft_settings,
        ctx.protocol_settings,
        ctx.system,
        wallet_provider.as_ref(),
        signer_runtime.as_ref(),
    )
    .context("failed to initialise dBFT consensus")?;

    Ok(SigningSetup {
        wallet_provider,
        signer_runtime,
        hsm_wallet_enabled,
        tee_wallet_enabled,
        nep6_wallet_enabled,
    })
}

/// Include legacy sections and plugin settings after resolution. Even a
/// manually activated dBFT controller can start signing during a check.
pub(super) fn stagger_upgrades(
    role: Option<NodeRole>,
    dbft: Option<&DbftSettings>,
    oracle: bool,
    state_signing: bool,
) -> bool {
    dbft.is_some()
        || oracle
        || state_signing
        || matches!(
            role,
            Some(
                NodeRole::Consensus
                    | NodeRole::Candidate
                    | NodeRole::StateValidator
                    | NodeRole::Oracle
            )
        )
}

pub(super) struct ShutdownContext<'a> {
    pub(super) devnet_member: bool,
    pub(super) stop_on_eof: bool,
    pub(super) live_stop_height: Option<u32>,
    pub(super) shutdown_drain_secs: u64,
    pub(super) upgrade_watch_dir: Option<std::path::PathBuf>,
    pub(super) autoupgrade: bool,
    pub(super) stagger_upgrades: bool,
    pub(super) node_config: &'a NodeConfig,
    pub(super) storage_dir: Option<&'a std::path::Path>,
    pub(super) system: Arc<NeoSystem>,
    pub(super) background_tasks: BackgroundTasks,
    pub(super) rpc_server: Option<Arc<ParkingRwLock<RpcServer>>>,
    pub(super) health_state: Option<Arc<tokio::sync::RwLock<crate::ops::health::HealthState>>>,
    pub(super) application_logs_service: Option<&'a ApplicationLogsService>,
    pub(super) tokens_tracker_service: Option<&'a TokensTrackerService>,
    pub(super) oracle_service: Option<&'a Arc<OracleService>>,
    pub(super) systemd_watchdog: Option<super::super::signal::SystemdWatchdog>,
    #[cfg(feature = "tee")]
    pub(super) tee_runtime: Option<&'a Arc<crate::keystore::tee_integration::TeeRuntime>>,
}

async fn wait_for_staged_upgrade_plan(system: Arc<NeoSystem>, upgrade_dir: std::path::PathBuf) {
    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(2));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_rejected = None;
    loop {
        ticker.tick().await;
        let current_height = system.current_block_index();
        let dir = upgrade_dir.clone();
        let prev_rejected = last_rejected.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            let Ok(Some(plan)) = crate::ops::upgrade::read_upgrade_plan(&dir) else {
                return Ok(None);
            };
            if !crate::ops::upgrade::should_trigger_plan_at_height(&plan, current_height) {
                return Ok(None);
            }
            if prev_rejected.as_deref() == Some(&plan) {
                return Ok(None);
            }
            if let Err(err) = crate::ops::upgrade::verify_staged_plan(&plan) {
                return Err((Arc::new(plan), err));
            }
            match crate::ops::upgrade::record_upgrade_trigger(&dir, &plan, std::process::id()) {
                Ok(true) => Ok(Some(plan)),
                Ok(false) => Ok(None),
                Err(err) => {
                    warn!(target: "neo::upgrade", error = %err, "could not record upgrade trigger; retrying");
                    Ok(None)
                }
            }
        })
        .await;
        match outcome {
            Ok(Ok(Some(plan))) => {
                info!(
                    target: "neo::upgrade",
                    target_version = %plan.target_version,
                    apply_at_height = ?plan.apply_at_height,
                    current_height,
                    "staged upgrade trigger reached; beginning graceful drain and live swap"
                );
                return;
            }
            Ok(Ok(None)) => {}
            Ok(Err((plan, err))) => {
                warn!(
                    target: "neo::upgrade",
                    error = %err,
                    "ignoring staged upgrade plan that failed SHA-256 verification (will retry only if plan changes)"
                );
                last_rejected = Some(plan);
            }
            Err(err) => {
                warn!(target: "neo::upgrade", error = %err, "upgrade plan watcher task failed");
            }
        }
    }
}

pub(super) async fn wait_and_shutdown(ctx: ShutdownContext<'_>) -> Result<super::StartupOutcome> {
    let stop = super::super::signal::stop_requested(ctx.devnet_member || ctx.stop_on_eof);
    // A manual height plan or a shutdown can interrupt an in-flight release
    // check. Only a supervised child with explicit consent can schedule one.
    let upgrade = async {
        let Some(dir) = ctx.upgrade_watch_dir.as_ref() else {
            return std::future::pending::<()>().await;
        };
        let manual = wait_for_staged_upgrade_plan(ctx.system.clone(), dir.clone());
        let Some(work) = crate::ops::upgrade::automatic::worker_dir(ctx.autoupgrade) else {
            return manual.await;
        };
        tokio::select! {
            biased;
            () = manual => {}
            () = crate::ops::upgrade::automatic::wait(dir, work, ctx.stagger_upgrades) => {}
        }
    };
    let upgrade_triggered = tokio::select! {
        biased;
        result = stop => { result?; false },
        () = wait_for_live_stop_height(ctx.system.clone(), ctx.live_stop_height.unwrap_or_default()),
            if ctx.live_stop_height.is_some() => false,
        () = upgrade => true,
    };

    // 0. Graceful load-balancer drain window: flip `/healthz` and `/readyz` to
    // 503 immediately while keeping `/live` at 200 OK and RPC serving in-flight
    // requests so active-active HA clusters shift traffic with zero drops.
    ctx.system.set_draining(true);
    if let Some(health) = ctx.health_state.as_ref() {
        health.write().await.is_draining = true;
    }
    // A supervised swap is an internal restart. STOPPING is final for the
    // entire systemd service, including the supervisor and its next child.
    if upgrade_triggered {
        super::super::signal::notify_systemd("STATUS=Applying node upgrade");
    } else {
        let drain_grace_usec = ctx
            .shutdown_drain_secs
            .saturating_add(90)
            .saturating_mul(1_000_000);
        super::super::signal::notify_systemd(&format!(
            "STOPPING=1\nEXTEND_TIMEOUT_USEC={drain_grace_usec}"
        ));
    }
    if ctx.shutdown_drain_secs > 0 {
        info!(
            target: "neo",
            drain_secs = ctx.shutdown_drain_secs,
            upgrade_triggered,
            "entering graceful load-balancer drain window (/healthz and /readyz now 503; RPC stays live for in-flight traffic)"
        );
        tokio::select! {
            () = tokio::time::sleep(std::time::Duration::from_secs(ctx.shutdown_drain_secs)) => {}
            () = wait_for_shutdown_signal() => {
                warn!(target: "neo", "second shutdown signal received; skipping remaining drain window");
            }
        }
    }

    // 1. Flip liveness/shutdown state after LB drain completes.
    if let Some(health) = ctx.health_state.as_ref() {
        health.write().await.is_shutting_down = true;
    }

    shutdown_services_and_flush(ShutdownPlan {
        persist_state: true,
        devnet_member: ctx.devnet_member,
        node_config: ctx.node_config,
        storage_dir: ctx.storage_dir,
        system: ctx.system,
        background_tasks: ctx.background_tasks,
        rpc_server: ctx.rpc_server,
        application_logs_service: ctx.application_logs_service,
        tokens_tracker_service: ctx.tokens_tracker_service,
        oracle_service: ctx.oracle_service,
        systemd_watchdog: ctx.systemd_watchdog,
        #[cfg(feature = "tee")]
        tee_runtime: ctx.tee_runtime,
    })
    .await?;

    info!(target: "neo", upgrade_triggered, "shutdown complete");
    Ok(if upgrade_triggered {
        super::StartupOutcome::UpgradeSwap
    } else {
        super::StartupOutcome::CleanExit
    })
}

pub(super) struct ShutdownPlan<'a> {
    pub(super) persist_state: bool,
    pub(super) devnet_member: bool,
    pub(super) node_config: &'a NodeConfig,
    pub(super) storage_dir: Option<&'a std::path::Path>,
    pub(super) system: Arc<NeoSystem>,
    pub(super) background_tasks: BackgroundTasks,
    pub(super) rpc_server: Option<Arc<ParkingRwLock<RpcServer>>>,
    pub(super) application_logs_service: Option<&'a ApplicationLogsService>,
    pub(super) tokens_tracker_service: Option<&'a TokensTrackerService>,
    pub(super) oracle_service: Option<&'a Arc<OracleService>>,
    pub(super) systemd_watchdog: Option<super::super::signal::SystemdWatchdog>,
    #[cfg(feature = "tee")]
    pub(super) tee_runtime: Option<&'a Arc<crate::keystore::tee_integration::TeeRuntime>>,
}

/// Tears down partially started runtime services, flushes storage, stops the
/// watchdog, and clears `RUNNING.lock` without overwriting saved pool/peer files.
pub(super) async fn cleanup_failed_startup(plan: ShutdownPlan<'_>) {
    if let Err(err) = shutdown_services_and_flush(plan).await {
        warn!(target: "neo", error = %err, "cleanup after failed startup reported an error");
    }
}

async fn shutdown_services_and_flush(plan: ShutdownPlan<'_>) -> Result<()> {
    // 2. Stop consensus and oracle producers before draining external listeners.
    if let Ok(Some(controller)) = plan
        .system
        .context()
        .get_service::<crate::consensus::DbftConsensusController>()
    {
        controller
            .stop_async(std::time::Duration::from_secs(5))
            .await;
    }
    if let Some(oracle) = plan.oracle_service {
        oracle.stop();
    }
    if let Ok(Some(voter)) = plan
        .system
        .get_service::<crate::state_validator::StateVoter>()
    {
        voter.stop().await;
    }

    // 3. Drain RPC & WebSocket server, then stop node background tasks before state shutdown.
    if let Some(server) = plan.rpc_server {
        match tokio::task::spawn_blocking(move || {
            if let Some(mut guard) = server.try_write_for(std::time::Duration::from_secs(5)) {
                let handle = tokio::runtime::Handle::try_current().ok();
                if let Some(rt) = handle {
                    rt.block_on(guard.stop_rpc_server_async(std::time::Duration::from_secs(5)));
                } else {
                    guard.stop_rpc_server();
                }
                true
            } else {
                false
            }
        })
        .await
        {
            Ok(true) => {}
            Ok(false) => {
                warn!(target: "neo", "timed out acquiring RPC server write lock during shutdown");
            }
            Err(err) => {
                warn!(target: "neo", %err, "RPC server shutdown task failed");
            }
        }
    }
    if !plan
        .background_tasks
        .shutdown(DEFAULT_BACKGROUND_TASK_SHUTDOWN)
        .await
    {
        warn!(target: "neo", "background task shutdown timed out");
    }

    // 4. Persist live pool/bans/anchors while NeoSystem still owns state, then tear down TEE.
    if plan.persist_state {
        persist_mempool(plan.node_config, &plan.system);
        persist_ban_list(plan.node_config, &plan.system);
        if !plan.devnet_member {
            persist_anchors_from_system(plan.node_config, &plan.system).await;
        }
    }

    #[cfg(feature = "tee")]
    if let Some(runtime) = plan.tee_runtime {
        crate::keystore::tee_integration::clear_active_runtime();
        if let Err(err) = runtime.shutdown() {
            error!(target: "neo::tee", error = %err, "failed to shut down TEE runtime");
        }
    }

    // 5. Shut down NeoSystem actors and drain async MPT pipeline.
    let store = plan.system.store();
    let state_store = plan.system.state_store().ok().flatten();
    let system_for_tip = Arc::clone(&plan.system);
    let shutdown_result =
        tokio::time::timeout(std::time::Duration::from_secs(60), plan.system.shutdown()).await;

    // 6. Shut down Stage-B async MPT pipeline and flush all stores durably.
    info!(target: "neo", "flushing storage after actor shutdown");
    if let Some(handlers) = system_for_tip.state_commit_handlers() {
        if handlers.is_async_pipeline_enabled()
            && let Err(err) = handlers.shutdown_async_pipeline(std::time::Duration::from_secs(30))
        {
            warn!(target: "neo", %err, "failed shutting down async MPT pipeline during shutdown");
        }
        if let Err(err) = handlers.sync_flat_history() {
            warn!(target: "neo", %err, "failed syncing flat history store during shutdown");
        }
    }
    if let Err(err) = system_for_tip.state_reads().try_flush_durable() {
        warn!(target: "neo", %err, "failed flushing state-reads store during shutdown");
    }
    store.flush();
    if let Some(state_store) = state_store {
        state_store.flush();
        let final_ledger_tip = system_for_tip.current_block_index();
        match state_store.local_root_index_opt() {
            Some(local_root_index) if local_root_index >= final_ledger_tip => {
                info!(
                    target: "neo",
                    local_root_index,
                    ledger_tip = final_ledger_tip,
                    "state root watermark check complete"
                );
            }
            local_root_index => {
                warn!(
                    target: "neo",
                    ?local_root_index,
                    ledger_tip = final_ledger_tip,
                    "state root watermark trails ledger tip at shutdown; background pipeline will replay on next boot"
                );
            }
        }
    }
    if let Some(logs) = plan.application_logs_service {
        logs.flush();
    }
    if let Some(tracker) = plan.tokens_tracker_service {
        tracker.flush();
    }
    info!(target: "neo", "storage flush complete");

    // 7. Stop the independent systemd watchdog only after flushes finish.
    if let Some(watchdog) = plan.systemd_watchdog {
        watchdog.stop().await;
    }

    match shutdown_result {
        Ok(Ok(())) => info!(target: "neo", "system shutdown complete"),
        Ok(Err(e)) => {
            return Err(anyhow::anyhow!(e.to_string())).context("failed to shut down NeoSystem");
        }
        Err(_) => {
            return Err(anyhow::anyhow!("system shutdown timed out after 60s"));
        }
    }

    if let Some(dir) = plan.storage_dir {
        crate::ops::crash_recovery::clear_running_lock(dir);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "admin")]
    #[tokio::test]
    async fn council_wallet_is_locked_until_a_manual_approval_and_never_arms_rpc() {
        use crate::startup::services::council_wallet_path;
        use neo_cryptography::Hex;
        use neo_keystore::signing::{KeyRef, SignPurpose};
        use neo_wallets::{KeyPair, Nep6Wallet, Wallet, WalletProvider};

        let dir = tempfile::tempdir().unwrap();
        let wallet_path = dir.path().join("council.json");
        let journal = dir.path().join("manual.jsonl");
        let key = KeyPair::generate().unwrap();
        let public_key = Hex::encode(key.compressed_public_key());
        let account = key.get_script_hash();
        let profile = format!(
            r#"
role = 'council'
role_public_key = '{public_key}'
[p2p]
seed_nodes = []
[unlock_wallet]
is_active = true
path = '{}'
[signer_service]
enabled = true
state_path = '{}'
max_fee_units = 1000
quota_limit_units = 100
[[signer_service.providers]]
id = "local"
type = "nep6"
enabled = true
default = true
security_level = "software"
purposes = ["transaction"]
canonical_encodings = ["neo-n3-sign-data-v1"]
algorithms = ["ecdsa-p256-sha256"]
[[signer_service.providers.keys]]
key_id = "manual"
version = 1
account = "{account}"
public_key_hex = "{public_key}"
purposes = ["transaction"]
"#,
            wallet_path.display(),
            journal.display()
        );
        let config = NodeConfig::parse_deployment(&profile, None, None).unwrap();
        let settings = config.protocol_settings();
        let mut cli = NodeCli {
            role: config.role,
            web: true,
            ..Default::default()
        };
        assert!(council_wallet_path(&cli, &config).is_err());
        let wallet = Nep6Wallet::create(None, None, Arc::new(settings.clone()));
        wallet.create_account(key.private_key()).unwrap();
        let password = "local council fixture";
        wallet
            .export(wallet_path.to_str().unwrap(), password)
            .unwrap();
        wallet.lock();
        let selected = council_wallet_path(&cli, &config).unwrap().unwrap();
        assert_eq!(selected, wallet_path);
        let locked = Arc::new(
            Nep6Wallet::open_locked(selected.to_str().unwrap(), Arc::new(settings.clone()))
                .unwrap(),
        );
        let system = NeoSystem::new(settings.clone(), None, None).unwrap();
        let tasks = BackgroundTasks::new();
        for manual in [false, true] {
            cli.admin_signing = manual;
            assert!(crate::startup::cli::rpc_wallet_disabled(&cli));
            let setup = initialize_signing_and_roles(RoleInitContext {
                tasks: &tasks,
                cli: &cli,
                node_config: &config,
                protocol_settings: &settings,
                rpc_server: &None,
                system: &system,
                oracle_service: &None,
                state_service_auto_verify: false,
                state_service_settings: &None,
                dbft_settings: &None,
                council_wallet: Some(locked.clone()),
                #[cfg(feature = "tee")]
                tee_runtime: None,
            })
            .await
            .unwrap();
            let provider = setup.wallet_provider.unwrap();
            let session = provider.get_wallet().unwrap();
            assert!(session.get_account(&account).unwrap().is_locked());
            if !manual {
                assert!(setup.signer_runtime.is_none());
                assert!(!journal.exists());
                let error = initialize_signer_service(
                    config.signer_service.as_ref(),
                    settings.network,
                    Some(&provider),
                    None,
                )
                .unwrap_err();
                assert!(error.to_string().contains("unlocked signable accounts"));
                continue;
            }
            let runtime = setup.signer_runtime.unwrap();
            assert!(runtime.has_purpose(&SignPurpose::Transaction));
            assert!(!runtime.has_purpose(&SignPurpose::Consensus));
            let key_ref = KeyRef::new("local", "manual", 1);
            assert!(!runtime.local_key_available(&key_ref));
            assert!(session.unlock(password).unwrap());
            assert!(runtime.local_key_available(&key_ref));
            session.lock();
            assert!(!runtime.local_key_available(&key_ref));
        }
        system.shutdown().await.unwrap();
    }

    #[test]
    fn upgrade_stagger_includes_resolved_signing_services_without_named_roles() {
        for role in [
            NodeRole::Consensus,
            NodeRole::Candidate,
            NodeRole::StateValidator,
            NodeRole::Oracle,
        ] {
            assert!(stagger_upgrades(Some(role), None, false, false));
        }
        for role in [None, Some(NodeRole::Full), Some(NodeRole::Exchange)] {
            assert!(!stagger_upgrades(role, None, false, false));
        }
        assert!(stagger_upgrades(None, None, true, false));
        assert!(stagger_upgrades(Some(NodeRole::Full), None, false, true));
        for section in ["consensus", "dbft"] {
            for start in [true, false] {
                let cfg: NodeConfig =
                    toml::from_str(&format!("[{section}]\nenabled=true\nauto_start={start}"))
                        .unwrap();
                let dbft = cfg.dbft_settings(&cfg.protocol_settings()).unwrap();
                assert!(stagger_upgrades(cfg.role, dbft.as_ref(), false, false));
            }
        }
    }
}
