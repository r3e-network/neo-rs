//! Probe packaged candidates and verify supervised startup failures without networking.
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    fs,
    io::Write,
    net::{Ipv4Addr, TcpListener},
    path::Path,
    process::{Output, Stdio},
    time::Duration,
};
use tokio::{process::Command, time::timeout};

const PROFILE: &str = r#"
[p2p]
listen_address = "127.0.0.1"
min_desired_connections = 0
seed_nodes = []
[fast_sync]
auto = false
[storage]
backend = "memory"
path = "ledger"
[unlock_wallet]
is_active = false
path = "wallet.json"
[logging]
active = true
file_enabled = true
file_path = "logs/node.log"
"#;

async fn probe(profile: &str, args: &[&str]) -> Result<Output> {
    probe_with_files(profile, args, "upgrades", &[]).await
}

async fn probe_with_files(
    profile: &str,
    args: &[&str],
    upgrade_dir: &str,
    files: &[(&str, &str)],
) -> Result<Output> {
    probe_with_stop(profile, args, upgrade_dir, files, None).await
}

async fn probe_with_stop(
    profile: &str,
    args: &[&str],
    upgrade_dir: &str,
    files: &[(&str, &str)],
    stop: Option<&str>,
) -> Result<Output> {
    let dir = tempfile::tempdir()?;
    let mut inputs = vec![("node.toml", profile)];
    inputs.extend_from_slice(files);
    for &(name, contents) in &inputs {
        // The saved policy and both Agent tokens require owner-only files on Unix.
        let mut file = tempfile::NamedTempFile::new_in(dir.path())?;
        file.write_all(contents.as_bytes())?;
        file.persist(dir.path().join(name))?;
    }

    let mut command = isolated_command(dir.path());
    command.args(args).args([
        "--config",
        "node.toml",
        "--upgrade-dir",
        upgrade_dir,
        "--check-config",
    ]);
    if let Some(stop) = stop {
        command.env("NEO_IMPORT_STOP_HEIGHT", stop);
    }
    let output = timeout(Duration::from_secs(15), command.output())
        .await
        .context("candidate preflight did not exit")??;
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure!(
        !stderr.contains("watchdog started"),
        "preflight started the supervisor"
    );
    // No logs, database, wallet, policy or upgrade files created on either path.
    assert_eq!(fs::read_dir(dir.path())?.count(), inputs.len());
    for (name, contents) in inputs {
        ensure!(
            fs::read(dir.path().join(name))? == contents.as_bytes(),
            "preflight modified {name}"
        );
    }
    Ok(output)
}

