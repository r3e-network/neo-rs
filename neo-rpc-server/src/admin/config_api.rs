//! Config profile read/edit surface.
//!
//! The view omits comments and masks recognized secret fields. Edits use
//! [`toml_edit`] on the original profile to preserve comments and formatting.
//!
//! 1. Check the supplied revision against the current profile.
//! 2. Patch only editable, existing keys. Preserve TOML types. A null value
//!    requests removal of an eligible field.
//! 3. Validate the merged document with the supplied validator. Stop here
//!    for previews.
//! 4. Recheck the original before replacing the backup and the profile.
//!    Publish each file by rename using owner-only files on Unix.

use crate::rpc_error::RpcError;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// Placeholder shown for secret values; never accepted as a write value.
pub const SECRET_MASK: &str = "********";

const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

/// Key fragments that always denote a secret value.
const SECRET_FRAGMENTS: &[&str] = &[
    "pass",
    "secret",
    "token",
    "credential",
    "private",
    "mnemonic",
    "apikey",
    "authorization",
    "connectionstring",
    "rpcuser",
    "accesskey",
    "signingkey",
    "keyhex",
    "epochkey",
    "bearer",
    "seed",
];

/// Whole key words that denote key material unless the key says it is public.
const SECRET_WORDS: &[&str] = &["key", "wif", "pin"];

/// Returns `true` when a key name denotes a secret that must be masked.
fn is_secret_key(key: &str) -> bool {
    let normalized = normalize_config_key(key);
    if matches!(
        normalized.as_str(),
        "seedlist" | "seednodes" | "seeds" | "publickeyhex" | "rolepublickey" | "publickey"
    ) {
        return false;
    }
    if SECRET_FRAGMENTS
        .iter()
        .any(|fragment| normalized.contains(fragment))
    {
        return true;
    }
    // Bare `key`/`wif` words (e.g. `hsm_key`) are secrets too, but plurals
    // such as `max_scan_keys` are limits and anything `public` is not.
    !normalized.contains("public")
        && key
            .to_ascii_lowercase()
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| SECRET_WORDS.contains(&word))
}

/// Canonicalizes a TOML key name by stripping `_` / `-` separators and
/// ASCII-lowercasing so snake_case, kebab-case, and C# PascalCase aliases
/// (e.g. `BindAddress`, `WalletDirectory`, `RpcPass`, `AllowedIps`) cannot
/// bypass host security boundary checks.
fn normalize_config_key(key: &str) -> String {
    key.bytes()
        .filter(|b| !matches!(b, b'_' | b'-'))
        .map(|b| b.to_ascii_lowercase() as char)
        .collect()
}

/// Returns `true` when a key denotes a host-level security boundary (paths,
/// TLS files, listen bind address, storage backend, RPC extension gates, or
/// downgrade toggles) that must be modified on disk by the host operator
/// rather than via the web console.
fn is_readonly_host_boundary_key(key: &str) -> bool {
    let norm = normalize_config_key(key);
    matches!(
        norm.as_str(),
        "path"
            | "walletdirectory"
            | "bindaddress"
            | "listenaddress"
            | "readonly"
            | "backend"
            | "engine"
            | "recoverylogs"
            | "allowedips"
            | "alloworigins"
            | "corsenabled"
            | "enablecors"
            | "enablemcp"
            | "enableexperimentalmethods"
            | "allowdiagnostic"
            | "enabledeferredrelay"
            | "allowsimulation"
            | "allowsimulated"
            | "allowdebuginproduction"
            | "allowprivatehost"
            | "allowephemeralcvmkey"
            | "allowplaintextepochkey"
            | "authenabled"
            | "disabledmethods"
            | "trustedauthorities"
            | "minisvsvn"
            | "ignorerecoverylogs"
            | "credentialenv"
    ) || norm.ends_with("path")
        || norm.ends_with("dir")
        || norm.starts_with("ssl")
        || norm.starts_with("tls")
        || norm.starts_with("expected")
}

