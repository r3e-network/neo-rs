//! Post-genesis import, prune, backup, and pre-P2P bootstrap sync.

use super::*;

pub(super) async fn handle_post_genesis_maintenance(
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
            .context("failed to verify and import NCSP package")?;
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
            "NCSP import completed"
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

pub(super) async fn run_pre_p2p_bootstrap_syncs(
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
