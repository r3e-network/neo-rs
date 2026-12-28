//! Offline audit, wallet inspection, MPT rebuild, and history prune helpers.

use super::*;

pub(super) fn decode_signed_le_u32(bytes: &[u8]) -> Option<u32> {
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

pub(super) fn check_onchain_hardfork_sentinel(system: &NeoSystem) -> Result<()> {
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

#[cfg(any(feature = "mdbx", test))]
pub(super) fn rebuild_mpt_for_store(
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
pub(super) fn verify_audit_log_file(path: &std::path::Path) -> Result<usize> {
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

pub(super) fn resolve_offline_wallet_password(
    password_file: Option<&std::path::Path>,
) -> Result<zeroize::Zeroizing<String>> {
    if let Some(path) = password_file {
        return crate::startup::services::read_labeled_secret_file(path, "wallet password file");
    }
    if let Some(cred_dir) = std::env::var_os("CREDENTIALS_DIRECTORY") {
        let cred_path = std::path::PathBuf::from(cred_dir).join("neo_wallet_password");
        if cred_path.is_file() {
            return crate::startup::services::read_labeled_secret_file(
                &cred_path,
                "wallet password file",
            );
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

pub(super) fn inspect_wallet_offline(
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
    let wallet =
        crate::startup::services::open_wallet_by_extension(wallet_path, password, settings)?;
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
pub(super) fn prune_storage_history_with_static_cfg(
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
