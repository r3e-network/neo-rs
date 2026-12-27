use anyhow::{Context, Result, bail};
use neo_oracle::OracleServiceSettings;
use neo_primitives::constants::MAX_BLOCK_SIZE;
use neo_rpc_server::application_logs::ApplicationLogsSettings;
use neo_rpc_server::tokens_tracker::TokensTrackerSettings;
use neo_system::state_service::{
    StateServiceSettings, UnhandledExceptionPolicy as StateExceptionPolicy,
};
use serde::Deserialize;
use std::{
    env, fs,
    path::{Component, Path, PathBuf},
    time::Duration,
};
use url::Url;

use super::{
    ApplicationLogsSection, DbftSection, DbftSettings, OracleServiceNeoFsSection,
    OracleServiceSection, StateServiceSection, TokensTrackerSection,
};

fn plugins_directory() -> PathBuf {
    match env::var_os("NEO_PLUGINS_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from("data/Plugins"),
    }
}

/// Data directory of `plugin` below the plugins root.
fn plugin_directory(plugin: &str) -> PathBuf {
    plugins_directory().join(plugin)
}

/// `<plugin>/<plugin>.json` config file of `plugin`.
fn plugin_config_path(plugin: &str) -> PathBuf {
    plugin_directory(plugin).join(format!("{plugin}.json"))
}

#[derive(Debug, Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct PluginConfig<T> {
    plugin_configuration: Option<T>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct ApplicationLogsPluginSection {
    path: Option<String>,
    network: Option<u32>,
    max_stack_size: Option<usize>,
    debug: Option<bool>,
    unhandled_exception_policy: Option<String>,
    retention_blocks: Option<u32>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct StateServicePluginSection {
    path: Option<String>,
    full_state: Option<bool>,
    network: Option<u32>,
    auto_verify: Option<bool>,
    max_find_result_items: Option<usize>,
    unhandled_exception_policy: Option<String>,
}

// `DBPath` is not reachable through `rename_all = "PascalCase"`, so this
// section keeps its explicit per-field renames.
#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct TokensTrackerPluginSection {
    #[serde(rename = "DBPath")]
    db_path: Option<String>,
    #[serde(rename = "TrackHistory")]
    track_history: Option<bool>,
    #[serde(rename = "MaxResults")]
    max_results: Option<u32>,
    #[serde(rename = "Network")]
    network: Option<u32>,
    #[serde(rename = "EnabledTrackers")]
    enabled_trackers: Vec<String>,
    #[serde(rename = "UnhandledExceptionPolicy")]
    unhandled_exception_policy: Option<String>,
    #[serde(rename = "RetentionBlocks")]
    retention_blocks: Option<u32>,
    #[serde(rename = "MaxTransfersPerAccount")]
    max_transfers_per_account: Option<u32>,
}

// `NeoFS` is not reachable through `rename_all = "PascalCase"`, so this
// section keeps its explicit per-field renames.
#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct OracleServicePluginSection {
    #[serde(rename = "Network")]
    network: Option<u32>,
    #[serde(rename = "Nodes")]
    nodes: Vec<String>,
    #[serde(rename = "MaxTaskTimeout")]
    max_task_timeout: Option<u64>,
    #[serde(rename = "MaxOracleTimeout")]
    max_oracle_timeout: Option<u64>,
    #[serde(rename = "AllowPrivateHost")]
    allow_private_host: Option<bool>,
    #[serde(rename = "AllowedContentTypes")]
    allowed_content_types: Vec<String>,
    #[serde(rename = "Https")]
    https: Option<super::OracleServiceHttpsSection>,
    #[serde(rename = "NeoFS")]
    neofs: Option<OracleServiceNeoFsSection>,
    #[serde(rename = "AutoStart")]
    auto_start: Option<bool>,
    #[serde(rename = "UnhandledExceptionPolicy")]
    unhandled_exception_policy: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct DbftPluginSection {
    recovery_logs: Option<String>,
    ignore_recovery_logs: Option<bool>,
    auto_start: Option<bool>,
    network: Option<u32>,
    max_block_size: Option<u32>,
    max_block_system_fee: Option<i64>,
    unhandled_exception_policy: Option<String>,
}

