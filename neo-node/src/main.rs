//! Neo Node - Neo N3 node daemon (server)
//!
//! `neo-node` is a long-running daemon: it runs the Neo N3 protocol, syncs the chain over P2P,
//! and (optionally) exposes a JSON-RPC server for external clients.

#![cfg_attr(not(test), deny(unsafe_code))]
// The binary test harness replaces `main`, so the production-only call graph is
// intentionally unreachable there. Integration tests exercise that graph.
#![cfg_attr(test, allow(dead_code, unused_imports, unused_variables, unused_mut))]

#[cfg(feature = "ai-diagnostics")]
mod ai_agent;
#[cfg(feature = "ai-diagnostics")]
mod ai_agent_host;
// Web-based admin console (dashboard, config editing, key/signer posture).
#[cfg(feature = "admin")]
mod admin;
mod cli;
mod config;
mod consensus;
mod deferred_relay;
mod env;
mod keystore;
#[cfg(feature = "mcp")]
mod mcp_stdio;
mod ops;
mod startup;
mod state_validator;
mod sync;
#[cfg(test)]
mod test_support;

use anyhow::Result;
use cli::NodeCli;

#[global_allocator]
static GLOBAL_ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> Result<()> {
    // A Windows service must register its dispatcher on the process main
    // thread. All node work still runs in the normal child process.
    #[cfg(windows)]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("__service-host")) {
        return ops::service::dispatch_windows();
    }
    // Run CLI parsing and Tokio bootstrap on a thread with an explicit 8 MiB
    // stack so unoptimized Windows debug builds (1 MiB default OS main stack)
    // never overflow inside clap's generated parser or startup state machine.
    std::thread::Builder::new()
        .name("neo-node-main".to_string())
        .stack_size(8 * 1024 * 1024)
        .spawn(run_main)?
        .join()
        .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
}

