#![allow(dead_code, unused_imports)]

use super::super::*;
use super::*;
use crate::test_support::{read_workspace_file, workspace_root};
use neo_protocol::ProtocolSettings;
use std::sync::Mutex;
use std::{env, fs};
use tempfile::TempDir;

/// Explicitly disabling the deprecated section stays silent.
#[test]
fn storage_prefetch_explicitly_disabled_is_inert() {
    let cfg: NodeConfig = toml::from_str(
        r#"
        [storage]
        path = "Data_Test"

        [storage.prefetch]
        enabled = false
        count = 16
        confidence_threshold = 90
        "#,
    )
    .expect("disabled prefetch table should parse");

    assert!(!cfg.storage_prefetch_deprecated_enabled());
}

/// Legacy opt-in TOML still parses and flags the deprecation warning.
#[test]
fn storage_prefetch_section_parses_deprecated_values() {
    let cfg: NodeConfig = toml::from_str(
        r#"
        [storage]
        path = "Data_Test"

        [storage.prefetch]
        enabled = true
        count = 12
        confidence_threshold = 75
        min_observations = 6

        [storage.prefetch.limits]
        max_scan_keys = 96
        max_admit_keys = 10
        max_admit_bytes = 131072
        "#,
    )
    .expect("legacy prefetch table should still parse");

    assert!(cfg.storage_prefetch_deprecated_enabled());
}

/// Unknown keys inside the deprecated prefetch table are rejected, like every other section.
#[test]
fn storage_prefetch_rejects_unknown_fields() {
    let err = toml::from_str::<NodeConfig>(
        r#"
        [storage.prefetch]
        enabled = true
        magic = 1
        "#,
    )
    .expect_err("unknown prefetch field should be rejected");
    let msg = err.to_string().to_ascii_lowercase();
    assert!(msg.contains("unknown"), "unexpected error message: {msg}");
}

/// The canonical example config and built-in profiles must keep deprecated prefetch disabled.
#[test]
fn bundled_configs_keep_prefetch_disabled() {
    let cfg: NodeConfig = toml::from_str(include_str!("../../../../config/config.example.toml"))
        .expect("config/config.example.toml should parse");
    assert!(
        !cfg.storage_prefetch_deprecated_enabled(),
        "config.example.toml must ship with deprecated prefetch disabled"
    );
    for name in ["mainnet", "testnet"] {
        let cfg = NodeConfig::built_in_profile(name)
            .unwrap_or_else(|err| panic!("{name} profile should build: {err}"));
        assert!(
            !cfg.storage_prefetch_deprecated_enabled(),
            "{name} profile must ship with deprecated prefetch disabled"
        );
    }
}

/// An unset `row_cache_size` keeps deriving the row cache from the block cache.
#[test]
fn storage_row_cache_absent_keeps_derived_default() {
    let cfg: NodeConfig = toml::from_str(
        r#"
        [storage]
        path = "Data_Test"
        cache_size = 1024
        "#,
    )
    .expect("storage table without row_cache_size should parse");

    let storage = cfg.storage_config();
    assert_eq!(storage.cache_size, Some(1024 * MIB));
    assert_eq!(
        storage.row_cache_size_bytes, None,
        "an absent knob must keep the derived row cache"
    );
}

/// `row_cache_size = 0` is the documented way to disable the row cache.
#[test]
fn storage_row_cache_zero_disables_the_cache() {
    let cfg: NodeConfig = toml::from_str(
        r#"
        [storage]
        row_cache_size = 0
        "#,
    )
    .expect("a zero row cache should parse");

    assert_eq!(cfg.storage_config().row_cache_size_bytes, Some(0));
}

/// An explicit size is converted from MiB and forwarded verbatim.
#[test]
fn storage_row_cache_explicit_size_is_forwarded_in_bytes() {
    let cfg: NodeConfig = toml::from_str(
        r#"
        [storage]
        row_cache_size = 256
        "#,
    )
    .expect("an explicit row cache should parse");

    assert_eq!(cfg.storage_config().row_cache_size_bytes, Some(256 * MIB));
}

