//! Main node startup orchestration.

use super::anchor_store::restore_anchors_into_system;
use super::ban_list_store::restore_ban_list;
use super::cli::{
    apply_cli_overrides, apply_import_memtable_default, apply_rpc_secret_files,
    detect_plaintext_cli_secret_flags,
};
use super::config::{
    build_feature_summary, build_state_service_settings, check_storage_access,
    check_storage_genesis, check_storage_network, select_store_provider_with_profile,
    validate_node_config_with_wallet,
};
use super::health_metrics::{spawn_metrics_pump, start_health_endpoint_if_enabled};
use super::mempool_store::restore_mempool;
use super::reference_roots::configure_live_reference_roots;
#[cfg(feature = "tee")]
use super::services::maybe_enable_tee_runtime;
use super::services::{
    apply_mempool_policy, build_channels_config, maybe_enable_application_logs,
    maybe_enable_cold_segment_height_tracker, maybe_enable_oracle_service,
    maybe_enable_state_reads, maybe_enable_tokens_tracker, start_rpc_server_if_enabled,
    validate_contract_management_integrity,
};
use super::signal::parse_live_stop_height;
use super::tasks::BackgroundTasks;
#[cfg(feature = "ai-diagnostics")]
use crate::ai_agent::AiAgentRuntime;
use crate::cli::NodeCli;
use crate::config::NodeConfig;
use anyhow::{Context, Result, bail};
use neo_protocol::ProtocolSettings;
use neo_rpc_server::application_logs::ApplicationLogsService;
use neo_storage::persistence::StoreProvider;
use neo_storage::persistence::storage::StorageConfig;
use neo_system::state_service::StateServiceSettings;
use neo_system::{ExecutionMode, NeoSystem};
use std::sync::Arc;

mod roles;
use roles::{RoleInitContext, ShutdownContext, initialize_signing_and_roles, wait_and_shutdown};

pub(crate) fn cli_supplies_wallet(cli: &NodeCli) -> bool {
    #[allow(unused_mut)]
    let mut has_wallet = cli.wallet.is_some();
    #[cfg(feature = "hsm")]
    {
        has_wallet |= cli.hsm;
    }
    #[cfg(feature = "tee")]
    {
        has_wallet |= cli.tee || cli.tee_auto;
    }
    has_wallet
}
use tokio::sync::RwLock;
use tracing::{info, warn};

mod import_summary;
pub(crate) use import_summary::log_acc_import_summary;

/// Shuts the node's system down, failing with the shared
/// "failed to shut down NeoSystem" context plus the caller's tail phrase.
async fn shut_down(system: Arc<NeoSystem>, tail: &'static str) -> Result<()> {
    system
        .shutdown()
        .await
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .context(format!("failed to shut down NeoSystem {tail}"))
}

/// Terminal lifecycle outcome returned by [`run`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StartupOutcome {
    /// Normal graceful shutdown (exit code `0`).
    CleanExit,
    /// Graceful drain & flush completed for a staged binary swap (exit code `75`).
    UpgradeSwap,
}

