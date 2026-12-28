//! Operator actions served by the admin console.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use neo_cryptography::Hex;
use neo_execution::helper::Helper as ContractHelper;
use neo_keystore::signing::ALGORITHM_ECDSA_P256_SHA256;
use neo_p2p::p2p::{BanEntry, DEFAULT_BAN_DURATION};
use neo_primitives::UInt160;
use neo_protocol::ProtocolSettings;
use neo_rpc_server::admin::config_api::persist_document;
use neo_rpc_server::admin::{AdminAction, AdminActions, BanInfo, ConfigValidator, JsonValue};
use neo_system::NeoSystem;
use neo_wallets::{KeyPair, Nep6Wallet, Wallet as _, WalletAccount};
use serde_json::json;
use tracing::info;
use zeroize::Zeroizing;

use super::profile::{
    apply_fields, ensure_table, insert_default_model_limits, load_profile_text, read_for_change,
    required_str, set_field, toml_str_array, wallet_paths_match,
};
use super::reports::ACCOUNT_LISTING_CAP;
#[cfg(feature = "ai-diagnostics")]
use crate::ai_agent::AiAgentRuntime;
use crate::cli::NodeCli;
use crate::config::NodeConfig;
use crate::ops::store_stat::StoreStatController;
use crate::startup::ban_list_store::{configured_path, save_current_bans};
use crate::sync::backup::BackupController;

mod config_actions;
mod identity;
pub(super) use config_actions::configure_telemetry_action;

#[cfg(test)]
pub(super) fn configure_role_action(
    params: JsonValue,
    profile: &Path,
    validator: &ConfigValidator,
) -> Result<JsonValue, String> {
    config_actions::configure_role_action(params, profile, validator, &Default::default())
}

/// Minimum wallet password length enforced by wallet creation through the
/// console. NEP-2 accepts anything, but a trivial password would defeat the
/// encrypted wallet file's purpose.
const MIN_WALLET_PASSWORD_LEN: usize = 8;

/// Default signer service journal location when the operator picks none.
const DEFAULT_SIGNER_STATE_PATH: &str = "./data/signer-state.jsonl";

/// Purposes the console may bind to a generated signer configuration.
const ALLOWED_SIGN_PURPOSES: [&str; 4] =
    ["transaction", "consensus", "oracle_response", "state_root"];

pub(super) struct ActionPaths {
    general: Arc<Vec<PathBuf>>,
    backups: Vec<PathBuf>,
    ban_list_path: Option<PathBuf>,
}

impl ActionPaths {
    pub(super) fn new(profile: &Path, config: &NodeConfig, backup_root: Option<PathBuf>) -> Self {
        let storage = config
            .storage
            .path
            .as_deref()
            .filter(|_| super::persistent_storage(config))
            .map(Path::new);
        let general = build_admin_allowed_roots(profile, storage);
        let mut backups = general.clone();
        backups.extend(backup_root);
        Self {
            general: Arc::new(general),
            backups,
            ban_list_path: configured_path(config),
        }
    }
}

