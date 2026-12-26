//! Config profile read/edit surface.
//!
//! Reads the node's TOML profile with [`toml_edit`] so edits preserve
//! comments and formatting, and applies a conservative write path:
//!
//! 1. only existing keys can be modified (no new keys),
//! 2. the value type must match the existing entry,
//! 3. masked secret placeholders are never written back,
//! 4. the full document is validated by the embedder's loader before write,
//! 5. the previous file is kept as `<profile>.bak` and the new file is
//!    written atomically (temp file + rename), both with the profile's own
//!    permission bits so the copies are never more readable than the original.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Placeholder shown for secret values; never accepted as a write value.
pub const SECRET_MASK: &str = "********";

/// Key fragments that always denote a secret value.
const SECRET_FRAGMENTS: &[&str] = &[
    "pass",
    "secret",
    "token",
    "credential",
    "private",
    "mnemonic",
    "api_key",
    "access_key",
    "signing_key",
    "key_hex",
    "epoch_key",
    "bearer",
    "seed",
];

/// Whole key words that denote key material unless the key says it is public.
const SECRET_WORDS: &[&str] = &["key", "wif", "pin"];

/// Returns `true` when a key name denotes a secret that must be masked.
fn is_secret_key(key: &str) -> bool {
    let lowered = key.to_lowercase();
    if matches!(lowered.as_str(), "seed_list" | "seeds") {
        return false;
    }
    if SECRET_FRAGMENTS
        .iter()
        .any(|fragment| lowered.contains(fragment))
    {
        return true;
    }
    // Bare `key`/`wif` words (e.g. `hsm_key`) are secrets too, but plurals
    // such as `max_scan_keys` are limits and anything `public` is not.
    !lowered.contains("public")
        && lowered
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
    /// TOML table path (e.g. `rpc` or `network`).
    pub table: String,
    /// Key inside the table.
    pub key: String,
    /// New value; `null` removes the key.
    pub value: serde_json::Value,
}

/// Result of a successful apply.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ApplyReport {
    /// Applied `table.key` entries.
    pub applied: Vec<String>,
    /// Backup file holding the previous profile.
    pub backup: String,
    /// The profile applies at next boot; no hot reload exists.
    pub restart_required: bool,
}

/// The masked profile view served to the console.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ConfigView {
    /// Section -> key -> descriptor.
    pub tree: serde_json::Map<String, serde_json::Value>,
    /// Full masked TOML text (for a raw view in the UI).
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
    let mut document: toml_edit::DocumentMut = text.parse().map_err(|err| {
        crate::rpc_error::RpcError::internal_server_error()
            .with_data(format!("failed to parse {}: {err}", path.display()))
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
                let masked = is_secret_key(key.get());
                let readonly = is_readonly_host_boundary_key(key.get());
                section.insert(key.to_string(), describe_value(value, masked, readonly));
            }
        }
        tree.insert(name.to_string(), serde_json::Value::Object(section));
    }

    Ok(ConfigView {
        tree,
        raw_masked: document.to_string(),
    })
}