/// Only ordinary, existing node settings belong in the general editor.
/// Credentials, provider wiring and deployment boundaries have separate flows.
fn web_editable(section: &str, key: &str, value: &toml_edit::Value) -> bool {
    if is_secret_key(key)
        || is_readonly_host_boundary_key(key)
        || matches!(
            normalize_config_key(key).as_str(),
            "network"
                | "networkmagic"
                | "networktype"
                | "magic"
                | "autoverify"
                | "autostart"
                | "trustedstateroot"
                | "endpoint"
                | "url"
                | "auth"
                | "maxblocksize"
                | "maxblocksystemfee"
                | "allowinsecure"
                | "validatorscount"
                | "nodes"
                | "exceptionpolicy"
                | "unhandledexceptionpolicy"
        )
        || !matches!(
            section,
            "rpc"
                | "network"
                | "p2p"
                | "storage"
                | "execution"
                | "mempool"
                | "logging"
                | "state_service"
                | "application_logs"
                | "state_reads"
                | "tokens_tracker"
                | "oracle_service"
                | "dbft"
        )
    {
        return false;
    }
    if section == "network"
        || (key.eq_ignore_ascii_case("enabled")
            && matches!(section, "dbft" | "oracle_service" | "state_service"))
    {
        return false;
    }
    fn scalar(v: &toml_edit::Value) -> bool {
        match v {
            toml_edit::Value::String(s) => s.value() != SECRET_MASK && !sensitive_url(s.value()),
            toml_edit::Value::Boolean(_) => true,
            toml_edit::Value::Integer(i) => i.value().unsigned_abs() <= MAX_SAFE_INTEGER,
            toml_edit::Value::Float(f) => f.value().is_finite(),
            _ => false,
        }
    }
    value
        .as_array()
        .map_or_else(|| scalar(value), |a| a.iter().all(scalar))
}

// A restart invalidates open editors. The revision must change for masked
// edits too, without publishing a reusable digest of a secret-bearing profile.
/// Computes an opaque version of the original profile for embedder-specific editors.
pub fn profile_revision(text: &str) -> String {
    use sha2::{Digest, Sha256};
    static SALT: LazyLock<[u8; 32]> = LazyLock::new(rand::random);
    hex::encode(
        Sha256::new()
            .chain_update(*SALT)
            .chain_update(text)
            .finalize(),
    )
}

/// Returns `true` when a key must never be deleted via `value: null` through
/// the web console (secrets, auth/TLS controls, TEE measurement pins, or
/// disabled-method guardrails).
fn is_protected_from_delete(key: &str) -> bool {
    let norm = normalize_config_key(key);
    is_secret_key(key)
        || is_readonly_host_boundary_key(key)
        || matches!(
            norm.as_str(),
            "rpcuser"
                | "rpcpass"
                | "trustedauthorities"
                | "disabledmethods"
                | "minisvsvn"
                | "ignorerecoverylogs"
        )
        || norm.starts_with("expected")
}

/// One requested edit: `table.key` set to a JSON scalar (or array of
/// scalars), or removed when `value` is `null`.
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct ConfigChange {
    /// Top-level TOML section such as `rpc` or `mempool`.
    pub table: String,
    /// Key inside the table.
    pub key: String,
    /// New value; `null` removes the key.
    pub value: serde_json::Value,
}

/// Result of a successful profile preview or save.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ApplyReport {
    /// Affected `table.key` entries.
    pub applied: Vec<String>,
    /// Backup file holding the previous profile. Empty for a preview.
    pub backup: String,
    /// The proposed changes take effect on the next boot after saving.
    pub restart_required: bool,
}

/// The masked profile view served to the console.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ConfigView {
    /// Opaque version used to reject saves from an out-of-date editor.
    pub revision: String,
    /// Section -> key -> descriptor.
    pub tree: serde_json::Map<String, serde_json::Value>,
    /// Re-serialized masked TOML without comments.
    pub raw_masked: String,
}

