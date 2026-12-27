//! TOML profile validation and whitelisted field mutation helpers for the admin console.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use neo_protocol::ProtocolSettings;
use neo_rpc_server::admin::{ConfigValidator, JsonValue};

use crate::cli::NodeCli;
use crate::config::NodeConfig;

/// Paths only. No secret bytes or full startup command are retained.
#[derive(Default)]
pub(super) struct ConsoleFiles {
    reserved: Vec<PathBuf>,
    inputs: Vec<PathBuf>,
    wallet_override: Option<PathBuf>,
}

impl ConsoleFiles {
    pub(super) fn new(cli: &NodeCli, policy: Option<&Path>) -> Self {
        let mut reserved = Vec::new();
        if let Some(path) = policy {
            reserved.push(path.to_owned());
        }
        if let Some(profile) = cli.config.as_deref() {
            reserved.push(profile.to_owned());
            reserved.push(neo_rpc_server::admin::config_api::backup_path(profile));
        }
        #[cfg(feature = "mcp")]
        if cli.agent {
            reserved.extend(
                [&cli.agent_token_file, &cli.agent_control_token_file]
                    .into_iter()
                    .flatten()
                    .cloned(),
            );
        }
        let inputs = [
            &cli.admin_token_file,
            &cli.neofs_wallet_pass_file,
            &cli.neofs_config,
            &cli.wallet,
            &cli.wallet_password_file,
            &cli.rpc_pass_file,
            &cli.rpc_tls_cert_password_file,
        ]
        .into_iter()
        .flatten()
        .cloned()
        .collect();
        Self {
            reserved,
            inputs,
            wallet_override: cli.wallet.clone(),
        }
    }

    fn conflicts(&self, path: &Path) -> bool {
        self.reserved
            .iter()
            .chain(&self.inputs)
            .any(|item| wallet_paths_match(item, path))
    }

    pub(super) fn check_wallet_destination(&self, path: &Path) -> Result<(), String> {
        if self.conflicts(path) {
            return Err(
                "choose a new wallet file separate from all console and credential files".into(),
            );
        }
        Ok(())
    }