fn run_main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() == Some(std::ffi::OsStr::new("--docker-defaults")) {
        println!("{}", config::docker::docker_defaults(args)?);
        return Ok(());
    }
    let cli = NodeCli::parse_startup_from(std::env::args_os()).unwrap_or_else(|e| e.exit());
    if let Some(status) = cli.sync_status.as_ref() {
        return sync::progress::read_status(&status.ledger_dir, status.json, status.follow);
    }
    #[cfg(all(feature = "mcp", feature = "admin"))]
    if let Some(command) = cli.agent_command {
        return command.execute();
    }
    if let Some(command) = cli.service_command {
        return ops::service::execute(command);
    }
    if let Some(cli::NcspCommand::Stage(args)) = cli.ncsp_command.as_ref() {
        return tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_stack_size(4 * 1024 * 1024)
            .enable_all()
            .build()?
            .block_on(startup::stage_ncsp(args));
    }
    if let Some(command) = cli.ncsp_command.as_ref() {
        return sync::ncsp::signing_command::run_ncsp_signing_command(command);
    }
    if let Some(command) = cli.upgrade_command.as_ref() {
        return ops::upgrade::run_upgrade_command(command);
    }
    if cli.devnet.is_none() && ops::supervisor::should_run_supervisor(cli.supervise) {
        let upgrade_dir = ops::upgrade::resolve_upgrade_dir(cli.upgrade_dir.as_deref(), None);
        let code = ops::supervisor::run_process_supervisor(
            cli.max_crash_restarts,
            cli.autoupgrade,
            Some(&upgrade_dir),
            cli.shutdown_drain_secs,
        )?;
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(if cli.devnet_member || cli.devnet.is_some() {
            4
        } else {
            num_cpus::get().max(4)
        })
        .max_blocking_threads(512)
        .global_queue_interval(61)
        .enable_all()
        .thread_name("neo-node")
        .thread_stack_size(4 * 1024 * 1024)
        .build()?;

    if cli.devnet.is_some() {
        return rt.block_on(rt.spawn(ops::devnet::run(cli)))?;
    }
    let auto_child = cli.autoupgrade && cli.supervise;
    let handle = rt.spawn(async move { startup::run(cli).await });
    let outcome = match rt.block_on(handle)? {
        Err(error)
            if (auto_child && error.is::<clap::Error>())
                || (error.is::<startup::cli::FixedNcspBootstrap>()
                    && env::is_set(ops::supervisor::SUPERVISED_CHILD_ENV)) =>
        {
            eprintln!("{error}");
            std::process::exit(ops::supervisor::EXIT_CODE_NO_RETRY);
        }
        result => result?,
    };
    if outcome == startup::StartupOutcome::UpgradeSwap {
        std::process::exit(ops::supervisor::EXIT_CODE_UPGRADE_SWAP);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use neo_protocol::ProtocolSettings;
    use neo_system::NeoSystem;
    use neo_system::events::handlers::WalletChangedHandler;
    use neo_wallets::{Wallet as CoreWallet, WalletProvider};
    use std::any::Any;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    #[cfg(feature = "tee")]
    use tempfile::NamedTempFile;

    #[derive(Default)]
    struct WalletChangeProbe {
        has_wallet: AtomicBool,
    }

    impl WalletChangedHandler for WalletChangeProbe {
        fn wallet_provider_wallet_changed_handler(&self, wallet: Option<Arc<dyn CoreWallet>>) {
            self.has_wallet.store(wallet.is_some(), Ordering::SeqCst);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn setup_wallet_provider_works_without_rpc_server() {
        let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("neo system");
        let provider = Arc::new(crate::keystore::wallet_provider::NodeWalletProvider::new());
        let wallet = neo_wallets::Nep6Wallet::create(
            Some("startup".into()),
            None,
            Arc::new(system.settings().clone()),
        );
        provider.set_wallet(Some(Arc::new(wallet)));
        crate::startup::services::setup_wallet_provider(&None, &system, &provider)
            .expect("setup provider");
        let probe = Arc::new(WalletChangeProbe::default());
        system
            .register_wallet_changed_handler(probe.clone())
            .expect("register probe");

        assert!(
            probe.has_wallet.load(Ordering::SeqCst),
            "a new role handler must immediately observe the loaded wallet"
        );

        system.shutdown().await.expect("shutdown");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn maybe_open_wallet_uses_provider_without_rpc_server() {
        let cli = NodeCli::parse_from(["neo-node"]);
        let tmp = tempfile::TempDir::new().expect("temp dir");
        let missing_wallet = tmp.path().join("missing-wallet.json");

        let mut node_config = crate::config::NodeConfig::default();
        node_config.unlock_wallet.is_active = true;
        node_config.unlock_wallet.path = Some(missing_wallet.to_string_lossy().to_string());
        node_config.unlock_wallet.password = Some("password".to_string().into());

        let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("neo system");
        let provider = Arc::new(crate::keystore::wallet_provider::NodeWalletProvider::new());

        let err = crate::startup::services::maybe_open_wallet(
            &cli,
            &node_config,
            &None,
            Some(&provider),
            &system,
        )
        .expect_err("missing wallet file should fail");
        assert!(
            err.to_string().contains("wallet file not found"),
            "unexpected error: {err}"
        );
        assert!(
            provider.get_wallet().is_none(),
            "wallet should remain unset"
        );

        system.shutdown().await.expect("shutdown");
    }

    #[cfg(feature = "tee")]
    #[test]
    fn cli_accepts_tee_auto_mode() {
        let cli = NodeCli::parse_from(["neo-node", "--tee-auto"]);
        assert!(cli.tee_auto);
        assert!(!cli.tee);
    }

    #[cfg(feature = "tee")]
    #[test]
    fn cli_rejects_conflicting_tee_modes() {
        let result = NodeCli::try_parse_from(["neo-node", "--tee", "--tee-auto"]);
        assert!(result.is_err(), "expected --tee and --tee-auto to conflict");
    }

    #[cfg(feature = "tee")]
    #[tokio::test(flavor = "multi_thread")]
    async fn tee_auto_fails_closed_when_tee_startup_fails() {
        let marker = NamedTempFile::new().expect("marker file");
        let tee_path = marker.path().to_string_lossy().to_string();
        let args = vec![
            "neo-node".to_string(),
            "--tee-auto".to_string(),
            "--tee-data-path".to_string(),
            tee_path,
        ];
        let cli = NodeCli::parse_from(args);
        let node_config = crate::config::NodeConfig::default();
        let protocol_settings = node_config.protocol_settings();
        let system = NeoSystem::new(protocol_settings.clone(), None, None).expect("neo system");

        let err = crate::startup::services::maybe_enable_tee_runtime(
            &cli,
            &node_config,
            &protocol_settings,
            &system,
        )
        .expect_err("tee-auto without explicit software backend must fail closed");
        assert!(
            err.to_string().contains("TEE was requested")
                || format!("{err:#}").contains("TEE was requested"),
            "unexpected error: {err:#}"
        );

        system.shutdown().await.expect("shutdown");
    }

    #[cfg(feature = "tee")]
    #[tokio::test(flavor = "multi_thread")]
    async fn tee_auto_software_backend_may_warn_and_continue() {
        let marker = NamedTempFile::new().expect("marker file");
        let tee_path = marker.path().to_string_lossy().to_string();
        let args = vec![
            "neo-node".to_string(),
            "--tee-auto".to_string(),
            "--tee-data-path".to_string(),
            tee_path,
        ];
        let cli = NodeCli::parse_from(args);
        let node_config = crate::config::NodeConfig {
            tee: Some(crate::config::TeeSection {
                backend: Some("software".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let protocol_settings = node_config.protocol_settings();
        let system = NeoSystem::new(protocol_settings.clone(), None, None).expect("neo system");

        let runtime = crate::startup::services::maybe_enable_tee_runtime(
            &cli,
            &node_config,
            &protocol_settings,
            &system,
        )
        .expect("explicit software backend may still warn-and-continue under tee-auto");
        assert!(
            runtime.is_none(),
            "invalid tee-data-path should leave software tee-auto without a runtime"
        );

        system.shutdown().await.expect("shutdown");
    }

    #[cfg(feature = "tee")]
    #[tokio::test(flavor = "multi_thread")]
    async fn tee_required_fails_when_tee_startup_fails() {
        let marker = NamedTempFile::new().expect("marker file");
        let tee_path = marker.path().to_string_lossy().to_string();
        let args = vec![
            "neo-node".to_string(),
            "--tee".to_string(),
            "--tee-data-path".to_string(),
            tee_path,
        ];
        let cli = NodeCli::parse_from(args);
        let node_config = crate::config::NodeConfig::default();
        let protocol_settings = node_config.protocol_settings();
        let system = NeoSystem::new(protocol_settings.clone(), None, None).expect("neo system");

        let result = crate::startup::services::maybe_enable_tee_runtime(
            &cli,
            &node_config,
            &protocol_settings,
            &system,
        );
        assert!(
            result.is_err(),
            "strict tee mode should fail when TEE startup fails"
        );

        system.shutdown().await.expect("shutdown");
    }

    #[test]
    fn cli_storage_override_updates_config_storage_path() {
        let cli = NodeCli::parse_from(["neo-node", "--storage", "/tmp/neo-custom"]);
        let mut node_config = crate::config::NodeConfig::default();

        crate::startup::cli::apply_cli_overrides(&cli, &mut node_config);

        assert_eq!(node_config.storage.path.as_deref(), Some("/tmp/neo-custom"));
    }
}
