use anyhow::{Context, Result};
use neo_protocol::ProtocolSettings;
use std::path::Path;
use tracing::{info, warn};

/// Largest `[storage]` size, in MiB, that is plausible as written.
const PLAUSIBLE_STORAGE_MIB: u64 = 64 * 1024;

/// Validates node configuration for consistency and correctness.
///
/// This performs comprehensive validation of the entire node configuration,
/// checking for conflicts, missing required values, and security issues.
#[cfg(test)]
pub(crate) fn validate_node_config(
    config: &crate::config::NodeConfig,
    storage_path: Option<&str>,
    backend: Option<&str>,
    protocol_settings: &ProtocolSettings,
    rpc_hardened: bool,
) -> Result<()> {
    validate_node_config_with_wallet(
        config,
        storage_path,
        backend,
        protocol_settings,
        rpc_hardened,
        false,
        None,
    )
    .map(|_| ())
}

/// Startup consumes the same settings checked by preflight, including
/// plugin configuration and file-backed credentials.
pub(crate) struct ValidatedServices {
    pub(crate) state_service: Option<neo_system::state_service::StateServiceSettings>,
    #[cfg(feature = "ai-diagnostics")]
    pub(crate) diagnostics: crate::config::DiagnosticsSection,
    pub(crate) rpc_events: crate::startup::services::RpcEvents,
}

