//! Operator actions served by the admin console.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use neo_cryptography::Hex;
use neo_execution::helper::Helper as ContractHelper;
use neo_keystore::signing::ALGORITHM_ECDSA_P256_SHA256;
use neo_p2p::p2p::{BanEntry, DEFAULT_BAN_DURATION};
use neo_protocol::ProtocolSettings;
use neo_rpc_server::admin::config_api::persist_document;
use neo_rpc_server::admin::{AdminActions, BanInfo, ConfigValidator, JsonValue};
use neo_system::NeoSystem;
use neo_wallets::{KeyPair, Nep6Wallet, Wallet as _};
use serde_json::json;
use tracing::info;
use zeroize::Zeroizing;

use super::profile::{
    apply_fields, ensure_table, insert_default_model_limits, load_profile_text, read_profile,
    required_str, toml_str_array, wallet_paths_match,
};
use super::reports::ACCOUNT_LISTING_CAP;
#[cfg(feature = "ai-diagnostics")]
use crate::ai_agent::AiAgentRuntime;
use crate::cli::NodeCli;
use crate::config::NodeConfig;
use crate::ops::store_stat::StoreStatController;
use crate::startup::ban_list_store::write_ban_list;
use crate::sync::backup::BackupController;

mod config_actions;
pub(super) use config_actions::{configure_role_action, configure_telemetry_action};
/// Minimum wallet password length enforced by wallet creation through the
/// console. NEP-2 accepts anything, but a trivial password would defeat the
/// encrypted wallet file's purpose.
const MIN_WALLET_PASSWORD_LEN: usize = 8;

/// Default signer service journal location when the operator picks none.
const DEFAULT_SIGNER_STATE_PATH: &str = "./data/signer-state.jsonl";

/// Purposes the console may bind to a generated signer configuration.
const ALLOWED_SIGN_PURPOSES: [&str; 4] =
    ["transaction", "consensus", "oracle_response", "state_root"];

/// Operator actions served by the console: NEP-6 wallet creation and
/// inspection, `[unlock_wallet]` wiring, RPC credential rotation, signer
/// service configuration, role/telemetry section writes, on-demand AI
/// diagnostics, storage backups, store measurements, and peer bans. Every profile write reuses the console's
/// validate/backup/atomic-replace path, so a failed action never leaves a
/// half-written profile behind.
#[allow(clippy::too_many_arguments)]
pub(super) fn admin_actions(
    cli: &NodeCli,
    protocol_settings: &ProtocolSettings,
    validator: ConfigValidator,
    #[cfg(feature = "ai-diagnostics")] ai_agent_runtime: &Arc<AiAgentRuntime>,
    backup: Arc<BackupController>,
    store_stat: Arc<StoreStatController>,
    system: &Arc<NeoSystem>,
    ban_list_path: Option<PathBuf>,
) -> AdminActions {
    let settings = Arc::new(protocol_settings.clone());
    let profile = cli
        .config
        .clone()
        .unwrap_or_else(|| PathBuf::from("neo-node.toml"));
    let allowed_roots: Arc<Vec<PathBuf>> =
        Arc::new(build_admin_allowed_roots(&profile, cli.storage.as_deref()));
    let attach_validator = validator;
    let rotate_validator = attach_validator.clone();
    let signer_validator = rotate_validator.clone();
    let role_validator = signer_validator.clone();
    let telemetry_validator = role_validator.clone();
    AdminActions {
        create_wallet: Some(Arc::new({
            let settings = settings.clone();
            let allowed_roots = Arc::clone(&allowed_roots);
            move |params: JsonValue| create_wallet_action(params, &settings, &allowed_roots)
        })),
        open_wallet: Some(Arc::new({
            let settings = settings.clone();
            let allowed_roots = Arc::clone(&allowed_roots);
            move |params: JsonValue| open_wallet_action(params, &settings, &allowed_roots)
        })),
        attach_node_wallet: Some(Arc::new({
            let profile = profile.clone();
            let allowed_roots = Arc::clone(&allowed_roots);
            move |params: JsonValue| {
                attach_node_wallet_action(params, &profile, &attach_validator, &allowed_roots)
            }
        })),
        rotate_rpc_credentials: Some(Arc::new({
            let profile = profile.clone();
            move |_params: JsonValue| rotate_rpc_credentials_action(&profile, &rotate_validator)
        })),
        configure_signer_service: Some(Arc::new({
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
                )
            }
        })),
        configure_role: Some(Arc::new({
            let profile = profile.clone();
            move |params: JsonValue| configure_role_action(params, &profile, &role_validator)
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
            let allowed_roots = Arc::clone(&allowed_roots);
            move |params: JsonValue| {
                let target = required_str(&params, "target")?;
                let _ = validate_admin_path(&target, "backup target", &allowed_roots)?;
                backup.start(&target)
            }
        })),
        measure_storage: Some(Arc::new(move |_params: JsonValue| store_stat.start())),
        set_peer_ban: Some(Arc::new({
            let system = Arc::clone(system);
            move |params: JsonValue| set_peer_ban_action(params, &system, ban_list_path.as_deref())
        })),
    }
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