macro_rules! load_plugin_section {
    ($path:expr_2021, $section_ty:ty, $name:literal) => {{
        let path = $path;
        if !path.exists() {
            Ok::<Option<_>, anyhow::Error>(None)
        } else {
            let raw = fs::read_to_string(&path).with_context(|| {
                format!("unable to read {} config at {}", $name, path.display())
            })?;
            let config: PluginConfig<$section_ty> = serde_json::from_str(&raw)
                .with_context(|| format!("invalid {} config in {}", $name, path.display()))?;
            let Some(section) = config.plugin_configuration else {
                bail!(
                    "{} config at {} missing PluginConfiguration",
                    $name,
                    path.display()
                );
            };
            Ok::<Option<_>, anyhow::Error>(Some(section))
        }
    }};
}

pub(super) fn application_logs_section_settings(
    section: &ApplicationLogsSection,
    default_network: u32,
) -> ApplicationLogsSettings {
    build_application_logs_settings(
        default_network,
        section.path.clone(),
        section.network,
        section.max_stack_size,
        section.debug,
        section.unhandled_exception_policy.clone(),
        section.retention_blocks,
    )
}

pub(super) fn state_service_section_settings(
    section: &StateServiceSection,
    default_network: u32,
) -> StateServiceSettings {
    build_state_service_settings(
        default_network,
        section.path.clone(),
        section.full_state,
        section.network,
        section.auto_verify,
        section.max_find_result_items,
        section.unhandled_exception_policy.clone(),
    )
}

pub(super) fn tokens_tracker_section_settings(
    section: &TokensTrackerSection,
    default_network: u32,
) -> TokensTrackerSettings {
    build_tokens_tracker_settings(
        default_network,
        section.db_path.clone(),
        section.track_history,
        section.max_results,
        section.network,
        section.enabled_trackers.clone(),
        section.unhandled_exception_policy.clone(),
        section.retention_blocks,
        section.max_transfers_per_account,
    )
}

pub(super) fn oracle_service_section_settings(
    section: &OracleServiceSection,
    default_network: u32,
) -> OracleServiceSettings {
    build_oracle_service_settings(
        default_network,
        section.network,
        section.nodes.clone(),
        section.max_task_timeout,
        section.max_oracle_timeout,
        section.allow_private_host,
        section.allowed_content_types.clone(),
        section.https.clone(),
        section.neofs.clone(),
        section.auto_start,
        section.unhandled_exception_policy.clone(),
    )
}

pub(super) fn dbft_section_settings(section: &DbftSection, default_network: u32) -> DbftSettings {
    build_dbft_settings(
        default_network,
        section.recovery_logs.clone(),
        section.ignore_recovery_logs,
        section.auto_start,
        section.network,
        section.max_block_size,
        section.max_block_system_fee,
        section.unhandled_exception_policy.clone(),
        section.remote_signer.clone(),
    )
}

pub(super) fn load_application_logs_plugin_settings(
    default_network: u32,
) -> Result<Option<ApplicationLogsSettings>> {
    let Some(section) = load_plugin_section!(
        plugin_config_path("ApplicationLogs"),
        ApplicationLogsPluginSection,
        "ApplicationLogs"
    )?
    else {
        return Ok(None);
    };
    Ok(Some(build_application_logs_settings(
        default_network,
        section.path,
        section.network,
        section.max_stack_size,
        section.debug,
        section.unhandled_exception_policy,
        section.retention_blocks,
    )))
}

pub(super) fn load_state_service_plugin_settings(
    default_network: u32,
) -> Result<Option<StateServiceSettings>> {
    let Some(section) = load_plugin_section!(
        plugin_config_path("StateService"),
        StateServicePluginSection,
        "StateService"
    )?
    else {
        return Ok(None);
    };
    Ok(Some(build_state_service_settings(
        default_network,
        section.path,
        section.full_state,
        section.network,
        section.auto_verify,
        section.max_find_result_items,
        section.unhandled_exception_policy,
    )))
}

pub(super) fn load_tokens_tracker_plugin_settings(
    default_network: u32,
) -> Result<Option<TokensTrackerSettings>> {
    let Some(section) = load_plugin_section!(
        plugin_config_path("TokensTracker"),
        TokensTrackerPluginSection,
        "TokensTracker"
    )?
    else {
        return Ok(None);
    };
    Ok(Some(build_tokens_tracker_settings(
        default_network,
        section.db_path,
        section.track_history,
        section.max_results,
        section.network,
        section.enabled_trackers,
        section.unhandled_exception_policy,
        section.retention_blocks,
        section.max_transfers_per_account,
    )))
}

