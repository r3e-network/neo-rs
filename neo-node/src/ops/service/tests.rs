use super::*;

fn parse(args: &[&str]) -> Result<Action> {
    let cli = NodeCli::parse_startup_from(
        std::iter::once("neo-node")
            .chain(args.iter().copied())
            .map(Into::into),
    )?;
    cli.service_command.context("expected service command")
}

fn plan(args: &[&str]) -> Result<Plan> {
    let tmp = tempfile::tempdir()?;
    resolve("plan", tmp.path(), args)
}

// Exercise the shared plan/install checks without invoking the service manager.
fn resolve(action: &str, work_dir: &std::path::Path, args: &[&str]) -> Result<Plan> {
    let mut argv = vec![
        "service",
        action,
        "--work-dir",
        work_dir.to_str().unwrap(),
        "--",
    ];
    argv.extend_from_slice(args);
    match parse(&argv)? {
        Action::Plan(d) | Action::Install { deployment: d, .. } => Plan::resolve(d),
        _ => unreachable!(),
    }
}

#[test]
fn separates_node_arguments_and_os_service_controls() {
    let p = plan(&["run", "--role", "full", "--storage", "first node/data"]).unwrap();
    assert_eq!(
        p.args,
        ["run", "--role", "full", "--storage", "first node/data"]
    );
    assert!(p.notify);
    assert!(!p.boot);
    assert!(p.report().is_ok());
    assert!(
        matches!(parse(&["service","status","--name","test-1"]).unwrap(),Action::Status(i) if i.name=="test-1")
    );
    assert!(
        matches!(parse(&["service","install","--work-dir",".","--start","--boot","--","--role","full"]).unwrap(),Action::Install{deployment:d,start:true} if d.boot && d.node_args==["--role","full"])
    );
    assert!(parse(&["--supervise", "service", "stop"]).is_err());
    assert!(parse(&["service", "restart", "--role", "exchange"]).is_err());
    assert!(parse(&["service", "status", "--stop-on-eof"]).is_err());
    assert!(parse(&["service", "plan", "--work-dir", ".", "--role", "full"]).is_err());
}

#[test]
fn service_rejects_inline_secrets_commands_and_one_shots() {
    for args in [
        &["--admin-token=never-copy-this"][..],
        &["--wallet-password", "secret"],
        &["--rpc-pass", "secret"],
        &["--rpc-tls-cert-password=secret"],
        &["--check-config"],
        &["--show-role"],
        &["--stop-on-eof"],
        &["--doctor"],
        &["devnet", "--init-only"],
        &["service", "status"],
        &["upgrade", "status"],
        &["--role", "full", "--neofs-config", "anything"],
        &["--role", "full", "--storage", "first\nnode"],
    ] {
        assert!(plan(args).is_err(), "accepted {args:?}");
    }
    for id in [
        "",
        "../node",
        "_",
        "1",
        "a.b",
        "a b",
        "x\n",
        "X",
        "é",
        &"x".repeat(49),
    ] {
        assert!(validate_name(id).is_err());
    }
    assert!(validate_name(&"a".repeat(48)).is_ok());
}

#[test]
fn automatic_plan_has_stable_upgrade_path() {
    let p = plan(&["--autoupgrade", "run", "--role", "full"]).unwrap();
    assert!(p.autoupgrade);
    assert_eq!(p.args.first().unwrap(), "--upgrade-dir");
    assert_eq!(PathBuf::from(&p.args[1]), p.work_dir.join("upgrades"));
    assert!(NodeCli::parse_service_args(&p.args).unwrap().supervise);
    let p = plan(&["--autoupgrade", "--upgrade-dir", "my-data"]).unwrap();
    assert_eq!(p.args, ["--autoupgrade", "--upgrade-dir", "my-data"]);
    assert!(plan(&["--autoupgrade", "--role", "neofs"]).is_err());
}

#[test]
fn service_rejects_fixed_ncsp_bootstrap_before_registration() {
    let work = tempfile::tempdir().unwrap();
    let url = "https://example.invalid/checkpoint.NcSp?edition=1#anchor";
    std::fs::write(
        work.path().join("node.toml"),
        format!("[fast_sync]\nurl = '{url}'\n"),
    )
    .unwrap();
    std::fs::write(work.path().join("alias.acc"), b"NCSP").unwrap();
    for action in ["plan", "install"] {
        for args in [
            &["--fast-sync-url", url][..],
            &["--autoupgrade", "--fast-sync-url", url],
            &["--config", "node.toml"],
            &["--import-acc", "checkpoint.NCSP"],
            &["--autoupgrade", "--import-acc", "alias.acc"],
        ] {
            let err = resolve(action, work.path(), args).unwrap_err();
            let message = err.to_string();
            assert!(
                message.contains("NCSP") && message.contains("--import-only"),
                "{err}"
            );
        }
    }
}

