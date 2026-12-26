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
use crate::config::{DbftSettings, NodeConfig, SignerProviderKind};
use crate::consensus::rpc::RpcServerConsensus;
use crate::keystore::signing_provider::{
    ActiveSignerBackend, NODE_SIGNING_TENANT, NodeSignerRuntime, ORACLE_SIGNING_PRINCIPAL,
    RPC_SIGNING_PRINCIPAL, STATE_SIGNING_PRINCIPAL, initialize_signer_service,
};
use crate::keystore::wallet_provider::NodeWalletProvider;
use anyhow::{Context, Result};
use neo_keystore::signing::SecurityLevel;
use neo_oracle::OracleService;
use neo_protocol::ProtocolSettings;
use neo_rpc_server::application_logs::ApplicationLogsService;
use neo_rpc_server::tokens_tracker::TokensTrackerService;
use neo_rpc_server::{RpcServer, RpcSignerRuntime};
use neo_system::NeoSystem;
use neo_system::events::handlers::{CommittingHandler, WalletChangedHandler};
use neo_system::state_service::StateServiceSettings;
use neo_wallets::WalletProvider;
use parking_lot::RwLock as ParkingRwLock;
use std::sync::Arc;
#[cfg(feature = "tee")]
use tracing::error;
use tracing::{info, warn};

pub(super) struct RoleInitContext<'a> {
    pub(super) cli: &'a NodeCli,
    pub(super) node_config: &'a NodeConfig,
    pub(super) protocol_settings: &'a ProtocolSettings,
    pub(super) rpc_server: &'a Option<Arc<ParkingRwLock<RpcServer>>>,
    pub(super) system: &'a Arc<NeoSystem>,
    pub(super) oracle_service: &'a Option<Arc<OracleService>>,
    pub(super) state_service_auto_verify: bool,
    pub(super) state_service_settings: &'a Option<StateServiceSettings>,
    pub(super) dbft_settings: &'a Option<DbftSettings>,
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

pub(super) async fn initialize_signing_and_roles(ctx: RoleInitContext<'_>) -> Result<SigningSetup> {
    let needs_wallet_provider = ctx.state_service_auto_verify
        || ctx.oracle_service.is_some()
        || ctx.dbft_settings.is_some()
        || ctx
            .node_config
            .signer_service
            .as_ref()
            .is_some_and(|settings| settings.enabled);
    let wallet_provider = setup_wallet_provider(ctx.rpc_server, ctx.system, needs_wallet_provider)
        .context("failed to initialise wallet provider")?;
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
    if let Some(server) = ctx.rpc_server.as_ref()
        && !super::super::cli::rpc_wallet_disabled(ctx.cli)
    {
        server
            .write()
            .set_signer_runtime(signer_runtime.as_ref().map(|runtime| RpcSignerRuntime {
                service: runtime.service(),
                default_provider: runtime.default_provider().to_string(),
                policy_version: runtime.policy_version().to_string(),
                request_timeout: runtime.request_timeout(),
                key_resolver: runtime.key_resolver(),
                principal: RPC_SIGNING_PRINCIPAL.to_string(),
                tenant: NODE_SIGNING_TENANT.to_string(),
            }))
            .map_err(anyhow::Error::msg)
            .context("failed to install authenticated RPC signer runtime")?;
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
        state_signer,
    )
    .context("failed to initialise state service verification")?;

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
            .register_wallet_changed_handler(
                Arc::clone(oracle) as Arc<dyn WalletChangedHandler + Send + Sync>
            )
            .map_err(|e| anyhow::anyhow!(e.to_string()))
            .context("failed to register OracleService wallet handler")?;
        if let Some(wallet) = wallet_provider
            .as_ref()
            .and_then(|provider| provider.get_wallet())
        {
            oracle.on_wallet_changed(Some(wallet));
        }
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

pub(super) struct ShutdownContext<'a> {
    pub(super) live_stop_height: Option<u32>,
    pub(super) shutdown_drain_secs: u64,
    pub(super) upgrade_watch_dir: Option<std::path::PathBuf>,
    pub(super) node_config: &'a NodeConfig,
    pub(super) storage_dir: Option<&'a std::path::Path>,
    pub(super) system: Arc<NeoSystem>,
    pub(super) background_tasks: BackgroundTasks,
    pub(super) rpc_server: Option<Arc<ParkingRwLock<RpcServer>>>,
    pub(super) health_state: Option<Arc<tokio::sync::RwLock<crate::ops::health::HealthState>>>,
    pub(super) application_logs_service: Option<&'a ApplicationLogsService>,
    pub(super) tokens_tracker_service: Option<&'a TokensTrackerService>,
    pub(super) oracle_service: Option<&'a Arc<OracleService>>,
    #[cfg(feature = "tee")]
    pub(super) tee_runtime: Option<&'a Arc<crate::keystore::tee_integration::TeeRuntime>>,
}

