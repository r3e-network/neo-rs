//! Run the official NeoFS storage node as the foreground service, without
//! booting an N3 ledger or interpreting storage participation as archive sync.

use crate::cli::NodeCli;
use crate::config::NodeConfig;
use anyhow::{Context, Result, bail, ensure};
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(all(feature = "admin", feature = "mcp"))]
mod agent;
#[cfg(feature = "admin")]
mod console;
#[cfg(feature = "admin")]
mod metrics;

/// Service installation must not open native files, read credentials or
/// invoke neofs-node as the installer. Reuse the CLI-only startup checks.
pub(super) fn validate_service(cli: &NodeCli, config: &NodeConfig) -> Result<()> {
    let _ = launch_config(cli, config)?;
    #[cfg(feature = "admin")]
    let _ = console::checked_web_listener(cli)?;
    Ok(())
}

/// Resolve the launch arguments. Only --show-role needs no profile.
fn launch_config(cli: &NodeCli, config: &NodeConfig) -> Result<Option<PathBuf>> {
    #[cfg(all(feature = "admin", feature = "mcp"))]
    ensure!(
        cli.agent_control_token_file.is_none(),
        "--role neofs supports only read-only Agent monitoring. Remove --agent-control-token-file"
    );
    if let Some(option) = &cli.n3_only_option {
        bail!(
            "{option} is an N3 option. Configure NeoFS listeners, wallet, storage and FS chain in the native TOML"
        );
    }
    if cli.show_role {
        return Ok(None);
    }
    let path = cli
        .neofs_config
        .as_ref()
        .or_else(|| config.neofs_node.as_ref().map(|section| &section.config))
        .filter(|path| !path.as_os_str().is_empty())
        .context(
            "role neofs requires --neofs-config <PATH> or [neofs_node] config pointing to a native storage TOML",
        )?;
    // An explicit CLI path is relative to the working directory. The
    // wrapper's own setting is relative to the wrapper file instead.
    if cli.neofs_config.is_some() {
        return Ok(Some(path.clone()));
    }
    let parent = cli
        .config
        .as_deref()
        .and_then(Path::parent)
        .unwrap_or(Path::new("."));
    Ok(Some(parent.join(path)))
}

/// The native --check validates the gRPC endpoints, chain and shards. Check
/// the additional requirements for a participating storage node here.
fn check_participation(path: &Path) -> Result<toml::Table> {
    ensure!(
        path.extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("toml")),
        "expected a native NeoFS storage TOML (see deployment/neofs/neofs-storage.toml)"
    );
    let text = std::fs::read_to_string(path).context("reading NeoFS storage config")?;
    let cfg: toml::Table =
        toml::from_str(&text).map_err(|_| anyhow::anyhow!("invalid NeoFS storage TOML"))?;
    let node = cfg
        .get("node")
        .and_then(toml::Value::as_table)
        .context("missing NeoFS [node]")?;
    ensure!(
        node.get("relay")
            .is_none_or(|relay| relay.as_bool() == Some(false)),
        "role neofs requires node.relay = false to join the storage netmap"
    );
    let addresses = node
        .get("addresses")
        .and_then(toml::Value::as_array)
        .context("missing node.addresses")?;
    ensure!(
        !addresses.is_empty()
            && addresses.iter().all(|a| a
                .as_str()
                .is_some_and(|a| !a.trim().is_empty() && !a.contains(".invalid"))),
        "configure real advertised NeoFS node.addresses"
    );
    let chain = cfg
        .get("fschain")
        .and_then(|c| c.get("endpoints"))
        .and_then(toml::Value::as_array)
        .context("missing fschain.endpoints")?;
    ensure!(
        !chain.is_empty()
            && chain
                .iter()
                .all(|ep| ep.as_str().is_some_and(|ep| url::Url::parse(ep)
                    .is_ok_and(|u| matches!(u.scheme(), "ws" | "wss")
                        && u.host_str().is_some_and(|h| !h.ends_with(".invalid"))))),
        "configure NeoFS ws(s) fschain.endpoints"
    );
    let shards = cfg
        .get("storage")
        .and_then(|s| s.get("shards"))
        .and_then(toml::Value::as_array);
    ensure!(
        shards.is_some_and(|s| !s.is_empty()),
        "role neofs requires at least one [[storage.shards]]"
    );
    let wallet = node
        .get("wallet")
        .and_then(|w| w.get("path"))
        .and_then(toml::Value::as_str)
        .context("configure node.wallet.path for the NeoFS storage identity")?;
    ensure!(
        path.parent()
            .unwrap_or(Path::new("."))
            .join(wallet)
            .is_file(),
        "NeoFS node.wallet.path must point to an existing wallet file"
    );
    Ok(cfg)
}

