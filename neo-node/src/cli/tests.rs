use super::*;
use clap::CommandFactory;
use clap::Parser;
use std::path::PathBuf;

fn parse_startup_args(args: &[&str]) -> clap::error::Result<NodeCli> {
    NodeCli::parse_startup_from(
        std::iter::once("neo-node")
            .chain(args.iter().copied())
            .map(Into::into),
    )
}

#[test]
fn sync_status_only_accepts_its_own_storage_json_and_follow_options() {
    let base = ["sync-status", "--storage", "ledger path"];
    let cli = parse_startup_args(&base).unwrap();
    let report = cli.sync_status.unwrap();
    assert_eq!(report.ledger_dir, PathBuf::from("ledger path"));
    assert!(!report.json && !report.follow);
    let watch = parse_startup_args(&[&base[..], &["--follow", "--json"]].concat())
        .unwrap()
        .sync_status
        .unwrap();
    assert_eq!(watch.ledger_dir, report.ledger_dir);
    assert!(watch.follow && watch.json);
    assert!(NodeCli::parse_service_args(&base.map(String::from)).is_err());

    for invalid in [
        &["sync-status"][..],
        &["sync-status", "--storage", ""],
        &["--storage", "parent", "sync-status"],
        &["sync-status", "--storage", "one", "--storage", "two"],
        &["sync-status", "--storage", "one", "--json", "--json"],
        &["sync-status", "--storage", "one", "--follow", "--follow"],
        &["--follow", "sync-status", "--storage", "one"],
        &["--follow"],
    ] {
        assert!(parse_startup_args(invalid).is_err(), "{invalid:?}");
    }
    for option in [
        &["--storage", "parent"][..],
        &["--config", "other.toml"],
        &["--role", "exchange"],
        &["--wallet", "other.json"],
        &["--check-config"],
        &["--explorer"],
        &["--supervise"],
        &["--stop-on-eof"],
        &["--autoupgrade"],
        &["--name", "service-name"],
        &["--web"],
        &["--agent"],
    ] {
        for args in [[option, &base].concat(), [&base[..], option].concat()] {
            assert!(parse_startup_args(&args).is_err(), "{args:?}");
        }
    }
    let error = parse_startup_args(&["sync-status", "--help"]).unwrap_err();
    assert_eq!(error.kind(), clap::error::ErrorKind::DisplayHelp);
    let help = error.to_string();
    assert!(help.contains("--storage <LEDGER_DIR>"));
    assert!(help.contains("--follow"));
    assert!(help.contains("--json"));
    for hidden in [
        "NEO_STORAGE",
        "--role",
        "--web",
        "--explorer",
        "--wallet",
        "--agent",
    ] {
        assert!(!help.contains(hidden), "{hidden}");
    }
}

#[test]
fn sync_status_ignores_node_environment() {
    const CHILD: &str = "NEO_SYNC_STATUS_CLI_TEST";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cli::tests::sync_status_ignores_node_environment",
            ])
            .env(CHILD, "1")
            .env("NEO_STORAGE", "unrelated-ledger")
            .env("NEO_ROLE", "invalid-role")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let error = parse_startup_args(&["sync-status", "--json"]).unwrap_err();
    assert_eq!(
        error.kind(),
        clap::error::ErrorKind::MissingRequiredArgument
    );
    let cli = parse_startup_args(&["sync-status", "--json", "--storage=selected"]).unwrap();
    let report = cli.sync_status.unwrap();
    assert_eq!(report.ledger_dir, PathBuf::from("selected"));
    assert!(report.json && !report.follow);
    assert!(cli.storage.is_none() && cli.role.is_none());
}

#[test]
fn ncsp_package_pin_is_strict_and_agrees_across_command_positions() {
    let digest = "aB".repeat(32);
    let pin = "--ncsp-package-sha256";
    for args in [
        &[
            pin,
            &digest,
            "--trust-ncsp-indexes",
            "--import-ncsp",
            "a.ncsp",
        ][..],
        &["run", "--trust-ncsp-indexes", pin, &digest],
        &[
            "import-ncsp",
            "--input",
            "a.ncsp",
            "--trust-indexes",
            pin,
            &digest,
        ],
    ] {
        let cli = parse_startup_args(args).unwrap();
        assert_eq!(cli.ncsp_package_sha256, Some([0xab; 32]));
        assert!(cli.trust_ncsp_indexes);
    }
    for invalid in [
        String::new(),
        "1".repeat(63),
        "1".repeat(65),
        "g".repeat(64),
        format!("0x{digest}"),
        format!(" {digest}"),
        format!("{digest}\n"),
    ] {
        assert!(parse_startup_args(&[pin, &invalid]).is_err());
    }
    for args in [
        &[pin, &digest, "run", pin, &"12".repeat(32)][..],
        &[pin, &digest, "--export-ncsp", "other.ncsp"],
        &[pin, &digest, "--db-stat"],
        &[pin, &digest, "devnet"],
    ] {
        assert!(parse_startup_args(args).is_err());
    }
}

#[test]
fn ncsp_policy_is_an_explicit_startup_or_import_option_in_either_position() {
    let digest = "ab".repeat(32);
    let root = format!("12:0x{}", "cd".repeat(32));
    let flags = [
        "--trust-ncsp-indexes",
        "--ncsp-package-sha256",
        &digest,
        "--trusted-state-root",
        &root,
        "--ncsp-policy",
        "review.json",
    ];
    for cmd in [
        &[][..],
        &["run", "--check-config"],
        &["import-ncsp", "--input", "a.ncsp"],
    ] {
        for args in [[flags.as_slice(), cmd].concat(), [cmd, &flags].concat()] {
            let cli = parse_startup_args(&args).unwrap();
            assert_eq!(cli.ncsp_policy, Some("review.json".into()));
            assert!(cli.trust_ncsp_indexes);
            assert_eq!(cli.ncsp_package_sha256, Some([0xab; 32]));
            assert_eq!(cli.trusted_state_root.as_deref(), Some(root.as_str()));
        }
    }
    for cmd in [&["run"][..], &["import-ncsp", "--input", "a.ncsp"]] {
        let same = [
            "--ncsp-policy",
            "review.json",
            "--trusted-state-root",
            &format!("12:{}", "CD".repeat(32)),
        ];
        parse_startup_args(&[flags.as_slice(), cmd, &same].concat()).unwrap();
        for other in [
            ["--ncsp-policy", "other.json"],
            ["--trusted-state-root", &format!("13:0x{}", "cd".repeat(32))],
        ] {
            let args = [flags.as_slice(), cmd, &other].concat();
            assert_eq!(
                parse_startup_args(&args).unwrap_err().kind(),
                clap::error::ErrorKind::ArgumentConflict
            );
        }
    }
    for other in [
        &["ncsp", "verify", "--package", "a.ncsp"][..],
        &["devnet"],
        &["--db-stat"],
        &["--export-ncsp", "b.ncsp"],
        &["--show-role"],
        &["--check-storage"],
    ] {
        assert!(parse_startup_args(&[&["--ncsp-policy", "p.json"][..], other].concat()).is_err());
    }
    assert!(parse_startup_args(&["--ncsp-policy", ""]).is_err());
}

#[test]
fn ncsp_inspect_applies_only_explicit_target_arguments_in_either_position() {
    let base = ["ncsp", "inspect", "--package", "a.ncsp"];
    let flags = [
        "--config",
        "node.toml",
        "--role",
        "exchange",
        "--network",
        "testnet",
        "--state-root-full-state",
    ];
    let parse = |args: &[&str]| {
        let Some(NcspCommand::Inspect { target, .. }) =
            parse_startup_args(args).unwrap().ncsp_command
        else {
            panic!("expected inspect")
        };
        *target
    };
    assert_eq!(parse(&base), InspectTarget::default());
    let between = [
        "ncsp",
        "--role",
        "archive",
        "inspect",
        "--package",
        "a.ncsp",
    ];
    assert_eq!(parse(&between).role, Some(crate::config::NodeRole::Archive));
    for args in [
        [between.as_slice(), &["--role", "exchange"]].concat(),
        [&["--role", "full"][..], &between].concat(),
    ] {
        assert_eq!(
            parse_startup_args(&args).unwrap_err().kind(),
            clap::error::ErrorKind::ArgumentConflict
        );
    }
    let expected = InspectTarget {
        config: Some("node.toml".into()),
        role: Some(crate::config::NodeRole::Exchange),
        network: Some("testnet".into()),
        state_root_full_state: true,
        ..Default::default()
    };
    for args in [
        [flags.as_slice(), &base].concat(),
        [base.as_slice(), &flags].concat(),
    ] {
        assert_eq!(parse(&args), expected);
    }
    for other in [
        ["--network", "mainnet"],
        ["--role", "archive"],
        ["--config", "b.toml"],
    ] {
        let args = [other.as_slice(), &base, &flags].concat();
        assert_eq!(
            parse_startup_args(&args).unwrap_err().kind(),
            clap::error::ErrorKind::ArgumentConflict
        );
    }
}

