//! Standalone CLI entry point for the `neo-anvil` local Neo N3 fork/dev sandbox.

use anyhow::Result;
use clap::Parser;

#[derive(Debug, Parser)]
#[command(
    name = "neo-anvil",
    about = "Local Anvil-style Neo N3 developer sandbox with optional lazy remote RPC forking"
)]
struct Cli {
    /// JSON-RPC port for the local sandbox (loopback only by default).
    #[arg(long, default_value_t = 40332, value_name = "PORT")]
    rpc_port: u16,
    /// Bind IP address for the sandbox JSON-RPC listener.
    #[arg(long, default_value = "127.0.0.1", value_name = "ADDR")]
    bind: String,
    /// Protocol preset (`testnet` or `mainnet`).
    #[arg(long, default_value = "testnet", value_name = "NETWORK")]
    network: String,
    /// Optional upstream Neo N3 JSON-RPC URL to lazily hydrate storage from.
    #[arg(long, value_name = "URL")]
    fork: Option<String>,
    /// Optional block height label to pin fork state against.
    #[arg(long, value_name = "HEIGHT")]
    block: Option<u32>,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let cli = Cli::parse();
    neo_anvil::run_dev_server(
        &cli.bind,
        cli.rpc_port,
        &cli.network,
        cli.fork.as_deref(),
        cli.block,
    )
    .await
}
