use super::*;
use crate::cli::NodeCli;
use crate::startup::cli::apply_deployment_overrides;
use crate::startup::validate_node_config_with_wallet;

fn resolve(args: &[&str], text: &str) -> Result<NodeConfig> {
    let mut cli = NodeCli::parse_startup_from(
        std::iter::once("neo-node")
            .chain(args.iter().copied())
            .map(Into::into),
    )?;
    let mut node = NodeConfig::parse_deployment_with_magic(
        text,
        cli.network.as_deref(),
        cli.role,
        cli.network_magic,
    )?;
    apply_deployment_overrides(&mut cli, &mut node)?;
    Ok(node)
}

fn validate(cfg: &NodeConfig, wallet: bool) -> Result<()> {
    validate_node_config_with_wallet(
        cfg,
        cfg.storage.path.as_deref(),
        cfg.storage_backend(),
        &cfg.protocol_settings(),
        false,
        wallet,
        None,
    )
    .map(|_| ())
}

#[test]
fn general_profiles_reject_active_role_only_dbft_fields_during_preflight() {
    for args in [&[][..], &["--role", "full"], &["--role", "dev"]] {
        for (enabled, gate) in [
            (true, ""),
            (false, "min_sync_peers=1"),
            (true, "min_sync_peers=1"),
        ] {
            let config = resolve(
                args,
                &format!("[dbft]\nenabled={enabled}\nauto_start=false\n{gate}"),
            )
            .unwrap();
            let actual = config.dbft_settings(&config.protocol_settings());
            let preview = validate(&config, false);
            if enabled && !gate.is_empty() {
                let message = preview.unwrap_err().to_string();
                assert!(message.contains("min_sync_peers"), "{message}");
                assert_eq!(message, actual.unwrap_err().to_string());
            } else {
                preview.unwrap();
                assert_eq!(actual.unwrap().is_some(), enabled);
            }
        }
    }
}

#[test]
fn exchange_inherits_testnet_and_respects_explicit_limits_without_wallet_rpc() {
    let cfg = resolve(
        &[
            "run",
            "--role",
            "exchange",
            "--network",
            "testnet",
            "--storage",
            "custom",
        ],
        r#"
        [rpc]
        MaxRequestsPerSecond = 70
        DisabledMethods = ["getversion", "OPENWALLET"]
        RpcUser = "user-example"
        RpcPass = "unprinted-value"
        [application_logs]
        retention_blocks = 20
        [tokens_tracker]
        max_results = 100
        [mempool]
        rebroadcast_interval_secs = 0
    "#,
    )
    .unwrap();
    assert_eq!(cfg.rpc.port, Some(20332));
    assert_eq!(cfg.p2p.listen_port, Some(20333));
    assert_eq!(cfg.rpc.max_requests_per_second, Some(70));
    assert!(cfg.rpc.auth_enabled);
    assert_eq!(cfg.rpc.wallet_directory.as_deref(), Some(""));
    assert!(cfg.rpc.disabled_methods.iter().any(|m| m == "getversion"));
    assert_eq!(
        cfg.rpc
            .disabled_methods
            .iter()
            .filter(|m| m.eq_ignore_ascii_case("openwallet"))
            .count(),
        1
    );
    assert!(cfg.application_logs.as_ref().unwrap().enabled);
    assert_eq!(
        cfg.application_logs.as_ref().unwrap().retention_blocks,
        Some(20)
    );
    let pool = cfg.mempool.as_ref().unwrap();
    assert_eq!(pool.rebroadcast_interval_secs, Some(0));
    assert_eq!(
        std::path::Path::new(pool.persistence_path.as_ref().unwrap()),
        std::path::Path::new("custom").join("mempool.bin")
    );
    validate(&cfg, false).unwrap();
    assert!(validate(&cfg, true).is_err());
    assert!(
        cfg.role_preview()["rpc"]["sendrawtransaction"]
            .as_bool()
            .unwrap()
    );
    let rendered = cfg.role_preview().to_string();
    assert!(!rendered.contains("user-example") && !rendered.contains("unprinted-value"));
}