pub(super) fn load_oracle_service_plugin_settings(
    default_network: u32,
) -> Result<Option<OracleServiceSettings>> {
    let Some(section) = load_plugin_section!(
        plugin_config_path("OracleService"),
        OracleServicePluginSection,
        "OracleService"
    )?
    else {
        return Ok(None);
    };
    Ok(Some(build_oracle_service_settings(
        default_network,
        section.network,
        section.nodes,
        section.max_task_timeout,
        section.max_oracle_timeout,
        section.allow_private_host,
        section.allowed_content_types,
        section.https,
        section.neofs,
        section.auto_start,
        section.unhandled_exception_policy,
    )))
}

pub(super) fn load_dbft_plugin_settings(default_network: u32) -> Result<Option<DbftSettings>> {
    let Some(section) = load_plugin_section!(
        plugin_config_path("DBFTPlugin"),
        DbftPluginSection,
        "DBFTPlugin"
    )?
    else {
        return Ok(None);
    };
    Ok(Some(build_dbft_settings(
        default_network,
        section.recovery_logs,
        section.ignore_recovery_logs,
        section.auto_start,
        section.network,
        section.max_block_size,
        section.max_block_system_fee,
        section.unhandled_exception_policy,
        None,
    )))
}

/// Resolves a `{0}` network-templated plugin store path against `plugin`'s data directory.
fn resolve_plugin_store_path(template: &str, network: u32, plugin: &str) -> PathBuf {
    let path = PathBuf::from(format_network_path(template, network));
    if path.is_absolute() {
        path
    } else {
        plugin_directory(plugin).join(path)
    }
}

pub(crate) fn resolve_application_logs_store_path(settings: &ApplicationLogsSettings) -> PathBuf {
    resolve_plugin_store_path(&settings.path, settings.network, "ApplicationLogs")
}

pub(crate) fn resolve_tokens_tracker_store_path(
    settings: &TokensTrackerSettings,
) -> Result<PathBuf> {
    // Neo v3.11.6 checks for the literal placeholder before formatting the network ID.
    let mut template = settings.db_path.clone();
    if !template.contains("{0}") {
        template.push_str("_{0}");
    }
    if template.contains("{0:X8}") {
        template = template.replace("{0:X8}", "{0}");
    }
    if template.split("{0}").any(|s| s.contains(['{', '}'])) {
        bail!("unsupported TokensTracker DBPath template, use {{0}} for the network ID");
    }

    // A later `..` may remove the only network-specific component.
    let mut parents = 0;
    for part in Path::new(&template).components().rev() {
        match part {
            Component::ParentDir => parents += 1,
            Component::Normal(_) if parents > 0 => parents -= 1,
            Component::Normal(name) if name.to_string_lossy().contains("{0}") => {
                return Ok(resolve_plugin_store_path(
                    &template,
                    settings.network,
                    "TokensTracker",
                ));
            }
            _ => {}
        }
    }
    bail!("TokensTracker DBPath must retain the network ID after path normalization")
}

/// Check for an ambiguous pre-upgrade MDBX index without opening or creating either store.
pub(crate) fn legacy_tokens_tracker_store_path(
    settings: &TokensTrackerSettings,
    current: &Path,
) -> std::io::Result<Option<PathBuf>> {
    if settings.db_path.contains('{') || current.join("mdbx.dat").try_exists()? {
        return Ok(None);
    }
    let legacy = resolve_plugin_store_path(&settings.db_path, settings.network, "TokensTracker");
    if legacy.join("mdbx.dat").try_exists()? {
        return Ok(Some(legacy));
    }
    // Older Rust releases used the singular name when the path was omitted.
    if settings.db_path == "TokensBalanceData" {
        let previous_default = legacy.with_file_name("TokenBalanceData");
        if previous_default.join("mdbx.dat").try_exists()? {
            return Ok(Some(previous_default));
        }
    }
    Ok(None)
}

pub(crate) fn resolve_state_reads_store_path(path: Option<&str>, network: u32) -> PathBuf {
    resolve_plugin_store_path(path.unwrap_or("StateReads_{0}"), network, "StateReads")
}

fn format_network_path(template: &str, network: u32) -> String {
    template.replace("{0}", &format!("{network:08X}"))
}

