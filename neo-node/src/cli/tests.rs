use super::*;
use clap::CommandFactory;
use clap::Parser;
use std::path::PathBuf;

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
        "NEO_RPC_PASS".to_string(),
        "NEO_RPC_TLS_PASS".to_string(),
        "NEO_WALLET_PASSWORD".to_string(),
    ];
    #[cfg(feature = "admin")]
    expected.push("NEO_ADMIN_TOKEN".to_string());
    guarded.sort_unstable();
    expected.sort_unstable();
    assert_eq!(
        guarded, expected,
        "the credential environment overrides are not all guarded"
    );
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
    assert_eq!(cli.init_config.as_deref(), Some("rpc"));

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
