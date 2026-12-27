use crate::cli::NodeCli;
use crate::config::NodeConfig;
use crate::keystore::wallet_provider::NodeWalletProvider;
use anyhow::{Context, Result, bail};
use neo_protocol::ProtocolSettings;
use neo_rpc_server::RpcServer;
use neo_system::NeoSystem;
use neo_wallets::Wallet as CoreWallet;
use parking_lot::RwLock as ParkingRwLock;
use std::{path::PathBuf, sync::Arc};
use tracing::{info, warn};

#[cfg(test)]
mod tests;

#[cfg(feature = "tee")]
pub(crate) fn maybe_enable_tee_runtime(
    cli: &NodeCli,
    node_config: &NodeConfig,
    protocol_settings: &ProtocolSettings,
    system: &Arc<NeoSystem>,
) -> Result<Option<Arc<crate::keystore::tee_integration::TeeRuntime>>> {
    // Privacy mode is strictly opt-in and fail-closed: an enabled [privacy]
    // section requires an explicitly requested TEE runtime, and never falls
    // back to running without one.
    let privacy_section = node_config
        .privacy
        .as_ref()
        .filter(|section| section.enabled);

    if !cli.tee && !cli.tee_auto {
        if privacy_section.is_some() {
            bail!(
                "privacy mode is enabled in [privacy] but the TEE runtime was not \
                 requested; pass --tee (or --tee-auto) explicitly"
            );
        }
        crate::keystore::tee_integration::clear_active_runtime();
        return Ok(None);
    }

    let privacy = match privacy_section {
        Some(section) => Some(
            crate::keystore::tee_integration::PrivacyEncryption::resolve(
                &section.encryption_mode,
                section.committee_epoch_id,
            )
            .map_err(|err| anyhow::anyhow!(err))
            .context("invalid [privacy] configuration")?,
        ),
        None => None,
    };
    let privacy_on = privacy.is_some();

    let mempool_capacity = node_config
        .mempool
        .as_ref()
        .and_then(|mempool| mempool.max_transactions)
        .unwrap_or_else(|| {
            usize::try_from(protocol_settings.memory_pool_max_transactions)
                .unwrap_or(50_000)
                .max(1)
        });

    let tee_section = node_config.tee.as_ref();
    let tee_env = crate::keystore::tee_integration::TeeRuntimeEnv {
        backend: crate::env::value("NEO_TEE_BACKEND")
            .or_else(|| tee_section.and_then(|s| s.backend.clone())),
        allow_simulation: crate::env::flag(
            "NEO_TEE_ALLOW_SIMULATION",
            tee_section
                .and_then(|s| s.allow_simulation)
                .unwrap_or(false),
        ),
        expected_mrenclave: crate::env::value("NEO_TEE_SGX_EXPECTED_MRENCLAVE")
            .or_else(|| tee_section.and_then(|s| s.expected_mrenclave.clone())),
        expected_mrsigner: crate::env::value("NEO_TEE_SGX_EXPECTED_MRSIGNER")
            .or_else(|| tee_section.and_then(|s| s.expected_mrsigner.clone())),
        min_isv_svn: crate::env::value("NEO_TEE_SGX_MIN_ISV_SVN")
            .or_else(|| tee_section.and_then(|s| s.min_isv_svn.clone())),
        allow_ephemeral_cvm_key: crate::env::flag(
            "NEO_TEE_ALLOW_EPHEMERAL_CVM_KEY",
            tee_section
                .and_then(|s| s.allow_ephemeral_cvm_key)
                .unwrap_or(false),
        ),
        root_ca_der_path: crate::env::value("NEO_TEE_ROOT_CA_DER")
            .or_else(|| tee_section.and_then(|s| s.root_ca_der_path.clone()))
            .map(PathBuf::from),
        amd_ask_der_path: crate::env::value("NEO_TEE_AMD_ASK_DER")
            .or_else(|| tee_section.and_then(|s| s.amd_ask_der_path.clone()))
            .map(PathBuf::from),
        amd_vcek_der_path: crate::env::value("NEO_TEE_AMD_VCEK_DER")
            .or_else(|| tee_section.and_then(|s| s.amd_vcek_der_path.clone()))
            .map(PathBuf::from),
    };

    let runtime_result = if let Some(mode) = &privacy {
        crate::keystore::tee_integration::TeeRuntime::with_privacy_and_env(
            cli.tee_data_path.clone(),
            &cli.tee_ordering_policy,
            mempool_capacity,
            mode.clone(),
            &tee_env,
        )
    } else {
        crate::keystore::tee_integration::TeeRuntime::new_with_env(
            cli.tee_data_path.clone(),
            &cli.tee_ordering_policy,
            mempool_capacity,
            &tee_env,
        )
    };

    let software_backend = explicit_software_tee_backend(tee_env.backend.as_deref());
    let runtime = match runtime_result
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .context("failed to initialize TEE runtime")
    {
        Ok(runtime) => Arc::new(runtime),
        Err(err) if cli.tee_auto => {
            return resolve_tee_auto_init_failure(err, privacy_on, software_backend);
        }
        Err(err) => return Err(err),
    };

    if let Err(err) = runtime
        .run_startup_self_checks()
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .context("TEE startup self-check failed")
    {
        return resolve_tee_stage_failure(
            &runtime,
            err,
            cli,
            privacy_on,
            software_backend,
            "startup self-check",
        );
    }
    info!(target: "neo::tee", "TEE startup self-checks passed");

    let attestation_report = match runtime
        .generate_attestation()
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .context("failed to generate TEE attestation report")
    {
        Ok(report) => report,
        Err(err) => {
            return resolve_tee_stage_failure(
                &runtime,
                err,
                cli,
                privacy_on,
                software_backend,
                "attestation generation",
            );
        }
    };
    info!(
        target: "neo::tee",
        bytes = attestation_report.len(),
        "TEE attestation report generated"
    );

    install_tee_mempool_bridge(system, &runtime).context("failed to install TEE mempool bridge")?;
    info!(
        target: "neo::tee",
        "TEE mempool bridge installed for canonical mempool events"
    );
    crate::keystore::tee_integration::register_active_runtime(&runtime);

    if cli.tee_auto {
        info!(
            target: "neo::tee",
            "TEE auto mode: runtime initialized successfully"
        );
    }

    Ok(Some(runtime))
}