/// Operator actions served by the console: NEP-6 wallet creation and
/// inspection, `[unlock_wallet]` wiring, RPC credential rotation, signer
/// service configuration, role/telemetry section writes, on-demand AI
/// diagnostics, storage backups, store measurements, and peer bans. Every profile write reuses the console's
/// validate/backup/atomic-replace path, so a failed action never leaves a
/// half-written profile behind.
#[allow(clippy::too_many_arguments)]
pub(super) fn admin_actions(
    cli: &NodeCli,
    files: Arc<super::profile::ConsoleFiles>,
    council: Option<AdminAction>,
    transaction_signing: Option<neo_rpc_server::admin::AdminSigning>,
    protocol_settings: &ProtocolSettings,
    operator_pool: neo_rpc_server::admin::AdminMempool,
    validator: ConfigValidator,
    #[cfg(feature = "ai-diagnostics")] ai_agent_runtime: &Arc<AiAgentRuntime>,
    backup: Arc<BackupController>,
    store_stat: Arc<StoreStatController>,
    paths: ActionPaths,
) -> AdminActions {
    let system = Arc::clone(operator_pool.system());
    let settings = Arc::new(protocol_settings.clone());
    let deployment_identity = identity::Identity {
        role: cli.role,
        pinned: cli.role_public_key.clone(),
        host_managed_wallet: cli.admin_signing || crate::startup::cli_supplies_wallet(cli),
        system: Arc::downgrade(&system),
    };
    let profile = cli
        .config
        .clone()
        .unwrap_or_else(|| PathBuf::from("neo-node.toml"));
    let ActionPaths {
        general: allowed_roots,
        backups,
        ban_list_path,
    } = paths;
    let attach_validator = validator;
    let rotate_validator = attach_validator.clone();
    let signer_validator = rotate_validator.clone();
    let role_validator = signer_validator.clone();
    let telemetry_validator = role_validator.clone();
    #[cfg(feature = "ai-diagnostics")]
    let advisor = ai_agent_runtime.inner.model_provider_configured.then(|| {
        let runtime = Arc::clone(ai_agent_runtime);
        let handle = tokio::runtime::Handle::current();
        Arc::new(move |evidence: JsonValue| {
            handle
                .block_on(runtime.advise_transaction(evidence))
                .map_err(|_| "model review unavailable".to_owned())
        }) as neo_rpc_server::admin::AdminAction
    });
    #[cfg(not(feature = "ai-diagnostics"))]
    let advisor = None;
    let mut actions = AdminActions {
        mempool: Some(operator_pool.with_advisor(advisor)),
        council,
        transaction_signing,
        create_wallet: Some(Arc::new({
            let settings = settings.clone();
            let allowed_roots = Arc::clone(&allowed_roots);
            move |params: JsonValue| {
                files.check_wallet_destination(Path::new(&required_str(&params, "path")?))?;
                create_wallet_action(params, &settings, &allowed_roots)
            }
        })),
        open_wallet: Some(Arc::new({
            let settings = settings.clone();
            let allowed_roots = Arc::clone(&allowed_roots);
            move |params: JsonValue| open_wallet_action(params, &settings, &allowed_roots)
        })),
        attach_node_wallet: Some(Arc::new({
            let identity = deployment_identity.clone();
            let profile = profile.clone();
            let settings = settings.clone();
            let allowed_roots = Arc::clone(&allowed_roots);
            move |params: JsonValue| {
                attach_node_wallet_action(
                    params,
                    &settings,
                    &profile,
                    &attach_validator,
                    &allowed_roots,
                    &identity,
                )
            }
        })),
        rotate_rpc_credentials: rpc_rotation_action(cli, rotate_validator),
        configure_signer_service: Some(Arc::new({
            let identity = deployment_identity.clone();
            let settings = settings.clone();
            let profile = profile.clone();
            let allowed_roots = Arc::clone(&allowed_roots);
            move |params: JsonValue| {
                configure_signer_service_action(
                    params,
                    &settings,
                    &profile,
                    &signer_validator,
                    &allowed_roots,
                    &identity,
                )
            }
        })),
        configure_role: Some(Arc::new({
            let profile = profile.clone();
            move |params: JsonValue| {
                if params["role"] == "candidate" {
                    deployment_identity.observe(params, &profile, &role_validator)
                } else {
                    config_actions::configure_role_action(
                        params,
                        &profile,
                        &role_validator,
                        &deployment_identity,
                    )
                }
            }
        })),
        configure_telemetry: Some(Arc::new({
            let profile = profile.clone();
            move |params: JsonValue| {
                configure_telemetry_action(params, &profile, &telemetry_validator)
            }
        })),
        #[cfg(feature = "ai-diagnostics")]
        diagnose_ai_agent: Some(Arc::new({
            let runtime = ai_agent_runtime.clone();
            // Captured while `run` is inside the runtime: the action body
            // executes on the console's blocking dispatch thread.
            let handle = tokio::runtime::Handle::current();
            move |_params: JsonValue| {
                let report = handle
                    .block_on(runtime.diagnose_now())
                    .map_err(|err| format!("diagnosis failed: {err}"))?;
                serde_json::to_value(&report)
                    .map_err(|err| format!("failed to serialize the diagnosis report: {err}"))
            }
        })),
        #[cfg(not(feature = "ai-diagnostics"))]
        diagnose_ai_agent: None,
        start_backup: Some(Arc::new({
            move |params: JsonValue| {
                let target = required_str(&params, "target")?;
                validate_admin_path(&target, "backup target", &backups)?;
                backup.start(&target)
            }
        })),
        measure_storage: Some(Arc::new(move |_params: JsonValue| store_stat.start())),
        set_peer_ban: Some(Arc::new({
            move |params: JsonValue| set_peer_ban_action(params, &system, ban_list_path.as_deref())
        })),
    };
    if cli.config.is_none() {
        actions.attach_node_wallet = None;
        actions.configure_signer_service = None;
        actions.configure_role = None;
        actions.configure_telemetry = None;
    }
    if crate::startup::cli_supplies_wallet(cli) {
        // CLI wallet overrides take precedence over the proposed profile.
        actions.attach_node_wallet = None;
        actions.configure_signer_service = None;
    }
    if cli.rpc_exchange || cli.rpc_hardened {
        // A zero-wallet deployment must not materialize a key on the host
        // through a second interface, even for an administrator.
        actions.create_wallet = None;
        actions.open_wallet = None;
        actions.attach_node_wallet = None;
        actions.configure_signer_service = None;
    }
    actions
}