/// Account for CLI-supplied signers that satisfy auto-start requirements.
pub(crate) fn validate_node_config_with_wallet(
    config: &crate::config::NodeConfig,
    storage_path: Option<&str>,
    backend: Option<&str>,
    protocol_settings: &ProtocolSettings,
    rpc_hardened: bool,
    has_cli_wallet: bool,
    cli: Option<&crate::cli::NodeCli>,
) -> Result<ValidatedServices> {
    info!("Validating node configuration");

    config
        .execution
        .mode
        .parse::<neo_system::ExecutionMode>()
        .map_err(anyhow::Error::msg)
        .context("invalid execution.mode")?;

    let autopilot = cli.is_some_and(|cli| cli.autopilot);
    #[cfg(feature = "ai-diagnostics")]
    let diagnostics = {
        // Apply the startup override to a copy. Keep the saved switches
        // available to the console even when --autopilot takes precedence.
        let mut section = config.diagnostics.clone().unwrap_or_default();
        if autopilot {
            section.enabled = true;
            section.observe_only = false;
            section.allow_self_healing_sre = true;
            section.allow_peer_quarantine = true;
            section.allow_rpc_shield = true;
            section.allow_mempool_fee_tuning = true;
            section.allow_tx_blacklist = true;
            section.allow_autonomous_tuning = true;
        }
        section.validate_worker()?;
        // Startup configures the pool even if the worker is disabled.
        crate::ai_agent_host::mempool_quarantine_config(section.quarantine_config())
            .validate()
            .context("invalid diagnostics quarantine settings")?;
        section
    };
    #[cfg(not(feature = "ai-diagnostics"))]
    if autopilot || config.diagnostics.as_ref().is_some_and(|d| d.enabled) {
        anyhow::bail!(
            "AI diagnostics / --autopilot requested, but this neo-node binary was built without `--features ai-diagnostics`"
        );
    }

    // Validate network consistency across all plugins
    let expected_network = protocol_settings.network;
    super::role::validate_role(config, protocol_settings, has_cli_wallet)?;

    if let Some(ref state_service) = config.state_service
        && let Some(network) = state_service.network
        && network != expected_network
    {
        anyhow::bail!(
            "State service network ({network}) doesn't match protocol network ({expected_network})"
        );
    }

    if let Some(ref app_logs) = config.application_logs
        && let Some(network) = app_logs.network
        && network != expected_network
    {
        anyhow::bail!(
            "Application logs network ({network}) doesn't match protocol network ({expected_network})"
        );
    }

    if let Some(ref tokens_tracker) = config.tokens_tracker
        && let Some(network) = tokens_tracker.network
        && network != expected_network
    {
        anyhow::bail!(
            "Tokens tracker network ({network}) doesn't match protocol network ({expected_network})"
        );
    }

    // Validate RPC configuration
    let rpc_config = &config.rpc;
    if rpc_hardened {
        info!("RPC server running in hardened mode (sensitive methods restricted)");
    }
    // Same rule the run path enforces, so `--check-config` reports unusable
    // credentials before a restart takes the node down. Partial credentials are
    // refused even when RPC is disabled so a bad profile cannot linger.
    if let Some(problem) = config.rpc_auth_problem() {
        anyhow::bail!("{problem}");
    }
    if let Err(err) = neo_rpc_server::parse_ip_allowlist(&rpc_config.allowed_ips) {
        anyhow::bail!("Invalid rpc.allowed_ips: {err}");
    }

    // Validate bind address. Unset defaults to loopback (same as the RPC plugin
    // config builder). Non-loopback without auth is refused; `--rpc-hardened`
    // flips auth_enabled so it only passes once credentials are also set.
    let bind_addr = rpc_config.bind_address.as_deref().unwrap_or("127.0.0.1");
    let trimmed = bind_addr.trim();
    let inner = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    let parsed: std::net::IpAddr = inner.parse().map_err(|_| {
        anyhow::anyhow!(
            "Invalid rpc.bind_address '{bind_addr}': must be a valid IPv4 or IPv6 address"
        )
    })?;
    if rpc_config.enabled && !parsed.is_loopback() {
        if !config.rpc_auth_effectively_enabled() {
            anyhow::bail!(
                "RPC bind_address '{bind_addr}' is not loopback. Set non-blank rpc_user and \
                 rpc_pass with --rpc-user and --rpc-pass-file, and configure TLS with --rpc-tls-cert"
            );
        }
        if rpc_config.max_requests_per_second == Some(0) {
            anyhow::bail!(
                "rpc.max_requests_per_second = 0 disables rate limiting on non-loopback \
                 bind '{bind_addr}'; set a positive limit or bind to loopback"
            );
        }
        // Shared with Web drafts. Only explicit CLI checks and startup open the PEM file.
        neo_rpc_server::RpcServer::validate_auth_transport(
            parsed,
            rpc_config.rpc_user.as_deref().map_or("", String::as_str),
            rpc_config
                .tls_cert_file
                .as_deref()
                .is_some_and(|path| !path.trim().is_empty()),
        )?;
    }

    // Validate P2P limits. The peer supervisor reads a zero limit as "no
    // limit", which is never what an operator means by one.
    if config.p2p.max_connections == Some(0) {
        anyhow::bail!("p2p.max_connections must be greater than 0");
    }
    if config.p2p.max_connections_per_address == Some(0) {
        anyhow::bail!("p2p.max_connections_per_address must be greater than 0");
    }
    if let (Some(min), Some(max)) = (
        config.p2p.min_desired_connections,
        config.p2p.max_connections,
    ) && min > max
    {
        anyhow::bail!(
            "p2p.min_desired_connections ({min}) is greater than p2p.max_connections ({max})"
        );
    }

    // Validate max connections
    if let Some(max_conn) = rpc_config.max_connections {
        if max_conn == 0 {
            anyhow::bail!("RPC max_connections must be greater than 0");
        }
        if max_conn > 100_000 {
            anyhow::bail!("RPC max_connections ({max_conn}) exceeds maximum allowed 100000");
        }
        if max_conn > 10000 {
            warn!("RPC max_connections ({max_conn}) is very high, may impact performance");
        }
        let mdbx_readers = config.storage.mdbx_max_readers.unwrap_or(1024) as usize;
        if max_conn > mdbx_readers {
            warn!(
                "RPC max_connections ({max_conn}) exceeds storage.mdbx_max_readers ({mdbx_readers}); \
                 raise storage.mdbx_max_readers to avoid MDBX reader-slot contention under load"
            );
        }
    }
    if let Some(interval) = config
        .mempool
        .as_ref()
        .and_then(|m| m.rebroadcast_interval_secs)
        && (1..5).contains(&interval)
    {
        warn!(
            "mempool.rebroadcast_interval_secs ({interval}s) is very aggressive; \
             use >= 15s (30s recommended) to avoid excessive P2P Inv chatter"
        );
    }

    // Validate storage configuration
    for warning in storage_size_warnings(&config.storage) {
        warn!("{warning}");
    }
    if storage_path.is_some() && backend.is_none() {
        warn!("Storage path specified but no backend selected, using default (memory)");
    }

    if backend.is_some() && storage_path.is_none() {
        warn!("Storage backend specified but no path given, using default location");
    }

    // Validate logging configuration
    for warning in logging_warnings(&config.logging) {
        warn!("{warning}");
    }

    // Validate consensus configuration (`[dbft]` and `[consensus]`)
    let has_config_wallet = config.unlock_wallet.is_active
        && config
            .unlock_wallet
            .path
            .as_ref()
            .is_some_and(|path| !path.is_empty());
    let has_signer_service = config.signer_service.as_ref().is_some_and(|s| s.enabled);
    if let Some(ref dbft) = config.dbft {
        if dbft.enabled && dbft.auto_start.unwrap_or(false) {
            let has_remote_signer = dbft.remote_signer.as_ref().is_some_and(|r| r.enabled);
            if !has_config_wallet && !has_cli_wallet && !has_remote_signer && !has_signer_service {
                anyhow::bail!(
                    "Consensus auto-start enabled but no wallet unlock or remote signer configuration found. \
                     Either configure 'UnlockWallet' / '[dbft.remote_signer]' in config or disable 'AutoStart' in dBFT settings."
                );
            }

            if has_remote_signer {
                info!("Consensus will start automatically with configured remote signer");
            } else {
                info!("Consensus will start automatically with unlocked wallet");
            }
        }

        // Validate block size limits
        if let Some(max_block_size) = dbft.max_block_size {
            if max_block_size == 0 {
                anyhow::bail!("dBFT max_block_size must be greater than 0");
            }
            if max_block_size > 64_000_000 {
                anyhow::bail!(
                    "dBFT max_block_size ({max_block_size}) exceeds maximum allowed 64000000"
                );
            }
            if max_block_size > 10_000_000 {
                // 10MB
                warn!("dBFT max_block_size ({max_block_size}) exceeds recommended maximum (10MB)");
            }
        }
    }
    if let Some(ref consensus) = config.consensus
        && consensus.enabled
        && consensus.auto_start.unwrap_or(false)
        && !has_config_wallet
        && !has_cli_wallet
    {
        anyhow::bail!(
            "Consensus auto-start enabled but no wallet unlock configuration found. \
             Either configure 'UnlockWallet' section in config or disable 'auto_start' in consensus settings."
        );
    }

    // Validate oracle service configuration
    if let Some(oracle) = config
        .oracle_service
        .as_ref()
        .filter(|service| service.enabled)
    {
        if oracle.auto_start.unwrap_or(false) && !has_config_wallet && !has_cli_wallet {
            anyhow::bail!(
                "Oracle service auto-start enabled but no wallet unlock configuration found."
            );
        }

        if oracle.nodes.is_empty() {
            warn!("Oracle service configured but no oracle nodes specified");
        }

        // Validate timeouts
        if let Some(timeout) = oracle.max_task_timeout {
            if timeout == 0 {
                anyhow::bail!("Oracle max_task_timeout must be greater than 0");
            }
            if timeout > 300000 {
                // 5 minutes
                warn!("Oracle max_task_timeout ({timeout} ms) is very long");
            }
        }
    }

    // Validate wallet unlock configuration
    if let Some(ref wallet_path_str) = config.unlock_wallet.path
        && !wallet_path_str.is_empty()
    {
        let wallet_path = Path::new(wallet_path_str);
        if !wallet_path.exists() {
            warn!("Wallet file does not exist: {wallet_path_str}. Will fail at runtime if needed.");
        }
    }

    // Validate logging.format if explicitly configured.
    if let Some(ref fmt_name) = config.logging.format {
        let lower = fmt_name.trim().to_ascii_lowercase();
        if !lower.is_empty() && !matches!(lower.as_str(), "plain" | "text" | "pretty" | "json") {
            anyhow::bail!(
                "Invalid logging.format '{fmt_name}': expected one of 'plain', 'text', 'pretty', or 'json'"
            );
        }
    }

    crate::ops::listeners::validate(config, cli)?;

    let state_service =
        super::build_state_service_settings(config, storage_path, protocol_settings)?;
    let rpc_events = crate::startup::services::RpcEvents::from_env(rpc_config.enabled)
        .context("invalid RPC event configuration")?;
    info!("Node configuration validated successfully");
    Ok(ValidatedServices {
        state_service,
        #[cfg(feature = "ai-diagnostics")]
        diagnostics,
        rpc_events,
    })
}