#[test]
fn ncsp_inspect_and_stage_share_explicit_policy_and_equivalent_targets() {
    let root = format!("21:0x{}", "ab".repeat(32));
    let same = format!("21:{}", "AB".repeat(32));
    let flags = [
        "--trust-ncsp-indexes",
        "--ncsp-policy",
        "approved.json",
        "--trusted-state-root",
        &root,
        "--network",
        "testnet",
    ];
    for action in ["inspect", "stage"] {
        let base = ["ncsp", action, "--package", "a.ncsp"];
        for args in [
            [flags.as_slice(), &base].concat(),
            [base.as_slice(), &flags].concat(),
            [
                flags.as_slice(),
                &base,
                &[
                    "--network",
                    "TEST",
                    "--trusted-state-root",
                    &same,
                    "--ncsp-policy",
                    "approved.json",
                ],
            ]
            .concat(),
        ] {
            let cli = parse_startup_args(&args).unwrap();
            let target = match cli.ncsp_command.unwrap() {
                NcspCommand::Inspect { target, .. } => *target,
                NcspCommand::Stage(stage) => stage.target,
                _ => panic!("wrong action"),
            };
            assert!(target.trust_ncsp_indexes);
            assert_eq!(target.ncsp_policy, Some("approved.json".into()));
            assert_eq!(target.trusted_state_root.as_deref(), Some(root.as_str()));
        }
        for other in [
            ["--ncsp-policy", "different.json"],
            ["--network", "main"],
            ["--trusted-state-root", &format!("21:{}", "cd".repeat(32))],
        ] {
            let args = [flags.as_slice(), &base, &other].concat();
            let err = parse_startup_args(&args).unwrap_err();
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
            assert!(err.to_string().contains(other[0]));
        }
        for invalid in [
            ["--network", "unknown"],
            ["--trusted-state-root", "invalid"],
        ] {
            assert!(parse_startup_args(&[invalid.as_slice(), &base, &invalid].concat()).is_err());
        }
    }
}

#[test]
fn ncsp_inspect_keeps_deployment_and_file_pins_distinct() {
    let digest = "ab".repeat(32);
    let base = ["ncsp", "inspect", "--package", "a.ncsp"];
    for incompatible in [
        &["--ncsp-package-sha256", digest.as_str()][..],
        &["--check-config"],
        &["--show-role"],
        &["--import-ncsp", "a.ncsp"],
        &["--export-ncsp", "other.ncsp"],
    ] {
        assert!(parse_startup_args(&[incompatible, &base].concat()).is_err());
        assert!(parse_startup_args(&[base.as_slice(), incompatible].concat()).is_err());
    }
    let args = [
        base.as_slice(),
        &["--trust-ncsp-indexes", "--expect-sha256", &digest],
    ]
    .concat();
    let Some(NcspCommand::Inspect { pins, target, .. }) =
        parse_startup_args(&args).unwrap().ncsp_command
    else {
        panic!("expected inspect");
    };
    assert!(target.trust_ncsp_indexes);
    assert_eq!(pins.expect_sha256, Some([0xab; 32]));
}

#[test]
fn ncsp_stage_merges_only_matching_explicit_targets() {
    let digest = "aB".repeat(32);
    let root = format!("21:0x{}", "cd".repeat(32));
    let base = ["ncsp", "--role", "exchange", "stage", "--package", "a.ncsp"];
    let flags = [
        "--config",
        "receiver.toml",
        "--role",
        "exchange",
        "--network",
        "testnet",
        "--network-magic",
        "894710606",
        "--backend",
        "mdbx",
        "--storage",
        "fresh",
        "--state-root-full-state",
        "--trusted-state-root",
        &root,
        "--trust-ncsp-indexes",
        "--ncsp-package-sha256",
        &digest,
        "--ncsp-policy",
        "signed.json",
    ];
    for args in [
        [flags.as_slice(), &base].concat(),
        [base.as_slice(), &flags].concat(),
        [flags.as_slice(), &base, &flags].concat(),
    ] {
        let Some(NcspCommand::Stage(stage)) = parse_startup_args(&args).unwrap().ncsp_command
        else {
            panic!("expected stage")
        };
        assert_eq!(stage.package, PathBuf::from("a.ncsp"));
        assert_eq!(stage.storage, Some("fresh".into()));
        assert_eq!(stage.ncsp_package_sha256, Some([0xab; 32]));
        assert_eq!(
            stage.target,
            InspectTarget {
                config: Some("receiver.toml".into()),
                role: Some(crate::config::NodeRole::Exchange),
                network: Some("testnet".into()),
                network_magic: Some(894_710_606),
                backend: Some("mdbx".into()),
                state_root_full_state: true,
                trusted_state_root: Some(root.clone()),
                trust_ncsp_indexes: true,
                ncsp_policy: Some("signed.json".into()),
            }
        );
    }
    for other in [
        ["--role", "archive"],
        ["--network", "mainnet"],
        ["--network-magic", "860833102"],
        ["--config", "other.toml"],
        ["--backend", "memory"],
        ["--storage", "used"],
        ["--trusted-state-root", &format!("22:0x{}", "cd".repeat(32))],
        ["--ncsp-package-sha256", &"12".repeat(32)],
        ["--ncsp-policy", "other.json"],
    ] {
        let args = [other.as_slice(), &base, &flags].concat();
        let error = parse_startup_args(&args).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        assert!(error.to_string().contains(other[0]), "{error}");
    }
    assert!(parse_startup_args(&[base.as_slice(), &["--role", "full"]].concat()).is_err());
}

#[test]
fn ncsp_stage_disallows_unrelated_node_options_before_writing() {
    let base = ["ncsp", "stage", "--package", "a.ncsp"];
    for other in [
        &["--check-config"][..],
        &["--check-storage"],
        &["--check-all"],
        &["--show-role"],
        &["--doctor"],
        &["--storage-read-only"],
        &["--supervise"],
        &["--autoupgrade"],
        &["--stop-on-eof"],
        &["--explorer"],
        &["--role-public-key", "02"],
        &["--wallet", "test.json"],
        &["--wallet-password-file", "file"],
        &["--backup-dir", "copy"],
        &["--export-ncsp", "out.ncsp"],
        &["--import-acc", "a.acc"],
        &["--import-ncsp", "a.ncsp"],
        &["--import-only"],
        &["--fast-sync"],
        &["--no-fast-sync"],
        #[cfg(feature = "admin")]
        &["--web"],
        #[cfg(feature = "admin")]
        &["--web", "--admin-signing"],
        #[cfg(all(feature = "admin", feature = "mcp"))]
        &["--agent-port", "5555"],
    ] {
        let error = parse_startup_args(&[other, &base].concat()).unwrap_err();
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::ArgumentConflict,
            "{error}"
        );
        assert!(parse_startup_args(&[base.as_slice(), other].concat()).is_err());
    }
    for middle in [&["--role-public-key", "02"][..], &["--show-role"]] {
        let args = [&base[..1], middle, &base[1..]].concat();
        assert_eq!(
            parse_startup_args(&args).unwrap_err().kind(),
            clap::error::ErrorKind::ArgumentConflict
        );
    }
    assert!(parse_startup_args(&["ncsp", "stage"]).is_err());
    assert!(
        parse_startup_args(&[base.as_slice(), &["--ncsp-package-sha256", "abc"]].concat()).is_err()
    );
    assert!(NodeCli::parse_service_args(&base.map(String::from)).is_err());
}