/// The bans in force, as the console lists them.
pub(super) fn ban_infos(entries: Vec<BanEntry>) -> Vec<BanInfo> {
    entries
        .into_iter()
        .map(|entry| BanInfo {
            address: entry.ip.to_string(),
            banned_at_unix: entry.banned_at,
            expires_at_unix: entry.expires_at_unix(),
            reason: entry.reason,
        })
        .collect()
}

/// Apply an operator ban or unban immediately. Report persistence separately
/// because an unsuccessful save cannot undo a live connection change.
pub(super) fn set_peer_ban_action(
    params: JsonValue,
    system: &NeoSystem,
    ban_list_path: Option<&Path>,
) -> Result<JsonValue, String> {
    let (ip, command) = parse_peer_ban(&params)?;
    let local_node = system
        .context()
        .local_node_service()
        .ok()
        .flatten()
        .ok_or_else(|| "the local node is unavailable".to_string())?;

    match command {
        PeerBan::Add { duration, reason } => {
            // The action body runs on the console's blocking dispatch thread.
            tokio::runtime::Handle::current()
                .block_on(system.local_node_handle().ban_peer(ip, duration, reason))
                .map_err(|err| err.clone())?;
        }
        PeerBan::Remove => {
            local_node.unban_peer(&ip);
        }
    }

    let (entries, persistence) = if let Some(path) = ban_list_path {
        let (entries, saved) = save_current_bans(path, &local_node);
        (entries, if saved { "saved" } else { "failed" })
    } else {
        (local_node.banned_entries(), "disabled")
    };
    Ok(json!({ "banned": ban_infos(entries), "persistence": persistence }))
}

/// The two directions of Bitcoin Core's `setban`.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum PeerBan {
    /// Ban the address for a term.
    Add {
        /// How long the ban lasts.
        duration: Duration,
        /// Reason recorded with the ban.
        reason: String,
    },
    /// Lift the ban.
    Remove,
}

/// Reads `{ "ip", "command": "add" | "remove", "bantime"?, "reason"? }`.
/// `bantime` is a number of seconds, one day when left out.
pub(super) fn parse_peer_ban(params: &JsonValue) -> Result<(IpAddr, PeerBan), String> {
    let ip: IpAddr = required_str(params, "ip")?
        .parse()
        .map_err(|_| "'ip' must be an IP address".to_string())?;
    let command = match required_str(params, "command")?.as_str() {
        "add" => {
            let seconds = match params.get("bantime") {
                None | Some(JsonValue::Null) => DEFAULT_BAN_DURATION.as_secs(),
                Some(value) => value
                    .as_u64()
                    .filter(|seconds| *seconds > 0)
                    .ok_or("'bantime' must be a positive number of seconds")?,
            };
            let reason = params
                .get("reason")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|reason| !reason.is_empty())
                .unwrap_or("banned by operator")
                .to_string();
            PeerBan::Add {
                duration: Duration::from_secs(seconds),
                reason,
            }
        }
        "remove" => PeerBan::Remove,
        _ => return Err("'command' must be 'add' or 'remove'".to_string()),
    };
    Ok((ip, command))
}

fn build_admin_allowed_roots(profile: &Path, storage: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut push_root = |p: &Path| {
        if let Ok(canon) = std::fs::canonicalize(p)
            && !roots.contains(&canon)
        {
            roots.push(canon);
        }
    };
    if let Ok(cwd) = std::env::current_dir() {
        push_root(&cwd);
    }
    if let Some(parent) = profile.parent().filter(|p| !p.as_os_str().is_empty()) {
        push_root(parent);
    }
    if let Some(storage_dir) = storage {
        push_root(storage_dir);
    }
    roots
}

