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
//!    written atomically (temp file + rename).

use std::path::Path;

/// Placeholder shown for secret values; never accepted as a write value.
pub const SECRET_MASK: &str = "********";

/// Returns `true` when a key name denotes a secret that must be masked.
fn is_secret_key(key: &str) -> bool {
    let lowered = key.to_lowercase();
    ["pass", "secret", "token", "credential"]
        .iter()
        .any(|fragment| lowered.contains(fragment))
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

    let mut tree = serde_json::Map::new();
    for (name, item) in document.as_table_mut().iter_mut() {
        let Some(table) = item.as_table_mut() else {
            continue;
        };
        let mut section = serde_json::Map::new();
        for (key, value) in table.iter_mut() {
            if let Some(value) = value.as_value_mut() {
                let masked = is_secret_key(key.get());
                if masked {
                    let decor = value.decor().clone();
                    *value = toml_edit::Value::from(SECRET_MASK);
                    *value.decor_mut() = decor;
                }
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
    if let Some(validator) = validator
        && let Err(message) = validator(&updated)
    {
        return Err(format!(
            "configuration rejected by the node loader: {message}"
        ));
    }

    // Backup, then atomic replace: write a temp file in the same directory
    // and rename over the profile. `std::fs::rename` replaces existing
    // destinations on both Unix and Windows.
    let backup = backup_path(path);
    std::fs::write(&backup, &original)
        .map_err(|err| format!("failed to write backup {}: {err}", backup.display()))?;
    let temp = sibling_temp_path(path);
    std::fs::write(&temp, &updated)
        .map_err(|err| format!("failed to write {}: {err}", temp.display()))?;
    std::fs::rename(&temp, path)
        .map_err(|err| format!("failed to replace {}: {err}", path.display()))?;

    tracing::info!(
        target: "neo::admin",
        profile = %path.display(),
        applied = applied.len(),
        "node profile updated via admin console"
    );

    Ok(ApplyReport {
        applied,
        backup: backup.display().to_string(),
        restart_required: true,
    })
}

fn backup_path(path: &Path) -> std::path::PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".bak");
    path.with_file_name(name)
}

fn sibling_temp_path(path: &Path) -> std::path::PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".admin-tmp");
    path.with_file_name(name)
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
}