fn isolated_command(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_neo-node"));
    command
        .current_dir(dir)
        .env_clear()
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    // Retain platform loader paths, never deployment overrides or credentials.
    for key in [
        "PATH",
        "SystemRoot",
        "WINDIR",
        "LD_LIBRARY_PATH",
        "DYLD_LIBRARY_PATH",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    for key in ["HOME", "USERPROFILE", "TMP", "TEMP", "TMPDIR"] {
        command.env(key, dir);
    }
    command
}

#[cfg(feature = "mdbx")]
#[tokio::test]
async fn config_checks_leave_first_boot_eligible_for_fast_sync() -> Result<()> {
    for network in ["mainnet", "testnet"] {
        let directory = tempfile::tempdir()?;
        let ledger = directory.path().join("ledger");
        for mode in [
            "--show-role",
            "--check-config",
            "--check-all",
            "--check-storage",
        ] {
            let mut cmd = isolated_command(directory.path());
            cmd.args([
                "--network",
                network,
                "--role",
                "full",
                "--storage",
                "ledger",
                mode,
            ]);
            let output = timeout(Duration::from_secs(15), cmd.output()).await??;
            ensure!(
                output.status.success(),
                "{network} {mode} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            if matches!(mode, "--check-storage" | "--check-all") {
                // Write probes are allowed, but the store must still be empty.
                assert_eq!(fs::read_dir(&ledger)?.count(), 0, "{network} {mode}");
            } else {
                assert!(!ledger.exists(), "{network} {mode} created ledger data");
            }
        }
        fs::write(ledger.join(".write_test"), b"operator file")?;
        let mut cmd = isolated_command(directory.path());
        cmd.args([
            "--network",
            network,
            "--role",
            "full",
            "--storage",
            "ledger",
            "--check-all",
        ]);
        let output = timeout(Duration::from_secs(15), cmd.output()).await??;
        ensure!(output.status.success(), "repeat check failed on {network}");
        assert_eq!(fs::read(ledger.join(".write_test"))?, b"operator file");
        assert_eq!(fs::read_dir(&ledger)?.count(), 1);
    }
    Ok(())
}

#[tokio::test]
async fn preflight_does_not_open_live_log_or_create_wallet_directories() -> Result<()> {
    let profile = format!("{PROFILE}\n[rpc]\nenabled = true\nwallet_directory = \"private\"\n");
    for args in [&[][..], &["--autoupgrade"][..]] {
        let out = probe(&profile, args).await?;
        ensure!(out.status.success(), "preflight failed: {out:?}");
    }
    Ok(())
}

#[tokio::test]
async fn supervised_fixed_ncsp_stops_on_the_first_configuration_error() -> Result<()> {
    for (mode, import) in [
        ("--supervise", "--import-acc"),
        ("--autoupgrade", "--import-acc"),
        ("--supervise", "--import-ncsp"),
    ] {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("node.toml"), PROFILE)?;
        fs::write(dir.path().join("alias.acc"), b"NCSP")?;
        let mut cmd = isolated_command(dir.path());
        #[cfg(feature = "mdbx")]
        cmd.args(["--backend", "mdbx"]);
        cmd.args([
            "--config",
            "node.toml",
            "--upgrade-dir",
            "upgrades",
            mode,
            "--max-crash-restarts",
            "1",
            import,
            "alias.acc",
        ]);
        let out = timeout(Duration::from_secs(30), cmd.output()).await??;
        let stderr = String::from_utf8_lossy(&out.stderr);
        // Both exhausted retries and EX_CONFIG return 78 to the service manager.
        assert_eq!(out.status.code(), Some(78), "{mode} {import}: {stderr}");
        assert_eq!(stderr.matches("--import-only").count(), 1, "{stderr}");
        assert!(
            stderr.contains("supervised child stopped with a configuration error"),
            "{stderr}"
        );
        assert!(!stderr.contains("crash-recovery backoff"), "{stderr}");
        assert!(!dir.path().join("ledger").exists());
        assert!(!dir.path().join("logs").exists());
    }
    Ok(())
}

#[tokio::test]
async fn supervised_import_only_still_checks_the_ncsp_package() -> Result<()> {
    let dir = tempfile::tempdir()?;
    fs::write(dir.path().join("node.toml"), PROFILE)?;
    fs::write(dir.path().join("alias.acc"), b"NCSP")?;
    // A child receives this marker instead of --supervise. Exercise the
    // actual one-shot import error without allowing the parent to retry it.
    let mut cmd = isolated_command(dir.path());
    cmd.env("NEO_SUPERVISED_CHILD", "1").args([
        "--config",
        "node.toml",
        "--import-only",
        "--import-acc",
        "alias.acc",
    ]);
    let out = timeout(Duration::from_secs(30), cmd.output()).await??;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("failed to verify and import NCSP"),
        "{stderr}"
    );
    Ok(())
}