/// Whether the operator explicitly selected the software TEE backend.
///
/// Only an explicit software pin may still warn-and-continue under `--tee-auto`.
/// Default / hardware backends fail closed once TEE was requested for isolation.
#[cfg(feature = "tee")]
fn explicit_software_tee_backend(backend: Option<&str>) -> bool {
    backend.is_some_and(|raw| {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "software" | "sw" | "soft_tee" | "soft-tee"
        )
    })
}

/// `--tee-auto` init failure: fail closed unless software backend was explicit.
#[cfg(feature = "tee")]
fn resolve_tee_auto_init_failure(
    err: anyhow::Error,
    privacy_on: bool,
    software_backend: bool,
) -> Result<Option<Arc<crate::keystore::tee_integration::TeeRuntime>>> {
    if privacy_on {
        return Err(
            err.context("privacy mode is enabled; refusing to continue without the TEE runtime")
        );
    }
    if !software_backend {
        return Err(err.context(
            "TEE was requested (--tee-auto); refusing to continue without the TEE runtime \
             (set [tee] backend = \"software\" explicitly if software-only isolation is intended)",
        ));
    }
    crate::keystore::tee_integration::clear_active_runtime();
    warn!(
        target: "neo::tee",
        error = %err,
        "TEE auto mode: software backend initialization failed; continuing without TEE"
    );
    Ok(None)
}

