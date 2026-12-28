//! CLI argument override application.

use crate::cli::NodeCli;
use crate::config::{NodeConfig, NodeRole};
use crate::startup::services::read_labeled_secret_file;
use anyhow::Result;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

const SYSTEMD_RPC_PASS_CREDENTIAL: &str = "neo_rpc_pass";
const SYSTEMD_RPC_TLS_PASS_CREDENTIAL: &str = "neo_rpc_tls_cert_password";

/// RPC methods that `--rpc-hardened` adds to `rpc.disabled_methods`.
///
/// The RPC server refuses a request whose whole method name equals a disabled
/// name, ignoring ASCII case; there is no prefix or pattern matching. An entry
/// that is not the name of a registered handler therefore disables nothing.
///
/// `calculatenetworkfee` is the one protected method left out on purpose: it is
/// a read-only estimate that works without an opened wallet.
const HARDENED_DISABLED_METHODS: &[&str] = &[
    "openwallet",
    "closewallet",
    "listplugins",
    "dumpprivkey",
    "importprivkey",
    "getnewaddress",
    "getwalletbalance",
    "getwalletunclaimedgas",
    "listaddress",
    "sendfrom",
    "sendtoaddress",
    "sendmany",
    "canceltransaction",
    "sendrawtransaction",
    "relay",
    "submitblock",
    "sign",
    "signmsg",
    "startconsensus",
];

/// RPC methods that `--rpc-exchange` adds to `rpc.disabled_methods`.
///
/// Disables all node-side wallet, signing, plugin-inspection, consensus, and
/// block-submission methods while keeping `sendrawtransaction`,
/// `calculatenetworkfee`, `invokescript`, `invokefunction`, and all read /
/// indexer RPCs available for offline HSM/MPC exchange custody pipelines.
const EXCHANGE_DISABLED_METHODS: &[&str] = &[
    "openwallet",
    "closewallet",
    "listplugins",
    "dumpprivkey",
    "importprivkey",
    "getnewaddress",
    "getwalletbalance",
    "getwalletunclaimedgas",
    "listaddress",
    "sendfrom",
    "sendtoaddress",
    "sendmany",
    "canceltransaction",
    "sign",
    "signmsg",
    "startconsensus",
    "submitblock",
];

/// Returns `true` when CLI flags prohibit attaching any wallet to the RPC server.
pub(crate) const fn rpc_wallet_disabled(cli: &NodeCli) -> bool {
    #[cfg(feature = "admin")]
    if cli.admin_signing {
        return true;
    }
    cli.rpc_hardened
        || cli.rpc_exchange
        || matches!(
            cli.role,
            Some(
                NodeRole::Oracle
                    | NodeRole::Consensus
                    | NodeRole::Candidate
                    | NodeRole::Council
                    | NodeRole::StateValidator
            )
        )
}

/// A one-shot bootstrap cannot silently replace an administrator's pins.
pub(super) fn check_ncsp_overrides(
    config: &NodeConfig,
    package: Option<[u8; 32]>,
    policy: Option<&Path>,
    trusted_state_root: Option<&str>,
) -> Result<()> {
    if let (Some(cli_pin), Some(profile_pin)) = (package, config.fast_sync.package_sha256)
        && cli_pin != profile_pin
    {
        anyhow::bail!("--ncsp-package-sha256 conflicts with fast_sync.package_sha256");
    }
    if let (Some(cli_policy), Some(profile_policy)) =
        (policy, config.fast_sync.ncsp_policy.as_deref())
        && cli_policy != profile_policy
    {
        anyhow::bail!("--ncsp-policy conflicts with fast_sync.ncsp_policy");
    }
    crate::sync::ncsp::resolve_trusted_state_root(
        trusted_state_root,
        config.fast_sync.trusted_state_root.as_deref(),
    )?;
    Ok(())
}

/// Resolve role-implied flags before applying the same overrides as legacy CLI users.
pub(crate) fn apply_deployment_overrides(cli: &mut NodeCli, config: &mut NodeConfig) -> Result<()> {
    if config.role != Some(NodeRole::NeoFs)
        && (config.neofs_node.is_some()
            || cli.neofs_config.is_some()
            || cli.neofs_binary.is_some()
            || cli.neofs_wallet_pass_file.is_some())
    {
        anyhow::bail!(
            "NeoFS storage node options require --role neofs. Use --neofs-sync for N3 archive imports"
        );
    }
    if (config.network.private_committee.is_some() || config.role.is_some())
        && cli.network_magic.is_some()
        && cli.network_magic != config.network.network_magic
    {
        anyhow::bail!("cannot override network_magic after resolving a role or private committee");
    }
    #[cfg(feature = "admin")]
    {
        cli.role_from_profile |= cli.role.is_none() && config.role.is_some();
    }
    cli.role = config.role;
    if let Some(key) = &cli.role_public_key {
        config.role_public_key = Some(key.clone());
    }
    cli.rpc_exchange |= cli.role == Some(NodeRole::Exchange);
    cli.rpc_hardened |= cli.role == Some(NodeRole::Rpc);
    if cli.rpc_hardened && cli.rpc_exchange {
        anyhow::bail!(
            "--rpc-hardened and --rpc-exchange are mutually exclusive, including role defaults"
        );
    }
    if cli.rpc_exchange
        && cli
            .role
            .is_some_and(|r| !matches!(r, NodeRole::Exchange | NodeRole::Archive | NodeRole::Full))
    {
        anyhow::bail!("--rpc-exchange cannot be combined with this role");
    }
    check_ncsp_overrides(
        config,
        cli.ncsp_package_sha256,
        cli.ncsp_policy.as_deref(),
        cli.trusted_state_root.as_deref(),
    )?;
    apply_cli_overrides(cli, config);
    config.fast_sync.validate_package_pin()?;
    if config.fast_sync.package_sha256.is_some() && config.role == Some(NodeRole::NeoFs) {
        anyhow::bail!("NCSP package pins require an N3 ledger, not a NeoFS storage node");
    }
    resolve_role_paths(config);
    Ok(())
}