#[test]
fn mandatory_rpc_auth_points_to_credentials_even_when_disabled_in_toml() {
    let profile = "[rpc]\nenabled = true\nauth_enabled = false";
    for args in [
        &["--role", "rpc"][..],
        &["run", "--role", "exchange"],
        &["--rpc-hardened"],
        &["--rpc-exchange"],
    ] {
        for partial in [
            "",
            "rpc_user = 'operator'",
            "rpc_pass = 'fixture'",
            "rpc_user = 'operator'\nrpc_pass = '   '",
        ] {
            let cfg = resolve(args, &format!("{profile}\n{partial}")).unwrap();
            assert_eq!(cfg.role_preview()["rpc"]["auth_required"], true);
            let error = validate(&cfg, false).unwrap_err().to_string();
            assert!(
                error.contains("--rpc-user")
                    && error.contains("--rpc-pass-file")
                    && !error.contains("both omitted")
                    && !error.contains("auth_enabled = false"),
                "{args:?}: {error}"
            );
        }
        let complete = format!("{profile}\nrpc_user = 'operator'\nrpc_pass = 'fixture'");
        validate(&resolve(args, &complete).unwrap(), false).unwrap();
    }
    validate(&resolve(&["--role", "full"], profile).unwrap(), false).unwrap();
}

#[test]
fn indexed_roles_use_the_same_tracker_names_for_preflight_preview_and_runtime() {
    let profile = r#"
        [rpc]
        RpcUser = "scanner"
        RpcPass = "config-test-only"
        [tokens_tracker]
        enabled = true
        EnabledTrackers = ["Nep-11", "nep-17"]
    "#;
    for role in ["exchange", "archive"] {
        let mut cfg = resolve(&["--role", role], profile).unwrap();
        validate(&cfg, false).unwrap();
        let settings = cfg
            .tokens_tracker_settings(&cfg.protocol_settings())
            .unwrap()
            .unwrap();
        assert!(
            settings.enabled_nep17(),
            "{role} must enable NEP-17 at runtime"
        );
        assert!(
            settings.enabled_nep11(),
            "{role} must enable NEP-11 at runtime"
        );
        assert_eq!(settings.enabled_trackers, ["NEP-11", "NEP-17"]);
        assert_eq!(
            cfg.role_preview()["tokens_tracker"],
            serde_json::json!(settings.enabled_trackers)
        );

        // A caller bypassing role defaults must never pass preflight with
        // settings that the runtime would not recognize.
        cfg.tokens_tracker.as_mut().unwrap().enabled_trackers[1] = "nep-17".into();
        assert!(
            validate(&cfg, false)
                .unwrap_err()
                .to_string()
                .contains("NEP-17")
        );
    }

    let legacy = resolve(&[], profile).unwrap();
    let settings = legacy
        .tokens_tracker_settings(&legacy.protocol_settings())
        .unwrap()
        .unwrap();
    assert_eq!(settings.enabled_trackers, ["Nep-11", "nep-17"]);
    assert!(!settings.enabled_nep11() && !settings.enabled_nep17());

    let only_17 = profile.replace(
        "EnabledTrackers = [\"Nep-11\", \"nep-17\"]",
        "enabled_trackers = ['nEp-17']\ntrack_history = false",
    );
    let cfg = resolve(&["--role", "exchange"], &only_17).unwrap();
    validate(&cfg, false).unwrap();
    let settings = cfg
        .tokens_tracker_settings(&cfg.protocol_settings())
        .unwrap()
        .unwrap();
    assert!(settings.enabled_nep17() && !settings.enabled_nep11() && !settings.track_history);
}