fn check_report(output: Output) -> Result<()> {
    ensure!(
        output.status.success(),
        "preflight failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    // Parsing the entire buffer also rejects banners and extra JSON documents.
    let report: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(report["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(report["storage_schema"], 1);
    let features = report["features"].as_array().context("missing features")?;
    assert!(features.iter().all(Value::is_string));
    for (name, enabled) in [
        ("admin", cfg!(feature = "admin")),
        ("mcp", cfg!(feature = "mcp")),
        ("mdbx", cfg!(feature = "mdbx")),
    ] {
        assert_eq!(
            features.iter().any(|value| value == name),
            enabled,
            "{name}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn candidate_preflight_is_read_only_in_both_cli_forms() -> Result<()> {
    check_report(probe(PROFILE, &["--autoupgrade"]).await?)?;
    // A running node still owns these ports when its candidate is checked.
    let explorer = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = explorer.local_addr()?.port().to_string();
    let args = [
        "run",
        "--supervise",
        "--autoupgrade",
        "--explorer",
        "--explorer-port",
        &port,
    ];
    check_report(probe(PROFILE, &args).await?)
}

#[cfg(all(feature = "admin", feature = "mdbx"))]
#[tokio::test]
async fn exchange_preflight_accepts_busy_web_and_explorer_ports() -> Result<()> {
    let web = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let explorer = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let profile = format!(
        "{PROFILE}\n[rpc]\nbind_address = '127.0.0.1'\nrpc_user = 'preflight'\nrpc_pass = '{:032x}'\n",
        rand::random::<u128>()
    );
    let args = [
        "--supervise",
        "run",
        "--autoupgrade",
        "--role",
        "exchange",
        "--backend",
        "mdbx",
        "--web",
        "--admin-port",
        &web.local_addr()?.port().to_string(),
        "--explorer",
        "--explorer-port",
        &explorer.local_addr()?.port().to_string(),
    ];
    check_report(probe(&profile, &args).await?)
}

#[cfg(all(feature = "admin", feature = "mcp"))]
#[tokio::test]
async fn agent_preflight_preserves_busy_listener_credentials_and_mfa_policy() -> Result<()> {
    let agent = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let args = [
        "--autoupgrade",
        "--agent",
        "--agent-port",
        &agent.local_addr()?.port().to_string(),
        "--agent-token-file",
        "read.token",
        "--agent-control-token-file",
        "control.token",
    ];
    let read = format!("read-{:032x}", rand::random::<u128>());
    let control = format!("control-{:032x}", rand::random::<u128>());
    let otp = totp_rs::Secret::from(rand::random::<[u8; 20]>().as_slice()).to_base32();
    let mut saved = serde_json::json!({
        "policy": {
            "loopback_only": true, "allowed_ips": [], "denied_ips": [],
            "requests_per_second": 30, "burst": 60, "failures_before_ban": 10,
            "ban_seconds": 600, "idle_minutes": 30, "lifetime_minutes": 720,
            "max_sessions": 8, "allow_bearer": false, "agent_access": "mfa_read_only",
            "otp_for_all_changes": true, "allow_signing": false, "allow_model_analysis": false
        },
        "factor": {"secret": otp, "last_step": 42}
    });
    // With no --web, the Agent must still load the policy beside node.toml.
    for enrolled in [true, false] {
        if !enrolled {
            saved["factor"] = Value::Null;
        }
        let policy = saved.to_string();
        let files = [
            ("read.token", read.as_str()),
            ("control.token", control.as_str()),
            ("node.admin.json", policy.as_str()),
        ];
        let out = probe_with_files(PROFILE, &args, "upgrades", &files).await?;
        for stream in [&out.stdout, &out.stderr] {
            let text = String::from_utf8_lossy(stream);
            for secret in [&read, &control, &otp] {
                ensure!(
                    !text.contains(secret.as_str()),
                    "preflight printed a credential"
                );
            }
        }
        if enrolled {
            check_report(out)?;
        } else {
            assert!(!out.status.success() && out.stdout.is_empty());
            assert!(String::from_utf8_lossy(&out.stderr).contains("MFA monitoring"));
        }
    }
    Ok(())
}

#[tokio::test]
async fn candidate_preflight_checks_upgrade_directory_without_creating_it() -> Result<()> {
    let args = ["--autoupgrade"];
    let files = [("ordinary", "unchanged")];
    for path in ["ordinary", "ordinary/upgrades"] {
        let out = probe_with_files(PROFILE, &args, path, &files).await?;
        assert!(!out.status.success() && out.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("upgrade"), "{stderr}");
    }
    check_report(probe_with_files(PROFILE, &args, "missing/upgrades", &files).await?)
}

#[cfg(feature = "mdbx")]
#[tokio::test]
async fn invalid_acc_stop_height_cannot_turn_a_bounded_import_into_a_full_one() -> Result<()> {
    let args = [
        "--autoupgrade",
        "--backend",
        "mdbx",
        "--import-acc",
        "private.acc",
    ];
    let files = [("private.acc", "\0\0\0\0\u{1}\0\0\0")];
    for stop in ["", "-1", "1.5", "4294967296", "invalid"] {
        let out = probe_with_stop(PROFILE, &args, "upgrades", &files, Some(stop)).await?;
        ensure!(
            !out.status.success() && out.stdout.is_empty(),
            "accepted stop {stop:?}"
        );
        let message = String::from_utf8_lossy(&out.stderr);
        ensure!(message.contains("NEO_IMPORT_STOP_HEIGHT"), "{message}");
    }
    for stop in [None, Some("0"), Some("100"), Some("4294967295")] {
        check_report(probe_with_stop(PROFILE, &args, "upgrades", &files, stop).await?)?;
    }
    Ok(())
}

#[tokio::test]
async fn local_acc_requires_durable_storage_before_startup_or_candidate_side_effects() -> Result<()>
{
    let acc = [("private.acc", "\u{1}\0\0\0\u{2}\0\0\0")];
    for args in [
        &["--import-acc", "private.acc"][..],
        &["--autoupgrade", "--import-acc", "private.acc"],
        &["--import-acc", "private.acc", "--import-only"],
    ] {
        let out = probe_with_files(PROFILE, args, "upgrades", &acc).await?;
        let message = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success(),
            "{args:?} accepted volatile checkpoints"
        );
        assert!(
            message.contains("--import-acc") && message.contains("mdbx"),
            "{message}"
        );
    }

    // Auto-detection by magic takes precedence over the extension. NCSP has
    // its own bootstrap rules, including the autoupgrade compatibility check.
    let disguised = [("private.acc", "NCSP")];
    let out = probe_with_files(
        PROFILE,
        &["--autoupgrade", "--import-acc", "private.acc"],
        "upgrades",
        &disguised,
    )
    .await?;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("NCSP"));
    #[cfg(feature = "mdbx")]
    check_report(
        probe_with_files(
            PROFILE,
            &[
                "--autoupgrade",
                "--backend",
                "mdbx",
                "--import-acc",
                "private.acc",
            ],
            "upgrades",
            &acc,
        )
        .await?,
    )?;
    Ok(())
}

#[tokio::test]
async fn candidate_preflight_rejects_non_repeatable_bootstrap_and_read_only_storage() -> Result<()>
{
    let readonly = PROFILE.replace("[storage]", "[storage]\nread_only = true");
    for (profile, args, reason) in [
        (
            PROFILE,
            &["--autoupgrade", "--import-acc", "archive.NCSP"][..],
            "NCSP",
        ),
        (&readonly, &["--autoupgrade"], "read-only"),
    ] {
        let out = probe(profile, args).await?;
        assert!(!out.status.success() && out.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(reason), "{stderr}");
    }
    #[cfg(feature = "mdbx")]
    {
        let args = [
            "--autoupgrade",
            "--backend",
            "mdbx",
            "--fast-sync-url",
            "https://example.invalid/archive.NCSP?edition=1",
        ];
        let out = probe(PROFILE, &args).await?;
        assert!(!out.status.success() && out.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("NCSP"), "{stderr}");
    }
    Ok(())
}

#[tokio::test]
async fn candidate_preflight_rejects_neofs_and_invalid_node_settings() -> Result<()> {
    let invalid_log = format!("{PROFILE}format = 'unknown'\n");
    for (profile, reason) in [
        ("role = 'neofs'\n", "--role neofs"),
        (invalid_log.as_str(), "logging.format"),
    ] {
        let output = probe(profile, &["--autoupgrade", "--supervise"]).await?;
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(reason), "{stderr}");
    }
    Ok(())
}
