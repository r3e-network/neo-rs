//! Offline state/config migration entry point (`--migrate-from`).

use anyhow::{Result, bail};
use tracing::info;

use super::super::cli::apply_cli_overrides;
use crate::cli::NodeCli;
use crate::config::NodeConfig;

/// Runs migration from `neo-cli` or `neo-go`.
pub(super) async fn run_migration(cli: &NodeCli) -> Result<()> {
    use crate::migration::{MigrationConfig, NodeImplementation, detect_implementation, migrate};

    let mut node_config = match cli.config.as_deref() {
        Some(path) => NodeConfig::load(path).unwrap_or_default(),
        None => NodeConfig::built_in_profile(cli.network.as_deref().unwrap_or("mainnet"))
            .unwrap_or_default(),
    };
    apply_cli_overrides(cli, &mut node_config);
    let _logging_handles = crate::logging::init_tracing(
        &node_config.logging,
        node_config.telemetry.as_ref(),
        cli.daemon,
    )?;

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