#[test]
fn service_checks_ncsp_policy_in_the_work_dir_without_the_installed_package() {
    let work = tempfile::tempdir().unwrap();
    let profile_dir = work.path().join("profiles");
    std::fs::create_dir(&profile_dir).unwrap();
    let file = work.path().join("policy.json");
    let digest = "ab".repeat(32);
    let root = format!("0x{}", "cd".repeat(32));
    let pins = format!(
        "[fast_sync]\ntrust_indexes = true\npackage_sha256 = '{digest}'\ntrusted_state_root = '12:{root}'\nauto = false\n"
    );
    let settings = NodeConfig::parse_deployment(&pins, Some("mainnet"), None)
        .unwrap()
        .protocol_settings();
    let policy = json!({
        "schema": "neo-rs.ncsp.policy.v1", "root_authority": "pinned_checkpoint",
        "network": settings.network, "genesis": neo_execution::ledger::create_genesis_block(&settings).hash().to_string(),
        "height": 12, "block_hash": format!("0x{}", "12".repeat(32)), "state_root": root,
        "package_sha256": digest, "operator_key_sha256": "34".repeat(32), "expected_indexes": {},
    });
    std::fs::write(profile_dir.join("cli.toml"), &pins).unwrap();
    std::fs::write(
        profile_dir.join("profile.toml"),
        pins + "ncsp_policy = 'policy.json'\n",
    )
    .unwrap();
    let cli = [
        "run",
        "--network",
        "mainnet",
        "--config",
        "profiles/cli.toml",
        "--ncsp-policy",
        "policy.json",
    ];
    let profile = ["--network", "mainnet", "--config", "profiles/profile.toml"];
    for action in ["plan", "install"] {
        std::fs::write(&file, policy.to_string()).unwrap();
        for args in [cli.as_slice(), profile.as_slice()] {
            let plan = resolve(action, work.path(), args).unwrap();
            assert_eq!(plan.args, args);
        }
        // A local NCSP supplied through the ACC alias is still a fixed import.
        let args = [profile.as_slice(), &["--import-acc", "local.acc"]].concat();
        for version in [3, 4] {
            let mut header = [0u8; 32];
            header[..4].copy_from_slice(b"NCSP");
            header[4] = version;
            std::fs::write(work.path().join("local.acc"), header).unwrap();
            let err = resolve(action, work.path(), &args).unwrap_err();
            if version == 4 {
                assert!(
                    err.is::<crate::startup::cli::FixedNcspBootstrap>(),
                    "{err:#}"
                );
            } else {
                assert!(err.to_string().contains("NCSP v4"), "{err:#}");
            }
        }
        let mut wrong = policy.clone();
        wrong["height"] = json!(13);
        std::fs::write(&file, wrong.to_string()).unwrap();
        for args in [cli.as_slice(), profile.as_slice()] {
            let err = resolve(action, work.path(), args).unwrap_err();
            assert!(format!("{err:#}").contains("NCSP policy"), "{err:#}");
        }
    }
}

#[test]
fn service_preserves_catalog_and_incremental_import_precedence() {
    let work = tempfile::tempdir().unwrap();
    std::fs::write(
        work.path().join("node.toml"),
        "[fast_sync]\nurl = 'https://example.invalid/checkpoint.ncsp'\n",
    )
    .unwrap();
    std::fs::write(work.path().join("blocks.acc"), [0u8; 8]).unwrap();
    for action in ["plan", "install"] {
        for flags in [
            &[][..],
            &["--fast-sync"],
            &[
                "--fast-sync-url",
                "https://example.invalid/config.json?name=a.ncsp",
            ],
            &["--config", "node.toml", "--no-fast-sync"],
            &["--config", "node.toml", "--import-acc", "blocks.acc"],
            &[
                "--config",
                "node.toml",
                "--fast-sync-url",
                "https://example.invalid/blocks.acc",
            ],
        ] {
            let args = [&["--autoupgrade"][..], flags].concat();
            resolve(action, work.path(), &args).unwrap();
        }
    }
}