/// Reads and masks the profile at `path`.
///
/// # Errors
///
/// Returns an [`RpcError`] describing the I/O or parse failure.
pub fn load_config_view(path: &Path) -> Result<ConfigView, crate::rpc_error::RpcError> {
    let text = std::fs::read_to_string(path).map_err(|err| {
        crate::rpc_error::RpcError::internal_server_error()
            .with_data(format!("failed to read {}: {err}", path.display()))
    })?;
    // Re-serialize the view to drop all comments, including lines containing
    // retired credentials. Edits still use the unmodified document on disk.
    let invalid = || RpcError::internal_server_error().with_data("invalid TOML node profile");
    let table = toml::from_str::<toml::Table>(&text).map_err(|_| invalid())?;
    let clean = toml::to_string(&table).map_err(|_| invalid())?;
    let mut document: toml_edit::DocumentMut = clean.parse().map_err(|_| {
        crate::rpc_error::RpcError::internal_server_error().with_data("invalid TOML node profile")
    })?;

    // Mask first, at every depth, so both the raw text and the descriptors
    // below are derived from already-redacted values.
    mask_table(document.as_table_mut());

    let mut tree = serde_json::Map::new();
    for (name, item) in document.as_table_mut().iter_mut() {
        let Some(table) = item.as_table_mut() else {
            continue;
        };
        let mut section = serde_json::Map::new();
        for (key, value) in table.iter_mut() {
            if let Some(value) = value.as_value_mut() {
                let masked = is_secret_key(key.get()) || value.as_str() == Some(SECRET_MASK);
                let readonly = !web_editable(name.get(), key.get(), value);
                section.insert(key.to_string(), describe_value(value, masked, readonly));
            }
        }
        tree.insert(name.to_string(), serde_json::Value::Object(section));
    }

    Ok(ConfigView {
        revision: profile_revision(&text),
        tree,
        raw_masked: document.to_string(),
    })
}

/// Replaces every secret value under `table` with [`SECRET_MASK`],
/// descending into nested tables, arrays of tables, and inline tables.
fn mask_table(table: &mut toml_edit::Table) {
    for (key, item) in table.iter_mut() {
        // A table of credentials can use neutral field names such as
        // "name" and "value". Do not treat the entire tokens_tracker
        // service (or provider keys containing public metadata) as secret.
        if matches!(
            normalize_config_key(key.get()).as_str(),
            "credentials"
                | "credential"
                | "secrets"
                | "secret"
                | "tokens"
                | "headers"
                | "auth"
                | "privatekeys"
        ) && (item.is_table() || item.is_array_of_tables())
        {
            *item = toml_edit::value(SECRET_MASK);
            continue;
        }
        match item {
            toml_edit::Item::Value(value) => mask_value(key.get(), value),
            toml_edit::Item::Table(nested) => mask_table(nested),
            toml_edit::Item::ArrayOfTables(array) => {
                for nested in array.iter_mut() {
                    mask_table(nested);
                }
            }
            toml_edit::Item::None => {}
        }
    }
}

/// Use the same display rule in the raw profile, service cards and signer
/// reports. Some node clients also accept a host:port without a URI scheme.
pub fn display_endpoint(text: &str) -> &str {
    if text.contains(['@', '?', '#']) || text.contains(SECRET_MASK) {
        SECRET_MASK
    } else {
        text
    }
}

fn sensitive_url(text: &str) -> bool {
    (text.contains("://") || text.contains(':')) && display_endpoint(text) == SECRET_MASK
}

fn mask_value(key: &str, value: &mut toml_edit::Value) {
    if !is_secret_key(key) && !value.as_str().is_some_and(sensitive_url) {
        mask_nested_value(value);
        return;
    }
    let decor = value.decor().clone();
    *value = toml_edit::Value::from(SECRET_MASK);
    *value.decor_mut() = decor;
}

fn mask_nested_value(value: &mut toml_edit::Value) {
    match value {
        toml_edit::Value::InlineTable(table) => {
            for (nested_key, nested) in table.iter_mut() {
                mask_value(nested_key.get(), nested);
            }
        }
        toml_edit::Value::Array(array) => {
            for element in array.iter_mut() {
                mask_value("", element);
            }
        }
        _ => {}
    }
}