fn build_application_logs_settings(
    default_network: u32,
    path: Option<String>,
    network: Option<u32>,
    max_stack_size: Option<usize>,
    debug: Option<bool>,
    unhandled_exception_policy: Option<String>,
    retention_blocks: Option<u32>,
) -> ApplicationLogsSettings {
    let path = path.unwrap_or_else(|| "ApplicationLogs_{0}".to_string());
    let network = network.unwrap_or(default_network);
    let max_stack_size = max_stack_size.unwrap_or(u16::MAX as usize);
    let debug = debug.unwrap_or(false);
    let exception_policy = parse_primitives_exception_policy(
        unhandled_exception_policy.as_deref(),
        neo_primitives::UnhandledExceptionPolicy::Ignore,
    );
    ApplicationLogsSettings::new(true, network, path, max_stack_size, debug, exception_policy)
        .with_retention_blocks(retention_blocks.filter(|&v| v > 0))
}

fn build_state_service_settings(
    default_network: u32,
    path: Option<String>,
    full_state: Option<bool>,
    network: Option<u32>,
    auto_verify: Option<bool>,
    max_find_result_items: Option<usize>,
    unhandled_exception_policy: Option<String>,
) -> StateServiceSettings {
    let path = path.unwrap_or_else(|| "Data_MPT_{0}".to_string());
    let network = network.unwrap_or(default_network);
    let full_state = full_state.unwrap_or(false);
    let auto_verify = auto_verify.unwrap_or(false);
    let max_find_result_items = max_find_result_items.unwrap_or(100);
    let exception_policy = parse_unhandled_exception_policy(
        unhandled_exception_policy.as_deref(),
        StateExceptionPolicy::StopPlugin,
    );
    StateServiceSettings {
        full_state,
        path,
        network,
        auto_verify,
        max_find_result_items,
        exception_policy,
    }
}

fn build_tokens_tracker_settings(
    default_network: u32,
    db_path: Option<String>,
    track_history: Option<bool>,
    max_results: Option<u32>,
    network: Option<u32>,
    enabled_trackers: Vec<String>,
    unhandled_exception_policy: Option<String>,
    retention_blocks: Option<u32>,
    max_transfers_per_account: Option<u32>,
) -> TokensTrackerSettings {
    let mut settings = TokensTrackerSettings::default();
    if let Some(path) = db_path {
        settings.db_path = path;
    }
    settings.track_history = track_history.unwrap_or(settings.track_history);
    settings.max_results = max_results.unwrap_or(settings.max_results);
    settings.network = network.unwrap_or(default_network);
    settings.retention_blocks = retention_blocks.filter(|&w| w > 0);
    settings.max_transfers_per_account = max_transfers_per_account.filter(|&n| n > 0);
    settings.enabled_trackers = enabled_trackers;
    if let Some(policy) = unhandled_exception_policy {
        settings.exception_policy =
            parse_primitives_exception_policy(Some(policy.as_str()), settings.exception_policy);
    }
    settings
}

fn build_dbft_settings(
    default_network: u32,
    recovery_logs: Option<String>,
    ignore_recovery_logs: Option<bool>,
    auto_start: Option<bool>,
    network: Option<u32>,
    max_block_size: Option<u32>,
    max_block_system_fee: Option<i64>,
    unhandled_exception_policy: Option<String>,
    remote_signer: Option<super::sections::DbftRemoteSignerSection>,
) -> DbftSettings {
    let mut settings = DbftSettings {
        role: None,
        recovery_logs: "ConsensusState".to_string(),
        ignore_recovery_logs: false,
        auto_start: false,
        network: default_network,
        max_block_size: MAX_BLOCK_SIZE as u32,
        max_block_system_fee: 2_000_000_000,
        exception_policy: neo_primitives::UnhandledExceptionPolicy::StopNode,
        remote_signer,
    };

    if let Some(value) = recovery_logs {
        settings.recovery_logs = value;
    }
    if let Some(ignore) = ignore_recovery_logs {
        settings.ignore_recovery_logs = ignore;
    }
    if let Some(auto_start) = auto_start {
        settings.auto_start = auto_start;
    }
    settings.network = network.unwrap_or(default_network);
    if let Some(size) = max_block_size {
        settings.max_block_size = size;
    }
    if let Some(fee) = max_block_system_fee {
        settings.max_block_system_fee = fee;
    }
    if let Some(policy) = unhandled_exception_policy {
        settings.exception_policy =
            parse_primitives_exception_policy(Some(policy.as_str()), settings.exception_policy);
    }

    settings
}