pub(crate) async fn run(cli: NodeCli) -> Result<StartupOutcome> {
    if handle_offline_cli_commands(&cli).await? {
        return Ok(StartupOutcome::CleanExit);
    }

    let live_stop_height =
        parse_live_stop_height(std::env::var("NEO_LIVE_STOP_HEIGHT").ok().as_deref())
            .map_err(anyhow::Error::msg)?;
    configure_library_runtime_flags();
    let mut node_config = match (cli.network.as_deref(), cli.config.as_deref()) {
        (Some(network), Some(path)) => NodeConfig::load_with_profile(network, path)?,
        (Some(network), None) => NodeConfig::built_in_profile(network)?,
        (None, Some(path)) => NodeConfig::load(path)?,
        (None, None) => NodeConfig::built_in_profile("mainnet")?,
    };
    if cli.rpc_hardened && cli.rpc_exchange {
        anyhow::bail!(
            "--rpc-hardened and --rpc-exchange are mutually exclusive; choose one RPC profile"
        );
    }
    apply_cli_overrides(&cli, &mut node_config);
    apply_rpc_secret_files(&cli, &mut node_config)?;

    let logging_handles = crate::ops::logging::init_tracing(&node_config.logging, cli.daemon)?;
    let raw_args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let deprecated_secret_replacements = detect_plaintext_cli_secret_flags(&raw_args);
    if !deprecated_secret_replacements.is_empty() {
        tracing::warn!(
            target: "neo",
            replacements = %deprecated_secret_replacements.join(", "),
            "plaintext secret passed on command line is visible in process listings; prefer file flags or systemd LoadCredential"
        );
    }
    if cli.rpc_hardened
        && node_config
            .rpc
            .disabled_methods
            .iter()
            .any(|m| m.eq_ignore_ascii_case("sendrawtransaction"))
    {
        tracing::warn!(
            "RPC hardened mode: sendrawtransaction is disabled. \
            Clients attempting to send transactions will receive \
            -600 Access denied."
        );
    }
    let _log_guard = logging_handles.guard;

    // Legacy import memtable hook (no-op under MDBX + StaticFiles).
    if let Some(memtable_mb) = apply_import_memtable_default(&cli, &mut node_config) {
        info!(
            target: "neo",
            memtable_mb,
            "auto-selected the package-import memtable size (set [storage] write_buffer_size to override)"
        );
    }

    let storage_config = node_config.storage_config();
    let storage_path = cli
        .storage
        .as_ref()
        .map(|path| path.to_string_lossy().to_string())
        .or_else(|| node_config.storage_path());
    let backend_name = node_config
        .storage_backend()
        .map(std::string::ToString::to_string);

    let protocol_settings: ProtocolSettings = node_config.protocol_settings();
    let read_only_storage = node_config.storage.read_only.unwrap_or(false);

    let has_cli_wallet = cli_supplies_wallet(&cli);
    if cli.rpc_exchange && (has_cli_wallet || node_config.unlock_wallet.is_active) {
        anyhow::bail!(
            "--rpc-exchange enforces a zero-wallet custody node; remove --wallet / --hsm / \
             [unlock_wallet] is_active = true so private keys remain strictly in external HSM/MPC"
        );
    }
    validate_node_config_with_wallet(
        &node_config,
        storage_path.as_deref(),
        backend_name.as_deref(),
        &protocol_settings,
        cli.rpc_hardened || cli.rpc_exchange,
        has_cli_wallet,
    )?;

    if handle_early_cli_checks(
        &cli,
        backend_name.as_deref(),
        storage_path.as_deref(),
        read_only_storage,
        &protocol_settings,
    )? {
        return Ok(StartupOutcome::CleanExit);
    }

    log_startup_banner(
        &protocol_settings,
        &node_config,
        storage_path.as_deref(),
        backend_name.as_deref(),
    );

    if read_only_storage {
        bail!(
            "read-only storage mode is only supported with --check-* flags; cannot start the node in read-only mode"
        );
    }

    if let Some(root) = cli
        .trusted_state_root
        .as_deref()
        .or(node_config.fast_sync.trusted_state_root.as_deref())
    {
        crate::sync::ncsp::set_trusted_state_root(root);
    }

    let (fast_sync_requested, neofs_sync_requested) = resolve_bootstrap_sync_modes(
        &cli,
        &node_config,
        backend_name.as_deref(),
        storage_path.as_deref(),
    )?;

    let store_provider = prepare_storage_provider(
        backend_name.as_deref(),
        storage_path.as_deref(),
        storage_config,
        &protocol_settings,
        read_only_storage,
        fast_sync_requested
            || neofs_sync_requested
            || cli.import_acc.is_some()
            || cli.import_ncsp.is_some(),
    )?;

    let importing_ncsp = cli.import_ncsp.is_some()
        || cli
            .import_acc
            .as_deref()
            .is_some_and(|p| crate::sync::ncsp::is_ncsp_file(p).unwrap_or(false));
    let mut state_service_settings =
        build_state_service_settings(&node_config, storage_path.as_deref(), &protocol_settings)?;
    // Preserve the operator's explicit StateService config so auto-enabling a
    // temporary verifier for `.ncsp` import never advertises StateService RPCs
    // on a default normal node.
    let configured_state_service_settings = state_service_settings.clone();
    let effective_fast_sync_url = crate::sync::fast_sync::effective_fast_sync_url(
        &node_config.fast_sync,
        protocol_settings.network,
    );
    let fast_sync_targets_ncsp = fast_sync_requested
        && !crate::sync::fast_sync::url_selects_ngd_package(effective_fast_sync_url)
        && {
            let lower = effective_fast_sync_url.to_ascii_lowercase();
            let path_part = lower.split(['?', '#']).next().unwrap_or(&lower);
            // Enable the temporary verifier for `.ncsp` URLs and any catalog URL
            // (including extensionless REST routes); `fast_sync` immediately
            // disables it with zero MPT overhead if the downloaded file is `.acc`.
            !path_part.ends_with(".acc") && !path_part.ends_with(".zip")
        };
    let state_verifier_is_temporary =
        state_service_settings.is_none() && (importing_ncsp || fast_sync_targets_ncsp);
    if state_verifier_is_temporary {
        let default_mpt_path = storage_path
            .as_deref()
            .map_or_else(
                || std::path::PathBuf::from("state_root_verify"),
                |p| std::path::Path::new(p).join("state_root_verify"),
            )
            .to_string_lossy()
            .into_owned();
        state_service_settings = Some(neo_system::state_service::StateServiceSettings {
            full_state: false,
            path: default_mpt_path,
            network: protocol_settings.network,
            auto_verify: false,
            max_find_result_items: 100,
            exception_policy: neo_primitives::UnhandledExceptionPolicy::StopPlugin,
        });
        info!(
            target: "neo::ncsp",
            "auto-enabled pruned StateService for sync StateRoot anchor verification"
        );
    }
    // Save auto_verify flag before moving state_service_settings
    let state_service_auto_verify = state_service_settings
        .as_ref()
        .is_some_and(|s| s.auto_verify);
    let dbft_settings = node_config.dbft_settings(&protocol_settings)?;

    #[cfg(feature = "ai-diagnostics")]
    let mut diagnostics_config = node_config.diagnostics.clone().unwrap_or_default();
    #[cfg(feature = "ai-diagnostics")]
    if cli.autopilot {
        diagnostics_config.enabled = true;
        diagnostics_config.observe_only = false;
        diagnostics_config.allow_self_healing_sre = true;
        diagnostics_config.allow_peer_quarantine = true;
        diagnostics_config.allow_rpc_shield = true;
        diagnostics_config.allow_mempool_fee_tuning = true;
        diagnostics_config.allow_tx_blacklist = true;
        diagnostics_config.allow_autonomous_tuning = true;
        if node_config.rpc.enable_mcp.is_none() {
            node_config.rpc.enable_mcp = Some(true);
        }
        info!(
            target: "neo::ai_agent",
            "autopilot enabled: constitutionally clamped autonomous SRE & DoS defense active (consensus_restart remains opt-in)"
        );
    }

    let rpc_plugin_config_json =
        node_config.build_rpc_server_plugin_config_value(&protocol_settings)?;
    if rpc_plugin_config_json.is_some() {
        info!(
            target: "neo",
            "rpc server configuration prepared in memory (no plaintext secrets written to disk)"
        );
    }

    let system = initialize_neo_system(
        &node_config,
        &protocol_settings,
        store_provider,
        storage_path.clone(),
        state_service_settings.clone(),
    )?;

    if !importing_ncsp
        && !state_verifier_is_temporary
        && let Some(handlers) = system.state_commit_handlers()
        && !handlers.is_full_state()
        && let Some(storage_dir) = storage_path.as_deref()
    {
        let history_dir = std::path::Path::new(storage_dir).join("history");
        let chain_tip = system.current_block_index();
        if chain_tip > 0 && !history_dir.exists() {
            info!(
                target: "neo",
                path = %history_dir.display(),
                chain_tip,
                "skipping flat history creation on bootstrapped chain; RAM undo ring remains active"
            );
        } else {
            match neo_system::state_service::FlatHistoryStore::open(
                &history_dir,
                neo_system::state_service::StaticFileConfig::default(),
                read_only_storage,
            ) {
                Ok(history) => {
                    let history_next = history.next_height();
                    if chain_tip == 0 || history_next == chain_tip.saturating_add(1) {
                        handlers.set_flat_history(Some(Arc::new(history)));
                        info!(
                            target: "neo",
                            path = %history_dir.display(),
                            read_only = read_only_storage,
                            "flat history reverse-changeset store attached for PathTrie proofs"
                        );
                    } else {
                        info!(
                            target: "neo",
                            path = %history_dir.display(),
                            chain_tip,
                            history_next,
                            "flat history cursor does not match chain tip; skipping disk attachment (RAM undo ring remains active)"
                        );
                    }
                }
                Err(err) => {
                    warn!(
                        target: "neo",
                        path = %history_dir.display(),
                        error = %err,
                        "failed to open flat history store; historical proofs limited to RAM undo ring"
                    );
                }
            }
        }
    }

    let auto_async_bootstrap = fast_sync_requested
        || neofs_sync_requested
        || cli.import_acc.is_some()
        || cli.import_ncsp.is_some();
    if (cli.state_root_async || auto_async_bootstrap)
        && !cli.state_root_sync
        && let Some(settings) = state_service_settings.as_ref()
    {
        let async_cfg = neo_system::state_service::AsyncStateRootConfig {
            full_state: settings.full_state,
            ..Default::default()
        };
        system
            .enable_async_state_root_pipeline(async_cfg)
            .map_err(|e| anyhow::anyhow!(e.to_string()))
            .context("failed to start async Stage-B MPT state-root pipeline")?;
        info!(
            target: "neo",
            full_state = settings.full_state,
            "async Stage-B MPT state-root pipeline enabled"
        );
    }

    // Every startup service task joins this registry so the node shuts them
    // down cooperatively; it has to exist before the first service starts.
    let background_tasks = BackgroundTasks::new();
    let persistent_storage_dir = storage_path
        .as_deref()
        .filter(|_| {
            !backend_name
                .as_deref()
                .is_some_and(|b| b.eq_ignore_ascii_case("memory"))
        })
        .map(std::path::PathBuf::from);
    let node_flight_recorder = persistent_storage_dir.as_deref().map(|dir| {
        Arc::new(crate::ops::flight_recorder::FlightRecorder::new(
            crate::ops::flight_recorder::DEFAULT_FLIGHT_RECORDER_CAPACITY,
            30_000,
            crate::ops::flight_recorder::DEFAULT_SLOW_BLOCK_THRESHOLD_MS,
            dir.join("flight-recorder"),
        ))
    });
    if let Some(ref fr) = node_flight_recorder {
        let fr_cb = Arc::clone(fr);
        background_tasks
            .health_registry()
            .set_crash_callback(Arc::new(move |task, reason, restart_count| {
                let _ = fr_cb.record(crate::ops::flight_recorder::FlightEvent::TaskCrash {
                    timestamp_ms: neo_primitives::time_provider::unix_millis(),
                    task: task.to_owned(),
                    reason: reason.to_owned(),
                    restart_count,
                });
            }));
    }
    let crash_height_atomic = Arc::new(std::sync::atomic::AtomicU32::new(
        system.current_block_index(),
    ));
    let crash_fatal_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    crate::ops::crash_recovery::install_crash_panic_hook(
        persistent_storage_dir.clone(),
        node_flight_recorder,
        Arc::clone(&crash_height_atomic),
        Arc::clone(&crash_fatal_flag),
    );

    #[cfg(feature = "ai-diagnostics")]
    let protected_peer_ips: Vec<std::net::IpAddr> = protocol_settings
        .seed_list
        .iter()
        .filter_map(|seed| {
            seed.parse::<std::net::SocketAddr>()
                .ok()
                .map(|addr| addr.ip())
                .or_else(|| seed.parse::<std::net::IpAddr>().ok())
        })
        .collect();
    let rss_budget_bytes = crate::ops::memory_guard::parse_rss_budget_bytes(
        std::env::var(crate::ops::memory_guard::RSS_BUDGET_MIB_ENV)
            .ok()
            .as_deref(),
    );
    #[cfg(feature = "ai-diagnostics")]
    let (ai_runtime_host, rpc_shield_binding) = crate::ai_agent_host::runtime_host_with_resources(
        system.clone(),
        background_tasks.clone(),
        protected_peer_ips,
        persistent_storage_dir.clone(),
        rss_budget_bytes,
    );
    #[cfg(feature = "ai-diagnostics")]
    let ai_agent_runtime = Arc::new(
        AiAgentRuntime::new_with_host(&diagnostics_config, ai_runtime_host)
            .context("failed to initialize AI diagnostics runtime")?,
    );
    #[cfg(feature = "ai-diagnostics")]
    crate::ai_agent_host::register_consensus_snapshot_runtime(&ai_agent_runtime);
    #[cfg(feature = "ai-diagnostics")]
    ai_agent_runtime
        .configure_mempool(&diagnostics_config)
        .context("failed to configure diagnostics quarantine")?;
    #[cfg(not(feature = "ai-diagnostics"))]
    if cli.autopilot || node_config.diagnostics.as_ref().is_some_and(|d| d.enabled) {
        anyhow::bail!(
            "AI diagnostics / --autopilot requested, but this neo-node binary was built without `--features ai-diagnostics`"
        );
    }

    #[cfg(feature = "tee")]
    let tee_runtime = maybe_enable_tee_runtime(&cli, &node_config, &protocol_settings, &system)
        .context("failed to initialize TEE runtime")?;
    #[cfg(not(feature = "tee"))]
    if node_config.privacy.as_ref().is_some_and(|p| p.enabled) {
        anyhow::bail!(
            "privacy mode requested, but this neo-node binary was built without `--features tee`"
        );
    }

    // Like neo-cli, imported blocks pass through the plugins, so ApplicationLogs and
    // TokensTracker must be registered before the .acc import starts.
    let application_logs_service =
        maybe_enable_application_logs(&node_config, &protocol_settings, &system)
            .context("failed to initialise ApplicationLogs")?;

    let tokens_tracker_service =
        maybe_enable_tokens_tracker(&node_config, &protocol_settings, &system)
            .context("failed to initialise TokensTracker")?;

    // Must be enabled before .acc import, block sync, and RPC startup so every
    // canonical non-fast-sync block executed locally captures its state reads.
    maybe_enable_state_reads(&node_config, &protocol_settings, &system)
        .context("failed to initialise StateReads")?;

    maybe_enable_cold_segment_height_tracker(&system)
        .context("failed to initialise cold segment height tracker")?;
    let hardfork_sentinel = Arc::new(
        crate::ops::hardfork_sentinel::HardforkSentinel::from_settings(&protocol_settings),
    );
    let _ = hardfork_sentinel.observe_height(system.context().ledger().current_height());
    system
        .register_committed_handler(hardfork_sentinel)
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .context("failed to register hardfork sentinel")?;

    if !cli.exex_wasm_plugins.is_empty() {
        #[cfg(feature = "exex-wasm")]
        {
            let mut mgr = neo_system::exex_wasm::WasmExExManager::new();
            let cfg = neo_system::exex_wasm::WasmExExConfig::default();
            for path in &cli.exex_wasm_plugins {
                let host = neo_system::exex_wasm::WasmExExHost::from_file(path, cfg).with_context(
                    || format!("failed to load WASM ExEx plugin '{}'", path.display()),
                )?;
                let name = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("wasm-exex")
                    .to_string();
                mgr.register(name, host);
            }
            let count = mgr.len();
            system
                .register_committed_handler(Arc::new(mgr))
                .map_err(|e| anyhow::anyhow!(e.to_string()))
                .context("failed to register WASM ExEx plugin manager")?;
            info!(
                target: "neo",
                plugins = count,
                "sandboxed WASM ExEx plugins registered"
            );
        }
        #[cfg(not(feature = "exex-wasm"))]
        {
            anyhow::bail!(
                "--exex-wasm-plugin requires rebuilding neo-node with `--features exex-wasm`"
            );
        }
    }

    if crate::sync::ncsp::has_incomplete_ncsp_import(&system.store())
        && !importing_ncsp
        && !fast_sync_requested
    {
        anyhow::bail!(
            "storage contains an incomplete or cryptographically rejected NCSP v3 import; \
             wipe --storage or re-run with --import-ncsp / --fast-sync before booting"
        );
    }

    system
        .persist_genesis_if_absent()
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .context("failed to persist genesis block")?;
    if let Some(logs) = application_logs_service.as_ref() {
        logs.flush();
    }
    let _ = crate::keystore::watermark_reconcile::log_startup_watermarks(
        &system,
        application_logs_service.as_deref(),
    );

    if handle_post_genesis_maintenance(
        &cli,
        &system,
        storage_path.as_deref(),
        application_logs_service.as_deref(),
    )
    .await?
    {
        return Ok(StartupOutcome::CleanExit);
    }

    crate::ops::memory_guard::spawn_memory_pressure_monitor(&background_tasks, rss_budget_bytes);

    run_pre_p2p_bootstrap_syncs(
        &system,
        &node_config,
        protocol_settings.network,
        storage_path.as_deref(),
        fast_sync_requested,
        neofs_sync_requested,
        state_verifier_is_temporary,
    )
    .await?;

    if crate::sync::ncsp::has_incomplete_ncsp_import(&system.store()) {
        anyhow::bail!(
            "storage still contains an incomplete NCSP v3 import after bootstrap; \
             refusing to enter live P2P/RPC mode"
        );
    }

    if state_verifier_is_temporary && let Some(handlers) = system.state_commit_handlers() {
        // Silence the temporary bootstrap MPT verifier before joining P2P so a
        // default normal node stops computing StateRoots once sync finishes.
        handlers.set_state_root_enabled(false);
        if let Err(err) = handlers.shutdown_async_pipeline(std::time::Duration::from_secs(30)) {
            warn!(
                target: "neo::ncsp",
                error = %err,
                "failed to shut down temporary NCSP async StateRoot pipeline"
            );
        }
        info!(
            target: "neo::ncsp",
            "temporary bootstrap StateService verifier disabled after sync"
        );
    }

    if cli.import_only && (fast_sync_requested || neofs_sync_requested) {
        info!(
            target: "neo",
            "bootstrap sync completed and --import-only is set; shutting down"
        );
        background_tasks
            .shutdown(std::time::Duration::from_secs(5))
            .await;
        shut_down(Arc::clone(&system), "after bootstrap import").await?;
        return Ok(StartupOutcome::CleanExit);
    }

    let oracle_service = maybe_enable_oracle_service(&node_config, &protocol_settings, &system)
        .context("failed to initialise OracleService")?;

    if node_config.rpc.enable_deferred_relay.unwrap_or(false)
        && let Some(path) = storage_path.as_deref()
        && !backend_name
            .as_deref()
            .is_some_and(|b| b.eq_ignore_ascii_case("memory"))
    {
        let escrow_path = std::path::Path::new(path).join("deferred_relay.jsonl");
        let deferred =
            crate::deferred_relay::DeferredRelayService::open(&escrow_path, Arc::clone(&system))
                .map_err(|e| anyhow::anyhow!(e.to_string()))
                .context("failed to open DeferredRelay escrow journal")?;
        system
            .add_service::<crate::deferred_relay::DeferredRelayService, _>(Arc::clone(&deferred))
            .map_err(|e| anyhow::anyhow!(e.to_string()))
            .context("failed to register DeferredRelay service")?;
        system
            .register_committed_handler(Arc::clone(&deferred)
                as Arc<dyn neo_system::events::handlers::CommittedHandler + Send + Sync>)
            .map_err(|e| anyhow::anyhow!(e.to_string()))
            .context("failed to register DeferredRelay committed handler")?;
        info!(
            target: "neo",
            path = %escrow_path.display(),
            escrowed = deferred.len(),
            "DeferredRelay escrow service initialized"
        );
    }

    // Reconcile any prior crash / stale RUNNING.lock BEFORE restoring mempool so
    // any in-flight poison-pill tx is quarantined into TxAnomalyFirewall first.
    let crash_postmortem = persistent_storage_dir.as_deref().and_then(|dir| {
        let backend = backend_name.as_deref().unwrap_or("mdbx");
        crate::ops::crash_recovery::reconcile_previous_boot(dir, backend, &system)
    });
    #[cfg(feature = "ai-diagnostics")]
    if let Some(ref pm) = crash_postmortem {
        ai_agent_runtime
            .ingest_crash_postmortem(
                &pm.kind,
                &pm.message,
                pm.block_height,
                &pm.quarantined_targets,
                &pm.repaired_files,
            )
            .await;
    }
    #[cfg(not(feature = "ai-diagnostics"))]
    let _ = crash_postmortem;
    if let Some(ref dir) = persistent_storage_dir {
        crate::ops::crash_recovery::write_running_lock(dir, system.current_block_index());
    }

    // After every bootstrap above: the snapshot is verified against the chain
    // the node starts with, and before the network can fill the pool.
    restore_mempool(&node_config, &system);
    // Before the network can connect: a banned address stays banned and prior
    // subnet-diverse anchor peers seed outbound dials before public DNS seeds.
    restore_ban_list(&node_config, &system);
    restore_anchors_into_system(&node_config, &system);

    let channels_config = build_channels_config(&node_config);
    system
        .start_node(channels_config)
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .context("failed to start P2P subsystem")?;

    let rpc_server = start_rpc_server_if_enabled(
        &background_tasks,
        &node_config,
        system.clone(),
        protocol_settings.network,
        rpc_plugin_config_json,
        configured_state_service_settings.is_some(),
    )
    .await
    .context("failed to start RPC server")?;

    #[cfg(feature = "ai-diagnostics")]
    if let Some(ref srv) = rpc_server {
        rpc_shield_binding.bind(srv);
        #[cfg(feature = "mcp")]
        {
            use zeroize::Zeroize as _;
            let cap_digest = diagnostics_config
                .agent_capability_token_env
                .as_ref()
                .and_then(|env_var| {
                    let mut raw = std::env::var(env_var.name()).ok()?;
                    if raw.trim().is_empty() {
                        raw.zeroize();
                        return None;
                    }
                    let digest = neo_cryptography::Crypto::sha256(raw.trim().as_bytes());
                    raw.zeroize();
                    Some(digest)
                });
            srv.read().set_mcp_ai_bridge(
                Some(Arc::new(crate::ai_agent_host::NodeMcpAiOpsBridge::new(
                    ai_agent_runtime.clone(),
                ))),
                cap_digest,
            );
        }
    }

    #[cfg_attr(not(feature = "admin"), allow(unused_variables))]
    let signing = initialize_signing_and_roles(RoleInitContext {
        cli: &cli,
        node_config: &node_config,
        protocol_settings: &protocol_settings,
        rpc_server: &rpc_server,
        system: &system,
        oracle_service: &oracle_service,
        state_service_auto_verify,
        state_service_settings: &configured_state_service_settings,
        dbft_settings: &dbft_settings,
        #[cfg(feature = "tee")]
        tee_runtime: tee_runtime.as_ref(),
    })
    .await?;

    let health_state = Arc::new(RwLock::new(crate::ops::health::HealthState::default()));
    start_health_endpoint_if_enabled(&background_tasks, &cli, &node_config, health_state.clone());
    if let Some(raw_bind) = cli.state_sync_sidecar_bind.as_deref() {
        let bind_addr: std::net::SocketAddr = raw_bind.parse().with_context(|| {
            format!("invalid --state-sync-sidecar-bind address '{raw_bind}' (expected IP:PORT)")
        })?;
        crate::sync::state_sync_sidecar::spawn_sidecar_server(
            bind_addr,
            system.store(),
            &background_tasks,
        )
        .await?;
    }
    spawn_metrics_pump(
        &background_tasks,
        system.clone(),
        storage_path.clone(),
        health_state.clone(),
        Some(Arc::clone(&crash_height_atomic)),
        Some(Arc::clone(&crash_fatal_flag)),
    );
    super::health_metrics::spawn_local_tx_rebroadcaster_if_enabled(
        &background_tasks,
        &node_config,
        system.clone(),
    );

    // Web admin console: opt-in via --admin-port / NEO_ADMIN_PORT. The facts
    // struct carries feature-gated startup state the adapter cannot observe.
    #[cfg(feature = "admin")]
    {
        #[cfg(feature = "tee")]
        let tee_runtime_active = tee_runtime.is_some();
        #[cfg(not(feature = "tee"))]
        let tee_runtime_active = false;
        #[cfg(feature = "tee")]
        let tee_backend_name = tee_runtime
            .as_ref()
            .map(|runtime| runtime.backend().as_str());
        #[cfg(not(feature = "tee"))]
        let tee_backend_name = None;
        #[cfg(feature = "tee")]
        let tee_hardware_attested = tee_runtime
            .as_ref()
            .is_some_and(|runtime| runtime.hardware_attested());
        #[cfg(not(feature = "tee"))]
        let tee_hardware_attested = false;
        let signer_backend_label =
            signing
                .signer_runtime
                .as_ref()
                .map(|rt| match rt.default_provider_kind() {
                    crate::config::SignerProviderKind::Nep6 => "nep6",
                    crate::config::SignerProviderKind::Hsm => "hsm",
                    crate::config::SignerProviderKind::Tpm2Cng => "tpm2-cng",
                    crate::config::SignerProviderKind::HostSealedTee => "tee",
                    crate::config::SignerProviderKind::HardwareTee => "tee",
                    crate::config::SignerProviderKind::Remote => "remote",
                    crate::config::SignerProviderKind::RemoteTee => "remote-tee",
                    crate::config::SignerProviderKind::RemoteTss => "remote-tss",
                });
        let signer_security_level =
            signing
                .signer_runtime
                .as_ref()
                .map(|rt| match rt.default_security_level() {
                    neo_keystore::signing::SecurityLevel::Hsm => "hsm",
                    neo_keystore::signing::SecurityLevel::HardwareTee
                    | neo_keystore::signing::SecurityLevel::RemoteHardwareTee => "hardware",
                    neo_keystore::signing::SecurityLevel::HostSealed => "host-sealed",
                    neo_keystore::signing::SecurityLevel::Software => "software",
                    neo_keystore::signing::SecurityLevel::Offline => "offline",
                });
        crate::admin::start_admin_console_if_enabled(
            &background_tasks,
            &cli,
            &node_config,
            &protocol_settings,
            system.clone(),
            storage_path.clone(),
            backend_name.clone(),
            signing.wallet_provider.clone(),
            signing.signer_runtime.clone(),
            #[cfg(feature = "ai-diagnostics")]
            ai_agent_runtime.clone(),
            crate::admin::AdminNodeFacts {
                tee_runtime_active,
                tee_backend_name,
                tee_hardware_attested,
                tee_wallet_enabled: signing.tee_wallet_enabled,
                hsm_wallet_enabled: signing.hsm_wallet_enabled,
                nep6_wallet_enabled: signing.nep6_wallet_enabled,
                signer_backend_label,
                signer_security_level,
                oracle_enabled: oracle_service.is_some(),
                state_service_enabled: state_service_auto_verify,
                consensus_enabled: dbft_settings.is_some(),
                rpc_live: rpc_server.is_some(),
                signer_live: signing.signer_runtime.is_some(),
                #[cfg(feature = "ai-diagnostics")]
                ai_agent_enabled: diagnostics_config.enabled,
                #[cfg(not(feature = "ai-diagnostics"))]
                ai_agent_enabled: false,
            },
        );
    }

    super::signal::notify_systemd("READY=1");
    super::signal::spawn_systemd_watchdog(&background_tasks);
    info!(target: "neo", "node running, press Ctrl+C to stop");

    let upgrade_watch_dir = (std::env::var_os(crate::ops::supervisor::SUPERVISED_CHILD_ENV)
        .is_some())
    .then(|| crate::ops::upgrade::resolve_upgrade_dir(cli.upgrade_dir.as_deref(), None));

    wait_and_shutdown(ShutdownContext {
        live_stop_height,
        shutdown_drain_secs: cli.shutdown_drain_secs,
        upgrade_watch_dir,
        node_config: &node_config,
        storage_dir: persistent_storage_dir.as_deref(),
        system,
        background_tasks,
        rpc_server,
        health_state: Some(health_state),
        application_logs_service: application_logs_service.as_deref(),
        tokens_tracker_service: tokens_tracker_service.as_deref(),
        oracle_service: oracle_service.as_ref(),
        #[cfg(feature = "tee")]
        tee_runtime: tee_runtime.as_ref(),
    })
    .await
}