/// Explicit downloads run on every launch. A local import takes precedence,
/// and a source_url alone only selects the source for an eligible bootstrap.
pub(super) fn explicit_fast_sync(cli: &NodeCli, config: &NodeConfig) -> bool {
    !cli.no_fast_sync
        && cli.import_acc.is_none()
        && cli.import_ncsp.is_none()
        && (cli.fast_sync
            || config.fast_sync.enabled
            || config
                .fast_sync
                .url
                .as_deref()
                .is_some_and(|url| !url.trim().is_empty()))
}

pub(super) fn local_ncsp_import(cli: &NodeCli, work_dir: &Path) -> bool {
    cli.import_ncsp.is_some()
        || cli.import_acc.as_deref().is_some_and(|path| {
            crate::sync::ncsp::is_ncsp_file(&work_dir.join(path)).unwrap_or(false)
        })
}

/// Keep the same storage requirements in configuration checks, service
/// planning and execution. Local files can still be used for memory-only tests.
pub(super) fn validate_download_storage(
    mode: &str,
    backend: Option<&str>,
    storage_path: Option<&str>,
) -> Result<()> {
    if crate::config::uses_memory(backend) {
        let backend = backend.filter(|name| !name.is_empty()).unwrap_or("memory");
        anyhow::bail!(
            "{mode} requires a persistent storage backend (mdbx; configured '{backend}')"
        );
    }
    if storage_path.is_none_or(|path| path.trim().is_empty()) {
        anyhow::bail!("{mode} requires a storage path (--storage or [storage.path])");
    }
    Ok(())
}

/// A trusted index import must not silently take the ACC/NeoFS archive path.
/// The importer verifies the actual version and operator signature.
pub(super) fn validate_indexed_bootstrap(
    cli: &NodeCli,
    config: &NodeConfig,
    work_dir: &Path,
) -> Result<()> {
    config.fast_sync.validate_package_pin()?;
    if !config.fast_sync.trust_indexes {
        return Ok(());
    }
    crate::sync::ncsp::indexed::check_local_policy(config, work_dir)?;
    // Only a requested local import needs the original file. A restart checks
    // the installed snapshot source instead. The importer rechecks the bytes.
    if config.fast_sync.ncsp_policy.is_some()
        && let Some(path) = cli.import_ncsp.as_ref().or(cli.import_acc.as_ref())
        && crate::sync::ncsp::peek_ncsp_version(&work_dir.join(path))?
            != Some(crate::sync::ncsp::indexed::VERSION)
    {
        anyhow::bail!("NCSP policy requires an indexed NCSP v4 package");
    }
    if cli.import_ncsp.is_none() && cli.import_acc.is_none() {
        if cli.neofs_sync || config.neofs_sync.enabled {
            anyhow::bail!("trusted NCSP indexes cannot be imported from a NeoFS block archive");
        }
        // Preserve a dormant TOML policy when downloads are disabled. A local
        // package still requires its configured indexes with --no-fast-sync.
        if !config.fast_sync.auto
            && !explicit_fast_sync(cli, config)
            && config.fast_sync.package_sha256.is_none()
        {
            if cli.trust_ncsp_indexes {
                anyhow::bail!("--trust-ncsp-indexes requires a local NCSP import or fast sync");
            }
            return Ok(());
        }
    }
    // Index restoration uses the services actually attached to the system.
    // A network mismatch would silently omit explicitly requested StateReads.
    if let Some(reads) = config.state_reads.as_ref().filter(|s| s.enabled) {
        if reads.persist == Some(false) {
            anyhow::bail!(
                "indexed NCSP requires state_reads.persist = true when StateReads is enabled"
            );
        }
        if let Some(network) = reads.network
            && network != config.protocol_settings().network
        {
            anyhow::bail!("state_reads.network must match the target network for indexed NCSP");
        }
    }
    if explicit_fast_sync(cli, config) {
        validate_download_storage(
            "fast sync",
            config.storage_backend(),
            config.storage.path.as_deref(),
        )?;
        crate::sync::fast_sync::check_indexed_download(
            &config.fast_sync,
            config.protocol_settings().network,
        )?;
    }
    if let Some(path) = cli.import_acc.as_deref()
        && !crate::sync::ncsp::is_ncsp_file(&work_dir.join(path))?
    {
        anyhow::bail!(
            "trusted indexes require an operator-signed NCSP v4 package, not a regular .acc file"
        );
    }
    Ok(())
}

/// A repeated launch cannot complete this bootstrap after its first success.
/// Keep this distinct from transient storage or download errors.
#[derive(Debug, thiserror::Error)]
#[error(
    "a fixed NCSP snapshot cannot be imported on every restart. Run the bootstrap separately with --import-only, then remove the fixed import path or URL before starting a service or using --supervise or --autoupgrade"
)]
pub(crate) struct FixedNcspBootstrap;

pub(super) fn check_restartable_bootstrap(
    local_ncsp: bool,
    url: Option<&str>,
    trust_indexes: bool,
) -> Result<()> {
    if local_ncsp
        || url.is_some_and(|url| {
            // Match fast_sync::resolve_download_target. Catalogs can skip an
            // already imported tip. All other trusted URLs are fixed NCSP inputs.
            let path = url::Url::parse(url).map_or_else(
                |_| {
                    url.split(['?', '#'])
                        .next()
                        .unwrap_or(url)
                        .to_ascii_lowercase()
                },
                |parsed| parsed.path().to_ascii_lowercase(),
            );
            path.ends_with(".ncsp") || (trust_indexes && !path.ends_with(".json"))
        })
    {
        anyhow::bail!(FixedNcspBootstrap);
    }
    Ok(())
}