/// Confines admin filesystem actions to the node's own working/profile/storage
/// root directories, rejecting Windows device/UNC paths, `..` traversal,
/// arbitrary absolute paths outside those roots, and symlink escapes.
fn validate_admin_path(
    raw: &str,
    label: &str,
    allowed_roots: &[PathBuf],
) -> Result<std::path::PathBuf, String> {
    if raw.starts_with(r"\\.\")
        || raw.starts_with(r"\\?\")
        || raw.starts_with(r"\\")
        || raw.starts_with("//")
        || raw.starts_with("/\\")
        || raw.starts_with("\\/")
    {
        return Err(format!("{label} must not use Windows device or UNC paths"));
    }
    let candidate = Path::new(raw);
    if candidate.components().any(|c| match c {
        std::path::Component::ParentDir => true,
        std::path::Component::Prefix(p) => matches!(
            p.kind(),
            std::path::Prefix::UNC(..)
                | std::path::Prefix::VerbatimUNC(..)
                | std::path::Prefix::DeviceNS(..)
        ),
        _ => false,
    }) {
        return Err(format!(
            "{label} must not contain parent-directory traversal or device/UNC prefixes"
        ));
    }
    if let Ok(meta) = std::fs::symlink_metadata(candidate)
        && meta.file_type().is_symlink()
    {
        return Err(format!("{label} must not be a symbolic link"));
    }
    let absolute = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|err| format!("failed to resolve working directory: {err}"))?
            .join(candidate)
    };
    // Canonicalize the nearest existing ancestor so symlinked parent components
    // cannot escape the configured node roots.
    let mut probe = absolute.as_path();
    let canonical_anchor = loop {
        if probe.exists() {
            break std::fs::canonicalize(probe)
                .map_err(|err| format!("failed to resolve {label}: {err}"))?;
        }
        match probe.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => probe = parent,
            _ => {
                return Err(format!(
                    "{label} does not resolve under an allowed node directory"
                ));
            }
        }
    };
    if !allowed_roots
        .iter()
        .any(|root| canonical_anchor.starts_with(root))
    {
        return Err(format!(
            "{label} must reside inside an allowed node directory"
        ));
    }
    Ok(candidate.to_path_buf())
}

/// Move a secret out of the JSON body without making a second plaintext
/// String or silently trimming spaces from a wallet password.
fn secret_field(params: &mut JsonValue, name: &str) -> Result<Zeroizing<String>, String> {
    if let Some(JsonValue::String(value)) = params.get_mut(name) {
        let value = Zeroizing::new(std::mem::take(value));
        if !value.is_empty() && value.len() <= 1024 {
            return Ok(value);
        }
    }
    Err(format!(
        "'{name}' is required and must be at most 1024 bytes"
    ))
}

/// Creates a NEP-6 wallet with a fresh key or an encrypted NEP-2 key. The private key
/// exists only inside this action: it is NEP-2 encrypted before the file is
/// written and never returned, logged, or persisted anywhere else.
fn create_wallet_action(
    mut params: JsonValue,
    settings: &Arc<ProtocolSettings>,
    allowed_roots: &[PathBuf],
) -> Result<JsonValue, String> {
    let path = required_str(&params, "path")?;
    let password = secret_field(&mut params, "password")?;
    if !params.as_object().is_some_and(|o| {
        o.keys().all(|key| {
            matches!(
                key.as_str(),
                "path" | "name" | "password" | "nep2" | "key_password"
            )
        })
    }) {
        return Err("only generated keys or encrypted NEP-2 imports are supported".into());
    }
    if password.chars().count() < MIN_WALLET_PASSWORD_LEN || password.trim().is_empty() {
        return Err(format!(
            "password must be at least {MIN_WALLET_PASSWORD_LEN} characters"
        ));
    }
    let path_buf = validate_admin_path(&path, "wallet path", allowed_roots)?;
    if !path_buf
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
    {
        return Err("use a new .json file for the NEP-6 wallet".into());
    }
    if path_buf.exists() {
        return Err(format!("wallet file already exists: {path}"));
    }
    let parent = path_buf
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = params
        .get("name")
        .and_then(serde_json::Value::as_str)
        .map_or_else(
            || {
                path_buf.file_stem().map_or_else(
                    || "wallet".to_string(),
                    |stem| stem.to_string_lossy().into_owned(),
                )
            },
            str::to_string,
        );

    let wallet = Nep6Wallet::create(Some(name.clone()), Some(path.clone()), settings.clone());
    let importing = params.get("nep2").is_some() || params.get("key_password").is_some();
    let key = if importing {
        let encrypted = secret_field(&mut params, "nep2")?;
        let original = secret_field(&mut params, "key_password")?;
        KeyPair::from_nep2_string(&encrypted, &original, settings.address_version).map_err(
            |_| "NEP-2 import failed. Check the encrypted key, password and address version",
        )?
    } else {
        KeyPair::generate().map_err(|_| "key generation failed")?
    };
    let account = wallet
        .create_account(key.private_key())
        .map_err(|err| format!("account creation failed: {err}"))?;
    wallet
        .set_default_account(&account.script_hash())
        .map_err(|err| format!("default account selection failed: {err}"))?;
    // Persist with NEP-2 encryption before reporting success: an unsaved
    // wallet holding raw key material would otherwise vanish on drop.
    std::fs::create_dir_all(parent)
        .map_err(|err| format!("failed to create wallet directory: {err}"))?;
    let staged = tempfile::NamedTempFile::new_in(parent)
        .map_err(|_| "cannot create wallet file")?
        .into_temp_path();
    wallet
        .export(
            staged.to_str().ok_or("invalid wallet path")?,
            password.as_str(),
        )
        .map_err(|err| format!("failed to write wallet file: {err}"))?;
    staged
        .persist_noclobber(&path_buf)
        .map_err(|_| "cannot install wallet without replacing an existing file")?;
    wallet.lock();

    info!(
        target: "neo::admin",
        wallet = %path,
        "admin console created a NEP-6 wallet"
    );
    Ok(json!({
        "path": path,
        "name": name,"imported":importing,
        "accounts": [{
            "address": account.address(),
            "script_hash": account.script_hash().to_string(),
            "public_key_hex": Hex::encode(key.compressed_public_key()),
            "is_default": true,
            "has_key": true,
            "is_locked": false,
        }],
        "note": "the private key was NEP-2 encrypted into the file and never displayed or logged",
    }))
}

