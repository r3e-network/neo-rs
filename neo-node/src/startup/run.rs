//! Main node startup orchestration.

use super::anchor_store::restore_anchors_into_system;
use super::ban_list_store::restore_ban_list;
use super::cli::{
    apply_deployment_overrides, apply_import_memtable_default, apply_rpc_secret_files,
    detect_plaintext_cli_secret_flags,
};
use super::config::{
    build_feature_summary, check_storage_access, check_storage_genesis, check_storage_network,
    select_store_provider_with_profile, validate_node_config_with_wallet,
};
use super::health_metrics::{spawn_metrics_pump, start_health_endpoints};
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
use crate::config::{NodeConfig, NodeRole};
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

pub(crate) async fn run(mut cli: NodeCli) -> Result<StartupOutcome> {
    if handle_offline_cli_commands(&cli).await? {
        return Ok(StartupOutcome::CleanExit);
    }

    let mut node_config = NodeConfig::load_deployment_with_profile(
        cli.network.as_deref(),
        cli.config.as_deref(),
        cli.role,
        cli.network_magic,
        |text| {
            #[cfg(not(feature = "admin"))]
            let _ = text;
            #[cfg(feature = "admin")]
            if cli.web {
                cli.startup_profile_revision =
                    Some(neo_rpc_server::admin::config_api::profile_revision(text));
            }
        },
    )?;
    apply_deployment_overrides(&mut cli, &mut node_config)?;
    cli.check_autoupgrade_role(node_config.role)?;
    let checking_upgrade = cli.autoupgrade && cli.check_config;
    if cli.devnet_member {
        crate::ops::devnet::validate_member(&cli, &node_config)?;
    }
    if cli.show_role && (cli.check_config || cli.check_all || cli.check_storage) {
        bail!(
            "--show-role is a preview. Use --check-config separately to validate credentials and settings"
        );
    }
    if node_config.role == Some(NodeRole::NeoFs) {
        crate::ops::neofs_node::run(&cli, &node_config).await?;
        return Ok(StartupOutcome::CleanExit);
    }
    if cli.show_role {
        println!(
            "{}",
            serde_json::to_string_pretty(&node_config.role_preview())?
        );
        return Ok(StartupOutcome::CleanExit);
    }
    // The parent strips --supervise before launching its child. Reject fixed
    // inputs before opening the live store, but leave one-shot imports and
    // configuration probes on their normal paths.
    let supervised_child = crate::env::is_set(crate::ops::supervisor::SUPERVISED_CHILD_ENV);
    if supervised_child
        && !cli.import_only
        && !cli.check_config
        && !cli.check_all
        && !cli.check_storage
    {
        super::cli::validate_service_bootstrap(&cli, &node_config, std::path::Path::new(""))?;
    } else {
        super::cli::validate_indexed_bootstrap(&cli, &node_config, std::path::Path::new(""))?;
    }
    // Reject incompatible package storage before opening logs, reading wallet
    // material or starting any service, including during --check-config.
    bootstrap::validate_acc_storage(&cli, node_config.storage_backend())?;
    if cli.import_acc.is_some() || cli.fast_sync {
        crate::sync::import_acc::import_stop_height_from_env()?;
    }
    let live_stop_height =
        parse_live_stop_height(std::env::var("NEO_LIVE_STOP_HEIGHT").ok().as_deref())
            .map_err(anyhow::Error::msg)?;
    configure_library_runtime_flags();
    apply_rpc_secret_files(&cli, &mut node_config)?;

    // Preflight must not rotate a live log or populate a fresh storage path.
    // The upgrade probe also reserves stdout for its compatibility report.
    let _log_guard = if checking_upgrade {
        None
    } else if cli.check_config || cli.check_all || cli.check_storage {
        let mut preview = node_config.logging.clone();
        preview.file_enabled = false;
        crate::ops::logging::init_tracing(&preview, false)?.guard
    } else {
        crate::ops::logging::init_tracing(&node_config.logging, cli.daemon)?.guard
    };
    if let Some(role) = node_config.role {
        info!(target: "neo", %role, services = %node_config.role_preview(), "resolved deployment profile");
    }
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
    let services = validate_node_config_with_wallet(
        &node_config,
        storage_path.as_deref(),
        backend_name.as_deref(),
        &protocol_settings,
        cli.rpc_hardened || cli.rpc_exchange,
        has_cli_wallet,
        Some(&cli),
    )?;
    if cli.check_config || cli.check_all {
        super::services::preflight_rpc_tls(&node_config, &protocol_settings).await?;
    }
    let mut state_service_settings = services.state_service;
    // Council reads no startup password. Retain the exact locked NEP-6
    // session checked here across bootstrap and manual signer registration.
    let council_wallet = if node_config.role == Some(NodeRole::Council)
        && let Some(path) = super::services::council_wallet_path(&cli, &node_config)?
    {
        let wallet = neo_wallets::Nep6Wallet::open_locked(
            path.to_str().context("council wallet path must be UTF-8")?,
            Arc::new(protocol_settings.clone()),
        )
        .map_err(|_| anyhow::anyhow!("cannot read the configured council NEP-6 wallet"))?;
        Some(Arc::new(wallet))
    } else {
        None
    };

    if matches!(
        node_config.role,
        Some(
            NodeRole::Candidate | NodeRole::Consensus | NodeRole::Oracle | NodeRole::StateValidator
        )
    ) && let Some((path, _password)) =
        super::services::resolve_wallet_config(&cli, &node_config)?
        && !path.is_file()
    {
        bail!("wallet file not found: {}", path.display());
    }

    #[cfg(feature = "admin")]
    let admin_setup = crate::admin::prepare_admin(&cli, &node_config, storage_path.as_deref())?;
    #[cfg(all(feature = "mcp", feature = "admin"))]
    let agent_access = crate::admin::prepare_agent_access(
        &cli,
        &node_config,
        storage_path.as_deref(),
        admin_setup.as_ref(),
    )?;
    if !checking_upgrade
        && handle_early_cli_checks(
            &cli,
            &node_config,
            backend_name.as_deref(),
            storage_path.as_deref(),
            read_only_storage,
            &protocol_settings,
        )?
    {
        return Ok(StartupOutcome::CleanExit);
    }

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

    // This also covers automatic downloads selected by the resolved profile.
    if fast_sync_requested && !cli.fast_sync {
        crate::sync::import_acc::import_stop_height_from_env()?;
    }
    let importing_ncsp = super::cli::local_ncsp_import(&cli, std::path::Path::new(""));
    let effective_fast_sync_url = crate::sync::fast_sync::effective_fast_sync_url(
        &node_config.fast_sync,
        protocol_settings.network,
    );
    if cli.autoupgrade {
        super::cli::check_restartable_bootstrap(
            importing_ncsp,
            super::cli::explicit_fast_sync(&cli, &node_config).then_some(effective_fast_sync_url),
            node_config.fast_sync.trust_indexes,
        )?;
    }
    // The same bootstrap and storage constraints apply to the installed node
    // and a probed replacement. The latter must never open the live store.
    if checking_upgrade {
        let dir = crate::ops::upgrade::resolve_upgrade_dir(cli.upgrade_dir.as_deref(), None);
        crate::ops::upgrade::automatic::validate_directory(&dir)?;
        crate::ops::upgrade::automatic::print_compatibility()?;
        return Ok(StartupOutcome::CleanExit);
    }
    log_startup_banner(
        &protocol_settings,
        &node_config,
        storage_path.as_deref(),
        backend_name.as_deref(),
    );

    let bootstrap_requested = fast_sync_requested
        || neofs_sync_requested
        || cli.import_acc.is_some()
        || cli.import_ncsp.is_some();
    let storage = prepare_storage_provider(
        backend_name.as_deref(),
        storage_path.as_deref(),
        storage_config,
        &protocol_settings,
        read_only_storage,
        bootstrap_requested,
    )?;

    // Preserve the operator's explicit StateService config so auto-enabling a
    // temporary verifier for `.ncsp` import never advertises StateService RPCs
    // on a default normal node.
    let configured_state_service_settings = state_service_settings.clone();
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
    // A trusted index source is always NCSP, even behind a custom URL whose
    // suffix would normally select a different package format.
    let state_verifier_is_temporary = state_service_settings.is_none()
        && (importing_ncsp
            || fast_sync_targets_ncsp
            || (fast_sync_requested && node_config.fast_sync.trust_indexes));
    if state_verifier_is_temporary {
        state_service_settings = Some(bootstrap::temporary_state_service(
            storage_path.as_deref(),
            protocol_settings.network,
        ));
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
    let diagnostics_config = services.diagnostics;
    #[cfg(feature = "ai-diagnostics")]
    if cli.autopilot {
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

    // A memory backend can inherit a profile's storage path. Its history and
    // restart markers must have the same lifetime as the in-memory ledger.
    let persistent_storage_dir = storage_path
        .as_deref()
        .filter(|_| storage.provider.is_some())
        .map(std::path::PathBuf::from);
    // Mere presence of an unfinished import never opts a normal boot in to
    // recovery. An explicitly selected package or fast-sync source is required.
    let ncsp_import = importing_ncsp
        || (fast_sync_requested && super::cli::explicit_fast_sync(&cli, &node_config));
    let system = initialize_neo_system(
        &node_config,
        ncsp_import,
        &protocol_settings,
        storage,
        storage_path.clone(),
        state_service_settings.clone(),
    )?;

    let recovering = ncsp_import && crate::sync::ncsp::has_incomplete_ncsp_import(&system.store());
    if !recovering
        && !importing_ncsp
        && !state_verifier_is_temporary
        && let Some(handlers) = system.state_commit_handlers()
        && !handlers.is_full_state()
        && let Some(storage_dir) = persistent_storage_dir.as_deref()
    {
        let history_dir = storage_dir.join("history");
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

    if !recovering
        && (cli.state_root_async || bootstrap_requested)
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
    // Repair recoverable JSONL tails BEFORE AiAgentRuntime, OracleService, or
    // DeferredRelayService open those files.
    let pre_repaired_files = persistent_storage_dir.as_deref().and_then(|dir| {
        crate::ops::crash_recovery::has_recovery_trigger(dir)
            .then(|| crate::ops::doctor::repair_recoverable_jsonl_tails(dir))
    });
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

    #[cfg(feature = "tee")]
    let tee_runtime = maybe_enable_tee_runtime(&cli, &node_config, &protocol_settings, &system)
        .context("failed to initialize TEE runtime")?;
    #[cfg(not(feature = "tee"))]
    if node_config.privacy.as_ref().is_some_and(|p| p.enabled) {
        anyhow::bail!(
            "privacy mode requested, but this neo-node binary was built without `--features tee`"
        );
    }

    let indexes = maintenance::attach_index_services(&node_config, &system)?;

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

    // Publish observations only after acquiring the ledger writer. One-shot
    // maintenance commands must not replace the last sync or open any port.
    use crate::sync::progress::{Phase, SyncKind, SyncProgress};
    let sync_progress = SyncProgress::node(protocol_settings.network);
    system.add_service::<SyncProgress, _>(sync_progress.clone())?;
    let monitor_bootstrap = bootstrap_requested && !maintenance::offline_maintenance(&cli);
    let attempt = sync_progress.attempt();
    let heartbeat = monitor_bootstrap.then(|| {
        sync_progress.attach_directory(persistent_storage_dir.as_deref());
        let kind = if neofs_sync_requested {
            SyncKind::Neofs
        } else if cli.import_acc.is_some() && !importing_ncsp {
            SyncKind::Acc
        } else {
            SyncKind::FastSync
        };
        sync_progress.begin(kind, Phase::Resolving);
        sync_progress.heartbeat()
    });
    #[cfg(feature = "admin")]
    let (admin_setup, bootstrap_web) = match admin_setup {
        Some(setup) if monitor_bootstrap && !cli.import_only => {
            let web = setup.bind().await.context("could not start --web")?;
            (
                None,
                Some(web.monitor(
                    sync_progress.clone(),
                    protocol_settings.network,
                    node_config.role,
                )),
            )
        }
        other => (other, None),
    };

    if initialize_chain_and_run_maintenance(
        &cli,
        &node_config,
        importing_ncsp || fast_sync_requested,
        &system,
        storage_path.as_deref(),
        indexes.logs.as_deref(),
        dbft_settings.as_ref(),
    )
    .await?
    {
        attempt.complete();
        return Ok(StartupOutcome::CleanExit);
    }

    crate::ops::memory_guard::spawn_memory_pressure_monitor(&background_tasks, rss_budget_bytes);

    run_pre_p2p_bootstrap_syncs(
        &system,
        &node_config,
        cli.import_only,
        storage_path.as_deref(),
        fast_sync_requested,
        neofs_sync_requested,
        state_verifier_is_temporary,
    )
    .await?;

    if crate::sync::ncsp::has_incomplete_ncsp_import(&system.store()) {
        anyhow::bail!(
            "storage still contains an incomplete NCSP import after bootstrap; \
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
        attempt.complete();
        return Ok(StartupOutcome::CleanExit);
    }

    // An import can replace the ledger or append new receipts. Check the
    // resulting tip before exposing these stores to live consumers.
    if bootstrap_requested {
        crate::keystore::watermark_reconcile::check_required_indexes(&system, node_config.role)?;
    }

    drop(heartbeat);
    attempt.complete();
    if !monitor_bootstrap {
        sync_progress.attach_directory(persistent_storage_dir.as_deref());
    }
    sync_progress.peers(
        system.current_block_index(),
        system.context().observed_header_height(),
        0,
        None,
    );

    let peer_session = sync_progress.attempt();

    // Reserve the remaining listeners before creating RUNNING.lock or
    // starting signing roles. Operational routes still wait for their sources.
    let probes = crate::ops::listeners::reserve_health(&cli, &node_config).await?;
    let explorer_task = if let Some(port) = cli.explorer_listener() {
        use crate::ops::explorer;
        Some(
            explorer::bind(
                port,
                explorer::Source::Node(Arc::clone(&system)),
                background_tasks.cancellation_token(),
            )
            .await
            .context("could not start --explorer")?,
        )
    } else {
        None
    };
    #[cfg(feature = "admin")]
    let admin_setup = if let Some(web) = bootstrap_web {
        Some(web.finish().await?)
    } else if let Some(setup) = admin_setup {
        Some(setup.bind().await.context("could not start --web")?)
    } else {
        None
    };

    #[cfg(all(feature = "mcp", feature = "admin"))]
    let agent_listener =
        if let (Some(addr), Some(mut access)) = (cli.agent_listener(), agent_access) {
            if let Some(web) = &admin_setup {
                web.share_agent_policy(&mut access);
            }
            let socket = tokio::net::TcpListener::bind(addr)
                .await
                .context("could not start --agent")?;
            Some((socket, access))
        } else {
            None
        };

    // Observe live block execution without changing the VM budget. Offline
    // imports and standalone library users pay no tracking cost by default.
    let observe_vm = probes.iter().any(|endpoint| endpoint.listener.is_some())
        || matches!(
            node_config.role,
            Some(NodeRole::Consensus | NodeRole::Candidate | NodeRole::Exchange)
        );
    #[cfg(feature = "admin")]
    let observe_vm = observe_vm || admin_setup.is_some();
    #[cfg(all(feature = "mcp", feature = "admin"))]
    let observe_vm = observe_vm || agent_listener.is_some();
    if observe_vm {
        system.execution_stats().enable_block_vm_monitor();
    }

    let oracle_service = maybe_enable_oracle_service(&node_config, &protocol_settings, &system)
        .context("failed to initialise OracleService")?;

    if node_config.rpc.enable_deferred_relay.unwrap_or(false)
        && let Some(path) = persistent_storage_dir.as_deref()
    {
        let escrow_path = path.join("deferred_relay.jsonl");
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
        crate::ops::crash_recovery::reconcile_previous_boot_with_repairs(
            dir,
            backend,
            &system,
            pre_repaired_files,
        )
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

    let mut rpc_server = None;
    let mut systemd_watchdog = None;
    let startup_result = async {
        // After every bootstrap above: the snapshot is verified against the chain
        // the node starts with, and before the network can fill the pool.
        restore_mempool(&node_config, &system);
        // Before the network can connect: a banned address stays banned and prior
        // subnet-diverse anchor peers seed outbound dials before public DNS seeds.
        restore_ban_list(&node_config, &system);
        if !cli.devnet_member {
            restore_anchors_into_system(&node_config, &system);
        }

        let channels_config = build_channels_config(&node_config);
        system
            .start_node(channels_config)
            .map_err(|e| anyhow::anyhow!(e.to_string()))
            .context("failed to start P2P subsystem")?;
        if cli.devnet_member {
            crate::ops::devnet::maintain_topology(&background_tasks, &system, &node_config)?;
        }

        #[cfg(feature = "admin")]
        let webhook_configured = services.rpc_events.webhook_configured();
        rpc_server = start_rpc_server_if_enabled(
            &background_tasks,
            &node_config,
            system.clone(),
            protocol_settings.network,
            rpc_plugin_config_json,
            configured_state_service_settings.is_some(),
            services.rpc_events,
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
            tasks: &background_tasks,
            cli: &cli,
            node_config: &node_config,
            protocol_settings: &protocol_settings,
            rpc_server: &rpc_server,
            system: &system,
            oracle_service: &oracle_service,
            state_service_auto_verify,
            state_service_settings: &configured_state_service_settings,
            dbft_settings: &dbft_settings,
            council_wallet,
            #[cfg(feature = "tee")]
            tee_runtime: tee_runtime.as_ref(),
        })
        .await?;

        let rebroadcast = super::rebroadcast::LocalRebroadcast::from_config(
            &node_config,
            #[cfg(all(feature = "mcp", feature = "admin"))]
            &background_tasks,
        );
        let health_state = Arc::new(RwLock::new(crate::ops::health::HealthState {
            execution_stats: Arc::downgrade(&system.execution_stats()),
            #[cfg(all(feature = "mcp", feature = "admin"))]
            local_rebroadcast: rebroadcast.clone(),
            role: crate::ops::role::RoleMonitor::install(&system, &node_config)?,
            devnet_member: cli.devnet_member,
            ..Default::default()
        }));
        if let Some(task) = explorer_task {
            background_tasks.spawn("block-explorer", task);
        }
        let sidecar = if let Some(bind_addr) = cli.state_sync_sidecar_listener()? {
            Some(
                crate::sync::state_sync_sidecar::spawn_sidecar_server(
                    bind_addr,
                    system.store(),
                    &background_tasks,
                )
                .await?,
            )
        } else {
            None
        };
        #[cfg(not(feature = "admin"))]
        let _ = sidecar;
        spawn_metrics_pump(
            &background_tasks,
            system.clone(),
            storage_path.clone(),
            health_state.clone(),
            Some(Arc::clone(&crash_height_atomic)),
            Some(Arc::clone(&crash_fatal_flag)),
        );
        if let Some(worker) = rebroadcast {
            worker.start(&background_tasks, system.clone());
        }

        #[cfg(feature = "admin")]
        let integrations = crate::ops::integrations::Integrations::new(
            &cli,
            &node_config,
            rpc_server.as_ref().map(|r| r.read()).as_deref(),
            webhook_configured,
            &probes,
            sidecar,
        );
        start_health_endpoints(
            probes,
            &background_tasks,
            &cli,
            &node_config,
            health_state.clone(),
        );

        // Construct one pool only if a local management transport was requested.
        // Web and MCP must compete for the same simulation slot and use the
        // running RPC budget, even when they have separate credentials.
        #[cfg(feature = "admin")]
        let rpc_max_gas_invoke = rpc_server
            .as_ref()
            .map(|rpc| rpc.read().settings().max_gas_invoke);
        #[cfg(feature = "admin")]
        let operator_pool = std::sync::LazyLock::new(|| {
            let pool = neo_rpc_server::admin::AdminMempool::new(system.clone(), None);
            match &rpc_server {
                Some(rpc) => pool.with_rpc_policy(rpc.read().settings()),
                None => pool,
            }
        });

        #[cfg(all(feature = "mcp", feature = "admin"))]
        if let Some((listener, access)) = agent_listener {
            let service = crate::ops::agent::Server::new(
                access,
                operator_pool.clone(),
                health_state.clone(),
                rpc_server.clone(),
                &cli,
                &node_config,
                dbft_settings.is_some(),
                integrations.clone(),
            );
            background_tasks.spawn(
                "local-agent",
                crate::ops::agent::serve(service, listener, background_tasks.cancellation_token()),
            );
        }

        // The web admin console starts only with an explicit --web. The facts
        // struct carries feature-gated startup state the adapter cannot observe.
        #[cfg(feature = "admin")]
        if let Some(admin_setup) = admin_setup {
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
            crate::admin::start_admin_console(
                &background_tasks,
                admin_setup,
                integrations.web(health_state.clone(), &cli, rpc_server.is_some()),
                &cli,
                &node_config,
                &protocol_settings,
                operator_pool.clone(),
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
                    wallet_pinned: has_cli_wallet,
                    signer_backend_label,
                    signer_security_level,
                    oracle_enabled: oracle_service.is_some(),
                    state_service_enabled: configured_state_service_settings.is_some(),
                    state_signing: state_service_auto_verify,
                    transaction_signing: cli.admin_signing
                        || (rpc_server.is_some() && !super::cli::rpc_wallet_disabled(&cli)),
                    consensus_enabled: dbft_settings.is_some(),
                    rpc_live: rpc_server.is_some(),
                    rpc_max_gas_invoke,
                    signer_live: signing.signer_runtime.is_some(),
                    #[cfg(feature = "ai-diagnostics")]
                    ai_agent_enabled: diagnostics_config.enabled,
                    #[cfg(not(feature = "ai-diagnostics"))]
                    ai_agent_enabled: false,
                },
            )?;
        }

        #[cfg(feature = "admin")]
        drop(operator_pool);
        super::signal::notify_systemd("READY=1");
        systemd_watchdog = super::signal::spawn_systemd_watchdog(&background_tasks);
        Ok(health_state)
    }
    .await;

    let health_state = match startup_result {
        Ok(health_state) => health_state,
        Err(err) => {
            roles::cleanup_failed_startup(roles::ShutdownPlan {
                persist_state: false,
                devnet_member: cli.devnet_member,
                node_config: &node_config,
                storage_dir: persistent_storage_dir.as_deref(),
                system,
                background_tasks,
                rpc_server,
                application_logs_service: indexes.logs.as_deref(),
                tokens_tracker_service: indexes.tokens.as_deref(),
                oracle_service: oracle_service.as_ref(),
                systemd_watchdog,
                #[cfg(feature = "tee")]
                tee_runtime: tee_runtime.as_ref(),
            })
            .await;
            return Err(err);
        }
    };
    info!(target: "neo", "node running, press Ctrl+C to stop");

    let upgrade_watch_dir = supervised_child
        .then(|| crate::ops::upgrade::resolve_upgrade_dir(cli.upgrade_dir.as_deref(), None));

    let outcome = wait_and_shutdown(ShutdownContext {
        devnet_member: cli.devnet_member,
        stop_on_eof: cli.stop_on_eof,
        live_stop_height,
        shutdown_drain_secs: cli.shutdown_drain_secs,
        upgrade_watch_dir,
        autoupgrade: cli.autoupgrade,
        stagger_upgrades: roles::stagger_upgrades(
            node_config.role,
            dbft_settings.as_ref(),
            oracle_service.is_some(),
            state_service_auto_verify,
        ),
        node_config: &node_config,
        storage_dir: persistent_storage_dir.as_deref(),
        // Retain the storage writer until the final progress sample is published.
        system: Arc::clone(&system),
        background_tasks,
        rpc_server,
        health_state: Some(health_state),
        application_logs_service: indexes.logs.as_deref(),
        tokens_tracker_service: indexes.tokens.as_deref(),
        oracle_service: oracle_service.as_ref(),
        systemd_watchdog,
        #[cfg(feature = "tee")]
        tee_runtime: tee_runtime.as_ref(),
    })
    .await?;
    peer_session.stopped(system.current_block_index());
    Ok(outcome)
}

mod bootstrap;
mod early_checks;
mod maintenance;
mod offline;
mod offline_commands;
mod runtime_flags;
mod stage;
pub(crate) use crate::sync::ncsp::signing_command::run_ncsp_signing_command;
pub(crate) use bootstrap::validate_chain_state;
use bootstrap::{
    initialize_neo_system, log_startup_banner, prepare_storage_provider,
    resolve_bootstrap_sync_modes,
};
use early_checks::handle_early_cli_checks;
use maintenance::{initialize_chain_and_run_maintenance, run_pre_p2p_bootstrap_syncs};
use offline_commands::handle_offline_cli_commands;
use runtime_flags::configure_library_runtime_flags;
pub(crate) use stage::run as stage_ncsp;

#[cfg(test)]
mod sentinel_decode_tests {
    #[cfg(feature = "sqlite-wallet")]
    use super::offline::inspect_wallet_offline;
    #[cfg(feature = "mdbx")]
    use super::offline::prune_storage_history_with_static_cfg;
    #[cfg(feature = "ai-diagnostics")]
    use super::offline::verify_audit_log_file;
    use super::offline::{decode_signed_le_u32, rebuild_mpt_for_store};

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

    #[cfg(feature = "ai-diagnostics")]
    #[tokio::test]
    async fn verify_audit_log_file_handles_rotated_and_tampered_logs() {
        use neo_probe::ai_agent::AuditLog;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("rotated-audit.jsonl");
        let opts = neo_probe::ai_agent::FileAuditLogOptions {
            rotate_max_bytes: u64::MAX,
            rotate_max_events: 3,
            generations: 2,
            memory_window: 50,
        };
        let log = neo_probe::ai_agent::FileAuditLog::open_with_options(&path, opts).expect("open");
        for i in 0..8u64 {
            log.append(neo_probe::ai_agent::AuditInput {
                timestamp_unix_ms: i + 1,
                kind: neo_probe::ai_agent::AuditEventKind::DetectionCompleted,
                observed_height: 1,
                evidence_refs: vec!["det".to_owned()],
                evidence_hashes: vec!["aa".repeat(32)],
                action: None,
                target_hash: None,
                rule_version: None,
                outcome_code: format!("ev-{i}"),
            })
            .await
            .expect("append");
        }
        drop(log);
        let gen1 = dir.path().join("rotated-audit.jsonl.1");
        assert!(gen1.exists());
        assert!(verify_audit_log_file(&path).expect("verify rotated") >= 3);

        let tampered = std::fs::read_to_string(&gen1)
            .expect("read gen1")
            .replace("ev-", "bad-");
        std::fs::write(&gen1, tampered).expect("write tampered gen1");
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

    #[cfg(feature = "mdbx")]
    #[test]
    fn writer_lock_blocks_offline_checks() {
        use super::handle_early_cli_checks;
        use crate::cli::NodeCli;
        use crate::config::NodeConfig;
        use clap::Parser;
        use neo_protocol::ProtocolSettings;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().to_str().expect("utf8 path");
        let owner = crate::startup::writers::StorageWriters::default();
        owner.acquire(dir.path(), "ledger").expect("acquire lock");
        let cfg = NodeConfig::default();
        let settings = ProtocolSettings::default();

        let zero = neo_primitives::UInt256::zero().to_string();

        let mut rebuild_cli =
            NodeCli::parse_from(["neo-node", "db", "rebuild-mpt", "--storage", path]);
        rebuild_cli.normalize_subcommand();
        let err = handle_early_cli_checks(
            &rebuild_cli,
            &cfg,
            Some("mdbx"),
            Some(path),
            false,
            &settings,
        )
        .unwrap_err();
        assert!(err.to_string().contains("already in use"), "{err:#}");

        let mut prune_cli = NodeCli::parse_from([
            "neo-node",
            "db",
            "prune-history",
            "--storage",
            path,
            "--keep-from-height",
            "1",
        ]);
        prune_cli.normalize_subcommand();
        let err2 =
            handle_early_cli_checks(&prune_cli, &cfg, Some("mdbx"), Some(path), false, &settings)
                .unwrap_err();
        assert!(err2.to_string().contains("already in use"), "{err2:#}");

        let mut import_cli = NodeCli::parse_from([
            "neo-node",
            "snapshot",
            "import",
            "--input",
            path,
            "--storage",
            path,
            "--network-magic",
            "894710606",
            "--root-index",
            "0",
            "--root",
            &zero,
        ]);
        import_cli.normalize_subcommand();
        let err3 = handle_early_cli_checks(
            &import_cli,
            &cfg,
            Some("mdbx"),
            Some(path),
            false,
            &settings,
        )
        .unwrap_err();
        assert!(err3.to_string().contains("already in use"), "{err3:#}");

        let mut snap_cli = NodeCli::parse_from(["neo-node"]);
        snap_cli.snap_sync_peer = Some("127.0.0.1:9999".to_owned());
        snap_cli.snap_sync_root = Some(zero);
        let err4 =
            handle_early_cli_checks(&snap_cli, &cfg, Some("mdbx"), Some(path), false, &settings)
                .unwrap_err();
        assert!(err4.to_string().contains("already in use"), "{err4:#}");

        let doctor_cli = NodeCli::parse_from(["neo-node", "--doctor", "--doctor-repair"]);
        let err5 = handle_early_cli_checks(
            &doctor_cli,
            &cfg,
            Some("mdbx"),
            Some(path),
            false,
            &settings,
        )
        .unwrap_err();
        assert!(err5.to_string().contains("already in use"), "{err5:#}");
        let err6 =
            handle_early_cli_checks(&doctor_cli, &cfg, Some("mdbx"), Some(path), true, &settings)
                .unwrap_err();
        assert!(err6.to_string().contains("read-only"), "{err6:#}");
    }
}