/// Service planning checks repeatable inputs without consulting the live store.
pub(crate) fn validate_service_bootstrap(
    cli: &NodeCli,
    config: &NodeConfig,
    work_dir: &Path,
) -> Result<()> {
    validate_indexed_bootstrap(cli, config, work_dir)?;
    let url = explicit_fast_sync(cli, config).then(|| {
        crate::sync::fast_sync::effective_fast_sync_url(
            &config.fast_sync,
            config
                .network
                .network_magic
                .unwrap_or(neo_primitives::constants::MAINNET_MAGIC),
        )
    });
    check_restartable_bootstrap(
        local_ncsp_import(cli, work_dir),
        url,
        config.fast_sync.trust_indexes,
    )
}

pub(crate) fn resolve_role_paths(config: &mut NodeConfig) {
    if let Some(path) = config.storage.path.as_deref() {
        if config.role == Some(NodeRole::Exchange)
            && config
                .storage
                .backend
                .as_deref()
                .is_some_and(|b| !b.eq_ignore_ascii_case("memory"))
        {
            config
                .mempool
                .get_or_insert_default()
                .persistence_path
                .get_or_insert_with(|| {
                    PathBuf::from(path)
                        .join("mempool.bin")
                        .to_string_lossy()
                        .into_owned()
                });
        }
        if matches!(config.role, Some(NodeRole::Consensus | NodeRole::Candidate))
            && let Some(dbft) = config.dbft.as_mut().filter(|s| s.enabled)
        {
            dbft.recovery_logs.get_or_insert_with(|| {
                PathBuf::from(path)
                    .join("ConsensusState")
                    .to_string_lossy()
                    .into_owned()
            });
        }
    }
}
/// Legacy memtable auto-tuning hook retained as a no-op now that
/// `MDBX + StaticFiles` is the sole persistent storage backend.
pub(crate) fn apply_import_memtable_default(
    _cli: &NodeCli,
    _node_config: &mut NodeConfig,
) -> Option<u64> {
    None
}

pub(crate) fn apply_cli_overrides(cli: &NodeCli, node_config: &mut NodeConfig) {
    if let Some(path) = &cli.storage {
        node_config.storage.path = Some(path.to_string_lossy().to_string());
    }
    if let Some(magic) = cli.network_magic {
        node_config.network.network_magic = Some(magic);
    }
    if let Some(port) = cli.listen_port {
        node_config.p2p.listen_port = Some(port);
    }
    if !cli.seed_nodes.is_empty() {
        node_config.p2p.seed_nodes.clone_from(&cli.seed_nodes);
    }
    if let Some(max_conn) = cli.max_connections {
        node_config.p2p.max_connections = Some(max_conn);
    }
    if let Some(min_conn) = cli.min_connections {
        node_config.p2p.min_desired_connections = Some(min_conn);
    }
    if let Some(max_per_address) = cli.max_connections_per_address {
        node_config.p2p.max_connections_per_address = Some(max_per_address);
    }
    if let Some(limit) = cli.broadcast_history_limit {
        node_config.p2p.broadcast_history_limit = Some(limit);
    }
    if cli.disable_compression {
        node_config.p2p.enable_compression = Some(false);
    }
    if let Some(seconds) = cli.block_time {
        node_config.blockchain.block_time = Some(seconds.saturating_mul(1_000));
    }
    if let Some(backend) = &cli.backend {
        node_config.storage.backend = Some(backend.clone());
    }
    if let Some(bind) = &cli.rpc_bind {
        node_config.rpc.bind_address = Some(bind.clone());
    }
    if let Some(port) = cli.rpc_port {
        node_config.rpc.port = Some(port);
    }
    if cli.rpc_disable_cors {
        node_config.rpc.cors_enabled = Some(false);
    }
    if let Some(user) = &cli.rpc_user {
        node_config.rpc.rpc_user = Some(Zeroizing::new(user.clone()));
    }
    if let Some(pass) = &cli.rpc_pass {
        node_config.rpc.rpc_pass = Some(Zeroizing::new(pass.clone()));
    }
    if cli.rpc_user.is_some() || cli.rpc_pass.is_some() {
        node_config.rpc.auth_enabled = true;
    }
    if let Some(cert) = &cli.rpc_tls_cert {
        node_config.rpc.tls_cert_file = Some(cert.clone());
    }
    if let Some(cert_pass) = &cli.rpc_tls_cert_password {
        node_config.rpc.tls_cert_password = Some(Zeroizing::new(cert_pass.clone()));
    }
    if let Some(path) = &cli.logging_path {
        node_config.logging.file_path = Some(path.clone());
    }
    if let Some(level) = &cli.logging_level {
        node_config.logging.level = Some(level.clone());
    }
    if let Some(format) = &cli.logging_format {
        node_config.logging.format = Some(format.clone());
    }
    if cli.storage_read_only {
        node_config.storage.read_only = Some(true);
    }
    if !cli.rpc_allow_origins.is_empty() {
        node_config
            .rpc
            .allow_origins
            .clone_from(&cli.rpc_allow_origins);
    }
    if !cli.rpc_allowed_ips.is_empty() {
        node_config.rpc.allowed_ips.clone_from(&cli.rpc_allowed_ips);
    }
    if !cli.rpc_disabled_methods.is_empty() {
        node_config
            .rpc
            .disabled_methods
            .clone_from(&cli.rpc_disabled_methods);
    }
    if rpc_wallet_disabled(cli) {
        node_config.rpc.cors_enabled = Some(false);
        node_config.rpc.auth_enabled |= cli.rpc_hardened || cli.rpc_exchange;
        node_config.rpc.allow_origins.clear();
        node_config.rpc.wallet_directory = Some(String::new());
        let disabled = &mut node_config.rpc.disabled_methods;
        let devnet_relay = cli.devnet_member
            && node_config.network.private_committee.is_some()
            && node_config.role == Some(NodeRole::Consensus)
            && !cli.rpc_hardened;
        let methods = if cli.rpc_exchange || devnet_relay {
            EXCHANGE_DISABLED_METHODS
        } else {
            HARDENED_DISABLED_METHODS
        };
        for &method in methods {
            if !disabled.iter().any(|m| m.eq_ignore_ascii_case(method)) {
                disabled.push(method.to_string());
            }
        }
        #[cfg(feature = "admin")]
        if cli.admin_signing {
            for method in [
                "experimental_agentpolicyregister",
                "experimental_agentpolicyrevoke",
                "experimental_agentpolicyevaluate",
                "experimental_agentpolicyaudit",
            ] {
                if !disabled.iter().any(|m| m.eq_ignore_ascii_case(method)) {
                    disabled.push(method.to_owned());
                }
            }
        }
    }
    node_config.fast_sync.trust_indexes |= cli.trust_ncsp_indexes;
    node_config.fast_sync.package_sha256 = cli
        .ncsp_package_sha256
        .or(node_config.fast_sync.package_sha256);
    if cli.ncsp_policy.is_some() {
        node_config
            .fast_sync
            .ncsp_policy
            .clone_from(&cli.ncsp_policy);
    }
    if cli.fast_sync && !cli.no_fast_sync {
        node_config.fast_sync.enabled = true;
    }
    if cli.no_fast_sync {
        node_config.fast_sync.auto = false;
        node_config.fast_sync.enabled = false;
    }
    if !cli.no_fast_sync
        && let Some(url) = cli.fast_sync_url.as_deref()
    {
        let trimmed = url.trim();
        if !trimmed.is_empty() {
            node_config.fast_sync.url = Some(trimmed.to_string());
            node_config.fast_sync.enabled = true;
        }
    }
    if cli.state_root || cli.state_root_path.is_some() || cli.state_root_full_state {
        let state = node_config
            .state_service
            .get_or_insert_with(Default::default);
        state.enabled = true;
        if let Some(path) = cli.state_root_path.as_ref() {
            state.path = Some(path.to_string_lossy().to_string());
        }
        if cli.state_root_full_state {
            state.full_state = Some(true);
        }
    }
    if let Some(mode) = cli.execution_mode.as_deref() {
        node_config.execution.mode = mode.to_string();
    }
    if cli.execution_serial {
        node_config.execution.parallel_enabled = false;
    }
    if let Some(md5) = cli.fast_sync_md5.as_deref() {
        let trimmed = md5.trim();
        if !trimmed.is_empty() {
            node_config.fast_sync.md5 = Some(trimmed.to_string());
        }
    }
    if let Some(connections) = cli.fast_sync_connections {
        node_config.fast_sync.connections = connections;
    }
    if cli.fast_sync_keep_package {
        node_config.fast_sync.keep_package = true;
    }
    if let Some(root) = cli.trusted_state_root.as_deref() {
        let trimmed = root.trim();
        if !trimmed.is_empty() {
            node_config.fast_sync.trusted_state_root = Some(trimmed.to_string());
        }
    }
}