async fn wait_for_staged_upgrade_plan(system: Arc<NeoSystem>, upgrade_dir: std::path::PathBuf) {
    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(2));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_rejected: Option<(u64, String)> = None;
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
            let key = (plan.staged_at_ms, plan.sha256.clone());
            if prev_rejected.as_ref() == Some(&key) {
                return Ok(None);
            }
            match crate::ops::upgrade::verify_staged_plan(&plan) {
                Ok(()) => Ok(Some(plan)),
                Err(err) => Err((key, err)),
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
            Ok(Err((key, err))) => {
                warn!(
                    target: "neo::upgrade",
                    error = %err,
                    "ignoring staged upgrade plan that failed SHA-256 verification (will retry only if plan changes)"
                );
                last_rejected = Some(key);
            }
            Err(err) => {
                warn!(target: "neo::upgrade", error = %err, "upgrade plan watcher task failed");
            }
        }
    }
}

pub(super) async fn wait_and_shutdown(ctx: ShutdownContext<'_>) -> Result<super::StartupOutcome> {
    let upgrade_triggered = match (ctx.live_stop_height, ctx.upgrade_watch_dir.clone()) {
        (Some(stop_height), Some(upgrade_dir)) => {
            tokio::select! {
                () = wait_for_shutdown_signal() => false,
                () = wait_for_live_stop_height(ctx.system.clone(), stop_height) => false,
                () = wait_for_staged_upgrade_plan(ctx.system.clone(), upgrade_dir) => true,
            }
        }
        (Some(stop_height), None) => {
            tokio::select! {
                () = wait_for_shutdown_signal() => false,
                () = wait_for_live_stop_height(ctx.system.clone(), stop_height) => false,
            }
        }
        (None, Some(upgrade_dir)) => {
            tokio::select! {
                () = wait_for_shutdown_signal() => false,
                () = wait_for_staged_upgrade_plan(ctx.system.clone(), upgrade_dir) => true,
            }
        }
        (None, None) => {
            wait_for_shutdown_signal().await;
            false
        }
    };

    // 0. Graceful load-balancer drain window: flip `/healthz` and `/readyz` to
    // 503 immediately while keeping `/live` at 200 OK and RPC serving in-flight
    // requests so active-active HA clusters shift traffic with zero drops.
    ctx.system.set_draining(true);
    if let Some(health) = ctx.health_state.as_ref() {
        health.write().await.is_draining = true;
    }
    let drain_grace_usec = ctx
        .shutdown_drain_secs
        .saturating_add(90)
        .saturating_mul(1_000_000);
    super::super::signal::notify_systemd(&format!(
        "STOPPING=1\nEXTEND_TIMEOUT_USEC={drain_grace_usec}"
    ));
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

    // 2. Stop consensus and oracle producers before draining external listeners.
    if let Ok(Some(controller)) = ctx
        .system
        .context()
        .get_service::<crate::consensus::DbftConsensusController>()
    {
        controller
            .stop_async(std::time::Duration::from_secs(5))
            .await;
    }
    if let Some(oracle) = ctx.oracle_service {
        oracle.stop();
    }

    // 3. Drain RPC & WebSocket server cleanly.
    if let Some(server) = ctx.rpc_server {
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

    // 4. Persist live pool/bans/anchors while NeoSystem still owns state, then tear down TEE.
    persist_mempool(ctx.node_config, &ctx.system);
    persist_ban_list(ctx.node_config, &ctx.system);
    persist_anchors_from_system(ctx.node_config, &ctx.system).await;

    #[cfg(feature = "tee")]
    if let Some(runtime) = ctx.tee_runtime {
        crate::keystore::tee_integration::clear_active_runtime();
        if let Err(err) = runtime.shutdown() {
            error!(target: "neo::tee", error = %err, "failed to shut down TEE runtime");
        }
    }

    // 5. Shut down NeoSystem actors and drain async MPT pipeline.
    let store = ctx.system.store();
    let state_store = ctx.system.state_store().ok().flatten();
    let system_for_tip = Arc::clone(&ctx.system);
    let shutdown_result =
        tokio::time::timeout(std::time::Duration::from_secs(60), ctx.system.shutdown()).await;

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
    if let Some(logs) = ctx.application_logs_service {
        logs.flush();
    }
    if let Some(tracker) = ctx.tokens_tracker_service {
        tracker.flush();
    }
    info!(target: "neo", "storage flush complete");

    // 7. Stop background tasks (including systemd watchdog) only after flushes finish.
    if !ctx
        .background_tasks
        .shutdown(DEFAULT_BACKGROUND_TASK_SHUTDOWN)
        .await
    {
        warn!(target: "neo", "background task shutdown timed out");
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

    if let Some(dir) = ctx.storage_dir {
        crate::ops::crash_recovery::clear_running_lock(dir);
    }
    info!(target: "neo", upgrade_triggered, "shutdown complete");
    Ok(if upgrade_triggered {
        super::StartupOutcome::UpgradeSwap
    } else {
        super::StartupOutcome::CleanExit
    })
}