/// Opens an existing NEP-6 wallet, verifying the password against every
/// encrypted account, and lists the public account metadata.
fn open_wallet_action(
    mut params: JsonValue,
    settings: &Arc<ProtocolSettings>,
    allowed_roots: &[PathBuf],
) -> Result<JsonValue, String> {
    let path = required_str(&params, "path")?;
    let _ = validate_admin_path(&path, "wallet path", allowed_roots)?;
    let password = secret_field(&mut params, "password")?;
    let wallet = Nep6Wallet::open(&path, password.as_str(), settings.clone())
        .map_err(|_| "cannot open the selected NEP-6 wallet")?;
    let mut accounts = wallet.get_accounts();
    let count = accounts.len();
    // NEP-6 stores accounts in a hash map. Order before truncation so a
    // second inspection of the same file offers the same set of accounts.
    accounts.sort_unstable_by_key(|account| (!account.is_default(), account.script_hash()));
    let accounts: Vec<JsonValue> = accounts
        .into_iter()
        .take(ACCOUNT_LISTING_CAP)
        .map(|account| {
            let public_key_hex = account
                .contract()
                .filter(|contract| {
                    ContractHelper::is_signature_contract(&contract.script)
                        && contract.script.len() >= 35
                })
                .map(|contract| Hex::encode(&contract.script[2..35]));
            json!({
                "address": account.address(),
                "script_hash": account.script_hash().to_string(),
                "label": account.label(),
                "is_default": account.is_default(),
                "has_key": account.has_key(),
                "is_locked": account.is_locked(),
                "public_key_hex": public_key_hex,
            })
        })
        .collect();
    wallet.lock();
    Ok(json!({
        "path": path,
        "name": wallet.name().to_string(),
        "account_count": count,
        "accounts": accounts,
    }))
}

/// Points `[unlock_wallet]` in the profile at a wallet file. The wallet
/// password is never stored here. Council uses a locked session at boot.
fn attach_node_wallet_action(
    mut params: JsonValue,
    settings: &Arc<ProtocolSettings>,
    profile: &Path,
    validator: &ConfigValidator,
    allowed_roots: &[PathBuf],
    identity: &identity::Identity,
) -> Result<JsonValue, String> {
    let path = required_str(&params, "path")?;
    let validated_path = validate_admin_path(&path, "wallet path", allowed_roots)?;
    if !validated_path.is_file() {
        return Err(format!("wallet file not found: {path}"));
    }
    let password = secret_field(&mut params, "password")?;
    let wallet = Nep6Wallet::open(&path, &password, settings.clone())
        .map_err(|_| "cannot open the selected NEP-6 wallet")?;
    let accounts = identity::SigningAccounts::inspect_and_lock(&wallet);
    let original = read_for_change(profile, &params)?;
    let config = load_profile_text(&original)?;
    let mut document: toml_edit::DocumentMut = original
        .parse()
        .map_err(|_| "failed to parse profile".to_string())?;
    let root = document.as_table_mut();
    if config.unlock_wallet.password.is_some() {
        return Err("move the previous wallet password out of the profile before attaching a different wallet".into());
    }
    let mut applied = vec![
        "unlock_wallet.path".to_owned(),
        "unlock_wallet.is_active".to_owned(),
    ];
    let council = identity.role.or(config.role) == Some(crate::config::NodeRole::Council);
    identity.bind(&params, config, &accounts, root, &mut applied)?;
    let table = ensure_table(root, "unlock_wallet")?;
    super::profile::set_field(table, "path", toml_edit::value(path.clone()));
    super::profile::set_field(table, "is_active", toml_edit::value(true));

    let updated = document.to_string();
    let report = persist_document(profile, &original, &updated, Some(validator))
        .map_err(|err| err.to_string())?;
    Ok(json!({
        "applied": applied,
        "backup": report.backup,
        "restart_required": true,
        "note": if council { "Council opens this wallet locked. Only provide its password for a manual approval." }
            else { "the wallet password is not stored in the profile. Provide it at boot via --wallet-password-file." },
    }))
}