pub(crate) async fn run(cli: &NodeCli, config: &NodeConfig) -> Result<()> {
    #[cfg(windows)]
    ensure!(
        std::env::var("NEO_RS_SERVICE_MANAGER").as_deref() != Ok("windows_service"),
        "NeoFS storage needs native SIGTERM support. Use a Linux or WSL storage service"
    );
    let Some(path) = launch_config(cli, config)? else {
        println!(
            "{}",
            serde_json::json!({
                "role": "neofs", "runtime": "neofs-node", "network": "fschain",
                "storage_node": true, "archive_sync": false, "n3_rpc": false,
                "config_selected": cli.neofs_config.is_some() || config.neofs_node.is_some(),
            })
        );
        return Ok(());
    };
    let path = path
        .canonicalize()
        .context("cannot open NeoFS config. Provide --neofs-config or [neofs_node] config")?;
    let native = check_participation(&path)?;
    #[cfg(feature = "admin")]
    let monitor = console::prepare(cli, config, &path, &native)?;
    drop(native);
    // The executable is local operator input, never a command from the TOML.
    let current = std::env::current_exe()?.canonicalize()?;
    let program = cli
        .neofs_binary
        .clone()
        .unwrap_or_else(|| {
            current.with_file_name(format!("neofs-node{}", std::env::consts::EXE_SUFFIX))
        })
        .canonicalize()
        .context("install neofs-node next to neo-node or pass --neofs-binary <PATH>")?;
    ensure!(
        program != current && program.is_file(),
        "invalid neofs-node executable"
    );
    let mut command = Command::new(program);
    // Only the NeoFS wallet password may override the checked participant profile.
    // Keep N3 credentials and Go configuration overrides out of the child.
    for (name, _) in std::env::vars_os() {
        let key = name.to_string_lossy().to_ascii_uppercase();
        if key.starts_with("NEO_")
            || key.starts_with("SECURE_SIGN_")
            || (key.starts_with("NEOFS_") && key != "NEOFS_NODE_WALLET_PASSWORD")
        {
            command.env_remove(name);
        }
    }
    command
        .current_dir(
            path.parent()
                .context("NeoFS config has no parent directory")?,
        )
        .arg("--config")
        .arg(path)
        .env("NEOFS_NODE_RELAY", "false");
    if let Some(file) = &cli.neofs_wallet_pass_file {
        let password =
            crate::startup::services::read_labeled_secret_file(file, "NeoFS wallet password")?;
        command.env("NEOFS_NODE_WALLET_PASSWORD", password.as_str());
    }
    let check = cli.check_config || cli.check_all;
    if check {
        command.arg("--check");
    }
    #[cfg(feature = "admin")]
    if let Some(monitor) = monitor
        && !check
    {
        return monitor.supervise(command).await;
    }
    // On Unix the service manager signals the storage process directly.
    #[cfg(unix)]
    if !check {
        use std::os::unix::process::CommandExt;
        return Err(command.exec()).context("starting neofs-node");
    }
    // Native checks and the Windows foreground process can take arbitrarily
    // long. Wait without occupying a Tokio worker even in a build without Web.
    let status = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .status()
        .await
        .context("running neofs-node")?;
    ensure!(status.success(), "neofs-node exited with {status}");
    if check {
        println!(
            "NeoFS storage configuration validated. Wallet unlock and netmap membership are checked at runtime."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::NodeRole;

    #[test]
    fn neofs_launch_preview_and_explicit_native_path_are_independent_of_the_wrapper() {
        let config =
            NodeConfig::parse_deployment("role = 'neofs'\n[neofs_node]\nconfig = ''\n", None, None)
                .unwrap();
        let mut cli = NodeCli::parse_service_args(&[
            "--config".into(),
            "profiles/node.toml".into(),
            "--check-config".into(),
        ])
        .unwrap();
        assert!(launch_config(&cli, &config).is_err());
        cli.neofs_config = Some("native/override.toml".into());
        assert_eq!(
            launch_config(&cli, &config).unwrap().as_deref(),
            Some(Path::new("native/override.toml"))
        );
        let preview =
            NodeCli::parse_service_args(&["--role".into(), "neofs".into(), "--show-role".into()])
                .unwrap();
        assert_eq!(
            launch_config(&preview, &NodeConfig::default()).unwrap(),
            None
        );
    }

    #[test]
    fn storage_wrapper_preserves_native_config_and_rejects_nonparticipation() {
        let tmp = tempfile::tempdir().unwrap();
        let wrapper = tmp.path().join("node.toml");
        let storage = tmp.path().join("neofs-storage.toml");
        let init = crate::ops::init_config::write_role_config;
        assert!(init(NodeRole::NeoFs, &storage).is_err());
        init(NodeRole::NeoFs, &wrapper).unwrap();
        let config = NodeConfig::load_deployment(None, Some(&wrapper), None, None).unwrap();
        assert_eq!(config.role, Some(NodeRole::NeoFs));
        let cli = NodeCli::parse_startup_from([
            "neo-node".into(),
            "run".into(),
            "-c".into(),
            wrapper.into_os_string(),
            "--check-config".into(),
        ])
        .unwrap();
        assert!(cli.n3_only_option.is_none());
        assert_eq!(
            launch_config(&cli, &config).unwrap().as_ref(),
            Some(&storage)
        );
        assert!(check_participation(&storage).is_err());
        let body = std::fs::read_to_string(&storage)
            .unwrap()
            .replace("storage.example.invalid", "127.0.0.1")
            .replace("fschain.example.invalid", "127.0.0.1");
        std::fs::write(&storage, &body).unwrap();
        assert!(check_participation(&storage).is_err());
        std::fs::write(tmp.path().join("neofs-wallet.json"), "{}").unwrap();
        check_participation(&storage).unwrap();
        init(NodeRole::NeoFs, &tmp.path().join("other.toml")).unwrap();
        assert_eq!(std::fs::read_to_string(&storage).unwrap(), body);
        std::fs::write(&storage, body.replace("relay = false", "relay = true")).unwrap();
        assert!(
            check_participation(&storage)
                .unwrap_err()
                .to_string()
                .contains("relay")
        );
    }

    #[tokio::test]
    async fn profile_separates_storage_node_from_n3_flags() {
        for args in [
            vec!["run", "--role", "neofs", "--network", "testnet"],
            vec!["--role", "neofs", "--rpc-port", "12345"],
            vec!["--role", "neofs", "--wallet", "file"],
            vec!["--role", "neofs", "--doctor"],
        ] {
            let cli = NodeCli::parse_startup_from(
                std::iter::once("neo-node").chain(args).map(Into::into),
            )
            .unwrap();
            assert!(cli.n3_only_option.is_some());
            assert!(
                run(&cli, &NodeConfig::default())
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("N3 option")
            );
        }
        assert!(
            NodeConfig::parse_deployment("role='neofs'\n[rpc]\nenabled=true", None, None).is_err()
        );
    }

    #[cfg(all(feature = "admin", feature = "mcp"))]
    #[tokio::test]
    async fn storage_agent_accepts_read_only_options_and_rejects_control_before_launch() {
        let args = [
            "neo-node",
            "run",
            "--role",
            "neofs",
            "--agent",
            "--agent-token-file",
            "read.token",
            "--agent-port",
            "49342",
            "--check-config",
        ];
        let cli = NodeCli::parse_startup_from(args.into_iter().map(Into::into)).unwrap();
        assert!(cli.agent && !cli.web && cli.n3_only_option.is_none());
        let cli = NodeCli::parse_startup_from(
            args.into_iter()
                .chain(["--agent-control-token-file", "control.token"])
                .map(Into::into),
        )
        .unwrap();
        let error = run(&cli, &NodeConfig::default()).await.unwrap_err();
        assert!(
            error.to_string().contains("--agent-control-token-file"),
            "{error}"
        );
    }
}