/// Bitcoin Core's `setban` for the console: adds or removes an operator ban
/// and returns the bans in force. An added ban also drops the address's live
/// sessions, and the ban list file is written at once, so the change survives
/// an unclean stop.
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

    let entries = local_node.banned_entries();
    if let Some(path) = ban_list_path {
        write_ban_list(path, &entries);
    }
    Ok(json!({ "banned": ban_infos(entries) }))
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
        if let Some(parent) = storage_dir.parent().filter(|p| !p.as_os_str().is_empty()) {
            push_root(parent);
        }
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
    if raw.starts_with(r"\\.\") || raw.starts_with(r"\\?\") || raw.starts_with(r"\\") {
        return Err(format!("{label} must not use Windows device or UNC paths"));
    }
    let candidate = Path::new(raw);
    if candidate
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(format!(
            "{label} must not contain parent-directory ('..') traversal"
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
    if !allowed_roots.is_empty()
        && !allowed_roots
            .iter()
            .any(|root| canonical_anchor.starts_with(root))
    {
        return Err(format!(
            "{label} must reside inside the node working, profile, or storage directory"
        ));
    }
    Ok(candidate.to_path_buf())
}

/// Creates a NEP-6 wallet file with a freshly generated key. The private key
/// exists only inside this action: it is NEP-2 encrypted before the file is
/// written and never returned, logged, or persisted anywhere else.
fn create_wallet_action(
    params: JsonValue,
    settings: &Arc<ProtocolSettings>,
    allowed_roots: &[PathBuf],
) -> Result<JsonValue, String> {
    let path = required_str(&params, "path")?;
    let password = Zeroizing::new(required_str(&params, "password")?);
    if password.len() < MIN_WALLET_PASSWORD_LEN {
        return Err(format!(
            "password must be at least {MIN_WALLET_PASSWORD_LEN} characters"
        ));
    }
    let path_buf = validate_admin_path(&path, "wallet path", allowed_roots)?;
    if path_buf.exists() {
        return Err(format!("wallet file already exists: {path}"));
    }
    if let Some(parent) = path_buf
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create wallet directory: {err}"))?;
    }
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
    let key = KeyPair::generate().map_err(|err| format!("key generation failed: {err}"))?;
    let account = wallet
        .import_wif(&key.to_wif())
        .map_err(|err| format!("account creation failed: {err}"))?;
    wallet
        .set_default_account(&account.script_hash())
        .map_err(|err| format!("default account selection failed: {err}"))?;
    // Persist with NEP-2 encryption before reporting success: an unsaved
    // wallet holding raw key material would otherwise vanish on drop.
    wallet
        .export(&path, password.as_str())
        .map_err(|err| format!("failed to write wallet file: {err}"))?;

    info!(
        target: "neo::admin",
        wallet = %path,
        "admin console created a NEP-6 wallet"
    );
    Ok(json!({
        "path": path,
        "name": name,
        "accounts": [{
            "address": account.address(),
            "script_hash": account.script_hash().to_string(),
            "public_key_hex": Hex::encode(key.compressed_public_key()),
            "is_default": true,
        }],
        "note": "the private key was NEP-2 encrypted into the file and never displayed or logged",
    }))
}

