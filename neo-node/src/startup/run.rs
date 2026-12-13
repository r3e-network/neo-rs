//! Main node startup orchestration.

use super::ban_list_store::restore_ban_list;
use super::cli::{apply_cli_overrides, apply_import_memtable_default};
use super::config::{
    build_feature_summary, build_state_service_settings, check_storage_access,
    check_storage_genesis, check_storage_network, select_store_provider_with_profile,
    validate_node_config_with_wallet,
};
use super::logging::{spawn_metrics_pump, start_health_endpoint_if_enabled};
use super::mempool_store::restore_mempool;
use super::reference_roots::configure_live_reference_roots;
#[cfg(feature = "tee")]
use super::services::maybe_enable_tee_runtime;
use super::services::{
    apply_mempool_policy, build_channels_config, maybe_enable_application_logs,
    maybe_enable_oracle_service, maybe_enable_tokens_tracker, start_rpc_server_if_enabled,
    validate_contract_management_integrity,
};
use super::signal::parse_live_stop_height;
use super::tasks::BackgroundTasks;
use crate::ai_agent::AiAgentRuntime;
use crate::ai_agent_host::runtime_host;
use crate::cli::NodeCli;
use crate::config::NodeConfig;
use anyhow::{Context, Result, bail};
use neo_protocol::ProtocolSettings;
use neo_rpc::application_logs::ApplicationLogsService;
use neo_state_service::StateServiceSettings;
use neo_storage::persistence::StoreProvider;
use neo_storage::persistence::storage::StorageConfig;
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
mod migration;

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
    // Handle migration if requested
    if cli.migrate_from.is_some() {
        return migration::run_migration(&cli).await;
    }

    let live_stop_height =
        parse_live_stop_height(std::env::var("NEO_LIVE_STOP_HEIGHT").ok().as_deref())
            .map_err(anyhow::Error::msg)?;
    let mut node_config = NodeConfig::load(&cli.config)?;
    apply_cli_overrides(&cli, &mut node_config);

    let logging_handles = crate::logging::init_tracing(
        &node_config.logging,
        node_config.telemetry.as_ref(),
        cli.daemon,
    )?;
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
    // Better Stack forwarding health; handed to the admin console adapter
    // when it starts.
    let _betterstack_status = logging_handles.betterstack;

    // The RocksDB options are fixed once the store opens, so the import memtable
    // default has to be in place before `storage_config` is built.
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
        fast_sync_requested || neofs_sync_requested,
    )?;

    let state_service_settings =
        build_state_service_settings(&node_config, storage_path.as_deref(), &protocol_settings)?;
    // Save auto_verify flag before moving state_service_settings
    let state_service_auto_verify = state_service_settings
        .as_ref()
        .is_some_and(|s| s.auto_verify);
    let dbft_settings = node_config.dbft_settings(&protocol_settings)?;

    let rpc_plugin_config_path = node_config
        .write_rpc_server_plugin_config(&protocol_settings)?
        .map(|path| path.to_string_lossy().to_string());
    if let Some(path) = rpc_plugin_config_path.as_deref() {
        info!(target: "neo", path, "rpc server configuration emitted");
    }

    let system = initialize_neo_system(
        &node_config,
        &protocol_settings,
        store_provider,
        storage_path.clone(),
        state_service_settings.clone(),
    )?;

    // Every startup service task joins this registry so the node shuts them
    // down cooperatively; it has to exist before the first service starts.
    let background_tasks = BackgroundTasks::new();

    let diagnostics_config = node_config.diagnostics.clone().unwrap_or_default();
    let ai_agent_runtime = Arc::new(
        AiAgentRuntime::new_with_host(
            &diagnostics_config,
            runtime_host(system.clone(), background_tasks.clone()),
        )
        .context("failed to initialize AI diagnostics runtime")?,
    );
    ai_agent_runtime
        .configure_mempool(&diagnostics_config)
        .context("failed to configure diagnostics quarantine")?;

    #[cfg(feature = "tee")]
    let tee_runtime = maybe_enable_tee_runtime(&cli, &node_config, &protocol_settings, &system)
        .context("failed to initialize TEE runtime")?;

    // Like neo-cli, imported blocks pass through the plugins, so ApplicationLogs and
    // TokensTracker must be registered before the .acc import starts.
    let application_logs_service =
        maybe_enable_application_logs(&node_config, &protocol_settings, &system)
            .context("failed to initialise ApplicationLogs")?;

    let tokens_tracker_service =
        maybe_enable_tokens_tracker(&node_config, &protocol_settings, &system)
            .context("failed to initialise TokensTracker")?;

    system
        .persist_genesis_if_absent()
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .context("failed to persist genesis block")?;
    if let Some(logs) = application_logs_service.as_ref() {
        logs.flush();
    }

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

    run_pre_p2p_bootstrap_syncs(
        &system,
        &node_config,
        protocol_settings.network,
        storage_path.as_deref(),
        fast_sync_requested,
        neofs_sync_requested,
    )
    .await?;

    let oracle_service = maybe_enable_oracle_service(&node_config, &protocol_settings, &system)
        .context("failed to initialise OracleService")?;

    // After every bootstrap above: the snapshot is verified against the chain
    // the node starts with, and before the network can fill the pool.
    restore_mempool(&node_config, &system);
    // Before the network can connect: a banned address stays banned.
    restore_ban_list(&node_config, &system);

    let channels_config = build_channels_config(&node_config);
    system
        .start_node(channels_config)
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .context("failed to start P2P subsystem")?;

    let rpc_server = start_rpc_server_if_enabled(
        &node_config,
        system.clone(),
        protocol_settings.network,
        rpc_plugin_config_path.as_deref(),
    )
    .await
    .context("failed to start RPC server")?;

    #[cfg_attr(not(feature = "admin"), allow(unused_variables))]
    let signing = initialize_signing_and_roles(RoleInitContext {
        cli: &cli,
        node_config: &node_config,
        protocol_settings: &protocol_settings,
        rpc_server: &rpc_server,
        system: &system,
        oracle_service: &oracle_service,
        state_service_auto_verify,
        state_service_settings: &state_service_settings,
        dbft_settings: &dbft_settings,
        #[cfg(feature = "tee")]
        tee_runtime: tee_runtime.as_ref(),
    })
    .await?;

    let health_state = Arc::new(RwLock::new(crate::health::HealthState::default()));
    start_health_endpoint_if_enabled(&background_tasks, &cli, &node_config, health_state.clone());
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
        let tee_hardware_attested = tee_runtime
            .as_ref()
            .is_some_and(|runtime| runtime.hardware_attested());
        #[cfg(not(feature = "tee"))]
        let tee_hardware_attested = false;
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
            ai_agent_runtime.clone(),
            _betterstack_status.clone(),
            crate::admin::AdminNodeFacts {
                tee_runtime_active,
                tee_hardware_attested,
                tee_wallet_enabled: signing.tee_wallet_enabled,
                hsm_wallet_enabled: signing.hsm_wallet_enabled,
                nep6_wallet_enabled: signing.nep6_wallet_enabled,
                oracle_enabled: oracle_service.is_some(),
                state_service_enabled: state_service_auto_verify,
                consensus_enabled: dbft_settings.is_some(),
                rpc_live: rpc_server.is_some(),
                signer_live: signing.signer_runtime.is_some(),
                ai_agent_enabled: diagnostics_config.enabled,
            },
        );
    }

    info!(target: "neo", "node running, press Ctrl+C to stop");

    wait_and_shutdown(ShutdownContext {
        live_stop_height,
        node_config: &node_config,
        system,
        background_tasks,
        rpc_server,
        application_logs_service: application_logs_service.as_deref(),
        tokens_tracker_service: tokens_tracker_service.as_deref(),
        oracle_service: oracle_service.as_ref(),
        #[cfg(feature = "tee")]
        tee_runtime: tee_runtime.as_ref(),
    })
    .await
}