#[test]
fn ncsp_stage_ignores_environment_targets() {
    const CHILD: &str = "NEO_NCSP_STAGE_CLI_TEST";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cli::tests::ncsp_stage_ignores_environment_targets",
            ])
            .env(CHILD, "1")
            .env("NEO_CONFIG", "unrelated.toml")
            .env("NEO_NETWORK", "mainnet")
            .env("NEO_NETWORK_MAGIC", "860833102")
            .env("NEO_ROLE", "exchange")
            .env("NEO_STORAGE", "existing")
            .env("NEO_BACKEND", "memory")
            .env("NEO_STATE_ROOT_FULL_STATE", "true")
            .env("NEO_TRUSTED_STATE_ROOT", format!("7:0x{}", "ab".repeat(32)))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let cli = parse_startup_args(&["ncsp", "stage", "--package", "a.ncsp"]).unwrap();
    assert_eq!(cli.storage, Some("existing".into()));
    let Some(NcspCommand::Stage(stage)) = cli.ncsp_command else {
        panic!("expected stage")
    };
    assert_eq!(stage.target, InspectTarget::default());
    assert_eq!(stage.storage, None);
    assert_eq!(stage.ncsp_package_sha256, None);
}

#[test]
fn ncsp_stage_help_describes_offline_writes_only() {
    let error = parse_startup_args(&["ncsp", "stage", "--help"]).unwrap_err();
    assert_eq!(error.kind(), clap::error::ErrorKind::DisplayHelp);
    let help = error.to_string();
    for required in [
        "MDBX",
        "StateValidator",
        "--storage",
        "--package",
        "--role",
        "--trusted-state-root",
        "--trust-ncsp-indexes",
        "--ncsp-package-sha256",
        "--ncsp-policy",
    ] {
        assert!(help.contains(required), "{required}");
    }
    for hidden in [
        "NEO_ROLE",
        "--role-public-key",
        "--web",
        "--agent",
        "--explorer",
        "--wallet",
        "--show-role",
        "--autoupgrade",
    ] {
        assert!(!help.contains(hidden), "{hidden}");
    }
}

#[test]
fn ncsp_inspect_byte_pin_does_not_require_a_receiving_role() {
    let digest = "aB".repeat(32);
    let args = ["ncsp", "inspect", "--package", "a.ncsp", "--expect-sha256"];
    for value in ["", &digest[1..], &format!("0x{digest}"), &"z".repeat(64)] {
        assert!(parse_startup_args(&[args.as_slice(), &[value]].concat()).is_err());
    }
    let cmd = parse_startup_args(&[args.as_slice(), &[&digest]].concat()).unwrap();
    let Some(NcspCommand::Inspect { pins, target, .. }) = cmd.ncsp_command else {
        panic!("expected inspect")
    };
    assert_eq!(pins.expect_sha256, Some([0xab; 32]));
    assert!(pins.expect_id.is_none());
    assert_eq!(*target, InspectTarget::default());
}

#[test]
fn ncsp_checkpoint_policy_output_requires_all_pins_and_excludes_state_outputs() {
    let digest = "ab".repeat(32);
    let hash = format!("0x{}", "cd".repeat(32));
    let base = ["ncsp", "inspect", "--package", "a.ncsp"];
    let file = ["--expect-sha256", digest.as_str()];
    let block = ["--expect-block-hash", hash.as_str()];
    let write = ["--write-checkpoint-policy", "policy.json"];
    let root = format!("10:{hash}");
    let anchor = ["--trusted-state-root", root.as_str()];
    for pins in [[file, block], [file, anchor], [block, anchor]] {
        let args = [base.as_slice(), &pins.concat(), &write].concat();
        assert_eq!(
            parse_startup_args(&args).unwrap_err().kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
    }
    let args = [base.as_slice(), &file, &block, &anchor, &write].concat();
    parse_startup_args(&[anchor.as_slice(), &base, &file, &block, &write].concat()).unwrap();
    let policy = ["--ncsp-policy", "previous.json"];
    for both in [
        [policy.as_slice(), &args].concat(),
        [args.as_slice(), &policy].concat(),
    ] {
        assert_eq!(
            parse_startup_args(&both).unwrap_err().kind(),
            clap::error::ErrorKind::ArgumentConflict
        );
    }
    for other in ["--state-input", "--state-stream"] {
        let both = [args.as_slice(), &[other, "state.bin"]].concat();
        assert_eq!(
            parse_startup_args(&both).unwrap_err().kind(),
            clap::error::ErrorKind::ArgumentConflict
        );
    }
    let Some(NcspCommand::Inspect { pins, .. }) = parse_startup_args(&args).unwrap().ncsp_command
    else {
        panic!("expected inspect");
    };
    assert_eq!(pins.write_checkpoint_policy, Some("policy.json".into()));
    assert_eq!(pins.expect_block_hash, Some(hash));
    assert_eq!(pins.expect_sha256, Some([0xab; 32]));
}

#[test]
fn ncsp_inspect_state_outputs_are_mutually_exclusive() {
    let base = ["ncsp", "inspect", "--package", "role.ncsp"];
    let args = [base.as_slice(), &["--state-stream", "rows.ncsr"]].concat();
    assert!(matches!(
        parse_startup_args(&args).unwrap().ncsp_command,
        Some(NcspCommand::Inspect {
            state_input: None,
            state_stream: Some(path),
            ..
        }) if path == std::path::Path::new("rows.ncsr")
    ));
    let both = [args.as_slice(), &["--state-input", "proof.ncsi"]].concat();
    assert_eq!(
        parse_startup_args(&both).unwrap_err().kind(),
        clap::error::ErrorKind::ArgumentConflict
    );
}

#[test]
fn indexed_ncsp_export_rejects_partial_ranges_and_storage_overrides() {
    let plain = parse_startup_args(&["--export-ncsp", "plain.ncsp"]).unwrap();
    assert!(!plain.export_ncsp_indexes && !plain.trust_ncsp_indexes);
    assert_eq!(
        parse_startup_args(&["--export-ncsp-indexes"])
            .unwrap_err()
            .kind(),
        clap::error::ErrorKind::MissingRequiredArgument
    );
    for (base, prefix) in [
        (
            &["--export-ncsp", "role.ncsp", "--export-ncsp-indexes"][..],
            "--export-ncsp-",
        ),
        (
            &["export-ncsp", "--output", "role.ncsp", "--indexes"][..],
            "--",
        ),
        (
            &["db", "export-ncsp", "--output", "role.ncsp", "--indexes"][..],
            "--",
        ),
    ] {
        let level = format!("{prefix}zstd-level");
        let args = [base, &[&level, "7"]].concat();
        let cli = parse_startup_args(&args).unwrap();
        assert!(cli.export_ncsp_indexes);
        assert_eq!(cli.export_ncsp, Some(PathBuf::from("role.ncsp")));
        assert_eq!(cli.export_ncsp_zstd_level, 7);
        for (arg, value) in [
            ("range", "0..=100"),
            ("traceable-window", "100"),
            ("cutoff-storage", "cutoff"),
            ("tokens-storage", "tokens"),
        ] {
            let flag = format!("{prefix}{arg}");
            let args = [base, &[&flag, value]].concat();
            assert_eq!(
                parse_startup_args(&args).unwrap_err().kind(),
                clap::error::ErrorKind::ArgumentConflict,
                "{args:?}"
            );
        }
    }
}

#[test]
fn indexed_ncsp_export_help_describes_compact_history_limits() {
    for args in [
        &["--help"][..],
        &["export-ncsp", "--help"],
        &["db", "export-ncsp", "--help"],
    ] {
        let help = parse_startup_args(args).unwrap_err();
        assert_eq!(help.kind(), clap::error::ErrorKind::DisplayHelp);
        let text = help.to_string().to_ascii_lowercase();
        assert!(
            text.contains("compact") && text.contains("history"),
            "{text}"
        );
        assert!(!text.contains("complete ledger history"));
    }
}

#[test]
fn indexed_ncsp_trust_is_explicit_for_local_and_downloaded_packages() {
    for args in [
        &["--trust-ncsp-indexes"][..],
        &["--trust-ncsp-indexes", "--fast-sync"],
        &["--trust-ncsp-indexes", "--import-ncsp", "signed.ncsp"],
        &["--trust-ncsp-indexes", "--import-acc", "alias.acc"],
        &["import-ncsp", "--input", "signed.ncsp", "--trust-indexes"],
        &[
            "import-ncsp",
            "--input",
            "signed.ncsp",
            "--trust-ncsp-indexes",
        ],
    ] {
        assert!(parse_startup_args(args).unwrap().trust_ncsp_indexes);
    }
    for args in [
        &["--trust-ncsp-indexes", "--export-ncsp", "out.ncsp"][..],
        &[
            "--trust-ncsp-indexes",
            "db",
            "export-ncsp",
            "--output",
            "out.ncsp",
        ],
        &[
            "--import-acc",
            "other.acc",
            "import-ncsp",
            "--input",
            "in.ncsp",
            "--trust-indexes",
        ],
        &[
            "--import-acc",
            "other.acc",
            "export-ncsp",
            "--output",
            "out.ncsp",
            "--indexes",
        ],
    ] {
        assert_eq!(
            parse_startup_args(args).unwrap_err().kind(),
            clap::error::ErrorKind::ArgumentConflict,
            "{args:?}"
        );
    }
}

#[test]
fn stage_sha256_is_only_valid_for_a_local_binary() {
    let digest = "a".repeat(64);
    for source in [&[][..], &["--version", "v1.2.3"]] {
        let args = [&["upgrade", "stage", "--sha256", &digest][..], source].concat();
        assert_eq!(
            parse_startup_args(&args).unwrap_err().kind(),
            clap::error::ErrorKind::MissingRequiredArgument,
        );
    }
    assert!(
        parse_startup_args(&["upgrade", "stage", "--binary", "app", "--sha256", &digest]).is_ok()
    );
}

#[test]
fn upgrade_paths_reach_the_selected_action_from_either_position() {
    let action = |args: &[&str]| parse_startup_args(args).unwrap().upgrade_command.unwrap();
    for args in [
        &[
            "--upgrade-dir",
            "plans",
            "-c",
            "test.toml",
            "upgrade",
            "stage",
        ][..],
        &[
            "upgrade",
            "stage",
            "--upgrade-dir",
            "plans",
            "--config",
            "test.toml",
        ],
        &[
            "--upgrade-dir",
            "plans",
            "--config",
            "test.toml",
            "upgrade",
            "stage",
            "--upgrade-dir",
            "plans",
            "--config",
            "test.toml",
        ],
    ] {
        let UpgradeCommand::Stage {
            upgrade_dir,
            config,
            ..
        } = action(args)
        else {
            panic!("expected upgrade stage");
        };
        assert_eq!(upgrade_dir, Some(PathBuf::from("plans")));
        assert_eq!(config, Some(PathBuf::from("test.toml")));
    }
    for name in ["apply", "rollback"] {
        let (UpgradeCommand::Apply { upgrade_dir, .. }
        | UpgradeCommand::Rollback { upgrade_dir, .. }) =
            action(&["--upgrade-dir", "plans", "upgrade", name])
        else {
            panic!("expected upgrade {name}");
        };
        assert_eq!(upgrade_dir, Some(PathBuf::from("plans")));
    }
    let UpgradeCommand::Check { storage, .. } = action(&["--storage", "db", "upgrade", "check"])
    else {
        panic!("expected upgrade check");
    };
    assert_eq!(storage, Some(PathBuf::from("db")));
    let UpgradeCommand::Status {
        storage,
        upgrade_dir,
        ..
    } = action(&[
        "--storage",
        "db",
        "upgrade",
        "status",
        "--upgrade-dir",
        "plans",
    ])
    else {
        panic!("expected upgrade status");
    };
    assert_eq!(storage, Some(PathBuf::from("db")));
    assert_eq!(upgrade_dir, Some(PathBuf::from("plans")));
}

#[test]
fn upgrade_paths_reject_conflicting_or_inapplicable_explicit_options() {
    for (action, accepted) in [
        ("check", &["--storage"][..]),
        ("stage", &["--config", "--upgrade-dir"]),
        ("apply", &["--upgrade-dir"]),
        ("rollback", &["--upgrade-dir"]),
        ("status", &["--storage", "--upgrade-dir"]),
    ] {
        for flag in ["--upgrade-dir", "--config", "--storage"] {
            let mut args = vec![flag, "one", "upgrade", action];
            if accepted.contains(&flag) {
                args.extend([flag, "two"]);
            }
            let err = parse_startup_args(&args).unwrap_err();
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::ArgumentConflict,
                "{args:?}"
            );
            assert!(err.to_string().contains(flag), "{err}");
        }
    }
}