#[cfg(feature = "admin")]
fn check_web_options(prefix: &[&str]) {
    let work = tempfile::tempdir().unwrap();
    for action in ["plan", "install"] {
        let check = |flags: &[&str]| {
            let args = [prefix, flags].concat();
            resolve(action, work.path(), &args)
        };
        // Supplying options alone must not turn on the console.
        check(&[
            "--admin-bind",
            "0.0.0.0",
            "--admin-trusted-proxy",
            "127.0.0.1",
        ])
        .unwrap();
        check(&["--web"]).unwrap();
        check(&["--web", "--admin-bind", "::1"]).unwrap();

        for flags in [
            &["--web", "--admin-trusted-proxy", "127.0.0.1"][..],
            &["--web", "--admin-public-origin", "https://example.test"],
            &[
                "--web",
                "--admin-bind",
                "0.0.0.0",
                "--admin-token-file",
                "web.token",
            ],
            &[
                "--web",
                "--admin-trusted-proxy",
                "127.0.0.1",
                "--admin-public-origin",
                "https://example.test",
            ],
        ] {
            let err = check(flags).unwrap_err();
            assert!(err.to_string().contains("admin"), "{err}");
        }

        // The installer checks option combinations, not service-account files.
        let remote = |proxy, origin| {
            check(&[
                "--web",
                "--admin-bind",
                "0.0.0.0",
                "--admin-token-file",
                "web.token",
                "--admin-policy-file",
                "access.json",
                "--admin-trusted-proxy",
                proxy,
                "--admin-public-origin",
                origin,
            ])
        };
        remote("127.0.0.1", "https://example.test:8443").unwrap();
        for (proxy, origin) in [
            ("0.0.0.0", "https://example.test"),
            ("::", "https://example.test"),
            ("127.0.0.1", "http://example.test"),
            ("::1", "https://example.test/path"),
        ] {
            let err = remote(proxy, origin).unwrap_err();
            assert!(
                err.to_string().contains("proxy") || err.to_string().contains("origin"),
                "{err}"
            );
        }
    }
    assert_eq!(std::fs::read_dir(work.path()).unwrap().count(), 0);
}

#[cfg(feature = "admin")]
#[test]
fn web_service_plan_matches_remote_and_manual_signing_requirements() {
    check_web_options(&["--role", "dev"]);
    let mut args = vec!["--role", "council", "--web", "--admin-signing"];
    let err = plan(&args).unwrap_err();
    assert!(err.to_string().contains("token"), "{err}");
    args.extend(["--admin-token-file", "web.token"]);
    plan(&args).unwrap();
}

#[cfg(feature = "admin")]
#[test]
fn web_service_plan_checks_manual_signing_against_the_effective_role_and_rpc() {
    let work = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("node.toml"), "role = 'exchange'").unwrap();
    for action in ["plan", "install"] {
        let check = |base: &[&str]| {
            let signing = [
                "--web",
                "--admin-signing",
                "--admin-token-file",
                "web.token",
            ];
            resolve(action, work.path(), &[base, &signing].concat())
        };
        for base in [
            &["--config", "node.toml"][..],
            &["--role", "exchange"],
            &["--role", "candidate"],
            &["--role", "archive"],
            &["--role", "full", "--rpc-hardened"],
            &["--rpc-exchange"],
        ] {
            let err = check(base).unwrap_err();
            assert!(err.to_string().contains("--admin-signing"), "{err}");
        }
        for role in ["full", "dev", "council"] {
            check(&["--role", role]).unwrap();
        }
        check(&[]).unwrap();
    }
}

#[cfg(all(feature = "admin", feature = "mdbx"))]
#[test]
fn web_service_plan_validates_devnet_before_creating_member_directories() {
    check_web_options(&["devnet", "--nodes", "4"]);
}

#[cfg(all(feature = "admin", unix))]
#[test]
fn web_service_plan_validates_neofs_without_loading_the_native_profile() {
    check_web_options(&["--role", "neofs", "--neofs-config", "storage.toml"]);
}

#[test]
fn n3_plan_checks_effective_listener_overrides_before_registration() {
    let work = tempfile::tempdir().unwrap();
    std::fs::write(
        work.path().join("node.toml"),
        "role = 'exchange'\n[rpc]\nport = 23900\n",
    )
    .unwrap();
    for action in ["plan", "install"] {
        let args = ["--config", "node.toml", "--health-port", "23900"];
        let err = resolve(action, work.path(), &args).unwrap_err();
        assert!(err.to_string().contains("rpc.port"), "{err}");
        let mut moved = args.to_vec();
        moved.extend(["--rpc-port", "23901", "--rpc-pass-file", "run-user-only"]);
        resolve(action, work.path(), &moved).unwrap();
        #[cfg(feature = "admin")]
        {
            let mut flags = vec!["--role", "dev", "--explorer", "--explorer-port", "49340"];
            resolve(action, work.path(), &flags).unwrap();
            flags.push("--web");
            let err = resolve(action, work.path(), &flags).unwrap_err();
            assert!(err.to_string().contains("--web"), "{err}");
            flags.extend(["--admin-port", "49341"]);
            resolve(action, work.path(), &flags).unwrap();
        }
    }
}

