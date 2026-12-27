use super::*;

fn write_profile(dir: &std::path::Path, text: &str) -> std::path::PathBuf {
    let path = dir.join("neo_test.toml");
    std::fs::write(&path, text).expect("write profile");
    path
}

#[test]
fn redacts_provider_aliases_and_nested_credentials_but_keeps_public_identity() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("alias.toml");
    std::fs::write(
        &path,
        r#"
[p2p]
seed_nodes = ["127.0.0.1:10433"]
[provider]
AccessKey = "test-access-value"
connection-string = "test-database-value"
SigningKey = "test-signing-value"
EpochKey = "test-epoch-value"
public_key_hex = "public-id"
endpoints = ["https://example.org/?k=test-query-value"]
[provider.credentials]
value = "test-credential-value"
[[provider.tokens]]
value = "test-token-value"
"#,
    )
    .unwrap();
    let view = load_config_view(&path).unwrap();
    for output in [view.raw_masked, serde_json::to_string(&view.tree).unwrap()] {
        assert!(!output.contains("test-"));
        assert!(output.contains("public-id") && output.contains("127.0.0.1:10433"));
    }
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
fn browser_integers_preserve_float_settings_and_comments_without_rounding_large_values() {
    let dir = tempfile::tempdir().unwrap();
    let original = "[rpc]\n# execution limit\nmax_gas_invoke=50.0 # GAS\nport = 10332\n";
    let path = write_profile(dir.path(), original);
    let change = |key: &str, value| {
        apply_config_changes(
            &path,
            &[ConfigChange {
                table: "rpc".into(),
                key: key.into(),
                value,
            }],
            None,
        )
    };
    for value in [
        serde_json::json!(9_007_199_254_740_992_i64),
        serde_json::json!(-9_007_199_254_740_992_i64),
        serde_json::json!(u64::MAX),
    ] {
        assert!(change("max_gas_invoke", value).is_err());
    }
    assert!(change("port", serde_json::json!(10332.1)).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    assert!(!path.with_extension("toml.bak").exists());
    for value in [60, 0, 9_007_199_254_740_991_i64] {
        change("max_gas_invoke", serde_json::json!(value)).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let doc: toml_edit::DocumentMut = text.parse().unwrap();
        assert!(text.contains("# execution limit\nmax_gas_invoke=") && text.contains(" # GAS"));
        assert_eq!(doc["rpc"]["max_gas_invoke"].as_float(), Some(value as f64));
    }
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
    assert!(err.error_message().contains("unknown section"));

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
    assert!(err.error_message().contains("unknown key"));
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
    assert!(err.error_message().contains("masked placeholder"));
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
    assert!(err.error_message().contains("type mismatch"));
}

#[test]
fn apply_runs_embedded_validator_and_keeps_file_on_failure() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = write_profile(dir.path(), "[rpc]\nport = 10332\n");

    let validator: crate::admin::state::ConfigValidator =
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
    assert!(err.error_message().contains("bad config"));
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
    assert!(err.error_message().contains("masked placeholder"));
    assert!(std::fs::read_to_string(&path).unwrap().contains("deadbeef"));
}

#[test]
fn apply_refuses_deleting_secrets_and_editing_host_boundaries() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = write_profile(
        dir.path(),
        concat!(
            "[rpc]\n",
            "rpc_user = \"alice\"\n",
            "rpc_pass = \"secret\"\n",
            "bind_address = \"127.0.0.1\"\n",
            "ssl_cert = \"/etc/neo/cert.pem\"\n",
            "[storage]\n",
            "path = \"./data\"\n",
        ),
    );

    let view = load_config_view(&path).expect("view");
    assert_eq!(view.tree["rpc"]["bind_address"]["editable"], false);
    assert_eq!(view.tree["rpc"]["ssl_cert"]["editable"], false);
    assert_eq!(view.tree["storage"]["path"]["editable"], false);

    for (table, key) in [
        ("rpc", "rpc_user"),
        ("rpc", "rpc_pass"),
        ("rpc", "ssl_cert"),
        ("storage", "path"),
    ] {
        let err = apply_config_changes(
            &path,
            &[ConfigChange {
                table: table.into(),
                key: key.into(),
                value: serde_json::Value::Null,
            }],
            None,
        )
        .unwrap_err();
        assert!(
            err.error_message().contains("cannot be removed"),
            "{table}.{key}: {}",
            err.error_message()
        );
    }

    for (table, key, value) in [
        ("rpc", "bind_address", serde_json::json!("0.0.0.0")),
        ("rpc", "ssl_cert", serde_json::json!("/tmp/evil.pem")),
        ("storage", "path", serde_json::json!("/tmp/evil")),
    ] {
        let err = apply_config_changes(
            &path,
            &[ConfigChange {
                table: table.into(),
                key: key.into(),
                value,
            }],
            None,
        )
        .unwrap_err();
        assert!(
            err.error_message().contains("host security boundary"),
            "{table}.{key}: {}",
            err.error_message()
        );
    }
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
    let first = prepare_file(&path, "first").unwrap();
    let second = prepare_file(&path, "second").unwrap();
    assert_ne!(first.path(), second.path());
    assert_eq!(std::fs::read_to_string(first.path()).unwrap(), "first");
    assert_eq!(std::fs::read_to_string(second.path()).unwrap(), "second");
}

#[cfg(unix)]
#[test]
fn apply_keeps_the_profile_mode_on_backup_and_replacement() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let path = write_profile(dir.path(), "[rpc]\nrpc_pass = \"hunter2\"\nport = 10332\n");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod profile");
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

#[test]
fn inline_tables_inside_arrays_are_masked() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = write_profile(
        dir.path(),
        concat!(
            "[signer_service]\n",
            "providers = [\n",
            "  { id = \"remote-1\", remote = { client_private_key_path = \"/etc/neo/client.key\", api_token = \"tok-secret\" } },\n",
            "  [{ inner_secret = \"nested-secret\" }]\n",
            "]\n",
        ),
    );

    let view = load_config_view(&path).expect("view");
    let tree_json = serde_json::to_string(&view.tree).expect("tree json");
    for leaked in ["/etc/neo/client.key", "tok-secret", "nested-secret"] {
        assert!(
            !view.raw_masked.contains(leaked),
            "raw_masked leaks {leaked}"
        );
        assert!(!tree_json.contains(leaked), "tree leaks {leaked}");
    }
    assert!(
        view.raw_masked
            .contains("client_private_key_path = \"********\"")
    );
    assert!(view.raw_masked.contains("api_token = \"********\""));
    assert!(view.raw_masked.contains("inner_secret = \"********\""));
    assert!(view.raw_masked.contains("id = \"remote-1\""));
}