mod bootstrap;
mod early_checks;
mod maintenance;
mod offline;
mod offline_commands;
mod runtime_flags;
pub(crate) use crate::sync::ncsp::signing_command::run_ncsp_signing_command;
use bootstrap::{
    initialize_neo_system, log_startup_banner, prepare_storage_provider,
    resolve_bootstrap_sync_modes,
};
use early_checks::handle_early_cli_checks;
use maintenance::{handle_post_genesis_maintenance, run_pre_p2p_bootstrap_syncs};
#[cfg(test)]
use offline::{
    decode_signed_le_u32, inspect_wallet_offline, prune_storage_history_with_static_cfg,
    rebuild_mpt_for_store,
};
use offline_commands::handle_offline_cli_commands;
use runtime_flags::configure_library_runtime_flags;

#[cfg(test)]
mod sentinel_decode_tests {
    #[cfg(feature = "ai-diagnostics")]
    use super::offline::verify_audit_log_file;
    use super::{
        decode_signed_le_u32, inspect_wallet_offline, prune_storage_history_with_static_cfg,
        rebuild_mpt_for_store,
    };

    #[cfg(feature = "sqlite-wallet")]
    #[test]
    fn inspect_wallet_offline_reports_metadata_without_secrets() {
        use neo_wallets::Wallet as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("inspect.db3");
        let db_str = db_path.to_str().expect("utf8");
        let settings = std::sync::Arc::new(neo_protocol::ProtocolSettings::testnet());
        let created = neo_wallets::SqliteWallet::create(
            db_str,
            "hunter2-pw",
            std::sync::Arc::clone(&settings),
            neo_wallets::ScryptParameters { n: 2, r: 1, p: 1 },
        )
        .expect("create");
        let addr = created
            .create_account(&[0x42u8; 32])
            .expect("acc")
            .address();
        drop(created);

        let report = inspect_wallet_offline(&db_path, "hunter2-pw", settings).expect("inspect");
        assert!(report.contains("Backend: sqlite-db3"));
        assert!(report.contains("Accounts: 1"));
        assert!(report.contains(&addr));
        assert!(!report.contains("hunter2-pw"));
        assert!(
            inspect_wallet_offline(
                &dir.path().join("missing.db3"),
                "hunter2-pw",
                std::sync::Arc::new(neo_protocol::ProtocolSettings::testnet()),
            )
            .is_err()
        );
    }

