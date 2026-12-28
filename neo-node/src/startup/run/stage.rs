//! Restore a local, explicitly pinned v4 snapshot on a cold replacement host.
//! No wallet, signer, service credentials, supervisor or listening socket is
//! initialized. Starting the role later still requires full startup validation.

use super::{bootstrap, configure_library_runtime_flags, maintenance, shut_down};
use crate::cli::StageArgs;
use crate::config::{NodeConfig, StorageBackend};
use crate::keystore::watermark_reconcile;
use crate::startup::{cli, config};
use crate::sync::ncsp::{has_incomplete_ncsp_import, indexed};
use anyhow::{Context, Result, ensure};
use neo_system::{NeoSystem, snapshot_history::SnapshotHistory};
use std::sync::Arc;

fn resolve(args: &StageArgs) -> Result<NodeConfig> {
    let mut node = indexed::load_target(&args.target)?;
    cli::check_ncsp_overrides(
        &node,
        args.ncsp_package_sha256,
        args.ncsp_policy.as_deref(),
        args.target.trusted_state_root.as_deref(),
    )?;
    let fast = &mut node.fast_sync;
    fast.trust_indexes |= args.trust_ncsp_indexes;
    fast.package_sha256 = args.ncsp_package_sha256.or(fast.package_sha256);
    if let Some(path) = &args.ncsp_policy {
        fast.ncsp_policy = Some(path.clone());
    }
    if let Some(root) = &args.target.trusted_state_root {
        fast.trusted_state_root = Some(root.trim().to_owned());
    }
    fast.validate_package_pin()?;
    if let Some(path) = &args.storage {
        node.storage.path = Some(
            path.to_str()
                .context("storage path must be UTF-8")?
                .to_owned(),
        );
    }
    ensure!(
        !node.storage.read_only.unwrap_or(false),
        "ncsp stage cannot use read-only storage"
    );
    StorageBackend::resolve(node.storage_backend())?;
    cli::validate_download_storage(
        "ncsp stage",
        node.storage_backend(),
        node.storage.path.as_deref(),
    )?;
    Ok(node)
}

pub(crate) async fn run(args: &StageArgs) -> Result<()> {
    let node = resolve(args)?;
    let settings = node.protocol_settings();
    let path = node.storage.path.as_deref();
    let mut state = config::build_state_service_settings(&node, path, &settings)?
        .unwrap_or_else(|| bootstrap::temporary_state_service(path, settings.network));
    // State-root reconstruction and signature verification remain mandatory.
    // Never start a local StateValidator voting session on a standby host.
    state.auto_verify = false;
    configure_library_runtime_flags();

    // Fail an incompatible package, bad signature, missing proof or RPC
    // disagreement before creating storage or touching the network marker.
    let checked = indexed::CheckedImport::for_stage(&node, &settings, &args.package)?;
    let provider = bootstrap::prepare_storage_provider(
        node.storage_backend(),
        path,
        node.storage_config(),
        &settings,
        false,
        true,
    )?;
    let system = bootstrap::open_neo_system(
        &node,
        true,
        &settings,
        provider,
        node.storage_path(),
        Some(state),
    )?;
    let result = restore(&node, &system, checked);
    let closed = shut_down(system, "after ncsp stage").await;
    let report = result?;
    closed?;
    println!("{}", serde_json::to_string(&report)?);
    Ok(())
}

fn restore(
    node: &NodeConfig,
    system: &Arc<NeoSystem>,
    checked: indexed::CheckedImport,
) -> Result<serde_json::Value> {
    let _indexes = maintenance::attach_index_services(node, system)?;
    maintenance::check_indexed_services(node, system)?;
    if !has_incomplete_ncsp_import(&system.store()) {
        maintenance::check_pinned_destination(system, node.role)?;
    }
    let history = checked.stage(system)?;
    watermark_reconcile::check_required_indexes(system, node.role)?;
    let network = system.settings().network;
    let height = system.current_block_index();
    let stored = SnapshotHistory::read_bound(&system.try_read_snapshot()?, network, height)
        .map_err(anyhow::Error::msg)?;
    let (local, validated) = system
        .state_store_typed()?
        .context("StateService unavailable after ncsp stage")?
        .root_indices();
    ensure!(
        !has_incomplete_ncsp_import(&system.store())
            && height == history.height
            && local == Some(height)
            && stored.as_ref() == Some(&history),
        "ncsp stage cannot confirm installed checkpoint"
    );
    Ok(serde_json::json!({
        "schema": "neo-rs.ncsp.stage.v1",
        "role": node.role,
        "network": network,
        "height": height,
        "local_root_index": local,
        "validated_root_index": validated,
        "signing_started": false,
        "listeners_started": false,
        "history": history,
    }))
}