/// Resolves a failure of the TEE startup `stage` under the requested TEE mode.
///
/// Strict mode returns the error as is. Auto mode fails closed once TEE was
/// requested for isolation, unless the software backend was selected explicitly
/// (warn-and-continue). Privacy mode never falls back.
#[cfg(feature = "tee")]
fn resolve_tee_stage_failure(
    runtime: &Arc<crate::keystore::tee_integration::TeeRuntime>,
    err: anyhow::Error,
    cli: &NodeCli,
    privacy_on: bool,
    software_backend: bool,
    stage: &str,
) -> Result<Option<Arc<crate::keystore::tee_integration::TeeRuntime>>> {
    if !cli.tee_auto {
        return Err(err);
    }

    if let Err(shutdown_err) = runtime.shutdown() {
        warn!(
            target: "neo::tee",
            error = %shutdown_err,
            "TEE auto mode: failed to shut down runtime after {stage} failure"
        );
    }
    if privacy_on {
        return Err(err.context(format!(
            "privacy mode is enabled; refusing to continue after the TEE {stage} failed"
        )));
    }
    if !software_backend {
        crate::keystore::tee_integration::clear_active_runtime();
        return Err(err.context(format!(
            "TEE was requested (--tee-auto); refusing to continue after the TEE {stage} failed \
             (set [tee] backend = \"software\" explicitly if software-only isolation is intended)"
        )));
    }

    warn!(
        target: "neo::tee",
        error = %err,
        "TEE auto mode: software backend {stage} failed; continuing without TEE"
    );
    crate::keystore::tee_integration::clear_active_runtime();
    Ok(None)
}

/// A committed N3 transaction retires every witness variant, even when its
/// encrypted submission never appeared in the public pool.
struct TeeCommitCleanup(std::sync::Weak<crate::keystore::tee_integration::TeeRuntime>);

impl neo_system::events::handlers::CommittedHandler for TeeCommitCleanup {
    fn needs_runtime_block_cache_on_commit(&self) -> bool {
        false
    }

    fn blockchain_committed_handler(
        &self,
        _: Option<&NeoSystem>,
        block: &neo_protocol::payloads::Block,
    ) {
        if block.transactions.is_empty() {
            return;
        }
        let Some(runtime) = self.0.upgrade() else {
            return;
        };
        if runtime.mempool.is_empty() {
            return;
        }
        for tx in &block.transactions {
            let hash = tx.hash().to_array();
            if runtime.mempool.contains(&hash) {
                runtime.mempool.remove_transaction(&hash);
            }
        }
    }
}

fn install_tee_mempool_bridge(
    system: &NeoSystem,
    runtime: &Arc<crate::keystore::tee_integration::TeeRuntime>,
) -> Result<()> {
    if system.get_service::<TeeCommitCleanup>()?.is_some() {
        bail!("TEE mempool bridge already installed");
    }
    let cleanup = Arc::new(TeeCommitCleanup(Arc::downgrade(runtime)));
    system.register_committed_handler(cleanup.clone())?;
    system.add_service::<TeeCommitCleanup, _>(cleanup)?;

    // Encrypted intake has its own lifecycle. Public additions are not
    // re-sealed and public evictions cannot discard an unrevealed submission
    // sharing the unsigned hash. Proposal review retires exact resolved bytes.
    if runtime.privacy_enabled() {
        return Ok(());
    }

    let mempool = system.mempool();
    let mut guard = mempool.lock();

    // With privacy off the TEE pool mirrors public additions and removals.
    let existing_added = guard.transaction_added.take();
    let runtime_for_added = Arc::downgrade(runtime);
    guard.transaction_added = Some(Box::new(move |pool, tx| {
        if let Some(handler) = &existing_added {
            handler(pool, tx);
        }

        let Some(runtime) = runtime_for_added.upgrade() else {
            return;
        };

        let mut sender = [0u8; 20];
        if let Some(script_hash) = tx.sender() {
            sender.copy_from_slice(script_hash.as_bytes().as_ref());
        }

        if let Err(err) = runtime.mempool.add_transaction(
            tx.hash().to_array(),
            tx.to_bytes(),
            tx.network_fee(),
            tx.system_fee(),
            sender,
        ) {
            let duplicate = matches!(
                &err,
                neo_keystore::tee::TeeError::Other(message) if message.contains("already in pool")
            );
            if !duplicate {
                warn!(
                    target: "neo::tee",
                    tx_hash = %tx.hash(),
                    error = %err,
                    "failed to mirror transaction into TEE mempool"
                );
            }
        }
    }));

    let existing_removed = guard.transaction_removed.take();
    let runtime_for_removed = Arc::downgrade(runtime);
    guard.transaction_removed = Some(Box::new(move |pool, args| {
        if let Some(handler) = &existing_removed {
            handler(pool, args);
        }

        let Some(runtime) = runtime_for_removed.upgrade() else {
            return;
        };
        for tx in &args.transactions {
            runtime.mempool.remove_transaction(&tx.hash().to_array());
        }
    }));
    Ok(())
}