/// The Neo CLI spelling is accepted as an alias, like every other storage key.
#[test]
fn storage_row_cache_accepts_pascal_case_alias() {
    let cfg: NodeConfig = toml::from_str(
        r#"
        [storage]
        RowCacheSize = 384
        "#,
    )
    .expect("the PascalCase alias should parse");

    assert_eq!(cfg.storage_config().row_cache_size_bytes, Some(384 * MIB));
}

/// A misspelled key must still fail closed instead of being silently ignored.
#[test]
fn storage_rejects_unknown_row_cache_field() {
    let err = toml::from_str::<NodeConfig>(
        r#"
        [storage]
        row_cache_sizes = 256
        "#,
    )
    .expect_err("a misspelled row cache key should be rejected");
    let msg = err.to_string().to_ascii_lowercase();
    assert!(msg.contains("unknown"), "unexpected error message: {msg}");
}

#[test]
fn dockerfiles_copy_every_workspace_member() {
    // `scripts/` holds the container entrypoint, not a crate.
    let mut expected: std::collections::BTreeSet<String> = workspace_members()
        .iter()
        .map(|member| member.split('/').next().unwrap_or(member).to_string())
        .collect();
    expected.insert("scripts".to_string());

    for dockerfile in ["Dockerfile", "deployment/mainnet/Dockerfile"] {
        let copied = copied_directories(&read_workspace_file(dockerfile));
        assert_eq!(
            copied, expected,
            "{dockerfile}: copied directories must match the workspace members"
        );
        for dir in &copied {
            assert!(
                workspace_root().join(dir).is_dir(),
                "{dockerfile} copies {dir}/, which does not exist"
            );
        }
    }
}

#[test]
fn docker_builders_copy_embedded_templates_before_cargo_build() {
    for path in ["Dockerfile", "deployment/mainnet/Dockerfile"] {
        let contents = read_workspace_file(path);
        let (inputs, _) = contents.split_once("RUN cargo build").expect("build step");
        for template in [
            "config/config.example.toml",
            "deployment/neofs/neofs-storage.toml",
        ] {
            let copy = format!("COPY {template} ./{template}");
            assert!(
                inputs.lines().any(|line| line.trim() == copy),
                "{path} must copy {template} into the builder"
            );
        }
    }
}

#[test]
fn dockerfiles_match_the_pinned_toolchain() {
    let channel = read_workspace_file("rust-toolchain.toml")
        .lines()
        .filter_map(|line| line.trim().strip_prefix("channel = "))
        .next()
        .unwrap_or_else(|| panic!("no channel in rust-toolchain.toml"))
        .trim_matches('"')
        .to_string();
    assert!(
        channel.split('.').count() == 3,
        "rust-toolchain.toml must pin an exact version, found {channel}"
    );

    for dockerfile in ["Dockerfile", "deployment/mainnet/Dockerfile"] {
        let text = read_workspace_file(dockerfile);
        let bases: Vec<&str> = text
            .lines()
            .filter(|line| line.trim_start().starts_with("FROM "))
            .map(|line| line.split_whitespace().nth(1).expect("FROM <image>"))
            .collect();
        assert!(bases.len() >= 2, "{dockerfile}: builder and runtime stages");
        assert_eq!(
            bases[0],
            format!("rust:{channel}-bookworm"),
            "{dockerfile}: the builder must use the pinned toolchain"
        );
        let distro = bases[0].rsplit('-').next().expect("builder distro");
        assert!(
            bases[1..]
                .iter()
                .any(|base| *base == format!("debian:{distro}-slim")),
            "{dockerfile}: the runtime must run on the builder's distro ({distro}), found {}",
            bases[1..].join(", ")
        );
    }
}

#[test]
fn deployment_image_shares_the_root_build() {
    // deployment/mainnet/Dockerfile documents that its builder stage is
    // instruction-for-instruction the root one, so one cached compile serves
    // both images.
    assert_eq!(
        builder_stage(&read_workspace_file("Dockerfile")),
        builder_stage(&read_workspace_file("deployment/mainnet/Dockerfile")),
        "builder stages drifted apart"
    );
}

