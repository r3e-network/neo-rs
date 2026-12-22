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
    maybe_enable_tokens_tracker, start_rpc_server_if_enabled,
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

pub(crate) async fn run(cli: NodeCli) -> Result<()> {
    // Offline backup checksum verification (`neo-node db verify-backup <DIR>`).
    if let Some(backup_dir) = cli.verify_backup_dir.as_deref() {
        let verified =
            crate::sync::backup::verify_backup(backup_dir).map_err(anyhow::Error::msg)?;
        println!(
            "OK: verified backup {} ({verified} file checksum(s))",
            backup_dir.display()
        );
        return Ok(());
    }

    // Offline verified backup restore (`neo-node db restore <DIR>`).
    if let Some(backup_dir) = cli.restore_backup_dir.as_deref() {
        let verified = crate::sync::backup::restore_backup(
            backup_dir,
            cli.restore_backup_to.as_deref(),
            cli.restore_backup_dry_run,
        )
        .map_err(anyhow::Error::msg)?;
        if cli.restore_backup_dry_run {
            println!(
                "OK: dry-run verified backup {} ({verified} file checksum(s)); nothing changed",
                backup_dir.display()
            );
        } else {
            println!(
                "OK: restored backup {} ({verified} file checksum(s))",
                backup_dir.display()
            );
        }
        return Ok(());
    }

    // Offline cryptographic audit-chain verification (`neo-node verify-audit <PATH>`).
    if let Some(audit_path) = cli.verify_audit.as_deref() {
        #[cfg(feature = "ai-diagnostics")]
        {
            let count = verify_audit_log_file(audit_path)?;
            println!(
                "OK: verified {count} audit event(s) in {}",
                audit_path.display()
            );
            return Ok(());
        }
        #[cfg(not(feature = "ai-diagnostics"))]
        {
            let _ = audit_path;
            bail!(
                "AI audit log verification requires building neo-node with --features ai-diagnostics"
            );
        }
    }

    // Offline wallet metadata & bounded account inspection (`neo-node wallet info`).
    if let Some(wallet_path) = cli.wallet_info_path.as_deref() {
        let settings = match cli.network.as_deref() {
            Some("testnet" | "test") => ProtocolSettings::testnet(),
            _ => ProtocolSettings::mainnet(),
        };
        let password = resolve_offline_wallet_password(cli.wallet_password_file.as_deref())?;
        let summary = inspect_wallet_offline(wallet_path, password.as_str(), Arc::new(settings))?;
        println!("{summary}");
        return Ok(());
    }

    // Launch read-only MCP stdio bridge (`neo-node mcp --rpc <URL>`).
    if let Some(rpc_url) = cli.mcp_rpc.as_deref() {
        #[cfg(feature = "mcp")]
        {
            return crate::mcp_stdio::run_mcp_stdio(rpc_url).await;
        }
        #[cfg(not(feature = "mcp"))]
        {
            let _ = rpc_url;
            bail!("MCP support requires building neo-node with --features mcp");
        }
    }

    // Launch zero-config terminal dashboard (`neo-node tui`).
    if let Some(rpc_url) = cli.tui_rpc.as_deref() {
        return crate::ops::tui::run_tui(rpc_url, cli.tui_interval_ms, cli.tui_once).await;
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
    validate_node_config_with_wallet(
        &node_config,
        storage_path.as_deref(),
        backend_name.as_deref(),
        &protocol_settings,
        cli.rpc_hardened,
        has_cli_wallet,
    )?;

    if handle_early_cli_checks(
        &cli,
        backend_name.as_deref(),
        storage_path.as_deref(),
        read_only_storage,
        &protocol_settings,
    )? {
        return Ok(());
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
    let effective_fast_sync_url = cli
        .fast_sync_url
        .as_deref()
        .or(node_config.fast_sync.url.as_deref())
        .filter(|u| !u.trim().is_empty())
        .unwrap_or(node_config.fast_sync.source_url.as_str());
    let fast_sync_targets_ncsp = fast_sync_requested && {
        let lower = effective_fast_sync_url.to_ascii_lowercase();
        let path_part = lower.split(['?', '#']).next().unwrap_or(&lower);
        path_part.ends_with(".ncsp") || path_part.ends_with(".json")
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

    let rpc_plugin_config_json =
        node_config.build_rpc_server_plugin_config_value(&protocol_settings)?;
    if rpc_plugin_config_json.is_some() {
        info!(
            target: "neo",
            "rpc server configuration prepared in memory (no plaintext secrets written to disk)"
        );
    }

    if let Some(mode) = cli.execution_mode.as_deref() {
        node_config.execution.mode = mode.to_string();
    }
    if cli.execution_serial {
        node_config.execution.parallel_enabled = false;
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
        match neo_system::state_service::FlatHistoryStore::open(
            &history_dir,
            neo_system::state_service::StaticFileConfig::default(),
            read_only_storage,
        ) {
            Ok(history) => {
                handlers.set_flat_history(Some(Arc::new(history)));
                info!(
                    target: "neo",
                    path = %history_dir.display(),
                    read_only = read_only_storage,
                    "flat history reverse-changeset store attached for PathTrie proofs"
                );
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
        crash_height_atomic,
        crash_fatal_flag,
    );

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
        info!(
            target: "neo::ai_agent",
            "autopilot enabled: constitutionally clamped autonomous SRE & DoS defense active (consensus_restart remains opt-in)"
        );
    }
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
        return Ok(());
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
        return Ok(());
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
        rpc_plugin_config_json.as_ref(),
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

    wait_and_shutdown(ShutdownContext {
        live_stop_height,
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

#[cfg(any(feature = "full", feature = "mdbx"))]
fn open_read_only_store(path: &str) -> Result<Arc<dyn neo_storage::persistence::store::Store>> {
    let cfg = StorageConfig {
        path: path.into(),
        read_only: true,
        ..Default::default()
    };
    #[cfg(feature = "mdbx")]
    {
        let p = neo_storage::persistence::providers::mdbx::MdbxStoreProvider::new(
            neo_storage::persistence::providers::mdbx::MdbxConfig::from_storage_config(cfg),
        );
        p.get_store("").map_err(anyhow::Error::msg)
    }
    #[cfg(not(feature = "mdbx"))]
    {
        let _ = cfg;
        anyhow::bail!("persistent store at '{path}' requires a build with the 'mdbx' feature")
    }
}

fn handle_early_cli_checks(
    cli: &NodeCli,
    backend_name: Option<&str>,
    storage_path: Option<&str>,
    read_only_storage: bool,
    protocol_settings: &ProtocolSettings,
) -> Result<bool> {
    if cli.check_all {
        check_storage_access(backend_name, storage_path, read_only_storage)?;
        info!(target: "neo", "configuration validated; exiting due to --check-all");
        return Ok(true);
    }

    if cli.check_storage {
        check_storage_access(backend_name, storage_path, read_only_storage)?;
        info!(target: "neo", "storage backend validated; exiting due to --check-storage");
        return Ok(true);
    }

    if cli.check_config {
        info!(target: "neo", "configuration validated; exiting due to --check-config");
        return Ok(true);
    }

    if let Some(raw_id) = &cli.decode_id {
        let parsed = crate::ops::input_format::parse_identifier(
            raw_id,
            ProtocolSettings::default().address_version,
        )
        .map_err(anyhow::Error::msg)?;
        println!("big_endian_hex:      {}", parsed.to_big_endian_hex());
        println!("little_endian_b64:   {}", parsed.to_little_endian_base64());
        return Ok(true);
    }

    if let Some(role_name) = &cli.init_config {
        let role = crate::ops::init_config::InitRole::parse(role_name)?;
        if let Some(out_path) = &cli.init_output {
            crate::ops::init_config::write_role_config(role, out_path)?;
            println!(
                "Wrote {role_name} node configuration to {}.",
                out_path.display()
            );
        } else {
            print!("{}", crate::ops::init_config::render_role_config(role));
        }
        return Ok(true);
    }

    if cli.doctor {
        let backend = backend_name.unwrap_or("memory");
        if cli.doctor_repair
            && let Some(dir) = storage_path.map(std::path::Path::new)
        {
            let heal = crate::ops::doctor::run_startup_self_heal(dir, backend);
            if !heal.repaired_files.is_empty() {
                println!(
                    "repaired torn JSONL tails: {}",
                    heal.repaired_files.join(", ")
                );
            }
        }
        let checks = crate::ops::doctor::run_local_diagnostics(
            storage_path.map(std::path::Path::new),
            backend,
        );
        print!("{}", crate::ops::doctor::format_doctor_report(&checks));
        if checks
            .iter()
            .any(|c| c.severity == crate::ops::doctor::CheckSeverity::Fail)
        {
            anyhow::bail!("one or more doctor checks failed");
        }
        return Ok(true);
    }

    if let (Some(src), Some(dst)) = (&cli.migrate_engine_from, &cli.migrate_engine_to) {
        anyhow::bail!(
            "legacy RocksDB engine migration ({} -> {}) has been retired; MDBX + StaticFiles is the sole persistent storage backend",
            src.display(),
            dst.display()
        );
    }

    #[cfg_attr(not(any(feature = "full", feature = "mdbx")), allow(unused_variables))]
    if let Some(out_path) = &cli.dump_storage {
        #[cfg(not(any(feature = "full", feature = "mdbx")))]
        anyhow::bail!("--dump-storage requires a build with 'full' or 'mdbx' storage support");
        #[cfg(any(feature = "full", feature = "mdbx"))]
        {
            let Some(path) = storage_path else {
                anyhow::bail!(
                    "--dump-storage requires a storage path (--storage or [storage.path])"
                );
            };
            let format = crate::ops::storage_dumper::DumpFormat::parse(&cli.dump_format)?;
            let store = open_read_only_store(path)?;
            let report = crate::ops::storage_dumper::dump_storage(
                store.as_ref(),
                out_path,
                crate::ops::storage_dumper::DumpOptions {
                    format: Some(format),
                    contract_id: cli.dump_contract,
                    limit: None,
                },
            )?;
            println!(
                "Dumped {} storage entries ({} raw bytes) to {}.",
                report.entries_written,
                report.raw_bytes,
                out_path.display()
            );
            return Ok(true);
        }
    }

    #[cfg_attr(not(any(feature = "full", feature = "mdbx")), allow(unused_variables))]
    if let (Some(out_dir), Some(root_index), Some(root_raw)) = (
        &cli.snapshot_export_dir,
        cli.snapshot_root_index,
        &cli.snapshot_root_hash,
    ) {
        #[cfg(not(any(feature = "full", feature = "mdbx")))]
        anyhow::bail!("snapshot-export requires a build with 'full' or 'mdbx' storage support");
        #[cfg(any(feature = "full", feature = "mdbx"))]
        {
            let Some(path) = storage_path else {
                anyhow::bail!(
                    "snapshot-export requires a storage path (--storage or [storage.path])"
                );
            };
            let root_hash: neo_primitives::UInt256 = root_raw
                .trim()
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid --root hash '{root_raw}'"))?;
            let store = open_read_only_store(path)?;
            let (manifest, digest) = crate::sync::snapshot_bundle::export_snapshot_bundle(
                &store,
                out_dir,
                cli.snapshot_network_magic,
                root_index,
                root_hash,
                cli.snap_sync_chunk_size,
            )?;
            println!(
                "Exported snapshot bundle at height {root_index} ({} entries, {} chunk(s), digest={digest}) to {}.",
                manifest.total_entries,
                manifest.chunks.len(),
                out_dir.display(),
            );
            return Ok(true);
        }
    }

    #[cfg_attr(not(any(feature = "full", feature = "mdbx")), allow(unused_variables))]
    if let (Some(in_dir), Some(root_index), Some(root_raw)) = (
        &cli.snapshot_import_dir,
        cli.snapshot_root_index,
        &cli.snapshot_root_hash,
    ) {
        #[cfg(not(any(feature = "full", feature = "mdbx")))]
        anyhow::bail!("snapshot-import requires a build with 'full' or 'mdbx' storage support");
        #[cfg(any(feature = "full", feature = "mdbx"))]
        {
            if read_only_storage {
                anyhow::bail!(
                    "snapshot-import requires writable storage (remove --storage-read-only)"
                );
            }
            let Some(path) = storage_path else {
                anyhow::bail!(
                    "snapshot-import requires a storage path (--storage or [storage.path])"
                );
            };
            let trusted_root: neo_primitives::UInt256 = root_raw
                .trim()
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid --root hash '{root_raw}'"))?;
            let backend = backend_name.unwrap_or("mdbx");
            let storage_cfg = neo_storage::persistence::storage::StorageConfig {
                path: std::path::PathBuf::from(path),
                read_only: false,
                ..Default::default()
            };
            let provider = select_store_provider_with_profile(Some(backend), storage_cfg, true)?
                .with_context(|| {
                    format!("snapshot-import requires a persistent backend (got '{backend}')")
                })?;
            let store = provider
                .get_store(path)
                .map_err(|e| anyhow::anyhow!(e.to_string()))
                .with_context(|| format!("failed to open store '{path}' for snapshot-import"))?;
            let stats = crate::sync::snapshot_bundle::import_snapshot_bundle(
                &store,
                in_dir,
                cli.snapshot_network_magic,
                root_index,
                trusted_root,
            )?;
            store
                .try_flush_durable()
                .map_err(|e| anyhow::anyhow!(e.to_string()))
                .context("failed to durably flush store after snapshot-import")?;
            println!(
                "Imported snapshot bundle at height {root_index} ({} entries, {} chunk(s), digest={}).",
                stats.entries_applied, stats.chunks_applied, stats.manifest_digest,
            );
            return Ok(true);
        }
    }

    #[cfg_attr(
        not(all(feature = "neofs-sync", any(feature = "full", feature = "mdbx"))),
        allow(unused_variables)
    )]
    if let (Some(container_id), Some(root_index), Some(root_raw)) = (
        &cli.neofs_snap_container,
        cli.snapshot_root_index,
        &cli.snapshot_root_hash,
    ) {
        #[cfg(not(all(feature = "neofs-sync", any(feature = "full", feature = "mdbx"))))]
        anyhow::bail!(
            "neofs-snap-sync requires a build with 'neofs-sync' and ('full' or 'mdbx') features"
        );
        #[cfg(all(feature = "neofs-sync", any(feature = "full", feature = "mdbx")))]
        {
            if read_only_storage {
                anyhow::bail!(
                    "neofs-snap-sync requires writable storage (remove --storage-read-only)"
                );
            }
            let Some(path) = storage_path else {
                anyhow::bail!(
                    "neofs-snap-sync requires a storage path (--storage or [storage.path])"
                );
            };
            let trusted_root: neo_primitives::UInt256 = root_raw
                .trim()
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid --root hash '{root_raw}'"))?;
            let backend = backend_name.unwrap_or("mdbx");
            let storage_cfg = neo_storage::persistence::storage::StorageConfig {
                path: std::path::PathBuf::from(path),
                read_only: false,
                ..Default::default()
            };
            let provider = select_store_provider_with_profile(Some(backend), storage_cfg, true)?
                .with_context(|| {
                    format!("neofs-snap-sync requires a persistent backend (got '{backend}')")
                })?;
            let store = provider
                .get_store(path)
                .map_err(|e| anyhow::anyhow!(e.to_string()))
                .with_context(|| format!("failed to open store '{path}' for neofs-snap-sync"))?;
            let section = crate::config::NeoFsSyncSection {
                enabled: true,
                addresses: cli.neofs_snap_addresses.clone(),
                container_id: container_id.clone(),
                workers: cli.neofs_snap_workers,
                ..Default::default()
            };
            let network = cli.snapshot_network_magic;
            let (entries, chunks, digest) = neo_rpc_server::block_on_send(
                crate::sync::neofs_sync::run_neofs_state_snapshot_sync(
                    &store,
                    &section,
                    network,
                    root_index,
                    trusted_root,
                ),
            )
            .map_err(|e| anyhow::anyhow!("neofs-snap-sync runtime failed: {e}"))??;
            println!(
                "NeoFS snap-synced height {root_index} ({entries} entries, {chunks} chunk(s), digest={digest})."
            );
            return Ok(true);
        }
    }

    #[cfg_attr(not(any(feature = "full", feature = "mdbx")), allow(unused_variables))]
    if let (Some(peer_raw), Some(root_raw)) = (&cli.snap_sync_peer, &cli.snap_sync_root) {
        #[cfg(not(any(feature = "full", feature = "mdbx")))]
        anyhow::bail!("snap-sync requires a build with 'full' or 'mdbx' storage support");
        #[cfg(any(feature = "full", feature = "mdbx"))]
        {
            if read_only_storage {
                anyhow::bail!("snap-sync requires writable storage (remove --storage-read-only)");
            }
            let Some(path) = storage_path else {
                anyhow::bail!("snap-sync requires a storage path (--storage or [storage.path])");
            };
            let peer_addr: std::net::SocketAddr = peer_raw.parse().with_context(|| {
                format!("invalid --peer address '{peer_raw}' (expected IP:PORT)")
            })?;
            let trusted_root: neo_primitives::UInt256 = root_raw
                .trim()
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid --root hash '{root_raw}'"))?;
            let backend = backend_name.unwrap_or("mdbx");
            let storage_cfg = neo_storage::persistence::storage::StorageConfig {
                path: std::path::PathBuf::from(path),
                read_only: false,
                ..Default::default()
            };
            let provider = select_store_provider_with_profile(Some(backend), storage_cfg, true)?
                .with_context(|| {
                    format!("snap-sync requires a persistent backend (got '{backend}')")
                })?;
            let store = provider
                .get_store(path)
                .map_err(|e| anyhow::anyhow!(e.to_string()))
                .with_context(|| format!("failed to open store '{path}' for snap-sync"))?;
            let stats = crate::sync::state_sync_sidecar::sync_from_peer(
                peer_addr,
                &store,
                trusted_root,
                cli.snap_sync_chunk_size,
                crate::sync::state_sync_sidecar::DEFAULT_MAX_SNAP_CHUNKS,
                crate::sync::state_sync_sidecar::SIDECAR_IO_TIMEOUT,
            )?;
            store
                .try_flush_durable()
                .map_err(|e| anyhow::anyhow!(e.to_string()))
                .context("failed to durably flush store after snap-sync")?;
            println!(
                "Snap-synced {} entries across {} authenticated chunk(s) at root {}.",
                stats.entries_applied, stats.chunks_applied, trusted_root,
            );
            return Ok(true);
        }
    }

    if cli.rebuild_mpt {
        #[cfg(not(any(feature = "full", feature = "mdbx")))]
        anyhow::bail!("rebuild-mpt requires a build with 'full' or 'mdbx' storage support");
        #[cfg(any(feature = "full", feature = "mdbx"))]
        {
            if read_only_storage {
                anyhow::bail!("rebuild-mpt requires writable storage (remove --storage-read-only)");
            }
            let Some(path) = storage_path else {
                anyhow::bail!("rebuild-mpt requires a storage path (--storage or [storage.path])");
            };
            let backend = backend_name.unwrap_or("mdbx");
            let storage_cfg = neo_storage::persistence::storage::StorageConfig {
                path: std::path::PathBuf::from(path),
                read_only: false,
                ..Default::default()
            };
            let provider = select_store_provider_with_profile(Some(backend), storage_cfg, true)?
                .with_context(|| {
                    format!("rebuild-mpt requires a persistent backend (got '{backend}')")
                })?;
            let store = provider
                .get_store(path)
                .map_err(|e| anyhow::anyhow!(e.to_string()))
                .with_context(|| format!("failed to open store '{path}' for rebuild-mpt"))?;
            let (root, stats) =
                rebuild_mpt_for_store(&store, cli.rebuild_mpt_height, cli.rebuild_mpt_full_state)?;
            store
                .try_flush_durable()
                .map_err(|e| anyhow::anyhow!(e.to_string()))
                .context("failed to durably flush store after rebuild-mpt")?;
            println!(
                "Rebuilt {} MPT at height {}: root={} leaves={} nodes={}",
                if cli.rebuild_mpt_full_state {
                    "full-state"
                } else {
                    "pruned-path"
                },
                root.index,
                root.root_hash,
                stats.leaf_count,
                stats.nodes_written,
            );
            return Ok(true);
        }
    }

    if let Some(keep_from_height) = cli.prune_history_keep_from {
        #[cfg(not(feature = "mdbx"))]
        {
            let _ = keep_from_height;
            anyhow::bail!("prune-history requires a build with the 'mdbx' feature");
        }
        #[cfg(feature = "mdbx")]
        {
            if read_only_storage {
                anyhow::bail!(
                    "prune-history requires writable storage (remove --storage-read-only)"
                );
            }
            let Some(path) = storage_path else {
                anyhow::bail!(
                    "prune-history requires a storage path (--storage or [storage.path])"
                );
            };
            let (removed, reclaimed, hist_removed, hist_reclaimed) =
                prune_storage_history(path, keep_from_height)?;
            println!(
                "Pruned {removed} sealed cold segment(s) ({reclaimed} bytes) and {hist_removed} flat-history segment(s) ({hist_reclaimed} bytes) strictly below height {keep_from_height}."
            );
            return Ok(true);
        }
    }

    #[cfg_attr(not(any(feature = "full", feature = "mdbx")), allow(unused_variables))]
    if let Some(out_path) = &cli.export_ncsp {
        #[cfg(not(any(feature = "full", feature = "mdbx")))]
        anyhow::bail!("--export-ncsp requires a build with 'full' or 'mdbx' storage support");
        #[cfg(any(feature = "full", feature = "mdbx"))]
        {
            let Some(path) = storage_path else {
                anyhow::bail!(
                    "--export-ncsp requires a storage path (--storage or [storage.path])"
                );
            };
            let store = open_read_only_store(path)?;
            let (start, end) = if let Some(range_str) = cli.export_ncsp_range.as_deref() {
                let (start_s, end_s) = range_str.split_once("..=").ok_or_else(|| {
                    anyhow::anyhow!(
                        "invalid --export-ncsp-range '{range_str}'; expected START..=END"
                    )
                })?;
                (
                    start_s.trim().parse().context("invalid start height")?,
                    end_s.trim().parse().context("invalid end height")?,
                )
            } else {
                let cache =
                    neo_storage::persistence::StoreCache::new_from_snapshot(store.snapshot());
                let tip = neo_execution::LedgerContract::new()
                    .current_index(&cache)
                    .map_err(|e| anyhow::anyhow!("read tip height for export-ncsp: {e}"))?;
                (0, tip)
            };
            let report = crate::sync::ncsp::export_ncsp_range(
                store.as_ref(),
                protocol_settings,
                crate::sync::ncsp::ExportNcspOptions {
                    start,
                    end,
                    traceable_window: cli.export_ncsp_traceable_window,
                    epoch_interval: cli.export_ncsp_epoch_interval,
                    zstd_level: cli.export_ncsp_zstd_level,
                },
                out_path,
            )?;
            println!(
                "Exported NCSP v1 {}..={} (traceable_start={}, ancient_folded={}, ancient_spans={}, ancient_tx_blocks={}, traceable_blocks={}, traceable_tx_blocks={}, epoch_anchors={}, bytes={} [{:.2} MiB], elapsed={:.2}s) to {}.",
                report.start_height,
                report.end_height,
                report.traceable_window_start,
                report.ancient_empty_blocks_folded,
                report.ancient_empty_spans,
                report.ancient_tx_blocks,
                report.traceable_blocks,
                report.traceable_tx_blocks,
                report.epoch_anchors,
                report.bytes_written,
                report.bytes_written as f64 / (1024.0 * 1024.0),
                report.elapsed_secs,
                out_path.display()
            );
            return Ok(true);
        }
    }

    #[cfg_attr(not(any(feature = "full", feature = "mdbx")), allow(unused_variables))]
    if let (Some(out_path), Some(range_str)) = (&cli.export_acc, &cli.export_range) {
        #[cfg(not(any(feature = "full", feature = "mdbx")))]
        anyhow::bail!("--export-acc requires a build with 'full' or 'mdbx' storage support");
        #[cfg(any(feature = "full", feature = "mdbx"))]
        {
            let Some(path) = storage_path else {
                anyhow::bail!("--export-acc requires a storage path (--storage or [storage.path])");
            };
            let (start_s, end_s) = range_str.split_once("..=").ok_or_else(|| {
                anyhow::anyhow!("invalid --export-range '{range_str}'; expected START..=END")
            })?;
            let start: u32 = start_s.trim().parse().context("invalid start height")?;
            let end: u32 = end_s.trim().parse().context("invalid end height")?;
            let store = open_read_only_store(path)?;
            let report =
                crate::sync::export_acc::export_acc_range(store.as_ref(), start, end, out_path)?;
            println!(
                "Exported {} blocks ({}..={}) ({} bytes) to {}.",
                report.block_count,
                report.start_height,
                end,
                report.bytes_written,
                out_path.display()
            );
            return Ok(true);
        }
    }

    // The report opens the store read-only and starts no node. Nothing below
    // may run first: a start writes to a store (network markers, the genesis
    // block, repairs) before anything is read, and a report must change nothing.
    if cli.db_stat {
        #[cfg(not(any(feature = "full", feature = "mdbx")))]
        anyhow::bail!(
            "--db-stat needs a build with a persistent store provider ('full' or 'mdbx' feature)"
        );

        #[cfg(any(feature = "full", feature = "mdbx"))]
        {
            let backend = backend_name.unwrap_or("memory");
            let Some(path) = storage_path else {
                anyhow::bail!("--db-stat requires a storage path (--storage or [storage.path])");
            };
            if backend.eq_ignore_ascii_case("memory") {
                anyhow::bail!(
                    "--db-stat requires a persistent storage backend (mdbx; configured '{backend}')"
                );
            }
            let report =
                crate::ops::store_stat::measure_read_only(path).map_err(anyhow::Error::msg)?;
            print!("{}", crate::ops::store_stat::format_report(&report));
            return Ok(true);
        }
    }

    Ok(false)
}

fn log_startup_banner(
    protocol_settings: &ProtocolSettings,
    node_config: &NodeConfig,
    storage_path: Option<&str>,
    backend_name: Option<&str>,
) {
    info!(
        target: "neo",
        seeds = ?protocol_settings.seed_list,
        network_magic = format_args!("0x{:08x}", protocol_settings.network),
        listen_port = node_config.p2p.listen_port,
        storage = storage_path.unwrap_or("<none>"),
        backend = backend_name.unwrap_or("memory"),
        "using protocol settings"
    );
    info!(
        target: "neo",
        build = %build_feature_summary(),
        "build profile"
    );
}

fn resolve_bootstrap_sync_modes(
    cli: &NodeCli,
    node_config: &NodeConfig,
    backend_name: Option<&str>,
    storage_path: Option<&str>,
) -> Result<(bool, bool)> {
    // NGD data-package fast sync (`--fast-sync` or `[fast_sync] enabled`):
    // an automatic fetch → verify → import bootstrap that runs before P2P
    // starts. An explicit `--import-acc` path takes precedence (the operator
    // already supplied a package).
    let custom_fast_sync_url = node_config
        .fast_sync
        .url
        .as_deref()
        .is_some_and(|u| !u.trim().is_empty());
    let fast_sync_requested =
        (cli.fast_sync || node_config.fast_sync.enabled || custom_fast_sync_url)
            && cli.import_acc.is_none()
            && cli.import_ncsp.is_none();
    if fast_sync_requested {
        let backend = backend_name.unwrap_or("memory");
        if backend.eq_ignore_ascii_case("memory") {
            bail!("fast sync requires a persistent storage backend (mdbx; configured '{backend}')");
        }
        if storage_path.is_none() {
            bail!("fast sync requires a storage path (--storage or [storage.path])");
        }
    }

    // NeoFS archive block sync (`--neofs-sync` or `[neofs_sync] enabled`):
    // the same pre-P2P bootstrap shape as fast sync, streaming the archive
    // container's block objects instead of an NGD data package.
    let neofs_sync_requested = (cli.neofs_sync || node_config.neofs_sync.enabled)
        && cli.import_acc.is_none()
        && cli.import_ncsp.is_none();
    if neofs_sync_requested {
        let backend = backend_name.unwrap_or("memory");
        if backend.eq_ignore_ascii_case("memory") {
            bail!(
                "NeoFS sync requires a persistent storage backend (mdbx; configured '{backend}')"
            );
        }
        if storage_path.is_none() {
            bail!("NeoFS sync requires a storage path (--storage or [storage.path])");
        }
    }

    if cli.import_only
        && cli.import_acc.is_none()
        && cli.import_ncsp.is_none()
        && !fast_sync_requested
        && !neofs_sync_requested
    {
        bail!(
            "--import-only requires --import-acc, --import-ncsp, --fast-sync, --fast-sync-url, or --neofs-sync"
        );
    }

    Ok((fast_sync_requested, neofs_sync_requested))
}

fn prepare_storage_provider(
    backend_name: Option<&str>,
    storage_path: Option<&str>,
    storage_config: StorageConfig,
    protocol_settings: &ProtocolSettings,
    read_only_storage: bool,
    prefer_high_throughput: bool,
) -> Result<Option<Arc<dyn StoreProvider>>> {
    let store_provider =
        select_store_provider_with_profile(backend_name, storage_config, prefer_high_throughput)?;
    if let (Some(_provider), Some(path)) = (&store_provider, storage_path) {
        // An unmarked directory receives the marker of the configured network
        // below, so the store itself has to confirm that network first.
        if !std::path::Path::new(path)
            .join(super::config::NETWORK_METADATA_FILE)
            .exists()
        {
            check_storage_genesis(path, protocol_settings)?;
        }
        // The marker files are only written into a directory that exists, and
        // they are what tells a later boot which network the data belongs to.
        // Creating the directory first marks a first boot too, instead of
        // leaving the store unmarked until it is opened a second time.
        if !read_only_storage {
            std::fs::create_dir_all(path)
                .with_context(|| format!("failed to create storage directory {path}"))?;
        }
        check_storage_network(path, protocol_settings.network, read_only_storage)?;
        let backend_label = backend_name.unwrap_or("unknown");
        crate::ops::schema_version::check_or_write_schema_metadata(
            std::path::Path::new(path),
            backend_label,
            read_only_storage,
        )?;
    }
    if store_provider.is_some() && storage_path.is_none() {
        let backend = backend_name.unwrap_or("unknown");
        bail!("storage backend '{backend}' requires a data path (--storage or [storage.path])");
    }
    Ok(store_provider.map(Arc::from))
}

fn initialize_neo_system(
    node_config: &NodeConfig,
    protocol_settings: &ProtocolSettings,
    store_provider: Option<Arc<dyn StoreProvider>>,
    storage_path: Option<String>,
    state_service_settings: Option<StateServiceSettings>,
) -> Result<Arc<NeoSystem>> {
    // Genesis must be persisted after ApplicationLogs and TokensTracker are
    // registered. Construction used to persist it immediately, and the .acc
    // import then skipped height 0, so those plugins never saw the genesis block.
    //
    if node_config.storage_prefetch_deprecated_enabled() {
        warn!(
            target: "neo",
            "[storage.prefetch] is deprecated and ignored; the layered ReadCache has been removed in favor of MDBX mmap and HotKeyCache"
        );
    }
    let force_full_verify = std::env::var("NEO_VERIFY_FULL_CHAIN_ON_STARTUP")
        .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"));
    let unclean_marker = storage_path.as_deref().is_some_and(|dir| {
        let p = std::path::Path::new(dir);
        p.join(crate::ops::crash_recovery::RUNNING_LOCK_FILE)
            .exists()
            || p.join(crate::ops::crash_recovery::CRASH_LATEST_FILE)
                .exists()
    });
    let hydration_mode = if !force_full_verify && !unclean_marker {
        "trailing_window"
    } else {
        "full_chain"
    };
    let system = if !force_full_verify && !unclean_marker {
        NeoSystem::new_with_state_service_deferring_genesis_fast_hydration(
            protocol_settings.clone(),
            store_provider,
            storage_path,
            state_service_settings,
        )
    } else {
        NeoSystem::new_with_state_service_deferring_genesis(
            protocol_settings.clone(),
            store_provider,
            storage_path,
            state_service_settings,
        )
    }
    .map_err(|e| anyhow::anyhow!(e.to_string()))
    .context("failed to initialise NeoSystem")?;
    info!(
        target: "neo",
        hydration_mode,
        force_full_verify,
        unclean_marker,
        "ledger hydration mode selected"
    );
    let execution_mode: ExecutionMode = node_config
        .execution
        .mode
        .parse()
        .map_err(anyhow::Error::msg)?;
    system.set_execution_mode(execution_mode);
    // Observation-only profiling: it feeds the MPT and native hook telemetry
    // families and never changes an execution or consensus result.
    system.set_execution_profiling(node_config.execution.profiling);
    // Unified DAG-partitioned Block-STM scheduler: commit order and every
    // result stay bit-identical to the canonical serial loop. Off unless configured.
    system.set_block_stm_execution(node_config.execution.parallel_enabled);
    info!(
        target: "neo",
        execution_mode = execution_mode.as_str(),
        execution_profiling = node_config.execution.profiling,
        execution_parallel = node_config.execution.parallel_enabled,
        "transaction execution engine selected"
    );
    configure_live_reference_roots(&system)
        .context("failed to configure live state-root validation")?;

    validate_contract_management_integrity(&system)
        .context("contract management storage integrity check failed")?;
    check_onchain_hardfork_sentinel(&system)?;

    apply_mempool_policy(node_config, &system);
    Ok(system)
}

fn decode_signed_le_u32(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() {
        return Some(0);
    }
    // Neo signed little-endian integers: negative if MSB of last byte is set.
    if bytes.last().is_some_and(|b| b & 0x80 != 0) {
        return None;
    }
    // Trim redundant positive sign-extension zero bytes.
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == 0 {
        end -= 1;
    }
    if end > 4 {
        return None;
    }
    let mut buf = [0u8; 4];
    buf[..end].copy_from_slice(&bytes[..end]);
    Some(u32::from_le_bytes(buf))
}

fn check_onchain_hardfork_sentinel(system: &NeoSystem) -> Result<()> {
    use neo_execution::PolicyContract;
    use neo_protocol::HardforkManager;
    use neo_storage::persistence::SeekDirection;
    use neo_storage::types::StorageKey;

    let supported = HardforkManager::all()
        .iter()
        .map(|hf| hf.raw_name().to_string());
    let mut sentinel = crate::ops::hardfork_sentinel::OnChainHardforkMonitor::new(supported);
    let prefix = StorageKey::create(PolicyContract::ID, PolicyContract::PREFIX_HARDFORK);
    let store = system.store();
    for (key, item) in store.find(Some(&prefix), SeekDirection::Forward) {
        let suffix = key.suffix();
        if suffix.first().copied() != Some(PolicyContract::PREFIX_HARDFORK) || suffix.len() < 2 {
            continue;
        }
        let name = String::from_utf8_lossy(&suffix[1..]).into_owned();
        if let Some(height) = decode_signed_le_u32(item.value_bytes().as_ref()) {
            sentinel.observe_scheduled(name, height);
        }
    }
    match sentinel.evaluate(system.current_block_index()) {
        crate::ops::hardfork_sentinel::SentinelStatus::Clear => Ok(()),
        crate::ops::hardfork_sentinel::SentinelStatus::UpcomingSupported {
            name,
            activation_height,
            blocks_remaining,
        } => {
            info!(
                target: "neo",
                hardfork = %name,
                activation_height,
                blocks_remaining,
                "upcoming supported hardfork scheduled on-chain"
            );
            Ok(())
        }
        crate::ops::hardfork_sentinel::SentinelStatus::UnsupportedCountdown {
            name,
            activation_height,
            blocks_remaining,
        } => {
            warn!(
                target: "neo",
                hardfork = %name,
                activation_height,
                blocks_remaining,
                "UNSUPPORTED hardfork scheduled on-chain; upgrade node binary before activation"
            );
            Ok(())
        }
        crate::ops::hardfork_sentinel::SentinelStatus::UnsupportedReachedPause {
            name,
            activation_height,
        } => {
            bail!(
                "refusing to run past unsupported on-chain hardfork '{name}' (activation height {activation_height})"
            );
        }
    }
}

async fn handle_post_genesis_maintenance(
    cli: &NodeCli,
    system: &Arc<NeoSystem>,
    storage_path: Option<&str>,
    application_logs_service: Option<&ApplicationLogsService>,
) -> Result<bool> {
    let rewrite_vmstate = crate::env::is_set("NEO_REWRITE_PERSIST_VMSTATE");
    let rewrite_gas_exception = crate::env::is_set("NEO_REWRITE_GAS_EXCEPTION");
    if rewrite_vmstate || rewrite_gas_exception {
        if rewrite_vmstate {
            let rewritten = application_logs_service
                .map(neo_rpc_server::application_logs::ApplicationLogsService::rewrite_native_persist_break_to_halt)
                .transpose()
                .map_err(|err| anyhow::anyhow!(err))
                .context("failed to rewrite native persist vmstate")?
                .unwrap_or(0);
            info!(
                target: "neo",
                rewritten,
                "rewrote OnPersist/PostPersist vmstate BREAK to HALT"
            );
        }
        if rewrite_gas_exception {
            let rewritten = application_logs_service
                .map(neo_rpc_server::application_logs::ApplicationLogsService::rewrite_fault_exception_messages)
                .transpose()
                .map_err(|err| anyhow::anyhow!(err))
                .context("failed to rewrite fault exception text")?
                .unwrap_or(0);
            info!(
                target: "neo",
                rewritten,
                "rewrote application log fault exceptions to C# text"
            );
        }
        if let Some(logs) = application_logs_service {
            logs.flush();
        }
        shut_down(Arc::clone(system), "after application log rewrite").await?;
        return Ok(true);
    }

    if crate::env::is_set("NEO_EXIT_AFTER_GENESIS") {
        info!(
            target: "neo",
            "genesis persisted and NEO_EXIT_AFTER_GENESIS is set; shutting down"
        );
        shut_down(Arc::clone(system), "after genesis persist").await?;
        return Ok(true);
    }

    if let Some(backup_dir) = cli.backup_dir.as_ref() {
        let backup =
            crate::sync::backup::create_backup(system, storage_path, backup_dir).map(|report| {
                info!(
                    target: "neo",
                    backup = %report.target.display(),
                    stores = report.stores.len(),
                    block_height_at_start = report.block_height_at_start,
                    block_height_at_end = report.block_height_at_end,
                    "storage backup written; shutting down"
                );
            });
        shut_down(Arc::clone(system), "after storage backup").await?;
        backup.map_err(anyhow::Error::msg)?;
        return Ok(true);
    }

    if let Some(import_path) = cli.import_ncsp.as_ref() {
        let summary = crate::sync::ncsp::import_ncsp_file(system, import_path)
            .context("failed to verify and import NCSP v1 package")?;
        info!(
            target: "neo",
            start_height = summary.start_height,
            final_height = summary.final_height,
            traceable_window_start = summary.traceable_window_start,
            ancient_empty_spans = summary.ancient_empty_spans,
            ancient_empty_blocks_folded = summary.ancient_empty_blocks_folded,
            ancient_tx_blocks = summary.ancient_tx_blocks,
            traceable_empty_blocks_folded = summary.traceable_empty_blocks_folded,
            traceable_tx_blocks = summary.traceable_tx_blocks,
            epoch_roots_verified = summary.epoch_roots_verified,
            tip_witness_verified = summary.tip_witness_verified,
            elapsed_secs = format_args!("{:.2}", summary.elapsed_secs),
            "NCSP v1 import completed"
        );
        if cli.import_only {
            info!(
                target: "neo",
                "NCSP import completed and --import-only is set; shutting down"
            );
            shut_down(Arc::clone(system), "after NCSP import").await?;
            return Ok(true);
        }
    }

    if let Some(import_path) = cli.import_acc.as_ref() {
        if crate::sync::ncsp::is_ncsp_file(import_path)? {
            let summary = crate::sync::ncsp::import_ncsp_file(system, import_path)
                .context("failed to verify and import NCSP v1 package")?;
            info!(
                target: "neo",
                final_height = summary.final_height,
                ancient_empty_blocks_folded = summary.ancient_empty_blocks_folded,
                traceable_empty_blocks_folded = summary.traceable_empty_blocks_folded,
                epoch_roots_verified = summary.epoch_roots_verified,
                tip_witness_verified = summary.tip_witness_verified,
                elapsed_secs = format_args!("{:.2}", summary.elapsed_secs),
                "NCSP v1 import completed (auto-detected via --import-acc)"
            );
        } else {
            let summary =
                crate::sync::import_acc::import_acc_file(system, import_path, storage_path)
                    .context("failed to import blocks from .acc file")?;
            import_summary::log_acc_import_summary(&summary);
        }
        if cli.import_only {
            info!(
                target: "neo",
                "import completed and --import-only is set; shutting down"
            );
            shut_down(Arc::clone(system), "after import").await?;
            return Ok(true);
        }
    }

    Ok(false)
}

async fn run_pre_p2p_bootstrap_syncs(
    system: &Arc<NeoSystem>,
    node_config: &NodeConfig,
    network: u32,
    storage_path: Option<&str>,
    fast_sync_requested: bool,
    neofs_sync_requested: bool,
    temp_state_verifier: bool,
) -> Result<()> {
    if fast_sync_requested {
        crate::sync::fast_sync::run_ngd_fast_sync(
            system,
            &node_config.fast_sync,
            network,
            storage_path,
            temp_state_verifier,
        )
        .await
        .context("NGD data-package fast sync failed")?;
        info!(
            target: "neo",
            "fast sync bootstrap complete; joining the network for the tail sync"
        );
    }

    if neofs_sync_requested {
        #[cfg(feature = "neofs-sync")]
        {
            crate::sync::neofs_sync::run_neofs_block_sync(system, &node_config.neofs_sync, network)
                .await
                .context("NeoFS archive sync failed")?;
            info!(
                target: "neo",
                "NeoFS archive bootstrap complete; joining the network for the tail sync"
            );
        }
        #[cfg(not(feature = "neofs-sync"))]
        bail!(
            "NeoFS sync is enabled in the profile but this binary was built without the \
             'neofs-sync' feature (enable it via --features neofs-sync or --features full)"
        );
    }

    Ok(())
}

/// Verifies the SHA-256 hash chain of a bounded JSONL audit log file.
#[cfg(any(feature = "full", feature = "mdbx", test))]
fn rebuild_mpt_for_store(
    store: &Arc<dyn neo_storage::persistence::Store>,
    explicit_height: Option<u32>,
    full_state: bool,
) -> Result<(
    neo_system::state_service::StateRoot,
    neo_mpt::BottomUpBuildStats,
)> {
    let tip_height = match explicit_height {
        Some(h) => h,
        None => {
            let cache = neo_storage::persistence::StoreCache::new_from_snapshot(store.snapshot());
            neo_execution::LedgerContract::new()
                .current_index(cache.data_cache())
                .map_err(|e| anyhow::anyhow!(e.to_string()))
                .context("failed to read LedgerContract current index for rebuild-mpt")?
        }
    };
    neo_system::state_service::snap_sync::rebuild_mpt_from_plain_state(
        store, tip_height, full_state,
    )
    .map_err(|e| anyhow::anyhow!(e.to_string()))
    .with_context(|| format!("failed to rebuild MPT at height {tip_height}"))
}

#[cfg(feature = "ai-diagnostics")]
fn verify_audit_log_file(path: &std::path::Path) -> Result<usize> {
    const MAX_AUDIT_FILE_BYTES: u64 = 64 * 1024 * 1024;
    let meta = std::fs::metadata(path)
        .with_context(|| format!("cannot read audit log metadata at {}", path.display()))?;
    if meta.len() > MAX_AUDIT_FILE_BYTES {
        bail!(
            "audit log '{}' exceeds {} bytes safety cap",
            path.display(),
            MAX_AUDIT_FILE_BYTES
        );
    }
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read audit log at {}", path.display()))?;
    let mut events = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let event: neo_probe::ai_agent::AuditEvent =
            serde_json::from_str(trimmed).with_context(|| {
                format!(
                    "invalid JSON audit event at line {} in {}",
                    idx + 1,
                    path.display()
                )
            })?;
        events.push(event);
    }
    neo_probe::ai_agent::verify_audit_chain(&events)
        .map_err(|e| anyhow::anyhow!("audit hash-chain verification failed: {e}"))?;
    Ok(events.len())
}

const WALLET_INFO_ACCOUNT_LIMIT: usize = 50;

fn resolve_offline_wallet_password(
    password_file: Option<&std::path::Path>,
) -> Result<zeroize::Zeroizing<String>> {
    if let Some(path) = password_file {
        return super::services::read_labeled_secret_file(path, "wallet password file");
    }
    if let Some(cred_dir) = std::env::var_os("CREDENTIALS_DIRECTORY") {
        let cred_path = std::path::PathBuf::from(cred_dir).join("neo_wallet_password");
        if cred_path.is_file() {
            return super::services::read_labeled_secret_file(&cred_path, "wallet password file");
        }
    }
    if let Ok(pw) = std::env::var("NEO_WALLET_PASSWORD")
        && !pw.is_empty()
    {
        return Ok(zeroize::Zeroizing::new(pw));
    }
    bail!(
        "wallet password required (--password-file, $CREDENTIALS_DIRECTORY/neo_wallet_password, or NEO_WALLET_PASSWORD)"
    )
}

fn inspect_wallet_offline(
    wallet_path: &std::path::Path,
    password: &str,
    settings: Arc<ProtocolSettings>,
) -> Result<String> {
    if !wallet_path.exists() {
        bail!("wallet file not found: {}", wallet_path.display());
    }
    let backend = if wallet_path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("db3"))
    {
        "sqlite-db3"
    } else {
        "nep6-json"
    };
    let wallet = super::services::open_wallet_by_extension(wallet_path, password, settings)?;
    let (accounts, total) = wallet.get_accounts_bounded(WALLET_INFO_ACCOUNT_LIMIT);
    let mut out = format!(
        "Wallet: {}\nBackend: {backend}\nPath: {}\nVersion: {}\nAccounts: {total}\n",
        wallet.name(),
        wallet_path.display(),
        wallet.version(),
    );
    for account in &accounts {
        let label = account.label().unwrap_or("-");
        out.push_str(&format!(
            "  - {}  default={}  locked={}  has_key={}  label={label}\n",
            account.address(),
            account.is_default(),
            account.is_locked(),
            account.has_key(),
        ));
    }
    if total > accounts.len() {
        out.push_str(&format!(
            "  ... ({} more account(s) omitted; showing first {})\n",
            total - accounts.len(),
            accounts.len()
        ));
    }
    Ok(out)
}

#[cfg(feature = "mdbx")]
pub(crate) fn prune_storage_history(
    path: &str,
    keep_from_height: u32,
) -> Result<(usize, u64, usize, u64)> {
    prune_storage_history_with_static_cfg(
        path,
        keep_from_height,
        neo_system::state_service::StaticFileConfig::default(),
    )
}

#[cfg(feature = "mdbx")]
fn prune_storage_history_with_static_cfg(
    path: &str,
    keep_from_height: u32,
    static_cfg: neo_system::state_service::StaticFileConfig,
) -> Result<(usize, u64, usize, u64)> {
    let storage_cfg = neo_storage::persistence::storage::StorageConfig {
        path: std::path::PathBuf::from(path),
        read_only: false,
        ..Default::default()
    };
    let mdbx_cfg =
        neo_storage::persistence::providers::mdbx::MdbxConfig::from_storage_config(storage_cfg)
            .with_tiering(
                neo_storage::persistence::providers::mdbx::TieringPolicy::ColdLedgerOnly {
                    cold_ledger_min_bytes: 512,
                },
            );
    let store = neo_storage::persistence::providers::mdbx::MdbxStore::open(&mdbx_cfg)
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .with_context(|| format!("failed to open MDBX store '{path}' for prune-history"))?;
    let (removed, reclaimed) = store
        .prune_cold_ledger_segments_before_height(keep_from_height)
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    let history_dir = std::path::Path::new(path).join("history");
    let (hist_removed, hist_reclaimed) = if history_dir.exists() {
        let history =
            neo_system::state_service::FlatHistoryStore::open(&history_dir, static_cfg, false)
                .map_err(|e| anyhow::anyhow!(e.to_string()))
                .with_context(|| {
                    format!(
                        "failed to open flat history store '{}' for prune-history",
                        history_dir.display()
                    )
                })?;
        history
            .prune_before_height(keep_from_height)
            .map_err(|e| anyhow::anyhow!(e.to_string()))?
    } else {
        (0, 0)
    };
    Ok((removed, reclaimed, hist_removed, hist_reclaimed))
}

/// Transfers explicit operator environment switches into library crates once at
/// node startup so libraries stay free of hidden `std::env::var` reads.
fn configure_library_runtime_flags() {
    use neo_execution::env_flags::ExecutionRuntimeFlags;

    neo_mpt::cache::set_full_state_fast_commit_enabled(!crate::env::is_set(
        "NEO_RS_DISABLE_FULL_STATE_FAST_COMMIT",
    ));

    let trace_block_range = crate::env::value("NEO_TRACE_BLOCK").and_then(|raw| {
        if let Some((start, end)) = raw.split_once('-') {
            Some((start.trim().parse().ok()?, end.trim().parse().ok()?))
        } else {
            let block = raw.parse().ok()?;
            Some((block, block))
        }
    });
    let gas_watch_account = crate::env::value("NEO_GAS_WATCH_ACCOUNT").and_then(|raw| {
        match neo_primitives::UInt160::parse(&raw) {
            Ok(value) => Some(value),
            Err(err) => {
                tracing::warn!(
                    target: "neo",
                    account = %raw,
                    error = %err,
                    "invalid NEO_GAS_WATCH_ACCOUNT; gas watch disabled"
                );
                None
            }
        }
    });
    neo_execution::env_flags::configure(ExecutionRuntimeFlags {
        persist_profile: crate::env::flag("NEO_PERSIST_PROFILE", false),
        trace_call_native: crate::env::flag("NEO_TRACE_CALL_NATIVE", false),
        trace_storage_get: crate::env::is_set("NEO_TRACE_STORAGE_GET"),
        trace_storage_put: crate::env::is_set("NEO_TRACE_STORAGE_PUT"),
        contract_metadata_cache: !crate::env::is_set("NEO_RS_DISABLE_CONTRACT_METADATA_CACHE"),
        contract_script_cache: !crate::env::is_set("NEO_RS_DISABLE_CONTRACT_SCRIPT_CACHE"),
        contract_state_cache: !crate::env::is_set("NEO_RS_DISABLE_CONTRACT_STATE_CACHE"),
        contract_query_cache: !crate::env::is_set("NEO_RS_DISABLE_CONTRACT_QUERY_CACHE"),
        native_fee_cache: !crate::env::is_set("NEO_RS_DISABLE_NATIVE_FEE_CACHE"),
        trace_block_range,
        gas_watch_account,
    });

    neo_p2p::memory_pressure::configure_default_rss_limits(
        crate::env::parse("NEO_P2P_RSS_LIMIT_MB"),
        crate::env::parse("NEO_RSS_BUDGET_MIB"),
    );

    let fixture_compat = crate::env::value("NEO_LISTPLUGINS_COMPAT").is_some_and(|raw| {
        matches!(
            raw.to_ascii_lowercase().as_str(),
            "fixture" | "fixtures" | "legacy"
        )
    });
    neo_rpc_server::configure_list_plugins(fixture_compat, crate::env::value("NEO_PLUGIN_VERSION"));

    #[cfg(feature = "tee-sgx")]
    neo_keystore::tee::sgx_env::configure_sgx_env(neo_keystore::tee::sgx_env::SgxRuntimeEnv {
        quote_hex: crate::env::value("NEO_TEE_SGX_QUOTE_HEX"),
        quote_path: crate::env::value("NEO_TEE_SGX_QUOTE_PATH").map(std::path::PathBuf::from),
        allow_host_sealing_key: crate::env::flag("NEO_TEE_ALLOW_HOST_SEALING_KEY", false),
        sealing_key_hex: crate::env::value("NEO_TEE_SGX_SEALING_KEY_HEX"),
        sealing_key_path: crate::env::value("NEO_TEE_SGX_SEALING_KEY_PATH")
            .map(std::path::PathBuf::from),
        qv_lib_path: crate::env::value("NEO_TEE_SGX_QV_LIB_PATH"),
        allow_non_terminal_qv: crate::env::flag("NEO_TEE_SGX_ALLOW_NON_TERMINAL_QV", false),
        allow_expired_collateral: crate::env::flag("NEO_TEE_SGX_ALLOW_EXPIRED_COLLATERAL", false),
        quote_service_enabled: crate::env::flag("NEO_TEE_SGX_QUOTE_SERVICE", false),
        quote_timeout_ms: crate::env::parse("NEO_TEE_SGX_QUOTE_TIMEOUT_MS"),
        quote_poll_ms: crate::env::parse("NEO_TEE_SGX_QUOTE_POLL_MS"),
    });
}

#[cfg(test)]
mod sentinel_decode_tests {
    #[cfg(feature = "ai-diagnostics")]
    use super::verify_audit_log_file;
    use super::{decode_signed_le_u32, inspect_wallet_offline};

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
            super::rebuild_mpt_for_store(&pruned_store, Some(7), false).expect("rebuild pruned");
        assert_eq!(root_pruned.index, 7);
        assert_eq!(stats_pruned.leaf_count, 1);
        assert!(stats_pruned.nodes_written >= 1);

        let full_store = make_store();
        let (root_full, stats_full) =
            super::rebuild_mpt_for_store(&full_store, Some(7), true).expect("rebuild full");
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
            super::prune_storage_history_with_static_cfg(path_str, 5, static_cfg)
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