/// Builds the per-key descriptor consumed by the UI.
fn describe_value(value: &toml_edit::Value, masked: bool, readonly: bool) -> serde_json::Value {
    use toml_edit::Value as TomlValue;
    let kind = toml_kind(value);
    let rendered = match value {
        TomlValue::String(s) => serde_json::Value::String(s.value().clone()),
        TomlValue::Integer(i) => {
            serde_json::Value::from(i.value().to_string().parse::<i64>().unwrap_or_default())
        }
        TomlValue::Float(f) => {
            serde_json::Value::from(f.value().to_string().parse::<f64>().unwrap_or_default())
        }
        TomlValue::Boolean(b) => serde_json::Value::Bool(*b.value()),
        TomlValue::Datetime(d) => serde_json::Value::String(d.to_string()),
        TomlValue::Array(array) => {
            let items: Vec<serde_json::Value> = array
                .iter()
                .map(|item| match item {
                    TomlValue::String(s) => serde_json::Value::String(s.value().clone()),
                    other => serde_json::Value::String(other.to_string()),
                })
                .collect();
            serde_json::Value::Array(items)
        }
        TomlValue::InlineTable(t) => serde_json::Value::String(t.to_string()),
    };
    serde_json::json!({
        "type": kind,
        "value": rendered,
        "masked": masked,
        // Arrays of scalars stay editable unless the key is a host security boundary.
        "editable": !masked && !readonly && matches!(
            value,
            TomlValue::String(_) | TomlValue::Integer(_) | TomlValue::Float(_) | TomlValue::Boolean(_) | TomlValue::Array(_)
        ),
    })
}

/// Applies `changes` to the profile at `path`.
///
/// See the module docs for the write policy. Validation errors and policy
/// violations are returned as user-facing error strings (HTTP 400).
pub fn apply_config_changes(
    path: &Path,
    changes: &[ConfigChange],
    validator: Option<&crate::admin::state::ConfigValidator>,
) -> Result<ApplyReport, crate::rpc_error::RpcError> {
    edit_config(path, changes, validator, None, false)
}

