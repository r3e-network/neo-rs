//! Neo Node - Neo N3 node daemon (server)
//!
//! `neo-node` is a long-running daemon: it runs the Neo N3 protocol, syncs the chain over P2P,
//! and (optionally) exposes a JSON-RPC server for external clients.

#![cfg_attr(not(test), deny(unsafe_code))]
#![warn(missing_docs)]
// The binary test harness replaces `main`, so the production-only call graph is
// intentionally unreachable there. Integration tests exercise that graph.
#![cfg_attr(test, allow(dead_code, unused_imports, unused_variables, unused_mut))]

mod ai_agent;
mod ai_agent_host;
// Web-based admin console (dashboard, config editing, key/signer posture).
#[cfg(feature = "admin")]
mod admin;
// Better Stack log forwarding (feeds a second tracing fmt layer).
mod betterstack;
// Consistent storage backups (MDBX + StaticFiles checkpoints of every open store).
mod backup;
mod cli;
mod config;
mod consensus;
mod deferred_relay;
mod doctor;
mod export_acc;
// NGD data-package fast sync (automatic bootstrap before P2P start).
mod fast_sync;
mod flight_recorder;
mod fork_sandbox;
mod hardfork_sentinel;
mod health;
#[cfg(feature = "hsm")]
mod hsm_integration;
#[cfg(feature = "full")]
mod import_acc;
// Empty-block write-back planning is pure arithmetic, so it is compiled and
// tested for every feature set; without `full` only its tests read it.
#[cfg_attr(not(feature = "full"), allow(dead_code))]
mod import_batching;
// Without the `full` feature only the stub importer's `ImportSummary` re-export
// reads these observation-only helpers.
#[cfg_attr(not(feature = "full"), allow(dead_code))]
mod import_telemetry;
mod init_config;
mod input_format;
mod mcp_stdio;
mod memory_guard;
mod migration;
mod schema_version;
mod sentinel;
mod shadow_canary;
#[cfg(any(feature = "full", feature = "mdbx", test))]
mod snapshot_bundle;
mod state_sync_sidecar;
mod storage_dumper;
mod tui;
mod watermark_reconcile;
// NeoFS archive block sync (see neofs_sync.rs); the network code needs the
// optional `neofs-sync` feature, the config section always exists.
#[cfg(feature = "neofs-sync")]
mod neofs_sync;
#[cfg(not(feature = "full"))]
#[allow(missing_docs)]
mod import_acc {
    use anyhow::{Result, bail};
    use neo_system::NeoSystem;
    use std::{path::Path, sync::Arc};

    pub(crate) use crate::import_telemetry::ImportSummary;

    pub(crate) fn import_acc_file(
        _system: &Arc<NeoSystem>,
        path: &Path,
        _storage_path: Option<&str>,
    ) -> Result<ImportSummary> {
        bail!(
            "ACC import requires neo-node full feature support: {}",
            path.display()
        )
    }

    pub(crate) fn import_acc_file_with_default_empty_batch(
        system: &Arc<NeoSystem>,
        path: &Path,
        storage_path: Option<&str>,
        _default_empty_batch_size: usize,
    ) -> Result<ImportSummary> {
        import_acc_file(system, path, storage_path)
    }
}
mod logging;
mod metrics;
// mod pkcs11;
mod rpc_consensus;
mod signing_provider;
mod startup;
// Store sizes per table: for the admin console, and for `--db-stat`, which
// reads the store through the MDBX provider.
#[cfg(any(feature = "admin", feature = "full", feature = "mdbx"))]
mod store_stat;
mod tee;
#[cfg(feature = "tee")]
mod tee_integration;
#[cfg(test)]
mod test_support;
mod wallet_provider;

use anyhow::Result;
use clap::Parser;
use cli::NodeCli;
use tracing::info;

#[global_allocator]
static GLOBAL_ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> Result<()> {
    let mut cli = NodeCli::parse();
    cli.normalize_subcommand();
    maybe_enable_import_batch_profile(&cli);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(num_cpus::get().max(4))
        .max_blocking_threads(512)
        .global_queue_interval(61)
        .enable_all()
        .thread_name("neo-node")
        .thread_stack_size(2 * 1024 * 1024)
        .build()?;

    rt.block_on(startup::run(cli))
}

fn maybe_enable_import_batch_profile(cli: &NodeCli) {
    if cli.import_acc.is_none() {
        return;
    }
    if !neo_primitives::env::is_set("NEO_MDBX_SYNC_PROFILE") {
        set_env_var("NEO_MDBX_SYNC_PROFILE", "catch_up");
        info!(
            target: "neo",
            profile = "catch_up",
            "auto-selected MDBX catch_up sync profile for --import-acc (set NEO_MDBX_SYNC_PROFILE to override)"
        );
    }
}

#[allow(unsafe_code)]
fn set_env_var<K: AsRef<std::ffi::OsStr>, V: AsRef<std::ffi::OsStr>>(key: K, value: V) {
    // SAFETY: This runs during process startup before the Tokio runtime and
    // worker threads are created, and only sets neo-node's own default profile.
    #[allow(unused_unsafe)]
    unsafe {
        std::env::set_var(key, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use neo_protocol::ProtocolSettings;
    use neo_system::NeoSystem;
    use neo_system::i_event_handlers::WalletChangedHandler;
    use neo_wallets::{Wallet as CoreWallet, WalletProvider};
    use std::any::Any;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    #[cfg(feature = "tee")]
    use tempfile::NamedTempFile;

    #[derive(Default)]
    struct WalletChangeProbe {
        changes: AtomicUsize,
    }

    impl WalletChangedHandler for WalletChangeProbe {
        fn wallet_provider_wallet_changed_handler(
            &self,
            _sender: &dyn Any,
            _wallet: Option<Arc<dyn CoreWallet>>,
        ) {
            self.changes.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn setup_wallet_provider_works_without_rpc_server() {
        let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("neo system");
        let probe = Arc::new(WalletChangeProbe::default());
        system
            .register_wallet_changed_handler(probe.clone())
            .expect("register probe");

        let provider = crate::startup::services::setup_wallet_provider(&None, &system, true)
            .expect("setup provider");

        assert!(provider.is_some());
        assert!(
            probe.changes.load(Ordering::SeqCst) >= 1,
            "wallet change probe should observe provider attachment"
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
        node_config.unlock_wallet.password = Some("password".to_string());

        let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("neo system");
        let provider = crate::startup::services::setup_wallet_provider(&None, &system, true)
            .expect("setup provider")
            .expect("provider");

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
    async fn tee_auto_falls_back_when_tee_startup_fails() {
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

        let runtime = crate::startup::services::maybe_enable_tee_runtime(
            &cli,
            &node_config,
            &protocol_settings,
            &system,
        )
        .expect("tee-auto should fall back to non-TEE mode");
        assert!(runtime.is_none(), "tee-auto should continue without TEE");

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