fn resolve_secret_from_file_or_cred(
    explicit_file: Option<&std::path::Path>,
    has_inline: bool,
    cred_dir: Option<&std::ffi::OsStr>,
    cred_name: &str,
    label: &str,
) -> Result<Option<String>> {
    if let Some(path) = explicit_file {
        return read_labeled_secret_file(path, label).map(|s| Some(s.to_string()));
    }
    if has_inline {
        return Ok(None);
    }
    if let Some(dir) = cred_dir {
        let candidate = PathBuf::from(dir).join(cred_name);
        if candidate.is_file() {
            return read_labeled_secret_file(&candidate, label).map(|s| Some(s.to_string()));
        }
    }
    Ok(None)
}

/// Loads RPC basic-auth and TLS certificate passwords from `--*-file` flags
/// or systemd `$CREDENTIALS_DIRECTORY` without exposing secrets in process argv.
pub(crate) fn apply_rpc_secret_files(cli: &NodeCli, node_config: &mut NodeConfig) -> Result<()> {
    let cred_dir = std::env::var_os("CREDENTIALS_DIRECTORY");
    if let Some(pass) = resolve_secret_from_file_or_cred(
        cli.rpc_pass_file.as_deref(),
        cli.rpc_pass.is_some(),
        cred_dir.as_deref(),
        SYSTEMD_RPC_PASS_CREDENTIAL,
        "RPC password file",
    )? {
        node_config.rpc.rpc_pass = Some(Zeroizing::new(pass));
        node_config.rpc.auth_enabled = true;
    }
    if let Some(tls_pass) = resolve_secret_from_file_or_cred(
        cli.rpc_tls_cert_password_file.as_deref(),
        cli.rpc_tls_cert_password.is_some(),
        cred_dir.as_deref(),
        SYSTEMD_RPC_TLS_PASS_CREDENTIAL,
        "RPC TLS certificate password file",
    )? {
        node_config.rpc.tls_cert_password = Some(Zeroizing::new(tls_pass));
    }
    Ok(())
}

