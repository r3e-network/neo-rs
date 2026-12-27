use crate::cli::NodeCli;
use crate::config::NodeConfig;
use crate::keystore::wallet_provider::NodeWalletProvider;
use anyhow::{Context, Result, bail};
use neo_rpc_server::RpcServer;
use neo_system::NeoSystem;
use neo_wallets::{Nep6Wallet, Wallet as CoreWallet, WalletProvider};
use parking_lot::RwLock as ParkingRwLock;
use std::{path::PathBuf, sync::Arc};
use tracing::{info, warn};

pub(crate) fn setup_wallet_provider(
    rpc_server: &Option<Arc<ParkingRwLock<RpcServer>>>,
    system: &Arc<NeoSystem>,
    provider: &Arc<NodeWalletProvider>,
) -> Result<()> {
    let provider_trait: Arc<dyn WalletProvider + Send + Sync> = provider.clone();
    system
        .attach_wallet_provider(provider_trait)
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .context("failed to attach wallet provider")?;

    if let Some(server) = rpc_server {
        let callback_provider = Arc::clone(provider);
        server
            .write()
            .set_wallet_change_callback(Some(Arc::new(move |wallet| {
                callback_provider.set_wallet(wallet);
            })));
        info!(target: "neo", "wallet provider enabled");
    } else {
        info!(
            target: "neo",
            "wallet provider enabled without RPC callback; wallet updates rely on local wallet loading"
        );
    }

    Ok(())
}
pub(crate) async fn maybe_enable_hsm_wallet(
    cli: &NodeCli,
    node_config: &NodeConfig,
    rpc_server: &Option<Arc<ParkingRwLock<RpcServer>>>,
    wallet_provider: Option<&Arc<NodeWalletProvider>>,
    system: &Arc<NeoSystem>,
) -> Result<bool> {
    #[cfg(feature = "hsm")]
    {
        if !cli.hsm {
            return Ok(false);
        }

        if rpc_server.is_none() && wallet_provider.is_none() {
            warn!(
                target: "neo",
                "HSM requested but neither RPC nor wallet provider is active; skipping HSM wallet"
            );
            return Ok(false);
        }

        if resolve_wallet_config(cli, node_config)?.is_some() {
            warn!(
                target: "neo",
                "HSM requested; ignoring NEP-6 wallet configuration to avoid conflicting signers"
            );
        }

        let runtime = crate::keystore::hsm_integration::initialize_hsm(
            cli,
            system.settings().address_version,
        )
        .await
        .context("failed to initialize HSM")?;
        crate::keystore::hsm_integration::print_hsm_status(&runtime);
        let wallet = neo_keystore::hsm::HsmWallet::from_runtime(
            runtime,
            Arc::new(system.settings().clone()),
        )
        .await
        .context("failed to build HSM wallet")?;
        let wallet_arc: Arc<dyn CoreWallet> = Arc::new(wallet);
        if let Some(provider) = wallet_provider {
            provider.set_wallet(Some(wallet_arc.clone()));
        }
        if !crate::startup::cli::rpc_wallet_disabled(cli)
            && let Some(server) = rpc_server
        {
            server.write().set_wallet(Some(wallet_arc));
        }
        Ok(true)
    }

    #[cfg(not(feature = "hsm"))]
    {
        let _ = (cli, node_config, rpc_server, wallet_provider, system);
        Ok(false)
    }
}
const MAX_CREDENTIAL_FILE_BYTES: u64 = 4096;
const SYSTEMD_WALLET_CREDENTIAL_NAME: &str = "neo_wallet_password";

/// Reads a single-line secret from `path` (bounded to 4 KiB) without leaking
/// secret bytes in error messages.
///
/// On Unix, refuses group/world-readable credential files (`mode & 0o077 != 0`).
/// Windows ACL inspection is not performed here (best-effort skip); protect
/// credential paths with OS ACLs separately.
pub(crate) fn read_labeled_secret_file(
    path: &std::path::Path,
    label: &str,
) -> Result<zeroize::Zeroizing<String>> {
    use std::io::Read as _;
    use zeroize::Zeroizing;
    let file = std::fs::File::open(path)
        .with_context(|| format!("failed to open {label} {}", path.display()))?;
    let meta = file
        .metadata()
        .with_context(|| format!("failed to stat {label} {}", path.display()))?;
    if !meta.is_file() {
        anyhow::bail!("{label} {} must be a regular file", path.display());
    }
    if meta.len() > MAX_CREDENTIAL_FILE_BYTES {
        anyhow::bail!(
            "{label} {} exceeds {MAX_CREDENTIAL_FILE_BYTES} bytes",
            path.display()
        );
    }
    refuse_insecure_secret_file_permissions(path, &meta, label)?;
    let mut raw_bytes = Zeroizing::new(Vec::new());
    file.take(MAX_CREDENTIAL_FILE_BYTES + 1)
        .read_to_end(&mut raw_bytes)
        .with_context(|| format!("failed to read {label} {}", path.display()))?;
    if raw_bytes.len() as u64 > MAX_CREDENTIAL_FILE_BYTES {
        anyhow::bail!(
            "{label} {} exceeds {MAX_CREDENTIAL_FILE_BYTES} bytes",
            path.display()
        );
    }
    let raw = Zeroizing::new(
        String::from_utf8(std::mem::take(&mut *raw_bytes))
            .with_context(|| format!("{label} {} is not valid UTF-8", path.display()))?,
    );
    let trimmed = raw
        .strip_suffix("\r\n")
        .or_else(|| raw.strip_suffix('\n'))
        .unwrap_or(&raw);
    if trimmed.is_empty() {
        anyhow::bail!("{label} {} is empty", path.display());
    }
    Ok(Zeroizing::new(trimmed.to_string()))
}