#[test]
fn autoupgrade_is_opt_in_for_live_n3_nodes() {
    use crate::config::NodeRole;

    for args in [&[][..], &["run"]] {
        let cli = parse_startup_args(args).unwrap();
        assert!(!cli.autoupgrade && !cli.supervise);
    }
    let supervised = parse_startup_args(&["--supervise", "run"]).unwrap();
    assert!(supervised.supervise && !supervised.autoupgrade);
    for args in [
        &["--autoupgrade"][..],
        &["run", "--autoupgrade"],
        &["--autoupgrade", "run", "--supervise"],
        &["--supervise", "run", "--autoupgrade"],
        &["--autoupgrade", "--import-acc", "chain.acc"],
        &["--fast-sync", "run", "--autoupgrade"],
        &["--neofs-sync", "--autoupgrade"],
    ] {
        let cli = parse_startup_args(args).unwrap();
        assert!(cli.autoupgrade && cli.supervise, "{args:?}");
    }
    let cli = parse_startup_args(&[
        "--explorer",
        "run",
        "--role",
        "exchange",
        "--autoupgrade",
        "--upgrade-dir",
        "stage",
        #[cfg(feature = "admin")]
        "--web",
    ])
    .unwrap();
    assert!(cli.autoupgrade && cli.supervise && cli.explorer);
    assert_eq!(cli.upgrade_dir, Some(PathBuf::from("stage")));
    assert_eq!(cli.role, Some(NodeRole::Exchange));
    #[cfg(feature = "admin")]
    assert!(cli.web);
}

#[test]
fn standalone_supervisor_preflight_never_restarts() {
    for args in [
        &["--supervise", "--check-config"][..],
        &["--supervise", "run", "--check-config"],
        &["--check-config", "run", "--supervise"],
        &["run", "--supervise", "--check-config"],
    ] {
        let cli = parse_startup_args(args).unwrap();
        assert!(
            cli.check_config && !cli.supervise && !cli.autoupgrade,
            "{args:?}"
        );
    }
}

#[test]
fn autoupgrade_preflight_never_starts_a_watchdog() {
    for args in [
        &["--autoupgrade", "--check-config"][..],
        &["--supervise", "--check-config", "run", "--autoupgrade"],
        &["--autoupgrade", "run", "--supervise", "--check-config"],
        &[
            "run",
            "--role",
            "validator",
            "--autoupgrade",
            "--check-config",
        ],
    ] {
        let cli = parse_startup_args(args).unwrap();
        assert!(
            cli.autoupgrade && cli.check_config && !cli.supervise,
            "{args:?}"
        );
    }
}

#[test]
fn autoupgrade_rejects_non_node_commands_and_offline_modes() {
    for args in [
        &["--autoupgrade", "roles"][..],
        &["init", "--autoupgrade"],
        &["devnet", "--autoupgrade"],
        &["--autoupgrade", "localnet"],
        &["upgrade", "status", "--autoupgrade"],
        &["db", "restore", "backup", "--dry-run", "--autoupgrade"],
        &["--autoupgrade", "--config", "node.toml", "--devnet-member"],
        &["--role", "neofs", "run", "--autoupgrade"],
        &["--autoupgrade", "run", "--role", "NeoFS", "--check-config"],
        &["--neofs-config", "node.toml", "--autoupgrade"],
        &["run", "--autoupgrade", "--show-role"],
        &["--autoupgrade", "--check-all"],
        &["--check-storage", "run", "--autoupgrade", "--check-config"],
        &["--autoupgrade", "--backup-dir", "backup"],
        &["--autoupgrade", "--doctor"],
        &["--autoupgrade", "--db-stat"],
        &["--autoupgrade", "--verify-audit", "audit.jsonl"],
        &["--autoupgrade", "--import-ncsp", "chain.ncsp"],
        &["--autoupgrade", "--fast-sync", "--import-only"],
        &["--import-only", "run", "--autoupgrade", "--check-config"],
    ] {
        let err = parse_startup_args(args).unwrap_err();
        assert_eq!(
            err.kind(),
            clap::error::ErrorKind::ArgumentConflict,
            "{args:?}"
        );
        assert!(err.to_string().contains("--autoupgrade"), "{args:?}");
    }
}

#[test]
fn autoupgrade_checks_the_resolved_profile_role() {
    let profile =
        crate::config::NodeConfig::parse_deployment("role = 'neofs'", None, None).unwrap();
    let cli = parse_startup_args(&["--autoupgrade", "--config", "node.toml"]).unwrap();
    let err = cli.check_autoupgrade_role(profile.role).unwrap_err();
    assert!(err.to_string().contains("--role neofs"));
    parse_startup_args(&[])
        .unwrap()
        .check_autoupgrade_role(profile.role)
        .unwrap();
}