#[test]
fn role_contracts_reject_incompatible_options_before_running_services() {
    assert!(resolve(&["--role", "exchange", "--rpc-hardened"], "").is_err());
    assert!(resolve(&["--role", "oracle"], "role = 'exchange'").is_err());
    assert!(
        resolve(
            &["--role", "exchange", "--network", "testnet"],
            "[network]\nnetwork_type = 'MainNet'"
        )
        .is_err()
    );
    for (role, settings, cause) in [
        ("exchange", "", "authentication"),
        (
            "exchange",
            "[tokens_tracker]\nenabled = false",
            "tokens_tracker",
        ),
        (
            "exchange",
            "[application_logs]\nEnabled = false",
            "application_logs",
        ),
        (
            "exchange",
            "[tokens_tracker]\nenabled_trackers = []",
            "NEP-17",
        ),
        (
            "exchange",
            "[rpc]\nDisabledMethods = ['SendRawTransaction']",
            "sendrawtransaction",
        ),
        ("exchange", "[dbft]\nenabled = true", "zero-wallet"),
        (
            "archive",
            "[state_service]\nFullState = false",
            "full_state",
        ),
        ("oracle", "[rpc]\nenabled = false", "RPC"),
        (
            "oracle",
            "[oracle_service]\nnetwork = 9",
            "network mismatch",
        ),
        ("oracle", "", "OracleResponse"),
        ("state-validator", "", "StateRoot"),
        ("consensus", "[dbft]\nenabled = false", "enabled"),
        ("consensus", "", "wallet"),
        (
            "candidate",
            "[dbft]\nenabled = true\nauto_start = true",
            "role_public_key",
        ),
        ("candidate", "role_public_key = '1234'", "role_public_key"),
    ] {
        let cfg = resolve(&["--role", role], settings).unwrap();
        let err = validate(&cfg, false).expect_err(role);
        assert!(
            err.to_string().contains(cause),
            "{role} {settings} got {err}"
        );
    }
}

#[test]
fn named_consensus_cannot_disable_its_only_startup_path() {
    for (role, section) in [("consensus", "dbft"), ("validator", "consensus")] {
        let settings = format!("[{section}]\nenabled = true\nauto_start = false");
        let node = resolve(&["--role", role], &settings).unwrap();
        let err = validate(&node, true).expect_err(role);
        assert!(err.to_string().contains("auto_start"), "{err}");
        let legacy = resolve(&[], &settings).unwrap();
        assert!(
            !legacy
                .dbft_settings(&legacy.protocol_settings())
                .unwrap()
                .unwrap()
                .auto_start
        );
        validate_role(&legacy, &legacy.protocol_settings(), true).unwrap();
    }
}

#[test]
fn consensus_does_not_require_rpc_and_candidate_is_observation_only_by_default() {
    let cfg = resolve(&["--role", "candidate"], "").unwrap();
    validate(&cfg, false).unwrap();
    assert!(!cfg.rpc.enabled);
    assert!(
        cfg.dbft_settings(&cfg.protocol_settings())
            .unwrap()
            .is_none()
    );
    let cfg = resolve(&[], "role = 'validator'\n[consensus]\nenabled = true").unwrap();
    validate(&cfg, true).unwrap();
    let dbft = cfg
        .dbft_settings(&cfg.protocol_settings())
        .unwrap()
        .unwrap();
    assert!(dbft.auto_start && !dbft.ignore_recovery_logs);
    assert!(!cfg.rpc.enabled);
    assert!(dbft.recovery_logs.ends_with("ConsensusState"));
    assert!(dbft.recovery_logs.contains("validator"));
}

#[test]
fn council_and_committee_share_an_observation_only_profile() {
    let key =
        neo_cryptography::Hex::encode(ProtocolSettings::mainnet().standby_committee[0].as_bytes());
    for cfg in [
        resolve(&["--role", "council", "--role-public-key", &key], "").unwrap(),
        resolve(
            &["run", "--role", "committee"],
            &format!("role_public_key='{key}'"),
        )
        .unwrap(),
        resolve(&[], &format!("role='committee'\nrole_public_key='{key}'")).unwrap(),
    ] {
        validate(&cfg, false).unwrap();
        assert_eq!(cfg.role, Some(NodeRole::Council));
        assert_eq!(cfg.storage.path.as_deref(), Some("./data/council"));
        let preview = cfg.role_preview();
        assert_eq!(preview["role"], "council");
        assert_eq!(preview["role_public_key"], key);
        assert_eq!(preview["rpc"]["enabled"], false);
        assert_eq!(preview["dbft"], false);
        assert_eq!(preview["oracle"], false);
        assert_eq!(preview["state_auto_verify"], false);
        assert!(cfg.signer_service.is_none());
        let settings = cfg.protocol_settings();
        assert!(cfg.dbft_settings(&settings).unwrap().is_none());
        assert!(cfg.oracle_service_settings(&settings).unwrap().is_none());
    }
    let template = crate::ops::init_config::render_role_config(NodeRole::Council);
    let node = resolve(&["--network", "testnet"], &template).unwrap();
    validate(&node, false).unwrap();
    assert!(node.role_key().unwrap().is_none());
    assert_eq!(node.storage.path.as_deref(), Some("./data/council-testnet"));
    assert!(NodeRole::catalog().contains("committee"));
    let rpc = resolve(&["--role", "council"], "[rpc]\nenabled=true").unwrap();
    assert!(rpc.rpc.enabled);
    assert_eq!(rpc.rpc.wallet_directory.as_deref(), Some(""));
    for method in [
        "openwallet",
        "sign",
        "sendfrom",
        "sendrawtransaction",
        "startconsensus",
    ] {
        assert!(rpc.rpc.disabled_methods.iter().any(|m| m == method));
    }
    validate(&rpc, false).unwrap();
}