#[test]
fn n3_plan_rejects_cli_rpc_policy_conflicting_with_the_profile() {
    let work = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("node.toml"), "role = 'exchange'").unwrap();
    for action in ["plan", "install"] {
        let err = resolve(
            action,
            work.path(),
            &["run", "--config", "node.toml", "--rpc-hardened"],
        )
        .unwrap_err();
        assert!(err.to_string().contains("mutually exclusive"), "{err}");
        resolve(action, work.path(), &["--config", "node.toml"]).unwrap();
    }
}

#[test]
fn n3_plan_rejects_native_storage_sections_in_the_wrong_profile() {
    let work = tempfile::tempdir().unwrap();
    std::fs::write(
        work.path().join("node.toml"),
        "role = 'full'\n[neofs_node]\nconfig = 'storage.toml'\n",
    )
    .unwrap();
    for action in ["plan", "install"] {
        let err = resolve(action, work.path(), &["--config", "node.toml"]).unwrap_err();
        assert!(err.to_string().contains("require --role neofs"), "{err}");
    }
}

#[cfg(feature = "mdbx")]
#[test]
fn local_network_service_uses_simple_readiness() {
    let p = plan(&["devnet", "--nodes", "7", "--explorer"]).unwrap();
    assert!(!p.notify);
    assert_eq!(p.args, ["devnet", "--nodes", "7", "--explorer"]);
}

#[cfg(feature = "mdbx")]
#[test]
fn devnet_service_rejects_listener_conflicts_without_creating_a_network() {
    let work = tempfile::tempdir().unwrap();
    for action in ["plan", "install"] {
        for (nodes, port) in [("1", "24101"), ("4", "24414"), ("7", "24727")] {
            let args = ["devnet", "--nodes", nodes, "--explorer-port", port];
            // A port override alone cannot enable the explorer.
            assert!(resolve(action, work.path(), &args).is_ok());
            let mut enabled = args.to_vec();
            enabled.push("--explorer");
            let err = resolve(action, work.path(), &enabled).unwrap_err();
            assert!(err.to_string().contains("devnet member"), "{err}");
        }
        #[cfg(feature = "admin")]
        {
            let err = resolve(
                action,
                work.path(),
                &["devnet", "--web", "--explorer", "--explorer-port", "49340"],
            )
            .unwrap_err();
            assert!(err.to_string().contains("--web"), "{err}");
        }
    }
    assert_eq!(std::fs::read_dir(work.path()).unwrap().count(), 0);
}

#[cfg(feature = "mdbx")]
#[test]
fn devnet_service_checks_saved_ports_and_identity_from_its_working_directory() {
    let work = tempfile::tempdir().unwrap();
    let root = work.path().join("test net/chain");
    std::fs::create_dir_all(&root).unwrap();
    let manifest = root.join("network.json");
    let network = serde_json::json!({
        "version": 1,
        "magic": 12345,
        "base_port": 65508,
        "block_time_ms": 2000,
        "validators": ["02".to_owned() + &"01".repeat(32)]
    });
    let original = serde_json::to_vec(&network).unwrap();
    std::fs::write(&manifest, &original).unwrap();
    let prefix = ["devnet", "--directory", "test net"];
    for action in ["plan", "install"] {
        let run = |extra: &[&str]| {
            let mut args = prefix.to_vec();
            args.extend_from_slice(extra);
            resolve(action, work.path(), &args)
        };
        // Default seat port 24111 is free on this existing chain.
        run(&["--explorer", "--explorer-port", "24111"]).unwrap();
        let err = run(&["--explorer", "--explorer-port", "65519"]).unwrap_err();
        assert!(err.to_string().contains("devnet member"), "{err}");
        for args in [
            ["--nodes", "4"],
            ["--base-port", "24100"],
            ["--block-time-ms", "3000"],
        ] {
            let err = run(&args).unwrap_err();
            assert!(err.to_string().contains("existing chain"), "{err}");
        }
    }
    assert_eq!(std::fs::read(&manifest).unwrap(), original);
    assert_eq!(
        std::fs::read_dir(root.parent().unwrap()).unwrap().count(),
        1
    );
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
}

