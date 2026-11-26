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
];

/// Whole key words that denote key material unless the key says it is public.
const SECRET_WORDS: &[&str] = &["key", "wif"];

/// Returns `true` when a key name denotes a secret that must be masked.
fn is_secret_key(key: &str) -> bool {
    let lowered = key.to_lowercase();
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
/// Returns an error string describing the I/O or parse failure.
pub fn load_config_view(path: &Path) -> Result<ConfigView, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| format!("failed to read {}: {err}", path.display()))?;
    let mut document: toml_edit::DocumentMut = text
        .parse()
        .map_err(|err| format!("failed to parse {}: {err}", path.display()))?;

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
                section.insert(key.to_string(), describe_value(value, masked));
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
        if let toml_edit::Value::InlineTable(table) = value {
            for (nested_key, nested) in table.iter_mut() {
                mask_value(nested_key.get(), nested);
            }
        }
        return;
    }
    let decor = value.decor().clone();
    *value = toml_edit::Value::from(SECRET_MASK);
    *value.decor_mut() = decor;
}

/// Builds the per-key descriptor consumed by the UI.
fn describe_value(value: &toml_edit::Value, masked: bool) -> serde_json::Value {
    use toml_edit::Value as TomlValue;
    let kind = match value {
        TomlValue::String(_) => "string",
        TomlValue::Integer(_) => "integer",
        TomlValue::Float(_) => "float",
        TomlValue::Boolean(_) => "boolean",
        TomlValue::Datetime(_) => "datetime",
        TomlValue::Array(_) => "array",
        TomlValue::InlineTable(_) => "table",
    };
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
        // Arrays of scalars stay editable; inline tables and datetimes are not.
        "editable": matches!(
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
    validator: Option<&crate::state::ConfigValidator>,
) -> Result<ApplyReport, String> {
    if changes.is_empty() {
        return Err("no changes supplied".to_string());
    }

    let original = std::fs::read_to_string(path)
        .map_err(|err| format!("failed to read {}: {err}", path.display()))?;
    let mut document: toml_edit::DocumentMut = original
        .parse()
        .map_err(|err| format!("failed to parse {}: {err}", path.display()))?;

    let mut applied = Vec::new();
    for change in changes {
        let table = document
            .as_table_mut()
            .get_mut(&change.table)
            .and_then(|item| item.as_table_mut())
            .ok_or_else(|| format!("unknown section '{}'", change.table))?;

        if !table.contains_key(&change.key) {
            return Err(format!(
                "unknown key '{}.{}': only existing keys can be edited",
                change.table, change.key
            ));
        }

        if change.value.is_null() {
            table
                .remove(&change.key)
                .ok_or_else(|| format!("failed to remove '{}.{}'", change.table, change.key))?;
            applied.push(format!("{}.{}", change.table, change.key));
            continue;
        }

        let existing = table
            .get(&change.key)
            .and_then(|item| item.as_value())
            .cloned()
            .ok_or_else(|| {
                format!(
                    "'{}.{}' is not a scalar value and cannot be edited",
                    change.table, change.key
                )
            })?;

        if is_secret_key(&change.key)
            && change.value == serde_json::Value::String(SECRET_MASK.to_string())
        {
            return Err(format!(
                "'{}.{}': refusing to write the masked placeholder; type a real value",
                change.table, change.key
            ));
        }

        let new_value = json_to_toml(&change.value).ok_or_else(|| {
            format!(
                "'{}.{}': unsupported value type (expected scalar or array of scalars)",
                change.table, change.key
            )
        })?;

        if !toml_type_matches(&existing, &new_value) {
            return Err(format!(
                "'{}.{}': type mismatch (profile has '{}', change has '{}')",
                change.table,
                change.key,
                toml_kind(&existing),
                toml_kind(&new_value)
            ));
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
/// Returns an error string when validation or any I/O step fails; the file on
/// disk is unchanged in that case.
pub fn persist_document(
    path: &Path,
    original: &str,
    updated: &str,
    validator: Option<&crate::state::ConfigValidator>,
) -> Result<ApplyReport, String> {
    if let Some(validator) = validator
        && let Err(message) = validator(updated)
    {
        return Err(format!(
            "configuration rejected by the node loader: {message}"
        ));
    }

    // Backup, then atomic replace: write a temp file in the same directory
    // and rename over the profile. `std::fs::rename` replaces existing
    // destinations on both Unix and Windows. Both copies carry the secrets
    // of the profile, so they inherit its permission bits.
    let mode = profile_mode(path);
    let backup = backup_path(path);
    write_like_profile(&backup, original, mode)
        .map_err(|err| format!("failed to write backup {}: {err}", backup.display()))?;
    let temp = sibling_temp_path(path);
    write_like_profile(&temp, updated, mode)
        .map_err(|err| format!("failed to write {}: {err}", temp.display()))?;
    if let Err(err) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("failed to replace {}: {err}", path.display()));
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
    std::io::Write::write_all(&mut file, text.as_bytes())?;
    drop(file);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            target,
            std::fs::Permissions::from_mode(mode.unwrap_or(0o600)),
        )?;
    }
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
mod tests {
    use super::*;

    fn write_profile(dir: &std::path::Path, text: &str) -> std::path::PathBuf {
        let path = dir.join("neo_test.toml");
        std::fs::write(&path, text).expect("write profile");
        path
    }

    #[test]
    fn secret_keys_are_masked_in_view() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_profile(
            dir.path(),
            "[rpc]\nenabled = true\nrpc_pass = \"hunter2\"\nport = 10332\n",
        );

        let view = load_config_view(&path).expect("view");
        let rpc = view.tree.get("rpc").expect("rpc section");
        assert_eq!(rpc["rpc_pass"]["value"], SECRET_MASK);
        assert_eq!(rpc["rpc_pass"]["masked"], true);
        assert_eq!(rpc["port"]["value"], 10332);
        assert!(view.raw_masked.contains("********"));
        assert!(!view.raw_masked.contains("hunter2"));
    }

    #[test]
    fn apply_updates_existing_scalar_and_writes_backup() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_profile(dir.path(), "[rpc]\nport = 10332\nenabled = true\n");

        let report = apply_config_changes(
            &path,
            &[ConfigChange {
                table: "rpc".into(),
                key: "port".into(),
                value: serde_json::json!(20332),
            }],
            None,
        )
        .expect("apply");

        assert_eq!(report.applied, ["rpc.port"]);
        assert!(report.restart_required);
        let text = std::fs::read_to_string(&path).expect("reread");
        assert!(text.contains("port = 20332"));
        let backup = std::fs::read_to_string(&report.backup).expect("backup");
        assert!(backup.contains("port = 10332"));
    }

    #[test]
    fn apply_rejects_unknown_section_and_key() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_profile(dir.path(), "[rpc]\nport = 10332\n");

        let err = apply_config_changes(
            &path,
            &[ConfigChange {
                table: "nope".into(),
                key: "port".into(),
                value: serde_json::json!(1),
            }],
            None,
        )
        .unwrap_err();
        assert!(err.contains("unknown section"));

        let err = apply_config_changes(
            &path,
            &[ConfigChange {
                table: "rpc".into(),
                key: "brand_new".into(),
                value: serde_json::json!(1),
            }],
            None,
        )
        .unwrap_err();
        assert!(err.contains("unknown key"));
    }

    #[test]
    fn apply_rejects_masked_secret_placeholder() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_profile(dir.path(), "[rpc]\nrpc_pass = \"hunter2\"\n");

        let err = apply_config_changes(
            &path,
            &[ConfigChange {
                table: "rpc".into(),
                key: "rpc_pass".into(),
                value: serde_json::json!(SECRET_MASK),
            }],
            None,
        )
        .unwrap_err();
        assert!(err.contains("masked placeholder"));
        // The profile is untouched.
        assert!(std::fs::read_to_string(&path).unwrap().contains("hunter2"));
    }

    #[test]
    fn apply_rejects_type_mismatch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_profile(dir.path(), "[rpc]\nport = 10332\n");

        let err = apply_config_changes(
            &path,
            &[ConfigChange {
                table: "rpc".into(),
                key: "port".into(),
                value: serde_json::json!("not-a-port"),
            }],
            None,
        )
        .unwrap_err();
        assert!(err.contains("type mismatch"));
    }

    #[test]
    fn apply_runs_embedded_validator_and_keeps_file_on_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_profile(dir.path(), "[rpc]\nport = 10332\n");

        let validator: crate::state::ConfigValidator =
            std::sync::Arc::new(|_text: &str| Err("bad config".to_string()));

        let err = apply_config_changes(
            &path,
            &[ConfigChange {
                table: "rpc".into(),
                key: "port".into(),
                value: serde_json::json!(1),
            }],
            Some(&validator),
        )
        .unwrap_err();
        assert!(err.contains("bad config"));
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("port = 10332")
        );
    }

    #[test]
    fn apply_removes_key_on_null_value() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_profile(dir.path(), "[rpc]\nport = 10332\nenabled = true\n");

        apply_config_changes(
            &path,
            &[ConfigChange {
                table: "rpc".into(),
                key: "enabled".into(),
                value: serde_json::Value::Null,
            }],
            None,
        )
        .expect("apply");

        let text = std::fs::read_to_string(&path).expect("reread");
        assert!(!text.contains("enabled"));
        assert!(text.contains("port = 10332"));
    }

    #[test]
    fn apply_replaces_array_of_scalars() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_profile(
            dir.path(),
            "[p2p]\nseed_list = [\"seed1.neo.org:10333\", \"seed2.neo.org:10333\"]\n",
        );

        apply_config_changes(
            &path,
            &[ConfigChange {
                table: "p2p".into(),
                key: "seed_list".into(),
                value: serde_json::json!(["seed3.neo.org:10333"]),
            }],
            None,
        )
        .expect("apply");

        let text = std::fs::read_to_string(&path).expect("reread");
        assert!(text.contains("seed3.neo.org:10333"));
        assert!(!text.contains("seed1.neo.org"));
    }

    #[test]
    fn apply_preserves_comments() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_profile(
            dir.path(),
            "# operator note\n[rpc]\nport = 10332 # inline note\n",
        );

        apply_config_changes(
            &path,
            &[ConfigChange {
                table: "rpc".into(),
                key: "port".into(),
                value: serde_json::json!(20332),
            }],
            None,
        )
        .expect("apply");

        let text = std::fs::read_to_string(&path).expect("reread");
        assert!(text.contains("# operator note"));
        assert!(text.contains("# inline note"));
    }

    #[test]
    fn nested_tables_and_extended_secret_names_are_masked() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_profile(
            dir.path(),
            concat!(
                "[privacy]\ncommittee_epoch_key_hex = \"deadbeef\"\n",
                "[oracle]\nenabled = true\n[oracle.storage]\naccess_key = \"ak\"\npublic_key = \"pk\"\n",
                "[[oracle.feeds]]\nname = \"n\"\napi_key = \"sk\"\n",
                "[rpc]\nserver_private_key_path = \"/keys/rpc.pem\"\n",
                "max_scan_keys = 7\nseed_list = [\"seed1\"]\nbearer_signature_key = \"sig\"\n",
            ),
        );

        let view = load_config_view(&path).expect("view");
        for secret in ["deadbeef", "\"ak\"", "\"sk\"", "/keys/rpc.pem", "\"sig\""] {
            assert!(!view.raw_masked.contains(secret), "raw view leaks {secret}");
        }
        assert!(
            view.raw_masked
                .contains("committee_epoch_key_hex = \"********\"")
        );
        assert!(view.raw_masked.contains("access_key = \"********\""));
        assert!(view.raw_masked.contains("api_key = \"********\""));
        // Limits, public values, and plain host lists stay readable.
        for visible in [
            "public_key = \"pk\"",
            "max_scan_keys = 7",
            "seed_list = [\"seed1\"]",
            "enabled = true",
            "name = \"n\"",
        ] {
            assert!(view.raw_masked.contains(visible), "over-masked: {visible}");
        }
        for (table, key) in [
            ("privacy", "committee_epoch_key_hex"),
            ("rpc", "server_private_key_path"),
            ("rpc", "bearer_signature_key"),
        ] {
            assert_eq!(view.tree[table][key]["masked"], true, "{table}.{key}");
            assert_eq!(view.tree[table][key]["value"], SECRET_MASK);
        }
        assert_eq!(view.tree["rpc"]["max_scan_keys"]["masked"], false);
        assert_eq!(view.tree["rpc"]["max_scan_keys"]["value"], 7);
    }

    #[test]
    fn apply_refuses_the_masked_placeholder_for_extended_secret_names() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_profile(
            dir.path(),
            "[privacy]\ncommittee_epoch_key_hex = \"deadbeef\"\n",
        );

        let err = apply_config_changes(
            &path,
            &[ConfigChange {
                table: "privacy".into(),
                key: "committee_epoch_key_hex".into(),
                value: serde_json::json!(SECRET_MASK),
            }],
            None,
        )
        .unwrap_err();
        assert!(err.contains("masked placeholder"));
        assert!(std::fs::read_to_string(&path).unwrap().contains("deadbeef"));
    }

    #[test]
    fn apply_leaves_no_temp_file_behind() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_profile(dir.path(), "[rpc]\nport = 10332\n");

        let report = apply_config_changes(
            &path,
            &[ConfigChange {
                table: "rpc".into(),
                key: "port".into(),
                value: serde_json::json!(20332),
            }],
            None,
        )
        .expect("apply");

        let mut entries: Vec<PathBuf> = std::fs::read_dir(dir.path())
            .expect("readdir")
            .map(|entry| entry.expect("entry").path())
            .collect();
        entries.sort();
        let mut expected = vec![path.clone(), PathBuf::from(&report.backup)];
        expected.sort();
        assert_eq!(entries, expected, "only the profile and its backup remain");

        // Distinct temp names per write: concurrent edits cannot truncate
        // each other's staging file.
        assert_ne!(sibling_temp_path(&path), sibling_temp_path(&path));
    }

    #[cfg(unix)]
    #[test]
    fn apply_keeps_the_profile_mode_on_backup_and_replacement() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_profile(dir.path(), "[rpc]\nrpc_pass = \"hunter2\"\nport = 10332\n");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .expect("chmod profile");
        // A backup left by an older release may still be world-readable.
        let stale_backup = backup_path(&path);
        std::fs::write(&stale_backup, "stale").expect("stale backup");
        std::fs::set_permissions(&stale_backup, std::fs::Permissions::from_mode(0o644))
            .expect("chmod stale backup");

        let report = apply_config_changes(
            &path,
            &[ConfigChange {
                table: "rpc".into(),
                key: "port".into(),
                value: serde_json::json!(20332),
            }],
            None,
        )
        .expect("apply");

        let mode = |file: &Path| {
            std::fs::metadata(file)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode(&path), 0o600, "replacement widened the profile");
        assert_eq!(
            mode(Path::new(&report.backup)),
            0o600,
            "backup must not be more readable than the profile"
        );
        assert!(
            std::fs::read_to_string(&report.backup)
                .unwrap()
                .contains("hunter2"),
            "backup holds the secret and therefore needs the narrow mode"
        );
    }
}