#[test]
fn council_never_enables_automatic_signing_or_an_unrestricted_signer() {
    use crate::config::{SignerProviderKind, SignerServiceSection};
    for settings in [
        "role_public_key='bad-key'",
        "[dbft]\nenabled=true",
        "[consensus]\nenabled=true",
        "[oracle_service]\nenabled=true",
        "[state_service]\nauto_verify=true",
        "[unlock_wallet]\npassword='invalid-in-profile'",
    ] {
        let config = resolve(&["--role", "council"], settings).unwrap();
        assert!(validate(&config, true).is_err(), "{settings}");
    }
    let mut config = resolve(&["--role", "council"], "").unwrap();
    let mut local = provider("manual", true);
    local.purposes = vec![SignPurpose::Transaction];
    local.keys[0].purposes = local.purposes.clone();
    let service = SignerServiceSection {
        enabled: true,
        state_path: "council-journal.jsonl".into(),
        quota_limit_units: 20,
        providers: vec![local],
        ..Default::default()
    };
    config.signer_service = Some(service.clone());
    validate(&config, true).unwrap();
    assert!(validate(&config, false).is_err());
    for mutation in 0..4 {
        let mut invalid = service.clone();
        match mutation {
            0 => invalid.providers[0].purposes.push(SignPurpose::Consensus),
            1 => invalid.providers[0].keys[0]
                .purposes
                .push(SignPurpose::StateRoot),
            2 => invalid.providers[0].kind = SignerProviderKind::Remote,
            _ => invalid.providers.push(provider("other", false)),
        }
        config.signer_service = Some(invalid);
        let reason = validate(&config, true).unwrap_err().to_string();
        assert!(reason.contains("transaction-only"), "{reason}");
    }
}

#[test]
fn existing_profiles_and_explicit_network_overrides_stay_distinct() {
    let untouched = resolve(&[], "[p2p]\nlisten_port = 12233").unwrap();
    assert!(!untouched.rpc.enabled && untouched.storage.path.is_none() && untouched.role.is_none());
    let cfg = resolve(&[], "role = 'archive'\n[network]\nnetwork_type = 'TestNet'").unwrap();
    assert_eq!(cfg.rpc.port, Some(20332));
    assert_eq!(cfg.storage.path.as_deref(), Some("./data/archive-testnet"));
    assert!(!cfg.fast_sync.auto && cfg.state_service.unwrap().full_state == Some(true));
    let dev = resolve(&["--role", "dev"], "").unwrap();
    assert_eq!(dev.storage_backend(), Some("memory"));
    assert!(dev.p2p.seed_nodes.is_empty() && !dev.fast_sync.auto);
}