    pub(super) fn validate(&self, config: &NodeConfig) -> Result<(), String> {
        let wallet = config
            .unlock_wallet
            .path
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(Path::new);
        let journal = config
            .signer_service
            .as_ref()
            .map(|s| s.state_path.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(Path::new);
        for (index, path) in self.reserved.iter().enumerate() {
            if self.reserved[..index]
                .iter()
                .chain(&self.inputs)
                .any(|p| wallet_paths_match(path, p))
                || wallet.is_some_and(|p| wallet_paths_match(path, p))
            {
                return Err("admin policy, profile and backup must be separate from each other, wallets and credentials".into());
            }
        }
        if journal.is_some_and(|path| {
            self.conflicts(path) || wallet.is_some_and(|p| wallet_paths_match(p, path))
        }) {
            return Err("use a separate signer journal file".into());
        }
        Ok(())
    }
}

// Replay startup's non-secret overrides without retaining the CLI, command
// arguments, RPC credentials, admin token, wallet password or their files.
// The validator only needs to know that a credential has been supplied.
pub(super) fn deployment_options(cli: &NodeCli, active: &NodeConfig) -> Arc<NodeCli> {
    let supplied = || "set-at-startup".to_owned();
    let user = cli.rpc_user.is_some()
        && active
            .rpc
            .rpc_user
            .as_deref()
            .is_some_and(|v| !v.trim().is_empty());
    let pass = (cli.rpc_pass.is_some()
        || cli.rpc_pass_file.is_some()
        || std::env::var_os("CREDENTIALS_DIRECTORY")
            .is_some_and(|d| Path::new(&d).join("neo_rpc_pass").is_file()))
        && active
            .rpc
            .rpc_pass
            .as_deref()
            .is_some_and(|v| !v.trim().is_empty());
    Arc::new(NodeCli {
        role: active.role,
        role_from_profile: cli.role_from_profile,
        startup_profile_revision: cli.startup_profile_revision.clone(),
        role_public_key: cli.role_public_key.clone(),
        rpc_hardened: cli.rpc_hardened,
        rpc_exchange: cli.rpc_exchange,
        admin_signing: cli.admin_signing,
        autopilot: cli.autopilot,
        web: cli.web,
        admin_bind: cli.admin_bind.clone(),
        admin_port: cli.admin_port,
        #[cfg(feature = "mcp")]
        agent: cli.agent,
        #[cfg(feature = "mcp")]
        agent_port: cli.agent_port,
        explorer: cli.explorer,
        explorer_port: cli.explorer_port,
        health_bind: cli.health_bind.clone(),
        health_port: cli.health_port,
        state_sync_sidecar_bind: cli.state_sync_sidecar_bind.clone(),
        network: cli.network.clone(),
        network_magic: cli.network_magic,
        storage: cli.storage.clone(),
        backend: cli.backend.clone(),
        storage_read_only: cli.storage_read_only,
        listen_port: cli.listen_port,
        seed_nodes: cli.seed_nodes.clone(),
        max_connections: cli.max_connections,
        min_connections: cli.min_connections,
        max_connections_per_address: cli.max_connections_per_address,
        broadcast_history_limit: cli.broadcast_history_limit,
        disable_compression: cli.disable_compression,
        block_time: cli.block_time,
        rpc_bind: cli.rpc_bind.clone(),
        rpc_port: cli.rpc_port,
        rpc_disable_cors: cli.rpc_disable_cors,
        rpc_user: user.then(supplied),
        rpc_pass: pass.then(supplied),
        rpc_tls_cert: cli.rpc_tls_cert.clone(),
        rpc_allowed_ips: cli.rpc_allowed_ips.clone(),
        rpc_allow_origins: cli.rpc_allow_origins.clone(),
        rpc_disabled_methods: cli.rpc_disabled_methods.clone(),
        logging_level: cli.logging_level.clone(),
        logging_format: cli.logging_format.clone(),
        logging_path: cli.logging_path.clone(),
        fast_sync: cli.fast_sync,
        no_fast_sync: cli.no_fast_sync,
        state_root: cli.state_root,
        state_root_full_state: cli.state_root_full_state,
        state_root_path: cli.state_root_path.clone(),
        execution_mode: cli.execution_mode.clone(),
        execution_serial: cli.execution_serial,
        ..Default::default()
    })
}

pub(super) fn deployed(text: &str, cli: &NodeCli) -> Result<NodeConfig, String> {
    let mut config = NodeConfig::parse_deployment_with_magic(
        text,
        cli.network.as_deref(),
        if cli.role_from_profile {
            None
        } else {
            cli.role
        },
        cli.network_magic,
    )
    .map_err(|_| "invalid profile or conflicting role/network settings".to_owned())?;
    if config.role != cli.role || config.neofs_node.is_some() {
        return Err("node identity changed, restart with the intended deployment".to_owned());
    }
    if let Some(key) = &cli.role_public_key {
        config.role_public_key = Some(key.clone());
    }
    crate::startup::cli::apply_cli_overrides(cli, &mut config);
    crate::startup::cli::resolve_role_paths(&mut config);
    Ok(config)
}

/// Replay non-secret overrides and check the proposed profile with startup's
/// preflight. Opening the wallet and initializing its backend happen at boot.
pub(super) fn profile_validator(
    protocol_settings: &ProtocolSettings,
    cli: Arc<NodeCli>,
    has_cli_wallet: bool,
    files: Arc<ConsoleFiles>,
) -> ConfigValidator {
    let settings = protocol_settings.clone();
    Arc::new(move |text: &str| {
        let config = deployed(text, &cli)?;
        files.validate(&config)?;
        let proposed = config.protocol_settings();
        if proposed.network != settings.network
            || proposed.standby_committee != settings.standby_committee
            || proposed.validators_count != settings.validators_count
        {
            return Err("the profile now targets a different network".into());
        }
        if cli.rpc_exchange && (has_cli_wallet || config.unlock_wallet.is_active) {
            return Err("exchange deployment requires a zero-wallet node".into());
        }
        if cli.admin_signing {
            super::validate_signing_profile(&config, files.wallet_override.as_deref())
                .map_err(|e| e.to_string())?;
        }
        crate::startup::validate_node_config_with_wallet(
            &config,
            config.storage.path.as_deref(),
            config.storage_backend(),
            &proposed,
            cli.rpc_hardened || cli.rpc_exchange,
            has_cli_wallet,
            Some(&cli),
        )
        .map(|_| ())
        .map_err(|err| format!("{err}"))
    })
}

pub(super) fn required_str(params: &JsonValue, key: &str) -> Result<String, String> {
    params
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("'{key}' is required"))
}

pub(super) fn read_profile(profile: &Path) -> Result<String, String> {
    std::fs::read_to_string(profile)
        .map_err(|err| format!("failed to read {}: {err}", profile.display()))
}