/// Advertise rotation only for an existing file-based pair. Launch-time
/// overrides take precedence over the profile and cannot be rotated here.
pub(super) fn rpc_rotation_action(
    cli: &NodeCli,
    validator: ConfigValidator,
) -> Option<AdminAction> {
    let profile = cli.config.clone()?;
    if cli.rpc_user.is_some()
        || cli.rpc_pass.is_some()
        || cli.rpc_pass_file.is_some()
        || std::env::var_os("CREDENTIALS_DIRECTORY")
            .is_some_and(|d| Path::new(&d).join("neo_rpc_pass").is_file())
        || !profile.symlink_metadata().ok()?.is_file()
    {
        return None;
    }
    let text = Zeroizing::new(std::fs::read_to_string(&profile).ok()?);
    let mut document = text.parse::<toml_edit::DocumentMut>().ok()?;
    rpc_credential_table(&mut document)?;
    Some(Arc::new(move |params| {
        rotate_rpc_credentials_action(&profile, &validator, params)
    }))
}

/// Use the same key spellings as `RpcSection` at startup and on every write.
fn rpc_credential_table(document: &mut toml_edit::DocumentMut) -> Option<&mut toml_edit::Table> {
    let rpc = document.as_table_mut().get_mut("rpc")?.as_table_mut()?;
    for (key, alias) in [("rpc_user", "RpcUser"), ("rpc_pass", "RpcPass")] {
        rpc.get(key).or_else(|| rpc.get(alias))?.as_str()?;
    }
    Some(rpc)
}

/// Return fresh credentials once and retain the previous profile in `.bak`.
fn rotate_rpc_credentials_action(
    profile: &Path,
    validator: &ConfigValidator,
    params: JsonValue,
) -> Result<JsonValue, String> {
    let original = Zeroizing::new(read_for_change(profile, &params)?);
    let mut document: toml_edit::DocumentMut = original
        .parse()
        .map_err(|_| "failed to parse profile".to_string())?;
    let rpc = rpc_credential_table(&mut document)
        .ok_or("rpc.rpc_user / rpc.rpc_pass must exist in the profile before rotation")?;
    let user_bytes = neo_primitives::random::random_array::<6>();
    let user = format!("neo-{}", Hex::encode(user_bytes));
    let password = Zeroizing::new(Hex::encode(neo_primitives::random::random_array::<24>()));

    let mut applied = vec!["rpc.rpc_user".to_string(), "rpc.rpc_pass".to_string()];
    set_field(rpc, "rpc_user", toml_edit::value(user.clone()));
    set_field(rpc, "rpc_pass", toml_edit::value(password.as_str()));
    if rpc.contains_key("auth_enabled") || rpc.contains_key("AuthEnabled") {
        set_field(rpc, "auth_enabled", toml_edit::value(true));
        applied.push("rpc.auth_enabled".to_string());
    }
    let updated = Zeroizing::new(document.to_string());
    let report = persist_document(profile, &original, &updated, Some(validator))
        .map_err(|err| err.to_string())?;

    info!(
        target: "neo::admin",
        "admin console rotated the RPC credentials"
    );
    Ok(json!({
        "user": user,
        "password": password.as_str(),
        "applied": applied,
        "backup": report.backup,
        "restart_required": true,
        "note": "credentials are shown here only; the previous profile is preserved in the .bak backup",
    }))
}

/// Preserve an explicit choice across wallet reopens. The ordinary wallet
/// default falls back to hash-map order, which cannot identify an account
/// for a persisted signer. Check file locks only after choosing the account
/// so a locked default never redirects signing to another key.
fn select_signer_account(
    wallet: &Nep6Wallet,
    requested: Option<&JsonValue>,
) -> Result<Arc<dyn WalletAccount>, String> {
    if let Some(requested) = requested {
        let hash = requested
            .as_str()
            .and_then(|text| {
                UInt160::parse(text)
                    .ok()
                    .filter(|hash| hash.to_string() == text)
            })
            .ok_or("account must be 0x followed by 40 lowercase hexadecimal digits")?;
        return wallet
            .get_account(&hash)
            .filter(|account| account.has_key())
            .ok_or_else(|| "the selected account has no key in this wallet".into());
    }

    const AMBIGUOUS: &str = "select a signing account explicitly by its script hash";
    let accounts = wallet.get_accounts();
    let mut defaults = accounts.iter().filter(|account| account.is_default());
    let default = defaults.next();
    if defaults.next().is_some() {
        return Err(AMBIGUOUS.into());
    }
    if let Some(account) = default.filter(|account| account.has_key()) {
        return Ok(Arc::clone(account));
    }
    let mut keyed = accounts.into_iter().filter(|account| account.has_key());
    let account = keyed
        .next()
        .ok_or("the wallet has no key-backed account to bind")?;
    if keyed.next().is_some() {
        return Err(AMBIGUOUS.into());
    }
    Ok(account)
}