/// Rejects Unix credential files that are group- or world-accessible.
fn refuse_insecure_secret_file_permissions(
    path: &std::path::Path,
    meta: &std::fs::Metadata,
    label: &str,
) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode();
        if mode & 0o077 != 0 {
            anyhow::bail!(
                "{label} {} has insecure permissions {:o}; expected owner-only \
                 (mode & 0o077 == 0, e.g. 0600)",
                path.display(),
                mode & 0o777
            );
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (path, meta, label);
    }
    Ok(())
}

fn read_secret_file(path: &std::path::Path) -> Result<zeroize::Zeroizing<String>> {
    read_labeled_secret_file(path, "wallet password file")
}

fn resolve_cli_or_systemd_password(cli: &NodeCli) -> Result<Option<zeroize::Zeroizing<String>>> {
    if let Some(path) = cli.wallet_password_file.as_deref() {
        return read_secret_file(path).map(Some);
    }
    if let Some(pw) = cli.wallet_password.clone() {
        return Ok(Some(zeroize::Zeroizing::new(pw)));
    }
    if let Some(cred_dir) = std::env::var_os("CREDENTIALS_DIRECTORY") {
        let cred_path = PathBuf::from(cred_dir).join(SYSTEMD_WALLET_CREDENTIAL_NAME);
        if cred_path.is_file() {
            return read_secret_file(&cred_path).map(Some);
        }
    }
    Ok(None)
}

/// Council never reads wallet passwords during startup. The same path is
/// checked by the manual-signing preflight and used for the locked session.
pub(crate) fn council_wallet_path(cli: &NodeCli, config: &NodeConfig) -> Result<Option<PathBuf>> {
    #[cfg(feature = "hsm")]
    if cli.hsm {
        bail!("council supports only a locked NEP-6 wallet, not --hsm");
    }
    #[cfg(feature = "tee")]
    if cli.tee || cli.tee_auto {
        bail!("council supports only a locked NEP-6 wallet, not --tee or --tee-auto");
    }
    let path = if let Some(path) = &cli.wallet {
        path.clone()
    } else if config.unlock_wallet.is_active {
        PathBuf::from(
            config
                .unlock_wallet
                .path
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .context("council requires unlock_wallet.path when a wallet is attached")?,
        )
    } else {
        return Ok(None);
    };
    if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("db3"))
        || !path.is_file()
    {
        bail!("council requires an existing NEP-6 wallet file");
    }
    Ok(Some(path))
}

pub(crate) fn resolve_wallet_config(
    cli: &NodeCli,
    node_config: &NodeConfig,
) -> Result<Option<(PathBuf, zeroize::Zeroizing<String>)>> {
    if let Some(path) = cli.wallet.clone() {
        let password = resolve_cli_or_systemd_password(cli)?
            .or_else(|| node_config.unlock_wallet.password.clone())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "wallet password required (--wallet-password-file, --wallet-password, NEO_WALLET_PASSWORD, or $CREDENTIALS_DIRECTORY/neo_wallet_password)"
                )
            })?;
        return Ok(Some((path, password)));
    }

    if node_config.unlock_wallet.is_active {
        let path = node_config
            .unlock_wallet
            .path
            .clone()
            .ok_or_else(|| anyhow::anyhow!("unlock_wallet.path must be set when enabled"))?;
        // The profile never stores the password for admin-console-attached
        // wallets; operators supply it per boot via --wallet-password-file,
        // $CREDENTIALS_DIRECTORY/neo_wallet_password, or NEO_WALLET_PASSWORD
        // instead of persisting a secret to disk.
        let cli_password = resolve_cli_or_systemd_password(cli)?;
        let password = cli_password
            .or_else(|| node_config.unlock_wallet.password.clone())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "unlock_wallet.password must be set when enabled (or provided \
                     via --wallet-password-file / NEO_WALLET_PASSWORD / $CREDENTIALS_DIRECTORY/neo_wallet_password)"
                )
            })?;
        return Ok(Some((PathBuf::from(path), password)));
    }

    Ok(None)
}

