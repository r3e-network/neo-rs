//! A local private N3 network made of ordinary neo-node processes.
//! The owner holds the directory lock and each child's stdin until shutdown.

mod layout;
mod monitor;
pub(crate) use monitor::{LocalReader, VerifiedTip};
mod supervisor;

use crate::cli::NodeCli;
use anyhow::{Context, Result, bail, ensure};
use layout::Layout;
use std::{
    fs::OpenOptions,
    net::{Ipv4Addr, TcpListener},
    path::PathBuf,
    process::Stdio,
    time::Duration,
};
use tokio::process::{Child, Command};

/// A managed member always has the local network restrictions, even when
/// invoked directly. Check the effective CLI overrides before opening storage.
pub(crate) fn validate_member(cli: &NodeCli, config: &crate::config::NodeConfig) -> Result<()> {
    let (committee, count) = config
        .network
        .private_committee
        .as_ref()
        .context("devnet members require a private committee")?;
    ensure!(
        config.role == Some(crate::config::NodeRole::Consensus)
            && matches!(count, 1 | 4 | 7)
            && usize::from(*count) == committee.len()
            && config.role_key()?.is_some_and(|k| committee.contains(&k)),
        "devnet member must be a validator of the local network"
    );
    ensure!(
        config.rpc.enabled
            && config.rpc.bind_address.as_deref() == Some("127.0.0.1")
            && config.rpc.port.is_some_and(|p| p != 0)
            && config.rpc.allowed_ips == ["127.0.0.1"]
            && super::listeners::health_listeners(Some(cli), config)
                .iter()
                .all(|(ip, _)| ip == "127.0.0.1"),
        "devnet member services require loopback addresses"
    );
    member_peers(config)?;
    Ok(())
}

fn member_peers(config: &crate::config::NodeConfig) -> Result<Vec<std::net::SocketAddr>> {
    let port = config
        .p2p
        .listen_port
        .filter(|p| *p != 0)
        .context("missing devnet port")?;
    let seeds = config
        .p2p
        .seed_nodes
        .iter()
        .map(|s| s.parse::<std::net::SocketAddr>())
        .collect::<Result<Vec<_>, _>>()?;
    ensure!(
        config.p2p.listen_address.as_deref() == Some("127.0.0.1")
            && seeds
                .iter()
                .all(|s| s.ip() == Ipv4Addr::LOCALHOST && s.port() != 0 && s.port() != port),
        "devnet accepts only loopback peers"
    );
    Ok(seeds.into_iter().filter(|s| s.port() > port).collect())
}

/// On a loopback chain all validators share one IP. Persisted subnet-diverse
/// anchors would keep only one of them. Repair missing edges using the known
/// listening ports, in one direction, under ordinary peer admission rules.
pub(crate) fn maintain_topology(
    tasks: &crate::startup::BackgroundTasks,
    system: &std::sync::Arc<neo_system::NeoSystem>,
    config: &crate::config::NodeConfig,
) -> Result<()> {
    use neo_p2p::p2p::PeerCommand;
    let outbound = member_peers(config)?;
    if outbound.is_empty() {
        return Ok(());
    }
    let system = system.clone();
    let stop = tasks.cancellation_token();
    tasks.spawn("devnet-peers", async move {
        loop {
            tokio::select! {
                () = stop.cancelled()=>break,
                () = tokio::time::sleep(Duration::from_secs(3))=>{},
            }
            let Ok(peers) = system.remote_node_snapshots().await else {
                continue;
            };
            for &endpoint in &outbound {
                if !peers
                    .iter()
                    .any(|p| p.listen_tcp_port == endpoint.port() || p.remote_address == endpoint)
                {
                    let _ = system.local_node_handle().try_peer(PeerCommand::Connect {
                        endpoint,
                        is_trusted: false,
                    });
                }
            }
        }
    });
    Ok(())
}

#[derive(Debug, Clone, clap::Args)]
pub(crate) struct DevnetArgs {
    /// Number of dBFT validators. Choose 1, 4 or 7.
    #[arg(long, default_value="1", value_parser=parse_nodes)]
    pub nodes: u8,
    /// Persistent network directory. Defaults to .neo-devnet/<nodes>.
    #[arg(long, visible_alias = "dir", value_name = "PATH")]
    pub directory: Option<PathBuf>,
    /// First group of ports. Node i uses base+i, base+10+i, base+20+i.
    #[arg(long,value_parser=clap::value_parser!(u16).range(1024..=65508))]
    pub base_port: Option<u16>,
    /// Block interval for a new private chain (default 2000 ms).
    #[arg(long,value_parser=clap::value_parser!(u32).range(1000..=60000))]
    pub block_time_ms: Option<u32>,
    /// Prepare the directory and exit, without opening any network listener.
    #[arg(long)]
    pub init_only: bool,
}

fn parse_nodes(raw: &str) -> Result<u8, String> {
    match raw {
        "1" => Ok(1),
        "4" => Ok(4),
        "7" => Ok(7),
        _ => Err("expected 1, 4 or 7 validators".into()),
    }
}

fn reserve_ports(
    network: &layout::Network,
    ids: impl Iterator<Item = usize>,
) -> Result<Vec<TcpListener>> {
    let mut sockets = Vec::new();
    for id in ids {
        for port in network.ports(id) {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST,port))
                .with_context(||format!("node-{id} port {port} unavailable. Stop the current listener or use a fresh --directory and --base-port"))?;
            sockets.push(listener);
        }
    }
    Ok(sockets)
}