#[test]
fn autoupgrade_help_only_advertises_the_option_for_node_startup() {
    for args in [
        &["--help"][..],
        &["run", "--help"],
        &["doctor", "--help"],
        &["init", "--help"],
        &["upgrade", "status", "--help"],
    ] {
        let err = parse_startup_args(args).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp);
        assert_eq!(
            err.to_string().contains("--autoupgrade"),
            args.len() == 1 || args[0] == "run"
        );
    }
}

#[test]
fn agent_help_distinguishes_node_options_from_the_stdio_client() {
    for args in [
        &["--help"][..],
        &["run", "--help"],
        &["mcp", "--help"],
        &["roles", "--help"],
        &["init", "--help"],
        &["devnet", "--help"],
        &["localnet", "-h"],
        &["upgrade", "status", "--help"],
    ] {
        let err = parse_startup_args(args).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp);
        let help = err.to_string();
        // The client help mentions --agent in prose and offers --agent-url.
        let lists = |flag: &str| {
            help.lines()
                .any(|line| line.split_whitespace().next() == Some(flag))
        };
        let listener = cfg!(all(feature = "mcp", feature = "admin"))
            && (args.len() == 1 || matches!(args[0], "run" | "devnet" | "localnet"));
        for flag in [
            "--agent",
            "--agent-port",
            "--agent-token-file",
            "--agent-control-token-file",
        ] {
            assert_eq!(lists(flag), listener, "{args:?} / {flag}");
        }
        if args[0] == "mcp" {
            assert!(lists("--agent-url") && lists("--token-file"));
        }
    }
}

#[cfg(all(feature = "mcp", feature = "admin"))]
#[test]
fn agent_listener_is_opt_in_and_conflicts_outside_node_startup() {
    let port_only = parse_startup_args(&["run", "--agent-port", "49442"]).unwrap();
    assert!(port_only.agent_listener().is_none());
    let flags = &["--agent", "--agent-token-file", "read.token"][..];
    let run = &["run"][..];
    for args in [flags.to_vec(), [flags, run].concat(), [run, flags].concat()] {
        assert!(parse_startup_args(&args).unwrap().agent);
    }
    for command in ["devnet", "localnet"] {
        let action = &[command][..];
        for args in [[flags, action].concat(), [action, flags].concat()] {
            let cli = parse_startup_args(&args).unwrap();
            assert!(cli.agent && cli.devnet.is_some() && !cli.web && !cli.explorer);
        }
        let cli = parse_startup_args(&[command, "--agent-port", "49352"]).unwrap();
        assert!(cli.agent_listener().is_none());
    }
    for command in ["mcp", "roles", "init"] {
        let action = &[command][..];
        for args in [[flags, action].concat(), [action, flags].concat()] {
            let err = parse_startup_args(&args).unwrap_err();
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::ArgumentConflict,
                "{args:?}"
            );
            assert!(err.to_string().contains("--agent"), "{args:?}");
        }
    }
}

#[test]
fn devnet_help_lists_only_supported_options() {
    let help = |args: &[&str]| {
        let err = parse_startup_args(args).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp);
        err.to_string()
    };
    for name in ["devnet", "localnet"] {
        for flag in ["-h", "--help"] {
            let text = help(&[name, flag]);
            for option in ["--nodes", "--directory", "--explorer-port", "--stop-on-eof"] {
                assert!(text.contains(option), "{name} {flag} omitted {option}");
            }
            #[cfg(feature = "admin")]
            for option in [
                "--web",
                "--admin-port",
                "--admin-token-file",
                "--admin-policy-file",
            ] {
                assert!(text.contains(option), "{name} {flag} omitted {option}");
            }
            for option in [
                "--role",
                "--show-role",
                "--neofs-",
                "--wallet",
                "--admin-signing",
                "--admin-backup-root",
                "--autoupgrade",
                "--backup-dir",
                "--verify-backup",
                "--restore-backup",
            ] {
                assert!(!text.contains(option), "{name} {flag} advertised {option}");
            }
        }
    }
    assert!(help(&["run", "--help"]).contains("--show-role"));
    for action in ["backup", "verify-backup", "restore"] {
        assert!(help(&["db", action, "--help"]).contains("--role"));
    }
}

#[test]
fn devnet_hidden_flags_still_report_conflicts_in_both_positions() {
    let rejected: &[&[&str]] = &[
        &["--role", "consensus"],
        &["--role-public-key", "02"],
        &["--show-role"],
        &["--wallet", "wallet.json"],
        &["--neofs-config", "node.yaml"],
        #[cfg(feature = "admin")]
        &["--admin-backup-root", "backups"],
        #[cfg(feature = "admin")]
        &["--admin-signing", "--web"],
    ];
    for name in ["devnet", "localnet"] {
        let cli = parse_startup_args(&["--explorer", name, "--explorer-port", "49441"]).unwrap();
        assert!(cli.devnet.is_some() && cli.explorer);
        assert_eq!(cli.explorer_port, Some(49441));
        let command = &[name][..];
        for &flags in rejected {
            let message = format!("{} cannot be combined with devnet", flags[0]);
            for args in [[flags, command].concat(), [command, flags].concat()] {
                let err = parse_startup_args(&args).unwrap_err();
                assert_eq!(
                    err.kind(),
                    clap::error::ErrorKind::ArgumentConflict,
                    "{args:?}"
                );
                assert!(err.to_string().contains(&message), "{args:?}");
            }
        }
    }
}

#[test]
fn devnet_accepts_only_managed_sizes_and_options() {
    let parse = parse_startup_args;
    assert_eq!(parse(&["devnet"]).unwrap().devnet.unwrap().nodes, 1);
    for count in ["1", "4", "7"] {
        let parsed =
            parse(&["devnet", "--nodes", count, "--explorer", "--dir", "private"]).unwrap();
        assert!(parsed.explorer);
        let network = parsed.devnet.unwrap();
        assert_eq!(network.nodes.to_string(), count);
        assert_eq!(
            network.directory.as_deref(),
            Some(std::path::Path::new("private"))
        );
    }
    for args in [
        ["devnet", "--nodes", "2"],
        ["devnet", "--nodes", "0"],
        ["devnet", "--nodes", "8"],
        ["devnet", "--role", "full"],
        ["--role", "consensus", "devnet"],
        ["--network", "mainnet", "devnet"],
        ["devnet", "--base-port", "65509"],
        ["devnet", "--base-port", "1023"],
        ["devnet", "--block-time-ms", "999"],
        ["devnet", "--block-time-ms", "60001"],
        ["devnet", "--explorer-port", "0"],
    ] {
        assert!(parse(&args).is_err(), "{args:?}");
    }
    assert!(parse(&["devnet", "--base-port", "65508", "--block-time-ms", "60000"]).is_ok());
    assert!(parse(&["devnet", "--base-port", "1024", "--block-time-ms", "1000"]).is_ok());
    #[cfg(feature = "admin")]
    {
        assert!(parse(&["devnet", "--admin-signing"]).is_err());
        for args in [
            ["--web", "devnet", "--explorer"],
            ["--explorer", "devnet", "--web"],
        ] {
            let parsed = parse(&args).unwrap();
            assert!(parsed.web && parsed.explorer);
        }
    }
}

fn looks_secret(text: &str) -> bool {
    ["pass", "secret", "token", "credential"]
        .iter()
        .any(|fragment| text.to_lowercase().contains(fragment))
}

#[test]
fn secret_arguments_hide_their_environment_values() {
    // `--help` prints `[env: NAME=value]` unless the value is hidden, so
    // anyone able to run the binary would read credentials out of the
    // environment it was started from.
    let command = NodeCli::command();
    let mut guarded = Vec::new();
    for argument in command.get_arguments() {
        let Some(variable) = argument.get_env() else {
            continue;
        };
        let variable = variable.to_string_lossy();
        let name = argument.get_long().unwrap_or_default();
        if !looks_secret(&variable) && !looks_secret(name) {
            continue;
        }
        assert!(
            argument.is_hide_env_values_set(),
            "--{name} ({variable}) prints its environment value into --help"
        );
        assert!(
            !argument.is_hide_env_set(),
            "--{name} should still name its variable so operators can find it"
        );
        guarded.push(variable.to_string());
    }
    // The exact set, in every feature combination.
    let mut expected = vec![
        "NEO_NEOFS_WALLET_PASS_FILE".to_string(),
        "NEO_RPC_PASS".to_string(),
        "NEO_RPC_TLS_PASS".to_string(),
        "NEO_WALLET_PASSWORD".to_string(),
    ];
    #[cfg(feature = "admin")]
    expected.extend([
        "NEO_ADMIN_TOKEN".to_string(),
        "NEO_ADMIN_TOKEN_FILE".to_string(),
    ]);
    guarded.sort_unstable();
    expected.sort_unstable();
    assert_eq!(
        guarded, expected,
        "the credential environment overrides are not all guarded"
    );
}