#[test]
fn validate_config_rejects_invalid_rpc_bind_address_and_accepts_bracketed_ipv6() {
    let settings = neo_protocol::ProtocolSettings::default();
    let mut cfg = NodeConfig::default();
    // RPC disabled: bracketed wildcard is a valid address literal (auth not required).
    cfg.rpc.bind_address = Some("[::]".to_string());
    crate::startup::validate_node_config(&cfg, None, None, &settings, false)
        .expect("bracketed wildcard IPv6 should normalize and validate");

    cfg.rpc.bind_address = Some("not-an-ip".to_string());
    let err = crate::startup::validate_node_config(&cfg, None, None, &settings, false)
        .expect_err("invalid rpc.bind_address must fail validation");
    assert!(err.to_string().contains("Invalid rpc.bind_address"));
}

#[test]
fn validate_config_refuses_non_loopback_rpc_without_auth() {
    let settings = neo_protocol::ProtocolSettings::default();
    let mut cfg = NodeConfig::default();
    cfg.rpc.enabled = true;
    cfg.rpc.bind_address = Some("0.0.0.0".to_string());
    let err = crate::startup::validate_node_config(&cfg, None, None, &settings, false)
        .expect_err("non-loopback RPC without auth must fail closed");
    assert!(
        err.to_string().contains("not loopback"),
        "unexpected error: {err}"
    );

    cfg.rpc.bind_address = Some("[::]".to_string());
    let err = crate::startup::validate_node_config(&cfg, None, None, &settings, false)
        .expect_err("IPv6 unspecified without auth must fail closed");
    assert!(err.to_string().contains("not loopback"));

    // Loopback remains fine without auth.
    cfg.rpc.bind_address = Some("127.0.0.1".to_string());
    crate::startup::validate_node_config(&cfg, None, None, &settings, false)
        .expect("loopback RPC without auth is allowed");

    // Credentials alone enable HTTP Basic auth, including on unnamed nodes.
    cfg.rpc.bind_address = Some("0.0.0.0".to_string());
    cfg.rpc.rpc_user = Some("neo".to_string().into());
    cfg.rpc.rpc_pass = Some("s3cret-rpc-pass".to_string().into());
    let err = crate::startup::validate_node_config(&cfg, None, None, &settings, false)
        .expect_err("remote credentials require TLS");
    assert!(err.to_string().contains("--rpc-tls-cert"));
    cfg.rpc.tls_cert_file = Some("not-read-by-profile-validation.pem".into());
    crate::startup::validate_node_config(&cfg, None, None, &settings, false)
        .expect("structural validation does not load the private key");

    // Rate limiting must stay on for non-loopback binds.
    cfg.rpc.max_requests_per_second = Some(0);
    let err = crate::startup::validate_node_config(&cfg, None, None, &settings, false)
        .expect_err("max_requests_per_second = 0 on non-loopback must fail");
    assert!(
        err.to_string().contains("max_requests_per_second"),
        "unexpected error: {err}"
    );
}

#[test]
fn rpc_transport_handles_legacy_fields_loopback_and_disabled_rpc() {
    let mut cfg: NodeConfig = toml::from_str(
        r#"[rpc]
        Enabled = true
        RpcUser = "example-client"
        RpcPass = "example-password"
        AuthEnabled = false
        SslCert = "  "
        TrustedAuthorities = ["client-ca.pem"]"#,
    )
    .unwrap();
    let settings = ProtocolSettings::default();
    let validate = |node: &NodeConfig| {
        crate::startup::validate_node_config(node, None, None, &settings, false)
    };
    for bind in ["127.0.0.2", "::1", " [::1] "] {
        cfg.rpc.bind_address = Some(bind.into());
        validate(&cfg).expect("loopback does not require TLS");
    }
    for bind in [
        "0.0.0.0",
        "192.0.2.10",
        "[::]",
        "2001:db8::1",
        "::ffff:127.0.0.1",
    ] {
        cfg.rpc.bind_address = Some(bind.into());
        let err = validate(&cfg).expect_err("a client CA alone does not enable server TLS");
        let message = err.to_string();
        assert!(message.contains("--rpc-tls-cert") && message.contains("rpc.tls_cert_file"));
        assert!(!message.contains("example-client") && !message.contains("example-password"));
    }
    cfg.rpc.enabled = false;
    validate(&cfg).expect("a disabled listener does not require TLS");
}