/// Returns deprecated plaintext secret flags present literally in `args`
/// (ignoring values supplied safely via environment variables or credential files).
pub(crate) fn detect_plaintext_cli_secret_flags(args: &[OsString]) -> Vec<&'static str> {
    const FLAGS: [(&str, &str); 4] = [
        ("--rpc-pass", "--rpc-pass-file"),
        ("--rpc-tls-cert-password", "--rpc-tls-cert-password-file"),
        ("--wallet-password", "--wallet-password-file"),
        ("--admin-token", "NEO_ADMIN_TOKEN"),
    ];
    let mut found = Vec::new();
    for arg in args {
        let Some(text) = arg.to_str() else {
            continue;
        };
        for (flag, replacement) in FLAGS {
            let matches_exact = text == flag;
            let matches_eq = text
                .strip_prefix(flag)
                .is_some_and(|rest| rest.starts_with('='));
            if (matches_exact || matches_eq) && !found.contains(&replacement) {
                found.push(replacement);
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consensus::rpc::RpcServerConsensus;
    use clap::Parser;
    use neo_rpc_server::{
        RpcServerApplicationLogs, RpcServerBlockchain, RpcServerNode, RpcServerOracle,
        RpcServerPrivacy, RpcServerSmartContract, RpcServerState, RpcServerTokensTracker,
        RpcServerUtilities, RpcServerWallet,
    };
    use std::collections::HashSet;

    #[test]
    fn conflicting_trusted_state_root_does_not_replace_the_profile_pin() {
        let original = format!("123:0x{}", "ab".repeat(32));
        let mut config = NodeConfig::default();
        config.fast_sync.trusted_state_root = Some(original.clone());
        for other in [
            format!("124:0x{}", "ab".repeat(32)),
            format!("123:0x{}", "ac".repeat(32)),
            "123:invalid".into(),
            String::new(),
        ] {
            let mut cli = NodeCli::parse_from(["neo-node", "--trusted-state-root", &other]);
            let err = apply_deployment_overrides(&mut cli, &mut config).unwrap_err();
            assert!(format!("{err:#}").contains("trusted"), "{err:#}");
            assert_eq!(config.fast_sync.trusted_state_root, Some(original.clone()));
        }
        let equivalent = format!("123:{}", "AB".repeat(32));
        let mut cli = NodeCli::parse_from(["neo-node", "--trusted-state-root", &equivalent]);
        apply_deployment_overrides(&mut cli, &mut config).unwrap();
    }

    #[test]
    fn package_pin_requires_index_trust_and_never_overrides_a_conflicting_profile() {
        let digest = "ab".repeat(32);
        let profile = |pin: &str| -> Result<NodeConfig> {
            Ok(toml::from_str(&format!(
                "[fast_sync]\npackage_sha256 = '{pin}'"
            ))?)
        };
        for invalid in ["", "none", &"ab".repeat(33), &format!(" {digest}")] {
            assert!(profile(invalid).is_err());
        }
        let mut config = profile(&digest).unwrap();
        let mut cli = NodeCli::parse_from(["neo-node", "--no-fast-sync"]);
        assert!(apply_deployment_overrides(&mut cli, &mut config).is_err());
        let mut cli = NodeCli::parse_from([
            "neo-node",
            "--no-fast-sync",
            "--trust-ncsp-indexes",
            "--ncsp-package-sha256",
            &digest.to_ascii_uppercase(),
        ]);
        apply_deployment_overrides(&mut cli, &mut config).unwrap();
        validate_service_bootstrap(&cli, &config, Path::new("")).unwrap();
        assert_eq!(config.fast_sync.package_sha256, Some([0xab; 32]));
        cli.ncsp_package_sha256 = Some([0x24; 32]);
        let err = apply_deployment_overrides(&mut cli, &mut config).unwrap_err();
        assert!(err.to_string().contains("conflict"), "{err:#}");
        assert_eq!(config.fast_sync.package_sha256, Some([0xab; 32]));

        let mut trusted: NodeConfig = toml::from_str("[fast_sync]\ntrust_indexes = true").unwrap();
        let mut cli = NodeCli::parse_from(["neo-node", "--ncsp-package-sha256", &digest]);
        assert!(apply_deployment_overrides(&mut cli, &mut NodeConfig::default()).is_err());
        apply_deployment_overrides(&mut cli, &mut trusted).unwrap();
        assert_eq!(trusted.fast_sync.package_sha256, Some([0xab; 32]));
    }

    #[test]
    fn ncsp_policy_requires_all_merged_pins_and_a_single_file() {
        let digest = "ab".repeat(32);
        let root = format!("12:0x{}", "cd".repeat(32));
        let profile =
            format!("[fast_sync]\nncsp_policy = 'policy.json'\ntrusted_state_root = '{root}'");
        let mut config: NodeConfig = toml::from_str(&profile).unwrap();
        let mut cli = NodeCli::parse_from([
            "neo-node",
            "--check-config",
            "--trust-ncsp-indexes",
            "--ncsp-package-sha256",
            &digest,
            "--ncsp-policy",
            "policy.json",
            "--trusted-state-root",
            &root,
        ]);
        apply_deployment_overrides(&mut cli, &mut config).unwrap();
        let settings = &config.fast_sync;
        assert_eq!(
            settings.ncsp_policy.as_deref(),
            Some(Path::new("policy.json"))
        );
        assert_eq!(settings.package_sha256, Some([0xab; 32]));
        assert!(settings.trust_indexes);
        for missing in ["trust", "digest", "root", "empty", "blank"] {
            let mut incomplete = settings.clone();
            match missing {
                "trust" => incomplete.trust_indexes = false,
                "digest" => incomplete.package_sha256 = None,
                "root" => incomplete.trusted_state_root = None,
                "empty" => incomplete.ncsp_policy = Some(PathBuf::new()),
                _ => incomplete.ncsp_policy = Some("  ".into()),
            }
            assert!(incomplete.validate_package_pin().is_err(), "{missing}");
        }
        let dir = tempfile::tempdir().unwrap();
        cli.no_fast_sync = true;
        apply_deployment_overrides(&mut cli, &mut config).unwrap();
        let error = validate_indexed_bootstrap(&cli, &config, dir.path()).unwrap_err();
        assert!(format!("{error:#}").contains("NCSP policy"), "{error:#}");
        assert!(!dir.path().join("policy.json").exists());
        cli.ncsp_policy = Some("other.json".into());
        let err = apply_deployment_overrides(&mut cli, &mut config).unwrap_err();
        assert!(err.to_string().contains("conflict"));
        assert_eq!(
            config.fast_sync.ncsp_policy.as_deref(),
            Some(Path::new("policy.json"))
        );
        cli.ncsp_policy = None;
        config.role = Some(NodeRole::NeoFs);
        let err = apply_deployment_overrides(&mut cli, &mut config).unwrap_err();
        assert!(err.to_string().contains("NeoFS"), "{err:#}");
    }

    #[test]
    fn indexed_ncsp_policy_rejects_acc_without_disabling_magic_detection() {
        let dir = tempfile::tempdir().unwrap();
        let package = dir.path().join("chain.acc");
        let mut cli = NodeCli::parse_from(["neo-node", "--import-acc", "chain.acc"]);
        let mut config = NodeConfig::default();
        apply_cli_overrides(&cli, &mut config);
        assert!(!config.fast_sync.trust_indexes);
        std::fs::write(&package, [0, 0, 0, 0, 1, 0, 0, 0]).unwrap();
        validate_indexed_bootstrap(&cli, &config, dir.path()).unwrap();
        for flag in [false, true] {
            cli.trust_ncsp_indexes = flag;
            let mut config: NodeConfig =
                toml::from_str(&format!("[fast_sync]\ntrust_indexes = {}", !flag)).unwrap();
            apply_cli_overrides(&cli, &mut config);
            assert!(config.fast_sync.trust_indexes);
            std::fs::write(&package, [0, 0, 0, 0, 1, 0, 0, 0]).unwrap();
            let err = validate_indexed_bootstrap(&cli, &config, dir.path()).unwrap_err();
            assert!(err.to_string().contains("NCSP v4"));
            assert!(validate_service_bootstrap(&cli, &config, dir.path()).is_err());
            std::fs::write(&package, b"NCSP").unwrap();
            validate_indexed_bootstrap(&cli, &config, dir.path()).unwrap();
            // A fixed local NCSP is still a one-shot import, even under an ACC name.
            assert!(
                validate_service_bootstrap(&cli, &config, dir.path())
                    .unwrap_err()
                    .is::<FixedNcspBootstrap>()
            );
        }
    }

    #[test]
    fn indexed_ncsp_preserves_the_receiving_roles_enabled_indexes() {
        for role in [NodeRole::Exchange, NodeRole::Archive, NodeRole::Consensus] {
            let mut cli = NodeCli::parse_from([
                "neo-node",
                "--import-ncsp",
                "signed.ncsp",
                "--trust-ncsp-indexes",
            ]);
            let mut config = NodeConfig::parse_deployment("", Some("testnet"), Some(role)).unwrap();
            apply_deployment_overrides(&mut cli, &mut config).unwrap();
            validate_indexed_bootstrap(&cli, &config, Path::new("")).unwrap();
            let indexes = role != NodeRole::Consensus;
            assert_eq!(
                config.application_logs.as_ref().is_some_and(|s| s.enabled),
                indexes
            );
            assert_eq!(
                config.tokens_tracker.as_ref().is_some_and(|s| s.enabled),
                indexes
            );
            assert!(config.state_reads.as_ref().is_none_or(|s| !s.enabled));
        }
    }

    #[test]
    fn indexed_ncsp_requires_matching_persistent_state_reads_when_requested() {
        let dir = Path::new("");
        for (source, problem) in [("network = 1", "network"), ("persist = false", "persist")] {
            let profile = format!("[state_reads]\nenabled = true\n{source}");
            let mut config = NodeConfig::parse_deployment(&profile, Some("testnet"), None).unwrap();
            let cli = NodeCli::parse_from(["neo-node", "--import-ncsp", "signed.ncsp"]);
            // Ordinary NCSP imports keep their existing StateReads behavior.
            validate_indexed_bootstrap(&cli, &config, dir).unwrap();
            config.fast_sync.trust_indexes = true;
            let error = validate_indexed_bootstrap(&cli, &config, dir).unwrap_err();
            assert!(error.to_string().contains(problem), "{error}");
            let fast = NodeCli::parse_from(["neo-node", "--fast-sync"]);
            let error = validate_service_bootstrap(&fast, &config, dir).unwrap_err();
            assert!(error.to_string().contains(problem), "{error}");
            // The policy may stay in the profile while downloads are disabled.
            let offline = NodeCli::parse_from(["neo-node", "--no-fast-sync"]);
            apply_cli_overrides(&offline, &mut config);
            validate_indexed_bootstrap(&offline, &config, dir).unwrap();
            assert!(validate_indexed_bootstrap(&cli, &config, dir).is_err());
            config.state_reads.as_mut().unwrap().enabled = false;
            validate_indexed_bootstrap(&cli, &config, dir).unwrap();
        }
        let mut config = NodeConfig::parse_deployment(
            "[state_reads]\nenabled = true\n[fast_sync]\ntrust_indexes = true",
            Some("testnet"),
            None,
        )
        .unwrap();
        let network = config.protocol_settings().network;
        config.state_reads.as_mut().unwrap().network = Some(network);
        let cli = NodeCli::parse_from(["neo-node", "--fast-sync"]);
        validate_indexed_bootstrap(&cli, &config, dir).unwrap();
    }

    #[test]
    fn indexed_ncsp_policy_preserves_auto_and_no_fast_sync_local_imports() {
        let mut cli = NodeCli::parse_from(["neo-node", "--trust-ncsp-indexes"]);
        let mut config = NodeConfig::built_in_profile("mainnet").unwrap();
        apply_cli_overrides(&cli, &mut config);
        let dir = Path::new("");
        validate_indexed_bootstrap(&cli, &config, dir).unwrap();
        cli.no_fast_sync = true;
        apply_cli_overrides(&cli, &mut config);
        assert!(validate_indexed_bootstrap(&cli, &config, dir).is_err());
        cli.import_ncsp = Some("local.ncsp".into());
        validate_indexed_bootstrap(&cli, &config, dir).unwrap();
        assert!(config.fast_sync.trust_indexes);
    }

    #[test]
    fn indexed_ncsp_checks_explicit_download_storage_and_catalog_before_startup() {
        let mut cli = NodeCli::parse_from([
            "neo-node",
            "--check-config",
            "--trust-ncsp-indexes",
            "--fast-sync-url",
            "https://operator.example/catalog.json",
        ]);
        let mut config = NodeConfig::built_in_profile("mainnet").unwrap();
        apply_deployment_overrides(&mut cli, &mut config).unwrap();
        let d = Path::new("");
        for check in [validate_indexed_bootstrap, validate_service_bootstrap] {
            config.storage.backend = Some("memory".into());
            assert!(
                check(&cli, &config, d)
                    .unwrap_err()
                    .to_string()
                    .contains("persistent storage")
            );
            config.storage.backend = Some("mdbx".into());
            config.storage.path = None;
            assert!(
                check(&cli, &config, d)
                    .unwrap_err()
                    .to_string()
                    .contains("storage path")
            );
            config.storage.path = Some("ledger".into());
            check(&cli, &config, d).unwrap();
            config.network.network_magic = Some(55);
            assert!(
                check(&cli, &config, d)
                    .unwrap_err()
                    .to_string()
                    .contains("MainNet and TestNet")
            );
            config.network.network_magic = Some(neo_primitives::constants::MAINNET_MAGIC);
        }
        config.network.network_magic = Some(55);
        config.fast_sync.url = Some("https://operator.example/chain.ncsp".into());
        validate_indexed_bootstrap(&cli, &config, d).unwrap();
        config.storage.backend = Some("memory".into());
        config.fast_sync.url = Some("https://operator.example/catalog.json".into());
        cli.import_ncsp = Some("local.ncsp".into());
        validate_indexed_bootstrap(&cli, &config, d).unwrap();
        cli.import_ncsp = None;
        cli.no_fast_sync = true;
        config.fast_sync.package_sha256 = Some([1; 32]);
        validate_service_bootstrap(&cli, &config, d).unwrap();
    }

    #[test]
    fn indexed_ncsp_service_allows_catalogs_and_auto_but_not_fixed_packages() {
        let cli = NodeCli::parse_from(["neo-node", "--trust-ncsp-indexes"]);
        let mut config = NodeConfig::built_in_profile("mainnet").unwrap();
        apply_cli_overrides(&cli, &mut config);
        let dir = Path::new("");
        config.fast_sync.source_url = Some("https://example.invalid/tip.acc".into());
        validate_service_bootstrap(&cli, &config, dir).unwrap();
        config.fast_sync.url = Some("https://example.invalid/catalog.JSON?file=tip.acc".into());
        validate_service_bootstrap(&cli, &config, dir).unwrap();
        // Only a URL path identifies a catalog, never a hostname or query.
        config.fast_sync.url = Some("https://files.json?path=tip.ncsp".into());
        assert!(
            validate_service_bootstrap(&cli, &config, dir)
                .unwrap_err()
                .is::<FixedNcspBootstrap>()
        );
        for path in ["tip.acc?mode=json", "tip.NCSP", "download#x.json"] {
            config.fast_sync.url = Some(format!("https://example.invalid/{path}"));
            assert!(
                validate_service_bootstrap(&cli, &config, dir)
                    .unwrap_err()
                    .is::<FixedNcspBootstrap>()
            );
        }
    }

    /// Names of every handler the node can register on its RPC server: the sets
    /// of `start_rpc_server_if_enabled` and `install_privacy_rpc_endpoint`, plus
    /// the consensus handlers registered in `run`. Keyed like the server does.
    fn registrable_rpc_methods() -> HashSet<String> {
        [
            RpcServerNode::register_handlers(),
            RpcServerBlockchain::register_handlers(),
            RpcServerUtilities::register_handlers(),
            RpcServerSmartContract::register_handlers(),
            RpcServerWallet::register_handlers(),
            RpcServerApplicationLogs::register_handlers(),
            RpcServerState::register_handlers(),
            RpcServerTokensTracker::register_handlers(),
            RpcServerOracle::register_handlers(),
            RpcServerPrivacy::register_handlers(),
            RpcServerConsensus::register_handlers(),
        ]
        .into_iter()
        .flatten()
        .map(|handler| handler.descriptor().name.to_ascii_lowercase())
        .collect()
    }

    #[test]
    fn hardened_disabled_methods_are_registrable_rpc_methods() {
        let registrable = registrable_rpc_methods();
        let unknown: Vec<&str> = HARDENED_DISABLED_METHODS
            .iter()
            .copied()
            .filter(|name| !registrable.contains(&name.to_ascii_lowercase()))
            .collect();

        assert!(
            unknown.is_empty(),
            "--rpc-hardened disables names that no RPC handler is registered under: {unknown:?}"
        );
    }

    #[test]
    fn exchange_disabled_methods_are_registrable_and_allow_sendrawtransaction() {
        let registrable = registrable_rpc_methods();
        let unknown: Vec<&str> = EXCHANGE_DISABLED_METHODS
            .iter()
            .copied()
            .filter(|name| !registrable.contains(&name.to_ascii_lowercase()))
            .collect();
        assert!(
            unknown.is_empty(),
            "--rpc-exchange disables names that no RPC handler is registered under: {unknown:?}"
        );
        assert!(
            !EXCHANGE_DISABLED_METHODS
                .iter()
                .any(|m| m.eq_ignore_ascii_case("sendrawtransaction")),
            "--rpc-exchange must keep sendrawtransaction enabled for offline HSM/MPC withdrawals"
        );
        assert!(
            EXCHANGE_DISABLED_METHODS
                .iter()
                .any(|m| m.eq_ignore_ascii_case("openwallet"))
                && EXCHANGE_DISABLED_METHODS
                    .iter()
                    .any(|m| m.eq_ignore_ascii_case("signmsg")),
            "--rpc-exchange must disable node-side wallet and signing RPCs"
        );

        let cli = NodeCli::parse_from([
            "neo-node",
            "--rpc-exchange",
            "--rpc-allowed-ips",
            "127.0.0.1,10.20.0.0/16",
        ]);
        let mut cfg = NodeConfig::default();
        apply_cli_overrides(&cli, &mut cfg);
        assert!(cfg.rpc.auth_enabled);
        assert_eq!(cfg.rpc.cors_enabled, Some(false));
        assert_eq!(cfg.rpc.wallet_directory.as_deref(), Some(""));
        assert_eq!(cfg.rpc.allowed_ips, vec!["127.0.0.1", "10.20.0.0/16"]);
        assert!(rpc_wallet_disabled(&cli));
    }

    #[test]
    fn rpc_hardened_appends_its_methods_to_the_configured_ones() {
        let cli = NodeCli::parse_from([
            "neo-node",
            "--rpc-disabled-methods",
            "SendRawTransaction,getpeers",
            "--rpc-hardened",
        ]);
        let mut node_config = NodeConfig::default();

        apply_cli_overrides(&cli, &mut node_config);

        let mut expected = vec!["SendRawTransaction", "getpeers"];
        expected.extend(
            HARDENED_DISABLED_METHODS
                .iter()
                .copied()
                .filter(|name| *name != "sendrawtransaction"),
        );
        assert_eq!(node_config.rpc.disabled_methods, expected);
        assert_eq!(node_config.rpc.cors_enabled, Some(false));
        assert!(node_config.rpc.auth_enabled);
        assert!(node_config.rpc.allow_origins.is_empty());
    }

    #[test]
    fn rpc_credentials_flags_enable_rpc_auth() {
        for args in [
            vec!["neo-node", "--rpc-user", "alice"],
            vec!["neo-node", "--rpc-pass", "s3cr3t"],
            vec!["neo-node", "--rpc-user", "alice", "--rpc-pass", "s3cr3t"],
        ] {
            let cli = NodeCli::parse_from(args);
            let mut node_config = NodeConfig::default();
            assert!(!node_config.rpc.auth_enabled);
            apply_cli_overrides(&cli, &mut node_config);
            assert!(node_config.rpc.auth_enabled);
        }
    }

    #[test]
    fn rpc_secret_files_and_plaintext_argv_detector_work() {
        let dir = tempfile::tempdir().expect("tempdir");
        let rpc_pass_path = dir.path().join("neo_rpc_pass");
        let tls_pass_path = dir.path().join("neo_rpc_tls_cert_password");
        std::fs::write(&rpc_pass_path, "rpc-file-secret\n").expect("write rpc pass");
        std::fs::write(&tls_pass_path, "tls-file-secret\n").expect("write tls pass");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&rpc_pass_path, std::fs::Permissions::from_mode(0o600))
                .expect("chmod rpc pass");
            std::fs::set_permissions(&tls_pass_path, std::fs::Permissions::from_mode(0o600))
                .expect("chmod tls pass");
        }

        let cli = NodeCli::parse_from([
            "neo-node",
            "--rpc-pass-file",
            rpc_pass_path.to_str().unwrap(),
            "--rpc-tls-cert-password-file",
            tls_pass_path.to_str().unwrap(),
        ]);
        let mut cfg = NodeConfig::default();
        apply_rpc_secret_files(&cli, &mut cfg).expect("load secret files");
        assert!(cfg.rpc.auth_enabled);
        assert_eq!(
            cfg.rpc.rpc_pass.as_deref().map(String::as_str),
            Some("rpc-file-secret")
        );
        assert_eq!(
            cfg.rpc.tls_cert_password.as_deref().map(String::as_str),
            Some("tls-file-secret")
        );

        let cred_loaded = resolve_secret_from_file_or_cred(
            None,
            false,
            Some(dir.path().as_os_str()),
            SYSTEMD_RPC_PASS_CREDENTIAL,
            "RPC password file",
        )
        .expect("cred dir lookup");
        assert_eq!(cred_loaded.as_deref(), Some("rpc-file-secret"));

        let args = vec![
            OsString::from("neo-node"),
            OsString::from("--rpc-pass=leaked"),
            OsString::from("--wallet-password"),
            OsString::from("also-leaked"),
            OsString::from("--wallet-password-file"),
            OsString::from("/safe/path"),
        ];
        assert_eq!(
            detect_plaintext_cli_secret_flags(&args),
            vec!["--rpc-pass-file", "--wallet-password-file"]
        );
    }

    #[test]
    fn import_memtable_default_is_a_noop_on_mdbx_only_builds() {
        let mut node_config = NodeConfig::default();
        node_config.storage.backend = Some("mdbx".to_string());
        let cli = NodeCli::parse_from(["neo-node", "--import-acc", "chain.acc"]);
        assert_eq!(apply_import_memtable_default(&cli, &mut node_config), None);
        assert_eq!(node_config.storage.write_buffer_size, None);
    }
}