#[test]
fn legacy_consensus_preview_respects_dbft_precedence() {
    for args in [
        &[][..],
        &["--role", "full"],
        &["--role", "archive"],
        &["--role", "dev"],
    ] {
        for dbft in [
            "",
            "[dbft]\nenabled=false",
            "[dbft]\nenabled=true\nauto_start=false",
        ] {
            let text = format!("[consensus]\nenabled=true\nauto_start=true\n{dbft}");
            let cfg = resolve(args, &text).unwrap();
            let settings = cfg.dbft_settings(&cfg.protocol_settings()).unwrap();
            let preview = cfg.role_preview();
            assert_eq!(preview["dbft"], settings.is_some());
            assert_eq!(
                preview["dbft_auto_start"],
                settings.is_some_and(|s| s.auto_start)
            );
        }
    }
}

#[test]
fn effective_protocol_seeds_distinguish_omitted_and_explicitly_empty_lists() {
    for args in [
        &[][..],
        &["--network", "testnet"],
        &["--role", "full", "--network", "testnet"],
    ] {
        let legacy = resolve(args, "").unwrap();
        assert!(!legacy.protocol_settings().seed_list.is_empty());
        for key in ["SeedList", "seed_nodes"] {
            let cfg = resolve(args, &format!("[p2p]\n{key}=[]")).unwrap();
            assert!(cfg.protocol_settings().seed_list.is_empty(), "{args:?}");
        }
    }
    let dev = resolve(&["--role", "dev"], "").unwrap();
    assert!(dev.protocol_settings().seed_list.is_empty());
    let local = resolve(&["--role", "dev", "--seed", "127.0.0.1:5555"], "").unwrap();
    assert_eq!(local.protocol_settings().seed_list, ["127.0.0.1:5555"]);
}

#[test]
fn named_roles_use_one_network_for_magic_ports_and_storage() {
    use neo_primitives::constants::{MAINNET_MAGIC, TESTNET_MAGIC};
    let main = MAINNET_MAGIC.to_string();
    let test = TESTNET_MAGIC.to_string();
    for args in [
        &["--role", "archive", "--network-magic", &test][..],
        &["run", "--role", "archive", "--network-magic", &test],
        &[
            "--role",
            "archive",
            "--network",
            "testnet",
            "--network-magic",
            &test,
        ],
    ] {
        let cfg = resolve(args, "").unwrap();
        assert_eq!(cfg.protocol_settings().network, TESTNET_MAGIC);
        assert_eq!(cfg.p2p.listen_port, Some(20333));
        assert_eq!(cfg.rpc.port, Some(20332));
        assert_eq!(cfg.storage.path.as_deref(), Some("./data/archive-testnet"));
        assert_eq!(
            cfg.protocol_settings().seed_list,
            ProtocolSettings::testnet().seed_list
        );
        let effective = cfg.protocol_settings();
        for (fork, activation) in ProtocolSettings::testnet().hardforks {
            for height in [
                activation.saturating_sub(1),
                activation,
                activation.saturating_add(1),
            ] {
                assert_eq!(
                    effective.is_hardfork_enabled(fork, height),
                    height >= activation
                );
            }
        }
    }
    assert!(
        resolve(
            &[
                "--role",
                "archive",
                "--network",
                "testnet",
                "--network-magic",
                &main
            ],
            ""
        )
        .is_err()
    );
    assert!(
        resolve(
            &["--network-magic", &main],
            "role='archive'\n[network]\nnetwork_type='testnet'"
        )
        .is_err()
    );
    for settings in [
        "network_type='unknown'".to_owned(),
        format!("network_type='mainnet'\nnetwork_magic={test}"),
        format!("network_type='private'\nnetwork_magic={main}"),
        "network_type='testnet'\nnetwork_magic=99102612".to_owned(),
        "network_magic=0".into(),
    ] {
        assert!(
            resolve(&["--role", "dev"], &format!("[network]\n{settings}")).is_err(),
            "{settings}"
        );
    }
    // The legacy, unnamed CLI still applies an explicit handshake override.
    let legacy = resolve(&["--network", "testnet", "--network-magic", &main], "").unwrap();
    assert_eq!(legacy.protocol_settings().network, MAINNET_MAGIC);
    assert_eq!(legacy.p2p.listen_port, Some(20333));
}