    #[cfg(feature = "ai-diagnostics")]
    #[test]
    fn verify_audit_log_file_accepts_valid_chain_and_rejects_tamper() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        let log = neo_probe::ai_agent::FileAuditLog::open(&path).expect("open audit log");
        let _ = log; // Empty/new file has zero events and passes hash-chain check.
        assert_eq!(verify_audit_log_file(&path).expect("verify empty"), 0);

        std::fs::write(&path, "{\"schema_version\":99}\n").expect("tamper");
        assert!(verify_audit_log_file(&path).is_err());
    }

    #[test]
    fn rebuild_mpt_for_store_builds_path_and_full_state_roots() {
        let make_store = || {
            let store: std::sync::Arc<dyn neo_storage::persistence::Store> = std::sync::Arc::new(
                neo_storage::persistence::providers::memory_store::MemoryStore::new(),
            );
            let mut cache =
                neo_storage::persistence::StoreCache::new_from_store(store.clone(), false);
            let key = neo_storage::StorageKey::create(1, 0x01);
            cache
                .data_cache()
                .try_add(key, neo_storage::StorageItem::from_bytes(b"hello".to_vec()))
                .expect("stage entry");
            cache.try_commit().expect("commit");
            store
        };

        let pruned_store = make_store();
        let (root_pruned, stats_pruned) =
            rebuild_mpt_for_store(&pruned_store, Some(7), false).expect("rebuild pruned");
        assert_eq!(root_pruned.index, 7);
        assert_eq!(stats_pruned.leaf_count, 1);
        assert!(stats_pruned.nodes_written >= 1);

        let full_store = make_store();
        let (root_full, stats_full) =
            rebuild_mpt_for_store(&full_store, Some(7), true).expect("rebuild full");
        assert_eq!(root_full.index, 7);
        assert_eq!(root_full.root_hash, root_pruned.root_hash);
        assert_eq!(stats_full.leaf_count, 1);
    }

    #[cfg(feature = "mdbx")]
    #[test]
    fn prune_storage_history_reclaims_cold_and_flat_history_segments() {
        use neo_storage::persistence::WriteStore;
        use neo_storage::persistence::providers::mdbx::{MdbxConfig, MdbxStore, TieringPolicy};
        use neo_storage::persistence::storage::StorageConfig;
        use neo_system::state_service::{FlatHistoryRecord, FlatHistoryStore, StaticFileConfig};

        let dir = tempfile::tempdir().expect("tempdir");
        let path_str = dir.path().to_str().expect("utf8 path");
        let static_cfg = StaticFileConfig {
            segment_max_bytes: 200,
            verify_checksums_on_read: true,
        };

        // 1. Seed a ColdLedgerOnly MDBX store with sealed cold ledger segments.
        let mut mdbx_cfg = MdbxConfig::from_storage_config(StorageConfig {
            path: dir.path().to_path_buf(),
            read_only: false,
            ..Default::default()
        });
        mdbx_cfg.tiering = TieringPolicy::ColdLedgerOnly {
            cold_ledger_min_bytes: 64,
        };
        mdbx_cfg.static_file = static_cfg;
        {
            let mut store = MdbxStore::open(&mdbx_cfg).expect("open mdbx");
            // LedgerContract id = -4 (LE bytes), Prefix_Block = 0x05, 32-byte hash (37 bytes total).
            let id_le = (-4i32).to_le_bytes();
            let ledger_prefix = [id_le[0], id_le[1], id_le[2], id_le[3], 0x05];
            for h in 0..8u32 {
                let mut key = ledger_prefix.to_vec();
                key.extend_from_slice(&[h as u8; 32]);
                let val = vec![h as u8; 160];
                store.put_sync(key, val).expect("put cold block");
                let (_, seg_id) = store.cold_segment_watermark();
                store
                    .record_cold_segment_max_height(seg_id, h)
                    .expect("record cold seg height");
            }
            let (_, final_seg) = store.cold_segment_watermark();
            assert!(
                final_seg >= 2,
                "expected multiple cold segments, got {final_seg}"
            );
        }

        // 2. Seed <storage>/history FlatHistoryStore with sealed segments.
        let history_dir = dir.path().join("history");
        {
            let history =
                FlatHistoryStore::open(&history_dir, static_cfg, false).expect("open history");
            for h in 0..8u32 {
                let rec = FlatHistoryRecord {
                    height: h,
                    prev_root: [h as u8; 32],
                    new_root: [(h + 1) as u8; 32],
                    reverse_changes: vec![(vec![0x10, h as u8], Some(vec![h as u8; 64]))],
                };
                history.append_block(&rec, true).expect("append history");
            }
        }

        // 3. Prune strictly below height 5 via the real startup helper.
        let (cold_removed, cold_reclaimed, hist_removed, hist_reclaimed) =
            prune_storage_history_with_static_cfg(path_str, 5, static_cfg)
                .expect("prune_storage_history");
        assert!(cold_removed > 0, "expected cold ledger segment(s) pruned");
        assert!(cold_reclaimed > 0);
        assert!(hist_removed > 0, "expected flat-history segment(s) pruned");
        assert!(hist_reclaimed > 0);

        // 4. Verify pruned height 0 is gone while newer history 5..=7 stays readable.
        let reopened_history =
            FlatHistoryStore::open(&history_dir, static_cfg, true).expect("reopen history ro");
        assert!(reopened_history.read_block(0).expect("read h0").is_none());
        for h in 5..=7u32 {
            let rec = reopened_history
                .read_block(h)
                .expect("read kept")
                .expect("record present");
            assert_eq!(rec.height, h);
        }
    }

    #[test]
    fn decodes_neo_signed_le_u32_boundaries() {
        assert_eq!(decode_signed_le_u32(&[]), Some(0));
        assert_eq!(decode_signed_le_u32(&[0]), Some(0));
        assert_eq!(decode_signed_le_u32(&[127]), Some(127));
        assert_eq!(decode_signed_le_u32(&[0x80, 0x00]), Some(128));
        assert_eq!(
            decode_signed_le_u32(&15_990_000u32.to_le_bytes()),
            Some(15_990_000)
        );
        assert_eq!(
            decode_signed_le_u32(&[0xFF, 0xFF, 0xFF, 0xFF, 0x00]),
            Some(u32::MAX)
        );
        assert_eq!(decode_signed_le_u32(&[0xFF]), None);
        assert_eq!(decode_signed_le_u32(&[0x00, 0x00, 0x00, 0x00, 0x01]), None);
    }
}