/// Generates a complete `[signer_service]` section bound to the selected
/// key-backed account, validated with the node's own startup checks
/// before the profile is written. Refuses to run when the profile does not
/// unlock the wallet: an enabled signer service without a wallet would fail
/// the next boot.
fn configure_signer_service_action(
    mut params: JsonValue,
    settings: &Arc<ProtocolSettings>,
    profile: &Path,
    validator: &ConfigValidator,
    allowed_roots: &[PathBuf],
    identity: &identity::Identity,
) -> Result<JsonValue, String> {
    let path = required_str(&params, "path")?;
    let _ = validate_admin_path(&path, "wallet path", allowed_roots)?;
    let password = secret_field(&mut params, "password")?;
    let purposes = parse_purposes(&params)?;
    let max_fee_units = match params.get("max_fee_units") {
        Some(value) => value
            .as_i64()
            .filter(|fee| *fee > 0)
            .ok_or("max_fee_units must be a positive integer in datoshi")?,
        None => 1000,
    };
    let state_path = params
        .get("state_path")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map_or_else(|| DEFAULT_SIGNER_STATE_PATH.to_string(), str::to_string);
    let _ = validate_admin_path(&state_path, "signer state_path", allowed_roots)?;
    let original = read_for_change(profile, &params)?;
    let probe = load_profile_text(&original)?;
    identity::check_replacement(&probe, &params)?;
    let council = identity.role.or(probe.role) == Some(crate::config::NodeRole::Council);
    if council && purposes != ["transaction"] {
        return Err("Council permits only manual transaction signing".into());
    }
    if !probe.unlock_wallet.is_active {
        return Err("attach and activate the signing wallet first".into());
    }
    if wallet_paths_match(Path::new(&state_path), Path::new(&path))
        || wallet_paths_match(Path::new(&state_path), profile)
    {
        return Err("use a separate file for signer state".into());
    }

    let wallet = Nep6Wallet::open(&path, password.as_str(), settings.clone())
        .map_err(|_| "cannot open the selected NEP-6 wallet")?;
    let accounts = identity::SigningAccounts::inspect_and_lock(&wallet);
    let account = select_signer_account(&wallet, params.get("account"))?;
    let contract = account
        .contract()
        .ok_or_else(|| "the account carries no signature contract".to_string())?;
    if !ContractHelper::is_signature_contract(&contract.script) || contract.script.len() < 35 {
        return Err("the account contract is not a standard signature contract".to_string());
    }
    let public_key_hex = Hex::encode(&contract.script[2..35]);
    let script_hash = account.script_hash().to_string();
    if !accounts.permits(&account.script_hash(), contract) {
        return Err("the selected signing account is locked in the NEP-6 wallet".into());
    }

    // The configured provider and the wallet opened at startup must agree,
    // including when the role keeps it locked until manual approval.
    let attached = probe
        .unlock_wallet
        .path
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            "attach the node wallet first: [unlock_wallet] has no path in the profile".to_string()
        })?;
    if !wallet_paths_match(Path::new(&path), Path::new(attached)) {
        return Err(format!(
            "the profile unlocks '{attached}' but this action bound '{path}'; attach this wallet first"
        ));
    }

    let mut document: toml_edit::DocumentMut = original
        .parse()
        .map_err(|_| "failed to parse profile".to_string())?;
    let mut applied = vec!["signer_service"];
    if council {
        // The wizard selects a single member. A different pinned or existing
        // identity requires a deliberate host-side rotation, never an implicit change.
        let selected = crate::config::parse_public_key(&public_key_hex, "Council account")
            .map_err(|_| "invalid Council public key")?;
        for existing in [identity.pinned.as_deref(), probe.role_public_key.as_deref()]
            .into_iter()
            .flatten()
        {
            if crate::config::parse_public_key(existing, "Council identity")
                .ok()
                .as_ref()
                != Some(&selected)
            {
                return Err(
                    "the selected account must match the configured Council role public key".into(),
                );
            }
        }
        if probe.role_public_key.is_none() {
            set_field(
                document.as_table_mut(),
                "role_public_key",
                toml_edit::value(public_key_hex.clone()),
            );
            applied.push("role_public_key");
        }
    }
    document.as_table_mut().remove("signer_service");

    let encoding = crate::keystore::signing_provider::NEO_SIGN_DATA_ENCODING.to_string();
    let algorithm = ALGORITHM_ECDSA_P256_SHA256.to_string();
    let mut section = toml_edit::Table::new();
    section.insert("enabled", toml_edit::value(true));
    section.insert("state_path", toml_edit::value(state_path.clone()));
    section.insert("policy_version", toml_edit::value("node-signing-v1"));
    section.insert("request_timeout_ms", toml_edit::value(5_000i64));
    section.insert("max_fee_units", toml_edit::value(max_fee_units));
    section.insert("quota_limit_units", toml_edit::value(1_000i64));
    section.insert("quota_window_ms", toml_edit::value(60_000i64));
    section.insert("required_purposes", toml_str_array(&purposes));
    section.insert(
        "required_canonical_encodings",
        toml_str_array(std::slice::from_ref(&encoding)),
    );
    section.insert(
        "required_algorithms",
        toml_str_array(std::slice::from_ref(&algorithm)),
    );
    section.insert("required_security_level", toml_edit::value("software"));

    let mut provider = toml_edit::Table::new();
    provider.insert("id", toml_edit::value("local-nep6"));
    provider.insert("type", toml_edit::value("nep6"));
    provider.insert("enabled", toml_edit::value(true));
    provider.insert("default", toml_edit::value(true));
    provider.insert("security_level", toml_edit::value("software"));
    provider.insert("purposes", toml_str_array(&purposes));
    provider.insert("canonical_encodings", toml_str_array(&[encoding]));
    provider.insert("algorithms", toml_str_array(&[algorithm]));

    let mut key_table = toml_edit::Table::new();
    key_table.insert("key_id", toml_edit::value("wallet-default"));
    key_table.insert("version", toml_edit::value(1i64));
    key_table.insert("public_key_hex", toml_edit::value(public_key_hex.clone()));
    key_table.insert("account", toml_edit::value(script_hash.clone()));
    key_table.insert("purposes", toml_str_array(&purposes));
    let mut keys = toml_edit::ArrayOfTables::new();
    keys.push(key_table);
    provider.insert("keys", toml_edit::Item::ArrayOfTables(keys));

    let mut providers = toml_edit::ArrayOfTables::new();
    providers.push(provider);
    section.insert("providers", toml_edit::Item::ArrayOfTables(providers));
    document
        .as_table_mut()
        .insert("signer_service", toml_edit::Item::Table(section));

    let updated = document.to_string();
    // Re-parse with the node's loader and run the same startup validator the
    // boot path uses, so an invalid template can never reach the profile.
    let config: NodeConfig = toml::from_str(&updated)
        .map_err(|err| format!("generated signer section failed to parse: {err}"))?;
    let section = config
        .signer_service
        .as_ref()
        .ok_or_else(|| "generated signer section is missing".to_string())?;
    crate::keystore::signing_provider::validate_service_config(section)
        .map_err(|err| format!("generated signer configuration is invalid: {err}"))?;
    identity.check_consensus_wallet(&config, &accounts)?;

    let report = persist_document(profile, &original, &updated, Some(validator))
        .map_err(|err| err.to_string())?;
    Ok(json!({
        "applied": applied,
        "backup": report.backup,
        "restart_required": true,
        "provider": "local-nep6",
        "max_fee_units":max_fee_units.to_string(),
        "state_path": state_path,
        "purposes": purposes,
        "account": {
            "address": account.address(),
            "script_hash": script_hash,
            "public_key_hex": public_key_hex,
        },
        "note": if council {"Restart with --web --admin-signing. Council keeps the wallet locked between manual approvals."}
            else {"the signer service starts on the next boot with the node wallet unlocked via NEO_WALLET_PASSWORD"},
    }))
}