#[test]
fn run_accepts_network_magic_on_either_side_and_rejects_conflicts() {
    let parse = |args: &[&str]| {
        NodeCli::parse_startup_from(
            std::iter::once("neo-node")
                .chain(args.iter().copied())
                .map(Into::into),
        )
    };
    for args in [
        &["--network-magic", "99102612", "run"][..],
        &["run", "--network-magic", "99102612"],
        &[
            "--network-magic=99102612",
            "run",
            "--network-magic",
            "99102612",
        ],
    ] {
        assert_eq!(parse(args).unwrap().network_magic, Some(99102612));
    }
    assert!(parse(&["--network", "main", "run", "--network", "MAINNET"]).is_ok());
    assert!(parse(&["--role", "validator", "run", "--role", "consensus"]).is_ok());
    assert!(parse(&["--role-public-key=0X02A", "run", "--role-public-key=02a"]).is_ok());
    let joined = parse(&["--role", "candidate", "run", "--role-public-key", "0123"]).unwrap();
    assert_eq!(joined.role, Some(crate::config::NodeRole::Candidate));
    assert_eq!(joined.role_public_key.as_deref(), Some("0123"));
    for args in [
        ["--network", "mainnet", "run", "--network", "testnet"],
        ["--network-magic", "1", "run", "--network-magic", "2"],
        ["--role", "candidate", "run", "--role", "oracle"],
        ["--role", "candidate", "init", "--role", "oracle"],
        [
            "--role-public-key",
            "02a",
            "run",
            "--role-public-key",
            "02b",
        ],
    ] {
        let err = parse(&args).expect_err("a repeated option cannot change networks");
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }
}

#[test]
fn maintenance_commands_keep_role_specific_paths_after_the_subcommand() {
    use crate::config::NodeRole;
    for args in [
        &["doctor", "--role", "archive"][..],
        &[
            "db",
            "export-acc",
            "--role=archive",
            "--output",
            "x.acc",
            "--range",
            "0..=1",
        ],
        &[
            "db",
            "--role",
            "archive",
            "dump-storage",
            "--output",
            "x.jsonl",
        ],
    ] {
        let cli = NodeCli::parse_startup_from(
            std::iter::once("neo-node")
                .chain(args.iter().copied())
                .map(Into::into),
        )
        .unwrap();
        assert_eq!(cli.role, Some(NodeRole::Archive));
    }
}

#[test]
fn role_flags_work_before_and_after_subcommands() {
    use crate::config::NodeRole;
    for args in [
        vec!["neo-node", "run", "--role", "consensus"],
        vec!["neo-node", "--role", "VALIDATOR", "run"],
        vec!["neo-node", "--role", "Consensus"],
    ] {
        let mut cli = NodeCli::try_parse_from(args).unwrap();
        cli.normalize_subcommand();
        assert_eq!(cli.role, Some(NodeRole::Consensus));
        assert!(cli.init_config.is_none());
    }
    for args in [
        vec!["neo-node", "init", "--role", "validator"],
        vec!["neo-node", "--init-config", "consensus"],
    ] {
        let mut cli = NodeCli::try_parse_from(args).unwrap();
        cli.normalize_subcommand();
        assert_eq!(cli.init_config, Some(NodeRole::Consensus));
    }
    for args in [
        vec!["neo-node", "run", "--role", "unknown"],
        vec!["neo-node", "init", "--role", "unknown"],
        vec!["neo-node", "--role", "oracle", "--role", "exchange"],
    ] {
        assert!(NodeCli::try_parse_from(args).is_err());
    }
}

#[test]
fn health_listener_defaults_to_loopback() {
    let cli = NodeCli::parse_from(["neo-node"]);
    assert_eq!(cli.health_port, None);
    assert_eq!(cli.health_bind, "127.0.0.1");
    let bind = crate::ops::health::resolve_bind(&cli.health_bind, 9090).expect("default bind");
    assert!(bind.ip().is_loopback());

    let cli = NodeCli::parse_from([
        "neo-node",
        "--health-port",
        "9090",
        "--health-bind",
        "0.0.0.0",
    ]);
    assert_eq!(cli.health_port, Some(9090));
    assert_eq!(cli.health_bind, "0.0.0.0");
    assert!(
        !crate::ops::health::resolve_bind(&cli.health_bind, 9090)
            .expect("any")
            .ip()
            .is_loopback()
    );
    // A host name is reported instead of resolved or silently widened.
    assert!(crate::ops::health::resolve_bind("localhost", 9090).is_err());
}

#[test]
fn empty_environment_values_behave_as_unset() {
    // Compose files and orchestrators hand variables through as `NAME=`
    // when nothing is configured (docker-compose.yml does it for
    // NEO_RPC_PORT and NEO_LISTEN_PORT). That must not turn into an empty
    // value or a parse error.
    let variable = "NEO_CLAP_EMPTY_VALUE_PROBE";
    let mut command = clap::Command::new("probe").arg(
        clap::Arg::new("port")
            .long("port")
            .env(variable)
            .value_parser(clap::value_parser!(u16)),
    );

    let unset = command.clone().try_get_matches_from(["probe"]);
    assert!(unset.is_ok());

    // SAFETY: the variable is private to this test.
    #[allow(unused_unsafe)]
    unsafe {
        std::env::set_var(variable, "");
    }
    let empty = command.try_get_matches_from(["probe"]);
    // SAFETY: the variable is private to this test.
    #[allow(unused_unsafe)]
    unsafe {
        std::env::remove_var(variable);
    }
    empty.unwrap_or_else(|err| panic!("an empty environment value must be ignored: {err}"));
}