/// Opens an existing NEP-6 wallet, verifying the password against every
/// encrypted account, and lists the public account metadata.
fn open_wallet_action(
    params: JsonValue,
    settings: &Arc<ProtocolSettings>,
    allowed_roots: &[PathBuf],
) -> Result<JsonValue, String> {
    let path = required_str(&params, "path")?;
    let _ = validate_admin_path(&path, "wallet path", allowed_roots)?;
    let password = Zeroizing::new(required_str(&params, "password")?);
    let wallet = Nep6Wallet::open(&path, password.as_str(), settings.clone())
        .map_err(|err| format!("failed to open wallet: {err}"))?;
    let accounts: Vec<JsonValue> = wallet
        .get_accounts()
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
                "public_key_hex": public_key_hex,
            })
        })
        .collect();
    let count = accounts.len();
    Ok(json!({
        "path": path,
        "name": wallet.name().to_string(),
        "account_count": count,
        "accounts": accounts,
    }))
}

/// Points `[unlock_wallet]` in the profile at a wallet file. The wallet
/// password is deliberately never written: operators supply it at boot via
/// `NEO_WALLET_PASSWORD` / `--wallet-password`.
fn attach_node_wallet_action(
    params: JsonValue,
    profile: &Path,
    validator: &ConfigValidator,
    allowed_roots: &[PathBuf],
) -> Result<JsonValue, String> {
    let path = required_str(&params, "path")?;
    let validated_path = validate_admin_path(&path, "wallet path", allowed_roots)?;
    if !validated_path.exists() {
        return Err(format!("wallet file not found: {path}"));
    }
    let original = read_profile(profile)?;
    let mut document: toml_edit::DocumentMut = original
        .parse()
        .map_err(|err| format!("failed to parse profile: {err}"))?;
    let root = document.as_table_mut();
    if root.get("unlock_wallet").is_none() {
        root.insert(
            "unlock_wallet",
            toml_edit::Item::Table(toml_edit::Table::new()),
        );
    }
    let table = root
        .get_mut("unlock_wallet")
        .and_then(toml_edit::Item::as_table_mut)
        .ok_or_else(|| "'unlock_wallet' is not a table".to_string())?;
    table.insert("path", toml_edit::value(path.clone()));
    table.insert("is_active", toml_edit::value(true));

    let updated = document.to_string();
    let report = persist_document(profile, &original, &updated, Some(validator))
        .map_err(|err| err.to_string())?;
    Ok(json!({
        "applied": ["unlock_wallet.path", "unlock_wallet.is_active"],
        "backup": report.backup,
        "restart_required": true,
        "note": "the wallet password is not stored in the profile; provide it at boot via NEO_WALLET_PASSWORD or --wallet-password",
    }))
}