fn prepare_spawn(layout: &Layout, id: usize) -> Result<Command> {
    let dir = layout.node(id);
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let (stdout, stderr) = options
        .open(dir.join("node.log"))
        .and_then(|file| Ok((file.try_clone()?, file)))
        .with_context(|| format!("cannot open node-{id}/node.log for writing"))?;
    let mut cmd = Command::new(std::env::current_exe().context("cannot locate neo-node")?);
    cmd.current_dir(&dir)
        .args([
            "--devnet-member",
            "--config",
            "node.toml",
            "--wallet-password-file",
            "wallet.password",
            "--no-fast-sync",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .kill_on_drop(true);
    // Keep parent deployment and systemd credentials out of these disposable identities.
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy().to_ascii_uppercase();
        if name.starts_with("NEO_")
            || name.starts_with("NEOFS_")
            || matches!(
                name.as_str(),
                "NOTIFY_SOCKET" | "CREDENTIALS_DIRECTORY" | "WATCHDOG_USEC" | "WATCHDOG_PID"
            )
        {
            cmd.env_remove(key);
        }
    }
    cmd.env("RAYON_NUM_THREADS", "2");
    #[cfg(windows)]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    Ok(cmd)
}

// The shutdown sequence in startup/run/roles.rs allows 5s for dBFT, 10s for
// RPC, 60s for NeoSystem, 30s for async MPT and 5s for background tasks.
// Leave additional time for durable writes and process exit.
const VALIDATOR_SHUTDOWN_GRACE: Duration = Duration::from_secs(120);

async fn shutdown(child: &mut Child) -> Result<()> {
    child.stdin.take();
    match tokio::time::timeout(VALIDATOR_SHUTDOWN_GRACE, child.wait()).await {
        Ok(result) => {
            ensure!(result?.success(), "child did not exit cleanly");
        }
        Err(_) => {
            child.kill().await?;
            bail!(
                "validator did not drain in {} seconds",
                VALIDATOR_SHUTDOWN_GRACE.as_secs()
            );
        }
    }
    Ok(())
}

pub(crate) async fn run(mut cli: NodeCli) -> Result<()> {
    ensure!(cfg!(feature = "mdbx"), "devnet requires the mdbx feature");
    let args = cli.devnet.take().context("missing devnet arguments")?;
    #[cfg(all(feature = "admin", feature = "mcp"))]
    ensure!(
        !args.init_only || !cli.agent,
        "--init-only cannot be combined with --agent"
    );
    let (cli, args, layout) = tokio::task::spawn_blocking(move || {
        Layout::open(&args, &cli).map(|layout| (cli, args, layout))
    })
    .await??;
    let network = &layout.network;
    println!(
        "Private N3 devnet {} · {} validators · quorum {} · {} ms",
        network.magic,
        args.nodes,
        neo_consensus::required_signatures(network.validators.len()),
        network.block_time_ms
    );
    println!(
        "Test identities only. Keep {} private.",
        layout.root.display()
    );
    for id in network.ids() {
        let [p2p, rpc, health] = network.ports(id);
        println!(
            "node-{id}  P2P {p2p}  RPC http://127.0.0.1:{rpc}  Health http://127.0.0.1:{health}/healthz"
        );
    }
    if args.init_only {
        return Ok(());
    }
    supervisor::serve(cli, layout).await
}

#[cfg(all(test, feature = "mdbx"))]
mod tests {
    use super::*;
    use clap::Parser;

    #[cfg(all(feature = "admin", feature = "mcp"))]
    #[tokio::test]
    async fn agent_conflicts_are_rejected_before_initializing_the_chain() {
        let temp = tempfile::tempdir().unwrap();
        for (options, expected) in [
            (&["--init-only"][..], "--init-only"),
            (&["--agent-port", "28921"], "devnet member"),
            (&["--web", "--admin-port", "49342"], "--web"),
            (&["--explorer", "--explorer-port", "49342"], "--explorer"),
        ] {
            let mut args = vec![
                "neo-node",
                "devnet",
                "--directory",
                temp.path().to_str().unwrap(),
                "--base-port",
                "28900",
                "--agent",
                "--agent-token-file",
                "unused",
            ];
            args.extend_from_slice(options);
            let mut cli = NodeCli::try_parse_from(args).unwrap();
            cli.normalize_subcommand();
            let error = run(cli).await.unwrap_err().to_string();
            assert!(
                error.contains("--agent") && error.contains(expected),
                "{error}"
            );
            assert!(!temp.path().join("chain").exists());
        }
    }

    #[tokio::test]
    async fn conflicting_listener_does_not_pin_a_new_chain_to_unusable_ports() {
        let temp = tempfile::tempdir().unwrap();
        let mut cli = NodeCli::try_parse_from([
            "neo-node",
            "devnet",
            "--directory",
            temp.path().to_str().unwrap(),
            "--base-port",
            "28900",
            "--explorer",
            "--explorer-port",
            "28911",
        ])
        .unwrap();
        cli.normalize_subcommand();
        let error = run(cli).await.unwrap_err().to_string();
        assert!(error.contains("--explorer"), "{error}");
        assert!(!temp.path().join("chain").exists());
    }
}
