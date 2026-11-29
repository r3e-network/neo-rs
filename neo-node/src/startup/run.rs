//! Main node startup orchestration.

use super::ban_list_store::{persist_ban_list, restore_ban_list};
use super::cli::{apply_cli_overrides, apply_import_memtable_default};
use super::config::{
    build_feature_summary, build_state_service_settings, check_storage_access,
    check_storage_genesis, check_storage_network, select_store_provider, validate_node_config,
};
use super::logging::{spawn_metrics_pump, start_health_endpoint_if_enabled};
use super::mempool_store::{persist_mempool, restore_mempool};
use super::reference_roots::configure_live_reference_roots;
use super::services::{
    apply_mempool_policy, build_channels_config, maybe_enable_application_logs,
    maybe_enable_dbft_consensus, maybe_enable_hsm_wallet, maybe_enable_oracle_service,
    maybe_enable_state_service_verification, maybe_enable_tokens_tracker, maybe_open_wallet,
    setup_wallet_provider, start_rpc_server_if_enabled, validate_contract_management_integrity,
};
#[cfg(feature = "tee")]
use super::services::{maybe_enable_tee_runtime, maybe_enable_tee_wallet};
use super::signal::{parse_live_stop_height, wait_for_live_stop_height, wait_for_shutdown_signal};
use super::tasks::{BackgroundTasks, DEFAULT_BACKGROUND_TASK_SHUTDOWN};
use crate::ai_agent::AiAgentRuntime;
use crate::ai_agent_host::runtime_host;
use crate::cli::NodeCli;
use crate::config::{NodeConfig, SignerProviderKind};
use crate::rpc_consensus::RpcServerConsensus;
use crate::signing_provider::{
    ActiveSignerBackend, NODE_SIGNING_TENANT, ORACLE_SIGNING_PRINCIPAL, RPC_SIGNING_PRINCIPAL,
    STATE_SIGNING_PRINCIPAL, initialize_signer_service,
};
use anyhow::{Context, Result, bail};
use neo_protocol::ProtocolSettings;
use neo_rpc::server::RpcSignerRuntime;
use neo_system::{ExecutionMode, NeoSystem};
use neo_wallets::signing::SecurityLevel;
use std::sync::Arc;
use tokio::sync::RwLock;
#[cfg(feature = "tee")]
use tracing::error;
use tracing::info;
use tracing::warn;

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
        return run_migration(&cli).await;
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

    validate_node_config(
        &node_config,
        storage_path.as_deref(),
        backend_name.as_deref(),
        &protocol_settings,
        cli.rpc_hardened,
    )?;

    if cli.check_all {
        check_storage_access(
            backend_name.as_deref(),
            storage_path.as_deref(),
            storage_config.clone(),
        )?;
        info!(target: "neo", "configuration validated; exiting due to --check-all");
        return Ok(());
    }

    if cli.check_storage {
        check_storage_access(
            backend_name.as_deref(),
            storage_path.as_deref(),
            storage_config.clone(),
        )?;
        info!(target: "neo", "storage backend validated; exiting due to --check-storage");
        return Ok(());
    }

    if cli.check_config {
        info!(target: "neo", "configuration validated; exiting due to --check-config");
        return Ok(());
    }

    // The report opens the store read-only and starts no node. Nothing below
    // may run first: a start writes to a store (network markers, the genesis
    // block, repairs) before anything is read, and a report must change nothing.
    if cli.db_stat {
        #[cfg(not(feature = "full"))]
        anyhow::bail!("--db-stat needs a build with the RocksDB provider ('full' feature)");

        #[cfg(feature = "full")]
        {
            let backend = backend_name.as_deref().unwrap_or("memory");
            let Some(path) = storage_path.as_deref() else {
                anyhow::bail!("--db-stat requires a storage path (--storage or [storage.path])");
            };
            if !backend.eq_ignore_ascii_case("rocksdb") {
                anyhow::bail!(
                    "--db-stat requires the rocksdb storage backend (configured '{backend}')"
                );
            }
            let report = crate::store_stat::measure_read_only(path).map_err(anyhow::Error::msg)?;
            print!("{}", crate::store_stat::format_report(&report));
            return Ok(());
        }
    }

    info!(
        target: "neo",
        seeds = ?protocol_settings.seed_list,
        network_magic = format_args!("0x{:08x}", protocol_settings.network),
        listen_port = node_config.p2p.listen_port,
        storage = storage_path.as_deref().unwrap_or("<none>"),
        backend = backend_name.as_deref().unwrap_or("memory"),
        "using protocol settings"
    );
    info!(
        target: "neo",
        build = %build_feature_summary(),
        "build profile"
    );

    if read_only_storage {
        bail!(
            "read-only storage mode is only supported with --check-* flags; cannot start the node in read-only mode"
        );
    }

    // NGD data-package fast sync (`--fast-sync` or `[fast_sync] enabled`):
    // an automatic fetch → verify → import bootstrap that runs before P2P
    // starts. An explicit `--import-acc` path takes precedence (the operator
    // already supplied a package). The acceleration defaults must be applied
    // before `select_store_provider` reads them below.
    let fast_sync_requested =
        (cli.fast_sync || node_config.fast_sync.enabled) && cli.import_acc.is_none();
    if fast_sync_requested {
        let backend = backend_name.as_deref().unwrap_or("memory");
        if !backend.eq_ignore_ascii_case("rocksdb") {
            bail!("fast sync requires the rocksdb storage backend (configured '{backend}')");
        }
        if storage_path.is_none() {
            bail!("fast sync requires a storage path (--storage or [storage.path])");
        }
        crate::fast_sync::apply_fast_sync_import_defaults();
    }

    // NeoFS archive block sync (`--neofs-sync` or `[neofs_sync] enabled`):
    // the same pre-P2P bootstrap shape as fast sync, streaming the archive
    // container's block objects instead of an NGD data package.
    let neofs_sync_requested =
        (cli.neofs_sync || node_config.neofs_sync.enabled) && cli.import_acc.is_none();
    if neofs_sync_requested {
        let backend = backend_name.as_deref().unwrap_or("memory");
        if !backend.eq_ignore_ascii_case("rocksdb") {
            bail!("NeoFS sync requires the rocksdb storage backend (configured '{backend}')");
        }
        if storage_path.is_none() {
            bail!("NeoFS sync requires a storage path (--storage or [storage.path])");
        }
    }

    let store_provider = select_store_provider(backend_name.as_deref(), storage_config)?;
    if let (Some(_provider), Some(path)) = (&store_provider, &storage_path) {
        // An unmarked directory receives the marker of the configured network
        // below, so the store itself has to confirm that network first.
        if !std::path::Path::new(path)
            .join(super::config::NETWORK_METADATA_FILE)
            .exists()
        {
            check_storage_genesis(path, &protocol_settings)?;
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
        let backend = backend_name.unwrap_or_else(|| "unknown".to_string());
        bail!("storage backend '{backend}' requires a data path (--storage or [storage.path])");
    }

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
        store_provider.map(Arc::from),
        storage_path.clone(),
        state_service_settings.clone(),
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

    apply_mempool_policy(&node_config, &system);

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
    let _application_logs_service =
        maybe_enable_application_logs(&node_config, &protocol_settings, &system)
            .context("failed to initialise ApplicationLogs")?;

    let _tokens_tracker_service =
        maybe_enable_tokens_tracker(&node_config, &protocol_settings, &system)
            .context("failed to initialise TokensTracker")?;

    system
        .persist_genesis_if_absent()
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .context("failed to persist genesis block")?;
    if let Some(logs) = _application_logs_service.as_ref() {
        logs.flush();
    }

    let rewrite_vmstate = neo_primitives::env::is_set("NEO_REWRITE_PERSIST_VMSTATE");
    let rewrite_gas_exception = neo_primitives::env::is_set("NEO_REWRITE_GAS_EXCEPTION");
    if rewrite_vmstate || rewrite_gas_exception {
        if rewrite_vmstate {
            let rewritten = _application_logs_service
                .as_ref()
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
            let rewritten = _application_logs_service
                .as_ref()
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
        if let Some(logs) = _application_logs_service.as_ref() {
            logs.flush();
        }
        shut_down(system, "after application log rewrite").await?;
        return Ok(());
    }

    if neo_primitives::env::is_set("NEO_EXIT_AFTER_GENESIS") {
        info!(
            target: "neo",
            "genesis persisted and NEO_EXIT_AFTER_GENESIS is set; shutting down"
        );
        shut_down(system, "after genesis persist").await?;
        return Ok(());
    }

    if let Some(backup_dir) = cli.backup_dir.as_ref() {
        let backup = crate::backup::create_backup(&system, storage_path.as_deref(), backup_dir)
            .map(|report| {
                info!(
                    target: "neo",
                    backup = %report.target.display(),
                    stores = report.stores.len(),
                    block_height_at_start = report.block_height_at_start,
                    block_height_at_end = report.block_height_at_end,
                    "storage backup written; shutting down"
                )
            });
        shut_down(system, "after storage backup").await?;
        backup.map_err(anyhow::Error::msg)?;
        return Ok(());
    }

    if let Some(import_path) = cli.import_acc.as_ref() {
        let summary =
            crate::import_acc::import_acc_file(&system, import_path, storage_path.as_deref())
                .context("failed to import blocks from .acc file")?;
        info!(
            target: "neo",
            declared_start = summary.declared_start,
            declared_count = summary.declared_count,
            imported = summary.imported,
            skipped = summary.skipped,
            final_height = summary.final_height,
            elapsed_secs = summary.elapsed_secs,
            imported_blocks = summary.counters.imported_blocks,
            empty_blocks = summary.counters.empty_blocks,
            non_empty_blocks = summary.counters.non_empty_blocks,
            transactions = summary.counters.transactions,
            empty_block_batches = summary.counters.empty_block_batches,
            batched_empty_blocks = summary.counters.batched_empty_blocks,
            logs_flush_count = summary.logs.flush_count,
            logs_flushed_records = summary.logs.flushed_records,
            logs_flushed_bytes = summary.logs.flushed_bytes,
            logs_pending_records = summary.logs.pending_records,
            fast_path_direct_attempts = summary.fast_path.direct_attempts,
            fast_path_direct_halts = summary.fast_path.direct_halts,
            fast_path_direct_faults = summary.fast_path.direct_faults,
            fast_path_eligibility_declines = summary.fast_path.eligibility_declines,
            fast_path_canonical_fallbacks = summary.fast_path.canonical_fallbacks,
            fast_path_verification_mismatches = summary.fast_path.verification_mismatches,
            parallel_speculative_blocks = summary.parallel.speculative_blocks,
            parallel_speculative_transactions = summary.parallel.speculative_transactions,
            parallel_conflicts = summary.parallel.conflicts,
            parallel_reexecutions = summary.parallel.reexecutions,
            parallel_serial_fallbacks = summary.parallel.serial_fallbacks,
            parallel_elapsed_ms = crate::import_telemetry::nanos_to_millis(
                summary.parallel.parallel_nanos
            ),
            serial_elapsed_ms =
                crate::import_telemetry::nanos_to_millis(summary.parallel.serial_nanos),
            profile_state = summary.profile.state_label(),
            profile_enabled_at_end = summary.profile.end_enabled,
            profile_blocks = summary.profile.blocks,
            profile_transaction_executions = summary.profile.transaction_executions,
            profile_external_instructions = summary.profile.external_instructions,
            profile_snapshot_open_ms =
                crate::import_telemetry::nanos_to_millis(summary.profile.snapshot_open_nanos),
            profile_on_persist_ms =
                crate::import_telemetry::nanos_to_millis(summary.profile.on_persist_nanos),
            profile_transaction_loop_ms =
                crate::import_telemetry::nanos_to_millis(summary.profile.transaction_loop_nanos),
            profile_post_persist_ms =
                crate::import_telemetry::nanos_to_millis(summary.profile.post_persist_nanos),
            profile_state_root_stage_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.participant_precommit_nanos
            ),
            profile_chain_commit_ms =
                crate::import_telemetry::nanos_to_millis(summary.profile.store_commit_nanos),
            profile_store_database_write_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.store_database_write_nanos
            ),
            profile_store_writer_snapshot_open_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.store_writer_snapshot_open_nanos
            ),
            profile_store_change_application_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.store_change_application_nanos
            ),
            profile_store_write_batch_build_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.store_write_batch_build_nanos
            ),
            profile_store_cache_invalidation_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.store_cache_invalidation_nanos
            ),
            profile_transaction_hash_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.transaction_hash_nanos
            ),
            profile_transaction_vm_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.transaction_vm_nanos
            ),
            profile_state_change_extraction_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.state_change_extraction_nanos
            ),
            profile_mpt_ms =
                crate::import_telemetry::nanos_to_millis(summary.profile.mpt_nanos),
            profile_mpt_update_ms =
                crate::import_telemetry::nanos_to_millis(summary.profile.mpt_update_nanos),
            profile_mpt_commit_ms =
                crate::import_telemetry::nanos_to_millis(summary.profile.mpt_commit_nanos),
            profile_mpt_root_hash_ms =
                crate::import_telemetry::nanos_to_millis(summary.profile.mpt_root_hash_nanos),
            profile_mpt_hash_ms =
                crate::import_telemetry::nanos_to_millis(summary.profile.mpt_hash_nanos),
            profile_mpt_serialization_ms =
                crate::import_telemetry::nanos_to_millis(summary.profile.mpt_serialization_nanos),
            profile_mpt_hash256_ms =
                crate::import_telemetry::nanos_to_millis(summary.profile.mpt_hash256_nanos),
            profile_mpt_node_cache_ms =
                crate::import_telemetry::nanos_to_millis(summary.profile.mpt_node_cache_nanos),
            profile_mpt_node_read_ms =
                crate::import_telemetry::nanos_to_millis(summary.profile.mpt_node_read_nanos),
            profile_mpt_node_deserialize_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.mpt_node_deserialize_nanos
            ),
            profile_mpt_node_encode_ms =
                crate::import_telemetry::nanos_to_millis(summary.profile.mpt_node_encode_nanos),
            profile_mpt_node_write_ms =
                crate::import_telemetry::nanos_to_millis(summary.profile.mpt_node_write_nanos),
            profile_runtime_update_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.runtime_update_nanos
            ),
            profile_post_commit_ms =
                crate::import_telemetry::nanos_to_millis(summary.profile.post_commit_nanos),
            profile_empty_block_blocks = summary.profile.empty_blocks.blocks,
            profile_empty_block_snapshot_open_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.empty_blocks.snapshot_open_nanos
            ),
            profile_empty_block_on_persist_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.empty_blocks.on_persist_nanos
            ),
            profile_empty_block_transaction_loop_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.empty_blocks.transaction_loop_nanos
            ),
            profile_empty_block_post_persist_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.empty_blocks.post_persist_nanos
            ),
            profile_empty_block_state_root_stage_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.empty_blocks.participant_precommit_nanos
            ),
            profile_empty_block_state_change_extraction_ms =
                crate::import_telemetry::nanos_to_millis(
                    summary.profile.empty_blocks.state_change_extraction_nanos
                ),
            profile_empty_block_mpt_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.empty_blocks.mpt_nanos
            ),
            profile_empty_block_mpt_update_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.empty_blocks.mpt_update_nanos
            ),
            profile_empty_block_mpt_commit_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.empty_blocks.mpt_commit_nanos
            ),
            profile_empty_block_mpt_hash_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.empty_blocks.mpt_hash_nanos
            ),
            profile_empty_block_mpt_serialization_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.empty_blocks.mpt_serialization_nanos
            ),
            profile_empty_block_mpt_hash256_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.empty_blocks.mpt_hash256_nanos
            ),
            profile_empty_block_mpt_node_cache_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.empty_blocks.mpt_node_cache_nanos
            ),
            profile_empty_block_mpt_node_read_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.empty_blocks.mpt_node_read_nanos
            ),
            profile_empty_block_mpt_node_deserialize_ms =
                crate::import_telemetry::nanos_to_millis(
                    summary.profile.empty_blocks.mpt_node_deserialize_nanos
                ),
            profile_empty_block_mpt_node_encode_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.empty_blocks.mpt_node_encode_nanos
            ),
            profile_empty_block_mpt_node_write_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.empty_blocks.mpt_node_write_nanos
            ),
            profile_empty_block_chain_commit_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.empty_blocks.store_commit_nanos
            ),
            profile_empty_block_store_database_write_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.empty_blocks.store_database_write_nanos
            ),
            profile_empty_block_runtime_update_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.empty_blocks.runtime_update_nanos
            ),
            profile_empty_block_post_commit_ms = crate::import_telemetry::nanos_to_millis(
                summary.profile.empty_blocks.post_commit_nanos
            ),
            profile_stage_nesting = neo_system::PERSISTENCE_STAGE_NESTING,
            "acc import summary"
        );
        if cli.import_only {
            info!(
                target: "neo",
                "import completed and --import-only is set; shutting down"
            );
            shut_down(system, "after import").await?;
            return Ok(());
        }
    }

    if fast_sync_requested {
        crate::fast_sync::run_ngd_fast_sync(
            &system,
            &node_config.fast_sync,
            protocol_settings.network,
            storage_path.as_deref(),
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
            crate::neofs_sync::run_neofs_block_sync(
                &system,
                &node_config.neofs_sync,
                protocol_settings.network,
            )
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

    let needs_wallet_provider = state_service_auto_verify
        || oracle_service.is_some()
        || dbft_settings.is_some()
        || node_config
            .signer_service
            .as_ref()
            .is_some_and(|settings| settings.enabled);
    let wallet_provider = setup_wallet_provider(&rpc_server, &system, needs_wallet_provider)
        .context("failed to initialise wallet provider")?;
    if let Some(server) = rpc_server.as_ref()
        && dbft_settings
            .as_ref()
            .is_some_and(|settings| settings.network == protocol_settings.network)
    {
        server
            .write()
            .register_handlers(RpcServerConsensus::register_handlers());
    }

    let hsm_wallet_enabled = maybe_enable_hsm_wallet(
        &cli,
        &node_config,
        &rpc_server,
        wallet_provider.as_ref(),
        &system,
    )
    .await?;

    #[cfg(feature = "tee")]
    let tee_wallet_enabled = maybe_enable_tee_wallet(
        &cli,
        &node_config,
        &rpc_server,
        wallet_provider.as_ref(),
        &system,
        tee_runtime.as_ref(),
        hsm_wallet_enabled,
    )
    .context("failed to initialize TEE wallet")?;

    #[cfg(not(feature = "tee"))]
    let tee_wallet_enabled = false;

    let nep6_wallet_enabled = if !hsm_wallet_enabled && !tee_wallet_enabled {
        maybe_open_wallet(
            &cli,
            &node_config,
            &rpc_server,
            wallet_provider.as_ref(),
            &system,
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
        let hardware_attested = tee_runtime
            .as_ref()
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
        node_config.signer_service.as_ref(),
        protocol_settings.network,
        wallet_provider.as_ref(),
        active_signer_backend,
    )
    .context("failed to initialize unified signer service")?;
    if let Some(server) = rpc_server.as_ref() {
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

    let state_signer = if state_service_auto_verify {
        let runtime = signer_runtime
            .as_ref()
            .context("state root verification requires the unified signer service")?;
        runtime.ensure_purpose(&neo_wallets::signing::SignPurpose::StateRoot)?;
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
        &system,
        &state_service_settings,
        wallet_provider.as_ref(),
        state_signer,
    )
    .context("failed to initialise state service verification")?;

    if let Some(oracle) = oracle_service.as_ref() {
        let runtime = signer_runtime
            .as_ref()
            .context("OracleService requires the unified signer service")?;
        runtime.ensure_purpose(&neo_wallets::signing::SignPurpose::OracleResponse)?;
        let client = runtime
            .trusted_client(
                ORACLE_SIGNING_PRINCIPAL,
                "node-local-oracle-service",
                "sign:oracle-response",
            )
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        oracle.set_signer_client(client);
    }

    maybe_enable_dbft_consensus(
        &dbft_settings,
        &protocol_settings,
        &system,
        wallet_provider.as_ref(),
    )
    .context("failed to initialise dBFT consensus")?;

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
            wallet_provider.clone(),
            signer_runtime.clone(),
            ai_agent_runtime.clone(),
            _betterstack_status.clone(),
            crate::admin::AdminNodeFacts {
                tee_runtime_active,
                tee_hardware_attested,
                tee_wallet_enabled,
                hsm_wallet_enabled,
                nep6_wallet_enabled,
                oracle_enabled: oracle_service.is_some(),
                state_service_enabled: state_service_auto_verify,
                consensus_enabled: dbft_settings.is_some(),
                rpc_live: rpc_server.is_some(),
                signer_live: signer_runtime.is_some(),
                ai_agent_enabled: diagnostics_config.enabled,
            },
        );
    }

    info!(target: "neo", "node running, press Ctrl+C to stop");

    if let Some(stop_height) = live_stop_height {
        tokio::select! {
            () = wait_for_shutdown_signal() => {}
            () = wait_for_live_stop_height(system.clone(), stop_height) => {}
        }
    } else {
        wait_for_shutdown_signal().await;
    }

    if !background_tasks
        .shutdown(DEFAULT_BACKGROUND_TASK_SHUTDOWN)
        .await
    {
        warn!(target: "neo", "background task shutdown timed out");
    }

    if let Some(server) = rpc_server
        && let Some(mut guard) = server.try_write()
    {
        guard.stop_rpc_server();
    }

    // While the system still owns the pool and nothing can add to it.
    persist_mempool(&node_config, &system);
    persist_ban_list(&node_config, &system);

    #[cfg(feature = "tee")]
    if let Some(runtime) = tee_runtime.as_ref() {
        crate::tee_integration::clear_active_runtime();
        if let Err(err) = runtime.shutdown() {
            error!(target: "neo::tee", error = %err, "failed to shut down TEE runtime");
        }
    }

    let store = system.store();
    let state_store = system.state_store().ok().flatten();
    let shutdown_result =
        tokio::time::timeout(std::time::Duration::from_secs(60), system.shutdown()).await;

    // Flush only after actors have stopped (or the shutdown attempt has ended),
    // so no block can be persisted between the final flush and process exit.
    info!(target: "neo", "flushing storage after actor shutdown");
    store.flush();
    // The state service uses a store separate from the chain store; flush it too
    // so computed state roots survive the restart when the WAL is disabled by the
    // high-throughput batch profile.
    if let Some(state_store) = state_store {
        state_store.flush();
    }
    if let Some(logs) = _application_logs_service.as_ref() {
        logs.flush();
    }
    if let Some(tracker) = _tokens_tracker_service.as_ref() {
        tracker.flush();
    }
    info!(target: "neo", "storage flush complete");

    match shutdown_result {
        Ok(Ok(())) => info!(target: "neo", "system shutdown complete"),
        Ok(Err(e)) => {
            return Err(anyhow::anyhow!(e.to_string())).context("failed to shut down NeoSystem");
        }
        Err(_) => {
            return Err(anyhow::anyhow!("system shutdown timed out after 60s"));
        }
    }

    info!(target: "neo", "shutdown complete");
    Ok(())
}

/// Run migration from neo-cli or neo-go.
async fn run_migration(cli: &NodeCli) -> Result<()> {
    use crate::migration::{MigrationConfig, NodeImplementation, detect_implementation, migrate};

    let migrate_from = cli.migrate_from.as_ref().unwrap();

    info!("Starting migration from: {}", migrate_from.display());

    // Detect or use specified implementation type
    let implementation = if let Some(ref type_str) = cli.migrate_type {
        match type_str.to_lowercase().as_str() {
            "neo-cli" | "neocli" => NodeImplementation::NeoCli,
            "neo-go" | "neogo" => NodeImplementation::NeoGo,
            _ => bail!("Invalid migration type: {type_str}. Use 'neo-cli' or 'neo-go'"),
        }
    } else {
        info!("Auto-detecting implementation type...");
        detect_implementation(migrate_from)?
    };

    info!("Detected implementation: {}", implementation.as_str());

    // Determine target storage directory
    let target_dir = cli
        .storage
        .clone()
        .unwrap_or_else(|| std::path::PathBuf::from("./Chain"));

    // Build migration config
    let config = MigrationConfig {
        source_dir: migrate_from.clone(),
        target_dir: target_dir.clone(),
        implementation,
        migrate_storage: !cli.migrate_config_only,
        migrate_config: true,
        verify: true,
    };

    // Perform migration
    info!("Starting migration...");
    info!("  Source: {}", config.source_dir.display());
    info!("  Target: {}", config.target_dir.display());
    info!(
        "  Mode: {}",
        if config.migrate_storage {
            "full (storage + config)"
        } else {
            "config only"
        }
    );

    let result = migrate(config).await?;

    info!("");
    info!(
        "Migration completed for network {} (magic {})",
        result.network, result.protocol_magic
    );
    if cli.migrate_config_only {
        info!("Configuration parsed successfully; no chain data was imported");
        info!("Start neo-rs with a separate configuration to synchronize from genesis");
    } else {
        info!(
            "Imported {} blocks and {} state entries into {}; resume at height {}",
            result.blocks_migrated,
            result.state_entries_migrated,
            target_dir.display(),
            result.starting_height
        );
    }

    Ok(())
}