fn build_oracle_service_settings(
    default_network: u32,
    network: Option<u32>,
    nodes: Vec<String>,
    max_task_timeout: Option<u64>,
    max_oracle_timeout: Option<u64>,
    allow_private_host: Option<bool>,
    allowed_content_types: Vec<String>,
    https: Option<super::OracleServiceHttpsSection>,
    neofs: Option<OracleServiceNeoFsSection>,
    auto_start: Option<bool>,
    unhandled_exception_policy: Option<String>,
) -> OracleServiceSettings {
    let mut settings = OracleServiceSettings {
        network: network.unwrap_or(default_network),
        ..Default::default()
    };
    if !nodes.is_empty() {
        settings.nodes = nodes;
    }
    if let Some(timeout) = max_task_timeout {
        settings.max_task_timeout = Duration::from_millis(timeout);
    }
    if let Some(timeout) = max_oracle_timeout {
        settings.max_oracle_timeout = Duration::from_millis(timeout);
    }
    if let Some(allow) = allow_private_host {
        settings.allow_private_host = allow;
    }
    if !allowed_content_types.is_empty() {
        settings.allowed_content_types = allowed_content_types;
    }
    if let Some(https) = https {
        if let Some(timeout) = https.timeout {
            settings.https_timeout = Duration::from_millis(timeout);
        }
        if let Some(max_redirects) = https.max_redirects {
            settings.max_redirects = max_redirects.clamp(0, i64::from(u8::MAX)) as u8;
        }
    }
    if let Some(neofs) = neofs {
        apply_neofs_settings(&mut settings, neofs);
    }
    if let Some(auto_start) = auto_start {
        settings.auto_start = auto_start;
    }
    if let Some(policy) = unhandled_exception_policy {
        settings.exception_policy =
            parse_primitives_exception_policy(Some(policy.as_str()), settings.exception_policy);
    }
    settings.normalize();
    settings
}

fn apply_neofs_settings(settings: &mut OracleServiceSettings, neofs: OracleServiceNeoFsSection) {
    if let Some(endpoint) = neofs.endpoint {
        settings.neofs_endpoint = endpoint;
    }
    if let Some(timeout) = neofs.timeout {
        settings.neofs_timeout = Duration::from_millis(timeout);
    }
    if let Some(token) = neofs.bearer_token {
        settings.neofs_bearer_token = Some(token.to_string());
    }
    if let Some(signature) = neofs.bearer_signature {
        settings.neofs_bearer_signature = Some(signature.to_string());
    }
    if let Some(key) = neofs.bearer_signature_key {
        settings.neofs_bearer_signature_key = Some(key.to_string());
    }
    if let Some(wallet_connect) = neofs.wallet_connect {
        settings.neofs_wallet_connect = wallet_connect;
    }
    if let Some(auto_sign) = neofs.auto_sign_bearer {
        settings.neofs_auto_sign_bearer = auto_sign;
    }
    if let Some(use_grpc) = neofs.use_grpc {
        settings.neofs_use_grpc = use_grpc;
    }
}

fn parse_unhandled_exception_policy(
    value: Option<&str>,
    default_policy: StateExceptionPolicy,
) -> StateExceptionPolicy {
    let Some(raw) = value else {
        return default_policy;
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "ignore" => StateExceptionPolicy::Ignore,
        "stopplugin" => StateExceptionPolicy::StopPlugin,
        "stopnode" | "terminate" => StateExceptionPolicy::StopNode,
        _ => default_policy,
    }
}

fn parse_primitives_exception_policy(
    value: Option<&str>,
    default_policy: neo_primitives::UnhandledExceptionPolicy,
) -> neo_primitives::UnhandledExceptionPolicy {
    let Some(raw) = value else {
        return default_policy;
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "ignore" => neo_primitives::UnhandledExceptionPolicy::Ignore,
        "stopplugin" => neo_primitives::UnhandledExceptionPolicy::StopPlugin,
        "continue" => neo_primitives::UnhandledExceptionPolicy::Continue,
        "terminate" => neo_primitives::UnhandledExceptionPolicy::Terminate,
        "stopnode" => neo_primitives::UnhandledExceptionPolicy::StopNode,
        _ => default_policy,
    }
}