#[test]
fn private_role_magic_uses_private_parameters_and_keeps_the_committee() {
    let custom = "99102612";
    for node in [
        NodeConfig::load_deployment(None, None, Some(NodeRole::Dev), Some(99102612)).unwrap(),
        resolve(&["--role", "dev", "--network-magic", custom], "").unwrap(),
        resolve(&[], "role='dev'\n[network]\nnetwork_magic=99102612").unwrap(),
    ] {
        let settings = node.protocol_settings();
        assert_eq!(settings.network, 99102612);
        assert!(settings.seed_list.is_empty() && settings.standby_committee.is_empty());
        assert_eq!(
            settings.hardforks,
            ProtocolSettings::default_settings().hardforks
        );
        assert!(node.storage.path.is_none() && !node.fast_sync.auto);
        validate(&node, false).unwrap();
    }
    // A magic alone cannot tell a network participant which committee to use.
    for args in [
        &["--role", "candidate", "--network-magic", custom][..],
        &[
            "--role",
            "dev",
            "--network-magic",
            custom,
            "--seed",
            "127.0.0.1:5555",
        ],
    ] {
        let cfg = resolve(args, "").unwrap();
        assert!(
            validate(&cfg, false)
                .unwrap_err()
                .to_string()
                .contains("standby_committee")
        );
    }
    let key = neo_wallets::KeyPair::generate()
        .unwrap()
        .get_public_key_point()
        .unwrap();
    let profile = format!(
        "role='candidate'\n[network]\nnetwork_type='private'\nnetwork_magic={custom}\nstandby_committee=['{}']\n[p2p]\nseed_nodes=['127.0.0.1:5555']",
        neo_cryptography::Hex::encode(key.as_bytes())
    );
    let member = resolve(&["--network-magic", custom], &profile).unwrap();
    let settings = member.protocol_settings();
    assert_eq!(settings.standby_committee, [key]);
    assert_eq!(settings.validators_count, 1);
    assert_eq!(settings.seed_list, ["127.0.0.1:5555"]);
    assert!(resolve(&["--network", "testnet"], &profile).is_err());
    assert!(resolve(&["--network-magic", "99102613"], &profile).is_err());
}

#[test]
fn archive_requires_both_indexes_and_transfer_history() {
    let args = ["--role", "archive"];
    validate(&resolve(&args, "").unwrap(), false).unwrap();
    for settings in [
        "[application_logs]\nenabled=false",
        "[tokens_tracker]\nenabled=false",
        "[tokens_tracker]\nEnabledTrackers=[]",
        "[tokens_tracker]\nenabled_trackers=['NEP-17']",
        "[tokens_tracker]\nenabled_trackers=['NEP-11']",
        "[tokens_tracker]\nTrackHistory=false",
    ] {
        let cfg = resolve(&args, settings).unwrap();
        assert!(validate(&cfg, false).is_err(), "{settings}");
    }
}

fn provider(id: &str, default: bool) -> SignerProviderSection {
    use crate::config::{SignerKeySection, SignerProviderKind};
    use crate::keystore::signing_provider::NEO_SIGN_DATA_ENCODING;
    use neo_cryptography::Hex;
    use neo_keystore::signing::{ALGORITHM_ECDSA_P256_SHA256, SecurityLevel};
    use neo_wallets::KeyPair;

    let key = KeyPair::generate().unwrap();
    SignerProviderSection {
        id: id.into(),
        kind: SignerProviderKind::Nep6,
        default,
        enabled: true,
        security_level: Some(SecurityLevel::Software),
        purposes: vec![SignPurpose::StateRoot, SignPurpose::Consensus],
        canonical_encodings: vec![NEO_SIGN_DATA_ENCODING.into()],
        algorithms: vec![ALGORITHM_ECDSA_P256_SHA256.into()],
        keys: vec![SignerKeySection {
            key_id: id.into(),
            version: 1,
            public_key_hex: Hex::encode(key.compressed_public_key()),
            account: key.get_script_hash().to_string(),
            purposes: vec![SignPurpose::StateRoot, SignPurpose::Consensus],
        }],
        ..Default::default()
    }
}