pub(crate) fn maybe_open_wallet(
    cli: &NodeCli,
    node_config: &NodeConfig,
    rpc_server: &Option<Arc<ParkingRwLock<RpcServer>>>,
    wallet_provider: Option<&Arc<NodeWalletProvider>>,
    system: &Arc<NeoSystem>,
) -> Result<bool> {
    let Some((wallet_path, password)) = resolve_wallet_config(cli, node_config)? else {
        return Ok(false);
    };

    if rpc_server.is_none() && wallet_provider.is_none() {
        warn!(
            target: "neo",
            path = %wallet_path.display(),
            "wallet configured but neither RPC nor wallet provider is active; skipping wallet load"
        );
        return Ok(false);
    }

    if !wallet_path.exists() {
        bail!("wallet file not found: {}", wallet_path.display());
    }

    let settings = Arc::new(system.settings().clone());
    let wallet_arc = open_wallet_by_extension(&wallet_path, &password, settings)?;
    if let Some(provider) = wallet_provider {
        provider.set_wallet(Some(wallet_arc.clone()));
    }
    if !crate::startup::cli::rpc_wallet_disabled(cli)
        && let Some(server) = rpc_server
    {
        server.write().set_wallet(Some(wallet_arc.clone()));
    }

    if !crate::startup::cli::rpc_wallet_disabled(cli) && rpc_server.is_some() {
        info!(
            target: "neo",
            path = %wallet_path.display(),
            "wallet opened for RPC signing"
        );
    } else {
        info!(
            target: "neo",
            path = %wallet_path.display(),
            "wallet opened for local services"
        );
    }
    Ok(true)
}

pub(crate) fn open_wallet_by_extension(
    wallet_path: &std::path::Path,
    password: &str,
    settings: Arc<neo_protocol::ProtocolSettings>,
) -> Result<Arc<dyn CoreWallet>> {
    let wallet_path_str = wallet_path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("wallet path is not valid UTF-8"))?;
    let is_sqlite = wallet_path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("db3"));
    if is_sqlite {
        #[cfg(feature = "sqlite-wallet")]
        {
            let wallet = neo_wallets::SqliteWallet::open(wallet_path_str, password, settings)
                .map_err(|err| anyhow::anyhow!(err.to_string()))
                .context("failed to open SQLiteWallet (.db3)")?;
            return Ok(Arc::new(wallet));
        }
        #[cfg(not(feature = "sqlite-wallet"))]
        {
            let _ = (wallet_path_str, password, settings);
            bail!(
                "SQLiteWallet (.db3) support requires rebuilding neo-node with \
                 --features sqlite-wallet or --features full"
            );
        }
    }
    let wallet = Nep6Wallet::from_file(wallet_path_str, password, settings)
        .map_err(|err| anyhow::anyhow!(err.to_string()))
        .context("failed to open wallet")?;
    Ok(Arc::new(wallet))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "sqlite-wallet")]
    #[test]
    fn open_wallet_by_extension_opens_db3_sqlite_wallet() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("node.DB3");
        let db_str = db_path.to_str().expect("utf8");
        let settings = Arc::new(neo_protocol::ProtocolSettings::testnet());
        let created = neo_wallets::SqliteWallet::create(
            db_str,
            "pw123",
            Arc::clone(&settings),
            neo_wallets::ScryptParameters { n: 2, r: 1, p: 1 },
        )
        .expect("create");
        let sh = created
            .create_account(&[0x55u8; 32])
            .expect("acc")
            .script_hash();
        drop(created);

        let opened = open_wallet_by_extension(&db_path, "pw123", settings).expect("open db3");
        assert!(opened.contains(&sh));
    }

    #[test]
    fn read_secret_file_strips_single_newline_and_enforces_bounds() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lf = dir.path().join("pw_lf");
        std::fs::write(&lf, "s3cr3t\n").expect("write");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&lf, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        }
        assert_eq!(read_secret_file(&lf).expect("read lf").as_str(), "s3cr3t");

        let crlf = dir.path().join("pw_crlf");
        std::fs::write(&crlf, "s3cr3t!\r\n").expect("write");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&crlf, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        }
        assert_eq!(
            read_secret_file(&crlf).expect("read crlf").as_str(),
            "s3cr3t!"
        );

        let empty = dir.path().join("pw_empty");
        std::fs::write(&empty, "\n").expect("write");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&empty, std::fs::Permissions::from_mode(0o600))
                .expect("chmod");
        }
        assert!(read_secret_file(&empty).is_err());

        let big = dir.path().join("pw_big");
        std::fs::write(&big, vec![b'a'; (MAX_CREDENTIAL_FILE_BYTES + 1) as usize]).expect("write");
        assert!(read_secret_file(&big).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn read_secret_file_refuses_group_or_world_readable() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("pw_open");
        std::fs::write(&path, "s3cr3t\n").expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).expect("chmod");
        let err = read_secret_file(&path).expect_err("group-readable must fail");
        assert!(
            err.to_string().contains("insecure permissions"),
            "unexpected error: {err}"
        );

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o604)).expect("chmod");
        let err = read_secret_file(&path).expect_err("world-readable must fail");
        assert!(
            err.to_string().contains("insecure permissions"),
            "unexpected error: {err}"
        );

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        assert_eq!(
            read_secret_file(&path).expect("owner-only").as_str(),
            "s3cr3t"
        );
    }
}