#[cfg(unix)]
#[test]
fn neofs_service_requires_a_native_profile_but_does_not_run_it() {
    let tmp = tempfile::tempdir().unwrap();
    let wrapper = tmp.path().join("node.toml");
    std::fs::write(&wrapper, "role = 'neofs'\n").unwrap();
    for action in ["plan", "install"] {
        for selector in [["--role", "neofs"], ["--config", "node.toml"]] {
            let err = resolve(action, tmp.path(), &selector).unwrap_err();
            assert!(err.to_string().contains("--neofs-config"), "{err}");
            let mut args = selector.to_vec();
            args.extend(["--neofs-config", "storage.toml"]);
            assert!(!resolve(action, tmp.path(), &args).unwrap().notify);
            args.push("--explorer");
            assert!(resolve(action, tmp.path(), &args).is_err());
        }
    }
    std::fs::write(
        &wrapper,
        "role = 'neofs'\n[neofs_node]\nconfig = 'storage.toml'\n",
    )
    .unwrap();
    for action in ["plan", "install"] {
        let p = resolve(action, tmp.path(), &["run", "--config", "node.toml"]).unwrap();
        assert!(!p.notify);
        p.preflight().unwrap();
    }
}

#[cfg(all(unix, feature = "admin", feature = "mcp"))]
#[test]
fn neofs_service_rejects_control_and_accepts_read_only_agent() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("node.toml"),
        "role = 'neofs'\n[neofs_node]\nconfig = 'storage.toml'\n",
    )
    .unwrap();
    for action in ["plan", "install"] {
        for mut args in [
            vec!["--config", "node.toml"],
            vec!["run", "--role", "neofs", "--neofs-config", "storage.toml"],
        ] {
            args.extend(["--agent", "--agent-token-file", "read.token"]);
            assert!(!resolve(action, tmp.path(), &args).unwrap().notify);
            args.extend(["--agent-control-token-file", "control.token"]);
            let err = resolve(action, tmp.path(), &args).unwrap_err();
            assert!(
                err.to_string().contains("--agent-control-token-file"),
                "{err}"
            );
        }
    }
}

#[cfg(all(unix, feature = "admin"))]
#[test]
fn neofs_service_checks_only_enabled_web_listener_arguments() {
    for (flag, value) in [("--admin-bind", "unknown"), ("--admin-port", "0")] {
        let mut args = vec![
            "--role",
            "neofs",
            "--neofs-config",
            "storage.toml",
            flag,
            value,
        ];
        assert!(!plan(&args).unwrap().notify);
        args.push("--web");
        let err = plan(&args).unwrap_err();
        assert!(err.to_string().contains(flag), "{err}");
    }
}

#[cfg(all(unix, feature = "admin", feature = "mcp"))]
#[test]
fn neofs_service_rejects_overlapping_agent_and_web_ports() {
    let mut args = vec![
        "run",
        "--role",
        "neofs",
        "--neofs-config",
        "storage.toml",
        "--agent",
        "--agent-token-file",
        "read.token",
        "--agent-port",
        "49340",
    ];
    assert!(!plan(&args).unwrap().notify);
    args.push("--web");
    let err = plan(&args).unwrap_err();
    assert!(err.to_string().contains("--agent-port"), "{err}");
    args.extend(["--admin-bind", "::1"]);
    assert!(!plan(&args).unwrap().notify);
}

#[cfg(all(feature = "admin", feature = "mcp"))]
#[test]
fn agent_setup_is_an_offline_operation() {
    let init = |args: &[&str]| {
        NodeCli::parse_startup_from(
            std::iter::once("neo-node")
                .chain(args.iter().copied())
                .map(Into::into),
        )
    };
    let cli = init(&["agent", "init", "--dir", "new-home", "--with-control"]).unwrap();
    assert!(cli.agent_command.is_some());
    assert!(!cli.agent && !cli.web && !cli.explorer);
    assert!(init(&["agent", "init", "--dir", "new-home", "--port", "0"]).is_err());
    assert!(init(&["--web", "agent", "init", "--dir", "new-home"]).is_err());
    assert!(plan(&["agent", "init", "--dir", "new-home"]).is_err());
    let web = plan(&[
        "--web",
        "--admin-token-file",
        "web.token",
        "--agent",
        "--agent-token-file",
        "read.token",
    ])
    .unwrap();
    assert!(web.notify);
}