fn handle_early_cli_checks(
    cli: &NodeCli,
    backend_name: Option<&str>,
    storage_path: Option<&str>,
    read_only_storage: bool,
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

    // The report opens the store read-only and starts no node. Nothing below
    // may run first: a start writes to a store (network markers, the genesis
    // block, repairs) before anything is read, and a report must change nothing.
    if cli.db_stat {
        #[cfg(not(feature = "full"))]
        anyhow::bail!("--db-stat needs a build with the RocksDB provider ('full' feature)");

        #[cfg(feature = "full")]
        {
            let backend = backend_name.unwrap_or("memory");
            let Some(path) = storage_path else {
                anyhow::bail!("--db-stat requires a storage path (--storage or [storage.path])");
            };
            if !backend.eq_ignore_ascii_case("rocksdb") {
                anyhow::bail!(
                    "--db-stat requires the rocksdb storage backend (configured '{backend}')"
                );
            }
            let report = crate::store_stat::measure_read_only(path).map_err(anyhow::Error::msg)?;
            print!("{}", crate::store_stat::format_report(&report));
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
    let fast_sync_requested =
        (cli.fast_sync || node_config.fast_sync.enabled) && cli.import_acc.is_none();
    if fast_sync_requested {
        let backend = backend_name.unwrap_or("memory");
        if !backend.eq_ignore_ascii_case("rocksdb") {
            bail!("fast sync requires the rocksdb storage backend (configured '{backend}')");
        }
        if storage_path.is_none() {
            bail!("fast sync requires a storage path (--storage or [storage.path])");
        }
    }

    // NeoFS archive block sync (`--neofs-sync` or `[neofs_sync] enabled`):
    // the same pre-P2P bootstrap shape as fast sync, streaming the archive
    // container's block objects instead of an NGD data package.
    let neofs_sync_requested =
        (cli.neofs_sync || node_config.neofs_sync.enabled) && cli.import_acc.is_none();
    if neofs_sync_requested {
        let backend = backend_name.unwrap_or("memory");
        if !backend.eq_ignore_ascii_case("rocksdb") {
            bail!("NeoFS sync requires the rocksdb storage backend (configured '{backend}')");
        }
        if storage_path.is_none() {
            bail!("NeoFS sync requires a storage path (--storage or [storage.path])");
        }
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
    // Speculative prefetch is forwarded here and is inert unless
    // `[storage.prefetch] enabled = true`; with the default configuration this
    // call performs exactly the reads the node performed before the feature.
    let storage_prefetch = node_config.storage_prefetch();
    let prefetch_effective = node_config.storage_prefetch_is_effective();
    if storage_prefetch.enabled && !prefetch_effective {
        warn!(
            target: "neo",
            "[storage.prefetch] enabled but a count/limit is zero; prefetching stays inert"
        );
    }
    if prefetch_effective {
        info!(
            target: "neo",
            count = storage_prefetch.count,
            confidence_threshold = storage_prefetch.confidence_threshold,
            min_observations = storage_prefetch.min_observations,
            max_scan_keys = storage_prefetch.limits.max_scan_keys,
            max_admit_keys = storage_prefetch.limits.max_admit_keys,
            max_admit_bytes = storage_prefetch.limits.max_admit_bytes,
            "speculative storage prefetch enabled"
        );
    }
    let system = NeoSystem::new_with_state_service_deferring_genesis_and_storage_prefetch(
        protocol_settings.clone(),
        store_provider,
        storage_path,
        state_service_settings,
        storage_prefetch,
    )
    .map_err(|e| anyhow::anyhow!(e.to_string()))
    .context("failed to initialise NeoSystem")?;
    let execution_mode: ExecutionMode = node_config
        .execution
        .mode
        .parse()
        .map_err(anyhow::Error::msg)?;
    system.set_execution_mode(execution_mode);
    // Observation-only profiling: it feeds the MPT and native hook telemetry
    // families and never changes an execution or consensus result.
    system.set_execution_profiling(node_config.execution.profiling);
    // Speculative parallel execution only reorders the work; the commit order and
    // every result stay identical to the serial loop. Off unless configured.
    system.set_parallel_execution(node_config.execution.parallel_enabled);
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

    apply_mempool_policy(node_config, &system);
    Ok(system)
}

async fn handle_post_genesis_maintenance(
    cli: &NodeCli,
    system: &Arc<NeoSystem>,
    storage_path: Option<&str>,
    application_logs_service: Option<&ApplicationLogsService>,
) -> Result<bool> {
    let rewrite_vmstate = neo_primitives::env::is_set("NEO_REWRITE_PERSIST_VMSTATE");
    let rewrite_gas_exception = neo_primitives::env::is_set("NEO_REWRITE_GAS_EXCEPTION");
    if rewrite_vmstate || rewrite_gas_exception {
        if rewrite_vmstate {
            let rewritten = application_logs_service
                .map(|logs| logs.rewrite_native_persist_break_to_halt())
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
                .map(|logs| logs.rewrite_fault_exception_messages())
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

    if neo_primitives::env::is_set("NEO_EXIT_AFTER_GENESIS") {
        info!(
            target: "neo",
            "genesis persisted and NEO_EXIT_AFTER_GENESIS is set; shutting down"
        );
        shut_down(Arc::clone(system), "after genesis persist").await?;
        return Ok(true);
    }

    if let Some(backup_dir) = cli.backup_dir.as_ref() {
        let backup = crate::backup::create_backup(system, storage_path, backup_dir).map(|report| {
            info!(
                target: "neo",
                backup = %report.target.display(),
                stores = report.stores.len(),
                block_height_at_start = report.block_height_at_start,
                block_height_at_end = report.block_height_at_end,
                "storage backup written; shutting down"
            )
        });
        shut_down(Arc::clone(system), "after storage backup").await?;
        backup.map_err(anyhow::Error::msg)?;
        return Ok(true);
    }

    if let Some(import_path) = cli.import_acc.as_ref() {
        let summary = crate::import_acc::import_acc_file(system, import_path, storage_path)
            .context("failed to import blocks from .acc file")?;
        import_summary::log_acc_import_summary(&summary);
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
) -> Result<()> {
    if fast_sync_requested {
        crate::fast_sync::run_ngd_fast_sync(system, &node_config.fast_sync, network, storage_path)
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
            crate::neofs_sync::run_neofs_block_sync(system, &node_config.neofs_sync, network)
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