/// Flags `[storage]` sizes that look like byte counts typed into a MiB field.
///
/// `cache_size`, `row_cache_size` and `write_buffer_size` are MiB. A profile
/// that states a byte count instead asks for terabytes of memory; a memtable
/// that large is never flushed, so the node just grows until it is killed. A
/// warning rather than an error because a value this large is not invalid,
/// only almost certainly not what was meant.
pub(super) fn storage_size_warnings(storage: &crate::config::StorageSection) -> Vec<String> {
    let mut warnings = Vec::new();
    for (name, mib) in [
        ("cache_size", storage.cache_size),
        ("row_cache_size", storage.row_cache_size.map(u64::from)),
        ("write_buffer_size", storage.write_buffer_size),
    ] {
        if let Some(mib) = mib
            && mib > PLAUSIBLE_STORAGE_MIB
        {
            warnings.push(format!(
                "[storage] {name} = {mib} is read as MiB ({} TiB); the value looks like a byte count",
                mib / (1024 * 1024)
            ));
        }
    }
    warnings
}

/// `[logging]` with logging active but neither sink enabled. The deployment
/// template shipped exactly this for a while and ran without a single log line.
pub(super) fn logging_discards_everything(logging: &crate::config::LoggingSection) -> bool {
    logging.active && !logging.console_output && !logging.file_enabled
}

/// What `[logging]` gets wrong in a way that is worth a line, not a refusal.
pub(super) fn logging_warnings(logging: &crate::config::LoggingSection) -> Vec<String> {
    let mut warnings = Vec::new();
    if logging_discards_everything(logging) {
        warnings.push(
            "[logging] disables both the console and the file; the node will run without writing any log"
                .to_string(),
        );
    }
    // The file sink then keeps each file at the default size.
    if let Some(size) = logging.max_file_size.as_deref().map(str::trim)
        && !size.is_empty()
        && crate::ops::logging::parse_log_size(size).is_none()
    {
        warnings.push(format!(
            "[logging] max_file_size = {size:?} is not a size such as \"100MB\" or \"0\" to switch it off; \
             each log file is limited to the default of {} MB",
            crate::ops::logging::LogRotation::DEFAULT_MAX_BYTES / (1 << 20)
        ));
    }
    warnings
}