pub(super) fn edit_config(
    path: &Path,
    changes: &[ConfigChange],
    validator: Option<&crate::admin::state::ConfigValidator>,
    expected: Option<&str>,
    preview: bool,
) -> Result<ApplyReport, RpcError> {
    if changes.is_empty() {
        return Err(crate::rpc_error::RpcError::invalid_params().with_data("no changes supplied"));
    }

    let original = std::fs::read_to_string(path).map_err(|err| {
        crate::rpc_error::RpcError::internal_server_error()
            .with_data(format!("failed to read {}: {err}", path.display()))
    })?;
    if expected.is_some_and(|id| id != profile_revision(&original)) {
        return Err(RpcError::invalid_params().with_data("profile changed, reload before editing"));
    }
    let mut document: toml_edit::DocumentMut = original.parse().map_err(|_| {
        crate::rpc_error::RpcError::internal_server_error().with_data("invalid TOML node profile")
    })?;

    let mut applied = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for change in changes {
        if !seen.insert((&change.table, &change.key)) {
            return Err(RpcError::invalid_params().with_data("duplicate configuration field"));
        }
        let table = document
            .as_table_mut()
            .get_mut(&change.table)
            .and_then(|item| item.as_table_mut())
            .ok_or_else(|| {
                crate::rpc_error::RpcError::invalid_params()
                    .with_data(format!("unknown section '{}'", change.table))
            })?;

        if !table.contains_key(&change.key) {
            return Err(
                crate::rpc_error::RpcError::invalid_params().with_data(format!(
                    "unknown key '{}.{}': only existing keys can be edited",
                    change.table, change.key
                )),
            );
        }

        let editable = table[&change.key]
            .as_value()
            .is_some_and(|v| web_editable(&change.table, &change.key, v));
        if change.value.is_null() {
            if !editable || is_protected_from_delete(&change.key) {
                return Err(
                    crate::rpc_error::RpcError::invalid_params().with_data(format!(
                        "'{}.{}' is security-protected and cannot be removed via the web console",
                        change.table, change.key
                    )),
                );
            }
            table.remove(&change.key).ok_or_else(|| {
                crate::rpc_error::RpcError::internal_server_error().with_data(format!(
                    "failed to remove '{}.{}'",
                    change.table, change.key
                ))
            })?;
            applied.push(format!("{}.{}", change.table, change.key));
            continue;
        }

        if is_readonly_host_boundary_key(&change.key) {
            return Err(crate::rpc_error::RpcError::invalid_params().with_data(format!(
                "'{}.{}' is a host security boundary and cannot be modified via the web console",
                change.table, change.key
            )));
        }

        let existing = table
            .get_mut(&change.key)
            .and_then(toml_edit::Item::as_value_mut)
            .ok_or_else(|| {
                crate::rpc_error::RpcError::invalid_params().with_data(format!(
                    "'{}.{}' is not a scalar value and cannot be edited",
                    change.table, change.key
                ))
            })?;

        if is_secret_key(&change.key) && change.value.as_str() == Some(SECRET_MASK) {
            return Err(
                crate::rpc_error::RpcError::invalid_params().with_data(format!(
                    "'{}.{}': refusing to write the masked placeholder; type a real value",
                    change.table, change.key
                )),
            );
        }

        if !editable {
            return Err(RpcError::invalid_params()
                .with_data("protected field cannot be modified through the general editor"));
        }
        let mut new_value = json_to_toml(&change.value).ok_or_else(|| {
            crate::rpc_error::RpcError::invalid_params().with_data(format!(
                "'{}.{}': unsupported value type (expected scalar or array of scalars)",
                change.table, change.key
            ))
        })?;

        // JSON.stringify(60.0) is "60". Keep the profile's float type when
        // the browser supplied an exactly representable integer. The inverse
        // would hide a fractional input on integer-only fields such as ports.
        if existing.is_float()
            && let Some(number) = new_value.as_integer()
            && number.unsigned_abs() <= MAX_SAFE_INTEGER
        {
            new_value = toml_edit::Value::from(number as f64);
        }
        if !toml_type_matches(existing, &new_value)
            || !web_editable(&change.table, &change.key, &new_value)
        {
            return Err(
                crate::rpc_error::RpcError::invalid_params().with_data(format!(
                    "'{}.{}': type mismatch (profile has '{}', change has '{}')",
                    change.table,
                    change.key,
                    toml_kind(existing),
                    toml_kind(&new_value)
                )),
            );
        }

        // Replacing the key would also discard its preceding comments.
        *new_value.decor_mut() = existing.decor().clone();
        *existing = new_value;
        applied.push(format!("{}.{}", change.table, change.key));
    }

    let updated = document.to_string();
    if preview {
        validate_profile(&updated, validator)?;
        return Ok(ApplyReport {
            applied,
            backup: String::new(),
            restart_required: true,
        });
    }
    let mut report = persist_document(path, &original, &updated, validator)?;
    report.applied = applied;
    Ok(report)
}