pub(super) fn read_for_change(profile: &Path, params: &JsonValue) -> Result<String, String> {
    let text = read_profile(profile)?;
    if let Some(expected) = params.get("revision")
        && expected.as_str() != Some(&neo_rpc_server::admin::config_api::profile_revision(&text))
    {
        return Err("profile changed, reload before editing".into());
    }
    Ok(text)
}

/// Parses updated profile text with the node's loader.
pub(super) fn load_profile_text(updated: &str) -> Result<NodeConfig, String> {
    toml::from_str(updated).map_err(|_| "updated profile failed to parse".to_string())
}

/// Builds a TOML string-array item (`toml_edit` has no `From<Vec<String>>`).
pub(super) fn toml_str_array(values: &[String]) -> toml_edit::Item {
    let mut array = toml_edit::Array::new();
    for value in values {
        array.push(value.as_str());
    }
    toml_edit::Item::Value(toml_edit::Value::Array(array))
}

/// Compare existing paths and prospective files, resolving the nearest
/// existing ancestor before comparing the remaining file names.
pub(super) fn wallet_paths_match(left: &Path, right: &Path) -> bool {
    fn resolved(path: &Path) -> PathBuf {
        let path = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
        for ancestor in path.ancestors() {
            if let Ok(mut base) = ancestor.canonicalize()
                && let Ok(rest) = path.strip_prefix(ancestor)
            {
                for component in rest.components() {
                    match component {
                        std::path::Component::ParentDir => {
                            base.pop();
                        }
                        std::path::Component::Normal(name) => base.push(name),
                        _ => {}
                    }
                }
                return base;
            }
        }
        path
    }
    let (left, right) = (resolved(left), resolved(right));
    left == right || cfg!(windows) && left.as_os_str().eq_ignore_ascii_case(right.as_os_str())
}

/// Returns the named sub-table, creating it when the profile does not carry
/// the section yet (a role card can enable a section the profile omitted).
pub(super) fn ensure_table<'a>(
    parent: &'a mut toml_edit::Table,
    name: &str,
) -> Result<&'a mut toml_edit::Table, String> {
    if parent.get(name).is_none() {
        parent.insert(name, toml_edit::Item::Table(toml_edit::Table::new()));
    }
    parent
        .get_mut(name)
        .and_then(toml_edit::Item::as_table_mut)
        .ok_or_else(|| format!("'{name}' is not a table"))
}

/// Update the spelling already accepted by the profile loader, including
/// aliases such as Enabled and AutoStart. A second spelling of the same
/// field would make the next deserialization fail with a duplicate field.
pub(super) fn set_field(table: &mut toml_edit::Table, key: &str, mut item: toml_edit::Item) {
    let name = table
        .iter()
        .find_map(|(existing, _)| {
            existing
                .replace('_', "")
                .eq_ignore_ascii_case(&key.replace('_', ""))
                .then(|| existing.to_owned())
        })
        .unwrap_or_else(|| key.to_owned());
    if let Some(existing) = table.get_mut(&name) {
        if let (Some(previous), Some(next)) = (existing.as_value(), item.as_value_mut()) {
            *next.decor_mut() = previous.decor().clone();
        }
        *existing = item;
    } else {
        table.insert(&name, item);
    }
}

/// Copies the whitelisted fields from a JSON object into a TOML table.
/// Supported shapes: booleans, integers, strings, and string arrays (the only
/// array shape any role or telemetry section uses).
pub(super) fn apply_fields(
    table: &mut toml_edit::Table,
    fields: &JsonValue,
    allowed: &[&str],
    prefix: &str,
    applied: &mut Vec<String>,
) -> Result<(), String> {
    let object = fields
        .as_object()
        .ok_or_else(|| format!("'{prefix}' fields must be a JSON object"))?;
    for key in allowed {
        let Some(value) = object.get(*key) else {
            continue;
        };
        let item = json_to_toml_item(value)
            .ok_or_else(|| format!("'{prefix}.{key}' has an unsupported value type"))?;
        // These serde aliases differ by more than spelling or casing.
        // Scope them to their section: rpc.port and p2p.max_connections
        // are separate, ordinary fields.
        let name = match (prefix, *key) {
            ("p2p", "listen_port") if table.contains_key("port") || table.contains_key("Port") => {
                "port"
            }
            ("rpc", "max_connections") if table.contains_key("MaxConcurrentConnections") => {
                "MaxConcurrentConnections"
            }
            _ => key,
        };
        set_field(table, name, item);
        applied.push(format!("{prefix}.{key}"));
    }
    Ok(())
}