#[test]
fn local_signer_requires_a_wallet_even_when_it_is_not_the_default_provider() {
    use crate::config::{SignerProviderKind::*, SignerServiceSection};
    let mut remote = provider("remote", true);
    remote.kind = Remote;
    let mut local = provider("local", false);
    for role in [
        None,
        Some(NodeRole::Full),
        Some(NodeRole::Archive),
        Some(NodeRole::Dev),
    ] {
        let mut config = NodeConfig::parse_deployment("", None, role).unwrap();
        for kind in [
            Remote,
            RemoteTee,
            RemoteTss,
            Tpm2Cng,
            Nep6,
            Hsm,
            HostSealedTee,
            HardwareTee,
        ] {
            local.kind = kind;
            config.signer_service = Some(SignerServiceSection {
                enabled: true,
                state_path: "state.jsonl".into(),
                quota_limit_units: 20,
                providers: vec![remote.clone(), local.clone()],
                ..Default::default()
            });
            let check = validate(&config, false);
            if matches!(kind, Nep6 | Hsm | HostSealedTee | HardwareTee) {
                let message = check.unwrap_err().to_string();
                assert!(message.contains("wallet"), "{role:?} {kind:?}: {message}");
            } else {
                check.unwrap();
            }
            validate(&config, true).unwrap();
            config.signer_service.as_mut().unwrap().providers[1].enabled = false;
            validate(&config, false).unwrap();
        }
    }
}

#[test]
fn signing_roles_check_the_provider_bound_to_the_selected_account() {
    use crate::config::{SignerProviderKind, SignerServiceSection};

    let default = provider("default", true);
    let mut bound = provider("selected", false);
    let mut profiles = [
        resolve(&["--role", "state-validator"], "").unwrap(),
        resolve(&["--role", "consensus"], "").unwrap(),
        resolve(
            &["--role", "candidate"],
            "[dbft]\nenabled=true\nauto_start=true",
        )
        .unwrap(),
    ];
    use SignerProviderKind::*;
    for (kind, level, supported) in [
        (Remote, SecurityLevel::Software, false),
        (RemoteTee, SecurityLevel::RemoteHardwareTee, false),
        (RemoteTss, SecurityLevel::Software, false),
        (Tpm2Cng, SecurityLevel::Software, false),
        (
            Tpm2Cng,
            SecurityLevel::Hsm,
            cfg!(all(windows, feature = "windows-tpm")),
        ),
        (Hsm, SecurityLevel::Hsm, cfg!(feature = "hsm")),
        (
            HostSealedTee,
            SecurityLevel::HostSealed,
            cfg!(feature = "tee"),
        ),
        (
            HardwareTee,
            SecurityLevel::HardwareTee,
            cfg!(feature = "tee"),
        ),
        (Nep6, SecurityLevel::Software, true),
    ] {
        bound.kind = kind;
        bound.security_level = Some(level);
        for config in &mut profiles {
            config.signer_service = Some(SignerServiceSection {
                enabled: true,
                state_path: "state.jsonl".into(),
                quota_limit_units: 20,
                providers: vec![default.clone(), bound.clone()],
                ..Default::default()
            });
            config.role_public_key = Some(bound.keys[0].public_key_hex.clone());
            let result = validate(config, true);
            assert_eq!(
                result.is_ok(),
                supported,
                "{:?} {kind:?} {level:?} {result:?}",
                config.role
            );
            // The selected local account still requires its wallet.
            config.role_public_key = Some(default.keys[0].public_key_hex.clone());
            validate(config, true).unwrap();
            assert!(validate(config, false).is_err());
        }
    }
}

#[test]
fn dbft_signer_precedence_and_legacy_profiles_are_preserved() {
    use crate::config::DbftRemoteSignerSection;
    let key = neo_wallets::KeyPair::generate().unwrap();
    let public = neo_cryptography::Hex::encode(key.compressed_public_key());
    let mut node = resolve(
        &["--role", "consensus"],
        &format!(
            r#"
[signer_service]
enabled = true
state_path = "journal"
quota_limit_units = 100
[[signer_service.providers]]
id = "unified"
type = "remote"
enabled = true
default = true
security_level = "software"
purposes = ["consensus"]
canonical_encodings = ["neo-n3-sign-data-v1"]
algorithms = ["ecdsa-p256-sha256"]
[[signer_service.providers.keys]]
key_id = "validator"
version = 1
account = "{}"
public_key_hex = "{public}"
purposes = ["consensus"]
"#,
            key.get_script_hash()
        ),
    )
    .unwrap();
    // Without a pinned key, any eligible unified binding can be selected.
    assert!(validate(&node, true).is_err());
    let mut legacy = node.clone();
    legacy.role = None;
    validate(&legacy, true).unwrap();
    node.role_public_key = Some(public.clone());
    node.dbft.as_mut().unwrap().remote_signer = Some(DbftRemoteSignerSection {
        enabled: true,
        endpoint: "127.0.0.1:8455".into(),
        public_key: public,
        ..Default::default()
    });
    validate(&node, false).unwrap();
}