/// Validates, backs up, and atomically replaces the profile.
///
/// Shared by the console's own edit path and by embedder operator actions
/// (wallet wiring, credential rotation) that modify the document directly.
/// `original` is the pre-edit text kept as `<profile>.bak`.
///
/// # Errors
///
/// Returns an [`RpcError`] if validation, staging or replacement fails.
/// The backup may already have been published when profile replacement
/// fails. A directory sync failure after publication is logged.
pub fn persist_document(
    path: &Path,
    original: &str,
    updated: &str,
    validator: Option<&crate::admin::state::ConfigValidator>,
) -> Result<ApplyReport, crate::rpc_error::RpcError> {
    validate_profile(updated, validator)?;
    // All profile writers, including wallet/role actions, share this final
    // compare and replace. Keep validation outside the critical section.
    static SAVE: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
    let _guard = SAVE.lock();
    let current = || {
        if !path.symlink_metadata().is_ok_and(|m| m.is_file())
            || !std::fs::read_to_string(path).is_ok_and(|s| s == original)
        {
            return Err(RpcError::invalid_params()
                .with_data("profile changed or no longer a regular file, reload before editing"));
        }
        Ok(())
    };
    current()?;
    let backup = backup_path(path);
    let replacement = prepare_file(path, updated)?;
    prepare_file(&backup, original)?
        .persist(&backup)
        .map_err(|_| {
            RpcError::internal_server_error().with_data("cannot replace profile backup")
        })?;
    current()?;
    replacement
        .persist(path)
        .map_err(|_| RpcError::internal_server_error().with_data("cannot replace node profile"))?;
    #[cfg(unix)]
    if let Err(err) = std::fs::File::open(directory(path)).and_then(|dir| dir.sync_all()) {
        tracing::warn!(target: "neo::admin", %err, "profile replaced, directory sync failed");
    }

    tracing::info!(
        target: "neo::admin",
        profile = %path.display(),
        "node profile updated via admin console"
    );

    Ok(ApplyReport {
        applied: Vec::new(),
        backup: backup.display().to_string(),
        restart_required: true,
    })
}

/// Destination of the previous revision, reserved for atomic console edits.
pub fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".bak");
    path.with_file_name(name)
}

fn validate_profile(
    updated: &str,
    validator: Option<&crate::admin::state::ConfigValidator>,
) -> Result<(), RpcError> {
    if let Some(validator) = validator
        && let Err(message) = validator(updated)
    {
        return Err(
            crate::rpc_error::RpcError::invalid_params().with_data(format!(
                "configuration rejected by the node loader: {message}"
            )),
        );
    }

    Ok(())
}

fn directory(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

// Same-directory temporary files are owner-only on Unix. Publish by rename
// so a failed write can never leave a partial profile or truncate a backup.
fn prepare_file(path: &Path, text: &str) -> Result<tempfile::NamedTempFile, RpcError> {
    let write = || -> std::io::Result<_> {
        let mut tmp = tempfile::NamedTempFile::new_in(directory(path))?;
        tmp.write_all(text.as_bytes())?;
        tmp.as_file().sync_all()?;
        Ok(tmp)
    };
    write()
        .map_err(|_| RpcError::internal_server_error().with_data("cannot stage profile or backup"))
}

fn toml_kind(value: &toml_edit::Value) -> &'static str {
    use toml_edit::Value as TomlValue;
    match value {
        TomlValue::String(_) => "string",
        TomlValue::Integer(_) => "integer",
        TomlValue::Float(_) => "float",
        TomlValue::Boolean(_) => "boolean",
        TomlValue::Datetime(_) => "datetime",
        TomlValue::Array(_) => "array",
        TomlValue::InlineTable(_) => "table",
    }
}

fn toml_type_matches(existing: &toml_edit::Value, new: &toml_edit::Value) -> bool {
    use toml_edit::Value as TomlValue;
    matches!(
        (existing, new),
        (TomlValue::String(_), TomlValue::String(_))
            | (TomlValue::Integer(_), TomlValue::Integer(_))
            | (TomlValue::Float(_), TomlValue::Float(_))
            | (TomlValue::Boolean(_), TomlValue::Boolean(_))
            | (TomlValue::Array(_), TomlValue::Array(_))
    )
}

fn json_to_toml(value: &serde_json::Value) -> Option<toml_edit::Value> {
    use toml_edit::Value as TomlValue;
    match value {
        serde_json::Value::String(s) => Some(TomlValue::from(s.as_str())),
        serde_json::Value::Bool(b) => Some(TomlValue::from(*b)),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(TomlValue::from(i))
            } else if n.is_u64() {
                // TOML has only signed i64 integers. Do not round via f64.
                None
            } else {
                n.as_f64().map(TomlValue::from)
            }
        }
        serde_json::Value::Array(items) => {
            let mut array = toml_edit::Array::new();
            for item in items {
                array.push(json_to_toml(item)?);
            }
            Some(TomlValue::Array(array))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests;