#[test]
fn subcommands_normalize_into_legacy_cli_fields() {
    let mut cli = NodeCli::parse_from(["neo-node", "init", "--role", "rpc"]);
    cli.normalize_subcommand();
    assert_eq!(cli.init_config, Some(crate::config::NodeRole::Rpc));

    let mut doc = NodeCli::parse_from(["neo-node", "doctor"]);
    doc.normalize_subcommand();
    assert!(doc.doctor);

    let mut run_ex = NodeCli::parse_from([
        "neo-node",
        "run",
        "--network",
        "mainnet",
        "--config",
        "exchange.toml",
        "--rpc-exchange",
        "--rpc-user",
        "custody",
        "--rpc-pass-file",
        "/run/secrets/rpc_pass",
        "--rpc-allowed-ips",
        "127.0.0.1,10.20.0.0/16",
        "--health-max-header-lag",
        "30",
        "--health-min-peers",
        "3",
        "--health-max-block-age-secs",
        "120",
        "--shutdown-drain-secs",
        "15",
        "--upgrade-dir",
        "/var/lib/neo/upgrades",
        "--check-config",
    ]);
    run_ex.normalize_subcommand();
    assert_eq!(run_ex.network.as_deref(), Some("mainnet"));
    assert_eq!(run_ex.config, Some(PathBuf::from("exchange.toml")));
    assert!(run_ex.rpc_exchange);
    assert_eq!(run_ex.rpc_user.as_deref(), Some("custody"));
    assert_eq!(
        run_ex.rpc_pass_file,
        Some(PathBuf::from("/run/secrets/rpc_pass"))
    );
    assert_eq!(
        run_ex.rpc_allowed_ips,
        vec!["127.0.0.1".to_string(), "10.20.0.0/16".to_string()]
    );
    assert_eq!(run_ex.health_max_header_lag, Some(30));
    assert_eq!(run_ex.health_min_peers, Some(3));
    assert_eq!(run_ex.health_max_block_age_secs, Some(120));
    assert_eq!(run_ex.shutdown_drain_secs, 15);
    assert_eq!(
        run_ex.upgrade_dir,
        Some(PathBuf::from("/var/lib/neo/upgrades"))
    );
    assert!(run_ex.check_config);

    let mut upg = NodeCli::parse_from([
        "neo-node",
        "upgrade",
        "stage",
        "--version",
        "v1.3.0",
        "--apply-at-height",
        "16000000",
    ]);
    upg.normalize_subcommand();
    assert!(matches!(
        upg.upgrade_command,
        Some(crate::cli::UpgradeCommand::Stage {
            apply_at_height: Some(16_000_000),
            ..
        })
    ));

    let mut dec = NodeCli::parse_from(["neo-node", "decode-id", "0x00"]);
    dec.normalize_subcommand();
    assert_eq!(dec.decode_id.as_deref(), Some("0x00"));

    let mut encsp = NodeCli::parse_from([
        "neo-node",
        "export-ncsp",
        "--output",
        "chain.ncsp",
        "--range",
        "0..=2000000",
        "--traceable-window",
        "200000",
    ]);
    encsp.normalize_subcommand();
    assert_eq!(encsp.export_ncsp, Some(PathBuf::from("chain.ncsp")));
    assert_eq!(encsp.export_ncsp_range.as_deref(), Some("0..=2000000"));
    assert_eq!(encsp.export_ncsp_traceable_window, Some(200_000));

    let mut incsp = NodeCli::parse_from(["neo-node", "import-ncsp", "--input", "chain.ncsp"]);
    incsp.normalize_subcommand();
    assert_eq!(incsp.import_ncsp, Some(PathBuf::from("chain.ncsp")));

    let mut sign = NodeCli::parse_from([
        "neo-node",
        "ncsp",
        "sign",
        "--key",
        "signer.json",
        "--package",
        "chain.ncsp",
    ]);
    sign.normalize_subcommand();
    assert!(matches!(sign.ncsp_command, Some(NcspCommand::Sign { .. })));

    let mut audit = NodeCli::parse_from(["neo-node", "verify-audit", "audit.jsonl"]);
    audit.normalize_subcommand();
    assert_eq!(audit.verify_audit, Some(PathBuf::from("audit.jsonl")));

    let mut tui = NodeCli::parse_from([
        "neo-node",
        "tui",
        "--rpc",
        "http://127.0.0.1:20332",
        "--once",
    ]);
    tui.normalize_subcommand();
    assert_eq!(tui.tui_rpc.as_deref(), Some("http://127.0.0.1:20332"));
    assert!(tui.tui_once);

    let mut run_net = NodeCli::parse_from(["neo-node", "run", "--network", "mainnet"]);
    run_net.normalize_subcommand();
    assert_eq!(run_net.network.as_deref(), Some("mainnet"));

    let mut rebuild = NodeCli::parse_from([
        "neo-node",
        "rebuild-mpt",
        "--storage",
        "./chain",
        "--backend",
        "mdbx",
        "--height",
        "42",
        "--full-state",
    ]);
    rebuild.normalize_subcommand();
    assert!(rebuild.rebuild_mpt);
    assert_eq!(rebuild.storage, Some(PathBuf::from("./chain")));
    assert_eq!(rebuild.backend.as_deref(), Some("mdbx"));
    assert_eq!(rebuild.rebuild_mpt_height, Some(42));
    assert!(rebuild.rebuild_mpt_full_state);

    let mut snap = NodeCli::parse_from([
        "neo-node",
        "snap-sync",
        "--peer",
        "127.0.0.1:20339",
        "--root",
        "0x1111111111111111111111111111111111111111111111111111111111111111",
        "--storage",
        "./snap",
        "--chunk-size",
        "1024",
    ]);
    snap.normalize_subcommand();
    assert_eq!(snap.snap_sync_peer.as_deref(), Some("127.0.0.1:20339"));
    assert_eq!(snap.storage, Some(PathBuf::from("./snap")));
    assert_eq!(snap.snap_sync_chunk_size, 1024);

    let mut exp = NodeCli::parse_from([
        "neo-node",
        "snapshot-export",
        "--storage",
        "./archive",
        "--out",
        "./bundle",
        "--root-index",
        "42",
        "--root",
        "0x1111111111111111111111111111111111111111111111111111111111111111",
        "--chunk-size",
        "2048",
    ]);
    exp.normalize_subcommand();
    assert_eq!(exp.snapshot_export_dir, Some(PathBuf::from("./bundle")));
    assert_eq!(exp.snapshot_root_index, Some(42));
    assert_eq!(exp.snap_sync_chunk_size, 2048);

    let mut imp = NodeCli::parse_from([
        "neo-node",
        "snapshot-import",
        "--input",
        "./bundle",
        "--storage",
        "./fresh",
        "--network-magic",
        "894710606",
        "--root-index",
        "42",
        "--root",
        "0x1111111111111111111111111111111111111111111111111111111111111111",
    ]);
    imp.normalize_subcommand();
    assert_eq!(imp.snapshot_import_dir, Some(PathBuf::from("./bundle")));
    assert_eq!(imp.snapshot_network_magic, 894_710_606);
    assert_eq!(imp.snapshot_root_index, Some(42));

    let ks = NodeCli::parse_from([
        "neo-node",
        "--state-root-sync",
        "--execution-mode",
        "canonical",
        "--execution-serial",
    ]);
    assert!(ks.state_root_sync);
    assert!(!ks.state_root_async);
    assert_eq!(ks.execution_mode.as_deref(), Some("canonical"));
    assert!(ks.execution_serial);

    let mut neofs = NodeCli::parse_from([
        "neo-node",
        "neofs-snap-sync",
        "--container",
        "C3swfg8MiMJ9bXbeFG6dWJTCoHp9hAEZkHezvbSwK1Cc",
        "--address",
        "grpc://node1.frostfs.info:8080",
        "--storage",
        "./neofs-snap",
        "--root-index",
        "100",
        "--root",
        "0x1111111111111111111111111111111111111111111111111111111111111111",
        "--workers",
        "4",
    ]);
    neofs.normalize_subcommand();
    assert_eq!(
        neofs.neofs_snap_container.as_deref(),
        Some("C3swfg8MiMJ9bXbeFG6dWJTCoHp9hAEZkHezvbSwK1Cc")
    );
    assert_eq!(
        neofs.neofs_snap_addresses,
        vec!["grpc://node1.frostfs.info:8080"]
    );
    assert_eq!(neofs.neofs_snap_workers, 4);

    let main_cfg = crate::config::NodeConfig::built_in_profile("mainnet").expect("mainnet");
    assert_eq!(main_cfg.protocol_settings().max_transactions_per_block, 200);
    assert_eq!(main_cfg.p2p.listen_port, Some(10_333));
    assert_eq!(main_cfg.rpc.port, Some(10_332));
    assert!(!main_cfg.p2p.seed_nodes.is_empty());
    #[cfg(feature = "mdbx")]
    assert_eq!(main_cfg.storage_backend(), Some("mdbx"));
    let test_cfg = crate::config::NodeConfig::built_in_profile("testnet").expect("testnet");
    assert_eq!(
        test_cfg.protocol_settings().max_transactions_per_block,
        5_000
    );
    assert_eq!(test_cfg.p2p.listen_port, Some(20_333));
    assert_eq!(test_cfg.rpc.port, Some(20_332));
    assert!(!test_cfg.p2p.seed_nodes.is_empty());
    #[cfg(feature = "mdbx")]
    assert_eq!(test_cfg.storage_backend(), Some("mdbx"));
    assert!(crate::config::NodeConfig::built_in_profile("unknown").is_err());
}