pub(super) fn validate_oracle_nodes(nodes: &[String]) -> Result<()> {
    for (index, node) in nodes.iter().enumerate() {
        // These are JSON-RPC peers, independent of the request's data protocol.
        // Keep operator credentials and query parameters out of diagnostics.
        if !Url::parse(node)
            .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
        {
            bail!("OracleService.Nodes[{index}] must be an absolute HTTP or HTTPS URL");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oracle_coordination_requires_http_endpoints_without_echoing_the_url() {
        for node in ["http://127.0.0.1:10100/", "https://oracle.example/rpc"] {
            validate_oracle_nodes(&[node.to_owned()]).unwrap();
        }
        for node in [
            "ftp://example.org/value",
            "neofs://container/object",
            "http://",
            "local-entry",
        ] {
            let err = validate_oracle_nodes(&[node.to_owned()]).unwrap_err();
            assert!(!err.to_string().contains(node));
        }
        validate_oracle_nodes(&[]).unwrap();
    }

    #[test]
    fn tracker_paths_keep_the_network_component() {
        for (template, expected) in [
            ("TokensBalanceData", "TokensBalanceData_334F454E"),
            (
                "nested/TokenBalanceData",
                "nested/TokenBalanceData_334F454E",
            ),
            ("{0}/index_{0}", "334F454E/index_334F454E"),
            ("{0}/archive/../index", "334F454E/archive/../index"),
            ("tracker_{0:X8}", "tracker_334F454E_334F454E"),
            ("", "_334F454E"),
        ] {
            let mut settings = TokensTrackerSettings {
                db_path: template.to_owned(),
                ..TokensTrackerSettings::default()
            };
            let mainnet = resolve_tokens_tracker_store_path(&settings).unwrap();
            assert!(mainnet.ends_with(expected), "{template}");
            settings.network = 894_710_606;
            let testnet = resolve_tokens_tracker_store_path(&settings).unwrap();
            assert!(testnet.ends_with(expected.replace("334F454E", "3554334E")));
        }
        for template in [
            "{{0}}",
            "bad_{1}",
            "bad_{",
            "{0}/../shared",
            "{0}/nested/../../shared",
        ] {
            let settings = TokensTrackerSettings {
                db_path: template.to_owned(),
                ..TokensTrackerSettings::default()
            };
            assert!(
                resolve_tokens_tracker_store_path(&settings).is_err(),
                "{template}"
            );
        }
    }

    #[test]
    fn tracker_legacy_probe_never_opens_an_index() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("tracker");
        let mut settings = TokensTrackerSettings {
            db_path: legacy.to_str().unwrap().to_owned(),
            ..TokensTrackerSettings::default()
        };
        let current = resolve_tokens_tracker_store_path(&settings).unwrap();
        assert_eq!(current, dir.path().join("tracker_334F454E"));
        let probe =
            |s: &TokensTrackerSettings| legacy_tokens_tracker_store_path(s, &current).unwrap();
        assert_eq!(probe(&settings), None);
        fs::create_dir(&legacy).unwrap();
        let marker = legacy.join("mdbx.dat");
        fs::write(&marker, b"old").unwrap();
        assert_eq!(probe(&settings), Some(legacy.clone()));
        assert!(!current.exists());
        fs::create_dir(&current).unwrap();
        assert_eq!(probe(&settings), Some(legacy));
        fs::write(current.join("mdbx.dat"), b"new").unwrap();
        assert_eq!(probe(&settings), None);
        settings.db_path.push_str("_{0}");
        assert_eq!(
            resolve_tokens_tracker_store_path(&settings).unwrap(),
            current
        );
        assert_eq!(probe(&settings), None);
        assert_eq!(fs::read(marker).unwrap(), b"old");
    }

    #[test]
    fn tracker_configuration_preserves_explicit_paths_and_empty_standards() {
        let settings = tokens_tracker_section_settings(&TokensTrackerSection::default(), 7);
        assert_eq!(settings.network, 7);
        assert_eq!(settings.db_path, "TokensBalanceData");
        assert!(settings.enabled_trackers.is_empty());
        for path in ["TokenBalanceData", "folder/{0}", "", " demo "] {
            let json =
                serde_json::json!({"PluginConfiguration":{"DBPath":path,"EnabledTrackers":[]}});
            let settings = TokensTrackerSettings::from_config(&json);
            assert_eq!(settings.db_path, path);
            assert!(!settings.enabled_nep11() && !settings.enabled_nep17());
        }
    }
}