#[test]
fn designation_uses_one_canonical_signing_identity() {
    use neo_cryptography::Hex;
    use neo_wallets::KeyPair;
    let first = KeyPair::generate().unwrap();
    let second = KeyPair::generate().unwrap();
    for (role, purpose) in [
        ("oracle", "oracle_response"),
        ("state-validator", "state_root"),
    ] {
        let provider = format!(
            r#"
[signer_service]
enabled=true
state_path="roles.jsonl"
quota_limit_units=100
[[signer_service.providers]]
id="local"
type="nep6"
enabled=true
default=true
security_level="software"
purposes=["{purpose}"]
canonical_encodings=["neo-n3-sign-data-v1"]
algorithms=["ecdsa-p256-sha256"]
"#
        );
        let binding = |id: &str, key: &KeyPair| {
            format!(
                r#"
[[signer_service.providers.keys]]
key_id="{id}"
version=1
account="{}"
public_key_hex="{}"
purposes=["{purpose}"]
"#,
                key.get_script_hash(),
                Hex::encode(key.compressed_public_key())
            )
        };
        let single = provider + &binding("first", &first);
        let mut config = resolve(&["--role", role], &single).unwrap();
        validate(&config, true).unwrap();
        if role == "oracle" {
            let mut blocked = config.clone();
            blocked
                .rpc
                .disabled_methods
                .push("SubmitOracleResponse".into());
            let error = validate(&blocked, true).unwrap_err();
            assert!(
                error.to_string().contains("submitoracleresponse"),
                "{error}"
            );
        } else {
            for network in ["mainnet", "testnet"] {
                let mut public = resolve(&["--network", network, "--role", role], &single).unwrap();
                public.p2p.min_desired_connections = Some(1);
                for max in [2, 3, 4] {
                    public.p2p.max_connections = Some(max);
                    let outcome = validate(&public, true);
                    if max < 3 {
                        assert!(outcome.unwrap_err().to_string().contains("max_connections"));
                    } else {
                        outcome.unwrap();
                    }
                }
            }
            let private = format!(
                "[network]\nnetwork_type='private'\nnetwork_magic=99102612\nstandby_committee=['{}']\n[p2p]\nmax_connections=1\nmin_desired_connections=1\n{single}",
                Hex::encode(first.compressed_public_key())
            );
            validate(&resolve(&["--role", role], &private).unwrap(), true).unwrap();
        }
        assert_eq!(
            config.role_key().unwrap(),
            Some(first.get_public_key_point().unwrap())
        );
        assert_eq!(config.role_preview()["identity_configured"], true);
        config.role_public_key = Some(Hex::encode(second.compressed_public_key()));
        assert!(validate(&config, true).is_err());
        let two = single.clone() + &binding("second", &second);
        let mut config = resolve(&["--role", role], &two).unwrap();
        assert!(validate(&config, true).is_err());
        config.role_public_key = Some(Hex::encode(second.compressed_public_key()));
        validate(&config, true).unwrap();
        assert_eq!(
            config.role_key().unwrap(),
            Some(second.get_public_key_point().unwrap())
        );
        for wrong in [
            single.replace(
                &first.get_script_hash().to_string(),
                &second.get_script_hash().to_string(),
            ),
            single.replace("neo-n3-sign-data-v1", "other"),
            single.replace("ecdsa-p256-sha256", "other"),
        ] {
            let config = resolve(&["--role", role], &wrong).unwrap();
            assert!(validate(&config, true).is_err());
        }
    }
}