#[test]
fn grouped_attach_db_and_snapshot_subcommands_normalize() {
    let mut attach = NodeCli::parse_from([
        "neo-node",
        "attach",
        "--rpc",
        "http://127.0.0.1:20332",
        "--interval-ms",
        "500",
        "--once",
    ]);
    attach.normalize_subcommand();
    assert_eq!(attach.tui_rpc.as_deref(), Some("http://127.0.0.1:20332"));

    let mut run_cmd = NodeCli::parse_from([
        "neo-node",
        "run",
        "--config",
        "/etc/neo/config.toml",
        "--storage",
        "/var/lib/neo",
        "--health-port",
        "9090",
        "--check-config",
    ]);
    run_cmd.normalize_subcommand();
    assert_eq!(
        run_cmd.config.as_deref(),
        Some(std::path::Path::new("/etc/neo/config.toml"))
    );
    assert_eq!(
        run_cmd.storage.as_deref(),
        Some(std::path::Path::new("/var/lib/neo"))
    );
    assert_eq!(run_cmd.health_port, Some(9090));
    assert!(run_cmd.check_config);
    assert_eq!(attach.tui_interval_ms, 500);
    assert!(attach.tui_once);

    let mut db_export = NodeCli::parse_from([
        "neo-node",
        "db",
        "export-acc",
        "--output",
        "chain.acc",
        "--range",
        "0..=100",
    ]);
    db_export.normalize_subcommand();
    assert_eq!(db_export.export_acc, Some(PathBuf::from("chain.acc")));
    assert_eq!(db_export.export_range.as_deref(), Some("0..=100"));

    let mut db_dump = NodeCli::parse_from([
        "neo-node",
        "db",
        "dump-storage",
        "--output",
        "dump.csv",
        "--format",
        "csv",
        "--contract",
        "-6",
    ]);
    db_dump.normalize_subcommand();
    assert_eq!(db_dump.dump_storage, Some(PathBuf::from("dump.csv")));
    assert_eq!(db_dump.dump_format, "csv");
    assert_eq!(db_dump.dump_contract, Some(-6));

    let mut db_migrate = NodeCli::parse_from([
        "neo-node",
        "db",
        "migrate-engine",
        "--from",
        "./rocks",
        "--to",
        "./mdbx",
    ]);
    db_migrate.normalize_subcommand();
    assert_eq!(
        db_migrate.migrate_engine_from,
        Some(PathBuf::from("./rocks"))
    );
    assert_eq!(db_migrate.migrate_engine_to, Some(PathBuf::from("./mdbx")));

    let mut db_rebuild = NodeCli::parse_from([
        "neo-node",
        "db",
        "rebuild-mpt",
        "--storage",
        "./chain",
        "--height",
        "77",
        "--full-state",
    ]);
    db_rebuild.normalize_subcommand();
    assert!(db_rebuild.rebuild_mpt);
    assert_eq!(db_rebuild.storage, Some(PathBuf::from("./chain")));
    assert_eq!(db_rebuild.backend.as_deref(), Some("mdbx"));
    assert_eq!(db_rebuild.rebuild_mpt_height, Some(77));
    assert!(db_rebuild.rebuild_mpt_full_state);

    let mut db_prune = NodeCli::parse_from([
        "neo-node",
        "db",
        "prune-history",
        "--storage",
        "./chain",
        "--keep-from-height",
        "1000",
    ]);
    db_prune.normalize_subcommand();
    assert_eq!(db_prune.storage, Some(PathBuf::from("./chain")));
    assert_eq!(db_prune.backend.as_deref(), Some("mdbx"));
    assert_eq!(db_prune.prune_history_keep_from, Some(1000));

    let mut snap_export = NodeCli::parse_from([
        "neo-node",
        "snapshot",
        "export",
        "--storage",
        "./archive",
        "--out",
        "./bundle",
        "--root-index",
        "42",
        "--root",
        "0x1111111111111111111111111111111111111111111111111111111111111111",
        "--chunk-size",
        "2048",
    ]);
    snap_export.normalize_subcommand();
    assert_eq!(
        snap_export.snapshot_export_dir,
        Some(PathBuf::from("./bundle"))
    );
    assert_eq!(snap_export.snapshot_root_index, Some(42));
    assert_eq!(snap_export.snap_sync_chunk_size, 2048);

    let mut snap_import = NodeCli::parse_from([
        "neo-node",
        "snapshot",
        "import",
        "--input",
        "./bundle",
        "--storage",
        "./fresh",
        "--network-magic",
        "894710606",
        "--root-index",
        "42",
        "--root",
        "0x1111111111111111111111111111111111111111111111111111111111111111",
    ]);
    snap_import.normalize_subcommand();
    assert_eq!(
        snap_import.snapshot_import_dir,
        Some(PathBuf::from("./bundle"))
    );
    assert_eq!(snap_import.snapshot_network_magic, 894_710_606);
    assert_eq!(snap_import.snapshot_root_index, Some(42));

    let mut snap_sync = NodeCli::parse_from([
        "neo-node",
        "snapshot",
        "snap-sync",
        "--peer",
        "127.0.0.1:20339",
        "--root",
        "0x1111111111111111111111111111111111111111111111111111111111111111",
        "--storage",
        "./snap",
        "--chunk-size",
        "1024",
    ]);
    snap_sync.normalize_subcommand();
    assert_eq!(snap_sync.snap_sync_peer.as_deref(), Some("127.0.0.1:20339"));
    assert_eq!(snap_sync.snap_sync_chunk_size, 1024);

    let mut snap_neofs = NodeCli::parse_from([
        "neo-node",
        "snapshot",
        "neofs-sync",
        "--container",
        "C3swfg8MiMJ9bXbeFG6dWJTCoHp9hAEZkHezvbSwK1Cc",
        "--address",
        "grpc://node1.frostfs.info:8080",
        "--storage",
        "./neofs-snap",
        "--root-index",
        "100",
        "--root",
        "0x1111111111111111111111111111111111111111111111111111111111111111",
        "--workers",
        "4",
    ]);
    snap_neofs.normalize_subcommand();
    assert_eq!(
        snap_neofs.neofs_snap_container.as_deref(),
        Some("C3swfg8MiMJ9bXbeFG6dWJTCoHp9hAEZkHezvbSwK1Cc")
    );
    assert_eq!(snap_neofs.neofs_snap_workers, 4);

    let mut wallet_info = NodeCli::parse_from([
        "neo-node",
        "wallet",
        "info",
        "--path",
        "./node.db3",
        "--password-file",
        "./pw.txt",
    ]);
    wallet_info.normalize_subcommand();
    assert_eq!(
        wallet_info.wallet_info_path,
        Some(PathBuf::from("./node.db3"))
    );
    assert_eq!(
        wallet_info.wallet_password_file,
        Some(PathBuf::from("./pw.txt"))
    );
}

#[test]
fn parses_repeatable_exex_wasm_plugin_flags() {
    let cli = NodeCli::parse_from([
        "neo-node",
        "--exex-wasm-plugin",
        "a.wasm",
        "--exex-wasm-plugin",
        "b.wat",
        "run",
    ]);
    assert_eq!(
        cli.exex_wasm_plugins,
        vec![PathBuf::from("a.wasm"), PathBuf::from("b.wat")]
    );
}

#[test]
fn parses_fast_sync_custom_url_and_import_only_flags() {
    let cli = NodeCli::parse_from([
        "neo-node",
        "--network",
        "mainnet",
        "--fast-sync-url",
        "https://mirror.example.com/chain.0.acc.zip",
        "--fast-sync-md5",
        "C3739A405016741BFBB0F042554027A3",
        "--fast-sync-connections",
        "24",
        "--fast-sync-keep-package",
        "--import-only",
    ]);
    assert_eq!(
        cli.fast_sync_url.as_deref(),
        Some("https://mirror.example.com/chain.0.acc.zip")
    );
    assert_eq!(
        cli.fast_sync_md5.as_deref(),
        Some("C3739A405016741BFBB0F042554027A3")
    );
    assert_eq!(cli.fast_sync_connections, Some(24));
    assert!(cli.fast_sync_keep_package);
    assert!(cli.import_only);
}

#[test]
fn ncsp_inspect_selects_known_indexes_with_strict_file_digests() {
    use neo_system::snapshot_history::SnapshotIndex;
    let digest = "Ab".repeat(32);
    let args = [
        "ncsp",
        "inspect",
        "--package",
        "check.ncsp",
        "--expect-index",
    ];
    let parse = |pin: &str| parse_startup_args(&[args.as_slice(), &[pin]].concat());
    for pin in [
        digest.clone(),
        format!("ledger={digest}"),
        format!("application_logs:{digest}"),
        format!("tokens_tracker= {digest}"),
        format!("state_reads=0x{digest}"),
        format!("state_reads={}", &digest[..63]),
        format!("state_reads={}!", &digest[..63]),
    ] {
        assert!(parse(&pin).is_err(), "{pin}");
    }
    let cmd = parse(&format!("application_logs={digest}")).unwrap();
    let Some(NcspCommand::Inspect { pins, target, .. }) = cmd.ncsp_command else {
        panic!("expected inspect")
    };
    assert_eq!(
        pins.expect_index,
        vec![(SnapshotIndex::ApplicationLogs, digest.to_ascii_lowercase())]
    );
    assert_eq!(*target, InspectTarget::default());
}