/// Generates fresh RPC credentials and writes them into `rpc.rpc_user` /
/// `rpc.rpc_pass`, enabling `rpc.auth_enabled`. The new credentials are
/// returned once; the previous profile is preserved as the `.bak` backup.
fn rotate_rpc_credentials_action(
    profile: &Path,
    validator: &ConfigValidator,
) -> Result<JsonValue, String> {
    let user_bytes = neo_primitives::random::random_array::<6>();
    let pass_bytes = neo_primitives::random::random_array::<24>();
    let user = format!("neo-{}", Hex::encode(user_bytes));
    let password = Zeroizing::new(Hex::encode(pass_bytes));

    let original = read_profile(profile)?;
    let mut document: toml_edit::DocumentMut = original
        .parse()
        .map_err(|err| format!("failed to parse profile: {err}"))?;
    let rpc = document
        .as_table_mut()
        .get_mut("rpc")
        .and_then(toml_edit::Item::as_table_mut)
        .ok_or_else(|| "'rpc' section is missing from the profile".to_string())?;
    if !rpc.contains_key("rpc_user") || !rpc.contains_key("rpc_pass") {
        return Err(
            "rpc.rpc_user / rpc.rpc_pass must exist in the profile before rotation".to_string(),
        );
    }

    let mut applied = vec!["rpc.rpc_user".to_string(), "rpc.rpc_pass".to_string()];
    rpc.insert("rpc_user", toml_edit::value(user.clone()));
    rpc.insert("rpc_pass", toml_edit::value(password.as_str()));
    if rpc.contains_key("auth_enabled") {
        rpc.insert("auth_enabled", toml_edit::value(true));
        applied.push("rpc.auth_enabled".to_string());
    }
    let updated = document.to_string();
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

/// Generates a complete `[signer_service]` section bound to the wallet's
/// default key-backed account, validated with the node's own startup checks
/// before the profile is written. Refuses to run when the profile does not
/// unlock the wallet: an enabled signer service without a wallet would fail
/// the next boot.
fn configure_signer_service_action(
    params: JsonValue,
    settings: &Arc<ProtocolSettings>,
    profile: &Path,
    validator: &ConfigValidator,
    allowed_roots: &[PathBuf],
) -> Result<JsonValue, String> {
    let path = required_str(&params, "path")?;
    let _ = validate_admin_path(&path, "wallet path", allowed_roots)?;
    let password = Zeroizing::new(required_str(&params, "password")?);
    let purposes = parse_purposes(&params)?;
    let state_path = params
        .get("state_path")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map_or_else(|| DEFAULT_SIGNER_STATE_PATH.to_string(), str::to_string);
    let _ = validate_admin_path(&state_path, "signer state_path", allowed_roots)?;

    let wallet = Nep6Wallet::open(&path, password.as_str(), settings.clone())
        .map_err(|err| format!("failed to open wallet: {err}"))?;
    let account = wallet
        .get_default_account()
        .filter(|account| account.has_key())
        .or_else(|| {
            wallet
                .get_accounts()
                .into_iter()
                .find(|account| account.has_key())
        })
        .ok_or_else(|| "the wallet has no key-backed account to bind".to_string())?;
    let contract = account
        .contract()
        .ok_or_else(|| "the account carries no signature contract".to_string())?;
    if !ContractHelper::is_signature_contract(&contract.script) || contract.script.len() < 35 {
        return Err("the account contract is not a standard signature contract".to_string());
    }
    let public_key_hex = Hex::encode(&contract.script[2..35]);
    let script_hash = account.script_hash().to_string();

    // The node unlocks its wallet before the signer service initializes, so
    // the profile must already point `[unlock_wallet]` at this wallet.
    let original = read_profile(profile)?;
    let probe: NodeConfig =
        toml::from_str(&original).map_err(|err| format!("failed to parse profile: {err}"))?;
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
        .map_err(|err| format!("failed to parse profile: {err}"))?;
    document.as_table_mut().remove("signer_service");

    let encoding = crate::keystore::signing_provider::NEO_SIGN_DATA_ENCODING.to_string();
    let algorithm = ALGORITHM_ECDSA_P256_SHA256.to_string();
    let mut section = toml_edit::Table::new();
    section.insert("enabled", toml_edit::value(true));
    section.insert("state_path", toml_edit::value(state_path.clone()));
    section.insert("policy_version", toml_edit::value("node-signing-v1"));
    section.insert("request_timeout_ms", toml_edit::value(5_000i64));
    section.insert("max_fee_units", toml_edit::value(1_000i64));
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

    let report = persist_document(profile, &original, &updated, Some(validator))
        .map_err(|err| err.to_string())?;
    Ok(json!({
        "applied": ["signer_service"],
        "backup": report.backup,
        "restart_required": true,
        "provider": "local-nep6",
        "state_path": state_path,
        "purposes": purposes,
        "account": {
            "address": account.address(),
            "script_hash": script_hash,
            "public_key_hex": public_key_hex,
        },
        "note": "the signer service starts on the next boot with the node wallet unlocked via NEO_WALLET_PASSWORD",
    }))
}

/// Parses the purposes requested for a generated signer configuration,
/// restricting them to the known single-sig wallet purposes.
fn parse_purposes(params: &JsonValue) -> Result<Vec<String>, String> {
    let requested: Vec<String> = params
        .get("purposes")
        .and_then(serde_json::Value::as_array)
        .map_or_else(
            || vec!["transaction".to_string()],
            |values| {
                values
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_string)
                    .collect()
            },
        );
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