#[cfg(feature = "tee")]
pub(crate) fn maybe_enable_tee_wallet(
    cli: &NodeCli,
    node_config: &NodeConfig,
    rpc_server: &Option<Arc<ParkingRwLock<RpcServer>>>,
    wallet_provider: Option<&Arc<NodeWalletProvider>>,
    system: &Arc<NeoSystem>,
    tee_runtime: Option<&Arc<crate::keystore::tee_integration::TeeRuntime>>,
    hsm_wallet_enabled: bool,
) -> Result<bool> {
    if hsm_wallet_enabled {
        if tee_runtime.is_some() {
            warn!(
                target: "neo::tee",
                "TEE runtime is enabled but HSM wallet is active; skipping TEE wallet adapter"
            );
        }
        return Ok(false);
    }

    let Some(runtime) = tee_runtime else {
        return Ok(false);
    };

    if rpc_server.is_none() && wallet_provider.is_none() {
        warn!(
            target: "neo::tee",
            "TEE wallet requested but neither RPC nor wallet provider is active; skipping"
        );
        return Ok(false);
    }

    let wallet_path = resolve_tee_wallet_path(cli, node_config);
    let wallet = neo_keystore::tee::wallet_adapter::TeeWalletAdapter::from_wallet_provider(
        &runtime.wallet_provider,
        Arc::new(system.settings().clone()),
        &wallet_path,
    )
    .context("failed to build TEE wallet adapter")?;

    let wallet_arc: Arc<dyn CoreWallet> = Arc::new(wallet);
    if let Some(provider) = wallet_provider {
        provider.set_wallet(Some(wallet_arc.clone()));
    }
    if !crate::startup::cli::rpc_wallet_disabled(cli)
        && let Some(server) = rpc_server
    {
        server.write().set_wallet(Some(wallet_arc));
    }

    info!(
        target: "neo::tee",
        path = %wallet_path.display(),
        "TEE wallet adapter enabled for signing"
    );
    Ok(true)
}
#[cfg(feature = "tee")]
fn resolve_tee_wallet_path(cli: &NodeCli, node_config: &NodeConfig) -> PathBuf {
    if let Some(path) = cli.wallet.clone() {
        if cli.wallet_password.is_some()
            || cli.wallet_password_file.is_some()
            || node_config.unlock_wallet.password.is_some()
        {
            warn!(
                target: "neo::tee",
                "wallet password settings are ignored for TEE wallets"
            );
        }
        return path;
    }

    if node_config.unlock_wallet.is_active
        && let Some(path) = node_config.unlock_wallet.path.as_ref()
    {
        if node_config.unlock_wallet.password.is_some() {
            warn!(
                target: "neo::tee",
                "unlock_wallet.password is ignored for TEE wallets"
            );
        }
        return PathBuf::from(path);
    }

    cli.tee_data_path.join("wallet")
}