/// Converts one console JSON value into a TOML item, rejecting shapes the
/// role and telemetry sections cannot hold (floats, nested objects,
/// mixed-type arrays).
fn json_to_toml_item(value: &JsonValue) -> Option<toml_edit::Item> {
    match value {
        JsonValue::Bool(flag) => Some(toml_edit::value(*flag)),
        JsonValue::String(text) => Some(toml_edit::value(text.as_str())),
        JsonValue::Number(number) => number.as_i64().map(toml_edit::value),
        JsonValue::Array(values) => {
            let mut array = toml_edit::Array::new();
            for value in values {
                array.push(value.as_str()?);
            }
            Some(toml_edit::Item::Value(toml_edit::Value::Array(array)))
        }
        _ => None,
    }
}

/// Fills a freshly created provider's `limits` sub-table with the crate
/// defaults. The section requires the table to exist; the values match the
/// defaults an omitted limit would produce.
pub(super) fn insert_default_model_limits(provider: &mut toml_edit::Table) {
    let mut circuit_breaker = toml_edit::Table::new();
    circuit_breaker.insert("failure_threshold", toml_edit::value(3i64));
    circuit_breaker.insert("open_for_ms", toml_edit::value(30_000i64));
    let mut limits = toml_edit::Table::new();
    limits.insert("request_timeout_ms", toml_edit::value(15_000i64));
    limits.insert("max_concurrency", toml_edit::value(2i64));
    limits.insert("request_budget", toml_edit::value(100i64));
    limits.insert("token_budget", toml_edit::value(100_000i64));
    limits.insert("max_retries", toml_edit::value(2i64));
    limits.insert("retry_backoff_ms", toml_edit::value(100i64));
    limits.insert("circuit_breaker", toml_edit::Item::Table(circuit_breaker));
    provider.insert("limits", toml_edit::Item::Table(limits));
}

#[test]
fn profile_preview_uses_proposed_peers_and_preserves_chain_identity() {
    let cli = Arc::new(NodeCli {
        role: Some(crate::config::NodeRole::Dev),
        network_magic: Some(99102612),
        ..Default::default()
    });
    let profile = "role='dev'\n[p2p]\nseed_nodes=[]";
    let active = deployed(profile, &cli).unwrap();
    let validator = profile_validator(&active.protocol_settings(), cli, false, Arc::default());
    validator(profile).unwrap();
    let peers = profile.replace("[]", "['127.0.0.1:5555']");
    assert!(validator(&peers).unwrap_err().contains("standby_committee"));
    let key = neo_wallets::KeyPair::generate().unwrap();
    let committee = format!(
        "{peers}\n[network]\nnetwork_type='private'\nnetwork_magic=99102612\nstandby_committee=['{}']",
        neo_cryptography::Hex::encode(key.compressed_public_key())
    );
    assert!(
        validator(&committee)
            .unwrap_err()
            .contains("different network")
    );
}

#[test]
fn profile_preview_validates_the_same_network_and_signer_as_startup() {
    use crate::config::NodeRole;
    use neo_primitives::constants::TESTNET_MAGIC;
    let key = neo_wallets::KeyPair::generate().unwrap();
    let public = neo_cryptography::Hex::encode(key.compressed_public_key());
    for (role, purpose) in [
        (NodeRole::Consensus, "consensus"),
        (NodeRole::StateValidator, "state_root"),
    ] {
        let text = format!(
            r#"
role = "{role}"
role_public_key = "{public}"
[signer_service]
enabled = true
state_path = "journal"
quota_limit_units = 100
[[signer_service.providers]]
id = "selected"
type = "nep6"
enabled = true
default = true
security_level = "software"
purposes = ["{purpose}"]
canonical_encodings = ["neo-n3-sign-data-v1"]
algorithms = ["ecdsa-p256-sha256"]
[[signer_service.providers.keys]]
key_id = "signer"
version = 1
account = "{}"
public_key_hex = "{public}"
purposes = ["{purpose}"]
"#,
            key.get_script_hash()
        );
        let cli = Arc::new(NodeCli {
            role: Some(role),
            network_magic: Some(TESTNET_MAGIC),
            ..Default::default()
        });
        let active = deployed(&text, &cli).unwrap();
        assert_eq!(active.role_preview()["p2p_port"], 20333);
        let validator = profile_validator(&active.protocol_settings(), cli, true, Arc::default());
        validator(&text).unwrap();
        let incompatible = text.replace("nep6", "remote");
        assert!(
            validator(&incompatible)
                .unwrap_err()
                .contains("neo-n3-sign-data-v1")
        );
        assert!(validator(&format!("{text}\n[network]\nnetwork_type='mainnet'")).is_err());
    }
}
