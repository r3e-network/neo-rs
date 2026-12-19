//! TOML profile validation and whitelisted field mutation helpers for the admin console.

use std::path::Path;
use std::sync::Arc;

use neo_protocol::ProtocolSettings;
use neo_rpc_server::admin::{ConfigValidator, JsonValue};

use crate::config::NodeConfig;

/// The write validator: the exact loader path the node itself uses at boot
/// (`NodeConfig` parse + `validate_node_config`), so the console can never
/// persist a profile the node would reject.
pub(super) fn profile_validator(
    protocol_settings: &ProtocolSettings,
    storage_path: Option<String>,
    backend_name: Option<String>,
    rpc_hardened: bool,
    has_cli_wallet: bool,
) -> ConfigValidator {
    let settings = protocol_settings.clone();
    Arc::new(move |text: &str| {
        let config: NodeConfig =
            toml::from_str(text).map_err(|err| format!("TOML parse error: {err}"))?;
        crate::startup::validate_node_config_with_wallet(
            &config,
            storage_path.as_deref(),
            backend_name.as_deref(),
            &settings,
            rpc_hardened,
            has_cli_wallet,
        )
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

/// Parses the profile with the node's own loader; report sources call this
/// per request so saved changes are reflected without a restart.
pub(super) fn load_profile(profile: &Path) -> Result<NodeConfig, String> {
    let text = read_profile(profile)?;
    toml::from_str(&text).map_err(|err| format!("failed to parse profile: {err}"))
}

/// Parses updated profile text with the node's loader.
pub(super) fn load_profile_text(updated: &str) -> Result<NodeConfig, String> {
    toml::from_str(updated).map_err(|err| format!("updated profile failed to parse: {err}"))
}

/// Builds a TOML string-array item (`toml_edit` has no `From<Vec<String>>`).
pub(super) fn toml_str_array(values: &[String]) -> toml_edit::Item {
    let mut array = toml_edit::Array::new();
    for value in values {
        array.push(value.as_str());
    }
    toml_edit::Item::Value(toml_edit::Value::Array(array))
}

/// Compares two wallet path references the way an operator would: canonical
/// when both exist, normalized text otherwise.
pub(super) fn wallet_paths_match(left: &Path, right: &Path) -> bool {
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => {
            let normalize = |path: &Path| {
                path.to_string_lossy()
                    .replace('\\', "/")
                    .trim_start_matches("./")
                    .to_lowercase()
            };
            normalize(left) == normalize(right)
        }
    }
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
        table.insert(key, item);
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