/// Replaces every secret value under `table` with [`SECRET_MASK`],
/// descending into nested tables, arrays of tables, and inline tables.
fn mask_table(table: &mut toml_edit::Table) {
    for (key, item) in table.iter_mut() {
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

fn mask_value(key: &str, value: &mut toml_edit::Value) {
    if !is_secret_key(key) {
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
                mask_nested_value(element);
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
        "editable": !readonly && matches!(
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
    if changes.is_empty() {
        return Err(crate::rpc_error::RpcError::invalid_params().with_data("no changes supplied"));
    }

    let original = std::fs::read_to_string(path).map_err(|err| {
        crate::rpc_error::RpcError::internal_server_error()
            .with_data(format!("failed to read {}: {err}", path.display()))
    })?;
    let mut document: toml_edit::DocumentMut = original.parse().map_err(|err| {
        crate::rpc_error::RpcError::internal_server_error()
            .with_data(format!("failed to parse {}: {err}", path.display()))
    })?;

    let mut applied = Vec::new();
    for change in changes {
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

        if change.value.is_null() {
            if is_protected_from_delete(&change.key) {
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
            .get(&change.key)
            .and_then(|item| item.as_value())
            .cloned()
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

        let new_value = json_to_toml(&change.value).ok_or_else(|| {
            crate::rpc_error::RpcError::invalid_params().with_data(format!(
                "'{}.{}': unsupported value type (expected scalar or array of scalars)",
                change.table, change.key
            ))
        })?;

        if !toml_type_matches(&existing, &new_value) {
            return Err(
                crate::rpc_error::RpcError::invalid_params().with_data(format!(
                    "'{}.{}': type mismatch (profile has '{}', change has '{}')",
                    change.table,
                    change.key,
                    toml_kind(&existing),
                    toml_kind(&new_value)
                )),
            );
        }

        // Carry the old value's decor (prefix, suffix, inline comments) onto
        // the replacement so edits do not strip annotations from the profile.
        let mut replacement = new_value;
        *replacement.decor_mut() = existing.decor().clone();
        table.insert(&change.key, toml_edit::Item::Value(replacement));
        applied.push(format!("{}.{}", change.table, change.key));
    }

    let updated = document.to_string();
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
/// Returns an [`RpcError`] when validation or any I/O step fails; the file on
/// disk is unchanged in that case.
pub fn persist_document(
    path: &Path,
    original: &str,
    updated: &str,
    validator: Option<&crate::admin::state::ConfigValidator>,
) -> Result<ApplyReport, crate::rpc_error::RpcError> {
    if let Some(validator) = validator
        && let Err(message) = validator(updated)
    {
        return Err(
            crate::rpc_error::RpcError::invalid_params().with_data(format!(
                "configuration rejected by the node loader: {message}"
            )),
        );
    }

    // Backup, then atomic replace: write a temp file in the same directory
    // and rename over the profile. `std::fs::rename` replaces existing
    // destinations on both Unix and Windows. Both copies carry the secrets
    // of the profile, so they inherit its permission bits.
    let mode = profile_mode(path);
    let backup = backup_path(path);
    write_like_profile(&backup, original, mode).map_err(|err| {
        crate::rpc_error::RpcError::internal_server_error().with_data(format!(
            "failed to write backup {}: {err}",
            backup.display()
        ))
    })?;
    let temp = sibling_temp_path(path);
    write_like_profile(&temp, updated, mode).map_err(|err| {
        crate::rpc_error::RpcError::internal_server_error()
            .with_data(format!("failed to write {}: {err}", temp.display()))
    })?;
    if let Err(err) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(crate::rpc_error::RpcError::internal_server_error()
            .with_data(format!("failed to replace {}: {err}", path.display())));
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

fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".bak");
    path.with_file_name(name)
}

fn sibling_temp_path(path: &Path) -> PathBuf {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    // Unique per process and per write: a second in-flight edit must not
    // truncate the temp file the first one is about to rename into place.
    let suffix = format!(
        ".{}.{}.admin-tmp",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    );
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(&suffix);
    path.with_file_name(name)
}

/// Permission bits of the profile, used for its backup and temp copies.
#[cfg(unix)]
fn profile_mode(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .ok()
        .map(|metadata| metadata.permissions().mode() & 0o777)
}

#[cfg(not(unix))]
fn profile_mode(_path: &Path) -> Option<u32> {
    None
}

/// Writes `text` to `target` with the profile's permission bits.
///
/// On Unix the file is created with those bits (owner-only when they cannot
/// be read) instead of the process umask, and a pre-existing file with a
/// wider mode is narrowed back.
fn write_like_profile(target: &Path, text: &str, mode: Option<u32>) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode.unwrap_or(0o600));
    }
    #[cfg(not(unix))]
    let _ = mode;

    let mut file = options.open(target)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(mode.unwrap_or(0o600)))?;
    }
    std::io::Write::write_all(&mut file, text.as_bytes())?;
    file.sync_all()?;
    drop(file);
    Ok(())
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
    match (existing, new) {
        (TomlValue::String(_), TomlValue::String(_))
        | (TomlValue::Integer(_), TomlValue::Integer(_))
        | (TomlValue::Float(_), TomlValue::Float(_))
        | (TomlValue::Boolean(_), TomlValue::Boolean(_)) => true,
        // A float can be widened to an integer-compatible float, but not the
        // reverse: keep the policy strict and refuse silent conversions.
        (TomlValue::Array(_), TomlValue::Array(_)) => true,
        _ => false,
    }
}

fn json_to_toml(value: &serde_json::Value) -> Option<toml_edit::Value> {
    use toml_edit::Value as TomlValue;
    match value {
        serde_json::Value::String(s) => Some(TomlValue::from(s.as_str())),
        serde_json::Value::Bool(b) => Some(TomlValue::from(*b)),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(TomlValue::from(i))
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