/// Parses the purposes requested for a generated signer configuration,
/// restricting them to the known single-sig wallet purposes.
fn parse_purposes(params: &JsonValue) -> Result<Vec<String>, String> {
    let requested = match params.get("purposes") {
        Some(value) => serde_json::from_value::<Vec<String>>(value.clone())
            .map_err(|_| "purposes must be a list of names")?,
        None => vec!["transaction".to_owned()],
    };
    if requested
        .iter()
        .collect::<std::collections::BTreeSet<_>>()
        .len()
        != requested.len()
    {
        return Err("duplicate signing purposes".into());
    }
    if requested.is_empty() {
        return Err("at least one signing purpose is required".to_string());
    }
    for purpose in &requested {
        if !ALLOWED_SIGN_PURPOSES.contains(&purpose.as_str()) {
            return Err(format!(
                "purpose '{purpose}' is not supported here; allowed: {ALLOWED_SIGN_PURPOSES:?}"
            ));
        }
    }
    Ok(requested)
}

#[cfg(test)]
mod wallet_tests;

#[cfg(test)]
#[test]
fn test_admin_path_rejects_unc_slashes() {
    let dir = std::env::temp_dir();
    let roots = vec![dir];
    for raw in [
        "//server/share/file",
        "/\\server/share/file",
        "\\/server/share/file",
        r"\\server\share\file",
        r"\\.\pipe\neo",
        r"\\?\C:\Windows\System32",
    ] {
        assert!(validate_admin_path(raw, "test", &roots).is_err(), "{raw}");
    }
}