#[test]
fn rpc_transport_checks_exchange_file_credentials_after_cli_overrides() {
    let password = tempfile::NamedTempFile::new().unwrap();
    fs::write(password.path(), "fixture-file-password\n").unwrap();
    let mut cli = crate::cli::NodeCli::parse_service_args(&[
        "--role".into(),
        "exchange".into(),
        "--rpc-bind".into(),
        "[::]".into(),
        "--rpc-user".into(),
        "fixture-user".into(),
        "--rpc-pass-file".into(),
        password.path().to_str().unwrap().into(),
    ])
    .unwrap();
    // Never consult the host's systemd credential directory for a TLS password.
    cli.rpc_tls_cert_password = Some(String::new());
    let mut cfg = NodeConfig::parse_deployment("", None, cli.role).unwrap();
    crate::startup::cli::apply_deployment_overrides(&mut cli, &mut cfg).unwrap();
    crate::startup::cli::apply_rpc_secret_files(&cli, &mut cfg).unwrap();
    let err = crate::startup::validate_node_config(
        &cfg,
        cfg.storage.path.as_deref(),
        cfg.storage_backend(),
        &cfg.protocol_settings(),
        true,
    )
    .expect_err("exchange credentials from a file still require TLS");
    assert!(err.to_string().contains("--rpc-tls-cert"), "{err}");
    assert!(!err.to_string().contains("fixture-"));
}

#[test]
fn validate_node_config_with_wallet_accepts_cli_wallet_for_consensus_autostart() {
    let settings = neo_protocol::ProtocolSettings::default();
    let cfg: NodeConfig =
        toml::from_str("[dbft]\nenabled = true\nauto_start = true").expect("parse dbft config");

    assert!(
        crate::startup::validate_node_config(&cfg, None, None, &settings, false).is_err(),
        "consensus auto-start without UnlockWallet path or CLI wallet flags must fail"
    );
    crate::startup::validate_node_config_with_wallet(
        &cfg, None, None, &settings, false, true, None,
    )
    .expect("CLI --wallet / --hsm / --tee must satisfy consensus auto-start validation");
}

#[test]
fn disabled_dbft_or_oracle_autostart_passes_while_enabled_consensus_checks_wallet() {
    let settings = neo_protocol::ProtocolSettings::default();
    let disabled_cfg: NodeConfig = toml::from_str(
        "[dbft]\nenabled = false\nauto_start = true\n[oracle_service]\nenabled = false\nauto_start = true",
    )
    .expect("parse disabled sections");
    crate::startup::validate_node_config(&disabled_cfg, None, None, &settings, false)
        .expect("disabled dbft/oracle with auto_start=true must not require a wallet");

    let consensus_cfg: NodeConfig =
        toml::from_str("[consensus]\nenabled = true\nauto_start = true")
            .expect("parse consensus config");
    assert!(
        crate::startup::validate_node_config(&consensus_cfg, None, None, &settings, false).is_err(),
        "enabled consensus with auto_start=true must require a wallet"
    );
    crate::startup::validate_node_config_with_wallet(
        &consensus_cfg,
        None,
        None,
        &settings,
        false,
        true,
        None,
    )
    .expect("CLI wallet satisfies [consensus] auto_start");
}

#[test]
fn inactive_unlock_wallet_path_does_not_satisfy_consensus_autostart() {
    let settings = neo_protocol::ProtocolSettings::default();
    let cfg: NodeConfig = toml::from_str(
        "[dbft]\nenabled = true\nauto_start = true\n[unlock_wallet]\npath = \"wallet.json\"\nis_active = false",
    )
    .expect("parse inactive wallet config");
    assert!(
        crate::startup::validate_node_config(&cfg, None, None, &settings, false).is_err(),
        "inactive unlock_wallet with a non-empty path must not satisfy dbft auto_start"
    );
}
